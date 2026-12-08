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
fn dynamic_manifest_preserves_phase_order_and_metadata() {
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
            .map(|b| (b.definition.id.as_str(), b.definition.phase))
            .collect::<Vec<_>>(),
        vec![("example:phase-one", 0), ("example:phase-two", 1)]
    );

    // Configured phase overrides definition phase as the global worker phase.
    let global = manifest(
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
    let global_config = rust_build_config_from_manifest(global).unwrap();
    assert_eq!(global_config.global_phase(&global_config.builders[0]), 3);
    assert_eq!(global_config.global_phase(&global_config.builders[1]), 7);
    assert_eq!(global_config.phase_count(), 8);

    // Builder/definition metadata (exclusions, outputs, required suffixes, optional flag, triggers).
    let common = json!({
        "extensions": [suffix_ext(".dart", &[".gen.dart", ".meta.dart"])],
        "required_input_suffixes": [".first", ".second"],
        "is_optional": true,
        "triggers": [
            {"kind": "import", "value": "example/marker.dart"},
            {"kind": "annotation", "value": "Marker"}
        ],
    });
    let rich = manifest_with(
        vec![merge(
            builder_entry("example:rich", common.clone()),
            json!({
                "generate_for": ["lib/**/*.dart"],
                "excluded_input_suffixes": [".later.dart"],
            }),
        )],
        vec![merge(
            def_entry("example:rich", common),
            json!({"excluded_input_suffixes": [".all.dart"]}),
        )],
        json!({"trigger_digest": "trigger-digest"}),
    );
    let rich_config = rust_build_config_from_manifest(rich).unwrap();
    let b = &rich_config.builders[0];
    assert_eq!(
        rich_config.trigger_digest.as_deref(),
        Some("trigger-digest")
    );
    assert_eq!(b.excluded_input_suffixes, [".later.dart"]);
    assert_eq!(b.definition.excluded_input_suffixes, [".all.dart"]);
    assert_eq!(
        b.definition.extensions[0].output_suffixes,
        [".gen.dart", ".meta.dart"]
    );
    // A single-output manifest keeps exactly that one suffix as well.
    let single = single_manifest(
        "example:builder",
        json!({"extensions": [suffix_ext(".txt", &[".gen.txt"])]}),
        json!({}),
    );
    let single_config = rust_build_config_from_manifest(single).unwrap();
    assert_eq!(
        single_config.builders[0].definition.extensions[0].output_suffixes,
        [".gen.txt"]
    );
    assert_eq!(b.definition.required_input_suffixes, [".first", ".second"]);
    assert!(b.definition.is_optional);
    assert_eq!(
        b.definition.triggers,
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
fn dynamic_manifest_accepts_extension_and_post_process_variants() {
    // Multiple extensions (suffix + exact).
    let multi = single_manifest(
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
    let multi_cfg = rust_build_config_from_manifest(multi).unwrap();
    assert_eq!(multi_cfg.builders[0].definition.extensions.len(), 2);
    assert_eq!(
        multi_cfg.builders[0].definition.extensions[1].output_suffixes,
        ["lib/special.generated.txt"]
    );
    assert_eq!(
        multi_cfg.builders[0].definition.extensions[1].input_match,
        InputMatch::Exact
    );

    // All-input mapping.
    let all = single_manifest(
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
    let all_cfg = rust_build_config_from_manifest(all).unwrap();
    let all_ext = &all_cfg.builders[0].definition.extensions[0];
    assert_eq!(all_ext.input_match, InputMatch::All);
    assert_eq!(all_ext.input_suffix, "");

    // Capture mapping.
    let capture = single_manifest(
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
    let capture_cfg = rust_build_config_from_manifest(capture).unwrap();
    let cap_ext = &capture_cfg.builders[0].definition.extensions[0];
    assert_eq!(cap_ext.input_match, InputMatch::Capture);
    assert!(cap_ext.input_is_anchored);

    // Post-process definitions (cache and source).
    for (build_to_str, expected_build_to) in
        [("cache", BuildTo::Cache), ("source", BuildTo::Source)]
    {
        let post = manifest(
            vec![post_builder(
                "example:post",
                ".gen.txt",
                build_to_str,
                json!({}),
            )],
            vec![post_def(
                "example:post",
                ".gen.txt",
                build_to_str,
                json!({}),
            )],
        );
        let post_cfg = rust_build_config_from_manifest(post).unwrap();
        let def = &post_cfg.builders[0].definition;
        assert_eq!(def.kind, BuilderKind::PostProcess);
        assert_eq!(def.build_to, expected_build_to);
        assert_eq!(def.post_process_input_extensions, [".gen.txt"]);
        assert!(def.extensions.is_empty());
        assert!(def.output_is_optional);
    }
}

#[test]
fn dynamic_manifest_preserves_runtime_mappings() {
    let normal = single_manifest(
        "example:builder",
        json!({"extensions": [suffix_ext(".dart", &[".static"])], "build_to": "cache"}),
        json!({
            "is_root": false,
            "generate_for": ["**"],
            "runtime_mapping": {"extensions": [suffix_ext(".dart", &[".runtime"])]},
        }),
    );
    let normal_cfg = rust_build_config_from_manifest(normal).unwrap();
    assert!(!normal_cfg.builders[0].is_root);
    assert_eq!(
        normal_cfg.builders[0].definition.extensions[0].output_suffixes,
        [".static".to_owned()]
    );
    assert_eq!(
        normal_cfg.builders[0].effective_definition().extensions[0].output_suffixes,
        [".runtime"]
    );

    let post = manifest(
        vec![post_builder(
            "example:post",
            ".static",
            "cache",
            json!({"runtime_mapping": {"input_extensions": [".runtime"]}}),
        )],
        vec![post_def("example:post", ".static", "cache", json!({}))],
    );
    let post_cfg = rust_build_config_from_manifest(post).unwrap();
    assert_eq!(
        post_cfg.builders[0]
            .definition
            .post_process_input_extensions,
        [".static"]
    );
    assert_eq!(
        post_cfg.builders[0]
            .effective_definition()
            .post_process_input_extensions,
        [".runtime"]
    );
    assert_eq!(post_cfg.phase_count(), 1);
}

#[test]
fn dynamic_manifest_rejects_invalid_manifests() {
    let mut missing_gen_for = builder_entry("example:builder", json!({"generate_for": []}));
    missing_gen_for.as_object_mut().unwrap().remove("is_root");

    let mut flattened_def = def_entry(
        "app:copy",
        json!({"input_suffix": ".txt", "output_suffix": ".out"}),
    );
    flattened_def.as_object_mut().unwrap().remove("extensions");

    let mut missing_root = builder_entry(
        "app:copy",
        json!({"target": "app:app", "package": "app", "generate_for": ["**"]}),
    );
    missing_root.as_object_mut().unwrap().remove("is_root");
    missing_root.as_object_mut().unwrap().remove("extensions");

    let trigger_ext = json!({"extensions": [suffix_ext(".dart", &[".generated.dart"])]});
    let post_triggers = json!({"triggers": [{"kind": "import", "value": "example/marker.dart"}]});

    let cases: Vec<(&str, BuilderManifestFile, &str, bool)> = vec![
        (
            "unsupported trigger kind",
            manifest(
                vec![merge(
                    builder_entry("example:trigger", trigger_ext.clone()),
                    json!({"generate_for": ["lib/**/*.dart"]}),
                )],
                vec![merge(
                    def_entry("example:trigger", trigger_ext),
                    json!({"triggers": [{"kind": "library", "value": "example/marker.dart"}]}),
                )],
            ),
            "unsupported trigger",
            false,
        ),
        (
            "non-empty all input",
            single_manifest(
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
            ),
            "unsupported build extension metadata",
            false,
        ),
        (
            "unsupported version",
            manifest_with(vec![], vec![], json!({"version": 7})),
            "unsupported builder manifest version: 7",
            true,
        ),
        (
            "missing worker entrypoint",
            manifest_with(vec![], vec![], json!({"worker_entrypoint": ""})),
            "builder manifest has no worker entrypoint",
            true,
        ),
        (
            "duplicate definitions",
            manifest(
                vec![],
                vec![
                    def_entry("example:builder", json!({})),
                    def_entry("example:builder", json!({})),
                ],
            ),
            "builder manifest contains duplicate definitions",
            true,
        ),
        (
            "configured builder without definition",
            manifest(
                vec![builder_entry("example:configured", json!({}))],
                vec![def_entry("example:other", json!({}))],
            ),
            "configured builder is missing from definitions: example:configured",
            true,
        ),
        (
            "configured builder without generate_for",
            manifest(
                vec![missing_gen_for],
                vec![def_entry("example:builder", json!({}))],
            ),
            "configured builder has no generate_for: example:builder",
            true,
        ),
        (
            "configured builder without target scope",
            single_manifest("example:builder", json!({}), json!({"target": ""})),
            "configured builder has no target scope: example:builder",
            true,
        ),
        (
            "invalid input match",
            single_manifest(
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
            ),
            "unsupported input match for example:builder: regex",
            true,
        ),
        (
            "invalid capture output",
            single_manifest(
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
            ),
            "unsupported build extension metadata",
            false,
        ),
        (
            "post-process triggers",
            manifest(
                vec![post_builder(
                    "example:post",
                    ".generated",
                    "cache",
                    post_triggers.clone(),
                )],
                vec![post_def(
                    "example:post",
                    ".generated",
                    "cache",
                    post_triggers,
                )],
            ),
            "unsupported triggers for post-process builder: example:post",
            true,
        ),
        (
            "mismatched normal runtime mapping",
            single_manifest(
                "example:builder",
                json!({"extensions": [suffix_ext(".dart", &[".generated.dart"])], "build_to": "cache"}),
                json!({
                    "generate_for": ["lib/**/*.dart"],
                    "runtime_mapping": {"input_extensions": [".runtime.dart"]},
                }),
            ),
            "invalid runtime mapping for example:builder: normal builders cannot carry input_extensions",
            true,
        ),
        (
            "flattened manifest",
            manifest_with(
                vec![],
                vec![flattened_def],
                json!({"fingerprint": "x", "worker_entrypoint": "worker.dart"}),
            ),
            "",
            false,
        ),
        (
            "missing is_root",
            manifest_with(
                vec![missing_root],
                vec![def_entry(
                    "app:copy",
                    json!({"extensions": [suffix_ext(".txt", &[".out"])]}),
                )],
                json!({"fingerprint": "x", "worker_entrypoint": "worker.dart"}),
            ),
            "is_root",
            false,
        ),
    ];

    for (name, m, expected, exact) in cases {
        let error = rust_build_config_from_manifest(m).unwrap_err().to_string();
        if exact {
            assert_eq!(error, expected, "{name}");
        } else {
            assert!(
                error.contains(expected),
                "{name}: expected {expected:?}, got {error:?}"
            );
        }
    }
}
