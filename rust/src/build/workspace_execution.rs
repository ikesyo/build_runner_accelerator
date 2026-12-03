//! Phase barriers with a dependency-ready workspace action queue.
use super::cutoff::{
    BoundaryCounts, BoundaryOutcome, DeferredAction, DeferredActions, boundary_outcome,
};
use super::dirty::DirtyPlan;
use super::execution::{ExecutionInputs, ExecutionResult, execution_order, require_settled};
use super::part_directive::{
    empty_build_result, part_directive_filter_disabled, part_directive_skips,
};
use super::planning::PlannedActions;
use super::results::{record_build_result, record_missing_primary_input};
use super::transaction::PendingTransaction;
use super::workspace_ready::ReadyApplications;
use crate::builder::{BuilderKind, ConfiguredBuilder};
use crate::frontend::worker_executable;
use crate::graph::GraphState;
use crate::metrics::{SchedulerMetrics, summary_enabled};
use crate::plan::BuildSpec;
use crate::worker::{
    BuildRequest, InputQueue, WorkerPool, WorkspaceBaseline, WorkspaceDispatch, WorkspaceLease,
    shared_analysis_cache_enabled,
};
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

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

fn execution_dependencies(builders: &[ConfiguredBuilder]) -> Vec<Vec<usize>> {
    let order = execution_order(builders);
    let mut dependencies = vec![Vec::new(); builders.len()];
    for (position, &index) in order.iter().enumerate() {
        dependencies[index] = order[..position]
            .iter()
            .copied()
            .filter(|&earlier| {
                same_phase(&builders[earlier], &builders[index])
                    && !independent(&builders[earlier], &builders[index])
            })
            .collect();
    }
    dependencies
}

fn execution_phases(builders: &[ConfiguredBuilder]) -> Vec<Vec<usize>> {
    let mut phases: Vec<Vec<usize>> = Vec::new();
    for index in execution_order(builders) {
        if let Some(phase) = phases.last_mut()
            && same_phase(&builders[phase[0]], &builders[index])
        {
            phase.push(index);
        } else {
            phases.push(vec![index]);
        }
    }
    phases
}

type BuilderSlot<'a> = (&'a str, &'a str, u32);

fn builder_slot(builder: &ConfiguredBuilder) -> BuilderSlot<'_> {
    (
        builder.target.as_str(),
        builder.definition.id.as_str(),
        builder.phase,
    )
}

fn spec_slot(spec: &BuildSpec) -> BuilderSlot<'_> {
    (
        spec.instance.target.as_str(),
        spec.instance.builder.id.as_str(),
        spec.instance.phase,
    )
}

struct PreparedApplication {
    specs: Vec<BuildSpec>,
    requests: Arc<Vec<BuildRequest>>,
    baseline: Option<Arc<WorkspaceBaseline>>,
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
    dispatch_metrics: &'a mut BTreeMap<String, usize>,
}

impl Schedule<'_> {
    fn prepare<'b>(
        &mut self,
        builder: &ConfiguredBuilder,
        dirty: &[&'b BuildSpec],
        pending: &[&'b DeferredAction],
    ) -> io::Result<PreparedApplication> {
        let mut activated = Vec::new();
        for &proof in pending {
            let outcome = boundary_outcome(proof, self.transaction);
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
            *self
                .dispatch_metrics
                .entry(builder.definition.id.clone())
                .or_default() += specs.len();
        }
        let requests = Arc::new(
            specs
                .iter()
                .map(|spec| BuildRequest {
                    part_phase_index: None,
                    builder: spec.instance.builder.id.clone(),
                    input: spec.input.clone(),
                    outputs: spec.outputs.clone(),
                    options: spec.instance.options.clone(),
                    phase: spec.instance.phase,
                    instance_key: spec.instance.instance_key.clone(),
                    is_root: spec.instance.is_root,
                    api_cutoff: spec.instance.api_cutoff,
                    post_process: spec.instance.builder.kind == BuilderKind::PostProcess,
                    triggers: spec.instance.builder.triggers.clone(),
                })
                .collect::<Vec<_>>(),
        );

        Ok(PreparedApplication {
            specs,
            requests,
            baseline: None,
        })
    }

    fn run(&mut self, dispatch: &WorkspaceDispatch) -> io::Result<SchedulerMetrics> {
        let builders = self.builders;
        let dependencies = execution_dependencies(builders);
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
        let phases = execution_phases(builders);
        let last_dirty_normal = if summary_enabled() {
            phases.iter().rposition(|phase| {
                phase.iter().any(|&index| {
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
        for (phase_index, phase) in phases.into_iter().enumerate() {
            let measure_idle = last_dirty_normal.is_some_and(|last| phase_index < last);
            let mut ready = ReadyApplications::new(&dependencies, &phase);
            let first = &builders[phase[0]];
            let hidden = self
                .plan
                .visibility
                .blocked_assets(first.phase, first.definition.kind, &BTreeSet::new())
                .into_iter()
                .collect::<BTreeSet<_>>();
            let mut baseline: Option<Arc<WorkspaceBaseline>> = None;
            let mut remaining = phase.len();
            while remaining > 0 {
                while let Some(index) = ready.newly_ready.pop_front() {
                    let builder = &builders[index];
                    let slot = builder_slot(builder);
                    let dirty = dirty_by_application
                        .get(&slot)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let pending = pending_by_application.remove(&slot);
                    let prepared =
                        self.prepare(builder, dirty, pending.as_deref().unwrap_or(&[]))?;
                    if prepared.requests.is_empty() {
                        remaining -= 1;
                        ready.finish(index);
                    } else {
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
                            if !baseline.as_ref().is_some_and(|baseline| {
                                baseline.matches(
                                    &self.transaction.overlay,
                                    &self.transaction.deleted_overlay,
                                    &self.transaction.deleted_notify,
                                    &hidden,
                                )
                            }) {
                                baseline = Some(WorkspaceBaseline::new(
                                    &self.transaction.overlay,
                                    &self.transaction.deleted_overlay,
                                    &self.transaction.deleted_notify,
                                    &self.plan.visibility,
                                    &hidden,
                                ));
                            }
                            prepared.baseline = baseline.clone();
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
                let wait = measure_idle.then(|| {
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
                self.state.resolver_dep_graph.extend(completed.dep_graph);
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
                    app.prepared = None;
                    remaining -= 1;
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
    let mut boundary_metrics = BTreeMap::<String, BoundaryCounts>::new();
    let mut dispatch_metrics = BTreeMap::<String, usize>::new();
    if metrics_enabled {
        for builder in other_dirty {
            boundary_metrics
                .entry(builder)
                .or_default()
                .record(BoundaryOutcome::RanOtherDirty);
        }
    }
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
    for (builder, counts) in &boundary_metrics {
        counts.print(builder);
    }
    for (builder, dispatched) in &dispatch_metrics {
        eprintln!(
            "Rust execution metrics: builder={builder} dispatched={dispatched} replay_dispatched=0",
        );
    }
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
    use crate::build::tests::configured_builder;
    use std::collections::BTreeSet;

    fn builder(package: &str, target_order: u32, phase: u32) -> ConfiguredBuilder {
        let mut builder =
            configured_builder("copy", &format!("{package}:{package}"), target_order, phase);
        builder.package = package.into();
        builder.target_dependencies = Some(BTreeSet::new());
        builder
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
            execution_dependencies(&builders),
            vec![vec![], vec![], vec![0], vec![]]
        );
        assert_eq!(execution_phases(&builders), vec![vec![0, 1, 2], vec![3]]);
        // C can run after A even while B is still active. Missing evidence
        // restores a predecessor rather than assuming independence.
        builders[1].target_dependencies = None;
        assert_eq!(execution_dependencies(&builders)[2], vec![0, 1]);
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
            execution_dependencies(&[left.clone(), right.clone()]),
            vec![vec![], vec![0]]
        );
        right.target_order = 1;
        right.package = "a".into();
        assert_eq!(
            execution_dependencies(&[left.clone(), right.clone()]),
            vec![vec![], vec![0]]
        );
        Arc::make_mut(&mut right.definition).kind = BuilderKind::PostProcess;
        assert_eq!(execution_phases(&[left, right]), vec![vec![0], vec![1]]);
    }
}
