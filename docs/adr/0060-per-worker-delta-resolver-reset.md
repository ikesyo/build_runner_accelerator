# ADR 0060: Per-worker delta resolver resets on the workspace path

- Status: Accepted
- Date: 2026-11-29
- Extends: ADRs 0027, 0046, 0053, 0058 and 0059

## Decision

On the workspace scheduling path, `WorkspaceBaseline` captures a logical
snapshot of the phase-visible asset view:

- `O`: overlay entries minus phase-hidden assets,
- `D`: logical deletions minus phase-hidden assets,
- `N = (D ∩ deleted_notify) \ keys(O)`: deletions that must be notified to
  the resolver. An asset present in `O` is carried as a put only, so the
  reset ledger's `N` excludes it even though the batch visibility view keeps
  the asset in `D` as well.

Previously, each `WorkspaceBaseline` eagerly serialized all visible overlay and
notified-deletion lists and wrote a full overlay blob on disk, and every
non-reused workspace lease transmitted that entire snapshot on `reset_resolver`.
Rust `build_batch` and asset RPC handling continue to use the full `(O, D)` of
the lease baseline, while the `reset_resolver` transfer to each workspace
worker now carries a per-worker delta reconstructing `(O, N)` directly from that
worker's last acknowledged baseline `A` to the lease baseline `B`.

### Delta semantics and overlay blob transport

Comparing the worker's last acknowledged `(O, N)` (`A`) to the target lease's
`(O, N)` (`B`) via a linear merge of the sorted maps/sets yields three mutually
exclusive operations, partitioned into source and cache lists:

- **put** (`updated_sources` / `updated_cache`): an asset in `B.O` whose bytes
  or source/cache location differ from `A.O`, or that was absent or a notified
  deletion in `A`. Comparison checks `Arc::ptr_eq` first and falls back to
  length and byte comparison so re-allocated identical content is not resent.
  Zero-length byte payloads are real values and are transmitted as `put`.
- **delete** (`deleted_sources` / `deleted_cache`): an asset in `B.N` that was
  not already a notified deletion in `A.N` with the same source/cache location.
  Deletions carry no payload bytes.
- **release** (`released_sources` / `released_cache`): an asset present in
  `A.O` or `A.N` that is in neither `B.O` nor `B.N`. A release drops the
  reset-owned override or deletion notice; it is not an assertion that a file
  reappeared on disk. Readability continues to be governed by the lease's
  `blocked_assets` guard and Rust's asset RPC view (`O`, `D`). Because a
  release does not establish whether an asset is now present or absent on disk,
  the Dart worker conservatively performs a clean resolver rebuild when a reset
  contains any release.
- Assets present only in `D \ N` are never transmitted in `reset_resolver`;
  existing `deleted_notify` filtering is preserved.

When the `put` set is non-empty, Rust writes a new immutable `OverlayBlob`
containing only the `put` entries, holding file ownership until the reset RPC
completes (or fails) and unlinking it afterward. Workers resetting through
the same `(base, target)` transition share one blob, since the transition
determines the `put` set; the shared file is unlinked when the last reset
using it finishes. On the workspace path, the
worker enforces exact key equality (`index.keys == put.keys`) in addition to
contiguous bounds and exact file length. When the `put` set is empty, Rust does
not create a blob file and instead sends an explicit empty descriptor
(`{"path": null, "length": 0, "index": {}}`) rather than `null`, preserving
`overlay_blob: null` exclusively for the single-package pool's in-memory path.

### Baseline identity, epochs, skip, and ACK bookkeeping

Each `WorkspaceBaseline` receives a unique process-wide logical identifier
(`>= 1`). Baseline id `0` denotes the empty `(O, N)` state at the start of an
epoch. Identifiers identify logical states only; consecutive resets need not
have adjacent or monotonic identifiers.

Each worker connection maintains a reset `epoch` that increments on every
successful `initialize` and `set_package` handshake (starting at `1` on the
first `initialize`). Immediately after either handshake, the worker's
acknowledged baseline is the empty state (`base = 0`). Switching packages
(`A -> B -> A`) therefore never resurrects an earlier epoch's baseline.

Per-worker tracking in `rust/src/worker/workspace.rs` replaces the previous
`Weak<WorkspaceBaseline>` with a strong `Arc<WorkspaceBaseline>` of the last
baseline the worker acknowledged:

- **Reuse**: skips sending `reset_resolver` only when the lease baseline is the
  same `Arc` as the acknowledged baseline (or on an initial empty baseline
  immediately after `initialize`/`set_package`).
- **Skip** (post-process-only leases): leaves the acknowledged `Arc` unchanged
  so the next normal lease computes `diff(acked, lease)` directly across any
  number of skipped intermediate baselines.
- **ACK advancement**: the acknowledged `Arc` advances only after
  `reset_resolver` returns a valid acknowledgement echoing `id`, `epoch`, and
  `target`. The worker sends that acknowledgement after validating the frame
  and blob and updating action-visible state. On the pending incremental
  path, Analyzer application is deferred until resolver use and is not
  awaited; a reset carrying a release instead completes its clean restart
  before the acknowledgement, so acknowledgement latency includes that
  restart.
- **Retire on mismatch**: on any transport error, disconnect, protocol error,
  or echoed `epoch`/`target` mismatch, the acknowledged baseline does not
  advance, the worker process is retired immediately (never reused with an
  uncertain base), and the build fails through the existing unpublished error
  path. There is no full-resend recovery protocol on a live mismatched worker.

### Protocol capability and scope

The Dart worker advertises `workspace-reset-delta-v1` during `initialized`.
Rust requires this capability on the workspace path and rejects workers lacking
it at initialization time without falling back to full-snapshot resets. The
single-package pool path (`WorkerPool`) is unchanged and continues to use the
full-snapshot `reset_resolver` contract. Asset-id interning
(`asset-id-interning-v1`), when active, applies to `released_sources` and
`released_cache` in the same way as the existing source/cache lists. The
existing `incremental` boolean retains its Analyzer-mode meaning and is not
repurposed to select transfer format.

### Staged rollout: transfer delta first, Dart-side delta processing deferred

This decision adopts a two-stage rollout and implements transfer delta
(stage 1) together with per-reset measurement aggregates (stage 0) first:

- **Measurement counters**: Rust pool metrics record per-reset workspace
  aggregates comparing full-equivalent target totals (`|O|`, `|N|`, overlay
  bytes) against actual delta transfer counts (`put`, `delete`, `release`),
  blob payload bytes written, and blob files created.
- **Stage 1 (implemented)**: `WorkerResetState` maintains a received-baseline
  ledger distinct from `producedOutputs`, retaining pristine `Uint8List` buffers
  across resets and handing defensive copies to builder-visible
  `producedOutputs`. On each delta reset, the worker validates `epoch`, `base`,
  disjoint operation sets, and blob completeness before mutating any state,
  updates the ledger, reconstructs the full `(O, N)` view in memory from the
  ledger, and feeds the existing `runResetResolver` pipeline (cache
  invalidation, `producedOutputs` synchronization, filesystem generation
  refresh, pending coalescing, directive diffing, unknown-key tracking, and
  poison/clean recovery) unchanged. Empty deltas still execute the reset
  boundary.
- **Stage 2 (deferred)**: driving Dart-side cache invalidation, pending reset
  coalescing, unknown-key handling, and Analyzer `BuildInputs` directly from
  changed keys is intentionally deferred to a follow-up change after measuring
  stage 1 transfer savings and Analyzer fixed costs on real workspaces.

## Evidence and validation

- Rust unit tests verify `apply(diff(A, B), A) == B` over `(O, N)` across
  source and cache entries, identical `Arc`, distinct `Arc` with equal bytes,
  changed bytes, zero-length values, delete, delete-to-recreate, put-to-delete,
  release, un-notified `D \ N` exclusions (retained in `D` for `build_batch`),
  and reversed baseline pairs (`target.id < base.id`), as well as metric
  aggregation.
- Rust fake-worker frame tests verify capability rejection, first reset from
  empty, `Reuse` on identical `Arc`, multi-skip direct `diff(A, D)`, empty-put
  null-path descriptors with no blob file, different workers transitioning from
  distinct bases to the same target, `set_package` and re-`initialize` epoch
  resets (including `A -> B -> A`), asset-id interning on/off, blob index/byte
  exactness and cleanup, and failure injection (wrong epoch/target echo,
  malformed ACK, error reply, disconnect) retiring the worker without advancing
  the base.
- Dart unit and real-worker tests verify protocol decoding, `readOverlayBlob`
  completeness and empty-descriptor handling, stage-1 full-vs-delta state
  equivalence (including local `producedOutputs` interplay and empty deltas),
  release clean rebuilds, rejection of epoch/base/overlap/blob faults without
  state mutation, ledger clearing across `initialize` and `set_package`, and
  unchanged behavior on existing worker reset tests.
