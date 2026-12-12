part of 'worker_reset.dart';

bool _isDartAsset(AssetId id) =>
    id.path.endsWith('.dart') || id.path.endsWith('.part');

String _directiveKey(AssetId id) => '${id.package}|${id.path}';

void _markUnknownDartKeys(WorkerResetState state, Iterable<AssetId> ids) {
  for (final id in ids) {
    if (_isDartAsset(id)) {
      state.unknownDirectiveKeys.add(_directiveKey(id));
    }
  }
}

const _maxOverlayExtractions = 4096;
const _maxOverlayCodeUnits = 16 * 1024 * 1024;

class _ResetDirectiveDiffer {
  _ResetDirectiveDiffer({
    required Stopwatch? resetTimer,
    required Stopwatch? directiveTimer,
    required PackageConfig packageConfig,
    required WorkerResetState state,
  }) : _resetTimer = resetTimer,
       _directiveTimer = directiveTimer,
       _packageConfig = packageConfig,
       _state = state;

  final Stopwatch? _resetTimer;
  final Stopwatch? _directiveTimer;
  final PackageConfig _packageConfig;
  final WorkerResetState _state;
  final Map<String, int> _stages = <String, int>{};
  final Map<String, int> _directiveStats = <String, int>{};

  void mark(String stage) {
    final timer = _resetTimer;
    if (timer != null) _stages[stage] = timer.elapsedMicroseconds;
  }

  int tick() => _directiveTimer?.elapsedMicroseconds ?? 0;

  void _count(String name, [int amount = 1]) {
    if (_directiveTimer != null) {
      _directiveStats.update(
        name,
        (value) => value + amount,
        ifAbsent: () => amount,
      );
    }
  }

  void timed(String name, int start) => _count(name, tick() - start);

  ResetDirectiveContent _extract(
    AssetContent content,
    String lane, {
    ResetDirectiveContent? equivalent,
  }) {
    if (_directiveTimer == null) {
      final text = content.stringValue();
      return equivalent?.reuse(text) ?? ResetDirectiveContent(text);
    }
    final start = tick();
    final text = content.stringValue();
    timed('${lane}_decode_us', start);
    _count('${lane}_bytes', content.bytes.length);
    _count('${lane}_extract_requests');
    if (!_state.resetDirectiveContents.add(text)) {
      _count('repeated_content_extracts');
    }
    final compareStart = tick();
    final reused = equivalent?.reuse(text);
    timed('${lane}_content_compare_us', compareStart);
    if (reused != null) {
      _count('${lane}_same_content_reuses');
      return reused;
    }
    _count('${lane}_extracts');
    final scanStart = tick();
    final result = ResetDirectiveContent(text);
    timed('${lane}_scan_us', scanStart);
    return result;
  }

  Set<String>? _onDisk(AssetId id, ResetDirectiveContent current) {
    final start = tick();
    final package = _packageConfig[id.package];
    timed('old_lookup_us', start);
    if (package == null || !package.root.isScheme('file')) return null;
    final existsStart = tick();
    final file = File.fromUri(package.root.resolve(id.path));
    final exists = file.existsSync();
    _count('old_exists_checks');
    timed('old_exists_us', existsStart);
    if (!exists) return null;
    final readStart = tick();
    final bytes = file.readAsBytesSync();
    _count('old_reads');
    timed('old_read_us', readStart);
    return _extract(
      AssetContent.bytes(bytes),
      'old',
      equivalent: current,
    ).directives;
  }

  ({Set<String>? directives, bool failed}) _baseline(
    Set<String>? committed,
    AssetId id,
    ResetDirectiveContent current,
  ) {
    if (committed != null) return (directives: committed, failed: false);
    try {
      return (directives: _onDisk(id, current), failed: false);
    } catch (_) {
      return (directives: null, failed: true);
    }
  }

  ({
    bool dartGraphChanged,
    Map<AssetId, ResetDirectiveContent> overlayExtractions,
    Map<String, Set<String>> committedDirectives,
  })
  diffDirectives({
    required Iterable<AssetId> updated,
    required Iterable<AssetId> deleted,
    required Map<AssetId, AssetContent> producedOutputs,
    required bool fromBlob,
    required PhasedAssetDeps Function() loadDepGraph,
    Set<String> forceClearKeys = const {},
    Map<AssetId, AssetContent> supersededContents = const {},
  }) {
    final overlayExtractions = <AssetId, ResetDirectiveContent>{};
    final committedDirectives = Map<String, Set<String>>.of(
      _state.committedDartDirectives,
    );
    var overlayCodeUnits = 0;
    // A committed Dart asset whose directive set changed can change the
    // import graph: the cycle loader caches parsed directives per asset, so
    // keeping the graph would let the resolver reuse stale dependencies.
    // Content-only regeneration keeps the cached entry accurate. A deleted
    // asset leaves dependents' directives untouched, so their cached cycles
    // stay as valid as they are under a clear.
    var dartGraphChanged = false;
    PhasedAssetDeps? depGraph;

    bool canSkipBaseline(AssetId id) {
      final start = tick();
      _count('baseline_graph_lookups');
      final recorded = (depGraph ??= loadDepGraph()).assetDeps[id];
      timed('baseline_graph_lookup_us', start);
      // Dependents reference the asset ID, so missing deps load on demand.
      // Even empty expiring entries need the disk comparison. Reload requires
      // a phase strictly after expiry, which preserved package switches and
      // cross-phase execution do not guarantee.
      if (recorded == null) {
        _count('old_baseline_skips');
        return true;
      }
      return false;
    }

    for (final id in updated) {
      if (!_isDartAsset(id)) {
        continue;
      }
      final key = _directiveKey(id);
      final current = _extract(
        producedOutputs[id]!,
        'updated',
        equivalent: fromBlob ? _state.previousOverlayExtractions[id] : null,
      );
      final codeUnits = current.content.length;
      if (fromBlob &&
          overlayExtractions.length < _maxOverlayExtractions &&
          codeUnits <= _maxOverlayCodeUnits - overlayCodeUnits) {
        overlayExtractions[id] = current;
        overlayCodeUnits += codeUnits;
      }
      final directives = current.directives;
      final oldCacheStart = tick();
      final cached = committedDirectives[key];
      timed('old_cache_lookup_us', oldCacheStart);
      _count(cached == null ? 'old_cache_misses' : 'old_cache_hits');
      if (forceClearKeys.contains(key)) {
        dartGraphChanged = true;
      } else if (cached != null || !canSkipBaseline(id)) {
        final baseline = _baseline(cached, id, current);
        if (baseline.failed) {
          dartGraphChanged = true;
        } else if (baseline.directives case final previous?) {
          final compareStart = tick();
          final same = _sameDirectives(previous, directives);
          timed('compare_us', compareStart);
          _count('comparisons');
          if (!same) {
            dartGraphChanged = true;
          }
        } else if (directives.isNotEmpty) {
          // Without a disk baseline, clear for a fixed empty entry that
          // would otherwise never reload the newly introduced directives.
          final depStart = tick();
          _count('dep_lookups');
          final recorded = depGraph!.assetDeps[id];
          timed('dep_lookup_us', depStart);
          if (recorded != null &&
              recorded.expiresAfter == null &&
              recorded.values.last.value.deps.isEmpty) {
            dartGraphChanged = true;
          }
        }
      }
      committedDirectives[key] = directives;
    }
    // An update superseded by a deletion in the same pending window never
    // reaches the loop above, but had it been applied on its own it would
    // have cleared the graph when its directives differ from the baseline.
    // Run the same comparison so the deletion does not silently keep the
    // edges the superseded update would have invalidated.
    for (final entry in supersededContents.entries) {
      final id = entry.key;
      if (!_isDartAsset(id)) {
        continue;
      }
      final key = _directiveKey(id);
      if (forceClearKeys.contains(key)) {
        dartGraphChanged = true;
        continue;
      }
      final ResetDirectiveContent current;
      try {
        current = _extract(
          entry.value,
          'superseded',
          equivalent: fromBlob ? _state.previousOverlayExtractions[id] : null,
        );
      } catch (_) {
        dartGraphChanged = true;
        continue;
      }
      final cached = committedDirectives[key];
      if (cached == null && canSkipBaseline(id)) continue;
      final baseline = _baseline(cached, id, current);
      final previous = baseline.directives;
      if (baseline.failed ||
          (previous != null &&
              !_sameDirectives(previous, current.directives))) {
        dartGraphChanged = true;
      }
    }
    for (final id in deleted) {
      final key = _directiveKey(id);
      if (forceClearKeys.contains(key)) {
        dartGraphChanged = true;
      }
      committedDirectives.remove(key);
    }
    return (
      dartGraphChanged: dartGraphChanged,
      overlayExtractions: overlayExtractions,
      committedDirectives: committedDirectives,
    );
  }

  void emitTrace({
    required int updatedCount,
    required int deletedCount,
    required bool graphCleared,
    bool? deferred,
    bool? applied,
    int? pendingReceipts,
    int? coalescedReceipts,
    int? resetsReceived,
    int? resetsCoalesced,
  }) {
    if (_resetTimer == null) return;
    stderr.writeln(
      'BRA_RESET_TRACE ${jsonEncode({'pid': pid, 'updated': updatedCount, 'deleted': deletedCount, 'graph_cleared': graphCleared, if (deferred != null) 'deferred': deferred, if (applied != null) 'applied': applied, if (pendingReceipts != null) 'pending_receipts': pendingReceipts, if (coalescedReceipts != null) 'coalesced_receipts': coalescedReceipts, if (resetsReceived != null) 'resets_received': resetsReceived, if (resetsCoalesced != null) 'resets_coalesced': resetsCoalesced, 'elapsed_us': _stages, 'directive_stats': _directiveStats})}',
    );
  }

  static bool _sameDirectives(Set<String> a, Set<String> b) =>
      a.length == b.length && a.containsAll(b);
}
