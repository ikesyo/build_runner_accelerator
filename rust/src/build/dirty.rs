use crate::builder::{BuildTo, BuilderKind, RustBuildConfig};
use crate::graph::{ActionState, GraphState};
use crate::metrics::FilesystemMetrics;
use crate::plan::{BuildSpec, output_digest, output_path};
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::ops::Range;
use std::path::Path;
use std::thread;
use std::time::Instant;

use super::cutoff::{CutoffEvidence, DeferredActions};
use super::planning::PlannedActions;

/// Positive-only existence evidence for declared outputs of the current build
/// specs, collected during dirty analysis.
///
/// Presence means the asset was probed at that [`BuildTo`] location, was
/// readable, and is a regular file (`Path::is_file()` /
/// `Workspace::asset_exists_at` parity); absence means it was missing, not a
/// regular file, or never probed. Callers may only consult this for assets
/// whose probing is guaranteed (declared outputs of the current specs).
///
/// Soundness relies on the single-output-writer invariant of a native build:
/// no disk writes or deletions happen between dirty analysis and commit
/// (staged results land in the pending overlay), so existence cannot go stale
/// within the build. Evidence is build-local and never retained across builds
/// or watch cycles.
#[derive(Debug, Default)]
pub(super) struct ExistingOutputs {
    source: HashSet<String>,
    cache: HashSet<String>,
}

impl ExistingOutputs {
    pub(super) fn contains(&self, build_to: BuildTo, asset: &str) -> bool {
        match build_to {
            BuildTo::Source => self.source.contains(asset),
            BuildTo::Cache => self.cache.contains(asset),
        }
    }

    fn insert(&mut self, build_to: BuildTo, asset: String) {
        match build_to {
            BuildTo::Source => {
                self.source.insert(asset);
            }
            BuildTo::Cache => {
                self.cache.insert(asset);
            }
        }
    }
}

pub(super) struct DirtyPlan {
    pub(super) dirty: Vec<BuildSpec>,
    pub(super) pending: DeferredActions,
    pub(super) other_dirty: Vec<String>,
    pub(super) lazy_force_keys: BTreeSet<String>,
    pub(super) deleted_actions: Vec<(String, ActionState)>,
    pub(super) existing_outputs: ExistingOutputs,
}

impl DirtyPlan {
    pub(super) fn has_work(&self) -> bool {
        !self.dirty.is_empty() || !self.pending.is_empty() || !self.deleted_actions.is_empty()
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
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
    analyze_with_policy(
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
        schedule_observation,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_with_policy(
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
    scan_policy: Option<&crate::snapshot::ScanPolicy>,
) -> io::Result<DirtyPlan> {
    analyze_with_metrics_and_policy(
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
        scan_policy,
    )
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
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
    analyze_with_metrics_and_policy(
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
        record_other_dirty,
        schedule_observation,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_with_metrics_and_policy(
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
    scan_policy: Option<&crate::snapshot::ScanPolicy>,
) -> io::Result<DirtyPlan> {
    let dirty_check_started = Instant::now();
    let specs = &plan.specs;
    if state.actions.is_empty() {
        // No recorded action can consume a digest or contribute a dependency
        // edge: every spec is dirty, and there can be no deleted actions.
        // Still read/hash outputs once and propagate all I/O errors.
        let existing_outputs = check_unrecorded_outputs(workspace, specs, output_digest)?;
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
            existing_outputs,
        });
    }
    let (recorded_digests, spec_digests) = sample_output_digests(
        workspace,
        state,
        build_config,
        current_snapshot,
        specs,
        scan_policy,
    )?;
    // Record regular-file physical existence for declared outputs before
    // roots_from_sample consumes spec_digests. Recorded-only outputs are
    // excluded because their location is not coverage-guaranteed against
    // current specs.
    let existing_outputs = existing_outputs_from_declared(workspace, specs, &spec_digests)?;
    // Cutoff evidence computed against an earlier digest sample (the
    // conservative schedule) is only sound while both computations
    // observe the same files. If the outputs changed between the
    // samples, drop the evidence and plan exactly as without cutoff.
    let cutoff = match schedule_observation {
        Some(expected) if !expected.matches(&recorded_digests, &spec_digests) => None,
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
        existing_outputs,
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
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DigestObservation(pub(super) Vec<(String, Option<String>)>);

impl DigestObservation {
    pub(super) fn from_digests(
        recorded: &OutputDigests<'_>,
        declared: &[OutputDigests<'_>],
    ) -> Self {
        Self(
            recorded
                .iter()
                .chain(declared.iter().flatten())
                .map(|(asset, digest)| ((*asset).to_owned(), digest.clone()))
                .collect(),
        )
    }

    pub(super) fn matches(
        &self,
        recorded: &OutputDigests<'_>,
        declared: &[OutputDigests<'_>],
    ) -> bool {
        self.0
            .iter()
            .map(|(asset, digest)| (asset.as_str(), digest.as_deref()))
            .eq(recorded
                .iter()
                .chain(declared.iter().flatten())
                .map(|(asset, digest)| (*asset, digest.as_deref())))
    }
}

/// Samples the current output digests once.
fn sample_output_digests<'a>(
    workspace: &Workspace,
    state: &'a GraphState,
    build_config: &RustBuildConfig,
    current_snapshot: &BTreeMap<String, crate::snapshot::AssetSnapshot>,
    specs: &'a [BuildSpec],
    scan_policy: Option<&crate::snapshot::ScanPolicy>,
) -> io::Result<(OutputDigests<'a>, Vec<OutputDigests<'a>>)> {
    let physical = match scan_policy {
        Some(policy) => crate::snapshot::PhysicalScan::with_policy(policy, Some(current_snapshot)),
        None => crate::snapshot::PhysicalScan::new(workspace, Some(current_snapshot)),
    };
    sample_output_digests_with(workspace, state, build_config, specs, &physical)
}

pub(super) fn sample_output_digests_with<'a>(
    workspace: &Workspace,
    state: &'a GraphState,
    build_config: &RustBuildConfig,
    specs: &'a [BuildSpec],
    physical: &crate::snapshot::PhysicalScan<'_>,
) -> io::Result<(OutputDigests<'a>, Vec<OutputDigests<'a>>)> {
    collect_output_digests_with(
        workspace,
        state,
        build_config,
        specs,
        |asset, path, buffer| match physical.read(asset, path, buffer) {
            Ok(entry) => Ok(Some(entry.digest)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        },
    )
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
    scan_policy: Option<&crate::snapshot::ScanPolicy>,
) -> io::Result<(BTreeSet<String>, DigestObservation)> {
    let specs = &plan.specs;
    if state.actions.is_empty() {
        return Ok((
            specs.iter().map(|spec| spec.action_key()).collect(),
            DigestObservation(Vec::new()),
        ));
    }
    let (recorded_digests, spec_digests) = sample_output_digests(
        workspace,
        state,
        build_config,
        current_snapshot,
        specs,
        scan_policy,
    )?;
    let observation = DigestObservation::from_digests(&recorded_digests, &spec_digests);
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

#[cfg(test)]
pub(super) fn collect_output_digests<'a>(
    workspace: &Workspace,
    state: &'a GraphState,
    build_config: &RustBuildConfig,
    specs: &'a [BuildSpec],
    digest_at_path: impl Fn(&Path) -> io::Result<Option<String>> + Sync,
) -> io::Result<(OutputDigests<'a>, Vec<OutputDigests<'a>>)> {
    collect_output_digests_with(workspace, state, build_config, specs, |_, path, _| {
        digest_at_path(path)
    })
}

/// Resolve both recorded (including dynamic/optional) and declared outputs,
/// deduplicate by physical path, and read each path once on the scoped pool.
/// The result, including NotFound, lives only for this analyze call. Logical
/// IDs and replay order are kept separately from the physical-path work list.
pub(super) fn collect_output_digests_with<'a>(
    workspace: &Workspace,
    state: &'a GraphState,
    build_config: &RustBuildConfig,
    specs: &'a [BuildSpec],
    digest_at_path: impl Fn(&str, &Path, &mut [u8]) -> io::Result<Option<String>> + Sync,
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
    // Deduplicate identical (location, asset) requests before resolving paths
    // so recorded outputs shared with spec declarations resolve only once, then
    // deduplicate again by resolved physical path for cross-package aliases.
    let mut unique_requests = Vec::new();
    let mut request_indices = HashMap::with_capacity(requests.len());
    let unique_indices = requests
        .iter()
        .map(|&(builder, output)| {
            let next = unique_requests.len();
            *request_indices
                .entry((builder.build_to == crate::builder::BuildTo::Cache, output))
                .or_insert_with(|| {
                    unique_requests.push((builder, output));
                    next
                })
        })
        .collect::<Vec<_>>();
    drop(request_indices);
    let resolved = collect_parallel(&unique_requests, |(builder, output)| {
        output_path(workspace, builder, output)
    })?;
    let mut targets = Vec::<(&str, &Path)>::new();
    let mut path_indices = HashMap::with_capacity(resolved.len());
    let unique_target_indices = unique_requests
        .iter()
        .zip(&resolved)
        .map(|((_, output), path)| {
            let next = targets.len();
            *path_indices.entry(path.as_path()).or_insert_with(|| {
                targets.push((*output, path.as_path()));
                next
            })
        })
        .collect::<Vec<_>>();
    let mut digests = Vec::with_capacity(targets.len());
    crate::snapshot::scan_items(
        targets,
        crate::snapshot::scan_parallelism(),
        |&(asset, path), buffer, _| digest_at_path(asset, path, buffer),
        |_, digest| digests.push(digest),
    )?;
    // Borrow logical IDs until a successful digest is applied. In particular,
    // clean-build misses require no logical-ID or digest string allocations.
    let mut replay = requests
        .into_iter()
        .zip(unique_indices)
        .map(|((_, output), unique_index)| {
            (output, digests[unique_target_indices[unique_index]].clone())
        });
    let recorded = replay.by_ref().take(recorded_count).collect();
    let declared = specs
        .iter()
        .map(|spec| replay.by_ref().take(spec.outputs.len()).collect())
        .collect();
    Ok((recorded, declared))
}

/// Builds positive-only regular-file existence evidence for declared outputs
/// that produced a digest during sampling. Deduplicates by `(build_to, output)`
/// and physical path, confirming `Path::is_file()` in parallel so readable
/// non-regular files (such as a symlink to `/dev/null`) keep their digest for
/// dirty checks while matching `Workspace::asset_exists_at` for result
/// recording.
fn existing_outputs_from_declared(
    workspace: &Workspace,
    specs: &[BuildSpec],
    spec_digests: &[OutputDigests<'_>],
) -> io::Result<ExistingOutputs> {
    let mut unique_requests = Vec::new();
    let mut seen_requests = HashSet::new();
    for (spec, digests) in specs.iter().zip(spec_digests) {
        let builder = spec.instance.builder.as_ref();
        let is_cache = builder.build_to == BuildTo::Cache;
        for (output, digest) in digests {
            if digest.is_some() && seen_requests.insert((is_cache, *output)) {
                unique_requests.push((builder, *output));
            }
        }
    }
    drop(seen_requests);
    if unique_requests.is_empty() {
        return Ok(ExistingOutputs::default());
    }
    let resolved = collect_parallel(&unique_requests, |(builder, output)| {
        output_path(workspace, builder, output)
    })?;
    let mut targets = Vec::<&Path>::new();
    let mut path_indices = HashMap::with_capacity(resolved.len());
    let unique_target_indices = resolved
        .iter()
        .map(|path| {
            let next = targets.len();
            *path_indices.entry(path.as_path()).or_insert_with(|| {
                targets.push(path.as_path());
                next
            })
        })
        .collect::<Vec<_>>();
    let mut is_regular = Vec::with_capacity(targets.len());
    crate::snapshot::scan_items(
        targets,
        crate::snapshot::scan_parallelism(),
        |&path, _buffer, _| Ok(path.is_file()),
        |_, regular| is_regular.push(regular),
    )?;
    let mut existing = ExistingOutputs::default();
    for ((builder, output), target_index) in unique_requests.into_iter().zip(unique_target_indices)
    {
        if is_regular[target_index] {
            existing.insert(builder.build_to, output.to_owned());
        }
    }
    Ok(existing)
}

/// With no recorded actions, all declarations are dirty irrespective of their
/// digests. Read/hash each unique physical output once, propagate all I/O
/// errors, and project regular-file existence back to every logical
/// `(build_to, output)` declaration (including cross-package physical aliases).
pub(super) fn check_unrecorded_outputs(
    workspace: &Workspace,
    specs: &[BuildSpec],
    digest_at_path: impl Fn(&Path) -> io::Result<Option<String>> + Sync,
) -> io::Result<ExistingOutputs> {
    let mut unique_requests = Vec::new();
    let mut seen_requests = HashSet::new();
    for spec in specs {
        let builder = spec.instance.builder.as_ref();
        let is_cache = builder.build_to == BuildTo::Cache;
        for output in &spec.outputs {
            if seen_requests.insert((is_cache, output.as_str())) {
                unique_requests.push((builder, output.as_str()));
            }
        }
    }
    drop(seen_requests);
    // Deterministic stage order: all unique output paths resolve before any
    // physical probe, so an invalid logical output can preempt an earlier read
    // failure; both fail analysis before publication.
    let resolved = collect_parallel(&unique_requests, |(builder, output)| {
        output_path(workspace, builder, output)
    })?;
    let mut targets = Vec::<&Path>::new();
    let mut path_indices = HashMap::with_capacity(resolved.len());
    let unique_target_indices = resolved
        .iter()
        .map(|path| {
            let next = targets.len();
            *path_indices.entry(path.as_path()).or_insert_with(|| {
                targets.push(path.as_path());
                next
            })
        })
        .collect::<Vec<_>>();
    let mut exists = Vec::with_capacity(targets.len());
    crate::snapshot::scan_items(
        targets,
        crate::snapshot::scan_parallelism(),
        |&path, _buffer, _| Ok(digest_at_path(path)?.is_some() && path.is_file()),
        |_, present| exists.push(present),
    )?;
    let mut existing = ExistingOutputs::default();
    for ((builder, output), target_index) in unique_requests.into_iter().zip(unique_target_indices)
    {
        if exists[target_index] {
            existing.insert(builder.build_to, output.to_owned());
        }
    }
    Ok(existing)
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

#[cfg(test)]
pub(super) fn expand_dirty_dependents_attribution_graph_built(
    dirty: &mut Vec<crate::plan::BuildSpec>,
    specs: &[crate::plan::BuildSpec],
    state: &GraphState,
    bitset_budget: usize,
    cutoff: Option<&CutoffEvidence>,
) -> bool {
    expand_with_source_changes_impl(
        dirty,
        specs,
        state,
        &[],
        &BTreeSet::new(),
        None,
        cutoff,
        None,
        bitset_budget,
    )
}

#[cfg(test)]
pub(super) fn expand_dirty_dependents_with_source_changes(
    dirty: &mut Vec<crate::plan::BuildSpec>,
    specs: &[crate::plan::BuildSpec],
    state: &GraphState,
    removed_outputs: &[(String, u32, BuilderKind)],
    changed_sources: &BTreeSet<String>,
    cutoff: Option<&CutoffEvidence>,
) {
    expand_with_source_changes(
        dirty,
        specs,
        state,
        removed_outputs,
        changed_sources,
        None,
        cutoff,
        None,
    );
}

#[cfg(test)]
pub(super) fn expand_dirty_dependents_legacy(
    dirty: &mut Vec<crate::plan::BuildSpec>,
    specs: &[crate::plan::BuildSpec],
    state: &GraphState,
    removed_outputs: &[(String, u32, BuilderKind)],
    changed_sources: &BTreeSet<String>,
    cutoff: Option<&CutoffEvidence>,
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
        staged: None,
    };
    let dependents = Dependents::new(
        &specs_by_key,
        &actions,
        cutoff.is_some_and(|e| !e.deferred.is_empty()),
    );
    let parents_by_asset = crate::graph::reverse_resolver_deps(&state.resolver_dep_graph);
    let required = required_if_undemanded(dirty, specs, state, &actions);
    expand_legacy(
        dirty,
        &specs_by_key,
        &actions,
        &dependents,
        &parents_by_asset,
        &required,
        removed_outputs,
        changed_sources,
        cutoff,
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
        existing_outputs: ExistingOutputs::default(),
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

fn required_if_undemanded(
    dirty: &[BuildSpec],
    specs: &[BuildSpec],
    state: &GraphState,
    actions: &ActionStates<'_>,
) -> BTreeSet<String> {
    if dirty.iter().any(|spec| {
        actions
            .get(spec.action_key().as_str())
            .is_some_and(|action| action.status == "undemanded")
    }) {
        required_by_dirty_normal(dirty, specs, state, actions)
    } else {
        BTreeSet::new()
    }
}

fn is_impact_visible(spec: &BuildSpec, visibility: ChangeVisibility) -> bool {
    spec.instance.builder.kind == BuilderKind::PostProcess
        || match visibility {
            ChangeVisibility::All => true,
            ChangeVisibility::After(phase) => phase < spec.instance.phase,
            ChangeVisibility::PostProcessOnly => false,
        }
}

fn dirty_action_impacts(
    source: &BuildSpec,
    source_key: &str,
    specs_by_key: &BTreeMap<String, &BuildSpec>,
    actions: &ActionStates<'_>,
    required: &BTreeSet<String>,
) -> Vec<AssetImpact> {
    let source_outputs = match actions.get(source_key) {
        Some(action) if action.status == "undemanded" && !required.contains(source_key) => {
            Vec::new()
        }
        Some(action) if !action.outputs.is_empty() => action
            .outputs
            .iter()
            .cloned()
            .chain(
                specs_by_key
                    .get(source_key)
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
                .get(source_key)
                .map(|spec| spec.outputs.clone())
                .unwrap_or_default()
        }
        // Missing-primary-input actions are also committed after an
        // otherwise successful build, so this arm remains reachable.
        Some(_) => Vec::new(),
        None => specs_by_key
            .get(source_key)
            .map(|spec| spec.outputs.clone())
            .unwrap_or_default(),
    };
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
    impacts
}

/// Indexed reverse resolver graph and propagation state for exact obligation
/// seeds, built lazily on the first exact impact that needs ancestor
/// propagation.
struct AttributionGraph<'a> {
    words: usize,
    seed_node: Vec<Option<usize>>,
    node_parent_ranges: Vec<Range<usize>>,
    parent_edges: Vec<usize>,
    node_deferred_ranges: Vec<Range<usize>>,
    deferred_entrypoint_ids: Vec<usize>,
    node_non_deferred_ranges: Vec<Range<usize>>,
    non_deferred_entrypoint_specs: Vec<(&'a str, &'a BuildSpec)>,
    node_bits: Vec<u64>,
    pending_bits: Vec<u64>,
    non_deferred_emitted: Vec<bool>,
    in_queue: Vec<bool>,
    queue: VecDeque<usize>,
    delta_scratch: Vec<u64>,
}

impl<'a> AttributionGraph<'a> {
    fn new(
        words: usize,
        seed_assets: &[&'a str],
        deferred_index: &HashMap<&'a str, usize>,
        specs_by_key: &BTreeMap<String, &'a BuildSpec>,
        dependents: &Dependents<'a>,
        parents_by_asset: &BTreeMap<&str, Vec<&str>>,
    ) -> Self {
        // Only assets with outgoing parent edges or entrypoint consumers can
        // contribute to an ancestor walk; dead-end assets need no node slot.
        let mut node_index: HashMap<&str, usize> =
            HashMap::with_capacity(parents_by_asset.len() + dependents.entrypoints.len());
        for (&asset, parents) in parents_by_asset {
            if !parents.is_empty() {
                let next = node_index.len();
                node_index.entry(asset).or_insert(next);
            }
        }
        for (&asset, consumers) in &dependents.entrypoints {
            if !consumers.is_empty() {
                let next = node_index.len();
                node_index.entry(asset).or_insert(next);
            }
        }
        let num_nodes = node_index.len();

        let seed_node = seed_assets
            .iter()
            .map(|&asset| node_index.get(asset).copied())
            .collect();

        let mut node_parent_ranges = vec![0..0; num_nodes];
        let mut parent_edges = Vec::new();
        for (&asset, parents) in parents_by_asset {
            if parents.is_empty() {
                continue;
            }
            let node = node_index[asset];
            let start = parent_edges.len();
            for &parent in parents {
                if let Some(&parent_node) = node_index.get(parent) {
                    parent_edges.push(parent_node);
                }
            }
            node_parent_ranges[node] = start..parent_edges.len();
        }

        let mut node_deferred_ranges = vec![0..0; num_nodes];
        let mut deferred_entrypoint_ids = Vec::new();
        let mut node_non_deferred_ranges = vec![0..0; num_nodes];
        let mut non_deferred_entrypoint_specs = Vec::new();
        for (&asset, consumers) in &dependents.entrypoints {
            if consumers.is_empty() {
                continue;
            }
            let node = node_index[asset];
            let deferred_start = deferred_entrypoint_ids.len();
            let non_deferred_start = non_deferred_entrypoint_specs.len();
            for &consumer_key in consumers {
                if let Some(&d) = deferred_index.get(consumer_key) {
                    deferred_entrypoint_ids.push(d);
                } else if let Some(&spec) = specs_by_key.get(consumer_key) {
                    non_deferred_entrypoint_specs.push((consumer_key, spec));
                }
            }
            node_deferred_ranges[node] = deferred_start..deferred_entrypoint_ids.len();
            node_non_deferred_ranges[node] =
                non_deferred_start..non_deferred_entrypoint_specs.len();
        }

        Self {
            words,
            seed_node,
            node_parent_ranges,
            parent_edges,
            node_deferred_ranges,
            deferred_entrypoint_ids,
            node_non_deferred_ranges,
            non_deferred_entrypoint_specs,
            node_bits: vec![0u64; num_nodes * words],
            pending_bits: vec![0u64; num_nodes * words],
            non_deferred_emitted: vec![false; num_nodes],
            in_queue: vec![false; num_nodes],
            queue: VecDeque::new(),
            delta_scratch: vec![0u64; words],
        }
    }

    fn activate_seed(&mut self, seed_id: usize) {
        let Some(node) = self.seed_node[seed_id] else {
            return;
        };
        let word = seed_id >> 6;
        let mask = 1u64 << (seed_id & 63);
        let offset = node * self.words + word;
        if self.node_bits[offset] & mask == 0 {
            self.node_bits[offset] |= mask;
            self.pending_bits[offset] |= mask;
            if !self.in_queue[node] {
                self.in_queue[node] = true;
                self.queue.push_back(node);
            }
        }
    }

    fn propagate(
        &mut self,
        deferred_accum: &mut [u64],
        accum_dirty: &mut bool,
        dirty_keys: &mut HashSet<String>,
        dirty: &mut Vec<BuildSpec>,
    ) {
        let words = self.words;
        while let Some(node) = self.queue.pop_front() {
            self.in_queue[node] = false;
            let node_offset = node * words;
            let pending_slice = &mut self.pending_bits[node_offset..node_offset + words];
            self.delta_scratch.copy_from_slice(pending_slice);
            pending_slice.fill(0);

            // All exact impacts have ChangeVisibility::All, so non-deferred
            // entrypoint consumers at a node only need to be emitted once.
            if !self.non_deferred_emitted[node] {
                self.non_deferred_emitted[node] = true;
                let range = self.node_non_deferred_ranges[node].clone();
                for &(key, spec) in &self.non_deferred_entrypoint_specs[range] {
                    if !dirty_keys.contains(key) {
                        dirty_keys.insert(key.to_owned());
                        dirty.push(spec.clone());
                    }
                }
            }

            let deferred_range = self.node_deferred_ranges[node].clone();
            for &d in &self.deferred_entrypoint_ids[deferred_range] {
                let accum_offset = d * words;
                let accum_slice = &mut deferred_accum[accum_offset..accum_offset + words];
                for (accum_word, &delta_word) in accum_slice.iter_mut().zip(&self.delta_scratch) {
                    let before = *accum_word;
                    *accum_word |= delta_word;
                    if *accum_word != before {
                        *accum_dirty = true;
                    }
                }
            }

            let parent_range = self.node_parent_ranges[node].clone();
            for &parent in &self.parent_edges[parent_range] {
                let parent_offset = parent * words;
                let mut gained = false;
                for w in 0..words {
                    let new_bits = self.delta_scratch[w] & !self.node_bits[parent_offset + w];
                    if new_bits != 0 {
                        self.node_bits[parent_offset + w] |= new_bits;
                        self.pending_bits[parent_offset + w] |= new_bits;
                        gained = true;
                    }
                }
                if gained && !self.in_queue[parent] {
                    self.in_queue[parent] = true;
                    self.queue.push_back(parent);
                }
            }
        }
    }
}

// Bound allocation and zeroing when both seed and consumer counts grow.
// Larger expansions can use the legacy walk without dense bitsets.
pub(super) const ATTRIBUTION_BITSET_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Seed-bitset attribution for exact obligation impacts.
///
/// Only exact impacts (matching an obligation `(producer, asset)`, `All`
/// visibility, and not `resolver_only`) can waive a deferred consumer.
/// Up-front construction only indexes the deferred obligations; the reverse
/// resolver graph and node propagation storage are built lazily on the first
/// exact seed that needs ancestor propagation.
struct ObligationAttribution<'a> {
    words: usize,
    exact_seeds: HashMap<&'a str, Vec<(&'a str, usize)>>,
    seed_assets: Vec<&'a str>,
    deferred_index: HashMap<&'a str, usize>,
    deferred_specs: Vec<(&'a str, &'a BuildSpec)>,
    deferred_waived: Vec<u64>,
    deferred_accum: Vec<u64>,
    remaining_deferred: Vec<usize>,
    accum_dirty: bool,
    graph: Option<AttributionGraph<'a>>,
}

impl<'a> ObligationAttribution<'a> {
    fn new(
        evidence: &'a CutoffEvidence,
        specs_by_key: &BTreeMap<String, &'a BuildSpec>,
        dependents: &Dependents<'_>,
        parents_by_asset: &BTreeMap<&str, Vec<&str>>,
        bitset_budget: usize,
    ) -> Option<Self> {
        let mut deferred_index = HashMap::with_capacity(evidence.deferred.len());
        let mut deferred_specs = Vec::with_capacity(evidence.deferred.len());
        let mut deferred_proofs = Vec::with_capacity(evidence.deferred.len());
        let mut total_obligations = 0usize;
        for (key, proof) in &evidence.deferred {
            let Some(&spec) = specs_by_key.get(key) else {
                continue;
            };
            let id = deferred_specs.len();
            deferred_index.insert(key.as_str(), id);
            deferred_specs.push((key.as_str(), spec));
            deferred_proofs.push(proof);
            total_obligations += proof.obligations.len();
        }
        if total_obligations == 0 {
            return None;
        }

        let mut pair_to_seed: HashMap<(&'a str, &'a str), usize> = HashMap::new();
        let mut seed_pairs: Vec<(&'a str, &'a str)> = Vec::new();
        let mut waived_pairs: Vec<(usize, usize)> = Vec::with_capacity(total_obligations);
        for (deferred_id, proof) in deferred_proofs.into_iter().enumerate() {
            for obligation in &proof.obligations {
                let pair = (obligation.producer.as_str(), obligation.asset.as_str());
                let seed_id = match pair_to_seed.get(&pair) {
                    Some(&id) => id,
                    None => {
                        let id = seed_pairs.len();
                        pair_to_seed.insert(pair, id);
                        seed_pairs.push(pair);
                        id
                    }
                };
                waived_pairs.push((deferred_id, seed_id));
            }
        }

        let words = seed_pairs.len().div_ceil(64);
        // Count both bitsets per deferred action and per potential graph node
        // before expansion mutates dirty. Overlapping node keys only overestimate.
        let node_upper_bound = parents_by_asset
            .len()
            .checked_add(dependents.entrypoints.len())?;
        let num_deferred = deferred_specs.len();
        let bytes = num_deferred
            .checked_add(node_upper_bound)?
            .checked_mul(words)?
            .checked_mul(size_of::<u64>())?
            .checked_mul(2)?;
        if bytes > bitset_budget {
            return None;
        }

        let mut deferred_waived = vec![0u64; num_deferred * words];
        for (deferred_id, seed_id) in waived_pairs {
            deferred_waived[deferred_id * words + (seed_id >> 6)] |= 1u64 << (seed_id & 63);
        }

        let mut exact_seeds: HashMap<&'a str, Vec<(&'a str, usize)>> = HashMap::new();
        let mut seed_assets = Vec::with_capacity(seed_pairs.len());
        for (seed_id, &(producer, asset)) in seed_pairs.iter().enumerate() {
            exact_seeds
                .entry(producer)
                .or_default()
                .push((asset, seed_id));
            seed_assets.push(asset);
        }

        Some(Self {
            words,
            exact_seeds,
            seed_assets,
            deferred_index,
            deferred_specs,
            deferred_waived,
            deferred_accum: vec![0u64; num_deferred * words],
            remaining_deferred: (0..num_deferred).collect(),
            accum_dirty: false,
            graph: None,
        })
    }

    fn exact_seed(&self, producer: &str, asset: &str) -> Option<usize> {
        self.exact_seeds.get(producer).and_then(|assets| {
            assets
                .iter()
                .find_map(|&(seed_asset, seed_id)| (seed_asset == asset).then_some(seed_id))
        })
    }

    fn record_deferred_seed(&mut self, deferred_id: usize, seed_id: usize) {
        let slot = &mut self.deferred_accum[deferred_id * self.words + (seed_id >> 6)];
        let mask = 1u64 << (seed_id & 63);
        if *slot & mask == 0 {
            *slot |= mask;
            self.accum_dirty = true;
        }
    }

    fn has_ancestor_reach(
        asset: &str,
        dependents: &Dependents<'_>,
        parents_by_asset: &BTreeMap<&str, Vec<&str>>,
    ) -> bool {
        parents_by_asset
            .get(asset)
            .is_some_and(|parents| !parents.is_empty())
            || dependents
                .entrypoints
                .get(asset)
                .is_some_and(|consumers| !consumers.is_empty())
    }

    /// Activate an exact seed for ancestor propagation.
    ///
    /// Direct `resolver_reads` only record a bit in `deferred_accum` and do
    /// not require the graph. Graph indexing and node bitsets are constructed
    /// lazily here on the first exact seed whose asset has parent edges or
    /// entrypoint consumers.
    fn activate_seed(
        &mut self,
        seed_id: usize,
        specs_by_key: &BTreeMap<String, &'a BuildSpec>,
        dependents: &Dependents<'a>,
        parents_by_asset: &BTreeMap<&str, Vec<&str>>,
    ) {
        let graph = match &mut self.graph {
            Some(graph) => graph,
            None => {
                if !Self::has_ancestor_reach(
                    self.seed_assets[seed_id],
                    dependents,
                    parents_by_asset,
                ) {
                    return;
                }
                self.graph.insert(AttributionGraph::new(
                    self.words,
                    &self.seed_assets,
                    &self.deferred_index,
                    specs_by_key,
                    dependents,
                    parents_by_asset,
                ))
            }
        };
        graph.activate_seed(seed_id);
    }

    fn flush_round(&mut self, dirty_keys: &mut HashSet<String>, dirty: &mut Vec<BuildSpec>) {
        if let Some(graph) = &mut self.graph
            && !graph.queue.is_empty()
        {
            graph.propagate(
                &mut self.deferred_accum,
                &mut self.accum_dirty,
                dirty_keys,
                dirty,
            );
        }
        if self.accum_dirty {
            self.accum_dirty = false;
            self.drain_newly_dirty_deferred(dirty_keys, dirty);
        }
    }

    fn drain_newly_dirty_deferred(
        &mut self,
        dirty_keys: &mut HashSet<String>,
        dirty: &mut Vec<BuildSpec>,
    ) {
        let words = self.words;
        let deferred_specs = &self.deferred_specs;
        let deferred_accum = &self.deferred_accum;
        let deferred_waived = &self.deferred_waived;
        self.remaining_deferred.retain(|&d| {
            let (key, spec) = deferred_specs[d];
            if dirty_keys.contains(key) {
                return false;
            }
            let offset = d * words;
            let unwaived = (0..words)
                .any(|w| (deferred_accum[offset + w] & !deferred_waived[offset + w]) != 0);
            if unwaived {
                dirty_keys.insert(key.to_owned());
                dirty.push(spec.clone());
                return false;
            }
            true
        });
    }
}

fn emit_dirty_if_visible(
    key: &str,
    visibility: ChangeVisibility,
    specs_by_key: &BTreeMap<String, &BuildSpec>,
    dirty_keys: &mut HashSet<String>,
    dirty: &mut Vec<BuildSpec>,
) {
    let Some(spec) = specs_by_key.get(key) else {
        return;
    };
    if is_impact_visible(spec, visibility) && !dirty_keys.contains(key) {
        dirty_keys.insert(key.to_owned());
        dirty.push((*spec).clone());
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_with_bitset_attribution<'a>(
    dirty: &mut Vec<BuildSpec>,
    specs_by_key: &BTreeMap<String, &'a BuildSpec>,
    actions: &ActionStates<'a>,
    dependents: &Dependents<'a>,
    parents_by_asset: &BTreeMap<&str, Vec<&str>>,
    required: &BTreeSet<String>,
    removed_outputs: &[(String, u32, BuilderKind)],
    attribution: &mut ObligationAttribution<'a>,
) {
    let mut dirty_keys = dirty
        .iter()
        .map(|spec| spec.action_key())
        .collect::<HashSet<_>>();
    // Ordinary impacts never waive deferred consumers, so they can share one
    // visibility-threshold memo isolated from exact seed propagation.
    let mut ancestor_memo = HashMap::<String, i64>::new();
    let mut cursor = 0;
    let mut removed_cursor = 0;

    loop {
        let mut round_had_exact_impact = false;
        while cursor < dirty.len() || removed_cursor < removed_outputs.len() {
            let (impacts, producer) = if cursor < dirty.len() {
                let source_key = dirty[cursor].action_key();
                let impacts = dirty_action_impacts(
                    &dirty[cursor],
                    &source_key,
                    specs_by_key,
                    actions,
                    required,
                );
                cursor += 1;
                (impacts, Some(source_key))
            } else {
                let (asset, phase, kind) = &removed_outputs[removed_cursor];
                removed_cursor += 1;
                (
                    vec![AssetImpact::output(asset.clone(), *phase, *kind, true)],
                    None,
                )
            };
            for impact in &impacts {
                let output = impact.asset.as_str();
                let exact_seed = if !impact.resolver_only
                    && matches!(impact.visibility, ChangeVisibility::All)
                {
                    producer
                        .as_deref()
                        .and_then(|producer_key| attribution.exact_seed(producer_key, output))
                } else {
                    None
                };

                // Direct reads, primary-deferred, and glob matches are never
                // waived by obligations.
                if !impact.resolver_only {
                    if let Some(readers) = dependents.reads.get(output) {
                        for &key in readers {
                            emit_dirty_if_visible(
                                key,
                                impact.visibility,
                                specs_by_key,
                                &mut dirty_keys,
                                dirty,
                            );
                        }
                    }
                    if let Some(primaries) = dependents.primary.get(output) {
                        for &key in primaries {
                            if attribution.deferred_index.contains_key(key) {
                                emit_dirty_if_visible(
                                    key,
                                    impact.visibility,
                                    specs_by_key,
                                    &mut dirty_keys,
                                    dirty,
                                );
                            }
                        }
                    }
                }
                if let Some(source_phase) = impact.glob_phase {
                    for key in dependents.matching_globs(output, source_phase) {
                        emit_dirty_if_visible(
                            key,
                            impact.visibility,
                            specs_by_key,
                            &mut dirty_keys,
                            dirty,
                        );
                    }
                }

                if let Some(seed_id) = exact_seed {
                    round_had_exact_impact = true;
                    if let Some(readers) = dependents.resolver_reads.get(output) {
                        for &reader_key in readers {
                            if let Some(&deferred_id) = attribution.deferred_index.get(reader_key) {
                                attribution.record_deferred_seed(deferred_id, seed_id);
                            } else {
                                emit_dirty_if_visible(
                                    reader_key,
                                    ChangeVisibility::All,
                                    specs_by_key,
                                    &mut dirty_keys,
                                    dirty,
                                );
                            }
                        }
                    }
                    attribution.activate_seed(seed_id, specs_by_key, dependents, parents_by_asset);
                } else {
                    if !impact.resolver_only
                        && let Some(readers) = dependents.resolver_reads.get(output)
                    {
                        for &key in readers {
                            emit_dirty_if_visible(
                                key,
                                impact.visibility,
                                specs_by_key,
                                &mut dirty_keys,
                                dirty,
                            );
                        }
                    }
                    let threshold = match impact.visibility {
                        ChangeVisibility::All => -1,
                        ChangeVisibility::After(phase) => i64::from(phase),
                        ChangeVisibility::PostProcessOnly => i64::MAX,
                    };
                    for key in dependents.entrypoint_consumers_memo(
                        output,
                        parents_by_asset,
                        &mut ancestor_memo,
                        threshold,
                    ) {
                        emit_dirty_if_visible(
                            key,
                            impact.visibility,
                            specs_by_key,
                            &mut dirty_keys,
                            dirty,
                        );
                    }
                }
            }
        }

        if !round_had_exact_impact {
            break;
        }
        let before_len = dirty.len();
        attribution.flush_round(&mut dirty_keys, dirty);
        if dirty.len() == before_len {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn expand_legacy(
    dirty: &mut Vec<BuildSpec>,
    specs_by_key: &BTreeMap<String, &BuildSpec>,
    actions: &ActionStates<'_>,
    dependents: &Dependents<'_>,
    parents_by_asset: &BTreeMap<&str, Vec<&str>>,
    required: &BTreeSet<String>,
    removed_outputs: &[(String, u32, BuilderKind)],
    changed_sources: &BTreeSet<String>,
    cutoff: Option<&CutoffEvidence>,
) {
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
            let impacts =
                dirty_action_impacts(&dirty[cursor], &source_key, specs_by_key, actions, required);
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
                if is_impact_visible(spec, impact.visibility)
                    && dirty_keys.insert(dependent_key.to_owned())
                {
                    dirty.push((*spec).clone());
                }
            }
        }
    }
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
    let _ = expand_with_source_changes_impl(
        dirty,
        specs,
        state,
        removed_outputs,
        changed_sources,
        staged,
        cutoff,
        reverse_deps,
        ATTRIBUTION_BITSET_BUDGET_BYTES,
    );
}

#[allow(clippy::too_many_arguments)]
fn expand_with_source_changes_impl(
    dirty: &mut Vec<BuildSpec>,
    specs: &[BuildSpec],
    state: &GraphState,
    removed_outputs: &[(String, u32, BuilderKind)],
    changed_sources: &BTreeSet<String>,
    staged: Option<&BTreeMap<String, ActionState>>,
    cutoff: Option<&CutoffEvidence>,
    reverse_deps: Option<&BTreeMap<&str, Vec<&str>>>,
    bitset_budget: usize,
) -> bool {
    if dirty.is_empty() && removed_outputs.is_empty() && changed_sources.is_empty() {
        return false;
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
    let owned_parents;
    let parents_by_asset = match reverse_deps {
        Some(parents) => parents,
        None => {
            owned_parents = crate::graph::reverse_resolver_deps(&state.resolver_dep_graph);
            &owned_parents
        }
    };
    let required = required_if_undemanded(dirty, specs, state, &actions);

    // Keep cutoff-free, deferred-empty, and api-keyed source-change expansions
    // on the existing path; only deferred obligation attribution uses bitsets.
    if changed_sources.is_empty()
        && let Some(evidence) = cutoff
        && !evidence.deferred.is_empty()
        && let Some(mut attribution) = ObligationAttribution::new(
            evidence,
            &specs_by_key,
            &dependents,
            parents_by_asset,
            bitset_budget,
        )
    {
        expand_with_bitset_attribution(
            dirty,
            &specs_by_key,
            &actions,
            &dependents,
            parents_by_asset,
            &required,
            removed_outputs,
            &mut attribution,
        );
        return attribution.graph.is_some();
    }

    expand_legacy(
        dirty,
        &specs_by_key,
        &actions,
        &dependents,
        parents_by_asset,
        &required,
        removed_outputs,
        changed_sources,
        cutoff,
    );
    false
}
