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
  filesystemPhaseSyncUs('filesystem_phase_sync_us'),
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
