use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuildTo {
    Cache,
    Source,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum BuilderKind {
    Normal,
    PostProcess,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum InputMatch {
    #[default]
    Suffix = 0,
    Exact = 1,
    Capture = 2,
    All = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuilderExtension {
    pub input_suffix: String,
    pub input_match: InputMatch,
    pub input_is_anchored: bool,
    pub output_suffixes: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct BuilderTrigger {
    pub kind: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuilderDefinition {
    pub adds_to_library: bool,
    pub id: String,
    pub kind: BuilderKind,
    pub extensions: Vec<BuilderExtension>,
    pub post_process_input_extensions: Vec<String>,
    pub build_to: BuildTo,
    pub phase: u32,
    pub is_optional: bool,
    pub output_is_optional: bool,
    /// All `required_inputs` suffixes from build.yaml, kept losslessly.
    pub required_input_suffixes: Vec<String>,
    pub excluded_input_suffixes: Vec<String>,
    pub applies_builder: Option<String>,
    pub triggers: Vec<BuilderTrigger>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConfiguredBuilder {
    pub definition: Arc<BuilderDefinition>,
    pub target: String,
    pub package: String,
    /// Whether this configured builder belongs to the root package. This is
    /// part of BuilderOptions and can affect the runtime output mapping.
    pub is_root: bool,
    pub target_order: u32,
    /// Transitive target reachability, including unselected targets. Absent
    /// metadata keeps older manifests on the conservative serial schedule.
    pub target_dependencies: Option<std::collections::BTreeSet<String>>,
    pub package_dependencies: Option<std::collections::BTreeSet<String>>,
    pub phase: u32,
    pub excluded_input_suffixes: Vec<String>,
    pub generate_for: Vec<String>,
    pub generate_for_exclude: Vec<String>,
    pub target_sources: Vec<String>,
    pub target_sources_exclude: Vec<String>,
    pub options: serde_json::Map<String, Value>,
    /// A per-application runtime mapping. The static definition remains the
    /// build.yaml ordering/identity source, while this mapping is the exact
    /// Builder instance configuration used for planning.
    pub runtime_extensions: Option<Vec<BuilderExtension>>,
    pub runtime_post_process_input_extensions: Option<Vec<String>>,
    pub part_directive_suffix: Option<String>,
}

impl ConfiguredBuilder {
    /// Whether this application opted in to stock build triggers. Declared
    /// triggers alone do not gate execution: without this option the builder
    /// runs unconditionally, matching stock and the single-package path.
    pub fn runs_only_if_triggered(&self) -> bool {
        self.options
            .get("run_only_if_triggered")
            .and_then(Value::as_bool)
            == Some(true)
    }

    pub fn effective_definition(&self) -> Arc<BuilderDefinition> {
        if self.runtime_extensions.is_none() && self.runtime_post_process_input_extensions.is_none()
        {
            return self.definition.clone();
        }
        let mut definition = (*self.definition).clone();
        if let Some(extensions) = &self.runtime_extensions {
            definition.extensions = extensions.clone();
        }
        if let Some(input_extensions) = &self.runtime_post_process_input_extensions {
            definition.post_process_input_extensions = input_extensions.clone();
        }
        Arc::new(definition)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RustBuildConfig {
    pub asset_sources: Option<Arc<crate::asset_sources::AssetSources>>,
    pub builders: Vec<ConfiguredBuilder>,
    pub worker_entrypoint: Option<PathBuf>,
    pub manifest_signature: Option<String>,
    pub trigger_digest: Option<String>,
    pub definitions: BTreeMap<String, Arc<BuilderDefinition>>,
}

impl RustBuildConfig {
    pub fn definition(&self, id: &str) -> Option<&BuilderDefinition> {
        self.definitions.get(id).map(Arc::as_ref)
    }

    /// The manifest generator already resolves builder and target ordering into
    /// the configured phase number. Keep this accessor as the single boundary
    /// used by the planner and visibility model.
    pub fn global_phase(&self, builder: &ConfiguredBuilder) -> u32 {
        builder.phase
    }

    pub fn phase_count(&self) -> usize {
        let normal_phase_count = self
            .builders
            .iter()
            .filter(|builder| builder.definition.kind == BuilderKind::Normal)
            .map(|builder| self.global_phase(builder))
            .max()
            .map_or(0, |phase| phase.saturating_add(1) as usize);
        let has_post_process = self
            .builders
            .iter()
            .any(|builder| builder.definition.kind == BuilderKind::PostProcess);
        (normal_phase_count + usize::from(has_post_process)).max(1)
    }
}
