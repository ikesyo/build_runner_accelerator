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

// New publications use BLAKE3. Format 1 is accepted only to complete rollback
// of an interrupted publication; it is never written or reused as cache state.
const JOURNAL_VERSION: u32 = 2;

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

fn read_optional_cached(
    path: &Path,
    verified_dirs: &mut HashSet<PathBuf>,
) -> io::Result<Option<Vec<u8>>> {
    check_parent_dirs_cached(path, verified_dirs)?;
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

// Reserved by the journal before use. A fixed sibling name stays on the
// destination filesystem, including when package directories are mount points.
fn temporary(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("output has no UTF-8 filename"))?;
    Ok(path.with_file_name(format!(".{name}.build-runner-accelerator-commit.tmp")))
}

fn require_unreserved(path: &Path, verified_dirs: &mut HashSet<PathBuf>) -> io::Result<()> {
    let path = temporary(path)?;
    check_parent_dirs_cached(&path, verified_dirs)?;
    match fs::symlink_metadata(&path) {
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

/// Publish the journal only after every backup is complete. An interrupted
/// preparation has changed no outputs and its unreferenced backups can be reused.
/// Returns exactly the destinations requiring publication. Equality uses the
/// current safely-read bytes, never a previous graph's logical output digest.
pub(super) fn prepare(
    graph: &Path,
    changes: BTreeMap<PathBuf, Change<'_>>,
    verified_graph_hash: Option<&[u8; 32]>,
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
    require_unreserved(graph, &mut verified_dirs)?;
    for path in changes.keys() {
        let temp = temporary(path)?;
        if occupied.contains(temp.as_path()) || graph.starts_with(&temp) || dir.starts_with(&temp) {
            return Err(io::Error::other(
                "commit temporary path overlaps another output",
            ));
        }
        require_unreserved(path, &mut verified_dirs)?;
    }
    check_no_symlinks_cached(&dir, &mut verified_dirs)?;
    let mut entries = Vec::new();
    for (path, change) in changes {
        let before = read_optional_cached(&path, &mut verified_dirs)?;
        let after = match change {
            Change::Write {
                bytes,
                digest,
                remove_first,
            } => {
                if !remove_first && before.as_deref() == Some(bytes) {
                    continue;
                }
                Some(digest)
            }
            Change::Delete => None,
        };
        if entries.is_empty() {
            fs::create_dir_all(&dir)?;
        }
        let index = entries.len();
        if let Some(bytes) = &before {
            let path = dir.join(index.to_string());
            check_no_symlinks_cached(&path, &mut verified_dirs)?;
            fs::write(path, bytes)?;
        }
        entries.push(Entry {
            path,
            before: before.as_deref().map(digest_bytes),
            after,
        });
    }
    if entries.is_empty() {
        return Ok(BTreeSet::new());
    }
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
}
