use bra_model::builder::BuilderKind;
use bra_model::protocol::BuildResult;
use bra_model::visibility::AssetVisibility;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;

/// Complete Rust-side context for one worker action. The phase, kind, and
/// declared outputs drive visibility checks; `instance_key` distinguishes
/// option/target instances of the same builder.
#[derive(Clone)]
pub struct BuildRequest {
    pub part_phase_index: Option<u32>,
    pub builder: String,
    pub input: String,
    pub outputs: Vec<String>,
    pub options: serde_json::Map<String, Value>,
    pub phase: u32,
    pub instance_key: String,
    pub is_root: bool,
    /// Whether the builder opted into API-signature early cutoff
    /// (ADR 0056); carried to the worker with the request.
    pub api_cutoff: bool,
    pub post_process: bool,
    pub triggers: Vec<bra_model::builder::BuilderTrigger>,
}

impl BuildRequest {
    pub fn from_spec(
        spec: &bra_model::plan::BuildSpec,
        part_phase_index: Option<u32>,
        outputs: Vec<String>,
    ) -> Self {
        Self {
            part_phase_index,
            builder: spec.instance.builder.id.clone(),
            input: spec.input.clone(),
            outputs,
            options: spec.instance.options.clone(),
            phase: spec.instance.phase,
            instance_key: spec.instance.instance_key.clone(),
            is_root: spec.instance.is_root,
            api_cutoff: spec.instance.api_cutoff,
            post_process: spec.instance.builder.kind == BuilderKind::PostProcess,
            triggers: spec.instance.builder.triggers.clone(),
        }
    }
}

pub(super) fn build_request_kind(request: &BuildRequest) -> BuilderKind {
    if request.post_process {
        BuilderKind::PostProcess
    } else {
        BuilderKind::Normal
    }
}

pub(super) fn common_phase_builder(requests: &[BuildRequest]) -> Option<(u32, &str)> {
    let (first, rest) = requests.split_first()?;
    rest.iter()
        .all(|r| r.phase == first.phase && r.builder == first.builder)
        .then_some((first.phase, first.builder.as_str()))
}

pub(super) fn annotate_batch(
    mut span: bra_telemetry::wall::Span,
    requests: &[BuildRequest],
    package: Option<&str>,
) -> bra_telemetry::wall::Span {
    if span.is_recording() {
        if let Some((phase, builder)) = common_phase_builder(requests) {
            span = span.phase(phase, builder);
        }
        if let Some(package) = package {
            span = span.package(package);
        }
    }
    span
}

/// The one visibility context shared by every request in a batch, or `None`
/// for an empty batch. Mixed phases or normal/post-process kinds are
/// rejected because one blocked set cannot describe two visibility policies.
pub(super) fn batch_context(requests: &[BuildRequest]) -> io::Result<Option<(u32, BuilderKind)>> {
    let Some(first) = requests.first() else {
        return Ok(None);
    };
    if requests
        .iter()
        .any(|request| request.phase != first.phase || request.post_process != first.post_process)
    {
        return Err(io::Error::other(
            "build batch requests must share phase and builder kind",
        ));
    }
    Ok(Some((first.phase, build_request_kind(first))))
}

pub(super) fn empty_blocked_assets() -> Arc<Vec<String>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<String>>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

/// Produces the one batch-level visibility hint shared by all requests.
/// The list is memoized in the visibility, so equal batch contexts share
/// one `Arc` and an unchanged hint is a pointer comparison.
pub(super) fn batch_blocked_assets(
    requests: &[BuildRequest],
    visibility: &AssetVisibility,
    deleted_overlay: &BTreeSet<String>,
) -> io::Result<Arc<Vec<String>>> {
    let Some((phase, kind)) = batch_context(requests)? else {
        return Ok(empty_blocked_assets());
    };
    Ok(visibility.blocked_assets_cached(phase, kind, deleted_overlay))
}

/// Projects the post-process blocked-assets union (`post_process_outputs` and
/// `deleted_overlay`) onto the batch's primary inputs in sorted, deduplicated
/// order.
pub(super) fn post_process_blocked_assets(
    requests: &[BuildRequest],
    phase: u32,
    visibility: &AssetVisibility,
    deleted_overlay: &BTreeSet<String>,
) -> Arc<Vec<String>> {
    static EMPTY_DELETED: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
    let base = visibility.blocked_assets_cached(
        phase,
        BuilderKind::PostProcess,
        EMPTY_DELETED.get_or_init(BTreeSet::new),
    );
    if deleted_overlay.is_empty() && base.is_empty() {
        return empty_blocked_assets();
    }
    let mut projected: Vec<String> = requests
        .iter()
        .filter(|request| {
            deleted_overlay.contains(&request.input) || base.binary_search(&request.input).is_ok()
        })
        .map(|request| request.input.clone())
        .collect();
    if projected.is_empty() {
        return empty_blocked_assets();
    }
    projected.sort();
    projected.dedup();
    Arc::new(projected)
}

/// Forms the v1 JSON representation used only to report comparison size in
/// diagnostics; build responses themselves require the binary capability.
fn json_build_result_value(result: &BuildResult) -> io::Result<Value> {
    let mut value = serde_json::to_value(result).map_err(io::Error::other)?;
    let object = value.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "build result did not serialize to an object",
        )
    })?;
    object.insert("v".to_owned(), json!(1));
    Ok(value)
}

/// Measures the hypothetical length-prefixed JSON frame without sending it.
pub(super) fn json_build_result_frame_size(result: &BuildResult) -> io::Result<u64> {
    let value = json_build_result_value(result)?;
    let payload = serde_json::to_vec(&value).map_err(io::Error::other)?;
    Ok((payload.len() + 4) as u64)
}

/// Measures the hypothetical batch JSON frame for diagnostic comparison only.
pub(super) fn json_build_batch_result_frame_size(
    id: u64,
    results: &[BuildResult],
) -> io::Result<u64> {
    let results = results
        .iter()
        .map(json_build_result_value)
        .collect::<io::Result<Vec<_>>>()?;
    let value = json!({
        "v": 1,
        "type": "build_batch_result",
        "id": id,
        "results": results,
    });
    let payload = serde_json::to_vec(&value).map_err(io::Error::other)?;
    Ok((payload.len() + 4) as u64)
}
