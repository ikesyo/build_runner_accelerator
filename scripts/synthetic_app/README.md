# Synthetic build_runner benchmark generator

`gen_synthetic_app.py` writes a synthetic Flutter (or pure Dart) workspace
whose *shape* matches a large production app. It copies none of that app's
code, names or private dependencies. The script needs only the Python 3
standard library and a fixed seed, so the same arguments always produce the
same project.

`graph_stats.py` prints the same structural statistics for any package.
Use it to check the synthetic app against a real one. It prints counts and
distributions only, never file names.

## Usage

```sh
python3 gen_synthetic_app.py OUT --exact --accelerator 0.21.0
cd OUT/app
flutter pub get
CMD="dart run build_runner build --delete-conflicting-outputs" ./bench.sh init   # build once with stock build_runner, commit the outputs
CMD="dart run build_runner build --delete-conflicting-outputs" ./bench.sh run    # stock baseline
CMD="dart run build_runner_accelerator build --jobs 2" ./bench.sh run
CMD="dart run build_runner_accelerator build --jobs 2 --api-cutoff riverpod_generator --api-cutoff mockito:mockBuilder" ./bench.sh run
```

### Options

| Option | Effect |
|---|---|
| `--scale F` | Multiplies every file count. 0.25 gives a quick smoke test. |
| `--seed N` | Selects a different project with the same shape. |
| `--pure-dart` | No Flutter. Uses `package:test` and `riverpod`. |
| `--exact` | Pins the reference resolution: build_runner 2.16.1, analyzer 13.3.0, freezed 4.0.1, riverpod_generator 4.0.10, mockito 5.8.1, json_serializable 6.15.2, source_gen 4.2.4. |
| `--accelerator C` | Adds `build_runner_accelerator` as a dev dependency: a version constraint `C`, or `path:/path/to/checkout` for a local checkout. |

### Scenarios in `bench.sh run`

Each case restores the tree and rebuilds untimed afterwards.
Timings are appended to `bench_out/times.tsv` (name, seconds, exit code)
and logs written to `bench_out/<case>.log`, the same format as the
synthetic_workspace bench.

| Case | What it does |
|---|---|
| clean | Removes `.dart_tool/build` and `.dart_tool/build_runner_accelerator`. |
| no-op | Builds again with no change. |
| comment edit, twice | Appends a comment to a riverpod library in the large import cycle. |
| body edit, twice | Inserts a statement into a method of the most-imported plain library in the cycle. |
| semantic edit | Adds a public method to a class that 26 tests mock, and a factory to a json-enabled freezed union. As in the reference app, this changes 28 generated files: 26 mocks, 1 freezed and 1 `.g.dart`. |

- The semantic case prints a hash of the generated diff, so different tools
  can be compared for identical output.
- After a restore, "changed files vs committed outputs" must be 0.
- `scenarios.json` lists the edited files.

### Speed tip for `dart run`

After `pub get`, run any `dart run` command once and then
`touch .dart_tool/package_config.json`. Otherwise a rewritten `pubspec.lock`
can make every later `dart run` re-resolve, which costs about 3 s each.

## What is reproduced

### Structure

Measured with `graph_stats.py`, at scale 1.0 and seed 1.

| | Reference app | Synthetic |
|---|---:|---:|
| Libraries (lib / test) | 2,107 / 510 | 2,119 / 510 |
| Libraries with a `.g.dart` part / a `.freezed.dart` part / mock annotations | 673 / 31 / 162 | 674 / 31 / 162 |
| Hand-written `part of` files | 41 | 41 |
| Largest strongly connected component | 1,146 | 1,148 |
| Top fan-in | 722, 701, 217, … | 819, 668, 259, … |
| lib local imports: mean / median / max | 4.2 / 3 / 116 | 4.4 / 4 / 116 |
| lib transitive closure: median | 2,020 | 2,022 |
| Lines per file: mean / median | 100 / 57 | 95 / 58 |
| Libraries importing the large API package / the UI kit | 1,084 / 797 | 1,131 / 799 |
| mockito planned inputs | 2,040 | 2,040 |

### Builds

Linux x64 container, 4 vCPU, `--exact` resolution, build_runner_accelerator
0.21.0, `--jobs 2`. Seconds.

| Case | Stock (synthetic) | Accelerator (synthetic) | Accelerator (reference) | Accelerator + `--api-cutoff` (synthetic) | Accelerator + `--api-cutoff` (reference) |
|---|---:|---:|---:|---:|---:|
| Clean | 69.7 | 11.3 | 14–16 | 11.8 | 15 |
| No-op | 3.1 | 0.7 | 1.0 | 0.8 | 0.9 |
| Comment edit | 31.6–31.9 | 12.1–12.3 | 14–16 | 23.8–24.1 | 35–39 |
| Body edit | 31.6–33.1 | 11.9–12.9 | 14–16 | 24.7–25.1 | 34–38 |
| Semantic edit | 31.7 | 12.0 (20.7 once) | 14–16 | 26.0 | 34–37 |

- **Correctness:** all accelerator outputs matched stock. The semantic diff
  hash and the restore checks matched in every run.
- **Cutoff diagnostics:** they have the same form as the reference app:
  - `preflight_skipped=1`
  - every candidate blocked by `generated_asset`
  - `signature_unchanged=0`
  - `no_resolver_observation` of 1,530 for mockito and 1,996 for riverpod
    (reference: 1,530 and 1,980)

## Known differences

- **Lighter builds.** The synthetic app is about 3 s lighter per accelerator
  build than the reference app, and its cutoff overhead is about 12 s
  instead of about 20 s.
  - Likely cause: the real app uses heavier third-party packages (routing,
    Flutter Riverpod widgets, a much larger generated API) and real widget
    code, so the Analyzer loads more element models per worker.
  - To get closer, raise `api_files`, `api_msgs_per_file` or `lines_median`
    in `SHAPE`.
- **Rebuild set on an edit.** The synthetic edit cases rebuild about 3,700
  actions; the reference rebuilds about 3,250. The synthetic test closures
  reach a library with a generated part slightly more often (99% vs 87%).
- **Fan-in tail.** The synthetic app has fewer libraries with fan-in ≥ 20
  (79 vs 104).
- **Analyzer warnings.** The generated sources produce unused-import
  warnings, but no errors.
