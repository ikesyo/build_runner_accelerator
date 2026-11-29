mod asset_request;
mod asset_rpc;
mod client;
mod demand;
mod overlay_blob;
mod pool;
mod request;
mod scheduling;
mod wire;
mod workspace;

#[cfg(test)]
mod tests;

pub(crate) use client::WorkerClient;
#[allow(unused_imports)] // Preserve the existing crate::worker::LazyBuildResult path.
pub(crate) use demand::LazyBuildResult;
pub(crate) use demand::LazyBuildState;
pub(crate) use pool::{PoolMetrics, WorkerPool, shared_analysis_cache_enabled};
pub(crate) use request::BuildRequest;
pub(crate) use scheduling::InputQueue;
pub(crate) use wire::ApiUnitEvidence;

pub(crate) use workspace::{WorkspaceBaseline, WorkspaceDispatch, WorkspaceLease};
