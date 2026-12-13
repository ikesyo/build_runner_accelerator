use super::super::cutoff::{CutoffEvidence, DeferredAction, Obligation};
use super::super::dirty::{
    ATTRIBUTION_BITSET_BUDGET_BYTES, expand_dirty_dependents_attribution_graph_built,
    expand_dirty_dependents_legacy, expand_dirty_dependents_with_removed,
    expand_dirty_dependents_with_source_changes,
};
use super::*;
use crate::protocol::GlobRead;

fn dirty_key_set(dirty: &[BuildSpec]) -> BTreeSet<String> {
    dirty.iter().map(|spec| spec.action_key()).collect()
}

fn empty_evidence() -> CutoffEvidence {
    CutoffEvidence {
        clean_actions: BTreeSet::new(),
        deferred: BTreeMap::new(),
        learned_edges: BTreeMap::new(),
        learned: BTreeMap::new(),
    }
}

fn obligation(producer: &BuildSpec, asset: &str) -> Obligation {
    Obligation {
        producer: producer.action_key(),
        asset: asset.to_owned(),
        digest: format!("digest:{asset}"),
    }
}

fn defer(evidence: &mut CutoffEvidence, spec: &BuildSpec, obligations: Vec<Obligation>) {
    evidence.deferred.insert(
        spec.action_key(),
        DeferredAction {
            spec: spec.clone(),
            obligations,
        },
    );
}

fn action_state(spec: &BuildSpec) -> ActionState {
    ActionState {
        builder: spec.instance.builder.id.clone(),
        input: spec.input.clone(),
        outputs: spec.outputs.clone(),
        status: "success".to_owned(),
        ..ActionState::default()
    }
}

fn expand_sets(
    initial_dirty: &[BuildSpec],
    specs: &[BuildSpec],
    state: &GraphState,
    removed: &[(String, u32, BuilderKind)],
    cutoff: Option<&CutoffEvidence>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut actual = initial_dirty.to_vec();
    expand_dirty_dependents_with_removed(&mut actual, specs, state, removed, cutoff);
    let mut legacy = initial_dirty.to_vec();
    expand_dirty_dependents_legacy(&mut legacy, specs, state, removed, &BTreeSet::new(), cutoff);
    (dirty_key_set(&actual), dirty_key_set(&legacy))
}

#[test]
fn obligation_attribution_waived_exact_seed_stays_clean() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    let prod = build_spec(&prod_b, "app|lib/p.dart", &["app|lib/p.g.dart"]);
    let deferred_cons = build_spec(&cons_b, "app|lib/c_def.dart", &["app|lib/c_def.txt"]);
    let plain_cons = build_spec(&cons_b, "app|lib/c_plain.dart", &["app|lib/c_plain.txt"]);
    let specs = vec![prod.clone(), deferred_cons.clone(), plain_cons.clone()];

    let mut state = GraphState::default();
    state.actions.insert(prod.action_key(), action_state(&prod));
    let mut def_state = action_state(&deferred_cons);
    def_state.resolver_entrypoints = vec!["app|lib/top.dart".into()];
    state.actions.insert(deferred_cons.action_key(), def_state);
    let mut plain_state = action_state(&plain_cons);
    plain_state.resolver_entrypoints = vec!["app|lib/top.dart".into()];
    state.actions.insert(plain_cons.action_key(), plain_state);
    state.resolver_dep_graph = BTreeMap::from([
        ("app|lib/top.dart".into(), vec!["app|lib/mid.dart".into()]),
        ("app|lib/mid.dart".into(), vec!["app|lib/p.g.dart".into()]),
    ]);

    let mut evidence = empty_evidence();
    defer(
        &mut evidence,
        &deferred_cons,
        vec![obligation(&prod, "app|lib/p.g.dart")],
    );

    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&prod),
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([prod.action_key(), plain_cons.action_key()])
    );

    // One deferred action, two reverse dependency keys and one entrypoint.
    // Each row needs two one-word bitsets. One byte less forces legacy expansion.
    let bytes = 4 * 2 * size_of::<u64>();
    for (budget, expect_graph) in [(bytes - 1, false), (bytes, true)] {
        let mut dirty = vec![prod.clone()];
        let built = expand_dirty_dependents_attribution_graph_built(
            &mut dirty,
            &specs,
            &state,
            budget,
            Some(&evidence),
        );
        assert_eq!(built, expect_graph);
        assert_eq!(dirty_key_set(&dirty), legacy);
    }
}

#[test]
fn obligation_attribution_second_non_waived_exact_seed_dirties_consumer() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    let p1 = build_spec(&prod_b, "app|lib/p1.dart", &["app|lib/p1.g.dart"]);
    let p2 = build_spec(&prod_b, "app|lib/p2.dart", &["app|lib/p2.g.dart"]);
    let c1 = build_spec(&cons_b, "app|lib/c1.dart", &["app|lib/c1.txt"]);
    let c2 = build_spec(&cons_b, "app|lib/c2.dart", &["app|lib/c2.txt"]);
    let specs = vec![p1.clone(), p2.clone(), c1.clone(), c2.clone()];

    let mut state = GraphState::default();
    for spec in &specs {
        let mut record = action_state(spec);
        if spec.action_key() == c1.action_key() || spec.action_key() == c2.action_key() {
            record.resolver_entrypoints = vec!["app|lib/entry.dart".into()];
        }
        state.actions.insert(spec.action_key(), record);
    }
    state.resolver_dep_graph = BTreeMap::from([(
        "app|lib/entry.dart".into(),
        vec!["app|lib/p1.g.dart".into(), "app|lib/p2.g.dart".into()],
    )]);

    let mut evidence = empty_evidence();
    // c1 only waives p1; c2 waives both p1 and p2.
    defer(
        &mut evidence,
        &c1,
        vec![obligation(&p1, "app|lib/p1.g.dart")],
    );
    defer(
        &mut evidence,
        &c2,
        vec![
            obligation(&p1, "app|lib/p1.g.dart"),
            obligation(&p2, "app|lib/p2.g.dart"),
        ],
    );

    let (actual, legacy) = expand_sets(
        &[p1.clone(), p2.clone()],
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([p1.action_key(), p2.action_key(), c1.action_key()])
    );
}

#[test]
fn obligation_attribution_multi_output_producer_exact_vs_ordinary_output() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    for extra in ["app|lib/a_extra.g.dart", "app|lib/z_extra.g.dart"] {
        let prod = build_spec(
            &prod_b,
            "app|lib/p.dart",
            &["app|lib/m_exact.g.dart", extra],
        );
        let cons = build_spec(&cons_b, "app|lib/c.dart", &["app|lib/c.txt"]);
        let specs = vec![prod.clone(), cons.clone()];

        let mut state = GraphState::default();
        state.actions.insert(prod.action_key(), action_state(&prod));
        let mut cons_state = action_state(&cons);
        cons_state.resolver_entrypoints = vec!["app|lib/entry.dart".into()];
        state.actions.insert(cons.action_key(), cons_state);
        state.resolver_dep_graph = BTreeMap::from([(
            "app|lib/entry.dart".into(),
            vec!["app|lib/m_exact.g.dart".into()],
        )]);

        let mut evidence = empty_evidence();
        defer(
            &mut evidence,
            &cons,
            vec![obligation(&prod, "app|lib/m_exact.g.dart")],
        );

        // Exact-only reach: consumer stays clean.
        let (actual, legacy) = expand_sets(
            std::slice::from_ref(&prod),
            &specs,
            &state,
            &[],
            Some(&evidence),
        );
        assert_eq!(actual, legacy);
        assert_eq!(actual, BTreeSet::from([prod.action_key()]));

        // Reaching consumer through the non-obligated second output dirties it.
        state
            .resolver_dep_graph
            .get_mut("app|lib/entry.dart")
            .unwrap()
            .push(extra.into());
        let (actual, legacy) = expand_sets(
            std::slice::from_ref(&prod),
            &specs,
            &state,
            &[],
            Some(&evidence),
        );
        assert_eq!(actual, legacy);
        assert_eq!(
            actual,
            BTreeSet::from([prod.action_key(), cons.action_key()])
        );
    }
}

#[test]
fn obligation_attribution_deferred_chain_waived_vs_dirtied() {
    let b0 = configured_builder("gen0", "app:root", 0, 0);
    let b1 = configured_builder("gen1", "app:root", 0, 1);
    let b2 = configured_builder("gen2", "app:root", 0, 2);
    let p = build_spec(&b0, "app|lib/p.dart", &["app|lib/p.g.dart"]);
    let other = build_spec(&b0, "app|lib/other.dart", &["app|lib/other.g.dart"]);
    let a = build_spec(&b1, "app|lib/a.dart", &["app|lib/a.g.dart"]);
    let b = build_spec(&b2, "app|lib/b.dart", &["app|lib/b.txt"]);
    let c = build_spec(&b2, "app|lib/c.dart", &["app|lib/c.txt"]);
    let specs = vec![p.clone(), other.clone(), a.clone(), b.clone(), c.clone()];

    let mut state = GraphState::default();
    for spec in &specs {
        state.actions.insert(spec.action_key(), action_state(spec));
    }
    state
        .actions
        .get_mut(&a.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/a_entry.dart".into()];
    state
        .actions
        .get_mut(&b.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/b_entry.dart".into()];
    state
        .actions
        .get_mut(&c.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/c_entry.dart".into()];
    state.resolver_dep_graph = BTreeMap::from([
        (
            "app|lib/a_entry.dart".into(),
            vec!["app|lib/p.g.dart".into(), "app|lib/other.g.dart".into()],
        ),
        (
            "app|lib/b_entry.dart".into(),
            vec!["app|lib/a.g.dart".into()],
        ),
        (
            "app|lib/c_entry.dart".into(),
            vec!["app|lib/a.g.dart".into()],
        ),
    ]);

    let mut evidence = empty_evidence();
    // A waives P, B waives only P (NOT A), C waives A.
    defer(&mut evidence, &a, vec![obligation(&p, "app|lib/p.g.dart")]);
    defer(&mut evidence, &b, vec![obligation(&p, "app|lib/p.g.dart")]);
    defer(&mut evidence, &c, vec![obligation(&a, "app|lib/a.g.dart")]);

    // Variant 1: only P is dirty -> A stays clean, so A's seed never fires and B/C stay clean.
    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&p),
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(actual, BTreeSet::from([p.action_key()]));

    // Variant 2: `other` dirties A ordinarily -> A fires its exact seed in the next round,
    // dirtying B (unwaived) while C (waiving A's exact seed) stays clean.
    let (actual, legacy) = expand_sets(
        &[p.clone(), other.clone()],
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            p.action_key(),
            other.action_key(),
            a.action_key(),
            b.action_key(),
        ])
    );
}

#[test]
fn obligation_attribution_late_round_seed_reaches_visited_hub_with_cycle() {
    let b0 = configured_builder("gen0", "app:root", 0, 0);
    let b1 = configured_builder("gen1", "app:root", 0, 1);
    let b2 = configured_builder("gen2", "app:root", 0, 2);

    let p = build_spec(&b0, "app|lib/p.dart", &["app|lib/p.g.dart"]);
    // Non-deferred intermediate dirtied only by round-end propagation of P's exact seed.
    let q = build_spec(&b1, "app|lib/q.dart", &["app|lib/q.g.dart"]);
    let c_hub_waives_p = build_spec(&b2, "app|lib/c_hub_p.dart", &["app|lib/c_hub_p.txt"]);
    let c_cycle_waives_p = build_spec(&b2, "app|lib/c_cycle_p.dart", &["app|lib/c_cycle_p.txt"]);
    let c_hub_waives_both = build_spec(&b2, "app|lib/c_both.dart", &["app|lib/c_both.txt"]);
    let specs = vec![
        p.clone(),
        q.clone(),
        c_hub_waives_p.clone(),
        c_cycle_waives_p.clone(),
        c_hub_waives_both.clone(),
    ];

    let mut state = GraphState::default();
    for spec in &specs {
        state.actions.insert(spec.action_key(), action_state(spec));
    }
    state
        .actions
        .get_mut(&q.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/q_entry.dart".into()];
    state
        .actions
        .get_mut(&c_hub_waives_p.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/hub.dart".into()];
    state
        .actions
        .get_mut(&c_hub_waives_both.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/hub.dart".into()];
    state
        .actions
        .get_mut(&c_cycle_waives_p.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/cycle.dart".into()];

    // Ancestor graph:
    //   p.g.dart -> q_entry.dart (dirties non-deferred Q in round 1 propagation)
    //   p.g.dart -> hub.dart <-> cycle.dart (both visited by P in round 1)
    //   q.g.dart -> hub.dart <-> cycle.dart (Q fires in round 2 onto already-visited nodes)
    state.resolver_dep_graph = BTreeMap::from([
        (
            "app|lib/q_entry.dart".into(),
            vec!["app|lib/p.g.dart".into()],
        ),
        (
            "app|lib/hub.dart".into(),
            vec![
                "app|lib/p.g.dart".into(),
                "app|lib/q.g.dart".into(),
                "app|lib/cycle.dart".into(),
            ],
        ),
        ("app|lib/cycle.dart".into(), vec!["app|lib/hub.dart".into()]),
    ]);

    let mut evidence = empty_evidence();
    defer(
        &mut evidence,
        &c_hub_waives_p,
        vec![obligation(&p, "app|lib/p.g.dart")],
    );
    defer(
        &mut evidence,
        &c_cycle_waives_p,
        vec![obligation(&p, "app|lib/p.g.dart")],
    );
    defer(
        &mut evidence,
        &c_hub_waives_both,
        vec![
            obligation(&p, "app|lib/p.g.dart"),
            obligation(&q, "app|lib/q.g.dart"),
        ],
    );

    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&p),
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            p.action_key(),
            q.action_key(),
            c_hub_waives_p.action_key(),
            c_cycle_waives_p.action_key(),
        ])
    );
}

#[test]
fn obligation_attribution_builds_graph_lazily_only_on_ancestor_seed() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    let obligated_p = build_spec(&prod_b, "app|lib/ob.dart", &["app|lib/ob.g.dart"]);
    let unrelated_p = build_spec(&prod_b, "app|lib/other.dart", &["app|lib/other.g.dart"]);
    let c_direct = build_spec(&cons_b, "app|lib/c_direct.dart", &["app|lib/c_direct.txt"]);
    let c_entry = build_spec(&cons_b, "app|lib/c_entry.dart", &["app|lib/c_entry.txt"]);
    let specs = vec![
        obligated_p.clone(),
        unrelated_p.clone(),
        c_direct.clone(),
        c_entry.clone(),
    ];

    let mut state = GraphState::default();
    for spec in &specs {
        state.actions.insert(spec.action_key(), action_state(spec));
    }
    state
        .actions
        .get_mut(&c_direct.action_key())
        .unwrap()
        .resolver_reads = vec!["app|lib/ob.g.dart".into()];
    state
        .actions
        .get_mut(&c_entry.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/top.dart".into()];
    state.resolver_dep_graph = BTreeMap::from([(
        "app|lib/top.dart".into(),
        vec!["app|lib/other.g.dart".into()],
    )]);

    let mut evidence = empty_evidence();
    defer(
        &mut evidence,
        &c_direct,
        vec![obligation(&obligated_p, "app|lib/ob.g.dart")],
    );
    defer(
        &mut evidence,
        &c_entry,
        vec![obligation(&obligated_p, "app|lib/ob.g.dart")],
    );

    // 1. Only unrelated producer is dirty: no exact impact fires, graph is never built.
    let mut actual = vec![unrelated_p.clone()];
    let built = expand_dirty_dependents_attribution_graph_built(
        &mut actual,
        &specs,
        &state,
        ATTRIBUTION_BITSET_BUDGET_BYTES,
        Some(&evidence),
    );
    assert!(!built);
    let mut legacy = vec![unrelated_p.clone()];
    expand_dirty_dependents_legacy(
        &mut legacy,
        &specs,
        &state,
        &[],
        &BTreeSet::new(),
        Some(&evidence),
    );
    assert_eq!(dirty_key_set(&actual), dirty_key_set(&legacy));

    // 2. Obligated producer fires, but its output only has direct resolver_reads
    // (no parent edges or entrypoint consumers): graph is still not built.
    let mut actual = vec![obligated_p.clone()];
    let built = expand_dirty_dependents_attribution_graph_built(
        &mut actual,
        &specs,
        &state,
        ATTRIBUTION_BITSET_BUDGET_BYTES,
        Some(&evidence),
    );
    assert!(!built);
    let mut legacy = vec![obligated_p.clone()];
    expand_dirty_dependents_legacy(
        &mut legacy,
        &specs,
        &state,
        &[],
        &BTreeSet::new(),
        Some(&evidence),
    );
    assert_eq!(dirty_key_set(&actual), dirty_key_set(&legacy));
    assert_eq!(
        dirty_key_set(&actual),
        BTreeSet::from([obligated_p.action_key()])
    );

    // 3. Adding a reverse resolver edge from the obligated output triggers lazy graph construction.
    state
        .resolver_dep_graph
        .get_mut("app|lib/top.dart")
        .unwrap()
        .push("app|lib/ob.g.dart".into());
    let mut actual = vec![obligated_p.clone()];
    let built = expand_dirty_dependents_attribution_graph_built(
        &mut actual,
        &specs,
        &state,
        ATTRIBUTION_BITSET_BUDGET_BYTES,
        Some(&evidence),
    );
    assert!(built);
    let mut legacy = vec![obligated_p.clone()];
    expand_dirty_dependents_legacy(
        &mut legacy,
        &specs,
        &state,
        &[],
        &BTreeSet::new(),
        Some(&evidence),
    );
    assert_eq!(dirty_key_set(&actual), dirty_key_set(&legacy));
    assert_eq!(
        dirty_key_set(&actual),
        BTreeSet::from([obligated_p.action_key()])
    );
}

#[test]
fn obligation_attribution_direct_resolver_read_waived_and_non_waived() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    let p1 = build_spec(&prod_b, "app|lib/p1.dart", &["app|lib/p1.g.dart"]);
    let p2 = build_spec(&prod_b, "app|lib/p2.dart", &["app|lib/p2.g.dart"]);
    let c_waived = build_spec(&cons_b, "app|lib/cw.dart", &["app|lib/cw.txt"]);
    let c_unwaived = build_spec(&cons_b, "app|lib/cu.dart", &["app|lib/cu.txt"]);
    let c_plain = build_spec(&cons_b, "app|lib/cp.dart", &["app|lib/cp.txt"]);
    let specs = vec![
        p1.clone(),
        p2.clone(),
        c_waived.clone(),
        c_unwaived.clone(),
        c_plain.clone(),
    ];

    let mut state = GraphState::default();
    for spec in &specs {
        state.actions.insert(spec.action_key(), action_state(spec));
    }
    state
        .actions
        .get_mut(&c_waived.action_key())
        .unwrap()
        .resolver_reads = vec!["app|lib/p1.g.dart".into()];
    state
        .actions
        .get_mut(&c_unwaived.action_key())
        .unwrap()
        .resolver_reads = vec!["app|lib/p2.g.dart".into()];
    state
        .actions
        .get_mut(&c_plain.action_key())
        .unwrap()
        .resolver_reads = vec!["app|lib/p1.g.dart".into()];

    let mut evidence = empty_evidence();
    // Both p1 and p2 are exact obligation seeds.
    defer(
        &mut evidence,
        &c_waived,
        vec![
            obligation(&p1, "app|lib/p1.g.dart"),
            obligation(&p2, "app|lib/p2.g.dart"),
        ],
    );
    defer(
        &mut evidence,
        &c_unwaived,
        vec![obligation(&p1, "app|lib/p1.g.dart")],
    );

    let (actual, legacy) = expand_sets(
        &[p1.clone(), p2.clone()],
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            p1.action_key(),
            p2.action_key(),
            c_unwaived.action_key(),
            c_plain.action_key(),
        ])
    );
}

#[test]
fn obligation_attribution_reads_glob_primary_never_waived_on_exact_impact() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    let prod = build_spec(&prod_b, "app|lib/p.dart", &["app|lib/p.g.dart"]);
    let c_reads = build_spec(&cons_b, "app|lib/cr.dart", &["app|lib/cr.txt"]);
    let c_glob = build_spec(&cons_b, "app|lib/cg.dart", &["app|lib/cg.txt"]);
    let c_primary = build_spec(&cons_b, "app|lib/p.g.dart", &["app|lib/cp.txt"]);
    let c_clean = build_spec(&cons_b, "app|lib/cc.dart", &["app|lib/cc.txt"]);
    let specs = vec![
        prod.clone(),
        c_reads.clone(),
        c_glob.clone(),
        c_primary.clone(),
        c_clean.clone(),
    ];

    let mut state = GraphState::default();
    for spec in &specs {
        state.actions.insert(spec.action_key(), action_state(spec));
    }
    state.actions.get_mut(&c_reads.action_key()).unwrap().reads = vec!["app|lib/p.g.dart".into()];
    state
        .actions
        .get_mut(&c_glob.action_key())
        .unwrap()
        .glob_reads = vec![GlobRead {
        package: "app".into(),
        pattern: "lib/*.g.dart".into(),
    }];
    state
        .actions
        .get_mut(&c_clean.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/p.g.dart".into()];

    let mut evidence = empty_evidence();
    for consumer in [&c_reads, &c_glob, &c_primary, &c_clean] {
        defer(
            &mut evidence,
            consumer,
            vec![obligation(&prod, "app|lib/p.g.dart")],
        );
    }

    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&prod),
        &specs,
        &state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            prod.action_key(),
            c_reads.action_key(),
            c_glob.action_key(),
            c_primary.action_key(),
        ])
    );
}

#[test]
fn obligation_attribution_removed_planned_shared_and_source_change_cases() {
    // 1. Removed output respects visibility and never waives deferred consumers.
    let prod_b = configured_builder("prod", "app:root", 0, 2);
    let early_b = configured_builder("early", "app:root", 0, 1);
    let later_b = configured_builder("later", "app:root", 0, 3);
    let mut post_b = configured_builder("post", "app:root", 0, 1);
    Arc::make_mut(&mut post_b.definition).kind = BuilderKind::PostProcess;

    let prod = build_spec(&prod_b, "app|lib/p.dart", &["app|lib/p.g.dart"]);
    let early = build_spec(&early_b, "app|lib/e.dart", &["app|lib/e.txt"]);
    let later = build_spec(&later_b, "app|lib/l.dart", &["app|lib/l.txt"]);
    let post = build_spec(&post_b, "app|lib/pp.dart", &["app|lib/pp.txt"]);
    let specs = vec![prod.clone(), early.clone(), later.clone(), post.clone()];
    let mut state = GraphState::default();
    for spec in &specs {
        let mut record = action_state(spec);
        if spec.action_key() != prod.action_key() {
            record.resolver_entrypoints = vec!["app|lib/p.g.dart".into()];
        }
        state.actions.insert(spec.action_key(), record);
    }
    let mut evidence = empty_evidence();
    for consumer in [&early, &later, &post] {
        defer(
            &mut evidence,
            consumer,
            vec![obligation(&prod, "app|lib/p.g.dart")],
        );
    }
    let removed_normal = [("app|lib/p.g.dart".to_owned(), 2, BuilderKind::Normal)];
    let (actual, legacy) = expand_sets(&[], &specs, &state, &removed_normal, Some(&evidence));
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([later.action_key(), post.action_key()])
    );
    let removed_post = [("app|lib/p.g.dart".to_owned(), 2, BuilderKind::PostProcess)];
    let (actual, legacy) = expand_sets(&[], &specs, &state, &removed_post, Some(&evidence));
    assert_eq!(actual, legacy);
    assert_eq!(actual, BTreeSet::from([post.action_key()]));

    // 2. Ungenerated / planned outputs (not_triggered with empty recorded outputs).
    let mut planned_state = state.clone();
    let prod_record = planned_state.actions.get_mut(&prod.action_key()).unwrap();
    prod_record.status = "not_triggered".into();
    prod_record.outputs.clear();
    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&prod),
        &specs,
        &planned_state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(actual, BTreeSet::from([prod.action_key()]));

    // Adding an unwaived second planned output on the ungenerated producer dirties consumers.
    let prod_two = build_spec(
        &prod_b,
        "app|lib/p.dart",
        &["app|lib/p.g.dart", "app|lib/p_extra.g.dart"],
    );
    let mut specs_two = specs.clone();
    specs_two[0] = prod_two.clone();
    planned_state.resolver_dep_graph.insert(
        "app|lib/p.g.dart".into(),
        vec!["app|lib/p_extra.g.dart".into()],
    );
    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&prod_two),
        &specs_two,
        &planned_state,
        &[],
        Some(&evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            prod_two.action_key(),
            early.action_key(),
            later.action_key(),
            post.action_key(),
        ])
    );

    // 3. Shared-part (adds_to_library) producer impacts are After(phase) / resolver_only,
    // so they are ordinary impacts and never waive a deferred consumer.
    let mut shared_b = configured_builder("shared", "app:root", 0, 1);
    Arc::make_mut(&mut shared_b.definition).adds_to_library = true;
    let shared_prod = build_spec(&shared_b, "app|lib/model.dart", &[]);
    let shared_part = super::super::shared_parts::part_id("app|lib/model.dart").unwrap();
    let shared_cons_b = configured_builder("cons", "app:root", 0, 3);
    let c_part = build_spec(&shared_cons_b, "app|lib/cp.dart", &["app|lib/cp.txt"]);
    let c_input = build_spec(&shared_cons_b, "app|lib/ci.dart", &["app|lib/ci.txt"]);
    let shared_specs = vec![shared_prod.clone(), c_part.clone(), c_input.clone()];
    let mut shared_state = GraphState::default();
    for spec in &shared_specs {
        shared_state
            .actions
            .insert(spec.action_key(), action_state(spec));
    }
    shared_state
        .actions
        .get_mut(&c_part.action_key())
        .unwrap()
        .resolver_entrypoints = vec![shared_part.clone()];
    shared_state
        .actions
        .get_mut(&c_input.action_key())
        .unwrap()
        .resolver_entrypoints = vec!["app|lib/model.dart".into()];
    let mut shared_evidence = empty_evidence();
    defer(
        &mut shared_evidence,
        &c_part,
        vec![obligation(&shared_prod, &shared_part)],
    );
    defer(
        &mut shared_evidence,
        &c_input,
        vec![obligation(&shared_prod, "app|lib/model.dart")],
    );
    let (actual, legacy) = expand_sets(
        std::slice::from_ref(&shared_prod),
        &shared_specs,
        &shared_state,
        &[],
        Some(&shared_evidence),
    );
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            shared_prod.action_key(),
            c_part.action_key(),
            c_input.action_key(),
        ])
    );

    // 4. API-change-shaped changed_sources fallback with deferred evidence:
    // api_cutoff consumer waived by evidence stays clean on api_keyed source change,
    // while non-api_cutoff consumer becomes dirty; matches legacy exactly.
    let mut cutoff_cons = build_spec(&later_b, "app|lib/cutoff_c.dart", &["app|lib/cutoff_c.txt"]);
    Arc::get_mut(&mut Arc::get_mut(&mut cutoff_cons).unwrap().instance)
        .unwrap()
        .api_cutoff = true;
    let plain_cons = build_spec(&later_b, "app|lib/plain_c.dart", &["app|lib/plain_c.txt"]);
    let src_specs = vec![prod.clone(), cutoff_cons.clone(), plain_cons.clone()];
    let mut src_state = GraphState::default();
    for spec in &src_specs {
        let mut record = action_state(spec);
        if spec.action_key() != prod.action_key() {
            record.resolver_entrypoints = vec!["app|lib/changed_api.dart".into()];
        }
        src_state.actions.insert(spec.action_key(), record);
    }
    let mut src_evidence = empty_evidence();
    defer(
        &mut src_evidence,
        &cutoff_cons,
        vec![obligation(&prod, "app|lib/p.g.dart")],
    );
    defer(
        &mut src_evidence,
        &plain_cons,
        vec![obligation(&prod, "app|lib/p.g.dart")],
    );
    let changed = BTreeSet::from(["app|lib/changed_api.dart".to_owned()]);
    let mut actual_src = Vec::new();
    expand_dirty_dependents_with_source_changes(
        &mut actual_src,
        &src_specs,
        &src_state,
        &[],
        &changed,
        Some(&src_evidence),
    );
    let mut legacy_src = Vec::new();
    expand_dirty_dependents_legacy(
        &mut legacy_src,
        &src_specs,
        &src_state,
        &[],
        &changed,
        Some(&src_evidence),
    );
    assert_eq!(dirty_key_set(&actual_src), dirty_key_set(&legacy_src));
    assert_eq!(
        dirty_key_set(&actual_src),
        BTreeSet::from([plain_cons.action_key()])
    );
}

#[test]
fn obligation_attribution_multi_word_bitset_across_64_bit_boundary() {
    let prod_b = configured_builder("prod", "app:root", 0, 0);
    let cons_b = configured_builder("cons", "app:root", 0, 2);
    let seed_count = 75usize;
    let mut specs = Vec::with_capacity(seed_count + 3);
    let mut state = GraphState::default();
    let mut all_obligations = Vec::with_capacity(seed_count);
    let mut entry_deps = Vec::with_capacity(seed_count);

    for i in 0..seed_count {
        let input = format!("app|lib/p{i}.dart");
        let output = format!("app|lib/p{i}.g.dart");
        let spec = build_spec(&prod_b, &input, &[&output]);
        state.actions.insert(spec.action_key(), action_state(&spec));
        all_obligations.push(obligation(&spec, &output));
        entry_deps.push(output);
        specs.push(spec);
    }

    let c_all = build_spec(&cons_b, "app|lib/c_all.dart", &["app|lib/c_all.txt"]);
    let c_miss_low = build_spec(&cons_b, "app|lib/c_low.dart", &["app|lib/c_low.txt"]);
    let c_miss_high = build_spec(&cons_b, "app|lib/c_high.dart", &["app|lib/c_high.txt"]);
    for consumer in [&c_all, &c_miss_low, &c_miss_high] {
        let mut record = action_state(consumer);
        record.resolver_entrypoints = vec!["app|lib/hub.dart".into()];
        state.actions.insert(consumer.action_key(), record);
        specs.push(consumer.clone());
    }
    state
        .resolver_dep_graph
        .insert("app|lib/hub.dart".into(), entry_deps);

    let mut evidence = empty_evidence();
    defer(&mut evidence, &c_all, all_obligations.clone());
    let mut miss_low = all_obligations.clone();
    miss_low.remove(0);
    defer(&mut evidence, &c_miss_low, miss_low);
    let mut miss_high = all_obligations;
    miss_high.remove(70);
    defer(&mut evidence, &c_miss_high, miss_high);

    // Fire seed 0 (word 0) and seed 70 (word 1): c_all stays clean; both others become dirty.
    let initial = vec![specs[0].clone(), specs[70].clone()];
    let (actual, legacy) = expand_sets(&initial, &specs, &state, &[], Some(&evidence));
    assert_eq!(actual, legacy);
    assert_eq!(
        actual,
        BTreeSet::from([
            specs[0].action_key(),
            specs[70].action_key(),
            c_miss_low.action_key(),
            c_miss_high.action_key(),
        ])
    );
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.gen_range(den) < num
    }
}

#[test]
fn obligation_attribution_randomized_set_equivalence_against_legacy() {
    let mut rng = SplitMix64(0x5eed_cafe_1234_5678);
    let statuses = [
        "success",
        "success",
        "success",
        "not_triggered",
        "skipped_missing_input",
        "undemanded",
    ];

    for case_idx in 0..200 {
        let action_count = 6 + rng.gen_range(12);
        let extra_asset_count = 3 + rng.gen_range(6);
        let mut all_assets: Vec<String> = (0..extra_asset_count)
            .map(|i| format!("app|lib/src_{i}.dart"))
            .collect();

        let mut specs = Vec::with_capacity(action_count);
        for i in 0..action_count {
            let phase = rng.gen_range(4) as u32;
            let mut builder = configured_builder(&format!("b{i}"), "app:root", 0, phase);
            if rng.chance(1, 6) {
                Arc::make_mut(&mut builder.definition).kind = BuilderKind::PostProcess;
            } else if rng.chance(1, 6) {
                Arc::make_mut(&mut builder.definition).adds_to_library = true;
            }
            if rng.chance(1, 8) {
                Arc::make_mut(&mut builder.definition).is_optional = true;
            }

            let input = if !all_assets.is_empty() && rng.chance(1, 3) {
                all_assets[rng.gen_range(all_assets.len())].clone()
            } else {
                let asset = format!("app|lib/in_{i}.dart");
                all_assets.push(asset.clone());
                asset
            };
            let output_count = 1 + rng.gen_range(3);
            let mut outputs = Vec::with_capacity(output_count);
            for j in 0..output_count {
                let out = if j > 0 && !all_assets.is_empty() && rng.chance(1, 6) {
                    all_assets[rng.gen_range(all_assets.len())].clone()
                } else {
                    let asset = format!("app|lib/out_{i}_{j}.g.dart");
                    all_assets.push(asset.clone());
                    asset
                };
                if !outputs.contains(&out) {
                    outputs.push(out);
                }
            }
            let out_refs: Vec<&str> = outputs.iter().map(String::as_str).collect();
            let mut spec = build_spec(&builder, &input, &out_refs);
            if rng.chance(1, 2) {
                Arc::get_mut(&mut Arc::get_mut(&mut spec).unwrap().instance)
                    .unwrap()
                    .api_cutoff = true;
            }
            specs.push(spec);
        }

        // Also include shared-part derived asset names in the asset pool so
        // resolver edges can target them.
        for spec in &specs {
            if spec.instance.builder.adds_to_library
                && let Some(part) = super::super::shared_parts::part_id(&spec.input)
                && !all_assets.contains(&part)
            {
                all_assets.push(part);
            }
        }

        let mut state = GraphState::default();
        for spec in &specs {
            if rng.chance(1, 10) {
                // Leave action unrecorded in state.actions.
                continue;
            }
            let status = statuses[rng.gen_range(statuses.len())];
            let recorded_outputs = if (status == "success" && rng.chance(1, 4))
                || matches!(status, "not_triggered" | "skipped_missing_input")
            {
                Vec::new()
            } else {
                spec.outputs.clone()
            };
            let mut reads = Vec::new();
            let mut resolver_reads = Vec::new();
            let mut resolver_entrypoints = Vec::new();
            let mut glob_reads = Vec::new();
            for _ in 0..rng.gen_range(3) {
                if rng.chance(1, 3) {
                    reads.push(all_assets[rng.gen_range(all_assets.len())].clone());
                }
            }
            for _ in 0..rng.gen_range(3) {
                if rng.chance(1, 2) {
                    resolver_reads.push(all_assets[rng.gen_range(all_assets.len())].clone());
                }
            }
            for _ in 0..rng.gen_range(3) {
                resolver_entrypoints.push(all_assets[rng.gen_range(all_assets.len())].clone());
            }
            if rng.chance(1, 5) {
                glob_reads.push(GlobRead {
                    package: "app".into(),
                    pattern: "lib/out_*.g.dart".into(),
                });
            }
            state.actions.insert(
                spec.action_key(),
                ActionState {
                    builder: spec.instance.builder.id.clone(),
                    input: spec.input.clone(),
                    outputs: recorded_outputs,
                    reads,
                    resolver_reads,
                    resolver_entrypoints,
                    glob_reads,
                    status: status.to_owned(),
                    ..ActionState::default()
                },
            );
        }

        // Build resolver_dep_graph with arbitrary edges (including diamonds and cycles).
        for asset in &all_assets {
            let deg = rng.gen_range(4);
            if deg == 0 {
                continue;
            }
            let mut deps = Vec::with_capacity(deg);
            for _ in 0..deg {
                deps.push(all_assets[rng.gen_range(all_assets.len())].clone());
            }
            state.resolver_dep_graph.insert(asset.clone(), deps);
        }

        // Candidate (producer, asset) pairs for obligations.
        let mut candidate_pairs: Vec<(BuildSpec, String)> = Vec::new();
        for spec in &specs {
            for out in &spec.outputs {
                candidate_pairs.push((spec.clone(), out.clone()));
            }
            if spec.instance.builder.adds_to_library {
                candidate_pairs.push((spec.clone(), spec.input.clone()));
                if let Some(part) = super::super::shared_parts::part_id(&spec.input) {
                    candidate_pairs.push((spec.clone(), part));
                }
            }
        }

        let mut evidence = empty_evidence();
        for spec in &specs {
            if rng.chance(2, 5) {
                let ob_count = rng.gen_range(6);
                let mut obs = Vec::with_capacity(ob_count);
                for _ in 0..ob_count {
                    let (prod, asset) = &candidate_pairs[rng.gen_range(candidate_pairs.len())];
                    obs.push(obligation(prod, asset));
                }
                defer(&mut evidence, spec, obs);
            }
        }

        let mut removed = Vec::new();
        for _ in 0..rng.gen_range(3) {
            let asset = all_assets[rng.gen_range(all_assets.len())].clone();
            let phase = rng.gen_range(4) as u32;
            let kind = if rng.chance(1, 3) {
                BuilderKind::PostProcess
            } else {
                BuilderKind::Normal
            };
            removed.push((asset, phase, kind));
        }

        let initial_count = 1 + rng.gen_range(4);
        let mut initial_dirty = Vec::with_capacity(initial_count);
        let mut seen_initial = BTreeSet::new();
        for _ in 0..initial_count {
            let spec = &specs[rng.gen_range(specs.len())];
            if seen_initial.insert(spec.action_key()) {
                initial_dirty.push(spec.clone());
            }
        }

        let (actual, legacy) =
            expand_sets(&initial_dirty, &specs, &state, &removed, Some(&evidence));
        assert_eq!(
            actual, legacy,
            "dirty set mismatch on randomized case {case_idx}"
        );
    }
}
