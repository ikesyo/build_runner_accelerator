use crate::builder::{BuilderKind, RustBuildConfig};
use crate::graph::{ActionState, GraphState};
use crate::metrics::FilesystemMetrics;
use crate::plan::{BuildSpec, output_digest, output_path};
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use super::cutoff::{CutoffEvidence, DeferredActions};
use super::planning::PlannedActions;

pub(super) struct DirtyPlan {
    pub(super) dirty: Vec<BuildSpec>,
    pub(super) pending: DeferredActions,
    pub(super) other_dirty: Vec<String>,
    pub(super) lazy_force_keys: BTreeSet<String>,
    pub(super) deleted_actions: Vec<(String, ActionState)>,
}

impl DirtyPlan {
    pub(super) fn has_work(&self) -> bool {
        !self.dirty.is_empty() || !self.pending.is_empty() || !self.deleted_actions.is_empty()
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    config_digest: &str,
    current_snapshot: &BTreeMap<String, crate::snapshot::AssetSnapshot>,
    plan: &PlannedActions,
    retained_outputs: &BTreeSet<String>,
    filesystem_metrics: &mut FilesystemMetrics,
    cutoff: Option<&CutoffEvidence>,
    dirty_context: &crate::graph::DirtyContext<'_>,
    schedule_observation: Option<&DigestObservation>,
) -> io::Result<DirtyPlan> {
    analyze_with_metrics(
        workspace,
        state,
        build_config,
        config_digest,
        current_snapshot,
        plan,
        retained_outputs,
        filesystem_metrics,
        cutoff,
        dirty_context,
        crate::metrics::full_enabled(),
        schedule_observation,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_with_metrics(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    config_digest: &str,
    current_snapshot: &BTreeMap<String, crate::snapshot::AssetSnapshot>,
    plan: &PlannedActions,
    retained_outputs: &BTreeSet<String>,
    filesystem_metrics: &mut FilesystemMetrics,
    cutoff: Option<&CutoffEvidence>,
    dirty_context: &crate::graph::DirtyContext<'_>,
    record_other_dirty: bool,
    schedule_observation: Option<&DigestObservation>,
) -> io::Result<DirtyPlan> {
    let dirty_check_started = Instant::now();
    let specs = &plan.specs;
    if state.actions.is_empty() {
        // No recorded action can consume a digest or contribute a dependency
        // edge: every spec is dirty, and there can be no deleted actions.
        // Still read/hash outputs once and propagate all I/O errors.
        check_unrecorded_outputs(workspace, specs, output_digest)?;
        let mut dirty = Vec::new();
        let mut lazy_force_keys = BTreeSet::new();
        for spec in specs {
            if spec.instance.builder.is_optional {
                lazy_force_keys.insert(spec.action_key());
            } else {
                dirty.push(spec.clone());
            }
        }
        filesystem_metrics.dirty_check_us = dirty_check_started.elapsed().as_micros();
        return Ok(DirtyPlan {
            dirty,
            pending: BTreeMap::new(),
            other_dirty: Vec::new(),
            lazy_force_keys,
            deleted_actions: Vec::new(),
        });
    }
    let (recorded_digests, spec_digests, observation) =
        sample_output_digests(workspace, state, build_config, specs)?;
    // Cutoff evidence computed against an earlier digest sample (the
    // conservative schedule) is only sound while both computations
    // observe the same files. If the outputs changed between the
    // samples, drop the evidence and plan exactly as without cutoff.
    let cutoff = match schedule_observation {
        Some(expected) if *expected != observation => None,
        _ => cutoff,
    };
    let roots = roots_from_sample(
        state,
        build_config,
        config_digest,
        current_snapshot,
        specs,
        retained_outputs,
        cutoff,
        dirty_context,
        recorded_digests,
        spec_digests,
    );
    let mut dirty_roots = roots.roots;
    let deleted_actions = roots.deleted_actions;
    let removed_outputs = roots.removed_outputs;
    let mut dirty: Vec<BuildSpec> = dirty_roots
        .iter()
        .filter(|spec| !spec.instance.builder.is_optional)
        .cloned()
        .collect();
    expand_with_source_changes(
        &mut dirty_roots,
        specs,
        state,
        &removed_outputs,
        &BTreeSet::new(),
        None,
        cutoff,
        dirty_context.reverse_deps(),
    );
    let mut dirty_keys = dirty
        .iter()
        .map(|spec| spec.action_key())
        .collect::<BTreeSet<_>>();
    let mut lazy_force_keys = BTreeSet::new();
    for spec in dirty_roots {
        let key = spec.action_key();
        if spec.instance.builder.is_optional {
            lazy_force_keys.insert(key);
        } else if dirty_keys.insert(key) {
            dirty.push(spec);
        }
    }
    filesystem_metrics.dirty_check_us = dirty_check_started.elapsed().as_micros();

    let mut pending = BTreeMap::new();
    let mut other_dirty = Vec::new();
    if let Some(evidence) = cutoff {
        for (key, proof) in &evidence.deferred {
            if dirty_keys.contains(key) {
                if record_other_dirty {
                    other_dirty.push(proof.spec.instance.builder.id.clone());
                }
            } else {
                pending.insert(key.clone(), proof.clone());
            }
        }
    }
    Ok(DirtyPlan {
        dirty,
        pending,
        other_dirty,
        lazy_force_keys,
        deleted_actions,
    })
}

/// The content-keyed dirty roots of a build before dependent
/// expansion: per-action evidence from sampled output digests, the
/// recorded-state predicate and unexpected files at declared
/// outputs, plus the deleted actions and the removed outputs their
/// expansion must start from.
struct DirtyRoots {
    roots: Vec<BuildSpec>,
    deleted_actions: Vec<(String, ActionState)>,
    removed_outputs: Vec<(String, u32, BuilderKind)>,
}

/// An owned copy of one output-digest sample, in replay order
/// (recorded outputs first, then each spec's declarations). Two
/// computations that must rest on the same view of the disk — the
/// conservative schedule and the dirty analysis that follows it —
/// compare observations: if the files changed between the samples,
/// the schedule evidence is discarded rather than trusted.
#[derive(PartialEq, Eq)]
pub(super) struct DigestObservation(pub(super) Vec<(String, Option<String>)>);

/// Samples the current output digests once and records the
/// observation for later comparison.
fn sample_output_digests<'a>(
    workspace: &Workspace,
    state: &'a GraphState,
    build_config: &RustBuildConfig,
    specs: &'a [BuildSpec],
) -> io::Result<(OutputDigests<'a>, Vec<OutputDigests<'a>>, DigestObservation)> {
    let (recorded, declared) =
        collect_output_digests(workspace, state, build_config, specs, output_digest)?;
    let observation = DigestObservation(
        recorded
            .iter()
            .chain(declared.iter().flatten())
            .map(|(asset, digest)| (asset.to_string(), digest.clone()))
            .collect(),
    );
    Ok((recorded, declared, observation))
}

#[allow(clippy::too_many_arguments)]
fn roots_from_sample(
    state: &GraphState,
    build_config: &RustBuildConfig,
    config_digest: &str,
    current_snapshot: &BTreeMap<String, crate::snapshot::AssetSnapshot>,
    specs: &[BuildSpec],
    retained_outputs: &BTreeSet<String>,
    cutoff: Option<&CutoffEvidence>,
    dirty_context: &crate::graph::DirtyContext<'_>,
    recorded_output_digests: OutputDigests<'_>,
    spec_output_digests: Vec<OutputDigests<'_>>,
) -> DirtyRoots {
    let (mut recorded_output_digests, mut spec_output_digests) =
        (recorded_output_digests, spec_output_digests);
    // The snapshot already retains logical digests for legacy kept outputs.
    // Apply the same policy to the disk digests used by output reuse checks.
    // A missing file remains missing and must still trigger its producer.
    if !retained_outputs.is_empty() {
        let retained_digests: BTreeMap<_, _> = state
            .actions
            .values()
            .flat_map(|action| &action.output_digests)
            .filter(|(asset, _)| retained_outputs.contains(*asset))
            .map(|(asset, digest)| (asset.clone(), digest.clone()))
            .collect();
        for (asset, digest) in recorded_output_digests
            .iter_mut()
            .chain(spec_output_digests.iter_mut().flatten())
        {
            if digest.is_some()
                && let Some(previous) = retained_digests.get(*asset)
            {
                *digest = Some(previous.clone());
            }
        }
    }
    let mut current_output_digests = BTreeMap::new();
    apply_output_digests(&mut current_output_digests, recorded_output_digests);
    let mut dirty_roots = Vec::new();
    let compatible = state.is_compatible(config_digest);
    for (spec, digests) in specs.iter().zip(spec_output_digests) {
        let key = spec.action_key();
        // A file at a declared but previously omitted output is a conflict,
        // including after verify deliberately left it untouched. An otherwise
        // unchanged action must get a chance to remove that unexpected file.
        let has_unrecorded_output = state.actions.get(&key).is_some_and(|action| {
            digests.iter().any(|(output, digest)| {
                digest.is_some() && !action.outputs.iter().any(|actual| actual == output)
            })
        });
        apply_output_digests(&mut current_output_digests, digests);

        let needs_build = match state.actions.get(&key) {
            Some(action) if spec.instance.builder.is_optional && action.status == "undemanded" => {
                true
            }
            Some(action) if compatible => state.changed_since_previous_with(
                action,
                dirty_context,
                current_snapshot,
                &current_output_digests,
                cutoff.is_some_and(|evidence| {
                    spec.instance.api_cutoff && evidence.waives_source(&key)
                }),
            ),
            _ => true,
        };
        if needs_build || has_unrecorded_output {
            dirty_roots.push(spec.clone());
        }
    }
    let expected_keys: BTreeSet<String> = specs.iter().map(|spec| spec.action_key()).collect();
    let deleted_actions: Vec<(String, ActionState)> = state
        .actions
        .iter()
        .filter(|(key, action)| {
            build_config.definition(&action.builder).is_some() && !expected_keys.contains(*key)
        })
        .map(|(key, action)| (key.clone(), action.clone()))
        .collect();
    let mut removed_outputs = deleted_actions
        .iter()
        // A changed configuration already invalidates every retained action.
        // Only compatible graphs need phase-aware removal edges; their target,
        // configured phase and builder kind still match the current manifest.
        // Never reconstruct an old target's phase from a factory definition.
        .filter(|_| compatible)
        .flat_map(|(key, action)| {
            let producer = build_config.builders.iter().find(|builder| {
                builder.definition.id == action.builder
                    && key.starts_with(&format!("{}|", builder.target))
            });
            action.outputs.iter().filter_map(move |asset| {
                producer.map(|producer| (asset.clone(), producer.phase, producer.definition.kind))
            })
        })
        .collect::<Vec<_>>();
    // Removing a contribution changes the resolved library as well as its part.
    for (key, action) in deleted_actions
        .iter()
        .filter(|(_, action)| action.shared_part.is_some())
    {
        if compatible
            && let Some(producer) = build_config.builders.iter().find(|builder| {
                builder.definition.id == action.builder
                    && key.starts_with(&format!("{}|", builder.target))
            })
        {
            removed_outputs.push((action.input.clone(), producer.phase, BuilderKind::Normal));
        }
    }
    DirtyRoots {
        roots: dirty_roots,
        deleted_actions,
        removed_outputs,
    }
}

/// An upper bound on the action keys the first pass of this build
/// may schedule, computed with the same roots and expansion as
/// [`analyze_with_metrics`] but with cutoff evidence disabled: no
/// source waivers, no obligation exemptions. The API-cutoff
/// stability proof uses it as an independent idleness witness for
/// producers on a consumption cycle (ADR 0056).
#[allow(clippy::too_many_arguments)]
pub(super) fn conservative_schedule(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    config_digest: &str,
    current_snapshot: &BTreeMap<String, crate::snapshot::AssetSnapshot>,
    plan: &PlannedActions,
    retained_outputs: &BTreeSet<String>,
    dirty_context: &crate::graph::DirtyContext<'_>,
) -> io::Result<(BTreeSet<String>, DigestObservation)> {
    let specs = &plan.specs;
    if state.actions.is_empty() {
        return Ok((
            specs.iter().map(|spec| spec.action_key()).collect(),
            DigestObservation(Vec::new()),
        ));
    }
    let (recorded_digests, spec_digests, observation) =
        sample_output_digests(workspace, state, build_config, specs)?;
    let roots = roots_from_sample(
        state,
        build_config,
        config_digest,
        current_snapshot,
        specs,
        retained_outputs,
        None,
        dirty_context,
        recorded_digests,
        spec_digests,
    );
    let mut dirty_roots = roots.roots;
    expand_with_source_changes(
        &mut dirty_roots,
        specs,
        state,
        &roots.removed_outputs,
        &BTreeSet::new(),
        None,
        None,
        dirty_context.reverse_deps(),
    );
    Ok((
        dirty_roots.iter().map(|spec| spec.action_key()).collect(),
        observation,
    ))
}

type OutputDigests<'a> = Vec<(&'a str, Option<String>)>;

// Preserve the old replay order: all recorded outputs first, then each spec's
// declarations immediately before its dirty check. Missing results never erase
// a previous digest for the same logical ID (including source/cache collisions).
fn apply_output_digests(current: &mut BTreeMap<String, String>, digests: OutputDigests<'_>) {
    current.extend(
        digests
            .into_iter()
            .filter_map(|(output, digest)| digest.map(|digest| (output.to_owned(), digest))),
    );
}

/// Resolve both recorded (including dynamic/optional) and declared outputs,
/// deduplicate by physical path, and read each path once on the scoped pool.
/// The result, including NotFound, lives only for this analyze call. Logical
/// IDs and replay order are kept separately from the physical-path work list.
pub(super) fn collect_output_digests<'a>(
    workspace: &Workspace,
    state: &'a GraphState,
    build_config: &RustBuildConfig,
    specs: &'a [BuildSpec],
    digest_at_path: impl Fn(&Path) -> io::Result<Option<String>> + Sync,
) -> io::Result<(OutputDigests<'a>, Vec<OutputDigests<'a>>)> {
    let mut requests = Vec::new();
    for action in state.actions.values() {
        if let Some(builder) = build_config.definition(&action.builder) {
            requests.extend(
                action
                    .outputs
                    .iter()
                    .map(|output| (builder, output.as_str())),
            );
        }
    }
    let recorded_count = requests.len();
    for spec in specs {
        requests.extend(
            spec.outputs
                .iter()
                .map(|output| (spec.instance.builder.as_ref(), output.as_str())),
        );
    }
    // Path resolution was previously parallel with reading. Keep it parallel:
    // serial resolution/registration especially penalizes clean builds, where
    // there are no recorded outputs to share with the declarations.
    let resolved = collect_parallel(&requests, |(builder, output)| {
        output_path(workspace, builder, output)
    })?;
    let mut paths = Vec::<&Path>::new();
    let mut path_indices = HashMap::with_capacity(resolved.len());
    let indices = resolved
        .iter()
        .map(|path| {
            let next = paths.len();
            *path_indices.entry(path.as_path()).or_insert_with(|| {
                paths.push(path.as_path());
                next
            })
        })
        .collect::<Vec<_>>();
    let digests = collect_parallel(&paths, |path| digest_at_path(path))?;
    // Borrow logical IDs until a successful digest is applied. In particular,
    // clean-build misses require no logical-ID or digest string allocations.
    let mut replay = requests
        .into_iter()
        .zip(indices)
        .map(|((_, output), index)| (output, digests[index].clone()));
    let recorded = replay.by_ref().take(recorded_count).collect();
    let declared = specs
        .iter()
        .map(|spec| replay.by_ref().take(spec.outputs.len()).collect())
        .collect();
    Ok((recorded, declared))
}

/// With no recorded actions, all declarations are dirty irrespective of their
/// digests. Deduplicate the reads without building an unused replay table.
/// Only path registration is locked; path resolution, I/O and hashing run in
/// parallel. A failing read still fails the whole analysis.
pub(super) fn check_unrecorded_outputs(
    workspace: &Workspace,
    specs: &[BuildSpec],
    digest_at_path: impl Fn(&Path) -> io::Result<Option<String>> + Sync,
) -> io::Result<()> {
    let requests = specs
        .iter()
        .flat_map(|spec| {
            spec.outputs
                .iter()
                .map(move |output| (&spec.instance.builder, output))
        })
        .collect::<Vec<_>>();
    let seen = Mutex::new(HashSet::with_capacity(requests.len()));
    collect_parallel(&requests, |(builder, output)| {
        let path = output_path(workspace, builder, output)?;
        let first = seen
            .lock()
            .map_err(|_| io::Error::other("output path mutex poisoned"))?
            .insert(path.clone());
        if first {
            digest_at_path(&path)?;
        }
        Ok(())
    })?;
    Ok(())
}

fn collect_parallel<T: Sync, R: Send>(
    inputs: &[T],
    operation: impl Fn(&T) -> io::Result<R> + Sync,
) -> io::Result<Vec<R>> {
    let worker_count = thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
        .min(inputs.len().max(1));
    if worker_count <= 1 {
        return inputs.iter().map(operation).collect();
    }
    let chunk_size = inputs.len().div_ceil(worker_count);
    thread::scope(|scope| {
        let handles = inputs
            .chunks(chunk_size)
            .map(|chunk| {
                let operation = &operation;
                scope.spawn(move || chunk.iter().map(operation).collect::<io::Result<Vec<_>>>())
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| io::Error::other("output digest thread panicked"))?
            })
            .collect::<io::Result<Vec<_>>>()
            .map(|nested| nested.into_iter().flatten().collect())
    })
}

/// Borrow current action evidence; ordinary builds allocate no merged map.
struct ActionStates<'a> {
    committed: &'a BTreeMap<String, ActionState>,
    staged: Option<&'a BTreeMap<String, ActionState>>,
}

impl<'a> ActionStates<'a> {
    fn get(&self, key: &str) -> Option<&'a ActionState> {
        self.staged
            .and_then(|actions| actions.get(key))
            .or_else(|| self.committed.get(key))
    }

    fn iter(&self) -> impl Iterator<Item = (&'a str, &'a ActionState)> + '_ {
        let staged = self.staged;
        self.committed
            .iter()
            .filter(move |(key, _)| !staged.is_some_and(|actions| actions.contains_key(*key)))
            .chain(staged.into_iter().flat_map(|actions| actions.iter()))
            .map(|(key, action)| (key.as_str(), action))
    }
}

/// Follow primary and recorded read dependencies from dirty normal roots.
/// Undemanded producers remain forceable, but cleanup alone cannot make their
/// possible outputs dirty work. Actual new reads are handled during execution.
fn required_by_dirty_normal(
    dirty: &[BuildSpec],
    specs: &[BuildSpec],
    state: &GraphState,
    actions: &ActionStates<'_>,
) -> BTreeSet<String> {
    let mut pending = dirty
        .iter()
        .filter(|spec| {
            spec.instance.builder.kind == BuilderKind::Normal && !spec.instance.builder.is_optional
        })
        .cloned()
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return BTreeSet::new();
    }
    let producers = specs
        .iter()
        .flat_map(|spec| spec.outputs.iter().map(move |asset| (asset.as_str(), spec)))
        .collect::<BTreeMap<_, _>>();
    let mut required = BTreeSet::new();
    let mut visited_assets = BTreeSet::new();
    while let Some(spec) = pending.pop() {
        let key = spec.action_key();
        if !required.insert(key.clone()) {
            continue;
        }
        let mut assets = vec![spec.input.clone()];
        if let Some(action) = actions.get(key.as_str()) {
            assets.extend(
                action
                    .reads
                    .iter()
                    .chain(&action.resolver_reads)
                    .chain(&action.resolver_entrypoints)
                    .cloned(),
            );
        }
        while let Some(asset) = assets.pop() {
            if !visited_assets.insert(asset.clone()) {
                continue;
            }
            if let Some(producer) = producers.get(asset.as_str()) {
                pending.push((*producer).clone());
            }
            if let Some(dependencies) = state.resolver_dep_graph.get(&asset) {
                assets.extend(dependencies.iter().cloned());
            }
        }
    }
    required
}

#[cfg(test)]
pub(super) fn expand_dirty_dependents(
    dirty: &mut Vec<crate::plan::BuildSpec>,
    specs: &[crate::plan::BuildSpec],
    state: &GraphState,
) {
    expand_dirty_dependents_with_removed(dirty, specs, state, &[], None);
}

#[cfg(test)]
pub(super) fn expand_dirty_dependents_with_removed(
    dirty: &mut Vec<crate::plan::BuildSpec>,
    specs: &[crate::plan::BuildSpec],
    state: &GraphState,
    removed_outputs: &[(String, u32, BuilderKind)],
    cutoff: Option<&CutoffEvidence>,
) {
    expand_with_source_changes(
        dirty,
        specs,
        state,
        removed_outputs,
        &BTreeSet::new(),
        None,
        cutoff,
        None,
    );
}

/// A source directive edit is visible to every phase; current pass results
/// override committed edges so newly discovered optional reads are included.
pub(super) fn replay_after_source_edits(
    specs: &[BuildSpec],
    state: &GraphState,
    staged: &BTreeMap<String, ActionState>,
    changed: &BTreeSet<String>,
    boundary_waived: &BTreeSet<String>,
) -> DirtyPlan {
    let mut affected: Vec<_> = specs
        .iter()
        .filter(|spec| {
            changed.contains(&spec.input) || boundary_waived.contains(&spec.action_key())
        })
        .cloned()
        .collect();
    // Mid-build directive replays stay content-keyed: the edited
    // content arises during execution, so no preflight evidence can
    // cover it (ADR 0056 stage 4 notes).
    expand_with_source_changes(
        &mut affected,
        specs,
        state,
        &[],
        changed,
        Some(staged),
        None,
        None,
    );
    let lazy_force_keys = affected
        .iter()
        .filter(|spec| spec.instance.builder.is_optional)
        .map(|spec| spec.action_key())
        .collect();
    DirtyPlan {
        dirty: affected
            .into_iter()
            .filter(|spec| !spec.instance.builder.is_optional)
            .collect(),
        pending: BTreeMap::new(),
        other_dirty: Vec::new(),
        lazy_force_keys,
        deleted_actions: Vec::new(),
    }
}

#[derive(Clone, Copy)]
enum ChangeVisibility {
    All,
    After(u32),
    PostProcessOnly,
}

struct AssetImpact {
    asset: String,
    visibility: ChangeVisibility,
    glob_phase: Option<u32>,
    resolver_only: bool,
}

impl AssetImpact {
    fn output(asset: String, phase: u32, kind: BuilderKind, removed: bool) -> Self {
        let visibility = match (removed, kind) {
            (false, _) => ChangeVisibility::All,
            (true, BuilderKind::Normal) => ChangeVisibility::After(phase),
            (true, BuilderKind::PostProcess) => ChangeVisibility::PostProcessOnly,
        };
        Self {
            asset,
            visibility,
            glob_phase: (kind == BuilderKind::Normal).then_some(phase),
            resolver_only: false,
        }
    }
}

struct Dependents<'a> {
    primary: BTreeMap<&'a str, Vec<&'a str>>,
    reads: BTreeMap<&'a str, Vec<&'a str>>,
    resolver_reads: BTreeMap<&'a str, Vec<&'a str>>,
    entrypoints: BTreeMap<&'a str, Vec<&'a str>>,
    globs: Vec<(&'a str, u32, &'a crate::protocol::GlobRead)>,
}

impl<'a> Dependents<'a> {
    fn new(
        specs: &'a BTreeMap<String, &'a BuildSpec>,
        actions: &ActionStates<'a>,
        index_primary: bool,
    ) -> Self {
        let mut result = Self {
            primary: BTreeMap::new(),
            reads: BTreeMap::new(),
            resolver_reads: BTreeMap::new(),
            entrypoints: BTreeMap::new(),
            globs: Vec::new(),
        };
        if index_primary {
            for (key, spec) in specs {
                result.primary.entry(&spec.input).or_default().push(key);
            }
        }
        for (key, action) in actions.iter() {
            let Some(spec) = specs.get(key) else {
                continue;
            };
            for glob in &action.glob_reads {
                result.globs.push((key, spec.instance.phase, glob));
            }
            for asset in &action.reads {
                result.reads.entry(asset).or_default().push(key);
            }
            for asset in &action.resolver_reads {
                result.resolver_reads.entry(asset).or_default().push(key);
            }
            for asset in &action.resolver_entrypoints {
                result.entrypoints.entry(asset).or_default().push(key);
            }
            // A skipped primary has no actual read to record.
            if action.status == "skipped_missing_input" {
                result.reads.entry(&action.input).or_default().push(key);
            }
        }
        result
    }

    fn matching_globs(&self, asset: &str, producer_phase: u32) -> impl Iterator<Item = &'a str> {
        self.globs.iter().filter_map(move |(key, phase, glob)| {
            (producer_phase < *phase
                && crate::workspace::asset_matches_glob(asset, &glob.package, &glob.pattern))
            .then_some(*key)
        })
    }

    fn entrypoint_consumers<'b>(
        &self,
        asset: &'b str,
        parents: &BTreeMap<&'b str, Vec<&'b str>>,
        seen: &mut BTreeSet<&'b str>,
    ) -> Vec<&'a str> {
        let mut keys = Vec::new();
        let mut stack = vec![asset];
        while let Some(asset) = stack.pop() {
            if seen.insert(asset) {
                keys.extend(self.entrypoints.get(asset).into_iter().flatten().copied());
                if let Some(parents) = parents.get(asset) {
                    stack.extend(parents.iter().copied());
                }
            }
        }
        keys
    }

    /// Like [`Self::entrypoint_consumers`], but shares one memo across seeds.
    /// Each asset records the most permissive visibility threshold its
    /// ancestors were walked under (`All = -1`, `After(p) = p`,
    /// `PostProcessOnly = MAX`); an asset already walked at a threshold no
    /// greater than the current one contributes nothing new, because every
    /// action visible under `After(p)` is also visible under `After(q)` for
    /// `q <= p` and under `All`, and `dirty_keys` deduplicates.
    fn entrypoint_consumers_memo<'b>(
        &self,
        asset: &'b str,
        parents: &BTreeMap<&'b str, Vec<&'b str>>,
        memo: &mut std::collections::HashMap<String, i64>,
        threshold: i64,
    ) -> Vec<&'a str> {
        let mut keys = Vec::new();
        let mut stack = vec![asset];
        while let Some(asset) = stack.pop() {
            match memo.get_mut(asset) {
                Some(seen) if *seen <= threshold => continue,
                Some(seen) => *seen = threshold,
                None => {
                    memo.insert(asset.to_owned(), threshold);
                }
            }
            keys.extend(self.entrypoints.get(asset).into_iter().flatten().copied());
            if let Some(parents) = parents.get(asset) {
                stack.extend(parents.iter().copied());
            }
        }
        keys
    }
}

pub(super) fn non_leaf_candidates(
    candidates: &BTreeSet<&str>,
    specs: &BTreeMap<String, &BuildSpec>,
    state: &GraphState,
    parents: &BTreeMap<&str, Vec<&str>>,
) -> BTreeSet<String> {
    if candidates.is_empty() {
        return BTreeSet::new();
    }
    let actions = ActionStates {
        committed: &state.actions,
        staged: None,
    };
    let mut dependents = Dependents::new(specs, &actions, true);
    // Resolver-only read roots can also observe transitive outputs.
    for (asset, keys) in &dependents.resolver_reads {
        dependents
            .entrypoints
            .entry(asset)
            .or_default()
            .extend(keys);
    }
    for (key, action) in actions.iter().filter(|(key, _)| specs.contains_key(*key)) {
        for asset in &action.resolver_content_reads {
            dependents.reads.entry(asset).or_default().push(key);
        }
    }
    candidates
        .iter()
        .filter_map(|&key| {
            let spec = specs[key];
            let action = &state.actions[key];
            let mut ancestors_seen = BTreeSet::new();
            let consumed = spec.outputs.iter().chain(&action.outputs).any(|output| {
                [
                    &dependents.primary,
                    &dependents.reads,
                    &dependents.resolver_reads,
                ]
                .iter()
                .flat_map(|index| index.get(output.as_str()).into_iter().flatten())
                .copied()
                .chain(dependents.matching_globs(output, spec.instance.phase))
                .chain(dependents.entrypoint_consumers(output, parents, &mut ancestors_seen))
                .any(|consumer| consumer != key)
            });
            (consumed
                || action.shared_part.is_some()
                || action
                    .outputs
                    .iter()
                    .any(|asset| !spec.outputs.contains(asset)))
            .then(|| key.to_owned())
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn expand_with_source_changes(
    dirty: &mut Vec<BuildSpec>,
    specs: &[BuildSpec],
    state: &GraphState,
    removed_outputs: &[(String, u32, BuilderKind)],
    changed_sources: &BTreeSet<String>,
    staged: Option<&BTreeMap<String, ActionState>>,
    cutoff: Option<&CutoffEvidence>,
    reverse_deps: Option<&BTreeMap<&str, Vec<&str>>>,
) {
    if dirty.is_empty() && removed_outputs.is_empty() && changed_sources.is_empty() {
        return;
    }
    let specs_by_key = specs
        .iter()
        .map(|spec| (spec.action_key(), spec))
        .collect::<BTreeMap<_, _>>();
    let actions = ActionStates {
        committed: &state.actions,
        staged,
    };
    let dependents = Dependents::new(
        &specs_by_key,
        &actions,
        cutoff.is_some_and(|e| !e.deferred.is_empty()),
    );
    // Producers named by a deferred obligation: only their impacts need
    // per-output ancestor walks (see the clear in the impact loop).
    let obligated_producers: BTreeSet<&str> = cutoff
        .map(|evidence| {
            evidence
                .deferred
                .values()
                .flat_map(|proof| {
                    proof
                        .obligations
                        .iter()
                        .map(|obligation| obligation.producer.as_str())
                })
                .collect()
        })
        .unwrap_or_default();
    let owned_parents;
    let parents_by_asset = match reverse_deps {
        Some(parents) => parents,
        None => {
            owned_parents = crate::graph::reverse_resolver_deps(&state.resolver_dep_graph);
            &owned_parents
        }
    };

    let required = if dirty.iter().any(|spec| {
        actions
            .get(spec.action_key().as_str())
            .is_some_and(|action| action.status == "undemanded")
    }) {
        required_by_dirty_normal(dirty, specs, state, &actions)
    } else {
        BTreeSet::new()
    };
    let mut dirty_keys = dirty
        .iter()
        .map(|spec| spec.action_key())
        .collect::<BTreeSet<_>>();
    let mut ancestor_memo = std::collections::HashMap::<String, i64>::new();
    let mut cursor = 0;
    let mut removed_cursor = 0;
    let mut changed_sources = changed_sources.iter();
    while cursor < dirty.len()
        || removed_cursor < removed_outputs.len()
        || changed_sources.len() > 0
    {
        let (impacts, api_keyed, producer) = if cursor < dirty.len() {
            let source_key = dirty[cursor].action_key();
            let source_outputs = match actions.get(source_key.as_str()) {
                Some(action)
                    if action.status == "undemanded" && !required.contains(&source_key) =>
                {
                    Vec::new()
                }
                Some(action) if !action.outputs.is_empty() => action
                    .outputs
                    .iter()
                    .cloned()
                    .chain(
                        specs_by_key
                            .get(&source_key)
                            .into_iter()
                            .flat_map(|spec| spec.outputs.iter().cloned()),
                    )
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                // Use planned outputs when the prior action did not record any:
                // a dirty producer may emit them now, so skipped consumers need a
                // chance to check whether their primary input became available.
                Some(action)
                    if matches!(
                        action.status.as_str(),
                        "not_triggered" | "success" | "undemanded"
                    ) =>
                {
                    specs_by_key
                        .get(&source_key)
                        .map(|spec| spec.outputs.clone())
                        .unwrap_or_default()
                }
                // Missing-primary-input actions are also committed after an
                // otherwise successful build, so this arm remains reachable.
                Some(_) => Vec::new(),
                None => specs_by_key
                    .get(&source_key)
                    .map(|spec| spec.outputs.clone())
                    .unwrap_or_default(),
            };
            let source = &dirty[cursor];
            let mut impacts: Vec<_> = source_outputs
                .into_iter()
                .map(|asset| {
                    AssetImpact::output(
                        asset,
                        source.instance.phase,
                        source.instance.builder.kind,
                        false,
                    )
                })
                .collect();
            if source.instance.builder.adds_to_library {
                if let Some(part) = super::shared_parts::part_id(&source.input) {
                    if !impacts.iter().any(|impact| impact.asset == part) {
                        impacts.push(AssetImpact::output(
                            part.clone(),
                            source.instance.phase,
                            BuilderKind::Normal,
                            false,
                        ));
                    }
                    for impact in &mut impacts {
                        if impact.asset == part {
                            impact.visibility = ChangeVisibility::After(source.instance.phase);
                        }
                    }
                }
                impacts.push(AssetImpact {
                    asset: source.input.clone(),
                    visibility: ChangeVisibility::After(source.instance.phase),
                    glob_phase: None,
                    resolver_only: true,
                });
            }
            cursor += 1;
            (impacts, false, Some(source_key))
        } else if removed_cursor < removed_outputs.len() {
            let (asset, phase, kind) = &removed_outputs[removed_cursor];
            removed_cursor += 1;
            (
                vec![AssetImpact::output(asset.clone(), *phase, *kind, true)],
                false,
                None,
            )
        } else {
            (
                vec![AssetImpact {
                    asset: changed_sources.next().expect("source remaining").clone(),
                    visibility: ChangeVisibility::All,
                    glob_phase: None,
                    resolver_only: false,
                }],
                true,
                None,
            )
        };
        // Impacts from one producer can have different resolver waivers.
        let mut ancestors_seen = BTreeSet::new();
        let obligated = producer
            .as_deref()
            .is_some_and(|key| obligated_producers.contains(key));
        for impact in &impacts {
            let output = impact.asset.as_str();
            let mut dependent_keys = Vec::new();
            let mut resolver_keys = Vec::new();
            if !impact.resolver_only {
                dependent_keys.extend(dependents.reads.get(output).into_iter().flatten().copied());
                resolver_keys.extend(
                    dependents
                        .resolver_reads
                        .get(output)
                        .into_iter()
                        .flatten()
                        .copied(),
                );
                if let Some(evidence) = cutoff {
                    dependent_keys.extend(
                        dependents
                            .primary
                            .get(output)
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|key| evidence.deferred.contains_key(*key)),
                    );
                }
            }
            if let Some(source_phase) = impact.glob_phase {
                dependent_keys.extend(dependents.matching_globs(output, source_phase));
            }
            // Ordinary expansion can reuse the walk across outputs. Exact
            // obligations require attribution to the current output, and
            // only for producers a deferred proof actually names.
            if obligated {
                ancestors_seen.clear();
            }
            if api_keyed || obligated {
                resolver_keys.extend(dependents.entrypoint_consumers(
                    output,
                    parents_by_asset,
                    &mut ancestors_seen,
                ));
            } else {
                let threshold = match impact.visibility {
                    ChangeVisibility::All => -1,
                    ChangeVisibility::After(phase) => i64::from(phase),
                    ChangeVisibility::PostProcessOnly => i64::MAX,
                };
                resolver_keys.extend(dependents.entrypoint_consumers_memo(
                    output,
                    parents_by_asset,
                    &mut ancestor_memo,
                    threshold,
                ));
            }
            if let Some(evidence) = cutoff {
                resolver_keys.retain(|key| {
                    !(api_keyed
                        && evidence.waives_source(key)
                        && specs_by_key
                            .get(*key)
                            .is_some_and(|spec| spec.instance.api_cutoff)
                        || producer.as_ref().is_some_and(|producer_key| {
                            !impact.resolver_only
                                && matches!(impact.visibility, ChangeVisibility::All)
                                && evidence.deferred.get(*key).is_some_and(|proof| {
                                    proof.obligations.iter().any(|obligation| {
                                        obligation.producer == *producer_key
                                            && obligation.asset == output
                                    })
                                })
                        }))
                });
            }
            dependent_keys.extend(resolver_keys);
            for dependent_key in dependent_keys {
                let Some(spec) = specs_by_key.get(dependent_key) else {
                    continue;
                };
                let visible = spec.instance.builder.kind == BuilderKind::PostProcess
                    || match impact.visibility {
                        ChangeVisibility::All => true,
                        ChangeVisibility::After(phase) => phase < spec.instance.phase,
                        ChangeVisibility::PostProcessOnly => false,
                    };
                if visible && dirty_keys.insert(dependent_key.to_owned()) {
                    dirty.push((*spec).clone());
                }
            }
        }
    }
}
