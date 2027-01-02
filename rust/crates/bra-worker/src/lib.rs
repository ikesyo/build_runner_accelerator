mod asset_request;
mod asset_rpc;
mod client;
mod demand;
mod overlay_blob;
mod pool;
mod request;
mod scheduling;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod wire;
mod workspace;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Root accelerator package version used in the worker `initialize` handshake.
pub const ACCELERATOR_VERSION: &str = env!("BRA_ACCELERATOR_VERSION");

pub trait WorkerWorkspace: Sync {
    fn root(&self) -> &Path;
    fn root_package(&self) -> &str;
    fn input_restrictions(&self) -> BTreeMap<String, Vec<String>>;
    /// Returns matching asset IDs for `package` and `pattern` in strictly
    /// ascending lexicographical order with no duplicates.
    fn find_assets(&self, package: &str, pattern: &str) -> io::Result<Arc<[String]>>;
    fn asset_exists_at(
        &self,
        asset: &str,
        build_to: bra_model::builder::BuildTo,
    ) -> io::Result<bool>;
    fn cache_path_for_asset(&self, asset: &str) -> io::Result<PathBuf>;
    fn path_for_asset(&self, asset: &str) -> io::Result<PathBuf>;
    fn source_path_for_asset(&self, asset: &str) -> io::Result<PathBuf>;
}

pub trait WorkerRuntime: WorkerWorkspace {
    fn resolve_worker_artifact(
        &self,
        dart_binary: &str,
        worker_executable: &str,
        auto: bool,
    ) -> io::Result<bra_model::worker_artifact::WorkerArtifact>;
    fn pinned_worker_artifact_is_current(
        &self,
        dart_binary: &str,
        worker_executable: &str,
        artifact: &bra_model::worker_artifact::WorkerArtifact,
    ) -> io::Result<bool>;
    fn background_worker_aot_if_ready(
        &self,
        dart_binary: &str,
        worker_executable: &str,
    ) -> io::Result<Option<PathBuf>>;
    fn package_config(&self) -> io::Result<PathBuf>;
}

pub use client::{WorkerClient, WorkerClientMetrics};
#[allow(unused_imports)] // Preserve the existing crate::worker::LazyBuildResult path.
pub use demand::LazyBuildResult;
pub use demand::LazyBuildState;
pub use pool::{PoolMetrics, WorkerPool, shared_analysis_cache_enabled};
pub use request::BuildRequest;
pub use scheduling::InputQueue;
pub use wire::ApiUnitEvidence;
pub use workspace::{
    WorkspaceBaseline, WorkspaceCompletion, WorkspaceDispatch, WorkspaceEvent, WorkspaceLease,
    WorkspaceResetMetrics,
};
