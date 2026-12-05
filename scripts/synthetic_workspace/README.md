# Synthetic workspace benchmark generator

Generates a synthetic project that reproduces the structural
characteristics of the reference monorepo (package layout, file counts,
import graph, builder mix) without including any of its names or code.
For measuring build_runner / build_runner_accelerator.

## Usage

```bash
export PATH=/path/to/dart-sdk/bin:$PATH   # Dart 3.13.x
python3 gen_synth_workspace.py OUT_DIR [--mock-shared-parts on|off] [--scale 1.0] \
    [--accelerator '^0.20.0' | 'path:/path/to/checkout'] [--target-reach 0.47] [--seed 1] [--force]
cd OUT_DIR
./bench.sh stock|acc|both            # tune with ROUNDS / INCR / ACC_ARGS / COLD
```

- Generation takes about 3 seconds (scale 1.0: 78 packages, about 8,900 files, 73 MB)
- `synth_meta.json` records the target file (the one edited by the
  incremental cases) and the project statistics
- `--mock-shared-parts`
  - `on` (default): as in the reference workspace, the analysis closure of
    the mock tests includes libraries with a combining_builder shared
    part (.g.dart)
  - `off`: libraries imported from files without a part do not carry a
    .g.dart part, so no .g.dart enters the mock test closure
- `--target-reach`: pick the incremental target so that the fraction of
  tests reached by an edit is close to this value

## Reproduced characteristics

- A workspace (one hub + many satellites + a proto-style package that
  does not use build_runner; some of its files are named *.g.dart)
- custom_freezed (redefined with runs_before), custom_json
  (SharedPartBuilder, build_to: cache, feeding combining_builder),
  json_expander (reads JSON with the resolver and glob),
  riverpod_generator (generate_for), freezed, json_serializable,
  mockito (@GenerateNiceMocks), build_test's test_bootstrap
- A preferential-attachment import graph (strong fan-in concentrated on
  the hub)
