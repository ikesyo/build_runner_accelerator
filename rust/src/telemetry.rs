//! Opt-in OTel bridge for existing wall intervals and worker timing reports.
//! A bounded build buffer and one bounded export queue keep disk IO off builders.
//! Compiled out when the default `telemetry` feature is disabled.

#[cfg(feature = "telemetry")]
mod real;
#[cfg(feature = "telemetry")]
pub(crate) use real::*;

#[cfg(not(feature = "telemetry"))]
mod stub {
    use serde_json::Value;
    use std::marker::PhantomData;

    pub(crate) fn enabled() -> bool {
        false
    }

    pub(crate) struct Session;

    impl Session {
        pub(crate) fn new() -> Self {
            Self
        }

        pub(crate) fn finish(&self, _success: bool) {}
    }

    pub(crate) struct Interval;

    impl Interval {
        pub(crate) fn new(_stage: &'static str) -> Option<Self> {
            None
        }

        pub(crate) fn attribute(&self, _key: &'static str, _value: u64) {}

        pub(crate) fn package(&self, _package: &str) {}

        pub(crate) fn phase(&self, _phase: u32, _builder: &str) {}
    }

    #[derive(Clone)]
    pub(crate) struct CapturedContext;

    pub(crate) struct AttachGuard;

    pub(crate) fn capture() -> Option<CapturedContext> {
        None
    }

    pub(crate) fn attach(_context: Option<CapturedContext>) -> Option<AttachGuard> {
        None
    }

    pub(crate) fn request_context() -> Option<(String, u64)> {
        None
    }

    pub(crate) fn worker_report(_message: &Value) {}

    pub(crate) struct WorkspaceReads<'a> {
        _marker: PhantomData<&'a ()>,
    }

    impl<'a> WorkspaceReads<'a> {
        pub(crate) fn new(_workspace: &'a crate::workspace::Workspace) -> Option<Self> {
            None
        }
    }
}

#[cfg(not(feature = "telemetry"))]
pub(crate) use stub::*;
