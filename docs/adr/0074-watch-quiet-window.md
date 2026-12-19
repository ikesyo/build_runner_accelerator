# ADR 0074 — Shorten the default wait after a single Dart edit

- Status: Proposed
- Extends [ADR 0037](0037-resident-watch-graph.md)

## Decision

After a relevant watch event, wait 15 ms for more events when the burst
contains exactly one distinct Dart path. Recompute the wait on each relevant
event. Use the existing 200 ms default for multiple paths, other files and
empty path sets. An explicit `--interval-ms` always wins, including 200.

## Consequences

The previous default added 200 ms before planning even a single edit.
A second path arriving after the shorter wait can now cause a second
build. This trades more builds during slow bursts for lower latency on
isolated saves. Keep the existing event filters, absolute deadline, preflight
scan and transactional publication. Events arriving during a build remain
queued for the next cycle.
