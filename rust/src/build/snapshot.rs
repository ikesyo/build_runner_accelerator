use crate::builder::RustBuildConfig;
use crate::digest::digest_bytes;
use crate::graph::GraphState;
use crate::metrics::{FilesystemMetrics, plan_metrics_enabled, print_plan_stage, snapshot_summary};
use crate::plan::output_path;
use crate::protocol::GlobRead;
use crate::snapshot::{
    AssetSnapshot, PhysicalScan, Snapshot, SnapshotLookup, glob_asset_key, glob_digest,
};
use crate::workspace::Workspace;
use std::collections::BTreeSet;
use std::io;
use std::time::Instant;

pub(super) fn scanned_packages(
    workspace: &Workspace,
    build_config: &RustBuildConfig,
) -> BTreeSet<String> {
    build_config
        .builders
        .iter()
        .map(|builder| builder.package.clone())
        .chain(std::iter::once(workspace.root_package.clone()))
        .collect()
}

pub(super) fn scan_initial(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    scanned_packages: &BTreeSet<String>,
    filesystem_metrics: &mut FilesystemMetrics,
) -> io::Result<Snapshot> {
    scan_initial_with(
        workspace,
        state,
        build_config,
        scanned_packages,
        filesystem_metrics,
        &PhysicalScan::new(workspace, Some(&state.assets)),
    )
}

pub(super) fn scan_initial_with(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    scanned_packages: &BTreeSet<String>,
    filesystem_metrics: &mut FilesystemMetrics,
    physical: &PhysicalScan<'_>,
) -> io::Result<Snapshot> {
    let scan = crate::wall::Span::new("workspace_scan");
    let scan_started = Instant::now();
    // Watch preflight can populate both the package index and read caches
    // before the build takes its own snapshot.
    workspace.clear_asset_caches()?;
    let mut current_snapshot =
        crate::snapshot::scan_packages_reusing(workspace, scanned_packages, physical, None)?;
    filesystem_metrics.initial_scan_us = scan_started.elapsed().as_micros();
    let (initial_scan_assets, initial_scan_bytes) = snapshot_summary(&current_snapshot);
    scan.attribute("scan.assets", initial_scan_assets as u64);
    scan.attribute("scan.bytes", initial_scan_bytes);
    drop(scan);
    filesystem_metrics.initial_scan_assets = initial_scan_assets;
    filesystem_metrics.initial_scan_bytes = initial_scan_bytes;
    if plan_metrics_enabled() {
        print_plan_stage(
            "workspace-scan",
            format_args!(
                "packages={} assets={} bytes={} elapsed_us={}",
                scanned_packages.len(),
                initial_scan_assets,
                initial_scan_bytes,
                filesystem_metrics.initial_scan_us,
            ),
        );
    }

    let stage_started = Instant::now();
    let timer = crate::wall::Span::new("initial_generated");
    add_current_generated_assets(
        workspace,
        physical,
        state,
        &mut current_snapshot,
        build_config,
    )?;
    drop(timer);
    filesystem_metrics.initial_generated_us = stage_started.elapsed().as_micros();

    let stage_started = Instant::now();
    let timer = crate::wall::Span::new("initial_dependencies");
    add_tracked_dependency_assets(workspace, physical, state, &mut current_snapshot)?;
    drop(timer);
    filesystem_metrics.initial_dependencies_us = stage_started.elapsed().as_micros();

    let stage_started = Instant::now();
    let timer = crate::wall::Span::new("initial_globs");
    add_tracked_glob_assets(
        workspace,
        physical,
        tracked_globs(state),
        &mut current_snapshot,
    )?;
    drop(timer);
    filesystem_metrics.initial_globs_us = stage_started.elapsed().as_micros();

    Ok(current_snapshot)
}

pub(super) fn scan_committed(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    scanned_packages: &BTreeSet<String>,
    reuse_source: Option<SnapshotLookup<'_>>,
) -> io::Result<(Snapshot, u128, u128)> {
    let scan = crate::wall::Span::new("post_scan");
    let post_scan_started = Instant::now();
    let physical = PhysicalScan::new(workspace, None);
    let globs = tracked_globs(state);
    let mut post_snapshot = if let Some(reuse_source) = reuse_source {
        // The glob node is computed from post-publication bytes, even when
        // reconciliation keeps build-start evidence for the asset itself.
        let mut glob_members = BTreeSet::new();
        for glob in &globs {
            glob_members.extend(glob_matches(workspace, glob)?);
        }
        crate::snapshot::scan_packages_reusing(
            workspace,
            scanned_packages,
            &physical,
            Some(&|asset| {
                if glob_members.contains(asset) {
                    return None;
                }
                reuse_source(asset)
            }),
        )?
    } else {
        crate::snapshot::scan_packages_reusing(workspace, scanned_packages, &physical, None)?
    };
    let post_scan_us = post_scan_started.elapsed().as_micros();

    drop(scan);
    let _assets = crate::wall::Span::new("post_assets");
    let post_assets_started = Instant::now();
    add_current_generated_assets(
        workspace,
        &physical,
        state,
        &mut post_snapshot,
        build_config,
    )?;
    add_tracked_dependency_assets(workspace, &physical, state, &mut post_snapshot)?;
    add_tracked_glob_assets(workspace, &physical, globs, &mut post_snapshot)?;
    let post_assets_us = post_assets_started.elapsed().as_micros();

    Ok((post_snapshot, post_scan_us, post_assets_us))
}

fn add_current_generated_assets(
    workspace: &Workspace,
    physical: &PhysicalScan<'_>,
    state: &GraphState,
    snapshot: &mut Snapshot,
    config: &RustBuildConfig,
) -> io::Result<()> {
    let mut buffer = [0; 64 * 1024];
    for action in state.actions.values() {
        let Some(builder) = config.definition(&action.builder) else {
            continue;
        };
        for output in &action.outputs {
            let path = output_path(workspace, builder, output)?;
            if let Ok(entry) = physical.read(output, &path, &mut buffer) {
                snapshot.insert(output.clone(), entry);
            }
        }
    }
    Ok(())
}

fn add_tracked_dependency_assets(
    workspace: &Workspace,
    physical: &PhysicalScan<'_>,
    state: &GraphState,
    snapshot: &mut Snapshot,
) -> io::Result<()> {
    let mut buffer = [0; 64 * 1024];
    let dependencies = state.actions.values().flat_map(|action| {
        std::iter::once(&action.input)
            .chain(action.reads.iter())
            .chain(action.resolver_reads.iter())
    });
    for asset in dependencies {
        if snapshot.contains_key(asset) {
            continue;
        }
        match workspace.read_source_or_cache(asset, |path| physical.read(asset, path, &mut buffer))
        {
            Ok(entry) => {
                snapshot.insert(asset.clone(), entry);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                snapshot.insert(
                    asset.clone(),
                    AssetSnapshot {
                        stamp: None,
                        exists: false,
                        digest: digest_bytes(b"<missing>"),
                        size: 0,
                    },
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn tracked_globs(state: &GraphState) -> BTreeSet<GlobRead> {
    state
        .actions
        .values()
        .flat_map(|action| action.glob_reads.iter().cloned())
        .collect()
}

fn glob_matches(workspace: &Workspace, glob: &GlobRead) -> io::Result<Vec<String>> {
    match workspace.find_assets(&glob.package, &glob.pattern) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

fn add_tracked_glob_assets(
    workspace: &Workspace,
    physical: &PhysicalScan<'_>,
    globs: BTreeSet<GlobRead>,
    snapshot: &mut Snapshot,
) -> io::Result<()> {
    let mut buffer = [0; 64 * 1024];
    for glob in globs {
        let assets = glob_matches(workspace, &glob)?;
        let mut matched = Vec::with_capacity(assets.len());
        for asset in assets {
            if let Some(entry) = snapshot.get(&asset) {
                matched.push(format!("{asset}\0{}", entry.digest));
                continue;
            }
            match workspace
                .read_source_or_cache(&asset, |path| physical.read(&asset, path, &mut buffer))
            {
                Ok(entry) => {
                    matched.push(format!("{asset}\0{}", entry.digest));
                    snapshot.insert(asset, entry);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        matched.sort();
        let serialized_size = matched.iter().map(String::len).sum::<usize>();
        snapshot.insert(
            glob_asset_key(&glob),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: glob_digest(&matched),
                size: serialized_size as u64,
            },
        );
    }
    Ok(())
}
