use super::{AssetSnapshot, Snapshot, Workspace};
use std::{fs, io, path::Path};

#[cfg(unix)]
use crate::file_stamp::{Stamp, is_settled, metadata_stamp, reusable_devices, stamp};

/// Mount policy resolved once per build and shared across initial, dirty, and
/// committed scans without repeating mount-table parsing or root canonicalization.
#[derive(Clone)]
pub(crate) struct ScanPolicy {
    #[cfg(unix)]
    devices: Option<std::sync::Arc<std::collections::BTreeSet<u64>>>,
}

impl ScanPolicy {
    pub(crate) fn new(workspace: &Workspace) -> Self {
        #[cfg(not(unix))]
        let _ = workspace;
        Self {
            #[cfg(unix)]
            devices: reusable_devices(
                std::iter::once(workspace.root.as_path()).chain(
                    workspace
                        .packages()
                        .map(|(_, root)| root)
                        .filter(|root| *root != workspace.root),
                ),
            )
            .map(std::sync::Arc::new),
        }
    }
}

/// One policy and time boundary for every reader in a scan.
pub(crate) struct PhysicalScan<'a> {
    recorded: Option<&'a Snapshot>,
    #[cfg(unix)]
    devices: Option<std::sync::Arc<std::collections::BTreeSet<u64>>>,
    #[cfg(unix)]
    now: std::time::SystemTime,
}

impl<'a> PhysicalScan<'a> {
    pub(crate) fn new(workspace: &Workspace, recorded: Option<&'a Snapshot>) -> Self {
        Self::with_policy(&ScanPolicy::new(workspace), recorded)
    }

    pub(crate) fn with_policy(policy: &ScanPolicy, recorded: Option<&'a Snapshot>) -> Self {
        Self {
            recorded,
            #[cfg(unix)]
            devices: policy.devices.clone(),
            #[cfg(unix)]
            now: std::time::SystemTime::now(),
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn settled(workspace: &Workspace, recorded: Option<&'a Snapshot>) -> Self {
        Self {
            recorded,
            devices: Some(std::sync::Arc::new(
                [stamp(&workspace.root).unwrap()[0]].into(),
            )),
            now: crate::file_stamp::settled_test_time(),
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
            && readable(path, buffer)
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

// Credentials can change between builds without changing the file stamp.
// Only a positive check allows reuse. Otherwise open supplies the real error.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn readable(path: &Path, buffer: &mut [u8]) -> bool {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let check = |name: &CStr| {
        // SAFETY: name is NUL-terminated and lives through the call.
        unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), libc::R_OK, libc::AT_EACCESS) == 0 }
    };
    // Borrow the idle hashing buffer for the NUL-terminated path.
    let bytes = path.as_os_str().as_bytes();
    let Some(space) = buffer.get_mut(..=bytes.len()) else {
        return CString::new(bytes).is_ok_and(|name| check(&name));
    };
    space[..bytes.len()].copy_from_slice(bytes);
    space[bytes.len()] = 0;
    CStr::from_bytes_with_nul(space).is_ok_and(check)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn readable(_path: &Path, _buffer: &mut [u8]) -> bool {
    false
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::{digest::digest_bytes, file_stamp::expected_stamp, test_support::TempDir};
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
        let expected = expected_stamp(&path)?;
        assert_eq!(entry.stamp, expected);
        assert_eq!(entry.digest, digest_bytes(b"abc"));
        // A sentinel makes a rehash observable even though the bytes match.
        entry.digest = "recorded".into();
        entry.stamp = Some(value);
        let recorded = Snapshot::from([(asset.into(), entry)]);
        let mut scan = PhysicalScan::settled(&workspace, Some(&recorded));
        if expected.is_some() {
            assert_eq!(read(&scan)?.digest, "recorded");
        } else {
            assert_eq!(read(&scan)?.digest, digest_bytes(b"abc"));
        }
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
            assert_eq!(actual.stamp, expected);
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
    fn matching_stamp_cannot_hide_read_permission_denied() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, workspace) = TempDir::workspace("stamp-access", "app")?;
        let asset = "app|lib/a";
        let path = workspace.path_for_asset(asset)?;
        fs::write(&path, "old")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
        match fs::File::open(&path) {
            Ok(_) => return Ok(()), // Privileged readers may bypass mode bits.
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
        }
        // Model evidence recorded by another user with access to this file.
        let value = stamp(&path)?;
        let recorded = Snapshot::from([(
            asset.into(),
            AssetSnapshot {
                exists: true,
                size: value[3],
                digest: "recorded".into(),
                stamp: Some(value),
            },
        )]);
        let scan = PhysicalScan::settled(&workspace, Some(&recorded));
        assert_eq!(scan.candidate(&path)?, expected_stamp(&path)?);
        let error = scan.read(asset, &path, &mut [0; 4096]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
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
        let before = stamp(&path)?;
        let expected = expected_stamp(&path)?;
        assert_eq!(initial.stamp, expected);
        let recorded = Snapshot::from([(asset.into(), initial)]);
        fs::write(&path, "new")?;
        let file = fs::File::options().write(true).open(&path)?;
        // Restoring mtime updates ctime. Retry until a distinct tick is visible.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            file.set_modified(mtime)?;
            if expected.is_none() || stamp(&path)?[6..] != before[6..] {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "ctime did not advance"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(path.metadata()?.modified()?, mtime);
        let scan = PhysicalScan::settled(&workspace, Some(&recorded));
        let updated = scan.read(asset, &path, &mut [0; 64])?;
        assert_eq!(updated.digest, digest_bytes(b"new"));
        assert_ne!(updated.stamp, Some(before));

        // Hold the old inode open so recreation must allocate a different one.
        fs::remove_file(&path)?;
        fs::write(&path, "end")?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(mtime)?;
        let scan = PhysicalScan::settled(&workspace, Some(&recorded));
        let recreated = scan.read(asset, &path, &mut [0; 64])?;
        assert_eq!(recreated.digest, digest_bytes(b"end"));
        assert_ne!(recreated.stamp, Some(before));
        Ok(())
    }
}
