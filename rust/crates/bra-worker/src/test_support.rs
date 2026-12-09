use crate::{WorkerRuntime, WorkerWorkspace};
use bra_core::glob::{is_discoverable_file, matches_glob};
use bra_model::builder::BuildTo;
use bra_model::worker_artifact::WorkerArtifact;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let path = loop {
            let candidate = std::env::temp_dir().join(format!(
                "build-runner-accelerator-{prefix}-{}-{}",
                std::process::id(),
                NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!(
                    "create temporary test directory {}: {error}",
                    candidate.display()
                ),
            }
        };
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn workspace(prefix: &str, package: &str) -> io::Result<(Self, TestWorkspace)> {
        let dir = Self::new(prefix);
        fs::create_dir_all(dir.0.join(".dart_tool"))?;
        fs::create_dir_all(dir.0.join("lib"))?;
        fs::write(dir.0.join("pubspec.yaml"), format!("name: {package}\n"))?;
        fs::write(
            dir.0.join(".dart_tool/package_config.json"),
            format!(r#"{{"configVersion":2,"packages":[{{"name":"{package}","rootUri":"../"}}]}}"#),
        )?;
        let workspace = TestWorkspace::new(dir.0.clone(), package);
        Ok((dir, workspace))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct TestWorkspace {
    pub(crate) root: PathBuf,
    pub(crate) root_package: String,
}

impl TestWorkspace {
    pub(crate) fn new(root: PathBuf, root_package: impl Into<String>) -> Self {
        Self {
            root,
            root_package: root_package.into(),
        }
    }
}

fn split_asset(asset: &str) -> io::Result<(&str, &str)> {
    asset.split_once('|').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid AssetId: {asset}"),
        )
    })
}

fn validate_relative_path(path: &str) -> io::Result<()> {
    let path = Path::new(path);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe asset path: {}", path.display()),
        ));
    }
    Ok(())
}

fn normalized_relative_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_files(root: &Path, current: &Path, result: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let relative = normalized_relative_path(path.strip_prefix(root).map_err(io::Error::other)?);
        if file_type.is_dir() {
            collect_files(root, &path, result)?;
        } else if file_type.is_file() && is_discoverable_file(&relative) {
            result.push(relative);
        }
    }
    Ok(())
}

impl WorkerWorkspace for TestWorkspace {
    fn root(&self) -> &Path {
        &self.root
    }

    fn root_package(&self) -> &str {
        &self.root_package
    }

    fn input_restrictions(&self) -> BTreeMap<String, Vec<String>> {
        BTreeMap::new()
    }

    fn find_assets(&self, package: &str, pattern: &str) -> io::Result<Vec<String>> {
        if package != self.root_package {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown package: {package}"),
            ));
        }
        let mut files = Vec::new();
        collect_files(&self.root, &self.root, &mut files)?;
        let mut result = files
            .into_iter()
            .filter(|path| matches_glob(pattern, path))
            .map(|path| format!("{package}|{path}"))
            .collect::<Vec<_>>();
        result.sort();
        result.dedup();
        Ok(result)
    }

    fn asset_exists_at(&self, asset: &str, build_to: BuildTo) -> io::Result<bool> {
        let path = match build_to {
            BuildTo::Cache => self.cache_path_for_asset(asset)?,
            BuildTo::Source => self.path_for_asset(asset)?,
        };
        Ok(path.is_file())
    }

    fn cache_path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        let (package, path) = split_asset(asset)?;
        validate_relative_path(path)?;
        Ok(self
            .root
            .join(".dart_tool/build_runner_accelerator/cache")
            .join(package)
            .join(path))
    }

    fn path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        let (package, path) = split_asset(asset)?;
        if package != self.root_package {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown package: {package}"),
            ));
        }
        validate_relative_path(path)?;
        Ok(self.root.join(path))
    }

    fn source_path_for_asset(&self, asset: &str) -> io::Result<PathBuf> {
        self.path_for_asset(asset)
    }
}

impl WorkerRuntime for TestWorkspace {
    fn resolve_worker_artifact(
        &self,
        _dart_binary: &str,
        _worker_executable: &str,
        _auto: bool,
    ) -> io::Result<WorkerArtifact> {
        Err(io::Error::other(
            "resolve_worker_artifact not supported in tests",
        ))
    }

    fn pinned_worker_artifact_is_current(
        &self,
        _dart_binary: &str,
        _worker_executable: &str,
        _artifact: &WorkerArtifact,
    ) -> io::Result<bool> {
        Err(io::Error::other(
            "pinned_worker_artifact_is_current not supported in tests",
        ))
    }

    fn background_worker_aot_if_ready(
        &self,
        _dart_binary: &str,
        _worker_executable: &str,
    ) -> io::Result<Option<PathBuf>> {
        Err(io::Error::other(
            "background_worker_aot_if_ready not supported in tests",
        ))
    }

    fn package_config(&self) -> io::Result<PathBuf> {
        Err(io::Error::other("package_config not supported in tests"))
    }
}
