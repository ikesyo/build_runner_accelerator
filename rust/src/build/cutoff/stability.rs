use super::{Obligation, Reachability};
use crate::builder::{BuildTo, BuilderKind};
use crate::digest::bare_digest;
use crate::graph::{ActionState, GraphState};
use crate::plan::BuildSpec;
use crate::snapshot::Snapshot;
use crate::workspace::asset_matches_glob;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Inputs to the byte-stability proof over the producer graph.
pub(super) struct StabilityInputs<'a> {
    pub(super) changed: &'a BTreeSet<&'a str>,
    pub(super) tainted: &'a std::collections::HashSet<&'a str>,
    pub(super) generated: &'a BTreeSet<String>,
    pub(super) current_snapshot: &'a Snapshot,
    pub(super) conflicts: &'a BTreeSet<String>,
    /// Action keys a conservative dirty expansion (cutoff evidence
    /// disabled) may schedule in this pass, when the caller computed
    /// one. A consumption cycle whose members are all absent from
    /// this set has an independent idleness witness: the synthetic
    /// cycle seed is suppressed for that component, while real seeds,
    /// propagation edges and every independent disqualifier stay.
    /// `None` means no schedule evidence: cycles seed as before.
    pub(super) schedule: Option<&'a BTreeSet<String>>,
}

#[derive(Default)]
pub(super) struct GeneratedStability {
    pub(super) blocked: BTreeSet<String>,
    pub(super) may_run: BTreeMap<String, (u32, Obligation)>,
    /// Stable assets whose recorded fingerprint is not bound to the
    /// recorded bytes. Their bytes are proven unchanged, so a
    /// baseline query over the committed bytes can supply the
    /// fingerprint instead of blocking the candidate.
    pub(super) stable_unbound: BTreeSet<String>,
    /// Whether a consumption cycle sits in the reached subgraph
    /// while some relevant asset is blocked or carries an
    /// obligation, so the caller can tell whether schedule evidence
    /// could change the outcome.
    pub(super) cycle_relevant: bool,
}

#[cfg(test)]
thread_local! {
    static STABILITY_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn stability_call_count() -> usize {
    STABILITY_CALLS.with(|calls| calls.get())
}

#[cfg(test)]
pub(super) fn reset_stability_call_count() {
    STABILITY_CALLS.with(|calls| calls.set(0));
}

pub(super) fn unstable_generated_assets(
    state: &GraphState,
    specs: &[BuildSpec],
    inputs: &StabilityInputs<'_>,
    closure: &HashSet<&str>,
    reachability: &mut Reachability<'_>,
) -> GeneratedStability {
    #[cfg(test)]
    STABILITY_CALLS.with(|calls| calls.set(calls.get() + 1));
    let generated = inputs.generated;
    // The universe contains recorded outputs and current declarations.
    let relevant: Vec<&String> = generated
        .iter()
        .filter(|asset| closure.contains(asset.as_str()))
        .collect();
    if relevant.is_empty() {
        return GeneratedStability::default();
    }
    if state.was_filtered {
        // The first unfiltered build after a filtered one inherits
        // action records a filtered commit pruned or kept under
        // different demand, so producer stability cannot be proven
        // from them. The next build relearns from a full commit.
        return GeneratedStability {
            blocked: relevant.into_iter().cloned().collect(),
            ..Default::default()
        };
    }
    // Byte stability is a least fixpoint over the producer
    // subgraph the relevant assets reach: an asset is unstable
    // when it changed, has no producer in the plan, is assembled
    // as a shared part, or its producer is dirty; a producer is
    // dirty when a non-recursive channel says it can rerun (see
    // producer_seed_dirty) or when a generated asset it consumes
    // is unstable. Byte stability is deliberately separate from
    // fingerprint availability: an intermediate generated asset
    // (a generated JSON a part producer reads, say) has no API
    // fingerprint and needs none; only the relevant assets, the
    // ones entering a candidate's signature fold, require a bound
    // record, checked at the end.
    let index = ProducerIndex::build(state, specs);
    let subgraph = discover_subgraph(state, &index, generated, reachability, &relevant);
    let seeded = seed_unstable_assets(&subgraph, inputs, &index);
    let (unstable_assets, dirty_producers) =
        propagate_instability(state, inputs, &index, &subgraph, seeded);
    let mut stability = classify_relevant(
        state,
        inputs,
        &index,
        &relevant,
        &unstable_assets,
        &dirty_producers,
        &subgraph.cycles,
    );
    // Schedule evidence can only matter when a cycle sits in the
    // reached subgraph and some relevant asset's outcome is a block
    // or an obligation: the synthetic seed (or its propagation to a
    // downstream producer) is then part of why that outcome holds.
    stability.cycle_relevant = !subgraph.cycles.is_empty()
        && (!stability.blocked.is_empty() || !stability.may_run.is_empty());
    stability
}

/// Whether any of `assets` is produced by a producer on a
/// consumption cycle detectable on the restricted edge set (see
/// `direct_cycle_producers`). Used on the cheap certainly-blocked
/// path, which returns before the full proof runs.
pub(super) fn any_producer_on_cycle(
    state: &GraphState,
    specs: &[BuildSpec],
    generated: &BTreeSet<String>,
    reachability: &mut Reachability<'_>,
    assets: &[&String],
) -> bool {
    if assets.is_empty() {
        return false;
    }
    let index = ProducerIndex::build(state, specs);
    let cycle_producers = direct_cycle_producers(state, &index, generated, reachability, assets);
    !cycle_producers.is_empty()
        && assets.iter().any(|asset| {
            index
                .producers
                .get(asset.as_str())
                .is_some_and(|spec| cycle_producers.contains(&spec.action_key()))
        })
}

/// The relevant generated assets that are blocked no matter how the
/// stability fixpoint turns out, proven from recorded state alone.
/// The only graph work is the restricted cycle check (producer
/// discovery and resolver reachability queries without glob matching);
/// the seed, propagation and classification stages of the full
/// proof do not run.
/// An asset qualifies outright when a seed condition already makes
/// it unstable and the same condition disqualifies its reuse
/// obligation (changed, ambiguous, conflicted, producer-less, a
/// shared part, a recorded owner that is missing or does not match
/// the planned producer, or a producer on a consumption cycle —
/// detected on a restricted edge set that omits glob matches, so a
/// cycle found there is a cycle in the full graph; a published
/// source output whose obligation is otherwise statically sound is
/// excepted, matching `reuse_obligation`). The remaining
/// assets qualify when
/// their fingerprint is not bound to the recorded bytes and the
/// obligation fails a static condition (one that does not depend on
/// the propagated dirty-producer set or on cycles): a stable asset
/// then blocks for lack of a bound fingerprint, and an unstable one
/// blocks for lack of an obligation. Callers may treat
/// reachability of this set as reachability of the proof's blocked
/// set.
pub(super) fn certainly_blocked_assets(
    state: &GraphState,
    specs: &[BuildSpec],
    inputs: &StabilityInputs<'_>,
    closure: &HashSet<&str>,
    reachability: &mut Reachability<'_>,
) -> BTreeSet<String> {
    let relevant: Vec<&String> = inputs
        .generated
        .iter()
        .filter(|asset| closure.contains(asset.as_str()))
        .collect();
    if relevant.is_empty() {
        return BTreeSet::new();
    }
    if state.was_filtered {
        return relevant.into_iter().cloned().collect();
    }
    let index = ProducerIndex::build(state, specs);
    let cycle_producers =
        direct_cycle_producers(state, &index, inputs.generated, reachability, &relevant);
    relevant
        .into_iter()
        .filter(|asset| certainly_blocked(state, inputs, &index, &cycle_producers, asset))
        .cloned()
        .collect()
}

/// Producers on a cycle of the restricted consumption graph: the
/// same edges `producer_consumed_assets` computes, minus the glob
/// matches. A cycle here is a cycle in the full graph (glob matches
/// only add edges), and producers on a full-graph cycle are seeded
/// dirty with their obligations disqualified, so their outputs are
/// blocked outright. Reuses the shared reachability oracle, skipping
/// the glob scans, the seed and propagation fixpoints, and the
/// classification pass.
fn direct_cycle_producers(
    state: &GraphState,
    index: &ProducerIndex<'_>,
    generated: &BTreeSet<String>,
    reachability: &mut Reachability<'_>,
    relevant: &[&String],
) -> BTreeSet<String> {
    let mut consumed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = relevant.iter().map(|asset| (*asset).clone()).collect();
    while let Some(asset) = stack.pop() {
        if !visited.insert(asset.clone()) {
            continue;
        }
        let Some(spec) = index.producers.get(asset.as_str()) else {
            continue;
        };
        let key = spec.action_key();
        if consumed_by.contains_key(&key) {
            continue;
        }
        let consumed = restricted_consumed_assets(state, spec, generated, reachability);
        stack.extend(consumed.iter().cloned());
        consumed_by.insert(key, consumed);
    }
    producer_cycle_members(&consumed_by, &index.producers)
}

/// `producer_consumed_assets` without the glob matches: the recorded
/// action's input and direct reads, plus the generated members of
/// its resolver roots' recorded closures, own outputs exempt.
fn restricted_consumed_assets(
    state: &GraphState,
    spec: &BuildSpec,
    universe: &BTreeSet<String>,
    reachability: &mut Reachability<'_>,
) -> Vec<String> {
    let Some(action) = state.actions.get(&spec.action_key()) else {
        return Vec::new();
    };
    let own_outputs: BTreeSet<&str> = action.outputs.iter().map(String::as_str).collect();
    let mut consumed: BTreeSet<String> = BTreeSet::new();
    collect_restricted_consumed(action, universe, &own_outputs, reachability, &mut consumed);
    consumed.into_iter().collect()
}

fn collect_restricted_consumed(
    action: &ActionState,
    universe: &BTreeSet<String>,
    own_outputs: &BTreeSet<&str>,
    reachability: &mut Reachability<'_>,
    consumed: &mut BTreeSet<String>,
) {
    for asset in std::iter::once(&action.input).chain(&action.reads) {
        if universe.contains(asset) && !own_outputs.contains(asset.as_str()) {
            consumed.insert(asset.clone());
        }
    }
    reachability.for_each_reachable(
        action
            .resolver_entrypoints
            .iter()
            .chain(&action.resolver_reads)
            .map(String::as_str),
        |asset| {
            if !own_outputs.contains(asset) {
                consumed.insert(asset.to_owned());
            }
        },
    );
}

fn certainly_blocked(
    state: &GraphState,
    inputs: &StabilityInputs<'_>,
    index: &ProducerIndex<'_>,
    cycle_producers: &BTreeSet<String>,
    asset: &str,
) -> bool {
    // Seeded unstable with a matching obligation disqualifier:
    // changed (the obligation's recorded/current byte equality
    // cannot hold for an entry the snapshot comparison just flagged
    // as changed), ambiguous, or conflicted.
    if inputs.changed.contains(asset)
        || index.ambiguous.contains(asset)
        || inputs.conflicts.contains(asset)
    {
        return true;
    }
    // Producer-less assets are seeded unstable and have no producer
    // to carry an obligation.
    let Some(spec) = index.producers.get(asset) else {
        return true;
    };
    // A shared part is seeded unstable and its obligation is
    // disqualified outright, as is an asset whose recorded owner is
    // missing or is not the planned producer.
    if crate::build::shared_parts::owns_part(spec, asset) {
        return true;
    }
    match index.recorded_owners.get(asset) {
        Some(key) if **key == spec.action_key() => {}
        _ => return true,
    }
    // A producer on a consumption cycle is seeded dirty, however the
    // fixpoint reaches it. Its obligation is disqualified unless the
    // asset is a published source output the full proof can still
    // carry as an obligation (see `reuse_obligation`): the cheap pass
    // must not block an asset the full proof would settle at the
    // boundary. The same holds when schedule evidence names this
    // producer as unschedulable: whether its whole component is
    // rescued is the full proof's decision, so the cheap pass falls
    // through instead of inventing a blocker.
    if cycle_producers.contains(&spec.action_key())
        && !(published_source(state, asset)
            && !static_obligation_impossible(state, inputs, index, asset))
        && !inputs
            .schedule
            .is_some_and(|schedule| !schedule.contains(&spec.action_key()))
    {
        return true;
    }
    if fingerprint_bound(state, asset) {
        return false;
    }
    static_obligation_impossible(state, inputs, index, asset)
}

/// The `reuse_obligation` conditions that can be decided without the
/// propagation results: ambiguity, conflicts, producer and recorded
/// owner identity, builder shape, output location, action status and
/// recorded/current byte agreement.
fn static_obligation_impossible(
    state: &GraphState,
    inputs: &StabilityInputs<'_>,
    index: &ProducerIndex<'_>,
    asset: &str,
) -> bool {
    if index.ambiguous.contains(asset) || inputs.conflicts.contains(asset) {
        return true;
    }
    let Some(spec) = index.producers.get(asset) else {
        return true;
    };
    let Some(key) = index.recorded_owners.get(asset) else {
        return true;
    };
    let action = &state.actions[*key];
    spec.action_key() != **key
        || spec.instance.builder.kind != BuilderKind::Normal
        || spec.instance.builder.is_optional
        || state
            .output_locations
            .get(asset)
            .is_some_and(|cached| *cached != (spec.instance.builder.build_to == BuildTo::Cache))
        || crate::build::shared_parts::owns_part(spec, asset)
        || action.status != "success"
        || match (state.assets.get(asset), inputs.current_snapshot.get(asset)) {
            (Some(previous), Some(current)) => {
                !previous.exists
                    || !current.exists
                    || previous.digest != current.digest
                    || action.output_digests.get(asset) != Some(&previous.digest)
            }
            _ => true,
        }
}

/// Producer, phase and recorded-owner indexes over the plan and the
/// recorded graph, shared by every stage of the stability proof.
/// An output claimed by more than one producer (or recorded action)
/// is ambiguous and can never be proven stable.
struct ProducerIndex<'a> {
    producers: BTreeMap<&'a str, &'a BuildSpec>,
    phases: BTreeMap<&'a str, u32>,
    ambiguous: BTreeSet<&'a str>,
    recorded_owners: BTreeMap<&'a str, &'a String>,
}

impl<'a> ProducerIndex<'a> {
    fn build(state: &'a GraphState, specs: &'a [BuildSpec]) -> Self {
        let mut producers: BTreeMap<&str, &BuildSpec> = BTreeMap::new();
        let mut phases: BTreeMap<&str, u32> = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for spec in specs {
            for output in &spec.outputs {
                if producers.insert(output.as_str(), spec).is_some() {
                    ambiguous.insert(output.as_str());
                }
                phases.entry(output.as_str()).or_insert(spec.instance.phase);
            }
        }
        let mut recorded_owners = BTreeMap::new();
        for (key, action) in &state.actions {
            for asset in &action.outputs {
                if recorded_owners.insert(asset.as_str(), key).is_some() {
                    ambiguous.insert(asset.as_str());
                }
            }
        }
        Self {
            producers,
            phases,
            ambiguous,
            recorded_owners,
        }
    }
}

/// The producer subgraph the relevant assets reach, with each
/// producer's consumed generated assets (the propagation edges)
/// computed once, plus the producers on a consumption cycle.
struct ProducerSubgraph<'a> {
    specs_by_key: BTreeMap<String, &'a BuildSpec>,
    consumers_of: BTreeMap<String, Vec<String>>,
    assets: BTreeSet<String>,
    cycles: BTreeSet<String>,
    cycle_components: Vec<BTreeSet<String>>,
}

fn discover_subgraph<'a>(
    state: &GraphState,
    index: &ProducerIndex<'a>,
    generated: &BTreeSet<String>,
    reachability: &mut Reachability<'_>,
    relevant: &[&String],
) -> ProducerSubgraph<'a> {
    let mut specs_by_key: BTreeMap<String, &BuildSpec> = BTreeMap::new();
    let mut consumed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut consumers_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut assets: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = relevant.iter().map(|asset| (*asset).clone()).collect();
    while let Some(asset) = stack.pop() {
        if !assets.insert(asset.clone()) {
            continue;
        }
        let Some(spec) = index.producers.get(asset.as_str()) else {
            continue;
        };
        let key = spec.action_key();
        if consumed_by.contains_key(&key) {
            continue;
        }
        specs_by_key.insert(key.clone(), spec);
        let consumed =
            producer_consumed_assets(state, spec, generated, &index.phases, reachability);
        for member in &consumed {
            consumers_of
                .entry(member.clone())
                .or_default()
                .push(key.clone());
            stack.push(member.clone());
        }
        consumed_by.insert(key, consumed);
    }
    let cycle_components = producer_cycle_components(&consumed_by, &index.producers);
    let cycles = cycle_components
        .iter()
        .flatten()
        .cloned()
        .collect::<BTreeSet<String>>();
    ProducerSubgraph {
        specs_by_key,
        consumers_of,
        assets,
        cycles,
        cycle_components,
    }
}

/// Assets unstable before any propagation: changed, ambiguous,
/// conflicted, producer-less, assembled as a shared part, or owned
/// by a recorded action other than the planned producer.
fn seed_unstable_assets(
    subgraph: &ProducerSubgraph<'_>,
    inputs: &StabilityInputs<'_>,
    index: &ProducerIndex<'_>,
) -> BTreeSet<String> {
    let mut unstable_assets: BTreeSet<String> = BTreeSet::new();
    for asset in &subgraph.assets {
        let seeded = inputs.changed.contains(asset.as_str())
            || index.ambiguous.contains(asset.as_str())
            || inputs.conflicts.contains(asset)
            || match index.producers.get(asset.as_str()) {
                None => true,
                Some(spec) => {
                    crate::build::shared_parts::owns_part(spec, asset)
                        || index
                            .recorded_owners
                            .get(asset.as_str())
                            .is_none_or(|key| **key != spec.action_key())
                }
            };
        if seeded {
            unstable_assets.insert(asset.clone());
        }
    }
    unstable_assets
}

/// Runs the fixpoint: seed-dirty and cycle producers join the seeded
/// unstable assets, then an unstable asset dirties its consumers and
/// a dirty producer's outputs are unstable, until neither grows.
fn propagate_instability(
    state: &GraphState,
    inputs: &StabilityInputs<'_>,
    index: &ProducerIndex<'_>,
    subgraph: &ProducerSubgraph<'_>,
    mut unstable_assets: BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut dirty_producers: BTreeSet<String> = BTreeSet::new();
    let mut asset_queue: Vec<String> = unstable_assets.iter().cloned().collect();
    for (key, spec) in &subgraph.specs_by_key {
        if producer_seed_dirty(state, spec, inputs, &index.phases)
            && dirty_producers.insert(key.clone())
        {
            asset_queue.extend(spec.outputs.iter().cloned());
        }
    }
    // A cycle in the producer consumption graph has no grounding
    // proof (ADR 0056), so producers on a multi-producer cycle
    // are seeded dirty even when no channel fires. A producer
    // observing its own output cannot form such an edge: own
    // outputs are exempt from the consumed sets. The one exception
    // is a component the conservative schedule proves idle: when
    // every member is an ordinary eager producer and none of them
    // appears in the schedule upper bound, the scheduler itself
    // witnesses that the cycle cannot transmit dirtiness in this
    // pass, so the synthetic seed is suppressed. Real seeds and
    // propagation into the component are unaffected.
    for component in &subgraph.cycle_components {
        if schedule_rescues_component(component, subgraph, inputs) {
            continue;
        }
        for key in component {
            if dirty_producers.insert(key.clone()) {
                asset_queue.extend(subgraph.specs_by_key[key.as_str()].outputs.iter().cloned());
            }
        }
    }
    // Visited is tracked separately from the unstable set: seed
    // assets are already in the set, and their consumers still
    // need visiting.
    let mut visited: BTreeSet<String> = BTreeSet::new();
    while let Some(asset) = asset_queue.pop() {
        if !visited.insert(asset.clone()) {
            continue;
        }
        unstable_assets.insert(asset.clone());
        let Some(consumers) = subgraph.consumers_of.get(&asset) else {
            continue;
        };
        for key in consumers {
            if dirty_producers.insert(key.clone()) {
                let spec = subgraph.specs_by_key[key.as_str()];
                asset_queue.extend(spec.outputs.iter().cloned());
            }
        }
    }
    (unstable_assets, dirty_producers)
}

/// Whether schedule evidence suppresses the synthetic cycle seed
/// for one component: a conservative schedule was computed, no
/// member appears in it, and every member is an ordinary eager
/// Normal producer (no optional, post-process or shared-library
/// shape whose execution has channels the schedule does not model
/// the same way).
fn schedule_rescues_component(
    component: &BTreeSet<String>,
    subgraph: &ProducerSubgraph<'_>,
    inputs: &StabilityInputs<'_>,
) -> bool {
    let Some(schedule) = inputs.schedule else {
        return false;
    };
    component.iter().all(|key| {
        !schedule.contains(key)
            && subgraph.specs_by_key.get(key).is_some_and(|spec| {
                spec.instance.builder.kind == BuilderKind::Normal
                    && !spec.instance.builder.is_optional
                    && !spec.instance.builder.adds_to_library
            })
    })
}

/// Splits the relevant assets into blocked and reusable: a stable
/// asset with a bound fingerprint needs neither, a stable asset
/// without one is set aside for a baseline query when its recorded
/// output is otherwise well-formed, an unstable asset may be reused
/// only when it carries a reuse obligation, and every other asset
/// blocks the cutoff.
fn classify_relevant(
    state: &GraphState,
    inputs: &StabilityInputs<'_>,
    index: &ProducerIndex<'_>,
    relevant: &[&String],
    unstable_assets: &BTreeSet<String>,
    dirty_producers: &BTreeSet<String>,
    cycles: &BTreeSet<String>,
) -> GeneratedStability {
    let mut stability = GeneratedStability::default();
    for asset in relevant {
        let may_run = unstable_assets.contains(*asset);
        if !may_run && fingerprint_bound(state, asset) {
            continue;
        }
        if !may_run {
            // The bytes are proven unchanged but no fingerprint is
            // bound to them. A baseline query over the committed
            // bytes can supply one when the recorded output is
            // otherwise well-formed; the static conditions are the
            // same ones the cheap certainly-blocked proof checks, so
            // the two proofs agree on which assets a query can
            // rescue. Anything else stays blocked.
            if static_obligation_impossible(state, inputs, index, asset) {
                stability.blocked.insert((*asset).clone());
            } else {
                stability.stable_unbound.insert((*asset).clone());
            }
            continue;
        }
        let obligation = reuse_obligation(state, inputs, index, asset, dirty_producers, cycles);
        if let Some(obligation) = obligation {
            stability.may_run.insert((*asset).clone(), obligation);
        } else {
            stability.blocked.insert((*asset).clone());
        }
    }
    stability
}

/// The reuse obligation for one unstable asset, when its recorded
/// producer, bytes and output location all still match the plan and
/// no disqualifying condition (ambiguity, conflict, optional or
/// post-process producer, shared part, failed or changed action)
/// applies. A consumption cycle disqualifies the obligation unless
/// the asset is a published source output: the cycle defeats any
/// proof that the producer stays idle, but the obligation is settled
/// against the producer's actual staged output, so the cyclic
/// premise is never relied on.
fn reuse_obligation(
    state: &GraphState,
    inputs: &StabilityInputs<'_>,
    index: &ProducerIndex<'_>,
    asset: &str,
    dirty_producers: &BTreeSet<String>,
    cycles: &BTreeSet<String>,
) -> Option<(u32, Obligation)> {
    let spec = index.producers.get(asset)?;
    let key = index.recorded_owners.get(asset)?;
    let action = &state.actions[*key];
    let previous = state.assets.get(asset)?;
    let current = inputs.current_snapshot.get(asset)?;
    if index.ambiguous.contains(asset)
        || inputs.conflicts.contains(asset)
        || !dirty_producers.contains(*key)
        || spec.action_key() != **key
        || (cycles.contains(*key) && !published_source(state, asset))
        || spec.instance.builder.kind != BuilderKind::Normal
        || spec.instance.builder.is_optional
        || state
            .output_locations
            .get(asset)
            .is_some_and(|cached| *cached != (spec.instance.builder.build_to == BuildTo::Cache))
        || crate::build::shared_parts::owns_part(spec, asset)
        || action.status != "success"
        || !previous.exists
        || !current.exists
        || previous.digest != current.digest
        || action.output_digests.get(asset) != Some(&previous.digest)
    {
        return None;
    }
    Some((
        spec.instance.phase,
        Obligation {
            producer: (*key).clone(),
            asset: asset.to_owned(),
            digest: previous.digest.clone(),
        },
    ))
}

/// The non-recursive channels that can rerun a producer in this
/// build, mirroring what dirty analysis keys on: a missing or
/// changed recorded action, a declared output that now exists
/// but was never recorded (dirty analysis reruns the action to
/// resolve that conflict), a changed glob snapshot entry or a
/// changed visible glob match, and a resolver root the change
/// taints.
fn producer_seed_dirty(
    state: &GraphState,
    spec: &BuildSpec,
    inputs: &StabilityInputs<'_>,
    phases: &BTreeMap<&str, u32>,
) -> bool {
    let changed = inputs.changed;
    let current_snapshot = inputs.current_snapshot;
    let Some(action) = state.actions.get(&spec.action_key()) else {
        return true;
    };
    if changed.contains(action.input.as_str())
        || action
            .reads
            .iter()
            .any(|asset| changed.contains(asset.as_str()))
        || action
            .outputs
            .iter()
            .any(|asset| changed.contains(asset.as_str()))
    {
        return true;
    }
    if spec.outputs.iter().any(|output| {
        !action.outputs.iter().any(|actual| actual == output)
            && current_snapshot
                .get(output)
                .is_some_and(|entry| entry.exists)
    }) {
        return true;
    }
    for glob in &action.glob_reads {
        if changed.contains(crate::snapshot::glob_asset_key(glob).as_str()) {
            return true;
        }
        if changed.iter().any(|asset| {
            asset_matches_glob(asset, &glob.package, &glob.pattern)
                && (!inputs.generated.contains(*asset)
                    || phases
                        .get(*asset)
                        .is_none_or(|phase| *phase < spec.instance.phase))
        }) {
            return true;
        }
    }
    action
        .resolver_entrypoints
        .iter()
        .chain(action.resolver_reads.iter())
        .any(|root| inputs.tainted.contains(root.as_str()))
}

/// The assets in the proof's universe (recorded generated
/// assets and outputs the current plan declares) that a producer
/// consumes, as propagation edges: its input and direct reads,
/// the universe members of its resolver closure, and the visible
/// universe members of its glob reads. The producer's own
/// outputs are exempt: a producer that resolves its input
/// library observes the previous version of its own output (a
/// part is a member of the library it is generated from), and
/// that self-observation carries no information beyond the
/// content checks, which already key on the outputs.
fn producer_consumed_assets(
    state: &GraphState,
    spec: &BuildSpec,
    universe: &BTreeSet<String>,
    phases: &BTreeMap<&str, u32>,
    reachability: &mut Reachability<'_>,
) -> Vec<String> {
    let Some(action) = state.actions.get(&spec.action_key()) else {
        return Vec::new();
    };
    let own_outputs: BTreeSet<&str> = action.outputs.iter().map(String::as_str).collect();
    let mut consumed: BTreeSet<String> = BTreeSet::new();
    collect_restricted_consumed(action, universe, &own_outputs, reachability, &mut consumed);
    for glob in &action.glob_reads {
        for asset in universe {
            if asset_matches_glob(asset, &glob.package, &glob.pattern)
                && !own_outputs.contains(asset.as_str())
                && phases
                    .get(asset.as_str())
                    .is_none_or(|phase| *phase < spec.instance.phase)
            {
                consumed.insert(asset.clone());
            }
        }
    }
    consumed.into_iter().collect()
}

/// Producers sitting on a multi-producer cycle of the consumption graph.
/// Own outputs never appear in consumed sets, so no self-edge exists.
fn producer_cycle_members(
    consumed_by: &BTreeMap<String, Vec<String>>,
    producers: &BTreeMap<&str, &BuildSpec>,
) -> BTreeSet<String> {
    producer_cycle_components(consumed_by, producers)
        .into_iter()
        .flatten()
        .collect()
}

/// The multi-producer strongly connected components of the
/// consumption graph, one set of action keys per component.
fn producer_cycle_components(
    consumed_by: &BTreeMap<String, Vec<String>>,
    producers: &BTreeMap<&str, &BuildSpec>,
) -> Vec<BTreeSet<String>> {
    let mut edges: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (key, consumed) in consumed_by {
        let mut targets: Vec<String> = Vec::new();
        for asset in consumed {
            if let Some(other) = producers.get(asset.as_str()) {
                let other_key = other.action_key();
                if other_key != *key {
                    targets.push(other_key);
                }
            }
        }
        targets.sort();
        targets.dedup();
        edges.insert(key.as_str(), targets);
    }
    super::fold::strongly_connected_components(
        edges.keys().copied(),
        |node| edges.get(node).map(Vec::as_slice).unwrap_or(&[]),
        |dep| edges.contains_key(dep),
    )
    .into_iter()
    .filter(|scc| scc.len() > 1)
    .map(|scc| scc.into_iter().map(str::to_owned).collect())
    .collect()
}

/// Whether the recorded graph positively places this output in the
/// source tree rather than the build cache. A missing entry proves
/// nothing: only an explicit source location can carry a cycle
/// member's reuse obligation, because the boundary settlement and
/// the baseline query both rely on the published bytes.
fn published_source(state: &GraphState, asset: &str) -> bool {
    state.output_locations.get(asset) == Some(&false)
}

/// Whether one unit's recorded fingerprint is bound to the
/// previous snapshot's bytes for that unit (see
/// [`super::fold::bound_fingerprints`]).
pub(super) fn fingerprint_bound(state: &GraphState, asset: &str) -> bool {
    state.asset_fingerprints.get(asset).is_some_and(|record| {
        state.assets.get(asset).is_some_and(|previous| {
            previous.exists && bare_digest(&previous.digest) == record.digest
        })
    })
}
