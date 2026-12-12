use crate::builder::{
    BuildTo, BuilderDefinition, BuilderExtension, BuilderKind, ConfiguredBuilder, InputMatch,
    RustBuildConfig,
};
use crate::pattern::{expand_capture_template, match_capture_pattern};
use crate::snapshot::Snapshot;
use crate::workspace::{Workspace, matches_glob};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) use bra_core::digest::output_digest;
pub(crate) use bra_model::plan::{BuildAction, BuildSpec, BuilderInstance};

fn primary_input_for<'a>(asset: &'a str, primary_inputs: &'a BTreeMap<String, String>) -> &'a str {
    let mut current = asset;
    // A later phase can consume an output produced by an earlier phase. Follow
    // the declared-output chain so targetSources remains anchored to the
    // original primary input, as it is in build_runner.
    for _ in 0..=primary_inputs.len() {
        let Some(next) = primary_inputs.get(current) else {
            break;
        };
        current = next;
    }
    current
}

pub(crate) fn input_candidates_with_primary_inputs(
    _workspace: &Workspace,
    snapshot: &Snapshot,
    builder: &ConfiguredBuilder,
    primary_inputs: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let prefix = format!("{}|", builder.package);
    let definition = builder.effective_definition();
    snapshot
        .range(prefix.clone()..)
        .take_while(|(asset, _)| asset.starts_with(&prefix))
        .filter(|(asset, entry)| {
            is_input_candidate(
                builder,
                &definition,
                &prefix,
                asset,
                entry.exists,
                primary_inputs,
            )
        })
        .map(|(asset, _)| asset.clone())
        .collect()
}

/// Whether one snapshot asset can feed `builder`: it belongs to the
/// builder's package, exists, matches an input extension, survives the
/// excluded-suffix list, and its primary input is in scope for both
/// `generate_for` and the target's sources.
fn is_input_candidate(
    builder: &ConfiguredBuilder,
    definition: &BuilderDefinition,
    prefix: &str,
    asset: &str,
    exists: bool,
    primary_inputs: &BTreeMap<String, String>,
) -> bool {
    let Some(path) = asset.strip_prefix(prefix) else {
        return false;
    };
    if definition.adds_to_library && crate::build::shared_parts::part_id(asset).is_none() {
        return false;
    }
    if !exists {
        return false;
    }
    matches_input_extension(definition, path)
        && !is_excluded_input(builder, path)
        && matches_patterns(&builder.generate_for, &builder.generate_for_exclude, path)
        && matches_primary_scope(builder, asset, primary_inputs)
}

fn matches_input_extension(definition: &BuilderDefinition, path: &str) -> bool {
    if definition.kind == BuilderKind::PostProcess {
        definition
            .post_process_input_extensions
            .iter()
            .any(|extension| path.ends_with(extension))
    } else {
        definition
            .extensions
            .iter()
            .any(|extension| extension_matches(extension, path))
    }
}

fn is_excluded_input(builder: &ConfiguredBuilder, path: &str) -> bool {
    builder.excluded_input_suffixes.iter().any(|suffix| {
        if suffix.contains("{{") {
            match_capture_pattern(path, suffix, false).is_some()
        } else {
            path.ends_with(suffix.as_str())
        }
    })
}

/// Whether `path` matches at least one include pattern and no exclude
/// pattern. An empty include list matches nothing.
fn matches_patterns(includes: &[String], excludes: &[String], path: &str) -> bool {
    includes.iter().any(|pattern| matches_glob(pattern, path))
        && !excludes.iter().any(|pattern| matches_glob(pattern, path))
}

/// Whether the asset's primary input (following the declared-output
/// chain) is in scope for the target's sources.
fn matches_primary_scope(
    builder: &ConfiguredBuilder,
    asset: &str,
    primary_inputs: &BTreeMap<String, String>,
) -> bool {
    let primary_input = primary_input_for(asset, primary_inputs);
    let primary_path = primary_input
        .split_once('|')
        .map(|(_, path)| path)
        .unwrap_or(primary_input);
    matches_patterns(
        &builder.target_sources,
        &builder.target_sources_exclude,
        primary_path,
    )
}

pub(crate) fn build_specs_for_kind_with_primary_inputs(
    workspace: &Workspace,
    snapshot: &Snapshot,
    config: &RustBuildConfig,
    kind: Option<BuilderKind>,
    primary_inputs: &BTreeMap<String, String>,
    api_cutoff: &BTreeSet<String>,
) -> io::Result<Vec<BuildSpec>> {
    build_specs(
        workspace,
        snapshot,
        config,
        kind,
        None,
        Some(primary_inputs),
        api_cutoff,
    )
}

/// Creates the actions for one manifest phase. A later phase receives a
/// snapshot augmented by the previous phase's declared outputs, matching
/// build_runner's rule that generated assets become visible only after their
/// phase completes.
pub(crate) fn build_specs_for_phase_with_primary_inputs(
    workspace: &Workspace,
    snapshot: &Snapshot,
    config: &RustBuildConfig,
    kind: BuilderKind,
    phase: u32,
    primary_inputs: &BTreeMap<String, String>,
    api_cutoff: &BTreeSet<String>,
) -> io::Result<Vec<BuildSpec>> {
    build_specs(
        workspace,
        snapshot,
        config,
        Some(kind),
        Some(phase),
        Some(primary_inputs),
        api_cutoff,
    )
}

/// The caller in planning validates output uniqueness across all normal
/// phases and separately for post-process actions.
fn build_specs(
    workspace: &Workspace,
    snapshot: &Snapshot,
    config: &RustBuildConfig,
    kind: Option<BuilderKind>,
    phase: Option<u32>,
    primary_inputs: Option<&BTreeMap<String, String>>,
    api_cutoff: &BTreeSet<String>,
) -> io::Result<Vec<BuildSpec>> {
    let mut specs = Vec::new();
    let empty_primary_inputs = BTreeMap::new();
    let primary_inputs = primary_inputs.unwrap_or(&empty_primary_inputs);
    for builder in &config.builders {
        let definition = builder.effective_definition();
        if kind.is_some_and(|expected| definition.kind != expected) {
            continue;
        }
        if phase.is_some_and(|expected| builder.phase != expected) {
            continue;
        }
        let inputs =
            input_candidates_with_primary_inputs(workspace, snapshot, builder, primary_inputs);
        if inputs.is_empty() {
            continue;
        }
        let instance = Arc::new(BuilderInstance {
            builder: definition.clone(),
            target: builder.target.clone(),
            package: builder.package.clone(),
            is_root: builder.is_root,
            phase: config.global_phase(builder),
            instance_key: format!(
                "{}|{}|{}|{}",
                builder.target, definition.id, builder.phase, builder.package
            ),
            part_directive_suffix: builder.part_directive_suffix.clone(),
            options: builder.options.clone(),
            api_cutoff: api_cutoff.contains(definition.id.as_str()),
        });
        for input in inputs {
            let outputs = if definition.kind == BuilderKind::PostProcess {
                Vec::new()
            } else {
                outputs_for(&definition, &input)?
            };
            specs.push(Arc::new(BuildAction {
                instance: instance.clone(),
                input,
                outputs,
            }));
        }
    }
    Ok(specs)
}

/// Resolves root-relative `--api-cutoff` keys (`:name`, a spelling
/// `--define` also accepts) against the workspace root package.
pub(crate) fn resolve_api_cutoff_keys(
    api_cutoff: &BTreeSet<String>,
    root_package: &str,
) -> BTreeSet<String> {
    api_cutoff
        .iter()
        .map(|key| match key.strip_prefix(':') {
            Some(name) => format!("{root_package}:{name}"),
            None => key.clone(),
        })
        .collect()
}

/// Resolves `--api-cutoff` keys against the configured builders. A key
/// naming no configured builder could never apply, so it is an error
/// rather than a silent no-op that leaves the builder content-keyed.
/// The error is `Unsupported` so watch treats it as terminal: the key
/// set is fixed by the command line and cannot heal on a file change.
pub(crate) fn validate_api_cutoff(
    config: &RustBuildConfig,
    api_cutoff: &BTreeSet<String>,
) -> io::Result<()> {
    if api_cutoff.is_empty() {
        return Ok(());
    }
    let configured: BTreeSet<&str> = config
        .builders
        .iter()
        .map(|builder| builder.definition.id.as_str())
        .collect();
    let unknown: Vec<&str> = api_cutoff
        .iter()
        .map(String::as_str)
        .filter(|key| !configured.contains(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("Unknown --api-cutoff builder: {}", unknown.join(", ")),
    ))
}

pub(crate) fn validate_unique_outputs(specs: &[BuildSpec]) -> io::Result<()> {
    let mut owners = BTreeMap::new();
    for spec in specs {
        for output in &spec.outputs {
            if let Some(previous) = owners.insert(output.as_str(), spec) {
                let previous = previous.action_key();
                let action = spec.action_key();
                return Err(io::Error::other(format!(
                    "builder outputs collide: {output} ({previous} and {action})"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn outputs_for(builder: &BuilderDefinition, input: &str) -> io::Result<Vec<String>> {
    let (_, path) = input
        .split_once('|')
        .ok_or_else(|| io::Error::other(format!("invalid AssetId: {input}")))?;
    let mut outputs = Vec::new();
    let mut seen = BTreeSet::new();
    let mut matched_extension = false;
    for extension in &builder.extensions {
        if !extension_matches(extension, path) {
            continue;
        }
        matched_extension = true;
        for suffix in &extension.output_suffixes {
            let output = output_for(extension, input, suffix)?;
            if crate::placeholders::is_placeholder_asset(&output) {
                return Err(io::Error::other(format!(
                    "builder declares a virtual placeholder output: {output}"
                )));
            }
            if !seen.insert(output.clone()) {
                return Err(io::Error::other(format!(
                    "builder declares duplicate output for {input}: {output}"
                )));
            }
            if output == input {
                return Err(io::Error::other(format!(
                    "builder declares an output identical to its input: {input}"
                )));
            }
            outputs.push(output);
        }
    }
    if !matched_extension {
        return Err(io::Error::other(format!(
            "input does not match any build extension: {input}"
        )));
    }
    Ok(outputs)
}

fn extension_matches(extension: &BuilderExtension, path: &str) -> bool {
    match extension.input_match {
        InputMatch::All => true,
        InputMatch::Exact => path == extension.input_suffix,
        InputMatch::Capture => {
            match_capture_pattern(path, &extension.input_suffix, extension.input_is_anchored)
                .is_some()
        }
        InputMatch::Suffix => path.ends_with(extension.input_suffix.as_str()),
    }
}

fn output_for(
    extension: &BuilderExtension,
    input: &str,
    output_suffix: &str,
) -> io::Result<String> {
    let split = || {
        input
            .split_once('|')
            .ok_or_else(|| io::Error::other(format!("invalid AssetId: {input}")))
    };
    match extension.input_match {
        InputMatch::All => {
            let (package, path) = split()?;
            Ok(format!("{package}|{path}{output_suffix}"))
        }
        InputMatch::Exact => {
            let (package, path) = split()?;
            if path != extension.input_suffix {
                return Err(io::Error::other(format!(
                    "input does not match {}: {input}",
                    extension.input_suffix
                )));
            }
            Ok(format!("{package}|{output_suffix}"))
        }
        InputMatch::Capture => {
            let (package, path) = split()?;
            let matched =
                match_capture_pattern(path, &extension.input_suffix, extension.input_is_anchored)
                    .ok_or_else(|| {
                    io::Error::other(format!(
                        "input does not match capture pattern {}: {input}",
                        extension.input_suffix
                    ))
                })?;
            let names = crate::pattern::capture_names(&extension.input_suffix)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let resolved_output = expand_capture_template(output_suffix, &names, &matched.values)
                .ok_or_else(|| {
                io::Error::other(format!(
                    "output does not match capture pattern: {output_suffix}"
                ))
            })?;
            Ok(format!(
                "{package}|{}{}",
                &path[..matched.start],
                resolved_output
            ))
        }
        InputMatch::Suffix => {
            let stem = input
                .strip_suffix(extension.input_suffix.as_str())
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "input does not end with {}: {input}",
                        extension.input_suffix
                    ))
                })?;
            Ok(format!("{stem}{output_suffix}"))
        }
    }
}

pub(crate) fn output_path(
    workspace: &Workspace,
    builder: &BuilderDefinition,
    asset: &str,
) -> io::Result<PathBuf> {
    match builder.build_to {
        BuildTo::Cache => workspace.cache_path_for_asset(asset),
        BuildTo::Source => workspace.path_for_asset(asset),
    }
}

#[cfg(test)]
mod tests {
    use super::{BuildAction, BuilderInstance, outputs_for, validate_unique_outputs};
    use crate::builder::{
        BuildTo, BuilderDefinition, BuilderExtension, BuilderKind, ConfiguredBuilder, InputMatch,
    };
    use crate::snapshot::AssetSnapshot;
    use crate::test_support::TempDir;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    fn test_ext(
        input_suffix: &str,
        input_match: InputMatch,
        input_is_anchored: bool,
        output_suffixes: &[&str],
    ) -> BuilderExtension {
        BuilderExtension {
            input_suffix: input_suffix.to_owned(),
            input_match,
            input_is_anchored,
            output_suffixes: output_suffixes.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn test_builder(
        id: &str,
        build_to: BuildTo,
        extensions: Vec<BuilderExtension>,
    ) -> Arc<BuilderDefinition> {
        Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: id.to_owned(),
            kind: BuilderKind::Normal,
            extensions,
            post_process_input_extensions: Vec::new(),
            build_to,
            phase: 0,
            is_optional: false,
            output_is_optional: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        })
    }

    #[test]
    fn input_candidates_include_only_existing_matches_in_the_builder_package() {
        let (_dir, workspace) = TempDir::workspace("input-candidates", "app").unwrap();
        let builder = ConfiguredBuilder {
            definition: test_builder(
                "app:example",
                BuildTo::Source,
                vec![test_ext(".txt", InputMatch::Suffix, false, &[".out"])],
            ),
            target: "app:app".into(),
            package: "app".into(),
            is_root: true,
            target_order: 0,
            target_dependencies: None,
            package_dependencies: None,
            phase: 0,
            excluded_input_suffixes: Vec::new(),
            generate_for: vec!["**".into()],
            generate_for_exclude: Vec::new(),
            target_sources: vec!["**".into()],
            target_sources_exclude: Vec::new(),
            options: serde_json::Map::new(),
            runtime_extensions: None,
            runtime_post_process_input_extensions: None,
            part_directive_suffix: None,
        };
        let snapshot = [
            ("app2|lib/a.txt", true),
            ("app_hub|lib/a.txt", true),
            ("app|lib/z.txt", true),
            ("app|lib/missing.txt", false),
            ("app|lib/b.dart", true),
            ("app|lib/a.txt", true),
            ("other|lib/a.txt", true),
        ]
        .into_iter()
        .map(|(asset, exists)| {
            (
                asset.to_owned(),
                AssetSnapshot {
                    stamp: None,
                    exists,
                    digest: String::new(),
                    size: 0,
                },
            )
        })
        .collect();
        let candidates = super::input_candidates_with_primary_inputs(
            &workspace,
            &snapshot,
            &builder,
            &BTreeMap::new(),
        );
        assert_eq!(
            candidates,
            BTreeSet::from(["app|lib/a.txt".into(), "app|lib/z.txt".into()])
        );
    }

    #[test]
    fn outputs_for_handles_suffix_exact_capture_all_and_empty_mappings() {
        type Case = (
            &'static str,
            BuildTo,
            Vec<BuilderExtension>,
            &'static str,
            Vec<&'static str>,
        );
        let cases: Vec<Case> = vec![
            (
                "suffix multi-output",
                BuildTo::Source,
                vec![test_ext(
                    ".dart",
                    InputMatch::Suffix,
                    false,
                    &[".one.dart", ".two.dart"],
                )],
                "app|lib/model.dart",
                vec!["app|lib/model.one.dart", "app|lib/model.two.dart"],
            ),
            (
                "multiple mappings union (suffix + exact)",
                BuildTo::Source,
                vec![
                    test_ext(".txt", InputMatch::Suffix, false, &[".multi"]),
                    test_ext(
                        "lib/special.txt",
                        InputMatch::Exact,
                        true,
                        &["lib/special.generated.txt"],
                    ),
                ],
                "app|lib/special.txt",
                vec!["app|lib/special.multi", "app|lib/special.generated.txt"],
            ),
            (
                "multiple mappings non-overlapping",
                BuildTo::Source,
                vec![
                    test_ext(".txt", InputMatch::Suffix, false, &[".multi"]),
                    test_ext(
                        "lib/special.txt",
                        InputMatch::Exact,
                        true,
                        &["lib/special.generated.txt"],
                    ),
                ],
                "app|lib/input.txt",
                vec!["app|lib/input.multi"],
            ),
            (
                "exact mapping alone",
                BuildTo::Source,
                vec![test_ext(
                    "lib/special.txt",
                    InputMatch::Exact,
                    true,
                    &["lib/special.generated.txt"],
                )],
                "app|lib/special.txt",
                vec!["app|lib/special.generated.txt"],
            ),
            (
                "capture replacement",
                BuildTo::Source,
                vec![test_ext(
                    "assets/{{dir}}/{{file}}.txt",
                    InputMatch::Capture,
                    true,
                    &["lib/generated/{{dir}}/{{file}}.dart"],
                )],
                "app|assets/nested/input.txt",
                vec!["app|lib/generated/nested/input.dart"],
            ),
            (
                "all input coexists with suffix",
                BuildTo::Source,
                vec![
                    test_ext(".txt", InputMatch::Suffix, false, &[".regular"]),
                    test_ext("", InputMatch::All, false, &[".all"]),
                ],
                "app|lib/input.txt",
                vec!["app|lib/input.regular", "app|lib/input.txt.all"],
            ),
            (
                "all input without suffix match",
                BuildTo::Source,
                vec![
                    test_ext(".txt", InputMatch::Suffix, false, &[".regular"]),
                    test_ext("", InputMatch::All, false, &[".all"]),
                ],
                "app|lib/README",
                vec!["app|lib/README.all"],
            ),
            (
                "all input with a non-matching suffix",
                BuildTo::Source,
                vec![
                    test_ext(".txt", InputMatch::Suffix, false, &[".regular"]),
                    test_ext("", InputMatch::All, false, &[".all"]),
                ],
                "app|lib/model.dart",
                vec!["app|lib/model.dart.all"],
            ),
            (
                "empty output mapping",
                BuildTo::Cache,
                vec![test_ext(".dart", InputMatch::Suffix, false, &[])],
                "app|lib/model.dart",
                vec![],
            ),
        ];
        for (name, build_to, extensions, input, expected) in cases {
            let builder = test_builder("example:builder", build_to, extensions);
            assert_eq!(outputs_for(&builder, input).unwrap(), expected, "{name}");
        }

        // Capture mismatch errors out.
        let capture = test_builder(
            "example:builder",
            BuildTo::Source,
            vec![test_ext(
                "assets/{{dir}}/{{file}}.txt",
                InputMatch::Capture,
                true,
                &["lib/generated/{{dir}}/{{file}}.dart"],
            )],
        );
        assert!(outputs_for(&capture, "app|other/nested/input.txt").is_err());

        // Virtual placeholder outputs are rejected.
        let exact = test_builder(
            "example:builder",
            BuildTo::Source,
            vec![test_ext(
                "lib/special.txt",
                InputMatch::Exact,
                true,
                &["lib/special.generated.txt"],
            )],
        );
        for path in crate::placeholders::PATHS {
            let mut invalid = exact.as_ref().clone();
            invalid.extensions[0].output_suffixes = vec![path.to_owned()];
            let error = outputs_for(&invalid, "app|lib/special.txt").unwrap_err();
            assert!(error.to_string().contains("virtual placeholder output"));
        }
    }

    #[test]
    fn duplicate_outputs_are_rejected_before_execution() {
        let first = test_builder(
            "example:first",
            BuildTo::Source,
            vec![test_ext(
                "lib/input.txt",
                InputMatch::Exact,
                true,
                &["lib/generated.txt"],
            )],
        );
        let second = Arc::new(BuilderDefinition {
            id: "example:second".to_owned(),
            ..(*first).clone()
        });
        let action = |builder, key: &str| {
            Arc::new(BuildAction {
                instance: Arc::new(BuilderInstance {
                    builder,
                    target: "app:app".to_owned(),
                    package: "app".to_owned(),
                    is_root: true,
                    phase: 0,
                    instance_key: key.to_owned(),
                    options: serde_json::Map::new(),
                    part_directive_suffix: None,
                    api_cutoff: false,
                }),
                input: "app|lib/input.txt".to_owned(),
                outputs: vec!["app|lib/generated.txt".to_owned()],
            })
        };
        let specs = vec![action(first, "first"), action(second, "second")];
        let error = validate_unique_outputs(&specs).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "builder outputs collide: app|lib/generated.txt ({} and {})",
                specs[0].action_key(),
                specs[1].action_key()
            )
        );
    }

    #[test]
    fn primary_input_follows_generated_output_chain() {
        let primary_inputs = BTreeMap::from([
            (
                "app|lib/model.g.part".to_owned(),
                "app|lib/model.dart".to_owned(),
            ),
            (
                "app|lib/model.g.dart".to_owned(),
                "app|lib/model.g.part".to_owned(),
            ),
        ]);
        assert_eq!(
            super::primary_input_for("app|lib/model.g.dart", &primary_inputs),
            "app|lib/model.dart"
        );
    }
}
