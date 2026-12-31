use super::*;
use crate::build::snapshot;
use crate::build::{self, commit, transaction::PendingTransaction};
use crate::digest::digest_bytes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::file_stamp::expected_stamp;
use crate::snapshot::Snapshot;

#[test]
fn stamp_changes_preserve_preflight_guards_and_watch_classification() -> io::Result<()> {
    let (_temp, workspace, config, mut assets) = planning_fixture(1)?;
    let input = assets.keys().next().unwrap().clone();
    let plan = build::planning::create(
        &workspace,
        &GraphState::default(),
        &config,
        &assets,
        &BTreeSet::new(),
    )?;
    let output = plan.specs[0].outputs[0].clone();
    assets.insert(output.clone(), assets[&input].clone());
    let mut state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "config".into(),
        assets: assets.clone(),
        watch_generated_sources: [output.clone()].into(),
        ..Default::default()
    };
    let preflight = build::Preflight {
        config_digest: "config".into(),
        snapshot: assets.clone(),
        plan,
        packages: Default::default(),
        filesystem_metrics: Default::default(),
        scan_policy: crate::snapshot::ScanPolicy::new(&workspace),
    };
    for entry in assets.values_mut() {
        entry.stamp = Some([1; 8]);
    }
    assert!(preflight.plan_if_unchanged(&assets).is_some());
    assert!(state.dirty_context(&assets).changed().is_empty());
    // Legacy retention checks the primary and filtered conflicts check the output.
    assert!(!build::snapshot_entry_changed(
        &state.assets,
        &assets,
        &input
    ));
    assert!(!build::snapshot_entry_changed(
        &state.assets,
        &assets,
        &output
    ));
    let classify = |state: &mut GraphState, current: &Snapshot| {
        build::reclassify_watch_generated_sources(
            &workspace,
            state,
            &config,
            "config",
            &BTreeSet::new(),
            false,
            current,
            &crate::watch::WatchChanges::default(),
        )
    };
    assert!(
        !classify(&mut state, &assets)?
            .unwrap()
            .contains_key(&output)
    );
    assets.get_mut(&output).unwrap().digest = "edited".into();
    assert!(build::snapshot_entry_changed(
        &state.assets,
        &assets,
        &output
    ));
    assert!(
        classify(&mut state, &assets)?
            .unwrap()
            .contains_key(&output)
    );
    Ok(())
}

#[test]
fn only_check_leaves_obsolete_graph_and_learned_noop_preserves_bytes_and_mtime() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("stamp-noop", "app")?;
    let graph = build::graph_path(&workspace);
    let config = dirty_test_config(&[]);
    let mut state = GraphState {
        schema_version: 10,
        ..Default::default()
    };
    state.save(&graph)?;
    let mut old = fs::read(&graph)?;
    old[4] = 4;
    fs::write(&graph, &old)?;
    let before = graph.metadata()?.modified()?;
    let mut state = build::recovery::recover_and_load(&graph)?;
    assert_eq!(state.schema_version, 11);
    let transaction = PendingTransaction::new(&[], &state, vec![]);
    let metrics = commit::commit(
        &mut state,
        commit::CommitInputs {
            only_check: true,
            keep_modified_outputs: false,
            explicit_keep_modified_outputs: false,
            workspace: &workspace,
            state_path: &graph,
            build_config: &config,
            config_digest: "config".into(),
            scanned_packages: &BTreeSet::new(),
            expected_outputs: Default::default(),
            source_snapshot_evidence: None,
            filtered_snapshot_evidence: None,
            scan_policy: None,
            transaction,
        },
    )?;
    assert!(metrics.graph_save_skipped);
    assert_eq!(fs::read(&graph)?, old);
    assert_eq!(graph.metadata()?.modified()?, before);

    let mut assets = Snapshot::from([(
        "app|lib/a".into(),
        crate::snapshot::AssetSnapshot {
            exists: true,
            digest: digest_bytes(b"a"),
            size: 1,
            stamp: None,
        },
    )]);
    commit::save_no_work(&mut state, &graph, "config", assets.clone(), 0)?;
    assets.values_mut().next().unwrap().stamp = Some([1; 8]);
    assert!(
        !commit::save_no_work(&mut state, &graph, "config", assets.clone(), 0)?.graph_save_skipped
    );
    let bytes = fs::read(&graph)?;
    fs::File::options()
        .write(true)
        .open(&graph)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))?;
    let mtime = graph.metadata()?.modified()?;
    let mut loaded = build::recovery::recover_and_load(&graph)?;
    assert!(commit::save_no_work(&mut loaded, &graph, "config", assets, 0)?.graph_save_skipped);
    assert_eq!(fs::read(&graph)?, bytes);
    assert_eq!(graph.metadata()?.modified()?, mtime);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn initial(
    workspace: &Workspace,
    state: &GraphState,
    config: &RustBuildConfig,
) -> io::Result<Snapshot> {
    // Leave this package outside the package walk to exercise tracked reads.
    snapshot::scan_initial_with(
        workspace,
        state,
        config,
        &BTreeSet::new(),
        &mut Default::default(),
        &crate::snapshot::PhysicalScan::settled(workspace, Some(&state.assets)),
        crate::snapshot::scan_parallelism(),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn parallel_generated_and_dependency_scans_mix_reuse_rehash_and_missing() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("parallel-assets", "app")?;
    let mut builder = configured_builder("builder", "app:default", 0, 0);
    Arc::make_mut(&mut builder.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[builder]);
    let mut action = ActionState {
        builder: "builder".into(),
        input: "app|lib/dep1".into(),
        ..Default::default()
    };
    let cache = workspace.cache_path_for_asset("app|lib/gen1")?;
    fs::create_dir_all(cache.parent().unwrap())?;
    // A generated read error other than NotFound is also skipped.
    fs::create_dir(workspace.cache_path_for_asset("app|lib/gen0")?)?;
    // A generated cache entry must survive a subsequent dependency lookup
    // even when a different file exists at the source location.
    fs::write(
        workspace.path_for_asset("app|lib/gen1")?,
        b"source conflict",
    )?;
    action.reads.push("app|lib/gen1".into());
    for i in 0..192 {
        let output = format!("app|lib/gen{i}");
        let dep = format!("app|lib/dep{i}");
        action.outputs.extend([output.clone(), output.clone()]);
        action.reads.push(dep.clone());
        action
            .resolver_reads
            .extend([dep.clone(), format!("app|lib/absent{i}")]);
        if i % 4 != 0 {
            fs::write(workspace.cache_path_for_asset(&output)?, b"generated")?;
            let path = if i % 2 == 0 {
                workspace.cache_path_for_asset(&dep)?
            } else {
                workspace.path_for_asset(&dep)?
            };
            fs::write(path, b"dependency")?;
        }
    }
    let mut state = GraphState {
        actions: [("key".into(), action)].into(),
        ..Default::default()
    };
    let scan = |state: &GraphState, parallelism| {
        snapshot::scan_initial_with(
            &workspace,
            state,
            &config,
            &BTreeSet::new(),
            &mut Default::default(),
            &crate::snapshot::PhysicalScan::settled(&workspace, Some(&state.assets)),
            parallelism,
        )
    };
    let check = |actual: &Snapshot, expected: &Snapshot| {
        assert_eq!(actual.len(), expected.len());
        for (key, entry) in expected {
            assert!(entry.persisted_eq(&actual[key]), "{key}");
        }
    };
    let mut expected = scan(&state, 1)?;
    check(&scan(&state, 8)?, &expected);
    assert_eq!(expected.len(), 144 + 192 + 192);
    assert!(!expected.contains_key("app|lib/gen0"));
    assert_eq!(expected["app|lib/gen1"].digest, digest_bytes(b"generated"));
    for key in ["app|lib/dep0", "app|lib/absent1"] {
        assert!(!expected[key].exists);
        assert_eq!(expected[key].stamp, None);
        assert_eq!(expected[key].digest, digest_bytes(b"<missing>"));
    }
    state.assets = expected.clone();
    // Exercise hits and misses in early and late chunks of both stages.
    for kind in ["gen", "dep"] {
        for i in [1, 2, 189, 190] {
            let key = format!("app|lib/{kind}{i}");
            let saved = state.assets.get_mut(&key).unwrap();
            let path = if kind == "gen" || i % 2 == 0 {
                workspace.cache_path_for_asset(&key)?
            } else {
                workspace.path_for_asset(&key)?
            };
            assert_eq!(saved.stamp, expected_stamp(&path)?);
            saved.digest = "sentinel".into();
            if let Some(value) = &mut saved.stamp {
                if i % 2 == 0 {
                    value[1] ^= 1;
                } else {
                    expected.get_mut(&key).unwrap().digest = "sentinel".into();
                }
            }
        }
    }
    check(&scan(&state, 1)?, &expected);
    check(&scan(&state, 8)?, &expected);
    // The committed scan must ignore initial reuse evidence in both stages.
    let (post, _, _) = snapshot::scan_committed(
        &workspace,
        &state,
        &config,
        &BTreeSet::new(),
        None,
        None,
        None,
    )?;
    assert_eq!(post["app|lib/gen1"].digest, digest_bytes(b"generated"));
    assert_eq!(post["app|lib/dep1"].digest, digest_bytes(b"dependency"));
    Ok(())
}

#[test]
fn generated_location_changes_apply_in_order_across_chunks() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("output-order", "app")?;
    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 1, 0);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[source, cache]);
    let a = "app|lib/a";
    let b = "app|lib/b";
    for output in [a, b] {
        fs::write(workspace.path_for_asset(output)?, b"source")?;
        let path = workspace.cache_path_for_asset(output)?;
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"cache")?;
    }
    let mut state = GraphState::default();
    for (index, builder) in ["source", "cache", "source"].into_iter().enumerate() {
        let mut outputs = vec![a.into()];
        if index < 2 {
            outputs.push(b.into());
        }
        outputs.extend((0..64).map(|n| format!("app|lib/missing{index}_{n}")));
        state.actions.insert(
            index.to_string(),
            ActionState {
                builder: builder.into(),
                input: a.into(),
                outputs,
                ..Default::default()
            },
        );
    }
    for parallelism in [1, 4] {
        let assets = snapshot::scan_initial_with(
            &workspace,
            &state,
            &config,
            &BTreeSet::new(),
            &mut Default::default(),
            &crate::snapshot::PhysicalScan::new(&workspace, None),
            parallelism,
        )?;
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[a].digest, digest_bytes(b"source"));
        assert_eq!(assets[b].digest, digest_bytes(b"cache"));
    }
    Ok(())
}

#[test]
fn parallel_asset_errors_follow_enumeration_order_across_chunks() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("asset-errors", "app")?;
    let config = dirty_test_config(&[configured_builder("builder", "app:default", 0, 0)]);
    for generated in [true, false] {
        let mut action = ActionState {
            input: "app|lib/input".into(),
            builder: "builder".into(),
            ..Default::default()
        };
        let assets = if generated {
            &mut action.outputs
        } else {
            &mut action.reads
        };
        assets.extend((0..160).map(|i| format!("app|lib/missing{i}")));
        // The first error follows many reads. A later chunk starts with
        // a lexicographically earlier error and may complete first.
        assets[29] = "z-first-error".into();
        assets[40] = "a-later-error".into();
        let state = GraphState {
            actions: [("key".into(), action)].into(),
            ..Default::default()
        };
        for parallelism in [1, 4] {
            let error = snapshot::scan_initial_with(
                &workspace,
                &state,
                &config,
                &BTreeSet::new(),
                &mut Default::default(),
                &crate::snapshot::PhysicalScan::new(&workspace, None),
                parallelism,
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("z-first-error"), "{error}");
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn tracked_reads_bypass_preflight_bytes_refresh_globs_and_reuse_only_initially() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("stamp-preflight", "app")?;
    let config = dirty_test_config(&[configured_builder("builder", "app:default", 0, 0)]);
    let dep = "app|lib/dep";
    let member = "app|lib/glob.txt";
    let added = "app|lib/glob2.txt";
    let output = "app|lib/generated";
    let glob = crate::protocol::GlobRead {
        package: "app".into(),
        pattern: "lib/glob*.txt".into(),
    };
    let mut state = GraphState {
        actions: [(
            "key".into(),
            ActionState {
                builder: "builder".into(),
                input: dep.into(),
                outputs: vec![output.into()],
                glob_reads: vec![glob.clone()],
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    for asset in [dep, member, output] {
        fs::write(workspace.path_for_asset(asset)?, "A")?;
        assert_eq!(&**workspace.read_asset_or_cache_shared(asset)?, b"A");
        fs::write(workspace.path_for_asset(asset)?, "B")?;
    }
    assert_eq!(workspace.find_assets("app", &glob.pattern)?, [member]);
    fs::write(workspace.path_for_asset(added)?, "B")?;
    let mut current = initial(&workspace, &state, &config)?;
    assert_eq!(workspace.read_metrics().asset_read_cache_misses, 3);
    assert_eq!(workspace.read_metrics().asset_read_cache_hits, 0);
    assert_eq!(&**workspace.read_asset_or_cache_shared(dep)?, b"B");
    assert_eq!(current[&crate::snapshot::glob_asset_key(&glob)].stamp, None);
    for asset in [dep, member, added, output] {
        let entry = current.get_mut(asset).unwrap();
        assert_eq!(entry.digest, digest_bytes(b"B"));
        assert_eq!(
            entry.stamp,
            expected_stamp(&workspace.path_for_asset(asset)?)?
        );
        entry.digest = "recorded".into();
    }
    state.assets = current;
    let reused = initial(&workspace, &state, &config)?;
    let (post, _, _) = snapshot::scan_committed(
        &workspace,
        &state,
        &config,
        &BTreeSet::new(),
        None,
        None,
        None,
    )?;
    for asset in [dep, member, added, output] {
        if state.assets[asset].stamp.is_some() {
            assert_eq!(reused[asset].digest, "recorded");
        } else {
            assert_eq!(reused[asset].digest, digest_bytes(b"B"));
        }
        assert_eq!(post[asset].digest, digest_bytes(b"B"));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn dependency_selection_tracks_missing_cache_source_links_and_errors() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("stamp-dep", "app")?;
    let config = dirty_test_config(&[]);
    let asset = "app|lib/dep";
    let path = workspace.path_for_asset(asset)?;
    let cache = workspace.cache_path_for_asset(asset)?;
    let mut state = GraphState {
        actions: [(
            "key".into(),
            ActionState {
                input: asset.into(),
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    let scan = |state: &mut GraphState| -> io::Result<()> {
        state.assets = initial(&workspace, state, &config)?;
        Ok(())
    };
    scan(&mut state)?;
    assert!(!state.assets[asset].exists);
    assert_eq!(state.assets[asset].stamp, None);
    fs::create_dir_all(cache.parent().unwrap())?;
    fs::write(&cache, "cache")?;
    scan(&mut state)?;
    assert_eq!(state.assets[asset].digest, digest_bytes(b"cache"));
    assert_eq!(state.assets[asset].stamp, expected_stamp(&cache)?);
    fs::write(&path, "source")?;
    scan(&mut state)?;
    assert_eq!(state.assets[asset].digest, digest_bytes(b"source"));
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink(&cache, &path)?;
    scan(&mut state)?;
    assert_eq!(state.assets[asset].digest, digest_bytes(b"cache"));
    assert_eq!(state.assets[asset].stamp, None);
    fs::remove_file(&path)?;
    std::os::unix::fs::symlink("missing", &path)?;
    scan(&mut state)?;
    assert_eq!(state.assets[asset].digest, digest_bytes(b"cache"));
    assert_eq!(state.assets[asset].stamp, expected_stamp(&cache)?);
    fs::remove_file(&cache)?;
    scan(&mut state)?;
    assert!(!state.assets[asset].exists);
    assert_eq!(state.assets[asset].stamp, None);
    fs::remove_file(&path)?;
    fs::write(&cache, "cache")?;
    fs::create_dir(&path)?;
    assert_eq!(
        scan(&mut state).unwrap_err().kind(),
        io::ErrorKind::IsADirectory
    );
    fs::remove_dir(&path)?;
    fs::write(&path, "hidden")?;
    let sources = serde_json::from_value(json!({
        "app": {"targets": [{"include": ["lib/**"], "exclude": ["lib/dep"]}]}
    }))?;
    workspace.configure_sources(Some(&Arc::new(sources)));
    scan(&mut state)?;
    assert_eq!(state.assets[asset].digest, digest_bytes(b"cache"));
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn retained_output_learns_physical_stamp_without_binding_manual_edits() -> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("stamp-keep", "app")?;
    let config = dirty_test_config(&[configured_builder("builder", "app:default", 0, 0)]);
    let output = "app|lib/generated";
    let path = workspace.path_for_asset(output)?;
    fs::write(&path, "generated")?;
    let mut state = GraphState {
        actions: [(
            "key".into(),
            ActionState {
                builder: "builder".into(),
                input: "app|lib/source".into(),
                outputs: vec![output.into()],
                ..Default::default()
            },
        )]
        .into(),
        ..Default::default()
    };
    state.assets = initial(&workspace, &state, &config)?;
    state.assets.get_mut(output).unwrap().stamp = None;
    let mut learned = initial(&workspace, &state, &config)?;
    assert!(build::apply_retained_output_snapshots(&state, &mut learned).is_empty());
    assert_eq!(learned[output].stamp, expected_stamp(&path)?);
    state.assets = learned;
    fs::write(&path, "manual")?;
    let mut edited = initial(&workspace, &state, &config)?;
    assert_eq!(edited[output].digest, digest_bytes(b"manual"));
    assert_eq!(edited[output].stamp, expected_stamp(&path)?);
    assert!(build::apply_retained_output_snapshots(&state, &mut edited).contains(output));
    assert_eq!(edited[output].digest, digest_bytes(b"generated"));
    assert_eq!(edited[output].stamp, None);
    state.assets = edited;
    assert_eq!(
        initial(&workspace, &state, &config)?[output].digest,
        digest_bytes(b"manual")
    );
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn dirty_output_sampling_reuses_settled_stamps_and_detects_edits_retention_and_conflicts()
-> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let (_temp, workspace) = crate::test_support::TempDir::workspace("stamp-dirty", "app")?;
    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 0, 1);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[source.clone(), cache.clone()]);

    let src_out = "app|lib/src.g.dart";
    let cache_out = "app|lib/cache.part";
    let shared = "app|lib/shared.out";
    let unrecorded = "app|lib/unrecorded.g.dart";

    let src_path = workspace.path_for_asset(src_out)?;
    let cache_path = workspace.cache_path_for_asset(cache_out)?;
    let shared_src_path = workspace.path_for_asset(shared)?;
    let shared_cache_path = workspace.cache_path_for_asset(shared)?;
    let unrecorded_path = workspace.path_for_asset(unrecorded)?;

    fs::create_dir_all(cache_path.parent().unwrap())?;
    fs::write(&src_path, b"source-v1")?;
    fs::write(&cache_path, b"cache-v1")?;
    fs::write(&shared_src_path, b"shared-src")?;
    fs::write(&shared_cache_path, b"shared-cache")?;

    let src_spec = build_spec(&source, "app|lib/a.dart", &[src_out, shared, unrecorded]);
    let cache_spec = build_spec(&cache, "app|lib/b.dart", &[cache_out, shared]);
    let specs = vec![src_spec.clone(), cache_spec.clone()];

    let mut state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "config".into(),
        actions: BTreeMap::from([
            (
                src_spec.action_key(),
                ActionState {
                    builder: source.definition.id.clone(),
                    input: src_spec.input.clone(),
                    outputs: vec![src_out.into(), shared.into()],
                    output_digests: BTreeMap::from([
                        (src_out.into(), digest_bytes(b"source-v1")),
                        (shared.into(), digest_bytes(b"shared-src")),
                    ]),
                    status: "success".into(),
                    ..Default::default()
                },
            ),
            (
                cache_spec.action_key(),
                ActionState {
                    builder: cache.definition.id.clone(),
                    input: cache_spec.input.clone(),
                    outputs: vec![cache_out.into(), shared.into()],
                    output_digests: BTreeMap::from([
                        (cache_out.into(), digest_bytes(b"cache-v1")),
                        (shared.into(), digest_bytes(b"shared-cache")),
                    ]),
                    status: "success".into(),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };

    // Establish initial physical stamps for every output.
    let packages = BTreeSet::from(["app".to_owned()]);
    let mut current = snapshot::scan_initial_with(
        &workspace,
        &state,
        &config,
        &packages,
        &mut Default::default(),
        &crate::snapshot::PhysicalScan::settled(&workspace, None),
        4,
    )?;
    state.assets = current.clone();

    // Inject sentinels while preserving valid settled stamps.
    for asset in [src_out, cache_out] {
        current.get_mut(asset).unwrap().digest = "sentinel".into();
    }
    // Bind `shared` in `current` to the source path's stamp with a sentinel.
    let shared_src_stamp = expected_stamp(&shared_src_path)?;
    current.insert(
        shared.into(),
        crate::snapshot::AssetSnapshot {
            exists: true,
            digest: "shared-src-sentinel".into(),
            size: b"shared-src".len() as u64,
            stamp: shared_src_stamp,
        },
    );

    let sample = |recorded: &Snapshot| {
        build::dirty::sample_output_digests_with(
            &workspace,
            &state,
            &config,
            &specs,
            &crate::snapshot::PhysicalScan::settled(&workspace, Some(recorded)),
        )
    };

    let (recorded_digests, declared_digests, _) = sample(&current)?;
    let expected_src = if expected_stamp(&src_path)?.is_some() {
        "sentinel".to_owned()
    } else {
        digest_bytes(b"source-v1")
    };
    let expected_cache = if expected_stamp(&cache_path)?.is_some() {
        "sentinel".to_owned()
    } else {
        digest_bytes(b"cache-v1")
    };
    let expected_shared_src = if shared_src_stamp.is_some() {
        "shared-src-sentinel".to_owned()
    } else {
        digest_bytes(b"shared-src")
    };
    assert_eq!(declared_digests[0][0], (src_out, Some(expected_src)));
    assert_eq!(declared_digests[0][1], (shared, Some(expected_shared_src)));
    assert_eq!(declared_digests[0][2], (unrecorded, None));
    assert_eq!(declared_digests[1][0], (cache_out, Some(expected_cache)));
    // Cache location for `shared` has a different inode than `shared_src_path`,
    // so it must hash the real cache bytes instead of reusing the source sentinel.
    assert_eq!(
        declared_digests[1][1],
        (shared, Some(digest_bytes(b"shared-cache")))
    );
    assert!(!recorded_digests.is_empty());

    // Unrecorded declared output appears on disk and must be detected.
    fs::write(&unrecorded_path, b"unexpected")?;
    let (_, declared_digests, _) = sample(&current)?;
    assert_eq!(
        declared_digests[0][2],
        (unrecorded, Some(digest_bytes(b"unexpected")))
    );
    fs::remove_file(&unrecorded_path)?;

    // External same-size edit with restored mtime advances ctime and must rehash.
    let before_stamp = crate::file_stamp::stamp(&src_path)?;
    let mtime = src_path.metadata()?.modified()?;
    fs::write(&src_path, b"source-v2")?;
    let file = fs::File::options().write(true).open(&src_path)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        file.set_modified(mtime)?;
        if expected_stamp(&src_path)?.is_none()
            || crate::file_stamp::stamp(&src_path)?[6..] != before_stamp[6..]
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "ctime did not advance"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let (_, declared_digests, _) = sample(&current)?;
    assert_eq!(
        declared_digests[0][0],
        (src_out, Some(digest_bytes(b"source-v2")))
    );

    // Retention (--keep-modified-outputs) clears the edited output's stamp so
    // dirty sampling still reads pre-retention physical bytes (or None if missing).
    let mut retained_current = snapshot::scan_initial_with(
        &workspace,
        &state,
        &config,
        &packages,
        &mut Default::default(),
        &crate::snapshot::PhysicalScan::settled(&workspace, None),
        4,
    )?;
    let retained = build::apply_retained_output_snapshots(&state, &mut retained_current);
    assert!(retained.contains(src_out));
    assert_eq!(retained_current[src_out].digest, digest_bytes(b"source-v1"));
    assert_eq!(retained_current[src_out].stamp, None);
    let (_, declared_digests, _) = sample(&retained_current)?;
    assert_eq!(
        declared_digests[0][0],
        (src_out, Some(digest_bytes(b"source-v2")))
    );
    fs::remove_file(&src_path)?;
    let (_, declared_digests, _) = sample(&retained_current)?;
    assert_eq!(declared_digests[0][0], (src_out, None));

    // A matching stamp cannot hide an unreadable output file.
    fs::write(&src_path, b"source-v1")?;
    let unreadable_stamp = expected_stamp(&src_path)?;
    fs::set_permissions(&src_path, fs::Permissions::from_mode(0o000))?;
    if let Err(err) = fs::File::open(&src_path) {
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let mut unreadable = current.clone();
        unreadable.insert(
            src_out.into(),
            crate::snapshot::AssetSnapshot {
                exists: true,
                digest: "sentinel".into(),
                size: b"source-v1".len() as u64,
                stamp: unreadable_stamp,
            },
        );
        let err = sample(&unreadable).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
    let _ = fs::set_permissions(&src_path, fs::Permissions::from_mode(0o644));
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn committed_scan_reuses_settled_stamps_and_preserves_location_transitions_and_exclusions()
-> io::Result<()> {
    let (_temp, workspace) = crate::test_support::TempDir::workspace("stamp-commit", "app")?;
    let sources = serde_json::from_value(json!({
        "app": {"targets": [{"include": ["lib/**"], "exclude": ["lib/excluded.g.dart"]}]}
    }))?;
    workspace.configure_sources(Some(&Arc::new(sources)));

    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 1, 0);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[source, cache]);

    let unchanged_src = "app|lib/unchanged.g.dart";
    let edited_src = "app|lib/edited.g.dart";
    let retained_src = "app|lib/retained.g.dart";
    let excluded_src = "app|lib/excluded.g.dart";
    let cached_out = "app|lib/cached.part";
    let transition = "app|lib/transition.out";
    let glob_member = "app|lib/glob_item.txt";
    let glob = crate::protocol::GlobRead {
        package: "app".into(),
        pattern: "lib/glob_*.txt".into(),
    };

    for (asset, bytes) in [
        (unchanged_src, b"unchanged".as_slice()),
        (edited_src, b"before".as_slice()),
        (retained_src, b"manual".as_slice()),
        (excluded_src, b"excluded".as_slice()),
        (transition, b"transition-src".as_slice()),
        (glob_member, b"glob-bytes".as_slice()),
    ] {
        fs::write(workspace.path_for_asset(asset)?, bytes)?;
    }
    let cache_path = workspace.cache_path_for_asset(cached_out)?;
    fs::create_dir_all(cache_path.parent().unwrap())?;
    fs::write(&cache_path, b"cached-bytes")?;
    fs::write(
        workspace.cache_path_for_asset(transition)?,
        b"transition-cache",
    )?;

    let state = GraphState {
        actions: BTreeMap::from([
            (
                "0_source".into(),
                ActionState {
                    builder: "source".into(),
                    input: "app|lib/a.dart".into(),
                    outputs: vec![
                        unchanged_src.into(),
                        edited_src.into(),
                        retained_src.into(),
                        excluded_src.into(),
                        transition.into(),
                    ],
                    glob_reads: vec![glob.clone()],
                    ..Default::default()
                },
            ),
            (
                "1_cache".into(),
                ActionState {
                    builder: "cache".into(),
                    input: "app|lib/b.dart".into(),
                    outputs: vec![cached_out.into(), transition.into()],
                    ..Default::default()
                },
            ),
            (
                "2_source_again".into(),
                ActionState {
                    builder: "source".into(),
                    input: "app|lib/c.dart".into(),
                    outputs: vec![transition.into()],
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };

    let packages = BTreeSet::from(["app".to_owned()]);
    let mut initial_snapshot = snapshot::scan_initial_with(
        &workspace,
        &state,
        &config,
        &packages,
        &mut Default::default(),
        &crate::snapshot::PhysicalScan::settled(&workspace, None),
        4,
    )?;
    // PackageSources excluded `excluded_src`, yet add_current_generated_assets must read it.
    assert_eq!(
        initial_snapshot[excluded_src].digest,
        digest_bytes(b"excluded")
    );
    // Source -> Cache -> Source transition must end on Source even when Source
    // was already in snapshot from scan_packages_with_parallelism.
    assert_eq!(
        initial_snapshot[transition].digest,
        digest_bytes(b"transition-src")
    );

    // Inject sentinels for untouched outputs + glob member.
    for asset in [unchanged_src, excluded_src, cached_out, glob_member] {
        initial_snapshot.get_mut(asset).unwrap().digest = "sentinel".into();
    }
    // Simulate a retained output whose logical digest has stamp = None.
    initial_snapshot.get_mut(retained_src).unwrap().digest = "logical-retained".into();
    initial_snapshot.get_mut(retained_src).unwrap().stamp = None;
    // Simulate an external edit to `edited_src` before commit scan.
    fs::write(workspace.path_for_asset(edited_src)?, b"externally-edited")?;

    let (post, _, _) = snapshot::scan_committed_with(
        &workspace,
        &state,
        &config,
        &packages,
        None,
        &crate::snapshot::PhysicalScan::settled(&workspace, Some(&initial_snapshot)),
        4,
    )?;

    for (asset, path, fallback) in [
        (
            unchanged_src,
            workspace.path_for_asset(unchanged_src)?,
            b"unchanged".as_slice(),
        ),
        (
            excluded_src,
            workspace.path_for_asset(excluded_src)?,
            b"excluded".as_slice(),
        ),
        (cached_out, cache_path.clone(), b"cached-bytes".as_slice()),
        (
            glob_member,
            workspace.path_for_asset(glob_member)?,
            b"glob-bytes".as_slice(),
        ),
    ] {
        if expected_stamp(&path)?.is_some() {
            assert_eq!(post[asset].digest, "sentinel", "{asset}");
        } else {
            assert_eq!(post[asset].digest, digest_bytes(fallback), "{asset}");
        }
    }
    // Externally edited and retained (stamp: None) outputs must always be rehashed.
    assert_eq!(post[edited_src].digest, digest_bytes(b"externally-edited"));
    assert_eq!(post[retained_src].digest, digest_bytes(b"manual"));
    assert_eq!(post[transition].digest, digest_bytes(b"transition-src"));

    // Verify a Source -> Cache transition (without a trailing Source) resolves to Cache
    // even when `transition` was already scanned by `scan_packages_with_parallelism`.
    let mut cache_final_state = state.clone();
    cache_final_state.actions.remove("2_source_again");
    let (post_cache, _, _) = snapshot::scan_committed_with(
        &workspace,
        &cache_final_state,
        &config,
        &packages,
        None,
        &crate::snapshot::PhysicalScan::settled(&workspace, Some(&initial_snapshot)),
        4,
    )?;
    assert_eq!(
        post_cache[transition].digest,
        digest_bytes(b"transition-cache")
    );

    // If a custom reuse_source blindly returns an entry for a Source output,
    // add_current_generated_assets must still verify it through PhysicalScan.
    let stale = crate::snapshot::AssetSnapshot {
        exists: true,
        digest: "blind-reuse".into(),
        size: 5,
        stamp: None,
    };
    let reuse = |asset: &str| (asset == edited_src).then_some(&stale);
    let (post_reused, _, _) = snapshot::scan_committed_with(
        &workspace,
        &state,
        &config,
        &packages,
        Some(&reuse),
        &crate::snapshot::PhysicalScan::settled(&workspace, Some(&initial_snapshot)),
        4,
    )?;
    assert_eq!(
        post_reused[edited_src].digest,
        digest_bytes(b"externally-edited")
    );
    Ok(())
}
