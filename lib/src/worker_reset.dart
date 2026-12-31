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
import 'sync_shadow.dart';
import 'worker_runtime.dart';

part 'worker_reset_delta.dart';
part 'worker_reset_directive_diff.dart';
part 'worker_reset_state.dart';

final _resetTraceEnabled =
    Platform.environment['BUILD_RUNNER_ACCELERATOR_WALL_TRACE'] == '1';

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
  final forceCleanFromPoison =
      state.resolverPoisoned || runtime.resolver.isPoisoned;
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
  final shadowSession = runtime.syncShadow;
  for (final id in changedAssets) {
    final hadRead = runtime.readCache.remove(id) != null;
    final hadPath = runtime.pathCache.remove(id) != null;
    final hadReadable = runtime.readableCache.remove(id);
    if (shadowSession != null && (hadRead || hadPath || hadReadable)) {
      shadowSession.evictedIds.add(id);
    }
  }
  runtime.resolver.model.invalidatePendingFingerprints(changedAssets);
  // The frontend drops the recorded fingerprints for these
  // assets; if a later action relearns one and lands on the same
  // fingerprint (a body-only change), the sent delta must not
  // suppress the re-report.
  for (final id in changedAssets) {
    runtime.sentApiFingerprints.remove(id.toString());
  }
  for (final id in deletedAll) {
    if (runtime.producedOutputs.remove(id) != null) {
      shadowSession?.evictedIds.add(id);
    }
  }
  for (final id in releasedAssets) {
    if (runtime.producedOutputs.remove(id) != null) {
      shadowSession?.evictedIds.add(id);
    }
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
        if (runtime.producedOutputs.remove(id) != null) {
          shadowSession?.evictedIds.add(id);
        }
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

  differ.mark('receipt_end');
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
      forceClearKeys: state.unknownDirectiveKeys,
      supersededContents: pending.supersededContents,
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
