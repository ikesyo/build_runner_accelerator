part of 'worker_reset.dart';

class PendingResolverReset {
  final Set<AssetId> updated = <AssetId>{};
  final Set<AssetId> deleted = <AssetId>{};
  bool fromBlob = false;
  int receipts = 0;

  /// Contents of updates that a later reset in the same pending window
  /// superseded with a deletion, captured from the filesystem generation
  /// the update produced. The apply-time diff compares them against the
  /// baseline so a superseded directive change still clears the graph,
  /// even though the asset itself is gone by then.
  final Map<AssetId, AssetContent> supersededContents =
      <AssetId, AssetContent>{};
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
