# ADR 0065: Quint and model-based testing for stateful protocols

- Status: Accepted
- Date: 2026-12-06
- Extends: ADR 0040

## Decision

Adopt Quint as the specification language and `quint-connect`
model-based testing (MBT) as the standard verification approach for
stateful protocols in the Rust frontend. Commit recovery (below) is the
first application, not the scope limit.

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
- Each specification states its model scope and exclusions in its own
  section of this ADR or a subsystem ADR. Coverage claims must match
  what the model actually abstracts; behavior outside the model
  (process boundaries, external edits, I/O failure injection) stays
  covered by unit tests and the real-process correctness scripts.

## First application: commit recovery

Model the interrupted-publication protocol of ADR 0040 as a Quint state
machine in `rust/specs/commit_recovery.qnt`. The model covers a commit in
progress, a crash at any modeled step, `--only-check` refusing a pending
journal without writes, and recovery that itself crashes after restoring
the first journal entry (`after_restore`) and is then completed by a second
recovery. Its invariants are that handwritten (non-output) files are never
touched, an idle state has no journal or temporary files and every output
matches the graph version, and a pending journal is never reported clean
to `--only-check`.

The driver (`rust/src/build/recovery_mbt.rs`) replays the traces Quint
generates against `recovery::prepare`/`finish`/`recover` and the commit
boundary hook. Because recovery-state trace coverage now lives in the
model, the real-process correctness script keeps one default SIGKILL
smoke point (`after_output`); `--all-points` still runs the full
five-point matrix.

The model deliberately covers only the happy-path state space: outputs
always change, the graph is always decodable, and files are only mutated
by the commit itself. The driver performs the publication file
operations (delete, temporary write, rename, graph save) itself in model
order; production's per-output ordering and commit boundaries in
`commit.rs` are covered by the Rust process-kill tests, not by this
model. External edits, damaged backups, symlinks, the
`discard_graph_on_recovery` path for undecodable graphs, and crashes
after later journal entries remain covered by the Rust unit tests and
the real-process correctness script, not by this model.

## Consequences

- A model/implementation drift fails the Rust test suite instead of only
  the process-level smoke script.
- Running `cargo test` without Quint installed fails the MBT tests;
  `mise install` in the checkout provides every pinned tool.
- Future stateful work starts from a specification rather than only
  from tests of sampled interleavings. The next planned application is
  the API-cutoff / dirty-analysis evidence lifecycle: learned
  fingerprints persist in the graph, and the safety invariant is that an
  action is waived only when its effective signature is proven
  unchanged. Cache-generation and lease protocols are further
  candidates of the same shape.
