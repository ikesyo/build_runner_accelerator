# ADR 0079: Pass loaded trigger inputs to the isolated trigger worker

- Status: Accepted
- Date: 2027-01-01
- Supersedes the worker-side configuration loading and `--manifest-triggers`
  command in [ADR 0023](0023-manifest-trigger-parser-isolation.md).

## Context

Under ADR 0023, the manifest generator spawned the trigger parser subprocess
with the package root, optional config key, and workspace flag. The subprocess
then reloaded the entire package graph and every package's `build.yaml` even
though the manifest generator had already loaded and resolved those same
configurations before emitting the worker entrypoint.

## Decision

- Keep the official `BuildTriggers.fromConfigs` parser, aggregation, digest,
  and warning rejection isolated in `manifest/trigger_worker.dart`, outside the
  manifest generator's import closure. Analyzer remains excluded from the
  generator kernel.
- Replace `--manifest-triggers <root> <result> [config-json] [workspace-json]`
  with `--manifest-triggers-input <input> <result>` on the worker and
  `<input> <result>` on the source helper. No legacy argument format is
  retained.
- The manifest generator writes the already-loaded packages'
  `triggersByBuilder` maps into an invocation-local input file inside the same
  temporary directory as the result files, using a pure `dart:convert` codec
  (`manifest/trigger_input_codec.dart`). The codec stores unique `List` and
  `Map` instances once in an identity-indexed flat `nodes` table and interns
  unique `String` values longer than 64 characters by value in the same table,
  referenced by index using iterative encoding and decoding with bounded JSON
  nesting depth.
  It preserves package, builder, list, and map iteration order, shared
  collection identity, and arbitrary YAML values (`null`, `bool`, `int`,
  `double` including non-finite values and `-0.0`, `String`, `List`, and `Map`
  including non-string keys) so official warning text and digests match direct
  `BuildConfig` parsing. The decoder rejects duplicate package names, builder
  names, and map keys (scalar duplicates, numeric `int`/`double` collisions,
  `NaN`, and identical node references).
- The trigger worker decodes the input file into minimal
  `BuildConfig(packageName, buildTargets: const {}, triggersByBuilder: ...)`
  entries keyed by package name in transmitted order and passes them to
  `BuildTriggers.fromConfigs`. It does not call `loadPackageGraph` or
  `loadBuildConfigs`.
- Preserve all isolation and response guarantees from ADR 0023: early-worker
  readiness matching, separate worker and source result files, bounded
  termination, ignoring timed-out responses, structured unsupported-trigger
  error responses without retry, and temporary-file cleanup. An older worker
  that rejects the unknown `--manifest-triggers-input` flag fails with a
  nonzero exit and no result file, triggering the existing source-helper retry.

## Consequences

Manifest generation loads the package graph and `build.yaml` files once per
invocation while keeping Analyzer out of the generator kernel. Both the AOT
worker and source-helper trigger paths remain identical in behavior and share
the same input codec and minimal `BuildConfig` reconstruction. Package-graph
validation for workspace builds stays exclusively on the parent side.
