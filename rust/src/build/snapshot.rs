use crate::builder::RustBuildConfig;
use crate::digest::digest_bytes;
use crate::graph::GraphState;
use crate::metrics::{FilesystemMetrics, plan_metrics_enabled, print_plan_stage, snapshot_summary};
use crate::plan::output_path;
use crate::protocol::GlobRead;
use crate::snapshot::{
    AssetSnapshot, PhysicalScan, Snapshot, SnapshotLookup, glob_asset_key, glob_digest,
    is_descriptor_exhaustion, scan_items, scan_packages_with_parallelism, scan_parallelism,
};
use crate::workspace::Workspace;
use std::collections::{BTreeSet, HashMap, HashSet};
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
    scan_policy: &crate::snapshot::ScanPolicy,
) -> io::Result<Snapshot> {
    scan_initial_with(
        workspace,
        state,
        build_config,
        scanned_packages,
        filesystem_metrics,
        &PhysicalScan::with_policy(scan_policy, Some(&state.assets)),
        scan_parallelism(),
    )
}

pub(super) fn scan_initial_with(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    scanned_packages: &BTreeSet<String>,
    filesystem_metrics: &mut FilesystemMetrics,
    physical: &PhysicalScan<'_>,
    parallelism: usize,
) -> io::Result<Snapshot> {
    let scan = crate::wall::Span::new("workspace_scan");
    let scan_started = Instant::now();
    // Watch preflight can populate both the package index and read caches
    // before the build takes its own snapshot.
    workspace.clear_asset_caches()?;
    let mut current_snapshot =
        scan_packages_with_parallelism(workspace, scanned_packages, parallelism, physical, None)?;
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
        parallelism,
        None,
    )?;
    drop(timer);
    filesystem_metrics.initial_generated_us = stage_started.elapsed().as_micros();

    let stage_started = Instant::now();
    let timer = crate::wall::Span::new("initial_dependencies");
    add_tracked_dependency_assets(
        workspace,
        physical,
        state,
        &mut current_snapshot,
        parallelism,
        None,
    )?;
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
    stamp_evidence: Option<&Snapshot>,
    scan_policy: Option<&crate::snapshot::ScanPolicy>,
) -> io::Result<(Snapshot, u128, u128)> {
    let physical = match scan_policy {
        Some(policy) => PhysicalScan::with_policy(policy, stamp_evidence),
        None => PhysicalScan::new(workspace, stamp_evidence),
    };
    scan_committed_with(
        workspace,
        state,
        build_config,
        scanned_packages,
        reuse_source,
        &physical,
        scan_parallelism(),
    )
}

pub(super) fn scan_committed_with(
    workspace: &Workspace,
    state: &GraphState,
    build_config: &RustBuildConfig,
    scanned_packages: &BTreeSet<String>,
    reuse_source: Option<SnapshotLookup<'_>>,
    physical: &PhysicalScan<'_>,
    parallelism: usize,
) -> io::Result<(Snapshot, u128, u128)> {
    let scan = crate::wall::Span::new("post_scan");
    let post_scan_started = Instant::now();
    let globs = tracked_globs(state);
    // Glob digests need post-publication bytes even for dependencies outside
    // the scanned packages. Apply the same exclusions to both readers.
    let mut glob_members = BTreeSet::new();
    if reuse_source.is_some() {
        for glob in &globs {
            glob_members.extend(glob_matches(workspace, glob)?.iter().cloned());
        }
    }
    let reuse = reuse_source.map(|lookup| {
        move |asset: &str| {
            if glob_members.contains(asset) {
                None
            } else {
                lookup(asset)
            }
        }
    });
    let lookup = reuse.as_ref().map(|f| f as SnapshotLookup<'_>);
    let mut post_snapshot =
        scan_packages_with_parallelism(workspace, scanned_packages, parallelism, physical, lookup)?;
    let post_scan_us = post_scan_started.elapsed().as_micros();

    drop(scan);
    let _assets = crate::wall::Span::new("post_assets");
    let post_assets_started = Instant::now();
    add_current_generated_assets(
        workspace,
        physical,
        state,
        &mut post_snapshot,
        build_config,
        parallelism,
        lookup,
    )?;
    add_tracked_dependency_assets(
        workspace,
        physical,
        state,
        &mut post_snapshot,
        parallelism,
        lookup,
    )?;
    add_tracked_glob_assets(workspace, physical, globs, &mut post_snapshot)?;
    let post_assets_us = post_assets_started.elapsed().as_micros();

    Ok((post_snapshot, post_scan_us, post_assets_us))
}

fn add_current_generated_assets(
    workspace: &Workspace,
    physical: &PhysicalScan<'_>,
    state: &GraphState,
    snapshot: &mut Snapshot,
    config: &RustBuildConfig,
    parallelism: usize,
    reuse: Option<SnapshotLookup<'_>>,
) -> io::Result<()> {
    let mut outputs = Vec::new();
    let mut locations = HashMap::new();
    for action in state.actions.values() {
        let Some(builder) = config.definition(&action.builder) else {
            continue;
        };
        for output in &action.outputs {
            // Generated reads may replace a package scan entry. Keep location
            // transitions in action order so the last successful read wins.
            let previous = locations.insert(output, builder.build_to);
            if previous != Some(builder.build_to) {
                // Skip re-reading a Source output already physically scanned by
                // `scan_packages_with_parallelism` with the same `PhysicalScan`
                // unless an earlier Cache action replaced it, or the entry came
                // from a placeholder or source-reuse lookup.
                let already_scanned_source = previous.is_none()
                    && builder.build_to == crate::builder::BuildTo::Source
                    && !crate::placeholders::is_placeholder_asset(output)
                    && snapshot.contains_key(output)
                    && reuse.is_none_or(|lookup| lookup(output).is_none());
                if !already_scanned_source {
                    outputs.push((output, builder));
                }
            }
        }
    }
    drop(locations);
    scan_items(
        outputs,
        parallelism,
        |&(output, builder), buffer, parallel| {
            let path = output_path(workspace, builder, output)?;
            match physical.read(output, &path, buffer) {
                Ok(entry) => Ok(Some(entry)),
                Err(error) if parallel && is_descriptor_exhaustion(&error) => Err(error),
                Err(_) => Ok(None),
            }
        },
        |(output, _), entry| {
            if let Some(entry) = entry {
                snapshot.insert(output.clone(), entry);
            }
        },
    )
}

fn add_tracked_dependency_assets(
    workspace: &Workspace,
    physical: &PhysicalScan<'_>,
    state: &GraphState,
    snapshot: &mut Snapshot,
    parallelism: usize,
    reuse: Option<SnapshotLookup<'_>>,
) -> io::Result<()> {
    let mut seen = HashSet::new();
    let dependencies = state
        .actions
        .values()
        .flat_map(|action| {
            std::iter::once(&action.input)
                .chain(action.reads.iter())
                .chain(action.resolver_reads.iter())
        })
        .filter(|&asset| {
            if !seen.insert(asset) || snapshot.contains_key(asset) {
                return false;
            }
            // Reconciliation retains these build-start bytes. First-time
            // reads, edited sources and generated assets still go to disk.
            if let Some(entry) = reuse.and_then(|lookup| lookup(asset)) {
                snapshot.insert(asset.clone(), entry.clone());
                return false;
            }
            true
        })
        .collect();
    drop(seen);
    let missing = std::sync::LazyLock::new(|| digest_bytes(b"<missing>"));
    scan_items(
        dependencies,
        parallelism,
        |&asset, buffer, _| match workspace
            .read_source_or_cache(asset, |path| physical.read(asset, path, buffer))
        {
            Ok(entry) => Ok(entry),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(AssetSnapshot {
                stamp: None,
                exists: false,
                digest: missing.clone(),
                size: 0,
            }),
            Err(error) => Err(error),
        },
        |asset, entry| {
            snapshot.insert(asset.clone(), entry);
        },
    )
}

fn tracked_globs(state: &GraphState) -> BTreeSet<GlobRead> {
    state
        .actions
        .values()
        .flat_map(|action| action.glob_reads.iter().cloned())
        .collect()
}

fn glob_matches(workspace: &Workspace, glob: &GlobRead) -> io::Result<std::sync::Arc<[String]>> {
    match workspace.find_assets(&glob.package, &glob.pattern) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(std::sync::Arc::from([])),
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
        for asset in assets.iter() {
            if let Some(entry) = snapshot.get(asset) {
                matched.push(format!("{asset}\0{}", entry.digest));
                continue;
            }
            match workspace
                .read_source_or_cache(asset, |path| physical.read(asset, path, &mut buffer))
            {
                Ok(entry) => {
                    matched.push(format!("{asset}\0{}", entry.digest));
                    snapshot.insert(asset.clone(), entry);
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
