// Commit recovery (ADR 0040) as a state machine: an interrupted
// publication, crashes at modeled steps, --only-check against a
// pending journal, and a recovery that itself crashes after the
// first restore and is completed by a second recovery.
//
// Model scope: the happy-path state space only. Outputs always
// change, the graph is always decodable, and files are mutated only
// by the commit itself; the driver performs the publication file
// operations in model order. Production's per-output ordering and
// commit boundaries, external edits, damaged backups, symlinks, the
// discard path for undecodable graphs, and crashes after later
// journal entries are covered by the Rust unit tests and the
// real-process correctness script, not by this model.
module commit_recovery {
  type FileVal = Absent | V0 | V1 | V2 | Handwritten
  type Phase = Idle | Committing | Crashed
  type CheckResult = Unchecked | Allowed | Rejected

  pure val OUTPUTS: Set[str] = Set("cache_out", "source_out")
  pure val VERSIONS: Set[FileVal] = Set(V0, V1, V2)

  var files: str -> FileVal
  var tmps: Set[str]
  var graph: FileVal
  var has_journal: bool
  var journal_files: str -> FileVal
  var journal_graph: FileVal
  var phase: Phase
  var target_ver: FileVal
  var planned_delete_stale: bool
  var last_only_check: CheckResult

  action init = all {
    files' = Map(
      "cache_out" -> V0,
      "source_out" -> V0,
      "stale_out" -> V0,
      "handwritten" -> Handwritten
    ),
    tmps' = Set(),
    graph' = V0,
    has_journal' = false,
    journal_files' = Map(),
    journal_graph' = Absent,
    phase' = Idle,
    target_ver' = V0,
    planned_delete_stale' = false,
    last_only_check' = Unchecked,
  }

  action begin_commit = {
    nondet next_ver = VERSIONS.exclude(Set(graph)).oneOf()
    nondet del_stale = Set(true, false).oneOf()
    all {
      phase == Idle,
      not(has_journal),
      files' = files,
      tmps' = tmps,
      graph' = graph,
      has_journal' = true,
      journal_files' = files,
      journal_graph' = graph,
      phase' = Committing,
      target_ver' = next_ver,
      planned_delete_stale' = del_stale,
      last_only_check' = Unchecked,
    }
  }

  action step_delete_stale = all {
    phase == Committing,
    planned_delete_stale,
    files.get("stale_out") != Absent,
    files' = files.set("stale_out", Absent),
    tmps' = tmps,
    graph' = graph,
    has_journal' = has_journal,
    journal_files' = journal_files,
    journal_graph' = journal_graph,
    phase' = phase,
    target_ver' = target_ver,
    planned_delete_stale' = planned_delete_stale,
    last_only_check' = Unchecked,
  }

  action step_create_tmp = {
    nondet path = OUTPUTS.oneOf()
    all {
      phase == Committing,
      not(tmps.contains(path)),
      files.get(path) != target_ver,
      files' = files,
      tmps' = tmps.union(Set(path)),
      graph' = graph,
      has_journal' = has_journal,
      journal_files' = journal_files,
      journal_graph' = journal_graph,
      phase' = phase,
      target_ver' = target_ver,
      planned_delete_stale' = planned_delete_stale,
      last_only_check' = Unchecked,
    }
  }

  action step_rename_tmp = {
    nondet path = OUTPUTS.oneOf()
    all {
      phase == Committing,
      tmps.contains(path),
      files' = files.set(path, target_ver),
      tmps' = tmps.exclude(Set(path)),
      graph' = graph,
      has_journal' = has_journal,
      journal_files' = journal_files,
      journal_graph' = journal_graph,
      phase' = phase,
      target_ver' = target_ver,
      planned_delete_stale' = planned_delete_stale,
      last_only_check' = Unchecked,
    }
  }

  action step_save_graph = all {
    phase == Committing,
    tmps == Set(),
    OUTPUTS.forall(p => files.get(p) == target_ver),
    not(planned_delete_stale) or files.get("stale_out") == Absent,
    graph != target_ver,
    files' = files,
    tmps' = tmps,
    graph' = target_ver,
    has_journal' = has_journal,
    journal_files' = journal_files,
    journal_graph' = journal_graph,
    phase' = phase,
    target_ver' = target_ver,
    planned_delete_stale' = planned_delete_stale,
    last_only_check' = Unchecked,
  }

  action step_finish_commit = all {
    phase == Committing,
    tmps == Set(),
    graph == target_ver,
    files' = files,
    tmps' = tmps,
    graph' = graph,
    has_journal' = false,
    journal_files' = Map(),
    journal_graph' = Absent,
    phase' = Idle,
    target_ver' = target_ver,
    planned_delete_stale' = false,
    last_only_check' = Unchecked,
  }

  action crash_committing = all {
    phase == Committing,
    files' = files,
    tmps' = tmps,
    graph' = graph,
    has_journal' = has_journal,
    journal_files' = journal_files,
    journal_graph' = journal_graph,
    phase' = Crashed,
    target_ver' = target_ver,
    planned_delete_stale' = planned_delete_stale,
    last_only_check' = Unchecked,
  }

  action run_only_check = all {
    phase == Idle or phase == Crashed,
    files' = files,
    tmps' = tmps,
    graph' = graph,
    has_journal' = has_journal,
    journal_files' = journal_files,
    journal_graph' = journal_graph,
    phase' = phase,
    target_ver' = target_ver,
    planned_delete_stale' = planned_delete_stale,
    last_only_check' = if (has_journal) Rejected else Allowed,
  }

  // Matches recovery.rs:392-400: all .tmp removed + first sorted entry (cache_out) restored before crash
  action recover_crash_midway = all {
    phase == Crashed,
    has_journal,
    files' = files.set("cache_out", journal_files.get("cache_out")),
    tmps' = Set(),
    graph' = graph,
    has_journal' = true,
    journal_files' = journal_files,
    journal_graph' = journal_graph,
    phase' = Crashed,
    target_ver' = target_ver,
    planned_delete_stale' = planned_delete_stale,
    last_only_check' = Unchecked,
  }

  action recover_complete = all {
    phase == Crashed,
    has_journal,
    files' = journal_files,
    tmps' = Set(),
    graph' = journal_graph,
    has_journal' = false,
    journal_files' = Map(),
    journal_graph' = Absent,
    phase' = Idle,
    target_ver' = journal_graph,
    planned_delete_stale' = false,
    last_only_check' = Unchecked,
  }

  action step = any {
    begin_commit,
    step_delete_stale,
    step_create_tmp,
    step_rename_tmp,
    step_save_graph,
    step_finish_commit,
    crash_committing,
    run_only_check,
    recover_crash_midway,
    recover_complete,
  }

  val inv_handwritten_intact =
    files.get("handwritten") == Handwritten

  val inv_clean_when_idle =
    (phase == Idle) implies (
      not(has_journal)
      and tmps == Set()
      and OUTPUTS.forall(p => files.get(p) == graph)
    )

  val inv_only_check_rejects_pending =
    has_journal implies (last_only_check != Allowed)

  val inv_all = all {
    inv_handwritten_intact,
    inv_clean_when_idle,
    inv_only_check_rejects_pending,
  }
}
