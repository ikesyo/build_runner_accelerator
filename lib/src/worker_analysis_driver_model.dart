import 'dart:async';
import 'dart:collection';
import 'dart:convert';

import 'package:crypto/crypto.dart';

import 'package:analyzer/dart/analysis/results.dart';
import 'package:analyzer/dart/analysis/utilities.dart';
import 'package:analyzer/dart/ast/ast.dart';
// ignore: implementation_imports
import 'package:analyzer/src/clients/build_resolvers/build_resolvers.dart';
import 'package:build/build.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/build_step_impl.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/builder_filesystem.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/asset_deps.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/asset_deps_loader.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/library_cycle_graph_loader.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/phased_asset_deps.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/phased_value.dart';
// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/driver.dart'
    show AnalysisDriver, AnalysisDriverPriority;
// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/file_content_cache.dart';
// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/file_state.dart'
    show FileState, LibraryFileKind;
// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/uri_converter.dart'
    show DriverBasedUriConverter;
// ignore: implementation_imports
import 'package:analyzer/src/util/file_paths.dart' as file_paths;
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/analysis_driver_filesystem.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/analysis_driver_model.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build_plan/build_inputs.dart';
// ignore: implementation_imports
import 'package:build_runner/src/logging/timed_activities.dart';
import 'package:pool/pool.dart';

import 'api_fingerprint.dart';
import 'asset_deps_cache.dart';
import 'blake3.dart';
import 'current_build_runtime.dart';
import 'resolver_directives.dart';
import 'resolver_metrics.dart';

typedef ApiFingerprintLedgerSnapshot = ({
  Map<String, LearnedApiFingerprint> learned,
  Map<String, String> learnedContents,
  Map<String, String> learnedDigests,
  Set<String> dirty,
});

/// Diagnostic snapshot reported to [WorkerAnalysisDriverModel.onDriverUpdateForTesting]
/// after applying a non-empty `changedPaths` set.
typedef DriverUpdateSummary = ({
  bool fastPathEligible,
  bool fellBackToStock,
  int totalChanged,
  int unseenSkipped,
  int unchangedSkipped,
  int batchedCount,
  int stockNotifiedCount,
});

/// Per-instance ledger of API fingerprints learned during dependency walks
/// (ADR 0056), owned by a [WorkerAnalysisDriverModel].
///
/// Keeping the learned map, content/digest memos, and learning flag on an
/// instance rather than on static fields ensures that replacing a resolver or
/// driver model starts with a clean ledger and cannot leak state across
/// instances.
class ApiFingerprintLedger {
  /// Unit fingerprints learned by dep walks on this ledger, keyed by
  /// asset id string (ADR 0056); a null fingerprint marks a unit whose
  /// fingerprint is unavailable. Reported to the frontend with the
  /// build results, delta-encoded against what it already has, like
  /// the dep graph.
  ///
  /// Production mutation must go through [record], [invalidate], [clear], and
  /// [restore] so dirty tracking stays accurate.
  final Map<String, LearnedApiFingerprint> learned =
      <String, LearnedApiFingerprint>{};

  /// Keys whose [learned] entry changed since the last delta drain.
  final Set<String> _dirty = <String>{};

  /// Unmodifiable snapshot of currently dirty keys.
  Set<String> get dirtyKeys => Set<String>.unmodifiable(_dirty);

  /// The exact content instance each asset's learned fingerprint was
  /// computed from, and the content digest recorded alongside it.
  /// Dep walks revisit the same units for every action whose
  /// resolver closure contains them, so relearning on every visit
  /// (a full-content hash plus a store lookup) multiplied the walk's
  /// cost by the action count; these memos reduce repeat visits of
  /// unchanged content to a map probe. Both are cleared with the
  /// learned map at each build boundary (see [clear]), so a
  /// resident worker does not retain the sources of deleted or
  /// renamed files for its whole lifetime.
  final Map<String, String> _learnedContents = <String, String>{};
  final Map<String, String> _learnedDigests = <String, String>{};

  /// Whether dep walks using this ledger record API fingerprints.
  /// Learning is off unless the action being executed opted in to
  /// the API cutoff (ADR 0056): the per-unit hash and store lookup
  /// otherwise tax every build for an opt-in feature, and on large
  /// closures that cost is the walk's dominant term. Set from the
  /// build request at each action's start; actions on one worker
  /// run sequentially, so the flag always matches the action whose
  /// walk is running.
  bool learningEnabled = false;

  /// Forgets what this ledger learned about [ids], whose bytes a
  /// resolver reset updated or deleted: the learning memos and the
  /// learned value itself are cleared, so the stale fingerprint is
  /// neither served from the memo nor re-reported with the next
  /// result. A later walk that loads the unit relearns its
  /// fingerprint from the new bytes. The frontend drops the
  /// recorded fingerprints for the same assets before dispatching
  /// post-reset actions.
  void invalidate(Iterable<AssetId> ids) {
    for (final id in ids) {
      final key = id.toString();
      _learnedContents.remove(key);
      _learnedDigests.remove(key);
      learned.remove(key);
      _dirty.remove(key);
    }
  }

  /// Clears [learned], the learning memos, and dirty keys. Called at each
  /// build start: only the new build's own observations may be reported,
  /// and the memos must not outlive that boundary.
  void clear() {
    learned.clear();
    _learnedContents.clear();
    _learnedDigests.clear();
    _dirty.clear();
  }

  /// Captures a copy of [learned], the content/digest memos, and the dirty
  /// key set so a read-only preflight query can roll back its side effects.
  ApiFingerprintLedgerSnapshot snapshot() => (
    learned: Map<String, LearnedApiFingerprint>.of(learned),
    learnedContents: Map<String, String>.of(_learnedContents),
    learnedDigests: Map<String, String>.of(_learnedDigests),
    dirty: Set<String>.of(_dirty),
  );

  /// Restores [learned], the content/digest memos, and the dirty key set from
  /// [saved].
  void restore(ApiFingerprintLedgerSnapshot saved) {
    learned
      ..clear()
      ..addAll(saved.learned);
    _learnedContents
      ..clear()
      ..addAll(saved.learnedContents);
    _learnedDigests
      ..clear()
      ..addAll(saved.learnedDigests);
    _dirty
      ..clear()
      ..addAll(saved.dirty);
  }

  /// Visits each dirty key currently in [learned] and clears the dirty set.
  void drainDirty(
    void Function(String key, LearnedApiFingerprint value) visit,
  ) {
    if (_dirty.isEmpty) return;
    for (final key in _dirty) {
      final value = learned[key];
      if (value != null) {
        visit(key, value);
      }
    }
    _dirty.clear();
  }

  void _setLearned(String key, LearnedApiFingerprint next) {
    final had = learned.containsKey(key);
    final previous = learned[key];
    learned[key] = next;
    if (!had || previous != next) {
      _dirty.add(key);
    }
  }

  /// Records the API fingerprint of the unit [id] with source
  /// [content] as learned. [parsed] reuses the dep walk's own parse
  /// when it has one; without it the fingerprint [cache] answers, and
  /// parses on a miss. A unit whose learned fingerprint is still in
  /// [learned] for the same content is not relearned: the worker
  /// clears this ledger at each build start, so a cleared entry is
  /// relearned (and re-reported) once per build, never once per walk
  /// visit. [contentDigest], when given, must be the BLAKE3 of this
  /// exact [content] as computed by the caller; it is trusted as
  /// such and shared by every digest use below.
  void record(
    AssetId id,
    String content, {
    required ApiFingerprintCache cache,
    ParseStringResult? parsed,
    String? frontendDigest,
    String? contentDigest,
  }) {
    final key = id.toString();
    // The BLAKE3 of [content], computed at most once per call: a
    // caller that already hashed this exact content instance for its
    // own keying or verification passes the result as [contentDigest]
    // and every use below shares it, instead of each branch
    // re-encoding and re-hashing the full content.
    String? computedDigest = contentDigest;
    String digestOfContent() =>
        computedDigest ??= blake3Hex(utf8.encode(content));
    // The AST-model gate can close mid-process (a misbehaving walk
    // latches it shut), after which every fingerprint is
    // unavailable. A memo hit must not serve a value learned before
    // the gate closed: report the unavailable marker so the
    // frontend drops the fingerprint it recorded earlier.
    if (!cache.modelSupported) {
      if (identical(_learnedContents[key], content) &&
          learned[key]?.fingerprint == null) {
        return;
      }
      final digest = digestOfContent();
      _learnedContents[key] = content;
      _learnedDigests[key] = digest;
      _setLearned(key, (digest: digest, fingerprint: null));
      return;
    }
    if (identical(_learnedContents[key], content) && learned.containsKey(key)) {
      return;
    }
    // With a frontend-supplied digest (`asset-digests-v1`, ADR 0054)
    // the persistent cache answers by digest alone: the digest is
    // the BLAKE3 of the snapshot bytes the walk just read, so a hit
    // needs neither the content hash nor a parse. The memos are
    // cleared at each build boundary, so without this path the first
    // visit of every build rehashes the full content of every unit
    // in the closure. A miss falls through to learning from content;
    // the entry it stores is keyed by that same digest.
    if (frontendDigest != null) {
      // The digest memo may only answer for the very bytes it was
      // learned from: when preflight initialized this worker, an
      // edit landing before the action's walk can hand the walk
      // newer content under the same snapshot digest, and accepting
      // the memo would report the earlier fingerprint as evidence
      // about bytes it was never computed from.
      if (_learnedDigests[key] == frontendDigest &&
          learned.containsKey(key) &&
          _learnedContents[key] == content) {
        return;
      }
      final entry = cache.lookupEntry(frontendDigest, package: id.package);
      if (entry != null && digestOfContent() == frontendDigest) {
        // Bind the cached fingerprint only to bytes that hash to the
        // frontend digest: a phased read can serve content newer than
        // the snapshot the digest describes (a mid-build edit), and
        // reporting the digest for those bytes would let a later
        // preflight treat the fingerprint as evidence about content
        // it was never computed from. The verification runs once
        // per asset per build; the memo above covers later visits.
        _learnedContents[key] = content;
        _learnedDigests[key] = frontendDigest;
        _setLearned(key, (
          digest: frontendDigest,
          fingerprint: entry.fingerprint,
        ));
        return;
      }
    }
    final digest = digestOfContent();
    _learnedContents[key] = content;
    if (_learnedDigests[key] == digest && learned.containsKey(key)) {
      return;
    }
    _learnedDigests[key] = digest;
    _setLearned(key, (
      digest: digest,
      fingerprint: parsed != null
          ? cache.fingerprintForParse(digest, parsed, package: id.package)
          : cache.fingerprintFor(digest, content, package: id.package),
    ));
  }
}

/// An [AnalysisDriverModel] whose lock and library-cycle graph are owned by
/// the worker, so a resolver reset between Rust phases can keep the loaded
/// dependency graph instead of re-walking every known asset.
///
/// Source file dependencies cannot change during a build, and generated-file
/// entries in the graph are phase-scoped `PhasedValue`s which expire and
/// reload on their own, so keeping the graph across an in-build phase commit
/// is safe.
class WorkerAnalysisDriverModel extends AnalysisDriverModel {
  static const int _reverseReachabilityMaxDirty = 64;
  static const int _reverseReachabilityMaxVisited = 8192;

  /// Test-only override for the reverse-reachability visited cap.
  int debugReverseReachabilityMaxVisited = _reverseReachabilityMaxVisited;

  final _workerPool = Pool(1);
  PoolResource? _workerLock;

  final LibraryCycleGraphLoader _workerGraphLoader = LibraryCycleGraphLoader();
  final ApiFingerprintLedger _fingerprintLedger = ApiFingerprintLedger();

  /// Mirror of the latest [ExpiringValue] loaded into [_workerGraphLoader] per
  /// asset, maintained by [_CachingAssetDepsLoader.load] and cleared alongside
  /// [_workerGraphLoader.clear].
  final Map<AssetId, ExpiringValue<AssetDeps>> _depGraphMirror =
      <AssetId, ExpiringValue<AssetDeps>>{};

  /// Dirty subset of [_depGraphMirror] not yet transmitted as reachable.
  final Map<AssetId, ExpiringValue<AssetDeps>> _dirtyDepGraph =
      <AssetId, ExpiringValue<AssetDeps>>{};

  /// Reverse adjacency index over [_depGraphMirror]: dep -> parents.
  final Map<AssetId, Set<AssetId>> _depGraphParents = <AssetId, Set<AssetId>>{};

  bool get hasDepGraphEntries => _depGraphMirror.isNotEmpty;

  void _recordLoadedDeps(AssetId id, ExpiringValue<AssetDeps> lastValue) {
    final previous = _depGraphMirror[id];
    if (previous != null) {
      for (final oldDep in previous.value.deps) {
        final parents = _depGraphParents[oldDep];
        if (parents != null) {
          parents.remove(id);
          if (parents.isEmpty) _depGraphParents.remove(oldDep);
        }
      }
    }
    _depGraphMirror[id] = lastValue;
    _dirtyDepGraph[id] = lastValue;
    for (final dep in lastValue.value.deps) {
      (_depGraphParents[dep] ??= <AssetId>{}).add(id);
    }
  }

  bool _driverPoisoned = false;

  /// Whether a previous driver-update failure left the underlying analysis
  /// driver in a potentially partially mutated state.
  ///
  /// Once poisoned, this model refuses further driver updates until the
  /// owning resolver and driver are replaced.
  bool get isPoisoned => _driverPoisoned;

  /// Callback invoked when a failed driver update poisons this model, allowing
  /// [WorkerRuntime] to latch its own `resolverPoisoned` recovery boundary.
  void Function()? onDriverPoisoned;

  /// Test-only hook invoked immediately before each direct `FileState.refresh`
  /// in the batched invalidation path (used for fault-injection tests).
  void Function(String path, int index)? debugBeforeBatchFileRefresh;

  /// Test-only switch that forces every driver update through the full
  /// unfiltered stock `changeFile` + `applyPendingFileChanges` path (used by
  /// retained stock-versus-optimized differential tests).
  bool debugForceStockFileChanges = false;

  /// Test-only observer invoked after applying a non-empty `changedPaths` set.
  void Function(DriverUpdateSummary summary)? onDriverUpdateForTesting;

  void _poisonDriver() {
    _driverPoisoned = true;
    onDriverPoisoned?.call();
  }

  @override
  Future<void> takeLockAndStartBuild({
    required BuilderFilesystem builderFilesystem,
    required BuildInputs buildInputs,
  }) async {
    _workerLock = await _workerPool.request();
    try {
      filesystem.startBuild(
        builderFilesystem: builderFilesystem,
        buildInputs: buildInputs,
      );
    } catch (_) {
      _workerLock?.release();
      _workerLock = null;
      rethrow;
    }
  }

  /// Clears build state and frees the lock taken by [takeLockAndStartBuild].
  ///
  /// With [clearGraph] false the loaded library-cycle graph is kept.
  void endBuildAndUnlock({bool clearGraph = true}) {
    if (clearGraph) {
      _workerGraphLoader.clear();
      _depGraphMirror.clear();
      _dirtyDepGraph.clear();
      _depGraphParents.clear();
    }
    _workerLock?.release();
    _workerLock = null;
  }

  @override
  PhasedAssetDeps phasedAssetDeps() => _workerGraphLoader.phasedAssetDeps();

  /// Unit fingerprints the dep walk has learned for this driver model
  /// (ADR 0056), keyed by asset id string; a null fingerprint marks
  /// a unit whose fingerprint is unavailable. Owned by this instance's
  /// [ApiFingerprintLedger].
  Map<String, LearnedApiFingerprint> learnedApiFingerprints() =>
      _fingerprintLedger.learned;

  /// Clears the learned fingerprints and the learning memos on this
  /// instance's [ApiFingerprintLedger] at a build boundary (see
  /// [ApiFingerprintLedger.clear]).
  void clearLearnedApiFingerprints() => _fingerprintLedger.clear();

  /// Captures a snapshot of this instance's [ApiFingerprintLedger]
  /// (see [ApiFingerprintLedger.snapshot]).
  ApiFingerprintLedgerSnapshot snapshotApiFingerprintLedger() =>
      _fingerprintLedger.snapshot();

  /// Restores this instance's [ApiFingerprintLedger] from [saved]
  /// (see [ApiFingerprintLedger.restore]).
  void restoreApiFingerprintLedger(ApiFingerprintLedgerSnapshot saved) =>
      _fingerprintLedger.restore(saved);

  /// Enables or disables API fingerprint learning for subsequent
  /// dep walks on this driver model (see
  /// [ApiFingerprintLedger.learningEnabled]).
  void setFingerprintLearningEnabled(bool enabled) =>
      _fingerprintLedger.learningEnabled = enabled;

  /// Whether API fingerprint learning is currently enabled on this
  /// driver model (see [setFingerprintLearningEnabled]).
  bool get fingerprintLearningEnabled => _fingerprintLedger.learningEnabled;

  /// Invalidates all fingerprint state for [ids], whose bytes a
  /// resolver reset updated or deleted (see
  /// [ApiFingerprintLedger.invalidate]).
  void invalidatePendingFingerprints(Iterable<AssetId> ids) =>
      _fingerprintLedger.invalidate(ids);

  /// Visits each dirty API fingerprint entry on this instance's
  /// [ApiFingerprintLedger] and clears its dirty set.
  void drainDirtyApiFingerprints(
    void Function(String key, LearnedApiFingerprint value) visit,
  ) => _fingerprintLedger.drainDirty(visit);

  /// Selects a trigger asset for [drainPendingDepLoads] at [phase], or returns
  /// `null` when no loaded asset entry has expired before [phase].
  ///
  /// Scans the mirror's last values: a phased value's expiry is its last
  /// value's expiry, so this avoids copying the loader's whole dep map.
  /// Prefers a non-expired leaf (last value has empty deps), then any
  /// non-expired entry, then the first expired entry, early-exiting once both
  /// an expired entry and a non-expired leaf are known.
  AssetId? depLoadDrainTrigger(int phase) {
    var hasExpired = false;
    AssetId? nonExpiredLeaf;
    AssetId? nonExpired;
    AssetId? firstExpired;
    for (final entry in _depGraphMirror.entries) {
      final value = entry.value;
      final expiresAfter = value.expiresAfter;
      if (expiresAfter != null && expiresAfter < phase) {
        hasExpired = true;
        firstExpired ??= entry.key;
      } else {
        nonExpired ??= entry.key;
        if (nonExpiredLeaf == null && value.value.deps.isEmpty) {
          nonExpiredLeaf = entry.key;
        }
      }
      if (hasExpired && nonExpiredLeaf != null) {
        return nonExpiredLeaf;
      }
    }
    if (!hasExpired) return null;
    return nonExpiredLeaf ?? nonExpired ?? firstExpired;
  }

  /// Completes dep loads queued for [phase] or earlier.
  ///
  /// An expired `PhasedValue.unavailable` entry is queued in the loader's
  /// `_idsToLoad` and is re-loaded eagerly by the next `_load` at a late
  /// enough phase, under whichever action happens to run it. Draining the
  /// queue before the action's own resolver work lets the caller subtract
  /// those bookkeeping reload reads from the action's observed reads; the
  /// completed deps still reach the dep graph exported for
  /// dependency-based invalidation. Fingerprint learning is suspended for
  /// the drain: these are bookkeeping loads, so they must not learn under
  /// whatever action's opt-in happens to be active.
  /// Returns whether a drain actually ran (false when gated out because
  /// no entry expired before [phase]).
  Future<bool> drainPendingDepLoads({
    required BuilderFilesystem builderFilesystem,
    required int phase,
  }) async {
    final id = depLoadDrainTrigger(phase);
    if (id == null) return false;
    final loader = _CachingAssetDepsLoader(
      builderFilesystem,
      phase,
      filesystem,
      _fingerprintLedger,
      onLoadedDeps: _recordLoadedDeps,
    );
    final wasEnabled = _fingerprintLedger.learningEnabled;
    _fingerprintLedger.learningEnabled = false;
    try {
      await _workerGraphLoader.libraryCycleGraphOf(loader, id);
    } finally {
      _fingerprintLedger.learningEnabled = wasEnabled;
    }
    return true;
  }

  /// Encodes dirty dep-graph entries reachable from [entrypoints] whose value
  /// is not identical to [sentDepGraphValues], updating both in place.
  ///
  /// Unreachable dirty entries remain dirty so a later batch or outer action
  /// whose entrypoints reach them still transmits their edges.
  Map<String, List<String>> encodeDepGraphDelta(
    Set<AssetId> entrypoints,
    Map<AssetId, Object> sentDepGraphValues,
  ) {
    if (_dirtyDepGraph.isEmpty || entrypoints.isEmpty) {
      return <String, List<String>>{};
    }
    final result = <String, List<String>>{};
    var reverseExamined = 0;
    if (_dirtyDepGraph.length <= _reverseReachabilityMaxDirty) {
      final reachableDirty = <AssetId>[];
      var fellBack = false;
      for (final id in _dirtyDepGraph.keys) {
        final (reachable, visited) = _isReachableReverse(id, entrypoints);
        reverseExamined += visited;
        if (reachable == null) {
          fellBack = true;
          break;
        }
        if (reachable) {
          reachableDirty.add(id);
        }
      }
      if (!fellBack) {
        for (final id in reachableDirty) {
          final value = _dirtyDepGraph.remove(id)!;
          if (identical(sentDepGraphValues[id], value)) continue;
          sentDepGraphValues[id] = value;
          // Empty dep lists are serialized too: the Rust merge replaces edges
          // per key, and skipping the record would leave stale edges behind.
          result[id.toString()] = <String>[
            for (final dep in value.value.deps) dep.toString(),
          ];
        }
        if (workerSummaryMetrics.enabled) {
          workerSummaryMetrics.recordDepGraphDelta(
            examined: reverseExamined,
            emitted: result.length,
          );
        }
        return result;
      }
    }

    // Forward walk from entrypoints over the mirror (no BuiltMap copy).
    final visited = <AssetId>{};
    final pending = entrypoints.toList();
    while (pending.isNotEmpty) {
      final id = pending.removeLast();
      if (!visited.add(id)) continue;
      final value = _depGraphMirror[id];
      if (value == null) continue;
      final deps = value.value.deps;
      final dirtyValue = _dirtyDepGraph.remove(id);
      if (dirtyValue != null &&
          !identical(sentDepGraphValues[id], dirtyValue)) {
        sentDepGraphValues[id] = dirtyValue;
        result[id.toString()] = <String>[
          for (final dep in deps) dep.toString(),
        ];
      }
      pending.addAll(deps);
    }
    if (workerSummaryMetrics.enabled) {
      workerSummaryMetrics.recordDepGraphDelta(
        examined: reverseExamined + visited.length,
        emitted: result.length,
      );
    }
    return result;
  }

  /// Returns whether [start] is reachable from [entrypoints] via
  /// [_depGraphParents] (`true`), ancestors are exhausted without matching
  /// (`false`), or the BFS exceeds the visited cap (`null`), together with
  /// the number of nodes visited.
  (bool?, int) _isReachableReverse(AssetId start, Set<AssetId> entrypoints) {
    if (entrypoints.contains(start)) return (true, 1);
    final visited = <AssetId>{start};
    final queue = Queue<AssetId>()..add(start);
    while (queue.isNotEmpty) {
      final current = queue.removeFirst();
      final parents = _depGraphParents[current];
      if (parents == null) continue;
      for (final parent in parents) {
        if (entrypoints.contains(parent)) return (true, visited.length + 1);
        if (!visited.add(parent)) continue;
        if (visited.length > debugReverseReachabilityMaxVisited) {
          return (null, visited.length);
        }
        queue.add(parent);
      }
    }
    return (false, visited.length);
  }

  /// Computes the direct resolver deps of [id] from explicit [content]
  /// for an ADR 0056 preflight query. The caller read the content
  /// itself, so no build filesystem state is consulted for the unit;
  /// the loader records the unit's API fingerprint as a side effect,
  /// exactly as a dep-walk load would. When [contentDigest] is given, it
  /// must be the bare BLAKE3 hex of this exact [content], allowing the
  /// deps cache and fingerprint ledger to reuse the normal digest key.
  List<AssetId> preflightUnitDeps(
    AssetId id,
    String content, {
    required BuilderFilesystem builderFilesystem,
    required int phase,
    String? contentDigest,
  }) {
    final loader = _CachingAssetDepsLoader(
      builderFilesystem,
      phase,
      filesystem,
      _fingerprintLedger,
    );
    return loader.depsForContent(id, content, contentDigest: contentDigest);
  }

  /// The transitive library closure of [entrypoint] at [buildStep]'s phase,
  /// for the cold-analysis startup gate (ADR 0066).
  ///
  /// This is the same walk [updateDriver] performs for a transitive resolve,
  /// with the same loader, so moving it before the gate neither changes the
  /// action's observed reads nor its fingerprint learning; the following
  /// [updateDriver] walk is then served from the loaded graph. Like that
  /// walk, it runs outside the driver pool: a read may build an earlier-phase
  /// output whose action resolves, and the graph loader admits that nested
  /// walk because it runs at an earlier phase.
  Future<Iterable<AssetId>> resolverClosureOf(
    BuildStepImpl buildStep,
    AssetId entrypoint,
  ) => TimedActivity.resolve.runAsync(() async {
    final nodeLoader = _CachingAssetDepsLoader(
      buildStep.buildFilesystem,
      buildStep.phase,
      filesystem,
      _fingerprintLedger,
      onLoadedDeps: _recordLoadedDeps,
    );
    final walkTimer = resolverActionMetrics.startTimer();
    final summaryWalkTimer = workerSummaryMetrics.startTimer();
    final deps = await _workerGraphLoader.transitiveDepsOf(
      nodeLoader,
      entrypoint,
    );
    resolverActionMetrics.stopTimer(ActionMetric.cycleGraphWalkUs, walkTimer);
    if (summaryWalkTimer != null) {
      workerSummaryMetrics.recordCycleGraphWalk(
        summaryWalkTimer.elapsedMicroseconds,
      );
    }
    return deps;
  });

  @override
  Future<void> updateDriver({
    required Future<void> Function(
      Future<void> Function(AnalysisDriverForPackageBuild),
    )
    withDriver,
    required BuildStepImpl buildStep,
    required AssetId entrypoint,
    required bool transitive,
  }) async {
    if (_driverPoisoned) {
      throw StateError('Analysis driver is poisoned by a failed update');
    }
    if (transitive) {
      await TimedActivity.resolve.runAsync(() async {
        final nodeLoader = _CachingAssetDepsLoader(
          buildStep.buildFilesystem,
          buildStep.phase,
          filesystem,
          _fingerprintLedger,
          onLoadedDeps: _recordLoadedDeps,
        );
        buildStep.inputTracker.addResolverEntrypoint(entrypoint);
        final walkTimer = resolverActionMetrics.startTimer();
        final summaryWalkTimer = workerSummaryMetrics.startTimer();
        await _workerGraphLoader.libraryCycleGraphOf(nodeLoader, entrypoint);
        resolverActionMetrics.stopTimer(
          ActionMetric.cycleGraphWalkUs,
          walkTimer,
        );
        if (summaryWalkTimer != null) {
          workerSummaryMetrics.recordCycleGraphWalk(
            summaryWalkTimer.elapsedMicroseconds,
          );
        }
      });
    } else {
      buildStep.inputTracker.add(entrypoint);
      await buildStep.canRead(entrypoint, track: false);
    }

    await withDriver((driver) async {
      if (_driverPoisoned) {
        throw StateError('Analysis driver is poisoned by a failed update');
      }
      final metricsEnabled = resolverActionMetrics.enabled;
      final prePhaseChangedCount = metricsEnabled
          ? filesystem.changedPaths.length
          : 0;
      await TimedActivity.resolve.runAsync(() async {
        final phaseTimer = resolverActionMetrics.startTimer();
        filesystem.phase = buildStep.phase;
        resolverActionMetrics.stopTimer(
          ActionMetric.filesystemPhaseSyncUs,
          phaseTimer,
        );
      });

      if (filesystem.changedPaths.isNotEmpty) {
        final changedPaths = filesystem.changedPaths.toList();
        if (metricsEnabled) {
          final total = changedPaths.length;
          resolverActionMetrics.add(ActionMetric.changedPathsTotal, total);
          final fromPhase = total - prePhaseChangedCount;
          if (fromPhase > 0) {
            resolverActionMetrics.add(
              ActionMetric.changedPathsFromPhaseSync,
              fromPhase,
            );
          }
        }
        filesystem.clearChangedPaths();

        final DriverUpdateSummary summary;
        try {
          summary = await _applyDriverFileChanges(
            driver,
            changedPaths,
            metricsEnabled: metricsEnabled,
          );
        } catch (_) {
          _poisonDriver();
          rethrow;
        }
        onDriverUpdateForTesting?.call(summary);
      }
    });
  }

  /// Applies [changedPaths] to [driver].
  ///
  /// Fast-path eligibility is established before either skip filtering or
  /// batching by inspecting the underlying [AnalysisDriver] directly:
  /// - the session's `uriConverter` unwraps to an [AnalysisDriver] whose
  ///   `resourceProvider` is this model's [filesystem];
  /// - the driver has no pending file changes, no `addedFiles`, no
  ///   `priorityFiles`, and `workPriority == AnalysisDriverPriority.nothing`.
  ///
  /// Serialized driver access is enforced by `BuildResolver`'s single-slot
  /// `_driverPool`; the worker never registers `addedFiles` or `priorityFiles`
  /// and never schedules background error production (so omitting
  /// `_lastProducedSignatures` / `_lastProducedDiagnosticIds` removal on the
  /// first K - 1 batched paths is benign). Any unsupported driver shape, busy
  /// driver state, or unexpected discrepancy between `fsState` and
  /// `knownFilePaths` / URI eligibility falls back conservatively to forwarding
  /// the full unfiltered [changedPaths] through stock `changeFile` +
  /// `applyPendingFileChanges`.
  ///
  /// Skip decisions consult `fsState.getExistingFromPath(path)` (`FileState`
  /// `exists` and `contentHash`) directly instead of maintaining a duplicate
  /// observation map on `FileContentCache`, avoiding per-read wrapper overhead,
  /// unbounded path retention across package switches, and pre-refresh cache
  /// drift.
  ///
  /// Stock `AnalysisDriver._applyPendingFileChanges` runs
  /// `_removePotentiallyAffectedLibraries` per changed path, which becomes
  /// O(K * (N + E)) when K newly visible generated parts all sit in an
  /// N-library cycle with E reverse-reference edges (also re-evicting the same
  /// library URIs and formatting the full URI set for the analyzer log ring K
  /// times). When multiple relevant Dart paths change together on an eligible
  /// idle driver, collect `affected` and evict `libraryContext` / library
  /// cycles once in O(K + N + E), refresh the first K - 1 `FileState`s
  /// directly, and route the final path through `driver.changeFile` +
  /// `applyPendingFileChanges` so private driver caches
  /// (`_resolvedLibraryCache`, `_priorityResults`) and the session are updated
  /// through the driver's own path.
  ///
  /// Any exception after `filesystem.changedPaths` is cleared poisons this
  /// model via [_poisonDriver] so neither the current step nor later resets or
  /// package switches can reuse a partially updated driver.
  Future<DriverUpdateSummary> _applyDriverFileChanges(
    AnalysisDriverForPackageBuild driver,
    List<String> changedPaths, {
    required bool metricsEnabled,
  }) async {
    final internalDriver = debugForceStockFileChanges
        ? null
        : _eligibleInternalDriver(driver);
    if (internalDriver == null) {
      await _applyStockDriverFileChanges(driver, changedPaths);
      return (
        fastPathEligible: false,
        fellBackToStock: true,
        totalChanged: changedPaths.length,
        unseenSkipped: 0,
        unchangedSkipped: 0,
        batchedCount: 0,
        stockNotifiedCount: changedPaths.length,
      );
    }

    final fsState = internalDriver.fsState;
    final pathContext = internalDriver.resourceProvider.pathContext;
    final relevantPaths = <String>[];
    var unseenSkipped = 0;
    var unchangedSkipped = 0;
    var newlyVisible = 0;
    var visibilityLost = 0;
    var contentChanged = 0;
    var unexpectedDiscrepancy = false;

    for (final path in changedPaths) {
      final existing = fsState.getExistingFromPath(path);
      if (existing == null) {
        if (fsState.knownFilePaths.contains(path)) {
          // Path is known to the driver without an active FileState (e.g.
          // evicted externally): fall back conservatively to stock replay.
          unexpectedDiscrepancy = true;
          break;
        }
        unseenSkipped++;
        continue;
      }
      if (!fsState.knownFilePaths.contains(path) ||
          !fsState.hasUri(path) ||
          !file_paths.isDart(pathContext, path)) {
        unexpectedDiscrepancy = true;
        break;
      }
      final current = filesystem.get(path);
      if (existing.exists == current.exists &&
          existing.contentHash == current.contentHash) {
        unchangedSkipped++;
        continue;
      }
      if (!existing.exists && current.exists) {
        newlyVisible++;
      } else if (existing.exists && !current.exists) {
        visibilityLost++;
      } else {
        contentChanged++;
      }
      relevantPaths.add(path);
    }

    if (unexpectedDiscrepancy) {
      await _applyStockDriverFileChanges(driver, changedPaths);
      return (
        fastPathEligible: true,
        fellBackToStock: true,
        totalChanged: changedPaths.length,
        unseenSkipped: 0,
        unchangedSkipped: 0,
        batchedCount: 0,
        stockNotifiedCount: changedPaths.length,
      );
    }

    if (metricsEnabled) {
      if (unseenSkipped > 0) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsUnseen,
          unseenSkipped,
        );
      }
      if (unchangedSkipped > 0) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsUnchanged,
          unchangedSkipped,
        );
      }
      final totalSkipped = unseenSkipped + unchangedSkipped;
      if (totalSkipped > 0) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsSkipped,
          totalSkipped,
        );
      }
      if (newlyVisible > 0) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsNewlyVisible,
          newlyVisible,
        );
      }
      if (visibilityLost > 0) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsVisibilityLost,
          visibilityLost,
        );
      }
      if (contentChanged > 0) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsContentChanged,
          contentChanged,
        );
      }
    }

    if (relevantPaths.isEmpty) {
      return (
        fastPathEligible: true,
        fellBackToStock: false,
        totalChanged: changedPaths.length,
        unseenSkipped: unseenSkipped,
        unchangedSkipped: unchangedSkipped,
        batchedCount: 0,
        stockNotifiedCount: 0,
      );
    }

    if (relevantPaths.length >= 2) {
      if (metricsEnabled) {
        resolverActionMetrics.add(
          ActionMetric.changedPathsBatched,
          relevantPaths.length,
        );
      }
      final pendingTimer = resolverActionMetrics.startTimer();
      await TimedActivity.analyze.runAsync(() async {
        final affected = <FileState>{};
        for (final path in relevantPaths) {
          fsState.collectAffected(path, affected);
        }
        if (affected.isNotEmpty) {
          final removedKeys = <String>{};
          internalDriver.libraryContext.remove(affected, removedKeys);
          for (final file in affected) {
            final kind = file.kind;
            if (kind is LibraryFileKind) {
              kind.disposeLibraryCycle();
            }
          }
        }
        for (final path in relevantPaths) {
          fsState
              .getExistingFromPath(path)
              ?.kind
              .library
              ?.invalidateDiagnosticsBundleKey();
        }
        for (var i = 0; i < relevantPaths.length - 1; i++) {
          final path = relevantPaths[i];
          debugBeforeBatchFileRefresh?.call(path, i);
          final file = fsState.getExistingFromPath(path);
          if (file == null) {
            throw StateError(
              'Expected FileState for batched path $path during refresh',
            );
          }
          file.refresh();
        }
        driver.changeFile(relevantPaths.last);
        await driver.applyPendingFileChanges();
      });
      resolverActionMetrics.stopTimer(
        ActionMetric.applyPendingChangesUs,
        pendingTimer,
      );
      return (
        fastPathEligible: true,
        fellBackToStock: false,
        totalChanged: changedPaths.length,
        unseenSkipped: unseenSkipped,
        unchangedSkipped: unchangedSkipped,
        batchedCount: relevantPaths.length,
        stockNotifiedCount: 0,
      );
    }

    await _applyStockDriverFileChanges(driver, relevantPaths);
    return (
      fastPathEligible: true,
      fellBackToStock: false,
      totalChanged: changedPaths.length,
      unseenSkipped: unseenSkipped,
      unchangedSkipped: unchangedSkipped,
      batchedCount: 0,
      stockNotifiedCount: relevantPaths.length,
    );
  }

  Future<void> _applyStockDriverFileChanges(
    AnalysisDriverForPackageBuild driver,
    List<String> paths,
  ) async {
    final changeFileTimer = resolverActionMetrics.startTimer();
    for (final path in paths) {
      driver.changeFile(path);
    }
    resolverActionMetrics.stopTimer(
      ActionMetric.applyPendingChangeFileUs,
      changeFileTimer,
    );
    final pendingTimer = resolverActionMetrics.startTimer();
    await TimedActivity.analyze.runAsync(driver.applyPendingFileChanges);
    resolverActionMetrics.stopTimer(
      ActionMetric.applyPendingChangesUs,
      pendingTimer,
    );
  }

  AnalysisDriver? _eligibleInternalDriver(
    AnalysisDriverForPackageBuild driver,
  ) {
    final internalDriver = _unwrapAnalysisDriver(driver);
    if (internalDriver == null) return null;
    if (!identical(internalDriver.resourceProvider, filesystem)) return null;
    if (internalDriver.hasPendingFileChanges) return null;
    if (internalDriver.addedFiles.isNotEmpty) return null;
    if (internalDriver.priorityFiles.isNotEmpty) return null;
    if (internalDriver.workPriority != AnalysisDriverPriority.nothing) {
      return null;
    }
    return internalDriver;
  }

  static AnalysisDriver? _unwrapAnalysisDriver(
    AnalysisDriverForPackageBuild driver,
  ) {
    final converter = driver.currentSession.uriConverter;
    return converter is DriverBasedUriConverter ? converter.driver : null;
  }
}

/// Counts dep loads so the breakdown can show how many assets the
/// first `libraryCycleGraphOf` walk covers, and serves parse results
/// through the shared content-keyed [AssetDepsCache].
///
/// The parent `AssetDepsLoader` keeps its filesystem in a private field, so
/// this loader re-implements `load`: it reads the phased content the same
/// way, then resolves each value's [AssetDeps] from the cache or by parsing
/// — mirroring the parent `_parse` exactly — while preserving each value's
/// `expiresAfter` phase. Caching by content is safe under phases because the
/// deps for a given content never change; the phase semantics live in the
/// `ExpiringValue` wrapper, not in the deps.
class _CachingAssetDepsLoader extends AssetDepsLoader {
  _CachingAssetDepsLoader(
    BuilderFilesystem filesystem,
    int phase,
    this._contentCache,
    this._fingerprintLedger, {
    void Function(AssetId id, ExpiringValue<AssetDeps> lastValue)? onLoadedDeps,
  }) : _filesystem = filesystem,
       _onLoadedDeps = onLoadedDeps,
       super(filesystem, phase);

  static const _ignoredSchemes = ['dart', 'dart-ext'];

  final BuilderFilesystem _filesystem;

  /// The driver's `AnalysisDriverFilesystem` as a [FileContentCache]: its
  /// `_data` entries already carry the md5 `contentHash` paid for during
  /// `contentOf`, letting dep lookups skip a second hash over the source.
  final FileContentCache? _contentCache;

  final ApiFingerprintLedger _fingerprintLedger;
  final void Function(AssetId id, ExpiringValue<AssetDeps> lastValue)?
  _onLoadedDeps;

  // Lazy: the first action pays the directory stat once; disabled via
  // `BUILD_RUNNER_ACCELERATOR_DEP_CACHE=0` stays `null`.
  static final AssetDepsCache? _cache = AssetDepsCache.shared();

  // Lazy like [_cache]; disabled by the same environment variable.
  static final ApiFingerprintCache? _fingerprintCache =
      ApiFingerprintCache.shared();

  /// Records the API fingerprint of the unit [id] with source
  /// [content] on [_fingerprintLedger] when learning is enabled.
  void _learnApiFingerprint(
    AssetId id,
    String content, {
    ParseStringResult? parsed,
    String? frontendDigest,
    String? contentDigest,
  }) {
    if (!_fingerprintLedger.learningEnabled) return;
    final cache = _fingerprintCache;
    if (cache == null) return;
    _fingerprintLedger.record(
      id,
      content,
      cache: cache,
      parsed: parsed,
      frontendDigest: frontendDigest,
      contentDigest: contentDigest,
    );
  }

  @override
  Future<PhasedValue<AssetDeps>> load(AssetId id) async {
    resolverActionMetrics.add(ActionMetric.cycleGraphFileLoads);
    // With a frontend-supplied digest (`asset-digests-v1`, ADR 0054) the
    // content-keyed deps cache can answer for the snapshot content
    // without parsing or hashing it here. `readPhased` below still runs:
    // it is also the Analyzer's content feed, so skipping it would leave
    // the driver without the library's content after a resolver reset.
    final filesystem = _filesystem;
    final cache = _cache;
    String? frontendDigest;
    AssetDeps? digestHit;
    if (filesystem is RemoteBuilderFilesystem && cache != null) {
      frontendDigest = filesystem.frontendDigestFor(id);
      if (frontendDigest != null) {
        digestHit = cache.lookup(cache.keyForDigest(id, frontendDigest));
        if (digestHit != null) {
          resolverActionMetrics
            ..add(ActionMetric.depParseCacheHits)
            ..add(ActionMetric.depDigestLoads);
        }
      }
    }
    final traceLoads =
        resolverActionMetrics.enabled && resolverActionMetrics.traceEnabled;
    final readCacheHits = traceLoads
        ? resolverActionMetrics[ActionMetric.ipcReadCacheHits]
        : 0;
    final readRpcCalls = traceLoads
        ? resolverActionMetrics[ActionMetric.ipcReadCalls]
        : 0;
    final readTimer = resolverActionMetrics.startTimer();
    final content = await _filesystem.readPhased(phase, id);
    resolverActionMetrics.stopTimer(ActionMetric.depReadPhasedUs, readTimer);
    if (traceLoads) {
      final fc = _contentCache?.get(id.asPath);
      resolverActionMetrics.depLoads.add({
        'asset': id.toString(),
        'phase': phase,
        'content_hash': content.values.last.value.isEmpty
            ? null
            : fc?.exists == true &&
                  identical(fc!.content, content.values.last.value)
            ? fc.contentHash
            : md5.convert(utf8.encode(content.values.last.value)).toString(),
        'expires_after': content.expiresAfter,
        'read_cache_hits':
            resolverActionMetrics[ActionMetric.ipcReadCacheHits] -
            readCacheHits,
        'read_rpc_calls':
            resolverActionMetrics[ActionMetric.ipcReadCalls] - readRpcCalls,
      });
    }
    if (digestHit != null && content.isComplete) {
      // The cached deps describe exactly the content `readPhased` just
      // fed to the Analyzer, and a source asset's deps never change
      // during a build, so the value is fixed. Prefetching the revealed
      // deps mirrors the slow path below.
      final text = content.values.last.value;
      final contentDigest =
          _fingerprintLedger.learningEnabled &&
              _fingerprintCache != null &&
              filesystem is RemoteBuilderFilesystem
          ? filesystem.readerWriter.digestOfAnalyzerText(id, text)
          : null;
      _learnApiFingerprint(
        id,
        text,
        frontendDigest: frontendDigest,
        contentDigest: contentDigest,
      );
      if (filesystem is RemoteBuilderFilesystem) {
        await filesystem.prefetchDepReads(digestHit.deps);
      }
      final fixed = PhasedValue.fixed(digestHit);
      _onLoadedDeps?.call(id, fixed.values.last);
      return fixed;
    }
    // On the first build the frontend has no digest for newly discovered
    // dependencies. Use the same immutable bytes as collectResolverReads so
    // the next build can hit the BLAKE3 key without a second parse.
    final text = content.values.last.value;
    final snapshotDigest =
        content.isComplete &&
            filesystem is RemoteBuilderFilesystem &&
            (cache != null || frontendDigest != null)
        ? filesystem.readerWriter.digestOfAnalyzerText(id, text)
        : null;
    final lastDigest =
        snapshotDigest ??
        (frontendDigest != null && content.isComplete
            ? blake3Hex(utf8.encode(text))
            : null);
    final result = PhasedValue<AssetDeps>((b) {
      for (final expiring in content.values) {
        b.values.add(
          ExpiringValue<AssetDeps>(
            // An incomplete read carries expiring placeholder values
            // (an empty string for an asset unreadable in that phase),
            // which are not the snapshot bytes the frontend digest
            // describes; only a complete read may use it, mirroring
            // the digest fast path above.
            _depsFor(
              id,
              expiring.value,
              frontendDigest: content.isComplete ? frontendDigest : null,
              contentDigest:
                  identical(expiring.value, content.values.last.value)
                  ? lastDigest
                  : null,
            ),
            expiresAfter: expiring.expiresAfter,
          ),
        );
      }
    });
    // Warm the frontend-digest key so later workers and builds can take
    // the fast path above: store only when the digest computed here over
    // the content actually read equals the frontend's, keeping every
    // stored entry bound to bytes a worker hashed itself. A nonempty
    // last value needs no store here: `_depsFor` already stored its
    // deps under that same digest key (or found them there). Only an
    // empty last value, whose `_depsFor` early-returns without
    // storing, is warmed here.
    if (frontendDigest != null && cache != null && result.isComplete) {
      if (lastDigest == frontendDigest && content.values.last.value.isEmpty) {
        cache.store(cache.keyForDigest(id, frontendDigest), result.lastValue);
      }
    }
    // Batch-resolve the deps this file just revealed so the walk's upcoming
    // readPhased calls hit the shared read/readable caches warmed by a single
    // `resolve_assets` round-trip per dep frontier instead of a
    // `can_read` + `read` pair per asset. Unavailable values hold no deps to
    // read yet, so only complete results are prefetched.
    if (result.isComplete && filesystem is RemoteBuilderFilesystem) {
      await filesystem.prefetchDepReads(result.lastValue.deps);
    }
    _onLoadedDeps?.call(id, result.values.last);
    return result;
  }

  /// Runs the content-keyed deps computation for explicit [content]
  /// (ADR 0056 preflight); see
  /// [WorkerAnalysisDriverModel.preflightUnitDeps].
  List<AssetId> depsForContent(
    AssetId id,
    String content, {
    String? contentDigest,
  }) => _depsFor(id, content, contentDigest: contentDigest).deps.toList();

  AssetDeps _depsFor(
    AssetId id,
    String content, {
    String? frontendDigest,
    String? contentDigest,
  }) {
    if (content.isEmpty) {
      // A unit that became empty still has a current fingerprint (or
      // an unavailable marker); learning it replaces the fingerprint
      // of its previous, nonempty content.
      _learnApiFingerprint(
        id,
        content,
        frontendDigest: frontendDigest,
        contentDigest: contentDigest,
      );
      return AssetDeps.empty;
    }
    final cache = _cache;
    if (cache == null) {
      final (deps, parsed) = _parseWithResult(id, content);
      _learnApiFingerprint(
        id,
        content,
        parsed: parsed,
        frontendDigest: frontendDigest,
        contentDigest: contentDigest,
      );
      return deps;
    }
    final timer = resolverActionMetrics.startTimer();
    // A caller-supplied [contentDigest] (the BLAKE3 of this exact
    // content, computed by `load` for its frontend-digest check)
    // forms the digest key directly. Otherwise, `readPhased` just
    // stored this exact `content` string instance in the driver
    // filesystem's `_data` along with its md5 `contentHash`; when the
    // FileContent lookup provably returns that same instance, the
    // digest key skips re-hashing ~8KB of source. Otherwise fall back
    // to hashing.
    final fc = _contentCache?.get(id.asPath);
    final key = contentDigest != null
        ? cache.keyForDigest(id, contentDigest)
        : fc != null && fc.exists && identical(fc.content, content)
        ? cache.keyForDigest(id, fc.contentHash)
        : cache.keyFor(id, content);
    final hit = cache.lookup(key);
    if (hit != null) {
      resolverActionMetrics
        ..add(ActionMetric.depParseCacheHits)
        ..stopTimer(ActionMetric.depParseCacheUs, timer);
      _learnApiFingerprint(
        id,
        content,
        frontendDigest: frontendDigest,
        contentDigest: contentDigest,
      );
      return hit;
    }
    resolverActionMetrics.add(ActionMetric.depParseCacheMisses);
    final parseTimer = resolverActionMetrics.startTimer();
    final (deps, parsed) = _parseWithResult(id, content);
    resolverActionMetrics.stopTimer(ActionMetric.depParseUs, parseTimer);
    cache.store(key, deps);
    _learnApiFingerprint(
      id,
      content,
      parsed: parsed,
      frontendDigest: frontendDigest,
      contentDigest: contentDigest,
    );
    resolverActionMetrics.stopTimer(ActionMetric.depParseCacheUs, timer);
    return deps;
  }

  // The API fingerprint needs declarations, so share a full parse with
  // the ledger when learning. Otherwise, only the directive AST is needed.
  // Both paths use the package's language version when known.
  (AssetDeps, ParseStringResult?) _parseWithResult(AssetId id, String content) {
    final features = apiFingerprintFeatureSet(id.package);
    final result = _fingerprintLedger.learningEnabled
        ? parseString(
            content: content,
            featureSet: features,
            throwIfDiagnostics: false,
          )
        : null;
    final directives =
        result?.unit.directives ??
        parseResolverDirectives(content, featureSet: features);
    final depsNodeBuilder = AssetDepsBuilder();
    for (final directive in directives) {
      if (directive is! UriBasedDirective) continue;
      final uri = directive.uri.stringValue;
      if (uri == null) continue;
      final parsedUri = Uri.parse(uri);
      if (_ignoredSchemes.any(parsedUri.isScheme)) continue;
      depsNodeBuilder.deps.add(AssetId.resolve(parsedUri, from: id));
    }
    return (depsNodeBuilder.build(), result);
  }
}
