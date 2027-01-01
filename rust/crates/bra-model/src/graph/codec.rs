use super::{GRAPH_SCHEMA_VERSION, GraphState};
use std::fs;
use std::io;
use std::path::Path;

pub(super) const GRAPH_MAGIC: &[u8; 4] = b"BRAG";
pub(super) const GRAPH_FORMAT_VERSION: u8 = 5;
const GRAPH_HEADER_LENGTH: usize = GRAPH_MAGIC.len() + 1 + 4 + 4;
const GRAPH_MAX_BYTES: usize = 256 * 1024 * 1024;

impl GraphState {
    /// Loads persisted incremental evidence, or starts with an empty graph if
    /// the file is absent or invalid. Invalid bytes are diagnosed and left in
    /// place until a later save; unrelated filesystem errors propagate.
    ///
    /// Caller must have run `build::recovery::recover(path)` under the
    /// workspace lock first.
    pub fn load_without_recovery(path: &Path) -> io::Result<Self> {
        match Self::load_checked(path) {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                eprintln!(
                    "build_runner_accelerator: invalidating graph {}: {error}",
                    path.display()
                );
                Ok(Self {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    ..Self::default()
                })
            }
            result => result,
        }
    }

    /// Validates the graph header, schema, bounds, and complete payload before
    /// constructing state. Only the current private format is decoded; obsolete
    /// formats and malformed payloads return `InvalidData` to `load` for
    /// automatic invalidation, without deleting generated files.
    pub(super) fn load_checked(path: &Path) -> io::Result<Self> {
        let contents = match fs::read(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    schema_version: GRAPH_SCHEMA_VERSION,
                    ..Self::default()
                });
            }
            Err(error) => return Err(error),
        };
        Self::decode_checked(&contents, true)
    }

    /// Recovery validates the recorded binary layout without changing its
    /// bytes or dropping ownership evidence. Ordinary loading may invalidate
    /// an obsolete cache schema only after file rollback has completed.
    pub fn decode_checked(contents: &[u8], invalidate_obsolete: bool) -> io::Result<Self> {
        if contents.len() < GRAPH_HEADER_LENGTH {
            return Err(invalid_graph("graph file is truncated"));
        }
        if contents.len() > GRAPH_HEADER_LENGTH + GRAPH_MAX_BYTES {
            return Err(invalid_graph("graph file exceeds the 256 MiB safety limit"));
        }
        if &contents[..GRAPH_MAGIC.len()] != GRAPH_MAGIC {
            return Err(invalid_graph("graph file has an unknown magic"));
        }
        let format_version = contents[GRAPH_MAGIC.len()];
        if format_version != GRAPH_FORMAT_VERSION {
            return Err(invalid_graph(
                "graph file has an unsupported format version",
            ));
        }
        let schema_version = u32::from_be_bytes(contents[5..9].try_into().expect("4-byte schema"));
        let payload_length =
            u32::from_be_bytes(contents[9..13].try_into().expect("4-byte length")) as usize;
        if payload_length != contents.len() - GRAPH_HEADER_LENGTH {
            return Err(invalid_graph(
                "graph payload length does not match file length",
            ));
        }
        if schema_version != GRAPH_SCHEMA_VERSION && invalidate_obsolete {
            eprintln!(
                "build_runner_accelerator: invalidating graph schema {schema_version}; expected {GRAPH_SCHEMA_VERSION}"
            );
            return Ok(Self {
                schema_version: GRAPH_SCHEMA_VERSION,
                ..Self::default()
            });
        }
        let (mut state, trailing): (Self, &[u8]) =
            postcard::take_from_bytes(&contents[GRAPH_HEADER_LENGTH..])
                .map_err(|error| invalid_graph(format!("graph decode failed: {error}")))?;
        if !trailing.is_empty() {
            return Err(invalid_graph("graph file has unexpected trailing bytes"));
        }
        if state.schema_version != schema_version {
            return Err(invalid_graph("graph schema header mismatch"));
        }
        state.verified_disk_hash = super::VerifiedGraphHash::from_bytes(contents);
        Ok(state)
    }

    /// Whether the bytes carry the graph magic with an older binary format
    /// version. Recovery uses this to distinguish an obsolete backed-up
    /// graph (safe to discard after restoring outputs, exactly like ordinary
    /// load invalidating it) from a corrupt or future-format graph, which
    /// must keep blocking recovery. Older header layouts differ, so only
    /// the magic and format byte are inspected; the journal digest already
    /// binds the backup to the graph captured at publication time.
    pub fn has_obsolete_format(contents: &[u8]) -> bool {
        contents.len() > GRAPH_MAGIC.len()
            && contents.len() <= GRAPH_HEADER_LENGTH + GRAPH_MAX_BYTES
            && &contents[..GRAPH_MAGIC.len()] == GRAPH_MAGIC
            && (1..GRAPH_FORMAT_VERSION).contains(&contents[GRAPH_MAGIC.len()])
    }

    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        let mut contents = Vec::with_capacity(GRAPH_HEADER_LENGTH);
        contents.extend_from_slice(GRAPH_MAGIC);
        contents.push(GRAPH_FORMAT_VERSION);
        contents.extend_from_slice(&self.schema_version.to_be_bytes());
        contents.extend_from_slice(&[0; 4]);
        let mut contents = postcard::to_extend(self, contents)
            .map_err(|error| invalid_graph(format!("graph encode failed: {error}")))?;
        let payload_len = contents.len() - GRAPH_HEADER_LENGTH;
        if payload_len > GRAPH_MAX_BYTES {
            return Err(invalid_graph(
                "graph payload exceeds the 256 MiB safety limit",
            ));
        }
        let payload_length = u32::try_from(payload_len)
            .map_err(|_| invalid_graph("graph payload exceeds the 4 GiB format limit"))?;
        contents[9..13].copy_from_slice(&payload_length.to_be_bytes());
        Ok(contents)
    }

    /// Encodes to a sibling temporary file and renames it over the graph only
    /// after encoding and writing succeed. This protects the graph file from a
    /// partial write, but does not fsync it or make output-file commits atomic.
    /// Records the written bytes' BLAKE3 hash so subsequent publication avoids
    /// re-decoding the same file.
    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("graph path has no parent"))?;
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension("bin.tmp");
        let contents = self.encode()?;
        fs::write(&temporary, &contents)?;
        fs::rename(temporary, path)?;
        self.verified_disk_hash = super::VerifiedGraphHash::from_bytes(&contents);
        Ok(())
    }
}

fn invalid_graph(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
