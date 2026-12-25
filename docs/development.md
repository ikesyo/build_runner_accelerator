# Development

Use one Dart SDK, Rust toolchain, and pub cache for stock/native comparisons.
Repository scripts honor DART_BIN, CARGO_BIN, PUB_CACHE, RUSTUP_HOME, and
CARGO_HOME; each also falls back to the repository toolchain and then PATH.

## Supported toolchain

Supported SDK/dependency ranges and the resolver backport are documented in
[the compatibility contract](launcher-and-release.md#supported-dependencies).
CI checks Dart 3.11.0/minimum and Dart 3.13.3/current resolutions; use the same
SDK and dependency solution for each stock/native comparison.

For local development, `mise.toml` pins every tool in one place: Dart,
Rust, Node, and the Quint CLI used by the model-based tests below. Run
`mise install` in the checkout to provision them. The Dart and Rust
versions there must match `.github/worker-toolchain.env` and
`rust-toolchain.toml`, which CI's setup actions consume; CI installs Quint
from the `mise.toml` pin through `.github/actions/setup-quint`.

The worker imports private build_runner bootstrap, build-state and resolver
interfaces, and analyzer resolver, scanner and byte-store interfaces. Dependency
resolution and launcher compilation alone do not validate this boundary; the
SDK lifecycle check below compiles and executes the generated worker too.

## Try an unreleased checkout

Add this repository as a path dependency in the application. Build the
frontend in the checkout, then run it from the application:

```bash
# In this checkout:
dart pub get
cargo build --release --manifest-path rust/Cargo.toml

# In the application that depends on this checkout:
BUILD_RUNNER_ACCELERATOR_BIN="/path/to/checkout/rust/target/release/build_runner_accelerator" \
  dart run build_runner_accelerator build
```

For repeated local rebuilds, the `release-local` profile keeps the release
optimizations but drops Thin LTO and enables incremental compilation, which
rebuilds much faster; build it with
`cargo build --profile release-local --manifest-path rust/Cargo.toml` (or
`bash scripts/worker.sh build-frontend --profile release-local`) and point
`BUILD_RUNNER_ACCELERATOR_BIN` at
`rust/target/release-local/build_runner_accelerator`. Performance
measurements and distribution builds use the `release` profile.

Unsupported source setups fail explicitly. Use stock build_runner directly
when its wider feature set is needed.

## Local checks

To try compiler dependency isolation from this checkout, build the release
frontend and use a consumer application that depends on this checkout:

```bash
BUILD_RUNNER_ACCELERATOR_BIN=/path/to/checkout/rust/target/release/build_runner_accelerator \
BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_COMPILE_ISOLATION=1 \
  dart run build_runner_accelerator build
```

The experiment is off by default. Known patch contexts have been checked with
build_runner 2.16.1/2.16.2, Analyzer 14.5.0/14.6.0/14.7.0 and dart_style
3.1.13/3.1.14. Known versions select their registered patch; unknown versions try
the latest patch for that package. Exact source context must match, and a match
does not establish API or runtime compatibility. Normal dependency/SDK constraints
still apply. Unexpected source shapes fail explicitly; there is no fuzzy matching
or retry with older patches. Unset the variable to return to
normal compilation. Original packages, application configuration and builder
asset paths are preserved. Nested stock ChildProcess.run calls fail the worker
and cannot publish outputs. See [ADR 0047](adr/0047-experimental-compile-isolation.md)
for cache separation and the [investigation](benchmarks/aot-cold-parse-isolation-2026-10.md)
for the measurement limits. Published binaries predating this implementation
ignore the variable; use the checkout's rebuilt frontend for this experiment.

Compiler source edits are maintained as [embedded dependency patches](../rust/patches/README.md).

Run the focused stock comparison with a built frontend and resolved cache:

```bash
python3 scripts/correctness_compile_isolation.py
python3 scripts/correctness_compile_isolation.py --worker-mode aot
# Pin an Analyzer version instead of the fixture lockfile:
# Analyzer 14.7.0 requires Dart 3.13+; select it with DART_BIN if needed.
python3 scripts/correctness_compile_isolation.py --analyzer 14.7.0
```

After pub get, run formatting, analysis, tests, and Rust checks:

```bash
dart format --output=none --set-exit-if-changed lib bin test tool
dart analyze --fatal-infos lib bin test tool
dart test
cargo fmt --all --manifest-path rust/Cargo.toml -- --check
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets --all-features -- -D warnings
cargo test --locked --manifest-path rust/Cargo.toml
```

The Rust tests include a Quint model-based test for interrupted-commit
recovery (see [ADR 0065](adr/0065-quint-model-based-testing.md)),
which needs the `quint` CLI on PATH (`mise install` provides it). Run the
spec simulation or just the MBT through mise:

```bash
mise run quint-check
mise run mbt
```

The common verification wrapper builds once and reuses the frontend:

```bash
bash scripts/verify.sh
VERIFY_ARBITRARY_BUILDER=1 bash scripts/verify.sh
VERIFY_LEVEL=full bash scripts/verify.sh
VERIFY_LEVEL=full VERIFY_FULL_SUITES=compatibility-graph bash scripts/verify.sh
git diff --check
```

The full level includes output policies, core, code generation, compatibility lifecycle,
compatibility graph, and compatibility mapping. VERIFY_FULL_SUITES accepts a
comma-separated subset for local runs or CI shards.

## Faster local verification

Full verification accepts `VERIFY_JOBS=1` (the default) through `4`. Start with
2 and compare wall time before increasing it; each suite also starts compiler
and worker processes.

```bash
VERIFY_LEVEL=full VERIFY_JOBS=2 bash scripts/verify.sh
VERIFY_LEVEL=full VERIFY_JOBS=2 VERIFY_CACHE_DIR="$PWD/.toolchains/verification-cache" bash scripts/verify.sh
```

`VERIFY_CACHE_DIR` must be absolute. It opts into retaining shared worker and
Analyzer compilation assets between suites and invocations. Scenario workspaces
and their output/graph state remain separate. Tests with explicit cold-cache or
SDK-lifecycle cache directories retain those overrides. Omit this option for a
cold-cache comparison; do not compare a warm run against a cold baseline.
Suite status and elapsed time are printed as suites finish. On failure, pending
suites are not started and running suite process trees are stopped; retained
logs identify the failed suite.

## Correctness and CI

Run the closest comparison script when changing a boundary:

| Change area | Focused check |
| --- | --- |
| Filter selection, graph, deletion, or watch | `BUILD_FILTER_CASE_GROUP=watch-source bash scripts/run_python_correctness.sh scripts/correctness_build_filter.py` |
| Settings and config reload | `SETTINGS_CASE_GROUP=paths bash scripts/correctness_settings.sh` |
| Output verification, retention, or policy routing | `bash scripts/run_python_correctness.sh scripts/correctness_output_policies.py` |
| CLI rejection, migration, or process signals | `bash scripts/run_python_correctness.sh scripts/correctness_cli.py` |
| Optional producer and post-process demand | `scripts/correctness_optional.sh` (`OPTIONAL_CASE_GROUP` selects `builder`, `cleanup`, `builder-watch`, `cleanup-watch`); see the [fixture guide](../fixtures/optional_cleanup_app/README.md) |
| Interrupted publication and recovery | `bash scripts/correctness_commit_recovery.sh` (test-only native adapter, forced process kill at the `after_output` point, stock equality and no-op; append `--all-points` for the full five-point matrix, and the Quint MBT in `cargo test` covers the recovery-state transitions) |
| API signature early cutoff (diff, watch, generated parts, workspace) | `bash scripts/run_python_correctness.sh scripts/correctness_api_cutoff.py` (`API_CUTOFF_CASE_GROUP` selects `diff`, `watch`, `generated-part`, `combining-part`, `conditional-closure`, `same-phase`, `workspace`) |
| Watch lifecycle | `bash scripts/watch_smoke.sh` |
| Freezed/Riverpod compatibility | `scripts/correctness_freezed.sh`, `scripts/watch_smoke_freezed.sh`, `scripts/correctness_riverpod.sh`, `scripts/watch_smoke_riverpod.sh` |
| Drift analyzer, modular, not_shared, and cleanup | `scripts/correctness_drift.sh` (`DRIFT_CASE_GROUP` selects `monolithic`, `analyzer-core`, `analyzer-rename-delete`, `analyzer-failure`, `not-shared`, `watch-analyzer`, `watch-not-shared`) |
| Conduit registry dependency boundary and older stock contract | `scripts/correctness_registry_builder.sh`; [stock-only fixture and native blocker](../fixtures/registry_builder_app/README.md) |
| Conduit registry with a fixture-only Analyzer override | `scripts/correctness_registry_override.sh`, `scripts/watch_smoke_registry_override.sh`; [exact configuration and limits](../fixtures/registry_builder_override_app/README.md) |
| Published dart2js compiler chain | `scripts/correctness_web_compilers.sh`, `scripts/watch_smoke_web_compilers.sh`; [versions, raw-byte boundary and configuration](../fixtures/build_web_compilers_app/README.md) |
| Published DDC compiler chain, hot reload disabled | `WEB_COMPILERS_FIXTURE=build_web_compilers_ddc_app WEB_COMPILERS_MODE=ddc bash scripts/correctness_web_compilers.sh`, `WEB_COMPILERS_FIXTURE=build_web_compilers_ddc_app WEB_COMPILERS_MODE=ddc bash scripts/watch_smoke_web_compilers.sh`; [artifact contract and configuration](../fixtures/build_web_compilers_ddc_app/README.md) |
| Nested path packages and source visibility | `bash scripts/run_python_correctness.sh scripts/correctness_nested_packages.py` |
| Pub workspace configuration and watch lifecycle | `WORKSPACE_CASE_GROUP=config,watch bash scripts/correctness_workspace.sh` |
| Pub workspace output scope and state transitions | `WORKSPACE_CASE_GROUP=option bash scripts/correctness_workspace.sh` |
| Workspace/single-package input overlap, jobs limits, isolation and resolver reuse | `WORKSPACE_CASE_GROUP=scheduler,scheduler-reuse bash scripts/correctness_workspace.sh` (retains action intervals and stock/native logs); JSON workspace lifecycle: `WORKSPACE_CASE_GROUP=json bash scripts/correctness_workspace.sh` |
| Manifest or builder output | The relevant fixture script; see the full verification groups. |
| Literal filename suffix mapping and real Dart CLI adoption | `scripts/correctness_multi_mapping_builder.sh`; optional [pinned FVM replay](probes/fvm/README.md) |

The shared CLI cases in `test/data/cli_contract.json` are consumed independently
by Dart and Rust tests and the real-process CLI comparison. Keep wording tests
separate from behavioral expectations. CI configuration is maintained in
[ci.yml](../.github/workflows/ci.yml); prefer parallel steps within existing jobs.
Watch logs and builder histories must stay outside watched workspaces.

PR CI has a 16-job budget, reserving four runner slots for CodeQL and other
checks. The integration suites retain their cases within eleven jobs, with at
most six parallel lanes per job. See [CI principles](ci.md)
for coverage and scheduling rules, including the main/scheduled architecture checks.

## Batched correctness groups

Settings, build-filter and output-policy checks accept ordered comma-separated
case groups through the same runner locally and in CI. For example:

```bash
SETTINGS_CASE_GROUP=values,watch-default bash scripts/correctness_settings.sh
BUILD_FILTER_CASE_GROUP=selection-source,selection-cache bash scripts/run_python_correctness.sh scripts/correctness_build_filter.py
OUTPUT_POLICY_CASE_GROUP=failure,routing bash scripts/run_python_correctness.sh scripts/correctness_output_policies.py
```

Each invocation prepares the shell harness once. Each group gets a separate
workspace, runs its transitions sequentially and reports elapsed seconds. An
invalid, duplicate or empty selection fails before group preparation. A failed
group stops the batch, retains its workspaces and prints the selection for a
focused rerun. `all` retains settings' existing combined lifecycle sequence;
the other two suites run every group in declaration order.

For the full output-policy suite, `VERIFY_CASE_TIMEOUT_SECONDS` remains a
per-group deadline (1200 seconds by default), while
`VERIFY_SUITE_TIMEOUT_SECONDS` bounds the entire batch (1800 seconds by default).
The shell guard monitors atomic group-start records and uses the existing
process-tree cleanup when a group expires.

Within an invocation, these suites resolve one pristine fixture template and
compile the stock package CLI once, then copy its sources, lockfile, Pub package
metadata and CLI snapshot into fresh case workspaces. The CLI imports only
dependency packages; fixture builders still compile in their own workspaces.
Copies preserve source mtimes and symlinks; external dependency URIs retain their
resolved locations and packages inside the fixture point at each destination. Build outputs,
graphs, recovery state, generated build scripts and native worker assets are
not copied from the template.
The template lives only for the invocation, so reuse never crosses SDK or
resolution changes. Set `VERIFY_PREPARED_FIXTURES=0` to compare fresh per-case Pub
preparation. Settings' dedicated compilation sequence still uses a fresh native
cache. Native compilation assets may share an explicitly supplied
`BUILD_RUNNER_ACCELERATOR_CACHE`, as in the existing settings CI jobs.

## SDK lifecycle comparison

The existing SDK/dependency jobs run both package analysis/tests and a real
worker comparison. These cover different boundaries: `build_runner --help`
does not initialize the native worker or resolve a Dart input library.
Both SDKs overlap package checks with normal-builder lifecycle comparisons.
The minimum SDK also runs pinned-runner and shared-part JIT comparisons in
separate lanes. AOT comparisons reuse the installed SDK and release frontend
in the macOS ARM64 native-build job: pinned runner 2.17.2 and shared parts.
Each probe uses a separate workspace under `RUNNER_TEMP`, keeping comparison
files outside the publish package and AOT compilation off the package-test runner.

The Linux x64 native-build job runs the runner 2.15.3 / Analyzer 14.5
dependency-window and JSON conditional-dependency checks.

Run the same comparison locally with an installed SDK:

```bash
DART_BIN=/path/to/dart-3.11.0/bin/dart bash scripts/run_python_correctness.sh scripts/correctness_sdk.py --resolution downgrade
DART_BIN=/path/to/dart-3.13.3/bin/dart bash scripts/run_python_correctness.sh scripts/correctness_sdk.py --resolution upgrade
DART_BIN=/path/to/dart-3.13.3/bin/dart bash scripts/run_python_correctness.sh scripts/correctness_sdk.py --resolution upgrade --runner 2.17.2 --worker-mode aot
DART_BIN=/path/to/dart-3.13.3/bin/dart bash scripts/run_python_correctness.sh scripts/correctness_shared_parts.py --worker-mode aot --jobs 2
```

`fixtures/sdk_compat_app` exercises a Resolver-based builder with one worker
(JIT by default; `--worker-mode aot` selects AOT for both implementations).
`--runner` pins the stock and native runner without dependency overrides.
It compares file inventories and bytes for initial/no-op builds,
changes, deletion, rename, failure/recovery and two paired watch edits. Native
failure must preserve outputs and graph. Stock uses a separate workspace with
the same resolved lockfile. CI runs these comparisons on dependency updates.

Logs and lockfiles are retained in the printed results directory (`--results
PATH` selects one). This check does not cover all worker modes or platform/SDK
combinations. Packaged AOT/prewarm belongs to
[distribution E2E](distribution-validation.md); publication faults belong to
`correctness_commit_recovery.sh`.

## Dependency window comparison

The older-runner adapter has a focused stock/native comparison:

```bash
DART_BIN=/path/to/dart BUILD_RUNNER_ACCELERATOR_BIN=/path/to/frontend \
  python3 scripts/correctness_dependency_window.py
```

It resolves the supported older-runner/Analyzer combinations without dependency
overrides. On Analyzer 14.5, stock references use the fixed runner 2.16.2 because
the affected older stock resolvers cannot compile. The legacy retention reference
also selects stock's matching output policy. This is adapter coverage, not a
claim that the unmodified older stock runner works on that Analyzer.

The comparison checks generation, incremental reuse, failure/recovery, AOT and
watch behavior, including legacy retention and upgrading to the repair default.
Application configuration and upstream resolver sources must remain unchanged.
Cases share existing SDK, filter, native-build and output-policy CI jobs.
See [ADR 0042](adr/0042-runner-resolver-compatibility.md) for the design and the
[compatibility contract](launcher-and-release.md#supported-dependencies) for
current ranges and limits.

## Benchmarks

Benchmarks are separate from correctness checks. Compare clean, no-op,
one-file, and broad incremental builds with the same SDK and cache; verify
output bytes. Keep metrics and traces out of timed runs.

| Goal | Entry point |
| --- | --- |
| Current launcher-inclusive comparison and user-reported examples | [benchmarks.md](benchmarks.md) |
| Build-filter and supported-builder comparisons | `scripts/benchmark_matrix.sh`; `BUILDERS=optional bash scripts/benchmark_matrix.sh` |
| Freezed/Riverpod fixture benchmarks | `scripts/benchmark_freezed.sh`, `scripts/benchmark_riverpod.sh` |
| Adaptive dispatch on thousands of single-package inputs | `scripts/benchmark_workspace_scheduler.py --profiles single-large`; supply baseline/candidate release binaries and a fresh results directory |
| Repeated visibility hints on cheap single-package actions | `scripts/benchmark_workspace_scheduler.py --profiles single-visibility --diagnostics`; 8,192 inputs, two workers, stock byte reference; [local measurement](benchmarks/blocked-assets-lease-reuse-2026-11.md) |
| Cold start or cache investigation | Historical implementation measurements in `docs/benchmarks/`; design decisions in [ADRs](adr/README.md) |
| Rust build/watch aggregates, actual IPC counts, and cumulative Dart cache/cycle-graph summaries | `BUILD_RUNNER_ACCELERATOR_METRICS=summary` |
| Per-worker diagnostic trace | `BUILD_RUNNER_ACCELERATOR_METRICS=1` and, where needed, `BUILD_RUNNER_ACCELERATOR_ANALYSIS_TRACE=1` |

Metrics distinguish disk graph loading from resident watch reuse; see
[ADR 0037](adr/0037-resident-watch-graph.md). `WALL_TRACE` is independent of
worker metrics. Disable metrics and tracing for elapsed-time comparisons.
Keep diagnostic runs separate from timed runs. The public benchmark guide
consolidates reproducible launcher-inclusive measurements and a separate
section of user-reported examples with their conditions and evidence limits.
The current mixed-application results were measured in PR #138.

In wall traces, `worker_aot_compile` times the `dart compile exe` invocation.
`worker_aot_restore_publish` times installation of a staged shared worker
after validation. A workspace-local hit needs neither step.

Each span records the duration of an attempt. A successful build does
not prove that the attempt succeeded. If installation fails, the frontend
can compile the worker instead. If compilation fails, the frontend can
fall back to the Dart script worker when the AOT policy allows it.

## Build telemetry

Set `BUILD_RUNNER_ACCELERATOR_OTEL_FILE` to a new file outside the watched
workspace to enable OpenTelemetry build spans. Its parent directory must exist.
The frontend binary must be built with the default `telemetry` Cargo feature;
a `--no-default-features` build creates no trace file. Wall tracing does not
depend on that feature.
Each line is a standard OTLP JSON `ExportTraceServiceRequest`, one build, with
`service.name=build_runner_accelerator`. Watch iterations share the file.

```bash
trace_dir=$(mktemp -d)
BUILD_RUNNER_ACCELERATOR_OTEL_FILE="$trace_dir/build.ndjson" \
  dart run build_runner_accelerator build
# Allow up to 250,000 wall events per build for a large workspace:
BUILD_RUNNER_ACCELERATOR_WALL_TRACE=1 \
BUILD_RUNNER_ACCELERATOR_WALL_TRACE_MAX_EVENTS=250000 \
  dart run build_runner_accelerator build 2>"$trace_dir/wall.log"
python3 scripts/summarize_frontend_wall.py "$trace_dir/wall.log"
python3 scripts/check_otel_trace.py "$trace_dir/build.ndjson"
```

Inspect locally with:

```bash
jq -r '.resourceSpans[].scopeSpans[].spans[] |
  [.name, .traceId, .spanId, .parentSpanId,
   .startTimeUnixNano, .endTimeUnixNano] | @tsv' "$trace_dir/build.ndjson"
```

For an existing Collector/Jaeger OTLP HTTP JSON receiver, explicitly send each
line to its configured trace endpoint, for example a local receiver:

```bash
while IFS= read -r batch; do
  printf '%s\n' "$batch" | curl --fail --silent --show-error \
    --connect-timeout 1 --max-time 2 \
    -H 'Content-Type: application/json' --data-binary @- \
    http://127.0.0.1:4318/v1/traces
done < "$trace_dir/build.ndjson"
```

The build does not contact a backend or honor `OTEL_EXPORTER_OTLP_ENDPOINT`.
An unavailable receiver only fails the explicit forwarding command above.
After an external kill of a resident worker, restart the frontend if watch
continues reporting broken pipe.

See [ADR 0048](adr/0048-build-telemetry.md) for the instrumentation boundary,
parent/context semantics, output budgets and failure policy. Historical overhead
checks are in [the telemetry overhead report](benchmarks/build-telemetry-2026-11.md).

## Release checks

The release workflow requires successful correctness CI for the exact source
commit, locked Cargo builds/tests, and packaged-artifact E2E in the existing
five target lanes. It verifies/installs all final signed archives and smoke-tests the host binary
before publication. Manual dispatch defaults to a non-publishing dry-run with a
temporary signing key. See [distribution validation](distribution-validation.md)
for verification order, replay commands, timing evidence, and platform limits.
The production public key remains pinned in the package.
