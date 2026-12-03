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
successful `initialize` and non-preserving `set_package` handshake (starting at
`1` on the first `initialize`). Immediately after either handshake, the
worker's acknowledged baseline is the empty state (`base = 0`). Switching
packages (`A -> B -> A`) therefore never resurrects an earlier epoch's
baseline. ([ADR 0062](0062-workspace-package-switch-state.md) extends
`set_package` with optional `package-switch-preserve-state-v1` so healthy
same-build workspace switches may retain the active epoch and acknowledged
baseline.)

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

### Workspace delta transfer and processing

Rust pool metrics compare full-equivalent target totals (`|O|`, `|N|` and
overlay bytes) with actual operation counts, blob bytes and files created.

Stage 1 implemented delta transfer and the received-baseline ledger. The
worker validates the epoch, base, disjoint operations and complete blob before
changing state. It retains pristine ledger bytes and publishes defensive
copies to the builder filesystem.

Stage 2 implements delta-only processing. The shared reset pipeline receives
puts, deletes and local repairs. Pending changes coalesce across receipts and
supply the Analyzer's updated and deleted sources, including cache-tree assets.
An empty incremental receipt still refreshes the filesystem generation and
creates or coalesces pending work. Applying an empty window restarts the Analyzer.

Release ownership is decided before repair. A local replacement survives an
immediate release. Among surviving overlay entries, a missing or replaced
published object requires a repair. At the reset boundary the worker also
replaces any identical published object exposed through the current
generation's filesystem (builder or dependency reads). Even when its bytes
match the ledger, a retained reference can mutate them later, and its memoized
string or digest can reflect a temporary mutation. Locally recreated tombstones
re-enter the deletion path. Repairs use normal invalidation, publication and
pending merge ordering.

Clean receipts mark Dart directive keys across target `O ∪ N`, all releases
and discarded pending changes. Enumerating those keys preserves conservative
graph invalidation without copying their contents or expanding Analyzer inputs.
Keys marked during a failed apply remain unknown through clean recovery.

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
- The real 80-package workspace measurement was unavailable for stage 2.
  The proxy evidence is a 40-asset synthetic baseline followed by a one-key
  change, with the pending set and Analyzer inputs checked at apply.
  `BRA_RESET_TRACE` reports `delta_prepare_us` and updated/deleted counts
  for deferred incremental receipts. The end-to-end timing impact on the real
  workspace remains unmeasured.

### Deferred directive baselines

At apply, a deferred reset compares the final or superseded update against the
worker's committed directives, reading the on-disk baseline on a cache miss.
Within one build and package epoch, receipt and apply assume the same on-disk
state because `output_commit` publishes generated outputs after execution
finishes. A pending reset that nothing applies is discarded when the next
build starts, so apply never observes post-publication state. A concurrent
external source edit during the pending window can make
apply observe the newer version. Receipt-time capture could retain the older
version across the same edit.
