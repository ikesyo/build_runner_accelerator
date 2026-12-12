# ADR 0061: Two-stage API cutoff for generated parts

- Status: Accepted
- Date: 2026-12-01
- Extends: ADRs 0043 and 0056

## Decision

On an unfiltered single-package normal build, the planner may defer an opted-in terminal action when every resolver root has equal old and tentative-new effective signatures conditional solely on named earlier eager producers preserving named output digests. Before selecting the consumer’s configured builder, execution verifies each obligation against successful owner-attributed output in the current transaction. Complete evidence permits reuse of the previous action. Missing or different output schedules the action through normal execution. Independent invalidation causes retain their ordinary effects. Conditional evidence lasts for one execution pass and is never persisted.

Preflight uses the effective-signature fold from ADR 0056. A generated
asset with a unique, earlier eager normal producer can enter a conditional
proof when the producer’s successful recorded output agrees with both
snapshots. If the asset lacks a bound fingerprint, preflight queries its
committed bytes by digest and requires the returned direct edges to match
the recorded edges. The fingerprint can serve in both folds under the
byte-identity obligation. Both closures must have complete evidence, and a
refreshed closure with an unclassified dependency fails the proof.

Deferral is limited to actions with static outputs and no downstream
consumers among planned actions. The check covers recorded and declared
outputs, planned primary inputs, direct and resolver reads, reverse
resolver dependencies, and phase-visible glob reads. Optional,
post-process, and skipped consumers count. Shared-library contributions
are ineligible. A deferred action’s primary input, outputs, and both
resolver closures must avoid all planned assembled parts and owner input
assets, including generated owner inputs. Obligated assets must avoid the
same set, and the producer’s action key must identify an action outside
all planned shared-library contributions and ownership.

The resolver channel for an exact obligated producer/output pair is
held until the consumer’s builder slot, after shared-part refresh. A
fallback masks previous outputs before normal action selection. Every
pending action must be resolved before shared-library finalization. When
finalization edits a directive, replay explicitly seeds all first-pass
boundary waivers before dirty expansion. Every replay uses content-keyed
scheduling and the original set of waived action keys.

A consumption cycle defeats the recursive byte-stability proof that
a producer stays idle (an independently computed conservative
schedule can still prove a whole cycle idle; see ADR 0056), but
does not by itself disqualify an obligation for a published output.
When the obligated asset is positively recorded in the source tree,
has exactly one recorded owner matching the planned producer, and its
recorded, current, and output digests agree, the producer may carry
an obligation that settlement verifies against its actual staged
output in this pass. A cycle member recorded in the build cache, or
without that recorded evidence, keeps blocking. This admits outputs
assembled by a single ordinary producer, such as a combining
builder's published part, whose contributors resolve the library
they generate for. Shared-library contributions under ADR 0043 stay
ineligible: their bytes are assembled per phase, so no single staged
output can witness them.

Every conditional generated asset in the candidates' recorded closure
without a bound fingerprint receives a baseline query over its committed
bytes whenever preflight runs, regardless of whether any candidate
qualifies for deferral. A deferrable candidate's obligation set covers
every conditional asset reachable from any of its resolver roots; all
phase and shared-library disqualifiers apply across that full set, so
every conditional unit entering the candidate's fold is backed by a
settlement obligation.

## Accepted limitation

If staged bytes change, the consumer runs even when the generated API
would still match. The fingerprint query reads committed bytes. Comparing
changed generated signatures would require a query that reads the
transaction’s phase-visible overlay and refreshes the dependency edges
from those bytes.

## Validation

The generated-part harness compares cutoff-on output with cutoff-off and
stock behavior for identical bytes, changed API, changed method bodies,
and shared-library refresh and directive replay.
