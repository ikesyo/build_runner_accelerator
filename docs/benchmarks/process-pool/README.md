# Process pool expansion

See the [adaptive follow-up](validation/README.md) for A/A controls, skewed inputs and the default decision.

Keep the current defaults. The opt-in probe including post-process actions
meets the small JSON median targets here. The one-file tail, heterogeneous
costs within a builder, and scaling beyond two CPUs need more evidence.
No change to the Resolver cap, transport, protocol, publication, or CLI.

## Confirmation

Linux x86-64, 200000/100000 CPU quota, affinity 0–2, 8 GiB limit.
Dart 3.13.3, Rust 1.98.1 release, build_runner 2.16.2,
json_serializable 6.14.1. Main b24a1cd versus `all`, 10 inputs, jobs 4,
32 randomized pairs. Wall ms. Differences are candidate minus main.

| Stage | Main median | Probe median | Main p90 / p95 | Probe p90 / p95 | Paired median [95% CI] | W/L | Two-sided p |
|---|---:|---:|---:|---:|---:|---:|---:|
| Cold | 150.89 | 109.61 | 194.54 / 198.15 | 172.79 / 225.65 | −35.28 [−50.43, −25.36] | 29/3 | 0.00000256 |
| Warm | 132.58 | 89.82 | 232.87 / 246.48 | 130.52 / 240.12 | −43.01 [−56.95, −33.74] | 29/3 | 0.00000256 |
| No-op | 12.74 | 12.67 | 14.06 / 16.51 | 13.46 / 14.31 | −0.02 [−0.56, 0.50] | 18/14 | 0.597 |
| One-file | 66.95 | 68.59 | 77.02 / 88.55 | 93.19 / 117.48 | +0.97 [−1.20, 4.64] | 14/18 | 0.597 |
| Broad | 138.32 | 97.35 | 176.77 / 293.11 | 146.90 / 186.32 | −43.44 [−47.45, −31.69] | 28/4 | 0.0000193 |

Cold and Warm median wall fell 27.4% and 32.3%. Median tree CPU ms fell
246.24 → 107.36 and 206.67 → 87.78. Separate three-block sampling found
peak tree RSS 142.3 → 57.8 and 138.0 → 50.8 MiB, PSS 106.5 → 54.6 and
102.6 → 47.7 MiB. Separate metrics showed 4 → 1 starts, 2 → 1 Resolver
initializations and 47.74 → 15.40 and 63.10 → 19.25 ms cumulative worker
initialization. No-op started zero and one-file started one on both sides.
One-file bypasses probing. The wide CI and higher p95 prevent claiming
equivalence. Cold p95 also increased. Five watch pairs (50 ms interval)
gave initial / one / broad medians of 165.90 / 95.12 / 140.49 ms on main
and 123.43 / 87.03 / 121.59 ms with the probe.

## What drove the design

* Main already starts on demand but expands to min(jobs, ready) before
  applying the dispatch cap. `cap` sets RESOLVER_CAP=1. `lazy` sets
  POOL_LAZY=1 to apply the participant bound before expanding. Both still
  reached four starts on JSON because later phases can use the full pool.
  `gN` sets POOL_GRAIN=N to request ceil(ready/N) slots. Hyphens combine
  options. The prefix is BUILD_RUNNER_ACCELERATOR_. Existing residents
  remain eligible under the original participant bound.
* With 10 inputs, grains 4/8/16/32 started 3/2/1/1 workers. In the separate
  32-block final.csv experiment g16 alone with the unchanged cap reduced
  Cold 149.58 → 120.55 and Warm 133.86 → 91.47 ms. Fixed grain can serialize
  expensive non-Analyzer work. At 500/1000 inputs cap alone raised Cold
  medians 54%/27% and Warm 70%/40%. Three-block screens are noisy, including
  cases with identical effective schedules. They do not identify an optimum.
* `probe` (POOL_PROBE=1) executes the first action once on the sole initialized
  resident for homogeneous normal batches of 2–16. Keep the Resolver local
  or expand for non-Resolver work if remaining × first execution time reaches
  20 ms, an exploratory startup budget. Respect the original participation
  limit, including for previously unknown instances. A skipped first action
  retains ordinary demand. JSON still started four processes in post-process
  cleanup. Cold won only 16/32. `all` (POOL_PROBE=all) applies the same test
  to homogeneous post-process batches without changing Resolver classification.
  This avoided expanding just for cleanup. Mixed batches and already wide
  pools bypass probing. The probe result stays private until the batch returns.
* Five confirmation blocks at 10 inputs gave Cold/Warm ms for Freezed
  297/197 → 227/146, Riverpod 798/240 → 633/177, light echo 50/45 → 28/28,
  CPU echo 158/147 → 151/154. CPU echo performs 8 million integer iterations
  per action and writes the result. It retained two active participants.
  Normal-only probe on that workload won 18/30 Cold and 17/30 Warm,
  with both paired intervals including zero. The first action can mispredict
  later inputs. Validate skew, later expensive phases and larger CPU quotas
  before considering rollout. The cutoff is exploratory.
* Optional lazy execution uses its own serial path. Filtered roots and
  workspace dispatch have separate preparation and scheduling. Shared-cache
  disabled serialization remains in front of this experiment. Watch keeps
  workers resident. No state or graph changes are needed.

## Follow-up on the post-process policy

The validation run repeated the CPU-heavy workload in 30 blocks. Cold was
153.27 → 155.08 ms and Warm 151.49 → 151.54 ms. Paired median differences
were +5.68 [−6.92, +9.76] and +2.02 [−2.44, +7.87] ms. The observed
parallelism rules out the systematic single-worker behavior of fixed grain
on this fixture. These data still allow a small regression.

The same file screens jobs 1/2/4/8 and sizes through 1000. Three-block
medians fluctuated even with jobs=1 where the probe is disabled. The two
concerning small and medium screens were repeated in 30 pairs each.

| Inputs / jobs | Cold main → all (ms) | Warm main → all (ms) | Blocks |
|---|---:|---:|---:|
| 10 / 2 | 156.26 → 122.09 | 146.08 → 107.89 | 30 |
| 64 / 4 | 366.77 → 351.27 | 319.21 → 318.96 | 30 |
| 500 / 4 | 2212.75 → 1711.22 | 1855.24 → 1607.09 | 3 |
| 1000 / 4 | 3354.90 → 3563.75 | 3302.17 → 3241.14 | 3 |

The 64-input broad median increased 394.89 → 423.47 ms with paired
difference +18.57 [−4.42, +46.33] ms. The probe bypasses batches above
16, so this comparison is useful for quantifying noise and possible overhead.
The large runs are insufficient for a non-inferiority conclusion.

## Reproduce

Run from a clean checkout with the pinned SDKs on PATH, Python 3.12 and
psutil. Populate PUB_CACHE via dart pub get in the root and the five
fixture packages in scripts/process_pool.py. Use an otherwise idle machine.

```sh
export PUB_CACHE="$PWD/.pub-cache"
tmp=$(mktemp -d)
git worktree add --detach "$tmp/main" b24a1cd
cargo build --release --locked --manifest-path "$tmp/main/rust/Cargo.toml"
export BASELINE="$tmp/main/rust/target/release/build_runner_accelerator"
cargo build --release --locked --manifest-path rust/Cargo.toml
python3 scripts/process_pool.py prepare
for run in screen jobs scale other final boundary metrics memory watch confirm validation; do
  python3 scripts/process_pool.py "$run"
done
python3 scripts/process_pool.py jobs2 json 10 2 main,all 30
python3 scripts/process_pool.py medium json 64 4 main,all 30
taskset -c 0 python3 scripts/process_pool.py affinity json 10 4 main,probe 5
python3 scripts/summarize_process_pool.py
python3 scripts/process_pool.py recovery
python3 scripts/process_pool.py stock
```

Each named run overwrites its own CSV. Raw rows are chronological within
a file. Screen, jobs and scale preceded the probe implementation. Other,
final, boundary and single-core affinity preceded post-process probing.
The final policy has its own confirm, watch, memory and metrics files.
The scale file covers growth policies. The validation file covers the final probe.
The CPU quota was unchanged. Jobs 1/2/4/8 compare lazy-g16 with main.
The experiments use a shared explicit precompiled AOT path per package.
The harness primes metadata, clears graph, generated files and local output
cache for both cleans, clears byte_store/v3 only for Cold and retains the
SDK fingerprint. Warm follows Cold. No-op precedes one edited source then
the remaining edits to reach the broad state. The stage hash covers public
generated file names and bytes (watch uses concatenated bytes). Stock
comparison is separate and checks public files at base, one and broad.

Wall includes process launch and exit. CPU uses child user + system deltas.
Memory samples sum live process-tree snapshots then sleep 2 ms, so short
peaks can be missed. Metrics count Dart resolver profile lines and Rust
worker counters. Ignore timing in diagnostic files and zero placeholders
outside the corresponding run. Summary uses nearest-rank tails, exact
two-sided sign tests excluding ties and distribution-free order-statistic
intervals for median paired differences. Blank intervals have too few
pairs. P values are unadjusted. Main rows provide reference quantiles.

## Regression checks

The measurements use the release binary. Also build the default debug binary
for Python correctness scripts which select that path directly. An old
preinstalled 0.17.1 debug binary caused a handshake rejection until rebuilt.
Check individual suite logs even when the full wrapper returns zero.

* Rust workspace tests, final bra-worker tests (82 passed), rustfmt and
  bra-worker Clippy with warnings denied passed. The model tests needed
  Quint 0.35.0 with the v0.8.0 evaluator.
* Both quick configurations passed, including VERIFY_ARBITRARY_BUILDER=1.
  VERIFY_LEVEL=full was completed in parts. Output policies, current codegen,
  compatibility lifecycle, graph and mapping passed. Graph includes the
  workspace option, JSON, scheduler and reuse fixtures.
* Core ran through 12 build-filter groups before the temporary volume filled.
  After freeing test files, the remaining watch-classification group passed
  via BUILD_FILTER_CASE_GROUP. The nested-package cancellation comparison
  initially observed stock exit −9 versus native 130. The remaining groups
  passed separately with NESTED_PACKAGE_CASE_GROUP=recovery-actions,watch-native,watch-boundary.
  Ran correctness_commit_recovery.sh, all correctness_api_cutoff.py groups,
  watch_smoke.sh, CASE_FILTER=all correctness_json_serializable.sh and
  correctness_built_value.sh individually. No uninterrupted full pass.
* The standalone Freezed and Riverpod correctness, watch and benchmark
  scripts and benchmark_matrix.sh passed. These repository checks use
  default scheduling. The opt-in policy was checked separately by the
  stock, watch and recovery modes. See stock.txt for byte comparisons.
  Recovery invalidates a late input after broad edits, checks the previous
  graph and all generated bytes, then compares the retry with a clean main.
