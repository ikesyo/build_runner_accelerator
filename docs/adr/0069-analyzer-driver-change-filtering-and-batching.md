# ADR 0069: Analyzer driver change filtering and batched invalidation

- Status: Accepted
- Date: 2026-12-13
- Amends: ADR 0059 (freshness on retained-driver package switches), ADR 0007
  (analyzer dependency-update validation gate)

## Context

`WorkerAnalysisDriverModel.updateDriver` synchronizes `AnalysisDriverFilesystem`
changes into the resident `AnalysisDriver` before resolution. Forwarding every
path in `filesystem.changedPaths` individually through `driver.changeFile` and
`driver.applyPendingFileChanges` has two structural costs:

1. **Unseen and unchanged paths**: clean filesystem restarts (including healthy
   `set_package` reuse under [ADR 0059](0059-analyzer-driver-reuse-on-package-switch.md))
   and phase transitions enqueue paths that the driver has never loaded or whose
   `(exists, contentHash)` already matches the driver's current `FileState`.
2. **Repeated cycle invalidation**: stock
   `AnalysisDriver._applyPendingFileChanges` invokes
   `_removePotentiallyAffectedLibraries` once per changed path. When `K` newly
   visible or modified generated parts belong to an `N`-library import cycle
   with `E` reverse-reference edges, reverse-reference traversal and
   `libraryContext` eviction scale as `O(K * (N + E))`.

## Decision

Extend `WorkerAnalysisDriverModel.updateDriver` to filter provably no-op
notifications from live analyzer state and batch multi-file invalidations into a
single `O(K + N + E)` reverse-reference traversal and eviction pass (plus `K`
per-file refreshes), bounded by upfront eligibility checks, conservative stock
fallback, and fail-closed poisoning on mutation errors.

### Analyzer-internal coupling boundary

The worker already imports private `analyzer` APIs to construct and integrate
`AnalysisDriverForPackageBuild`. This optimization adds explicit reliance on the
following internal members across the supported `analyzer` range:

| Internal interface | Assumed semantics |
| --- | --- |
| `DriverBasedUriConverter.driver` | Exposes the underlying `AnalysisDriver` from `currentSession.uriConverter`. |
| `AnalysisDriver.fsState`, `libraryContext`, `resourceProvider` | Expose the live file-system state, library context, and backing provider. |
| `AnalysisDriver.addedFiles`, `priorityFiles`, `hasPendingFileChanges`, `workPriority` | Identify an idle driver with no added files, priority files, or queued work. |
| `FileSystemState.getExistingFromPath`, `knownFilePaths`, `hasUri`, `collectAffected` | Report loaded `FileState`s, known paths, URI eligibility, and reverse references. |
| `FileState.exists`, `contentHash`, `refresh`, `kind` | Expose the last refreshed snapshot and refresh individual files in place. |
| `LibraryContext.remove`, `LibraryFileKind.disposeLibraryCycle`, `invalidateDiagnosticsBundleKey` | Evict affected library elements, dispose cycles, and clear diagnostics bundle keys. |
| `file_paths.isDart` | Matches `AnalysisDriver.changeFile` Dart-file eligibility. |

### Assumptions and conservative fallback

Fast-path eligibility is established **before** both skip filtering and
batching. The fast path runs only when:

- `driver.currentSession.uriConverter` unwraps to an `AnalysisDriver` whose
  `resourceProvider` is identical to `WorkerAnalysisDriverModel.filesystem`;
- `!internalDriver.hasPendingFileChanges`;
- `internalDriver.addedFiles.isEmpty`;
- `internalDriver.priorityFiles.isEmpty`;
- `internalDriver.workPriority == AnalysisDriverPriority.nothing`.

The worker additionally relies on serialized driver access through
`BuildResolver`'s single-slot `_driverPool`, on
`AnalysisDriverFilesystem.invalidate` being a no-op, and on the worker never
scheduling background added-file error production (making omission of
`_lastProducedSignatures` and `_lastProducedDiagnosticIds` removal for the first
`K - 1` batched paths benign).

Any unsupported driver shape, non-idle driver state, or unexpected discrepancy
during classification (such as a path present in `fsState.knownFilePaths`
without an active `FileState`, an active `FileState` missing from
`fsState.knownFilePaths`, or an active `FileState` failing `hasUri` /
`isDart`) falls back conservatively by forwarding the **full unfiltered**
`changedPaths` set to the stock `driver.changeFile` +
`driver.applyPendingFileChanges` loop.

### Direct `FileState` filtering and batched invalidation

- **Skip decisions consult live `FileState` directly** instead of wrapping
  `FileContentCache` with a duplicate observation map. This avoids per-read
  allocation and map-write overhead when metrics are off, avoids retaining
  historical path/hash entries across package switches, and prevents pre-refresh
  cache drift.
- Paths absent from both `fsState.getExistingFromPath(path)` and
  `fsState.knownFilePaths` are provably unseen by the driver and skipped.
- Paths whose active `FileState` matches `filesystem.get(path)` on both `exists`
  and `contentHash` are skipped as unchanged.
- When exactly one relevant path remains, it is applied through the stock
  `driver.changeFile` + `applyPendingFileChanges` path.
- When `K >= 2` relevant paths remain, the worker collects the union of
  `fsState.collectAffected` across all `K` paths, calls
  `libraryContext.remove` and `LibraryFileKind.disposeLibraryCycle` once over
  that union, invalidates each path's library diagnostics bundle key, calls
  `FileState.refresh()` directly on the first `K - 1` paths, and notifies the
  final path via `driver.changeFile` + `await driver.applyPendingFileChanges()`
  so private driver caches (`_resolvedLibraryCache`, `_priorityResults`) and the
  `AnalysisSession` update through the driver's own path.

### Fail-closed recovery policy

Because `filesystem.changedPaths` is cleared before applying updates and the
batched path mutates `libraryContext`, library cycles, and `FileState`s
directly, a mid-batch exception can leave the resident driver partially updated
with no safe in-place replay.

- Any exception during driver change application (batched or stock) poisons
  `WorkerAnalysisDriverModel` and latches `WorkerResetState.resolverPoisoned`.
- Once poisoned, the driver refuses all further use across
  `WorkerAnalysisDriverModel.updateDriver`, `WorkerResolversImpl.get`, the
  serialized driver pool (`_driverPool`), and every method on already-acquired
  `WorkerStepResolver` instances (including retries after a builder catches an
  exception and concurrent or already-queued requests such as same-entrypoint
  `Future.wait` calls, startup-gate waits, and `libraries` stream iteration,
  which fail closed before entering analyzer operations or returning results).
- `WorkerActionRunner` checks the poison latch after `builder.build` and
  `BuildStepImpl.complete()` so a builder catching the resolver exception cannot
  publish catch-path outputs.
- Recovery requires replacing the resolver and driver: `resetResolver` and
  `resetResolverDelta` force a clean restart (replacing the resolver when either
  poison latch is set), `setPackage` refuses `preserveState` and replaces the
  resolver, `reset` replaces the resolver when poisoned (reusing a healthy
  driver otherwise), and `startBuild` replaces the resolver.

### Compatibility-validation strategy

Private analyzer invalidation invariants can change subtly in minor releases
even when symbol names stay source-compatible.

- Do not widen the supported `analyzer` constraint in `pubspec.yaml`
  ([ADR 0007](0007-sdk-and-dependency-compatibility-window.md)) without running
  the real-driver resolution and invalidation test suite at both the supported
  floor and upper bound.
- Treat the retained real-driver stock-versus-batch differential test
  (comparing semantic results after each transition between two retained drivers
  — one forced through full unfiltered stock notification and one on the
  optimized path — across library cycles, unchanged owners with changing
  dependencies, dependent inferred types and resolved ASTs, visibility loss and
  recreation, mixed owner/part/directive batches, and clean-restart unchanged
  skips, with untouched-library element identity asserted on the optimized side,
  plus fault-injection and concurrent poison recovery) as a required
  dependency-update gate on every `analyzer` upgrade.

## Known limitations

- Skipping an unchanged `FileState` preserves more internal analyzer state than
  stock `FileState.refresh()`, which even when returning
  `FileStateRefreshResult.nothing` reconstructs `FileKind`, subtype mappings, and
  Dartdoc templates while stock invalidation also replaces `AnalysisSession` and
  clears caches. Under a healthy driver, fixed analysis options, and complete
  notification of changed dependents, this preserves equivalent resolution; any
  future analyzer release that relies on side effects of unchanged refreshes must
  be caught by the differential compatibility gate and handled by falling back to
  stock notification.
- If `AnalysisDriver._applyPendingFileChanges` throws synchronously before
  completing `_pendingFileChangesCompleters`, the awaited
  `driver.applyPendingFileChanges()` future never completes with an error, so
  in-process poison recovery in `WorkerAnalysisDriverModel.updateDriver` does
  not run. This behavior is inherited from the stock notification path
  (`_applyStockDriverFileChanges`); the batched path does not widen the window
  because its first `K - 1` refreshes are direct synchronous calls whose
  exceptions reach the poison catch and its final apply carries only a single
  path. The worker intentionally does not apply a timeout or bounded wait around
  `applyPendingFileChanges()`: because `_applyPendingFileChanges` blocks the
  event loop and a stock fallback over a large cycle can legitimately take
  seconds, a timeout cannot distinguish a dead scheduler from a slow apply and
  would risk poisoning healthy drivers on valid builds. Because
  `AnalysisDriverScheduler._run` has no `try`/`catch` around
  `driver._applyPendingFileChanges()` and the worker entrypoint installs no
  uncaught-asynchronous-error handler, such a throw surfaces as an unhandled
  asynchronous error that terminates the worker isolate/process (fail-stop at
  the worker boundary) rather than silently reusing inconsistent state; the
  frontend observes worker EOF and fails the build without publishing outputs.
  Required recovery is to discard and restart the worker rather than attempting
  in-place replay on the partially updated driver.

## Consequences

- Phase transitions that expose or modify many generated parts in large import
  cycles drop reverse-reference traversal and `libraryContext` eviction from
  `O(K * (N + E))` to `O(K + N + E)` (plus per-file `FileState.refresh()` work
  for the `K` changed files), and clean restarts / healthy `set_package`
  switches skip unseen and unchanged files without per-read `FileContentCache`
  wrapper overhead.
- Coupling to private `analyzer` invalidation internals increases maintenance
  sensitivity across `analyzer` upgrades; this is mitigated by upfront
  eligibility checks with full unfiltered stock fallback, fail-closed poison
  recovery, and floor/ceiling differential validation on dependency updates.
