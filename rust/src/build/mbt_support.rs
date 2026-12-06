//! Shared support for the Quint model-based tests.

use std::sync::Mutex;
use std::time::Duration;

/// Runs the Quint CLI once on a minimal specification so its Rust
/// evaluator is downloaded and extracted before any replay test
/// starts. The CLI fetches the evaluator into a shared directory
/// without locking, so concurrent first runs (the default parallel
/// `cargo test`) race the fetch and one of them fails; the fetch can
/// also fail transiently (for example, a GitHub rate limit), so it
/// is retried here while still serialized. Driver construction
/// happens before trace generation, so calling this from each
/// driver's constructor serializes the fetch through the mutex. If
/// every attempt fails, the constructor panics with a clear message
/// instead of letting trace generation start while an unserialized
/// fetch is still possible; a rerun usually clears it.
pub(crate) fn warm_up_quint_evaluator() {
    static WARMED: Mutex<bool> = Mutex::new(false);
    // Recover from poisoning: a panicked warm-up in one test must not
    // stop another test from warming up on its own.
    let mut warmed = WARMED.lock().unwrap_or_else(|err| err.into_inner());
    if *warmed {
        return;
    }
    let path = std::env::temp_dir().join(format!("bra-quint-warmup-{}.qnt", std::process::id()));
    let spec = "module warmup {\n  var x: int\n  action init = all { x' = 0 }\n  action step = all { x' = x + 1 }\n}\n";
    let mut fetched = false;
    if std::fs::write(&path, spec).is_ok() {
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2));
            }
            let status = std::process::Command::new("quint")
                .args([
                    "run",
                    &path.to_string_lossy(),
                    "--max-samples=1",
                    "--max-steps=2",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if matches!(status, Ok(exit) if exit.success()) {
                fetched = true;
                break;
            }
        }
        let _ = std::fs::remove_file(&path);
    }
    assert!(
        fetched,
        "Quint evaluator warm-up failed after 5 attempts; rerun the test"
    );
    *warmed = true;
}
