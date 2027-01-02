mod action_prep;
mod commit;
mod cutoff;
mod dirty;
mod execution;
mod filtered;
mod part_directive;
mod planning;
mod prefilter;
pub(crate) mod recovery;
mod results;
pub(crate) mod shared_parts;
mod snapshot;
mod transaction;
mod trigger_preskip;
mod workspace_execution;
mod workspace_ready;

#[cfg(test)]
mod mbt_support;
#[cfg(test)]
mod recovery_mbt;
#[cfg(test)]
mod tests;

use crate::cli::Options;
use crate::frontend::{NativeFrontend, prepare_native_frontend};
use crate::graph::GraphState;
use crate::metrics::{
    FilesystemMetrics, graph_file_size, print_filesystem_metrics, print_graph_metrics,
    print_pool_metrics, print_scheduler_metrics, print_workspace_read_metrics, summary_enabled,
};
use crate::worker::WorkerPool;
use crate::workspace::Workspace;
use std::io;
use std::path::PathBuf;
use std::time::Instant;

pub(crate) fn graph_path(workspace: &Workspace) -> PathBuf {
    workspace
        .root
        .join(".dart_tool/build_runner_accelerator/graph-v3.bin")
}

/// One validated graph load shared by selection and execution.
pub(crate) struct LoadedGraph {
    pub state: GraphState,
    load_us: u128,
    load_bytes: u64,
}

impl LoadedGraph {
    pub fn resident(state: GraphState, path: &std::path::Path) -> Self {
        let _reuse = crate::wall::Span::new("graph_reuse");
        Self {
            state,
            load_us: 0,
            load_bytes: graph_file_size(path),
        }
    }

    pub fn load(workspace: &Workspace) -> io::Result<Self> {
        let _load = crate::wall::Span::new("graph_load");
        let started = Instant::now();
        let path = graph_path(workspace);
        let state = recovery::recover_and_load(&path)?;
        Ok(Self {
            state,
            load_us: started.elapsed().as_micros(),
            load_bytes: graph_file_size(&path),
        })
    }
}

/// Scoped to one selection attempt and its unchanged workspace/config/graph.
/// Watch revalidates the snapshot after subscribing and starting its workers.
pub(crate) struct Preflight {
    config_digest: String,
    snapshot: crate::snapshot::Snapshot,
    plan: planning::PlannedActions,
    packages: std::collections::BTreeSet<String>,
    filesystem_metrics: FilesystemMetrics,
    scan_policy: crate::snapshot::ScanPolicy,
}

impl Preflight {
    fn plan_if_unchanged(
        self,
        current: &crate::snapshot::Snapshot,
    ) -> Option<planning::PlannedActions> {
        (self.snapshot == *current).then_some(self.plan)
    }

    fn prepare<'a>(
        slot: &'a mut Option<Self>,
        workspace: &Workspace,
        config: &crate::builder::RustBuildConfig,
        state: &GraphState,
        api_cutoff: &std::collections::BTreeSet<String>,
    ) -> io::Result<&'a Self> {
        if slot.is_none() {
            let config_digest = crate::builder::config_digest(workspace, config)?;
            let packages = snapshot::scanned_packages(workspace, config);
            let mut filesystem_metrics = FilesystemMetrics::default();
            let scan_policy = crate::snapshot::ScanPolicy::new(workspace);
            let current = snapshot::scan_initial(
                workspace,
                state,
                config,
                &packages,
                &mut filesystem_metrics,
                &scan_policy,
            )?;
            let plan = planning::create(workspace, state, config, &current, api_cutoff)?;
            *slot = Some(Self {
                config_digest,
                snapshot: current,
                plan,
                packages,
                filesystem_metrics,
                scan_policy,
            });
        }
        Ok(slot.as_ref().unwrap())
    }
}

/// Prints the user-facing result line in the stock shape (elapsed time and
/// written output count) while keeping the existing completion markers as
/// prefixes, which the verification harness matches as substrings.
fn print_result_line(no_work: bool, written_outputs: usize, started: Instant) {
    let elapsed = started.elapsed().as_secs();
    let noun = if written_outputs == 1 {
        "output"
    } else {
        "outputs"
    };
    if no_work {
        println!("No work to do (Rust frontend) in {elapsed}s; wrote {written_outputs} {noun}.");
    } else {
        println!("Build completed (Rust frontend) in {elapsed}s; wrote {written_outputs} {noun}.");
    }
}

pub(crate) fn run(options: &Options) -> io::Result<()> {
    let started = Instant::now();
    let load = crate::wall::Span::new("workspace_load");
    let workspace = Workspace::load(options.root.clone())?;
    drop(load);
    if options.settings.only_check {
        recovery::require_clean_verification(&graph_path(&workspace))?;
    }
    let loaded_graph = LoadedGraph::load(&workspace)?;
    let selection = crate::wall::Span::new("manifest_select");
    let build_config = prepare_native_frontend(options, &workspace, &loaded_graph.state)?;
    drop(selection);
    run_with_config_session(
        options,
        None,
        workspace,
        build_config,
        loaded_graph,
        true,
        &crate::watch::WatchChanges::default(),
        started,
    )
    .map(|_| ())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Session entry point shared by one-shot and watch builds; the start instant is a session input like session_start and changed_paths"
)]
pub(crate) fn run_with_config_session(
    options: &Options,
    mut pool: Option<&mut WorkerPool>,
    workspace: Workspace,
    frontend: NativeFrontend,
    loaded_graph: LoadedGraph,
    session_start: bool,
    changed_paths: &crate::watch::WatchChanges,
    started: Instant,
) -> io::Result<Option<GraphState>> {
    // Watch already resolved the workspace and manifest to initialize or
    // reuse its worker pool. Keep that resolution alive for the build itself.
    let _wall = crate::wall::Session::new();
    let _build = crate::wall::Span::new("build_with_config");
    let _reads = crate::telemetry::WorkspaceReads::new(&workspace);
    // A preflight mark is scoped to the build that performed it. Clear
    // any mark a previous build left unconsumed (cutoff preflight
    // followed by no work or a failure) so it cannot leak that build's
    // guard/digests into this one.
    if let Some(pool) = pool.as_deref_mut() {
        pool.clear_preflight_initialization();
    }
    let NativeFrontend {
        config: build_config,
        preflight,
    } = frontend;
    let state_path = graph_path(&workspace);
    workspace.configure_sources(build_config.asset_sources.as_ref());
    let LoadedGraph {
        mut state,
        load_us: graph_load_us,
        load_bytes: graph_load_bytes,
    } = loaded_graph;
    let digest = crate::wall::Span::new("config_digest");
    let config_digest = crate::builder::config_digest(&workspace, &build_config)?;
    drop(digest);
    let preflight = preflight.filter(|preflight| preflight.config_digest == config_digest);
    let scanned_packages = preflight.as_ref().map_or_else(
        || snapshot::scanned_packages(&workspace, &build_config),
        |preflight| preflight.packages.clone(),
    );
    let scan = crate::wall::Span::new("initial_snapshot");
    let (mut current_snapshot, mut filesystem_metrics, reusable_plan, scan_policy) = match preflight
    {
        Some(preflight) if options.command != "watch" => (
            preflight.snapshot,
            preflight.filesystem_metrics,
            Some(preflight.plan),
            preflight.scan_policy,
        ),
        preflight => {
            let mut metrics = FilesystemMetrics::default();
            let scan_policy = crate::snapshot::ScanPolicy::new(&workspace);
            let current = snapshot::scan_initial(
                &workspace,
                &state,
                &build_config,
                &scanned_packages,
                &mut metrics,
                &scan_policy,
            )?;
            let plan = preflight.and_then(|preflight| preflight.plan_if_unchanged(&current));
            (current, metrics, plan, scan_policy)
        }
    };
    drop(scan);
    let settings = &options.settings;
    let has_shared_parts = build_config
        .builders
        .iter()
        .any(|builder| builder.definition.adds_to_library);
    if has_shared_parts && (!settings.build_filters.is_empty() || settings.keep_modified_outputs) {
        return Err(io::Error::other(
            "shared-part builders currently require an unfiltered build without --keep-modified-outputs",
        ));
    }
    let mut filters = settings.build_filters.clone();
    if !has_shared_parts
        && (settings.only_check || settings.keep_modified_outputs || state.retained_output_state)
        && filters.is_empty()
    {
        filters.push(crate::build_filter::BuildFilter::parse("asset:**/**")?);
    }
    let retained_outputs =
        if settings.keeps_modified_outputs() && state.is_compatible(&config_digest) {
            apply_retained_output_snapshots(&state, &mut current_snapshot)
        } else {
            std::collections::BTreeSet::new()
        };
    let mut retained_output_guard = !retained_outputs.is_empty();
    let planning_snapshot = if !filters.is_empty() {
        reclassify_watch_generated_sources(
            &workspace,
            &mut state,
            &build_config,
            &config_digest,
            &options.api_cutoff,
            session_start,
            &current_snapshot,
            changed_paths,
        )?
    } else {
        None
    };
    let plan = match reusable_plan.filter(|_| filters.is_empty()) {
        Some(plan) => plan,
        None => planning::create(
            &workspace,
            &state,
            &build_config,
            planning_snapshot.as_ref().unwrap_or(&current_snapshot),
            &options.api_cutoff,
        )?,
    };
    planning::report_metrics(&plan, &state, &build_config);
    if planning::report_plan_only(&workspace, &plan) {
        return Ok(None);
    }

    if !filters.is_empty() {
        filtered::run(
            options,
            pool,
            &workspace,
            &mut state,
            &build_config,
            &config_digest,
            &state_path,
            &scanned_packages,
            &plan,
            &filters,
            session_start,
            &current_snapshot,
            &changed_paths.paths,
            retained_output_guard,
            &scan_policy,
            started,
        )?;
        return Ok((!settings.only_check).then_some(state));
    }
    // The dirty context (snapshot comparison plus the reverse
    // resolver graph walk) is computed once and shared between the
    // cutoff preflight and dirty analysis.
    let dirty_context = {
        let _context_span = crate::wall::Span::new("dirty_context");
        state.dirty_context(&current_snapshot)
    };
    // ADR 0056 stage 4: when changed sources reach opted-in actions'
    // resolver observations, preflight their current fingerprints so
    // dirty analysis can waive actions whose effective signature is
    // unchanged. A pool started here is handed to execution below, so
    // the preflight worker stays on as a build worker.
    let cache_source_conflicts = {
        let _conflicts_span = crate::wall::Span::new("cache_source_conflicts");
        find_cache_source_conflicts(&workspace, &plan.specs)?
    };
    let cutoff_scope = cutoff::DeferralScope {
        builders: &build_config.builders,
        shared_libraries: Some(&plan.shared_libraries),
        conflicts: cache_source_conflicts
            .union(&retained_outputs)
            .cloned()
            .collect(),
        disabled: state.retained_output_state,
        ..Default::default()
    };
    let mut cached_asset_digests = None;
    let mut schedule_observation = None;
    let (cutoff_evidence, cutoff_pool) = prepare_cutoff(
        options,
        &workspace,
        &state,
        &build_config,
        &config_digest,
        &plan,
        &current_snapshot,
        &dirty_context,
        cutoff_scope,
        &retained_outputs,
        has_shared_parts,
        retained_output_guard,
        pool.as_deref_mut(),
        &mut cached_asset_digests,
        &mut schedule_observation,
        &scan_policy,
    )?;
    let mut cutoff_pool = cutoff_pool;
    let dirty = crate::wall::Span::new("dirty_check");
    let dirty_plan = dirty::analyze_with_policy(
        &workspace,
        &state,
        &build_config,
        &config_digest,
        &current_snapshot,
        &plan,
        &retained_outputs,
        &mut filesystem_metrics,
        cutoff_evidence.as_ref(),
        &dirty_context,
        schedule_observation.as_ref(),
        Some(&scan_policy),
    )?;
    drop(dirty);
    // Keep dirty analysis on the original graph. Persist verified baseline
    // edges with their fingerprints only through the successful build save.
    let learned_edges = cutoff_evidence
        .map(|evidence| {
            state.merge_api_fingerprints(evidence.learned);
            evidence.learned_edges
        })
        .unwrap_or_default();
    if settings.legacy_keep_modified_outputs && retained_output_guard {
        let dirty_keys: std::collections::BTreeSet<_> = dirty_plan
            .dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect();
        // Clear the guard only when each edited output has a changed primary
        // input. Broad resolver invalidation alone does not prove replacement
        // is valid: stock can skip that producer and retain its edited bytes.
        // Preserve the existing conservative API guard when any edit survives.
        retained_output_guard = retained_outputs.iter().any(|asset| {
            !state.actions.iter().any(|(key, action)| {
                dirty_keys.contains(key)
                    && action.outputs.contains(asset)
                    && snapshot_entry_changed(&state.assets, &current_snapshot, &action.input)
            })
        });
    }
    let no_work = !dirty_plan.has_work();
    if no_work
        && !state.config_digest.is_empty()
        && !state.was_filtered
        && cache_source_conflicts.is_empty()
    {
        if settings.only_check {
            print_result_line(true, 0, started);
            return Ok(Some(state));
        }
        state.resolver_dep_graph.extend(learned_edges);
        let graph_metrics = commit::save_no_work(
            &mut state,
            &state_path,
            &config_digest,
            current_snapshot,
            graph_load_bytes,
        )?;
        print_result_line(true, 0, started);
        if summary_enabled() {
            print_filesystem_metrics(&filesystem_metrics);
            print_graph_metrics(
                graph_load_us,
                graph_metrics.graph_save_us,
                graph_load_bytes,
                graph_metrics.graph_save_bytes,
                graph_metrics.graph_save_skipped,
            );
            print_workspace_read_metrics(workspace.read_metrics());
        }
        return Ok(Some(state));
    }

    let executing = crate::wall::Span::new("execution");
    let asset_digests = cached_asset_digests.unwrap_or_else(|| {
        crate::snapshot::asset_digests(&current_snapshot, plan.expected_outputs())
    });
    let execution_pool: Option<&mut WorkerPool> = match (pool, cutoff_pool.as_mut()) {
        (Some(existing), _) => Some(existing),
        (None, Some(started)) => Some(started),
        (None, None) => None,
    };
    let execution = execution::run(
        execution_pool,
        execution::ExecutionInputs {
            options,
            workspace: &workspace,
            state: &mut state,
            build_config: &build_config,
            config_digest: &config_digest,
            plan: &plan,
            dirty_plan,
            retained_output_guard,
            asset_digests,
        },
    )?;
    drop(executing);
    let execution::ExecutionResult {
        mut transaction,
        expected_outputs,
        pool_metrics,
        scheduler_metrics,
        part_filtered_actions,
        trigger_filtered_actions,
    } = execution;
    cutoff::merge_baseline_edges(&mut state, learned_edges, &transaction);
    if state.was_filtered {
        let _reconcile = crate::wall::Span::new("cache_reconcile");
        for (package, _) in workspace.packages() {
            for (asset, _) in workspace.list_cached_package_assets(package)? {
                if state.output_locations.get(&asset) != Some(&true) {
                    transaction
                        .pending_deletions
                        .push((crate::builder::BuildTo::Cache, asset));
                }
            }
        }
        state.was_filtered = false;
    }
    transaction.pending_deletions.extend(
        cache_source_conflicts
            .into_iter()
            .map(|asset| (crate::builder::BuildTo::Source, asset)),
    );
    let mut generated_assets = state.recorded_generated_assets();
    generated_assets.extend(state.watch_generated_sources.iter().cloned());
    generated_assets.extend(expected_outputs.iter().cloned());
    let committing = crate::wall::Span::new("commit");
    let graph_metrics = commit::commit(
        &mut state,
        commit::CommitInputs {
            only_check: settings.only_check,
            keep_modified_outputs: settings.legacy_keep_modified_outputs,
            explicit_keep_modified_outputs: settings.keep_modified_outputs,
            workspace: &workspace,
            state_path: &state_path,
            build_config: &build_config,
            config_digest,
            scanned_packages: &scanned_packages,
            expected_outputs,
            source_snapshot_evidence: Some((&current_snapshot, &generated_assets)),
            filtered_snapshot_evidence: None,
            scan_policy: Some(&scan_policy),
            transaction,
        },
    )?;
    drop(committing);
    filesystem_metrics.post_scan_us = graph_metrics.post_scan_us;
    filesystem_metrics.post_assets_us = graph_metrics.post_assets_us;

    if summary_enabled() {
        if let Some(metrics) = scheduler_metrics {
            print_scheduler_metrics(metrics);
        }
        if let Some(pool_metrics) = pool_metrics {
            print_pool_metrics(pool_metrics, crate::metrics::full_enabled());
        }
        print_filesystem_metrics(&filesystem_metrics);
        print_graph_metrics(
            graph_load_us,
            graph_metrics.graph_save_us,
            graph_load_bytes,
            graph_metrics.graph_save_bytes,
            graph_metrics.graph_save_skipped,
        );
        print_workspace_read_metrics(workspace.read_metrics());
        if part_filtered_actions > 0 {
            eprintln!("part_filtered={part_filtered_actions}");
        }
        if trigger_filtered_actions > 0 {
            eprintln!("trigger_filtered={trigger_filtered_actions}");
        }
    }
    print_result_line(no_work, graph_metrics.written_outputs, started);
    Ok(Some(state))
}

/// Guards and source classification depend only on logical content.
fn snapshot_entry_changed(
    previous: &crate::snapshot::Snapshot,
    current: &crate::snapshot::Snapshot,
    asset: &str,
) -> bool {
    previous.get(asset) != current.get(asset)
}

fn apply_retained_output_snapshots(
    state: &GraphState,
    current_snapshot: &mut crate::snapshot::Snapshot,
) -> std::collections::BTreeSet<String> {
    // Stock retains existing output bytes with their previous digest.
    // Missing outputs are NOT retained and must trigger their producer.
    let mut retained_outputs = std::collections::BTreeSet::new();
    for action in state.actions.values() {
        for output in &action.outputs {
            if let Some(current) = current_snapshot.get_mut(output)
                && current.exists
                && let Some(previous) = state.assets.get(output)
                && current != previous
            {
                if current.digest != previous.digest {
                    retained_outputs.insert(output.clone());
                }
                current.clone_from(previous);
                current.stamp = None;
            }
        }
    }
    retained_outputs
}

#[allow(clippy::too_many_arguments)]
fn reclassify_watch_generated_sources(
    workspace: &Workspace,
    state: &mut GraphState,
    build_config: &crate::builder::RustBuildConfig,
    config_digest: &str,
    api_cutoff: &std::collections::BTreeSet<String>,
    session_start: bool,
    current_snapshot: &crate::snapshot::Snapshot,
    changed_paths: &crate::watch::WatchChanges,
) -> io::Result<Option<crate::snapshot::Snapshot>> {
    if session_start || !state.is_compatible(config_digest) {
        state.watch_generated_sources.clear();
        return Ok(None);
    }
    let mut previous_sources = state.assets.clone();
    for asset in &state.watch_generated_sources {
        previous_sources.remove(asset);
    }
    let previous_declared = planning::create(
        workspace,
        state,
        build_config,
        &previous_sources,
        api_cutoff,
    )?
    .expected_outputs;
    state.watch_generated_sources.retain(|asset| {
        let path = workspace
            .path_for_asset(asset)
            .ok()
            .map(|path| crate::watch::normalized_watch_path(&path));
        if previous_declared.contains(asset) {
            !snapshot_entry_changed(&state.assets, current_snapshot, asset)
                && !path
                    .as_ref()
                    .is_some_and(|path| changed_paths.paths.contains(path))
        } else {
            // Stock ignores modifications/removals of unknown assets;
            // only an ADD can introduce a new plain source here.
            !path
                .as_ref()
                .is_some_and(|path| changed_paths.added_paths.contains(path))
        }
    });
    let mut sources = current_snapshot.clone();
    for asset in &state.watch_generated_sources {
        sources.remove(asset);
    }
    Ok(Some(sources))
}

fn find_cache_source_conflicts(
    workspace: &Workspace,
    specs: &[crate::plan::BuildSpec],
) -> io::Result<std::collections::BTreeSet<String>> {
    // Cache outputs own their package paths too. Verify deliberately leaves
    // conflicts there, so an ordinary build must stage their removal even
    // when every action is reusable. Do not delete until all actions succeed.
    let candidates: Vec<&String> = specs
        .iter()
        .filter(|spec| {
            spec.instance.builder.build_to == crate::builder::BuildTo::Cache
                && !spec.instance.builder.is_optional
        })
        .flat_map(|spec| spec.outputs.iter())
        .collect();
    let mut cache_source_conflicts = std::collections::BTreeSet::new();
    crate::snapshot::scan_items(
        candidates,
        crate::snapshot::scan_parallelism(),
        |output, _, _| workspace.asset_exists_at(output, crate::builder::BuildTo::Source),
        |output, exists| {
            if exists {
                cache_source_conflicts.insert(output.clone());
            }
        },
    )?;
    Ok(cache_source_conflicts)
}

/// ADR 0056 stage 4 preflight. When the build opted into API cutoff
/// and changed sources reach an opted-in action's resolver
/// observations, ensures a worker pool exists (starting one if the
/// caller did not supply a resident pool), asks it for the changed
/// units' current fingerprints and directive edges, and evaluates
/// which actions' effective signatures are unchanged. Returns the
/// evidence and the pool started here, if any, for execution to
/// reuse. Missing evidence simply leaves actions content-keyed;
/// only transport failures propagate.
#[allow(clippy::too_many_arguments)]
fn prepare_cutoff(
    options: &Options,
    workspace: &Workspace,
    state: &GraphState,
    build_config: &crate::builder::RustBuildConfig,
    config_digest: &str,
    plan: &planning::PlannedActions,
    current_snapshot: &crate::snapshot::Snapshot,
    context: &crate::graph::DirtyContext<'_>,
    scope: cutoff::DeferralScope<'_>,
    retained_outputs: &std::collections::BTreeSet<String>,
    has_shared_parts: bool,
    retained_output_guard: bool,
    pool: Option<&mut WorkerPool>,
    cached_asset_digests: &mut Option<std::collections::BTreeMap<String, String>>,
    schedule_observation: &mut Option<dirty::DigestObservation>,
    scan_policy: &crate::snapshot::ScanPolicy,
) -> io::Result<(Option<cutoff::CutoffEvidence>, Option<WorkerPool>)> {
    if options.api_cutoff.is_empty()
        || options.settings.only_check
        || !state.is_compatible(config_digest)
        || context.changed().is_empty()
    {
        return Ok((None, None));
    }
    // A build_runner 2.15.3 workspace can enter preflight with the legacy
    // guard enabled and clear it after dirty analysis when retained files will
    // be replaced, so the preflight handshake would disagree with execution.
    if retained_output_guard && !options.workspace_output_packages.is_empty() {
        return Ok((None, None));
    }
    let _preflight_span = crate::wall::Span::new("cutoff_preflight");
    let load_external_packages = || workspace.external_packages();
    let scope = cutoff::DeferralScope {
        external_packages: cutoff::ExternalPackages::Lazy(&load_external_packages),
        ..scope
    };
    let mut scratch = cutoff::AssessScratch::default();
    let mut diagnostics = cutoff::CutoffDiagnostics {
        enabled: crate::metrics::full_enabled(),
        ..Default::default()
    };
    let mut cycle_relevant = false;
    let assessment = cutoff::assess_scheduled(
        state,
        &plan.specs,
        context,
        current_snapshot,
        &scope,
        None,
        &mut scratch,
        &mut cycle_relevant,
        &mut diagnostics,
    );
    // When a classification turned on a consumption cycle, schedule
    // evidence can still prove the cycle's producers idle (ADR
    // 0056): recompute the assessment with a conservative schedule
    // upper bound. The bound is only derived for plans whose
    // execution the schedule models exactly (ordinary eager Normal
    // builders, no shared parts, no retained-output state), and
    // only when a cycle actually decided an outcome, so ordinary
    // builds pay nothing for it.
    let schedule_eligible = !has_shared_parts
        && !scope.disabled
        && !state.was_filtered
        && plan.specs.iter().all(|spec| {
            spec.instance.builder.kind == crate::builder::BuilderKind::Normal
                && !spec.instance.builder.is_optional
        });
    let assessment = if cycle_relevant && schedule_eligible {
        let (schedule, observation) = dirty::conservative_schedule(
            workspace,
            state,
            build_config,
            config_digest,
            current_snapshot,
            plan,
            retained_outputs,
            context,
            Some(scan_policy),
        )?;
        *schedule_observation = Some(observation);
        let mut rescue_diagnostics = cutoff::CutoffDiagnostics {
            enabled: diagnostics.enabled,
            ..Default::default()
        };
        let mut still_relevant = false;
        let rescued = cutoff::assess_scheduled(
            state,
            &plan.specs,
            context,
            current_snapshot,
            &scope,
            Some(&schedule),
            &mut scratch,
            &mut still_relevant,
            &mut rescue_diagnostics,
        );
        diagnostics = rescue_diagnostics;
        rescued
    } else {
        assessment
    };
    let Some(assessment) = assessment else {
        if diagnostics.enabled {
            diagnostics.print_assess();
            if diagnostics.preflight_skipped {
                diagnostics.print_evaluate();
            }
        }
        if let Some(notice) = diagnostics.blocked_notice() {
            eprintln!("{notice}");
        }
        return Ok((None, None));
    };
    if diagnostics.enabled {
        diagnostics.print_assess();
    }
    let pool_setup_span = crate::wall::Span::new("cutoff_pool_setup");
    let mut active_pool =
        execution::PoolHandle::start_or_reuse(pool, options, workspace, build_config)?;
    // Both pool paths get the per-build pool state execution would
    // set before initializing: a resident pool that has not executed
    // a build yet must not let the preflight initialization skip the
    // shared-parts capability check or answer from stale digests,
    // and execution may reuse this initialization as-is.
    let asset_digests = cached_asset_digests
        .get_or_insert_with(|| {
            crate::snapshot::asset_digests(current_snapshot, plan.expected_outputs())
        })
        .clone();
    execution::configure_and_initialize_pool(
        &mut active_pool,
        execution::PoolInit {
            workspace,
            package: &assessment.first_package,
            config_digest,
            phase_count: build_config.phase_count(),
            api_cutoff: &options.api_cutoff,
            retained_output_guard,
            native_overlay: has_shared_parts,
            asset_digests,
            reuse_preflight: false,
        },
    )?;
    drop(pool_setup_span);
    let results = {
        let _query_span = crate::wall::Span::new("cutoff_fingerprint_query");
        active_pool.api_fingerprint_query(workspace, &assessment.query, &plan.visibility)?
    };
    // The query is read-only: let execution reuse this initialization
    // when its signature matches instead of resetting the workers.
    active_pool.mark_preflight_initialization();
    let evidence = cutoff::evaluate(
        state,
        &assessment,
        &results,
        config_digest,
        &mut diagnostics,
    );
    if diagnostics.enabled {
        diagnostics.print_evaluate();
    }
    if let Some(notice) = diagnostics.blocked_notice() {
        eprintln!("{notice}");
    }
    Ok((Some(evidence), active_pool.into_owned()))
}

/// Old private state cannot supply output locations after a configuration change.
/// Removing previous declarations exceeds the supported source reclassification.
pub(crate) fn filtered_transition_reason(
    workspace: &Workspace,
    config: &crate::builder::RustBuildConfig,
    output_policy: bool,
    state: &GraphState,
    preflight: &mut Option<Preflight>,
    api_cutoff: &std::collections::BTreeSet<String>,
) -> io::Result<Option<&'static str>> {
    workspace.configure_sources(config.asset_sources.as_ref());
    if state.has_resolver_cycle() {
        return Ok(Some(
            "filtered incremental resolver cycles are outside the supported subset",
        ));
    }
    if state
        .actions
        .keys()
        .any(|key| !state.stock_input_order.contains_key(key))
    {
        return Ok(Some(
            "filtered legacy state lacks ordered stock input evidence",
        ));
    }
    if state.actions.values().any(|action| {
        !config
            .builders
            .iter()
            .any(|builder| builder.definition.id == action.builder)
    }) {
        return Ok(Some(
            "filtered configuration removed a previous builder application",
        ));
    }
    if state.actions.iter().any(|(key, action)| {
        action.glob_reads.iter().any(|glob| {
            !state.stock_glob_members.get(key).is_some_and(|globs| {
                globs.contains_key(&format!("{}|{}", glob.package, glob.pattern))
            })
        })
    }) {
        return Ok(Some(
            "filtered legacy state lacks per-action stock glob evidence",
        ));
    }
    let digest = crate::builder::config_digest(workspace, config)?;
    if output_policy && !state.config_digest.is_empty() && state.config_digest != digest {
        return Ok(Some(
            "output-policy configuration transitions are outside the supported subset",
        ));
    }
    if let Some(reason) =
        dependency_output_conflict_reason(workspace, config, state, preflight, api_cutoff)?
    {
        return Ok(Some(reason));
    }
    if state.config_digest.is_empty() || state.is_compatible(&digest) {
        return Ok(None);
    }
    if state
        .actions
        .values()
        .flat_map(|action| &action.outputs)
        .any(|output| !state.output_locations.contains_key(output))
    {
        return Ok(Some(
            "filtered configuration change requires previous output locations missing from legacy state",
        ));
    }
    let plan = &Preflight::prepare(preflight, workspace, config, state, api_cutoff)?.plan;
    let declared = plan.expected_outputs();
    if state
        .actions
        .values()
        .flat_map(|action| &action.outputs)
        .any(|output| !declared.contains(output))
    {
        return Ok(Some(
            "filtered configuration change removed previous output declarations",
        ));
    }
    if !state.output_locations.iter().any(|(asset, cache)| {
        let previous = if *cache {
            crate::builder::BuildTo::Cache
        } else {
            crate::builder::BuildTo::Source
        };
        plan.visibility.location(asset) != Some(previous)
    }) {
        return Ok(Some(
            "filtered configuration changes without a source/cache layout transition are outside the supported subset",
        ));
    }
    Ok(None)
}

pub(crate) fn dependency_output_conflict_reason(
    workspace: &Workspace,
    config: &crate::builder::RustBuildConfig,
    state: &GraphState,
    preflight: &mut Option<Preflight>,
    api_cutoff: &std::collections::BTreeSet<String>,
) -> io::Result<Option<&'static str>> {
    if config.builders.iter().any(|builder| !builder.is_root) {
        let plan = &Preflight::prepare(preflight, workspace, config, state, api_cutoff)?.plan;
        for spec in &plan.specs {
            if spec.instance.is_root {
                continue;
            }
            for output in &spec.outputs {
                if output
                    .split_once('|')
                    .is_some_and(|(package, _)| package != workspace.root_package)
                    && workspace.asset_exists_at(output, crate::builder::BuildTo::Source)?
                {
                    return Ok(Some(
                        "package-path output conflicts in dependencies are outside the supported subset",
                    ));
                }
            }
        }
    }
    Ok(None)
}
