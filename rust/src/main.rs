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
    let prewarm_role = classify_prewarm_role(
        &options,
        env::var_os(worker_kernel::BACKGROUND_AOT_HELPER_ENV).as_deref(),
        env::var_os(worker_kernel::BACKGROUND_AOT_LOCK_ENV).as_deref(),
        env::var_os(worker_kernel::BACKGROUND_AOT_LOCK_TOKEN_ENV).as_deref(),
        env::var_os(worker_kernel::BACKGROUND_AOT_AFTER_EXIT_ENV).as_deref(),
    );
    // --current-package is internal: only the verified detached prewarm
    // child may name the invoking package, because its root is already the
    // workspace root. Ordinary invocations always use discovery.
    if options.current_package.is_some()
        && !matches!(prewarm_role, PrewarmRole::DetachedPrewarmChild { .. })
    {
        return frontend::unsupported("--current-package is an internal argument");
    }
    // A verified detached prewarm child or non-deferred background AOT helper
    // owns its compile lock from process start: exits before the prewarm body
    // runs (a coordination conflict, the workspace-mode rejection, or an
    // absent worker entrypoint) must not leave the lock behind for the next
    // build to trip on. The guard lives until main returns and only removes
    // the lock if its on-disk token still matches this generation.
    // Verified after-exit helpers are the exception: they acquire the lock
    // only once their spawner has exited, so there is no lock to own yet, and
    // owning one here could remove a lock another helper holds when this
    // helper finds it contended. Unverified/user invocations never own an
    // inherited lock or enter deferred lock acquisition.
    let _background_lock = match &prewarm_role {
        PrewarmRole::DetachedPrewarmChild {
            lock_path,
            lock_token,
        } => Some(worker_kernel::BackgroundAotLock::from_verified(
            lock_path.clone(),
            lock_token.clone(),
        )),
        PrewarmRole::BackgroundHelper {
            lock_path,
            lock_token: Some(lock_token),
            after_exit: false,
            ..
        } => Some(worker_kernel::BackgroundAotLock::from_verified(
            lock_path.clone(),
            lock_token.clone(),
        )),
        PrewarmRole::User
        | PrewarmRole::BackgroundHelper {
            after_exit: true, ..
        }
        | PrewarmRole::BackgroundHelper {
            lock_token: None, ..
        } => None,
    };
    // A verified after-exit helper waits for its spawning build before taking
    // any lock: an idle helper holding the workspace coordination lock
    // could reject a concurrent workspace build. If the build outlives
    // the wait, the helper exits without compiling. The workspace-mode
    // rejection further below rechecks state after the wait.
    let _deferred_lock = match &prewarm_role {
        PrewarmRole::BackgroundHelper {
            lock_path,
            worker_path,
            after_exit: true,
            ..
        } => {
            if !worker_kernel::wait_for_background_spawner_exit() {
                return Ok(());
            }
            if !worker_path.is_file() {
                eprintln!(
                    "Rust worker background AOT skipped: worker entrypoint is absent ({})",
                    worker_path.display()
                );
                return Ok(());
            }
            match worker_kernel::acquire_deferred_background_aot_lock(lock_path)? {
                Some(lock) => Some(lock),
                // Another compile already holds the lock; this helper's
                // work is redundant.
                None => return Ok(()),
            }
        }
        PrewarmRole::User
        | PrewarmRole::DetachedPrewarmChild { .. }
        | PrewarmRole::BackgroundHelper {
            after_exit: false, ..
        } => None,
    };
    if let PrewarmRole::BackgroundHelper { worker_path, .. } = &prewarm_role
        && !worker_path.is_file()
    {
        eprintln!(
            "Rust worker background AOT skipped: worker entrypoint is absent ({})",
            worker_path.display()
        );
        return Ok(());
    }
    let active_compile_lock = _background_lock
        .as_ref()
        .or(_deferred_lock.as_ref())
        .map(worker_kernel::BackgroundAotLock::path);
    if matches!(
        prewarm_role,
        PrewarmRole::BackgroundHelper {
            bypass_workspace_locks: true,
            ..
        }
    ) {
        return frontend::run_aot_prewarm(
            &options,
            frontend::PrewarmExecution::Helper {
                owned_lock: active_compile_lock,
            },
        );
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
        if options.current_package.is_none() {
            options.current_package = Some(info.current_package.clone());
        }
        if !info.build_workspace {
            // Stock treats --workspace outside a Pub workspace as a single
            // package build; keep the same graph/configuration identity.
            options.settings.workspace = false;
        }
    }
    let is_workspace = discovery.as_ref().is_some_and(|info| info.build_workspace);
    // The named config lives at the workspace root package. Reject a
    // missing one before locks, workspace-mode preparation, or a detached
    // prewarm spawn, so the failure changes no state and background
    // prewarm reports it synchronously.
    if is_workspace
        && let Some(name) = options.settings.config_path()?
        && !options.root.join(&name).is_file()
    {
        return frontend::unsupported(&format!("configuration file not found: {name}"));
    }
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
        if let Some(current) = &options.current_package
            && !info.output_packages.contains_key(current)
        {
            return frontend::unsupported(
                "current package is not a workspace output package; retry from a workspace member",
            );
        }
        if matches!(options.command.as_str(), "build" | "watch") {
            for root in info.output_packages.values() {
                if root.join(frontend::STOCK_OUTPUT_POLICY_STATE).exists() {
                    return frontend::unsupported(
                        "legacy stock output-policy history cannot be reused; follow docs/compatibility-cleanup.md#safe-recovery",
                    );
                }
            }
        }
        let owned_aot_lock = if matches!(prewarm_role, PrewarmRole::DetachedPrewarmChild { .. }) {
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
                let execution = match prewarm_role {
                    PrewarmRole::BackgroundHelper { .. } => frontend::PrewarmExecution::Helper {
                        owned_lock: active_compile_lock,
                    },
                    PrewarmRole::DetachedPrewarmChild { .. } | PrewarmRole::User => {
                        frontend::PrewarmExecution::User {
                            owned_lock: active_compile_lock,
                        }
                    }
                };
                frontend::run_aot_prewarm(&options, execution)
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

/// Verified execution role for `prewarm` invocations, determined once before
/// taking any compile-lock guard and carried consistently through lock
/// ownership, workspace-mode exceptions, and compile mode selection.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PrewarmRole {
    /// Normal user execution (or any invocation whose internal env vars fail
    /// verification). Never owns an inherited compile lock, never waits for a
    /// spawner or takes a deferred lock, and never skips manifest preparation.
    User,
    /// Verified detached `prewarm --background` child spawned by
    /// `spawn_detached_prewarm`. Owns the pre-acquired `owner=prewarm` compile
    /// lock at `lock_path` whose on-disk token matches `lock_token`.
    DetachedPrewarmChild {
        lock_path: std::path::PathBuf,
        lock_token: String,
    },
    /// Verified background AOT helper spawned by `spawn_background_worker_aot`.
    /// Pure helpers for the generated worker (`bypass_workspace_locks == true`)
    /// bypass workspace discovery, coordination/workspace locks, and
    /// workspace-mode checks and rely solely on their compile lock. Worker
    /// override helpers (`bypass_workspace_locks == false`) retain the locked
    /// path while still running as helpers.
    BackgroundHelper {
        lock_path: std::path::PathBuf,
        /// Per-acquisition token verified against the on-disk lock for
        /// non-deferred helpers; `None` for after-exit helpers, which acquire
        /// a fresh tokenized lock after their spawner exits.
        lock_token: Option<String>,
        worker_path: std::path::PathBuf,
        bypass_workspace_locks: bool,
        after_exit: bool,
    },
}

fn resolve_worker_path_without_requiring_file(
    canonical_root: &std::path::Path,
    worker: &str,
) -> Option<std::path::PathBuf> {
    resolve_worker_path_without_requiring_file_with(canonical_root, worker, |path| {
        workspace::canonicalize(path)
    })
}

fn resolve_worker_path_without_requiring_file_with<F>(
    canonical_root: &std::path::Path,
    worker: &str,
    mut canonicalize: F,
) -> Option<std::path::PathBuf>
where
    F: FnMut(&std::path::Path) -> io::Result<std::path::PathBuf>,
{
    let worker_path = std::path::Path::new(worker);
    let resolved = if worker_path.is_absolute() {
        worker_path.to_path_buf()
    } else {
        canonical_root.join(worker_path)
    };
    if let Ok(canonical) = canonicalize(&resolved) {
        return Some(canonical);
    }
    // Walk upward past absent normal components so a transiently deleted
    // worker file (for example during manifest regeneration) still resolves
    // against its canonical existing ancestor. If the target itself reappears
    // before `symlink_metadata`, retrying `canonicalize` resolves it while
    // still rejecting dangling symlinks and non-normal segments over missing
    // paths.
    let mut current = resolved.as_path();
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(_) => match canonicalize(current) {
                Ok(mut result) => {
                    for component in tail.into_iter().rev() {
                        result.push(component);
                    }
                    return Some(result);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(current) {
                        Ok(_) => return None,
                        Err(meta_error) if meta_error.kind() == io::ErrorKind::NotFound => {
                            let Some(std::path::Component::Normal(name)) =
                                current.components().next_back()
                            else {
                                return None;
                            };
                            tail.push(name.to_os_string());
                            current = current.parent()?;
                        }
                        Err(_) => return None,
                    }
                }
                Err(_) => return None,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(std::path::Component::Normal(name)) = current.components().next_back()
                else {
                    return None;
                };
                tail.push(name.to_os_string());
                current = current.parent()?;
            }
            Err(_) => return None,
        }
    }
}

fn classify_prewarm_role(
    options: &cli::Options,
    helper_env: Option<&std::ffi::OsStr>,
    lock_env: Option<&std::ffi::OsStr>,
    lock_token_env: Option<&std::ffi::OsStr>,
    after_exit_env: Option<&std::ffi::OsStr>,
) -> PrewarmRole {
    if options.command != "prewarm" || options.background {
        return PrewarmRole::User;
    }
    let Some(lock_path) = lock_env.map(std::path::PathBuf::from) else {
        return PrewarmRole::User;
    };
    let Ok(canonical_root) = workspace::canonicalize(&options.root) else {
        return PrewarmRole::User;
    };
    let valid_token = lock_token_env
        .and_then(|value| value.to_str())
        .filter(|token| worker_kernel::is_valid_aot_compile_lock_token(token));
    if helper_env.is_some() {
        if options.settings.workspace {
            return PrewarmRole::User;
        }
        let Some(worker) = options.worker.as_deref() else {
            return PrewarmRole::User;
        };
        let Some(resolved_worker) =
            resolve_worker_path_without_requiring_file(&canonical_root, worker)
        else {
            return PrewarmRole::User;
        };
        let Some(expected_lock) = resolved_worker
            .parent()
            .map(|dir| dir.join(worker_kernel::AOT_COMPILE_LOCK_NAME))
        else {
            return PrewarmRole::User;
        };
        if lock_path != expected_lock {
            return PrewarmRole::User;
        }
        let after_exit = after_exit_env.is_some();
        let lock_token = if after_exit {
            None
        } else {
            let Some(token) = valid_token else {
                return PrewarmRole::User;
            };
            let matches_on_disk = worker_kernel::read_regular_aot_compile_lock_metadata(&lock_path)
                .ok()
                .flatten()
                .is_some_and(|metadata| {
                    metadata.owner == worker_kernel::AotCompileLockOwner::Helper
                        && metadata.token.as_deref() == Some(token)
                });
            if !matches_on_disk {
                return PrewarmRole::User;
            }
            Some(token.to_owned())
        };
        let expected_worker = canonical_root.join(frontend::WORKER_ENTRYPOINT_PATH);
        let bypass_workspace_locks = resolved_worker == expected_worker;
        return PrewarmRole::BackgroundHelper {
            lock_path,
            lock_token,
            worker_path: resolved_worker,
            bypass_workspace_locks,
            after_exit,
        };
    }
    if after_exit_env.is_some() {
        return PrewarmRole::User;
    }
    let Some(token) = valid_token else {
        return PrewarmRole::User;
    };
    let expected_lock = canonical_root
        .join(".dart_tool")
        .join("build_runner_accelerator")
        .join(worker_kernel::AOT_COMPILE_LOCK_NAME);
    if lock_path != expected_lock {
        return PrewarmRole::User;
    }
    let matches_on_disk = worker_kernel::read_regular_aot_compile_lock_metadata(&lock_path)
        .ok()
        .flatten()
        .is_some_and(|metadata| {
            metadata.owner == worker_kernel::AotCompileLockOwner::Prewarm
                && metadata.token.as_deref() == Some(token)
        });
    if !matches_on_disk {
        return PrewarmRole::User;
    }
    PrewarmRole::DetachedPrewarmChild {
        lock_path,
        lock_token: token.to_owned(),
    }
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
--workspace (build/watch/prewarm; non-optional builders, no filters/policies)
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
    use super::{
        PrewarmRole, classify_prewarm_role, resolve_worker_path_without_requiring_file,
        resolve_worker_path_without_requiring_file_with,
    };
    use std::ffi::OsStr;
    use std::fs;

    #[test]
    fn prewarm_role_classification_and_leaked_env_invariants() {
        let dir = crate::test_support::TempDir::new("prewarm-role");
        let root = crate::workspace::canonicalize(dir.path()).unwrap();
        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::create_dir_all(worker.parent().unwrap()).unwrap();
        fs::write(&worker, "// worker\n").unwrap();
        let custom_worker = root.join("custom_worker.dart");
        fs::write(&custom_worker, "// custom\n").unwrap();
        let other_dir = crate::test_support::TempDir::new("prewarm-role-other");
        let other_root = crate::workspace::canonicalize(other_dir.path()).unwrap();
        let other_worker = other_root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::create_dir_all(other_worker.parent().unwrap()).unwrap();
        fs::write(&other_worker, "// other\n").unwrap();

        let expected_lock = worker
            .parent()
            .unwrap()
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let custom_lock = root.join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let other_lock = other_worker
            .parent()
            .unwrap()
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let parse = |args: &[&str]| {
            crate::cli::Options::parse(args.iter().map(|arg| (*arg).to_owned())).unwrap()
        };
        let root_str = root.to_string_lossy().into_owned();
        let worker_str = worker.to_string_lossy().into_owned();
        let custom_str = custom_worker.to_string_lossy().into_owned();
        let other_str = other_worker.to_string_lossy().into_owned();

        let valid = parse(&["prewarm", "--root", &root_str, "--worker", &worker_str]);
        let relative = parse(&[
            "prewarm",
            "--root",
            &root_str,
            "--worker",
            crate::frontend::WORKER_ENTRYPOINT_PATH,
        ]);

        // After-exit generated worker helper needs no pre-existing lock file.
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: expected_lock.clone(),
                lock_token: None,
                worker_path: worker.clone(),
                bypass_workspace_locks: true,
                after_exit: true,
            }
        );
        assert_eq!(
            classify_prewarm_role(
                &relative,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: expected_lock.clone(),
                lock_token: None,
                worker_path: worker.clone(),
                bypass_workspace_locks: true,
                after_exit: true,
            }
        );

        // Non-deferred helper requires an on-disk `owner=helper` lock file with
        // a matching acquisition token; missing, legacy, wrong-owner, or
        // mismatched-token locks classify as User.
        let helper_token = "helper-token-gen1";
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(helper_token)),
                None,
            ),
            PrewarmRole::User
        );
        fs::write(
            &expected_lock,
            format!("pid=123\nowner=prewarm\ntoken={helper_token}\n"),
        )
        .unwrap();
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(helper_token)),
                None,
            ),
            PrewarmRole::User
        );
        // Legacy lock without token cannot be inherited.
        fs::write(&expected_lock, "pid=123\nowner=helper\n").unwrap();
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                None,
            ),
            PrewarmRole::User
        );
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(helper_token)),
                None,
            ),
            PrewarmRole::User
        );
        // Same owner kind (`owner=helper`) with a different token cannot be inherited.
        fs::write(
            &expected_lock,
            format!("pid=123\nowner=helper\ntoken={helper_token}\n"),
        )
        .unwrap();
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new("helper-token-gen2")),
                None,
            ),
            PrewarmRole::User
        );
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                None,
            ),
            PrewarmRole::User
        );
        // Matching owner + token classifies as BackgroundHelper.
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(helper_token)),
                None,
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: expected_lock.clone(),
                lock_token: Some(helper_token.to_owned()),
                worker_path: worker.clone(),
                bypass_workspace_locks: true,
                after_exit: false,
            }
        );

        // Temporarily absent worker entrypoint must NOT demote a verified helper
        // (either non-deferred with matching token or after-exit) to User.
        fs::remove_file(&worker).unwrap();
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(helper_token)),
                None,
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: expected_lock.clone(),
                lock_token: Some(helper_token.to_owned()),
                worker_path: worker.clone(),
                bypass_workspace_locks: true,
                after_exit: false,
            }
        );
        assert_eq!(
            classify_prewarm_role(
                &relative,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: expected_lock.clone(),
                lock_token: None,
                worker_path: worker.clone(),
                bypass_workspace_locks: true,
                after_exit: true,
            }
        );
        fs::write(&worker, "// worker\n").unwrap();

        // Legitimate worker override helpers keep the locked path (`bypass_workspace_locks: false`).
        let custom = parse(&["prewarm", "--root", &root_str, "--worker", &custom_str]);
        let custom_token = "custom-helper-token";
        fs::write(
            &custom_lock,
            format!("pid=123\nowner=helper\ntoken={custom_token}\n"),
        )
        .unwrap();
        assert_eq!(
            classify_prewarm_role(
                &custom,
                Some(OsStr::new("1")),
                Some(custom_lock.as_os_str()),
                Some(OsStr::new(custom_token)),
                None,
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: custom_lock.clone(),
                lock_token: Some(custom_token.to_owned()),
                worker_path: custom_worker.clone(),
                bypass_workspace_locks: false,
                after_exit: false,
            }
        );
        assert_eq!(
            classify_prewarm_role(
                &custom,
                Some(OsStr::new("1")),
                Some(custom_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: custom_lock.clone(),
                lock_token: None,
                worker_path: custom_worker.clone(),
                bypass_workspace_locks: false,
                after_exit: true,
            }
        );
        // Mismatched lock path on a worker override falls back to User.
        assert_eq!(
            classify_prewarm_role(
                &custom,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(helper_token)),
                None,
            ),
            PrewarmRole::User
        );
        let other = parse(&["prewarm", "--root", &root_str, "--worker", &other_str]);
        assert_eq!(
            classify_prewarm_role(
                &other,
                Some(OsStr::new("1")),
                Some(other_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::BackgroundHelper {
                lock_path: other_lock.clone(),
                lock_token: None,
                worker_path: other_worker.clone(),
                bypass_workspace_locks: false,
                after_exit: true,
            }
        );

        // Verified detached prewarm child requires no helper/after-exit env,
        // `owner=prewarm`, and a matching acquisition token.
        let ws = parse(&["prewarm", "--root", &root_str, "--workspace"]);
        let prewarm_token = "prewarm-token-gen1";
        fs::write(
            &expected_lock,
            format!("pid=123\nowner=prewarm\ntoken={prewarm_token}\n"),
        )
        .unwrap();
        assert_eq!(
            classify_prewarm_role(
                &ws,
                None,
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(prewarm_token)),
                None,
            ),
            PrewarmRole::DetachedPrewarmChild {
                lock_path: expected_lock.clone(),
                lock_token: prewarm_token.to_owned(),
            }
        );
        // Same owner kind (`owner=prewarm`) with a different or missing token
        // must NOT inherit another process's lock.
        assert_eq!(
            classify_prewarm_role(
                &ws,
                None,
                Some(expected_lock.as_os_str()),
                Some(OsStr::new("prewarm-token-gen2")),
                None,
            ),
            PrewarmRole::User
        );
        assert_eq!(
            classify_prewarm_role(&ws, None, Some(expected_lock.as_os_str()), None, None),
            PrewarmRole::User
        );
        // Legacy `owner=prewarm` lock without token must NOT be inherited.
        fs::write(&expected_lock, "pid=123\nowner=prewarm\n").unwrap();
        assert_eq!(
            classify_prewarm_role(
                &ws,
                None,
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(prewarm_token)),
                None,
            ),
            PrewarmRole::User
        );
        assert_eq!(
            classify_prewarm_role(&ws, None, Some(expected_lock.as_os_str()), None, None),
            PrewarmRole::User
        );

        // Leaked helper env on `prewarm --workspace` must classify as User (never own/delete lock).
        fs::write(
            &expected_lock,
            format!("pid=123\nowner=prewarm\ntoken={prewarm_token}\n"),
        )
        .unwrap();
        assert_eq!(
            classify_prewarm_role(
                &ws,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(prewarm_token)),
                None,
            ),
            PrewarmRole::User
        );
        // Leaked AFTER_EXIT on `prewarm --workspace` must also classify as User.
        assert_eq!(
            classify_prewarm_role(
                &ws,
                None,
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(prewarm_token)),
                Some(OsStr::new("1")),
            ),
            PrewarmRole::User
        );
        assert_eq!(
            classify_prewarm_role(
                &ws,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(prewarm_token)),
                Some(OsStr::new("1")),
            ),
            PrewarmRole::User
        );
        // Leaked lock env pointing to a helper or compile lock must not classify as DetachedPrewarmChild.
        for foreign in [
            format!("pid=123\nowner=helper\ntoken={prewarm_token}\n"),
            format!("pid=123\nowner=compile\ntoken={prewarm_token}\n"),
            "pid=123\n".to_owned(),
        ] {
            fs::write(&expected_lock, foreign).unwrap();
            assert_eq!(
                classify_prewarm_role(
                    &ws,
                    None,
                    Some(expected_lock.as_os_str()),
                    Some(OsStr::new(prewarm_token)),
                    None,
                ),
                PrewarmRole::User
            );
        }
        fs::remove_file(&expected_lock).unwrap();
        assert_eq!(
            classify_prewarm_role(
                &ws,
                None,
                Some(expected_lock.as_os_str()),
                Some(OsStr::new(prewarm_token)),
                None,
            ),
            PrewarmRole::User
        );

        // Missing lock env, --background, non-prewarm, or missing --worker => User.
        assert_eq!(
            classify_prewarm_role(
                &valid,
                Some(OsStr::new("1")),
                None,
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::User
        );
        let bg = parse(&[
            "prewarm",
            "--root",
            &root_str,
            "--worker",
            &worker_str,
            "--background",
        ]);
        assert_eq!(
            classify_prewarm_role(
                &bg,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::User
        );
        let build = parse(&["build", "--root", &root_str, "--worker", &worker_str]);
        assert_eq!(
            classify_prewarm_role(
                &build,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::User
        );
        let no_worker = parse(&["prewarm", "--root", &root_str]);
        assert_eq!(
            classify_prewarm_role(
                &no_worker,
                Some(OsStr::new("1")),
                Some(expected_lock.as_os_str()),
                None,
                Some(OsStr::new("1")),
            ),
            PrewarmRole::User
        );
    }

    #[test]
    fn resolve_worker_path_handles_reappearing_file_and_rejects_dangling_symlink() {
        let dir = crate::test_support::TempDir::new("resolve-worker-path");
        let root = crate::workspace::canonicalize(dir.path()).unwrap();
        let worker = root.join(crate::frontend::WORKER_ENTRYPOINT_PATH);
        fs::create_dir_all(worker.parent().unwrap()).unwrap();

        // Reproduce the reappearance sequence: initial `canonicalize` fails
        // because the worker is transiently absent, then the worker is
        // recreated before `symlink_metadata` observes `tail.is_empty()`.
        let mut calls = 0usize;
        let resolved = resolve_worker_path_without_requiring_file_with(
            &root,
            crate::frontend::WORKER_ENTRYPOINT_PATH,
            |path| {
                calls += 1;
                let result = crate::workspace::canonicalize(path);
                if calls == 1 {
                    assert!(result.is_err());
                    fs::write(&worker, "// recreated worker\n").unwrap();
                }
                result
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(resolved, Some(worker.clone()));

        // Reproduce the disappearance sequence: initial `canonicalize` fails
        // while the worker is absent, the worker reappears before
        // `symlink_metadata`, and is then removed before the retry
        // `canonicalize`. Path resolution must continue walking upward instead
        // of returning `None` and demoting the helper to `User`.
        fs::remove_file(&worker).unwrap();
        let mut vanish_calls = 0usize;
        let resolved_after_vanish = resolve_worker_path_without_requiring_file_with(
            &root,
            crate::frontend::WORKER_ENTRYPOINT_PATH,
            |path| {
                vanish_calls += 1;
                if vanish_calls == 1 {
                    let result = crate::workspace::canonicalize(path);
                    assert!(result.is_err());
                    fs::write(&worker, "// transient worker\n").unwrap();
                    return result;
                }
                if vanish_calls == 2 {
                    assert_eq!(path, worker.as_path());
                    fs::remove_file(&worker).unwrap();
                }
                crate::workspace::canonicalize(path)
            },
        );
        assert_eq!(vanish_calls, 3);
        assert_eq!(resolved_after_vanish, Some(worker.clone()));

        // A persistently absent worker still resolves via its canonical parent.
        assert_eq!(
            resolve_worker_path_without_requiring_file(
                &root,
                crate::frontend::WORKER_ENTRYPOINT_PATH,
            ),
            Some(worker.clone())
        );

        // A dangling symlink still fails the retried `canonicalize` and is rejected.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("missing_target.dart"), &worker).unwrap();
            assert_eq!(
                resolve_worker_path_without_requiring_file(
                    &root,
                    crate::frontend::WORKER_ENTRYPOINT_PATH,
                ),
                None
            );
        }
    }
}
