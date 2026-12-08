use serde_json::Value;
use std::marker::PhantomData;

pub fn enabled() -> bool {
    false
}

pub struct Session;

#[expect(
    clippy::new_without_default,
    reason = "Session::new may start the process-global build session; a Default impl would hide that side effect"
)]
impl Session {
    pub fn new() -> Self {
        Self
    }

    pub fn finish(&self, _success: bool) {}
}

pub struct Interval;

impl Interval {
    pub fn new(_stage: &'static str) -> Option<Self> {
        None
    }

    pub fn attribute(&self, _key: &'static str, _value: u64) {}

    pub fn package(&self, _package: &str) {}

    pub fn phase(&self, _phase: u32, _builder: &str) {}
}

#[derive(Clone)]
pub struct CapturedContext;

pub struct AttachGuard;

pub fn capture() -> Option<CapturedContext> {
    None
}

pub fn attach(_context: Option<CapturedContext>) -> Option<AttachGuard> {
    None
}

pub fn request_context() -> Option<(String, u64)> {
    None
}

pub fn worker_report(_message: &Value) {}

#[derive(Debug, Clone, Copy, Default)]
pub struct WorkspaceReadMetrics {
    pub asset_read_cache_hits: u64,
    pub asset_read_cache_misses: u64,
}

pub trait WorkspaceReadSource {
    fn read_metrics(&self) -> WorkspaceReadMetrics;
}

pub struct WorkspaceReads<'a> {
    _marker: PhantomData<&'a ()>,
}

impl<'a> WorkspaceReads<'a> {
    pub fn new<S: WorkspaceReadSource>(_source: &'a S) -> Option<Self> {
        None
    }
}
