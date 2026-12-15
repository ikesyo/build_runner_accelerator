# ADR 0071: Rust trigger pre-skip pre-filter

- Status: Accepted
- Date: 2026-12-15
- Relates to: [ADR 0013](0013-part-directive-prefilter.md)

## Context

When a normal builder opts into stock build triggers (`run_only_if_triggered: true`
with non-empty `triggers`), most dirty actions in large single-package and Pub
workspace builds do not match any trigger. Previously, the Rust frontend
dispatched every dirty action to a Dart worker, which parsed the primary input
and returned a `not_triggered` result. For builders that do not qualify for the
`part`-directive pre-filter ([ADR 0013](0013-part-directive-prefilter.md)) — or
inputs that declare a `part` directive but match no trigger — those skips still
paid full IPC framing, lease scheduling, and Dart AST parsing.

## Decision

Add a conservative Rust-side proof that no configured stock build trigger can
fire, wired immediately after the `part`-directive pre-filter on both the
single-package (`execution.rs`) and workspace (`workspace_execution.rs`)
execution paths as well as `PLAN_ONLY` estimates (`planning.rs`):

- **Eligibility**: Applies only to non-shared-part (`!adds_to_library`) normal
  builders with `run_only_if_triggered: true`, non-empty `triggers`, and only
  known trigger kinds (`import`, `annotation`). Virtual primary inputs,
  unreadable inputs, and non-UTF-8 bytes keep the action.
- **`annotation` triggers**: Require that no annotation trigger name occurs as a
  substring in the primary source and that the substring `part` does not occur
  anywhere in the primary source. Because annotation triggers also consult
  readable `part` files and record them in the input tracker, ruling out `part`
  directives keeps recorded reads primary-only, matching the Dart worker result.
- **`import` triggers**: Scan word-boundary occurrences of `import`, skipping
  ASCII whitespace and line/nested-block comments. An identifier after
  `import` is not a directive; any other unrecognized byte fails closed,
  because the analyzer's error recovery can still produce a matching
  `ImportDirective` after separators the scanner does not know (nonbreaking
  space, BOM, NUL, ...). Single/double-quoted and raw string literals are
  compared against `package:<value>`; any ambiguity — triple-quoted literal
  (Dart multiline normalization is not reproduced), unterminated comment or
  literal, non-raw escape (`\`) or interpolation (`$`), adjacent string
  literals, or unrecognized syntax after the literal — keeps the action.
- **Ordering and result recording**: The `part`-directive pre-filter runs first,
  preserving existing `success`-empty recording for actions both filters would
  skip. Actions skipped by the trigger pre-filter record a synthetic
  `not_triggered` `BuildResult` with `reads = [primary]`,
  `stock_inputs = Some([primary])`, `stock_globs = Some({})`, and empty outputs,
  so stale-output deletion and incremental invalidation match worker execution.
- **Escape hatch and metrics**: `BUILD_RUNNER_ACCELERATOR_TRIGGER_FILTER=0`
  disables the pre-filter. Skipped actions are reported as `trigger_filtered=N`
  in the summary metrics block when nonzero.

## Consequences

- Provably untriggered actions bypass worker dispatch, IPC, and Dart parsing
  while producing byte-identical outputs and graph state.
- Recognized syntactic ambiguity fails closed to the Dart worker. The proof
  is intentionally conservative: comments, strings, or identifiers that merely
  mention a trigger name, `part`, or `import` can keep an action dispatched.
