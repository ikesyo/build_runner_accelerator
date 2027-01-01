use super::*;
use crate::graph::ActionState;

fn graph(edges: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    edges
        .iter()
        .map(|(asset, deps)| {
            (
                asset.to_string(),
                deps.iter().map(|dep| dep.to_string()).collect(),
            )
        })
        .collect()
}

fn view<'a>(
    graph: &'a BTreeMap<String, Vec<String>>,
    fingerprints: &'a BTreeMap<String, String>,
) -> (GraphView<'a>, FingerprintView<'a>) {
    (
        GraphView {
            base: graph,
            overrides: None,
        },
        FingerprintView {
            base: fingerprints,
            overrides: None,
        },
    )
}

fn fingerprints(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(asset, fp)| (asset.to_string(), fp.to_string()))
        .collect()
}

#[test]
fn fold_propagates_leaf_changes_and_ignores_unrelated() {
    let edges = graph(&[("a", &["b"]), ("b", &["c"]), ("c", &[])]);
    let fps = fingerprints(&[("a", "fa"), ("b", "fb"), ("c", "fc")]);
    let (g, f) = view(&edges, &fps);
    let before = fold_all(&["a".into()], &g, &f, "seed").expect("folds");
    let changed = fingerprints(&[("a", "fa"), ("b", "fb"), ("c", "fc2")]);
    let (g2, f2) = view(&edges, &changed);
    let after = fold_all(&["a".into()], &g2, &f2, "seed").expect("folds");
    assert_ne!(before, after, "a leaf API change must reach the root");
    let unrelated = fingerprints(&[("a", "fa"), ("b", "fb"), ("c", "fc"), ("z", "fz")]);
    let (g3, f3) = view(&edges, &unrelated);
    assert_eq!(
        before,
        fold_all(&["a".into()], &g3, &f3, "seed").expect("folds")
    );
    let (g4, f4) = view(&edges, &fps);
    assert_ne!(
        before,
        fold_all(&["a".into()], &g4, &f4, "other-seed").expect("folds"),
        "the seed binds the fold to the resolution environment"
    );
}

#[test]
fn fold_collapses_cycles() {
    let edges = graph(&[("a", &["b"]), ("b", &["a", "c"]), ("c", &[])]);
    let fps = fingerprints(&[("a", "fa"), ("b", "fb"), ("c", "fc")]);
    let (g, f) = view(&edges, &fps);
    let folds = fold_all(&["a".into(), "b".into()], &g, &f, "seed").expect("folds");
    assert_eq!(folds["a"], folds["b"], "cycle members share one fold");
    let changed = fingerprints(&[("a", "fa"), ("b", "fb"), ("c", "fc2")]);
    let (g2, f2) = view(&edges, &changed);
    let after = fold_all(&["a".into(), "b".into()], &g2, &f2, "seed").expect("folds");
    assert_ne!(folds, after);
}

#[test]
fn fold_requires_every_fingerprint() {
    let edges = graph(&[("a", &["b"]), ("b", &[])]);
    let fps = fingerprints(&[("a", "fa")]);
    let (g, f) = view(&edges, &fps);
    assert_eq!(fold_all(&["a".into()], &g, &f, "seed"), None);
}

fn state_with(edges: &[(&str, &[&str])], fps: &[(&str, &str)], action: ActionState) -> GraphState {
    // Recorded fingerprints are bound to snapshot entries whose
    // digests carry the `b3-` prefix the records omit.
    let asset_fingerprints = fps
        .iter()
        .map(|(asset, fp)| {
            (
                asset.to_string(),
                ApiFingerprintRecord {
                    digest: format!("digest-of-{asset}"),
                    fingerprint: fp.to_string(),
                },
            )
        })
        .collect();
    let assets = fps
        .iter()
        .map(|(asset, _)| {
            (
                asset.to_string(),
                crate::snapshot::AssetSnapshot {
                    stamp: None,
                    exists: true,
                    digest: format!("b3-digest-of-{asset}"),
                    size: 0,
                },
            )
        })
        .collect();
    GraphState {
        resolver_dep_graph: graph(edges),
        asset_fingerprints,
        assets,
        actions: BTreeMap::from([("app|target:app:consumer".to_string(), action)]),
        ..GraphState::default()
    }
}

fn recorded_closure(state: &GraphState, candidates: &[Candidate]) -> BTreeSet<String> {
    let roots: Vec<&str> = candidates
        .iter()
        .flat_map(|candidate| candidate.roots.iter().map(String::as_str))
        .collect();
    forward_closure(
        &GraphView {
            base: &state.resolver_dep_graph,
            overrides: None,
        },
        &roots,
    )
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[test]
fn evaluate_marks_only_proven_clean_actions() {
    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/main.dart".into(),
        resolver_entrypoints: vec!["app|lib/main.dart".into()],
        ..ActionState::default()
    };
    let state = state_with(
        &[("app|lib/main.dart", &["app|lib/dep.dart"])],
        &[
            ("app|lib/main.dart", "f-main"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    let candidates = vec![Candidate {
        key: "app|target:app:consumer".into(),
        builder: "app:consumer".into(),
        roots: vec!["app|lib/main.dart".into()],
        ..Default::default()
    }];
    let assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        deleted: BTreeSet::new(),
        appeared: BTreeSet::new(),
        unstable_generated: BTreeSet::new(),
        ..Default::default()
    };
    let unchanged = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep".into()),
            deps: Some(vec![]),
        },
    )]);
    let evidence = evaluate(
        &state,
        &assessment,
        &unchanged,
        "seed",
        &mut CutoffDiagnostics::default(),
    );
    assert!(evidence.clean_actions.contains("app|target:app:consumer"));
    assert_eq!(
        evidence.learned.get("app|lib/dep.dart"),
        Some(&Some(ApiFingerprintRecord {
            digest: "d2".to_string(),
            fingerprint: "f-dep".to_string(),
        }))
    );
    let changed = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep-2".into()),
            deps: Some(vec![]),
        },
    )]);
    let evidence = evaluate(
        &state,
        &assessment,
        &changed,
        "seed",
        &mut CutoffDiagnostics::default(),
    );
    assert!(evidence.clean_actions.is_empty());
    // An unanswered unit is no evidence at all.
    let evidence = evaluate(
        &state,
        &assessment,
        &BTreeMap::new(),
        "seed",
        &mut CutoffDiagnostics::default(),
    );
    assert!(evidence.clean_actions.is_empty());
    // A unit that appeared since the previous snapshot is an
    // existence change: matching fingerprints cannot prove the
    // recorded output was not produced while it was missing.
    let appeared_candidates = vec![Candidate {
        key: "app|target:app:consumer".into(),
        builder: "app:consumer".into(),
        roots: vec!["app|lib/main.dart".into()],
        ..Default::default()
    }];
    let appeared_assessment = Assessment {
        query: assessment.query.clone(),
        first_package: assessment.first_package.clone(),
        recorded_closure: recorded_closure(&state, &appeared_candidates),
        candidates: appeared_candidates,
        deleted: BTreeSet::new(),
        appeared: BTreeSet::from(["app|lib/dep.dart".to_string()]),
        unstable_generated: BTreeSet::new(),
        ..Default::default()
    };
    let evidence = evaluate(
        &state,
        &appeared_assessment,
        &unchanged,
        "seed",
        &mut CutoffDiagnostics::default(),
    );
    assert!(evidence.clean_actions.is_empty());
    // Evidence for a unit that was never queried binds to no
    // snapshot digest and is ignored outright: the same reply
    // plus a volunteered entry for the importing unit (claiming
    // a different fingerprint and no deps) changes nothing.
    let mut with_volunteered = unchanged.clone();
    with_volunteered.insert(
        "app|lib/main.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-main-other".into()),
            deps: Some(vec![]),
        },
    );
    let evidence = evaluate(
        &state,
        &assessment,
        &with_volunteered,
        "seed",
        &mut CutoffDiagnostics::default(),
    );
    assert!(evidence.clean_actions.contains("app|target:app:consumer"));
}

#[test]
fn evaluate_diagnostics_attribute_outcomes() {
    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/main.dart".into(),
        resolver_entrypoints: vec!["app|lib/main.dart".into()],
        ..ActionState::default()
    };
    let state = state_with(
        &[("app|lib/main.dart", &["app|lib/dep.dart"])],
        &[
            ("app|lib/main.dart", "f-main"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    let candidates = vec![Candidate {
        key: "app|target:app:consumer".into(),
        builder: "app:consumer".into(),
        roots: vec!["app|lib/main.dart".into()],
        ..Default::default()
    }];
    let assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        deleted: BTreeSet::new(),
        appeared: BTreeSet::new(),
        unstable_generated: BTreeSet::new(),
        ..Default::default()
    };
    let unchanged = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep".into()),
            deps: Some(vec![]),
        },
    )]);
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let evidence = evaluate(&state, &assessment, &unchanged, "seed", &mut diagnostics);
    assert!(evidence.clean_actions.contains("app|target:app:consumer"));
    assert_eq!(diagnostics.evaluate["app:consumer"].signature_unchanged, 1);
    // An unstable generated asset in the closure disqualifies
    // the whole action, and the diagnostics attribute it to
    // that rule.
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let blocked_candidates = vec![Candidate {
        key: "app|target:app:consumer".into(),
        builder: "app:consumer".into(),
        roots: vec!["app|lib/main.dart".into()],
        ..Default::default()
    }];
    let blocked_assessment = Assessment {
        query: assessment.query.clone(),
        first_package: assessment.first_package.clone(),
        recorded_closure: recorded_closure(&state, &blocked_candidates),
        candidates: blocked_candidates,
        deleted: BTreeSet::new(),
        appeared: BTreeSet::new(),
        unstable_generated: BTreeSet::from(["app|lib/dep.dart".to_string()]),
        ..Default::default()
    };
    let evidence = evaluate(
        &state,
        &blocked_assessment,
        &unchanged,
        "seed",
        &mut diagnostics,
    );
    assert!(evidence.clean_actions.is_empty());
    assert_eq!(diagnostics.evaluate["app:consumer"].generated_asset, 1);
    assert_eq!(diagnostics.evaluate["app:consumer"].signature_unchanged, 0);
}

#[test]
fn evaluate_rejects_fingerprints_not_bound_to_the_snapshot() {
    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/main.dart".into(),
        resolver_entrypoints: vec!["app|lib/main.dart".into()],
        ..ActionState::default()
    };
    let mut state = state_with(
        &[("app|lib/main.dart", &["app|lib/dep.dart"])],
        &[
            ("app|lib/main.dart", "f-main"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    // The recorded fingerprint for the changed unit describes
    // other bytes than the previous snapshot's (a worker learned
    // it from a mid-build edit the commit did not record). Even
    // though the preflight answer matches it, it is not evidence
    // about the snapshot's content and must not waive the action.
    state
        .asset_fingerprints
        .get_mut("app|lib/dep.dart")
        .expect("recorded fingerprint")
        .digest = "digest-of-newer-content".into();
    let candidates = vec![Candidate {
        key: "app|target:app:consumer".into(),
        builder: "app:consumer".into(),
        roots: vec!["app|lib/main.dart".into()],
        ..Default::default()
    }];
    let assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        deleted: BTreeSet::new(),
        appeared: BTreeSet::new(),
        unstable_generated: BTreeSet::new(),
        ..Default::default()
    };
    let answers = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep".into()),
            deps: Some(vec![]),
        },
    )]);
    let evidence = evaluate(
        &state,
        &assessment,
        &answers,
        "seed",
        &mut CutoffDiagnostics::default(),
    );
    assert!(evidence.clean_actions.is_empty());
}

fn naive_reachable_universe(
    graph: &GraphView<'_>,
    universe: &BTreeSet<String>,
    roots: &[&str],
) -> BTreeSet<String> {
    forward_closure(graph, roots)
        .into_iter()
        .filter(|asset| universe.contains(*asset))
        .map(str::to_owned)
        .collect()
}

fn indexed_reachable(
    index: &UniverseReachability<'_>,
    scratch: &mut Vec<u64>,
    roots: &[&str],
) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    index.for_each_reachable(roots.iter().copied(), scratch, |asset| {
        reached.insert(asset.to_owned());
    });
    reached
}

fn oracle_reachable(reachability: &mut Reachability<'_>, roots: &[&str]) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    reachability.for_each_reachable(roots.iter().copied(), |asset| {
        reached.insert(asset.to_owned());
    });
    reached
}

#[test]
fn reachability_index_matches_naive_forward_closure() {
    // Hand-built graph covering:
    // - multi-node cycles (c1 <-> c2 <-> c3 containing a generated asset,
    //   and d1 <-> d2 with no generated members feeding into c1)
    // - self-loops (generated and non-generated)
    // - a diamond (top -> left, right -> join)
    // - roots that are themselves generated (with deps, empty deps, and
    //   absent from the graph)
    // - roots absent from the graph (both generated and non-generated)
    // - dep targets that are not graph keys (both generated and non-generated)
    // - generated assets reachable only through non-generated intermediates
    let edges = graph(&[
        ("c1", &["c2", "mid1"]),
        ("c2", &["c3"]),
        ("c3", &["c1", "cycle_leaf_gen"]),
        ("d1", &["d2"]),
        ("d2", &["d1", "c1"]),
        ("self_gen", &["self_gen"]),
        ("self_src", &["self_src"]),
        ("self_src_to_gen", &["self_src_to_gen", "cycle_leaf_gen"]),
        ("top", &["left", "right"]),
        ("left", &["join", "left_gen"]),
        ("right", &["join"]),
        ("join", &[]),
        ("gen_with_dep", &["dep_gen"]),
        ("gen_empty", &[]),
        ("has_unkeyed_deps", &["unkeyed_gen", "unkeyed_src"]),
        ("entry", &["mid1"]),
        ("mid1", &["mid2"]),
        ("mid2", &["deep_gen"]),
        ("isolated_src", &[]),
    ]);
    let universe: BTreeSet<String> = [
        "c2",
        "cycle_leaf_gen",
        "self_gen",
        "join",
        "left_gen",
        "gen_with_dep",
        "dep_gen",
        "gen_empty",
        "gen_absent_from_graph",
        "unkeyed_gen",
        "deep_gen",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let view = GraphView {
        base: &edges,
        overrides: None,
    };
    let index = UniverseReachability::build(&view, &universe).expect("fits budget");
    let mut scratch = Vec::new();

    let all_probe_roots = [
        "c1",
        "c2",
        "c3",
        "d1",
        "d2",
        "cycle_leaf_gen",
        "self_gen",
        "self_src",
        "self_src_to_gen",
        "top",
        "left",
        "right",
        "join",
        "left_gen",
        "gen_with_dep",
        "dep_gen",
        "gen_empty",
        "gen_absent_from_graph",
        "has_unkeyed_deps",
        "unkeyed_gen",
        "unkeyed_src",
        "entry",
        "mid1",
        "mid2",
        "deep_gen",
        "isolated_src",
        "missing_source",
    ];
    for root in all_probe_roots {
        let expected = naive_reachable_universe(&view, &universe, &[root]);
        let actual = indexed_reachable(&index, &mut scratch, &[root]);
        assert_eq!(actual, expected, "mismatch for single root {root}");
    }

    // Multi-root unions reusing the same scratch buffer, including a
    // non-empty query followed by an empty one to verify scratch reset.
    let multi_queries: &[&[&str]] = &[
        &["top", "entry"],
        &["isolated_src", "missing_source"],
        &["d2", "self_gen", "gen_absent_from_graph"],
        &["has_unkeyed_deps", "gen_empty", "missing_source"],
        &["c1", "c2", "c3"],
        &[],
    ];
    for roots in multi_queries {
        let expected = naive_reachable_universe(&view, &universe, roots);
        let actual = indexed_reachable(&index, &mut scratch, roots);
        assert_eq!(actual, expected, "mismatch for roots {roots:?}");
    }

    // GraphView overrides replace base edges.
    let overrides = graph(&[("entry", &["gen_empty"]), ("override_only", &["deep_gen"])]);
    let overridden = GraphView {
        base: &edges,
        overrides: Some(&overrides),
    };
    let overridden_index =
        UniverseReachability::build(&overridden, &universe).expect("fits budget");
    for root in ["entry", "mid1", "override_only", "missing_source"] {
        assert_eq!(
            indexed_reachable(&overridden_index, &mut scratch, &[root]),
            naive_reachable_universe(&overridden, &universe, &[root]),
            "override mismatch for {root}"
        );
    }

    // Empty universe always returns empty reachability.
    let empty_universe = BTreeSet::new();
    let empty_index = UniverseReachability::build(&view, &empty_universe).expect("empty fits");
    for root in ["c1", "top", "missing_source"] {
        assert!(indexed_reachable(&empty_index, &mut scratch, &[root]).is_empty());
    }
}

#[test]
fn reachability_index_multi_word_bitset_matches_naive() {
    // 135 universe assets span 3 u64 words (bits 0..63, 64..127, 128..134).
    let universe: BTreeSet<String> = (0..135).map(|i| format!("g{i:03}")).collect();
    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    edges.insert("root_low".into(), vec!["g000".into(), "g063".into()]);
    edges.insert("root_mid".into(), vec!["g064".into(), "g127".into()]);
    edges.insert("root_high".into(), vec!["g128".into(), "g134".into()]);
    edges.insert("cyc_a".into(), vec!["cyc_b".into(), "g000".into()]);
    edges.insert(
        "cyc_b".into(),
        vec!["cyc_a".into(), "g064".into(), "g134".into()],
    );
    edges.insert(
        "hub".into(),
        vec!["root_low".into(), "root_mid".into(), "root_high".into()],
    );
    // Every universe asset is also a graph key, so each one holds its
    // own bit position across all three words; the roots above reach
    // bits in different words only through graph edges.
    for asset in &universe {
        edges.entry(asset.clone()).or_default();
    }
    let view = GraphView {
        base: &edges,
        overrides: None,
    };
    let mut indexed = Reachability::build(&view, &universe);
    assert!(indexed.is_indexed());
    let mut cached = Reachability::cached(&view, &universe);
    assert!(!cached.is_indexed());

    let queries: &[&[&str]] = &[
        &["root_low"],
        &["root_mid"],
        &["root_high"],
        &["cyc_a"],
        &["cyc_b"],
        &["hub"],
        &["g063"],
        &["g064"],
        &["g070"],
        &["g128"],
        &["root_low", "root_high"],
        &["absent"],
    ];
    for roots in queries {
        let expected = naive_reachable_universe(&view, &universe, roots);
        assert_eq!(oracle_reachable(&mut indexed, roots), expected);
        assert_eq!(oracle_reachable(&mut cached, roots), expected);
    }
}

#[test]
fn reachability_index_matches_naive_on_seeded_random_graphs() {
    // Deterministic xorshift64* so failures reproduce exactly.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for case in 0..48 {
        let node_count = 1 + (next() % 40) as usize;
        let names: Vec<String> = (0..node_count).map(|i| format!("n{i}")).collect();
        // Vary density per case so both sparse chains and dense,
        // cycle-heavy graphs occur.
        let edge_pct = [5, 15, 35, 60][case % 4];
        let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in &names {
            let deps: Vec<String> = names
                .iter()
                .filter(|_| next() % 100 < edge_pct)
                .cloned()
                .collect();
            // Leave some nodes unkeyed: they remain reachable dep
            // targets with no outgoing edges.
            if next() % 5 != 0 {
                edges.insert(name.clone(), deps);
            }
        }
        let universe: BTreeSet<String> =
            names.iter().filter(|_| next() % 3 == 0).cloned().collect();
        let view = GraphView {
            base: &edges,
            overrides: None,
        };
        let index = UniverseReachability::build(&view, &universe)
            .expect("random graph stays within the bitset budget");
        let mut scratch = Vec::new();
        for root in names.iter().map(String::as_str).chain(["absent"]) {
            assert_eq!(
                indexed_reachable(&index, &mut scratch, &[root]),
                naive_reachable_universe(&view, &universe, &[root]),
                "case {case} root {root}",
            );
        }
        let pair = [names[0].as_str(), names[node_count - 1].as_str()];
        assert_eq!(
            indexed_reachable(&index, &mut scratch, &pair),
            naive_reachable_universe(&view, &universe, &pair),
            "case {case} pair {pair:?}",
        );
    }
}

#[test]
fn reachability_safety_valve_and_fallback_equivalence() {
    // One graph key with 4 unkeyed dep targets; the other universe
    // assets are isolated (outside the graph), so they are not nodes
    // and get no bit: 5 nodes, 1 bitset word (1 in-graph universe
    // asset). The 65 absent assets pin that property at the word
    // boundary: an index that reserved a bit per universe asset would
    // need 2 words (66 assets) and fall back at the limit below. This
    // also exercises the exact node_count threshold, the Cached
    // fallback path, and the out-of-graph universe root query (u2
    // reaches only itself) on both paths.
    let edges = graph(&[("a", &["u1", "d1", "d2", "d3"])]);
    let universe: BTreeSet<String> = ["u1".to_owned(), "u2".to_owned()]
        .into_iter()
        .chain((0..64).map(|i| format!("absent_{i:02}")))
        .collect();
    let view = GraphView {
        base: &edges,
        overrides: None,
    };

    let mut at_limit = Reachability::build_with_word_limit(&view, &universe, 5);
    assert!(
        at_limit.is_indexed(),
        "node_count * bitset_words == limit fits"
    );

    let mut over_limit = Reachability::build_with_word_limit(&view, &universe, 4);
    assert!(
        !over_limit.is_indexed(),
        "node_count * bitset_words > limit falls back to cached walk"
    );

    let mut zero_limit = Reachability::build_with_word_limit(&view, &universe, 0);
    assert!(!zero_limit.is_indexed());

    let empty_universe = BTreeSet::new();
    assert!(Reachability::build_with_word_limit(&view, &empty_universe, 0).is_indexed());

    // Query twice to exercise both cache-miss and cache-hit paths in Cached.
    for _ in 0..2 {
        for roots in [
            &["a"][..],
            &["u1"],
            &["u2"],
            &["d1"],
            &["missing"],
            &["a", "u2"],
        ] {
            let expected = naive_reachable_universe(&view, &universe, roots);
            assert_eq!(oracle_reachable(&mut at_limit, roots), expected);
            assert_eq!(oracle_reachable(&mut over_limit, roots), expected);
            assert_eq!(oracle_reachable(&mut zero_limit, roots), expected);
        }
    }
}

#[test]
fn cached_reachability_bounds_retained_entries() {
    // Each root reaches both universe assets (3 entries with the root
    // key). With a limit of 7, the third distinct root must drop the
    // cache instead of retaining all three sets, and answers stay
    // correct across the drop.
    let edges = graph(&[
        ("r1", &["u1", "u2"]),
        ("r2", &["u1", "u2"]),
        ("r3", &["u1", "u2"]),
        ("big", &["u1", "u2", "u3", "u4", "u5", "u6", "u7"]),
    ]);
    let universe: BTreeSet<String> = ["u1", "u2", "u3", "u4", "u5", "u6", "u7"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let view = GraphView {
        base: &edges,
        overrides: None,
    };
    let mut cached = Reachability::cached_with_entry_limit(&view, &universe, 7);
    for root in ["r1", "r2", "r3", "r1"] {
        assert_eq!(
            oracle_reachable(&mut cached, &[root]),
            naive_reachable_universe(&view, &universe, &[root]),
            "root {root}",
        );
        assert!(
            cached.cached_entries().expect("cached mode") <= 7,
            "retained entries stay within the bound after {root}",
        );
    }
    // A single root whose reachable set alone exceeds the bound is
    // answered correctly but never retained.
    assert_eq!(
        oracle_reachable(&mut cached, &["big"]),
        naive_reachable_universe(&view, &universe, &["big"]),
    );
    assert!(cached.cached_entries().expect("cached mode") <= 7);
}

#[test]
fn stability_proof_matches_between_indexed_and_cached_reachability() {
    use crate::builder::{BuildTo, BuilderDefinition, BuilderKind};
    use crate::plan::{BuildAction, BuilderInstance};
    use crate::snapshot::AssetSnapshot;
    use std::collections::HashSet;
    use std::sync::Arc;

    let make_spec = |builder_name: &str, input: &str, output: &str| -> BuildSpec {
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
            api_cutoff: true,
        });
        Arc::new(BuildAction {
            instance,
            input: input.to_string(),
            outputs: vec![output.to_string()],
        })
    };

    // Producer p1 emits g1 and resolves root_outside_closure -> mid -> g2.
    // Producer p2 emits g2 and resolves p2_root -> g1, forming a 2-producer
    // consumption cycle discovered through roots outside the candidate closure.
    // Producer p3 emits g3 cleanly with no cycle.
    let specs = vec![
        make_spec("p1", "app|lib/a.dart", "app|lib/g1.dart"),
        make_spec("p2", "app|lib/b.dart", "app|lib/g2.dart"),
        make_spec("p3", "app|lib/c.dart", "app|lib/g3.dart"),
    ];
    let mut actions = BTreeMap::new();
    let mut assets = BTreeMap::new();
    let mut asset_fingerprints = BTreeMap::new();
    let specs_roots = [
        (&specs[0], vec!["app|lib/outside1.dart".to_string()]),
        (&specs[1], vec!["app|lib/outside2.dart".to_string()]),
        (&specs[2], vec!["app|lib/c.dart".to_string()]),
    ];
    for (spec, roots) in specs_roots {
        let output = &spec.outputs[0];
        let digest = format!("b3-d-{output}");
        actions.insert(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: vec![output.clone()],
                output_digests: BTreeMap::from([(output.clone(), digest.clone())]),
                resolver_entrypoints: roots,
                status: "success".into(),
                ..ActionState::default()
            },
        );
        assets.insert(
            output.clone(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest: digest.clone(),
                size: 1,
            },
        );
        asset_fingerprints.insert(
            output.clone(),
            ApiFingerprintRecord {
                digest: format!("d-{output}"),
                fingerprint: format!("fp-{output}"),
            },
        );
    }

    let state = GraphState {
        assets: assets.clone(),
        actions,
        asset_fingerprints,
        resolver_dep_graph: graph(&[
            ("app|lib/main.dart", &["app|lib/g1.dart", "app|lib/g3.dart"]),
            ("app|lib/outside1.dart", &["app|lib/mid.dart"]),
            ("app|lib/mid.dart", &["app|lib/g2.dart"]),
            ("app|lib/outside2.dart", &["app|lib/g1.dart"]),
            ("app|lib/c.dart", &[]),
        ]),
        ..GraphState::default()
    };
    let recorded = GraphView {
        base: &state.resolver_dep_graph,
        overrides: None,
    };
    let generated: BTreeSet<String> = ["app|lib/g1.dart", "app|lib/g2.dart", "app|lib/g3.dart"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    // Candidate closure contains g1 and g3, but NOT outside1/outside2/mid/g2.
    let closure = forward_closure(&recorded, &["app|lib/main.dart"]);
    assert!(!closure.contains("app|lib/outside1.dart"));
    assert!(!closure.contains("app|lib/g2.dart"));

    let changed = BTreeSet::new();
    let tainted = HashSet::new();
    let conflicts = BTreeSet::new();
    let inputs = StabilityInputs {
        changed: &changed,
        tainted: &tainted,
        generated: &generated,
        current_snapshot: &assets,
        conflicts: &conflicts,
        schedule: None,
    };

    let mut indexed = Reachability::build(&recorded, &generated);
    assert!(indexed.is_indexed());
    let mut cached = Reachability::cached(&recorded, &generated);
    assert!(!cached.is_indexed());

    let blocked_indexed = certainly_blocked_assets(&state, &specs, &inputs, &closure, &mut indexed);
    let blocked_cached = certainly_blocked_assets(&state, &specs, &inputs, &closure, &mut cached);
    assert_eq!(blocked_indexed, blocked_cached);
    assert_eq!(
        blocked_indexed,
        BTreeSet::from(["app|lib/g1.dart".to_string()]),
        "g1 is on a cycle through roots outside the candidate closure; g3 is clean"
    );

    let full_indexed = unstable_generated_assets(&state, &specs, &inputs, &closure, &mut indexed);
    let full_cached = unstable_generated_assets(&state, &specs, &inputs, &closure, &mut cached);
    assert_eq!(full_indexed.blocked, full_cached.blocked);
    assert_eq!(
        full_indexed.may_run.keys().collect::<Vec<_>>(),
        full_cached.may_run.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        full_indexed.blocked,
        BTreeSet::from(["app|lib/g1.dart".to_string()])
    );
    assert!(full_indexed.may_run.is_empty());
}

#[test]
fn stability_cycle_published_output_and_stable_unbound() {
    use crate::builder::{BuildTo, BuilderDefinition, BuilderKind};
    use crate::plan::{BuildAction, BuilderInstance};
    use crate::snapshot::AssetSnapshot;
    use std::collections::HashSet;
    use std::sync::Arc;

    let make_spec = |builder_name: &str,
                     input: &str,
                     output: &str,
                     build_to: BuildTo,
                     is_optional: bool|
     -> BuildSpec {
        let id = format!("app:{builder_name}");
        let builder = Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: id.clone(),
            kind: BuilderKind::Normal,
            extensions: vec![],
            post_process_input_extensions: vec![],
            build_to,
            phase: 0,
            is_optional,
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
            api_cutoff: true,
        });
        Arc::new(BuildAction {
            instance,
            input: input.to_string(),
            outputs: vec![output.to_string()],
        })
    };
    let record = |state: &mut GraphState, spec: &BuildSpec, roots: Vec<String>| {
        let output = &spec.outputs[0];
        let digest = format!("b3-d-{output}");
        state.actions.insert(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: vec![output.clone()],
                output_digests: BTreeMap::from([(output.clone(), digest.clone())]),
                resolver_entrypoints: roots,
                status: "success".into(),
                ..ActionState::default()
            },
        );
        state.assets.insert(
            output.clone(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest,
                size: 1,
            },
        );
    };

    // A combining-style cycle: the combiner resolves a root that
    // reaches the part producer's output, and the part producer
    // resolves a root that reaches the combined output. Neither
    // producer's roots are in the candidate closure.
    let comb = make_spec(
        "comb",
        "app|lib/lib.dart",
        "app|lib/lib.g.dart",
        BuildTo::Source,
        false,
    );
    let part = make_spec(
        "part",
        "app|lib/lib.dart",
        "app|lib/lib.g.part",
        BuildTo::Cache,
        false,
    );
    let clean = make_spec(
        "clean",
        "app|lib/c.dart",
        "app|lib/g3.dart",
        BuildTo::Source,
        false,
    );
    let specs = vec![comb.clone(), part.clone(), clean.clone()];
    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/main.dart",
                &["app|lib/lib.g.dart", "app|lib/g3.dart"],
            ),
            ("app|lib/root_c.dart", &["app|lib/lib.g.part"]),
            ("app|lib/root_p.dart", &["app|lib/lib.g.dart"]),
            ("app|lib/c.dart", &[]),
        ]),
        ..GraphState::default()
    };
    record(&mut state, &comb, vec!["app|lib/root_c.dart".to_string()]);
    record(&mut state, &part, vec!["app|lib/root_p.dart".to_string()]);
    record(&mut state, &clean, vec!["app|lib/c.dart".to_string()]);
    state
        .output_locations
        .insert("app|lib/lib.g.dart".into(), false);
    state
        .output_locations
        .insert("app|lib/lib.g.part".into(), true);
    state
        .output_locations
        .insert("app|lib/g3.dart".into(), false);

    let recorded = GraphView {
        base: &state.resolver_dep_graph,
        overrides: None,
    };
    let generated: BTreeSet<String> = [
        "app|lib/lib.g.dart",
        "app|lib/lib.g.part",
        "app|lib/g3.dart",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let closure = forward_closure(&recorded, &["app|lib/main.dart"]);
    let changed = BTreeSet::new();
    let tainted = HashSet::new();
    let conflicts = BTreeSet::new();
    let snapshot = state.assets.clone();
    let inputs = StabilityInputs {
        changed: &changed,
        tainted: &tainted,
        generated: &generated,
        current_snapshot: &snapshot,
        conflicts: &conflicts,
        schedule: None,
    };
    let mut reachability = Reachability::cached(&recorded, &generated);

    // The combined output is on a consumption cycle, but it is a
    // published source output with a sound recorded owner, so the
    // full proof carries it as an obligation and the cheap proof
    // agrees. The clean producer's output is stable but has no
    // bound fingerprint, so it is set aside for a baseline query.
    let full = unstable_generated_assets(&state, &specs, &inputs, &closure, &mut reachability);
    assert!(full.blocked.is_empty(), "blocked: {:?}", full.blocked);
    let (phase, obligation) = &full.may_run["app|lib/lib.g.dart"];
    assert_eq!(*phase, 0);
    assert_eq!(obligation.producer, comb.action_key());
    assert_eq!(obligation.digest, "b3-d-app|lib/lib.g.dart");
    assert!(full.cycle_relevant);
    assert_eq!(
        full.stable_unbound,
        BTreeSet::from(["app|lib/g3.dart".to_string()])
    );
    let certainly = certainly_blocked_assets(&state, &specs, &inputs, &closure, &mut reachability);
    assert!(certainly.is_empty(), "certainly blocked: {certainly:?}");

    // The same cycle with the combined output recorded in the build
    // cache instead of the source tree: the positive published
    // location is gone, so both proofs block it again.
    state
        .output_locations
        .insert("app|lib/lib.g.dart".into(), true);
    let full = unstable_generated_assets(&state, &specs, &inputs, &closure, &mut reachability);
    assert_eq!(
        full.blocked,
        BTreeSet::from(["app|lib/lib.g.dart".to_string()])
    );
    assert!(!full.may_run.contains_key("app|lib/lib.g.dart"));
    let certainly = certainly_blocked_assets(&state, &specs, &inputs, &closure, &mut reachability);
    assert_eq!(
        certainly,
        BTreeSet::from(["app|lib/lib.g.dart".to_string()])
    );
    state
        .output_locations
        .insert("app|lib/lib.g.dart".into(), false);

    // A bound fingerprint takes the clean output out of the
    // baseline set; an optional producer puts it back into blocked,
    // because its recorded output is not statically well-formed for
    // a baseline query.
    state.asset_fingerprints.insert(
        "app|lib/g3.dart".into(),
        ApiFingerprintRecord {
            digest: "d-app|lib/g3.dart".into(),
            fingerprint: "fp-g3".into(),
        },
    );
    let full = unstable_generated_assets(&state, &specs, &inputs, &closure, &mut reachability);
    assert!(full.stable_unbound.is_empty());
    state.asset_fingerprints.remove("app|lib/g3.dart");
    let optional_clean = make_spec(
        "clean",
        "app|lib/c.dart",
        "app|lib/g3.dart",
        BuildTo::Source,
        true,
    );
    let specs_optional = vec![comb.clone(), part.clone(), optional_clean];
    let full = unstable_generated_assets(
        &state,
        &specs_optional,
        &inputs,
        &closure,
        &mut reachability,
    );
    assert_eq!(
        full.blocked,
        BTreeSet::from(["app|lib/g3.dart".to_string()])
    );
    assert!(full.stable_unbound.is_empty());

    // Schedule evidence naming no action at all: the whole cycle
    // component is proven idle, so the synthetic cycle seed is
    // suppressed and the combined output classifies as stable. It
    // has no bound fingerprint, so it joins the baseline set, and
    // the cheap proof agrees by falling through.
    let empty_schedule = BTreeSet::new();
    let inputs_idle = StabilityInputs {
        changed: &changed,
        tainted: &tainted,
        generated: &generated,
        current_snapshot: &snapshot,
        conflicts: &conflicts,
        schedule: Some(&empty_schedule),
    };
    let full = unstable_generated_assets(&state, &specs, &inputs_idle, &closure, &mut reachability);
    assert!(full.blocked.is_empty(), "blocked: {:?}", full.blocked);
    assert!(
        full.may_run.is_empty(),
        "may_run: {:?}",
        full.may_run.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        full.stable_unbound,
        BTreeSet::from([
            "app|lib/g3.dart".to_string(),
            "app|lib/lib.g.dart".to_string()
        ])
    );
    // The rescue consumed the cycle's effect, so nothing in this
    // classification still turns on it.
    assert!(!full.cycle_relevant);
    let certainly =
        certainly_blocked_assets(&state, &specs, &inputs_idle, &closure, &mut reachability);
    assert!(certainly.is_empty(), "certainly blocked: {certainly:?}");

    // Schedule evidence naming one cycle member: the component is
    // only partly proven, the seed stays, and the published output
    // is an obligation again.
    let partial_schedule = BTreeSet::from([part.action_key()]);
    let inputs_partial = StabilityInputs {
        changed: &changed,
        tainted: &tainted,
        generated: &generated,
        current_snapshot: &snapshot,
        conflicts: &conflicts,
        schedule: Some(&partial_schedule),
    };
    let full =
        unstable_generated_assets(&state, &specs, &inputs_partial, &closure, &mut reachability);
    assert!(full.may_run.contains_key("app|lib/lib.g.dart"));
    assert!(full.cycle_relevant);
}

#[test]
fn stability_cycle_seed_propagates_to_downstream_producer() {
    use crate::builder::{BuildTo, BuilderDefinition, BuilderKind};
    use crate::plan::{BuildAction, BuilderInstance};
    use crate::snapshot::AssetSnapshot;
    use std::collections::HashSet;
    use std::sync::Arc;

    let make_spec = |builder_name: &str,
                     input: &str,
                     output: &str,
                     build_to: BuildTo,
                     is_optional: bool|
     -> BuildSpec {
        let id = format!("app:{builder_name}");
        let builder = Arc::new(BuilderDefinition {
            adds_to_library: false,
            id: id.clone(),
            kind: BuilderKind::Normal,
            extensions: vec![],
            post_process_input_extensions: vec![],
            build_to,
            phase: 0,
            is_optional,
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
            api_cutoff: true,
        });
        Arc::new(BuildAction {
            instance,
            input: input.to_string(),
            outputs: vec![output.to_string()],
        })
    };
    let record = |state: &mut GraphState, spec: &BuildSpec, roots: Vec<String>| {
        let output = &spec.outputs[0];
        let digest = format!("b3-d-{output}");
        state.actions.insert(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: vec![output.clone()],
                output_digests: BTreeMap::from([(output.clone(), digest.clone())]),
                resolver_entrypoints: roots,
                status: "success".into(),
                ..ActionState::default()
            },
        );
        state.assets.insert(
            output.clone(),
            AssetSnapshot {
                stamp: None,
                exists: true,
                digest,
                size: 1,
            },
        );
    };

    // The combining cycle from the previous test, plus a downstream
    // producer that consumes the combined output. The downstream
    // producer is not on the cycle, but the synthetic cycle seed
    // dirties it through propagation, so its output carries an
    // obligation and the classification reports the cycle as
    // relevant. Schedule evidence idling the whole component makes
    // both outputs stable instead.
    let comb = make_spec(
        "comb",
        "app|lib/lib.dart",
        "app|lib/lib.g.dart",
        BuildTo::Source,
        false,
    );
    let part = make_spec(
        "part",
        "app|lib/lib.dart",
        "app|lib/lib.g.part",
        BuildTo::Cache,
        false,
    );
    let down = make_spec(
        "down",
        "app|lib/other.dart",
        "app|lib/down.g.dart",
        BuildTo::Source,
        false,
    );
    let specs = vec![comb.clone(), part.clone(), down.clone()];
    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/main.dart",
                &["app|lib/lib.g.dart", "app|lib/down.g.dart"],
            ),
            ("app|lib/root_c.dart", &["app|lib/lib.g.part"]),
            ("app|lib/root_p.dart", &["app|lib/lib.g.dart"]),
            ("app|lib/root_d.dart", &["app|lib/lib.g.dart"]),
        ]),
        ..GraphState::default()
    };
    record(&mut state, &comb, vec!["app|lib/root_c.dart".to_string()]);
    record(&mut state, &part, vec!["app|lib/root_p.dart".to_string()]);
    record(&mut state, &down, vec!["app|lib/root_d.dart".to_string()]);
    state
        .output_locations
        .insert("app|lib/lib.g.dart".into(), false);
    state
        .output_locations
        .insert("app|lib/lib.g.part".into(), true);
    state
        .output_locations
        .insert("app|lib/down.g.dart".into(), false);

    let recorded = GraphView {
        base: &state.resolver_dep_graph,
        overrides: None,
    };
    let generated: BTreeSet<String> = [
        "app|lib/lib.g.dart",
        "app|lib/lib.g.part",
        "app|lib/down.g.dart",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let closure = forward_closure(&recorded, &["app|lib/main.dart"]);
    let changed = BTreeSet::new();
    let tainted = HashSet::new();
    let conflicts = BTreeSet::new();
    let snapshot = state.assets.clone();
    let mut reachability = Reachability::cached(&recorded, &generated);

    let inputs = StabilityInputs {
        changed: &changed,
        tainted: &tainted,
        generated: &generated,
        current_snapshot: &snapshot,
        conflicts: &conflicts,
        schedule: None,
    };
    let full = unstable_generated_assets(&state, &specs, &inputs, &closure, &mut reachability);
    assert!(
        full.may_run.contains_key("app|lib/down.g.dart"),
        "downstream output must carry an obligation: {:?}",
        full.may_run.keys().collect::<Vec<_>>()
    );
    assert!(full.cycle_relevant);

    let empty_schedule = BTreeSet::new();
    let inputs_idle = StabilityInputs {
        changed: &changed,
        tainted: &tainted,
        generated: &generated,
        current_snapshot: &snapshot,
        conflicts: &conflicts,
        schedule: Some(&empty_schedule),
    };
    let full = unstable_generated_assets(&state, &specs, &inputs_idle, &closure, &mut reachability);
    assert!(full.may_run.is_empty());
    assert!(full.blocked.is_empty());
    assert_eq!(
        full.stable_unbound,
        BTreeSet::from([
            "app|lib/down.g.dart".to_string(),
            "app|lib/lib.g.dart".to_string()
        ])
    );
}

#[test]
fn blocked_notice_boundary_conditions() {
    let notice_for = |candidates, blocked, waived| {
        CutoffDiagnostics {
            total_candidates: candidates,
            total_generated_blocked: blocked,
            total_waived: waived,
            ..Default::default()
        }
        .blocked_notice()
    };

    // No candidates: never fires.
    assert_eq!(notice_for(0, 0, 0), None);

    // Exactly half (blocked * 2 == candidates) must NOT fire.
    assert_eq!(notice_for(2, 1, 0), None);
    assert_eq!(notice_for(4, 2, 0), None);

    // Below half must NOT fire.
    assert_eq!(notice_for(1, 0, 0), None);
    assert_eq!(notice_for(3, 1, 0), None);

    // Strict majority (blocked * 2 > candidates) with waived == 0 fires with verbatim wording.
    assert_eq!(
        notice_for(1, 1, 0),
        Some(
            "Rust cutoff: --api-cutoff skipped 0 actions: 1 of 1 candidates were blocked by generated assets, which cannot be proven unchanged. Re-run without --api-cutoff to compare, or set BUILD_RUNNER_ACCELERATOR_METRICS=1 for the per-builder breakdown.".to_string()
        )
    );
    assert_eq!(
        notice_for(3, 2, 0),
        Some(
            "Rust cutoff: --api-cutoff skipped 0 actions: 2 of 3 candidates were blocked by generated assets, which cannot be proven unchanged. Re-run without --api-cutoff to compare, or set BUILD_RUNNER_ACCELERATOR_METRICS=1 for the per-builder breakdown.".to_string()
        )
    );
    assert!(notice_for(4, 3, 0).is_some());

    // Any waived candidate suppresses the notice even if blocked is a strict majority.
    assert_eq!(notice_for(3, 2, 1), None);
    assert_eq!(notice_for(5, 4, 1), None);
}

#[test]
fn evaluate_blocked_notice_fires_when_majority_blocked_and_none_waived() {
    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/c1.dart".into(),
        resolver_entrypoints: vec!["app|lib/c1.dart".into()],
        ..ActionState::default()
    };
    let state = state_with(
        &[
            ("app|lib/c1.dart", &["app|lib/gen.dart"]),
            ("app|lib/c2.dart", &["app|lib/gen.dart"]),
            ("app|lib/c3.dart", &["app|lib/dep.dart"]),
        ],
        &[
            ("app|lib/c1.dart", "f-c1"),
            ("app|lib/c2.dart", "f-c2"),
            ("app|lib/c3.dart", "f-c3"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    let candidates = vec![
        Candidate {
            key: "app|c1:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c1.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c2:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c2.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c3:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c3.dart".into()],
            ..Default::default()
        },
    ];
    let assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        unstable_generated: BTreeSet::from(["app|lib/gen.dart".to_string()]),
        ..Default::default()
    };
    let changed_dep = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep-changed".into()),
            deps: Some(vec![]),
        },
    )]);
    let mut diagnostics = CutoffDiagnostics::default();
    assert!(!diagnostics.enabled);
    let evidence = evaluate(&state, &assessment, &changed_dep, "seed", &mut diagnostics);
    assert!(evidence.clean_actions.is_empty());
    assert!(evidence.deferred.is_empty());
    assert!(diagnostics.evaluate.is_empty());
    assert_eq!(diagnostics.total_candidates, 3);
    assert_eq!(diagnostics.total_generated_blocked, 2);
    assert_eq!(diagnostics.total_waived, 0);
    assert_eq!(
        diagnostics.blocked_notice(),
        Some(
            "Rust cutoff: --api-cutoff skipped 0 actions: 2 of 3 candidates were blocked by generated assets, which cannot be proven unchanged. Re-run without --api-cutoff to compare, or set BUILD_RUNNER_ACCELERATOR_METRICS=1 for the per-builder breakdown.".to_string()
        )
    );
}

#[test]
fn evaluate_blocked_notice_silent_when_any_candidate_waived() {
    use crate::builder::{BuildTo, BuilderDefinition};
    use crate::plan::{BuildAction, BuilderInstance};
    use std::sync::Arc;

    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/c1.dart".into(),
        resolver_entrypoints: vec!["app|lib/c1.dart".into()],
        ..ActionState::default()
    };
    let state = state_with(
        &[
            ("app|lib/c1.dart", &["app|lib/gen.dart"]),
            ("app|lib/c2.dart", &["app|lib/gen.dart"]),
            ("app|lib/c3.dart", &["app|lib/dep.dart"]),
        ],
        &[
            ("app|lib/c1.dart", "f-c1"),
            ("app|lib/c2.dart", "f-c2"),
            ("app|lib/c3.dart", "f-c3"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    let unchanged_dep = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep".into()),
            deps: Some(vec![]),
        },
    )]);

    // Case 1: one candidate waived via signature_unchanged while 2 of 3 are generated-blocked.
    let candidates = vec![
        Candidate {
            key: "app|c1:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c1.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c2:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c2.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c3:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c3.dart".into()],
            ..Default::default()
        },
    ];
    let assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        unstable_generated: BTreeSet::from(["app|lib/gen.dart".to_string()]),
        ..Default::default()
    };
    let mut diagnostics = CutoffDiagnostics::default();
    let evidence = evaluate(
        &state,
        &assessment,
        &unchanged_dep,
        "seed",
        &mut diagnostics,
    );
    assert_eq!(evidence.clean_actions.len(), 1);
    assert!(diagnostics.evaluate.is_empty());
    assert_eq!(diagnostics.total_candidates, 3);
    assert_eq!(diagnostics.total_generated_blocked, 2);
    assert_eq!(diagnostics.total_waived, 1);
    assert_eq!(diagnostics.blocked_notice(), None);

    // Case 2: one candidate waived via deferred while 2 of 3 are generated-blocked.
    let dummy_spec = Arc::new(BuildAction {
        instance: Arc::new(BuilderInstance {
            builder: Arc::new(BuilderDefinition {
                adds_to_library: false,
                id: "app:consumer".into(),
                kind: BuilderKind::Normal,
                extensions: vec![],
                post_process_input_extensions: vec![],
                build_to: BuildTo::Cache,
                phase: 1,
                is_optional: false,
                output_is_optional: false,
                required_input_suffixes: vec![],
                excluded_input_suffixes: vec![],
                applies_builder: None,
                triggers: vec![],
            }),
            target: "app:app".into(),
            package: "app".into(),
            is_root: true,
            phase: 1,
            instance_key: "app:app:app:consumer".into(),
            options: serde_json::Map::new(),
            part_directive_suffix: None,
            api_cutoff: true,
        }),
        input: "app|lib/c3.dart".into(),
        outputs: vec![],
    });
    let deferred_candidates = vec![
        Candidate {
            key: "app|c1:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c1.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c2:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c2.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c3:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c3.dart".into()],
            deferred: Some(DeferredAction {
                spec: dummy_spec,
                obligations: vec![],
            }),
            ..Default::default()
        },
    ];
    let deferred_assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &deferred_candidates),
        candidates: deferred_candidates,
        unstable_generated: BTreeSet::from(["app|lib/gen.dart".to_string()]),
        ..Default::default()
    };
    let mut diagnostics = CutoffDiagnostics::default();
    let evidence = evaluate(
        &state,
        &deferred_assessment,
        &unchanged_dep,
        "seed",
        &mut diagnostics,
    );
    assert_eq!(evidence.deferred.len(), 1);
    assert!(diagnostics.evaluate.is_empty());
    assert_eq!(diagnostics.total_candidates, 3);
    assert_eq!(diagnostics.total_generated_blocked, 2);
    assert_eq!(diagnostics.total_waived, 1);
    assert_eq!(diagnostics.blocked_notice(), None);
}

#[test]
fn evaluate_blocked_notice_silent_when_not_strict_majority_or_empty() {
    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/c1.dart".into(),
        resolver_entrypoints: vec!["app|lib/c1.dart".into()],
        ..ActionState::default()
    };
    let state = state_with(
        &[
            ("app|lib/c1.dart", &["app|lib/gen.dart"]),
            ("app|lib/c2.dart", &["app|lib/dep.dart"]),
            ("app|lib/c3.dart", &["app|lib/dep.dart"]),
        ],
        &[
            ("app|lib/c1.dart", "f-c1"),
            ("app|lib/c2.dart", "f-c2"),
            ("app|lib/c3.dart", "f-c3"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    let candidates = vec![
        Candidate {
            key: "app|c1:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c1.dart".into()],
            blocked_generated: true,
            ..Default::default()
        },
        Candidate {
            key: "app|c2:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c2.dart".into()],
            ..Default::default()
        },
        Candidate {
            key: "app|c3:app:consumer".into(),
            builder: "app:consumer".into(),
            roots: vec!["app|lib/c3.dart".into()],
            ..Default::default()
        },
    ];
    let assessment = Assessment {
        query: vec![("app|lib/dep.dart".into(), "d2".into())],
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        unstable_generated: BTreeSet::from(["app|lib/gen.dart".to_string()]),
        ..Default::default()
    };
    let changed_dep = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep-changed".into()),
            deps: Some(vec![]),
        },
    )]);
    let mut diagnostics = CutoffDiagnostics::default();
    let evidence = evaluate(&state, &assessment, &changed_dep, "seed", &mut diagnostics);
    assert!(evidence.clean_actions.is_empty());
    assert_eq!(diagnostics.total_candidates, 3);
    assert_eq!(diagnostics.total_generated_blocked, 1);
    assert_eq!(diagnostics.total_waived, 0);
    assert_eq!(diagnostics.blocked_notice(), None);

    // No candidates at all.
    let empty_assessment = Assessment::default();
    let mut empty_diagnostics = CutoffDiagnostics::default();
    evaluate(
        &state,
        &empty_assessment,
        &BTreeMap::new(),
        "seed",
        &mut empty_diagnostics,
    );
    assert_eq!(empty_diagnostics.total_candidates, 0);
    assert_eq!(empty_diagnostics.blocked_notice(), None);
}

#[test]
fn evaluate_diagnostics_breaks_down_missing_evidence() {
    let action = ActionState {
        builder: "app:consumer".into(),
        input: "app|lib/main.dart".into(),
        resolver_entrypoints: vec!["app|lib/main.dart".into()],
        ..ActionState::default()
    };
    let mut state = state_with(
        &[
            (
                "app|lib/main.dart",
                &[
                    "app|lib/dep.dart",
                    "app|lib/gen_in_snap.g.dart",
                    "app|lib/gen_no_snap.g.dart",
                    "ext|lib/external.dart",
                    "ext|lib/external2.dart",
                    "app|lib/other.dart",
                    "app|lib/baseline.dart",
                ],
            ),
            ("app|lib/baseline.dart", &["app|lib/dep.dart"]),
        ],
        &[
            ("app|lib/main.dart", "f-main"),
            ("app|lib/dep.dart", "f-dep"),
        ],
        action,
    );
    // Present in the snapshot, but lacking a bound fingerprint.
    for asset in [
        "app|lib/gen_in_snap.g.dart",
        "app|lib/other.dart",
        "app|lib/baseline.dart",
    ] {
        state.assets.insert(
            asset.to_string(),
            crate::snapshot::AssetSnapshot {
                stamp: None,
                exists: true,
                digest: format!("b3-digest-of-{asset}"),
                size: 0,
            },
        );
    }
    let candidates = vec![Candidate {
        key: "app|target:app:consumer".into(),
        builder: "app:consumer".into(),
        roots: vec!["app|lib/main.dart".into()],
        ..Default::default()
    }];
    let assessment = Assessment {
        query: vec![
            ("app|lib/dep.dart".into(), "d2".into()),
            ("app|lib/baseline.dart".into(), "d3".into()),
        ],
        baseline: BTreeSet::from(["app|lib/baseline.dart".to_string()]),
        first_package: "app".into(),
        recorded_closure: recorded_closure(&state, &candidates),
        candidates,
        generated: BTreeSet::from([
            "app|lib/gen_in_snap.g.dart".to_string(),
            "app|lib/gen_no_snap.g.dart".to_string(),
        ]),
        ..Default::default()
    };
    // The baseline unit starts without a bound fingerprint; the
    // preflight answer (recorded deps unchanged) binds it during
    // evaluation, so it must not count as missing.
    let unchanged = BTreeMap::from([
        (
            "app|lib/dep.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-dep".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/baseline.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-baseline".into()),
                deps: Some(vec!["app|lib/dep.dart".into()]),
            },
        ),
    ]);

    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let evidence = evaluate(&state, &assessment, &unchanged, "seed", &mut diagnostics);
    assert!(evidence.clean_actions.is_empty());
    assert_eq!(diagnostics.evaluate["app:consumer"].missing_evidence, 1);
    assert_eq!(
        diagnostics.missing_evidence,
        Some(MissingEvidenceCounts {
            closure_units: 8,
            external_units: 0,
            missing_units: 5,
            missing_generated_units: 2,
            missing_external_units: 2,
            missing_other_units: 1,
        })
    );
    assert_eq!(
        diagnostics.missing_evidence_line().as_deref(),
        Some(
            "Rust cutoff metrics: stage=evaluate closure_units=8 external_units=0 missing_units=5 \
             missing_generated_units=2 missing_external_units=2 missing_other_units=1"
        )
    );

    // When metrics are disabled, evaluate skips counting and leaves
    // missing_evidence as None.
    let mut disabled = CutoffDiagnostics::default();
    let evidence_disabled = evaluate(&state, &assessment, &unchanged, "seed", &mut disabled);
    assert!(evidence_disabled.clean_actions.is_empty());
    assert_eq!(disabled.missing_evidence, None);
    assert_eq!(disabled.missing_evidence_line(), None);

    // A skipped preflight never runs evaluation, so no aggregate
    // line is printed even with metrics enabled.
    let skipped = CutoffDiagnostics {
        enabled: true,
        preflight_skipped: true,
        ..Default::default()
    };
    assert_eq!(skipped.missing_evidence_line(), None);
}

fn make_test_spec(
    builder_name: &str,
    phase: u32,
    input: &str,
    output: &str,
    api_cutoff: bool,
) -> BuildSpec {
    make_test_spec_with_id(
        &format!("app:{builder_name}"),
        phase,
        input,
        output,
        api_cutoff,
    )
}

fn insert_snapshot(
    state: &mut GraphState,
    snapshot: &mut Snapshot,
    asset: &str,
    old_digest: &str,
    new_digest: &str,
    fingerprint: Option<&str>,
) {
    use crate::snapshot::AssetSnapshot;
    state.assets.insert(
        asset.to_string(),
        AssetSnapshot {
            stamp: None,
            exists: true,
            digest: format!("b3-{old_digest}"),
            size: 1,
        },
    );
    snapshot.insert(
        asset.to_string(),
        AssetSnapshot {
            stamp: None,
            exists: true,
            digest: format!("b3-{new_digest}"),
            size: 1,
        },
    );
    if let Some(fp) = fingerprint {
        state.asset_fingerprints.insert(
            asset.to_string(),
            ApiFingerprintRecord {
                digest: old_digest.to_string(),
                fingerprint: fp.to_string(),
            },
        );
    }
}

#[test]
fn assess_queries_unbound_conditional_asset_even_when_deferral_fails() {
    // The producer has no proven slot order relative to consumer_blocked,
    // so deferral fails for consumer_blocked. consumer_clean keeps
    // preflight active. The unbound conditional asset in closure
    // must still enter baseline + query.
    let prod = make_test_spec("gen", 1, "app|lib/shared.dart", "app|lib/gen.g.dart", false);
    let blocked = make_test_spec(
        "consumer_blocked",
        1,
        "app|lib/blocked.dart",
        "app|lib/blocked.txt",
        true,
    );
    let clean = make_test_spec(
        "consumer_clean",
        1,
        "app|lib/clean.dart",
        "app|lib/clean.txt",
        true,
    );
    let specs = vec![prod.clone(), blocked.clone(), clean.clone()];
    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/blocked.dart",
                &["app|lib/shared.dart", "app|lib/gen.g.dart"],
            ),
            ("app|lib/clean.dart", &["app|lib/shared.dart"]),
            ("app|lib/shared.dart", &[]),
            ("app|lib/gen.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([("app|lib/gen.g.dart".into(), false)]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/gen.g.dart",
        "g1",
        "g1",
        None,
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/blocked.dart",
        "b1",
        "b1",
        Some("f-blocked"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/clean.dart",
        "c1",
        "c1",
        Some("f-clean"),
    );

    state.actions.insert(
        prod.action_key(),
        ActionState {
            builder: prod.instance.builder.id.clone(),
            input: prod.input.clone(),
            outputs: prod.outputs.clone(),
            output_digests: BTreeMap::from([("app|lib/gen.g.dart".into(), "b3-g1".into())]),
            status: "success".into(),
            ..ActionState::default()
        },
    );
    for spec in [&blocked, &clean] {
        state.actions.insert(
            spec.action_key(),
            ActionState {
                builder: spec.instance.builder.id.clone(),
                input: spec.input.clone(),
                outputs: spec.outputs.clone(),
                resolver_entrypoints: vec![spec.input.clone()],
                status: "success".into(),
                ..ActionState::default()
            },
        );
    }

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut diagnostics,
    )
    .expect("clean candidate keeps preflight active");

    assert!(assessment.baseline.contains("app|lib/gen.g.dart"));
    assert!(
        assessment
            .query
            .contains(&("app|lib/gen.g.dart".to_string(), "b3-g1".to_string())),
        "unbound conditional asset must be queried even without a deferrable candidate: {:?}",
        assessment.query
    );
    assert_eq!(diagnostics.baseline_units, 1);
    assert_eq!(
        diagnostics.assess["app:consumer_blocked"].potentially_deferrable,
        0
    );

    let answers = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/gen.g.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-gen".into()),
                deps: Some(vec![]),
            },
        ),
    ]);
    let evidence = evaluate(&state, &assessment, &answers, "seed", &mut diagnostics);
    assert!(evidence.clean_actions.contains(&clean.action_key()));
    assert!(evidence.deferred.is_empty());
    assert_eq!(
        diagnostics.evaluate["app:consumer_blocked"].generated_asset,
        1
    );
    assert_eq!(
        diagnostics.evaluate["app:consumer_blocked"].missing_evidence,
        0
    );
    assert_eq!(
        diagnostics.missing_evidence,
        Some(MissingEvidenceCounts {
            closure_units: 4,
            external_units: 0,
            missing_units: 0,
            missing_generated_units: 0,
            missing_external_units: 0,
            missing_other_units: 0,
        })
    );
    assert!(evidence.learned.contains_key("app|lib/gen.g.dart"));

    // A new declaration without a recorded owner is blocked even though
    // the existing file is unchanged and absent from recorded outputs.
    state.actions.remove(&prod.action_key());
    state.output_locations.clear();
    let blocked_plan = assess(
        &state,
        &specs,
        &state.dirty_context(&current),
        &current,
        &state.recorded_generated_assets(),
        &DeferralScope::default(),
        &mut CutoffDiagnostics::default(),
    )
    .expect("clean candidate still needs preflight");
    assert!(
        blocked_plan
            .unstable_generated
            .contains("app|lib/gen.g.dart")
    );
    assert!(blocked_plan.baseline.is_empty());
    assert_eq!(
        blocked_plan.query,
        [("app|lib/shared.dart".into(), "b3-s2".into())]
    );
}

#[test]
fn assess_deferral_obligations_include_conditional_via_non_conditional_intermediate() {
    // consumer (phase 1) -> mid (non-conditional) -> source (changed) + source.gen.dart (phase 0)
    let prod = make_test_spec(
        "libgen",
        0,
        "app|lib/source.dart",
        "app|lib/source.gen.dart",
        false,
    );
    let consumer = make_test_spec(
        "summary",
        1,
        "app|lib/consumer.dart",
        "app|lib/consumer.summary.txt",
        true,
    );
    let specs = vec![prod.clone(), consumer.clone()];
    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            ("app|lib/consumer.dart", &["app|lib/mid.dart"]),
            (
                "app|lib/mid.dart",
                &[
                    "app|lib/source.dart",
                    "app|lib/source.gen.dart",
                    "ext|lib/pkg.dart",
                ],
            ),
            ("ext|lib/pkg.dart", &["ext|lib/internal.dart"]),
            ("app|lib/source.dart", &[]),
            ("app|lib/source.gen.dart", &[]),
        ]),
        output_locations: BTreeMap::from([("app|lib/source.gen.dart".into(), false)]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/source.dart",
        "s1",
        "s2",
        Some("f-source"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/source.gen.dart",
        "g1",
        "g1",
        None,
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/mid.dart",
        "m1",
        "m1",
        Some("f-mid"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/consumer.dart",
        "c1",
        "c1",
        Some("f-consumer"),
    );

    insert_snapshot(
        &mut state,
        &mut current,
        "ext|lib/pkg.dart",
        "e1",
        "e1",
        None,
    );

    state.actions.insert(
        prod.action_key(),
        ActionState {
            builder: prod.instance.builder.id.clone(),
            input: prod.input.clone(),
            outputs: prod.outputs.clone(),
            output_digests: BTreeMap::from([("app|lib/source.gen.dart".into(), "b3-g1".into())]),
            status: "success".into(),
            ..ActionState::default()
        },
    );
    state.actions.insert(
        consumer.action_key(),
        ActionState {
            builder: consumer.instance.builder.id.clone(),
            input: consumer.input.clone(),
            outputs: consumer.outputs.clone(),
            resolver_entrypoints: vec!["app|lib/consumer.dart".into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let scope = DeferralScope {
        external_packages: ExternalPackages::Fixed(Arc::new(BTreeSet::from(["ext".into()]))),
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &scope,
        &mut diagnostics,
    )
    .expect("consumer is deferrable");

    // A tracked pub-cache source without a fingerprint folds just like
    // its untracked dependency, leaving only the generated baseline.
    let external = "ext|lib/pkg.dart";
    assert!(assessment.external_units.contains(external));
    assert!(!assessment.baseline.contains(external));
    assert!(assessment.query.iter().all(|(asset, _)| asset != external));

    let answers = BTreeMap::from([
        (
            "app|lib/source.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-source".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/source.gen.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-gen".into()),
                deps: Some(vec![]),
            },
        ),
    ]);
    let evidence = evaluate(&state, &assessment, &answers, "seed", &mut diagnostics);
    assert_eq!(diagnostics.evaluate["app:summary"].unanswered_unit, 0);
    assert_eq!(diagnostics.missing_evidence.unwrap().missing_units, 0);
    let deferred = evidence
        .deferred
        .get(&consumer.action_key())
        .expect("consumer must defer");
    assert_eq!(deferred.obligations.len(), 1);
    assert_eq!(deferred.obligations[0].producer, prod.action_key());
    assert_eq!(deferred.obligations[0].asset, "app|lib/source.gen.dart");
    assert_eq!(deferred.obligations[0].digest, "b3-g1");

    // A second root reaches a same-phase conditional asset in a
    // different slot with no ordering evidence. Deferral is all-or-nothing.
    let late_prod = make_test_spec(
        "lategen",
        1,
        "app|lib/source.dart",
        "app|lib/late.gen.dart",
        false,
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/late.gen.dart",
        "lg1",
        "lg1",
        None,
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/extra_root.dart",
        "er1",
        "er1",
        Some("f-extra-root"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/late_mid.dart",
        "lm1",
        "lm1",
        Some("f-late-mid"),
    );
    state
        .output_locations
        .insert("app|lib/late.gen.dart".into(), false);
    state.resolver_dep_graph.insert(
        "app|lib/extra_root.dart".into(),
        vec!["app|lib/late_mid.dart".into()],
    );
    state.resolver_dep_graph.insert(
        "app|lib/late_mid.dart".into(),
        vec!["app|lib/late.gen.dart".into()],
    );
    state
        .resolver_dep_graph
        .insert("app|lib/late.gen.dart".into(), vec![]);
    state.actions.insert(
        late_prod.action_key(),
        ActionState {
            builder: late_prod.instance.builder.id.clone(),
            input: late_prod.input.clone(),
            outputs: late_prod.outputs.clone(),
            output_digests: BTreeMap::from([("app|lib/late.gen.dart".into(), "b3-lg1".into())]),
            status: "success".into(),
            ..ActionState::default()
        },
    );
    state
        .actions
        .get_mut(&consumer.action_key())
        .unwrap()
        .resolver_reads
        .push("app|lib/extra_root.dart".into());
    let specs_with_late = vec![prod, late_prod, consumer];
    let generated_with_late = state.recorded_generated_assets();
    let context_with_late = state.dirty_context(&current);
    let mut late_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let late_assessment = assess(
        &state,
        &specs_with_late,
        &context_with_late,
        &current,
        &generated_with_late,
        &scope,
        &mut late_diag,
    );
    assert!(late_assessment.is_none());
    assert!(late_diag.preflight_skipped);
    assert_eq!(late_diag.evaluate["app:summary"].generated_asset, 1);
}

#[test]
fn evaluate_folds_only_unchanged_external_sources_reached_by_adopted_edges() {
    let baseline = "app|lib/source.gen.dart";
    let external = "ext|lib/pkg.dart";
    let spec = make_test_spec("summary", 1, "app|lib/main.dart", "app|lib/out.txt", true);
    let key = spec.action_key();
    let mut assessment = Assessment {
        query: vec![(baseline.into(), "b3-g1".into())],
        baseline: BTreeSet::from([baseline.into()]),
        recorded_closure: BTreeSet::from([baseline.into()]),
        external_packages: Arc::new(BTreeSet::from(["ext".into()])),
        candidates: vec![Candidate {
            key: key.clone(),
            roots: vec![baseline.into()],
            deferred: Some(DeferredAction {
                spec,
                obligations: vec![],
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let answers = BTreeMap::from([(
        baseline.into(),
        ApiUnitEvidence {
            fingerprint: Some("f-gen".into()),
            deps: Some(vec![external.into()]),
        },
    )]);
    let check = |assessment: &Assessment, eligible: bool| {
        let mut diagnostics = CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let evidence = evaluate(
            &GraphState::default(),
            assessment,
            &answers,
            "seed",
            &mut diagnostics,
        );
        assert_eq!(evidence.deferred.contains_key(&key), eligible);
        assert!(!evidence.learned.contains_key(external));
        let counts = diagnostics.missing_evidence.unwrap();
        assert_eq!(counts.external_units, usize::from(eligible));
        assert_eq!(counts.missing_units, usize::from(!eligible));
    };
    check(&assessment, true);
    assessment.changed.insert(external.into());
    check(&assessment, false);
    assessment.changed.clear();
    assessment.generated.insert(external.into());
    check(&assessment, false);
}

#[test]
fn evaluate_constant_folds_external_units_and_queries_unbound_snapshot_units() {
    let consumer = make_test_spec(
        "summary",
        1,
        "app|lib/main.dart",
        "app|lib/main.summary.txt",
        true,
    );
    let specs = vec![consumer.clone()];
    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/main.dart",
                &["app|lib/dep.dart", "app|lib/mid.dart"],
            ),
            ("app|lib/dep.dart", &[]),
            ("app|lib/mid.dart", &["ext|lib/pkg.dart"]),
            ("ext|lib/pkg.dart", &["ext|lib/internal.dart"]),
            ("ext|lib/internal.dart", &[]),
        ]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/main.dart",
        "m1",
        "m1",
        Some("f-main"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/dep.dart",
        "d1",
        "d2",
        Some("f-dep"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/mid.dart",
        "i1",
        "i1",
        Some("f-mid"),
    );

    state.actions.insert(
        consumer.action_key(),
        ActionState {
            builder: consumer.instance.builder.id.clone(),
            input: consumer.input.clone(),
            outputs: consumer.outputs.clone(),
            resolver_entrypoints: vec!["app|lib/main.dart".into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let external_scope = DeferralScope {
        external_packages: ExternalPackages::Fixed(Arc::new(BTreeSet::from(["ext".to_string()]))),
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &external_scope,
        &mut diagnostics,
    )
    .expect("body-only change with external closure requires preflight");

    assert_eq!(
        assessment.external_units,
        BTreeSet::from([
            "ext|lib/pkg.dart".to_string(),
            "ext|lib/internal.dart".to_string(),
        ])
    );
    assert_eq!(
        assessment.query,
        vec![("app|lib/dep.dart".to_string(), "b3-d2".to_string())]
    );

    let unchanged_dep = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep".into()),
            deps: Some(vec![]),
        },
    )]);
    let evidence = evaluate(
        &state,
        &assessment,
        &unchanged_dep,
        "seed-a",
        &mut diagnostics,
    );
    assert!(
        evidence.clean_actions.contains(&consumer.action_key()),
        "external units in recorded closure must not block waiving"
    );
    assert!(!evidence.learned.contains_key("ext|lib/pkg.dart"));
    assert!(!evidence.learned.contains_key("ext|lib/internal.dart"));
    assert_eq!(
        diagnostics.missing_evidence,
        Some(MissingEvidenceCounts {
            closure_units: 5,
            external_units: 2,
            missing_units: 0,
            missing_generated_units: 0,
            missing_external_units: 0,
            missing_other_units: 0,
        })
    );

    // Domain separation across seeds and asset ids.
    assert_ne!(
        external_unit_fingerprint("seed-a", "ext|lib/pkg.dart"),
        external_unit_fingerprint("seed-b", "ext|lib/pkg.dart")
    );
    assert_ne!(
        external_unit_fingerprint("seed-a", "ext|lib/pkg.dart"),
        external_unit_fingerprint("seed-a", "ext|lib/internal.dart")
    );

    // A refreshed closure introducing a new external unit not in
    // recorded_closure must NOT be constant-folded.
    let refreshed_new_ext = BTreeMap::from([(
        "app|lib/dep.dart".to_string(),
        ApiUnitEvidence {
            fingerprint: Some("f-dep".into()),
            deps: Some(vec!["ext|lib/newly_imported.dart".into()]),
        },
    )]);
    let mut refreshed_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let refreshed = evaluate(
        &state,
        &assessment,
        &refreshed_new_ext,
        "seed-a",
        &mut refreshed_diag,
    );
    assert!(refreshed.clean_actions.is_empty());
    assert_eq!(refreshed_diag.evaluate["app:summary"].missing_evidence, 1);

    // A snapshot-absent unit whose package is NOT in `external_packages`
    // (for example a mutable `path:` dependency) must NOT be constant-folded
    // and must remain `missing_evidence`.
    let mut non_pub_cache_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let non_pub_cache_assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut non_pub_cache_diag,
    )
    .expect("preflight runs even without external packages");
    assert!(
        non_pub_cache_assessment.external_units.is_empty(),
        "units outside pub-cache external_packages must not be constant-folded"
    );
    let non_pub_cache_evidence = evaluate(
        &state,
        &non_pub_cache_assessment,
        &unchanged_dep,
        "seed-a",
        &mut non_pub_cache_diag,
    );
    assert!(non_pub_cache_evidence.clean_actions.is_empty());
    assert_eq!(
        non_pub_cache_diag.evaluate["app:summary"].missing_evidence,
        1
    );
    assert_eq!(
        non_pub_cache_diag.missing_evidence,
        Some(MissingEvidenceCounts {
            closure_units: 5,
            external_units: 0,
            missing_units: 2,
            missing_generated_units: 0,
            missing_external_units: 2,
            missing_other_units: 0,
        })
    );

    // A mutable dependency still needs a verified snapshot baseline.
    insert_snapshot(
        &mut state,
        &mut current,
        "local|lib/unbound.dart",
        "u1",
        "u1",
        None,
    );
    state
        .resolver_dep_graph
        .get_mut("app|lib/mid.dart")
        .unwrap()
        .push("local|lib/unbound.dart".into());
    let context = state.dirty_context(&current);
    let mut unbound_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let unbound_assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &external_scope,
        &mut unbound_diag,
    )
    .expect("preflight runs");
    assert!(
        !unbound_assessment
            .external_units
            .contains("local|lib/unbound.dart")
    );
    let unit = "local|lib/unbound.dart";
    assert_eq!(unbound_assessment.baseline, BTreeSet::from([unit.into()]));
    assert_eq!(unbound_diag.baseline_units, 1);
    assert_eq!(unbound_diag.query_units, 2);
    assert!(
        unbound_assessment
            .query
            .contains(&(unit.into(), "b3-u1".into()))
    );
    let unbound_evidence = evaluate(
        &state,
        &unbound_assessment,
        &unchanged_dep,
        "seed-a",
        &mut unbound_diag,
    );
    assert!(unbound_evidence.clean_actions.is_empty());
    assert_eq!(unbound_diag.evaluate["app:summary"].unanswered_unit, 1);
    assert_eq!(
        unbound_diag.missing_evidence,
        Some(MissingEvidenceCounts {
            closure_units: 6,
            external_units: 2,
            missing_units: 1,
            missing_generated_units: 0,
            missing_external_units: 0,
            missing_other_units: 1,
        })
    );

    let mut answers = unchanged_dep;
    answers.insert(
        unit.into(),
        ApiUnitEvidence {
            fingerprint: Some("f-unit".into()),
            deps: Some(vec!["ext|lib/pkg.dart".into()]),
        },
    );
    let verified = evaluate(
        &state,
        &unbound_assessment,
        &answers,
        "seed-a",
        &mut unbound_diag,
    );
    assert!(verified.clean_actions.contains(&consumer.action_key()));
    assert_eq!(verified.learned[unit].as_ref().unwrap().digest, "u1");
    assert_eq!(verified.learned_edges[unit], ["ext|lib/pkg.dart"]);
    assert_eq!(
        unbound_diag.missing_evidence.unwrap().missing_other_units,
        0
    );

    state
        .resolver_dep_graph
        .insert(unit.into(), vec!["ext|lib/internal.dart".into()]);
    let reassess = |current: &Snapshot| {
        assess(
            &state,
            &specs,
            &state.dirty_context(current),
            current,
            &generated,
            &external_scope,
            &mut CutoffDiagnostics::default(),
        )
        .unwrap()
    };
    let rejected = evaluate(
        &state,
        &reassess(&current),
        &answers,
        "seed-a",
        &mut CutoffDiagnostics::default(),
    );
    assert!(rejected.clean_actions.is_empty());
    assert!(!rejected.learned.contains_key(unit));
    assert!(!rejected.learned_edges.contains_key(unit));

    current.get_mut(unit).unwrap().digest = "b3-u2".into();
    let changed = reassess(&current);
    assert!(!changed.baseline.contains(unit));
    assert!(changed.query.contains(&(unit.into(), "b3-u2".into())));
}

fn record_success_action(state: &mut GraphState, spec: &BuildSpec, entrypoints: &[&str]) {
    let output_digests = spec
        .outputs
        .iter()
        .filter_map(|output| {
            state
                .assets
                .get(output)
                .map(|snap| (output.clone(), snap.digest.clone()))
        })
        .collect();
    state.actions.insert(
        spec.action_key(),
        ActionState {
            builder: spec.instance.builder.id.clone(),
            input: spec.input.clone(),
            outputs: spec.outputs.clone(),
            output_digests,
            resolver_entrypoints: entrypoints.iter().map(|e| (*e).to_owned()).collect(),
            status: "success".into(),
            ..ActionState::default()
        },
    );
}

#[test]
fn generated_blocker_mixed_fixture_and_unclassified_paths() {
    use diagnostics::{
        AssetKind, BlockerAssetKind, BlockerGroupCounts, BlockerGroupKey, CrossKey,
        EvaluateOutcome, GeneratedBlockerReason, ReasonCounts, ReasonKey,
    };

    let prod_cond = make_test_spec(
        "gen",
        1,
        "app|lib/shared.dart",
        "app|lib/cond.g.dart",
        false,
    );
    let prod_freezed = make_test_spec(
        "freezed",
        1,
        "app|lib/model.dart",
        "app|lib/new_gen.freezed.dart",
        false,
    );
    let prod_combining = make_test_spec(
        "combining",
        1,
        "app|lib/other.dart",
        "app|lib/adopted_gen.g.dart",
        false,
    );
    let c_clean = make_test_spec("summary", 2, "app|lib/c_clean.dart", "app|lib/c1.txt", true);
    let c_changed = make_test_spec(
        "summary",
        2,
        "app|lib/c_changed.dart",
        "app|lib/c2.txt",
        true,
    );
    let c_defer_ok = make_test_spec(
        "summary",
        2,
        "app|lib/c_defer_ok.dart",
        "app|lib/c3.txt",
        true,
    );
    let c_unclassified_new = make_test_spec(
        "summary",
        2,
        "app|lib/c_unclassified_new.dart",
        "app|lib/c4.txt",
        true,
    );
    let c_unclassified_old = make_test_spec(
        "summary",
        2,
        "app|lib/c_unclassified_old.dart",
        "app|lib/c5.txt",
        true,
    );
    let specs = vec![
        prod_cond.clone(),
        prod_freezed.clone(),
        prod_combining.clone(),
        c_clean.clone(),
        c_changed.clone(),
        c_defer_ok.clone(),
        c_unclassified_new.clone(),
        c_unclassified_old.clone(),
    ];

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            ("app|lib/c_clean.dart", &["app|lib/shared.dart"]),
            ("app|lib/c_changed.dart", &["app|lib/changed_api.dart"]),
            (
                "app|lib/c_defer_ok.dart",
                &["app|lib/shared.dart", "app|lib/cond.g.dart"],
            ),
            (
                "app|lib/c_unclassified_new.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/refreshed.dart",
                ],
            ),
            (
                "app|lib/c_unclassified_old.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/baseline_unit.dart",
                ],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/changed_api.dart", &[]),
            ("app|lib/refreshed.dart", &[]),
            ("app|lib/baseline_unit.dart", &[]),
            ("app|lib/cond.g.dart", &[]),
            ("app|lib/new_gen.freezed.dart", &[]),
            ("app|lib/adopted_gen.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([
            ("app|lib/cond.g.dart".into(), false),
            ("app|lib/new_gen.freezed.dart".into(), false),
            ("app|lib/adopted_gen.g.dart".into(), false),
        ]),
        ..GraphState::default()
    };

    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/changed_api.dart",
        "a1",
        "a2",
        Some("f-api-old"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/refreshed.dart",
        "r1",
        "r2",
        Some("f-refreshed"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/baseline_unit.dart",
        "b1",
        "b1",
        None,
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/cond.g.dart",
        "cg1",
        "cg1",
        Some("f-cond"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/new_gen.freezed.dart",
        "ng1",
        "ng1",
        Some("f-new-gen"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/adopted_gen.g.dart",
        "ag1",
        "ag1",
        Some("f-adopted-gen"),
    );
    for (asset, digest, fp) in [
        ("app|lib/model.dart", "m1", "f-model"),
        ("app|lib/other.dart", "o1", "f-other"),
        ("app|lib/c_clean.dart", "c1", "f-c1"),
        ("app|lib/c_changed.dart", "c2", "f-c2"),
        ("app|lib/c_defer_ok.dart", "c3", "f-c3"),
        ("app|lib/c_unclassified_new.dart", "c4", "f-c4"),
        ("app|lib/c_unclassified_old.dart", "c5", "f-c5"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, digest, digest, Some(fp));
    }

    record_success_action(&mut state, &prod_cond, &[]);
    record_success_action(&mut state, &prod_freezed, &[]);
    record_success_action(&mut state, &prod_combining, &[]);
    for spec in [
        &c_clean,
        &c_changed,
        &c_defer_ok,
        &c_unclassified_new,
        &c_unclassified_old,
    ] {
        record_success_action(&mut state, spec, &[spec.input.as_str()]);
    }

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut diagnostics,
    )
    .expect("mixed fixture needs preflight");

    let answers = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/changed_api.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-api-new".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/refreshed.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-refreshed".into()),
                deps: Some(vec!["app|lib/new_gen.freezed.dart".into()]),
            },
        ),
        (
            "app|lib/baseline_unit.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-baseline".into()),
                deps: Some(vec!["app|lib/adopted_gen.g.dart".into()]),
            },
        ),
    ]);
    let evidence = evaluate(&state, &assessment, &answers, "seed", &mut diagnostics);

    assert_eq!(diagnostics.assess["app:summary"].candidates, 5);
    assert_eq!(diagnostics.assess["app:summary"].potentially_deferrable, 3);
    assert_eq!(diagnostics.evaluate["app:summary"].signature_unchanged, 1);
    assert_eq!(diagnostics.evaluate["app:summary"].signature_changed, 1);
    assert_eq!(diagnostics.evaluate["app:summary"].deferred, 1);
    assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 2);

    // Primary counts sum to generated_asset.
    let primary_sum: usize = diagnostics
        .generated_blocker_reasons
        .values()
        .map(|counts| counts.candidates)
        .sum();
    assert_eq!(
        primary_sum,
        diagnostics.evaluate["app:summary"].generated_asset
    );

    // Cross-tab sums to total candidates assessed into evaluate attribution.
    let cross_sum: usize = diagnostics.generated_blocker_cross.values().sum();
    assert_eq!(cross_sum, 5);
    assert_eq!(
        diagnostics.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            outcome: EvaluateOutcome::SignatureUnchanged,
        }],
        1
    );
    assert_eq!(
        diagnostics.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            outcome: EvaluateOutcome::SignatureChanged,
        }],
        1
    );
    assert_eq!(
        diagnostics.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            outcome: EvaluateOutcome::Deferred,
        }],
        1
    );
    assert_eq!(
        diagnostics.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            outcome: EvaluateOutcome::GeneratedAsset,
        }],
        2
    );

    // Unclassified via learned_edges (old + new) vs refreshed deps (new only).
    assert_eq!(
        diagnostics.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            reason: GeneratedBlockerReason::EvaluateGeneratedUnclassifiedOld,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert_eq!(
        diagnostics.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            reason: GeneratedBlockerReason::EvaluateGeneratedUnclassifiedNew,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 2,
            sole_observed_reason_candidates: 1,
            ..Default::default()
        }
    );

    // Blocker asset groups exclude the waived deferred candidate's conditional asset.
    assert_eq!(diagnostics.generated_blocker_assets.len(), 2);
    assert_eq!(
        diagnostics.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::UnclassifiedGenerated,
            producer_builder: Some("freezed".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::FreezedDart,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 1,
            sole_observed_blocker_candidates: 1,
            candidate_blocker_pairs: 1,
            max_candidates_per_blocker: 1,
        }
    );
    assert_eq!(
        diagnostics.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::UnclassifiedGenerated,
            producer_builder: Some("combining".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::GDart,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 1,
            sole_observed_blocker_candidates: 1,
            candidate_blocker_pairs: 1,
            max_candidates_per_blocker: 1,
        }
    );

    // Formatted lines must never leak asset paths or package-qualified asset ids.
    for line in diagnostics
        .generated_blocker_lines()
        .into_iter()
        .chain(diagnostics.generated_blocker_asset_lines())
        .chain(diagnostics.generated_blocker_cross_lines())
    {
        assert!(line.starts_with("Rust cutoff metrics: stage=generated_blocker"));
        assert!(!line.contains("lib/"), "leaked asset path: {line}");
        assert!(!line.contains("app|"), "leaked asset id: {line}");
    }

    // Metrics disabled: no attribution structures populated and decisions match.
    let mut disabled = CutoffDiagnostics::default();
    let disabled_assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut disabled,
    )
    .expect("preflight matches when metrics disabled");
    assert!(disabled_assessment.blocker_metadata.is_empty());
    let disabled_evidence = evaluate(
        &state,
        &disabled_assessment,
        &answers,
        "seed",
        &mut disabled,
    );
    assert!(disabled.generated_blocker_reasons.is_empty());
    assert!(disabled.generated_blocker_assets.is_empty());
    assert!(disabled.generated_blocker_cross.is_empty());
    assert_eq!(disabled_evidence.clean_actions, evidence.clean_actions);
    assert_eq!(
        disabled_evidence.deferred.keys().collect::<Vec<_>>(),
        evidence.deferred.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        disabled.total_generated_blocked,
        diagnostics.total_generated_blocked
    );
    assert_eq!(disabled.total_waived, diagnostics.total_waived);
}

#[test]
fn generated_blocker_assessment_inheritance_and_conditional_subreasons() {
    use diagnostics::{GeneratedBlockerReason, ReasonCounts, ReasonKey};

    let prod_cond = make_test_spec(
        "gen",
        1,
        "app|lib/shared.dart",
        "app|lib/cond.g.dart",
        false,
    );
    let prod_late = make_test_spec(
        "late_gen",
        3,
        "app|lib/shared.dart",
        "app|lib/late.g.dart",
        false,
    );
    let prod_extra = make_test_spec(
        "mock_gen",
        1,
        "app|lib/other.dart",
        "app|lib/extra.mocks.dart",
        false,
    );
    // Clean candidate keeps preflight active so evaluate runs.
    let c_clean = make_test_spec("summary", 2, "app|lib/c_clean.dart", "app|lib/c0.txt", true);
    // Reaches both unstable (orphan) and conditional in assess, plus unclassified in evaluate.
    let c_unstable = make_test_spec(
        "summary",
        2,
        "app|lib/c_unstable.dart",
        "app|lib/c1.txt",
        true,
    );
    // Conditional not deferred: non-leaf (its output is read by downstream).
    let c_non_leaf = make_test_spec(
        "summary",
        2,
        "app|lib/c_non_leaf.dart",
        "app|lib/c2.txt",
        true,
    );
    let downstream = make_test_spec("down", 3, "app|lib/c2.txt", "app|lib/down.txt", false);
    // Conditional not deferred: scope/shape (output conflict).
    let c_scope = make_test_spec("summary", 2, "app|lib/c_scope.dart", "app|lib/c3.txt", true);
    // Conditional not deferred: conditional disqualified (later-phase producer).
    let c_disqualified =
        make_test_spec("summary", 2, "app|lib/c_disq.dart", "app|lib/c4.txt", true);
    // Conditional not deferred: lifecycle reach (deleted unit in closure).
    let c_lifecycle = make_test_spec("summary", 2, "app|lib/c_life.dart", "app|lib/c5.txt", true);

    let specs = vec![
        prod_cond.clone(),
        prod_late.clone(),
        prod_extra.clone(),
        c_clean.clone(),
        c_unstable.clone(),
        c_non_leaf.clone(),
        downstream.clone(),
        c_scope.clone(),
        c_disqualified.clone(),
        c_lifecycle.clone(),
    ];

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            ("app|lib/c_clean.dart", &["app|lib/shared.dart"]),
            (
                "app|lib/c_unstable.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/orphan_unstable.g.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/refreshed.dart",
                ],
            ),
            (
                "app|lib/c_non_leaf.dart",
                &["app|lib/shared.dart", "app|lib/cond.g.dart"],
            ),
            (
                "app|lib/c_scope.dart",
                &["app|lib/shared.dart", "app|lib/cond.g.dart"],
            ),
            (
                "app|lib/c_disq.dart",
                &["app|lib/shared.dart", "app|lib/late.g.dart"],
            ),
            (
                "app|lib/c_life.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/deleted.dart",
                ],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/refreshed.dart", &[]),
            ("app|lib/deleted.dart", &[]),
            ("app|lib/cond.g.dart", &[]),
            ("app|lib/late.g.dart", &[]),
            ("app|lib/orphan_unstable.g.dart", &[]),
            ("app|lib/extra.mocks.dart", &[]),
        ]),
        output_locations: BTreeMap::from([
            ("app|lib/cond.g.dart".into(), false),
            ("app|lib/late.g.dart".into(), false),
            ("app|lib/extra.mocks.dart".into(), false),
        ]),
        ..GraphState::default()
    };

    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/refreshed.dart",
        "r1",
        "r2",
        Some("f-refreshed"),
    );
    // Deleted asset: exists in previous state, absent from current snapshot.
    state.assets.insert(
        "app|lib/deleted.dart".into(),
        crate::snapshot::AssetSnapshot {
            stamp: None,
            exists: true,
            digest: "b3-del1".into(),
            size: 1,
        },
    );
    for (asset, digest, fp) in [
        ("app|lib/other.dart", "o1", "f-other"),
        ("app|lib/cond.g.dart", "cg1", "f-cond"),
        ("app|lib/late.g.dart", "lg1", "f-late"),
        ("app|lib/orphan_unstable.g.dart", "ou1", "f-ou"),
        ("app|lib/extra.mocks.dart", "em1", "f-em"),
        ("app|lib/c_clean.dart", "c0", "f-c0"),
        ("app|lib/c_unstable.dart", "c1", "f-c1"),
        ("app|lib/c_non_leaf.dart", "c2", "f-c2"),
        ("app|lib/c_scope.dart", "c3", "f-c3"),
        ("app|lib/c_disq.dart", "c4", "f-c4"),
        ("app|lib/c_life.dart", "c5", "f-c5"),
        ("app|lib/c2.txt", "t2", "f-t2"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, digest, digest, Some(fp));
    }

    record_success_action(&mut state, &prod_cond, &[]);
    record_success_action(&mut state, &prod_late, &[]);
    record_success_action(&mut state, &prod_extra, &[]);
    record_success_action(&mut state, &downstream, &[]);
    // Orphan recorded owner (no planned producer) makes orphan_unstable.g.dart unstable.
    state.actions.insert(
        "app:orphan|app|lib/gone.dart".into(),
        ActionState {
            builder: "app:old_gen".into(),
            input: "app|lib/gone.dart".into(),
            outputs: vec!["app|lib/orphan_unstable.g.dart".into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    for spec in [
        &c_clean,
        &c_unstable,
        &c_non_leaf,
        &c_scope,
        &c_disqualified,
        &c_lifecycle,
    ] {
        record_success_action(&mut state, spec, &[spec.input.as_str()]);
    }

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let scope = DeferralScope {
        conflicts: BTreeSet::from(["app|lib/c3.txt".to_string()]),
        ..DeferralScope::default()
    };
    let mut diagnostics = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &scope,
        &mut diagnostics,
    )
    .expect("clean candidate keeps preflight active");

    let answers = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/refreshed.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-refreshed".into()),
                deps: Some(vec!["app|lib/extra.mocks.dart".into()]),
            },
        ),
    ]);
    let _evidence = evaluate(&state, &assessment, &answers, "seed", &mut diagnostics);

    assert_eq!(diagnostics.evaluate["app:summary"].signature_unchanged, 1);
    assert_eq!(diagnostics.evaluate["app:summary"].generated_asset, 5);

    // Candidate reaching unstable + conditional + refreshed unclassified keeps
    // assessment_blocked_unstable as primary, while evaluate reasons count in any.
    assert_eq!(
        diagnostics.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::AssessmentBlockedUnstable,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert_eq!(
        diagnostics.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::EvaluateGeneratedUnclassifiedNew,
        }],
        ReasonCounts {
            candidates: 0,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert_eq!(
        diagnostics.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::EvaluateGeneratedUnstableOld,
        }],
        ReasonCounts {
            candidates: 0,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    // The 4 conditional-not-deferred candidates each land in their own subreason;
    // the unstable+conditional candidate counts in candidates_any only.
    assert_eq!(
        diagnostics.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::AssessmentConditionalNotDeferred,
        }],
        ReasonCounts {
            candidates: 4,
            candidates_any: 5,
            sole_observed_reason_candidates: 0,
            subreason_non_leaf: 1,
            subreason_scope_or_shape: 1,
            subreason_conditional_disqualified: 1,
            subreason_lifecycle_reach: 1,
        }
    );
    // Obligation coverage is never fabricated for main-check-blocked candidates.
    assert!(
        !diagnostics
            .generated_blocker_reasons
            .contains_key(&ReasonKey {
                builder: "app:summary".into(),
                potentially_deferrable: false,
                reason: GeneratedBlockerReason::EvaluateObligationUncovered,
            })
    );

    let primary_sum: usize = diagnostics
        .generated_blocker_reasons
        .values()
        .map(|counts| counts.candidates)
        .sum();
    assert_eq!(primary_sum, 5);
}

#[test]
fn generated_blocker_shared_and_obligation_uncovered_paths() {
    use crate::builder::{BuildTo, BuilderDefinition};
    use crate::plan::{BuildAction, BuilderInstance};
    use diagnostics::{
        AssetKind, BlockerAssetKind, BlockerGroupCounts, BlockerGroupKey, GeneratedBlockerReason,
        ReasonCounts, ReasonKey,
    };
    use std::sync::Arc;

    // Part A: evaluate_obligation_uncovered via adopted learned_edges.
    let prod_a = make_test_spec(
        "gen_a",
        1,
        "app|lib/shared.dart",
        "app|lib/cond_a.g.dart",
        false,
    );
    let prod_b = make_test_spec(
        "gen_b",
        1,
        "app|lib/shared.dart",
        "app|lib/cond_b.g.dart",
        false,
    );
    let c_uncovered = make_test_spec(
        "summary",
        2,
        "app|lib/c_uncovered.dart",
        "app|lib/c1.txt",
        true,
    );
    let c_other = make_test_spec("summary", 2, "app|lib/c_other.dart", "app|lib/c2.txt", true);
    let specs_a = vec![
        prod_a.clone(),
        prod_b.clone(),
        c_uncovered.clone(),
        c_other.clone(),
    ];
    let mut state_a = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c_uncovered.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond_a.g.dart",
                    "app|lib/helper.dart",
                ],
            ),
            (
                "app|lib/c_other.dart",
                &["app|lib/shared.dart", "app|lib/cond_b.g.dart"],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/helper.dart", &[]),
            ("app|lib/cond_a.g.dart", &[]),
            ("app|lib/cond_b.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([
            ("app|lib/cond_a.g.dart".into(), false),
            ("app|lib/cond_b.g.dart".into(), false),
        ]),
        ..GraphState::default()
    };
    let mut current_a = Snapshot::new();
    insert_snapshot(
        &mut state_a,
        &mut current_a,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state_a,
        &mut current_a,
        "app|lib/helper.dart",
        "h1",
        "h1",
        None,
    );
    for (asset, digest, fp) in [
        ("app|lib/cond_a.g.dart", "ca1", "f-ca"),
        ("app|lib/cond_b.g.dart", "cb1", "f-cb"),
        ("app|lib/c_uncovered.dart", "u1", "f-u"),
        ("app|lib/c_other.dart", "o1", "f-o"),
    ] {
        insert_snapshot(
            &mut state_a,
            &mut current_a,
            asset,
            digest,
            digest,
            Some(fp),
        );
    }
    record_success_action(&mut state_a, &prod_a, &[]);
    record_success_action(&mut state_a, &prod_b, &[]);
    record_success_action(&mut state_a, &c_uncovered, &["app|lib/c_uncovered.dart"]);
    record_success_action(&mut state_a, &c_other, &["app|lib/c_other.dart"]);

    let generated_a = state_a.recorded_generated_assets();
    let context_a = state_a.dirty_context(&current_a);
    let mut diag_a = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment_a = assess(
        &state_a,
        &specs_a,
        &context_a,
        &current_a,
        &generated_a,
        &DeferralScope::default(),
        &mut diag_a,
    )
    .expect("both deferred candidates need preflight");
    let answers_a = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/helper.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-helper".into()),
                deps: Some(vec!["app|lib/cond_b.g.dart".into()]),
            },
        ),
    ]);
    let evidence_a = evaluate(&state_a, &assessment_a, &answers_a, "seed", &mut diag_a);
    assert!(evidence_a.deferred.contains_key(&c_other.action_key()));
    assert!(!evidence_a.deferred.contains_key(&c_uncovered.action_key()));
    assert_eq!(
        diag_a.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            reason: GeneratedBlockerReason::EvaluateObligationUncovered,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        diag_a.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::ObligationUncoveredConditional,
            producer_builder: Some("gen_b".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::GDart,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 1,
            sole_observed_blocker_candidates: 1,
            candidate_blocker_pairs: 1,
            max_candidates_per_blocker: 1,
        }
    );

    // Part B: evaluate_shared_old/new (owner input) and shared_part_contribution (owns_part).
    let shared_owner = "app|lib/owner.dart";
    let shared_part = super::super::shared_parts::part_id(shared_owner).expect("part id");
    let shared_def = Arc::new(BuilderDefinition {
        adds_to_library: true,
        id: "app:shared_gen".into(),
        kind: BuilderKind::Normal,
        extensions: vec![],
        post_process_input_extensions: vec![],
        build_to: BuildTo::Source,
        phase: 1,
        is_optional: false,
        output_is_optional: false,
        required_input_suffixes: vec![],
        excluded_input_suffixes: vec![],
        applies_builder: None,
        triggers: vec![],
    });
    let shared_builder = ConfiguredBuilder {
        definition: shared_def.clone(),
        target: "app:app".into(),
        package: "app".into(),
        is_root: true,
        target_order: 0,
        target_dependencies: None,
        package_dependencies: Some(BTreeSet::new()),
        phase: 1,
        excluded_input_suffixes: vec![],
        generate_for: vec!["**".into()],
        generate_for_exclude: vec![],
        target_sources: vec!["**".into()],
        target_sources_exclude: vec![],
        options: serde_json::Map::new(),
        runtime_extensions: None,
        runtime_post_process_input_extensions: None,
        part_directive_suffix: None,
    };
    let shared_spec: BuildSpec = Arc::new(BuildAction {
        instance: Arc::new(BuilderInstance {
            builder: shared_def,
            target: "app:app".into(),
            package: "app".into(),
            is_root: true,
            phase: 1,
            instance_key: "app:shared_gen".into(),
            options: serde_json::Map::new(),
            part_directive_suffix: None,
            api_cutoff: false,
        }),
        input: shared_owner.into(),
        outputs: vec![shared_part.clone()],
    });
    let prod_cond = make_test_spec(
        "gen",
        1,
        "app|lib/shared.dart",
        "app|lib/cond.g.dart",
        false,
    );
    let c_shared_new = make_test_spec(
        "summary",
        2,
        "app|lib/c_shared_new.dart",
        "app|lib/c1.txt",
        true,
    );
    let c_shared_old = make_test_spec(
        "summary",
        2,
        "app|lib/c_shared_old.dart",
        "app|lib/c2.txt",
        true,
    );
    let c_shared_part = make_test_spec(
        "summary",
        2,
        "app|lib/c_shared_part.dart",
        "app|lib/c3.txt",
        true,
    );
    let specs_b = vec![
        shared_spec.clone(),
        prod_cond.clone(),
        c_shared_new.clone(),
        c_shared_old.clone(),
        c_shared_part.clone(),
    ];
    let builders_b = vec![shared_builder];
    let shared_plan = super::super::shared_parts::SharedLibraryPlan::new(&specs_b, &builders_b);

    let mut state_b = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c_shared_new.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/refreshed.dart",
                ],
            ),
            (
                "app|lib/c_shared_old.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/baseline_unit.dart",
                ],
            ),
            (
                "app|lib/c_shared_part.dart",
                &["app|lib/shared.dart", shared_part.as_str()],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/refreshed.dart", &[]),
            ("app|lib/baseline_unit.dart", &[]),
            ("app|lib/cond.g.dart", &[]),
            (shared_owner, &[]),
            (shared_part.as_str(), &[]),
        ]),
        output_locations: BTreeMap::from([
            ("app|lib/cond.g.dart".into(), false),
            (shared_part.clone(), false),
        ]),
        ..GraphState::default()
    };
    let mut current_b = Snapshot::new();
    insert_snapshot(
        &mut state_b,
        &mut current_b,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state_b,
        &mut current_b,
        "app|lib/refreshed.dart",
        "r1",
        "r2",
        Some("f-refreshed"),
    );
    insert_snapshot(
        &mut state_b,
        &mut current_b,
        "app|lib/baseline_unit.dart",
        "b1",
        "b1",
        None,
    );
    for (asset, digest, fp) in [
        ("app|lib/cond.g.dart", "cg1", "f-cond"),
        (shared_owner, "ow1", "f-owner"),
        (shared_part.as_str(), "sp1", "f-sp"),
        ("app|lib/c_shared_new.dart", "c1", "f-c1"),
        ("app|lib/c_shared_old.dart", "c2", "f-c2"),
        ("app|lib/c_shared_part.dart", "c3", "f-c3"),
    ] {
        insert_snapshot(
            &mut state_b,
            &mut current_b,
            asset,
            digest,
            digest,
            Some(fp),
        );
    }
    record_success_action(&mut state_b, &shared_spec, &[]);
    record_success_action(&mut state_b, &prod_cond, &[]);
    for spec in [&c_shared_new, &c_shared_old, &c_shared_part] {
        record_success_action(&mut state_b, spec, &[spec.input.as_str()]);
    }

    let generated_b = state_b.recorded_generated_assets();
    let context_b = state_b.dirty_context(&current_b);
    let scope_b = DeferralScope {
        builders: &builders_b,
        shared_libraries: Some(&shared_plan),
        ..DeferralScope::default()
    };
    let mut diag_b = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment_b = assess(
        &state_b,
        &specs_b,
        &context_b,
        &current_b,
        &generated_b,
        &scope_b,
        &mut diag_b,
    )
    .expect("deferred candidates need preflight");
    let answers_b = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/refreshed.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-refreshed".into()),
                deps: Some(vec![shared_owner.into()]),
            },
        ),
        (
            "app|lib/baseline_unit.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-baseline".into()),
                deps: Some(vec![shared_owner.into()]),
            },
        ),
    ]);
    let _evidence_b = evaluate(&state_b, &assessment_b, &answers_b, "seed", &mut diag_b);

    assert_eq!(
        diag_b.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            reason: GeneratedBlockerReason::EvaluateSharedOld,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert_eq!(
        diag_b.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            reason: GeneratedBlockerReason::EvaluateSharedNew,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 2,
            sole_observed_reason_candidates: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        diag_b.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::SharedLibraryOwnerInput,
            producer_builder: None,
            producer_phase: None,
            asset_kind: AssetKind::Dart,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 2,
            sole_observed_blocker_candidates: 2,
            candidate_blocker_pairs: 2,
            max_candidates_per_blocker: 2,
        }
    );
    assert_eq!(
        diag_b.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::SharedPartContribution,
            producer_builder: Some("shared_gen".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::PartDart,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 1,
            sole_observed_blocker_candidates: 1,
            candidate_blocker_pairs: 1,
            max_candidates_per_blocker: 1,
        }
    );
}

#[test]
fn generated_blocker_asset_group_aggregation_and_preflight_skipped() {
    use diagnostics::{
        AssetKind, BlockerAssetKind, BlockerGroupCounts, BlockerGroupKey, CrossKey,
        EvaluateOutcome, GeneratedBlockerReason, ReasonCounts, ReasonKey,
    };

    // Suffix classification checks.
    assert_eq!(AssetKind::from_asset("app|lib/a.g.dart"), AssetKind::GDart);
    assert_eq!(
        AssetKind::from_asset("app|lib/a.freezed.dart"),
        AssetKind::FreezedDart
    );
    assert_eq!(
        AssetKind::from_asset("app|lib/_br_/a.part.dart"),
        AssetKind::PartDart
    );
    assert_eq!(
        AssetKind::from_asset("app|test/a.mocks.dart"),
        AssetKind::MocksDart
    );
    assert_eq!(AssetKind::from_asset("app|lib/a.dart"), AssetKind::Dart);
    assert_eq!(AssetKind::from_asset("app|lib/a.json"), AssetKind::Other);

    // Early-exit preflight_skipped path: 3 generated-blocked candidates
    // (testing distinct blockers, sole blocker, pairs, max_candidates_per_blocker,
    // planned producer vs recorded-owner fallback) + 1 lifecycle-blocked candidate.
    let prod_a = make_test_spec("gen", 1, "app|lib/m1.dart", "app|lib/a.g.dart", false);
    let prod_b = make_test_spec("gen", 1, "app|lib/m2.dart", "app|lib/b.g.dart", false);
    let c1 = make_test_spec("summary", 2, "app|lib/c1.dart", "app|lib/c1.txt", true);
    let c2 = make_test_spec("summary", 2, "app|lib/c2.dart", "app|lib/c2.txt", true);
    let c3 = make_test_spec("summary", 2, "app|lib/c3.dart", "app|lib/c3.txt", true);
    let c_life = make_test_spec("summary", 2, "app|lib/c_life.dart", "app|lib/c4.txt", true);
    let specs = vec![
        prod_a.clone(),
        prod_b.clone(),
        c1.clone(),
        c2.clone(),
        c3.clone(),
        c_life.clone(),
    ];

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c1.dart",
                &["app|lib/shared.dart", "app|lib/a.g.dart"],
            ),
            (
                "app|lib/c2.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/a.g.dart",
                    "app|lib/b.g.dart",
                ],
            ),
            (
                "app|lib/c3.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/a.g.dart",
                    "app|lib/orphan.json",
                ],
            ),
            (
                "app|lib/c_life.dart",
                &["app|lib/shared.dart", "app|lib/deleted.dart"],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/deleted.dart", &[]),
            ("app|lib/a.g.dart", &[]),
            ("app|lib/b.g.dart", &[]),
            ("app|lib/orphan.json", &[]),
        ]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    // Changing a.g.dart and b.g.dart makes them certainly blocked while keeping their planned producer.
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/a.g.dart",
        "a1",
        "a2",
        Some("f-a"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/b.g.dart",
        "b1",
        "b2",
        Some("f-b"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/orphan.json",
        "o1",
        "o1",
        None,
    );
    state.assets.insert(
        "app|lib/deleted.dart".into(),
        crate::snapshot::AssetSnapshot {
            stamp: None,
            exists: true,
            digest: "b3-del1".into(),
            size: 1,
        },
    );
    for (asset, digest, fp) in [
        ("app|lib/m1.dart", "m1", "f-m1"),
        ("app|lib/m2.dart", "m2", "f-m2"),
        ("app|lib/c1.dart", "c1", "f-c1"),
        ("app|lib/c2.dart", "c2", "f-c2"),
        ("app|lib/c3.dart", "c3", "f-c3"),
        ("app|lib/c_life.dart", "c4", "f-c4"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, digest, digest, Some(fp));
    }
    record_success_action(&mut state, &prod_a, &[]);
    record_success_action(&mut state, &prod_b, &[]);
    state.actions.insert(
        "app:old_gen|app|lib/gone.dart".into(),
        ActionState {
            builder: "app:old_gen".into(),
            input: "app|lib/gone.dart".into(),
            outputs: vec!["app|lib/orphan.json".into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    for spec in [&c1, &c2, &c3, &c_life] {
        record_success_action(&mut state, spec, &[spec.input.as_str()]);
    }

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut diag,
    );
    assert!(assessment.is_none());
    assert!(diag.preflight_skipped);
    assert_eq!(diag.evaluate["app:summary"].generated_asset, 3);
    assert_eq!(diag.evaluate["app:summary"].deleted_or_appeared, 1);

    assert_eq!(
        diag.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::AssessmentBlockedUnstable,
        }],
        ReasonCounts {
            candidates: 3,
            candidates_any: 3,
            sole_observed_reason_candidates: 3,
            ..Default::default()
        }
    );
    assert_eq!(
        diag.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::UnstableGenerated,
            producer_builder: Some("gen".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::GDart,
        }],
        BlockerGroupCounts {
            blockers: 2,
            candidates: 3,
            sole_observed_blocker_candidates: 1,
            candidate_blocker_pairs: 4,
            max_candidates_per_blocker: 3,
        }
    );
    assert_eq!(
        diag.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::UnstableGenerated,
            producer_builder: Some("old_gen".into()),
            producer_phase: None,
            asset_kind: AssetKind::Other,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 1,
            sole_observed_blocker_candidates: 0,
            candidate_blocker_pairs: 1,
            max_candidates_per_blocker: 1,
        }
    );
    assert_eq!(
        diag.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            outcome: EvaluateOutcome::GeneratedAsset,
        }],
        3
    );
    assert_eq!(
        diag.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            outcome: EvaluateOutcome::DeletedOrAppeared,
        }],
        1
    );

    // Metrics disabled on early-exit leaves attribution empty.
    let mut disabled = CutoffDiagnostics::default();
    assert!(
        assess(
            &state,
            &specs,
            &context,
            &current,
            &generated,
            &DeferralScope::default(),
            &mut disabled,
        )
        .is_none()
    );
    assert!(disabled.generated_blocker_reasons.is_empty());
    assert!(disabled.generated_blocker_assets.is_empty());
    assert!(disabled.generated_blocker_cross.is_empty());
    assert_eq!(disabled.total_generated_blocked, 3);

    // All-blocked full-proof preflight_skipped path (conditional not deferred + lifecycle).
    let prod_cond = make_test_spec(
        "gen",
        1,
        "app|lib/shared.dart",
        "app|lib/cond.g.dart",
        false,
    );
    let c_cond = make_test_spec("summary", 2, "app|lib/c_cond.dart", "app|lib/cc.txt", true);
    let specs_all = vec![prod_cond.clone(), c_cond.clone(), c_life.clone()];
    let mut state_all = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c_cond.dart",
                &["app|lib/shared.dart", "app|lib/cond.g.dart"],
            ),
            (
                "app|lib/c_life.dart",
                &["app|lib/shared.dart", "app|lib/deleted.dart"],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/deleted.dart", &[]),
            ("app|lib/cond.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([("app|lib/cond.g.dart".into(), false)]),
        ..GraphState::default()
    };
    let mut current_all = Snapshot::new();
    insert_snapshot(
        &mut state_all,
        &mut current_all,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state_all,
        &mut current_all,
        "app|lib/cond.g.dart",
        "cg1",
        "cg1",
        Some("f-cond"),
    );
    insert_snapshot(
        &mut state_all,
        &mut current_all,
        "app|lib/c_cond.dart",
        "cc1",
        "cc1",
        Some("f-cc"),
    );
    insert_snapshot(
        &mut state_all,
        &mut current_all,
        "app|lib/c_life.dart",
        "cl1",
        "cl1",
        Some("f-cl"),
    );
    state_all.assets.insert(
        "app|lib/deleted.dart".into(),
        crate::snapshot::AssetSnapshot {
            stamp: None,
            exists: true,
            digest: "b3-del1".into(),
            size: 1,
        },
    );
    record_success_action(&mut state_all, &prod_cond, &[]);
    record_success_action(&mut state_all, &c_cond, &["app|lib/c_cond.dart"]);
    record_success_action(&mut state_all, &c_life, &["app|lib/c_life.dart"]);

    let generated_all = state_all.recorded_generated_assets();
    let context_all = state_all.dirty_context(&current_all);
    let scope_disabled = DeferralScope {
        disabled: true,
        ..DeferralScope::default()
    };
    let mut diag_all = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    assert!(
        assess(
            &state_all,
            &specs_all,
            &context_all,
            &current_all,
            &generated_all,
            &scope_disabled,
            &mut diag_all,
        )
        .is_none()
    );
    assert!(diag_all.preflight_skipped);
    assert_eq!(
        diag_all.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::AssessmentConditionalNotDeferred,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 1,
            subreason_scope_or_shape: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        diag_all.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::ConditionalGenerated,
            producer_builder: Some("gen".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::GDart,
        }],
        BlockerGroupCounts {
            blockers: 1,
            candidates: 1,
            sole_observed_blocker_candidates: 1,
            candidate_blocker_pairs: 1,
            max_candidates_per_blocker: 1,
        }
    );
    assert_eq!(
        diag_all.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            outcome: EvaluateOutcome::GeneratedAsset,
        }],
        1
    );
    assert_eq!(
        diag_all.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            outcome: EvaluateOutcome::DeletedOrAppeared,
        }],
        1
    );
}

#[test]
fn generated_blocker_evaluate_unstable_and_conditional_primary_paths() {
    use diagnostics::{GeneratedBlockerReason, ReasonCounts, ReasonKey};

    let prod_cond = make_test_spec(
        "gen",
        1,
        "app|lib/shared.dart",
        "app|lib/cond.g.dart",
        false,
    );
    // Anchor candidates put orphan_unstable.g.dart in unstable_generated and cond.g.dart in conditional_assets.
    let c_anchor_unstable =
        make_test_spec("anchor", 2, "app|lib/anchor_u.dart", "app|lib/au.txt", true);
    let c_anchor_cond =
        make_test_spec("anchor", 2, "app|lib/anchor_c.dart", "app|lib/ac.txt", true);
    // Four non-blocked candidates that only hit unstable or conditional in evaluate.
    let c_unstable_old = make_test_spec(
        "summary",
        2,
        "app|lib/c_u_old.dart",
        "app|lib/cuo.txt",
        true,
    );
    let c_unstable_new = make_test_spec(
        "summary",
        2,
        "app|lib/c_u_new.dart",
        "app|lib/cun.txt",
        true,
    );
    let c_cond_old = make_test_spec(
        "summary",
        2,
        "app|lib/c_c_old.dart",
        "app|lib/cco.txt",
        true,
    );
    let c_cond_new = make_test_spec(
        "summary",
        2,
        "app|lib/c_c_new.dart",
        "app|lib/ccn.txt",
        true,
    );
    let specs = vec![
        prod_cond.clone(),
        c_anchor_unstable.clone(),
        c_anchor_cond.clone(),
        c_unstable_old.clone(),
        c_unstable_new.clone(),
        c_cond_old.clone(),
        c_cond_new.clone(),
    ];

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/anchor_u.dart",
                &["app|lib/shared.dart", "app|lib/orphan_unstable.g.dart"],
            ),
            (
                "app|lib/anchor_c.dart",
                &["app|lib/shared.dart", "app|lib/cond.g.dart"],
            ),
            (
                "app|lib/c_u_old.dart",
                &["app|lib/shared.dart", "app|lib/base_u.dart"],
            ),
            (
                "app|lib/c_u_new.dart",
                &["app|lib/shared.dart", "app|lib/ref_u.dart"],
            ),
            (
                "app|lib/c_c_old.dart",
                &["app|lib/shared.dart", "app|lib/base_c.dart"],
            ),
            (
                "app|lib/c_c_new.dart",
                &["app|lib/shared.dart", "app|lib/ref_c.dart"],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/base_u.dart", &[]),
            ("app|lib/ref_u.dart", &[]),
            ("app|lib/base_c.dart", &[]),
            ("app|lib/ref_c.dart", &[]),
            ("app|lib/orphan_unstable.g.dart", &[]),
            ("app|lib/cond.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([("app|lib/cond.g.dart".into(), false)]),
        ..GraphState::default()
    };

    let mut current = Snapshot::new();
    for (asset, old_d, new_d, fp) in [
        ("app|lib/shared.dart", "s1", "s2", Some("f-shared")),
        ("app|lib/ref_u.dart", "ru1", "ru2", Some("f-ru")),
        ("app|lib/ref_c.dart", "rc1", "rc2", Some("f-rc")),
        ("app|lib/base_u.dart", "bu1", "bu1", None),
        ("app|lib/base_c.dart", "bc1", "bc1", None),
        ("app|lib/orphan_unstable.g.dart", "ou1", "ou1", Some("f-ou")),
        ("app|lib/cond.g.dart", "cg1", "cg1", Some("f-cond")),
        ("app|lib/anchor_u.dart", "au1", "au1", Some("f-au")),
        ("app|lib/anchor_c.dart", "ac1", "ac1", Some("f-ac")),
        ("app|lib/c_u_old.dart", "cuo1", "cuo1", Some("f-cuo")),
        ("app|lib/c_u_new.dart", "cun1", "cun1", Some("f-cun")),
        ("app|lib/c_c_old.dart", "cco1", "cco1", Some("f-cco")),
        ("app|lib/c_c_new.dart", "ccn1", "ccn1", Some("f-ccn")),
    ] {
        insert_snapshot(&mut state, &mut current, asset, old_d, new_d, fp);
    }

    record_success_action(&mut state, &prod_cond, &[]);
    state.actions.insert(
        "app:orphan|app|lib/gone.dart".into(),
        ActionState {
            builder: "app:old_gen".into(),
            input: "app|lib/gone.dart".into(),
            outputs: vec!["app|lib/orphan_unstable.g.dart".into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    for spec in [
        &c_anchor_unstable,
        &c_anchor_cond,
        &c_unstable_old,
        &c_unstable_new,
        &c_cond_old,
        &c_cond_new,
    ] {
        record_success_action(&mut state, spec, &[spec.input.as_str()]);
    }

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut diag,
    )
    .expect("non-blocked candidates keep preflight active");

    let answers = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/base_u.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-bu".into()),
                deps: Some(vec!["app|lib/orphan_unstable.g.dart".into()]),
            },
        ),
        (
            "app|lib/ref_u.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-ru".into()),
                deps: Some(vec!["app|lib/orphan_unstable.g.dart".into()]),
            },
        ),
        (
            "app|lib/base_c.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-bc".into()),
                deps: Some(vec!["app|lib/cond.g.dart".into()]),
            },
        ),
        (
            "app|lib/ref_c.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-rc".into()),
                deps: Some(vec!["app|lib/cond.g.dart".into()]),
            },
        ),
    ]);
    let _evidence = evaluate(&state, &assessment, &answers, "seed", &mut diag);

    assert_eq!(diag.evaluate["app:summary"].generated_asset, 4);
    assert_eq!(
        diag.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::EvaluateGeneratedUnstableOld,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert_eq!(
        diag.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::EvaluateGeneratedUnstableNew,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 2,
            sole_observed_reason_candidates: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        diag.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::EvaluateConditionalOld,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert_eq!(
        diag.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: false,
            reason: GeneratedBlockerReason::EvaluateConditionalNew,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 2,
            sole_observed_reason_candidates: 1,
            ..Default::default()
        }
    );
}

fn make_test_spec_with_id(
    builder_id: &str,
    phase: u32,
    input: &str,
    output: &str,
    api_cutoff: bool,
) -> BuildSpec {
    use crate::builder::{BuildTo, BuilderDefinition};
    use crate::plan::{BuildAction, BuilderInstance};
    use std::sync::Arc;

    let builder = Arc::new(BuilderDefinition {
        adds_to_library: false,
        id: builder_id.to_owned(),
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
        instance_key: builder_id.to_owned(),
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

#[test]
fn generated_blocker_producer_anonymization_and_sole_field_names() {
    use diagnostics::{
        AssetKind, BlockerAssetKind, BlockerGroupCounts, BlockerGroupKey,
        anonymize_producer_builder,
    };

    assert_eq!(
        anonymize_producer_builder("source_gen:combining_builder"),
        "combining_builder"
    );
    assert_eq!(
        anonymize_producer_builder("acme_private_pkg:sub:builder"),
        "sub:builder"
    );
    assert_eq!(anonymize_producer_builder("bare_builder"), "bare_builder");

    let prod_priv_a = make_test_spec_with_id(
        "acme_private_pkg:secret_gen",
        1,
        "app|lib/src_a.dart",
        "app|lib/a.g.dart",
        false,
    );
    let prod_priv_b = make_test_spec_with_id(
        "other_private_pkg:secret_gen",
        1,
        "app|lib/src_b.dart",
        "app|lib/b.g.dart",
        false,
    );
    let prod_bare = make_test_spec_with_id(
        "bare_gen",
        1,
        "app|lib/src_c.dart",
        "app|lib/c.g.dart",
        false,
    );
    let c1 = make_test_spec("summary", 2, "app|lib/c1.dart", "app|lib/c1.txt", true);
    let specs = vec![
        prod_priv_a.clone(),
        prod_priv_b.clone(),
        prod_bare.clone(),
        c1.clone(),
    ];

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c1.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/a.g.dart",
                    "app|lib/b.g.dart",
                    "app|lib/c.g.dart",
                    "app|lib/unowned.g.dart",
                ],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/a.g.dart", &[]),
            ("app|lib/b.g.dart", &[]),
            ("app|lib/c.g.dart", &[]),
            ("app|lib/unowned.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([
            ("app|lib/a.g.dart".into(), false),
            ("app|lib/b.g.dart".into(), false),
            ("app|lib/c.g.dart".into(), false),
            ("app|lib/unowned.g.dart".into(), false),
        ]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    for (asset, old, new) in [
        ("app|lib/shared.dart", "s1", "s2"),
        ("app|lib/src_a.dart", "sa1", "sa2"),
        ("app|lib/src_b.dart", "sb1", "sb2"),
        ("app|lib/src_c.dart", "sc1", "sc2"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, old, new, Some("f"));
    }
    for (asset, digest) in [
        ("app|lib/a.g.dart", "a1"),
        ("app|lib/b.g.dart", "b1"),
        ("app|lib/c.g.dart", "c1"),
        ("app|lib/unowned.g.dart", "u1"),
        ("app|lib/c1.dart", "x1"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, digest, digest, Some("f"));
    }
    // Leave the three producers without a recorded prior success so their
    // outputs are unconditionally unstable (`certainly_blocked`).
    record_success_action(&mut state, &c1, &["app|lib/c1.dart"]);

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    assert!(
        assess(
            &state,
            &specs,
            &context,
            &current,
            &generated,
            &DeferralScope::default(),
            &mut diag,
        )
        .is_none()
    );

    // Two producers differing only by package group together under `secret_gen`.
    assert_eq!(
        diag.generated_blocker_assets[&BlockerGroupKey {
            builder: "app:summary".into(),
            kind: BlockerAssetKind::UnstableGenerated,
            producer_builder: Some("secret_gen".into()),
            producer_phase: Some(1),
            asset_kind: AssetKind::GDart,
        }],
        BlockerGroupCounts {
            blockers: 2,
            candidates: 1,
            sole_observed_blocker_candidates: 0,
            candidate_blocker_pairs: 2,
            max_candidates_per_blocker: 1,
        }
    );

    let asset_lines = diag.generated_blocker_asset_lines();
    assert_eq!(asset_lines.len(), 3);
    for line in &asset_lines {
        assert!(
            line.contains("builder=app:summary "),
            "candidate builder must stay package-qualified: {line}"
        );
        assert!(
            !line.contains("acme_private_pkg"),
            "private package leaked into generated_blocker_asset: {line}"
        );
        assert!(
            !line.contains("other_private_pkg"),
            "private package leaked into generated_blocker_asset: {line}"
        );
        assert!(
            line.contains("sole_observed_blocker_candidates="),
            "missing renamed sole field: {line}"
        );
        assert!(
            !line.contains("sole_blocker_candidates="),
            "old sole field name must not appear: {line}"
        );
    }
    assert!(
        asset_lines
            .iter()
            .any(|line| line.contains("producer_builder=secret_gen "))
    );
    assert!(
        asset_lines
            .iter()
            .any(|line| line.contains("producer_builder=bare_gen "))
    );
    assert!(
        asset_lines
            .iter()
            .any(|line| line.contains("producer_builder=<unknown> "))
    );

    let reason_lines = diag.generated_blocker_lines();
    assert!(!reason_lines.is_empty());
    for line in &reason_lines {
        assert!(line.contains("sole_observed_reason_candidates="));
        assert!(!line.contains("sole_reason_candidates="));
    }
}

#[test]
fn generated_blocker_deferred_shared_and_uncovered_obligation_not_fabricated() {
    use crate::builder::{BuildTo, BuilderDefinition};
    use crate::plan::{BuildAction, BuilderInstance};
    use diagnostics::{
        BlockerAssetKind, CrossKey, EvaluateOutcome, GeneratedBlockerReason, ReasonCounts,
        ReasonKey,
    };
    use std::sync::Arc;

    let shared_owner = "app|lib/owner.dart";
    let shared_part = super::super::shared_parts::part_id(shared_owner).expect("part id");
    let shared_def = Arc::new(BuilderDefinition {
        adds_to_library: true,
        id: "app:shared_gen".into(),
        kind: BuilderKind::Normal,
        extensions: vec![],
        post_process_input_extensions: vec![],
        build_to: BuildTo::Source,
        phase: 1,
        is_optional: false,
        output_is_optional: false,
        required_input_suffixes: vec![],
        excluded_input_suffixes: vec![],
        applies_builder: None,
        triggers: vec![],
    });
    let shared_builder = ConfiguredBuilder {
        definition: shared_def.clone(),
        target: "app:app".into(),
        package: "app".into(),
        is_root: true,
        target_order: 0,
        target_dependencies: None,
        package_dependencies: Some(BTreeSet::new()),
        phase: 1,
        excluded_input_suffixes: vec![],
        generate_for: vec!["**".into()],
        generate_for_exclude: vec![],
        target_sources: vec!["**".into()],
        target_sources_exclude: vec![],
        options: serde_json::Map::new(),
        runtime_extensions: None,
        runtime_post_process_input_extensions: None,
        part_directive_suffix: None,
    };
    let shared_spec: BuildSpec = Arc::new(BuildAction {
        instance: Arc::new(BuilderInstance {
            builder: shared_def,
            target: "app:app".into(),
            package: "app".into(),
            is_root: true,
            phase: 1,
            instance_key: "app:shared_gen".into(),
            options: serde_json::Map::new(),
            part_directive_suffix: None,
            api_cutoff: false,
        }),
        input: shared_owner.into(),
        outputs: vec![shared_part.clone()],
    });
    let prod_a = make_test_spec(
        "gen_a",
        1,
        "app|lib/shared.dart",
        "app|lib/cond_a.g.dart",
        false,
    );
    let prod_b = make_test_spec(
        "gen_b",
        1,
        "app|lib/shared.dart",
        "app|lib/cond_b.g.dart",
        false,
    );
    let c_both = make_test_spec("summary", 2, "app|lib/c_both.dart", "app|lib/c1.txt", true);
    let c_clean = make_test_spec("summary", 2, "app|lib/c_clean.dart", "app|lib/c2.txt", true);
    let specs = vec![
        shared_spec.clone(),
        prod_a.clone(),
        prod_b.clone(),
        c_both.clone(),
        c_clean.clone(),
    ];
    let builders = vec![shared_builder];
    let shared_plan = super::super::shared_parts::SharedLibraryPlan::new(&specs, &builders);

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c_both.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond_a.g.dart",
                    "app|lib/helper.dart",
                ],
            ),
            (
                "app|lib/c_clean.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond_a.g.dart",
                    "app|lib/cond_b.g.dart",
                ],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/helper.dart", &[]),
            ("app|lib/cond_a.g.dart", &[]),
            ("app|lib/cond_b.g.dart", &[]),
            (shared_owner, &[]),
            (shared_part.as_str(), &[]),
        ]),
        output_locations: BTreeMap::from([
            ("app|lib/cond_a.g.dart".into(), false),
            ("app|lib/cond_b.g.dart".into(), false),
            (shared_part.clone(), false),
        ]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/helper.dart",
        "h1",
        "h1",
        None,
    );
    for (asset, digest, fp) in [
        ("app|lib/cond_a.g.dart", "ca1", "f-ca"),
        ("app|lib/cond_b.g.dart", "cb1", "f-cb"),
        (shared_owner, "ow1", "f-owner"),
        (shared_part.as_str(), "sp1", "f-sp"),
        ("app|lib/c_both.dart", "b1", "f-both"),
        ("app|lib/c_clean.dart", "c1", "f-clean"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, digest, digest, Some(fp));
    }
    record_success_action(&mut state, &shared_spec, &[]);
    record_success_action(&mut state, &prod_a, &[]);
    record_success_action(&mut state, &prod_b, &[]);
    record_success_action(&mut state, &c_both, &["app|lib/c_both.dart"]);
    record_success_action(&mut state, &c_clean, &["app|lib/c_clean.dart"]);

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let scope = DeferralScope {
        builders: &builders,
        shared_libraries: Some(&shared_plan),
        ..DeferralScope::default()
    };
    let mut diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state, &specs, &context, &current, &generated, &scope, &mut diag,
    )
    .expect("deferred candidates need preflight");
    // `helper.dart` adopts both a shared-scope asset (main-check blocker) and
    // an uncovered conditional asset (`cond_b.g.dart`, not in `c_both`'s obligations).
    let answers = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/helper.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-helper".into()),
                deps: Some(vec![shared_owner.into(), "app|lib/cond_b.g.dart".into()]),
            },
        ),
    ]);
    let evidence = evaluate(&state, &assessment, &answers, "seed", &mut diag);
    assert!(evidence.deferred.contains_key(&c_clean.action_key()));
    assert!(!evidence.deferred.contains_key(&c_both.action_key()));
    assert_eq!(
        diag.generated_blocker_cross[&CrossKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            outcome: EvaluateOutcome::GeneratedAsset,
        }],
        1
    );
    assert_eq!(
        diag.generated_blocker_reasons[&ReasonKey {
            builder: "app:summary".into(),
            potentially_deferrable: true,
            reason: GeneratedBlockerReason::EvaluateSharedOld,
        }],
        ReasonCounts {
            candidates: 1,
            candidates_any: 1,
            sole_observed_reason_candidates: 0,
            ..Default::default()
        }
    );
    assert!(!diag.generated_blocker_reasons.contains_key(&ReasonKey {
        builder: "app:summary".into(),
        potentially_deferrable: true,
        reason: GeneratedBlockerReason::EvaluateObligationUncovered,
    }));
    assert!(
        diag.generated_blocker_assets
            .keys()
            .all(|key| key.kind != BlockerAssetKind::ObligationUncoveredConditional)
    );
}

#[test]
fn generated_blocker_metadata_ambiguity_and_insert_blocker_precedence() {
    use diagnostics::{BlockerAssetKind, insert_blocker};

    let planned_a = make_test_spec_with_id(
        "pkg_a:gen1",
        1,
        "app|lib/in1.dart",
        "app|lib/ambig_planned.g.dart",
        false,
    );
    let planned_b = make_test_spec_with_id(
        "pkg_b:gen2",
        2,
        "app|lib/in2.dart",
        "app|lib/ambig_planned.g.dart",
        false,
    );
    let non_blocker_spec = make_test_spec_with_id(
        "pkg_c:non_blocker",
        1,
        "app|lib/in3.dart",
        "app|lib/non_blocker.txt",
        false,
    );
    let rec_ambig_1 = make_test_spec_with_id(
        "pkg_r1:old1",
        1,
        "app|lib/r1.dart",
        "app|lib/ambig_recorded.g.dart",
        false,
    );
    let rec_ambig_2 = make_test_spec_with_id(
        "pkg_r2:old2",
        1,
        "app|lib/r2.dart",
        "app|lib/ambig_recorded.g.dart",
        false,
    );
    let rec_unique = make_test_spec_with_id(
        "pkg_ru:unique_rec",
        1,
        "app|lib/ru.dart",
        "app|lib/unique_recorded.g.dart",
        false,
    );

    let mut state = GraphState::default();
    record_success_action(&mut state, &rec_ambig_1, &[]);
    record_success_action(&mut state, &rec_ambig_2, &[]);
    record_success_action(&mut state, &rec_unique, &[]);
    record_success_action(&mut state, &non_blocker_spec, &[]);

    let specs = vec![planned_a, planned_b, non_blocker_spec];
    let generated: BTreeSet<String> = [
        "app|lib/ambig_planned.g.dart",
        "app|lib/ambig_recorded.g.dart",
        "app|lib/unique_recorded.g.dart",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let metadata = build_blocker_metadata(&state, &specs, &generated, None);

    // Ambiguous planned producers -> unknown / unknown.
    let ambig_planned = &metadata["app|lib/ambig_planned.g.dart"];
    assert_eq!(ambig_planned.producer_builder, None);
    assert_eq!(ambig_planned.producer_phase, None);

    // Ambiguous recorded owners -> unknown / unknown.
    let ambig_recorded = &metadata["app|lib/ambig_recorded.g.dart"];
    assert_eq!(ambig_recorded.producer_builder, None);
    assert_eq!(ambig_recorded.producer_phase, None);

    // Unique recorded fallback -> builder preserved, phase None.
    let unique_recorded = &metadata["app|lib/unique_recorded.g.dart"];
    assert_eq!(
        unique_recorded.producer_builder.as_deref(),
        Some("pkg_ru:unique_rec")
    );
    assert_eq!(unique_recorded.producer_phase, None);

    // Non-blocker outputs outside generated + shared scope are omitted.
    assert!(!metadata.contains_key("app|lib/non_blocker.txt"));

    // insert_blocker keeps the highest-precedence kind regardless of insertion order.
    for (higher, lower) in [
        (
            BlockerAssetKind::SharedPartContribution,
            BlockerAssetKind::SharedLibraryAsset,
        ),
        (
            BlockerAssetKind::SharedPartContribution,
            BlockerAssetKind::UnstableGenerated,
        ),
        (
            BlockerAssetKind::UnclassifiedGenerated,
            BlockerAssetKind::ConditionalGenerated,
        ),
        (
            BlockerAssetKind::SharedLibraryOwnerInput,
            BlockerAssetKind::ObligationUncoveredConditional,
        ),
    ] {
        let mut forward = BTreeMap::new();
        insert_blocker(&mut forward, "app|lib/x.g.dart", higher);
        insert_blocker(&mut forward, "app|lib/x.g.dart", lower);
        assert_eq!(forward["app|lib/x.g.dart"], higher);

        let mut reverse = BTreeMap::new();
        insert_blocker(&mut reverse, "app|lib/x.g.dart", lower);
        insert_blocker(&mut reverse, "app|lib/x.g.dart", higher);
        assert_eq!(reverse["app|lib/x.g.dart"], higher);
    }
}

#[test]
fn generated_blocker_cross_tab_missing_evidence_and_unanswered_unit() {
    use diagnostics::{CrossKey, EvaluateOutcome};

    let prod_cond = make_test_spec(
        "gen",
        1,
        "app|lib/shared.dart",
        "app|lib/cond.g.dart",
        false,
    );
    let c_unanswered_nondef = make_test_spec(
        "summary",
        2,
        "app|lib/c_unanswered_nondef.dart",
        "app|lib/c1.txt",
        true,
    );
    let c_unanswered_def = make_test_spec(
        "summary",
        2,
        "app|lib/c_unanswered_def.dart",
        "app|lib/c2.txt",
        true,
    );
    let c_missing_nondef = make_test_spec(
        "summary",
        2,
        "app|lib/c_missing_nondef.dart",
        "app|lib/c3.txt",
        true,
    );
    let c_missing_def = make_test_spec(
        "summary",
        2,
        "app|lib/c_missing_def.dart",
        "app|lib/c4.txt",
        true,
    );
    let specs = vec![
        prod_cond.clone(),
        c_unanswered_nondef.clone(),
        c_unanswered_def.clone(),
        c_missing_nondef.clone(),
        c_missing_def.clone(),
    ];

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/c_unanswered_nondef.dart",
                &["app|lib/u_unans.dart"],
            ),
            (
                "app|lib/c_unanswered_def.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/u_unans.dart",
                ],
            ),
            (
                "app|lib/c_missing_nondef.dart",
                &["app|lib/shared.dart", "app|lib/base_missing.dart"],
            ),
            (
                "app|lib/c_missing_def.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/cond.g.dart",
                    "app|lib/base_missing.dart",
                ],
            ),
            ("app|lib/shared.dart", &[]),
            ("app|lib/u_unans.dart", &[]),
            ("app|lib/base_missing.dart", &[]),
            ("app|lib/cond.g.dart", &[]),
        ]),
        output_locations: BTreeMap::from([("app|lib/cond.g.dart".into(), false)]),
        ..GraphState::default()
    };
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/shared.dart",
        "s1",
        "s2",
        Some("f-shared"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/u_unans.dart",
        "u1",
        "u2",
        Some("f-unans"),
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/base_missing.dart",
        "b1",
        "b1",
        None,
    );
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/adopted_unbound.dart",
        "a1",
        "a1",
        None,
    );
    for (asset, digest, fp) in [
        ("app|lib/cond.g.dart", "cg1", "f-cond"),
        ("app|lib/c_unanswered_nondef.dart", "c1", "f-c1"),
        ("app|lib/c_unanswered_def.dart", "c2", "f-c2"),
        ("app|lib/c_missing_nondef.dart", "c3", "f-c3"),
        ("app|lib/c_missing_def.dart", "c4", "f-c4"),
    ] {
        insert_snapshot(&mut state, &mut current, asset, digest, digest, Some(fp));
    }
    record_success_action(&mut state, &prod_cond, &[]);
    for spec in [
        &c_unanswered_nondef,
        &c_unanswered_def,
        &c_missing_nondef,
        &c_missing_def,
    ] {
        record_success_action(&mut state, spec, &[spec.input.as_str()]);
    }

    let generated = state.recorded_generated_assets();
    let context = state.dirty_context(&current);
    let mut diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let assessment = assess(
        &state,
        &specs,
        &context,
        &current,
        &generated,
        &DeferralScope::default(),
        &mut diag,
    )
    .expect("candidates need preflight");
    let answers = BTreeMap::from([
        (
            "app|lib/shared.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-shared".into()),
                deps: Some(vec![]),
            },
        ),
        (
            "app|lib/base_missing.dart".to_string(),
            ApiUnitEvidence {
                fingerprint: Some("f-base".into()),
                deps: Some(vec!["app|lib/adopted_unbound.dart".into()]),
            },
        ),
    ]);
    let _evidence = evaluate(&state, &assessment, &answers, "seed", &mut diag);

    for (pd, outcome) in [
        (false, EvaluateOutcome::UnansweredUnit),
        (true, EvaluateOutcome::UnansweredUnit),
        (false, EvaluateOutcome::MissingEvidence),
        (true, EvaluateOutcome::MissingEvidence),
    ] {
        assert_eq!(
            diag.generated_blocker_cross.get(&CrossKey {
                builder: "app:summary".into(),
                potentially_deferrable: pd,
                outcome,
            }),
            Some(&1),
            "expected cross-tab entry for potentially_deferrable={pd}, outcome={outcome:?}"
        );
    }
}

#[test]
fn cost_gate_decision_table() {
    use super::gate::{
        GateInputs, GateOutcome, GateReason, MIN_CANDIDATES_PER_GENERATED, SMALL_CLOSURE_MAX_UNITS,
        SMALL_GENERATED_IN_CLOSURE_MAX, decide,
    };

    struct Case {
        name: &'static str,
        inputs: GateInputs,
        enabled: bool,
        outcome: GateOutcome,
        reason: GateReason,
        skipped: &'static str,
    }

    let cases = [
        Case {
            name: "sp_like_riverpod_and_mockito",
            inputs: GateInputs {
                candidates: 939,
                builders: 2,
                closure_units: 2600,
                generated_in_closure: 700,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Withdraw,
            reason: GateReason::GeneratedDensityTooHigh,
            skipped: "early_exit,stability,fingerprint_query",
        },
        Case {
            name: "sp_like_mockito_only",
            inputs: GateInputs {
                candidates: 391,
                builders: 1,
                closure_units: 2600,
                generated_in_closure: 700,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Withdraw,
            reason: GateReason::GeneratedDensityTooHigh,
            skipped: "early_exit,stability,fingerprint_query",
        },
        Case {
            name: "ws_like_mockito_80_packages",
            inputs: GateInputs {
                candidates: 1451,
                builders: 1,
                closure_units: 5000,
                generated_in_closure: 400,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Withdraw,
            reason: GateReason::GeneratedDensityTooHigh,
            skipped: "early_exit,stability,fingerprint_query",
        },
        Case {
            name: "ws_like_lower_generated_edge",
            inputs: GateInputs {
                candidates: 1451,
                builders: 1,
                closure_units: 3000,
                generated_in_closure: 150,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Withdraw,
            reason: GateReason::GeneratedDensityTooHigh,
            skipped: "early_exit,stability,fingerprint_query",
        },
        Case {
            name: "fanout_source_only_200",
            inputs: GateInputs {
                candidates: 200,
                builders: 1,
                closure_units: 201,
                generated_in_closure: 0,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::NoGeneratedInClosure,
            skipped: "none",
        },
        Case {
            name: "fanout_source_only_large",
            inputs: GateInputs {
                candidates: 2000,
                builders: 1,
                closure_units: 3000,
                generated_in_closure: 0,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::NoGeneratedInClosure,
            skipped: "none",
        },
        Case {
            name: "fixture_small_closure_with_generated_parts",
            inputs: GateInputs {
                candidates: 3,
                builders: 1,
                closure_units: 12,
                generated_in_closure: 3,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::SmallClosure,
            skipped: "none",
        },
        Case {
            name: "small_closure_exact_boundary",
            inputs: GateInputs {
                candidates: 3,
                builders: 1,
                closure_units: SMALL_CLOSURE_MAX_UNITS,
                generated_in_closure: 20,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::SmallClosure,
            skipped: "none",
        },
        Case {
            name: "conditional_closure_fixture_with_large_external_deps",
            inputs: GateInputs {
                candidates: 3,
                builders: 1,
                closure_units: 550,
                generated_in_closure: 1,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::FewGeneratedInClosure,
            skipped: "none",
        },
        Case {
            name: "few_generated_exact_boundary",
            inputs: GateInputs {
                candidates: 5,
                builders: 1,
                closure_units: SMALL_CLOSURE_MAX_UNITS + 1,
                generated_in_closure: SMALL_GENERATED_IN_CLOSURE_MAX,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::FewGeneratedInClosure,
            skipped: "none",
        },
        Case {
            name: "candidates_greatly_outnumber_generated",
            inputs: GateInputs {
                candidates: 500,
                builders: 1,
                closure_units: 600,
                generated_in_closure: 20,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::SufficientCandidateRatio,
            skipped: "none",
        },
        Case {
            name: "ratio_exact_boundary_proceeds",
            inputs: GateInputs {
                candidates: (SMALL_GENERATED_IN_CLOSURE_MAX + 1) * MIN_CANDIDATES_PER_GENERATED,
                builders: 1,
                closure_units: SMALL_CLOSURE_MAX_UNITS + 1,
                generated_in_closure: SMALL_GENERATED_IN_CLOSURE_MAX + 1,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Proceed,
            reason: GateReason::SufficientCandidateRatio,
            skipped: "none",
        },
        Case {
            name: "ratio_one_below_boundary_withdraws",
            inputs: GateInputs {
                candidates: (SMALL_GENERATED_IN_CLOSURE_MAX + 1) * MIN_CANDIDATES_PER_GENERATED - 1,
                builders: 1,
                closure_units: SMALL_CLOSURE_MAX_UNITS + 1,
                generated_in_closure: SMALL_GENERATED_IN_CLOSURE_MAX + 1,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: true,
            outcome: GateOutcome::Withdraw,
            reason: GateReason::GeneratedDensityTooHigh,
            skipped: "early_exit,stability,fingerprint_query",
        },
        Case {
            name: "gate_disabled_forces_proceed_on_sp_like",
            inputs: GateInputs {
                candidates: 939,
                builders: 2,
                closure_units: 2600,
                generated_in_closure: 700,
                changed_units: 1,
                queryable_changed_units: 1,
            },
            enabled: false,
            outcome: GateOutcome::Proceed,
            reason: GateReason::Disabled,
            skipped: "none",
        },
    ];

    for case in cases {
        let decision = decide(case.inputs.clone(), case.enabled);
        assert_eq!(decision.outcome, case.outcome, "case {}", case.name);
        assert_eq!(decision.reason, case.reason, "case {}", case.name);
        assert_eq!(
            decision.skipped_stages_str(),
            case.skipped,
            "case {}",
            case.name
        );
        assert_eq!(decision.inputs, case.inputs, "case {}", case.name);
    }
}

#[test]
fn cost_gate_env_parsing_keeps_default_on_invalid_values() {
    use super::gate::parse_gate_enabled;

    for enabled_value in [
        None,
        Some(""),
        Some("1"),
        Some("true"),
        Some("on"),
        Some("ON"),
        Some("yes"),
        Some("invalid"),
        Some("off_typo"),
    ] {
        assert!(
            parse_gate_enabled(enabled_value),
            "expected gate enabled for {enabled_value:?}"
        );
    }

    for disabled_value in [
        Some("0"),
        Some("false"),
        Some("FALSE"),
        Some("False"),
        Some("off"),
        Some("OFF"),
        Some("Off"),
    ] {
        assert!(
            !parse_gate_enabled(disabled_value),
            "expected gate disabled for {disabled_value:?}"
        );
    }
}

fn dense_generated_assess_fixture() -> (GraphState, Vec<BuildSpec>, Snapshot, BTreeSet<String>) {
    let mut state = GraphState::default();
    let mut specs = Vec::new();
    let mut current = Snapshot::new();
    let mut generated = BTreeSet::new();

    let shared = "app|lib/shared.dart";
    insert_snapshot(
        &mut state,
        &mut current,
        shared,
        "v1",
        "v2",
        Some("fp-shared"),
    );

    // 50 plain libraries and 25 generated parts in the shared closure ->
    // closure_units = 1 (shared) + 50 (plain) + 25 (gen) + 20 (candidates) = 96 (> 64)
    // generated_in_closure = 25 (> 8)
    // candidates = 20 (< 25 * 10 = 250) -> withdraws when gate is enabled.
    let mut shared_deps = Vec::new();
    for i in 0..50 {
        let plain = format!("app|lib/plain_{i:02}.dart");
        let fp = format!("fp-plain-{i}");
        insert_snapshot(&mut state, &mut current, &plain, "p1", "p1", Some(&fp));
        shared_deps.push(plain);
    }
    for i in 0..25 {
        let src = format!("app|lib/gen_src_{i:02}.dart");
        let part = format!("app|lib/gen_src_{i:02}.g.dart");
        let fp = format!("fp-gen-{i}");
        insert_snapshot(&mut state, &mut current, &src, "s1", "s1", None);
        insert_snapshot(&mut state, &mut current, &part, "g1", "g1", Some(&fp));
        let producer = make_test_spec_with_id("app:partgen", 0, &src, &part, false);
        record_success_action(&mut state, &producer, &[&src]);
        specs.push(producer);
        generated.insert(part.clone());
        shared_deps.push(part);
    }
    state.resolver_dep_graph.insert(shared.into(), shared_deps);

    for i in 0..20 {
        let builder = if i < 10 { "app:alpha" } else { "app:beta" };
        let input = format!("app|lib/cand_{i:02}.dart");
        let out = format!("app|lib/cand_{i:02}.out");
        let fp = format!("fp-cand-{i}");
        insert_snapshot(&mut state, &mut current, &input, "c1", "c1", Some(&fp));
        insert_snapshot(&mut state, &mut current, &out, "o1", "o1", None);
        state
            .resolver_dep_graph
            .insert(input.clone(), vec![shared.into()]);
        let spec = make_test_spec_with_id(builder, 1, &input, &out, true);
        record_success_action(&mut state, &spec, &[&input]);
        specs.push(spec);
    }

    (state, specs, current, generated)
}

#[test]
fn cost_gate_assess_withdraws_before_stability_and_keeps_totals_coherent() {
    let (state, specs, current, generated) = dense_generated_assess_fixture();
    let context = state.dirty_context(&current);
    let scope = DeferralScope::default();

    for metrics_enabled in [true, false] {
        reset_stability_call_count();
        let mut cycle_relevant = false;
        let mut diag = CutoffDiagnostics {
            enabled: metrics_enabled,
            ..Default::default()
        };
        let mut scratch = AssessScratch::with_recorded_generated(&generated);
        let assessment = assess_scheduled_with_gate(
            &state,
            &specs,
            &context,
            &current,
            &scope,
            None,
            &mut scratch,
            &mut cycle_relevant,
            &mut diag,
            true,
        );
        assert!(
            assessment.is_none(),
            "gate must withdraw (metrics_enabled={metrics_enabled})"
        );
        assert_eq!(
            stability_call_count(),
            0,
            "withdrawal must skip stability proof (metrics_enabled={metrics_enabled})"
        );
        assert!(!cycle_relevant);
        assert!(!diag.preflight_skipped);
        assert!(diag.gate_withdrawn());
        assert_eq!(diag.total_candidates, 20);
        assert_eq!(diag.total_generated_blocked, 0);
        assert_eq!(diag.total_waived, 0);
        assert_eq!(diag.blocked_notice(), None);
        assert_eq!(diag.query_units, 0);
        assert_eq!(
            diag.cost_gate_line().as_deref(),
            Some(
                "Rust cutoff metrics: stage=cost_gate decision=withdraw reason=generated_density_too_high candidates=20 builders=2 closure_units=96 generated_in_closure=25 changed_units=1 queryable_changed_units=1 skipped=early_exit,stability,fingerprint_query"
            )
        );
        if metrics_enabled {
            assert_eq!(diag.assess["app:alpha"].candidates, 10);
            assert_eq!(diag.assess["app:beta"].candidates, 10);
        } else {
            assert!(diag.assess.is_empty());
        }
        assert!(diag.evaluate.is_empty());
    }

    // Schedule-rescue call with Some(&schedule) makes the identical decision.
    reset_stability_call_count();
    let empty_schedule = BTreeSet::new();
    let mut cycle_relevant = false;
    let mut rescue_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let mut rescue_scratch = AssessScratch::with_recorded_generated(&generated);
    let rescued = assess_scheduled_with_gate(
        &state,
        &specs,
        &context,
        &current,
        &scope,
        Some(&empty_schedule),
        &mut rescue_scratch,
        &mut cycle_relevant,
        &mut rescue_diag,
        true,
    );
    assert!(rescued.is_none());
    assert!(rescue_diag.gate_withdrawn());
    assert_eq!(stability_call_count(), 0);

    // With gate disabled, assessment proceeds into stability and returns Some(Assessment).
    reset_stability_call_count();
    let mut cycle_relevant = false;
    let mut disabled_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let mut disabled_scratch = AssessScratch::with_recorded_generated(&generated);
    let assessment = assess_scheduled_with_gate(
        &state,
        &specs,
        &context,
        &current,
        &scope,
        None,
        &mut disabled_scratch,
        &mut cycle_relevant,
        &mut disabled_diag,
        false,
    );
    assert!(assessment.is_some());
    assert!(!disabled_diag.gate_withdrawn());
    assert_eq!(
        disabled_diag
            .cost_gate
            .as_ref()
            .map(|d| (d.outcome, d.reason)),
        Some((GateOutcome::Proceed, GateReason::Disabled))
    );
    assert_eq!(stability_call_count(), 1);
    assert_eq!(
        disabled_diag.cost_gate_line().as_deref(),
        Some(
            "Rust cutoff metrics: stage=cost_gate decision=proceed reason=disabled candidates=20 builders=2 closure_units=96 generated_in_closure=25 changed_units=1 queryable_changed_units=1 skipped=none"
        )
    );
}

#[test]
fn is_known_generated_tracks_unrecorded_declared_outputs_across_scan_and_hashset_paths() {
    for changed_count in [8usize, 9usize] {
        let mut state = GraphState::default();
        let mut current = Snapshot::new();
        let mut specs = Vec::new();
        // Recorded generated set intentionally omits the newly declared output.
        let generated = BTreeSet::new();

        let producer_src = "app|lib/producer.dart";
        let declared_out = "app|lib/newly_declared.g.dart";
        insert_snapshot(&mut state, &mut current, producer_src, "ps1", "ps1", None);
        insert_snapshot(
            &mut state,
            &mut current,
            declared_out,
            "v1",
            "v2",
            Some("fp-declared-out"),
        );
        let producer_spec =
            make_test_spec_with_id("app:partgen", 0, producer_src, declared_out, false);
        specs.push(producer_spec);

        // Add unrelated changed files outside the closure so changed_set.len()
        // hits both the <= 8 scan path (8) and the > 8 HashSet path (9).
        for i in 0..(changed_count - 1) {
            let unrelated = format!("app|lib/unrelated_{i:02}.dart");
            insert_snapshot(&mut state, &mut current, &unrelated, "u1", "u2", None);
        }

        let cand_input = "app|lib/cand.dart";
        let cand_out = "app|lib/cand.out";
        insert_snapshot(
            &mut state,
            &mut current,
            cand_input,
            "c1",
            "c1",
            Some("fp-cand"),
        );
        insert_snapshot(&mut state, &mut current, cand_out, "o1", "o1", None);
        state
            .resolver_dep_graph
            .insert(cand_input.into(), vec![declared_out.into()]);
        let cand_spec = make_test_spec_with_id("app:consumer", 1, cand_input, cand_out, true);
        record_success_action(&mut state, &cand_spec, &[cand_input]);
        specs.push(cand_spec);

        let context = state.dirty_context(&current);
        assert_eq!(context.changed().len(), changed_count);

        let scope = DeferralScope::default();
        let mut cycle_relevant = false;
        let mut diag = CutoffDiagnostics {
            enabled: true,
            ..Default::default()
        };
        let mut scratch = AssessScratch::with_recorded_generated(&generated);
        let assessment = assess_scheduled_with_gate(
            &state,
            &specs,
            &context,
            &current,
            &scope,
            None,
            &mut scratch,
            &mut cycle_relevant,
            &mut diag,
            true,
        );

        assert!(
            assessment.is_none(),
            "declared output must be excluded from query (changed_count={changed_count})"
        );
        assert!(
            diag.cost_gate.is_none(),
            "empty-query exit must occur before the cost gate (changed_count={changed_count})"
        );
        assert_eq!(diag.total_candidates, 1);
        assert_eq!(diag.total_generated_blocked, 1);
        let counts = &diag.assess["app:consumer"];
        assert_eq!(counts.no_query_generated_asset, 1);
        assert_eq!(counts.no_query_deleted_or_appeared, 0);
    }
}

#[test]
fn missing_source_fingerprints_selects_only_unbound_unreported_sources_in_cutoff_closures() {
    use super::super::transaction::{PendingTransaction, SourceEdit};
    use std::sync::Arc;

    let partgen = make_test_spec(
        "partgen",
        0,
        "app|lib/shared.dart",
        "app|lib/shared.g.dart",
        false,
    );
    let summary = make_test_spec(
        "summary",
        1,
        "app|lib/consumer.dart",
        "app|lib/consumer.txt",
        true,
    );
    let ast_summary = make_test_spec("summary", 1, "app|lib/ast.dart", "app|lib/ast.txt", true);
    let specs = vec![partgen.clone(), summary.clone(), ast_summary.clone()];
    let expected_outputs: BTreeSet<String> = specs
        .iter()
        .flat_map(|spec| spec.outputs.iter().cloned())
        .collect();

    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/consumer.dart",
                &[
                    "app|lib/shared.dart",
                    "app|lib/util.dart",
                    "app|lib/bom.dart",
                    "app|lib/edited.dart",
                    "ext|lib/ext.dart",
                    "app|lib/stale.dart",
                    "app|lib/bound.dart",
                    "app|lib/overlay.dart",
                    "app|lib/deleted.dart",
                    "app|lib/conflict.dart",
                ],
            ),
            ("app|lib/shared.dart", &["app|lib/shared.g.dart"]),
            ("app|lib/shared.g.dart", &[]),
            ("app|lib/util.dart", &[]),
            ("app|lib/bom.dart", &[]),
            ("app|lib/edited.dart", &[]),
            ("ext|lib/ext.dart", &[]),
            ("app|lib/stale.dart", &[]),
            ("app|lib/bound.dart", &[]),
            ("app|lib/overlay.dart", &[]),
            ("app|lib/deleted.dart", &[]),
            ("app|lib/conflict.dart", &[]),
            ("app|lib/ast.dart", &["app|lib/ast_only.dart"]),
            ("app|lib/ast_only.dart", &[]),
            ("app|lib/opt_out_only.dart", &[]),
        ]),
        ..GraphState::default()
    };
    // `consumer.dart` and `util.dart` were learned during the build; `bom.dart`
    // was visited and reported unavailable; `stale.dart` carries an outdated
    // fingerprint from an earlier build; `shared.dart` was cached by an earlier
    // opted-out action on the same worker and has no report or fingerprint.
    // `bound.dart` carries a matching record from an earlier build and no
    // report this build, so only the digest-match guard excludes it.
    state.asset_fingerprints.insert(
        "app|lib/bound.dart".into(),
        ApiFingerprintRecord {
            digest: "d-bound".into(),
            fingerprint: "fp-bound".into(),
        },
    );
    state.asset_fingerprints.insert(
        "app|lib/stale.dart".into(),
        ApiFingerprintRecord {
            digest: "stale-old".into(),
            fingerprint: "fp-stale-old".into(),
        },
    );
    state.merge_api_fingerprints(BTreeMap::from([
        (
            "app|lib/consumer.dart".into(),
            Some(ApiFingerprintRecord {
                digest: "d-consumer".into(),
                fingerprint: "fp-consumer".into(),
            }),
        ),
        (
            "app|lib/util.dart".into(),
            Some(ApiFingerprintRecord {
                digest: "d-util".into(),
                fingerprint: "fp-util".into(),
            }),
        ),
        ("app|lib/bom.dart".into(), None),
        (
            "app|lib/conflict.dart".into(),
            Some(ApiFingerprintRecord {
                digest: "d-conflict".into(),
                fingerprint: "fp-conflict-a".into(),
            }),
        ),
    ]));
    // A second, disagreeing report drops `conflict.dart` evidence for the
    // rest of the build; backfill must not resurrect it.
    state.merge_api_fingerprints(BTreeMap::from([(
        "app|lib/conflict.dart".into(),
        Some(ApiFingerprintRecord {
            digest: "d-conflict".into(),
            fingerprint: "fp-conflict-b".into(),
        }),
    )]));

    let mut transaction = PendingTransaction::new(&specs, &state, Vec::new());
    transaction.pending_actions.insert(
        partgen.action_key(),
        crate::graph::ActionState {
            builder: partgen.instance.builder.id.clone(),
            input: partgen.input.clone(),
            status: "success".into(),
            resolver_entrypoints: vec!["app|lib/opt_out_only.dart".into()],
            ..Default::default()
        },
    );
    transaction.pending_actions.insert(
        summary.action_key(),
        crate::graph::ActionState {
            builder: summary.instance.builder.id.clone(),
            input: summary.input.clone(),
            status: "success".into(),
            resolver_entrypoints: vec!["app|lib/consumer.dart".into()],
            ..Default::default()
        },
    );
    transaction.pending_actions.insert(
        ast_summary.action_key(),
        crate::graph::ActionState {
            builder: ast_summary.instance.builder.id.clone(),
            input: ast_summary.input.clone(),
            status: "success".into(),
            resolver_entrypoints: vec!["app|lib/ast.dart".into()],
            resolver_content_reads: vec!["app|lib/ast_only.dart".into()],
            ..Default::default()
        },
    );
    transaction.overlay.insert(
        "app|lib/overlay.dart".into(),
        Arc::from(b"overlay".as_slice()),
    );
    transaction
        .deleted_overlay
        .insert("app|lib/deleted.dart".into());
    transaction.source_edits.insert(
        "app|lib/edited.dart".into(),
        SourceEdit {
            original: Arc::from(b"old".as_slice()),
            updated: Arc::from(b"new".as_slice()),
        },
    );

    let asset_digests = BTreeMap::from([
        ("app|lib/consumer.dart".into(), "d-consumer".into()),
        ("app|lib/shared.dart".into(), "d-shared".into()),
        ("app|lib/util.dart".into(), "d-util".into()),
        ("app|lib/bom.dart".into(), "d-bom".into()),
        ("app|lib/edited.dart".into(), "d-edited".into()),
        ("ext|lib/ext.dart".into(), "d-ext".into()),
        ("app|lib/stale.dart".into(), "d-stale-new".into()),
        ("app|lib/bound.dart".into(), "d-bound".into()),
        ("app|lib/overlay.dart".into(), "d-overlay".into()),
        ("app|lib/deleted.dart".into(), "d-deleted".into()),
        ("app|lib/conflict.dart".into(), "d-conflict".into()),
        ("app|lib/shared.g.dart".into(), "d-shared-g".into()),
        ("app|lib/ast.dart".into(), "d-ast".into()),
        ("app|lib/ast_only.dart".into(), "d-ast-only".into()),
        ("app|lib/opt_out_only.dart".into(), "d-opt-out".into()),
    ]);
    let mut external_loads = 0usize;
    let missing = missing_source_fingerprints(
        &state,
        &specs,
        &transaction,
        &expected_outputs,
        &asset_digests,
        || {
            external_loads += 1;
            Arc::new(BTreeSet::from(["ext".to_owned()]))
        },
    );
    assert_eq!(external_loads, 1);
    assert_eq!(
        missing,
        vec![
            ("app|lib/shared.dart".to_owned(), "d-shared".to_owned()),
            ("app|lib/stale.dart".to_owned(), "d-stale-new".to_owned()),
        ]
    );

    let results = BTreeMap::from([
        (
            "app|lib/shared.dart".to_owned(),
            ApiUnitEvidence {
                fingerprint: Some("fp-shared".to_owned()),
                deps: Some(vec!["app|lib/shared.g.dart".to_owned()]),
            },
        ),
        (
            "app|lib/stale.dart".to_owned(),
            ApiUnitEvidence {
                fingerprint: None,
                deps: None,
            },
        ),
    ]);
    state.merge_api_fingerprints(fingerprint_records_from_evidence(&missing, &results));
    assert_eq!(
        state.asset_fingerprints.get("app|lib/shared.dart"),
        Some(&ApiFingerprintRecord {
            digest: "d-shared".into(),
            fingerprint: "fp-shared".into(),
        })
    );
    assert!(!state.asset_fingerprints.contains_key("app|lib/stale.dart"));

    // Once reported, no units remain missing; without unbound external entries
    // in `asset_digests`, external package scanning is skipped entirely.
    let mut local_digests = asset_digests;
    local_digests.remove("ext|lib/ext.dart");
    let mut second_external_loads = 0usize;
    let after = missing_source_fingerprints(
        &state,
        &specs,
        &transaction,
        &expected_outputs,
        &local_digests,
        || {
            second_external_loads += 1;
            Arc::new(BTreeSet::from(["ext".to_owned()]))
        },
    );
    assert!(after.is_empty());
    assert_eq!(second_external_loads, 0);
}

#[test]
fn assess_defers_external_packages_and_preserves_generated_count_on_empty_candidates() {
    use std::cell::Cell;

    // 1. Empty candidates exit: lazy external_packages is never called, and
    // diagnostics.generated_assets matches state.recorded_generated_assets()
    // when diagnostics are enabled.
    let mut state = GraphState::default();
    let mut current = Snapshot::new();
    insert_snapshot(
        &mut state,
        &mut current,
        "app|lib/unrelated.dart",
        "v1",
        "v2",
        None,
    );
    state
        .output_locations
        .insert("app|lib/from_locations.g.dart".into(), false);
    state.actions.insert(
        "app|target:app:prod".into(),
        ActionState {
            builder: "app:prod".into(),
            input: "app|lib/a.dart".into(),
            outputs: vec![
                "app|lib/from_locations.g.dart".into(),
                "app|lib/from_action.g.dart".into(),
            ],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    let context = state.dirty_context(&current);
    let external_calls = Cell::new(0usize);
    let load_external = || {
        external_calls.set(external_calls.get() + 1);
        Arc::new(BTreeSet::from(["ext".to_owned()]))
    };
    let scope = DeferralScope {
        external_packages: ExternalPackages::Lazy(&load_external),
        ..Default::default()
    };
    let mut scratch = AssessScratch::default();
    let mut cycle_relevant = false;
    let mut diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let result = assess_scheduled_with_gate(
        &state,
        &[],
        &context,
        &current,
        &scope,
        None,
        &mut scratch,
        &mut cycle_relevant,
        &mut diag,
        true,
    );
    assert!(result.is_none());
    assert_eq!(external_calls.get(), 0);
    assert_eq!(
        diag.generated_assets,
        state.recorded_generated_assets().len()
    );
    assert_eq!(diag.generated_assets, 2);

    // 2. Gate withdrawal does not invoke lazy external_packages.
    let (dense_state, dense_specs, dense_current, _dense_generated) =
        dense_generated_assess_fixture();
    let dense_context = dense_state.dirty_context(&dense_current);
    let mut dense_scratch = AssessScratch::default();
    let mut dense_diag = CutoffDiagnostics {
        enabled: true,
        ..Default::default()
    };
    let withdrawn = assess_scheduled_with_gate(
        &dense_state,
        &dense_specs,
        &dense_context,
        &dense_current,
        &scope,
        None,
        &mut dense_scratch,
        &mut cycle_relevant,
        &mut dense_diag,
        true,
    );
    assert!(withdrawn.is_none());
    assert!(dense_diag.gate_withdrawn());
    assert_eq!(external_calls.get(), 0);
    assert_eq!(
        dense_diag.generated_assets,
        dense_state.recorded_generated_assets().len()
    );
}

#[test]
fn missing_source_fingerprints_excludes_direct_reads_from_resolver_reads_but_keeps_entrypoints() {
    let mut state = GraphState {
        resolver_dep_graph: graph(&[
            (
                "app|lib/entry.dart",
                &["app|lib/z_dep.dart", "app|lib/a_dep.dart"],
            ),
            ("app|lib/z_dep.dart", &[]),
            ("app|lib/a_dep.dart", &[]),
            (
                "app|lib/direct_only.dart",
                &["app|lib/hidden_via_direct.dart"],
            ),
            ("app|lib/hidden_via_direct.dart", &[]),
        ]),
        ..GraphState::default()
    };
    let spec = make_test_spec("optin", 0, "app|lib/entry.dart", "app|lib/entry.out", true);
    let specs = vec![spec.clone()];
    let mut transaction =
        crate::build::transaction::PendingTransaction::new(&[], &state, Vec::new());
    transaction.pending_actions.insert(
        spec.action_key(),
        ActionState {
            builder: spec.instance.builder.id.clone(),
            input: spec.input.clone(),
            outputs: spec.outputs.clone(),
            // Both entry.dart and direct_only.dart are in reads: entry.dart
            // must STILL be included because it is in resolver_entrypoints,
            // while direct_only.dart must be excluded from resolver_reads.
            reads: vec![
                "app|lib/entry.dart".into(),
                "app|lib/direct_only.dart".into(),
            ],
            resolver_entrypoints: vec!["app|lib/entry.dart".into()],
            resolver_reads: vec!["app|lib/direct_only.dart".into()],
            status: "success".into(),
            ..ActionState::default()
        },
    );
    let expected_outputs = BTreeSet::new();
    let asset_digests = BTreeMap::from([
        ("app|lib/entry.dart".into(), "b3-e".into()),
        ("app|lib/z_dep.dart".into(), "b3-z".into()),
        ("app|lib/a_dep.dart".into(), "b3-a".into()),
        ("app|lib/direct_only.dart".into(), "b3-d".into()),
        ("app|lib/hidden_via_direct.dart".into(), "b3-h".into()),
    ]);
    let missing = missing_source_fingerprints(
        &state,
        &specs,
        &transaction,
        &expected_outputs,
        &asset_digests,
        || Arc::new(BTreeSet::new()),
    );
    // Must be sorted by asset ID and exclude direct_only.dart + its closure.
    assert_eq!(
        missing,
        vec![
            ("app|lib/a_dep.dart".to_owned(), "b3-a".to_owned()),
            ("app|lib/entry.dart".to_owned(), "b3-e".to_owned()),
            ("app|lib/z_dep.dart".to_owned(), "b3-z".to_owned()),
        ]
    );
    state.asset_fingerprints.clear();
}
