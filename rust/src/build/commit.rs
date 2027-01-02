use crate::builder::RustBuildConfig;
use crate::graph::{GRAPH_SCHEMA_VERSION, GraphState};
use crate::metrics::graph_file_size;
use crate::plan::output_path;
use crate::snapshot::{AssetSnapshot, Snapshot, SnapshotLookup};
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use super::recovery::Change;
use super::snapshot;
use super::transaction::{PendingOutput, PendingTransaction, SourceEdit};

const PARALLEL_COMMIT_THRESHOLD: usize = 32;
const MIN_COMMIT_OPS_PER_WORKER: usize = 16;
pub(super) const MAX_COMMIT_IO_WORKERS: usize = 4;

pub(super) struct GraphSaveMetrics {
    pub(super) graph_save_us: u128,
    pub(super) graph_save_bytes: u64,
    pub(super) graph_save_skipped: bool,
    pub(super) post_scan_us: u128,
    pub(super) post_assets_us: u128,
    /// Builder outputs actually written to disk by this commit. Outputs
    /// whose journaled change was already satisfied are not counted, and
    /// neither are deletions or shared-part source edits.
    pub(super) written_outputs: usize,
}

/// All plan and staged-state evidence needed to publish one successful build.
pub(super) struct CommitInputs<'a> {
    pub(super) only_check: bool,
    pub(super) keep_modified_outputs: bool,
    /// Only the explicit CLI policy creates persistent demand-reuse history.
    pub(super) explicit_keep_modified_outputs: bool,
    pub(super) workspace: &'a Workspace,
    pub(super) state_path: &'a Path,
    pub(super) build_config: &'a RustBuildConfig,
    pub(super) config_digest: String,
    pub(super) scanned_packages: &'a BTreeSet<String>,
    pub(super) expected_outputs: BTreeSet<String>,
    /// Ordinary watch builds must keep source evidence from build start so
    /// edits that arrive after an action read are still dirty next cycle.
    pub(super) source_snapshot_evidence:
        Option<(&'a crate::snapshot::Snapshot, &'a BTreeSet<String>)>,
    /// Filtered watch builds must not mark source changes that arrived after
    /// their initial snapshot as already incorporated by the completed build.
    pub(super) filtered_snapshot_evidence: Option<(
        &'a crate::snapshot::Snapshot,
        &'a BTreeSet<String>,
        &'a crate::snapshot::Snapshot,
    )>,
    pub(super) scan_policy: Option<&'a crate::snapshot::ScanPolicy>,
    pub(super) transaction: PendingTransaction,
}

/// Persists changed configuration/snapshot metadata without running actions.
/// The save is skipped when metadata and resolver edges are unchanged. IO and
/// encoding errors propagate to the caller.
pub(super) fn save_no_work(
    state: &mut GraphState,
    state_path: &Path,
    config_digest: &str,
    current_snapshot: BTreeMap<String, AssetSnapshot>,
    graph_load_bytes: u64,
) -> io::Result<GraphSaveMetrics> {
    let _no_work = crate::wall::Span::new("no_work_metadata");
    let skipped = !state.update_metadata_if_changed(config_digest, current_snapshot);
    if skipped {
        return Ok(GraphSaveMetrics {
            graph_save_us: 0,
            graph_save_bytes: graph_load_bytes,
            graph_save_skipped: true,
            post_scan_us: 0,
            post_assets_us: 0,
            written_outputs: 0,
        });
    }
    let graph_save_started = Instant::now();
    let save = crate::wall::Span::new("graph_save");
    state.save(state_path)?;
    drop(save);
    Ok(GraphSaveMetrics {
        graph_save_us: graph_save_started.elapsed().as_micros(),
        graph_save_bytes: graph_file_size(state_path),
        graph_save_skipped: false,
        post_scan_us: 0,
        post_assets_us: 0,
        written_outputs: 0,
    })
}

/// Publishes staged outputs, deletions, and graph state after all actions pass.
/// Publication is protected by an undo journal, recovered before graph reuse.
/// Individual files are atomic; the output tree is not simultaneously atomic.
pub(super) fn commit(
    state: &mut GraphState,
    inputs: CommitInputs<'_>,
) -> io::Result<GraphSaveMetrics> {
    let path = inputs.state_path.to_owned();
    commit_inner(state, inputs).map_err(|error| {
        if super::recovery::pending(&path) {
            io::Error::other(format!("commit publication failed: {error}. Undo journal preserved; retry the same native command to restore the previous outputs and graph before rebuilding. Do not clear native state."))
        } else {
            error
        }
    })
}

fn commit_inner(state: &mut GraphState, inputs: CommitInputs<'_>) -> io::Result<GraphSaveMetrics> {
    // Stock verify publishes neither artifacts nor graph, even on success.
    if inputs.only_check {
        verify_outputs(state, &inputs)?;
        return Ok(GraphSaveMetrics {
            graph_save_us: 0,
            graph_save_bytes: graph_file_size(inputs.state_path),
            graph_save_skipped: true,
            post_scan_us: 0,
            post_assets_us: 0,
            written_outputs: 0,
        });
    }
    let CommitInputs {
        only_check: _,
        keep_modified_outputs,
        explicit_keep_modified_outputs,
        workspace,
        state_path,
        build_config,
        config_digest,
        scanned_packages,
        expected_outputs,
        source_snapshot_evidence,
        filtered_snapshot_evidence,
        scan_policy,
        transaction,
    } = inputs;

    let transaction_changed = collect_transaction_changed(&transaction);

    let undo = crate::wall::Span::new("commit_undo_prepare");
    let PreparedJournal {
        mutations,
        deletion_paths,
        pending_output_paths,
    } = prepare_journal(
        workspace,
        state_path,
        state.verified_disk_hash(),
        build_config,
        &expected_outputs,
        &transaction,
    )?;
    let journaled = !mutations.is_empty();
    drop(undo);

    // No phase or asset RPC can read the overlay once all actions have succeeded.
    // Release its references so committing each output can free its buffer.
    let written_outputs: BTreeSet<_> = if keep_modified_outputs {
        transaction.pending_outputs.keys().cloned().collect()
    } else {
        BTreeSet::new()
    };
    drop(transaction.overlay);
    let parallelism = commit_io_parallelism();
    let outputs = crate::wall::Span::new("output_commit");
    boundary("before_deletions")?;
    // Commit only after every dirty action succeeded. Cache-built part files
    // are kept below .dart_tool and are visible to later phases through the
    // overlay and the cache-aware reader.
    if transaction.clean_artifact_tree {
        let path = workspace
            .root
            .join(".dart_tool/build_runner_accelerator/cache");
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    // Remove pending deletions and obsolete action outputs before publishing
    // new results: a new post-process action may reuse a dynamic output from a
    // deleted action.
    execute_deletions_with_parallelism(deletion_paths, parallelism)?;
    for (action_key, _) in transaction.deleted_actions {
        state.actions.remove(&action_key);
    }
    boundary("after_deletions")?;
    let write_targets = collect_write_targets(
        transaction.pending_outputs,
        pending_output_paths,
        &mutations,
    );
    let published_outputs = execute_writes_with_parallelism(&write_targets, parallelism)?;
    drop(write_targets);
    for (key, action) in transaction.pending_actions {
        state.actions.insert(key, action);
    }
    for (asset, edit) in &transaction.source_edits {
        let bytes = &edit.updated;
        let path = workspace.path_for_asset(asset)?;
        if fs::read(&path)?.as_slice() != edit.original.as_ref() {
            return Err(io::Error::other(
                "shared-part source changed during publication; undo evidence preserved",
            ));
        }
        if mutations.contains(&path) {
            super::recovery::write_output(&path, bytes)?;
            boundary("after_output")?;
        }
    }
    update_graph_metadata(
        state,
        build_config,
        transaction.pending_stock_inputs,
        transaction.pending_stock_globs,
    );
    drop(outputs);
    let metadata = crate::wall::Span::new("commit_metadata");
    workspace.clear_asset_caches()?;
    // Retain demand reuse even after ordinary builds repair upstream bytes.
    // Only explicit demand policy creates sticky history. Both ordinary and
    // filtered builds re-select implicit legacy retention from the resolved
    // runner on every invocation, including after a version upgrade.
    state.retained_output_state |= explicit_keep_modified_outputs;
    state.schema_version = GRAPH_SCHEMA_VERSION;
    state.config_digest = config_digest;
    drop(metadata);
    let scan = crate::wall::Span::new("post_snapshot");
    let source_edits = &transaction.source_edits;
    let source_evidence = source_snapshot_evidence
        .or_else(|| filtered_snapshot_evidence.map(|(initial, generated, _)| (initial, generated)));
    // Reconciliation replaces ordinary sources with build-start evidence
    // anyway. Read transaction changes from disk first so a deleted primary
    // input loses its resolver edges before reconciliation restores its digest.
    let reuse_source = source_evidence.map(|(initial, generated)| {
        let changed = &transaction_changed;
        move |asset: &str| {
            if generated.contains(asset) || changed.contains(asset) {
                return None;
            }
            initial.get(asset).filter(|entry| entry.exists)
        }
    });
    let (mut post_snapshot, post_scan_us, post_assets_us) = snapshot::scan_committed(
        workspace,
        state,
        build_config,
        scanned_packages,
        reuse_source
            .as_ref()
            .map(|reuse| reuse as SnapshotLookup<'_>),
        source_evidence.map(|(initial, _)| initial),
        scan_policy,
    )?;
    // Retention can restore a deleted output's logical digest. Honor the
    // physical scan first, even for a report made before deletePrimaryInput.
    for asset in &transaction_changed {
        if post_snapshot.get(asset).is_some_and(|entry| !entry.exists) {
            state.resolver_dep_graph.remove(asset);
        }
    }
    if transaction.clean_artifact_tree {
        // Undemanded cache outputs may have neither an action nor a scan
        // entry. Require a journaled cache mutation and rule out rewrites
        // and surviving package files before dropping their outgoing edges.
        state.resolver_dep_graph.retain(|asset, _| {
            let Ok(cache) = workspace.cache_path_for_asset(asset) else {
                return true;
            };
            !mutations.contains(&cache)
                || !matches!(cache.try_exists(), Ok(false))
                || !matches!(
                    workspace
                        .path_for_asset(asset)
                        .and_then(|path| path.try_exists()),
                    Ok(false)
                )
        });
    }
    reconcile_post_snapshot(
        &mut post_snapshot,
        state,
        source_edits,
        source_snapshot_evidence,
        filtered_snapshot_evidence,
        keep_modified_outputs,
        &written_outputs,
    );
    drop(scan);
    invalidate_transaction_evidence(
        state,
        &transaction_changed,
        &transaction.reported_deps,
        &post_snapshot,
    );
    let update = crate::wall::Span::new("graph_update_assets");
    state.update_assets(post_snapshot);
    drop(update);
    let graph_save_started = Instant::now();
    let save = crate::wall::Span::new("graph_save");
    boundary("before_graph")?;
    state.save(state_path)?;
    boundary("after_graph")?;
    if journaled {
        super::recovery::finish(state_path)?;
    }
    drop(save);
    Ok(GraphSaveMetrics {
        graph_save_us: graph_save_started.elapsed().as_micros(),
        graph_save_bytes: graph_file_size(state_path),
        graph_save_skipped: false,
        post_scan_us,
        post_assets_us,
        written_outputs: published_outputs,
    })
}

fn location_path(
    workspace: &Workspace,
    location: crate::builder::BuildTo,
    asset: &str,
) -> io::Result<std::path::PathBuf> {
    match location {
        crate::builder::BuildTo::Source => workspace.path_for_asset(asset),
        crate::builder::BuildTo::Cache => workspace.cache_path_for_asset(asset),
    }
}

/// Baseline edges can outlive the build that adopted them. Keep a fresh
/// resolver replacement or an identical rewrite, but never carry outgoing
/// edges from superseded bytes into the next build's cycle check.
/// GraphState::update_assets separately drops explicitly missing origins, even
/// when reported or omitted from this transaction's change set.
pub(super) fn invalidate_transaction_evidence(
    state: &mut GraphState,
    changed: &BTreeSet<String>,
    reported_deps: &HashSet<String>,
    next: &Snapshot,
) {
    state.supersede_api_fingerprint_reports(changed);
    for asset in changed {
        if reported_deps.contains(asset) {
            continue;
        }
        let unchanged = state
            .assets
            .get(asset)
            .zip(next.get(asset))
            .is_some_and(|(old, new)| old.exists && new.exists && old.digest == new.digest);
        if !unchanged {
            state.resolver_dep_graph.remove(asset);
        }
    }
}

/// Assets whose bytes this transaction writes, deletes, or source-edits. A
/// fingerprint learned during the build describes the bytes the walk read,
/// which a later change may postdate; the graph update drops those assets'
/// reported fingerprints with this set.
fn collect_transaction_changed(transaction: &PendingTransaction) -> BTreeSet<String> {
    let mut transaction_changed: BTreeSet<String> =
        transaction.pending_outputs.keys().cloned().collect();
    for (_, asset) in &transaction.pending_deletions {
        transaction_changed.insert(asset.clone());
    }
    for (_, action) in &transaction.deleted_actions {
        transaction_changed.extend(action.outputs.iter().cloned());
    }
    for asset in transaction.source_edits.keys() {
        transaction_changed.insert(asset.clone());
    }
    transaction_changed
}

struct PreparedJournal {
    mutations: BTreeSet<PathBuf>,
    deletion_paths: Vec<PathBuf>,
    pending_output_paths: Vec<PathBuf>,
}

/// Resolves filesystem paths to delete before writing new outputs: explicit
/// pending deletions followed by obsolete action outputs not claimed by
/// `expected_outputs`.
fn resolve_deletion_paths(
    workspace: &Workspace,
    build_config: &RustBuildConfig,
    expected_outputs: &BTreeSet<String>,
    transaction: &PendingTransaction,
) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::with_capacity(transaction.pending_deletions.len());
    for (location, asset) in &transaction.pending_deletions {
        paths.push(location_path(workspace, *location, asset)?);
    }
    for (_, action) in &transaction.deleted_actions {
        let builder = build_config
            .definition(&action.builder)
            .ok_or_else(|| io::Error::other("previous builder unavailable"))?;
        for asset in &action.outputs {
            if !expected_outputs.contains(asset) {
                paths.push(output_path(workspace, builder, asset)?);
            }
        }
    }
    Ok(paths)
}

fn prepare_journal(
    workspace: &Workspace,
    state_path: &Path,
    verified_graph_hash: Option<&[u8; 32]>,
    build_config: &RustBuildConfig,
    expected_outputs: &BTreeSet<String>,
    transaction: &PendingTransaction,
) -> io::Result<PreparedJournal> {
    let mut changes = BTreeMap::new();
    if transaction.clean_artifact_tree {
        collect_cache_deletions(
            &workspace
                .root
                .join(".dart_tool/build_runner_accelerator/cache"),
            &mut changes,
        )?;
    }
    let deletion_paths =
        resolve_deletion_paths(workspace, build_config, expected_outputs, transaction)?;
    for path in &deletion_paths {
        changes.insert(path.clone(), Change::Delete);
    }
    let mut pending_output_paths = Vec::with_capacity(transaction.pending_outputs.len());
    for (asset, output) in &transaction.pending_outputs {
        let path = output_path(workspace, &output.builder, asset)?;
        pending_output_paths.push(path.clone());
        let remove_first = changes.contains_key(&path);
        changes.insert(
            path,
            Change::Write {
                bytes: &output.bytes,
                digest: output.digest.clone(),
                remove_first,
            },
        );
    }
    for (asset, edit) in &transaction.source_edits {
        let (original, bytes) = (&edit.original, &edit.updated);
        let path = workspace.path_for_asset(asset)?;
        if fs::read(&path)?.as_slice() != original.as_ref() {
            return Err(io::Error::other(
                "shared-part source changed before publication; retry",
            ));
        }
        let remove_first = changes.contains_key(&path);
        changes.insert(
            path,
            Change::Write {
                bytes,
                digest: crate::digest::digest_bytes(bytes),
                remove_first,
            },
        );
    }
    let mutations = if changes.is_empty() {
        BTreeSet::new()
    } else {
        super::recovery::prepare(state_path, changes, verified_graph_hash)?
    };
    Ok(PreparedJournal {
        mutations,
        deletion_paths,
        pending_output_paths,
    })
}

pub(super) fn commit_io_parallelism() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

pub(super) fn commit_io_worker_count(item_count: usize, parallelism: usize) -> usize {
    if item_count < PARALLEL_COMMIT_THRESHOLD || has_boundary_hook() {
        1
    } else {
        parallelism
            .min(MAX_COMMIT_IO_WORKERS)
            .min(item_count / MIN_COMMIT_OPS_PER_WORKER)
            .max(1)
    }
}

fn deduplicate_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    if paths.len() <= 1 {
        return paths;
    }
    let mut seen = HashSet::with_capacity(paths.len());
    paths
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

fn collect_write_targets(
    pending_outputs: BTreeMap<String, PendingOutput>,
    pending_output_paths: Vec<PathBuf>,
    mutations: &BTreeSet<PathBuf>,
) -> Vec<(PathBuf, Arc<[u8]>)> {
    let mut targets: Vec<(PathBuf, Arc<[u8]>)> = Vec::with_capacity(pending_outputs.len());
    let mut by_path: HashMap<PathBuf, usize> = HashMap::with_capacity(pending_outputs.len());
    for (output, path) in pending_outputs.into_values().zip(pending_output_paths) {
        if !mutations.contains(&path) {
            continue;
        }
        if let Some(&existing) = by_path.get(&path) {
            targets[existing].1 = output.bytes;
        } else {
            by_path.insert(path.clone(), targets.len());
            targets.push((path, output.bytes));
        }
    }
    targets
}

enum ChunkOutcome {
    Complete,
    Stopped { next_index: usize },
    DescriptorExhausted { failed_index: usize },
    Failed(io::Error),
}

/// Runs independent per-path commit mutations across a small bounded worker set.
/// All workers are joined before returning, preserving deterministic error
/// selection and ensuring no background thread touches disk after failure.
/// Descriptor exhaustion (`EMFILE`/`ENFILE`) finishes remaining items serially
/// after all worker file handles have been released.
fn run_bounded_commit_ops<T: Sync>(
    items: &[T],
    workers: usize,
    op: impl Fn(&T) -> io::Result<()> + Sync,
) -> io::Result<()> {
    if workers <= 1 || items.len() <= 1 {
        for item in items {
            op(item)?;
        }
        return Ok(());
    }
    let stop = AtomicBool::new(false);
    let chunks: Vec<&[T]> = items.chunks(items.len().div_ceil(workers)).collect();
    let outcomes = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(chunks.len());
        let mut by_index = BTreeMap::new();
        let stop = &stop;
        let op = &op;
        let run_chunk = move |chunk: &[T]| {
            for (index, item) in chunk.iter().enumerate() {
                if stop.load(Ordering::Relaxed) {
                    return ChunkOutcome::Stopped { next_index: index };
                }
                if let Err(error) = op(item) {
                    stop.store(true, Ordering::Relaxed);
                    if crate::snapshot::is_descriptor_exhaustion(&error) {
                        return ChunkOutcome::DescriptorExhausted {
                            failed_index: index,
                        };
                    }
                    return ChunkOutcome::Failed(error);
                }
            }
            ChunkOutcome::Complete
        };
        for (index, &chunk) in chunks.iter().enumerate() {
            // Thread creation failure must not fail an otherwise viable commit.
            match thread::Builder::new().spawn_scoped(scope, move || run_chunk(chunk)) {
                Ok(handle) => handles.push((index, handle)),
                Err(_) => {
                    by_index.insert(index, run_chunk(chunk));
                }
            }
        }
        // Join every worker before inspecting outcomes so no worker continues
        // writing after commit returns an error.
        for (index, handle) in handles {
            let outcome = handle.join().unwrap_or_else(|_| {
                ChunkOutcome::Failed(io::Error::other("commit I/O thread panicked"))
            });
            by_index.insert(index, outcome);
        }
        by_index
    });
    let mut needs_serial_retry = false;
    let mut remaining = Vec::new();
    for (index, outcome) in outcomes {
        match outcome {
            ChunkOutcome::Failed(error) => return Err(error),
            ChunkOutcome::DescriptorExhausted { failed_index } => {
                needs_serial_retry = true;
                remaining.push((index, failed_index));
            }
            ChunkOutcome::Stopped { next_index } => remaining.push((index, next_index)),
            ChunkOutcome::Complete => {}
        }
    }
    if needs_serial_retry {
        for (index, start) in remaining {
            for item in &chunks[index][start..] {
                op(item)?;
            }
        }
    }
    Ok(())
}

fn execute_deletions_with_parallelism(
    deletion_paths: Vec<PathBuf>,
    parallelism: usize,
) -> io::Result<()> {
    let mut unique_paths = deduplicate_paths(deletion_paths);
    if unique_paths.is_empty() {
        return Ok(());
    }
    let workers = commit_io_worker_count(unique_paths.len(), parallelism);
    if workers > 1 {
        // Group sibling paths into contiguous chunks to reduce parent directory
        // lock contention across workers.
        unique_paths.sort();
    }
    run_bounded_commit_ops(&unique_paths, workers, |path| remove_output(path))
}

fn execute_writes_with_parallelism(
    writes: &[(PathBuf, Arc<[u8]>)],
    parallelism: usize,
) -> io::Result<usize> {
    if writes.is_empty() {
        return Ok(0);
    }
    if has_boundary_hook() {
        for (path, bytes) in writes {
            super::recovery::write_output(path, bytes)?;
            boundary("after_output")?;
        }
        return Ok(writes.len());
    }
    let mut parents = BTreeSet::new();
    for (path, _) in writes {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("output has no parent"))?;
        parents.insert(parent);
    }
    for parent in parents {
        fs::create_dir_all(parent)?;
    }
    let workers = commit_io_worker_count(writes.len(), parallelism);
    run_bounded_commit_ops(writes, workers, |(path, bytes)| {
        super::recovery::write_output_in_existing_dir(path, bytes)
    })?;
    Ok(writes.len())
}

fn update_graph_metadata(
    state: &mut GraphState,
    build_config: &RustBuildConfig,
    pending_stock_inputs: BTreeMap<String, Option<Vec<String>>>,
    pending_stock_globs: BTreeMap<String, BTreeMap<String, Vec<String>>>,
) {
    for (key, inputs) in pending_stock_inputs {
        if let Some(inputs) = inputs {
            state.stock_input_order.insert(key, inputs);
        } else {
            state.stock_input_order.remove(&key);
        }
    }
    for (key, globs) in pending_stock_globs {
        state.stock_glob_members.insert(key, globs);
    }
    state
        .stock_glob_members
        .retain(|key, _| state.actions.contains_key(key));

    // Record location from the producing action, rather than rediscovering it
    // from files during a later configuration/filter transition.
    let actual_outputs: BTreeSet<_> = state.actions.values().flat_map(|a| &a.outputs).collect();
    state
        .stock_input_order
        .retain(|key, _| state.actions.contains_key(key));
    state
        .output_locations
        .retain(|asset, _| actual_outputs.contains(asset));
    for action in state.actions.values() {
        if let Some(builder) = build_config.definition(&action.builder) {
            for asset in &action.outputs {
                state.output_locations.insert(
                    asset.clone(),
                    builder.build_to == crate::builder::BuildTo::Cache,
                );
            }
        }
    }
}

fn reconcile_post_snapshot(
    post_snapshot: &mut crate::snapshot::Snapshot,
    state: &GraphState,
    source_edits: &BTreeMap<String, SourceEdit>,
    source_snapshot_evidence: Option<(&crate::snapshot::Snapshot, &BTreeSet<String>)>,
    filtered_snapshot_evidence: Option<(
        &crate::snapshot::Snapshot,
        &BTreeSet<String>,
        &crate::snapshot::Snapshot,
    )>,
    keep_modified_outputs: bool,
    written_outputs: &BTreeSet<String>,
) {
    if let Some((initial_snapshot, generated_assets)) = source_snapshot_evidence {
        // A watcher event can arrive after an action reads a source but before
        // this post-build scan. Keep build-start digests for existing source
        // files so the queued event still makes them dirty next cycle. Leave
        // newly observed files and glob membership at their post-build values:
        // ordinary workers can consume first-seen external assets or generated
        // outputs during this transaction.
        for (asset, initial) in initial_snapshot {
            if source_edits.contains_key(asset) {
                continue;
            }
            if !generated_assets.contains(asset) && !asset.starts_with("__glob__|") {
                post_snapshot.insert(asset.clone(), initial.clone());
            }
        }
    }
    if let Some((initial_snapshot, generated_assets, observed_snapshot_delta)) =
        filtered_snapshot_evidence
    {
        // Drop source entries first discovered by a post-build scan. New
        // external reads are added back below from the bytes actually served
        // to workers, while generated outputs and glob evidence keep their
        // own transaction semantics.
        post_snapshot.retain(|asset, _snapshot| {
            generated_assets.contains(asset)
                || initial_snapshot.contains_key(asset)
                || asset.starts_with("__glob__|")
        });
        // Keep build-start evidence for every source asset, including deleted
        // files. The queued event must still see a delta on the next filtered
        // iteration. Generated outputs retain their committed post-scan bytes.
        for (asset, initial) in initial_snapshot {
            if !generated_assets.contains(asset) {
                post_snapshot.insert(asset.clone(), initial.clone());
            }
        }
        // Build-start snapshots do not cover a first-time external source.
        // Its first observed bytes/missing result came through lazy asset RPC;
        // using the later filesystem scan here could hide an edit in-flight.
        for (asset, observed) in observed_snapshot_delta {
            if !generated_assets.contains(asset) {
                post_snapshot.insert(asset.clone(), observed.clone());
            }
        }
    }
    let retained_snapshot = filtered_snapshot_evidence
        .map(|(initial, _, _)| initial)
        .or_else(|| source_snapshot_evidence.map(|(initial, _)| initial));
    if keep_modified_outputs && let Some(initial) = retained_snapshot {
        // Retained bytes may differ from their logical digest. Keep that
        // evidence until the producer actually runs, including across restarts.
        for action in state.actions.values() {
            for output in &action.outputs {
                if !written_outputs.contains(output)
                    && let Some(retained) = initial.get(output)
                    && post_snapshot.get(output) != Some(retained)
                {
                    let mut logical = retained.clone();
                    logical.stamp = None;
                    post_snapshot.insert(output.clone(), logical);
                }
            }
        }
    }
}

#[test]
fn filtered_first_reads_and_logical_retention_do_not_inherit_post_scan_stamps() {
    let observed_asset = "external|lib/a";
    let kept = "app|lib/kept";
    let edited = "app|lib/edited";
    let entry = |digest: &str, stamp| AssetSnapshot {
        exists: true,
        digest: digest.into(),
        size: 1,
        stamp,
    };
    let state = GraphState {
        actions: [(
            "builder".into(),
            crate::graph::ActionState {
                outputs: vec![kept.into(), edited.into()],
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let initial = Snapshot::from([
        (kept.into(), entry("a", None)),
        (edited.into(), entry("a", Some([1; 8]))),
    ]);
    let generated = [kept.into(), edited.into()].into();
    let observed = Snapshot::from([(observed_asset.into(), entry("a", None))]);
    let mut post = Snapshot::from([
        (observed_asset.into(), entry("a", Some([2; 8]))),
        (kept.into(), entry("a", Some([3; 8]))),
        (edited.into(), entry("b", Some([4; 8]))),
    ]);
    reconcile_post_snapshot(
        &mut post,
        &state,
        &BTreeMap::new(),
        None,
        Some((&initial, &generated, &observed)),
        true,
        &BTreeSet::new(),
    );
    assert_eq!(post[observed_asset].stamp, None);
    assert_eq!(post[kept].stamp, Some([3; 8]));
    assert_eq!(post[edited].digest, "a");
    assert_eq!(post[edited].stamp, None);
}

/// Compare the final transaction's package-path mutations. Artifact-tree
/// changes are intentionally excluded, matching stock's presubmit contract.
fn verify_outputs(state: &GraphState, inputs: &CommitInputs<'_>) -> io::Result<()> {
    use crate::builder::BuildTo;
    let workspace = inputs.workspace;
    let transaction = &inputs.transaction;
    let mut changes = BTreeMap::new();
    for (location, asset) in &transaction.pending_deletions {
        if *location == BuildTo::Source {
            changes.insert(asset.clone(), None);
        }
    }
    for (_, action) in &transaction.deleted_actions {
        let builder = inputs
            .build_config
            .definition(&action.builder)
            .ok_or_else(|| io::Error::other("previous builder unavailable"))?;
        for asset in &action.outputs {
            let cache = state
                .output_locations
                .get(asset)
                .copied()
                .unwrap_or(builder.build_to == BuildTo::Cache);
            if !cache && !inputs.expected_outputs.contains(asset) {
                changes.insert(asset.clone(), None);
            }
        }
    }
    for (asset, output) in &transaction.pending_outputs {
        if output.builder.build_to == BuildTo::Source {
            changes.insert(asset.clone(), Some(output.bytes.as_ref()));
        }
    }
    for (asset, edit) in &transaction.source_edits {
        changes.insert(asset.clone(), Some(edit.updated.as_ref()));
    }
    let mut lines = Vec::new();
    for (asset, expected) in changes {
        let existing = match fs::read(workspace.path_for_asset(&asset)?) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let kind = match (expected, existing.as_deref()) {
            (Some(_), None) => Some('M'),
            (None, Some(_)) => Some('U'),
            (Some(expected), Some(actual)) if expected != actual => Some('I'),
            _ => None,
        };
        if let Some(kind) = kind {
            let (package, path) = asset
                .split_once('|')
                .ok_or_else(|| io::Error::other("invalid output asset"))?;
            let rendered = if package == workspace.root_package {
                path.to_owned()
            } else {
                format!("{package}|{path}")
            };
            lines.push(format!("{kind} {rendered}"));
        }
    }
    lines.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    if !lines.is_empty() {
        eprintln!(
            "Verify failed due to Incorrect|Missing|Unexpected:\n\n{}",
            lines.join("\n")
        );
        return Err(io::Error::other("output verification failed"));
    }
    Ok(())
}

// `is_file`/`exists` turn metadata I/O errors into false. Only an absent
// destination is a successful no-op; all other deletion errors must journal.
fn remove_output(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

// The private cache tree is disposable, but rollback must preserve it too.
fn collect_cache_deletions(
    path: &Path,
    changes: &mut BTreeMap<std::path::PathBuf, Change<'_>>,
) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Err(io::Error::other("refusing symlink in artifact tree"));
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            collect_cache_deletions(&entry?.path(), changes)?;
        }
    } else {
        changes.insert(path.to_owned(), Change::Delete);
    }
    Ok(())
}

#[cfg(test)]
type BoundaryHook = fn(&str) -> io::Result<()>;

#[cfg(test)]
thread_local! {
    pub(super) static COMMIT_BOUNDARY: std::cell::RefCell<Option<BoundaryHook>> = const { std::cell::RefCell::new(None) };
}

fn has_boundary_hook() -> bool {
    #[cfg(test)]
    {
        COMMIT_BOUNDARY.with(|hook| hook.borrow().is_some())
    }
    #[cfg(not(test))]
    {
        false
    }
}

pub(super) fn boundary(_name: &str) -> io::Result<()> {
    #[cfg(test)]
    COMMIT_BOUNDARY.with(|hook| {
        if let Some(hook) = *hook.borrow() {
            hook(_name)
        } else {
            Ok(())
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::tests::configured_builder;
    use crate::build::transaction::PendingOutput;
    use crate::builder::{BuildTo, BuilderDefinition};
    use crate::digest::digest_bytes;
    use crate::graph::ActionState;
    use crate::test_support::TempDir;
    use std::sync::Arc;

    struct CommitFixture {
        _dir: TempDir,
        workspace: Workspace,
        state_path: PathBuf,
        source: Arc<BuilderDefinition>,
        cache: Arc<BuilderDefinition>,
        config: RustBuildConfig,
    }

    impl CommitFixture {
        fn new() -> io::Result<Self> {
            let (mut dir, _) = TempDir::workspace("commit-deletion-paths", "app")?;
            dir.0 = crate::workspace::canonicalize(&dir.0)?;
            let workspace = Workspace::load(dir.0.clone())?;
            let state_path = super::super::graph_path(&workspace);
            let source = configured_builder("source", "app:default", 0, 0);
            let mut cache = configured_builder("cache", "app:default", 0, 1);
            Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
            let config = RustBuildConfig {
                asset_sources: None,
                builders: vec![source.clone(), cache.clone()],
                definitions: BTreeMap::from([
                    (source.definition.id.clone(), source.definition.clone()),
                    (cache.definition.id.clone(), cache.definition.clone()),
                ]),
                worker_entrypoint: None,
                manifest_signature: None,
                trigger_digest: None,
            };
            Ok(Self {
                _dir: dir,
                workspace,
                state_path,
                source: source.definition,
                cache: cache.definition,
                config,
            })
        }

        fn source_path(&self, rel: &str) -> PathBuf {
            self.workspace.root.join(rel)
        }

        fn cache_path(&self, rel: &str) -> PathBuf {
            self.workspace
                .root
                .join(".dart_tool/build_runner_accelerator/cache/app")
                .join(rel)
        }

        fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, bytes)
        }

        fn action(builder: &str, input: &str, outputs: &[&str]) -> ActionState {
            ActionState {
                builder: builder.to_owned(),
                input: input.to_owned(),
                outputs: outputs.iter().map(|output| (*output).to_owned()).collect(),
                status: "success".to_owned(),
                ..ActionState::default()
            }
        }

        fn commit_inputs<'a>(
            &'a self,
            scanned_packages: &'a BTreeSet<String>,
            expected_outputs: BTreeSet<String>,
            transaction: PendingTransaction,
        ) -> CommitInputs<'a> {
            CommitInputs {
                only_check: false,
                keep_modified_outputs: false,
                explicit_keep_modified_outputs: false,
                workspace: &self.workspace,
                state_path: &self.state_path,
                build_config: &self.config,
                config_digest: "committed".to_owned(),
                scanned_packages,
                expected_outputs,
                source_snapshot_evidence: None,
                filtered_snapshot_evidence: None,
                scan_policy: None,
                transaction,
            }
        }
    }

    struct BoundaryGuard {
        previous: Option<BoundaryHook>,
    }

    impl BoundaryGuard {
        fn install(hook: BoundaryHook) -> Self {
            let previous = COMMIT_BOUNDARY.with(|slot| slot.borrow_mut().replace(hook));
            Self { previous }
        }
    }

    impl Drop for BoundaryGuard {
        fn drop(&mut self) {
            COMMIT_BOUNDARY.with(|slot| {
                *slot.borrow_mut() = self.previous;
            });
        }
    }

    #[test]
    fn expected_and_obsolete_deletion_boundary() -> io::Result<()> {
        let fixture = CommitFixture::new()?;
        let kept_source = fixture.source_path("lib/kept_expected.out");
        let obsolete_source = fixture.source_path("lib/obsolete_source.out");
        let kept_cache = fixture.cache_path("lib/kept_expected.cache");
        let obsolete_cache = fixture.cache_path("lib/obsolete.cache");
        let explicit_pending_expected = fixture.source_path("lib/explicit_pending_expected.out");

        CommitFixture::write_file(&kept_source, b"kept source")?;
        CommitFixture::write_file(&obsolete_source, b"obsolete source")?;
        CommitFixture::write_file(&kept_cache, b"kept cache")?;
        CommitFixture::write_file(&obsolete_cache, b"obsolete cache")?;
        CommitFixture::write_file(&explicit_pending_expected, b"explicit delete")?;

        let mut state = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: "previous".to_owned(),
            actions: BTreeMap::from([
                (
                    "obsolete-source-action".to_owned(),
                    CommitFixture::action(
                        "source",
                        "app|lib/a.dart",
                        &["app|lib/kept_expected.out", "app|lib/obsolete_source.out"],
                    ),
                ),
                (
                    "obsolete-cache-action".to_owned(),
                    CommitFixture::action(
                        "cache",
                        "app|lib/b.dart",
                        &["app|lib/kept_expected.cache", "app|lib/obsolete.cache"],
                    ),
                ),
                (
                    "obsolete-all-expected-action".to_owned(),
                    CommitFixture::action(
                        "source",
                        "app|lib/c.dart",
                        &["app|lib/kept_expected.out"],
                    ),
                ),
            ]),
            ..GraphState::default()
        };
        let expected_outputs = BTreeSet::from([
            "app|lib/kept_expected.out".to_owned(),
            "app|lib/kept_expected.cache".to_owned(),
            "app|lib/explicit_pending_expected.out".to_owned(),
        ]);

        // An unknown builder on a deleted action fails before any file or journal mutation.
        let mut missing_builder_tx = PendingTransaction::new(
            &[],
            &state,
            vec![(
                "unknown-action".to_owned(),
                CommitFixture::action("missing_builder", "app|lib/x.dart", &[]),
            )],
        );
        missing_builder_tx.clean_artifact_tree = false;
        let err = resolve_deletion_paths(
            &fixture.workspace,
            &fixture.config,
            &expected_outputs,
            &missing_builder_tx,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "previous builder unavailable");

        let deleted_actions = vec![
            (
                "obsolete-source-action".to_owned(),
                state.actions["obsolete-source-action"].clone(),
            ),
            (
                "obsolete-cache-action".to_owned(),
                state.actions["obsolete-cache-action"].clone(),
            ),
            (
                "obsolete-all-expected-action".to_owned(),
                state.actions["obsolete-all-expected-action"].clone(),
            ),
        ];
        let mut transaction = PendingTransaction::new(&[], &state, deleted_actions);
        transaction.pending_deletions.push((
            BuildTo::Source,
            "app|lib/explicit_pending_expected.out".to_owned(),
        ));

        let resolved = resolve_deletion_paths(
            &fixture.workspace,
            &fixture.config,
            &expected_outputs,
            &transaction,
        )?;
        assert_eq!(
            resolved,
            vec![
                explicit_pending_expected.clone(),
                obsolete_source.clone(),
                obsolete_cache.clone(),
            ]
        );

        let scanned = BTreeSet::from(["app".to_owned()]);
        commit(
            &mut state,
            fixture.commit_inputs(&scanned, expected_outputs, transaction),
        )?;

        assert_eq!(fs::read(&kept_source)?, b"kept source");
        assert_eq!(fs::read(&kept_cache)?, b"kept cache");
        assert!(!obsolete_source.exists());
        assert!(!obsolete_cache.exists());
        assert!(!explicit_pending_expected.exists());
        assert!(state.actions.is_empty());
        Ok(())
    }

    #[test]
    fn delete_then_rewrite_same_path_publishes_and_journals() -> io::Result<()> {
        let fixture = CommitFixture::new()?;
        let reused_obsolete_same = fixture.source_path("lib/reused_obsolete_same.out");
        let reused_obsolete_updated = fixture.source_path("lib/reused_obsolete_updated.out");
        let reused_cache_same = fixture.cache_path("lib/reused_cache_same.cache");
        let recreated_pending_same = fixture.source_path("lib/recreated_pending_same.out");
        let expected_unchanged = fixture.source_path("lib/expected_unchanged.out");

        CommitFixture::write_file(&reused_obsolete_same, b"same")?;
        CommitFixture::write_file(&reused_obsolete_updated, b"old")?;
        CommitFixture::write_file(&reused_cache_same, b"same")?;
        CommitFixture::write_file(&recreated_pending_same, b"same")?;
        CommitFixture::write_file(&expected_unchanged, b"same")?;

        let mut state = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: "previous".to_owned(),
            actions: BTreeMap::from([
                (
                    "obsolete-dynamic".to_owned(),
                    CommitFixture::action(
                        "source",
                        "app|lib/old.dart",
                        &[
                            "app|lib/reused_obsolete_same.out",
                            "app|lib/reused_obsolete_updated.out",
                            "app|lib/expected_unchanged.out",
                        ],
                    ),
                ),
                (
                    "obsolete-cache-dynamic".to_owned(),
                    CommitFixture::action(
                        "cache",
                        "app|lib/old_cache.dart",
                        &["app|lib/reused_cache_same.cache"],
                    ),
                ),
            ]),
            ..GraphState::default()
        };
        let expected_outputs = BTreeSet::from(["app|lib/expected_unchanged.out".to_owned()]);

        let build_transaction = |state: &GraphState| {
            let deleted_actions = vec![
                (
                    "obsolete-dynamic".to_owned(),
                    state.actions["obsolete-dynamic"].clone(),
                ),
                (
                    "obsolete-cache-dynamic".to_owned(),
                    state.actions["obsolete-cache-dynamic"].clone(),
                ),
            ];
            let mut transaction = PendingTransaction::new(&[], state, deleted_actions);
            transaction.pending_deletions.push((
                BuildTo::Source,
                "app|lib/recreated_pending_same.out".to_owned(),
            ));
            for (asset, builder, bytes) in [
                (
                    "app|lib/reused_obsolete_same.out",
                    &fixture.source,
                    &b"same"[..],
                ),
                (
                    "app|lib/reused_obsolete_updated.out",
                    &fixture.source,
                    &b"new"[..],
                ),
                (
                    "app|lib/reused_cache_same.cache",
                    &fixture.cache,
                    &b"same"[..],
                ),
                (
                    "app|lib/recreated_pending_same.out",
                    &fixture.source,
                    &b"same"[..],
                ),
                (
                    "app|lib/expected_unchanged.out",
                    &fixture.source,
                    &b"same"[..],
                ),
            ] {
                transaction.pending_outputs.insert(
                    asset.to_owned(),
                    PendingOutput::new(builder.clone(), Arc::from(bytes)),
                );
            }
            transaction
        };

        // Paths deleted before rewrite must be journaled even when final bytes match,
        // while an unchanged output excluded by expected_outputs is skipped.
        let prepared = prepare_journal(
            &fixture.workspace,
            &fixture.state_path,
            None,
            &fixture.config,
            &expected_outputs,
            &build_transaction(&state),
        )?;
        assert_eq!(
            prepared.deletion_paths,
            vec![
                recreated_pending_same.clone(),
                reused_obsolete_same.clone(),
                reused_obsolete_updated.clone(),
                reused_cache_same.clone(),
            ]
        );
        assert_eq!(
            prepared.mutations,
            BTreeSet::from([
                recreated_pending_same.clone(),
                reused_obsolete_same.clone(),
                reused_obsolete_updated.clone(),
                reused_cache_same.clone(),
            ])
        );
        super::super::recovery::finish(&fixture.state_path)?;

        let scanned = BTreeSet::from(["app".to_owned()]);
        let transaction = build_transaction(&state);
        let metrics = commit(
            &mut state,
            fixture.commit_inputs(&scanned, expected_outputs, transaction),
        )?;

        assert_eq!(metrics.written_outputs, 4);
        assert_eq!(fs::read(&reused_obsolete_same)?, b"same");
        assert_eq!(fs::read(&reused_obsolete_updated)?, b"new");
        assert_eq!(fs::read(&reused_cache_same)?, b"same");
        assert_eq!(fs::read(&recreated_pending_same)?, b"same");
        assert_eq!(fs::read(&expected_unchanged)?, b"same");
        assert!(!super::super::recovery::pending(&fixture.state_path));
        Ok(())
    }

    #[test]
    fn interrupted_commit_journal_targets_match_resolved_deletions() -> io::Result<()> {
        let fixture = CommitFixture::new()?;
        let kept_expected = fixture.source_path("lib/kept_expected.out");
        let expected_unchanged = fixture.source_path("lib/expected_unchanged.out");
        let obsolete_source = fixture.source_path("lib/obsolete_source.out");
        let obsolete_cache = fixture.cache_path("lib/obsolete.cache");
        let pending_deleted = fixture.source_path("lib/pending_deleted.out");
        let reused_same = fixture.source_path("lib/reused_same.out");
        let reused_updated = fixture.source_path("lib/reused_updated.out");

        CommitFixture::write_file(&kept_expected, b"keep expected")?;
        CommitFixture::write_file(&expected_unchanged, b"same")?;
        CommitFixture::write_file(&obsolete_source, b"old obsolete source")?;
        CommitFixture::write_file(&obsolete_cache, b"old obsolete cache")?;
        CommitFixture::write_file(&pending_deleted, b"pending del")?;
        CommitFixture::write_file(&reused_same, b"same")?;
        CommitFixture::write_file(&reused_updated, b"old reused")?;

        let mut initial_state = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: "previous".to_owned(),
            actions: BTreeMap::from([
                (
                    "obsolete-source".to_owned(),
                    CommitFixture::action(
                        "source",
                        "app|lib/a.dart",
                        &[
                            "app|lib/kept_expected.out",
                            "app|lib/expected_unchanged.out",
                            "app|lib/obsolete_source.out",
                            "app|lib/reused_same.out",
                            "app|lib/reused_updated.out",
                        ],
                    ),
                ),
                (
                    "obsolete-cache".to_owned(),
                    CommitFixture::action("cache", "app|lib/b.dart", &["app|lib/obsolete.cache"]),
                ),
            ]),
            ..GraphState::default()
        };
        initial_state.save(&fixture.state_path)?;

        let mut state = super::super::recovery::recover_and_load(&fixture.state_path)?;
        let deleted_actions = vec![
            (
                "obsolete-source".to_owned(),
                state.actions["obsolete-source"].clone(),
            ),
            (
                "obsolete-cache".to_owned(),
                state.actions["obsolete-cache"].clone(),
            ),
        ];
        let mut transaction = PendingTransaction::new(&[], &state, deleted_actions);
        transaction
            .pending_deletions
            .push((BuildTo::Source, "app|lib/pending_deleted.out".to_owned()));
        for (asset, bytes) in [
            ("app|lib/expected_unchanged.out", &b"same"[..]),
            ("app|lib/reused_same.out", &b"same"[..]),
            ("app|lib/reused_updated.out", &b"new reused"[..]),
        ] {
            transaction.pending_outputs.insert(
                asset.to_owned(),
                PendingOutput::new(fixture.source.clone(), Arc::from(bytes)),
            );
        }

        let expected_outputs = BTreeSet::from([
            "app|lib/kept_expected.out".to_owned(),
            "app|lib/expected_unchanged.out".to_owned(),
        ]);
        let scanned = BTreeSet::from(["app".to_owned()]);
        let result = {
            let _guard = BoundaryGuard::install(|name| {
                if name == "after_deletions" {
                    Err(io::Error::other("injected after_deletions failure"))
                } else {
                    Ok(())
                }
            });
            commit(
                &mut state,
                fixture.commit_inputs(&scanned, expected_outputs, transaction),
            )
        };
        let err = match result {
            Ok(_) => panic!("expected interrupted commit error"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("Undo journal preserved"));
        assert!(super::super::recovery::pending(&fixture.state_path));

        // Inspect journal.json directly to pin the exact set of journaled targets.
        let journal_path = fixture
            .state_path
            .with_extension("commit-undo")
            .join("journal.json");
        let journal: serde_json::Value = serde_json::from_slice(&fs::read(&journal_path)?)?;
        let entries: BTreeMap<PathBuf, (Option<String>, Option<String>)> = journal["entries"]
            .as_array()
            .expect("journal entries array")
            .iter()
            .map(|entry| {
                (
                    PathBuf::from(entry["path"].as_str().expect("entry path")),
                    (
                        entry["before"].as_str().map(str::to_owned),
                        entry["after"].as_str().map(str::to_owned),
                    ),
                )
            })
            .collect();
        assert_eq!(
            entries,
            BTreeMap::from([
                (
                    obsolete_cache.clone(),
                    (Some(digest_bytes(b"old obsolete cache")), None),
                ),
                (
                    obsolete_source.clone(),
                    (Some(digest_bytes(b"old obsolete source")), None),
                ),
                (
                    pending_deleted.clone(),
                    (Some(digest_bytes(b"pending del")), None),
                ),
                (
                    reused_same.clone(),
                    (Some(digest_bytes(b"same")), Some(digest_bytes(b"same"))),
                ),
                (
                    reused_updated.clone(),
                    (
                        Some(digest_bytes(b"old reused")),
                        Some(digest_bytes(b"new reused")),
                    ),
                ),
            ])
        );
        assert!(!entries.contains_key(&kept_expected));
        assert!(!entries.contains_key(&expected_unchanged));

        // At after_deletions, exactly the resolved deletion paths were removed.
        assert!(!obsolete_source.exists());
        assert!(!obsolete_cache.exists());
        assert!(!pending_deleted.exists());
        assert!(!reused_same.exists());
        assert!(!reused_updated.exists());
        assert_eq!(fs::read(&kept_expected)?, b"keep expected");
        assert_eq!(fs::read(&expected_unchanged)?, b"same");

        // Recovery restores every deleted target and the previous graph state.
        let recovered = super::super::recovery::recover_and_load(&fixture.state_path)?;
        assert!(!super::super::recovery::pending(&fixture.state_path));
        assert_eq!(recovered.config_digest, "previous");
        assert!(recovered.actions.contains_key("obsolete-source"));
        assert!(recovered.actions.contains_key("obsolete-cache"));
        assert_eq!(fs::read(&obsolete_source)?, b"old obsolete source");
        assert_eq!(fs::read(&obsolete_cache)?, b"old obsolete cache");
        assert_eq!(fs::read(&pending_deleted)?, b"pending del");
        assert_eq!(fs::read(&reused_same)?, b"same");
        assert_eq!(fs::read(&reused_updated)?, b"old reused");
        assert_eq!(fs::read(&kept_expected)?, b"keep expected");
        assert_eq!(fs::read(&expected_unchanged)?, b"same");
        Ok(())
    }

    #[test]
    fn commit_io_worker_count_bounds_small_and_large_batches() {
        assert_eq!(commit_io_worker_count(0, 16), 1);
        assert_eq!(commit_io_worker_count(1, 16), 1);
        assert_eq!(commit_io_worker_count(31, 16), 1);
        assert_eq!(commit_io_worker_count(32, 4), 2);
        assert_eq!(commit_io_worker_count(48, 4), 3);
        assert_eq!(commit_io_worker_count(64, 16), MAX_COMMIT_IO_WORKERS);
        assert_eq!(commit_io_worker_count(1000, 16), MAX_COMMIT_IO_WORKERS);
        assert_eq!(commit_io_worker_count(64, 1), 1);
        assert_eq!(commit_io_worker_count(64, 2), 2);

        let _guard = BoundaryGuard::install(|_| Ok(()));
        assert_eq!(commit_io_worker_count(1000, 16), 1);
    }

    #[test]
    fn parallel_commit_matches_expected_outputs_and_snapshot() -> io::Result<()> {
        let fixture = CommitFixture::new()?;
        let mut initial_actions = BTreeMap::new();
        let mut expected_outputs = BTreeSet::new();
        let mut obsolete_source_outputs = Vec::new();
        let mut obsolete_cache_outputs = Vec::new();

        // Seed 48 obsolete source outputs:
        // - 0..8 retained via expected_outputs
        // - 8..24 deleted and rewritten with identical/updated bytes
        // - 24..48 purely obsolete (some duplicated in pending_deletions)
        for i in 0..48 {
            let rel = format!("lib/g{}/old_{i:02}.out", i % 4);
            let asset = format!("app|{rel}");
            CommitFixture::write_file(
                &fixture.source_path(&rel),
                format!("old-src-{i}").as_bytes(),
            )?;
            obsolete_source_outputs.push(asset.clone());
            if i < 8 {
                expected_outputs.insert(asset);
            }
        }
        // Seed 24 obsolete cache outputs (0..8 deleted & rewritten, 8..24 deleted).
        for i in 0..24 {
            let rel = format!("lib/cache/old_{i:02}.cache");
            let asset = format!("app|{rel}");
            CommitFixture::write_file(
                &fixture.cache_path(&rel),
                format!("old-cache-{i}").as_bytes(),
            )?;
            obsolete_cache_outputs.push(asset);
        }

        initial_actions.insert(
            "obsolete-source".to_owned(),
            ActionState {
                builder: "source".to_owned(),
                input: "app|lib/obsolete_src.dart".to_owned(),
                outputs: obsolete_source_outputs,
                status: "success".to_owned(),
                ..ActionState::default()
            },
        );
        initial_actions.insert(
            "obsolete-cache".to_owned(),
            ActionState {
                builder: "cache".to_owned(),
                input: "app|lib/obsolete_cache.dart".to_owned(),
                outputs: obsolete_cache_outputs,
                status: "success".to_owned(),
                ..ActionState::default()
            },
        );
        let mut state = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: "previous".to_owned(),
            actions: initial_actions,
            ..GraphState::default()
        };
        let deleted_actions: Vec<_> = state
            .actions
            .iter()
            .map(|(key, action)| (key.clone(), action.clone()))
            .collect();
        let mut transaction = PendingTransaction::new(&[], &state, deleted_actions);

        // Add duplicate explicit pending_deletions alongside deleted_actions.
        for i in 24..36 {
            let rel = format!("lib/g{}/old_{i:02}.out", i % 4);
            transaction
                .pending_deletions
                .push((BuildTo::Source, format!("app|{rel}")));
        }

        // Rewrite 8..24 (8 identical bytes, 8 updated bytes) + 48 brand-new source outputs
        // across nested subdirectories, plus 16 cache outputs (8 rewritten, 8 new).
        let mut expected_written_files = BTreeMap::new();
        for i in 8..24 {
            let rel = format!("lib/g{}/old_{i:02}.out", i % 4);
            let asset = format!("app|{rel}");
            let bytes: Vec<u8> = if i < 16 {
                format!("old-src-{i}").into_bytes()
            } else {
                format!("rewritten-src-{i}").into_bytes()
            };
            expected_written_files
                .insert(asset.clone(), (fixture.source_path(&rel), bytes.clone()));
            transaction.pending_outputs.insert(
                asset,
                PendingOutput::new(fixture.source.clone(), Arc::from(bytes)),
            );
        }
        for i in 0..48 {
            let rel = format!("lib/new_g{}/fresh_{i:02}.out", i % 6);
            let asset = format!("app|{rel}");
            let bytes = format!("fresh-src-{i}").into_bytes();
            expected_written_files
                .insert(asset.clone(), (fixture.source_path(&rel), bytes.clone()));
            transaction.pending_outputs.insert(
                asset,
                PendingOutput::new(fixture.source.clone(), Arc::from(bytes)),
            );
        }
        for i in 0..16 {
            let rel = if i < 8 {
                format!("lib/cache/old_{i:02}.cache")
            } else {
                format!("lib/cache/fresh_{i:02}.cache")
            };
            let asset = format!("app|{rel}");
            let bytes = format!("cache-payload-{i}").into_bytes();
            expected_written_files.insert(asset.clone(), (fixture.cache_path(&rel), bytes.clone()));
            transaction.pending_outputs.insert(
                asset,
                PendingOutput::new(fixture.cache.clone(), Arc::from(bytes)),
            );
        }

        // Record new actions so post-commit snapshot tracks both source and cache outputs.
        transaction.pending_actions.insert(
            "new-source".to_owned(),
            ActionState {
                builder: "source".to_owned(),
                input: "app|lib/new.dart".to_owned(),
                outputs: expected_written_files
                    .keys()
                    .filter(|asset| asset.ends_with(".out"))
                    .cloned()
                    .collect(),
                status: "success".to_owned(),
                ..ActionState::default()
            },
        );
        transaction.pending_actions.insert(
            "new-cache".to_owned(),
            ActionState {
                builder: "cache".to_owned(),
                input: "app|lib/new_cache.dart".to_owned(),
                outputs: expected_written_files
                    .keys()
                    .filter(|asset| asset.ends_with(".cache"))
                    .cloned()
                    .collect(),
                status: "success".to_owned(),
                ..ActionState::default()
            },
        );

        let scanned = BTreeSet::from(["app".to_owned()]);
        let metrics = commit(
            &mut state,
            fixture.commit_inputs(&scanned, expected_outputs, transaction),
        )?;

        assert_eq!(metrics.written_outputs, expected_written_files.len());
        assert!(!super::super::recovery::pending(&fixture.state_path));

        for (asset, (path, expected_bytes)) in &expected_written_files {
            assert_eq!(fs::read(path)?, *expected_bytes, "mismatch for {asset}");
            let entry = state
                .assets
                .get(asset)
                .unwrap_or_else(|| panic!("missing post-commit snapshot for {asset}"));
            assert!(entry.exists, "snapshot marked absent for {asset}");
            assert_eq!(entry.digest, digest_bytes(expected_bytes));
        }
        for i in 0..8 {
            let rel = format!("lib/g{}/old_{i:02}.out", i % 4);
            assert_eq!(
                fs::read(fixture.source_path(&rel))?,
                format!("old-src-{i}").as_bytes()
            );
        }
        for i in 24..48 {
            let rel = format!("lib/g{}/old_{i:02}.out", i % 4);
            assert!(!fixture.source_path(&rel).exists());
        }
        for i in 8..24 {
            let rel = format!("lib/cache/old_{i:02}.cache");
            assert!(!fixture.cache_path(&rel).exists());
        }
        Ok(())
    }

    #[test]
    fn parallel_write_failure_preserves_journal_and_recovers_all_outputs() -> io::Result<()> {
        let fixture = CommitFixture::new()?;
        let mut initial_state = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: "previous".to_owned(),
            ..GraphState::default()
        };
        initial_state.save(&fixture.state_path)?;

        let mut transaction = PendingTransaction::new(&[], &initial_state, Vec::new());
        for i in 0..64 {
            let rel = format!("lib/g{}/item_{i:02}.out", i % 4);
            CommitFixture::write_file(&fixture.source_path(&rel), format!("old-{i}").as_bytes())?;
            transaction.pending_outputs.insert(
                format!("app|{rel}"),
                PendingOutput::new(
                    fixture.source.clone(),
                    Arc::from(format!("new-{i}").into_bytes()),
                ),
            );
        }

        let PreparedJournal {
            mutations,
            pending_output_paths,
            ..
        } = prepare_journal(
            &fixture.workspace,
            &fixture.state_path,
            None,
            &fixture.config,
            &BTreeSet::new(),
            &transaction,
        )?;
        assert_eq!(mutations.len(), 64);
        assert!(super::super::recovery::pending(&fixture.state_path));

        let write_targets = collect_write_targets(
            transaction.pending_outputs,
            pending_output_paths,
            &mutations,
        );
        // Inject a conflicting sibling temporary file after prepare so one
        // parallel worker fails `create_new` while others may already write.
        let blocked_path = &write_targets[40].0;
        let blocked_name = blocked_path.file_name().unwrap().to_str().unwrap();
        let blocked_tmp = blocked_path.with_file_name(format!(
            ".{blocked_name}.build-runner-accelerator-commit.tmp"
        ));
        fs::write(&blocked_tmp, b"partial")?;

        let err = execute_writes_with_parallelism(&write_targets, MAX_COMMIT_IO_WORKERS)
            .expect_err("parallel write must fail on conflicting temporary file");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(super::super::recovery::pending(&fixture.state_path));

        let recovered = super::super::recovery::recover_and_load(&fixture.state_path)?;
        assert!(!super::super::recovery::pending(&fixture.state_path));
        assert_eq!(recovered.config_digest, "previous");
        assert!(!blocked_tmp.exists());
        for i in 0..64 {
            let rel = format!("lib/g{}/item_{i:02}.out", i % 4);
            assert_eq!(
                fs::read(fixture.source_path(&rel))?,
                format!("old-{i}").as_bytes()
            );
        }
        Ok(())
    }

    #[test]
    fn bounded_commit_ops_retries_descriptor_exhaustion_and_surfaces_fatal_errors() -> io::Result<()>
    {
        use std::sync::atomic::AtomicUsize;

        #[cfg(unix)]
        let emfile_code = 24;
        #[cfg(windows)]
        let emfile_code = 4;

        // First call on item 20 fails with EMFILE; sequential retry finishes all
        // remaining items without re-running already-completed items.
        let items: Vec<usize> = (0..64).collect();
        let counts: Vec<AtomicUsize> = (0..64).map(|_| AtomicUsize::new(0)).collect();
        let injected = AtomicBool::new(false);
        run_bounded_commit_ops(&items, 4, |&item| {
            if item == 20 && !injected.swap(true, Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(emfile_code));
            }
            counts[item].fetch_add(1, Ordering::SeqCst);
            Ok(())
        })?;
        for (item, count) in counts.iter().enumerate() {
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "item {item} should run exactly once"
            );
        }

        // A fatal error in one chunk must not be masked by EMFILE in another chunk.
        let both_entered = std::sync::Barrier::new(2);
        let err = run_bounded_commit_ops(&items, 4, |&item| match item {
            0 => {
                both_entered.wait();
                Err(io::Error::from_raw_os_error(emfile_code))
            }
            16 => {
                both_entered.wait();
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "fatal chunk error",
                ))
            }
            _ => Ok(()),
        })
        .expect_err("fatal error must propagate");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("fatal chunk error"));
        Ok(())
    }

    #[test]
    fn commit_rejects_output_parent_overlapping_reserved_temporary_path() -> io::Result<()> {
        let fixture = CommitFixture::new()?;
        let mut state = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: "previous".to_owned(),
            ..GraphState::default()
        };
        let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
        transaction.pending_outputs.insert(
            "app|lib/-a.out".to_owned(),
            PendingOutput::new(fixture.source.clone(), Arc::from(&b"first"[..])),
        );
        transaction.pending_outputs.insert(
            "app|lib/.-a.out.build-runner-accelerator-commit.tmp/child".to_owned(),
            PendingOutput::new(fixture.source.clone(), Arc::from(&b"second"[..])),
        );

        let scanned = BTreeSet::from(["app".to_owned()]);
        let err = match commit(
            &mut state,
            fixture.commit_inputs(&scanned, BTreeSet::new(), transaction),
        ) {
            Ok(_) => panic!("expected temporary path overlap rejection"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("commit temporary path overlaps another output")
        );
        assert!(!super::super::recovery::pending(&fixture.state_path));
        assert!(
            !fixture
                .source_path("lib/.-a.out.build-runner-accelerator-commit.tmp")
                .exists()
        );
        Ok(())
    }

    #[test]
    #[ignore = "performance measurement; run release with --ignored --nocapture"]
    fn commit_io_parallel_benchmark() -> io::Result<()> {
        let payload: Arc<[u8]> = Arc::from(vec![b'x'; 4096]);
        let samples = 7;

        let median_ms = |mut values: Vec<f64>| {
            values.sort_by(f64::total_cmp);
            values[values.len() / 2]
        };

        for (label, count, existing) in [
            ("noop_0", 0usize, false),
            ("one_file_1", 1, true),
            ("clean_500", 500, false),
            ("broad_overwrite_500", 500, true),
        ] {
            for workers in [1usize, MAX_COMMIT_IO_WORKERS] {
                let mut write_samples = Vec::with_capacity(samples);
                let mut delete_samples = Vec::with_capacity(samples);
                for _ in 0..samples {
                    let fixture = CommitFixture::new()?;
                    let mut writes = Vec::with_capacity(count);
                    let mut deletes = Vec::with_capacity(count);
                    for i in 0..count {
                        let path = fixture
                            .source_path(&format!("lib/feature_{:02}/out_{i:04}.g.dart", i / 50));
                        if existing {
                            CommitFixture::write_file(&path, b"previous")?;
                        }
                        writes.push((path.clone(), payload.clone()));
                        deletes.push(path);
                    }
                    let start = Instant::now();
                    let written = execute_writes_with_parallelism(&writes, workers)?;
                    let write_ms = start.elapsed().as_secs_f64() * 1e3;
                    assert_eq!(written, count);
                    write_samples.push(write_ms);

                    let start = Instant::now();
                    execute_deletions_with_parallelism(deletes, workers)?;
                    let delete_ms = start.elapsed().as_secs_f64() * 1e3;
                    delete_samples.push(delete_ms);
                }
                eprintln!(
                    "commit-io-bench,{label},workers={workers},write_median_ms={:.3},delete_median_ms={:.3}",
                    median_ms(write_samples),
                    median_ms(delete_samples),
                );
            }
        }
        Ok(())
    }
}
