# ADR 0067: File stamps for initial snapshot digest reuse

- Status: Accepted
- Date: 2026-12-12
- Extends ADRs [0002](0002-incremental-state-and-transactional-commit.md) and [0040](0040-interrupted-commit-recovery.md)

## Decision

Persist optional filesystem evidence alongside physical asset digests in the
private graph. Only the initial snapshot may reuse a recorded digest on the
strength of a matching file stamp and confirmed read access. A
post-publication read may establish new evidence. Logical content identity
is independent of this evidence.

Recording and reuse both require a settled regular file on a device allowed
by the local mount policy. A recent observation cannot become trusted just
by waiting. The guarantee assumes coherent local filesystem metadata,
including the backing storage of overlay mounts. Clock rollback, writes
through shared memory mappings and incoherent backing storage are outside
this guarantee.

Learning or losing evidence changes graph metadata even on a no-op build.
Once the evidence and other graph state are stable, the ordinary
`save_no_work` path skips the rewrite under ADR 0002. Filtered publication
continues to save the graph through `commit` even when no actions run.
Only-check never publishes this metadata.

Graph schema 11 uses binary format 5. Ordinary loads invalidate older formats.
An unfinished journal with an incompatible graph backup blocks recovery and
retains its undo evidence under ADR 0040.
