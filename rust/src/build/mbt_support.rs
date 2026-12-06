//! Shared support for the Quint model-based tests.

use std::sync::Once;
use std::time::Duration;

/// Runs the Quint CLI once on a minimal specification so its Rust
/// evaluator is downloaded and extracted before any replay test
/// starts. The CLI fetches the evaluator into a shared directory
/// without locking, so concurrent first runs (the default parallel
/// `cargo test`) race the fetch and one of them fails; the fetch can
/// also fail transiently (for example, a GitHub rate limit), so it
/// is retried here while still serialized. Driver construction
/// happens before trace generation, so calling this from each
/// driver's constructor serializes the fetch through `Once`.
pub(crate) fn warm_up_quint_evaluator() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let path =
            std::env::temp_dir().join(format!("bra-quint-warmup-{}.qnt", std::process::id()));
        let spec = "module warmup {\n  var x: int\n  action init = all { x' = 0 }\n  action step = all { x' = x + 1 }\n}\n";
        if std::fs::write(&path, spec).is_err() {
            return;
        }
        // Best effort: if every attempt fails (for example, quint
        // missing from PATH), the replay itself reports the error.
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
                break;
            }
        }
        let _ = std::fs::remove_file(&path);
    });
}
