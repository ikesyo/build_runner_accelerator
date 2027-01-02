//! Undo journal for the publication boundary. The workspace writer lock must
//! cover preparation, publication, and recovery. No fsync/power-loss promise.
use crate::atomic_file::write_atomic;
use crate::digest::digest_bytes;
use crate::graph::GraphState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

// New publications use BLAKE3. Format 1 is accepted only to complete rollback
// of an interrupted publication; it is never written or reused as cache state.
const JOURNAL_VERSION: u32 = 2;
const MAX_STAGING_ATTEMPTS: u32 = 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    graph_path: PathBuf,
    entries: Vec<Entry>,
    graph: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    discard_graph_on_recovery: bool,
}

fn directory(graph: &Path) -> PathBuf {
    graph.with_extension("commit-undo")
}

pub(crate) fn pending(graph: &Path) -> bool {
    directory(graph).join("journal.json").exists()
}

/// Verification must not turn a previous interrupted publishing command into
/// filesystem writes. Refuse before graph loading, with an ordinary-build retry.
pub(super) fn require_clean_verification(graph: &Path) -> io::Result<()> {
    match fs::symlink_metadata(directory(graph).join("journal.json")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(guidance(&directory(graph), error)),
        Ok(_) => Err(io::Error::other(
            "interrupted commit requires recovery; --only-check leaves outputs, graph and undo state untouched. Run a native build without --only-check to recover first, then retry verification. Do not clear native state.",
        )),
    }
}

fn check_no_symlinks(path: &Path) -> io::Result<()> {
    // Reject links, including parent links: recovery must never follow a new
    // symlink into a handwritten file. Missing parents are safe to recreate.
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::other(format!(
                    "symlink at {}",
                    ancestor.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Checks ancestors of `path` (excluding the leaf itself) for symlinks,
/// caching verified real directories for one `prepare` call under the
/// workspace lock. Leaf paths are never served from cache, and missing or
/// non-directory ancestors are never cached so directories created later
/// (such as the undo directory) are verified before reuse.
fn check_parent_dirs_cached(path: &Path, verified_dirs: &mut HashSet<PathBuf>) -> io::Result<()> {
    let mut newly_verified = Vec::new();
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() || verified_dirs.contains(ancestor) {
            break;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::other(format!(
                    "symlink at {}",
                    ancestor.display()
                )));
            }
            Ok(metadata) if metadata.is_dir() => {
                newly_verified.push(ancestor.to_path_buf());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    verified_dirs.extend(newly_verified);
    Ok(())
}

fn check_no_symlinks_cached(path: &Path, verified_dirs: &mut HashSet<PathBuf>) -> io::Result<()> {
    check_parent_dirs_cached(path, verified_dirs)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(io::Error::other(format!("symlink at {}", path.display())))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    check_no_symlinks(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other(format!(
                "not a regular file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads `path` after its parent chain has already been verified under the
/// workspace lock. Still checks the leaf via `symlink_metadata` so symlinks
/// and non-regular files are rejected without following links.
fn read_optional_leaf(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::other(format!("symlink at {}", path.display())));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other(format!(
                "not a regular file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_optional_cached(
    path: &Path,
    verified_dirs: &mut HashSet<PathBuf>,
) -> io::Result<Option<Vec<u8>>> {
    check_parent_dirs_cached(path, verified_dirs)?;
    read_optional_leaf(path)
}

// Reserved by the journal before use. A fixed sibling name stays on the
// destination filesystem, including when package directories are mount points.
fn temporary(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("output has no UTF-8 filename"))?;
    Ok(path.with_file_name(format!(".{name}.build-runner-accelerator-commit.tmp")))
}

fn require_unreserved_temporary(
    path: &Path,
    verified_dirs: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    check_parent_dirs_cached(path, verified_dirs)?;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(io::Error::other(format!("symlink at {}", path.display())))
        }
        Ok(_) => Err(io::Error::other(format!(
            "cannot reserve commit temporary file {}; move the existing file aside before retrying",
            path.display()
        ))),
    }
}

/// Only for destinations already reserved in the active undo journal. Partial
/// temporary files remain owned by that journal across publication and rollback.
pub(super) fn write_output(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(
        path.parent()
            .ok_or_else(|| io::Error::other("output has no parent"))?,
    )?;
    write_output_in_existing_dir(path, bytes)
}

/// Writes an already-reserved output whose parent directory already exists.
/// Safe to invoke concurrently across disjoint output paths because `prepare`
/// verified that no sibling temporary path overlaps another output.
pub(super) fn write_output_in_existing_dir(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = temporary(path)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    super::commit::boundary("output_temporary_created")?;
    file.write_all(bytes)?;
    drop(file);
    fs::rename(temporary, path)
}

fn validate_temporary(path: &Path) -> io::Result<()> {
    let path = temporary(path)?;
    check_no_symlinks(&path)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "unexpected commit temporary file type at {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_temporary(path: &Path) -> io::Result<()> {
    match fs::remove_file(temporary(path)?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// A publication step, including deletions that precede a final write.
pub(super) enum Change<'a> {
    Delete,
    Write {
        bytes: &'a [u8],
        digest: String,
        // Even equal final bytes need undo if publication deletes them first.
        remove_first: bool,
    },
}

/// Lazy, retryable undo-directory creation shared across preparation workers.
/// Failures are never cached, so a serial retry after descriptor exhaustion
/// re-attempts directory creation.
struct UndoDirInit<'a> {
    dir: &'a Path,
    ready: AtomicBool,
    lock: Mutex<()>,
}

impl<'a> UndoDirInit<'a> {
    fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            ready: AtomicBool::new(false),
            lock: Mutex::new(()),
        }
    }

    fn ensure_created(&self) -> io::Result<()> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self
            .lock
            .lock()
            .map_err(|_| io::Error::other("undo directory state lock poisoned"))?;
        if !self.ready.load(Ordering::Acquire) {
            fs::create_dir_all(self.dir)?;
            self.ready.store(true, Ordering::Release);
        }
        Ok(())
    }
}

/// Owned exclusive staging backup file created during preparation. Best-effort
/// removes the file on drop unless disarmed after a successful rename to its
/// dense journal name, preventing failed preparations from accumulating
/// `.prepare-*` leftovers in the undo directory.
struct StagingBackup {
    path: Option<PathBuf>,
}

impl StagingBackup {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn rename_to(mut self, target: &Path) -> io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        fs::rename(path, target)?;
        self.path = None;
        Ok(())
    }
}

impl Drop for StagingBackup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Metadata produced for one change during per-change preparation. Never holds
/// file bytes so each worker retains at most one file's contents in memory.
enum PreparedChange {
    Skip,
    Retained {
        before: Option<String>,
        staging: Option<StagingBackup>,
    },
}

struct ChunkResult<R> {
    start: usize,
    end: usize,
    completed: Vec<R>,
    failure: Option<io::Error>,
}

/// Unique private staging name inside the undo directory. Cannot collide with
/// dense journal backup names (digits), `"graph"`, or `"journal.json"`.
fn staging_backup_name(pid: u32, change_index: usize, attempt: u32) -> String {
    if attempt == 0 {
        format!(".prepare-{pid}-{change_index}")
    } else {
        format!(".prepare-{pid}-{change_index}-{attempt}")
    }
}

fn write_staging_backup(
    dir: &Path,
    change_index: usize,
    bytes: &[u8],
) -> io::Result<StagingBackup> {
    let pid = std::process::id();
    for attempt in 0..MAX_STAGING_ATTEMPTS {
        let staging = dir.join(staging_backup_name(pid, change_index, attempt));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
        {
            Ok(mut file) => {
                let guard = StagingBackup::new(staging);
                let write_result = file.write_all(bytes);
                drop(file);
                write_result?;
                return Ok(guard);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "exhausted undo backup staging names for change {change_index} in {}",
            dir.display()
        ),
    ))
}

fn prepare_single_change(
    change_index: usize,
    path: &Path,
    change: &Change<'_>,
    undo_dir: &UndoDirInit<'_>,
) -> io::Result<PreparedChange> {
    let before = read_optional_leaf(path)?;
    if let Change::Write {
        bytes,
        remove_first,
        ..
    } = change
        && !remove_first
        && before.as_deref() == Some(*bytes)
    {
        return Ok(PreparedChange::Skip);
    }
    let (before_digest, staging) = match before {
        Some(bytes) => {
            undo_dir.ensure_created()?;
            let staging = write_staging_backup(undo_dir.dir, change_index, &bytes)?;
            let digest = digest_bytes(&bytes);
            (Some(digest), Some(staging))
        }
        None => (None, None),
    };
    Ok(PreparedChange::Retained {
        before: before_digest,
        staging,
    })
}

fn run_prepare_chunk<T, R>(
    start: usize,
    chunk: &[T],
    op: &(impl Fn(usize, &T) -> io::Result<R> + Sync),
) -> ChunkResult<R> {
    let mut completed = Vec::with_capacity(chunk.len());
    for (offset, item) in chunk.iter().enumerate() {
        match op(start + offset, item) {
            Ok(result) => completed.push(result),
            Err(error) => {
                return ChunkResult {
                    start,
                    end: start + chunk.len(),
                    completed,
                    failure: Some(error),
                };
            }
        }
    }
    ChunkResult {
        start,
        end: start + chunk.len(),
        completed,
        failure: None,
    }
}

/// Resolves ordered chunk outcomes in ascending index order. Already-completed
/// prefixes are kept without re-running. When a chunk stopped on descriptor
/// exhaustion (`EMFILE`/`ENFILE`), its remaining items are retried serially in
/// index order before inspecting later chunks, preserving first-error
/// precedence: an earlier fatal error beats a later exhaustion, and an earlier
/// exhausted item whose serial retry fails beats a later fatal error.
fn resolve_prepared_chunks<R>(
    mut chunks: Vec<ChunkResult<R>>,
    mut retry: impl FnMut(usize) -> io::Result<R>,
) -> io::Result<Vec<R>> {
    chunks.sort_by_key(|chunk| chunk.start);
    let total = chunks.iter().map(|chunk| chunk.end - chunk.start).sum();
    let mut results = Vec::with_capacity(total);
    for chunk in chunks {
        let next_index = chunk.start + chunk.completed.len();
        results.extend(chunk.completed);
        if let Some(error) = chunk.failure {
            if crate::snapshot::is_descriptor_exhaustion(&error) {
                for index in next_index..chunk.end {
                    results.push(retry(index)?);
                }
            } else {
                return Err(error);
            }
        }
    }
    Ok(results)
}

/// Executes per-change preparation across bounded contiguous chunks, joining
/// every worker before selecting a deterministic first error or retrying
/// descriptor-exhausted chunks serially.
fn run_ordered_prepare<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    op: impl Fn(usize, &T) -> io::Result<R> + Sync,
) -> io::Result<Vec<R>> {
    if workers <= 1 || items.len() <= 1 {
        let mut results = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            results.push(op(index, item)?);
        }
        return Ok(results);
    }
    let chunk_size = items.len().div_ceil(workers);
    let mut panic_error = None;
    let chunks = thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut completed_chunks = Vec::new();
        let op = &op;
        let mut start = 0;
        for chunk in items.chunks(chunk_size) {
            let chunk_start = start;
            start += chunk.len();
            // Thread creation failure must not fail an otherwise viable prepare.
            match thread::Builder::new()
                .spawn_scoped(scope, move || run_prepare_chunk(chunk_start, chunk, op))
            {
                Ok(handle) => handles.push(handle),
                Err(_) => completed_chunks.push(run_prepare_chunk(chunk_start, chunk, op)),
            }
        }
        // Join every worker before inspecting outcomes or reporting a panic.
        for handle in handles {
            match handle.join() {
                Ok(chunk) => completed_chunks.push(chunk),
                Err(_) => {
                    panic_error.get_or_insert_with(|| {
                        io::Error::other("undo preparation thread panicked")
                    });
                }
            }
        }
        completed_chunks
    });
    if let Some(error) = panic_error {
        return Err(error);
    }
    resolve_prepared_chunks(chunks, |index| op(index, &items[index]))
}

/// Publish the journal only after every backup is complete. An interrupted
/// preparation has changed no outputs and its unreferenced backups can be reused.
/// Returns exactly the destinations requiring publication. Equality uses the
/// current safely-read bytes, never a previous graph's logical output digest.
pub(super) fn prepare(
    graph: &Path,
    changes: BTreeMap<PathBuf, Change<'_>>,
    verified_graph_hash: Option<&[u8; 32]>,
) -> io::Result<BTreeSet<PathBuf>> {
    prepare_with_parallelism(
        graph,
        changes,
        verified_graph_hash,
        super::commit::commit_io_parallelism(),
    )
}

/// Stage-wise deterministic error precedence (replaces strict serial
/// interleaving across changes and dense backup writes):
/// 1. Serial validation: pending journal, graph/undo overlaps, reserved
///    temporary paths (including parent-dir symlink checks for every change),
///    and undo-directory symlink check.
/// 2. Per-change preparation (concurrent when above the commit I/O threshold):
///    leaf symlink/regular-file check, read before-bytes, skip unchanged
///    writes, lazy undo-dir creation, exclusive staging backup write, and
///    before-digest hashing. Ordinary per-change I/O failures report the
///    earliest failing change in sorted `BTreeMap` path order regardless of
///    worker timing; worker panics and shared-resource failures (lazy undo-dir
///    creation) are stage-level.
/// 3. Serial dense finalization: in retained entry order, validate each dense
///    target leaf (`dir/{index}`) and rename its staging file into place.
/// 4. Serial graph backup.
/// 5. Atomic `journal.json` publication.
fn prepare_with_parallelism(
    graph: &Path,
    changes: BTreeMap<PathBuf, Change<'_>>,
    verified_graph_hash: Option<&[u8; 32]>,
    parallelism: usize,
) -> io::Result<BTreeSet<PathBuf>> {
    if pending(graph) {
        return Err(io::Error::other(
            "unfinished commit must be recovered before publication",
        ));
    }
    let dir = directory(graph);
    let graph_temp = temporary(graph)?;
    // Track every change destination and its ancestor directories so reserved
    // sibling temporary files cannot collide with another output or any parent
    // directory created before publication.
    let mut occupied = HashSet::with_capacity(changes.len().saturating_mul(2));
    for path in changes.keys() {
        for ancestor in path.ancestors() {
            if !occupied.insert(ancestor) {
                break;
            }
        }
    }
    if occupied.contains(graph)
        || occupied.contains(graph_temp.as_path())
        || occupied.contains(dir.as_path())
        || changes.keys().any(|path| path.starts_with(&dir))
    {
        return Err(io::Error::other("output overlaps graph recovery state"));
    }
    // Cache verified real parent directories for this prepare call under the
    // workspace lock; leaf paths and missing directories are never cached.
    let mut verified_dirs = HashSet::new();
    require_unreserved_temporary(&graph_temp, &mut verified_dirs)?;
    for path in changes.keys() {
        let temp = temporary(path)?;
        if occupied.contains(temp.as_path()) || graph.starts_with(&temp) || dir.starts_with(&temp) {
            return Err(io::Error::other(
                "commit temporary path overlaps another output",
            ));
        }
        // `temp` is a sibling of `path`, so checking `temp`'s parent chain also
        // verifies `path`'s parent chain before workers perform leaf-only reads.
        debug_assert_eq!(temp.parent(), path.parent());
        require_unreserved_temporary(&temp, &mut verified_dirs)?;
    }
    check_no_symlinks_cached(&dir, &mut verified_dirs)?;

    let changes: Vec<(PathBuf, Change<'_>)> = changes.into_iter().collect();
    let workers = super::commit::commit_io_worker_count(changes.len(), parallelism);
    let undo_dir = UndoDirInit::new(&dir);
    let prepared = run_ordered_prepare(&changes, workers, |index, (path, change)| {
        prepare_single_change(index, path, change, &undo_dir)
    })?;

    let mut entries = Vec::new();
    for ((path, change), prepared) in changes.into_iter().zip(prepared) {
        let PreparedChange::Retained { before, staging } = prepared else {
            continue;
        };
        let after = match change {
            Change::Write { digest, .. } => Some(digest),
            Change::Delete => None,
        };
        let index = entries.len();
        if let Some(staging) = staging {
            let dense_path = dir.join(index.to_string());
            check_no_symlinks_cached(&dense_path, &mut verified_dirs)?;
            staging.rename_to(&dense_path)?;
        }
        entries.push(Entry {
            path,
            before,
            after,
        });
    }
    if entries.is_empty() {
        return Ok(BTreeSet::new());
    }
    undo_dir.ensure_created()?;
    let destinations = entries.iter().map(|entry| entry.path.clone()).collect();
    let before_graph = read_optional_cached(graph, &mut verified_dirs)?;
    let (graph_digest, discard_graph_on_recovery) = match before_graph {
        Some(bytes) => {
            let hash = blake3::hash(&bytes);
            let verified = verified_graph_hash == Some(hash.as_bytes());
            if verified {
                let graph_backup = dir.join("graph");
                check_no_symlinks_cached(&graph_backup, &mut verified_dirs)?;
                fs::write(graph_backup, &bytes)?;
                (Some(crate::digest::format_blake3(&hash)), false)
            } else {
                match GraphState::decode_checked(&bytes, false) {
                    Ok(_) => {
                        let graph_backup = dir.join("graph");
                        check_no_symlinks_cached(&graph_backup, &mut verified_dirs)?;
                        fs::write(graph_backup, &bytes)?;
                        (Some(crate::digest::format_blake3(&hash)), false)
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => (None, true),
                    Err(error) => return Err(error),
                }
            }
        }
        None => (None, false),
    };
    let journal = Journal {
        version: JOURNAL_VERSION,
        graph_path: graph.to_owned(),
        entries,
        graph: graph_digest,
        discard_graph_on_recovery,
    };
    write_atomic(&dir.join("journal.json"), &serde_json::to_vec(&journal)?)?;
    Ok(destinations)
}

/// The single unlink is the commit point. Cleanup after it is best-effort;
/// leaving unreferenced backups must not turn success into a rollback.
pub(super) fn finish(graph: &Path) -> io::Result<()> {
    let dir = directory(graph);
    fs::remove_file(dir.join("journal.json"))?;
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

fn evidence_digest(version: u32, bytes: &[u8]) -> String {
    if version == 1 {
        crate::digest::fnv1a_64(bytes)
    } else {
        digest_bytes(bytes)
    }
}

fn backup(
    dir: &Path,
    name: &str,
    digest: &Option<String>,
    version: u32,
) -> io::Result<Option<Vec<u8>>> {
    let Some(digest) = digest else {
        return Ok(None);
    };
    let bytes = read_optional(&dir.join(name))?
        .ok_or_else(|| io::Error::other(format!("missing undo backup {name}")))?;
    if evidence_digest(version, &bytes) != *digest {
        return Err(io::Error::other(format!("damaged undo backup {name}")));
    }
    Ok(Some(bytes))
}

fn restore(path: &Path, bytes: Option<&[u8]>) -> io::Result<()> {
    match bytes {
        Some(bytes) => {
            // Rollback remains idempotent; ordinary publication already compared
            // its bytes in prepare and must not read the destination again.
            if read_optional(path)?.as_deref() == Some(bytes) {
                return Ok(());
            }
            write_output(path, bytes)
        }
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

/// Validate *all* evidence before touching anything. Keep the journal until
/// outputs and the old graph have been restored; every restore is idempotent.
pub(crate) fn recover(graph: &Path) -> io::Result<bool> {
    let dir = directory(graph);
    let marker = dir.join("journal.json");
    match fs::symlink_metadata(&marker) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(guidance(
                &dir,
                io::Error::other("undo journal is not a regular file"),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(guidance(&dir, error)),
    }
    let _recovery = crate::wall::Span::new("commit_undo_recovery");
    let result = (|| {
        check_no_symlinks(&marker)?;
        let encoded = fs::read(&marker)?;
        let journal: Journal = serde_json::from_slice(&encoded)?;
        if !matches!(journal.version, 1 | JOURNAL_VERSION) || journal.graph_path != graph {
            return Err(io::Error::other("unsupported or relocated undo journal"));
        }
        if journal.discard_graph_on_recovery && (journal.version == 1 || journal.graph.is_some()) {
            return Err(io::Error::other("inconsistent undo journal graph policy"));
        }
        for (index, entry) in journal.entries.iter().enumerate() {
            if !entry.path.is_absolute()
                || entry
                    .path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(io::Error::other("invalid undo output path"));
            }
            let current = read_optional(&entry.path)?
                .as_deref()
                .map(|bytes| evidence_digest(journal.version, bytes));
            if current.is_some() && current != entry.before && current != entry.after {
                return Err(io::Error::other(format!(
                    "output changed outside the interrupted commit: {}",
                    entry.path.display()
                )));
            }
            validate_temporary(&entry.path)?;
            // Validate every backup before any mutation, without retaining the
            // entire output tree in memory. Recheck each copy when restoring.
            backup(&dir, &index.to_string(), &entry.before, journal.version)?;
        }
        let old_graph = backup(&dir, "graph", &journal.graph, journal.version)?;
        // A backed-up graph in an obsolete binary format (an interrupted
        // publication left by an older executable, recovered after updating)
        // is discarded once the outputs are restored, exactly like ordinary
        // loading invalidating it; the next build is a cold rebuild. Output
        // rollback does not depend on the graph, and every entry and backup
        // above is digest-verified. Corrupt and future-format graphs still
        // block recovery with all evidence preserved.
        let discard_graph = journal.discard_graph_on_recovery
            || match &old_graph {
                Some(bytes) => match GraphState::decode_checked(bytes, false) {
                    Ok(_) => false,
                    Err(_) if GraphState::has_obsolete_format(bytes) => true,
                    Err(error) => return Err(error),
                },
                None => false,
            };
        // Also reject a graph/parent link before restoring any output.
        read_optional(graph)?;
        validate_temporary(graph)?;
        if discard_graph {
            eprintln!(
                "build_runner_accelerator: recovering interrupted commit ({} outputs; discarding obsolete graph)",
                journal.entries.len()
            );
        } else {
            eprintln!(
                "build_runner_accelerator: recovering interrupted commit ({} outputs)",
                journal.entries.len()
            );
        }
        // These paths were absent and reserved before publication. Do not scan
        // for unrelated sibling files; an unknown file is never swept.
        for entry in &journal.entries {
            remove_temporary(&entry.path)?;
        }
        remove_temporary(graph)?;
        for (index, entry) in journal.entries.iter().enumerate() {
            let bytes = backup(&dir, &index.to_string(), &entry.before, journal.version)?;
            restore(&entry.path, bytes.as_deref())?;
            super::commit::boundary("after_restore")?;
        }
        restore(
            graph,
            if discard_graph {
                None
            } else {
                old_graph.as_deref()
            },
        )?;
        finish(graph)
    })();
    result.map(|()| true).map_err(|error| guidance(&dir, error))
}

/// Under the workspace writer lock, recovers unfinished publication before
/// reading or invalidating state. Recovery errors never invalidate ownership.
pub(crate) fn recover_and_load(graph: &Path) -> io::Result<GraphState> {
    recover(graph)?;
    GraphState::load_without_recovery(graph)
}

fn guidance(dir: &Path, error: io::Error) -> io::Error {
    io::Error::other(format!(
        "cannot recover interrupted commit: {error}. Undo state preserved at {}. Stop build/watch and stock processes; back up this directory and affected files. Fix I/O permissions/space, or move externally edited files aside, then retry the same native command. For damaged evidence, restore intact backups or reconcile the listed files; see docs/compatibility-cleanup.md#interrupted-publication. Do not clear the graph or undo state before recovery.",
        dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    struct Fixture(TempDir);
    impl Fixture {
        fn new() -> Self {
            // Clock readings can coincide when the recovery suite runs in parallel.
            let mut dir = TempDir::new("commit-undo");
            dir.0 = crate::workspace::canonicalize(&dir.0).unwrap();
            Self(dir)
        }
        fn graph(&self) -> PathBuf {
            self.0.path().join("graph.bin")
        }
        fn output(&self) -> PathBuf {
            self.0.path().join("output")
        }
        fn prepare(&self) {
            prepare(
                &self.graph(),
                BTreeMap::from([(self.output(), write(b"new", false))]),
                None,
            )
            .unwrap();
        }
    }
    fn write(bytes: &[u8], remove_first: bool) -> Change<'_> {
        Change::Write {
            bytes,
            digest: digest_bytes(bytes),
            remove_first,
        }
    }

    #[test]
    fn fnv_publication_rolls_back_before_obsolete_cache_is_regenerated() {
        let fixture = Fixture::new();
        fs::write(fixture.output(), b"old").unwrap();
        crate::graph::GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION - 1,
            ..Default::default()
        }
        .save(&fixture.graph())
        .unwrap();
        let original_graph = fs::read(fixture.graph()).unwrap();
        let dir = directory(&fixture.graph());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0"), b"old").unwrap();
        fs::write(dir.join("graph"), &original_graph).unwrap();
        // Fixed FNV vectors describe an existing publication, not new writes.
        fs::write(dir.join("journal.json"), serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "graph_path": fixture.graph(),
            "entries": [{"path": fixture.output(), "before": "1a0fad1921d08076", "after": "2138d5192571b731"}],
            "graph": crate::digest::fnv1a_64(&original_graph)
        })).unwrap()).unwrap();
        fs::write(fixture.output(), b"new").unwrap();
        fs::write(fixture.graph(), b"partially published graph").unwrap();

        // Corrupt evidence and external edits must still block *all* writes.
        fs::write(dir.join("0"), b"damaged").unwrap();
        assert!(recover(&fixture.graph()).is_err());
        assert_eq!(fs::read(fixture.output()).unwrap(), b"new");
        assert!(pending(&fixture.graph()));
        fs::write(dir.join("0"), b"old").unwrap();
        fs::write(fixture.output(), b"manual edit").unwrap();
        assert!(recover(&fixture.graph()).is_err());
        assert_eq!(fs::read(fixture.output()).unwrap(), b"manual edit");
        fs::write(fixture.output(), b"new").unwrap();

        let current = recover_and_load(&fixture.graph()).unwrap();
        assert_eq!(fs::read(fixture.output()).unwrap(), b"old");
        assert_eq!(fs::read(fixture.graph()).unwrap(), original_graph);
        assert!(!dir.exists());
        assert_eq!(current.schema_version, crate::graph::GRAPH_SCHEMA_VERSION);
        assert!(current.config_digest.is_empty());
    }

    #[test]
    fn prepare_skips_unchanged_bytes_and_journals_removals_or_mismatches() {
        // Equal bytes without remove_first create no undo journal or backups.
        let equal = Fixture::new();
        fs::write(equal.output(), b"same").unwrap();
        fs::write(equal.graph(), b"old graph").unwrap();
        let paths = prepare(
            &equal.graph(),
            BTreeMap::from([(equal.output(), write(b"same", false))]),
            None,
        )
        .unwrap();
        assert!(paths.is_empty());
        assert!(!directory(&equal.graph()).exists());
        assert_eq!(fs::read(equal.output()).unwrap(), b"same");

        // A digest match never bypasses byte comparison.
        let spoofed = Fixture::new();
        fs::write(spoofed.output(), b"manual edit").unwrap();
        let paths = prepare(
            &spoofed.graph(),
            BTreeMap::from([(
                spoofed.output(),
                Change::Write {
                    bytes: b"generated",
                    digest: digest_bytes(b"manual edit"),
                    remove_first: false,
                },
            )]),
            None,
        )
        .unwrap();
        assert_eq!(paths, BTreeSet::from([spoofed.output()]));
        assert_eq!(
            fs::read(directory(&spoofed.graph()).join("0")).unwrap(),
            b"manual edit"
        );

        // Equal bytes with remove_first=true are still journaled and restored.
        let removed = Fixture::new();
        fs::write(removed.output(), b"same").unwrap();
        let paths = prepare(
            &removed.graph(),
            BTreeMap::from([(removed.output(), write(b"same", true))]),
            None,
        )
        .unwrap();
        assert_eq!(paths, BTreeSet::from([removed.output()]));
        fs::remove_file(removed.output()).unwrap();
        recover(&removed.graph()).unwrap();
        assert_eq!(fs::read(removed.output()).unwrap(), b"same");

        // Mixed commit records only changed outputs with BLAKE3 evidence and leaves unchanged files untouched.
        let mixed = Fixture::new();
        let unchanged = mixed.0.path().join("unchanged");
        fs::write(&unchanged, b"same").unwrap();
        fs::write(mixed.output(), b"old").unwrap();
        let paths = prepare(
            &mixed.graph(),
            BTreeMap::from([
                (unchanged.clone(), write(b"same", false)),
                (mixed.output(), write(b"new", false)),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(paths, BTreeSet::from([mixed.output()]));
        let journal: Journal = serde_json::from_slice(
            &fs::read(directory(&mixed.graph()).join("journal.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(journal.version, JOURNAL_VERSION);
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].before, Some(digest_bytes(b"old")));
        assert_eq!(journal.entries[0].after, Some(digest_bytes(b"new")));
        assert!(
            journal.entries[0]
                .after
                .as_ref()
                .unwrap()
                .starts_with("b3-")
        );
        fs::write(mixed.output(), b"new").unwrap();
        fs::write(&unchanged, b"external edit to untouched output").unwrap();
        recover(&mixed.graph()).unwrap();
        assert_eq!(fs::read(mixed.output()).unwrap(), b"old");
        assert_eq!(
            fs::read(unchanged).unwrap(),
            b"external edit to untouched output"
        );
    }

    #[test]
    fn cold_commit_removes_only_journaled_new_outputs() {
        let fixture = Fixture::new();
        fs::write(fixture.0.path().join("unowned"), b"handwritten").unwrap();
        fixture.prepare();
        fs::write(fixture.output(), b"new").unwrap();
        fs::write(fixture.graph(), b"new graph").unwrap();
        recover(&fixture.graph()).unwrap();
        assert!(!fixture.output().exists());
        assert!(!fixture.graph().exists());
        assert_eq!(
            fs::read(fixture.0.path().join("unowned")).unwrap(),
            b"handwritten"
        );
        recover(&fixture.graph()).unwrap();
    }

    #[test]
    fn damaged_backup_or_journal_blocks_recovery_before_restoring_any_output() {
        let fixture = Fixture::new();
        let later = fixture.0.path().join("z-output");
        fs::write(fixture.output(), b"old first").unwrap();
        fs::write(&later, b"old last").unwrap();
        prepare(
            &fixture.graph(),
            BTreeMap::from([
                (fixture.output(), write(b"new first", false)),
                (later.clone(), write(b"new last", false)),
            ]),
            None,
        )
        .unwrap();
        fs::write(fixture.output(), b"new first").unwrap();
        fs::write(&later, b"new last").unwrap();

        // A later damaged backup must block restoring earlier outputs.
        let last_backup = directory(&fixture.graph()).join("1");
        fs::write(&last_backup, b"damaged").unwrap();
        assert!(recover_and_load(&fixture.graph()).is_err());
        assert_eq!(fs::read(fixture.output()).unwrap(), b"new first");
        assert_eq!(fs::read(&later).unwrap(), b"new last");
        assert!(pending(&fixture.graph()));

        // A corrupt journal also blocks recovery without mutating outputs.
        let journal_path = directory(&fixture.graph()).join("journal.json");
        let valid_journal = fs::read(&journal_path).unwrap();
        fs::write(&journal_path, b"{").unwrap();
        assert!(recover_and_load(&fixture.graph()).is_err());
        assert!(pending(&fixture.graph()));
        assert_eq!(fs::read(fixture.output()).unwrap(), b"new first");
        assert_eq!(fs::read(&later).unwrap(), b"new last");

        // Once evidence is intact, recovery restores all outputs.
        fs::write(&journal_path, valid_journal).unwrap();
        fs::write(last_backup, b"old last").unwrap();
        recover(&fixture.graph()).unwrap();
        assert_eq!(fs::read(fixture.output()).unwrap(), b"old first");
        assert_eq!(fs::read(later).unwrap(), b"old last");

        // A corrupt journal also preserves an existing graph file untouched.
        let with_graph = Fixture::new();
        fs::write(with_graph.output(), b"old").unwrap();
        fs::write(with_graph.graph(), b"old graph").unwrap();
        with_graph.prepare();
        fs::write(with_graph.output(), b"new").unwrap();
        fs::write(directory(&with_graph.graph()).join("journal.json"), b"{").unwrap();
        assert!(recover_and_load(&with_graph.graph()).is_err());
        assert!(pending(&with_graph.graph()));
        assert_eq!(fs::read(with_graph.graph()).unwrap(), b"old graph");
        assert_eq!(fs::read(with_graph.output()).unwrap(), b"new");
    }

    #[test]
    fn restore_io_failure_keeps_journal_and_can_retry() {
        let fixture = Fixture::new();
        fs::write(fixture.output(), b"old").unwrap();
        fixture.prepare();
        fs::write(fixture.output(), b"new").unwrap();
        let temporary = temporary(&fixture.output()).unwrap();
        fs::create_dir(&temporary).unwrap();
        assert!(recover(&fixture.graph()).is_err());
        assert!(pending(&fixture.graph()));
        fs::remove_dir(temporary).unwrap();
        recover(&fixture.graph()).unwrap();
        assert_eq!(fs::read(fixture.output()).unwrap(), b"old");
    }

    #[test]
    fn temporary_file_ownership_removes_partial_and_rejects_preexisting() {
        // Pre-existing temporary file is unowned and blocks publication.
        let blocked = Fixture::new();
        fs::write(blocked.output(), b"old").unwrap();
        fs::write(temporary(&blocked.output()).unwrap(), b"handwritten").unwrap();
        assert!(
            prepare(
                &blocked.graph(),
                BTreeMap::from([(blocked.output(), write(b"new", false))]),
                None,
            )
            .is_err()
        );
        assert!(!pending(&blocked.graph()));
        assert_eq!(fs::read(blocked.output()).unwrap(), b"old");
        assert_eq!(
            fs::read(temporary(&blocked.output()).unwrap()).unwrap(),
            b"handwritten"
        );

        // Partial temporary file created after prepare is owned and cleaned up on recovery.
        let owned = Fixture::new();
        fs::write(owned.output(), b"old").unwrap();
        owned.prepare();
        fs::write(temporary(&owned.output()).unwrap(), b"partially written").unwrap();
        recover(&owned.graph()).unwrap();
        assert_eq!(fs::read(owned.output()).unwrap(), b"old");
        assert!(!temporary(&owned.output()).unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn output_undo_and_journal_symlinks_are_rejected_without_mutating_targets() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let manual = fixture.0.path().join("manual");
        fs::write(&manual, b"new").unwrap();
        symlink(&manual, fixture.output()).unwrap();
        // Even equal bytes must not bypass path safety during preparation.
        assert!(
            prepare(
                &fixture.graph(),
                BTreeMap::from([(fixture.output(), write(b"new", false))]),
                None,
            )
            .is_err()
        );
        assert!(!pending(&fixture.graph()));
        fs::remove_file(fixture.output()).unwrap();
        fixture.prepare();
        symlink(&manual, fixture.output()).unwrap();
        assert!(recover(&fixture.graph()).is_err());
        assert!(pending(&fixture.graph()));
        assert_eq!(fs::read(&manual).unwrap(), b"new");
        fs::remove_file(fixture.output()).unwrap();
        recover(&fixture.graph()).unwrap();

        fs::create_dir(fixture.0.path().join("manual-dir")).unwrap();
        symlink(
            fixture.0.path().join("manual-dir"),
            directory(&fixture.graph()),
        )
        .unwrap();
        assert!(prepare(&fixture.graph(), BTreeMap::new(), None).is_err());
        assert_eq!(
            fs::read_dir(fixture.0.path().join("manual-dir"))
                .unwrap()
                .count(),
            0
        );

        // Dangling journal symlink is an error, not an absent commit.
        let dangling = Fixture::new();
        fs::create_dir(directory(&dangling.graph())).unwrap();
        symlink(
            dangling.0.path().join("missing"),
            directory(&dangling.graph()).join("journal.json"),
        )
        .unwrap();
        assert!(recover_and_load(&dangling.graph()).is_err());
        assert!(
            fs::symlink_metadata(directory(&dangling.graph()).join("journal.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
    fn write_existing_graph_journal(fixture: &Fixture, backed_up_graph: &[u8]) {
        let dir = directory(&fixture.graph());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0"), b"old").unwrap();
        fs::write(dir.join("graph"), backed_up_graph).unwrap();
        let journal = Journal {
            version: JOURNAL_VERSION,
            graph_path: fixture.graph(),
            entries: vec![Entry {
                path: fixture.output(),
                before: Some(digest_bytes(b"old")),
                after: Some(digest_bytes(b"new")),
            }],
            graph: Some(digest_bytes(backed_up_graph)),
            discard_graph_on_recovery: false,
        };
        fs::write(
            dir.join("journal.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn malformed_obsolete_undo_graph_is_not_reset_during_recovery() {
        let fixture = Fixture::new();
        crate::graph::GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION - 1,
            ..Default::default()
        }
        .save(&fixture.graph())
        .unwrap();
        let mut bytes = fs::read(fixture.graph()).unwrap();
        // Keep a valid binary envelope/checksum but break its payload layout.
        bytes.push(0);
        let length = u32::try_from(bytes.len() - 13).unwrap();
        bytes[9..13].copy_from_slice(&length.to_be_bytes());
        fs::write(fixture.graph(), &bytes).unwrap();
        write_existing_graph_journal(&fixture, &bytes);
        fs::write(fixture.output(), b"new").unwrap();

        assert!(recover_and_load(&fixture.graph()).is_err());
        assert_eq!(fs::read(fixture.output()).unwrap(), b"new");
        assert_eq!(fs::read(fixture.graph()).unwrap(), bytes);
        assert!(pending(&fixture.graph()));
    }

    fn legacy_brag_v3_bytes() -> Vec<u8> {
        let mut legacy = Vec::new();
        legacy.extend_from_slice(b"BRAG");
        legacy.push(3);
        let payload = [0_u8, 0, 0, 10, 0, 0, 0, 0];
        legacy.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        legacy.extend_from_slice(&payload);
        legacy
    }

    #[test]
    fn obsolete_brag_v3_graph_is_discarded_when_new_journal_recovers() {
        let fixture = Fixture::new();
        fs::write(fixture.output(), b"old").unwrap();
        let legacy = legacy_brag_v3_bytes();
        fs::write(fixture.graph(), &legacy).unwrap();
        fixture.prepare();

        let dir = directory(&fixture.graph());
        let journal: Journal =
            serde_json::from_slice(&fs::read(dir.join("journal.json")).unwrap()).unwrap();
        assert!(journal.discard_graph_on_recovery);
        assert!(journal.graph.is_none());
        assert!(!dir.join("graph").exists());

        fs::write(fixture.output(), b"new").unwrap();
        fs::write(fixture.graph(), b"partially published graph").unwrap();

        let state = recover_and_load(&fixture.graph()).unwrap();
        assert_eq!(fs::read(fixture.output()).unwrap(), b"old");
        assert!(!fixture.graph().exists());
        assert!(!pending(&fixture.graph()));
        assert!(!dir.exists());
        assert_eq!(state.schema_version, crate::graph::GRAPH_SCHEMA_VERSION);
        assert!(state.actions.is_empty());

        // An inconsistent journal combining discard_graph_on_recovery with a graph backup is rejected.
        write_existing_graph_journal(&fixture, &legacy);
        let mut inconsistent: Journal =
            serde_json::from_slice(&fs::read(dir.join("journal.json")).unwrap()).unwrap();
        inconsistent.discard_graph_on_recovery = true;
        fs::write(
            dir.join("journal.json"),
            serde_json::to_vec(&inconsistent).unwrap(),
        )
        .unwrap();
        fs::write(fixture.output(), b"new").unwrap();
        assert!(recover_and_load(&fixture.graph()).is_err());
        assert_eq!(fs::read(fixture.output()).unwrap(), b"new");
        assert!(pending(&fixture.graph()));
    }

    #[test]
    fn obsolete_format_undo_graph_is_discarded_and_outputs_restored() {
        // An interrupted publication left by an older executable, recovered
        // after updating: the backed-up graph is in an obsolete binary
        // format. Outputs roll back, the graph is discarded for a cold
        // rebuild, and recovery completes instead of refusing forever.
        // Empty assets make this payload decodable under either layout;
        // format 4 must still not be decoded or restored.
        let old = Fixture::new();
        crate::graph::GraphState {
            schema_version: 10,
            ..Default::default()
        }
        .save(&old.graph())
        .unwrap();
        let mut format_four = fs::read(old.graph()).unwrap();
        format_four[4] = 4;
        // The last case keeps the live graph identical to the backed-up bytes
        // (publication never replaced it); it is discarded all the same.
        let cases: Vec<(Vec<u8>, &[u8])> = vec![
            (format_four.clone(), b"partially published graph"),
            (legacy_brag_v3_bytes(), b"partially published graph"),
            (format_four, b"live graph placeholder"),
        ];
        for (backed_up, live_graph) in cases {
            let fixture = Fixture::new();
            write_existing_graph_journal(&fixture, &backed_up);
            fs::write(fixture.output(), b"new").unwrap();
            let live = if live_graph == b"live graph placeholder" {
                backed_up.as_slice()
            } else {
                live_graph
            };
            fs::write(fixture.graph(), live).unwrap();

            let state = recover_and_load(&fixture.graph()).unwrap();
            assert_eq!(fs::read(fixture.output()).unwrap(), b"old");
            assert!(!fixture.graph().exists());
            assert!(!pending(&fixture.graph()));
            assert_eq!(state.schema_version, crate::graph::GRAPH_SCHEMA_VERSION);
            assert!(state.actions.is_empty());
        }
    }

    #[test]
    fn corrupt_or_future_undo_graphs_block_recovery_and_preserve_backups() {
        let old = Fixture::new();
        crate::graph::GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            ..Default::default()
        }
        .save(&old.graph())
        .unwrap();
        let mut future_format = fs::read(old.graph()).unwrap();
        future_format[4] += 1;
        // The last case keeps the live graph identical to the backed-up bytes
        // (publication never replaced it); recovery must still refuse.
        let cases: Vec<(Vec<u8>, &[u8])> = vec![
            (future_format, b"partially published graph"),
            (b"old corrupt graph".to_vec(), b"partially published graph"),
            (b"old corrupt graph".to_vec(), b"old corrupt graph"),
        ];
        for (backed_up, live_graph) in cases {
            let fixture = Fixture::new();
            write_existing_graph_journal(&fixture, &backed_up);
            fs::write(fixture.output(), b"new").unwrap();
            fs::write(fixture.graph(), live_graph).unwrap();

            assert!(recover_and_load(&fixture.graph()).is_err());
            assert_eq!(fs::read(fixture.output()).unwrap(), b"new");
            assert_eq!(fs::read(fixture.graph()).unwrap(), live_graph);
            assert!(pending(&fixture.graph()));
            assert_eq!(
                fs::read(directory(&fixture.graph()).join("graph")).unwrap(),
                backed_up
            );
            assert_eq!(
                fs::read(directory(&fixture.graph()).join("0")).unwrap(),
                b"old"
            );
        }
    }

    #[test]
    fn prepare_reuses_verified_graph_hash_without_redecoding() {
        let fixture = Fixture::new();
        let sentinel = b"already-validated-sentinel";
        let sentinel_hash = *blake3::hash(sentinel).as_bytes();
        fs::write(fixture.output(), b"old").unwrap();
        fs::write(fixture.graph(), sentinel).unwrap();

        // A matching verified hash avoids calling GraphState::decode_checked on
        // the on-disk bytes (sentinel bytes would otherwise fail decode_checked).
        prepare(
            &fixture.graph(),
            BTreeMap::from([(fixture.output(), write(b"new", false))]),
            Some(&sentinel_hash),
        )
        .unwrap();
        let dir = directory(&fixture.graph());
        let journal: Journal =
            serde_json::from_slice(&fs::read(dir.join("journal.json")).unwrap()).unwrap();
        assert!(!journal.discard_graph_on_recovery);
        assert_eq!(journal.graph, Some(digest_bytes(sentinel)));
        assert_eq!(fs::read(dir.join("graph")).unwrap(), sentinel);
        finish(&fixture.graph()).unwrap();

        // If the file on disk changed after verification, prepare must fall back
        // to decode_checked rather than blindly trusting the stale hash.
        fs::write(fixture.graph(), b"different invalid bytes").unwrap();
        prepare(
            &fixture.graph(),
            BTreeMap::from([(fixture.output(), write(b"new", false))]),
            Some(&sentinel_hash),
        )
        .unwrap();
        let journal: Journal =
            serde_json::from_slice(&fs::read(dir.join("journal.json")).unwrap()).unwrap();
        assert!(journal.discard_graph_on_recovery);
        assert!(journal.graph.is_none());
        assert!(!dir.join("graph").exists());
    }

    #[test]
    fn loaded_and_saved_graph_record_verified_disk_hash() {
        let fixture = Fixture::new();
        let mut state = GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            config_digest: "cfg".to_owned(),
            ..Default::default()
        };
        assert!(state.verified_disk_hash().is_none());
        state.save(&fixture.graph()).unwrap();
        let raw = fs::read(fixture.graph()).unwrap();
        let expected_hash = *blake3::hash(&raw).as_bytes();
        assert_eq!(state.verified_disk_hash(), Some(&expected_hash));

        let loaded = recover_and_load(&fixture.graph()).unwrap();
        assert_eq!(loaded, state);
        assert_eq!(loaded.verified_disk_hash(), Some(&expected_hash));

        fs::write(fixture.output(), b"old").unwrap();
        prepare(
            &fixture.graph(),
            BTreeMap::from([(fixture.output(), write(b"new", false))]),
            loaded.verified_disk_hash(),
        )
        .unwrap();
        fs::write(fixture.output(), b"new").unwrap();
        fs::write(fixture.graph(), b"partial").unwrap();
        let restored = recover_and_load(&fixture.graph()).unwrap();
        assert_eq!(fs::read(fixture.output()).unwrap(), b"old");
        assert_eq!(fs::read(fixture.graph()).unwrap(), raw);
        assert_eq!(restored, state);
        assert_eq!(restored.verified_disk_hash(), Some(&expected_hash));

        // Invalidated obsolete schemas do not decode the payload during load, so
        // they must leave verified_disk_hash unset for prepare() to check.
        GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION - 1,
            ..Default::default()
        }
        .save(&fixture.graph())
        .unwrap();
        let invalidated = recover_and_load(&fixture.graph()).unwrap();
        assert!(invalidated.verified_disk_hash().is_none());
    }

    #[test]
    fn prepare_rejects_temporary_path_overlapping_output_parent() {
        let fixture = Fixture::new();
        let output = fixture.0.path().join("lib/-a.out");
        let overlapping_child = temporary(&output).unwrap().join("child");
        let err = prepare(
            &fixture.graph(),
            BTreeMap::from([
                (output.clone(), write(b"first", false)),
                (overlapping_child.clone(), write(b"second", false)),
            ]),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("commit temporary path overlaps another output")
        );
        assert!(!pending(&fixture.graph()));
        assert!(!temporary(&output).unwrap().exists());

        let nested_child = temporary(&output).unwrap().join("nested/child");
        let err = prepare(
            &fixture.graph(),
            BTreeMap::from([
                (output.clone(), write(b"first", false)),
                (nested_child, write(b"second", false)),
            ]),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("commit temporary path overlaps another output")
        );
        assert!(!pending(&fixture.graph()));

        let graph_temp_child = temporary(&fixture.graph()).unwrap().join("child");
        let err = prepare(
            &fixture.graph(),
            BTreeMap::from([(graph_temp_child, write(b"graph-overlap", false))]),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("output overlaps graph recovery state")
        );
        assert!(!pending(&fixture.graph()));
    }

    #[test]
    fn prepare_and_recover_many_outputs_sharing_parent_dirs() {
        let fixture = Fixture::new();
        let shared = fixture.0.path().join("lib/shared");
        let nested = shared.join("nested");
        fs::create_dir_all(&nested).unwrap();

        let mut state = GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            config_digest: "cfg".to_owned(),
            ..Default::default()
        };
        state.save(&fixture.graph()).unwrap();
        let original_graph = fs::read(fixture.graph()).unwrap();

        let mut new_paths = Vec::new();
        let mut overwrite_paths = Vec::new();
        let mut delete_paths = Vec::new();
        let mut unchanged_paths = Vec::new();
        let mut expected_destinations = BTreeSet::new();
        let mut changes = BTreeMap::new();

        for i in 0..6 {
            let parent = if i % 2 == 0 { &shared } else { &nested };

            let new_path = parent.join(format!("new_{i}.g.dart"));
            expected_destinations.insert(new_path.clone());
            new_paths.push(new_path);

            let overwrite_path = parent.join(format!("overwrite_{i}.g.dart"));
            fs::write(&overwrite_path, format!("old-{i}")).unwrap();
            expected_destinations.insert(overwrite_path.clone());
            overwrite_paths.push(overwrite_path);

            let delete_path = parent.join(format!("delete_{i}.g.dart"));
            fs::write(&delete_path, format!("delete-{i}")).unwrap();
            expected_destinations.insert(delete_path.clone());
            delete_paths.push(delete_path);

            let unchanged_path = parent.join(format!("unchanged_{i}.g.dart"));
            fs::write(&unchanged_path, format!("same-{i}")).unwrap();
            unchanged_paths.push(unchanged_path);
        }

        let new_bytes: Vec<Vec<u8>> = (0..6)
            .map(|i| format!("created-{i}").into_bytes())
            .collect();
        let overwrite_bytes: Vec<Vec<u8>> = (0..6)
            .map(|i| format!("updated-{i}").into_bytes())
            .collect();
        let unchanged_bytes: Vec<Vec<u8>> =
            (0..6).map(|i| format!("same-{i}").into_bytes()).collect();

        for i in 0..6 {
            changes.insert(new_paths[i].clone(), write(&new_bytes[i], false));
            changes.insert(
                overwrite_paths[i].clone(),
                write(&overwrite_bytes[i], false),
            );
            changes.insert(delete_paths[i].clone(), Change::Delete);
            changes.insert(
                unchanged_paths[i].clone(),
                write(&unchanged_bytes[i], false),
            );
        }

        let destinations = prepare(&fixture.graph(), changes, state.verified_disk_hash()).unwrap();
        assert_eq!(destinations, expected_destinations);

        // Simulate partial publication of all journaled changes + graph, and an
        // external edit to unjournaled unchanged files.
        for i in 0..6 {
            fs::write(&new_paths[i], &new_bytes[i]).unwrap();
            fs::write(&overwrite_paths[i], &overwrite_bytes[i]).unwrap();
            fs::remove_file(&delete_paths[i]).unwrap();
            fs::write(&unchanged_paths[i], format!("external-{i}")).unwrap();
        }
        fs::write(fixture.graph(), b"partial graph").unwrap();

        recover(&fixture.graph()).unwrap();
        assert!(!directory(&fixture.graph()).exists());
        assert_eq!(fs::read(fixture.graph()).unwrap(), original_graph);
        for i in 0..6 {
            assert!(!new_paths[i].exists());
            assert_eq!(
                fs::read(&overwrite_paths[i]).unwrap(),
                format!("old-{i}").as_bytes()
            );
            assert_eq!(
                fs::read(&delete_paths[i]).unwrap(),
                format!("delete-{i}").as_bytes()
            );
            assert_eq!(
                fs::read(&unchanged_paths[i]).unwrap(),
                format!("external-{i}").as_bytes()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn prepare_rejects_symlinked_shared_parent_and_backup_leaf() {
        use std::os::unix::fs::symlink;

        // Symlinked shared parent directory (and nested subdir beneath it) is rejected.
        let parent_fixture = Fixture::new();
        let real_parent = parent_fixture.0.path().join("real_parent");
        fs::create_dir_all(real_parent.join("sub")).unwrap();
        let linked_parent = parent_fixture.0.path().join("linked_parent");
        symlink(&real_parent, &linked_parent).unwrap();
        let real_target = real_parent.join("a.out");
        fs::write(&real_target, b"handwritten").unwrap();
        let err = prepare(
            &parent_fixture.graph(),
            BTreeMap::from([
                (linked_parent.join("a.out"), write(b"new-a", false)),
                (linked_parent.join("b.out"), write(b"new-b", false)),
                (linked_parent.join("sub/c.out"), write(b"new-c", false)),
            ]),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink at"));
        assert!(!pending(&parent_fixture.graph()));
        assert_eq!(fs::read(&real_target).unwrap(), b"handwritten");

        // Pre-existing symlink at backup leaf dir/0 is rejected without mutating target.
        let backup_leaf_fixture = Fixture::new();
        let manual = backup_leaf_fixture.0.path().join("manual");
        fs::write(&manual, b"keep-me").unwrap();
        fs::write(backup_leaf_fixture.output(), b"old-output").unwrap();
        let undo_dir = directory(&backup_leaf_fixture.graph());
        fs::create_dir_all(&undo_dir).unwrap();
        symlink(&manual, undo_dir.join("0")).unwrap();
        let err = prepare(
            &backup_leaf_fixture.graph(),
            BTreeMap::from([(backup_leaf_fixture.output(), write(b"new-output", false))]),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink at"));
        assert!(!pending(&backup_leaf_fixture.graph()));
        assert_eq!(fs::read(&manual).unwrap(), b"keep-me");

        // Symlink at undo dir itself is rejected for both non-empty and empty changes.
        let dir_fixture = Fixture::new();
        let target_dir = dir_fixture.0.path().join("target_dir");
        fs::create_dir_all(&target_dir).unwrap();
        symlink(&target_dir, directory(&dir_fixture.graph())).unwrap();
        fs::write(dir_fixture.output(), b"old").unwrap();
        let err = prepare(
            &dir_fixture.graph(),
            BTreeMap::from([(dir_fixture.output(), write(b"new", false))]),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink at"));
        assert!(!pending(&dir_fixture.graph()));
        assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 0);

        let err = prepare(&dir_fixture.graph(), BTreeMap::new(), None).unwrap_err();
        assert!(err.to_string().contains("symlink at"));
        assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 0);
    }

    #[test]
    fn parallel_prepare_and_recover_mixed_changes_matches_dense_layout() {
        let fixture = Fixture::new();
        let shared = fixture.0.path().join("lib/shared");
        let nested = shared.join("nested");
        let other = fixture.0.path().join("lib/other");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&other).unwrap();

        let mut state = GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            config_digest: "cfg-parallel".to_owned(),
            ..Default::default()
        };
        state.save(&fixture.graph()).unwrap();
        let original_graph = fs::read(fixture.graph()).unwrap();

        let groups = 16;
        let mut new_paths = Vec::new();
        let mut overwrite_paths = Vec::new();
        let mut unchanged_paths = Vec::new();
        let mut delete_existing_paths = Vec::new();
        let mut delete_absent_paths = Vec::new();
        let mut remove_first_same_paths = Vec::new();
        let mut expected_destinations = BTreeSet::new();
        let mut expected_before_bytes: BTreeMap<PathBuf, Option<Vec<u8>>> = BTreeMap::new();

        for i in 0..groups {
            let parent = match i % 3 {
                0 => &shared,
                1 => &nested,
                _ => &other,
            };

            let new_path = parent.join(format!("a_new_{i:02}.g.dart"));
            expected_destinations.insert(new_path.clone());
            expected_before_bytes.insert(new_path.clone(), None);
            new_paths.push(new_path);

            let overwrite_path = parent.join(format!("b_overwrite_{i:02}.g.dart"));
            let old_bytes = format!("old-overwrite-{i}").into_bytes();
            fs::write(&overwrite_path, &old_bytes).unwrap();
            expected_destinations.insert(overwrite_path.clone());
            expected_before_bytes.insert(overwrite_path.clone(), Some(old_bytes));
            overwrite_paths.push(overwrite_path);

            let unchanged_path = parent.join(format!("c_unchanged_{i:02}.g.dart"));
            fs::write(&unchanged_path, format!("same-unchanged-{i}")).unwrap();
            unchanged_paths.push(unchanged_path);

            let delete_existing = parent.join(format!("d_delete_existing_{i:02}.g.dart"));
            let del_bytes = format!("old-delete-{i}").into_bytes();
            fs::write(&delete_existing, &del_bytes).unwrap();
            expected_destinations.insert(delete_existing.clone());
            expected_before_bytes.insert(delete_existing.clone(), Some(del_bytes));
            delete_existing_paths.push(delete_existing);

            let delete_absent = parent.join(format!("e_delete_absent_{i:02}.g.dart"));
            expected_destinations.insert(delete_absent.clone());
            expected_before_bytes.insert(delete_absent.clone(), None);
            delete_absent_paths.push(delete_absent);

            let remove_first_same = parent.join(format!("f_remove_first_{i:02}.g.dart"));
            let rf_bytes = format!("same-remove-first-{i}").into_bytes();
            fs::write(&remove_first_same, &rf_bytes).unwrap();
            expected_destinations.insert(remove_first_same.clone());
            expected_before_bytes.insert(remove_first_same.clone(), Some(rf_bytes));
            remove_first_same_paths.push(remove_first_same);
        }

        let new_bytes: Vec<Vec<u8>> = (0..groups)
            .map(|i| format!("created-new-{i}").into_bytes())
            .collect();
        let overwrite_bytes: Vec<Vec<u8>> = (0..groups)
            .map(|i| format!("updated-overwrite-{i}").into_bytes())
            .collect();
        let unchanged_bytes: Vec<Vec<u8>> = (0..groups)
            .map(|i| format!("same-unchanged-{i}").into_bytes())
            .collect();
        let remove_first_bytes: Vec<Vec<u8>> = (0..groups)
            .map(|i| format!("same-remove-first-{i}").into_bytes())
            .collect();

        let mut changes = BTreeMap::new();
        for i in 0..groups {
            changes.insert(new_paths[i].clone(), write(&new_bytes[i], false));
            changes.insert(
                overwrite_paths[i].clone(),
                write(&overwrite_bytes[i], false),
            );
            changes.insert(
                unchanged_paths[i].clone(),
                write(&unchanged_bytes[i], false),
            );
            changes.insert(delete_existing_paths[i].clone(), Change::Delete);
            changes.insert(delete_absent_paths[i].clone(), Change::Delete);
            changes.insert(
                remove_first_same_paths[i].clone(),
                write(&remove_first_bytes[i], true),
            );
        }
        assert_eq!(changes.len(), 96);
        assert_eq!(
            super::super::commit::commit_io_worker_count(
                changes.len(),
                super::super::commit::MAX_COMMIT_IO_WORKERS
            ),
            super::super::commit::MAX_COMMIT_IO_WORKERS
        );

        let destinations = prepare_with_parallelism(
            &fixture.graph(),
            changes,
            state.verified_disk_hash(),
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap();
        assert_eq!(destinations, expected_destinations);

        let dir = directory(&fixture.graph());
        let journal: Journal =
            serde_json::from_slice(&fs::read(dir.join("journal.json")).unwrap()).unwrap();
        assert_eq!(journal.version, JOURNAL_VERSION);
        assert_eq!(journal.entries.len(), expected_destinations.len());
        // Verify dense backup indices (counting retained entries with before=None)
        // and confirm no staging files remain after successful prepare.
        for (index, entry) in journal.entries.iter().enumerate() {
            let expected_before = expected_before_bytes.get(&entry.path).unwrap();
            let backup_path = dir.join(index.to_string());
            match expected_before {
                Some(bytes) => {
                    assert_eq!(entry.before, Some(digest_bytes(bytes)));
                    assert_eq!(fs::read(&backup_path).unwrap(), *bytes);
                }
                None => {
                    assert!(entry.before.is_none());
                    assert!(!backup_path.exists());
                }
            }
        }
        for entry in fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".prepare-"),
                "unexpected leftover staging file: {name}"
            );
        }

        // Simulate partial publication + external edits to unjournaled unchanged files.
        for i in 0..groups {
            fs::write(&new_paths[i], &new_bytes[i]).unwrap();
            fs::write(&overwrite_paths[i], &overwrite_bytes[i]).unwrap();
            fs::remove_file(&delete_existing_paths[i]).unwrap();
            fs::remove_file(&remove_first_same_paths[i]).unwrap();
            fs::write(&unchanged_paths[i], format!("external-{i}")).unwrap();
        }
        fs::write(fixture.graph(), b"partial graph").unwrap();

        recover(&fixture.graph()).unwrap();
        assert!(!dir.exists());
        assert_eq!(fs::read(fixture.graph()).unwrap(), original_graph);
        for i in 0..groups {
            assert!(!new_paths[i].exists());
            assert_eq!(
                fs::read(&overwrite_paths[i]).unwrap(),
                format!("old-overwrite-{i}").as_bytes()
            );
            assert_eq!(
                fs::read(&delete_existing_paths[i]).unwrap(),
                format!("old-delete-{i}").as_bytes()
            );
            assert!(!delete_absent_paths[i].exists());
            assert_eq!(
                fs::read(&remove_first_same_paths[i]).unwrap(),
                format!("same-remove-first-{i}").as_bytes()
            );
            assert_eq!(
                fs::read(&unchanged_paths[i]).unwrap(),
                format!("external-{i}").as_bytes()
            );
        }
    }

    #[test]
    fn parallel_prepare_all_unchanged_and_all_new_batches() {
        // All-unchanged >= 64: undo dir is NOT created, empty destinations returned.
        let unchanged_fixture = Fixture::new();
        let unchanged_parent = unchanged_fixture.0.path().join("lib");
        fs::create_dir_all(&unchanged_parent).unwrap();
        let payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("unchanged-payload-{i}").into_bytes())
            .collect();
        let mut unchanged_changes = BTreeMap::new();
        for (i, payload) in payloads.iter().enumerate() {
            let path = unchanged_parent.join(format!("file_{i:02}.g.dart"));
            fs::write(&path, payload).unwrap();
            unchanged_changes.insert(path, write(payload, false));
        }
        let destinations = prepare_with_parallelism(
            &unchanged_fixture.graph(),
            unchanged_changes,
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap();
        assert!(destinations.is_empty());
        assert!(!directory(&unchanged_fixture.graph()).exists());

        // All-new >= 64 (before=None): undo dir + journal created, no dense backups,
        // and recovery removes every published output.
        let all_new_fixture = Fixture::new();
        let new_parent = all_new_fixture.0.path().join("lib");
        fs::create_dir_all(&new_parent).unwrap();
        let new_payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("brand-new-{i}").into_bytes())
            .collect();
        let mut new_paths = Vec::with_capacity(64);
        let mut new_changes = BTreeMap::new();
        for (i, payload) in new_payloads.iter().enumerate() {
            let path = new_parent.join(format!("new_{i:02}.g.dart"));
            new_paths.push(path.clone());
            new_changes.insert(path, write(payload, false));
        }
        let destinations = prepare_with_parallelism(
            &all_new_fixture.graph(),
            new_changes,
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap();
        assert_eq!(destinations.len(), 64);
        let dir = directory(&all_new_fixture.graph());
        assert!(dir.join("journal.json").is_file());
        let dir_entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(dir_entries, vec!["journal.json".to_owned()]);

        for (path, payload) in new_paths.iter().zip(&new_payloads) {
            fs::write(path, payload).unwrap();
        }
        recover(&all_new_fixture.graph()).unwrap();
        assert!(!dir.exists());
        for path in &new_paths {
            assert!(!path.exists());
        }
    }

    #[test]
    fn prepare_staging_name_collision_preserves_preexisting_files_and_symlinks() {
        let fixture = Fixture::new();
        let parent = fixture.0.path().join("lib");
        fs::create_dir_all(&parent).unwrap();
        let dir = directory(&fixture.graph());
        fs::create_dir_all(&dir).unwrap();

        let pid = std::process::id();
        let colliding_regular = dir.join(staging_backup_name(pid, 0, 0));
        fs::write(&colliding_regular, b"preexisting-regular-staging").unwrap();

        #[cfg(unix)]
        let (symlink_target, colliding_symlink) = {
            use std::os::unix::fs::symlink;
            let target = fixture.0.path().join("handwritten-target");
            fs::write(&target, b"preexisting-symlink-target").unwrap();
            let link = dir.join(staging_backup_name(pid, 0, 1));
            symlink(&target, &link).unwrap();
            (target, link)
        };

        let new_payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("updated-{i}").into_bytes())
            .collect();
        let mut paths = Vec::with_capacity(64);
        let mut changes = BTreeMap::new();
        for (i, payload) in new_payloads.iter().enumerate() {
            let path = parent.join(format!("out_{i:02}.g.dart"));
            fs::write(&path, format!("original-{i}")).unwrap();
            paths.push(path.clone());
            changes.insert(path, write(payload, false));
        }

        let destinations = prepare_with_parallelism(
            &fixture.graph(),
            changes,
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap();
        assert_eq!(destinations.len(), 64);
        // Pre-existing regular file and symlink must remain untouched.
        assert_eq!(
            fs::read(&colliding_regular).unwrap(),
            b"preexisting-regular-staging"
        );
        #[cfg(unix)]
        {
            assert!(
                fs::symlink_metadata(&colliding_symlink)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::read(&symlink_target).unwrap(),
                b"preexisting-symlink-target"
            );
        }
        // Dense backup 0 still holds output 0's real original bytes, and recover works.
        assert_eq!(fs::read(dir.join("0")).unwrap(), b"original-0");
        for (path, payload) in paths.iter().zip(&new_payloads) {
            fs::write(path, payload).unwrap();
        }
        recover(&fixture.graph()).unwrap();
        assert!(!dir.exists());
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(fs::read(path).unwrap(), format!("original-{i}").as_bytes());
        }
        #[cfg(unix)]
        assert_eq!(
            fs::read(&symlink_target).unwrap(),
            b"preexisting-symlink-target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn parallel_prepare_rejects_preexisting_dense_target_symlink() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let parent = fixture.0.path().join("lib");
        fs::create_dir_all(&parent).unwrap();
        let dir = directory(&fixture.graph());
        fs::create_dir_all(&dir).unwrap();

        let manual = fixture.0.path().join("manual-dense-target");
        fs::write(&manual, b"do-not-overwrite").unwrap();
        symlink(&manual, dir.join("0")).unwrap();

        let new_payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("updated-{i}").into_bytes())
            .collect();
        let mut changes = BTreeMap::new();
        for (i, payload) in new_payloads.iter().enumerate() {
            let path = parent.join(format!("out_{i:02}.g.dart"));
            fs::write(&path, format!("original-{i}")).unwrap();
            changes.insert(path, write(payload, false));
        }

        let err = prepare_with_parallelism(
            &fixture.graph(),
            changes,
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap_err();
        assert!(err.to_string().contains("symlink at"));
        assert!(!pending(&fixture.graph()));
        assert!(
            fs::symlink_metadata(dir.join("0"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&manual).unwrap(), b"do-not-overwrite");
    }

    #[test]
    fn prepare_ignores_orphaned_staging_files_and_finish_cleans_them() {
        let fixture = Fixture::new();
        let parent = fixture.0.path().join("lib");
        fs::create_dir_all(&parent).unwrap();
        let dir = directory(&fixture.graph());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".prepare-99999-0"), b"stale orphan 1").unwrap();
        fs::write(dir.join(".prepare-99999-7-2"), b"stale orphan 2").unwrap();

        let payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("updated-{i}").into_bytes())
            .collect();
        let mut changes = BTreeMap::new();
        for (i, payload) in payloads.iter().enumerate() {
            let path = parent.join(format!("out_{i:02}.g.dart"));
            fs::write(&path, format!("original-{i}")).unwrap();
            changes.insert(path, write(payload, false));
        }

        let destinations = prepare_with_parallelism(
            &fixture.graph(),
            changes,
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap();
        assert_eq!(destinations.len(), 64);
        assert!(pending(&fixture.graph()));
        finish(&fixture.graph()).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn parallel_prepare_error_precedence_selects_earliest_sorted_path() {
        let fixture = Fixture::new();
        let parent = fixture.0.path().join("lib");
        fs::create_dir_all(&parent).unwrap();

        let payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("updated-{i}").into_bytes())
            .collect();
        let mut paths = Vec::with_capacity(64);
        let mut changes = BTreeMap::new();
        // Put failing non-regular-file leaves at index 15 (end of chunk 0) and
        // index 48 (start of chunk 3) so chunk 3 likely faults before chunk 0.
        for (i, payload) in payloads.iter().enumerate() {
            let path = parent.join(format!("item_{i:02}.g.dart"));
            if i == 15 || i == 48 {
                fs::create_dir(&path).unwrap();
            } else {
                fs::write(&path, format!("original-{i}")).unwrap();
            }
            paths.push(path.clone());
            changes.insert(path, write(payload, false));
        }

        let err = prepare_with_parallelism(
            &fixture.graph(),
            changes,
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains(&paths[15].display().to_string()),
            "expected earliest failing path {}, got: {message}",
            paths[15].display()
        );
        assert!(!pending(&fixture.graph()));
        let dir = directory(&fixture.graph());
        if dir.exists() {
            for entry in fs::read_dir(&dir).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    !name.starts_with(".prepare-"),
                    "failed parallel prepare leaked staging file: {name}"
                );
            }
        }

        // Explicitly force chunk 1 to fail before chunk 0 finishes; chunk 0's
        // error must still win deterministically. Bound the wait with a
        // deadline so a thread-spawn fallback on chunk 0 cannot deadlock.
        let items: Vec<usize> = (0..32).collect();
        let chunk1_failed = AtomicBool::new(false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let err = run_ordered_prepare(&items, 2, |index, _| match index {
            16 => {
                chunk1_failed.store(true, Ordering::Release);
                Err(io::Error::other("later chunk error"))
            }
            5 => {
                let mut spins = 0u32;
                while !chunk1_failed.load(Ordering::Acquire) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for chunk 1 to fail before chunk 0"
                    );
                    if spins < 64 {
                        spins += 1;
                        thread::yield_now();
                    } else {
                        thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                Err(io::Error::other("earlier chunk error"))
            }
            _ => Ok(index),
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "earlier chunk error");

        // Panicking worker is joined and converted into an io::Error.
        let err = run_ordered_prepare(&items, 2, |index, _| {
            if index == 20 {
                panic!("synthetic worker panic");
            }
            Ok(index)
        })
        .unwrap_err();
        assert!(err.to_string().contains("panicked"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn resolve_prepared_chunks_and_ordered_prepare_emfile_retry_precedence() {
        use std::sync::atomic::AtomicUsize;

        let exhaustion = || {
            #[cfg(unix)]
            let code = 24;
            #[cfg(windows)]
            let code = 4;
            io::Error::from_raw_os_error(code)
        };

        // Earlier fatal error beats later EMFILE (later exhausted chunk is not retried).
        let mut retried = Vec::new();
        let err = resolve_prepared_chunks(
            vec![
                ChunkResult {
                    start: 16,
                    end: 32,
                    completed: vec![16, 17],
                    failure: Some(exhaustion()),
                },
                ChunkResult {
                    start: 0,
                    end: 16,
                    completed: vec![0, 1],
                    failure: Some(io::Error::other("earlier fatal")),
                },
            ],
            |index| {
                retried.push(index);
                Ok(index)
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "earlier fatal");
        assert!(retried.is_empty());

        // Earlier EMFILE whose serial retry fails beats later fatal error; completed
        // prefix is never re-run.
        let mut retried = Vec::new();
        let err = resolve_prepared_chunks(
            vec![
                ChunkResult {
                    start: 16,
                    end: 32,
                    completed: vec![16],
                    failure: Some(io::Error::other("later fatal")),
                },
                ChunkResult {
                    start: 0,
                    end: 5,
                    completed: vec![0, 1],
                    failure: Some(exhaustion()),
                },
            ],
            |index| {
                retried.push(index);
                if index == 3 {
                    Err(io::Error::other("earlier retry fatal"))
                } else {
                    Ok(index)
                }
            },
        )
        .unwrap_err();
        assert_eq!(retried, vec![2, 3]);
        assert_eq!(err.to_string(), "earlier retry fatal");

        // Earlier EMFILE whose serial retry succeeds exposes later fatal error.
        let mut retried = Vec::new();
        let err = resolve_prepared_chunks(
            vec![
                ChunkResult {
                    start: 4,
                    end: 8,
                    completed: vec![4],
                    failure: Some(io::Error::other("later fatal")),
                },
                ChunkResult {
                    start: 0,
                    end: 4,
                    completed: vec![0, 1],
                    failure: Some(exhaustion()),
                },
            ],
            |index| {
                retried.push(index);
                Ok(index)
            },
        )
        .unwrap_err();
        assert_eq!(retried, vec![2, 3]);
        assert_eq!(err.to_string(), "later fatal");

        // End-to-end parallel run_ordered_prepare retries exhausted chunks serially
        // after joining all workers without re-running completed items.
        let items: Vec<usize> = (0..64).collect();
        let attempts: Vec<AtomicUsize> = (0..64).map(|_| AtomicUsize::new(0)).collect();
        let injected_0 = AtomicBool::new(false);
        let injected_2 = AtomicBool::new(false);
        let results = run_ordered_prepare(&items, 4, |index, &value| {
            let count = attempts[index].fetch_add(1, Ordering::SeqCst);
            if index == 5 && !injected_0.swap(true, Ordering::SeqCst) {
                return Err(exhaustion());
            }
            if index == 40 && !injected_2.swap(true, Ordering::SeqCst) {
                return Err(exhaustion());
            }
            Ok((value, count))
        })
        .unwrap();
        assert_eq!(results.len(), 64);
        for (index, &(value, attempt_at_success)) in results.iter().enumerate() {
            assert_eq!(value, index);
            let expected_attempts = if index == 5 || index == 40 { 2 } else { 1 };
            assert_eq!(
                attempts[index].load(Ordering::SeqCst),
                expected_attempts,
                "unexpected attempt count for index {index}"
            );
            assert_eq!(attempt_at_success, expected_attempts - 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn repeated_failed_parallel_prepare_cleans_up_owned_staging_files() {
        use std::os::unix::fs::symlink;

        let fixture = Fixture::new();
        let parent = fixture.0.path().join("lib");
        fs::create_dir_all(&parent).unwrap();
        let dir = directory(&fixture.graph());
        fs::create_dir_all(&dir).unwrap();

        let pid = std::process::id();
        let preexisting_name = staging_backup_name(pid, 0, 0);
        let preexisting_staging = dir.join(&preexisting_name);
        fs::write(&preexisting_staging, b"preexisting-collision").unwrap();

        let manual = fixture.0.path().join("manual-dense-target");
        fs::write(&manual, b"do-not-overwrite").unwrap();
        symlink(&manual, dir.join("0")).unwrap();

        let new_payloads: Vec<Vec<u8>> = (0..64)
            .map(|i| format!("updated-{i}").into_bytes())
            .collect();
        let mut paths = Vec::with_capacity(64);
        for i in 0..64 {
            let path = parent.join(format!("out_{i:02}.g.dart"));
            fs::write(&path, format!("original-{i}")).unwrap();
            paths.push(path);
        }

        let make_changes = || -> BTreeMap<PathBuf, Change<'_>> {
            paths
                .iter()
                .zip(&new_payloads)
                .map(|(path, payload)| (path.clone(), write(payload, false)))
                .collect()
        };

        for _ in 0..4 {
            let err = prepare_with_parallelism(
                &fixture.graph(),
                make_changes(),
                None,
                super::super::commit::MAX_COMMIT_IO_WORKERS,
            )
            .unwrap_err();
            assert!(err.to_string().contains("symlink at"));
            assert!(!pending(&fixture.graph()));
            assert_eq!(fs::read(&manual).unwrap(), b"do-not-overwrite");

            let staging_entries: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".prepare-"))
                .collect();
            assert_eq!(
                staging_entries,
                vec![preexisting_name.clone()],
                "owned staging files must be cleaned up on failed prepare without removing pre-existing collisions"
            );
            assert_eq!(
                fs::read(&preexisting_staging).unwrap(),
                b"preexisting-collision"
            );
        }

        // Remove the obstruction and confirm parallel prepare + recovery succeed.
        fs::remove_file(dir.join("0")).unwrap();
        let destinations = prepare_with_parallelism(
            &fixture.graph(),
            make_changes(),
            None,
            super::super::commit::MAX_COMMIT_IO_WORKERS,
        )
        .unwrap();
        assert_eq!(destinations.len(), 64);
        assert_eq!(
            fs::read(&preexisting_staging).unwrap(),
            b"preexisting-collision"
        );
        for (path, payload) in paths.iter().zip(&new_payloads) {
            fs::write(path, payload).unwrap();
        }
        recover(&fixture.graph()).unwrap();
        assert!(!dir.exists());
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(fs::read(path).unwrap(), format!("original-{i}").as_bytes());
        }
    }

    #[test]
    fn undo_dir_init_does_not_cache_creation_failure() {
        let fixture = Fixture::new();
        let dir = directory(&fixture.graph());
        // Block directory creation with a regular file.
        fs::write(&dir, b"blocking file").unwrap();
        let init = UndoDirInit::new(&dir);
        assert!(init.ensure_created().is_err());

        // After clearing the blocker, retry must re-attempt and succeed.
        fs::remove_file(&dir).unwrap();
        init.ensure_created().unwrap();
        assert!(dir.is_dir());
        // Fast path after initialization succeeds.
        init.ensure_created().unwrap();
    }
}
