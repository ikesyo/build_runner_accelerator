use crate::builder::{BuildTo, BuilderKind, ConfiguredBuilder, RustBuildConfig};
use crate::cli::Options;
use crate::frontend::worker_executable;
use crate::graph::GraphState;
use crate::plan::BuildSpec;
use crate::worker::{BuildRequest, LazyBuildState, PoolMetrics, WorkerPool};
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::{Deref, DerefMut};

use super::cutoff::{BoundaryCounts, BoundaryOutcome, DeferredAction};
use super::dirty::DirtyPlan;
use super::part_directive::{
    empty_build_result, part_directive_filter_disabled, part_directive_skips,
};
use super::planning::PlannedActions;
use super::results::{record_build_result, record_missing_primary_input};
use super::transaction::PendingTransaction;

/// Either a caller-supplied resident pool or a pool started for the current
/// operation. Dereferences to [`WorkerPool`] so callers use both uniformly.
pub(super) enum PoolHandle<'a> {
    Borrowed(&'a mut WorkerPool),
    Owned(Box<WorkerPool>),
}

impl Deref for PoolHandle<'_> {
    type Target = WorkerPool;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(pool) => pool,
            Self::Owned(pool) => pool,
        }
    }
}

impl DerefMut for PoolHandle<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Borrowed(pool) => pool,
            Self::Owned(pool) => pool,
        }
    }
}

impl<'a> PoolHandle<'a> {
    pub(super) fn start_or_reuse(
        pool: Option<&'a mut WorkerPool>,
        options: &Options,
        workspace: &Workspace,
        build_config: &RustBuildConfig,
    ) -> io::Result<Self> {
        match pool {
            Some(existing) => Ok(Self::Borrowed(existing)),
            None => {
                let dart_binary = options.dart_binary.as_deref().unwrap_or("dart");
                let worker_command = worker_executable(options, build_config)?;
                Ok(Self::Owned(Box::new(WorkerPool::start(
                    workspace,
                    dart_binary,
                    &worker_command,
                    options.jobs,
                    options.worker.is_none(),
                )?)))
            }
        }
    }

    pub(super) fn into_owned(self) -> Option<WorkerPool> {
        match self {
            Self::Borrowed(_) => None,
            Self::Owned(pool) => Some(*pool),
        }
    }
}

pub(super) struct PoolInit<'a> {
    pub(super) workspace: &'a Workspace,
    pub(super) package: &'a str,
    pub(super) config_digest: &'a str,
    pub(super) phase_count: usize,
    pub(super) requires_optional_builder: bool,
    pub(super) api_cutoff: &'a BTreeSet<String>,
    pub(super) retained_output_guard: bool,
    pub(super) native_overlay: bool,
    pub(super) asset_digests: BTreeMap<String, String>,
    pub(super) reuse_preflight: bool,
}

pub(super) fn configure_and_initialize_pool(
    pool: &mut WorkerPool,
    init: PoolInit<'_>,
) -> io::Result<()> {
    pool.set_retained_output_guard(init.retained_output_guard);
    pool.set_native_overlay(init.native_overlay);
    pool.set_asset_digests(init.asset_digests);
    if init.reuse_preflight
        && pool.take_preflight_initialization(
            init.workspace,
            init.package,
            init.config_digest,
            init.phase_count,
            init.requires_optional_builder,
            init.api_cutoff,
        )
    {
        return Ok(());
    }
    pool.initialize(
        init.workspace,
        init.package,
        init.config_digest,
        init.phase_count,
        init.requires_optional_builder,
        init.api_cutoff,
    )
}

pub(super) struct ExecutionInputs<'a> {
    pub(super) options: &'a Options,
    pub(super) workspace: &'a Workspace,
    /// Workers add resolver dependency edges here. Action and asset state
    /// stays staged until commit.
    pub(super) state: &'a mut GraphState,
    pub(super) build_config: &'a RustBuildConfig,
    pub(super) config_digest: &'a str,
    pub(super) plan: &'a PlannedActions,
    pub(super) dirty_plan: DirtyPlan,
    pub(super) retained_output_guard: bool,
    /// The build's `asset-digests-v1` map (ADR 0054), staged into the pool
    /// before workers are initialized.
    pub(super) asset_digests: std::collections::BTreeMap<String, String>,
}

const MAX_DIRECTIVE_REPLAYS: usize = 8;

pub(super) struct ExecutionResult {
    pub(super) transaction: PendingTransaction,
    pub(super) expected_outputs: BTreeSet<String>,
    pub(super) scheduler_metrics: Option<crate::metrics::SchedulerMetrics>,
    pub(super) pool_metrics: Option<PoolMetrics>,
    pub(super) part_filtered_actions: usize,
}

type BuilderSlot = (String, String, u32);

pub(super) fn boundary_outcome(
    proof: &DeferredAction,
    transaction: &PendingTransaction,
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

fn require_settled<K, V>(pending: &BTreeMap<K, V>) -> io::Result<()> {
    if pending.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(
            "unsettled API cutoff decisions; no outputs were published",
        ))
    }
}

pub(super) fn run(
    pool: Option<&mut WorkerPool>,
    inputs: ExecutionInputs<'_>,
) -> io::Result<ExecutionResult> {
    if !inputs.options.workspace_output_packages.is_empty() {
        require_settled(&inputs.dirty_plan.pending)?;
        return super::workspace_execution::run(inputs);
    }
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
    let DirtyPlan {
        dirty,
        pending,
        other_dirty,
        lazy_force_keys,
        deleted_actions,
    } = dirty_plan;
    let specs = &plan.specs;
    let has_shared_parts = !plan.shared_libraries.is_empty();
    let mut shared_libraries =
        super::shared_parts::SharedLibraryCoordinator::new(&plan.shared_libraries);
    let mut dirty_keys = dirty
        .iter()
        .map(|spec| spec.action_key())
        .collect::<BTreeSet<_>>();
    eprintln!("Rust frontend: {} build action(s)", dirty.len());
    let mut pool_metrics = None;
    let mut part_filtered_actions: usize = 0;
    let setup = crate::wall::Span::new("transaction_setup");
    let expected_outputs = plan.expected_outputs();
    let mut transaction = PendingTransaction::new(&dirty, state, deleted_actions);
    let lazy_specs_by_output = optional_specs_by_output(specs);
    let mut lazy_demand_possible = !lazy_force_keys.is_empty() && !lazy_specs_by_output.is_empty();
    // The optional-builder capability flag is part of the pool signature, so
    // derive it from the plan rather than the dirty set: an optional spec
    // leaving the dirty set must not restart the resident workers.
    let optional_builder_capability_required = !lazy_specs_by_output.is_empty();
    let mut lazy_state = LazyBuildState::new(lazy_force_keys);
    let mut pruned_optional = false;
    drop(setup);
    let first_package = dirty
        .first()
        .or_else(|| pending.values().next().map(|proof| &proof.spec))
        .map(|spec| spec.instance.package.clone());
    let metrics_enabled = crate::metrics::full_enabled();
    let mut boundary_metrics = BTreeMap::<String, BoundaryCounts>::new();
    let mut dispatch_metrics = BTreeMap::<String, (usize, usize)>::new();
    if metrics_enabled {
        for builder in other_dirty {
            boundary_metrics
                .entry(builder)
                .or_default()
                .record(BoundaryOutcome::RanOtherDirty);
        }
    }
    if let Some(first_package) = first_package {
        let mut pending_by_slot: BTreeMap<BuilderSlot, Vec<DeferredAction>> = BTreeMap::new();
        for proof in pending.into_values() {
            let instance = &proof.spec.instance;
            pending_by_slot
                .entry((
                    instance.target.clone(),
                    instance.builder.id.clone(),
                    instance.phase,
                ))
                .or_default()
                .push(proof);
        }
        let mut boundary_waived = BTreeSet::new();
        let prepare = crate::wall::Span::new("worker_prepare");
        let phase_count = build_config.phase_count();
        let mut active_pool = PoolHandle::start_or_reuse(pool, options, workspace, build_config)?;
        // Drop fingerprints a failed earlier call left on a resident
        // pool; they belong to a transaction that never committed. The
        // filtered path does the same before its first pool operation.
        drop(active_pool.take_api_fingerprints());
        // A preflight that already initialized the pool with this
        // exact signature (ADR 0056 stage 4) leaves the workers in
        // the just-initialized state execution needs; initializing
        // again would only reset them a second time.
        configure_and_initialize_pool(
            &mut active_pool,
            PoolInit {
                workspace,
                package: &first_package,
                config_digest,
                phase_count,
                requires_optional_builder: optional_builder_capability_required,
                api_cutoff: &options.api_cutoff,
                retained_output_guard,
                native_overlay: has_shared_parts,
                asset_digests,
                reuse_preflight: true,
            },
        )?;

        drop(prepare);

        // Outputs remain in the Rust overlay until the transaction commits.
        let mut resolver_needs_reset = false;
        // Source-tree and cache-tree deltas both ride the incremental reset:
        // the worker applies them to its Analyzer filesystem and read caches
        // without dropping the loaded library-cycle graph. A committed Dart
        // asset whose directive set changed is detected by the worker itself,
        // which clears the cached graph only then.
        let mut initialized_package = first_package;

        let mut replay = 0;
        loop {
            for configured_builder_index in execution_order(&build_config.builders) {
                let configured_builder = &build_config.builders[configured_builder_index];
                if has_shared_parts {
                    shared_libraries.refresh(
                        state,
                        &mut transaction,
                        configured_builder.phase.checked_sub(1),
                    );
                }
                resolver_needs_reset |= transaction.resolver.has_changes();
                let builder = configured_builder.definition.as_ref();
                if builder.kind == BuilderKind::PostProcess && !pruned_optional {
                    prune_undemanded_optional(
                        workspace,
                        state,
                        specs,
                        &lazy_state,
                        &mut transaction,
                    )?;
                    pruned_optional = true;
                }
                let _phase =
                    crate::wall::Span::new("phase").phase(configured_builder.phase, &builder.id);
                let select = crate::wall::Span::new("phase_select")
                    .phase(configured_builder.phase, &builder.id);
                if !pending_by_slot.is_empty()
                    && let Some(proofs) = pending_by_slot.remove(&(
                        configured_builder.target.clone(),
                        builder.id.clone(),
                        build_config.global_phase(configured_builder),
                    ))
                {
                    for proof in proofs {
                        let outcome = boundary_outcome(&proof, &transaction);
                        let key = proof.spec.action_key();
                        if outcome == BoundaryOutcome::WaivedIdentical {
                            boundary_waived.insert(key);
                        } else {
                            transaction.activate(state, &proof.spec);
                            dirty_keys.insert(key);
                        }
                        if metrics_enabled {
                            boundary_metrics
                                .entry(builder.id.clone())
                                .or_default()
                                .record(outcome);
                        }
                    }
                }
                let phase_specs = specs
                    .iter()
                    .filter(|spec| {
                        spec.instance.target == configured_builder.target
                            && spec.instance.builder.id == builder.id
                            && spec.instance.phase == build_config.global_phase(configured_builder)
                            && (dirty_keys.contains(&spec.action_key())
                                || (builder.kind == BuilderKind::PostProcess
                                    && lazy_specs_by_output
                                        .get(&spec.input)
                                        .is_some_and(|producer| lazy_state.has_built(producer))))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                let mut runnable_phase_specs = Vec::with_capacity(phase_specs.len());
                for spec in phase_specs {
                    if let Some((build_to, is_optional)) =
                        plan.generated_output_locations.get(&spec.input)
                    {
                        // Normal primary inputs demand their optional producer before
                        // checking existence. Post-process inputs never create demand.
                        if *is_optional && builder.kind == BuilderKind::Normal {
                            // Primary demand executes before the consumer request.
                            // Refresh the worker first, just as nested demand after
                            // the ordinary phase reset observes earlier outputs.
                            ensure_pool_ready_for_package(
                                &mut active_pool,
                                workspace,
                                &configured_builder.package,
                                &mut initialized_package,
                                config_digest,
                                phase_count,
                                optional_builder_capability_required,
                                &options.api_cutoff,
                                &mut transaction,
                                state,
                                &mut resolver_needs_reset,
                                true,
                            )?;
                            active_pool.materialize_optional_primary(
                                workspace,
                                &spec,
                                &mut transaction.overlay,
                                &mut transaction.deleted_overlay,
                                &plan.visibility,
                                &lazy_specs_by_output,
                                &mut lazy_state,
                            )?;
                            state
                                .resolver_dep_graph
                                .extend(active_pool.take_dep_graph());
                            state.merge_api_fingerprints(active_pool.take_api_fingerprints());
                            for lazy_result in lazy_state.take_results() {
                                record_build_result(
                                    workspace,
                                    state,
                                    &lazy_result.spec,
                                    lazy_result.result,
                                    &mut transaction,
                                )?;
                            }
                        }
                        let output_is_visible = !transaction.deleted_overlay.contains(&spec.input)
                            && (transaction.overlay.contains_key(&spec.input)
                                || workspace.asset_exists_at(&spec.input, *build_to)?);
                        if !output_is_visible {
                            record_missing_primary_input(
                                workspace,
                                state,
                                &spec,
                                &mut transaction,
                            )?;
                            continue;
                        }
                    }
                    runnable_phase_specs.push(spec);
                }
                if transaction.resolver.has_changes() {
                    resolver_needs_reset = true;
                }
                // A part-family builder provably emits nothing when its input
                // does not declare the generated file in a `part` directive, so
                // dispatching it to a worker only pays IPC, resolver setup, and
                // generator warmup to arrive at the same empty result. Skip those
                // actions here and record the empty result directly.
                let (skipped_specs, runnable_phase_specs): (Vec<BuildSpec>, Vec<BuildSpec>) =
                    if part_directive_filter_disabled() {
                        (Vec::new(), runnable_phase_specs)
                    } else {
                        runnable_phase_specs.into_iter().partition(|spec| {
                            part_directive_skips(workspace, &transaction.overlay, spec)
                        })
                    };
                part_filtered_actions += skipped_specs.len();
                for spec in skipped_specs {
                    record_build_result(
                        workspace,
                        state,
                        &spec,
                        empty_build_result(&spec),
                        &mut transaction,
                    )?;
                }
                drop(select);
                let assemble = crate::wall::Span::new("phase_requests")
                    .phase(configured_builder.phase, &builder.id);
                let part_phase_index = if builder.adds_to_library {
                    plan.shared_libraries
                        .phase_index(&configured_builder.package, configured_builder.phase)
                } else {
                    None
                };
                let requests = runnable_phase_specs
                    .iter()
                    .map(|spec| BuildRequest {
                        part_phase_index,
                        builder: spec.instance.builder.id.to_owned(),
                        input: spec.input.clone(),
                        outputs: spec
                            .outputs
                            .iter()
                            .filter(|asset| !super::shared_parts::owns_part(spec, asset))
                            .cloned()
                            .collect(),
                        options: spec.instance.options.clone(),
                        phase: spec.instance.phase,
                        instance_key: spec.instance.instance_key.clone(),
                        is_root: configured_builder.is_root,
                        api_cutoff: spec.instance.api_cutoff,
                        post_process: builder.kind == BuilderKind::PostProcess,
                        triggers: spec.instance.builder.triggers.clone(),
                    })
                    .collect::<Vec<_>>();
                drop(assemble);
                if requests.is_empty() {
                    continue;
                }
                let reset = crate::wall::Span::new("phase_reset")
                    .phase(configured_builder.phase, &builder.id);
                ensure_pool_ready_for_package(
                    &mut active_pool,
                    workspace,
                    &configured_builder.package,
                    &mut initialized_package,
                    config_digest,
                    phase_count,
                    optional_builder_capability_required,
                    &options.api_cutoff,
                    &mut transaction,
                    state,
                    &mut resolver_needs_reset,
                    false,
                )?;
                drop(reset);
                if metrics_enabled {
                    let counts = dispatch_metrics.entry(builder.id.clone()).or_default();
                    counts.0 += requests.len();
                    if replay > 0 {
                        counts.1 += requests.len();
                    }
                }
                let dispatch = crate::wall::Span::new("phase_dispatch")
                    .phase(configured_builder.phase, &builder.id);
                let results = if !lazy_demand_possible {
                    active_pool.build_parallel(
                        workspace,
                        &requests,
                        &transaction.overlay,
                        &transaction.deleted_overlay,
                        &plan.visibility,
                    )?
                } else {
                    active_pool.build_parallel_lazy(
                        workspace,
                        &requests,
                        &mut transaction.overlay,
                        &mut transaction.deleted_overlay,
                        &plan.visibility,
                        &lazy_specs_by_output,
                        &mut lazy_state,
                    )?
                };

                drop(dispatch);
                let merge = crate::wall::Span::new("dep_graph_merge")
                    .phase(configured_builder.phase, &builder.id);
                // Merge resolver dependency edges the workers reported with
                // these results so dirty checks can expand entrypoints through
                // them, like stock's previousLibraryCycleGraphLoader.
                state
                    .resolver_dep_graph
                    .extend(active_pool.take_dep_graph());
                state.merge_api_fingerprints(active_pool.take_api_fingerprints());

                drop(merge);
                let record = crate::wall::Span::new("results_record")
                    .phase(configured_builder.phase, &builder.id);
                let lazy_results = lazy_state.take_results();
                let lazy_source_output = lazy_results.iter().any(|lazy_result| {
                    lazy_result.spec.instance.builder.build_to == BuildTo::Source
                });
                for lazy_result in lazy_results {
                    record_build_result(
                        workspace,
                        state,
                        &lazy_result.spec,
                        lazy_result.result,
                        &mut transaction,
                    )?;
                }
                if lazy_source_output {
                    resolver_needs_reset = true;
                }

                for (spec, result) in runnable_phase_specs.into_iter().zip(results) {
                    record_build_result(workspace, state, &spec, result, &mut transaction)?;
                }

                drop(record);
                if transaction.resolver.has_changes() {
                    resolver_needs_reset = true;
                }

                if builder.kind == BuilderKind::Normal && builder.build_to == BuildTo::Source {
                    resolver_needs_reset = true;
                }
            }

            require_settled(&pending_by_slot)?;
            if !has_shared_parts {
                break;
            }
            let edited_libraries = shared_libraries.finish(workspace, state, &mut transaction)?;
            if edited_libraries.is_empty() {
                break;
            }
            replay += 1;
            if replay > MAX_DIRECTIVE_REPLAYS {
                return Err(io::Error::other(
                    "shared-part directive updates did not stabilize; no outputs were published",
                ));
            }
            let replay_plan = super::dirty::replay_after_source_edits(
                specs,
                state,
                &transaction.pending_actions,
                &edited_libraries,
                &boundary_waived,
            );
            if replay == 1 {
                for spec in replay_plan
                    .dirty
                    .iter()
                    .filter(|spec| boundary_waived.contains(&spec.action_key()))
                {
                    transaction.activate(state, spec);
                }
            }
            dirty_keys = replay_plan
                .dirty
                .iter()
                .map(|spec| spec.action_key())
                .collect();
            let forced_optional = replay_plan.lazy_force_keys;
            transaction.invalidate_optional_outputs(specs, &forced_optional);
            lazy_state.invalidate_optional(&forced_optional);
            lazy_demand_possible = !lazy_specs_by_output.is_empty();
            pruned_optional = false;
            resolver_needs_reset = true;
        }
        pool_metrics = Some(active_pool.metrics());
    }
    if !pruned_optional {
        prune_undemanded_optional(workspace, state, specs, &lazy_state, &mut transaction)?;
    }
    for (builder, counts) in &boundary_metrics {
        counts.print(builder);
    }
    for (builder, (dispatched, replay_dispatched)) in &dispatch_metrics {
        eprintln!(
            "Rust execution metrics: builder={builder} dispatched={dispatched} replay_dispatched={replay_dispatched}",
        );
    }
    Ok(ExecutionResult {
        transaction,
        expected_outputs,
        pool_metrics,
        scheduler_metrics: None,
        part_filtered_actions,
    })
}

#[allow(clippy::too_many_arguments)]
fn ensure_pool_ready_for_package(
    active_pool: &mut WorkerPool,
    workspace: &Workspace,
    package: &str,
    initialized_package: &mut String,
    config_digest: &str,
    phase_count: usize,
    optional_builder_capability_required: bool,
    api_cutoff: &BTreeSet<String>,
    transaction: &mut PendingTransaction,
    state: &mut GraphState,
    resolver_needs_reset: &mut bool,
    check_pending_changes: bool,
) -> io::Result<()> {
    if package != initialized_package.as_str() {
        active_pool.initialize(
            workspace,
            package,
            config_digest,
            phase_count,
            optional_builder_capability_required,
            api_cutoff,
        )?;
        *initialized_package = package.to_owned();
        transaction.resolver.clear();
        *resolver_needs_reset = false;
    } else if *resolver_needs_reset || (check_pending_changes && transaction.resolver.has_changes())
    {
        let reset_changed = transaction.resolver.changed_assets();
        let (updated, deleted, cache_updated, cache_deleted) = transaction.resolver.take_sets();
        active_pool.reset_resolver(
            &workspace.root,
            &transaction.overlay,
            updated,
            deleted,
            cache_updated,
            cache_deleted,
            true,
        )?;
        state.drop_api_fingerprints(&reset_changed);
        *resolver_needs_reset = false;
    }
    Ok(())
}

/// Invalidated optional results without normal demand cannot feed cleanup or
/// retain stale outputs. Keep them demandable in later transactions.
fn prune_undemanded_optional(
    workspace: &Workspace,
    state: &GraphState,
    specs: &[BuildSpec],
    lazy: &LazyBuildState,
    transaction: &mut PendingTransaction,
) -> io::Result<()> {
    for spec in specs {
        if spec.instance.builder.kind == BuilderKind::Normal
            && spec.instance.builder.is_optional
            && lazy.is_undemanded(spec)
        {
            record_missing_primary_input(workspace, state, spec, transaction)?;
        }
    }
    Ok(())
}

/// Every declared optional output points to the same immutable action handle.
pub(super) fn optional_specs_by_output(specs: &[BuildSpec]) -> BTreeMap<String, BuildSpec> {
    specs
        .iter()
        .filter(|spec| {
            spec.instance.builder.is_optional && spec.instance.builder.kind == BuilderKind::Normal
        })
        .flat_map(|spec| {
            spec.outputs
                .iter()
                .map(|output| (output.clone(), spec.clone()))
        })
        .collect()
}

/// Return the order in which configured builders may observe each other's
/// outputs. Manifest entries retain target-first ordering for stable planning,
/// but execution completes each normal phase before moving to the next target
/// so cross-target phase dependencies see fresh overlay outputs.
pub(super) fn execution_order(builders: &[ConfiguredBuilder]) -> Vec<usize> {
    let mut order = (0..builders.len()).collect::<Vec<_>>();
    order.sort_by(|left_index, right_index| {
        let left = &builders[*left_index];
        let right = &builders[*right_index];
        (left.definition.kind == BuilderKind::PostProcess)
            .cmp(&(right.definition.kind == BuilderKind::PostProcess))
            .then_with(|| left.phase.cmp(&right.phase))
            .then_with(|| left.target_order.cmp(&right.target_order))
            .then_with(|| left.target.cmp(&right.target))
            .then_with(|| left.definition.id.cmp(&right.definition.id))
            .then_with(|| left.package.cmp(&right.package))
    });
    order
}
