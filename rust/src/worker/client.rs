use super::asset_request::AssetRequest;
use super::asset_rpc::{AssetRpcContext, batch_asset_request_context};
use super::overlay_blob::OverlayBlobMetadata;
use super::request::{
    BuildRequest, json_build_batch_result_frame_size, json_build_result_frame_size,
};
use super::wire::{
    ApiUnitEvidence, AssetInterner, BlockedAssetsCache, PlainAssetIds, ResetDeltaFields,
    batch_shared_fields, compute_asset_digest_delta, decode_api_unit_evidence,
    encode_batch_frame_into_buffer, rollback_asset_dictionary, write_batch_frame,
    write_reset_frame,
};
use crate::protocol::{
    BINARY_BUILD_RESULT_MAGIC, BinaryFrame, BuildBatchResultCollector, BuildResult,
    IPC_BUFFER_CAPACITY, IncomingFrame, IncomingRawFrame, decode_build_batch_result_frame,
    read_message_with_size_buffered, read_raw_message_with_size_buffered, reset_retained_buffer,
    write_binary_frame_buffered, write_frame_buffered,
};
use crate::visibility::AssetVisibility;
use crate::worker_kernel::WorkerArtifact;
use crate::workspace::Workspace;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

const BINARY_READ_CAPABILITY: &str = "asset-rpc-binary-read-v1";
const BINARY_BUILD_RESULT_CAPABILITY: &str = "build-result-binary-v1";
const OPTIONAL_BUILD_CAPABILITY: &str = "optional-builder-demand-v1";
const OVERLAY_BLOB_CAPABILITY: &str = "reset-overlay-blob-v1";
const SHARED_BLOCKED_ASSETS_CAPABILITY: &str = "shared-blocked-assets-v1";
const BATCH_SHARED_FIELDS_CAPABILITY: &str = "batch-shared-fields-v1";
const ASSET_ID_INTERNING_CAPABILITY: &str = "asset-id-interning-v1";
const ASSET_DIGESTS_CAPABILITY: &str = "asset-digests-v1";
const API_FINGERPRINTS_CAPABILITY: &str = "api-fingerprints-v1";
const SET_PACKAGE_CAPABILITY: &str = "set-package-v1";
const PACKAGE_SWITCH_PRESERVE_STATE_CAPABILITY: &str = "package-switch-preserve-state-v1";
pub(super) const WORKSPACE_RESET_DELTA_CAPABILITY: &str = "workspace-reset-delta-v1";
const ASSET_REQUEST_PREFIX: &[u8] = br#"{"v":1,"type":"asset_request","#;

pub(super) struct WorkspaceResetDeltaRequest<'a> {
    pub(super) epoch: u64,
    pub(super) base: u64,
    pub(super) target: u64,
    pub(super) updated_sources: &'a [String],
    pub(super) deleted_sources: &'a [String],
    pub(super) updated_cache: &'a [String],
    pub(super) deleted_cache: &'a [String],
    pub(super) released_sources: &'a [String],
    pub(super) released_cache: &'a [String],
    pub(super) incremental: bool,
    pub(super) overlay_blob: &'a OverlayBlobMetadata,
}

/// In-flight workspace delta reset waiting for the worker's matching ACK.
pub(super) struct PendingReset {
    id: u64,
    epoch: u64,
    target: u64,
    started: Instant,
    _wall: crate::wall::Span,
}

/// A serialized `build_batch` IPC frame held in memory until the preceding
/// reset ACK arrives. Consumed by value on either delivery or discard so its
/// dictionary rollback happens at most once.
pub(super) struct PreparedBatchFrame {
    id: u64,
    bytes: Vec<u8>,
    digest_delta: Vec<(String, Option<String>)>,
    dictionary_checkpoint: usize,
    wall: Option<crate::wall::Span>,
}

#[cfg(test)]
impl PreparedBatchFrame {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

pub(super) enum AssetRpcFrame {
    AssetRequest(AssetRequest),
    Json(Value),
    Binary(BinaryFrame),
}

/// Distinguishes a path to a Dart source script from a package executable name
/// so the launcher can select the correct Dart invocation form.
pub(super) fn is_worker_script(worker_executable: &str) -> bool {
    let path = Path::new(worker_executable);
    path.is_absolute() || path.extension().and_then(|extension| extension.to_str()) == Some("dart")
}

/// Owns one child process and its framed stdin/stdout streams. The protocol
/// reserves stdout for IPC; worker diagnostics are inherited from stderr.
pub struct WorkerClient {
    pub(super) shared_parts_capable: bool,
    pub(super) batch_shared_fields_capable: bool,
    pub(super) asset_interning_capable: bool,
    /// Per-connection asset-id dictionary for `asset-id-interning-v1`; the
    /// worker mirrors it by appending each message's `asset_dict_add` list.
    /// Initialization starts a fresh dictionary on both sides.
    pub(super) asset_dictionary: Vec<String>,
    pub(super) asset_dictionary_index: HashMap<String, u32>,
    pub(super) asset_digests_capable: bool,
    /// Digests the worker on this connection has been sent, asset id to bare
    /// SHA-256 hex (`asset-digests-v1`, ADR 0054). Batch messages carry only
    /// the delta against this map; initialization clears it.
    pub(super) sent_asset_digests: HashMap<String, String>,
    /// The current build's full digest map, staged by the pool. The next
    /// batch computes its delta from this map; staging a newer build's map
    /// replaces it wholesale.
    pub(super) staged_asset_digests: Option<std::sync::Arc<BTreeMap<String, String>>>,
    pub(super) blocked_assets_cache: BlockedAssetsCache,
    /// Reusable serialization buffer for outgoing IPC frames.
    pub(super) send_buffer: Vec<u8>,
    /// Reusable payload buffer for incoming IPC frames.
    recv_buffer: Vec<u8>,
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
    pub(super) next_id: u64,
    pub(super) metrics: WorkerClientMetrics,
    /// Resolver dependency edges reported with this client's batch or single results.
    pub(super) dep_graph: BTreeMap<String, Vec<String>>,
    pub(super) api_fingerprints_capable: bool,
    // Acknowledged package shared by ordinary, prepared, and demand batch spans.
    trace_package: Option<String>,
    pub(super) set_package_capable: bool,
    pub(super) package_switch_preserve_state_capable: bool,
    pub(super) workspace_reset_delta_capable: bool,
    /// Per-connection workspace reset epoch; incremented on initialize and
    /// non-preserved set_package so every fresh package context starts from
    /// base id 0.
    pub(super) reset_epoch: u64,
    /// Unit API fingerprints reported with this client's results
    /// (ADR 0056); a `None` value marks a unit whose fingerprint is
    /// unavailable.
    pub(super) api_fingerprints: BTreeMap<String, Option<crate::protocol::ApiFingerprintRecord>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct WorkerClientMetrics {
    pub(crate) worker_start_us: u64,
    pub(crate) worker_initialize_us: u64,
    pub(crate) worker_package_switch_us: u64,
    pub(crate) worker_reset_us: u64,
    pub(crate) resolver_reset_us: u64,
    pub(crate) build_us: u64,
    pub(crate) asset_rpc_us: u64,
    pub(crate) ipc_frames_sent: u64,
    pub(crate) ipc_frames_received: u64,
    pub(crate) ipc_bytes_sent: u64,
    pub(crate) ipc_bytes_received: u64,
    pub(crate) build_result_frames: u64,
    pub(crate) build_result_bytes: u64,
    pub(crate) build_result_json_bytes: u64,
    pub(crate) batch_pre_encoded: u64,
    pub(crate) batch_pre_encode_us: u64,
    pub(crate) asset_requests: u64,
    pub(crate) read_requests: u64,
    pub(crate) read_bytes: u64,
    pub(crate) binary_read_responses: u64,
    pub(crate) path_read_responses: u64,
    pub(crate) can_read_requests: u64,
    pub(crate) find_assets_requests: u64,
    pub(crate) find_assets_results: u64,
    pub(crate) list_visible_assets_requests: u64,
    pub(crate) list_visible_assets_results: u64,
    pub(crate) resolve_assets_requests: u64,
    pub(crate) resolve_assets_results: u64,
}

impl WorkerClientMetrics {
    pub(super) fn add(&mut self, other: Self) {
        self.worker_start_us += other.worker_start_us;
        self.worker_initialize_us += other.worker_initialize_us;
        self.worker_package_switch_us += other.worker_package_switch_us;
        self.worker_reset_us += other.worker_reset_us;
        self.resolver_reset_us += other.resolver_reset_us;
        self.build_us += other.build_us;
        self.asset_rpc_us += other.asset_rpc_us;
        self.ipc_frames_sent += other.ipc_frames_sent;
        self.ipc_frames_received += other.ipc_frames_received;
        self.ipc_bytes_sent += other.ipc_bytes_sent;
        self.ipc_bytes_received += other.ipc_bytes_received;
        self.build_result_frames += other.build_result_frames;
        self.build_result_bytes += other.build_result_bytes;
        self.build_result_json_bytes += other.build_result_json_bytes;
        self.batch_pre_encoded += other.batch_pre_encoded;
        self.batch_pre_encode_us += other.batch_pre_encode_us;
        self.asset_requests += other.asset_requests;
        self.read_requests += other.read_requests;
        self.read_bytes += other.read_bytes;
        self.binary_read_responses += other.binary_read_responses;
        self.path_read_responses += other.path_read_responses;
        self.can_read_requests += other.can_read_requests;
        self.find_assets_requests += other.find_assets_requests;
        self.find_assets_results += other.find_assets_results;
        self.list_visible_assets_requests += other.list_visible_assets_requests;
        self.list_visible_assets_results += other.list_visible_assets_results;
        self.resolve_assets_requests += other.resolve_assets_requests;
        self.resolve_assets_results += other.resolve_assets_results;
    }
}

impl WorkerClient {
    /// Starts one worker in the workspace root with piped IPC and inherited
    /// diagnostics. Spawn and pipe setup errors propagate before a client is
    /// returned; dropping a returned client terminates and reaps its child.
    pub fn start(
        root: &Path,
        dart_binary: &str,
        worker_executable: &str,
        worker_artifact: &WorkerArtifact,
    ) -> io::Result<Self> {
        let _wall = crate::wall::Span::new("worker_spawn");
        let started = Instant::now();
        let mut command = match worker_artifact {
            WorkerArtifact::Aot(executable) => Command::new(executable),
            WorkerArtifact::Kernel(kernel) => {
                let mut command = Command::new(dart_binary);
                let package_config = crate::runner_compatibility::package_config(root)?;
                command
                    .arg(format!("--packages={}", package_config.display()))
                    .arg(kernel);
                command
            }
            WorkerArtifact::Script => {
                let mut command = Command::new(dart_binary);
                if is_worker_script(worker_executable) {
                    command
                        .arg(format!(
                            "--packages={}",
                            crate::runner_compatibility::package_config(root)?.display()
                        ))
                        .arg(worker_executable);
                } else {
                    command.args(["--suppress-analytics", "run", worker_executable]);
                }
                command
            }
        };
        let mut child = command
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = BufWriter::with_capacity(
            IPC_BUFFER_CAPACITY,
            child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("worker stdin unavailable"))?,
        );
        let output = BufReader::with_capacity(
            IPC_BUFFER_CAPACITY,
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("worker stdout unavailable"))?,
        );
        Ok(Self {
            child,
            input,
            output,
            next_id: 1,
            metrics: WorkerClientMetrics {
                worker_start_us: started.elapsed().as_micros() as u64,
                ..WorkerClientMetrics::default()
            },
            dep_graph: BTreeMap::new(),
            api_fingerprints_capable: false,
            trace_package: None,
            set_package_capable: false,
            package_switch_preserve_state_capable: false,
            workspace_reset_delta_capable: false,
            reset_epoch: 0,
            api_fingerprints: BTreeMap::new(),
            shared_parts_capable: false,
            batch_shared_fields_capable: false,
            asset_interning_capable: false,
            asset_dictionary: Vec::new(),
            asset_dictionary_index: HashMap::new(),
            asset_digests_capable: false,
            sent_asset_digests: HashMap::new(),
            staged_asset_digests: None,
            blocked_assets_cache: BlockedAssetsCache::default(),
            send_buffer: Vec::new(),
            recv_buffer: Vec::new(),
        })
    }

    /// Performs the versioned handshake and enforces the capabilities required
    /// by this execution path. A stale or partial worker is rejected before
    /// build requests can rely on binary results, asset RPC, or reset blobs.
    pub fn initialize(
        &mut self,
        root: &Path,
        package: &str,
        phase_count: usize,
        requires_optional_builder: bool,
        input_restrictions: &BTreeMap<String, Vec<String>>,
        retained_output_guard: bool,
    ) -> io::Result<()> {
        let _wall = self.wall_span("worker_initialize", None);
        let started = Instant::now();
        let id = self.next_id();
        self.send(&json!({
            "v": 1,
            "type": "initialize",
            "accelerator_version": env!("CARGO_PKG_VERSION"),
            "id": id,
            "root": root,
            "package": package,
            "phase_count": phase_count,
            "input_restrictions": input_restrictions,
            "resolver_mode": "dart_local",
            "retained_output_guard": retained_output_guard
        }))?;
        let response = self.receive_json()?;
        if response.get("type").and_then(Value::as_str) != Some("initialized") {
            return Err(protocol_error("worker initialization failed", &response));
        }
        validate_initialized(&response, id)?;
        self.blocked_assets_cache =
            BlockedAssetsCache::new(has_capability(&response, "blocked-assets-reuse-v1"));
        self.shared_parts_capable = has_capability(&response, "shared-library-parts-v1");
        self.batch_shared_fields_capable =
            has_capability(&response, BATCH_SHARED_FIELDS_CAPABILITY);
        self.asset_interning_capable = has_capability(&response, ASSET_ID_INTERNING_CAPABILITY);
        self.asset_dictionary.clear();
        self.asset_dictionary_index.clear();
        self.asset_digests_capable = has_capability(&response, ASSET_DIGESTS_CAPABILITY);
        self.api_fingerprints_capable = has_capability(&response, API_FINGERPRINTS_CAPABILITY);
        self.set_package_capable = false;
        self.package_switch_preserve_state_capable = false;
        self.workspace_reset_delta_capable = false;
        self.sent_asset_digests.clear();
        if retained_output_guard && !has_capability(&response, "retained-output-guard-v1") {
            return Err(io::Error::other("worker lacks retained-output-guard-v1"));
        }
        if !has_capability(&response, BINARY_READ_CAPABILITY) {
            return Err(io::Error::other(format!(
                "worker does not support required capability: {BINARY_READ_CAPABILITY}"
            )));
        }
        if !has_capability(&response, BINARY_BUILD_RESULT_CAPABILITY) {
            return Err(io::Error::other(format!(
                "worker does not support required capability: {BINARY_BUILD_RESULT_CAPABILITY}"
            )));
        }
        if requires_optional_builder && !has_capability(&response, OPTIONAL_BUILD_CAPABILITY) {
            return Err(io::Error::other(format!(
                "worker does not support required capability: {OPTIONAL_BUILD_CAPABILITY}"
            )));
        }
        if !has_capability(&response, SHARED_BLOCKED_ASSETS_CAPABILITY) {
            return Err(io::Error::other(format!(
                "worker does not support required capability: {SHARED_BLOCKED_ASSETS_CAPABILITY}"
            )));
        }
        require_overlay_blob_capability(&response)?;
        self.set_package_capable = has_capability(&response, SET_PACKAGE_CAPABILITY);
        self.package_switch_preserve_state_capable =
            has_capability(&response, PACKAGE_SWITCH_PRESERVE_STATE_CAPABILITY);
        self.workspace_reset_delta_capable =
            has_capability(&response, WORKSPACE_RESET_DELTA_CAPABILITY);
        self.reset_epoch += 1;
        self.trace_package = crate::wall::tracing_enabled().then(|| package.to_owned());
        self.metrics.worker_initialize_us += started.elapsed().as_micros() as u64;
        Ok(())
    }

    /// Switches the active root package without discarding connection-scoped
    /// transport state (asset dictionary, digests, and cached blocked assets).
    /// When `preserve_state` is true, requests that the worker retain its
    /// per-build reset/resolver baseline and returns whether the worker
    /// acknowledged preservation; otherwise omits the field and performs a
    /// legacy full per-build reset.
    pub fn set_package(&mut self, package: &str, preserve_state: bool) -> io::Result<bool> {
        let _wall = self.wall_span("worker_package_switch", None);
        let started = Instant::now();
        let id = self.next_id();
        let delta = self.asset_digest_delta();
        let mut message = json!({
            "v": 1,
            "type": "set_package",
            "id": id,
            "package": package,
        });
        if preserve_state {
            message["preserve_state"] = json!(true);
        }
        if !delta.is_empty() {
            let asset_digests = delta
                .iter()
                .map(|(asset, digest)| (asset.clone(), digest.clone()))
                .collect::<BTreeMap<String, Option<String>>>();
            message["asset_digests"] = json!(asset_digests);
        }
        self.send(&message)?;
        let response = self.receive_json()?;
        if response.get("type").and_then(Value::as_str) != Some("package_set")
            || response.get("id").and_then(Value::as_u64) != Some(id)
            || response.get("package").and_then(Value::as_str) != Some(package)
        {
            return Err(protocol_error("worker package switch failed", &response));
        }
        let preserved = if preserve_state {
            match response.get("preserve_state").and_then(Value::as_bool) {
                Some(preserved) => preserved,
                None => {
                    return Err(protocol_error(
                        "worker package switch missing or invalid preserve_state",
                        &response,
                    ));
                }
            }
        } else {
            false
        };
        self.trace_package = crate::wall::tracing_enabled().then(|| package.to_owned());
        self.apply_asset_digest_delta(&delta);
        if !preserved {
            self.reset_epoch += 1;
        }
        // Keep asset_dictionary, sent_asset_digests, blocked_assets_cache, and
        // capability flags intact; when Dart did not preserve build state, the
        // reset epoch advances so the next delta starts from base 0.
        self.metrics.worker_package_switch_us += started.elapsed().as_micros() as u64;
        Ok(preserved)
    }

    /// Resets worker-local build state and requires an acknowledgement carrying
    /// the request ID; a mismatched reply is a protocol error.
    pub fn reset(&mut self) -> io::Result<()> {
        let _wall = self.wall_span("worker_reset", None);
        let started = Instant::now();
        let id = self.next_id();
        self.send(&json!({
            "v": 1,
            "type": "reset",
            "id": id,
        }))?;
        let response = self.receive_json()?;
        if response.get("type").and_then(Value::as_str) != Some("reset")
            || response.get("id").and_then(Value::as_u64) != Some(id)
        {
            return Err(protocol_error("worker reset failed", &response));
        }
        self.metrics.worker_reset_us += started.elapsed().as_micros() as u64;
        Ok(())
    }

    /// Sends source/cache deltas and the overlay transport descriptor, then
    /// awaits the matching reset reply. The caller owns the descriptor's bytes
    /// until this method returns; transport and protocol failures propagate.
    pub(super) fn reset_resolver(
        &mut self,
        updated_sources: &[String],
        deleted_sources: &[String],
        updated_cache: &[String],
        deleted_cache: &[String],
        incremental: bool,
        overlay_blob: Option<&OverlayBlobMetadata>,
    ) -> io::Result<()> {
        let _wall = self.wall_span("worker_resolver_reset", None);
        let started = Instant::now();
        let id = self.next_id();
        let encoding = self.wall_span("reset_encode_send", Some(id));
        self.send_reset_resolver(
            id,
            updated_sources,
            deleted_sources,
            updated_cache,
            deleted_cache,
            None,
            incremental,
            overlay_blob,
        )?;
        drop(encoding);
        let receive = self.wall_span("reset_receive", Some(id));
        let response = self.receive_json()?;
        drop(receive);
        if response.get("type").and_then(Value::as_str) != Some("reset_resolver")
            || response.get("id").and_then(Value::as_u64) != Some(id)
        {
            return Err(protocol_error("worker resolver reset failed", &response));
        }
        self.metrics.resolver_reset_us += started.elapsed().as_micros() as u64;
        Ok(())
    }

    /// Sends a workspace delta reset (base -> target in the active epoch) and
    /// returns the pending state needed to await and validate the worker's ACK.
    /// The caller must keep `request.overlay_blob` alive until
    /// [`Self::receive_reset_resolver_delta`] returns.
    pub(super) fn send_reset_resolver_delta(
        &mut self,
        request: &WorkspaceResetDeltaRequest<'_>,
    ) -> io::Result<PendingReset> {
        let wall = self.wall_span("worker_resolver_reset", None);
        let started = Instant::now();
        let id = self.next_id();
        let encoding = self.wall_span("reset_encode_send", Some(id));
        self.send_reset_resolver(
            id,
            request.updated_sources,
            request.deleted_sources,
            request.updated_cache,
            request.deleted_cache,
            Some(ResetDeltaFields {
                epoch: request.epoch,
                base: request.base,
                target: request.target,
                released_sources: request.released_sources,
                released_cache: request.released_cache,
            }),
            request.incremental,
            Some(request.overlay_blob),
        )?;
        drop(encoding);
        Ok(PendingReset {
            id,
            epoch: request.epoch,
            target: request.target,
            started,
            _wall: wall,
        })
    }

    /// Awaits and validates the worker's ACK for a pending workspace delta
    /// reset started by [`Self::send_reset_resolver_delta`].
    pub(super) fn receive_reset_resolver_delta(&mut self, pending: PendingReset) -> io::Result<()> {
        let PendingReset {
            id,
            epoch,
            target,
            started,
            _wall,
        } = pending;
        let receive = self.wall_span("reset_receive", Some(id));
        let response = self.receive_json()?;
        drop(receive);
        if response.get("type").and_then(Value::as_str) != Some("reset_resolver")
            || response.get("id").and_then(Value::as_u64) != Some(id)
            || response.get("epoch").and_then(Value::as_u64) != Some(epoch)
            || response.get("target").and_then(Value::as_u64) != Some(target)
        {
            return Err(protocol_error("worker resolver reset failed", &response));
        }
        self.metrics.resolver_reset_us += started.elapsed().as_micros() as u64;
        Ok(())
    }

    /// ADR 0056 preflight: asks the worker for the current API
    /// fingerprint and direct resolver deps of changed units, keyed by
    /// the content digests the frontend's snapshot recorded. A unit
    /// the worker cannot answer for comes back with empty evidence.
    /// The worker reads the units through the asset RPC, so this
    /// services nested asset requests exactly like a build does, with
    /// an empty overlay and a synthetic request context at the last
    /// phase, where every committed source is visible.
    pub fn api_fingerprint_query(
        &mut self,
        workspace: &Workspace,
        entries: &[(String, String)],
        phase_count: u32,
        visibility: &AssetVisibility,
    ) -> io::Result<BTreeMap<String, ApiUnitEvidence>> {
        let _wall = self.wall_span("worker_api_fingerprint_query", None);
        let id = self.next_id();
        self.send(&json!({
            "v": 1,
            "type": "api_fingerprint_query",
            "id": id,
            "entries": entries
                .iter()
                .map(|(asset, digest)| json!({"asset": asset, "digest": digest}))
                .collect::<Vec<_>>(),
        }))?;
        let active_request = BuildRequest {
            part_phase_index: None,
            builder: String::new(),
            input: entries
                .first()
                .map(|(asset, _)| asset.clone())
                .unwrap_or_default(),
            outputs: Vec::new(),
            options: serde_json::Map::new(),
            phase: phase_count,
            instance_key: String::new(),
            is_root: false,
            api_cutoff: false,
            post_process: false,
            triggers: Vec::new(),
        };
        let empty_overlay = BTreeMap::new();
        let empty_deleted = BTreeSet::new();
        let context = AssetRpcContext::for_request(
            workspace,
            &empty_overlay,
            &empty_deleted,
            visibility,
            &active_request,
        );
        loop {
            match self.receive_asset_rpc_frame()? {
                AssetRpcFrame::AssetRequest(request) => {
                    self.handle_asset_request(&context, &request, &active_request, id, None)?;
                }
                AssetRpcFrame::Json(response) => {
                    match response.get("type").and_then(Value::as_str) {
                        Some("api_fingerprints") => {
                            if response.get("id").and_then(Value::as_u64) != Some(id) {
                                return Err(protocol_error(
                                    "worker API fingerprint query failed",
                                    &response,
                                ));
                            }
                            let mut results = BTreeMap::new();
                            if let Some(reported) =
                                response.get("results").and_then(Value::as_object)
                            {
                                for (asset, value) in reported {
                                    results.insert(asset.clone(), decode_api_unit_evidence(value));
                                }
                            }
                            return Ok(results);
                        }
                        Some("error") => {
                            return Err(protocol_error("worker error", &response));
                        }
                        _ => {
                            return Err(protocol_error("unexpected worker message", &response));
                        }
                    }
                }
                AssetRpcFrame::Binary(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected binary IPC frame during API fingerprint query",
                    ));
                }
            }
        }
    }

    /// Sends one phase/kind batch and serves its nested asset RPCs until a
    /// validated binary result arrives. The blocked-asset hint is computed from
    /// Rust visibility plus pending deletions; JSON result fallback, wrong IDs,
    /// and result-count mismatches fail the request.
    pub fn build_batch(
        &mut self,
        workspace: &Workspace,
        requests: &[BuildRequest],
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &BTreeSet<String>,
        visibility: &AssetVisibility,
    ) -> io::Result<Vec<BuildResult>> {
        self.run_batch_rpc(
            "worker_batch",
            requests,
            visibility,
            deleted_overlay,
            |client, deleted_overlay, response, active_request, build_id| {
                let context = AssetRpcContext::for_request(
                    workspace,
                    overlay,
                    deleted_overlay,
                    visibility,
                    active_request,
                );
                client.handle_asset_request(&context, response, active_request, build_id, None)
            },
        )
    }

    /// Sends a previously prepared `build_batch` frame and serves its nested
    /// asset RPCs until a validated binary result arrives.
    pub(super) fn build_batch_prepared(
        &mut self,
        workspace: &Workspace,
        requests: &[BuildRequest],
        overlay: &BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &BTreeSet<String>,
        visibility: &AssetVisibility,
        prepared: PreparedBatchFrame,
    ) -> io::Result<Vec<BuildResult>> {
        self.run_batch_rpc_with(
            "worker_batch",
            requests,
            visibility,
            deleted_overlay,
            Some(prepared),
            |client, deleted_overlay, response, active_request, build_id| {
                let context = AssetRpcContext::for_request(
                    workspace,
                    overlay,
                    deleted_overlay,
                    visibility,
                    active_request,
                );
                client.handle_asset_request(&context, response, active_request, build_id, None)
            },
        )
    }

    pub(super) fn run_batch_rpc<D, F>(
        &mut self,
        wall_stage: &'static str,
        requests: &[BuildRequest],
        visibility: &AssetVisibility,
        deleted_overlay: D,
        on_asset_request: F,
    ) -> io::Result<Vec<BuildResult>>
    where
        D: std::ops::Deref<Target = BTreeSet<String>>,
        F: FnMut(&mut Self, &mut D, &AssetRequest, &BuildRequest, u64) -> io::Result<()>,
    {
        self.run_batch_rpc_with(
            wall_stage,
            requests,
            visibility,
            deleted_overlay,
            None,
            on_asset_request,
        )
    }

    fn run_batch_rpc_with<D, F>(
        &mut self,
        wall_stage: &'static str,
        requests: &[BuildRequest],
        visibility: &AssetVisibility,
        deleted_overlay: D,
        prepared: Option<PreparedBatchFrame>,
        on_asset_request: F,
    ) -> io::Result<Vec<BuildResult>>
    where
        D: std::ops::Deref<Target = BTreeSet<String>>,
        F: FnMut(&mut Self, &mut D, &AssetRequest, &BuildRequest, u64) -> io::Result<()>,
    {
        let result = self.run_batch_rpc_inner(
            wall_stage,
            requests,
            visibility,
            deleted_overlay,
            prepared,
            on_asset_request,
        );
        // A worker can reject a batch before accepting its visibility hint.
        // Forget on every error so a retry cannot reuse an unaccepted list.
        if result.is_err() {
            self.blocked_assets_cache.forget_last();
        }
        result
    }

    fn run_batch_rpc_inner<D, F>(
        &mut self,
        wall_stage: &'static str,
        requests: &[BuildRequest],
        visibility: &AssetVisibility,
        mut deleted_overlay: D,
        mut prepared: Option<PreparedBatchFrame>,
        mut on_asset_request: F,
    ) -> io::Result<Vec<BuildResult>>
    where
        D: std::ops::Deref<Target = BTreeSet<String>>,
        F: FnMut(&mut Self, &mut D, &AssetRequest, &BuildRequest, u64) -> io::Result<()>,
    {
        let started = Instant::now();
        let (id, _wall) = match prepared.as_mut() {
            Some(prepared) => (
                prepared.id,
                prepared
                    .wall
                    .take()
                    .expect("prepared batch frame must hold its worker_batch wall span"),
            ),
            None => {
                let id = self.next_id();
                let wall = super::request::annotate_batch(
                    self.wall_span(wall_stage, Some(id)),
                    requests,
                    self.trace_package.as_deref(),
                );
                (id, wall)
            }
        };
        let metrics_before = self.metrics;
        match prepared {
            Some(prepared) => {
                let sending = self.wall_span("request_send_prepared", Some(id));
                self.send_prepared_batch_frame(prepared)?;
                drop(sending);
            }
            None => {
                let encoding = self.wall_span("request_encode_send", Some(id));
                // Every request in this batch has the same phase and kind. Keep the
                // visibility hint at the batch level instead of copying the full
                // blocked-asset list into every request.
                let (blocked_assets, blocked_assets_reuse) =
                    self.blocked_assets_cache
                        .prepare(requests, visibility, &deleted_overlay)?;
                self.send_batch(id, requests, &blocked_assets, blocked_assets_reuse)?;
                drop(encoding);
            }
        }

        let mut batch_results = BuildBatchResultCollector::new(id, requests.len());
        loop {
            match self.receive_asset_rpc_frame()? {
                AssetRpcFrame::AssetRequest(request) => {
                    let (build_id, active_request) =
                        batch_asset_request_context(&request, requests)?;
                    on_asset_request(
                        self,
                        &mut deleted_overlay,
                        &request,
                        active_request,
                        build_id,
                    )?;
                }
                AssetRpcFrame::Json(response) => match response.get("type").and_then(Value::as_str)
                {
                    Some("build_batch_result" | "build_batch_chunk") => {
                        return Err(io::Error::other(
                            "worker sent JSON build batch result; binary capability is required",
                        ));
                    }
                    Some("error") => return Err(protocol_error("worker error", &response)),
                    _ => return Err(protocol_error("unexpected worker message", &response)),
                },
                AssetRpcFrame::Binary(frame) => {
                    let _decode = self.wall_span("result_decode_validate", Some(id));
                    let decoded = decode_build_batch_result_frame(frame)?;
                    self.record_json_build_batch_result_size(decoded.id, &decoded.results)?;
                    let Some(decoded) = batch_results.accept(decoded)? else {
                        continue;
                    };
                    self.dep_graph.extend(decoded.dep_graph);
                    crate::protocol::merge_fingerprint_reports(
                        &mut self.api_fingerprints,
                        decoded.api_fingerprints,
                    );
                    let results = decoded.results;
                    self.metrics.build_us += started.elapsed().as_micros() as u64;
                    self.trace_metrics(&_wall, metrics_before);
                    return Ok(results);
                }
            }
        }
    }

    pub(super) fn trace_metrics(&self, span: &crate::wall::Span, before: WorkerClientMetrics) {
        for (key, after, before) in [
            (
                "ipc.sent.bytes",
                self.metrics.ipc_bytes_sent,
                before.ipc_bytes_sent,
            ),
            (
                "ipc.received.bytes",
                self.metrics.ipc_bytes_received,
                before.ipc_bytes_received,
            ),
            (
                "asset.read.bytes",
                self.metrics.read_bytes,
                before.read_bytes,
            ),
            (
                "asset.requests",
                self.metrics.asset_requests,
                before.asset_requests,
            ),
            (
                "asset.rpc.us",
                self.metrics.asset_rpc_us,
                before.asset_rpc_us,
            ),
        ] {
            span.attribute(key, after.saturating_sub(before));
        }
    }

    pub(super) fn wall_span(&self, stage: &'static str, id: Option<u64>) -> crate::wall::Span {
        crate::wall::Span::new(stage).worker(self.child.id(), id)
    }

    pub(super) fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(super) fn send(&mut self, message: &Value) -> io::Result<()> {
        debug_assert!(
            !matches!(
                message.get("type").and_then(Value::as_str),
                Some("build" | "build_batch")
            ),
            "build messages must use typed wire serialization"
        );
        let frame_size = write_frame_buffered(&mut self.input, message, &mut self.send_buffer)?;
        self.metrics.ipc_frames_sent += 1;
        self.metrics.ipc_bytes_sent += frame_size as u64;
        Ok(())
    }

    /// Sends a typed build message, serializing it once into the reusable
    /// buffer instead of building an intermediate JSON value tree. Telemetry
    /// context fields are populated by the wire constructors.
    pub(super) fn send_serialized<T: serde::Serialize>(&mut self, message: &T) -> io::Result<()> {
        let frame_size = write_frame_buffered(&mut self.input, message, &mut self.send_buffer)?;
        self.metrics.ipc_frames_sent += 1;
        self.metrics.ipc_bytes_sent += frame_size as u64;
        Ok(())
    }

    /// Stages the current build's digest map for `asset-digests-v1`. The
    /// next batch on this connection carries the delta against what the
    /// worker already has; staging a newer build's map replaces this one
    /// wholesale. See ADR 0054.
    pub(super) fn stage_asset_digests(
        &mut self,
        digests: Option<std::sync::Arc<BTreeMap<String, String>>>,
    ) {
        self.staged_asset_digests = digests;
    }

    /// The digest delta to attach to the next batch: updates and removals
    /// (as `None`) keyed by asset id, against the digests this connection
    /// has already sent. Empty when the capability is off, nothing is
    /// staged, or the worker is already current.
    fn asset_digest_delta(&self) -> Vec<(String, Option<String>)> {
        compute_asset_digest_delta(
            self.asset_digests_capable,
            &self.sent_asset_digests,
            self.staged_asset_digests.as_deref(),
        )
    }

    /// Applies a delta a batch send has delivered, so this connection's
    /// record mirrors the worker's digest map. A failed send applies
    /// nothing, exactly like the asset dictionary rollback.
    fn apply_asset_digest_delta(&mut self, delta: &[(String, Option<String>)]) {
        for (asset, digest) in delta {
            match digest {
                Some(digest) => {
                    self.sent_asset_digests
                        .insert(asset.clone(), digest.clone());
                }
                None => {
                    self.sent_asset_digests.remove(asset);
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn send_reset_resolver(
        &mut self,
        id: u64,
        updated_sources: &[String],
        deleted_sources: &[String],
        updated_cache: &[String],
        deleted_cache: &[String],
        delta: Option<ResetDeltaFields<'_>>,
        incremental: bool,
        overlay_blob: Option<&OverlayBlobMetadata>,
    ) -> io::Result<()> {
        let result = if self.asset_interning_capable {
            let checkpoint = self.asset_dictionary.len();
            let mut interner =
                AssetInterner::new(&mut self.asset_dictionary, &mut self.asset_dictionary_index);
            let result = write_reset_frame(
                &mut self.input,
                &mut self.send_buffer,
                id,
                updated_sources,
                deleted_sources,
                updated_cache,
                deleted_cache,
                delta,
                incremental,
                overlay_blob,
                &mut interner,
            );
            if result.is_err() {
                rollback_asset_dictionary(
                    &mut self.asset_dictionary,
                    &mut self.asset_dictionary_index,
                    checkpoint,
                );
            }
            result
        } else {
            write_reset_frame(
                &mut self.input,
                &mut self.send_buffer,
                id,
                updated_sources,
                deleted_sources,
                updated_cache,
                deleted_cache,
                delta,
                incremental,
                overlay_blob,
                &mut PlainAssetIds,
            )
        };
        let frame_size = result?;
        self.metrics.ipc_frames_sent += 1;
        self.metrics.ipc_bytes_sent += frame_size as u64;
        Ok(())
    }

    /// Serializes a `build_batch` frame into a held byte buffer without
    /// writing it to the worker or committing connection digest state. Callers
    /// must either deliver the returned frame via
    /// [`Self::send_prepared_batch_frame`] / [`Self::build_batch_prepared`] or
    /// undo its dictionary/visibility-cache effects via
    /// [`Self::discard_prepared_batch_frame`].
    pub(super) fn prepare_batch_frame(
        &mut self,
        requests: &[BuildRequest],
        visibility: &AssetVisibility,
        deleted_overlay: &BTreeSet<String>,
    ) -> io::Result<PreparedBatchFrame> {
        let started = Instant::now();
        let id = self.next_id();
        let wall = super::request::annotate_batch(
            self.wall_span("worker_batch", Some(id)),
            requests,
            self.trace_package.as_deref(),
        );
        let encoding = self.wall_span("request_pre_encode", Some(id));
        let (blocked_assets, blocked_assets_reuse) =
            match self
                .blocked_assets_cache
                .prepare(requests, visibility, deleted_overlay)
            {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.blocked_assets_cache.forget_last();
                    return Err(error);
                }
            };
        let digest_delta = self.asset_digest_delta();
        let dictionary_checkpoint = self.asset_dictionary.len();
        let frame_size = match encode_batch_frame(
            None::<&mut io::Sink>,
            &mut self.send_buffer,
            self.batch_shared_fields_capable,
            self.asset_interning_capable,
            &mut self.asset_dictionary,
            &mut self.asset_dictionary_index,
            id,
            requests,
            &blocked_assets,
            blocked_assets_reuse,
            &digest_delta,
        ) {
            Ok(frame_size) => frame_size,
            Err(error) => {
                // `encode_batch_frame` already rolled back any dictionary additions.
                self.blocked_assets_cache.forget_last();
                return Err(error);
            }
        };
        let bytes = std::mem::take(&mut self.send_buffer);
        debug_assert_eq!(bytes.len(), frame_size);
        drop(encoding);
        let encode_us = started.elapsed().as_micros() as u64;
        self.metrics.batch_pre_encoded += 1;
        self.metrics.batch_pre_encode_us += encode_us;
        Ok(PreparedBatchFrame {
            id,
            bytes,
            digest_delta,
            dictionary_checkpoint,
            wall: Some(wall),
        })
    }

    /// Writes a previously prepared `build_batch` frame to the worker,
    /// flushes it, updates IPC counters, and commits its digest delta. On
    /// write/flush failure, rolls the asset dictionary back to the stored
    /// checkpoint once before returning the error.
    pub(super) fn send_prepared_batch_frame(
        &mut self,
        prepared: PreparedBatchFrame,
    ) -> io::Result<()> {
        let PreparedBatchFrame {
            bytes,
            digest_delta,
            dictionary_checkpoint,
            ..
        } = prepared;
        let write_result = self
            .input
            .write_all(&bytes)
            .and_then(|()| self.input.flush());
        if let Err(error) = write_result {
            if self.asset_interning_capable {
                rollback_asset_dictionary(
                    &mut self.asset_dictionary,
                    &mut self.asset_dictionary_index,
                    dictionary_checkpoint,
                );
            }
            return Err(error);
        }
        self.metrics.ipc_frames_sent += 1;
        self.metrics.ipc_bytes_sent += bytes.len() as u64;
        self.apply_asset_digest_delta(&digest_delta);
        self.recycle_send_buffer(bytes);
        Ok(())
    }

    /// Rolls back connection state mutated by [`Self::prepare_batch_frame`]
    /// without writing anything to the worker.
    pub(super) fn discard_prepared_batch_frame(&mut self, prepared: PreparedBatchFrame) {
        let PreparedBatchFrame {
            id,
            bytes,
            dictionary_checkpoint,
            ..
        } = prepared;
        if self.asset_interning_capable {
            rollback_asset_dictionary(
                &mut self.asset_dictionary,
                &mut self.asset_dictionary_index,
                dictionary_checkpoint,
            );
        }
        if self.next_id == id + 1 {
            self.next_id = id;
        }
        self.blocked_assets_cache.forget_last();
        self.recycle_send_buffer(bytes);
    }

    fn recycle_send_buffer(&mut self, mut bytes: Vec<u8>) {
        reset_retained_buffer(&mut bytes);
        if self.send_buffer.is_empty() && bytes.capacity() > self.send_buffer.capacity() {
            self.send_buffer = bytes;
        }
    }

    /// Sends one `build_batch` envelope, using the shared-fields form when
    /// this connection's worker advertised the capability and the batch is
    /// uniform in the lifted fields.
    pub(super) fn send_batch(
        &mut self,
        id: u64,
        requests: &[BuildRequest],
        blocked_assets: &[String],
        blocked_assets_reuse: bool,
    ) -> io::Result<()> {
        let digest_delta = self.asset_digest_delta();
        let frame_size = encode_batch_frame(
            Some(&mut self.input),
            &mut self.send_buffer,
            self.batch_shared_fields_capable,
            self.asset_interning_capable,
            &mut self.asset_dictionary,
            &mut self.asset_dictionary_index,
            id,
            requests,
            blocked_assets,
            blocked_assets_reuse,
            &digest_delta,
        )?;
        self.metrics.ipc_frames_sent += 1;
        self.metrics.ipc_bytes_sent += frame_size as u64;
        self.apply_asset_digest_delta(&digest_delta);
        Ok(())
    }

    pub(super) fn send_binary<T: serde::Serialize>(
        &mut self,
        metadata: &T,
        bytes: &[u8],
    ) -> io::Result<()> {
        let frame_size =
            write_binary_frame_buffered(&mut self.input, metadata, bytes, &mut self.send_buffer)?;
        self.metrics.ipc_frames_sent += 1;
        self.metrics.ipc_bytes_sent += frame_size as u64;
        Ok(())
    }

    /// Reads one complete frame and rejects EOF or any protocol version other
    /// than v1 before dispatching the message to a build/reset handler.
    pub(super) fn receive(&mut self) -> io::Result<IncomingFrame> {
        let _receive = self.wall_span("receive_frame", None);
        loop {
            let (message, frame_size) =
                read_message_with_size_buffered(&mut self.output, &mut self.recv_buffer)?
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "Dart worker exited")
                    })?;
            let metadata = match &message {
                IncomingFrame::Json(value) => value,
                IncomingFrame::Binary(frame) => &frame.metadata,
            };
            if metadata.get("v").and_then(Value::as_u64) != Some(1) {
                return Err(protocol_error(
                    "unsupported or missing IPC protocol version",
                    metadata,
                ));
            }
            if metadata.get("type").and_then(Value::as_str) == Some("otel_action") {
                crate::telemetry::worker_report(metadata);
                continue;
            }
            self.metrics.ipc_frames_received += 1;
            self.metrics.ipc_bytes_received += frame_size as u64;
            if matches!(
                &message,
                IncomingFrame::Binary(frame) if frame.magic == *BINARY_BUILD_RESULT_MAGIC
            ) {
                self.metrics.build_result_frames += 1;
                self.metrics.build_result_bytes += frame_size as u64;
            }
            return Ok(message);
        }
    }

    /// Requires a JSON control frame; binary input is invalid at handshake and
    /// reset boundaries.
    pub(super) fn receive_json(&mut self) -> io::Result<Value> {
        match self.receive()? {
            IncomingFrame::Json(message) => Ok(message),
            IncomingFrame::Binary(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected binary IPC frame",
            )),
        }
    }

    /// Receives a frame during a build or fingerprint query that can issue asset RPCs.
    pub(super) fn receive_asset_rpc_frame(&mut self) -> io::Result<AssetRpcFrame> {
        let _receive = self.wall_span("receive_frame", None);
        loop {
            let (raw, frame_size) =
                read_raw_message_with_size_buffered(&mut self.output, &mut self.recv_buffer)?
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "Dart worker exited")
                    })?;
            let message = match raw {
                IncomingRawFrame::Binary(frame) => AssetRpcFrame::Binary(frame),
                IncomingRawFrame::Json(payload) => {
                    let result = if payload.starts_with(ASSET_REQUEST_PREFIX)
                        && let Ok(request) = AssetRequest::from_slice(payload)
                        && request.v == Some(1)
                    {
                        Ok(AssetRpcFrame::AssetRequest(request))
                    } else {
                        serde_json::from_slice(payload).map(AssetRpcFrame::Json)
                    };
                    reset_retained_buffer(&mut self.recv_buffer);
                    result.map_err(io::Error::other)?
                }
            };
            let metadata = match &message {
                AssetRpcFrame::AssetRequest(_) => None,
                AssetRpcFrame::Json(value) => Some(value),
                AssetRpcFrame::Binary(frame) => Some(&frame.metadata),
            };
            if let Some(metadata) = metadata {
                if metadata.get("v").and_then(Value::as_u64) != Some(1) {
                    return Err(protocol_error(
                        "unsupported or missing IPC protocol version",
                        metadata,
                    ));
                }
                if metadata.get("type").and_then(Value::as_str) == Some("otel_action") {
                    crate::telemetry::worker_report(metadata);
                    continue;
                }
            }
            self.metrics.ipc_frames_received += 1;
            self.metrics.ipc_bytes_received += frame_size as u64;
            if matches!(
                &message,
                AssetRpcFrame::Binary(frame) if frame.magic == *BINARY_BUILD_RESULT_MAGIC
            ) {
                self.metrics.build_result_frames += 1;
                self.metrics.build_result_bytes += frame_size as u64;
            }
            return Ok(match message {
                AssetRpcFrame::Json(value)
                    if value.get("type").and_then(Value::as_str) == Some("asset_request") =>
                {
                    AssetRpcFrame::AssetRequest(AssetRequest::from_value(&value))
                }
                _ => message,
            });
        }
    }

    pub(super) fn record_json_build_result_size(&mut self, result: &BuildResult) -> io::Result<()> {
        if crate::metrics::full_enabled() {
            let _wall = self.wall_span("diagnostic_json_size", None);
            self.metrics.build_result_json_bytes += json_build_result_frame_size(result)?;
        }
        Ok(())
    }

    pub(super) fn record_json_build_batch_result_size(
        &mut self,
        id: u64,
        results: &[BuildResult],
    ) -> io::Result<()> {
        if crate::metrics::full_enabled() {
            let _wall = self.wall_span("diagnostic_json_size", None);
            self.metrics.build_result_json_bytes +=
                json_build_batch_result_frame_size(id, results)?;
        }
        Ok(())
    }

    pub(super) fn metrics(&self) -> WorkerClientMetrics {
        self.metrics
    }

    #[cfg(test)]
    pub(super) fn read_raw_frame(&mut self) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let mut header = [0u8; 4];
        self.output.read_exact(&mut header)?;
        let length = u32::from_be_bytes(header) as usize;
        let mut frame = Vec::with_capacity(4 + length);
        frame.extend_from_slice(&header);
        frame.resize(4 + length, 0);
        self.output.read_exact(&mut frame[4..])?;
        Ok(frame)
    }

    #[cfg(test)]
    pub(super) fn wait_for_stdout_eof(&mut self) -> io::Result<()> {
        use std::io::Read;
        let mut scratch = [0u8; 64];
        while self.output.read(&mut scratch)? > 0 {}
        Ok(())
    }
}

#[expect(clippy::too_many_arguments)]
fn encode_batch_frame<W: io::Write>(
    writer: Option<&mut W>,
    send_buffer: &mut Vec<u8>,
    batch_shared_fields_capable: bool,
    asset_interning_capable: bool,
    asset_dictionary: &mut Vec<String>,
    asset_dictionary_index: &mut HashMap<String, u32>,
    id: u64,
    requests: &[BuildRequest],
    blocked_assets: &[String],
    blocked_assets_reuse: bool,
    digest_delta: &[(String, Option<String>)],
) -> io::Result<usize> {
    let shared = batch_shared_fields_capable
        .then(|| batch_shared_fields(requests))
        .flatten();
    if asset_interning_capable {
        let checkpoint = asset_dictionary.len();
        let mut interner = AssetInterner::new(asset_dictionary, asset_dictionary_index);
        let result = match writer {
            Some(writer) => write_batch_frame(
                writer,
                send_buffer,
                id,
                requests,
                blocked_assets,
                blocked_assets_reuse,
                digest_delta,
                shared,
                &mut interner,
            ),
            None => encode_batch_frame_into_buffer(
                send_buffer,
                id,
                requests,
                blocked_assets,
                blocked_assets_reuse,
                digest_delta,
                shared,
                &mut interner,
            ),
        };
        if result.is_err() {
            rollback_asset_dictionary(asset_dictionary, asset_dictionary_index, checkpoint);
        }
        result
    } else {
        match writer {
            Some(writer) => write_batch_frame(
                writer,
                send_buffer,
                id,
                requests,
                blocked_assets,
                blocked_assets_reuse,
                digest_delta,
                shared,
                &mut PlainAssetIds,
            ),
            None => encode_batch_frame_into_buffer(
                send_buffer,
                id,
                requests,
                blocked_assets,
                blocked_assets_reuse,
                digest_delta,
                shared,
                &mut PlainAssetIds,
            ),
        }
    }
}

impl Drop for WorkerClient {
    /// Ensure the subprocess cannot outlive its owning pool, even after a
    /// protocol or worker error. The exit status is intentionally best effort.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Converts a worker error frame into an I/O error while retaining its detail
/// and optional stack for the command's diagnostic path.
pub(super) fn protocol_error(prefix: &str, value: &Value) -> io::Error {
    let detail = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    let stack = value.get("stack").and_then(Value::as_str);
    match stack {
        Some(stack) if !stack.is_empty() => {
            io::Error::other(format!("{prefix}: {detail}\n{stack}"))
        }
        _ => io::Error::other(format!("{prefix}: {detail}")),
    }
}

pub(super) fn has_capability(response: &Value, required: &str) -> bool {
    response
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|capabilities| {
            capabilities
                .iter()
                .any(|capability| capability.as_str() == Some(required))
        })
}

/// Reject old workers before they can silently ignore the reset transport.
pub(super) fn require_overlay_blob_capability(response: &Value) -> io::Result<()> {
    if has_capability(response, OVERLAY_BLOB_CAPABILITY) {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "worker does not support required capability: {OVERLAY_BLOB_CAPABILITY}"
        )))
    }
}

/// Requires the handshake reply to match both the request ID and this exact
/// package build; protocol version alone does not establish worker compatibility.
fn validate_initialized(response: &Value, id: u64) -> io::Result<()> {
    if response.get("id").and_then(Value::as_u64) != Some(id) {
        return Err(protocol_error(
            "worker initialization id mismatch",
            response,
        ));
    }
    if response.get("accelerator_version").and_then(Value::as_str)
        != Some(env!("CARGO_PKG_VERSION"))
    {
        return Err(protocol_error(
            "worker accelerator_version mismatch",
            response,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn initialization_requires_matching_version_and_id() {
        let valid = json!({"id": 1, "accelerator_version": env!("CARGO_PKG_VERSION")});
        assert!(validate_initialized(&valid, 1).is_ok());
        for invalid in [
            json!({"id": 1}),
            json!({"id": 1, "accelerator_version": "0.0.0"}),
            json!({"id": 2, "accelerator_version": env!("CARGO_PKG_VERSION")}),
        ] {
            assert!(validate_initialized(&invalid, 1).is_err());
        }
    }
}
