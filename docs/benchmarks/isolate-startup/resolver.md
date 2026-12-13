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

From the candidate checkout with the fixture dependencies resolved and
the baseline checked out at `$BASE`:

```bash
sed "s/'json_serializable_10_app', 'freezed_app', 'riverpod_app'/'json_serializable_10_app'/" \
  scripts/benchmark_resolver_comparison.py >/tmp/compare.py
bin=$PWD/rust/target/release/build_runner_accelerator
env -u HOME python3 /tmp/compare.py --baseline-root "$BASE" --candidate-root "$PWD" \
  --baseline-bin "$bin" --candidate-bin "$bin" --dart "$PWD/.toolchains/dart/dart-sdk/bin/dart" \
  --jobs 1 --repeats 7 --results /tmp/ab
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
