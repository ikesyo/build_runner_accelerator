//! Conservative state separation until cross-root graph transitions are modeled.
use crate::workspace_discovery::WorkspaceDiscovery;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const MARKER: &str = ".dart_tool/build_runner_accelerator/workspace-mode";
/// Short bounded retry window when observing a 0-byte regular compile lock,
/// covering the brief `create_new` -> `write_all` gap on filesystems where
/// `hard_link` is unsupported and lock acquisition falls back to direct
/// creation. Permanently empty and non-empty legacy lock files remain rejected.
const EMPTY_AOT_LOCK_RETRY_MAX: Duration = Duration::from_millis(50);
const EMPTY_AOT_LOCK_RETRY_POLL: Duration = Duration::from_millis(2);

/// Prewarm is allowed alongside ordinary package builds. Its separate shared
/// coordination lock conflicts only with whole-workspace execution.
pub(crate) fn coordination_root(root: &Path) -> io::Result<PathBuf> {
    let root = crate::workspace::canonicalize(root)?;
    let reference = root.join(".dart_tool/pub/workspace_ref.json");
    let candidate = fs::read(reference)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| value["workspaceRoot"].as_str().map(str::to_owned))
        .and_then(|path| {
            crate::workspace::canonicalize(root.join(".dart_tool/pub").join(path)).ok()
        });
    Ok(candidate
        .filter(|candidate| root.starts_with(candidate))
        .unwrap_or(root))
}

fn marker_content(info: &WorkspaceDiscovery) -> io::Result<Vec<u8>> {
    let members = info
        .output_packages
        .iter()
        .map(|(name, path)| {
            Ok((
                name,
                path.strip_prefix(&info.root)
                    .map_err(|_| io::Error::other("workspace member is outside root"))?,
            ))
        })
        .collect::<io::Result<std::collections::BTreeMap<_, _>>>()?;
    serde_json::to_vec(&serde_json::json!({"version": 1, "members": members}))
        .map_err(io::Error::other)
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the workspace-mode state marker currently exists at `root`.
pub(crate) fn has_marker(root: &Path) -> io::Result<bool> {
    exists(&root.join(MARKER))
}

/// Returns whether `aot_lock` should block workspace preparation.
/// Allows only regular `owner=helper` lock files. If a 0-byte regular lock is
/// observed (possible during the brief write window on the hard-link-unsupported
/// fallback), re-reads briefly before rejecting so permanent empty/legacy locks
/// stay rejected without causing spurious races.
fn aot_compile_lock_is_blocking(aot_lock: &Path) -> io::Result<bool> {
    let deadline = Instant::now() + EMPTY_AOT_LOCK_RETRY_MAX;
    loop {
        let metadata = match fs::symlink_metadata(aot_lock) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Ok(true);
        }
        let contents = match fs::read_to_string(aot_lock) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Ok(true),
        };
        if crate::worker_kernel::parse_aot_compile_lock_owner(&contents)
            == Some(crate::worker_kernel::AotCompileLockOwner::Helper)
        {
            return Ok(false);
        }
        if !contents.is_empty() || Instant::now() >= deadline {
            return Ok(true);
        }
        thread::sleep(EMPTY_AOT_LOCK_RETRY_POLL);
    }
}

/// Called with locks for every output package, before graph reuse or recovery.
/// Background AOT helpers (`owner=helper`) run outside workspace locks and do
/// not touch build graphs or outputs, so their compile lock is allowed to
/// coexist with workspace execution. Explicit `prewarm`, synchronous
/// `compile`, and unknown/legacy compile locks remain rejected unless the
/// caller is the detached `prewarm --workspace` child that owns the lock at
/// `info.root` (`owned_aot_lock`).
pub(crate) fn prepare(info: &WorkspaceDiscovery, owned_aot_lock: Option<&Path>) -> io::Result<()> {
    let marker = info.root.join(MARKER);
    let has_marker = exists(&marker)?;
    let expected = marker_content(info)?;
    if has_marker && fs::read(&marker)? != expected {
        return Err(io::Error::other(
            "workspace package topology changed or state marker is invalid; preserve state and follow docs/compatibility-cleanup.md#safe-recovery",
        ));
    }
    for root in info.output_packages.values() {
        let state = root.join(".dart_tool/build_runner_accelerator");
        let aot_lock = state.join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let blocking_lock = aot_compile_lock_is_blocking(&aot_lock)?;
        if blocking_lock && !(root == &info.root && owned_aot_lock == Some(aot_lock.as_path())) {
            return Err(io::Error::other(format!(
                "background worker compilation lock exists at {}; wait for it to finish or follow the recovery guide before building the workspace",
                root.display()
            )));
        }
        let graph = state.join("graph-v3.bin");
        let journal = state.join("graph-v3.commit-undo/journal.json");
        if (root != &info.root || !has_marker) && (exists(&graph)? || exists(&journal)?) {
            return Err(io::Error::other(format!(
                "cannot switch between individual and workspace native build state at {}; stop builders and follow docs/compatibility-cleanup.md#safe-recovery",
                root.display()
            )));
        }
    }
    if !has_marker {
        crate::atomic_file::write_atomic(&marker, &expected)?;
    }
    Ok(())
}

/// Called under the individual package lock. A workspace build locks this same
/// package, so the marker cannot race with a concurrent publication.
pub(crate) fn reject_individual_after_workspace(root: &Path) -> io::Result<()> {
    let marker = root.join(MARKER);
    if exists(&marker)? {
        return Err(io::Error::other(
            "individual build after workspace state requires recovery; stop builders and follow docs/compatibility-cleanup.md#safe-recovery",
        ));
    }
    let reference = root.join(".dart_tool/pub/workspace_ref.json");
    let bytes = match fs::read(reference) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    let path = value["workspaceRoot"]
        .as_str()
        .ok_or_else(|| io::Error::other("invalid pub workspace reference"))?;
    let workspace = root.join(".dart_tool/pub").join(PathBuf::from(path));
    if exists(&workspace.join(MARKER))? {
        return Err(io::Error::other(
            "individual build after workspace state requires recovery; stop builders and follow docs/compatibility-cleanup.md#safe-recovery",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn workspace_state_rejects_switches_and_topology_changes() {
        let root =
            std::env::temp_dir().join(format!("accelerator-workspace-mode-{}", std::process::id()));
        let member = root.join("member");
        fs::create_dir_all(member.join(".dart_tool/pub")).unwrap();
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::write(
            member.join(".dart_tool/pub/workspace_ref.json"),
            r#"{"workspaceRoot":"../../.."}"#,
        )
        .unwrap();
        assert_eq!(
            coordination_root(&member).unwrap(),
            fs::canonicalize(&root).unwrap()
        );
        let mut info = WorkspaceDiscovery {
            root: root.clone(),
            current_package: "member".into(),
            build_workspace: true,
            output_packages: BTreeMap::from([
                ("root".into(), root.clone()),
                ("member".into(), member.clone()),
            ]),
        };
        let graph = member.join(".dart_tool/build_runner_accelerator/graph-v3.bin");
        fs::create_dir_all(graph.parent().unwrap()).unwrap();
        fs::write(&graph, b"individual state").unwrap();
        assert!(prepare(&info, None).is_err());
        assert!(!root.join(MARKER).exists());
        fs::remove_file(graph).unwrap();
        let root_graph = root.join(".dart_tool/build_runner_accelerator/graph-v3.bin");
        fs::write(&root_graph, b"root individual state").unwrap();
        assert!(prepare(&info, None).is_err());
        assert!(!root.join(MARKER).exists());
        assert_eq!(fs::read(&root_graph).unwrap(), b"root individual state");
        fs::remove_file(root_graph).unwrap();
        let aot_lock = root
            .join(".dart_tool/build_runner_accelerator")
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        fs::write(&aot_lock, b"background compilation").unwrap();
        assert!(prepare(&info, None).is_err());
        assert!(!has_marker(&root).unwrap());
        // A detached workspace prewarm child owns the root compile lock and
        // may proceed, but a foreign lock in a member is still rejected.
        let member_aot_lock = member
            .join(".dart_tool/build_runner_accelerator")
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        fs::write(&member_aot_lock, b"member background compilation").unwrap();
        assert!(prepare(&info, Some(&aot_lock)).is_err());
        assert!(prepare(&info, Some(&member_aot_lock)).is_err());
        assert!(!has_marker(&root).unwrap());
        fs::remove_file(&member_aot_lock).unwrap();
        prepare(&info, Some(&aot_lock)).unwrap();
        assert!(has_marker(&root).unwrap());
        fs::remove_file(&aot_lock).unwrap();
        prepare(&info, None).unwrap();
        assert!(reject_individual_after_workspace(&root).is_err());
        assert!(reject_individual_after_workspace(&member).is_err());
        info.output_packages.remove("member");
        assert!(prepare(&info, None).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_prepare_allows_only_helper_compile_locks() {
        let dir = crate::test_support::TempDir::new("workspace-mode-lock-owners");
        let root = dir.path().to_path_buf();
        let member = root.join("member");
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(member.join(".dart_tool/build_runner_accelerator")).unwrap();
        let info = WorkspaceDiscovery {
            root: root.clone(),
            current_package: "root".into(),
            build_workspace: true,
            output_packages: BTreeMap::from([
                ("root".into(), root.clone()),
                ("member".into(), member.clone()),
            ]),
        };
        let root_lock = root
            .join(".dart_tool/build_runner_accelerator")
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let member_lock = member
            .join(".dart_tool/build_runner_accelerator")
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);

        // Prewarm, compile, and unknown/legacy lock files remain rejected.
        for payload in [
            "pid=123\nowner=prewarm\n",
            "pid=123\nowner=compile\n",
            "pid=123\n",
            "pid=123\nowner=unknown\n",
            "pid=123\nowner=helper\nowner=helper\n",
            "",
        ] {
            fs::write(&root_lock, payload).unwrap();
            assert!(
                prepare(&info, None).is_err(),
                "expected prepare to reject root lock: {payload:?}"
            );
            fs::remove_file(&root_lock).unwrap();

            fs::write(&member_lock, payload).unwrap();
            assert!(
                prepare(&info, None).is_err(),
                "expected prepare to reject member lock: {payload:?}"
            );
            fs::remove_file(&member_lock).unwrap();
        }

        // A detached prewarm child still owns its own root lock, but never a member lock.
        fs::write(&root_lock, "pid=123\nowner=prewarm\n").unwrap();
        assert!(prepare(&info, Some(&root_lock)).is_ok());
        fs::write(&member_lock, "pid=456\nowner=prewarm\n").unwrap();
        assert!(prepare(&info, Some(&root_lock)).is_err());
        fs::remove_file(&member_lock).unwrap();
        fs::remove_file(&root_lock).unwrap();
        fs::remove_file(root.join(MARKER)).unwrap();

        // Individual graph or journal state is still rejected even when a helper lock exists.
        fs::write(&root_lock, "pid=123\nowner=helper\n").unwrap();
        let member_graph = member.join(".dart_tool/build_runner_accelerator/graph-v3.bin");
        fs::write(&member_graph, b"individual").unwrap();
        assert!(prepare(&info, None).is_err());
        assert!(!has_marker(&root).unwrap());
        fs::remove_file(&member_graph).unwrap();

        let member_journal =
            member.join(".dart_tool/build_runner_accelerator/graph-v3.commit-undo/journal.json");
        fs::create_dir_all(member_journal.parent().unwrap()).unwrap();
        fs::write(&member_journal, b"{}").unwrap();
        assert!(prepare(&info, None).is_err());
        assert!(!has_marker(&root).unwrap());
        fs::remove_file(&member_journal).unwrap();

        // Helper locks at both root and member are allowed.
        fs::write(&member_lock, "pid=456\nowner=helper\n").unwrap();
        prepare(&info, None).unwrap();
        assert!(has_marker(&root).unwrap());
    }

    #[test]
    fn workspace_prepare_never_rejects_concurrent_helper_lock_acquisition() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = crate::test_support::TempDir::new("workspace-mode-lock-race");
        let root = dir.path().to_path_buf();
        let member = root.join("member");
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(member.join(".dart_tool/build_runner_accelerator")).unwrap();
        let info = WorkspaceDiscovery {
            root: root.clone(),
            current_package: "root".into(),
            build_workspace: true,
            output_packages: BTreeMap::from([
                ("root".into(), root.clone()),
                ("member".into(), member.clone()),
            ]),
        };
        let root_lock = root
            .join(".dart_tool/build_runner_accelerator")
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);
        let done = Arc::new(AtomicBool::new(false));
        let writer_done = Arc::clone(&done);
        let writer_lock = root_lock.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..250 {
                let lock = crate::worker_kernel::acquire_background_aot_lock(
                    &writer_lock,
                    crate::worker_kernel::AotCompileLockOwner::Helper,
                )
                .unwrap()
                .expect("single writer must acquire compile lock");
                drop(lock);
            }
            writer_done.store(true, Ordering::Release);
        });
        let mut checks = 0usize;
        while !done.load(Ordering::Acquire) || checks < 50 {
            prepare(&info, None).unwrap();
            checks += 1;
        }
        writer.join().unwrap();
        assert!(has_marker(&root).unwrap());
    }

    #[test]
    fn workspace_prepare_retries_transient_empty_lock_and_fallback_acquisition() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = crate::test_support::TempDir::new("workspace-mode-empty-lock-retry");
        let root = dir.path().to_path_buf();
        let member = root.join("member");
        fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator")).unwrap();
        fs::create_dir_all(member.join(".dart_tool/build_runner_accelerator")).unwrap();
        let info = WorkspaceDiscovery {
            root: root.clone(),
            current_package: "root".into(),
            build_workspace: true,
            output_packages: BTreeMap::from([
                ("root".into(), root.clone()),
                ("member".into(), member.clone()),
            ]),
        };
        let root_lock = root
            .join(".dart_tool/build_runner_accelerator")
            .join(crate::worker_kernel::AOT_COMPILE_LOCK_NAME);

        // 1. Permanently empty lock is still rejected after the bounded retry.
        fs::write(&root_lock, "").unwrap();
        assert!(prepare(&info, None).is_err());
        fs::remove_file(&root_lock).unwrap();

        // 2. Transiently empty lock that populates to `owner=helper` within
        //    the retry window is accepted.
        fs::write(&root_lock, "").unwrap();
        let writer_lock = root_lock.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            fs::write(&writer_lock, "pid=123\nowner=helper\ntoken=abc123\n").unwrap();
        });
        prepare(&info, None).unwrap();
        writer.join().unwrap();
        fs::remove_file(&root_lock).unwrap();

        // 3. Transiently empty lock that populates to `owner=prewarm` is still rejected.
        fs::write(&root_lock, "").unwrap();
        let writer_lock = root_lock.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            fs::write(&writer_lock, "pid=123\nowner=prewarm\ntoken=abc123\n").unwrap();
        });
        assert!(prepare(&info, None).is_err());
        writer.join().unwrap();
        fs::remove_file(&root_lock).unwrap();

        // 4. Hard-link-unsupported fallback racing concurrently against prepare
        //    never causes a spurious workspace rejection.
        let done = Arc::new(AtomicBool::new(false));
        let writer_done = Arc::clone(&done);
        let writer_lock = root_lock.clone();
        let writer = thread::spawn(move || {
            for _ in 0..250 {
                let lock = crate::worker_kernel::acquire_background_aot_lock_with(
                    &writer_lock,
                    crate::worker_kernel::AotCompileLockOwner::Helper,
                    |_src, _dst| Err(io::Error::from(io::ErrorKind::Unsupported)),
                )
                .unwrap()
                .expect("fallback direct acquisition must succeed");
                drop(lock);
            }
            writer_done.store(true, Ordering::Release);
        });
        let mut checks = 0usize;
        while !done.load(Ordering::Acquire) || checks < 50 {
            prepare(&info, None).unwrap();
            checks += 1;
        }
        writer.join().unwrap();
    }
}
