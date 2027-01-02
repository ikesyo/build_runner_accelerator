# ADR 0080: Shared startup lock for warm worker parallelization

- Status: Accepted
- Date: 2027-01-02
- Amends: [ADR 0024](0024-cold-analysis-single-flight.md) and
  [ADR 0066](0066-closure-aware-analysis-single-flight.md) (warm worker lock
  mode and contention backoff);
  [ADR 0044](0044-bounded-shared-cache-generations.md) (fresh-attach control
  contention retry)

## Context

Under [ADR 0024](0024-cold-analysis-single-flight.md) and
[ADR 0066](0066-closure-aware-analysis-single-flight.md), each worker's first
linking call acquired an exclusive OS lock on `.analysis-startup.lock` before
checking whether the shared analyzer byte store already contained `.linked`
entries. When several workers started against an already-warm cache, or woke up
together after a cold owner finished linking, exclusive locking serialized their
warmth checks and initial pack attachment behind a 25ms polling interval.

In addition, when multiple fresh workers attached to `IndexedBlobStore`
simultaneously under a shared startup lock, a single non-blocking attempt on the
permanent `control` lock could hit transient contention from a sibling worker's
fresh attach, causing `containsKeySuffix('.linked')` to report cold on an
already-warm store. Repeated warmth checks on large packs also scanned every
indexed key instead of revalidating a previously validated candidate.

## Decision

- **Shared and exclusive non-blocking file locks**: Generalize
  `lib/src/file_lock.dart` with `acquireFileLock` (accepting only non-blocking
  `FileLock.shared` and `FileLock.exclusive`) plus `acquireSharedFileLock` and
  `acquireExclusiveFileLock` wrappers. Contention sleeps are clamped to the
  remaining deadline, and `Duration.zero` makes a single non-blocking attempt
  without sleeping.
- **Shared warm pass**: `AnalysisStartupGate._acquire` probes
  `.analysis-startup.lock` with a non-blocking shared lock first. If `isWarm()`
  returns `true` under the shared lock, the worker closes the handle, marks the
  gate ready, and continues in parallel with all other warm workers.
- **Cold exclusive single-flight preserved**: If `isWarm()` returns `false`
  under the shared lock, the worker closes the shared handle first (never
  holding two startup-lock handles simultaneously) and attempts a non-blocking
  exclusive lock. On acquisition, it rechecks `isWarm()` under exclusive
  ownership before publishing its closure and holding the exclusive handle until
  release. If the exclusive attempt contends with transient shared readers or a
  new cold owner, the worker sleeps a stepped backoff and loops back to the
  shared probe so closure coverage remains available on every iteration.
- **Stepped contention backoff**: When the shared lock is contended by an
  exclusive cold owner, a contender with `ownClosure` checks coverage against
  `.analysis-startup.lock.closure` and links independently when uncovered.
  Otherwise it polls the shared lock against a single whole-wait deadline using
  stepped backoff (`<10ms -> 2ms`, `<50ms -> 5ms`, `<200ms -> 10ms`, else
  `25ms`, with small deterministic per-process jitter and clamping to the
  remaining deadline). Deadline exhaustion or lock `FileSystemException` keeps
  the existing best-effort fallback.
- **Fresh-attach control retry and suffix candidate cache**:
  `IndexedBlobStore._coordinate` retries `control` lock contention
  synchronously within a ~50ms budget (`1/2/5/10/20ms` sleeps) only on a fresh
  attach (`_pack == null`), suppressed for 200ms after a contention failure so
  a stuck control lock does not repeatedly consume the budget. Already-attached
  stores keep a single non-blocking attempt so `refresh()` continues to adopt
  same-generation publications promptly when `control` is busy.
  `IndexedBlobPack.containsKeySuffix` avoids double-refreshing after an initial
  scan and caches one validated candidate key per suffix, revalidating it with
  `get()` after refreshing the publication boundary and clearing it on reset,
  capacity overflow, or close.
- **Pre-existing closure-publication limitation**: `.analysis-startup.lock.closure`
  does not identify the current lock owner or carry a lock generation token. A
  contender can therefore read a stale closure published by an earlier owner
  before a successor overwrites or removes it. As in ADR 0066, closure coverage
  remains a best-effort heuristic rather than a strict ownership check; stale
  coverage decisions can only affect whether a worker waits or links
  independently, never build outputs.

## Consequences

Warm workers and post-cold waiters pass the startup gate concurrently under
shared locks instead of serializing behind exclusive locks, while fresh
workers attaching together tolerate brief `control` lock contention. Cold
single-flight ownership, closure-aware independent linking, nested leases, and
best-effort error/timeout fallback are preserved. Cold acquisition performs one
additional `isWarm()` probe under the shared lock before upgrading to exclusive
ownership.
