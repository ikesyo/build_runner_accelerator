// API-cutoff evidence lifecycle (ADRs 0056, 0061): persisted
// fingerprint records, dirty classification, conditional generated
// asset deferral/settlement, and external-unit constant folding
// across body-only and API edits, deletions, restorations, stale
// bindings, unlearned fingerprints, config changes, and partial
// worker answers.
//
// Model scope exclusions: shared-library contributions and directive
// replays, was_filtered stability blocking, directive edits
// (the gen -> peer edge may be missing from the record), import and
// producer consumption cycles, missing-output settlement outcomes
// (settlement assumes the producer staged an output), orphaned
// generated-output removal when a producer input is deleted, and Dart
// Analyzer fingerprint extraction itself. Those stay covered by
// cutoff/tests.rs and the real-worker correctness script.
module api_cutoff {
  // Graph topology: main -> dep -> {leaf, gen, ext}
  //   peer: phase 0 producer on leaf, always rewrites identical bytes
  //   gen -> peer: phase 1 producer on leaf, initially missing this edge
  //   ext: pub-cache external unit (outside snapshot, constant-folded under config_ver)
  //   same: resolver-only consumer in the gen producer slot (phase 1)
  // Later consumers (phase 2):
  //   summary: api_cutoff=true, resolver-only (entrypoints=[main, peer])
  //   ast:     api_cutoff=true, resolver_content_reads=[dep] (always downgraded)
  //   direct:  api_cutoff=true, direct reads=[dep], entrypoints=[main]
  pure val SOURCES: Set[str] = Set("main", "dep", "leaf")
  pure val UNITS: Set[str] = Set("main", "dep", "leaf", "gen", "peer")
  pure val EDITABLE: Set[str] = Set("dep", "leaf")

  var disk_exists: str -> bool
  var disk_content: str -> int
  var disk_api: str -> int
  var ext_api: int
  var config_ver: int

  var committed_exists: str -> bool
  var committed_content: str -> int
  var committed_api: str -> int
  var committed_ext_api: int
  var committed_config_ver: int

  // Recorded GraphState.asset_fingerprints: 0 means absent/unlearned.
  var fp_bound_digest: str -> int
  var fp_api: str -> int
  var gen_edges_recorded: bool

  // Outcome of the most recent build (for safety invariants and Rust state check).
  var last_waived: Set[str]
  var last_api_or_exist_changed: bool
  var last_dep_changed: bool
  var last_changed_missing_baseline: bool
  var last_gen_bytes_changed: bool
  var last_gen_api_changed: bool
  var last_ext_api_changed: bool

  pure def has_valid_baseline(
    u: str,
    bound: str -> int,
    recorded_api: str -> int,
    comm_content: str -> int,
    comm_exists: str -> bool
  ): bool =
    comm_exists.get(u) and bound.get(u) == comm_content.get(u) and recorded_api.get(u) > 0

  action init = all {
    disk_exists' = Map("main" -> true, "dep" -> true, "leaf" -> true, "gen" -> true, "peer" -> true),
    disk_content' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1, "gen" -> 1, "peer" -> 1),
    disk_api' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1, "gen" -> 1, "peer" -> 1),
    ext_api' = 1,
    config_ver' = 1,
    committed_exists' = Map("main" -> true, "dep" -> true, "leaf" -> true, "gen" -> true, "peer" -> true),
    committed_content' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1, "gen" -> 1, "peer" -> 1),
    committed_api' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1, "gen" -> 1, "peer" -> 1),
    committed_ext_api' = 1,
    committed_config_ver' = 1,
    fp_bound_digest' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1, "gen" -> 0, "peer" -> 0),
    fp_api' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1, "gen" -> 0, "peer" -> 0),
    gen_edges_recorded' = false,
    last_waived' = Set(),
    last_api_or_exist_changed' = false,
    last_dep_changed' = false,
    last_changed_missing_baseline' = false,
    last_gen_bytes_changed' = false,
    last_gen_api_changed' = false,
    last_ext_api_changed' = false,
  }

  // Body-only edit: content digest advances, API signature stays unchanged.
  action edit_body_only(units: Set[str]): bool = {
    nondet u = units.oneOf()
    all {
      disk_exists.get(u),
      disk_content.get(u) < 5,
      disk_exists' = disk_exists,
      disk_content' = disk_content.set(u, disk_content.get(u) + 1),
      disk_api' = disk_api,
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      committed_ext_api' = committed_ext_api,
      committed_config_ver' = committed_config_ver,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      gen_edges_recorded' = gen_edges_recorded,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
      last_gen_bytes_changed' = last_gen_bytes_changed,
      last_gen_api_changed' = last_gen_api_changed,
      last_ext_api_changed' = last_ext_api_changed,
    }
  }

  // API edit: both content digest and API signature advance.
  action edit_api = {
    nondet u = EDITABLE.oneOf()
    all {
      disk_exists.get(u),
      disk_content.get(u) < 5,
      disk_api.get(u) < 5,
      disk_exists' = disk_exists,
      disk_content' = disk_content.set(u, disk_content.get(u) + 1),
      disk_api' = disk_api.set(u, disk_api.get(u) + 1),
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      committed_ext_api' = committed_ext_api,
      committed_config_ver' = committed_config_ver,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      gen_edges_recorded' = gen_edges_recorded,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
      last_gen_bytes_changed' = last_gen_bytes_changed,
      last_gen_api_changed' = last_gen_api_changed,
      last_ext_api_changed' = last_ext_api_changed,
    }
  }

  // External package API edit: accompanies a package_config/config_digest change.
  action edit_ext_api = all {
    ext_api < 5,
    disk_exists' = disk_exists,
    disk_content' = disk_content,
    disk_api' = disk_api,
    ext_api' = ext_api + 1,
    config_ver' = config_ver + 1,
    committed_exists' = committed_exists,
    committed_content' = committed_content,
    committed_api' = committed_api,
    committed_ext_api' = committed_ext_api,
    committed_config_ver' = committed_config_ver,
    fp_bound_digest' = fp_bound_digest,
    fp_api' = fp_api,
    gen_edges_recorded' = gen_edges_recorded,
    last_waived' = last_waived,
    last_api_or_exist_changed' = last_api_or_exist_changed,
    last_dep_changed' = last_dep_changed,
    last_changed_missing_baseline' = last_changed_missing_baseline,
    last_gen_bytes_changed' = last_gen_bytes_changed,
    last_gen_api_changed' = last_gen_api_changed,
    last_ext_api_changed' = last_ext_api_changed,
  }

  // Delete an existing editable unit.
  action delete_unit = {
    nondet u = EDITABLE.oneOf()
    all {
      disk_exists.get(u),
      disk_exists' = disk_exists.set(u, false),
      disk_content' = disk_content,
      disk_api' = disk_api,
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      committed_ext_api' = committed_ext_api,
      committed_config_ver' = committed_config_ver,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      gen_edges_recorded' = gen_edges_recorded,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
      last_gen_bytes_changed' = last_gen_bytes_changed,
      last_gen_api_changed' = last_gen_api_changed,
      last_ext_api_changed' = last_ext_api_changed,
    }
  }

  // Restore a deleted unit (existence-changed / appeared path).
  action restore_unit = {
    nondet u = EDITABLE.oneOf()
    all {
      not(disk_exists.get(u)),
      disk_exists' = disk_exists.set(u, true),
      disk_content' = disk_content,
      disk_api' = disk_api,
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      committed_ext_api' = committed_ext_api,
      committed_config_ver' = committed_config_ver,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      gen_edges_recorded' = gen_edges_recorded,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
      last_gen_bytes_changed' = last_gen_bytes_changed,
      last_gen_api_changed' = last_gen_api_changed,
      last_ext_api_changed' = last_ext_api_changed,
    }
  }

  // Simulate a stale fingerprint left in GraphState (e.g. mid-watch edit learned
  // a digest newer than the committed snapshot). bound_fingerprints must ignore it.
  action inject_stale_fingerprint = {
    nondet u = UNITS.oneOf()
    all {
      committed_exists.get(u),
      fp_bound_digest.get(u) != 99,
      disk_exists' = disk_exists,
      disk_content' = disk_content,
      disk_api' = disk_api,
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      committed_ext_api' = committed_ext_api,
      committed_config_ver' = committed_config_ver,
      fp_bound_digest' = fp_bound_digest.set(u, 99),
      fp_api' = fp_api.set(u, committed_api.get(u)),
      gen_edges_recorded' = gen_edges_recorded,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
      last_gen_bytes_changed' = last_gen_bytes_changed,
      last_gen_api_changed' = last_gen_api_changed,
      last_ext_api_changed' = last_ext_api_changed,
    }
  }

  // Drop a persisted fingerprint record (unlearned baseline).
  action forget_fingerprint = {
    nondet u = UNITS.oneOf()
    all {
      fp_bound_digest.get(u) != 0,
      disk_exists' = disk_exists,
      disk_content' = disk_content,
      disk_api' = disk_api,
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      committed_ext_api' = committed_ext_api,
      committed_config_ver' = committed_config_ver,
      fp_bound_digest' = fp_bound_digest.set(u, 0),
      fp_api' = fp_api.set(u, 0),
      gen_edges_recorded' = gen_edges_recorded,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
      last_gen_bytes_changed' = last_gen_bytes_changed,
      last_gen_api_changed' = last_gen_api_changed,
      last_ext_api_changed' = last_ext_api_changed,
    }
  }

  // Run cutoff::assess + cutoff::evaluate, execute producer/settlement, and commit.
  action run_cutoff_build(answers: Set[Set[str]], failures: Set[Set[str]], changes: Set[bool]): bool = {
    nondet answered = answers.oneOf()
    nondet fp_failed = failures.oneOf()
    nondet prod_bytes_changed = changes.oneOf()
    nondet prod_api_changed = Set(false, true).oneOf()

    val config_changed = config_ver != committed_config_ver
    val ext_api_changed = ext_api != committed_ext_api
    val changed = SOURCES.filter(u =>
      disk_exists.get(u) != committed_exists.get(u)
      or (disk_exists.get(u) and disk_content.get(u) != committed_content.get(u))
    )
    val any_existence_change = changed.exists(u =>
      not(disk_exists.get(u)) or not(committed_exists.get(u))
    )
    val api_or_exist_changed = SOURCES.exists(u =>
      disk_exists.get(u) != committed_exists.get(u)
      or (disk_exists.get(u) and disk_api.get(u) != committed_api.get(u))
    )
    // Cutoff runs only when the persisted graph matches config_ver,
    // a source changed without an existence change, main still reaches
    // leaf through dep (absent dep loses its outgoing edges), and the producer
    // for `gen` is planned (its input `leaf` exists).
    val assess_runs =
      not(config_changed)
      and changed != Set()
      and not(any_existence_change)
      and disk_exists.get("dep")
      and disk_exists.get("leaf")

    // Only unchanged, present sources can supply both folds from a
    // verified answer. Changed sources still need their old binding.
    val unbound_sources = SOURCES.filter(u =>
      not(has_valid_baseline(u, fp_bound_digest, fp_api, committed_content, committed_exists))
    )
    val source_baselines = unbound_sources.exclude(changed).filter(u => committed_exists.get(u))
    val existing_sources_have_baseline = unbound_sources.forall(u =>
      source_baselines.contains(u) and assess_runs and answered.contains(u) and not(fp_failed.contains(u))
    )
    // Both generated units are in the union of recorded closures.
    val generated_baselines = Set("gen", "peer").filter(u =>
      not(has_valid_baseline(u, fp_bound_digest, fp_api, committed_content, committed_exists))
    )
    val query = changed.union(source_baselines).union(generated_baselines)
    val all_answered = query.exclude(answered) == Set() and query.intersect(fp_failed) == Set()

    // Both producers run when config changed or leaf changed.
    val producer_runs = disk_exists.get("leaf") and (config_changed or changed.contains("leaf"))
    val gen_bytes_changed =
      producer_runs and prod_bytes_changed and committed_content.get("gen") < 50
    val gen_api_changed = gen_bytes_changed and prod_api_changed
    val next_gen_content =
      if (gen_bytes_changed) committed_content.get("gen") + 1
      else committed_content.get("gen")
    val next_gen_api =
      if (gen_api_changed) committed_api.get("gen") + 1
      else committed_api.get("gen")

    // A verified baseline supplies the missing gen -> peer edge in both
    // folds. Peer must have a bound fingerprint even after adoption.
    val adopt_edges = not(gen_edges_recorded) and assess_runs and generated_baselines.contains("gen")
      and answered.contains("gen") and not(fp_failed.contains("gen"))
    val eval_ok =
      assess_runs
      and (gen_edges_recorded or adopt_edges)
      and all_answered
      and existing_sources_have_baseline
      and not(api_or_exist_changed)
    // Only summary already has an independent obligation for peer on
    // first adoption. The other consumers need a recorded path before
    // assessment can cover both producers on a leaf edit.
    val uncovered_peer = adopt_edges and changed.contains("leaf")
    val can_waive_summary = eval_ok and not(gen_bytes_changed)
    val can_waive_same = can_waive_summary and not(uncovered_peer)
    val can_waive_direct = can_waive_same and not(changed.contains("dep"))
    val changed_missing_baseline = (changed != Set()) and not(existing_sources_have_baseline)
    val later_waived =
      if (can_waive_direct) Set("summary", "direct")
      else if (can_waive_summary) Set("summary")
      else Set()

    val waived = if (can_waive_same) later_waived.union(Set("same")) else later_waived

    val summary_runs =
      config_changed or (changed != Set() and not(waived.contains("summary")))
    // Abstraction: when `summary` runs, it relearns every existing
    // source unit in the closure (unless fingerprint extraction fails).
    val relearned_sources = SOURCES.filter(u =>
      disk_exists.get(u)
      and not(fp_failed.contains(u))
      and ((assess_runs and query.contains(u) and answered.contains(u))
        or summary_runs)
    )
    val generated_learned = generated_baselines.intersect(answered).exclude(fp_failed)

    val source_snapshot_unchanged = SOURCES.mapBy(u =>
      disk_exists.get(u) == committed_exists.get(u)
      and (not(disk_exists.get(u)) or disk_content.get(u) == committed_content.get(u))
    )
    val next_bound = UNITS.mapBy(u =>
      if (not(SOURCES.contains(u))) (
        if (producer_runs) 0
        else if (assess_runs and generated_learned.contains(u)) committed_content.get(u)
        else fp_bound_digest.get(u)
      ) else (
        if (relearned_sources.contains(u)) disk_content.get(u)
        else if (source_snapshot_unchanged.get(u)) fp_bound_digest.get(u)
        else 0
      )
    )
    val next_fp_api = UNITS.mapBy(u =>
      if (not(SOURCES.contains(u))) (
        if (producer_runs) 0
        else if (assess_runs and generated_learned.contains(u)) committed_api.get(u)
        else fp_api.get(u)
      ) else (
        if (relearned_sources.contains(u)) disk_api.get(u)
        else if (source_snapshot_unchanged.get(u)) fp_api.get(u)
        else 0
      )
    )
    val next_disk_content = disk_content.set("gen", next_gen_content)
    val next_disk_api = disk_api.set("gen", next_gen_api)
    all {
      disk_exists' = disk_exists,
      disk_content' = next_disk_content,
      disk_api' = next_disk_api,
      ext_api' = ext_api,
      config_ver' = config_ver,
      committed_exists' = disk_exists,
      committed_content' = UNITS.mapBy(u =>
        if (disk_exists.get(u)) next_disk_content.get(u) else 0
      ),
      committed_api' = next_disk_api,
      committed_ext_api' = ext_api,
      committed_config_ver' = config_ver,
      fp_bound_digest' = next_bound,
      fp_api' = next_fp_api,
      gen_edges_recorded' = ((gen_edges_recorded or adopt_edges) and not(gen_bytes_changed)),
      last_waived' = waived,
      last_api_or_exist_changed' = api_or_exist_changed,
      last_dep_changed' = changed.contains("dep"),
      last_changed_missing_baseline' = changed_missing_baseline,
      last_gen_bytes_changed' = gen_bytes_changed,
      last_gen_api_changed' = gen_api_changed,
      last_ext_api_changed' = ext_api_changed,
    }
  }

  action step = any {
    edit_body_only(EDITABLE),
    edit_api,
    edit_ext_api,
    delete_unit,
    restore_unit,
    inject_stale_fingerprint,
    forget_fingerprint,
    run_cutoff_build(UNITS.powerset(), UNITS.powerset(), Set(false, true)),
  }

  // Alternate a leaf body edit with a fully answered, identical rebuild.
  action adoptedPeerStep = any {
    all { disk_content == committed_content, edit_body_only(Set("leaf")) },
    all { disk_content != committed_content, run_cutoff_build(Set(UNITS), Set(Set()), Set(false)) },
  }

  run adoptedPeerTest = init
    .then(adoptedPeerStep).then(adoptedPeerStep)
    .expect(last_waived == Set("summary") and gen_edges_recorded)
    .then(adoptedPeerStep).then(adoptedPeerStep)
    .expect(last_waived == Set("same", "summary", "direct"))

  // --- Safety Invariants (ADR 0065) ---

  // 1. No false waive: any real API or existence change forbids waiving any action.
  val inv_no_false_waive =
    last_api_or_exist_changed implies (last_waived == Set())

  // 2. AST safety net: resolver_content_reads actions are never waived.
  val inv_ast_never_waived =
    not(last_waived.contains("ast"))

  // 3. Direct read soundness: changing dep forbids waiving the direct-read action.
  val inv_direct_not_waived_on_dep_change =
    last_dep_changed implies not(last_waived.contains("direct"))

  // 4. Stale/missing baseline soundness: unverified existing source baselines never waive.
  val inv_stale_baseline_never_waives =
    last_changed_missing_baseline implies (last_waived == Set())

  // 5. Conditional deferral soundness: changed generated bytes (even with unchanged API) never waive.
  val inv_gen_bytes_change_never_waives =
    last_gen_bytes_changed implies (last_waived == Set())

  // 6. Generated API soundness: changed generated API never waives.
  val inv_gen_api_change_never_waives =
    last_gen_api_changed implies (last_waived == Set())

  // 7. External API soundness: external API changes accompany config changes and never waive.
  val inv_ext_api_change_never_waives =
    last_ext_api_changed implies (last_waived == Set())

  val inv_all = all {
    last_waived.contains("same") implies last_waived.contains("summary"),
    inv_no_false_waive,
    inv_ast_never_waived,
    inv_direct_not_waived_on_dep_change,
    inv_stale_baseline_never_waives,
    inv_gen_bytes_change_never_waives,
    inv_gen_api_change_never_waives,
    inv_ext_api_change_never_waives,
  }
}
