use std::collections::BTreeMap;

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
    pub(in crate::build) changed_units: usize,
    pub(in crate::build) generated_assets: usize,
    pub(in crate::build) query_units: usize,
    pub(in crate::build) baseline_units: usize,
    /// Set when assess proved every candidate blocked from the
    /// recorded graph alone, so `prepare_cutoff` prints the
    /// evaluate counters even though no preflight ran.
    pub(in crate::build) preflight_skipped: bool,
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

impl CutoffDiagnostics {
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
        } else {
            eprintln!(
                "Rust cutoff metrics: changed_units={} generated_assets={} query_units={} baseline_units={}",
                self.changed_units, self.generated_assets, self.query_units, self.baseline_units,
            );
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
