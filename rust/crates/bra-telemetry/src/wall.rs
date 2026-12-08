//! Opt-in frontend intervals. Every timestamp uses one Rust-process Instant.
//! Buffer events until the build ends so stderr writes do not stall dispatch.
use serde::Serialize;
use std::io::{self, BufWriter, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

pub fn tracing_enabled() -> bool {
    enabled() || crate::enabled()
}
static ACTIVE: Mutex<Option<Arc<Recorder>>> = Mutex::new(None);

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("BUILD_RUNNER_ACCELERATOR_WALL_TRACE").as_deref() == Ok("1"))
}

struct Recorder {
    max_events: usize,
    origin: Instant,
    events: Mutex<(Vec<Event>, usize)>,
}

#[derive(Serialize)]
struct Event {
    stage: &'static str,
    start_us: u128,
    end_us: u128,
    thread: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    builder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_id: Option<u64>,
}

/// One session per native build (including no-op/error), or watch iteration.
/// A nested session shares the outer recorder and does not flush it.
pub struct Session(Option<Arc<Recorder>>, crate::Session);

#[expect(
    clippy::new_without_default,
    reason = "Session::new may start the process-global wall/OTel session; a Default impl would hide that side effect"
)]
impl Session {
    pub fn finish(&self, success: bool) {
        self.1.finish(success);
    }
    pub fn new() -> Self {
        let otel = crate::Session::new();
        if !enabled() {
            return Self(None, otel);
        }
        static MAX_EVENTS: OnceLock<usize> = OnceLock::new();
        let max_events = *MAX_EVENTS.get_or_init(|| {
            bra_core::trace_cap::configured_cap(
                "BUILD_RUNNER_ACCELERATOR_WALL_TRACE_MAX_EVENTS",
                100_000,
                1_000_000,
            )
        });
        let mut active = ACTIVE.lock().unwrap();
        if active.is_some() {
            return Self(None, otel);
        }
        let recorder = Arc::new(Recorder {
            max_events,
            origin: Instant::now(),
            events: Mutex::new((Vec::new(), 0)),
        });
        *active = Some(recorder.clone());
        Self(Some(recorder), otel)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(recorder) = &self.0 else { return };
        let end_us = recorder.origin.elapsed().as_micros();
        *ACTIVE.lock().unwrap() = None;
        let (events, dropped) = &mut *recorder.events.lock().unwrap();
        events.sort_by_key(|event| (event.start_us, event.end_us));
        // A diagnostic sink failure must not panic in Drop or replace a build
        // error. A partial trace lacks its terminal root and is rejected by
        // the analyzer. Hold stderr once, after all worker threads have joined.
        let _ = write_trace(io::stderr().lock(), events, *dropped, end_us);
    }
}

fn write_trace(
    writer: impl Write,
    events: &[Event],
    dropped: usize,
    end_us: u128,
) -> io::Result<()> {
    let mut writer = BufWriter::new(writer);
    for event in events {
        write!(writer, "Rust wall trace: ")?;
        serde_json::to_writer(&mut writer, event).map_err(io::Error::other)?;
        writeln!(writer)?;
    }
    write!(writer, "Rust wall trace: ")?;
    serde_json::to_writer(
        &mut writer,
        &serde_json::json!({
            "stage": "native_build", "start_us": 0, "end_us": end_us,
            "pid": std::process::id(), "dropped_events": dropped,
        }),
    )
    .map_err(io::Error::other)?;
    writeln!(writer)?;
    writer.flush()
}

pub struct Span(Option<(Arc<Recorder>, Event)>, Option<crate::Interval>);

impl Span {
    pub fn new(stage: &'static str) -> Self {
        let otel = crate::Interval::new(stage);
        if !enabled() {
            return Self(None, otel);
        }
        let recorder = ACTIVE.lock().unwrap().clone();
        Self(
            recorder.map(|recorder| {
                let event = Event {
                    stage,
                    start_us: recorder.origin.elapsed().as_micros(),
                    end_us: 0,
                    thread: format!("{:?}", std::thread::current().id()),
                    phase: None,
                    builder: None,
                    package: None,
                    worker_pid: None,
                    batch_id: None,
                };
                (recorder, event)
            }),
            otel,
        )
    }

    pub fn attribute(&self, key: &'static str, value: u64) {
        if let Some(span) = &self.1 {
            span.attribute(key, value);
        }
    }
    pub fn phase(mut self, phase: u32, builder: &str) -> Self {
        if let Some(span) = &self.1 {
            span.phase(phase, builder);
        }
        if let Some((_, event)) = &mut self.0 {
            event.phase = Some(phase);
            event.builder = Some(builder.to_owned());
        }
        self
    }

    pub fn is_recording(&self) -> bool {
        self.0.is_some() || self.1.is_some()
    }

    pub fn package(mut self, package: &str) -> Self {
        if let Some(interval) = &self.1 {
            interval.package(package);
        }
        if let Some((_, event)) = &mut self.0 {
            event.package = Some(package.to_owned());
        }
        self
    }

    pub fn worker(mut self, pid: u32, batch_id: Option<u64>) -> Self {
        if let Some((_, event)) = &mut self.0 {
            event.worker_pid = Some(pid);
            event.batch_id = batch_id;
        }
        self
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some((recorder, mut event)) = self.0.take() else {
            return;
        };
        event.end_us = recorder.origin.elapsed().as_micros();
        let (events, dropped) = &mut *recorder.events.lock().unwrap();
        if events.len() < recorder.max_events {
            events.push(event);
        } else {
            *dropped += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(recorder: &Arc<Recorder>) -> Span {
        Span(
            Some((
                recorder.clone(),
                Event {
                    stage: "test",
                    start_us: recorder.origin.elapsed().as_micros(),
                    end_us: 0,
                    thread: format!("{:?}", std::thread::current().id()),
                    phase: None,
                    builder: None,
                    package: None,
                    worker_pid: None,
                    batch_id: None,
                },
            )),
            None,
        )
    }

    #[test]
    fn concurrent_and_error_spans_share_origin_and_close() {
        let recorder = Arc::new(Recorder {
            max_events: 5,
            origin: Instant::now(),
            events: Mutex::new((Vec::new(), 0)),
        });
        let parent = span(&recorder);
        std::thread::scope(|scope| {
            for pid in 1..=4 {
                let recorder = &recorder;
                scope.spawn(move || {
                    let fail = || -> Result<(), ()> {
                        let _span = span(recorder)
                            .worker(pid, Some(9))
                            .phase(2, "builder")
                            .package("app");
                        Err(())
                    };
                    assert!(fail().is_err());
                });
            }
        });
        drop(parent);
        let events = recorder.events.lock().unwrap();
        assert_eq!(events.0.len(), 5);
        let parent = events.0.last().unwrap();
        let bare = serde_json::to_value(parent).unwrap();
        for key in ["phase", "builder", "package"] {
            assert!(bare.get(key).is_none());
        }
        for child in &events.0[..4] {
            assert!(parent.start_us <= child.start_us);
            assert!(child.start_us <= child.end_us);
            assert!(child.end_us <= parent.end_us);
            assert_eq!(child.batch_id, Some(9));
            let tagged = serde_json::to_value(child).unwrap();
            assert_eq!(tagged["phase"], 2);
            assert_eq!(tagged["builder"], "builder");
            assert_eq!(tagged["package"], "app");
        }
        assert_eq!(events.1, 0);
    }

    #[test]
    fn trace_cap_reports_missing_intervals() {
        let recorder = Arc::new(Recorder {
            max_events: 3,
            origin: Instant::now(),
            events: Mutex::new((Vec::new(), 0)),
        });
        for _ in 0..5 {
            drop(span(&recorder));
        }
        let events = recorder.events.lock().unwrap();
        assert_eq!(events.0.len(), 3);
        let mut trace = Vec::new();
        write_trace(&mut trace, &events.0, events.1, 100).unwrap();
        let lines = std::str::from_utf8(&trace)
            .unwrap()
            .lines()
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 4);
        assert!(lines[3].contains(r#""stage":"native_build""#));
        assert!(lines[3].contains(r#""dropped_events":2"#));
    }

    #[test]
    fn trace_sink_failure_returns_error_without_panicking() {
        struct BrokenSink;
        impl Write for BrokenSink {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed stderr"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(write_trace(BrokenSink, &[], 0, 10).is_err());
    }

    #[cfg(feature = "otel")]
    #[test]
    fn wall_span_retains_interval_until_drop() {
        const CHILD: &str = "BUILD_RUNNER_ACCELERATOR_TEST_WALL_BRIDGE";
        if std::env::var_os(CHILD).is_some() {
            assert!(crate::enabled());
            let session = Session::new();
            let span = Span::new("wall_bridge_test");
            assert!(span.is_recording());
            // The exported span must cover this whole interval: if the OTel
            // interval ended before the wall span was dropped, its exported
            // duration would fall short of the sleep below.
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(span);
            session.finish(true);
            drop(session);
            return;
        }
        // Isolate cached opt-in state without mutating the multi-threaded test environment.
        let path = std::env::temp_dir().join(format!(
            "otel-wall-{}-{}.ndjson",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wall::tests::wall_span_retains_interval_until_drop",
            ])
            .env(CHILD, "1")
            .env("BUILD_RUNNER_ACCELERATOR_OTEL_FILE", &path)
            .status()
            .unwrap();
        assert!(status.success());
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let spans = request["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert!(spans.iter().any(|span| span["name"] == "wall_bridge_test"));
        assert!(spans.iter().any(|span| span["name"] == "native_build"));
        let wall_span = spans
            .iter()
            .find(|span| span["name"] == "wall_bridge_test")
            .unwrap();
        let start: u64 = wall_span["startTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let end: u64 = wall_span["endTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            end - start >= 40_000_000,
            "wall span exported before drop: duration {}ns",
            end - start
        );
    }
}
