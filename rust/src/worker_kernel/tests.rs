use super::compile::link_sdk_bin;
use super::lock::background_aot_lock_is_stale;
use super::{
    ANALYSIS_PREWARM_ACTIVE, AotCompileLockOwner, EarlyWorkerKind, WorkerArtifact,
    acquire_background_aot_lock, analysis_prewarm_enabled, catch_worker_compile_panic,
    parse_depfile_dependencies, pinned_worker_artifact_is_current, read_aot_compile_lock_owner,
    spawn_analysis_prewarm,
};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::thread;

#[test]
fn compiler_snapshot_keeps_prepared_roots_and_is_not_a_persistent_dependency() {
    let root = std::env::temp_dir().join(format!("aot-config-snapshot-{}", std::process::id()));
    fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
    fs::create_dir_all(root.join("first")).unwrap();
    fs::create_dir_all(root.join("second")).unwrap();
    fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
    let original_path = root.join(".dart_tool/package_config.json");
    let original = r#"{"configVersion":2,"packages":[{"name":"dep","rootUri":"../first/"}]}"#;
    fs::write(&original_path, original).unwrap();
    let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
    // Simulate abrupt termination: Drop cannot clean up the file. A later
    // workspace must not discover it, even with all JSON files included.
    let orphan = super::compile::CompilerConfigSnapshot::create(&workspace).unwrap();
    let orphan_path = orphan.path.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&orphan_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::mem::forget(orphan);
    let reloaded = crate::workspace::Workspace::load(root.clone()).unwrap();
    assert!(
        reloaded
            .list_package_assets("app")
            .unwrap()
            .iter()
            .all(|(_, path)| path != &orphan_path)
    );
    let sources = Arc::new(
        serde_json::from_value(serde_json::json!({
            "app": {"targets": [{"include": ["**"], "exclude": []}],
                    "public_assets": null}
        }))
        .unwrap(),
    );
    reloaded.configure_sources(Some(&sources));
    assert_eq!(
        reloaded.find_assets("app", "**/*.json").unwrap(),
        vec!["app|.dart_tool/package_config.json"]
    );
    let scanned = crate::snapshot::scan_packages(
        &reloaded,
        &std::collections::BTreeSet::from(["app".to_owned()]),
    )
    .unwrap();
    assert!(scanned.contains_key("app|.dart_tool/package_config.json"));
    assert!(
        scanned
            .keys()
            .all(|asset| !asset.contains("._worker-aot-packages-"))
    );
    assert!(orphan_path.exists());
    // A later preparation chooses a different compiler file, leaving the
    // original unchanged. Reading only the original cannot detect this.
    let selector = root.join(".dart_tool/build_runner_accelerator/runner-package_config.json");
    fs::write(
        &selector,
        r#"{"packages":[{"name":"dep","rootUri":"../../second/"}]}"#,
    )
    .unwrap();
    assert_ne!(
        crate::runner_compatibility::package_config(&root).unwrap(),
        original_path
    );
    let snapshot = super::compile::CompilerConfigSnapshot::create(&workspace).unwrap();
    let snapshot_path = snapshot.path.clone();
    assert_eq!(fs::read_to_string(&snapshot.path).unwrap(), original);
    let parsed: serde_json::Value = serde_json::from_str(original).unwrap();
    let resolved = crate::workspace::resolve_uri(
        snapshot.path.parent().unwrap(),
        parsed["packages"][0]["rootUri"].as_str().unwrap(),
    );
    assert_eq!(
        crate::workspace::canonicalize(resolved).unwrap(),
        crate::workspace::canonicalize(root.join("first")).unwrap()
    );
    // Rewrites, including change-and-restore, never touch this snapshot.
    fs::write(&selector, original).unwrap();
    assert_eq!(fs::read_to_string(&snapshot.path).unwrap(), original);
    let second = super::compile::CompilerConfigSnapshot::create(&workspace).unwrap();
    assert_ne!(snapshot.path, second.path);
    let second_path = second.path.clone();
    drop(second);
    assert!(!second_path.exists());
    let worker = root.join("worker.dart");
    let artifact = root.join("worker");
    fs::write(&worker, "worker").unwrap();
    fs::write(&artifact, "artifact").unwrap();
    fs::write(root.join("sdk/version"), "sdk").unwrap();
    fs::write(
        root.join("sdk/lib/_internal/allowed_experiments.json"),
        "{}",
    )
    .unwrap();
    let escape = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace(' ', "\\ ")
    };
    let depfile = root.join("worker.d");
    fs::write(
        &depfile,
        format!("out: {} {}\n", escape(&worker), escape(&snapshot.path)),
    )
    .unwrap();
    let metadata = super::shared_cache::build_aot_metadata(
        &workspace,
        &root.join("sdk"),
        &worker,
        &worker,
        &snapshot.path,
        &depfile,
        &artifact,
        "snapshot-key",
    )
    .unwrap();
    assert_eq!(metadata.dependencies.len(), 1);
    drop(snapshot);
    assert!(!snapshot_path.exists());
    let metadata_path = root.join("worker.sdk");
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(super::shared_cache::aot_metadata_is_current(
        &artifact,
        &metadata_path,
        &workspace,
        &root.join("sdk"),
        &worker,
        "snapshot-key",
    ));
    let mut failed_path = None;
    let failed = (|| -> std::io::Result<()> {
        let snapshot = super::compile::CompilerConfigSnapshot::create(&workspace)?;
        failed_path = Some(snapshot.path.clone());
        Command::new(root.join("missing-compiler")).status()?;
        Ok(())
    })();
    assert!(failed.is_err());
    assert!(!failed_path.unwrap().exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn aot_key_tracks_lock_contents_through_manifest_and_rejects_read_errors() {
    let root = std::env::temp_dir().join(format!("aot-lock-key-{}", std::process::id()));
    fs::create_dir_all(root.join(".dart_tool")).unwrap();
    fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
    fs::write(
        root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[]}"#,
    )
    .unwrap();
    fs::write(root.join("sdk/version"), "3.13.3").unwrap();
    fs::write(
        root.join("sdk/lib/_internal/allowed_experiments.json"),
        "{}",
    )
    .unwrap();
    let worker = root.join("worker.dart");
    fs::write(&worker, "worker").unwrap();
    let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
    let key = || super::aot_cache_key(&workspace, &worker, &root.join("sdk"));
    let lock = root.join("pubspec.lock");
    let missing = key().unwrap();
    assert!(missing.ends_with(super::compile::AOT_INLINING));
    fs::write(&lock, "").unwrap();
    assert_ne!(missing, key().unwrap());
    fs::write(&lock, "packages:\n  first: 1\n").unwrap();
    let first = key().unwrap();
    fs::write(&lock, "packages:\r\n  first: 1\r\n").unwrap();
    assert_eq!(first, key().unwrap());
    fs::write(&lock, "packages:\n  second: 2\n").unwrap();
    let second = key().unwrap();
    assert_ne!(first, second);
    let config_path = root.join(".dart_tool/package_config.json");
    let original_config = fs::read(&config_path).unwrap();
    fs::write(
        &config_path,
        r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../","languageVersion":"3.13"}]}"#,
    )
    .unwrap();
    let changed = crate::workspace::Workspace::load(root.clone()).unwrap();
    assert_ne!(
        workspace.package_config_identity(),
        changed.package_config_identity()
    );
    assert_ne!(
        second,
        super::aot_cache_key(&changed, &worker, &root.join("sdk")).unwrap()
    );
    fs::write(&config_path, original_config).unwrap();
    let old_key = format!(
        "{}-packages{}",
        second.replacen(
            "-worker",
            &format!(
                "-lock{}-worker",
                crate::digest::digest_bytes(b"packages:\n  second: 2\n")
            ),
            1,
        ),
        workspace.package_config_identity(),
    );
    let artifact = root.join("worker");
    fs::write(&artifact, "artifact").unwrap();
    let (sdk_version, allowed_experiments) = super::aot_sdk_identity(&root.join("sdk")).unwrap();
    let mut metadata = super::shared_cache::AotMetadata {
        format: super::shared_cache::AOT_METADATA_VERSION,
        cache_key: second.clone(),
        sdk_version,
        allowed_experiments,
        package_config: workspace.package_config_identity().into(),
        worker: super::shared_cache::digest_file(&worker).unwrap(),
        executable: super::shared_cache::digest_file(&artifact).unwrap(),
        dependencies: Default::default(),
    };
    let metadata_path = root.join("worker.sdk");
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let current = || {
        super::shared_cache::aot_metadata_is_current(
            &artifact,
            &metadata_path,
            &workspace,
            &root.join("sdk"),
            &worker,
            &second,
        )
    };
    assert!(current());
    metadata.cache_key = old_key;
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    assert!(!current());
    let depfile = root.join("worker.d");
    let dependency = crate::workspace::canonicalize(&worker)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace(' ', "\\ ");
    fs::write(&depfile, format!("out: {dependency}\n")).unwrap();
    let build_metadata = || {
        super::shared_cache::build_aot_metadata(
            &workspace,
            &root.join("sdk"),
            &worker,
            &worker,
            &config_path,
            &depfile,
            &artifact,
            &second,
        )
    };
    assert!(build_metadata().is_ok());
    let original = fs::read(&config_path).unwrap();
    fs::write(
        &config_path,
        r#"{"packages":[],"configVersion":2,"changed":true}"#,
    )
    .unwrap();
    assert!(
        build_metadata()
            .unwrap_err()
            .to_string()
            .contains("changed after workspace preparation")
    );
    fs::write(config_path, original).unwrap();
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(key().is_err());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn cached_aot_validation_rejects_source_and_artifact_edits() {
    let root = std::env::temp_dir().join(format!("aot-digest-validation-{}", std::process::id()));
    fs::create_dir_all(root.join(".dart_tool")).unwrap();
    fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: validation_test\n").unwrap();
    fs::write(
        root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[]}"#,
    )
    .unwrap();
    fs::write(root.join("sdk/version"), "3.13.3").unwrap();
    fs::write(
        root.join("sdk/lib/_internal/allowed_experiments.json"),
        "{}",
    )
    .unwrap();
    let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
    let worker = root.join("worker.dart");
    let artifact = root.join("worker");
    let dep = root.join("dep.dart");
    let metadata_path = root.join("worker.sdk");
    for path in [&worker, &artifact, &dep] {
        fs::write(path, "before").unwrap();
    }
    let (sdk_version, allowed_experiments) = super::aot_sdk_identity(&root.join("sdk")).unwrap();
    let digest = crate::digest::digest_bytes(b"before");
    let metadata = super::shared_cache::AotMetadata {
        format: super::shared_cache::AOT_METADATA_VERSION,
        cache_key: "test".into(),
        sdk_version,
        allowed_experiments,
        package_config: workspace.package_config_identity().to_owned(),
        worker: digest.clone(),
        executable: digest.clone(),
        dependencies: [("workspace:dep.dart".into(), digest)]
            .into_iter()
            .collect(),
    };
    fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let current = || {
        super::shared_cache::aot_metadata_is_current(
            &artifact,
            &metadata_path,
            &workspace,
            &root.join("sdk"),
            &worker,
            "test",
        )
    };
    // Let initial stamps settle before testing the actual reuse path.
    thread::sleep(crate::file_stamp::STAMP_SETTLE + std::time::Duration::from_millis(100));
    assert!(current()); // Full validation creates local digest evidence.
    assert!(current()); // Reuses that evidence.
    let eligible = crate::file_stamp::reusable_devices([root.as_path()]).is_some_and(|devices| {
        [&worker, &artifact, &dep].iter().any(|path| {
            devices.contains(&crate::file_stamp::stamp(path).unwrap()[0])
                && crate::file_stamp::is_settled(
                    &crate::file_stamp::stamp(path).unwrap(),
                    std::time::SystemTime::now(),
                )
        })
    });
    assert_eq!(
        root.join(".dart_tool/build_runner_accelerator/aot-validation-digests-b3.json")
            .is_file(),
        eligible
    );
    let mtime = fs::metadata(&dep).unwrap().modified().unwrap();
    // Separate the rewrite from the cached stamp even on coarse clocks.
    thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(&dep, "after!").unwrap();
    OpenOptions::new()
        .write(true)
        .open(&dep)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    assert!(!current());
    fs::write(&dep, "before").unwrap();
    assert!(current());
    fs::write(&artifact, "cut").unwrap();
    assert!(!current());
    fs::write(&artifact, "before").unwrap();
    assert!(current());
    fs::remove_dir_all(root).unwrap();
}

fn write_kernel_stamp(kernel: &std::path::Path, config_key: String) {
    let stamp = super::shared_cache::KernelStamp {
        format: super::shared_cache::KERNEL_STAMP_VERSION,
        config_key,
        sdk_version: String::new(),
        allowed_experiments: String::new(),
        kernel_digest: String::new(),
        dependencies: Default::default(),
    };
    fs::write(
        kernel.with_extension("dill.config"),
        serde_json::to_string(&stamp).unwrap(),
    )
    .unwrap();
}

fn kernel_config_current(root: &std::path::Path, kernel: &std::path::Path) -> bool {
    super::shared_cache::read_kernel_stamp(kernel)
        .is_some_and(|stamp| super::shared_cache::kernel_stamp_config_is_current(root, &stamp))
}

#[test]
fn kernel_stamp_rejects_changed_effective_configuration() {
    let root = std::env::temp_dir().join(format!("kernel-config-stamp-{}", std::process::id()));
    fs::create_dir_all(root.join(".dart_tool")).unwrap();
    let config = root.join(".dart_tool/package_config.json");
    let kernel = root.join("worker.dill");
    assert!(!kernel_config_current(&root, &kernel));
    let contents = r#"{"configVersion":2,"packages":[{"name":"dep","rootUri":"../dep/"}]}"#;
    fs::write(&config, contents).unwrap();
    write_kernel_stamp(
        &kernel,
        super::shared_cache::kernel_package_config_key(&config).unwrap(),
    );
    assert!(kernel_config_current(&root, &kernel));
    fs::remove_file(kernel.with_extension("dill.config")).unwrap();
    assert!(!kernel_config_current(&root, &kernel));
    write_kernel_stamp(
        &kernel,
        super::shared_cache::kernel_package_config_key(&config).unwrap(),
    );
    fs::write(&config, "experimental configuration").unwrap();
    assert!(!kernel_config_current(&root, &kernel));
    fs::write(&config, contents).unwrap();
    assert!(kernel_config_current(&root, &kernel));
    let alternate = root.join("alternate/.dart_tool");
    fs::create_dir_all(&alternate).unwrap();
    fs::copy(&config, alternate.join("package_config.json")).unwrap();
    fs::write(
        root.join("pubspec.yaml"),
        "name: app\nresolution: workspace\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".dart_tool/pub")).unwrap();
    fs::write(
        root.join(".dart_tool/pub/workspace_ref.json"),
        r#"{"workspaceRoot":"../../alternate"}"#,
    )
    .unwrap();
    assert!(!kernel_config_current(&root, &kernel));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn kernel_stamp_tracks_isolated_configuration_in_child_process() {
    const CHILD: &str = "BRA_TEST_ISOLATED_KERNEL_STAMP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "worker_kernel::tests::kernel_stamp_tracks_isolated_configuration_in_child_process", "--nocapture"])
            .env(CHILD, "1").env(crate::compile_isolation::ENV, "1")
            .status().unwrap().success());
        return;
    }
    assert!(crate::compile_isolation::enabled());
    let root = std::env::temp_dir().join(format!("isolated-kernel-stamp-{}", std::process::id()));
    fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
    let original = root.join(".dart_tool/package_config.json");
    let isolated = root.join(crate::compile_isolation::CONFIG);
    let kernel = root.join("worker.dill");
    fs::write(&original, "original").unwrap();
    fs::write(&isolated, "isolated").unwrap();
    let stamp = kernel.with_extension("dill.config");
    write_kernel_stamp(
        &kernel,
        super::shared_cache::kernel_package_config_key(&original).unwrap(),
    );
    assert!(!kernel_config_current(&root, &kernel));
    write_kernel_stamp(
        &kernel,
        super::shared_cache::kernel_package_config_key(&isolated).unwrap(),
    );
    assert!(kernel_config_current(&root, &kernel));
    fs::write(original, "changed original").unwrap();
    assert!(kernel_config_current(&root, &kernel));
    fs::write(isolated, "changed isolated").unwrap();
    assert!(!kernel_config_current(&root, &kernel));
    fs::remove_file(stamp).unwrap();
    assert!(!kernel_config_current(&root, &kernel));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn kernel_stamp_rejects_sdk_change_and_dependency_content_change() {
    use std::io::Write as _;
    let root = std::env::temp_dir().join(format!("kernel-stamp-validation-{}", std::process::id()));
    fs::create_dir_all(root.join(".dart_tool")).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
    let config = root.join(".dart_tool/package_config.json");
    fs::write(&config, r#"{"configVersion":2,"packages":[]}"#).unwrap();
    for (sdk, version) in [("sdk_a", "3.13.3"), ("sdk_b", "3.14.0")] {
        fs::create_dir_all(root.join(sdk).join("lib/_internal")).unwrap();
        fs::write(root.join(sdk).join("version"), version).unwrap();
        fs::write(
            root.join(sdk)
                .join("lib/_internal/allowed_experiments.json"),
            "{}",
        )
        .unwrap();
    }
    fs::write(root.join("worker.dart"), "worker").unwrap();
    fs::write(root.join("dep.dart"), "before").unwrap();
    let worker = crate::workspace::canonicalize(root.join("worker.dart")).unwrap();
    let dep = crate::workspace::canonicalize(root.join("dep.dart")).unwrap();
    let kernel = root.join("worker.dill");
    let depfile = root.join("worker.dill.d");
    fs::write(&kernel, "kernel").unwrap();
    let escape = |path: &std::path::Path| {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace(' ', "\\ ")
    };
    fs::write(
        &depfile,
        format!("out: {} {}\n", escape(&worker), escape(&dep)),
    )
    .unwrap();
    let key = super::shared_cache::kernel_package_config_key(&config).unwrap();
    // Inputs written after the compile started cannot be stamped: the
    // digest would describe bytes the compiler may never have read.
    assert!(
        super::shared_cache::build_kernel_stamp(
            &root,
            &root.join("sdk_a"),
            &kernel,
            &depfile,
            &key,
            std::time::SystemTime::UNIX_EPOCH,
        )
        .is_err()
    );
    let stamp = super::shared_cache::build_kernel_stamp(
        &root,
        &root.join("sdk_a"),
        &kernel,
        &depfile,
        &key,
        std::time::SystemTime::now(),
    )
    .unwrap();
    fs::write(
        kernel.with_extension("dill.config"),
        serde_json::to_string(&stamp).unwrap(),
    )
    .unwrap();
    let current = |sdk: &str| {
        super::shared_cache::kernel_stamp_is_current(
            &root,
            &root.join(sdk),
            &kernel,
            &depfile,
            &worker,
        )
    };
    assert!(current("sdk_a"));
    // A kernel compiled by another SDK must not be reused: its format
    // version may not load under the selected VM.
    assert!(!current("sdk_b"));
    // Let the digest evidence settle, then change a dependency's
    // contents while restoring its modification time: the mtime-only
    // check this replaces would have reused the stale kernel. The
    // settle window is Unix-only; elsewhere digests are compared
    // directly and a short delay is enough.
    #[cfg(unix)]
    let settle = crate::file_stamp::STAMP_SETTLE + std::time::Duration::from_millis(100);
    #[cfg(not(unix))]
    let settle = std::time::Duration::from_millis(100);
    thread::sleep(settle);
    assert!(current("sdk_a"));
    assert!(current("sdk_a"));
    let mtime = fs::metadata(&dep).unwrap().modified().unwrap();
    thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(&dep, "after!").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&dep)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    assert!(!current("sdk_a"));
    fs::write(&dep, "before").unwrap();
    assert!(current("sdk_a"));
    // The stamp also binds the kernel bytes themselves: a damaged or
    // replaced .dill is not reused.
    fs::write(&kernel, "tampered").unwrap();
    assert!(!current("sdk_a"));
    fs::write(&kernel, "kernel").unwrap();
    assert!(current("sdk_a"));
    // Stamps written before the format carried this evidence are
    // treated as stale, not parsed leniently.
    let mut plain = std::fs::File::create(kernel.with_extension("dill.config")).unwrap();
    plain.write_all(key.as_bytes()).unwrap();
    drop(plain);
    assert!(!current("sdk_a"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn prewarm_helper_uses_original_package_even_when_compiler_copies_only_lib() {
    let root =
        std::env::temp_dir().join(format!("prewarm-original-package-{}", std::process::id()));
    let original = root.join("original");
    fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
    fs::create_dir_all(original.join("bin")).unwrap();
    let helper = original.join("bin/prewarm_analysis.dart");
    fs::write(&helper, "void main() {}\n").unwrap();
    fs::write(root.join(".dart_tool/package_config.json"), serde_json::to_vec(&serde_json::json!({"packages":[{"name":"build_runner_accelerator","rootUri":crate::runner_compatibility::file_uri(&original)}]})).unwrap()).unwrap();
    fs::write(
        root.join(".dart_tool/build_runner_accelerator/runner-package_config.json"),
        r#"{"packages":[{"name":"build_runner_accelerator","rootUri":"missing-copy/"}]}"#,
    )
    .unwrap();
    assert_eq!(super::prewarm_script_path(&root), Some(helper));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn early_worker_compile_panics_are_caught() {
    let result = catch_worker_compile_panic(|| -> std::io::Result<PathBuf> {
        panic!("injected worker compile panic");
    });
    assert!(result.is_err());
}

#[test]
fn depfile_parser_handles_continuations_and_escaped_spaces() {
    let depfile = concat!(
        "/tmp/worker.dill: /tmp/package_config.json /tmp/path\\ with\\ spaces.dart \\\n",
        " /tmp/other.dart\n",
    );
    let dependencies = parse_depfile_dependencies(depfile).expect("dependencies");
    assert_eq!(
        dependencies,
        vec![
            PathBuf::from("/tmp/package_config.json"),
            PathBuf::from("/tmp/path with spaces.dart"),
            PathBuf::from("/tmp/other.dart"),
        ]
    );
}

#[test]
#[cfg(unix)]
fn aot_sdk_bin_supports_subprocesses_and_sdk_reselection() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("aot-sdk-bin-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let facade = root.join("facade");
    fs::create_dir_all(facade.join("bin")).unwrap();
    fs::write(facade.join("bin/worker"), "worker").unwrap();
    fs::write(facade.join("bin/preserved"), "physical").unwrap();
    std::os::unix::fs::symlink(root.join("unmanaged"), facade.join("bin/unmanaged")).unwrap();
    for version in ["first", "second"] {
        let sdk = root.join(version);
        fs::create_dir_all(sdk.join("bin/snapshots")).unwrap();
        fs::write(sdk.join("bin/snapshots/compiler"), version).unwrap();
        if version == "first" {
            fs::write(sdk.join("bin/obsolete"), "old SDK").unwrap();
            fs::write(sdk.join("bin/preserved_link"), "old SDK").unwrap();
        }
        fs::write(
            sdk.join("bin/dart"),
            "#!/bin/sh\ncat \"$(dirname \"$0\")/snapshots/compiler\"\n",
        )
        .unwrap();
        fs::set_permissions(sdk.join("bin/dart"), fs::Permissions::from_mode(0o755)).unwrap();
        link_sdk_bin(&sdk, &facade).unwrap();
        link_sdk_bin(&sdk, &facade).unwrap();
        let result = Command::new(facade.join("bin/dart")).output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, version.as_bytes());
        if version == "first" {
            // Obsolete SDK links must disappear even if their target was
            // removed before reselection.
            fs::remove_file(sdk.join("bin/obsolete")).unwrap();
            fs::remove_file(facade.join("bin/preserved_link")).unwrap();
            fs::write(facade.join("bin/preserved_link"), "user replacement").unwrap();
        } else {
            assert!(fs::symlink_metadata(facade.join("bin/obsolete")).is_err());
            assert_eq!(
                fs::read(facade.join("bin/preserved_link")).unwrap(),
                b"user replacement"
            );
        }
    }
    assert_eq!(fs::read(facade.join("bin/worker")).unwrap(), b"worker");
    assert_eq!(fs::read(facade.join("bin/preserved")).unwrap(), b"physical");
    assert_eq!(
        fs::read_link(facade.join("bin/unmanaged")).unwrap(),
        root.join("unmanaged")
    );
    let registry = || -> Vec<PathBuf> {
        serde_json::from_slice(&fs::read(facade.join("sdk-bin-links.json")).unwrap()).unwrap()
    };
    let mut expected = vec![
        root.join("second/bin/dart"),
        root.join("second/bin/snapshots"),
    ];
    expected.sort();
    assert_eq!(registry(), expected, "SDK history must not remain owned");
    // A user can recreate a formerly managed link after its removal. It
    // must stay unmanaged even when it points to that old SDK's bin path.
    let user_target = root.join("first/bin/obsolete");
    std::os::unix::fs::symlink(&user_target, facade.join("bin/obsolete")).unwrap();
    link_sdk_bin(&root.join("second"), &facade).unwrap();
    assert_eq!(
        fs::read_link(facade.join("bin/obsolete")).unwrap(),
        user_target
    );
    assert_eq!(registry(), expected);
    // A conflicting physical entry must be rejected, never overwritten.
    fs::remove_file(facade.join("bin/dart")).unwrap();
    fs::write(facade.join("bin/dart"), "owned").unwrap();
    assert!(link_sdk_bin(&root.join("second"), &facade).is_err());
    assert_eq!(fs::read(facade.join("bin/dart")).unwrap(), b"owned");
    assert_eq!(registry(), vec![root.join("second/bin/snapshots")]);
    // A partially successful SDK switch retains active links, but neither
    // removed SDK paths nor a failed physical-file conflict stay owned.
    let third = root.join("third");
    fs::create_dir_all(third.join("bin")).unwrap();
    fs::write(third.join("bin/a_tool"), "new SDK").unwrap();
    fs::write(third.join("bin/z_conflict"), "new SDK").unwrap();
    fs::write(facade.join("bin/z_conflict"), "user file").unwrap();
    assert!(link_sdk_bin(&third, &facade).is_err());
    assert_eq!(registry(), vec![third.join("bin/a_tool")]);
    assert_eq!(
        fs::read(facade.join("bin/z_conflict")).unwrap(),
        b"user file"
    );
    assert_eq!(
        fs::read_link(facade.join("bin/obsolete")).unwrap(),
        user_target
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn sdk_bin_registry_serializes_processes() {
    const CHILD_ROOT: &str = "BUILD_RUNNER_ACCELERATOR_TEST_SDK_LINK_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        fs::write(root.join("started"), b"started").unwrap();
        link_sdk_bin(&root.join("sdk"), &root.join("facade")).unwrap();
        return;
    }
    let root = std::env::temp_dir().join(format!("sdk-bin-process-lock-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("sdk/bin")).unwrap();
    fs::create_dir_all(root.join("facade/bin")).unwrap();
    fs::write(root.join("sdk/bin/dart"), b"SDK").unwrap();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("facade/sdk-bin-links.lock"))
        .unwrap();
    lock.lock().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "worker_kernel::tests::sdk_bin_registry_serializes_processes",
            "--nocapture",
        ])
        .env(CHILD_ROOT, &root)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !root.join("started").exists() && std::time::Instant::now() < deadline {
        assert!(child.try_wait().unwrap().is_none());
        thread::sleep(std::time::Duration::from_millis(10));
    }
    if !root.join("started").exists() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("SDK registry child did not start");
    }
    thread::sleep(std::time::Duration::from_millis(100));
    let blocked = child.try_wait().unwrap().is_none();
    let untouched = !root.join("facade/sdk-bin-links.json").exists()
        && fs::symlink_metadata(root.join("facade/bin/dart")).is_err();
    drop(lock);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        thread::sleep(std::time::Duration::from_millis(10));
    }
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert!(
        blocked && untouched,
        "another process must not mutate a locked registry"
    );
    assert!(status.success());
    assert_eq!(
        fs::read_link(root.join("facade/bin/dart")).unwrap(),
        root.join("sdk/bin/dart")
    );
    let owned: Vec<PathBuf> =
        serde_json::from_slice(&fs::read(root.join("facade/sdk-bin-links.json")).unwrap()).unwrap();
    assert_eq!(owned, vec![root.join("sdk/bin/dart")]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn background_lock_is_single_flight() {
    let path = std::env::temp_dir().join(format!(
        "build-runner-accelerator-lock-{}",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    let gate = Arc::new(Barrier::new(8));
    let handles = (0..8)
        .map(|_| {
            let gate = Arc::clone(&gate);
            let path = path.clone();
            thread::spawn(move || {
                gate.wait();
                acquire_background_aot_lock(&path, AotCompileLockOwner::Helper).unwrap()
            })
        })
        .collect::<Vec<_>>();
    let locks: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    let owners = locks.iter().filter(|lock| lock.is_some()).count();
    assert_eq!(owners, 1);
    drop(locks);
    assert!(!path.exists());
}

#[test]
fn fresh_background_lock_is_not_stale() {
    let path = std::env::temp_dir().join(format!(
        "build-runner-accelerator-fresh-lock-{}",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .unwrap();
    assert!(!background_aot_lock_is_stale(&path));
    let _ = fs::remove_file(path);
}

static PREWARM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn aot_wait_retries_share_the_deadline() {
    let root = std::env::temp_dir().join(format!(
        "build-runner-accelerator-wait-deadline-{}",
        std::process::id()
    ));
    fs::create_dir_all(root.join(".dart_tool")).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: wait_test\n").unwrap();
    fs::write(
        root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[]}"#,
    )
    .unwrap();
    let context = super::compile::AotContext {
        workspace: crate::workspace::Workspace::load(root.clone()).unwrap(),
        sdk_root: root.join("sdk"),
        worker_path: root.join("worker.dart"),
        worker_digest: "unused".to_owned(),
        cache_key: "wait-deadline-test".to_owned(),
        aot_sdk_root: root.join("aot-sdk"),
        aot_path: root.join("aot-sdk/bin/worker"),
        depfile_path: root.join("aot-sdk/bin/worker.d"),
        sdk_metadata_path: root.join("aot-sdk/bin/worker.sdk"),
    };
    // A script stays pinned even if an AOT compile finishes mid-session.
    assert!(
        pinned_worker_artifact_is_current(
            &context.workspace,
            "unused",
            "unused.dart",
            &WorkerArtifact::Script,
        )
        .unwrap()
    );
    let lock_path = root.join(super::AOT_COMPILE_LOCK_NAME);
    let _lock = acquire_background_aot_lock(&lock_path, AotCompileLockOwner::Compile)
        .unwrap()
        .expect("fresh compile lock must be acquired");
    let deadline = std::time::Instant::now();
    for _ in 0..2 {
        assert!(
            super::lock::wait_for_aot_winner(&context, &lock_path, None, deadline)
                .unwrap()
                .is_none()
        );
    }
    assert!(deadline.elapsed() < std::time::Duration::from_secs(1));
    assert!(lock_path.is_file());
    drop(_lock);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn analysis_prewarm_spawn_is_single_flight() {
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    ANALYSIS_PREWARM_ACTIVE.store(true, Ordering::SeqCst);
    assert!(spawn_analysis_prewarm(Path::new("/nonexistent"), "dart", "test").is_none());
    ANALYSIS_PREWARM_ACTIVE.store(false, Ordering::SeqCst);
}

#[test]
fn analysis_prewarm_missing_package_config_releases_flag() {
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    let root = std::env::temp_dir().join(format!(
        "build-runner-accelerator-prewarm-{}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    assert!(spawn_analysis_prewarm(&root, "dart", "test").is_none());
    assert!(!ANALYSIS_PREWARM_ACTIVE.load(Ordering::SeqCst));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn analysis_prewarm_enabled_follows_env() {
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    let name = "BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM";
    let saved = std::env::var_os(name);
    // SAFETY: env mutation is unsafe in edition 2024; PREWARM_TEST_LOCK
    // serializes every test in this module that touches the environment.
    unsafe {
        std::env::remove_var(name);
        assert!(analysis_prewarm_enabled());
        std::env::set_var(name, "0");
        assert!(!analysis_prewarm_enabled());
        std::env::set_var(name, "off");
        assert!(!analysis_prewarm_enabled());
        match saved {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

#[test]
fn analysis_prewarm_package_root_args_relativizes_workspace_members() {
    let root = Path::new("/tmp/workspace");
    let args = super::analysis_prewarm_package_root_args(
        root,
        &[
            root.to_path_buf(),
            root.join("packages/a"),
            root.join("b"),
            PathBuf::from("/other/pkg"),
        ],
    );
    assert_eq!(
        args,
        vec![
            PathBuf::from("."),
            PathBuf::from("packages/a"),
            PathBuf::from("b"),
            PathBuf::from("/other/pkg"),
        ]
    );
}

#[test]
fn analysis_prewarm_plan_skips_member_sweep_in_workspace_mode_by_default() {
    let root = Path::new("/tmp/workspace");
    let members = [root.join("a"), root.join("b")];

    // Single-package default keeps the full default directory sweep.
    let single = super::plan_analysis_prewarm(root, None, 4, None, None, &[]);
    assert_eq!(single.dirs, None);
    assert!(!single.sdk_summary_only);
    assert_eq!(single.shards, 4);
    assert!(single.package_roots.is_empty());

    // Workspace default warms only the SDK summary on a single shard.
    let ws_default = super::plan_analysis_prewarm(root, None, 4, None, None, &members);
    assert_eq!(ws_default.dirs.as_deref(), Some("none"));
    assert!(ws_default.sdk_summary_only);
    assert_eq!(ws_default.shards, 1);
    assert!(ws_default.package_roots.is_empty());

    // Single-core automatic default (default_jobs == 0) still runs 1 shard for
    // SDK-summary-only workspace warming, while single-package source sweep
    // stays at 0 to avoid contending on a single core.
    let ws_single_core = super::plan_analysis_prewarm(root, None, 0, None, None, &members);
    assert_eq!(ws_single_core, ws_default);
    let single_one_core = super::plan_analysis_prewarm(root, None, 0, None, None, &[]);
    assert!(!single_one_core.sdk_summary_only);
    assert_eq!(single_one_core.shards, 0);

    // Blank env value behaves like unset in both modes.
    let ws_blank = super::plan_analysis_prewarm(root, None, 4, None, Some("   "), &members);
    assert_eq!(ws_blank, ws_default);
    let single_blank = super::plan_analysis_prewarm(root, None, 4, None, Some("  "), &[]);
    assert_eq!(single_blank, single);

    // Explicit env dirs opt workspace mode into sweeping each member package.
    let ws_opt_in = super::plan_analysis_prewarm(root, None, 4, None, Some("lib"), &members);
    assert_eq!(ws_opt_in.dirs.as_deref(), Some("lib"));
    assert!(!ws_opt_in.sdk_summary_only);
    assert_eq!(ws_opt_in.shards, 4);
    assert_eq!(
        ws_opt_in.package_roots,
        vec![PathBuf::from("a"), PathBuf::from("b")]
    );

    // Explicit jobs override the automatic default for source sweeps, while
    // SDK-summary-only mode stays capped at 1 shard for any non-zero count.
    let ws_opt_in_jobs =
        super::plan_analysis_prewarm(root, Some(2), 0, None, Some("lib"), &members);
    assert_eq!(ws_opt_in_jobs.shards, 2);
    let ws_summary_jobs = super::plan_analysis_prewarm(root, Some(4), 0, None, None, &members);
    assert_eq!(ws_summary_jobs.shards, 1);

    // Mixed dirs containing a real directory still sweep.
    let ws_mixed = super::plan_analysis_prewarm(root, None, 3, None, Some("none, lib"), &members);
    assert!(!ws_mixed.sdk_summary_only);
    assert_eq!(ws_mixed.shards, 3);
    assert_eq!(ws_mixed.package_roots.len(), 2);

    // Explicit "none" keeps SDK-summary-only mode in single-package and workspace runs.
    let single_none = super::plan_analysis_prewarm(root, None, 4, None, Some(" none , "), &[]);
    assert!(single_none.sdk_summary_only);
    assert_eq!(single_none.shards, 1);
    let ws_none = super::plan_analysis_prewarm(root, None, 4, None, Some("none"), &members);
    assert!(ws_none.sdk_summary_only);
    assert_eq!(ws_none.shards, 1);
    assert!(ws_none.package_roots.is_empty());

    // Explicit caller dirs (e.g. SDK summary helper) override env dirs.
    let explicit =
        super::plan_analysis_prewarm(root, Some(1), 4, Some("none"), Some("lib"), &members);
    assert_eq!(explicit.dirs.as_deref(), Some("none"));
    assert!(explicit.sdk_summary_only);
    assert_eq!(explicit.shards, 1);
    assert!(explicit.package_roots.is_empty());

    // Explicit JOBS=0 disables spawning even in SDK-summary-only mode.
    let disabled = super::plan_analysis_prewarm(root, Some(0), 4, None, None, &members);
    assert_eq!(disabled.shards, 0);
}

#[test]
fn aot_compile_lock_active_reflects_presence_and_staleness() {
    let dir = crate::test_support::TempDir::new("lock-active");
    let root = dir.path();
    let state = root.join(".dart_tool/build_runner_accelerator");
    fs::create_dir_all(&state).unwrap();
    assert!(!super::aot_compile_lock_is_active(root));
    let lock = state.join(super::AOT_COMPILE_LOCK_NAME);
    fs::write(&lock, "pid=1\n").unwrap();
    assert!(super::aot_compile_lock_is_active(root));
    let expired = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    OpenOptions::new()
        .write(true)
        .open(&lock)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(expired))
        .unwrap();
    assert!(!super::aot_compile_lock_is_active(root));
}

#[test]
fn compile_lock_owner_roundtrips_and_rejects_unknown() {
    let dir = crate::test_support::TempDir::new("lock-owner-roundtrip");
    let lock_path = dir.path().join(super::AOT_COMPILE_LOCK_NAME);
    for owner in [
        AotCompileLockOwner::Helper,
        AotCompileLockOwner::Prewarm,
        AotCompileLockOwner::Compile,
    ] {
        let lock = acquire_background_aot_lock(&lock_path, owner)
            .unwrap()
            .expect("lock acquisition must succeed");
        assert_eq!(
            read_aot_compile_lock_owner(&lock_path).unwrap(),
            Some(owner)
        );
        let metadata = super::read_regular_aot_compile_lock_metadata(&lock_path)
            .unwrap()
            .expect("lock metadata must parse");
        assert_eq!(metadata.owner, owner);
        assert_eq!(metadata.token.as_deref(), Some(lock.token()));
        drop(lock);
        assert!(!lock_path.exists());
    }
    for payload in [
        "pid=123\n",
        "",
        "pid=123\nowner=other\n",
        "owner=helper\nowner=prewarm\n",
        "pid=123\nowner=helper\ntoken=a\ntoken=b\n",
        "pid=123\nowner=helper\ntoken=\n",
        "pid=123\nowner=helper\ntoken=bad token\n",
    ] {
        fs::write(&lock_path, payload).unwrap();
        assert_eq!(
            read_aot_compile_lock_owner(&lock_path).unwrap(),
            None,
            "expected unknown owner for {payload:?}"
        );
    }
}

#[test]
fn background_lock_drop_preserves_newer_generation_and_foreign_locks() {
    let dir = crate::test_support::TempDir::new("lock-drop-generation");
    let lock_path = dir.path().join(super::AOT_COMPILE_LOCK_NAME);

    // Generation 1 acquires the lock.
    let gen1 = acquire_background_aot_lock(&lock_path, AotCompileLockOwner::Helper)
        .unwrap()
        .expect("gen1 acquisition must succeed");
    let gen1_token = gen1.token().to_owned();

    // Simulate stale recovery removing gen1's file and gen2 acquiring a new lock.
    fs::remove_file(&lock_path).unwrap();
    let gen2 = acquire_background_aot_lock(&lock_path, AotCompileLockOwner::Helper)
        .unwrap()
        .expect("gen2 acquisition must succeed");
    let gen2_token = gen2.token().to_owned();
    assert_ne!(gen1_token, gen2_token);

    // Dropping the stale gen1 guard must NOT remove gen2's lock file.
    drop(gen1);
    assert!(lock_path.is_file());
    let on_disk = super::read_regular_aot_compile_lock_metadata(&lock_path)
        .unwrap()
        .expect("gen2 lock must remain intact");
    assert_eq!(on_disk.token.as_deref(), Some(gen2_token.as_str()));

    // Dropping a guard whose token does not match a legacy (tokenless) lock must not remove it.
    drop(gen2);
    assert!(!lock_path.exists());
    fs::write(&lock_path, "pid=999\nowner=prewarm\n").unwrap();
    let foreign_guard = super::BackgroundAotLock::from_verified(lock_path.clone(), gen1_token);
    drop(foreign_guard);
    assert!(lock_path.is_file());
    fs::remove_file(&lock_path).unwrap();

    // Handing off a lock leaves it on disk until the verified child guard drops.
    let handed = acquire_background_aot_lock(&lock_path, AotCompileLockOwner::Prewarm)
        .unwrap()
        .expect("hand-off acquisition must succeed");
    let handed_token = handed.token().to_owned();
    handed.hand_off();
    assert!(lock_path.is_file());
    let child_guard = super::BackgroundAotLock::from_verified(lock_path.clone(), handed_token);
    drop(child_guard);
    assert!(!lock_path.exists());
}

#[test]
fn acquire_background_aot_lock_falls_back_when_hard_link_unsupported() {
    let dir = crate::test_support::TempDir::new("lock-hardlink-fallback");
    let lock_path = dir.path().join(super::AOT_COMPILE_LOCK_NAME);
    let lock = super::acquire_background_aot_lock_with(
        &lock_path,
        AotCompileLockOwner::Helper,
        |_src, _dst| Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
    )
    .unwrap()
    .expect("direct fallback acquisition must succeed");
    let metadata = super::read_regular_aot_compile_lock_metadata(&lock_path)
        .unwrap()
        .expect("fallback lock metadata must parse");
    assert_eq!(metadata.owner, AotCompileLockOwner::Helper);
    assert_eq!(metadata.token.as_deref(), Some(lock.token()));
    // Second acquisition while held still sees contention.
    assert!(
        super::acquire_background_aot_lock_with(
            &lock_path,
            AotCompileLockOwner::Helper,
            |_src, _dst| Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        )
        .unwrap()
        .is_none()
    );
    drop(lock);
    assert!(!lock_path.exists());
}

#[test]
fn helper_exits_cleanly_and_releases_lock_when_worker_absent() {
    let dir = crate::test_support::TempDir::new("helper-missing-worker");
    let root = crate::workspace::canonicalize(dir.path()).unwrap();
    let generated = root.join(".dart_tool/build_runner_accelerator");
    fs::create_dir_all(&generated).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: helper_missing_worker\n").unwrap();
    fs::write(
        root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[]}"#,
    )
    .unwrap();
    let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
    let lock_path = generated.join(super::AOT_COMPILE_LOCK_NAME);
    let lock = acquire_background_aot_lock(&lock_path, AotCompileLockOwner::Helper)
        .unwrap()
        .expect("helper lock acquisition must succeed");

    // Worker file does not exist on disk (e.g. removed during manifest regeneration).
    assert!(!worker.exists());
    let root_str = root.to_string_lossy().into_owned();
    let worker_str = worker.to_string_lossy().into_owned();
    let options = crate::cli::Options::parse(
        ["prewarm", "--root", &root_str, "--worker", &worker_str]
            .into_iter()
            .map(str::to_owned),
    )
    .unwrap();
    crate::frontend::run_aot_prewarm(
        &options,
        crate::frontend::PrewarmExecution::Helper {
            owned_lock: Some(lock.path()),
        },
    )
    .expect("helper must exit cleanly when worker entrypoint is absent");
    // Must not have demoted to User and regenerated the worker or manifest.
    assert!(!worker.exists());
    assert!(!generated.join("builder-manifest.json").exists());

    // Direct `prewarm_worker_aot` as helper also returns Ok(None) if worker is absent.
    let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
    assert_eq!(
        super::prewarm_worker_aot(&workspace, "dart", &worker_str, true, Some(lock.path()))
            .unwrap(),
        None
    );

    drop(lock);
    assert!(!lock_path.exists());
}

#[test]
fn early_worker_kind_selection_matrix() {
    use super::policy::AotRequest;
    use super::select_early_worker_kind;

    // Workspace participant + Unix + regular build + Synchronous + shared cache => KernelFirst.
    assert_eq!(
        select_early_worker_kind(
            AotRequest::Synchronous,
            false,
            true,
            false,
            true,
            true,
            true
        ),
        Some(EarlyWorkerKind::KernelFirst)
    );
    // Single package keeps early Aot.
    assert_eq!(
        select_early_worker_kind(
            AotRequest::Synchronous,
            false,
            true,
            false,
            false,
            true,
            true
        ),
        Some(EarlyWorkerKind::Aot)
    );
    // Missing shared cache keeps synchronous early Aot.
    assert_eq!(
        select_early_worker_kind(
            AotRequest::Synchronous,
            false,
            true,
            false,
            true,
            false,
            true
        ),
        Some(EarlyWorkerKind::Aot)
    );
    // Non-Unix keeps synchronous early Aot.
    assert_eq!(
        select_early_worker_kind(
            AotRequest::Synchronous,
            false,
            true,
            false,
            true,
            true,
            false
        ),
        Some(EarlyWorkerKind::Aot)
    );
    // Non-regular build (prewarm / plan-only) keeps early Aot.
    assert_eq!(
        select_early_worker_kind(
            AotRequest::Synchronous,
            false,
            false,
            false,
            true,
            true,
            true
        ),
        Some(EarlyWorkerKind::Aot)
    );
    // Force always keeps early Aot, even in a workspace.
    assert_eq!(
        select_early_worker_kind(AotRequest::Force, false, true, false, true, true, true),
        Some(EarlyWorkerKind::Aot)
    );
    // Background (watch) never runs early compilation.
    assert_eq!(
        select_early_worker_kind(AotRequest::Background, false, true, false, true, true, true),
        None
    );
    // Force-JIT keeps early Kernel on regular builds only.
    assert_eq!(
        select_early_worker_kind(AotRequest::Disabled, false, true, true, true, true, true),
        Some(EarlyWorkerKind::Kernel)
    );
    assert_eq!(
        select_early_worker_kind(AotRequest::Disabled, false, false, true, true, true, true),
        None
    );
    assert_eq!(
        select_early_worker_kind(AotRequest::Disabled, false, true, false, true, true, true),
        None
    );
    // Explicit artifact overrides disable early compilation.
    assert_eq!(
        select_early_worker_kind(AotRequest::Synchronous, true, true, false, true, true, true),
        None
    );
    assert_eq!(
        select_early_worker_kind(AotRequest::Force, true, true, false, true, true, true),
        None
    );
}

#[test]
fn aot_metadata_stability_check_rejects_modified_dependency_and_skips_snapshots() {
    let dir = crate::test_support::TempDir::new("aot-stability-check");
    let root = crate::workspace::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join(".dart_tool")).unwrap();
    fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
    fs::write(root.join("pubspec.yaml"), "name: stability_test\n").unwrap();
    fs::write(
        root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[]}"#,
    )
    .unwrap();
    fs::write(root.join("sdk/version"), "3.13.3").unwrap();
    fs::write(
        root.join("sdk/lib/_internal/allowed_experiments.json"),
        "{}",
    )
    .unwrap();
    let sdk_file = root.join("sdk/lib/core.dart");
    fs::write(&sdk_file, "// sdk\n").unwrap();
    let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
    let worker = root.join("worker.dart");
    let source_snapshot = root.join("._worker-aot-source-test.dart");
    let dep = root.join("dep.dart");
    let artifact = root.join("worker");
    let config_snapshot = super::compile::CompilerConfigSnapshot::create(&workspace).unwrap();
    fs::write(&worker, "// worker\n").unwrap();
    fs::write(&source_snapshot, "// worker\n").unwrap();
    fs::write(&dep, "// before\n").unwrap();
    fs::write(&artifact, "binary").unwrap();

    let escape = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace(' ', "\\ ")
    };
    let depfile = root.join("worker.d");
    fs::write(
        &depfile,
        format!(
            "out: {} {} {} {}\n",
            escape(&source_snapshot),
            escape(&dep),
            escape(&config_snapshot.path),
            escape(&sdk_file),
        ),
    )
    .unwrap();

    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    let set_mtime = |path: &Path, time: std::time::SystemTime| {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
    };
    // Make snapshots and SDK newer than compile_started, while dep is older: must pass.
    let compile_started = std::time::SystemTime::now();
    set_mtime(&dep, past);
    set_mtime(&source_snapshot, future);
    set_mtime(&config_snapshot.path, future);
    set_mtime(&sdk_file, future);
    let outcome = super::shared_cache::build_aot_metadata_checked(
        &workspace,
        &root.join("sdk"),
        &worker,
        &source_snapshot,
        &config_snapshot.path,
        &depfile,
        &artifact,
        "stability-key",
        Some((compile_started, Some(&source_snapshot))),
    )
    .unwrap();
    assert!(matches!(
        outcome,
        super::shared_cache::AotMetadataOutcome::Ready(_)
    ));

    // A non-snapshot dependency modified within the settle window before
    // compile_started (including coarse-timestamp FS jitter) must be rejected.
    for delta in [
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(2),
    ] {
        set_mtime(&dep, compile_started - delta);
        let outcome = super::shared_cache::build_aot_metadata_checked(
            &workspace,
            &root.join("sdk"),
            &worker,
            &source_snapshot,
            &config_snapshot.path,
            &depfile,
            &artifact,
            "stability-key",
            Some((compile_started, Some(&source_snapshot))),
        )
        .unwrap();
        assert!(matches!(
            outcome,
            super::shared_cache::AotMetadataOutcome::UnstableDependency(path) if path == dep
        ));
    }

    // A non-snapshot dependency modified at or after compile_started must be rejected.
    set_mtime(&dep, compile_started);
    let outcome = super::shared_cache::build_aot_metadata_checked(
        &workspace,
        &root.join("sdk"),
        &worker,
        &source_snapshot,
        &config_snapshot.path,
        &depfile,
        &artifact,
        "stability-key",
        Some((compile_started, Some(&source_snapshot))),
    )
    .unwrap();
    assert!(matches!(
        outcome,
        super::shared_cache::AotMetadataOutcome::UnstableDependency(path) if path == dep
    ));

    // A deleted dependency must also be treated as unstable.
    fs::remove_file(&dep).unwrap();
    let outcome = super::shared_cache::build_aot_metadata_checked(
        &workspace,
        &root.join("sdk"),
        &worker,
        &source_snapshot,
        &config_snapshot.path,
        &depfile,
        &artifact,
        "stability-key",
        Some((compile_started, Some(&source_snapshot))),
    )
    .unwrap();
    assert!(matches!(
        outcome,
        super::shared_cache::AotMetadataOutcome::UnstableDependency(_)
    ));
}

#[cfg(unix)]
#[test]
fn shared_only_helper_isolates_local_aot_sdk_and_skips_unstable_publish() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    let dir = crate::test_support::TempDir::new("shared-only-helper");
    let root = crate::workspace::canonicalize(dir.path()).unwrap();
    let shared_cache = root.join("shared-cache");
    let saved_cache = std::env::var_os("BUILD_RUNNER_ACCELERATOR_CACHE");
    let saved_dart_sdk = std::env::var_os("DART_SDK");
    let saved_worker_aot = std::env::var_os("BUILD_RUNNER_ACCELERATOR_WORKER_AOT");
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", &shared_cache);
        std::env::remove_var("DART_SDK");
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", "1");
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(root.join("sdk/bin")).unwrap();
        fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
        fs::write(
            root.join("pubspec.yaml"),
            "name: helper_test\nworkspace:\n  - a\n",
        )
        .unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .unwrap();
        fs::write(root.join("sdk/version"), "3.13.3").unwrap();
        fs::write(
            root.join("sdk/lib/_internal/allowed_experiments.json"),
            "{}",
        )
        .unwrap();

        let dep = root.join("dep.dart");
        fs::write(&dep, "// dep v1\n").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        OpenOptions::new()
            .write(true)
            .open(&dep)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(past))
            .unwrap();

        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        let touch_marker = root.join("touch-dep-during-compile");
        let v1_gate_enabled = root.join("v1-gate-enabled");
        let v1_started = root.join("v1-started");
        let v1_release = root.join("v1-release");

        // Fake `dart compile exe` that embeds the catalog tag into an executable
        // script and supports deterministic start-notification + release waiting
        // for the v1 catalog to reproduce the concurrent publish/restore order.
        let fake_dart = root.join("sdk/bin/dart");
        fs::write(
            &fake_dart,
            format!(
                r#"#!/bin/sh
depfile=""
out=""
src=""
while [ $# -gt 0 ]; do
  case "$1" in
    --depfile=*) depfile="${{1#--depfile=}}" ;;
    -o) shift; out="$1" ;;
    *.dart) src="$1" ;;
  esac
  shift
done
tag="unknown"
if grep -Fq 'catalog v1' "$src"; then
  tag="worker-v1"
elif grep -Fq 'catalog v2' "$src"; then
  tag="worker-v2"
elif grep -Fq 'catalog v3' "$src"; then
  tag="worker-v3"
fi
if [ "$tag" = "worker-v1" ] && [ -f "{v1_gate}" ]; then
  printf 'started\n' > "{v1_started}"
  waited=0
  while [ ! -f "{v1_release}" ] && [ "$waited" -lt 250 ]; do
    sleep 0.02
    waited=$((waited + 1))
  done
fi
if [ -f "{touch}" ]; then
  printf '// dep edited during compile\n' > "{dep}"
fi
printf '#!/bin/sh\nprintf "%s\\n"\n' "$tag" > "$out"
chmod +x "$out"
esc() {{
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/ /\\ /g'
}}
printf '%s: %s %s\n' "$(esc "$out")" "$(esc "$src")" "$(esc "{dep}")" > "$depfile"
"#,
                v1_gate = v1_gate_enabled.display(),
                v1_started = v1_started.display(),
                v1_release = v1_release.display(),
                touch = touch_marker.display(),
                dep = dep.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_dart, fs::Permissions::from_mode(0o755)).unwrap();

        let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
        let dart_str = fake_dart.to_string_lossy().into_owned();
        let worker_str = worker.to_string_lossy().into_owned();
        let helper_mode = super::compile::AotCompileMode {
            lock_owner: AotCompileLockOwner::Helper,
            is_helper: true,
            shared_only: true,
            owned_lock: None,
        };

        // 1. Pre-publish v2 via shared-only helper and verify it never creates `aot-sdk/`.
        fs::write(&worker, "// catalog v2\n").unwrap();
        let published_v2 = super::compile::prepare_worker_aot_with_mode(
            &workspace,
            &dart_str,
            &worker_str,
            helper_mode,
        )
        .unwrap()
        .expect("v2 helper compile should publish to shared cache");
        assert!(published_v2.starts_with(&shared_cache));
        assert!(published_v2.is_file());
        assert!(
            !root
                .join(".dart_tool/build_runner_accelerator/aot-sdk")
                .exists(),
            "shared-only helper must not create or mutate workspace-local aot-sdk"
        );

        // 2. Concurrent old-helper vs new-foreground regression in exact order:
        //    (a) v1 helper snapshots v1 and pauses mid-compile;
        //    (b) foreground switches to v2, restores + validates v2 from shared cache;
        //    (c) v1 helper is released and completes its publish;
        //    (d) foreground's verified v2 executable still executes as v2.
        fs::write(&worker, "// catalog v1\n").unwrap();
        fs::write(&v1_gate_enabled, b"1").unwrap();
        let helper_workspace = workspace.clone();
        let helper_dart = dart_str.clone();
        let helper_worker = worker_str.clone();
        let v1_thread = std::thread::spawn(move || {
            super::compile::prepare_worker_aot_with_mode(
                &helper_workspace,
                &helper_dart,
                &helper_worker,
                helper_mode,
            )
        });
        let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !v1_started.is_file() {
            assert!(
                std::time::Instant::now() < start_deadline,
                "v1 helper did not enter compilation"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Foreground now builds v2 and restores v2 into workspace-local aot-sdk while v1 compiles.
        fs::write(&worker, "// catalog v2\n").unwrap();
        let fg_artifact =
            super::resolve_worker_artifact(&workspace, &dart_str, &worker_str, true).unwrap();
        let WorkerArtifact::Aot(v2_local_path) = fg_artifact else {
            panic!("expected foreground to restore v2 AOT from shared cache, got {fg_artifact:?}");
        };
        let before_release = std::process::Command::new(&v2_local_path).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&before_release.stdout).trim(),
            "worker-v2"
        );

        // Release v1 helper so it finishes compiling and publishes after v2 was restored/verified.
        fs::write(&v1_release, b"1").unwrap();
        let published_v1 = v1_thread
            .join()
            .unwrap()
            .unwrap()
            .expect("v1 helper should finish publishing to its own shared slot");
        assert!(published_v1.starts_with(&shared_cache));
        assert_ne!(published_v1, published_v2);

        // Foreground's verified v2 worker path must remain untouched and execute as v2.
        let after_release = std::process::Command::new(&v2_local_path).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&after_release.stdout).trim(),
            "worker-v2",
            "v1 helper publish must not overwrite foreground's verified v2 worker"
        );
        assert!(
            pinned_worker_artifact_is_current(
                &workspace,
                &dart_str,
                &worker_str,
                &WorkerArtifact::Aot(v2_local_path),
            )
            .unwrap()
        );
        fs::remove_file(&v1_gate_enabled).unwrap();

        // 3. Dependency edited during compilation discards publish without error.
        fs::write(&worker, "// catalog v3\n").unwrap();
        fs::write(&touch_marker, b"1").unwrap();
        let ctx_v3 =
            super::compile::prepare_aot_context(&workspace, &dart_str, &worker_str).unwrap();
        let skipped = super::compile::prepare_worker_aot_with_mode(
            &workspace,
            &dart_str,
            &worker_str,
            helper_mode,
        )
        .unwrap();
        assert!(
            skipped.is_none(),
            "unstable helper compile must skip publish"
        );
        assert!(
            super::shared_cache::current_shared_aot(&ctx_v3)
                .unwrap()
                .is_none(),
            "skipped helper compile must not publish to shared cache"
        );
    }));
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        match saved_cache {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_CACHE"),
        }
        match saved_dart_sdk {
            Some(value) => std::env::set_var("DART_SDK", value),
            None => std::env::remove_var("DART_SDK"),
        }
        match saved_worker_aot {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT"),
        }
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[cfg(unix)]
#[test]
fn early_kernel_first_settles_readiness_on_aot_hit_and_errors() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    let dir = crate::test_support::TempDir::new("early-kernel-first");
    let root = crate::workspace::canonicalize(dir.path()).unwrap();
    let shared_cache = root.join("shared-cache");
    let saved_cache = std::env::var_os("BUILD_RUNNER_ACCELERATOR_CACHE");
    let saved_dart_sdk = std::env::var_os("DART_SDK");
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", &shared_cache);
        std::env::remove_var("DART_SDK");
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(root.join("sdk/bin")).unwrap();
        fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
        fs::write(
            root.join("pubspec.yaml"),
            "name: early_kf_test\nworkspace:\n  - a\n",
        )
        .unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .unwrap();
        fs::write(root.join("sdk/version"), "3.13.3").unwrap();
        fs::write(
            root.join("sdk/lib/_internal/allowed_experiments.json"),
            "{}",
        )
        .unwrap();
        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::write(&worker, "// worker\n").unwrap();
        let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
        let worker_str = worker.to_string_lossy().into_owned();

        // 1. Probe error (missing dart binary) settles readiness to unavailable.
        let readiness = root.join(".dart_tool/build_runner_accelerator/.early-worker-probe.json");
        fs::write(&readiness, r#"{"state":"pending"}"#).unwrap();
        let res = super::early_worker_compile(
            EarlyWorkerKind::KernelFirst,
            &workspace,
            &root.join("sdk/bin/missing-dart").to_string_lossy(),
            &worker_str,
            Some(&readiness),
            None,
        )
        .join()
        .unwrap();
        assert!(res.is_err());
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&readiness).unwrap()).unwrap();
        assert_eq!(state["state"], "unavailable");

        // 2. Cold AOT + failing kernel compile settles readiness to unavailable.
        let failing_dart = root.join("sdk/bin/dart");
        fs::write(&failing_dart, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&failing_dart, fs::Permissions::from_mode(0o755)).unwrap();
        let dart_str = failing_dart.to_string_lossy().into_owned();
        fs::write(&readiness, r#"{"state":"pending"}"#).unwrap();
        let res = super::early_worker_compile(
            EarlyWorkerKind::KernelFirst,
            &workspace,
            &dart_str,
            &worker_str,
            Some(&readiness),
            None,
        )
        .join()
        .unwrap();
        assert!(res.is_err());
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&readiness).unwrap()).unwrap();
        assert_eq!(state["state"], "unavailable");

        // 3. Restorable shared AOT produces AOT readiness without invoking the failing dart binary.
        let ctx = super::compile::prepare_aot_context(&workspace, &dart_str, &worker_str).unwrap();
        let (shared_aot, shared_dep, shared_meta) =
            super::shared_cache::shared_aot_target_paths(&ctx).unwrap();
        fs::create_dir_all(shared_aot.parent().unwrap()).unwrap();
        fs::write(&shared_aot, b"cached-aot-binary").unwrap();
        fs::set_permissions(&shared_aot, fs::Permissions::from_mode(0o755)).unwrap();
        let escape = |path: &Path| {
            path.to_string_lossy()
                .replace('\\', "\\\\")
                .replace(' ', "\\ ")
        };
        fs::write(&shared_dep, format!("out: {}\n", escape(&worker))).unwrap();
        let metadata = super::shared_cache::build_aot_metadata(
            &workspace,
            &ctx.sdk_root,
            &ctx.worker_path,
            &ctx.worker_path,
            &root.join(".dart_tool/package_config.json"),
            &shared_dep,
            &shared_aot,
            &ctx.cache_key,
        )
        .unwrap();
        fs::write(&shared_meta, serde_json::to_vec(&metadata).unwrap()).unwrap();

        fs::write(&readiness, r#"{"state":"pending"}"#).unwrap();
        let artifact = super::early_worker_compile(
            EarlyWorkerKind::KernelFirst,
            &workspace,
            &dart_str,
            &worker_str,
            Some(&readiness),
            None,
        )
        .join()
        .unwrap()
        .unwrap();
        assert_eq!(artifact.kind, super::EarlyArtifactKind::Aot);
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&readiness).unwrap()).unwrap();
        assert_eq!(state["state"], "ready");
        assert_eq!(state["kind"], "aot");
        assert_eq!(state["path"], artifact.path.to_string_lossy().as_ref());

        // 4. Cold AOT + succeeding kernel compile produces kernel readiness with
        //    package_config metadata and spawns no background helper.
        fs::write(&worker, "// worker v2 (cold AOT)\n").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        OpenOptions::new()
            .write(true)
            .open(&worker)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(past))
            .unwrap();
        fs::write(
            &failing_dart,
            r#"#!/bin/sh
depfile=""
out=""
src=""
while [ $# -gt 0 ]; do
  case "$1" in
    --depfile=*) depfile="${1#--depfile=}" ;;
    -o) shift; out="$1" ;;
    *.dart) src="$1" ;;
  esac
  shift
done
printf 'fake-kernel-bytes' > "$out"
esc() {
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/ /\\ /g'
}
printf '%s: %s\n' "$(esc "$out")" "$(esc "$src")" > "$depfile"
"#,
        )
        .unwrap();
        fs::write(&readiness, r#"{"state":"pending"}"#).unwrap();
        let spawns_before = super::compile::background_helper_spawn_count();
        let artifact = super::early_worker_compile(
            EarlyWorkerKind::KernelFirst,
            &workspace,
            &dart_str,
            &worker_str,
            Some(&readiness),
            None,
        )
        .join()
        .unwrap()
        .unwrap();
        assert_eq!(artifact.kind, super::EarlyArtifactKind::Kernel);
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&readiness).unwrap()).unwrap();
        assert_eq!(state["state"], "ready");
        assert_eq!(state["kind"], "kernel");
        assert_eq!(state["path"], artifact.path.to_string_lossy().as_ref());
        let (expected_config, expected_config_source) = workspace.compiler_package_config();
        assert_eq!(
            state["package_config"],
            expected_config.to_string_lossy().as_ref()
        );
        assert_eq!(state["package_config_source"], expected_config_source);
        assert_eq!(
            super::compile::background_helper_spawn_count(),
            spawns_before,
            "early kernel-first must not spawn a background helper"
        );

        // 5. Panic inside early compile settles readiness to unavailable.
        fs::write(&readiness, r#"{"state":"pending"}"#).unwrap();
        let panic_res =
            super::early_worker_compile_with(&workspace, &worker_str, Some(&readiness), |_| {
                panic!("injected early compile panic")
            })
            .join()
            .unwrap();
        assert!(panic_res.is_err());
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&readiness).unwrap()).unwrap();
        assert_eq!(state["state"], "unavailable");
    }));
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        match saved_cache {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_CACHE"),
        }
        match saved_dart_sdk {
            Some(value) => std::env::set_var("DART_SDK", value),
            None => std::env::remove_var("DART_SDK"),
        }
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[cfg(unix)]
#[test]
fn background_mode_and_watch_upgrade_restore_shared_only_helper_aot() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    let dir = crate::test_support::TempDir::new("bg-restore-shared");
    let root = crate::workspace::canonicalize(dir.path()).unwrap();
    let shared_cache = root.join("shared-cache");
    let saved_cache = std::env::var_os("BUILD_RUNNER_ACCELERATOR_CACHE");
    let saved_dart_sdk = std::env::var_os("DART_SDK");
    let saved_worker_aot = std::env::var_os("BUILD_RUNNER_ACCELERATOR_WORKER_AOT");
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", &shared_cache);
        std::env::remove_var("DART_SDK");
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", "background");
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(root.join("sdk/bin")).unwrap();
        fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
        fs::write(
            root.join("pubspec.yaml"),
            "name: bg_restore_test\nworkspace:\n  - a\n",
        )
        .unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .unwrap();
        fs::write(root.join("sdk/version"), "3.13.3").unwrap();
        fs::write(
            root.join("sdk/lib/_internal/allowed_experiments.json"),
            "{}",
        )
        .unwrap();
        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::write(&worker, "// bg worker\n").unwrap();
        let fake_dart = root.join("sdk/bin/dart");
        fs::write(
            &fake_dart,
            r#"#!/bin/sh
depfile=""
out=""
src=""
while [ $# -gt 0 ]; do
  case "$1" in
    --extra-gen-snapshot-options=--inlining_depth_threshold=2)
      echo tuned >> compile-attempts
      echo 'Could not find an option named "--extra-gen-snapshot-options".' >&2
      exit 64 ;;
    --depfile=*) depfile="${1#--depfile=}" ;;
    -o) shift; out="$1" ;;
    *.dart) src="$1" ;;
  esac
  shift
done
echo default >> compile-attempts
printf '#!/bin/sh\nprintf "bg-shared-aot\\n"\n' > "$out"
chmod +x "$out"
esc() {
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/ /\\ /g'
}
printf '%s: %s\n' "$(esc "$out")" "$(esc "$src")" > "$depfile"
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_dart, fs::Permissions::from_mode(0o755)).unwrap();

        let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
        let dart_str = fake_dart.to_string_lossy().into_owned();
        let worker_str = worker.to_string_lossy().into_owned();

        // Workspace participant helper publishes only to shared cache.
        let published = super::prewarm_worker_aot(&workspace, &dart_str, &worker_str, true, None)
            .unwrap()
            .expect("helper should publish to shared cache");
        assert_eq!(
            fs::read_to_string(root.join("compile-attempts")).unwrap(),
            "tuned\ndefault\n"
        );
        assert!(published.starts_with(&shared_cache));
        let aot_sdk = root.join(".dart_tool/build_runner_accelerator/aot-sdk");
        assert!(!aot_sdk.exists());

        // Watch upgrade (`background_worker_aot_if_ready`) restores from shared cache.
        let upgraded = super::background_worker_aot_if_ready(&workspace, &dart_str, &worker_str)
            .unwrap()
            .expect("watch promotion must restore shared-only helper AOT");
        assert!(upgraded.starts_with(&aot_sdk));
        assert!(aot_sdk.join("version").exists());

        // Background initial resolution also restores from shared cache without spawning a helper.
        fs::remove_dir_all(&aot_sdk).unwrap();
        let spawns_before = super::compile::background_helper_spawn_count();
        let resolved =
            super::resolve_worker_artifact(&workspace, &dart_str, &worker_str, true).unwrap();
        assert!(
            matches!(resolved, WorkerArtifact::Aot(path) if path.starts_with(&aot_sdk)),
            "AotRequest::Background must restore shared-only helper AOT"
        );
        assert_eq!(
            super::compile::background_helper_spawn_count(),
            spawns_before,
            "restoring shared AOT in Background mode must not spawn a redundant helper"
        );
    }));
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        match saved_cache {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_CACHE"),
        }
        match saved_dart_sdk {
            Some(value) => std::env::set_var("DART_SDK", value),
            None => std::env::remove_var("DART_SDK"),
        }
        match saved_worker_aot {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT"),
        }
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[cfg(unix)]
#[test]
fn unwritable_shared_cache_and_kernel_failure_fall_back_to_sync_aot() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = PREWARM_TEST_LOCK.lock().unwrap();
    let dir = crate::test_support::TempDir::new("unwritable-shared-cache");
    let root = crate::workspace::canonicalize(dir.path()).unwrap();
    let file_as_cache = root.join("cache-is-a-file");
    let writable_cache = root.join("writable-cache");
    let saved_cache = std::env::var_os("BUILD_RUNNER_ACCELERATOR_CACHE");
    let saved_dart_sdk = std::env::var_os("DART_SDK");
    let saved_worker_aot = std::env::var_os("BUILD_RUNNER_ACCELERATOR_WORKER_AOT");
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", &file_as_cache);
        std::env::remove_var("DART_SDK");
        std::env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", "1");
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fs::write(&file_as_cache, b"not a directory").unwrap();
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(root.join("sdk/bin")).unwrap();
        fs::create_dir_all(root.join("sdk/lib/_internal")).unwrap();
        fs::write(
            root.join("pubspec.yaml"),
            "name: fallback_test\nworkspace:\n  - a\n",
        )
        .unwrap();
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .unwrap();
        fs::write(root.join("sdk/version"), "3.13.3").unwrap();
        fs::write(
            root.join("sdk/lib/_internal/allowed_experiments.json"),
            "{}",
        )
        .unwrap();
        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::write(&worker, "// worker\n").unwrap();

        // Fake dart that fails `compile kernel` and succeeds `compile exe`.
        let fake_dart = root.join("sdk/bin/dart");
        fs::write(
            &fake_dart,
            r#"#!/bin/sh
mode=""
depfile=""
out=""
src=""
while [ $# -gt 0 ]; do
  case "$1" in
    kernel|exe) mode="$1" ;;
    --depfile=*) depfile="${1#--depfile=}" ;;
    -o) shift; out="$1" ;;
    *.dart) src="$1" ;;
  esac
  shift
done
if [ "$mode" = "kernel" ]; then
  exit 1
fi
printf '#!/bin/sh\nprintf "sync-aot\\n"\n' > "$out"
chmod +x "$out"
esc() {
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/ /\\ /g'
}
printf '%s: %s\n' "$(esc "$out")" "$(esc "$src")" > "$depfile"
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_dart, fs::Permissions::from_mode(0o755)).unwrap();

        let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
        let dart_str = fake_dart.to_string_lossy().into_owned();
        let worker_str = worker.to_string_lossy().into_owned();

        // 1. Unwritable shared cache (regular file) disables kernel-first in both early and resolve.
        assert!(!super::shared_cache::shared_aot_cache_writable(&root));
        assert_eq!(
            super::early_worker_kind(&root, true, false),
            Some(EarlyWorkerKind::Aot)
        );
        let spawns_before = super::compile::background_helper_spawn_count();
        let artifact =
            super::resolve_worker_artifact(&workspace, &dart_str, &worker_str, true).unwrap();
        assert!(
            matches!(artifact, WorkerArtifact::Aot(_)),
            "unwritable shared cache must fall back to synchronous AOT"
        );
        assert_eq!(
            super::compile::background_helper_spawn_count(),
            spawns_before,
            "synchronous fallback on unwritable shared cache must not spawn a helper"
        );

        // Also check read-only directory when not running as root.
        if unsafe { libc::geteuid() != 0 } {
            let ro_dir = root.join("ro-cache");
            fs::create_dir_all(&ro_dir).unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            // SAFETY: serialized by PREWARM_TEST_LOCK.
            unsafe {
                std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", &ro_dir);
            }
            assert!(!super::shared_cache::shared_aot_cache_writable(&root));
            assert_eq!(
                super::early_worker_kind(&root, true, false),
                Some(EarlyWorkerKind::Aot)
            );
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // 2. Writable `worker-aot/` parent but unwritable target key slot
        //    (`worker-aot/<key>`) falls back to synchronous AOT on resolve
        //    without spawning a helper.
        // SAFETY: serialized by PREWARM_TEST_LOCK.
        unsafe {
            std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", &writable_cache);
        }
        assert!(super::shared_cache::shared_aot_cache_writable(&root));
        assert_eq!(
            super::early_worker_kind(&root, true, false),
            Some(EarlyWorkerKind::KernelFirst)
        );
        let context = super::compile::prepare_aot_context(&workspace, &dart_str, &worker_str)
            .expect("AOT context must prepare");
        let slot_dir =
            super::shared_cache::shared_aot_dir(&context.workspace.root, &context.cache_key)
                .expect("shared AOT slot dir must resolve");
        fs::create_dir_all(slot_dir.parent().unwrap()).unwrap();

        // 2a. Target key slot is a regular file.
        fs::remove_dir_all(root.join(".dart_tool/build_runner_accelerator/aot-sdk")).unwrap();
        fs::write(&slot_dir, b"not a slot directory").unwrap();
        assert!(super::shared_cache::shared_aot_cache_writable(&root));
        assert!(!super::shared_cache::shared_aot_slot_writable(&context));
        let spawns_before = super::compile::background_helper_spawn_count();
        let artifact =
            super::resolve_worker_artifact(&workspace, &dart_str, &worker_str, true).unwrap();
        assert!(
            matches!(artifact, WorkerArtifact::Aot(_)),
            "file-occupied shared AOT key slot must fall back to synchronous AOT"
        );
        assert_eq!(
            super::compile::background_helper_spawn_count(),
            spawns_before,
            "synchronous fallback on file-occupied key slot must not spawn a helper"
        );
        fs::remove_file(&slot_dir).unwrap();

        // 2b. Target key slot is a read-only directory (when not running as root).
        if unsafe { libc::geteuid() != 0 } {
            fs::remove_dir_all(root.join(".dart_tool/build_runner_accelerator/aot-sdk")).unwrap();
            fs::create_dir_all(&slot_dir).unwrap();
            fs::set_permissions(&slot_dir, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(super::shared_cache::shared_aot_cache_writable(&root));
            assert!(!super::shared_cache::shared_aot_slot_writable(&context));
            let spawns_before = super::compile::background_helper_spawn_count();
            let artifact =
                super::resolve_worker_artifact(&workspace, &dart_str, &worker_str, true).unwrap();
            assert!(
                matches!(artifact, WorkerArtifact::Aot(_)),
                "read-only shared AOT key slot must fall back to synchronous AOT"
            );
            assert_eq!(
                super::compile::background_helper_spawn_count(),
                spawns_before,
                "synchronous fallback on read-only key slot must not spawn a helper"
            );
            fs::set_permissions(&slot_dir, fs::Permissions::from_mode(0o755)).unwrap();
            fs::remove_dir_all(&slot_dir).unwrap();
        }

        // 3. Writable shared cache + failing kernel compile falls back to synchronous AOT
        //    without spawning a background helper.
        assert!(super::shared_cache::shared_aot_slot_writable(&context));
        fs::remove_dir_all(root.join(".dart_tool/build_runner_accelerator/aot-sdk")).unwrap();
        let spawns_before = super::compile::background_helper_spawn_count();
        let artifact =
            super::resolve_worker_artifact(&workspace, &dart_str, &worker_str, true).unwrap();
        assert!(
            matches!(artifact, WorkerArtifact::Aot(_)),
            "kernel compile failure must fall back to synchronous AOT"
        );
        assert_eq!(
            super::compile::background_helper_spawn_count(),
            spawns_before,
            "kernel compile failure fallback must not spawn a background helper"
        );
    }));
    // SAFETY: serialized by PREWARM_TEST_LOCK.
    unsafe {
        match saved_cache {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_CACHE", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_CACHE"),
        }
        match saved_dart_sdk {
            Some(value) => std::env::set_var("DART_SDK", value),
            None => std::env::remove_var("DART_SDK"),
        }
        match saved_worker_aot {
            Some(value) => std::env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", value),
            None => std::env::remove_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT"),
        }
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[test]
fn retry_only_unsupported_worker_inlining_flags() {
    use super::compile::rejected_inlining_option;
    assert!(rejected_inlining_option(
        b"Setting VM flags failed: Unrecognized flags: inlining_depth_threshold\nError: AOT compilation failed"
    ));
    assert!(rejected_inlining_option(
        br#"Could not find an option named "--extra-gen-snapshot-options"."#
    ));
    assert!(!rejected_inlining_option(
        b"Unrecognized flags: some_other_flag"
    ));
    assert!(!rejected_inlining_option(b"Error: AOT compilation failed"));
}
