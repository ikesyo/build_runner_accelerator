# ADR 0078: Demand-gated workspace pool expansion and Resolver participation cap

- Status: Accepted
- Extends: ADRs 0046, 0073 and 0076

## Context

ADR 0073 adopted demand-based streaming expansion for single-package
dispatch and explicitly left workspace dispatch unchanged. Workspace
dispatch assigned leases to every idle slot immediately, so a small diff
started up to `--jobs` worker processes; it had no Resolver participation
limit, so every slot could join one application and duplicate per-worker
analysis warm-up; and batch-size learning restarted per application, so
lightweight post-process builders re-probed in every package.

## Decision

Workspace dispatch adopts the same expansion policy family, adapted to
its application/phase scheduler:

- Slot activation is demand-gated. Parked or preflight workers are
  active and take leases first; additional slots activate only when
  ready normal work, unstaffed ready applications, or a large
  post-process backlog justify another process. Activation is monotonic
  within a dispatch and never retires workers.
  `BUILD_RUNNER_ACCELERATOR_POOL_PROBE=0` (or `off`/`false`/`none`)
  restores eager activation, as in single-package dispatch.
- Normal applications have a Resolver participation cap of
  `max(ceil(jobs / 2), 2)` concurrent leases when the shared analysis
  cache is enabled, mirroring the single-package default.
  `BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP` overrides it; `0` lifts the
  cap. Post-process applications are uncapped, and the
  shared-cache-disabled path is unchanged.
- Post-process batch-size estimates carry across applications of the
  same builder within one dispatch. The first lease of a seeded
  application is bounded until that application supplies its own timed
  observation. Normal builders keep per-application learning.
- Worker failure is authoritative at join: a panic or worker-side error
  fails the dispatch even if the controller never consumed its event,
  and every worker thread is joined before results are accepted.

Asynchronous pre-start with a startup handshake was not adopted:
spawning alone does not establish Dart initialization readiness, and
demand-gated lazy startup plus resident-first assignment already keeps
parked workers from waiting behind unstarted slots. Revisit only if
measurement shows material startup stalls.

## Consequences

[Measurements](../benchmarks/process-pool.md) on a 78-package synthetic
workspace (jobs=4) show the participation cap is the largest effect:
clean, one-file, and broad builds improve in wall time, CPU, and peak
RSS, because extra participants mostly duplicate analysis warm-up.
Demand gating reduces worker starts and RSS on small diffs without
regressing clean builds. Generated outputs remain byte-identical;
scheduling order may change, output contents may not.
