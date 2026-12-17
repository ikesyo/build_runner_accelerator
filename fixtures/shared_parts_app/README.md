# Shared library parts fixture

Pins build_runner 2.17.2. Two `adds_to_library` builders contribute to each
library; the first also writes an ordinary output, and the second resolves the
first phase's contribution. A later normal builder (ordered by
`required_inputs: ['.dart']`) checks the completed library and reads the
generated shared part through `BuildStep` throughout the lifecycle, including
input-set changes. An optional cache producer verifies
demand and replay behavior, including identical per-input stock/native call histories.
Generated string literals contain codec-marker text as a framing regression.
A second optional input keeps its first-pass result during another library's
directive replay. An independent normal input verifies that shared-library edits do not rebuild
unrelated actions. Watch comparisons wait for both build-completion messages.

Run from the repository root with one Dart SDK and Pub cache for both sides:

```bash
bash scripts/run_python_correctness.sh scripts/correctness_shared_parts.py
bash scripts/run_python_correctness.sh scripts/correctness_shared_parts.py --worker-mode aot --jobs 2
DART_BIN=/path/to/dart-3.11.0/bin/dart bash scripts/run_python_correctness.sh scripts/correctness_shared_parts.py --resolution downgrade --jobs 2
```

The probe uses separate stock/native workspaces and identical lockfiles. It
compares complete source/output inventories and bytes through initial/no-op,
input edits, empty contributions, automatic directive edits, modified/deleted
output repair, only-check, multiple/nested/non-lib inputs, rename/deletion,
failure and recovery, enhanced-parts imports (imports without source are ignored, as in stock), and two resident watch edits.
It checks rollback both before and after a directive edit has been staged.
Logs and lockfiles remain in the printed results directory.

Stock 2.17.2 can expose an incomplete library to downstream normal resolvers
when the shared-library input set changes. The default comparison uses an
isolated stock source copy with phase-cache invalidation corrected. It records
the exact correction and hashes in `stock-reference.json`; Pub cache, lockfiles
and the native runtime stay unchanged. The normal consumer stays enabled for
all lifecycle cases. After addition, rename and deletion, the probe also runs
an unmodified, clean stock workspace and compares its complete inventory and
bytes. `--stock-reference raw` reproduces the upstream incremental mismatch.
See [ADR 0043](../../docs/adr/0043-shared-library-parts.md#stock-reference-correction).

The test does not certify filtered/retained-output shared builds, other
platforms, or every runner patch/SDK combination.
