use super::*;
use crate::build::snapshot;
use crate::build::{self, commit, transaction::PendingTransaction};
use crate::digest::digest_bytes;
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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
    let (post, _, _) =
        snapshot::scan_committed(&workspace, &state, &config, &BTreeSet::new(), None)?;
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

#[cfg(target_os = "linux")]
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
    let (post, _, _) =
        snapshot::scan_committed(&workspace, &state, &config, &BTreeSet::new(), None)?;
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

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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
