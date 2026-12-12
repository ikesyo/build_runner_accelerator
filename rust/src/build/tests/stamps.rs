use super::*;
#[cfg(target_os = "linux")]
use crate::build::snapshot;
use crate::build::{self, commit, transaction::PendingTransaction};
use crate::digest::digest_bytes;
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
    )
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
            Some(crate::file_stamp::stamp(&workspace.path_for_asset(asset)?)?)
        );
        entry.digest = "recorded".into();
    }
    state.assets = current;
    let reused = initial(&workspace, &state, &config)?;
    let (post, _, _) =
        snapshot::scan_committed(&workspace, &state, &config, &BTreeSet::new(), None)?;
    for asset in [dep, member, added, output] {
        assert_eq!(reused[asset].digest, "recorded");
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
    assert_eq!(
        state.assets[asset].stamp,
        Some(crate::file_stamp::stamp(&cache)?)
    );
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
    assert_eq!(
        state.assets[asset].stamp,
        Some(crate::file_stamp::stamp(&cache)?)
    );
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
    assert_eq!(
        learned[output].stamp,
        Some(crate::file_stamp::stamp(&path)?)
    );
    state.assets = learned;
    fs::write(&path, "manual")?;
    let mut edited = initial(&workspace, &state, &config)?;
    assert!(edited[output].stamp.is_some());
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
