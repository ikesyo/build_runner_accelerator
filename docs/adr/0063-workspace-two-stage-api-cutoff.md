# ADR 0063: Two-stage API cutoff in workspace builds

- Status: Accepted
- Date: 2026-12-04
- Extends: ADRs 0046 and 0061

## Decision

Extend the two-stage API cutoff from [ADR 0061](0061-two-stage-api-cutoff-for-generated-parts.md)
to unfiltered native Pub workspace builds (`build --workspace`) scheduled under
[ADR 0046](0046-workspace-action-scheduler.md).

The existing conditional proof rules from ADR 0061 apply: preflight uses the
same effective-signature fold, requires complete evidence across both closures,
limits deferral to eligible leaf consumers with static outputs and zero
downstream consumers among planned actions, and keeps conditional evidence in
memory for a single execution pass.

In workspace execution, the central controller resolves pending leaf consumers
when their configured application becomes ready, after earlier normal phases
and any preceding related applications have completed. Each obligation is
checked against successful transaction-owned output digests recorded in the
current `PendingTransaction`. When every obligated output digest equals the
recorded digest, the controller reuses the committed action and output. When
any obligated output is missing or has a different digest, the controller masks
the consumer's prior outputs and schedules it through normal execution.

The controller settles every pending obligation before publishing outputs and
the workspace graph. Phase barriers and the phase-visible overlay control
access to staged results. Publication and undo recovery use the all-success
transaction.

The published-output obligation for producers on a consumption cycle and
the baseline rescue for stable generated assets (ADR 0061 and ADR 0056)
apply unchanged in workspace builds; the controller settles them against
the central transaction after the obligated producer's application
completes.

In workspace execution, the read-only preflight worker hands off into one
workspace dispatch slot within the configured `--jobs` worker budget. Other
multi-package preflight paths initialize in the first candidate action's
package and may reinitialize during execution. Workspaces with pending legacy
modified-output retention skip workspace preflight and use content-keyed
invalidation.

Eligible builds use the Pub workspace subset from
[ADR 0045](0045-pub-workspace-builds.md). The scheduler uses configured phase
and package edges. Workers use [protocol v1](../../protocol/v1.md), and the
frontend persists the results in the workspace graph.

## Validation

Validate workspace two-stage API cutoff behavior with
`bash scripts/correctness_workspace_api_cutoff.sh`.
