use super::{BuilderManifestFile, rust_build_config_from_manifest};
use crate::builder::{BuildTo, BuilderKind, InputMatch};
use serde_json::{Value, json};

fn merge(mut base: Value, patch: Value) -> Value {
    let dst = base.as_object_mut().expect("base object");
    for (k, v) in patch.as_object().expect("patch object") {
        dst.insert(k.clone(), v.clone());
    }
    base
}

fn suffix_ext(input_suffix: &str, outputs: &[&str]) -> Value {
    json!({
        "input_suffix": input_suffix,
        "input_match": "suffix",
        "input_anchored": false,
        "output_suffixes": outputs,
    })
}

fn def_entry(id: &str, patch: Value) -> Value {
    merge(
        json!({
            "required_input_suffixes": [],
            "excluded_input_suffixes": [],
            "generate_for": [],
            "generate_for_exclude": [],
            "target_sources": [],
            "target_sources_exclude": [],
            "triggers": [],
            "options": {},
            "is_optional": false,
            "output_is_optional": false,
            "id": id,
            "kind": "normal",
            "extensions": [suffix_ext(".txt", &[".generated"])],
            "build_to": "source",
            "phase": 0,
        }),
        patch,
    )
}

fn builder_entry(id: &str, patch: Value) -> Value {
    merge(
        def_entry(
            id,
            json!({
                "target_order": 0,
                "target": "example:example",
                "package": "example",
                "is_root": true,
                "generate_for": ["lib/**/*.txt"],
            }),
        ),
        patch,
    )
}

fn post_def(id: &str, input_ext: &str, build_to: &str, patch: Value) -> Value {
    let mut obj = def_entry(
        id,
        json!({"kind": "post_process", "input_extensions": [input_ext], "build_to": build_to}),
    );
    obj.as_object_mut().unwrap().remove("extensions");
    merge(obj, patch)
}

fn post_builder(id: &str, input_ext: &str, build_to: &str, patch: Value) -> Value {
    let mut obj = builder_entry(
        id,
        json!({
            "kind": "post_process",
            "input_extensions": [input_ext],
            "build_to": build_to,
            "generate_for": [format!("lib/**/*{input_ext}")],
        }),
    );
    obj.as_object_mut().unwrap().remove("extensions");
    merge(obj, patch)
}

fn manifest(builders: Vec<Value>, definitions: Vec<Value>) -> BuilderManifestFile {
    manifest_with(builders, definitions, json!({}))
}

fn manifest_with(
    builders: Vec<Value>,
    definitions: Vec<Value>,
    patch: Value,
) -> BuilderManifestFile {
    let value = merge(
        json!({
            "version": 11,
            "asset_sources": {},
            "fingerprint": "fingerprint",
            "trigger_digest": "stock-trigger-digest",
            "worker_entrypoint": "dynamic_worker.dart",
            "builders": builders,
            "definitions": definitions,
        }),
        patch,
    );
    serde_json::from_value(value).unwrap()
}

fn single_manifest(id: &str, common: Value, builder_patch: Value) -> BuilderManifestFile {
    manifest(
        vec![merge(builder_entry(id, common.clone()), builder_patch)],
        vec![def_entry(id, common)],
    )
}

#[test]
fn dynamic_manifest_preserves_builder_phase_order() {
    let m = manifest(
        vec![
            builder_entry(
                "example:phase-two",
                json!({"extensions": [suffix_ext(".txt", &[".two"])], "phase": 1}),
            ),
            builder_entry(
                "example:phase-one",
                json!({"extensions": [suffix_ext(".txt", &[".one"])], "phase": 0}),
            ),
        ],
        vec![
            def_entry(
                "example:phase-two",
                json!({"extensions": [suffix_ext(".txt", &[".two"])], "phase": 1}),
            ),
            def_entry(
                "example:phase-one",
                json!({"extensions": [suffix_ext(".txt", &[".one"])], "phase": 0}),
            ),
        ],
    );
    let mut inconsistent = m.clone();
    inconsistent.builders[0].adds_to_library = true;
    assert!(
        rust_build_config_from_manifest(inconsistent)
            .unwrap_err()
            .to_string()
            .contains("metadata disagrees")
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(
        config
            .builders
            .iter()
            .map(|b| b.definition.id.as_str())
            .collect::<Vec<_>>(),
        vec!["example:phase-one", "example:phase-two"]
    );
    assert_eq!(
        config
            .builders
            .iter()
            .map(|b| b.definition.phase)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
}

#[test]
fn configured_phase_is_the_global_worker_phase() {
    let m = manifest(
        vec![
            builder_entry(
                "example:phase-one",
                json!({"extensions": [suffix_ext(".txt", &[".one"])], "build_to": "cache", "phase": 3}),
            ),
            builder_entry(
                "example:phase-two",
                json!({"extensions": [suffix_ext(".txt", &[".two"])], "build_to": "cache", "phase": 7}),
            ),
        ],
        vec![
            def_entry(
                "example:phase-one",
                json!({"extensions": [suffix_ext(".txt", &[".one"])], "build_to": "cache", "phase": 0}),
            ),
            def_entry(
                "example:phase-two",
                json!({"extensions": [suffix_ext(".txt", &[".two"])], "build_to": "cache", "phase": 0}),
            ),
        ],
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(config.global_phase(&config.builders[0]), 3);
    assert_eq!(config.global_phase(&config.builders[1]), 7);
    assert_eq!(config.phase_count(), 8);
}

#[test]
fn dynamic_manifest_preserves_configured_input_exclusions() {
    let ext = json!({"extensions": [suffix_ext(".txt", &[".gen.txt"])]});
    let m = manifest(
        vec![merge(
            builder_entry("example:builder", ext.clone()),
            json!({"excluded_input_suffixes": [".later.txt"]}),
        )],
        vec![merge(
            def_entry("example:builder", ext),
            json!({"excluded_input_suffixes": [".all.txt"]}),
        )],
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(config.builders[0].excluded_input_suffixes, [".later.txt"]);
    assert_eq!(
        config.builders[0].definition.excluded_input_suffixes,
        [".all.txt"]
    );
}

#[test]
fn dynamic_manifest_preserves_multiple_outputs() {
    for output_suffixes in [vec![".gen.txt"], vec![".gen.txt", ".meta.txt"]] {
        let m = single_manifest(
            "example:builder",
            json!({"extensions": [suffix_ext(".txt", &output_suffixes)]}),
            json!({}),
        );
        let config = rust_build_config_from_manifest(m).unwrap();
        assert_eq!(
            config.builders[0].definition.extensions[0].output_suffixes,
            output_suffixes
        );
    }
}

#[test]
fn dynamic_manifest_preserves_all_required_input_suffixes() {
    let m = single_manifest(
        "example:builder",
        json!({"required_input_suffixes": [".first", ".second"], "build_to": "cache"}),
        json!({}),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(
        config.builders[0].definition.required_input_suffixes,
        [".first", ".second"]
    );
}

#[test]
fn dynamic_manifest_preserves_optional_builder_flag() {
    let m = single_manifest(
        "example:optional",
        json!({"extensions": [suffix_ext(".txt", &[".optional.txt"])], "is_optional": true}),
        json!({}),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert!(config.builders[0].definition.is_optional);
}

#[test]
fn dynamic_manifest_preserves_trigger_metadata_and_digest() {
    let common = json!({
        "extensions": [suffix_ext(".dart", &[".generated.dart"])],
        "triggers": [
            {"kind": "import", "value": "example/marker.dart"},
            {"kind": "annotation", "value": "Marker"}
        ],
    });
    let m = manifest_with(
        vec![merge(
            builder_entry("example:trigger", common.clone()),
            json!({"generate_for": ["lib/**/*.dart"]}),
        )],
        vec![def_entry("example:trigger", common)],
        json!({"trigger_digest": "trigger-digest"}),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(config.trigger_digest.as_deref(), Some("trigger-digest"));
    assert_eq!(
        config.builders[0].definition.triggers,
        vec![
            super::BuilderTrigger {
                kind: "import".to_owned(),
                value: "example/marker.dart".to_owned(),
            },
            super::BuilderTrigger {
                kind: "annotation".to_owned(),
                value: "Marker".to_owned(),
            },
        ]
    );
}

#[test]
fn dynamic_manifest_rejects_unsupported_trigger_kind() {
    let ext = json!({"extensions": [suffix_ext(".dart", &[".generated.dart"])]});
    let m = manifest(
        vec![merge(
            builder_entry("example:trigger", ext.clone()),
            json!({"generate_for": ["lib/**/*.dart"]}),
        )],
        vec![merge(
            def_entry("example:trigger", ext),
            json!({"triggers": [{"kind": "library", "value": "example/marker.dart"}]}),
        )],
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert!(error.to_string().contains("unsupported trigger"));
}

#[test]
fn dynamic_manifest_accepts_multiple_extension_mappings() {
    let m = single_manifest(
        "example:builder",
        json!({
            "extensions": [
                suffix_ext(".txt", &[".multi"]),
                {
                    "input_suffix": "lib/special.txt",
                    "input_match": "exact",
                    "input_anchored": true,
                    "output_suffixes": ["lib/special.generated.txt"]
                }
            ]
        }),
        json!({}),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(config.builders[0].definition.extensions.len(), 2);
    assert_eq!(
        config.builders[0].definition.extensions[1].output_suffixes,
        ["lib/special.generated.txt"]
    );
    assert_eq!(
        config.builders[0].definition.extensions[1].input_match,
        InputMatch::Exact
    );
}

#[test]
fn dynamic_manifest_accepts_all_input_mapping() {
    let m = single_manifest(
        "example:all",
        json!({
            "extensions": [{
                "input_suffix": "",
                "input_match": "all",
                "input_anchored": false,
                "output_suffixes": [".all"]
            }]
        }),
        json!({"generate_for": ["**"]}),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    let extension = &config.builders[0].definition.extensions[0];
    assert_eq!(extension.input_match, InputMatch::All);
    assert_eq!(extension.input_suffix, "");
}

#[test]
fn dynamic_manifest_rejects_non_empty_all_input_metadata() {
    let m = single_manifest(
        "example:all",
        json!({
            "extensions": [{
                "input_suffix": ".dart",
                "input_match": "all",
                "input_anchored": false,
                "output_suffixes": [".all"]
            }]
        }),
        json!({"generate_for": ["**"]}),
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported build extension metadata")
    );
}

#[test]
fn dynamic_manifest_accepts_post_process_definition() {
    let m = manifest(
        vec![post_builder("example:post", ".gen.txt", "cache", json!({}))],
        vec![post_def("example:post", ".gen.txt", "cache", json!({}))],
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(config.builders[0].definition.kind, BuilderKind::PostProcess);
    assert_eq!(config.builders[0].definition.build_to, BuildTo::Cache);
    assert_eq!(
        config.builders[0].definition.post_process_input_extensions,
        [".gen.txt"]
    );
    assert!(config.builders[0].definition.extensions.is_empty());
    assert!(config.builders[0].definition.output_is_optional);
}

#[test]
fn dynamic_manifest_accepts_source_post_process_definition() {
    let m = manifest(
        vec![post_builder(
            "example:post",
            ".gen.txt",
            "source",
            json!({}),
        )],
        vec![post_def("example:post", ".gen.txt", "source", json!({}))],
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(config.builders[0].definition.kind, BuilderKind::PostProcess);
    assert_eq!(config.builders[0].definition.build_to, BuildTo::Source);
}

#[test]
fn dynamic_manifest_accepts_capture_mapping() {
    let m = single_manifest(
        "example:capture",
        json!({
            "extensions": [{
                "input_suffix": "lib/assets/{{dir}}/{{file}}.txt",
                "input_match": "capture",
                "input_anchored": true,
                "output_suffixes": ["lib/generated/{{dir}}/{{file}}.dart"]
            }]
        }),
        json!({"generate_for": ["lib/assets/**/*.txt"]}),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(
        config.builders[0].definition.extensions[0].input_match,
        InputMatch::Capture
    );
    assert!(config.builders[0].definition.extensions[0].input_is_anchored);
}

#[test]
fn dynamic_manifest_preserves_per_application_runtime_mapping() {
    let m = single_manifest(
        "example:builder",
        json!({"extensions": [suffix_ext(".dart", &[".static"])], "build_to": "cache"}),
        json!({
            "is_root": false,
            "generate_for": ["**"],
            "runtime_mapping": {"extensions": [suffix_ext(".dart", &[".runtime"])]},
        }),
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert!(!config.builders[0].is_root);
    assert_eq!(
        config.builders[0].definition.extensions[0].output_suffixes,
        [".static".to_owned()]
    );
    assert_eq!(
        config.builders[0].effective_definition().extensions[0].output_suffixes,
        [".runtime"]
    );
}

#[test]
fn dynamic_manifest_rejects_unsupported_version() {
    let m = manifest_with(vec![], vec![], json!({"version": 7}));
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(error.to_string(), "unsupported builder manifest version: 7");
}

#[test]
fn dynamic_manifest_rejects_missing_worker_entrypoint() {
    let m = manifest_with(vec![], vec![], json!({"worker_entrypoint": ""}));
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "builder manifest has no worker entrypoint"
    );
}

#[test]
fn dynamic_manifest_rejects_duplicate_definitions() {
    let m = manifest(
        vec![],
        vec![
            def_entry("example:builder", json!({})),
            def_entry("example:builder", json!({})),
        ],
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "builder manifest contains duplicate definitions"
    );
}

#[test]
fn dynamic_manifest_rejects_configured_builder_without_definition() {
    let m = manifest(
        vec![builder_entry("example:configured", json!({}))],
        vec![def_entry("example:other", json!({}))],
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "configured builder is missing from definitions: example:configured"
    );
}

#[test]
fn dynamic_manifest_rejects_configured_builder_without_generate_for() {
    let mut b = builder_entry("example:builder", json!({"generate_for": []}));
    b.as_object_mut().unwrap().remove("is_root");
    let m = manifest(vec![b], vec![def_entry("example:builder", json!({}))]);
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "configured builder has no generate_for: example:builder"
    );
}

#[test]
fn dynamic_manifest_rejects_configured_builder_without_target_scope() {
    let m = single_manifest("example:builder", json!({}), json!({"target": ""}));
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "configured builder has no target scope: example:builder"
    );
}

#[test]
fn dynamic_manifest_rejects_invalid_input_match() {
    let m = single_manifest(
        "example:builder",
        json!({
            "extensions": [{
                "input_suffix": ".txt",
                "input_match": "regex",
                "input_anchored": false,
                "output_suffixes": [".generated"]
            }]
        }),
        json!({}),
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "unsupported input match for example:builder: regex"
    );
}

#[test]
fn dynamic_manifest_rejects_invalid_capture_output() {
    let m = single_manifest(
        "example:capture",
        json!({
            "extensions": [{
                "input_suffix": "lib/assets/{{file}}.txt",
                "input_match": "capture",
                "input_anchored": false,
                "output_suffixes": ["lib/generated/{{missing}}.dart"]
            }]
        }),
        json!({"generate_for": ["lib/assets/**/*.txt"]}),
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported build extension metadata")
    );
}

#[test]
fn dynamic_manifest_rejects_post_process_triggers() {
    let triggers = json!({"triggers": [{"kind": "import", "value": "example/marker.dart"}]});
    let m = manifest(
        vec![post_builder(
            "example:post",
            ".generated",
            "cache",
            triggers.clone(),
        )],
        vec![post_def("example:post", ".generated", "cache", triggers)],
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "unsupported triggers for post-process builder: example:post"
    );
}

#[test]
fn dynamic_manifest_rejects_mismatched_normal_runtime_mapping() {
    let m = single_manifest(
        "example:builder",
        json!({"extensions": [suffix_ext(".dart", &[".generated.dart"])], "build_to": "cache"}),
        json!({
            "generate_for": ["lib/**/*.dart"],
            "runtime_mapping": {"input_extensions": [".runtime.dart"]},
        }),
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid runtime mapping for example:builder: normal builders cannot carry input_extensions"
    );
}

#[test]
fn dynamic_manifest_preserves_post_process_runtime_mapping() {
    let m = manifest(
        vec![post_builder(
            "example:post",
            ".static",
            "cache",
            json!({"runtime_mapping": {"input_extensions": [".runtime"]}}),
        )],
        vec![post_def("example:post", ".static", "cache", json!({}))],
    );
    let config = rust_build_config_from_manifest(m).unwrap();
    assert_eq!(
        config.builders[0].definition.post_process_input_extensions,
        [".static"]
    );
    assert_eq!(
        config.builders[0]
            .effective_definition()
            .post_process_input_extensions,
        [".runtime"]
    );
    assert_eq!(config.phase_count(), 1);
}

#[test]
fn flattened_manifest_is_rejected_without_guessing_extensions() {
    let mut def = def_entry(
        "app:copy",
        json!({"input_suffix": ".txt", "output_suffix": ".out"}),
    );
    def.as_object_mut().unwrap().remove("extensions");
    let m = manifest_with(
        vec![],
        vec![def],
        json!({"fingerprint": "x", "worker_entrypoint": "worker.dart"}),
    );
    assert!(rust_build_config_from_manifest(m).is_err());
}

#[test]
fn configured_manifest_requires_root_bit() {
    let mut b = builder_entry(
        "app:copy",
        json!({"target": "app:app", "package": "app", "generate_for": ["**"]}),
    );
    let map = b.as_object_mut().unwrap();
    map.remove("is_root");
    map.remove("extensions");
    let m = manifest_with(
        vec![b],
        vec![def_entry(
            "app:copy",
            json!({"extensions": [suffix_ext(".txt", &[".out"])]}),
        )],
        json!({"fingerprint": "x", "worker_entrypoint": "worker.dart"}),
    );
    let error = rust_build_config_from_manifest(m).unwrap_err();
    assert!(error.to_string().contains("is_root"));
}
