use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("output has no parent"))?;
    fs::create_dir_all(parent)?;
    if path.is_file() && fs::read(path)? == bytes {
        return Ok(());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let temporary = parent.join(format!(
        ".{file_name}.build-runner-accelerator-{}.tmp",
        std::process::id()
    ));
    fs::write(&temporary, bytes)?;
    fs::rename(temporary, path)
}

/// Atomically writes `bytes` to `path` if different, tolerating concurrent
/// writers that publish identical bytes (including Windows rename semantics).
pub(crate) fn write_atomic_concurrent(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("output has no parent"))?;
    fs::create_dir_all(parent)?;
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    let temporary = temporary_path(path);
    fs::write(&temporary, bytes)?;
    #[cfg(windows)]
    if path.exists() && fs::read(path).ok().as_deref() != Some(bytes) {
        fs::remove_file(path)?;
    }
    match fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(_) if fs::read(path).ok().as_deref() == Some(bytes) => {
            let _ = fs::remove_file(&temporary);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}
