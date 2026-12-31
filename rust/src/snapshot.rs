mod physical;
pub(crate) use physical::{PhysicalScan, ScanPolicy};

use crate::digest::digest_bytes;
use crate::workspace::Workspace;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::thread;

const PARALLEL_SCAN_THRESHOLD: usize = 64;
const MIN_FILES_PER_WORKER: usize = 32;
const MAX_SCAN_WORKERS: usize = 8;

pub(crate) use bra_model::snapshot::SnapshotLookup;
pub use bra_model::snapshot::{
    AssetSnapshot, Snapshot, asset_digests, glob_asset_key, glob_digest,
};

#[allow(dead_code)]
#[cfg(test)]
fn scan_packages_sequential(
    workspace: &Workspace,
    packages: &BTreeSet<String>,
) -> io::Result<Snapshot> {
    let mut snapshot = Snapshot::new();
    let virtual_primary = std::cell::LazyCell::new(|| AssetSnapshot {
        stamp: None,
        exists: true,
        digest: digest_bytes(b"<virtual-primary>"),
        size: 0,
    });
    for package in packages {
        for (asset, path) in workspace.list_package_assets(package)? {
            if crate::placeholders::is_placeholder_asset(&asset) {
                return Err(io::Error::other(format!(
                    "Unsupported native source at a virtual primary path: {asset}"
                )));
            }
            let bytes = std::fs::read(&path)?;
            snapshot.insert(
                asset,
                AssetSnapshot {
                    stamp: None,
                    exists: true,
                    digest: digest_bytes(&bytes),
                    size: bytes.len() as u64,
                },
            );
        }
        // Stock adds these IDs to the plan independently of filesystem sources.
        // A constant snapshot is primary-input evidence, not readable content.
        for path in crate::placeholders::PATHS {
            snapshot.insert(format!("{package}|{path}"), (*virtual_primary).clone());
        }
    }
    Ok(snapshot)
}

fn scan_asset(
    scan: &PhysicalScan<'_>,
    asset: &str,
    path: &Path,
    buffer: &mut [u8],
) -> io::Result<AssetSnapshot> {
    if crate::placeholders::is_placeholder_asset(asset) {
        return Err(io::Error::other(format!(
            "Unsupported native source at a virtual primary path: {asset}"
        )));
    }
    scan.read(asset, path, buffer)
}

/// Whether an error reports descriptor/handle exhaustion, using each
/// platform's own codes: ENFILE (23) / EMFILE (24) on unix,
/// ERROR_TOO_MANY_OPEN_FILES (4) on Windows.
pub(crate) fn is_descriptor_exhaustion(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(23) | Some(24))
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(4)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

/// Read contiguous chunks with a private buffer per worker. Apply results on
/// the caller in input order, moving each item (including owned package IDs)
/// only once. The last read argument is true during the parallel attempt, so
/// optional reads can propagate descriptor exhaustion for a serial retry.
pub(crate) fn scan_items<T: Sync, R: Send>(
    items: Vec<T>,
    parallelism: usize,
    read: impl Fn(&T, &mut [u8], bool) -> io::Result<R> + Sync,
    mut insert: impl FnMut(T, R),
) -> io::Result<()> {
    let workers = scan_worker_count(items.len(), parallelism);
    if workers > 1 {
        let scan_chunk = |chunk: &[T]| {
            let mut buffer = [0; 64 * 1024];
            let mut entries = Vec::with_capacity(chunk.len());
            for item in chunk {
                entries.push(read(item, &mut buffer, true)?);
            }
            Ok(entries)
        };
        let scanned = thread::scope(|scope| -> io::Result<Vec<_>> {
            let mut handles = Vec::new();
            let mut by_index = BTreeMap::new();
            let scan_chunk = &scan_chunk;
            for (index, chunk) in items.chunks(items.len().div_ceil(workers)).enumerate() {
                // Thread creation failure must not fail an otherwise viable scan.
                match thread::Builder::new().spawn_scoped(scope, move || scan_chunk(chunk)) {
                    Ok(handle) => handles.push((index, handle)),
                    Err(_) => {
                        by_index.insert(index, scan_chunk(chunk));
                    }
                }
            }
            // Join every worker before selecting the first error in chunk order.
            for (index, handle) in handles {
                let result = handle
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("snapshot scan thread panicked")));
                by_index.insert(index, result);
            }
            by_index.into_values().collect()
        });
        match scanned {
            Ok(chunks) => {
                for (item, entry) in items.into_iter().zip(chunks.into_iter().flatten()) {
                    insert(item, entry);
                }
                return Ok(());
            }
            // Retry after all concurrent opens have been released.
            Err(error) if is_descriptor_exhaustion(&error) => {}
            Err(error) => return Err(error),
        }
    }
    // Small scans and retries insert directly without a temporary results vector.
    let mut buffer = [0; 64 * 1024];
    for item in items {
        let entry = read(&item, &mut buffer, false)?;
        insert(item, entry);
    }
    Ok(())
}

pub(crate) fn scan_parallelism() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

fn scan_worker_count(file_count: usize, parallelism: usize) -> usize {
    if file_count < PARALLEL_SCAN_THRESHOLD {
        1
    } else {
        parallelism
            .min(MAX_SCAN_WORKERS)
            .min(file_count / MIN_FILES_PER_WORKER)
            .max(1)
    }
}

#[cfg(test)]
pub fn scan_packages(workspace: &Workspace, packages: &BTreeSet<String>) -> io::Result<Snapshot> {
    scan_packages_with_parallelism(
        workspace,
        packages,
        scan_parallelism(),
        &PhysicalScan::new(workspace, None),
        None,
    )
}

/// `parallelism` is the host parallelism the worker count derives from;
/// tests pass explicit values so the parallel path is exercised even on
/// single-CPU runners.
pub(crate) fn scan_packages_with_parallelism(
    workspace: &Workspace,
    packages: &BTreeSet<String>,
    parallelism: usize,
    scan: &PhysicalScan<'_>,
    reuse: Option<SnapshotLookup<'_>>,
) -> io::Result<Snapshot> {
    let mut snapshot = Snapshot::new();
    let virtual_primary = std::cell::LazyCell::new(|| AssetSnapshot {
        stamp: None,
        exists: true,
        digest: digest_bytes(b"<virtual-primary>"),
        size: 0,
    });
    for package in packages {
        let mut files = workspace.list_package_assets(package)?;
        if let Some(reuse) = reuse {
            files.retain_mut(|(asset, _)| {
                if !crate::placeholders::is_placeholder_asset(asset)
                    && let Some(entry) = reuse(asset)
                {
                    snapshot.insert(std::mem::take(asset), entry.clone());
                    return false;
                }
                true
            });
        }
        scan_items(
            files,
            parallelism,
            |(asset, path), buffer, _| scan_asset(scan, asset, path, buffer),
            |(asset, _), entry| {
                snapshot.insert(asset, entry);
            },
        )?;
        // Stock adds these IDs to the plan independently of filesystem sources.
        // A constant snapshot is primary-input evidence, not readable content.
        for path in crate::placeholders::PATHS {
            snapshot.insert(format!("{package}|{path}"), (*virtual_primary).clone());
        }
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use crate::workspace::Workspace;
    use std::fs;
    use std::hint::black_box;
    use std::time::Instant;

    fn build_temp_workspace(label: &str, lib_files: &[(&str, &[u8])]) -> (TempDir, Workspace) {
        let guard = TempDir::new(&format!("snapshot-{label}"));
        let dir = guard.path();
        fs::create_dir_all(dir.join(".dart_tool")).unwrap();
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(dir.join("pubspec.yaml"), "name: app\n").unwrap();
        fs::write(
            dir.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../","packageUri":"lib/"}]}"#,
        )
        .unwrap();
        for (rel_path, contents) in lib_files {
            let path = dir.join("lib").join(rel_path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, contents).unwrap();
        }
        let workspace = Workspace::load(guard.0.clone()).unwrap();
        (guard, workspace)
    }

    const _: fn() = || {
        fn assert_sync<T: Sync>() {}
        assert_sync::<Workspace>();
    };

    #[cfg(any(unix, windows))]
    #[test]
    fn descriptor_exhaustion_retries_serially_before_inserting_any_results() -> io::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let retried = AtomicBool::new(false);
        let mut inserted = Vec::new();
        scan_items(
            (0..128).collect(),
            4,
            |&index, _, parallel| {
                if parallel && index == 64 {
                    retried.store(true, Ordering::Relaxed);
                    #[cfg(unix)]
                    let code = libc::EMFILE;
                    #[cfg(windows)]
                    let code = 4;
                    return Err(io::Error::from_raw_os_error(code));
                }
                Ok(parallel)
            },
            |index, parallel| {
                assert!(!parallel);
                inserted.push(index);
            },
        )?;
        assert!(retried.load(Ordering::Relaxed));
        assert_eq!(inserted, (0..128).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn scan_packages_matches_sequential_for_200_varied_files() {
        let mut owned_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(200);
        owned_files.push(("empty.dart".to_owned(), Vec::new()));
        owned_files.push((
            "binary.bin".to_owned(),
            vec![0xff, 0xfe, 0x00, 0x80, 0xc3, 0x28, 0xaa],
        ));
        // Larger than the 64KiB streaming buffer, to cross read boundaries.
        owned_files.push((
            "large.bin".to_owned(),
            (0..200_000u32).map(|i| (i % 251) as u8).collect(),
        ));
        for index in 3..200 {
            owned_files.push((
                format!("sub_{}/file_{index:03}.dart", index % 5),
                format!("// file {index}\nfinal value{index} = {};\n", index * 31).into_bytes(),
            ));
        }
        let file_refs: Vec<(&str, &[u8])> = owned_files
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        let (_guard, workspace) = build_temp_workspace("equiv-200", &file_refs);
        let packages = BTreeSet::from(["app".to_owned()]);

        let expected = scan_packages_sequential(&workspace, &packages).unwrap();
        let actual = scan_packages(&workspace, &packages).unwrap();
        assert_eq!(actual, expected);
        // Force the parallel path regardless of host CPU count.
        let forced = scan_packages_with_parallelism(
            &workspace,
            &packages,
            8,
            &PhysicalScan::new(&workspace, None),
            None,
        )
        .unwrap();
        assert_eq!(forced, expected);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let scan = PhysicalScan::settled(&workspace, None);
            let serial =
                scan_packages_with_parallelism(&workspace, &packages, 1, &scan, None).unwrap();
            let parallel =
                scan_packages_with_parallelism(&workspace, &packages, 8, &scan, None).unwrap();
            assert_eq!(serial, expected);
            assert_eq!(parallel, serial);
            for (asset, entry) in &serial {
                assert!(entry.persisted_eq(&parallel[asset]));
            }

            // Force both a hit and a miss in each chunk. A fresh hash cannot
            // produce either sentinel, even if the underlying bytes match.
            let files = workspace.list_package_assets("app").unwrap();
            let chunk_size = files.len().div_ceil(scan_worker_count(files.len(), 8));
            let mut recorded = serial.clone();
            let mut expected = serial;
            assert!(files.chunks(chunk_size).len() >= 2);
            for chunk in files.chunks(chunk_size) {
                for (index, (key, path)) in chunk.iter().enumerate() {
                    let stamp = crate::file_stamp::expected_stamp(path).unwrap();
                    assert_eq!(expected[key].stamp, stamp);
                    let saved = recorded.get_mut(key).unwrap();
                    saved.digest = "sentinel".into();
                    if let Some(value) = &mut saved.stamp {
                        if index % 2 == 0 {
                            expected.get_mut(key).unwrap().digest = "sentinel".into();
                        } else {
                            value[1] ^= 1;
                        }
                    }
                }
            }
            let reuse = PhysicalScan::settled(&workspace, Some(&recorded));
            let reused =
                scan_packages_with_parallelism(&workspace, &packages, 8, &reuse, None).unwrap();
            assert_eq!(reused, expected);
            for (asset, entry) in &expected {
                assert!(entry.persisted_eq(&reused[asset]));
            }
        }

        // The sequential oracle uses `fs::read` + `digest_bytes`, so the
        // equality checks above already cross-validate the streaming path;
        // pin digests directly as well for representative contents: empty,
        // non-UTF8, and multi-buffer files.
        for (asset, contents) in [
            ("app|lib/empty.dart", &[][..]),
            (
                "app|lib/binary.bin",
                &[0xff, 0xfe, 0x00, 0x80, 0xc3, 0x28, 0xaa][..],
            ),
            (
                "app|lib/large.bin",
                &owned_files
                    .iter()
                    .find(|(path, _)| path == "large.bin")
                    .unwrap()
                    .1[..],
            ),
        ] {
            let entry = &expected[asset];
            assert_eq!(entry.digest, digest_bytes(contents), "digest for {asset}");
            assert_eq!(entry.size, contents.len() as u64, "size for {asset}");
        }
    }

    #[test]
    fn scan_packages_matches_sequential_at_threshold_boundaries() {
        // Vary lib/ file counts around PARALLEL_SCAN_THRESHOLD; the enumerated
        // total also includes pubspec.yaml and .dart_tool/package_config.json,
        // so both sides of the threshold are covered.
        for lib_file_count in [61_usize, 62] {
            let owned_files: Vec<(String, Vec<u8>)> = (0..lib_file_count)
                .map(|index| {
                    (
                        format!("file_{index:03}.dart"),
                        format!("const v{index} = {index};\n").into_bytes(),
                    )
                })
                .collect();
            let file_refs: Vec<(&str, &[u8])> = owned_files
                .iter()
                .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
                .collect();
            let (_guard, workspace) =
                build_temp_workspace(&format!("boundary-{lib_file_count}"), &file_refs);
            // Pin the enumerated total (lib/ files + pubspec.yaml +
            // .dart_tool/package_config.json) so a fixture change cannot
            // silently drop a threshold side from coverage.
            assert_eq!(
                workspace.list_package_assets("app").unwrap().len(),
                lib_file_count + 2,
                "enumerated total drifted for lib_file_count={lib_file_count}"
            );
            let packages = BTreeSet::from(["app".to_owned()]);

            let expected = scan_packages_sequential(&workspace, &packages).unwrap();
            let actual = scan_packages(&workspace, &packages).unwrap();
            assert_eq!(
                actual, expected,
                "mismatch for lib_file_count={lib_file_count}"
            );
            // Force each worker-count shape regardless of host CPU count.
            for parallelism in [1_usize, 4] {
                let forced = scan_packages_with_parallelism(
                    &workspace,
                    &packages,
                    parallelism,
                    &PhysicalScan::new(&workspace, None),
                    None,
                )
                .unwrap();
                assert_eq!(
                    forced, expected,
                    "mismatch for lib_file_count={lib_file_count} parallelism={parallelism}"
                );
            }
        }
    }

    #[test]
    fn scan_packages_preserves_first_placeholder_error_in_sorted_order() {
        let mut owned_files: Vec<(String, Vec<u8>)> = (0..100)
            .map(|index| {
                (
                    format!("file_{index:03}.dart"),
                    format!("const x{index} = {index};\n").into_bytes(),
                )
            })
            .collect();
        owned_files.push(("$lib$".to_owned(), b"placeholder".to_vec()));
        let file_refs: Vec<(&str, &[u8])> = owned_files
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        let (guard, workspace) = build_temp_workspace("error-order", &file_refs);
        fs::create_dir_all(guard.0.join("web")).unwrap();
        fs::write(guard.0.join("web/$web$"), b"placeholder").unwrap();

        // Force 4 workers and confirm the two placeholder assets land in
        // distinct chunks, so chunk-order error precedence is what the
        // assertion below actually exercises, on any host CPU count.
        let files = workspace.list_package_assets("app").unwrap();
        let worker_count = scan_worker_count(files.len(), 4);
        assert!(worker_count >= 2, "test must exercise the parallel path");
        let chunk_size = files.len().div_ceil(worker_count);
        let chunk_of =
            |asset: &str| files.iter().position(|(name, _)| name == asset).unwrap() / chunk_size;
        assert_ne!(
            chunk_of("app|lib/$lib$"),
            chunk_of("app|web/$web$"),
            "placeholder assets must be in distinct chunks"
        );

        let packages = BTreeSet::from(["app".to_owned()]);
        let seq_err = scan_packages_sequential(&workspace, &packages).unwrap_err();
        let par_err = scan_packages_with_parallelism(
            &workspace,
            &packages,
            4,
            &PhysicalScan::new(&workspace, None),
            None,
        )
        .unwrap_err();

        assert!(
            par_err.to_string().contains("app|lib/$lib$"),
            "unexpected error message: {par_err}"
        );
        assert_eq!(par_err.to_string(), seq_err.to_string());
    }

    #[test]
    #[ignore = "performance measurement; run release with --ignored --nocapture"]
    fn scan_packages_benchmark() {
        let owned_files: Vec<(String, Vec<u8>)> = (0..2048)
            .map(|index| {
                (
                    format!("dir_{:02}/model_{index:04}.dart", index % 32),
                    format!(
                        "// Generated fixture {index}\nclass Model{index} {{ final int value = {index}; }}\n{}",
                        "a".repeat(1024)
                    )
                    .into_bytes(),
                )
            })
            .collect();
        let file_refs: Vec<(&str, &[u8])> = owned_files
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect();
        let (_guard, workspace) = build_temp_workspace("bench-2048", &file_refs);
        let packages = BTreeSet::from(["app".to_owned()]);

        // Report the mode actually measured: on a single-CPU host the
        // production entry point selects the sequential path.
        let file_count = workspace.list_package_assets("app").unwrap().len();
        let parallelism = scan_parallelism();
        let worker_count = scan_worker_count(file_count, parallelism);
        let mode = if worker_count <= 1 {
            "sequential (host parallelism selects 1 worker)"
        } else {
            "parallel"
        };

        // Warm up both paths so neither benefits from cold filesystem caches,
        // then alternate the measurement order across repetitions.
        let seq_snapshot = scan_packages_sequential(&workspace, &packages).unwrap();
        let par_snapshot = scan_packages(&workspace, &packages).unwrap();
        assert_eq!(par_snapshot, seq_snapshot);
        let mut seq_times = Vec::new();
        let mut par_times = Vec::new();
        for rep in 0..3 {
            let measure_seq = || {
                let start = Instant::now();
                black_box(scan_packages_sequential(&workspace, &packages)).unwrap();
                start.elapsed()
            };
            let measure_par = || {
                let start = Instant::now();
                black_box(scan_packages(&workspace, &packages)).unwrap();
                start.elapsed()
            };
            if rep % 2 == 0 {
                seq_times.push(measure_seq());
                par_times.push(measure_par());
            } else {
                par_times.push(measure_par());
                seq_times.push(measure_seq());
            }
        }
        seq_times.sort();
        par_times.sort();
        println!(
            "scan_packages_benchmark ({file_count} files, workers={worker_count}, mode={mode}): \
             sequential_median={:?}, {mode}_median={:?}",
            seq_times[1], par_times[1]
        );
    }

    #[test]
    fn asset_digests_exclude_outputs_globs_placeholders_and_missing() {
        let entry = |digest: &str| AssetSnapshot {
            stamp: None,
            exists: true,
            digest: digest.to_owned(),
            size: 1,
        };
        let snapshot = Snapshot::from([
            ("pkg|lib/a.dart".to_owned(), entry("b3-aaaa")),
            ("pkg|lib/out.g.dart".to_owned(), entry("b3-bbbb")),
            (
                glob_asset_key(&crate::protocol::GlobRead {
                    package: "pkg".to_owned(),
                    pattern: "lib/**".to_owned(),
                }),
                entry("b3-cccc"),
            ),
            ("pkg|lib/$lib$".to_owned(), entry("b3-dddd")),
            (
                "pkg|lib/gone.dart".to_owned(),
                AssetSnapshot {
                    stamp: None,
                    exists: false,
                    digest: "b3-eeee".to_owned(),
                    size: 0,
                },
            ),
        ]);
        let declared = BTreeSet::from(["pkg|lib/out.g.dart".to_owned()]);
        let digests = asset_digests(&snapshot, &declared);
        assert_eq!(
            digests,
            BTreeMap::from([("pkg|lib/a.dart".to_owned(), "aaaa".to_owned())])
        );
    }
}
