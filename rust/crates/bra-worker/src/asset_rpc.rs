use super::WorkerClient;
use super::asset_request::{AssetOp, AssetRequest};
use super::demand::{FilteredSourceContent, FilteredSourceObservation, FilteredSourceSpool};
use super::request::{BuildRequest, build_request_kind};
use crate::{LazyBuildState, WorkerWorkspace};
use bra_core::glob::{asset_matches_glob, glob_candidates};
use bra_model::builder::{BuildTo, BuilderKind};
use bra_model::plan::BuildSpec;
use bra_model::protocol::{BINARY_ASSET_RESPONSE_MAGIC, MAX_FRAME_LENGTH};
use bra_model::visibility::AssetVisibility;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const ASSET_RESPONSE_TYPE: &str = "asset_response";
const OVERSIZED_RESOLVE_ASSETS_ERROR: &str = "resolve_assets response exceeds frame limit";
const OVERSIZED_LIST_VISIBLE_ASSETS_ERROR: &str =
    "list_visible_assets response exceeds frame limit";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ResolvedAssetEntry {
    Path { path: String },
    Bytes { offset: usize, length: usize },
    NotFound,
}

#[derive(Serialize)]
struct AssetResponse<'a> {
    v: u32,
    #[serde(rename = "type")]
    message_type: &'static str,
    id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    assets: Option<&'a [String]>,
    #[serde(rename = "assets", skip_serializing_if = "Option::is_none")]
    resolved: Option<&'a [ResolvedAssetEntry]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sources: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

impl<'a> AssetResponse<'a> {
    fn base(id: u64, ok: bool) -> Self {
        Self {
            v: 1,
            message_type: ASSET_RESPONSE_TYPE,
            id,
            ok,
            value: None,
            path: None,
            assets: None,
            resolved: None,
            sources: None,
            generated: None,
            encoding: None,
            length: None,
            error: None,
        }
    }

    fn binary_read(id: u64, length: usize) -> Self {
        Self {
            encoding: Some("raw"),
            length: Some(length),
            ..Self::base(id, true)
        }
    }

    fn path_read(id: u64, path: Cow<'a, str>) -> Self {
        Self {
            path: Some(path),
            ..Self::base(id, true)
        }
    }

    fn can_read(id: u64, value: bool, path: Option<Cow<'a, str>>) -> Self {
        Self {
            value: Some(value),
            path,
            ..Self::base(id, true)
        }
    }

    fn find_assets(id: u64, assets: &'a [String]) -> Self {
        Self {
            assets: Some(assets),
            ..Self::base(id, true)
        }
    }

    fn list_visible(id: u64, sources: &'a [String], generated: &'a [String]) -> Self {
        Self {
            sources: Some(sources),
            generated: Some(generated),
            ..Self::base(id, true)
        }
    }

    fn resolve_assets(id: u64, resolved: &'a [ResolvedAssetEntry], payload_length: usize) -> Self {
        Self {
            resolved: Some(resolved),
            encoding: (payload_length > 0).then_some("raw"),
            length: (payload_length > 0).then_some(payload_length),
            ..Self::base(id, true)
        }
    }

    fn error(id: u64, error: &'a str) -> Self {
        Self {
            error: Some(error),
            ..Self::base(id, false)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct AssetRpcContext<'a> {
    pub(super) workspace: &'a dyn WorkerWorkspace,
    pub(super) overlay: &'a BTreeMap<String, Arc<[u8]>>,
    pub(super) deleted_overlay: &'a BTreeSet<String>,
    pub(super) visibility: &'a AssetVisibility,
    pub(super) phase: u32,
    pub(super) kind: BuilderKind,
}

impl<'a> AssetRpcContext<'a> {
    pub(super) fn for_request(
        workspace: &'a dyn WorkerWorkspace,
        overlay: &'a BTreeMap<String, Arc<[u8]>>,
        deleted_overlay: &'a BTreeSet<String>,
        visibility: &'a AssetVisibility,
        active_request: &BuildRequest,
    ) -> Self {
        Self {
            workspace,
            overlay,
            deleted_overlay,
            visibility,
            phase: active_request.phase,
            kind: build_request_kind(active_request),
        }
    }

    fn is_blocked(&self, asset: &str) -> bool {
        self.visibility
            .is_blocked(asset, self.phase, self.kind, self.deleted_overlay)
    }
}

pub(super) struct FilteredAssetEvidence<'a> {
    pub(super) lazy: &'a mut LazyBuildState,
    pub(super) lazy_specs: &'a BTreeMap<String, BuildSpec>,
}

impl WorkerClient {
    pub(super) fn handle_asset_request(
        &mut self,
        context: &AssetRpcContext<'_>,
        request: &AssetRequest,
        active_request: &BuildRequest,
        expected_build_id: u64,
        mut filtered_evidence: Option<FilteredAssetEvidence<'_>>,
    ) -> io::Result<()> {
        validate_asset_request_context(request, active_request, expected_build_id)?;
        debug_assert_eq!(context.phase, active_request.phase);
        debug_assert_eq!(context.kind, build_request_kind(active_request));
        let _wall = self.wall_span("asset_rpc", None);
        let started = Instant::now();
        let id = request
            .id
            .ok_or_else(|| io::Error::other("asset request has no id"))?;
        self.metrics.asset_requests += 1;
        let result = match request.operation() {
            AssetOp::Read(asset) => {
                self.metrics.read_requests += 1;
                let asset = asset.ok_or_else(|| io::Error::other("read request has no asset"))?;
                // Assets served from the filesystem are answered with their
                // absolute path so the worker reads the bytes itself; the
                // visibility and overlay decisions stay on the frontend. Only
                // in-memory overlay values travel as binary payloads.
                let read_result = if context.is_blocked(asset) {
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("asset not found: {asset}"),
                    ))
                } else if let Some(bytes) = context.overlay.get(asset) {
                    Ok(ReadResult::Bytes(Arc::clone(bytes)))
                } else if let Some(evidence) = filtered_evidence.as_mut()
                    && evidence
                        .lazy
                        .is_untracked_filtered_source(asset, evidence.lazy_specs)
                {
                    let observed = observe_filtered_source(
                        context.workspace,
                        asset,
                        context.visibility,
                        evidence.lazy,
                    )?;
                    match observed.content {
                        FilteredSourceContent::Bytes(bytes) => Ok(ReadResult::Bytes(bytes)),
                        FilteredSourceContent::Spool(spool) => {
                            Ok(ReadResult::Path(spool.path().to_path_buf()))
                        }
                        FilteredSourceContent::Missing => Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("asset not found: {asset}"),
                        )),
                    }
                } else {
                    asset_disk_path(context.workspace, asset, context.visibility)
                        .map(ReadResult::Path)
                };
                match read_result {
                    Ok(ReadResult::Bytes(bytes)) => {
                        self.metrics.read_bytes += bytes.len() as u64;
                        self.metrics.binary_read_responses += 1;
                        let metadata = AssetResponse::binary_read(id, bytes.len());
                        self.send_binary(&metadata, bytes.as_ref())
                    }
                    Ok(ReadResult::Path(path)) => {
                        self.metrics.path_read_responses += 1;
                        self.send_serialized(&AssetResponse::path_read(id, path.to_string_lossy()))
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        let message = format!("asset not found: {asset}");
                        self.send_serialized(&AssetResponse::error(id, &message))
                    }
                    Err(error) => return Err(error),
                }
            }
            AssetOp::ResolveAssets(assets) => {
                self.metrics.resolve_assets_requests += 1;
                let assets = assets
                    .ok_or_else(|| io::Error::other("resolve_assets request has no assets"))?;
                // Batch form of `read`: each entry reports whether a single
                // `read` would answer with a filesystem path, in-memory
                // overlay bytes, or `not found`. `path`/`bytes` entries
                // therefore double as `can_read == true` for the batch,
                // letting the worker warm its read caches in one round-trip.
                let mut resolved = Vec::with_capacity(assets.len());
                let mut payload = Vec::new();
                let mut oversized = false;
                for asset in assets {
                    if asset.is_empty() || context.is_blocked(asset) {
                        resolved.push(ResolvedAssetEntry::NotFound);
                        continue;
                    }
                    if let Some(bytes) = context.overlay.get(asset) {
                        let offset = payload.len();
                        if !append_overlay_bytes(&mut payload, bytes, MAX_FRAME_LENGTH) {
                            oversized = true;
                            break;
                        }
                        self.metrics.read_bytes += bytes.len() as u64;
                        resolved.push(ResolvedAssetEntry::Bytes {
                            offset,
                            length: bytes.len(),
                        });
                        continue;
                    }
                    match asset_disk_path(context.workspace, asset, context.visibility) {
                        Ok(path) => resolved.push(ResolvedAssetEntry::Path {
                            path: path.to_string_lossy().into_owned(),
                        }),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            resolved.push(ResolvedAssetEntry::NotFound);
                        }
                        Err(error) => return Err(error),
                    }
                }
                if oversized {
                    self.send_serialized(&AssetResponse::error(id, OVERSIZED_RESOLVE_ASSETS_ERROR))
                } else {
                    self.metrics.resolve_assets_results += resolved.len() as u64;
                    let response = AssetResponse::resolve_assets(id, &resolved, payload.len());
                    if !resolve_assets_response_fits(&response, payload.len(), MAX_FRAME_LENGTH)? {
                        self.send_serialized(&AssetResponse::error(
                            id,
                            OVERSIZED_RESOLVE_ASSETS_ERROR,
                        ))
                    } else if payload.is_empty() {
                        self.send_serialized(&response)
                    } else {
                        self.metrics.binary_read_responses += 1;
                        self.send_binary(&response, &payload)
                    }
                }
            }
            AssetOp::CanRead(asset) => {
                self.metrics.can_read_requests += 1;
                let asset =
                    asset.ok_or_else(|| io::Error::other("can_read request has no asset"))?;
                let resolved = resolve_can_read(context, asset, filtered_evidence)?;
                let response = can_read_response(id, &resolved);
                self.send_serialized(&response)
            }
            AssetOp::FindAssets { package, pattern } => {
                self.metrics.find_assets_requests += 1;
                let package = package.unwrap_or(context.workspace.root_package());
                let pattern = pattern.unwrap_or("**");
                // Preserve stock glob membership order in ordinary results as
                // well, so an unfiltered -> filtered build can reuse them.
                let assets = collect_glob_members(
                    context,
                    package,
                    pattern,
                    |asset| context.visibility.location(asset).is_some(),
                    |asset| {
                        asset_exists(
                            context.workspace,
                            asset,
                            context.overlay,
                            context.visibility,
                        )
                    },
                )?;
                self.metrics.find_assets_results += assets.len() as u64;
                self.send_serialized(&AssetResponse::find_assets(id, &assets))
            }
            AssetOp::ListVisibleAssets(package) => {
                self.metrics.list_visible_assets_requests += 1;
                let package = package.unwrap_or(context.workspace.root_package());
                let (sources, generated) = collect_visible_package_paths(context, package)?;
                let response = AssetResponse::list_visible(id, &sources, &generated);
                if !list_visible_assets_response_fits(&response, MAX_FRAME_LENGTH)? {
                    self.send_serialized(&AssetResponse::error(
                        id,
                        OVERSIZED_LIST_VISIBLE_ASSETS_ERROR,
                    ))
                } else {
                    self.metrics.list_visible_assets_results +=
                        (sources.len() + generated.len()) as u64;
                    self.send_serialized(&response)
                }
            }
            AssetOp::Unknown(operation) => {
                let message = format!("unsupported asset operation: {operation}");
                self.send_serialized(&AssetResponse::error(id, &message))
            }
        };
        self.metrics.asset_rpc_us += started.elapsed().as_micros() as u64;
        result
    }
}

/// Record the transaction's first observation of a source outside the
/// build-start snapshot. `can_read` and `read` across workers share this
/// observation, matching stock build-step source caching; filesystem I/O stays
/// outside the coordinator lock.
fn observe_filtered_source(
    workspace: &dyn WorkerWorkspace,
    asset: &str,
    visibility: &AssetVisibility,
    lazy: &mut LazyBuildState,
) -> io::Result<FilteredSourceObservation> {
    if let Some(observed) = lazy.shared_source_observation(asset) {
        return Ok(lazy.publish_source_observation(asset, observed));
    }
    let observed = match asset_disk_path(workspace, asset, visibility) {
        Ok(path) => {
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(lazy.publish_source_observation(asset, missing_source_observation()));
                }
                Err(error) => return Err(error),
            };
            let snapshot = bra_model::snapshot::AssetSnapshot {
                stamp: None,
                exists: true,
                digest: bra_core::digest::digest_bytes(&bytes),
                size: bytes.len() as u64,
            };
            let content = if asset_response_fits(bytes.len())? {
                FilteredSourceContent::Bytes(Arc::from(bytes))
            } else {
                FilteredSourceContent::Spool(spool_source_bytes(&bytes)?)
            };
            FilteredSourceObservation { content, snapshot }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => missing_source_observation(),
        Err(error) => return Err(error),
    };
    Ok(lazy.publish_source_observation(asset, observed))
}

fn missing_source_observation() -> FilteredSourceObservation {
    FilteredSourceObservation {
        content: FilteredSourceContent::Missing,
        snapshot: bra_model::snapshot::AssetSnapshot {
            stamp: None,
            exists: false,
            digest: bra_core::digest::digest_bytes(b"<missing>"),
            size: 0,
        },
    }
}

struct CountingWriter(usize);

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len<T: Serialize>(value: &T) -> io::Result<usize> {
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, value).map_err(io::Error::other)?;
    Ok(counter.0)
}

fn asset_response_fits(byte_length: usize) -> io::Result<bool> {
    // The first observation is shared across workers and RPC ids. Budget
    // for the largest serialized id so its transport remains valid for
    // every request using this publication.
    let metadata_length = serialized_json_len(&AssetResponse::binary_read(u64::MAX, byte_length))?;
    Ok(BINARY_ASSET_RESPONSE_MAGIC
        .len()
        .checked_add(4)
        .and_then(|length| length.checked_add(metadata_length))
        .and_then(|length| length.checked_add(byte_length))
        .is_some_and(|length| length <= MAX_FRAME_LENGTH))
}

static NEXT_SOURCE_SPOOL: AtomicU64 = AtomicU64::new(0);

/// Stores a filtered-source snapshot on disk when its binary response exceeds
/// the IPC frame limit. Unix files are owner-only from their initial creation.
fn spool_source_bytes(bytes: &[u8]) -> io::Result<Arc<FilteredSourceSpool>> {
    let directory = std::env::temp_dir();
    for _ in 0..16 {
        let id = NEXT_SOURCE_SPOOL.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(
            "build-runner-accelerator-source-{}-{id}.tmp",
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = file.write_all(bytes) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        return Ok(Arc::new(FilteredSourceSpool::new(path)));
    }
    Err(io::Error::other(
        "could not allocate a source snapshot spool",
    ))
}

// Reject an oversized optional prefetch before writing any frame bytes. Dart
// can then fall back to individual reads instead of losing its RPC session.
// Metadata-only responses need the same guard as overlay byte responses.
fn resolve_assets_response_fits<T: Serialize>(
    response: &T,
    payload_length: usize,
    frame_limit: usize,
) -> io::Result<bool> {
    let metadata_length = serialized_json_len(response)?;
    let overhead = if payload_length == 0 {
        0
    } else {
        BINARY_ASSET_RESPONSE_MAGIC.len() + 4
    };
    let length = metadata_length
        .checked_add(overhead)
        .and_then(|n| n.checked_add(payload_length));
    Ok(length.is_some_and(|n| n <= frame_limit))
}

// Check before copying or growing the allocation. The final response check
// still accounts for metadata and binary framing overhead.
fn append_overlay_bytes(payload: &mut Vec<u8>, bytes: &[u8], limit: usize) -> bool {
    if payload
        .len()
        .checked_add(bytes.len())
        .is_none_or(|n| n > limit)
    {
        return false;
    }
    payload.extend_from_slice(bytes);
    true
}

fn list_visible_assets_response_fits<T: Serialize>(
    response: &T,
    frame_limit: usize,
) -> io::Result<bool> {
    Ok(serialized_json_len(response)? <= frame_limit)
}

/// Zero-allocation 3-way merge of strictly ascending `&str` iterators with
/// inline deduplication.
struct SortedMerge3<A, B, C>
where
    A: Iterator,
    B: Iterator<Item = A::Item>,
    C: Iterator<Item = A::Item>,
{
    a: std::iter::Peekable<A>,
    b: std::iter::Peekable<B>,
    c: std::iter::Peekable<C>,
}

impl<A, B, C> SortedMerge3<A, B, C>
where
    A: Iterator,
    B: Iterator<Item = A::Item>,
    C: Iterator<Item = A::Item>,
{
    fn new(a: A, b: B, c: C) -> Self {
        Self {
            a: a.peekable(),
            b: b.peekable(),
            c: c.peekable(),
        }
    }
}

impl<'a, A, B, C> Iterator for SortedMerge3<A, B, C>
where
    A: Iterator<Item = &'a str>,
    B: Iterator<Item = &'a str>,
    C: Iterator<Item = &'a str>,
{
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let min = [
            self.a.peek().copied(),
            self.b.peek().copied(),
            self.c.peek().copied(),
        ]
        .into_iter()
        .flatten()
        .min()?;
        while self.a.peek().copied() == Some(min) {
            self.a.next();
        }
        while self.b.peek().copied() == Some(min) {
            self.b.next();
        }
        while self.c.peek().copied() == Some(min) {
            self.c.next();
        }
        Some(min)
    }
}

fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.as_bytes().cmp(b.as_bytes())
    } else {
        a.encode_utf16().cmp(b.encode_utf16())
    }
}

fn collect_glob_member_parts_mapped(
    context: &AssetRpcContext<'_>,
    package: &str,
    pattern: &str,
    is_generated: impl Fn(&str) -> bool,
    exists: impl Fn(&str) -> io::Result<bool>,
    map_output: impl Fn(&str) -> Option<String>,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let disk = context.workspace.find_assets(package, pattern)?;
    debug_assert!(disk.windows(2).all(|pair| pair[0] < pair[1]));

    let merged = SortedMerge3::new(
        disk.iter().map(String::as_str),
        context
            .visibility
            .generated_assets(package, pattern)
            .map(String::as_str),
        glob_candidates(context.overlay, package, pattern)
            .filter(|asset| asset_matches_glob(asset, package, pattern))
            .map(String::as_str),
    );

    let mut sources = Vec::new();
    let mut generated = Vec::new();
    let mut sources_all_ascii = true;
    let mut generated_all_ascii = true;

    for asset in merged {
        if context.is_blocked(asset) || !exists(asset)? {
            continue;
        }
        let Some(output) = map_output(asset) else {
            continue;
        };
        if is_generated(asset) {
            generated_all_ascii &= output.is_ascii();
            generated.push(output);
        } else {
            sources_all_ascii &= output.is_ascii();
            sources.push(output);
        }
    }

    // AssetId.compareTo uses Dart String ordering (UTF-16 code units).
    // Merged inputs are already in strictly ascending UTF-8 order, which is
    // identical to UTF-16 order whenever every element is ASCII.
    if !sources_all_ascii {
        sources.sort_unstable_by(|a, b| cmp_utf16(a, b));
    }
    if !generated_all_ascii {
        generated.sort_unstable_by(|a, b| cmp_utf16(a, b));
    }
    Ok((sources, generated))
}

pub(super) fn collect_glob_members(
    context: &AssetRpcContext<'_>,
    package: &str,
    pattern: &str,
    is_generated: impl Fn(&str) -> bool,
    exists: impl Fn(&str) -> io::Result<bool>,
) -> io::Result<Vec<String>> {
    let (mut sources, generated) = collect_glob_member_parts_mapped(
        context,
        package,
        pattern,
        is_generated,
        exists,
        |asset| Some(asset.to_owned()),
    )?;
    sources.extend(generated);
    Ok(sources)
}

fn collect_visible_package_paths(
    context: &AssetRpcContext<'_>,
    package: &str,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let prefix = format!("{package}|");
    collect_glob_member_parts_mapped(
        context,
        package,
        "**",
        |asset| context.visibility.location(asset).is_some(),
        |asset| {
            asset_exists(
                context.workspace,
                asset,
                context.overlay,
                context.visibility,
            )
        },
        |asset| asset.strip_prefix(&prefix).map(str::to_owned),
    )
}

fn asset_exists(
    workspace: &dyn WorkerWorkspace,
    asset: &str,
    overlay: &BTreeMap<String, Arc<[u8]>>,
    visibility: &AssetVisibility,
) -> io::Result<bool> {
    if overlay.contains_key(asset) {
        return Ok(true);
    }
    match visibility.location(asset) {
        Some(build_to) => workspace.asset_exists_at(asset, build_to),
        None => match workspace.source_path_for_asset(asset) {
            Ok(path) => Ok(path.is_file()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        },
    }
}

fn asset_request_build_id(request: &AssetRequest) -> io::Result<u64> {
    request
        .build_id
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "asset request has no build_id"))
}

pub(super) fn batch_asset_request_context<'a>(
    request: &AssetRequest,
    requests: &'a [BuildRequest],
) -> io::Result<(u64, &'a BuildRequest)> {
    let build_id = asset_request_build_id(request)?;
    let index = usize::try_from(build_id).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("asset request build_id is too large: {build_id}"),
        )
    })?;
    let active_request = requests.get(index).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("asset request build_id is out of range: {build_id}"),
        )
    })?;
    Ok((build_id, active_request))
}

pub(super) fn validate_asset_request_context(
    request: &AssetRequest,
    active_request: &BuildRequest,
    expected_build_id: u64,
) -> io::Result<()> {
    let build_id = asset_request_build_id(request)?;
    if build_id != expected_build_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "asset request build_id mismatch: expected {expected_build_id}, got {build_id}"
            ),
        ));
    }

    let phase = request
        .phase
        .and_then(|phase| u32::try_from(phase).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "asset request has invalid phase",
            )
        })?;
    if phase != active_request.phase {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "asset request phase mismatch: expected {}, got {phase}",
                active_request.phase
            ),
        ));
    }

    let kind = match request.kind.as_deref() {
        Some("normal") => BuilderKind::Normal,
        Some("post_process") => BuilderKind::PostProcess,
        Some(kind) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("asset request has invalid kind: {kind}"),
            ));
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "asset request has no kind",
            ));
        }
    };
    let expected_kind = build_request_kind(active_request);
    if kind != expected_kind {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "asset request kind mismatch: expected {}, got {}",
                if expected_kind == BuilderKind::PostProcess {
                    "post_process"
                } else {
                    "normal"
                },
                if kind == BuilderKind::PostProcess {
                    "post_process"
                } else {
                    "normal"
                }
            ),
        ));
    }
    Ok(())
}

enum ReadResult {
    /// Bytes held only in the in-memory overlay; still sent as a binary frame.
    Bytes(Arc<[u8]>),
    /// Current bytes live at this absolute filesystem path; the worker reads
    /// them directly.
    Path(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
enum CanReadResult {
    Missing,
    /// Readable, but current bytes are held only in memory (overlay or
    /// filtered snapshot bytes), so the worker must use `read` to fetch them.
    MemoryOnly,
    /// Readable and backed by this absolute filesystem path (source, cache, or
    /// spooled filtered snapshot); the worker may read it directly.
    Path(PathBuf),
}

fn resolve_can_read(
    context: &AssetRpcContext<'_>,
    asset: &str,
    mut filtered_evidence: Option<FilteredAssetEvidence<'_>>,
) -> io::Result<CanReadResult> {
    if context.is_blocked(asset) {
        return Ok(CanReadResult::Missing);
    }
    if context.overlay.contains_key(asset) {
        return Ok(CanReadResult::MemoryOnly);
    }
    if let Some(evidence) = filtered_evidence.as_mut()
        && evidence
            .lazy
            .is_untracked_filtered_source(asset, evidence.lazy_specs)
    {
        let observed =
            observe_filtered_source(context.workspace, asset, context.visibility, evidence.lazy)?;
        return Ok(match observed.content {
            FilteredSourceContent::Missing => CanReadResult::Missing,
            // Keep in-memory filtered snapshots on the binary read path so
            // the worker cannot bypass the frozen bytes via a live disk path.
            FilteredSourceContent::Bytes(_) => CanReadResult::MemoryOnly,
            FilteredSourceContent::Spool(spool) => CanReadResult::Path(spool.path().to_path_buf()),
        });
    }
    match asset_disk_path(context.workspace, asset, context.visibility) {
        Ok(path) => Ok(CanReadResult::Path(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CanReadResult::Missing),
        Err(error) => Err(error),
    }
}

fn can_read_response(id: u64, result: &CanReadResult) -> AssetResponse<'_> {
    match result {
        CanReadResult::Missing => AssetResponse::can_read(id, false, None),
        CanReadResult::MemoryOnly => AssetResponse::can_read(id, true, None),
        CanReadResult::Path(path) => {
            AssetResponse::can_read(id, true, Some(path.to_string_lossy()))
        }
    }
}

/// Resolve a declared generated asset or an eligible package source.
fn asset_disk_path(
    workspace: &dyn WorkerWorkspace,
    asset: &str,
    visibility: &AssetVisibility,
) -> io::Result<PathBuf> {
    let path = match visibility.location(asset) {
        Some(BuildTo::Cache) => workspace.cache_path_for_asset(asset)?,
        Some(BuildTo::Source) => workspace.path_for_asset(asset)?,
        None => workspace.source_path_for_asset(asset)?,
    };
    if path.is_file() {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("asset not found: {asset}"),
        ))
    }
}

#[cfg(test)]
mod batch_response_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overlay_batch_stops_before_allocating_or_copying_past_the_limit() {
        let mut payload = Vec::new();
        assert!(append_overlay_bytes(&mut payload, &[1, 2], 4));
        assert!(append_overlay_bytes(&mut payload, &[3, 4], 4));
        let capacity = payload.capacity();
        for bytes in [&[5][..], &[5, 6, 7, 8, 9][..]] {
            assert!(!append_overlay_bytes(&mut payload, bytes, 4));
            assert_eq!(payload, [1, 2, 3, 4]);
            assert_eq!(payload.capacity(), capacity);
        }
        let mut empty = Vec::new();
        assert!(!append_overlay_bytes(&mut empty, &[1, 2, 3, 4, 5], 4));
        assert!(empty.is_empty());
        assert_eq!(empty.capacity(), 0);
    }

    #[test]
    fn resolve_assets_checks_metadata_and_binary_overhead_at_the_limit() {
        let entries = [ResolvedAssetEntry::Path {
            path: "/app/lib/a.dart".to_string(),
        }];
        for payload_length in [0, 32] {
            let response = AssetResponse::resolve_assets(7, &entries, payload_length);
            let metadata_length = serde_json::to_vec(&response).unwrap().len();
            let length = metadata_length + payload_length + if payload_length == 0 { 0 } else { 8 };
            assert!(resolve_assets_response_fits(&response, payload_length, length).unwrap());
            assert!(!resolve_assets_response_fits(&response, payload_length, length - 1).unwrap());
        }
        let declined =
            serde_json::to_value(AssetResponse::error(7, OVERSIZED_RESOLVE_ASSETS_ERROR)).unwrap();
        assert_eq!(declined["ok"], false);
        assert_eq!(declined["id"], 7);
        assert_eq!(declined["type"], "asset_response");
        assert!(declined.get("assets").is_none());
    }

    #[test]
    fn resolve_assets_declines_oversized_overlay_without_allocating_it() {
        let entries = [ResolvedAssetEntry::Bytes {
            offset: 0,
            length: MAX_FRAME_LENGTH,
        }];
        for payload_length in [MAX_FRAME_LENGTH, usize::MAX] {
            let response = AssetResponse::resolve_assets(9, &entries, payload_length);
            assert!(
                !resolve_assets_response_fits(&response, payload_length, MAX_FRAME_LENGTH).unwrap()
            );
        }
    }

    #[test]
    fn typed_asset_responses_match_protocol_wire_schema() {
        assert_eq!(
            serde_json::to_value(AssetResponse::binary_read(10, 123)).unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 10,
                "ok": true,
                "encoding": "raw",
                "length": 123,
            })
        );
        assert_eq!(
            serde_json::to_value(AssetResponse::path_read(
                11,
                Cow::Borrowed("/app/lib/a.dart")
            ))
            .unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 11,
                "ok": true,
                "path": "/app/lib/a.dart",
            })
        );
        assert_eq!(
            serde_json::to_value(AssetResponse::can_read(12, true, None)).unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 12,
                "ok": true,
                "value": true,
            })
        );
        assert_eq!(
            serde_json::to_value(AssetResponse::can_read(
                120,
                true,
                Some(Cow::Borrowed("/app/lib/a.dart")),
            ))
            .unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 120,
                "ok": true,
                "value": true,
                "path": "/app/lib/a.dart",
            })
        );
        let found = vec!["app|lib/a.dart".to_string()];
        assert_eq!(
            serde_json::to_value(AssetResponse::find_assets(13, &found)).unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 13,
                "ok": true,
                "assets": ["app|lib/a.dart"],
            })
        );
        let entries = [
            ResolvedAssetEntry::Path {
                path: "/app/lib/a.dart".to_string(),
            },
            ResolvedAssetEntry::Bytes {
                offset: 0,
                length: 4,
            },
            ResolvedAssetEntry::NotFound,
        ];
        assert_eq!(
            serde_json::to_value(AssetResponse::resolve_assets(14, &entries[..1], 0)).unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 14,
                "ok": true,
                "assets": [{"status": "path", "path": "/app/lib/a.dart"}],
            })
        );
        assert_eq!(
            serde_json::to_value(AssetResponse::resolve_assets(15, &entries, 4)).unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 15,
                "ok": true,
                "assets": [
                    {"status": "path", "path": "/app/lib/a.dart"},
                    {"status": "bytes", "offset": 0, "length": 4},
                    {"status": "not_found"},
                ],
                "encoding": "raw",
                "length": 4,
            })
        );
        assert_eq!(
            serde_json::to_value(AssetResponse::error(16, "asset not found: app|lib/x.dart"))
                .unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 16,
                "ok": false,
                "error": "asset not found: app|lib/x.dart",
            })
        );
    }

    #[test]
    fn filtered_source_read_accounts_for_binary_metadata_at_the_frame_limit() {
        let metadata = json!({
            "v": 1,
            "type": "asset_response",
            "id": u64::MAX,
            "ok": true,
            "encoding": "raw",
            // Use the maximum frame length's nine digits when measuring the
            // metadata overhead. The boundary payload length has the same
            // number of digits.
            "length": MAX_FRAME_LENGTH,
        });
        let overhead =
            BINARY_ASSET_RESPONSE_MAGIC.len() + 4 + serde_json::to_vec(&metadata).unwrap().len();
        let largest_payload = MAX_FRAME_LENGTH - overhead;
        assert!(asset_response_fits(largest_payload).unwrap());
        assert!(!asset_response_fits(largest_payload + 1).unwrap());
    }

    #[test]
    fn source_spool_lives_until_its_shared_observation_is_dropped() {
        let spool = spool_source_bytes(b"pinned source bytes").unwrap();
        let path = spool.path().to_path_buf();
        assert_eq!(fs::read(&path).unwrap(), b"pinned source bytes");
        drop(spool);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn source_spool_is_owner_only_when_created() {
        use std::os::unix::fs::PermissionsExt;

        let spool = spool_source_bytes(b"private source bytes").unwrap();
        let mode = fs::metadata(spool.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }

    struct TempWorkspace {
        _dir: crate::test_support::TempDir,
        root: PathBuf,
        workspace: crate::test_support::TestWorkspace,
    }

    impl TempWorkspace {
        fn new(name: &str) -> Self {
            let (dir, workspace) =
                crate::test_support::TempDir::workspace(&format!("asset-rpc-{name}"), "app")
                    .unwrap();
            let root = dir.path().to_path_buf();
            Self {
                _dir: dir,
                root,
                workspace,
            }
        }
    }

    fn test_builder_definition(
        id: &str,
        build_to: BuildTo,
        phase: u32,
    ) -> bra_model::builder::BuilderDefinition {
        bra_model::builder::BuilderDefinition {
            adds_to_library: false,
            id: id.to_owned(),
            kind: BuilderKind::Normal,
            extensions: vec![bra_model::builder::BuilderExtension {
                input_suffix: ".in".to_owned(),
                input_match: bra_model::builder::InputMatch::Suffix,
                input_is_anchored: false,
                output_suffixes: vec![".txt".to_owned()],
            }],
            post_process_input_extensions: Vec::new(),
            build_to,
            phase,
            is_optional: false,
            output_is_optional: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        }
    }

    fn test_build_spec(id: &str, build_to: BuildTo, phase: u32, output: &str) -> BuildSpec {
        Arc::new(bra_model::plan::BuildAction {
            instance: Arc::new(bra_model::plan::BuilderInstance {
                builder: Arc::new(test_builder_definition(id, build_to, phase)),
                target: "app:app".to_owned(),
                package: "app".to_owned(),
                is_root: true,
                phase,
                instance_key: id.to_owned(),
                options: serde_json::Map::new(),
                part_directive_suffix: None,
                api_cutoff: false,
            }),
            input: "app|lib/input.in".to_owned(),
            outputs: vec![output.to_owned()],
        })
    }

    #[test]
    fn collect_glob_members_orders_sources_before_generated_in_utf16_order() {
        let temp = TempWorkspace::new("utf16");
        fs::write(temp.root.join("lib/z_source.txt"), b"disk source").unwrap();

        let src_supp = "app|lib/\u{10000}_src.txt";
        let src_pua = "app|lib/\u{E000}_src.txt";
        let src_ascii = "app|lib/z_source.txt";
        let gen_ascii = "app|lib/a_gen.txt";
        let gen_supp = "app|lib/\u{10000}_gen.txt";
        let gen_pua = "app|lib/\u{E000}_gen.txt";

        // Confirm our chosen characters disagree between UTF-8 and UTF-16 order.
        assert!(src_pua < src_supp);
        assert!(src_supp.encode_utf16().cmp(src_pua.encode_utf16()).is_lt());

        let mut overlay = BTreeMap::new();
        for asset in [src_supp, src_pua, gen_ascii, gen_supp, gen_pua] {
            overlay.insert(asset.to_owned(), Arc::from(&b"data"[..]));
        }
        let generated_set = BTreeSet::from([gen_ascii, gen_supp, gen_pua]);
        let deleted = BTreeSet::new();
        let visibility = AssetVisibility::default();
        let context = AssetRpcContext {
            workspace: &temp.workspace,
            overlay: &overlay,
            deleted_overlay: &deleted,
            visibility: &visibility,
            phase: 1,
            kind: BuilderKind::Normal,
        };

        let members = collect_glob_members(
            &context,
            "app",
            "lib/*.txt",
            |asset| generated_set.contains(asset),
            |asset| asset_exists(&temp.workspace, asset, &overlay, &visibility),
        )
        .unwrap();

        assert_eq!(
            members,
            vec![
                src_ascii.to_owned(),
                src_supp.to_owned(),
                src_pua.to_owned(),
                gen_ascii.to_owned(),
                gen_supp.to_owned(),
                gen_pua.to_owned(),
            ]
        );
    }

    #[test]
    fn collect_glob_members_distinguishes_location_vs_specs_predicates() {
        let temp = TempWorkspace::new("predicate");
        let prev_output = "app|lib/a_prev.txt";
        let curr_output = "app|lib/b_curr.txt";
        let plain_source = "app|lib/m_source.txt";

        fs::write(temp.root.join("lib/a_prev.txt"), b"previous output").unwrap();
        fs::write(temp.root.join("lib/m_source.txt"), b"plain source").unwrap();

        let curr_spec = test_build_spec("app:curr", BuildTo::Source, 0, curr_output);
        let specs = BTreeMap::from([(curr_output.to_owned(), curr_spec.clone())]);

        let mut prev_state = bra_model::graph::GraphState::default();
        prev_state.actions.insert(
            "app:app|app:prev|app|lib/old.in".to_owned(),
            bra_model::graph::ActionState {
                builder: "app:prev".to_owned(),
                outputs: vec![prev_output.to_owned()],
                ..bra_model::graph::ActionState::default()
            },
        );
        let mut definitions = BTreeMap::new();
        definitions.insert(
            "app:prev".to_owned(),
            Arc::new(test_builder_definition("app:prev", BuildTo::Source, 0)),
        );
        let config = bra_model::builder::RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions,
        };
        let visibility = AssetVisibility::from_specs(&[curr_spec], &prev_state, &config);
        assert_eq!(visibility.location(prev_output), Some(BuildTo::Source));
        assert_eq!(visibility.location(curr_output), Some(BuildTo::Source));
        assert_eq!(visibility.location(plain_source), None);

        let overlay = BTreeMap::from([(curr_output.to_owned(), Arc::from(&b"current"[..]))]);
        let deleted = BTreeSet::new();
        let context = AssetRpcContext {
            workspace: &temp.workspace,
            overlay: &overlay,
            deleted_overlay: &deleted,
            visibility: &visibility,
            phase: 1,
            kind: BuilderKind::Normal,
        };

        let by_location = collect_glob_members(
            &context,
            "app",
            "lib/*.txt",
            |asset| visibility.location(asset).is_some(),
            |asset| asset_exists(&temp.workspace, asset, &overlay, &visibility),
        )
        .unwrap();
        assert_eq!(
            by_location,
            vec![
                plain_source.to_owned(),
                prev_output.to_owned(),
                curr_output.to_owned(),
            ]
        );

        let by_specs = collect_glob_members(
            &context,
            "app",
            "lib/*.txt",
            |asset| specs.contains_key(asset),
            |asset| asset_exists(&temp.workspace, asset, &overlay, &visibility),
        )
        .unwrap();
        assert_eq!(
            by_specs,
            vec![
                prev_output.to_owned(),
                plain_source.to_owned(),
                curr_output.to_owned(),
            ]
        );
    }

    #[test]
    fn resolve_can_read_returns_disk_path_and_omits_path_for_memory_or_missing() {
        let temp = TempWorkspace::new("can-read-path");
        let source_path = temp.root.join("lib/model.dart");
        fs::write(&source_path, b"class Model {}").unwrap();
        let cache_asset = "app|lib/cached.g.part";
        let cache_path = temp.workspace.cache_path_for_asset(cache_asset).unwrap();
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"// cached").unwrap();

        let cache_spec = test_build_spec("app:cache", BuildTo::Cache, 0, cache_asset);
        let config = bra_model::builder::RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        };
        let visibility = AssetVisibility::from_specs(
            &[cache_spec],
            &bra_model::graph::GraphState::default(),
            &config,
        );
        let overlay = BTreeMap::from([(
            "app|lib/overlay.g.part".to_owned(),
            Arc::from(&b"// overlay"[..]),
        )]);
        let deleted = BTreeSet::from(["app|lib/deleted.dart".to_owned()]);
        fs::write(temp.root.join("lib/deleted.dart"), b"// deleted").unwrap();

        let phase1 = AssetRpcContext {
            workspace: &temp.workspace,
            overlay: &overlay,
            deleted_overlay: &deleted,
            visibility: &visibility,
            phase: 1,
            kind: BuilderKind::Normal,
        };
        let phase0 = AssetRpcContext { phase: 0, ..phase1 };

        let disk = resolve_can_read(&phase1, "app|lib/model.dart", None).unwrap();
        assert_eq!(disk, CanReadResult::Path(source_path.clone()));
        let disk_json = serde_json::to_value(can_read_response(1, &disk)).unwrap();
        assert_eq!(disk_json["value"], true);
        assert_eq!(disk_json["path"], source_path.to_string_lossy().as_ref());

        let cached = resolve_can_read(&phase1, cache_asset, None).unwrap();
        assert_eq!(cached, CanReadResult::Path(cache_path));

        // Same-phase generated output is blocked even though its cache file exists.
        let blocked = resolve_can_read(&phase0, cache_asset, None).unwrap();
        assert_eq!(blocked, CanReadResult::Missing);
        let blocked_json = serde_json::to_value(can_read_response(2, &blocked)).unwrap();
        assert_eq!(blocked_json["value"], false);
        assert!(blocked_json.get("path").is_none());

        // Deleted overlay hides an existing disk file.
        let hidden = resolve_can_read(&phase1, "app|lib/deleted.dart", None).unwrap();
        assert_eq!(hidden, CanReadResult::Missing);

        // In-memory overlay returns true without a filesystem path.
        let mem = resolve_can_read(&phase1, "app|lib/overlay.g.part", None).unwrap();
        assert_eq!(mem, CanReadResult::MemoryOnly);
        let mem_json = serde_json::to_value(can_read_response(3, &mem)).unwrap();
        assert_eq!(mem_json["value"], true);
        assert!(mem_json.get("path").is_none());

        // Untracked filtered source pinned in memory omits path so reads fetch
        // the frozen bytes rather than live disk.
        let mut lazy = LazyBuildState::filtered(
            bra_model::graph::GraphState::default(),
            BTreeMap::new(),
            true,
            false,
        );
        let specs = BTreeMap::new();
        let filtered = resolve_can_read(
            &phase1,
            "app|lib/model.dart",
            Some(FilteredAssetEvidence {
                lazy: &mut lazy,
                lazy_specs: &specs,
            }),
        )
        .unwrap();
        assert_eq!(filtered, CanReadResult::MemoryOnly);
    }

    #[test]
    fn list_visible_assets_response_schema_and_frame_limit_guard() {
        let sources = vec!["lib/a.dart".to_string()];
        let generated = vec!["lib/a.g.part".to_string()];
        let response = AssetResponse::list_visible(16, &sources, &generated);
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({
                "v": 1,
                "type": "asset_response",
                "id": 16,
                "ok": true,
                "sources": ["lib/a.dart"],
                "generated": ["lib/a.g.part"],
            })
        );
        let exact_length = serde_json::to_vec(&response).unwrap().len();
        assert!(list_visible_assets_response_fits(&response, exact_length).unwrap());
        assert!(!list_visible_assets_response_fits(&response, exact_length - 1).unwrap());
    }

    #[test]
    fn collect_visible_package_paths_partitions_and_orders_with_phase_visibility() {
        let temp = TempWorkspace::new("list-visible-assets");
        fs::write(temp.root.join("lib/z.dart"), b"class Z {}").unwrap();
        fs::write(temp.root.join("lib/a.dart"), b"class A {}").unwrap();
        fs::write(temp.root.join("lib/deleted.dart"), b"class Deleted {}").unwrap();

        let phase0_cache = "app|lib/a.g.part";
        let phase0_cache_path = temp.workspace.cache_path_for_asset(phase0_cache).unwrap();
        fs::create_dir_all(phase0_cache_path.parent().unwrap()).unwrap();
        fs::write(&phase0_cache_path, b"// part").unwrap();

        let phase0_overlay = "app|lib/b.freezed.dart";
        let phase1_future = "app|lib/a.g.dart";
        fs::write(temp.root.join("lib/a.g.dart"), b"// stale future output").unwrap();

        let specs = [
            test_build_spec("app:p0_cache", BuildTo::Cache, 0, phase0_cache),
            test_build_spec("app:p0_source", BuildTo::Source, 0, phase0_overlay),
            test_build_spec("app:p1_source", BuildTo::Source, 1, phase1_future),
        ];
        let config = bra_model::builder::RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        };
        let visibility =
            AssetVisibility::from_specs(&specs, &bra_model::graph::GraphState::default(), &config);
        let overlay = BTreeMap::from([(phase0_overlay.to_owned(), Arc::from(&b"// freezed"[..]))]);
        let deleted = BTreeSet::from(["app|lib/deleted.dart".to_owned()]);

        let phase0 = AssetRpcContext {
            workspace: &temp.workspace,
            overlay: &overlay,
            deleted_overlay: &deleted,
            visibility: &visibility,
            phase: 0,
            kind: BuilderKind::Normal,
        };
        let phase1 = AssetRpcContext { phase: 1, ..phase0 };
        let phase2 = AssetRpcContext { phase: 2, ..phase0 };

        // Phase 0 hides phase 0 and phase 1 generated outputs and deleted files.
        let (p0_sources, p0_generated) = collect_visible_package_paths(&phase0, "app").unwrap();
        let p0_lib_sources: Vec<&str> = p0_sources
            .iter()
            .map(String::as_str)
            .filter(|path| !path.starts_with(".dart_tool/"))
            .collect();
        assert_eq!(
            p0_lib_sources,
            vec!["lib/a.dart", "lib/z.dart", "pubspec.yaml"]
        );
        assert!(p0_generated.is_empty());

        // Phase 1 exposes phase 0 outputs (cache + overlay) in UTF-16 order while
        // still hiding phase 1's own output (lib/a.g.dart).
        let (p1_sources, p1_generated) = collect_visible_package_paths(&phase1, "app").unwrap();
        let p1_lib_sources: Vec<&str> = p1_sources
            .iter()
            .map(String::as_str)
            .filter(|path| !path.starts_with(".dart_tool/"))
            .collect();
        assert_eq!(
            p1_lib_sources,
            vec!["lib/a.dart", "lib/z.dart", "pubspec.yaml"]
        );
        assert_eq!(p1_generated, vec!["lib/a.g.part", "lib/b.freezed.dart"]);

        // Combined sources + generated match collect_glob_members("**") exactly.
        let p1_expected = collect_glob_members(
            &phase1,
            "app",
            "**",
            |asset| visibility.location(asset).is_some(),
            |asset| asset_exists(&temp.workspace, asset, &overlay, &visibility),
        )
        .unwrap();
        let p1_combined: Vec<String> = p1_sources
            .iter()
            .chain(p1_generated.iter())
            .map(|path| format!("app|{path}"))
            .collect();
        assert_eq!(p1_combined, p1_expected);

        // Phase 2 exposes phase 1's output as well.
        let (_, p2_generated) = collect_visible_package_paths(&phase2, "app").unwrap();
        assert_eq!(
            p2_generated,
            vec!["lib/a.g.dart", "lib/a.g.part", "lib/b.freezed.dart"]
        );
    }

    #[test]
    fn collect_visible_package_paths_preserves_utf16_order_dedup_and_disk_existence_checks() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = TempWorkspace::new("glob-merge-utf16-exists");
        // Mix ASCII, BMP PUA (U+E000), and supplementary (U+10000) across disk,
        // visibility.locations, and overlay to exercise all 3 merge inputs.
        let src_ascii = "app|lib/a.txt";
        let src_pua = "app|lib/\u{E000}.txt";
        let src_supp = "app|lib/\u{10000}.txt";
        let gen_cache_stale = "app|lib/stale_cache.txt";
        let gen_pua = "app|lib/g_\u{E000}.txt";
        let gen_supp = "app|lib/g_\u{10000}.txt";
        let gen_both = "app|lib/g_both.txt";

        fs::write(temp.root.join("lib/a.txt"), b"a").unwrap();
        fs::write(temp.root.join("lib/\u{E000}.txt"), b"pua").unwrap();
        fs::write(temp.root.join("lib/\u{10000}.txt"), b"supp").unwrap();
        // Stale file at source path whose declared location is BuildTo::Cache
        // (with no cache file on disk) must be filtered by existence check.
        fs::write(temp.root.join("lib/stale_cache.txt"), b"stale").unwrap();
        fs::write(temp.root.join("lib/g_both.txt"), b"disk copy").unwrap();

        let specs = [
            test_build_spec("app:cache", BuildTo::Cache, 0, gen_cache_stale),
            test_build_spec("app:gen_pua", BuildTo::Source, 0, gen_pua),
            test_build_spec("app:gen_supp", BuildTo::Source, 0, gen_supp),
            test_build_spec("app:gen_both", BuildTo::Source, 0, gen_both),
        ];
        let config = bra_model::builder::RustBuildConfig {
            asset_sources: None,
            builders: Vec::new(),
            worker_entrypoint: None,
            manifest_signature: None,
            trigger_digest: None,
            definitions: BTreeMap::new(),
        };
        let visibility =
            AssetVisibility::from_specs(&specs, &bra_model::graph::GraphState::default(), &config);
        // gen_both appears in all 3 streams (disk, visibility.locations, overlay).
        let overlay = BTreeMap::from([
            (gen_pua.to_owned(), Arc::from(&b"gen-pua"[..])),
            (gen_supp.to_owned(), Arc::from(&b"gen-supp"[..])),
            (gen_both.to_owned(), Arc::from(&b"overlay copy"[..])),
        ]);
        let deleted = BTreeSet::new();
        let context = AssetRpcContext {
            workspace: &temp.workspace,
            overlay: &overlay,
            deleted_overlay: &deleted,
            visibility: &visibility,
            phase: 1,
            kind: BuilderKind::Normal,
        };

        // Verify disk existence checks are still invoked for every non-blocked candidate.
        let exists_calls = AtomicUsize::new(0);
        let members = collect_glob_members(
            &context,
            "app",
            "lib/*.txt",
            |asset| visibility.location(asset).is_some(),
            |asset| {
                exists_calls.fetch_add(1, Ordering::Relaxed);
                asset_exists(&temp.workspace, asset, &overlay, &visibility)
            },
        )
        .unwrap();
        // 7 distinct candidates (src_ascii, src_pua, src_supp, gen_cache_stale,
        // gen_pua, gen_supp, gen_both) with gen_both deduplicated across 3 streams.
        assert_eq!(exists_calls.load(Ordering::Relaxed), 7);
        assert_eq!(
            members,
            vec![
                src_ascii.to_owned(),
                src_supp.to_owned(),
                src_pua.to_owned(),
                gen_both.to_owned(),
                gen_supp.to_owned(),
                gen_pua.to_owned(),
            ]
        );

        let (sources, generated) = collect_visible_package_paths(&context, "app").unwrap();
        let txt_sources: Vec<&str> = sources
            .iter()
            .map(String::as_str)
            .filter(|p| p.ends_with(".txt"))
            .collect();
        assert_eq!(
            txt_sources,
            vec!["lib/a.txt", "lib/\u{10000}.txt", "lib/\u{E000}.txt"]
        );
        assert_eq!(
            generated,
            vec![
                "lib/g_both.txt",
                "lib/g_\u{10000}.txt",
                "lib/g_\u{E000}.txt",
            ]
        );
    }
}
