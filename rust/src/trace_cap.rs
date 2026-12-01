use std::io::Write;
use std::sync::OnceLock;
use std::sync::mpsc::{SyncSender, sync_channel};

fn warning_sender() -> &'static SyncSender<String> {
    static SENDER: OnceLock<SyncSender<String>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (sender, receiver) = sync_channel(4);
        let _ = std::thread::Builder::new()
            .name("trace-cap-warning".into())
            .spawn(move || {
                for message in receiver {
                    if writeln!(std::io::stderr(), "{message}").is_err() {
                        break;
                    }
                }
            });
        sender
    })
}

fn try_warn(sender: &SyncSender<String>, message: String) {
    let _ = sender.try_send(message);
}

fn parse_cap(raw: Option<&str>, default: usize, ceiling: usize) -> (usize, Option<&'static str>) {
    let Some(raw) = raw else {
        return (default, None);
    };
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return (default, Some("expected positive decimal integer"));
    }
    match raw.parse::<usize>() {
        Ok(0) => (default, Some("expected positive decimal integer")),
        Ok(value) if value <= ceiling => (value, None),
        _ => (ceiling, Some("exceeds ceiling")),
    }
}

pub(crate) fn configured_cap(name: &str, default: usize, ceiling: usize) -> usize {
    let raw = std::env::var_os(name);
    let (cap, warning) = parse_cap(
        raw.as_deref().map(|s| s.to_str().unwrap_or("")),
        default,
        ceiling,
    );
    if let Some(reason) = warning {
        try_warn(warning_sender(), format!("{name}: {reason}, using {cap}"));
    }
    cap
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decimal_caps() {
        for (raw, cap, warning) in [
            (None, 3, None),
            (Some(""), 3, Some("expected positive decimal integer")),
            (Some("0"), 3, Some("expected positive decimal integer")),
            (Some("x"), 3, Some("expected positive decimal integer")),
            (Some(" 4"), 3, Some("expected positive decimal integer")),
            (Some("04"), 4, None),
            (Some("8"), 8, None),
            (Some("9"), 8, Some("exceeds ceiling")),
            (
                Some("999999999999999999999999999999"),
                8,
                Some("exceeds ceiling"),
            ),
        ] {
            assert_eq!(parse_cap(raw, 3, 8), (cap, warning), "{raw:?}");
        }
    }

    #[test]
    fn full_warning_queue_drops_warning() {
        let (sender, receiver) = sync_channel(1);
        sender.try_send("first".into()).unwrap();
        let worker = std::thread::spawn(move || try_warn(&sender, "second".into()));
        // Keep the queue full until the sender finishes.
        worker.join().unwrap();
        assert_eq!(receiver.recv().unwrap(), "first");
        assert!(receiver.recv().is_err());
    }
}
