use super::*;
use crate::build::transaction::{PendingOutput, PendingTransaction};
use crate::builder::{BuildTo, BuilderDefinition, BuilderKind};
use crate::graph::{ActionState, GRAPH_SCHEMA_VERSION};
use crate::plan::{BuildAction, BuilderInstance};
use crate::snapshot::AssetSnapshot;
use quint_connect::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MAIN: &str = "app|lib/main.dart";
const DEP: &str = "app|lib/dep.dart";
const LEAF: &str = "app|lib/leaf.dart";
const GEN: &str = "app|lib/gen.g.dart";
const PEER: &str = "app|lib/peer.g.dart";
const EXT: &str = "ext|lib/ext.dart";
const TRACKED_UNITS: [&str; 5] = ["main", "dep", "leaf", "gen", "peer"];

fn asset_for(unit: &str) -> &'static str {
    match unit {
        "main" => MAIN,
        "dep" => DEP,
        "leaf" => LEAF,
        "gen" => GEN,
        "peer" => PEER,
        other => panic!("unknown unit: {other}"),
    }
}

fn deps_for(asset: &str) -> Vec<String> {
    match asset {
        MAIN => vec![DEP.to_string()],
        DEP => vec![LEAF.to_string(), GEN.to_string(), EXT.to_string()],
        GEN => vec![PEER.to_string()],
        LEAF | PEER | EXT => vec![],
        other => panic!("unknown asset: {other}"),
    }
}

fn unit_from_asset(asset: &str) -> &'static str {
    match asset {
        MAIN => "main",
        DEP => "dep",
        LEAF => "leaf",
        GEN => "gen",
        PEER => "peer",
        other => panic!("unexpected queried asset (external units must not be queried): {other}"),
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

fn config_digest_for(ver: i64) -> String {
    format!("cfg-{ver}")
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

fn parse_config_ver(digest: &str) -> i64 {
    digest
        .strip_prefix("cfg-")
        .expect("config digest format")
        .parse()
        .expect("config digest int")
}

fn make_spec(
    builder_name: &str,
    phase: u32,
    input: &str,
    output: &str,
    api_cutoff: bool,
) -> BuildSpec {
    let id = format!("app:{builder_name}");
    let builder = Arc::new(BuilderDefinition {
        adds_to_library: false,
        id: id.clone(),
        kind: BuilderKind::Normal,
        extensions: vec![],
        post_process_input_extensions: vec![],
        build_to: BuildTo::Source,
        phase,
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
        phase,
        instance_key: id,
        options: serde_json::Map::new(),
        part_directive_suffix: None,
        api_cutoff,
    });
    Arc::new(BuildAction {
        instance,
        input: input.to_string(),
        outputs: vec![output.to_string()],
    })
}

#[derive(Eq, PartialEq, Deserialize, Debug)]
struct ObservedState {
    gen_edges_recorded: bool,
    committed_exists: BTreeMap<String, bool>,
    committed_content: BTreeMap<String, i64>,
    committed_config_ver: i64,
    fp_bound_digest: BTreeMap<String, i64>,
    fp_api: BTreeMap<String, i64>,
    last_waived: BTreeSet<String>,
}

struct CutoffDriver {
    producers: [BuildSpec; 2],
    consumer_specs: Vec<BuildSpec>,
    state: GraphState,
    disk_exists: BTreeMap<String, bool>,
    disk_content: BTreeMap<String, i64>,
    disk_api: BTreeMap<String, i64>,
    ext_api: i64,
    config_ver: i64,
    committed_content: BTreeMap<String, i64>,
    committed_api: BTreeMap<String, i64>,
    last_waived: BTreeSet<String>,
}

impl CutoffDriver {
    fn new() -> Self {
        crate::build::mbt_support::warm_up_quint_evaluator();
        Self {
            producers: [
                make_spec("peer", 0, LEAF, PEER, true),
                make_spec("producer", 1, LEAF, GEN, true),
            ],
            consumer_specs: vec![
                make_spec("producer", 1, MAIN, "app|lib/main.same.txt", true),
                make_spec("summary", 2, MAIN, "app|lib/main.summary.txt", true),
                make_spec("ast", 2, MAIN, "app|lib/main.ast.txt", true),
                make_spec("direct", 2, MAIN, "app|lib/main.direct.txt", true),
            ],
            state: GraphState::default(),
            disk_exists: BTreeMap::new(),
            disk_content: BTreeMap::new(),
            disk_api: BTreeMap::new(),
            ext_api: 1,
            config_ver: 1,
            committed_content: BTreeMap::new(),
            committed_api: BTreeMap::new(),
            last_waived: BTreeSet::new(),
        }
    }

    fn active_specs(&self) -> Vec<BuildSpec> {
        let mut specs = Vec::with_capacity(self.consumer_specs.len() + self.producers.len());
        if self.disk_exists["leaf"] {
            specs.extend(self.producers.iter().cloned());
        }
        specs.extend(self.consumer_specs.iter().cloned());
        specs
    }

    fn current_snapshot(&self) -> Snapshot {
        TRACKED_UNITS
            .into_iter()
            .map(|u| {
                // The model has explicit existence evidence for every tracked unit.
                let exists = self.disk_exists[u];
                (
                    asset_for(u).to_string(),
                    AssetSnapshot {
                        stamp: None,
                        exists,
                        digest: if exists {
                            snapshot_digest(self.disk_content[u])
                        } else {
                            String::new()
                        },
                        size: 0,
                    },
                )
            })
            .collect()
    }

    fn action_name_from_key(&self, key: &str) -> &'static str {
        if key.contains("app:producer") {
            "same"
        } else if key.contains("app:summary") {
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
        for u in TRACKED_UNITS {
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
            gen_edges_recorded: d.state.resolver_dep_graph.get(GEN) == Some(&deps_for(GEN)),
            committed_exists,
            committed_content,
            committed_config_ver: parse_config_ver(&d.state.config_digest),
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
                self.disk_exists = TRACKED_UNITS.map(|u| (u.into(), true)).into();
                self.disk_content = TRACKED_UNITS.map(|u| (u.into(), 1)).into();
                self.disk_api = self.disk_content.clone();
                self.ext_api = 1;
                self.config_ver = 1;
                self.committed_content = self.disk_content.clone();
                self.committed_api = self.disk_api.clone();

                let mut actions = BTreeMap::new();
                for spec in &self.producers {
                    actions.insert(spec.action_key(), ActionState {
                        builder: spec.instance.builder.id.clone(),
                        input: LEAF.to_string(),
                        outputs: spec.outputs.clone(),
                        output_digests: BTreeMap::from([(spec.outputs[0].clone(), snapshot_digest(1))]),
                        status: "success".to_string(),
                        ..ActionState::default()
                    });
                }
                for spec in &self.consumer_specs {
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
                        resolver_entrypoints: if name == "summary" {
                            vec![MAIN.into(), PEER.into()]
                        } else {
                            vec![MAIN.into()]
                        },
                        resolver_content_reads: if name == "ast" {
                            vec![DEP.to_string()]
                        } else {
                            vec![]
                        },
                        outputs: spec.outputs.clone(),
                        status: "success".to_string(),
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
                    schema_version: GRAPH_SCHEMA_VERSION,
                    config_digest: config_digest_for(1),
                    assets: self.current_snapshot(),
                    actions,
                    output_locations: BTreeMap::from([(GEN.into(), false), (PEER.into(), false)]),
                    resolver_dep_graph: BTreeMap::from([
                        (MAIN.to_string(), deps_for(MAIN)),
                        (DEP.to_string(), deps_for(DEP)),
                        (LEAF.to_string(), deps_for(LEAF)),
                        (PEER.to_string(), deps_for(PEER)),
                        (EXT.to_string(), deps_for(EXT)),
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
            edit_ext_api => {
                self.ext_api += 1;
                self.config_ver += 1;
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
            run_cutoff_build(answered, fp_failed, prod_bytes_changed, prod_api_changed) => {
                let answered: BTreeSet<String> = answered;
                let fp_failed: BTreeSet<String> = fp_failed;
                let prod_bytes_changed: bool = prod_bytes_changed;
                let prod_api_changed: bool = prod_api_changed;

                let current = self.current_snapshot();
                let config_digest = config_digest_for(self.config_ver);
                let config_changed = !self.state.is_compatible(&config_digest);
                let context = self.state.dirty_context(&current);
                let specs = self.active_specs();
                let generated = self.state.recorded_generated_assets();
                let scope = DeferralScope {
                    external_packages: ExternalPackages::Fixed(std::sync::Arc::new(
                        BTreeSet::from(["ext".to_string()]),
                    )),
                    ..DeferralScope::default()
                };
                let mut diag = CutoffDiagnostics::default();

                let producer_runs =
                    self.disk_exists["leaf"] && (config_changed || context.changed().contains(LEAF));
                let gen_bytes_changed =
                    producer_runs && prod_bytes_changed && self.committed_content["gen"] < 50;
                let gen_api_changed = gen_bytes_changed && prod_api_changed;
                let next_gen_content = if gen_bytes_changed {
                    self.committed_content["gen"] + 1
                } else {
                    self.committed_content["gen"]
                };
                let next_gen_api = if gen_api_changed {
                    self.committed_api["gen"] + 1
                } else {
                    self.committed_api["gen"]
                };

                let mut waived = BTreeSet::new();
                let mut learned = BTreeMap::new();
                let mut learned_edges = BTreeMap::new();
                let dirty: &[BuildSpec] = if producer_runs { &self.producers } else { &[] };
                let mut transaction = PendingTransaction::new(dirty, &self.state, Vec::new());
                let mut deferred = BTreeMap::new();
                if self.state.is_compatible(&config_digest)
                    && let Some(assessment) = assess(
                        &self.state,
                        &specs,
                        &context,
                        &current,
                        &generated,
                        &scope,
                        &mut diag,
                    )
                {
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
                    let evidence =
                        evaluate(&self.state, &assessment, &answers, &config_digest, &mut diag);
                    for key in &evidence.clean_actions {
                        waived.insert(self.action_name_from_key(key).to_string());
                    }
                    deferred = evidence.deferred;
                    learned = evidence.learned;
                    learned_edges = evidence.learned_edges;
                }

                // Both outputs are masked until their dirty producers finish.
                for proof in deferred.values() {
                    assert_eq!(boundary_outcome(proof, &self.state, &transaction),
                        BoundaryOutcome::RanMissingOutcome);
                }
                for spec in dirty {
                    let asset = &spec.outputs[0];
                    let key = spec.action_key();
                    let mut action = self.state.actions[&key].clone();
                    let digest = snapshot_digest(if asset == GEN { next_gen_content } else { 1 });
                    action.output_digests.insert(asset.clone(), digest.clone());
                    transaction.pending_actions.insert(key, action);
                    transaction.pending_outputs.insert(asset.clone(), PendingOutput {
                        builder: spec.instance.builder.clone(),
                        bytes: Arc::from([]),
                        digest,
                    });
                    transaction.deleted_overlay.remove(asset);
                }
                for (key, proof) in &deferred {
                    assert_eq!(proof.obligations.len(), self.producers.len());
                    for spec in &self.producers {
                        assert!(proof.obligations.iter().any(|o|
                            o.producer == spec.action_key() && o.asset == spec.outputs[0]));
                    }
                    if boundary_outcome(proof, &self.state, &transaction)
                        == BoundaryOutcome::WaivedIdentical
                    {
                        waived.insert(self.action_name_from_key(key).to_string());
                    }
                }

                // Apply the build-boundary fingerprint lifecycle through
                // the production merge, supersede, and commit functions.
                let changed_assets: Vec<String> =
                    context.changed().iter().map(ToString::to_string).collect();
                let summary_runs =
                    config_changed || (!changed_assets.is_empty() && !waived.contains("summary"));
                self.state.merge_api_fingerprints(learned);
                merge_baseline_edges(&mut self.state, learned_edges, &transaction);
                // Model abstraction: when `summary` runs, relearn all existing
                // source units in the closure (subject to `fp_failed`).
                if summary_runs {
                    // A resolver walk restores outgoing edges of reappeared
                    // sources independently of fingerprint extraction.
                    transaction.merge_dep_graph(&mut self.state, [MAIN, DEP, LEAF]
                        .into_iter()
                        .filter(|asset| current[*asset].exists)
                        .map(|asset| (asset.to_string(), deps_for(asset)))
                        .collect());
                    let reports: BTreeMap<String, Option<ApiFingerprintRecord>> =
                        ["main", "dep", "leaf"]
                            .into_iter()
                            .filter_map(|u| {
                                if self.disk_exists[u] && !fp_failed.contains(u) {
                                    Some((
                                        asset_for(u).to_string(),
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
                let mut post_snapshot = current;
                if producer_runs {
                    self.disk_content.insert("gen".into(), next_gen_content);
                    self.disk_api.insert("gen".into(), next_gen_api);
                    post_snapshot.get_mut(GEN).unwrap().digest = snapshot_digest(next_gen_content);
                    self.state.actions.extend(transaction.pending_actions);
                    crate::build::commit::invalidate_transaction_evidence(
                        &mut self.state,
                        &transaction.pending_outputs.into_keys().collect(),
                        &transaction.reported_deps,
                        &post_snapshot,
                    );
                }
                self.state.config_digest = config_digest;
                self.state.update_assets(post_snapshot);
                self.committed_content = TRACKED_UNITS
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

#[quint_run(
    spec = "specs/api_cutoff.qnt",
    step = "adoptedPeerStep",
    max_samples = 1,
    max_steps = 4
)]
fn mbt_api_cutoff_adopted_peer() -> impl Driver {
    CutoffDriver::new()
}
