# ADR 0058: Lightweight package switches on resident workers

- Status: Accepted
- Date: 2026-11-29
- Extends: ADRs 0003, 0045, 0046, 0051, 0053 and 0054

## Decision

A resident worker serves one root package at a time. Switching packages used
to repeat the full `initialize` handshake, which resets connection-scoped
transport state on both endpoints: the asset-id dictionary is rebuilt from
empty, every staged asset digest is resent, and the cached batch visibility
hint is dropped. In workspace dispatch and in multi-package pool builds,
package switches are frequent and the transport rebuild can cost more than
the switch itself.

Workers optionally advertise `set-package-v1` during `initialized`. After a
successful initial `initialize`, the frontend may send `set_package` with the
new root package instead of `initialize`. The worker rebuilds its per-build
state at the same boundary as `initialize` — resources are disposed, the
resolver is replaced, read and visibility caches are cleared, produced
outputs and per-build ledgers are dropped, and a clean build is started for
the new package — while preserving:

- the asset-id dictionary on both endpoints,
- the frontend asset digests already delivered on the connection (with any
  unsent digest delta synchronized on `set_package`),
- the cached batch `blocked_assets` list (still revalidated per batch),
- the initialized `phase_count`, `input_restrictions`, and
  `retained_output_guard`.

The worker replies `package_set` with the request id and package; the
frontend validates all three fields. A failed or mismatched switch is
terminal for that connection: the frontend never layers an `initialize` over
a half-applied switch. Workspace dispatch fails the lease; the pool retires
the affected workers so no mixed-package worker can serve a later build.

The pool uses the lightweight switch only when the new initialization
signature differs from the current one in the package alone. Any other
signature change (root, configuration digest, phase count, optional-builder
requirement, API cutoff set, retained-output guard) keeps the existing
process restart, as does a worker that does not advertise the capability.
Resolver-usage hints are cleared on a lightweight switch exactly as on a
restart. Session settings that a switch preserves are fixed for the lifetime
of a workspace dispatch, and a pool worker's first lease in a new dispatch
always starts from `initialize`.

Analyzer state is not retained across a switch in this decision: the
resolver and its library-cycle graph are rebuilt as under `initialize`, and
the first resolver use after a switch pays the usual lazy driver creation.
Retaining the driver while discarding the graph is a separate decision that
requires its own evidence (subsequently adopted in
[ADR 0059](0059-analyzer-driver-reuse-on-package-switch.md), and extended to
same-build workspace state preservation in
[ADR 0062](0062-workspace-package-switch-state.md)).

Switches are counted separately from initializations in the pool metrics
(`worker_package_switches_total`, `worker_package_switch_us`) so the avoided
transport rebuild can be measured independently of the remaining switch
cost.

## Evidence and validation

Regression checks cover the workspace lease sequence with and without the
capability (frame-level assertions that the second package is entered via
`set_package` or `initialize` respectively), pool signature comparison, a
pool switch that succeeds without restarting the worker process, recovery
after a rejected switch, and protocol decoding of malformed `set_package`
messages. Existing stock comparisons exercise workspace reassignment, watch,
and multi-package builds end to end.
