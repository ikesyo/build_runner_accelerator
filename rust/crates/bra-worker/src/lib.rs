use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

pub trait WorkerWorkspace: Sync {
    fn root(&self) -> &Path;
    fn root_package(&self) -> &str;
    fn input_restrictions(&self) -> BTreeMap<String, Vec<String>>;
    fn find_assets(&self, package: &str, pattern: &str) -> io::Result<Vec<String>>;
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
