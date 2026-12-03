# ADR 0059: Analyzer driver reuse on package switches

- Status: Accepted
- Date: 2026-11-29
- Extends: ADR 0058

## Decision

ADR 0058 introduced lightweight `set_package` switches that keep connection
transport state across root-package changes, while still replacing the Dart
worker's resolver on every switch. Because all packages in a workspace share the
same `PackageConfig`, SDK summary, and analyzer options, replacing the resolver
forces the first resolving action in the target package to recreate the
`AnalysisDriver` and reload SDK summary structures unnecessarily.

On a `set_package` switch, the worker retains its existing `WorkerResolversImpl`
and any already-initialized `AnalysisDriver` when the resolver is healthy:

- **Retention scope**: reuse applies only on the `set_package` path. Both
  `initialize` (including re-initialization for the same or a different package)
  and `reset` continue to replace the resolver.
- **Poison fallback**: if `resetState.resolverPoisoned` is set (from a failed
  deferred reset apply), `set_package` falls back to replacing the resolver
  before per-build state cleanup clears the poison flag. Unapplied pending
  resets without poison are discarded without preventing reuse.
- **State and graph reset**: on every switch, resources are disposed, step
  resolvers and the library-cycle graph are cleared (`resolver.reset(clearGraph:
  true)`), per-build caches and learned fingerprint ledgers are cleared, and a
  new `RemoteBuilderFilesystem` is started for the target package with clean
  build inputs.
- **Freshness**: starting the retained driver model with clean `BuildInputs`
  resets the filesystem phase to `0`, records every previously loaded path in
  `_changedPaths`, and clears the in-memory file map. Before the next
  resolution in the new package, `updateDriver` sends `changeFile` for those
  paths and awaits `applyPendingFileChanges`, invalidating cached resolved
  libraries and re-reading updated or deleted assets from the new package's
  filesystem view.

The `set-package-v1` wire protocol and frontend switch logic are unchanged for
non-preserving switches (same-build workspace switches opting into
`package-switch-preserve-state-v1` further retain build-scoped state and the
live filesystem in place; see
[ADR 0062](0062-workspace-package-switch-state.md)).
Reuse is observed with the existing per-action diagnostics (`driver_creations`
and `resolver_replacements`): after resolving in both the source and target
packages, a healthy `set_package` leaves both counters unchanged while a
comparable re-`initialize` increments both.

**Known limitation (SDK element cache)**: the retained `BuildResolver` caches
the `Future` of public SDK library elements (`_sdkLibraries`). If the first
resolver operation in the target package enumerates SDK elements (such as
`resolver.libraries`), that enumeration itself is SDK-only and
package-independent, but applying pending file changes to the driver is
deferred until the first `libraryFor` (or other `updateDriver`) call. Reaching
into a previous package's library through an enumerated element's `session`
before pending changes are applied can therefore observe stale results. This is
accepted as a known limitation; normal builder usage via `libraryFor`,
`compilationUnitFor`, and `isLibrary` applies pending file changes first and is
unaffected.

## Evidence and validation

- Runtime unit tests verify resolver instance retention and zero replacement
  count on healthy `setPackage`, replacement and poison clearing when poisoned,
  discard of unapplied pending resets without replacement, and continued
  replacement on re-`initialize` (`startBuild`) and `reset`.
- Real worker process tests verify across package switches that:
  - resolved inferred types reflect changes to shared dependency files and match
    a re-`initialize` baseline byte-for-byte,
  - `driver_creations` and `resolver_replacements` do not increase across a
    healthy `set_package` when both packages resolve (and do increase on
    re-`initialize`),
  - deleted and recreated shared files, overlay-only assets from the previous
    package, and round-trip switches (`A -> B -> A`) do not leak stale state,
  - unapplied pending incremental resets are discarded across `set_package`
    without leaking the previous package's dependency graph,
  - SDK library elements enumerated via `resolver.libraries` before a switch
    remain usable after `set_package` and match a re-`initialize` baseline.
