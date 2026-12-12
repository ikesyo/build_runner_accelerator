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
        .filter(|asset| universe.contains(asset))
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
    use crate::builder::{BuildTo, BuilderDefinition};
    use crate::plan::{BuildAction, BuilderInstance};
    use std::sync::Arc;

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
        external_packages: BTreeSet::from(["ext".into()]),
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
        external_packages: BTreeSet::from(["ext".into()]),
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
        external_packages: BTreeSet::from(["ext".to_string()]),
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
