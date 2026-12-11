# ADR 0066: Closure-aware single-flight cold analysis by default

- Status: Accepted
- Date: 2026-12-09
- Amends: ADR 0024 (opt-in default and waiting condition)

## Context

[ADR 0024](0024-cold-analysis-single-flight.md) gates the first linking call
of each worker behind an OS lock so that cold workers reuse the first owner's
linked entries. It became opt-in after a large-workspace report in which the
owner linked a smaller closure than a waiting action. The waiter paid about 8s
of waiting and then still linked thousands of uncached entries. The presence of
linked entries did not show that the waiter's closure was warm.

Without the gate, every worker links the shared closure itself. When workers
are as many as the CPUs, as with the default `--jobs` on a two-vCPU CI runner,
duplicated linking competes for the same cores instead of overlapping. In one
private Flutter package, 30 inputs of one builder all resolve the same
framework-heavy closure. With `--jobs 2`, each worker's first action took
30.5s while the remaining 28 inputs took 0.65s together. Stock build_runner
analyzed the closure once in 17s.

## Decision

- The owner publishes the transitive library closure of its linking
  entrypoint as `.analysis-startup.lock.closure` next to the lock, one asset
  id per line. It writes a temporary file and renames it into place. An owner
  without a closure removes a stale publication.
- `libraryFor` computes the entrypoint's closure before the gate. It uses the
  same loader and phase that `updateDriver` uses for a transitive resolve,
  so the later walk reuses the loaded graph. Action reads, resolver-channel
  attribution and fingerprint learning stay the same. Like the walk in
  `updateDriver`, it runs outside the driver pool, and before the gate shares
  a pending acquisition: a read can build an earlier-phase output whose
  action resolves and takes its own lease. The walk is skipped once the gate
  is ready or the cache has linked entries, so warm workers do no extra work.
- A contender first tries the lock without waiting. If the owner's published
  closure contains less than 90% (`analysisStartupWaitCoverage`) of the
  contender's closure, the contender links independently. This is the same
  behavior as with the gate disabled, and the process does not wait again.
  Otherwise it waits as in ADR 0024.
- Contention keeps the ADR 0024 wait when the contender cannot supply a
  closure (`libraries`, `findLibraryByName` and resolving `astNodeFor` calls)
  or when the publication is missing or unreadable.
- Enable the gate by default. `BUILD_RUNNER_ACCELERATOR_ANALYSIS_SINGLE_FLIGHT=0`
  restores simultaneous cold linking. Any other value, or no value, enables the
  closure-aware gate. The shared-store opt-out still disables it.
- `analysis_startup_wait_us` excludes the closure walk, which remains in
  `cycle_graph_walk_us`.

The coverage check is a heuristic, like the warmth check it complements. It
compares closures by membership, not by linking cost. The owner can still be
linking when a contender reads the publication. Locking, publication and
coverage failures fall back to waiting or to independent linking. They never
change outputs or fail a build.

## Consequences

Homogeneous cold phases, in which inputs of one builder share most of their
closure, link that closure once. This is the common case for builders that
resolve their primary input. Heterogeneous first actions whose closures the
owner does not cover link in parallel as before, which avoids the reported
regression. A waiter whose closure the owner covers by 90% still links its
uncovered remainder after the wait.

Each fresh worker's first linking call walks its closure before the gate
instead of inside the resolver. The total walk work stays the same.

## Validation

Process tests cover a covered waiter that blocks until the owner releases, an
uncovered waiter that returns immediately and does not wait later, and
contenders without a closure or with a stale publication. They also cover the
existing nested-lease, timeout, killed-owner and publication cases.

`scripts/generate_closure_fixture.py` generates json_serializable fixtures with
30 inputs that import a closure of 1,600 libraries with 150 fields each. In
`shared`, every input imports the same closure. In `disjoint`, inputs alternate
between two halves. In `skewed`, the first input imports a disjoint
600-library closure. Measurements ran in a Linux arm64 container (Dart 3.13.3,
release frontend, `--force-jit`). Each run cleared the byte store and the
directive caches but kept the compiled kernels. Each value is the median of four
alternating cold runs in seconds:

| Fixture | CPUs / jobs | Gate off | ADR 0024 gate | Closure-aware |
| --- | --- | ---: | ---: | ---: |
| shared | 2 / 2 | 12.12 | 9.87 | 10.05 |
| shared | 4 / 4 | 11.82 | 10.01 | 9.98 |
| disjoint | 2 / 2 | 11.55 | 11.09 | 11.38 |
| skewed | 2 / 2 | 14.18 | 14.89 | 14.04 |
| skewed | 4 / 4 | 12.84 | 12.54 | 12.57 |

Aggregate CPU time for `shared` on two CPUs fell from 15.5s to 12.0s.
Metrics confirmed the decision: the second worker waited 3.8s in `shared` and
under 13ms in `skewed` and `disjoint`. Every generated file matched stock
build_runner byte-for-byte for all three fixtures. These synthetic fixtures do
not reproduce the reported large-workspace regression; in them, waiting for a
disjoint owner costs little. The skewed case shows only that the guard keeps
the ungated behavior there.

A worker computes its closure only while the byte store has no linked
entries. With linked entries, contention waits for the owner as under ADR 0024;
the owner then only confirms the cache is warm. Warm rebuilds of `shared`, on
the same container at 2 CPUs and 2 jobs with retained caches, are the median of
five alternating runs in seconds, default against
`BUILD_RUNNER_ACCELERATOR_ANALYSIS_SINGLE_FLIGHT=0`:

| Edit | Default | Gate off |
| --- | ---: | ---: |
| no-op | 0.31 | 0.30 |
| one model | 1.79 | 1.81 |
| closure root API (all 30 models) | 5.13 | 4.99 |

In three further broad runs with metrics, the summed startup wait was 3–10ms
per build and the graph walk time matched the gate-off runs, so no worker
walked its closure twice. The broad-edit difference is within the run-to-run
spread of 4.8–5.8s.

On the Flutter package from the context, measured locally on macOS with 18
cores and `--jobs 2`, aggregate user CPU fell from 29.5–31.7s to 20.0–22.3s
over three runs each, excluding one run that recompiled the worker kernel.
Wall time was similar on that machine. Outputs matched stock build_runner.
