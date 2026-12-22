# Launcher and release contract

The Dart package contains the launcher, manifest generator, and worker. The
launcher requires a matching Rust frontend. Unsupported or unavailable native
execution fails explicitly; stock build_runner is never launched.

## 1.x compatibility contract

This is the compatibility baseline for 1.0 and subsequent 1.x releases.
The package is currently 0.x; this document does not announce a 1.0 release.

- The supported SDK and core dependency constraints are listed in
  [supported dependencies](#supported-dependencies) and declared in `pubspec.yaml`.
  Their intersection must resolve in Pub. CI checks two points, Dart 3.11.0
  with minimum dependencies and Dart 3.13.3 with current dependencies; it does
  not test every SDK or every combination allowed by the constraints.
- Within the supported manifest/configuration subset, successful generated
  file sets and contents follow stock build_runner. Builder support is scoped
  to the configurations in the [probe inventory](compatibility-probes.md),
  fixture lockfiles, and [configuration guide](configuration.md), rather than
  every feature of a named builder. New dependency releases within constraints
  still need validation, especially private build_runner and analyzer APIs.
- The commands/options below, their documented combination restrictions, and
  the Public environment row are the supported user interface. Existing
  supported invocations and output/failure guarantees are maintained in 1.x;
  removing them or narrowing the declared support window requires a major
  release. Additive options and support may be introduced in minor releases.
- Success exits 0. Invalid/unsupported requests, setup errors and failed builds
  exit nonzero (normally 1); `--only-check` exits 1 for output differences.
  Unix interruption statuses are documented under [signals](#worker-lifecycle-and-signals).
  Watch can report a builder failure and remain alive for the next edit.
  Exact diagnostic text, progress logs, timing and diagnostic schemas are not API.
- Builder failures publish no staged outputs or graph. Interrupted publication
  uses undo recovery before reuse, with the filesystem and external-edit limits
  in [the recovery guide](compatibility-cleanup.md#interrupted-publication).
  These guarantees do not imply a simultaneously atomic file tree or power-loss
  durability. Filter selection and output retention have the restrictions below;
  watch accepts value-only configuration reloads and rejects topology changes
  as described in [configuration](configuration.md#watch-and-cache-behavior).
- Stop native processes before running stock directly. Follow the
  [upgrade and recovery steps](compatibility-cleanup.md#safe-recovery) before
  returning to native or resetting state; preserve pending undo evidence.
  There is no automatic stock fallback.
- Internal IPC, graph/manifest/journal formats and paths, generated workers,
  compiled AOT/kernel artifacts, analysis caches and `lib/src` are not public
  extension or persistence APIs. They can change in 1.x and caches may regenerate.
  Package and frontend versions must match; cross-version worker reuse is not
  promised. Internal state changes must preserve user sources and the documented
  failure/recovery boundary, including refusal when undo recovery is unsafe.
  No stable Dart library API, performance threshold, or extra platform minimum
  beyond the documented distribution evidence is promised.

The [SDK lifecycle comparison](development.md#sdk-lifecycle-comparison) checks
real Resolver-based generation and incremental/watch behavior in addition to
package analysis/tests. Distribution and interrupted-publication tests remain
separate gates, so SDK coverage does not imply all platform/SDK combinations.

## Supported dependencies

The release line supports Dart >=3.11.0 <4.0.0. CI checks a minimum solution
with Dart 3.11.0 and a current solution with Dart 3.13.3. The core package
window is:

| Package | Supported version |
| --- | --- |
| analyzer | >=13.3.0 <15.0.0 |
| build | >=4.0.9 <5.1.0 |
| build_config | >=1.3.2 <1.5.0 |
| build_runner | >=2.15.3 <2.18.0 |
| package_config | >=2.2.0 <4.0.0 |

The launcher uses `archive >=3.6.1 <5.0.0` to unpack native releases. This
allows the accelerator to resolve alongside packages that require archive 3.x.

The runner upper bound protects private worker interfaces. Runners 2.15.3, 2.16.0 and 2.16.1
allow Analyzer 13.3; the accelerator backports #5197 in an isolated compilation
resolution so those runners also work with Analyzer 14.5 and newer. Runner
2.16.2 retains its upstream Analyzer 14.3 floor. See
[ADR 0042](adr/0042-runner-resolver-compatibility.md) for the adapter boundary.
One package and the existing release pipeline cover these resolutions. Runner 2.15.3's default output retention
is selected internally, with the existing retained-output API safety limits.

For the 2.17 line, the validated and supported versions are 2.17.1 and 2.17.2,
which use build 5.0 and build_config 1.4. Builders must themselves allow build
5.0; expanding the accelerator's range does not override generator constraints.
Runner 2.17.0 depends on the retracted build 4.1.0 and is outside the validated
support scope, although the continuous Pub constraint includes it. Use 2.17.2
when selecting a 2.17 release.

Shared-library parts (`adds_to_library: true`) use native phase
aggregation and transactional part-directive updates. From runner 2.17.2,
builders can also read generated shared parts from earlier phases through
`BuildStep`. `--enable-experiment`
enables language experiments for generated workers, including `enhanced-parts`
for `LibrarySourceSink.addImport`. Shared builders currently require an
unfiltered build without explicit `--keep-modified-outputs`. Optional builders
ordered after the first and at or before the last shared-library contributor
phase are rejected as outside the supported subset. Input additions,
renames and deletions also support downstream normal resolvers. Stock 2.17.1 and
2.17.2 have an incremental partial-content cache defect; the comparison corrects
an isolated stock copy and additionally checks unmodified clean stock outputs.
See [ADR 0043](adr/0043-shared-library-parts.md).

`dart run` starts the launcher; see the [installation guide](../README.md#installation).
Worker AOT settings control the generated Dart worker, not the launcher.

## Native-only CLI

0.14.0 removes automatic stock fallback and all `--mode` values. Old mode
arguments fail with migration guidance. Use `dart run build_runner` directly
when stock is needed. Command-level and leading help/version describe the
accelerator and do not require a native binary.

`help`, `--help` and `-h` show the command overview. Use `help build` or
`build --help` (also `-h`) for command-specific options; the same forms work
for `watch` and `prewarm`. Help is handled by the Dart launcher
without downloading a frontend, starting a worker or creating build state.
Omitting the command still runs `build`.

The launcher recognizes these options:

| Option | Purpose |
| --- | --- |
| `--root PATH`, `--dart PATH` | Select workspace or Dart executable. |
| `--jobs N`, `--interval-ms N` | Configure the native frontend. Watch waits 15 ms for a single Dart path and 200 ms for other changes unless an interval is supplied. |
| `--force-aot`, `--force-jit` | Select worker execution mode; mutually exclusive. |
| `--only-check`, `--keep-modified-outputs` | Build-only output policies for the normal-builder demand subset; see [output policies](#output-policies). |
| `--build-filter PATTERN` | Select build/watch outputs; syntax and manifest limits are in [ADR 0032](adr/0032-native-build-filter-demand-and-output-state.md). |
| `--api-cutoff BUILDER` | Opt a builder into the API-signature early cutoff; repeatable. See [API-signature early cutoff](#api-signature-early-cutoff). |
| `--workspace` | Build, watch or prewarm all packages in a Pub workspace within the subset below. |
| `--define`, `--release`, `--no-release`, `--config` | Resolve `build_runner` settings; see [configuration](configuration.md). |
| `--enable-experiment NAME` | Enable Dart language experiments in generated workers; repeat or comma-separate. Shared-part imports require `enhanced-parts`. |
| `--delete-conflicting-outputs`, `-d` | Accepted retired flags throughout the supported runner window; they have no effect and are never added automatically. |
| `prewarm [--background] [--workspace]` | Prepare caches without running builders. |

Unsupported commands and options fail before native download or workspace
setup. Configuration values retain their token boundaries, even when they
resemble launcher flags. `--` ends accelerator option parsing; positional build
directories remain unsupported. The internal `--worker` option is for tests and
diagnostics, not a third-party extension API.

The following stock features require a direct stock invocation:

| Stock-only group | Examples |
| --- | --- |
| Output layout or build directory | `--output` / `-o`, positional build directories |
| Output layout and logging | `--symlink`, `--no-symlink`, `--verbose` / `-v`, `--verbose-durations` |
| Dart runtime or profiling | `--dart-jit-vm-arg`, `--dart-aot-perf` |
| Serve and daemon | `--hostname`, `--log-requests`, `--live-reload`, `--build-mode` |
| Other stock commands or arguments | `clean`, `serve`, `run`, `test`, `stop`, `daemon`, unknown arguments, invalid stock values |

These requests are rejected. Prewarm has no stock equivalent:
it accepts supported configuration settings but rejects stock-only and
build-only arguments. Package-path output conflicts in dependencies also require
a direct stock invocation, including ordinary builds and watches; native fails before actions.

### Workspace builds

`build --workspace` and `watch --workspace` resolve the Pub workspace from the
current package and write source outputs in all output packages. Outside a Pub
workspace both commands operate on the current package. Workspace builds currently accept non-optional normal (including trigger-only) and post-process
builders without shared parts, and reject overlapping
nested source sets. Output package paths must resolve inside the workspace root
and must be distinct. Validated fixtures cover normal and trigger-only builders and JSON Serializable with source_gen
combining and part cleanup in two members; other configurations require their
own stock comparison. Build filters and output policies are unsupported with
`--workspace`. Named configs and `--define` follow stock semantics: the named
config is the workspace root package's `build.<key>.yaml` (its
`global_options` apply to every member), and root-relative
`--define :builder=...` keys normalize against the invoking package. Unsupported combinations fail before actions.

Workspace watch reads builder definitions from the default configuration, so
root `build.yaml` changes trigger a cycle even with `--config`. Watch also
tracks the selected root `build.<key>.yaml`, member and builder package
`build.yaml` files, and root-level `<package>.build.yaml` overrides for known
packages. Each override replaces the package's entire configuration.
Unselected named configs do not trigger a cycle. Overrides inside members are not configuration inputs, but can still trigger a cycle as ordinary sources when a target includes them.

Restart watch if builder applications, output topology or workspace membership
change. Native watch differs from stock build_runner 2.16.2 in two ways.
On builder failure it keeps the previous outputs and graph and waits for
another edit. It leaves hand edits to generated source outputs in place
until a later build. The committed graph identifies those outputs. Editing an
ordinary source with the same suffix, deleting a live output or renaming it
away triggers a rebuild. See [ADR 0076](adr/0076-workspace-watch.md).

Native locks every output package and keeps one graph at the workspace root.
Independent packages can execute concurrently within a generated phase;
`--jobs` bounds the total resident workers across the workspace. Package/target
dependencies and phase barriers are preserved, and outputs plus graph are
published only after all actions succeed. See [ADR 0046](adr/0046-workspace-action-scheduler.md).
Switching between workspace and individual-package builds, or changing the set
of output packages, requires the [state reset](compatibility-cleanup.md#safe-recovery).
`prewarm --workspace` prepares the workspace manifest, worker AOT, and shared
SDK summary under the same lock and scope rules (skipping member source sweeps
by default; see [Prewarm](#prewarm)). Running `prewarm --workspace` alone
establishes workspace scope (even before any workspace build), so
individual-package builds and prewarms in members are rejected afterwards
until that reset.
If a background worker compilation lock exists in an output package, the
workspace build fails; wait for compilation to finish before retrying.
Pending publication recovery must be resolved before any reset. See
[ADR 0045](adr/0045-pub-workspace-builds.md).

## Build filters

Repeat `--build-filter` or supply comma-separated patterns to select outputs and
their required producers. A selected action may write its other declared
outputs; a filter with no matches succeeds. Filters limit demand but do not
preserve every unselected generated file across later builds/watch restarts.
Unsupported syntax, builder shapes and prior-state transitions fail explicitly.

An unchanged filtered build starts no worker. Dirty filtered builds use one
worker by default; `--jobs N` allows up to N workers, capped by dirty roots.
Disabling the shared byte store forces one worker. See
[ADR 0032](adr/0032-native-build-filter-demand-and-output-state.md) for graph,
deletion and source-observation rules and
[ADR 0033](adr/0033-filtered-demand-scheduler.md) for scheduling.

## Output policies

Ordinary build/watch follows the resolved runner's default: 2.15.3 retains
modified outputs, while 2.16+ repairs them. This is selected internally without
adding CLI flags or the explicit demand-mode restrictions below. The retained
output API safety boundary still applies when unrelated edits must survive a
build, as described below.
Upgrading the runner restores its new default without clearing native state.

`build --only-check` verifies expected package-path outputs without writing or
removing generated files. It reports incorrect (`I`), missing (`M`), and
unexpected (`U`) files and exits 1 on differences. Cache intermediates are not
compared or saved, and incremental graph changes are not saved, even on success.
Setup/compilation caches may still change. A later ordinary build applies the
uncommitted results normally.

`build --keep-modified-outputs` retains existing manually edited outputs while
their producer can be reused. Missing outputs are regenerated. An input change
can rerun the builder and overwrite manual changes; deleted inputs or omitted
outputs remove old generated files. Retention is not permanent protection.

These flags cannot be combined or negated; repeating the same flag is allowed.
They support multiple outputs, dependency chains, source/cache intermediates,
and supported build filters. Optional/post-process/trigger-only/zero-output
builders and unsupported prior-state transitions fail explicitly. Starting native
watch from a graph with retained output history is also unsupported, including
after ordinary builds. Watch and prewarm reject both flags before native setup. See
[ADR 0034](adr/0034-native-output-policies.md) for state and commit guarantees.

When keep finds modified generated outputs, builders using digest/resolver APIs
fail before publication; stock exposes old digest values alongside retained
bytes that native cannot reproduce. Builders cannot suppress this boundary by
catching the API exception. The entire staged transaction is discarded.

A legacy `stock-output-policy-state` marker from earlier releases blocks native
build/watch before binary acquisition or manifest preparation. The accelerator
never clears it automatically or imports stock logical digest history. Follow
the [recovery guide](compatibility-cleanup.md#safe-recovery) to reset both states.
Direct stock commands do not create or update accelerator ownership markers;
stop all builders and follow the recovery guide before returning to native.

## API-signature early cutoff

`--api-cutoff <builder-key>` opts a builder into the early cutoff
described in [ADR 0056](adr/0056-api-signature-early-cutoff.md). The
flag is repeatable and is accepted by `build` and `watch`. A key is
`package:builder`, or `:builder` for a builder in the root package.
A bare name expands to `name:name`, not to the root package, so a
builder in your own package whose name differs from the package
needs one of the explicit forms, for example
`--api-cutoff my_package:my_builder` or `--api-cutoff :my_builder`.

Without the cutoff, an action reruns whenever the contents of any
library it read change. With the cutoff, the frontend records an
API fingerprint for each library the action observed through the
analyzer's element model: the analyzer API signature, documentation
comments, and the constant values the element model exposes, such
as parameter defaults and constant initializers. On the next build,
an opted-in action is skipped when every observed library's
fingerprint is unchanged. Skipping needs recorded fingerprint
evidence for the libraries the action observed: evidence is
learned when an opted-in action actually runs. Adding the flag
does not invalidate an up-to-date graph, so a no-op build learns
nothing; the evidence accumulates from builds where the actions
execute. Method bodies sit outside the
fingerprint except for their modifiers (`async`, `async*`,
`sync*`), and except for executables whose return type is
omitted, whose bodies the analyzer needs for inference. A
body-only edit that changes neither, or an edit to ordinary
(non-documentation) comments, in a widely imported library
therefore stops at the edited file instead of fanning out to
every consumer. Documentation comments are part of the
fingerprint, so editing one reruns the consumers, and so does
changing a `// @dart = x.y` language-version directive, which
the fingerprint records separately.

The cutoff only waives invalidation that arrives through observed
dependencies. An action still reruns when its own input changes
or its output is missing, exactly as without the flag.

The promise is narrow by design:

- The builder must observe dependencies only through the resolver's
  element model, and never through source positions. The
  fingerprint ignores offsets and line numbers, so a builder whose
  output embeds them must not be opted in.
- A dependency read directly as source text through the build
  step stays content-keyed for that read: changing it reruns the
  action, but it does not affect the fingerprint treatment of the
  libraries the action observed through the element model.
- Reading source text or ASTs through the analyzer instead (an
  element's source contents, a session's file content, or units
  resolved through a session) is outside the contract entirely:
  the build step never sees the read, so nothing keeps it
  content-keyed and a waived action can go stale. Builders that
  do this must not be opted in.
- If an action reads a non-primary library through its AST via
  the build step resolver's `compilationUnitFor` or `astNodeFor`,
  the whole action is downgraded: all of its dependencies stay
  content-keyed, exactly as without the flag. The downgrade is
  silent and safe; the action simply gains nothing until its
  observations are element-model only.
- A generated asset in an action's observed closure disqualifies
  the action unless all three of these hold: the asset itself
  is unchanged, a recorded fingerprint bound to the previous
  snapshot's bytes exists for it, and its producing action is
  proven idle in this build (it observes no change, and neither
  does anything it consumes). An asset meeting all three folds
  with its recorded fingerprint like a handwritten unit, so an
  edit to a different dependency can still be waived. On
  unfiltered single-package and Pub workspace builds, a leaf
  consumer can defer on an earlier eager normal producer's exact
  recorded output-digest promise and run normally when the
  produced bytes differ or are missing. See
  [ADR 0061](adr/0061-two-stage-api-cutoff-for-generated-parts.md)
  and [ADR 0063](adr/0063-workspace-two-stage-api-cutoff.md). An
  assembled shared part, and any generated asset in the first
  build after a filtered build, keep disqualifying.
  Augmentations are likewise never fingerprinted.

The cutoff suits whole-graph builders that walk the element model,
such as generators that read annotations and types across a
package. It does not help builders that read the files they
transform, which covers most per-file generators.

On the stage 6 fan-out fixture (one shared library, 200 consumers,
a whole-graph summary builder), a body-only edit to the shared
library took 6.7 to 7.3 s without the cutoff and 0.7 to 1.5 s
with it, running 200 actions versus none; in the other lanes the
cutoff-on ranges overlapped the cutoff-off ranges, so the
comparison does not resolve a preflight cost at this size. The
full table is in the stage 6
follow-up in ADR 0056 (the one-off `scripts/benchmark_api_cutoff.sh`
harness is retired from the live tree and available in git history prior
to PR #286).

To see why an opt-in did or did not skip work, run with
`BUILD_RUNNER_ACCELERATOR_METRICS=1`: a build where the cutoff
assessment runs then prints `Rust cutoff metrics` lines with
per-builder counts of the candidates assess found, the filter
reasons for the actions it excluded, and how each candidate
was decided (signature unchanged, or the disqualifying rule:
generated asset, deleted or appeared unit, unanswered unit,
missing evidence, or a changed signature), including
candidates dropped before evaluation because no changed unit
in their closure could be queried. When the recorded graph
alone proves every candidate blocked by an unstable generated
asset or a deleted/appeared unit, the preflight pool is not
started at all and the metrics attribute those candidates
directly. No lines appear when the
assessment does not run, for example on a first build with no
recorded graph or a build where nothing changed. A candidate
counted as signature unchanged can still run when dirty
planning finds another reason, such as a changed glob or a
missing output.

Known limits: filtered builds (`--build-filter`) and `--only-check`
stay content-keyed even when a builder is opted in. Unfiltered
native Pub workspace builds use the two-stage cutoff in
[ADR 0063](adr/0063-workspace-two-stage-api-cutoff.md), handing
their preflight worker into one workspace dispatch slot within
`--jobs`. Workspaces with pending legacy modified-output retention
use content-keyed invalidation. On other multi-package preflight
paths, the preflight resolver pool starts in the package of the
first candidate action and may restart during execution. Files with
a UTF-8 byte order mark stay content-keyed.
Fingerprints are not yet bound to the Dart SDK identity, so after
switching the Dart SDK (`--dart`), rerun `dart pub get` with the
selected SDK (the `dart` from that SDK, not one found on `PATH`)
before relying on the cutoff: regenerating the package
configuration invalidates evidence learned under the previous
SDK. If the configuration does not change, follow the
[recovery guide](compatibility-cleanup.md#safe-recovery) to reset
native state first. No builder is opted in by default; that is a
separate decision and has not been taken.

## Environment controls

Names below use the `BUILD_RUNNER_ACCELERATOR_` prefix. Unknown names are
ignored. Public compatibility intent applies only to the Public row.

| Class | Suffixes | Use |
| --- | --- | --- |
| Public | `BIN`, `CACHE`, `RELEASE_BASE_URL`, `WORKER_AOT` | Select a preinstalled binary, cache root, HTTPS release mirror, or worker compilation policy. |
| Diagnostics | `DEBUG`, `METRICS`, `ANALYSIS_TRACE`, `WALL_TRACE`, `PLAN_ONLY` | Error details, worker metrics, analysis/timing traces, and plan inspection. `ANALYSIS_TRACE` needs `METRICS`; `WALL_TRACE` is independent. `PLAN_ONLY` exits before actions. Output schemas are not stable. |
| Experimental | `EXPERIMENTAL_COMPILE_ISOLATION` | `1` enables compiler-only dependency copies for the bounded dependency window in [ADR 0047](adr/0047-experimental-compile-isolation.md). Disabled by default; not a public compatibility guarantee. |
| Cache recovery | `BYTE_STORE`, `DEP_CACHE`, `DEP_PREFETCH`, `MANIFEST_SNAPSHOT`, `EARLY_CATALOG`, `PART_FILTER`, `TRIGGER_FILTER`, `SDK_SUMMARY_PREWARM`, `ANALYSIS_PREWARM`, `ANALYSIS_SINGLE_FLIGHT` | Set the named optimization to `0` for diagnosis. `BYTE_STORE` and `DEP_CACHE` disable their shared caches; `BYTE_STORE` also accepts `false`/`off`. |
| Experimental | `COMPILE_PREWARM`, `MANIFEST_PREWARM` | Opt-in experiments; disabled by default and subject to change. |
| Tuning | `ANALYSIS_PREWARM_JOBS`, `ANALYSIS_PREWARM_DIRS`, `RESOLVER_CAP` | Prewarm and resolver limits; no performance guarantee. |
| Internal | `WORKER_KERNEL`, `WORKER_AOT_PATH`, `WORKER_AOT_BACKGROUND_LOCK`, `MANIFEST_WORKER_READY`, `SUPERVISED` | Artifact overrides and process coordination. Do not set in ordinary builds. |

Toolchain variables such as `DART_BIN`, `CARGO_BIN`, `PUB_CACHE`, `RUSTUP_HOME`, and
`CARGO_HOME` belong to repository scripts, not the launcher API. Retired names
and recovery steps are in the [compatibility cleanup guide](compatibility-cleanup.md).

## Prewarm

Run prewarm after dependency resolution to prepare the manifest, worker, and
analysis cache before the first build:

```bash
dart pub get
dart run build_runner_accelerator prewarm --background
```

For Pub workspaces, pass `--workspace` (with or without `--background`):

```bash
dart pub get
dart run build_runner_accelerator prewarm --background --workspace
```

Root-only `prewarm` prepares only the root package's manifest, worker, and
sources and does not prepare a workspace build; use `--workspace` when warming
caches for `build --workspace`. Running `prewarm --workspace` alone establishes
workspace scope (writing the workspace-mode marker), so individual-package
builds and prewarms in members are rejected afterwards until you follow the
[state reset](compatibility-cleanup.md#safe-recovery). Outside a Pub workspace,
`prewarm --workspace` falls back to single-package prewarm.

In Pub workspace mode, `prewarm --workspace` prepares the workspace manifest,
worker AOT, and shared SDK summary, and skips the member source analysis sweep
by default. In synthetic multi-package workspace measurements, sweeping member
sources added substantial prewarm time for little first-build recovery because
generated part files do not exist yet during prewarm (so many byte-store
entries miss the keys the build later consults) and the dependency-parse cache
(`dep_parse`) is not warmed. Consequently, the first `build --workspace` still
pays analysis-cache creation on cold caches. To opt into sweeping member
sources, set `BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS` (for example
`lib` or `lib,test`) to sweep those subdirectories across each output package;
`none` keeps SDK-summary warming only.

Background prewarm returns promptly and logs to
`.dart_tool/build_runner_accelerator/prewarm.log` (at the workspace root for
`--workspace`). A worker AOT compile lock prevents duplicate worker AOT
compiles. Prewarm runs no build actions. It fails explicitly when native
execution is unavailable or unsupported. Filters and other build-only arguments
are rejected. Set
`BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM=0` to disable analysis prewarm
entirely (both source sweeps and SDK-summary warming).

### CI caches

Restore the cache directory selected by `BUILD_RUNNER_ACCELERATOR_CACHE`
before running foreground `prewarm` or `build`, then save it using your CI
provider. For Pub workspaces, warm the cache with `prewarm --workspace` rather
than root-only `prewarm`, since root prewarm does not prepare a workspace
build's manifest or worker AOT. By default `prewarm --workspace` skips member
source sweeps (warming only the shared SDK summary alongside the manifest and
worker AOT), so the first workspace build still populates the analyzer byte
store and dependency-parse cache (`dep_parse`). Opting into member sweeps with
`BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS` targets analyzer byte-store
entries only; `dep_parse` stays cold until the first build. Include
OS/architecture, package version, SDK, resolved dependencies and relevant source
changes in the provider's cache key. The cache holds both worker AOT artifacts
and analyzer entries; no accelerator key command is needed. Build and prewarm
validate restored artifacts and regenerate stale entries. Internal keys,
metadata and cache layouts are not public persistence APIs.

## Binary selection and integrity

Frontend resolution checks, in order:

1. `BUILD_RUNNER_ACCELERATOR_BIN`.
2. A workspace binary under `.dart_tool/build_runner_accelerator/bin/`.
3. The versioned user cache.
4. The matching GitHub Release artifact.

A miss or verification/download failure is an error.

A release manifest and detached Ed25519 signature are verified before
downloaded code is used. The launcher checks target, package version, protocol
major, archive size, and SHA-256; cache entries are re-hashed before execution.
Temporary files, atomic renames, and per-target locks protect installation.
`BUILD_RUNNER_ACCELERATOR_RELEASE_BASE_URL` may select an HTTPS-compatible
mirror.

| Target | Rust target | Archive |
| --- | --- | --- |
| macos-arm64 | aarch64-apple-darwin | tar.gz |
| linux-x64 | x86_64-unknown-linux-gnu | tar.gz |
| linux-arm64 | aarch64-unknown-linux-gnu | tar.gz |
| windows-x64 | x86_64-pc-windows-msvc | zip |
| windows-arm64 | aarch64-pc-windows-msvc | zip |

macOS Intel has no published native artifact; use a compatible preinstalled
binary or run stock directly. Maintainers should use
[distribution validation](distribution-validation.md) for signing setup,
publication gates and workflow replay.

Linux builds are linked with cargo-zigbuild against a glibc 2.35 floor
(Ubuntu 22.04 era) and the release workflow fails if a binary references a
newer glibc symbol version. They are GNU/glibc binaries; glibc older than
2.35 and musl/Alpine are unsupported. macOS/Windows minimum
OS versions are also unverified beyond the named CI images. Producer artifacts
record imported GLIBC symbols or macOS deployment metadata; see the
[platform facts](distribution-validation.md#platform-facts-and-unverified-minimums).

The release cache is separate from workspace state. It uses the platform
cache directory or `BUILD_RUNNER_ACCELERATOR_CACHE` override:

| Platform | Default cache root |
| --- | --- |
| Linux | `XDG_CACHE_HOME/build_runner_accelerator` or `~/.cache/build_runner_accelerator` |
| macOS | `~/Library/Caches/build_runner_accelerator` |
| Windows | `%LOCALAPPDATA%/build_runner_accelerator` |

Manifests, graphs, generated workers, and workspace AOT artifacts live under
`.dart_tool/build_runner_accelerator/`. `dart compile exe` for the launcher is
a compatibility path for cache misses; `dart run` is the normal invocation.

## Verify downloaded release provenance

The launcher retains its pinned Ed25519 manifest signature and archive/cache
integrity checks. GitHub Artifact Attestation separately lets users verify which
repository, source commit and release workflow produced a downloaded archive
or manifest. Attestation verification is performed by release CI and explicitly
by users; the launcher does not invoke GitHub CLI or verify attestations.

See [download and verification commands](distribution-validation.md#artifact-attestation)
for GitHub CLI >=2.80.0, authentication, exact commit/workflow/tag checks and
failure handling. Current archives have no configured macOS Developer ID
signing/notarization or Windows Authenticode. These are post-1.0 work;
attestation does not establish Gatekeeper/SmartScreen approval. See the
[platform conditions](distribution-validation.md#platform-facts-and-unverified-minimums).

## Worker lifecycle and signals

Native build/watch supervises its worker, generator, and compiler processes.
On Unix, the launcher forwards Ctrl-C to the selected child and forwards SIGHUP
to native execution; they return 130 and 129 after bounded cleanup.
Windows native execution uses a kill-on-close job and forwards console
interruption. Detached prewarm intentionally survives successful setup;
interrupted or failed work is cleaned up. Native execution preserves the
process's standard streams; launcher diagnostics go to stderr.

Worker AOT policy is command-specific: one-shot builds compile synchronously;
watch starts the script worker and compiles AOT in the background. The session
keeps the worker it started with. `BUILD_RUNNER_ACCELERATOR_WORKER_AOT` accepts:

| Value | Behavior |
| --- | --- |
| `1` | Compile synchronously. |
| `background` | Compile in a background process. |
| `force` | Require AOT; compile failure is fatal. |
| `0` or another value | Use the kernel/script worker. |

Explicit `--force-aot`/`--force-jit` take precedence. See the
[development guide](development.md) for toolchain and release checks, and
[protocol v1](../protocol/v1.md) for the internal worker contract.
