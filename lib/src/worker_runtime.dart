import 'dart:convert';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner/src/build/build_step_impl.dart' show BuildStepImpl;
import 'package:build_runner/src/build/builder_filesystem.dart'
    show BuilderFilesystem;
import 'package:build_runner/src/build/input_tracker.dart' show InputTracker;
import 'package:build_runner/src/build_plan/build_inputs.dart' show BuildInputs;
import 'package:build_runner/src/build_plan/build_packages.dart'
    show BuildPackages;
import 'package:glob/glob.dart';
import 'package:package_config/package_config.dart';

import 'api_fingerprint.dart' show LearnedApiFingerprint;
import 'asset_read_cache.dart';
import 'current_build_runtime.dart';
import 'protocol.dart';
import 'remote_build_step.dart';
import 'resolver_metrics.dart' show workerSummaryMetrics;
import 'resolver_host.dart';
import 'resolver_reads.dart';
import 'sync_shadow.dart';
import 'worker_reset.dart';
import 'worker_resolvers.dart' show WorkerResolversImpl;

typedef SharedPartEncoder = Future<JsonMap> Function(BuildStepImpl, String);
typedef SharedPartStepFactory =
    BuildStepImpl Function(
      AssetId,
      Iterable<AssetId>,
      InputTracker,
      BuilderFilesystem,
      int,
      int,
      Resolvers,
      ResourceManager,
    );

class WorkerTransportState {
  // Last accepted batch visibility hint, scoped to this worker context.
  // Resolver/build resets and nested single builds leave transport state
  // intact. The raw list and its parsed set live in one record so they can
  // never be updated separately and drift apart.
  ({List<String> assets, Set<AssetId> ids})? _batchBlocked;

  List<String>? get batchBlockedAssets => _batchBlocked?.assets;

  // Asset-id dictionary for `asset-id-interning-v1`, scoped to this worker
  // context with the same lifetime as the batch visibility hint above.
  // Initialization clears it; interned messages append to it in place.
  final List<String> assetDictionary = <String>[];

  // Frontend source digests for `asset-digests-v1` (ADR 0054), keyed by
  // asset id string, with the same lifetime as the asset dictionary.
  // Batch messages apply their deltas to it in place, so per-build
  // holders of this map (the builder filesystem) see updates directly.
  final Map<String, String> assetDigests = <String, String>{};

  // Parsed `AssetId` cache for batch blocked-asset hints, keyed by raw id
  // string. Shares the lifetime of `assetDictionary` (cleared only on
  // `resetOnInitialize`). Scoped to the batch path, whose hints are decoded
  // from dictionary indexes, so entries stay bounded by the distinct ids
  // interned in the connection dictionary; ids from earlier hints are
  // retained until initialization even if later hints drop them.
  final Map<String, AssetId> _parsedBatchAssetIds = <String, AssetId>{};

  void resetOnInitialize() {
    _batchBlocked = null;
    assetDictionary.clear();
    assetDigests.clear();
    _parsedBatchAssetIds.clear();
  }

  void applyAssetDigestUpdates(Map<String, String?> updates) {
    for (final entry in updates.entries) {
      final digest = entry.value;
      if (digest == null) {
        assetDigests.remove(entry.key);
      } else {
        assetDigests[entry.key] = digest;
      }
    }
  }

  Set<AssetId> resolveBatchBlockedAssets(List<String> blockedAssets) {
    final current = _batchBlocked;
    if (current != null && identical(current.assets, blockedAssets)) {
      return current.ids;
    }
    final parsed = Set<AssetId>.unmodifiable(
      blockedAssets.map(_parseBatchAssetId),
    );
    _batchBlocked = (assets: blockedAssets, ids: parsed);
    return parsed;
  }

  AssetId _parseBatchAssetId(String raw) =>
      _parsedBatchAssetIds[raw] ??= AssetId.parse(raw);
}

class WorkerRuntime {
  WorkerRuntime(
    this.packageConfig,
    this.resolverProfile, {
    this.sharedPartEncoder,
    this.sharedPartStepFactory,
  }) : resolver = createResolver(packageConfig, resolverProfile) {
    _bindResolverHooks();
  }

  final WorkerTransportState transport = WorkerTransportState();
  final WorkerResetState resetState = WorkerResetState();
  final SyncShadowSession? syncShadow = syncShadowEnabled
      ? SyncShadowSession()
      : null;

  final PackageConfig packageConfig;

  /// `BuildPackages` views by root package. The package config is fixed for
  /// this runtime's lifetime and the views are immutable, so a package the
  /// worker returns to reuses its earlier view, and a first visit derives
  /// its view from the first computed one instead of recomputing the
  /// package graph on every switch.
  late final BuildPackagesViews _buildPackagesViews = BuildPackagesViews(
    packageConfig,
  );

  BuildPackages _buildPackagesFor(String package) =>
      _buildPackagesViews.viewFor(package);

  final ResolverInitializationProfile resolverProfile;
  final SharedPartEncoder? sharedPartEncoder;
  final SharedPartStepFactory? sharedPartStepFactory;

  bool get supportsSharedParts =>
      sharedPartEncoder != null && sharedPartStepFactory != null;
  bool get buildStarted => _buildStarted;
  int get phaseCount => _phaseCount;
  int get lastDepDrainPhase => _lastDepDrainPhase;

  WorkerResolversImpl resolver;
  final ResourceManager resourceManager = ResourceManager();
  final readCache = AssetReadCache();
  final Map<AssetId, String> pathCache = <AssetId, String>{};
  final Set<AssetId> readableCache = <AssetId>{};
  final VisiblePackageAssetsCache visibleAssetsCache =
      VisiblePackageAssetsCache();
  final ResolverDependencyCache resolverDependencyCache =
      ResolverDependencyCache();

  /// Bytes of outputs this worker produced during the current build.
  ///
  /// Source outputs stay in the Rust overlay until the final commit, so they
  /// cannot be re-read from disk after a phase commit; the worker already
  /// holds their bytes from the build results it returned.
  final Map<AssetId, AssetContent> producedOutputs = <AssetId, AssetContent>{};

  /// Dep-graph values already transmitted to Rust, keyed by asset. Entries
  /// are re-sent only when a reset rebuilt them, identified by instance
  /// rather than content.
  final Map<AssetId, Object> sentDepGraphValues = <AssetId, Object>{};

  /// API fingerprints already transmitted to Rust, keyed by asset id
  /// string (ADR 0056).
  final Map<String, LearnedApiFingerprint> sentApiFingerprints =
      <String, LearnedApiFingerprint>{};

  /// Resolver entrypoints recorded by every build action of the current
  /// batch, including nested builds whose results do not join `results`.
  final Set<AssetId> batchResolverEntrypoints = <AssetId>{};

  final Map<(String, String), Builder> builders = <(String, String), Builder>{};
  final Map<(String, String), PostProcessBuilder> postProcessBuilders =
      <(String, String), PostProcessBuilder>{};

  String? currentPackage;
  Map<String, List<Glob>> inputRestrictions = const {};
  late RemoteAssetReaderWriter io;
  late BuildPackages buildPackages;
  late RemoteBuildState buildState;
  late RemoteBuilderFilesystem buildFilesystem;
  bool _buildStarted = false;
  bool retainedOutputGuard = false;
  bool resolverInitialized = false;
  int _phaseCount = 1;

  /// Highest phase at which the dep-load queue was drained in the current
  /// package's phase series. Assets that expired before a phase are
  /// re-loaded by the next library load at any later phase, regardless of
  /// which closure they belong to; running that drain between actions keeps
  /// the reload reads unattributed. Phase numbering restarts for each
  /// package, so this resets whenever the worker switches package.
  int _lastDepDrainPhase = -1;

  /// Starts a new build series for [package].
  Future<void> startBuild(
    String package, {
    required int phaseCount,
    required Map<String, List<String>> inputRestrictions,
  }) async {
    this.inputRestrictions = {
      for (final entry in inputRestrictions.entries)
        entry.key: [for (final pattern in entry.value) Glob(pattern)],
    };
    _phaseCount = phaseCount < 1 ? 1 : phaseCount;
    await _switchToPackage(package, reuseResolverIfHealthy: false);
  }

  /// Switches the active root package while keeping the initialized phase count,
  /// input restrictions, and connection-scoped transport state intact.
  ///
  /// When [preserveState] is true and the current build context is healthy,
  /// retains same-build resolver, cache, overlay, and reset-ledger state and
  /// returns `true`. Otherwise performs the full per-build clear, advances the
  /// reset epoch, and returns `false`.
  Future<bool> setPackage(
    String package, {
    Map<String, String?> assetDigestUpdates = const <String, String?>{},
    bool preserveState = false,
  }) async {
    final poisoned = resetState.resolverPoisoned || resolver.isPoisoned;
    final initialized = _buildStarted || (poisoned && currentPackage != null);
    if (!initialized) {
      throw StateError('set_package requires a completed initialize');
    }
    final nextBuildPackages = _buildPackagesFor(package);
    if (preserveState && _buildStarted && !poisoned) {
      transport.applyAssetDigestUpdates(assetDigestUpdates);
      await resourceManager.disposeAll();
      builders.clear();
      postProcessBuilders.clear();
      // The retained dep graph outlives the switch, but phase numbering
      // restarts for the new package: without this reset the drain guard
      // would skip draining at the new package's lower phases, and the
      // previous package's expired dep loads would be reloaded under the
      // next lease's first action and attributed to it.
      _lastDepDrainPhase = -1;
      syncShadow?.evictedGlobKeys.addAll(visibleAssetsCache.keys);
      visibleAssetsCache.clear();
      batchResolverEntrypoints.clear();
      currentPackage = package;
      buildPackages = nextBuildPackages;
      buildFilesystem.updateBuildPackages(nextBuildPackages);
      return true;
    }
    transport.applyAssetDigestUpdates(assetDigestUpdates);
    await _switchToPackage(
      package,
      reuseResolverIfHealthy: true,
      nextBuildPackages: nextBuildPackages,
    );
    return false;
  }

  Future<void> _switchToPackage(
    String package, {
    required bool reuseResolverIfHealthy,
    BuildPackages? nextBuildPackages,
  }) async {
    final resolvedBuildPackages =
        nextBuildPackages ?? _buildPackagesFor(package);
    final poisoned = resetState.resolverPoisoned || resolver.isPoisoned;
    if (_buildStarted || poisoned) {
      await resourceManager.disposeAll();
      // A poisoned resolver may hold inconsistent analyzer state from a failed
      // reset apply or driver update, so replace it; check before
      // _clearPerBuildState clears the poison flag.
      if (reuseResolverIfHealthy && !poisoned) {
        resolver.reset(clearGraph: true);
      } else {
        _replaceResolver();
      }
      _buildStarted = false;
    }
    currentPackage = package;
    _clearPerBuildState();
    resetState.receivedBaseline.advanceEpoch();
    await _startBuild(nextBuildPackages: resolvedBuildPackages);
  }

  /// Answers an ADR 0056 preflight query: for each unit, reads the
  /// current content through the asset RPC (bypassing per-build
  /// content state, so watch residents answer for the bytes on disk
  /// now), verifies it against the frontend's snapshot digest, and
  /// computes the unit's API fingerprint and direct resolver deps from
  /// that content. Any failure leaves the entry's values null, which
  /// the frontend treats as no evidence.
  Future<Map<String, Object?>> apiFingerprintQuery(
    List<ApiFingerprintQueryEntry> entries,
  ) async {
    // The query's reads (and the dep loads its parses trigger) go
    // through the shared read caches, and this worker goes on to
    // execute the build. Content read here can be newer than the
    // frontend's snapshot: a file edited after the snapshot and
    // restored before the action runs would otherwise leave the
    // temporary bytes cached, and execution would consume content
    // the snapshot never contained while the committed snapshot
    // still matches disk. Restore both caches afterwards so the
    // query leaves no content behind.
    final savedReadCache = Map<AssetId, List<int>>.of(readCache);
    final savedPathCache = Map<AssetId, String>.of(pathCache);
    final savedReadableCache = Set<AssetId>.of(readableCache);
    final savedVisibleAssets = visibleAssetsCache.snapshot();
    // The query is read-only evidence collection: Rust's `evaluate`
    // persists accepted baselines via `learned`, while keeping queried
    // fingerprints in this worker's ledger would leak rejected
    // baselines into the next batch's delta report.
    final savedFingerprintLedger = resolver.model
        .snapshotApiFingerprintLedger();
    // The query is itself the API-cutoff operation: the frontend sends
    // it only for opted-in builds, and the dep walks it triggers must
    // learn the fingerprints it answers with. Learning is otherwise
    // gated to opted-in build actions (ADR 0056), which have not run
    // yet when a preflight query arrives, so enable it for the query
    // and restore the caller's setting afterwards.
    final previousLearning = resolver.model.fingerprintLearningEnabled;
    resolver.model.setFingerprintLearningEnabled(true);
    try {
      return await _apiFingerprintQuery(entries);
    } finally {
      resolver.model.setFingerprintLearningEnabled(previousLearning);
      resolver.model.restoreApiFingerprintLedger(savedFingerprintLedger);
      readCache.removeWhere((id, _) => !savedReadCache.containsKey(id));
      savedReadCache.forEach((id, bytes) {
        if (!identical(readCache[id], bytes)) {
          readCache[id] = bytes;
        }
      });
      pathCache
        ..clear()
        ..addAll(savedPathCache);
      readableCache
        ..removeWhere((id) => !savedReadableCache.contains(id))
        ..addAll(savedReadableCache);
      visibleAssetsCache.restore(savedVisibleAssets);
    }
  }

  static const int _apiFingerprintPrefetchChunkSize = 512;

  Future<Map<String, Object?>> _apiFingerprintQuery(
    List<ApiFingerprintQueryEntry> entries,
  ) async {
    final results = <String, Object?>{};
    final parsedIds = List<AssetId?>.filled(entries.length, null);
    if (_buildStarted) {
      final prefetchIds = <AssetId>[];
      for (var i = 0; i < entries.length; i++) {
        try {
          final id = AssetId.parse(entries[i].asset);
          parsedIds[i] = id;
          prefetchIds.add(id);
        } catch (_) {
          // Preserve per-entry error isolation: malformed asset IDs fail only
          // their own entry in the loop below.
        }
      }
      if (prefetchIds.length >= 2) {
        for (
          var start = 0;
          start < prefetchIds.length;
          start += _apiFingerprintPrefetchChunkSize
        ) {
          final end =
              start + _apiFingerprintPrefetchChunkSize < prefetchIds.length
              ? start + _apiFingerprintPrefetchChunkSize
              : prefetchIds.length;
          await buildFilesystem.readerWriter.prefetchAssets(
            prefetchIds.sublist(start, end),
          );
        }
      }
    }
    for (var i = 0; i < entries.length; i++) {
      final entry = entries[i];
      String? fingerprint;
      List<String>? deps;
      if (_buildStarted) {
        try {
          final id = parsedIds[i] ?? AssetId.parse(entry.asset);
          final read = await buildFilesystem.readerWriter.readContent(id);
          // Snapshot digests are algorithm-tagged (`b3-<hex>`); the
          // fingerprint cache keys on the bare hex.
          final expectedDigest = entry.digest.startsWith('b3-')
              ? entry.digest.substring(3)
              : entry.digest;
          if (read.contentDigest == expectedDigest) {
            final bytes = read.bytes;
            final content = utf8.decode(bytes);
            final hasBom =
                bytes.length >= 3 &&
                bytes[0] == 0xef &&
                bytes[1] == 0xbb &&
                bytes[2] == 0xbf;
            deps = resolver.model
                .preflightUnitDeps(
                  id,
                  content,
                  builderFilesystem: buildFilesystem,
                  phase: _phaseCount,
                  contentDigest: hasBom ? null : expectedDigest,
                )
                .map((dep) => dep.toString())
                .toList();
            // The learned record is usable only when it was learned
            // from exactly these bytes: a file whose decoded content
            // hashes differently than its raw bytes (a leading BOM,
            // which utf8.decode drops) learns a record bound to the
            // re-encoded digest, and returning its fingerprint here
            // would bind it to the snapshot digest it does not
            // describe. Such units stay content-keyed (ADR 0056).
            final learned = resolver.model
                .learnedApiFingerprints()[entry.asset];
            if (learned != null && learned.digest == expectedDigest) {
              fingerprint = learned.fingerprint;
            }
          }
        } catch (_) {
          // Unreadable or undecodable content is simply unavailable.
        }
      }
      results[entry.asset] = <String, Object?>{
        'fingerprint': fingerprint,
        'deps': deps,
      };
    }
    return results;
  }

  /// Ends the previous build and starts the next one with a fresh build
  /// filesystem while retaining Resource identity and reusable read caches only
  /// where current worker semantics allow it.
  ///
  /// Assumes no resolver operation is in flight: IPC dispatch is serialized
  /// and build actions await resolver work before returning. Unapplied pending
  /// resets are discarded safely by [_clearPerBuildState] without awaiting
  /// deferred apply futures.
  Future<void> reset() async {
    if (!_buildStarted &&
        !resetState.resolverPoisoned &&
        !resolver.isPoisoned) {
      return;
    }
    await resourceManager.disposeAll();
    // Recheck poison after disposeAll() completes, before _clearPerBuildState()
    // clears resetState.resolverPoisoned.
    final poisoned = resetState.resolverPoisoned || resolver.isPoisoned;
    if (poisoned) {
      _replaceResolver();
    } else {
      resolver.reset(clearGraph: true);
    }
    _buildStarted = false;
    resetState.clearOverlayExtractions();
    _clearPerBuildState();
    try {
      await _startBuild();
    } catch (_) {
      // Leave buildStarted false and latch poison so a later reset retries
      // with resolver replacement instead of early-returning success.
      resetState.resolverPoisoned = true;
      rethrow;
    }
  }

  /// Reopens the current resolver's analysis model after Rust commits a
  /// source-output phase. A new BuilderFilesystem is required because current
  /// build_runner allows a filesystem to register its content listener once.
  ///
  /// With [incremental], the analyzer's in-memory filesystem and the loaded
  /// library-cycle graph are kept: only [updatedSources] are refreshed and
  /// [deletedSources] evicted, so unchanged sources do not get re-analyzed.
  /// Cache-tree changes are supplied separately and refresh the same caches;
  /// generated Dart files there stay Analyzer-visible like source outputs.
  Future<void> resetResolver({
    Set<AssetId> updatedSources = const <AssetId>{},
    Set<AssetId> deletedSources = const <AssetId>{},
    Set<AssetId> updatedCache = const <AssetId>{},
    Set<AssetId> deletedCache = const <AssetId>{},
    bool incremental = false,
    Map<String, Object?>? overlayBlob,
  }) => runResetResolver(
    runtime: this,
    updatedSources: updatedSources,
    deletedSources: deletedSources,
    updatedCache: updatedCache,
    deletedCache: deletedCache,
    incremental: incremental,
    overlayBlob: overlayBlob,
  );

  Future<void> resetResolverDelta({
    required WorkspaceResetDelta delta,
    required bool incremental,
    required Map<String, Object?> overlayBlob,
  }) => runResetResolverDelta(
    runtime: this,
    delta: delta,
    incremental: incremental,
    overlayBlob: overlayBlob,
  );

  Future<void>? _pendingApplyFuture;

  /// Advances only the action-facing filesystem generation when a reset
  /// arrives; Analyzer synchronization is deferred until the pending reset is
  /// applied.
  void refreshActionFilesystem() {
    syncShadow?.evictedGlobKeys.addAll(visibleAssetsCache.keys);
    visibleAssetsCache.clear();
    _initBuildStateAndFilesystem();
  }

  void _initBuildStateAndFilesystem() {
    buildState = RemoteBuildState(
      buildPackages.packages.keys.toSet(),
      phaseCount: _phaseCount,
      committedContents: producedOutputs,
    );
    buildFilesystem = RemoteBuilderFilesystem(
      buildPackages: buildPackages,
      buildState: buildState,
      readerWriter: io,
      inputRestrictions: inputRestrictions,
      assetDigests: transport.assetDigests,
    );
  }

  Future<void> _beforeResolverUse() {
    io.shadow?.record('resolver');
    return ensureResolverCurrent();
  }

  Future<void> ensureResolverCurrent() {
    final inFlight = _pendingApplyFuture;
    if (inFlight != null) return inFlight;
    if (resolver.isPoisoned) {
      resetState.resolverPoisoned = true;
    }
    if (resetState.pendingReset == null && !resetState.resolverPoisoned) {
      return Future<void>.value();
    }
    io.shadow?.record('resolver');
    return _pendingApplyFuture = applyPendingReset(
      this,
    ).whenComplete(() => _pendingApplyFuture = null);
  }

  /// Restarts the analysis model cleanly after a non-incremental reset,
  /// missing-overlay fallback, workspace delta release, or poisoned recovery.
  ///
  /// Assumes no resolver operation is in flight: IPC dispatch is serialized
  /// and build actions await resolver work before returning. Pending resets
  /// are discarded by the caller before invoking this method.
  Future<void> restartCleanAfterReset() async {
    syncShadow?.evictedGlobKeys.addAll(visibleAssetsCache.keys);
    final poisoned = resetState.resolverPoisoned || resolver.isPoisoned;
    if (poisoned) {
      _replaceResolver();
    } else {
      resolver.reset(clearGraph: true);
    }
    _buildStarted = false;
    try {
      await _startBuild();
    } catch (_) {
      // Leave buildStarted false and latch poison so a later reset retries
      // with resolver replacement instead of early-returning success.
      resetState.resolverPoisoned = true;
      rethrow;
    }
    resetState.clearOverlayExtractions();
  }

  Future<void> restartAnalyzerAfterPendingReset(BuildInputs buildInputs) async {
    _buildStarted = false;
    try {
      await resolver.takeLockAndStartBuild(
        builderFilesystem: buildFilesystem,
        buildInputs: buildInputs,
      );
    } finally {
      _buildStarted = true;
    }
  }

  Future<({Set<AssetId> reads, Set<AssetId> resolverReads})>
  drainPendingDepLoadsForPhase(int phase) async {
    if (phase <= _lastDepDrainPhase) {
      return (reads: const <AssetId>{}, resolverReads: const <AssetId>{});
    }
    // Time the whole drain decision, including the gate scan and any
    // forced reset apply, so summary metrics cover the gated-out path
    // that is the common case after this optimization.
    final timer = workerSummaryMetrics.startTimer();
    var skipped = false;
    try {
      final poisoned = resetState.resolverPoisoned || resolver.isPoisoned;
      if (poisoned) {
        if (!resolver.model.hasDepGraphEntries) {
          skipped = true;
          return (reads: const <AssetId>{}, resolverReads: const <AssetId>{});
        }
        io.shadow?.record('dep_drain');
        await ensureResolverCurrent();
      } else if (resetState.pendingReset != null) {
        if (!resolver.model.hasDepGraphEntries) {
          skipped = true;
          return (reads: const <AssetId>{}, resolverReads: const <AssetId>{});
        }
        if (resolver.model.depLoadDrainTrigger(phase) == null) {
          _lastDepDrainPhase = phase;
          skipped = true;
          return (reads: const <AssetId>{}, resolverReads: const <AssetId>{});
        }
        io.shadow?.record('dep_drain');
        await ensureResolverCurrent();
      }
      _lastDepDrainPhase = phase;
      // Expired dep entries are re-loaded eagerly by the next library load
      // regardless of which closure they belong to. Completing those queued
      // loads first keeps the bookkeeping reads attributable so they can be
      // excluded from this action's recorded reads; the completed deps still
      // reach the exported dep graph.
      final readsBeforeDrain = Set<AssetId>.of(io.observedReads);
      final resolverReadsBeforeDrain = Set<AssetId>.of(
        io.resolverObservedReads,
      );
      final drained = await resolver.model.drainPendingDepLoads(
        builderFilesystem: buildFilesystem,
        phase: phase,
      );
      skipped = !drained;
      return (
        reads: io.observedReads.difference(readsBeforeDrain),
        resolverReads: io.resolverObservedReads.difference(
          resolverReadsBeforeDrain,
        ),
      );
    } finally {
      if (timer != null) {
        workerSummaryMetrics.recordDepDrain(
          timer.elapsedMicroseconds,
          skipped: skipped,
        );
      }
    }
  }

  /// Direct dependency edges the resolver loader has recorded so far.
  ///
  /// Actions that resolve an already-loaded library cycle observe no new IO,
  /// so their dependency edges cannot be recovered from reads alone. The
  /// Rust graph expands resolver entrypoints through this map at dirty-check
  /// time, the same way stock build_runner expands them via
  /// `previousLibraryCycleGraphLoader`. Only the subgraph reachable from
  /// [entrypoints] is serialized: entries for assets this batch never resolved
  /// cannot affect the dirty checks that follow from these entrypoints.
  Map<String, List<String>> encodeDepGraphDelta(Set<AssetId> entrypoints) =>
      resolver.model.encodeDepGraphDelta(entrypoints, sentDepGraphValues);

  /// API fingerprints the dep walk learned that Rust has not been sent
  /// yet (ADR 0056): the delta of dirty learned fingerprints against
  /// [sentApiFingerprints], which is updated in place. Each value binds the
  /// fingerprint to the digest of the content that produced it; units whose
  /// fingerprint is unavailable are sent as null so the frontend drops any
  /// fingerprint it recorded for an earlier content of the same asset.
  Map<String, Object?> encodeApiFingerprintsDelta() {
    final result = <String, Object?>{};
    resolver.model.drainDirtyApiFingerprints((key, value) {
      if (sentApiFingerprints.containsKey(key) &&
          sentApiFingerprints[key] == value) {
        return;
      }
      sentApiFingerprints[key] = value;
      final fingerprint = value.fingerprint;
      result[key] = fingerprint == null
          ? null
          : <String, String>{
              'digest': value.digest,
              'fingerprint': fingerprint,
            };
    });
    return result;
  }

  Future<void> close() async {
    resetState.discardPending();
    if (_buildStarted) {
      await resourceManager.disposeAll();
      resolver.reset();
      _buildStarted = false;
    }
    await resourceManager.beforeExit();
  }

  void _replaceResolver() {
    if (resolverProfile.enabled) resolverProfile.resolverReplacements++;
    resolver.reset();
    resolver = createResolver(packageConfig, resolverProfile);
    _bindResolverHooks();
  }

  void _bindResolverHooks() {
    resolver.onBeforeUse = syncShadowEnabled
        ? _beforeResolverUse
        : ensureResolverCurrent;
    resolver.model.onDriverPoisoned = () {
      resetState.resolverPoisoned = true;
    };
  }

  void _clearPerBuildState() {
    readCache.clear();
    pathCache.clear();
    readableCache.clear();
    visibleAssetsCache.clear();
    syncShadow?.clear();
    resolverDependencyCache.clear();
    producedOutputs.clear();
    resetState.clearForNewBuild();
    sentDepGraphValues.clear();
    sentApiFingerprints.clear();
    // Learned fingerprints are keyed by asset, not by content, so an
    // observation from an earlier build could overwrite a fresher one
    // another worker reported in the meantime. Only this build's own
    // observations may be reported.
    resolver.model.clearLearnedApiFingerprints();
    batchResolverEntrypoints.clear();
    builders.clear();
    postProcessBuilders.clear();
    _lastDepDrainPhase = -1;
  }

  Future<void> _startBuild({BuildPackages? nextBuildPackages}) async {
    visibleAssetsCache.clear();
    final package = currentPackage;
    if (package == null) {
      throw StateError('Worker build started without an initialized package');
    }
    buildPackages = nextBuildPackages ?? _buildPackagesFor(package);
    io = RemoteAssetReaderWriter(
      readCache: readCache,
      readableCache: readableCache,
      pathCache: pathCache,
      visibleAssetsCache: visibleAssetsCache,
      syncShadow: syncShadow,
    );
    _initBuildStateAndFilesystem();
    await resolver.takeLockAndStartBuild(
      builderFilesystem: buildFilesystem,
      buildInputs: cleanBuildInputs(),
    );
    _buildStarted = true;
  }
}
