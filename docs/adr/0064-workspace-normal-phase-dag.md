# ADR 0064: Experimental normal-phase DAG scheduling for workspace builds

- Status: Accepted
- Date: 2026-12-04
- Extends: ADRs 0046, 0062 and 0063

## Decision

Default `build --workspace` scheduling keeps the global normal-phase barriers
from [ADR 0046](0046-workspace-action-scheduler.md). Opting into
`BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG=1` enables
experimental cross-phase DAG scheduling for unfiltered native Pub workspace
builds within the existing supported workspace subset
([ADR 0045](0045-pub-workspace-builds.md)).

Under the gate, all normal phases form one dependency-ready scheduling group.
Both across and within normal phases, the controller preserves configured
execution order for applications connected by transitive `package_dependencies`
or `target_dependencies`, applications in the same package, strongly connected
component (SCC) peers, or whenever complete dependency evidence is missing.
Independent packages can therefore enter later normal phases as soon as their
own predecessors complete.

For two-stage API cutoff ([ADR 0063](0063-workspace-two-stage-api-cutoff.md)),
explicit readiness edges from producer applications to deferred consumer
applications precede obligation checks. Once a deferred consumer becomes ready,
the controller compares each obligated digest against successful recorded
producer outputs in `PendingTransaction`, reusing committed outputs when all
digests match and retaining activation/fallback when any obligated output is
missing or changed.

Full completion of all normal applications precedes any post-process
application. Post-process groups retain their existing phase guards, cleanup
deletions, and primary-existence checks against the latest transaction.

Scheduling runs on the bounded `--jobs` deferred worker pool with package
affinity and same-build worker state preservation
([ADR 0062](0062-workspace-package-switch-state.md)). Within the participation
and package-affinity buckets, the scheduler prioritizes unstarted applications
by immediate successor count and earlier phase before remaining work as a
tie-break.

Each application captures an immutable phase-visible source/cache overlay and
logical-deletion baseline when it first receives work, keeping its immutable
native phase guard on every batch to block later-phase outputs from
earlier-phase readers. Applications share a cached baseline only when their
phase, phase-visible overlay, and logical-deletion set match. Only the central
controller records complete, validated normal results into `PendingTransaction`
before releasing successors. Failure stops admission and joins active workers,
while output and graph publication with undo recovery occur only after all
actions succeed.

Because explicit asset references, resolver lookups, and globs can refer to
generated assets beyond declared package relationships, the controller tracks
planned outputs of active normal applications alongside monotonic completion
markers. When a later-phase consumer captures its baseline while a strictly
earlier normal phase is still unfinished, any successful observation (explicit
read, transitive resolver read or entrypoint, or glob match) of a planned
output from an unfinished earlier producer fails the gated build without
publication. The same workspace can succeed in one run and fail in another
because worker timing determines whether the producer completes before the
consumer captures its baseline. Complete target or package dependency evidence,
or disabling the experimental gate, restores established ordering for such
references.

## Validation and limits

Validate scheduling correctness and two-stage API cutoff behavior with
`scripts/correctness_workspace_scheduler.sh` and
`scripts/correctness_workspace_api_cutoff.sh`.

Under the gate, measure `workspace_normal_barrier_idle_slot_us` during
completion waits while unfinished normal applications span phases, alongside
wall time under matched SDK and cache conditions. Stock `build_runner` serves
as an untimed byte-identity reference only, and real-project workspace
performance remains unvalidated.
