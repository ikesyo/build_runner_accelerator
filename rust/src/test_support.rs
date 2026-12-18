use crate::workspace::Workspace;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "build-runner-accelerator-{prefix}-{}-{}",
                std::process::id(),
                NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed),
            ));
            // PID reuse can leave a directory owned by an earlier test process.
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create temporary test directory {path:?}: {error}"),
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn workspace(prefix: &str, package: &str) -> io::Result<(Self, Workspace)> {
        let dir = Self::new(prefix);
        fs::create_dir_all(dir.0.join(".dart_tool"))?;
        fs::create_dir_all(dir.0.join("lib"))?;
        fs::write(dir.0.join("pubspec.yaml"), format!("name: {package}\n"))?;
        fs::write(
            dir.0.join(".dart_tool/package_config.json"),
            format!(r#"{{"configVersion":2,"packages":[{{"name":"{package}","rootUri":"../"}}]}}"#),
        )?;
        let workspace = Workspace::load(dir.0.clone())?;
        Ok((dir, workspace))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
