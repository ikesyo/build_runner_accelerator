# Process pool expansion measurements

Evidence for ADR 0073: demand-based streaming expansion (`adaptive-v2`)
as the default single-package process pool policy, replacing eager worker
startup up to the `--jobs` ceiling. The pool observes actual action
execution time and worker initialization cost on small batches, applies
the Resolver participation limit (`max(ceil(jobs / 2), min(2, jobs))`)
before starting processes, and expands only when measured demand pays for
additional workers. Resident workers keep processing while new workers
initialize concurrently and join a shared queue. Small batches from a
builder already classified as Resolver-backed in an earlier phase skip
re-probing and dispatch directly on the resident worker.

Per-run and summary data files are not retained. The retained harness
regenerates the core measurements; some supplementary experiments
reported below (additional skew patterns, larger pair counts, extra
sizes) were run with one-off variants and are not reproduced by it.
Regenerate the core measurements with `scripts/run_adaptive_v2_multicore.sh` (Python 3,
NumPy >= 1.22, offline pub cache populated for the fixture packages). Comparisons are paired against eager expansion on the
same release binary with randomized run order, warmups excluded, and
normal timing separated from metrics/memory measurement. Statistics are
paired block bootstrap intervals with one-sided 95% upper bounds (u95);
watch sessions bootstrap at the session level.

## Environments

- **2-vCPU Linux Xeon** (Platinum 8573C/8481C, CPU quota 200000/100000
  or affinity 0-1, 7.8 GiB): Dart 3.13.3, Rust 1.98.1 release,
  build_runner 2.16.2, json_serializable 6.14.1
- **4-CPU Linux AMD EPYC 9D25** (affinity 0-3, no cgroup quota, no
  throttling recorded, 7.8 GiB with low MemAvailable at start):
  Dart 3.13.3, Rust 1.98.1 release, Python 3.12.3, NumPy 1.26.4.
  `jobs=8` there is oversubscription; `jobs=16` was not run

Release frontend, precompiled AOT worker, SDK summary fingerprint, and
ByteStore are enabled in both. 8-16 core hosts and macOS/Apple Silicon
have not been measured; `BUILD_RUNNER_ACCELERATOR_POOL_PROBE=0` restores
eager expansion without rebuilding.

## Small builds (json_serializable, 10 inputs, jobs=4)

2-vCPU Xeon, 60 pairs, eager to adaptive-v2:

| Metric | Eager | adaptive-v2 |
|---|---:|---:|
| Cold wall | 188.62ms | 142.94ms (-24.2%) |
| Warm wall | 172.32ms | 115.62ms (-32.9%) |
| Cold CPU | 297.35ms | 140.01ms |
| Warm CPU | 266.02ms | 112.97ms |
| Peak RSS / PSS | 135.8 / 100.3 MiB | 49.4 / 46.3 MiB |
| Worker starts / Resolver inits | 4 / 2 | 1 / 1 |

4-CPU EPYC, 60 pairs: Cold 181.38 to 134.72ms (-25.7%, 60/0 wins),
Warm 171.73 to 104.45ms (-39.2%, 60/0 wins), CPU -50.3%/-55.3%,
peak RSS/PSS 144.1/102.3 to 53.6/47.5 MiB, starts 4 to 1, Resolver
inits 2 to 1. The branch point binary to the eager lane on the same
code is Cold -0.20% / Warm +0.35%, so the eager path itself does not
regress. Jobs sweep on 4 CPUs (10 inputs): jobs=1 Cold -3.4% / Warm
-0.1% (probing disabled), jobs=2 -12.8%/-23.1%, jobs=4 -30.0%/-39.2%,
jobs=8 (oversubscription) -60.5%/-65.0%.

## Incremental tails (4 CPUs, 2000 pairs)

No-op median 12.40 to 12.41ms (+0.07%, u95 +0.23%, bound +0.03ms).
One-file median 74.18 to 76.10ms (+2.58%, u95 +5.61%) with a p95 bound
of +4.30%, inside the +5% gate and improved from +7.90% on 2 CPUs. The
one-file distribution is bimodal with the median on the step, and a
same-session A/A run (500 pairs x 4 lanes) shows a stable median
(eager to adaptive-v2 +0.09%, u95 +0.19%) with matching CPU time,
context switches, and page faults; the one-file path does not probe.
Median non-inferiority is therefore unproven from the 2000-pair session
alone, with no regression in the A/A run or the mechanism.

## Scale, builders, and skew (4 CPUs, jobs=4)

Warm json builds improve at every measured size: 5 inputs -38.7%,
16 -28.6%, 17 -18.3% (the gain survives the 16-to-17 boundary where
plain adaptive loses it), 32 -17.9%, 50 -14.5%, 64 -10.9%, 100 -9.1%
(all u95 < 0, 30 pairs each). 500 inputs -1.14% (u95 +0.51%) and
1000 inputs -1.94% (u95 +0.40%) at n=40 meet the +3% non-inferiority
gate; 1000 Cold -3.49% and Broad -0.97% also pass. At 1 input the
change is +0.2% with u95 +3-7% (n=30): non-inferiority unproven, no
sign of regression.

Builder differences at 10 inputs (n=15): light -36.0%/-36.3%
Cold/Warm, freezed -15.2%/-14.2%, riverpod -12.2%/-31.4%, and
CPU-heavy without the Analyzer -10.2%/-9.8% (u95 -1.9%/+1.1%).
cpu32/cpu64 warm builds improve 2.7-4.2%, so CPU-heavy parallelism is
preserved. All 14 skewed 16-input patterns improve (-2.9% to -36.1%),
including light-first, heavy-first, late-heavy, alternating,
late-resolver, resolver-first, and two-resolvers.

## Watch and workspace (4 CPUs)

Watch short (n=30): base -21.1%, one-file -2.9%, broad -1.04%
(u95 +0.71%) with known-Resolver re-probe skipping; without it, broad
was +5.16% because a pool suppressed to one worker kept observing
Resolver-classified batches serially against four already-started eager
workers. Session totals improve either way. Watch long (15 sessions x
20 edits): initial -22.9%, edit-inc -4.3%, edit-broad -5.6%.

A 4-package pub workspace (n=15) shows no significant difference in
cold, warm, no-op, one-file, or broad builds; workspace dispatch does
not probe, so neutrality is expected and non-inferiority is unproven at
this sample size. A single-package synthetic app (529 lib / 127 test,
jobs=4, 2-vCPU Xeon, 5 pairs) improves clean builds by 9.13% (5/0
wins, active workers 4 to 2) and no-op by 5.67%, with comment edits
neutral (+1.01%).

Larger probe chunks (1, 1, 2, 4) were rejected: watch broad improved
but late-heavy regressed +4.07% in a direct A/B (4/26 wins) from
delayed detection of heavy inputs.

## Workspace dispatch (78-package synthetic workspace, 4 CPUs)

Warm alternating A/B at `--jobs 4`, medians; generated outputs
byte-identical in every case. Workspace dispatch now gates slot
activation on demand, caps normal-application Resolver participation at
`max(ceil(jobs / 2), 2)` by default, and carries post-process batch
estimates across applications of the same builder.

| Case | Actions | Wall base -> cand | CPU | Peak RSS | Worker starts |
| --- | ---: | ---: | ---: | ---: | ---: |
| Clean | 36584 | 44.3s -> 39.0s (-12%) | -16% | -17% | 4 -> 4 |
| One-file (hub) | 1534 | 19.6s -> 15.0s (-23%) | -25% | -36% | 4 -> 2 |
| Broad (20 files) | 887 | 15.5s -> 10.2s (-34%) | -32% | -35% | 4 -> 2 |
| One-file (leaf package) | 600 | 14.0s -> 9.5s (-32%) | -33% | -35% | 4 -> 2 |
| One-file (tiny package) | 25 | 5.8s -> 4.0s (-31%) | -32% | -38% | 4 -> 2 |
| Watch leaf rebuild | 600 | 14.5s -> 9.2s | - | - | 4 -> 2 |

Attribution: with gating and hint carryover but no participation cap,
clean was neutral (44.1s vs 44.0s) and incremental cases improved
1-4%. The cap accounts for most of the gain: extra participants in one
application mostly duplicate per-worker analysis warm-up, so limiting
concurrent leases per normal application cuts wall time, CPU, and
memory together. `BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP=0` lifts the
cap; `BUILD_RUNNER_ACCELERATOR_POOL_PROBE=0` restores eager slot
activation. Parked workers are reused across watch rebuilds (no new
starts on the revert rebuild). Hosts with more cores or memory may see
a smaller cap effect; the env override remains available.

## Correctness

Generated output is byte-identical to stock build_runner in 23/23
stock-check cases, including failure rollback. The stock checks compare
clean native builds at successive source states; native incremental
transitions are covered by the correctness suites, and failure recovery
is compared separately against eager native execution.
`bash scripts/verify.sh` and the `VERIFY_ARBITRARY_BUILDER=1` variant
pass with the default in place.
