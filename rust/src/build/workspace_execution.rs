//! Phase barriers with a dependency-ready workspace action queue.
use super::cutoff::{
    BoundaryCounts, BoundaryOutcome, DeferredAction, DeferredActions, boundary_outcome,
};
use super::dirty::DirtyPlan;
use super::execution::{
    BuilderSlot, ExecutionInputs, ExecutionResult, builder_slot, execution_order,
    init_boundary_metrics, print_execution_metrics, require_settled, spec_slot,
};
use super::part_directive::{
    empty_build_result, part_directive_filter_disabled, part_directive_skips,
};
use super::planning::PlannedActions;
use super::results::{record_build_result, record_missing_primary_input};
use super::transaction::PendingTransaction;
use super::workspace_ready::{ReadyApplications, ReadyPriority};
use crate::builder::{BuilderKind, ConfiguredBuilder};
use crate::frontend::worker_executable;
use crate::graph::GraphState;
use crate::metrics::{SchedulerMetrics, summary_enabled};
use crate::plan::BuildSpec;
use crate::protocol::BuildResult;
use crate::worker::{
    BuildRequest, InputQueue, WorkerPool, WorkspaceBaseline, WorkspaceDispatch, WorkspaceLease,
    shared_analysis_cache_enabled,
};
use crate::workspace::{Workspace, asset_matches_glob, glob_candidates};
use std::collections::{BTreeMap, BTreeSet};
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

    fn check_asset(
        &self,
        builders: &[ConfiguredBuilder],
        consumer: usize,
        captured_at: u64,
        asset: &str,
    ) -> io::Result<()> {
        if let Some(producer) = self.at_risk_producer(builders, consumer, captured_at, asset) {
            return Err(unsafe_speculative_observation(
                &builders[consumer],
                asset,
                &builders[producer],
            ));
        }
        Ok(())
    }

    fn validate_lease(
        &self,
        builders: &[ConfiguredBuilder],
        consumer: usize,
        captured_at: u64,
        results: &[BuildResult],
        lease_dep_graph: &BTreeMap<String, Vec<String>>,
        existing_dep_graph: &BTreeMap<String, Vec<String>>,
    ) -> io::Result<()> {
        if self.planned_outputs.is_empty() {
            return Ok(());
        }
        let mut any_success = false;
        let mut resolver_stack: Vec<&str> = Vec::new();
        for result in results {
            if result.status != "success" && result.status != "not_triggered" {
                continue;
            }
            any_success = true;
            for asset in &result.reads {
                self.check_asset(builders, consumer, captured_at, asset)?;
            }
            for asset in result
                .resolver_reads
                .iter()
                .chain(&result.resolver_content_reads)
                .chain(&result.resolver_entrypoints)
            {
                resolver_stack.push(asset.as_str());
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
                        ));
                    }
                }
            }
        }
        if !any_success {
            return Ok(());
        }
        for (asset, deps) in lease_dep_graph {
            resolver_stack.push(asset.as_str());
            for dep in deps {
                resolver_stack.push(dep.as_str());
            }
        }
        if !resolver_stack.is_empty() {
            let mut visited = BTreeSet::new();
            while let Some(asset) = resolver_stack.pop() {
                if !visited.insert(asset) {
                    continue;
                }
                self.check_asset(builders, consumer, captured_at, asset)?;
                if let Some(deps) = lease_dep_graph
                    .get(asset)
                    .or_else(|| existing_dep_graph.get(asset))
                {
                    for dep in deps {
                        resolver_stack.push(dep.as_str());
                    }
                }
            }
        }
        Ok(())
    }
}

fn unsafe_speculative_observation(
    consumer: &ConfiguredBuilder,
    asset: &str,
    producer: &ConfiguredBuilder,
) -> io::Error {
    io::Error::other(format!(
        "experimental workspace normal DAG rejected speculative observation of `{asset}` by {} (phase {}) before earlier producer {} (phase {}) completed; add a package or target dependency or unset BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG",
        consumer.target, consumer.phase, producer.target, producer.phase
    ))
}

struct PreparedApplication {
    specs: Vec<BuildSpec>,
    requests: Arc<Vec<BuildRequest>>,
    baseline: Option<Arc<WorkspaceBaseline>>,
    baseline_capture: Option<u64>,
}

#[derive(Default)]
struct Application {
    prepared: Option<PreparedApplication>,
    inputs: InputQueue,
    in_flight: usize,
    completed: usize,
    owner: Option<usize>,
}

struct Schedule<'a> {
    workspace: &'a Workspace,
    state: &'a mut GraphState,
    plan: &'a PlannedActions,
    dirty: &'a [BuildSpec],
    pending: &'a DeferredActions,
    builders: &'a [ConfiguredBuilder],
    transaction: &'a mut PendingTransaction,
    part_filtered_actions: &'a mut usize,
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
        let mut activated = Vec::new();
        if !pending.is_empty() {
            let _boundary_span = crate::wall::Span::new("cutoff_boundary_check");
            for &proof in pending {
                let outcome = boundary_outcome(proof, self.state, self.transaction);
                if outcome != BoundaryOutcome::WaivedIdentical {
                    self.transaction.activate(self.state, &proof.spec);
                    activated.push(&proof.spec);
                }
                if self.metrics_enabled {
                    self.boundary_metrics
                        .entry(builder.definition.id.clone())
                        .or_default()
                        .record(outcome);
                }
            }
        }
        let mut specs = Vec::new();
        for spec in dirty.iter().copied().chain(activated) {
            if let Some((build_to, _)) = self.plan.generated_output_locations.get(&spec.input)
                && (self.transaction.deleted_overlay.contains(&spec.input)
                    || (!self.transaction.overlay.contains_key(&spec.input)
                        && !self.workspace.asset_exists_at(&spec.input, *build_to)?))
            {
                record_missing_primary_input(self.workspace, self.state, spec, self.transaction)?;
                continue;
            }
            if !part_directive_filter_disabled()
                && part_directive_skips(self.workspace, &self.transaction.overlay, spec)
            {
                *self.part_filtered_actions += 1;
                record_build_result(
                    self.workspace,
                    self.state,
                    spec,
                    empty_build_result(spec),
                    self.transaction,
                )?;
            } else {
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
        let mut running = vec![None; dispatch.worker_count()];
        let mut packages = dispatch.initial_packages();
        let shared_analysis = shared_analysis_cache_enabled();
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
                        applications[index].completed = 0;
                        applications[index].inputs = InputQueue::new(prepared.requests.len());
                        applications[index].prepared = Some(prepared);
                        ready.inputs.insert(
                            index,
                            &self.builders[index].package,
                            applications[index].inputs.remaining(),
                            0,
                            None,
                        );
                    }
                }
                if remaining == 0 {
                    break;
                }
                for pass in 0..2 {
                    for worker in 0..running.len() {
                        if running[worker].is_some() {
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
                            let cache = phase_baselines.entry(builder.phase).or_insert_with(|| {
                                PhaseBaselineCache {
                                    hidden: self.plan.visibility.blocked_assets_cached(
                                        builder.phase,
                                        builder.definition.kind,
                                        &BTreeSet::new(),
                                    ),
                                    baseline: None,
                                }
                            });
                            if !cache.baseline.as_ref().is_some_and(|baseline| {
                                baseline.matches(
                                    &self.transaction.overlay,
                                    &self.transaction.deleted_overlay,
                                    &self.transaction.deleted_notify,
                                    &cache.hidden,
                                )
                            }) {
                                cache.baseline = Some(WorkspaceBaseline::new(
                                    &self.transaction.overlay,
                                    &self.transaction.deleted_overlay,
                                    &self.transaction.deleted_notify,
                                    &self.plan.visibility,
                                    &cache.hidden,
                                ));
                            }
                            prepared.baseline = cache.baseline.clone();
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
                        let width = if shared_analysis { running.len() } else { 1 };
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
                        ready.inputs.insert(
                            index,
                            &self.builders[index].package,
                            app.inputs.remaining(),
                            app.in_flight,
                            if shared_analysis { None } else { app.owner },
                        );
                        packages[worker] = Some(self.builders[index].package.clone());
                        running[worker] = Some((index, range));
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
                    let idle_slots = running.iter().filter(|slot| slot.is_none()).count() as u64;
                    (idle_slots, std::time::Instant::now())
                });
                let completed = dispatch.receive()?;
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
                    && let Some(captured_at) = applications[completed.application]
                        .prepared
                        .as_ref()
                        .and_then(|prepared| prepared.baseline_capture)
                {
                    guard.validate_lease(
                        builders,
                        completed.application,
                        captured_at,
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
                let prepared = app.prepared.as_ref().unwrap();
                for (spec, result) in prepared.specs[completed.range.clone()].iter().zip(results) {
                    record_build_result(
                        self.workspace,
                        self.state,
                        spec,
                        result,
                        self.transaction,
                    )?;
                }
                app.completed += completed.range.len();
                app.in_flight -= 1;
                ready.inputs.insert(
                    completed.application,
                    &self.builders[completed.application].package,
                    app.inputs.remaining(),
                    app.in_flight,
                    if shared_analysis { None } else { app.owner },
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

pub(super) fn run(
    pool: Option<&mut WorkerPool>,
    inputs: ExecutionInputs<'_>,
) -> io::Result<ExecutionResult> {
    let ExecutionInputs {
        options,
        workspace,
        state,
        build_config,
        config_digest: _,
        plan,
        dirty_plan,
        retained_output_guard,
        asset_digests,
    } = inputs;
    if build_config.builders.iter().any(|builder| {
        builder.definition.is_optional
            || builder.definition.adds_to_library
            || !builder.definition.triggers.is_empty()
    }) {
        return Err(io::Error::other(
            "workspace scheduler requires non-optional builders without shared parts or triggers",
        ));
    }
    let DirtyPlan {
        dirty,
        pending,
        other_dirty,
        deleted_actions,
        ..
    } = dirty_plan;
    eprintln!("Rust frontend: {} build action(s)", dirty.len());
    let mut transaction = PendingTransaction::new(&dirty, state, deleted_actions);
    let mut part_filtered_actions = 0;
    let mut pool_metrics = None;
    let mut scheduler_metrics = None;
    let metrics_enabled = crate::metrics::full_enabled();
    let mut boundary_metrics = init_boundary_metrics(metrics_enabled, other_dirty);
    let mut dispatch_metrics = BTreeMap::<String, (usize, usize)>::new();
    if !dirty.is_empty() || !pending.is_empty() {
        let mut owned_pool = None;
        let active_pool = match pool {
            Some(existing) => existing,
            None => {
                let command = worker_executable(options, build_config)?;
                let mut deferred = WorkerPool::start_deferred(
                    workspace,
                    options.dart_binary.as_deref().unwrap_or("dart"),
                    &command,
                    options.jobs,
                    options.worker.is_none(),
                )?;
                deferred.set_retained_output_guard(retained_output_guard);
                deferred.set_asset_digests(asset_digests);
                owned_pool.insert(deferred)
            }
        };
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
                    builders: &builders,
                    transaction: &mut transaction,
                    part_filtered_actions: &mut part_filtered_actions,
                    metrics_enabled,
                    boundary_metrics: &mut boundary_metrics,
                    dispatch_metrics: &mut dispatch_metrics,
                }
                .run(dispatch)
            },
        )?);
        pool_metrics = Some(active_pool.metrics());
    }
    print_execution_metrics(&boundary_metrics, &dispatch_metrics);
    Ok(ExecutionResult {
        transaction,
        expected_outputs: plan.expected_outputs(),
        pool_metrics,
        scheduler_metrics,
        part_filtered_actions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::cutoff::Obligation;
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
                &[direct],
                &empty_graph,
                &empty_graph,
            )
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("a|lib/a.g.dart"), "{message}");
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
        assert!(
            guard
                .validate_lease(
                    &builders,
                    2,
                    captured_at,
                    &[fresh_resolver],
                    &fresh_dep_graph,
                    &empty_graph,
                )
                .is_err()
        );

        // Cached resolver path via existing dep_graph fails even with an empty lease dep_graph.
        let mut cached_resolver = build_result("success");
        cached_resolver.resolver_entrypoints = vec!["c|lib/c.dart".into()];
        let existing_dep_graph = BTreeMap::from([
            ("c|lib/c.dart".into(), vec!["x|lib/x.dart".into()]),
            ("x|lib/x.dart".into(), vec!["a|lib/a.g.dart".into()]),
        ]);
        assert!(
            guard
                .validate_lease(
                    &builders,
                    2,
                    captured_at,
                    &[cached_resolver],
                    &empty_graph,
                    &existing_dep_graph,
                )
                .is_err()
        );

        // Glob matching producer 0's output fails.
        let mut glob_hit = build_result("success");
        glob_hit.glob_reads = vec![GlobRead {
            package: "a".into(),
            pattern: "lib/*.g.dart".into(),
        }];
        assert!(
            guard
                .validate_lease(
                    &builders,
                    2,
                    captured_at,
                    &[glob_hit],
                    &empty_graph,
                    &empty_graph,
                )
                .is_err()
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
                    &[later_read],
                    &empty_graph,
                    &empty_graph,
                )
                .is_ok()
        );
    }
}
