use super::*;
use crate::builder::{BuildTo, BuilderDefinition, BuilderKind};
use crate::graph::ActionState;
use crate::plan::{BuildAction, BuilderInstance};
use crate::snapshot::AssetSnapshot;
use quint_connect::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MAIN: &str = "app|lib/main.dart";
const DEP: &str = "app|lib/dep.dart";
const LEAF: &str = "app|lib/leaf.dart";

fn asset_for(unit: &str) -> &'static str {
    match unit {
        "main" => MAIN,
        "dep" => DEP,
        "leaf" => LEAF,
        other => panic!("unknown unit: {other}"),
    }
}

fn deps_for(asset: &str) -> Vec<String> {
    match asset {
        MAIN => vec![DEP.to_string()],
        DEP => vec![LEAF.to_string()],
        LEAF => vec![],
        other => panic!("unknown asset: {other}"),
    }
}

fn unit_from_asset(asset: &str) -> &'static str {
    match asset {
        MAIN => "main",
        DEP => "dep",
        LEAF => "leaf",
        other => panic!("unknown asset: {other}"),
    }
}

fn bare_for(ver: i64) -> String {
    format!("d{ver}")
}

fn snapshot_digest(ver: i64) -> String {
    format!("b3-d{ver}")
}

fn fp_for(api: i64) -> String {
    format!("fp-{api}")
}

fn parse_ver(digest: &str) -> i64 {
    digest
        .strip_prefix("b3-d")
        .or_else(|| digest.strip_prefix('d'))
        .expect("digest format")
        .parse()
        .expect("digest int")
}

fn parse_fp(fp: &str) -> i64 {
    fp.strip_prefix("fp-")
        .expect("fp format")
        .parse()
        .expect("fp int")
}

fn make_spec(builder_name: &str, api_cutoff: bool) -> BuildSpec {
    let id = format!("app:{builder_name}");
    let builder = Arc::new(BuilderDefinition {
        adds_to_library: false,
        id: id.clone(),
        kind: BuilderKind::Normal,
        extensions: vec![],
        post_process_input_extensions: vec![],
        build_to: BuildTo::Source,
        phase: 0,
        is_optional: false,
        output_is_optional: false,
        required_input_suffixes: vec![],
        excluded_input_suffixes: vec![],
        applies_builder: None,
        triggers: vec![],
    });
    let instance = Arc::new(BuilderInstance {
        builder,
        target: "app:app".to_string(),
        package: "app".to_string(),
        is_root: true,
        phase: 0,
        instance_key: id,
        options: serde_json::Map::new(),
        part_directive_suffix: None,
        api_cutoff,
    });
    Arc::new(BuildAction {
        instance,
        input: MAIN.to_string(),
        outputs: vec![format!("app|lib/main.{builder_name}.txt")],
    })
}

#[derive(Eq, PartialEq, Deserialize, Debug)]
struct ObservedState {
    committed_exists: BTreeMap<String, bool>,
    committed_content: BTreeMap<String, i64>,
    fp_bound_digest: BTreeMap<String, i64>,
    fp_api: BTreeMap<String, i64>,
    last_waived: BTreeSet<String>,
}

struct CutoffDriver {
    specs: Vec<BuildSpec>,
    state: GraphState,
    disk_exists: BTreeMap<String, bool>,
    disk_content: BTreeMap<String, i64>,
    disk_api: BTreeMap<String, i64>,
    committed_content: BTreeMap<String, i64>,
    committed_api: BTreeMap<String, i64>,
    last_waived: BTreeSet<String>,
}

impl CutoffDriver {
    fn new() -> Self {
        crate::build::mbt_support::warm_up_quint_evaluator();
        Self {
            specs: vec![
                make_spec("summary", true),
                make_spec("ast", true),
                make_spec("direct", true),
            ],
            state: GraphState::default(),
            disk_exists: BTreeMap::new(),
            disk_content: BTreeMap::new(),
            disk_api: BTreeMap::new(),
            committed_content: BTreeMap::new(),
            committed_api: BTreeMap::new(),
            last_waived: BTreeSet::new(),
        }
    }

    fn current_snapshot(&self) -> Snapshot {
        ["main", "dep", "leaf"]
            .into_iter()
            .filter_map(|u| {
                let exists = self.disk_exists[u];
                if !exists {
                    return None;
                }
                Some((
                    asset_for(u).to_string(),
                    AssetSnapshot {
                        exists: true,
                        digest: snapshot_digest(self.disk_content[u]),
                        size: 0,
                    },
                ))
            })
            .collect()
    }

    fn action_name_from_key(&self, key: &str) -> &'static str {
        if key.contains("app:summary") {
            "summary"
        } else if key.contains("app:ast") {
            "ast"
        } else if key.contains("app:direct") {
            "direct"
        } else {
            panic!("unknown action key: {key}")
        }
    }
}

impl State<CutoffDriver> for ObservedState {
    fn from_driver(d: &CutoffDriver) -> Result<Self> {
        let mut committed_exists = BTreeMap::new();
        let mut committed_content = BTreeMap::new();
        let mut fp_bound_digest = BTreeMap::new();
        let mut fp_api = BTreeMap::new();
        for u in ["main", "dep", "leaf"] {
            let asset = asset_for(u);
            match d.state.assets.get(asset) {
                Some(snap) if snap.exists => {
                    committed_exists.insert(u.to_string(), true);
                    committed_content.insert(u.to_string(), parse_ver(&snap.digest));
                }
                _ => {
                    committed_exists.insert(u.to_string(), false);
                    committed_content.insert(u.to_string(), d.committed_content[u]);
                }
            }
            match d.state.asset_fingerprints.get(asset) {
                Some(rec) => {
                    fp_bound_digest.insert(u.to_string(), parse_ver(&rec.digest));
                    fp_api.insert(u.to_string(), parse_fp(&rec.fingerprint));
                }
                None => {
                    fp_bound_digest.insert(u.to_string(), 0);
                    fp_api.insert(u.to_string(), 0);
                }
            }
        }
        Ok(ObservedState {
            committed_exists,
            committed_content,
            fp_bound_digest,
            fp_api,
            last_waived: d.last_waived.clone(),
        })
    }
}

impl Driver for CutoffDriver {
    type State = ObservedState;

    fn step(&mut self, step: &Step) -> Result {
        switch!(step {
            init => {
                self.disk_exists = BTreeMap::from([
                    ("main".into(), true),
                    ("dep".into(), true),
                    ("leaf".into(), true),
                ]);
                self.disk_content = BTreeMap::from([
                    ("main".into(), 1),
                    ("dep".into(), 1),
                    ("leaf".into(), 1),
                ]);
                self.disk_api = BTreeMap::from([
                    ("main".into(), 1),
                    ("dep".into(), 1),
                    ("leaf".into(), 1),
                ]);
                self.committed_content = self.disk_content.clone();
                self.committed_api = self.disk_api.clone();
                let mut actions = BTreeMap::new();
                for spec in &self.specs {
                    let key = spec.action_key();
                    let name = self.action_name_from_key(&key);
                    let action = ActionState {
                        builder: spec.instance.builder.id.clone(),
                        input: MAIN.to_string(),
                        reads: if name == "direct" {
                            vec![DEP.to_string()]
                        } else {
                            vec![]
                        },
                        resolver_entrypoints: vec![MAIN.to_string()],
                        resolver_content_reads: if name == "ast" {
                            vec![DEP.to_string()]
                        } else {
                            vec![]
                        },
                        outputs: spec.outputs.clone(),
                        ..ActionState::default()
                    };
                    actions.insert(key, action);
                }
                let asset_fingerprints = ["main", "dep", "leaf"]
                    .into_iter()
                    .map(|u| {
                        (
                            asset_for(u).to_string(),
                            ApiFingerprintRecord {
                                digest: bare_for(1),
                                fingerprint: fp_for(1),
                            },
                        )
                    })
                    .collect();
                self.state = GraphState {
                    assets: self.current_snapshot(),
                    actions,
                    resolver_dep_graph: BTreeMap::from([
                        (MAIN.to_string(), vec![DEP.to_string()]),
                        (DEP.to_string(), vec![LEAF.to_string()]),
                        (LEAF.to_string(), vec![]),
                    ]),
                    asset_fingerprints,
                    ..GraphState::default()
                };
                self.last_waived.clear();
            },
            edit_body_only(u) => {
                let u: String = u;
                *self.disk_content.get_mut(&u).unwrap() += 1;
            },
            edit_api(u) => {
                let u: String = u;
                *self.disk_content.get_mut(&u).unwrap() += 1;
                *self.disk_api.get_mut(&u).unwrap() += 1;
            },
            delete_unit(u) => {
                let u: String = u;
                self.disk_exists.insert(u, false);
            },
            restore_unit(u) => {
                let u: String = u;
                self.disk_exists.insert(u, true);
            },
            inject_stale_fingerprint(u) => {
                let u: String = u;
                let asset = asset_for(&u).to_string();
                let committed_api = self.committed_api[&u];
                self.state.asset_fingerprints.insert(
                    asset,
                    ApiFingerprintRecord {
                        digest: bare_for(99),
                        fingerprint: fp_for(committed_api),
                    },
                );
            },
            forget_fingerprint(u) => {
                let u: String = u;
                self.state.asset_fingerprints.remove(asset_for(&u));
            },
            run_cutoff_build(answered, fp_failed) => {
                let answered: BTreeSet<String> = answered;
                let fp_failed: BTreeSet<String> = fp_failed;
                let current = self.current_snapshot();
                let context = self.state.dirty_context(&current);
                let generated = BTreeSet::new();
                let scope = DeferralScope::default();
                let mut diag = CutoffDiagnostics::default();

                let mut waived = BTreeSet::new();
                let mut learned: BTreeMap<String, Option<ApiFingerprintRecord>> = BTreeMap::new();

                if let Some(assessment) = assess(
                    &self.state,
                    &self.specs,
                    &context,
                    &current,
                    &generated,
                    &scope,
                    &mut diag,
                ) {
                    let mut answers = BTreeMap::new();
                    for (asset, _digest) in &assessment.query {
                        let u = unit_from_asset(asset);
                        if self.disk_exists[u] && answered.contains(u) {
                            answers.insert(
                                asset.clone(),
                                ApiUnitEvidence {
                                    fingerprint: if fp_failed.contains(u) {
                                        None
                                    } else {
                                        Some(fp_for(self.disk_api[u]))
                                    },
                                    deps: Some(deps_for(asset)),
                                },
                            );
                        }
                    }
                    let evidence = evaluate(&self.state, &assessment, &answers, "mbt-seed", &mut diag);
                    for key in &evidence.clean_actions {
                        waived.insert(self.action_name_from_key(key).to_string());
                    }
                    learned = evidence.learned;
                }

                // Apply the build-boundary fingerprint lifecycle
                // through the production merge and commit functions:
                // preflight-learned records merge first, then the
                // fingerprints reported during execution (when the
                // summary action ran, the changed units it re-resolved,
                // except units whose extraction failed), and
                // `update_assets` runs the tracker's end-of-build
                // cleanup against the previous and next snapshots.
                let changed_assets: Vec<String> =
                    context.changed().iter().map(ToString::to_string).collect();
                let summary_runs = !changed_assets.is_empty() && !waived.contains("summary");
                self.state.merge_api_fingerprints(learned);
                if summary_runs {
                    let reports: BTreeMap<String, Option<ApiFingerprintRecord>> = changed_assets
                        .iter()
                        .filter_map(|asset| {
                            let u = unit_from_asset(asset);
                            if self.disk_exists[u] && !fp_failed.contains(u) {
                                Some((
                                    asset.clone(),
                                    Some(ApiFingerprintRecord {
                                        digest: bare_for(self.disk_content[u]),
                                        fingerprint: fp_for(self.disk_api[u]),
                                    }),
                                ))
                            } else {
                                None
                            }
                        })
                        .collect();
                    self.state.merge_api_fingerprints(reports);
                }
                self.state.update_assets(current);
                self.committed_content = ["main", "dep", "leaf"]
                    .into_iter()
                    .map(|u| {
                        (
                            u.to_string(),
                            if self.disk_exists[u] {
                                self.disk_content[u]
                            } else {
                                0
                            },
                        )
                    })
                    .collect();
                self.committed_api = self.disk_api.clone();
                self.last_waived = waived;
            }
        })
    }
}

#[quint_run(spec = "specs/api_cutoff.qnt", max_samples = 200, max_steps = 25)]
fn mbt_api_cutoff() -> impl Driver {
    CutoffDriver::new()
}
