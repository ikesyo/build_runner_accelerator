use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const OVERLAY_BLOB_WRITE_BUFFER_BYTES: usize = 64 * 1024;

static NEXT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct OverlayBlobEntry {
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct OverlayBlobMetadata {
    pub path: Option<PathBuf>,
    pub length: u64,
    pub index: BTreeMap<String, OverlayBlobEntry>,
}

/// Explicit empty-put overlay blob descriptor with no file on disk.
/// Distinct from `null` (which selects single-worker in-memory outputs on the
/// pool path).
pub(super) fn empty_overlay_blob_metadata() -> OverlayBlobMetadata {
    OverlayBlobMetadata::default()
}

/// Immutable reset payload owned until every reset RPC has joined, including
/// errors. A fresh exclusive path is used for each reset and never reused.
pub(super) struct OverlayBlob {
    path: PathBuf,
    pub metadata: OverlayBlobMetadata,
}
impl OverlayBlob {
    /// Writes available updated source/cache values in asset-ID order. IDs
    /// absent from the current overlay have no index entry, while deletions
    /// carry no bytes. The descriptor is returned only after flush and close;
    /// any write error drops the partial file before a reset can be published.
    /// Drop cleanup is best effort, so abrupt process exit can leave an ignored
    /// orphan; the blob is ephemeral and is not fsynced or reused.
    #[cfg(test)]
    pub fn create(
        root: &Path,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        updated: &std::collections::BTreeSet<String>,
    ) -> io::Result<Self> {
        Self::create_sorted(root, overlay, updated.iter().map(String::as_str))
    }

    /// Streaming variant of [`Self::create`] accepting any strictly ascending,
    /// deduplicated iterator of asset IDs without allocating a temporary set.
    pub fn create_sorted<'a>(
        root: &Path,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        updated: impl IntoIterator<Item = &'a str>,
    ) -> io::Result<Self> {
        Self::create_with(
            root,
            overlay,
            updated,
            |writer, bytes| writer.write_all(bytes),
            |writer| writer.flush(),
        )
    }

    /// Allows injected write/flush failures while preserving partial-file cleanup.
    fn create_with<'a>(
        root: &Path,
        overlay: &BTreeMap<String, Arc<[u8]>>,
        updated: impl IntoIterator<Item = &'a str>,
        mut write: impl FnMut(&mut BufWriter<fs::File>, &[u8]) -> io::Result<()>,
        mut flush: impl FnMut(&mut BufWriter<fs::File>) -> io::Result<()>,
    ) -> io::Result<Self> {
        let dir = root.join(".dart_tool/build_runner_accelerator/overlay-blobs");
        fs::create_dir_all(&dir)?;
        let (path, file) = loop {
            let path = dir.join(format!(
                "{}-{}.blob",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => break (path, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let mut blob = Self {
            path,
            metadata: OverlayBlobMetadata::default(),
        };
        let mut writer = BufWriter::with_capacity(OVERLAY_BLOB_WRITE_BUFFER_BYTES, file);
        let result: io::Result<OverlayBlobMetadata> = (|| {
            let mut index = BTreeMap::new();
            let mut length = 0u64;
            let mut prev: Option<&str> = None;
            for asset in updated {
                debug_assert!(
                    prev.is_none_or(|p| p < asset),
                    "overlay blob updated keys must be strictly ascending and unique"
                );
                prev = Some(asset);
                if let Some(bytes) = overlay.get(asset) {
                    write(&mut writer, bytes)?;
                    let entry_len = bytes.len() as u64;
                    index.insert(
                        asset.to_owned(),
                        OverlayBlobEntry {
                            offset: length,
                            length: entry_len,
                        },
                    );
                    length = length
                        .checked_add(entry_len)
                        .ok_or_else(|| io::Error::other("overlay blob length overflow"))?;
                }
            }
            flush(&mut writer)?;
            Ok(OverlayBlobMetadata {
                path: Some(blob.path.clone()),
                length,
                index,
            })
        })();
        // Close before propagating errors and unlinking the partial blob,
        // including on platforms that cannot unlink an open file.
        drop(writer);
        blob.metadata = result?;
        Ok(blob)
    }
}
impl Drop for OverlayBlob {
    /// Removes this reset's file after the caller has joined its reset RPCs.
    /// Cleanup failure is ignored because the blob is not persistent build state.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    fn root() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "bra-blob-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }
    #[test]
    fn snapshot_update_delete_recreate_and_empty() {
        let root = root();
        let a = "app|lib/a.dart".to_string();
        let b = "app|lib/b.part".to_string();
        let updated = BTreeSet::from([a.clone(), b.clone()]);
        let mut overlay = BTreeMap::from([
            (a.clone(), Arc::<[u8]>::from([1, 2])),
            (b.clone(), Arc::from([3])),
        ]);
        let first = OverlayBlob::create(&root, &overlay, &updated).unwrap();
        assert_eq!(fs::read(&first.path).unwrap(), [1, 2, 3]);
        assert_eq!(first.metadata.index[&b].offset, 2);
        overlay.remove(&a);
        let second = OverlayBlob::create(&root, &overlay, &updated).unwrap();
        assert!(!second.metadata.index.contains_key(&a));
        assert_eq!(fs::read(&first.path).unwrap(), [1, 2, 3]); // immutable
        overlay.insert(a.clone(), Arc::from([9]));
        let third = OverlayBlob::create(&root, &overlay, &updated).unwrap();
        assert_eq!(fs::read(&third.path).unwrap(), [9, 3]);
        let empty = OverlayBlob::create(&root, &overlay, &BTreeSet::new()).unwrap();
        assert_eq!(empty.metadata.length, 0);
        let paths = [
            first.path.clone(),
            second.path.clone(),
            third.path.clone(),
            empty.path.clone(),
        ];
        drop((first, second, third, empty));
        assert!(paths.iter().all(|p| !p.exists()));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn incomplete_write_cleans_up_and_recovers() {
        let root = root();
        let overlay = BTreeMap::from([("app|a".into(), Arc::<[u8]>::from([1, 2, 3]))]);
        let updated: BTreeSet<String> = overlay.keys().cloned().collect();
        let failed = OverlayBlob::create_with(
            &root,
            &overlay,
            updated.iter().map(String::as_str),
            |writer, bytes| {
                writer.write_all(&bytes[..1])?;
                Err(io::Error::other("injected write failure"))
            },
            |writer| writer.flush(),
        );
        assert!(failed.is_err());
        assert_eq!(
            fs::read_dir(root.join(".dart_tool/build_runner_accelerator/overlay-blobs"))
                .unwrap()
                .count(),
            0
        );
        let recovered = OverlayBlob::create(&root, &overlay, &updated).unwrap();
        assert_eq!(fs::read(&recovered.path).unwrap(), [1, 2, 3]);
        drop(recovered);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn flush_failure_propagates_and_cleans_up() {
        let root = root();
        let overlay = BTreeMap::from([("app|a".into(), Arc::<[u8]>::from([1, 2, 3]))]);
        let updated: BTreeSet<String> = overlay.keys().cloned().collect();
        let failed = OverlayBlob::create_with(
            &root,
            &overlay,
            updated.iter().map(String::as_str),
            |writer, bytes| writer.write_all(bytes),
            |_writer| Err(io::Error::other("injected flush failure")),
        );
        let err = failed.err().expect("flush error must propagate");
        assert!(err.to_string().contains("injected flush failure"));
        assert_eq!(
            fs::read_dir(root.join(".dart_tool/build_runner_accelerator/overlay-blobs"))
                .unwrap()
                .count(),
            0
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn create_sorted_matches_create_with_missing_and_empty_entries() {
        let root = root();
        let overlay = BTreeMap::from([
            ("app|lib/a.dart".into(), Arc::<[u8]>::from([1, 2])),
            ("app|lib/b.dart".into(), Arc::<[u8]>::from([])),
            ("app|lib/d.dart".into(), Arc::<[u8]>::from([7, 8, 9])),
        ]);
        let keys = [
            "app|lib/a.dart",
            "app|lib/b.dart",
            "app|lib/c_missing.dart",
            "app|lib/d.dart",
        ];
        let set: BTreeSet<String> = keys.iter().map(|s| (*s).to_owned()).collect();
        let from_set = OverlayBlob::create(&root, &overlay, &set).unwrap();
        let from_iter = OverlayBlob::create_sorted(&root, &overlay, keys).unwrap();
        assert_eq!(from_set.metadata.length, from_iter.metadata.length);
        assert_eq!(from_set.metadata.index, from_iter.metadata.index);
        assert_eq!(
            fs::read(&from_set.path).unwrap(),
            fs::read(&from_iter.path).unwrap()
        );
        drop((from_set, from_iter));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn directory_failure_never_publishes() {
        let root = root();
        fs::write(root.join(".dart_tool"), b"blocked").unwrap();
        assert!(OverlayBlob::create(&root, &BTreeMap::new(), &BTreeSet::new()).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
