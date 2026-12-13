# SDK summary fingerprint reuse in process workers

The worker and analysis prewarm still validate and read the SDK summary through
the existing generator and lock. When the shared byte store is enabled,
`byte_store/sdk-fingerprint-v1` holds one snapshot per accelerator cache root.
Its 48-byte header contains the existing 16-character key and a SHA-256
checksum of the ordered experiment list, analyzer root and key. The payload
is the complete summary. A hit requires byte equality, including any tail
after the last 64-bit word. File paths and timestamps are irrelevant.

A miss computes the original namespace key and replaces the snapshot by rename.
Concurrent misses may duplicate work. Alternating SDKs or settings can evict
each other. The tradeoff is one extra summary read on a hit and one snapshot
write on a cold miss. A disabled byte store bypasses both. As with the byte
store, the cache directory is trusted. The checksum detects accidental damage,
not deliberate replacement.

## Comparison

These measurements predate the move to byte_store/v3. The current implementation keeps v3. The timings below apply only to the v2 revisions listed here.

Linux x64, Dart 3.13.3, Rust 1.98.1 release, analyzer 14.5.0,
build_runner 2.16.2, json_serializable 6.14.1. Compared 5069081 with f7aea2d
using the same native binary, one AOT worker and metrics enabled. The harness
alternates order and keeps separate warm tool caches. Clean removes generated
outputs and graph while retaining the worker, SDK summary and analysis caches.
One-file and broad append comments to one or all ten inputs respectively.

Run from the repository root with the PR history available, Dart and Cargo
on PATH, and PUB_CACHE pointing to the populated pub cache. The original
candidate was local. Reconstruct its v2 tree by applying the implementation
patch to the pinned baseline with the original store directory. The harness
compares committed trees, so commit the patch in the detached worktree.

```bash
set -euo pipefail
base=5069081c7780fb864acf16f443fb5ef77f50d5f8
impl=f480e330de87f895af409dd98d68b028b7efab82
run=$(mktemp -d)
git show "$base:scripts/benchmark_resolver_comparison.py" |
  sed "s/'json_serializable_10_app', 'freezed_app', 'riverpod_app'/'json_serializable_10_app'/" >"$run/compare.py"
grep -Fq "for fixture_name in ['json_serializable_10_app']:" "$run/compare.py"
git worktree add --detach "$run/base" "$base"
git worktree add --detach "$run/candidate" "$base"
git diff "$impl^" "$impl" -- lib/src |
  sed "s/'v3'/'v2'/g" | git -C "$run/candidate" apply --index
git -C "$run/candidate" commit -m 'Reconstruct v2 fingerprint comparison'
(cd "$run/candidate/fixtures/json_serializable_10_app" && env -u HOME dart pub get --offline)
(cd "$run/base" && cargo build --locked --release --manifest-path rust/Cargo.toml)
bin=$run/base/rust/target/release/build_runner_accelerator
env -u HOME python3 "$run/compare.py" --baseline-root "$run/base" --candidate-root "$run/candidate" \
  --baseline-bin "$bin" --candidate-bin "$bin" --dart "$(command -v dart)" \
  --jobs 1 --repeats 7 --results "$run/results"
test -s "$run/results/summary.json"
echo "$run/results"
git worktree remove "$run/base"
git worktree remove "$run/candidate"
```

Median wall time in ms across seven runs per variant. The driver column
shows the median per-build maximum of action `driver_create_us` in ms,
including fingerprint lookup and driver creation.

| Case | Baseline | Reuse | Change | Driver baseline → reuse |
| --- | ---: | ---: | ---: | ---: |
| Warm clean | 200.58 | 145.60 | −27.4% | 36.35 → 3.17 |
| No-op | 7.41 | 7.30 | −1.5% | no worker |
| One-file | 149.99 | 114.30 | −23.8% | 35.54 → 2.88 |
| Broad | 178.90 | 140.77 | −21.3% | 36.99 → 2.76 |

All 56 measured builds matched stock source outputs and cached `.g.part`
bytes. Both variants selected `byte_store/v2/37c4ed9847f3d000`. The snapshot
occupied 3,435,496 bytes. No-op bypasses the worker, so its small difference
should be treated as noise. Results exclude initial compilation and cache
population and do not establish a cold-start or multi-worker speedup.
