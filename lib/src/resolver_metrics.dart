import 'dart:io';
import 'dart:typed_data';

import 'metrics_mode.dart';

/// Scalar per-action diagnostic counters and microsecond timers.
enum ActionMetric {
  analysisStartupWaitUs('analysis_startup_wait_us'),
  cycleGraphWalkUs('cycle_graph_walk_us'),
  cycleGraphFileLoads('cycle_graph_file_loads'),
  depParseCacheHits('dep_parse_cache_hits'),
  depParseCacheMisses('dep_parse_cache_misses'),
  depParseCacheUs('dep_parse_cache_us'),
  depDigestLoads('dep_digest_loads'),
  depReadPhasedUs('dep_read_phased_us'),
  depVisibilityUs('dep_visibility_us'),
  depContentCalls('dep_content_calls'),
  depContentUs('dep_content_us'),
  depContentUpdateUs('dep_content_update_us'),
  depContentDecodeHashUs('dep_content_decode_hash_us'),
  depContentSnapshotBytes('dep_content_snapshot_bytes'),
  depParseUs('dep_parse_us'),
  resolverReadsReadUs('resolver_reads_read_us'),
  resolverReadsDigestUs('resolver_reads_digest_us'),
  resolverReadsDigestComputations('resolver_reads_digest_computations'),
  resolverReadsDigestReuses('resolver_reads_digest_reuses'),
  resolverReadsCacheUs('resolver_reads_cache_us'),
  resolverReadsDecodeUs('resolver_reads_decode_us'),
  resolverReadsParseUs('resolver_reads_parse_us'),
  resolverReadsResolveUs('resolver_reads_resolve_us'),
  resolverReadsMemoryHits('resolver_reads_memory_hits'),
  resolverReadsPersistentHits('resolver_reads_persistent_hits'),
  resolverReadsPersistentMisses('resolver_reads_persistent_misses'),
  resolverReadsParses('resolver_reads_parses'),
  applyPendingChangesUs('apply_pending_changes_us'),
  applyPendingChangeFileUs('apply_pending_change_file_us'),
  filesystemPhaseSyncUs('filesystem_phase_sync_us'),
  changedPathsTotal('changed_paths_total'),
  changedPathsFromPhaseSync('changed_paths_from_phase_sync'),
  changedPathsUnseen('changed_paths_unseen'),
  changedPathsUnchanged('changed_paths_unchanged'),
  changedPathsNewlyVisible('changed_paths_newly_visible'),
  changedPathsContentChanged('changed_paths_content_changed'),
  changedPathsVisibilityLost('changed_paths_visibility_lost'),
  changedPathsSkipped('changed_paths_skipped'),
  changedPathsBatched('changed_paths_batched'),
  ipcReadCalls('ipc_read_calls'),
  ipcReadUs('ipc_read_us'),
  ipcReadBytes('ipc_read_bytes'),
  ipcReadCacheHits('ipc_read_cache_hits'),
  ipcCanReadCalls('ipc_can_read_calls'),
  ipcCanReadUs('ipc_can_read_us'),
  ipcCanReadCacheHits('ipc_can_read_cache_hits'),
  ipcFindAssetsCalls('ipc_find_assets_calls'),
  ipcFindAssetsUs('ipc_find_assets_us'),
  ipcFindAssetsCacheHits('ipc_find_assets_cache_hits'),
  ipcListVisibleAssetsCalls('ipc_list_visible_assets_calls'),
  ipcListVisibleAssetsUs('ipc_list_visible_assets_us'),
  ipcResolveAssetsCalls('ipc_resolve_assets_calls'),
  ipcResolveAssetsUs('ipc_resolve_assets_us'),
  depPrefetchAssets('dep_prefetch_assets'),
  depPrefetchUs('dep_prefetch_us'),
  byteStoreGets('byte_store_gets'),
  byteStoreGetUs('byte_store_get_us'),
  byteStoreHits('byte_store_hits'),
  byteStorePuts('byte_store_puts'),
  byteStorePutUs('byte_store_put_us'),
  byteStorePutBytes('byte_store_put_bytes'),
  byteStoreGetsUnlinked('byte_store_gets_unlinked'),
  byteStoreGetUnlinkedUs('byte_store_get_unlinked_us'),
  byteStoreGetsLinked('byte_store_gets_linked'),
  byteStoreGetLinkedUs('byte_store_get_linked_us'),
  byteStoreGetsOther('byte_store_gets_other'),
  byteStoreGetOtherUs('byte_store_get_other_us'),
  fileContentGets('file_content_gets'),
  fileContentGetUs('file_content_get_us'),
  librariesCount('libraries_count'),
  librariesStreamUs('libraries_stream_us');

  const ActionMetric(this.key);
  final String key;
}

/// Per-action resolver diagnostics, enabled by
/// `BUILD_RUNNER_ACCELERATOR_METRICS=1`.
///
/// Workers process one action at a time, so a process-wide sink is enough:
/// the worker resets it when an action starts and reads it when the action
/// finishes. Nothing here prints; the build profile serializes it to stderr.
final class ResolverActionMetrics {
  ResolverActionMetrics() : enabled = fullMetricsEnabled;

  final bool enabled;
  final bool traceEnabled =
      Platform.environment['BUILD_RUNNER_ACCELERATOR_ANALYSIS_TRACE'] == '1';

  final Int64List _values = Int64List(ActionMetric.values.length);
  final Set<String> fileContentPaths = <String>{};
  final List<String> canReadAssets = <String>[];
  final Set<String> byteStoreMissKeys = <String>{};
  final List<Map<String, Object?>> depLoads = <Map<String, Object?>>[];
  final Map<String, int> resolverFirstCallUs = <String, int>{};
  final Map<String, int> resolverCallUs = <String, int>{};
  final Map<String, int> resolverCallCounts = <String, int>{};

  int operator [](ActionMetric metric) => _values[metric.index];

  void add(ActionMetric metric, [int delta = 1]) {
    _values[metric.index] += delta;
  }

  Stopwatch? startTimer() => enabled ? (Stopwatch()..start()) : null;

  void stopTimer(ActionMetric metric, Stopwatch? timer) {
    if (timer != null) _values[metric.index] += timer.elapsedMicroseconds;
  }

  void beginAction() {
    _values.fillRange(0, _values.length, 0);
    fileContentPaths.clear();
    canReadAssets.clear();
    byteStoreMissKeys.clear();
    depLoads.clear();
    resolverFirstCallUs.clear();
    resolverCallUs.clear();
    resolverCallCounts.clear();
  }

  Map<String, Object?> toJson() => <String, Object?>{
    'worker_pid': pid,
    'worker_rss_bytes': ProcessInfo.currentRss,
    if (traceEnabled) 'file_content_paths': fileContentPaths.toList()..sort(),
    if (traceEnabled) 'can_read_assets': canReadAssets,
    if (traceEnabled)
      'byte_store_miss_keys': byteStoreMissKeys.toList()..sort(),
    if (traceEnabled && Platform.isLinux) 'worker_cpu_ticks': _cpuTicks(),
    if (traceEnabled) 'dep_loads': depLoads,
    for (final metric in ActionMetric.values) metric.key: _values[metric.index],
    'resolver_first_call_us': resolverFirstCallUs,
    'resolver_call_us': resolverCallUs,
    'resolver_call_counts': resolverCallCounts,
  };

  /// Linux user + system CPU ticks, cumulative since worker start. Consumers
  /// must record `getconf CLK_TCK`; this diagnostic is not a wall-time timer.
  int? _cpuTicks() {
    try {
      final stat = File('/proc/self/stat').readAsStringSync();
      final fields = stat.substring(stat.lastIndexOf(')') + 2).split(' ');
      return int.parse(fields[11]) + int.parse(fields[12]);
    } on Object {
      return null;
    }
  }
}

/// The process-wide sink; see [ResolverActionMetrics].
final resolverActionMetrics = ResolverActionMetrics();

/// Process-wide cumulative counters for
/// `BUILD_RUNNER_ACCELERATOR_METRICS=summary`.
///
/// The full mode's per-action lines are too heavy for large builds, so
/// summary mode collects only the cache and graph-walk counters needed to
/// find the dominant cost, aggregated over the worker's lifetime. Lines
/// are drained at build/batch boundaries (see [drainLines]): workers are
/// killed rather than shut down gracefully, so waiting until process exit
/// would lose the totals, while cumulative values make the last drained
/// line per worker its final total.
final class WorkerSummaryMetrics {
  WorkerSummaryMetrics({required this.enabled});

  final bool enabled;

  int byteStoreGets = 0;
  int byteStoreHits = 0;
  int byteStoreGetUs = 0;
  int byteStorePuts = 0;
  int byteStorePutUs = 0;
  int analysisStartupWaits = 0;
  int analysisStartupWaitUs = 0;
  int depParseCacheHits = 0;
  int depParseResidentHits = 0;
  int depParseCacheMisses = 0;
  int depParseCacheLookupUs = 0;
  int depDrainCalls = 0;
  int depDrainSkips = 0;
  int depDrainUs = 0;
  int depGraphDeltaExamined = 0;
  int depGraphDeltaEmitted = 0;

  /// Builder of the action currently running on this worker; cycle graph
  /// walks are attributed to it.
  String? currentBuilder;

  final Map<String, int> _cycleGraphWalkUsByBuilder = <String, int>{};
  final Map<String, int> _cycleGraphWalksByBuilder = <String, int>{};

  /// Builder -> (walk_us, walks) as of the last drain. Both values are
  /// compared: a walk that measures 0us still moves the count.
  final Map<String, (int, int)> _drainedCycleGraphWalks =
      <String, (int, int)>{};

  bool _changed = false;

  void beginAction(String builder) {
    currentBuilder = builder;
  }

  Stopwatch? startTimer() => enabled ? (Stopwatch()..start()) : null;

  void recordByteStoreGet(int us, {required bool hit}) {
    byteStoreGets++;
    if (hit) byteStoreHits++;
    byteStoreGetUs += us;
    _changed = true;
  }

  void recordByteStorePut(int us) {
    byteStorePuts++;
    byteStorePutUs += us;
    _changed = true;
  }

  void recordAnalysisStartupWait(int us) {
    analysisStartupWaits++;
    analysisStartupWaitUs += us;
    _changed = true;
  }

  void recordDepParseCacheLookup(
    int us, {
    required bool hit,
    bool resident = false,
  }) {
    if (hit) {
      depParseCacheHits++;
      if (resident) depParseResidentHits++;
    } else {
      depParseCacheMisses++;
    }
    depParseCacheLookupUs += us;
    _changed = true;
  }

  void recordDepDrain(int us, {required bool skipped}) {
    depDrainCalls++;
    if (skipped) depDrainSkips++;
    depDrainUs += us;
    _changed = true;
  }

  void recordDepGraphDelta({required int examined, required int emitted}) {
    depGraphDeltaExamined += examined;
    depGraphDeltaEmitted += emitted;
    if (examined > 0 || emitted > 0) _changed = true;
  }

  void recordCycleGraphWalk(int us) {
    final builder = currentBuilder;
    if (builder == null) return;
    _cycleGraphWalkUsByBuilder.update(
      builder,
      (total) => total + us,
      ifAbsent: () => us,
    );
    _cycleGraphWalksByBuilder.update(
      builder,
      (count) => count + 1,
      ifAbsent: () => 1,
    );
    _changed = true;
  }

  /// The summary lines accumulated since the previous drain, or an empty
  /// list when disabled or nothing changed. Builder lines are emitted
  /// only for builders whose walk totals moved since the last drain.
  List<String> drainLines() {
    if (!enabled || !_changed) return const <String>[];
    _changed = false;
    final lines = <String>[
      'Dart summary metrics: worker_pid=$pid packed_byte_store_gets=$byteStoreGets packed_byte_store_hits=$byteStoreHits packed_byte_store_get_us=$byteStoreGetUs packed_byte_store_puts=$byteStorePuts packed_byte_store_put_us=$byteStorePutUs analysis_startup_waits=$analysisStartupWaits analysis_startup_wait_us=$analysisStartupWaitUs dep_parse_cache_hits=$depParseCacheHits dep_parse_resident_hits=$depParseResidentHits dep_parse_cache_misses=$depParseCacheMisses dep_parse_cache_lookup_us=$depParseCacheLookupUs dep_drain_calls=$depDrainCalls dep_drain_skips=$depDrainSkips dep_drain_us=$depDrainUs dep_graph_delta_examined=$depGraphDeltaExamined dep_graph_delta_emitted=$depGraphDeltaEmitted',
    ];
    for (final entry in _cycleGraphWalkUsByBuilder.entries) {
      final walks = _cycleGraphWalksByBuilder[entry.key]!;
      if (_drainedCycleGraphWalks[entry.key] == (entry.value, walks)) {
        continue;
      }
      _drainedCycleGraphWalks[entry.key] = (entry.value, walks);
      lines.add(
        'Dart summary metrics: worker_pid=$pid builder=${entry.key} cycle_graph_walk_us=${entry.value} cycle_graph_walks=$walks',
      );
    }
    return lines;
  }
}

/// The process-wide summary sink; see [WorkerSummaryMetrics].
final workerSummaryMetrics = WorkerSummaryMetrics(
  enabled: summaryMetricsEnabled,
);

/// Writes any pending summary lines to stderr and flushes, so the lines
/// are out before the caller publishes its response: once Rust has the
/// response it may retire and kill the worker, and an unflushed stderr
/// write could be lost with it. Called at build, batch and query
/// boundaries. Best-effort: a broken stderr must not fail a build.
Future<void> emitWorkerSummaryMetrics() async {
  final lines = workerSummaryMetrics.drainLines();
  if (lines.isEmpty) return;
  try {
    for (final line in lines) {
      stderr.writeln(line);
    }
    await stderr.flush();
  } on Object {
    // Diagnostics never fail a build.
  }
}
