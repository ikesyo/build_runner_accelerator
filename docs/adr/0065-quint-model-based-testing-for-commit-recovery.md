# ADR 0065: Quint model-based testing for commit recovery

- Status: Accepted
- Date: 2026-12-06
- Extends: ADR 0040

## Decision

Model the interrupted-publication protocol of ADR 0040 as a Quint state
machine in `rust/specs/commit_recovery.qnt`. The model covers a commit in
progress, a crash at any modeled step, `--only-check` refusing a pending
journal without writes, and recovery that itself crashes after restoring
the first journal entry (`after_restore`) and is then completed by a second
recovery. Its invariants are that handwritten (non-output) files are never
touched, an idle state has no journal or temporary files and every output
matches the graph version, and a pending journal is never reported clean
to `--only-check`.

Replay the traces Quint generates against the real Rust implementation
with `quint-connect` (`rust/src/build/recovery_mbt.rs`). The driver drives
`recovery::prepare`/`finish`/`recover` and the commit boundary hook
directly, so the model is checked against production code, not a copy.
The MBT runs as an ordinary Rust test; it requires the `quint` CLI on
PATH.

Because recovery-state trace coverage now lives in the model, the
real-process correctness script keeps one default SIGKILL smoke point
(`after_output`); `--all-points` still runs the full five-point matrix.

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

Tool versions for local development are unified in `mise.toml` (Dart,
Rust, Node, and Quint via the npm backend). CI keeps using its existing
setup actions for Dart and Rust, and installs Quint from the version
pinned in `mise.toml` through `.github/actions/setup-quint` in the jobs
that run the Rust tests.

## Consequences

- A model/implementation drift fails the Rust test suite instead of only
  the process-level smoke script.
- Running `cargo test` without Quint installed fails the MBT test;
  `mise install` in the checkout provides every pinned tool.
