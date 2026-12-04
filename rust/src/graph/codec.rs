use super::{GRAPH_SCHEMA_VERSION, GraphState};
use std::fs;
use std::io;
use std::path::Path;

pub(super) const GRAPH_MAGIC: &[u8; 4] = b"BRAG";
pub(super) const GRAPH_FORMAT_VERSION: u8 = 4;
const LEGACY_V3_FORMAT_VERSION: u8 = 3;
const LEGACY_V3_HEADER_LENGTH: usize = GRAPH_MAGIC.len() + 1 + 4;
const GRAPH_HEADER_LENGTH: usize = GRAPH_MAGIC.len() + 1 + 4 + 4;
const GRAPH_MAX_BYTES: usize = 256 * 1024 * 1024;

impl GraphState {
    /// Loads persisted incremental evidence, or starts with an empty graph if
    /// the file is absent or invalid. Invalid bytes are diagnosed and left in
    /// place until a later save; unrelated filesystem errors propagate.
    ///
    /// Caller must have run `build::recovery::recover(path)` under the
    /// workspace lock first.
    pub(crate) fn load_without_recovery(path: &Path) -> io::Result<Self> {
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

    /// Validates a graph backup recorded in an undo journal before rollback.
    /// Current `BRAG\x04` backups undergo full structural decode; legacy
    /// `BRAG\x03` backups (captured when this binary's first publication starts
    /// over an older cache file) validate the binary envelope so the same
    /// binary can roll back a journal it created, leaving the restored legacy
    /// cache to be invalidated on subsequent load.
    pub(crate) fn validate_recovery_backup(contents: &[u8]) -> io::Result<()> {
        if contents.len() < LEGACY_V3_HEADER_LENGTH {
            return Err(invalid_graph("graph file is truncated"));
        }
        if &contents[..GRAPH_MAGIC.len()] != GRAPH_MAGIC {
            return Err(invalid_graph("graph file has an unknown magic"));
        }
        if contents[GRAPH_MAGIC.len()] == LEGACY_V3_FORMAT_VERSION {
            if contents.len() > LEGACY_V3_HEADER_LENGTH + GRAPH_MAX_BYTES {
                return Err(invalid_graph("graph file exceeds the 256 MiB safety limit"));
            }
            let payload_length =
                u32::from_be_bytes(contents[5..9].try_into().expect("4-byte length")) as usize;
            if payload_length < 4 || payload_length != contents.len() - LEGACY_V3_HEADER_LENGTH {
                return Err(invalid_graph(
                    "graph payload length does not match file length",
                ));
            }
            return Ok(());
        }
        Self::decode_checked(contents, false).map(|_| ())
    }

    /// Recovery validates the recorded binary layout without changing its
    /// bytes or dropping ownership evidence. Ordinary loading may invalidate
    /// an obsolete cache schema only after file rollback has completed.
    pub(crate) fn decode_checked(contents: &[u8], invalidate_obsolete: bool) -> io::Result<Self> {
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
        let (state, trailing): (Self, &[u8]) =
            postcard::take_from_bytes(&contents[GRAPH_HEADER_LENGTH..])
                .map_err(|error| invalid_graph(format!("graph decode failed: {error}")))?;
        if !trailing.is_empty() {
            return Err(invalid_graph("graph file has unexpected trailing bytes"));
        }
        if state.schema_version != schema_version {
            return Err(invalid_graph("graph schema header mismatch"));
        }
        Ok(state)
    }

    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        let payload = postcard::to_stdvec(self)
            .map_err(|error| invalid_graph(format!("graph encode failed: {error}")))?;
        if payload.len() > GRAPH_MAX_BYTES {
            return Err(invalid_graph(
                "graph payload exceeds the 256 MiB safety limit",
            ));
        }
        let payload_length = u32::try_from(payload.len())
            .map_err(|_| invalid_graph("graph payload exceeds the 4 GiB format limit"))?;
        let mut contents = Vec::with_capacity(GRAPH_HEADER_LENGTH + payload.len());
        contents.extend_from_slice(GRAPH_MAGIC);
        contents.push(GRAPH_FORMAT_VERSION);
        contents.extend_from_slice(&self.schema_version.to_be_bytes());
        contents.extend_from_slice(&payload_length.to_be_bytes());
        contents.extend_from_slice(&payload);
        Ok(contents)
    }

    /// Encodes to a sibling temporary file and renames it over the graph only
    /// after encoding and writing succeed. This protects the graph file from a
    /// partial write, but does not fsync it or make output-file commits atomic.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("graph path has no parent"))?;
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension("bin.tmp");
        let contents = self.encode()?;
        fs::write(&temporary, contents)?;
        fs::rename(temporary, path)
    }
}

fn invalid_graph(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
