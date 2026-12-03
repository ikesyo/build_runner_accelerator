//! Bounded workspace leases with one package context per resident process.
use super::client::{WORKSPACE_RESET_DELTA_CAPABILITY, WorkerClient, WorkspaceResetDeltaRequest};
use super::overlay_blob::{OverlayBlob, empty_overlay_blob_metadata};
use super::request::BuildRequest;
use crate::builder::BuildTo;
use crate::protocol::BuildResult;
use crate::visibility::AssetVisibility;
use crate::worker_kernel::{WorkerArtifact, resolve_worker_artifact};
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::iter::Peekable;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

static NEXT_BASELINE_ID: AtomicU64 = AtomicU64::new(1);

/// Per-reset transfer aggregates for the workspace delta path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceResetMetrics {
    pub full_overlay_entries: u64,
    pub full_deleted_entries: u64,
    pub full_overlay_bytes: u64,
    pub delta_puts: u64,
    pub delta_deletes: u64,
    pub delta_releases: u64,
    pub blob_bytes_written: u64,
    pub blob_files_written: u64,
}

impl WorkspaceResetMetrics {
    pub(super) fn add(&mut self, other: Self) {
        self.full_overlay_entries += other.full_overlay_entries;
        self.full_deleted_entries += other.full_deleted_entries;
        self.full_overlay_bytes += other.full_overlay_bytes;
        self.delta_puts += other.delta_puts;
        self.delta_deletes += other.delta_deletes;
        self.delta_releases += other.delta_releases;
        self.blob_bytes_written += other.blob_bytes_written;
        self.blob_files_written += other.blob_files_written;
    }

    fn record(
        &mut self,
        target: &WorkspaceBaseline,
        diff: &WorkspaceBaselineDiff,
        created_blob_file: bool,
    ) {
        self.full_overlay_entries += target.overlay.len() as u64;
        self.full_deleted_entries += target.deleted_notify.len() as u64;
        self.full_overlay_bytes += target.overlay_bytes;
        self.delta_puts += (diff.put_sources.len() + diff.put_cache.len()) as u64;
        self.delta_deletes += (diff.delete_sources.len() + diff.delete_cache.len()) as u64;
        self.delta_releases += (diff.release_sources.len() + diff.release_cache.len()) as u64;
        // A blob shared by several workers for the same transition is
        // written once; only its creator records the written bytes/file.
        if created_blob_file {
            self.blob_bytes_written += diff.put_bytes;
            self.blob_files_written += 1;
        }
    }
}

/// Transfer delta between two logical [`WorkspaceBaseline`] states over `(O, N)`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct WorkspaceBaselineDiff {
    pub(super) base_id: u64,
    pub(super) target_id: u64,
    pub(super) put_sources: Vec<String>,
    pub(super) put_cache: Vec<String>,
    pub(super) delete_sources: Vec<String>,
    pub(super) delete_cache: Vec<String>,
    pub(super) release_sources: Vec<String>,
    pub(super) release_cache: Vec<String>,
    pub(super) put_bytes: u64,
}

#[derive(Clone, Copy)]
enum ResetEntryState<'a> {
    Overlay {
        bytes: &'a Arc<[u8]>,
        is_cache: bool,
    },
    Deleted {
        is_cache: bool,
    },
}

/// Iterates `(O ∪ N)` of one baseline in ascending asset-ID order.
struct BaselineResetEntries<'a> {
    overlay: std::collections::btree_map::Iter<'a, String, Arc<[u8]>>,
    deleted_notify: std::collections::btree_set::Iter<'a, String>,
    cache_assets: Peekable<std::collections::btree_set::Iter<'a, String>>,
    next_overlay: Option<(&'a String, &'a Arc<[u8]>)>,
    next_deleted: Option<&'a String>,
}

impl<'a> BaselineResetEntries<'a> {
    fn new(baseline: &'a WorkspaceBaseline) -> Self {
        let mut overlay = baseline.overlay.iter();
        let mut deleted_notify = baseline.deleted_notify.iter();
        let next_overlay = overlay.next();
        let next_deleted = deleted_notify.next();
        Self {
            overlay,
            deleted_notify,
            cache_assets: baseline.cache_assets.iter().peekable(),
            next_overlay,
            next_deleted,
        }
    }

    fn is_cache(&mut self, asset: &str) -> bool {
        while let Some(&candidate) = self.cache_assets.peek() {
            match candidate.as_str().cmp(asset) {
                std::cmp::Ordering::Less => {
                    self.cache_assets.next();
                }
                std::cmp::Ordering::Equal => {
                    self.cache_assets.next();
                    return true;
                }
                std::cmp::Ordering::Greater => return false,
            }
        }
        false
    }
}

impl<'a> Iterator for BaselineResetEntries<'a> {
    type Item = (&'a str, ResetEntryState<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let take_overlay = match (self.next_overlay, self.next_deleted) {
            (Some((ok, _)), Some(dk)) => ok < dk,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return None,
        };
        if take_overlay {
            let (asset, bytes) = self.next_overlay.take().expect("overlay entry");
            self.next_overlay = self.overlay.next();
            let is_cache = self.is_cache(asset);
            Some((asset.as_str(), ResetEntryState::Overlay { bytes, is_cache }))
        } else {
            let asset = self.next_deleted.take().expect("deleted entry");
            self.next_deleted = self.deleted_notify.next();
            let is_cache = self.is_cache(asset);
            Some((asset.as_str(), ResetEntryState::Deleted { is_cache }))
        }
    }
}

/// A logical baseline of the phase-visible asset view. Assets already hidden
/// by the phase guard need not be transported or invalidate a resident view.
pub(crate) struct WorkspaceBaseline {
    id: u64,
    overlay: BTreeMap<String, Arc<[u8]>>,
    deleted: BTreeSet<String>,
    deleted_notify: BTreeSet<String>,
    cache_assets: BTreeSet<String>,
    overlay_bytes: u64,
}

impl WorkspaceBaseline {
    /// Represents the empty epoch baseline (`id == 0`) held by a worker
    /// immediately after `initialize` or `set_package`.
    pub(super) fn empty() -> Arc<Self> {
        Arc::new(Self {
            id: 0,
            overlay: BTreeMap::new(),
            deleted: BTreeSet::new(),
            deleted_notify: BTreeSet::new(),
            cache_assets: BTreeSet::new(),
            overlay_bytes: 0,
        })
    }

    #[cfg(test)]
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn matches(
        &self,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        hidden: &BTreeSet<String>,
    ) -> bool {
        overlay
            .iter()
            .filter(|(asset, _)| !hidden.contains(*asset))
            .eq(self.overlay.iter())
            && deleted
                .iter()
                .filter(|asset| !hidden.contains(*asset))
                .eq(self.deleted.iter())
            && self
                .deleted
                .intersection(deleted_notify)
                .filter(|asset| !self.overlay.contains_key(*asset))
                .eq(self.deleted_notify.iter())
    }

    fn is_empty(&self) -> bool {
        self.overlay.is_empty() && self.deleted.is_empty()
    }

    pub(crate) fn new(
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        visibility: &AssetVisibility,
        hidden: &BTreeSet<String>,
    ) -> Arc<Self> {
        // Rust and Dart still receive the full phase guard on each batch.
        // Keep logical deletions not covered by it, including removed outputs
        // absent from the current plan and visible post-process cleanup.
        let overlay = overlay
            .iter()
            .filter(|(asset, _)| !hidden.contains(*asset))
            .map(|(asset, bytes)| (asset.clone(), Arc::clone(bytes)))
            .collect::<BTreeMap<_, _>>();
        let deleted = deleted
            .iter()
            .filter(|asset| !hidden.contains(*asset))
            .cloned()
            .collect::<BTreeSet<_>>();
        // Only notify the resolver of deletions that may invalidate prior bytes.
        let deleted_notify: BTreeSet<_> = deleted
            .intersection(deleted_notify)
            .filter(|asset| !overlay.contains_key(*asset))
            .cloned()
            .collect();
        let cache_assets: BTreeSet<_> = overlay
            .keys()
            .chain(deleted_notify.iter())
            .filter(|asset| visibility.location(asset) == Some(BuildTo::Cache))
            .cloned()
            .collect();
        let overlay_bytes = overlay.values().map(|bytes| bytes.len() as u64).sum();
        Arc::new(Self {
            id: NEXT_BASELINE_ID.fetch_add(1, Ordering::Relaxed),
            overlay,
            deleted,
            deleted_notify,
            cache_assets,
            overlay_bytes,
        })
    }

    /// Computes the linear-merge delta from `self` (`A`) to `target` (`B`)
    /// over `(O, N)`. Entries present only in `D \ N` are excluded.
    pub(super) fn diff(&self, target: &Self) -> WorkspaceBaselineDiff {
        let mut diff = WorkspaceBaselineDiff {
            base_id: self.id,
            target_id: target.id,
            ..WorkspaceBaselineDiff::default()
        };
        let mut base_iter = BaselineResetEntries::new(self);
        let mut target_iter = BaselineResetEntries::new(target);
        let mut base_next = base_iter.next();
        let mut target_next = target_iter.next();
        while base_next.is_some() || target_next.is_some() {
            match (base_next, target_next) {
                (Some((a_key, a_state)), Some((b_key, b_state))) => match a_key.cmp(b_key) {
                    std::cmp::Ordering::Less => {
                        push_release(&mut diff, a_key, a_state);
                        base_next = base_iter.next();
                    }
                    std::cmp::Ordering::Greater => {
                        push_target_only(&mut diff, b_key, b_state);
                        target_next = target_iter.next();
                    }
                    std::cmp::Ordering::Equal => {
                        push_changed(&mut diff, b_key, a_state, b_state);
                        base_next = base_iter.next();
                        target_next = target_iter.next();
                    }
                },
                (Some((a_key, a_state)), None) => {
                    push_release(&mut diff, a_key, a_state);
                    base_next = base_iter.next();
                }
                (None, Some((b_key, b_state))) => {
                    push_target_only(&mut diff, b_key, b_state);
                    target_next = target_iter.next();
                }
                (None, None) => break,
            }
        }
        diff
    }
}

fn push_release(diff: &mut WorkspaceBaselineDiff, asset: &str, state: ResetEntryState<'_>) {
    let is_cache = match state {
        ResetEntryState::Overlay { is_cache, .. } | ResetEntryState::Deleted { is_cache } => {
            is_cache
        }
    };
    if is_cache {
        diff.release_cache.push(asset.to_owned());
    } else {
        diff.release_sources.push(asset.to_owned());
    }
}

fn push_target_only(diff: &mut WorkspaceBaselineDiff, asset: &str, state: ResetEntryState<'_>) {
    match state {
        ResetEntryState::Overlay { bytes, is_cache } => {
            diff.put_bytes += bytes.len() as u64;
            if is_cache {
                diff.put_cache.push(asset.to_owned());
            } else {
                diff.put_sources.push(asset.to_owned());
            }
        }
        ResetEntryState::Deleted { is_cache } => {
            if is_cache {
                diff.delete_cache.push(asset.to_owned());
            } else {
                diff.delete_sources.push(asset.to_owned());
            }
        }
    }
}

fn push_changed(
    diff: &mut WorkspaceBaselineDiff,
    asset: &str,
    base: ResetEntryState<'_>,
    target: ResetEntryState<'_>,
) {
    match (base, target) {
        (
            ResetEntryState::Overlay {
                bytes: a_bytes,
                is_cache: a_cache,
            },
            ResetEntryState::Overlay {
                bytes: b_bytes,
                is_cache: b_cache,
            },
        ) => {
            let same_content = a_cache == b_cache
                && (Arc::ptr_eq(a_bytes, b_bytes)
                    || (a_bytes.len() == b_bytes.len() && a_bytes.as_ref() == b_bytes.as_ref()));
            if !same_content {
                diff.put_bytes += b_bytes.len() as u64;
                if b_cache {
                    diff.put_cache.push(asset.to_owned());
                } else {
                    diff.put_sources.push(asset.to_owned());
                }
            }
        }
        (
            ResetEntryState::Deleted { .. },
            ResetEntryState::Overlay {
                bytes: b_bytes,
                is_cache: b_cache,
            },
        ) => {
            diff.put_bytes += b_bytes.len() as u64;
            if b_cache {
                diff.put_cache.push(asset.to_owned());
            } else {
                diff.put_sources.push(asset.to_owned());
            }
        }
        (ResetEntryState::Overlay { .. }, ResetEntryState::Deleted { is_cache: b_cache }) => {
            if b_cache {
                diff.delete_cache.push(asset.to_owned());
            } else {
                diff.delete_sources.push(asset.to_owned());
            }
        }
        (
            ResetEntryState::Deleted { is_cache: a_cache },
            ResetEntryState::Deleted { is_cache: b_cache },
        ) => {
            if a_cache != b_cache {
                if b_cache {
                    diff.delete_cache.push(asset.to_owned());
                } else {
                    diff.delete_sources.push(asset.to_owned());
                }
            }
        }
    }
}

pub(crate) struct WorkspaceLease {
    pub(crate) trace_context: Option<opentelemetry::Context>,
    pub(crate) queued: Option<std::time::Instant>,
    pub(crate) application: usize,
    pub(crate) package: String,
    pub(crate) requests: Arc<Vec<BuildRequest>>,
    pub(crate) range: Range<usize>,
    pub(crate) baseline: Arc<WorkspaceBaseline>,
}

pub(crate) struct WorkspaceCompletion {
    pub(crate) worker: usize,
    pub(crate) application: usize,
    pub(crate) range: Range<usize>,
    pub(crate) results: io::Result<Vec<BuildResult>>,
    pub(crate) dep_graph: BTreeMap<String, Vec<String>>,
    pub(crate) api_fingerprints: BTreeMap<String, Option<crate::protocol::ApiFingerprintRecord>>,
    pub(crate) elapsed: Duration,
}

pub(crate) struct WorkspaceDispatch {
    pub(super) leases: Vec<mpsc::SyncSender<WorkspaceLease>>,
    pub(super) completions: mpsc::Receiver<WorkspaceCompletion>,
    pub(super) seeded_package: Option<String>,
}

impl WorkspaceDispatch {
    pub(crate) fn worker_count(&self) -> usize {
        self.leases.len()
    }

    pub(crate) fn initial_packages(&self) -> Vec<Option<String>> {
        let mut packages = vec![None; self.leases.len()];
        if let (Some(slot), Some(package)) = (packages.first_mut(), &self.seeded_package) {
            *slot = Some(package.clone());
        }
        packages
    }

    pub(crate) fn send(&self, worker: usize, mut lease: WorkspaceLease) -> io::Result<()> {
        lease.queued = crate::telemetry::enabled().then(std::time::Instant::now);
        self.leases[worker]
            .send(lease)
            .map_err(|_| io::Error::other("workspace worker disconnected"))
    }

    pub(crate) fn receive(&self) -> io::Result<WorkspaceCompletion> {
        let _wait = crate::wall::Span::new("controller_wait");
        self.completions
            .recv()
            .map_err(|_| io::Error::other("workspace completion channel disconnected"))
    }
}

/// Shares one immutable overlay blob between workers resetting through the
/// same `(base, target)` transition, which always carries identical puts.
/// Entries are weak: the file lives until the last in-flight reset using it
/// finishes, then the blob's `Drop` removes it.
#[derive(Default)]
pub(super) struct ResetBlobCache {
    entries: Mutex<HashMap<(u64, u64), Weak<OverlayBlob>>>,
}

impl ResetBlobCache {
    /// Returns the shared blob for `key`, creating it on first use. The
    /// boolean reports whether this call wrote the file. A creation race
    /// keeps the first inserted blob and drops the duplicate unshared.
    fn get_or_create(
        &self,
        key: (u64, u64),
        create: impl FnOnce() -> io::Result<OverlayBlob>,
    ) -> io::Result<(Arc<OverlayBlob>, bool)> {
        if let Some(blob) = self.lookup(key) {
            return Ok((blob, false));
        }
        let created = Arc::new(create()?);
        let mut entries = self.entries.lock().unwrap();
        if let Some(existing) = entries.get(&key).and_then(Weak::upgrade) {
            return Ok((existing, false));
        }
        entries.retain(|_, entry| entry.strong_count() > 0);
        entries.insert(key, Arc::downgrade(&created));
        Ok((created, true))
    }

    fn lookup(&self, key: (u64, u64)) -> Option<Arc<OverlayBlob>> {
        self.entries
            .lock()
            .unwrap()
            .get(&key)
            .and_then(Weak::upgrade)
    }
}

pub(super) struct WorkspaceWorkerFactory<'a> {
    pub(super) reset_blobs: ResetBlobCache,
    pub(super) workspace: &'a Workspace,
    pub(super) dart_binary: &'a str,
    pub(super) worker_executable: &'a str,
    pub(super) auto_worker_artifact: bool,
    pub(super) artifact: OnceLock<io::Result<WorkerArtifact>>,
    pub(super) phase_count: usize,
    pub(super) restrictions: BTreeMap<String, Vec<String>>,
    pub(super) retained_output_guard: bool,
    pub(super) asset_digests: Option<Arc<BTreeMap<String, String>>>,
    pub(super) visibility: &'a AssetVisibility,
}

#[derive(Default)]
pub(super) struct WorkspaceWorkerOutcome {
    pub(super) worker: Option<WorkerClient>,
    pub(super) starts: u64,
    pub(super) initializes: u64,
    pub(super) package_switches: u64,
    pub(super) resets: u64,
    pub(super) reset_metrics: WorkspaceResetMetrics,
}

#[derive(Debug, PartialEq, Eq)]
enum ResolverBaselineAction {
    Reuse,
    Reset,
    Skip,
}

fn resolver_baseline_action(
    requests: &[BuildRequest],
    unchanged: bool,
    initializing_empty: bool,
) -> ResolverBaselineAction {
    if unchanged || initializing_empty {
        ResolverBaselineAction::Reuse
    } else if !requests.is_empty() && requests.iter().all(|request| request.post_process) {
        ResolverBaselineAction::Skip
    } else {
        ResolverBaselineAction::Reset
    }
}

/// Lazily starts a process on its first lease. Artifact compilation is shared
/// once across the whole session. Every error/panic reports a completion so
/// the controller never waits for a lease whose thread disappeared silently.
pub(super) fn run_worker(
    index: usize,
    factory: &WorkspaceWorkerFactory<'_>,
    leases: mpsc::Receiver<WorkspaceLease>,
    completions: mpsc::Sender<WorkspaceCompletion>,
    seed: Option<(WorkerClient, String)>,
) -> WorkspaceWorkerOutcome {
    let mut outcome = WorkspaceWorkerOutcome::default();
    let mut package = None;
    let mut fresh_empty_context = false;
    if let Some((worker, seeded_package)) = seed {
        outcome.worker = Some(worker);
        package = Some(seeded_package);
        fresh_empty_context = true;
    }
    let empty_baseline = WorkspaceBaseline::empty();
    let mut acked_baseline = Arc::clone(&empty_baseline);
    let mut synchronized_empty: Option<Arc<WorkspaceBaseline>> = None;
    let mut retire_worker = false;
    while let Ok(lease) = leases.recv() {
        let _context = crate::telemetry::attach(lease.trace_context.clone());
        let interval = super::request::annotate_batch(
            crate::wall::Span::new("worker_lease"),
            lease.requests.get(lease.range.clone()).unwrap_or_default(),
            Some(&lease.package),
        );
        if let Some(queued) = lease.queued {
            interval.attribute("queue.wait.us", queued.elapsed().as_micros() as u64);
        }
        let mut elapsed = Duration::ZERO;
        let result = catch_unwind(AssertUnwindSafe(|| {
            if outcome.worker.is_none() {
                let artifact = factory
                    .artifact
                    .get_or_init(|| {
                        resolve_worker_artifact(
                            factory.workspace,
                            factory.dart_binary,
                            factory.worker_executable,
                            factory.auto_worker_artifact,
                        )
                    })
                    .as_ref()
                    .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
                let mut worker = WorkerClient::start(
                    &factory.workspace.root,
                    factory.dart_binary,
                    factory.worker_executable,
                    artifact,
                )?;
                worker.stage_asset_digests(factory.asset_digests.clone());
                outcome.worker = Some(worker);
                outcome.starts += 1;
            }
            let worker = outcome.worker.as_mut().expect("started worker");
            let package_changed = package.as_ref() != Some(&lease.package);
            let mut reset_to_empty_context = false;
            if package_changed {
                let preserved = if package.is_some() && worker.set_package_capable {
                    let preserve_state = worker.package_switch_preserve_state_capable;
                    let preserved = match worker.set_package(&lease.package, preserve_state) {
                        Ok(preserved) => preserved,
                        Err(error) => {
                            // A failed switch leaves the worker's package state
                            // unknown; retire it instead of returning it for reuse.
                            retire_worker = true;
                            return Err(error);
                        }
                    };
                    outcome.package_switches += 1;
                    preserved
                } else {
                    if let Err(error) = worker.initialize(
                        &factory.workspace.root,
                        &lease.package,
                        factory.phase_count,
                        false,
                        &factory.restrictions,
                        factory.retained_output_guard,
                    ) {
                        retire_worker = true;
                        return Err(error);
                    }
                    if !worker.workspace_reset_delta_capable {
                        retire_worker = true;
                        return Err(io::Error::other(format!(
                            "worker does not support required capability: {WORKSPACE_RESET_DELTA_CAPABILITY}"
                        )));
                    }
                    outcome.initializes += 1;
                    false
                };
                package = Some(lease.package.clone());
                if !preserved {
                    acked_baseline = Arc::clone(&empty_baseline);
                    synchronized_empty = None;
                    reset_to_empty_context = true;
                    fresh_empty_context = false;
                }
            }
            let unchanged = Arc::ptr_eq(&acked_baseline, &lease.baseline)
                || synchronized_empty
                    .as_ref()
                    .is_some_and(|empty| Arc::ptr_eq(empty, &lease.baseline));
            let empty_context = reset_to_empty_context || fresh_empty_context;
            let requests = &lease.requests[lease.range.clone()];
            let prepared_batch = match resolver_baseline_action(
                requests,
                unchanged,
                empty_context && lease.baseline.is_empty(),
            ) {
                ResolverBaselineAction::Reuse => {
                    if empty_context && lease.baseline.is_empty() {
                        synchronized_empty = Some(Arc::clone(&lease.baseline));
                        fresh_empty_context = false;
                    }
                    None
                }
                ResolverBaselineAction::Reset => {
                    let target = &lease.baseline;
                    let diff = acked_baseline.diff(target);
                    let put_keys: BTreeSet<String> = diff
                        .put_sources
                        .iter()
                        .chain(diff.put_cache.iter())
                        .cloned()
                        .collect();
                    let mut created_blob_file = false;
                    let blob = if put_keys.is_empty() {
                        None
                    } else {
                        let (blob, created) = factory.reset_blobs.get_or_create(
                            (diff.base_id, diff.target_id),
                            || {
                                OverlayBlob::create(
                                    &factory.workspace.root,
                                    &target.overlay,
                                    &put_keys,
                                )
                            },
                        )?;
                        created_blob_file = created;
                        Some(blob)
                    };
                    let empty_blob_metadata;
                    let overlay_blob = match &blob {
                        Some(blob) => &blob.metadata,
                        None => {
                            empty_blob_metadata = empty_overlay_blob_metadata();
                            &empty_blob_metadata
                        }
                    };
                    let reset_result = worker
                        .send_reset_resolver_delta(&WorkspaceResetDeltaRequest {
                            epoch: worker.reset_epoch,
                            base: diff.base_id,
                            target: diff.target_id,
                            updated_sources: &diff.put_sources,
                            deleted_sources: &diff.delete_sources,
                            updated_cache: &diff.put_cache,
                            deleted_cache: &diff.delete_cache,
                            released_sources: &diff.release_sources,
                            released_cache: &diff.release_cache,
                            incremental: true,
                            overlay_blob,
                        })
                        .and_then(|pending| {
                            let prepared = worker.prepare_batch_frame(
                                requests,
                                factory.visibility,
                                &lease.baseline.deleted,
                            )?;
                            if let Err(error) = worker.receive_reset_resolver_delta(pending) {
                                worker.discard_prepared_batch_frame(prepared);
                                return Err(error);
                            }
                            Ok(prepared)
                        });
                    drop(blob);
                    let prepared = match reset_result {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            // A failed or mismatched reset leaves the worker's
                            // baseline unknown; retire it instead of reusing it.
                            retire_worker = true;
                            return Err(error);
                        }
                    };
                    outcome.resets += 1;
                    outcome
                        .reset_metrics
                        .record(target, &diff, created_blob_file);
                    acked_baseline = Arc::clone(target);
                    synchronized_empty = None;
                    fresh_empty_context = false;
                    Some(prepared)
                }
                // Keep the last ACKed baseline unchanged so the next normal
                // lease sends diff(acked, lease) directly across skipped ones.
                ResolverBaselineAction::Skip => {
                    synchronized_empty = None;
                    None
                }
            };
            let started = Instant::now();
            let result = match prepared_batch {
                Some(prepared) => worker.build_batch_prepared(
                    factory.workspace,
                    requests,
                    &lease.baseline.overlay,
                    &lease.baseline.deleted,
                    factory.visibility,
                    prepared,
                ),
                None => worker.build_batch(
                    factory.workspace,
                    requests,
                    &lease.baseline.overlay,
                    &lease.baseline.deleted,
                    factory.visibility,
                ),
            };
            elapsed = started.elapsed();
            result
        }))
        .unwrap_or_else(|_| Err(io::Error::other("workspace worker thread panicked")));
        if retire_worker {
            outcome.worker = None;
        }
        let failed = result.is_err();
        let dep_graph = outcome
            .worker
            .as_mut()
            .map(|worker| std::mem::take(&mut worker.dep_graph))
            .unwrap_or_default();
        let api_fingerprints = outcome
            .worker
            .as_mut()
            .map(|worker| std::mem::take(&mut worker.api_fingerprints))
            .unwrap_or_default();
        if completions
            .send(WorkspaceCompletion {
                worker: index,
                application: lease.application,
                range: lease.range,
                results: result,
                dep_graph,
                api_fingerprints,
                elapsed,
            })
            .is_err()
            || failed
        {
            break;
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(post_process: bool) -> BuildRequest {
        BuildRequest {
            part_phase_index: None,
            builder: "app:builder".into(),
            input: "app|lib/input.dart".into(),
            outputs: Vec::new(),
            options: Default::default(),
            phase: 0,
            instance_key: "app:builder".into(),
            is_root: true,
            api_cutoff: false,
            post_process,
            triggers: Vec::new(),
        }
    }

    #[test]
    fn only_nonempty_post_process_request_slices_can_skip_synchronization() {
        use ResolverBaselineAction::{Reset, Skip};

        let requests = [request(true), request(true), request(false)];
        assert_eq!(resolver_baseline_action(&requests[..2], false, false), Skip);
        assert_eq!(resolver_baseline_action(&requests, false, false), Reset);
        assert_eq!(
            resolver_baseline_action(&requests[..0], false, false),
            Reset
        );
        assert_eq!(
            resolver_baseline_action(&requests[2..], false, false),
            Reset
        );
    }

    #[test]
    fn resolver_baseline_reuse_takes_precedence_over_skipping_a_reset() {
        use ResolverBaselineAction::{Reset, Reuse, Skip};

        let post_process = [request(true)];
        let normal = [request(false)];
        assert_eq!(resolver_baseline_action(&post_process, true, false), Reuse);
        assert_eq!(resolver_baseline_action(&post_process, false, true), Reuse);
        assert_eq!(resolver_baseline_action(&normal, true, false), Reuse);
        assert_eq!(resolver_baseline_action(&normal, false, true), Reuse);
        assert_eq!(resolver_baseline_action(&post_process, false, false), Skip);
        assert_eq!(resolver_baseline_action(&normal, false, false), Reset);
    }

    #[test]
    fn baseline_filters_notifications_and_compares_the_sent_deletions() -> io::Result<()> {
        use crate::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use crate::graph::{ActionState, GraphState};

        let updated = "app|lib/updated.dart";
        let source = "app|lib/source.dart";
        let cache = "app|lib/cache.dart";
        let missing_source = "app|lib/missing_source.dart";
        let missing_cache = "app|lib/missing_cache.dart";
        let hidden_output = "app|lib/hidden.dart";
        let cache_builder = Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: "app:cache".into(),
            kind: BuilderKind::Normal,
            extensions: Vec::new(),
            post_process_input_extensions: Vec::new(),
            build_to: BuildTo::Cache,
            phase: 0,
            is_optional: false,
            output_is_optional: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        });
        let state = GraphState {
            actions: BTreeMap::from([(
                "prior".into(),
                ActionState {
                    builder: cache_builder.id.clone(),
                    outputs: vec![cache.into(), missing_cache.into()],
                    ..ActionState::default()
                },
            )]),
            ..GraphState::default()
        };
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::from([(cache_builder.id.clone(), cache_builder)]),
        };
        let visibility = AssetVisibility::from_specs(&[], &state, &config);
        let mut overlay = BTreeMap::from([(updated.into(), Arc::<[u8]>::from(&b"update"[..]))]);
        let mut deleted = [source, cache, missing_source, missing_cache, hidden_output]
            .map(str::to_owned)
            .into();
        let hidden = BTreeSet::from([hidden_output.into()]);
        let mut notify = BTreeSet::from([source.into(), cache.into(), hidden_output.into()]);
        let baseline = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &hidden);
        let initial_diff = WorkspaceBaseline::empty().diff(&baseline);
        assert_eq!(initial_diff.put_sources, vec![updated]);
        assert_eq!(initial_diff.delete_sources, vec![source]);
        assert_eq!(initial_diff.delete_cache, vec![cache]);
        assert!(initial_diff.put_cache.is_empty());
        assert!(initial_diff.release_sources.is_empty());
        assert!(initial_diff.release_cache.is_empty());
        assert_eq!(
            baseline.deleted,
            [source, cache, missing_source, missing_cache]
                .map(str::to_owned)
                .into()
        );
        assert_eq!(
            visibility.blocked_assets(1, BuilderKind::Normal, &baseline.deleted),
            baseline.deleted.iter().cloned().collect::<Vec<_>>()
        );

        overlay.insert(hidden_output.into(), Arc::from(&b"hidden output"[..]));
        notify.remove(hidden_output);
        notify.insert(updated.into());
        assert!(baseline.matches(&overlay, &deleted, &notify, &hidden));
        // Hidden entries may leave the caller's deleted set without changing
        // the visible baseline, but a new visible deletion must not match.
        deleted.remove(hidden_output);
        assert!(baseline.matches(&overlay, &deleted, &notify, &hidden));
        deleted.insert("app|lib/new-deletion.dart".into());
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        deleted.remove("app|lib/new-deletion.dart");
        deleted.insert(hidden_output.into());
        notify.insert(missing_cache.into());
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        notify.remove(missing_cache);
        deleted.remove(missing_source);
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        deleted.insert(missing_source.into());
        overlay.insert(updated.into(), Arc::from(&b"changed visible output"[..]));
        assert!(!baseline.matches(&overlay, &deleted, &notify, &hidden));
        Ok(())
    }

    #[test]
    fn diff_round_trips_all_transitions_and_preserves_batch_deletions() {
        use crate::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use crate::graph::{ActionState, GraphState};

        let same_arc_src = "app|lib/same_arc.dart";
        let same_bytes_src = "app|lib/same_bytes.dart";
        let changed_src = "app|lib/changed.dart";
        let empty_keep = "app|lib/empty_keep.dart";
        let empty_new = "app|lib/empty_new.dart";
        let empty_from_nonempty = "app|lib/empty_from_nonempty.dart";
        let put_to_delete_src = "app|lib/put_to_delete.dart";
        let delete_to_put_src = "app|lib/delete_to_put.dart";
        let delete_keep_src = "app|lib/delete_keep.dart";
        let release_overlay_src = "app|lib/release_overlay.dart";
        let release_delete_src = "app|lib/release_delete.dart";
        let unnotified_del_src = "app|lib/unnotified_del.dart";
        let cache_keep = "app|lib/cache_keep.json";
        let cache_changed = "app|lib/cache_changed.json";
        let cache_put_to_delete = "app|lib/cache_put_to_delete.json";
        let cache_delete_to_put = "app|lib/cache_delete_to_put.json";
        let cache_release = "app|lib/cache_release.json";
        let cache_unnotified_del = "app|lib/cache_unnotified_del.json";

        let cache_builder = Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: "app:cache".into(),
            kind: BuilderKind::Normal,
            extensions: Vec::new(),
            post_process_input_extensions: Vec::new(),
            build_to: BuildTo::Cache,
            phase: 0,
            is_optional: false,
            output_is_optional: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        });
        let state = GraphState {
            actions: BTreeMap::from([(
                "cache".into(),
                ActionState {
                    builder: cache_builder.id.clone(),
                    outputs: vec![
                        cache_keep.into(),
                        cache_changed.into(),
                        cache_put_to_delete.into(),
                        cache_delete_to_put.into(),
                        cache_release.into(),
                        cache_unnotified_del.into(),
                    ],
                    ..ActionState::default()
                },
            )]),
            ..GraphState::default()
        };
        let config = RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::from([(cache_builder.id.clone(), cache_builder)]),
        };
        let visibility = AssetVisibility::from_specs(&[], &state, &config);
        let hidden = BTreeSet::new();

        let shared_arc = Arc::<[u8]>::from(&b"shared"[..]);
        let shared_cache_arc = Arc::<[u8]>::from(&b"{\"k\":1}"[..]);

        let overlay_a = BTreeMap::from([
            (same_arc_src.into(), Arc::clone(&shared_arc)),
            (same_bytes_src.into(), Arc::<[u8]>::from(&b"identical"[..])),
            (changed_src.into(), Arc::<[u8]>::from(&b"v1"[..])),
            (empty_keep.into(), Arc::<[u8]>::from(&b""[..])),
            (
                empty_from_nonempty.into(),
                Arc::<[u8]>::from(&b"nonempty"[..]),
            ),
            (put_to_delete_src.into(), Arc::<[u8]>::from(&b"bye"[..])),
            (
                release_overlay_src.into(),
                Arc::<[u8]>::from(&b"drop-me"[..]),
            ),
            (cache_keep.into(), Arc::clone(&shared_cache_arc)),
            (cache_changed.into(), Arc::<[u8]>::from(&b"c1"[..])),
            (cache_put_to_delete.into(), Arc::<[u8]>::from(&b"c-bye"[..])),
            (cache_release.into(), Arc::<[u8]>::from(&b"c-drop"[..])),
        ]);
        let deleted_a = BTreeSet::from([
            delete_to_put_src.into(),
            delete_keep_src.into(),
            release_delete_src.into(),
            unnotified_del_src.into(),
            cache_delete_to_put.into(),
            cache_unnotified_del.into(),
        ]);
        let notify_a = BTreeSet::from([
            delete_to_put_src.into(),
            delete_keep_src.into(),
            release_delete_src.into(),
            cache_delete_to_put.into(),
        ]);
        let baseline_a =
            WorkspaceBaseline::new(&overlay_a, &deleted_a, &notify_a, &visibility, &hidden);

        let overlay_b = BTreeMap::from([
            (same_arc_src.into(), Arc::clone(&shared_arc)),
            (same_bytes_src.into(), Arc::<[u8]>::from(&b"identical"[..])),
            (changed_src.into(), Arc::<[u8]>::from(&b"version-2"[..])),
            (empty_keep.into(), Arc::<[u8]>::from(&b""[..])),
            (empty_new.into(), Arc::<[u8]>::from(&b""[..])),
            (empty_from_nonempty.into(), Arc::<[u8]>::from(&b""[..])),
            (delete_to_put_src.into(), Arc::<[u8]>::from(&b"reborn"[..])),
            (cache_keep.into(), Arc::clone(&shared_cache_arc)),
            (cache_changed.into(), Arc::<[u8]>::from(&b"c2-longer"[..])),
            (cache_delete_to_put.into(), Arc::<[u8]>::from(&b""[..])),
        ]);
        let deleted_b = BTreeSet::from([
            put_to_delete_src.into(),
            delete_keep_src.into(),
            unnotified_del_src.into(),
            cache_put_to_delete.into(),
            cache_unnotified_del.into(),
        ]);
        let notify_b = BTreeSet::from([
            put_to_delete_src.into(),
            delete_keep_src.into(),
            cache_put_to_delete.into(),
        ]);
        let baseline_b =
            WorkspaceBaseline::new(&overlay_b, &deleted_b, &notify_b, &visibility, &hidden);

        fn verify_apply(
            base: &WorkspaceBaseline,
            target: &WorkspaceBaseline,
        ) -> WorkspaceBaselineDiff {
            let diff = base.diff(target);
            assert_eq!(diff.base_id, base.id());
            assert_eq!(diff.target_id, target.id());

            // All 6 delta lists must be strictly sorted and pairwise disjoint.
            let mut seen = BTreeSet::new();
            for list in [
                &diff.put_sources,
                &diff.put_cache,
                &diff.delete_sources,
                &diff.delete_cache,
                &diff.release_sources,
                &diff.release_cache,
            ] {
                assert!(list.windows(2).all(|pair| pair[0] < pair[1]));
                for asset in list {
                    assert!(
                        seen.insert(asset.as_str()),
                        "duplicate asset in diff: {asset}"
                    );
                }
            }

            // Reconstruct (O, N) with bytes and source/cache classification.
            let mut overlay: BTreeMap<String, (Vec<u8>, bool)> = base
                .overlay
                .iter()
                .map(|(k, v)| (k.clone(), (v.to_vec(), base.cache_assets.contains(k))))
                .collect();
            let mut deleted_notify: BTreeMap<String, bool> = base
                .deleted_notify
                .iter()
                .map(|k| (k.clone(), base.cache_assets.contains(k)))
                .collect();

            for asset in diff.release_sources.iter().chain(diff.release_cache.iter()) {
                assert!(
                    overlay.remove(asset).is_some() || deleted_notify.remove(asset).is_some(),
                    "released asset not present in base: {asset}"
                );
            }
            for asset in &diff.delete_sources {
                overlay.remove(asset);
                deleted_notify.insert(asset.clone(), false);
            }
            for asset in &diff.delete_cache {
                overlay.remove(asset);
                deleted_notify.insert(asset.clone(), true);
            }
            let mut expected_put_bytes = 0u64;
            for asset in &diff.put_sources {
                deleted_notify.remove(asset);
                let bytes = target
                    .overlay
                    .get(asset)
                    .expect("put_source in target.overlay");
                expected_put_bytes += bytes.len() as u64;
                overlay.insert(asset.clone(), (bytes.to_vec(), false));
            }
            for asset in &diff.put_cache {
                deleted_notify.remove(asset);
                let bytes = target
                    .overlay
                    .get(asset)
                    .expect("put_cache in target.overlay");
                expected_put_bytes += bytes.len() as u64;
                overlay.insert(asset.clone(), (bytes.to_vec(), true));
            }
            assert_eq!(diff.put_bytes, expected_put_bytes);

            let expected_overlay: BTreeMap<String, (Vec<u8>, bool)> = target
                .overlay
                .iter()
                .map(|(k, v)| (k.clone(), (v.to_vec(), target.cache_assets.contains(k))))
                .collect();
            let expected_deleted: BTreeMap<String, bool> = target
                .deleted_notify
                .iter()
                .map(|k| (k.clone(), target.cache_assets.contains(k)))
                .collect();
            assert_eq!(overlay, expected_overlay);
            assert_eq!(deleted_notify, expected_deleted);
            diff
        }

        let empty = WorkspaceBaseline::empty();
        // Forward A -> B
        let ab = verify_apply(&baseline_a, &baseline_b);
        assert_eq!(
            ab.put_sources,
            vec![
                changed_src,
                delete_to_put_src,
                empty_from_nonempty,
                empty_new
            ]
        );
        assert_eq!(ab.put_cache, vec![cache_changed, cache_delete_to_put]);
        assert_eq!(ab.delete_sources, vec![put_to_delete_src]);
        assert_eq!(ab.delete_cache, vec![cache_put_to_delete]);
        assert_eq!(
            ab.release_sources,
            vec![release_delete_src, release_overlay_src]
        );
        assert_eq!(ab.release_cache, vec![cache_release]);
        // Unchanged same-Arc, different-Arc equal bytes, empty keep, and un-notified deletions are excluded.
        assert!(
            !ab.put_sources
                .iter()
                .any(|k| k == same_arc_src || k == same_bytes_src || k == empty_keep)
        );
        assert!(
            !ab.delete_sources
                .iter()
                .any(|k| k == delete_keep_src || k == unnotified_del_src)
        );
        assert!(!ab.delete_cache.iter().any(|k| k == cache_unnotified_del));
        // Un-notified deletions remain in D for build_batch / blocked_assets.
        assert!(baseline_b.deleted.contains(unnotified_del_src));
        assert!(baseline_b.deleted.contains(cache_unnotified_del));

        // Reversed B -> A (target.id < base.id)
        assert!(baseline_a.id() < baseline_b.id());
        let ba = verify_apply(&baseline_b, &baseline_a);
        assert_eq!(
            ba.put_sources,
            vec![
                changed_src,
                empty_from_nonempty,
                put_to_delete_src,
                release_overlay_src,
            ]
        );
        assert_eq!(
            ba.put_cache,
            vec![cache_changed, cache_put_to_delete, cache_release]
        );
        assert_eq!(
            ba.delete_sources,
            vec![delete_to_put_src, release_delete_src]
        );
        assert_eq!(ba.delete_cache, vec![cache_delete_to_put]);
        assert_eq!(ba.release_sources, vec![empty_new]);
        assert!(ba.release_cache.is_empty());

        // From empty -> A, empty -> B, A -> empty, B -> empty, A -> A.
        verify_apply(&empty, &baseline_a);
        verify_apply(&empty, &baseline_b);
        verify_apply(&baseline_a, &empty);
        verify_apply(&baseline_b, &empty);
        let noop = verify_apply(&baseline_a, &baseline_a);
        assert!(noop.put_sources.is_empty() && noop.put_cache.is_empty());
        assert!(noop.delete_sources.is_empty() && noop.delete_cache.is_empty());
        assert!(noop.release_sources.is_empty() && noop.release_cache.is_empty());
        assert_eq!(noop.put_bytes, 0);

        // Metrics aggregation: full-equivalent vs delta counts and blob file count.
        let mut metrics = WorkspaceResetMetrics::default();
        metrics.record(&baseline_b, &ab, true);
        metrics.record(&baseline_a, &noop, false);
        assert_eq!(
            metrics.full_overlay_entries,
            (baseline_b.overlay.len() + baseline_a.overlay.len()) as u64
        );
        assert_eq!(
            metrics.full_deleted_entries,
            (baseline_b.deleted_notify.len() + baseline_a.deleted_notify.len()) as u64
        );
        assert_eq!(
            metrics.full_overlay_bytes,
            baseline_b.overlay_bytes + baseline_a.overlay_bytes
        );
        assert_eq!(metrics.delta_puts, 6);
        assert_eq!(metrics.delta_deletes, 2);
        assert_eq!(metrics.delta_releases, 3);
        assert_eq!(metrics.blob_bytes_written, ab.put_bytes);
        assert_eq!(metrics.blob_files_written, 1);
    }

    #[test]
    fn reset_blob_cache_shares_one_file_per_transition() {
        let root = std::env::temp_dir().join(format!(
            "bra-blob-cache-test-{}-{}",
            std::process::id(),
            NEXT_BASELINE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let overlay =
            BTreeMap::from([("app|lib/a.dart".to_string(), Arc::<[u8]>::from([1u8, 2, 3]))]);
        let updated: BTreeSet<String> = overlay.keys().cloned().collect();
        let cache = ResetBlobCache::default();
        let get = |key: (u64, u64)| {
            cache.get_or_create(key, || OverlayBlob::create(&root, &overlay, &updated))
        };

        let (first, created) = get((0, 2)).unwrap();
        assert!(created);
        let (second, created) = get((0, 2)).unwrap();
        assert!(!created);
        assert!(Arc::ptr_eq(&first, &second));
        let path = first.metadata.path.clone().unwrap();
        let blob_dir = root.join(".dart_tool/build_runner_accelerator/overlay-blobs");
        assert_eq!(std::fs::read_dir(&blob_dir).unwrap().count(), 1);

        // A different transition gets its own blob.
        let (other, created) = get((2, 3)).unwrap();
        assert!(created);
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(std::fs::read_dir(&blob_dir).unwrap().count(), 2);
        drop(other);
        assert_eq!(std::fs::read_dir(&blob_dir).unwrap().count(), 1);

        // The shared file lives until the last user drops, then the next
        // request for the same transition writes a fresh one.
        drop(first);
        assert!(path.exists());
        drop(second);
        assert!(!path.exists());
        let (third, created) = get((0, 2)).unwrap();
        assert!(created);
        drop(third);
        std::fs::remove_dir_all(root).unwrap();
    }
}
