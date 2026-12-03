part of 'worker_reset.dart';

Future<void> runResetResolverDelta({
  required WorkerRuntime runtime,
  required WorkspaceResetDelta delta,
  required bool incremental,
  required Map<String, Object?> overlayBlob,
}) async {
  final shadowTimer = syncShadowEnabled ? (Stopwatch()..start()) : null;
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
  if (syncShadowEnabled) {
    emitSyncShadow({
      'event': 'reset',
      'epoch': delta.epoch,
      'base': delta.base,
      'target': delta.target,
      'updated': delta.updatedSources.length + delta.updatedCache.length,
      'deleted': delta.deletedSources.length + delta.deletedCache.length,
      'released': delta.releasedSources.length + delta.releasedCache.length,
      'elapsed_us': shadowTimer!.elapsedMicroseconds,
    });
  }
}
