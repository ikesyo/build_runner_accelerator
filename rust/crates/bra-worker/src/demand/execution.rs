use super::super::WorkerClient;
use super::super::asset_request::{AssetOp, AssetRequest};
use super::super::asset_rpc::{
    AssetRpcContext, FilteredAssetEvidence, collect_glob_members, validate_asset_request_context,
};
use super::super::client::{AssetRpcFrame, protocol_error};
use super::super::request::{BuildRequest, build_request_kind};
use super::coordinator::DemandClaim;
use super::state::{LazyBuildResult, LazyBuildState};
use crate::WorkerWorkspace;
use bra_core::glob::{asset_matches_glob, glob_candidates};
use bra_model::builder::{BuildTo, BuilderKind};
use bra_model::plan::BuildSpec;
use bra_model::protocol::{BuildResult, decode_build_result_frame};
use bra_model::validation::{
    ResultValidationError, validate_allowed_output, validate_deleted, validate_status,
};
use bra_model::visibility::AssetVisibility;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::time::Instant;

struct DemandCtx<'a> {
    workspace: &'a dyn WorkerWorkspace,
    overlay: &'a mut BTreeMap<String, Arc<[u8]>>,
    deleted_overlay: &'a mut BTreeSet<String>,
    visibility: &'a AssetVisibility,
    lazy_specs: &'a BTreeMap<String, BuildSpec>,
    lazy: &'a mut LazyBuildState,
}

impl DemandCtx<'_> {
    fn filtered_glob_members(
        &self,
        package: &str,
        pattern: &str,
        phase: u32,
        kind: BuilderKind,
    ) -> io::Result<Vec<String>> {
        let context = AssetRpcContext {
            workspace: self.workspace,
            overlay: self.overlay,
            deleted_overlay: self.deleted_overlay,
            visibility: self.visibility,
            phase,
            kind,
        };
        collect_glob_members(
            &context,
            package,
            pattern,
            |asset| self.lazy_specs.contains_key(asset),
            // Candidates from find_assets already passed source-policy
            // filtering, so only the resolved path is checked here.
            |asset| {
                if self.overlay.contains_key(asset) {
                    return Ok(true);
                }
                self.workspace.asset_exists_at(
                    asset,
                    self.visibility.location(asset).unwrap_or(BuildTo::Source),
                )
            },
        )
    }

    /// Returns `Ok(true)` if `spec.input` is a declared generated asset whose
    /// producer emitted nothing and `spec` has been recorded as skipped.
    fn skip_missing_primary(&mut self, spec: &BuildSpec, key: &str) -> io::Result<bool> {
        if self.lazy_specs.contains_key(&spec.input)
            && (self.deleted_overlay.contains(&spec.input)
                || (!self.overlay.contains_key(&spec.input)
                    && !self.workspace.asset_exists_at(
                        &spec.input,
                        self.visibility
                            .location(&spec.input)
                            .unwrap_or(spec.instance.builder.build_to),
                    )?))
        {
            let result = BuildResult::empty(spec);
            for output in &spec.outputs {
                self.deleted_overlay.insert(output.clone());
                self.overlay.remove(output);
            }
            self.lazy.built_keys.insert(key.to_owned());
            self.lazy
                .update_outputs(spec, self.overlay, self.deleted_overlay);
            self.lazy.results.push(LazyBuildResult {
                spec: Arc::clone(spec),
                result,
            });
            return Ok(true);
        }
        Ok(false)
    }

    fn producer_is_filtered_dirty(&self, asset: &str) -> bool {
        self.lazy_specs.get(asset).is_some_and(|producer| {
            self.lazy
                .filtered_state()
                .is_some_and(|filtered| filtered.dirty_keys.contains(&producer.action_key()))
        })
    }
}

enum FilteredExecution<'a> {
    Worker(&'a mut WorkerClient),
    Probe,
}

impl LazyBuildState {
    pub fn probe_filtered_roots(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        roots: &[String],
        overlay: &mut BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &mut BTreeSet<String>,
        visibility: &AssetVisibility,
        specs: &BTreeMap<String, BuildSpec>,
    ) -> io::Result<Vec<String>> {
        let mut dirty_roots = Vec::new();
        let mut execution = FilteredExecution::Probe;
        let mut ctx = DemandCtx {
            workspace,
            overlay,
            deleted_overlay,
            visibility,
            lazy_specs: specs,
            lazy: self,
        };
        for root in roots {
            ctx.lazy
                .filtered_mut()
                .expect("probe_filtered_roots requires filtered LazyBuildState")
                .probe_root_dirty = false;
            execution.ensure_optional_output(&mut ctx, root, u32::MAX, BuilderKind::Normal)?;
            if ctx
                .lazy
                .filtered_state()
                .expect("probe_filtered_roots requires filtered LazyBuildState")
                .probe_root_dirty
            {
                dirty_roots.push(root.clone());
            }
        }
        ctx.lazy
            .filtered_mut()
            .expect("probe_filtered_roots requires filtered LazyBuildState")
            .probe_root_dirty = false;
        Ok(dirty_roots)
    }
}

impl WorkerClient {
    /// Runs one action requested by a suspended asset RPC. The Dart worker
    /// receives this as a nested `build` message and returns before the
    /// original asset request is answered.
    fn build_lazy(
        &mut self,
        ctx: &mut DemandCtx<'_>,
        request: &BuildRequest,
    ) -> io::Result<BuildResult> {
        let started = Instant::now();
        let id = self.next_id();
        let _wall = self.wall_span("worker_build_lazy", Some(id));
        let metrics_before = self.metrics;
        let effective_deleted;
        let deleted = if ctx.lazy.is_filtered() {
            // Pending producers must still reach the demand RPC even if their
            // stale artifact is logically deleted. Keep phase blocking intact.
            effective_deleted = ctx
                .deleted_overlay
                .iter()
                .filter(|asset| {
                    !ctx.lazy_specs
                        .get(*asset)
                        .is_some_and(|spec| !ctx.lazy.built_keys.contains(&spec.action_key()))
                })
                .cloned()
                .collect();
            &effective_deleted
        } else {
            &*ctx.deleted_overlay
        };
        let blocked_assets = ctx.visibility.blocked_assets_cached(
            request.phase,
            build_request_kind(request),
            deleted,
        );
        self.send_serialized(&super::super::wire::build_wire(
            id,
            request,
            &blocked_assets,
        ))?;

        loop {
            match self.receive_asset_rpc_frame()? {
                AssetRpcFrame::AssetRequest(asset_request) => {
                    self.handle_lazy_asset_request(ctx, &asset_request, request, id)?
                }
                AssetRpcFrame::Json(response) => match response.get("type").and_then(Value::as_str)
                {
                    Some("build_result") => {
                        return Err(io::Error::other(
                            "worker sent JSON build result; binary capability is required",
                        ));
                    }
                    Some("error") => return Err(protocol_error("worker error", &response)),
                    _ => return Err(protocol_error("unexpected worker message", &response)),
                },
                AssetRpcFrame::Binary(frame) => {
                    if let Some(graph) = frame.metadata.get("dep_graph") {
                        let edges: BTreeMap<String, Vec<String>> =
                            serde_json::from_value(graph.clone()).map_err(io::Error::other)?;
                        self.dep_graph.extend(edges);
                    } else if ctx.lazy.is_filtered() {
                        return Err(io::Error::other(
                            "filtered demand requires single-result resolver dependency metadata",
                        ));
                    }
                    if let Some(fingerprints) = frame.metadata.get("api_fingerprints") {
                        let learned: BTreeMap<
                            String,
                            Option<bra_model::protocol::ApiFingerprintRecord>,
                        > = serde_json::from_value(fingerprints.clone())
                            .map_err(io::Error::other)?;
                        bra_model::protocol::merge_fingerprint_reports(
                            &mut self.api_fingerprints,
                            learned,
                        );
                    }
                    let result = decode_build_result_frame(frame)?;
                    if ctx.lazy.is_filtered() && result.stock_inputs.is_none() {
                        return Err(io::Error::other(
                            "filtered demand requires ordered stock inputs",
                        ));
                    }
                    if ctx.lazy.is_filtered() && result.stock_globs.is_none() {
                        return Err(io::Error::other(
                            "filtered demand requires stock glob results",
                        ));
                    }
                    self.record_json_build_result_size(&result)?;
                    if result.id != id {
                        return Err(io::Error::other("worker response id mismatch"));
                    }
                    self.metrics.build_us += started.elapsed().as_micros() as u64;
                    self.trace_metrics(&_wall, metrics_before);
                    return Ok(result);
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Public worker entry point passes workspace, visibility, and transaction state"
    )]
    pub(crate) fn build_batch_lazy(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        requests: &[BuildRequest],
        overlay: &mut BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &mut BTreeSet<String>,
        visibility: &AssetVisibility,
        lazy_specs: &BTreeMap<String, BuildSpec>,
        lazy: &mut LazyBuildState,
    ) -> io::Result<Vec<BuildResult>> {
        self.run_batch_rpc(
            "worker_batch_lazy",
            requests,
            visibility,
            deleted_overlay,
            |client, deleted_overlay, response, active_request, build_id| {
                let mut ctx = DemandCtx {
                    workspace,
                    overlay,
                    deleted_overlay,
                    visibility,
                    lazy_specs,
                    lazy,
                };
                client.handle_lazy_asset_request(&mut ctx, response, active_request, build_id)
            },
        )
    }

    fn handle_lazy_asset_request(
        &mut self,
        ctx: &mut DemandCtx<'_>,
        request: &AssetRequest,
        active_request: &BuildRequest,
        expected_build_id: u64,
    ) -> io::Result<()> {
        let _wall = self.wall_span("asset_rpc_lazy", None);
        validate_asset_request_context(request, active_request, expected_build_id)?;
        let phase = active_request.phase;
        let kind = build_request_kind(active_request);
        match request.operation() {
            AssetOp::ResolveAssets(_) => {
                // Speculative reads must not bypass demand-driven optional
                // builders or cache their previous on-disk outputs.
                return self.send_asset_error(
                    request,
                    &io::Error::other("dependency prefetch disabled during lazy builds"),
                );
            }
            AssetOp::ListVisibleAssets(_) => {
                // Demand-driven globs must trigger optional builders only for
                // matching patterns and see newly materialized outputs mid-phase.
                return self.send_asset_error(
                    request,
                    &io::Error::other("visible asset listing disabled during lazy builds"),
                );
            }
            AssetOp::Read(asset) | AssetOp::CanRead(asset) => {
                if let Some(asset) = asset
                    && let Err(error) = FilteredExecution::Worker(self)
                        .ensure_optional_output(ctx, asset, phase, kind)
                {
                    ctx.lazy.record_demand_failure(&error);
                    return self.send_asset_error(request, &error);
                }
            }
            AssetOp::FindAssets { package, pattern } => {
                let package = package.unwrap_or(ctx.workspace.root_package());
                let pattern = pattern.unwrap_or("**");
                let candidates = glob_candidates(ctx.lazy_specs, package, pattern)
                    .filter(|asset| asset_matches_glob(asset, package, pattern))
                    .cloned()
                    .collect::<Vec<_>>();
                for asset in candidates {
                    if !ctx.lazy.is_filtered()
                        && ctx
                            .visibility
                            .is_blocked(&asset, phase, kind, ctx.deleted_overlay)
                    {
                        continue;
                    }
                    // Filtered demand decides deletion visibility after checking
                    // whether this asset has an unbuilt replacement producer.
                    if let Err(error) = FilteredExecution::Worker(self)
                        .ensure_optional_output(ctx, &asset, phase, kind)
                    {
                        ctx.lazy.record_demand_failure(&error);
                        return self.send_asset_error(request, &error);
                    }
                }
                if ctx.lazy.is_filtered() {
                    let started = Instant::now();
                    let assets = ctx.filtered_glob_members(package, pattern, phase, kind)?;
                    self.metrics.find_assets_requests += 1;
                    self.metrics.asset_requests += 1;
                    self.metrics.find_assets_results += assets.len() as u64;
                    let result = self.send(&json!({
                        "v": 1,
                        "type": "asset_response",
                        "id": request.filtered_glob_response_id(),
                        "ok": true,
                        "assets": assets,
                    }));
                    self.metrics.asset_rpc_us += started.elapsed().as_micros() as u64;
                    return result;
                }
            }
            AssetOp::Unknown(_) => {}
        }
        let context = AssetRpcContext::for_request(
            ctx.workspace,
            ctx.overlay,
            ctx.deleted_overlay,
            ctx.visibility,
            active_request,
        );
        self.handle_asset_request(
            &context,
            request,
            active_request,
            expected_build_id,
            Some(FilteredAssetEvidence {
                lazy: ctx.lazy,
                lazy_specs: ctx.lazy_specs,
            }),
        )
    }

    fn send_asset_error(&mut self, request: &AssetRequest, error: &io::Error) -> io::Result<()> {
        let id = request
            .id
            .ok_or_else(|| io::Error::other("asset request has no id"))?;
        self.send(&json!({
            "v": 1,
            "type": "asset_response",
            "id": id,
            "ok": false,
            "error": error.to_string(),
        }))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Public worker entry point passes workspace, visibility, and transaction state"
    )]
    pub(crate) fn ensure_optional_output(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        asset: &str,
        overlay: &mut BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &mut BTreeSet<String>,
        visibility: &AssetVisibility,
        phase: u32,
        kind: BuilderKind,
        lazy_specs: &BTreeMap<String, BuildSpec>,
        lazy: &mut LazyBuildState,
    ) -> io::Result<()> {
        let mut ctx = DemandCtx {
            workspace,
            overlay,
            deleted_overlay,
            visibility,
            lazy_specs,
            lazy,
        };
        FilteredExecution::Worker(self).ensure_optional_output(&mut ctx, asset, phase, kind)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Pure demand eligibility helper takes explicit read-only slices for unit tests"
)]
fn resolve_demand_target(
    asset: &str,
    overlay: &BTreeMap<String, Arc<[u8]>>,
    deleted_overlay: &BTreeSet<String>,
    visibility: &AssetVisibility,
    phase: u32,
    kind: BuilderKind,
    lazy_specs: &BTreeMap<String, BuildSpec>,
    lazy: &LazyBuildState,
) -> Option<(BuildSpec, String)> {
    if overlay.contains_key(asset) {
        return None;
    }
    let spec = lazy_specs
        .get(asset)
        .filter(|spec| spec.instance.builder.kind == BuilderKind::Normal)?;
    let key = spec.action_key();
    if lazy.built_keys.contains(&key) || (!lazy.is_filtered() && !lazy.force_keys.contains(&key)) {
        return None;
    }
    // An obsolete action's deletion must not block its replacement producer.
    // Phase visibility still applies; completed missing outputs were already
    // rejected above via `built_keys` and remain blocked by `deleted_overlay`.
    let empty_deleted = BTreeSet::new();
    let deleted = if lazy.is_filtered() {
        &empty_deleted
    } else {
        deleted_overlay
    };
    if visibility.is_blocked(asset, phase, kind, deleted) {
        return None;
    }
    Some((spec.clone(), key))
}

impl FilteredExecution<'_> {
    fn ensure_optional_output(
        &mut self,
        ctx: &mut DemandCtx<'_>,
        asset: &str,
        phase: u32,
        kind: BuilderKind,
    ) -> io::Result<()> {
        let Some((spec, key)) = resolve_demand_target(
            asset,
            ctx.overlay,
            ctx.deleted_overlay,
            ctx.visibility,
            phase,
            kind,
            ctx.lazy_specs,
            ctx.lazy,
        ) else {
            return Ok(());
        };
        let coordinator = match self {
            Self::Worker(_) => ctx.lazy.coordinator(),
            Self::Probe => None,
        };
        let mut owner = if let Some(coordinator) = coordinator {
            if ctx.lazy.building_keys.contains(&key) {
                return Err(io::Error::other(format!(
                    "filtered dependency cycle while reading {asset}"
                )));
            }
            if let Some(error) = coordinator.failure() {
                return Err(io::Error::other(error));
            }
            ctx.lazy.demanded_keys.insert(key.clone());
            let parent = ctx.lazy.building_stack.last().map(String::as_str);
            let worker = ctx
                .lazy
                .filtered_state()
                .and_then(|filtered| filtered.worker.as_ref())
                .expect("coordinated demand requires filtered worker context")
                .worker;
            let claim = match coordinator.claim(&key, parent, worker) {
                Ok(claim) => claim,
                Err(error) => {
                    ctx.lazy.record_demand_failure(&error);
                    return Err(error);
                }
            };
            match claim {
                DemandClaim::Complete(publication) => {
                    ctx.lazy.apply_publication(
                        &spec,
                        &publication,
                        ctx.overlay,
                        ctx.deleted_overlay,
                    );
                    return Ok(());
                }
                DemandClaim::Owner(owner) => Some(owner),
            }
        } else {
            if ctx.lazy.building_keys.contains(&key) {
                return Err(io::Error::other(format!(
                    "optional builder dependency cycle while reading {asset}"
                )));
            }
            ctx.lazy.demanded_keys.insert(key.clone());
            None
        };

        let coordinated = owner.is_some();
        ctx.lazy.building_keys.insert(key.clone());
        ctx.lazy.building_stack.push(key.clone());
        let result = self.ensure_optional_output_body(ctx, spec.clone(), key.clone());
        ctx.lazy.building_stack.pop();
        ctx.lazy.building_keys.remove(&key);
        if !coordinated {
            return result;
        }
        match result {
            Ok(()) => {
                ctx.lazy
                    .complete_action(&spec, &mut owner, ctx.overlay, ctx.deleted_overlay);
                Ok(())
            }
            Err(error) => {
                if let Some(owner) = owner.as_mut() {
                    owner.fail(error.to_string());
                }
                ctx.lazy.record_demand_failure(&error);
                Err(error)
            }
        }
    }

    fn ensure_optional_output_body(
        &mut self,
        ctx: &mut DemandCtx<'_>,
        spec: BuildSpec,
        key: String,
    ) -> io::Result<()> {
        let is_filtered = ctx.lazy.is_filtered();
        if is_filtered || ctx.lazy_specs.contains_key(&spec.input) {
            // Compute a generated primary input before checking reuse or
            // skipping an absent input.
            self.ensure_optional_output(
                ctx,
                &spec.input,
                spec.instance.phase,
                BuilderKind::Normal,
            )?;
            if is_filtered && ctx.producer_is_filtered_dirty(&spec.input) {
                // A probe cannot know whether a dirty generated primary will
                // exist until its producer executes.
                ctx.lazy.mark_filtered_dirty(&spec);
                return Ok(());
            }
            if ctx.skip_missing_primary(&spec, &key)? {
                return Ok(());
            }
            if is_filtered && self.check_filtered_reuse(ctx, &spec, &key)? {
                return Ok(());
            }
        }

        if matches!(self, FilteredExecution::Probe) {
            ctx.lazy.mark_filtered_dirty(&spec);
            return Ok(());
        }

        self.run_and_validate_lazy_action(ctx, spec, key)
    }

    fn check_filtered_reuse(
        &mut self,
        ctx: &mut DemandCtx<'_>,
        spec: &BuildSpec,
        key: &str,
    ) -> io::Result<bool> {
        let (previous, mut needs_build, keep_modified_outputs) = {
            let filtered = ctx
                .lazy
                .filtered_state()
                .expect("filtered reuse check requires filtered LazyBuildState");
            let previous = filtered.previous.actions.get(key).cloned();
            let mut needs_build = !filtered.compatible
                || previous.as_ref().is_none_or(|action| {
                    matches!(
                        action.status.as_str(),
                        "skipped_missing_input" | "undemanded"
                    )
                });
            if let Some(producer) = ctx.lazy_specs.get(&spec.input) {
                let previously_output = filtered
                    .previous
                    .actions
                    .get(&producer.action_key())
                    .is_some_and(|action| action.outputs.contains(&spec.input));
                let primary_exists = filtered
                    .snapshot_delta
                    .get(&spec.input)
                    .or_else(|| filtered.snapshot.get(&spec.input))
                    .is_some_and(|snapshot| snapshot.exists);
                if !previously_output && primary_exists {
                    needs_build = true;
                }
            }
            (previous, needs_build, filtered.keep_modified_outputs)
        };
        if let Some(previous) = &previous {
            for output in &previous.outputs {
                let output_path = match spec.instance.builder.build_to {
                    BuildTo::Cache => ctx.workspace.cache_path_for_asset(output)?,
                    BuildTo::Source => ctx.workspace.path_for_asset(output)?,
                };
                let current = bra_core::digest::output_digest(&output_path)?;
                if current.is_none()
                    || (!keep_modified_outputs
                        && previous.output_digests.get(output) != current.as_ref())
                {
                    needs_build = true;
                }
            }
            if !needs_build {
                // Like stock _computeStepAction, inspect old dependencies only
                // until a change requires running the step.
                let dependencies = ctx
                    .lazy
                    .filtered_state()
                    .and_then(|filtered| filtered.previous.stock_input_order.get(key))
                    .ok_or_else(|| io::Error::other("ordered stock inputs are unavailable"))?
                    .clone();
                for dependency in dependencies {
                    self.ensure_optional_output(
                        ctx,
                        &dependency,
                        spec.instance.phase,
                        BuilderKind::Normal,
                    )?;
                    if ctx.lazy.asset_changed(&dependency) {
                        needs_build = true;
                        break;
                    }
                }
            }
            if !needs_build {
                for glob in &previous.glob_reads {
                    let candidates: Vec<String> = ctx
                        .lazy_specs
                        .keys()
                        .filter(|asset| asset_matches_glob(asset, &glob.package, &glob.pattern))
                        .cloned()
                        .collect();
                    for asset in candidates {
                        self.ensure_optional_output(
                            ctx,
                            &asset,
                            spec.instance.phase,
                            BuilderKind::Normal,
                        )?;
                        if matches!(self, FilteredExecution::Probe)
                            && ctx.producer_is_filtered_dirty(&asset)
                        {
                            needs_build = true;
                            break;
                        }
                    }
                    if needs_build {
                        break;
                    }
                    let matched = ctx.filtered_glob_members(
                        &glob.package,
                        &glob.pattern,
                        spec.instance.phase,
                        BuilderKind::Normal,
                    )?;
                    let glob_key = format!("{}|{}", glob.package, glob.pattern);
                    let old = ctx
                        .lazy
                        .filtered_state()
                        .and_then(|filtered| filtered.previous.stock_glob_members.get(key))
                        .and_then(|globs| globs.get(&glob_key))
                        .ok_or_else(|| {
                            io::Error::other("per-action stock glob evidence is unavailable")
                        })?;
                    if old != &matched {
                        needs_build = true;
                        break;
                    }
                }
            }
            if !needs_build {
                // Stock evaluates resolver graphs after inputs and globs.
                // Evaluate children before parents and accumulate changes
                // across the full previously resolved acyclic graph.
                for entrypoint in &previous.resolver_entrypoints {
                    let mut seen = BTreeSet::new();
                    let mut stack = vec![(entrypoint.clone(), false)];
                    let mut changed = false;
                    while let Some((dependency, expanded)) = stack.pop() {
                        if !expanded {
                            if !seen.insert(dependency.clone()) {
                                continue;
                            }
                            stack.push((dependency.clone(), true));
                            if let Some(edges) = ctx.lazy.filtered_state().and_then(|filtered| {
                                filtered.previous.resolver_dep_graph.get(&dependency)
                            }) {
                                stack
                                    .extend(edges.iter().rev().map(|asset| (asset.clone(), false)));
                            }
                            continue;
                        }
                        self.ensure_optional_output(
                            ctx,
                            &dependency,
                            spec.instance.phase,
                            BuilderKind::Normal,
                        )?;
                        changed |= ctx.lazy.asset_changed(&dependency);
                    }
                    if changed {
                        needs_build = true;
                        break;
                    }
                }
            }
        }
        if !needs_build {
            // A reused producer still determines which declared siblings exist.
            if let Some(previous) = &previous {
                for output in &spec.outputs {
                    if !previous.outputs.contains(output) {
                        ctx.deleted_overlay.insert(output.clone());
                        ctx.overlay.remove(output);
                    }
                }
                ctx.lazy
                    .update_outputs(spec, ctx.overlay, ctx.deleted_overlay);
            }
            ctx.lazy.built_keys.insert(key.to_owned());
            return Ok(true);
        }
        Ok(false)
    }

    fn run_and_validate_lazy_action(
        &mut self,
        ctx: &mut DemandCtx<'_>,
        spec: BuildSpec,
        key: String,
    ) -> io::Result<()> {
        for output in &spec.outputs {
            ctx.deleted_overlay.insert(output.clone());
            ctx.overlay.remove(output);
        }
        let mut request = BuildRequest::from_spec(&spec, None, spec.outputs.clone());
        request.post_process = false;
        let result = match self {
            Self::Worker(worker) => worker.build_lazy(ctx, &request)?,
            Self::Probe => return Err(io::Error::other("filtered probe cannot execute a builder")),
        };
        record_lazy_build_result(
            ctx.overlay,
            ctx.deleted_overlay,
            ctx.lazy,
            spec,
            key,
            result,
        )
    }
}

fn format_demand_validation_error(error: ResultValidationError) -> io::Error {
    // Demand wording differs from the recording path only for the default
    // failure message and the unexpected-output prefix.
    let message = match error {
        ResultValidationError::FailedStatus { worker_error: None } => {
            "Optional builder failed".to_owned()
        }
        ResultValidationError::UnexpectedOutput { builder_id, asset } => {
            format!("unexpected output from optional builder {builder_id}: {asset}")
        }
        other => other.to_string(),
    };
    io::Error::other(message)
}

fn record_lazy_build_result(
    overlay: &mut BTreeMap<String, Arc<[u8]>>,
    deleted_overlay: &mut BTreeSet<String>,
    lazy: &mut LazyBuildState,
    spec: BuildSpec,
    key: String,
    result: BuildResult,
) -> io::Result<()> {
    // Demand targets are Normal-only (resolve_demand_target filters by kind);
    // the shared predicates' non-Normal branches rely on that.
    debug_assert_eq!(spec.instance.builder.kind, BuilderKind::Normal);
    validate_status(&spec, &result).map_err(format_demand_validation_error)?;
    validate_deleted(&spec, &result).map_err(format_demand_validation_error)?;
    let allowed = spec
        .outputs
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    for generated in &result.outputs {
        validate_allowed_output(&spec, &allowed, &generated.asset)
            .map_err(format_demand_validation_error)?;
        overlay.insert(generated.asset.clone(), Arc::clone(&generated.bytes));
        deleted_overlay.remove(&generated.asset);
    }
    let actual_outputs = result
        .outputs
        .iter()
        .map(|output| output.asset.as_str())
        .collect::<BTreeSet<_>>();
    for expected in &spec.outputs {
        if !actual_outputs.contains(expected.as_str()) {
            deleted_overlay.insert(expected.clone());
            overlay.remove(expected);
        }
    }
    lazy.built_keys.insert(key);
    lazy.update_outputs(&spec, overlay, deleted_overlay);
    lazy.results.push(LazyBuildResult { spec, result });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bra_model::builder::{
        BuildTo, BuilderDefinition, BuilderExtension, BuilderKind, InputMatch, RustBuildConfig,
    };
    use bra_model::graph::GraphState;
    use bra_model::plan::{BuildAction, BuilderInstance};

    fn test_spec(id: &str, kind: BuilderKind, phase: u32, output: &str) -> BuildSpec {
        Arc::new(BuildAction {
            instance: Arc::new(BuilderInstance {
                builder: Arc::new(BuilderDefinition {
                    adds_to_library: false,
                    id: id.to_owned(),
                    kind,
                    extensions: vec![BuilderExtension {
                        input_suffix: ".txt".to_owned(),
                        input_match: InputMatch::Suffix,
                        input_is_anchored: false,
                        output_suffixes: vec![".out".to_owned()],
                    }],
                    post_process_input_extensions: Vec::new(),
                    build_to: BuildTo::Cache,
                    phase,
                    is_optional: true,
                    output_is_optional: false,
                    required_input_suffixes: Vec::new(),
                    excluded_input_suffixes: Vec::new(),
                    applies_builder: None,
                    triggers: Vec::new(),
                }),
                target: "app:app".to_owned(),
                package: "app".to_owned(),
                is_root: true,
                phase,
                instance_key: id.to_owned(),
                options: serde_json::Map::new(),
                part_directive_suffix: None,
                api_cutoff: false,
            }),
            input: "app|lib/input.txt".to_owned(),
            outputs: vec![output.to_owned()],
        })
    }

    fn empty_config() -> RustBuildConfig {
        RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        }
    }

    #[test]
    fn resolve_demand_target_enforces_overlay_builder_kind_built_force_deleted_and_phase_rules() {
        let asset = "app|lib/input.out";
        let spec = test_spec("app:gen", BuilderKind::Normal, 0, asset);
        let key = spec.action_key();
        let specs = BTreeMap::from([(asset.to_owned(), spec.clone())]);
        let visibility =
            AssetVisibility::from_specs(&[spec], &GraphState::default(), &empty_config());
        let empty_overlay = BTreeMap::new();
        let empty_deleted = BTreeSet::new();
        let deleted = BTreeSet::from([asset.to_owned()]);
        let resolve = |overlay: &BTreeMap<String, Arc<[u8]>>,
                       del: &BTreeSet<String>,
                       phase: u32,
                       lazy: &LazyBuildState| {
            resolve_demand_target(
                asset,
                overlay,
                del,
                &visibility,
                phase,
                BuilderKind::Normal,
                &specs,
                lazy,
            )
            .map(|(_, k)| k)
        };

        // Ordinary mode: requires force_keys, skips overlay hits, built keys, and deleted overlays.
        let unforced = LazyBuildState::new(BTreeSet::new());
        assert_eq!(resolve(&empty_overlay, &empty_deleted, 1, &unforced), None);

        let forced = LazyBuildState::new(BTreeSet::from([key.clone()]));
        assert_eq!(
            resolve(&empty_overlay, &empty_deleted, 1, &forced).as_deref(),
            Some(key.as_str())
        );

        let cached_overlay = BTreeMap::from([(asset.to_owned(), Arc::from(&b"cached"[..]))]);
        assert_eq!(resolve(&cached_overlay, &empty_deleted, 1, &forced), None);
        assert_eq!(resolve(&empty_overlay, &deleted, 1, &forced), None);

        let mut built_ordinary = LazyBuildState::new(BTreeSet::from([key.clone()]));
        built_ordinary.built_keys.insert(key.clone());
        assert_eq!(
            resolve(&empty_overlay, &empty_deleted, 1, &built_ordinary),
            None
        );

        // Filtered mode: bypasses deleted_overlay for later phase, honors phase visibility, skips built keys.
        let mut filtered =
            LazyBuildState::filtered(GraphState::default(), BTreeMap::new(), true, false);
        assert_eq!(
            resolve(&empty_overlay, &deleted, 1, &filtered).as_deref(),
            Some(key.as_str())
        );
        assert_eq!(resolve(&empty_overlay, &deleted, 0, &filtered), None);
        filtered.built_keys.insert(key);
        assert_eq!(resolve(&empty_overlay, &empty_deleted, 1, &filtered), None);

        // Non-normal (post-process) builders are never resolved on demand.
        let post_asset = "app|lib/input.post";
        let post_spec = test_spec("app:post", BuilderKind::PostProcess, 0, post_asset);
        let post_key = post_spec.action_key();
        let post_specs = BTreeMap::from([(post_asset.to_owned(), post_spec)]);
        let post_vis = AssetVisibility::default();
        for lazy in [
            LazyBuildState::new(BTreeSet::from([post_key])),
            LazyBuildState::filtered(GraphState::default(), BTreeMap::new(), true, false),
        ] {
            assert!(
                resolve_demand_target(
                    post_asset,
                    &empty_overlay,
                    &empty_deleted,
                    &post_vis,
                    1,
                    BuilderKind::Normal,
                    &post_specs,
                    &lazy,
                )
                .is_none()
            );
        }
    }

    #[test]
    fn record_lazy_build_result_validation_boundaries() -> io::Result<()> {
        use bra_model::protocol::BuildOutput;

        let asset = "app|lib/input.out";
        let spec = test_spec("app:gen", BuilderKind::Normal, 0, asset);
        let key = spec.action_key();

        // Invalid status without worker error uses the optional-builder default message.
        {
            let mut result = BuildResult::empty(&spec);
            result.status = "failed".to_owned();
            result.error = None;
            let mut overlay = BTreeMap::new();
            let mut deleted_overlay = BTreeSet::new();
            let mut lazy = LazyBuildState::new(BTreeSet::new());
            let error = record_lazy_build_result(
                &mut overlay,
                &mut deleted_overlay,
                &mut lazy,
                spec.clone(),
                key.clone(),
                result,
            )
            .expect_err("invalid status without error must fail");
            assert_eq!(error.to_string(), "Optional builder failed");
            assert!(lazy.results.is_empty());
        }

        // Invalid status with worker error surfaces the worker error verbatim.
        {
            let mut result = BuildResult::empty(&spec);
            result.status = "failed".to_owned();
            result.error = Some("optional boom".to_owned());
            let mut overlay = BTreeMap::new();
            let mut deleted_overlay = BTreeSet::new();
            let mut lazy = LazyBuildState::new(BTreeSet::new());
            let error = record_lazy_build_result(
                &mut overlay,
                &mut deleted_overlay,
                &mut lazy,
                spec.clone(),
                key.clone(),
                result,
            )
            .expect_err("invalid status with error must fail");
            assert_eq!(error.to_string(), "optional boom");
        }

        // Non-empty `deleted` is rejected with the shared message.
        {
            let mut result = BuildResult::empty(&spec);
            result.deleted = vec!["app|lib/a.txt".to_owned(), "app|lib/b.txt".to_owned()];
            let mut overlay = BTreeMap::new();
            let mut deleted_overlay = BTreeSet::new();
            let mut lazy = LazyBuildState::new(BTreeSet::new());
            let error = record_lazy_build_result(
                &mut overlay,
                &mut deleted_overlay,
                &mut lazy,
                spec.clone(),
                key.clone(),
                result,
            )
            .expect_err("deleted assets must fail for normal demand target");
            assert_eq!(
                error.to_string(),
                "deletePrimaryInput is only supported for post-process builders: app|lib/a.txt, app|lib/b.txt"
            );
        }

        // Undeclared output uses the optional-builder wording and preserves interleaved
        // overlay insertion for earlier declared outputs.
        {
            let mut result = BuildResult::empty(&spec);
            result.outputs = vec![
                BuildOutput {
                    asset: asset.to_owned(),
                    bytes: Arc::from(&b"declared"[..]),
                },
                BuildOutput {
                    asset: "app|lib/other.out".to_owned(),
                    bytes: Arc::from(&b"unexpected"[..]),
                },
            ];
            let mut overlay = BTreeMap::new();
            let mut deleted_overlay = BTreeSet::from([asset.to_owned()]);
            let mut lazy = LazyBuildState::new(BTreeSet::new());
            let error = record_lazy_build_result(
                &mut overlay,
                &mut deleted_overlay,
                &mut lazy,
                spec.clone(),
                key.clone(),
                result,
            )
            .expect_err("undeclared output must fail");
            assert_eq!(
                error.to_string(),
                "unexpected output from optional builder app:gen: app|lib/other.out"
            );
            assert_eq!(
                overlay.get(asset).map(|bytes| bytes.as_ref()),
                Some(&b"declared"[..])
            );
            assert!(!deleted_overlay.contains(asset));
            assert!(lazy.results.is_empty());
        }

        // `not_triggered` succeeds for Normal demand targets and marks declared outputs deleted.
        {
            let result = BuildResult::not_triggered(&spec);
            let mut overlay = BTreeMap::from([(asset.to_owned(), Arc::from(&b"stale"[..]))]);
            let mut deleted_overlay = BTreeSet::new();
            let mut lazy = LazyBuildState::new(BTreeSet::new());
            record_lazy_build_result(
                &mut overlay,
                &mut deleted_overlay,
                &mut lazy,
                spec.clone(),
                key.clone(),
                result,
            )?;
            assert!(!overlay.contains_key(asset));
            assert!(deleted_overlay.contains(asset));
            assert!(lazy.built_keys.contains(&key));
            assert_eq!(lazy.results.len(), 1);
        }

        Ok(())
    }
}
