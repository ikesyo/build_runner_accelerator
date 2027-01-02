mod dirty_obligations;
mod stamps;

use super::dirty::{expand_dirty_dependents, expand_dirty_dependents_with_removed};
use super::execution::execution_order;
use super::part_directive::declares_part_directive;
use crate::builder::{BuildTo, BuilderDefinition, BuilderKind, ConfiguredBuilder, RustBuildConfig};
use crate::graph::{ActionState, GraphState};
use crate::plan::{BuildAction, BuildSpec, BuilderInstance};
use crate::workspace::Workspace;
#[cfg(unix)]
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) fn configured_builder(
    id: &str,
    target: &str,
    target_order: u32,
    phase: u32,
) -> ConfiguredBuilder {
    ConfiguredBuilder {
        definition: Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: id.to_owned(),
            kind: BuilderKind::Normal,
            extensions: Vec::new(),
            post_process_input_extensions: Vec::new(),
            build_to: BuildTo::Source,
            phase,
            is_optional: false,
            output_is_optional: false,
            required_input_suffixes: Vec::new(),
            excluded_input_suffixes: Vec::new(),
            applies_builder: None,
            triggers: Vec::new(),
        }),
        target: target.to_owned(),
        package: "app".to_owned(),
        is_root: true,
        target_order,
        target_dependencies: None,
        package_dependencies: Some(BTreeSet::new()),
        phase,
        excluded_input_suffixes: Vec::new(),
        generate_for: vec!["**".to_owned()],
        generate_for_exclude: Vec::new(),
        target_sources: vec!["**".to_owned()],
        target_sources_exclude: Vec::new(),
        options: serde_json::Map::new(),
        runtime_extensions: None,
        runtime_post_process_input_extensions: None,
        part_directive_suffix: None,
    }
}

fn build_spec(builder: &ConfiguredBuilder, input: &str, outputs: &[&str]) -> BuildSpec {
    Arc::new(BuildAction {
        instance: Arc::new(BuilderInstance {
            builder: builder.definition.clone(),
            target: builder.target.clone(),
            package: builder.package.clone(),
            is_root: builder.is_root,
            phase: builder.phase,
            instance_key: format!(
                "{}|{}|{}|{}",
                builder.target, builder.definition.id, builder.phase, builder.package
            ),
            options: builder.options.clone(),
            part_directive_suffix: None,
            api_cutoff: false,
        }),
        input: input.to_owned(),
        outputs: outputs.iter().map(|output| (*output).to_owned()).collect(),
    })
}

#[test]
fn execution_order_runs_cross_target_producer_before_consumer() {
    let builders = vec![
        // Target 0 consumes an output produced by target 1 in an earlier
        // phase. Phase order must win over target order.
        configured_builder("consumer", "app:consumer", 0, 1),
        configured_builder("producer", "app:producer", 1, 0),
    ];

    assert_eq!(execution_order(&builders), vec![1, 0]);
}

#[test]
fn dirty_dependents_use_planned_outputs_and_primary_inputs() {
    let producer_builder = configured_builder("producer", "app:producer", 0, 0);
    let consumer_builder = configured_builder("consumer", "app:consumer", 1, 1);
    let producer = build_spec(
        &producer_builder,
        "app|lib/seed.dart",
        &["app|lib/generated.dart"],
    );
    let consumer = build_spec(
        &consumer_builder,
        "app|lib/generated.dart",
        &["app|lib/consumer.txt"],
    );
    let state = GraphState {
        actions: BTreeMap::from([
            (
                producer.action_key(),
                ActionState {
                    builder: producer.instance.builder.id.clone(),
                    input: producer.input.clone(),
                    status: "not_triggered".to_owned(),
                    ..ActionState::default()
                },
            ),
            (
                consumer.action_key(),
                ActionState {
                    builder: consumer.instance.builder.id.clone(),
                    input: consumer.input.clone(),
                    status: "skipped_missing_input".to_owned(),
                    ..ActionState::default()
                },
            ),
        ]),
        ..GraphState::default()
    };
    let mut dirty = vec![producer.clone()];

    expand_dirty_dependents(&mut dirty, &[producer.clone(), consumer.clone()], &state);

    assert_eq!(
        dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<Vec<_>>(),
        vec![producer.action_key(), consumer.action_key()]
    );

    // A producer with no prior output can emit a planned output after its
    // input changes, so the skipped consumer must be reconsidered this build.
    let mut successful_empty_state = state;
    successful_empty_state
        .actions
        .get_mut(&producer.action_key())
        .expect("producer action exists")
        .status = "success".to_owned();
    let mut dirty = vec![producer.clone()];
    expand_dirty_dependents(
        &mut dirty,
        &[producer.clone(), consumer.clone()],
        &successful_empty_state,
    );
    assert_eq!(
        dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<Vec<_>>(),
        vec![producer.action_key(), consumer.action_key()]
    );
}

#[test]
fn removed_output_rewalks_shared_ancestors_under_more_permissive_visibility() {
    // Several consumers resolve through one shared entrypoint that depends
    // on the same generated asset. The ancestor walk is memoized across
    // seeds, so a later seed whose visibility is more permissive than the
    // walk that first reached the shared ancestors must re-walk them
    // instead of reusing the narrower result.
    let entry = "app|lib/entry.dart";
    let shared = "app|lib/shared.g.dart";
    let phase3_builder = configured_builder("phase3", "app:root", 0, 3);
    let phase7_builder = configured_builder("phase7", "app:root", 0, 7);
    let mut post_builder = configured_builder("post", "app:root", 0, 3);
    Arc::make_mut(&mut post_builder.definition).kind = BuilderKind::PostProcess;
    let phase3 = build_spec(&phase3_builder, entry, &["app|lib/phase3.txt"]);
    let phase7 = build_spec(&phase7_builder, entry, &["app|lib/phase7.txt"]);
    let post = build_spec(&post_builder, entry, &["app|lib/post.txt"]);
    let specs = vec![phase3.clone(), phase7.clone(), post.clone()];
    let state = GraphState {
        actions: specs
            .iter()
            .map(|spec| {
                (
                    spec.action_key(),
                    ActionState {
                        builder: spec.instance.builder.id.clone(),
                        input: spec.input.clone(),
                        outputs: spec.outputs.clone(),
                        resolver_entrypoints: vec![entry.to_owned()],
                        status: "success".to_owned(),
                        ..ActionState::default()
                    },
                )
            })
            .collect(),
        resolver_dep_graph: BTreeMap::from([(entry.to_owned(), vec![shared.to_owned()])]),
        ..GraphState::default()
    };
    let run = |removed: &[(String, u32, BuilderKind)]| {
        let mut dirty = Vec::new();
        expand_dirty_dependents_with_removed(&mut dirty, &specs, &state, removed, None);
        dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<BTreeSet<_>>()
    };
    let all = BTreeSet::from([phase3.action_key(), phase7.action_key(), post.action_key()]);
    // After(5) reaches only the phase 7 and post-process consumers; the
    // following After(1) seed must re-walk and add the phase 3 consumer.
    assert_eq!(
        run(&[
            (shared.to_owned(), 5, BuilderKind::Normal),
            (shared.to_owned(), 1, BuilderKind::Normal),
        ]),
        all
    );
    // A post-process-only walk reaches only the post-process consumer; the
    // following After(1) seed must re-walk for the normal consumers.
    assert_eq!(
        run(&[
            (shared.to_owned(), 0, BuilderKind::PostProcess),
            (shared.to_owned(), 1, BuilderKind::Normal),
        ]),
        all
    );
    // The narrower walk alone stays narrow: no over-dirtying.
    assert_eq!(
        run(&[(shared.to_owned(), 5, BuilderKind::Normal)]),
        BTreeSet::from([phase7.action_key(), post.action_key()])
    );
    assert_eq!(
        run(&[(shared.to_owned(), 0, BuilderKind::PostProcess)]),
        BTreeSet::from([post.action_key()])
    );
}

#[test]
fn undemanded_optional_chain_does_not_dirty_cleanup_without_normal_demand() {
    let mut first = configured_builder("first", "app:root", 0, 0);
    Arc::make_mut(&mut first.definition).is_optional = true;
    let mut second = configured_builder("second", "app:root", 0, 1);
    Arc::make_mut(&mut second.definition).is_optional = true;
    let mut cleanup = configured_builder("cleanup", "app:root", 0, 3);
    Arc::make_mut(&mut cleanup.definition).kind = BuilderKind::PostProcess;
    let consumer = configured_builder("consumer", "app:root", 0, 2);
    let first = build_spec(&first, "app|lib/input.seed", &["app|lib/input.stage"]);
    let second = build_spec(&second, "app|lib/input.stage", &["app|lib/input.ready"]);
    let cleanup = build_spec(&cleanup, "app|lib/input.ready", &[]);
    let consumer = build_spec(&consumer, "app|lib/input.ready", &["app|lib/input.final"]);
    let specs = vec![
        first.clone(),
        second.clone(),
        cleanup.clone(),
        consumer.clone(),
    ];
    let state = GraphState {
        actions: [
            (&first, "undemanded"),
            (&second, "undemanded"),
            (&cleanup, "skipped_missing_input"),
        ]
        .into_iter()
        .map(|(spec, status)| {
            (
                spec.action_key(),
                ActionState {
                    builder: spec.instance.builder.id.clone(),
                    input: spec.input.clone(),
                    status: status.into(),
                    ..ActionState::default()
                },
            )
        })
        .collect(),
        ..GraphState::default()
    };
    let mut dirty = vec![first.clone(), second.clone()];
    expand_dirty_dependents(&mut dirty, &specs, &state);
    assert_eq!(dirty.len(), 2, "cleanup cannot supply optional demand");
    // A new normal consumer has no recorded reads yet. Its primary input
    // connects both optional stages to real demand before cleanup expansion.
    dirty.push(consumer.clone());
    expand_dirty_dependents(&mut dirty, &specs, &state);
    assert!(
        dirty
            .iter()
            .any(|spec| spec.action_key() == cleanup.action_key())
    );
}

#[test]
fn generated_glob_candidates_invalidate_consumers_with_phase_visibility() {
    let mut producer = configured_builder("producer", "app:root", 0, 0);
    Arc::make_mut(&mut producer.definition).is_optional = true;
    let aggregate = configured_builder("aggregate", "app:root", 0, 2);
    let consumer = configured_builder("consumer", "app:root", 0, 3);
    let producer = build_spec(&producer, "app|lib/new.seed", &["app|lib/new.stage"]);
    let aggregate = build_spec(&aggregate, "app|lib/index.seed", &["app|lib/index"]);
    let consumer = build_spec(&consumer, "app|lib/main.dart", &["app|lib/main.js"]);
    let hidden = build_spec(
        &configured_builder("hidden", "app:root", 0, 0),
        "app|lib/hidden.dart",
        &[],
    );
    let specs = vec![
        producer.clone(),
        aggregate.clone(),
        consumer.clone(),
        hidden.clone(),
    ];
    let state = GraphState {
        actions: BTreeMap::from([
            (
                hidden.action_key(),
                ActionState {
                    input: hidden.input.clone(),
                    reads: vec!["app|lib/old.stage".into()],
                    status: "success".into(),
                    ..ActionState::default()
                },
            ),
            (
                aggregate.action_key(),
                ActionState {
                    input: aggregate.input.clone(),
                    glob_reads: vec![crate::protocol::GlobRead {
                        package: "app".into(),
                        pattern: "lib/*.stage".into(),
                    }],
                    outputs: aggregate.outputs.clone(),
                    status: "success".into(),
                    ..ActionState::default()
                },
            ),
            (
                consumer.action_key(),
                ActionState {
                    input: consumer.input.clone(),
                    reads: aggregate.outputs.clone(),
                    status: "success".into(),
                    ..ActionState::default()
                },
            ),
        ]),
        ..GraphState::default()
    };
    let mut dirty = vec![producer.clone()];
    expand_dirty_dependents(&mut dirty, &specs, &state);
    assert_eq!(
        dirty.len(),
        3,
        "new optional candidate invalidates glob and its reader"
    );
    let mut conservative = state.clone();
    conservative
        .actions
        .get_mut(&hidden.action_key())
        .unwrap()
        .reads
        .push("app|lib/new.stage".into());
    let mut dirty = vec![producer.clone()];
    expand_dirty_dependents(&mut dirty, &specs, &conservative);
    assert_eq!(
        dirty.len(),
        4,
        "ordinary dirty-producer resolver/read propagation stays conservative"
    );
    for (asset, phase, kind, count) in [
        ("app|lib/old.stage", 0, BuilderKind::Normal, 2),
        ("app|lib/old.stage", 2, BuilderKind::Normal, 0),
        ("app|lib/old.stage", 4, BuilderKind::Normal, 0),
        ("app|lib/old.stage", 0, BuilderKind::PostProcess, 0),
        ("other|lib/old.stage", 0, BuilderKind::Normal, 0),
        ("app|lib/old.other", 0, BuilderKind::Normal, 0),
    ] {
        let mut dirty = vec![];
        expand_dirty_dependents_with_removed(
            &mut dirty,
            &specs,
            &state,
            &[(asset.into(), phase, kind)],
            None,
        );
        assert_eq!(
            dirty.len(),
            count,
            "removed candidate {asset} / {phase} / {kind:?}"
        );
    }
}

#[test]
fn part_directive_scanner_matches_source_gen_semantics() {
    // Declared with the expected URI.
    assert!(declares_part_directive(
        "part 'foo.g.dart';\n",
        "foo.g.dart"
    ));
    // Double quotes, extra spacing, raw-string prefix, leading directives.
    assert!(declares_part_directive(
        "library x;\npart   \"foo.g.dart\";\n",
        "foo.g.dart"
    ));
    assert!(declares_part_directive("part r'foo.g.dart';", "foo.g.dart"));
    assert!(declares_part_directive(
        "import 'a.dart';\npart 'other.dart';\npart 'foo.g.dart';",
        "foo.g.dart"
    ));
    // Different URI does not qualify.
    assert!(!declares_part_directive("part 'foo.g.dart';", "bar.g.dart"));
    assert!(!declares_part_directive(
        "part 'foo.freezed.dart';",
        "foo.g.dart"
    ));
    // `part of` is a part-of declaration, never a part list.
    assert!(!declares_part_directive(
        "part of 'foo.g.dart';",
        "foo.g.dart"
    ));
    assert!(!declares_part_directive("part of foo;\n", "foo.g.dart"));
    // Word boundary: "departure" and "parts" are not the keyword.
    assert!(!declares_part_directive(
        "departure 'foo.g.dart';\n",
        "foo.g.dart"
    ));
    // A `part 'uri'` shape inside a comment over-matches to running the
    // action — the conservative direction.
    assert!(declares_part_directive(
        "// part 'foo.g.dart' is missing\nimport 'dart:io';",
        "foo.g.dart"
    ));
    // Comments between `part` and the URI are valid Dart trivia.
    assert!(declares_part_directive(
        "part /* note */ 'foo.g.dart';",
        "foo.g.dart"
    ));
    assert!(declares_part_directive(
        "part // note\n'foo.g.dart';",
        "foo.g.dart"
    ));
    // Unterminated comment or an unrecognized token after `part` is
    // ambiguous — keep the action.
    assert!(declares_part_directive(
        "part /* note 'foo.g.dart';",
        "foo.g.dart"
    ));
    assert!(declares_part_directive("part foo;", "foo.g.dart"));
    // Triple-quoted URIs are valid Dart and are parsed normally.
    assert!(declares_part_directive(
        "part '''foo.g.dart''';",
        "foo.g.dart"
    ));
    assert!(declares_part_directive(
        "part \"\"\"foo.g.dart\"\"\";",
        "foo.g.dart"
    ));
    assert!(declares_part_directive(
        "part r'''foo.g.dart''';",
        "foo.g.dart"
    ));
    // A lone quote inside a triple-quoted URI does not terminate it.
    assert!(!declares_part_directive(
        "part '''don't.dart''';",
        "foo.g.dart"
    ));
    assert!(!declares_part_directive(
        "part '''other.dart''';",
        "foo.g.dart"
    ));
    // Conservative: escaped and unterminated URIs keep the action.
    assert!(declares_part_directive(
        "part 'foo\\u002eg.dart';",
        "foo.g.dart"
    ));
    assert!(declares_part_directive("part 'foo.g.dart", "foo.g.dart"));
    assert!(declares_part_directive("part '''foo.g.dart", "foo.g.dart"));
    assert!(declares_part_directive(
        "// kept as part 'cause x\npart 'foo.g.dart';",
        "foo.g.dart"
    ));
    assert!(declares_part_directive(
        "// kept as part 'cause x\rpart 'foo.g.dart';",
        "foo.g.dart"
    ));
}

struct TemporaryWorkspace(PathBuf);

impl TemporaryWorkspace {
    fn new() -> io::Result<Self> {
        let (dir, _) = crate::test_support::TempDir::workspace("build-stage-output-reuse", "app")?;
        let canonical = crate::workspace::canonicalize(dir.path())?;
        // Replace the guard path with the canonicalized path before dropping the temporary handle.
        let mut dir = dir;
        dir.0 = PathBuf::new();
        Ok(Self(canonical))
    }
}

impl Drop for TemporaryWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn graph_identity_rejects_resolution_changes_before_build_actions() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    let path = temporary.0.join(".dart_tool/package_config.json");
    fs::create_dir(temporary.0.join("old_dep"))?;
    fs::write(
        &path,
        r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"},{"name":"dep","rootUri":"../old_dep/"}]}"#,
    )?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let config = dirty_test_config(&[]);
    let before = crate::builder::config_digest(&workspace, &config)?;
    let original = fs::read(&path)?;
    fs::create_dir(temporary.0.join("other"))?;
    let replacement = path.with_extension("replacement");
    fs::write(
        &replacement,
        r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"},{"name":"dep","rootUri":"../other/"}]}"#,
    )?;
    #[cfg(windows)]
    fs::remove_file(&path)?;
    fs::rename(replacement, &path)?;
    for stale in [&workspace, &workspace.clone()] {
        assert!(
            crate::builder::config_digest(stale, &config)
                .unwrap_err()
                .to_string()
                .contains("changed after workspace preparation")
        );
    }
    let options = crate::cli::Options::parse(
        [
            "build".to_owned(),
            "--root".to_owned(),
            temporary.0.to_string_lossy().into_owned(),
        ]
        .into_iter(),
    )?;
    let manifest =
        crate::frontend::prepare_native_frontend(&options, &workspace, &GraphState::default());
    assert!(
        manifest
            .err()
            .unwrap()
            .to_string()
            .contains("changed after workspace preparation")
    );
    let graph = super::graph_path(&workspace);
    let result = super::run_with_config_session(
        &options,
        None,
        workspace.clone(),
        crate::frontend::NativeFrontend::new(config.clone()),
        super::LoadedGraph::resident(GraphState::default(), &graph),
        true,
        &crate::watch::WatchChanges::default(),
        std::time::Instant::now(),
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("changed after workspace preparation")
    );
    assert!(!graph.exists());
    assert!(
        !temporary
            .0
            .join(".dart_tool/build_runner_accelerator/builder-manifest.json")
            .exists()
    );
    let fresh = Workspace::load(temporary.0.clone())?;
    assert_ne!(
        crate::workspace::canonicalize(workspace.package_root("dep")?)?,
        crate::workspace::canonicalize(fresh.package_root("dep")?)?,
    );
    assert_ne!(before, crate::builder::config_digest(&fresh, &config)?);
    fs::write(&path, &original)?;
    assert_eq!(before, crate::builder::config_digest(&workspace, &config)?);
    fs::remove_file(path)?;
    assert!(crate::builder::config_digest(&workspace, &config).is_err());
    Ok(())
}

#[test]
fn commit_reuses_or_recreates_dynamic_output_from_deleted_action() -> io::Result<()> {
    for previous_bytes in [&b"obsolete output"[..], &b"replacement output"[..]] {
        commit_reused_dynamic_output(previous_bytes)?;
    }
    Ok(())
}

#[test]
fn filtered_commit_prunes_edges_after_whole_cache_cleanup() -> io::Result<()> {
    let (temporary, workspace, config, initial) = planning_fixture(1)?;
    let mut producer = config.builders[0].clone();
    Arc::make_mut(&mut producer.definition).id = "app:cached".into();
    Arc::make_mut(&mut producer.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[producer, config.builders[1].clone()]);
    let mut state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "old".into(),
        ..GraphState::default()
    };
    let plan = super::planning::create(&workspace, &state, &config, &initial, &BTreeSet::new())?;
    let cached = &plan.specs[0].outputs[0];
    let file = workspace.cache_path_for_asset(cached)?;
    fs::write(workspace.path_for_asset(&plan.specs[0].input)?, b"source")?;
    // The second producer moves from cache to source. The first stays
    // cached and undemanded, so only whole-tree cleanup deletes its file
    // in a continuing session.
    for spec in &plan.specs {
        let output = &spec.outputs[0];
        let path = workspace.cache_path_for_asset(output)?;
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, b"generated")?;
        state.actions.insert(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: vec![output.clone()],
                status: "success".into(),
                ..ActionState::default()
            },
        );
        state.output_locations.insert(output.clone(), true);
        state
            .stock_input_order
            .insert(spec.action_key(), vec![spec.input.clone()]);
    }
    state
        .resolver_dep_graph
        .insert(cached.clone(), vec![plan.specs[0].input.clone()]);
    // A drain-only origin is also omitted, but has no cache deletion.
    let external = "ext|lib/bridge.dart";
    state
        .resolver_dep_graph
        .insert(external.into(), vec![cached.clone()]);
    let mut preflight = None;
    assert_eq!(
        super::filtered_transition_reason(
            &workspace,
            &config,
            false,
            &state,
            &mut preflight,
            &BTreeSet::new()
        )?,
        None
    );
    let preflight = preflight.unwrap();
    assert!(preflight.snapshot[cached].exists);
    state.assets = preflight.snapshot.clone();
    let path = super::graph_path(&workspace);
    let options = crate::cli::Options::parse(
        [
            "build".into(),
            "--root".into(),
            temporary.0.to_string_lossy().into_owned(),
        ]
        .into_iter(),
    )?;
    super::filtered::run(
        &options,
        None,
        &workspace,
        &mut state,
        &config,
        &preflight.config_digest,
        &path,
        &preflight.packages,
        &preflight.plan,
        &[crate::build_filter::BuildFilter::parse(
            "lib/unrelated.dart",
        )?],
        false,
        &preflight.snapshot,
        &BTreeSet::new(),
        false,
        &crate::snapshot::ScanPolicy::new(&workspace),
        std::time::Instant::now(),
    )?;
    let saved = super::recovery::recover_and_load(&path)?;
    assert!(!file.exists());
    assert!(!saved.assets.contains_key(cached));
    assert!(!saved.resolver_dep_graph.contains_key(cached));
    assert!(!saved.assets.contains_key(external));
    assert_eq!(saved.resolver_dep_graph[external], [cached.as_str()]);
    Ok(())
}

#[test]
fn commit_prunes_reported_edges_after_post_process_deletion() -> io::Result<()> {
    check_post_process_deletion(false)
}

#[test]
fn commit_prunes_reported_edges_despite_legacy_retention() -> io::Result<()> {
    check_post_process_deletion(true)
}

fn check_post_process_deletion(retain: bool) -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::transaction::PendingTransaction;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let source = "app|lib/main.dart";
    let cached = "app|lib/cached.dart";
    fs::write(workspace.path_for_asset(source)?, b"source")?;
    let file = workspace.cache_path_for_asset(cached)?;
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, b"cached")?;
    let mut post = configured_builder("delete", "app:default", 0, 1);
    let definition = Arc::make_mut(&mut post.definition);
    definition.kind = BuilderKind::PostProcess;
    definition.build_to = BuildTo::Cache;
    let mut producer = configured_builder("produce", "app:default", 0, 0);
    Arc::make_mut(&mut producer.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[producer, post.clone()]);
    let mut state = GraphState {
        config_digest: "same".into(),
        ..GraphState::default()
    };
    state.actions.insert(
        "producer".into(),
        ActionState {
            builder: "produce".into(),
            input: source.into(),
            outputs: vec![cached.into()],
            ..ActionState::default()
        },
    );
    let packages = BTreeSet::from(["app".into()]);
    let generated = BTreeSet::from([cached.into()]);
    let (initial, _, _) =
        super::snapshot::scan_committed(&workspace, &state, &config, &packages, None, None, None)?;
    assert!(initial[cached].exists);
    state.assets = initial.clone();
    let mut transaction = PendingTransaction::new(&[], &state, vec![]);
    transaction.merge_dep_graph(
        &mut state,
        BTreeMap::from([
            (source.into(), vec![cached.into()]),
            (cached.into(), vec![source.into()]),
        ]),
    );
    assert!(state.has_resolver_cycle());
    super::results::record_build_result(
        &workspace,
        &state,
        &build_spec(&post, cached, &[]),
        serde_json::from_value(serde_json::json!({
            "type": "build_result", "id": 1, "status": "success",
            "outputs": [], "deleted": [cached], "resolver_used": false,
        }))?,
        None,
        &mut transaction,
    )?;
    let path = super::graph_path(&workspace);
    commit(
        &mut state,
        CommitInputs {
            only_check: false,
            keep_modified_outputs: retain,
            explicit_keep_modified_outputs: false,
            workspace: &workspace,
            state_path: &path,
            build_config: &config,
            config_digest: "same".into(),
            scanned_packages: &packages,
            expected_outputs: generated.clone(),
            source_snapshot_evidence: Some((&initial, &generated)),
            filtered_snapshot_evidence: None,
            scan_policy: None,
            transaction,
        },
    )?;
    let saved = super::recovery::recover_and_load(&path)?;
    assert!(!file.exists());
    if retain {
        // The unwritten producer's logical entry survives physical deletion.
        assert_eq!(saved.assets[cached], initial[cached]);
    } else {
        assert!(!saved.assets[cached].exists);
    }
    assert!(!saved.resolver_dep_graph.contains_key(cached));
    assert_eq!(saved.resolver_dep_graph[source], [cached]);
    assert!(!saved.has_resolver_cycle());
    Ok(())
}

#[test]
fn committed_dependencies_reuse_only_known_sources_outside_globs() -> io::Result<()> {
    use crate::digest::digest_bytes;
    use crate::protocol::GlobRead;
    use crate::snapshot::{glob_asset_key, scan_packages};

    let (_temp, workspace) = crate::test_support::TempDir::workspace("tracked-sources", "app")?;
    let known = "app|lib/known.dart";
    let member = "app|lib/member.dart";
    let new = "app|lib/new.dart";
    let removed = "app|lib/member_removed.dart";
    for asset in [known, member, removed] {
        fs::write(workspace.path_for_asset(asset)?, b"before")?;
    }
    let initial = scan_packages(&workspace, &BTreeSet::from(["app".into()]))?;
    for asset in [known, member, new] {
        fs::write(workspace.path_for_asset(asset)?, b"after")?;
    }
    fs::remove_file(workspace.path_for_asset(removed)?)?;
    workspace.clear_asset_caches()?;
    let glob = GlobRead {
        package: "app".into(),
        pattern: "lib/member*.dart".into(),
    };
    let action = ActionState {
        input: known.into(),
        reads: vec![removed.into()],
        resolver_reads: vec![member.into(), new.into()],
        glob_reads: vec![glob.clone()],
        ..Default::default()
    };
    let state = GraphState {
        actions: [("key".into(), action)].into(),
        ..Default::default()
    };
    // Empty package set forces all four assets through tracked dependency reads.
    let config = dirty_test_config(&[]);
    let packages = BTreeSet::new();
    let (post, _, _) = super::snapshot::scan_committed(
        &workspace,
        &state,
        &config,
        &packages,
        Some(&|asset| initial.get(asset)),
        None,
        None,
    )?;
    let (fresh, _, _) =
        super::snapshot::scan_committed(&workspace, &state, &config, &packages, None, None, None)?;
    assert_eq!(post[known].digest, digest_bytes(b"before"));
    assert_eq!(fresh[known].digest, digest_bytes(b"after"));
    for asset in [member, new] {
        assert_eq!(post[asset].digest, digest_bytes(b"after"));
    }
    // A vanished glob member is still a tracked read. Preserve the old
    // file evidence for the next edit, but exclude it from the new glob.
    assert_eq!(post[removed], initial[removed]);
    assert!(!fresh[removed].exists);
    assert_eq!(post[&glob_asset_key(&glob)], fresh[&glob_asset_key(&glob)]);
    Ok(())
}

#[test]
fn commit_snapshot_matches_full_scan_with_build_start_source_evidence() -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::transaction::{PendingOutput, PendingTransaction, SourceEdit};
    use crate::protocol::GlobRead;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let sources = serde_json::from_value(serde_json::json!({
        "app": {"targets": [{"include": ["lib/**"], "exclude": []}]}
    }))?;
    workspace.configure_sources(Some(&Arc::new(sources)));
    let source = "app|lib/source.txt";
    let member = "app|lib/glob.txt";
    let edit = "app|lib/edit.dart";
    let write = "app|lib/output.dart";
    let primary = "app|lib/primary.dart";
    let delete = "app|lib/obsolete.dart";
    let cached = "app|lib/cache.out";
    let new_source = "app|lib/new.txt";
    let builder = configured_builder("producer", "app:default", 0, 0);
    let mut cache_builder = configured_builder("cache_producer", "app:default", 1, 0);
    Arc::make_mut(&mut cache_builder.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[builder.clone(), cache_builder.clone()]);
    let packages = BTreeSet::from(["app".to_owned()]);
    let glob = GlobRead {
        package: "app".into(),
        pattern: "lib/glob*.txt".into(),
    };

    for asset in [source, member, edit, write, delete, primary] {
        fs::write(workspace.path_for_asset(asset)?, b"before")?;
    }
    let initial = crate::snapshot::scan_packages(&workspace, &packages)?;
    // A source edit made during the build stays dirty next time. Its glob
    // still uses post-commit bytes. New source files must still be discovered.
    for asset in [source, member, new_source] {
        fs::write(workspace.path_for_asset(asset)?, b"during build")?;
    }
    // An earlier cutoff build adopted edges that closed a cycle. Neither
    // output is walked again when one is removed and the other replaced.
    let mut state = GraphState {
        assets: initial.clone(),
        resolver_dep_graph: BTreeMap::from([
            (delete.into(), vec![write.into()]),
            (write.into(), vec![delete.into()]),
            (edit.into(), vec![delete.into()]),
        ]),
        ..GraphState::default()
    };
    assert!(state.has_resolver_cycle());
    let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
    transaction.merge_dep_graph(
        &mut state,
        BTreeMap::from([(edit.into(), vec![write.into()])]),
    );
    for (definition, asset) in [
        (&builder.definition, write),
        (&cache_builder.definition, cached),
    ] {
        transaction.pending_actions.insert(
            definition.id.clone(),
            ActionState {
                builder: definition.id.clone(),
                input: source.into(),
                outputs: vec![asset.into()],
                glob_reads: vec![glob.clone()],
                ..ActionState::default()
            },
        );
        transaction.pending_outputs.insert(
            asset.into(),
            PendingOutput::new(definition.clone(), b"generated".as_slice().into()),
        );
    }
    transaction
        .pending_deletions
        .push((builder.definition.build_to, delete.into()));
    // A post-process action deletes a tracked source, not a generated output.
    transaction.pending_actions.insert(
        "post-process".into(),
        ActionState {
            input: primary.into(),
            ..ActionState::default()
        },
    );
    transaction.merge_dep_graph(
        &mut state,
        BTreeMap::from([(primary.into(), vec![source.into()])]),
    );
    transaction
        .pending_deletions
        .push((BuildTo::Source, primary.into()));
    transaction.source_edits.insert(
        edit.into(),
        SourceEdit {
            original: b"before".as_slice().into(),
            updated: b"published source edit".as_slice().into(),
        },
    );
    let generated = BTreeSet::from([write.into(), delete.into(), cached.into()]);
    let state_path = super::graph_path(&workspace);
    commit(
        &mut state,
        CommitInputs {
            only_check: false,
            keep_modified_outputs: false,
            explicit_keep_modified_outputs: false,
            workspace: &workspace,
            state_path: &state_path,
            build_config: &config,
            config_digest: "test-config".into(),
            scanned_packages: &packages,
            expected_outputs: BTreeSet::from([write.into(), cached.into()]),
            source_snapshot_evidence: Some((&initial, &generated)),
            filtered_snapshot_evidence: None,
            scan_policy: None,
            transaction,
        },
    )?;

    workspace.clear_asset_caches()?;
    let (mut recomputed, _, _) =
        super::snapshot::scan_committed(&workspace, &state, &config, &packages, None, None, None)?;
    assert_ne!(recomputed[source], initial[source]);
    assert_ne!(recomputed[member], initial[member]);
    assert_ne!(recomputed[edit], initial[edit]);
    assert!(recomputed[new_source].exists);
    assert!(recomputed[cached].exists);
    assert!(!recomputed.contains_key(delete));
    assert!(!recomputed[primary].exists);
    assert!(!state.resolver_dep_graph.contains_key(primary));
    assert!(!state.has_resolver_cycle());
    assert!(!state.resolver_dep_graph.contains_key(delete));
    assert!(!state.resolver_dep_graph.contains_key(write));
    assert_eq!(state.resolver_dep_graph[edit], [write]);
    for asset in [source, member, primary] {
        recomputed.insert(asset.into(), initial[asset].clone());
    }
    assert_eq!(state.assets, recomputed);
    assert_eq!(super::recovery::recover_and_load(&state_path)?, state);
    Ok(())
}

fn commit_reused_dynamic_output(previous_bytes: &[u8]) -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::transaction::PendingTransaction;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let mut builder = configured_builder("post_process", "app:default", 0, 0);
    Arc::make_mut(&mut builder.definition).kind = BuilderKind::PostProcess;
    let old_spec = build_spec(&builder, "app|lib/old.txt", &[]);
    let new_spec = build_spec(&builder, "app|lib/new.txt", &[]);
    let output = "app|lib/shared.out".to_owned();
    let obsolete_output = "app|lib/obsolete.out".to_owned();
    let new_bytes = b"replacement output".to_vec();
    fs::write(temporary.0.join("lib/shared.out"), previous_bytes)?;
    fs::write(temporary.0.join("lib/obsolete.out"), b"no longer needed")?;
    fs::write(temporary.0.join("lib/new.txt"), b"new input")?;
    let old_action = ActionState {
        builder: builder.definition.id.clone(),
        input: old_spec.input.clone(),
        outputs: vec![output.clone(), obsolete_output.clone()],
        status: "success".to_owned(),
        ..ActionState::default()
    };
    let new_action = ActionState {
        builder: builder.definition.id.clone(),
        input: new_spec.input.clone(),
        outputs: vec![output.clone()],
        output_digests: BTreeMap::from([(output.clone(), crate::digest::digest_bytes(&new_bytes))]),
        status: "success".to_owned(),
        ..ActionState::default()
    };
    let mut state = GraphState {
        actions: BTreeMap::from([(old_spec.action_key(), old_action.clone())]),
        ..GraphState::default()
    };
    let build_config = RustBuildConfig {
        asset_sources: None,
        builders: vec![builder.clone()],
        worker_entrypoint: None,
        manifest_signature: None,
        trigger_digest: None,
        definitions: BTreeMap::from([(builder.definition.id.clone(), builder.definition.clone())]),
    };
    let mut transaction =
        PendingTransaction::new(&[], &state, vec![(old_spec.action_key(), old_action)]);
    transaction.pending_outputs.insert(
        output.clone(),
        super::transaction::PendingOutput::new(
            builder.definition.clone(),
            new_bytes.clone().into(),
        ),
    );
    transaction
        .pending_actions
        .insert(new_spec.action_key(), new_action.clone());
    let state_path = temporary.0.join(".dart_tool/graph-v3.bin");
    let scanned_packages = BTreeSet::from(["app".to_owned()]);

    commit(
        &mut state,
        CommitInputs {
            only_check: false,
            keep_modified_outputs: false,
            explicit_keep_modified_outputs: false,
            workspace: &workspace,
            state_path: &state_path,
            build_config: &build_config,
            config_digest: "test-config".to_owned(),
            scanned_packages: &scanned_packages,
            // Post-process outputs are dynamic, so the plan cannot protect
            // the reused asset through expected_outputs.
            expected_outputs: BTreeSet::new(),
            source_snapshot_evidence: None,
            filtered_snapshot_evidence: None,
            scan_policy: None,
            transaction,
        },
    )?;

    assert_eq!(fs::read(temporary.0.join("lib/shared.out"))?, new_bytes);
    assert!(!temporary.0.join("lib/obsolete.out").exists());
    assert!(!state.assets.contains_key(&obsolete_output));
    assert!(!state.actions.contains_key(&old_spec.action_key()));
    assert_eq!(state.actions.get(&new_spec.action_key()), Some(&new_action));
    assert_eq!(super::recovery::recover_and_load(&state_path)?, state);
    Ok(())
}

#[test]
fn equal_output_commit_updates_dependencies_without_backups() -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::results::record_build_result;
    use super::transaction::PendingTransaction;
    use crate::protocol::BuildResult;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let builder = configured_builder("producer", "app:default", 0, 0);
    let asset = "app|lib/input.out";
    let spec = build_spec(&builder, "app|lib/input.txt", &[asset]);
    fs::write(temporary.0.join("lib/input.txt"), b"changed input")?;
    fs::write(temporary.0.join("lib/input.out"), b"same")?;
    fs::write(temporary.0.join("lib/new-dependency.txt"), b"dependency")?;
    let config = dirty_test_config(&[builder]);
    let mut state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "config".into(),
        actions: BTreeMap::from([(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: vec![asset.into()],
                output_digests: BTreeMap::from([(
                    asset.into(),
                    crate::digest::digest_bytes(b"same"),
                )]),
                status: "success".into(),
                ..ActionState::default()
            },
        )]),
        ..GraphState::default()
    };
    let state_path = super::graph_path(&workspace);
    state.save(&state_path)?;
    let mut transaction = PendingTransaction::new(&[], &state, Vec::new());
    let result: BuildResult = serde_json::from_value(serde_json::json!({
        "type": "build_result", "id": 1, "status": "success", "resolver_used": false,
        "reads": ["app|lib/new-dependency.txt"],
        "outputs": [{"asset": asset, "bytes": b"same"}],
    }))?;
    record_build_result(&workspace, &state, &spec, result, None, &mut transaction)?;
    let expected = transaction.pending_actions[&spec.action_key()].clone();
    // With no output mutations, prepare must not even create an undo directory.
    // Also reject accidental output publication before the graph is saved.
    super::commit::COMMIT_BOUNDARY.with(|hook| {
        *hook.borrow_mut() = Some(|name| {
            assert_ne!(name, "output_temporary_created");
            Ok(())
        })
    });
    let result = commit(
        &mut state,
        CommitInputs {
            only_check: false,
            keep_modified_outputs: false,
            explicit_keep_modified_outputs: false,
            workspace: &workspace,
            state_path: &state_path,
            build_config: &config,
            config_digest: "config".into(),
            scanned_packages: &BTreeSet::from(["app".into()]),
            expected_outputs: BTreeSet::from([asset.into()]),
            source_snapshot_evidence: None,
            filtered_snapshot_evidence: None,
            scan_policy: None,
            transaction,
        },
    );
    super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
    result?;
    assert!(!state_path.with_extension("commit-undo").exists());
    assert_eq!(fs::read(temporary.0.join("lib/input.out"))?, b"same");
    let saved = super::recovery::recover_and_load(&state_path)?;
    assert_eq!(saved.actions[&spec.action_key()], expected);
    assert_eq!(
        saved.actions[&spec.action_key()].reads,
        ["app|lib/new-dependency.txt"]
    );
    Ok(())
}

#[test]
fn output_registration_shares_buffers_and_releases_aborted_transaction() -> io::Result<()> {
    use super::results::record_build_result;
    use super::transaction::PendingTransaction;
    use crate::protocol::BuildResult;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let builder = configured_builder("producer", "app:default", 0, 0);
    let asset = "app|lib/input.out";
    let spec = build_spec(&builder, "app|lib/input.txt", &[asset]);
    fs::write(temporary.0.join("lib/input.txt"), b"input")?;
    fs::write(temporary.0.join("lib/input.out"), b"committed")?;
    let state = GraphState::default();
    // Also cover an empty output and the pre-existing overlay reference held
    // by a demand-built optional result before ordinary result registration.
    for bytes in [vec![], vec![0, 255, 1, 128]] {
        for optional in [false, true] {
            let result: BuildResult = serde_json::from_value(serde_json::json!({
                "type": "build_result", "id": 1, "status": "success",
                "outputs": [{"asset": asset, "bytes": bytes}],
                "resolver_used": false,
            }))?;
            let weak = Arc::downgrade(&result.outputs[0].bytes);
            let mut pending = PendingTransaction::new(&[], &state, Vec::new());
            if optional {
                pending
                    .overlay
                    .insert(asset.into(), Arc::clone(&result.outputs[0].bytes));
            }
            record_build_result(&workspace, &state, &spec, result, None, &mut pending)?;
            let overlay = &pending.overlay[asset];
            let commit_bytes = &pending.pending_outputs[asset].bytes;
            assert!(Arc::ptr_eq(overlay, commit_bytes));
            assert_eq!(Arc::strong_count(overlay), 2);
            assert_eq!(overlay.as_ref(), bytes);
            assert_eq!(fs::read(temporary.0.join("lib/input.out"))?, b"committed");
            // A later action failure aborts the pending transaction. Removing
            // visibility must leave the bytes available for commit until then.
            pending.overlay.remove(asset);
            assert_eq!(pending.pending_outputs[asset].bytes.as_ref(), bytes);
            drop(pending);
            assert!(weak.upgrade().is_none());
            assert_eq!(fs::read(temporary.0.join("lib/input.out"))?, b"committed");
        }
    }
    Ok(())
}

#[test]
fn workspace_delete_notifications_seed_previous_dirty_and_removed_outputs() {
    use super::transaction::PendingTransaction;

    let builder = configured_builder("producer", "app:default", 0, 0);
    let dirty = build_spec(&builder, "app|lib/dirty.dart", &[]);
    let removed = build_spec(&builder, "app|lib/removed.dart", &[]);
    let dirty_output = "app|lib/dirty.g.dart";
    let removed_output = "app|lib/removed.g.dart";
    let state = GraphState {
        actions: BTreeMap::from([(
            dirty.action_key(),
            ActionState {
                outputs: vec![dirty_output.into()],
                ..ActionState::default()
            },
        )]),
        ..GraphState::default()
    };
    let pending = PendingTransaction::new(
        &[dirty],
        &state,
        vec![(
            removed.action_key(),
            ActionState {
                outputs: vec![removed_output.into()],
                ..ActionState::default()
            },
        )],
    );
    let expected = BTreeSet::from([dirty_output.into(), removed_output.into()]);
    assert_eq!(pending.deleted_overlay, expected);
    assert_eq!(pending.deleted_notify, expected);
}

#[test]
fn workspace_delete_notifications_keep_prior_or_existing_outputs() -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::part_directive::empty_build_result;
    use super::results::{record_build_result, record_missing_primary_input};
    use super::transaction::PendingTransaction;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let previous = "app|lib/previous.g.dart";
    let on_disk = "app|lib/on_disk.g.dart";
    let never_produced = "app|lib/never_produced.g.dart";
    let outputs = [previous, on_disk, never_produced];
    for build_to in [BuildTo::Source, BuildTo::Cache] {
        let mut builder = configured_builder("producer", "app:default", 0, 0);
        Arc::make_mut(&mut builder.definition).build_to = build_to;
        let spec = build_spec(&builder, "app|lib/input.dart", &outputs);
        let config = dirty_test_config(&[builder]);
        let state_path = super::graph_path(&workspace);
        let disk_path = match build_to {
            BuildTo::Source => workspace.path_for_asset(on_disk)?,
            BuildTo::Cache => workspace.cache_path_for_asset(on_disk)?,
        };
        for missing_primary in [false, true] {
            fs::create_dir_all(disk_path.parent().unwrap())?;
            fs::write(&disk_path, b"untracked output")?;
            let mut state = GraphState {
                config_digest: "config".into(),
                actions: BTreeMap::from([(
                    spec.action_key(),
                    ActionState {
                        outputs: vec![previous.into()],
                        ..ActionState::default()
                    },
                )]),
                ..GraphState::default()
            };
            // Start without a seed to exercise each result's own notification logic.
            let mut pending = PendingTransaction::new(&[], &state, Vec::new());
            if missing_primary {
                record_missing_primary_input(&workspace, &state, &spec, None, &mut pending)?;
            } else {
                record_build_result(
                    &workspace,
                    &state,
                    &spec,
                    empty_build_result(&spec),
                    None,
                    &mut pending,
                )?;
            }
            assert_eq!(pending.deleted_overlay, outputs.map(str::to_owned).into());
            assert_eq!(
                pending.deleted_notify,
                BTreeSet::from([previous.into(), on_disk.into()])
            );
            assert!(disk_path.is_file());
            commit(
                &mut state,
                CommitInputs {
                    only_check: false,
                    keep_modified_outputs: false,
                    explicit_keep_modified_outputs: false,
                    workspace: &workspace,
                    state_path: &state_path,
                    build_config: &config,
                    config_digest: "config".into(),
                    scanned_packages: &BTreeSet::from(["app".into()]),
                    expected_outputs: outputs.map(str::to_owned).into(),
                    source_snapshot_evidence: None,
                    filtered_snapshot_evidence: None,
                    scan_policy: None,
                    transaction: pending,
                },
            )?;
            assert!(!disk_path.exists());
        }
    }
    Ok(())
}

#[test]
fn workspace_delete_notifications_keep_generated_and_explicitly_deleted_assets() -> io::Result<()> {
    use super::part_directive::empty_build_result;
    use super::results::record_build_result;
    use super::transaction::PendingTransaction;
    use crate::protocol::BuildOutput;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let builder = configured_builder("producer", "app:default", 0, 0);
    let generated = "app|lib/generated.dart";
    let on_disk = "app|lib/on_disk.dart";
    let spec = build_spec(&builder, "app|lib/input.dart", &[generated]);
    let mut cleanup = configured_builder("cleanup", "app:default", 0, 1);
    Arc::make_mut(&mut cleanup.definition).kind = BuilderKind::PostProcess;
    fs::write(workspace.path_for_asset(on_disk)?, b"disk contents")?;
    let state = GraphState::default();

    for replace in [false, true] {
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let mut result = empty_build_result(&spec);
        result.outputs.push(BuildOutput {
            asset: generated.into(),
            bytes: Arc::from(&b"generated contents"[..]),
        });
        record_build_result(&workspace, &state, &spec, result, None, &mut pending)?;
        // The producer already holds the bytes before any baseline sees them.
        assert_eq!(pending.deleted_notify, BTreeSet::from([generated.into()]));
        assert!(!pending.deleted_overlay.contains(generated));
        if replace {
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut pending,
            )?;
        } else {
            for primary in [generated, on_disk] {
                let cleanup_spec = build_spec(&cleanup, primary, &[]);
                let mut result = empty_build_result(&cleanup_spec);
                result.deleted.push(primary.into());
                record_build_result(
                    &workspace,
                    &state,
                    &cleanup_spec,
                    result,
                    None,
                    &mut pending,
                )?;
                assert!(pending.deleted_notify.contains(primary));
                assert!(pending.deleted_overlay.contains(primary));
            }
        }
        assert!(!pending.overlay.contains_key(generated));
        assert!(pending.deleted_overlay.contains(generated));
        assert!(pending.deleted_notify.contains(generated));
    }
    Ok(())
}

#[test]
fn virtual_primary_outputs_cannot_enter_a_normal_or_post_process_transaction() -> io::Result<()> {
    use super::results::record_build_result;
    use super::transaction::PendingTransaction;
    use crate::protocol::BuildResult;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    fs::write(temporary.0.join("lib/committed.txt"), b"committed")?;
    let state = GraphState::default();
    for kind in [BuilderKind::Normal, BuilderKind::PostProcess] {
        let mut builder = configured_builder("producer", "app:default", 0, 0);
        Arc::make_mut(&mut builder.definition).kind = kind;
        for path in crate::placeholders::PATHS {
            let asset = format!("app|{path}");
            // Post-process outputs are dynamic; normal outputs must also be
            // checked defensively if a result bypasses plan-time validation.
            let outputs = if kind == BuilderKind::Normal {
                vec![asset.as_str()]
            } else {
                vec![]
            };
            let spec = build_spec(&builder, "app|lib/input.txt", &outputs);
            let result: BuildResult = serde_json::from_value(serde_json::json!({
                "type": "build_result", "id": 1, "status": "success",
                "outputs": [{"asset": asset, "bytes": [1, 2]}],
                "resolver_used": false,
            }))?;
            let mut pending = PendingTransaction::new(&[], &state, Vec::new());
            let error = record_build_result(&workspace, &state, &spec, result, None, &mut pending)
                .expect_err("virtual ID must not become a materialized output");
            assert!(error.to_string().contains("Unsupported runtime output"));
            assert!(pending.pending_outputs.is_empty());
            assert!(pending.overlay.is_empty());
            assert!(!temporary.0.join(path).exists());
            assert_eq!(
                fs::read(temporary.0.join("lib/committed.txt"))?,
                b"committed"
            );
        }
    }
    Ok(())
}

#[test]
fn record_build_result_validation_boundaries() -> io::Result<()> {
    use super::results::record_build_result;
    use super::transaction::PendingTransaction;
    use crate::protocol::{BuildOutput, BuildResult, SharedPart};

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let state = GraphState::default();

    let normal_builder = configured_builder("app:normal", "app:default", 0, 0);
    let normal_spec = build_spec(&normal_builder, "app|lib/input.txt", &["app|lib/input.out"]);

    // Invalid status without worker error uses the default message.
    {
        let mut result = BuildResult::empty(&normal_spec);
        result.status = "failed".to_owned();
        result.error = None;
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error =
            record_build_result(&workspace, &state, &normal_spec, result, None, &mut pending)
                .expect_err("invalid status without error must fail");
        assert_eq!(error.to_string(), "Builder failed");
    }

    // Invalid status with worker error surfaces the worker error verbatim.
    {
        let mut result = BuildResult::empty(&normal_spec);
        result.status = "failed".to_owned();
        result.error = Some("worker exploded".to_owned());
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error =
            record_build_result(&workspace, &state, &normal_spec, result, None, &mut pending)
                .expect_err("invalid status with error must fail");
        assert_eq!(error.to_string(), "worker exploded");
    }

    // `not_triggered` is rejected for PostProcess builders.
    {
        let mut post_builder = configured_builder("app:post", "app:default", 0, 0);
        Arc::make_mut(&mut post_builder.definition).kind = BuilderKind::PostProcess;
        let post_spec = build_spec(&post_builder, "app|lib/input.txt", &[]);
        let mut result = BuildResult::empty(&post_spec);
        result.status = "not_triggered".to_owned();
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error = record_build_result(&workspace, &state, &post_spec, result, None, &mut pending)
            .expect_err("post-process not_triggered must fail");
        assert_eq!(
            error.to_string(),
            "trigger skip is only supported for normal builders: app:post"
        );
    }

    // Non-empty `deleted` is rejected for Normal builders.
    {
        let mut result = BuildResult::empty(&normal_spec);
        result.deleted = vec!["app|lib/a.txt".to_owned(), "app|lib/b.txt".to_owned()];
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error =
            record_build_result(&workspace, &state, &normal_spec, result, None, &mut pending)
                .expect_err("normal builder deletions must fail");
        assert_eq!(
            error.to_string(),
            "deletePrimaryInput is only supported for post-process builders: app|lib/a.txt, app|lib/b.txt"
        );
    }

    // Undeclared Normal output is rejected with exact wording.
    {
        let mut result = BuildResult::empty(&normal_spec);
        result.outputs = vec![BuildOutput {
            asset: "app|lib/other.out".to_owned(),
            bytes: Arc::from(&b"unexpected"[..]),
        }];
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error =
            record_build_result(&workspace, &state, &normal_spec, result, None, &mut pending)
                .expect_err("undeclared normal output must fail");
        assert_eq!(
            error.to_string(),
            "unexpected output from app:normal: app|lib/other.out"
        );
        assert!(pending.overlay.is_empty());
        assert!(pending.pending_outputs.is_empty());
    }

    // Shared-part metadata missing when `adds_to_library` succeeds.
    {
        let mut lib_builder = configured_builder("app:shared", "app:default", 0, 0);
        Arc::make_mut(&mut lib_builder.definition).adds_to_library = true;
        let lib_spec = build_spec(
            &lib_builder,
            "app|lib/input.dart",
            &["app|lib/input.g.dart"],
        );
        let result = BuildResult::empty(&lib_spec);
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error = record_build_result(&workspace, &state, &lib_spec, result, None, &mut pending)
            .expect_err("missing shared-part metadata must fail");
        assert_eq!(
            error.to_string(),
            "shared-part contribution metadata is missing"
        );

        // `not_triggered` without `shared_part` is accepted even when `adds_to_library` is true.
        let not_triggered = BuildResult::not_triggered(&lib_spec);
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        record_build_result(
            &workspace,
            &state,
            &lib_spec,
            not_triggered,
            None,
            &mut pending,
        )?;
    }

    // Unexpected shared-part metadata when `adds_to_library` is false (checked before status).
    {
        let mut result = BuildResult::empty(&normal_spec);
        result.status = "failed".to_owned();
        result.shared_part = Some(SharedPart {
            header: String::new(),
            imports: String::new(),
            source: "// part".to_owned(),
            original: String::new(),
            with_part: None,
            without_part: None,
        });
        let mut pending = PendingTransaction::new(&[], &state, Vec::new());
        let error =
            record_build_result(&workspace, &state, &normal_spec, result, None, &mut pending)
                .expect_err("unexpected shared-part metadata must fail");
        assert_eq!(error.to_string(), "unexpected shared-part contribution");
    }

    Ok(())
}

fn dirty_test_config(builders: &[ConfiguredBuilder]) -> RustBuildConfig {
    RustBuildConfig {
        asset_sources: None,
        builders: builders.to_vec(),
        worker_entrypoint: None,
        manifest_signature: None,
        trigger_digest: None,
        definitions: builders
            .iter()
            .map(|builder| (builder.definition.id.clone(), builder.definition.clone()))
            .collect(),
    }
}

#[test]
fn removing_target_with_shared_builder_invalidates_glob_consumer() -> io::Result<()> {
    use super::dirty::analyze;
    use super::planning::PlannedActions;
    use crate::digest::digest_bytes;
    use crate::metrics::FilesystemMetrics;
    use crate::protocol::GlobRead;
    use crate::snapshot::{AssetSnapshot, glob_asset_key};
    use crate::visibility::AssetVisibility;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    // The shared factory phase differs from both configured phases. Target B
    // is after the consumer, so it cannot substitute for removed target A.
    let mut first = configured_builder("producer", "app:first", 0, 4);
    Arc::make_mut(&mut first.definition).phase = 0;
    let mut second = first.clone();
    second.target = "app:second".into();
    second.target_order = 1;
    second.phase = 9;
    let consumer = configured_builder("aggregate", "app:consumer", 2, 6);
    let old_config = dirty_test_config(&[first.clone(), second.clone(), consumer.clone()]);
    let new_config = dirty_test_config(&[second.clone(), consumer.clone()]);
    let old_digest = crate::builder::config_digest(&workspace, &old_config)?;
    let new_digest = crate::builder::config_digest(&workspace, &new_config)?;
    assert_ne!(
        old_digest, new_digest,
        "target membership gates graph reuse"
    );
    assert!(new_config.definition("producer").is_some());

    let first = build_spec(&first, "app|lib/a.seed", &["app|lib/a.stage"]);
    let second = build_spec(&second, "app|lib/b.seed", &["app|lib/b.stage"]);
    let consumer = build_spec(&consumer, "app|lib/index.seed", &["app|lib/index.out"]);
    let glob = GlobRead {
        package: "app".into(),
        pattern: "lib/*.stage".into(),
    };
    let mut snapshot = BTreeMap::new();
    for path in [
        "a.seed",
        "b.seed",
        "index.seed",
        "a.stage",
        "b.stage",
        "index.out",
    ] {
        fs::write(temporary.0.join("lib").join(path), b"unchanged")?;
        snapshot.insert(
            format!("app|lib/{path}"),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: digest_bytes(b"unchanged"),
                size: 9,
            },
        );
    }
    // The old output is still on disk and glob membership remains unchanged
    // until commit. Content and snapshot checks alone cannot dirty the reader.
    snapshot.insert(
        glob_asset_key(&glob),
        AssetSnapshot {
            stamp: None,
            exists: true,
            digest: digest_bytes(b"lib/a.stage"),
            size: 1,
        },
    );
    let state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: old_digest.clone(),
        assets: snapshot.clone(),
        actions: [&first, &second, &consumer]
            .into_iter()
            .map(|spec| {
                (
                    spec.action_key(),
                    ActionState {
                        builder: spec.instance.builder.id.clone(),
                        input: spec.input.clone(),
                        glob_reads: if spec.action_key() == consumer.action_key() {
                            vec![glob.clone()]
                        } else {
                            vec![]
                        },
                        outputs: spec.outputs.clone(),
                        output_digests: spec
                            .outputs
                            .iter()
                            .map(|asset| (asset.clone(), digest_bytes(b"unchanged")))
                            .collect(),
                        status: "success".into(),
                        ..ActionState::default()
                    },
                )
            })
            .collect(),
        ..GraphState::default()
    };
    let specs = vec![first.clone(), second.clone(), consumer.clone()];
    let mut plan = PlannedActions {
        shared_libraries: Default::default(),
        expected_outputs: specs
            .iter()
            .flat_map(|spec| spec.outputs.iter().cloned())
            .collect(),
        specs,
        generated_output_locations: BTreeMap::new(),
        visibility: AssetVisibility::default(),
    };
    let check = |config: &RustBuildConfig,
                 digest: &str,
                 snapshot: &BTreeMap<String, AssetSnapshot>,
                 plan: &PlannedActions| {
        analyze(
            &workspace,
            &state,
            config,
            digest,
            snapshot,
            plan,
            &BTreeSet::new(),
            &mut FilesystemMetrics::default(),
            None,
            &state.dirty_context(snapshot),
            None,
        )
    };
    assert!(
        check(&old_config, &old_digest, &snapshot, &plan)?
            .dirty
            .is_empty()
    );
    plan.specs.remove(0);
    plan.expected_outputs = plan
        .specs
        .iter()
        .flat_map(|spec| spec.outputs.iter().cloned())
        .collect();
    let changed = check(&new_config, &new_digest, &snapshot, &plan)?;
    assert_eq!(
        changed
            .dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([second.action_key(), consumer.action_key()])
    );
    assert_eq!(changed.deleted_actions.len(), 1);
    assert_eq!(changed.deleted_actions[0].0, first.action_key());

    // A source deletion within the same configuration still uses target A's
    // original configured phase, even with the shared factory on target B.
    fs::remove_file(temporary.0.join("lib/a.seed"))?;
    snapshot.remove("app|lib/a.seed");
    let removed_input = check(&old_config, &old_digest, &snapshot, &plan)?;
    assert_eq!(
        removed_input
            .dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<Vec<_>>(),
        vec![consumer.action_key()]
    );
    assert!(temporary.0.join("lib/a.stage").exists());
    Ok(())
}

#[test]
fn dirty_outputs_read_each_physical_path_once_per_pass() -> io::Result<()> {
    use super::dirty::collect_output_digests;
    use crate::plan::{output_digest, output_path};
    use std::sync::Mutex;

    let temporary = TemporaryWorkspace::new()?;
    fs::write(
        temporary.0.join(".dart_tool/package_config.json"),
        format!(
            r#"{{"configVersion":2,"packages":[{{"name":"app","rootUri":"../"}},{{"name":"alias","rootUri":"{}"}}]}}"#,
            temporary.0.display()
        ),
    )?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 0, 1);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[source.clone(), cache.clone()]);
    let shared = "app|lib/shared.out";
    let missing = "app|lib/missing.out";
    let recorded_only = "app|lib/optional.out";
    let declared_only = "app|lib/new.out";
    let source_path = output_path(&workspace, &source.definition, shared)?;
    let cache_path = output_path(&workspace, &cache.definition, shared)?;
    fs::write(&source_path, b"source bytes")?;
    fs::create_dir_all(cache_path.parent().unwrap())?;
    fs::write(&cache_path, b"cache bytes")?;
    fs::write(
        temporary.0.join("lib/optional.out"),
        b"dynamic optional bytes",
    )?;
    fs::write(temporary.0.join("lib/new.out"), b"new bytes")?;
    let state = GraphState {
        actions: BTreeMap::from([
            (
                "a".to_owned(),
                ActionState {
                    builder: source.definition.id.clone(),
                    outputs: vec![shared.into(), missing.into(), recorded_only.into()],
                    ..ActionState::default()
                },
            ),
            (
                "b".to_owned(),
                ActionState {
                    builder: cache.definition.id.clone(),
                    outputs: vec![shared.into()],
                    ..ActionState::default()
                },
            ),
            // Unknown builders were ignored by the previous recorded-output scan.
            (
                "c".to_owned(),
                ActionState {
                    builder: "unknown".into(),
                    outputs: vec!["invalid asset".into()],
                    ..ActionState::default()
                },
            ),
        ]),
        ..GraphState::default()
    };
    let specs = vec![
        build_spec(&source, "app|lib/input", &[shared, missing, declared_only]),
        build_spec(&cache, "app|lib/input", &[shared]),
        build_spec(&source, "app|lib/other", &[shared, missing]),
        // Different logical IDs resolving to the same package file also share a read.
        build_spec(&source, "alias|lib/input", &["alias|lib/shared.out"]),
    ];
    let reads = Mutex::new(BTreeMap::<PathBuf, usize>::new());
    let collect = || {
        collect_output_digests(&workspace, &state, &config, &specs, |path| {
            *reads.lock().unwrap().entry(path.to_owned()).or_default() += 1;
            output_digest(path)
        })
    };
    let (recorded, declared) = collect()?;
    assert_eq!(reads.lock().unwrap().len(), 5);
    assert!(reads.lock().unwrap().values().all(|count| *count == 1));
    assert_eq!(
        recorded[0],
        (shared, Some(crate::digest::digest_bytes(b"source bytes")))
    );
    assert_eq!(recorded[1], (missing, None));
    assert_eq!(recorded[2].0, recorded_only);
    assert_eq!(
        recorded[3],
        (shared, Some(crate::digest::digest_bytes(b"cache bytes")))
    );
    assert_eq!(declared[0][0], recorded[0]);
    assert_eq!(declared[0][1], recorded[1]);
    assert_eq!(declared[0][2].0, declared_only);
    assert_eq!(declared[1][0], recorded[3]);
    assert_eq!(declared[2], declared[0][..2]);
    assert_eq!(declared[3][0].0, "alias|lib/shared.out");
    assert_eq!(declared[3][0].1, declared[0][0].1);

    // No result (including a cached miss) survives the next dirty analysis.
    reads.lock().unwrap().clear();
    fs::write(&source_path, b"edited bytes")?;
    fs::remove_file(&cache_path)?;
    fs::write(temporary.0.join("lib/missing.out"), b"now present")?;
    let (recorded, declared) = collect()?;
    assert!(reads.lock().unwrap().values().all(|count| *count == 1));
    assert_eq!(
        declared[0][0].1,
        Some(crate::digest::digest_bytes(b"edited bytes"))
    );
    assert_eq!(
        declared[0][1].1,
        Some(crate::digest::digest_bytes(b"now present"))
    );
    assert_eq!(recorded[3].1, None);
    assert_eq!(declared[1][0].1, None);
    // A fresh graph must still deduplicate aliases and overlapping declarations.
    let empty_state = GraphState::default();
    reads.lock().unwrap().clear();
    let (recorded, declared) =
        collect_output_digests(&workspace, &empty_state, &config, &specs, |path| {
            *reads.lock().unwrap().entry(path.to_owned()).or_default() += 1;
            output_digest(path)
        })?;
    assert!(recorded.is_empty());
    assert_eq!(reads.lock().unwrap().len(), 4);
    assert!(reads.lock().unwrap().values().all(|count| *count == 1));
    assert_eq!(declared[3][0].1, declared[0][0].1);
    reads.lock().unwrap().clear();
    let existing = super::dirty::check_unrecorded_outputs(&workspace, &specs, |path| {
        *reads.lock().unwrap().entry(path.to_owned()).or_default() += 1;
        output_digest(path)
    })?;
    assert_eq!(reads.lock().unwrap().len(), 4);
    assert!(reads.lock().unwrap().values().all(|count| *count == 1));
    assert!(existing.contains(BuildTo::Source, shared));
    assert!(existing.contains(BuildTo::Source, "alias|lib/shared.out"));
    assert!(existing.contains(BuildTo::Source, missing));
    assert!(existing.contains(BuildTo::Source, declared_only));
    assert!(!existing.contains(BuildTo::Cache, shared));
    assert!(!existing.contains(BuildTo::Source, recorded_only));
    let (recorded, declared) =
        collect_output_digests(&workspace, &state, &config, &[], output_digest)?;
    assert_eq!(recorded.len(), 4);
    assert!(declared.is_empty());
    let empty = collect_output_digests(&workspace, &empty_state, &config, &[], |_| {
        panic!("empty output set must not read")
    })?;
    assert!(empty.0.is_empty() && empty.1.is_empty());
    Ok(())
}

#[test]
fn dirty_outputs_propagate_non_not_found_errors() -> io::Result<()> {
    use super::dirty::collect_output_digests;
    use crate::plan::output_digest;
    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let builder = configured_builder("source", "app:default", 0, 0);
    let config = dirty_test_config(std::slice::from_ref(&builder));
    let specs = vec![build_spec(
        &builder,
        "app|lib/input",
        &["app|lib/directory"],
    )];
    fs::create_dir(temporary.0.join("lib/directory"))?;
    let error = collect_output_digests(
        &workspace,
        &GraphState::default(),
        &config,
        &specs,
        output_digest,
    )
    .unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::NotFound);
    let error =
        super::dirty::check_unrecorded_outputs(&workspace, &specs, output_digest).unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::NotFound);
    // Also exercise a deterministic permission error independent of runner UID.
    let error = collect_output_digests(&workspace, &GraphState::default(), &config, &specs, |_| {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    Ok(())
}

#[test]
fn dirty_analyze_existing_outputs_clean_and_incremental() -> io::Result<()> {
    use super::dirty::analyze;
    use super::planning::PlannedActions;
    use crate::digest::digest_bytes;
    use crate::metrics::FilesystemMetrics;
    use crate::plan::output_path;
    use crate::visibility::AssetVisibility;

    let temporary = TemporaryWorkspace::new()?;
    fs::write(
        temporary.0.join(".dart_tool/package_config.json"),
        format!(
            r#"{{"configVersion":2,"packages":[{{"name":"app","rootUri":"../"}},{{"name":"alias","rootUri":"{}"}}]}}"#,
            temporary.0.display()
        ),
    )?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 0, 1);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let config = dirty_test_config(&[source.clone(), cache.clone()]);

    let src_present = "app|lib/src_present.g.dart";
    let src_absent = "app|lib/src_absent.g.dart";
    let cache_present = "app|lib/cache_present.g.dart";
    let cache_absent = "app|lib/cache_absent.g.dart";
    let shared_app = "app|lib/shared.g.dart";
    let shared_alias = "alias|lib/shared.g.dart";
    let recorded_only = "app|lib/recorded_only.g.dart";
    #[cfg(unix)]
    let link_present = "app|lib/link_present.g.dart";
    #[cfg(unix)]
    let link_broken = "app|lib/link_broken.g.dart";

    let src_present_path = output_path(&workspace, &source.definition, src_present)?;
    let cache_present_path = output_path(&workspace, &cache.definition, cache_present)?;
    let shared_path = output_path(&workspace, &source.definition, shared_app)?;
    let recorded_only_path = output_path(&workspace, &source.definition, recorded_only)?;
    fs::write(&src_present_path, b"source output")?;
    fs::create_dir_all(cache_present_path.parent().unwrap())?;
    fs::write(&cache_present_path, b"untracked cache output")?;
    fs::write(&shared_path, b"shared alias output")?;
    fs::write(&recorded_only_path, b"recorded only output")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let target_file = temporary.0.join("lib/symlink_target.txt");
        fs::write(&target_file, b"linked target")?;
        symlink(
            &target_file,
            output_path(&workspace, &source.definition, link_present)?,
        )?;
        symlink(
            temporary.0.join("lib/does_not_exist.txt"),
            output_path(&workspace, &source.definition, link_broken)?,
        )?;
    }

    let mut source_outputs = vec![src_present, src_absent, shared_app];
    #[cfg(unix)]
    source_outputs.extend([link_present, link_broken]);
    let specs = vec![
        build_spec(&source, "app|lib/source_input.dart", &source_outputs),
        build_spec(
            &cache,
            "app|lib/cache_input.dart",
            &[cache_present, cache_absent],
        ),
        build_spec(&source, "alias|lib/alias_input.dart", &[shared_alias]),
    ];
    let expected_outputs = specs
        .iter()
        .flat_map(|spec| spec.outputs.iter().cloned())
        .collect::<BTreeSet<_>>();
    let plan = PlannedActions {
        specs: specs.clone(),
        expected_outputs,
        visibility: AssetVisibility::default(),
        generated_output_locations: BTreeMap::new(),
        shared_libraries: Default::default(),
    };
    let clean_state = GraphState::default();
    let incremental_state = GraphState {
        config_digest: "cfg".into(),
        actions: BTreeMap::from([(
            specs[0].action_key(),
            ActionState {
                builder: source.definition.id.clone(),
                input: specs[0].input.clone(),
                outputs: vec![src_present.into(), recorded_only.into()],
                output_digests: BTreeMap::from([
                    (src_present.into(), digest_bytes(b"source output")),
                    (recorded_only.into(), digest_bytes(b"recorded only output")),
                ]),
                status: "success".into(),
                ..ActionState::default()
            },
        )]),
        ..GraphState::default()
    };

    let snapshot = BTreeMap::new();
    for (label, state) in [("clean", &clean_state), ("incremental", &incremental_state)] {
        let dirty_context = state.dirty_context(&snapshot);
        let mut metrics = FilesystemMetrics::default();
        let dirty_plan = analyze(
            &workspace,
            state,
            &config,
            "cfg",
            &snapshot,
            &plan,
            &BTreeSet::new(),
            &mut metrics,
            None,
            &dirty_context,
            None,
        )?;
        let existing = &dirty_plan.existing_outputs;
        assert!(existing.contains(BuildTo::Source, src_present), "{label}");
        assert!(!existing.contains(BuildTo::Source, src_absent), "{label}");
        assert!(!existing.contains(BuildTo::Cache, src_present), "{label}");
        assert!(existing.contains(BuildTo::Cache, cache_present), "{label}");
        assert!(!existing.contains(BuildTo::Cache, cache_absent), "{label}");
        assert!(
            !existing.contains(BuildTo::Source, cache_present),
            "{label}"
        );
        assert!(existing.contains(BuildTo::Source, shared_app), "{label}");
        assert!(existing.contains(BuildTo::Source, shared_alias), "{label}");
        assert!(
            !existing.contains(BuildTo::Source, recorded_only),
            "{label}: recorded-only output must not enter declared existence map"
        );
        #[cfg(unix)]
        {
            assert!(
                existing.contains(BuildTo::Source, link_present),
                "{label}: symlink to file counts present"
            );
            assert!(
                !existing.contains(BuildTo::Source, link_broken),
                "{label}: broken symlink counts absent"
            );
        }
    }

    // Removing the aliased physical file flips both logical aliases to absent.
    fs::remove_file(&shared_path)?;
    for state in [&clean_state, &incremental_state] {
        let dirty_context = state.dirty_context(&snapshot);
        let mut metrics = FilesystemMetrics::default();
        let dirty_plan = analyze(
            &workspace,
            state,
            &config,
            "cfg",
            &snapshot,
            &plan,
            &BTreeSet::new(),
            &mut metrics,
            None,
            &dirty_context,
            None,
        )?;
        assert!(
            !dirty_plan
                .existing_outputs
                .contains(BuildTo::Source, shared_app)
        );
        assert!(
            !dirty_plan
                .existing_outputs
                .contains(BuildTo::Source, shared_alias)
        );
    }
    Ok(())
}

#[test]
fn record_result_existing_outputs_parity_and_previous_only_fallback() -> io::Result<()> {
    use super::dirty::{ExistingOutputs, analyze};
    use super::part_directive::empty_build_result;
    use super::planning::PlannedActions;
    use super::results::{record_build_result, record_missing_primary_input};
    use super::transaction::PendingTransaction;
    use crate::metrics::FilesystemMetrics;
    use crate::plan::output_path;
    use crate::visibility::AssetVisibility;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let declared_present = "app|lib/declared_present.g.dart";
    let declared_absent = "app|lib/declared_absent.g.dart";
    let prev_only_present = "app|lib/prev_only_present.g.dart";
    let prev_only_absent = "app|lib/prev_only_absent.g.dart";

    for build_to in [BuildTo::Source, BuildTo::Cache] {
        let mut builder = configured_builder("producer", "app:default", 0, 0);
        Arc::make_mut(&mut builder.definition).build_to = build_to;
        let spec = build_spec(
            &builder,
            "app|lib/input.dart",
            &[declared_present, declared_absent],
        );
        let config = dirty_test_config(std::slice::from_ref(&builder));
        let declared_present_path = output_path(&workspace, &builder.definition, declared_present)?;
        let prev_only_present_path =
            output_path(&workspace, &builder.definition, prev_only_present)?;
        fs::create_dir_all(declared_present_path.parent().unwrap())?;
        fs::write(&declared_present_path, b"declared")?;
        fs::write(&prev_only_present_path, b"previous only")?;

        let state = GraphState {
            config_digest: "cfg".into(),
            actions: BTreeMap::from([(
                spec.action_key(),
                ActionState {
                    builder: builder.definition.id.clone(),
                    input: spec.input.clone(),
                    outputs: vec![
                        prev_only_present.into(),
                        prev_only_absent.into(),
                        declared_present.into(),
                    ],
                    status: "success".into(),
                    ..ActionState::default()
                },
            )]),
            ..GraphState::default()
        };
        let plan = PlannedActions {
            specs: vec![spec.clone()],
            expected_outputs: BTreeSet::from([declared_present.into(), declared_absent.into()]),
            visibility: AssetVisibility::default(),
            generated_output_locations: BTreeMap::new(),
            shared_libraries: Default::default(),
        };

        let snapshot = BTreeMap::new();
        for analyze_state in [&GraphState::default(), &state] {
            let dirty_context = analyze_state.dirty_context(&snapshot);
            let mut metrics = FilesystemMetrics::default();
            let dirty_plan = analyze(
                &workspace,
                analyze_state,
                &config,
                "cfg",
                &snapshot,
                &plan,
                &BTreeSet::new(),
                &mut metrics,
                None,
                &dirty_context,
                None,
            )?;
            let existing = &dirty_plan.existing_outputs;
            assert!(existing.contains(build_to, declared_present));
            assert!(!existing.contains(build_to, declared_absent));
            assert!(!existing.contains(build_to, prev_only_present));

            // Parity for record_build_result on unemitted declared outputs.
            let mut tx_live = PendingTransaction::new(&[], &state, Vec::new());
            let mut tx_evid = PendingTransaction::new(&[], &state, Vec::new());
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut tx_live,
            )?;
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                Some(existing),
                &mut tx_evid,
            )?;
            assert_eq!(tx_evid.pending_deletions, tx_live.pending_deletions);
            assert_eq!(tx_evid.deleted_notify, tx_live.deleted_notify);
            assert_eq!(tx_evid.deleted_overlay, tx_live.deleted_overlay);
            assert!(
                tx_evid
                    .pending_deletions
                    .contains(&(build_to, declared_present.into()))
            );
            assert!(
                !tx_evid
                    .pending_deletions
                    .contains(&(build_to, declared_absent.into()))
            );

            // Parity + previous-only live fallback for record_missing_primary_input.
            let mut tx_live = PendingTransaction::new(&[], &state, Vec::new());
            let mut tx_evid = PendingTransaction::new(&[], &state, Vec::new());
            record_missing_primary_input(&workspace, &state, &spec, None, &mut tx_live)?;
            record_missing_primary_input(&workspace, &state, &spec, Some(existing), &mut tx_evid)?;
            assert_eq!(tx_evid.pending_deletions, tx_live.pending_deletions);
            assert_eq!(tx_evid.deleted_notify, tx_live.deleted_notify);
            assert_eq!(tx_evid.deleted_overlay, tx_live.deleted_overlay);
            assert!(
                tx_evid
                    .pending_deletions
                    .contains(&(build_to, prev_only_present.into()))
            );
            assert!(
                !tx_evid
                    .pending_deletions
                    .contains(&(build_to, prev_only_absent.into()))
            );
            assert!(
                tx_evid
                    .pending_deletions
                    .contains(&(build_to, declared_present.into()))
            );
            assert!(
                !tx_evid
                    .pending_deletions
                    .contains(&(build_to, declared_absent.into()))
            );
        }

        // Previous-only existing output still deletes via live fallback even
        // when evidence is Some(&ExistingOutputs::default()).
        let empty = ExistingOutputs::default();
        let mut tx = PendingTransaction::new(&[], &state, Vec::new());
        record_missing_primary_input(&workspace, &state, &spec, Some(&empty), &mut tx)?;
        assert!(
            tx.pending_deletions
                .contains(&(build_to, prev_only_present.into()))
        );
        assert!(
            !tx.pending_deletions
                .contains(&(build_to, prev_only_absent.into()))
        );

        fs::remove_file(&declared_present_path)?;
        fs::remove_file(&prev_only_present_path)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn dirty_analyze_and_record_exclude_non_regular_dev_null_symlink() -> io::Result<()> {
    use super::dirty::analyze;
    use super::part_directive::empty_build_result;
    use super::planning::PlannedActions;
    use super::results::{record_build_result, record_missing_primary_input};
    use super::transaction::PendingTransaction;
    use crate::digest::digest_bytes;
    use crate::metrics::FilesystemMetrics;
    use crate::plan::output_path;
    use crate::snapshot::AssetSnapshot;
    use crate::visibility::AssetVisibility;
    use std::os::unix::fs::symlink;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let input = "app|lib/input.dart";
    let regular_output = "app|lib/regular.g.dart";
    let dev_null_output = "app|lib/dev_null.g.dart";
    fs::write(workspace.path_for_asset(input)?, b"input")?;
    let input_snapshot = AssetSnapshot {
        stamp: None,
        exists: true,
        digest: digest_bytes(b"input"),
        size: 5,
    };

    for build_to in [BuildTo::Source, BuildTo::Cache] {
        let mut builder = configured_builder("producer", "app:default", 0, 0);
        Arc::make_mut(&mut builder.definition).build_to = build_to;
        let spec = build_spec(&builder, input, &[regular_output, dev_null_output]);
        let config = dirty_test_config(std::slice::from_ref(&builder));
        let regular_path = output_path(&workspace, &builder.definition, regular_output)?;
        let dev_null_path = output_path(&workspace, &builder.definition, dev_null_output)?;
        fs::create_dir_all(regular_path.parent().unwrap())?;
        fs::write(&regular_path, b"regular output")?;
        symlink("/dev/null", &dev_null_path)?;

        let state = GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            config_digest: "cfg".into(),
            assets: BTreeMap::from([(input.into(), input_snapshot.clone())]),
            actions: BTreeMap::from([(
                spec.action_key(),
                ActionState {
                    builder: builder.definition.id.clone(),
                    input: spec.input.clone(),
                    outputs: vec![regular_output.into()],
                    output_digests: BTreeMap::from([(
                        regular_output.into(),
                        digest_bytes(b"regular output"),
                    )]),
                    status: "success".into(),
                    ..ActionState::default()
                },
            )]),
            ..GraphState::default()
        };
        let plan = PlannedActions {
            specs: vec![spec.clone()],
            expected_outputs: BTreeSet::from([regular_output.into(), dev_null_output.into()]),
            visibility: AssetVisibility::default(),
            generated_output_locations: BTreeMap::new(),
            shared_libraries: Default::default(),
        };
        let snapshot = BTreeMap::from([(input.into(), input_snapshot.clone())]);

        for (label, analyze_state) in [("clean", &GraphState::default()), ("incremental", &state)] {
            let dirty_context = analyze_state.dirty_context(&snapshot);
            let mut metrics = FilesystemMetrics::default();
            let dirty_plan = analyze(
                &workspace,
                analyze_state,
                &config,
                "cfg",
                &snapshot,
                &plan,
                &BTreeSet::new(),
                &mut metrics,
                None,
                &dirty_context,
                None,
            )?;
            // Dirty logic still sees the readable /dev/null symlink digest.
            assert!(
                dirty_plan
                    .dirty
                    .iter()
                    .any(|dirty| dirty.action_key() == spec.action_key()),
                "{label} ({build_to:?}): unrecorded /dev/null symlink should still mark action dirty"
            );
            let existing = &dirty_plan.existing_outputs;
            assert!(
                existing.contains(build_to, regular_output),
                "{label} ({build_to:?}): regular output must be present"
            );
            assert!(
                !existing.contains(build_to, dev_null_output),
                "{label} ({build_to:?}): /dev/null symlink is not a regular file"
            );

            // Cached vs live parity for record_build_result: no pending deletion for /dev/null symlink.
            let mut tx_live = PendingTransaction::new(&[], &state, Vec::new());
            let mut tx_evid = PendingTransaction::new(&[], &state, Vec::new());
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                None,
                &mut tx_live,
            )?;
            record_build_result(
                &workspace,
                &state,
                &spec,
                empty_build_result(&spec),
                Some(existing),
                &mut tx_evid,
            )?;
            assert_eq!(tx_evid.pending_deletions, tx_live.pending_deletions);
            assert_eq!(tx_evid.deleted_notify, tx_live.deleted_notify);
            assert_eq!(tx_evid.deleted_overlay, tx_live.deleted_overlay);
            assert!(
                tx_evid
                    .pending_deletions
                    .contains(&(build_to, regular_output.into()))
            );
            assert!(
                !tx_evid
                    .pending_deletions
                    .contains(&(build_to, dev_null_output.into()))
            );

            // Cached vs live parity for record_missing_primary_input as well.
            let mut tx_live = PendingTransaction::new(&[], &state, Vec::new());
            let mut tx_evid = PendingTransaction::new(&[], &state, Vec::new());
            record_missing_primary_input(&workspace, &state, &spec, None, &mut tx_live)?;
            record_missing_primary_input(&workspace, &state, &spec, Some(existing), &mut tx_evid)?;
            assert_eq!(tx_evid.pending_deletions, tx_live.pending_deletions);
            assert_eq!(tx_evid.deleted_notify, tx_live.deleted_notify);
            assert_eq!(tx_evid.deleted_overlay, tx_live.deleted_overlay);
            assert!(
                tx_evid
                    .pending_deletions
                    .contains(&(build_to, regular_output.into()))
            );
            assert!(
                !tx_evid
                    .pending_deletions
                    .contains(&(build_to, dev_null_output.into()))
            );
        }

        fs::remove_file(&regular_path)?;
        fs::remove_file(&dev_null_path)?;
    }
    Ok(())
}

#[test]
fn dirty_analysis_preserves_logical_id_replay_and_recorded_outputs() -> io::Result<()> {
    use super::dirty::analyze;
    use super::planning::PlannedActions;
    use crate::digest::digest_bytes;
    use crate::metrics::FilesystemMetrics;
    use crate::visibility::AssetVisibility;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 0, 1);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let mut optional = configured_builder("optional", "app:default", 0, 2);
    Arc::make_mut(&mut optional.definition).is_optional = true;
    let config = dirty_test_config(&[source.clone(), cache.clone(), optional.clone()]);
    let shared = "app|lib/shared.out";
    let source_spec = build_spec(&source, "app|lib/source", &[shared]);
    let cache_spec = build_spec(&cache, "app|lib/cache", &[shared]);
    let optional_spec = build_spec(&optional, "app|lib/optional", &[]);
    let deleted_spec = build_spec(&source, "app|lib/deleted", &[]);
    let action = |spec: &BuildSpec, output: &str, bytes: &[u8]| ActionState {
        builder: spec.instance.builder.id.clone(),
        input: spec.input.clone(),
        outputs: vec![output.into()],
        output_digests: BTreeMap::from([(output.into(), digest_bytes(bytes))]),
        status: "success".into(),
        ..ActionState::default()
    };
    let state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "config".into(),
        actions: BTreeMap::from([
            (
                source_spec.action_key(),
                action(&source_spec, shared, b"source"),
            ),
            (
                cache_spec.action_key(),
                action(&cache_spec, shared, b"cache"),
            ),
            (
                optional_spec.action_key(),
                action(&optional_spec, "app|lib/dynamic.out", b"optional"),
            ),
            (
                deleted_spec.action_key(),
                action(&deleted_spec, "app|lib/obsolete.out", b"obsolete"),
            ),
        ]),
        ..GraphState::default()
    };
    let specs = vec![
        source_spec.clone(),
        cache_spec.clone(),
        optional_spec.clone(),
    ];
    let plan = PlannedActions {
        shared_libraries: Default::default(),
        expected_outputs: specs
            .iter()
            .flat_map(|spec| spec.outputs.iter().cloned())
            .collect(),
        specs,
        generated_output_locations: BTreeMap::new(),
        visibility: AssetVisibility::default(),
    };
    let cache_path = crate::plan::output_path(&workspace, &cache.definition, shared)?;
    fs::create_dir_all(cache_path.parent().unwrap())?;
    fs::write(&cache_path, b"cache")?;
    fs::write(temporary.0.join("lib/shared.out"), b"source")?;
    fs::write(temporary.0.join("lib/dynamic.out"), b"optional")?;
    fs::write(temporary.0.join("lib/obsolete.out"), b"obsolete")?;
    let snapshot = BTreeMap::new();
    let check = || {
        analyze(
            &workspace,
            &state,
            &config,
            "config",
            &snapshot,
            &plan,
            &BTreeSet::new(),
            &mut FilesystemMetrics::default(),
            None,
            &state.dirty_context(&snapshot),
            None,
        )
    };
    let result = check()?;
    // Each spec overrides the recorded shared ID immediately before its check.
    assert!(result.dirty.is_empty());
    assert!(result.lazy_force_keys.is_empty());
    assert_eq!(
        result.deleted_actions,
        vec![(
            deleted_spec.action_key(),
            state.actions[&deleted_spec.action_key()].clone()
        )]
    );

    fs::write(temporary.0.join("lib/shared.out"), b"edited")?;
    fs::remove_file(temporary.0.join("lib/dynamic.out"))?;
    let result = check()?;
    assert_eq!(
        result
            .dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<Vec<_>>(),
        vec![source_spec.action_key()]
    );
    assert_eq!(
        result.lazy_force_keys,
        BTreeSet::from([optional_spec.action_key()])
    );

    // Legacy retention reuses the logical output digest while the file exists,
    // but must still rebuild a missing output. The repair default above sees
    // the edit and schedules the producer instead.
    let retained = BTreeSet::from(["app|lib/shared.out".to_owned()]);
    let retained_state = GraphState {
        actions: BTreeMap::from([(
            source_spec.action_key(),
            state.actions[&source_spec.action_key()].clone(),
        )]),
        ..state.clone()
    };
    let retained_config = dirty_test_config(&[source]);
    let retained_specs = vec![source_spec.clone()];
    let retained_plan = PlannedActions {
        shared_libraries: Default::default(),
        expected_outputs: retained_specs
            .iter()
            .flat_map(|spec| spec.outputs.iter().cloned())
            .collect(),
        specs: retained_specs,
        generated_output_locations: BTreeMap::new(),
        visibility: AssetVisibility::default(),
    };
    let retained_check = || {
        analyze(
            &workspace,
            &retained_state,
            &retained_config,
            "config",
            &snapshot,
            &retained_plan,
            &retained,
            &mut FilesystemMetrics::default(),
            None,
            &retained_state.dirty_context(&snapshot),
            None,
        )
    };
    assert!(retained_check()?.dirty.is_empty());
    fs::remove_file(temporary.0.join("lib/shared.out"))?;
    assert_eq!(
        retained_check()?.dirty[0].action_key(),
        source_spec.action_key()
    );

    fs::write(temporary.0.join("lib/shared.out"), b"source")?;
    fs::remove_file(&cache_path)?;
    let result = check()?;
    // A missing cache declaration does not erase the preceding source digest.
    assert_eq!(
        result
            .dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<Vec<_>>(),
        vec![cache_spec.action_key()]
    );
    assert_eq!(
        result.lazy_force_keys,
        BTreeSet::from([optional_spec.action_key()])
    );
    let empty_state = GraphState::default();
    let fresh = analyze(
        &workspace,
        &empty_state,
        &config,
        "config",
        &snapshot,
        &plan,
        &BTreeSet::new(),
        &mut FilesystemMetrics::default(),
        None,
        &empty_state.dirty_context(&snapshot),
        None,
    )?;
    assert_eq!(
        fresh
            .dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<Vec<_>>(),
        vec![source_spec.action_key(), cache_spec.action_key()]
    );
    assert_eq!(
        fresh.lazy_force_keys,
        BTreeSet::from([optional_spec.action_key()])
    );
    assert!(fresh.deleted_actions.is_empty());

    Ok(())
}

// Shared fixture for identity/lifetime checks and the isolated planning benchmark.
fn planning_fixture(
    inputs: usize,
) -> io::Result<(
    TemporaryWorkspace,
    Workspace,
    RustBuildConfig,
    crate::snapshot::Snapshot,
)> {
    use crate::builder::BuilderExtension;
    use crate::snapshot::AssetSnapshot;
    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let mut builders = Vec::new();
    let factory = configured_builder("app:factory", "app:first", 0, 0).definition;
    for (target, phase, suffix, optional) in [
        ("app:first", 0, ".first", false),
        ("app:second", 1, ".second", false),
        ("app:second", 2, ".third", false),
        ("app:optional", 0, ".optional", true),
    ] {
        let mut builder = configured_builder(&factory.id, target, phase, phase);
        builder.definition = if optional {
            Arc::new(BuilderDefinition {
                id: "app:optional".into(),
                is_optional: true,
                ..(*factory).clone()
            })
        } else {
            factory.clone()
        };
        builder.runtime_extensions = Some(vec![BuilderExtension {
            input_suffix: ".txt".into(),
            input_match: crate::builder::InputMatch::Suffix,
            input_is_anchored: false,
            output_suffixes: vec![format!("{suffix}.one"), format!("{suffix}.two")],
        }]);
        builder.options.insert(
            "label".into(),
            serde_json::json!({"target": target, "phase": phase, "payload": "x".repeat(1024)}),
        );
        builder.part_directive_suffix = Some(format!("{suffix}.dart"));
        builders.push(builder);
    }
    let config = dirty_test_config(&builders);
    let snapshot = (0..inputs)
        .map(|i| {
            (
                format!("app|lib/input_{i:05}.txt"),
                AssetSnapshot {
                    stamp: None,
                    exists: true,
                    digest: "source".into(),
                    size: 6,
                },
            )
        })
        .collect();
    Ok((temporary, workspace, config, snapshot))
}

#[test]
fn planning_marks_api_cutoff_instances_and_rejects_unknown_builders() -> io::Result<()> {
    use super::planning;
    let (_temporary, workspace, config, snapshot) = planning_fixture(1)?;
    let state = GraphState::default();
    let opted: BTreeSet<String> = ["app:factory".to_owned()].into_iter().collect();
    let plan = planning::create(&workspace, &state, &config, &snapshot, &opted)?;
    assert!(!plan.specs.is_empty());
    assert!(
        plan.specs.iter().any(|spec| spec.instance.api_cutoff),
        "factory specs are marked"
    );
    assert!(
        plan.specs
            .iter()
            .all(|spec| spec.instance.api_cutoff == (spec.instance.builder.id == "app:factory")),
        "only the opted-in builder is marked"
    );

    // Root-relative keys resolve against the root package, as with
    // `--define` spellings.
    let relative: BTreeSet<String> = [":factory".to_owned()].into_iter().collect();
    let plan = planning::create(&workspace, &state, &config, &snapshot, &relative)?;
    assert!(plan.specs.iter().any(|spec| spec.instance.api_cutoff));

    let unknown: BTreeSet<String> = ["app:missing".to_owned()].into_iter().collect();
    let error = match planning::create(&workspace, &state, &config, &snapshot, &unknown) {
        Ok(_) => panic!("unknown builder must be rejected"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("Unknown --api-cutoff builder: app:missing"),
        "{error}"
    );
    // Terminal for watch: the command-line key set cannot heal.
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    Ok(())
}

struct CutoffCase {
    temporary: TemporaryWorkspace,
    workspace: Workspace,
    config: RustBuildConfig,
    old_snapshot: crate::snapshot::Snapshot,
    state: GraphState,
    plan: super::planning::PlannedActions,
    spec: BuildSpec,
    key: String,
}

impl CutoffCase {
    fn new(entry: &str, extra_assets: &[&str], entry_deps: &[&str]) -> io::Result<Self> {
        use super::planning;
        use crate::snapshot::AssetSnapshot;
        let (temporary, workspace, config, mut old_snapshot) = planning_fixture(1)?;
        for asset in std::iter::once(&entry).chain(extra_assets) {
            old_snapshot.insert(
                (*asset).into(),
                AssetSnapshot {
                    stamp: None,
                    exists: true,
                    digest: "v1".into(),
                    size: 2,
                },
            );
        }
        let mut state = GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            config_digest: "config".into(),
            assets: old_snapshot.clone(),
            ..GraphState::default()
        };
        state.resolver_dep_graph.insert(
            entry.into(),
            entry_deps.iter().map(|d| (*d).to_owned()).collect(),
        );
        let cutoff_set = BTreeSet::from(["app:factory".to_owned()]);
        let plan = planning::create(&workspace, &state, &config, &old_snapshot, &cutoff_set)?;
        let spec = plan
            .specs
            .iter()
            .find(|spec| spec.instance.api_cutoff)
            .expect("the factory spec opted in")
            .clone();
        let key = spec.action_key();
        state.actions.insert(
            key.clone(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: spec.outputs.clone(),
                resolver_entrypoints: vec![entry.into()],
                status: "success".into(),
                ..ActionState::default()
            },
        );
        Ok(Self {
            temporary,
            workspace,
            config,
            old_snapshot,
            state,
            plan,
            spec,
            key,
        })
    }

    fn assess(
        &self,
        snapshot: &crate::snapshot::Snapshot,
        generated: &BTreeSet<String>,
        enabled: bool,
    ) -> (
        Option<super::cutoff::Assessment>,
        super::cutoff::CutoffDiagnostics,
    ) {
        let context = self.state.dirty_context(snapshot);
        let mut diagnostics = super::cutoff::CutoffDiagnostics {
            enabled,
            ..Default::default()
        };
        let assessment = super::cutoff::assess(
            &self.state,
            &self.plan.specs,
            &context,
            snapshot,
            generated,
            &super::cutoff::DeferralScope::default(),
            &mut diagnostics,
        );
        (assessment, diagnostics)
    }
}

#[test]
fn api_cutoff_evidence_waives_resolver_only_dirtiness() -> io::Result<()> {
    use super::cutoff::CutoffEvidence;
    use super::{dirty, planning};
    use crate::metrics::FilesystemMetrics;
    use crate::snapshot::AssetSnapshot;
    let entry = "app|lib/entry.dart";
    let dep = "app|lib/dep.dart";
    let mut case = CutoffCase::new(entry, &[dep], &[dep])?;
    // Output digests are collected from disk during analysis, so the
    // recorded outputs must exist as files with matching digests.
    let output_digest = crate::digest::digest_bytes(b"out");
    for output in &case.spec.outputs {
        let path = output.split('|').nth(1).expect("asset path");
        let file = case.temporary.0.join(path);
        fs::create_dir_all(file.parent().expect("output parent"))?;
        fs::write(&file, b"out")?;
        case.old_snapshot.insert(
            output.clone(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: output_digest.clone(),
                size: 3,
            },
        );
    }
    case.state.assets.clone_from(&case.old_snapshot);
    case.state
        .actions
        .get_mut(&case.key)
        .unwrap()
        .output_digests = case
        .spec
        .outputs
        .iter()
        .map(|output| (output.clone(), output_digest.clone()))
        .collect();
    let mut current_snapshot = case.old_snapshot.clone();
    current_snapshot.get_mut(dep).expect("dep recorded").digest = "v2".into();
    let analyze = |plan: &planning::PlannedActions, cutoff: Option<&CutoffEvidence>| {
        dirty::analyze(
            &case.workspace,
            &case.state,
            &case.config,
            "config",
            &current_snapshot,
            plan,
            &BTreeSet::new(),
            &mut FilesystemMetrics::default(),
            cutoff,
            &case.state.dirty_context(&current_snapshot),
            None,
        )
    };
    let without = analyze(&case.plan, None)?;
    assert!(
        without.dirty.iter().any(|d| d.action_key() == case.key),
        "resolver taint must dirty the action without evidence"
    );
    let evidence = CutoffEvidence {
        deferred: BTreeMap::new(),
        clean_actions: BTreeSet::from([case.key.clone()]),
        learned_edges: BTreeMap::new(),
        learned: BTreeMap::new(),
    };
    let with = analyze(&case.plan, Some(&evidence))?;
    assert!(with.pending.is_empty());
    assert!(
        with.dirty.iter().all(|d| d.action_key() != case.key),
        "signature evidence must waive the resolver-only dirtiness"
    );
    let plain_plan = planning::create(
        &case.workspace,
        &case.state,
        &case.config,
        &case.old_snapshot,
        &BTreeSet::new(),
    )?;
    let plain = analyze(&plain_plan, Some(&evidence))?;
    assert!(
        plain.dirty.iter().any(|d| d.action_key() == case.key),
        "evidence must not waive actions that did not opt in"
    );
    // Evidence computed against a different digest observation (the
    // outputs changed between the schedule sample and this analysis)
    // is dropped: the action is planned exactly as without cutoff.
    let stale_observation = dirty::DigestObservation(vec![("app|lib/entry.dart".into(), None)]);
    let mismatched = dirty::analyze_with_metrics(
        &case.workspace,
        &case.state,
        &case.config,
        "config",
        &current_snapshot,
        &case.plan,
        &BTreeSet::new(),
        &mut FilesystemMetrics::default(),
        Some(&evidence),
        &case.state.dirty_context(&current_snapshot),
        false,
        Some(&stale_observation),
    )?;
    assert!(
        mismatched.dirty.iter().any(|d| d.action_key() == case.key),
        "evidence from a stale observation must not waive the action"
    );
    Ok(())
}

#[test]
fn digest_observation_matches_sequence_duplicates_and_options() {
    use super::dirty;
    let recorded = vec![
        ("app|lib/a.g.dart", Some("d1".to_owned())),
        ("app|lib/b.g.dart", None),
    ];
    let declared = vec![
        vec![("app|lib/a.g.dart", Some("d1".to_owned()))],
        vec![("app|lib/c.g.dart", Some("d2".to_owned()))],
    ];
    let obs = dirty::DigestObservation::from_digests(&recorded, &declared);
    assert!(obs.matches(&recorded, &declared));

    // Length mismatch (shorter or longer) must not match.
    assert!(!obs.matches(&recorded, &declared[..1]));
    let extra = vec![
        vec![("app|lib/a.g.dart", Some("d1".to_owned()))],
        vec![
            ("app|lib/c.g.dart", Some("d2".to_owned())),
            ("app|lib/d.g.dart", None),
        ],
    ];
    assert!(!obs.matches(&recorded, &extra));

    // Asset mismatch must not match.
    let wrong_asset = vec![
        ("app|lib/x.g.dart", Some("d1".to_owned())),
        ("app|lib/b.g.dart", None),
    ];
    assert!(!obs.matches(&wrong_asset, &declared));

    // Option/digest mismatch on a duplicate entry must not match.
    let wrong_dup = vec![
        vec![("app|lib/a.g.dart", Some("d-other".to_owned()))],
        vec![("app|lib/c.g.dart", Some("d2".to_owned()))],
    ];
    assert!(!obs.matches(&recorded, &wrong_dup));
    let none_vs_some = vec![
        ("app|lib/a.g.dart", Some("d1".to_owned())),
        ("app|lib/b.g.dart", Some("d0".to_owned())),
    ];
    assert!(!obs.matches(&none_vs_some, &declared));
}

#[test]
fn digest_observation_rejects_physical_change_under_retained_output_rewriting() -> io::Result<()> {
    use super::cutoff::CutoffEvidence;
    use super::dirty;
    use crate::metrics::FilesystemMetrics;
    use crate::snapshot::AssetSnapshot;
    let entry = "app|lib/entry.dart";
    let dep = "app|lib/dep.dart";
    let mut case = CutoffCase::new(entry, &[dep], &[dep])?;
    let recorded_digest = crate::digest::digest_bytes(b"recorded-v1");
    let output = case.spec.outputs[0].clone();
    let output_rel = output.split('|').nth(1).expect("asset path");
    let output_file = case.temporary.0.join(output_rel);
    fs::create_dir_all(output_file.parent().expect("output parent"))?;
    fs::write(&output_file, b"physical-v2")?;
    case.old_snapshot.insert(
        output.clone(),
        AssetSnapshot {
            stamp: None,
            exists: true,
            digest: recorded_digest.clone(),
            size: b"recorded-v1".len() as u64,
        },
    );
    case.state.assets.clone_from(&case.old_snapshot);
    case.state
        .actions
        .get_mut(&case.key)
        .unwrap()
        .output_digests = BTreeMap::from([(output.clone(), recorded_digest.clone())]);

    let mut current_snapshot = case.old_snapshot.clone();
    current_snapshot.get_mut(dep).expect("dep recorded").digest = "v2".into();
    let retained_outputs = BTreeSet::from([output.clone()]);
    let context = case.state.dirty_context(&current_snapshot);

    // Build schedule observation while disk holds physical-v2.
    let (_, observation) = dirty::conservative_schedule(
        &case.workspace,
        &case.state,
        &case.config,
        "config",
        &current_snapshot,
        &case.plan,
        &retained_outputs,
        &context,
        None,
    )?;

    let evidence = CutoffEvidence {
        deferred: BTreeMap::new(),
        clean_actions: BTreeSet::from([case.key.clone()]),
        learned_edges: BTreeMap::new(),
        learned: BTreeMap::new(),
    };

    // Control: while disk still holds physical-v2, observation matches and
    // retained-output rewriting allows cutoff evidence to waive the action.
    let matching = dirty::analyze_with_metrics(
        &case.workspace,
        &case.state,
        &case.config,
        "config",
        &current_snapshot,
        &case.plan,
        &retained_outputs,
        &mut FilesystemMetrics::default(),
        Some(&evidence),
        &context,
        false,
        Some(&observation),
    )?;
    assert!(
        matching.dirty.iter().all(|d| d.action_key() != case.key),
        "matching physical observation must preserve cutoff evidence"
    );

    // Change disk to different physical bytes (physical-v3). Retained-output
    // rewriting would map both physical-v2 and physical-v3 to recorded-v1,
    // but observation comparison precedes rewriting and must drop cutoff evidence.
    fs::write(&output_file, b"physical-v3")?;
    let diverged = dirty::analyze_with_metrics(
        &case.workspace,
        &case.state,
        &case.config,
        "config",
        &current_snapshot,
        &case.plan,
        &retained_outputs,
        &mut FilesystemMetrics::default(),
        Some(&evidence),
        &context,
        false,
        Some(&observation),
    )?;
    assert!(
        diverged.dirty.iter().any(|d| d.action_key() == case.key),
        "different physical digests under retained-output rewriting must not match"
    );
    Ok(())
}

#[test]
fn api_cutoff_assess_excludes_actions_with_recorded_ast_access() -> io::Result<()> {
    use super::cutoff;
    let entry = "app|lib/entry.dart";
    let dep = "app|lib/dep.dart";
    let mut case = CutoffCase::new(entry, &[dep], &[dep])?;
    let mut current_snapshot = case.old_snapshot.clone();
    current_snapshot.get_mut(dep).expect("dep recorded").digest = "v2".into();
    let generated = BTreeSet::new();

    // Control: the same change reaches the opted-in action and makes it a preflight candidate.
    let (assessment, diagnostics) = case.assess(&current_snapshot, &generated, true);
    assert!(assessment.is_some(), "control action must be a candidate");
    assert_eq!(
        diagnostics
            .assess
            .values()
            .map(|c| c.candidates)
            .sum::<usize>(),
        1
    );

    // Direct non-Dart read rides along in resolver_reads union but is not a signature root.
    let action = case.state.actions.get_mut(&case.key).unwrap();
    action.reads = vec!["app|lib/config.yaml".into()];
    action.resolver_reads = vec!["app|lib/config.yaml".into()];
    for (asset, fp) in [(entry, "fp-entry"), (dep, "fp-dep")] {
        case.state.asset_fingerprints.insert(
            asset.into(),
            crate::protocol::ApiFingerprintRecord {
                digest: "v1".into(),
                fingerprint: fp.into(),
            },
        );
    }
    let (assessment, mut diagnostics) = case.assess(&current_snapshot, &generated, true);
    let assessment = assessment.expect("a direct non-Dart read must not block candidacy");
    let results = BTreeMap::from([(
        dep.to_string(),
        crate::worker::ApiUnitEvidence {
            fingerprint: Some("fp-dep".into()),
            deps: Some(Vec::new()),
        },
    )]);
    let evidence = cutoff::evaluate(
        &case.state,
        &assessment,
        &results,
        "config",
        &mut diagnostics,
    );
    assert!(evidence.clean_actions.contains(&case.key));
    assert_eq!(
        diagnostics
            .evaluate
            .values()
            .map(|c| c.signature_unchanged)
            .sum::<usize>(),
        1
    );

    let action = case.state.actions.get_mut(&case.key).unwrap();
    action.reads = Vec::new();
    action.resolver_reads = Vec::new();
    case.state.asset_fingerprints.clear();

    // A changed direct read makes the action dirty on its direct terms.
    case.state.actions.get_mut(&case.key).unwrap().reads = vec![dep.into()];
    let (assessment, diagnostics) = case.assess(&current_snapshot, &generated, true);
    assert!(assessment.is_none());
    assert_eq!(
        diagnostics
            .assess
            .values()
            .map(|c| c.own_input_or_direct_read_changed)
            .sum::<usize>(),
        1
    );

    // Recorded AST access (resolver content read) downgrades the whole action (ADR 0056).
    let action = case.state.actions.get_mut(&case.key).unwrap();
    action.reads = Vec::new();
    action.resolver_content_reads = vec![dep.into()];
    let (assessment, diagnostics) = case.assess(&current_snapshot, &generated, true);
    assert!(assessment.is_none());
    assert_eq!(
        diagnostics
            .assess
            .values()
            .map(|c| c.ast_or_content_read)
            .sum::<usize>(),
        1
    );
    Ok(())
}

#[test]
fn api_cutoff_assess_skips_preflight_when_every_candidate_is_blocked() -> io::Result<()> {
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let lib2 = "app|lib/lib2.dart";
    let case = CutoffCase::new(entry, &[gen_unit, lib2], &[gen_unit, lib2])?;
    let gen_uniterated = BTreeSet::from([gen_unit.to_owned()]);
    let mut changed_snapshot = case.old_snapshot.clone();
    for asset in [gen_unit, lib2] {
        changed_snapshot.get_mut(asset).unwrap().digest = "v2".into();
    }

    // Control: without the gen_uniterated marker the same change is a preflight candidate.
    let (assessment, diagnostics) = case.assess(&changed_snapshot, &BTreeSet::new(), true);
    assert!(assessment.is_some());
    assert!(!diagnostics.preflight_skipped);

    // Every candidate's closure reaches the gen_uniterated unit: preflight is skipped.
    let (assessment, diagnostics) = case.assess(&changed_snapshot, &gen_uniterated, true);
    assert!(assessment.is_none());
    assert!(diagnostics.preflight_skipped);
    assert_eq!(
        diagnostics
            .evaluate
            .values()
            .map(|c| c.generated_asset)
            .sum::<usize>(),
        1
    );

    // The skip is a decision, not a diagnostics feature: applies with metrics off too.
    let (assessment, _) = case.assess(&changed_snapshot, &gen_uniterated, false);
    assert!(assessment.is_none());

    // A deleted unit in the closure proves the same block, with lifecycle attribution.
    let mut deleted_snapshot = case.old_snapshot.clone();
    deleted_snapshot.remove(gen_unit);
    deleted_snapshot.get_mut(lib2).unwrap().digest = "v2".into();
    let (assessment, diagnostics) = case.assess(&deleted_snapshot, &BTreeSet::new(), true);
    assert!(assessment.is_none());
    assert!(diagnostics.preflight_skipped);
    assert_eq!(
        diagnostics
            .evaluate
            .values()
            .map(|c| c.deleted_or_appeared)
            .sum::<usize>(),
        1
    );
    Ok(())
}

#[test]
fn api_cutoff_assess_early_exit_for_statically_blocked_generated_asset() -> io::Result<()> {
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let lib2 = "app|lib/lib2.dart";
    let case = CutoffCase::new(entry, &[gen_unit, lib2], &[gen_unit, lib2])?;
    let generated = BTreeSet::from([gen_unit.to_owned()]);
    // Only the handwritten unit changed. The generated unit is
    // unchanged, but it has no producer in the plan and no bound
    // fingerprint, so it is blocked on every branch of the stability
    // proof and the preflight is skipped without running it.
    let mut changed_snapshot = case.old_snapshot.clone();
    changed_snapshot.get_mut(lib2).unwrap().digest = "v2".into();
    super::cutoff::reset_stability_call_count();
    let (assessment, diagnostics) = case.assess(&changed_snapshot, &generated, true);
    assert!(assessment.is_none());
    assert!(diagnostics.preflight_skipped);
    assert_eq!(
        diagnostics
            .evaluate
            .values()
            .map(|c| c.generated_asset)
            .sum::<usize>(),
        1
    );
    assert_eq!(super::cutoff::stability_call_count(), 0);
    super::cutoff::reset_stability_call_count();
    let (assessment, _) = case.assess(&changed_snapshot, &generated, false);
    assert!(assessment.is_none());
    assert_eq!(super::cutoff::stability_call_count(), 0);
    Ok(())
}

#[test]
fn api_cutoff_blocked_notice_on_early_exit_with_metrics_disabled() -> io::Result<()> {
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let lib2 = "app|lib/lib2.dart";
    let unrelated = "app|lib/unrelated.dart";
    let case = CutoffCase::new(entry, &[gen_unit, lib2, unrelated], &[gen_unit, lib2])?;
    let generated = BTreeSet::from([gen_unit.to_owned()]);

    // Early-exit all-generated-blocked with metrics disabled: aggregates still
    // populate and the notice fires while per-builder maps stay empty.
    let mut changed_snapshot = case.old_snapshot.clone();
    changed_snapshot.get_mut(lib2).unwrap().digest = "v2".into();
    let (assessment, diagnostics) = case.assess(&changed_snapshot, &generated, false);
    assert!(assessment.is_none());
    assert!(diagnostics.assess.is_empty());
    assert!(diagnostics.evaluate.is_empty());
    assert_eq!(diagnostics.total_candidates, 1);
    assert_eq!(diagnostics.total_generated_blocked, 1);
    assert_eq!(diagnostics.total_waived, 0);
    assert_eq!(
        diagnostics.blocked_notice(),
        Some(
            "Rust cutoff: --api-cutoff skipped 0 actions: 1 of 1 candidates were blocked by generated assets, which cannot be proven unchanged. Re-run without --api-cutoff to compare, or set BUILD_RUNNER_ACCELERATOR_METRICS=1 for the per-builder breakdown.".to_string()
        )
    );

    // No candidates (only an unrelated asset changed): notice does not fire.
    let mut unrelated_snapshot = case.old_snapshot.clone();
    unrelated_snapshot.get_mut(unrelated).unwrap().digest = "v2".into();
    let (assessment, diagnostics) = case.assess(&unrelated_snapshot, &generated, false);
    assert!(assessment.is_none());
    assert_eq!(diagnostics.total_candidates, 0);
    assert_eq!(diagnostics.total_generated_blocked, 0);
    assert_eq!(diagnostics.blocked_notice(), None);
    Ok(())
}

#[test]
fn api_cutoff_blocked_notice_on_query_empty_generated_majority() -> io::Result<()> {
    use super::cutoff;
    use crate::plan::BuildAction;
    use crate::snapshot::AssetSnapshot;
    use std::sync::Arc;

    let entry1 = "app|lib/entry1.dart";
    let entry2 = "app|lib/entry2.dart";
    let entry3 = "app|lib/entry3.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let deleted_unit = "app|lib/deleted.dart";

    let mut case = CutoffCase::new(
        entry1,
        &[entry2, entry3, gen_unit, deleted_unit],
        &[gen_unit],
    )?;
    case.state
        .resolver_dep_graph
        .insert(entry2.into(), vec![gen_unit.into()]);
    case.state
        .resolver_dep_graph
        .insert(entry3.into(), vec![deleted_unit.into()]);

    // Add two more opted-in specs so assess sees 3 candidates:
    // entry1 and entry2 reach the changed generated asset; entry3 reaches the deleted source.
    let mut specs = case.plan.specs.clone();
    for (idx, entry) in [(2, entry2), (3, entry3)] {
        let input = format!("app|lib/input{idx}.dart");
        case.old_snapshot.insert(
            input.clone(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: "v1".into(),
                size: 2,
            },
        );
        case.state
            .assets
            .insert(input.clone(), case.old_snapshot[&input].clone());
        let spec = Arc::new(BuildAction {
            instance: case.spec.instance.clone(),
            input: input.clone(),
            outputs: vec![format!("app|lib/input{idx}.g.dart")],
        });
        case.state.actions.insert(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input,
                outputs: spec.outputs.clone(),
                resolver_entrypoints: vec![entry.into()],
                status: "success".into(),
                ..ActionState::default()
            },
        );
        specs.push(spec);
    }

    let generated = BTreeSet::from([gen_unit.to_owned()]);
    let mut changed_snapshot = case.old_snapshot.clone();
    changed_snapshot.get_mut(gen_unit).unwrap().digest = "v2".into();
    changed_snapshot.remove(deleted_unit);

    // Neither gen_unit (generated) nor deleted_unit (absent) can be queried, so
    // assess returns via the query-empty path. 2 of 3 candidates reach gen_unit
    // (no_query_generated_asset) and 1 reaches deleted_unit (no_query_deleted_or_appeared).
    let context = case.state.dirty_context(&changed_snapshot);
    let mut diagnostics = cutoff::CutoffDiagnostics::default();
    let assessment = cutoff::assess(
        &case.state,
        &specs,
        &context,
        &changed_snapshot,
        &generated,
        &cutoff::DeferralScope::default(),
        &mut diagnostics,
    );
    assert!(assessment.is_none());
    assert!(!diagnostics.preflight_skipped);
    assert!(diagnostics.assess.is_empty());
    assert_eq!(diagnostics.total_candidates, 3);
    assert_eq!(diagnostics.total_generated_blocked, 2);
    assert_eq!(diagnostics.total_waived, 0);
    assert_eq!(
        diagnostics.blocked_notice(),
        Some(
            "Rust cutoff: --api-cutoff skipped 0 actions: 2 of 3 candidates were blocked by generated assets, which cannot be proven unchanged. Re-run without --api-cutoff to compare, or set BUILD_RUNNER_ACCELERATOR_METRICS=1 for the per-builder breakdown.".to_string()
        )
    );

    // When only the deleted source changed, the single candidate is attributed to
    // no_query_deleted_or_appeared, so the notice does not fire.
    let mut deleted_only = case.old_snapshot.clone();
    deleted_only.remove(deleted_unit);
    let context = case.state.dirty_context(&deleted_only);
    let mut diagnostics = cutoff::CutoffDiagnostics::default();
    let assessment = cutoff::assess(
        &case.state,
        &specs,
        &context,
        &deleted_only,
        &generated,
        &cutoff::DeferralScope::default(),
        &mut diagnostics,
    );
    assert!(assessment.is_none());
    assert_eq!(diagnostics.total_candidates, 1);
    assert_eq!(diagnostics.total_generated_blocked, 0);
    assert_eq!(diagnostics.blocked_notice(), None);
    Ok(())
}

#[test]
fn api_cutoff_assess_falls_through_when_generated_asset_may_be_stable() -> io::Result<()> {
    use super::cutoff;
    use crate::plan::BuildAction;
    use crate::protocol::ApiFingerprintRecord;
    use std::sync::Arc;
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let lib2 = "app|lib/lib2.dart";
    let src = "app|lib/src.dart";
    let mut case = CutoffCase::new(entry, &[gen_unit, lib2, src], &[gen_unit, lib2])?;
    // The generated unit has a bound fingerprint and a recorded
    // producer whose input did not change, so the cheap proof cannot
    // exclude the candidate: assessment proceeds to the full proof.
    case.state.asset_fingerprints.insert(
        gen_unit.into(),
        ApiFingerprintRecord {
            digest: "v1".into(),
            fingerprint: "f-gen".into(),
        },
    );
    let producer_instance = case
        .plan
        .specs
        .iter()
        .find(|other| !other.instance.api_cutoff)
        .expect("a non-opted-in spec exists")
        .instance
        .clone();
    let producer = Arc::new(BuildAction {
        instance: producer_instance,
        input: src.into(),
        outputs: vec![gen_unit.into()],
    });
    case.state.actions.insert(
        producer.action_key(),
        ActionState {
            builder: producer.instance.builder.id.clone(),
            input: src.into(),
            outputs: vec![gen_unit.into()],
            resolver_entrypoints: vec![src.into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    let mut specs = case.plan.specs.clone();
    specs.push(producer);
    let generated = BTreeSet::from([gen_unit.to_owned()]);
    let mut changed_snapshot = case.old_snapshot.clone();
    changed_snapshot.get_mut(lib2).unwrap().digest = "v2".into();
    let context = case.state.dirty_context(&changed_snapshot);
    let mut diagnostics = cutoff::CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    cutoff::reset_stability_call_count();
    let assessment = cutoff::assess(
        &case.state,
        &specs,
        &context,
        &changed_snapshot,
        &generated,
        &cutoff::DeferralScope::default(),
        &mut diagnostics,
    );
    assert!(assessment.is_some());
    assert!(!diagnostics.preflight_skipped);
    assert_eq!(cutoff::stability_call_count(), 1);
    Ok(())
}

#[test]
fn api_cutoff_assess_baseline_query_rescues_stable_unbound_generated_unit() -> io::Result<()> {
    use super::cutoff;
    use crate::plan::BuildAction;
    use crate::protocol::ApiFingerprintRecord;
    use crate::worker::ApiUnitEvidence;
    use std::sync::Arc;
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let lib2 = "app|lib/lib2.dart";
    let src = "app|lib/src.dart";
    let mut case = CutoffCase::new(entry, &[gen_unit, lib2, src], &[gen_unit, lib2])?;
    // Every unit in the candidate's closure except the generated one
    // has a bound fingerprint. The generated unit's producer is idle
    // (its input did not change), but no fingerprint was ever bound
    // to its bytes, so before this change the candidate blocked.
    for (unit, fingerprint) in [(entry, "f-entry"), (lib2, "f-lib2")] {
        case.state.asset_fingerprints.insert(
            unit.into(),
            ApiFingerprintRecord {
                digest: "v1".into(),
                fingerprint: fingerprint.into(),
            },
        );
    }
    let base = &case.spec.instance;
    let producer = Arc::new(BuildAction {
        instance: Arc::new(crate::plan::BuilderInstance {
            builder: base.builder.clone(),
            target: base.target.clone(),
            package: base.package.clone(),
            is_root: base.is_root,
            phase: base.phase,
            instance_key: base.instance_key.clone(),
            options: base.options.clone(),
            part_directive_suffix: base.part_directive_suffix.clone(),
            api_cutoff: false,
        }),
        input: src.into(),
        outputs: vec![gen_unit.into()],
    });
    case.state.actions.insert(
        producer.action_key(),
        ActionState {
            builder: producer.instance.builder.id.clone(),
            input: src.into(),
            outputs: vec![gen_unit.into()],
            output_digests: BTreeMap::from([(gen_unit.to_owned(), "v1".to_owned())]),
            resolver_entrypoints: vec![src.into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    let mut specs = case.plan.specs.clone();
    specs.push(producer);
    let generated = BTreeSet::from([gen_unit.to_owned()]);
    let mut changed_snapshot = case.old_snapshot.clone();
    changed_snapshot.get_mut(lib2).unwrap().digest = "v2".into();
    let context = case.state.dirty_context(&changed_snapshot);
    let mut diagnostics = cutoff::CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = cutoff::assess(
        &case.state,
        &specs,
        &context,
        &changed_snapshot,
        &generated,
        &cutoff::DeferralScope::default(),
        &mut diagnostics,
    )
    .expect("a stable unbound unit no longer blocks preflight");
    assert!(!diagnostics.preflight_skipped);
    assert_eq!(diagnostics.baseline_units, 1);
    assert!(
        assessment
            .query
            .contains(&(gen_unit.to_owned(), "v1".to_owned()))
    );
    assert!(
        assessment
            .query
            .contains(&(lib2.to_owned(), "v2".to_owned()))
    );

    // A baseline answer whose fingerprint matches the recorded API
    // and whose direct edges match the recorded edges waives the
    // candidate and teaches the graph the generated unit's record.
    let answers = BTreeMap::from([
        (
            lib2.to_owned(),
            ApiUnitEvidence {
                fingerprint: Some("f-lib2".into()),
                deps: Some(vec![]),
            },
        ),
        (
            gen_unit.to_owned(),
            ApiUnitEvidence {
                fingerprint: Some("f-gen".into()),
                deps: Some(vec![]),
            },
        ),
    ]);
    let mut diagnostics = cutoff::CutoffDiagnostics::default();
    let evidence = cutoff::evaluate(
        &case.state,
        &assessment,
        &answers,
        "config",
        &mut diagnostics,
    );
    assert!(evidence.clean_actions.contains(&case.key));
    assert_eq!(
        evidence
            .learned
            .get(gen_unit)
            .and_then(|record| record.as_ref())
            .map(|record| record.fingerprint.as_str()),
        Some("f-gen")
    );

    // An adopted edge without a bound target leaves the fold incomplete.
    let mut mismatched = answers.clone();
    mismatched.get_mut(gen_unit).unwrap().deps = Some(vec![src.into()]);
    let mut diagnostics = cutoff::CutoffDiagnostics::default();
    let evidence = cutoff::evaluate(
        &case.state,
        &assessment,
        &mismatched,
        "config",
        &mut diagnostics,
    );
    assert!(evidence.clean_actions.is_empty());
    assert!(evidence.deferred.is_empty());
    Ok(())
}

#[test]
fn api_cutoff_assess_early_exit_keeps_generated_attribution_over_lifecycle() -> io::Result<()> {
    use super::cutoff;
    use crate::plan::BuildAction;
    use std::sync::Arc;
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let lib2 = "app|lib/lib2.dart";
    let src = "app|lib/src.dart";
    let deleted_unit = "app|lib/deleted.dart";
    let mut case = CutoffCase::new(
        entry,
        &[gen_unit, lib2, src, deleted_unit],
        &[gen_unit, lib2, deleted_unit],
    )?;
    // The generated unit's producer is dirty (its input changed) but
    // carries a valid reuse obligation, so the full proof classifies
    // it as conditional: a candidate reaching it is attributed to
    // generated assets even when a deleted unit in the same closure
    // also blocks it. The cheap proof cannot classify the generated
    // unit, so with diagnostics on it must fall through instead of
    // attributing the candidate to the deletion.
    let base = &case.spec.instance;
    let producer = Arc::new(BuildAction {
        instance: Arc::new(crate::plan::BuilderInstance {
            builder: base.builder.clone(),
            target: base.target.clone(),
            package: base.package.clone(),
            is_root: base.is_root,
            phase: base.phase,
            instance_key: base.instance_key.clone(),
            options: base.options.clone(),
            part_directive_suffix: base.part_directive_suffix.clone(),
            api_cutoff: false,
        }),
        input: src.into(),
        outputs: vec![gen_unit.into()],
    });
    case.state.actions.insert(
        producer.action_key(),
        ActionState {
            builder: producer.instance.builder.id.clone(),
            input: src.into(),
            outputs: vec![gen_unit.into()],
            resolver_entrypoints: vec![src.into()],
            output_digests: BTreeMap::from([(gen_unit.to_owned(), "v1".to_owned())]),
            status: "success".into(),
            ..ActionState::default()
        },
    );
    let mut specs = case.plan.specs.clone();
    specs.push(producer);
    let generated = BTreeSet::from([gen_unit.to_owned()]);
    let mut changed_snapshot = case.old_snapshot.clone();
    changed_snapshot.remove(deleted_unit);
    changed_snapshot.get_mut(lib2).unwrap().digest = "v2".into();
    changed_snapshot.get_mut(src).unwrap().digest = "v2".into();
    let context = case.state.dirty_context(&changed_snapshot);
    let mut diagnostics = cutoff::CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    cutoff::reset_stability_call_count();
    let assessment = cutoff::assess(
        &case.state,
        &specs,
        &context,
        &changed_snapshot,
        &generated,
        &cutoff::DeferralScope::default(),
        &mut diagnostics,
    );
    assert!(assessment.is_none());
    assert!(diagnostics.preflight_skipped);
    assert_eq!(cutoff::stability_call_count(), 1);
    assert_eq!(
        diagnostics
            .evaluate
            .values()
            .map(|c| c.generated_asset)
            .sum::<usize>(),
        1
    );
    assert_eq!(
        diagnostics
            .evaluate
            .values()
            .map(|c| c.deleted_or_appeared)
            .sum::<usize>(),
        0
    );

    // With metrics off the attribution must be just as exact, because
    // the aggregate totals behind the blocked notice are always
    // maintained: the cheap proof falls through here too, and the
    // candidate counts as generated-blocked so the notice fires.
    let mut diagnostics = cutoff::CutoffDiagnostics::default();
    cutoff::reset_stability_call_count();
    let assessment = cutoff::assess(
        &case.state,
        &specs,
        &context,
        &changed_snapshot,
        &generated,
        &cutoff::DeferralScope::default(),
        &mut diagnostics,
    );
    assert!(assessment.is_none());
    assert_eq!(cutoff::stability_call_count(), 1);
    assert_eq!(diagnostics.total_candidates, 1);
    assert_eq!(diagnostics.total_generated_blocked, 1);
    assert_eq!(diagnostics.total_waived, 0);
    assert!(diagnostics.blocked_notice().is_some());
    Ok(())
}

#[test]
fn api_cutoff_generated_asset_stability_inheritance() -> io::Result<()> {
    use super::{cutoff, planning};
    use crate::plan::BuildAction;
    use crate::protocol::ApiFingerprintRecord;
    use crate::snapshot::AssetSnapshot;
    use crate::worker::ApiUnitEvidence;
    use std::sync::Arc;
    let (_temporary, workspace, config, base_snapshot) = planning_fixture(1)?;
    let entry = "app|lib/entry.dart";
    let gen_unit = "app|lib/gen_unit.dart";
    let gen2 = "app|lib/gen2_unit.dart";
    let src = "app|lib/src.dart";
    let lib2 = "app|lib/lib2.dart";
    let data_src = "app|lib/gen_data_src.txt";
    let data_asset = "app|lib/gen_data.json";
    let mut old_snapshot = base_snapshot.clone();
    for asset in [entry, gen_unit, gen2, src, lib2, data_src, data_asset] {
        old_snapshot.insert(
            asset.into(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: "v1".into(),
                size: 2,
            },
        );
    }
    let mut state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "config".into(),
        assets: old_snapshot.clone(),
        ..GraphState::default()
    };
    state.resolver_dep_graph.insert(
        entry.into(),
        vec![gen_unit.into(), gen2.into(), lib2.into()],
    );
    state.resolver_dep_graph.insert(src.into(), vec![]);
    for (asset, fingerprint) in [
        (entry, "f-entry"),
        (gen_unit, "f-gen_unit"),
        (gen2, "f-gen2"),
        (lib2, "f-lib2"),
    ] {
        state.asset_fingerprints.insert(
            asset.into(),
            ApiFingerprintRecord {
                digest: "v1".into(),
                fingerprint: fingerprint.into(),
            },
        );
    }
    let cutoff_set: BTreeSet<String> = ["app:factory".to_owned()].into_iter().collect();
    let plan = planning::create(&workspace, &state, &config, &old_snapshot, &cutoff_set)?;
    let spec = plan
        .specs
        .iter()
        .find(|spec| spec.instance.api_cutoff && spec.input == "app|lib/input_00000.txt")
        .expect("the factory spec on the fixture input opted in")
        .clone();
    state.actions.insert(
        spec.action_key(),
        ActionState {
            builder: spec.instance.builder.id.clone(),
            input: spec.input.clone(),
            outputs: spec.outputs.clone(),
            resolver_entrypoints: vec![entry.into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    // Two producers: src -> gen_unit, and gen_unit -> gen2 (a generated unit
    // feeding another producer, for the cascade). Producers are
    // not themselves opted in: the opted-in builders are the
    // consumers, as in the production shape.
    let producer_instance = plan
        .specs
        .iter()
        .find(|other| !other.instance.api_cutoff)
        .expect("a non-opted-in spec exists")
        .instance
        .clone();
    let producer = Arc::new(BuildAction {
        instance: producer_instance.clone(),
        input: src.into(),
        outputs: vec![gen_unit.into()],
    });
    let producer2 = Arc::new(BuildAction {
        instance: producer_instance,
        input: gen_unit.into(),
        outputs: vec![gen2.into()],
    });
    for producer_spec in [&producer, &producer2] {
        state.actions.insert(
            producer_spec.action_key(),
            ActionState {
                builder: producer_spec.instance.builder.id.clone(),
                input: producer_spec.input.clone(),
                outputs: producer_spec.outputs.clone(),
                resolver_entrypoints: vec![producer_spec.input.clone()],
                status: "success".into(),
                ..ActionState::default()
            },
        );
    }
    // A third producer emits a generated non-Dart asset the first
    // producer reads. It has no API fingerprint record anywhere:
    // byte stability must not require one for an intermediate
    // asset only a producer consumes.
    let datagen = Arc::new(BuildAction {
        instance: producer2.instance.clone(),
        input: data_src.into(),
        outputs: vec![data_asset.into()],
    });
    state.actions.insert(
        datagen.action_key(),
        ActionState {
            builder: datagen.instance.builder.id.clone(),
            input: datagen.input.clone(),
            outputs: datagen.outputs.clone(),
            resolver_entrypoints: vec![data_src.into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    let producer_key = producer.action_key();
    state
        .actions
        .get_mut(&producer_key)
        .expect("producer action recorded")
        .reads = vec![data_asset.into()];
    let mut specs = plan.specs.clone();
    specs.push(producer);
    specs.push(producer2);
    specs.push(datagen);
    let generated: BTreeSet<String> = [gen_unit.to_owned(), gen2.to_owned(), data_asset.to_owned()]
        .into_iter()
        .collect();
    let changed_snapshot = |assets: &[&str]| {
        let mut snapshot = old_snapshot.clone();
        for asset in assets {
            snapshot.get_mut(*asset).expect("unit recorded").digest = "v2".into();
        }
        snapshot
    };
    let assess = |state: &GraphState, snapshot: &crate::snapshot::Snapshot| {
        let context = state.dirty_context(snapshot);
        let mut diagnostics = cutoff::CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let assessment = cutoff::assess(
            state,
            &specs,
            &context,
            snapshot,
            &generated,
            &cutoff::DeferralScope::default(),
            &mut diagnostics,
        );
        (assessment, diagnostics)
    };
    // Only the handwritten lib2 changed: both producers are idle,
    // so the generated units fold with their recorded fingerprints
    // and the candidate is waived when lib2's API is unchanged.
    {
        let snapshot = changed_snapshot(&[lib2]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        let assessment = assessment.expect("stable generated assets keep the candidate");
        assert!(!diagnostics.preflight_skipped);
        assert_eq!(diagnostics.baseline_units, 0);
        let results = BTreeMap::from([(
            lib2.to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-lib2".into()),
                deps: Some(vec![]),
            },
        )]);
        let mut diagnostics = cutoff::CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let evidence = cutoff::evaluate(&state, &assessment, &results, "config", &mut diagnostics);
        assert!(
            evidence.clean_actions.contains(&spec.action_key()),
            "a stable generated part must not block the waiver"
        );
        assert!(evidence.deferred.is_empty());
        assert_eq!(
            diagnostics
                .evaluate
                .values()
                .map(|counts| counts.signature_unchanged)
                .sum::<usize>(),
            1
        );
        assert_eq!(
            diagnostics
                .evaluate
                .values()
                .map(|counts| counts.generated_asset)
                .sum::<usize>(),
            0
        );
    }
    // The first producer's input changed: gen_unit is unstable, gen2
    // cascades, and the preflight skip proves the block.
    {
        let snapshot = changed_snapshot(&[lib2, src]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "an unstable producer must block the candidate"
        );
        assert!(diagnostics.preflight_skipped);
        assert_eq!(
            diagnostics
                .evaluate
                .values()
                .map(|counts| counts.generated_asset)
                .sum::<usize>(),
            1
        );
    }
    // No fingerprint record for the generated unit: unstable.
    {
        let mut state = state.clone();
        state.asset_fingerprints.remove(gen_unit);
        let snapshot = changed_snapshot(&[lib2]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "an unrecorded generated unit must block"
        );
        assert!(diagnostics.preflight_skipped);
    }
    // The producer's resolver closure reaches the changed unit:
    // unstable even though its content channels are clean.
    {
        let mut state = state.clone();
        state
            .resolver_dep_graph
            .insert(src.into(), vec![lib2.into()]);
        let snapshot = changed_snapshot(&[lib2]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "a producer observing the change must block"
        );
        assert!(diagnostics.preflight_skipped);
    }
    // The non-Dart producer's input changed: its output's bytes
    // are unstable, the first producer inherits that, and the
    // waiver is blocked even though the changed file is not a
    // Dart unit in any candidate closure.
    {
        let snapshot = changed_snapshot(&[lib2, data_src]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "a dirty non-Dart producer must block the waiver"
        );
        assert!(diagnostics.preflight_skipped);
    }
    // A changed generated asset is a seed: the candidate observes
    // only gen2, and gen_unit reaches it solely as gen2's producer
    // input, so the seed's instability must propagate to gen2.
    {
        let mut state = state.clone();
        state
            .resolver_dep_graph
            .insert(entry.into(), vec![gen2.into(), lib2.into()]);
        let snapshot = changed_snapshot(&[lib2, gen_unit]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "a changed generated asset must poison its consumers"
        );
        assert!(diagnostics.preflight_skipped);
        assert_eq!(
            diagnostics
                .evaluate
                .values()
                .map(|counts| counts.generated_asset)
                .sum::<usize>(),
            1
        );
    }
    // A producer cycle has no grounding proof: each producer
    // consumes the other's output, neither channel is dirty, and
    // the waiver must still be blocked.
    {
        let mut state = state.clone();
        state
            .actions
            .get_mut(&producer_key)
            .expect("producer action recorded")
            .reads = vec![gen2.into()];
        let snapshot = changed_snapshot(&[lib2]);
        cutoff::reset_stability_call_count();
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "a producer cycle must block the waiver"
        );
        assert!(diagnostics.preflight_skipped);
        assert_eq!(cutoff::stability_call_count(), 0);
    }
    // Cascade isolation: the candidate observes only gen2, and
    // gen_unit reaches it solely as gen2's producer input. Changing
    // gen_unit's producer input must still block, purely through
    // gen2's inherited instability.
    {
        let mut state = state.clone();
        state
            .resolver_dep_graph
            .insert(entry.into(), vec![gen2.into(), lib2.into()]);
        let snapshot = changed_snapshot(&[lib2, src]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "instability must cascade from gen_unit to gen2"
        );
        assert!(diagnostics.preflight_skipped);
        assert_eq!(
            diagnostics
                .evaluate
                .values()
                .map(|counts| counts.generated_asset)
                .sum::<usize>(),
            1
        );
    }
    // The producer observing its own previous output through the
    // input library (the part is a member of the library it is
    // generated from) is a self-reference, not a cascade: the
    // waiver still holds.
    {
        let mut state = state.clone();
        state
            .resolver_dep_graph
            .insert(src.into(), vec![gen_unit.into()]);
        let snapshot = changed_snapshot(&[lib2]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_some(),
            "a producer's self-observation must not block the waiver"
        );
        assert!(!diagnostics.preflight_skipped);
    }
    // State left by a filtered build cannot prove stability.
    {
        let mut state = state.clone();
        state.was_filtered = true;
        let snapshot = changed_snapshot(&[lib2]);
        let (assessment, diagnostics) = assess(&state, &snapshot);
        assert!(
            assessment.is_none(),
            "filtered state must keep generated assets blocking"
        );
        assert!(diagnostics.preflight_skipped);
    }
    // An asset that gains a producer in this build (a checked-in
    // file a new builder now emits) is not stable until that
    // producer is proven idle: a recorded producer reading it
    // inherits its instability even though it was a plain source
    // in the recorded graph.
    {
        let transitioned = "app|lib/transitioned.dart";
        let mut state = state.clone();
        state.assets.insert(
            transitioned.into(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: "v1".into(),
                size: 2,
            },
        );
        state
            .actions
            .get_mut(&producer_key)
            .expect("producer action recorded")
            .reads = vec![data_asset.into(), transitioned.into()];
        let producer_instance = specs
            .iter()
            .find(|other| !other.instance.api_cutoff)
            .expect("a non-opted-in spec exists")
            .instance
            .clone();
        let new_producer = Arc::new(BuildAction {
            instance: producer_instance,
            input: lib2.into(),
            outputs: vec![transitioned.into()],
        });
        let mut specs = specs.clone();
        specs.push(new_producer);
        let mut snapshot = state.assets.clone();
        snapshot.get_mut(lib2).expect("unit recorded").digest = "v2".into();
        let context = state.dirty_context(&snapshot);
        let mut diagnostics = cutoff::CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let assessment = cutoff::assess(
            &state,
            &specs,
            &context,
            &snapshot,
            &generated,
            &cutoff::DeferralScope::default(),
            &mut diagnostics,
        );
        assert!(
            assessment.is_none(),
            "a producer reading an asset that gained a producer must block"
        );
        assert!(diagnostics.preflight_skipped);
    }
    // The same transition blocks at the candidate level: the
    // candidate observes the transitioned asset directly, and its
    // recorded fingerprint (learned while it was a source) must
    // not fold while its new producer is unproven.
    {
        let transitioned = "app|lib/transitioned.dart";
        let mut state = state.clone();
        state.assets.insert(
            transitioned.into(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: "v1".into(),
                size: 2,
            },
        );
        state.asset_fingerprints.insert(
            transitioned.into(),
            ApiFingerprintRecord {
                digest: "v1".into(),
                fingerprint: "f-transitioned".into(),
            },
        );
        state.resolver_dep_graph.insert(
            entry.into(),
            vec![
                gen_unit.into(),
                gen2.into(),
                lib2.into(),
                transitioned.into(),
            ],
        );
        let producer_instance = specs
            .iter()
            .find(|other| !other.instance.api_cutoff)
            .expect("a non-opted-in spec exists")
            .instance
            .clone();
        let new_producer = Arc::new(BuildAction {
            instance: producer_instance,
            input: lib2.into(),
            outputs: vec![transitioned.into()],
        });
        let mut specs = specs.clone();
        specs.push(new_producer);
        let mut snapshot = state.assets.clone();
        snapshot.get_mut(lib2).expect("unit recorded").digest = "v2".into();
        let context = state.dirty_context(&snapshot);
        let mut diagnostics = cutoff::CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let assessment = cutoff::assess(
            &state,
            &specs,
            &context,
            &snapshot,
            &generated,
            &cutoff::DeferralScope::default(),
            &mut diagnostics,
        );
        assert!(
            assessment.is_none(),
            "an observed asset that gained a producer must block"
        );
        assert!(diagnostics.preflight_skipped);
    }
    Ok(())
}

const CUTOFF_SOURCE: &str = "app|lib/source.dart";
const CUTOFF_PART: &str = "app|lib/source.g.dart";

struct DeferredCutoffFixture {
    temporary: TemporaryWorkspace,
    workspace: Workspace,
    builders: Vec<ConfiguredBuilder>,
    specs: Vec<BuildSpec>,
    state: GraphState,
    snapshot: crate::snapshot::Snapshot,
}

impl DeferredCutoffFixture {
    fn new(consumers: usize) -> io::Result<Self> {
        let temporary = TemporaryWorkspace::new()?;
        let workspace = Workspace::load(temporary.0.clone())?;
        let producer = configured_builder("app:partgen", "app:default", 0, 0);
        let consumer = configured_builder("app:summary", "app:default", 0, 2);
        let mut specs = vec![build_spec(&producer, CUTOFF_SOURCE, &[CUTOFF_PART])];
        for index in 0..consumers {
            let input = format!("app|lib/consumer{index}.dart");
            let output = format!("app|lib/consumer{index}.txt");
            let mut spec = build_spec(&consumer, &input, &[&output]);
            Arc::get_mut(&mut Arc::get_mut(&mut spec).unwrap().instance)
                .unwrap()
                .api_cutoff = true;
            specs.push(spec);
        }
        let mut state = GraphState {
            schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
            config_digest: "config".into(),
            resolver_dep_graph: BTreeMap::from([(CUTOFF_SOURCE.into(), vec![CUTOFF_PART.into()])]),
            ..GraphState::default()
        };
        for spec in &specs {
            for asset in std::iter::once(&spec.input).chain(&spec.outputs) {
                let path = workspace.path_for_asset(asset)?;
                fs::write(path, asset)?;
                state.assets.insert(
                    asset.clone(),
                    crate::snapshot::AssetSnapshot {
                        stamp: None,
                        exists: true,
                        digest: crate::digest::digest_bytes(asset.as_bytes()),
                        size: asset.len() as u64,
                    },
                );
            }
            state.actions.insert(
                spec.action_key(),
                ActionState {
                    builder: spec.instance.builder.id.clone(),
                    input: spec.input.clone(),
                    status: "success".into(),
                    outputs: spec.outputs.clone(),
                    output_digests: spec
                        .outputs
                        .iter()
                        .map(|asset| (asset.clone(), state.assets[asset].digest.clone()))
                        .collect(),
                    resolver_entrypoints: spec
                        .instance
                        .api_cutoff
                        .then(|| CUTOFF_SOURCE.to_owned())
                        .into_iter()
                        .collect(),
                    ..ActionState::default()
                },
            );
        }
        state.asset_fingerprints.insert(
            CUTOFF_SOURCE.into(),
            crate::protocol::ApiFingerprintRecord {
                digest: crate::digest::bare_digest(&state.assets[CUTOFF_SOURCE].digest).into(),
                fingerprint: "source-api".into(),
            },
        );
        let mut snapshot = state.assets.clone();
        fs::write(workspace.path_for_asset(CUTOFF_SOURCE)?, "changed body")?;
        snapshot.get_mut(CUTOFF_SOURCE).unwrap().digest =
            crate::digest::digest_bytes(b"changed body");
        Ok(Self {
            temporary,
            workspace,
            builders: vec![producer, consumer],
            specs,
            state,
            snapshot,
        })
    }

    fn same_phase(id: &str) -> io::Result<Self> {
        let mut fixture = Self::new(1)?;
        let builder = configured_builder(id, "app:default", 0, 2);
        let producer = build_spec(&builder, CUTOFF_SOURCE, &[CUTOFF_PART]);
        let mut record = fixture
            .state
            .actions
            .remove(&fixture.specs[0].action_key())
            .unwrap();
        record.builder = id.into();
        fixture.state.actions.insert(producer.action_key(), record);
        fixture.specs[0] = producer;
        fixture.builders[0] = builder;
        if id == "app:summary" {
            fixture.builders.remove(0);
        }
        Ok(fixture)
    }

    fn assess(
        &self,
        scope: &super::cutoff::DeferralScope<'_>,
        metrics: bool,
    ) -> (
        Option<super::cutoff::Assessment>,
        super::cutoff::CutoffDiagnostics,
    ) {
        let mut diagnostics = super::cutoff::CutoffDiagnostics {
            enabled: metrics,
            ..Default::default()
        };
        let assessment = super::cutoff::assess(
            &self.state,
            &self.specs,
            &self.state.dirty_context(&self.snapshot),
            &self.snapshot,
            &self.state.recorded_generated_assets(),
            scope,
            &mut diagnostics,
        );
        (assessment, diagnostics)
    }

    fn answers(&self) -> BTreeMap<String, crate::worker::ApiUnitEvidence> {
        BTreeMap::from([
            (
                CUTOFF_SOURCE.into(),
                crate::worker::ApiUnitEvidence {
                    fingerprint: Some("source-api".into()),
                    deps: Some(self.state.resolver_dep_graph[CUTOFF_SOURCE].clone()),
                },
            ),
            (
                CUTOFF_PART.into(),
                crate::worker::ApiUnitEvidence {
                    fingerprint: Some("part-api".into()),
                    deps: Some(Vec::new()),
                },
            ),
        ])
    }

    fn analyze(
        &self,
        evidence: &super::cutoff::CutoffEvidence,
    ) -> io::Result<super::dirty::DirtyPlan> {
        let config = dirty_test_config(&self.builders);
        let plan = super::planning::PlannedActions {
            specs: self.specs.clone(),
            expected_outputs: self
                .specs
                .iter()
                .flat_map(|spec| spec.outputs.iter().cloned())
                .collect(),
            shared_libraries: super::shared_parts::SharedLibraryPlan::new(
                &self.specs,
                &self.builders,
            ),
            generated_output_locations: BTreeMap::new(),
            visibility: crate::visibility::AssetVisibility::from_specs(
                &self.specs,
                &self.state,
                &config,
            ),
        };
        super::dirty::analyze_with_metrics(
            &self.workspace,
            &self.state,
            &config,
            "config",
            &self.snapshot,
            &plan,
            &BTreeSet::new(),
            &mut crate::metrics::FilesystemMetrics::default(),
            Some(evidence),
            &self.state.dirty_context(&self.snapshot),
            true,
            None,
        )
    }
}

#[test]
fn api_cutoff_deferrable_candidates_share_a_verified_baseline_query() -> io::Result<()> {
    use super::cutoff::evaluate;
    let mut fixture = DeferredCutoffFixture::new(2)?;
    for metrics in [false, true] {
        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), metrics);
        let assessment = assessment.expect("a conditional proof requires preflight");
        assert_eq!(diagnostics.baseline_units, 1);
        assert_eq!(
            assessment.query,
            [
                (
                    CUTOFF_SOURCE.into(),
                    fixture.snapshot[CUTOFF_SOURCE].digest.clone()
                ),
                (
                    CUTOFF_PART.into(),
                    fixture.state.assets[CUTOFF_PART].digest.clone()
                ),
            ]
        );
        let valid = fixture.answers();
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &valid,
            "config",
            &mut diagnostics,
        );
        assert_eq!(evidence.deferred.len(), 2);
        assert!(evidence.clean_actions.is_empty());
        if metrics {
            assert_eq!(diagnostics.assess["app:summary"].potentially_deferrable, 2);
            assert_eq!(diagnostics.evaluate["app:summary"].deferred, 2);
        }
        for case in [
            "missing",
            "unverified",
            "no edges",
            "unbound dependency",
            "handwritten API",
            "refreshed closure",
        ] {
            let mut answers = valid.clone();
            match case {
                "missing" => {
                    answers.remove(CUTOFF_PART);
                }
                "unverified" => answers.get_mut(CUTOFF_PART).unwrap().fingerprint = None,
                "no edges" => answers.get_mut(CUTOFF_PART).unwrap().deps = None,
                "unbound dependency" => {
                    answers.get_mut(CUTOFF_PART).unwrap().deps =
                        Some(vec!["app|lib/unknown.dart".into()])
                }
                "handwritten API" => {
                    answers.get_mut(CUTOFF_SOURCE).unwrap().fingerprint = Some("changed-api".into())
                }
                "refreshed closure" => answers
                    .get_mut(CUTOFF_SOURCE)
                    .unwrap()
                    .deps
                    .as_mut()
                    .unwrap()
                    .push("app|lib/unclassified.dart".into()),
                _ => unreachable!(),
            }
            let evidence = evaluate(
                &fixture.state,
                &assessment,
                &answers,
                "config",
                &mut diagnostics,
            );
            assert!(evidence.deferred.is_empty(), "{case}");
            assert!(evidence.clean_actions.is_empty(), "{case}");
        }
    }
    let original = fixture.specs[0].clone();
    for build_to in [BuildTo::Source, BuildTo::Cache] {
        for phase in [2, 3] {
            let mut configured = fixture.builders[0].clone();
            configured.phase = phase;
            Arc::make_mut(&mut configured.definition).build_to = build_to;
            fixture.specs[0] = build_spec(&configured, CUTOFF_SOURCE, &[CUTOFF_PART]);
            let record = fixture
                .state
                .actions
                .remove(&original.action_key())
                .unwrap();
            fixture
                .state
                .actions
                .insert(fixture.specs[0].action_key(), record);
            let (assessment, diagnostics) = fixture.assess(&Default::default(), true);
            assert!(assessment.is_none(), "{build_to:?}, phase {phase}");
            assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 2);
            let record = fixture
                .state
                .actions
                .remove(&fixture.specs[0].action_key())
                .unwrap();
            fixture.state.actions.insert(original.action_key(), record);
        }
    }
    fixture.specs[0] = original;
    for metrics in [false, true] {
        let record = fixture
            .state
            .actions
            .get_mut(&fixture.specs[0].action_key())
            .unwrap();
        record
            .output_digests
            .insert(CUTOFF_PART.into(), "disagrees".into());
        assert!(fixture.assess(&Default::default(), metrics).0.is_none());
    }
    Ok(())
}

#[test]
fn api_cutoff_assess_and_evaluate_edge_cases() -> io::Result<()> {
    use super::cutoff::evaluate;
    use crate::protocol::ApiFingerprintRecord;
    use crate::snapshot::AssetSnapshot;
    use crate::worker::ApiUnitEvidence;

    // Immediate candidate whose refreshed closure newly reaches a conditional
    // (may_run) generated asset is blocked under generated_asset.
    {
        let mut fixture = DeferredCutoffFixture::new(2)?;
        let other_source = "app|lib/other_source.dart";
        let old_digest = crate::digest::digest_bytes(b"other-old");
        let new_digest = crate::digest::digest_bytes(b"other-new");
        fixture.state.assets.insert(
            other_source.into(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: old_digest.clone(),
                size: 9,
            },
        );
        fixture.snapshot.insert(
            other_source.into(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: new_digest,
                size: 9,
            },
        );
        fixture.state.asset_fingerprints.insert(
            other_source.into(),
            ApiFingerprintRecord {
                digest: crate::digest::bare_digest(&old_digest).into(),
                fingerprint: "other-api".into(),
            },
        );
        fixture
            .state
            .resolver_dep_graph
            .insert(other_source.into(), Vec::new());
        let consumer0_key = fixture.specs[1].action_key();
        let consumer1_key = fixture.specs[2].action_key();
        fixture
            .state
            .actions
            .get_mut(&consumer1_key)
            .unwrap()
            .resolver_entrypoints = vec![other_source.into()];

        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
        let assessment = assessment.expect("both candidates require preflight");
        assert_eq!(diagnostics.assess["app:summary"].candidates, 2);
        assert_eq!(diagnostics.assess["app:summary"].potentially_deferrable, 1);
        let mut answers = fixture.answers();
        answers.insert(
            other_source.into(),
            ApiUnitEvidence {
                fingerprint: Some("other-api".into()),
                deps: Some(vec![CUTOFF_PART.into()]),
            },
        );
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        assert_eq!(evidence.deferred.len(), 1);
        assert!(evidence.deferred.contains_key(&consumer0_key));
        assert!(evidence.clean_actions.is_empty());
        assert_eq!(diagnostics.evaluate["app:summary"].deferred, 1);
        assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 1);
        assert_eq!(diagnostics.evaluate["app:summary"].signature_changed, 0);
    }

    // A refreshed closure adding a generated asset that already has a bound
    // fingerprint still blocks under generated_asset rather than missing_evidence.
    {
        let mut fixture = DeferredCutoffFixture::new(1)?;
        let idle_input = "app|lib/idle.dart";
        let extra_gen = "app|lib/idle.g.dart";
        let idle_builder = configured_builder("app:idle", "app:default", 0, 0);
        let idle_spec = build_spec(&idle_builder, idle_input, &[extra_gen]);
        for asset in [idle_input, extra_gen] {
            let digest = crate::digest::digest_bytes(asset.as_bytes());
            let entry = AssetSnapshot {
                stamp: None,
                exists: true,
                digest: digest.clone(),
                size: asset.len() as u64,
            };
            fixture.state.assets.insert(asset.into(), entry.clone());
            fixture.snapshot.insert(asset.into(), entry);
            fixture.state.asset_fingerprints.insert(
                asset.into(),
                ApiFingerprintRecord {
                    digest: crate::digest::bare_digest(&digest).into(),
                    fingerprint: format!("fp-{asset}"),
                },
            );
        }
        fixture.state.actions.insert(
            idle_spec.action_key(),
            ActionState {
                builder: idle_builder.definition.id.clone(),
                input: idle_input.into(),
                status: "success".into(),
                outputs: vec![extra_gen.into()],
                output_digests: BTreeMap::from([(
                    extra_gen.into(),
                    fixture.state.assets[extra_gen].digest.clone(),
                )]),
                ..Default::default()
            },
        );
        fixture.builders.push(idle_builder);
        fixture.specs.push(idle_spec);

        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
        let assessment = assessment.expect("preflight runs");
        let mut answers = fixture.answers();
        answers
            .get_mut(CUTOFF_SOURCE)
            .unwrap()
            .deps
            .as_mut()
            .unwrap()
            .push(extra_gen.into());
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        assert!(evidence.deferred.is_empty());
        assert!(evidence.clean_actions.is_empty());
        assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 1);
        assert_eq!(diagnostics.evaluate["app:summary"].missing_evidence, 0);
        assert_eq!(diagnostics.evaluate["app:summary"].signature_changed, 0);
    }

    // Baseline edge comparison is set-based: reordered multiple edges verify,
    // while a missing edge rejects the baseline.
    {
        let mut fixture = DeferredCutoffFixture::new(1)?;
        let consumer_key = fixture.specs[1].action_key();
        let dep_a = "app|lib/dep_a.dart";
        let dep_b = "app|lib/dep_b.dart";
        for asset in [dep_a, dep_b] {
            let digest = crate::digest::digest_bytes(asset.as_bytes());
            let entry = AssetSnapshot {
                stamp: None,
                exists: true,
                digest: digest.clone(),
                size: asset.len() as u64,
            };
            fixture.state.assets.insert(asset.into(), entry.clone());
            fixture.snapshot.insert(asset.into(), entry);
            fixture.state.asset_fingerprints.insert(
                asset.into(),
                ApiFingerprintRecord {
                    digest: crate::digest::bare_digest(&digest).into(),
                    fingerprint: format!("fp-{asset}"),
                },
            );
        }
        fixture
            .state
            .resolver_dep_graph
            .insert(CUTOFF_PART.into(), vec![dep_a.into(), dep_b.into()]);

        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
        let assessment = assessment.expect("baseline query required");
        assert_eq!(diagnostics.baseline_units, 1);
        let mut answers = fixture.answers();
        answers.get_mut(CUTOFF_PART).unwrap().deps = Some(vec![dep_b.into(), dep_a.into()]);
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        assert!(evidence.deferred.contains_key(&consumer_key));
        assert_eq!(diagnostics.evaluate["app:summary"].deferred, 1);
        assert_eq!(diagnostics.evaluate["app:summary"].unanswered_unit, 0);

        answers.get_mut(CUTOFF_PART).unwrap().deps = Some(vec![dep_b.into()]);
        let mut missing_edge_diag = super::cutoff::CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let rejected = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut missing_edge_diag,
        );
        assert!(rejected.deferred.is_empty());
        assert_eq!(missing_edge_diag.evaluate["app:summary"].unanswered_unit, 1);
    }

    // Two earlier producers defer with two obligations. An unranked
    // same-phase slot rejects the candidate all-or-nothing.
    {
        let mut fixture = DeferredCutoffFixture::new(1)?;
        let consumer_key = fixture.specs[1].action_key();
        let second_part = "app|lib/second.g.dart";
        let mut second_builder = configured_builder("app:secondgen", "app:default", 0, 1);
        let second_spec = build_spec(&second_builder, CUTOFF_SOURCE, &[second_part]);
        let digest = crate::digest::digest_bytes(second_part.as_bytes());
        let entry = AssetSnapshot {
            stamp: None,
            exists: true,
            digest: digest.clone(),
            size: second_part.len() as u64,
        };
        fixture
            .state
            .assets
            .insert(second_part.into(), entry.clone());
        fixture.snapshot.insert(second_part.into(), entry);
        fixture
            .state
            .resolver_dep_graph
            .get_mut(CUTOFF_SOURCE)
            .unwrap()
            .push(second_part.into());
        let second_record = ActionState {
            builder: second_builder.definition.id.clone(),
            input: CUTOFF_SOURCE.into(),
            status: "success".into(),
            outputs: vec![second_part.into()],
            output_digests: BTreeMap::from([(second_part.into(), digest)]),
            ..Default::default()
        };
        fixture
            .state
            .actions
            .insert(second_spec.action_key(), second_record.clone());
        fixture.specs.push(second_spec.clone());

        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
        let assessment = assessment.expect("both earlier producers allow deferral");
        assert_eq!(diagnostics.baseline_units, 2);
        let mut answers = fixture.answers();
        answers.insert(
            second_part.into(),
            ApiUnitEvidence {
                fingerprint: Some("second-part-api".into()),
                deps: Some(Vec::new()),
            },
        );
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        let obligations = &evidence.deferred[&consumer_key].obligations;
        assert_eq!(obligations.len(), 2);
        assert!(
            obligations
                .iter()
                .any(|o| o.producer == fixture.specs[0].action_key() && o.asset == CUTOFF_PART)
        );
        assert!(
            obligations
                .iter()
                .any(|o| o.producer == second_spec.action_key() && o.asset == second_part)
        );

        // Move the second producer into the consumer's phase: all-or-nothing rejection.
        fixture.state.actions.remove(&second_spec.action_key());
        fixture.specs.pop();
        second_builder.phase = 2;
        let same_phase_spec = build_spec(&second_builder, CUTOFF_SOURCE, &[second_part]);
        fixture
            .state
            .actions
            .insert(same_phase_spec.action_key(), second_record);
        fixture.specs.push(same_phase_spec);
        let (assessment, diagnostics) = fixture.assess(&Default::default(), true);
        assert!(assessment.is_none());
        assert!(diagnostics.preflight_skipped);
        assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 1);
    }

    // A may_run asset with an already-bound fingerprint record defers without
    // issuing a baseline query (baseline_units == 0).
    {
        let mut fixture = DeferredCutoffFixture::new(1)?;
        let consumer_key = fixture.specs[1].action_key();
        fixture.state.asset_fingerprints.insert(
            CUTOFF_PART.into(),
            ApiFingerprintRecord {
                digest: crate::digest::bare_digest(&fixture.state.assets[CUTOFF_PART].digest)
                    .into(),
                fingerprint: "part-api".into(),
            },
        );
        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
        let assessment = assessment.expect("handwritten change still requires preflight");
        assert_eq!(diagnostics.baseline_units, 0);
        assert_eq!(
            assessment.query,
            [(
                CUTOFF_SOURCE.into(),
                fixture.snapshot[CUTOFF_SOURCE].digest.clone(),
            )]
        );
        let mut answers = fixture.answers();
        answers.remove(CUTOFF_PART);
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        assert!(evidence.clean_actions.is_empty());
        assert_eq!(evidence.deferred.len(), 1);
        assert_eq!(evidence.deferred[&consumer_key].obligations.len(), 1);
        assert_eq!(diagnostics.evaluate["app:summary"].deferred, 1);
    }

    Ok(())
}

#[test]
fn api_cutoff_defers_only_verified_leaves() -> io::Result<()> {
    let mut fixture = DeferredCutoffFixture::new(1)?;
    let leaf = fixture.specs[1].clone();
    let output = &leaf.outputs[0];
    let root = "app|lib/later_root.dart";
    let mut later = configured_builder("app:later", "app:default", 0, 3);
    fixture
        .state
        .resolver_dep_graph
        .insert(root.into(), vec![output.clone()]);
    for channel in [
        "primary",
        "optional primary",
        "post-process primary",
        "skipped primary",
        "direct",
        "resolver",
        "transitive resolver",
        "resolver content",
        "entrypoint",
        "glob",
        "hidden glob",
    ] {
        later.phase = if channel == "hidden glob" { 2 } else { 3 };
        let def = Arc::make_mut(&mut later.definition);
        def.is_optional = channel == "optional primary";
        def.kind = if channel == "post-process primary" {
            BuilderKind::PostProcess
        } else {
            BuilderKind::Normal
        };
        let primary = if channel.ends_with("primary") {
            output
        } else {
            root
        };
        let downstream = build_spec(&later, primary, &[]);
        let key = downstream.action_key();
        let mut action = ActionState {
            input: primary.into(),
            ..Default::default()
        };
        match channel {
            "skipped primary" => action.status = "skipped_missing_input".into(),
            "direct" => action.reads.push(output.clone()),
            "resolver" => action.resolver_reads.push(output.clone()),
            "transitive resolver" => action.resolver_reads.push(root.into()),
            "resolver content" => action.resolver_content_reads.push(output.clone()),
            "entrypoint" => action.resolver_entrypoints.push(root.into()),
            "glob" | "hidden glob" => action.glob_reads.push(crate::protocol::GlobRead {
                package: "app".into(),
                pattern: "lib/consumer*.txt".into(),
            }),
            _ => {}
        }
        if !channel.ends_with("primary") || channel == "skipped primary" {
            fixture.state.actions.insert(key.clone(), action);
        }
        fixture.specs.push(downstream);
        let (assessment, diagnostics) = fixture.assess(&Default::default(), true);
        assert_eq!(assessment.is_some(), channel == "hidden glob", "{channel}");
        assert_eq!(
            diagnostics.assess["app:summary"].non_leaf,
            usize::from(channel != "hidden glob"),
            "{channel}"
        );
        fixture.state.actions.remove(&key);
        fixture.specs.pop();
    }

    let committed_leaf = fixture.state.actions[&leaf.action_key()].clone();
    for case in ["candidate shared part", "candidate extra recorded output"] {
        let mut action = committed_leaf.clone();
        match case {
            "candidate shared part" => {
                action.shared_part = Some(crate::shared_library::SharedContribution {
                    header: "part of '../consumer0.dart';\n".into(),
                    imports: String::new(),
                    source: "const shared = 1;\n".into(),
                });
            }
            "candidate extra recorded output" => {
                action.outputs.push("app|lib/consumer0.extra.txt".into());
            }
            _ => unreachable!(),
        }
        fixture.state.actions.insert(leaf.action_key(), action);
        let (assessment, diagnostics) = fixture.assess(&Default::default(), true);
        assert!(assessment.is_none(), "{case}");
        assert_eq!(diagnostics.assess["app:summary"].non_leaf, 1, "{case}");
    }
    fixture
        .state
        .actions
        .insert(leaf.action_key(), committed_leaf);

    // A transitive same-slot resolver observation makes the first
    // candidate a non-leaf even though its output is phase-hidden.
    let mut terminal = build_spec(&fixture.builders[1], root, &[]);
    Arc::get_mut(&mut Arc::get_mut(&mut terminal).unwrap().instance)
        .unwrap()
        .api_cutoff = true;
    let terminal_key = terminal.action_key();
    fixture.state.actions.insert(
        terminal_key.clone(),
        ActionState {
            input: terminal.input.clone(),
            status: "success".into(),
            resolver_entrypoints: vec![root.into(), CUTOFF_SOURCE.into()],
            ..Default::default()
        },
    );
    fixture.specs.push(terminal);
    let mut answers = fixture.answers();
    for (asset, deps, fp) in [
        (root, vec![output.clone()], "root-api"),
        (output.as_str(), vec![], "middle-api"),
    ] {
        let digest = fixture
            .state
            .assets
            .get(asset)
            .map(|asset| asset.digest.clone())
            .unwrap_or_else(|| "root-digest".into());
        fixture
            .state
            .assets
            .entry(asset.into())
            .or_insert(crate::snapshot::AssetSnapshot {
                stamp: None,
                digest: digest.clone(),
                exists: true,
                size: 1,
            });
        fixture
            .snapshot
            .insert(asset.into(), fixture.state.assets[asset].clone());
        fixture.state.asset_fingerprints.insert(
            asset.into(),
            crate::protocol::ApiFingerprintRecord {
                digest: crate::digest::bare_digest(&digest).into(),
                fingerprint: fp.into(),
            },
        );
        answers.insert(
            asset.into(),
            crate::worker::ApiUnitEvidence {
                fingerprint: Some(fp.into()),
                deps: Some(deps),
            },
        );
    }
    let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
    let assessment = assessment.expect("the terminal action can defer");
    let evidence = super::cutoff::evaluate(
        &fixture.state,
        &assessment,
        &answers,
        "config",
        &mut diagnostics,
    );
    assert!(!evidence.deferred.contains_key(&leaf.action_key()));
    assert!(
        evidence.deferred[&terminal_key]
            .obligations
            .iter()
            .any(|obligation| obligation.producer == leaf.action_key())
    );
    Ok(())
}

#[test]
fn api_cutoff_deferral_holds_only_the_obligated_resolver_impact() -> io::Result<()> {
    let mut fixture = DeferredCutoffFixture::new(1)?;
    let key = fixture.specs[1].action_key();
    let producer = fixture.specs[0].clone();
    let (assessment, mut diagnostics) = fixture.assess(&Default::default(), false);
    let mut evidence = super::cutoff::evaluate(
        &fixture.state,
        &assessment.unwrap(),
        &fixture.answers(),
        "config",
        &mut diagnostics,
    );
    let pending = fixture.analyze(&evidence)?;
    assert_eq!(pending.dirty.len(), 1);
    assert!(pending.pending.contains_key(&key));
    let committed = fixture.state.actions[&key].clone();
    for channel in [
        "direct",
        "primary",
        "glob",
        "removed",
        "unlisted producer",
        "same producer extra output",
        "same producer trailing output",
    ] {
        fixture.state.actions.insert(key.clone(), committed.clone());
        let action = fixture.state.actions.get_mut(&key).unwrap();
        let mut analysis_key = key.clone();
        match channel {
            "direct" => action.reads.push(CUTOFF_PART.into()),
            "primary" => {
                let previous = &fixture.specs[1];
                let spec = Arc::new(BuildAction {
                    instance: previous.instance.clone(),
                    input: CUTOFF_PART.into(),
                    outputs: previous.outputs.clone(),
                });
                analysis_key = spec.action_key();
                fixture.specs[1] = spec;
                let mut record = fixture.state.actions.remove(&key).unwrap();
                record.input = CUTOFF_PART.into();
                fixture.state.actions.insert(analysis_key.clone(), record);
                let mut proof = evidence.deferred.remove(&key).unwrap();
                proof.spec = fixture.specs[1].clone();
                evidence.deferred.insert(analysis_key.clone(), proof);
            }
            "glob" => action.glob_reads.push(crate::protocol::GlobRead {
                package: "app".into(),
                pattern: "lib/*.g.dart".into(),
            }),
            "removed" => {
                let mut dirty = vec![producer.clone()];
                expand_dirty_dependents_with_removed(
                    &mut dirty,
                    &fixture.specs,
                    &fixture.state,
                    &[(CUTOFF_PART.into(), 0, BuilderKind::Normal)],
                    Some(&evidence),
                );
                assert!(dirty.iter().any(|spec| spec.action_key() == key));
                continue;
            }
            "unlisted producer" => {
                let other = configured_builder("app:other", "app:default", 0, 0);
                let output = "app|lib/other.g.dart";
                fixture
                    .specs
                    .push(build_spec(&other, CUTOFF_SOURCE, &[output]));
                fixture
                    .state
                    .resolver_dep_graph
                    .get_mut(CUTOFF_SOURCE)
                    .unwrap()
                    .push(output.into());
            }
            "same producer extra output" | "same producer trailing output" => {
                // Include a second output that sorts after CUTOFF_PART so the
                // obligated output walks CUTOFF_SOURCE first and tests per-output
                // ancestor clearing within one producer's impact loop.
                let extra = if channel == "same producer extra output" {
                    "app|lib/source.extra.g.dart"
                } else {
                    "app|lib/source.z.g.dart"
                };
                fixture.specs[0] =
                    build_spec(&fixture.builders[0], CUTOFF_SOURCE, &[CUTOFF_PART, extra]);
                fixture
                    .state
                    .resolver_dep_graph
                    .get_mut(CUTOFF_SOURCE)
                    .unwrap()
                    .push(extra.into());
            }
            _ => unreachable!(),
        }
        let plan = fixture.analyze(&evidence)?;
        assert!(plan.pending.is_empty(), "{channel}");
        assert!(
            plan.dirty
                .iter()
                .any(|spec| spec.action_key() == analysis_key),
            "{channel}"
        );
        assert_eq!(plan.other_dirty, ["app:summary"], "{channel}");
        match channel {
            "primary" => {
                let mut proof = evidence.deferred.remove(&analysis_key).unwrap();
                let instance = fixture.specs[1].instance.clone();
                fixture.specs[1] = Arc::new(BuildAction {
                    instance,
                    input: committed.input.clone(),
                    outputs: committed.outputs.clone(),
                });
                proof.spec = fixture.specs[1].clone();
                evidence.deferred.insert(key.clone(), proof);
                fixture.state.actions.remove(&analysis_key);
            }
            "unlisted producer" => {
                fixture.specs.pop();
                fixture
                    .state
                    .resolver_dep_graph
                    .get_mut(CUTOFF_SOURCE)
                    .unwrap()
                    .pop();
            }
            "same producer extra output" | "same producer trailing output" => {
                fixture.specs[0] = producer.clone();
                fixture
                    .state
                    .resolver_dep_graph
                    .get_mut(CUTOFF_SOURCE)
                    .unwrap()
                    .pop();
            }
            _ => {}
        }
    }
    Ok(())
}

#[test]
fn api_cutoff_deferral_respects_shared_parts_per_action() -> io::Result<()> {
    use super::cutoff::{DeferralScope, evaluate};
    use super::shared_parts::{SharedLibraryPlan, part_id};
    use crate::protocol::ApiFingerprintRecord;
    use crate::snapshot::AssetSnapshot;

    let owner = "app|lib/owner.dart";
    let part = part_id(owner).unwrap();
    for case in [
        "unrelated same builder",
        "old part",
        "new part",
        "old owner",
        "new owner",
        "owner root",
        "generated owner root",
        "primary owner",
        "primary part",
        "declared owner",
        "recorded part",
        "contributor candidate",
        "contributor producer",
    ] {
        let mut fixture = DeferredCutoffFixture::new(1)?;
        let mut shared = fixture.builders[0].clone();
        Arc::make_mut(&mut shared.definition).adds_to_library = true;
        let planned_owner = if case == "contributor producer" {
            CUTOFF_SOURCE
        } else {
            owner
        };
        let shared_part = part_id(planned_owner).unwrap();
        let owner_spec = if case == "contributor producer" {
            let spec = build_spec(&shared, CUTOFF_SOURCE, &[CUTOFF_PART, &shared_part]);
            fixture.specs[0] = spec.clone();
            spec
        } else {
            let spec = build_spec(&shared, owner, &[&part]);
            fixture.specs.push(spec.clone());
            spec
        };
        if case == "generated owner root" {
            let upstream = configured_builder("app:upstream", "app:default", 0, 0);
            fixture
                .specs
                .push(build_spec(&upstream, "app|lib/owner.seed", &[owner]));
        }
        for asset in [owner, &part] {
            fixture.state.assets.insert(
                asset.into(),
                AssetSnapshot {
                    stamp: None,
                    exists: true,
                    digest: "shared-digest".into(),
                    size: 1,
                },
            );
            fixture
                .snapshot
                .insert(asset.into(), fixture.state.assets[asset].clone());
            fixture.state.asset_fingerprints.insert(
                asset.into(),
                ApiFingerprintRecord {
                    digest: "shared-digest".into(),
                    fingerprint: "shared-api".into(),
                },
            );
        }

        let original = &fixture.specs[1];
        let mut record = fixture
            .state
            .actions
            .remove(&original.action_key())
            .unwrap();
        let mut configured = fixture.builders[1].clone();
        let mut input = original.input.as_str();
        let mut outputs: Vec<_> = original.outputs.iter().map(String::as_str).collect();
        match case {
            "old part" => fixture
                .state
                .resolver_dep_graph
                .get_mut(CUTOFF_SOURCE)
                .unwrap()
                .push(part.clone()),
            "old owner" => fixture
                .state
                .resolver_dep_graph
                .get_mut(CUTOFF_SOURCE)
                .unwrap()
                .push(owner.into()),
            "owner root" | "generated owner root" => record.resolver_entrypoints.push(owner.into()),
            "primary owner" | "primary part" => {
                input = if case == "primary owner" {
                    owner
                } else {
                    &part
                };
                record.input = input.into();
            }
            "declared owner" => outputs.push(owner),
            "recorded part" => record.outputs.push(part.clone()),
            "contributor candidate" => {
                Arc::make_mut(&mut configured.definition).adds_to_library = true
            }
            _ => {}
        }
        let mut candidate = build_spec(&configured, input, &outputs);
        Arc::get_mut(&mut Arc::get_mut(&mut candidate).unwrap().instance)
            .unwrap()
            .api_cutoff = true;
        let key = candidate.action_key();
        fixture.state.actions.insert(key.clone(), record);
        fixture.specs[1] = candidate;
        let shared_plan = SharedLibraryPlan::new(&fixture.specs, &fixture.builders);
        let (assets, contributors) = shared_plan.cutoff_scope();
        assert!(assets.contains(planned_owner), "{case}");
        assert!(assets.contains(shared_part.as_str()), "{case}");
        assert!(
            contributors.contains(owner_spec.action_key().as_str()),
            "{case}"
        );
        let (assessment, mut diagnostics) = fixture.assess(
            &DeferralScope {
                shared_libraries: Some(&shared_plan),
                ..Default::default()
            },
            true,
        );
        let mut answers = fixture.answers();
        if case == "old part" || case == "old owner" {
            answers
                .get_mut(CUTOFF_SOURCE)
                .unwrap()
                .deps
                .as_mut()
                .unwrap()
                .pop();
        }
        if case == "new part" || case == "new owner" {
            answers
                .get_mut(CUTOFF_SOURCE)
                .unwrap()
                .deps
                .as_mut()
                .unwrap()
                .push(if case == "new part" {
                    part.clone()
                } else {
                    owner.into()
                });
        }
        let deferred = assessment.is_some_and(|assessment| {
            let evidence = evaluate(
                &fixture.state,
                &assessment,
                &answers,
                "config",
                &mut diagnostics,
            );
            assert!(evidence.clean_actions.is_empty(), "{case}");
            if case == "new owner" {
                assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 1);
            }
            evidence.deferred.contains_key(&key)
        });
        assert_eq!(deferred, case == "unrelated same builder", "{case}");
    }
    Ok(())
}

#[test]
fn api_cutoff_replay_seeds_survive_replacement_of_dirty_actions() -> io::Result<()> {
    use super::dirty::replay_after_source_edits;

    let mut fixture = DeferredCutoffFixture::new(1)?;
    let first_owner = "app|lib/first_owner.dart";
    let second_owner = "app|lib/second_owner.dart";
    let read_root = "app|lib/read_root.dart";
    let summary = fixture.specs[1].clone();
    let watched_output = &summary.outputs[0];
    let action = fixture
        .state
        .actions
        .get_mut(&summary.action_key())
        .unwrap();
    action.resolver_entrypoints.clear();
    action.resolver_reads.push(read_root.into());
    fixture
        .state
        .resolver_dep_graph
        .insert(read_root.into(), vec![first_owner.into()]);
    let owner = build_spec(&fixture.builders[0], first_owner, &[]);
    let unrelated = build_spec(&fixture.builders[0], second_owner, &[]);
    let downstream = build_spec(&fixture.builders[0], "app|lib/downstream.dart", &[]);
    fixture.state.actions.insert(
        downstream.action_key(),
        ActionState {
            reads: vec![watched_output.clone()],
            ..Default::default()
        },
    );
    fixture
        .specs
        .extend([owner.clone(), unrelated.clone(), downstream.clone()]);

    let replay = |edited: &str, seeds: &BTreeSet<String>| {
        replay_after_source_edits(
            &fixture.specs,
            &fixture.state,
            &BTreeMap::new(),
            &BTreeSet::from([edited.into()]),
            seeds,
        )
        .dirty
        .iter()
        .map(|spec| spec.action_key())
        .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        replay(first_owner, &BTreeSet::new()),
        BTreeSet::from([owner.action_key()])
    );
    let seeds = BTreeSet::from([summary.action_key(), owner.action_key()]);
    assert_eq!(
        replay(first_owner, &seeds),
        BTreeSet::from([
            owner.action_key(),
            summary.action_key(),
            downstream.action_key(),
        ])
    );
    assert_eq!(
        replay(second_owner, &seeds),
        BTreeSet::from([
            unrelated.action_key(),
            owner.action_key(),
            summary.action_key(),
            downstream.action_key(),
        ])
    );
    assert_eq!(
        replay(&downstream.input, &BTreeSet::new()),
        BTreeSet::from([downstream.action_key()])
    );
    Ok(())
}

#[test]
fn api_cutoff_adopts_missing_baseline_edges_in_both_folds() -> io::Result<()> {
    use super::cutoff::{evaluate, merge_baseline_edges};
    use super::transaction::PendingTransaction;
    use crate::protocol::ApiFingerprintRecord;
    for empty_entry in [false, true] {
        let mut fixture = DeferredCutoffFixture::new(1)?;
        if empty_entry {
            fixture
                .state
                .resolver_dep_graph
                .insert(CUTOFF_PART.into(), vec![]);
        }
        // This source has no other path from a candidate root.
        let dep = fixture.specs[1].input.clone();
        let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
        let assessment = assessment.unwrap();
        let mut answers = fixture.answers();
        answers.get_mut(CUTOFF_PART).unwrap().deps = Some(vec![dep.clone()]);
        let missing = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        assert!(missing.deferred.is_empty());
        assert_eq!(diagnostics.evaluate["app:summary"].missing_evidence, 1);
        fixture.state.asset_fingerprints.insert(
            dep.clone(),
            ApiFingerprintRecord {
                digest: crate::digest::bare_digest(&fixture.state.assets[&dep].digest).into(),
                fingerprint: "dep-api".into(),
            },
        );
        let evidence = evaluate(
            &fixture.state,
            &assessment,
            &answers,
            "config",
            &mut diagnostics,
        );
        assert!(
            evidence
                .deferred
                .contains_key(&fixture.specs[1].action_key())
        );
        assert!(evidence.learned[CUTOFF_PART].is_some());
        let transaction = PendingTransaction::new(&[], &fixture.state, vec![]);
        merge_baseline_edges(&mut fixture.state, evidence.learned_edges, &transaction);
        assert_eq!(fixture.state.resolver_dep_graph[CUTOFF_PART], [dep]);
    }
    Ok(())
}

#[test]
fn api_cutoff_adopted_path_requires_its_own_conditional_obligation() -> io::Result<()> {
    let mut fixture = DeferredCutoffFixture::new(2)?;
    // The second conditional output is classified for consumer 1 only.
    // Adoption makes it reachable from consumer 0 as well.
    let other = "app|lib/other.g.dart";
    let producer = build_spec(&fixture.builders[0], CUTOFF_SOURCE, &[CUTOFF_PART, other]);
    let record = fixture
        .state
        .actions
        .get_mut(&producer.action_key())
        .unwrap();
    record.outputs.push(other.into());
    record.output_digests.insert(
        other.into(),
        fixture.state.assets[CUTOFF_PART].digest.clone(),
    );
    fixture.specs[0] = producer;
    fixture
        .state
        .assets
        .insert(other.into(), fixture.state.assets[CUTOFF_PART].clone());
    fixture
        .snapshot
        .insert(other.into(), fixture.snapshot[CUTOFF_PART].clone());
    fixture
        .state
        .actions
        .get_mut(&fixture.specs[2].action_key())
        .unwrap()
        .resolver_reads
        .push(other.into());
    let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
    let mut answers = fixture.answers();
    answers.insert(
        other.into(),
        crate::worker::ApiUnitEvidence {
            fingerprint: Some("other-api".into()),
            deps: Some(vec![]),
        },
    );
    answers.get_mut(CUTOFF_PART).unwrap().deps = Some(vec![other.into()]);
    let evidence = super::cutoff::evaluate(
        &fixture.state,
        &assessment.unwrap(),
        &answers,
        "config",
        &mut diagnostics,
    );
    assert!(
        !evidence
            .deferred
            .contains_key(&fixture.specs[1].action_key())
    );
    assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 1);
    assert_eq!(
        evidence.deferred[&fixture.specs[2].action_key()]
            .obligations
            .len(),
        2
    );
    Ok(())
}

#[test]
fn api_cutoff_same_phase_requires_an_earlier_or_equal_producer_slot() -> io::Result<()> {
    for (id, allowed) in [
        ("app:before", true),
        ("app:summary", true),
        ("app:z", false),
    ] {
        let fixture = DeferredCutoffFixture::same_phase(id)?;
        let (assessment, diagnostics) = fixture.assess(
            &super::cutoff::DeferralScope {
                builders: &fixture.builders,
                ..Default::default()
            },
            true,
        );
        assert_eq!(assessment.is_some(), allowed, "{id}");
        assert_eq!(
            diagnostics.assess["app:summary"].potentially_deferrable,
            usize::from(allowed)
        );
    }
    Ok(())
}

#[test]
fn api_cutoff_same_slot_distinguishes_idle_from_missing_or_deleted() -> io::Result<()> {
    use super::cutoff::{BoundaryOutcome, boundary_outcome, evaluate};
    use super::transaction::PendingTransaction;
    let fixture = DeferredCutoffFixture::same_phase("app:summary")?;
    let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
    let state = &fixture.state;
    let evidence = evaluate(
        state,
        &assessment.unwrap(),
        &fixture.answers(),
        "config",
        &mut diagnostics,
    );
    let proof = &evidence.deferred[&fixture.specs[1].action_key()];
    let settle = |dirty: &[BuildSpec], removed| {
        boundary_outcome(
            proof,
            state,
            &PendingTransaction::new(dirty, state, removed),
        )
    };
    assert_eq!(settle(&[], vec![]), BoundaryOutcome::WaivedIdentical);
    assert_eq!(
        settle(&fixture.specs[..1], vec![]),
        BoundaryOutcome::RanMissingOutcome
    );
    let key = fixture.specs[0].action_key();
    let removed = state.actions[&key].clone();
    assert_eq!(
        settle(&[], vec![(key, removed)]),
        BoundaryOutcome::RanMissingOutcome
    );
    Ok(())
}

#[test]
fn api_cutoff_leaf_cannot_defer_on_its_own_output() -> io::Result<()> {
    let mut fixture = DeferredCutoffFixture::same_phase("app:summary")?;
    let consumer = &fixture.specs[1];
    fixture
        .state
        .actions
        .get_mut(&consumer.action_key())
        .unwrap()
        .resolver_entrypoints
        .push(consumer.outputs[0].clone());
    let (assessment, diagnostics) = fixture.assess(&Default::default(), true);
    assert!(assessment.is_none());
    assert_eq!(diagnostics.assess["app:summary"].non_leaf, 0);
    assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn api_cutoff_same_slot_settles_after_dirty_wave_in_both_schedulers() -> io::Result<()> {
    use super::execution::{ExecutionInputs, run};
    for workspace in [false, true] {
        for bytes in [CUTOFF_PART.as_bytes(), b"changed".as_slice()] {
            let mut fixture = DeferredCutoffFixture::same_phase("app:summary")?;
            let producer = fixture.specs[0].clone();
            let (assessment, mut diagnostics) = fixture.assess(&Default::default(), true);
            let evidence = super::cutoff::evaluate(
                &fixture.state,
                &assessment.unwrap(),
                &fixture.answers(),
                "config",
                &mut diagnostics,
            );
            let dirty_plan = fixture.analyze(&evidence)?;
            let key = fixture.specs[1].action_key();
            assert!(dirty_plan.pending.contains_key(&key));
            assert_eq!(dirty_plan.dirty.len(), 1);
            let root = &fixture.temporary.0;
            let mut mock = MockCutoffWorker::new(root, "waves.sh")?;
            mock.control("initialized")?;
            mock.simple_batch("success", Some((CUTOFF_PART, bytes)))?;
            let changed = bytes != CUTOFF_PART.as_bytes();
            if changed {
                mock.simple_batch("success", None)?;
            }
            let executable = mock.executable.to_str().unwrap();
            let mut options = crate::cli::Options::parse(
                [
                    "build", "--dart", executable, "--worker", executable, "--jobs", "1",
                ]
                .into_iter()
                .map(str::to_owned),
            )?;
            if workspace {
                options
                    .workspace_output_packages
                    .insert("app".into(), root.clone());
            }
            let config = dirty_test_config(&fixture.builders);
            let plan = super::planning::PlannedActions {
                specs: fixture.specs.clone(),
                expected_outputs: fixture
                    .specs
                    .iter()
                    .flat_map(|spec| spec.outputs.iter().cloned())
                    .collect(),
                shared_libraries: Default::default(),
                generated_output_locations: BTreeMap::new(),
                visibility: crate::visibility::AssetVisibility::from_specs(
                    &fixture.specs,
                    &fixture.state,
                    &config,
                ),
            };
            let result = run(
                None,
                ExecutionInputs {
                    options: &options,
                    workspace: &fixture.workspace,
                    state: &mut fixture.state,
                    build_config: &config,
                    config_digest: "config",
                    plan: &plan,
                    dirty_plan,
                    retained_output_guard: false,
                    asset_digests: BTreeMap::new(),
                },
            )?;
            assert_eq!(
                result.transaction.pending_actions.contains_key(&key),
                changed
            );
            assert!(
                result
                    .transaction
                    .pending_actions
                    .contains_key(&producer.action_key())
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn deferred_activation_missing_primary_and_prefilter_skip_match_in_both_schedulers()
-> io::Result<()> {
    use super::cutoff::{DeferredAction, DeferredActions, Obligation};
    use super::execution::{ExecutionInputs, run};
    use crate::builder::{BuildTo, BuilderTrigger};

    #[derive(Debug, PartialEq, Eq)]
    struct SchedulerOutcome {
        part_filtered_actions: usize,
        trigger_filtered_actions: usize,
        pending_actions: BTreeMap<String, ActionState>,
        pending_stock_inputs: BTreeMap<String, Option<Vec<String>>>,
        deleted_overlay: BTreeSet<String>,
        pending_deletions: BTreeSet<(bool, String)>,
    }

    let mut outcomes = Vec::new();
    for workspace in [false, true] {
        let mut fixture = DeferredCutoffFixture::same_phase("app:summary")?;
        let producer = fixture.specs[0].clone();
        let dispatched_spec = fixture.specs[1].clone();
        let prev_part_digest = fixture.state.assets[CUTOFF_PART].digest.clone();

        let missing_builder = configured_builder("app:missing", "app:default", 0, 3);
        let missing_deleted_spec =
            build_spec(&missing_builder, CUTOFF_PART, &["app|lib/missing_del.txt"]);
        let absent_input = "app|lib/absent.g.dart";
        let missing_absent_spec =
            build_spec(&missing_builder, absent_input, &["app|lib/missing_abs.txt"]);

        let mut part_skip_builder = configured_builder("app:part_skip", "app:default", 0, 3);
        part_skip_builder.part_directive_suffix = Some(".part.dart".into());
        let mut part_skip_spec = build_spec(
            &part_skip_builder,
            "app|lib/part_skip.dart",
            &["app|lib/part_skip.part.dart"],
        );
        Arc::get_mut(&mut Arc::get_mut(&mut part_skip_spec).unwrap().instance)
            .unwrap()
            .part_directive_suffix = Some(".part.dart".into());

        let mut trigger_skip_builder = configured_builder("app:trigger_skip", "app:default", 0, 3);
        Arc::make_mut(&mut trigger_skip_builder.definition).triggers = vec![BuilderTrigger {
            kind: "annotation".into(),
            value: "MyMarker".into(),
        }];
        trigger_skip_builder.options.insert(
            "run_only_if_triggered".into(),
            serde_json::Value::Bool(true),
        );
        let trigger_skip_spec = build_spec(
            &trigger_skip_builder,
            "app|lib/trigger_skip.dart",
            &["app|lib/trigger_skip.out.dart"],
        );

        fixture
            .builders
            .extend([missing_builder, part_skip_builder, trigger_skip_builder]);

        let extra_specs = [
            missing_deleted_spec.clone(),
            missing_absent_spec.clone(),
            part_skip_spec.clone(),
            trigger_skip_spec.clone(),
        ];
        for spec in &extra_specs {
            if spec.input != CUTOFF_PART && spec.input != absent_input {
                let input_path = fixture.workspace.path_for_asset(&spec.input)?;
                fs::write(&input_path, "class Plain {}")?;
                fixture.state.assets.insert(
                    spec.input.clone(),
                    crate::snapshot::AssetSnapshot {
                        stamp: None,
                        exists: true,
                        digest: crate::digest::digest_bytes(b"class Plain {}"),
                        size: b"class Plain {}".len() as u64,
                    },
                );
            }
            for output in &spec.outputs {
                let output_path = fixture.workspace.path_for_asset(output)?;
                fs::write(&output_path, output)?;
                fixture.state.assets.insert(
                    output.clone(),
                    crate::snapshot::AssetSnapshot {
                        stamp: None,
                        exists: true,
                        digest: crate::digest::digest_bytes(output.as_bytes()),
                        size: output.len() as u64,
                    },
                );
            }
            fixture.state.actions.insert(
                spec.action_key(),
                ActionState {
                    builder: spec.instance.builder.id.clone(),
                    input: spec.input.clone(),
                    status: "success".into(),
                    outputs: spec.outputs.clone(),
                    output_digests: spec
                        .outputs
                        .iter()
                        .map(|asset| (asset.clone(), fixture.state.assets[asset].digest.clone()))
                        .collect(),
                    ..ActionState::default()
                },
            );
            fixture.specs.push(spec.clone());
        }

        let obligation = Obligation {
            asset: CUTOFF_PART.into(),
            producer: producer.action_key(),
            digest: prev_part_digest,
        };
        let mut pending = DeferredActions::new();
        for spec in [
            &missing_deleted_spec,
            &missing_absent_spec,
            &part_skip_spec,
            &trigger_skip_spec,
            &dispatched_spec,
        ] {
            pending.insert(
                spec.action_key(),
                DeferredAction {
                    spec: spec.clone(),
                    obligations: vec![obligation.clone()],
                },
            );
        }
        let dirty_plan = super::dirty::DirtyPlan {
            dirty: vec![producer.clone()],
            pending,
            other_dirty: Vec::new(),
            lazy_force_keys: BTreeSet::new(),
            deleted_actions: Vec::new(),
            existing_outputs: super::dirty::check_unrecorded_outputs(
                &fixture.workspace,
                &fixture.specs,
                crate::plan::output_digest,
            )?,
        };

        let root = &fixture.temporary.0;
        let mut mock = MockCutoffWorker::new(root, "deferred-prep.sh")?;
        mock.control("initialized")?;
        // Phase 2 dirty wave omits CUTOFF_PART so it enters deleted_overlay and
        // activates every deferred consumer via RanMissingOutcome.
        mock.simple_batch("success", None)?;
        // Same-slot settlement wave dispatches dispatched_spec without a
        // resolver reset; phase 3 missing-primary and prefilter-skipped
        // deferred actions are handled locally without worker dispatch.
        mock.simple_batch("success", Some(("app|lib/consumer0.txt", b"rebuilt")))?;
        let expected_steps = mock.step;

        let executable = mock.executable.to_str().unwrap();
        let mut options = crate::cli::Options::parse(
            [
                "build", "--dart", executable, "--worker", executable, "--jobs", "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        if workspace {
            options
                .workspace_output_packages
                .insert("app".into(), root.clone());
        }
        let config = dirty_test_config(&fixture.builders);
        let plan = super::planning::PlannedActions {
            specs: fixture.specs.clone(),
            expected_outputs: fixture
                .specs
                .iter()
                .flat_map(|spec| spec.outputs.iter().cloned())
                .collect(),
            shared_libraries: Default::default(),
            generated_output_locations: BTreeMap::from([
                (CUTOFF_PART.into(), (BuildTo::Source, false)),
                (absent_input.into(), (BuildTo::Source, false)),
            ]),
            visibility: crate::visibility::AssetVisibility::from_specs(
                &fixture.specs,
                &fixture.state,
                &config,
            ),
        };
        let result = run(
            None,
            ExecutionInputs {
                options: &options,
                workspace: &fixture.workspace,
                state: &mut fixture.state,
                build_config: &config,
                config_digest: "config",
                plan: &plan,
                dirty_plan,
                retained_output_guard: false,
                asset_digests: BTreeMap::new(),
            },
        )?;
        assert!(
            !root
                .join(format!("request-{}.json", expected_steps + 1))
                .exists(),
            "unexpected extra worker request in workspace={workspace}"
        );
        assert_eq!(result.part_filtered_actions, 1);
        assert_eq!(result.trigger_filtered_actions, 1);
        assert_eq!(
            result.transaction.pending_actions[&missing_deleted_spec.action_key()].status,
            "skipped_missing_input"
        );
        assert_eq!(
            result.transaction.pending_actions[&missing_absent_spec.action_key()].status,
            "skipped_missing_input"
        );
        assert_eq!(
            result.transaction.pending_actions[&part_skip_spec.action_key()].status,
            "success"
        );
        assert!(
            result.transaction.pending_actions[&part_skip_spec.action_key()]
                .outputs
                .is_empty()
        );
        assert_eq!(
            result.transaction.pending_actions[&trigger_skip_spec.action_key()].status,
            "not_triggered"
        );
        assert_eq!(
            result.transaction.pending_actions[&dispatched_spec.action_key()].status,
            "success"
        );
        assert_eq!(
            result.transaction.pending_actions[&dispatched_spec.action_key()].outputs,
            vec!["app|lib/consumer0.txt".to_owned()]
        );
        // Explicit recording expectations, not just scheduler parity: a
        // shared-helper regression affecting both paths must fail here.
        // Missing-primary and part-empty skips record no stock inputs;
        // not-triggered records the primary.
        for spec in [&missing_deleted_spec, &missing_absent_spec, &part_skip_spec] {
            assert_eq!(
                result.transaction.pending_stock_inputs[&spec.action_key()],
                Some(Vec::new()),
                "stock inputs for {}",
                spec.action_key()
            );
        }
        assert_eq!(
            result.transaction.pending_stock_inputs[&trigger_skip_spec.action_key()],
            Some(vec![trigger_skip_spec.input.clone()])
        );
        for stale_output in [
            "app|lib/missing_del.txt",
            "app|lib/missing_abs.txt",
            "app|lib/part_skip.part.dart",
            "app|lib/trigger_skip.out.dart",
        ] {
            assert!(
                result.transaction.deleted_overlay.contains(stale_output),
                "deleted overlay missing {stale_output} in workspace={workspace}"
            );
            assert!(
                result
                    .transaction
                    .pending_deletions
                    .iter()
                    .any(|(_, asset)| asset == stale_output),
                "pending deletions missing {stale_output} in workspace={workspace}"
            );
        }

        outcomes.push(SchedulerOutcome {
            part_filtered_actions: result.part_filtered_actions,
            trigger_filtered_actions: result.trigger_filtered_actions,
            pending_actions: result.transaction.pending_actions,
            pending_stock_inputs: result.transaction.pending_stock_inputs,
            deleted_overlay: result.transaction.deleted_overlay,
            pending_deletions: result
                .transaction
                .pending_deletions
                .into_iter()
                .map(|(build_to, asset)| (build_to == BuildTo::Cache, asset))
                .collect(),
        });
    }
    assert_eq!(outcomes[0], outcomes[1]);
    Ok(())
}

#[test]
fn api_cutoff_boundary_requires_all_exact_producer_outputs() -> io::Result<()> {
    use super::cutoff::{BoundaryOutcome, DeferredAction, Obligation, boundary_outcome};
    use super::transaction::{PendingOutput, PendingTransaction};

    let fixture = DeferredCutoffFixture::new(1)?;
    let first = &fixture.specs[0];
    let second_asset = "app|lib/second.g.dart";
    let second = build_spec(&fixture.builders[0], "app|lib/second.dart", &[second_asset]);
    let mut transaction =
        PendingTransaction::new(&[first.clone(), second.clone()], &fixture.state, Vec::new());
    let mut proof = DeferredAction {
        spec: fixture.specs[1].clone(),
        obligations: Vec::new(),
    };
    for (spec, asset, bytes) in [
        (first, CUTOFF_PART, CUTOFF_PART.as_bytes()),
        (&second, second_asset, b"changed generated bytes"),
    ] {
        let staged = PendingOutput::new(spec.instance.builder.clone(), Arc::from(bytes));
        transaction.pending_actions.insert(
            spec.action_key(),
            ActionState {
                status: "success".into(),
                outputs: vec![asset.into()],
                output_digests: BTreeMap::from([(asset.into(), staged.digest.clone())]),
                ..Default::default()
            },
        );
        transaction.pending_outputs.insert(asset.into(), staged);
        transaction.deleted_overlay.remove(asset);
        proof.obligations.push(Obligation {
            asset: asset.into(),
            producer: spec.action_key(),
            digest: crate::digest::digest_bytes(asset.as_bytes()),
        });
    }
    assert_eq!(
        boundary_outcome(&proof, &fixture.state, &transaction),
        BoundaryOutcome::RanChangedBytes
    );
    proof.obligations[1]
        .digest
        .clone_from(&transaction.pending_outputs[second_asset].digest);
    assert_eq!(
        boundary_outcome(&proof, &fixture.state, &transaction),
        BoundaryOutcome::WaivedIdentical
    );
    transaction.deleted_overlay.insert(second_asset.into());
    assert_eq!(
        boundary_outcome(&proof, &fixture.state, &transaction),
        BoundaryOutcome::RanMissingOutcome
    );
    transaction.deleted_overlay.remove(second_asset);
    proof.obligations[1].producer = first.action_key();
    assert_eq!(
        boundary_outcome(&proof, &fixture.state, &transaction),
        BoundaryOutcome::RanMissingOutcome
    );
    // When one obligation has changed bytes and another is missing from
    // pending_actions, RanMissingOutcome takes precedence over RanChangedBytes.
    proof.obligations[0].digest = "different-digest".into();
    proof.obligations[1].producer = second.action_key();
    transaction.pending_actions.remove(&second.action_key());
    assert_eq!(
        boundary_outcome(&proof, &fixture.state, &transaction),
        BoundaryOutcome::RanMissingOutcome
    );
    Ok(())
}

#[cfg(unix)]
struct MockCutoffWorker<'a> {
    root: &'a std::path::Path,
    executable: PathBuf,
    step: usize,
}

#[cfg(unix)]
impl<'a> MockCutoffWorker<'a> {
    fn new(root: &'a std::path::Path, name: &str) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let executable = root.join(name);
        fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
step=1
while :; do
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    [ -n "$header" ] || exit 0
    set -- $header
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of="request-$step.json" 2>/dev/null
    cat "response-$step.bin"
    step=$((step + 1))
done
"#,
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            root,
            executable,
            step: 0,
        })
    }

    fn control(&mut self, kind: &str) -> io::Result<()> {
        self.control_with_capabilities(
            kind,
            &[
                "asset-rpc-binary-read-v1",
                "build-result-binary-v1",
                "api-fingerprints-v1",
                "shared-library-parts-v1",
                "shared-blocked-assets-v1",
                "reset-overlay-blob-v1",
            ],
        )
    }

    fn control_with_capabilities(&mut self, kind: &str, capabilities: &[&str]) -> io::Result<()> {
        use crate::protocol::write_frame;
        use serde_json::json;
        self.step += 1;
        let mut file = fs::File::create(self.root.join(format!("response-{}.bin", self.step)))?;
        write_frame(
            &mut file,
            &json!({
                "v": 1, "type": kind, "id": self.step,
                "accelerator_version": env!("CARGO_PKG_VERSION"),
                "capabilities": capabilities,
            }),
        )?;
        Ok(())
    }

    fn error_control(&mut self, message: &str) -> io::Result<()> {
        use crate::protocol::write_frame;
        use serde_json::json;
        self.step += 1;
        let mut file = fs::File::create(self.root.join(format!("response-{}.bin", self.step)))?;
        write_frame(
            &mut file,
            &json!({
                "v": 1, "type": "error", "id": self.step,
                "error": message,
            }),
        )?;
        Ok(())
    }

    fn batch(&mut self, results: Vec<serde_json::Value>, payload: &[u8]) -> io::Result<()> {
        // Keep the original response shape: no api_fingerprints field.
        self.batch_with_reports(results, serde_json::json!({}), None, payload)
    }

    fn batch_with_reports(
        &mut self,
        results: Vec<serde_json::Value>,
        dep_graph: serde_json::Value,
        api_fingerprints: Option<serde_json::Value>,
        payload: &[u8],
    ) -> io::Result<()> {
        use crate::protocol::{BINARY_BUILD_RESULT_MAGIC, write_binary_frame_with_magic};
        use serde_json::json;
        self.step += 1;
        let mut file = fs::File::create(self.root.join(format!("response-{}.bin", self.step)))?;
        let mut frame = json!({
            "v": 1, "type": "build_batch_result", "id": self.step, "encoding": "raw",
            "results": results, "dep_graph": dep_graph,
        });
        if let Some(api_fingerprints) = api_fingerprints {
            frame["api_fingerprints"] = api_fingerprints;
        }
        write_binary_frame_with_magic(&mut file, BINARY_BUILD_RESULT_MAGIC, &frame, payload)?;
        Ok(())
    }

    fn filtered_result(
        &mut self,
        output: (&str, &[u8]),
        dep_graph: serde_json::Value,
        api_fingerprints: serde_json::Value,
        stock_inputs: &[&str],
    ) -> io::Result<()> {
        use crate::protocol::{BINARY_BUILD_RESULT_MAGIC, write_binary_frame_with_magic};
        use serde_json::json;
        self.step += 1;
        let mut file = fs::File::create(self.root.join(format!("response-{}.bin", self.step)))?;
        write_binary_frame_with_magic(
            &mut file,
            BINARY_BUILD_RESULT_MAGIC,
            &json!({
                "v": 1,
                "type": "build_result",
                "id": self.step,
                "status": "success",
                "encoding": "raw",
                "outputs": [{"asset": output.0, "length": output.1.len()}],
                "deleted": [],
                "reads": [],
                "stock_inputs": stock_inputs,
                "stock_globs": {},
                "resolver_reads": [],
                "resolver_entrypoints": [],
                "resolver_used": false,
                "glob_reads": [],
                "diagnostics": [],
                "dep_graph": dep_graph,
                "api_fingerprints": api_fingerprints,
            }),
            output.1,
        )?;
        Ok(())
    }

    fn simple_batch(&mut self, status: &str, output: Option<(&str, &[u8])>) -> io::Result<()> {
        use serde_json::json;
        let outputs: Vec<_> = output
            .iter()
            .map(|(asset, bytes)| json!({"asset": asset, "length": bytes.len()}))
            .collect();
        self.batch(
            vec![json!({
                "v": 1, "type": "build_result", "id": 0, "status": status,
                "encoding": "raw", "outputs": outputs, "deleted": [], "reads": [],
                "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
                "glob_reads": [], "diagnostics": [], "error": "requested producer failure",
            })],
            output.map_or(&[], |(_, bytes)| bytes),
        )
    }

    fn output_result(asset: &str, bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "v": 1, "type": "build_result", "id": 0, "status": "success",
            "encoding": "raw", "outputs": [{"asset": asset, "length": bytes.len()}],
            "deleted": [], "reads": [], "resolver_reads": [],
            "resolver_entrypoints": [], "resolver_used": false,
            "glob_reads": [], "diagnostics": [],
        })
    }

    fn shared_result(
        id: usize,
        header: &str,
        source: &str,
        original: &str,
        with_part: &str,
        without_part: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "v": 1, "type": "build_result", "id": id, "status": "success",
            "encoding": "raw", "outputs": [], "deleted": [], "reads": [],
            "resolver_reads": [], "resolver_entrypoints": [], "resolver_used": false,
            "glob_reads": [], "diagnostics": [],
            "shared_part": {
                "header": header, "imports": "", "source": source,
                "original": original, "with_part": with_part, "without_part": without_part,
            },
        })
    }
}

#[cfg(unix)]
#[test]
fn api_cutoff_execution_settles_pending_actions_with_a_resident_pool() -> io::Result<()> {
    use super::execution::{ExecutionInputs, run};
    use super::shared_parts::{SharedLibraryPlan, part_id};
    use crate::visibility::AssetVisibility;

    let mut fixture = DeferredCutoffFixture::new(1)?;
    let owner = "app|lib/owner.dart";
    let part = part_id(owner).unwrap();
    let mut shared = configured_builder("app:shared", "app:default", 0, 1);
    Arc::make_mut(&mut shared.definition).adds_to_library = true;
    let contributor = build_spec(&shared, owner, &[&part]);
    let later = configured_builder("app:later", "app:default", 0, 3);
    let observer = build_spec(&later, "app|lib/later.dart", &[]);
    fixture.state.actions.insert(
        contributor.action_key(),
        ActionState {
            input: owner.into(),
            status: "success".into(),
            shared_part: Some(crate::shared_library::SharedContribution {
                header: "part of '../owner.dart';\n".into(),
                imports: String::new(),
                source: "class Generated {}\n".into(),
            }),
            ..Default::default()
        },
    );
    fixture.builders.extend([shared, later]);
    fixture.specs.extend([contributor, observer.clone()]);

    let root = &fixture.temporary.0;
    // One resident worker serves all attempts. Replies are framed like the
    // real worker and the captured requests pin selection and reset ordering.
    let mut mock = MockCutoffWorker::new(root, "cutoff-worker.sh")?;
    mock.control("initialized")?;
    // The pending-only build keeps the idle producer's committed output.
    // A successful producer omitting the part, then a trigger-skipped producer.
    for status in ["success", "not_triggered"] {
        mock.control("reset")?;
        mock.control("reset_resolver")?;
        mock.simple_batch(status, None)?;
        mock.control("reset_resolver")?;
        mock.simple_batch("success", None)?;
    }
    mock.control("reset")?;
    mock.control("reset_resolver")?;
    mock.simple_batch("failure", None)?;
    // Retry with an identical part. The empty consumer slot must pass its
    // notifications on to the next runnable builder.
    mock.control("reset")?;
    mock.control("reset_resolver")?;
    mock.simple_batch("success", Some((CUTOFF_PART, CUTOFF_PART.as_bytes())))?;
    mock.control("reset_resolver")?;
    mock.simple_batch("success", None)?;
    mock.control("reset")?;
    let worker = mock.executable;
    let step = mock.step;

    let config = dirty_test_config(&fixture.builders);
    let plan = super::planning::PlannedActions {
        specs: fixture.specs.clone(),
        expected_outputs: fixture
            .specs
            .iter()
            .flat_map(|spec| spec.outputs.iter().cloned())
            .collect(),
        shared_libraries: SharedLibraryPlan::new(&fixture.specs, &fixture.builders),
        generated_output_locations: BTreeMap::new(),
        visibility: AssetVisibility::from_specs(&fixture.specs, &fixture.state, &config),
    };
    let executable = worker.to_str().unwrap();
    let options = crate::cli::Options::parse(
        [
            "watch",
            "--dart",
            executable,
            "--worker",
            executable,
            "--jobs",
            "1",
            "--api-cutoff",
            "app:summary",
        ]
        .into_iter()
        .map(str::to_owned),
    )?;
    let mut pool =
        crate::worker::WorkerPool::start(&fixture.workspace, executable, executable, 1, false)?;
    let (assessment, mut diagnostics) = fixture.assess(&Default::default(), false);
    let evidence = super::cutoff::evaluate(
        &fixture.state,
        &assessment.unwrap(),
        &fixture.answers(),
        "config",
        &mut diagnostics,
    );
    let producer = fixture.specs[0].clone();
    let consumer = fixture.specs[1].clone();
    let consumer_key = consumer.action_key();
    let committed = fixture.state.clone();
    let mut execute = |dirty, pending| {
        let dirty_plan = super::dirty::DirtyPlan {
            dirty,
            pending,
            other_dirty: Vec::new(),
            lazy_force_keys: BTreeSet::new(),
            deleted_actions: Vec::new(),
            existing_outputs: Default::default(),
        };
        assert!(dirty_plan.has_work());
        run(
            Some(&mut pool),
            ExecutionInputs {
                options: &options,
                workspace: &fixture.workspace,
                state: &mut fixture.state,
                build_config: &config,
                config_digest: "config",
                plan: &plan,
                dirty_plan,
                retained_output_guard: false,
                asset_digests: BTreeMap::new(),
            },
        )
    };
    for (dirty, status) in [
        (vec![], None),
        (vec![producer.clone()], Some("success")),
        (vec![producer.clone()], Some("not_triggered")),
    ] {
        let result = execute(dirty, evidence.deferred.clone())?;
        assert_eq!(
            result
                .transaction
                .pending_actions
                .get(&consumer_key)
                .map(|action| action.status.as_str()),
            status.map(|_| "success")
        );
        assert_eq!(
            result
                .transaction
                .pending_actions
                .get(&producer.action_key())
                .map(|record| record.status.as_str()),
            status
        );
        assert_eq!(
            result.transaction.deleted_overlay.contains(CUTOFF_PART),
            status.is_some()
        );
        assert_eq!(
            fs::read(fixture.workspace.path_for_asset(CUTOFF_PART)?)?,
            CUTOFF_PART.as_bytes()
        );
    }

    let failed = execute(vec![producer.clone()], evidence.deferred.clone())
        .err()
        .unwrap();
    assert_eq!(failed.to_string(), "requested producer failure");
    let retried = execute(vec![producer, observer.clone()], evidence.deferred.clone())?;
    // The observer is the only runnable action after the waived consumer.
    assert!(
        !retried
            .transaction
            .pending_actions
            .contains_key(&consumer_key)
    );
    let mut proof = evidence.deferred[&consumer_key].clone();
    proof.spec = build_spec(
        &configured_builder("app:absent", "app:other", 1, 2),
        &consumer.input,
        &[],
    );
    let error = execute(
        Vec::new(),
        BTreeMap::from([(proof.spec.action_key(), proof)]),
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("unsettled API cutoff decisions"));
    assert_eq!(fixture.state.actions, committed.actions);
    assert_eq!(
        fs::read(fixture.workspace.path_for_asset(&consumer.outputs[0])?)?,
        consumer.outputs[0].as_bytes()
    );
    assert_eq!(pool.metrics().worker_starts, 1);
    assert!(pool.metrics().worker_resets >= 4);

    let requests = read_resolved_worker_requests(root, step);
    let consumer_batches: Vec<_> = requests
        .iter()
        .filter(|request| {
            request["type"] == "build_batch"
                && request["shared"]["builder"] == consumer.instance.builder.id
        })
        .collect();
    assert_eq!(consumer_batches.len(), 2);
    for batch in consumer_batches {
        assert!(
            batch["blocked_assets"]
                .as_array()
                .unwrap()
                .contains(&json!(consumer.outputs[0])),
            "fallback batch must mask the activated consumer's previous output: {batch}"
        );
    }
    let reset = &requests[step - 3];
    assert_eq!(reset["type"], "reset_resolver");
    assert!(
        reset["updated_sources"]
            .as_array()
            .unwrap()
            .contains(&json!(part))
    );
    assert!(
        reset["updated_sources"]
            .as_array()
            .unwrap()
            .contains(&json!(CUTOFF_PART))
    );
    assert_eq!(
        requests[step - 2]["shared"]["builder"],
        observer.instance.builder.id
    );
    Ok(())
}

#[cfg(unix)]
fn read_resolved_worker_requests(root: &std::path::Path, count: usize) -> Vec<serde_json::Value> {
    let mut dict = Vec::<String>::new();
    (1..=count)
        .map(|step| {
            let mut req: serde_json::Value = serde_json::from_reader(
                fs::File::open(root.join(format!("request-{step}.json"))).unwrap(),
            )
            .unwrap();
            if req["type"] == "initialize" {
                dict.clear();
            } else {
                if let Some(additions) = req
                    .get("asset_dict_add")
                    .and_then(serde_json::Value::as_array)
                {
                    for item in additions {
                        dict.push(item.as_str().unwrap().to_owned());
                    }
                }
                for field in [
                    "updated_sources",
                    "deleted_sources",
                    "updated_cache",
                    "deleted_cache",
                    "blocked_assets",
                ] {
                    if let Some(list) = req.get_mut(field).and_then(serde_json::Value::as_array_mut)
                    {
                        for item in list.iter_mut() {
                            if let Some(idx) = item.as_u64() {
                                *item = serde_json::Value::String(dict[idx as usize].clone());
                            }
                        }
                    }
                }
                if let Some(digests) = req
                    .get_mut("asset_digests")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    let resolved = std::mem::take(digests)
                        .into_iter()
                        .map(|(key, value)| {
                            let resolved_key = key
                                .parse::<usize>()
                                .ok()
                                .and_then(|idx| dict.get(idx))
                                .cloned()
                                .unwrap_or(key);
                            (resolved_key, value)
                        })
                        .collect();
                    *digests = resolved;
                }
            }
            req
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn api_cutoff_execution_two_directive_replays_after_pass1_waiver() -> io::Result<()> {
    use super::execution::{ExecutionInputs, run};
    use super::shared_parts::{SharedLibraryPlan, part_id};
    use crate::visibility::AssetVisibility;

    let mut fixture = DeferredCutoffFixture::new(1)?;
    let owner1 = "app|lib/owner1.dart";
    let owner2 = "app|lib/owner2.dart";
    let part1 = part_id(owner1).unwrap();
    let part2 = part_id(owner2).unwrap();
    let owner1_initial = "class Owner1 {}\n";
    let owner1_with_part = "part '_br_/owner1.part.dart';\nclass Owner1 {}\n";
    let owner2_initial = "class Owner2 {}\n";
    let owner2_with_part = "part '_br_/owner2.part.dart';\nclass Owner2 {}\n";
    fs::write(fixture.workspace.path_for_asset(owner1)?, owner1_initial)?;
    fs::write(fixture.workspace.path_for_asset(owner2)?, owner2_initial)?;

    let mut shared = configured_builder("app:shared", "app:default", 0, 1);
    Arc::make_mut(&mut shared.definition).adds_to_library = true;
    let contributor1 = build_spec(&shared, owner1, &[&part1]);
    let contributor2 = build_spec(&shared, owner2, &[&part2]);
    fixture.state.actions.insert(
        contributor1.action_key(),
        ActionState {
            builder: shared.definition.id.clone(),
            input: owner1.into(),
            status: "success".into(),
            ..Default::default()
        },
    );
    fixture.state.actions.insert(
        contributor2.action_key(),
        ActionState {
            builder: shared.definition.id.clone(),
            input: owner2.into(),
            status: "success".into(),
            reads: vec![owner1.into()],
            ..Default::default()
        },
    );
    fixture.builders.push(shared);
    fixture
        .specs
        .extend([contributor1.clone(), contributor2.clone()]);

    let root = &fixture.temporary.0;
    let mut mock = MockCutoffWorker::new(root, "cutoff-replay-worker.sh")?;
    let producer = fixture.specs[0].clone();
    let consumer = fixture.specs[1].clone();
    let consumer_output = consumer.outputs[0].clone();

    // Pass 1: producer emits identical bytes, contributor1 triggers an edit to
    // owner1, and the deferred consumer is waived at its builder boundary.
    mock.control("initialized")?;
    mock.control("reset_resolver")?;
    mock.batch(
        vec![MockCutoffWorker::output_result(
            CUTOFF_PART,
            CUTOFF_PART.as_bytes(),
        )],
        CUTOFF_PART.as_bytes(),
    )?;
    mock.control("reset_resolver")?;
    mock.batch(
        vec![MockCutoffWorker::shared_result(
            0,
            "part of '../owner1.dart';\n",
            "const first = 1;\n",
            owner1_initial,
            owner1_with_part,
            owner1_initial,
        )],
        &[],
    )?;
    // Replay 1: owner1 edit activates the pass-1 waived consumer and also runs
    // contributor2, which triggers a second directive edit on owner2.
    mock.control("reset_resolver")?;
    mock.batch(
        vec![
            MockCutoffWorker::shared_result(
                0,
                "part of '../owner1.dart';\n",
                "const first = 1;\n",
                owner1_with_part,
                owner1_with_part,
                owner1_initial,
            ),
            MockCutoffWorker::shared_result(
                1,
                "part of '../owner2.dart';\n",
                "const second = 2;\n",
                owner2_initial,
                owner2_with_part,
                owner2_initial,
            ),
        ],
        &[],
    )?;
    mock.control("reset_resolver")?;
    mock.batch(
        vec![MockCutoffWorker::output_result(
            &consumer_output,
            b"consumer-replay-1",
        )],
        b"consumer-replay-1",
    )?;
    // Replay 2: owner2 stabilizes, and the pass-1 waived consumer remains
    // seeded without being re-activated from committed state.
    mock.control("reset_resolver")?;
    mock.batch(
        vec![MockCutoffWorker::shared_result(
            0,
            "part of '../owner2.dart';\n",
            "const second = 2;\n",
            owner2_with_part,
            owner2_with_part,
            owner2_initial,
        )],
        &[],
    )?;
    mock.control("reset_resolver")?;
    mock.batch(
        vec![MockCutoffWorker::output_result(
            &consumer_output,
            b"consumer-replay-2",
        )],
        b"consumer-replay-2",
    )?;
    let worker = mock.executable;
    let step = mock.step;

    let config = dirty_test_config(&fixture.builders);
    let plan = super::planning::PlannedActions {
        specs: fixture.specs.clone(),
        expected_outputs: fixture
            .specs
            .iter()
            .flat_map(|spec| spec.outputs.iter().cloned())
            .collect(),
        shared_libraries: SharedLibraryPlan::new(&fixture.specs, &fixture.builders),
        generated_output_locations: BTreeMap::new(),
        visibility: AssetVisibility::from_specs(&fixture.specs, &fixture.state, &config),
    };
    let executable = worker.to_str().unwrap();
    let options = crate::cli::Options::parse(
        [
            "build",
            "--dart",
            executable,
            "--worker",
            executable,
            "--jobs",
            "1",
            "--api-cutoff",
            "app:summary",
        ]
        .into_iter()
        .map(str::to_owned),
    )?;
    let (assessment, mut diagnostics) = fixture.assess(&Default::default(), false);
    let evidence = super::cutoff::evaluate(
        &fixture.state,
        &assessment.unwrap(),
        &fixture.answers(),
        "config",
        &mut diagnostics,
    );
    let result = run(
        None,
        ExecutionInputs {
            options: &options,
            workspace: &fixture.workspace,
            state: &mut fixture.state,
            build_config: &config,
            config_digest: "config",
            plan: &plan,
            dirty_plan: super::dirty::DirtyPlan {
                dirty: vec![producer, contributor1],
                pending: evidence.deferred,
                other_dirty: Vec::new(),
                lazy_force_keys: BTreeSet::new(),
                deleted_actions: Vec::new(),
                existing_outputs: Default::default(),
            },
            retained_output_guard: false,
            asset_digests: BTreeMap::new(),
        },
    )?;

    assert_eq!(
        result.transaction.pending_outputs[&consumer_output]
            .bytes
            .as_ref(),
        b"consumer-replay-2"
    );
    assert_eq!(
        result.transaction.pending_outputs[CUTOFF_PART]
            .bytes
            .as_ref(),
        CUTOFF_PART.as_bytes()
    );
    assert_eq!(
        result.transaction.pending_outputs[&part1].bytes.as_ref(),
        b"part of '../owner1.dart';\nconst first = 1;\n"
    );
    assert_eq!(
        result.transaction.pending_outputs[&part2].bytes.as_ref(),
        b"part of '../owner2.dart';\nconst second = 2;\n"
    );
    assert_eq!(
        result.transaction.source_edits[owner1].updated.as_ref(),
        owner1_with_part.as_bytes()
    );
    assert_eq!(
        result.transaction.source_edits[owner2].updated.as_ref(),
        owner2_with_part.as_bytes()
    );

    let requests = read_resolved_worker_requests(root, step);
    let consumer_batches: Vec<_> = requests
        .iter()
        .filter(|request| {
            request["type"] == "build_batch"
                && request["shared"]["builder"] == consumer.instance.builder.id
        })
        .collect();
    // Waived on pass 1; ran once on replay 1 and once on replay 2.
    assert_eq!(consumer_batches.len(), 2);
    assert!(
        consumer_batches[0]["blocked_assets"]
            .as_array()
            .unwrap()
            .contains(&json!(consumer_output))
    );
    // Replay 1's opening reset_resolver carries the activation deletion of the
    // consumer's committed output; replay 2's opening reset_resolver carries
    // replay 1's updated output and must not re-delete it.
    let replay1_reset = &requests[5];
    assert_eq!(replay1_reset["type"], "reset_resolver");
    assert!(
        replay1_reset["deleted_sources"]
            .as_array()
            .unwrap()
            .contains(&json!(consumer_output))
    );
    assert!(
        replay1_reset["updated_sources"]
            .as_array()
            .unwrap()
            .contains(&json!(owner1))
    );
    let replay2_reset = &requests[9];
    assert_eq!(replay2_reset["type"], "reset_resolver");
    assert!(
        replay2_reset["updated_sources"]
            .as_array()
            .unwrap()
            .contains(&json!(consumer_output))
    );
    assert!(
        replay2_reset["updated_sources"]
            .as_array()
            .unwrap()
            .contains(&json!(owner2))
    );
    assert!(
        !replay2_reset["deleted_sources"]
            .as_array()
            .is_some_and(|deleted| deleted.contains(&json!(consumer_output)))
    );
    Ok(())
}

#[test]
fn undemanded_optional_stays_demandable_without_changing_successful_empty_reuse() -> io::Result<()>
{
    use super::{dirty, planning};
    use crate::metrics::FilesystemMetrics;
    let (_temporary, workspace, mut config, snapshot) = planning_fixture(1)?;
    config
        .builders
        .retain(|builder| builder.definition.is_optional);
    let mut state = GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        config_digest: "config".into(),
        assets: snapshot.clone(),
        ..GraphState::default()
    };
    let plan = planning::create(&workspace, &state, &config, &snapshot, &BTreeSet::new())?;
    let spec = &plan.specs[0];
    let key = spec.action_key();
    state.actions.insert(
        key.clone(),
        ActionState {
            builder: spec.instance.builder.id.clone(),
            input: spec.input.clone(),
            status: "undemanded".into(),
            ..ActionState::default()
        },
    );
    let analyze = |state: &GraphState| {
        dirty::analyze(
            &workspace,
            state,
            &config,
            "config",
            &snapshot,
            &plan,
            &BTreeSet::new(),
            &mut FilesystemMetrics::default(),
            None,
            &state.dirty_context(&snapshot),
            None,
        )
    };
    let dirty = analyze(&state)?;
    assert!(dirty.dirty.is_empty());
    assert_eq!(dirty.lazy_force_keys, BTreeSet::from([key.clone()]));
    // A builder that actually ran and emitted nothing must remain reusable
    // until an input changes; absence alone must not demand it repeatedly.
    state.actions.get_mut(&key).unwrap().status = "success".into();
    assert!(analyze(&state)?.lazy_force_keys.is_empty());
    Ok(())
}

#[test]
fn planning_declared_outputs_feed_later_phases_with_absent_missing_or_present_evidence()
-> io::Result<()> {
    let (_temporary, workspace, mut config, snapshot) = planning_fixture(1)?;
    config.builders.truncate(2);
    config.builders[1].runtime_extensions.as_mut().unwrap()[0].input_suffix = ".first.one".into();
    let intermediate = "app|lib/input_00000.first.one";
    for exists in [None, Some(false), Some(true)] {
        let mut current = snapshot.clone();
        if let Some(exists) = exists {
            current.insert(
                intermediate.into(),
                crate::snapshot::AssetSnapshot {
                    stamp: None,
                    exists,
                    digest: crate::digest::digest_bytes(b"previous evidence"),
                    size: 17,
                },
            );
        }
        let plan = super::planning::create(
            &workspace,
            &GraphState::default(),
            &config,
            &current,
            &BTreeSet::new(),
        )?;
        assert_eq!(plan.specs.len(), 2);
        assert_eq!(plan.specs[1].input, intermediate);
        assert_eq!(plan.specs[1].instance.phase, 1);
    }
    Ok(())
}

#[test]
fn planned_actions_share_only_their_configured_instance_and_release_with_the_build()
-> io::Result<()> {
    use super::{dirty, execution, planning};
    use crate::metrics::FilesystemMetrics;
    let (_temporary, workspace, config, snapshot) = planning_fixture(2)?;
    let state = GraphState::default();
    let plan = planning::create(&workspace, &state, &config, &snapshot, &BTreeSet::new())?;
    assert_eq!(plan.specs.len(), 8);
    // Phase-first planning, then configured-entry and sorted input order.
    let expected = [
        ("app:first", 0, "app:factory", ".first"),
        ("app:optional", 0, "app:optional", ".optional"),
        ("app:second", 1, "app:factory", ".second"),
        ("app:second", 2, "app:factory", ".third"),
    ];
    for (group, (target, phase, factory, suffix)) in
        plan.specs.as_chunks::<2>().0.iter().zip(expected)
    {
        assert!(Arc::ptr_eq(&group[0].instance, &group[1].instance));
        assert!(!Arc::ptr_eq(&group[0], &group[1]));
        for (i, spec) in group.iter().enumerate() {
            assert_eq!(
                spec.action_key(),
                format!("{target}|{target}|{factory}|{phase}|app|app|lib/input_{i:05}.txt")
            );
            assert_eq!(spec.instance.options["label"]["target"], target);
            assert_eq!(spec.instance.options["label"]["phase"], phase);
            assert_eq!(spec.instance.phase, phase);
            assert_eq!(spec.instance.package, "app");
            assert!(spec.instance.is_root);
            assert_eq!(
                spec.outputs,
                vec![
                    format!("app|lib/input_{i:05}{suffix}.one"),
                    format!("app|lib/input_{i:05}{suffix}.two"),
                ]
            );
            assert_eq!(
                spec.instance.part_directive_suffix.as_deref(),
                Some(format!("{suffix}.dart").as_str())
            );
        }
    }
    for (i, left) in plan.specs.as_chunks::<2>().0.iter().enumerate() {
        for right in plan.specs.as_chunks::<2>().0.iter().skip(i + 1) {
            assert!(!Arc::ptr_eq(&left[0].instance, &right[0].instance));
        }
    }
    let dirty = dirty::analyze(
        &workspace,
        &state,
        &config,
        "config",
        &snapshot,
        &plan,
        &BTreeSet::new(),
        &mut FilesystemMetrics::default(),
        None,
        &state.dirty_context(&snapshot),
        None,
    )?;
    assert_eq!(dirty.dirty.len(), 6);
    assert_eq!(dirty.lazy_force_keys.len(), 2);
    for spec in &dirty.dirty {
        assert!(plan.specs.iter().any(|planned| Arc::ptr_eq(planned, spec)));
    }
    let index = execution::optional_specs_by_output(&plan.specs);
    assert_eq!(index.len(), 4);
    let optional = &plan.specs[2];
    for output in &optional.outputs {
        assert!(Arc::ptr_eq(optional, &index[output]));
    }
    let action_weak = Arc::downgrade(optional);
    let instance_weak = Arc::downgrade(&optional.instance);
    let ordinary_weak = Arc::downgrade(&plan.specs[0]);
    drop(plan);
    assert!(action_weak.upgrade().is_some());
    assert!(ordinary_weak.upgrade().is_some());
    drop(index);
    drop(dirty);
    assert!(action_weak.upgrade().is_none());
    assert!(instance_weak.upgrade().is_none());
    assert!(ordinary_weak.upgrade().is_none());
    Ok(())
}

#[test]
#[ignore = "isolated comparison; set PLAN_BENCH_INPUTS and optionally PLAN_BENCH_DUMP"]
fn planning_retention_benchmark() -> io::Result<()> {
    use super::{dirty, execution, planning};
    use crate::metrics::FilesystemMetrics;
    use std::io::Write;
    use std::time::Instant;
    let inputs = std::env::var("PLAN_BENCH_INPUTS")
        .unwrap_or_else(|_| "5000".into())
        .parse::<usize>()
        .unwrap();
    let (_temporary, workspace, config, snapshot) = planning_fixture(inputs)?;
    let state = GraphState::default();
    let started = Instant::now();
    let plan = planning::create(&workspace, &state, &config, &snapshot, &BTreeSet::new())?;
    let planning_us = started.elapsed().as_micros();
    let dirty = dirty::analyze(
        &workspace,
        &state,
        &config,
        "config",
        &snapshot,
        &plan,
        &BTreeSet::new(),
        &mut FilesystemMetrics::default(),
        None,
        &state.dirty_context(&snapshot),
        None,
    )?;
    let index = execution::optional_specs_by_output(&plan.specs);
    let retained_us = started.elapsed().as_micros();
    assert_eq!(plan.specs.len(), inputs * 4);
    assert_eq!(dirty.dirty.len(), inputs * 3);
    assert_eq!(index.len(), inputs * 2);
    eprintln!(
        "planning_retention actions={} planning_us={planning_us} planning_dirty_index_us={retained_us}",
        plan.specs.len()
    );
    if let Ok(path) = std::env::var("PLAN_BENCH_DUMP") {
        let mut dump = std::io::BufWriter::new(fs::File::create(path)?);
        for spec in &plan.specs {
            serde_json::to_writer(
                &mut dump,
                &serde_json::json!({
                    "key": spec.action_key(), "input": spec.input, "outputs": spec.outputs,
                    "target": spec.instance.target, "package": spec.instance.package,
                    "phase": spec.instance.phase, "instance": spec.instance.instance_key,
                    "options": spec.instance.options, "is_root": spec.instance.is_root,
                    "part_suffix": spec.instance.part_directive_suffix,
                }),
            )?;
            writeln!(dump)?;
        }
        serde_json::to_writer(
            &mut dump,
            &dirty
                .dirty
                .iter()
                .map(|s| s.action_key())
                .collect::<Vec<_>>(),
        )?;
        writeln!(dump)?;
        serde_json::to_writer(&mut dump, &dirty.lazy_force_keys)?;
        writeln!(dump)?;
        serde_json::to_writer(
            &mut dump,
            &index
                .iter()
                .map(|(output, s)| (output, s.action_key()))
                .collect::<Vec<_>>(),
        )?;
    }
    Ok(())
}

// Uses the real publication function with both source/cache writes, dynamic
// obsolete output deletion, and cold artifact cleanup. Hooks exist only in tests.
fn recovery_commit_fixture(root: &std::path::Path) -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::transaction::PendingTransaction;
    let workspace = Workspace::load(root.to_owned())?;
    let source = configured_builder("source", "app:default", 0, 0);
    let mut cache = configured_builder("cache", "app:default", 0, 1);
    Arc::make_mut(&mut cache.definition).build_to = BuildTo::Cache;
    let config = RustBuildConfig {
        asset_sources: None,
        builders: vec![source.clone(), cache.clone()],
        definitions: BTreeMap::from([
            (source.definition.id.clone(), source.definition.clone()),
            (cache.definition.id.clone(), cache.definition.clone()),
        ]),
        worker_entrypoint: None,
        manifest_signature: None,
        trigger_digest: None,
    };
    let path = super::graph_path(&workspace);
    let mut state = super::recovery::recover_and_load(&path)?;
    let deleted = state
        .actions
        .iter()
        .map(|(key, action)| (key.clone(), action.clone()))
        .collect();
    let mut transaction = PendingTransaction::new(&[], &state, deleted);
    transaction.source_edits.insert(
        "app|lib/edited.dart".into(),
        super::transaction::SourceEdit {
            original: Arc::from(&b"class Model {}\n"[..]),
            updated: Arc::from(&b"part '_br_/edited.part.dart';\nclass Model {}\n"[..]),
        },
    );
    transaction.pending_deletions.push((
        source.definition.build_to,
        "app|lib/obsolete.out".to_owned(),
    ));
    transaction.pending_outputs.insert(
        "app|lib/updated.out".to_owned(),
        super::transaction::PendingOutput::new(
            source.definition.clone(),
            Arc::from(&b"new source"[..]),
        ),
    );
    transaction.pending_outputs.insert(
        "app|lib/new.cache".to_owned(),
        super::transaction::PendingOutput::new(
            cache.definition.clone(),
            Arc::from(&b"new cache"[..]),
        ),
    );
    for (asset, builder) in [
        ("app|lib/unchanged.out", &source),
        ("app|lib/recreated.out", &source),
        ("app|lib/recreated.cache", &cache),
    ] {
        transaction.pending_outputs.insert(
            asset.into(),
            super::transaction::PendingOutput::new(
                builder.definition.clone(),
                Arc::from(&b"same"[..]),
            ),
        );
    }
    transaction
        .pending_deletions
        .push((source.definition.build_to, "app|lib/recreated.out".into()));
    commit(
        &mut state,
        CommitInputs {
            only_check: false,
            keep_modified_outputs: false,
            explicit_keep_modified_outputs: false,
            workspace: &workspace,
            state_path: &path,
            build_config: &config,
            config_digest: "committed".to_owned(),
            scanned_packages: &BTreeSet::from(["app".to_owned()]),
            expected_outputs: BTreeSet::new(),
            source_snapshot_evidence: None,
            filtered_snapshot_evidence: None,
            scan_policy: None,
            transaction,
        },
    )?;
    Ok(())
}

fn seed_recovery_fixture(root: &std::path::Path) -> io::Result<()> {
    fs::write(root.join("lib/edited.dart"), b"class Model {}\n")?;
    fs::write(root.join("lib/updated.out"), b"old source")?;
    fs::write(root.join("lib/obsolete.out"), b"obsolete source")?;
    fs::write(root.join("lib/handwritten.txt"), b"handwritten")?;
    fs::create_dir_all(root.join(".dart_tool/build_runner_accelerator/cache/app/lib"))?;
    fs::write(
        root.join(".dart_tool/build_runner_accelerator/cache/app/lib/old.cache"),
        b"obsolete cache",
    )?;
    fs::write(root.join("lib/unchanged.out"), b"same")?;
    fs::write(root.join("lib/recreated.out"), b"same")?;
    fs::write(
        root.join(".dart_tool/build_runner_accelerator/cache/app/lib/recreated.cache"),
        b"same",
    )?;
    GraphState {
        schema_version: crate::graph::GRAPH_SCHEMA_VERSION,
        retained_output_state: true,
        actions: BTreeMap::from([(
            "obsolete-action".to_owned(),
            ActionState {
                builder: "source".to_owned(),
                input: "app|lib/removed.txt".to_owned(),
                outputs: vec!["app|lib/obsolete.out".to_owned()],
                status: "success".to_owned(),
                ..ActionState::default()
            },
        )]),
        output_locations: BTreeMap::from([("app|lib/obsolete.out".to_owned(), false)]),
        ..GraphState::default()
    }
    .save(&root.join(".dart_tool/build_runner_accelerator/graph-v3.bin"))
}

fn assert_recovered_fixture(root: &std::path::Path) -> io::Result<()> {
    let graph = root.join(".dart_tool/build_runner_accelerator/graph-v3.bin");
    super::recovery::recover(&graph)?;
    super::recovery::recover(&graph)?;
    assert_eq!(fs::read(root.join("lib/updated.out"))?, b"old source");
    assert_eq!(fs::read(root.join("lib/obsolete.out"))?, b"obsolete source");
    assert_eq!(fs::read(root.join("lib/handwritten.txt"))?, b"handwritten");
    assert_eq!(fs::read(root.join("lib/edited.dart"))?, b"class Model {}\n");
    assert_eq!(
        fs::read(root.join(".dart_tool/build_runner_accelerator/cache/app/lib/old.cache"))?,
        b"obsolete cache"
    );
    assert!(
        !root
            .join(".dart_tool/build_runner_accelerator/cache/app/lib/new.cache")
            .exists()
    );
    assert_eq!(fs::read(root.join("lib/unchanged.out"))?, b"same");
    assert_eq!(fs::read(root.join("lib/recreated.out"))?, b"same");
    assert_eq!(
        fs::read(root.join(".dart_tool/build_runner_accelerator/cache/app/lib/recreated.cache"))?,
        b"same"
    );
    let restored = super::recovery::recover_and_load(&graph)?;
    assert!(restored.config_digest.is_empty());
    assert!(restored.retained_output_state);
    assert_eq!(
        restored.actions["obsolete-action"].outputs,
        ["app|lib/obsolete.out"]
    );
    assert_eq!(
        restored.output_locations.get("app|lib/obsolete.out"),
        Some(&false)
    );
    recovery_commit_fixture(root)?;
    assert_eq!(
        fs::read(root.join("lib/edited.dart"))?,
        b"part '_br_/edited.part.dart';\nclass Model {}\n"
    );
    assert_eq!(fs::read(root.join("lib/updated.out"))?, b"new source");
    assert!(!root.join("lib/obsolete.out").exists());
    assert!(
        !root
            .join(".dart_tool/build_runner_accelerator/cache/app/lib/old.cache")
            .exists()
    );
    assert_eq!(
        fs::read(root.join(".dart_tool/build_runner_accelerator/cache/app/lib/new.cache"))?,
        b"new cache"
    );
    assert!(!super::recovery::pending(&graph));
    Ok(())
}

#[test]
fn interrupted_commit_boundaries_restore_outputs_and_graph() -> io::Result<()> {
    for point in [
        "after_deletions",
        "after_output",
        "before_graph",
        "after_graph",
    ] {
        let temporary = TemporaryWorkspace::new()?;
        seed_recovery_fixture(&temporary.0)?;
        thread_local! { static POINT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) }; }
        POINT.with(|value| *value.borrow_mut() = point.to_owned());
        super::commit::COMMIT_BOUNDARY.with(|hook| {
            *hook.borrow_mut() = Some(|name| {
                POINT.with(|point| {
                    if name == *point.borrow() {
                        Err(io::Error::other("injected I/O failure"))
                    } else {
                        Ok(())
                    }
                })
            })
        });
        let result = recovery_commit_fixture(&temporary.0);
        super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
        assert!(result.is_err(), "{point}");
        assert_recovered_fixture(&temporary.0)?;
    }
    Ok(())
}

#[test]
fn source_edit_during_publication_is_preserved_and_blocks_recovery() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    seed_recovery_fixture(&temporary.0)?;
    thread_local! { static EDIT_ROOT: std::cell::RefCell<PathBuf> = const { std::cell::RefCell::new(PathBuf::new()) }; }
    EDIT_ROOT.with(|root| *root.borrow_mut() = temporary.0.clone());
    super::commit::COMMIT_BOUNDARY.with(|hook| {
        *hook.borrow_mut() = Some(|name| {
            if name == "after_output" {
                EDIT_ROOT.with(|root| {
                    fs::write(root.borrow().join("lib/edited.dart"), b"user edit\n")
                })?;
            }
            Ok(())
        });
    });
    let result = recovery_commit_fixture(&temporary.0);
    super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
    assert!(result.is_err());
    let source = temporary.0.join("lib/edited.dart");
    assert_eq!(fs::read(&source)?, b"user edit\n");
    let graph = temporary
        .0
        .join(".dart_tool/build_runner_accelerator/graph-v3.bin");
    assert!(super::recovery::pending(&graph));
    assert!(super::recovery::recover(&graph).is_err());
    assert_eq!(fs::read(&source)?, b"user edit\n");
    fs::write(source, b"class Model {}\n")?;
    assert_recovered_fixture(&temporary.0)
}

#[test]
fn graph_save_io_failure_preserves_undo_evidence() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    seed_recovery_fixture(&temporary.0)?;
    let blocked = temporary
        .0
        .join(".dart_tool/build_runner_accelerator/graph-v3.bin.tmp");
    fs::create_dir(&blocked)?;
    assert!(recovery_commit_fixture(&temporary.0).is_err());
    fs::remove_dir(&blocked)?;
    assert_recovered_fixture(&temporary.0)
}

#[test]
fn recovery_refuses_external_edits_without_deleting_handwritten_files() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    seed_recovery_fixture(&temporary.0)?;
    super::commit::COMMIT_BOUNDARY
        .with(|hook| *hook.borrow_mut() = Some(|_| Err(io::Error::other("injected"))));
    let result = recovery_commit_fixture(&temporary.0);
    super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
    assert!(result.is_err());
    fs::write(temporary.0.join("lib/updated.out"), b"manual edit")?;
    let graph = temporary
        .0
        .join(".dart_tool/build_runner_accelerator/graph-v3.bin");
    let error = super::recovery::recover_and_load(&graph)
        .unwrap_err()
        .to_string();
    assert!(error.contains("move externally edited files aside"));
    assert!(super::recovery::pending(&graph));
    assert_eq!(
        fs::read(temporary.0.join("lib/updated.out"))?,
        b"manual edit"
    );
    fs::remove_file(temporary.0.join("lib/updated.out"))?;
    assert_recovered_fixture(&temporary.0)
}

#[test]
fn killed_commit_child() -> io::Result<()> {
    let Some(root) = std::env::var_os("ACCELERATOR_TEST_COMMIT_ROOT") else {
        return Ok(());
    };
    super::commit::COMMIT_BOUNDARY.with(|hook| {
        *hook.borrow_mut() = Some(|name| {
            if name == std::env::var("ACCELERATOR_TEST_COMMIT_POINT").unwrap() {
                use std::io::Write;
                println!("COMMIT_BOUNDARY_READY");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                panic!("parent must kill this process");
            }
            Ok(())
        })
    });
    recovery_commit_fixture(&PathBuf::from(root))
}

#[test]
fn process_kill_at_commit_boundaries_needs_no_exit_cleanup() -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    for point in [
        "after_deletions",
        "output_temporary_created",
        "after_output",
        "after_graph",
    ] {
        let temporary = TemporaryWorkspace::new()?;
        seed_recovery_fixture(&temporary.0)?;
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "build::tests::killed_commit_child",
                "--nocapture",
            ])
            .env("ACCELERATOR_TEST_COMMIT_ROOT", &temporary.0)
            .env("ACCELERATOR_TEST_COMMIT_POINT", point)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line)?,
                0,
                "child exited before {point}"
            );
            if line.trim() == "COMMIT_BOUNDARY_READY" {
                break;
            }
        }
        child.kill()?;
        assert!(!child.wait()?.success());
        assert_recovered_fixture(&temporary.0)?;
    }
    Ok(())
}

/// Test-only real CLI adapter: the production executable contains no fault
/// injection environment variables or blocking hooks.
#[test]
fn native_commit_process_child() -> io::Result<()> {
    let Ok(arguments) = std::env::var("ACCELERATOR_TEST_NATIVE_ARGUMENTS") else {
        return Ok(());
    };
    let arguments: Vec<String> = serde_json::from_str(&arguments)?;
    let options = crate::cli::Options::parse(arguments.into_iter())?;
    let _lock = crate::workspace_lock::WorkspaceLock::acquire(&options.root)?;
    super::commit::COMMIT_BOUNDARY.with(|hook| {
        *hook.borrow_mut() = Some(|name| {
            thread_local! { static FIRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
            if std::env::var("ACCELERATOR_TEST_COMMIT_POINT")
                .ok()
                .as_deref()
                == Some(name) && !FIRED.with(|fired| fired.replace(true))
            {
                use std::io::Write;
                println!("COMMIT_BOUNDARY_READY");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                return Err(io::Error::other("test publication I/O error"));
            }
            Ok(())
        })
    });
    match options.command.as_str() {
        "watch" => crate::watch::run(&options),
        _ => super::run(&options),
    }
}

#[test]
fn interrupted_recovery_is_repeatable() -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let temporary = TemporaryWorkspace::new()?;
    seed_recovery_fixture(&temporary.0)?;
    super::commit::COMMIT_BOUNDARY
        .with(|hook| *hook.borrow_mut() = Some(|_| Err(io::Error::other("injected"))));
    let result = recovery_commit_fixture(&temporary.0);
    super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
    assert!(result.is_err());
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "build::tests::killed_commit_child",
            "--nocapture",
        ])
        .env("ACCELERATOR_TEST_COMMIT_ROOT", &temporary.0)
        .env("ACCELERATOR_TEST_COMMIT_POINT", "after_restore")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        if line?.trim() == "COMMIT_BOUNDARY_READY" {
            child.kill()?;
            assert!(!child.wait()?.success());
            return assert_recovered_fixture(&temporary.0);
        }
    }
    panic!("recovery child exited without reaching restore boundary");
}

#[test]
fn only_check_refuses_pending_recovery_without_mutating_outputs_or_graph() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    seed_recovery_fixture(&temporary.0)?;
    super::commit::COMMIT_BOUNDARY.with(|hook| {
        *hook.borrow_mut() = Some(|name| {
            if name == "after_output" {
                Err(io::Error::other("injected"))
            } else {
                Ok(())
            }
        });
    });
    let result = recovery_commit_fixture(&temporary.0);
    super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
    assert!(result.is_err());
    let graph = temporary
        .0
        .join(".dart_tool/build_runner_accelerator/graph-v3.bin");
    let old_graph = fs::read(&graph)?;
    let output = fs::read(temporary.0.join("lib/updated.out"))?;
    let options = crate::cli::Options::parse(
        [
            "build".to_owned(),
            "--root".to_owned(),
            temporary.0.to_string_lossy().into_owned(),
            "--only-check".to_owned(),
        ]
        .into_iter(),
    )?;
    let error = super::run(&options).unwrap_err().to_string();
    assert!(error.contains("without --only-check"), "{error}");
    assert!(super::recovery::pending(&graph));
    assert_eq!(fs::read(&graph)?, old_graph);
    assert_eq!(fs::read(temporary.0.join("lib/updated.out"))?, output);
    assert!(!temporary.0.join("lib/obsolete.out").exists());
    assert_recovered_fixture(&temporary.0)
}

#[test]
fn deletion_io_error_does_not_silently_publish_a_graph() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    seed_recovery_fixture(&temporary.0)?;
    thread_local! { static ROOT: std::cell::RefCell<PathBuf> = const { std::cell::RefCell::new(PathBuf::new()) }; }
    ROOT.with(|root| *root.borrow_mut() = temporary.0.clone());
    super::commit::COMMIT_BOUNDARY.with(|hook| {
        *hook.borrow_mut() = Some(|name| {
            if name == "before_deletions" {
                ROOT.with(|root| {
                    let path = root.borrow().join("lib/obsolete.out");
                    fs::remove_file(&path)?;
                    fs::create_dir(path)
                })?;
            }
            Ok(())
        });
    });
    let graph = temporary
        .0
        .join(".dart_tool/build_runner_accelerator/graph-v3.bin");
    let before = fs::read(&graph)?;
    let result = recovery_commit_fixture(&temporary.0);
    super::commit::COMMIT_BOUNDARY.with(|hook| *hook.borrow_mut() = None);
    assert!(result.is_err());
    assert_eq!(fs::read(&graph)?, before);
    assert!(super::recovery::pending(&graph));
    // An unexpected directory is not recursively deleted by recovery.
    assert!(super::recovery::recover(&graph).is_err());
    assert!(temporary.0.join("lib/obsolete.out").is_dir());
    fs::remove_dir(temporary.0.join("lib/obsolete.out"))?;
    assert_recovered_fixture(&temporary.0)
}

#[test]
fn filtered_retention_preserves_bytes_without_recording_implicit_history() -> io::Result<()> {
    use super::commit::{CommitInputs, commit};
    use super::transaction::PendingTransaction;
    use crate::snapshot::AssetSnapshot;

    for (explicit_keep, prior_history) in [(false, false), (true, false), (false, true)] {
        let temporary = TemporaryWorkspace::new()?;
        let workspace = Workspace::load(temporary.0.clone())?;
        let builder = configured_builder("seed", "app:default", 0, 0);
        let config = dirty_test_config(std::slice::from_ref(&builder));
        let output = "app|lib/retained.out".to_owned();
        let spec = build_spec(&builder, "app|lib/input.txt", &[&output]);
        let digest = crate::digest::digest_bytes(b"generated");
        fs::write(temporary.0.join("lib/input.txt"), b"input")?;
        fs::write(temporary.0.join("lib/retained.out"), b"manual edit")?;
        let initial = BTreeMap::from([(
            output.clone(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: digest.clone(),
                size: 9,
            },
        )]);
        let generated = BTreeSet::from([output.clone()]);
        let observed = BTreeMap::new();
        let mut state = GraphState {
            assets: initial.clone(),
            was_filtered: true,
            retained_output_state: prior_history,
            actions: BTreeMap::from([(
                spec.action_key(),
                ActionState {
                    builder: builder.definition.id.clone(),
                    input: spec.input.clone(),
                    outputs: vec![output.clone()],
                    output_digests: BTreeMap::from([(output.clone(), digest.clone())]),
                    status: "success".into(),
                    ..ActionState::default()
                },
            )]),
            ..GraphState::default()
        };
        let transaction = PendingTransaction::new(&[], &state, vec![]);
        let path = temporary.0.join(".dart_tool/graph-v3.bin");
        commit(
            &mut state,
            CommitInputs {
                only_check: false,
                keep_modified_outputs: true,
                explicit_keep_modified_outputs: explicit_keep,
                workspace: &workspace,
                state_path: &path,
                build_config: &config,
                config_digest: "config".into(),
                scanned_packages: &BTreeSet::from(["app".to_owned()]),
                expected_outputs: generated.clone(),
                source_snapshot_evidence: None,
                filtered_snapshot_evidence: Some((&initial, &generated, &observed)),
                scan_policy: None,
                transaction,
            },
        )?;
        assert_eq!(
            fs::read(temporary.0.join("lib/retained.out"))?,
            b"manual edit"
        );
        assert_eq!(state.assets[&output].digest, digest);
        assert_eq!(state.assets[&output].stamp, None);
        assert_eq!(state.retained_output_state, explicit_keep || prior_history);
        assert_eq!(super::recovery::recover_and_load(&path)?, state);
    }
    Ok(())
}

#[test]
fn shared_contributions_are_not_skipped_by_part_directive_filter() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let builder = configured_builder("part", "app:default", 0, 0);
    let input = "app|lib/model.dart";
    let mut spec = build_spec(&builder, input, &["app|lib/model.g.dart"]);
    let action = Arc::get_mut(&mut spec).unwrap();
    Arc::get_mut(&mut action.instance)
        .unwrap()
        .part_directive_suffix = Some(".g.dart".into());
    let overlay = BTreeMap::from([(input.to_owned(), Arc::from(&b"class Model {}"[..]))]);
    assert!(super::part_directive::part_directive_skips(
        &workspace, &overlay, &spec
    ));
    let action = Arc::get_mut(&mut spec).unwrap();
    let instance = Arc::get_mut(&mut action.instance).unwrap();
    Arc::make_mut(&mut instance.builder).adds_to_library = true;
    assert!(!super::part_directive::part_directive_skips(
        &workspace, &overlay, &spec
    ));
    Ok(())
}

#[test]
fn trigger_preskip_predicate_handles_annotation_import_and_ambiguous_forms() {
    use super::trigger_preskip::trigger_preskip_proves_untriggered;
    use crate::builder::BuilderTrigger;

    let ann = |value: &str| BuilderTrigger {
        kind: "annotation".into(),
        value: value.into(),
    };
    let imp = |value: &str| BuilderTrigger {
        kind: "import".into(),
        value: value.into(),
    };

    // Empty triggers and unknown kinds are conservatively kept.
    assert!(!trigger_preskip_proves_untriggered("class Plain {}", &[]));
    assert!(!trigger_preskip_proves_untriggered(
        "class Plain {}",
        &[BuilderTrigger {
            kind: "unknown".into(),
            value: "Foo".into(),
        }]
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "class Plain {}",
        &[
            ann("Deprecated"),
            BuilderTrigger {
                kind: "future_kind".into(),
                value: "Bar".into(),
            }
        ]
    ));

    // Annotation triggers: absent name and no `part` substring -> skip.
    let ann_triggers = [ann("Deprecated")];
    assert!(trigger_preskip_proves_untriggered(
        "import 'package:other/other.dart';\nclass Plain {}\n",
        &ann_triggers
    ));
    // Annotation name present (even in comment or identifier) -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "// Deprecated note\nclass Plain {}\n",
        &ann_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "@Deprecated('x')\nclass Plain {}\n",
        &ann_triggers
    ));
    // `part` substring present with an annotation trigger -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "part 'other.dart';\nclass Plain {}\n",
        &ann_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "final departure = 1;\nclass Plain {}\n",
        &ann_triggers
    ));

    // Import-only triggers can still skip even when `part` is present.
    let imp_triggers = [imp("foo/bar.dart")];
    assert!(trigger_preskip_proves_untriggered(
        "part 'model.g.dart';\nimport 'package:other/baz.dart';\nclass Plain {}\n",
        &imp_triggers
    ));
    // Matching package URI -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import \"package:foo/bar.dart\";\n",
        &imp_triggers
    ));
    // Other imports only -> skip.
    assert!(trigger_preskip_proves_untriggered(
        "import 'dart:async';\nimport 'package:foo/other.dart';\nimport 'relative.dart';\n",
        &imp_triggers
    ));
    // Adjacent string literals -> ambiguous -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:' 'foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:other/' /* note */ r'x.dart';\n",
        &imp_triggers
    ));
    // Escaped URI -> ambiguous -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:foo\\u002fbar.dart';\n",
        &imp_triggers
    ));
    // Interpolation in non-raw string -> ambiguous -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:foo/$name.dart';\n",
        &imp_triggers
    ));
    // Raw string URI matching -> keep; non-matching raw string with `$` -> skip.
    assert!(!trigger_preskip_proves_untriggered(
        "import r'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import r\"package:foo/bar.dart\";\n",
        &imp_triggers
    ));
    assert!(trigger_preskip_proves_untriggered(
        "import r'package:other/$name.dart';\n",
        &imp_triggers
    ));
    // Triple-quoted URIs matching -> keep (including raw and leading newline).
    assert!(!trigger_preskip_proves_untriggered(
        "import '''package:foo/bar.dart''';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import \"\"\"package:foo/bar.dart\"\"\";\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import r'''package:foo/bar.dart''';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import '''\npackage:foo/bar.dart''';\n",
        &imp_triggers
    ));
    // Triple-quoted URIs are always ambiguous (Dart strips a
    // whitespace-only first line), even when they do not match.
    assert!(!trigger_preskip_proves_untriggered(
        "import '''package:other/x.dart''';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import '''  \npackage:foo/bar.dart''';\n",
        &imp_triggers
    ));
    // Unrecognized separators after `import` fail closed: the analyzer's
    // error recovery can still produce a matching ImportDirective.
    for separator in [
        "\u{00a0}", "\u{feff}", "\u{200b}", "\u{2028}", "\u{000b}", "\u{0000}",
    ] {
        assert!(
            !trigger_preskip_proves_untriggered(
                &format!("import{separator}'package:foo/bar.dart';\n"),
                &imp_triggers
            ),
            "separator {separator:?} must keep the action"
        );
    }
    // `import` in comment followed by non-quote -> skip.
    assert!(trigger_preskip_proves_untriggered(
        "// import foo from bar\nclass Plain {}\n",
        &imp_triggers
    ));
    // Many `import` occurrences in comments exhaust the trivia-scan budget
    // and conservatively keep the action instead of scanning quadratically.
    assert!(!trigger_preskip_proves_untriggered(
        &format!("{}class Plain {{}}\n", "// import\n".repeat(2000)),
        &imp_triggers
    ));
    // Deferred import with matching URI -> keep; non-matching deferred -> skip.
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:foo/bar.dart' deferred as foo;\n",
        &imp_triggers
    ));
    assert!(trigger_preskip_proves_untriggered(
        "import 'package:other/baz.dart' deferred as other;\n",
        &imp_triggers
    ));
    // Import with comments between keyword and URI matching -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "import /* note */ 'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import /* outer /* inner */ still */ 'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import // note\n'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import // note\r'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    // Unterminated comment or string literal -> ambiguous -> keep.
    assert!(!trigger_preskip_proves_untriggered(
        "import /* unterminated 'package:other/a.dart';",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:other/unterminated",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import '''package:other/unterminated",
        &imp_triggers
    ));
    // Stray quote inside a preceding comment cannot swallow a real import.
    assert!(!trigger_preskip_proves_untriggered(
        "/* import 'foo */ import 'package:foo/bar.dart'; /* ' */\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "/* import '''foo */ import 'package:foo/bar.dart'; /* ''' */\n",
        &imp_triggers
    ));
    // Word-boundary checks: identifiers containing `import` are ignored, while
    // non-identifier punctuation immediately before/after `import` is scanned.
    assert!(trigger_preskip_proves_untriggered(
        "final myimport = 'package:foo/bar.dart';\nfinal imported = 'package:foo/bar.dart';\n",
        &imp_triggers
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "@a()import'package:foo/bar.dart';\n",
        &imp_triggers
    ));

    // Combined import + annotation triggers: both must be proven untriggered.
    let combined = [imp("foo/bar.dart"), ann("Deprecated")];
    assert!(trigger_preskip_proves_untriggered(
        "import 'package:other/a.dart';\nclass Plain {}\n",
        &combined
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:foo/bar.dart';\nclass Plain {}\n",
        &combined
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "import 'package:other/a.dart';\n@Deprecated('x')\nclass Plain {}\n",
        &combined
    ));
    assert!(!trigger_preskip_proves_untriggered(
        "part 'a.part';\nclass Plain {}\n",
        &combined
    ));
}

#[test]
fn prefilters_prioritize_part_and_classify_the_visible_input() -> io::Result<()> {
    use super::prefilter::{PrefilterDecision::*, Prefilters};
    use crate::builder::BuilderTrigger;

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let input = "app|lib/model.dart";
    let mut builder = configured_builder("trig", "app:default", 0, 0);
    builder
        .options
        .insert("run_only_if_triggered".into(), true.into());
    Arc::make_mut(&mut builder.definition)
        .triggers
        .push(BuilderTrigger {
            kind: "import".into(),
            value: "foo/bar.dart".into(),
        });
    let mut spec = build_spec(&builder, input, &["app|lib/model.g.dart"]);
    let action = Arc::get_mut(&mut spec).unwrap();
    Arc::get_mut(&mut action.instance)
        .unwrap()
        .part_directive_suffix = Some(".g.dart".into());

    let disk = BTreeMap::new();
    let both = Prefilters {
        part: true,
        trigger: true,
    };
    assert_eq!(both.classify(&workspace, &disk, &spec), Dispatch);
    fs::create_dir_all(workspace.root.join("lib"))?;
    fs::write(workspace.root.join("lib/model.dart"), "class Model {}")?;
    // Both proofs hold for the disk input. Only one result may be recorded.
    for (part, trigger, expected) in [
        (true, true, PartEmpty),
        (false, true, NotTriggered),
        (true, false, PartEmpty),
        (false, false, Dispatch),
    ] {
        let filters = Prefilters { part, trigger };
        assert_eq!(filters.classify(&workspace, &disk, &spec), expected);
    }

    let classify = |source: &[u8]| {
        let overlay = BTreeMap::from([(input.to_owned(), Arc::from(source))]);
        both.classify(&workspace, &overlay, &spec)
    };
    assert_eq!(classify(b"part 'model.g.dart';"), NotTriggered);
    assert_eq!(
        classify(b"import 'package:foo/bar.dart'; part 'model.g.dart';"),
        Dispatch
    );
    assert_eq!(
        classify(br"import 'package:foo/\x62ar.dart'; part 'model.g.dart';"),
        Dispatch
    );
    assert_eq!(classify(&[0xff]), Dispatch);
    Ok(())
}

#[test]
fn trigger_preskip_spec_gating_and_result_recording() -> io::Result<()> {
    use super::trigger_preskip::{not_triggered_build_result, trigger_preskip_skips};
    use crate::builder::{BuilderKind, BuilderTrigger};

    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;
    let input = "app|lib/model.dart";
    let mut builder = configured_builder("trig", "app:default", 0, 0);
    builder.options.insert(
        "run_only_if_triggered".into(),
        serde_json::Value::Bool(true),
    );
    Arc::make_mut(&mut builder.definition).triggers = vec![
        BuilderTrigger {
            kind: "import".into(),
            value: "foo/bar.dart".into(),
        },
        BuilderTrigger {
            kind: "annotation".into(),
            value: "Deprecated".into(),
        },
    ];
    let mut spec = build_spec(&builder, input, &["app|lib/model.out.dart"]);
    let overlay = BTreeMap::from([(input.to_owned(), Arc::from(&b"class Model {}\n"[..]))]);

    // Eligible normal action with untriggered overlay input -> skip.
    assert!(trigger_preskip_skips(&workspace, &overlay, &spec));

    // Missing unreadable asset -> keep.
    let empty_overlay = BTreeMap::new();
    assert!(!trigger_preskip_skips(&workspace, &empty_overlay, &spec));

    // Eligible disk input (not in overlay) -> skip when untriggered, keep when triggered.
    let disk_path = workspace.root.join("lib/model.dart");
    std::fs::create_dir_all(disk_path.parent().unwrap())?;
    std::fs::write(&disk_path, "class OnDisk {}\n")?;
    assert!(trigger_preskip_skips(&workspace, &empty_overlay, &spec));
    let triggered_overlay = BTreeMap::from([(
        input.to_owned(),
        Arc::from(&b"import 'package:foo/bar.dart';\nclass OnDisk {}\n"[..]),
    )]);
    assert!(!trigger_preskip_skips(
        &workspace,
        &triggered_overlay,
        &spec
    ));

    // Verify synthetic not_triggered result shape matches Dart worker output
    // and records cleanly into a transaction.
    let result = not_triggered_build_result(&spec);
    assert_eq!(result.status, "not_triggered");
    assert!(result.outputs.is_empty());
    assert!(result.deleted.is_empty());
    assert_eq!(result.reads, vec![input.to_owned()]);
    assert_eq!(result.stock_inputs, Some(vec![input.to_owned()]));
    assert_eq!(result.stock_globs, Some(BTreeMap::new()));
    assert!(!result.resolver_used);

    let state = GraphState::default();
    let mut transaction = super::transaction::PendingTransaction::new(
        std::slice::from_ref(&spec),
        &state,
        Vec::new(),
    );
    super::results::record_build_result(&workspace, &state, &spec, result, None, &mut transaction)?;
    let recorded = &transaction.pending_actions[&spec.action_key()];
    assert_eq!(recorded.status, "not_triggered");
    assert_eq!(recorded.reads, vec![input.to_owned()]);
    assert!(recorded.outputs.is_empty());
    assert_eq!(
        transaction.pending_stock_inputs.get(&spec.action_key()),
        Some(&Some(vec![input.to_owned()]))
    );

    // Invalid UTF-8 bytes -> keep.
    let invalid_utf8 = BTreeMap::from([(input.to_owned(), Arc::from(&[0xffu8, 0xfe][..]))]);
    assert!(!trigger_preskip_skips(&workspace, &invalid_utf8, &spec));

    // Virtual primary input -> keep even if present in overlay.
    let virtual_spec = build_spec(&builder, "app|lib/$lib$", &["app|lib/out.dart"]);
    let virtual_overlay = BTreeMap::from([(
        "app|lib/$lib$".to_owned(),
        Arc::from(&b"class Plain {}\n"[..]),
    )]);
    assert!(!trigger_preskip_skips(
        &workspace,
        &virtual_overlay,
        &virtual_spec
    ));

    // Shared-part builder (`adds_to_library: true`) -> keep.
    {
        let mut shared_builder = builder.clone();
        Arc::make_mut(&mut shared_builder.definition).adds_to_library = true;
        let shared = build_spec(&shared_builder, input, &["app|lib/model.out.dart"]);
        assert!(!trigger_preskip_skips(&workspace, &overlay, &shared));
    }

    // Post-process builder -> keep.
    {
        let mut post_builder = builder.clone();
        Arc::make_mut(&mut post_builder.definition).kind = BuilderKind::PostProcess;
        let post = build_spec(&post_builder, input, &["app|lib/model.out.dart"]);
        assert!(!trigger_preskip_skips(&workspace, &overlay, &post));
    }

    // `run_only_if_triggered` false or absent -> keep.
    {
        let mut disabled_builder = builder.clone();
        disabled_builder.options.insert(
            "run_only_if_triggered".into(),
            serde_json::Value::Bool(false),
        );
        let disabled = build_spec(&disabled_builder, input, &["app|lib/model.out.dart"]);
        assert!(!trigger_preskip_skips(&workspace, &overlay, &disabled));
        disabled_builder.options.remove("run_only_if_triggered");
        let unset = build_spec(&disabled_builder, input, &["app|lib/model.out.dart"]);
        assert!(!trigger_preskip_skips(&workspace, &overlay, &unset));
    }

    // Empty triggers -> keep.
    {
        let action = Arc::get_mut(&mut spec).unwrap();
        let instance = Arc::get_mut(&mut action.instance).unwrap();
        Arc::make_mut(&mut instance.builder).triggers.clear();
        assert!(!trigger_preskip_skips(&workspace, &overlay, &spec));
    }
    Ok(())
}

#[test]
fn shared_contributions_invalidate_later_resolvers_but_not_unrelated_or_plain_reads() {
    let mut contributor = configured_builder("shared", "app:default", 0, 1);
    Arc::make_mut(&mut contributor.definition).adds_to_library = true;
    let producer = build_spec(&contributor, "app|lib/model.dart", &[]);
    let early = build_spec(
        &configured_builder("early", "app:default", 0, 0),
        "app|lib/early.dart",
        &[],
    );
    let later = build_spec(
        &configured_builder("later", "app:default", 0, 3),
        "app|lib/importer.dart",
        &[],
    );
    let plain = build_spec(
        &configured_builder("plain", "app:default", 0, 3),
        "app|lib/plain.txt",
        &[],
    );
    let unrelated = build_spec(
        &configured_builder("other", "app:default", 0, 3),
        "app|lib/other.dart",
        &[],
    );
    let specs = vec![
        producer.clone(),
        early.clone(),
        later.clone(),
        plain.clone(),
        unrelated.clone(),
    ];
    let mut state = GraphState::default();
    for spec in &specs {
        let resolving =
            spec.action_key() == early.action_key() || spec.action_key() == later.action_key();
        state.actions.insert(
            spec.action_key(),
            ActionState {
                input: spec.input.clone(),
                status: "success".into(),
                reads: vec![if spec.action_key() == plain.action_key() {
                    "app|lib/model.dart".into()
                } else {
                    spec.input.clone()
                }],
                resolver_entrypoints: if resolving {
                    vec![spec.input.clone()]
                } else {
                    Vec::new()
                },
                ..ActionState::default()
            },
        );
        if resolving {
            state.resolver_dep_graph.insert(
                spec.input.clone(),
                vec!["app|lib/model.dart".into()].into_iter().collect(),
            );
        }
    }
    let mut dirty = vec![producer.clone()];
    expand_dirty_dependents(&mut dirty, &specs, &state);
    assert_eq!(
        dirty
            .iter()
            .map(|spec| spec.action_key())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([producer.action_key(), later.action_key()])
    );
    // A physical directive edit also invalidates plain readers, using newly
    // observed edges from this transaction rather than only committed reads.
    let staged = BTreeMap::from([(
        unrelated.action_key(),
        ActionState {
            reads: vec!["app|lib/model.dart".into()],
            ..state.actions[&unrelated.action_key()].clone()
        },
    )]);
    let replay = super::dirty::replay_after_source_edits(
        &specs,
        &state,
        &staged,
        &BTreeSet::from(["app|lib/model.dart".into()]),
        &BTreeSet::new(),
    );
    let keys: BTreeSet<_> = replay.dirty.iter().map(|spec| spec.action_key()).collect();
    assert!(keys.contains(&plain.action_key()));
    assert!(keys.contains(&early.action_key()));
    assert!(keys.contains(&unrelated.action_key()));
}

#[cfg(unix)]
#[test]
fn filtered_pool_initialization_sequence_and_stale_report_drain() -> io::Result<()> {
    use crate::build_filter::BuildFilter;
    use crate::builder::{BuilderExtension, InputMatch};
    use crate::worker::{BuildRequest, WorkerPool};

    let mut copy = configured_builder("copy", "app:default", 0, 0);
    Arc::make_mut(&mut copy.definition).extensions = vec![BuilderExtension {
        input_suffix: ".dart".into(),
        input_match: InputMatch::Suffix,
        input_is_anchored: false,
        output_suffixes: vec![".out.dart".into()],
    }];
    let config = dirty_test_config(&[copy.clone()]);
    let basic_caps = [
        "asset-rpc-binary-read-v1",
        "build-result-binary-v1",
        "api-fingerprints-v1",
        "shared-blocked-assets-v1",
        "reset-overlay-blob-v1",
    ];

    // Part A: resident pool carrying stale resolver reports and a preflight mark.
    {
        let temporary = TemporaryWorkspace::new()?;
        let root = &temporary.0;
        let workspace = Workspace::load(root.clone())?;
        fs::write(workspace.path_for_asset("app|lib/a.dart")?, b"class A {}\n")?;
        fs::write(
            workspace.path_for_asset("app|lib/stale.dart")?,
            b"class Stale {}\n",
        )?;
        fs::write(
            workspace.path_for_asset("app|lib/stale_dep.dart")?,
            b"class Dep {}\n",
        )?;

        let mut state = GraphState::default();
        let packages = BTreeSet::from(["app".to_owned()]);
        let config_digest = crate::builder::config_digest(&workspace, &config)?;
        let (snapshot, _, _) = super::snapshot::scan_committed(
            &workspace, &state, &config, &packages, None, None, None,
        )?;
        let plan =
            super::planning::create(&workspace, &state, &config, &snapshot, &BTreeSet::new())?;
        let expected_digests = crate::snapshot::asset_digests(&snapshot, plan.expected_outputs());
        let stale_digest = snapshot["app|lib/stale.dart"]
            .digest
            .strip_prefix("b3-")
            .unwrap()
            .to_owned();
        let fresh_digest = snapshot["app|lib/a.dart"]
            .digest
            .strip_prefix("b3-")
            .unwrap()
            .to_owned();

        let mut mock = MockCutoffWorker::new(root, "filtered-resident.sh")?;
        // Capabilities omit shared-library-parts-v1, pinning that filtered does
        // not enable native_overlay.
        mock.control_with_capabilities("initialized", &basic_caps)?;
        mock.batch_with_reports(
            vec![MockCutoffWorker::output_result(
                "app|lib/a.out.dart",
                b"old",
            )],
            json!({"app|lib/stale.dart": ["app|lib/stale_dep.dart"]}),
            Some(
                json!({"app|lib/stale.dart": {"digest": stale_digest, "fingerprint": "stale-fp"}}),
            ),
            b"old",
        )?;
        // Filtered cycle: initialize must run (reset on matching resident
        // signature, ignoring the preflight mark), then full reset_resolver,
        // then build.
        mock.control("reset")?;
        mock.control("reset_resolver")?;
        mock.filtered_result(
            ("app|lib/a.out.dart", b"fresh"),
            json!({"app|lib/a.dart": ["app|lib/stale_dep.dart"]}),
            json!({"app|lib/a.dart": {"digest": fresh_digest, "fingerprint": "fresh-fp"}}),
            &["app|lib/a.dart"],
        )?;
        // Second cycle fails during initialize (reset) after stale reports are
        // seeded again, verifying that draining happens before fallible setup.
        mock.batch_with_reports(
            vec![MockCutoffWorker::output_result(
                "app|lib/a.out.dart",
                b"old",
            )],
            json!({"app|lib/stale.dart": ["app|lib/stale_dep.dart"]}),
            Some(
                json!({"app|lib/stale.dart": {"digest": stale_digest, "fingerprint": "stale-fp"}}),
            ),
            b"old",
        )?;
        mock.error_control("injected reset failure")?;
        let total_steps = mock.step;

        let executable = mock.executable.to_str().unwrap();
        let options = crate::cli::Options::parse(
            [
                "watch",
                "--root",
                root.to_str().unwrap(),
                "--dart",
                executable,
                "--worker",
                executable,
                "--jobs",
                "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        let mut pool = WorkerPool::start(&workspace, executable, executable, 1, false)?;
        pool.set_retained_output_guard(true);
        pool.initialize(
            &workspace,
            "app",
            &config_digest,
            config.phase_count(),
            &BTreeSet::new(),
        )?;
        let dummy_spec = build_spec(&copy, "app|lib/a.dart", &["app|lib/a.out.dart"]);
        let _ = pool.build_parallel(
            &workspace,
            &[BuildRequest::from_spec(
                &dummy_spec,
                None,
                dummy_spec.outputs.clone(),
            )],
            &BTreeMap::new(),
            &BTreeSet::new(),
            &plan.visibility,
        )?;
        // Leave the stale reports undrained and set a preflight mark.
        pool.mark_preflight_initialization();

        let state_path = super::graph_path(&workspace);
        super::filtered::run(
            &options,
            Some(&mut pool),
            &workspace,
            &mut state,
            &config,
            &config_digest,
            &state_path,
            &packages,
            &plan,
            &[BuildFilter::parse("lib/a.out.dart")?],
            false,
            &snapshot,
            &BTreeSet::new(),
            true,
            &crate::snapshot::ScanPolicy::new(&workspace),
            std::time::Instant::now(),
        )?;

        assert_eq!(pool.asset_digests(), Some(&expected_digests));
        let saved = super::recovery::recover_and_load(&state_path)?;
        assert!(
            !saved.resolver_dep_graph.contains_key("app|lib/stale.dart"),
            "stale dep_graph entry leaked into committed state"
        );
        assert!(
            !saved.asset_fingerprints.contains_key("app|lib/stale.dart"),
            "stale api_fingerprint leaked into committed state"
        );
        assert_eq!(
            saved.resolver_dep_graph.get("app|lib/a.dart"),
            Some(&vec!["app|lib/stale_dep.dart".to_owned()])
        );
        assert_eq!(
            saved
                .asset_fingerprints
                .get("app|lib/a.dart")
                .map(|record| record.fingerprint.as_str()),
            Some("fresh-fp")
        );

        let requests = read_resolved_worker_requests(root, 5);
        assert_eq!(requests[2]["type"], "reset");
        assert_eq!(requests[3]["type"], "reset_resolver");
        assert_eq!(requests[3]["incremental"], false);
        assert_eq!(requests[4]["type"], "build");

        // Seed stale reports again and force initialize to fail; the resident
        // pool must already be drained when the error returns.
        let _ = pool.build_parallel(
            &workspace,
            &[BuildRequest::from_spec(
                &dummy_spec,
                None,
                dummy_spec.outputs.clone(),
            )],
            &BTreeMap::new(),
            &BTreeSet::new(),
            &plan.visibility,
        )?;
        let mut fresh_state = GraphState::default();
        let err = super::filtered::run(
            &options,
            Some(&mut pool),
            &workspace,
            &mut fresh_state,
            &config,
            &config_digest,
            &state_path,
            &packages,
            &plan,
            &[BuildFilter::parse("lib/a.out.dart")?],
            false,
            &snapshot,
            &BTreeSet::new(),
            true,
            &crate::snapshot::ScanPolicy::new(&workspace),
            std::time::Instant::now(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("injected reset failure"), "{err}");
        assert!(pool.take_dep_graph().is_empty());
        assert!(pool.take_api_fingerprints().is_empty());
        assert!(
            !root
                .join(format!("request-{}.json", total_steps + 1))
                .exists()
        );
    }

    // Part B: deferred resident pool stays unstarted when no roots are dirty,
    // then prepares -> sets guard/digests -> initializes -> resets resolver.
    {
        let temporary = TemporaryWorkspace::new()?;
        let root = &temporary.0;
        let workspace = Workspace::load(root.clone())?;
        fs::write(workspace.path_for_asset("app|lib/a.dart")?, b"class A {}\n")?;

        let mut state = GraphState::default();
        let packages = BTreeSet::from(["app".to_owned()]);
        let config_digest = crate::builder::config_digest(&workspace, &config)?;
        let (snapshot, _, _) = super::snapshot::scan_committed(
            &workspace, &state, &config, &packages, None, None, None,
        )?;
        let plan =
            super::planning::create(&workspace, &state, &config, &snapshot, &BTreeSet::new())?;
        let mut mock = MockCutoffWorker::new(root, "filtered-deferred.sh")?;
        mock.control_with_capabilities("initialized", &basic_caps)?;
        mock.control("reset_resolver")?;
        mock.filtered_result(
            ("app|lib/a.out.dart", b"from-deferred"),
            json!({}),
            json!({}),
            &["app|lib/a.dart"],
        )?;
        let expected_steps = mock.step;

        let executable = mock.executable.to_str().unwrap();
        let options = crate::cli::Options::parse(
            [
                "watch",
                "--root",
                root.to_str().unwrap(),
                "--dart",
                executable,
                "--worker",
                executable,
                "--jobs",
                "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        let mut pool = WorkerPool::start_deferred(&workspace, executable, executable, 1, false)?;
        let state_path = super::graph_path(&workspace);

        // No matched roots: pool remains unstarted.
        super::filtered::run(
            &options,
            Some(&mut pool),
            &workspace,
            &mut state,
            &config,
            &config_digest,
            &state_path,
            &packages,
            &plan,
            &[BuildFilter::parse("lib/unrelated.out.dart")?],
            false,
            &snapshot,
            &BTreeSet::new(),
            true,
            &crate::snapshot::ScanPolicy::new(&workspace),
            std::time::Instant::now(),
        )?;
        assert_eq!(pool.metrics().worker_starts, 0);
        assert!(!root.join("request-1.json").exists());

        // Dirty root: starts worker, applies guard before initialize, then full reset.
        super::filtered::run(
            &options,
            Some(&mut pool),
            &workspace,
            &mut state,
            &config,
            &config_digest,
            &state_path,
            &packages,
            &plan,
            &[BuildFilter::parse("lib/a.out.dart")?],
            false,
            &snapshot,
            &BTreeSet::new(),
            true,
            &crate::snapshot::ScanPolicy::new(&workspace),
            std::time::Instant::now(),
        )?;
        assert_eq!(pool.metrics().worker_starts, 1);
        let requests = read_resolved_worker_requests(root, expected_steps);
        assert_eq!(requests[0]["type"], "initialize");
        assert_eq!(requests[0]["retained_output_guard"], true);
        assert_eq!(requests[1]["type"], "reset_resolver");
        assert_eq!(requests[1]["incremental"], false);
        assert_eq!(requests[2]["type"], "build");
        assert!(
            !root
                .join(format!("request-{}.json", expected_steps + 1))
                .exists()
        );
    }

    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_execution_configures_new_deferred_pool_but_preserves_borrowed_pool() -> io::Result<()>
{
    use super::execution::{ExecutionInputs, run};
    use crate::visibility::AssetVisibility;
    use crate::worker::WorkerPool;

    let make_workspace = |builder: ConfiguredBuilder,
                          input_bytes: &[u8],
                          output: &str|
     -> io::Result<(
        TemporaryWorkspace,
        Workspace,
        RustBuildConfig,
        super::planning::PlannedActions,
        BuildSpec,
    )> {
        let temporary = TemporaryWorkspace::new()?;
        let workspace = Workspace::load(temporary.0.clone())?;
        fs::write(workspace.path_for_asset("app|lib/a.dart")?, input_bytes)?;
        let spec = Arc::new(BuildAction {
            instance: Arc::new(BuilderInstance {
                builder: builder.definition.clone(),
                target: builder.target.clone(),
                package: builder.package.clone(),
                is_root: builder.is_root,
                phase: builder.phase,
                instance_key: format!(
                    "{}|{}|{}|{}",
                    builder.target, builder.definition.id, builder.phase, builder.package
                ),
                options: builder.options.clone(),
                part_directive_suffix: builder.part_directive_suffix.clone(),
                api_cutoff: false,
            }),
            input: "app|lib/a.dart".to_owned(),
            outputs: vec![output.to_owned()],
        });
        let config = dirty_test_config(&[builder]);
        let state = GraphState::default();
        let plan = super::planning::PlannedActions {
            expected_outputs: spec.outputs.iter().cloned().collect(),
            specs: vec![spec.clone()],
            shared_libraries: Default::default(),
            generated_output_locations: BTreeMap::new(),
            visibility: AssetVisibility::from_specs(std::slice::from_ref(&spec), &state, &config),
        };
        Ok((temporary, workspace, config, plan, spec))
    };

    // Case 1: Newly created deferred pool stays unstarted when all dirty actions
    // are skipped locally by prefilter.
    {
        let mut builder = configured_builder("part_only", "app:default", 0, 0);
        builder.part_directive_suffix = Some(".part.dart".into());
        let (temporary, workspace, config, plan, spec) =
            make_workspace(builder, b"class NoPart {}\n", "app|lib/a.part.dart")?;
        let root = &temporary.0;
        let mock = MockCutoffWorker::new(root, "ws-lazy.sh")?;
        let executable = mock.executable.to_str().unwrap();
        let mut options = crate::cli::Options::parse(
            [
                "build", "--dart", executable, "--worker", executable, "--jobs", "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        options
            .workspace_output_packages
            .insert("app".into(), root.clone());
        let mut state = GraphState::default();
        let dirty_plan = super::dirty::DirtyPlan {
            dirty: vec![spec],
            pending: Default::default(),
            other_dirty: Vec::new(),
            lazy_force_keys: BTreeSet::new(),
            deleted_actions: Vec::new(),
            existing_outputs: Default::default(),
        };
        let result = run(
            None,
            ExecutionInputs {
                options: &options,
                workspace: &workspace,
                state: &mut state,
                build_config: &config,
                config_digest: "config",
                plan: &plan,
                dirty_plan,
                retained_output_guard: true,
                asset_digests: BTreeMap::from([("app|lib/a.dart".into(), "b3-unused".into())]),
            },
        )?;
        assert_eq!(result.part_filtered_actions, 1);
        assert_eq!(result.pool_metrics.unwrap().worker_starts, 0);
        assert!(!root.join("request-1.json").exists());
    }

    // Case 2: Newly created deferred pool applies retained_output_guard and asset_digests.
    {
        let builder = configured_builder("copy", "app:default", 0, 0);
        let (temporary, workspace, config, plan, spec) =
            make_workspace(builder, b"class A {}\n", "app|lib/a.out.dart")?;
        let root = &temporary.0;
        let mut mock = MockCutoffWorker::new(root, "ws-owned.sh")?;
        mock.control("initialized")?;
        mock.simple_batch("success", Some(("app|lib/a.out.dart", b"owned")))?;
        let expected_steps = mock.step;

        let executable = mock.executable.to_str().unwrap();
        let mut options = crate::cli::Options::parse(
            [
                "build", "--dart", executable, "--worker", executable, "--jobs", "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        options
            .workspace_output_packages
            .insert("app".into(), root.clone());
        let mut state = GraphState::default();
        let dirty_plan = super::dirty::DirtyPlan {
            dirty: vec![spec],
            pending: Default::default(),
            other_dirty: Vec::new(),
            lazy_force_keys: BTreeSet::new(),
            deleted_actions: Vec::new(),
            existing_outputs: Default::default(),
        };
        let result = run(
            None,
            ExecutionInputs {
                options: &options,
                workspace: &workspace,
                state: &mut state,
                build_config: &config,
                config_digest: "config",
                plan: &plan,
                dirty_plan,
                retained_output_guard: true,
                asset_digests: BTreeMap::from([("app|lib/a.dart".into(), "b3-owned".into())]),
            },
        )?;
        assert_eq!(result.pool_metrics.unwrap().worker_starts, 1);
        let requests = read_resolved_worker_requests(root, expected_steps);
        assert_eq!(requests[0]["type"], "initialize");
        assert_eq!(requests[0]["retained_output_guard"], true);
        assert_eq!(requests[1]["type"], "build_batch");
        assert_eq!(
            requests[1]["asset_digests"],
            json!({"app|lib/a.dart": "b3-owned"})
        );
        assert!(
            !root
                .join(format!("request-{}.json", expected_steps + 1))
                .exists()
        );
    }

    // Case 3: Borrowed preflight pool keeps its existing retained_output_guard
    // and asset_digests without running setters.
    {
        let builder = configured_builder("copy", "app:default", 0, 0);
        let (temporary, workspace, config, plan, spec) =
            make_workspace(builder, b"class A {}\n", "app|lib/a.out.dart")?;
        let root = &temporary.0;
        let mut mock = MockCutoffWorker::new(root, "ws-borrowed.sh")?;
        mock.control("initialized")?;
        mock.simple_batch("success", Some(("app|lib/a.out.dart", b"borrowed")))?;
        let expected_steps = mock.step;

        let executable = mock.executable.to_str().unwrap();
        let mut options = crate::cli::Options::parse(
            [
                "build", "--dart", executable, "--worker", executable, "--jobs", "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        options
            .workspace_output_packages
            .insert("app".into(), root.clone());

        let preflight_digests = BTreeMap::from([("app|lib/a.dart".into(), "b3-preflight".into())]);
        let mut preflight_pool = WorkerPool::start(&workspace, executable, executable, 1, false)?;
        preflight_pool.set_retained_output_guard(false);
        preflight_pool.set_asset_digests(preflight_digests.clone());
        preflight_pool.initialize(
            &workspace,
            "app",
            "config",
            config.phase_count(),
            &BTreeSet::new(),
        )?;
        preflight_pool.mark_preflight_initialization();
        // Borrowed acquisition must not resolve a worker command: with no
        // override and no manifest entrypoint, resolution would fail.
        options.worker = None;

        let mut state = GraphState::default();
        let dirty_plan = super::dirty::DirtyPlan {
            dirty: vec![spec],
            pending: Default::default(),
            other_dirty: Vec::new(),
            lazy_force_keys: BTreeSet::new(),
            deleted_actions: Vec::new(),
            existing_outputs: Default::default(),
        };
        let result = run(
            Some(&mut preflight_pool),
            ExecutionInputs {
                options: &options,
                workspace: &workspace,
                state: &mut state,
                build_config: &config,
                config_digest: "config",
                plan: &plan,
                dirty_plan,
                // Differing values must not be applied to the borrowed preflight pool.
                retained_output_guard: true,
                asset_digests: BTreeMap::from([("app|lib/a.dart".into(), "b3-overwritten".into())]),
            },
        )?;
        assert_eq!(result.pool_metrics.unwrap().worker_starts, 1);
        assert_eq!(preflight_pool.asset_digests(), Some(&preflight_digests));
        let requests = read_resolved_worker_requests(root, expected_steps);
        assert_eq!(requests[0]["type"], "initialize");
        assert_eq!(requests[0]["retained_output_guard"], false);
        assert_eq!(requests[1]["type"], "build_batch");
        assert_eq!(
            requests[1]["asset_digests"],
            json!({"app|lib/a.dart": "b3-preflight"})
        );
        assert!(
            !root
                .join(format!("request-{}.json", expected_steps + 1))
                .exists()
        );
    }

    // Case 4: A preflight mark left by an earlier build is cleared at
    // session entry; the borrowed pool must discard the stale homogeneous
    // worker and stage this build's guard and digests instead of leaking
    // the earlier build's configuration.
    {
        let builder = configured_builder("copy", "app:default", 0, 0);
        let (temporary, workspace, config, plan, spec) =
            make_workspace(builder, b"class A {}\n", "app|lib/a.out.dart")?;
        let root = &temporary.0;
        let mut mock = MockCutoffWorker::new(root, "ws-stale-preflight.sh")?;
        mock.control("initialized")?;
        mock.simple_batch("success", Some(("app|lib/a.out.dart", b"fresh")))?;
        // The replacement worker is a second process, so replies are chosen
        // by request type (initialize id 1, batch id 2 in each process) and
        // every request is appended to requests.jsonl for assertions.
        fs::write(
            &mock.executable,
            r#"#!/bin/sh
set -eu
while :; do
    header=$(dd bs=1 count=4 2>/dev/null | od -An -tu1)
    [ -n "$header" ] || exit 0
    set -- $header
    length=$((($1 << 24) + ($2 << 16) + ($3 << 8) + $4))
    dd bs=1 count="$length" of=request-current.json 2>/dev/null
    cat request-current.json >> requests.jsonl
    printf '\n' >> requests.jsonl
    if grep -q '"type":"initialize"' request-current.json; then
        cat response-1.bin
    else
        cat response-2.bin
    fi
done
"#,
        )?;
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mock.executable, fs::Permissions::from_mode(0o700))?;
        }

        let executable = mock.executable.to_str().unwrap();
        let mut options = crate::cli::Options::parse(
            [
                "build", "--dart", executable, "--worker", executable, "--jobs", "1",
            ]
            .into_iter()
            .map(str::to_owned),
        )?;
        options
            .workspace_output_packages
            .insert("app".into(), root.clone());

        let mut pool = WorkerPool::start(&workspace, executable, executable, 1, false)?;
        pool.set_retained_output_guard(false);
        pool.set_asset_digests(BTreeMap::from([(
            "app|lib/a.dart".into(),
            "b3-stale".into(),
        )]));
        pool.initialize(
            &workspace,
            "app",
            "config",
            config.phase_count(),
            &BTreeSet::new(),
        )?;
        pool.mark_preflight_initialization();
        // Session entry for the next build clears the unconsumed mark.
        pool.clear_preflight_initialization();
        options.worker = None;

        let mut state = GraphState::default();
        let dirty_plan = super::dirty::DirtyPlan {
            dirty: vec![spec],
            pending: Default::default(),
            other_dirty: Vec::new(),
            lazy_force_keys: BTreeSet::new(),
            deleted_actions: Vec::new(),
            existing_outputs: Default::default(),
        };
        let fresh_digests = BTreeMap::from([("app|lib/a.dart".into(), "b3-fresh".into())]);
        let result = run(
            Some(&mut pool),
            ExecutionInputs {
                options: &options,
                workspace: &workspace,
                state: &mut state,
                build_config: &config,
                config_digest: "config",
                plan: &plan,
                dirty_plan,
                retained_output_guard: true,
                asset_digests: fresh_digests.clone(),
            },
        )?;
        assert_eq!(result.pool_metrics.unwrap().worker_starts, 2);
        assert_eq!(pool.asset_digests(), Some(&fresh_digests));
        let requests = fs::read_to_string(root.join("requests.jsonl"))?
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["type"], "initialize");
        assert_eq!(requests[0]["retained_output_guard"], false);
        assert_eq!(requests[1]["type"], "initialize");
        assert_eq!(requests[1]["retained_output_guard"], true);
        assert_eq!(requests[2]["type"], "build_batch");
        // Digest keys are interned indexes on the wire; the staged value
        // must be this build's, not the stale preflight build's.
        assert!(
            requests[2]["asset_digests"]
                .as_object()
                .is_some_and(|digests| digests.values().any(|value| value == "b3-fresh")),
            "batch digests: {}",
            requests[2]["asset_digests"]
        );
    }

    Ok(())
}

#[test]
fn find_cache_source_conflicts_reports_exact_non_optional_cache_conflicts() -> io::Result<()> {
    let temporary = TemporaryWorkspace::new()?;
    let workspace = Workspace::load(temporary.0.clone())?;

    let mut cache_builder = configured_builder("cache_gen", "app:default", 0, 0);
    Arc::make_mut(&mut cache_builder.definition).build_to = BuildTo::Cache;

    let mut optional_cache_builder = configured_builder("opt_cache_gen", "app:default", 0, 1);
    let opt_def = Arc::make_mut(&mut optional_cache_builder.definition);
    opt_def.build_to = BuildTo::Cache;
    opt_def.is_optional = true;

    let source_builder = configured_builder("source_gen", "app:default", 0, 2);

    // >=64 cache outputs so scan_items exercises the parallel path on multi-CPU hosts.
    let mut owned_outputs = Vec::with_capacity(80);
    let mut expected = BTreeSet::new();
    for index in 0..80 {
        let asset = format!("app|lib/cache_{index:03}.g.dart");
        if index % 5 == 0 {
            let path = workspace.path_for_asset(&asset)?;
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"conflict")?;
            expected.insert(asset.clone());
        }
        owned_outputs.push(asset);
    }
    let output_refs: Vec<&str> = owned_outputs.iter().map(String::as_str).collect();

    let opt_asset = "app|lib/optional_cache.g.dart";
    let opt_path = workspace.path_for_asset(opt_asset)?;
    fs::create_dir_all(opt_path.parent().unwrap())?;
    fs::write(opt_path, b"optional")?;

    let src_asset = "app|lib/source_only.g.dart";
    let src_path = workspace.path_for_asset(src_asset)?;
    fs::create_dir_all(src_path.parent().unwrap())?;
    fs::write(src_path, b"source")?;

    let specs = vec![
        build_spec(&cache_builder, "app|lib/in.dart", &output_refs),
        // Duplicate existing output is harmless in the BTreeSet result.
        build_spec(
            &cache_builder,
            "app|lib/dup.dart",
            &["app|lib/cache_000.g.dart"],
        ),
        build_spec(&optional_cache_builder, "app|lib/opt.dart", &[opt_asset]),
        build_spec(&source_builder, "app|lib/src.dart", &[src_asset]),
    ];

    let conflicts = super::find_cache_source_conflicts(&workspace, &specs)?;
    assert_eq!(conflicts, expected);
    Ok(())
}
