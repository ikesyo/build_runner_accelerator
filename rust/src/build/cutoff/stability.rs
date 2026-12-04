use super::{GraphView, Obligation, forward_closure};
use crate::builder::{BuildTo, BuilderKind};
use crate::digest::bare_digest;
use crate::graph::GraphState;
use crate::plan::BuildSpec;
use crate::snapshot::Snapshot;
use crate::workspace::asset_matches_glob;
use std::collections::{BTreeMap, BTreeSet};

/// Inputs to the byte-stability proof over the producer graph.
pub(super) struct StabilityInputs<'a> {
    pub(super) changed: &'a BTreeSet<&'a str>,
    pub(super) tainted: &'a std::collections::HashSet<&'a str>,
    pub(super) generated: &'a BTreeSet<String>,
    pub(super) current_snapshot: &'a Snapshot,
    pub(super) conflicts: &'a BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct GeneratedStability {
    pub(super) blocked: BTreeSet<String>,
    pub(super) may_run: BTreeMap<String, (u32, Obligation)>,
}

pub(super) fn unstable_generated_assets(
    state: &GraphState,
    specs: &[BuildSpec],
    inputs: &StabilityInputs<'_>,
    closure: &BTreeSet<String>,
    recorded: &GraphView<'_>,
) -> GeneratedStability {
    let generated = inputs.generated;
    // The universe contains recorded outputs and current declarations.
    let relevant: Vec<&String> = generated
        .iter()
        .filter(|asset| closure.contains(*asset))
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
    let subgraph = discover_subgraph(state, &index, generated, recorded, &relevant);
    let seeded = seed_unstable_assets(&subgraph, inputs, &index);
    let (unstable_assets, dirty_producers) =
        propagate_instability(state, inputs, &index, &subgraph, seeded);
    classify_relevant(
        state,
        inputs,
        &index,
        &relevant,
        &unstable_assets,
        &dirty_producers,
        &subgraph.cycles,
    )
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
}

fn discover_subgraph<'a>(
    state: &GraphState,
    index: &ProducerIndex<'a>,
    generated: &BTreeSet<String>,
    recorded: &GraphView<'_>,
    relevant: &[&String],
) -> ProducerSubgraph<'a> {
    let mut specs_by_key: BTreeMap<String, &BuildSpec> = BTreeMap::new();
    let mut closure_cache: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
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
        let consumed = producer_consumed_assets(
            state,
            spec,
            generated,
            &index.phases,
            recorded,
            &mut closure_cache,
        );
        for member in &consumed {
            consumers_of
                .entry(member.clone())
                .or_default()
                .push(key.clone());
            stack.push(member.clone());
        }
        consumed_by.insert(key, consumed);
    }
    let cycles = producer_cycle_members(&consumed_by, &index.producers);
    ProducerSubgraph {
        specs_by_key,
        consumers_of,
        assets,
        cycles,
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
    // outputs are exempt from the consumed sets.
    for key in &subgraph.cycles {
        if dirty_producers.insert(key.clone()) {
            asset_queue.extend(subgraph.specs_by_key[key.as_str()].outputs.iter().cloned());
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

/// Splits the relevant assets into blocked and reusable: a stable
/// asset with a bound fingerprint needs neither, an unstable asset
/// may be reused only when it carries a reuse obligation, and every
/// other asset blocks the cutoff.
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
        let obligation = if may_run {
            reuse_obligation(state, inputs, index, asset, dirty_producers, cycles)
        } else {
            None
        };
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
/// no disqualifying condition (ambiguity, conflict, cycle, optional
/// or post-process producer, shared part, failed or changed action)
/// applies.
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
        || cycles.contains(*key)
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
    recorded: &GraphView<'_>,
    closure_cache: &mut BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    let Some(action) = state.actions.get(&spec.action_key()) else {
        return Vec::new();
    };
    let own_outputs: BTreeSet<&str> = action.outputs.iter().map(String::as_str).collect();
    let roots: Vec<String> = action
        .resolver_entrypoints
        .iter()
        .cloned()
        .chain(action.resolver_reads.iter().cloned())
        .collect();
    let mut candidates: Vec<String> = vec![action.input.clone()];
    candidates.extend(action.reads.iter().cloned());
    // Only the universe members of a root's closure feed the
    // cascade, so the cache retains those per root and producers
    // sharing roots (a hub library many producers resolve) reuse
    // the walk instead of repeating it.
    for root in &roots {
        if !closure_cache.contains_key(root) {
            let members: BTreeSet<String> = forward_closure(recorded, &[root.as_str()])
                .into_iter()
                .filter(|asset| universe.contains(asset))
                .collect();
            closure_cache.insert(root.clone(), members);
        }
        candidates.extend(closure_cache[root].iter().cloned());
    }
    let mut consumed: BTreeSet<String> = BTreeSet::new();
    for asset in candidates {
        if universe.contains(&asset) && !own_outputs.contains(asset.as_str()) {
            consumed.insert(asset);
        }
    }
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
    .flatten()
    .map(str::to_owned)
    .collect()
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
