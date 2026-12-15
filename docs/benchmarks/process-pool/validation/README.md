# Process pool follow-up: cost and input skew

**Keep the current defaults.** The new opt-in policy addresses the original
first-action bias. It retains most of the JSON benefit. We could not rule
out more than 5% one-file p95 regression or 3% medium/large regression
under the [decision rules](plan.md). This machine also cannot establish
scaling past two CPUs.

## Measurements

Linux x86-64, cgroup quota 200000/100000, affinity 0–2, 8 GiB. Rust 1.98.1
release, Dart 3.13.3, jobs 4. Same precompiled AOT workers, SDK summary
fingerprint and ByteStore as the [first experiment](../README.md).
Main is b24a1cd. The first screen used edfb9e3df2 with probing disabled
(off), normal and post-process probing (all), or an identical repeat
of each setting (suffix 2). The adaptive comparison uses the release
binary built from this change. The skew comparison also runs its all
mode in the same binary.

### Noise and clean builds

In 240 randomized incremental blocks, the p95 change between identical
labels was −6.0% on main, +17.3% on off and −11.9% on all. The first
label of all versus main had a one-file median of 65.73 vs 66.75 ms
and a p95 of 104.45 vs 111.29 ms. The upper p95 change bound was +7.47%.
Among all 1,440 one-file runs, none reported a throttling event.
The 92 runs above 100 ms took median CPU 103.87 ms vs 62.43 ms for
the rest. Median involuntary context switches were 16 vs 11. There
is no evidence here that quota throttling caused the outliers.
In 60 separate clean blocks all improved cold by 24.7% and warm by
33.5% versus off in the same binary.

### Adaptive candidate

Wall time in ms. Upper is the one-sided 95% upper bound on percentage
change relative to main. Lower is better. See [summary.csv](summary.csv)
for CPU, quantiles, paired differences, win counts and tests.

| Case | Blocks | Main | Adaptive | Change | Upper |
|---|---:|---:|---:|---:|---:|
| JSON 10 cold | 60 | 161.02 | 125.65 | −21.97% | −18.47% |
| JSON 10 warm | 60 | 147.17 | 104.81 | −28.78% | −26.59% |
| No-op | 2,000 | 12.77 | 12.81 | +0.30% | +0.48% |
| One-file | 2,000 | 70.16 | 70.17 | +0.02% | +0.53% |
| One-file p95 | 2,000 | 106.14 | 109.17 | +2.85% | **+5.19%** |
| Watch initial | 30 | 176.34 | 130.23 | −26.15% | −20.93% |
| Watch one-file | 30 | 92.01 | 90.35 | −1.81% | +0.73% |
| Watch broad | 30 | 136.01 | 129.95 | −4.46% | −0.33% |
| JSON 64 warm | 30 | 296.90 | 312.15 | +5.14% | **+13.51%** |
| JSON 500 warm | 30 | 1,366.21 | 1,317.45 | −3.57% | +0.46% |
| JSON 1,000 warm | 30 | 2,529.81 | 2,533.90 | +0.16% | **+3.62%** |

The independent 500-block run gave a p95 upper bound of +10.37%.
At 64 inputs cold and broad also missed the 3% bound, as did 500 cold.
One-file and homogeneous batches above 16 bypass the probe. This limits
attribution of the observed differences to the growth decision. Do not
relax the limits or repeat until a passing estimate appears.

JSON cold and warm CPU fell 52.0% and 54.8%. Separate warm diagnostics
(three runs each) showed median tree RSS 139.3 → 51.7 MiB, PSS
103.7 → 48.6 MiB, starts 4 → 1, Resolver initializations 2 → 1, and
cumulative handshake time 54.13 → 17.57 ms. An earlier sampler missed
short-lived children on this busy PID namespace, and the kernel lacks
the task children file. The recorded rerun enumerates newly appearing
PIDs, follows parent IDs and reads each live process's smaps_rollup for
both measures. Tree sums are sampled sequentially with a 2 ms sleep
between scans. These are approximate peaks. Ignore zeros for unmeasured
columns in diagnostics.txt.

### Skew within one builder

The generated echo builder acts on 16 text inputs. L is a cheap echo,
H is 8 million integer iterations whose result is written, R queries the
Resolver about a Dart library. Inputs with the same builder and options
can legitimately take different paths. The 5-block screen motivated
adaptive sampling. The table uses a fresh 30-block three-way comparison.

| Order | Main ms | First action only ms | Adaptive ms |
|---|---:|---:|---:|
| Light then heavy | 217.78 | 311.67 | 211.85 |
| Heavy then light | 80.98 | 75.03 | 73.85 |
| Four light then heavy | 187.14 | 257.97 | 190.91 |
| Alternating | 145.91 | 185.12 | 150.58 |
| Four light then Resolver | 95.36 | 53.63 | 58.44 |
| Resolver then heavy | 231.56 | 337.79 | 240.83 |
| All heavy | 227.62 | 230.50 | 229.22 |

The last two uncertain CPU patterns were repeated in independent
100-block runs. Alternating and Resolver-first were 2.31% and 2.37%
slower than main. Upper bounds of +4.63% and +3.90% met the 5% margin.
Main still won 64 and 66 pairs respectively. Late Resolver was about 9%
slower than first-action-only, a cost of the additional round trips.

### Method and reproduction

Each block randomly permutes labels. Clean clears v3 analysis data only
before cold and resets generated files and graph on both passes. Skew
runs use warm clean builds. Incremental alternates edits and reversions
of the same source, measuring no-op before each edit, in a shared graph.
Watch uses independent sessions, a 50 ms interval and two successive edits.
The precision runs use fresh seeds. All rows are retained. Hash comparisons
include generated names and bytes, except watch which uses ordered bytes.
Stock matched all 15 base/one/broad states and all seven skew cases.
A failed late JSON action preserved outputs and graph and recovered cleanly.

Resample paired blocks 10,000 times with replacement. Report the 95th
percentile of differences or relative changes in medians and nearest-rank
p95s. The paired median of differences is separate. Two-sided sign tests
exclude ties and apply to individual paired differences. No multiplicity
correction. These intervals assume independent blocks and cannot eliminate
host drift. Counters are child rusage deltas and cgroup-wide throttling
deltas. Diagnostic runs are separate.

Follow the parent setup including BASELINE and the prepared packages.
Use Python 3.12 with NumPy and a clean environment, with no simultaneous
builds. Commands overwrite their named data files.

```sh
git worktree add --detach "$tmp/first" edfb9e3df2
cargo build --release --locked --manifest-path "$tmp/first/rust/Cargo.toml"
export FIRST_PROBE_BIN="$tmp/first/rust/target/release/build_runner_accelerator"
cargo build --release --locked --manifest-path rust/Cargo.toml
python3 scripts/pool_validation.py incremental clean prepare-skew screen
python3 scripts/pool_validation.py adaptive-skew adaptive-clean adaptive-incremental watch
python3 scripts/pool_validation.py patterns tails scale diagnostics
python3 scripts/summarize_pool_validation.py
python3 scripts/pool_validation.py check
```

Before promotion, repeat on a dedicated 4+ CPU host with the same binary
off/on for the bypass paths and test multi-phase and long-lived real
workspaces. Watch timings here cover short sessions only.

## Verification on this change

Passed Rust workspace tests, 83 bra-worker tests, rustfmt and bra-worker
Clippy with warnings denied. Both quick configurations passed, the second
with adaptive probing enabled.

```sh
bash scripts/verify.sh
BUILD_RUNNER_ACCELERATOR_POOL_PROBE=adaptive VERIFY_ARBITRARY_BUILDER=1 bash scripts/verify.sh
```

The parent study's full checks were not rerun for this opt-in revision.
Repeat those checks before merging a default change.
