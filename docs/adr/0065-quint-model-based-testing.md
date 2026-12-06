# ADR 0065: Quint and model-based testing for stateful protocols

- Status: Accepted
- Date: 2026-12-06
- Extends: ADR 0040

## Decision

Adopt Quint as the specification language and `quint-connect`
model-based testing (MBT) as the standard verification approach for
stateful protocols in the Rust frontend. Commit recovery (see Applications) is
the first application, not the scope limit.

Add a Quint specification and an MBT driver when a subsystem has:

- persistent state with recovery or rollback semantics,
- a multi-step protocol where a crash or interleaving between steps
  matters, or
- safety invariants that are naturally stated over state transitions
  (for example: no partial publication, no lost ownership, recovery is
  idempotent).

Pure transformations and single-step operations keep ordinary unit and
property tests; a model whose state space merely mirrors the code line
by line is not worth its maintenance cost.

Conventions for every application:

- Specs live in `rust/specs/`; the driver lives next to the
  implementation as a `#[cfg(test)]` module and drives the production
  functions directly, never a copy of their logic.
- The MBT runs as an ordinary Rust test and requires the `quint` CLI on
  PATH. Tool versions for local development are unified in `mise.toml`
  (Dart, Rust, Node, and Quint via the npm backend). CI keeps using its
  existing setup actions for Dart and Rust, and installs Quint from the
  version pinned in `mise.toml` through `.github/actions/setup-quint`
  in the jobs that run the Rust tests.
- Each specification states its model scope and exclusions in a
  header comment in the specification file itself. Coverage claims must match
  what the model actually abstracts; behavior outside the model
  (process boundaries, external edits, I/O failure injection) stays
  covered by unit tests and the real-process correctness scripts.

## Applications

### Commit recovery

The interrupted-publication protocol of ADR 0040, specified in
`rust/specs/commit_recovery.qnt` with the driver in
`rust/src/build/recovery_mbt.rs`. Because recovery-state trace
coverage lives in the model, the real-process correctness script
keeps one default SIGKILL smoke point; `--all-points` runs the full
five-point matrix.

### API-cutoff evidence lifecycle

The persisted fingerprint and dirty-classification lifecycle of
ADRs 0056 and 0061, specified in `rust/specs/api_cutoff.qnt` with the
driver in `rust/src/build/cutoff/mbt.rs`. With multi-step evidence
transitions covered by the model, the real-worker correctness script
(`scripts/correctness_api_cutoff.py`) defaults to a five-step smoke
pass; `--full` runs the full differential matrix.

## Consequences

- A model/implementation drift fails the Rust test suite instead of only
  the process-level smoke script.
- Running `cargo test` without Quint installed fails the MBT tests;
  `mise install` in the checkout provides every pinned tool.
- Future stateful work starts from a specification rather than only
  from tests of sampled interleavings. Cache-generation and lease
  protocols are further candidates of the same shape.
