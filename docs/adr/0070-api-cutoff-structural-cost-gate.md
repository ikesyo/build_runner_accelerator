# ADR 0070: Structural pre-gate for API-signature early cutoff

- Status: Accepted
- Date: 2026-12-14
- Extends: ADRs 0056, 0061, and 0063

## Context

API-signature early cutoff ([ADR 0056](0056-api-signature-early-cutoff.md),
[ADR 0061](0061-two-stage-api-cutoff-for-generated-parts.md),
[ADR 0063](0063-workspace-two-stage-api-cutoff.md)) delivers large incremental
savings on wide fan-out libraries where downstream actions can be waived (for
example, a 200-consumer source-only fan-out drops from 6.7–7.3 s to 0.7–1.5 s,
waiving 200 of 200 actions).

In large real-world repositories with dense generated parts, however, running
cutoff assessment on every edit can cost more than it saves:

- **Single-package Flutter app (`--jobs 2`)**: enabling `--api-cutoff` for
  `riverpod_generator` and `mockito:mockBuilder` waives 234 of 391 mockito
  actions (548 riverpod candidates are all non-leaf), yet adds 6–7 s over a
  plain ~9.3 s edit. Preflight alone takes 6.55 s: 4.15 s in the stability
  proof, 1.24 s in `early_exit` (`certainly_blocked_assets`), 0.53 s in
  `api_fingerprint_query` (859 queried units, 858 baselines), and 0.26 s in
  deferral checks, while the mockito phase shrinks by only ~0.1 s because
  one-time Analyzer startup dominates.
- **~80-package Pub workspace**: enabling `--api-cutoff mockito:mockBuilder`
  evaluates 1,451 candidates (1,263 potentially deferrable), waives only 2
  actions because combining `.g.dart` and custom freezed outputs block the rest,
  and adds ~3.0 s to a ~9.5 s edit.

In both cases the preflight cost is dominated by `Reachability::build`,
`early_exit`, the byte-stability fixpoint over hundreds of generated assets in
a large transitive closure, and baseline fingerprint queries. Because
`early_exit` alone accounts for ~1.24 s (~13% of a plain edit) on the
single-package app, any cost check placed *after* `early_exit` cannot keep
unprofitable cutoff overhead near zero.

## Decision

Insert a deterministic, stateless structural pre-gate in `assess_scheduled`
after candidate enumeration, the recorded-closure walk (`forward_closure`), and
the `query.is_empty()` fast exit, and **before** expanding planned outputs,
`Reachability::build`, `certainly_blocked_assets` (`early_exit`),
`unstable_generated_assets`, worker pool startup, and `api_fingerprint_query`.

### Gate inputs and recorded-set choice

The gate reads only cheap counts already computed or linear in the smaller of
the recorded generated set and the recorded closure:

- `candidates`: total opted-in candidates whose recorded resolver observations
  are reached by a changed unit.
- `builders`: count of distinct opted-in builders represented among candidates.
- `closure_units`: size of the candidates' union forward closure over the
  recorded resolver dependency graph.
- `generated_in_closure`: `|recorded_generated ∩ closure|`, using the committed
  graph's recorded generated set (`GraphState::recorded_generated_assets`)
  rather than the expanded set including all planned `spec.outputs`.
- `changed_units` and `queryable_changed_units`: changed snapshot units and
  queryable changed source units inside the closure (`queryable_changed_units`
  is named distinctly from the header `query_units`, which records the actual
  preflight query count and remains `0` on withdrawal).

Using the recorded generated set avoids cloning every planned output string
across thousands of specs before the gate decides. Because `closure` is walked
over the *recorded* dependency graph from the previous compatible build, any
generated asset already referenced in that closure is already present in
`recorded_generated`; newly declared outputs that did not exist in the previous
graph cannot be inside the recorded closure unless a hand-written file newly
became a declared output, which is rare and does not alter the density
classification.

### Decision rule and constants

When the gate is enabled, it evaluates the rules in order:

1. **No generated assets in closure** (`generated_in_closure == 0`) → **proceed**
   (`no_generated_in_closure`). The stability proof and `early_exit` are
   trivial no-ops; source-only fan-outs always run cutoff regardless of closure
   size.
2. **Small closure** (`closure_units <= 64`, `SMALL_CLOSURE_MAX_UNITS`) →
   **proceed** (`small_closure`). Graph walks and bitsets are negligible in
   absolute terms, so small packages and correctness fixtures always run full
   assessment.
3. **Few generated assets in closure** (`generated_in_closure <= 8`,
   `SMALL_GENERATED_IN_CLOSURE_MAX`) → **proceed** (`few_generated_in_closure`).
   This is a fixture-protecting exemption, not a strict performance bound: it
   keeps small packages and fixtures whose recorded closure pulls in large
   pub-cache packages (such as `package:build` or `package:analyzer`) while
   containing only 1–8 generated assets on the full assessment path. At
   arbitrary graph sizes, `generated_in_closure <= 8` does not by itself bound
   proof cost because `Reachability::build` operates over the expanded
   generated universe and `discover_subgraph` can pull in producer-consumed
   generated assets outside the resolver closure (for example via globs).
4. **High candidate-to-generated ratio**
   (`candidates >= generated_in_closure * 10`,
   `MIN_CANDIDATES_PER_GENERATED = 10`, saturating integer multiply) →
   **proceed** (`sufficient_candidate_ratio`). When downstream candidates
   greatly outnumber the generated assets in their shared closure, the proof
   cost is amortized over many potentially waived actions. The `10×` threshold
   is a conservative separator between the measured dense-app and fan-out
   shapes rather than a measured profitability crossover: a generated fan-out
   below the threshold (for example 200 candidates over 21 stable generated
   parts, `9.52×`) withdraws even if all candidates could have been waived.
   Workspaces with such shapes can opt back into full assessment via the escape
   hatch below.
5. **Otherwise** → **withdraw** (`generated_density_too_high`). `assess_scheduled`
   returns `None` immediately, skipping `early_exit`, `stability`, worker pool
   preflight setup, and `api_fingerprint_query`.

#### Calibration margins

| Shape | Source | `candidates` | `closure_units` | `generated_in_closure` | `candidates / gen` | Decision | Margin / note |
| --- | --- | ---: | ---: | ---: | ---: | --- | --- |
| Synthetic SP app (`--pure-dart --exact`) | Measured | 1,137 | 4,040 | 867 | 1.31× | Withdraw | 7.6× below 10×; 63× above `SMALL_CLOSURE_MAX_UNITS` |
| Source-only fan-out (200 consumers) | Measured | 200 | 201 | 0 | ∞ | Proceed | Exact (`0` generated) |
| Conditional-closure fixture (`package:build`) | Measured | 3 | 752 | 1 | 3× | Proceed | 8× below `SMALL_GENERATED_IN_CLOSURE_MAX` |
| Single-package app (SP, riverpod + mockito) | Modeled (field report) | ~939 | ~2,600–4,000 | ~670–870 | ~1.1–1.4× | Withdraw | ~7–9× below 10×; >40× above `SMALL_CLOSURE_MAX_UNITS` |
| Single-package app (mockito only) | Modeled (field report) | ~391–505 | ~2,600–4,000 | ~670–870 | ~0.6× | Withdraw | ~17× below 10× |
| ~80-package workspace (WS, mockito) | Measured | 1,451 | 10,004 | 955 | 1.52× | Withdraw | 6.6× below 10×; 6.5× above the 146 withdrawal boundary |
| Generated-part fan-out (200 consumers, 1 part) | Modeled | 200 | ~202 | 1 | 200× | Proceed | Passes both `<= 8` and `20×` above ratio |
| Multi-part fan-out (500 consumers, 20 parts) | Modeled | 500 | ~600 | 20 | 25× | Proceed | 2.5× above 10× |
| Near-threshold generated fan-out (200 consumers, 21 parts) | Modeled | 200 | ~250 | 21 | 9.52× | Withdraw | Conservative false withdrawal; use escape hatch if profitable |
| Correctness fixtures (3 candidates, 1–3 parts) | Modeled / fixture | 3 | 5–30 | 1–3 | 1–3× | Proceed | `<= 64` closure and `<= 8` generated |

The real ~80-package workspace classification was subsequently measured
directly: a comment edit on a hub-package model records `1,451` candidates,
`closure_units = 10,004`, and `generated_in_closure = 955` (ratio `1.52×`),
so the gate withdraws with the generated count `6.5×` above the `146`
withdrawal boundary. An API-changing edit (method added to an abstract class)
records `1,580` candidates, `closure_units = 10,234`, and
`generated_in_closure = 994`, and also withdraws.

### Semantics, misjudgment bound, and schedule rescue

- **Withdrawal equivalence**: returning `None` from `assess_scheduled` leaves
  dirty-action selection, generated bytes, overlay visibility, and
  transactional publication identical to running without `--api-cutoff`.
  Fingerprint learning remains enabled for opted-in actions (`api_cutoff=true`
  in worker requests), which is desirable so future builds still retain
  recorded API fingerprints, but means persisted fingerprint metadata and
  worker execution overhead can differ from a no-flag run.
- **Asymmetric misjudgment cost**: a false withdrawal can only forfeit a
  potential speedup and fall back to normal incremental execution; it can never
  skip a dirty action or alter generated bytes. A false proceed pays at most
  the preflight cost on that build, identical to pre-gate behavior.
- **First-run / no-history behavior**: the gate is purely structural and
  stateless. It makes the same decision on the first incremental build after a
  clean build as on subsequent edits, requiring no warm-up pass or timing
  history.
- **Schedule-rescue consistency**: `prepare_cutoff` may call `assess_scheduled`
  a second time with conservative schedule evidence when `cycle_relevant` is
  set. Because the gate runs before `early_exit` and `stability`, a withdrawal
  leaves `cycle_relevant = false` so the second call never runs; when the gate
  proceeds, its inputs do not depend on `schedule`, so both calls always agree.

### Escape hatch

Setting `BUILD_RUNNER_ACCELERATOR_API_CUTOFF_GATE` to `0`, `false`, or `off`
(ASCII case-insensitive, matching `worker_kernel::policy::env_flag_disabled`)
disables the gate and forces the pre-gate assessment path (`reason=disabled`).
Unset or any other value—including unrecognized strings—keeps the gate enabled
so typos never silently disable cost protection.

### Diagnostics and user-facing notice

- Under `BUILD_RUNNER_ACCELERATOR_METRICS=1`, `print_assess` emits
  `gate_withdrawn=1` on the header line when withdrawn (with header
  `query_units=0` reflecting zero actual preflight queries) and prints:
  `Rust cutoff metrics: stage=cost_gate decision=<proceed|withdraw> reason=<reason> candidates=<n> builders=<n> closure_units=<n> generated_in_closure=<n> changed_units=<n> queryable_changed_units=<n> skipped=<none|early_exit,stability,fingerprint_query>`
- The gate decision is independent of `BUILD_RUNNER_ACCELERATOR_METRICS`.
- On withdrawal, `total_candidates` records the enumerated candidates while
  `total_generated_blocked` remains `0` and `preflight_skipped` remains `false`,
  so `evaluate` counters are not printed and `blocked_notice()` does not fire.
  No separate stderr notice is emitted on withdrawal by default: withdrawing
  avoids the multi-second preflight regression silently without adding noise to
  incremental and watch runs, while `BUILD_RUNNER_ACCELERATOR_METRICS=1`
  exposes the exact decision and inputs on demand.

## Alternatives considered

- **Persistent per-action or per-phase timing history in `GraphState`**:
  deliberately not introduced. `GraphState` records no timings today; adding
  timing history would couple graph persistence to noisy wall-clock samples,
  still pay full preflight cost on the first incremental edit after every clean
  build or config change, and drift across machine load or worker counts.
- **Gating after `early_exit`**: rejected because `early_exit` itself costs
  ~1.24 s (~13% of a ~9.3 s plain edit) on the measured single-package app,
  making it impossible to stay within a small overhead budget on unprofitable
  shapes.
- **Thresholding on `closure_units` alone without `SMALL_GENERATED_IN_CLOSURE_MAX`**:
  rejected because small packages and fixtures importing large pub-cache
  packages (for example `package:build` / `package:analyzer` or `package:flutter`)
  have hundreds of external units in `closure_units` even when only 1–3
  generated assets exist in the closure.

## Validation

- Unit tests cover the structural decision table (SP-like, WS-like, source-only
  fan-out, small closure, few generated assets with large external closure,
  high candidate-to-generated ratio, boundary values, and escape-hatch
  overrides), environment-variable parsing (including preserving the default on
  unrecognized values), and assess-level withdrawal (verifying `None`,
  `stability_call_count() == 0`, `total_generated_blocked == 0`,
  `blocked_notice() == None`, schedule-rescue consistency, and
  metrics-independence).
- Offline validation on the synthetic SP-shaped pure-Dart application
  (`scripts/synthetic_app/gen_synthetic_app.py --pure-dart --exact`, 2,629
  libraries, `--jobs 2`, `--api-cutoff riverpod_generator --api-cutoff mockito:mockBuilder`,
  3 interleaved rounds, release binary, outputs byte-identical across all lanes):
  - `body_edit`: no-flag median `17.69 s`, gate-on `17.23 s` (`-2.6%`),
    gate-off `25.70 s` (`+45.3%`).
  - `comment_edit`: no-flag median `16.10 s`, gate-on `16.47 s` (`+2.3%`),
    gate-off `24.44 s` (`+51.8%`).
  - Wall-trace preflight stages drop from `9.14 s` (gate-off) to `20.8 ms`
    (gate-on: `7.45 ms` candidates, `8.45 ms` closure, `4.91 ms` gate/preflight;
    `0 ms` for `early_exit`, `stability`, `deferred`, pool setup, and
    `fingerprint_query`).
- Field validation on the real ~80-package Pub workspace (Dart 3.13.7,
  build_runner 2.16.1, `--api-cutoff mockito:mockBuilder`, 3 interleaved
  rounds against main and stock, outputs byte-identical to stock in every
  lane): the gate withdraws (`generated_density_too_high`), and the cutoff
  incremental-edit overhead drops from `+3.4 s` on main (9.14 s without the
  flag, 12.54 s with it) to `+0.5–0.7 s` (8.98 s without, 9.67 s with).
  Disabling the gate via the escape hatch restores `12.32 s`, confirming the
  improvement comes from the gate. The residual overhead is candidate
  enumeration, the recorded-closure walk, and fingerprint learning for
  opted-in actions, which withdrawal deliberately keeps enabled; its
  breakdown was not measured. Default (no-flag) builds match main.
- Offline validation on the 200-consumer source-only fan-out fixture
  (`scripts/generate_api_cutoff_fanout_fixture.sh 200`, `--jobs 2`, 3
  interleaved rounds, outputs byte-identical): no-flag median `2.43 s`,
  gate-on `0.40 s` (`-83.4%`, 200/200 waived, `reason=no_generated_in_closure`),
  gate-off `0.42 s` (`-82.7%`).
