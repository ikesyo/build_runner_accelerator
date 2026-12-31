//! Strong local filesystem change stamps for disposable validation caches.
#![cfg(unix)]
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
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
    #[cfg(target_os = "macos")]
    {
        let mounts = macos_mounts()?;
        macos_local_devices(
            &mounts,
            roots.into_iter().filter_map(observed_macos_root),
            probe_macos_mount,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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

#[cfg(any(target_os = "macos", test))]
const MACOS_MNT_LOCAL: u32 = 0x0000_1000;

#[cfg(target_os = "macos")]
const _: () = assert!(MACOS_MNT_LOCAL == libc::MNT_LOCAL as u32);

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MacOsMount {
    point: PathBuf,
    fstype: String,
    flags: u32,
}

#[cfg(any(target_os = "macos", test))]
fn is_allowed_macos_mount(fstype: &str, flags: u32) -> bool {
    // Require both MNT_LOCAL and an explicit local filesystem allowlist so
    // FUSE drivers that set MNT_LOCAL and coarse-timestamp filesystems (such
    // as HFS+, FAT, or ExFAT) always fail closed.
    (flags & MACOS_MNT_LOCAL) != 0 && fstype == "apfs"
}

#[cfg(any(target_os = "macos", test))]
fn macos_local_devices(
    mounts: &[MacOsMount],
    roots: impl IntoIterator<Item = (PathBuf, u64, MacOsMount)>,
    mut probe_mount: impl FnMut(&Path) -> Option<(u64, MacOsMount)>,
) -> Option<BTreeSet<u64>> {
    // Later entries cover earlier mounts at the same mount point.
    let mut visible_by_point = BTreeMap::<&Path, &MacOsMount>::new();
    for mount in mounts {
        if !mount.point.is_absolute() {
            return None;
        }
        visible_by_point.insert(mount.point.as_path(), mount);
    }

    let mut allowed = BTreeSet::new();
    let mut denied = BTreeSet::new();
    let mut allowed_roots = Vec::new();
    for (_root, observed_dev, root_mount) in roots {
        if !root_mount.point.is_absolute() {
            return None;
        }
        if is_allowed_macos_mount(&root_mount.fstype, root_mount.flags) {
            allowed_roots.push(observed_dev);
            allowed.insert(observed_dev);
        } else {
            denied.insert(observed_dev);
        }
    }

    if !allowed_roots.iter().any(|device| !denied.contains(device)) {
        return None;
    }

    // Keep other local APFS mounts for dependencies outside the roots (such as
    // the Dart SDK or PUB_CACHE on another local volume). Never probe a mount
    // point whose visible entry or visible ancestor is denied or remote.
    for (&point, &mount) in &visible_by_point {
        if !is_allowed_macos_mount(&mount.fstype, mount.flags) {
            continue;
        }
        // Probing resolves through each ancestor mount, so a denied or remote
        // ancestor (such as an unresponsive NFS share) could block the lookup.
        let under_denied_mount = point.ancestors().skip(1).any(|ancestor| {
            visible_by_point
                .get(ancestor)
                .is_some_and(|parent| !is_allowed_macos_mount(&parent.fstype, parent.flags))
        });
        if under_denied_mount {
            continue;
        }
        let Some((dev, probed)) = probe_mount(point) else {
            continue;
        };
        if probed.point == point && is_allowed_macos_mount(&probed.fstype, probed.flags) {
            allowed.insert(dev);
        } else {
            denied.insert(dev);
        }
    }

    allowed.retain(|device| !denied.contains(device));
    allowed_roots
        .iter()
        .any(|device| allowed.contains(device))
        .then_some(allowed)
}

#[cfg(target_os = "macos")]
fn decode_c_bytes(raw: &[libc::c_char]) -> Option<&[u8]> {
    // SAFETY: c_char and u8 have identical size and alignment.
    let bytes = unsafe { std::slice::from_raw_parts(raw.as_ptr().cast::<u8>(), raw.len()) };
    let nul = bytes.iter().position(|&byte| byte == 0)?;
    Some(&bytes[..nul])
}

#[cfg(target_os = "macos")]
fn mount_from_statfs(stat: &libc::statfs) -> Option<MacOsMount> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let fstype = std::str::from_utf8(decode_c_bytes(&stat.f_fstypename)?)
        .ok()?
        .to_owned();
    let point = PathBuf::from(OsStr::from_bytes(decode_c_bytes(&stat.f_mntonname)?));
    Some(MacOsMount {
        point,
        fstype,
        flags: stat.f_flags,
    })
}

#[cfg(target_os = "macos")]
fn macos_statfs(path: &Path) -> Option<MacOsMount> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statfs is a C POD struct that can be zero-initialized.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: cpath is NUL-terminated and stat points to valid writable memory.
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    mount_from_statfs(&stat)
}

#[cfg(target_os = "macos")]
fn macos_mounts() -> Option<Vec<MacOsMount>> {
    let mut capacity = {
        // SAFETY: null buffer with size 0 queries the mounted filesystem count
        // without blocking on unresponsive remote mounts.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count <= 0 {
            return None;
        }
        usize::try_from(count).ok()?.checked_add(16)?
    };
    for _ in 0..2 {
        // SAFETY: statfs is a C POD struct that can be zero-initialized.
        let mut raw = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; capacity];
        let bufsize =
            libc::c_int::try_from(raw.len().checked_mul(std::mem::size_of::<libc::statfs>())?)
                .ok()?;
        // SAFETY: raw has at least bufsize writable bytes for statfs entries.
        let written = unsafe { libc::getfsstat(raw.as_mut_ptr(), bufsize, libc::MNT_NOWAIT) };
        if written <= 0 {
            return None;
        }
        let written = usize::try_from(written).ok()?;
        if written < raw.len() {
            raw.truncate(written);
            return raw.iter().map(mount_from_statfs).collect();
        }
        capacity = written.checked_mul(2)?;
    }
    None
}

#[cfg(target_os = "macos")]
fn observed_macos_root(root: &Path) -> Option<(PathBuf, u64, MacOsMount)> {
    let path = fs::canonicalize(root).ok()?;
    let device = stamp(&path).ok()?[0];
    let mount = macos_statfs(&path)?;
    Some((path, device, mount))
}

#[cfg(target_os = "macos")]
fn probe_macos_mount(point: &Path) -> Option<(u64, MacOsMount)> {
    let device = stamp(point).ok()?[0];
    let mount = macos_statfs(point)?;
    Some((device, mount))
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn settled_test_time() -> std::time::SystemTime {
    std::time::SystemTime::now() + STAMP_SETTLE + std::time::Duration::from_secs(1)
}

/// Check the fixture independently of the scan. Whole-second ctime cannot mint evidence.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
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

    #[test]
    fn macos_mount_policy_allows_local_apfs_and_rejects_remote_fuse_coarse_and_covered_mounts() {
        let mount = |point: &str, fstype: &str, flags: u32| MacOsMount {
            point: PathBuf::from(point),
            fstype: fstype.to_owned(),
            flags,
        };
        let mounts = vec![
            mount("/", "apfs", MACOS_MNT_LOCAL),
            mount("/System/Volumes/Data", "apfs", MACOS_MNT_LOCAL),
            mount("/Volumes/SSD", "apfs", MACOS_MNT_LOCAL),
            mount("/Volumes/Covered", "apfs", MACOS_MNT_LOCAL),
            // Later mount covers the APFS entry at the same mount point.
            mount("/Volumes/Covered", "nfs", 0),
            // Local APFS mounts beneath a remote or covered ancestor must not be probed.
            mount("/Volumes/Covered/apfs_child", "apfs", MACOS_MNT_LOCAL),
            mount("/Volumes/Remote", "smbfs", 0),
            mount("/Volumes/Remote/apfs_child", "apfs", MACOS_MNT_LOCAL),
            mount("/Volumes/Afp", "afpfs", 0),
            // FUSE drivers can set MNT_LOCAL and must still be rejected.
            mount("/Volumes/MacFuse", "macfuse", MACOS_MNT_LOCAL),
            mount("/Volumes/OsxFuse", "osxfuse", MACOS_MNT_LOCAL),
            mount("/Volumes/FuseT", "fuse-t", MACOS_MNT_LOCAL),
            // Coarse-timestamp local filesystems must fail closed.
            mount("/Volumes/Hfs", "hfs", MACOS_MNT_LOCAL),
            mount("/Volumes/ExFat", "exfat", MACOS_MNT_LOCAL),
            mount("/Volumes/Fat", "msdos", MACOS_MNT_LOCAL),
            // APFS without MNT_LOCAL must fail closed.
            mount("/Volumes/RemoteApfs", "apfs", 0),
            // Race: APFS at getfsstat time, replaced by NFS before probe.
            mount("/Volumes/Race", "apfs", MACOS_MNT_LOCAL),
            // Inaccessible APFS system volume: probe returns None.
            mount("/System/Volumes/VM", "apfs", MACOS_MNT_LOCAL),
        ];

        // Firmlinked root `/Users/alice/app` reports mount point `/System/Volumes/Data`.
        let roots = vec![
            (
                PathBuf::from("/Users/alice/app"),
                20,
                mount("/System/Volumes/Data", "apfs", MACOS_MNT_LOCAL),
            ),
            (
                PathBuf::from("/Volumes/Remote/dep"),
                30,
                mount("/Volumes/Remote", "smbfs", 0),
            ),
        ];

        let mut probed = Vec::new();
        let devices = macos_local_devices(&mounts, roots, |point| {
            probed.push(point.to_path_buf());
            match point.to_str()? {
                "/" => Some((10, mount("/", "apfs", MACOS_MNT_LOCAL))),
                "/System/Volumes/Data" => {
                    Some((20, mount("/System/Volumes/Data", "apfs", MACOS_MNT_LOCAL)))
                }
                "/Volumes/SSD" => Some((40, mount("/Volumes/SSD", "apfs", MACOS_MNT_LOCAL))),
                "/Volumes/Race" => Some((50, mount("/Volumes/Race", "nfs", 0))),
                "/System/Volumes/VM" => None,
                other => panic!("denied or covered mount must never be probed: {other}"),
            }
        });
        assert_eq!(devices, Some([10, 20, 40].into()));
        assert!(!probed.iter().any(|p| {
            matches!(
                p.to_str(),
                Some(
                    "/Volumes/Covered"
                        | "/Volumes/Covered/apfs_child"
                        | "/Volumes/Remote"
                        | "/Volumes/Remote/apfs_child"
                        | "/Volumes/Afp"
                        | "/Volumes/MacFuse"
                        | "/Volumes/OsxFuse"
                        | "/Volumes/FuseT"
                        | "/Volumes/Hfs"
                        | "/Volumes/ExFat"
                        | "/Volumes/Fat"
                        | "/Volumes/RemoteApfs"
                )
            )
        }));

        // No local root -> fail closed without probing other mounts.
        assert!(
            macos_local_devices(
                &mounts,
                [(
                    PathBuf::from("/Volumes/Remote/app"),
                    30,
                    mount("/Volumes/Remote", "smbfs", 0),
                )],
                |_| panic!("must not probe mounts when no root is local"),
            )
            .is_none()
        );
        assert!(
            macos_local_devices(&mounts, [], |_| panic!("must not probe without roots")).is_none()
        );

        // Ambiguous device across allowed and denied roots -> rejected, and
        // fails closed when no unambiguous local root remains.
        assert!(
            macos_local_devices(
                &mounts,
                [
                    (
                        PathBuf::from("/Users/alice/app"),
                        20,
                        mount("/System/Volumes/Data", "apfs", MACOS_MNT_LOCAL),
                    ),
                    (
                        PathBuf::from("/Volumes/Remote/app"),
                        20,
                        mount("/Volumes/Remote", "nfs", 0),
                    ),
                ],
                |_| panic!("must not probe when all local roots are ambiguous"),
            )
            .is_none()
        );

        // Non-absolute mount point fails closed.
        let bad_mounts = vec![mount("relative", "apfs", MACOS_MNT_LOCAL)];
        assert!(
            macos_local_devices(
                &bad_mounts,
                [(
                    PathBuf::from("/Users/alice/app"),
                    20,
                    mount("/System/Volumes/Data", "apfs", MACOS_MNT_LOCAL),
                )],
                |_| None,
            )
            .is_none()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reusable_devices_accepts_local_root_and_rejects_missing() -> io::Result<()> {
        let temp = crate::test_support::TempDir::new("macos-stamp-roots");
        let missing = temp.path().join("missing");
        assert!(reusable_devices([missing.as_path()]).is_none());
        let expected_dev = stamp(temp.path())?[0];
        if let Some(devices) = reusable_devices([missing.as_path(), temp.path()]) {
            assert!(devices.contains(&expected_dev));
        }
        Ok(())
    }
}
