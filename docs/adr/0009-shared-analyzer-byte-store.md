# ADR 0009: Shared analyzer byte store across workers and builds

The per-key storage choice below is superseded by
[ADR 0030](0030-compatibility-cleanup-and-disposable-state.md). The
in-memory caching layer in front of the disk store is removed: it had
effectively zero hits on the measured warm clean workload, so it only added
retention overhead. The disk store instance is still kept per fingerprint
for the life of the worker process, preserving its index across phase
resets.

- Status: Accepted
- Date: 2026-09-26

## Context

The stock frontend runs the generated build script as one process, so every
builder and phase shares a single analyzer `AnalysisContextCollection` in
memory. The Rust frontend runs several worker processes, each constructing its
own driver, so the same package-resolution work is paid per worker and again
after each phase commit resets the resolver. On a large workspace this
duplicated analysis is the dominant clean-build gap versus stock.

The analyzer's `analysisDriver` accepts a `ByteStore`. The default
`MemoryByteStore` is process-local; `FileByteStore` persists resolved units
and element models addressed by content- and version-derived keys.

## Decision

- Construct each worker's analysis driver with a
  `MemoryCachingByteStore(FileByteStore(dir))` under the machine-wide cache
  root (`acceleratorCacheDirectory()`, overridable via
  `BUILD_RUNNER_ACCELERATOR_CACHE`): `byte_store/<fingerprint>`. The
  directory is shared by every worker in the build, across builds, and
  across checkouts of the same toolchain (ADR 0012).
  The store instance itself is kept per fingerprint for the life of the
  worker process so phase-reset driver rebuilds keep the in-memory layer the
  earlier phases already warmed; keys are content- and version-addressed and
  the memory layer never caches misses, so a rebuilt driver cannot observe a
  stale or phantom entry.
- `<fingerprint>` is the truncated SHA-256 of the SDK summary bytes, the
  enabled experiments, and the resolved analyzer package root. Byte-store keys
  do not include SDK or analyzer identity, so the fingerprint keeps entries
  built by a different toolchain unreachable rather than merely stale.
- Stale keys are never read back: they only occupy disk. We do not use
  `EvictingFileByteStore` because its eviction isolate owns cache cleanup in
  one process, which conflicts with concurrent independent workers.
- `BUILD_RUNNER_ACCELERATOR_BYTE_STORE=0` (also `false`/`off`) restores the
  previous process-local `MemoryByteStore` behavior for debugging and A/B
  measurement.
- While the shared store is enabled, the scheduler fans homogeneous
  resolver-backed batches out across the worker pool instead of pinning them
  to one resident worker. The per-instance serialization in ADR 0005 existed
  to avoid independent AnalysisDrivers repeating the same workspace analysis;
  with a shared store that duplicated work is already cheap, so parallelism
  wins. Dispatch is still capped at roughly half the pool
  (`ceil(jobs / 2)`, but at least two so `--jobs 2` does not serialize the
  resolver phase) because every extra worker re-pays analysis warm-up;
  workers stay resident, so the cap only limits how many take part in a
  resolver phase, not pool size. When the store is disabled the serial
  policy is kept unchanged. The frontend and the worker read the same
  `BUILD_RUNNER_ACCELERATOR_BYTE_STORE` variable so the scheduling policy
  always matches the driver's cache mode.

## Consequences

- Clean warm-build execution approaches stock single-process time, and with
  resolver fan-out can run below it (the resolver phases no longer serialize
  on one worker).
- Resolver-backed actions still report resolver usage per request, so
  disabling the store mid-session (watch mode) falls back to the serial
  policy without losing classification.
- Concurrent writers are safe: `FileByteStore` writes to a pid-suffixed temp
  name and atomically renames, so identical keys written by two workers
  converge on the same bytes.
- The byte-store directory is not part of the incremental graph. Deleting
  `.dart_tool/build_runner_accelerator/{graph,cache}` keeps it; deleting the
  `byte_store/` subtree under the machine-wide cache root forfeits the warm
  benefit without affecting correctness.
- Output compatibility is unchanged: the store only changes how analysis
  results are cached, not what is resolved.

## Alternatives considered

- Dedicated resolver process serving other workers over IPC: rejected for now
  because it adds a new protocol surface and failure mode; the byte store
  reuses the analyzer's own format with no protocol change.
- EvictingFileByteStore with automatic eviction: rejected because eviction is
  owned by a single managing process while workers here are independent.
