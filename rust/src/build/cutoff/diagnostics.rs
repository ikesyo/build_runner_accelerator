use super::gate::GateDecision;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Per-builder counters behind the cutoff metrics output
/// (`BUILD_RUNNER_ACCELERATOR_METRICS=1`). They explain why an
/// opt-in did or did not pay off: how [`super::assess`] filtered the
/// opted-in actions, and how [`super::evaluate`] decided each candidate.
/// Counting never changes a decision.
#[derive(Debug, Default)]
pub(in crate::build) struct CutoffDiagnostics {
    /// Counting costs a map entry per opted-in action, so it only
    /// runs when the metrics output is on; `prepare_cutoff` sets
    /// this from the same flag that gates printing.
    pub(in crate::build) enabled: bool,
    pub(in crate::build) assess: BTreeMap<String, AssessCounts>,
    pub(in crate::build) evaluate: BTreeMap<String, EvaluateCounts>,
    /// Breakdown of recorded-closure units that lacked a bound
    /// fingerprint during evaluation. Populated only when metrics
    /// are enabled and [`super::evaluate`] actually runs, so a
    /// skipped preflight does not print a misleading zero line.
    pub(in crate::build) missing_evidence: Option<MissingEvidenceCounts>,
    /// Per-builder decomposition of `generated_asset` exclusions by
    /// deferral eligibility and blocking reason. Empty when metrics
    /// are disabled.
    pub(in crate::build) generated_blocker_reasons: BTreeMap<ReasonKey, ReasonCounts>,
    /// Per-builder anonymized blocker asset groups across all
    /// `generated_asset` candidates. Empty when metrics are disabled.
    pub(in crate::build) generated_blocker_assets: BTreeMap<BlockerGroupKey, BlockerGroupCounts>,
    /// Per-builder cross-tab of deferral eligibility against final
    /// evaluate outcome. Empty when metrics are disabled.
    pub(in crate::build) generated_blocker_cross: BTreeMap<CrossKey, usize>,
    pub(in crate::build) changed_units: usize,
    pub(in crate::build) generated_assets: usize,
    pub(in crate::build) query_units: usize,
    pub(in crate::build) baseline_units: usize,
    /// Set when assess proved every candidate blocked from the
    /// recorded graph alone, so `prepare_cutoff` prints the
    /// evaluate counters even though no preflight ran.
    pub(in crate::build) preflight_skipped: bool,
    /// Outcome of the structural pre-gate in [`super::assess_scheduled`],
    /// recorded whenever assessment reaches the gate (independent of
    /// `enabled`).
    pub(in crate::build) cost_gate: Option<GateDecision>,
    /// Aggregate totals maintained regardless of `enabled` so the
    /// user-facing blocked notice does not pay for per-builder maps.
    pub(in crate::build) total_candidates: usize,
    pub(in crate::build) total_generated_blocked: usize,
    pub(in crate::build) total_waived: usize,
}

#[derive(Debug, Default)]
pub(in crate::build) struct AssessCounts {
    pub(in crate::build) candidates: usize,
    pub(in crate::build) potentially_deferrable: usize,
    pub(in crate::build) non_leaf: usize,
    pub(in crate::build) no_recorded_action: usize,
    pub(in crate::build) ast_or_content_read: usize,
    pub(in crate::build) own_input_or_direct_read_changed: usize,
    pub(in crate::build) no_resolver_observation: usize,
    pub(in crate::build) not_reached_by_change: usize,
    pub(in crate::build) no_roots: usize,
    /// Candidates dropped before evaluation because no unit in
    /// their changed closures could be queried: a generated unit
    /// changed, or the changed units are absent from the current
    /// snapshot. Split by which of the two applies.
    pub(in crate::build) no_query_generated_asset: usize,
    pub(in crate::build) no_query_deleted_or_appeared: usize,
}

#[derive(Debug, Default)]
pub(in crate::build) struct EvaluateCounts {
    /// The signature proof passed. Dirty planning can still run
    /// the action for reasons outside the resolver observations
    /// (a changed glob, a missing output), so this counts proven
    /// unchanged signatures, not final skips.
    pub(in crate::build) signature_unchanged: usize,
    pub(in crate::build) deferred: usize,
    pub(in crate::build) generated_asset: usize,
    pub(in crate::build) deleted_or_appeared: usize,
    pub(in crate::build) unanswered_unit: usize,
    pub(in crate::build) missing_evidence: usize,
    pub(in crate::build) signature_changed: usize,
}

/// Breakdown of recorded-closure units without a bound fingerprint
/// during [`super::evaluate`], collected only when metrics are
/// enabled to explain why candidates fall into `missing_evidence`.
/// Missing units classify as generated assets first, then units
/// absent from the previous snapshot (external packages), then
/// everything else.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::build) struct MissingEvidenceCounts {
    pub(in crate::build) closure_units: usize,
    pub(in crate::build) external_units: usize,
    pub(in crate::build) missing_units: usize,
    pub(in crate::build) missing_generated_units: usize,
    pub(in crate::build) missing_external_units: usize,
    pub(in crate::build) missing_other_units: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::build) enum EvaluateOutcome {
    SignatureUnchanged,
    Deferred,
    GeneratedAsset,
    DeletedOrAppeared,
    UnansweredUnit,
    MissingEvidence,
    SignatureChanged,
}

impl EvaluateOutcome {
    pub(in crate::build) fn as_str(self) -> &'static str {
        match self {
            Self::SignatureUnchanged => "signature_unchanged",
            Self::Deferred => "deferred",
            Self::GeneratedAsset => "generated_asset",
            Self::DeletedOrAppeared => "deleted_or_appeared",
            Self::UnansweredUnit => "unanswered_unit",
            Self::MissingEvidence => "missing_evidence",
            Self::SignatureChanged => "signature_changed",
        }
    }
}

/// Reason a candidate was attributed to `generated_asset`.
///
/// Variant order defines primary priority order: assessment reasons
/// first (inherited `blocked_generated`), then evaluate main-check
/// reasons (old before new within each class), then
/// `evaluate_obligation_uncovered` (only checked after the main check
/// and folds pass; never fabricated for main-check-blocked candidates).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::build) enum GeneratedBlockerReason {
    AssessmentBlockedUnstable,
    AssessmentConditionalNotDeferred,
    EvaluateGeneratedUnstableOld,
    EvaluateGeneratedUnstableNew,
    EvaluateGeneratedUnclassifiedOld,
    EvaluateGeneratedUnclassifiedNew,
    EvaluateConditionalOld,
    EvaluateConditionalNew,
    EvaluateSharedOld,
    EvaluateSharedNew,
    EvaluateObligationUncovered,
}

impl GeneratedBlockerReason {
    const ALL: [Self; 11] = [
        Self::AssessmentBlockedUnstable,
        Self::AssessmentConditionalNotDeferred,
        Self::EvaluateGeneratedUnstableOld,
        Self::EvaluateGeneratedUnstableNew,
        Self::EvaluateGeneratedUnclassifiedOld,
        Self::EvaluateGeneratedUnclassifiedNew,
        Self::EvaluateConditionalOld,
        Self::EvaluateConditionalNew,
        Self::EvaluateSharedOld,
        Self::EvaluateSharedNew,
        Self::EvaluateObligationUncovered,
    ];

    pub(in crate::build) fn as_str(self) -> &'static str {
        match self {
            Self::AssessmentBlockedUnstable => "assessment_blocked_unstable",
            Self::AssessmentConditionalNotDeferred => "assessment_conditional_not_deferred",
            Self::EvaluateGeneratedUnstableOld => "evaluate_generated_unstable_old",
            Self::EvaluateGeneratedUnstableNew => "evaluate_generated_unstable_new",
            Self::EvaluateGeneratedUnclassifiedOld => "evaluate_generated_unclassified_old",
            Self::EvaluateGeneratedUnclassifiedNew => "evaluate_generated_unclassified_new",
            Self::EvaluateConditionalOld => "evaluate_conditional_old",
            Self::EvaluateConditionalNew => "evaluate_conditional_new",
            Self::EvaluateSharedOld => "evaluate_shared_old",
            Self::EvaluateSharedNew => "evaluate_shared_new",
            Self::EvaluateObligationUncovered => "evaluate_obligation_uncovered",
        }
    }
}

/// Bitset of [`GeneratedBlockerReason`] values observed for one candidate.
/// Because variant ordinals match primary decision order, the lowest set
/// bit is the candidate's primary reason.
#[derive(Clone, Copy, Default)]
pub(super) struct ObservedReasons(u16);

impl ObservedReasons {
    pub(super) fn insert(&mut self, reason: GeneratedBlockerReason) {
        self.0 |= 1u16 << (reason as u8);
    }

    pub(super) fn primary(self) -> Option<GeneratedBlockerReason> {
        if self.0 == 0 {
            return None;
        }
        let bit = self.0.trailing_zeros() as usize;
        GeneratedBlockerReason::ALL.get(bit).copied()
    }

    pub(super) fn count(self) -> u32 {
        self.0.count_ones()
    }

    pub(super) fn iter(self) -> impl Iterator<Item = GeneratedBlockerReason> {
        let mut bits = self.0;
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let tz = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            GeneratedBlockerReason::ALL.get(tz).copied()
        })
    }
}

/// Why a candidate reaching conditional assets was not granted deferral
/// in assessment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::build) enum ConditionalNotDeferredSubreason {
    NonLeaf,
    ScopeOrShape,
    ConditionalDisqualified,
    LifecycleReach,
}

/// Classification of an observed blocker asset.
///
/// Variant order defines per-candidate kind precedence when the same
/// asset is observed through overlapping channels (e.g. a shared part
/// in both `unstable_generated` and `shared_assets`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::build) enum BlockerAssetKind {
    SharedPartContribution,
    UnstableGenerated,
    UnclassifiedGenerated,
    ConditionalGenerated,
    SharedLibraryPart,
    SharedLibraryOwnerInput,
    SharedLibraryAsset,
    ObligationUncoveredConditional,
}

impl BlockerAssetKind {
    pub(in crate::build) fn as_str(self) -> &'static str {
        match self {
            Self::SharedPartContribution => "shared_part_contribution",
            Self::UnstableGenerated => "unstable_generated",
            Self::UnclassifiedGenerated => "unclassified_generated",
            Self::ConditionalGenerated => "conditional_generated",
            Self::SharedLibraryPart => "shared_library_part",
            Self::SharedLibraryOwnerInput => "shared_library_owner_input",
            Self::SharedLibraryAsset => "shared_library_asset",
            Self::ObligationUncoveredConditional => "obligation_uncovered_conditional",
        }
    }
}

/// Suffix-only anonymization of a blocker asset id: asset paths and the
/// package part of an asset id are never emitted in blocker diagnostics.
/// Builder names are emitted, as in the existing cutoff metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::build) enum AssetKind {
    GDart,
    FreezedDart,
    PartDart,
    MocksDart,
    Dart,
    Other,
}

impl AssetKind {
    pub(in crate::build) fn from_asset(asset: &str) -> Self {
        if asset.ends_with(".g.dart") {
            Self::GDart
        } else if asset.ends_with(".freezed.dart") {
            Self::FreezedDart
        } else if asset.ends_with(".part.dart") {
            Self::PartDart
        } else if asset.ends_with(".mocks.dart") {
            Self::MocksDart
        } else if asset.ends_with(".dart") {
            Self::Dart
        } else {
            Self::Other
        }
    }

    pub(in crate::build) fn as_str(self) -> &'static str {
        match self {
            Self::GDart => "g_dart",
            Self::FreezedDart => "freezed_dart",
            Self::PartDart => "part_dart",
            Self::MocksDart => "mocks_dart",
            Self::Dart => "dart",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SharedAssetRole {
    Part,
    OwnerInput,
}

/// Metrics-only metadata for a potential blocker asset. Built only when
/// diagnostics are enabled so metrics-off builds pay no map construction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BlockerAssetInfo {
    /// Planned producer builder id, falling back to the unique recorded
    /// owner builder when no planned producer exists (`None` if absent
    /// or ambiguous).
    pub(super) producer_builder: Option<String>,
    /// Planned producer phase (`None` when derived from a recorded owner
    /// or when absent/ambiguous).
    pub(super) producer_phase: Option<u32>,
    /// Whether the planned producer owns this asset as a shared-library
    /// contribution part (`shared_parts::owns_part`).
    pub(super) is_shared_part_contribution: bool,
    /// Role in `SharedLibraryPlan::cutoff_scope`, when applicable.
    pub(super) shared_role: Option<SharedAssetRole>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::build) struct ReasonKey {
    pub(in crate::build) builder: String,
    pub(in crate::build) potentially_deferrable: bool,
    pub(in crate::build) reason: GeneratedBlockerReason,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::build) struct ReasonCounts {
    pub(in crate::build) candidates: usize,
    pub(in crate::build) candidates_any: usize,
    /// Candidates for which this was the sole blocking reason observed under
    /// the executed proof/checks. This is observed-only: the cheap early-exit
    /// proof does not enumerate the full blocker set, and obligation coverage
    /// is not evaluated for main-check-blocked candidates.
    pub(in crate::build) sole_observed_reason_candidates: usize,
    pub(in crate::build) subreason_non_leaf: usize,
    pub(in crate::build) subreason_scope_or_shape: usize,
    pub(in crate::build) subreason_conditional_disqualified: usize,
    pub(in crate::build) subreason_lifecycle_reach: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::build) struct BlockerGroupKey {
    pub(in crate::build) builder: String,
    pub(in crate::build) kind: BlockerAssetKind,
    /// Producer builder name with the package prefix before the first `:`
    /// stripped. The builder name itself is emitted, so a builder named
    /// after its package still shows that name.
    pub(in crate::build) producer_builder: Option<String>,
    pub(in crate::build) producer_phase: Option<u32>,
    pub(in crate::build) asset_kind: AssetKind,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::build) struct BlockerGroupCounts {
    pub(in crate::build) blockers: usize,
    pub(in crate::build) candidates: usize,
    /// Candidates for which this group contained the sole blocker asset
    /// observed under the executed proof/checks. This is observed-only: the
    /// cheap early-exit proof does not enumerate the full blocker set, and
    /// obligation coverage is not evaluated for main-check-blocked candidates.
    pub(in crate::build) sole_observed_blocker_candidates: usize,
    pub(in crate::build) candidate_blocker_pairs: usize,
    pub(in crate::build) max_candidates_per_blocker: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::build) struct CrossKey {
    pub(in crate::build) builder: String,
    pub(in crate::build) potentially_deferrable: bool,
    pub(in crate::build) outcome: EvaluateOutcome,
}

/// Inserts a blocker asset for one candidate, keeping the highest-precedence
/// kind if the same asset is observed through multiple channels.
pub(super) fn insert_blocker<'a>(
    blockers: &mut BTreeMap<&'a str, BlockerAssetKind>,
    asset: &'a str,
    kind: BlockerAssetKind,
) {
    blockers
        .entry(asset)
        .and_modify(|existing| {
            if kind < *existing {
                *existing = kind;
            }
        })
        .or_insert(kind);
}

/// Strips the package prefix from a package-qualified builder id
/// (`package:builder` -> `builder`) for `stage=generated_blocker_asset`
/// lines. Ids without `:` are returned unchanged.
pub(super) fn anonymize_producer_builder(builder_id: &str) -> &str {
    builder_id
        .split_once(':')
        .map_or(builder_id, |(_, name)| name)
}

#[derive(Clone, Copy, Hash)]
struct BorrowedGroupKey<'b> {
    builder: &'b str,
    kind: BlockerAssetKind,
    producer_builder: Option<&'b str>,
    producer_phase: Option<u32>,
    asset_kind: AssetKind,
}

impl BlockerGroupKey {
    fn matches(&self, other: &BorrowedGroupKey<'_>) -> bool {
        self.builder == other.builder
            && self.kind == other.kind
            && self.producer_builder.as_deref() == other.producer_builder
            && self.producer_phase == other.producer_phase
            && self.asset_kind == other.asset_kind
    }
}

fn hash_borrowed_key(key: &BorrowedGroupKey<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

#[derive(Default)]
pub(super) struct BlockerGroupAccumulator<'a> {
    entries: Vec<(BlockerGroupKey, GroupAccum<'a>)>,
    index: HashMap<u64, Vec<usize>>,
    seen_groups: HashSet<usize>,
}

#[derive(Default)]
struct GroupAccum<'a> {
    candidates: usize,
    sole_observed_blocker_candidates: usize,
    candidate_blocker_pairs: usize,
    per_asset_candidates: HashMap<&'a str, usize>,
}

impl<'a> BlockerGroupAccumulator<'a> {
    fn get_or_insert_group(&mut self, borrowed: BorrowedGroupKey<'_>) -> usize {
        let hash = hash_borrowed_key(&borrowed);
        if let Some(bucket) = self.index.get(&hash) {
            for &idx in bucket {
                if self.entries[idx].0.matches(&borrowed) {
                    return idx;
                }
            }
        }
        let idx = self.entries.len();
        self.entries.push((
            BlockerGroupKey {
                builder: borrowed.builder.to_owned(),
                kind: borrowed.kind,
                producer_builder: borrowed.producer_builder.map(str::to_owned),
                producer_phase: borrowed.producer_phase,
                asset_kind: borrowed.asset_kind,
            },
            GroupAccum::default(),
        ));
        self.index.entry(hash).or_default().push(idx);
        idx
    }

    pub(super) fn record_candidate(
        &mut self,
        builder: &str,
        blockers: &BTreeMap<&'a str, BlockerAssetKind>,
        metadata: &BTreeMap<String, BlockerAssetInfo>,
    ) {
        if blockers.is_empty() {
            return;
        }
        let is_sole = blockers.len() == 1;
        self.seen_groups.clear();
        for (&asset, &kind) in blockers {
            let info = metadata.get(asset);
            let borrowed = BorrowedGroupKey {
                builder,
                kind,
                producer_builder: info
                    .and_then(|entry| entry.producer_builder.as_deref())
                    .map(anonymize_producer_builder),
                producer_phase: info.and_then(|entry| entry.producer_phase),
                asset_kind: AssetKind::from_asset(asset),
            };
            let group_idx = self.get_or_insert_group(borrowed);
            let entry = &mut self.entries[group_idx].1;
            entry.candidate_blocker_pairs += 1;
            *entry.per_asset_candidates.entry(asset).or_default() += 1;
            if self.seen_groups.insert(group_idx) {
                entry.candidates += 1;
                if is_sole {
                    entry.sole_observed_blocker_candidates += 1;
                }
            }
        }
    }

    pub(super) fn finish(self) -> BTreeMap<BlockerGroupKey, BlockerGroupCounts> {
        self.entries
            .into_iter()
            .map(|(key, accum)| {
                let counts = BlockerGroupCounts {
                    blockers: accum.per_asset_candidates.len(),
                    candidates: accum.candidates,
                    sole_observed_blocker_candidates: accum.sole_observed_blocker_candidates,
                    candidate_blocker_pairs: accum.candidate_blocker_pairs,
                    max_candidates_per_blocker: accum
                        .per_asset_candidates
                        .values()
                        .copied()
                        .max()
                        .unwrap_or(0),
                };
                (key, counts)
            })
            .collect()
    }
}

impl CutoffDiagnostics {
    pub(super) fn record_cross(
        &mut self,
        builder: &str,
        potentially_deferrable: bool,
        outcome: EvaluateOutcome,
    ) {
        *self
            .generated_blocker_cross
            .entry(CrossKey {
                builder: builder.to_owned(),
                potentially_deferrable,
                outcome,
            })
            .or_default() += 1;
    }

    pub(super) fn record_generated_blocker_reasons(
        &mut self,
        builder: &str,
        potentially_deferrable: bool,
        observed: ObservedReasons,
        conditional_subreason: Option<ConditionalNotDeferredSubreason>,
    ) {
        let Some(primary) = observed.primary() else {
            return;
        };
        let is_sole = observed.count() == 1;
        for reason in observed.iter() {
            let entry = self
                .generated_blocker_reasons
                .entry(ReasonKey {
                    builder: builder.to_owned(),
                    potentially_deferrable,
                    reason,
                })
                .or_default();
            entry.candidates_any += 1;
            if reason == primary {
                entry.candidates += 1;
                if reason == GeneratedBlockerReason::AssessmentConditionalNotDeferred {
                    match conditional_subreason {
                        Some(ConditionalNotDeferredSubreason::NonLeaf) => {
                            entry.subreason_non_leaf += 1;
                        }
                        Some(ConditionalNotDeferredSubreason::ScopeOrShape) => {
                            entry.subreason_scope_or_shape += 1;
                        }
                        Some(ConditionalNotDeferredSubreason::ConditionalDisqualified) => {
                            entry.subreason_conditional_disqualified += 1;
                        }
                        Some(ConditionalNotDeferredSubreason::LifecycleReach) => {
                            entry.subreason_lifecycle_reach += 1;
                        }
                        None => {}
                    }
                }
            }
            if is_sole {
                entry.sole_observed_reason_candidates += 1;
            }
        }
    }

    pub(in crate::build) fn gate_withdrawn(&self) -> bool {
        self.cost_gate
            .as_ref()
            .is_some_and(GateDecision::is_withdraw)
    }

    /// Formats the `stage=cost_gate` metrics line when assessment reached
    /// the structural pre-gate.
    pub(in crate::build) fn cost_gate_line(&self) -> Option<String> {
        self.cost_gate.as_ref().map(|decision| {
            let inputs = &decision.inputs;
            format!(
                "Rust cutoff metrics: stage=cost_gate decision={} reason={} candidates={} builders={} closure_units={} generated_in_closure={} changed_units={} queryable_changed_units={} skipped={}",
                decision.outcome.as_str(),
                decision.reason.as_str(),
                inputs.candidates,
                inputs.builders,
                inputs.closure_units,
                inputs.generated_in_closure,
                inputs.changed_units,
                inputs.queryable_changed_units,
                decision.skipped_stages_str(),
            )
        })
    }

    /// The assessment counters print before the fallible worker
    /// preflight starts, so a failed query still leaves them in
    /// the output; the evaluation counters print after evaluation.
    pub(in crate::build) fn print_assess(&self) {
        // The evaluate lines that follow a skipped preflight are
        // recorded-graph attributions, not evaluation outcomes (a
        // candidate blocked by a deleted unit on the recorded
        // graph might have reached a generated unit through a
        // refreshed edge), so the header marks them as such.
        if self.preflight_skipped {
            eprintln!(
                "Rust cutoff metrics: changed_units={} generated_assets={} query_units={} baseline_units={} preflight_skipped=1",
                self.changed_units, self.generated_assets, self.query_units, self.baseline_units,
            );
        } else if self.gate_withdrawn() {
            eprintln!(
                "Rust cutoff metrics: changed_units={} generated_assets={} query_units={} baseline_units={} gate_withdrawn=1",
                self.changed_units, self.generated_assets, self.query_units, self.baseline_units,
            );
        } else {
            eprintln!(
                "Rust cutoff metrics: changed_units={} generated_assets={} query_units={} baseline_units={}",
                self.changed_units, self.generated_assets, self.query_units, self.baseline_units,
            );
        }
        if let Some(line) = self.cost_gate_line() {
            eprintln!("{line}");
        }
        for (builder, counts) in &self.assess {
            eprintln!(
                "Rust cutoff metrics: stage=assess builder={builder} candidates={} potentially_deferrable={} non_leaf={} no_recorded_action={} ast_or_content_read={} own_input_or_direct_read_changed={} no_resolver_observation={} not_reached_by_change={} no_roots={} no_query_generated_asset={} no_query_deleted_or_appeared={}",
                counts.candidates,
                counts.potentially_deferrable,
                counts.non_leaf,
                counts.no_recorded_action,
                counts.ast_or_content_read,
                counts.own_input_or_direct_read_changed,
                counts.no_resolver_observation,
                counts.not_reached_by_change,
                counts.no_roots,
                counts.no_query_generated_asset,
                counts.no_query_deleted_or_appeared,
            );
        }
    }

    /// The aggregate missing-evidence line, present only when
    /// evaluation actually counted it; a skipped preflight leaves
    /// it out instead of printing zeros.
    pub(in crate::build) fn missing_evidence_line(&self) -> Option<String> {
        self.missing_evidence.as_ref().map(|counts| {
            format!(
                "Rust cutoff metrics: stage=evaluate closure_units={} external_units={} missing_units={} missing_generated_units={} missing_external_units={} missing_other_units={}",
                counts.closure_units,
                counts.external_units,
                counts.missing_units,
                counts.missing_generated_units,
                counts.missing_external_units,
                counts.missing_other_units,
            )
        })
    }

    pub(in crate::build) fn generated_blocker_lines(&self) -> Vec<String> {
        self.generated_blocker_reasons
            .iter()
            .filter(|(_, counts)| counts.candidates > 0 || counts.candidates_any > 0)
            .map(|(key, counts)| {
                let pd = u8::from(key.potentially_deferrable);
                let reason = key.reason.as_str();
                if key.reason == GeneratedBlockerReason::AssessmentConditionalNotDeferred {
                    format!(
                        "Rust cutoff metrics: stage=generated_blocker builder={} potentially_deferrable={pd} reason={reason} candidates={} candidates_any={} sole_observed_reason_candidates={} subreason_non_leaf={} subreason_scope_or_shape={} subreason_conditional_disqualified={} subreason_lifecycle_reach={}",
                        key.builder,
                        counts.candidates,
                        counts.candidates_any,
                        counts.sole_observed_reason_candidates,
                        counts.subreason_non_leaf,
                        counts.subreason_scope_or_shape,
                        counts.subreason_conditional_disqualified,
                        counts.subreason_lifecycle_reach,
                    )
                } else {
                    format!(
                        "Rust cutoff metrics: stage=generated_blocker builder={} potentially_deferrable={pd} reason={reason} candidates={} candidates_any={} sole_observed_reason_candidates={}",
                        key.builder,
                        counts.candidates,
                        counts.candidates_any,
                        counts.sole_observed_reason_candidates,
                    )
                }
            })
            .collect()
    }

    pub(in crate::build) fn generated_blocker_asset_lines(&self) -> Vec<String> {
        self.generated_blocker_assets
            .iter()
            .map(|(key, counts)| {
                // Angle brackets keep the missing value distinct from a
                // producer actually named `unknown`.
                let producer_builder = key.producer_builder.as_deref().unwrap_or("<unknown>");
                let producer_phase = key
                    .producer_phase
                    .map_or_else(|| "unknown".to_owned(), |phase| phase.to_string());
                format!(
                    "Rust cutoff metrics: stage=generated_blocker_asset builder={} kind={} producer_builder={producer_builder} producer_phase={producer_phase} asset_kind={} blockers={} candidates={} sole_observed_blocker_candidates={} candidate_blocker_pairs={} max_candidates_per_blocker={}",
                    key.builder,
                    key.kind.as_str(),
                    key.asset_kind.as_str(),
                    counts.blockers,
                    counts.candidates,
                    counts.sole_observed_blocker_candidates,
                    counts.candidate_blocker_pairs,
                    counts.max_candidates_per_blocker,
                )
            })
            .collect()
    }

    pub(in crate::build) fn generated_blocker_cross_lines(&self) -> Vec<String> {
        self.generated_blocker_cross
            .iter()
            .filter(|&(_, &candidates)| candidates > 0)
            .map(|(key, &candidates)| {
                let pd = u8::from(key.potentially_deferrable);
                format!(
                    "Rust cutoff metrics: stage=generated_blocker_cross builder={} potentially_deferrable={pd} outcome={} candidates={candidates}",
                    key.builder,
                    key.outcome.as_str(),
                )
            })
            .collect()
    }

    pub(in crate::build) fn print_evaluate(&self) {
        if let Some(line) = self.missing_evidence_line() {
            eprintln!("{line}");
        }
        for (builder, counts) in &self.evaluate {
            eprintln!(
                "Rust cutoff metrics: stage=evaluate builder={builder} signature_unchanged={} deferred={} generated_asset={} deleted_or_appeared={} unanswered_unit={} missing_evidence={} signature_changed={}",
                counts.signature_unchanged,
                counts.deferred,
                counts.generated_asset,
                counts.deleted_or_appeared,
                counts.unanswered_unit,
                counts.missing_evidence,
                counts.signature_changed,
            );
        }
        for line in self.generated_blocker_lines() {
            eprintln!("{line}");
        }
        for line in self.generated_blocker_asset_lines() {
            eprintln!("{line}");
        }
        for line in self.generated_blocker_cross_lines() {
            eprintln!("{line}");
        }
    }

    /// Returns a user-facing notice when `--api-cutoff` assessed at least one
    /// candidate, waived none, and a strict majority (> 50%) were blocked by
    /// generated assets.
    pub(in crate::build) fn blocked_notice(&self) -> Option<String> {
        if self.total_candidates == 0
            || self.total_waived > 0
            || self.total_generated_blocked.saturating_mul(2) <= self.total_candidates
        {
            return None;
        }
        Some(format!(
            "Rust cutoff: --api-cutoff skipped 0 actions: {} of {} candidates were blocked by generated assets, which cannot be proven unchanged. Re-run without --api-cutoff to compare, or set BUILD_RUNNER_ACCELERATOR_METRICS=1 for the per-builder breakdown.",
            self.total_generated_blocked, self.total_candidates,
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::build) enum BoundaryOutcome {
    WaivedIdentical,
    RanChangedBytes,
    RanMissingOutcome,
    RanOtherDirty,
}

#[derive(Default)]
pub(in crate::build) struct BoundaryCounts([usize; 4]);

impl BoundaryCounts {
    pub(in crate::build) fn record(&mut self, outcome: BoundaryOutcome) {
        self.0[outcome as usize] += 1;
    }

    pub(in crate::build) fn print(&self, builder: &str) {
        let [waived, changed, missing, other] = self.0;
        eprintln!(
            "Rust cutoff metrics: stage=boundary builder={builder} waived_identical={waived} ran_changed_bytes={changed} ran_missing_outcome={missing} ran_other_dirty={other}",
        );
    }
}
