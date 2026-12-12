use super::{AssetSnapshot, Snapshot, Workspace};
use std::{fs, io, path::Path};

#[cfg(unix)]
use crate::file_stamp::{Stamp, is_settled, metadata_stamp, reusable_devices, stamp};

/// One policy and time boundary for every reader in a scan. Only the
/// initial scan receives recorded digests.
pub(crate) struct PhysicalScan<'a> {
    recorded: Option<&'a Snapshot>,
    #[cfg(unix)]
    devices: Option<std::collections::BTreeSet<u64>>,
    #[cfg(unix)]
    now: std::time::SystemTime,
}

impl<'a> PhysicalScan<'a> {
    pub(crate) fn new(workspace: &Workspace, recorded: Option<&'a Snapshot>) -> Self {
        #[cfg(not(unix))]
        let _ = workspace;
        Self {
            recorded,
            #[cfg(unix)]
            devices: reusable_devices(&workspace.root),
            #[cfg(unix)]
            now: std::time::SystemTime::now(),
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn settled(workspace: &Workspace, recorded: Option<&'a Snapshot>) -> Self {
        Self {
            recorded,
            devices: Some([stamp(&workspace.root).unwrap()[0]].into()),
            now: std::time::SystemTime::now()
                + crate::file_stamp::STAMP_SETTLE
                + std::time::Duration::from_secs(1),
        }
    }

    #[cfg(unix)]
    fn candidate(&self, path: &Path) -> io::Result<Option<Stamp>> {
        let Some(devices) = &self.devices else {
            return Ok(None);
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => m,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(error),
            // Unverifiable paths (including symlinks) require a real read.
            _ => return Ok(None),
        };
        let value = metadata_stamp(&metadata);
        Ok((devices.contains(&value[0]) && is_settled(&value, self.now)).then_some(value))
    }

    pub(crate) fn read(
        &self,
        asset: &str,
        path: &Path,
        buffer: &mut [u8],
    ) -> io::Result<AssetSnapshot> {
        #[cfg(unix)]
        let before = self.candidate(path)?;
        #[cfg(not(unix))]
        let before: Option<[u64; 8]> = None;
        if let Some(value) = before
            && let Some(entry) = self.recorded.and_then(|entries| entries.get(asset))
            && entry.exists
            && entry.size == value[3]
            && entry.stamp == before
        {
            return Ok(entry.clone());
        }
        // Stream through the hasher with a caller-owned buffer: parallel workers
        // must not each hold a whole asset in memory, and the buffer is reused
        // across files. The streamed BLAKE3 digest and the counted size are
        // identical to hashing `std::fs::read` bytes with `digest_bytes` (same
        // `b3-` prefixed hex form).
        use std::io::Read as _;
        let mut file = std::fs::File::open(path)?;
        let mut hasher = blake3::Hasher::new();
        let mut size: u64 = 0;
        loop {
            // `std::fs::read` retries interrupted reads internally; match that
            // behavior so a transient signal cannot fail the scan.
            let read = match file.read(buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            size += read as u64;
        }

        #[cfg(unix)]
        let evidence = before.filter(|value| matches_read(value, path, &file, size));
        #[cfg(not(unix))]
        let evidence = None;
        Ok(AssetSnapshot {
            stamp: evidence,
            exists: true,
            digest: format!("b3-{}", hasher.finalize().to_hex()),
            size,
        })
    }
}

// The path could have been replaced and restored around open. Bind the
// digest to the descriptor as well as both path observations.
#[cfg(unix)]
fn matches_read(before: &Stamp, path: &Path, file: &fs::File, size: u64) -> bool {
    size == before[3]
        && file
            .metadata()
            .is_ok_and(|m| m.is_file() && metadata_stamp(&m) == *before)
        && stamp(path).is_ok_and(|after| after == *before)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{digest::digest_bytes, test_support::TempDir};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn evidence_requires_matching_descriptor_path_and_byte_count() -> io::Result<()> {
        let dir = TempDir::new("stamp-fd");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, "aaa")?;
        fs::write(&b, "bbb")?;
        let before = stamp(&a)?;
        let file = fs::File::open(&a)?;
        assert!(matches_read(&before, &a, &file, 3));
        assert!(!matches_read(&before, &a, &fs::File::open(&b)?, 3));
        assert!(!matches_read(&before, &b, &file, 3));
        assert!(!matches_read(&before, &a, &file, 2));
        Ok(())
    }

    #[test]
    fn reuse_requires_matching_settled_regular_file_on_allowed_device() -> io::Result<()> {
        let (_dir, workspace) = TempDir::workspace("stamp-policy", "app")?;
        let asset = "app|lib/a";
        let path = workspace.path_for_asset(asset)?;
        fs::write(&path, "abc")?;
        let read = |scan: &PhysicalScan<'_>| scan.read(asset, &path, &mut [0; 64]);
        let mut entry = read(&PhysicalScan::settled(&workspace, None))?;
        let value = stamp(&path)?;
        assert_eq!(entry.stamp, Some(value));
        assert_eq!(entry.digest, digest_bytes(b"abc"));
        // A sentinel makes a rehash observable even though the bytes match.
        entry.digest = "recorded".into();
        let recorded = Snapshot::from([(asset.into(), entry)]);
        let mut scan = PhysicalScan::settled(&workspace, Some(&recorded));
        assert_eq!(read(&scan)?.digest, "recorded");
        scan.now = UNIX_EPOCH + Duration::new(value[6], value[7] as u32);
        let recent = read(&scan)?;
        assert_eq!(recent.digest, digest_bytes(b"abc"));
        assert_eq!(recent.stamp, None);
        let mut denied = PhysicalScan::settled(&workspace, Some(&recorded));
        denied.devices = Some(Default::default());
        let result = read(&denied)?;
        assert_eq!(result.digest, digest_bytes(b"abc"));
        assert_eq!(result.stamp, None);
        for case in ["size", "stamp", "missing", "absent"] {
            let mut invalid = recorded.clone();
            let entry = invalid.get_mut(asset).unwrap();
            match case {
                "size" => entry.size += 1,
                "stamp" => entry.stamp.as_mut().unwrap()[1] ^= 1,
                "missing" => entry.exists = false,
                _ => entry.stamp = None,
            }
            let actual = read(&PhysicalScan::settled(&workspace, Some(&invalid)))?;
            assert_eq!(actual.digest, digest_bytes(b"abc"), "{case}");
            assert_eq!(actual.stamp, Some(value));
        }
        let link = workspace.root.join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        let actual =
            PhysicalScan::settled(&workspace, Some(&recorded)).read(asset, &link, &mut [0; 64])?;
        assert_eq!(actual.digest, digest_bytes(b"abc"));
        assert_eq!(actual.stamp, None);
        Ok(())
    }

    #[test]
    fn restored_mtime_and_recreated_file_require_rehash() -> io::Result<()> {
        let (_dir, workspace) = TempDir::workspace("stamp-rewrite", "app")?;
        let asset = "app|lib/a";
        let path = workspace.path_for_asset(asset)?;
        fs::write(&path, "old")?;
        let mtime = path.metadata()?.modified()?;
        let initial = PhysicalScan::settled(&workspace, None).read(asset, &path, &mut [0; 64])?;
        assert!(initial.stamp.is_some());
        let mut recorded = Snapshot::from([(asset.into(), initial)]);
        // Cross a filesystem timestamp tick, without waiting for settlement.
        std::thread::sleep(Duration::from_millis(20));
        for bytes in [b"new", b"end"] {
            let _old_inode = if bytes == b"end" {
                let old = fs::File::open(&path)?;
                fs::remove_file(&path)?;
                Some(old)
            } else {
                None
            };
            fs::write(&path, bytes)?;
            fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(mtime)?;
            let scan = PhysicalScan::settled(&workspace, Some(&recorded));
            let actual = scan.read(asset, &path, &mut [0; 64])?;
            assert_eq!(actual.digest, digest_bytes(bytes));
            assert_ne!(actual.stamp, recorded[asset].stamp);
            recorded.insert(asset.into(), actual);
        }
        Ok(())
    }
}
