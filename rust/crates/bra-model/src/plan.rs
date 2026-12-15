use crate::builder::BuilderDefinition;
use serde_json::Value;
use std::sync::Arc;

/// An immutable action shared by the plan, dirty sets and optional-output index.
/// Handles survive vector reordering without relying on an index. All owners
/// are local to one build transaction; resident workers never retain a plan.
pub type BuildSpec = Arc<BuildAction>;

pub struct BuildAction {
    pub instance: Arc<BuilderInstance>,
    pub input: String,
    pub outputs: Vec<String>,
}

/// Resolved metadata for exactly one configured builder entry, not a factory.
/// Created once per entry during planning, with no global or watch cache.
pub struct BuilderInstance {
    pub builder: Arc<BuilderDefinition>,
    pub target: String,
    pub package: String,
    pub is_root: bool,
    pub phase: u32,
    pub instance_key: String,
    pub options: serde_json::Map<String, Value>,
    /// `part` directive suffix required by this configured builder.
    pub part_directive_suffix: Option<String>,
    /// Whether this builder opted into API-signature early cutoff
    /// (ADR 0056) via `--api-cutoff`.
    pub api_cutoff: bool,
}

impl BuilderInstance {
    /// Whether this configured builder instance opted in to stock build
    /// triggers.
    pub fn runs_only_if_triggered(&self) -> bool {
        self.options
            .get("run_only_if_triggered")
            .and_then(Value::as_bool)
            == Some(true)
    }
}

impl BuildAction {
    /// Preserve the graph identity of the configured target/phase/package.
    pub fn action_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.instance.target, self.instance.instance_key, self.input
        )
    }
}
