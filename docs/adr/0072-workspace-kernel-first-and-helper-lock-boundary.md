# ADR 0072: Workspace kernel-first startup and background helper lock boundary

- Status: Accepted
- Date: 2026-12-16
- Extends: [ADR 0016](0016-early-worker-catalog.md), [ADR 0028](0028-setup-time-prewarm-command.md), [ADR 0045](0045-pub-workspace-builds.md)

## Context

Under [ADR 0045](0045-pub-workspace-builds.md), workspace builds acquire an exclusive coordination lock and all output-package workspace locks, while individual `prewarm` invocations acquire a shared coordination lock and are rejected once a workspace-mode marker exists. Because cold-cache one-shot builds spawn a background `prewarm` helper to compile the worker AOT executable after exit, workspace participants were gated out of kernel-first startup and fell back to synchronous AOT compilation on both the worker-resolution path and the early manifest-overlap compile path.

Separating pure background AOT compilation from workspace state-transition locks also exposes two concurrency hazards that do not occur under serialized workspace locking: a background helper publishing an older catalog into the fixed workspace-local `aot-sdk/bin/dynamic_worker` slot (or mutating `aot-sdk` symlinks) could clobber a newer catalog verified by a concurrent foreground build, and post-compile dependency digesting could pair an executable compiled from old builder sources with digests read after a concurrent edit.

## Decision

Separate the background AOT helper's lock boundary from workspace state transitions and enable kernel-first startup for Pub workspace participants on Unix when the machine-wide shared cache is available:

- **Strict helper bypass**: In `main.rs`, before creating any compile-lock guard, verify whether the invocation is a spawned background helper: `prewarm` with `BACKGROUND_AOT_HELPER_ENV`, without `--workspace` or `--background`, with an explicit `--worker` resolving to the generated worker `<root>/.dart_tool/build_runner_accelerator/dynamic_worker.dart`, and with `BACKGROUND_AOT_LOCK_ENV` matching `<worker_parent>/.aot-background.lock`. Only when every check passes does the helper skip workspace discovery, coordination/workspace locks, `workspace_mode::prepare`, and `reject_individual_after_workspace` and dispatch directly to `run_aot_prewarm` under its compile lock. After-exit helpers keep their deferred lock acquisition after spawner exit. Worker overrides and explicit user `prewarm` invocations keep the existing locked path.
- **Typed compile lock ownership**: Record the lock owner kind (`owner=helper`, `owner=prewarm`, or `owner=compile`) in `.aot-background.lock` at every acquisition site (background helper spawn, deferred after-exit acquisition, detached `prewarm --background`, and synchronous compile). `workspace_mode::prepare` permits only `owner=helper` locks alongside workspace execution; `prewarm`, `compile`, and unknown/legacy lock files remain rejected (preserving the detached `prewarm --workspace` parent-to-child handoff), and marker topology and individual graph/journal checks are unchanged.
- **Shared-only helper publication for workspace participants**: Helpers running for a Pub workspace participant publish exclusively to the content-keyed shared AOT cache (`worker-aot/<key>/`), writing metadata last, and never write to the workspace-local `aot-sdk/bin` slot or mutate the `aot-sdk` symlink facade. Foreground builds materialize and validate shared artifacts into `aot-sdk` via staged `restore_shared_aot`. Single-package helpers retain workspace-local publication.
- **Pre-publish dependency stability check**: Before a background helper publishes an AOT artifact, verify that every depfile dependency outside the Dart SDK, compiler package-config snapshot, and worker entrypoint snapshot still exists and has a modification time strictly earlier than the compile start time. If any dependency changed at or after compile start, clean up temporary outputs, log one diagnostic line to stderr, and exit without publishing.
- **Helper analysis prewarm disabled**: `spawn_background_worker_aot` passes `BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM=0` to spawned helpers so background helpers do not contend on analysis prewarm shards or SDK summary locks. Explicit `prewarm --workspace` behavior is unchanged.
- **Worker resolution gate**: On the `AotRequest::Synchronous` cold-cache path, `resolve_worker_artifact` gates kernel-first startup on `cfg!(unix)` and `shared_cache_root(root).is_some()`, removing the workspace-participant and workspace-mode exclusions. The after-exit helper is still started only after kernel preparation succeeds.
- **Early kernel-first probe path**: For Unix regular `build` invocations under `AotRequest::Synchronous` when the workspace participates in a Pub workspace and the shared cache is available (and early catalog is enabled), `EarlyWorker` selects `EarlyWorkerKind::KernelFirst` (including `run_early_catalog`). Once the entrypoint appears, the early thread probes local/shared AOT without compiling: an AOT hit publishes AOT readiness, a cold miss compiles the worker kernel and publishes kernel readiness with package-config metadata, and any probe error, compile error, or panic settles readiness to `unavailable`. Early compilation never spawns a background helper; spawning stays solely in `resolve_worker_artifact`. Single-package builds, `--force-aot`, `--force-jit`, explicit worker artifacts, `watch`, `prewarm`, non-Unix platforms, and `BUILD_RUNNER_ACCELERATOR_EARLY_CATALOG=0` keep their existing behavior.

## Known Limitations

- **Mtime-preserving edits during background compile**: The helper stability check relies on dependency modification times (`mtime >= compile_started`). An edit that explicitly restores a dependency's prior mtime while a helper compiles is not detected by this check.
- **Stale compile locks**: If a background helper terminates abnormally without removing `.aot-background.lock`, workspace builds continue to run on kernel workers without failing, but new helpers cannot acquire the compile lock to populate AOT until the existing one-hour lock expiry elapses.
- **Unavailable shared cache**: In environments where `shared_cache_root` is `None`, kernel-first startup is disabled and builds fall back to synchronous AOT compilation.

## Consequences

- Cold Pub workspace builds on Unix start on a compiled kernel worker and populate the shared AOT cache in the background after exit, matching single-package startup behavior.
- Immediate follow-up workspace builds while a background helper is compiling proceed without coordination or compile-lock failures, and subsequent builds after the helper finishes restore and run the AOT worker without recompiling.
- Because `workspace_mode::prepare` continues to reject non-helper compile locks, individual graphs/journals, and topology changes, workspace state-transition safety is preserved.
