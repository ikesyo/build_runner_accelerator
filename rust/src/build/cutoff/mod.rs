//! API-signature cutoff for opted-in resolver observations (ADRs 0056 and 0061).
//! Preflight folds the recorded and refreshed resolver graphs. Unstable
//! generated units can support a conditional proof settled during execution.

mod diagnostics;
mod fold;
mod gate;
mod stability;

use diagnostics::{
    AssessCounts, BlockerAssetInfo, BlockerAssetKind, BlockerGroupAccumulator,
    ConditionalNotDeferredSubreason, EvaluateCounts, EvaluateOutcome, GeneratedBlockerReason,
    MissingEvidenceCounts, ObservedReasons, SharedAssetRole, insert_blocker,
};
pub(super) use diagnostics::{BoundaryCounts, BoundaryOutcome, CutoffDiagnostics};
use fold::{
    FingerprintView, GraphView, Reachability, bound_fingerprints, fold_map, forward_closure,
    reverse_reachable_sets,
};
#[cfg(test)]
use fold::{UniverseReachability, fold_all};
use gate::GateInputs;
#[cfg(test)]
pub(super) use gate::{GateOutcome, GateReason};
use stability::{
    StabilityInputs, any_producer_on_cycle, certainly_blocked_assets, unstable_generated_assets,
};
#[cfg(test)]
pub(super) fn stability_call_count() -> usize {
    stability::stability_call_count()
}

#[cfg(test)]
pub(super) fn reset_stability_call_count() {
    stability::reset_stability_call_count();
}

use super::execution::{builder_slot, execution_order, spec_slot};
use crate::builder::{BuilderKind, ConfiguredBuilder};
use crate::digest::bare_digest;
use crate::graph::{DirtyContext, GraphState};
use crate::plan::BuildSpec;
use crate::protocol::ApiFingerprintRecord;
use crate::snapshot::Snapshot;
use crate::worker::ApiUnitEvidence;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

/// The outcome of a stage 4 preflight: the actions whose resolver
/// observations are proven unchanged, plus the fingerprints and edges the
/// preflight learned, to merge into the graph with the build's save.
pub(super) struct CutoffEvidence {
    pub(super) clean_actions: BTreeSet<String>,
    pub(super) deferred: DeferredActions,
    pub(super) learned_edges: BTreeMap<String, Vec<String>>,
    pub(super) learned: BTreeMap<String, Option<ApiFingerprintRecord>>,
}

impl CutoffEvidence {
    pub(super) fn waives_source(&self, key: &str) -> bool {
        self.clean_actions.contains(key) || self.deferred.contains_key(key)
    }
}

pub(super) type DeferredActions = BTreeMap<String, DeferredAction>;

#[derive(Clone)]
pub(super) struct DeferredAction {
    pub(super) spec: BuildSpec,
    pub(super) obligations: Vec<Obligation>,
}

#[derive(Clone)]
pub(super) struct Obligation {
    pub(super) producer: String,
    pub(super) asset: String,
    pub(super) digest: String,
}

pub(super) fn boundary_outcome(
    proof: &DeferredAction,
    state: &GraphState,
    transaction: &super::transaction::PendingTransaction,
) -> BoundaryOutcome {
    let mut changed = false;
    for obligation in &proof.obligations {
        let Some(digest) =
            transaction.obligation_digest(state, &obligation.producer, &obligation.asset)
        else {
            return BoundaryOutcome::RanMissingOutcome;
        };
        changed |= digest != obligation.digest;
    }
    if changed {
        BoundaryOutcome::RanChangedBytes
    } else {
        BoundaryOutcome::WaivedIdentical
    }
}

/// Lazy or pre-populated allowlist of pub-cache external package names.
#[derive(Default)]
pub(super) enum ExternalPackages<'a> {
    #[default]
    Empty,
    #[cfg(test)]
    Fixed(Arc<BTreeSet<String>>),
    Lazy(&'a dyn Fn() -> Arc<BTreeSet<String>>),
}

impl ExternalPackages<'_> {
    fn resolve(&self) -> Arc<BTreeSet<String>> {
        match self {
            Self::Empty => Arc::new(BTreeSet::new()),
            #[cfg(test)]
            Self::Fixed(packages) => Arc::clone(packages),
            Self::Lazy(load) => load(),
        }
    }
}

/// Reusable assessment sets across an initial pass and a schedule-rescue
/// retry so expensive generated-asset sets are built at most once.
#[derive(Default)]
pub(super) struct AssessScratch<'a> {
    recorded_generated: Option<HashSet<&'a str>>,
    combined_generated: Option<BTreeSet<String>>,
}

impl<'a> AssessScratch<'a> {
    fn recorded_generated(&mut self, state: &'a GraphState) -> &HashSet<&'a str> {
        self.recorded_generated.get_or_insert_with(|| {
            state
                .output_locations
                .keys()
                .map(String::as_str)
                .chain(
                    state
                        .actions
                        .values()
                        .flat_map(|action| action.outputs.iter().map(String::as_str)),
                )
                .collect()
        })
    }

    fn ensure_combined_generated(
        &mut self,
        state: &'a GraphState,
        specs: &[BuildSpec],
    ) -> &BTreeSet<String> {
        if self.combined_generated.is_none() {
            let recorded = self.recorded_generated(state);
            let combined = recorded
                .iter()
                .map(|asset| (*asset).to_owned())
                .chain(specs.iter().flat_map(|spec| spec.outputs.iter().cloned()))
                .collect();
            self.combined_generated = Some(combined);
        }
        self.combined_generated
            .as_ref()
            .expect("combined generated populated")
    }

    #[cfg(test)]
    pub(super) fn with_recorded_generated(generated: &'a BTreeSet<String>) -> Self {
        Self {
            recorded_generated: Some(generated.iter().map(String::as_str).collect()),
            combined_generated: None,
        }
    }
}

#[derive(Default)]
pub(super) struct DeferralScope<'a> {
    pub(super) builders: &'a [ConfiguredBuilder],
    pub(super) shared_libraries: Option<&'a super::shared_parts::SharedLibraryPlan>,
    pub(super) conflicts: BTreeSet<String>,
    pub(super) disabled: bool,
    /// Package names rooted strictly inside the pub cache (hosted/git).
    /// Only units belonging to these packages are eligible for external
    /// constant folding; mutable path/local dependencies stay outside
    /// this set even when absent from the snapshot.
    pub(super) external_packages: ExternalPackages<'a>,
}

/// A preflight plan: the units to ask a worker about, and the
/// candidate actions to evaluate with the answers.
#[cfg_attr(test, derive(Default))]
pub(super) struct Assessment {
    /// Snapshot-bound queries for changed sources and committed baselines.
    pub(super) query: Vec<(String, String)>,
    /// Package of the first candidate spec, for pool initialization.
    pub(super) first_package: String,
    candidates: Vec<Candidate>,
    /// Changed assets that no longer exist as sources.
    deleted: BTreeSet<String>,
    /// Changed assets that did not exist in the previous snapshot.
    /// A restored or newly appeared unit is existence-changed, not
    /// API-changed: the recorded output may have been produced while
    /// it was missing, which fingerprint evidence cannot rule out.
    appeared: BTreeSet<String>,
    /// Generated assets in the candidates' recorded closures whose
    /// recorded fingerprint cannot stand in for the bytes the
    /// resolver will read in this build (see
    /// [`unstable_generated_assets`]). Stable generated assets fold
    /// with their recorded fingerprint like source units.
    unstable_generated: BTreeSet<String>,
    conditional_assets: BTreeSet<String>,
    generated: BTreeSet<String>,
    changed: BTreeSet<String>,
    baseline: BTreeSet<String>,
    shared_assets: BTreeSet<String>,
    /// Forward closure of the candidates' roots over the recorded
    /// graph, computed once by [`assess`] and reused by [`evaluate`]
    /// for the old view.
    recorded_closure: BTreeSet<String>,
    /// Unchanged, unbound pub-cache sources in the recorded closure.
    /// Evaluation folds them with a config-seeded constant whether or
    /// not the previous snapshot tracked them.
    external_units: BTreeSet<String>,
    /// The same package allowlist applies when baseline answers reveal more units.
    external_packages: Arc<BTreeSet<String>>,
    /// Metrics-only blocker metadata (producer builder/phase, shared-part role).
    /// Populated only when diagnostics are enabled; empty when disabled.
    blocker_metadata: BTreeMap<String, BlockerAssetInfo>,
}

fn is_external(asset: &str, packages: &BTreeSet<String>) -> bool {
    asset
        .split_once('|')
        .is_some_and(|(package, _)| packages.contains(package))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CandidateAssessStatus {
    #[default]
    Clear,
    BlockedUnstable {
        also_conditional: bool,
    },
    ConditionalNotDeferred(ConditionalNotDeferredSubreason),
    Deferred,
}

#[cfg_attr(test, derive(Default))]
struct Candidate {
    key: String,
    /// Builder definition id, for diagnostics attribution.
    builder: String,
    /// Resolver observation roots: entrypoints plus direct resolver
    /// reads. The action's effective signature is the fold of these.
    roots: Vec<String>,
    blocked_generated: bool,
    assess_status: CandidateAssessStatus,
    deferred: Option<DeferredAction>,
}

impl Candidate {
    fn reaches(&self, roots: &BTreeSet<String>) -> bool {
        self.roots.iter().any(|root| roots.contains(root))
    }
}

/// Finds the opted-in actions a preflight could waive. Returns `None`
/// when no changed source reaches any opted-in action's recorded
/// resolver observations, and when the recorded graph alone proves
/// every candidate blocked by a generated or deleted/appeared unit;
/// in both cases planning proceeds exactly as without cutoff and
/// no worker is started for classification.
#[cfg(test)]
pub(super) fn assess(
    state: &GraphState,
    specs: &[BuildSpec],
    context: &DirtyContext<'_>,
    current_snapshot: &Snapshot,
    generated: &BTreeSet<String>,
    scope: &DeferralScope<'_>,
    diagnostics: &mut CutoffDiagnostics,
) -> Option<Assessment> {
    let mut cycle_relevant = false;
    let mut scratch = AssessScratch::with_recorded_generated(generated);
    assess_scheduled(
        state,
        specs,
        context,
        current_snapshot,
        scope,
        None,
        &mut scratch,
        &mut cycle_relevant,
        diagnostics,
    )
}

/// [`assess`] with optional schedule evidence (see
/// `StabilityInputs::schedule`). Sets `cycle_relevant` when a
/// relevant asset's classification turned on a consumption cycle,
/// so the caller can decide whether computing schedule evidence
/// and re-running with it could change the outcome.
#[allow(clippy::too_many_arguments)]
pub(super) fn assess_scheduled<'a>(
    state: &'a GraphState,
    specs: &[BuildSpec],
    context: &DirtyContext<'_>,
    current_snapshot: &Snapshot,
    scope: &DeferralScope<'_>,
    schedule: Option<&BTreeSet<String>>,
    scratch: &mut AssessScratch<'a>,
    cycle_relevant: &mut bool,
    diagnostics: &mut CutoffDiagnostics,
) -> Option<Assessment> {
    assess_scheduled_with_gate(
        state,
        specs,
        context,
        current_snapshot,
        scope,
        schedule,
        scratch,
        cycle_relevant,
        diagnostics,
        gate::gate_enabled(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assess_scheduled_with_gate<'a>(
    state: &'a GraphState,
    specs: &[BuildSpec],
    context: &DirtyContext<'_>,
    current_snapshot: &Snapshot,
    scope: &DeferralScope<'_>,
    schedule: Option<&BTreeSet<String>>,
    scratch: &mut AssessScratch<'a>,
    cycle_relevant: &mut bool,
    diagnostics: &mut CutoffDiagnostics,
    gate_enabled: bool,
) -> Option<Assessment> {
    let changed = context.changed();
    diagnostics.changed_units = changed.len();
    if changed.is_empty() || state.actions.is_empty() {
        if diagnostics.enabled {
            diagnostics.generated_assets = scratch.recorded_generated(state).len();
        }
        return None;
    }
    let tainted = context.tainted();
    let changed_set: BTreeSet<&str> = changed.iter().copied().collect();
    let recorded = GraphView {
        base: &state.resolver_dep_graph,
        overrides: None,
    };
    let mut candidates = Vec::new();
    // Counts land in this scratch entry when diagnostics are off,
    // so the disabled path pays no builder-id clone or map entry.
    let mut scratch_counts: AssessCounts;
    let mut query: BTreeMap<String, String> = BTreeMap::new();
    let mut first_package = None;
    let candidates_span = crate::wall::Span::new("cutoff_assess_candidates");
    for spec in specs {
        if !spec.instance.api_cutoff {
            continue;
        }
        let counts = if diagnostics.enabled {
            diagnostics
                .assess
                .entry(spec.instance.builder.id.clone())
                .or_default()
        } else {
            scratch_counts = AssessCounts::default();
            &mut scratch_counts
        };
        let key = spec.action_key();
        let Some(action) = state.actions.get(&key) else {
            counts.no_recorded_action += 1;
            continue;
        };
        // Recorded AST access to a non-primary library breaks the
        // observation contract for the whole action (ADR 0056): the
        // safety net downgrades the action's recorded reads to
        // content-keyed, not just the accessed asset's, so such
        // actions are never candidates.
        if !action.resolver_content_reads.is_empty() {
            counts.ast_or_content_read += 1;
            continue;
        }
        // An action whose primary input or direct reads changed is
        // dirty on its direct terms no matter what the signatures
        // say, so preflight evidence could never waive it; do not
        // spend a query on it. (Reads recorded before the read split
        // hold the union and exclude more, which is the safe side.)
        if changed.contains(action.input.as_str())
            || action
                .reads
                .iter()
                .any(|asset| changed.contains(asset.as_str()))
        {
            counts.own_input_or_direct_read_changed += 1;
            continue;
        }
        if action.resolver_entrypoints.is_empty() && action.resolver_reads.is_empty() {
            counts.no_resolver_observation += 1;
            continue;
        }
        let reaches = action
            .resolver_reads
            .iter()
            .any(|asset| changed.contains(asset.as_str()))
            || action
                .resolver_entrypoints
                .iter()
                .any(|entrypoint| tainted.contains(entrypoint.as_str()));
        if !reaches {
            counts.not_reached_by_change += 1;
            continue;
        }
        // Signature roots are the action's resolver observations:
        // its entrypoints plus the recorded resolver reads that are
        // not also direct reads. The recorded resolver_reads keep
        // the legacy union (direct reads included) for the dirty
        // predicate, but a direct-only read must not become a fold
        // root: a non-Dart config file has no fingerprint, so folding
        // it in would block every waiver for the action. Direct
        // reads stay content-keyed through the direct channel (and
        // changed ones already excluded the action above).
        let roots = action_resolver_roots(action);
        if roots.is_empty() {
            counts.no_roots += 1;
            continue;
        }
        if first_package.is_none() {
            first_package = Some(spec.instance.package.clone());
        }
        counts.candidates += 1;
        candidates.push(Candidate {
            key,
            builder: spec.instance.builder.id.clone(),
            roots,
            blocked_generated: false,
            assess_status: CandidateAssessStatus::Clear,
            deferred: None,
        });
    }
    drop(candidates_span);
    if candidates.is_empty() {
        if diagnostics.enabled {
            diagnostics.generated_assets = scratch.recorded_generated(state).len();
        }
        return None;
    }
    diagnostics.total_candidates = candidates.len();
    let recorded_generated = scratch.recorded_generated(state);
    diagnostics.generated_assets = recorded_generated.len();
    let closure_span = crate::wall::Span::new("cutoff_assess_closure");
    // Every changed unit in the candidates' recorded closures needs
    // a current fingerprint and refreshed edges for the comparison.
    // The closures share the dependency tree, so walk their union
    // once instead of once per candidate.
    let all_roots: Vec<&str> = candidates
        .iter()
        .flat_map(|candidate| candidate.roots.iter().map(String::as_str))
        .collect();
    let closure = forward_closure(&recorded, &all_roots);
    let mut declared_outputs: Option<HashSet<&str>> = None;
    let mut is_known_generated = |asset: &str| -> bool {
        if recorded_generated.contains(asset) {
            return true;
        }
        if changed_set.len() <= 8 {
            specs
                .iter()
                .any(|spec| spec.outputs.iter().any(|output| output == asset))
        } else {
            declared_outputs
                .get_or_insert_with(|| {
                    specs
                        .iter()
                        .flat_map(|spec| spec.outputs.iter().map(String::as_str))
                        .collect()
                })
                .contains(asset)
        }
    };
    for &asset in &changed_set {
        if !closure.contains(asset) || is_known_generated(asset) {
            continue;
        }
        let Some(current) = current_snapshot.get(asset) else {
            continue;
        };
        if current.exists {
            query.insert(asset.to_owned(), current.digest.clone());
        }
    }
    drop(closure_span);
    if query.is_empty() {
        let _reverse_span = crate::wall::Span::new("cutoff_assess_reverse");
        // No unit in the changed closures can be queried, so
        // evaluate never runs; attribute each candidate here
        // instead. Every changed unit in a candidate's recorded
        // closure is generated or absent from the current
        // snapshot (anything else would have been queried), so
        // one shared reverse walk over the candidates' roots
        // classifies them all.
        let changed_generated: BTreeSet<&str> = changed_set
            .iter()
            .copied()
            .filter(|asset| is_known_generated(asset))
            .collect();
        let [generated_reached] =
            reverse_reachable_sets(&recorded, &all_roots, &closure, [&changed_generated]);
        for candidate in &candidates {
            let reaches_generated = candidate.reaches(&generated_reached);
            if reaches_generated {
                diagnostics.total_generated_blocked += 1;
            }
            if diagnostics.enabled {
                let counts = diagnostics
                    .assess
                    .entry(candidate.builder.clone())
                    .or_default();
                if reaches_generated {
                    counts.no_query_generated_asset += 1;
                } else {
                    counts.no_query_deleted_or_appeared += 1;
                }
            }
        }
        return None;
    }
    // Structural cost gate (ADR 0070): evaluate before expanding planned
    // outputs, Reachability::build, certainly_blocked (early_exit), the
    // stability proof, worker pool setup, or api_fingerprint_query. Uses the
    // cheaper recorded generated set intersected with the recorded closure;
    // withdrawal leaves dirty-action selection, generated bytes, overlay
    // visibility, and transactional publication identical to running without
    // --api-cutoff.
    let generated_in_closure = if recorded_generated.len() <= closure.len() {
        recorded_generated
            .iter()
            .filter(|asset| closure.contains(**asset))
            .count()
    } else {
        closure
            .iter()
            .filter(|asset| recorded_generated.contains(**asset))
            .count()
    };
    let builder_count = candidates
        .iter()
        .map(|candidate| candidate.builder.as_str())
        .collect::<HashSet<&str>>()
        .len();
    let gate_decision = gate::decide(
        GateInputs {
            candidates: candidates.len(),
            builders: builder_count,
            closure_units: closure.len(),
            generated_in_closure,
            changed_units: changed.len(),
            queryable_changed_units: query.len(),
        },
        gate_enabled,
    );
    let withdrew = gate_decision.is_withdraw();
    diagnostics.cost_gate = Some(gate_decision);
    if withdrew {
        return None;
    }
    let generated = scratch.ensure_combined_generated(state, specs);
    let deleted: BTreeSet<String> = changed
        .iter()
        .filter(|asset| {
            current_snapshot
                .get(**asset)
                .is_none_or(|current| !current.exists)
        })
        .map(|asset| (*asset).to_owned())
        .collect();
    let appeared: BTreeSet<String> = changed
        .iter()
        .filter(|asset| {
            current_snapshot
                .get(**asset)
                .is_some_and(|current| current.exists)
                && state
                    .assets
                    .get(**asset)
                    .is_none_or(|previous| !previous.exists)
        })
        .map(|asset| (*asset).to_owned())
        .collect();
    let lifecycle: BTreeSet<&str> = deleted
        .iter()
        .chain(&appeared)
        .map(String::as_str)
        .collect();
    let stability_inputs = StabilityInputs {
        changed: &changed_set,
        tainted,
        generated,
        current_snapshot,
        conflicts: &scope.conflicts,
        schedule,
    };
    let mut reachability = if !state.was_filtered
        && generated
            .iter()
            .any(|asset| closure.contains(asset.as_str()))
    {
        Reachability::build(&recorded, generated)
    } else {
        Reachability::cached(&recorded, generated)
    };
    // Early exit: when the recorded graph alone proves every
    // candidate reaches a certainly blocked generated asset or a
    // deleted/appeared unit, the full stability proof below would
    // exclude every candidate as well (a certainly blocked asset is
    // blocked on every branch of the proof, and blocked or lifecycle
    // reach disqualifies deferral), so skip the proof entirely. Any
    // candidate the cheap proof cannot account for falls through to
    // the full proof.
    {
        let _early_span = crate::wall::Span::new("cutoff_assess_early_exit");
        let certainly_blocked =
            certainly_blocked_assets(state, specs, &stability_inputs, &closure, &mut reachability);
        if !certainly_blocked.is_empty() || !lifecycle.is_empty() {
            let blocked_targets: BTreeSet<&str> =
                certainly_blocked.iter().map(String::as_str).collect();
            let [early_blocked_roots, early_lifecycle_roots] = {
                let _reverse_span = crate::wall::Span::new("cutoff_assess_reverse");
                reverse_reachable_sets(
                    &recorded,
                    &all_roots,
                    &closure,
                    [&blocked_targets, &lifecycle],
                )
            };
            // Attribution must match the full path exactly, whether
            // or not the per-builder metrics are on, because the
            // aggregate totals behind the user-facing blocked notice
            // are always maintained: a candidate covered only by
            // lifecycle reach is attributed to generated assets there
            // when it also reaches a generated asset the proof
            // classifies as blocked or conditional. Such a candidate's
            // generated reach is unresolved here when it touches a
            // relevant generated asset outside the certainly blocked
            // set, so fall through rather than attribute it to
            // lifecycle.
            let attribution_exact = candidates.iter().all(|candidate| {
                candidate.reaches(&early_blocked_roots)
                    || !candidate.reaches(&early_lifecycle_roots)
            }) || {
                let unresolved: BTreeSet<&str> = generated
                    .iter()
                    .map(String::as_str)
                    .filter(|asset| closure.contains(*asset) && !certainly_blocked.contains(*asset))
                    .collect();
                if unresolved.is_empty() {
                    true
                } else {
                    let [unresolved_roots] =
                        reverse_reachable_sets(&recorded, &all_roots, &closure, [&unresolved]);
                    candidates.iter().all(|candidate| {
                        candidate.reaches(&early_blocked_roots)
                            || !candidate.reaches(&unresolved_roots)
                    })
                }
            };
            if attribution_exact
                && candidates.iter().all(|candidate| {
                    candidate.reaches(&early_blocked_roots)
                        || candidate.reaches(&early_lifecycle_roots)
                })
            {
                if diagnostics.enabled {
                    diagnostics.preflight_skipped = true;
                }
                if schedule.is_none() {
                    // The full proof never runs on this path, so
                    // note here whether a certainly blocked asset
                    // sits on a cycle: schedule evidence could
                    // still unblock it, and the caller retries with
                    // the bound when it can.
                    let blocked: Vec<&String> = certainly_blocked.iter().collect();
                    if any_producer_on_cycle(state, specs, generated, &mut reachability, &blocked) {
                        *cycle_relevant = true;
                    }
                }
                let early_blocker_metadata = diagnostics.enabled.then(|| {
                    build_blocker_metadata(state, specs, generated, scope.shared_libraries)
                });
                // Metrics-only reachability over `certainly_blocked`; uses SCC
                // bitsets under the word limit, falling back to bounded cached
                // per-root walks (potentially quadratic if cache eviction occurs).
                let mut early_blocker_reach = (diagnostics.enabled
                    && !certainly_blocked.is_empty())
                .then(|| Reachability::build(&recorded, &certainly_blocked));
                let mut early_blocker_accum =
                    diagnostics.enabled.then(BlockerGroupAccumulator::default);
                for candidate in &candidates {
                    let reaches_blocked = candidate.reaches(&early_blocked_roots);
                    if reaches_blocked {
                        diagnostics.total_generated_blocked += 1;
                    }
                    if diagnostics.enabled {
                        {
                            let counts = diagnostics
                                .evaluate
                                .entry(candidate.builder.clone())
                                .or_default();
                            if reaches_blocked {
                                counts.generated_asset += 1;
                            } else {
                                counts.deleted_or_appeared += 1;
                            }
                        }
                        if reaches_blocked {
                            diagnostics.record_cross(
                                &candidate.builder,
                                false,
                                EvaluateOutcome::GeneratedAsset,
                            );
                            let mut observed = ObservedReasons::default();
                            observed.insert(GeneratedBlockerReason::AssessmentBlockedUnstable);
                            diagnostics.record_generated_blocker_reasons(
                                &candidate.builder,
                                false,
                                observed,
                                None,
                            );
                            if let (Some(reach), Some(metadata), Some(accum)) = (
                                &mut early_blocker_reach,
                                &early_blocker_metadata,
                                &mut early_blocker_accum,
                            ) {
                                let mut blockers: BTreeMap<&str, BlockerAssetKind> =
                                    BTreeMap::new();
                                reach.for_each_reachable(
                                    candidate
                                        .roots
                                        .iter()
                                        .filter(|root| early_blocked_roots.contains(root.as_str()))
                                        .map(String::as_str),
                                    |asset| {
                                        if let Some(asset_ref) =
                                            certainly_blocked.get(asset).map(String::as_str)
                                        {
                                            insert_blocker(
                                                &mut blockers,
                                                asset_ref,
                                                kind_for_unstable(metadata, asset_ref),
                                            );
                                        }
                                    },
                                );
                                accum.record_candidate(&candidate.builder, &blockers, metadata);
                            }
                        } else {
                            diagnostics.record_cross(
                                &candidate.builder,
                                false,
                                EvaluateOutcome::DeletedOrAppeared,
                            );
                        }
                    }
                }
                if let Some(accum) = early_blocker_accum {
                    diagnostics.generated_blocker_assets = accum.finish();
                }
                return None;
            }
        }
    }
    let stability = {
        let _stability_span = crate::wall::Span::new("cutoff_assess_stability");
        unstable_generated_assets(state, specs, &stability_inputs, &closure, &mut reachability)
    };
    if stability.cycle_relevant {
        *cycle_relevant = true;
    }
    let blocked_targets: BTreeSet<_> = stability.blocked.iter().map(String::as_str).collect();
    let conditional_targets: BTreeSet<_> = stability.may_run.keys().map(String::as_str).collect();
    let (shared_assets, shared_producers) = scope
        .shared_libraries
        .map(|plan| plan.cutoff_scope())
        .unwrap_or_default();
    let mut baseline = BTreeSet::new();
    // Register stable baselines before the deferral logic's early returns.
    // Evaluation verifies their direct edges against any nonempty record.
    for asset in &stability.stable_unbound {
        if let Some(previous) = state.assets.get(asset) {
            baseline.insert(asset.clone());
            query.insert(asset.clone(), previous.digest.clone());
        }
    }
    // Unbound conditional assets in the closure also earn a baseline
    // query over their committed bytes, regardless of whether any
    // candidate qualifies for deferral.
    for (asset, (_, obligation)) in &stability.may_run {
        if !stability::fingerprint_bound(state, asset) {
            baseline.insert(asset.clone());
            query.insert(asset.clone(), obligation.digest.clone());
        }
    }
    let reverse_sets =
        (!blocked_targets.is_empty() || !conditional_targets.is_empty() || !lifecycle.is_empty())
            .then(|| {
                let _reverse_span = crate::wall::Span::new("cutoff_assess_reverse");
                reverse_reachable_sets(
                    &recorded,
                    &all_roots,
                    &closure,
                    [
                        &blocked_targets,
                        &lifecycle,
                        &conditional_targets,
                        &shared_assets,
                    ],
                )
            });
    // Convert borrowed closure to owned membership after the gate proceeds
    // and before mutating `candidates`, which `all_roots` and `closure` borrow.
    let recorded_closure: BTreeSet<String> = closure.into_iter().map(str::to_owned).collect();
    drop(all_roots);
    if let Some(
        [
            generated_roots,
            lifecycle_roots,
            conditional_roots,
            shared_roots,
        ],
    ) = reverse_sets
    {
        let _deferred_span = crate::wall::Span::new("cutoff_assess_deferred");
        let specs_by_key: BTreeMap<_, _> =
            specs.iter().map(|spec| (spec.action_key(), spec)).collect();
        let slot_ranks: BTreeMap<_, _> = execution_order(scope.builders)
            .into_iter()
            .enumerate()
            .map(|(rank, index)| (builder_slot(&scope.builders[index]), rank))
            .collect();
        let possible: BTreeSet<_> = candidates
            .iter()
            .filter(|candidate| {
                candidate.reaches(&conditional_roots)
                    && !candidate.reaches(&generated_roots)
                    && !candidate.reaches(&lifecycle_roots)
            })
            .map(|candidate| candidate.key.as_str())
            .collect();
        let non_leaves = super::dirty::non_leaf_candidates(
            &possible,
            &specs_by_key,
            state,
            context
                .reverse_deps()
                .expect("changed snapshot has a reverse graph"),
        );
        for candidate in &mut candidates {
            let unstable = candidate.reaches(&generated_roots);
            let conditional = candidate.reaches(&conditional_roots);
            candidate.blocked_generated = unstable || conditional;
            if unstable {
                candidate.assess_status = CandidateAssessStatus::BlockedUnstable {
                    also_conditional: conditional,
                };
                continue;
            }
            if !conditional {
                continue;
            }
            if candidate.reaches(&lifecycle_roots) {
                candidate.assess_status = CandidateAssessStatus::ConditionalNotDeferred(
                    ConditionalNotDeferredSubreason::LifecycleReach,
                );
                continue;
            }
            let spec = specs_by_key[&candidate.key];
            let action = &state.actions[&candidate.key];
            if scope.disabled
                || spec.instance.builder.kind != BuilderKind::Normal
                || spec.instance.builder.is_optional
                || spec.instance.builder.adds_to_library
                || action.status != "success"
                || shared_assets.contains(spec.input.as_str())
                || spec.outputs.iter().chain(&action.outputs).any(|asset| {
                    shared_assets.contains(asset.as_str()) || scope.conflicts.contains(asset)
                })
                || candidate.reaches(&shared_roots)
            {
                candidate.assess_status = CandidateAssessStatus::ConditionalNotDeferred(
                    ConditionalNotDeferredSubreason::ScopeOrShape,
                );
                continue;
            }
            if non_leaves.contains(&candidate.key) {
                candidate.assess_status = CandidateAssessStatus::ConditionalNotDeferred(
                    ConditionalNotDeferredSubreason::NonLeaf,
                );
                if diagnostics.enabled {
                    diagnostics
                        .assess
                        .entry(candidate.builder.clone())
                        .or_default()
                        .non_leaf += 1;
                }
                continue;
            }
            // Collect every conditional asset reachable from the
            // candidate's roots through the precomputed reachability
            // oracle. Only roots in `conditional_roots` can reach any
            // entry of `stability.may_run` (proven by the shared
            // reverse pass above), so filtering to them yields the
            // exact same conditional set while avoiding unnecessary
            // per-root walks under `Reachability::Cached`.
            let mut assets: BTreeSet<&str> = BTreeSet::new();
            let mut disqualified = false;
            reachability.for_each_reachable(
                candidate
                    .roots
                    .iter()
                    .filter(|root| conditional_roots.contains(root.as_str()))
                    .map(String::as_str),
                |asset| {
                    if disqualified {
                        return;
                    }
                    if let Some((key, (phase, obligation))) = stability.may_run.get_key_value(asset)
                    {
                        // The leaf check ignores self-reads. Never wait on the
                        // consumer itself, or on a later application in this phase.
                        let producer = spec_slot(specs_by_key[&obligation.producer]);
                        let consumer = spec_slot(spec);
                        if obligation.producer == candidate.key
                            || *phase > spec.instance.phase
                            || (*phase == spec.instance.phase
                                && producer != consumer
                                && !matches!((slot_ranks.get(&producer), slot_ranks.get(&consumer)),
                                    (Some(p), Some(c)) if p < c))
                            || shared_assets.contains(asset)
                            || shared_producers.contains(obligation.producer.as_str())
                        {
                            disqualified = true;
                            return;
                        }
                        assets.insert(key.as_str());
                    }
                },
            );
            if disqualified || assets.is_empty() {
                candidate.assess_status = CandidateAssessStatus::ConditionalNotDeferred(
                    ConditionalNotDeferredSubreason::ConditionalDisqualified,
                );
                continue;
            }
            let obligations: Vec<Obligation> = assets
                .into_iter()
                .map(|asset| stability.may_run[asset].1.clone())
                .collect();
            // Unbound conditional assets in `stability.may_run` are
            // already registered in `baseline` and `query` above.
            candidate.blocked_generated = false;
            candidate.assess_status = CandidateAssessStatus::Deferred;
            candidate.deferred = Some(DeferredAction {
                spec: spec.clone(),
                obligations,
            });
            if diagnostics.enabled {
                diagnostics
                    .assess
                    .entry(candidate.builder.clone())
                    .or_default()
                    .potentially_deferrable += 1;
            }
        }
        if candidates
            .iter()
            .all(|candidate| candidate.blocked_generated || candidate.reaches(&lifecycle_roots))
        {
            if diagnostics.enabled {
                diagnostics.preflight_skipped = true;
            }
            let skipped_blocker_metadata = diagnostics
                .enabled
                .then(|| build_blocker_metadata(state, specs, generated, scope.shared_libraries));
            let skipped_blocker_universe: BTreeSet<String> = if diagnostics.enabled {
                stability
                    .blocked
                    .iter()
                    .chain(stability.may_run.keys())
                    .cloned()
                    .collect()
            } else {
                BTreeSet::new()
            };
            // Metrics-only reachability over blocked+conditional assets; uses SCC
            // bitsets under the word limit, falling back to bounded cached
            // per-root walks (potentially quadratic if cache eviction occurs).
            let mut skipped_blocker_reach = (diagnostics.enabled
                && !skipped_blocker_universe.is_empty())
            .then(|| Reachability::build(&recorded, &skipped_blocker_universe));
            let mut skipped_blocker_accum =
                diagnostics.enabled.then(BlockerGroupAccumulator::default);
            for candidate in &candidates {
                if candidate.blocked_generated {
                    diagnostics.total_generated_blocked += 1;
                }
                if diagnostics.enabled {
                    {
                        let counts = diagnostics
                            .evaluate
                            .entry(candidate.builder.clone())
                            .or_default();
                        if candidate.blocked_generated {
                            counts.generated_asset += 1;
                        } else {
                            counts.deleted_or_appeared += 1;
                        }
                    }
                    if candidate.blocked_generated {
                        diagnostics.record_cross(
                            &candidate.builder,
                            false,
                            EvaluateOutcome::GeneratedAsset,
                        );
                        let (observed, subreason) = assess_observed_reasons(candidate);
                        diagnostics.record_generated_blocker_reasons(
                            &candidate.builder,
                            false,
                            observed,
                            subreason,
                        );
                        if let (Some(reach), Some(metadata), Some(accum)) = (
                            &mut skipped_blocker_reach,
                            &skipped_blocker_metadata,
                            &mut skipped_blocker_accum,
                        ) {
                            let (want_unstable, want_conditional) = match candidate.assess_status {
                                CandidateAssessStatus::BlockedUnstable { also_conditional } => {
                                    (true, also_conditional)
                                }
                                CandidateAssessStatus::ConditionalNotDeferred(_) => (false, true),
                                CandidateAssessStatus::Clear | CandidateAssessStatus::Deferred => {
                                    (true, false)
                                }
                            };
                            let mut blockers: BTreeMap<&str, BlockerAssetKind> = BTreeMap::new();
                            reach.for_each_reachable(
                                candidate
                                    .roots
                                    .iter()
                                    .filter(|root| {
                                        (want_unstable && generated_roots.contains(root.as_str()))
                                            || (want_conditional
                                                && conditional_roots.contains(root.as_str()))
                                    })
                                    .map(String::as_str),
                                |asset| {
                                    if want_unstable
                                        && let Some(asset_ref) =
                                            stability.blocked.get(asset).map(String::as_str)
                                    {
                                        insert_blocker(
                                            &mut blockers,
                                            asset_ref,
                                            kind_for_unstable(metadata, asset_ref),
                                        );
                                    } else if want_conditional
                                        && let Some((asset_ref, _)) =
                                            stability.may_run.get_key_value(asset)
                                    {
                                        insert_blocker(
                                            &mut blockers,
                                            asset_ref.as_str(),
                                            BlockerAssetKind::ConditionalGenerated,
                                        );
                                    }
                                },
                            );
                            accum.record_candidate(&candidate.builder, &blockers, metadata);
                        }
                    } else {
                        diagnostics.record_cross(
                            &candidate.builder,
                            false,
                            EvaluateOutcome::DeletedOrAppeared,
                        );
                    }
                }
            }
            if let Some(accum) = skipped_blocker_accum {
                diagnostics.generated_blocker_assets = accum.finish();
            }
            return None;
        }
    }
    // DirtyContext compares presence and digest across both snapshots.
    // Outside the proof's full generated set (including new declarations),
    // no producer can replace these bytes, so one digest-verified answer
    // supplies both folds without an obligation. Pub-cache sources
    // use a constant even when a recorded read put them in the snapshot.
    let mut external_units = BTreeSet::new();
    let mut external_packages: Option<Arc<BTreeSet<String>>> = None;
    for asset in &recorded_closure {
        if generated.contains(asset)
            || changed.contains(asset.as_str())
            || stability::fingerprint_bound(state, asset)
        {
            continue;
        }
        let packages = external_packages.get_or_insert_with(|| scope.external_packages.resolve());
        if is_external(asset, packages) {
            external_units.insert(asset.clone());
        } else if let Some(previous) = state.assets.get(asset)
            && previous.exists
        {
            baseline.insert(asset.clone());
            query.insert(asset.clone(), previous.digest.clone());
        }
    }
    let external_packages = external_packages.unwrap_or_else(|| scope.external_packages.resolve());
    diagnostics.baseline_units = baseline.len();
    diagnostics.query_units = query.len();
    let blocker_metadata = if diagnostics.enabled {
        build_blocker_metadata(state, specs, generated, scope.shared_libraries)
    } else {
        BTreeMap::new()
    };
    let owned_generated = if schedule.is_none() && *cycle_relevant {
        scratch
            .combined_generated
            .as_ref()
            .expect("combined generated populated")
            .clone()
    } else {
        scratch
            .combined_generated
            .take()
            .expect("combined generated populated")
    };
    Some(Assessment {
        query: query.into_iter().collect(),
        first_package: first_package.expect("a candidate supplied a package"),
        candidates,
        deleted,
        appeared,
        unstable_generated: stability.blocked,
        conditional_assets: stability.may_run.into_keys().collect(),
        generated: owned_generated,
        changed: changed_set.into_iter().map(str::to_owned).collect(),
        baseline,
        shared_assets: shared_assets.into_iter().map(str::to_owned).collect(),
        recorded_closure,
        external_units,
        external_packages,
        blocker_metadata,
    })
}

/// Compares effective signatures for every assessed candidate using
/// the preflight answers in `results`. Units the worker did not
/// answer for, answered without a fingerprint or deps, deleted units,
/// and generated assets whose producer cannot be proven stable all
/// leave the action content-keyed.
pub(super) fn evaluate(
    state: &GraphState,
    assessment: &Assessment,
    results: &BTreeMap<String, ApiUnitEvidence>,
    seed: &str,
    diagnostics: &mut CutoffDiagnostics,
) -> CutoffEvidence {
    let mut learned_edges = BTreeMap::new();
    let mut learned = BTreeMap::new();
    let mut edge_overrides = BTreeMap::new();
    let mut fingerprint_overrides = BTreeMap::new();
    let evidence_span = crate::wall::Span::new("cutoff_evaluate_evidence");
    let mut bound_fingerprints = bound_fingerprints(state);
    let mut unanswered_targets = BTreeSet::new();
    for (asset, digest) in &assessment.query {
        let evidence = results.get(asset);
        let fingerprint = evidence.and_then(|unit| unit.fingerprint.as_ref());
        let deps = evidence.and_then(|unit| unit.deps.as_ref());
        let baseline = assessment.baseline.contains(asset);
        if baseline {
            let recorded: BTreeSet<_> = state
                .resolver_dep_graph
                .get(asset)
                .into_iter()
                .flatten()
                .collect();
            match (fingerprint, deps) {
                (Some(fingerprint), Some(deps))
                    if recorded.is_empty() || deps.iter().collect::<BTreeSet<_>>() == recorded =>
                {
                    // Both folds use the same digest-verified committed bytes.
                    // A conditional unit still requires byte-identical settlement.
                    if recorded.is_empty() && !deps.is_empty() {
                        learned_edges.insert(asset.clone(), deps.clone());
                    }
                    bound_fingerprints.insert(asset.clone(), fingerprint.clone());
                }
                _ => {
                    unanswered_targets.insert(asset.as_str());
                    continue;
                }
            }
        } else {
            if let Some(deps) = deps {
                edge_overrides.insert(asset.clone(), deps.clone());
            }
            if let Some(fingerprint) = fingerprint {
                fingerprint_overrides.insert(asset.clone(), fingerprint.clone());
            }
            if fingerprint.is_none() || deps.is_none() {
                unanswered_targets.insert(asset.as_str());
            }
        }
        if evidence.is_some() {
            learned.insert(
                asset.clone(),
                fingerprint.map(|fingerprint| ApiFingerprintRecord {
                    digest: bare_digest(digest).to_owned(),
                    fingerprint: fingerprint.clone(),
                }),
            );
        }
    }
    drop(evidence_span);
    // Recorded-closure external units carry no per-unit fingerprint;
    // fold them with a config-seeded constant without persisting it
    // into `learned`. Units appearing only in `new_closure` stay
    // unbound so refreshed-dependency checks still reject them.
    for asset in &assessment.external_units {
        bound_fingerprints
            .entry(asset.clone())
            .or_insert_with(|| external_unit_fingerprint(seed, asset));
    }
    let all_roots: Vec<&str> = assessment
        .candidates
        .iter()
        .flat_map(|candidate| candidate.roots.iter().map(String::as_str))
        .collect();
    let old_graph = GraphView {
        base: &state.resolver_dep_graph,
        overrides: Some(&learned_edges),
    };
    let old_closure: HashSet<&str> = if !learned_edges.is_empty() {
        forward_closure(&old_graph, &all_roots)
    } else {
        assessment
            .recorded_closure
            .iter()
            .map(String::as_str)
            .collect()
    };
    // Adopted baseline edges describe the same committed bytes in both
    // views. Apply the same pub-cache rule to their newly reachable units,
    // never to units introduced only by refreshed imports.
    let mut external_units = assessment.external_units.len();
    let mut unbound_adopted = BTreeSet::new();
    for &asset in &old_closure {
        if assessment.recorded_closure.contains(asset) || bound_fingerprints.contains_key(asset) {
            continue;
        }
        if !assessment.generated.contains(asset)
            && !assessment.changed.contains(asset)
            && is_external(asset, &assessment.external_packages)
        {
            bound_fingerprints.insert(asset.to_owned(), external_unit_fingerprint(seed, asset));
            external_units += 1;
        } else {
            unbound_adopted.insert(asset);
        }
    }
    if diagnostics.enabled {
        let mut counts = MissingEvidenceCounts {
            closure_units: old_closure.len(),
            external_units,
            ..Default::default()
        };
        for &asset in &old_closure {
            if !bound_fingerprints.contains_key(asset) {
                counts.missing_units += 1;
                if assessment.generated.contains(asset) {
                    counts.missing_generated_units += 1;
                } else if state
                    .assets
                    .get(asset)
                    .is_none_or(|snapshot| !snapshot.exists)
                {
                    counts.missing_external_units += 1;
                } else {
                    counts.missing_other_units += 1;
                }
            }
        }
        diagnostics.missing_evidence = Some(counts);
    }
    edge_overrides.extend(learned_edges.clone());
    let new_graph = GraphView {
        base: &state.resolver_dep_graph,
        overrides: Some(&edge_overrides),
    };
    let old_fingerprints = FingerprintView {
        base: &bound_fingerprints,
        overrides: None,
    };
    let new_fingerprints = FingerprintView {
        base: &bound_fingerprints,
        overrides: Some(&fingerprint_overrides),
    };
    // Folds are per-unit values: compute them once per view over the
    // union of all candidates' roots instead of re-walking the
    // shared dependency tree (and re-hashing it) for every action.
    let new_closure = {
        let _closure_span = crate::wall::Span::new("cutoff_evaluate_closure");
        forward_closure(&new_graph, &all_roots)
    };
    let (old_folds, new_folds) = {
        let _fold_span = crate::wall::Span::new("cutoff_evaluate_fold");
        (
            fold_map(&old_closure, &old_graph, &old_fingerprints, seed),
            fold_map(&new_closure, &new_graph, &new_fingerprints, seed),
        )
    };
    let reverse_span = crate::wall::Span::new("cutoff_evaluate_reverse");
    let unclassified = || {
        new_closure
            .union(&old_closure)
            .copied()
            .filter(|asset| !assessment.recorded_closure.contains(*asset))
    };
    let generated_targets = assessment
        .unstable_generated
        .iter()
        .map(String::as_str)
        .chain(unclassified().filter(|asset| assessment.generated.contains(*asset)))
        .collect();
    unanswered_targets.extend(unclassified().filter(|asset| assessment.changed.contains(*asset)));
    let lifecycle_targets = assessment
        .deleted
        .iter()
        .chain(&assessment.appeared)
        .map(String::as_str)
        .collect();
    let conditional_targets: BTreeSet<_> = assessment
        .conditional_assets
        .iter()
        .map(String::as_str)
        .collect();
    let shared_targets = assessment
        .shared_assets
        .iter()
        .map(String::as_str)
        .collect();
    let [
        missing_old,
        generated_old,
        lifecycle_old,
        unanswered_old,
        conditional_old,
        shared_old,
    ] = reverse_reachable_sets(
        &old_graph,
        &all_roots,
        &old_closure,
        [
            &unbound_adopted,
            &generated_targets,
            &lifecycle_targets,
            &unanswered_targets,
            &conditional_targets,
            &shared_targets,
        ],
    );
    let refreshed_dependency_targets = edge_overrides
        .iter()
        .filter(|(asset, _)| !learned_edges.contains_key(*asset))
        .filter(|(asset, deps)| {
            let previous = state
                .resolver_dep_graph
                .get(*asset)
                .into_iter()
                .flatten()
                .collect::<BTreeSet<_>>();
            deps.iter().collect::<BTreeSet<_>>() != previous
        })
        .map(|(asset, _)| asset.as_str())
        .collect();
    let [
        generated_new,
        lifecycle_new,
        unanswered_new,
        conditional_new,
        shared_new,
        refreshed_roots,
    ] = reverse_reachable_sets(
        &new_graph,
        &all_roots,
        &new_closure,
        [
            &generated_targets,
            &lifecycle_targets,
            &unanswered_targets,
            &conditional_targets,
            &shared_targets,
            &refreshed_dependency_targets,
        ],
    );
    // Assessment collected obligations before adoption. Check the expanded
    // old view once per proof with a shared index. Any further generated
    // additions in the new view fail the refreshed-dependency check below.
    let mut adopted_reach = (!learned_edges.is_empty() && !conditional_targets.is_empty())
        .then(|| Reachability::build(&old_graph, &assessment.conditional_assets));
    drop(reverse_span);
    let mut clean_actions = BTreeSet::new();
    let mut deferred = BTreeMap::new();
    let mut scratch_counts: EvaluateCounts;
    let _candidates_span = crate::wall::Span::new("cutoff_evaluate_candidates");
    diagnostics.total_candidates = assessment.candidates.len();
    let has_main_check_generated_blocker = diagnostics.enabled
        && assessment.candidates.iter().any(|candidate| {
            let reaches = |roots: &BTreeSet<String>| candidate.reaches(roots);
            if !candidate.blocked_generated && reaches(&missing_old) {
                return false;
            }
            candidate.blocked_generated
                || reaches(&generated_old)
                || reaches(&generated_new)
                || match &candidate.deferred {
                    None => reaches(&conditional_old) || reaches(&conditional_new),
                    Some(_) => reaches(&shared_old) || reaches(&shared_new),
                }
        });
    let unclassified_generated: BTreeSet<String> = if has_main_check_generated_blocker {
        unclassified()
            .filter(|asset| {
                assessment.generated.contains(*asset)
                    && !assessment.unstable_generated.contains(*asset)
            })
            .map(str::to_owned)
            .collect()
    } else {
        BTreeSet::new()
    };
    let old_blocker_universe: BTreeSet<String> = if has_main_check_generated_blocker {
        assessment
            .unstable_generated
            .iter()
            .chain(&unclassified_generated)
            .chain(&assessment.conditional_assets)
            .chain(&assessment.shared_assets)
            .filter(|asset| old_closure.contains(asset.as_str()))
            .cloned()
            .collect()
    } else {
        BTreeSet::new()
    };
    let new_blocker_universe: BTreeSet<String> = if has_main_check_generated_blocker {
        assessment
            .unstable_generated
            .iter()
            .chain(&unclassified_generated)
            .chain(&assessment.conditional_assets)
            .chain(&assessment.shared_assets)
            .filter(|asset| new_closure.contains(asset.as_str()))
            .cloned()
            .collect()
    } else {
        BTreeSet::new()
    };
    // Metrics-only per-view reachability over the blocker universe; uses SCC
    // bitsets under the word limit, falling back to bounded cached per-root
    // walks (potentially quadratic if cache eviction occurs). When the
    // refreshed edges add nothing over the learned edges and both views
    // share the blocker universe, one index serves both views; old and new
    // reasons are still recorded separately. Asset-group aggregation is
    // proportional to the observed candidate-blocker pairs, which is the
    // quantity being reported; it runs only under the metrics flag.
    let share_blocker_reach =
        learned_edges == edge_overrides && old_blocker_universe == new_blocker_universe;
    let mut old_blocker_reach = (!old_blocker_universe.is_empty())
        .then(|| Reachability::build(&old_graph, &old_blocker_universe));
    let mut new_blocker_reach = (!share_blocker_reach && !new_blocker_universe.is_empty())
        .then(|| Reachability::build(&new_graph, &new_blocker_universe));
    let mut blocker_accum = diagnostics.enabled.then(BlockerGroupAccumulator::default);
    for candidate in &assessment.candidates {
        let reaches = |roots: &BTreeSet<String>| candidate.reaches(roots);
        let potentially_deferrable = candidate.deferred.is_some();
        let counts = if diagnostics.enabled {
            diagnostics
                .evaluate
                .entry(candidate.builder.clone())
                .or_default()
        } else {
            scratch_counts = EvaluateCounts::default();
            &mut scratch_counts
        };
        if !candidate.blocked_generated && reaches(&missing_old) {
            counts.missing_evidence += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    potentially_deferrable,
                    EvaluateOutcome::MissingEvidence,
                );
            }
            continue;
        }
        if candidate.blocked_generated
            || reaches(&generated_old)
            || reaches(&generated_new)
            || match &candidate.deferred {
                None => reaches(&conditional_old) || reaches(&conditional_new),
                Some(_) => reaches(&shared_old) || reaches(&shared_new),
            }
        {
            diagnostics.total_generated_blocked += 1;
            counts.generated_asset += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    potentially_deferrable,
                    EvaluateOutcome::GeneratedAsset,
                );
                // Only main-check and inherited assessment reasons are observed
                // here; obligation coverage is never evaluated for
                // main-check-blocked candidates and must not be fabricated.
                let (mut observed, subreason) = if candidate.blocked_generated {
                    assess_observed_reasons(candidate)
                } else {
                    (ObservedReasons::default(), None)
                };
                let mut blockers: BTreeMap<&str, BlockerAssetKind> = BTreeMap::new();
                if let Some(reach) = &mut old_blocker_reach {
                    let old_roots = candidate
                        .roots
                        .iter()
                        .filter(|root| {
                            generated_old.contains(root.as_str())
                                || if potentially_deferrable {
                                    shared_old.contains(root.as_str())
                                } else {
                                    conditional_old.contains(root.as_str())
                                }
                        })
                        .map(String::as_str);
                    reach.for_each_reachable(old_roots, |asset| {
                        let Some(asset_ref) = old_blocker_universe.get(asset).map(String::as_str)
                        else {
                            return;
                        };
                        if assessment.unstable_generated.contains(asset_ref) {
                            observed.insert(GeneratedBlockerReason::EvaluateGeneratedUnstableOld);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                kind_for_unstable(&assessment.blocker_metadata, asset_ref),
                            );
                        } else if unclassified_generated.contains(asset_ref) {
                            observed
                                .insert(GeneratedBlockerReason::EvaluateGeneratedUnclassifiedOld);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                kind_for_unclassified(&assessment.blocker_metadata, asset_ref),
                            );
                        } else if !potentially_deferrable
                            && assessment.conditional_assets.contains(asset_ref)
                        {
                            observed.insert(GeneratedBlockerReason::EvaluateConditionalOld);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                BlockerAssetKind::ConditionalGenerated,
                            );
                        }
                        if potentially_deferrable && assessment.shared_assets.contains(asset_ref) {
                            observed.insert(GeneratedBlockerReason::EvaluateSharedOld);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                kind_for_shared(&assessment.blocker_metadata, asset_ref),
                            );
                        }
                    });
                }
                let new_reach = if share_blocker_reach {
                    &mut old_blocker_reach
                } else {
                    &mut new_blocker_reach
                };
                if let Some(reach) = new_reach {
                    let new_roots = candidate
                        .roots
                        .iter()
                        .filter(|root| {
                            generated_new.contains(root.as_str())
                                || if potentially_deferrable {
                                    shared_new.contains(root.as_str())
                                } else {
                                    conditional_new.contains(root.as_str())
                                }
                        })
                        .map(String::as_str);
                    reach.for_each_reachable(new_roots, |asset| {
                        let Some(asset_ref) = new_blocker_universe.get(asset).map(String::as_str)
                        else {
                            return;
                        };
                        if assessment.unstable_generated.contains(asset_ref) {
                            observed.insert(GeneratedBlockerReason::EvaluateGeneratedUnstableNew);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                kind_for_unstable(&assessment.blocker_metadata, asset_ref),
                            );
                        } else if unclassified_generated.contains(asset_ref) {
                            observed
                                .insert(GeneratedBlockerReason::EvaluateGeneratedUnclassifiedNew);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                kind_for_unclassified(&assessment.blocker_metadata, asset_ref),
                            );
                        } else if !potentially_deferrable
                            && assessment.conditional_assets.contains(asset_ref)
                        {
                            observed.insert(GeneratedBlockerReason::EvaluateConditionalNew);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                BlockerAssetKind::ConditionalGenerated,
                            );
                        }
                        if potentially_deferrable && assessment.shared_assets.contains(asset_ref) {
                            observed.insert(GeneratedBlockerReason::EvaluateSharedNew);
                            insert_blocker(
                                &mut blockers,
                                asset_ref,
                                kind_for_shared(&assessment.blocker_metadata, asset_ref),
                            );
                        }
                    });
                }
                debug_assert!(observed.primary().is_some());
                diagnostics.record_generated_blocker_reasons(
                    &candidate.builder,
                    potentially_deferrable,
                    observed,
                    subreason,
                );
                if let Some(accum) = &mut blocker_accum {
                    accum.record_candidate(
                        &candidate.builder,
                        &blockers,
                        &assessment.blocker_metadata,
                    );
                }
            }
            continue;
        }
        if reaches(&lifecycle_old) || reaches(&lifecycle_new) {
            counts.deleted_or_appeared += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    potentially_deferrable,
                    EvaluateOutcome::DeletedOrAppeared,
                );
            }
            continue;
        }
        if reaches(&unanswered_old) || reaches(&unanswered_new) {
            counts.unanswered_unit += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    potentially_deferrable,
                    EvaluateOutcome::UnansweredUnit,
                );
            }
            continue;
        }
        let folds = candidate
            .roots
            .iter()
            .map(|root| old_folds.get(root).zip(new_folds.get(root)));
        if folds.clone().any(|fold| fold.is_none()) {
            counts.missing_evidence += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    potentially_deferrable,
                    EvaluateOutcome::MissingEvidence,
                );
            }
            continue;
        }
        if folds.flatten().any(|(old, new)| old != new) {
            counts.signature_changed += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    potentially_deferrable,
                    EvaluateOutcome::SignatureChanged,
                );
            }
            continue;
        }
        if let Some(proof) = &candidate.deferred {
            if let Some(index) = &mut adopted_reach {
                let mut uncovered = false;
                let mut uncovered_blockers: BTreeMap<&str, BlockerAssetKind> = BTreeMap::new();
                let roots = candidate
                    .roots
                    .iter()
                    .filter(|root| conditional_old.contains(root.as_str()))
                    .map(String::as_str);
                index.for_each_reachable(roots, |asset| {
                    // Assessment emits obligations in asset order.
                    if proof
                        .obligations
                        .binary_search_by(|o| o.asset.as_str().cmp(asset))
                        .is_err()
                    {
                        uncovered = true;
                        if diagnostics.enabled
                            && let Some(asset_ref) =
                                assessment.conditional_assets.get(asset).map(String::as_str)
                        {
                            insert_blocker(
                                &mut uncovered_blockers,
                                asset_ref,
                                BlockerAssetKind::ObligationUncoveredConditional,
                            );
                        }
                    }
                });
                if uncovered {
                    diagnostics.total_generated_blocked += 1;
                    counts.generated_asset += 1;
                    if diagnostics.enabled {
                        diagnostics.record_cross(
                            &candidate.builder,
                            true,
                            EvaluateOutcome::GeneratedAsset,
                        );
                        let mut observed = ObservedReasons::default();
                        observed.insert(GeneratedBlockerReason::EvaluateObligationUncovered);
                        diagnostics.record_generated_blocker_reasons(
                            &candidate.builder,
                            true,
                            observed,
                            None,
                        );
                        if let Some(accum) = &mut blocker_accum {
                            accum.record_candidate(
                                &candidate.builder,
                                &uncovered_blockers,
                                &assessment.blocker_metadata,
                            );
                        }
                    }
                    continue;
                }
            }
            if reaches(&refreshed_roots) {
                let roots: Vec<_> = candidate.roots.iter().map(String::as_str).collect();
                let old = forward_closure(&old_graph, &roots);
                let new = forward_closure(&new_graph, &roots);
                if new.difference(&old).any(|&asset| {
                    assessment.changed.contains(asset)
                        || assessment.generated.contains(asset)
                        || !bound_fingerprints.contains_key(asset)
                }) {
                    counts.missing_evidence += 1;
                    if diagnostics.enabled {
                        diagnostics.record_cross(
                            &candidate.builder,
                            true,
                            EvaluateOutcome::MissingEvidence,
                        );
                    }
                    continue;
                }
            }
            diagnostics.total_waived += 1;
            counts.deferred += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(&candidate.builder, true, EvaluateOutcome::Deferred);
            }
            deferred.insert(candidate.key.clone(), proof.clone());
        } else {
            diagnostics.total_waived += 1;
            counts.signature_unchanged += 1;
            if diagnostics.enabled {
                diagnostics.record_cross(
                    &candidate.builder,
                    false,
                    EvaluateOutcome::SignatureUnchanged,
                );
            }
            clean_actions.insert(candidate.key.clone());
        }
    }
    if let Some(accum) = blocker_accum {
        diagnostics.generated_blocker_assets = accum.finish();
    }
    // A deferred action is a leaf. Even same-phase resolver consumption
    // must exclude every obligated producer from the activation wave.
    debug_assert!(deferred.values().all(|proof| {
        proof
            .obligations
            .iter()
            .all(|obligation| !deferred.contains_key(&obligation.producer))
    }));
    CutoffEvidence {
        clean_actions,
        deferred,
        learned_edges,
        learned,
    }
}

/// A phase-hidden unit can be reported with empty edges during execution.
/// Retain the verified edges only while the committed bytes still apply.
pub(super) fn merge_baseline_edges(
    state: &mut GraphState,
    edges: BTreeMap<String, Vec<String>>,
    transaction: &super::transaction::PendingTransaction,
) {
    for (asset, deps) in edges {
        if transaction.deleted_overlay.contains(&asset)
            || transaction.source_edits.contains_key(&asset)
        {
            continue;
        }
        if let Some(output) = transaction.pending_outputs.get(&asset)
            && state
                .assets
                .get(&asset)
                .is_none_or(|previous| previous.digest != output.digest)
        {
            continue;
        }
        state.resolver_dep_graph.insert(asset, deps);
    }
}

fn action_resolver_roots(action: &crate::graph::ActionState) -> Vec<String> {
    let direct: BTreeSet<&str> = action.reads.iter().map(String::as_str).collect();
    action
        .resolver_entrypoints
        .iter()
        .cloned()
        .chain(
            action
                .resolver_reads
                .iter()
                .filter(|asset| !direct.contains(asset.as_str()))
                .cloned(),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Finds non-generated, non-external source units in the resolver closures of
/// opted-in actions executed in this transaction that still lack a fingerprint
/// bound to their current snapshot digest.
///
/// An earlier opted-out action on the same resident worker can load a shared
/// library into the worker's `LibraryCycleGraphLoader` with fingerprint
/// learning disabled; a later opted-in action on that worker reuses the cached
/// graph entry without re-loading or fingerprinting the unit (ADR 0056). Under
/// single-worker or adaptive-pool execution no second cold worker necessarily
/// visits that unit, so the frontend backfills these missing source units on
/// the warm resident pool before committing the graph.
pub(super) fn missing_source_fingerprints(
    state: &GraphState,
    specs: &[BuildSpec],
    transaction: &super::transaction::PendingTransaction,
    expected_outputs: &BTreeSet<String>,
    asset_digests: &BTreeMap<String, String>,
    load_external_packages: impl FnOnce() -> Arc<BTreeSet<String>>,
) -> Vec<(String, String)> {
    let mut roots: HashSet<&str> = HashSet::new();
    let mut direct: HashSet<&str> = HashSet::new();
    for spec in specs {
        if !spec.instance.api_cutoff {
            continue;
        }
        let Some(action) = transaction.pending_actions.get(&spec.action_key()) else {
            continue;
        };
        if action.status != "success"
            || !action.resolver_content_reads.is_empty()
            || (action.resolver_entrypoints.is_empty() && action.resolver_reads.is_empty())
        {
            continue;
        }
        // Always include entrypoints; exclude direct reads from resolver_reads
        // (matching `action_resolver_roots`).
        roots.extend(action.resolver_entrypoints.iter().map(String::as_str));
        if !action.resolver_reads.is_empty() {
            direct.clear();
            direct.extend(action.reads.iter().map(String::as_str));
            for asset in &action.resolver_reads {
                if !direct.contains(asset.as_str()) {
                    roots.insert(asset.as_str());
                }
            }
        }
    }
    if roots.is_empty() {
        return Vec::new();
    }
    let root_refs: Vec<&str> = roots.into_iter().collect();
    let recorded = GraphView {
        base: &state.resolver_dep_graph,
        overrides: None,
    };
    let closure = forward_closure(&recorded, &root_refs);
    let mut load_external = Some(load_external_packages);
    let mut external_packages: Option<Arc<BTreeSet<String>>> = None;
    let mut missing = Vec::new();
    for &asset in &closure {
        if expected_outputs.contains(asset)
            || transaction.overlay.contains_key(asset)
            || transaction.deleted_overlay.contains(asset)
            || transaction.source_edits.contains_key(asset)
            || state.has_api_fingerprint_report(asset)
        {
            continue;
        }
        let Some(digest) = asset_digests.get(asset) else {
            continue;
        };
        let expected_digest = bare_digest(digest);
        if state
            .asset_fingerprints
            .get(asset)
            .is_some_and(|record| record.digest == expected_digest)
        {
            continue;
        }
        let external = external_packages
            .get_or_insert_with(|| load_external.take().expect("external packages loaded once")());
        if is_external(asset, external) {
            continue;
        }
        missing.push((asset.to_owned(), digest.clone()));
    }
    missing.sort_by(|a, b| a.0.cmp(&b.0));
    missing
}

/// Converts digest-verified `api_fingerprint_query` responses into
/// graph-mergeable fingerprint records.
pub(super) fn fingerprint_records_from_evidence(
    entries: &[(String, String)],
    results: &BTreeMap<String, ApiUnitEvidence>,
) -> BTreeMap<String, Option<ApiFingerprintRecord>> {
    let mut learned = BTreeMap::new();
    for (asset, digest) in entries {
        let Some(evidence) = results.get(asset) else {
            continue;
        };
        learned.insert(
            asset.clone(),
            evidence
                .fingerprint
                .as_ref()
                .map(|fingerprint| ApiFingerprintRecord {
                    digest: bare_digest(digest).to_owned(),
                    fingerprint: fingerprint.clone(),
                }),
        );
    }
    learned
}

fn assess_observed_reasons(
    candidate: &Candidate,
) -> (ObservedReasons, Option<ConditionalNotDeferredSubreason>) {
    let mut observed = ObservedReasons::default();
    match candidate.assess_status {
        CandidateAssessStatus::BlockedUnstable { also_conditional } => {
            observed.insert(GeneratedBlockerReason::AssessmentBlockedUnstable);
            if also_conditional {
                observed.insert(GeneratedBlockerReason::AssessmentConditionalNotDeferred);
            }
            (observed, None)
        }
        CandidateAssessStatus::ConditionalNotDeferred(subreason) => {
            observed.insert(GeneratedBlockerReason::AssessmentConditionalNotDeferred);
            (observed, Some(subreason))
        }
        CandidateAssessStatus::Clear | CandidateAssessStatus::Deferred => {
            observed.insert(GeneratedBlockerReason::AssessmentBlockedUnstable);
            (observed, None)
        }
    }
}

fn kind_for_unstable(
    metadata: &BTreeMap<String, BlockerAssetInfo>,
    asset: &str,
) -> BlockerAssetKind {
    if metadata
        .get(asset)
        .is_some_and(|info| info.is_shared_part_contribution)
    {
        BlockerAssetKind::SharedPartContribution
    } else {
        BlockerAssetKind::UnstableGenerated
    }
}

fn kind_for_unclassified(
    metadata: &BTreeMap<String, BlockerAssetInfo>,
    asset: &str,
) -> BlockerAssetKind {
    if metadata
        .get(asset)
        .is_some_and(|info| info.is_shared_part_contribution)
    {
        BlockerAssetKind::SharedPartContribution
    } else {
        BlockerAssetKind::UnclassifiedGenerated
    }
}

fn kind_for_shared(metadata: &BTreeMap<String, BlockerAssetInfo>, asset: &str) -> BlockerAssetKind {
    match metadata.get(asset).and_then(|info| info.shared_role) {
        Some(SharedAssetRole::Part) => BlockerAssetKind::SharedLibraryPart,
        Some(SharedAssetRole::OwnerInput) => BlockerAssetKind::SharedLibraryOwnerInput,
        None => BlockerAssetKind::SharedLibraryAsset,
    }
}

/// Builds metrics-only metadata for assets that can be blockers (the generated
/// universe plus shared-library scope assets; the generated universe covers
/// every planned and recorded output, so this is linear in output count and
/// only runs with metrics on): planned producer builder/phase
/// (falling back to unique recorded owner builder with `producer_phase = None`
/// when no planned producer exists; `None` when absent or ambiguous),
/// shared-part ownership, and shared-library scope roles.
fn build_blocker_metadata(
    state: &GraphState,
    specs: &[BuildSpec],
    generated: &BTreeSet<String>,
    shared_libraries: Option<&super::shared_parts::SharedLibraryPlan>,
) -> BTreeMap<String, BlockerAssetInfo> {
    let (shared_parts, shared_owner_inputs) = shared_libraries
        .map(super::shared_parts::SharedLibraryPlan::cutoff_scope_roles)
        .unwrap_or_default();
    let mut relevant: BTreeSet<&str> = generated.iter().map(String::as_str).collect();
    relevant.extend(shared_parts.iter().copied());
    relevant.extend(shared_owner_inputs.iter().copied());
    if relevant.is_empty() {
        return BTreeMap::new();
    }
    let mut planned: BTreeMap<&str, Option<&BuildSpec>> = BTreeMap::new();
    let mut owns_part_assets: BTreeSet<&str> = BTreeSet::new();
    for spec in specs {
        for output in &spec.outputs {
            let asset = output.as_str();
            if !relevant.contains(asset) {
                continue;
            }
            if super::shared_parts::owns_part(spec, asset) {
                owns_part_assets.insert(asset);
            }
            planned
                .entry(asset)
                .and_modify(|existing| *existing = None)
                .or_insert(Some(spec));
        }
    }
    let mut recorded: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for action in state.actions.values() {
        for output in &action.outputs {
            let asset = output.as_str();
            if !relevant.contains(asset) {
                continue;
            }
            recorded
                .entry(asset)
                .and_modify(|existing| *existing = None)
                .or_insert(Some(action.builder.as_str()));
        }
    }
    let mut metadata = BTreeMap::new();
    for asset in relevant {
        let (producer_builder, producer_phase) = match planned.get(asset) {
            Some(Some(spec)) => (
                Some(spec.instance.builder.id.clone()),
                Some(spec.instance.phase),
            ),
            Some(None) => (None, None),
            None => match recorded.get(asset) {
                Some(Some(builder)) => (Some((*builder).to_owned()), None),
                _ => (None, None),
            },
        };
        let shared_role = if shared_parts.contains(asset) {
            Some(SharedAssetRole::Part)
        } else if shared_owner_inputs.contains(asset) {
            Some(SharedAssetRole::OwnerInput)
        } else {
            None
        };
        metadata.insert(
            asset.to_owned(),
            BlockerAssetInfo {
                producer_builder,
                producer_phase,
                is_shared_part_contribution: owns_part_assets.contains(asset),
                shared_role,
            },
        );
    }
    metadata
}

fn external_unit_fingerprint(seed: &str, asset: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"external-unit-v1\0");
    hasher.update(&(seed.len() as u32).to_be_bytes());
    hasher.update(seed.as_bytes());
    hasher.update(&(asset.len() as u32).to_be_bytes());
    hasher.update(asset.as_bytes());
    format!("external-v1:{}", hasher.finalize().to_hex())
}

#[cfg(test)]
mod mbt;
#[cfg(test)]
mod tests;
