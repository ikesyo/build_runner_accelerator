//! Phase barriers with a dependency-ready workspace action queue.
use super::action_prep::{
    apply_prefilter, ensure_generated_primary_visible, settle_deferred_actions,
};
use super::cutoff::{BoundaryCounts, DeferredAction, DeferredActions};
use super::dirty::{DirtyPlan, ExistingOutputs};
use super::execution::{
    BuilderSlot, ExecutionInputs, ExecutionResult, PoolHandle, backfill_source_fingerprints,
    builder_slot, drain_stale_reports, execution_order, init_boundary_metrics,
    print_execution_metrics, require_settled, spec_slot,
};
use super::planning::PlannedActions;
use super::prefilter::Prefilters;
use super::results::record_build_result;
use super::transaction::PendingTransaction;
use super::workspace_ready::{ReadyApplications, ReadyInputs, ReadyPriority};
use crate::builder::{BuilderKind, ConfiguredBuilder};
use crate::graph::GraphState;
use crate::metrics::{SchedulerMetrics, summary_enabled};
use crate::plan::BuildSpec;
use crate::protocol::BuildResult;
use crate::worker::{
    BuildRequest, InputQueue, WorkerPool, WorkspaceBaseline, WorkspaceDispatch, WorkspaceEvent,
    WorkspaceLease, shared_analysis_cache_enabled,
};
use crate::workspace::{Workspace, asset_matches_glob, glob_candidates};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::sync::Arc;

fn normal_phase_dag_enabled() -> bool {
    std::env::var("BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG")
        .is_ok_and(|value| value == "1")
}

/// SCC peers, package dependencies and same-package applications retain their
/// established order. Missing reachability evidence also serializes execution.
fn independent(left: &ConfiguredBuilder, right: &ConfiguredBuilder) -> bool {
    left.package != right.package
        && left.target_order != right.target_order
        && left
            .package_dependencies
            .as_ref()
            .is_some_and(|deps| !deps.contains(&right.package))
        && right
            .package_dependencies
            .as_ref()
            .is_some_and(|deps| !deps.contains(&left.package))
        && left
            .target_dependencies
            .as_ref()
            .is_some_and(|deps| !deps.contains(&right.target))
        && right
            .target_dependencies
            .as_ref()
            .is_some_and(|deps| !deps.contains(&left.target))
}

fn same_phase(left: &ConfiguredBuilder, right: &ConfiguredBuilder) -> bool {
    left.definition.kind == right.definition.kind && left.phase == right.phase
}

fn same_execution_group(
    left: &ConfiguredBuilder,
    right: &ConfiguredBuilder,
    normal_phase_dag: bool,
) -> bool {
    if normal_phase_dag
        && left.definition.kind == BuilderKind::Normal
        && right.definition.kind == BuilderKind::Normal
    {
        return true;
    }
    same_phase(left, right)
}

fn execution_dependencies(
    builders: &[ConfiguredBuilder],
    normal_phase_dag: bool,
) -> Vec<Vec<usize>> {
    let order = execution_order(builders);
    let mut dependencies = vec![Vec::new(); builders.len()];
    for (position, &index) in order.iter().enumerate() {
        dependencies[index] = order[..position]
            .iter()
            .copied()
            .filter(|&earlier| {
                same_execution_group(&builders[earlier], &builders[index], normal_phase_dag)
                    && !independent(&builders[earlier], &builders[index])
            })
            .collect();
    }
    dependencies
}

fn execution_groups(builders: &[ConfiguredBuilder], normal_phase_dag: bool) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for index in execution_order(builders) {
        if let Some(group) = groups.last_mut()
            && same_execution_group(&builders[group[0]], &builders[index], normal_phase_dag)
        {
            group.push(index);
        } else {
            groups.push(vec![index]);
        }
    }
    groups
}

fn add_deferred_obligation_dependencies(
    builders: &[ConfiguredBuilder],
    specs: &[BuildSpec],
    pending: &DeferredActions,
    normal_phase_dag: bool,
    dependencies: &mut [Vec<usize>],
) {
    if pending.is_empty() {
        return;
    }
    let normal_slots: BTreeMap<BuilderSlot<'_>, usize> = builders
        .iter()
        .enumerate()
        .filter(|(_, builder)| builder.definition.kind == BuilderKind::Normal)
        .map(|(index, builder)| (builder_slot(builder), index))
        .collect();
    let producer_applications: BTreeMap<String, usize> = specs
        .iter()
        .filter(|spec| spec.instance.builder.kind == BuilderKind::Normal)
        .filter_map(|spec| {
            normal_slots
                .get(&spec_slot(spec))
                .map(|&index| (spec.action_key(), index))
        })
        .collect();
    let mut rank = vec![0; builders.len()];
    for (position, index) in execution_order(builders).into_iter().enumerate() {
        rank[index] = position;
    }
    let mut extra: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for proof in pending.values() {
        if proof.spec.instance.builder.kind != BuilderKind::Normal {
            continue;
        }
        let Some(&consumer) = normal_slots.get(&spec_slot(&proof.spec)) else {
            continue;
        };
        for obligation in &proof.obligations {
            if let Some(&producer) = producer_applications.get(&obligation.producer)
                && rank[producer] < rank[consumer]
                && (normal_phase_dag || same_phase(&builders[producer], &builders[consumer]))
            {
                extra.entry(consumer).or_default().insert(producer);
            }
        }
    }
    if extra.is_empty() {
        return;
    }
    for (consumer, producers) in extra {
        let existing: BTreeSet<usize> = dependencies[consumer].iter().copied().collect();
        let mut added = false;
        for producer in producers {
            if !existing.contains(&producer) {
                dependencies[consumer].push(producer);
                added = true;
            }
        }
        if added {
            dependencies[consumer].sort_unstable_by_key(|&dep| rank[dep]);
        }
    }
}

fn ready_priorities(
    builders: &[ConfiguredBuilder],
    dependencies: &[Vec<usize>],
    group: &[usize],
) -> Vec<ReadyPriority> {
    let mut successors = vec![0; builders.len()];
    for &index in group {
        for &dependency in &dependencies[index] {
            successors[dependency] += 1;
        }
    }
    builders
        .iter()
        .enumerate()
        .map(|(index, builder)| ReadyPriority {
            successors: successors[index],
            phase: builder.phase,
        })
        .collect()
}

struct PhaseBaselineCache {
    hidden: Arc<Vec<String>>,
    baseline: Option<Arc<WorkspaceBaseline>>,
    // Journal position up to which this cache's baseline has been
    // verified against the transaction's visibility journal.
    verified_journal_pos: usize,
}

/// Shadow verification re-runs `WorkspaceBaseline::new` on every journal
/// derivation/reuse and asserts exact field equality (excluding `id`). Always
/// on in debug builds; release builds opt in with
/// BUILD_RUNNER_ACCELERATOR_VERIFY_BASELINE_JOURNAL=1.
fn baseline_journal_shadow_enabled() -> bool {
    if cfg!(debug_assertions) {
        return true;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("BUILD_RUNNER_ACCELERATOR_VERIFY_BASELINE_JOURNAL")
            .is_ok_and(|value| value == "1")
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BaselineCaptureKind {
    Reused,
    Derived,
    Rebuilt,
}

impl PhaseBaselineCache {
    fn new(hidden: Arc<Vec<String>>) -> Self {
        Self {
            hidden,
            baseline: None,
            verified_journal_pos: 0,
        }
    }

    /// Captures the phase-visible baseline. When a prior baseline exists and
    /// the transaction's visibility journal is active, derives the next
    /// baseline incrementally from the journal entries recorded since the last
    /// verification, mutating uniquely held state in place or reusing the
    /// original `Arc` when no visible asset changed. Without a journal, falls
    /// back to `matches()` / `WorkspaceBaseline::new()`.
    fn capture(
        &mut self,
        transaction: &PendingTransaction,
        visibility: &crate::visibility::AssetVisibility,
    ) -> (Arc<WorkspaceBaseline>, BaselineCaptureKind) {
        let journal = transaction.visibility_journal.as_deref();
        match (self.baseline.take(), journal) {
            (Some(previous), Some(journal)) => {
                // The journal is append-only within an attempt and caches
                // never cross transactions, so the verified position is
                // always within bounds.
                let candidates = &journal[self.verified_journal_pos..];
                let (next, derived) = WorkspaceBaseline::derive(
                    previous,
                    &transaction.overlay,
                    &transaction.deleted_overlay,
                    &transaction.deleted_notify,
                    visibility,
                    &self.hidden,
                    candidates,
                );
                if baseline_journal_shadow_enabled() {
                    let expected = WorkspaceBaseline::new(
                        &transaction.overlay,
                        &transaction.deleted_overlay,
                        &transaction.deleted_notify,
                        visibility,
                        &self.hidden,
                    );
                    assert!(
                        next.content_eq(&expected),
                        "incremental baseline derivation disagreed with full baseline construction"
                    );
                }
                self.verified_journal_pos = journal.len();
                self.baseline = Some(Arc::clone(&next));
                let kind = if derived {
                    BaselineCaptureKind::Derived
                } else {
                    BaselineCaptureKind::Reused
                };
                (next, kind)
            }
            (Some(previous), None) => {
                self.verified_journal_pos = 0;
                if previous.matches(
                    &transaction.overlay,
                    &transaction.deleted_overlay,
                    &transaction.deleted_notify,
                    &self.hidden,
                ) {
                    self.baseline = Some(Arc::clone(&previous));
                    (previous, BaselineCaptureKind::Reused)
                } else {
                    drop(previous);
                    let rebuilt = WorkspaceBaseline::new(
                        &transaction.overlay,
                        &transaction.deleted_overlay,
                        &transaction.deleted_notify,
                        visibility,
                        &self.hidden,
                    );
                    self.baseline = Some(Arc::clone(&rebuilt));
                    (rebuilt, BaselineCaptureKind::Rebuilt)
                }
            }
            (None, journal) => {
                let rebuilt = WorkspaceBaseline::new(
                    &transaction.overlay,
                    &transaction.deleted_overlay,
                    &transaction.deleted_notify,
                    visibility,
                    &self.hidden,
                );
                self.verified_journal_pos = journal.map_or(0, <[String]>::len);
                self.baseline = Some(Arc::clone(&rebuilt));
                (rebuilt, BaselineCaptureKind::Rebuilt)
            }
        }
    }
}

fn finish_phase(
    phase: u32,
    phase_remaining: &mut BTreeMap<u32, usize>,
    phase_baselines: &mut BTreeMap<u32, PhaseBaselineCache>,
) {
    if let Some(count) = phase_remaining.get_mut(&phase) {
        *count -= 1;
        if *count == 0 {
            phase_remaining.remove(&phase);
            phase_baselines.remove(&phase);
        }
    }
}

fn dep_graph_phase_rank(builder: &ConfiguredBuilder) -> (u8, u32) {
    let kind_rank = match builder.definition.kind {
        BuilderKind::Normal => 0,
        BuilderKind::PostProcess => 1,
    };
    (kind_rank, builder.phase)
}

fn merge_dep_graph(
    resolver_dep_graph: &mut BTreeMap<String, Vec<String>>,
    reported_phases: &mut BTreeMap<String, (u8, u32)>,
    phase_rank: (u8, u32),
    dep_graph: BTreeMap<String, Vec<String>>,
) {
    for (asset, deps) in dep_graph {
        if reported_phases
            .get(&asset)
            .is_some_and(|&recorded| phase_rank < recorded)
        {
            continue;
        }
        reported_phases.insert(asset.clone(), phase_rank);
        resolver_dep_graph.insert(asset, deps);
    }
}

/// Tracks planned outputs of active normal specs and monotonic application
/// completion markers so a speculative later-phase lease cannot publish after
/// observing an earlier generated asset whose producer had not completed at
/// baseline capture.
struct SpeculativeGuard {
    planned_outputs: BTreeMap<String, usize>,
    completed_at: Vec<Option<u64>>,
    completion_seq: u64,
}

impl SpeculativeGuard {
    fn new(builders: &[ConfiguredBuilder], dirty: &[BuildSpec], pending: &DeferredActions) -> Self {
        let normal_slots: BTreeMap<BuilderSlot<'_>, usize> = builders
            .iter()
            .enumerate()
            .filter(|(_, builder)| builder.definition.kind == BuilderKind::Normal)
            .map(|(index, builder)| (builder_slot(builder), index))
            .collect();
        let mut planned_outputs = BTreeMap::new();
        for spec in dirty
            .iter()
            .chain(pending.values().map(|proof| &proof.spec))
            .filter(|spec| spec.instance.builder.kind == BuilderKind::Normal)
        {
            if let Some(&producer) = normal_slots.get(&spec_slot(spec)) {
                for output in &spec.outputs {
                    planned_outputs.insert(output.clone(), producer);
                }
            }
        }
        Self {
            planned_outputs,
            completed_at: vec![None; builders.len()],
            completion_seq: 0,
        }
    }

    fn mark_completed(&mut self, application: usize) {
        self.completion_seq += 1;
        self.completed_at[application] = Some(self.completion_seq);
    }

    fn capture_marker(&self) -> u64 {
        self.completion_seq
    }

    fn at_risk_producer(
        &self,
        builders: &[ConfiguredBuilder],
        consumer: usize,
        captured_at: u64,
        asset: &str,
    ) -> Option<usize> {
        let &producer = self.planned_outputs.get(asset)?;
        let earlier_unfinished = builders[producer].phase < builders[consumer].phase
            && !self.completed_at[producer].is_some_and(|done_at| done_at <= captured_at);
        earlier_unfinished.then_some(producer)
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_lease(
        &self,
        builders: &[ConfiguredBuilder],
        consumer: usize,
        captured_at: u64,
        specs: &[BuildSpec],
        results: &[BuildResult],
        lease_dep_graph: &BTreeMap<String, Vec<String>>,
        existing_dep_graph: &BTreeMap<String, Vec<String>>,
    ) -> io::Result<()> {
        if specs.len() != results.len() {
            return Err(io::Error::other(
                "workspace lease spec/result count mismatch",
            ));
        }
        if self.planned_outputs.is_empty() {
            return Ok(());
        }
        let mut any_success = false;
        let mut action_seeds: Vec<ResolverSeed<'_>> = Vec::new();
        for (spec, result) in specs.iter().zip(results) {
            if result.status != "success" && result.status != "not_triggered" {
                continue;
            }
            any_success = true;
            let action = ReportingAction {
                input: &spec.input,
                builder: &spec.instance.builder.id,
            };
            for asset in &result.reads {
                if let Some(producer) =
                    self.at_risk_producer(builders, consumer, captured_at, asset)
                {
                    return Err(unsafe_speculative_observation(
                        &builders[consumer],
                        asset,
                        &builders[producer],
                        Observation::Reported {
                            field: ReportedField::Reads,
                            action,
                        },
                    ));
                }
            }
            for (field, assets) in [
                (ReportedField::ResolverReads, &result.resolver_reads),
                (
                    ReportedField::ResolverContentReads,
                    &result.resolver_content_reads,
                ),
                (
                    ReportedField::ResolverEntrypoints,
                    &result.resolver_entrypoints,
                ),
            ] {
                for asset in assets {
                    action_seeds.push(ResolverSeed::Action {
                        asset,
                        field,
                        action,
                    });
                }
            }
            for glob in &result.glob_reads {
                for asset in glob_candidates(&self.planned_outputs, &glob.package, &glob.pattern) {
                    if let Some(producer) =
                        self.at_risk_producer(builders, consumer, captured_at, asset)
                        && asset_matches_glob(asset, &glob.package, &glob.pattern)
                    {
                        return Err(unsafe_speculative_observation(
                            &builders[consumer],
                            asset,
                            &builders[producer],
                            Observation::Glob {
                                package: &glob.package,
                                pattern: &glob.pattern,
                                action,
                            },
                        ));
                    }
                }
            }
        }
        if !any_success {
            return Ok(());
        }
        // Action-reported resolver evidence is checked before lease dep graph
        // entries so a rejection is attributed to the reporting action when
        // one exists. Assets only reachable from the lease dep graph were not
        // reported by any validated action in the lease, which is the signal
        // that separates stale or misattributed resolver evidence from a
        // genuine missing dependency. Seeding only lease dep graph keys covers
        // their values too because every visited key expands through
        // `lease_dep_graph` before falling back to `existing_dep_graph`. The
        // set of rejected assets is unchanged; only which violation is
        // reported first can differ.
        if action_seeds.is_empty() && lease_dep_graph.is_empty() {
            return Ok(());
        }
        let mut visited: BTreeMap<&str, ResolverVisit<'_>> = BTreeMap::new();
        let mut queue: VecDeque<(&str, usize)> = VecDeque::new();
        if !action_seeds.is_empty() {
            self.check_resolver_seeds(
                builders,
                consumer,
                captured_at,
                &action_seeds,
                lease_dep_graph,
                existing_dep_graph,
                &mut visited,
                &mut queue,
            )?;
        }
        if !lease_dep_graph.is_empty() {
            let lease_seeds: Vec<ResolverSeed<'_>> = lease_dep_graph
                .keys()
                .map(|asset| ResolverSeed::LeaseDepGraph {
                    asset: asset.as_str(),
                })
                .collect();
            self.check_resolver_seeds(
                builders,
                consumer,
                captured_at,
                &lease_seeds,
                lease_dep_graph,
                existing_dep_graph,
                &mut visited,
                &mut queue,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_resolver_seeds<'a>(
        &self,
        builders: &[ConfiguredBuilder],
        consumer: usize,
        captured_at: u64,
        seeds: &[ResolverSeed<'a>],
        lease_dep_graph: &'a BTreeMap<String, Vec<String>>,
        existing_dep_graph: &'a BTreeMap<String, Vec<String>>,
        visited: &mut BTreeMap<&'a str, ResolverVisit<'a>>,
        queue: &mut VecDeque<(&'a str, usize)>,
    ) -> io::Result<()> {
        queue.clear();
        for (seed_index, seed) in seeds.iter().enumerate() {
            if let Entry::Vacant(slot) = visited.entry(seed.asset()) {
                slot.insert(ResolverVisit {
                    parent: None,
                    cached_edge: false,
                });
                queue.push_back((seed.asset(), seed_index));
            }
        }
        while let Some((asset, seed_index)) = queue.pop_front() {
            if let Some(producer) = self.at_risk_producer(builders, consumer, captured_at, asset) {
                let mut path = vec![asset];
                let mut cached_edges = false;
                let mut current = asset;
                loop {
                    let visit = &visited[current];
                    cached_edges |= visit.cached_edge;
                    match visit.parent {
                        Some(parent) => {
                            path.push(parent);
                            current = parent;
                        }
                        None => break,
                    }
                }
                path.reverse();
                let observation = match &seeds[seed_index] {
                    ResolverSeed::Action { field, action, .. } if path.len() == 1 => {
                        Observation::Reported {
                            field: *field,
                            action: *action,
                        }
                    }
                    ResolverSeed::Action { field, action, .. } => Observation::ResolverClosure {
                        field: *field,
                        action: *action,
                        path,
                        cached_edges,
                    },
                    ResolverSeed::LeaseDepGraph { .. } if path.len() == 1 => {
                        Observation::LeaseDepGraphEntry
                    }
                    ResolverSeed::LeaseDepGraph { .. } => {
                        Observation::LeaseDepGraphClosure { path, cached_edges }
                    }
                };
                return Err(unsafe_speculative_observation(
                    &builders[consumer],
                    asset,
                    &builders[producer],
                    observation,
                ));
            }
            let (deps, cached) = match lease_dep_graph.get(asset) {
                Some(deps) => (Some(deps), false),
                None => (existing_dep_graph.get(asset), true),
            };
            if let Some(deps) = deps {
                for dep in deps {
                    if let Entry::Vacant(slot) = visited.entry(dep.as_str()) {
                        slot.insert(ResolverVisit {
                            parent: Some(asset),
                            cached_edge: cached,
                        });
                        queue.push_back((dep.as_str(), seed_index));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The result field an observation was reported in, named after the wire
/// field so a rejection message can be traced back to the reporting code.
#[derive(Clone, Copy)]
enum ReportedField {
    Reads,
    ResolverReads,
    ResolverContentReads,
    ResolverEntrypoints,
}

impl ReportedField {
    fn name(self) -> &'static str {
        match self {
            ReportedField::Reads => "reads",
            ReportedField::ResolverReads => "resolver_reads",
            ReportedField::ResolverContentReads => "resolver_content_reads",
            ReportedField::ResolverEntrypoints => "resolver_entrypoints",
        }
    }
}

#[derive(Clone, Copy)]
struct ReportingAction<'a> {
    input: &'a str,
    builder: &'a str,
}

/// How the rejected asset was observed, for the rejection message.
enum Observation<'a> {
    Reported {
        field: ReportedField,
        action: ReportingAction<'a>,
    },
    Glob {
        package: &'a str,
        pattern: &'a str,
        action: ReportingAction<'a>,
    },
    ResolverClosure {
        field: ReportedField,
        action: ReportingAction<'a>,
        path: Vec<&'a str>,
        cached_edges: bool,
    },
    LeaseDepGraphEntry,
    LeaseDepGraphClosure {
        path: Vec<&'a str>,
        cached_edges: bool,
    },
}

enum ResolverSeed<'a> {
    Action {
        asset: &'a str,
        field: ReportedField,
        action: ReportingAction<'a>,
    },
    LeaseDepGraph {
        asset: &'a str,
    },
}

impl<'a> ResolverSeed<'a> {
    fn asset(&self) -> &'a str {
        match self {
            ResolverSeed::Action { asset, .. } | ResolverSeed::LeaseDepGraph { asset } => asset,
        }
    }
}

struct ResolverVisit<'a> {
    parent: Option<&'a str>,
    cached_edge: bool,
}

fn format_dep_path(path: &[&str]) -> String {
    let shown: Vec<String> = if path.len() <= 12 {
        path.iter().map(|asset| format!("`{asset}`")).collect()
    } else {
        let mut shown: Vec<String> = path[..5].iter().map(|asset| format!("`{asset}`")).collect();
        shown.push("…".to_owned());
        shown.extend(
            path[path.len() - 5..]
                .iter()
                .map(|asset| format!("`{asset}`")),
        );
        shown
    };
    shown.join(" -> ")
}

fn dep_path_note(path: &[&str], cached_edges: bool) -> String {
    let edges = path.len() - 1;
    format!(
        "{} ({} edge{}{})",
        format_dep_path(path),
        edges,
        if edges == 1 { "" } else { "s" },
        if cached_edges {
            ", using cached dep graph"
        } else {
            ""
        }
    )
}

fn unsafe_speculative_observation(
    consumer: &ConfiguredBuilder,
    asset: &str,
    producer: &ConfiguredBuilder,
    observation: Observation<'_>,
) -> io::Error {
    const DEPENDENCY_REMEDIATION: &str = "add a package or target dependency or unset BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG";
    const LEASE_ONLY_REMEDIATION: &str = "if no action in this lease should observe it, this may indicate stale or misattributed resolver evidence; please report it with this message, or unset BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG";
    let (observation, remediation) = match observation {
        Observation::Reported { field, action } => (
            format!(
                "reported in {} by action `{}` using builder `{}`",
                field.name(),
                action.input,
                action.builder
            ),
            DEPENDENCY_REMEDIATION,
        ),
        Observation::Glob {
            package,
            pattern,
            action,
        } => (
            format!(
                "matched by glob_reads entry package `{package}` pattern `{pattern}` reported by action `{}` using builder `{}`",
                action.input, action.builder
            ),
            DEPENDENCY_REMEDIATION,
        ),
        Observation::ResolverClosure {
            field,
            action,
            path,
            cached_edges,
        } => (
            format!(
                "reached from {} entry `{}` reported by action `{}` using builder `{}` via resolver dep graph: {}",
                field.name(),
                path[0],
                action.input,
                action.builder,
                dep_path_note(&path, cached_edges)
            ),
            DEPENDENCY_REMEDIATION,
        ),
        Observation::LeaseDepGraphEntry => (
            "reported only in this lease's resolver dep graph as an entry, not by any validated action in the lease".to_owned(),
            LEASE_ONLY_REMEDIATION,
        ),
        Observation::LeaseDepGraphClosure { path, cached_edges } => (
            format!(
                "reached only from this lease's resolver dep graph entry `{}`, not reported by any validated action in the lease; path: {}",
                path[0],
                dep_path_note(&path, cached_edges)
            ),
            LEASE_ONLY_REMEDIATION,
        ),
    };
    io::Error::other(format!(
        "experimental workspace normal DAG rejected speculative observation of `{asset}` ({observation}, target {} phase {}) before earlier producer {} (phase {}) completed; {remediation}",
        consumer.target, consumer.phase, producer.target, producer.phase
    ))
}

struct PreparedApplication {
    specs: Vec<BuildSpec>,
    requests: Arc<Vec<BuildRequest>>,
    baseline: Option<Arc<WorkspaceBaseline>>,
    baseline_capture: Option<u64>,
}

const NORMAL_INPUTS_PER_SLOT: usize = 8;
const POST_PROCESS_INPUTS_PER_SLOT: usize = 128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ActivationDemand {
    ready_normal: usize,
    ready_pp: usize,
    unstaffed_normal: usize,
}

/// Computes initial slot activation for a workspace dispatch. Adaptive
/// expansion starts from seeded slots (or slot 0 when none are seeded) only
/// when the shared analysis cache is enabled; otherwise (including the
/// owner-pinned shared-cache-disabled path) all slots start active.
fn initial_activated_slots(
    slot_count: usize,
    seeded: &[bool],
    adaptive_expansion: bool,
    shared_analysis: bool,
) -> Vec<bool> {
    if !adaptive_expansion || !shared_analysis {
        vec![true; slot_count]
    } else if seeded.iter().any(|&is_seeded| is_seeded) {
        seeded.to_vec()
    } else {
        let mut flags = vec![false; slot_count];
        if let Some(first) = flags.first_mut() {
            *first = true;
        }
        flags
    }
}

/// Bounds a single normal application's contribution to activation demand by
/// its resolver participation cap so one large capped application cannot
/// activate slots that are ineligible to join it.
fn normal_application_demand(backlog: usize, resolver_cap: Option<usize>) -> usize {
    match resolver_cap {
        Some(cap) => backlog.min(cap.saturating_mul(NORMAL_INPUTS_PER_SLOT)),
        None => backlog,
    }
}

/// Width for proportional lease splitting: only workers that can actually
/// join the application count, so a resolver-capped normal application does
/// not reserve tail work for ineligible slots. Post-process applications
/// are uncapped.
fn lease_width(
    shared_analysis: bool,
    activated_count: usize,
    resolver_cap: Option<usize>,
    kind: BuilderKind,
) -> usize {
    if !shared_analysis {
        return 1;
    }
    let activated = activated_count.max(1);
    match (kind, resolver_cap) {
        (BuilderKind::Normal, Some(cap)) => activated.min(cap.max(1)),
        _ => activated,
    }
}

/// Computes the monotonic target number of activated workspace slots from the
/// currently ready backlog. Activation never shrinks within a dispatch and
/// always respects the seeded-slot floor.
fn target_activated_slots(
    slot_count: usize,
    seeded_count: usize,
    activated_count: usize,
    demand: ActivationDemand,
) -> usize {
    if slot_count == 0 {
        return 0;
    }
    let mut target = seeded_count.max(1).max(activated_count);
    target = target.max(demand.ready_normal.div_ceil(NORMAL_INPUTS_PER_SLOT));
    target = target.max(demand.ready_pp.div_ceil(POST_PROCESS_INPUTS_PER_SLOT));
    if demand.unstaffed_normal > activated_count {
        target = target.max(activated_count.saturating_add(1));
    }
    target.min(slot_count)
}

/// Returns an updated post-process batch hint when every completed result
/// succeeded (or was not triggered) and reported action execution timing.
/// Normal builders never carry estimates across applications.
fn post_process_hint_update(
    kind: BuilderKind,
    results: &[BuildResult],
    estimate: Option<u128>,
) -> Option<u128> {
    if kind != BuilderKind::PostProcess || results.is_empty() {
        return None;
    }
    let valid = results.iter().all(|result| {
        (result.status == "success" || result.status == "not_triggered")
            && result.execution_us.is_some()
    });
    valid.then_some(estimate).flatten()
}

/// Inserts an application into `ready_inputs` unless it is a normal-kind
/// application currently saturated at the resolver cap. Post-process
/// applications and uncapped dispatches are always inserted.
fn insert_ready_input(
    ready_inputs: &mut ReadyInputs,
    index: usize,
    builder: &ConfiguredBuilder,
    remaining: usize,
    in_flight: usize,
    owner: Option<usize>,
    resolver_cap: Option<usize>,
) {
    if builder.definition.kind == BuilderKind::Normal
        && resolver_cap.is_some_and(|cap| in_flight >= cap)
    {
        ready_inputs.remove(index);
        return;
    }
    ready_inputs.insert(index, &builder.package, remaining, in_flight, owner);
}

#[derive(Default)]
struct Application {
    prepared: Option<PreparedApplication>,
    inputs: InputQueue,
    in_flight: usize,
    in_flight_inputs: usize,
    completed: usize,
    owner: Option<usize>,
}

struct Schedule<'a> {
    workspace: &'a Workspace,
    state: &'a mut GraphState,
    plan: &'a PlannedActions,
    dirty: &'a [BuildSpec],
    pending: &'a DeferredActions,
    existing_outputs: &'a ExistingOutputs,
    builders: &'a [ConfiguredBuilder],
    transaction: &'a mut PendingTransaction,
    part_filtered_actions: &'a mut usize,
    trigger_filtered_actions: &'a mut usize,
    metrics_enabled: bool,
    boundary_metrics: &'a mut BTreeMap<String, BoundaryCounts>,
    dispatch_metrics: &'a mut BTreeMap<String, (usize, usize)>,
}

impl Schedule<'_> {
    fn prepare<'b>(
        &mut self,
        builder: &ConfiguredBuilder,
        dirty: &[&'b BuildSpec],
        pending: &[&'b DeferredAction],
    ) -> io::Result<PreparedApplication> {
        let activated = settle_deferred_actions(
            pending,
            &builder.definition.id,
            self.state,
            self.transaction,
            None,
            self.metrics_enabled.then_some(&mut *self.boundary_metrics),
        );
        let prefilters = Prefilters::from_env();
        let mut specs = Vec::new();
        for spec in dirty.iter().copied().chain(activated) {
            if let Some(&(build_to, _)) = self.plan.generated_output_locations.get(&spec.input)
                && !ensure_generated_primary_visible(
                    self.workspace,
                    self.state,
                    spec,
                    build_to,
                    Some(self.existing_outputs),
                    self.transaction,
                )?
            {
                continue;
            }
            if apply_prefilter(
                &prefilters,
                self.workspace,
                self.state,
                spec,
                Some(self.existing_outputs),
                self.transaction,
                self.part_filtered_actions,
                self.trigger_filtered_actions,
            )? {
                specs.push(spec.clone());
            }
        }
        if self.metrics_enabled && !specs.is_empty() {
            self.dispatch_metrics
                .entry(builder.definition.id.clone())
                .or_default()
                .0 += specs.len();
        }
        let requests = Arc::new(
            specs
                .iter()
                .map(|spec| BuildRequest::from_spec(spec, None, spec.outputs.clone()))
                .collect::<Vec<_>>(),
        );

        Ok(PreparedApplication {
            specs,
            requests,
            baseline: None,
            baseline_capture: None,
        })
    }

    fn run(&mut self, dispatch: &WorkspaceDispatch) -> io::Result<SchedulerMetrics> {
        let builders = self.builders;
        let normal_phase_dag = normal_phase_dag_enabled();
        let mut dependencies = execution_dependencies(builders, normal_phase_dag);
        // Independent applications can otherwise overlap within a phase.
        add_deferred_obligation_dependencies(
            builders,
            &self.plan.specs,
            self.pending,
            normal_phase_dag,
            &mut dependencies,
        );
        let mut applications = (0..builders.len())
            .map(|_| Application::default())
            .collect::<Vec<_>>();
        let slot_count = dispatch.worker_count();
        let seeded = dispatch.seeded_slots();
        debug_assert_eq!(seeded.len(), slot_count);
        let adaptive_expansion = dispatch.adaptive_expansion();
        let resolver_cap = dispatch.resolver_cap();
        let seeded_count = seeded.iter().filter(|&&is_seeded| is_seeded).count();
        let mut started = seeded.to_vec();
        let shared_analysis = shared_analysis_cache_enabled();
        let mut activated =
            initial_activated_slots(slot_count, seeded, adaptive_expansion, shared_analysis);
        let mut activated_count = activated.iter().filter(|&&active| active).count();
        let mut running = vec![None; slot_count];
        let mut packages = dispatch.initial_packages();
        let mut dirty_by_application: BTreeMap<BuilderSlot<'_>, Vec<&BuildSpec>> = BTreeMap::new();
        for spec in self.dirty {
            dirty_by_application
                .entry(spec_slot(spec))
                .or_default()
                .push(spec);
        }
        let mut pending_by_application: BTreeMap<BuilderSlot<'_>, Vec<&DeferredAction>> =
            BTreeMap::new();
        for proof in self.pending.values() {
            pending_by_application
                .entry(spec_slot(&proof.spec))
                .or_default()
                .push(proof);
        }
        let mut metrics = SchedulerMetrics::default();
        let groups = execution_groups(builders, normal_phase_dag);
        let summary_metrics = summary_enabled();
        let last_dirty_normal = if summary_metrics && !normal_phase_dag {
            groups.iter().rposition(|group| {
                group.iter().any(|&index| {
                    let builder = &builders[index];
                    let slot = builder_slot(builder);
                    builder.definition.kind != BuilderKind::PostProcess
                        && (dirty_by_application.contains_key(&slot)
                            || pending_by_application.contains_key(&slot))
                })
            })
        } else {
            None
        };
        let mut dep_graph_phases: BTreeMap<String, (u8, u32)> = BTreeMap::new();
        let mut post_process_hints: HashMap<String, u128> = HashMap::new();
        let mut guard =
            normal_phase_dag.then(|| SpeculativeGuard::new(builders, self.dirty, self.pending));
        for (group_index, group) in groups.into_iter().enumerate() {
            let is_normal_group = builders[group[0]].definition.kind == BuilderKind::Normal;
            let mut ready = if normal_phase_dag && is_normal_group {
                ReadyApplications::with_priorities(
                    &dependencies,
                    &group,
                    Some(ready_priorities(builders, &dependencies, &group)),
                )
            } else {
                ReadyApplications::new(&dependencies, &group)
            };
            let mut phase_baselines: BTreeMap<u32, PhaseBaselineCache> = BTreeMap::new();
            let mut phase_remaining: BTreeMap<u32, usize> = BTreeMap::new();
            for &index in &group {
                *phase_remaining.entry(builders[index].phase).or_default() += 1;
            }
            let mut remaining = group.len();
            while remaining > 0 {
                while let Some(index) = ready.newly_ready.pop_front() {
                    let builder = &builders[index];
                    let slot = builder_slot(builder);
                    // Consume dirty inputs first. Keep the application open
                    // until its pending leaves have settled, including when
                    // every dirty input was skipped during preparation.
                    let dirty = dirty_by_application.remove(&slot).unwrap_or_default();
                    let pending = if dirty.is_empty() {
                        pending_by_application.remove(&slot).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let mut prepared = self.prepare(builder, &dirty, &pending)?;
                    if let Some(first) = applications[index].prepared.take() {
                        prepared.baseline = first.baseline;
                        prepared.baseline_capture = first.baseline_capture;
                    }
                    if prepared.requests.is_empty() {
                        if pending_by_application.contains_key(&slot) {
                            ready.newly_ready.push_front(index);
                            continue;
                        }
                        remaining -= 1;
                        finish_phase(builder.phase, &mut phase_remaining, &mut phase_baselines);
                        if is_normal_group && let Some(guard) = guard.as_mut() {
                            guard.mark_completed(index);
                        }
                        ready.finish(index);
                    } else {
                        let hint = (builder.definition.kind == BuilderKind::PostProcess)
                            .then(|| post_process_hints.get(&builder.definition.id).copied())
                            .flatten();
                        applications[index].completed = 0;
                        applications[index].in_flight_inputs = 0;
                        applications[index].inputs =
                            InputQueue::seeded(prepared.requests.len(), hint);
                        applications[index].prepared = Some(prepared);
                        insert_ready_input(
                            &mut ready.inputs,
                            index,
                            &self.builders[index],
                            applications[index].inputs.remaining(),
                            0,
                            None,
                            resolver_cap,
                        );
                    }
                }
                if remaining == 0 {
                    break;
                }
                if adaptive_expansion && activated_count < slot_count {
                    let mut demand = ActivationDemand::default();
                    for &index in &group {
                        let app = &applications[index];
                        let remaining_inputs = app.inputs.remaining();
                        if app.prepared.is_none() || remaining_inputs == 0 {
                            continue;
                        }
                        let backlog = remaining_inputs + app.in_flight_inputs;
                        match builders[index].definition.kind {
                            BuilderKind::Normal => {
                                demand.ready_normal +=
                                    normal_application_demand(backlog, resolver_cap);
                                if app.in_flight == 0 {
                                    demand.unstaffed_normal += 1;
                                }
                            }
                            BuilderKind::PostProcess => {
                                demand.ready_pp += backlog;
                            }
                        }
                    }
                    let target =
                        target_activated_slots(slot_count, seeded_count, activated_count, demand);
                    if target > activated_count {
                        for active in &mut activated {
                            if !*active {
                                *active = true;
                                activated_count += 1;
                                if activated_count == target {
                                    break;
                                }
                            }
                        }
                    }
                }
                for want_started in [true, false] {
                    for pass in 0..2 {
                        for worker in 0..slot_count {
                            if !activated[worker]
                                || running[worker].is_some()
                                || started[worker] != want_started
                            {
                                continue;
                            }
                            let package = packages[worker].as_deref();
                            let selection = if pass == 0 {
                                ready.inputs.choose_matching(worker, package)
                            } else {
                                ready.inputs.choose(worker, package)
                            };
                            let Some(index) = selection else {
                                continue;
                            };
                            ready.inputs.remove(index);
                            let app = &mut applications[index];
                            let prepared = app.prepared.as_mut().unwrap();
                            if prepared.baseline.is_none() {
                                let builder = &self.builders[index];
                                let cache =
                                    phase_baselines.entry(builder.phase).or_insert_with(|| {
                                        PhaseBaselineCache::new(
                                            self.plan.visibility.blocked_assets_cached(
                                                builder.phase,
                                                builder.definition.kind,
                                                &BTreeSet::new(),
                                            ),
                                        )
                                    });
                                let capture_started = summary_metrics.then(std::time::Instant::now);
                                let (baseline, kind) =
                                    cache.capture(self.transaction, &self.plan.visibility);
                                if let Some(capture_started) = capture_started {
                                    metrics.baseline_capture_ns +=
                                        capture_started.elapsed().as_nanos() as u64;
                                    metrics.baseline_captures += 1;
                                    match kind {
                                        BaselineCaptureKind::Reused => metrics.baseline_reused += 1,
                                        BaselineCaptureKind::Derived => {
                                            metrics.baseline_derived += 1
                                        }
                                        BaselineCaptureKind::Rebuilt => {
                                            metrics.baseline_rebuilt += 1
                                        }
                                    }
                                }
                                prepared.baseline = Some(baseline);
                                prepared.baseline_capture = if is_normal_group
                                    && let Some(guard) = guard.as_ref()
                                    && phase_remaining
                                        .keys()
                                        .next()
                                        .is_some_and(|&min_phase| min_phase < builder.phase)
                                {
                                    Some(guard.capture_marker())
                                } else {
                                    None
                                };
                            }
                            let width = lease_width(
                                shared_analysis,
                                activated_count,
                                resolver_cap,
                                self.builders[index].definition.kind,
                            );
                            let range = app.inputs.take(width).expect("ready input queue");
                            dispatch.send(
                                worker,
                                WorkspaceLease {
                                    trace_context: crate::telemetry::capture(),
                                    queued: None,
                                    application: index,
                                    package: self.builders[index].package.clone(),
                                    requests: prepared.requests.clone(),
                                    range: range.clone(),
                                    baseline: prepared.baseline.as_ref().unwrap().clone(),
                                },
                            )?;
                            ready.inputs.mark_started(index);
                            app.owner.get_or_insert(worker);
                            app.in_flight += 1;
                            app.in_flight_inputs += range.len();
                            insert_ready_input(
                                &mut ready.inputs,
                                index,
                                &self.builders[index],
                                app.inputs.remaining(),
                                app.in_flight,
                                if shared_analysis { None } else { app.owner },
                                resolver_cap,
                            );
                            packages[worker] = Some(self.builders[index].package.clone());
                            started[worker] = true;
                            running[worker] = Some((index, range));
                        }
                    }
                }
                if running.iter().all(Option::is_none) {
                    return Err(io::Error::other(
                        "workspace scheduler has pending work without a runnable action",
                    ));
                }
                let measure_wait_idle = if !summary_metrics {
                    false
                } else if normal_phase_dag {
                    is_normal_group && phase_remaining.len() > 1
                } else {
                    last_dirty_normal.is_some_and(|last| group_index < last)
                };
                let wait = measure_wait_idle.then(|| {
                    let idle_slots = running
                        .iter()
                        .zip(&activated)
                        .filter(|(slot, active)| **active && slot.is_none())
                        .count() as u64;
                    (idle_slots, std::time::Instant::now())
                });
                let completed = match dispatch.receive()? {
                    WorkspaceEvent::Completed(completed) => completed,
                    WorkspaceEvent::Failed { worker, error } => {
                        return Err(io::Error::other(format!(
                            "workspace worker {worker} failed: {error}"
                        )));
                    }
                };
                if let Some((idle_slots, start)) = wait {
                    metrics.normal_barrier_idle_slot_us +=
                        idle_slots * start.elapsed().as_micros() as u64;
                }
                let lease = running
                    .get_mut(completed.worker)
                    .ok_or_else(|| io::Error::other("invalid workspace completion worker"))?
                    .take();
                if lease != Some((completed.application, completed.range.clone())) {
                    return Err(io::Error::other(
                        "workspace completion does not match its lease",
                    ));
                }
                let results = completed.results?;
                if results.len() != completed.range.len() {
                    return Err(io::Error::other("workspace lease result count mismatch"));
                }
                if is_normal_group
                    && let Some(guard) = guard.as_ref()
                    && let Some(prepared) = applications[completed.application].prepared.as_ref()
                    && let Some(captured_at) = prepared.baseline_capture
                {
                    guard.validate_lease(
                        builders,
                        completed.application,
                        captured_at,
                        &prepared.specs[completed.range.clone()],
                        &results,
                        &completed.dep_graph,
                        &self.state.resolver_dep_graph,
                    )?;
                }
                if normal_phase_dag {
                    self.transaction
                        .reported_deps
                        .extend(completed.dep_graph.keys().cloned());
                    merge_dep_graph(
                        &mut self.state.resolver_dep_graph,
                        &mut dep_graph_phases,
                        dep_graph_phase_rank(&builders[completed.application]),
                        completed.dep_graph,
                    );
                } else {
                    self.transaction
                        .merge_dep_graph(self.state, completed.dep_graph);
                }
                self.state
                    .merge_api_fingerprints(completed.api_fingerprints);
                ready.inputs.remove(completed.application);
                let app = &mut applications[completed.application];
                app.inputs.observe_results(completed.elapsed, &results);
                let builder = &builders[completed.application];
                let updated_hint = post_process_hint_update(
                    builder.definition.kind,
                    &results,
                    app.inputs.estimate(),
                );
                let prepared = app.prepared.as_ref().unwrap();
                for (spec, result) in prepared.specs[completed.range.clone()].iter().zip(results) {
                    record_build_result(
                        self.workspace,
                        self.state,
                        spec,
                        result,
                        Some(self.existing_outputs),
                        self.transaction,
                    )?;
                }
                if let Some(estimate) = updated_hint {
                    post_process_hints.insert(builder.definition.id.clone(), estimate);
                }
                app.completed += completed.range.len();
                app.in_flight -= 1;
                app.in_flight_inputs -= completed.range.len();
                insert_ready_input(
                    &mut ready.inputs,
                    completed.application,
                    &self.builders[completed.application],
                    app.inputs.remaining(),
                    app.in_flight,
                    if shared_analysis { None } else { app.owner },
                    resolver_cap,
                );
                if app.completed == prepared.requests.len() {
                    let slot = builder_slot(&builders[completed.application]);
                    if pending_by_application.contains_key(&slot) {
                        // Reuse the first wave's immutable visibility baseline.
                        ready.newly_ready.push_front(completed.application);
                        continue;
                    }
                    app.prepared = None;
                    remaining -= 1;
                    finish_phase(
                        builders[completed.application].phase,
                        &mut phase_remaining,
                        &mut phase_baselines,
                    );
                    if is_normal_group && let Some(guard) = guard.as_mut() {
                        guard.mark_completed(completed.application);
                    }
                    ready.finish(completed.application);
                }
            }
        }
        require_settled(&pending_by_application)?;
        Ok(metrics)
    }
}

/// Builders the workspace scheduler cannot execute yet.
fn workspace_scheduler_rejects(builder: &ConfiguredBuilder) -> bool {
    builder.definition.is_optional || builder.definition.adds_to_library
}

pub(super) fn run(
    pool: Option<&mut WorkerPool>,
    inputs: ExecutionInputs<'_>,
) -> io::Result<ExecutionResult> {
    let ExecutionInputs {
        options,
        workspace,
        state,
        build_config,
        config_digest,
        plan,
        dirty_plan,
        retained_output_guard,
        asset_digests,
    } = inputs;
    if build_config
        .builders
        .iter()
        .any(workspace_scheduler_rejects)
    {
        return Err(io::Error::other(
            "workspace scheduler requires non-optional builders without shared parts",
        ));
    }
    let DirtyPlan {
        dirty,
        pending,
        other_dirty,
        lazy_force_keys: _,
        deleted_actions,
        existing_outputs,
    } = dirty_plan;
    eprintln!("Rust frontend: {} build action(s)", dirty.len());
    let mut transaction = PendingTransaction::new(&dirty, state, deleted_actions);
    // The workspace scheduler is the only path with phase baseline
    // caches; enable candidate recording before any scheduler mutation.
    transaction.enable_visibility_journal();
    let mut part_filtered_actions = 0;
    let mut trigger_filtered_actions = 0;
    let mut pool_metrics = None;
    let mut scheduler_metrics = None;
    let metrics_enabled = crate::metrics::full_enabled();
    let mut boundary_metrics = init_boundary_metrics(metrics_enabled, other_dirty);
    let mut dispatch_metrics = BTreeMap::<String, (usize, usize)>::new();
    let expected_outputs = plan.expected_outputs().clone();
    if !dirty.is_empty() || !pending.is_empty() {
        let mut active_pool = PoolHandle::start_deferred_or_reuse(
            pool,
            options,
            workspace,
            build_config,
            retained_output_guard,
            asset_digests,
        )?;
        drain_stale_reports(&mut active_pool);
        let builders = {
            let active_slots: BTreeSet<BuilderSlot<'_>> = dirty
                .iter()
                .chain(pending.values().map(|proof| &proof.spec))
                .map(spec_slot)
                .collect();
            build_config
                .builders
                .iter()
                .filter(|builder| active_slots.contains(&builder_slot(builder)))
                .cloned()
                .collect::<Vec<_>>()
        };
        let width = if shared_analysis_cache_enabled() {
            dirty.len() + pending.len()
        } else {
            builders
                .iter()
                .map(|builder| &builder.package)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        };
        scheduler_metrics = Some(active_pool.with_workspace_dispatch(
            workspace,
            config_digest,
            build_config.phase_count(),
            width,
            &plan.visibility,
            |dispatch| {
                Schedule {
                    workspace,
                    state,
                    plan,
                    dirty: &dirty,
                    pending: &pending,
                    existing_outputs: &existing_outputs,
                    builders: &builders,
                    transaction: &mut transaction,
                    part_filtered_actions: &mut part_filtered_actions,
                    trigger_filtered_actions: &mut trigger_filtered_actions,
                    metrics_enabled,
                    boundary_metrics: &mut boundary_metrics,
                    dispatch_metrics: &mut dispatch_metrics,
                }
                .run(dispatch)
            },
        )?);
        backfill_source_fingerprints(
            options,
            workspace,
            state,
            plan,
            &transaction,
            &expected_outputs,
            &mut active_pool,
        );
        pool_metrics = Some(active_pool.metrics());
    }
    // Phase caches are gone once scheduling finishes; release the
    // journal instead of carrying it into commit.
    transaction.visibility_journal = None;
    print_execution_metrics(&boundary_metrics, &dispatch_metrics);
    Ok(ExecutionResult {
        transaction,
        expected_outputs,
        pool_metrics,
        scheduler_metrics,
        part_filtered_actions,
        trigger_filtered_actions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::cutoff::Obligation;
    use crate::build::part_directive::empty_build_result;
    use crate::build::results::record_missing_primary_input;
    use crate::build::tests::configured_builder;
    use crate::plan::{BuildAction, BuilderInstance};
    use std::collections::BTreeSet;

    fn builder(package: &str, target_order: u32, phase: u32) -> ConfiguredBuilder {
        let mut builder =
            configured_builder("copy", &format!("{package}:{package}"), target_order, phase);
        builder.package = package.into();
        builder.target_dependencies = Some(BTreeSet::new());
        builder
    }

    fn spec(builder: &ConfiguredBuilder, input: &str) -> BuildSpec {
        spec_with_outputs(builder, input, &[])
    }

    fn spec_with_outputs(builder: &ConfiguredBuilder, input: &str, outputs: &[&str]) -> BuildSpec {
        Arc::new(BuildAction {
            instance: Arc::new(BuilderInstance {
                builder: builder.definition.clone(),
                target: builder.target.clone(),
                package: builder.package.clone(),
                is_root: builder.is_root,
                phase: builder.phase,
                instance_key: format!(
                    "{}|{}|{}|{}",
                    builder.target, builder.definition.id, builder.phase, builder.package
                ),
                options: builder.options.clone(),
                part_directive_suffix: None,
                api_cutoff: false,
            }),
            input: input.to_owned(),
            outputs: outputs.iter().map(|output| (*output).to_owned()).collect(),
        })
    }

    #[test]
    fn scheduler_accepts_trigger_only_and_rejects_optional_or_shared_parts() {
        let mut candidate = builder("a", 0, 0);
        let mut definition = (*candidate.definition).clone();
        definition.triggers = vec![crate::builder::BuilderTrigger {
            kind: "annotation".into(),
            value: "Deprecated".into(),
        }];
        candidate.definition = Arc::new(definition);
        assert!(!workspace_scheduler_rejects(&candidate));
        candidate.options.insert(
            "run_only_if_triggered".into(),
            serde_json::Value::Bool(false),
        );
        assert!(!workspace_scheduler_rejects(&candidate));
        candidate.options.insert(
            "run_only_if_triggered".into(),
            serde_json::Value::Bool(true),
        );
        assert!(!workspace_scheduler_rejects(&candidate));

        let mut optional = candidate.clone();
        let mut optional_def = (*optional.definition).clone();
        optional_def.is_optional = true;
        optional.definition = Arc::new(optional_def);
        assert!(workspace_scheduler_rejects(&optional));

        let mut shared = candidate;
        let mut shared_def = (*shared.definition).clone();
        shared_def.adds_to_library = true;
        shared.definition = Arc::new(shared_def);
        assert!(workspace_scheduler_rejects(&shared));
    }

    #[test]
    fn dependencies_release_successors_without_waiting_for_independent_peers() {
        let mut builders = vec![
            builder("a", 0, 0),
            builder("b", 1, 0),
            builder("c", 2, 0),
            builder("d", 3, 1),
        ];
        builders[2].package_dependencies = Some(BTreeSet::from(["a".into()]));
        assert_eq!(
            execution_dependencies(&builders, false),
            vec![vec![], vec![], vec![0], vec![]]
        );
        assert_eq!(
            execution_groups(&builders, false),
            vec![vec![0, 1, 2], vec![3]]
        );
        // C can run after A even while B is still active. Missing evidence
        // restores a predecessor rather than assuming independence.
        builders[1].target_dependencies = None;
        assert_eq!(execution_dependencies(&builders, false)[2], vec![0, 1]);
    }

    #[test]
    fn ready_queue_releases_each_successor_only_after_all_predecessors() {
        let mut queue =
            ReadyApplications::new(&[vec![], vec![], vec![0], vec![0, 1]], &[0, 1, 2, 3]);
        assert_eq!(queue.newly_ready.drain(..).collect::<Vec<_>>(), vec![0, 1]);
        queue.finish(0);
        assert_eq!(queue.newly_ready.drain(..).collect::<Vec<_>>(), vec![2]);
        queue.finish(2);
        assert!(queue.newly_ready.is_empty());
        queue.finish(1);
        assert_eq!(queue.newly_ready.drain(..).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn same_package_and_scc_peers_retain_order_and_posts_have_a_barrier() {
        let left = builder("a", 0, 0);
        let mut right = builder("b", 0, 0);
        assert_eq!(
            execution_dependencies(&[left.clone(), right.clone()], false),
            vec![vec![], vec![0]]
        );
        right.target_order = 1;
        right.package = "a".into();
        assert_eq!(
            execution_dependencies(&[left.clone(), right.clone()], false),
            vec![vec![], vec![0]]
        );
        Arc::make_mut(&mut right.definition).kind = BuilderKind::PostProcess;
        assert_eq!(
            execution_groups(&[left, right], false),
            vec![vec![0], vec![1]]
        );
    }

    #[test]
    fn normal_phase_dag_allows_cross_phase_independent_advance_and_keeps_dependents() {
        let mut builders = vec![
            builder("a", 0, 0),
            builder("b", 1, 1),
            builder("c", 2, 1),
            builder("d", 3, 1),
            builder("e", 0, 1),
            builder("a", 4, 1),
            builder("f", 5, 1),
        ];
        builders[2].package_dependencies = Some(BTreeSet::from(["a".into()]));
        builders[3].target_dependencies = Some(BTreeSet::from(["a:a".into()]));
        builders[6].target_dependencies = None;

        let deps = execution_dependencies(&builders, true);
        // Independent later-phase application has no predecessor.
        assert_eq!(deps[1], Vec::<usize>::new());
        // Cross-phase package dependency, target dependency, same SCC/target_order,
        // and same package (plus bidirectional reach from c/d) retain earlier predecessors.
        assert_eq!(deps[2], vec![0]);
        assert_eq!(deps[3], vec![0]);
        assert_eq!(deps[4], vec![0]);
        assert_eq!(deps[5], vec![0, 2, 3]);
        // Missing reachability metadata serializes after all earlier normal apps.
        assert_eq!(deps[6], vec![0, 4, 1, 2, 3, 5]);
    }

    #[test]
    fn normal_phase_dag_groups_all_normal_phases_before_serial_post_groups() {
        let mut post_a = builder("a", 0, 0);
        Arc::make_mut(&mut post_a.definition).kind = BuilderKind::PostProcess;
        let mut post_b = builder("b", 1, 0);
        Arc::make_mut(&mut post_b.definition).kind = BuilderKind::PostProcess;
        let mut post_c = builder("c", 2, 1);
        Arc::make_mut(&mut post_c.definition).kind = BuilderKind::PostProcess;
        let builders = vec![
            builder("a", 0, 0),
            builder("b", 1, 1),
            builder("c", 2, 2),
            post_a,
            post_b,
            post_c,
        ];

        assert_eq!(
            execution_groups(&builders, false),
            vec![vec![0], vec![1], vec![2], vec![3, 4], vec![5]]
        );
        assert_eq!(
            execution_groups(&builders, true),
            vec![vec![0, 1, 2], vec![3, 4], vec![5]]
        );
        // Post-process applications rely on the group barrier after all normal apps,
        // not cross-group dependency edges.
        let deps = execution_dependencies(&builders, true);
        assert!(deps[3].is_empty());
        assert!(deps[4].is_empty());
        assert!(deps[5].is_empty());
    }

    #[test]
    fn deferred_same_phase_slots_wait_for_independent_producers_in_both_modes() {
        let builders = [builder("a", 0, 0), builder("b", 1, 0)];
        let specs = [
            spec(&builders[0], "a|lib/a.dart"),
            spec(&builders[1], "b|lib/b.dart"),
        ];
        let pending = DeferredActions::from([(
            specs[1].action_key(),
            DeferredAction {
                spec: specs[1].clone(),
                obligations: vec![Obligation {
                    producer: specs[0].action_key(),
                    asset: "a|lib/a.g.dart".into(),
                    digest: "d".into(),
                }],
            },
        )]);
        for dag in [false, true] {
            let mut deps = execution_dependencies(&builders, dag);
            assert!(deps[1].is_empty());
            add_deferred_obligation_dependencies(&builders, &specs, &pending, dag, &mut deps);
            assert_eq!(deps[1], [0]);
        }
    }

    #[test]
    fn deferred_obligation_edges_link_earlier_normal_producers_and_deduplicate() {
        let mut builders = vec![
            builder("a", 0, 0),
            builder("b", 1, 0),
            builder("c", 2, 1),
            builder("d", 3, 1),
        ];
        builders[3].package_dependencies = Some(BTreeSet::from(["a".into()]));

        let dirty_a = spec(&builders[0], "a|lib/a.dart");
        let pending_b = spec(&builders[1], "b|lib/b.dart");
        let pending_c = spec(&builders[2], "c|lib/c.dart");
        let pending_d = spec(&builders[3], "d|lib/d.dart");

        let pending = DeferredActions::from([
            (
                pending_b.action_key(),
                DeferredAction {
                    spec: pending_b.clone(),
                    obligations: Vec::new(),
                },
            ),
            (
                pending_c.action_key(),
                DeferredAction {
                    spec: pending_c.clone(),
                    obligations: vec![
                        Obligation {
                            producer: pending_b.action_key(),
                            asset: "b|lib/b.g.dart".into(),
                            digest: "d1".into(),
                        },
                        Obligation {
                            producer: dirty_a.action_key(),
                            asset: "a|lib/a.g.dart".into(),
                            digest: "d2".into(),
                        },
                        Obligation {
                            producer: "missing|producer|key".into(),
                            asset: "x|lib/x.g.dart".into(),
                            digest: "d3".into(),
                        },
                        Obligation {
                            producer: pending_d.action_key(),
                            asset: "d|lib/d.g.dart".into(),
                            digest: "d4".into(),
                        },
                    ],
                },
            ),
            (
                pending_d.action_key(),
                DeferredAction {
                    spec: pending_d.clone(),
                    obligations: vec![Obligation {
                        producer: dirty_a.action_key(),
                        asset: "a|lib/a.g.dart".into(),
                        digest: "d2".into(),
                    }],
                },
            ),
        ]);

        let mut deps = execution_dependencies(&builders, true);
        assert!(deps[2].is_empty());
        assert_eq!(deps[3], vec![0]);

        add_deferred_obligation_dependencies(
            &builders,
            &[dirty_a, pending_b, pending_c, pending_d],
            &pending,
            true,
            &mut deps,
        );
        assert_eq!(deps[2], vec![0, 1]);
        assert_eq!(deps[3], vec![0]);

        let priorities = ready_priorities(&builders, &deps, &[0, 1, 2, 3]);
        assert_eq!(
            priorities,
            vec![
                ReadyPriority {
                    successors: 2,
                    phase: 0,
                },
                ReadyPriority {
                    successors: 1,
                    phase: 0,
                },
                ReadyPriority {
                    successors: 0,
                    phase: 1,
                },
                ReadyPriority {
                    successors: 0,
                    phase: 1,
                },
            ]
        );
    }

    #[test]
    fn merge_dep_graph_keeps_highest_phase_and_preserves_within_phase_and_post_order() {
        let normal_p0 = builder("a", 0, 0);
        let normal_p2 = builder("b", 1, 2);
        let mut post_p0 = builder("c", 2, 0);
        Arc::make_mut(&mut post_p0.definition).kind = BuilderKind::PostProcess;

        let mut graph = BTreeMap::from([("a|lib/a.dart".into(), vec!["stale".into()])]);
        let mut reported = BTreeMap::new();

        // Later normal phase lands first.
        merge_dep_graph(
            &mut graph,
            &mut reported,
            dep_graph_phase_rank(&normal_p2),
            BTreeMap::from([("a|lib/a.dart".into(), vec!["p2_first".into()])]),
        );
        // Earlier normal phase completing afterward must not overwrite newer evidence.
        merge_dep_graph(
            &mut graph,
            &mut reported,
            dep_graph_phase_rank(&normal_p0),
            BTreeMap::from([
                ("a|lib/a.dart".into(), vec!["p0_late".into()]),
                ("b|lib/b.dart".into(), vec!["p0_only".into()]),
            ]),
        );
        assert_eq!(graph["a|lib/a.dart"], vec!["p2_first"]);
        assert_eq!(graph["b|lib/b.dart"], vec!["p0_only"]);

        // Another completion in the same phase preserves existing within-phase overwrite order.
        merge_dep_graph(
            &mut graph,
            &mut reported,
            dep_graph_phase_rank(&normal_p2),
            BTreeMap::from([("a|lib/a.dart".into(), vec!["p2_second".into()])]),
        );
        assert_eq!(graph["a|lib/a.dart"], vec!["p2_second"]);

        // Post-process phase ranks above all normal phases even with a smaller phase number.
        merge_dep_graph(
            &mut graph,
            &mut reported,
            dep_graph_phase_rank(&post_p0),
            BTreeMap::from([("a|lib/a.dart".into(), vec!["post_p0".into()])]),
        );
        assert_eq!(graph["a|lib/a.dart"], vec!["post_p0"]);
    }

    fn build_result(status: &str) -> BuildResult {
        BuildResult {
            execution_us: None,
            shared_part: None,
            stock_inputs: Some(Vec::new()),
            stock_globs: Some(BTreeMap::new()),
            message_type: "build_result".to_owned(),
            id: 0,
            status: status.to_owned(),
            outputs: Vec::new(),
            deleted: Vec::new(),
            reads: Vec::new(),
            resolver_reads: Vec::new(),
            resolver_content_reads: Vec::new(),
            resolver_entrypoints: Vec::new(),
            resolver_used: false,
            glob_reads: Vec::new(),
            diagnostics: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn speculative_guard_enforces_immutable_capture_and_ignores_finished_or_future_producers() {
        use crate::protocol::GlobRead;

        let builders = vec![
            builder("a", 0, 0),
            builder("b", 1, 0),
            builder("c", 2, 1),
            builder("d", 3, 2),
        ];
        let dirty = vec![
            spec_with_outputs(&builders[0], "a|lib/a.dart", &["a|lib/a.g.dart"]),
            spec_with_outputs(&builders[3], "d|lib/d.dart", &["d|lib/d.g.dart"]),
        ];
        let pending_b = spec_with_outputs(&builders[1], "b|lib/b.dart", &["b|lib/b.g.dart"]);
        let pending = DeferredActions::from([(
            pending_b.action_key(),
            DeferredAction {
                spec: pending_b,
                obligations: Vec::new(),
            },
        )]);

        let mut guard = SpeculativeGuard::new(&builders, &dirty, &pending);
        let empty_graph = BTreeMap::new();
        let consumer_specs = [spec(&builders[2], "c|lib/c.dart")];

        // Producer 1 finishes before consumer 2 captures its immutable baseline.
        guard.mark_completed(1);
        let captured_at = guard.capture_marker();

        // Producer 0 finishes after consumer 2's capture; consumer 2's baseline
        // remains unsafe for producer 0's planned output.
        guard.mark_completed(0);

        // Observations of finished producer 1 and future-phase producer 3 are safe.
        let mut safe = build_result("success");
        safe.reads = vec!["b|lib/b.g.dart".into(), "d|lib/d.g.dart".into()];
        safe.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        safe.glob_reads = vec![
            GlobRead {
                package: "b".into(),
                pattern: "lib/*.g.dart".into(),
            },
            GlobRead {
                package: "d".into(),
                pattern: "lib/*.g.dart".into(),
            },
            GlobRead {
                package: "a".into(),
                pattern: "lib/sub/*.g.dart".into(),
            },
        ];
        let safe_dep_graph = BTreeMap::from([(
            "c|lib/c.dart".into(),
            vec!["b|lib/b.g.dart".into(), "d|lib/d.g.dart".into()],
        )]);
        assert!(
            guard
                .validate_lease(
                    &builders,
                    2,
                    captured_at,
                    &consumer_specs,
                    &[safe],
                    &safe_dep_graph,
                    &empty_graph,
                )
                .is_ok()
        );

        // Direct read / existence probe of producer 0's output fails explicitly.
        let mut direct = build_result("success");
        direct.reads = vec!["a|lib/a.g.dart".into()];
        let err = guard
            .validate_lease(
                &builders,
                2,
                captured_at,
                &consumer_specs,
                &[direct],
                &empty_graph,
                &empty_graph,
            )
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("a|lib/a.g.dart"), "{message}");
        assert!(
            message.contains("reported in reads by action `c|lib/c.dart` using builder `copy`"),
            "{message}"
        );
        assert!(message.contains("dependency"), "{message}");
        assert!(
            message.contains("BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG"),
            "{message}"
        );

        // Fresh lease dep_graph reference to producer 0's output fails.
        let mut fresh_resolver = build_result("success");
        fresh_resolver.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let fresh_dep_graph =
            BTreeMap::from([("c|lib/c.dart".into(), vec!["a|lib/a.g.dart".into()])]);
        let message = guard
            .validate_lease(
                &builders,
                2,
                captured_at,
                &consumer_specs,
                &[fresh_resolver],
                &fresh_dep_graph,
                &empty_graph,
            )
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(
                "reached from resolver_entrypoints entry `c|lib/c.dart` reported by action `c|lib/c.dart` using builder `copy` via resolver dep graph: `c|lib/c.dart` -> `a|lib/a.g.dart` (1 edge)"
            ),
            "{message}"
        );

        // Cached resolver path via existing dep_graph fails even with an empty lease dep_graph.
        let mut cached_resolver = build_result("success");
        cached_resolver.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let existing_dep_graph = BTreeMap::from([
            ("c|lib/c.dart".into(), vec!["x|lib/x.dart".into()]),
            ("x|lib/x.dart".into(), vec!["a|lib/a.g.dart".into()]),
        ]);
        let message = guard
            .validate_lease(
                &builders,
                2,
                captured_at,
                &consumer_specs,
                &[cached_resolver],
                &empty_graph,
                &existing_dep_graph,
            )
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(
                "`c|lib/c.dart` -> `x|lib/x.dart` -> `a|lib/a.g.dart` (2 edges, using cached dep graph)"
            ),
            "{message}"
        );

        // Glob matching producer 0's output fails.
        let mut glob_hit = build_result("success");
        glob_hit.glob_reads = vec![GlobRead {
            package: "a".into(),
            pattern: "lib/*.g.dart".into(),
        }];
        let message = guard
            .validate_lease(
                &builders,
                2,
                captured_at,
                &consumer_specs,
                &[glob_hit],
                &empty_graph,
                &empty_graph,
            )
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(
                "matched by glob_reads entry package `a` pattern `lib/*.g.dart` reported by action `c|lib/c.dart` using builder `copy`"
            ),
            "{message}"
        );

        // A genuinely failing action is left to the normal failure/rollback path.
        let mut failed = build_result("error");
        failed.reads = vec!["a|lib/a.g.dart".into()];
        assert!(
            guard
                .validate_lease(
                    &builders,
                    2,
                    captured_at,
                    &consumer_specs,
                    &[failed],
                    &empty_graph,
                    &empty_graph,
                )
                .is_ok()
        );

        // A baseline captured after producer 0 finished sees producer 0 as safe.
        let later_capture = guard.capture_marker();
        let mut later_read = build_result("success");
        later_read.reads = vec!["a|lib/a.g.dart".into()];
        assert!(
            guard
                .validate_lease(
                    &builders,
                    2,
                    later_capture,
                    &consumer_specs,
                    &[later_read],
                    &empty_graph,
                    &empty_graph,
                )
                .is_ok()
        );
    }

    #[test]
    fn speculative_guard_rejection_messages_include_observation_provenance() {
        let builders = vec![builder("a", 0, 0), builder("c", 1, 1)];
        let dirty = vec![spec_with_outputs(
            &builders[0],
            "a|lib/a.dart",
            &["a|lib/a.g.dart"],
        )];
        let guard = SpeculativeGuard::new(&builders, &dirty, &DeferredActions::new());
        let empty_graph = BTreeMap::new();
        let consumer_specs = [spec(&builders[1], "c|lib/c.dart")];
        let rejection =
            |specs: &[BuildSpec],
             results: &[BuildResult],
             lease_dep_graph: &BTreeMap<String, Vec<String>>,
             existing_dep_graph: &BTreeMap<String, Vec<String>>| {
                guard
                    .validate_lease(
                        &builders,
                        1,
                        0,
                        specs,
                        results,
                        lease_dep_graph,
                        existing_dep_graph,
                    )
                    .unwrap_err()
                    .to_string()
            };

        // Direct resolver reports name the field and the reporting action.
        for field in [
            "resolver_reads",
            "resolver_content_reads",
            "resolver_entrypoints",
        ] {
            let mut result = build_result("success");
            match field {
                "resolver_reads" => result.resolver_reads = vec!["a|lib/a.g.dart".into()],
                "resolver_content_reads" => {
                    result.resolver_content_reads = vec!["a|lib/a.g.dart".into()]
                }
                _ => result.resolver_entrypoints = vec!["a|lib/a.g.dart".into()],
            }
            let message = rejection(&consumer_specs, &[result], &empty_graph, &empty_graph);
            assert!(
                message.contains(&format!(
                    "reported in {field} by action `c|lib/c.dart` using builder `copy`"
                )),
                "{message}"
            );
        }

        // An asset no validated action reported, reached from a lease dep
        // graph entry, is called out as lease-only instead of blaming an
        // action: this is the stale/misattributed evidence signal.
        let lease_dep_graph =
            BTreeMap::from([("k|lib/k.dart".into(), vec!["a|lib/a.g.dart".into()])]);
        let message = rejection(
            &consumer_specs,
            &[build_result("success")],
            &lease_dep_graph,
            &empty_graph,
        );
        assert!(
            message.contains(
                "reached only from this lease's resolver dep graph entry `k|lib/k.dart`, not reported by any validated action in the lease; path: `k|lib/k.dart` -> `a|lib/a.g.dart` (1 edge)"
            ),
            "{message}"
        );
        assert!(
            message.contains("stale or misattributed resolver evidence"),
            "{message}"
        );
        assert!(
            !message.contains("add a package or target dependency"),
            "{message}"
        );

        // When the asset is a lease dep graph entry itself, report it as an
        // entry rather than a closure path.
        let lease_dep_graph =
            BTreeMap::from([("a|lib/a.g.dart".into(), vec!["x|lib/x.dart".into()])]);
        let message = rejection(
            &consumer_specs,
            &[build_result("success")],
            &lease_dep_graph,
            &empty_graph,
        );
        assert!(
            message.contains(
                "reported only in this lease's resolver dep graph as an entry, not by any validated action in the lease"
            ),
            "{message}"
        );
        assert!(
            message.contains("stale or misattributed resolver evidence"),
            "{message}"
        );

        // When multiple lease dep graph entries reach the asset, BFS names
        // the closest entry (shortest path) rather than an arbitrary
        // alphabetically-earlier importer; when the remaining hops are in
        // existing_dep_graph, the multi-edge path flags cached edges.
        let lease_dep_graph = BTreeMap::from([
            ("k|lib/k.dart".into(), vec!["x|lib/x.dart".into()]),
            ("x|lib/x.dart".into(), vec!["a|lib/a.g.dart".into()]),
        ]);
        let message = rejection(
            &consumer_specs,
            &[build_result("success")],
            &lease_dep_graph,
            &empty_graph,
        );
        assert!(
            message.contains(
                "reached only from this lease's resolver dep graph entry `x|lib/x.dart`, not reported by any validated action in the lease; path: `x|lib/x.dart` -> `a|lib/a.g.dart` (1 edge)"
            ),
            "{message}"
        );
        let lease_dep_graph =
            BTreeMap::from([("k|lib/k.dart".into(), vec!["x|lib/x.dart".into()])]);
        let existing_dep_graph =
            BTreeMap::from([("x|lib/x.dart".into(), vec!["a|lib/a.g.dart".into()])]);
        let message = rejection(
            &consumer_specs,
            &[build_result("success")],
            &lease_dep_graph,
            &existing_dep_graph,
        );
        assert!(
            message.contains(
                "reached only from this lease's resolver dep graph entry `k|lib/k.dart`, not reported by any validated action in the lease; path: `k|lib/k.dart` -> `x|lib/x.dart` -> `a|lib/a.g.dart` (2 edges, using cached dep graph)"
            ),
            "{message}"
        );

        // Single-edge cached path uses singular "edge" with number-neutral
        // cached dep graph phrasing.
        let mut result = build_result("success");
        result.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let existing_dep_graph =
            BTreeMap::from([("c|lib/c.dart".into(), vec!["a|lib/a.g.dart".into()])]);
        let message = rejection(
            &consumer_specs,
            &[result],
            &empty_graph,
            &existing_dep_graph,
        );
        assert!(
            message.contains("`c|lib/c.dart` -> `a|lib/a.g.dart` (1 edge, using cached dep graph)"),
            "{message}"
        );

        // Multi-edge action closure purely within lease_dep_graph reports all
        // hops without flagging cached edges.
        let mut result = build_result("success");
        result.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let lease_dep_graph = BTreeMap::from([
            ("c|lib/c.dart".into(), vec!["x|lib/x.dart".into()]),
            ("x|lib/x.dart".into(), vec!["a|lib/a.g.dart".into()]),
        ]);
        let message = rejection(&consumer_specs, &[result], &lease_dep_graph, &empty_graph);
        assert!(
            message.contains(
                "reached from resolver_entrypoints entry `c|lib/c.dart` reported by action `c|lib/c.dart` using builder `copy` via resolver dep graph: `c|lib/c.dart` -> `x|lib/x.dart` -> `a|lib/a.g.dart` (2 edges)"
            ),
            "{message}"
        );
        assert!(!message.contains("cached"), "{message}");

        // When an action did report the entrypoint, attribution goes to that
        // action even though the lease dep graph also contains the asset.
        let mut result = build_result("success");
        result.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let lease_dep_graph = BTreeMap::from([
            ("c|lib/c.dart".into(), vec!["a|lib/a.g.dart".into()]),
            ("k|lib/k.dart".into(), vec!["a|lib/a.g.dart".into()]),
        ]);
        let message = rejection(&consumer_specs, &[result], &lease_dep_graph, &empty_graph);
        assert!(
            message.contains("reached from resolver_entrypoints entry `c|lib/c.dart`"),
            "{message}"
        );
        assert!(!message.contains("misattributed"), "{message}");

        // With several actions in the lease, the reporting action's input is
        // the one named; a direct resolver report also wins over an indirect
        // closure from an earlier action.
        let specs = [
            spec(&builders[1], "c|lib/first.dart"),
            spec(&builders[1], "c|lib/second.dart"),
        ];
        let mut first = build_result("success");
        first.resolver_entrypoints = vec!["c|lib/first.dart".into()];
        let mut second = build_result("success");
        second.resolver_reads = vec!["a|lib/a.g.dart".into()];
        let lease_dep_graph =
            BTreeMap::from([("c|lib/first.dart".into(), vec!["a|lib/a.g.dart".into()])]);
        let message = rejection(&specs, &[first, second], &lease_dep_graph, &empty_graph);
        assert!(
            message.contains(
                "reported in resolver_reads by action `c|lib/second.dart` using builder `copy`"
            ),
            "{message}"
        );

        // Equal-distance tie converging on a shared intermediate asset
        // attributes to the earlier action, its reporting field, and full path.
        let mut first = build_result("success");
        first.resolver_reads = vec!["c|lib/first.dart".into()];
        let mut second = build_result("success");
        second.resolver_entrypoints = vec!["c|lib/second.dart".into()];
        let lease_dep_graph = BTreeMap::from([
            ("c|lib/first.dart".into(), vec!["x|lib/shared.dart".into()]),
            ("c|lib/second.dart".into(), vec!["x|lib/shared.dart".into()]),
            ("x|lib/shared.dart".into(), vec!["a|lib/a.g.dart".into()]),
        ]);
        let message = rejection(&specs, &[first, second], &lease_dep_graph, &empty_graph);
        assert!(
            message.contains(
                "reached from resolver_reads entry `c|lib/first.dart` reported by action `c|lib/first.dart` using builder `copy` via resolver dep graph: `c|lib/first.dart` -> `x|lib/shared.dart` -> `a|lib/a.g.dart` (2 edges)"
            ),
            "{message}"
        );

        // Duplicate seed reported by two actions with different fields
        // attributes to the first report (both directly and through closure).
        let mut first = build_result("success");
        first.resolver_content_reads = vec!["x|lib/shared.dart".into()];
        let mut second = build_result("success");
        second.resolver_entrypoints = vec!["x|lib/shared.dart".into()];
        let lease_dep_graph =
            BTreeMap::from([("x|lib/shared.dart".into(), vec!["a|lib/a.g.dart".into()])]);
        let message = rejection(&specs, &[first, second], &lease_dep_graph, &empty_graph);
        assert!(
            message.contains(
                "reached from resolver_content_reads entry `x|lib/shared.dart` reported by action `c|lib/first.dart` using builder `copy` via resolver dep graph: `x|lib/shared.dart` -> `a|lib/a.g.dart` (1 edge)"
            ),
            "{message}"
        );

        let mut first = build_result("success");
        first.resolver_content_reads = vec!["a|lib/a.g.dart".into()];
        let mut second = build_result("success");
        second.resolver_reads = vec!["a|lib/a.g.dart".into()];
        let message = rejection(&specs, &[first, second], &empty_graph, &empty_graph);
        assert!(
            message.contains(
                "reported in resolver_content_reads by action `c|lib/first.dart` using builder `copy`"
            ),
            "{message}"
        );

        // Paths up to 12 nodes are shown in full; longer paths are truncated
        // in the middle while keeping the origin, rejected asset, and exact
        // edge count.
        let mut result = build_result("success");
        result.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let mut twelve_node_graph = BTreeMap::new();
        let mut previous = "c|lib/c.dart".to_owned();
        for index in 0..10 {
            let next = format!("x|lib/x{index}.dart");
            twelve_node_graph.insert(previous, vec![next.clone()]);
            previous = next;
        }
        twelve_node_graph.insert(previous, vec!["a|lib/a.g.dart".into()]);
        let message = rejection(
            &consumer_specs,
            std::slice::from_ref(&result),
            &empty_graph,
            &twelve_node_graph,
        );
        assert!(!message.contains("…"), "{message}");
        assert!(message.contains("(11 edges"), "{message}");

        let mut existing_dep_graph = BTreeMap::new();
        let mut previous = "c|lib/c.dart".to_owned();
        for index in 0..12 {
            let next = format!("x|lib/x{index}.dart");
            existing_dep_graph.insert(previous, vec![next.clone()]);
            previous = next;
        }
        existing_dep_graph.insert(previous, vec!["a|lib/a.g.dart".into()]);
        let message = rejection(
            &consumer_specs,
            &[result],
            &empty_graph,
            &existing_dep_graph,
        );
        assert!(message.contains("…"), "{message}");
        assert!(message.contains("`c|lib/c.dart` ->"), "{message}");
        assert!(message.contains("`a|lib/a.g.dart` (13 edges"), "{message}");
    }
    /// Differential test: random sequences through the real result
    /// recording paths must derive baselines that match
    /// `WorkspaceBaseline::new(...)` on every field except `id` (with
    /// real source/cache and post-process visibility). Covers pending
    /// replacement, missing primary inputs, part-filter empty results,
    /// post-process dynamic outputs and primary deletion, notify seeding
    /// from on-disk expected outputs, held-baseline immutability, and
    /// several phase caches with different hidden sets capturing against
    /// one journal.
    #[test]
    fn visibility_journal_skip_agrees_with_matches_on_random_sequences() -> io::Result<()> {
        use crate::builder::{BuildTo, RustBuildConfig};
        use crate::graph::ActionState;
        use crate::protocol::BuildOutput;

        let (_dir, workspace) =
            crate::test_support::TempDir::workspace("visibility-journal", "app")?;

        let normal0 = builder("app", 0, 0);
        let mut normal1 = builder("app", 0, 1);
        Arc::make_mut(&mut normal1.definition).id = "copy_cache".into();
        Arc::make_mut(&mut normal1.definition).build_to = BuildTo::Cache;
        let mut post = builder("app", 0, 0);
        Arc::make_mut(&mut post.definition).kind = BuilderKind::PostProcess;
        Arc::make_mut(&mut post.definition).id = "post".into();
        Arc::make_mut(&mut post.definition).build_to = BuildTo::Cache;

        // Six normal actions alternating source (phase 0) and cache
        // (phase 1) outputs, each with a declared output and a stale
        // graph output the plan no longer declares, plus a post-process
        // action per generated output.
        let mut normal_specs = Vec::new();
        let mut post_specs = Vec::new();
        let mut actions = BTreeMap::new();
        for i in 0..6 {
            let input = format!("app|lib/in{i}.dart");
            let output = format!("app|lib/out{i}.g.dart");
            let stale = format!("app|lib/old{i}.g.dart");
            let spec = spec_with_outputs(
                if i % 2 == 0 { &normal0 } else { &normal1 },
                &input,
                &[&output],
            );
            actions.insert(
                spec.action_key(),
                ActionState {
                    builder: spec.instance.builder.id.clone(),
                    input: input.clone(),
                    outputs: vec![output.clone(), stale],
                    status: "success".into(),
                    ..ActionState::default()
                },
            );
            normal_specs.push(spec);
            let post_output = format!("app|lib/post{i}.txt");
            let post_spec = spec_with_outputs(&post, &output, &[]);
            actions.insert(
                post_spec.action_key(),
                ActionState {
                    builder: post_spec.instance.builder.id.clone(),
                    input: output,
                    outputs: vec![post_output],
                    status: "success".into(),
                    ..ActionState::default()
                },
            );
            post_specs.push(post_spec);
            // Half the declared outputs exist on disk, so empty results
            // and missing-primary skips seed deleted_notify for them.
            if i % 2 == 0 {
                std::fs::write(
                    workspace.path_for_asset(&format!("app|lib/out{i}.g.dart"))?,
                    b"on disk",
                )?;
            }
        }
        let state = GraphState {
            actions,
            ..GraphState::default()
        };
        let all_specs: Vec<BuildSpec> = normal_specs
            .iter()
            .chain(post_specs.iter())
            .cloned()
            .collect();
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::from([
                (normal0.definition.id.clone(), normal0.definition.clone()),
                (normal1.definition.id.clone(), normal1.definition.clone()),
                (post.definition.id.clone(), post.definition.clone()),
            ]),
        };
        let visibility =
            crate::visibility::AssetVisibility::from_specs(&all_specs, &state, &config);

        // Phase caches with different hidden sets: phase-0 outputs,
        // phase-1 outputs plus stale outputs, and post-process outputs.
        let hidden_sets: Vec<Vec<String>> = vec![
            (0..6)
                .step_by(2)
                .map(|i| format!("app|lib/out{i}.g.dart"))
                .collect(),
            (0..6)
                .flat_map(|i| {
                    [
                        format!("app|lib/old{i}.g.dart"),
                        format!("app|lib/out{i}.g.dart"),
                    ]
                })
                .filter(|asset| asset.contains("old") || asset.contains(['1', '3', '5']))
                .collect(),
            (*visibility.blocked_assets_cached(0, BuilderKind::PostProcess, &BTreeSet::new()))
                .clone(),
            Vec::new(),
        ];

        for seed in [1u64, 42, 0x9e37_79b9_7f4a_7c15] {
            let mut rng = seed;
            let mut next = move || {
                // xorshift64, deterministic across runs and platforms.
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            let mut caches: Vec<PhaseBaselineCache> = hidden_sets
                .iter()
                .map(|hidden| {
                    let mut hidden = hidden.clone();
                    hidden.sort();
                    hidden.dedup();
                    PhaseBaselineCache::new(Arc::new(hidden))
                })
                .collect();
            let mut version = 0u64;
            let mut skips = 0usize;
            let mut derived_count = 0usize;
            let mut reused_count = 0usize;
            let mut rebuilt_count = 0usize;
            for _step in 0..300 {
                let i = (next() % 6) as usize;
                match next() % 6 {
                    0 => transaction.activate(&state, &normal_specs[i]),
                    1 => {
                        // Ordinary result; repeats exercise pending
                        // replacement of the earlier staged output.
                        version += 1;
                        let mut result = empty_build_result(&normal_specs[i]);
                        result.outputs.push(BuildOutput {
                            asset: normal_specs[i].outputs[0].clone(),
                            bytes: Arc::from(format!("v{version}").into_bytes()),
                        });
                        record_build_result(
                            &workspace,
                            &state,
                            &normal_specs[i],
                            result,
                            None,
                            &mut transaction,
                        )?;
                    }
                    2 => {
                        // Part-filter / no-output result.
                        record_build_result(
                            &workspace,
                            &state,
                            &normal_specs[i],
                            empty_build_result(&normal_specs[i]),
                            None,
                            &mut transaction,
                        )?;
                    }
                    3 => record_missing_primary_input(
                        &workspace,
                        &state,
                        &normal_specs[i],
                        None,
                        &mut transaction,
                    )?,
                    4 => {
                        // Post-process dynamic output, optionally
                        // deleting its primary input.
                        version += 1;
                        let mut result = empty_build_result(&post_specs[i]);
                        if next() % 2 == 0 {
                            result.outputs.push(BuildOutput {
                                asset: format!("app|lib/post{i}.txt"),
                                bytes: Arc::from(format!("p{version}").into_bytes()),
                            });
                        }
                        if next() % 2 == 0 {
                            result.deleted.push(post_specs[i].input.clone());
                        }
                        record_build_result(
                            &workspace,
                            &state,
                            &post_specs[i],
                            result,
                            None,
                            &mut transaction,
                        )?;
                    }
                    _ => transaction.activate(&state, &post_specs[i]),
                }
                // Capture from every cache after most steps; verify both
                // uniquely-held (in-place) and shared (COW) derivation.
                if next() % 4 == 0 {
                    continue;
                }
                let hold_previous = next() % 2 == 0;
                for cache in &mut caches {
                    let journal = transaction.visibility_journal.as_deref().unwrap();
                    let skippable = cache.baseline.is_some()
                        && journal[cache.verified_journal_pos..]
                            .iter()
                            .all(|c| cache.hidden.binary_search(c).is_ok());
                    let held = if hold_previous {
                        cache.baseline.clone()
                    } else {
                        None
                    };
                    let previous_id = cache.baseline.as_ref().map(|b| b.id());
                    if let Some(baseline) = &held {
                        let matches = baseline.matches(
                            &transaction.overlay,
                            &transaction.deleted_overlay,
                            &transaction.deleted_notify,
                            &cache.hidden,
                        );
                        assert!(
                            !skippable || matches,
                            "journal would skip a changed visible view (seed {seed})"
                        );
                        if skippable {
                            skips += 1;
                        }
                    } else if skippable {
                        skips += 1;
                    }
                    let (captured, kind) = cache.capture(&transaction, &visibility);
                    match kind {
                        BaselineCaptureKind::Reused => {
                            reused_count += 1;
                            assert_eq!(Some(captured.id()), previous_id);
                        }
                        BaselineCaptureKind::Derived => {
                            derived_count += 1;
                            assert_ne!(Some(captured.id()), previous_id);
                        }
                        BaselineCaptureKind::Rebuilt => {
                            rebuilt_count += 1;
                            assert!(previous_id.is_none());
                        }
                    }
                    let expected = WorkspaceBaseline::new(
                        &transaction.overlay,
                        &transaction.deleted_overlay,
                        &transaction.deleted_notify,
                        &visibility,
                        &cache.hidden,
                    );
                    assert!(
                        captured.content_eq(&expected),
                        "derived baseline disagreed with WorkspaceBaseline::new (seed {seed})"
                    );
                    if skippable {
                        assert_eq!(kind, BaselineCaptureKind::Reused);
                        if let Some(previous) = &held {
                            assert!(Arc::ptr_eq(&captured, previous));
                        }
                    }
                }
            }
            // The sequences must exercise reuse, derivation, and initial rebuild.
            assert!(skips > 0, "no journal skips exercised (seed {seed})");
            assert!(
                reused_count > 0,
                "no baseline reuses exercised (seed {seed})"
            );
            assert!(
                derived_count > 0,
                "no baseline derivations exercised (seed {seed})"
            );
            assert_eq!(rebuilt_count, caches.len());
        }
        Ok(())
    }

    #[test]
    fn phase_baseline_cache_reuses_on_cancelling_changes_and_falls_back_without_journal() {
        let visibility = crate::visibility::AssetVisibility::default();
        let state = GraphState::default();
        let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
        transaction.enable_visibility_journal();
        let asset = "app|lib/a.g.dart".to_owned();
        transaction
            .overlay
            .insert(asset.clone(), Arc::from(&b"v1"[..]));

        let mut cache = PhaseBaselineCache::new(Arc::new(Vec::new()));
        let (initial, kind) = cache.capture(&transaction, &visibility);
        assert_eq!(kind, BaselineCaptureKind::Rebuilt);

        // Record a change and revert it before capture; capture must reuse the
        // original Arc/id and still advance verified_journal_pos.
        transaction
            .visibility_journal
            .as_mut()
            .unwrap()
            .extend([asset.clone(), asset.clone()]);
        transaction
            .overlay
            .insert(asset.clone(), Arc::from(&b"v2"[..]));
        transaction
            .overlay
            .insert(asset.clone(), Arc::from(&b"v1"[..]));
        let (after_cancel, kind) = cache.capture(&transaction, &visibility);
        assert_eq!(kind, BaselineCaptureKind::Reused);
        assert!(Arc::ptr_eq(&initial, &after_cancel));
        assert_eq!(initial.id(), after_cancel.id());
        assert_eq!(
            cache.verified_journal_pos,
            transaction.visibility_journal.as_ref().unwrap().len()
        );

        // Without a journal, capture falls back to matches()/new().
        transaction.visibility_journal = None;
        let (reused_no_journal, kind) = cache.capture(&transaction, &visibility);
        assert_eq!(kind, BaselineCaptureKind::Reused);
        assert!(Arc::ptr_eq(&initial, &reused_no_journal));
        transaction.overlay.insert(asset, Arc::from(&b"v3"[..]));
        let (rebuilt_no_journal, kind) = cache.capture(&transaction, &visibility);
        assert_eq!(kind, BaselineCaptureKind::Rebuilt);
        assert_ne!(initial.id(), rebuilt_no_journal.id());
    }
    /// Each candidate source must be load-bearing on its own: in every
    /// scenario below, removing that one source from the journal would
    /// leave only hidden (or no) candidates while the visible view
    /// changed, which the assertions reject.
    #[test]
    fn visibility_journal_each_candidate_source_is_load_bearing() -> io::Result<()> {
        use crate::graph::ActionState;
        use crate::protocol::BuildOutput;

        let (_dir, workspace) =
            crate::test_support::TempDir::workspace("visibility-journal-sources", "app")?;
        let visibility = crate::visibility::AssetVisibility::default();
        let normal = builder("app", 0, 0);
        let mut post = builder("app", 0, 0);
        Arc::make_mut(&mut post.definition).kind = BuilderKind::PostProcess;
        Arc::make_mut(&mut post.definition).id = "post".into();

        // Returns (skippable, matches) for the cache's current baseline.
        fn decision(cache: &PhaseBaselineCache, transaction: &PendingTransaction) -> (bool, bool) {
            let journal = transaction.visibility_journal.as_deref().unwrap();
            let skippable = journal[cache.verified_journal_pos..]
                .iter()
                .all(|c| cache.hidden.binary_search(c).is_ok());
            let matches = cache.baseline.as_ref().unwrap().matches(
                &transaction.overlay,
                &transaction.deleted_overlay,
                &transaction.deleted_notify,
                &cache.hidden,
            );
            (skippable, matches)
        }
        fn fresh_cache(hidden: &[&str]) -> PhaseBaselineCache {
            let mut hidden: Vec<String> = hidden.iter().map(|s| (*s).to_owned()).collect();
            hidden.sort();
            PhaseBaselineCache::new(Arc::new(hidden))
        }

        // Declared outputs only: no graph action, empty result for an
        // on-disk declared output seeds deleted + notify.
        {
            let spec = spec_with_outputs(&normal, "app|lib/a.dart", &["app|lib/a.g.dart"]);
            std::fs::write(workspace.path_for_asset("app|lib/a.g.dart")?, b"disk")?;
            let state = GraphState::default();
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            let mut cache = fresh_cache(&[]);
            cache.capture(&transaction, &visibility);
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut transaction,
            )?;
            assert_eq!(decision(&cache, &transaction), (false, false));
        }

        // Notify only: the declared output is already deleted (not on
        // disk, so no notify); once it exists on disk, an empty result
        // adds only the notify membership.
        {
            let spec = spec_with_outputs(&normal, "app|lib/b.dart", &["app|lib/b.g.dart"]);
            let state = GraphState::default();
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut transaction,
            )?;
            let mut cache = fresh_cache(&[]);
            cache.capture(&transaction, &visibility);
            std::fs::write(workspace.path_for_asset("app|lib/b.g.dart")?, b"disk")?;
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut transaction,
            )?;
            assert_eq!(decision(&cache, &transaction), (false, false));
        }

        // Dynamic post-process output only: no graph action, no
        // declared outputs.
        {
            let spec = spec_with_outputs(&post, "app|lib/c.g.dart", &[]);
            let state = GraphState::default();
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            let mut cache = fresh_cache(&[]);
            cache.capture(&transaction, &visibility);
            let mut result = empty_build_result(&spec);
            result.outputs.push(BuildOutput {
                asset: "app|lib/c.txt".into(),
                bytes: Arc::from(&b"dyn"[..]),
            });
            record_build_result(&workspace, &state, &spec, result, None, &mut transaction)?;
            assert_eq!(decision(&cache, &transaction), (false, false));
        }

        // Post-process primary deletion only: the graph previous output
        // is hidden from this cache, so only the deleted candidate is
        // visible.
        {
            let spec = spec_with_outputs(&post, "app|lib/d.g.dart", &[]);
            let state = GraphState {
                actions: BTreeMap::from([(
                    spec.action_key(),
                    ActionState {
                        outputs: vec!["app|lib/d.txt".into()],
                        status: "success".into(),
                        ..ActionState::default()
                    },
                )]),
                ..GraphState::default()
            };
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            let mut cache = fresh_cache(&["app|lib/d.txt"]);
            cache.capture(&transaction, &visibility);
            let mut result = empty_build_result(&spec);
            result.deleted.push("app|lib/d.g.dart".into());
            record_build_result(&workspace, &state, &spec, result, None, &mut transaction)?;
            assert_eq!(decision(&cache, &transaction), (false, false));
        }

        // Pending previous output only: a second dynamic output (hidden
        // from this cache) replaces the first (visible). Only the
        // pending-action candidate is visible.
        {
            let spec = spec_with_outputs(&post, "app|lib/e.g.dart", &[]);
            let state = GraphState::default();
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            let mut result = empty_build_result(&spec);
            result.outputs.push(BuildOutput {
                asset: "app|lib/e1.txt".into(),
                bytes: Arc::from(&b"one"[..]),
            });
            record_build_result(&workspace, &state, &spec, result, None, &mut transaction)?;
            let mut cache = fresh_cache(&["app|lib/e2.txt"]);
            cache.capture(&transaction, &visibility);
            let mut result = empty_build_result(&spec);
            result.outputs.push(BuildOutput {
                asset: "app|lib/e2.txt".into(),
                bytes: Arc::from(&b"two"[..]),
            });
            record_build_result(&workspace, &state, &spec, result, None, &mut transaction)?;
            assert_eq!(decision(&cache, &transaction), (false, false));
        }

        // Graph previous output only, via activate: the stale output is
        // not declared by the current spec.
        {
            let spec = spec_with_outputs(&normal, "app|lib/f.dart", &["app|lib/f.g.dart"]);
            let state = GraphState {
                actions: BTreeMap::from([(
                    spec.action_key(),
                    ActionState {
                        outputs: vec!["app|lib/f.old.dart".into()],
                        status: "success".into(),
                        ..ActionState::default()
                    },
                )]),
                ..GraphState::default()
            };
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            // Declared output hidden, so only the graph candidate shows.
            let mut cache = fresh_cache(&["app|lib/f.g.dart"]);
            cache.capture(&transaction, &visibility);
            transaction.activate(&state, &spec);
            assert_eq!(decision(&cache, &transaction), (false, false));
        }
        // Graph previous output only, via result recording: same stale
        // output, but through record_build_result's candidate lookup.
        {
            let spec = spec_with_outputs(&normal, "app|lib/g.dart", &["app|lib/g.g.dart"]);
            let state = GraphState {
                actions: BTreeMap::from([(
                    spec.action_key(),
                    ActionState {
                        outputs: vec!["app|lib/g.old.dart".into()],
                        status: "success".into(),
                        ..ActionState::default()
                    },
                )]),
                ..GraphState::default()
            };
            let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
            transaction.enable_visibility_journal();
            let mut cache = fresh_cache(&["app|lib/g.g.dart"]);
            cache.capture(&transaction, &visibility);
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut transaction,
            )?;
            assert_eq!(decision(&cache, &transaction), (false, false));
        }
        Ok(())
    }

    #[test]
    fn lease_width_counts_only_eligible_workers() {
        // Capped normal applications split leases across participating
        // workers only, even when more slots are activated.
        assert_eq!(lease_width(true, 16, Some(1), BuilderKind::Normal), 1);
        assert_eq!(lease_width(true, 16, Some(2), BuilderKind::Normal), 2);
        assert_eq!(lease_width(true, 2, Some(8), BuilderKind::Normal), 2);
        assert_eq!(lease_width(true, 16, None, BuilderKind::Normal), 16);
        // Post-process applications stay uncapped.
        assert_eq!(lease_width(true, 16, Some(1), BuilderKind::PostProcess), 16);
        // Shared-cache-disabled dispatch keeps width one.
        assert_eq!(lease_width(false, 16, Some(2), BuilderKind::Normal), 1);
        assert_eq!(lease_width(true, 0, Some(2), BuilderKind::Normal), 1);
    }

    #[test]
    fn target_activated_slots_gates_expansion_on_demand() {
        // Clean-scale normal backlog activates all slots immediately.
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 500,
                    ready_pp: 0,
                    unstaffed_normal: 10,
                }
            ),
            8
        );

        // 1-file-scale stays at 1-2 slots.
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 1,
                    ready_pp: 0,
                    unstaffed_normal: 1,
                }
            ),
            1
        );
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 2,
                    ready_pp: 0,
                    unstaffed_normal: 2,
                }
            ),
            2
        );

        // Post-process-only cheap backlog samples on 1 slot first before scaling.
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 0,
                    ready_pp: 128,
                    unstaffed_normal: 0,
                }
            ),
            1
        );
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 0,
                    ready_pp: 129,
                    unstaffed_normal: 0,
                }
            ),
            2
        );
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 0,
                    ready_pp: 2048,
                    unstaffed_normal: 0,
                }
            ),
            8
        );

        // Unstaffed frontier grows by at most one slot per assignment round.
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: 6,
                    ready_pp: 0,
                    unstaffed_normal: 6,
                }
            ),
            2
        );
        assert_eq!(
            target_activated_slots(
                8,
                0,
                2,
                ActivationDemand {
                    ready_normal: 6,
                    ready_pp: 0,
                    unstaffed_normal: 5,
                }
            ),
            3
        );
        assert_eq!(
            target_activated_slots(
                8,
                0,
                3,
                ActivationDemand {
                    ready_normal: 6,
                    ready_pp: 0,
                    unstaffed_normal: 3,
                }
            ),
            3
        );

        // Seeded floor and monotonic activation never shrink activated slots.
        assert_eq!(
            target_activated_slots(8, 4, 4, ActivationDemand::default()),
            4
        );
        assert_eq!(
            target_activated_slots(
                8,
                2,
                5,
                ActivationDemand {
                    ready_normal: 1,
                    ready_pp: 0,
                    unstaffed_normal: 1,
                }
            ),
            5
        );
        // Target clamps to slot_count.
        assert_eq!(
            target_activated_slots(
                3,
                4,
                1,
                ActivationDemand {
                    ready_normal: 100,
                    ready_pp: 0,
                    unstaffed_normal: 10,
                }
            ),
            3
        );
        assert_eq!(
            target_activated_slots(0, 0, 0, ActivationDemand::default()),
            0
        );

        // Normal application demand is capped by resolver participation.
        assert_eq!(normal_application_demand(500, None), 500);
        assert_eq!(normal_application_demand(500, Some(2)), 16);
        assert_eq!(normal_application_demand(5, Some(2)), 5);
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: normal_application_demand(500, Some(2)),
                    ready_pp: 0,
                    unstaffed_normal: 1,
                }
            ),
            2
        );
        assert_eq!(
            target_activated_slots(
                8,
                0,
                1,
                ActivationDemand {
                    ready_normal: normal_application_demand(500, Some(2)) * 2,
                    ready_pp: 0,
                    unstaffed_normal: 2,
                }
            ),
            4
        );

        // Shared-cache-disabled path activates all slots immediately.
        assert_eq!(
            initial_activated_slots(4, &[false, false, false, false], true, false),
            vec![true, true, true, true]
        );
        assert_eq!(
            initial_activated_slots(4, &[false, false, false, false], true, true),
            vec![true, false, false, false]
        );
        assert_eq!(
            initial_activated_slots(4, &[true, false, true, false], true, true),
            vec![true, false, true, false]
        );
        assert_eq!(
            initial_activated_slots(4, &[false, false, false, false], false, true),
            vec![true, true, true, true]
        );
    }

    #[test]
    fn post_process_hint_update_accepts_only_timed_successful_post_process_results() {
        let timed = |status: &str, micros: Option<u64>| {
            let mut result = build_result(status);
            result.execution_us = micros;
            result
        };

        assert_eq!(
            post_process_hint_update(
                BuilderKind::PostProcess,
                &[
                    timed("success", Some(250)),
                    timed("not_triggered", Some(10))
                ],
                Some(250)
            ),
            Some(250)
        );
        // Normal builders never record hints.
        assert_eq!(
            post_process_hint_update(
                BuilderKind::Normal,
                &[timed("success", Some(250))],
                Some(250)
            ),
            None
        );
        // Missing execution_us or failing status suppresses hint update.
        assert_eq!(
            post_process_hint_update(
                BuilderKind::PostProcess,
                &[timed("success", Some(250)), timed("success", None)],
                Some(250)
            ),
            None
        );
        assert_eq!(
            post_process_hint_update(
                BuilderKind::PostProcess,
                &[timed("success", Some(250)), timed("error", Some(100))],
                Some(250)
            ),
            None
        );
        assert_eq!(
            post_process_hint_update(BuilderKind::PostProcess, &[], Some(250)),
            None
        );
    }

    #[test]
    fn insert_ready_input_honors_explicit_resolver_cap_for_normal_apps_only() {
        let normal_a = builder("a", 0, 0);
        let normal_b = builder("b", 1, 0);
        let mut post = builder("c", 2, 0);
        Arc::make_mut(&mut post.definition).kind = BuilderKind::PostProcess;

        // With cap = Some(2), normal app 0 stays selectable at in_flight = 1,
        // is withheld at in_flight = 2 while app 1 remains selectable, and
        // becomes selectable again once a completion drops in_flight to 1.
        let mut ready = ReadyInputs::default();
        insert_ready_input(&mut ready, 0, &normal_a, 20, 1, None, Some(2));
        insert_ready_input(&mut ready, 1, &normal_b, 10, 1, None, Some(2));
        assert_eq!(ready.choose(0, Some("a")), Some(0));

        ready.remove(0);
        insert_ready_input(&mut ready, 0, &normal_a, 15, 2, None, Some(2));
        assert_eq!(ready.choose(0, Some("a")), Some(1));

        insert_ready_input(&mut ready, 0, &normal_a, 15, 1, None, Some(2));
        assert_eq!(ready.choose(0, Some("a")), Some(0));

        // Post-process applications are never capped.
        let mut post_ready = ReadyInputs::default();
        insert_ready_input(&mut post_ready, 2, &post, 100, 4, None, Some(1));
        assert_eq!(post_ready.choose(0, Some("c")), Some(2));

        // Uncapped (None) keeps normal applications selectable regardless of in_flight.
        let mut uncapped = ReadyInputs::default();
        insert_ready_input(&mut uncapped, 0, &normal_a, 15, 4, None, None);
        assert_eq!(uncapped.choose(0, Some("a")), Some(0));
    }
}
