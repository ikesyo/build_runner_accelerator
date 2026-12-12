# ADR 0068: Packed store word checksum and direct value reads

- Status: Accepted
- Date: 2026-12-13
- Amends: ADR 0021 (data record trailer and read validation), ADR 0026
  (journal magic, exact header/key validation on read, data trailer)

## Context

`IndexedBlobPack.get` previously read each complete data record (header, key,
value, and 2-byte Fletcher-16 trailer), encoded the requested key and
compared it against the stored key bytes, and validated the value
byte-by-byte. Because [ADR 0025](0025-packed-cache-publication-without-fsync.md)
publishes packed cache records without per-record `fsync`, per-read integrity
validation cannot be omitted: torn writes, data corruption, and stale offsets
after recovery must always become cache misses rather than return corrupt
payloads.

## Decision

- Replace the 2-byte Fletcher-16 data record trailer with an 8-byte
  little-endian 64-bit word checksum. A data record is
  `[u32 keyLen][u32 valueLen][key][value][u64 checksum]`.
- Compute `keyHash` as byte-wise 64-bit FNV-1a over the UTF-8 key bytes
  (offset basis `0xcbf29ce484222325`, prime `0x100000001b3`). Compute the
  trailer checksum over `value` by seeding with
  `0xcbf29ce484222325 ^ keyHash ^ valueLength` and folding each full 8-byte
  little-endian word, plus any remaining tail bytes assembled little-endian
  into a partial word (or `0` when empty or word-aligned), with
  `h = (h ^ w) * 0x9e3779b97f4a7c15` (mod 2^64) followed by
  `h ^= h >>> 29`. The xorshift is required: an odd multiply alone preserves
  a difference consisting solely of the top bit, so two top-bit flips in
  different words would deterministically cancel and pass validation.
- Compute `keyHash` once during journal scanning (and on `put`) and store
  `(valueOffset, valueLength, keyHash)` in the in-memory index.
- On `get`, seek directly to `valueOffset`, read `valueLength + 8` bytes in a
  single call, and verify the 8-byte trailer against the word checksum using
  the indexed `keyHash` and `valueLength`. Mixing `keyHash` and `valueLength`
  binds the offset to the requested key and length, so stale offsets,
  mismatched keys or lengths, and payload or trailer corruption become cache
  misses (up to the checksum's collision probability) without re-reading the
  record header or key bytes. Keys beginning with a UTF-8 BOM are rejected
  on write and ignored on scan, because the journal scanner's decoder would
  otherwise strip the BOM and alias the entry under the BOM-less key.
- On generation rollover, pass checksum-validated `(key, value)` pairs into
  seeding and re-encode them as ordinary data records in the new generation.
- Bump the journal header magic from `0x32494253` to `0x33494253` and bump all
  disposable packed-store namespaces so workers on different format versions do
  not share or truncate each other's packs (`byte_store/v3` with
  `store.v3.bin`, `dep_parse/v5-<sdk>`, `dep_parse/conditional-v3-<sdk>`, and
  `api_fingerprint/v6-<sdk>`). Earlier caches are ignored without migration.

## Consequences

Lookups read only value and trailer bytes and validate them in 64-bit word
steps while preserving full per-read integrity checking required under
[ADR 0025](0025-packed-cache-publication-without-fsync.md). Locking, bounded
generations, lease reclamation, journal publication boundaries, and best-effort
failure behavior are unchanged. Upgrading incurs a one-time cold rebuild of
disposable caches under the new namespaces.
