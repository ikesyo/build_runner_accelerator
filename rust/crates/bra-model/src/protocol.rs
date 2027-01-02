use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::Arc;

pub const BINARY_ASSET_RESPONSE_MAGIC: &[u8; 4] = b"BRAB";
pub const BINARY_BUILD_RESULT_MAGIC: &[u8; 4] = b"BRAR";
pub const MAX_FRAME_LENGTH: usize = 256 * 1024 * 1024;
pub const IPC_BUFFER_CAPACITY: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct BuildOutput {
    pub asset: String,
    pub bytes: Arc<[u8]>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Diagnostic {
    pub level: String,
    pub message: String,
    #[serde(default)]
    pub asset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
pub struct GlobRead {
    pub package: String,
    pub pattern: String,
}

/// A unit API fingerprint bound to the content digest of the unit
/// that produced it (ADR 0056). Workers report the digest of the
/// exact content they fingerprinted, so the frontend can reject
/// baseline evidence whose bytes are not the committed snapshot's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiFingerprintRecord {
    /// Bare BLAKE3 hex of the fingerprinted content (no `b3-` prefix,
    /// unlike snapshot digests).
    pub digest: String,
    pub fingerprint: String,
}

/// Merges fingerprint reports into `target`, degrading a disagreement
/// to `None` (evidence dropped) instead of letting the later report
/// win. Two reports for the same asset disagree only when they were
/// learned from different bytes, which a mid-build edit can cause
/// when several workers (or successive results) observe the asset at
/// different times; outputs may have been generated against either
/// observation, so neither report can be trusted as their basis.
/// Once degraded, an entry stays `None` for the rest of the merge
/// scope: a further report cannot resurrect it.
pub fn merge_fingerprint_reports(
    target: &mut BTreeMap<String, Option<ApiFingerprintRecord>>,
    incoming: BTreeMap<String, Option<ApiFingerprintRecord>>,
) {
    for (asset, record) in incoming {
        match target.entry(asset) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(record);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if *entry.get() != record {
                    entry.insert(None);
                }
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BuildResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_us: Option<u64>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_part: Option<SharedPart>,
    #[serde(rename = "type")]
    pub message_type: String,
    pub id: u64,
    pub status: String,
    #[serde(default)]
    pub outputs: Vec<BuildOutput>,
    #[serde(default)]
    pub deleted: Vec<String>,
    #[serde(default)]
    pub reads: Vec<String>,
    #[serde(default)]
    pub stock_inputs: Option<Vec<String>>,
    #[serde(default)]
    pub stock_globs: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    pub resolver_reads: Vec<String>,
    /// Libraries the action touched as source text through the
    /// resolver (ADR 0056), reported under `api-fingerprints-v1`.
    #[serde(default)]
    pub resolver_content_reads: Vec<String>,
    #[serde(default)]
    pub resolver_entrypoints: Vec<String>,
    pub resolver_used: bool,
    #[serde(default)]
    pub glob_reads: Vec<GlobRead>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl BuildResult {
    pub fn empty(spec: &crate::plan::BuildSpec) -> Self {
        Self {
            execution_us: None,
            shared_part: None,
            stock_inputs: Some(Vec::new()),
            stock_globs: Some(BTreeMap::new()),
            message_type: "build_result".to_owned(),
            id: 0,
            status: "success".to_owned(),
            outputs: Vec::new(),
            deleted: Vec::new(),
            reads: vec![spec.input.clone()],
            resolver_reads: Vec::new(),
            resolver_content_reads: Vec::new(),
            resolver_entrypoints: Vec::new(),
            resolver_used: false,
            glob_reads: Vec::new(),
            diagnostics: Vec::new(),
            error: None,
        }
    }

    pub fn not_triggered(spec: &crate::plan::BuildSpec) -> Self {
        Self {
            stock_inputs: Some(vec![spec.input.clone()]),
            status: "not_triggered".to_owned(),
            ..Self::empty(spec)
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SharedPart {
    pub header: String,
    pub imports: String,
    pub source: String,
    pub original: String,
    pub with_part: Option<String>,
    pub without_part: Option<String>,
}

impl SharedPart {
    /// Move transport fields into their distinct domain lifetimes; no source
    /// strings are cloned or retained in the persisted contribution.
    pub fn into_parts(
        self,
    ) -> (
        crate::shared_library::SharedContribution,
        crate::shared_library::SourceEditEvidence,
    ) {
        (
            crate::shared_library::SharedContribution {
                header: self.header,
                imports: self.imports,
                source: self.source,
            },
            crate::shared_library::SourceEditEvidence {
                original: self.original,
                with_part: self.with_part,
                without_part: self.without_part,
            },
        )
    }
}

#[derive(Debug)]
pub struct BinaryFrame {
    pub magic: [u8; 4],
    payload: Vec<u8>,
    bytes_start: usize,
}

impl BinaryFrame {
    pub fn metadata_bytes(&self) -> &[u8] {
        &self.payload[8..self.bytes_start]
    }

    pub fn raw_bytes(&self) -> &[u8] {
        &self.payload[self.bytes_start..]
    }
}

#[cfg(test)]
#[derive(Debug)]
pub enum IncomingFrame {
    Json(Value),
    Binary(BinaryFrame),
}

pub enum IncomingRawFrame<'a> {
    Json(&'a [u8]),
    Binary(BinaryFrame),
}

pub fn reset_retained_buffer(buffer: &mut Vec<u8>) {
    if buffer.capacity() > IPC_BUFFER_CAPACITY {
        *buffer = Vec::new();
    } else {
        buffer.clear();
    }
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, message: &T) -> io::Result<usize> {
    let mut buffer = Vec::new();
    write_frame_buffered(writer, message, &mut buffer)
}

/// Serializes into a caller-owned buffer kept across calls, so repeated
/// frames do not allocate a fresh payload vector each time and the 4-byte
/// length header is written together with the payload in one write.
pub fn write_frame_buffered<W: Write, T: Serialize>(
    writer: &mut W,
    message: &T,
    buffer: &mut Vec<u8>,
) -> io::Result<usize> {
    let result = write_frame_into_buffer(writer, message, buffer);
    reset_retained_buffer(buffer);
    result
}

/// Serializes one length-prefixed JSON IPC frame into `buffer`, leaving the
/// complete frame (4-byte big-endian length header + JSON payload) in `buffer`
/// on success. On error, `buffer` is reset so partial or oversized allocations
/// are not retained.
pub fn encode_frame_into_buffer<T: Serialize>(
    message: &T,
    buffer: &mut Vec<u8>,
) -> io::Result<usize> {
    let result = (|| {
        buffer.clear();
        buffer.resize(4, 0);
        serde_json::to_writer(&mut *buffer, message).map_err(io::Error::other)?;
        let payload_len = buffer.len() - 4;
        if payload_len > MAX_FRAME_LENGTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame exceeds the 256 MiB safety limit",
            ));
        }
        let length = u32::try_from(payload_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "IPC frame is too large"))?;
        buffer[..4].copy_from_slice(&length.to_be_bytes());
        Ok(buffer.len())
    })();
    if result.is_err() {
        reset_retained_buffer(buffer);
    }
    result
}

fn write_frame_into_buffer<W: Write, T: Serialize>(
    writer: &mut W,
    message: &T,
    buffer: &mut Vec<u8>,
) -> io::Result<usize> {
    let frame_size = encode_frame_into_buffer(message, buffer)?;
    writer.write_all(buffer)?;
    writer.flush()?;
    Ok(frame_size)
}

pub fn write_binary_frame_buffered<W: Write, T: Serialize>(
    writer: &mut W,
    metadata: &T,
    bytes: &[u8],
    buffer: &mut Vec<u8>,
) -> io::Result<usize> {
    write_binary_frame_with_magic_buffered(
        writer,
        BINARY_ASSET_RESPONSE_MAGIC,
        metadata,
        bytes,
        buffer,
    )
}

pub fn write_binary_frame_with_magic<W: Write, T: Serialize>(
    writer: &mut W,
    magic: &[u8; 4],
    metadata: &T,
    bytes: &[u8],
) -> io::Result<usize> {
    let mut buffer = Vec::new();
    write_binary_frame_with_magic_buffered(writer, magic, metadata, bytes, &mut buffer)
}

pub fn write_binary_frame_with_magic_buffered<W: Write, T: Serialize>(
    writer: &mut W,
    magic: &[u8; 4],
    metadata: &T,
    bytes: &[u8],
    buffer: &mut Vec<u8>,
) -> io::Result<usize> {
    let result = write_binary_frame_into_buffer(writer, magic, metadata, bytes, buffer);
    reset_retained_buffer(buffer);
    result
}

fn write_binary_frame_into_buffer<W: Write, T: Serialize>(
    writer: &mut W,
    magic: &[u8; 4],
    metadata: &T,
    bytes: &[u8],
    buffer: &mut Vec<u8>,
) -> io::Result<usize> {
    const HEADER_LEN: usize = 12;
    buffer.clear();
    buffer.resize(HEADER_LEN, 0);
    serde_json::to_writer(&mut *buffer, metadata).map_err(io::Error::other)?;
    let metadata_len = buffer.len() - HEADER_LEN;
    let payload_length = magic
        .len()
        .checked_add(4)
        .and_then(|length| length.checked_add(metadata_len))
        .and_then(|length| length.checked_add(bytes.len()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "IPC frame is too large"))?;
    if payload_length > MAX_FRAME_LENGTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame exceeds the 256 MiB safety limit",
        ));
    }
    let metadata_length = u32::try_from(metadata_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "IPC metadata is too large"))?;
    let length = u32::try_from(payload_length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "IPC frame is too large"))?;
    buffer[..4].copy_from_slice(&length.to_be_bytes());
    buffer[4..8].copy_from_slice(magic);
    buffer[8..12].copy_from_slice(&metadata_length.to_be_bytes());
    if buffer.len().saturating_add(bytes.len()) <= IPC_BUFFER_CAPACITY {
        buffer.extend_from_slice(bytes);
        writer.write_all(buffer)?;
    } else {
        writer.write_all(buffer)?;
        writer.write_all(bytes)?;
    }
    writer.flush()?;
    Ok(payload_length + 4)
}

#[cfg(test)]
pub fn read_message_with_size<R: Read>(
    reader: &mut R,
) -> io::Result<Option<(IncomingFrame, usize)>> {
    let mut buffer = Vec::new();
    read_message_with_size_buffered(reader, &mut buffer)
}

#[cfg(test)]
pub fn read_message_with_size_buffered<R: Read>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
) -> io::Result<Option<(IncomingFrame, usize)>> {
    let Some(frame_size) = read_frame_payload(reader, buffer)? else {
        return Ok(None);
    };
    let result = decode_payload_buffered(buffer);
    reset_retained_buffer(buffer);
    Ok(Some((result?, frame_size)))
}

/// Borrows JSON payload bytes from the receive buffer for caller-side decoding.
/// The caller resets the buffer after decoding JSON.
pub fn read_raw_message_with_size_buffered<'a, R: Read>(
    reader: &mut R,
    buffer: &'a mut Vec<u8>,
) -> io::Result<Option<(IncomingRawFrame<'a>, usize)>> {
    let Some(frame_size) = read_frame_payload(reader, buffer)? else {
        return Ok(None);
    };
    let frame = match decode_binary_payload_buffered(buffer) {
        Ok(Some(frame)) => IncomingRawFrame::Binary(frame),
        Ok(None) => IncomingRawFrame::Json(buffer),
        Err(error) => {
            reset_retained_buffer(buffer);
            return Err(error);
        }
    };
    Ok(Some((frame, frame_size)))
}

fn read_frame_payload<R: Read>(reader: &mut R, buffer: &mut Vec<u8>) -> io::Result<Option<usize>> {
    let mut header = [0_u8; 4];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }

    let length = u32::from_be_bytes(header) as usize;
    if length > MAX_FRAME_LENGTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame exceeds the 256 MiB safety limit",
        ));
    }

    buffer.resize(length, 0);
    if let Err(error) = reader.read_exact(buffer) {
        reset_retained_buffer(buffer);
        return Err(error);
    }
    Ok(Some(length + 4))
}

#[cfg(test)]
fn decode_payload_buffered(payload: &mut Vec<u8>) -> io::Result<IncomingFrame> {
    if let Some(frame) = decode_binary_payload_buffered(payload)? {
        return Ok(IncomingFrame::Binary(frame));
    }
    serde_json::from_slice(payload)
        .map(IncomingFrame::Json)
        .map_err(io::Error::other)
}

fn decode_binary_payload_buffered(payload: &mut Vec<u8>) -> io::Result<Option<BinaryFrame>> {
    if payload.starts_with(BINARY_ASSET_RESPONSE_MAGIC)
        || payload.starts_with(BINARY_BUILD_RESULT_MAGIC)
    {
        if payload.len() < 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "binary IPC envelope is truncated",
            ));
        }
        let mut magic = [0_u8; 4];
        magic.copy_from_slice(&payload[..4]);
        let metadata_length = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
        let metadata_start = 8_usize;
        let bytes_start = metadata_start.checked_add(metadata_length).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "IPC metadata is too large")
        })?;
        if bytes_start > payload.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "binary IPC metadata is truncated",
            ));
        }
        return Ok(Some(BinaryFrame {
            magic,
            payload: std::mem::take(payload),
            bytes_start,
        }));
    }

    Ok(None)
}

/// Rejects non-object top-level JSON metadata (such as positional JSON arrays
/// that serde's derived struct deserializers would otherwise accept).
fn ensure_json_object(metadata_bytes: &[u8]) -> io::Result<()> {
    let first = metadata_bytes
        .iter()
        .copied()
        .find(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
    if first != Some(b'{') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "binary IPC metadata must be a JSON object",
        ));
    }
    Ok(())
}

/// Deserializes a present map field into `Some(map)` while rejecting explicit
/// JSON `null` (which `#[serde(default)] Option<BTreeMap<..>>` would conflate
/// with absence). Map values themselves retain their own nullability.
fn deserialize_present_map<'de, D, K, V>(
    deserializer: D,
) -> Result<Option<std::collections::BTreeMap<K, V>>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Ord + Deserialize<'de>,
    V: Deserialize<'de>,
{
    std::collections::BTreeMap::<K, V>::deserialize(deserializer).map(Some)
}

fn protocol_version_error_from_value(value: &Value) -> io::Error {
    let detail = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    let stack = value.get("stack").and_then(Value::as_str);
    match stack {
        Some(stack) if !stack.is_empty() => io::Error::other(format!(
            "unsupported or missing IPC protocol version: {detail}\n{stack}"
        )),
        _ => io::Error::other(format!(
            "unsupported or missing IPC protocol version: {detail}"
        )),
    }
}

fn protocol_version_error(metadata_bytes: &[u8]) -> io::Error {
    if let Ok(value) = serde_json::from_slice::<Value>(metadata_bytes) {
        return protocol_version_error_from_value(&value);
    }
    let detail = std::str::from_utf8(metadata_bytes).unwrap_or("<non-utf8 metadata>");
    io::Error::other(format!(
        "unsupported or missing IPC protocol version: {detail}"
    ))
}

fn decode_binary_metadata<T: serde::de::DeserializeOwned>(metadata_bytes: &[u8]) -> io::Result<T> {
    ensure_json_object(metadata_bytes)?;
    serde_json::from_slice(metadata_bytes).map_err(|error| {
        // Cold error path only: if the JSON object had a missing/mismatched
        // top-level `v`, preserve the protocol-version diagnostic.
        if let Ok(value) = serde_json::from_slice::<Value>(metadata_bytes)
            && value.get("v").and_then(Value::as_u64) != Some(1)
        {
            return protocol_version_error_from_value(&value);
        }
        io::Error::other(error)
    })
}

#[derive(Debug, Deserialize)]
struct BinaryBuildOutput {
    asset: String,
    length: u64,
}

#[derive(Debug, Deserialize)]
struct BinaryBuildResultMetadata {
    #[serde(default)]
    execution_us: Option<u64>,
    #[serde(default)]
    shared_part: Option<SharedPart>,
    v: u32,
    #[serde(rename = "type")]
    message_type: String,
    id: u64,
    status: String,
    encoding: Option<String>,
    outputs: Vec<BinaryBuildOutput>,
    deleted: Vec<String>,
    reads: Vec<String>,
    #[serde(default)]
    stock_inputs: Option<Vec<String>>,
    #[serde(default)]
    stock_globs: Option<BTreeMap<String, Vec<String>>>,
    resolver_reads: Vec<String>,
    #[serde(default)]
    resolver_content_reads: Vec<String>,
    resolver_entrypoints: Vec<String>,
    resolver_used: bool,
    glob_reads: Vec<GlobRead>,
    diagnostics: Vec<Diagnostic>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_map")]
    dep_graph: Option<std::collections::BTreeMap<String, Vec<String>>>,
    #[serde(default, deserialize_with = "deserialize_present_map")]
    api_fingerprints: Option<std::collections::BTreeMap<String, Option<ApiFingerprintRecord>>>,
}

#[derive(Debug)]
pub struct DecodedBuildResult {
    pub result: BuildResult,
    pub dep_graph: Option<std::collections::BTreeMap<String, Vec<String>>>,
    pub api_fingerprints: Option<std::collections::BTreeMap<String, Option<ApiFingerprintRecord>>>,
}

impl BinaryBuildResultMetadata {
    fn decode(self, bytes: &[u8], cursor: &mut usize) -> io::Result<BuildResult> {
        if self.v != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported build result protocol version",
            ));
        }
        if self.message_type != "build_result" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "binary frame is not a build result",
            ));
        }
        if self.encoding.as_deref() != Some("raw") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "build result does not use raw output encoding",
            ));
        }

        let mut outputs = Vec::with_capacity(self.outputs.len());
        for output in self.outputs {
            let length = usize::try_from(output.length).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "build output is too large")
            })?;
            let end = cursor.checked_add(length).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "build output overflows")
            })?;
            if end > bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "build output bytes are truncated",
                ));
            }
            outputs.push(BuildOutput {
                asset: output.asset,
                // Keep one copy per output; do not retain the entire received frame.
                bytes: Arc::from(&bytes[*cursor..end]),
            });
            *cursor = end;
        }

        Ok(BuildResult {
            execution_us: self.execution_us,
            shared_part: self.shared_part,
            message_type: self.message_type,
            id: self.id,
            status: self.status,
            outputs,
            deleted: self.deleted,
            reads: self.reads,
            stock_inputs: self.stock_inputs,
            stock_globs: self.stock_globs,
            resolver_reads: self.resolver_reads,
            resolver_content_reads: self.resolver_content_reads,
            resolver_entrypoints: self.resolver_entrypoints,
            resolver_used: self.resolver_used,
            glob_reads: self.glob_reads,
            diagnostics: self.diagnostics,
            error: self.error,
        })
    }
}

pub fn decode_build_result_frame(frame: BinaryFrame) -> io::Result<BuildResult> {
    decode_build_result_frame_with_evidence(frame).map(|decoded| decoded.result)
}

pub fn decode_build_result_frame_with_evidence(
    frame: BinaryFrame,
) -> io::Result<DecodedBuildResult> {
    if frame.magic != *BINARY_BUILD_RESULT_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected binary frame for build result",
        ));
    }
    let metadata_bytes = frame.metadata_bytes();
    let mut metadata: BinaryBuildResultMetadata = decode_binary_metadata(metadata_bytes)?;
    if metadata.v != 1 {
        return Err(protocol_version_error(metadata_bytes));
    }
    let dep_graph = metadata.dep_graph.take();
    let api_fingerprints = metadata.api_fingerprints.take();
    let bytes = frame.raw_bytes();
    let mut cursor = 0;
    let result = metadata.decode(bytes, &mut cursor)?;
    if cursor != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "build result contains trailing output bytes",
        ));
    }
    Ok(DecodedBuildResult {
        result,
        dep_graph,
        api_fingerprints,
    })
}

#[derive(Debug, Deserialize)]
struct BinaryBuildBatchResultMetadata {
    v: u32,
    #[serde(rename = "type")]
    message_type: String,
    id: u64,
    #[serde(default)]
    encoding: Option<String>,
    results: Vec<BinaryBuildResultMetadata>,
    /// Direct resolver dependency edges the worker's shared loader holds.
    /// Batch-level because every action's result expands through the same
    /// graph, like stock's `previousLibraryCycleGraphLoader`.
    dep_graph: std::collections::BTreeMap<String, Vec<String>>,
    /// Unit API fingerprints the worker's dep walk learned (ADR 0056),
    /// delta-encoded against what it already sent; a null value marks
    /// a unit whose fingerprint is unavailable. Batch-level like the
    /// dep graph: the walk evidence is shared by every action.
    #[serde(default)]
    api_fingerprints: std::collections::BTreeMap<String, Option<ApiFingerprintRecord>>,
}

#[derive(Debug)]
pub struct DecodedBuildBatchResult {
    pub id: u64,
    pub more: bool,
    pub results: Vec<BuildResult>,
    pub dep_graph: std::collections::BTreeMap<String, Vec<String>>,
    pub api_fingerprints: std::collections::BTreeMap<String, Option<ApiFingerprintRecord>>,
}

pub fn decode_build_batch_result_frame(frame: BinaryFrame) -> io::Result<DecodedBuildBatchResult> {
    if frame.magic != *BINARY_BUILD_RESULT_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected binary frame for build batch result",
        ));
    }
    let metadata_bytes = frame.metadata_bytes();
    let metadata: BinaryBuildBatchResultMetadata = decode_binary_metadata(metadata_bytes)?;
    if metadata.v != 1 {
        return Err(protocol_version_error(metadata_bytes));
    }
    let more = match metadata.message_type.as_str() {
        "build_batch_result" => false,
        "build_batch_chunk" => true,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "binary frame is not a build batch result",
            ));
        }
    };
    if metadata.encoding.as_deref() != Some("raw") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "build batch result does not use raw output encoding",
        ));
    }

    let bytes = frame.raw_bytes();
    let mut cursor = 0;
    let results = metadata
        .results
        .into_iter()
        .map(|result| result.decode(bytes, &mut cursor))
        .collect::<io::Result<Vec<_>>>()?;
    if cursor != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "build batch result contains trailing output bytes",
        ));
    }
    Ok(DecodedBuildBatchResult {
        id: metadata.id,
        more,
        results,
        dep_graph: metadata.dep_graph,
        api_fingerprints: metadata.api_fingerprints,
    })
}

/// Validate transport fragments without copying results on the ordinary
/// single-frame path. Nothing is exposed to the caller before the final frame.
pub struct BuildBatchResultCollector {
    id: u64,
    expected: usize,
    partial: Option<DecodedBuildBatchResult>,
}

impl BuildBatchResultCollector {
    pub fn new(id: u64, expected: usize) -> Self {
        Self {
            id,
            expected,
            partial: None,
        }
    }

    pub fn accept(
        &mut self,
        mut next: DecodedBuildBatchResult,
    ) -> io::Result<Option<DecodedBuildBatchResult>> {
        if next.id != self.id {
            return Err(io::Error::other("worker batch response id mismatch"));
        }
        let offset = self.partial.as_ref().map_or(0, |p| p.results.len());
        if next.results.len() > self.expected.saturating_sub(offset)
            || (!next.more && offset + next.results.len() != self.expected)
        {
            return Err(io::Error::other("worker batch result count mismatch"));
        }
        if next
            .results
            .iter()
            .enumerate()
            .any(|(index, r)| r.id != (offset + index) as u64)
        {
            return Err(io::Error::other("worker batch result id mismatch"));
        }
        if next.more
            && next.results.is_empty()
            && next.dep_graph.is_empty()
            && next.api_fingerprints.is_empty()
        {
            return Err(io::Error::other("worker batch chunk made no progress"));
        }
        if let Some(mut partial) = self.partial.take() {
            for (asset, deps) in next.dep_graph {
                if partial.dep_graph.insert(asset, deps).is_some() {
                    return Err(io::Error::other(
                        "duplicate dependency entry in batch chunks",
                    ));
                }
            }
            for (asset, fingerprint) in next.api_fingerprints {
                if partial
                    .api_fingerprints
                    .insert(asset, fingerprint)
                    .is_some()
                {
                    return Err(io::Error::other(
                        "duplicate fingerprint entry in batch chunks",
                    ));
                }
            }
            partial.results.append(&mut next.results);
            partial.more = next.more;
            next = partial;
        }
        if next.more {
            self.partial = Some(next);
            Ok(None)
        } else {
            Ok(Some(next))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApiFingerprintRecord, BINARY_ASSET_RESPONSE_MAGIC, BINARY_BUILD_RESULT_MAGIC,
        IncomingFrame, MAX_FRAME_LENGTH, decode_build_batch_result_frame,
        decode_build_result_frame, merge_fingerprint_reports, read_message_with_size,
        write_binary_frame_with_magic,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::io::Cursor;

    #[test]
    fn merge_fingerprint_reports_degrades_disagreements() {
        fn record(digest: &str, fingerprint: &str) -> ApiFingerprintRecord {
            ApiFingerprintRecord {
                digest: digest.to_owned(),
                fingerprint: fingerprint.to_owned(),
            }
        }
        let mut target = BTreeMap::new();
        merge_fingerprint_reports(
            &mut target,
            BTreeMap::from([("app|lib/a.dart".to_owned(), Some(record("d-1", "f-1")))]),
        );
        // An agreeing report keeps the record.
        merge_fingerprint_reports(
            &mut target,
            BTreeMap::from([("app|lib/a.dart".to_owned(), Some(record("d-1", "f-1")))]),
        );
        assert_eq!(
            target.get("app|lib/a.dart"),
            Some(&Some(record("d-1", "f-1")))
        );
        // A disagreeing report drops the evidence, and no later
        // report in the same merge scope resurrects it.
        merge_fingerprint_reports(
            &mut target,
            BTreeMap::from([("app|lib/a.dart".to_owned(), Some(record("d-2", "f-2")))]),
        );
        merge_fingerprint_reports(
            &mut target,
            BTreeMap::from([("app|lib/a.dart".to_owned(), Some(record("d-1", "f-1")))]),
        );
        assert_eq!(target.get("app|lib/a.dart"), Some(&None));
    }

    #[test]
    fn build_result_binary_frame_preserves_raw_outputs() {
        let metadata = json!({
            "v": 1,
            "type": "build_result",
            "id": 2,
            "status": "success",
            "execution_us": 23000,
            "encoding": "raw",
            "outputs": [{"asset": "app|lib/model.g.dart", "length": 7}],
            "reads": [],
            "resolver_reads": [],
                    "resolver_entrypoints": [],
                    "deleted": [],
            "resolver_used": true,
            "glob_reads": [],
            "diagnostics": []
        });
        let raw_bytes = b"payload";
        let mut bytes = Vec::new();
        write_binary_frame_with_magic(&mut bytes, BINARY_BUILD_RESULT_MAGIC, &metadata, raw_bytes)
            .expect("write build result binary frame");

        let (frame, frame_size) = read_message_with_size(&mut Cursor::new(bytes))
            .unwrap()
            .expect("frame");
        let IncomingFrame::Binary(frame) = frame else {
            panic!("expected binary frame");
        };
        assert_eq!(frame.magic, *BINARY_BUILD_RESULT_MAGIC);
        assert_eq!(frame.raw_bytes(), raw_bytes);
        assert_eq!(
            frame_size,
            4 + 4 + 4 + frame.metadata_bytes().len() + raw_bytes.len()
        );

        let result = decode_build_result_frame(frame).expect("decode build result");
        assert_eq!(result.id, 2);
        assert_eq!(result.execution_us, Some(23000));
        assert_eq!(result.outputs[0].asset, "app|lib/model.g.dart");
        assert_eq!(result.outputs[0].bytes.as_ref(), raw_bytes);
        assert!(result.resolver_used);
    }

    #[test]
    fn build_batch_binary_frame_restores_all_output_ranges() {
        let metadata = json!({
            "v": 1,
            "type": "build_batch_result",
            "id": 7,
            "encoding": "raw",
            "dep_graph": {},
            "results": [
                {
                    "v": 1,
                    "type": "build_result",
                    "id": 0,
                    "status": "success",
                    "encoding": "raw",
                    "outputs": [{"asset": "app|a.g.dart", "length": 3}],
                    "reads": [],
                    "resolver_reads": [],
                    "resolver_entrypoints": [],
                    "deleted": [],
                    "resolver_used": false,
                    "glob_reads": [],
                    "diagnostics": []
                },
                {
                    "v": 1,
                    "type": "build_result",
                    "id": 1,
                    "status": "success",
                    "encoding": "raw",
                    "outputs": [{"asset": "app|b.g.dart", "length": 4}],
                    "reads": [],
                    "resolver_reads": [],
                    "resolver_entrypoints": [],
                    "deleted": [],
                    "resolver_used": false,
                    "glob_reads": [],
                    "diagnostics": []
                }
            ]
        });
        let raw_bytes = b"onefour";
        let mut bytes = Vec::new();
        write_binary_frame_with_magic(&mut bytes, BINARY_BUILD_RESULT_MAGIC, &metadata, raw_bytes)
            .expect("write build batch result binary frame");

        let (frame, _) = read_message_with_size(&mut Cursor::new(bytes))
            .unwrap()
            .expect("frame");
        let IncomingFrame::Binary(frame) = frame else {
            panic!("expected binary frame");
        };
        let decoded = decode_build_batch_result_frame(frame).expect("decode build batch result");
        assert_eq!(decoded.id, 7);
        assert_eq!(decoded.results.len(), 2);
        assert!(!decoded.results[0].resolver_used);
        assert!(!decoded.results[1].resolver_used);
        assert_eq!(decoded.results[0].outputs[0].bytes.as_ref(), b"one");
        assert_eq!(decoded.results[1].outputs[0].bytes.as_ref(), b"four");
    }

    #[test]
    fn missing_result_dependencies_and_wrong_versions_fail_explicitly() {
        let valid = json!({"v": 1, "type": "build_result", "id": 1, "status": "success", "encoding": "raw", "outputs": [], "deleted": [], "reads": [], "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false, "glob_reads": [], "diagnostics": []});
        let decode = |metadata: Value| {
            let mut bytes = Vec::new();
            write_binary_frame_with_magic(&mut bytes, BINARY_BUILD_RESULT_MAGIC, &metadata, b"")
                .unwrap();
            let (IncomingFrame::Binary(frame), _) = read_message_with_size(&mut Cursor::new(bytes))
                .unwrap()
                .unwrap()
            else {
                panic!("binary frame")
            };
            decode_build_result_frame(frame)
        };
        assert!(decode(valid.clone()).is_ok());
        for field in [
            "v",
            "outputs",
            "deleted",
            "reads",
            "resolver_reads",
            "resolver_entrypoints",
            "resolver_used",
            "glob_reads",
            "diagnostics",
        ] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(decode(missing).is_err(), "missing {field}");
        }
        let mut mismatch = valid;
        mismatch["v"] = json!(2);
        assert!(decode(mismatch).is_err());
    }

    #[test]
    fn frame_length_limit_is_checked_before_allocation() {
        let length = (MAX_FRAME_LENGTH as u32 + 1).to_be_bytes();
        let error = read_message_with_size(&mut Cursor::new(length))
            .expect_err("oversized frame must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    fn batch_fragment(
        id: u64,
        ids: &[u64],
        more: bool,
        graph: Value,
    ) -> super::DecodedBuildBatchResult {
        batch_fragment_with_fingerprints(id, ids, more, graph, json!({}))
    }

    fn batch_fragment_with_fingerprints(
        id: u64,
        ids: &[u64],
        more: bool,
        graph: Value,
        fingerprints: Value,
    ) -> super::DecodedBuildBatchResult {
        let metadata = json!({
            "v": 1, "type": if more { "build_batch_chunk" } else { "build_batch_result" },
            "id": id, "encoding": "raw", "dep_graph": graph,
            "api_fingerprints": fingerprints,
            "results": ids.iter().map(|id| json!({
                "v": 1, "type": "build_result", "id": id, "status": "success",
                "encoding": "raw", "execution_us": 5000, "outputs": [],
                "deleted": [], "reads": [], "resolver_reads": [],
                "resolver_content_reads": ["app|lib/dep.dart"],
                "resolver_entrypoints": [], "resolver_used": false,
                "glob_reads": [], "diagnostics": []
            })).collect::<Vec<_>>()
        });
        let mut bytes = Vec::new();
        write_binary_frame_with_magic(&mut bytes, BINARY_BUILD_RESULT_MAGIC, &metadata, &[])
            .unwrap();
        let IncomingFrame::Binary(frame) = read_message_with_size(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap()
            .0
        else {
            panic!("expected binary result");
        };
        decode_build_batch_result_frame(frame).unwrap()
    }

    #[test]
    fn batch_chunks_assemble_results_graph_and_fingerprints() {
        // Single-frame fast path keeps the original Vec allocation.
        let single = batch_fragment(42, &[0, 1], false, json!({}));
        let original_ptr = single.results.as_ptr();
        let mut fast = super::BuildBatchResultCollector::new(42, 2);
        let fast_result = fast.accept(single).unwrap().unwrap();
        assert_eq!(fast_result.results.as_ptr(), original_ptr);
        assert!(!fast_result.more);

        // Multi-chunk assembly holds output until the terminal chunk and merges graph + fingerprints.
        let mut collector = super::BuildBatchResultCollector::new(42, 3);
        assert!(
            collector
                .accept(batch_fragment_with_fingerprints(
                    42,
                    &[0, 1],
                    true,
                    json!({}),
                    json!({"app|lib/a.dart": {"digest": "d-a", "fingerprint": "fp-a"}}),
                ))
                .unwrap()
                .is_none()
        );
        assert!(
            collector
                .accept(batch_fragment(42, &[2], true, json!({"app|a": ["app|b"]})))
                .unwrap()
                .is_none()
        );
        let result = collector
            .accept(batch_fragment_with_fingerprints(
                42,
                &[],
                false,
                json!({"app|c": []}),
                json!({"app|lib/b.dart": null}),
            ))
            .unwrap()
            .unwrap();
        assert_eq!(
            result.results.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(result.results.iter().all(|r| r.execution_us == Some(5000)));
        assert_eq!(
            result.results[0].resolver_content_reads,
            vec!["app|lib/dep.dart".to_owned()]
        );
        assert_eq!(result.dep_graph.len(), 2);
        assert_eq!(
            result.api_fingerprints,
            BTreeMap::from([
                (
                    "app|lib/a.dart".to_owned(),
                    Some(ApiFingerprintRecord {
                        digest: "d-a".to_owned(),
                        fingerprint: "fp-a".to_owned(),
                    }),
                ),
                ("app|lib/b.dart".to_owned(), None),
            ])
        );
        assert!(!result.more);
    }

    #[test]
    fn batch_chunks_reject_invalid_frames_and_duplicate_entries() {
        for (id, ids, more) in [
            (43, vec![1], false),
            (42, vec![0], false),
            (42, vec![2], false),
            (42, vec![1, 2], false),
            (42, vec![], false),
            (42, vec![], true),
        ] {
            let mut collector = super::BuildBatchResultCollector::new(42, 2);
            assert!(
                collector
                    .accept(batch_fragment(42, &[0], true, json!({})))
                    .unwrap()
                    .is_none()
            );
            assert!(
                collector
                    .accept(batch_fragment(id, &ids, more, json!({})))
                    .is_err()
            );
        }

        // Duplicate dependency graph entry across chunks is rejected.
        let mut dep_collector = super::BuildBatchResultCollector::new(42, 1);
        assert!(
            dep_collector
                .accept(batch_fragment(42, &[0], true, json!({"app|a": []})))
                .unwrap()
                .is_none()
        );
        assert!(
            dep_collector
                .accept(batch_fragment(42, &[], false, json!({"app|a": ["app|b"]})))
                .is_err()
        );

        // Duplicate API fingerprint entry across chunks is rejected.
        let mut fp_collector = super::BuildBatchResultCollector::new(42, 1);
        assert!(
            fp_collector
                .accept(batch_fragment_with_fingerprints(
                    42,
                    &[0],
                    true,
                    json!({}),
                    json!({"app|lib/a.dart": {"digest": "d-a", "fingerprint": "fp-a"}}),
                ))
                .unwrap()
                .is_none()
        );
        assert!(
            fp_collector
                .accept(batch_fragment_with_fingerprints(
                    42,
                    &[],
                    false,
                    json!({}),
                    json!({"app|lib/a.dart": null}),
                ))
                .is_err()
        );
    }

    struct RecordingWriter {
        writes: Vec<Vec<u8>>,
    }

    impl RecordingWriter {
        fn new() -> Self {
            Self { writes: Vec::new() }
        }

        fn joined(&self) -> Vec<u8> {
            self.writes.concat()
        }
    }

    impl std::io::Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes.push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn buffered_json_write_coalesces_header_and_bounds_retained_capacity() {
        let mut writer = RecordingWriter::new();
        let mut buffer = Vec::new();

        // 10 KiB frame (> default 8 KiB BufWriter) must still emit in a single write.
        let medium = json!({"v": 1, "type": "medium", "data": "x".repeat(10 * 1024)});
        super::write_frame_buffered(&mut writer, &medium, &mut buffer).expect("write medium");
        assert_eq!(writer.writes.len(), 1);
        assert!(buffer.is_empty());
        assert!(buffer.capacity() >= 10 * 1024);
        assert!(buffer.capacity() <= super::IPC_BUFFER_CAPACITY);

        // Oversized frame (> 64 KiB) releases the retained buffer after flushing.
        let large = json!({"v": 1, "type": "large", "data": "y".repeat(70 * 1024)});
        super::write_frame_buffered(&mut writer, &large, &mut buffer).expect("write large");
        assert_eq!(writer.writes.len(), 2);
        assert_eq!(buffer.capacity(), 0);

        let mut cursor = Cursor::new(writer.joined());
        let mut recv_buffer = Vec::new();
        let (IncomingFrame::Json(first), _) =
            super::read_message_with_size_buffered(&mut cursor, &mut recv_buffer)
                .expect("read medium")
                .expect("frame")
        else {
            panic!("expected JSON frame");
        };
        assert_eq!(first, medium);
        assert!(recv_buffer.capacity() >= 10 * 1024);
        assert!(recv_buffer.capacity() <= super::IPC_BUFFER_CAPACITY);

        let (IncomingFrame::Json(second), _) =
            super::read_message_with_size_buffered(&mut cursor, &mut recv_buffer)
                .expect("read large")
                .expect("frame")
        else {
            panic!("expected JSON frame");
        };
        assert_eq!(second, large);
        assert_eq!(recv_buffer.capacity(), 0);

        // A small multibyte frame still reports its length-prefixed size.
        let small = json!({"v": 1, "type": "test", "unicode": "日本語"});
        let mut small_writer = RecordingWriter::new();
        let mut small_buffer = Vec::new();
        super::write_frame_buffered(&mut small_writer, &small, &mut small_buffer)
            .expect("write small");
        let joined = small_writer.joined();
        let payload_length = u32::from_be_bytes(joined[..4].try_into().unwrap()) as usize;
        assert_eq!(payload_length, joined.len() - 4);
        let (IncomingFrame::Json(decoded), frame_size) =
            super::read_message_with_size_buffered(&mut Cursor::new(joined), &mut recv_buffer)
                .expect("read small")
                .expect("frame")
        else {
            panic!("expected JSON frame");
        };
        assert_eq!(decoded, small);
        assert_eq!(frame_size, payload_length + 4);
    }

    #[test]
    fn buffered_binary_write_coalesces_small_frames_and_streams_large_payloads() {
        let mut writer = RecordingWriter::new();
        let mut buffer = Vec::new();

        let small_bytes = vec![7_u8; 2 * 1024];
        let small_meta = json!({
            "v": 1,
            "type": "asset_response",
            "id": 1,
            "ok": true,
            "encoding": "raw",
            "length": small_bytes.len(),
        });
        super::write_binary_frame_buffered(&mut writer, &small_meta, &small_bytes, &mut buffer)
            .expect("write small binary");
        assert_eq!(writer.writes.len(), 1);
        assert!(buffer.capacity() <= super::IPC_BUFFER_CAPACITY);

        let large_bytes = vec![9_u8; 70 * 1024];
        let large_meta = json!({
            "v": 1,
            "type": "asset_response",
            "id": 2,
            "ok": true,
            "encoding": "raw",
            "length": large_bytes.len(),
        });
        super::write_binary_frame_buffered(&mut writer, &large_meta, &large_bytes, &mut buffer)
            .expect("write large binary");
        // Header+metadata in one write, raw payload in the second write.
        assert_eq!(writer.writes.len(), 3);
        assert_eq!(writer.writes[2].len(), large_bytes.len());

        let mut cursor = Cursor::new(writer.joined());
        let mut recv_buffer = Vec::new();
        for (expected_meta, expected_bytes) in
            [(small_meta, small_bytes), (large_meta, large_bytes)]
        {
            let (IncomingFrame::Binary(frame), _) =
                super::read_message_with_size_buffered(&mut cursor, &mut recv_buffer)
                    .expect("read binary")
                    .expect("frame")
            else {
                panic!("expected binary frame");
            };
            assert_eq!(frame.magic, *BINARY_ASSET_RESPONSE_MAGIC);
            let decoded_meta: Value =
                serde_json::from_slice(frame.metadata_bytes()).expect("parse metadata");
            assert_eq!(decoded_meta, expected_meta);
            assert_eq!(frame.raw_bytes(), expected_bytes.as_slice());
            // Ownership moved into BinaryFrame.
            assert_eq!(recv_buffer.capacity(), 0);
        }
    }

    fn make_raw_brar_frame(metadata_bytes: &[u8], raw_bytes: &[u8]) -> super::BinaryFrame {
        let payload_len = 4 + 4 + metadata_bytes.len() + raw_bytes.len();
        let mut wire = Vec::with_capacity(4 + payload_len);
        wire.extend_from_slice(&(payload_len as u32).to_be_bytes());
        wire.extend_from_slice(BINARY_BUILD_RESULT_MAGIC);
        wire.extend_from_slice(&(metadata_bytes.len() as u32).to_be_bytes());
        wire.extend_from_slice(metadata_bytes);
        wire.extend_from_slice(raw_bytes);
        let (IncomingFrame::Binary(frame), _) = read_message_with_size(&mut Cursor::new(wire))
            .unwrap()
            .unwrap()
        else {
            panic!("expected binary frame");
        };
        frame
    }

    #[test]
    fn single_and_batch_brar_reject_positional_array_envelopes() {
        let single_array = json!([
            null,
            null,
            1,
            "build_result",
            1,
            "success",
            "raw",
            [],
            [],
            [],
            null,
            null,
            [],
            [],
            [],
            false,
            [],
            [],
            null,
            null,
            null
        ]);
        let single_bytes = serde_json::to_vec(&single_array).unwrap();
        let err = decode_build_result_frame(make_raw_brar_frame(&single_bytes, b""))
            .expect_err("array metadata must be rejected for single result");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("JSON object"));

        let batch_array = json!([1, "build_batch_result", 1, "raw", [], {}, {}]);
        let batch_bytes = serde_json::to_vec(&batch_array).unwrap();
        let err = decode_build_batch_result_frame(make_raw_brar_frame(&batch_bytes, b""))
            .expect_err("array metadata must be rejected for batch result");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("JSON object"));
    }

    #[test]
    fn single_and_batch_brar_reject_explicit_null_evidence_and_preserve_null_fingerprint_values() {
        let valid_single = json!({
            "v": 1, "type": "build_result", "id": 1, "status": "success",
            "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
            "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
            "glob_reads": [], "diagnostics": []
        });

        let mut null_dep = valid_single.clone();
        null_dep["dep_graph"] = Value::Null;
        assert!(
            super::decode_build_result_frame_with_evidence(make_raw_brar_frame(
                &serde_json::to_vec(&null_dep).unwrap(),
                b""
            ))
            .is_err()
        );

        let mut null_fp = valid_single.clone();
        null_fp["api_fingerprints"] = Value::Null;
        assert!(
            super::decode_build_result_frame_with_evidence(make_raw_brar_frame(
                &serde_json::to_vec(&null_fp).unwrap(),
                b""
            ))
            .is_err()
        );

        let mut with_evidence = valid_single;
        with_evidence["dep_graph"] = json!({"app|lib/a.dart": ["app|lib/b.dart"]});
        with_evidence["api_fingerprints"] = json!({
            "app|lib/a.dart": null,
            "app|lib/b.dart": {"digest": "d-b", "fingerprint": "fp-b"}
        });
        let decoded = super::decode_build_result_frame_with_evidence(make_raw_brar_frame(
            &serde_json::to_vec(&with_evidence).unwrap(),
            b"",
        ))
        .expect("nullable fingerprint values must be preserved");
        assert_eq!(
            decoded.dep_graph,
            Some(BTreeMap::from([(
                "app|lib/a.dart".to_owned(),
                vec!["app|lib/b.dart".to_owned()]
            )]))
        );
        assert_eq!(
            decoded.api_fingerprints,
            Some(BTreeMap::from([
                ("app|lib/a.dart".to_owned(), None),
                (
                    "app|lib/b.dart".to_owned(),
                    Some(ApiFingerprintRecord {
                        digest: "d-b".to_owned(),
                        fingerprint: "fp-b".to_owned(),
                    })
                ),
            ]))
        );

        // Batch-level explicit null dep_graph and api_fingerprints must also fail.
        let valid_batch = json!({
            "v": 1, "type": "build_batch_result", "id": 1, "encoding": "raw",
            "results": [], "dep_graph": {}
        });
        let mut batch_null_dep = valid_batch.clone();
        batch_null_dep["dep_graph"] = Value::Null;
        assert!(
            decode_build_batch_result_frame(make_raw_brar_frame(
                &serde_json::to_vec(&batch_null_dep).unwrap(),
                b""
            ))
            .is_err()
        );
        let mut batch_null_fp = valid_batch.clone();
        batch_null_fp["api_fingerprints"] = Value::Null;
        assert!(
            decode_build_batch_result_frame(make_raw_brar_frame(
                &serde_json::to_vec(&batch_null_fp).unwrap(),
                b""
            ))
            .is_err()
        );

        let mut batch_nullable_entry = valid_batch;
        batch_nullable_entry["api_fingerprints"] = json!({"app|lib/a.dart": null});
        let decoded_batch = decode_build_batch_result_frame(make_raw_brar_frame(
            &serde_json::to_vec(&batch_nullable_entry).unwrap(),
            b"",
        ))
        .expect("nullable batch fingerprint entry must succeed");
        assert_eq!(
            decoded_batch.api_fingerprints,
            BTreeMap::from([("app|lib/a.dart".to_owned(), None)])
        );
    }

    #[test]
    fn batch_and_single_brar_enforce_version_and_trailing_bytes() {
        let valid_batch = json!({
            "v": 1, "type": "build_batch_result", "id": 7, "encoding": "raw",
            "results": [], "dep_graph": {}
        });
        for bad_v in [json!(2), json!("1"), Value::Null] {
            let mut bad = valid_batch.clone();
            bad["v"] = bad_v;
            let err = decode_build_batch_result_frame(make_raw_brar_frame(
                &serde_json::to_vec(&bad).unwrap(),
                b"",
            ))
            .expect_err("bad version must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::Other);
            assert!(
                err.to_string()
                    .contains("unsupported or missing IPC protocol version"),
                "unexpected error: {err}"
            );
        }
        let mut missing_v = valid_batch.clone();
        missing_v.as_object_mut().unwrap().remove("v");
        let err = decode_build_batch_result_frame(make_raw_brar_frame(
            &serde_json::to_vec(&missing_v).unwrap(),
            b"",
        ))
        .expect_err("missing version must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(
            err.to_string()
                .contains("unsupported or missing IPC protocol version")
        );

        // Trailing raw bytes on both batch and single frames must fail.
        let batch_trailing = decode_build_batch_result_frame(make_raw_brar_frame(
            &serde_json::to_vec(&valid_batch).unwrap(),
            b"extra",
        ))
        .expect_err("trailing batch bytes must fail");
        assert_eq!(batch_trailing.kind(), std::io::ErrorKind::InvalidData);
        assert!(batch_trailing.to_string().contains("trailing output bytes"));

        let valid_single = json!({
            "v": 1, "type": "build_result", "id": 1, "status": "success",
            "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
            "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
            "glob_reads": [], "diagnostics": []
        });
        let single_trailing = decode_build_result_frame(make_raw_brar_frame(
            &serde_json::to_vec(&valid_single).unwrap(),
            b"extra",
        ))
        .expect_err("trailing single bytes must fail");
        assert_eq!(single_trailing.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            single_trailing
                .to_string()
                .contains("trailing output bytes")
        );

        // Child result version mismatch inside an outer v=1 batch frame must fail.
        let bad_child_batch = json!({
            "v": 1, "type": "build_batch_result", "id": 7, "encoding": "raw",
            "dep_graph": {},
            "results": [{
                "v": 2, "type": "build_result", "id": 0, "status": "success",
                "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
                "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
                "glob_reads": [], "diagnostics": []
            }]
        });
        let child_err = decode_build_batch_result_frame(make_raw_brar_frame(
            &serde_json::to_vec(&bad_child_batch).unwrap(),
            b"",
        ))
        .expect_err("child version mismatch must fail");
        assert_eq!(child_err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            child_err
                .to_string()
                .contains("unsupported build result protocol version")
        );
    }

    #[test]
    fn batch_chunks_support_graph_only_chunks_and_reject_malformed_intermediate_chunk() {
        // Graph-only intermediate chunk followed by terminal result chunk.
        let mut collector = super::BuildBatchResultCollector::new(9, 1);
        assert!(
            collector
                .accept(batch_fragment(9, &[], true, json!({"app|a": ["app|b"]})))
                .unwrap()
                .is_none()
        );
        let assembled = collector
            .accept(batch_fragment(9, &[0], false, json!({"app|c": []})))
            .unwrap()
            .expect("terminal chunk should complete batch");
        assert_eq!(assembled.results.len(), 1);
        assert_eq!(assembled.results[0].id, 0);
        assert_eq!(assembled.dep_graph.len(), 2);

        // Malformed intermediate chunk fails decoding before collector completion.
        let mut partial = super::BuildBatchResultCollector::new(10, 2);
        assert!(
            partial
                .accept(batch_fragment(10, &[0], true, json!({})))
                .unwrap()
                .is_none()
        );
        let malformed_chunk =
            make_raw_brar_frame(b"{\"v\": 1, \"type\": \"build_batch_chunk\"", b"");
        assert!(decode_build_batch_result_frame(malformed_chunk).is_err());
    }
}
