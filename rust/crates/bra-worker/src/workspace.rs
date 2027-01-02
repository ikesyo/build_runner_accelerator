//! Bounded workspace leases with one package context per resident process.
use super::client::{WorkerClient, WorkerClientMetrics, WorkspaceResetDeltaRequest};
use super::overlay_blob::{OverlayBlob, empty_overlay_blob_metadata};
use super::request::BuildRequest;
use crate::WorkerRuntime;
use bra_model::builder::BuildTo;
use bra_model::protocol::BuildResult;
use bra_model::visibility::AssetVisibility;
use bra_model::worker_artifact::WorkerArtifact;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::iter::Peekable;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::time::{Duration, Instant};

static NEXT_BASELINE_ID: AtomicU64 = AtomicU64::new(1);

bra_core::metrics::define_counter_metrics! {
    /// Per-reset transfer aggregates for the workspace delta path.
    pub struct WorkspaceResetMetrics {
        pub full_overlay_entries => "workspace_reset_full_overlay_entries",
        pub full_deleted_entries => "workspace_reset_full_deleted_entries",
        pub full_overlay_bytes => "workspace_reset_full_overlay_bytes",
        pub delta_puts => "workspace_reset_delta_puts",
        pub delta_deletes => "workspace_reset_delta_deletes",
        pub delta_releases => "workspace_reset_delta_releases",
        pub blob_bytes_written => "workspace_reset_blob_bytes_written",
        pub blob_files_written => "workspace_reset_blob_files_written",
        pub blob_create_attempts => "workspace_reset_blob_create_attempts",
        pub blob_create_bytes => "workspace_reset_blob_create_bytes",
        pub blob_coalesced_waits => "workspace_reset_blob_coalesced_waits",
    }
}

impl WorkspaceResetMetrics {
    fn record(
        &mut self,
        target: &WorkspaceBaseline,
        diff: &WorkspaceBaselineDiff,
        created_blob_file: bool,
        waited_for_blob: bool,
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
        if waited_for_blob {
            self.blob_coalesced_waits += 1;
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

/// Use binary search instead of a linear merge when `hidden` exceeds the input
/// length by more than this factor. For typical large hidden sets (1k-32k,
/// log2 ~ 10-15), binary search does fewer comparisons only above this ratio.
/// Measured on deleted 211 / hidden 30,057: merge 162us vs binary search 60us
/// (hash 7us, but avoids cloning a 30k-entry HashSet per phase cache); on the
/// main case deleted 25,398 / hidden 7,500: merge is ~60% cheaper than hash.
const HIDDEN_BINARY_SEARCH_RATIO: usize = 16;

enum HiddenLookup<'a> {
    Merge {
        hidden: &'a [String],
        cursor: Option<usize>,
    },
    BinarySearch {
        hidden: &'a [String],
    },
}

impl<'a> HiddenLookup<'a> {
    fn new(input_len: usize, hidden: &'a [String]) -> Self {
        if hidden.len() > input_len.saturating_mul(HIDDEN_BINARY_SEARCH_RATIO) {
            Self::BinarySearch { hidden }
        } else {
            Self::Merge {
                hidden,
                cursor: None,
            }
        }
    }

    /// Reports whether `key` is hidden, consuming hidden entries up to it.
    /// Keys must be queried in strictly ascending order; a repeated or
    /// out-of-order key may report `false` even if it is hidden.
    fn contains_advancing(&mut self, key: &str) -> bool {
        match self {
            Self::Merge { hidden, cursor } => {
                // Position at the first candidate on the first query so a
                // hidden prefix sorting before the whole input is skipped
                // by binary search instead of scanned entry by entry.
                let cursor = cursor.get_or_insert_with(|| {
                    hidden.partition_point(|candidate| candidate.as_str() < key)
                });
                while let Some(candidate) = hidden.get(*cursor) {
                    match candidate.as_str().cmp(key) {
                        std::cmp::Ordering::Less => *cursor += 1,
                        std::cmp::Ordering::Equal => {
                            *cursor += 1;
                            return true;
                        }
                        std::cmp::Ordering::Greater => return false,
                    }
                }
                false
            }
            Self::BinarySearch { hidden } => {
                // Keys outside the remaining range need no search; without
                // this, inputs sorting before every hidden entry would
                // re-search the full slice for each entry.
                match hidden.first() {
                    None => return false,
                    Some(first) if key < first.as_str() => return false,
                    _ => {}
                }
                if hidden.last().is_some_and(|last| key > last.as_str()) {
                    *hidden = &[];
                    return false;
                }
                match hidden.binary_search_by(|candidate| candidate.as_str().cmp(key)) {
                    Ok(pos) => {
                        *hidden = &hidden[pos + 1..];
                        true
                    }
                    Err(pos) => {
                        *hidden = &hidden[pos..];
                        false
                    }
                }
            }
        }
    }
}

/// Lazily yields entries from a sorted, unique input iterator whose keys are
/// absent from a sorted, deduplicated `hidden` slice.
struct VisibleEntries<'a, I, F> {
    iter: I,
    key: F,
    hidden: HiddenLookup<'a>,
}

impl<'a, I, F> VisibleEntries<'a, I, F>
where
    I: Iterator,
    F: FnMut(&I::Item) -> &str,
{
    fn new(iter: I, input_len: usize, hidden: &'a [String], key: F) -> Self {
        Self {
            iter,
            key,
            hidden: HiddenLookup::new(input_len, hidden),
        }
    }
}

impl<'a, I, F> Iterator for VisibleEntries<'a, I, F>
where
    I: Iterator,
    F: FnMut(&I::Item) -> &str,
{
    type Item = I::Item;

    fn next(&mut self) -> Option<Self::Item> {
        self.iter
            .by_ref()
            .find(|item| !self.hidden.contains_advancing((self.key)(item)))
    }
}

/// A logical baseline of the phase-visible asset view. Assets already hidden
/// by the phase guard need not be transported or invalidate a resident view.
pub struct WorkspaceBaseline {
    id: u64,
    overlay: Arc<BTreeMap<String, Arc<[u8]>>>,
    deleted: Arc<BTreeSet<String>>,
    deleted_notify: Arc<BTreeSet<String>>,
    cache_assets: Arc<BTreeSet<String>>,
    overlay_bytes: u64,
}

enum PendingBaseline {
    Unchanged(Arc<WorkspaceBaseline>),
    InPlace(Arc<WorkspaceBaseline>),
    Detached(WorkspaceBaseline),
    Transitioning,
}

impl PendingBaseline {
    fn as_ref(&self) -> &WorkspaceBaseline {
        match self {
            Self::Unchanged(baseline) | Self::InPlace(baseline) => baseline,
            Self::Detached(baseline) => baseline,
            Self::Transitioning => unreachable!("pending baseline left transitioning"),
        }
    }

    fn make_mut(&mut self) -> &mut WorkspaceBaseline {
        if matches!(self, Self::Unchanged(_)) {
            let Self::Unchanged(mut previous) = std::mem::replace(self, Self::Transitioning) else {
                unreachable!();
            };
            let next_id = NEXT_BASELINE_ID.fetch_add(1, Ordering::Relaxed);
            if let Some(inner) = Arc::get_mut(&mut previous) {
                inner.id = next_id;
                *self = Self::InPlace(previous);
            } else {
                *self = Self::Detached(WorkspaceBaseline {
                    id: next_id,
                    overlay: Arc::clone(&previous.overlay),
                    deleted: Arc::clone(&previous.deleted),
                    deleted_notify: Arc::clone(&previous.deleted_notify),
                    cache_assets: Arc::clone(&previous.cache_assets),
                    overlay_bytes: previous.overlay_bytes,
                });
            }
        }
        match self {
            Self::InPlace(baseline) => Arc::get_mut(baseline).expect("uniquely held baseline"),
            Self::Detached(baseline) => baseline,
            Self::Unchanged(_) | Self::Transitioning => unreachable!(),
        }
    }

    fn finish(self) -> (Arc<WorkspaceBaseline>, bool) {
        match self {
            Self::Unchanged(previous) => (previous, false),
            Self::InPlace(mutated) => (mutated, true),
            Self::Detached(baseline) => (Arc::new(baseline), true),
            Self::Transitioning => unreachable!("pending baseline left transitioning"),
        }
    }
}

impl WorkspaceBaseline {
    /// Represents the empty epoch baseline (`id == 0`) held by a worker
    /// immediately after `initialize` or `set_package`.
    pub(super) fn empty() -> Arc<Self> {
        Arc::new(Self {
            id: 0,
            overlay: Arc::new(BTreeMap::new()),
            deleted: Arc::new(BTreeSet::new()),
            deleted_notify: Arc::new(BTreeSet::new()),
            cache_assets: Arc::new(BTreeSet::new()),
            overlay_bytes: 0,
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Reports whether `self` and `other` have identical visible state on
    /// every field except `id`.
    pub fn content_eq(&self, other: &Self) -> bool {
        self.overlay == other.overlay
            && self.deleted == other.deleted
            && self.deleted_notify == other.deleted_notify
            && self.cache_assets == other.cache_assets
            && self.overlay_bytes == other.overlay_bytes
    }

    /// Reports whether this baseline matches the phase-visible view of
    /// `(overlay, deleted, deleted_notify)`. `hidden` must be sorted ascending
    /// and deduplicated (e.g. from `AssetVisibility::blocked_assets_cached`).
    pub fn matches(
        &self,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        hidden: &[String],
    ) -> bool {
        // Visible overlay entries must equal the baseline's. Unchanged
        // outputs keep the identical byte allocation, so compare pointers
        // before falling back to byte equality.
        let mut visible =
            VisibleEntries::new(overlay.iter(), overlay.len(), hidden, |(asset, _)| {
                asset.as_str()
            });
        for (asset, bytes) in self.overlay.iter() {
            match visible.next() {
                Some((candidate, candidate_bytes))
                    if candidate == asset
                        && (Arc::ptr_eq(candidate_bytes, bytes)
                            || candidate_bytes.as_ref() == bytes.as_ref()) => {}
                _ => return false,
            }
        }
        if visible.next().is_some() {
            return false;
        }
        VisibleEntries::new(deleted.iter(), deleted.len(), hidden, |asset| {
            asset.as_str()
        })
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

    /// Captures the phase-visible baseline of `(overlay, deleted, deleted_notify)`.
    /// `hidden` must be sorted ascending and deduplicated (e.g. from
    /// `AssetVisibility::blocked_assets_cached`).
    pub fn new(
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        visibility: &AssetVisibility,
        hidden: &[String],
    ) -> Arc<Self> {
        // Rust and Dart still receive the full phase guard on each batch.
        // Keep logical deletions not covered by it, including removed outputs
        // absent from the current plan and visible post-process cleanup.
        let overlay = VisibleEntries::new(overlay.iter(), overlay.len(), hidden, |(asset, _)| {
            asset.as_str()
        })
        .map(|(asset, bytes)| (asset.clone(), Arc::clone(bytes)))
        .collect::<BTreeMap<_, _>>();
        let deleted = VisibleEntries::new(deleted.iter(), deleted.len(), hidden, |asset| {
            asset.as_str()
        })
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
            overlay: Arc::new(overlay),
            deleted: Arc::new(deleted),
            deleted_notify: Arc::new(deleted_notify),
            cache_assets: Arc::new(cache_assets),
            overlay_bytes,
        })
    }

    /// Derives the phase-visible baseline from `previous` by updating only the
    /// non-hidden journal `candidates` recorded since `previous` was verified.
    ///
    /// Returns `(baseline, derived)`. When no candidate changes the visible
    /// state, returns `previous` unchanged with its existing `id` and
    /// `derived == false`. Otherwise allocates a fresh `id`, mutating uniquely
    /// held outer/collection `Arc`s in place and cloning only shared changed
    /// collections so outstanding leases and acknowledged baselines remain
    /// immutable.
    pub fn derive(
        previous: Arc<Self>,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted: &BTreeSet<String>,
        deleted_notify: &BTreeSet<String>,
        visibility: &AssetVisibility,
        hidden: &[String],
        candidates: &[String],
    ) -> (Arc<Self>, bool) {
        let mut unique: Vec<&str> = Vec::new();
        for candidate in candidates {
            if hidden.binary_search(candidate).is_err() {
                unique.push(candidate.as_str());
            }
        }
        if unique.is_empty() {
            return (previous, false);
        }
        unique.sort_unstable();
        unique.dedup();

        let mut state = PendingBaseline::Unchanged(previous);
        for asset in unique {
            let current = state.as_ref();
            let prev_overlay = current.overlay.get(asset);
            let new_overlay = overlay.get(asset);
            let overlay_changed = match (prev_overlay, new_overlay) {
                (None, None) => false,
                (Some(old), Some(new)) => !(Arc::ptr_eq(old, new) || old.as_ref() == new.as_ref()),
                _ => true,
            };
            let prev_overlay_len = prev_overlay.map_or(0, |bytes| bytes.len() as u64);
            let prev_deleted = current.deleted.contains(asset);
            let new_deleted = deleted.contains(asset);
            let deleted_changed = prev_deleted != new_deleted;
            let prev_notify = current.deleted_notify.contains(asset);
            let new_notify = new_deleted && deleted_notify.contains(asset) && new_overlay.is_none();
            let notify_changed = prev_notify != new_notify;
            let prev_cache = current.cache_assets.contains(asset);
            let new_cache = (new_overlay.is_some() || new_notify)
                && visibility.location(asset) == Some(BuildTo::Cache);
            let cache_changed = prev_cache != new_cache;

            if !(overlay_changed || deleted_changed || notify_changed || cache_changed) {
                continue;
            }

            let target = state.make_mut();
            if overlay_changed {
                let map = Arc::make_mut(&mut target.overlay);
                match new_overlay {
                    Some(bytes) => {
                        let new_len = bytes.len() as u64;
                        map.insert(asset.to_owned(), Arc::clone(bytes));
                        target.overlay_bytes = target.overlay_bytes - prev_overlay_len + new_len;
                    }
                    None => {
                        map.remove(asset);
                        target.overlay_bytes -= prev_overlay_len;
                    }
                }
            }
            if deleted_changed {
                let set = Arc::make_mut(&mut target.deleted);
                if new_deleted {
                    set.insert(asset.to_owned());
                } else {
                    set.remove(asset);
                }
            }
            if notify_changed {
                let set = Arc::make_mut(&mut target.deleted_notify);
                if new_notify {
                    set.insert(asset.to_owned());
                } else {
                    set.remove(asset);
                }
            }
            if cache_changed {
                let set = Arc::make_mut(&mut target.cache_assets);
                if new_cache {
                    set.insert(asset.to_owned());
                } else {
                    set.remove(asset);
                }
            }
        }
        state.finish()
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

fn push_partitioned(
    is_cache: bool,
    cache: &mut Vec<String>,
    source: &mut Vec<String>,
    asset: &str,
) {
    if is_cache {
        cache.push(asset.to_owned());
    } else {
        source.push(asset.to_owned());
    }
}

fn push_release(diff: &mut WorkspaceBaselineDiff, asset: &str, state: ResetEntryState<'_>) {
    let is_cache = match state {
        ResetEntryState::Overlay { is_cache, .. } | ResetEntryState::Deleted { is_cache } => {
            is_cache
        }
    };
    push_partitioned(
        is_cache,
        &mut diff.release_cache,
        &mut diff.release_sources,
        asset,
    );
}

fn push_target_only(diff: &mut WorkspaceBaselineDiff, asset: &str, state: ResetEntryState<'_>) {
    match state {
        ResetEntryState::Overlay { bytes, is_cache } => {
            diff.put_bytes += bytes.len() as u64;
            push_partitioned(is_cache, &mut diff.put_cache, &mut diff.put_sources, asset);
        }
        ResetEntryState::Deleted { is_cache } => {
            push_partitioned(
                is_cache,
                &mut diff.delete_cache,
                &mut diff.delete_sources,
                asset,
            );
        }
    }
}

fn push_changed(
    diff: &mut WorkspaceBaselineDiff,
    asset: &str,
    base: ResetEntryState<'_>,
    target: ResetEntryState<'_>,
) {
    let unchanged = match (base, target) {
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
            a_cache == b_cache
                && (Arc::ptr_eq(a_bytes, b_bytes)
                    || (a_bytes.len() == b_bytes.len() && a_bytes.as_ref() == b_bytes.as_ref()))
        }
        (
            ResetEntryState::Deleted { is_cache: a_cache },
            ResetEntryState::Deleted { is_cache: b_cache },
        ) => a_cache == b_cache,
        _ => false,
    };
    if !unchanged {
        push_target_only(diff, asset, target);
    }
}

pub struct WorkspaceLease {
    pub trace_context: Option<bra_telemetry::CapturedContext>,
    pub queued: Option<std::time::Instant>,
    pub application: usize,
    pub package: String,
    pub requests: Arc<Vec<BuildRequest>>,
    pub range: Range<usize>,
    pub baseline: Arc<WorkspaceBaseline>,
}

pub struct WorkspaceCompletion {
    pub worker: usize,
    pub application: usize,
    pub range: Range<usize>,
    pub results: io::Result<Vec<BuildResult>>,
    pub dep_graph: BTreeMap<String, Vec<String>>,
    pub api_fingerprints: BTreeMap<String, Option<bra_model::protocol::ApiFingerprintRecord>>,
    pub elapsed: Duration,
    pub startup: Duration,
}

pub enum WorkspaceEvent {
    Completed(WorkspaceCompletion),
    Failed { worker: usize, error: String },
}

pub struct WorkspaceDispatch {
    pub(super) leases: Vec<mpsc::SyncSender<WorkspaceLease>>,
    pub(super) completions: mpsc::Receiver<WorkspaceEvent>,
    pub(super) initial_packages: Vec<Option<String>>,
    pub(super) seeded: Vec<bool>,
    pub(super) adaptive_expansion: bool,
    pub(super) resolver_cap: Option<usize>,
}

impl WorkspaceDispatch {
    pub fn worker_count(&self) -> usize {
        self.leases.len()
    }

    pub fn initial_packages(&self) -> Vec<Option<String>> {
        self.initial_packages.clone()
    }

    pub fn seeded_slots(&self) -> &[bool] {
        &self.seeded
    }

    pub fn adaptive_expansion(&self) -> bool {
        self.adaptive_expansion
    }

    pub fn resolver_cap(&self) -> Option<usize> {
        self.resolver_cap
    }

    pub fn send(&self, worker: usize, mut lease: WorkspaceLease) -> io::Result<()> {
        lease.queued = bra_telemetry::enabled().then(std::time::Instant::now);
        self.leases[worker]
            .send(lease)
            .map_err(|_| io::Error::other("workspace worker disconnected"))
    }

    pub fn receive(&self) -> io::Result<WorkspaceEvent> {
        let _wait = bra_telemetry::wall::Span::new("controller_wait");
        self.completions
            .recv()
            .map_err(|_| io::Error::other("workspace completion channel disconnected"))
    }
}

/// Outcome of [`ResetBlobCache::get_or_create`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetBlobDisposition {
    Created,
    Hit,
    Waited,
}

enum BlobSlot {
    InFlight(Arc<InFlightBlob>),
    Ready(Weak<OverlayBlob>),
}

enum InFlightState {
    Pending,
    Ready(Arc<OverlayBlob>),
    Failed(io::ErrorKind, String),
    Aborted,
}

struct InFlightBlob {
    state: Mutex<InFlightState>,
    ready: Condvar,
}

impl InFlightBlob {
    fn new() -> Self {
        Self {
            state: Mutex::new(InFlightState::Pending),
            ready: Condvar::new(),
        }
    }
}

/// Shares one immutable overlay blob between workers resetting through the
/// same `(base, target)` transition, which always carries identical puts.
/// Concurrent misses for the same key coalesce behind a single creator.
/// Entries are weak: the file lives until the last in-flight reset using it
/// finishes, then the blob's `Drop` removes it.
#[derive(Default)]
pub(super) struct ResetBlobCache {
    entries: Mutex<HashMap<(u64, u64), BlobSlot>>,
    #[cfg(test)]
    waiter_attached: (Mutex<usize>, Condvar),
}

impl ResetBlobCache {
    #[cfg(test)]
    fn wait_for_waiters(&self, expected: usize) {
        let (lock, cvar) = &self.waiter_attached;
        let mut count = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *count < expected {
            count = cvar
                .wait(count)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Returns the shared blob for `key`, creating it at most once per live
    /// cohort. Lock nesting depth is strictly 1 (`entries` and
    /// `inflight.state` are never held simultaneously).
    fn get_or_create(
        &self,
        key: (u64, u64),
        create: impl FnOnce() -> io::Result<OverlayBlob>,
    ) -> io::Result<(Arc<OverlayBlob>, ResetBlobDisposition)> {
        let mut create = Some(create);
        loop {
            enum LookupAction {
                Hit(Arc<OverlayBlob>),
                Wait(Arc<InFlightBlob>),
                Create(Arc<InFlightBlob>),
            }

            let action = {
                let mut entries = self
                    .entries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match entries.get(&key) {
                    Some(BlobSlot::Ready(weak)) => {
                        if let Some(blob) = weak.upgrade() {
                            LookupAction::Hit(blob)
                        } else {
                            entries.retain(|_, slot| match slot {
                                BlobSlot::Ready(entry) => entry.strong_count() > 0,
                                BlobSlot::InFlight(_) => true,
                            });
                            let inflight = Arc::new(InFlightBlob::new());
                            entries.insert(key, BlobSlot::InFlight(Arc::clone(&inflight)));
                            LookupAction::Create(inflight)
                        }
                    }
                    Some(BlobSlot::InFlight(inflight)) => LookupAction::Wait(Arc::clone(inflight)),
                    None => {
                        entries.retain(|_, slot| match slot {
                            BlobSlot::Ready(entry) => entry.strong_count() > 0,
                            BlobSlot::InFlight(_) => true,
                        });
                        let inflight = Arc::new(InFlightBlob::new());
                        entries.insert(key, BlobSlot::InFlight(Arc::clone(&inflight)));
                        LookupAction::Create(inflight)
                    }
                }
            };

            match action {
                LookupAction::Hit(blob) => return Ok((blob, ResetBlobDisposition::Hit)),
                LookupAction::Wait(inflight) => {
                    let _wait = bra_telemetry::wall::Span::new("reset_overlay_blob_wait");
                    #[cfg(test)]
                    {
                        let (lock, cvar) = &self.waiter_attached;
                        let mut count =
                            lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        *count += 1;
                        cvar.notify_all();
                    }
                    let mut state = inflight
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    while matches!(*state, InFlightState::Pending) {
                        state = inflight
                            .ready
                            .wait(state)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    match &*state {
                        InFlightState::Ready(blob) => {
                            return Ok((Arc::clone(blob), ResetBlobDisposition::Waited));
                        }
                        InFlightState::Failed(kind, message) => {
                            return Err(io::Error::new(*kind, message.clone()));
                        }
                        InFlightState::Aborted => continue,
                        InFlightState::Pending => unreachable!(),
                    }
                }
                LookupAction::Create(inflight) => {
                    struct InFlightGuard<'a> {
                        cache: &'a ResetBlobCache,
                        key: (u64, u64),
                        inflight: Arc<InFlightBlob>,
                        active: bool,
                    }

                    impl Drop for InFlightGuard<'_> {
                        fn drop(&mut self) {
                            if !self.active {
                                return;
                            }
                            {
                                let mut entries = self
                                    .cache
                                    .entries
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                if matches!(
                                    entries.get(&self.key),
                                    Some(BlobSlot::InFlight(current))
                                        if Arc::ptr_eq(current, &self.inflight)
                                ) {
                                    entries.remove(&self.key);
                                }
                            }
                            {
                                let mut state = self
                                    .inflight
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                *state = InFlightState::Aborted;
                                self.inflight.ready.notify_all();
                            }
                        }
                    }

                    let mut guard = InFlightGuard {
                        cache: self,
                        key,
                        inflight: Arc::clone(&inflight),
                        active: true,
                    };
                    let result = (create.take().expect("create closure consumed once"))();
                    match result {
                        Ok(blob) => {
                            let blob = Arc::new(blob);
                            {
                                let mut entries = self
                                    .entries
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                entries.insert(key, BlobSlot::Ready(Arc::downgrade(&blob)));
                            }
                            {
                                let mut state = inflight
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                *state = InFlightState::Ready(Arc::clone(&blob));
                                inflight.ready.notify_all();
                            }
                            guard.active = false;
                            return Ok((blob, ResetBlobDisposition::Created));
                        }
                        Err(error) => {
                            let kind = error.kind();
                            let message = error.to_string();
                            {
                                let mut entries = self
                                    .entries
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                if matches!(
                                    entries.get(&key),
                                    Some(BlobSlot::InFlight(current))
                                        if Arc::ptr_eq(current, &inflight)
                                ) {
                                    entries.remove(&key);
                                }
                            }
                            {
                                let mut state = inflight
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                *state = InFlightState::Failed(kind, message);
                                inflight.ready.notify_all();
                            }
                            guard.active = false;
                            return Err(error);
                        }
                    }
                }
            }
        }
    }
}

/// Zero-allocation 2-way merge of two sorted string slices in ascending order,
/// deduplicating equal entries defensively.
struct SortedMerge<'a> {
    left: &'a [String],
    right: &'a [String],
}

impl<'a> SortedMerge<'a> {
    fn new(left: &'a [String], right: &'a [String]) -> Self {
        Self { left, right }
    }
}

impl<'a> Iterator for SortedMerge<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        match (self.left.first(), self.right.first()) {
            (Some(l), Some(r)) => match l.cmp(r) {
                std::cmp::Ordering::Less => {
                    self.left = &self.left[1..];
                    Some(l.as_str())
                }
                std::cmp::Ordering::Greater => {
                    self.right = &self.right[1..];
                    Some(r.as_str())
                }
                std::cmp::Ordering::Equal => {
                    self.left = &self.left[1..];
                    self.right = &self.right[1..];
                    Some(l.as_str())
                }
            },
            (Some(l), None) => {
                self.left = &self.left[1..];
                Some(l.as_str())
            }
            (None, Some(r)) => {
                self.right = &self.right[1..];
                Some(r.as_str())
            }
            (None, None) => None,
        }
    }
}

pub(super) struct WorkspaceWorkerFactory<'a> {
    pub(super) reset_blobs: ResetBlobCache,
    pub(super) workspace: &'a dyn WorkerRuntime,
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

/// Resident state of a workspace dispatch worker parked between dispatches.
///
/// Only workers whose active package and delta-reset baseline state are
/// provably known are parked; workers that fail initialization, package
/// switch, reset, batch RPC, or panic are retired instead. A worker that ran
/// a lease carries per-build Dart state (read caches, produced outputs, and
/// sent-report ledgers) that the overlay baseline does not describe, so its
/// first lease in a later dispatch starts with a non-preserving package
/// switch that clears that state and advances the reset epoch before any
/// baseline delta is sent.
pub(super) struct ParkedWorkspaceWorker {
    pub(super) worker: WorkerClient,
    pub(super) package: Option<String>,
    pub(super) acked_baseline: Arc<WorkspaceBaseline>,
    pub(super) synchronized_empty: Option<Arc<WorkspaceBaseline>>,
    pub(super) fresh_empty_context: bool,
    pub(super) needs_build_boundary: bool,
}

impl ParkedWorkspaceWorker {
    /// Wraps a read-only preflight-initialized worker whose resolver context
    /// is proven fresh and empty at the epoch's initial baseline.
    pub(super) fn from_preflight(worker: WorkerClient, package: String) -> Self {
        Self {
            worker,
            package: Some(package),
            acked_baseline: WorkspaceBaseline::empty(),
            synchronized_empty: None,
            fresh_empty_context: true,
            needs_build_boundary: false,
        }
    }
}

#[derive(Default)]
pub(super) struct WorkspaceWorkerOutcome {
    pub(super) parked: Option<ParkedWorkspaceWorker>,
    pub(super) starts: u64,
    pub(super) initializes: u64,
    pub(super) package_switches: u64,
    pub(super) resets: u64,
    pub(super) reset_metrics: WorkspaceResetMetrics,
    pub(super) retired_metrics: WorkerClientMetrics,
    pub(super) error: Option<String>,
}

pub(super) fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        format!("workspace worker thread panicked: {message}")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        format!("workspace worker thread panicked: {message}")
    } else {
        "workspace worker thread panicked".to_owned()
    }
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
/// once across the whole session. Every error/panic reports an event so the
/// controller never waits for a slot whose thread disappeared silently.
pub(super) fn run_worker(
    index: usize,
    factory: &WorkspaceWorkerFactory<'_>,
    leases: mpsc::Receiver<WorkspaceLease>,
    completions: mpsc::Sender<WorkspaceEvent>,
    seed: Option<ParkedWorkspaceWorker>,
) -> WorkspaceWorkerOutcome {
    let mut outcome = WorkspaceWorkerOutcome::default();
    let empty_baseline = WorkspaceBaseline::empty();
    let (
        mut worker,
        mut package,
        mut acked_baseline,
        mut synchronized_empty,
        mut fresh_empty_context,
        mut needs_build_boundary,
    ) = match seed {
        Some(parked) => (
            Some(parked.worker),
            parked.package,
            parked.acked_baseline,
            parked.synchronized_empty,
            parked.fresh_empty_context,
            parked.needs_build_boundary,
        ),
        None => (None, None, Arc::clone(&empty_baseline), None, false, false),
    };
    let body = catch_unwind(AssertUnwindSafe(|| {
        let mut retire_worker = false;
        let mut ran_lease = false;
        while let Ok(lease) = leases.recv() {
            let _context = bra_telemetry::attach(lease.trace_context.clone());
            let interval = super::request::annotate_batch(
                bra_telemetry::wall::Span::new("worker_lease"),
                lease.requests.get(lease.range.clone()).unwrap_or_default(),
                Some(&lease.package),
            );
            if let Some(queued) = lease.queued {
                interval.attribute("queue.wait.us", queued.elapsed().as_micros() as u64);
            }
            let mut elapsed = Duration::ZERO;
            let mut startup = Duration::ZERO;
            let result: io::Result<Vec<BuildResult>> = (|| {
                if worker.is_none() {
                    let phase_started = Instant::now();
                    let start_result = (|| -> io::Result<()> {
                        let artifact = factory
                            .artifact
                            .get_or_init(|| {
                                factory.workspace.resolve_worker_artifact(
                                    factory.dart_binary,
                                    factory.worker_executable,
                                    factory.auto_worker_artifact,
                                )
                            })
                            .as_ref()
                            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
                        let mut client = WorkerClient::start(
                            factory.workspace,
                            factory.dart_binary,
                            factory.worker_executable,
                            artifact,
                        )?;
                        client.stage_asset_digests(factory.asset_digests.clone());
                        worker = Some(client);
                        outcome.starts += 1;
                        Ok(())
                    })();
                    startup += phase_started.elapsed();
                    start_result?;
                }
                let client = worker.as_mut().expect("started worker");
                ran_lease = true;
                let package_changed = package.as_ref() != Some(&lease.package);
                if package_changed || needs_build_boundary {
                    let phase_started = Instant::now();
                    let switch_result = (|| -> io::Result<()> {
                        let preserved = if package.is_some() {
                            // Cross-build boundary: ordinary source edits and Dart-side
                            // per-build caches/report ledgers are not described by the
                            // parked overlay baseline. A non-preserving switch (even
                            // to the same package) clears that state and advances the
                            // epoch; the lease baseline is then sent from empty.
                            let preserved =
                                match client.set_package(&lease.package, !needs_build_boundary) {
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
                            if let Err(error) = client.initialize(
                                factory.workspace.root(),
                                &lease.package,
                                factory.phase_count,
                                &factory.restrictions,
                                factory.retained_output_guard,
                            ) {
                                retire_worker = true;
                                return Err(error);
                            }
                            outcome.initializes += 1;
                            false
                        };
                        package = Some(lease.package.clone());
                        if !preserved {
                            acked_baseline = Arc::clone(&empty_baseline);
                            synchronized_empty = None;
                            fresh_empty_context = true;
                        }
                        needs_build_boundary = false;
                        Ok(())
                    })();
                    startup += phase_started.elapsed();
                    switch_result?;
                }
                let unchanged = Arc::ptr_eq(&acked_baseline, &lease.baseline)
                    || synchronized_empty
                        .as_ref()
                        .is_some_and(|empty| Arc::ptr_eq(empty, &lease.baseline));
                let requests = &lease.requests[lease.range.clone()];
                let prepared_batch = match resolver_baseline_action(
                    requests,
                    unchanged,
                    fresh_empty_context && lease.baseline.is_empty(),
                ) {
                    ResolverBaselineAction::Reuse => {
                        if fresh_empty_context && lease.baseline.is_empty() {
                            synchronized_empty = Some(Arc::clone(&lease.baseline));
                            fresh_empty_context = false;
                        }
                        None
                    }
                    ResolverBaselineAction::Reset => {
                        let phase_started = Instant::now();
                        let reset_outcome = (|| -> io::Result<_> {
                            let target = &lease.baseline;
                            let diff = acked_baseline.diff(target);
                            let mut created_blob_file = false;
                            let mut waited_for_blob = false;
                            let blob = if diff.put_sources.is_empty() && diff.put_cache.is_empty() {
                                None
                            } else {
                                let _spool = bra_telemetry::wall::Span::new("reset_overlay_spool");
                                let mut create_attempted = false;
                                let blob_result = factory.reset_blobs.get_or_create(
                                    (diff.base_id, diff.target_id),
                                    || {
                                        create_attempted = true;
                                        let _write = bra_telemetry::wall::Span::new(
                                            "reset_overlay_blob_write",
                                        );
                                        OverlayBlob::create_sorted(
                                            factory.workspace.root(),
                                            &target.overlay,
                                            SortedMerge::new(&diff.put_sources, &diff.put_cache),
                                        )
                                    },
                                );
                                if create_attempted {
                                    outcome.reset_metrics.blob_create_attempts += 1;
                                    outcome.reset_metrics.blob_create_bytes += diff.put_bytes;
                                }
                                let (blob, disposition) = blob_result?;
                                created_blob_file = disposition == ResetBlobDisposition::Created;
                                waited_for_blob = disposition == ResetBlobDisposition::Waited;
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
                            let reset_result = client
                                .send_reset_resolver_delta(&WorkspaceResetDeltaRequest {
                                    epoch: client.reset_epoch,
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
                                    let prepared = client.prepare_batch_frame(
                                        requests,
                                        factory.visibility,
                                        &lease.baseline.deleted,
                                    )?;
                                    if let Err(error) = client.receive_reset_resolver_delta(pending)
                                    {
                                        client.discard_prepared_batch_frame(prepared);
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
                            outcome.reset_metrics.record(
                                target,
                                &diff,
                                created_blob_file,
                                waited_for_blob,
                            );
                            acked_baseline = Arc::clone(target);
                            synchronized_empty = None;
                            fresh_empty_context = false;
                            Ok(prepared)
                        })();
                        startup += phase_started.elapsed();
                        Some(reset_outcome?)
                    }
                    // Keep the last ACKed baseline unchanged so the next normal
                    // lease sends diff(acked, lease) directly across skipped ones.
                    ResolverBaselineAction::Skip => {
                        synchronized_empty = None;
                        fresh_empty_context = false;
                        None
                    }
                };
                let started = Instant::now();
                let result = match prepared_batch {
                    Some(prepared) => client.build_batch_prepared(
                        factory.workspace,
                        requests,
                        &lease.baseline.overlay,
                        &lease.baseline.deleted,
                        factory.visibility,
                        prepared,
                    ),
                    None => client.build_batch(
                        factory.workspace,
                        requests,
                        &lease.baseline.overlay,
                        &lease.baseline.deleted,
                        factory.visibility,
                    ),
                };
                elapsed = started.elapsed();
                result
            })();
            let failed = if let Err(error) = &result {
                // Any worker-side error (artifact resolution, startup, init,
                // switch, reset, blob, or batch RPC) leaves the worker's
                // stream or baseline state unknown; record it on the joined
                // outcome before transferring the result and retire the worker
                // instead of parking it for a later dispatch.
                outcome.error.get_or_insert_with(|| error.to_string());
                retire_worker = true;
                true
            } else {
                false
            };
            if retire_worker && let Some(retired) = worker.take() {
                outcome.retired_metrics.add(retired.metrics());
            }
            let dep_graph = worker
                .as_mut()
                .map(|client| std::mem::take(&mut client.dep_graph))
                .unwrap_or_default();
            let api_fingerprints = worker
                .as_mut()
                .map(|client| std::mem::take(&mut client.api_fingerprints))
                .unwrap_or_default();
            if completions
                .send(WorkspaceEvent::Completed(WorkspaceCompletion {
                    worker: index,
                    application: lease.application,
                    range: lease.range,
                    results: result,
                    dep_graph,
                    api_fingerprints,
                    elapsed,
                    startup,
                }))
                .is_err()
                || failed
            {
                break;
            }
        }
        if !retire_worker && let Some(client) = worker.take() {
            outcome.parked = Some(ParkedWorkspaceWorker {
                worker: client,
                package,
                acked_baseline,
                synchronized_empty,
                fresh_empty_context,
                needs_build_boundary: needs_build_boundary || ran_lease,
            });
        }
    }));
    if let Err(payload) = body {
        let error = panic_message(payload);
        outcome.error = Some(error.clone());
        let _ = completions.send(WorkspaceEvent::Failed {
            worker: index,
            error,
        });
        if let Some(retired) = worker.take() {
            outcome.retired_metrics.add(retired.metrics());
        }
        if let Some(parked) = outcome.parked.take() {
            outcome.retired_metrics.add(parked.worker.metrics());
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
        use bra_model::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use bra_model::graph::{ActionState, GraphState};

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
        let hidden = vec![hidden_output.to_owned()];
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
            *baseline.deleted,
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
        use bra_model::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use bra_model::graph::{ActionState, GraphState};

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
        let hidden: Vec<String> = Vec::new();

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
        metrics.record(&baseline_b, &ab, true, false);
        metrics.record(&baseline_a, &noop, false, true);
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
        assert_eq!(metrics.blob_coalesced_waits, 1);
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

        let (first, disposition) = get((0, 2)).unwrap();
        assert_eq!(disposition, ResetBlobDisposition::Created);
        let (second, disposition) = get((0, 2)).unwrap();
        assert_eq!(disposition, ResetBlobDisposition::Hit);
        assert!(Arc::ptr_eq(&first, &second));
        let path = first.metadata.path.clone().unwrap();
        let blob_dir = root.join(".dart_tool/build_runner_accelerator/overlay-blobs");
        assert_eq!(std::fs::read_dir(&blob_dir).unwrap().count(), 1);

        // A different transition gets its own blob.
        let (other, disposition) = get((2, 3)).unwrap();
        assert_eq!(disposition, ResetBlobDisposition::Created);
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
        let (third, disposition) = get((0, 2)).unwrap();
        assert_eq!(disposition, ResetBlobDisposition::Created);
        drop(third);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reset_blob_cache_single_flight_coalesces_concurrent_misses() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        let root = std::env::temp_dir().join(format!(
            "bra-blob-sf-test-{}-{}",
            std::process::id(),
            NEXT_BASELINE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let overlay = BTreeMap::from([
            ("app|lib/a.dart".to_string(), Arc::<[u8]>::from([1u8, 2, 3])),
            ("app|lib/b.dart".to_string(), Arc::<[u8]>::from([4u8, 5])),
        ]);
        let updated: BTreeSet<String> = overlay.keys().cloned().collect();
        let cache = ResetBlobCache::default();
        let attempts = AtomicUsize::new(0);
        let workers = 8;
        let entry_barrier = Barrier::new(workers);
        let release_latch = (Mutex::new(false), Condvar::new());
        let creator_entered = (Mutex::new(false), Condvar::new());

        let results: Vec<(Arc<OverlayBlob>, ResetBlobDisposition)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        entry_barrier.wait();
                        cache
                            .get_or_create((1, 2), || {
                                attempts.fetch_add(1, Ordering::SeqCst);
                                {
                                    let mut entered = creator_entered.0.lock().unwrap();
                                    *entered = true;
                                    creator_entered.1.notify_all();
                                }
                                let mut released = release_latch.0.lock().unwrap();
                                while !*released {
                                    released = release_latch.1.wait(released).unwrap();
                                }
                                OverlayBlob::create(&root, &overlay, &updated)
                            })
                            .unwrap()
                    })
                })
                .collect();

            // Wait until the single creator has entered create() and all peer
            // waiters have attached to the InFlight handle, then release.
            {
                let mut entered = creator_entered.0.lock().unwrap();
                while !*entered {
                    entered = creator_entered.1.wait(entered).unwrap();
                }
            }
            cache.wait_for_waiters(workers - 1);
            {
                let mut released = release_latch.0.lock().unwrap();
                *released = true;
                release_latch.1.notify_all();
            }

            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let created_count = results
            .iter()
            .filter(|(_, d)| *d == ResetBlobDisposition::Created)
            .count();
        let waited_count = results
            .iter()
            .filter(|(_, d)| *d == ResetBlobDisposition::Waited)
            .count();
        assert_eq!(created_count, 1);
        assert_eq!(waited_count, workers - 1);
        // Keep all returned Arcs alive during pointer comparison.
        let first = &results[0].0;
        assert!(results.iter().all(|(blob, _)| Arc::ptr_eq(first, blob)));
        let path = first.metadata.path.clone().unwrap();
        assert!(path.exists());
        drop(results);
        assert!(!path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reset_blob_cache_shares_error_with_cohort_and_clears_slot() {
        use std::sync::atomic::AtomicUsize;

        let root = std::env::temp_dir().join(format!(
            "bra-blob-err-test-{}-{}",
            std::process::id(),
            NEXT_BASELINE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let overlay =
            BTreeMap::from([("app|lib/a.dart".to_string(), Arc::<[u8]>::from([9u8, 8, 7]))]);
        let updated: BTreeSet<String> = overlay.keys().cloned().collect();
        let cache = ResetBlobCache::default();
        let attempts = AtomicUsize::new(0);
        let creator_entered = (Mutex::new(false), Condvar::new());
        let release_latch = (Mutex::new(false), Condvar::new());

        let (creator_res, waiter_res) = std::thread::scope(|scope| {
            let creator = scope.spawn(|| {
                cache.get_or_create((3, 4), || {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    {
                        let mut entered = creator_entered.0.lock().unwrap();
                        *entered = true;
                        creator_entered.1.notify_all();
                    }
                    let mut released = release_latch.0.lock().unwrap();
                    while !*released {
                        released = release_latch.1.wait(released).unwrap();
                    }
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "simulated disk failure",
                    ))
                })
            });

            {
                let mut entered = creator_entered.0.lock().unwrap();
                while !*entered {
                    entered = creator_entered.1.wait(entered).unwrap();
                }
            }
            let waiter = scope.spawn(|| {
                cache.get_or_create((3, 4), || {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    OverlayBlob::create(&root, &overlay, &updated)
                })
            });
            cache.wait_for_waiters(1);
            {
                let mut released = release_latch.0.lock().unwrap();
                *released = true;
                release_latch.1.notify_all();
            }

            (creator.join().unwrap(), waiter.join().unwrap())
        });

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let c_err = creator_res.err().expect("creator should fail");
        let w_err = waiter_res
            .err()
            .expect("waiter should receive shared error");
        assert_eq!(c_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(w_err.kind(), io::ErrorKind::PermissionDenied);
        assert!(w_err.to_string().contains("simulated disk failure"));

        // Slot was removed, so a subsequent request creates successfully.
        let (blob, disposition) = cache
            .get_or_create((3, 4), || OverlayBlob::create(&root, &overlay, &updated))
            .unwrap();
        assert_eq!(disposition, ResetBlobDisposition::Created);
        drop(blob);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reset_blob_cache_panic_wakes_waiters_and_recovers() {
        let root = std::env::temp_dir().join(format!(
            "bra-blob-panic-test-{}-{}",
            std::process::id(),
            NEXT_BASELINE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let overlay = BTreeMap::from([("app|lib/a.dart".to_string(), Arc::<[u8]>::from([5u8, 6]))]);
        let updated: BTreeSet<String> = overlay.keys().cloned().collect();
        let cache = ResetBlobCache::default();
        let creator_entered = (Mutex::new(false), Condvar::new());
        let release_latch = (Mutex::new(false), Condvar::new());

        let (creator_panicked, waiter_res) = std::thread::scope(|scope| {
            let creator = scope.spawn(|| {
                catch_unwind(AssertUnwindSafe(|| {
                    let _ = cache.get_or_create((7, 8), || {
                        {
                            let mut entered = creator_entered.0.lock().unwrap();
                            *entered = true;
                            creator_entered.1.notify_all();
                        }
                        let mut released = release_latch.0.lock().unwrap();
                        while !*released {
                            released = release_latch.1.wait(released).unwrap();
                        }
                        panic!("simulated creator panic");
                    });
                }))
                .is_err()
            });

            {
                let mut entered = creator_entered.0.lock().unwrap();
                while !*entered {
                    entered = creator_entered.1.wait(entered).unwrap();
                }
            }
            let waiter = scope.spawn(|| {
                cache.get_or_create((7, 8), || OverlayBlob::create(&root, &overlay, &updated))
            });
            cache.wait_for_waiters(1);
            {
                let mut released = release_latch.0.lock().unwrap();
                *released = true;
                release_latch.1.notify_all();
            }

            (creator.join().unwrap(), waiter.join().unwrap())
        });

        assert!(creator_panicked);
        let (blob, disposition) = waiter_res.expect("waiter should recover after creator panic");
        assert_eq!(disposition, ResetBlobDisposition::Created);
        assert_eq!(blob.metadata.length, 2);
        drop(blob);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sorted_merge_matches_btree_union_and_deduplicates() {
        let left = vec![
            "app|a.dart".to_owned(),
            "app|c.dart".to_owned(),
            "app|e.dart".to_owned(),
        ];
        let right = vec![
            "app|b.dart".to_owned(),
            "app|c.dart".to_owned(),
            "app|d.dart".to_owned(),
            "app|f.dart".to_owned(),
        ];
        let merged: Vec<&str> = SortedMerge::new(&left, &right).collect();
        assert_eq!(
            merged,
            vec![
                "app|a.dart",
                "app|b.dart",
                "app|c.dart",
                "app|d.dart",
                "app|e.dart",
                "app|f.dart",
            ]
        );
    }

    #[test]
    fn sorted_hidden_baseline_matches_hash_reference() {
        use bra_model::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use bra_model::graph::{ActionState, GraphState};
        use std::collections::HashSet;

        struct Xorshift64(u64);

        impl Xorshift64 {
            fn next_u64(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }

            fn gen_range(&mut self, upper: usize) -> usize {
                (self.next_u64() as usize) % upper
            }

            fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
                (self.next_u64() % denominator) < numerator
            }
        }

        struct RefBaseline {
            overlay: BTreeMap<String, Arc<[u8]>>,
            deleted: BTreeSet<String>,
            deleted_notify: BTreeSet<String>,
            cache_assets: BTreeSet<String>,
            overlay_bytes: u64,
        }

        fn ref_new(
            overlay: &BTreeMap<String, Arc<[u8]>>,
            deleted: &BTreeSet<String>,
            deleted_notify: &BTreeSet<String>,
            visibility: &AssetVisibility,
            hidden: &HashSet<String>,
        ) -> RefBaseline {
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
            RefBaseline {
                overlay,
                deleted,
                deleted_notify,
                cache_assets,
                overlay_bytes,
            }
        }

        fn ref_matches(
            baseline: &RefBaseline,
            overlay: &BTreeMap<String, Arc<[u8]>>,
            deleted: &BTreeSet<String>,
            deleted_notify: &BTreeSet<String>,
            hidden: &HashSet<String>,
        ) -> bool {
            let mut visible = overlay.iter().filter(|(asset, _)| !hidden.contains(*asset));
            for (asset, bytes) in &baseline.overlay {
                match visible.next() {
                    Some((candidate, candidate_bytes))
                        if candidate == asset
                            && (Arc::ptr_eq(candidate_bytes, bytes)
                                || candidate_bytes.as_ref() == bytes.as_ref()) => {}
                    _ => return false,
                }
            }
            if visible.next().is_some() {
                return false;
            }
            deleted
                .iter()
                .filter(|asset| !hidden.contains(*asset))
                .eq(baseline.deleted.iter())
                && baseline
                    .deleted
                    .intersection(deleted_notify)
                    .filter(|asset| !baseline.overlay.contains_key(*asset))
                    .eq(baseline.deleted_notify.iter())
        }

        fn make_key(index: usize) -> String {
            format!("app|lib/a_{index:05}.dart")
        }

        fn build_visibility(cache_keys: Vec<String>) -> AssetVisibility {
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
                        outputs: cache_keys,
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
            AssetVisibility::from_specs(&[], &state, &config)
        }

        let shared_pool: Vec<Arc<[u8]>> = vec![
            Arc::from(&b""[..]),
            Arc::from(&b"alpha"[..]),
            Arc::from(&b"beta-longer"[..]),
            Arc::from(&b"gamma"[..]),
        ];

        let verify_case = |label: &str,
                           universe: &[String],
                           overlay: &BTreeMap<String, Arc<[u8]>>,
                           deleted: &BTreeSet<String>,
                           deleted_notify: &BTreeSet<String>,
                           hidden: &[String],
                           visibility: &AssetVisibility,
                           rng: &mut Xorshift64| {
            let hidden_set: HashSet<String> = hidden.iter().cloned().collect();
            let actual =
                WorkspaceBaseline::new(overlay, deleted, deleted_notify, visibility, hidden);
            let expected = ref_new(overlay, deleted, deleted_notify, visibility, &hidden_set);

            assert_eq!(*actual.overlay, expected.overlay, "{label}: overlay");
            assert_eq!(*actual.deleted, expected.deleted, "{label}: deleted");
            assert_eq!(
                *actual.deleted_notify, expected.deleted_notify,
                "{label}: deleted_notify"
            );
            assert_eq!(
                *actual.cache_assets, expected.cache_assets,
                "{label}: cache_assets"
            );
            assert_eq!(
                actual.overlay_bytes, expected.overlay_bytes,
                "{label}: overlay_bytes"
            );

            // No change.
            assert_eq!(
                actual.matches(overlay, deleted, deleted_notify, hidden),
                ref_matches(&expected, overlay, deleted, deleted_notify, &hidden_set),
                "{label}: unchanged"
            );

            // Identical bytes in a fresh Arc (must still match). Use the
            // first visible key so the byte-equality path is exercised.
            if let Some((first_key, first_val)) =
                overlay.iter().find(|(key, _)| !hidden_set.contains(*key))
            {
                let mut cloned_overlay = overlay.clone();
                cloned_overlay.insert(first_key.clone(), Arc::from(first_val.as_ref()));
                assert_eq!(
                    actual.matches(&cloned_overlay, deleted, deleted_notify, hidden),
                    ref_matches(
                        &expected,
                        &cloned_overlay,
                        deleted,
                        deleted_notify,
                        &hidden_set
                    ),
                    "{label}: fresh Arc same bytes"
                );
            }

            // Hidden-only mutations (overlay and deleted).
            if !hidden.is_empty() {
                let h_key = &hidden[rng.gen_range(hidden.len())];
                let mut m_overlay = overlay.clone();
                if m_overlay.contains_key(h_key) {
                    m_overlay.remove(h_key);
                } else {
                    m_overlay.insert(h_key.clone(), Arc::from(&b"hidden-mut"[..]));
                }
                let mut m_deleted = deleted.clone();
                if !m_deleted.remove(h_key) {
                    m_deleted.insert(h_key.clone());
                }
                assert_eq!(
                    actual.matches(&m_overlay, &m_deleted, deleted_notify, hidden),
                    ref_matches(
                        &expected,
                        &m_overlay,
                        &m_deleted,
                        deleted_notify,
                        &hidden_set
                    ),
                    "{label}: hidden-only mutation"
                );
            }

            // Visible-only overlay mutation.
            if let Some(v_key) = universe.iter().find(|k| !hidden_set.contains(*k)) {
                let mut m_overlay = overlay.clone();
                m_overlay.insert(v_key.clone(), Arc::from(&b"visible-changed-bytes"[..]));
                assert_eq!(
                    actual.matches(&m_overlay, deleted, deleted_notify, hidden),
                    ref_matches(&expected, &m_overlay, deleted, deleted_notify, &hidden_set),
                    "{label}: visible overlay change"
                );

                // Visible deleted mutation.
                let mut m_deleted = deleted.clone();
                if !m_deleted.remove(v_key) {
                    m_deleted.insert(v_key.clone());
                }
                assert_eq!(
                    actual.matches(overlay, &m_deleted, deleted_notify, hidden),
                    ref_matches(&expected, overlay, &m_deleted, deleted_notify, &hidden_set),
                    "{label}: visible deleted change"
                );
            }

            // Notify-only mutation.
            if !universe.is_empty() {
                let n_key = &universe[rng.gen_range(universe.len())];
                let mut m_notify = deleted_notify.clone();
                if !m_notify.remove(n_key) {
                    m_notify.insert(n_key.clone());
                }
                assert_eq!(
                    actual.matches(overlay, deleted, &m_notify, hidden),
                    ref_matches(&expected, overlay, deleted, &m_notify, &hidden_set),
                    "{label}: notify-only change"
                );
            }

            // Combined random mutation.
            if !universe.is_empty() {
                let mut m_overlay = overlay.clone();
                let mut m_deleted = deleted.clone();
                let mut m_notify = deleted_notify.clone();
                for _ in 0..3 {
                    let key = &universe[rng.gen_range(universe.len())];
                    match rng.gen_range(3) {
                        0 => {
                            if rng.chance(1, 2) {
                                m_overlay.remove(key);
                            } else {
                                m_overlay.insert(key.clone(), Arc::from(&b"mutated"[..]));
                            }
                        }
                        1 => {
                            if !m_deleted.remove(key) {
                                m_deleted.insert(key.clone());
                            }
                        }
                        _ => {
                            if !m_notify.remove(key) {
                                m_notify.insert(key.clone());
                            }
                        }
                    }
                }
                assert_eq!(
                    actual.matches(&m_overlay, &m_deleted, &m_notify, hidden),
                    ref_matches(&expected, &m_overlay, &m_deleted, &m_notify, &hidden_set),
                    "{label}: random mutation"
                );
            }
        };

        let mut rng = Xorshift64(0x5eed_cafe_1234_5678);
        let default_visibility = AssetVisibility::default();

        // Edge case 1: empty everything.
        verify_case(
            "empty",
            &[],
            &BTreeMap::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &[],
            &default_visibility,
            &mut rng,
        );

        // Edge case 2: all hidden.
        {
            let universe: Vec<String> = (0..20).map(make_key).collect();
            let overlay: BTreeMap<_, _> = universe[..10]
                .iter()
                .map(|k| (k.clone(), Arc::clone(&shared_pool[1])))
                .collect();
            let deleted: BTreeSet<_> = universe[5..].iter().cloned().collect();
            let notify: BTreeSet<_> = universe[10..15].iter().cloned().collect();
            verify_case(
                "all_hidden",
                &universe,
                &overlay,
                &deleted,
                &notify,
                &universe,
                &default_visibility,
                &mut rng,
            );
        }

        // Edge case 3: disjoint hidden (interleaved before, between, and after).
        {
            let universe: Vec<String> = (0..40).map(make_key).collect();
            let overlay: BTreeMap<_, _> = universe
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 4 == 1)
                .map(|(_, k)| (k.clone(), Arc::clone(&shared_pool[2])))
                .collect();
            let deleted: BTreeSet<_> = universe
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 4 == 3)
                .map(|(_, k)| k.clone())
                .collect();
            let notify = deleted.clone();
            let hidden: Vec<String> = universe
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == 0)
                .map(|(_, k)| k.clone())
                .collect();
            verify_case(
                "disjoint",
                &universe,
                &overlay,
                &deleted,
                &notify,
                &hidden,
                &default_visibility,
                &mut rng,
            );
        }

        // Edge case 4: hidden contains first and last keys with partial overlap.
        {
            let universe: Vec<String> = (0..30).map(make_key).collect();
            let overlay: BTreeMap<_, _> = universe
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == 0)
                .map(|(_, k)| (k.clone(), Arc::clone(&shared_pool[1])))
                .collect();
            let deleted: BTreeSet<_> = universe.iter().cloned().collect();
            let notify: BTreeSet<_> = universe
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 3 == 0)
                .map(|(_, k)| k.clone())
                .collect();
            let hidden = vec![
                universe[0].clone(),
                universe[10].clone(),
                universe[15].clone(),
                universe[29].clone(),
            ];
            let vis = build_visibility(vec![universe[2].clone(), universe[9].clone()]);
            verify_case(
                "first_last_hidden",
                &universe,
                &overlay,
                &deleted,
                &notify,
                &hidden,
                &vis,
                &mut rng,
            );
        }

        // Edge case 5: inverted ratio (input ~10, hidden ~5,000) -> BinarySearch.
        {
            let universe: Vec<String> = (0..5_020).map(make_key).collect();
            let mut hidden = Vec::with_capacity(5_000);
            for (i, k) in universe.iter().enumerate() {
                if i < 5_000 {
                    hidden.push(k.clone());
                }
            }
            let mut overlay = BTreeMap::new();
            let mut deleted = BTreeSet::new();
            let mut notify = BTreeSet::new();
            for idx in [0, 1, 250, 2_500, 4_999, 5_000, 5_005, 5_010, 5_015, 5_019] {
                overlay.insert(universe[idx].clone(), Arc::clone(&shared_pool[idx % 4]));
            }
            for idx in [
                0, 100, 1_000, 4_998, 4_999, 5_001, 5_002, 5_012, 5_018, 5_019,
            ] {
                deleted.insert(universe[idx].clone());
                if idx % 2 == 0 {
                    notify.insert(universe[idx].clone());
                }
            }
            assert!(matches!(
                HiddenLookup::new(overlay.len(), &hidden),
                HiddenLookup::BinarySearch { .. }
            ));
            assert!(matches!(
                HiddenLookup::new(deleted.len(), &hidden),
                HiddenLookup::BinarySearch { .. }
            ));
            verify_case(
                "small_input_large_hidden",
                &universe,
                &overlay,
                &deleted,
                &notify,
                &hidden,
                &default_visibility,
                &mut rng,
            );
        }

        // Edge case 6: main ratio (input ~5,000, hidden ~10) -> Merge.
        {
            let universe: Vec<String> = (0..5_000).map(make_key).collect();
            let overlay: BTreeMap<_, _> = universe
                .iter()
                .enumerate()
                .map(|(i, k)| (k.clone(), Arc::clone(&shared_pool[i % 4])))
                .collect();
            let deleted: BTreeSet<_> = universe.iter().cloned().collect();
            let notify: BTreeSet<_> = universe
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 5 == 0)
                .map(|(_, k)| k.clone())
                .collect();
            let hidden: Vec<String> = [0, 1, 50, 500, 1_234, 2_500, 3_333, 4_000, 4_998, 4_999]
                .into_iter()
                .map(|i| universe[i].clone())
                .collect();
            assert!(matches!(
                HiddenLookup::new(overlay.len(), &hidden),
                HiddenLookup::Merge { .. }
            ));
            assert!(matches!(
                HiddenLookup::new(deleted.len(), &hidden),
                HiddenLookup::Merge { .. }
            ));
            verify_case(
                "large_input_small_hidden",
                &universe,
                &overlay,
                &deleted,
                &notify,
                &hidden,
                &default_visibility,
                &mut rng,
            );
        }

        // Edge case 7: exact strategy cutoff (hidden == 16 * input_len is
        // Merge, one more hidden entry is BinarySearch), plus skewed ranges
        // where every hidden key sorts before or after every input key.
        for (label, hidden_len, hidden_offset) in [
            ("cutoff_merge", 160, 0),
            ("cutoff_binary_search", 161, 0),
            ("hidden_all_before", 500, 0),
            ("hidden_all_after", 500, 1_000),
        ] {
            let universe: Vec<String> = (0..1_600).map(make_key).collect();
            let overlay: BTreeMap<_, _> = universe[500..510]
                .iter()
                .map(|k| (k.clone(), Arc::clone(&shared_pool[1])))
                .collect();
            let deleted: BTreeSet<_> = universe[500..510].iter().cloned().collect();
            let notify: BTreeSet<_> = universe[500..505].iter().cloned().collect();
            let hidden: Vec<String> = universe[hidden_offset..hidden_offset + hidden_len].to_vec();
            if hidden_len == 160 {
                assert!(matches!(
                    HiddenLookup::new(deleted.len(), &hidden),
                    HiddenLookup::Merge { .. }
                ));
            }
            if hidden_len == 161 {
                assert!(matches!(
                    HiddenLookup::new(deleted.len(), &hidden),
                    HiddenLookup::BinarySearch { .. }
                ));
            }
            verify_case(
                label,
                &universe,
                &overlay,
                &deleted,
                &notify,
                &hidden,
                &default_visibility,
                &mut rng,
            );
        }

        // Randomized cases across sizes and densities on both sides of the threshold.
        for case_idx in 0..250 {
            let universe_len = match case_idx % 5 {
                0 => rng.gen_range(16),
                1 => 20 + rng.gen_range(60),
                2 => 80 + rng.gen_range(120),
                _ => 1 + rng.gen_range(80),
            };
            let universe: Vec<String> = (0..universe_len).map(make_key).collect();
            let (input_pct, hidden_pct) = match case_idx % 4 {
                0 => (5, 85),  // small input, large hidden (exercises BinarySearch)
                1 => (85, 5),  // large input, small hidden (exercises Merge)
                2 => (50, 50), // balanced
                _ => (30, 30),
            };

            let mut overlay = BTreeMap::new();
            let mut deleted = BTreeSet::new();
            let mut notify = BTreeSet::new();
            let mut hidden = Vec::new();
            let mut cache_keys = Vec::new();

            for key in &universe {
                if rng.chance(input_pct, 100) {
                    let bytes = if rng.chance(1, 2) {
                        Arc::clone(&shared_pool[rng.gen_range(shared_pool.len())])
                    } else {
                        Arc::from(format!("v{}", rng.next_u64() % 16).into_bytes())
                    };
                    overlay.insert(key.clone(), bytes);
                }
                if rng.chance(input_pct, 100) {
                    deleted.insert(key.clone());
                }
                if rng.chance(50, 100) {
                    notify.insert(key.clone());
                }
                if rng.chance(hidden_pct, 100) {
                    hidden.push(key.clone());
                }
                if rng.chance(25, 100) {
                    cache_keys.push(key.clone());
                }
            }

            let vis = if cache_keys.is_empty() {
                default_visibility.clone()
            } else {
                build_visibility(cache_keys)
            };
            verify_case(
                &format!("rand_{case_idx}"),
                &universe,
                &overlay,
                &deleted,
                &notify,
                &hidden,
                &vis,
                &mut rng,
            );
        }
    }

    #[test]
    fn derive_cache_cleanup_deletion_preserves_cache_assets_immutability_and_in_place() {
        use bra_model::builder::{BuilderDefinition, BuilderKind, RustBuildConfig};
        use bra_model::graph::{ActionState, GraphState};

        let cache_part = "app|lib/model.g.part";
        let cache_other = "app|lib/other.g.part";
        let source_out = "app|lib/model.g.dart";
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
                    outputs: vec![cache_part.into(), cache_other.into()],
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

        let mut overlay = BTreeMap::from([
            (
                cache_part.to_owned(),
                Arc::<[u8]>::from(&b"hello world"[..]),
            ),
            (source_out.to_owned(), Arc::<[u8]>::from(&b"final"[..])),
        ]);
        let mut deleted = BTreeSet::new();
        let mut notify = BTreeSet::new();
        let previous = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &[]);
        let previous_id = previous.id();
        assert_eq!(previous.overlay_bytes, 16);
        assert!(previous.cache_assets.contains(cache_part));

        // Cleanup deletion removes the generated cache part from overlay and
        // marks it deleted+notified; cache_assets membership is unchanged.
        overlay.remove(cache_part);
        deleted.insert(cache_part.to_owned());
        notify.insert(cache_part.to_owned());

        // Hold an extra reference to `previous` to verify copy-on-write
        // immutability of outstanding leases/acked baselines.
        let held = Arc::clone(&previous);
        let (derived, changed) = WorkspaceBaseline::derive(
            previous,
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &[],
            &[cache_part.to_owned()],
        );
        assert!(changed);
        assert_ne!(derived.id(), previous_id);
        let expected = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &[]);
        assert!(derived.content_eq(&expected));
        assert!(!derived.overlay.contains_key(cache_part));
        assert!(derived.deleted.contains(cache_part));
        assert!(derived.deleted_notify.contains(cache_part));
        assert!(derived.cache_assets.contains(cache_part));
        assert_eq!(derived.overlay_bytes, 5);
        // Unchanged collection Arc is shared; held previous baseline is intact.
        assert!(Arc::ptr_eq(&held.cache_assets, &derived.cache_assets));
        assert_eq!(held.id(), previous_id);
        assert!(held.overlay.contains_key(cache_part));
        assert!(held.deleted.is_empty());
        assert!(held.deleted_notify.is_empty());
        assert_eq!(held.overlay_bytes, 16);

        // When uniquely held, derivation mutates the outer Arc in place with
        // a fresh id and updates only changed collections.
        drop(held);
        let derived_ptr = Arc::as_ptr(&derived);
        let derived_id = derived.id();
        overlay.insert(cache_other.to_owned(), Arc::<[u8]>::from(&b"part2"[..]));
        let (in_place, changed) = WorkspaceBaseline::derive(
            derived,
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &[],
            &[cache_other.to_owned()],
        );
        assert!(changed);
        assert_eq!(Arc::as_ptr(&in_place), derived_ptr);
        assert_ne!(in_place.id(), derived_id);
        let expected = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &[]);
        assert!(in_place.content_eq(&expected));
        assert_eq!(in_place.overlay_bytes, 10);
    }

    #[test]
    fn derive_handles_duplicates_cancellations_hidden_and_zero_length() {
        let visibility = AssetVisibility::default();
        let visible_a = "app|lib/a.dart";
        let visible_b = "app|lib/b.dart";
        let hidden_h = "app|lib/h.dart";
        let hidden = vec![hidden_h.to_owned()];

        let mut overlay = BTreeMap::from([
            (visible_a.to_owned(), Arc::<[u8]>::from(&b"aaaa"[..])),
            (hidden_h.to_owned(), Arc::<[u8]>::from(&b"h1"[..])),
        ]);
        let mut deleted = BTreeSet::new();
        let mut notify = BTreeSet::new();
        let base = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &hidden);
        let base_id = base.id();

        // Hidden-only candidates reuse the original Arc and id even when the
        // hidden asset changed in overlay, deleted, and deleted_notify.
        overlay.remove(hidden_h);
        deleted.insert(hidden_h.to_owned());
        notify.insert(hidden_h.to_owned());
        let (after_hidden, changed) = WorkspaceBaseline::derive(
            Arc::clone(&base),
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &hidden,
            &[hidden_h.to_owned(), hidden_h.to_owned()],
        );
        assert!(!changed);
        assert!(Arc::ptr_eq(&after_hidden, &base));
        assert_eq!(after_hidden.id(), base_id);

        // Cancelling changes (replaced with equal bytes in a fresh Arc, or
        // added and removed before derive) reuse the original Arc and id.
        overlay.insert(visible_a.to_owned(), Arc::<[u8]>::from(&b"aaaa"[..]));
        let (after_cancel, changed) = WorkspaceBaseline::derive(
            Arc::clone(&base),
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &hidden,
            &[
                visible_a.to_owned(),
                visible_b.to_owned(),
                visible_a.to_owned(),
            ],
        );
        assert!(!changed);
        assert!(Arc::ptr_eq(&after_cancel, &base));
        assert_eq!(after_cancel.id(), base_id);

        // Duplicate candidates adjust overlay_bytes once and handle zero-length
        // entries as present (suppressing deleted_notify while present).
        overlay.insert(
            visible_a.to_owned(),
            Arc::<[u8]>::from(&b"longer-value"[..]),
        );
        overlay.insert(visible_b.to_owned(), Arc::<[u8]>::from(&b""[..]));
        deleted.insert(visible_b.to_owned());
        notify.insert(visible_b.to_owned());
        let (after_dup, changed) = WorkspaceBaseline::derive(
            Arc::clone(&base),
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &hidden,
            &[
                visible_a.to_owned(),
                visible_b.to_owned(),
                visible_a.to_owned(),
                visible_b.to_owned(),
                hidden_h.to_owned(),
            ],
        );
        assert!(changed);
        assert_ne!(after_dup.id(), base_id);
        let expected = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &hidden);
        assert!(after_dup.content_eq(&expected));
        assert_eq!(after_dup.overlay_bytes, 12);
        assert!(after_dup.overlay.contains_key(visible_b));
        assert!(!after_dup.deleted_notify.contains(visible_b));

        // Removing the zero-length overlay entry exposes deleted_notify.
        overlay.remove(visible_b);
        let (after_rm, changed) = WorkspaceBaseline::derive(
            after_dup,
            &overlay,
            &deleted,
            &notify,
            &visibility,
            &hidden,
            &[visible_b.to_owned(), visible_b.to_owned()],
        );
        assert!(changed);
        let expected = WorkspaceBaseline::new(&overlay, &deleted, &notify, &visibility, &hidden);
        assert!(after_rm.content_eq(&expected));
        assert_eq!(after_rm.overlay_bytes, 12);
        assert!(after_rm.deleted_notify.contains(visible_b));
    }
}
