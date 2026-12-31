# ADR 0077: File-stamp reuse for output checks, post-commit scans, and macOS APFS

- Status: Accepted
- Date: 2026-12-30
- Extends ADR [0067](0067-initial-snapshot-stamps.md)

## Decision

Extend the file-stamp digest reuse mechanism from ADR 0067 along three boundaries
without changing graph schema 11 or binary format 5:

1. **Dirty-analysis output sampling**: `dirty::analyze` and
   `dirty::conservative_schedule` probe recorded and declared output paths
   through `PhysicalScan` seeded with the build's verified initial snapshot
   (`current_snapshot`). Every hit still requires a settled regular file on an
   allowed local device, matching `(dev, ino, mode, size, mtime, ctime)`, and
   confirmed effective read access (`faccessat(..., R_OK, AT_EACCESS)`). Under
   `--keep-modified-outputs` (explicit or legacy retention),
   `apply_retained_output_snapshots` clears `stamp` to `None` on edited outputs,
   so dirty sampling always hashes pre-retention physical bytes from disk and
   continues to detect missing retained outputs. Source/cache logical-ID
   collisions remain distinct by inode.
2. **Post-commit snapshots and generated-source deduplication**:
   `commit` passes the build-start snapshot as `PhysicalScan` stamp evidence to
   `scan_committed`, so untouched generated outputs and glob members reuse
   verified physical digests after stamp and read-access validation rather than
   being blindly skipped or re-hashed. Newly published outputs, external edits,
   and retained outputs (`stamp = None`) always re-hash from disk. In both
   initial and committed snapshots, `add_current_generated_assets` skips
   re-reading a `BuildTo::Source` output that `scan_packages_with_parallelism`
   already physically scanned under the same `PhysicalScan`, while preserving
   `BuildTo::Cache` reads, location transitions in action order, outputs outside
   `PackageSources`, placeholders, and error propagation.
3. **macOS local APFS mount policy**: enable `file_stamp` reuse and
   `faccessat(..., R_OK, AT_EACCESS)` read checks on macOS alongside Linux.
   `reusable_devices` queries each canonicalized root with `statfs` (letting the
   kernel resolve firmlinks) and enumerates mounts with `getfsstat(..., MNT_NOWAIT)`.
   Only mounts with both `MNT_LOCAL` and `f_fstypename == "apfs"` are permitted;
   network filesystems, FUSE drivers (even when `MNT_LOCAL` is set),
   coarse-timestamp filesystems (such as HFS+, FAT, and ExFAT), covered mounts,
   ambiguous devices, and syscall failures fail closed without probing denied
   mount points.
