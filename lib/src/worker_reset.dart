import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner/src/build/library_cycle_graph/phased_asset_deps.dart'
    show PhasedAssetDeps;
import 'package:build_runner/src/build_plan/build_inputs.dart' show BuildInputs;
import 'package:package_config/package_config.dart';

import 'overlay_blob.dart';
import 'protocol.dart' show WorkspaceResetDelta;
import 'reset_directives.dart';
import 'worker_runtime.dart';

final _resetTraceEnabled =
    Platform.environment['BUILD_RUNNER_ACCELERATOR_WALL_TRACE'] == '1';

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

class PendingResolverReset {
  final Set<AssetId> updated = <AssetId>{};
  final Set<AssetId> deleted = <AssetId>{};
  bool fromBlob = false;
  int receipts = 0;

  /// Directive baselines captured at reset receipt time for Dart assets that
  /// had no entry in [WorkerResetState.committedDartDirectives]. A `null`
  /// value means the baseline was captured as "no file on disk".
  final Map<AssetId, Set<String>?> directiveBaselines =
      <AssetId, Set<String>?>{};

  /// Contents of updates that a later reset in the same pending window
  /// superseded with a deletion, captured from the filesystem generation
  /// the update produced. The apply-time diff compares them against the
  /// baseline so a superseded directive change still clears the graph,
  /// even though the asset itself is gone by then.
  final Map<AssetId, AssetContent> supersededContents =
      <AssetId, AssetContent>{};

  /// Directive extractions computed at receipt time while capturing
  /// baselines, kept so the deferred diff can reuse one when the final
  /// content is byte-identical instead of scanning the same text again.
  /// Bounded like the overlay extraction cache.
  final Map<AssetId, ResetDirectiveContent> receiptExtractions =
      <AssetId, ResetDirectiveContent>{};
  int receiptExtractionCodeUnits = 0;
}

/// Tracks the `(O, N)` state of the last ACKed workspace delta reset, separate
/// from [WorkerRuntime.producedOutputs]. Overlay byte buffers stored here are
/// kept isolated from builder-visible `AssetContent` buffers so in-place
/// builder mutations cannot corrupt future delta replays.
class ReceivedBaselineLedger {
  int epoch = 0;
  int baselineId = 0;
  final Map<AssetId, Uint8List> overlaySources = <AssetId, Uint8List>{};
  final Map<AssetId, Uint8List> overlayCache = <AssetId, Uint8List>{};
  final Set<AssetId> deletedSources = <AssetId>{};
  final Set<AssetId> deletedCache = <AssetId>{};

  /// The exact `AssetContent` instances last published into
  /// [WorkerRuntime.producedOutputs] by a delta reset, used to tell whether a
  /// released asset is still reset-owned or was replaced by a local action.
  final Map<AssetId, AssetContent> publishedOutputs = <AssetId, AssetContent>{};

  void advanceEpoch() {
    epoch++;
    clearContents();
  }

  void clearContents() {
    baselineId = 0;
    overlaySources.clear();
    overlayCache.clear();
    deletedSources.clear();
    deletedCache.clear();
    publishedOutputs.clear();
  }
}

class WorkerResetState {
  /// Directive lines (`import`/`export`/`part`/`part of`/`library`) of Dart
  /// assets committed to the overlay while this worker is alive. The
  /// library-cycle loader caches parsed directives per asset, so a committed
  /// asset whose directives changed invalidates that cache. Content-only
  /// regeneration keeps the cached entry accurate and does not need a graph
  /// clear.
  final Map<String, Set<String>> committedDartDirectives =
      <String, Set<String>>{};

  /// Last ACKed workspace delta baseline, distinct from local producedOutputs.
  final ReceivedBaselineLedger receivedBaseline = ReceivedBaselineLedger();

  // Workspace leases can replay the same overlay after reinitializing for a
  // different package. Only the extraction is reusable across those contexts.
  Map<AssetId, ResetDirectiveContent> previousOverlayExtractions = const {};

  final Set<String> resetDirectiveContents = <String>{};

  PendingResolverReset? pendingReset;

  /// `'package|path'` keys of Dart assets whose directive baseline became
  /// unknown (e.g. absorbed by a clean reset), forcing a graph clear on the
  /// next diff that touches them.
  final Set<String> unknownDirectiveKeys = <String>{};

  bool resolverPoisoned = false;

  int resetsReceived = 0;
  int resetsDeferred = 0;
  int resetsCoalesced = 0;
  int resetsApplied = 0;
  int resetsDiscarded = 0;
  int analyzerRestarts = 0;

  void discardPending() {
    if (pendingReset != null) {
      resetsDiscarded++;
      pendingReset = null;
    }
  }

  void clearForNewBuild() {
    committedDartDirectives.clear();
    resetDirectiveContents.clear();
    discardPending();
    unknownDirectiveKeys.clear();
    resolverPoisoned = false;
    receivedBaseline.clearContents();
  }

  void clearOverlayExtractions() {
    previousOverlayExtractions = const {};
  }
}

Future<void> runResetResolver({
  required WorkerRuntime runtime,
  Set<AssetId> updatedSources = const <AssetId>{},
  Set<AssetId> deletedSources = const <AssetId>{},
  Set<AssetId> updatedCache = const <AssetId>{},
  Set<AssetId> deletedCache = const <AssetId>{},
  bool incremental = false,
  Map<String, Object?>? overlayBlob,
}) async {
  final state = runtime.resetState;
  // A poisoned resolver whose clean recovery itself failed leaves the build
  // unstarted; the next reset must retry the clean restart instead of
  // returning success against a resolver that still refuses use.
  if (!runtime.buildStarted && !state.resolverPoisoned) return;
  // Validate and read transport before mutating phase state.
  // A single worker keeps its produced outputs in memory without a blob.
  final transported = overlayBlob == null
      ? null
      : readOverlayBlob(overlayBlob, {...updatedSources, ...updatedCache});
  await _runResetResolverWithTransported(
    runtime: runtime,
    updatedSources: updatedSources,
    deletedSources: deletedSources,
    updatedCache: updatedCache,
    deletedCache: deletedCache,
    releasedAssets: const <AssetId>{},
    incremental: incremental,
    transported: transported,
  );
}

Future<void> runResetResolverDelta({
  required WorkerRuntime runtime,
  required WorkspaceResetDelta delta,
  required bool incremental,
  required Map<String, Object?> overlayBlob,
}) async {
  final prepareTimer = _resetTraceEnabled ? (Stopwatch()..start()) : null;
  final state = runtime.resetState;
  final ledger = state.receivedBaseline;
  if (!runtime.buildStarted && !state.resolverPoisoned) {
    throw StateError('workspace reset_resolver requires an initialized build');
  }
  if (delta.epoch != ledger.epoch || delta.base != ledger.baselineId) {
    throw FormatException(
      'workspace reset baseline mismatch: '
      'expected epoch=${ledger.epoch} base=${ledger.baselineId}, '
      'got epoch=${delta.epoch} base=${delta.base}',
    );
  }
  final seen = <AssetId>{};
  Set<AssetId> parseUnique(List<String> raw) {
    final result = <AssetId>{};
    for (final entry in raw) {
      final id = AssetId.parse(entry);
      if (!seen.add(id)) {
        throw FormatException(
          'workspace reset_resolver contains overlapping or duplicate asset: '
          '$id',
        );
      }
      result.add(id);
    }
    return result;
  }

  final putSources = parseUnique(delta.updatedSources);
  final putCache = parseUnique(delta.updatedCache);
  final deleteSources = parseUnique(delta.deletedSources);
  final deleteCache = parseUnique(delta.deletedCache);
  final releaseSources = parseUnique(delta.releasedSources);
  final releaseCache = parseUnique(delta.releasedCache);

  final putAll = <AssetId>{...putSources, ...putCache};
  // Validate and read the delta blob before mutating the ledger or runtime.
  final deltaBytes = readOverlayBlob(
    overlayBlob,
    putAll,
    requireComplete: true,
  );

  // Builder-visible bytes may already have changed since the pending put.
  final supersededContentOverrides = <AssetId, AssetContent>{};
  final pending = state.pendingReset;
  if (pending != null) {
    for (final id in deleteSources.followedBy(deleteCache)) {
      if (!pending.updated.contains(id)) continue;
      final bytes = ledger.overlaySources[id] ?? ledger.overlayCache[id];
      if (bytes != null) {
        supersededContentOverrides[id] = AssetContent.bytes(
          Uint8List.fromList(bytes),
        );
      }
    }
  }

  final releasedAll = <AssetId>{...releaseSources, ...releaseCache};
  final releasedEvictions = <AssetId>{};
  for (final id in releasedAll) {
    final published = ledger.publishedOutputs.remove(id);
    final currentProduced = runtime.producedOutputs[id];
    if (currentProduced == null || identical(currentProduced, published)) {
      releasedEvictions.add(id);
    }
    ledger.overlaySources.remove(id);
    ledger.overlayCache.remove(id);
    ledger.deletedSources.remove(id);
    ledger.deletedCache.remove(id);
  }
  for (final id in deleteSources) {
    ledger.overlaySources.remove(id);
    ledger.overlayCache.remove(id);
    ledger.deletedCache.remove(id);
    ledger.deletedSources.add(id);
    ledger.publishedOutputs.remove(id);
  }
  for (final id in deleteCache) {
    ledger.overlaySources.remove(id);
    ledger.overlayCache.remove(id);
    ledger.deletedSources.remove(id);
    ledger.deletedCache.add(id);
    ledger.publishedOutputs.remove(id);
  }
  for (final id in putSources) {
    ledger.overlayCache.remove(id);
    ledger.deletedSources.remove(id);
    ledger.deletedCache.remove(id);
    ledger.overlaySources[id] = deltaBytes[id]!;
  }
  for (final id in putCache) {
    ledger.overlaySources.remove(id);
    ledger.deletedSources.remove(id);
    ledger.deletedCache.remove(id);
    ledger.overlayCache[id] = deltaBytes[id]!;
  }
  ledger.baselineId = delta.target;

  final exposed = runtime.buildState.exposedCommittedIds;
  final transported = <AssetId, Uint8List>{};
  void reconcileOverlay(Map<AssetId, Uint8List> overlay, Set<AssetId> puts) {
    for (final entry in overlay.entries) {
      final id = entry.key;
      if (!seen.contains(id)) {
        final current = runtime.producedOutputs[id];
        if (current != null &&
            identical(current, ledger.publishedOutputs[id]) &&
            !exposed.contains(id)) {
          continue;
        }
        puts.add(id);
      }
      transported[id] = Uint8List.fromList(entry.value);
    }
  }

  reconcileOverlay(ledger.overlaySources, putSources);
  reconcileOverlay(ledger.overlayCache, putCache);
  bool recreated(AssetId id) =>
      !seen.contains(id) && runtime.producedOutputs.containsKey(id);
  deleteSources.addAll(ledger.deletedSources.where(recreated));
  deleteCache.addAll(ledger.deletedCache.where(recreated));

  await _runResetResolverWithTransported(
    runtime: runtime,
    updatedSources: putSources,
    deletedSources: deleteSources,
    updatedCache: putCache,
    deletedCache: deleteCache,
    additionalUnknownDirectiveScope: ledger.overlaySources.keys
        .followedBy(ledger.overlayCache.keys)
        .followedBy(ledger.deletedSources)
        .followedBy(ledger.deletedCache)
        .followedBy(releasedAll),
    deltaPrepareUs: prepareTimer?.elapsedMicroseconds,
    releasedAssets: releasedEvictions,
    releasedUnknownDirectiveAssets: releasedAll,
    incremental: incremental && releasedAll.isEmpty,
    transported: transported,
    publishedOutputs: ledger.publishedOutputs,
    supersededContentOverrides: supersededContentOverrides,
  );
}

Future<void> _runResetResolverWithTransported({
  required WorkerRuntime runtime,
  required Set<AssetId> updatedSources,
  required Set<AssetId> deletedSources,
  required Set<AssetId> updatedCache,
  required Set<AssetId> deletedCache,
  required Set<AssetId> releasedAssets,
  Set<AssetId> releasedUnknownDirectiveAssets = const <AssetId>{},
  required bool incremental,
  required Map<AssetId, Uint8List>? transported,
  Iterable<AssetId> additionalUnknownDirectiveScope = const [],
  Map<AssetId, AssetContent> supersededContentOverrides = const {},
  int? deltaPrepareUs,
  Map<AssetId, AssetContent>? publishedOutputs,
}) async {
  final state = runtime.resetState;
  final updatedAll = updatedSources.followedBy(updatedCache);
  final deletedAll = deletedSources.followedBy(deletedCache);
  final forceCleanFromPoison = state.resolverPoisoned;
  if (forceCleanFromPoison) {
    _markUnknownDartKeys(state, updatedAll);
    _markUnknownDartKeys(state, deletedAll);
    _markUnknownDartKeys(state, releasedUnknownDirectiveAssets);
    _markUnknownDartKeys(state, additionalUnknownDirectiveScope);
    final existingPending = state.pendingReset;
    if (existingPending != null) {
      _markUnknownDartKeys(state, existingPending.updated);
      _markUnknownDartKeys(state, existingPending.deleted);
      state.discardPending();
    }
  }

  final resetTimer = _resetTraceEnabled ? (Stopwatch()..start()) : null;
  final differ = _ResetDirectiveDiffer(
    resetTimer: resetTimer,
    directiveTimer: runtime.resolverProfile.enabled ? resetTimer : null,
    packageConfig: runtime.packageConfig,
    state: state,
  );

  if (deltaPrepareUs != null) {
    differ._stages['delta_prepare_us'] = deltaPrepareUs;
  }

  runtime.resolverDependencyCache.clear();
  final changedAssets = <AssetId>{
    ...updatedSources,
    ...deletedSources,
    ...updatedCache,
    ...deletedCache,
    ...releasedAssets,
    // Every released ID gets cache/fingerprint invalidation, even when a
    // locally produced replacement survives in producedOutputs; only the
    // producedOutputs eviction below is limited to reset-owned entries.
    ...releasedUnknownDirectiveAssets,
  };
  for (final id in changedAssets) {
    runtime.readCache.remove(id);
    runtime.pathCache.remove(id);
    runtime.readableCache.remove(id);
  }
  runtime.resolver.invalidatePendingFingerprints(changedAssets);
  // The frontend drops the recorded fingerprints for these
  // assets; if a later action relearns one and lands on the same
  // fingerprint (a body-only change), the sent delta must not
  // suppress the re-report.
  for (final id in changedAssets) {
    runtime.sentApiFingerprints.remove(id.toString());
  }
  for (final id in deletedAll) {
    runtime.producedOutputs.remove(id);
  }
  for (final id in releasedAssets) {
    runtime.producedOutputs.remove(id);
  }
  differ.mark('cache_invalidation');
  if (transported != null) {
    for (final id in updatedAll) {
      final bytes = transported[id];
      if (bytes != null) {
        final content = AssetContent.bytes(bytes);
        runtime.producedOutputs[id] = content;
        publishedOutputs?[id] = content;
      } else {
        // An absent index entry must not resurrect a previous overlay value.
        runtime.producedOutputs.remove(id);
        publishedOutputs?.remove(id);
      }
    }
  }
  // Committed overlay outputs are already served from `producedOutputs`
  // (`committedContents`) without a read RPC. Restore their positive
  // readability here so downstream phases skip redundant `can_read` RPCs;
  // `canRead` still checks blockedAssets and post-process primaryInput first.
  for (final id in updatedAll) {
    if (runtime.producedOutputs.containsKey(id)) {
      runtime.readableCache.add(id);
    }
  }
  differ.mark('overlay_read');
  var missing = false;
  if (incremental && !forceCleanFromPoison) {
    for (final id in updatedAll) {
      if (!runtime.producedOutputs.containsKey(id)) {
        missing = true;
        break;
      }
    }
  }
  if (forceCleanFromPoison || !incremental || missing) {
    final existingPending = state.pendingReset;
    if (existingPending != null) {
      _markUnknownDartKeys(state, existingPending.updated);
      _markUnknownDartKeys(state, existingPending.deleted);
      state.discardPending();
    }
    _markUnknownDartKeys(state, updatedAll);
    _markUnknownDartKeys(state, deletedAll);
    _markUnknownDartKeys(state, releasedUnknownDirectiveAssets);
    _markUnknownDartKeys(state, additionalUnknownDirectiveScope);
    await runtime.restartCleanAfterReset();
    state.resolverPoisoned = false;
    state.analyzerRestarts++;
    return;
  }

  // A deletion that supersedes a still-pending update drops that update
  // from the pending sets below. Capture the content the update produced
  // from the current filesystem generation (the refresh replaces it) so
  // the deferred diff can still tell whether its directives changed.
  final pendingBeforeRefresh = state.pendingReset;
  if (pendingBeforeRefresh != null) {
    for (final id in deletedAll) {
      if (pendingBeforeRefresh.updated.contains(id)) {
        final override = supersededContentOverrides[id];
        if (override != null) {
          pendingBeforeRefresh.supersededContents[id] = override;
          continue;
        }
        final content = runtime.buildState.committedContentOf(id);
        if (content != null) {
          pendingBeforeRefresh.supersededContents[id] = AssetContent.bytes(
            Uint8List.fromList(content.bytes),
          );
        }
      }
    }
  }

  runtime.refreshActionFilesystem();
  differ.mark('action_fs_refresh');
  state.resetsReceived++;
  final PendingResolverReset pending;
  if (state.pendingReset == null) {
    pending = PendingResolverReset();
    state.pendingReset = pending;
    state.resetsDeferred++;
  } else {
    pending = state.pendingReset!;
    state.resetsCoalesced++;
  }
  // Merge with last-write-wins semantics. Apply deletes before updates so
  // an asset appearing in both sets within one reset matches the final
  // `producedOutputs` state above.
  for (final id in deletedAll) {
    pending.updated.remove(id);
    pending.deleted.add(id);
  }
  for (final id in updatedAll) {
    pending.deleted.remove(id);
    pending.supersededContents.remove(id);
    pending.updated.add(id);
  }
  pending.fromBlob = pending.fromBlob || (transported != null);
  pending.receipts++;

  for (final id in updatedAll) {
    if (!_isDartAsset(id)) continue;
    final key = _directiveKey(id);
    if (state.committedDartDirectives.containsKey(key) ||
        pending.directiveBaselines.containsKey(id)) {
      continue;
    }
    try {
      final captured = differ.captureBaseline(
        id,
        runtime.producedOutputs[id]!,
        fromBlob: transported != null,
      );
      pending.directiveBaselines[id] = captured.baseline;
      final codeUnits = captured.current.content.length;
      if (pending.receiptExtractions.length < _maxOverlayExtractions &&
          codeUnits <=
              _maxOverlayCodeUnits - pending.receiptExtractionCodeUnits) {
        pending.receiptExtractions[id] = captured.current;
        pending.receiptExtractionCodeUnits += codeUnits;
      }
    } catch (_) {
      state.unknownDirectiveKeys.add(key);
      pending.directiveBaselines[id] = null;
    }
  }
  differ.mark('baseline_capture');
  differ.emitTrace(
    updatedCount: updatedSources.length + updatedCache.length,
    deletedCount: deletedSources.length + deletedCache.length,
    graphCleared: false,
    deferred: true,
    pendingReceipts: pending.receipts,
    resetsReceived: state.resetsReceived,
    resetsCoalesced: state.resetsCoalesced,
  );
}

Future<void> applyPendingReset(WorkerRuntime runtime) async {
  final state = runtime.resetState;
  if (state.resolverPoisoned) {
    throw StateError('Resolver is poisoned by a failed reset apply');
  }
  final pending = state.pendingReset;
  if (pending == null) return;
  state.pendingReset = null;

  final resetTimer = _resetTraceEnabled ? (Stopwatch()..start()) : null;
  final differ = _ResetDirectiveDiffer(
    resetTimer: resetTimer,
    directiveTimer: runtime.resolverProfile.enabled ? resetTimer : null,
    packageConfig: runtime.packageConfig,
    state: state,
  );

  try {
    final snapshotOutputs = <AssetId, AssetContent>{
      for (final id in pending.updated)
        if (runtime.buildState.committedContentOf(id) ??
                runtime.producedOutputs[id]
            case final content?)
          id: content,
    };
    final diff = differ.diffDirectives(
      updated: pending.updated,
      deleted: pending.deleted,
      producedOutputs: snapshotOutputs,
      fromBlob: pending.fromBlob,
      loadDepGraph: runtime.resolver.phasedAssetDeps,
      capturedBaselines: pending.directiveBaselines,
      forceClearKeys: state.unknownDirectiveKeys,
      supersededContents: pending.supersededContents,
      receiptExtractions: pending.receiptExtractions,
    );
    final endStart = differ.tick();
    runtime.resolver.reset(clearGraph: diff.dartGraphChanged);
    differ.timed('graph_end_us', endStart);
    differ.mark('directives_and_graph');
    await runtime.restartAnalyzerAfterPendingReset(
      BuildInputs((builder) {
        builder.cleanBuild = false;
        // Cache-tree Dart assets are Analyzer-visible too (generated sources
        // of dependency packages), so they refresh the same in-memory view.
        builder.updatedSources.addAll(pending.updated);
        builder.deletedSources.addAll(pending.deleted);
      }),
    );
    differ.mark('analyzer_start');
    state.committedDartDirectives
      ..clear()
      ..addAll(diff.committedDirectives);
    state.previousOverlayExtractions = diff.overlayExtractions;
    for (final id in pending.updated) {
      state.unknownDirectiveKeys.remove(_directiveKey(id));
    }
    for (final id in pending.deleted) {
      state.unknownDirectiveKeys.remove(_directiveKey(id));
    }
    state.resetsApplied++;
    state.analyzerRestarts++;
    differ.emitTrace(
      updatedCount: pending.updated.length,
      deletedCount: pending.deleted.length,
      graphCleared: diff.dartGraphChanged,
      applied: true,
      coalescedReceipts: pending.receipts,
    );
  } catch (_) {
    _markUnknownDartKeys(state, pending.updated);
    _markUnknownDartKeys(state, pending.deleted);
    state.resolverPoisoned = true;
    rethrow;
  }
}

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
    final package = _packageConfig.packages
        .where((p) => p.name == id.package && p.root.isScheme('file'))
        .firstOrNull;
    timed('old_lookup_us', start);
    if (package == null) return null;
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

  ({Set<String>? baseline, ResetDirectiveContent current}) captureBaseline(
    AssetId id,
    AssetContent content, {
    required bool fromBlob,
  }) {
    final current = _extract(
      content,
      'updated',
      equivalent: fromBlob ? _state.previousOverlayExtractions[id] : null,
    );
    return (baseline: _onDisk(id, current), current: current);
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
    Map<AssetId, Set<String>?> capturedBaselines = const {},
    Set<String> forceClearKeys = const {},
    Map<AssetId, AssetContent> supersededContents = const {},
    Map<AssetId, ResetDirectiveContent> receiptExtractions = const {},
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
    for (final id in updated) {
      if (!_isDartAsset(id)) {
        continue;
      }
      final key = _directiveKey(id);
      final current = _extract(
        producedOutputs[id]!,
        'updated',
        equivalent:
            receiptExtractions[id] ??
            (fromBlob ? _state.previousOverlayExtractions[id] : null),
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
      } else {
        final Set<String>? previous;
        if (cached != null) {
          previous = cached;
        } else if (capturedBaselines.containsKey(id)) {
          previous = capturedBaselines[id];
        } else {
          previous = _onDisk(id, current);
        }
        if (previous != null) {
          final compareStart = tick();
          final same = _sameDirectives(previous, directives);
          timed('compare_us', compareStart);
          _count('comparisons');
          if (!same) {
            dartGraphChanged = true;
          }
        } else if (directives.isNotEmpty) {
          // With no earlier record, an asset that was dependency-loaded
          // while still missing may hold a stale empty-deps entry. Entries
          // with an expiry reload on the next read on their own; only a
          // permanent (`fixed`) entry leaves the graph stale.
          final depStart = tick();
          _count('dep_lookups');
          depGraph ??= loadDepGraph();
          final recorded = depGraph.assetDeps[id];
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
      final current = _extract(
        entry.value,
        'superseded',
        equivalent: fromBlob ? _state.previousOverlayExtractions[id] : null,
      );
      final Set<String>? previous;
      if (committedDirectives.containsKey(key)) {
        previous = committedDirectives[key];
      } else if (capturedBaselines.containsKey(id)) {
        previous = capturedBaselines[id];
      } else {
        previous = _onDisk(id, current);
      }
      if (previous != null && !_sameDirectives(previous, current.directives)) {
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
