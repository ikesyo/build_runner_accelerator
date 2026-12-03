# ADR 0062: Same-build workspace worker state preservation on package switches

- Status: Accepted
- Date: 2026-12-03
- Extends: ADRs 0046, 0058, 0059 and 0060

## Decision

Under ADRs 0058–0060, `set_package` preserved connection transport state and a
healthy Analyzer driver, but still discarded build-scoped worker state,
advanced the workspace delta epoch, and reset the baseline to empty, forcing
the next lease in the target package to resynchronize from scratch.

Workspace dispatch is scoped to a single build: it uses fresh workers and joins
them all before output publication commits anything to disk. Every package
switch within one dispatch observes the same build snapshot and pre-commit
filesystem, so preserved build-scoped worker state stays within a single build
and before any commit boundary.

Workers therefore advertise optional `package-switch-preserve-state-v1`. Only
same-build workspace dispatch requests preserved switches. Ordinary pool
switches and workers without the capability keep the full ADR 0058/0059
per-build reset. Wire framing, capability negotiation, and ACK validation are
specified in [protocol v1](../../protocol/v1.md).

On a healthy preserved switch, the worker updates package roles in place and
retains its build-scoped analysis, cache, overlay, fingerprint, and
delta-baseline state along with the live filesystem listener, while still
disposing resources and clearing builder instances, per-package visible-asset
glob caches, and batch resolver entrypoints. Input restrictions, phase
visibility guards, and per-action IO isolation remain request-local. Both
endpoints keep the active reset epoch and acknowledged baseline, allowing
identical target baselines to be reused without a reset, changed baselines to
diff directly against the previous acknowledgement, and post-process-only
leases to keep skip behavior.

If the worker's resolver is poisoned, it falls back to the full per-build
reset, replacing the poisoned resolver, advancing to a new epoch with an empty
baseline, and acknowledging `preserve_state: false` so the frontend advances
its epoch and clears its acknowledged baseline. An uninitialized runtime
rejects `set_package` with an error. Any error or malformed acknowledgement
fails the switch and retires the worker.
