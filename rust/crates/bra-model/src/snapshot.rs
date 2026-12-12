use crate::protocol::GlobRead;
use bra_core::digest::{bare_digest, digest_bytes};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AssetSnapshot {
    pub exists: bool,
    pub digest: String,
    pub size: u64,
    /// Physical evidence for this digest only. Logical comparisons ignore it.
    pub stamp: Option<[u64; 8]>,
}

impl PartialEq for AssetSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.exists == other.exists && self.size == other.size && self.digest == other.digest
    }
}

impl Eq for AssetSnapshot {}

impl AssetSnapshot {
    pub fn persisted_eq(&self, other: &Self) -> bool {
        self == other && self.stamp == other.stamp
    }
}

pub type Snapshot = BTreeMap<String, AssetSnapshot>;
pub type SnapshotLookup<'a> = &'a dyn Fn(&str) -> Option<&'a AssetSnapshot>;

/// The per-build digest map staged for workers under `asset-digests-v1`
/// (ADR 0054): bare BLAKE3 hex for every existing snapshot asset that is
/// not a declared build output. Glob keys and placeholder primaries are not
/// readable assets and are excluded; declared outputs are excluded because
/// their current content is overlay state, not snapshot state.
pub fn asset_digests(
    snapshot: &Snapshot,
    declared_outputs: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    snapshot
        .iter()
        .filter(|(asset, entry)| {
            entry.exists
                && !asset.starts_with("__glob__|")
                && !declared_outputs.contains(*asset)
                && !bra_core::placeholders::is_placeholder_asset(asset)
        })
        .map(|(asset, entry)| (asset.clone(), bare_digest(&entry.digest).to_owned()))
        .collect()
}

/// A stable internal snapshot key for a `findAssets` query.
///
/// This is intentionally not an `AssetId`: build_runner represents globs as
/// graph nodes, while the accelerator stores the node alongside ordinary asset
/// snapshots.
pub fn glob_asset_key(glob: &GlobRead) -> String {
    format!("__glob__|{}|{}", glob.package, glob.pattern)
}

pub fn glob_digest(matches: &[String]) -> String {
    digest_bytes(matches.join(" ").as_bytes())
}
