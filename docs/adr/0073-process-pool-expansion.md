# ADR 0073: Demand-based process pool expansion

- Status: Accepted
- Extends: ADRs 0005, 0033, 0046 and 0049

## Context

Single-package execution can start and initialize more processes than will
receive a lease. Capping Resolver participation addresses duplicated analysis
but leaves this startup cost intact. A subsequent inexpensive post-process
phase can trigger the same expansion even when earlier phases avoided it.

## Decision

Adopt demand-based streaming expansion (`adaptive-v2`) as the default
single-package expansion policy while keeping the configured jobs ceiling and
the existing Resolver participation limit (`max(ceil(jobs / 2), min(2, jobs))`)
on every dispatch. Leave `BUILD_RUNNER_ACCELERATOR_POOL_PROBE=0` (or `off`,
`false`, `none`) as an explicit opt-out to restore eager expansion.

A growth target below the resident count never retires workers. Only normal
actions can supply Resolver hints. A homogeneous post-process batch can
independently sample execution time.

The probe leases execute actual requests once, in the original phase. Return
their results in order with the remainder. Publish nothing at this boundary.
On expansion or dispatch failure discard pending dependency edges. Leave
filtered demand, optional recursion, workspace dispatch, and the shared-cache
disabled serial path unchanged. No new persistent history is needed. Watch
retains its existing workers and phase resets.

## Consequences

[Measurements and reproduction](../benchmarks/process-pool.md)
show that grain alone can meet the small JSON targets and still hurt CPU-heavy
builders. A first lease helps distinguish these workloads but is sensitive
to initialization and input skew, which motivated the adaptive and streaming
follow-ups below.

## Follow-up on skewed batches

The [follow-up experiment](../benchmarks/process-pool.md)
showed that the first input can be cheap or use the Resolver even when
all subsequent work is CPU-intensive. An intermediate experiment reconsidered
growth after each single-action lease while only one process was resident and
the homogeneous batch had 2–16 ready requests. A skipped or Resolver-backed
action keeps the current worker for the next observation. For other actions
estimate completion time for each feasible count k as

    ceil(remaining / k) × last action time + (k − 1) × observed startup time

Startup includes process launch and initialization of the first worker.
Use the worker-reported execution time when available. Favor fewer workers
on ties. When expansion pays, dispatch the remaining tail through the
ordinary scheduler with the original participation cap. This limits the
new decisions to startup. It can spend extra IPC on small cheap batches
and does not attempt to predict arbitrary future changes in cost.

## Streaming expansion (`adaptive-v2`)

With `adaptive-v2` (now the default when `BUILD_RUNNER_ACCELERATOR_POOL_PROBE`
is unset or empty), apply the participation limit before starting processes.
The first two observations are single actions. Subsequent observations in the
small batch use up to two actions each. A Resolver prefix does not predict the
cost of later inputs, so continue observing until expansion pays or at most one
request remains. When a builder instance has already been classified as
Resolver-backed in an earlier phase of the same session (for example, a watch
broad edit after the initial build), dispatch subsequent small batches (2–16
actions) directly as one lease on the sole resident rather than re-probing in
chunks; first encounters still probe so late non-Resolver work behind a
Resolver prefix is still detected. Estimate startup in waves of available
parallelism. A homogeneous post-process phase can also sample work when
multiple workers are already resident.

Resident workers take leases during startup. Each new process must initialize
and satisfy the same capability checks before taking a lease. Both paths use
one queue and restore request order. Close all lease channels and join every
thread before accepting results or retaining new processes. A startup error
can arrive after the last lease completes and still invalidates the batch.
The publication boundary stays with the caller.

## Adoption as the default

Cross-environment paired measurements support adopting `adaptive-v2` (with
known-Resolver small-batch re-probe skipping) as the production default:

- **2-vCPU Linux Xeon** ([measurements](../benchmarks/process-pool.md)):
  improved small builds and post-process cleanup without regressing large
  builds or skewed CPU-heavy workloads.
- **4-CPU Linux AMD EPYC 9D25** ([measurements](../benchmarks/process-pool.md)):
  - `json_serializable` 10-input (`jobs=4`): Cold −25.7%, Warm −39.2% (60/0 wins),
    17-input Warm −18.3%, 64-input Warm −10.9%, 500/1000-input Warm −1.14%/−1.94%
    (n=40, one-sided 95% upper bound +0.51%/+0.40%).
  - Non-Resolver CPU-heavy (`cpu-10/32/64`): −10.2% to −2.3%; all 14 skewed
    builder patterns improved over eager expansion.
  - Watch short broad edit: improved from +5.16% to −1.04% (u95 +0.71%) after
    skipping redundant re-probing on known-Resolver builders.
  - Multi-package Pub workspace (`with_workspace_dispatch`): no significant
    difference across cold, warm, no-op, one-file, and broad builds (n=15;
    non-inferiority not established at this sample size, and workspace
    dispatch does not go through the probe).
  - Correctness: 23/23 stock `build_runner` byte-parity cases and `verify.sh`
    passed.
- **Single-package synthetic app** (`python3 scripts/synthetic_app/gen_synthetic_app.py OUT --pure-dart --exact --scale 0.25`,
  529 lib / 127 test, `jobs=4`, 2-vCPU Xeon, 5 pairs): clean −9.13% (5/0 wins;
  `workers_active` 4→2, `resolver_resets` 20→10), no-op −5.67%, comment edit
  neutral (+1.01%).

### Known boundaries and rollback

- Hosts with 8–16 physical cores and macOS / Apple Silicon have not yet been
  benchmarked; setting `BUILD_RUNNER_ACCELERATOR_POOL_PROBE=0` immediately
  restores eager expansion without rebuilding.
- Known-Resolver re-probe skipping assumes a builder instance that already used
  the Resolver in an earlier phase of the same session remains Resolver-backed
  on later small batches (2–16 actions); first encounters still probe, and
  batches above 16 actions bypass small-batch probing.
