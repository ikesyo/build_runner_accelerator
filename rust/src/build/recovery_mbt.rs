use super::commit::COMMIT_BOUNDARY;
use super::recovery::{self, Change};
use crate::digest::digest_bytes;
use crate::graph::{GRAPH_SCHEMA_VERSION, GraphState};
use quint_connect::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Eq, PartialEq, Deserialize, Debug, Clone, Copy)]
#[serde(tag = "tag")]
enum FileVal {
    Absent,
    V0,
    V1,
    V2,
    Handwritten,
}

#[derive(Eq, PartialEq, Deserialize, Debug, Clone, Copy)]
#[serde(tag = "tag")]
enum CheckResult {
    Unchecked,
    Allowed,
    Rejected,
}

#[derive(Eq, PartialEq, Deserialize, Debug)]
struct ObservedState {
    files: BTreeMap<String, FileVal>,
    tmps: BTreeSet<String>,
    graph: FileVal,
    has_journal: bool,
    last_only_check: CheckResult,
}

/// RAII guard for overriding `commit::COMMIT_BOUNDARY` during a single test step.
struct BoundaryGuard {
    previous: Option<fn(&str) -> io::Result<()>>,
}

impl BoundaryGuard {
    fn install(hook: fn(&str) -> io::Result<()>) -> Self {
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

fn fail_on_after_restore(name: &str) -> io::Result<()> {
    if name == "after_restore" {
        Err(io::Error::other("injected after_restore crash"))
    } else {
        Ok(())
    }
}

struct RecoveryDriver {
    dir: PathBuf,
    graph_path: PathBuf,
    target_ver: FileVal,
    last_only_check: CheckResult,
}

impl RecoveryDriver {
    fn new() -> Self {
        crate::build::mbt_support::warm_up_quint_evaluator();
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let raw_dir =
            std::env::temp_dir().join(format!("bra-recovery-mbt-{}-{id}", std::process::id()));
        fs::create_dir_all(&raw_dir).expect("create temp dir");
        // Canonicalize to avoid symlinked ancestors (e.g. macOS /var -> /private/var).
        let dir = fs::canonicalize(&raw_dir).expect("canonicalize temp dir");
        let graph_path = dir.join("graph-v3.bin");
        Self {
            dir,
            graph_path,
            target_ver: FileVal::V0,
            last_only_check: CheckResult::Unchecked,
        }
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.txt"))
    }

    fn tmp_path_for(&self, key: &str) -> PathBuf {
        // Mirrors `recovery::temporary`: a dot-prefixed sibling of the output.
        self.dir
            .join(format!(".{key}.txt.build-runner-accelerator-commit.tmp"))
    }

    fn bytes_for(ver: FileVal) -> &'static [u8] {
        match ver {
            FileVal::V0 => b"v0",
            FileVal::V1 => b"v1",
            FileVal::V2 => b"v2",
            FileVal::Handwritten => b"// keep me\n",
            FileVal::Absent => unreachable!("Absent has no bytes"),
        }
    }

    fn decode_file(path: &Path) -> FileVal {
        match fs::read(path) {
            Ok(b) if b == b"v0" => FileVal::V0,
            Ok(b) if b == b"v1" => FileVal::V1,
            Ok(b) if b == b"v2" => FileVal::V2,
            Ok(b) if b == b"// keep me\n" => FileVal::Handwritten,
            Err(e) if e.kind() == io::ErrorKind::NotFound => FileVal::Absent,
            other => panic!("unexpected file at {}: {other:?}", path.display()),
        }
    }

    fn write_graph(&self, ver: FileVal) {
        let mut graph = GraphState {
            schema_version: GRAPH_SCHEMA_VERSION,
            config_digest: format!("{ver:?}"),
            ..GraphState::default()
        };
        graph.save(&self.graph_path).expect("save graph");
    }

    fn decode_graph(&self) -> FileVal {
        match fs::read(&self.graph_path) {
            Ok(bytes) => {
                let graph = GraphState::decode_checked(&bytes, false).expect("decode graph");
                match graph.config_digest.as_str() {
                    "V0" => FileVal::V0,
                    "V1" => FileVal::V1,
                    "V2" => FileVal::V2,
                    other => panic!("unexpected graph config_digest: {other}"),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => FileVal::Absent,
            Err(e) => panic!("read graph failed: {e}"),
        }
    }
}

impl Drop for RecoveryDriver {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl State<RecoveryDriver> for ObservedState {
    fn from_driver(d: &RecoveryDriver) -> Result<Self> {
        let files = ["cache_out", "source_out", "stale_out", "handwritten"]
            .into_iter()
            .map(|k| (k.to_string(), RecoveryDriver::decode_file(&d.path_for(k))))
            .collect();
        let tmps = ["cache_out", "source_out"]
            .into_iter()
            .filter(|k| d.tmp_path_for(k).exists())
            .map(str::to_string)
            .collect();
        Ok(ObservedState {
            files,
            tmps,
            graph: d.decode_graph(),
            has_journal: recovery::pending(&d.graph_path),
            last_only_check: d.last_only_check,
        })
    }
}

impl Driver for RecoveryDriver {
    type State = ObservedState;

    fn step(&mut self, step: &Step) -> Result {
        switch!(step {
            init => {
                // Each trace reuses this driver, so drop any state a previous
                // trace left behind (outputs, temporaries, graph, journal).
                for entry in fs::read_dir(&self.dir)? {
                    let path = entry?.path();
                    if path.is_dir() {
                        fs::remove_dir_all(&path)?;
                    } else {
                        fs::remove_file(&path)?;
                    }
                }
                fs::write(self.path_for("cache_out"), Self::bytes_for(FileVal::V0))?;
                fs::write(self.path_for("source_out"), Self::bytes_for(FileVal::V0))?;
                fs::write(self.path_for("stale_out"), Self::bytes_for(FileVal::V0))?;
                fs::write(self.path_for("handwritten"), Self::bytes_for(FileVal::Handwritten))?;
                self.write_graph(FileVal::V0);
                self.target_ver = FileVal::V0;
                self.last_only_check = CheckResult::Unchecked;
            },
            begin_commit(next_ver, del_stale) => {
                let next_ver: FileVal = next_ver;
                let del_stale: bool = del_stale;
                self.target_ver = next_ver;
                self.last_only_check = CheckResult::Unchecked;

                let bytes = Self::bytes_for(next_ver);
                let mut changes = BTreeMap::new();
                for key in ["cache_out", "source_out"] {
                    changes.insert(
                        self.path_for(key),
                        Change::Write {
                            bytes,
                            digest: digest_bytes(bytes),
                            remove_first: false,
                        },
                    );
                }
                if del_stale {
                    changes.insert(self.path_for("stale_out"), Change::Delete);
                }
                recovery::prepare(&self.graph_path, changes, None)?;
            },
            step_delete_stale => {
                self.last_only_check = CheckResult::Unchecked;
                let _ = fs::remove_file(self.path_for("stale_out"));
            },
            step_create_tmp(path) => {
                let path: String = path;
                self.last_only_check = CheckResult::Unchecked;
                // The real writer reserves the temporary with create_new;
                // a pre-existing temporary is an error, not an overwrite.
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(self.tmp_path_for(&path))
                    .and_then(|mut file| {
                        use std::io::Write;
                        file.write_all(Self::bytes_for(self.target_ver))
                    })?;
            },
            step_rename_tmp(path) => {
                let path: String = path;
                self.last_only_check = CheckResult::Unchecked;
                fs::rename(self.tmp_path_for(&path), self.path_for(&path))?;
            },
            step_save_graph => {
                self.last_only_check = CheckResult::Unchecked;
                self.write_graph(self.target_ver);
            },
            step_finish_commit => {
                self.last_only_check = CheckResult::Unchecked;
                recovery::finish(&self.graph_path)?;
            },
            crash_committing => {
                self.last_only_check = CheckResult::Unchecked;
            },
            run_only_check => {
                // The state projection only observes journal existence and
                // the graph version, so assert the purity requirement
                // directly: verification must not rewrite the graph or any
                // undo evidence while accepting or refusing.
                let undo_dir = self.graph_path.with_extension("commit-undo");
                let snapshot = |driver: &Self| {
                    let mut entries = BTreeMap::new();
                    if let Ok(read) = fs::read_dir(&undo_dir) {
                        for entry in read.flatten() {
                            if let Ok(bytes) = fs::read(entry.path()) {
                                entries.insert(entry.file_name(), bytes);
                            }
                        }
                    }
                    (fs::read(&driver.graph_path).ok(), entries)
                };
                let before = snapshot(self);
                self.last_only_check =
                    match recovery::require_clean_verification(&self.graph_path) {
                        Ok(()) => CheckResult::Allowed,
                        Err(_) => CheckResult::Rejected,
                    };
                assert_eq!(snapshot(self), before, "--only-check must not write");
            },
            recover_crash_midway => {
                self.last_only_check = CheckResult::Unchecked;
                let _guard = BoundaryGuard::install(fail_on_after_restore);
                let err = recovery::recover(&self.graph_path)
                    .expect_err("after_restore boundary must fail");
                assert!(err.to_string().contains("injected after_restore crash"));
            },
            recover_complete => {
                self.last_only_check = CheckResult::Unchecked;
                let recovered = recovery::recover(&self.graph_path)?;
                assert!(recovered);
            }
        })
    }
}

#[quint_run(spec = "specs/commit_recovery.qnt", max_samples = 200, max_steps = 25)]
fn mbt_commit_recovery() -> impl Driver {
    RecoveryDriver::new()
}
