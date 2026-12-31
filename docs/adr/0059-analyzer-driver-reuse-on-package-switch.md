# ADR 0059: Analyzer driver reuse on package switches and resets

- Status: Accepted
- Date: 2026-11-29
- Extends: ADR 0058

## Decision

ADR 0058 introduced lightweight `set_package` switches that keep connection
transport state across root-package changes, while still replacing the Dart
worker's resolver on every switch. Because all packages in a workspace share the
same `PackageConfig`, SDK summary, and analyzer options, replacing the resolver
forces the first resolving action in the target package to recreate the
`AnalysisDriver` and reload SDK summary structures unnecessarily. The same cost
applies to healthy watch `reset` calls and non-poison clean restarts
(`restartCleanAfterReset`).

On a `set_package` switch, `reset`, or non-poison clean restart, the worker
retains its existing `WorkerResolversImpl` and any already-initialized
`AnalysisDriver` when the resolver is healthy:

- **Retention scope**: reuse applies to `set_package`, `reset`, and non-poison
  clean restarts (`restartCleanAfterReset`, reached via non-incremental
  `resetResolver`, missing-overlay fallback, and workspace delta `released`
  assets). `initialize` (`startBuild`, including re-initialization for the same
  or a different package) continues to replace the resolver.
- **Poison fallback**: if either poison latch is set
  (`resetState.resolverPoisoned` or `resolver.isPoisoned`), the worker falls
  back to replacing the resolver before per-build state cleanup clears the
  poison flag. In `reset()`, the poison union is rechecked after
  `resourceManager.disposeAll()` completes and before `_clearPerBuildState()`
  clears the latch. In `resetResolver` and `resetResolverDelta`,
  `forceCleanFromPoison` uses the union of both latches. If `_startBuild()`
  throws during `reset()` or `restartCleanAfterReset()`,
  `resetState.resolverPoisoned` is latched `true` (with `buildStarted` left
  `false`) before rethrowing so a later reset retries with replacement instead
  of early-returning success. Unapplied pending resets without poison are
  discarded without preventing reuse.
- **State and graph reset**: on every non-preserving `set_package` switch
  (`preserveState: false`, or when poisoned or unstarted) and on `reset`,
  resources are disposed, step resolvers and the library-cycle graph are cleared
  (`resolver.reset(clearGraph: true)`), per-build caches and learned fingerprint
  ledgers are cleared, and a new `RemoteBuilderFilesystem` is started with clean
  build inputs. Preserving `set_package` switches (`preserveState: true` on a
  healthy started build) retain the resolver, library-cycle graph, live
  `RemoteBuilderFilesystem` (updated via `updateBuildPackages`), caches,
  overlay, and reset ledger; see
  [ADR 0062](0062-workspace-package-switch-state.md). On non-poison
  `restartCleanAfterReset()`, step resolvers and the library-cycle graph are
  cleared (`resolver.reset(clearGraph: true)`) and a new
  `RemoteBuilderFilesystem` is started with clean build inputs while
  unchanged-asset caches, `producedOutputs`, and fingerprint-ledger entries
  already retained past caller invalidation remain intact (overlay extractions
  are cleared after `_startBuild()` succeeds).
- **Quiescence assumption**: `reset()` and `restartCleanAfterReset()` assume no
  resolver operation is in flight: IPC dispatch is serialized and build actions
  await resolver work before returning. Unapplied pending resets are discarded
  safely without awaiting deferred apply futures.
- **Freshness**: starting the retained driver model with clean `BuildInputs`
  resets the filesystem phase to `0`, records every previously loaded path in
  `_changedPaths`, and clears the in-memory file map. Before the next
  resolution, `updateDriver` synchronizes those paths via
  `_applyDriverFileChanges`
  ([ADR 0069](0069-analyzer-driver-change-filtering-and-batching.md)): on an
  eligible idle driver it skips unseen or unchanged `FileState` entries and
  batches multi-file invalidations (refreshing the first `K - 1` `FileState`s
  directly and routing only the final path through `changeFile` and
  `applyPendingFileChanges`), so individual `changeFile` notifications are not
  guaranteed for every path; otherwise it falls back to forwarding the full
  unfiltered `changedPaths` set through `changeFile` and
  `applyPendingFileChanges`. Either way, affected cached resolved libraries are
  invalidated and updated or deleted assets are re-read from the new filesystem
  view.
- **SDK summary and fingerprint memoization (replacement paths)**: when a
  resolver is replaced (`initialize` or poison recovery),
  `WorkerResolversImpl.get()` still runs `sharedSdkSummaryPath()` lock and
  dependency validation on every initialization, then reads bytes through a
  process-local single-entry cache keyed by normalized absolute path and
  `(size, modified, changed)` (mtime and ctime). On a miss, it stats before and
  after reading and stores the buffer only if the metadata is unchanged and the
  byte length matches `size`. At the `sharedAnalysisByteStore` level, the
  toolchain fingerprint is memoized by exact buffer identity,
  experiments snapshotted by value, analyzer root, and cache/snapshot path;
  fresh byte instances still run the full-content
  `cachedAnalysisByteStoreFingerprint` comparison. Disabled-byte-store
  handling runs before the memo.

The `set-package-v1` wire protocol and frontend switch logic are unchanged for
non-preserving switches (same-build workspace switches opting into
`package-switch-preserve-state-v1` further retain build-scoped state and the
live filesystem in place; see
[ADR 0062](0062-workspace-package-switch-state.md)).
Reuse is observed with the existing per-action diagnostics (`driver_creations`
and `resolver_replacements`): after resolving in both the source and target
packages (or across healthy watch resets and non-poison clean restarts), a
healthy transition leaves both counters unchanged while a poisoned fallback or
re-`initialize` increments both.

**Known limitation (SDK element cache)**: the retained `BuildResolver` caches
the `Future` of public SDK library elements (`_sdkLibraries`). This limitation
applies across healthy `set_package` switches, healthy `reset` calls, and
non-poison clean restarts. If the first resolver operation after such a boundary
enumerates SDK elements (such as `resolver.libraries`), that enumeration itself
is SDK-only and package-independent, but applying pending file changes to the
driver is deferred until the first `libraryFor` (or other `updateDriver`) call.
Reaching into an earlier build's or package's library through an enumerated
element's `session` before pending changes are applied can therefore observe
stale results. This is accepted as a known limitation; normal builder usage via
`libraryFor`, `compilationUnitFor`, and `isLibrary` applies pending file changes
first and is unaffected.

**Known limitation (SDK summary metadata memo)**: the single-entry SDK summary
bytes cache keys on normalized absolute path, `size`, `modified`, and `changed`.
A replacement of `sdk.sum` that preserves all three metadata fields within the
same process lifetime is not detected. Dependency validation in
`sharedSdkSummaryPath()` runs before every cache lookup, the stock generator
itself trusts `sdk.sum` bytes once dependencies match, and toolchain changes
rebuild the file (changing `modified` and `changed`). Fresh byte buffers passed
to `sharedAnalysisByteStore` (including prewarm) continue to run full-content
fingerprint snapshot comparison.

## Evidence and validation

- Runtime unit tests verify resolver instance retention and zero replacement
  count on healthy `setPackage`, `reset`, and non-poison clean restarts;
  replacement and poison clearing when either poison latch is set (including
  poison latched during `reset()` resource disposal); startup-failure poison
  latching and recovery on retry; discard of unapplied pending resets without
  replacement; and continued replacement on re-`initialize` (`startBuild`).
- SDK summary cache and fingerprint memo unit tests verify identical-instance
  hits, re-reads on size/mtime/ctime/path changes, no caching when metadata
  changes during read or length mismatches `size`, value-snapshotted experiment
  matching, and full comparison fallback for fresh byte instances.
- Real worker process tests verify across package switches and healthy resets
  that:
  - resolved inferred types reflect changes to shared dependency files and match
    a re-`initialize` baseline byte-for-byte,
  - `driver_creations` and `resolver_replacements` do not increase across a
    healthy `set_package` or healthy `reset` when both sides resolve (and do
    increase on re-`initialize`),
  - deleted and recreated shared files, overlay-only assets from the previous
    package, and round-trip switches (`A -> B -> A`) do not leak stale state,
  - unapplied pending incremental resets are discarded across `set_package`
    without leaking the previous package's dependency graph,
  - SDK library elements enumerated via `resolver.libraries` before a switch
    remain usable after `set_package` and match a re-`initialize` baseline.
