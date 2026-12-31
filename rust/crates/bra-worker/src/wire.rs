use super::overlay_blob::{OverlayBlobEntry, OverlayBlobMetadata};
use super::request::{
    BuildRequest, batch_blocked_assets, batch_context, empty_blocked_assets,
    post_process_blocked_assets,
};
use bra_model::builder::BuilderKind;
use bra_model::protocol::{encode_frame_into_buffer, write_frame_buffered};
use bra_model::visibility::AssetVisibility;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::sync::Arc;

/// One unit's answer to an ADR 0056 preflight query. Either field is
/// `None` when the worker could not produce it for the unit's current
/// content; the frontend treats missing evidence as content-keyed.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize)]
pub struct ApiUnitEvidence {
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub deps: Option<Vec<String>>,
}

/// Decodes one unit's preflight answer; malformed evidence is discarded whole
/// so a truncated dependency list can never waive an action.
pub(super) fn decode_api_unit_evidence(value: &Value) -> ApiUnitEvidence {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// Transport state belongs to one worker connection. Resets and single builds
/// do not replace the last batch list; initialization starts a fresh context.
#[derive(Default)]
pub(super) struct BlockedAssetsCache {
    last: Option<Arc<Vec<String>>>,
    /// Inputs that produced `last`: visibility identity, batch context,
    /// and a snapshot of the deleted overlay. The deleted set can hold
    /// tens of thousands of assets, so it is snapshotted once per change
    /// and compared by set equality instead of being cloned and hashed
    /// into a cache key for every batch.
    last_input: Option<BlockedAssetsInput>,
}

/// Inputs that produced a connection's last blocked-assets list.
type BlockedAssetsInput = (u64, Option<(u32, BuilderKind)>, Arc<BTreeSet<String>>);

impl BlockedAssetsCache {
    pub(super) fn forget_last(&mut self) {
        self.last = None;
        self.last_input = None;
    }

    /// Decides the visibility hint for one batch. When the inputs match
    /// the last sent hint, the worker reuses its copy; otherwise the
    /// candidate list comes from the visibility's memoization, so an
    /// identical list under a changed input is still detected by pointer
    /// identity.
    pub(super) fn prepare(
        &mut self,
        requests: &[BuildRequest],
        visibility: &AssetVisibility,
        deleted_overlay: &BTreeSet<String>,
    ) -> io::Result<(Arc<Vec<String>>, bool)> {
        let context = batch_context(requests)?;
        if let Some((phase, BuilderKind::PostProcess)) = context {
            // Post-process actions gate non-primary reads before consulting
            // the hint, and the Rust asset RPC applies full visibility and
            // deletion checks independently. Project onto the batch's primary
            // inputs and clear `last_input` so a following normal batch
            // recomputes its full list rather than reusing a projected one.
            let assets = post_process_blocked_assets(requests, phase, visibility, deleted_overlay);
            self.last_input = None;
            return Ok(self.prepare_list(assets));
        }
        if self.last.is_some()
            && self
                .last_input
                .as_ref()
                .is_some_and(|(id, last_context, deleted)| {
                    *id == visibility.id()
                        && *last_context == context
                        && (context.is_none() || deleted.as_ref() == deleted_overlay)
                })
        {
            return Ok((empty_blocked_assets(), true));
        }
        let assets = batch_blocked_assets(requests, visibility, deleted_overlay)?;
        let prepared = self.prepare_list(assets);
        // Reuse the previous snapshot when only the visibility or context
        // changed; cloning a huge deleted set per change is the cost this
        // cache exists to avoid. An empty context ignores the overlay.
        let deleted_snapshot = match &self.last_input {
            Some((_, _, previous)) if previous.as_ref() == deleted_overlay => Arc::clone(previous),
            _ if context.is_none() => Arc::new(BTreeSet::new()),
            _ => Arc::new(deleted_overlay.clone()),
        };
        self.last_input = Some((visibility.id(), context, deleted_snapshot));
        Ok(prepared)
    }

    /// Records `assets` as the last sent list, or reports reuse when it is
    /// the identical list.
    pub(super) fn prepare_list(&mut self, assets: Arc<Vec<String>>) -> (Arc<Vec<String>>, bool) {
        // Pointer identity is the fast path; content equality covers a
        // fresh visibility (next watch build) or an evicted memo entry
        // producing the same list, which would otherwise resend in full.
        if self
            .last
            .as_ref()
            .is_some_and(|last| Arc::ptr_eq(last, &assets) || last.as_slice() == assets.as_slice())
        {
            return (empty_blocked_assets(), true);
        }
        self.last = Some(Arc::clone(&assets));
        (assets, false)
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Serializes interned `overlay_blob.index` entries as a JSON object in their
/// original contiguous-offset order.
pub(super) struct OrderedOverlayIndex<'a>(Vec<(String, &'a OverlayBlobEntry)>);

impl serde::Serialize for OrderedOverlayIndex<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, entry) in &self.0 {
            map.serialize_entry(key, entry)?;
        }
        map.end()
    }
}

/// Assigns per-connection dictionary indexes for one outgoing message,
/// recording newly introduced ids for `asset_dict_add` (ADR 0053).
pub(super) struct AssetInterner<'a> {
    dictionary: &'a mut Vec<String>,
    index: &'a mut HashMap<String, u32>,
    pub(super) additions: Vec<String>,
}

impl AssetInterner<'_> {
    pub(super) fn new<'a>(
        dictionary: &'a mut Vec<String>,
        index: &'a mut HashMap<String, u32>,
    ) -> AssetInterner<'a> {
        AssetInterner {
            dictionary,
            index,
            additions: Vec::new(),
        }
    }

    pub(super) fn intern(&mut self, asset: &str) -> u32 {
        if let Some(&existing) = self.index.get(asset) {
            return existing;
        }
        let fresh = self.dictionary.len() as u32;
        self.dictionary.push(asset.to_owned());
        self.index.insert(asset.to_owned(), fresh);
        self.additions.push(asset.to_owned());
        fresh
    }

    pub(super) fn intern_list(&mut self, assets: &[String]) -> Vec<u32> {
        assets.iter().map(|asset| self.intern(asset)).collect()
    }

    fn intern_overlay_index<'a>(
        &mut self,
        index: &'a BTreeMap<String, OverlayBlobEntry>,
    ) -> OrderedOverlayIndex<'a> {
        OrderedOverlayIndex(
            index
                .iter()
                .map(|(asset, entry)| (self.intern(asset).to_string(), entry))
                .collect(),
        )
    }
}

/// Batch-level fields shared by every request in a batch (ADR 0052).
#[derive(serde::Serialize)]
pub(super) struct BatchSharedWire<'a> {
    builder: &'a str,
    phase: u32,
    kind: &'a str,
    part_phase_index: Option<u32>,
    instance_key: &'a str,
    is_root: bool,
    #[serde(skip_serializing_if = "is_false")]
    api_cutoff: bool,
}

#[derive(serde::Serialize)]
pub(super) struct BatchSharedRequestWire<'a> {
    id: u64,
    input: u32,
    allowed_outputs: Vec<u32>,
    options: &'a serde_json::Map<String, Value>,
    triggers: &'a [bra_model::builder::BuilderTrigger],
    #[serde(skip_serializing_if = "Option::is_none")]
    traceparent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    otel_report_id: Option<u64>,
}

/// Always-interned `build_batch` envelope.
#[derive(serde::Serialize)]
pub(super) struct BatchWire<'a> {
    pub(super) v: u32,
    #[serde(rename = "type")]
    pub(super) message_type: &'a str,
    pub(super) id: u64,
    pub(super) asset_dict_add: Vec<String>,
    pub(super) blocked_assets: Vec<u32>,
    pub(super) blocked_assets_reuse: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) shared: Option<BatchSharedWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) asset_digests: Option<BTreeMap<String, Option<String>>>,
    pub(super) requests: &'a [BatchSharedRequestWire<'a>],
}

/// Single `build` envelope used by the lazy/nested path (always plain strings).
#[derive(serde::Serialize)]
pub(super) struct BuildWire<'a> {
    pub(super) v: u32,
    #[serde(rename = "type")]
    pub(super) message_type: &'a str,
    pub(super) id: u64,
    pub(super) builder: &'a str,
    pub(super) input: &'a str,
    pub(super) kind: &'a str,
    pub(super) allowed_outputs: &'a [String],
    pub(super) options: &'a serde_json::Map<String, Value>,
    pub(super) phase: u32,
    pub(super) part_phase_index: Option<u32>,
    pub(super) instance_key: &'a str,
    pub(super) is_root: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub(super) api_cutoff: bool,
    pub(super) blocked_assets: &'a [String],
    pub(super) triggers: &'a [bra_model::builder::BuilderTrigger],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) traceparent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) otel_report_id: Option<u64>,
}

#[derive(serde::Serialize)]
pub(super) struct OverlayBlobWire<'a> {
    pub(super) path: Option<&'a Path>,
    pub(super) length: u64,
    pub(super) index: OrderedOverlayIndex<'a>,
}

pub(super) struct ResetDeltaFields<'a> {
    pub(super) epoch: u64,
    pub(super) base: u64,
    pub(super) target: u64,
    pub(super) released_sources: &'a [String],
    pub(super) released_cache: &'a [String],
}

#[derive(serde::Serialize)]
pub(super) struct ResetResolverWire<'a> {
    pub(super) v: u32,
    #[serde(rename = "type")]
    pub(super) message_type: &'a str,
    pub(super) id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) epoch: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) base: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) target: Option<u64>,
    pub(super) asset_dict_add: Vec<String>,
    pub(super) updated_sources: Vec<u32>,
    pub(super) deleted_sources: Vec<u32>,
    pub(super) updated_cache: Vec<u32>,
    pub(super) deleted_cache: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) released_sources: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) released_cache: Option<Vec<u32>>,
    pub(super) incremental: bool,
    pub(super) overlay_blob: Option<OverlayBlobWire<'a>>,
}

/// Computes the `asset_digests` delta (updates and `None` removals) between
/// what this connection has already sent and the current build's staged map.
pub(super) fn compute_asset_digest_delta(
    sent: &HashMap<String, String>,
    staged: Option<&BTreeMap<String, String>>,
) -> Vec<(String, Option<String>)> {
    let Some(staged) = staged else {
        return Vec::new();
    };
    let mut delta = Vec::new();
    for (asset, digest) in staged {
        if sent.get(asset) != Some(digest) {
            delta.push((asset.clone(), Some(digest.clone())));
        }
    }
    for asset in sent.keys() {
        if !staged.contains_key(asset) {
            delta.push((asset.clone(), None));
        }
    }
    delta
}

/// Memoizes the empty asset-digest delta for one connection.
///
/// The staged digest map is fixed for a build and the sent record mirrors
/// it after the first delivered delta, yet the delta is consulted on every
/// package switch and batch send: rescanning both maps each time costs
/// more than the switch work it accompanies. Once a scan finds no delta,
/// the staged map it proved current is remembered (the `Arc` itself, so a
/// later staged map can never alias a dropped one) and the delta answers
/// empty until a different map is staged or the sent record is reset.
#[derive(Default)]
pub(super) struct AssetDigestSync {
    synced: Option<std::sync::Arc<BTreeMap<String, String>>>,
}

impl AssetDigestSync {
    pub(super) fn delta(
        &mut self,
        sent: &HashMap<String, String>,
        staged: Option<&std::sync::Arc<BTreeMap<String, String>>>,
    ) -> Vec<(String, Option<String>)> {
        if let (Some(staged), Some(synced)) = (staged, &self.synced)
            && std::sync::Arc::ptr_eq(staged, synced)
        {
            return Vec::new();
        }
        let delta = compute_asset_digest_delta(sent, staged.map(|map| map.as_ref()));
        if delta.is_empty() {
            self.synced = staged.cloned();
        }
        delta
    }

    /// Forgets the proven-current map; call when the sent record resets.
    pub(super) fn reset(&mut self) {
        self.synced = None;
    }
}

/// Undoes dictionary additions at or after `checkpoint` after a failed send.
pub(super) fn rollback_asset_dictionary(
    dictionary: &mut Vec<String>,
    index: &mut HashMap<String, u32>,
    checkpoint: usize,
) {
    for asset in &dictionary[checkpoint..] {
        index.remove(asset);
    }
    dictionary.truncate(checkpoint);
}

fn telemetry_contexts_with(
    count: usize,
    mut provider: impl FnMut() -> Option<(String, u64)>,
) -> Vec<(Option<String>, Option<u64>)> {
    let mut first_context = provider();
    let inject = first_context.is_some();
    (0..count)
        .map(|_| {
            if inject {
                match first_context.take().or_else(&mut provider) {
                    Some((parent, report_id)) => (Some(parent), Some(report_id)),
                    None => (None, None),
                }
            } else {
                (None, None)
            }
        })
        .collect()
}

pub(super) fn batch_shared_request_wires_with<'a>(
    requests: &'a [BuildRequest],
    interner: &mut AssetInterner<'_>,
    provider: impl FnMut() -> Option<(String, u64)>,
) -> Vec<BatchSharedRequestWire<'a>> {
    let contexts = telemetry_contexts_with(requests.len(), provider);
    requests
        .iter()
        .enumerate()
        .zip(contexts)
        .map(
            |((index, request), (traceparent, otel_report_id))| BatchSharedRequestWire {
                id: index as u64,
                input: interner.intern(&request.input),
                allowed_outputs: interner.intern_list(&request.outputs),
                options: &request.options,
                triggers: &request.triggers,
                traceparent,
                otel_report_id,
            },
        )
        .collect()
}

/// Returns the batch-level shared metadata for any non-empty uniform batch,
/// or errors if a batch mixes builder metadata across requests.
pub(super) fn batch_shared_fields(
    requests: &[BuildRequest],
) -> io::Result<Option<BatchSharedWire<'_>>> {
    let Some(first) = requests.first() else {
        return Ok(None);
    };
    let uniform = requests.iter().all(|request| {
        request.builder == first.builder
            && request.phase == first.phase
            && request.post_process == first.post_process
            && request.part_phase_index == first.part_phase_index
            && request.instance_key == first.instance_key
            && request.is_root == first.is_root
            && request.api_cutoff == first.api_cutoff
    });
    if !uniform {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "build_batch requests must share builder metadata",
        ));
    }
    Ok(Some(BatchSharedWire {
        builder: &first.builder,
        phase: first.phase,
        kind: if first.post_process {
            "post_process"
        } else {
            "normal"
        },
        part_phase_index: first.part_phase_index,
        instance_key: &first.instance_key,
        is_root: first.is_root,
        api_cutoff: first.api_cutoff,
    }))
}

pub(super) fn build_wire<'a>(
    id: u64,
    request: &'a BuildRequest,
    blocked_assets: &'a [String],
) -> BuildWire<'a> {
    let (traceparent, otel_report_id) = match bra_telemetry::request_context() {
        Some((parent, report_id)) => (Some(parent), Some(report_id)),
        None => (None, None),
    };
    BuildWire {
        v: 1,
        message_type: "build",
        id,
        builder: &request.builder,
        input: &request.input,
        kind: if request.post_process {
            "post_process"
        } else {
            "normal"
        },
        allowed_outputs: &request.outputs,
        options: &request.options,
        phase: request.phase,
        part_phase_index: request.part_phase_index,
        instance_key: &request.instance_key,
        is_root: request.is_root,
        api_cutoff: request.api_cutoff,
        blocked_assets,
        triggers: &request.triggers,
        traceparent,
        otel_report_id,
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn emit_batch_frame<W: io::Write>(
    writer: Option<&mut W>,
    buffer: &mut Vec<u8>,
    id: u64,
    requests: &[BuildRequest],
    blocked_assets: &[String],
    blocked_assets_reuse: bool,
    digest_delta: &[(String, Option<String>)],
    interner: &mut AssetInterner<'_>,
) -> io::Result<usize> {
    let shared = batch_shared_fields(requests)?;
    // Preserve exact interning order: blocked_assets -> asset_digests -> requests.
    let blocked = interner.intern_list(blocked_assets);
    let asset_digests = (!digest_delta.is_empty()).then(|| {
        digest_delta
            .iter()
            .map(|(asset, digest)| (interner.intern(asset).to_string(), digest.clone()))
            .collect::<BTreeMap<_, _>>()
    });
    let wires = batch_shared_request_wires_with(requests, interner, bra_telemetry::request_context);
    let wire = BatchWire {
        v: 1,
        message_type: "build_batch",
        id,
        asset_dict_add: std::mem::take(&mut interner.additions),
        blocked_assets: blocked,
        blocked_assets_reuse,
        shared,
        asset_digests,
        requests: &wires,
    };
    match writer {
        Some(writer) => write_frame_buffered(writer, &wire, buffer),
        None => encode_frame_into_buffer(&wire, buffer),
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn reset_resolver_wire<'a>(
    id: u64,
    updated_sources: &'a [String],
    deleted_sources: &'a [String],
    updated_cache: &'a [String],
    deleted_cache: &'a [String],
    delta: Option<ResetDeltaFields<'a>>,
    incremental: bool,
    overlay_blob: Option<&'a OverlayBlobMetadata>,
    interner: &mut AssetInterner<'_>,
) -> ResetResolverWire<'a> {
    // Preserve exact interning order: updated_sources -> deleted_sources ->
    // updated_cache -> deleted_cache -> (released_sources -> released_cache) ->
    // overlay_blob.index.
    let updated_sources = interner.intern_list(updated_sources);
    let deleted_sources = interner.intern_list(deleted_sources);
    let updated_cache = interner.intern_list(updated_cache);
    let deleted_cache = interner.intern_list(deleted_cache);
    let (epoch, base, target, released_sources, released_cache) = match delta {
        Some(delta) => (
            Some(delta.epoch),
            Some(delta.base),
            Some(delta.target),
            Some(interner.intern_list(delta.released_sources)),
            Some(interner.intern_list(delta.released_cache)),
        ),
        None => (None, None, None, None, None),
    };
    let overlay_blob = overlay_blob.map(|blob| OverlayBlobWire {
        path: blob.path.as_deref(),
        length: blob.length,
        index: interner.intern_overlay_index(&blob.index),
    });
    ResetResolverWire {
        v: 1,
        message_type: "reset_resolver",
        id,
        epoch,
        base,
        target,
        asset_dict_add: std::mem::take(&mut interner.additions),
        updated_sources,
        deleted_sources,
        updated_cache,
        deleted_cache,
        released_sources,
        released_cache,
        incremental,
        overlay_blob,
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn write_reset_frame<W: io::Write>(
    writer: &mut W,
    buffer: &mut Vec<u8>,
    id: u64,
    updated_sources: &[String],
    deleted_sources: &[String],
    updated_cache: &[String],
    deleted_cache: &[String],
    delta: Option<ResetDeltaFields<'_>>,
    incremental: bool,
    overlay_blob: Option<&OverlayBlobMetadata>,
    interner: &mut AssetInterner<'_>,
) -> io::Result<usize> {
    let wire = reset_resolver_wire(
        id,
        updated_sources,
        deleted_sources,
        updated_cache,
        deleted_cache,
        delta,
        incremental,
        overlay_blob,
        interner,
    );
    write_frame_buffered(writer, &wire, buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn api_unit_evidence_discards_malformed_replies() {
        assert_eq!(
            decode_api_unit_evidence(&json!({"fingerprint": "fp", "deps": ["a", "b"]})),
            ApiUnitEvidence {
                fingerprint: Some("fp".into()),
                deps: Some(vec!["a".into(), "b".into()]),
            }
        );
        for malformed in [
            json!({"fingerprint": null, "deps": null}),
            json!(null),
            json!({"fingerprint": "fp", "deps": ["a", 1]}),
            json!({"fingerprint": 1, "deps": []}),
            json!({"fingerprint": "fp", "deps": "a"}),
        ] {
            assert_eq!(
                decode_api_unit_evidence(&malformed),
                ApiUnitEvidence::default()
            );
        }
    }
}
