use crate::builder::{BuilderManifestFile, RustBuildConfig, rust_build_config_from_manifest};
use crate::cli::Options;
use crate::worker_kernel::{
    AOT_COMPILE_LOCK_NAME, AotCompileLockOwner, BACKGROUND_AOT_LOCK_ENV,
    BACKGROUND_AOT_LOCK_TOKEN_ENV, EarlyWorkerArtifact, EarlyWorkerKind,
    acquire_background_aot_lock, analysis_prewarm_enabled, early_worker_compile, early_worker_kind,
    manifest_prewarm_enabled, prewarm_worker_aot, start_analysis_prewarm,
    start_manifest_analysis_prewarm,
};
use crate::workspace::Workspace;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

pub(crate) const STOCK_OUTPUT_POLICY_STATE: &str =
    ".dart_tool/build_runner_accelerator/stock-output-policy-state";

const MANIFEST_PATH: &str = ".dart_tool/build_runner_accelerator/builder-manifest.json";
pub(crate) const WORKER_ENTRYPOINT_PATH: &str =
    ".dart_tool/build_runner_accelerator/dynamic_worker.dart";
const EARLY_WORKER_MARKER_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MANIFEST_WORKER_READY: &str = "BUILD_RUNNER_ACCELERATOR_MANIFEST_WORKER_READY";

pub(crate) struct NativeFrontend {
    pub config: RustBuildConfig,
    pub preflight: Option<crate::build::Preflight>,
}

impl NativeFrontend {
    pub fn new(config: RustBuildConfig) -> Self {
        Self {
            config,
            preflight: None,
        }
    }
}

pub(crate) fn prepare_native_frontend(
    options: &Options,
    workspace: &Workspace,
    state: &crate::graph::GraphState,
) -> io::Result<NativeFrontend> {
    prepare_native_frontend_with_lock(options, workspace, state, None)
}

fn prepare_native_frontend_with_lock(
    options: &Options,
    workspace: &Workspace,
    state: &crate::graph::GraphState,
    owned_lock: Option<&Path>,
) -> io::Result<NativeFrontend> {
    // Detect the state-dependent watch boundary before preparing a manifest.
    let retained_output_state =
        matches!(options.command.as_str(), "build" | "watch") && state.retained_output_state;
    if retained_output_state && options.command == "watch" {
        return unsupported("watch after retained output state is unsupported");
    }

    let manifest = prepare_manifest(options, workspace, owned_lock)?;
    let config = validate_native_manifest(options, workspace, manifest, retained_output_state)?;
    // Validate cutoff keys up front: watch prepares its worker pool
    // before the first planning pass, so a bad key must fail here
    // rather than being masked by a recoverable worker startup error.
    let api_cutoff =
        crate::plan::resolve_api_cutoff_keys(&options.api_cutoff, &workspace.root_package);
    crate::plan::validate_api_cutoff(&config, &api_cutoff)?;
    let preflight =
        preflight_native_state(options, workspace, &config, state, retained_output_state)?;
    Ok(NativeFrontend { config, preflight })
}

/// Prepare and validate cache identity without deciding supported state transitions.
fn prepare_manifest(
    options: &Options,
    workspace: &Workspace,
    owned_lock: Option<&Path>,
) -> io::Result<BuilderManifestFile> {
    if let Some(name) = options.settings.config_path()?
        && !workspace.root.join(name.clone()).is_file()
    {
        return unsupported(&format!("configuration file not found: {name}"));
    }
    let fingerprint = settings_fingerprint(options, workspace)
        .map_err(|error| contextual_error("cannot read configuration inputs", error))?;
    let manifest_path = workspace.root.join(MANIFEST_PATH);
    let worker_entrypoint = workspace.root.join(WORKER_ENTRYPOINT_PATH);
    let manifest = match read_manifest(&manifest_path, &fingerprint, &worker_entrypoint)? {
        Some(manifest) => manifest,
        None => {
            // The first PackageGraph load can normalize package_config.json.
            // Recompute the fingerprint after generation and regenerate once
            // if that normalization changed the workspace input.
            let mut manifest_fingerprint = fingerprint;
            for _ in 0..3 {
                generate_manifest(
                    options,
                    workspace,
                    &manifest_fingerprint,
                    &manifest_path,
                    &worker_entrypoint,
                    owned_lock,
                )
                .map_err(|error| {
                    contextual_error("dynamic builder manifest generation failed", error)
                })?;
                let refreshed = settings_fingerprint(options, workspace)
                    .map_err(|error| contextual_error("cannot read configuration inputs", error))?;
                if refreshed == manifest_fingerprint {
                    break;
                }
                manifest_fingerprint = refreshed;
            }
            match read_manifest(&manifest_path, &manifest_fingerprint, &worker_entrypoint)? {
                Some(manifest) => manifest,
                None => {
                    return unsupported("dynamic builder manifest was not written");
                }
            }
        }
    };

    Ok(manifest)
}

/// Keep the original I/O error in the source chain as well as the user message.
#[derive(Debug)]
struct FrontendError {
    context: &'static str,
    source: io::Error,
}
impl std::fmt::Display for FrontendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.context, self.source)
    }
}
impl std::error::Error for FrontendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}
pub(crate) fn contextual_error(context: &'static str, source: io::Error) -> io::Error {
    io::Error::new(source.kind(), FrontendError { context, source })
}

/// Preparation failures are fatal to watch even when their original I/O kind
/// is recoverable. Keep this policy separate from the diagnostic source chain.
pub(crate) fn is_terminal_frontend_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || error
            .get_ref()
            .is_some_and(|source| source.is::<FrontendError>())
}

fn validate_native_manifest(
    options: &Options,
    workspace: &Workspace,
    manifest: BuilderManifestFile,
    retained_output_state: bool,
) -> io::Result<RustBuildConfig> {
    match rust_build_config_from_manifest(manifest) {
        Ok(config) => {
            for (name, locked_root) in &options.workspace_output_packages {
                if crate::workspace::canonicalize(workspace.package_root(name)?)? != *locked_root {
                    return unsupported(
                        "workspace package paths changed after locks were acquired; retry",
                    );
                }
            }
            if config.builders.iter().any(|builder| {
                let is_output = if options.settings.workspace {
                    options
                        .workspace_output_packages
                        .contains_key(&builder.package)
                } else {
                    builder.package == workspace.root_package
                };
                builder.is_root != is_output
            }) {
                return unsupported(
                    "manifest output-package markers disagree with the locked build scope",
                );
            }
            if config.builders.iter().any(|builder| {
                !builder.is_root
                    && builder.definition.kind == crate::builder::BuilderKind::Normal
                    && builder.definition.build_to == crate::builder::BuildTo::Source
            }) {
                return unsupported("source builders cannot write into non-output packages");
            }
            workspace.configure_sources(config.asset_sources.as_ref());
            if workspace.includes_build_implementation_sources() {
                return unsupported(
                    "target sources include build implementation directories under .dart_tool; native cannot model stock artifact-tree inputs",
                );
            }
            let settings = &options.settings;
            if settings.workspace {
                if config.builders.iter().any(|builder| {
                    builder.definition.is_optional || builder.definition.adds_to_library
                }) {
                    return unsupported(
                        "--workspace currently supports non-optional builders without shared parts",
                    );
                }
                if workspace.overlapping_watch_sources()?.is_some() {
                    return unsupported(
                        "--workspace source sets may overlap nested packages; narrow target sources first",
                    );
                }
            }
            if config.builders.iter().any(|builder| {
                builder.definition.adds_to_library && builder.runs_only_if_triggered()
            }) {
                return unsupported(
                    "shared-library trigger-only builders are outside the supported subset",
                );
            }
            let shared_phase_bounds = config
                .builders
                .iter()
                .filter(|builder| builder.definition.adds_to_library)
                .map(|builder| builder.phase)
                .fold(None, |bounds, phase| {
                    Some(match bounds {
                        Some((min, max)) => (std::cmp::min(min, phase), std::cmp::max(max, phase)),
                        None => (phase, phase),
                    })
                });
            if shared_phase_bounds.is_some_and(|(min_phase, max_phase)| {
                config.builders.iter().any(|builder| {
                    builder.definition.is_optional
                        && builder.phase > min_phase
                        && builder.phase <= max_phase
                })
            }) {
                return unsupported(
                    "optional builders between the first and last shared-library contributor phases are outside the supported subset",
                );
            }
            let demand_policy = (settings.only_check
                && !config
                    .builders
                    .iter()
                    .any(|builder| builder.definition.adds_to_library))
                || settings.keep_modified_outputs
                || retained_output_state;
            let filters = &settings.build_filters;
            if (demand_policy || !filters.is_empty())
                && config.builders.iter().any(|b| {
                    b.definition.is_optional
                        || b.runs_only_if_triggered()
                        || b.definition.kind == crate::builder::BuilderKind::PostProcess
                        || b.effective_definition()
                            .extensions
                            .iter()
                            .any(|e| e.output_suffixes.is_empty())
                })
            {
                return unsupported(
                    "output policies/build filters with optional, post-process, trigger-only or zero-output builders are outside the supported subset",
                );
            }
            Ok(config)
        }
        Err(error) => unsupported(&format!(
            "dynamic builder manifest is outside the supported subset: {error}"
        )),
    }
}

fn preflight_native_state(
    options: &Options,
    workspace: &Workspace,
    config: &RustBuildConfig,
    state: &crate::graph::GraphState,
    retained_output_state: bool,
) -> io::Result<Option<crate::build::Preflight>> {
    let settings = &options.settings;
    let demand_policy = (settings.only_check
        && !config
            .builders
            .iter()
            .any(|builder| builder.definition.adds_to_library))
        || settings.keep_modified_outputs
        || retained_output_state;
    let filters = &settings.build_filters;
    let mut preflight = None;
    let transition_reason = if demand_policy || !filters.is_empty() {
        crate::build::filtered_transition_reason(
            workspace,
            config,
            demand_policy,
            state,
            &mut preflight,
            &options.api_cutoff,
        )?
    } else if matches!(options.command.as_str(), "build" | "watch") {
        crate::build::dependency_output_conflict_reason(
            workspace,
            config,
            state,
            &mut preflight,
            &options.api_cutoff,
        )?
    } else {
        None
    };
    if let Some(reason) = transition_reason {
        return unsupported(reason);
    }
    Ok(preflight)
}

/// Settings are runtime inputs to both probing and action graph reuse. File
/// names, absent selected configs, and every override are part of the identity.
fn settings_fingerprint(options: &Options, workspace: &Workspace) -> io::Result<String> {
    // Earlier manifests applied physical-source defaults to action scopes,
    // omitting virtual-primary producers outside dependency source defaults.
    let mut bytes = b"native-settings-v4\0".to_vec();
    bytes.extend_from_slice(workspace.builder_manifest_fingerprint()?.as_bytes());
    bytes.extend_from_slice(
        &serde_json::to_vec(&crate::build_filter::configuration_arguments(
            &options.settings,
            options.current_package.as_deref(),
        )?)
        .map_err(io::Error::other)?,
    );
    let settings = &options.settings;
    let mut paths = std::collections::BTreeSet::new();
    for entry in fs::read_dir(&workspace.root)? {
        let entry = entry?;
        if entry.path().is_file() && entry.file_name().to_string_lossy().ends_with(".build.yaml") {
            paths.insert(entry.path());
        }
    }
    if let Some(config) = settings.config_path()? {
        paths.insert(workspace.root.join(config));
    }
    for path in paths {
        bytes.extend_from_slice(
            path.strip_prefix(&workspace.root)
                .unwrap_or(&path)
                .to_string_lossy()
                .as_bytes(),
        );
        bytes.push(0);
        match fs::read(path) {
            Ok(content) => {
                bytes.push(1);
                bytes.extend_from_slice(&content);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => bytes.push(0),
            Err(error) => return Err(error),
        }
        bytes.push(0xff);
    }
    Ok(crate::digest::digest_bytes(&bytes))
}

fn read_manifest(
    path: &Path,
    fingerprint: &str,
    expected_worker_entrypoint: &Path,
) -> io::Result<Option<BuilderManifestFile>> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut manifest = match serde_json::from_slice::<BuilderManifestFile>(&contents) {
        Ok(manifest) => manifest,
        Err(_) => return Ok(None),
    };
    if manifest.version != 11 || manifest.fingerprint != fingerprint {
        return Ok(None);
    }
    // Refresh pre-scheduler caches even when pubspec/build.yaml inputs have
    // not changed. Directly decoded legacy manifests remain safely serial.
    if manifest.builders.iter().any(|builder| {
        builder.target_dependencies.is_none() || builder.package_dependencies.is_none()
    }) {
        return Ok(None);
    }
    if !expected_worker_entrypoint.is_file() {
        return Ok(None);
    }
    // The worker is published before the manifest. An interrupted generation
    // or a mixed restored cache must not pair an old plan with a new catalog.
    let Some(expected_digest) = manifest.worker_source_digest.as_deref() else {
        return Ok(None);
    };
    let worker_source = match fs::read(expected_worker_entrypoint) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if crate::digest::worker_source_digest(&worker_source) != expected_digest {
        return Ok(None);
    }
    // Rebase a restored cache to this workspace. Never run a worker from a
    // stale absolute manifest path when the local generated worker is missing.
    manifest.worker_entrypoint = expected_worker_entrypoint.to_string_lossy().into_owned();
    if rust_build_config_from_manifest(manifest.clone()).is_err() {
        return Ok(None);
    }
    Ok(Some(manifest))
}

fn generate_manifest(
    options: &Options,
    workspace: &Workspace,
    fingerprint: &str,
    manifest_path: &Path,
    worker_entrypoint: &Path,
    owned_lock: Option<&Path>,
) -> io::Result<()> {
    let _wall = crate::wall::Span::new("manifest_generate");
    // Cache hits are checked by the graph-key read before actions. On a miss,
    // also check before launching code that publishes a generated manifest.
    workspace.read_package_config()?;
    let dart_binary = options.dart_binary.as_deref().unwrap_or("dart");
    let settings_json =
        serde_json::to_string(&options.build_arguments).map_err(io::Error::other)?;
    // Fill the shared analyzer byte store while this window is otherwise
    // CPU-idle on the Rust side: generator kernel compile/load, the early
    // catalog helper, the overlapped worker AOT compile and the factory
    // probe. The handle kills the shards on return — after the overlapped
    // AOT compile and probe have finished — so they never run alongside the
    // workers spawned by the build itself.
    let _manifest_prewarm = if manifest_prewarm_enabled() {
        start_manifest_analysis_prewarm(&workspace.root, dart_binary)
    } else {
        None
    };
    let package_root = workspace.package_root("build_runner_accelerator")?;
    let generator = find_manifest_generator(package_root)?;
    let mut early = EarlyWorker::prepare(options, workspace, worker_entrypoint, owned_lock);
    let generation_start = std::time::Instant::now();
    let artifact =
        crate::manifest_generator::resolve(&workspace.root, dart_binary, &generator, || {
            early.run_early_catalog(
                workspace,
                dart_binary,
                package_root,
                &settings_json,
                options.current_package.as_deref(),
                generation_start,
            );
        });
    let mut command = Command::new(dart_binary);
    command
        .arg(format!(
            "--packages={}",
            workspace.compiler_package_config().0.display()
        ))
        .arg(artifact);
    command.env_remove(MANIFEST_WORKER_READY);
    if let Some(path) = &early.readiness
        && early.ready
    {
        command.env(MANIFEST_WORKER_READY, path);
    }
    let child_result = command
        .arg("--root")
        .arg(&workspace.root)
        .arg("--manifest")
        .arg(manifest_path)
        .arg("--worker-entrypoint")
        .arg(worker_entrypoint)
        .arg("--fingerprint")
        .arg(fingerprint)
        .arg("--settings-json")
        .arg(&settings_json)
        .args(
            options
                .current_package
                .as_ref()
                .map(|current| ["--current-package".to_owned(), current.clone()])
                .into_iter()
                .flatten(),
        )
        .current_dir(&workspace.root)
        .stderr(Stdio::piped())
        .spawn();
    let (status, diagnostics) =
        run_manifest_generator(child_result, &mut early, workspace, dart_binary);
    early.finish();
    let status = status?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "manifest generator exited with {status}\n{}",
            String::from_utf8_lossy(&diagnostics.lock().unwrap())
        )))
    }
}

fn find_manifest_generator(package_root: &Path) -> io::Result<std::path::PathBuf> {
    [
        "tool/generate_builder_manifest.dart",
        "bin/generate_builder_manifest.dart",
    ]
    .into_iter()
    .map(|path| package_root.join(path))
    .find(|path| path.is_file())
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "manifest generator not found in build_runner_accelerator package",
        )
    })
}

/// State for the worker compile that overlaps manifest generation.
///
/// The generator writes the worker entrypoint early (before its factory
/// probe), so the compile can start while the generator is still running
/// instead of serializing after it on a cold build.
struct EarlyWorker {
    /// Whether the early path is usable: a stale entrypoint was removed
    /// (or never existed) and no later cleanup failure disabled it.
    ready: bool,
    /// Invocation-local readiness marker handed to the generator.
    readiness: Option<std::path::PathBuf>,
    compile: Option<std::thread::JoinHandle<io::Result<EarlyWorkerArtifact>>>,
    /// Entrypoint bytes captured when the compile started, compared
    /// against the final entrypoint before the artifact is kept.
    source: Option<Vec<u8>>,
    entrypoint: std::path::PathBuf,
    kind: Option<EarlyWorkerKind>,
    owned_lock: Option<std::path::PathBuf>,
}

impl EarlyWorker {
    fn prepare(
        options: &Options,
        workspace: &Workspace,
        worker_entrypoint: &Path,
        owned_lock: Option<&Path>,
    ) -> Self {
        cleanup_stale_worker_readiness_markers(worker_entrypoint);
        // Remove any stale copy first so its appearance marks the moment
        // the worker compile can start. When the removal
        // fails, a lingering stale entrypoint could trigger a compile of
        // the old script, so the early path is disabled entirely.
        let ready = match fs::remove_file(worker_entrypoint) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => {
                eprintln!(
                    "Rust worker entrypoint cleanup failed; skipping early compile ({error})"
                );
                false
            }
        };
        // Readiness belongs to this generator invocation, never a restored cache.
        static NEXT_PROBE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let is_regular_build = options.command == "build" && !crate::metrics::plan_only_enabled();
        let kind = if options.worker.is_none() {
            early_worker_kind(
                &workspace.root,
                is_regular_build,
                options.settings.force_jit,
            )
        } else {
            None
        };
        let readiness = if ready && kind.is_some() && early_catalog_enabled() {
            let path = worker_entrypoint.with_file_name(format!(
                ".early-worker-{}-{}.json",
                std::process::id(),
                NEXT_PROBE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(path.parent().unwrap()).ok();
            fs::write(&path, r#"{"state":"pending"}"#)
                .ok()
                .map(|_| path)
        } else {
            None
        };
        // In JIT and kernel-first modes the early compile is useful only when
        // the probes can consume the readiness marker.
        let kind = kind.filter(|kind| *kind == EarlyWorkerKind::Aot || readiness.is_some());
        Self {
            ready,
            readiness,
            compile: None,
            source: None,
            entrypoint: worker_entrypoint.to_path_buf(),
            kind,
            owned_lock: owned_lock.map(Path::to_path_buf),
        }
    }

    /// Runs the early catalog helper inside the generator snapshot window.
    /// On success the helper has already written the worker entrypoint, so
    /// the overlapped compile can start immediately.
    fn run_early_catalog(
        &mut self,
        workspace: &Workspace,
        dart_binary: &str,
        package_root: &Path,
        settings_json: &str,
        current_package: Option<&str>,
        generation_start: std::time::Instant,
    ) {
        if !self.ready
            || !matches!(
                self.kind,
                Some(EarlyWorkerKind::Aot | EarlyWorkerKind::KernelFirst)
            )
            || !early_catalog_enabled()
        {
            return;
        }
        let helper = package_root.join("tool/generate_worker_catalog.dart");
        if !helper.is_file() {
            return;
        }
        let result = Command::new(dart_binary)
            .arg(format!(
                "--packages={}",
                workspace.compiler_package_config().0.display()
            ))
            .arg(&helper)
            .arg(&workspace.root)
            .arg(&self.entrypoint)
            .arg(settings_json)
            .arg("false")
            .args(current_package)
            .current_dir(&workspace.root)
            .status();
        match result {
            Ok(status) if status.success() && self.entrypoint.is_file() => {
                self.maybe_start(workspace, dart_binary);
                if crate::metrics::full_enabled() {
                    let kind_prefix = match self.kind {
                        Some(EarlyWorkerKind::Aot) => "aot",
                        Some(EarlyWorkerKind::Kernel) => "kernel",
                        Some(EarlyWorkerKind::KernelFirst) => "kernel_first",
                        None => "worker",
                    };
                    eprintln!(
                        "Rust manifest early catalog: elapsed_us={} {kind_prefix}_started={}",
                        generation_start.elapsed().as_micros(),
                        self.compile.is_some()
                    );
                }
            }
            _ => {
                eprintln!("Rust early catalog unavailable; using full generator");
                // A helper may have emitted a partial or outdated entrypoint.
                if let Err(error) = fs::remove_file(&self.entrypoint)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    self.ready = false;
                    eprintln!("Rust early catalog cleanup failed; disabling early AOT ({error})");
                }
            }
        }
    }

    /// Starts the overlapped compile from the polling loop once the
    /// generator has written the worker entrypoint.
    fn maybe_start(&mut self, workspace: &Workspace, dart_binary: &str) {
        if self.ready
            && self.compile.is_none()
            && let Some(kind) = self.kind
            && let Ok(source) = fs::read(&self.entrypoint)
        {
            self.source = Some(source);
            self.compile = Some(early_worker_compile(
                kind,
                workspace,
                dart_binary,
                &self.entrypoint.to_string_lossy(),
                self.readiness.as_deref(),
                self.owned_lock.as_deref(),
            ));
        }
    }

    /// Joins the overlapped compile and removes the readiness marker.
    ///
    /// Always joins before returning: the compilers use pid-named
    /// temp files, so it must not overlap a later invocation in this
    /// process — even when polling the generator itself failed.
    fn finish(&mut self) {
        if let (Some(kind), Some(handle)) = (self.kind, self.compile.take()) {
            let label = kind.label();
            match handle.join() {
                Ok(Ok(artifact)) => {
                    if self.source.as_ref().is_some_and(|source| {
                        fs::read(&self.entrypoint).ok().as_ref() != Some(source)
                    }) {
                        let _ = fs::remove_file(&artifact.path);
                        eprintln!(
                            "Rust early catalog differed from final worker; discarding early {}",
                            artifact.kind.label()
                        );
                    }
                }
                Ok(Err(error)) => {
                    eprintln!("Rust worker early {label} compile failed; will retry ({error})")
                }
                Err(_) => eprintln!("Rust worker early {label} compile panicked; will retry"),
            }
        }
        if let Some(path) = self.readiness.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn early_catalog_enabled() -> bool {
    std::env::var("BUILD_RUNNER_ACCELERATOR_EARLY_CATALOG").as_deref() != Ok("0")
}

/// Spawns are already done by the caller; this waits for the generator,
/// drains its stderr (forwarding it and keeping a bounded tail for the
/// error message), and starts the early compile when the entrypoint
/// appears.
fn run_manifest_generator(
    child_result: io::Result<std::process::Child>,
    early: &mut EarlyWorker,
    workspace: &Workspace,
    dart_binary: &str,
) -> (
    io::Result<std::process::ExitStatus>,
    std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
) {
    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let mut stderr_done = None;
    let status = match child_result {
        Err(error) => Err(error),
        Ok(mut child) => {
            if let Some(mut pipe) = child.stderr.take() {
                let tail = std::sync::Arc::clone(&diagnostics);
                let (done, receiver) = std::sync::mpsc::channel();
                stderr_done = Some(receiver);
                std::thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    while let Ok(count) = pipe.read(&mut buffer) {
                        if count == 0 {
                            break;
                        }
                        let _ = io::stderr().write_all(&buffer[..count]);
                        let mut tail = tail.lock().unwrap();
                        tail.extend_from_slice(&buffer[..count]);
                        let excess = tail.len().saturating_sub(32 * 1024);
                        tail.drain(..excess);
                    }
                    let _ = done.send(());
                });
            }
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) => {
                        early.maybe_start(workspace, dart_binary);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(error) => break Err(error),
                }
            }
        }
    };
    // A descendant may retain stderr after the generator exits. Keep draining
    // without allowing EOF to block frontend preparation indefinitely.
    if let Some(done) = stderr_done {
        let _ = done.recv_timeout(Duration::from_secs(1));
    }
    (status, diagnostics)
}

fn cleanup_stale_worker_readiness_markers(worker_entrypoint: &Path) {
    let Some(directory) = worker_entrypoint.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".early-worker-")
            || !(name.ends_with(".json") || name.ends_with(".tmp"))
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= EARLY_WORKER_MARKER_MAX_AGE);
        if stale {
            // Keep recent markers: another build process may still be waiting
            // on its AOT compile. Treat week-old markers as abandoned.
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub(crate) fn worker_executable(options: &Options, config: &RustBuildConfig) -> io::Result<String> {
    options
        .worker
        .clone()
        .or_else(|| {
            config
                .worker_entrypoint
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .ok_or_else(|| io::Error::other("builder manifest has no worker entrypoint"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrewarmExecution<'a> {
    /// Explicit user `prewarm` or verified detached `prewarm --background` child.
    User { owned_lock: Option<&'a Path> },
    /// Verified background AOT helper spawned by a build or watch run.
    Helper { owned_lock: Option<&'a Path> },
}

pub(crate) fn run_aot_prewarm(
    options: &Options,
    execution: PrewarmExecution<'_>,
) -> io::Result<()> {
    // The background compile lock is owned by main (taken at process
    // start, before any check that can exit early). For an after-exit
    // helper, main has already waited for the spawning build to exit
    // and acquired the lock before any coordination lock was taken;
    // a contended deferred lock makes main exit before dispatch.
    let (is_helper, owned_lock) = match execution {
        PrewarmExecution::User { owned_lock } => (false, owned_lock),
        PrewarmExecution::Helper { owned_lock } => (true, owned_lock),
    };
    let workspace = load_prewarm_workspace(options)?;
    let worker = if is_helper {
        // A helper spawned by a build or watch run compiles the worker
        // source its spawner selected, exactly as it lies on disk.
        // Preparing a manifest here would use this process's own
        // (default) options and could regenerate the entrypoint under
        // a different configuration than the spawner's.
        let worker = options
            .worker
            .clone()
            .ok_or_else(|| io::Error::other("background AOT helper requires an explicit worker"))?;
        let worker_path = {
            let path = Path::new(&worker);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                workspace.root.join(path)
            }
        };
        if !worker_path.is_file() {
            eprintln!(
                "Rust worker background AOT skipped: worker entrypoint is absent ({})",
                worker_path.display()
            );
            return Ok(());
        }
        worker
    } else {
        let build_config = prepare_native_frontend_with_lock(
            options,
            &workspace,
            &crate::graph::GraphState::default(),
            owned_lock,
        )?;
        let build_config = build_config.config;
        worker_executable(options, &build_config)?
    };
    let dart_binary = options.dart_binary.as_deref().unwrap_or("dart");
    let package_roots: Vec<std::path::PathBuf> = if options.settings.workspace {
        options
            .workspace_output_packages
            .values()
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    // Prime analyzer caches alongside the worker AOT compile: single-package
    // prewarm sweeps default source directories into the shared byte store,
    // while workspace prewarm warms only the shared SDK summary by default
    // unless BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS opts into a
    // member sweep. Opt out completely with
    // BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM=0.
    let analysis_prewarm = analysis_prewarm_enabled()
        .then(|| start_analysis_prewarm(&workspace.root, dart_binary, &package_roots))
        .flatten();
    let artifact = prewarm_worker_aot(&workspace, dart_binary, &worker, is_helper, owned_lock)?;
    if let Some(analysis_prewarm) = analysis_prewarm {
        analysis_prewarm.wait_for_children();
    }
    let Some(artifact) = artifact else {
        return Ok(());
    };
    // Prewarm does not run the graph-key validation used by build/watch.
    workspace.read_package_config()?;
    println!("AOT prewarm ready: {}", artifact.display());
    Ok(())
}

fn load_prewarm_workspace(options: &Options) -> io::Result<Workspace> {
    Workspace::load(options.root.clone()).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot load workspace (run dart pub get first): {error}"),
        )
    })
}

/// `prewarm --background`: spawn a detached copy of this binary running the
/// foreground pipeline and return immediately. The workspace compile lock is
/// taken here and passed to the child through the environment, which both
/// makes a second `--background` invocation a no-op and lets concurrent
/// builds wait for the published artifact instead of recompiling.
pub(crate) fn run_prewarm_detached(
    options: &Options,
    workspace_lock: Option<crate::workspace_lock::WorkspaceLock>,
    coordination: Option<crate::workspace_lock::WorkspaceCoordination>,
) -> io::Result<()> {
    // Fail fast on an unresolved workspace before touching the lock.
    // The canonical workspace root must back every path the child recomputes:
    // the compile-lock comparison in `prepare_worker_aot` is textual.
    let workspace = load_prewarm_workspace(options)?;
    let generated_dir = workspace
        .root
        .join(".dart_tool")
        .join("build_runner_accelerator");
    fs::create_dir_all(&generated_dir)?;
    let lock_path = generated_dir.join(AOT_COMPILE_LOCK_NAME);
    let Some(lock) = acquire_background_aot_lock(&lock_path, AotCompileLockOwner::Prewarm)? else {
        eprintln!("Rust AOT prewarm is already running; nothing to do");
        return Ok(());
    };
    // Release workspace/coordination locks before spawning the detached child
    // so a workspace prewarm child can acquire its exclusive locks without
    // racing its own parent. The compile lock stays held until the child takes
    // ownership (or drops cleanly if spawning fails).
    drop(workspace_lock);
    drop(coordination);
    let result = spawn_detached_prewarm(
        options,
        &workspace,
        &generated_dir,
        lock.path(),
        lock.token(),
    );
    if result.is_ok() {
        lock.hand_off();
    }
    result
}

fn spawn_detached_prewarm(
    options: &Options,
    workspace: &Workspace,
    generated_dir: &Path,
    lock_path: &Path,
    lock_token: &str,
) -> io::Result<()> {
    use std::fs::OpenOptions;
    let log_path = generated_dir.join("prewarm.log");
    let log_stdout = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    let log_stderr = log_stdout.try_clone()?;
    let dart_binary = options.dart_binary.as_deref().unwrap_or("dart");
    let mut command = detached_prewarm_command()?;
    command
        .env_remove(crate::process::SUPERVISION_CONTEXT)
        .env_remove(crate::worker_kernel::BACKGROUND_AOT_HELPER_ENV)
        .env_remove(crate::worker_kernel::BACKGROUND_AOT_AFTER_EXIT_ENV)
        .env_remove(crate::worker_kernel::BACKGROUND_AOT_SPAWNER_ENV);
    command
        .args(["prewarm", "--root"])
        .arg(&workspace.root)
        .args(["--dart"])
        .arg(dart_binary)
        .current_dir(&workspace.root)
        .env(BACKGROUND_AOT_LOCK_ENV, lock_path)
        .env(BACKGROUND_AOT_LOCK_TOKEN_ENV, lock_token)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_stdout))
        .stderr(Stdio::from(log_stderr));
    command.args(&options.build_arguments);
    if let Some(current) = &options.current_package {
        command.args(["--current-package", current]);
    }
    if let Some(worker) = &options.worker {
        command.args(["--worker"]).arg(worker);
    }
    let child = spawn_detached_prewarm_child(&mut command)?;
    eprintln!(
        "Rust AOT prewarm running in background (pid {}); log: {}",
        child.id(),
        log_path.display()
    );
    // The child is reparented when this process exits, so it neither holds
    // the terminal nor needs a reaper here; it removes the lock on exit.
    Ok(())
}

/// Build the detached `prewarm` invocation for this platform: a new process
/// group so the child survives the terminal, and lowered scheduling priority
/// so setup-time work stays out of the developer's way.
#[cfg(unix)]
fn detached_prewarm_command() -> io::Result<Command> {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn nice(increment: i32) -> i32;
        fn setsid() -> i32;
    }
    let mut command = Command::new(std::env::current_exe()?);
    // SAFETY: pre_exec runs after fork, before exec; these libc calls do not
    // allocate or acquire Rust locks. setsid detaches the controlling terminal.
    unsafe {
        command.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            nice(19);
            Ok(())
        });
    }
    Ok(command)
}

#[cfg(windows)]
fn detached_prewarm_command() -> io::Result<Command> {
    Ok(Command::new(std::env::current_exe()?))
}

/// Preserve detachment and priority when an enclosing Windows job disallows
/// breakaway. The supervisor clears kill-on-close after successful prewarm setup.
#[cfg(windows)]
fn spawn_detached_prewarm_child(command: &mut Command) -> io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    let detached_flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | BELOW_NORMAL_PRIORITY_CLASS;
    spawn_with_breakaway_retry(|breakaway| {
        command.creation_flags(
            detached_flags
                | if breakaway {
                    CREATE_BREAKAWAY_FROM_JOB
                } else {
                    0
                },
        );
        command.spawn()
    })
}

#[cfg(not(windows))]
fn spawn_detached_prewarm_child(command: &mut Command) -> io::Result<std::process::Child> {
    command.spawn()
}

/// Retry only Windows ERROR_ACCESS_DENIED; other spawn errors keep their cause.
#[cfg(any(windows, test))]
fn spawn_with_breakaway_retry<T>(mut spawn: impl FnMut(bool) -> io::Result<T>) -> io::Result<T> {
    match spawn(true) {
        Err(error) if error.raw_os_error() == Some(5) => spawn(false),
        result => result,
    }
}

#[cfg(not(any(unix, windows)))]
fn detached_prewarm_command() -> io::Result<Command> {
    Ok(Command::new(std::env::current_exe()?))
}

pub(crate) fn unsupported<T>(reason: &str) -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "Native frontend cannot handle this request: {reason}. Run dart run build_runner directly if needed."
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::{EARLY_WORKER_MARKER_MAX_AGE, cleanup_stale_worker_readiness_markers};
    use std::fs::{self, File, FileTimes};
    use std::time::{Duration, SystemTime};

    #[test]
    fn preparation_context_preserves_io_kind_and_source() {
        let os_code = if cfg!(windows) { 5 } else { 13 };
        let error = super::contextual_error("prepare", std::io::Error::from_raw_os_error(os_code));
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(super::is_terminal_frontend_error(&error));
        assert!(!super::is_terminal_frontend_error(&std::io::Error::other(
            "builder failed"
        )));
        assert!(super::is_terminal_frontend_error(&std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported transition"
        )));
        assert!(error.to_string().contains("prepare"));
        let context = error.get_ref().unwrap();
        let source = context
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap();
        assert_eq!(source.raw_os_error(), Some(os_code));
    }

    #[test]
    fn breakaway_retry_is_scoped_to_access_denied() {
        for error in [None, Some(5), Some(2), Some(87)] {
            let mut attempts = Vec::new();
            let result = super::spawn_with_breakaway_retry(|breakaway| {
                attempts.push(breakaway);
                if breakaway && let Some(code) = error {
                    return Err(std::io::Error::from_raw_os_error(code));
                }
                Ok(23)
            });
            if error == Some(5) {
                assert_eq!(attempts, [true, false]);
                assert_eq!(result.unwrap(), 23);
            } else {
                assert_eq!(attempts, [true]);
                assert_eq!(result.as_ref().err().and_then(|e| e.raw_os_error()), error);
            }
        }
    }

    #[test]
    fn breakaway_retry_propagates_the_second_spawn_error() {
        let mut attempts = Vec::new();
        let result = super::spawn_with_breakaway_retry::<()>(|breakaway| {
            attempts.push(breakaway);
            Err(std::io::Error::from_raw_os_error(if breakaway {
                5
            } else {
                2
            }))
        });
        assert_eq!(attempts, [true, false]);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(2));
    }

    #[test]
    fn obsolete_or_incomplete_manifest_and_missing_local_worker_are_cache_misses() {
        let root = std::env::temp_dir().join(format!(
            "accelerator-manifest-contract-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("manifest.json");
        let local = root.join("local.dart");
        let stale = root.join("stale.dart");
        fs::write(&local, "local worker").unwrap();
        fs::write(&stale, "stale worker").unwrap();
        let mut valid = serde_json::json!({
            "version": 11, "asset_sources": {}, "fingerprint": "same", "trigger_digest": "stock", "worker_entrypoint": stale,
            "worker_source_digest": crate::digest::worker_source_digest(b"local worker"),
            "definitions": [{"id": "app:copy", "kind": "normal", "extensions": [{"input_suffix": ".txt", "input_match": "suffix", "input_anchored": false, "output_suffixes": [".out"]}], "build_to": "source", "phase": 0}],
            "builders": [{"id": "app:copy", "kind": "normal", "build_to": "source", "phase": 0, "target": "app:app", "package": "app", "is_root": true, "generate_for": ["**"]}]
        });
        for field in ["builders", "definitions"] {
            for entry in valid[field].as_array_mut().unwrap() {
                let object = entry.as_object_mut().unwrap();
                for name in [
                    "required_input_suffixes",
                    "excluded_input_suffixes",
                    "generate_for",
                    "generate_for_exclude",
                    "target_sources",
                    "target_sources_exclude",
                    "triggers",
                ] {
                    object.entry(name).or_insert_with(|| serde_json::json!([]));
                }
                object.insert("options".into(), serde_json::json!({}));
                object.insert("is_optional".into(), serde_json::json!(false));
                object.insert("output_is_optional".into(), serde_json::json!(false));
            }
        }
        valid["builders"][0]["target_order"] = serde_json::json!(0);
        valid["builders"][0]["target_dependencies"] = serde_json::json!([]);
        valid["builders"][0]["package_dependencies"] = serde_json::json!([]);
        fs::write(&path, valid.to_string()).unwrap();
        let hit = super::read_manifest(&path, "same", &local)
            .unwrap()
            .unwrap();
        assert_eq!(hit.worker_entrypoint, local.to_string_lossy());
        fs::write(&local, "a different catalog").unwrap();
        assert!(
            super::read_manifest(&path, "same", &local)
                .unwrap()
                .is_none()
        );
        fs::write(&local, "local worker").unwrap();
        let mut unbound = valid.clone();
        unbound
            .as_object_mut()
            .unwrap()
            .remove("worker_source_digest");
        fs::write(&path, unbound.to_string()).unwrap();
        assert!(
            super::read_manifest(&path, "same", &local)
                .unwrap()
                .is_none()
        );
        let mut empty = valid.clone();
        empty["builders"] = serde_json::json!([]);
        empty["definitions"] = serde_json::json!([]);
        fs::write(&path, empty.to_string()).unwrap();
        let hit = super::read_manifest(&path, "same", &local)
            .unwrap()
            .unwrap();
        assert!(hit.builders.is_empty());
        assert!(hit.definitions.is_empty());
        let config = crate::builder::rust_build_config_from_manifest(hit).unwrap();
        assert!(config.builders.is_empty());
        let mut dangling = valid.clone();
        dangling["definitions"] = serde_json::json!([]);
        fs::write(&path, dangling.to_string()).unwrap();
        assert!(
            super::read_manifest(&path, "same", &local)
                .unwrap()
                .is_none()
        );
        fs::write(&path, [0xff, 0xfe]).unwrap();
        assert!(
            super::read_manifest(&path, "same", &local)
                .unwrap()
                .is_none()
        );
        for (field, value) in [("kind", "post_process"), ("build_to", "cache")] {
            let mut mismatch = valid.clone();
            mismatch["builders"][0][field] = serde_json::json!(value);
            let decoded = serde_json::from_value(mismatch.clone()).unwrap();
            let error = crate::builder::rust_build_config_from_manifest(decoded).unwrap_err();
            assert!(error.to_string().contains("disagrees with definition"));
            fs::write(&path, mismatch.to_string()).unwrap();
            assert!(
                super::read_manifest(&path, "same", &local)
                    .unwrap()
                    .is_none()
            );
        }
        for field in [
            "is_root",
            "kind",
            "options",
            "target_order",
            "target_dependencies",
            "package_dependencies",
            "target_sources",
            "generate_for_exclude",
            "triggers",
        ] {
            let mut missing = valid.clone();
            missing["builders"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            fs::write(&path, missing.to_string()).unwrap();
            assert!(
                super::read_manifest(&path, "same", &local)
                    .unwrap()
                    .is_none()
            );
        }
        let mut old = valid.clone();
        old["version"] = serde_json::json!(8);
        fs::write(&path, old.to_string()).unwrap();
        assert!(
            super::read_manifest(&path, "same", &local)
                .unwrap()
                .is_none()
        );
        fs::write(&path, valid.to_string()).unwrap();
        fs::remove_file(&local).unwrap();
        assert!(
            super::read_manifest(&path, "same", &local)
                .unwrap()
                .is_none()
        );
        assert!(stale.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_removes_only_old_readiness_files() {
        let root = std::env::temp_dir().join(format!(
            "early-worker-readiness-cleanup-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let directory = root.join(".dart_tool/build_runner_accelerator");
        fs::create_dir_all(&directory).unwrap();
        let worker = directory.join("dynamic_worker.dart");
        let stale_json = directory.join(".early-worker-old.json");
        let stale_temp = directory.join(".early-worker-old.tmp");
        let recent = directory.join(".early-worker-active.json");
        let unrelated = directory.join(".early-worker-not-a-marker.txt");
        let marker_directory = directory.join(".early-worker-directory.json");
        for path in [&stale_json, &stale_temp, &recent, &unrelated] {
            File::create(path).unwrap();
        }
        fs::create_dir(&marker_directory).unwrap();
        let old_time = SystemTime::now() - EARLY_WORKER_MARKER_MAX_AGE - Duration::from_secs(1);
        for path in [&stale_json, &stale_temp] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(old_time))
                .unwrap();
        }

        cleanup_stale_worker_readiness_markers(&worker);

        assert!(!stale_json.exists());
        assert!(!stale_temp.exists());
        assert!(recent.exists());
        assert!(unrelated.exists());
        assert!(marker_directory.is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_manifest_validation_allows_trigger_only_and_keeps_other_rejections() {
        let root = std::env::temp_dir().join(format!(
            "accelerator-workspace-trigger-validation-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dart_tool = root.join(".dart_tool");
        fs::create_dir_all(&dart_tool).unwrap();
        fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
        let root_uri = format!(
            "file://{}",
            crate::workspace::canonicalize(&root)
                .unwrap()
                .to_string_lossy()
        );
        fs::write(
            dart_tool.join("package_config.json"),
            serde_json::json!({
                "configVersion": 2,
                "packages": [{
                    "name": "app",
                    "rootUri": root_uri,
                    "packageUri": "lib/"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
        let canonical_root = crate::workspace::canonicalize(&root).unwrap();
        let worker = root.join("worker.dart");
        fs::write(&worker, "// worker").unwrap();

        let make_manifest =
            |is_optional: bool, adds_to_library: bool, run_only_if_triggered: bool| {
                let mut options = serde_json::Map::new();
                if run_only_if_triggered {
                    options.insert(
                        "run_only_if_triggered".into(),
                        serde_json::Value::Bool(true),
                    );
                }
                let triggers = serde_json::json!([
                    {"kind": "import", "value": "app/marker.dart"},
                    {"kind": "annotation", "value": "Marker"}
                ]);
                let raw = serde_json::json!({
                    "version": 11,
                    "asset_sources": {},
                    "fingerprint": "same",
                    "trigger_digest": "stock",
                    "worker_entrypoint": worker,
                    "worker_source_digest": crate::digest::worker_source_digest(b"// worker"),
                    "definitions": [{
                        "id": "app:copy",
                        "kind": "normal",
                        "extensions": [{
                            "input_suffix": ".dart",
                            "input_match": "suffix",
                            "input_anchored": false,
                            "output_suffixes": [".out.dart"]
                        }],
                        "build_to": "source",
                        "phase": 0,
                        "is_optional": is_optional,
                        "output_is_optional": false,
                        "adds_to_library": adds_to_library,
                        "required_input_suffixes": [],
                        "excluded_input_suffixes": [],
                        "generate_for": [],
                        "generate_for_exclude": [],
                        "target_sources": [],
                        "target_sources_exclude": [],
                        "options": {},
                        "triggers": triggers
                    }],
                    "builders": [{
                        "id": "app:copy",
                        "kind": "normal",
                        "build_to": "source",
                        "phase": 0,
                        "target": "app:app",
                        "package": "app",
                        "is_root": true,
                        "is_optional": is_optional,
                        "output_is_optional": false,
                        "adds_to_library": adds_to_library,
                        "required_input_suffixes": [],
                        "excluded_input_suffixes": [],
                        "generate_for": ["**"],
                        "generate_for_exclude": [],
                        "target_sources": ["lib/**"],
                        "target_sources_exclude": [],
                        "options": options,
                        "triggers": triggers,
                        "target_order": 0,
                        "target_dependencies": [],
                        "package_dependencies": []
                    }]
                });
                serde_json::from_value::<crate::builder::BuilderManifestFile>(raw).unwrap()
            };

        let mut ws_options = crate::cli::Options::parse(
            [
                "build".into(),
                "--root".into(),
                root.to_string_lossy().into_owned(),
                "--workspace".into(),
            ]
            .into_iter(),
        )
        .unwrap();
        ws_options
            .workspace_output_packages
            .insert("app".into(), canonical_root);

        // Trigger-only normal builder is accepted in workspace mode.
        assert!(
            super::validate_native_manifest(
                &ws_options,
                &workspace,
                make_manifest(false, false, true),
                false,
            )
            .is_ok()
        );

        // Optional builder remains rejected in workspace mode.
        let optional_err = super::validate_native_manifest(
            &ws_options,
            &workspace,
            make_manifest(true, false, false),
            false,
        )
        .unwrap_err();
        assert!(
            optional_err.to_string().contains(
                "--workspace currently supports non-optional builders without shared parts"
            ),
            "unexpected error: {optional_err}"
        );

        // Shared-part builder remains rejected in workspace mode.
        let shared_err = super::validate_native_manifest(
            &ws_options,
            &workspace,
            make_manifest(false, true, false),
            false,
        )
        .unwrap_err();
        assert!(
            shared_err.to_string().contains(
                "--workspace currently supports non-optional builders without shared parts"
            ),
            "unexpected error: {shared_err}"
        );

        // Shared-library trigger-only builder remains rejected in single-package mode.
        let single_options = crate::cli::Options::parse(
            [
                "build".into(),
                "--root".into(),
                root.to_string_lossy().into_owned(),
            ]
            .into_iter(),
        )
        .unwrap();
        let shared_trigger_err = super::validate_native_manifest(
            &single_options,
            &workspace,
            make_manifest(false, true, true),
            false,
        )
        .unwrap_err();
        assert!(
            shared_trigger_err
                .to_string()
                .contains("shared-library trigger-only builders are outside the supported subset"),
            "unexpected error: {shared_trigger_err}"
        );

        // Build filters / output policies combined with trigger-only remain rejected.
        let filtered_options = crate::cli::Options::parse(
            [
                "build".into(),
                "--root".into(),
                root.to_string_lossy().into_owned(),
                "--build-filter=lib/**".into(),
            ]
            .into_iter(),
        )
        .unwrap();
        let filter_err = super::validate_native_manifest(
            &filtered_options,
            &workspace,
            make_manifest(false, false, true),
            false,
        )
        .unwrap_err();
        assert!(
            filter_err.to_string().contains(
                "output policies/build filters with optional, post-process, trigger-only or zero-output builders are outside the supported subset"
            ),
            "unexpected error: {filter_err}"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shared_library_rejects_optional_builder_between_contributor_phases() {
        let root = std::env::temp_dir().join(format!(
            "accelerator-shared-optional-phase-validation-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dart_tool = root.join(".dart_tool");
        fs::create_dir_all(&dart_tool).unwrap();
        fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
        let root_uri = format!(
            "file://{}",
            crate::workspace::canonicalize(&root)
                .unwrap()
                .to_string_lossy()
        );
        fs::write(
            dart_tool.join("package_config.json"),
            serde_json::json!({
                "configVersion": 2,
                "packages": [{
                    "name": "app",
                    "rootUri": root_uri,
                    "packageUri": "lib/"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let workspace = crate::workspace::Workspace::load(root.clone()).unwrap();
        let worker = root.join("worker.dart");
        fs::write(&worker, "// worker").unwrap();

        let make_entry =
            |id: &str, output: &str, phase: usize, is_optional: bool, adds_to_library: bool| {
                let def = serde_json::json!({
                    "id": id,
                    "kind": "normal",
                    "extensions": [{
                        "input_suffix": ".dart",
                        "input_match": "suffix",
                        "input_anchored": false,
                        "output_suffixes": [output]
                    }],
                    "build_to": "source",
                    "phase": phase,
                    "is_optional": is_optional,
                    "output_is_optional": false,
                    "adds_to_library": adds_to_library,
                    "required_input_suffixes": [],
                    "excluded_input_suffixes": [],
                    "generate_for": [],
                    "generate_for_exclude": [],
                    "target_sources": [],
                    "target_sources_exclude": [],
                    "options": {},
                    "triggers": []
                });
                let builder = serde_json::json!({
                    "id": id,
                    "kind": "normal",
                    "build_to": "source",
                    "phase": phase,
                    "target": "app:app",
                    "package": "app",
                    "is_root": true,
                    "is_optional": is_optional,
                    "output_is_optional": false,
                    "adds_to_library": adds_to_library,
                    "required_input_suffixes": [],
                    "excluded_input_suffixes": [],
                    "generate_for": ["**"],
                    "generate_for_exclude": [],
                    "target_sources": ["lib/**"],
                    "target_sources_exclude": [],
                    "options": {},
                    "triggers": [],
                    "target_order": 0,
                    "target_dependencies": [],
                    "package_dependencies": []
                });
                (def, builder)
            };

        let make_manifest = |optional_phase: usize| {
            let (d0, b0) = make_entry("app:first", ".first.txt", 0, false, true);
            let (d1, b1) = make_entry("app:opt", ".opt.txt", optional_phase, true, false);
            let (d2, b2) = make_entry("app:second", ".second.txt", 2, false, true);
            let raw = serde_json::json!({
                "version": 11,
                "asset_sources": {},
                "fingerprint": "same",
                "trigger_digest": "stock",
                "worker_entrypoint": worker,
                "worker_source_digest": crate::digest::worker_source_digest(b"// worker"),
                "definitions": [d0, d1, d2],
                "builders": [b0, b1, b2]
            });
            serde_json::from_value::<crate::builder::BuilderManifestFile>(raw).unwrap()
        };

        let options = crate::cli::Options::parse(
            [
                "build".into(),
                "--root".into(),
                root.to_string_lossy().into_owned(),
            ]
            .into_iter(),
        )
        .unwrap();

        let err = super::validate_native_manifest(&options, &workspace, make_manifest(1), false)
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "optional builders between the first and last shared-library contributor phases are outside the supported subset"
            ),
            "unexpected error: {err}"
        );

        assert!(
            super::validate_native_manifest(&options, &workspace, make_manifest(3), false).is_ok()
        );
        assert!(
            super::validate_native_manifest(&options, &workspace, make_manifest(0), false).is_ok()
        );

        fs::remove_dir_all(root).unwrap();
    }
}
