use super::client::{WorkerClient, WorkerClientMetrics};
use super::demand::{FilteredDemandCoordinator, LazyBuildState};
use super::request::BuildRequest;
use super::wire::ApiUnitEvidence;
use super::workspace::WorkspaceResetMetrics;
use crate::{WorkerRuntime, WorkerWorkspace};
use bra_model::plan::BuildSpec;
use bra_model::protocol::BuildResult;
use bra_model::visibility::AssetVisibility;
use bra_model::worker_artifact::WorkerArtifact;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Owns resident Dart processes and their initialization/analysis state for a
/// native build or watch session. Workers are kept alive when a later phase
/// needs fewer of them; restart occurs only when the artifact or initialization
/// signature changes, and dropping the pool kills and waits for every child.
/// The workspace/configuration identity a resident pool was initialized
/// with. Workers are reused only for an identical signature; a change
/// restarts the resident processes.
#[derive(Clone, PartialEq)]
struct PoolSignature {
    root: PathBuf,
    package: String,
    config_digest: String,
    phase_count: usize,
    api_cutoff: BTreeSet<String>,
    retained_output_guard: bool,
}

impl PoolSignature {
    fn differs_only_in_package(&self, other: &Self) -> bool {
        self.package != other.package
            && self.root == other.root
            && self.config_digest == other.config_digest
            && self.phase_count == other.phase_count
            && self.api_cutoff == other.api_cutoff
            && self.retained_output_guard == other.retained_output_guard
    }
}

pub struct WorkerPool {
    workers: Vec<WorkerClient>,
    dart_binary: String,
    worker_executable: String,
    worker_artifact: Option<WorkerArtifact>,
    auto_worker_artifact: bool,
    allow_worker_artifact_upgrade: bool,
    max_jobs: usize,
    initialized: Option<PoolSignature>,
    /// The signature a read-only preflight initialized the pool with
    /// (ADR 0056 stage 4). Execution may reuse that initialization
    /// when its own signature matches instead of resetting every
    /// worker a second time; any real initialize clears the mark.
    preflight_initialization: Option<PoolSignature>,
    retained_output_guard: bool,
    native_overlay: bool,
    initialized_workers: usize,
    input_restrictions: BTreeMap<String, Vec<String>>,
    resolver_usage: BTreeMap<(String, String), bool>,
    /// The current build's `asset-digests-v1` map (ADR 0054), staged into
    /// every worker client so each connection's next batch carries its
    /// delta. Replaced wholesale per build.
    asset_digests: Option<Arc<BTreeMap<String, String>>>,
    retired_metrics: WorkerClientMetrics,
    worker_starts: u64,
    worker_initializes: u64,
    worker_package_switches: u64,
    worker_resets: u64,
    resolver_resets: u64,
    workspace_reset_metrics: WorkspaceResetMetrics,
}

#[derive(Clone, Copy, Default)]
pub struct PoolMetrics {
    pub active_workers: usize,
    pub worker_starts: u64,
    pub worker_initializes: u64,
    pub worker_package_switches: u64,
    pub worker_resets: u64,
    pub resolver_resets: u64,
    pub workspace_reset: WorkspaceResetMetrics,
    pub client: WorkerClientMetrics,
}

impl WorkerPool {
    pub fn start(
        workspace: &dyn WorkerRuntime,
        dart_binary: &str,
        worker_executable: &str,
        jobs: usize,
        auto_worker_artifact: bool,
    ) -> io::Result<Self> {
        Self::start_with_initial_worker(
            workspace,
            dart_binary,
            worker_executable,
            jobs,
            auto_worker_artifact,
            true,
        )
    }

    /// Creates a pool descriptor without starting a Dart process. Filtered
    /// watch uses this so an initial no-op can avoid worker startup entirely.
    pub fn start_deferred(
        workspace: &dyn WorkerRuntime,
        dart_binary: &str,
        worker_executable: &str,
        jobs: usize,
        auto_worker_artifact: bool,
    ) -> io::Result<Self> {
        Self::start_with_initial_worker(
            workspace,
            dart_binary,
            worker_executable,
            jobs,
            auto_worker_artifact,
            false,
        )
    }

    fn start_with_initial_worker(
        workspace: &dyn WorkerRuntime,
        dart_binary: &str,
        worker_executable: &str,
        jobs: usize,
        auto_worker_artifact: bool,
        start_worker: bool,
    ) -> io::Result<Self> {
        let _wall = bra_telemetry::wall::Span::new("pool_start");
        let dart_binary = dart_binary.to_owned();
        let worker_executable = worker_executable.to_owned();
        let worker_artifact = if start_worker {
            Some(workspace.resolve_worker_artifact(
                &dart_binary,
                &worker_executable,
                auto_worker_artifact,
            )?)
        } else {
            None
        };
        let max_jobs = jobs.max(1);
        // Keep the initial pool small. Additional workers are started only when
        // a phase actually has enough independent actions to use them.
        let workers = if start_worker {
            vec![WorkerClient::start(
                workspace,
                &dart_binary,
                &worker_executable,
                worker_artifact
                    .as_ref()
                    .expect("eager pool resolves its worker artifact"),
            )?]
        } else {
            Vec::new()
        };
        let worker_starts = workers.len() as u64;
        Ok(Self {
            workers,
            dart_binary,
            worker_executable,
            worker_artifact,
            auto_worker_artifact,
            allow_worker_artifact_upgrade: true,
            max_jobs,
            initialized: None,
            preflight_initialization: None,
            retained_output_guard: false,
            native_overlay: false,
            initialized_workers: 0,
            input_restrictions: BTreeMap::new(),
            resolver_usage: BTreeMap::new(),
            asset_digests: None,
            retired_metrics: WorkerClientMetrics::default(),
            worker_starts,
            worker_initializes: 0,
            worker_package_switches: 0,
            worker_resets: 0,
            resolver_resets: 0,
            workspace_reset_metrics: WorkspaceResetMetrics::default(),
        })
    }

    /// Resolver dependency edges reported by every worker in the pool.
    /// ADR 0056 preflight query, answered by the first initialized
    /// worker. A pool without an initialized, capable worker answers
    /// with no evidence, which the caller treats as content-keyed.
    pub fn api_fingerprint_query(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        entries: &[(String, String)],
        visibility: &AssetVisibility,
    ) -> io::Result<BTreeMap<String, ApiUnitEvidence>> {
        if self.initialized_workers == 0 {
            return Ok(BTreeMap::new());
        }
        let phase_count = self
            .initialized
            .as_ref()
            .map(|signature| signature.phase_count as u32)
            .unwrap_or(0);
        self.workers[0].api_fingerprint_query(workspace, entries, phase_count, visibility)
    }

    /// Records that the pool's current initialization was performed
    /// for a read-only preflight (ADR 0056 stage 4), so execution can
    /// reuse it when its signature matches.
    pub fn mark_preflight_initialization(&mut self) {
        self.preflight_initialization = self.initialized.clone();
    }

    fn signature(
        &self,
        workspace: &dyn WorkerWorkspace,
        package: &str,
        config_digest: &str,
        phase_count: usize,
        api_cutoff: &BTreeSet<String>,
    ) -> PoolSignature {
        PoolSignature {
            root: workspace.root().to_path_buf(),
            package: package.to_owned(),
            config_digest: config_digest.to_owned(),
            phase_count,
            api_cutoff: api_cutoff.to_owned(),
            retained_output_guard: self.retained_output_guard,
        }
    }

    fn ensure_shared_parts_capable(&self, count: usize) -> io::Result<()> {
        if self.native_overlay
            && self
                .workers
                .iter()
                .take(count)
                .any(|worker| !worker.shared_parts_capable)
        {
            return Err(io::Error::other("worker lacks shared-library-parts-v1"));
        }
        Ok(())
    }

    fn initialized_context(&self) -> io::Result<(PathBuf, String, usize)> {
        let signature = self
            .initialized
            .as_ref()
            .ok_or_else(|| io::Error::other("worker pool must be initialized before building"))?;
        Ok((
            signature.root.clone(),
            signature.package.clone(),
            signature.phase_count,
        ))
    }

    /// Consumes the preflight mark, returning true exactly when the
    /// pool is still initialized with the signature execution is
    /// about to request and only read-only queries ran since that
    /// initialization, so execution may skip its own initialize (and
    /// the worker resets it performs).
    pub fn take_preflight_initialization(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        package: &str,
        config_digest: &str,
        phase_count: usize,
        api_cutoff: &BTreeSet<String>,
    ) -> bool {
        let Some(marked) = self.preflight_initialization.take() else {
            return false;
        };
        let signature = self.signature(workspace, package, config_digest, phase_count, api_cutoff);
        marked == signature && self.initialized.as_ref() == Some(&signature)
    }

    pub fn take_dep_graph(&mut self) -> BTreeMap<String, Vec<String>> {
        let mut dep_graph = BTreeMap::new();
        for worker in &mut self.workers {
            dep_graph.append(&mut worker.dep_graph);
        }
        dep_graph
    }

    /// Unit API fingerprints reported by every worker in the pool
    /// (ADR 0056); a `None` value marks an unavailable fingerprint.
    pub fn take_api_fingerprints(
        &mut self,
    ) -> BTreeMap<String, Option<bra_model::protocol::ApiFingerprintRecord>> {
        let mut api_fingerprints = BTreeMap::new();
        for worker in &mut self.workers {
            bra_model::protocol::merge_fingerprint_reports(
                &mut api_fingerprints,
                std::mem::take(&mut worker.api_fingerprints),
            );
        }
        api_fingerprints
    }

    /// Keep the initial worker artifact for the lifetime of a long-running
    /// session such as `watch`. A background AOT compile may finish mid-session,
    /// but replacing the resident worker would reset its state and counters.
    pub fn pin_worker_artifact(&mut self) {
        self.allow_worker_artifact_upgrade = false;
    }

    pub fn set_retained_output_guard(&mut self, enabled: bool) {
        self.retained_output_guard = enabled;
    }

    pub fn set_native_overlay(&mut self, enabled: bool) {
        self.native_overlay = enabled;
    }

    /// Stages a build's digest map (ADR 0054) into every current worker;
    /// workers started later are staged by `prepare_for_requests`.
    pub fn set_asset_digests(&mut self, digests: BTreeMap<String, String>) {
        let digests = Arc::new(digests);
        self.asset_digests = Some(digests.clone());
        for worker in &mut self.workers {
            worker.stage_asset_digests(Some(digests.clone()));
        }
    }

    /// Reuses workers only for an identical workspace/configuration signature.
    /// A changed signature clears resolver-use hints and restarts the resident
    /// processes; each newly admitted process must pass worker IPC checks.
    pub fn initialize(
        &mut self,
        workspace: &dyn WorkerRuntime,
        package: &str,
        config_digest: &str,
        phase_count: usize,
        api_cutoff: &BTreeSet<String>,
    ) -> io::Result<()> {
        self.preflight_initialization = None;
        let root = workspace.root();
        // Deferred filtered-watch pools materialize only when a build actually
        // reaches worker initialization. Ordinary callers retain eager start.
        if self.workers.is_empty() {
            self.prepare_for_requests(workspace, 1)?;
        }
        let signature = self.signature(workspace, package, config_digest, phase_count, api_cutoff);
        if self.initialized.as_ref() == Some(&signature) {
            self.ensure_shared_parts_capable(self.initialized_workers)?;
            if self.auto_worker_artifact && self.allow_worker_artifact_upgrade {
                match workspace
                    .background_worker_aot_if_ready(&self.dart_binary, &self.worker_executable)
                {
                    Ok(Some(aot)) => {
                        let artifact = WorkerArtifact::Aot(aot);
                        if self.worker_artifact.as_ref() != Some(&artifact) {
                            self.restart_workers(workspace, artifact)?;
                            self.initialize_pending_workers(root, package, phase_count)?;
                            return Ok(());
                        }
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!(
                        "Rust worker background AOT is not ready; keeping the current worker ({error})"
                    ),
                }
            }
            let reset_count = self.initialized_workers.min(self.workers.len());
            for worker in self.workers.iter_mut().take(reset_count) {
                worker.reset()?;
            }
            self.worker_resets += reset_count as u64;
            self.initialize_pending_workers(root, package, phase_count)?;
            return Ok(());
        }

        if let Some(previous) = self.initialized.as_ref() {
            self.resolver_usage.clear();
            let switch_count = self.initialized_workers.min(self.workers.len());
            if previous.differs_only_in_package(&signature) && switch_count > 0 {
                self.ensure_shared_parts_capable(switch_count)?;
                for worker in self.workers.iter_mut().take(switch_count) {
                    if let Err(error) = worker.set_package(package, false) {
                        self.initialized = None;
                        self.retire_workers(0);
                        self.initialized_workers = 0;
                        return Err(error);
                    }
                    self.worker_package_switches += 1;
                }
                self.input_restrictions = workspace.input_restrictions();
                if let Err(error) = self.initialize_pending_workers(root, package, phase_count) {
                    self.initialized = None;
                    self.retire_workers(0);
                    self.initialized_workers = 0;
                    return Err(error);
                }
                self.initialized = Some(signature);
                return Ok(());
            }
            let worker_artifact = if self.allow_worker_artifact_upgrade {
                workspace.resolve_worker_artifact(
                    &self.dart_binary,
                    &self.worker_executable,
                    self.auto_worker_artifact,
                )?
            } else if workspace
                .pinned_worker_artifact_is_current(
                    &self.dart_binary,
                    &self.worker_executable,
                    self.worker_artifact
                        .as_ref()
                        .expect("initialized pool has a worker artifact"),
                )
                .unwrap_or_else(|error| {
                    eprintln!(
                        "Rust pinned worker artifact could not be validated; resolving it again ({error})"
                    );
                    false
                })
            {
                self.worker_artifact
                    .as_ref()
                    .expect("initialized pool has a worker artifact")
                    .clone()
            } else {
                workspace.resolve_worker_artifact(
                    &self.dart_binary,
                    &self.worker_executable,
                    self.auto_worker_artifact,
                )?
            };
            self.restart_workers(workspace, worker_artifact)?;
        }
        self.initialized_workers = 0;
        self.input_restrictions = workspace.input_restrictions();
        self.initialize_pending_workers(root, package, phase_count)?;
        self.initialized = Some(signature);
        Ok(())
    }

    /// Replaces the resident process set while preserving its current width.
    /// Old worker metrics are collected before their children are dropped.
    fn restart_workers(
        &mut self,
        workspace: &dyn WorkerRuntime,
        worker_artifact: WorkerArtifact,
    ) -> io::Result<()> {
        let worker_count = self.workers.len().max(1);
        self.retire_workers(0);
        self.workers = (0..worker_count)
            .map(|_| {
                WorkerClient::start(
                    workspace,
                    &self.dart_binary,
                    &self.worker_executable,
                    &worker_artifact,
                )
            })
            .collect::<io::Result<Vec<_>>>()?;
        for worker in &mut self.workers {
            worker.stage_asset_digests(self.asset_digests.clone());
        }
        self.worker_starts += worker_count as u64;
        self.worker_artifact = Some(worker_artifact);
        self.initialized_workers = 0;
        Ok(())
    }

    /// Expands to at most `min(max_jobs, request_count)` workers and never
    /// shrinks a resident pool during ordinary request preparation.
    pub fn prepare_for_requests(
        &mut self,
        workspace: &dyn WorkerRuntime,
        request_count: usize,
    ) -> io::Result<()> {
        let _wall = bra_telemetry::wall::Span::new("pool_expand");
        let target = target_worker_count(self.max_jobs, request_count);
        if target > self.workers.len() && self.worker_artifact.is_none() {
            self.worker_artifact = Some(workspace.resolve_worker_artifact(
                &self.dart_binary,
                &self.worker_executable,
                self.auto_worker_artifact,
            )?);
        }
        let Some(worker_artifact) = self.worker_artifact.as_ref() else {
            return Ok(());
        };
        // Never shrink the pool here: an idle worker that is retired now has to
        // be restarted and re-initialized by the next wider phase, which costs
        // far more than keeping it resident. Retirement only happens on a full
        // restart (artifact upgrade or signature change).
        while self.workers.len() < target {
            let mut worker = WorkerClient::start(
                workspace,
                &self.dart_binary,
                &self.worker_executable,
                worker_artifact,
            )?;
            worker.stage_asset_digests(self.asset_digests.clone());
            self.workers.push(worker);
            self.worker_starts += 1;
        }
        Ok(())
    }

    /// Chooses the number of filtered root workers from shared-store evidence.
    /// Without the shared Analyzer byte store, roots stay on one process because
    /// resolver state may otherwise be process-local.
    pub fn prepare_for_filtered_roots(
        &mut self,
        workspace: &dyn WorkerRuntime,
        root_count: usize,
    ) -> io::Result<()> {
        let request_count = if shared_analysis_cache_enabled() {
            root_count
        } else {
            root_count.min(1)
        };
        self.prepare_for_requests(workspace, request_count)
    }

    /// Initializes only workers added since the last pool initialization.
    /// The worker protocol and any requested optional-demand capability are
    /// checked before the caller dispatches actions to those processes.
    fn initialize_pending_workers(
        &mut self,
        root: &Path,
        package: &str,
        phase_count: usize,
    ) -> io::Result<()> {
        let _wall = bra_telemetry::wall::Span::new("pool_initialize_pending");
        let pending = self.workers.len().saturating_sub(self.initialized_workers);
        for worker in self.workers.iter_mut().skip(self.initialized_workers) {
            worker.initialize(
                root,
                package,
                phase_count,
                &self.input_restrictions,
                self.retained_output_guard,
            )?;
            if self.native_overlay && !worker.shared_parts_capable {
                return Err(io::Error::other("worker lacks shared-library-parts-v1"));
            }
        }
        self.worker_initializes += pending as u64;
        self.initialized_workers = self.workers.len();
        Ok(())
    }

    fn retire_workers(&mut self, keep: usize) {
        if self.workers.len() <= keep {
            return;
        }
        for worker in self.workers.split_off(keep) {
            self.retired_metrics.add(worker.metrics());
        }
    }

    pub fn metrics(&self) -> PoolMetrics {
        let mut client = self.retired_metrics;
        for worker in &self.workers {
            client.add(worker.metrics());
        }
        PoolMetrics {
            active_workers: self.workers.len(),
            worker_starts: self.worker_starts,
            worker_initializes: self.worker_initializes,
            worker_package_switches: self.worker_package_switches,
            worker_resets: self.worker_resets,
            resolver_resets: self.resolver_resets,
            workspace_reset: self.workspace_reset_metrics,
            client,
        }
    }

    /// Dispatches one same-phase request set and returns results in request
    /// order. Resolver-worker limits use prior successful reports when the
    /// shared byte store is enabled; without it, an unclassified homogeneous
    /// batch starts on one worker before the pool trusts any resolver-use hint.
    pub fn build_parallel(
        &mut self,
        workspace: &dyn WorkerRuntime,
        requests: &[BuildRequest],
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &BTreeSet<String>,
        visibility: &AssetVisibility,
    ) -> io::Result<Vec<BuildResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let (root, package, phase_count) = self.initialized_context()?;

        // Serializing resolver-backed batches on one resident worker only pays
        // off while each worker's analysis state is process-local.
        if !shared_analysis_cache_enabled()
            && let Some(key) = homogeneous_resolver_usage_key(requests)
            && matches!(
                self.resolver_usage.get(&key).copied(),
                Some(true) | None if self.resolver_usage.get(&key) == Some(&true) || (requests.len() > 1 && self.max_jobs > 1)
            )
        {
            self.initialize_pending_workers(&root, &package, phase_count)?;
            let results = self.workers[0].build_batch(
                workspace,
                requests,
                overlay,
                deleted_overlay,
                visibility,
            )?;
            self.record_resolver_usage(requests, &results);
            return Ok(results);
        }

        // Resolver-backed batches share the on-disk byte store, so extra
        // workers mostly duplicate each other's analysis warm-up instead of
        // splitting useful work. Roughly half the pool is the measured sweet
        // spot on the reference workspace; non-resolver batches keep the full
        // pool. The pool itself is not shrunk: worker processes stay resident
        // so a smaller limit does not discard their analysis state. The floor
        // is two workers: at --jobs 2 a one-worker limit would serialize the
        // resolver phase while the second worker idles, which is strictly
        // worse than a little duplicated warm-up.
        let worker_limit = if shared_analysis_cache_enabled()
            && homogeneous_resolver_usage_key(requests)
                .map(|key| self.resolver_usage.get(&key).copied().unwrap_or(true))
                .unwrap_or(false)
        {
            match resolver_worker_cap() {
                Some(cap) => cap.clamp(1, self.max_jobs),
                None => self.max_jobs.div_ceil(2).max(2.min(self.max_jobs)),
            }
        } else {
            usize::MAX
        };
        // Limit new processes only. Dispatch may still use a wider resident
        // prefix from an earlier phase, subject to the Resolver limit.
        let lazy = env::var("BUILD_RUNNER_ACCELERATOR_POOL_LAZY").as_deref() == Ok("1");
        let grain = env::var("BUILD_RUNNER_ACCELERATOR_POOL_GRAIN")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let mut demand = expansion_demand(requests.len(), worker_limit, lazy, grain);
        // A probe is a real lease. Keep each result private and in order
        // until the whole batch succeeds. Only probe a single warm resident.
        let mut results = Vec::new();
        if (2..=16).contains(&requests.len())
            && self.max_jobs > 1
            && self.workers.len() == 1
            && self.initialized_workers == 1
            && let Ok(mode) = env::var("BUILD_RUNNER_ACCELERATOR_POOL_PROBE")
            && probe_batch(requests, &mode)
        {
            let adaptive = mode == "adaptive";
            let metrics = self.workers[0].metrics();
            let startup_us =
                u128::from(metrics.worker_start_us) + u128::from(metrics.worker_initialize_us);
            for (index, request) in requests[..requests.len() - 1].iter().enumerate() {
                let started = std::time::Instant::now();
                let mut lease = self.build_parallel_on_current_workers(
                    workspace,
                    std::slice::from_ref(request),
                    overlay,
                    deleted_overlay,
                    visibility,
                    1,
                )?;
                if lease.len() != 1 {
                    self.take_dep_graph();
                    return Err(io::Error::other("expected one probe result"));
                }
                let result = lease.remove(0);
                let remaining = requests.len() - index - 1;
                match result.status.as_str() {
                    "success" => {
                        let elapsed = result
                            .execution_us
                            .map(u128::from)
                            .unwrap_or_else(|| started.elapsed().as_micros());
                        demand = if adaptive {
                            adaptive_demand(
                                remaining,
                                self.max_jobs.min(worker_limit),
                                result.resolver_used,
                                elapsed,
                                startup_us,
                            )
                        } else {
                            probe_demand(remaining, worker_limit, result.resolver_used, elapsed)
                        };
                    }
                    "not_triggered" => {
                        if adaptive {
                            demand = 1;
                        }
                    }
                    _ => {
                        self.take_dep_graph();
                        return Err(io::Error::other(
                            result.error.unwrap_or_else(|| "probe failed".into()),
                        ));
                    }
                }
                results.push(result);
                if !adaptive || demand > 1 || remaining == 1 {
                    break;
                }
            }
        }
        let remaining = &requests[results.len()..];
        if let Err(error) = self
            .prepare_for_requests(workspace, demand)
            .and_then(|()| self.initialize_pending_workers(&root, &package, phase_count))
        {
            if !results.is_empty() {
                self.take_dep_graph();
            }
            return Err(error);
        }
        let tail = self.build_parallel_on_current_workers(
            workspace,
            remaining,
            overlay,
            deleted_overlay,
            visibility,
            worker_limit,
        )?;
        if results.is_empty() {
            results = tail;
        } else {
            results.extend(tail);
        }
        self.record_resolver_usage(requests, &results);
        Ok(results)
    }

    fn take_workspace_preflight_worker(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        phase_count: usize,
    ) -> io::Result<Option<(WorkerClient, String)>> {
        if self.initialized.is_none() && self.workers.is_empty() {
            self.preflight_initialization = None;
            return Ok(None);
        }
        let matches = self.workers.len() == 1
            && self.initialized_workers == 1
            && self.initialized.as_ref().is_some_and(|signature| {
                self.preflight_initialization.as_ref() == Some(signature)
                    && signature.root == workspace.root()
                    && signature.phase_count == phase_count
                    && signature.retained_output_guard == self.retained_output_guard
            });
        if !matches {
            return Err(io::Error::other(
                "workspace dispatch requires a deferred pool",
            ));
        }
        self.preflight_initialization = None;
        let signature = self
            .initialized
            .take()
            .expect("matching preflight signature");
        self.initialized_workers = 0;
        let worker = self.workers.pop().expect("single preflight worker");
        Ok(Some((worker, signature.package)))
    }

    /// Runs a bounded set of lease consumers. Dropping the controller closes
    /// all input queues, then every running worker is joined before returning,
    /// including on a failed build or a controller panic.
    pub fn with_workspace_dispatch<R>(
        &mut self,
        workspace: &dyn WorkerRuntime,
        phase_count: usize,
        width: usize,
        visibility: &AssetVisibility,
        run: impl FnOnce(&super::workspace::WorkspaceDispatch) -> io::Result<R>,
    ) -> io::Result<R> {
        use super::workspace::{
            ResetBlobCache, WorkspaceDispatch, WorkspaceWorkerFactory, run_worker,
        };
        use std::sync::{OnceLock, mpsc};
        let mut seeded_worker = self.take_workspace_preflight_worker(workspace, phase_count)?;
        let seeded_package = seeded_worker.as_ref().map(|(_, package)| package.clone());
        let artifact = match self.worker_artifact.clone() {
            Some(artifact) => OnceLock::from(Ok(artifact)),
            None => OnceLock::new(),
        };
        let factory = WorkspaceWorkerFactory {
            reset_blobs: ResetBlobCache::default(),
            workspace,
            dart_binary: &self.dart_binary,
            worker_executable: &self.worker_executable,
            auto_worker_artifact: self.auto_worker_artifact,
            artifact,
            phase_count,
            restrictions: workspace.input_restrictions(),
            retained_output_guard: self.retained_output_guard,
            asset_digests: self.asset_digests.clone(),
            visibility,
        };
        let (result, outcomes) = thread::scope(|scope| {
            let (completed, completions) = mpsc::channel();
            let mut senders = Vec::new();
            let mut handles = Vec::new();
            for index in 0..width.max(1).min(self.max_jobs) {
                let (sender, receiver) = mpsc::sync_channel(1);
                senders.push(sender);
                let completed = completed.clone();
                let factory = &factory;
                let seed = if index == 0 {
                    seeded_worker.take()
                } else {
                    None
                };
                let context = bra_telemetry::capture();
                handles.push(scope.spawn(move || {
                    let _context = bra_telemetry::attach(context);
                    run_worker(index, factory, receiver, completed, seed)
                }));
            }
            drop(completed);
            let dispatch = WorkspaceDispatch {
                leases: senders,
                completions,
                seeded_package,
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&dispatch)))
                .unwrap_or_else(|_| Err(io::Error::other("workspace controller panicked")));
            // Closed queues stop idle workers; running leases keep ownership of
            // their baseline/blob until completion. No new work is admitted.
            drop(dispatch);
            let outcomes = handles
                .into_iter()
                .map(|handle| handle.join())
                .collect::<Vec<_>>();
            (result, outcomes)
        });
        if let Some(Ok(artifact)) = factory.artifact.get() {
            self.worker_artifact = Some(artifact.clone());
        }
        let mut worker_error = None;
        for outcome in outcomes {
            match outcome {
                Ok(outcome) => {
                    self.worker_starts += outcome.starts;
                    self.worker_initializes += outcome.initializes;
                    self.worker_package_switches += outcome.package_switches;
                    self.resolver_resets += outcome.resets;
                    self.workspace_reset_metrics.add(outcome.reset_metrics);
                    if let Some(worker) = outcome.worker {
                        self.workers.push(worker);
                    }
                }
                Err(_) => {
                    worker_error.get_or_insert_with(|| {
                        io::Error::other("workspace worker thread panicked")
                    });
                }
            }
        }
        match (result, worker_error) {
            (Err(error), _) | (_, Some(error)) => Err(error),
            (Ok(value), None) => Ok(value),
        }
    }

    /// Dynamically leases small input batches, joins every dispatched
    /// worker, and combines results in range order. Worker errors and panics
    /// return an error; callers must not commit any staged output on that path.
    fn build_parallel_on_current_workers(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        requests: &[BuildRequest],
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &BTreeSet<String>,
        visibility: &AssetVisibility,
        worker_limit: usize,
    ) -> io::Result<Vec<BuildResult>> {
        let _wall = bra_telemetry::wall::Span::new("dispatch_join");
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let worker_count = self.workers.len().min(requests.len()).min(worker_limit);
        if worker_count == 1 {
            let result = self.workers[0].build_batch(
                workspace,
                requests,
                overlay,
                deleted_overlay,
                visibility,
            );
            if result.is_err() {
                self.take_dep_graph();
            }
            return result;
        }

        let package = self
            .initialized
            .as_ref()
            .map(|signature| signature.package.as_str());
        use super::scheduling::InputQueue;
        use std::sync::mpsc;
        use std::time::Instant;
        let result = thread::scope(|scope| {
            let (completed, completions) = mpsc::channel();
            let mut senders = Vec::new();
            let mut handles = Vec::new();
            for (index, worker) in self.workers.iter_mut().take(worker_count).enumerate() {
                let (sender, receiver) =
                    mpsc::sync_channel::<(std::ops::Range<usize>, Option<Instant>)>(1);
                senders.push(sender);
                let completed = completed.clone();
                let context = bra_telemetry::capture();
                handles.push(scope.spawn(move || {
                    let _context = bra_telemetry::attach(context);
                    while let Ok((range, queued)) = receiver.recv() {
                        let lease = super::request::annotate_batch(
                            bra_telemetry::wall::Span::new("worker_lease"),
                            &requests[range.clone()],
                            package,
                        );
                        if let Some(queued) = queued {
                            lease.attribute("queue.wait.us", queued.elapsed().as_micros() as u64);
                        }
                        let started = Instant::now();
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            worker.build_batch(
                                workspace,
                                &requests[range.clone()],
                                overlay,
                                deleted_overlay,
                                visibility,
                            )
                        }))
                        .unwrap_or_else(|_| Err(io::Error::other("worker thread panicked")));
                        let failed = result.is_err();
                        if completed
                            .send((index, range, started.elapsed(), result))
                            .is_err()
                            || failed
                        {
                            break;
                        }
                    }
                }));
            }
            drop(completed);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut inputs = InputQueue::new(requests.len());
                let mut running = vec![None; worker_count];
                let mut results = std::iter::repeat_with(|| None)
                    .take(requests.len())
                    .collect::<Vec<_>>();
                let mut finished = 0;
                while finished < requests.len() {
                    for worker in 0..worker_count {
                        if running[worker].is_none()
                            && let Some(range) = inputs.take(worker_count)
                        {
                            senders[worker]
                                .send((range.clone(), bra_telemetry::enabled().then(Instant::now)))
                                .map_err(|_| io::Error::other("input worker disconnected"))?;
                            running[worker] = Some(range);
                        }
                    }
                    let (worker, range, elapsed, batch) = {
                        let _wait = bra_telemetry::wall::Span::new("controller_wait");
                        completions.recv().map_err(|_| {
                            io::Error::other("input completion channel disconnected")
                        })?
                    };
                    if running.get_mut(worker).and_then(Option::take) != Some(range.clone()) {
                        return Err(io::Error::other(
                            "input completion does not match its lease",
                        ));
                    }
                    let batch = batch?;
                    if batch.len() != range.len() {
                        return Err(io::Error::other("input lease result count mismatch"));
                    }
                    for result in &batch {
                        if result.status != "success" && result.status != "not_triggered" {
                            return Err(io::Error::other(
                                result
                                    .error
                                    .clone()
                                    .unwrap_or_else(|| "Builder failed".into()),
                            ));
                        }
                    }
                    inputs.observe_results(elapsed, &batch);
                    finished += range.len();
                    for (index, result) in range.zip(batch) {
                        results[index] = Some(result);
                    }
                }
                results
                    .into_iter()
                    .map(|result| {
                        result.ok_or_else(|| io::Error::other("input scheduler lost a result"))
                    })
                    .collect()
            }))
            .unwrap_or_else(|_| Err(io::Error::other("input controller panicked")));
            drop(senders);
            let joined = handles
                .into_iter()
                .map(|handle| handle.join())
                .collect::<Vec<_>>();
            if joined.into_iter().any(|join| join.is_err()) {
                return Err(io::Error::other("worker thread panicked"));
            }
            result
        });
        if result.is_err() {
            // All dispatched workers have joined, so discard even dependency
            // edges reported by peers after the controller observed failure.
            // A resident watch pool must not leak them into the next build.
            self.take_dep_graph();
        }
        result
    }

    /// Records only successful results; a later `resolver_used = true` keeps
    /// the instance classified as resolver-backed for the rest of this session.
    fn record_resolver_usage(&mut self, requests: &[BuildRequest], results: &[BuildResult]) {
        for (request, result) in requests.iter().zip(results) {
            if result.status != "success" {
                continue;
            }
            let key = (request.builder.clone(), request.instance_key.clone());
            remember_resolver_usage(&mut self.resolver_usage, key, result.resolver_used);
        }
    }

    /// Builds a batch on one resident worker with demand-driven optional
    /// actions enabled. Serializing this path keeps the mutable overlay and
    /// recursive lazy-build stack unambiguous.
    #[expect(
        clippy::too_many_arguments,
        reason = "IPC operations pass workspace, visibility, and transaction state explicitly"
    )]
    /// Runs demand-enabled actions on one worker so nested asset RPCs share a
    /// single mutable overlay and recursive request stack. Any nested demand
    /// failure returns to the transaction owner, which must abort publication.
    pub fn build_parallel_lazy(
        &mut self,
        workspace: &dyn WorkerRuntime,
        requests: &[BuildRequest],
        overlay: &mut BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &mut BTreeSet<String>,
        visibility: &AssetVisibility,
        lazy_specs: &BTreeMap<String, BuildSpec>,
        lazy: &mut LazyBuildState,
    ) -> io::Result<Vec<BuildResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        self.prepare_for_requests(workspace, 1)?;
        let (root, package, phase_count) = self.initialized_context()?;
        self.initialize_pending_workers(&root, &package, phase_count)?;
        self.workers[0].build_batch_lazy(
            workspace,
            requests,
            overlay,
            deleted_overlay,
            visibility,
            lazy_specs,
            lazy,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Primary demand uses the same transaction context as nested asset RPC"
    )]
    /// Materializes an optional primary before deciding whether its normal
    /// consumer exists. Post-process selection must never call this method.
    pub fn materialize_optional_primary(
        &mut self,
        workspace: &dyn WorkerRuntime,
        spec: &BuildSpec,
        overlay: &mut BTreeMap<String, Arc<[u8]>>,
        deleted: &mut BTreeSet<String>,
        visibility: &AssetVisibility,
        lazy_specs: &BTreeMap<String, BuildSpec>,
        lazy: &mut LazyBuildState,
    ) -> io::Result<()> {
        self.prepare_for_requests(workspace, 1)?;
        self.workers[0].ensure_optional_output(
            workspace,
            &spec.input,
            overlay,
            deleted,
            visibility,
            spec.instance.phase,
            bra_model::builder::BuilderKind::Normal,
            lazy_specs,
            lazy,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Demand execution shares transaction and visibility state with nested IPC"
    )]
    /// Runs independent filtered roots across workers while a shared coordinator
    /// claims each action once and publishes its complete sibling set to peers.
    /// Each worker keeps its own nested RPC stack and starts from a copy of the
    /// transaction overlay. On any latched failure all workers are joined and
    /// the error propagates; staged memory may have changed, so the caller must
    /// discard the transaction instead of calling filesystem commit.
    pub fn build_filtered(
        &mut self,
        workspace: &dyn WorkerRuntime,
        roots: &[String],
        overlay: &mut BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &mut BTreeSet<String>,
        visibility: &AssetVisibility,
        specs: &BTreeMap<String, BuildSpec>,
        lazy: &mut LazyBuildState,
    ) -> io::Result<()> {
        if roots.is_empty() {
            return Ok(());
        }
        self.prepare_for_filtered_roots(workspace, roots.len())?;
        let (root, package, phase_count) = self.initialized_context()?;
        self.initialize_pending_workers(&root, &package, phase_count)?;
        let worker_count = self.workers.len().min(if shared_analysis_cache_enabled() {
            roots.len()
        } else {
            roots.len().min(1)
        });
        let coordinator = FilteredDemandCoordinator::default();
        let next_root = AtomicUsize::new(0);
        let initial_overlay = overlay.clone();
        let initial_deleted = deleted_overlay.clone();
        let worker_states = (0..worker_count)
            .map(|index| lazy.worker_state(index, coordinator.clone()))
            .collect::<Vec<_>>();

        let outcomes = thread::scope(|scope| {
            let mut worker_states = worker_states.into_iter();
            let handles = self
                .workers
                .iter_mut()
                .take(worker_count)
                .map(|worker| {
                    let mut worker_lazy = worker_states
                        .next()
                        .expect("worker state count matches worker count");
                    let mut worker_overlay = initial_overlay.clone();
                    let mut worker_deleted = initial_deleted.clone();
                    let coordinator = coordinator.clone();
                    let next_root = &next_root;
                    let context = bra_telemetry::capture();
                    scope.spawn(move || {
                        let _context = bra_telemetry::attach(context);
                        let result = (|| {
                            loop {
                                if let Some(error) = coordinator.failure() {
                                    return Err(io::Error::other(error));
                                }
                                let index = next_root.fetch_add(1, Ordering::Relaxed);
                                let Some(output) = roots.get(index) else {
                                    break;
                                };
                                if let Err(error) = worker.ensure_optional_output(
                                    workspace,
                                    output,
                                    &mut worker_overlay,
                                    &mut worker_deleted,
                                    visibility,
                                    u32::MAX,
                                    bra_model::builder::BuilderKind::Normal,
                                    specs,
                                    &mut worker_lazy,
                                ) {
                                    coordinator.fail_worker(error.to_string());
                                    return Err(error);
                                }
                                if let Some(error) = worker_lazy.failed_demand() {
                                    coordinator.fail_worker(error.to_owned());
                                    return Err(io::Error::other(format!(
                                        "filtered dependency build failed: {error}"
                                    )));
                                }
                            }
                            Ok(())
                        })();
                        if result.is_err() {
                            coordinator.fail_worker("filtered worker failed".to_owned());
                        }
                        (result, worker_lazy)
                    })
                })
                .collect::<Vec<_>>();

            let mut outcomes = Vec::with_capacity(handles.len());
            let mut first_error = None;
            for handle in handles {
                match handle.join() {
                    Ok((result, worker_lazy)) => {
                        if let Err(error) = result {
                            first_error.get_or_insert(error);
                        }
                        outcomes.push(worker_lazy);
                    }
                    Err(_) => {
                        coordinator.fail_worker("filtered worker thread panicked".to_owned());
                        first_error.get_or_insert_with(|| {
                            io::Error::other("filtered worker thread panicked")
                        });
                    }
                }
            }
            (outcomes, first_error)
        });

        for worker_state in outcomes.0 {
            lazy.merge_worker_state(worker_state);
        }
        coordinator.apply_outputs(overlay, deleted_overlay);
        if let Some(error) = outcomes.1 {
            return Err(error);
        }
        if let Some(error) = coordinator.failure() {
            return Err(io::Error::other(format!(
                "filtered dependency build failed: {error}"
            )));
        }
        if let Some(error) = lazy.failed_demand() {
            return Err(io::Error::other(format!(
                "filtered dependency build failed: {error}"
            )));
        }
        Ok(())
    }

    /// Applies one phase's source/cache delta to every initialized resolver and
    /// joins all reset replies before releasing the shared blob. A single worker
    /// uses memory after validating every updated ID; multi-worker data is held
    /// until all RPCs finish. Any validation, write, RPC, or join error aborts
    /// the caller's build even if some worker already reset successfully.
    #[expect(
        clippy::too_many_arguments,
        reason = "IPC operations pass workspace, visibility, and transaction state explicitly"
    )]
    pub fn reset_resolver(
        &mut self,
        root: &Path,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        updated_sources: BTreeSet<String>,
        deleted_sources: BTreeSet<String>,
        updated_cache: BTreeSet<String>,
        deleted_cache: BTreeSet<String>,
        incremental: bool,
    ) -> io::Result<()> {
        let _wall = bra_telemetry::wall::Span::new("pool_resolver_reset");
        let count = self.initialized_workers.min(self.workers.len());
        if count == 0 {
            return Ok(());
        }
        if count == 1 && !self.native_overlay {
            validate_memory_overlay(overlay, &updated_sources, &updated_cache)?;
        }
        let spool = bra_telemetry::wall::Span::new("reset_overlay_spool");
        let blob = if count > 1 || self.native_overlay {
            let updated_assets = updated_sources.union(&updated_cache).cloned().collect();
            Some(super::overlay_blob::OverlayBlob::create(
                root,
                overlay,
                &updated_assets,
            )?)
        } else {
            None
        };
        // null means single-worker memory transport; legacy spool is never read.
        let blob_metadata = blob.as_ref().map(|blob| &blob.metadata);
        drop(spool);
        let delta = bra_telemetry::wall::Span::new("reset_delta_encode");
        let updated: Vec<String> = updated_sources.into_iter().collect();
        let deleted: Vec<String> = deleted_sources.into_iter().collect();
        let updated_cache: Vec<String> = updated_cache.into_iter().collect();
        let deleted_cache: Vec<String> = deleted_cache.into_iter().collect();
        drop(delta);
        if count == 1 {
            self.workers[0].reset_resolver(
                &updated,
                &deleted,
                &updated_cache,
                &deleted_cache,
                incremental,
                blob_metadata,
            )?;
        } else {
            // Workers reset their resolver independently; waiting on them one
            // at a time would make every phase boundary cost count × reset.
            thread::scope(|scope| {
                let handles = self
                    .workers
                    .iter_mut()
                    .take(count)
                    .map(|worker| {
                        let updated = updated.as_slice();
                        let deleted = deleted.as_slice();
                        let updated_cache = updated_cache.as_slice();
                        let deleted_cache = deleted_cache.as_slice();
                        let context = bra_telemetry::capture();
                        scope.spawn(move || {
                            let _context = bra_telemetry::attach(context);
                            worker.reset_resolver(
                                updated,
                                deleted,
                                updated_cache,
                                deleted_cache,
                                incremental,
                                blob_metadata,
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .map_err(|_| io::Error::other("worker thread panicked"))?
                    })
                    .collect::<io::Result<Vec<_>>>()
            })?;
        }
        self.resolver_resets += count as u64;
        Ok(())
    }
}

/// Null transport is safe only when every updated value belongs to the
/// current overlay; otherwise a worker could retain an older produced value.
pub(super) fn validate_memory_overlay(
    overlay: &BTreeMap<String, Arc<[u8]>>,
    updated_sources: &BTreeSet<String>,
    updated_cache: &BTreeSet<String>,
) -> io::Result<()> {
    for asset in updated_sources.iter().chain(updated_cache) {
        if !overlay.contains_key(asset) {
            return Err(io::Error::other(format!(
                "single-worker reset missing overlay value for updated asset: {asset}"
            )));
        }
    }
    Ok(())
}

/// Returns an instance key only when every request is the same normal builder
/// instance; mixed or post-process requests cannot share resolver-use evidence.
pub(super) fn homogeneous_resolver_usage_key(
    requests: &[BuildRequest],
) -> Option<(String, String)> {
    let first = requests.first()?;
    if first.post_process {
        return None;
    }
    let key = (first.builder.clone(), first.instance_key.clone());
    requests
        .iter()
        .all(|request| {
            !request.post_process && request.builder == key.0 && request.instance_key == key.1
        })
        .then_some(key)
}

/// Merges successful observations monotonically: one resolver-backed input is
/// enough to classify the builder instance as resolver-backed for this session.
pub(super) fn remember_resolver_usage(
    resolver_usage: &mut BTreeMap<(String, String), bool>,
    key: (String, String),
    used: bool,
) {
    resolver_usage
        .entry(key)
        .and_modify(|previous| *previous |= used)
        .or_insert(used);
}

pub use bra_core::flags::shared_analysis_cache_enabled;

/// `BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP` overrides how many workers may
/// join a resolver-backed batch: `1..=n` clamps the participants, `0` lifts
/// the cap entirely (every worker joins). Unset keeps the `max(jobs/2, 2)`
/// default. This exists to measure how per-worker analysis warm-up trades
/// against intra-builder parallelism on machines of different sizes.
fn resolver_worker_cap() -> Option<usize> {
    let value = env::var("BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP").ok()?;
    match value.parse::<usize>() {
        Ok(0) => Some(usize::MAX),
        Ok(cap) => Some(cap),
        Err(_) => {
            eprintln!("BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP must be an integer; ignoring {value}");
            None
        }
    }
}

// Post-process actions have no Resolver usage key. Probe them independently
// without changing their participant limit or recording a Resolver hint.
fn probe_batch(requests: &[BuildRequest], mode: &str) -> bool {
    let Some(first) = requests.first() else {
        return false;
    };
    if first.post_process {
        return matches!(mode, "all" | "adaptive")
            && requests.iter().all(|r| {
                r.post_process && r.builder == first.builder && r.instance_key == first.instance_key
            });
    }
    matches!(mode, "1" | "all" | "adaptive") && homogeneous_resolver_usage_key(requests).is_some()
}

// Experimental break-even estimate for one additional process. The first
// Resolver call includes cold analysis, which is not a per-input cost.
fn probe_demand(remaining: usize, limit: usize, resolver: bool, elapsed_us: u128) -> usize {
    if resolver || elapsed_us.saturating_mul(remaining as u128) < 20_000 {
        1
    } else {
        remaining.min(limit)
    }
}

// Compare whole waves of remaining actions with the measured cost of
// starting and initializing each extra process. Prefer fewer slots on
// ties. Resolver setup is process-local, so do not extrapolate its cost.
// Reconsider on the next lease if a later input uses a different path.
fn adaptive_demand(
    remaining: usize,
    limit: usize,
    resolver: bool,
    elapsed_us: u128,
    startup_us: u128,
) -> usize {
    if resolver {
        return 1;
    }
    (1..=remaining.min(limit))
        .min_by_key(|&slots| {
            elapsed_us
                .saturating_mul(remaining.div_ceil(slots) as u128)
                .saturating_add(startup_us.saturating_mul((slots - 1) as u128))
        })
        .unwrap_or(1)
}

fn expansion_demand(queued: usize, limit: usize, lazy: bool, grain: usize) -> usize {
    let needed = queued.div_ceil(grain.max(1));
    if lazy { needed.min(limit) } else { needed }
}

pub(super) fn target_worker_count(max_jobs: usize, request_count: usize) -> usize {
    max_jobs.max(1).min(request_count.max(1))
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.workers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use serde_json::json;

    #[test]
    fn expansion_and_resolver_participation_are_independent() {
        let target =
            |n, cap, lazy, grain| target_worker_count(4, expansion_demand(n, cap, lazy, grain));
        assert_eq!(target(10, 1, false, 1), 4);
        assert_eq!(target(10, 1, true, 1), 1);
        assert_eq!(target(10, 1, false, 4), 3);
        assert_eq!(target(10, 2, true, 4), 2);
        assert_eq!(target(16, 2, true, 16), 1);
        assert_eq!(target(17, 2, true, 16), 2);
        assert_eq!(target(1000, usize::MAX, true, 16), 4);
        assert_eq!(target(usize::MAX, usize::MAX, false, 0), 4);
    }

    #[test]
    fn probe_preserves_resolver_locality_and_parallelizes_expensive_work() {
        assert_eq!(probe_demand(9, 2, true, 50_000), 1);
        assert_eq!(probe_demand(9, 2, false, 1_000), 1);
        assert_eq!(probe_demand(9, 2, false, 10_000), 2);
        assert_eq!(probe_demand(4, usize::MAX, false, 5_000), 4);
        assert_eq!(probe_demand(1, 4, false, 50_000), 1);
    }

    #[test]
    fn post_process_probe_does_not_create_resolver_evidence() {
        use crate::tests::build_request;
        let mut requests = [build_request(2, true), build_request(2, true)];
        assert!(!probe_batch(&requests, "1"));
        assert!(probe_batch(&requests, "all"));
        assert!(probe_batch(&requests, "adaptive"));
        assert_eq!(homogeneous_resolver_usage_key(&requests), None);
        requests[1].post_process = false;
        assert!(!probe_batch(&requests, "all"));
        assert!(!probe_batch(&requests, "adaptive"));
        requests[0].post_process = false;
        assert!(probe_batch(&requests, "1"));
        assert!(probe_batch(&requests, "adaptive"));
        assert!(!probe_batch(&requests, "0"));
        requests[1].instance_key.push('2');
        assert!(!probe_batch(&requests, "all"));
        assert!(!probe_batch(&requests, "adaptive"));
    }

    #[test]
    fn adaptive_growth_reconsiders_late_work_and_charges_startup_per_process() {
        assert_eq!(adaptive_demand(15, 4, true, 90_000, 10_000), 1);
        assert_eq!(adaptive_demand(14, 4, false, 100, 10_000), 1);
        assert_eq!(adaptive_demand(13, 4, false, 15_000, 10_000), 4);
        assert_eq!(adaptive_demand(12, 2, false, 15_000, 10_000), 2);
        assert_eq!(adaptive_demand(12, 4, false, 15_000, 30_000), 2);
        assert_eq!(adaptive_demand(2, 4, false, 10_000, 10_000), 1);
        assert_eq!(adaptive_demand(1, 4, false, 100_000, 1), 1);
    }

    fn sample_signature(package: &str) -> PoolSignature {
        PoolSignature {
            root: PathBuf::from("/workspace"),
            package: package.to_owned(),
            config_digest: "digest-a".to_owned(),
            phase_count: 2,
            api_cutoff: BTreeSet::from(["builder_a".to_owned()]),
            retained_output_guard: false,
        }
    }

    #[test]
    fn pool_signature_differs_only_in_package() {
        let base = sample_signature("app_a");
        let other_package = sample_signature("app_b");
        assert!(base.differs_only_in_package(&other_package));
        assert!(!base.differs_only_in_package(&base));

        let mut other_digest = sample_signature("app_b");
        other_digest.config_digest = "digest-b".to_owned();
        assert!(!base.differs_only_in_package(&other_digest));

        let mut other_root = sample_signature("app_b");
        other_root.root = PathBuf::from("/other");
        assert!(!base.differs_only_in_package(&other_root));

        let mut other_phases = sample_signature("app_b");
        other_phases.phase_count = 3;
        assert!(!base.differs_only_in_package(&other_phases));

        let mut other_cutoff = sample_signature("app_b");
        other_cutoff.api_cutoff.insert("builder_b".to_owned());
        assert!(!base.differs_only_in_package(&other_cutoff));

        let mut other_guard = sample_signature("app_b");
        other_guard.retained_output_guard = true;
        assert!(!base.differs_only_in_package(&other_guard));
    }

    #[cfg(unix)]
    #[test]
    fn failed_dispatch_discards_all_resident_dependency_edges_for_direct_and_parallel()
    -> io::Result<()> {
        for worker_limit in [1, 2] {
            failed_dispatch_discards_all_resident_dependency_edges(worker_limit)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn failed_dispatch_discards_all_resident_dependency_edges(
        worker_limit: usize,
    ) -> io::Result<()> {
        let (_root, workspace) =
            crate::test_support::TempDir::workspace("scheduler-failed-dependencies", "app")?;
        let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
        for index in 0..2 {
            // Echoing a request is a deterministic protocol failure. Seed edges
            // as if earlier leases in this build had reported dependencies.
            let mut worker = WorkerClient::start(
                &workspace,
                "unused",
                "unused",
                &WorkerArtifact::Aot(PathBuf::from("/bin/cat")),
            )?;
            worker.dep_graph.insert(
                format!("app|lib/entry{index}.dart"),
                vec!["app|lib/failed-only.dart".to_owned()],
            );
            pool.workers.push(worker);
        }
        let requests = (0..2)
            .map(|index| BuildRequest {
                part_phase_index: None,
                builder: "app:builder".to_owned(),
                input: format!("app|lib/entry{index}.dart"),
                outputs: Vec::new(),
                options: serde_json::Map::new(),
                phase: 0,
                instance_key: "app:default".to_owned(),
                is_root: true,
                api_cutoff: false,
                post_process: false,
                triggers: Vec::new(),
            })
            .collect::<Vec<_>>();
        let error = pool
            .build_parallel_on_current_workers(
                &workspace,
                &requests,
                &BTreeMap::new(),
                &BTreeSet::new(),
                &AssetVisibility::default(),
                worker_limit,
            )
            .unwrap_err();
        assert!(error.to_string().contains("unexpected worker message"));
        assert_eq!(pool.workers.len(), 2);
        assert!(pool.take_dep_graph().is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pool_initialize_switches_package_and_recovers_after_switch_failure() -> io::Result<()> {
        use bra_model::protocol::write_frame;
        use std::os::unix::fs::PermissionsExt;

        let (root, workspace) =
            crate::test_support::TempDir::workspace("pool-package-switch", "app")?;
        let executable = root.0.join("worker.sh");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
spawn=$(cat spawn_count 2>/dev/null || echo 0)
spawn=$((spawn + 1))
printf '%s' "$spawn" > spawn_count
for step in 1 2 3; do
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    [ -n "$header" ] || exit 0
    set -- $header
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$spawn-$step.json" 2>/dev/null
    cat "response-$spawn-$step.bin"
done
"#,
        )?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        let initialized_reply = json!({
            "v": 1,
            "type": "initialized",
            "id": 1,
            "accelerator_version": crate::ACCELERATOR_VERSION,
            "capabilities": [
                "asset-rpc-binary-read-v1",
                "build-result-binary-v1",
                "shared-blocked-assets-v1",
                "reset-overlay-blob-v1",
                "asset-digests-v1",
                "set-package-v1",
                "package-switch-preserve-state-v1",
            ]
        });
        write_frame(
            &mut std::fs::File::create(root.0.join("response-1-1.bin"))?,
            &initialized_reply,
        )?;
        write_frame(
            &mut std::fs::File::create(root.0.join("response-1-2.bin"))?,
            &json!({"v": 1, "type": "package_set", "id": 2, "package": "app_b", "preserve_state": false}),
        )?;
        write_frame(
            &mut std::fs::File::create(root.0.join("response-1-3.bin"))?,
            &json!({"v": 1, "type": "error", "id": 3, "error": "package switch rejected"}),
        )?;
        write_frame(
            &mut std::fs::File::create(root.0.join("response-2-1.bin"))?,
            &initialized_reply,
        )?;

        let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
        pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
        let cutoff = BTreeSet::new();

        pool.initialize(&workspace, "app_a", "digest", 1, &cutoff)?;
        let metrics = pool.metrics();
        assert_eq!(metrics.worker_starts, 1);
        assert_eq!(metrics.worker_initializes, 1);
        assert_eq!(metrics.worker_package_switches, 0);

        pool.set_asset_digests(BTreeMap::from([(
            "app|lib/a.dart".to_owned(),
            "digest-a".to_owned(),
        )]));
        pool.initialize(&workspace, "app_b", "digest", 1, &cutoff)?;
        let switch_request: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(root.0.join("request-1-2.json"))?)?;
        assert_eq!(switch_request["type"], "set_package");
        assert_eq!(switch_request["package"], "app_b");
        assert_eq!(switch_request["preserve_state"], false);
        assert_eq!(
            switch_request["asset_digests"],
            json!({"app|lib/a.dart": "digest-a"})
        );
        let metrics = pool.metrics();
        assert_eq!(metrics.worker_starts, 1);
        assert_eq!(metrics.worker_initializes, 1);
        assert_eq!(metrics.worker_package_switches, 1);

        let error = pool
            .initialize(&workspace, "app_c", "digest", 1, &cutoff)
            .unwrap_err();
        let second_switch_request: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(root.0.join("request-1-3.json"))?)?;
        assert_eq!(second_switch_request["preserve_state"], false);
        assert!(second_switch_request.get("asset_digests").is_none());
        assert!(error.to_string().contains("package switch rejected"));
        assert!(pool.initialized.is_none());
        assert!(pool.workers.is_empty());
        assert_eq!(pool.initialized_workers, 0);

        pool.initialize(&workspace, "app_c", "digest", 1, &cutoff)?;
        let metrics = pool.metrics();
        assert_eq!(metrics.active_workers, 1);
        assert_eq!(metrics.worker_starts, 2);
        assert_eq!(metrics.worker_initializes, 2);
        assert_eq!(metrics.worker_package_switches, 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pool_retires_all_workers_after_partial_package_switch_failure() -> io::Result<()> {
        use bra_model::protocol::write_frame;
        use std::os::unix::fs::PermissionsExt;

        let (root, workspace) =
            crate::test_support::TempDir::workspace("pool-partial-package-switch", "app")?;
        let executable = root.0.join("worker.sh");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
spawn=""
for step in 1 2; do
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    [ -n "$header" ] || exit 0
    if [ -z "$spawn" ]; then
        spawn=$(cat spawn_count 2>/dev/null || echo 0)
        spawn=$((spawn + 1))
        printf '%s' "$spawn" > spawn_count
    fi
    set -- $header
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$spawn-$step.json" 2>/dev/null
    cat "response-$spawn-$step.bin"
done
"#,
        )?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        let initialized_reply = json!({
            "v": 1,
            "type": "initialized",
            "id": 1,
            "accelerator_version": crate::ACCELERATOR_VERSION,
            "capabilities": []
        });
        for spawn in 1..=4 {
            write_frame(
                &mut std::fs::File::create(root.0.join(format!("response-{spawn}-1.bin")))?,
                &initialized_reply,
            )?;
        }
        write_frame(
            &mut std::fs::File::create(root.0.join("response-1-2.bin"))?,
            &json!({"v": 1, "type": "package_set", "id": 2, "package": "app_b", "preserve_state": false}),
        )?;
        write_frame(
            &mut std::fs::File::create(root.0.join("response-2-2.bin"))?,
            &json!({"v": 1, "type": "error", "id": 2, "error": "second worker rejected switch"}),
        )?;

        let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
        pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
        let cutoff = BTreeSet::new();

        pool.prepare_for_requests(&workspace, 2)?;
        pool.initialize(&workspace, "app_a", "digest", 1, &cutoff)?;
        let metrics = pool.metrics();
        assert_eq!(metrics.active_workers, 2);
        assert_eq!(metrics.worker_initializes, 2);
        assert_eq!(metrics.worker_package_switches, 0);

        let error = pool
            .initialize(&workspace, "app_b", "digest", 1, &cutoff)
            .unwrap_err();
        assert!(error.to_string().contains("second worker rejected switch"));
        assert!(pool.workers.is_empty());
        assert!(pool.initialized.is_none());
        assert_eq!(pool.initialized_workers, 0);
        assert_eq!(pool.metrics().worker_package_switches, 1);

        pool.prepare_for_requests(&workspace, 2)?;
        pool.initialize(&workspace, "app_b", "digest", 1, &cutoff)?;
        for spawn in [3, 4] {
            let request: serde_json::Value = serde_json::from_reader(std::fs::File::open(
                root.0.join(format!("request-{spawn}-1.json")),
            )?)?;
            assert_eq!(request["type"], "initialize");
            assert_eq!(request["package"], "app_b");
        }
        let metrics = pool.metrics();
        assert_eq!(metrics.active_workers, 2);
        assert_eq!(metrics.worker_starts, 4);
        assert_eq!(metrics.worker_initializes, 4);
        assert_eq!(metrics.worker_package_switches, 1);
        Ok(())
    }
}
