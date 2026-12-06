// API-cutoff evidence lifecycle (ADRs 0056, 0061): persisted
// fingerprint records and dirty classification over a three-unit
// chain, across body-only and API edits, deletions, restorations,
// stale bindings, unlearned fingerprints, and partial worker
// answers.
//
// Model scope exclusions: generated-part conditional deferral,
// was_filtered stability blocking, dependency-edge changes (worker
// answers always report the recorded edges), import cycles, and
// Dart Analyzer fingerprint extraction itself. Those stay covered
// by cutoff/tests.rs and the --full matrix of the real-worker
// correctness script.
module api_cutoff {
  // Graph topology: main -> dep -> leaf
  // Actions:
  //   summary: api_cutoff=true, resolver-only (entrypoints=[main])
  //   ast:     api_cutoff=true, resolver_content_reads=[dep] (always downgraded)
  //   direct:  api_cutoff=true, direct reads=[dep], entrypoints=[main]
  pure val UNITS: Set[str] = Set("main", "dep", "leaf")
  pure val EDITABLE: Set[str] = Set("dep", "leaf")

  var disk_exists: str -> bool
  var disk_content: str -> int
  var disk_api: str -> int

  var committed_exists: str -> bool
  var committed_content: str -> int
  var committed_api: str -> int

  // Recorded GraphState.asset_fingerprints: 0 means absent/unlearned.
  var fp_bound_digest: str -> int
  var fp_api: str -> int

  // Outcome of the most recent build (for safety invariants and Rust state check).
  var last_waived: Set[str]
  var last_api_or_exist_changed: bool
  var last_dep_changed: bool
  var last_changed_missing_baseline: bool

  pure def has_valid_baseline(
    u: str,
    bound: str -> int,
    recorded_api: str -> int,
    comm_content: str -> int,
    comm_exists: str -> bool
  ): bool =
    comm_exists.get(u) and bound.get(u) == comm_content.get(u) and recorded_api.get(u) > 0

  action init = all {
    disk_exists' = Map("main" -> true, "dep" -> true, "leaf" -> true),
    disk_content' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1),
    disk_api' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1),
    committed_exists' = Map("main" -> true, "dep" -> true, "leaf" -> true),
    committed_content' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1),
    committed_api' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1),
    fp_bound_digest' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1),
    fp_api' = Map("main" -> 1, "dep" -> 1, "leaf" -> 1),
    last_waived' = Set(),
    last_api_or_exist_changed' = false,
    last_dep_changed' = false,
    last_changed_missing_baseline' = false,
  }

  // Body-only edit: content digest advances, API signature stays unchanged.
  action edit_body_only = {
    nondet u = EDITABLE.oneOf()
    all {
      disk_exists.get(u),
      disk_content.get(u) < 5,
      disk_exists' = disk_exists,
      disk_content' = disk_content.set(u, disk_content.get(u) + 1),
      disk_api' = disk_api,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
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
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
    }
  }

  // Delete an existing editable unit.
  action delete_unit = {
    nondet u = EDITABLE.oneOf()
    all {
      disk_exists.get(u),
      disk_exists' = disk_exists.set(u, false),
      disk_content' = disk_content,
      disk_api' = disk_api,
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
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
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      fp_bound_digest' = fp_bound_digest,
      fp_api' = fp_api,
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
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
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      fp_bound_digest' = fp_bound_digest.set(u, 99),
      fp_api' = fp_api.set(u, committed_api.get(u)),
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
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
      committed_exists' = committed_exists,
      committed_content' = committed_content,
      committed_api' = committed_api,
      fp_bound_digest' = fp_bound_digest.set(u, 0),
      fp_api' = fp_api.set(u, 0),
      last_waived' = last_waived,
      last_api_or_exist_changed' = last_api_or_exist_changed,
      last_dep_changed' = last_dep_changed,
      last_changed_missing_baseline' = last_changed_missing_baseline,
    }
  }

  // Run cutoff::assess + cutoff::evaluate and commit the resulting snapshot + learned records.
  action run_cutoff_build = {
    // The worker answers per queried unit: `answered` is the set of
    // units it responded for at all, and `fp_failed` the subset whose
    // answer carried no fingerprint (extraction failure). A unit that
    // is not answered, or answered without a fingerprint, blocks
    // waiving; a fingerprint-less answer still replaces the learned
    // record with an absent one in evaluate.
    nondet answered = UNITS.powerset().oneOf()
    nondet fp_failed = UNITS.powerset().oneOf()
    val changed = UNITS.filter(u =>
      disk_exists.get(u) != committed_exists.get(u)
      or (disk_exists.get(u) and disk_content.get(u) != committed_content.get(u))
    )
    val any_existence_change = changed.exists(u =>
      not(disk_exists.get(u)) or not(committed_exists.get(u))
    )
    val any_missing_unit = UNITS.exists(u => not(disk_exists.get(u)) or not(committed_exists.get(u)))
    val api_or_exist_changed = UNITS.exists(u =>
      disk_exists.get(u) != committed_exists.get(u)
      or (disk_exists.get(u) and disk_api.get(u) != committed_api.get(u))
    )
    val assess_runs = changed != Set() and not(any_existence_change)
    val changed_all_have_baseline = changed.forall(u =>
      has_valid_baseline(u, fp_bound_digest, fp_api, committed_content, committed_exists)
    )
    // The fold compares every unit in the candidates' closure (here:
    // all units). A unit without a bound baseline fingerprint makes the
    // old fold unprovable, so it blocks waiving whether it changed or
    // not.
    val all_units_have_baseline = UNITS.forall(u =>
      has_valid_baseline(u, fp_bound_digest, fp_api, committed_content, committed_exists)
    )
    val query = changed.filter(u => disk_exists.get(u))
    val all_answered = query.exclude(answered) == Set() and query.intersect(fp_failed) == Set()
    val can_waive_summary =
      assess_runs
      and not(any_missing_unit)
      and all_answered
      and all_units_have_baseline
      and not(api_or_exist_changed)
    val can_waive_direct = can_waive_summary and not(changed.contains("dep"))
    val changed_missing_baseline = (changed != Set()) and not(all_units_have_baseline)
    val waived =
      if (can_waive_direct) Set("summary", "direct")
      else if (can_waive_summary) Set("summary")
      else Set()
    // Record lifecycle at the build boundary. Preflight evaluate
    // learns fingerprints for exactly the queried units the worker
    // answered; an answer without a fingerprint clears the record.
    // When the summary action is not waived it runs, and the
    // fingerprints the workers report during that execution refresh
    // the changed units they re-resolve (unchanged units produce no
    // report and do not need one: the cleanup below keeps their
    // records). A unit whose extraction failed is never relearned by
    // either path in this build. Any other record survives only when
    // the unit's snapshot entry is unchanged; a changed or vanished
    // unit that was not relearned drops its record
    // (FingerprintTracker::end_build).
    val summary_runs = changed != Set() and not(waived.contains("summary"))
    val relearned = UNITS.filter(u =>
      disk_exists.get(u)
      and not(fp_failed.contains(u))
      and ((assess_runs and query.contains(u) and answered.contains(u))
        or (summary_runs and changed.contains(u)))
    )
    val snapshot_unchanged = UNITS.mapBy(u =>
      disk_exists.get(u) == committed_exists.get(u)
      and (not(disk_exists.get(u)) or disk_content.get(u) == committed_content.get(u))
    )
    val next_bound = UNITS.mapBy(u =>
      if (relearned.contains(u))
        disk_content.get(u)
      else if (snapshot_unchanged.get(u))
        fp_bound_digest.get(u)
      else
        0
    )
    val next_fp_api = UNITS.mapBy(u =>
      if (relearned.contains(u))
        disk_api.get(u)
      else if (snapshot_unchanged.get(u))
        fp_api.get(u)
      else
        0
    )
    all {
      disk_exists' = disk_exists,
      disk_content' = disk_content,
      disk_api' = disk_api,
      committed_exists' = disk_exists,
      committed_content' = UNITS.mapBy(u =>
        if (disk_exists.get(u)) disk_content.get(u) else 0
      ),
      committed_api' = disk_api,
      fp_bound_digest' = next_bound,
      fp_api' = next_fp_api,
      last_waived' = waived,
      last_api_or_exist_changed' = api_or_exist_changed,
      last_dep_changed' = changed.contains("dep"),
      last_changed_missing_baseline' = changed_missing_baseline,
    }
  }

  action step = any {
    edit_body_only,
    edit_api,
    delete_unit,
    restore_unit,
    inject_stale_fingerprint,
    forget_fingerprint,
    run_cutoff_build,
  }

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

  // 4. Stale/missing baseline soundness: unverified changed baselines never waive.
  val inv_stale_baseline_never_waives =
    last_changed_missing_baseline implies (last_waived == Set())

  val inv_all = all {
    inv_no_false_waive,
    inv_ast_never_waived,
    inv_direct_not_waived_on_dep_change,
    inv_stale_baseline_never_waives,
  }
}
