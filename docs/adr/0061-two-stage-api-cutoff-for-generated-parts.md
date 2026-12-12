# ADR 0061: Two-stage API cutoff for generated parts

- Status: Accepted
- Date: 2026-12-01
- Extends: ADRs 0043 and 0056

## Decision

In unfiltered normal builds an opted-in terminal action may defer when
all resolver roots have equal old and tentative new signatures, conditional
on named eager producers preserving named output digests. Independent
invalidation causes still apply. Conditional proofs last for one pass.

The producer must run in an earlier phase, an earlier configured slot
of the same phase, or the consumer's own slot. Later slots are ineligible
because moving an activated consumer past its slot could change its
resolver view. Workspace scheduling orders distinct obligated slots even
when they could otherwise overlap. Within a slot, dirty actions finish
first. Settlement then runs activated consumers in a second wave with the
same phase visibility and resolver baseline. Deferred leaves cannot supply
another consumer's obligations, and self-obligations are excluded.

Settlement requires a successful owner-attributed output with the recorded
digest. An idle eager owner also qualifies when the transaction shows its
recorded output was never masked, replaced or deleted. Missing evidence
or changed bytes activate the consumer.

Preflight uses the effective-signature fold from ADR 0056. A generated
asset with a unique eager normal producer can enter a conditional
proof when the producer’s successful recorded output agrees with both
snapshots. If the asset lacks a bound fingerprint, preflight queries its
committed bytes by digest. A verified answer fills absent or empty direct
edges in both folds. Nonempty conflicting records reject the answer.
The expanded closure must have bound fingerprints and every reachable
conditional asset must already be obligated. The same edge rule applies
to proven idle baselines and to unbound sources in the recorded closure
that exist unchanged in both snapshots outside the union of recorded
and currently declared outputs. This source query excludes external
packages covered by [ADR 0056](0056-api-signature-early-cutoff.md).
For queried sources, the verified bytes
represent both snapshots and no producer can replace them, so no
obligation is needed. Successful builds retain learned edges for
unchanged bytes alongside the fingerprint evidence. Both closures must have complete evidence, and a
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
