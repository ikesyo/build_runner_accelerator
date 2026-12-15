# ADR 0071: Experimental demand-based process pool expansion

- Status: Experimental
- Extends: ADRs 0005, 0033, 0046 and 0049

## Context

Single-package execution can start and initialize more processes than will
receive a lease. Capping Resolver participation addresses duplicated analysis
but leaves this startup cost intact. A subsequent inexpensive post-process
phase can trigger the same expansion even when earlier phases avoided it.

## Decision

Keep the released scheduling defaults. Allow experiments to bound growth
by ready actions, by the existing participation limit, or by a timed first
lease on the sole resident. These controls are internal. Keep the configured
jobs ceiling and the existing participant limit on every dispatch. A growth
target below the resident count never retires workers. Only normal actions
can supply Resolver hints. A homogeneous post-process batch can independently
sample execution time.

The first lease executes an actual request once, in the original phase.
Return its result in order with the remainder. Publish nothing at this
boundary. On expansion or dispatch failure discard pending dependency edges.
Leave filtered demand, optional recursion, workspace dispatch, and the
shared-cache disabled serial path unchanged. No new persistent history is
needed. Watch retains its existing workers and phase resets.

## Consequences

[Measurements and reproduction](../benchmarks/process-pool/README.md)
show that grain alone can meet the small JSON targets and still hurt CPU-heavy
builders. A first lease helps distinguish these workloads but is sensitive
to initialization and input skew. Keep it opt-in until representative
multicore workloads, watch histories and incremental tails support promotion.
