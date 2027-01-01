use super::codec::{GRAPH_FORMAT_VERSION, GRAPH_MAGIC};
use super::{ActionState, GraphState};
use crate::protocol::{ApiFingerprintRecord, GlobRead};
use crate::snapshot::{AssetSnapshot, Snapshot, glob_asset_key};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bra-model-{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temporary test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fp_record(digest: &str, fingerprint: &str) -> ApiFingerprintRecord {
    ApiFingerprintRecord {
        digest: digest.to_owned(),
        fingerprint: fingerprint.to_owned(),
    }
}

fn present_asset(digest: &str) -> AssetSnapshot {
    AssetSnapshot {
        stamp: None,
        exists: true,
        digest: digest.to_owned(),
        size: 1,
    }
}

#[test]
fn dirty_context_matches_lookup_reference_for_interleaved_snapshots() {
    // Every key is absent, missing, or present in each snapshot. Exhaustive
    // pairs cover empty maps, additions/removals at both tails and in the
    // middle, and equal IDs with different existence or content evidence.
    fn snapshot(mut pattern: usize, newer: bool) -> super::Snapshot {
        let mut result = super::Snapshot::new();
        for key in ["a", "b", "c", "d"] {
            match pattern % 3 {
                0 => {}
                state => {
                    result.insert(
                        key.to_owned(),
                        AssetSnapshot {
                            stamp: None,
                            exists: state == 2,
                            digest: if newer && key == "b" { "new" } else { "old" }.into(),
                            size: u64::from(newer),
                        },
                    );
                }
            }
            pattern /= 3;
        }
        result
    }
    let dep_graph = BTreeMap::from([
        ("a".into(), vec!["b".into(), "b".into()]),
        ("b".into(), vec!["a".into(), "c".into()]),
        ("c".into(), vec!["d".into(), "missing".into()]),
    ]);
    let expected_reverse = super::reverse_resolver_deps(&dep_graph);
    for previous in 0..81 {
        let state = GraphState {
            assets: snapshot(previous, false),
            // Duplicate edges, a cycle, and an absent dependency must not
            // alter the reverse closure or make its traversal unbounded.
            resolver_dep_graph: dep_graph.clone(),
            ..Default::default()
        };
        for next in 0..81 {
            let current = snapshot(next, true);
            let expected: std::collections::HashSet<_> = state
                .assets
                .keys()
                .chain(current.keys())
                .filter(|key| {
                    let evidence = |entry: Option<&AssetSnapshot>| {
                        entry.map(|entry| (entry.exists, entry.digest.clone()))
                    };
                    evidence(state.assets.get(*key)) != evidence(current.get(*key))
                })
                .map(String::as_str)
                .collect();
            let mut tainted = expected.clone();
            loop {
                let before = tainted.len();
                for (node, deps) in &state.resolver_dep_graph {
                    if deps.iter().any(|dep| tainted.contains(dep.as_str())) {
                        tainted.insert(node.as_str());
                    }
                }
                if tainted.len() == before {
                    break;
                }
            }
            let actual = state.dirty_context(&current);
            assert_eq!(actual.changed, expected, "{previous}/{next}");
            assert_eq!(actual.tainted, tainted, "{previous}/{next}");
            if expected.is_empty() {
                assert!(actual.reverse_deps().is_none());
            } else {
                assert_eq!(actual.reverse_deps(), Some(&expected_reverse));
            }
        }
    }
}

#[test]
fn resolver_cycle_detection_handles_shared_children_and_missing_leaves() {
    let mut state = GraphState {
        resolver_dep_graph: BTreeMap::from([
            ("a".to_owned(), vec!["c".to_owned()]),
            ("b".to_owned(), vec!["c".to_owned()]),
            ("c".to_owned(), vec!["leaf".to_owned()]),
        ]),
        ..GraphState::default()
    };
    assert!(!state.has_resolver_cycle());
    state
        .resolver_dep_graph
        .insert("leaf".to_owned(), vec!["a".to_owned()]);
    assert!(state.has_resolver_cycle());
}

#[test]
fn changed_since_previous_tracks_glob_membership_and_missing_dependencies() {
    let glob = GlobRead {
        package: "app".to_owned(),
        pattern: "lib/model.*.part".to_owned(),
    };
    let state = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        assets: Snapshot::from([(
            glob_asset_key(&glob),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: "before".to_owned(),
                size: 0,
            },
        )]),
        ..GraphState::default()
    };
    let glob_action = ActionState {
        builder: "example:combining_builder".to_owned(),
        input: "app|lib/model.dart".to_owned(),
        glob_reads: vec![glob.clone()],
        status: "success".to_owned(),
        ..ActionState::default()
    };
    assert!(!state.changed_since_previous(&glob_action, &state.assets, &BTreeMap::new()));

    let mut changed_glob = state.assets.clone();
    changed_glob
        .get_mut(&glob_asset_key(&glob))
        .expect("glob snapshot")
        .digest = "after".to_owned();
    assert!(state.changed_since_previous(&glob_action, &changed_glob, &BTreeMap::new()));

    // Missing dependency becoming present marks action dirty.
    let dependency = "app|lib/conditional.dart".to_owned();
    let missing_state = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        assets: Snapshot::from([(
            dependency.clone(),
            AssetSnapshot {
                stamp: None,
                exists: false,
                digest: "<missing>".to_owned(),
                size: 0,
            },
        )]),
        ..GraphState::default()
    };
    let dep_action = ActionState {
        builder: "example:builder".to_owned(),
        input: "app|lib/model.dart".to_owned(),
        resolver_reads: vec![dependency.clone()],
        status: "success".to_owned(),
        ..ActionState::default()
    };
    let current = Snapshot::from([(dependency, present_asset("actual"))]);
    assert!(missing_state.changed_since_previous(&dep_action, &current, &BTreeMap::new()));
}

#[test]
fn binary_graph_round_trip_preserves_state() {
    let mut state = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        config_digest: "config".to_owned(),
        was_filtered: true,
        fingerprint_tracker: Default::default(),
        verified_disk_hash: Default::default(),
        retained_output_state: true,
        watch_generated_sources: BTreeSet::from(["app|lib/omitted.mid".to_owned()]),
        stock_glob_members: BTreeMap::from([(
            "step".to_owned(),
            BTreeMap::from([(
                "app|lib/*.dart".to_owned(),
                vec![
                    "app|lib/source.dart".to_owned(),
                    "app|lib/generated.dart".to_owned(),
                ],
            )]),
        )]),
        stock_input_order: BTreeMap::from([(
            "step".to_owned(),
            vec!["app|lib/b.dart".to_owned(), "app|lib/a.dart".to_owned()],
        )]),
        output_locations: BTreeMap::from([("app|lib/model.g.dart".to_owned(), true)]),
        assets: Snapshot::from([(
            "app|lib/model.dart".to_owned(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: "asset-digest".to_owned(),
                size: 12,
            },
        )]),
        resolver_dep_graph: BTreeMap::from([(
            "app|lib/model.dart".to_owned(),
            vec!["app|lib/conditional.dart".to_owned()],
        )]),
        asset_fingerprints: BTreeMap::from([(
            "app|lib/model.dart".to_owned(),
            fp_record("digest", "fingerprint"),
        )]),
        actions: BTreeMap::from([(
            "example:builder|app|lib/model.dart".to_owned(),
            ActionState {
                shared_part: Some(crate::shared_library::SharedContribution {
                    header: "// dart format off\npart of '../model.dart';\n\n".into(),
                    imports: "// === example:builder imports.\nimport 'dart:math' as i0;\n\n"
                        .into(),
                    source: "// === example:builder contribution.\nclass Generated {}\n\n".into(),
                }),
                builder: "example:builder".to_owned(),
                input: "app|lib/model.dart".to_owned(),
                reads: vec!["app|lib/model.dart".to_owned()],
                resolver_reads: vec!["app|lib/conditional.dart".to_owned()],
                resolver_content_reads: vec!["app|lib/other.dart".to_owned()],
                resolver_entrypoints: vec!["app|lib/model.dart".to_owned()],
                glob_reads: vec![GlobRead {
                    package: "app".to_owned(),
                    pattern: "lib/*.part".to_owned(),
                }],
                outputs: vec!["app|lib/model.g.dart".to_owned()],
                output_digests: BTreeMap::from([(
                    "app|lib/model.g.dart".to_owned(),
                    "output-digest".to_owned(),
                )]),
                status: "success".to_owned(),
            },
        )]),
    };
    let dir = TempDir::new("graph-round-trip");
    let path = dir.path().join("graph.bin");

    state.save(&path).expect("save graph");
    let bytes = std::fs::read(&path).expect("read graph");
    assert_eq!(&bytes[..GRAPH_MAGIC.len()], GRAPH_MAGIC);
    assert_eq!(bytes[GRAPH_MAGIC.len()], GRAPH_FORMAT_VERSION);
    assert_eq!(
        GraphState::load_without_recovery(&path).expect("load graph"),
        state
    );
}

#[test]
fn merge_api_fingerprints_handles_updates_removals_and_conflicts() {
    let mut state = GraphState {
        asset_fingerprints: BTreeMap::from([
            ("app|lib/a.dart".to_owned(), fp_record("d-old", "old")),
            ("app|lib/b.dart".to_owned(), fp_record("d-b", "kept")),
        ]),
        ..GraphState::default()
    };
    state.merge_api_fingerprints(BTreeMap::from([
        ("app|lib/a.dart".to_owned(), Some(fp_record("d-new", "new"))),
        ("app|lib/b.dart".to_owned(), None),
        ("app|lib/c.dart".to_owned(), Some(fp_record("d-c", "added"))),
        ("app|lib/d.dart".to_owned(), None),
    ]));
    assert_eq!(
        state.asset_fingerprints,
        BTreeMap::from([
            ("app|lib/a.dart".to_owned(), fp_record("d-new", "new")),
            ("app|lib/c.dart".to_owned(), fp_record("d-c", "added")),
        ])
    );
    assert!(state.has_api_fingerprint_report("app|lib/a.dart"));
    assert!(state.has_api_fingerprint_report("app|lib/b.dart"));
    assert!(state.has_api_fingerprint_report("app|lib/d.dart"));
    assert!(!state.has_api_fingerprint_report("app|lib/unseen.dart"));

    // Conflicting reports drop evidence for the build and cannot be resurrected until update_assets.
    let mut conflict = GraphState::default();
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/a.dart".to_owned(),
        Some(fp_record("d-1", "f-1")),
    )]));
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/a.dart".to_owned(),
        Some(fp_record("d-2", "f-2")),
    )]));
    assert!(!conflict.asset_fingerprints.contains_key("app|lib/a.dart"));
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/a.dart".to_owned(),
        Some(fp_record("d-1", "f-1")),
    )]));
    assert!(!conflict.asset_fingerprints.contains_key("app|lib/a.dart"));

    // An unavailable report after a recorded one is also a conflict.
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/c.dart".to_owned(),
        Some(fp_record("d-c", "f-c")),
    )]));
    conflict.merge_api_fingerprints(BTreeMap::from([("app|lib/c.dart".to_owned(), None)]));
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/c.dart".to_owned(),
        Some(fp_record("d-c", "f-c")),
    )]));
    assert!(!conflict.asset_fingerprints.contains_key("app|lib/c.dart"));

    // Agreeing reports are kept, and update_assets clears build conflicts.
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/b.dart".to_owned(),
        Some(fp_record("d-b", "f-b")),
    )]));
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/b.dart".to_owned(),
        Some(fp_record("d-b", "f-b")),
    )]));
    assert_eq!(
        conflict.asset_fingerprints.get("app|lib/b.dart"),
        Some(&fp_record("d-b", "f-b"))
    );
    conflict.update_assets(BTreeMap::from([(
        "app|lib/a.dart".to_owned(),
        present_asset("d-1"),
    )]));
    assert!(!conflict.fingerprint_tracker.has_conflicts());
    conflict.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/a.dart".to_owned(),
        Some(fp_record("d-1", "f-1")),
    )]));
    assert_eq!(
        conflict.asset_fingerprints.get("app|lib/a.dart"),
        Some(&fp_record("d-1", "f-1"))
    );
}

#[test]
fn update_assets_tracks_fresh_stale_removed_and_superseded_fingerprints() {
    let mut state = GraphState {
        assets: BTreeMap::from([
            ("app|lib/kept.dart".to_owned(), present_asset("aaa")),
            ("app|lib/changed.dart".to_owned(), present_asset("bbb")),
            ("app|lib/removed.dart".to_owned(), present_asset("ccc")),
            ("app|lib/relearned.dart".to_owned(), present_asset("ddd")),
            ("app|lib/restored.dart".to_owned(), present_asset("rrr")),
            ("app|lib/rewritten.dart".to_owned(), present_asset("www")),
        ]),
        asset_fingerprints: BTreeMap::from([
            ("app|lib/kept.dart".to_owned(), fp_record("d-kept", "kept")),
            ("app|lib/changed.dart".to_owned(), fp_record("d-old", "old")),
            ("app|lib/removed.dart".to_owned(), fp_record("d-rem", "rem")),
            (
                "app|lib/relearned.dart".to_owned(),
                fp_record("d-stale", "stale"),
            ),
        ]),
        ..GraphState::default()
    };
    state.merge_api_fingerprints(BTreeMap::from([
        (
            "app|lib/relearned.dart".to_owned(),
            Some(fp_record("d-fresh", "fresh")),
        ),
        (
            "app|lib/new.dart".to_owned(),
            Some(fp_record("d-new", "new")),
        ),
        (
            "app|lib/restored.dart".to_owned(),
            Some(fp_record("d-mid", "intermediate")),
        ),
        (
            "app|lib/removed.dart".to_owned(),
            Some(fp_record("d-gone", "gone")),
        ),
        (
            "app|lib/rewritten.dart".to_owned(),
            Some(fp_record("d-written", "written")),
        ),
    ]));
    state.supersede_api_fingerprint_reports(&BTreeSet::from([
        "app|lib/restored.dart".to_owned(),
        "app|lib/rewritten.dart".to_owned(),
    ]));
    state.update_assets(BTreeMap::from([
        ("app|lib/kept.dart".to_owned(), present_asset("aaa")),
        (
            "app|lib/changed.dart".to_owned(),
            present_asset("bbb-changed"),
        ),
        (
            "app|lib/relearned.dart".to_owned(),
            present_asset("ddd-changed"),
        ),
        ("app|lib/new.dart".to_owned(), present_asset("nnn")),
        ("app|lib/restored.dart".to_owned(), present_asset("rrr")),
        (
            "app|lib/rewritten.dart".to_owned(),
            present_asset("www-changed"),
        ),
    ]));
    assert_eq!(
        state.asset_fingerprints,
        BTreeMap::from([
            ("app|lib/kept.dart".to_owned(), fp_record("d-kept", "kept")),
            (
                "app|lib/relearned.dart".to_owned(),
                fp_record("d-fresh", "fresh")
            ),
            ("app|lib/new.dart".to_owned(), fp_record("d-new", "new")),
        ])
    );
}

#[test]
fn invalid_or_obsolete_graphs_are_rejected_and_discarded_without_removing_files() {
    let dir = TempDir::new("graph-obsolete");
    let path = dir.path().join("graph.bin");
    let source = dir.path().join("source.dart");
    let output = dir.path().join("source.g.dart");
    std::fs::write(&source, b"user source").unwrap();
    std::fs::write(&output, b"existing output").unwrap();

    // Non-binary header fails load_checked with InvalidData and resets on load_without_recovery.
    std::fs::write(&path, b"{}\n").unwrap();
    let error = GraphState::load_checked(&path).expect_err("invalid graph should fail");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        GraphState::load_without_recovery(&path)
            .unwrap()
            .actions
            .is_empty()
    );
    assert!(path.exists());

    for (format, schema) in [
        (1, super::GRAPH_SCHEMA_VERSION),
        (2, super::GRAPH_SCHEMA_VERSION),
        (3, super::GRAPH_SCHEMA_VERSION),
        (4, 10),
        (99, super::GRAPH_SCHEMA_VERSION),
        (GRAPH_FORMAT_VERSION, 1),
        (GRAPH_FORMAT_VERSION, 8),
    ] {
        let previous = GraphState {
            schema_version: schema,
            config_digest: "obsolete configuration".to_owned(),
            ..GraphState::default()
        };
        if schema != super::GRAPH_SCHEMA_VERSION {
            assert!(!previous.is_compatible("obsolete configuration"));
        }
        let mut bytes = previous.encode().unwrap();
        bytes[GRAPH_MAGIC.len()] = format;
        std::fs::write(&path, &bytes).unwrap();
        let state = GraphState::load_without_recovery(&path).unwrap();
        assert!(state.actions.is_empty());
        assert!(state.config_digest.is_empty());
        assert_eq!(state.schema_version, super::GRAPH_SCHEMA_VERSION);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read(&source).unwrap(), b"user source");
        assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
    }
    assert!(
        GraphState::load_without_recovery(dir.path()).is_err(),
        "filesystem IO errors stay explicit"
    );
}

#[test]
fn update_metadata_if_changed_tracks_persist_requirement() {
    let mut state = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        config_digest: "same".to_owned(),
        ..GraphState::default()
    };
    assert!(!state.update_metadata_if_changed("same", Snapshot::new()));

    state.schema_version = 1;
    let assets = Snapshot::from([("app|lib/model.dart".to_owned(), present_asset("digest"))]);
    assert!(state.update_metadata_if_changed("new", assets.clone()));
    assert_eq!(state.schema_version, super::GRAPH_SCHEMA_VERSION);
    assert_eq!(state.config_digest, "new");
    assert_eq!(state.assets, assets);
    let mut learned = assets.clone();
    learned.values_mut().next().unwrap().stamp = Some([42; 8]);
    assert_eq!(assets, learned);
    assert!(state.update_metadata_if_changed("new", learned.clone()));
    let mut loaded = GraphState::decode_checked(&state.encode().unwrap(), true).unwrap();
    assert!(!loaded.update_metadata_if_changed("new", learned));
    assert!(loaded.update_metadata_if_changed("new", assets));
}

#[test]
fn no_work_prunes_deleted_origins_and_keeps_source_lifecycle_invalidation() {
    let reader = "app|lib/main.dart";
    let unit = "app|lib/unit.dart";
    let mut state = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        config_digest: "same".into(),
        assets: Snapshot::from([
            (reader.into(), present_asset("reader")),
            (unit.into(), present_asset("unit")),
        ]),
        resolver_dep_graph: BTreeMap::from([
            (reader.into(), vec![unit.into()]),
            (unit.into(), vec![reader.into()]),
        ]),
        ..GraphState::default()
    };
    let restored = state.assets.clone();
    let mut deleted = restored.clone();
    deleted.get_mut(unit).unwrap().exists = false;
    assert!(state.dirty_context(&deleted).tainted().contains(reader));
    assert!(state.update_metadata_if_changed("same", deleted.clone()));
    assert!(!state.has_resolver_cycle());
    assert!(state.dirty_context(&restored).tainted().contains(reader));

    // An exact metadata match still needs a save if pruning changed the graph.
    state
        .resolver_dep_graph
        .insert(unit.into(), vec![reader.into()]);
    assert!(state.update_metadata_if_changed("same", deleted.clone()));
    assert!(!state.resolver_dep_graph.contains_key(unit));
    assert!(!state.update_metadata_if_changed("same", deleted));
}

#[test]
fn graph_publication_preserves_taint_through_untracked_drain_library() {
    let reader = "app|lib/main.dart";
    let external = "ext|lib/bridge.dart";
    let source = "app|lib/api.dart";
    let mut state = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        config_digest: "same".into(),
        resolver_dep_graph: BTreeMap::from([
            (reader.into(), vec![external.into()]),
            (external.into(), vec![source.into()]),
        ]),
        ..GraphState::default()
    };
    let mut snapshot = Snapshot::from([
        (reader.into(), present_asset("reader")),
        (source.into(), present_asset("old")),
    ]);
    state.update_assets(snapshot.clone());
    assert!(!state.update_metadata_if_changed("same", snapshot.clone()));
    assert_eq!(state.resolver_dep_graph[external], [source]);

    snapshot.insert(source.into(), present_asset("new"));
    assert!(state.dirty_context(&snapshot).tainted().contains(reader));
    let consumer = ActionState {
        input: reader.into(),
        resolver_entrypoints: vec![reader.into()],
        ..ActionState::default()
    };
    assert!(state.changed_since_previous(&consumer, &snapshot, &BTreeMap::new()));
}

#[test]
fn encode_matches_header_plus_postcard_stdvec() {
    let reference = |state: &GraphState| {
        let payload = postcard::to_stdvec(state).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(GRAPH_MAGIC);
        expected.push(GRAPH_FORMAT_VERSION);
        expected.extend_from_slice(&state.schema_version.to_be_bytes());
        expected.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        expected.extend_from_slice(&payload);
        expected
    };

    let empty = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        ..GraphState::default()
    };
    assert_eq!(empty.encode().unwrap(), reference(&empty));

    let populated = GraphState {
        schema_version: super::GRAPH_SCHEMA_VERSION,
        config_digest: "cfg-123".to_owned(),
        assets: Snapshot::from([
            ("app|lib/a.dart".to_owned(), present_asset("b3-aaa")),
            ("app|lib/b.dart".to_owned(), present_asset("b3-bbb")),
        ]),
        resolver_dep_graph: BTreeMap::from([(
            "app|lib/a.dart".to_owned(),
            vec!["app|lib/b.dart".to_owned()],
        )]),
        asset_fingerprints: BTreeMap::from([(
            "app|lib/b.dart".to_owned(),
            fp_record("b3-bbb", "fp-1"),
        )]),
        actions: BTreeMap::from([(
            "action-1".to_owned(),
            ActionState {
                builder: "app:copy".to_owned(),
                input: "app|lib/a.dart".to_owned(),
                outputs: vec!["app|lib/a.out".to_owned()],
                output_digests: BTreeMap::from([("app|lib/a.out".to_owned(), "b3-out".to_owned())]),
                glob_reads: vec![GlobRead {
                    package: "app".to_owned(),
                    pattern: "lib/*.dart".to_owned(),
                }],
                ..ActionState::default()
            },
        )]),
        ..GraphState::default()
    };
    assert_eq!(populated.encode().unwrap(), reference(&populated));
}
