//! Strong local filesystem change stamps for disposable validation caches.
#![cfg(unix)]
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::PathBuf};
use std::{fs, io, path::Path};

pub(crate) type Stamp = [u64; 8];

/// Read a change stamp without following symlinks.
pub(crate) fn stamp(path: &Path) -> io::Result<Stamp> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_file() && !m.is_dir() {
        return Err(io::Error::other("unsupported link in validation snapshot"));
    }
    Ok(metadata_stamp(&m))
}

pub(crate) fn metadata_stamp(m: &fs::Metadata) -> Stamp {
    [
        m.dev(),
        m.ino(),
        u64::from(m.mode()),
        m.size(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
        m.ctime() as u64,
        m.ctime_nsec() as u64,
    ]
}

/// Resolve the mount policy once per scan, without per-file statfs calls.
/// Missing or inaccessible roots cannot supply evidence for other paths.
pub(crate) fn reusable_devices<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
) -> Option<BTreeSet<u64>> {
    let _wall = crate::wall::Span::new("filesystem_policy");
    #[cfg(target_os = "linux")]
    {
        let mounts = fs::read_to_string("/proc/self/mountinfo").ok()?;
        local_devices(&mounts, roots.into_iter().filter_map(observed_root))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = roots;
        None
    }
}

#[cfg(target_os = "linux")]
fn observed_root(root: &Path) -> Option<(PathBuf, u64)> {
    let path = fs::canonicalize(root).ok()?;
    let device = stamp(&path).ok()?[0];
    Some((path, device))
}

#[cfg(target_os = "linux")]
fn mountpoint(field: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    if !field.starts_with('/') {
        return None;
    }
    let mut bytes = field.bytes();
    let mut decoded = Vec::with_capacity(field.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'\\' {
            match [bytes.next()?, bytes.next()?, bytes.next()?] {
                [b'0', b'4', b'0'] => b' ',
                [b'0', b'1', b'1'] => b'\t',
                [b'0', b'1', b'2'] => b'\n',
                [b'1', b'3', b'4'] => b'\\',
                _ => return None,
            }
        } else {
            byte
        });
    }
    Some(std::ffi::OsString::from_vec(decoded).into())
}

#[cfg(target_os = "linux")]
fn parse_mount(line: &str) -> Option<(PathBuf, &str, u64)> {
    let (fields, filesystem) = line.split_once(" - ")?;
    let mut fields = fields.split_ascii_whitespace();
    fields.next()?.parse::<u64>().ok()?; // mount ID
    fields.next()?.parse::<u64>().ok()?; // parent ID
    let (major, minor) = fields.next()?.split_once(':')?;
    let device = libc::makedev(major.parse().ok()?, minor.parse().ok()?);
    if !fields.next()?.starts_with('/') {
        return None;
    }
    let point = mountpoint(fields.next()?)?;
    fields.next()?; // mount options, possibly followed by optional fields
    let mut filesystem = filesystem.split_ascii_whitespace();
    let kind = filesystem.next()?;
    filesystem.next()?; // source
    filesystem.next()?; // superblock options
    Some((point, kind, device))
}

#[cfg(target_os = "linux")]
pub(crate) fn local_devices(
    mounts: &str,
    roots: impl IntoIterator<Item = (PathBuf, u64)>,
) -> Option<BTreeSet<u64>> {
    let mut by_point = BTreeMap::new();
    let mut allowed = BTreeSet::new();
    let mut denied = BTreeSet::new();
    for line in mounts.lines() {
        let (point, kind, device) = parse_mount(line)?;
        // Overlay backing layers must follow the documented local contract.
        if matches!(
            kind,
            "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "tmpfs" | "overlay"
        ) {
            allowed.insert(device);
        } else {
            denied.insert(device);
        }
        // Later entries cover earlier mounts at the same location.
        by_point.insert(point, device);
    }

    let mut has_local_root = false;
    for (root, observed) in roots {
        // Ancestors give longest component-prefix order, including the root itself.
        let Some(mounted) = root.ancestors().find_map(|point| by_point.get(point)) else {
            continue;
        };
        // A covered child mount can still win the prefix search. Its device
        // is already denied, so never extend that denial to a different st_dev.
        if denied.contains(mounted) || denied.contains(&observed) {
            continue;
        }
        // Btrfs subvolumes inherit the mount type but can report a distinct
        // st_dev. Keep other local mounts for dependencies outside the roots.
        has_local_root = true;
        allowed.insert(observed);
    }
    allowed.retain(|device| !denied.contains(device));
    has_local_root.then_some(allowed)
}

/// Keep recently written files out of the reuse window, including coarse ticks.
pub(crate) const STAMP_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Require old timestamps and sub-second change-time evidence. Whole-second
/// ctime cannot establish adequate precision and always falls back to hashing.
/// Future, invalid or unrepresentable timestamps also fail closed.
pub(crate) fn is_settled(stamp: &Stamp, now: std::time::SystemTime) -> bool {
    use std::time::{Duration, UNIX_EPOCH};
    let old = |seconds, nanos| {
        if nanos >= 1_000_000_000 {
            return false;
        }
        UNIX_EPOCH
            .checked_add(Duration::new(seconds, nanos as u32))
            .and_then(|time| now.duration_since(time).ok())
            .is_some_and(|age| age > STAMP_SETTLE)
    };
    stamp[7] != 0 && old(stamp[4], stamp[5]) && old(stamp[6], stamp[7])
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn settled_test_time() -> std::time::SystemTime {
    std::time::SystemTime::now() + STAMP_SETTLE + std::time::Duration::from_secs(1)
}

/// Check the fixture independently of the scan. Whole-second ctime cannot mint evidence.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn expected_stamp(path: &Path) -> io::Result<Option<Stamp>> {
    let value = stamp(path)?;
    Ok(is_settled(&value, settled_test_time()).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_policy_rejects_remote_unknown_ambiguous_and_malformed_entries() {
        let mounts = "1 0 0:1 / /tmp rw - tmpfs tmpfs rw\n2 0 0:2 / /net rw - nfs4 server:/export rw\n3 0 0:3 / /overlay rw - overlay overlay rw\n4 0 0:4 / /fuse rw - fuse.sshfs remote rw\n5 0 0:5 / /disk rw - ext4 /dev/disk rw\n6 0 0:5 / /ambiguous rw - nfs server rw\n7 0 0:6 / /xfs rw - xfs /dev/x rw\n8 0 0:7 / /btrfs rw - btrfs /dev/b rw\n9 0 0:8 / /unknown rw - unknown disk rw\n10 0 0:9 / /cifs rw - cifs server rw\n";
        let roots = [
            "/tmp",
            "/net",
            "/overlay",
            "/fuse",
            "/disk",
            "/ambiguous",
            "/xfs",
            "/btrfs",
            "/unknown",
            "/cifs",
        ]
        .into_iter()
        .zip([1, 2, 3, 4, 5, 5, 6, 7, 8, 9])
        .map(|(path, minor)| (PathBuf::from(path), libc::makedev(0, minor)));
        let devices = local_devices(mounts, roots).unwrap();
        assert_eq!(
            devices,
            [1, 3, 6, 7]
                .into_iter()
                .map(|minor| libc::makedev(0, minor))
                .collect()
        );
        for bad in [
            "malformed",
            "1 0 invalid / / rw - ext4 disk rw",
            "1 0 0:1 / relative rw - ext4 disk rw",
            r"1 0 0:1 / /bad\04 rw - ext4 disk rw",
            r"1 0 0:1 / /bad\999 rw - ext4 disk rw",
            "1 0 0:1 / / rw - ext4",
        ] {
            let table = format!("{mounts}{bad}");
            assert!(
                local_devices(&table, [(PathBuf::from("/tmp"), 1)]).is_none(),
                "{bad}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn subvolume_devices_follow_the_visible_mount_and_component_boundaries() {
        let mounts = r"1 0 0:1 / / rw - nfs4 host:/ rw
2 1 0:42 / /home/hatch rw - overlay overlay rw
3 2 0:72 /subvol /home/hatch rw shared:9 - btrfs /dev/disk rw
4 3 0:80 / /home/hatch/net rw - nfs host:/ rw
5 3 0:81 / /home/hatch/fuse rw - fuse.sshfs remote rw
6 3 0:82 / /home/hatch/covered rw - ext4 disk rw
7 6 0:83 / /home/hatch/covered rw - nfs host:/ rw
8 1 0:84 / /package\040cache rw - tmpfs tmpfs rw
";
        let roots = [
            ("/home/hatch", 96),
            ("/home/hatch/another/subvolume", 97),
            ("/home/hatch2", 98),
            ("/home/hatch/net/pkg", 99),
            ("/home/hatch/fuse/pkg", 100),
            ("/home/hatch/covered/pkg", 101),
            ("/package cache/pkg", 102),
        ]
        .map(|(path, dev)| (PathBuf::from(path), dev));
        assert_eq!(
            local_devices(mounts, roots),
            Some([42, 72, 82, 84, 96, 97, 102].into())
        );
        assert!(local_devices(mounts, [(PathBuf::from("/home/hatch/net"), 80)]).is_none());
        // Reversing the stack must change the decision even at an exact match.
        let covered = format!("{mounts}9 3 0:85 / /home/hatch rw - nfs host:/ rw");
        assert!(local_devices(&covered, [(PathBuf::from("/home/hatch"), 96)]).is_none());
        assert_eq!(
            mountpoint(r"/space\040tab\011line\012slash\134040").unwrap(),
            Path::new("/space tab\tline\nslash\\040")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn covered_remote_child_does_not_reject_workspace_subvolume() {
        let mounts = "1 0 0:42 / /work rw - overlay overlay rw
2 1 0:80 / /work/pkg rw - nfs host:/ rw
3 1 0:72 /subvol /work rw - btrfs disk rw";
        let roots = [
            ("/work".into(), 96),
            ("/work/pkg".into(), 96),
            ("/work/pkg/other".into(), 97),
            ("/work/other".into(), 80),
        ];
        assert_eq!(local_devices(mounts, roots), Some([42, 72, 96].into()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn roots_are_canonicalized_and_missing_roots_are_skipped_individually() -> io::Result<()> {
        let temp = crate::test_support::TempDir::new("stamp-roots");
        let target = temp.path().join("target");
        let alias = temp.path().join("alias");
        let missing = temp.path().join("missing");
        fs::create_dir(&target)?;
        std::os::unix::fs::symlink(&target, &alias)?;
        let (resolved, dev) = observed_root(&alias).unwrap();
        assert_eq!(resolved, fs::canonicalize(&target)?);
        assert_eq!(dev, stamp(&target)?[0]);
        let table = "1 0 0:1 / / rw - btrfs disk rw";
        let roots = [missing.as_path(), alias.as_path()]
            .into_iter()
            .filter_map(observed_root);
        assert_eq!(local_devices(table, roots), Some([1, dev].into()));
        assert!(reusable_devices([missing.as_path()]).is_none());
        Ok(())
    }

    #[test]
    fn settled_stamps_reject_recent_future_invalid_and_whole_second_times() {
        let now = UNIX_EPOCH + Duration::new(100, 100_000_000);
        let mut stamp = [0, 0, 0, 0, 97, 100_000_000, 97, 100_000_000];
        assert!(is_settled(&stamp, now));
        stamp[6] = 98; // Exactly the margin is still unsettled.
        assert!(!is_settled(&stamp, now));
        stamp[6] = 101;
        assert!(!is_settled(&stamp, now));
        stamp[6] = 97;
        stamp[4] = 99;
        assert!(!is_settled(&stamp, now));
        stamp[4] = 97;
        stamp[7] = 0; // Coarse whole-second ctime: never reuse.
        assert!(!is_settled(&stamp, now));
        stamp[7] = 1_000_000_000;
        assert!(!is_settled(&stamp, now));
        stamp[7] = 100_000_000;
        stamp[6] = u64::MAX;
        assert!(!is_settled(&stamp, now));
    }
}
