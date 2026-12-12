//! API-signature cutoff for opted-in resolver observations (ADRs 0056 and 0061).
//! Preflight folds the recorded and refreshed resolver graphs. Unstable
//! generated units can support a conditional proof settled during execution.

mod diagnostics;
mod fold;
mod stability;

use diagnostics::{AssessCounts, EvaluateCounts, MissingEvidenceCounts};
pub(super) use diagnostics::{BoundaryCounts, BoundaryOutcome, CutoffDiagnostics};
use fold::{
    FingerprintView, GraphView, Reachability, bound_fingerprints, fold_map, forward_closure,
    reverse_reachable_sets,
};
#[cfg(test)]
use fold::{UniverseReachability, fold_all};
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

use crate::builder::BuilderKind;
use crate::digest::bare_digest;
use crate::graph::{DirtyContext, GraphState};
use crate::plan::BuildSpec;
use crate::protocol::ApiFingerprintRecord;
use crate::snapshot::Snapshot;
use crate::worker::ApiUnitEvidence;
use std::collections::{BTreeMap, BTreeSet};

/// The outcome of a stage 4 preflight: the actions whose resolver
/// observations are proven unchanged, plus the fingerprints the
/// preflight learned, to merge into the graph with the build's save.
pub(super) struct CutoffEvidence {
    pub(super) clean_actions: BTreeSet<String>,
    pub(super) deferred: DeferredActions,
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
    transaction: &super::transaction::PendingTransaction,
) -> BoundaryOutcome {
    let mut changed = false;
    for obligation in &proof.obligations {
        let Some(digest) =
            transaction.staged_output_digest(&obligation.producer, &obligation.asset)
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

#[derive(Default)]
pub(super) struct DeferralScope<'a> {
    pub(super) shared_libraries: Option<&'a super::shared_parts::SharedLibraryPlan>,
    pub(super) conflicts: BTreeSet<String>,
    pub(super) disabled: bool,
    /// Package names rooted strictly inside the pub cache (hosted/git).
    /// Only units belonging to these packages are eligible for external
    /// constant folding; mutable path/local dependencies stay outside
    /// this set even when absent from the snapshot.
    pub(super) external_packages: BTreeSet<String>,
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
    /// Non-generated units in `recorded_closure` from pub-cache
    /// external packages (`scope.external_packages`) absent from the
    /// previous snapshot (`exists=true`) and unchanged across the
    /// build boundary. Folded with a config-seeded constant
    /// fingerprint during evaluation.
    external_units: BTreeSet<String>,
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
    assess_scheduled(
        state,
        specs,
        context,
        current_snapshot,
        generated,
        scope,
        None,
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
pub(super) fn assess_scheduled(
    state: &GraphState,
    specs: &[BuildSpec],
    context: &DirtyContext<'_>,
    current_snapshot: &Snapshot,
    generated: &BTreeSet<String>,
    scope: &DeferralScope<'_>,
    schedule: Option<&BTreeSet<String>>,
    cycle_relevant: &mut bool,
    diagnostics: &mut CutoffDiagnostics,
) -> Option<Assessment> {
    let changed = context.changed();
    diagnostics.changed_units = changed.len();
    diagnostics.generated_assets = generated.len();
    if changed.is_empty() || state.actions.is_empty() {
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
        let direct: BTreeSet<&str> = action.reads.iter().map(String::as_str).collect();
        let roots: Vec<String> = action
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
            .collect();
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
            deferred: None,
        });
    }
    drop(candidates_span);
    if candidates.is_empty() {
        return None;
    }
    diagnostics.total_candidates = candidates.len();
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
    let generated: BTreeSet<_> = generated
        .iter()
        .cloned()
        .chain(specs.iter().flat_map(|spec| spec.outputs.iter().cloned()))
        .collect();
    for &asset in &changed_set {
        if !closure.contains(asset) || generated.contains(asset) {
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
            .filter(|asset| generated.contains(*asset))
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
        generated: &generated,
        current_snapshot,
        conflicts: &scope.conflicts,
        schedule,
    };
    let mut reachability =
        if !state.was_filtered && generated.iter().any(|asset| closure.contains(asset)) {
            Reachability::build(&recorded, &generated)
        } else {
            Reachability::cached(&recorded, &generated)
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
                    if any_producer_on_cycle(state, specs, &generated, &mut reachability, &blocked)
                    {
                        *cycle_relevant = true;
                    }
                }
                for candidate in &candidates {
                    let reaches_blocked = candidate.reaches(&early_blocked_roots);
                    if reaches_blocked {
                        diagnostics.total_generated_blocked += 1;
                    }
                    if diagnostics.enabled {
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
    // Stable assets without a bound fingerprint earn one from their
    // committed bytes: the query is digest-checked and the answer is
    // only trusted when its direct edges match the recorded ones
    // (see `evaluate`). This is independent of the deferral logic
    // below, so it is registered before that block's early returns.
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
    if !blocked_targets.is_empty() || !conditional_targets.is_empty() || !lifecycle.is_empty() {
        let [
            generated_roots,
            lifecycle_roots,
            conditional_roots,
            shared_roots,
        ] = {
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
        };
        let _deferred_span = crate::wall::Span::new("cutoff_assess_deferred");
        let specs_by_key: BTreeMap<_, _> =
            specs.iter().map(|spec| (spec.action_key(), spec)).collect();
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
            let conditional = candidate.reaches(&conditional_roots);
            candidate.blocked_generated = candidate.reaches(&generated_roots) || conditional;
            if !conditional
                || candidate.reaches(&generated_roots)
                || candidate.reaches(&lifecycle_roots)
            {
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
                continue;
            }
            if non_leaves.contains(&candidate.key) {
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
                        if *phase >= spec.instance.phase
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
                continue;
            }
            let obligations: Vec<Obligation> = assets
                .into_iter()
                .map(|asset| stability.may_run[asset].1.clone())
                .collect();
            // Unbound conditional assets in `stability.may_run` are
            // already registered in `baseline` and `query` above.
            candidate.blocked_generated = false;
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
            for candidate in &candidates {
                if candidate.blocked_generated {
                    diagnostics.total_generated_blocked += 1;
                }
                if diagnostics.enabled {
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
            }
            return None;
        }
    }
    let external_units: BTreeSet<String> = closure
        .iter()
        .filter(|asset| {
            asset
                .split_once('|')
                .is_some_and(|(package, _)| scope.external_packages.contains(package))
                && !generated.contains(*asset)
                && state
                    .assets
                    .get(asset.as_str())
                    .is_none_or(|previous| !previous.exists)
                && !changed_set.contains(asset.as_str())
                && !deleted.contains(*asset)
                && !appeared.contains(*asset)
        })
        .cloned()
        .collect();
    diagnostics.baseline_units = baseline.len();
    diagnostics.query_units = query.len();
    Some(Assessment {
        query: query.into_iter().collect(),
        first_package: first_package.expect("a candidate supplied a package"),
        candidates,
        deleted,
        appeared,
        unstable_generated: stability.blocked,
        conditional_assets: stability.may_run.into_keys().collect(),
        generated,
        changed: changed_set.into_iter().map(str::to_owned).collect(),
        baseline,
        shared_assets: shared_assets.into_iter().map(str::to_owned).collect(),
        recorded_closure: closure,
        external_units,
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
    let old_graph = GraphView {
        base: &state.resolver_dep_graph,
        overrides: None,
    };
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
                    if deps.iter().collect::<BTreeSet<_>>() == recorded =>
                {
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
    if diagnostics.enabled {
        let mut counts = MissingEvidenceCounts {
            closure_units: assessment.recorded_closure.len(),
            external_units: assessment.external_units.len(),
            ..Default::default()
        };
        for asset in &assessment.recorded_closure {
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
    let all_roots: Vec<&str> = assessment
        .candidates
        .iter()
        .flat_map(|candidate| candidate.roots.iter().map(String::as_str))
        .collect();
    let new_closure = {
        let _closure_span = crate::wall::Span::new("cutoff_evaluate_closure");
        forward_closure(&new_graph, &all_roots)
    };
    let (old_folds, new_folds) = {
        let _fold_span = crate::wall::Span::new("cutoff_evaluate_fold");
        (
            fold_map(
                &assessment.recorded_closure,
                &old_graph,
                &old_fingerprints,
                seed,
            ),
            fold_map(&new_closure, &new_graph, &new_fingerprints, seed),
        )
    };
    let reverse_span = crate::wall::Span::new("cutoff_evaluate_reverse");
    let generated_targets = assessment
        .unstable_generated
        .iter()
        .map(String::as_str)
        .chain(
            new_closure
                .difference(&assessment.recorded_closure)
                .filter(|asset| assessment.generated.contains(*asset))
                .map(String::as_str),
        )
        .collect();
    unanswered_targets.extend(
        new_closure
            .difference(&assessment.recorded_closure)
            .filter(|asset| assessment.changed.contains(*asset))
            .map(String::as_str),
    );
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
    let [generated_old, lifecycle_old, unanswered_old] = reverse_reachable_sets(
        &old_graph,
        &all_roots,
        &assessment.recorded_closure,
        [&generated_targets, &lifecycle_targets, &unanswered_targets],
    );
    let refreshed_dependency_targets = edge_overrides
        .iter()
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
    drop(reverse_span);
    let mut clean_actions = BTreeSet::new();
    let mut deferred = BTreeMap::new();
    let mut scratch_counts: EvaluateCounts;
    let _candidates_span = crate::wall::Span::new("cutoff_evaluate_candidates");
    diagnostics.total_candidates = assessment.candidates.len();
    for candidate in &assessment.candidates {
        let reaches = |roots: &BTreeSet<String>| candidate.reaches(roots);
        let counts = if diagnostics.enabled {
            diagnostics
                .evaluate
                .entry(candidate.builder.clone())
                .or_default()
        } else {
            scratch_counts = EvaluateCounts::default();
            &mut scratch_counts
        };
        if candidate.blocked_generated
            || reaches(&generated_old)
            || reaches(&generated_new)
            || match &candidate.deferred {
                None => reaches(&conditional_new),
                Some(_) => reaches(&shared_new),
            }
        {
            diagnostics.total_generated_blocked += 1;
            counts.generated_asset += 1;
            continue;
        }
        if reaches(&lifecycle_old) || reaches(&lifecycle_new) {
            counts.deleted_or_appeared += 1;
            continue;
        }
        if reaches(&unanswered_old) || reaches(&unanswered_new) {
            counts.unanswered_unit += 1;
            continue;
        }
        let folds = candidate
            .roots
            .iter()
            .map(|root| old_folds.get(root).zip(new_folds.get(root)));
        if folds.clone().any(|fold| fold.is_none()) {
            counts.missing_evidence += 1;
            continue;
        }
        if folds.flatten().any(|(old, new)| old != new) {
            counts.signature_changed += 1;
            continue;
        }
        if let Some(proof) = &candidate.deferred {
            if reaches(&refreshed_roots) {
                let roots: Vec<_> = candidate.roots.iter().map(String::as_str).collect();
                let old = forward_closure(&old_graph, &roots);
                let new = forward_closure(&new_graph, &roots);
                if new.difference(&old).any(|asset| {
                    assessment.changed.contains(asset)
                        || assessment.generated.contains(asset)
                        || !bound_fingerprints.contains_key(asset)
                }) {
                    counts.missing_evidence += 1;
                    continue;
                }
            }
            diagnostics.total_waived += 1;
            counts.deferred += 1;
            deferred.insert(candidate.key.clone(), proof.clone());
        } else {
            diagnostics.total_waived += 1;
            counts.signature_unchanged += 1;
            clean_actions.insert(candidate.key.clone());
        }
    }
    CutoffEvidence {
        clean_actions,
        deferred,
        learned,
    }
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
