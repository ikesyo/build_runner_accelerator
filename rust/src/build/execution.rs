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

use super::action_prep::{
    apply_prefilter, ensure_generated_primary_visible, settle_deferred_actions,
};
use super::cutoff::{BoundaryCounts, BoundaryOutcome, DeferredAction};
use super::dirty::{DirtyPlan, ExistingOutputs};
use super::planning::PlannedActions;
use super::prefilter::Prefilters;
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

fn resolve_worker_launch<'a>(
    options: &'a Options,
    build_config: &RustBuildConfig,
) -> io::Result<(&'a str, String)> {
    let dart_binary = options.dart_binary.as_deref().unwrap_or("dart");
    let worker_command = worker_executable(options, build_config)?;
    Ok((dart_binary, worker_command))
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
                let (dart_binary, worker_command) = resolve_worker_launch(options, build_config)?;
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

    /// Borrows a preflight pool unchanged, updates `retained_output_guard` and
    /// `asset_digests` on a borrowed deferred/parked workspace pool, or creates
    /// a deferred pool configured with both. Preflight pools keep their
    /// existing configuration so workspace preflight handoff still matches.
    pub(super) fn start_deferred_or_reuse(
        pool: Option<&'a mut WorkerPool>,
        options: &Options,
        workspace: &Workspace,
        build_config: &RustBuildConfig,
        retained_output_guard: bool,
        asset_digests: BTreeMap<String, String>,
    ) -> io::Result<Self> {
        match pool {
            Some(existing) => {
                if !existing.has_preflight_initialization() {
                    // No current-build preflight handoff: ordinary
                    // initialized workers (stale preflight or failed
                    // preflight query) cannot seed workspace dispatch,
                    // so retire them and stage this build's guard and
                    // digests on the deferred/parked pool.
                    existing.discard_homogeneous_workers();
                    existing.set_retained_output_guard(retained_output_guard);
                    existing.set_asset_digests(asset_digests);
                }
                Ok(Self::Borrowed(existing))
            }
            None => {
                let (dart_binary, worker_command) = resolve_worker_launch(options, build_config)?;
                let mut deferred = WorkerPool::start_deferred(
                    workspace,
                    dart_binary,
                    &worker_command,
                    options.jobs,
                    options.worker.is_none(),
                )?;
                deferred.set_retained_output_guard(retained_output_guard);
                deferred.set_asset_digests(asset_digests);
                Ok(Self::Owned(Box::new(deferred)))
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

/// Drops resolver dependency and API fingerprint reports left on a resident
/// pool by an earlier call that did not commit.
pub(super) fn drain_stale_reports(pool: &mut WorkerPool) {
    drop(pool.take_dep_graph());
    drop(pool.take_api_fingerprints());
}

pub(super) struct FilteredPoolInit<'a> {
    pub(super) options: &'a Options,
    pub(super) workspace: &'a Workspace,
    pub(super) build_config: &'a RustBuildConfig,
    pub(super) config_digest: &'a str,
    pub(super) dirty_root_count: usize,
    pub(super) retained_output_guard: bool,
    pub(super) asset_digests: BTreeMap<String, String>,
    pub(super) overlay: &'a BTreeMap<String, std::sync::Arc<[u8]>>,
}

/// Starts or reuses a pool for filtered execution and runs its fixed setup
/// sequence: drain stale reports before any fallible capacity operation, expand
/// for `dirty_root_count`, stage guard and digests (without `native_overlay`),
/// initialize (without preflight reuse), and perform an unconditional full
/// resolver reset.
pub(super) fn initialize_filtered_pool<'a>(
    pool: Option<&'a mut WorkerPool>,
    init: FilteredPoolInit<'_>,
) -> io::Result<PoolHandle<'a>> {
    let mut active =
        PoolHandle::start_or_reuse(pool, init.options, init.workspace, init.build_config)?;
    // Resolver metadata from a failed earlier filtered cycle must not be
    // committed by a later successful build. Drain it before any operation
    // on the resident pool can fail.
    drain_stale_reports(&mut active);
    active.prepare_for_filtered_roots(init.workspace, init.dirty_root_count)?;
    active.set_retained_output_guard(init.retained_output_guard);
    active.set_asset_digests(init.asset_digests);
    active.initialize(
        init.workspace,
        &init.workspace.root_package,
        init.config_digest,
        init.build_config.phase_count(),
        &init.options.api_cutoff,
    )?;
    // A watch worker must not expose an overlay retained from the preceding
    // build, including files that were generated but are no longer demanded.
    active.reset_resolver(
        &init.workspace.root,
        init.overlay,
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        false,
    )?;
    Ok(active)
}

pub(super) struct PoolInit<'a> {
    pub(super) workspace: &'a Workspace,
    pub(super) package: &'a str,
    pub(super) config_digest: &'a str,
    pub(super) phase_count: usize,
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
    pub(super) trigger_filtered_actions: usize,
}

pub(super) type BuilderSlot<'a> = (&'a str, &'a str, u32);

pub(super) fn builder_slot(builder: &ConfiguredBuilder) -> BuilderSlot<'_> {
    (
        builder.target.as_str(),
        builder.definition.id.as_str(),
        builder.phase,
    )
}

pub(super) fn spec_slot(spec: &BuildSpec) -> BuilderSlot<'_> {
    (
        spec.instance.target.as_str(),
        spec.instance.builder.id.as_str(),
        spec.instance.phase,
    )
}

pub(super) fn init_boundary_metrics(
    metrics_enabled: bool,
    other_dirty: Vec<String>,
) -> BTreeMap<String, BoundaryCounts> {
    let mut boundary_metrics = BTreeMap::<String, BoundaryCounts>::new();
    if metrics_enabled {
        for builder in other_dirty {
            boundary_metrics
                .entry(builder)
                .or_default()
                .record(BoundaryOutcome::RanOtherDirty);
        }
    }
    boundary_metrics
}

pub(super) fn print_execution_metrics(
    boundary_metrics: &BTreeMap<String, BoundaryCounts>,
    dispatch_metrics: &BTreeMap<String, (usize, usize)>,
) {
    for (builder, counts) in boundary_metrics {
        counts.print(builder);
    }
    for (builder, (dispatched, replay_dispatched)) in dispatch_metrics {
        eprintln!(
            "Rust execution metrics: builder={builder} dispatched={dispatched} replay_dispatched={replay_dispatched}",
        );
    }
}

pub(super) fn require_settled<K, V>(pending: &BTreeMap<K, V>) -> io::Result<()> {
    if pending.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(
            "unsettled API cutoff decisions; no outputs were published",
        ))
    }
}

/// Learns API fingerprints for local source units that opted-in actions
/// reached through the resolver but no worker reported, typically because
/// an opted-out resolver-using action had already cached the unit with
/// learning disabled. Without this, the first body-only edit to such a
/// unit has no baseline evidence and every opted-in consumer re-runs.
/// Shared by ordinary and workspace execution; the pool answers the
/// query from an initialized worker or, after a workspace dispatch, from
/// a returned dispatch worker.
pub(super) fn backfill_source_fingerprints(
    options: &Options,
    workspace: &Workspace,
    state: &mut GraphState,
    plan: &PlannedActions,
    transaction: &PendingTransaction,
    expected_outputs: &BTreeSet<String>,
    pool: &mut WorkerPool,
) {
    if options.api_cutoff.is_empty() || options.settings.only_check {
        return;
    }
    let Some(digests) = pool.asset_digests() else {
        return;
    };
    let missing = {
        let _scan = crate::wall::Span::new("cutoff_backfill_scan");
        super::cutoff::missing_source_fingerprints(
            state,
            &plan.specs,
            transaction,
            expected_outputs,
            digests,
            || workspace.external_packages(),
        )
    };
    if missing.is_empty() {
        return;
    }
    let _backfill = crate::wall::Span::new("cutoff_fingerprint_backfill");
    // Fingerprints are optional evidence: a failed query leaves
    // them unbound for content-based invalidation instead of
    // failing a build whose actions already succeeded.
    if let Ok(results) = pool.api_fingerprint_query(workspace, &missing, &plan.visibility) {
        state.merge_api_fingerprints(super::cutoff::fingerprint_records_from_evidence(
            &missing, &results,
        ));
    }
}

pub(super) fn run(
    pool: Option<&mut WorkerPool>,
    inputs: ExecutionInputs<'_>,
) -> io::Result<ExecutionResult> {
    if !inputs.options.workspace_output_packages.is_empty() {
        return super::workspace_execution::run(pool, inputs);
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
        existing_outputs,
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
    let mut trigger_filtered_actions: usize = 0;
    let setup = crate::wall::Span::new("transaction_setup");
    let expected_outputs = plan.expected_outputs().clone();
    let mut transaction = PendingTransaction::new(&dirty, state, deleted_actions);
    let lazy_specs_by_output = optional_specs_by_output(specs);
    let mut lazy_demand_possible = !lazy_force_keys.is_empty() && !lazy_specs_by_output.is_empty();
    let mut lazy_state = LazyBuildState::new(lazy_force_keys);
    let mut pruned_optional = false;
    drop(setup);
    let first_package = dirty
        .first()
        .or_else(|| pending.values().next().map(|proof| &proof.spec))
        .map(|spec| spec.instance.package.clone());
    let metrics_enabled = crate::metrics::full_enabled();
    let mut boundary_metrics = init_boundary_metrics(metrics_enabled, other_dirty);
    let mut dispatch_metrics = BTreeMap::<String, (usize, usize)>::new();
    if let Some(first_package) = first_package {
        let mut pending_by_slot: BTreeMap<BuilderSlot<'_>, Vec<&DeferredAction>> = BTreeMap::new();
        for proof in pending.values() {
            pending_by_slot
                .entry(spec_slot(&proof.spec))
                .or_default()
                .push(proof);
        }
        let mut boundary_waived = BTreeSet::new();
        let prepare = crate::wall::Span::new("worker_prepare");
        let phase_count = build_config.phase_count();
        let mut active_pool = PoolHandle::start_or_reuse(pool, options, workspace, build_config)?;
        // Drop resolver reports a failed earlier call left on a resident
        // pool; they belong to a transaction that never committed. The
        // filtered path does the same before its first pool operation.
        drain_stale_reports(&mut active_pool);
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
            // The first wave runs every dirty producer. Deferred consumers
            // are leaves, so no second-wave result is needed for settlement.
            let mut dispatched_in_slot = false;
            for (configured_builder_index, settle) in execution_order(&build_config.builders)
                .into_iter()
                .flat_map(|index| [(index, false), (index, true)])
            {
                let configured_builder = &build_config.builders[configured_builder_index];
                let slot = builder_slot(configured_builder);
                let proofs = if settle {
                    let Some(proofs) = pending_by_slot.remove(&slot) else {
                        continue;
                    };
                    Some(proofs)
                } else {
                    dispatched_in_slot = false;
                    None
                };
                if has_shared_parts && !settle {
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
                        Some(&existing_outputs),
                        &mut transaction,
                    )?;
                    pruned_optional = true;
                }
                let _phase =
                    crate::wall::Span::new("phase").phase(configured_builder.phase, &builder.id);
                let select = crate::wall::Span::new("phase_select")
                    .phase(configured_builder.phase, &builder.id);
                let phase_specs = if let Some(proofs) = proofs {
                    settle_deferred_actions(
                        &proofs,
                        &builder.id,
                        state,
                        &mut transaction,
                        Some(&mut boundary_waived),
                        metrics_enabled.then_some(&mut boundary_metrics),
                    )
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()
                } else {
                    specs
                        .iter()
                        .filter(|spec| {
                            spec_slot(spec) == slot
                                && (dirty_keys.contains(&spec.action_key())
                                    || (builder.kind == BuilderKind::PostProcess
                                        && lazy_specs_by_output.get(&spec.input).is_some_and(
                                            |producer| lazy_state.has_built(producer),
                                        )))
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                };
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
                            if !dispatched_in_slot {
                                ensure_pool_ready_for_package(
                                    &mut active_pool,
                                    workspace,
                                    &configured_builder.package,
                                    &mut initialized_package,
                                    config_digest,
                                    phase_count,
                                    &options.api_cutoff,
                                    &mut transaction,
                                    state,
                                    &mut resolver_needs_reset,
                                    true,
                                )?;
                            }
                            active_pool.materialize_optional_primary(
                                workspace,
                                &spec,
                                &mut transaction.overlay,
                                &mut transaction.deleted_overlay,
                                &plan.visibility,
                                &lazy_specs_by_output,
                                &mut lazy_state,
                            )?;
                            transaction.merge_dep_graph(state, active_pool.take_dep_graph());
                            state.merge_api_fingerprints(active_pool.take_api_fingerprints());
                            for lazy_result in lazy_state.take_results() {
                                record_build_result(
                                    workspace,
                                    state,
                                    &lazy_result.spec,
                                    lazy_result.result,
                                    Some(&existing_outputs),
                                    &mut transaction,
                                )?;
                            }
                        }
                        if !ensure_generated_primary_visible(
                            workspace,
                            state,
                            &spec,
                            *build_to,
                            Some(&existing_outputs),
                            &mut transaction,
                        )? {
                            continue;
                        }
                    }
                    runnable_phase_specs.push(spec);
                }
                if transaction.resolver.has_changes() {
                    resolver_needs_reset = true;
                }
                let prefilters = Prefilters::from_env();
                let mut dispatch_specs = Vec::with_capacity(runnable_phase_specs.len());
                for spec in runnable_phase_specs {
                    if apply_prefilter(
                        &prefilters,
                        workspace,
                        state,
                        &spec,
                        Some(&existing_outputs),
                        &mut transaction,
                        &mut part_filtered_actions,
                        &mut trigger_filtered_actions,
                    )? {
                        dispatch_specs.push(spec);
                    }
                }
                let runnable_phase_specs = dispatch_specs;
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
                    .map(|spec| {
                        BuildRequest::from_spec(
                            spec,
                            part_phase_index,
                            spec.outputs
                                .iter()
                                .filter(|asset| !super::shared_parts::owns_part(spec, asset))
                                .cloned()
                                .collect(),
                        )
                    })
                    .collect::<Vec<_>>();
                drop(assemble);
                if requests.is_empty() {
                    continue;
                }
                let reset = crate::wall::Span::new("phase_reset")
                    .phase(configured_builder.phase, &builder.id);
                // Keep the same resolver view across waves. Deliver all
                // output deltas together at the next application boundary.
                if !dispatched_in_slot {
                    ensure_pool_ready_for_package(
                        &mut active_pool,
                        workspace,
                        &configured_builder.package,
                        &mut initialized_package,
                        config_digest,
                        phase_count,
                        &options.api_cutoff,
                        &mut transaction,
                        state,
                        &mut resolver_needs_reset,
                        false,
                    )?;
                }
                dispatched_in_slot = true;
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
                transaction.merge_dep_graph(state, active_pool.take_dep_graph());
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
                        Some(&existing_outputs),
                        &mut transaction,
                    )?;
                }
                if lazy_source_output {
                    resolver_needs_reset = true;
                }

                for (spec, result) in runnable_phase_specs.into_iter().zip(results) {
                    record_build_result(
                        workspace,
                        state,
                        &spec,
                        result,
                        Some(&existing_outputs),
                        &mut transaction,
                    )?;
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
    if !pruned_optional {
        prune_undemanded_optional(
            workspace,
            state,
            specs,
            &lazy_state,
            Some(&existing_outputs),
            &mut transaction,
        )?;
    }
    print_execution_metrics(&boundary_metrics, &dispatch_metrics);
    Ok(ExecutionResult {
        transaction,
        expected_outputs,
        pool_metrics,
        scheduler_metrics: None,
        part_filtered_actions,
        trigger_filtered_actions,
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
    api_cutoff: &BTreeSet<String>,
    transaction: &mut PendingTransaction,
    state: &mut GraphState,
    resolver_needs_reset: &mut bool,
    check_pending_changes: bool,
) -> io::Result<()> {
    if package != initialized_package.as_str() {
        active_pool.initialize(workspace, package, config_digest, phase_count, api_cutoff)?;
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
    existing_outputs: Option<&ExistingOutputs>,
    transaction: &mut PendingTransaction,
) -> io::Result<()> {
    for spec in specs {
        if spec.instance.builder.kind == BuilderKind::Normal
            && spec.instance.builder.is_optional
            && lazy.is_undemanded(spec)
        {
            record_missing_primary_input(workspace, state, spec, existing_outputs, transaction)?;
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
