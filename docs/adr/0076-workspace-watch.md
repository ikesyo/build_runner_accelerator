# ADR 0076: Watch a fixed Pub workspace

- Status: Accepted
- Extends: ADRs 0037, 0040, 0045 and 0046

## Decision

Enable `watch --workspace` for the same builders and source sets as unfiltered
workspace builds. Keep every output package locked for the session. At the start
of each cycle, before manifest preparation, rediscover the workspace and compare
output package names and roots with the locked set. A membership change during
a running cycle is detected at the start of the next cycle. If the set differs,
stop before that cycle runs actions. Reset workspace state before restarting
with the new membership.

Dependency changes can refresh subscriptions without changing membership.
If the resolved dependency set changes the configured asset sources, the
existing topology check may still require a restart. Builder application and
output topology changes also stop watch before publication.

Use the deferred worker pool so workspace dispatch can park and reuse workers
between cycles. Keep the worker artifact pinned for the pool lifetime.

Classify events by the deepest package root. Watch the selected root named
config and the default root `build.yaml` because the catalog loads default
builder definitions separately. Also watch member and builder package
`build.yaml` files, package pubspecs and Pub resolution metadata. A root-level
`<package>.build.yaml` override replaces the entire config for a known package.
Unknown-package overrides and unselected `build.<key>.yaml` files are not
configuration events. Overrides inside members are not configuration inputs
either, but can still trigger a cycle as ordinary sources.

Use the committed graph to identify source outputs in each output package,
including post-process outputs. An ordinary source can share a generated
suffix in another package or fall outside a builder's `generate_for` scope.
Edits to those sources must still trigger a cycle.

## Consequences

Two differences from stock build_runner 2.16.2 are intentional. Builder failure
leaves the entire previous publication intact and watch continues. Hand edits
to generated outputs in any output package wait for a later build to reconcile
them. Deleting or renaming away a live generated output triggers a rebuild.
When a cycle itself removes a generated output, the queued deletion event can
start one extra no-op cycle, because the committed ownership entry is already
gone; suffix-based filtering would suppress legitimate sources instead.

Run `WORKSPACE_CASE_GROUP=watch bash scripts/correctness_workspace.sh` for the
native lifecycle with a named config and an invoking-package define.
