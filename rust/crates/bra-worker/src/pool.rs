mod dispatch;

use super::client::{WorkerClient, WorkerClientMetrics};
use super::demand::{FilteredDemandCoordinator, LazyBuildState};
use super::request::BuildRequest;
use super::wire::ApiUnitEvidence;
use super::workspace::{ParkedWorkspaceWorker, WorkspaceResetMetrics};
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
    input_restrictions: BTreeMap<String, Vec<String>>,
}

impl PoolSignature {
    fn differs_only_in_package(&self, other: &Self) -> bool {
        self.package != other.package
            && self.root == other.root
            && self.config_digest == other.config_digest
            && self.phase_count == other.phase_count
            && self.api_cutoff == other.api_cutoff
            && self.retained_output_guard == other.retained_output_guard
            && self.input_restrictions == other.input_restrictions
    }
}

/// Dispatch identity shared by a set of parked workspace workers.
///
/// A later `with_workspace_dispatch` call reuses parked workers only when
/// every component matches; any mismatch retires the parked set rather than
/// reseeding workers against an incompatible workspace, config, or artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceDispatchIdentity {
    root: PathBuf,
    config_digest: String,
    phase_count: usize,
    retained_output_guard: bool,
    input_restrictions: BTreeMap<String, Vec<String>>,
    worker_artifact: Option<WorkerArtifact>,
}

struct ParkedWorkspacePool {
    identity: WorkspaceDispatchIdentity,
    workers: Vec<ParkedWorkspaceWorker>,
}

/// Workspace/configuration context the selected worker artifact belongs to.
/// Tracked independently of live workers so retiring the last parked or
/// ordinary worker does not leave a stale automatically selected artifact
/// for a later root/config.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkerContextIdentity {
    root: PathBuf,
    config_digest: String,
    phase_count: usize,
    retained_output_guard: bool,
    input_restrictions: BTreeMap<String, Vec<String>>,
}

pub struct WorkerPool {
    workers: Vec<WorkerClient>,
    /// Resident workspace dispatch workers parked between consecutive
    /// `with_workspace_dispatch` calls, paired with their dispatch identity.
    /// Strictly mutually exclusive with ordinary single-package `workers`:
    /// `initialize()` and `prepare_for_requests()` explicitly retire any
    /// parked workspace workers before initializing homogeneous workers.
    parked_workspace: Option<ParkedWorkspacePool>,
    dart_binary: String,
    worker_executable: String,
    worker_artifact: Option<WorkerArtifact>,
    artifact_context: Option<WorkerContextIdentity>,
    /// Root the selected worker artifact was resolved for. Tracked
    /// separately from the initialization context because request
    /// preparation can resolve an artifact for a root before any
    /// initialization context exists for it; without this, preparing for
    /// one root and then initializing another would reuse the first
    /// root's builder catalog.
    worker_artifact_root: Option<PathBuf>,
    /// Root the current ordinary/parked processes were launched in. A
    /// process rejects initialization for another root, so preparation for
    /// one root must not leave an uninitialized process that a later
    /// initialize for a different root would try to reuse.
    worker_launch_root: Option<PathBuf>,
    auto_worker_artifact: bool,
    allow_worker_artifact_upgrade: bool,
    max_jobs: usize,
    initialized: Option<PoolSignature>,
    /// The signature a read-only preflight initialized the pool with
    /// (ADR 0056 stage 4). Execution may reuse that initialization
    /// when its own signature matches instead of resetting every
    /// worker a second time; any real initialize clears the mark.
    preflight_initialization: Option<PoolSignature>,
    /// Phase count of the most recently completed workspace dispatch,
    /// set only when that dispatch succeeded and parked at least one
    /// initialized worker. Workspace workers sit on heterogeneous
    /// packages, so they cannot be described by `initialized`'s
    /// single-package signature; this separately records that a parked
    /// worker may answer read-only fingerprint queries at this phase
    /// count. Cleared whenever the pool is initialized, restarted,
    /// retired, dispatched again, or a query fails.
    workspace_query_phase_count: Option<usize>,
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
            parked_workspace: None,
            dart_binary,
            worker_executable,
            worker_artifact,
            artifact_context: None,
            worker_artifact_root: start_worker.then(|| workspace.root().to_path_buf()),
            worker_launch_root: start_worker.then(|| workspace.root().to_path_buf()),
            auto_worker_artifact,
            allow_worker_artifact_upgrade: true,
            max_jobs,
            initialized: None,
            preflight_initialization: None,
            workspace_query_phase_count: None,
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
    /// worker (or, after a successful workspace dispatch, the first
    /// initialized parked workspace worker). A pool without an
    /// initialized, capable worker answers with no evidence, which the
    /// caller treats as content-keyed.
    pub fn api_fingerprint_query(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        entries: &[(String, String)],
        visibility: &AssetVisibility,
    ) -> io::Result<BTreeMap<String, ApiUnitEvidence>> {
        if self.initialized_workers > 0
            && let Some(phase_count) = self
                .initialized
                .as_ref()
                .map(|signature| signature.phase_count)
        {
            return self.workers[0].api_fingerprint_query(
                workspace,
                entries,
                phase_count as u32,
                visibility,
            );
        }
        if let Some(phase_count) = self.workspace_query_phase_count
            && let Some(parked) = self.parked_workspace.as_mut()
            && let Some(index) = parked
                .workers
                .iter()
                .position(|entry| entry.package.is_some())
        {
            let result = parked.workers[index].worker.api_fingerprint_query(
                workspace,
                entries,
                phase_count as u32,
                visibility,
            );
            if result.is_err() {
                // A failed query may leave the IPC stream desynchronized;
                // retire the affected parked worker and clear query capability.
                let retired = parked.workers.remove(index);
                self.retired_metrics.add(retired.worker.metrics());
                self.workspace_query_phase_count = None;
                if parked.workers.is_empty() {
                    self.parked_workspace = None;
                }
            }
            return result;
        }
        Ok(BTreeMap::new())
    }

    /// Records that the pool's current initialization was performed
    /// for a read-only preflight (ADR 0056 stage 4), so execution can
    /// reuse it when its signature matches.
    pub fn mark_preflight_initialization(&mut self) {
        self.preflight_initialization = self.initialized.clone();
    }

    /// Reports whether the pool currently holds an unconsumed read-only
    /// preflight initialization.
    pub fn has_preflight_initialization(&self) -> bool {
        self.preflight_initialization.is_some()
    }

    /// Drops a preflight handoff mark without touching the workers. The
    /// build session calls this on entry so a mark left by an earlier
    /// build (for example cutoff preflight followed by no work) cannot
    /// leak that build's guard/digests into a later build; only a mark
    /// set by the current build's preflight may be consumed.
    pub fn clear_preflight_initialization(&mut self) {
        self.preflight_initialization = None;
    }

    /// Retires homogeneous single-package workers so workspace dispatch
    /// can start from a deferred/parked state. Used when a resident pool
    /// carries ordinary initialized workers without a current-build
    /// preflight handoff (stale preflight, failed preflight query, or a
    /// mode transition); their client metrics are preserved.
    pub fn discard_homogeneous_workers(&mut self) {
        self.preflight_initialization = None;
        self.initialized = None;
        self.initialized_workers = 0;
        self.resolver_usage.clear();
        self.workspace_query_phase_count = None;
        for worker in self.workers.drain(..) {
            self.retired_metrics.add(worker.metrics());
        }
        if self.parked_workspace.is_none() {
            self.worker_launch_root = None;
        }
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
            input_restrictions: workspace.input_restrictions(),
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

    fn context_identity(
        &self,
        workspace: &dyn WorkerWorkspace,
        config_digest: &str,
        phase_count: usize,
        input_restrictions: BTreeMap<String, Vec<String>>,
    ) -> WorkerContextIdentity {
        WorkerContextIdentity {
            root: workspace.root().to_path_buf(),
            config_digest: config_digest.to_owned(),
            phase_count,
            retained_output_guard: self.retained_output_guard,
            input_restrictions,
        }
    }

    /// Invalidates an automatically selected artifact whose context changed.
    /// Returns true when the artifact was dropped. A pinned artifact is kept
    /// only while the workspace still validates it as current; an explicitly
    /// configured (non-auto) artifact is never invalidated here.
    fn invalidate_auto_worker_artifact(&mut self, workspace: &dyn WorkerRuntime) -> bool {
        if !self.auto_worker_artifact || self.worker_artifact.is_none() {
            return false;
        }
        if self.allow_worker_artifact_upgrade {
            self.worker_artifact = None;
            self.worker_artifact_root = None;
            return true;
        }
        let current = self
            .worker_artifact
            .as_ref()
            .is_some_and(|artifact| {
                workspace
                    .pinned_worker_artifact_is_current(
                        &self.dart_binary,
                        &self.worker_executable,
                        artifact,
                    )
                    .unwrap_or_else(|error| {
                        eprintln!(
                            "Rust pinned worker artifact could not be validated; resolving it again ({error})"
                        );
                        false
                    })
            });
        if !current {
            self.worker_artifact = None;
            self.worker_artifact_root = None;
            return true;
        }
        false
    }

    /// Invalidates an automatically selected artifact resolved for a
    /// different root. Returns true when the artifact was dropped. A
    /// pinned artifact that still validates, or an explicitly configured
    /// artifact, is accepted for the new root.
    fn invalidate_artifact_from_other_root(&mut self, workspace: &dyn WorkerRuntime) -> bool {
        if self.worker_artifact.is_none()
            || self
                .worker_artifact_root
                .as_deref()
                .is_none_or(|root| root == workspace.root())
        {
            return false;
        }
        if self.invalidate_auto_worker_artifact(workspace) {
            return true;
        }
        self.worker_artifact_root = Some(workspace.root().to_path_buf());
        false
    }

    /// Adopts `context` as the artifact's context, invalidating a stale
    /// automatically selected artifact from a different context first.
    /// Returns true when the artifact was invalidated.
    fn adopt_artifact_context(
        &mut self,
        workspace: &dyn WorkerRuntime,
        context: WorkerContextIdentity,
    ) -> bool {
        let invalidated = self
            .artifact_context
            .as_ref()
            .is_some_and(|previous| previous != &context)
            && self.invalidate_auto_worker_artifact(workspace);
        self.artifact_context = Some(context);
        invalidated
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
        if let Some(parked) = self.parked_workspace.as_mut() {
            for entry in &mut parked.workers {
                dep_graph.append(&mut entry.worker.dep_graph);
            }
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
        if let Some(parked) = self.parked_workspace.as_mut() {
            for entry in &mut parked.workers {
                bra_model::protocol::merge_fingerprint_reports(
                    &mut api_fingerprints,
                    std::mem::take(&mut entry.worker.api_fingerprints),
                );
            }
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

    /// Stages a build's digest map (ADR 0054) into every current worker,
    /// including parked workspace workers; workers started later are staged
    /// by `prepare_for_requests` or `with_workspace_dispatch`.
    pub fn set_asset_digests(&mut self, digests: BTreeMap<String, String>) {
        let digests = Arc::new(digests);
        self.asset_digests = Some(digests.clone());
        for worker in &mut self.workers {
            worker.stage_asset_digests(Some(digests.clone()));
        }
        if let Some(parked) = self.parked_workspace.as_mut() {
            for entry in &mut parked.workers {
                entry.worker.stage_asset_digests(Some(digests.clone()));
            }
        }
    }

    /// Returns the current build's staged `asset-digests-v1` map, if set.
    pub fn asset_digests(&self) -> Option<&BTreeMap<String, String>> {
        self.asset_digests.as_deref()
    }

    /// Reuses workers only for an identical workspace/configuration signature.
    /// A changed signature clears resolver-use hints and restarts the resident
    /// processes; each newly admitted process must pass worker IPC checks.
    ///
    /// Parked workspace dispatch workers are heterogeneous by package and
    /// resolver baseline, so ordinary single-package `initialize()` explicitly
    /// retires them (preserving their client metrics) before starting a clean
    /// homogeneous worker set. This keeps cutoff preflight and single-package
    /// callers from mixing heterogeneous workspace state into `self.workers`.
    pub fn initialize(
        &mut self,
        workspace: &dyn WorkerRuntime,
        package: &str,
        config_digest: &str,
        phase_count: usize,
        api_cutoff: &BTreeSet<String>,
    ) -> io::Result<()> {
        self.preflight_initialization = None;
        let context = self.context_identity(
            workspace,
            config_digest,
            phase_count,
            workspace.input_restrictions(),
        );
        if self.initialized.is_none() {
            // No homogeneous signature owns artifact selection (for example
            // after parked workspace workers were retired), so a context
            // change must not reuse the previous automatically selected
            // artifact or processes started from it.
            if self.adopt_artifact_context(workspace, context.clone()) {
                self.retire_workers(0);
                self.initialized_workers = 0;
            }
        }
        // When a homogeneous signature exists, the context is recorded only
        // after the transition below succeeds. Recording it before artifact
        // resolution would pair the new context with the previous artifact
        // if resolution failed.
        self.retire_parked_workspace_workers();
        let root = workspace.root();
        if !self.workers.is_empty()
            && self
                .worker_launch_root
                .as_deref()
                .is_some_and(|launch_root| launch_root != root)
        {
            self.retire_workers(0);
            self.initialized = None;
            self.initialized_workers = 0;
            self.resolver_usage.clear();
            self.worker_launch_root = None;
        }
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
                            self.artifact_context = Some(context);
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
            self.artifact_context = Some(context);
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
                self.artifact_context = Some(context);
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
        self.artifact_context = Some(context);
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
        self.worker_artifact_root = Some(workspace.root().to_path_buf());
        self.worker_launch_root = Some(workspace.root().to_path_buf());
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
        let artifact_from_other_root = self.invalidate_artifact_from_other_root(workspace);
        if artifact_from_other_root
            || (self.artifact_context.as_ref().is_some_and(|context| {
                context.root != workspace.root()
                    || context.input_restrictions != workspace.input_restrictions()
            }) && self.invalidate_auto_worker_artifact(workspace))
        {
            self.artifact_context = None;
            self.retire_workers(0);
            self.initialized = None;
            self.initialized_workers = 0;
            self.resolver_usage.clear();
        }
        self.retire_parked_workspace_workers();
        if !self.workers.is_empty()
            && self
                .worker_launch_root
                .as_deref()
                .is_some_and(|launch_root| launch_root != workspace.root())
        {
            self.retire_workers(0);
            self.initialized = None;
            self.initialized_workers = 0;
            self.resolver_usage.clear();
            self.worker_launch_root = None;
        }
        let target = target_worker_count(self.max_jobs, request_count);
        if target > self.workers.len() && self.worker_artifact.is_none() {
            self.worker_artifact = Some(workspace.resolve_worker_artifact(
                &self.dart_binary,
                &self.worker_executable,
                self.auto_worker_artifact,
            )?);
            self.worker_artifact_root = Some(workspace.root().to_path_buf());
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
            self.worker_launch_root = Some(workspace.root().to_path_buf());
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

    /// Expands the pool up to `min(max_jobs, demand)` while immediately
    /// dispatching `requests` on already-initialized resident workers. Newly
    /// started workers initialize concurrently and join the shared `InputQueue`
    /// as soon as they become ready, hiding startup latency behind useful work.
    #[expect(
        clippy::too_many_arguments,
        reason = "streaming expansion needs workspace, initialization, and batch dispatch context"
    )]
    fn expand_and_build_parallel(
        &mut self,
        workspace: &dyn WorkerRuntime,
        demand: usize,
        root: &Path,
        package: &str,
        phase_count: usize,
        requests: &[BuildRequest],
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &BTreeSet<String>,
        visibility: &AssetVisibility,
        worker_limit: usize,
    ) -> io::Result<Vec<BuildResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let target =
            target_worker_count(self.max_jobs.min(worker_limit), demand.min(requests.len()));
        self.initialize_pending_workers(root, package, phase_count)?;
        if target <= self.workers.len() {
            return self.build_parallel_on_current_workers(
                workspace,
                requests,
                overlay,
                deleted_overlay,
                visibility,
                worker_limit,
            );
        }
        let _wall = bra_telemetry::wall::Span::new("dispatch_join");
        // Probes always start from an initialized pool. Reuse its pinned
        // artifact, staged digests and capabilities for every new slot.
        let artifact = self
            .worker_artifact
            .as_ref()
            .ok_or_else(|| io::Error::other("initialized pool lacks worker artifact"))?;
        let (values, added) = dispatch::run(
            &mut self.workers,
            target,
            requests.len(),
            || {
                let mut worker = WorkerClient::start(
                    workspace,
                    &self.dart_binary,
                    &self.worker_executable,
                    artifact,
                )?;
                worker.stage_asset_digests(self.asset_digests.clone());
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
                Ok(worker)
            },
            lease_runner(
                workspace,
                requests,
                overlay,
                deleted_overlay,
                visibility,
                Some(package),
            ),
        )?;
        self.worker_starts += added.len() as u64;
        self.worker_initializes += added.len() as u64;
        self.workers.extend(added);
        self.initialized_workers = self.workers.len();
        Ok(values)
    }

    fn retire_parked_workspace_workers(&mut self) {
        self.workspace_query_phase_count = None;
        let Some(parked) = self.parked_workspace.take() else {
            return;
        };
        for entry in parked.workers {
            self.retired_metrics.add(entry.worker.metrics());
        }
    }

    fn parked_workspace_len(&self) -> usize {
        self.parked_workspace
            .as_ref()
            .map_or(0, |parked| parked.workers.len())
    }

    fn retire_workers(&mut self, keep: usize) {
        if keep == 0 {
            self.retire_parked_workspace_workers();
        }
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
        if let Some(parked) = self.parked_workspace.as_ref() {
            for entry in &parked.workers {
                client.add(entry.worker.metrics());
            }
        }
        PoolMetrics {
            active_workers: self.workers.len() + self.parked_workspace_len(),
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
            return Ok(self.finish_batch(requests, results));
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
        let probe_env = env::var("BUILD_RUNNER_ACCELERATOR_POOL_PROBE").ok();
        let adaptive = adaptive_pool_enabled(probe_env.as_deref());
        let mut demand = initial_expansion_demand(requests.len(), worker_limit, adaptive);
        // A probe is a real lease. Keep each result private and in order
        // until the whole batch succeeds. Only probe a single warm resident
        // (or a homogeneous post-process batch when the pool still has room
        // to expand).
        let mut results = Vec::new();
        if adaptive && self.max_jobs > 1 && self.initialized_workers >= 1 && probe_batch(requests) {
            let is_post_process = requests.first().is_some_and(|r| r.post_process);
            let run_small_probe = (2..=16).contains(&requests.len())
                && self.workers.len() == 1
                && self.initialized_workers == 1;
            let run_post_process_probe = is_post_process
                && requests.len() >= 2
                && self.workers.len() < self.max_jobs.min(requests.len())
                && !run_small_probe;
            // A builder instance already classified as Resolver-backed in an
            // earlier phase (e.g. a watch broad edit after the initial
            // build) does not need re-observation: dispatch the small batch
            // as one lease on the resident instead of probe chunks. First
            // encounters still probe, so late non-Resolver work behind a
            // Resolver prefix is still detected within that batch.
            let known_resolver = run_small_probe
                && homogeneous_resolver_usage_key(requests)
                    .is_some_and(|key| self.resolver_usage.get(&key) == Some(&true));
            if known_resolver {
                demand = 1;
            }

            if run_small_probe && !known_resolver {
                let metrics = self.workers[0].metrics();
                let startup_us =
                    u128::from(metrics.worker_start_us) + u128::from(metrics.worker_initialize_us);
                let parallelism = thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(1);
                let mut index = 0usize;
                let mut step = 0usize;
                while index < requests.len() {
                    let max_chunk = if step < 2 { 1 } else { 2 };
                    let chunk_len = max_chunk.min(requests.len() - index);
                    let chunk = &requests[index..index + chunk_len];
                    let started = std::time::Instant::now();
                    let lease = self.build_parallel_on_current_workers(
                        workspace,
                        chunk,
                        overlay,
                        deleted_overlay,
                        visibility,
                        1,
                    )?;
                    if lease.len() != chunk_len {
                        self.take_dep_graph();
                        return Err(io::Error::other("expected matching probe result count"));
                    }
                    let chunk_wall = started.elapsed().as_micros();
                    let remaining = requests.len() - index - chunk_len;
                    let mut max_non_resolver_us = None;
                    for result in lease {
                        match result.status.as_str() {
                            "success" => {
                                // A Resolver prefix can precede CPU-heavy actions.
                                if !result.resolver_used {
                                    let elapsed = result
                                        .execution_us
                                        .map(u128::from)
                                        .unwrap_or(chunk_wall / chunk_len as u128);
                                    max_non_resolver_us = Some(
                                        max_non_resolver_us
                                            .map_or(elapsed, |prev: u128| prev.max(elapsed)),
                                    );
                                }
                            }
                            "not_triggered" => {}
                            _ => {
                                self.take_dep_graph();
                                return Err(io::Error::other(
                                    result.error.unwrap_or_else(|| "probe failed".into()),
                                ));
                            }
                        }
                        results.push(result);
                    }
                    demand = if remaining == 0 {
                        1
                    } else if let Some(elapsed) = max_non_resolver_us {
                        adaptive_demand(
                            remaining,
                            1,
                            self.max_jobs.min(worker_limit),
                            false,
                            elapsed,
                            startup_us,
                            parallelism,
                        )
                    } else {
                        1
                    };
                    index += chunk_len;
                    step += 1;
                    if demand > 1 || remaining <= 1 {
                        break;
                    }
                }
            } else if run_post_process_probe {
                let metrics = self.workers[0].metrics();
                let startup_us =
                    u128::from(metrics.worker_start_us) + u128::from(metrics.worker_initialize_us);
                let parallelism = thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(1);
                let current_workers = self.workers.len();
                demand = current_workers;
                let max_probes = 3.min(requests.len() - 1);
                for (index, request) in requests[..max_probes].iter().enumerate() {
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
                            demand = adaptive_demand(
                                remaining,
                                current_workers,
                                self.max_jobs,
                                false,
                                elapsed,
                                startup_us,
                                parallelism,
                            );
                            results.push(result);
                            break;
                        }
                        "not_triggered" => {
                            results.push(result);
                        }
                        _ => {
                            self.take_dep_graph();
                            return Err(io::Error::other(
                                result.error.unwrap_or_else(|| "probe failed".into()),
                            ));
                        }
                    }
                }
            }
        }
        let remaining = &requests[results.len()..];
        let tail = if adaptive {
            let tail_result = self.expand_and_build_parallel(
                workspace,
                demand,
                &root,
                &package,
                phase_count,
                remaining,
                overlay,
                deleted_overlay,
                visibility,
                worker_limit,
            );
            if tail_result.is_err() {
                self.take_dep_graph();
            }
            tail_result?
        } else {
            if let Err(error) = self
                .prepare_for_requests(workspace, demand)
                .and_then(|()| self.initialize_pending_workers(&root, &package, phase_count))
            {
                if !results.is_empty() {
                    self.take_dep_graph();
                }
                return Err(error);
            }
            self.build_parallel_on_current_workers(
                workspace,
                remaining,
                overlay,
                deleted_overlay,
                visibility,
                worker_limit,
            )?
        };
        if results.is_empty() {
            results = tail;
        } else {
            results.extend(tail);
        }
        Ok(self.finish_batch(requests, results))
    }

    /// Applies batch-level failure semantics to a completed batch: a
    /// builder-error result can arrive through a single-worker fast path
    /// without an Err, so discard dependency reports and record no Resolver
    /// hints unless every result succeeded or was not triggered.
    fn finish_batch(
        &mut self,
        requests: &[BuildRequest],
        results: Vec<BuildResult>,
    ) -> Vec<BuildResult> {
        if results
            .iter()
            .any(|result| result.status != "success" && result.status != "not_triggered")
        {
            self.take_dep_graph();
        } else {
            self.record_resolver_usage(requests, &results);
        }
        results
    }

    fn take_workspace_preflight_worker(
        &mut self,
        workspace: &dyn WorkerWorkspace,
        config_digest: &str,
        phase_count: usize,
        restrictions: &BTreeMap<String, Vec<String>>,
    ) -> io::Result<Option<ParkedWorkspaceWorker>> {
        if self.initialized.is_none() && self.workers.is_empty() {
            self.preflight_initialization = None;
            return Ok(None);
        }
        let matches = self.workers.len() == 1
            && self.initialized_workers == 1
            && self.input_restrictions == *restrictions
            && self.initialized.as_ref().is_some_and(|signature| {
                self.preflight_initialization.as_ref() == Some(signature)
                    && signature.root == workspace.root()
                    && signature.config_digest == config_digest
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
        Ok(Some(ParkedWorkspaceWorker::from_preflight(
            worker,
            signature.package,
        )))
    }

    /// Runs a bounded set of lease consumers, reusing parked workspace workers
    /// whose dispatch identity matches and parking known-good workers on
    /// return. Dropping the controller closes all input queues, then every
    /// running worker is joined before returning, including on a failed build
    /// or a controller panic.
    pub fn with_workspace_dispatch<R>(
        &mut self,
        workspace: &dyn WorkerRuntime,
        config_digest: &str,
        phase_count: usize,
        width: usize,
        visibility: &AssetVisibility,
        run: impl FnOnce(&super::workspace::WorkspaceDispatch) -> io::Result<R>,
    ) -> io::Result<R> {
        use super::workspace::{
            ResetBlobCache, WorkspaceDispatch, WorkspaceEvent, WorkspaceWorkerFactory,
            WorkspaceWorkerOutcome, panic_message, run_worker,
        };
        use std::sync::{OnceLock, mpsc};
        self.workspace_query_phase_count = None;
        if self.invalidate_artifact_from_other_root(workspace) {
            // A preflight seed started from the dropped artifact must not
            // be consumed for this root; parked workers are retired by the
            // identity comparison below.
            self.discard_homogeneous_workers();
        }
        let restrictions = workspace.input_restrictions();
        let preflight_seed = self.take_workspace_preflight_worker(
            workspace,
            config_digest,
            phase_count,
            &restrictions,
        )?;
        let context =
            self.context_identity(workspace, config_digest, phase_count, restrictions.clone());
        self.adopt_artifact_context(workspace, context);
        // A preflight seed already started under the selected artifact;
        // promoting now would park it under an artifact identity it did
        // not start from. Promotion waits for a later dispatch.
        if preflight_seed.is_none()
            && (self.parked_workspace.is_some()
                || !matches!(self.worker_artifact, Some(WorkerArtifact::Aot(_))))
            && self.auto_worker_artifact
            && self.allow_worker_artifact_upgrade
        {
            match workspace
                .background_worker_aot_if_ready(&self.dart_binary, &self.worker_executable)
            {
                Ok(Some(aot)) => {
                    let artifact = WorkerArtifact::Aot(aot);
                    if self.worker_artifact.as_ref() != Some(&artifact) {
                        self.worker_artifact = Some(artifact);
                        self.worker_artifact_root = Some(workspace.root().to_path_buf());
                    }
                }
                Ok(None) => {}
                Err(error) => eprintln!(
                    "Rust worker background AOT is not ready; keeping the current worker ({error})"
                ),
            }
        }
        let expected_identity = WorkspaceDispatchIdentity {
            root: workspace.root().to_path_buf(),
            config_digest: config_digest.to_owned(),
            phase_count,
            retained_output_guard: self.retained_output_guard,
            input_restrictions: restrictions.clone(),
            worker_artifact: self.worker_artifact.clone(),
        };
        let parked_workers = match self.parked_workspace.take() {
            Some(parked) if parked.identity == expected_identity => parked.workers,
            Some(parked) => {
                // Context/artifact invalidation was handled by
                // adopt_artifact_context and the background-AOT check above;
                // mismatched parked workers are simply retired.
                for entry in parked.workers {
                    self.retired_metrics.add(entry.worker.metrics());
                }
                Vec::new()
            }
            None => Vec::new(),
        };
        let slot_count = width.max(1).min(self.max_jobs);
        let mut available_seeds =
            Vec::with_capacity(usize::from(preflight_seed.is_some()) + parked_workers.len());
        if let Some(seed) = preflight_seed {
            available_seeds.push(seed);
        }
        available_seeds.extend(parked_workers);
        if available_seeds.len() > self.max_jobs {
            for overflow in available_seeds.drain(self.max_jobs..) {
                self.retired_metrics.add(overflow.worker.metrics());
            }
        }
        let unused_parked = if available_seeds.len() > slot_count {
            available_seeds.split_off(slot_count)
        } else {
            Vec::new()
        };
        let mut slot_seeds: Vec<Option<ParkedWorkspaceWorker>> =
            available_seeds.into_iter().map(Some).collect();
        slot_seeds.resize_with(slot_count, || None);
        let initial_packages = slot_seeds
            .iter()
            .map(|seed| seed.as_ref().and_then(|parked| parked.package.clone()))
            .collect::<Vec<_>>();
        let seeded = slot_seeds.iter().map(Option::is_some).collect::<Vec<_>>();
        let probe_env = env::var("BUILD_RUNNER_ACCELERATOR_POOL_PROBE").ok();
        let adaptive_expansion = adaptive_pool_enabled(probe_env.as_deref());
        let resolver_cap_env = env::var("BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP").ok();
        let resolver_cap = workspace_resolver_cap(
            resolver_cap_env.as_deref(),
            self.max_jobs,
            shared_analysis_cache_enabled(),
        );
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
            restrictions: restrictions.clone(),
            retained_output_guard: self.retained_output_guard,
            asset_digests: self.asset_digests.clone(),
            visibility,
        };
        let (result, outcomes) = thread::scope(|scope| {
            let (completed, completions) = mpsc::channel();
            let mut senders = Vec::with_capacity(slot_count);
            let mut handles = Vec::with_capacity(slot_count);
            for (index, seed) in slot_seeds.into_iter().enumerate() {
                let (sender, receiver) = mpsc::sync_channel(1);
                senders.push(sender);
                let completed = completed.clone();
                let failed_sender = completed.clone();
                let factory = &factory;
                let context = bra_telemetry::capture();
                handles.push(scope.spawn(move || {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        let _context = bra_telemetry::attach(context);
                        run_worker(index, factory, receiver, completed, seed)
                    })) {
                        Ok(outcome) => outcome,
                        Err(payload) => {
                            let error = panic_message(payload);
                            let _ = failed_sender.send(WorkspaceEvent::Failed {
                                worker: index,
                                error: error.clone(),
                            });
                            WorkspaceWorkerOutcome {
                                error: Some(error),
                                ..WorkspaceWorkerOutcome::default()
                            }
                        }
                    }
                }));
            }
            drop(completed);
            let dispatch = WorkspaceDispatch {
                leases: senders,
                completions,
                initial_packages,
                seeded,
                adaptive_expansion,
                resolver_cap,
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
            self.worker_artifact_root = Some(workspace.root().to_path_buf());
        }
        let mut worker_error = None;
        let mut returned_parked = Vec::new();
        for outcome in outcomes {
            match outcome {
                Ok(outcome) => {
                    self.worker_starts += outcome.starts;
                    self.worker_initializes += outcome.initializes;
                    self.worker_package_switches += outcome.package_switches;
                    self.resolver_resets += outcome.resets;
                    self.workspace_reset_metrics.add(outcome.reset_metrics);
                    self.retired_metrics.add(outcome.retired_metrics);
                    if let Some(error) = outcome.error {
                        worker_error.get_or_insert_with(|| io::Error::other(error));
                    }
                    if let Some(parked) = outcome.parked {
                        returned_parked.push(parked);
                    }
                }
                Err(_) => {
                    worker_error.get_or_insert_with(|| {
                        io::Error::other("workspace worker thread panicked")
                    });
                }
            }
        }
        returned_parked.extend(unused_parked);
        self.worker_launch_root = if returned_parked.is_empty() && self.workers.is_empty() {
            None
        } else {
            Some(workspace.root().to_path_buf())
        };
        if returned_parked.len() > self.max_jobs {
            for overflow in returned_parked.drain(self.max_jobs..) {
                self.retired_metrics.add(overflow.worker.metrics());
            }
        }
        if !returned_parked.is_empty() {
            let parked_identity = WorkspaceDispatchIdentity {
                root: workspace.root().to_path_buf(),
                config_digest: config_digest.to_owned(),
                phase_count,
                retained_output_guard: self.retained_output_guard,
                input_restrictions: restrictions,
                worker_artifact: self.worker_artifact.clone(),
            };
            self.parked_workspace = Some(ParkedWorkspacePool {
                identity: parked_identity,
                workers: returned_parked,
            });
        }
        match (result, worker_error) {
            (Err(error), _) | (_, Some(error)) => Err(error),
            (Ok(value), None) => {
                if self.parked_workspace.as_ref().is_some_and(|parked| {
                    parked.workers.iter().any(|entry| entry.package.is_some())
                }) {
                    self.workspace_query_phase_count = Some(phase_count);
                }
                Ok(value)
            }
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
        let result = dispatch::run(
            &mut self.workers,
            worker_count,
            requests.len(),
            || unreachable!("resident dispatch never adds workers"),
            lease_runner(
                workspace,
                requests,
                overlay,
                deleted_overlay,
                visibility,
                package,
            ),
        )
        .map(|(values, _)| values);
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
            if request.post_process || result.status != "success" {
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
fn parse_resolver_worker_cap(raw: Option<&str>) -> Option<usize> {
    let value = raw?;
    match value.parse::<usize>() {
        Ok(0) => Some(usize::MAX),
        Ok(cap) => Some(cap),
        Err(_) => {
            eprintln!("BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP must be an integer; ignoring {value}");
            None
        }
    }
}

fn resolver_worker_cap() -> Option<usize> {
    parse_resolver_worker_cap(
        env::var("BUILD_RUNNER_ACCELERATOR_RESOLVER_CAP")
            .ok()
            .as_deref(),
    )
}

/// Resolves the workspace normal-application participation cap. Extra
/// participants duplicate per-worker analysis warm-up; measured on the
/// synthetic workspace, capping participation at `max(ceil(max_jobs / 2), 2)`
/// (clamped to `max_jobs`, mirroring the single-package default) reduces wall
/// time, CPU, and RSS when the shared analysis cache is enabled. Explicit env
/// overrides the default, `0` lifts the cap (`None`), invalid values warn and
/// fall back to the default, and the shared-cache-disabled path stays uncapped.
fn workspace_resolver_cap(
    raw: Option<&str>,
    max_jobs: usize,
    shared_analysis_cache: bool,
) -> Option<usize> {
    if !shared_analysis_cache {
        return None;
    }
    let cap =
        parse_resolver_worker_cap(raw).unwrap_or_else(|| max_jobs.div_ceil(2).max(2.min(max_jobs)));
    if cap >= max_jobs {
        None
    } else {
        Some(cap.clamp(1, max_jobs))
    }
}

fn lease_runner<'a>(
    workspace: &'a dyn WorkerWorkspace,
    requests: &'a [BuildRequest],
    overlay: &'a BTreeMap<String, Arc<[u8]>>,
    deleted_overlay: &'a BTreeSet<String>,
    visibility: &'a AssetVisibility,
    package: Option<&'a str>,
) -> impl Fn(
    &mut WorkerClient,
    std::ops::Range<usize>,
    Option<std::time::Instant>,
) -> io::Result<Vec<BuildResult>>
+ Sync
+ 'a {
    move |worker, range, queued| {
        let batch = &requests[range];
        let lease = super::request::annotate_batch(
            bra_telemetry::wall::Span::new("worker_lease"),
            batch,
            package,
        );
        if let Some(queued) = queued {
            lease.attribute("queue.wait.us", queued.elapsed().as_micros() as u64);
        }
        worker.build_batch(workspace, batch, overlay, deleted_overlay, visibility)
    }
}

// Resolve whether adaptive pool expansion is enabled from
// `BUILD_RUNNER_ACCELERATOR_POOL_PROBE`. Unset or empty defaults to adaptive
// expansion (ADR 0073); `0`, `off`, `false`, or `none` opt out to eager
// expansion.
fn adaptive_pool_enabled(raw: Option<&str>) -> bool {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("adaptive-v2") => true,
        Some(value)
            if value.eq_ignore_ascii_case("0")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("none") =>
        {
            false
        }
        Some(value) => {
            // An unrecognized value must not silently opt out of the
            // default (a typo would otherwise lose the benefit with no
            // signal); warn once per process and fall back to eager
            // expansion.
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!(
                    "BUILD_RUNNER_ACCELERATOR_POOL_PROBE={value} is not recognized; \
                     using eager expansion (unset for the adaptive default, \
                     or 0/off/false/none to opt out explicitly)"
                );
            });
            false
        }
    }
}

// Post-process actions have no Resolver usage key. Probe them independently
// without changing their participant limit or recording a Resolver hint.
fn probe_batch(requests: &[BuildRequest]) -> bool {
    let Some(first) = requests.first() else {
        return false;
    };
    if first.post_process {
        return requests.iter().all(|r| {
            r.post_process && r.builder == first.builder && r.instance_key == first.instance_key
        });
    }
    homogeneous_resolver_usage_key(requests).is_some()
}

// Compare whole waves of remaining actions with the measured cost of
// starting and initializing each extra process. Additional workers start
// concurrently across up to `parallelism` CPUs, so extra startup cost scales
// with startup waves rather than linearly with extra process count. Prefer
// fewer slots on ties. Resolver setup is process-local, so do not
// extrapolate its cost.
fn adaptive_demand(
    remaining: usize,
    current: usize,
    limit: usize,
    resolver: bool,
    elapsed_us: u128,
    startup_us: u128,
    parallelism: usize,
) -> usize {
    let current = current.max(1).min(limit.max(1));
    if resolver {
        return current;
    }
    let max_slots = remaining.min(limit).max(current);
    let par = parallelism.max(1);
    (current..=max_slots)
        .min_by_key(|&slots| {
            let extra = slots.saturating_sub(current);
            let startup_waves = if extra == 0 { 0 } else { extra.div_ceil(par) };
            elapsed_us
                .saturating_mul(remaining.div_ceil(slots) as u128)
                .saturating_add(startup_us.saturating_mul(startup_waves as u128))
        })
        .unwrap_or(current)
}

// Adaptive expansion applies the Resolver participation limit before
// starting processes; eager expansion requests a worker per queued action
// and lets the pool ceiling cap it.
fn initial_expansion_demand(queued: usize, limit: usize, adaptive: bool) -> usize {
    if adaptive { queued.min(limit) } else { queued }
}

pub(super) fn target_worker_count(max_jobs: usize, request_count: usize) -> usize {
    max_jobs.max(1).min(request_count.max(1))
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.workers.clear();
        self.parked_workspace = None;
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
            |n, cap, adaptive| target_worker_count(4, initial_expansion_demand(n, cap, adaptive));
        assert_eq!(target(10, 1, false), 4);
        assert_eq!(target(10, 1, true), 1);
        assert_eq!(target(10, 2, true), 2);
        assert_eq!(target(3, usize::MAX, true), 3);
        assert_eq!(target(1000, usize::MAX, true), 4);
        assert_eq!(target(usize::MAX, usize::MAX, false), 4);
    }

    #[test]
    fn post_process_probe_does_not_create_resolver_evidence() {
        use crate::tests::build_request;
        let mut requests = [build_request(2, true), build_request(2, true)];
        assert!(probe_batch(&requests));
        assert_eq!(homogeneous_resolver_usage_key(&requests), None);
        requests[1].post_process = false;
        assert!(!probe_batch(&requests));
        requests[0].post_process = false;
        assert!(probe_batch(&requests));
        requests[1].instance_key.push('2');
        assert!(!probe_batch(&requests));
    }

    #[test]
    fn adaptive_accounts_for_parallel_startup_waves_and_current_workers() {
        // Serial startup from 1 worker charges each extra process in full.
        assert_eq!(adaptive_demand(15, 1, 4, true, 90_000, 10_000, 1), 1);
        assert_eq!(adaptive_demand(14, 1, 4, false, 100, 10_000, 1), 1);
        assert_eq!(adaptive_demand(12, 1, 4, false, 15_000, 30_000, 1), 2);
        // With 4-way parallel startup, 1->4 costs 1 startup wave instead of 3.
        assert_eq!(adaptive_demand(12, 1, 4, false, 15_000, 30_000, 4), 4);
        // Post-process phase with 2 resident workers: cheap cleanup stays at 2.
        assert_eq!(adaptive_demand(63, 2, 4, false, 100, 13_000, 2), 2);
        assert_eq!(adaptive_demand(499, 2, 4, false, 100, 13_000, 2), 2);
        // Very large or expensive post-process phase expands to 4 in parallel.
        assert_eq!(adaptive_demand(999, 2, 4, false, 100, 13_000, 2), 4);
        assert_eq!(adaptive_demand(20, 2, 4, false, 5_000, 13_000, 2), 4);
    }

    #[test]
    fn workspace_resolver_cap_defaults_when_shared_cache_enabled_and_honors_overrides() {
        // Default mirrors single-package max(ceil(max_jobs / 2), 2) clamped to max_jobs.
        assert_eq!(workspace_resolver_cap(None, 1, true), None);
        assert_eq!(workspace_resolver_cap(None, 2, true), None);
        assert_eq!(workspace_resolver_cap(None, 3, true), Some(2));
        assert_eq!(workspace_resolver_cap(None, 4, true), Some(2));
        assert_eq!(workspace_resolver_cap(None, 5, true), Some(3));
        assert_eq!(workspace_resolver_cap(None, 8, true), Some(4));

        // Explicit env overrides; 0 or >= max_jobs lifts the cap.
        assert_eq!(workspace_resolver_cap(Some("0"), 8, true), None);
        assert_eq!(workspace_resolver_cap(Some("8"), 8, true), None);
        assert_eq!(workspace_resolver_cap(Some("16"), 8, true), None);
        assert_eq!(workspace_resolver_cap(Some("1"), 1, true), None);
        assert_eq!(workspace_resolver_cap(Some("1"), 2, true), Some(1));
        assert_eq!(workspace_resolver_cap(Some("1"), 8, true), Some(1));
        assert_eq!(workspace_resolver_cap(Some("3"), 8, true), Some(3));

        // Invalid env warns and falls back to the default.
        assert_eq!(workspace_resolver_cap(Some("invalid"), 8, true), Some(4));
        assert_eq!(workspace_resolver_cap(Some("invalid"), 4, true), Some(2));
        assert_eq!(workspace_resolver_cap(Some("invalid"), 2, true), None);

        // Shared-cache-disabled path stays uncapped.
        assert_eq!(workspace_resolver_cap(None, 8, false), None);
        assert_eq!(workspace_resolver_cap(Some("2"), 8, false), None);
        assert_eq!(workspace_resolver_cap(Some("invalid"), 8, false), None);
    }

    #[test]
    fn adaptive_pool_enabled_defaults_on_and_supports_opt_out() {
        assert!(adaptive_pool_enabled(None));
        assert!(adaptive_pool_enabled(Some("")));
        assert!(adaptive_pool_enabled(Some("   ")));
        assert!(adaptive_pool_enabled(Some("adaptive-v2")));
        assert!(!adaptive_pool_enabled(Some("0")));
        assert!(!adaptive_pool_enabled(Some("off")));
        assert!(!adaptive_pool_enabled(Some("OFF")));
        assert!(!adaptive_pool_enabled(Some("false")));
        assert!(!adaptive_pool_enabled(Some("none")));
        assert!(!adaptive_pool_enabled(Some("unknown")));
    }

    fn sample_signature(package: &str) -> PoolSignature {
        PoolSignature {
            root: PathBuf::from("/workspace"),
            package: package.to_owned(),
            config_digest: "digest-a".to_owned(),
            phase_count: 2,
            api_cutoff: BTreeSet::from(["builder_a".to_owned()]),
            retained_output_guard: false,
            input_restrictions: BTreeMap::new(),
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

        let mut other_restrictions = sample_signature("app_b");
        other_restrictions
            .input_restrictions
            .insert("app_b".to_owned(), vec!["lib/**".to_owned()]);
        assert!(!base.differs_only_in_package(&other_restrictions));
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

    #[cfg(unix)]
    #[test]
    fn workspace_dispatch_enables_fingerprint_query_only_on_success() -> io::Result<()> {
        // Seed a preflight-initialized pool whose single worker is /bin/cat:
        // dispatch without leases returns it untouched, and a fingerprint
        // query against it fails at the protocol level, which distinguishes
        // "query attempted" from "empty evidence".
        let seed_pool = |workspace: &crate::test_support::TestWorkspace| -> io::Result<WorkerPool> {
            let mut pool = WorkerPool::start_deferred(workspace, "unused", "unused", 1, false)?;
            let worker = WorkerClient::start(
                workspace,
                "unused",
                "unused",
                &WorkerArtifact::Aot(PathBuf::from("/bin/cat")),
            )?;
            pool.workers.push(worker);
            let signature = PoolSignature {
                root: workspace.root().to_path_buf(),
                package: "app".to_owned(),
                config_digest: "digest".to_owned(),
                phase_count: 2,
                api_cutoff: BTreeSet::new(),
                retained_output_guard: false,
                input_restrictions: BTreeMap::new(),
            };
            pool.initialized = Some(signature.clone());
            pool.preflight_initialization = Some(signature);
            pool.initialized_workers = 1;
            Ok(pool)
        };
        let entries = vec![("app|lib/a.dart".to_owned(), "digest".to_owned())];

        let (_root, workspace) =
            crate::test_support::TempDir::workspace("workspace-query-success", "app")?;
        let mut pool = seed_pool(&workspace)?;
        pool.with_workspace_dispatch(
            &workspace,
            "digest",
            2,
            1,
            &AssetVisibility::default(),
            |_| Ok(()),
        )?;
        assert!(pool.initialized.is_none());
        assert_eq!(pool.initialized_workers, 0);
        assert_eq!(pool.workspace_query_phase_count, Some(2));
        assert!(
            pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())
                .is_err(),
            "query must reach the returned dispatch worker"
        );
        // A failed query retires the broken parked worker and clears capability.
        assert_eq!(pool.workspace_query_phase_count, None);
        assert_eq!(pool.metrics().active_workers, 0);
        assert!(
            pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())?
                .is_empty()
        );

        let (_root, workspace) =
            crate::test_support::TempDir::workspace("workspace-query-retire", "app")?;
        let mut pool = seed_pool(&workspace)?;
        pool.with_workspace_dispatch(
            &workspace,
            "digest",
            2,
            1,
            &AssetVisibility::default(),
            |_| Ok(()),
        )?;
        assert_eq!(pool.workspace_query_phase_count, Some(2));
        // Retiring every worker clears the query capability.
        pool.retire_workers(0);
        assert_eq!(pool.workspace_query_phase_count, None);
        assert_eq!(pool.metrics().active_workers, 0);
        assert!(
            pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())?
                .is_empty()
        );

        let (_root, workspace) =
            crate::test_support::TempDir::workspace("workspace-query-failure", "app")?;
        let mut pool = seed_pool(&workspace)?;
        let result = pool.with_workspace_dispatch(
            &workspace,
            "digest",
            2,
            1,
            &AssetVisibility::default(),
            |_| Err::<(), _>(io::Error::other("controller failed")),
        );
        assert!(result.is_err());
        assert_eq!(pool.workspace_query_phase_count, None);
        assert!(
            pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())?
                .is_empty()
        );
        Ok(())
    }

    #[cfg(unix)]
    mod workspace_residency_tests {
        use super::*;
        use crate::workspace::{
            WorkspaceBaseline, WorkspaceDispatch, WorkspaceEvent, WorkspaceLease,
        };
        use bra_model::protocol::{
            BINARY_BUILD_RESULT_MAGIC, write_binary_frame_with_magic, write_frame,
        };
        use serde_json::Value;
        use std::os::unix::fs::PermissionsExt;

        enum MockReply {
            Init,
            PackageSet {
                package: &'static str,
                preserve_state: bool,
            },
            Reset {
                epoch: u64,
                target: u64,
            },
            Batch {
                dep_graph: Value,
                api_fingerprints: Value,
            },
            Fingerprints(Value),
            Error(&'static str),
        }

        impl MockReply {
            fn empty_batch() -> Self {
                Self::Batch {
                    dep_graph: json!({}),
                    api_fingerprints: json!({}),
                }
            }

            fn boundary(package: &'static str) -> Self {
                Self::PackageSet {
                    package,
                    preserve_state: false,
                }
            }
        }

        fn write_mock_worker_script(path: &Path) -> io::Result<()> {
            std::fs::write(
                path,
                r#"#!/bin/sh
set -eu
spawn=1
while ! mkdir "spawn-$spawn" 2>/dev/null; do
    if [ ! -d "spawn-$spawn" ]; then
        echo "mock worker cannot create spawn marker spawn-$spawn" >&2
        exit 1
    fi
    spawn=$((spawn + 1))
done
step=0
while :; do
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    [ -n "$header" ] || exit 0
    step=$((step + 1))
    set -- $header
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$spawn-$step.json" 2>/dev/null
    cat "response-$spawn-$step.bin"
done
"#,
            )?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            Ok(())
        }

        fn write_spawn_replies(root: &Path, spawn: usize, replies: &[MockReply]) -> io::Result<()> {
            for (index, reply) in replies.iter().enumerate() {
                let step = index + 1;
                let id = step as u64;
                let path = root.join(format!("response-{spawn}-{step}.bin"));
                match reply {
                    MockReply::Init => write_frame(
                        &mut std::fs::File::create(&path)?,
                        &json!({
                            "v": 1,
                            "type": "initialized",
                            "id": id,
                            "accelerator_version": crate::ACCELERATOR_VERSION,
                            "capabilities": [
                                "asset-rpc-binary-read-v1",
                                "build-result-binary-v1",
                                "shared-blocked-assets-v1",
                                "reset-overlay-blob-v1",
                                "asset-digests-v1",
                                "set-package-v1",
                                "package-switch-preserve-state-v1",
                            ],
                        }),
                    )?,
                    MockReply::PackageSet {
                        package,
                        preserve_state,
                    } => write_frame(
                        &mut std::fs::File::create(&path)?,
                        &json!({
                            "v": 1,
                            "type": "package_set",
                            "id": id,
                            "package": package,
                            "preserve_state": preserve_state,
                        }),
                    )?,
                    MockReply::Reset { epoch, target } => write_frame(
                        &mut std::fs::File::create(&path)?,
                        &json!({
                            "v": 1,
                            "type": "reset_resolver",
                            "id": id,
                            "epoch": epoch,
                            "target": target,
                        }),
                    )?,
                    MockReply::Batch {
                        dep_graph,
                        api_fingerprints,
                    } => write_binary_frame_with_magic(
                        &mut std::fs::File::create(&path)?,
                        BINARY_BUILD_RESULT_MAGIC,
                        &json!({
                            "v": 1,
                            "type": "build_batch_result",
                            "id": id,
                            "encoding": "raw",
                            "results": [{
                                "v": 1,
                                "type": "build_result",
                                "id": 0,
                                "status": "success",
                                "encoding": "raw",
                                "outputs": [],
                                "deleted": [],
                                "reads": [],
                                "resolver_reads": [],
                                "resolver_entrypoints": [],
                                "resolver_used": false,
                                "glob_reads": [],
                                "diagnostics": []
                            }],
                            "dep_graph": dep_graph,
                            "api_fingerprints": api_fingerprints,
                        }),
                        &[],
                    )?,
                    MockReply::Fingerprints(results) => write_frame(
                        &mut std::fs::File::create(&path)?,
                        &json!({
                            "v": 1,
                            "type": "api_fingerprints",
                            "id": id,
                            "results": results,
                        }),
                    )?,
                    MockReply::Error(message) => write_frame(
                        &mut std::fs::File::create(&path)?,
                        &json!({
                            "v": 1,
                            "type": "error",
                            "id": id,
                            "error": message,
                        }),
                    )?,
                };
            }
            Ok(())
        }

        fn read_request(root: &Path, spawn: usize, step: usize) -> io::Result<Value> {
            serde_json::from_reader(std::fs::File::open(
                root.join(format!("request-{spawn}-{step}.json")),
            )?)
            .map_err(io::Error::other)
        }

        fn resolve_interned_list(
            root: &Path,
            spawn: usize,
            step: usize,
            field: &str,
        ) -> io::Result<Vec<String>> {
            let mut dict = Vec::new();
            for current in 1..=step {
                let req = read_request(root, spawn, current)?;
                if req["type"] == "initialize" {
                    dict.clear();
                }
                if let Some(added) = req.get("asset_dict_add").and_then(Value::as_array) {
                    for entry in added {
                        dict.push(entry.as_str().expect("string asset").to_owned());
                    }
                }
                if current == step {
                    let values = req[field]
                        .as_array()
                        .expect("array field")
                        .iter()
                        .map(|index| dict[index.as_u64().expect("u64 index") as usize].clone())
                        .collect();
                    return Ok(values);
                }
            }
            unreachable!()
        }

        fn source_baseline(entries: &[(&str, &[u8])]) -> Arc<WorkspaceBaseline> {
            let overlay = entries
                .iter()
                .map(|(asset, bytes)| ((*asset).to_owned(), Arc::from(*bytes)))
                .collect();
            let empty = BTreeSet::new();
            WorkspaceBaseline::new(&overlay, &empty, &empty, &AssetVisibility::default(), &[])
        }

        fn single_request(package: &str, phase: u32) -> Arc<Vec<BuildRequest>> {
            Arc::new(vec![BuildRequest {
                part_phase_index: None,
                builder: format!("{package}:builder"),
                input: format!("{package}|lib/input.dart"),
                outputs: Vec::new(),
                options: serde_json::Map::new(),
                phase,
                instance_key: format!("{package}:default"),
                is_root: true,
                api_cutoff: false,
                post_process: false,
                triggers: Vec::new(),
            }])
        }

        fn run_lease(
            dispatch: &WorkspaceDispatch,
            worker: usize,
            package: &str,
            baseline: &Arc<WorkspaceBaseline>,
        ) -> io::Result<crate::workspace::WorkspaceCompletion> {
            dispatch.send(
                worker,
                WorkspaceLease {
                    trace_context: None,
                    queued: None,
                    application: worker,
                    package: package.to_owned(),
                    requests: single_request(package, 0),
                    range: 0..1,
                    baseline: Arc::clone(baseline),
                },
            )?;
            match dispatch.receive()? {
                WorkspaceEvent::Completed(completion) => Ok(completion),
                WorkspaceEvent::Failed { worker, error } => Err(io::Error::other(format!(
                    "workspace worker {worker} failed: {error}"
                ))),
            }
        }

        #[test]
        fn workspace_dispatch_reuses_parked_workers_preserves_affinity_digests_and_reports()
        -> io::Result<()> {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-reuse-affinity", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            // Spawn 1 serves slot 0 (pkg_a) across both dispatches; spawn 2 serves slot 1 (pkg_b).
            write_spawn_replies(
                &root.0,
                1,
                &[
                    MockReply::Init,
                    MockReply::Batch {
                        dep_graph: json!({"pkg_a|lib/a.dart": ["pkg_a|lib/dep1.dart"]}),
                        api_fingerprints: json!({"pkg_a|lib/a.dart": {"digest": "d1", "fingerprint": "fp1"}}),
                    },
                    MockReply::boundary("pkg_a"),
                    MockReply::Batch {
                        dep_graph: json!({"pkg_a|lib/a.dart": ["pkg_a|lib/dep2.dart"]}),
                        api_fingerprints: json!({"pkg_a|lib/a.dart": {"digest": "d2", "fingerprint": "fp2"}}),
                    },
                ],
            )?;
            write_spawn_replies(
                &root.0,
                2,
                &[
                    MockReply::Init,
                    MockReply::Batch {
                        dep_graph: json!({"pkg_b|lib/b.dart": ["pkg_b|lib/dep1.dart"]}),
                        api_fingerprints: json!({"pkg_b|lib/b.dart": {"digest": "db1", "fingerprint": "fpb1"}}),
                    },
                    MockReply::boundary("pkg_b"),
                    MockReply::Batch {
                        dep_graph: json!({"pkg_b|lib/b.dart": ["pkg_b|lib/dep2.dart"]}),
                        api_fingerprints: json!({"pkg_b|lib/b.dart": {"digest": "db2", "fingerprint": "fpb2"}}),
                    },
                ],
            )?;

            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
            pool.set_asset_digests(BTreeMap::from([(
                "pkg_a|lib/a.dart".to_owned(),
                "d1".to_owned(),
            )]));
            let empty_baseline = source_baseline(&[]);

            let (d1_c0, d1_c1) = pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                2,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(dispatch.initial_packages(), vec![None, None]);
                    let c0 = run_lease(dispatch, 0, "pkg_a", &empty_baseline)?;
                    let c1 = run_lease(dispatch, 1, "pkg_b", &empty_baseline)?;
                    Ok((c0, c1))
                },
            )?;
            assert_eq!(d1_c0.results?.len(), 1);
            assert_eq!(d1_c1.results?.len(), 1);
            assert_eq!(
                d1_c0.dep_graph.get("pkg_a|lib/a.dart"),
                Some(&vec!["pkg_a|lib/dep1.dart".to_owned()])
            );
            assert_eq!(
                d1_c1.dep_graph.get("pkg_b|lib/b.dart"),
                Some(&vec!["pkg_b|lib/dep1.dart".to_owned()])
            );
            assert!(pool.take_dep_graph().is_empty());
            assert!(pool.take_api_fingerprints().is_empty());
            let m1 = pool.metrics();
            assert_eq!(m1.active_workers, 2);
            assert_eq!(m1.worker_starts, 2);
            assert_eq!(m1.worker_initializes, 2);
            assert_eq!(m1.worker_package_switches, 0);

            // Stage updated digests for the second build; both parked workers must receive them.
            pool.set_asset_digests(BTreeMap::from([
                ("pkg_a|lib/a.dart".to_owned(), "d2".to_owned()),
                ("pkg_b|lib/b.dart".to_owned(), "db2".to_owned()),
            ]));

            let (d2_c0, d2_c1) = pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                2,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(
                        dispatch.initial_packages(),
                        vec![Some("pkg_a".to_owned()), Some("pkg_b".to_owned())]
                    );
                    let c0 = run_lease(dispatch, 0, "pkg_a", &empty_baseline)?;
                    let c1 = run_lease(dispatch, 1, "pkg_b", &empty_baseline)?;
                    Ok((c0, c1))
                },
            )?;
            assert_eq!(d2_c0.results?.len(), 1);
            assert_eq!(d2_c1.results?.len(), 1);
            assert_eq!(
                d2_c0.dep_graph.get("pkg_a|lib/a.dart"),
                Some(&vec!["pkg_a|lib/dep2.dart".to_owned()])
            );
            assert_eq!(
                d2_c1.dep_graph.get("pkg_b|lib/b.dart"),
                Some(&vec!["pkg_b|lib/dep2.dart".to_owned()])
            );
            assert_eq!(
                d2_c0
                    .api_fingerprints
                    .get("pkg_a|lib/a.dart")
                    .and_then(|v| v.as_ref())
                    .map(|record| record.fingerprint.as_str()),
                Some("fp2")
            );
            assert!(pool.take_dep_graph().is_empty());
            assert!(pool.take_api_fingerprints().is_empty());

            let m2 = pool.metrics();
            assert_eq!(m2.active_workers, 2);
            assert_eq!(m2.worker_starts, 2);
            assert_eq!(m2.worker_initializes, 2);
            assert_eq!(m2.worker_package_switches, 2);
            assert_eq!(m2.resolver_resets, 0);
            assert!(m2.client.ipc_frames_sent > m1.client.ipc_frames_sent);

            // Both parked workers start dispatch 2 with a non-preserving
            // build-boundary switch carrying the updated digest delta, then
            // send the batch.
            for (spawn, package) in [(1, "pkg_a"), (2, "pkg_b")] {
                let req = read_request(&root.0, spawn, 3)?;
                assert_eq!(req["type"], "set_package");
                assert_eq!(req["package"], package);
                assert_eq!(req["preserve_state"], false);
                assert_eq!(
                    req["asset_digests"],
                    json!({"pkg_a|lib/a.dart": "d2", "pkg_b|lib/b.dart": "db2"})
                );
                assert_eq!(read_request(&root.0, spawn, 4)?["type"], "build_batch");
            }
            assert!(!root.0.join("spawn-3").exists());
            Ok(())
        }

        #[test]
        fn workspace_dispatch_resets_acked_baseline_at_build_boundary() -> io::Result<()> {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-baseline-carry", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;

            let shared = "pkg_a|lib/shared.dart";
            let only_b1 = "pkg_a|lib/only_b1.dart";
            let only_b2 = "pkg_a|lib/only_b2.dart";
            let b1 = source_baseline(&[(shared, b"same"), (only_b1, b"old")]);
            let b2 = source_baseline(&[(shared, b"same"), (only_b2, b"new")]);

            write_spawn_replies(
                &root.0,
                1,
                &[
                    MockReply::Init,
                    MockReply::Reset {
                        epoch: 1,
                        target: b1.id(),
                    },
                    MockReply::empty_batch(),
                    // Dispatch 2: build-boundary switch clears per-build Dart
                    // state, so even the same Arc(b1) is resent from empty.
                    MockReply::boundary("pkg_a"),
                    MockReply::Reset {
                        epoch: 2,
                        target: b1.id(),
                    },
                    MockReply::empty_batch(),
                    // Dispatch 3 likewise diffs from empty, not from b1.
                    MockReply::boundary("pkg_a"),
                    MockReply::Reset {
                        epoch: 3,
                        target: b2.id(),
                    },
                    MockReply::empty_batch(),
                ],
            )?;

            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));

            // Dispatch 1: empty -> b1
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert!(run_lease(dispatch, 0, "pkg_a", &b1)?.results.is_ok());
                    Ok(())
                },
            )?;
            // Dispatch 2: same Arc(b1), resent from empty after the boundary
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                    assert!(run_lease(dispatch, 0, "pkg_a", &b1)?.results.is_ok());
                    Ok(())
                },
            )?;
            assert_eq!(pool.metrics().resolver_resets, 2);

            // Dispatch 3: empty -> b2 after the boundary
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert!(run_lease(dispatch, 0, "pkg_a", &b2)?.results.is_ok());
                    Ok(())
                },
            )?;
            let metrics = pool.metrics();
            assert_eq!(metrics.worker_starts, 1);
            assert_eq!(metrics.worker_initializes, 1);
            assert_eq!(metrics.resolver_resets, 3);
            assert_eq!(metrics.worker_package_switches, 2);
            assert_eq!(metrics.active_workers, 1);

            let boundary = read_request(&root.0, 1, 7)?;
            assert_eq!(boundary["type"], "set_package");
            assert_eq!(boundary["preserve_state"], false);
            let reset2 = read_request(&root.0, 1, 8)?;
            assert_eq!(reset2["type"], "reset_resolver");
            assert_eq!(reset2["epoch"], 3);
            assert_eq!(reset2["base"], 0);
            assert_eq!(reset2["target"], b2.id());
            assert_eq!(
                resolve_interned_list(&root.0, 1, 8, "updated_sources")?,
                vec![only_b2.to_owned(), shared.to_owned()]
            );
            assert!(resolve_interned_list(&root.0, 1, 8, "released_sources")?.is_empty());
            Ok(())
        }

        #[test]
        fn workspace_dispatch_boundary_restores_fresh_empty_and_preflight_stays_fresh()
        -> io::Result<()> {
            // Case A: each build boundary restores a proven fresh-empty
            // context, so distinct empty baselines need no resolver reset.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-sync-empty", "pkg_a")?;
                let executable = root.0.join("worker.sh");
                write_mock_worker_script(&executable)?;
                let empty1 = source_baseline(&[]);
                let empty2 = source_baseline(&[]);
                assert_ne!(empty1.id(), empty2.id());

                write_spawn_replies(
                    &root.0,
                    1,
                    &[
                        MockReply::Init,
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::empty_batch(),
                    ],
                )?;

                let mut pool =
                    WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(executable));

                // Dispatch 1: fresh_empty_context absorbs empty1 -> Reuse (0 resets).
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty1)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().resolver_resets, 0);

                // Dispatch 2: boundary switch, then fresh-empty reuse (0 resets).
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty1)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().resolver_resets, 0);

                // Dispatch 3: distinct empty2 is also absorbed after the boundary.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty2)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().resolver_resets, 0);
                assert_eq!(pool.metrics().worker_package_switches, 2);
                for step in [3, 5] {
                    let boundary = read_request(&root.0, 1, step)?;
                    assert_eq!(boundary["type"], "set_package");
                    assert_eq!(boundary["preserve_state"], false);
                }
            }

            // Case B: preflight seed with 0 leases in dispatch 1 preserves fresh_empty_context
            // into dispatch 2, allowing an empty baseline lease to reuse with 0 resets.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-fresh-empty", "pkg_a")?;
                let executable = root.0.join("worker.sh");
                write_mock_worker_script(&executable)?;
                write_spawn_replies(&root.0, 1, &[MockReply::Init, MockReply::empty_batch()])?;

                let mut pool =
                    WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
                pool.initialize(&workspace, "pkg_a", "cfg-1", 2, &BTreeSet::new())?;
                pool.mark_preflight_initialization();

                // Dispatch 1: 0 leases sent; preflight worker stays parked with fresh_empty_context.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                        Ok(())
                    },
                )?;

                // Dispatch 2: empty baseline lease reuses fresh_empty_context without reset.
                let empty = source_baseline(&[]);
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                let metrics = pool.metrics();
                assert_eq!(metrics.worker_starts, 1);
                assert_eq!(metrics.worker_initializes, 1);
                assert_eq!(metrics.resolver_resets, 0);
                assert_eq!(read_request(&root.0, 1, 2)?["type"], "build_batch");
            }
            Ok(())
        }

        #[test]
        fn workspace_dispatch_retires_parked_workers_on_every_identity_mismatch() -> io::Result<()>
        {
            #[derive(Clone, Copy)]
            enum Mismatch {
                ConfigDigest,
                PhaseCount,
                RetainedOutputGuard,
                InputRestrictions,
                WorkerArtifact,
                WorkspaceRoot,
            }

            for axis in [
                Mismatch::ConfigDigest,
                Mismatch::PhaseCount,
                Mismatch::RetainedOutputGuard,
                Mismatch::InputRestrictions,
                Mismatch::WorkerArtifact,
                Mismatch::WorkspaceRoot,
            ] {
                let (root_a, mut workspace_a) =
                    crate::test_support::TempDir::workspace("ws-mismatch-a", "pkg_a")?;
                let (root_b, workspace_b) =
                    crate::test_support::TempDir::workspace("ws-mismatch-b", "pkg_a")?;
                let worker_a = root_a.0.join("worker-a.sh");
                let worker_b = root_a.0.join("worker-b.sh");
                write_mock_worker_script(&worker_a)?;
                write_mock_worker_script(&worker_b)?;

                let b1 = source_baseline(&[("pkg_a|lib/a.dart", b"v1")]);
                let b2 = source_baseline(&[("pkg_a|lib/b.dart", b"v2")]);
                write_spawn_replies(
                    &root_a.0,
                    1,
                    &[
                        MockReply::Init,
                        MockReply::Reset {
                            epoch: 1,
                            target: b1.id(),
                        },
                        MockReply::empty_batch(),
                    ],
                )?;
                let second_root = if matches!(axis, Mismatch::WorkspaceRoot) {
                    &root_b.0
                } else {
                    &root_a.0
                };
                let second_spawn = if matches!(axis, Mismatch::WorkspaceRoot) {
                    1
                } else {
                    2
                };
                write_spawn_replies(
                    second_root,
                    second_spawn,
                    &[
                        MockReply::Init,
                        MockReply::Reset {
                            epoch: 1,
                            target: b2.id(),
                        },
                        MockReply::empty_batch(),
                    ],
                )?;

                let mut pool =
                    WorkerPool::start_deferred(&workspace_a, "unused", "unused", 1, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(worker_a));

                pool.with_workspace_dispatch(
                    &workspace_a,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &b1)?.results.is_ok());
                        Ok(())
                    },
                )?;
                let before = pool.metrics();
                assert_eq!(before.worker_starts, 1);
                assert_eq!(before.active_workers, 1);

                let mut next_config = "cfg-1";
                let mut next_phases = 2;
                match axis {
                    Mismatch::ConfigDigest => next_config = "cfg-2",
                    Mismatch::PhaseCount => next_phases = 3,
                    Mismatch::RetainedOutputGuard => pool.set_retained_output_guard(true),
                    Mismatch::InputRestrictions => {
                        workspace_a
                            .input_restrictions
                            .insert("pkg_a".to_owned(), vec!["lib/**".to_owned()]);
                    }
                    Mismatch::WorkerArtifact => {
                        pool.worker_artifact = Some(WorkerArtifact::Aot(worker_b));
                    }
                    Mismatch::WorkspaceRoot => {}
                }
                let next_workspace = if matches!(axis, Mismatch::WorkspaceRoot) {
                    &workspace_b
                } else {
                    &workspace_a
                };

                pool.with_workspace_dispatch(
                    next_workspace,
                    next_config,
                    next_phases,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.initial_packages(), vec![None]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &b2)?.results.is_ok());
                        Ok(())
                    },
                )?;
                let after = pool.metrics();
                assert_eq!(after.worker_starts, 2);
                assert_eq!(after.worker_initializes, 2);
                assert_eq!(after.active_workers, 1);
                assert!(after.client.ipc_frames_sent > before.client.ipc_frames_sent);
                // The replacement worker started fresh: initialize, then reset from base 0.
                assert_eq!(
                    read_request(second_root, second_spawn, 1)?["type"],
                    "initialize"
                );
                let reset = read_request(second_root, second_spawn, 2)?;
                assert_eq!(reset["type"], "reset_resolver");
                assert_eq!(reset["base"], 0);
                assert_eq!(reset["target"], b2.id());
            }
            Ok(())
        }

        #[test]
        fn workspace_dispatch_handles_controller_failure_panic_and_worker_retirement()
        -> io::Result<()> {
            // Case A & B: controller Err and panic preserve healthy worker state and never
            // poison the next dispatch, while clearing fingerprint query capability.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-controller-fail", "pkg_a")?;
                let executable = root.0.join("worker.sh");
                write_mock_worker_script(&executable)?;
                let b1 = source_baseline(&[("pkg_a|lib/a.dart", b"v1")]);
                let b2 =
                    source_baseline(&[("pkg_a|lib/a.dart", b"v1"), ("pkg_a|lib/b.dart", b"v2")]);
                write_spawn_replies(
                    &root.0,
                    1,
                    &[
                        MockReply::Init,
                        MockReply::Reset {
                            epoch: 1,
                            target: b1.id(),
                        },
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::Reset {
                            epoch: 2,
                            target: b2.id(),
                        },
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::Reset {
                            epoch: 3,
                            target: b2.id(),
                        },
                        MockReply::empty_batch(),
                    ],
                )?;

                let mut pool =
                    WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(executable));

                let err = pool
                    .with_workspace_dispatch(
                        &workspace,
                        "cfg-1",
                        2,
                        1,
                        &AssetVisibility::default(),
                        |dispatch| {
                            assert!(run_lease(dispatch, 0, "pkg_a", &b1)?.results.is_ok());
                            Err::<(), _>(io::Error::other("builder failed"))
                        },
                    )
                    .unwrap_err();
                assert!(err.to_string().contains("builder failed"));
                assert_eq!(pool.workspace_query_phase_count, None);
                assert_eq!(pool.metrics().active_workers, 1);

                // Dispatch 2: controller panics after completing a healthy lease on b2.
                let panic_err = pool
                    .with_workspace_dispatch(
                        &workspace,
                        "cfg-1",
                        2,
                        1,
                        &AssetVisibility::default(),
                        |dispatch| -> io::Result<()> {
                            assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                            assert!(run_lease(dispatch, 0, "pkg_a", &b2)?.results.is_ok());
                            panic!("controller boom");
                        },
                    )
                    .unwrap_err();
                assert!(
                    panic_err
                        .to_string()
                        .contains("workspace controller panicked")
                );
                assert_eq!(pool.workspace_query_phase_count, None);

                // Dispatch 3 succeeds on the same worker without extra starts; the
                // boundary switch clears report ledgers from failed dispatches.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &b2)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.workspace_query_phase_count, Some(2));
                assert_eq!(pool.metrics().worker_starts, 1);
                let reset2 = read_request(&root.0, 1, 5)?;
                assert_eq!(reset2["epoch"], 2);
                assert_eq!(reset2["base"], 0);
                assert_eq!(reset2["target"], b2.id());
                let reset3 = read_request(&root.0, 1, 8)?;
                assert_eq!(reset3["epoch"], 3);
                assert_eq!(reset3["base"], 0);
                assert_eq!(reset3["target"], b2.id());
            }

            // Case C: worker protocol error retires ONLY the failed worker; its healthy peer
            // remains parked and the next dispatch spawns a clean replacement.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-worker-retire", "pkg_a")?;
                let executable = root.0.join("worker.sh");
                write_mock_worker_script(&executable)?;
                let empty = source_baseline(&[]);
                let b1 = source_baseline(&[("pkg_b|lib/b.dart", b"b1")]);
                let b2 =
                    source_baseline(&[("pkg_b|lib/b.dart", b"b1"), ("pkg_b|lib/c.dart", b"c")]);

                // Spawn 1 (slot 0, pkg_a): succeeds dispatch 1, fails reset in dispatch 2 -> retired.
                write_spawn_replies(
                    &root.0,
                    1,
                    &[
                        MockReply::Init,
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::Error("reset rejected"),
                    ],
                )?;
                // Spawn 2 (slot 1, pkg_b): succeeds dispatch 1, succeeds dispatch 2 (at b1),
                // reused in slot 0 of dispatch 3 (boundary, then empty -> b2).
                write_spawn_replies(
                    &root.0,
                    2,
                    &[
                        MockReply::Init,
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_b"),
                        MockReply::Reset {
                            epoch: 2,
                            target: b1.id(),
                        },
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_b"),
                        MockReply::Reset {
                            epoch: 3,
                            target: b2.id(),
                        },
                        MockReply::empty_batch(),
                    ],
                )?;
                // Spawn 3: fresh replacement for slot 1 in dispatch 3.
                write_spawn_replies(&root.0, 3, &[MockReply::Init, MockReply::empty_batch()])?;

                let mut pool =
                    WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(executable));

                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        assert!(run_lease(dispatch, 1, "pkg_b", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                let frames_after_d1 = pool.metrics().client.ipc_frames_sent;

                let err = pool
                    .with_workspace_dispatch(
                        &workspace,
                        "cfg-1",
                        2,
                        2,
                        &AssetVisibility::default(),
                        |dispatch| {
                            assert!(run_lease(dispatch, 1, "pkg_b", &b1)?.results.is_ok());
                            let failed = run_lease(dispatch, 0, "pkg_a", &b1)?;
                            failed.results?;
                            Ok(())
                        },
                    )
                    .unwrap_err();
                assert!(err.to_string().contains("worker resolver reset failed"));
                assert_eq!(pool.workspace_query_phase_count, None);
                let after_fail = pool.metrics();
                assert_eq!(after_fail.active_workers, 1);
                assert_eq!(after_fail.worker_starts, 2);
                assert!(after_fail.client.ipc_frames_sent > frames_after_d1);

                // Dispatch 3: surviving pkg_b worker is in slot 0, fresh worker starts in slot 1.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(
                            dispatch.initial_packages(),
                            vec![Some("pkg_b".to_owned()), None]
                        );
                        assert!(run_lease(dispatch, 0, "pkg_b", &b2)?.results.is_ok());
                        assert!(run_lease(dispatch, 1, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                let final_metrics = pool.metrics();
                assert_eq!(final_metrics.active_workers, 2);
                assert_eq!(final_metrics.worker_starts, 3);
                assert_eq!(final_metrics.worker_initializes, 3);
                assert_eq!(pool.workspace_query_phase_count, Some(2));
                // Surviving spawn 2 crossed the boundary and resent from
                // empty, never re-initialized.
                let survivor_reset = read_request(&root.0, 2, 7)?;
                assert_eq!(survivor_reset["type"], "reset_resolver");
                assert_eq!(survivor_reset["epoch"], 3);
                assert_eq!(survivor_reset["base"], 0);
                assert_eq!(survivor_reset["target"], b2.id());
                // Replacement spawn 3 started with initialize.
                assert_eq!(read_request(&root.0, 3, 1)?["type"], "initialize");
            }
            Ok(())
        }

        #[test]
        fn workspace_dispatch_width_shrink_grow_and_max_jobs_bound() -> io::Result<()> {
            // jobs = 1: width > 1 is clamped to 1 and consecutive dispatches reuse the worker.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-jobs-1", "pkg_a")?;
                let executable = root.0.join("worker.sh");
                write_mock_worker_script(&executable)?;
                write_spawn_replies(
                    &root.0,
                    1,
                    &[
                        MockReply::Init,
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::empty_batch(),
                    ],
                )?;
                let mut pool =
                    WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
                let empty = source_baseline(&[]);

                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    1,
                    3,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.worker_count(), 1);
                        assert_eq!(dispatch.initial_packages(), vec![None]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    1,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.worker_count(), 1);
                        assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().worker_starts, 1);
                assert_eq!(pool.metrics().active_workers, 1);
            }

            // jobs = 3: width 2 -> shrink to 1 (keeps unused worker resident) -> grow to 3
            // -> clamped width 5 (bounded by max_jobs = 3).
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-width-changes", "pkg_a")?;
                let executable = root.0.join("worker.sh");
                write_mock_worker_script(&executable)?;
                write_spawn_replies(
                    &root.0,
                    1,
                    &[
                        MockReply::Init,
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_a"),
                        MockReply::empty_batch(),
                    ],
                )?;
                write_spawn_replies(
                    &root.0,
                    2,
                    &[
                        MockReply::Init,
                        MockReply::empty_batch(),
                        MockReply::boundary("pkg_b"),
                        MockReply::empty_batch(),
                    ],
                )?;
                write_spawn_replies(&root.0, 3, &[MockReply::Init, MockReply::empty_batch()])?;

                let mut pool =
                    WorkerPool::start_deferred(&workspace, "unused", "unused", 3, false)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
                let empty = source_baseline(&[]);

                // Dispatch 1 (width 2): start pkg_a, pkg_b.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.worker_count(), 2);
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        assert!(run_lease(dispatch, 1, "pkg_b", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().active_workers, 2);
                assert_eq!(pool.metrics().worker_starts, 2);

                // Dispatch 2 (shrink to width 1): reuses pkg_a, keeps pkg_b parked unused.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.worker_count(), 1);
                        assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().active_workers, 2);
                assert_eq!(pool.metrics().worker_starts, 2);

                // Dispatch 3 (grow to width 3): reuses pkg_a & pkg_b, starts pkg_c lazily.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    3,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.worker_count(), 3);
                        assert_eq!(
                            dispatch.initial_packages(),
                            vec![Some("pkg_a".to_owned()), Some("pkg_b".to_owned()), None]
                        );
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        assert!(run_lease(dispatch, 1, "pkg_b", &empty)?.results.is_ok());
                        assert!(run_lease(dispatch, 2, "pkg_c", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().active_workers, 3);
                assert_eq!(pool.metrics().worker_starts, 3);
                assert_eq!(pool.metrics().worker_package_switches, 3);

                // Dispatch 4 (width 5 clamped to max_jobs = 3): all 3 parked workers exposed.
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    5,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.worker_count(), 3);
                        assert_eq!(
                            dispatch.initial_packages(),
                            vec![
                                Some("pkg_a".to_owned()),
                                Some("pkg_b".to_owned()),
                                Some("pkg_c".to_owned()),
                            ]
                        );
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.metrics().active_workers, 3);
                assert_eq!(pool.metrics().worker_starts, 3);
            }
            Ok(())
        }

        #[test]
        fn workspace_dispatch_preflight_seed_and_ordinary_initialize_retire_boundary()
        -> io::Result<()> {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-preflight-boundary", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            let empty = source_baseline(&[]);

            // Spawns 1 & 2: parked in dispatch 1 (pkg_a, pkg_b).
            write_spawn_replies(&root.0, 1, &[MockReply::Init, MockReply::empty_batch()])?;
            write_spawn_replies(&root.0, 2, &[MockReply::Init, MockReply::empty_batch()])?;
            // Spawn 3: created by ordinary initialize() (e.g. cutoff preflight), then reused
            // as preflight seed in dispatch 2.
            write_spawn_replies(
                &root.0,
                3,
                &[
                    MockReply::Init,
                    MockReply::Fingerprints(json!({
                        "pkg_a|lib/a.dart": {"fingerprint": "fp-preflight", "deps": []}
                    })),
                    MockReply::empty_batch(),
                ],
            )?;
            // Spawn 4: lazily started in slot 1 of dispatch 2.
            write_spawn_replies(&root.0, 4, &[MockReply::Init, MockReply::empty_batch()])?;

            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));

            // Dispatch 1 parks 2 heterogeneous workspace workers.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                2,
                &AssetVisibility::default(),
                |dispatch| {
                    assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                    assert!(run_lease(dispatch, 1, "pkg_b", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            let m_after_d1 = pool.metrics();
            assert_eq!(m_after_d1.active_workers, 2);
            assert_eq!(pool.workspace_query_phase_count, Some(2));

            // Ordinary initialize() explicitly retires parked workspace workers rather than
            // leaving heterogeneous workspace state in self.workers, while preserving metrics.
            pool.initialize(&workspace, "pkg_c", "cfg-1", 2, &BTreeSet::new())?;
            assert!(pool.parked_workspace.is_none());
            assert_eq!(pool.workspace_query_phase_count, None);
            assert_eq!(pool.metrics().active_workers, 1);
            assert_eq!(pool.metrics().worker_starts, 3);
            assert!(pool.metrics().client.ipc_frames_sent > m_after_d1.client.ipc_frames_sent);

            let evidence = pool.api_fingerprint_query(
                &workspace,
                &[("pkg_a|lib/a.dart".to_owned(), "d1".to_owned())],
                &AssetVisibility::default(),
            )?;
            assert_eq!(
                evidence["pkg_a|lib/a.dart"].fingerprint.as_deref(),
                Some("fp-preflight")
            );
            pool.mark_preflight_initialization();

            // Dispatch 2 consumes the preflight seed in slot 0 and starts slot 1 lazily.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                2,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(
                        dispatch.initial_packages(),
                        vec![Some("pkg_c".to_owned()), None]
                    );
                    assert!(run_lease(dispatch, 0, "pkg_c", &empty)?.results.is_ok());
                    assert!(run_lease(dispatch, 1, "pkg_b", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            let m_after_d2 = pool.metrics();
            assert_eq!(m_after_d2.active_workers, 2);
            assert_eq!(m_after_d2.worker_starts, 4);
            assert_eq!(m_after_d2.worker_initializes, 4);
            assert_eq!(m_after_d2.worker_package_switches, 0);
            assert_eq!(pool.workspace_query_phase_count, Some(2));
            Ok(())
        }

        #[test]
        fn workspace_dispatch_artifact_context_survives_worker_retirement() -> io::Result<()> {
            // Last parked worker fails: the next config must resolve a fresh
            // automatically selected artifact instead of reusing the stale one.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-artifact-tombstone", "pkg_a")?;
                let worker_a = root.0.join("worker-a.sh");
                let worker_b = root.0.join("worker-b.sh");
                write_mock_worker_script(&worker_a)?;
                write_mock_worker_script(&worker_b)?;
                write_spawn_replies(
                    &root.0,
                    1,
                    &[MockReply::Init, MockReply::Error("batch failed")],
                )?;
                write_spawn_replies(&root.0, 2, &[MockReply::Init, MockReply::empty_batch()])?;
                workspace
                    .resolved_artifacts
                    .lock()
                    .unwrap()
                    .push_back(WorkerArtifact::Aot(worker_b.clone()));
                let empty = source_baseline(&[]);
                let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, true)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(worker_a));
                assert!(
                    pool.with_workspace_dispatch(
                        &workspace,
                        "cfg-1",
                        2,
                        1,
                        &AssetVisibility::default(),
                        |dispatch| {
                            run_lease(dispatch, 0, "pkg_a", &empty)?.results?;
                            Ok(())
                        },
                    )
                    .is_err()
                );
                assert_eq!(pool.metrics().active_workers, 0);
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-2",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.worker_artifact, Some(WorkerArtifact::Aot(worker_b)));
                assert_eq!(pool.metrics().worker_starts, 2);
            }

            // Ordinary initialize() for a different config after retiring
            // parked workers likewise resolves a fresh artifact.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-artifact-initialize", "pkg_a")?;
                let worker_a = root.0.join("worker-a.sh");
                let worker_b = root.0.join("worker-b.sh");
                write_mock_worker_script(&worker_a)?;
                write_mock_worker_script(&worker_b)?;
                write_spawn_replies(&root.0, 1, &[MockReply::Init, MockReply::empty_batch()])?;
                write_spawn_replies(&root.0, 2, &[MockReply::Init])?;
                workspace
                    .resolved_artifacts
                    .lock()
                    .unwrap()
                    .push_back(WorkerArtifact::Aot(worker_b.clone()));
                let empty = source_baseline(&[]);
                let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, true)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(worker_a));
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                pool.initialize(&workspace, "pkg_c", "cfg-2", 2, &BTreeSet::new())?;
                assert_eq!(pool.worker_artifact, Some(WorkerArtifact::Aot(worker_b)));
                assert_eq!(pool.metrics().worker_starts, 2);
                assert!(pool.parked_workspace.is_none());
            }

            // Background AOT becoming ready retires parked workers and the
            // replacement starts from the AOT artifact.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-artifact-aot", "pkg_a")?;
                let worker_a = root.0.join("worker-a.sh");
                let worker_b = root.0.join("worker-b.sh");
                write_mock_worker_script(&worker_a)?;
                write_mock_worker_script(&worker_b)?;
                write_spawn_replies(&root.0, 1, &[MockReply::Init, MockReply::empty_batch()])?;
                write_spawn_replies(&root.0, 2, &[MockReply::Init, MockReply::empty_batch()])?;
                let empty = source_baseline(&[]);
                let mut pool = WorkerPool::start_deferred(
                    &workspace,
                    worker_a.to_str().unwrap(),
                    "unused",
                    1,
                    true,
                )?;
                pool.worker_artifact = Some(WorkerArtifact::Script);
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                *workspace.background_aot.lock().unwrap() = Some(worker_b.clone());
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert_eq!(dispatch.initial_packages(), vec![None]);
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.worker_artifact, Some(WorkerArtifact::Aot(worker_b)));
                assert_eq!(pool.metrics().worker_starts, 2);
            }

            // A pinned artifact that still validates is kept across a config
            // change; once it no longer validates, a fresh one is resolved.
            {
                let (root, workspace) =
                    crate::test_support::TempDir::workspace("ws-artifact-pinned", "pkg_a")?;
                let worker_a = root.0.join("worker-a.sh");
                let worker_b = root.0.join("worker-b.sh");
                write_mock_worker_script(&worker_a)?;
                write_mock_worker_script(&worker_b)?;
                write_spawn_replies(&root.0, 1, &[MockReply::Init, MockReply::empty_batch()])?;
                write_spawn_replies(&root.0, 2, &[MockReply::Init, MockReply::empty_batch()])?;
                write_spawn_replies(&root.0, 3, &[MockReply::Init, MockReply::empty_batch()])?;
                let empty = source_baseline(&[]);
                let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, true)?;
                pool.worker_artifact = Some(WorkerArtifact::Aot(worker_a.clone()));
                pool.pin_worker_artifact();
                for config in ["cfg-1", "cfg-2"] {
                    pool.with_workspace_dispatch(
                        &workspace,
                        config,
                        2,
                        1,
                        &AssetVisibility::default(),
                        |dispatch| {
                            assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                            Ok(())
                        },
                    )?;
                }
                assert_eq!(
                    pool.worker_artifact,
                    Some(WorkerArtifact::Aot(worker_a.clone()))
                );
                workspace
                    .pinned_current
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                workspace
                    .resolved_artifacts
                    .lock()
                    .unwrap()
                    .push_back(WorkerArtifact::Aot(worker_b.clone()));
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-3",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        Ok(())
                    },
                )?;
                assert_eq!(pool.worker_artifact, Some(WorkerArtifact::Aot(worker_b)));
                assert_eq!(pool.metrics().worker_starts, 3);
            }
            Ok(())
        }

        #[test]
        fn workspace_dispatch_preflight_seed_defers_background_aot_promotion() -> io::Result<()> {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-preflight-aot", "pkg_a")?;
            let worker_a = root.0.join("worker-a.sh");
            let worker_b = root.0.join("worker-b.sh");
            write_mock_worker_script(&worker_a)?;
            write_mock_worker_script(&worker_b)?;
            write_spawn_replies(&root.0, 1, &[MockReply::Init, MockReply::empty_batch()])?;
            write_spawn_replies(&root.0, 2, &[MockReply::Init, MockReply::empty_batch()])?;
            *workspace.background_aot.lock().unwrap() = Some(worker_b.clone());
            let empty = source_baseline(&[]);
            let mut pool = WorkerPool::start_deferred(
                &workspace,
                worker_a.to_str().unwrap(),
                "unused",
                1,
                true,
            )?;
            pool.worker_artifact = Some(WorkerArtifact::Script);
            pool.initialize(&workspace, "pkg_a", "cfg-1", 2, &BTreeSet::new())?;
            pool.mark_preflight_initialization();

            // Dispatch consuming the preflight seed must not promote the
            // artifact underneath it; the parked identity stays Script.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            assert_eq!(pool.worker_artifact, Some(WorkerArtifact::Script));
            assert_eq!(
                pool.parked_workspace
                    .as_ref()
                    .map(|parked| parked.identity.worker_artifact.clone()),
                Some(Some(WorkerArtifact::Script))
            );
            assert_eq!(pool.metrics().worker_starts, 1);

            // The next dispatch promotes to AOT and replaces the parked worker.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(dispatch.initial_packages(), vec![None]);
                    assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            assert_eq!(pool.worker_artifact, Some(WorkerArtifact::Aot(worker_b)));
            assert_eq!(pool.metrics().worker_starts, 2);
            Ok(())
        }

        #[test]
        fn pool_initialize_restarts_when_input_restrictions_change() -> io::Result<()> {
            let (root, mut workspace) =
                crate::test_support::TempDir::workspace("ws-restrictions", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            write_spawn_replies(&root.0, 1, &[MockReply::Init])?;
            write_spawn_replies(&root.0, 2, &[MockReply::Init])?;
            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, true)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
            pool.pin_worker_artifact();
            pool.initialize(&workspace, "pkg_a", "cfg-1", 2, &BTreeSet::new())?;
            workspace.input_restrictions =
                BTreeMap::from([("pkg_a".to_owned(), vec!["lib/**".to_owned()])]);
            pool.initialize(&workspace, "pkg_a", "cfg-1", 2, &BTreeSet::new())?;
            assert_eq!(pool.metrics().worker_starts, 2);
            assert_eq!(read_request(&root.0, 2, 1)?["type"], "initialize");
            assert_eq!(
                read_request(&root.0, 2, 1)?["input_restrictions"],
                json!({"pkg_a": ["lib/**"]})
            );
            Ok(())
        }

        #[test]
        fn workspace_dispatch_fingerprint_query_succeeds_across_consecutive_dispatches()
        -> io::Result<()> {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-query-consecutive", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            write_spawn_replies(
                &root.0,
                1,
                &[
                    MockReply::Init,
                    MockReply::empty_batch(),
                    MockReply::Fingerprints(json!({
                        "pkg_a|lib/a.dart": {"fingerprint": "fp-1", "deps": ["pkg_a|lib/b.dart"]}
                    })),
                    MockReply::boundary("pkg_a"),
                    MockReply::empty_batch(),
                    MockReply::Fingerprints(json!({
                        "pkg_a|lib/a.dart": {"fingerprint": "fp-2", "deps": []}
                    })),
                ],
            )?;

            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, false)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
            let empty = source_baseline(&[]);
            let entries = vec![("pkg_a|lib/a.dart".to_owned(), "d1".to_owned())];

            // Dispatch 1 succeeds -> fingerprint query returns fp-1.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            let q1 =
                pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())?;
            assert_eq!(q1["pkg_a|lib/a.dart"].fingerprint.as_deref(), Some("fp-1"));
            assert_eq!(
                q1["pkg_a|lib/a.dart"].deps,
                Some(vec!["pkg_a|lib/b.dart".to_owned()])
            );

            // Dispatch 2 reuses the same parked worker -> fingerprint query returns fp-2.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                2,
                1,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(dispatch.initial_packages(), vec![Some("pkg_a".to_owned())]);
                    assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            assert_eq!(pool.metrics().worker_starts, 1);
            let q2 =
                pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())?;
            assert_eq!(q2["pkg_a|lib/a.dart"].fingerprint.as_deref(), Some("fp-2"));

            // Dispatch 3 fails -> fingerprint query returns empty (no IPC sent).
            assert!(
                pool.with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    2,
                    1,
                    &AssetVisibility::default(),
                    |_| Err::<(), _>(io::Error::other("controller failed")),
                )
                .is_err()
            );
            assert!(
                pool.api_fingerprint_query(&workspace, &entries, &AssetVisibility::default())?
                    .is_empty()
            );
            assert_eq!(pool.metrics().active_workers, 1);
            Ok(())
        }

        #[test]
        fn pool_prepare_launch_root_is_not_reused_for_another_root() -> io::Result<()> {
            let (root, mut workspace) =
                crate::test_support::TempDir::workspace("pool-launch-root", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            let executable_b = root.0.join("worker-b.sh");
            write_mock_worker_script(&executable_b)?;
            let executable_c = root.0.join("worker-c.sh");
            write_mock_worker_script(&executable_c)?;
            let root_a = root.0.join("a");
            let root_b = root.0.join("b");
            let root_c = root.0.join("c");
            for dir in [&root_a, &root_b, &root_c] {
                std::fs::create_dir_all(dir)?;
            }
            write_spawn_replies(&root_a, 1, &[MockReply::Init])?;
            write_spawn_replies(&root_b, 1, &[MockReply::Init])?;
            write_spawn_replies(&root_c, 1, &[MockReply::Init])?;

            workspace.root = root_a.clone();
            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, true)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable.clone()));
            pool.initialize(&workspace, "pkg_a", "cfg", 1, &BTreeSet::new())?;
            pool.resolver_usage.insert(
                ("pkg_a:builder".to_owned(), "pkg_a:default".to_owned()),
                true,
            );

            // Preparing another root invalidates the automatic artifact and
            // starts an uninitialized process in that root.
            workspace.root = root_b.clone();
            workspace.input_restrictions =
                BTreeMap::from([("pkg_a".to_owned(), vec!["lib/**".to_owned()])]);
            workspace
                .resolved_artifacts
                .lock()
                .unwrap()
                .push_back(WorkerArtifact::Aot(executable_b.clone()));
            pool.prepare_for_requests(&workspace, 1)?;
            assert_eq!(pool.worker_launch_root.as_deref(), Some(root_b.as_path()));
            assert_eq!(
                pool.worker_artifact,
                Some(WorkerArtifact::Aot(executable_b.clone()))
            );
            assert_eq!(pool.worker_artifact_root.as_deref(), Some(root_b.as_path()));
            assert!(pool.resolver_usage.is_empty());
            // Initializing the prepared root preserves its process and artifact.
            pool.initialize(&workspace, "pkg_a", "cfg", 1, &BTreeSet::new())?;
            assert_eq!(pool.metrics().worker_starts, 2);
            pool.resolver_usage.insert(
                ("pkg_a:builder".to_owned(), "pkg_a:default".to_owned()),
                true,
            );

            // Initializing a third root must restart in that root instead of
            // sending its handshake to the process prepared in root B.
            workspace.root = root_c.clone();
            workspace
                .resolved_artifacts
                .lock()
                .unwrap()
                .push_back(WorkerArtifact::Aot(executable_c.clone()));
            pool.initialize(&workspace, "pkg_a", "cfg", 1, &BTreeSet::new())?;
            assert_eq!(pool.metrics().worker_starts, 3);
            assert_eq!(pool.worker_launch_root.as_deref(), Some(root_c.as_path()));
            // The artifact resolved for root B must not be reused for root C.
            assert_eq!(
                pool.worker_artifact,
                Some(WorkerArtifact::Aot(executable_c.clone()))
            );
            assert_eq!(pool.worker_artifact_root.as_deref(), Some(root_c.as_path()));
            assert!(pool.resolver_usage.is_empty());
            let request = read_request(&root_c, 1, 1)?;
            assert_eq!(request["type"], "initialize");
            assert_eq!(request["root"], root_c.to_string_lossy().as_ref());
            Ok(())
        }

        #[test]
        fn pool_prepare_artifact_is_not_reused_for_another_root() -> io::Result<()> {
            let (root, mut workspace) =
                crate::test_support::TempDir::workspace("pool-artifact-root", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            let executable_b = root.0.join("worker-b.sh");
            write_mock_worker_script(&executable_b)?;
            let executable_c = root.0.join("worker-c.sh");
            write_mock_worker_script(&executable_c)?;
            let root_a = root.0.join("a");
            let root_b = root.0.join("b");
            let root_c = root.0.join("c");
            for dir in [&root_a, &root_b, &root_c] {
                std::fs::create_dir_all(dir)?;
            }
            write_spawn_replies(&root_a, 1, &[MockReply::Init])?;
            write_spawn_replies(&root_c, 1, &[MockReply::Init])?;

            workspace.root = root_a.clone();
            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 1, true)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable.clone()));
            pool.initialize(&workspace, "pkg_a", "cfg", 1, &BTreeSet::new())?;

            // Prepare root B without initializing it: preparation resolves
            // B's artifact and starts an uninitialized B process, leaving no
            // initialization context for B.
            workspace.root = root_b.clone();
            workspace.input_restrictions =
                BTreeMap::from([("pkg_a".to_owned(), vec!["lib/**".to_owned()])]);
            workspace
                .resolved_artifacts
                .lock()
                .unwrap()
                .push_back(WorkerArtifact::Aot(executable_b.clone()));
            pool.prepare_for_requests(&workspace, 1)?;
            assert_eq!(
                pool.worker_artifact,
                Some(WorkerArtifact::Aot(executable_b.clone()))
            );
            assert!(pool.artifact_context.is_none());

            // Initializing root C must resolve C's artifact instead of
            // reusing the catalog resolved for root B.
            workspace.root = root_c.clone();
            workspace
                .resolved_artifacts
                .lock()
                .unwrap()
                .push_back(WorkerArtifact::Aot(executable_c.clone()));
            pool.initialize(&workspace, "pkg_a", "cfg", 1, &BTreeSet::new())?;
            assert_eq!(pool.metrics().worker_starts, 3);
            assert_eq!(
                pool.worker_artifact,
                Some(WorkerArtifact::Aot(executable_c.clone()))
            );
            assert_eq!(pool.worker_artifact_root.as_deref(), Some(root_c.as_path()));
            assert_eq!(pool.worker_launch_root.as_deref(), Some(root_c.as_path()));
            let request = read_request(&root_c, 1, 1)?;
            assert_eq!(request["type"], "initialize");
            assert_eq!(request["root"], root_c.to_string_lossy().as_ref());
            Ok(())
        }

        #[test]
        fn workspace_dispatch_seeded_slots_startup_duration_and_worker_panic_handling()
        -> io::Result<()> {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-seeded-startup-panic", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            write_spawn_replies(
                &root.0,
                1,
                &[
                    MockReply::Init,
                    MockReply::empty_batch(),
                    MockReply::empty_batch(),
                    MockReply::boundary("pkg_a"),
                    MockReply::empty_batch(),
                ],
            )?;
            write_spawn_replies(&root.0, 2, &[MockReply::Init])?;

            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
            let empty = source_baseline(&[]);

            // Dispatch 1: neither slot seeded. First lease on slot 0 pays start+init;
            // second lease on same package and baseline pays zero startup.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                1,
                2,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(dispatch.seeded_slots(), &[false, false]);
                    let first = run_lease(dispatch, 0, "pkg_a", &empty)?;
                    assert!(first.results.is_ok());
                    assert!(!first.startup.is_zero());
                    let second = run_lease(dispatch, 0, "pkg_a", &empty)?;
                    assert!(second.results.is_ok());
                    assert_eq!(second.startup, std::time::Duration::ZERO);
                    Ok(())
                },
            )?;

            // Dispatch 2: slot 0 is seeded, slot 1 is not. Trigger a panic on slot 1,
            // capture the Failed event outside the callback, and verify outcome.error
            // still fails the dispatch even when the controller returns Ok.
            let mut observed_seeded = None;
            let mut observed_event = None;
            let err = pool
                .with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    1,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        observed_seeded = Some(dispatch.seeded_slots().to_vec());
                        dispatch.send(
                            1,
                            WorkspaceLease {
                                trace_context: None,
                                queued: None,
                                application: 1,
                                package: "pkg_b".to_owned(),
                                requests: single_request("pkg_b", 0),
                                range: 0..5,
                                baseline: Arc::clone(&empty),
                            },
                        )?;
                        observed_event = Some(dispatch.receive()?);
                        // Return Ok to prove outcome.error still fails the dispatch.
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(observed_seeded.as_deref(), Some(&[true, false][..]));
            match observed_event {
                Some(WorkspaceEvent::Failed { worker, error }) => {
                    assert_eq!(worker, 1);
                    assert!(
                        error.contains("workspace worker thread panicked"),
                        "{error}"
                    );
                    assert!(!error.contains("workspace controller panicked"), "{error}");
                }
                Some(WorkspaceEvent::Completed(_)) => {
                    panic!("expected WorkspaceEvent::Failed on worker panic")
                }
                None => panic!("expected dispatch callback to receive WorkspaceEvent::Failed"),
            }
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("workspace worker thread panicked"),
                "{err_msg}"
            );
            assert!(
                !err_msg.contains("workspace controller panicked"),
                "{err_msg}"
            );
            assert_eq!(pool.metrics().active_workers, 1);

            // Dispatch 2b: callback returns Ok without receiving the Failed event;
            // the joined worker outcome must still fail dispatch and keep slot 0 parked.
            write_spawn_replies(&root.0, 3, &[MockReply::Init])?;
            let mut observed_seeded = None;
            let err = pool
                .with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    1,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        observed_seeded = Some(dispatch.seeded_slots().to_vec());
                        dispatch.send(
                            1,
                            WorkspaceLease {
                                trace_context: None,
                                queued: None,
                                application: 1,
                                package: "pkg_b".to_owned(),
                                requests: single_request("pkg_b", 0),
                                range: 0..5,
                                baseline: Arc::clone(&empty),
                            },
                        )?;
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(observed_seeded.as_deref(), Some(&[true, false][..]));
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("workspace worker thread panicked"),
                "{err_msg}"
            );
            assert!(
                !err_msg.contains("workspace controller panicked"),
                "{err_msg}"
            );
            assert_eq!(pool.metrics().active_workers, 1);

            // Dispatch 3: controller error keeps precedence over worker outcome.error.
            write_spawn_replies(&root.0, 4, &[MockReply::Init])?;
            let mut observed_seeded = None;
            let err = pool
                .with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    1,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        observed_seeded = Some(dispatch.seeded_slots().to_vec());
                        dispatch.send(
                            1,
                            WorkspaceLease {
                                trace_context: None,
                                queued: None,
                                application: 1,
                                package: "pkg_b".to_owned(),
                                requests: single_request("pkg_b", 0),
                                range: 0..5,
                                baseline: Arc::clone(&empty),
                            },
                        )?;
                        let _ = dispatch.receive()?;
                        Err::<(), _>(io::Error::other("controller error wins"))
                    },
                )
                .unwrap_err();
            assert_eq!(observed_seeded.as_deref(), Some(&[true, false][..]));
            assert_eq!(err.to_string(), "controller error wins");
            assert_eq!(pool.metrics().active_workers, 1);
            Ok(())
        }

        #[test]
        fn workspace_dispatch_first_lease_init_failure_fails_even_if_unconsumed() -> io::Result<()>
        {
            let (root, workspace) =
                crate::test_support::TempDir::workspace("ws-init-fail-unconsumed", "pkg_a")?;
            let executable = root.0.join("worker.sh");
            write_mock_worker_script(&executable)?;
            // Spawn 1 (slot 0): healthy across dispatch 1 and reused in dispatch 2.
            write_spawn_replies(
                &root.0,
                1,
                &[
                    MockReply::Init,
                    MockReply::empty_batch(),
                    MockReply::boundary("pkg_a"),
                    MockReply::empty_batch(),
                ],
            )?;
            // Spawn 2 (slot 1): rejects initialize on its first lease.
            write_spawn_replies(&root.0, 2, &[MockReply::Error("init rejected")])?;

            let mut pool = WorkerPool::start_deferred(&workspace, "unused", "unused", 2, false)?;
            pool.worker_artifact = Some(WorkerArtifact::Aot(executable));
            let empty = source_baseline(&[]);

            let err = pool
                .with_workspace_dispatch(
                    &workspace,
                    "cfg-1",
                    1,
                    2,
                    &AssetVisibility::default(),
                    |dispatch| {
                        assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                        // Dispatch a first lease to slot 1 whose initialize fails, then
                        // return Ok without consuming its completion.
                        dispatch.send(
                            1,
                            WorkspaceLease {
                                trace_context: None,
                                queued: None,
                                application: 1,
                                package: "pkg_b".to_owned(),
                                requests: single_request("pkg_b", 0),
                                range: 0..1,
                                baseline: Arc::clone(&empty),
                            },
                        )?;
                        Ok(())
                    },
                )
                .unwrap_err();
            let err_msg = err.to_string();
            assert!(err_msg.contains("init rejected"), "{err_msg}");
            assert!(
                !err_msg.contains("workspace controller panicked"),
                "{err_msg}"
            );
            assert_eq!(pool.workspace_query_phase_count, None);
            assert_eq!(pool.metrics().active_workers, 1);

            // Healthy slot 0 remained parked and serves the next dispatch without restart.
            pool.with_workspace_dispatch(
                &workspace,
                "cfg-1",
                1,
                2,
                &AssetVisibility::default(),
                |dispatch| {
                    assert_eq!(dispatch.seeded_slots(), &[true, false]);
                    assert_eq!(
                        dispatch.initial_packages(),
                        vec![Some("pkg_a".to_owned()), None]
                    );
                    assert!(run_lease(dispatch, 0, "pkg_a", &empty)?.results.is_ok());
                    Ok(())
                },
            )?;
            assert_eq!(pool.metrics().worker_starts, 2);
            Ok(())
        }
    }
}
