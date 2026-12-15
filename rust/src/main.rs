mod build;
mod build_filter;
mod builder;
mod cli;
mod compile_isolation;
mod dependency_patches;
mod file_stamp;
mod frontend;
mod manifest_generator;
mod metrics;
mod plan;
mod process;
mod runner_compatibility;
mod snapshot;
#[cfg(test)]
mod test_support;
mod validated_digest;
mod watch;
mod worker_kernel;
mod workspace;
mod workspace_discovery;
mod workspace_mode;

pub(crate) use bra_core::atomic_file;
pub(crate) use bra_core::digest;
pub(crate) use bra_core::pattern;
pub(crate) use bra_core::placeholders;
pub(crate) use bra_core::workspace_lock;
pub(crate) use bra_model::graph;
pub(crate) use bra_model::protocol;
pub(crate) use bra_model::shared_library;
pub(crate) use bra_model::visibility;
pub(crate) use bra_telemetry as telemetry;
pub(crate) use bra_telemetry::wall;
pub(crate) use bra_worker as worker;

use std::env;
use std::io;

fn main() {
    // Report errors as readable messages instead of returning them from
    // `main`, which would print the `Debug` form of the error (for example
    // `Error: Custom { kind: Other, error: "..." }`) as the final line.
    if let Err(error) = run() {
        eprintln!("build_runner_accelerator: {error}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    if let Some(code) = process::supervise()? {
        std::process::exit(code);
    }
    let mut options = cli::Options::parse(env::args().skip(1))?;
    if options.show_help {
        print_usage();
        return Ok(());
    }
    if options.show_version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if !options.native_supported() {
        return frontend::unsupported(&format!(
            "unsupported command or arguments: {} {:?}",
            options.command, options.build_arguments
        ));
    }
    let helper_bypass = is_background_aot_helper_bypass(
        &options,
        env::var_os(worker_kernel::BACKGROUND_AOT_HELPER_ENV).as_deref(),
        env::var_os(worker_kernel::BACKGROUND_AOT_LOCK_ENV).as_deref(),
    );
    // A background AOT helper owns its compile lock from process start:
    // exits before the prewarm body runs (a coordination conflict, the
    // workspace-mode rejection) must not leave the lock behind for the
    // next build to trip on. The guard lives until main returns.
    // After-exit helpers are the exception: they acquire the lock only
    // once their spawner has exited (in run_aot_prewarm), so there is
    // no lock to own yet, and owning one here could remove a lock
    // another helper holds when this helper finds it contended.
    let _background_lock = if options.command == "prewarm"
        && env::var_os(worker_kernel::BACKGROUND_AOT_AFTER_EXIT_ENV).is_none()
    {
        worker_kernel::take_background_aot_lock()
    } else {
        None
    };
    // An after-exit helper waits for its spawning build before taking
    // any lock: an idle helper holding the workspace coordination lock
    // could reject a concurrent workspace build. If the build outlives
    // the wait, the helper exits without compiling. The workspace-mode
    // rejection further below rechecks state after the wait.
    let _deferred_lock = if options.command == "prewarm"
        && env::var_os(worker_kernel::BACKGROUND_AOT_AFTER_EXIT_ENV).is_some()
    {
        if !worker_kernel::wait_for_background_spawner_exit() {
            return Ok(());
        }
        match worker_kernel::acquire_deferred_background_aot_lock()? {
            Some(lock) => Some(lock),
            // Another compile already holds the lock; this helper's
            // work is redundant.
            None => return Ok(()),
        }
    } else {
        None
    };
    if helper_bypass {
        return frontend::run_aot_prewarm(&options);
    }
    let original_root = options.root.clone();
    let discovery = if options.settings.workspace {
        if env::var("BUILD_RUNNER_ACCELERATOR_PLAN_ONLY").as_deref() == Ok("1") {
            return frontend::unsupported(
                "--workspace is not supported with plan-only diagnostics",
            );
        }
        Some(workspace_discovery::discover(&original_root)?)
    } else {
        None
    };
    if let Some(info) = &discovery {
        options.root = info.root.clone();
        if !info.build_workspace {
            // Stock treats --workspace outside a Pub workspace as a single
            // package build; keep the same graph/configuration identity.
            options.settings.workspace = false;
        }
    }
    let is_workspace = discovery.as_ref().is_some_and(|info| info.build_workspace);
    if options.command == "prewarm"
        && options.background
        && is_workspace
        && workspace_mode::has_marker(&options.root)?
        && worker_kernel::aot_compile_lock_is_active(&options.root)
    {
        eprintln!("Rust AOT prewarm is already running; nothing to do");
        return Ok(());
    }
    let _coordination = if is_workspace {
        Some(workspace_lock::WorkspaceCoordination::acquire(
            &options.root,
            true,
        )?)
    } else if options.command == "prewarm" {
        let root = workspace_mode::coordination_root(&options.root)?;
        Some(workspace_lock::WorkspaceCoordination::acquire(
            &root, false,
        )?)
    } else {
        None
    };
    // Hold exclusive ownership throughout native execution, including watch
    // and workspace prewarm (which writes workspace manifest/worker/marker state).
    let _workspace_lock = if is_workspace {
        let info = discovery.as_ref().unwrap();
        Some(workspace_lock::WorkspaceLock::acquire_all(
            info.output_packages
                .values()
                .map(std::path::PathBuf::as_path),
        )?)
    } else if matches!(options.command.as_str(), "build" | "watch") {
        Some(workspace_lock::WorkspaceLock::acquire(&options.root)?)
    } else {
        None
    };
    if is_workspace {
        let info = discovery.as_ref().unwrap();
        let checked = workspace_discovery::discover(&original_root)?;
        if checked != *info {
            return frontend::unsupported(
                "workspace configuration changed while acquiring locks; retry",
            );
        }
        options.workspace_output_packages = info.output_packages.clone();
        if matches!(options.command.as_str(), "build" | "watch") {
            for root in info.output_packages.values() {
                if root.join(frontend::STOCK_OUTPUT_POLICY_STATE).exists() {
                    return frontend::unsupported(
                        "legacy stock output-policy history cannot be reused; follow docs/compatibility-cleanup.md#safe-recovery",
                    );
                }
            }
        }
        let owned_aot_lock = if options.command == "prewarm" {
            _background_lock
                .as_ref()
                .map(worker_kernel::BackgroundAotLock::path)
        } else {
            None
        };
        workspace_mode::prepare(info, owned_aot_lock)?;
    } else {
        workspace_mode::reject_individual_after_workspace(&options.root)?;
    }
    if matches!(options.command.as_str(), "build" | "watch")
        && options
            .root
            .join(frontend::STOCK_OUTPUT_POLICY_STATE)
            .exists()
    {
        return frontend::unsupported(
            "legacy stock output-policy history cannot be reused; stop all builders and reset both build states as described in docs/compatibility-cleanup.md#safe-recovery",
        );
    }
    if matches!(options.command.as_str(), "build" | "watch") && !options.settings.only_check {
        options.settings.legacy_keep_modified_outputs =
            runner_compatibility::legacy_output_defaults(&options.root)?;
    }
    let settings = &options.settings;
    if settings.force_aot {
        // Single-threaded startup, before any workers are spawned.
        unsafe {
            env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", "force");
        }
    } else if settings.force_jit {
        unsafe {
            env::set_var("BUILD_RUNNER_ACCELERATOR_WORKER_AOT", "0");
        }
    }
    match options.command.as_str() {
        "build" => {
            let _wall = wall::Session::new();
            worker_kernel::apply_default_worker_aot_policy(&options.command);
            let result = build::run(&options);
            _wall.finish(result.is_ok());
            result
        }
        "watch" => {
            worker_kernel::apply_default_worker_aot_policy(&options.command);
            watch::run(&options)
        }
        "prewarm" => {
            if options.background {
                frontend::run_prewarm_detached(&options, _workspace_lock, _coordination)
            } else {
                frontend::run_aot_prewarm(&options)
            }
        }
        command => {
            print_usage();
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported command: {command}"),
            ))
        }
    }
}

/// Pure AOT compilation helpers spawned for the generated worker do not touch
/// build graphs, outputs, manifests, or workspace markers. When every helper
/// invariant holds (verified before taking any lock guard), they bypass
/// workspace discovery, coordination/workspace locks, and workspace-mode state
/// checks and rely solely on their compile lock.
fn is_background_aot_helper_bypass(
    options: &cli::Options,
    helper_env: Option<&std::ffi::OsStr>,
    lock_env: Option<&std::ffi::OsStr>,
) -> bool {
    if options.command != "prewarm"
        || helper_env.is_none()
        || options.settings.workspace
        || options.background
    {
        return false;
    }
    let Some(worker) = options.worker.as_deref() else {
        return false;
    };
    let Some(lock_path) = lock_env.map(std::path::PathBuf::from) else {
        return false;
    };
    let Ok(canonical_root) = workspace::canonicalize(&options.root) else {
        return false;
    };
    let expected_worker = canonical_root.join(frontend::WORKER_ENTRYPOINT_PATH);
    let worker_path = std::path::Path::new(worker);
    let resolved_worker = if worker_path.is_absolute() {
        worker_path.to_path_buf()
    } else {
        canonical_root.join(worker_path)
    };
    let Ok(canonical_worker) = workspace::canonicalize(&resolved_worker) else {
        return false;
    };
    if canonical_worker != expected_worker {
        return false;
    }
    let Some(expected_lock) = canonical_worker
        .parent()
        .map(|dir| dir.join(worker_kernel::AOT_COMPILE_LOCK_NAME))
    else {
        return false;
    };
    lock_path == expected_lock
}

fn print_usage() {
    print!(
        r#"build_runner_accelerator <build|watch|prewarm> [options]
Native execution only. Unsupported requests fail; run dart run build_runner directly if needed.
--mode was removed in 0.14.0; remove it from scripts and CI.
Options: --root PATH --dart PATH --jobs N --interval-ms N --worker PACKAGE:EXECUTABLE
--background (prewarm only), --force-aot | --force-jit
--define BUILDER=OPTION=VALUE --release | --no-release | -r --config NAME | -c NAME
--enable-experiment NAME (repeat or comma-separate)
--build-filter PATH (build/watch), --only-check | --keep-modified-outputs (build only)
--workspace (build/prewarm; non-optional builders, no filters/policies/config/defines)
--delete-conflicting-outputs | -d (retired; no effect), --help | -h, --version
Output policies and filters support the validated normal-builder demand subset.
Unsupported manifest/state/API transitions fail before output/graph publication.
Watch topology changes and watch after retained output history are unsupported.
Legacy stock output-policy history requires explicit recovery; see docs/compatibility-cleanup.md#safe-recovery.
"#
    );
}

#[cfg(test)]
mod tests {
    use super::is_background_aot_helper_bypass;
    use std::ffi::OsStr;
    use std::fs;

    #[test]
    fn background_aot_helper_bypass_requires_all_invariants() {
        let dir = crate::test_support::TempDir::new("helper-bypass");
        let root = crate::workspace::canonicalize(dir.path()).unwrap();
        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::create_dir_all(worker.parent().unwrap()).unwrap();
        fs::write(&worker, "// worker\n").unwrap();
        let custom_worker = root.join("custom_worker.dart");
        fs::write(&custom_worker, "// custom\n").unwrap();
        let other_dir = crate::test_support::TempDir::new("helper-bypass-other");
        let other_worker = other_dir
            .path()
            .join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::create_dir_all(other_worker.parent().unwrap()).unwrap();
        fs::write(&other_worker, "// other\n").unwrap();

        let expected_lock = worker
            .parent()
            .unwrap()
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let parse = |args: &[&str]| {
            crate::cli::Options::parse(args.iter().map(|arg| (*arg).to_owned())).unwrap()
        };
        let root_str = root.to_string_lossy().into_owned();
        let worker_str = worker.to_string_lossy().into_owned();

        // Exact generated worker + matching lock path + helper env => bypass.
        let valid = parse(&["prewarm", "--root", &root_str, "--worker", &worker_str]);
        assert!(is_background_aot_helper_bypass(
            &valid,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));

        // Relative generated worker path also resolves to the expected worker.
        let relative = parse(&[
            "prewarm",
            "--root",
            &root_str,
            "--worker",
            crate::frontend::WORKER_ENTRYPOINT_PATH,
        ]);
        assert!(is_background_aot_helper_bypass(
            &relative,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));

        // Missing helper env => no bypass.
        assert!(!is_background_aot_helper_bypass(
            &valid,
            None,
            Some(expected_lock.as_os_str()),
        ));

        // Missing or mismatched lock path => no bypass.
        assert!(!is_background_aot_helper_bypass(
            &valid,
            Some(OsStr::new("1")),
            None,
        ));
        let wrong_lock = root.join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        assert!(!is_background_aot_helper_bypass(
            &valid,
            Some(OsStr::new("1")),
            Some(wrong_lock.as_os_str()),
        ));

        // --workspace or --background => no bypass.
        let ws = parse(&[
            "prewarm",
            "--root",
            &root_str,
            "--worker",
            &worker_str,
            "--workspace",
        ]);
        assert!(!is_background_aot_helper_bypass(
            &ws,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));
        let bg = parse(&[
            "prewarm",
            "--root",
            &root_str,
            "--worker",
            &worker_str,
            "--background",
        ]);
        assert!(!is_background_aot_helper_bypass(
            &bg,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));

        // Non-prewarm command => no bypass.
        let build = parse(&["build", "--root", &root_str, "--worker", &worker_str]);
        assert!(!is_background_aot_helper_bypass(
            &build,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));

        // Missing --worker => no bypass.
        let no_worker = parse(&["prewarm", "--root", &root_str]);
        assert!(!is_background_aot_helper_bypass(
            &no_worker,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));

        // Worker override (custom path or another root's generated worker) => no bypass.
        let custom_str = custom_worker.to_string_lossy().into_owned();
        let custom = parse(&["prewarm", "--root", &root_str, "--worker", &custom_str]);
        assert!(!is_background_aot_helper_bypass(
            &custom,
            Some(OsStr::new("1")),
            Some(expected_lock.as_os_str()),
        ));
        let other_str = other_worker.to_string_lossy().into_owned();
        let other = parse(&["prewarm", "--root", &root_str, "--worker", &other_str]);
        let other_lock = other_worker
            .parent()
            .unwrap()
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        assert!(!is_background_aot_helper_bypass(
            &other,
            Some(OsStr::new("1")),
            Some(other_lock.as_os_str()),
        ));
    }
}
