use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerArtifact {
    Script,
    Kernel(PathBuf),
    Aot(PathBuf),
}
