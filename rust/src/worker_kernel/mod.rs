mod compile;
mod lock;
mod policy;
mod shared_cache;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

pub(crate) use bra_model::worker_artifact::WorkerArtifact;
pub(crate) use compile::dart_sdk_root_for_binary;
#[allow(unused_imports)] // Preserve the existing crate::worker_kernel::BackgroundAotLock path.
pub(crate) use lock::BackgroundAotLock;
pub(crate) use lock::{
    AOT_COMPILE_LOCK_NAME, AotCompileLockOwner, acquire_background_aot_lock,
    acquire_deferred_background_aot_lock, aot_compile_lock_is_active,
    is_valid_aot_compile_lock_token, parse_aot_compile_lock_owner,
    read_regular_aot_compile_lock_metadata, wait_for_background_spawner_exit,
};
#[cfg(test)]
pub(crate) use lock::{acquire_background_aot_lock_with, read_aot_compile_lock_owner};
#[allow(unused_imports)]
// Preserve the existing crate::worker_kernel::BACKGROUND_AOT_SPAWNER_ENV path.
pub(crate) use policy::BACKGROUND_AOT_SPAWNER_ENV;
pub(crate) use policy::{
    BACKGROUND_AOT_AFTER_EXIT_ENV, BACKGROUND_AOT_HELPER_ENV, BACKGROUND_AOT_LOCK_ENV,
    BACKGROUND_AOT_LOCK_TOKEN_ENV, analysis_prewarm_enabled, apply_default_worker_aot_policy,
    background_aot_requested, env_flag_disabled, manifest_prewarm_enabled,
};
#[cfg(test)]
pub(crate) use shared_cache::aot_cache_key;
pub(crate) use shared_cache::{aot_sdk_identity, parse_depfile_dependencies, shared_cache_root};

use compile::{
    AotCompileMode, AotContext, absolute_worker_path, current_aot_from_context,
    ensure_aot_sdk_facade, prepare_aot_context, prepare_worker_aot, prepare_worker_aot_with_mode,
    prepare_worker_aot_with_owned_lock, prepare_worker_kernel, replace_file,
    spawn_background_worker_aot,
};
use policy::{
    AotRequest, aot_request, configured_prewarm_jobs, configured_worker_aot,
    configured_worker_kernel, default_prewarm_jobs,
};
use shared_cache::{
    kernel_stamp_is_current, restore_shared_aot, shared_aot_cache_writable,
    shared_aot_slot_writable,
};

use crate::workspace::{Workspace, canonicalize};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

/// Select the worker launch artifact using this build's prepared resolution.
/// Callers load a fresh Workspace at command/watch configuration boundaries;
/// AOT helpers must not reload it within that preparation unit.
///
/// The launcher requests a synchronous AOT worker for one-shot commands and
/// a background compile for `watch` by default. A synchronous request starts
/// on a cached AOT artifact when one exists; on a cold cache it starts on a
/// kernel worker and compiles AOT in the background for the next build. The
/// request can be disabled, made synchronous, or made strict through the
/// environment. An explicit AOT path takes precedence over every other mode.
///
pub(crate) fn resolve_worker_artifact(
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
    auto: bool,
) -> io::Result<WorkerArtifact> {
    let root = &workspace.root;
    if let Some(aot) = configured_worker_aot()? {
        return Ok(WorkerArtifact::Aot(aot));
    }
    if auto && is_dart_source(worker_executable) {
        match aot_request() {
            AotRequest::Force => {
                let aot = prepare_worker_aot(workspace, dart_binary, worker_executable)?;
                return Ok(WorkerArtifact::Aot(aot));
            }
            AotRequest::Synchronous => {
                // An explicit kernel artifact wins over the automatic
                // synchronous compile. `force` remains strict above.
                if let Some(kernel) = configured_worker_kernel()? {
                    return Ok(WorkerArtifact::Kernel(kernel));
                }
                match prepare_aot_context(workspace, dart_binary, worker_executable).and_then(
                    |context| {
                        let aot = current_or_restored_aot_from_context(&context)?;
                        Ok((aot, context))
                    },
                ) {
                    Ok((Some(aot), _)) => return Ok(WorkerArtifact::Aot(aot)),
                    Ok((None, context)) => {
                        // Cold cache: a synchronous AOT compile blocks the
                        // first action for tens of seconds, while a kernel
                        // compile is several times faster and its workers
                        // start quickly. Start on the kernel and let the AOT
                        // compile finish in the background; it publishes to
                        // the shared cache so the next build starts on AOT.
                        // The helper starts only once the kernel is ready:
                        // if kernel preparation failed, the synchronous AOT
                        // fallback below would wait on the compile lock the
                        // helper holds while the helper waits for this
                        // process to exit.
                        // Workspace-participant helpers publish only to the
                        // machine-wide shared cache (never mutating
                        // workspace-local `aot-sdk`), so kernel-first requires
                        // a writable publish slot (`worker-aot/<key>/`).
                        // Platforms without a liveness probe spawn no helper
                        // at all and also keep the synchronous compile, so
                        // their AOT cache still gets populated.
                        let can_kernel_first = if !cfg!(unix) {
                            false
                        } else if pub_workspace_participant(root) {
                            let writable = shared_aot_slot_writable(&context);
                            if !writable && shared_cache_root(root).is_some() {
                                eprintln!(
                                    "Rust shared AOT cache is not writable; compiling AOT synchronously"
                                );
                            }
                            writable
                        } else {
                            true
                        };
                        if can_kernel_first {
                            match prepare_worker_kernel(root, dart_binary, worker_executable) {
                                Ok(kernel) => {
                                    start_background_aot_compile_with_context(
                                        root,
                                        dart_binary,
                                        worker_executable,
                                        &context,
                                        "kernel",
                                    );
                                    return Ok(WorkerArtifact::Kernel(kernel));
                                }
                                Err(error) => {
                                    eprintln!(
                                        "Rust worker kernel cache unavailable; compiling AOT synchronously ({error})"
                                    );
                                }
                            }
                        }
                        match prepare_worker_aot(workspace, dart_binary, worker_executable) {
                            Ok(aot) => return Ok(WorkerArtifact::Aot(aot)),
                            Err(error) => {
                                eprintln!(
                                    "Rust worker AOT cache unavailable; using Dart script ({error})"
                                );
                                return Ok(WorkerArtifact::Script);
                            }
                        }
                    }
                    Err(error) => {
                        // The probe itself failed (for example a broken SDK
                        // layout); keep the previous blocking behavior.
                        eprintln!(
                            "Rust worker AOT cache check failed; compiling synchronously ({error})"
                        );
                        match prepare_worker_aot(workspace, dart_binary, worker_executable) {
                            Ok(aot) => return Ok(WorkerArtifact::Aot(aot)),
                            Err(error) => {
                                eprintln!(
                                    "Rust worker AOT cache unavailable; using kernel/script ({error})"
                                );
                            }
                        }
                    }
                }
            }
            AotRequest::Background => {
                // An explicit kernel artifact wins over the automatic
                // background selection and its cached-AOT result.
                if let Some(kernel) = configured_worker_kernel()? {
                    return Ok(WorkerArtifact::Kernel(kernel));
                }
                match prepare_aot_context(workspace, dart_binary, worker_executable)
                    .and_then(|context| {
                        if let Some(aot) = current_or_restored_aot_from_context(&context)? {
                            return Ok(Some(aot));
                        }
                        let started = spawn_background_worker_aot(
                            root,
                            dart_binary,
                            worker_executable,
                            &context,
                            false,
                        )?;
                        if started {
                            eprintln!(
                                "Rust worker AOT cache miss; using Dart script while AOT compiles in background"
                            );
                        } else {
                            eprintln!(
                                "Rust worker AOT compile is already running; using Dart script"
                            );
                        }
                        Ok(None)
                    }) {
                    Ok(Some(aot)) => return Ok(WorkerArtifact::Aot(aot)),
                    Ok(None) => return Ok(WorkerArtifact::Script),
                    Err(error) => {
                        eprintln!(
                            "Rust worker background AOT unavailable; using Dart script ({error})"
                        );
                        return Ok(WorkerArtifact::Script);
                    }
                }
            }
            AotRequest::Disabled => {}
        }
    }
    if let Some(kernel) = configured_worker_kernel()? {
        return Ok(WorkerArtifact::Kernel(kernel));
    }
    if !auto || !is_dart_source(worker_executable) {
        return Ok(WorkerArtifact::Script);
    }

    match prepare_worker_kernel(root, dart_binary, worker_executable) {
        Ok(kernel) => Ok(WorkerArtifact::Kernel(kernel)),
        Err(error) => {
            eprintln!("Rust worker kernel cache unavailable; using Dart script ({error})");
            Ok(WorkerArtifact::Script)
        }
    }
}

pub(crate) fn prewarm_worker_aot(
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
    is_helper: bool,
    owned_lock: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    if !is_dart_source(worker_executable) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AOT prewarm requires a Dart worker source",
        ));
    }
    let mode = AotCompileMode {
        lock_owner: if is_helper {
            AotCompileLockOwner::Helper
        } else {
            AotCompileLockOwner::Prewarm
        },
        is_helper,
        shared_only: is_helper && pub_workspace_participant(&workspace.root),
        owned_lock,
    };
    prepare_worker_aot_with_mode(workspace, dart_binary, worker_executable, mode)
}

/// Whether `root` takes part in a Pub workspace, as a member or as the
/// workspace root. Workspace-participant helpers publish only to the
/// content-keyed shared cache and never mutate workspace-local `aot-sdk`
/// state; workspace-participant regular builds also use the kernel-first
/// early probe path.
fn pub_workspace_participant(root: &Path) -> bool {
    let canonical = canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    match crate::workspace_mode::coordination_root(&canonical) {
        Ok(coordination) => {
            if coordination != canonical {
                return true;
            }
        }
        Err(_) => return true,
    }
    let pubspec = canonical.join("pubspec.yaml");
    crate::workspace_discovery::pubspec_opts_into_workspace(&pubspec).unwrap_or(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EarlyWorkerKind {
    Aot,
    Kernel,
    /// Probe for a cached/restorable AOT artifact without compiling; on a cold
    /// miss compile the worker kernel for manifest probes and leave background
    /// AOT helper spawning to `resolve_worker_artifact`.
    KernelFirst,
}

impl EarlyWorkerKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Aot => "AOT",
            Self::Kernel => "kernel",
            Self::KernelFirst => "kernel-first",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EarlyArtifactKind {
    Aot,
    Kernel,
}

impl EarlyArtifactKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Aot => "AOT",
            Self::Kernel => "kernel",
        }
    }
}

pub(crate) struct EarlyWorkerArtifact {
    pub(crate) kind: EarlyArtifactKind,
    pub(crate) path: PathBuf,
}

fn prepare_early_worker_kernel(
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
) -> io::Result<PathBuf> {
    let (config_path, config_source) = workspace.compiler_package_config();
    if fs::read_to_string(config_path)? != config_source {
        return Err(io::Error::other("worker package configuration changed"));
    }
    prepare_worker_kernel(&workspace.root, dart_binary, worker_executable)
}

/// Compiles the worker for manifest probes and normal build execution once
/// the manifest generator publishes the initial entrypoint.
///
/// The caller MUST join the returned handle before any other
/// worker compilation: temp files are named after the process id
/// and two concurrent compiles in one process would clobber each other.
pub(crate) fn early_worker_compile(
    kind: EarlyWorkerKind,
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
    readiness: Option<&Path>,
    owned_lock: Option<&Path>,
) -> thread::JoinHandle<io::Result<EarlyWorkerArtifact>> {
    let dart_binary = dart_binary.to_string();
    let worker_executable_for_compile = worker_executable.to_string();
    let owned_lock = owned_lock.map(Path::to_path_buf);
    early_worker_compile_with(
        workspace,
        worker_executable,
        readiness,
        move |workspace| match kind {
            EarlyWorkerKind::Aot => prepare_worker_aot_with_owned_lock(
                workspace,
                &dart_binary,
                &worker_executable_for_compile,
                owned_lock.as_deref(),
            )
            .map(|path| EarlyWorkerArtifact {
                kind: EarlyArtifactKind::Aot,
                path,
            }),
            EarlyWorkerKind::Kernel => {
                prepare_early_worker_kernel(workspace, &dart_binary, &worker_executable_for_compile)
                    .map(|path| EarlyWorkerArtifact {
                        kind: EarlyArtifactKind::Kernel,
                        path,
                    })
            }
            EarlyWorkerKind::KernelFirst => {
                match current_or_restored_aot(
                    workspace,
                    &dart_binary,
                    &worker_executable_for_compile,
                )? {
                    Some(aot) => Ok(EarlyWorkerArtifact {
                        kind: EarlyArtifactKind::Aot,
                        path: aot,
                    }),
                    None => prepare_early_worker_kernel(
                        workspace,
                        &dart_binary,
                        &worker_executable_for_compile,
                    )
                    .map(|path| EarlyWorkerArtifact {
                        kind: EarlyArtifactKind::Kernel,
                        path,
                    }),
                }
            }
        },
    )
}

fn early_worker_compile_with<F>(
    workspace: &Workspace,
    worker_executable: &str,
    readiness: Option<&Path>,
    compile: F,
) -> thread::JoinHandle<io::Result<EarlyWorkerArtifact>>
where
    F: FnOnce(&Workspace) -> io::Result<EarlyWorkerArtifact> + Send + 'static,
{
    // The thread is joined by frontend preparation before this unit ends.
    // Clone the validated workspace, never carry it into the detached helper.
    let workspace = workspace.clone();
    let worker_executable = worker_executable.to_string();
    let readiness = readiness.map(Path::to_path_buf);
    let source = fs::read_to_string(&worker_executable).ok();
    thread::spawn(move || {
        // A panic must also settle the invocation-local readiness marker.
        // Otherwise the Dart generator can wait the full readiness timeout
        // before it falls back to the source probe.
        let result = catch_worker_compile_panic(|| compile(&workspace));
        if let Some(readiness) = readiness {
            let message = match (&result, &source) {
                (Ok(artifact), Some(source))
                    if fs::read_to_string(&worker_executable).ok().as_ref() == Some(source) =>
                {
                    match artifact.kind {
                        EarlyArtifactKind::Aot => serde_json::json!({
                            "state": "ready", "path": artifact.path, "source": source, "kind": "aot"
                        }),
                        EarlyArtifactKind::Kernel => {
                            let (config_path, config_source) = workspace.compiler_package_config();
                            serde_json::json!({
                                "state": "ready", "path": artifact.path, "source": source, "kind": "kernel",
                                "package_config": config_path, "package_config_source": config_source
                            })
                        }
                    }
                }
                _ => serde_json::json!({"state": "unavailable"}),
            };
            // Invocation-local handoff: the generator also checks exact source.
            let temporary = readiness.with_extension("tmp");
            if fs::write(&temporary, message.to_string()).is_ok() {
                let _ = replace_file(&temporary, &readiness);
            }
        }
        result
    })
}

fn catch_worker_compile_panic<T, F>(compile: F) -> io::Result<T>
where
    F: FnOnce() -> io::Result<T>,
{
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(compile))
        .unwrap_or_else(|_| Err(io::Error::other("worker compilation panicked")))
}

/// Keep explicit artifacts and background AOT on their normal launch paths.
pub(crate) fn early_worker_kind(
    root: &Path,
    is_regular_build: bool,
    force_jit: bool,
) -> Option<EarlyWorkerKind> {
    let has_explicit_artifact = !matches!(configured_worker_aot(), Ok(None))
        || !matches!(configured_worker_kernel(), Ok(None));
    let request = aot_request();
    let workspace_participant = pub_workspace_participant(root);
    // Before the worker entrypoint exists, the content-derived cache key is
    // not yet known; probe the shared `worker-aot/` parent here and let
    // `resolve_worker_artifact` check the exact `worker-aot/<key>/` publish
    // slot once `AotContext` is prepared.
    let shared_cache_available = request == AotRequest::Synchronous
        && cfg!(unix)
        && is_regular_build
        && !has_explicit_artifact
        && workspace_participant
        && shared_aot_cache_writable(root);
    select_early_worker_kind(
        request,
        has_explicit_artifact,
        is_regular_build,
        force_jit,
        workspace_participant,
        shared_cache_available,
        cfg!(unix),
    )
}

fn select_early_worker_kind(
    request: AotRequest,
    has_explicit_artifact: bool,
    is_regular_build: bool,
    force_jit: bool,
    workspace_participant: bool,
    shared_cache_available: bool,
    unix: bool,
) -> Option<EarlyWorkerKind> {
    if has_explicit_artifact {
        return None;
    }
    match request {
        AotRequest::Force => Some(EarlyWorkerKind::Aot),
        AotRequest::Synchronous => {
            if unix && is_regular_build && workspace_participant && shared_cache_available {
                Some(EarlyWorkerKind::KernelFirst)
            } else {
                Some(EarlyWorkerKind::Aot)
            }
        }
        AotRequest::Disabled if is_regular_build && force_jit => Some(EarlyWorkerKind::Kernel),
        _ => None,
    }
}

/// Spawn JIT `AnalysisDriver` processes that prime the shared analyzer caches
/// during `prewarm`. In single-package mode (`package_roots` empty), shards
/// resolve the package's default source directories into the shared byte store.
/// In workspace mode (`package_roots` non-empty), the default is SDK-summary
/// warming only (`--dirs none`); setting
/// `BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS` opts into sweeping those
/// subdirectories across each output package root. The caller joins with
/// [`AnalysisPrewarm::wait_for_children`]; `None` means the shared byte store
/// is disabled, the accelerator package cannot be located, the workspace has
/// no package config yet, or another prewarm window already owns the shards.
pub(crate) fn start_analysis_prewarm(
    root: &Path,
    dart_binary: &str,
    package_roots: &[PathBuf],
) -> Option<AnalysisPrewarm> {
    spawn_analysis_prewarm_options(root, dart_binary, "prewarm", None, None, package_roots)
}

/// Same spawner bound to the manifest-generation window: the shards fill the
/// byte store while the generator kernel compiles, the early catalog runs,
/// the overlapped worker AOT builds and the factory probe executes. Dropping
/// the handle at the end of `generate_manifest` cuts them before real workers
/// spawn; `None` follows the same conditions as [`start_analysis_prewarm`].
pub(crate) fn start_manifest_analysis_prewarm(
    root: &Path,
    dart_binary: &str,
) -> Option<AnalysisPrewarm> {
    spawn_analysis_prewarm(root, dart_binary, "manifest")
}

fn is_dart_source(worker_executable: &str) -> bool {
    Path::new(worker_executable)
        .extension()
        .and_then(|extension| extension.to_str())
        == Some("dart")
}

/// Checks whether a pinned compiled worker still matches its current inputs.
/// Script workers are deliberately treated as current so a watch session does
/// not switch to an AOT worker that finished compiling after the session began.
pub(crate) fn pinned_worker_artifact_is_current(
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
    artifact: &WorkerArtifact,
) -> io::Result<bool> {
    let root = &workspace.root;
    match artifact {
        WorkerArtifact::Script => Ok(true),
        WorkerArtifact::Aot(path) => {
            if let Some(configured) = configured_worker_aot()? {
                return Ok(configured.as_path() == path.as_path());
            }
            let context = prepare_aot_context(workspace, dart_binary, worker_executable)?;
            Ok(current_aot_from_context(&context)?
                .as_ref()
                .is_some_and(|current| current.as_path() == path.as_path()))
        }
        WorkerArtifact::Kernel(path) => {
            if let Some(configured) = configured_worker_kernel()? {
                return Ok(configured.as_path() == path.as_path());
            }
            let worker_path = absolute_worker_path(root, Path::new(worker_executable))?;
            let kernel_path = worker_path.with_extension("dill");
            let depfile_path = PathBuf::from(format!("{}.d", kernel_path.display()));
            if !dart_sdk_root_for_binary(dart_binary).is_ok_and(|sdk_root| {
                kernel_stamp_is_current(root, &sdk_root, &kernel_path, &depfile_path, &worker_path)
            }) {
                return Ok(false);
            }
            Ok(canonicalize(kernel_path)?.as_path() == path.as_path())
        }
    }
}

pub(crate) fn background_worker_aot_if_ready(
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
) -> io::Result<Option<PathBuf>> {
    if !background_aot_requested() || !is_dart_source(worker_executable) {
        return Ok(None);
    }
    // Explicitly configured worker artifacts are never swapped for a cached
    // background AOT compile result.
    if configured_worker_aot()?.is_some() || configured_worker_kernel()?.is_some() {
        return Ok(None);
    }
    current_or_restored_aot(workspace, dart_binary, worker_executable)
}

/// Probe for an already-compiled AOT artifact for this worker: the
/// workspace-local slot first, then the machine-wide shared cache. Never
/// compiles; a miss returns `Ok(None)`.
fn current_or_restored_aot(
    workspace: &Workspace,
    dart_binary: &str,
    worker_executable: &str,
) -> io::Result<Option<PathBuf>> {
    let context = prepare_aot_context(workspace, dart_binary, worker_executable)?;
    current_or_restored_aot_from_context(&context)
}

fn current_or_restored_aot_from_context(context: &AotContext) -> io::Result<Option<PathBuf>> {
    if let Some(aot) = current_aot_from_context(context)? {
        ensure_aot_sdk_facade(context)?;
        return Ok(Some(aot));
    }
    if let Some(aot) = restore_shared_aot(context)? {
        ensure_aot_sdk_facade(context)?;
        return Ok(Some(aot));
    }
    Ok(None)
}

/// Kick off the background AOT compile for a cold cache, mirroring the
/// messages the background policy prints. Failures are reported and
/// swallowed: the caller proceeds on a fallback artifact either way.
fn start_background_aot_compile_with_context(
    root: &Path,
    dart_binary: &str,
    worker_executable: &str,
    context: &AotContext,
    fallback: &str,
) {
    // The helper defers its compile until the spawning process exits;
    // that wait needs a process-liveness probe, implemented only on
    // unix. Elsewhere the helper would compile alongside the build it
    // is meant to stay out of the way of, so no helper is started.
    #[cfg(not(unix))]
    {
        let _ = (root, dart_binary, worker_executable, context, fallback);
    }
    #[cfg(unix)]
    {
        match spawn_background_worker_aot(root, dart_binary, worker_executable, context, true) {
            Ok(true) => eprintln!(
                "Rust worker AOT cache miss; using {fallback} while AOT compiles in background"
            ),
            Ok(false) => {
                eprintln!("Rust worker AOT compile is already running; using {fallback}")
            }
            Err(error) => {
                eprintln!("Rust worker background AOT unavailable; using {fallback} ({error})")
            }
        }
    }
}

/// JIT analyzer prewarm spawned by `prewarm` to fill the shared byte
/// store.
///
/// `bin/prewarm_analysis.dart` resolves workspace sources through a plain Dart
/// `AnalysisDriver` writing the same content-addressed on-disk byte store the
/// compiled workers read (see `shared_analysis_cache_enabled` /
/// `lib/src/worker_resolvers.dart`), so worker first-touch analysis becomes a
/// disk hit instead of recomputing the same graph per worker.
pub(crate) struct AnalysisPrewarm {
    children: Vec<Child>,
}

impl AnalysisPrewarm {
    /// Wait for every prewarm process to finish on its own.
    pub(crate) fn wait_for_children(mut self) {
        for mut child in std::mem::take(&mut self.children) {
            let _ = child.wait();
        }
    }
}

impl Drop for AnalysisPrewarm {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
        }
        for child in &mut self.children {
            let _ = child.wait();
        }
        ANALYSIS_PREWARM_ACTIVE.store(false, Ordering::Release);
    }
}

fn prewarm_script_path(root: &Path) -> Option<PathBuf> {
    // The compiler view may copy only lib/. Locate the orchestration helper
    // in the original package, then compile it with the effective config.
    let config_path = crate::workspace_discovery::pub_resolution_root(root)
        .ok()?
        .join(".dart_tool/package_config.json");
    let text = fs::read_to_string(&config_path).ok()?;
    let config: serde_json::Value = serde_json::from_str(&text).ok()?;
    let package = config.get("packages")?.as_array()?.iter().find(|package| {
        package.get("name").and_then(|name| name.as_str()) == Some("build_runner_accelerator")
    })?;
    let root_uri = package.get("rootUri")?.as_str()?;
    let package_root = crate::workspace::resolve_uri(config_path.parent()?, root_uri);
    let script = package_root.join("bin/prewarm_analysis.dart");
    script.is_file().then_some(script)
}

/// Only one prewarm window runs per frontend process. The manifest-window
/// spawn subsumes the narrower compile-window spawn inside
/// `prepare_worker_aot`, which would otherwise double the shard count when
/// both are enabled.
static ANALYSIS_PREWARM_ACTIVE: AtomicBool = AtomicBool::new(false);

fn spawn_analysis_prewarm(root: &Path, dart_binary: &str, window: &str) -> Option<AnalysisPrewarm> {
    spawn_analysis_prewarm_options(root, dart_binary, window, None, None, &[])
}

fn analysis_prewarm_package_root_args(root: &Path, package_roots: &[PathBuf]) -> Vec<PathBuf> {
    package_roots
        .iter()
        .map(|package_root| {
            let relative = package_root.strip_prefix(root).unwrap_or(package_root);
            if relative.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                relative.to_path_buf()
            }
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct AnalysisPrewarmPlan {
    dirs: Option<String>,
    sdk_summary_only: bool,
    shards: usize,
    package_roots: Vec<PathBuf>,
}

fn analysis_prewarm_dirs_is_sdk_summary_only(dirs: Option<&str>) -> bool {
    dirs.is_some_and(|value| {
        value
            .split(',')
            .map(str::trim)
            .all(|dir| dir.is_empty() || dir == "none")
    })
}

fn resolve_analysis_prewarm_dirs(
    explicit_dirs: Option<&str>,
    env_dirs: Option<&str>,
    workspace_mode: bool,
) -> Option<String> {
    explicit_dirs
        .map(str::to_owned)
        .or_else(|| {
            env_dirs
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
        .or_else(|| workspace_mode.then(|| "none".to_owned()))
}

fn plan_analysis_prewarm(
    root: &Path,
    explicit_jobs: Option<usize>,
    default_jobs: usize,
    explicit_dirs: Option<&str>,
    env_dirs: Option<&str>,
    package_roots: &[PathBuf],
) -> AnalysisPrewarmPlan {
    let workspace_mode = !package_roots.is_empty();
    let dirs = resolve_analysis_prewarm_dirs(explicit_dirs, env_dirs, workspace_mode);
    let sdk_summary_only = analysis_prewarm_dirs_is_sdk_summary_only(dirs.as_deref());
    let shards = match explicit_jobs {
        Some(0) => 0,
        _ if sdk_summary_only => 1,
        Some(jobs) => jobs,
        None => default_jobs,
    };
    let package_roots = if sdk_summary_only {
        Vec::new()
    } else {
        analysis_prewarm_package_root_args(root, package_roots)
    };
    AnalysisPrewarmPlan {
        dirs,
        sdk_summary_only,
        shards,
        package_roots,
    }
}

fn spawn_analysis_prewarm_options(
    root: &Path,
    dart_binary: &str,
    window: &str,
    jobs: Option<usize>,
    dirs: Option<&str>,
    package_roots: &[PathBuf],
) -> Option<AnalysisPrewarm> {
    if env_flag_disabled("BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM")
        || !crate::worker::shared_analysis_cache_enabled()
    {
        return None;
    }
    if ANALYSIS_PREWARM_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let Some(script) = prewarm_script_path(root) else {
        ANALYSIS_PREWARM_ACTIVE.store(false, Ordering::Release);
        return None;
    };
    let explicit_jobs = jobs.or_else(configured_prewarm_jobs);
    let default_jobs = default_prewarm_jobs();
    let env_dirs = env::var("BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS").ok();
    let plan = plan_analysis_prewarm(
        root,
        explicit_jobs,
        default_jobs,
        dirs,
        env_dirs.as_deref(),
        package_roots,
    );
    if plan.shards == 0 {
        ANALYSIS_PREWARM_ACTIVE.store(false, Ordering::Release);
        return None;
    }
    let Ok(package_config) = crate::runner_compatibility::package_config(root) else {
        ANALYSIS_PREWARM_ACTIVE.store(false, Ordering::Release);
        return None;
    };
    let children: Vec<Child> = (0..plan.shards)
        .filter_map(|shard| {
            let mut command = Command::new(dart_binary);
            command
                .arg(format!("--packages={}", package_config.display()))
                .arg(&script)
                .arg("--shard")
                .arg(shard.to_string())
                .arg("--shards")
                .arg(plan.shards.to_string());
            if let Some(dirs) = &plan.dirs {
                command.arg("--dirs").arg(dirs);
            }
            for package_root in &plan.package_roots {
                command.arg("--package-root").arg(package_root);
            }
            command
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|error| {
                    eprintln!("analysis prewarm shard {shard} failed to spawn: {error}");
                    error
                })
                .ok()
        })
        .collect();
    if children.is_empty() {
        ANALYSIS_PREWARM_ACTIVE.store(false, Ordering::Release);
        None
    } else {
        let activity = if plan.sdk_summary_only {
            "warming SDK summary"
        } else {
            "resolving workspace sources"
        };
        eprintln!(
            "analysis prewarm[{window}]: {} shard(s) {activity}",
            children.len()
        );
        Some(AnalysisPrewarm { children })
    }
}
