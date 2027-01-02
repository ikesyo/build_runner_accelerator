import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:build/build.dart';
import 'package:build_runner/src/io/asset_finder.dart' show AssetFinder;
import 'package:build_runner/src/io/asset_path_provider.dart'
    show AssetPathProvider;
import 'package:build_runner/src/io/filesystem.dart' show IoFilesystem;
import 'package:build_runner/src/io/reader_writer.dart' show ReaderWriter;
import 'package:crypto/crypto.dart';
import 'package:glob/glob.dart';
import 'package:path/path.dart' as p;

import 'asset_read_cache.dart';
import 'protocol.dart';
import 'resolver_metrics.dart';
import 'sync_shadow.dart';

/// Zone key carrying the token of the action that opened a
/// resolver read scope, so recordings on that asynchronous call
/// chain are attributed to the resolver channel (ADR 0056). A zone
/// value follows one call chain only, which keeps concurrent
/// builder reads unattributed, and the token stops matching as
/// soon as a nested action becomes active, so a build triggered
/// from inside a resolver call starts unattributed.
final Object _resolverReadZoneKey = Object();

typedef VisibleAssetsCacheKey = ({String package, int phase, bool postProcess});

typedef VisiblePackageAssetsSnapshot = ({
  Map<VisibleAssetsCacheKey, VisiblePackageAssetsEntry> entries,
  Set<VisibleAssetsCacheKey> declined,
  Map<VisibleAssetsCacheKey, int> findCalls,
});

/// Phase-visible package-relative paths returned by `list_visible_assets`.
/// Both lists are sorted in UTF-16 (`String.compareTo`) order so local glob
/// evaluation can binary-search literal prefixes and preserve stock
/// `[sources..., generated...]` order.
class VisiblePackageAssetsEntry {
  const VisiblePackageAssetsEntry({
    required this.blockedAssets,
    required this.sources,
    required this.generated,
  });

  final Set<AssetId> blockedAssets;
  final List<String> sources;
  final List<String> generated;
}

/// Worker-local cache of phase-visible package asset listings.
///
/// Entries are valid only for the same `(package, phase, postProcess)` and the
/// same `blockedAssets` set instance, and are cleared on every
/// `reset_resolver`, `reset`, and build start.
class VisiblePackageAssetsCache {
  final Map<VisibleAssetsCacheKey, VisiblePackageAssetsEntry> _entries =
      <VisibleAssetsCacheKey, VisiblePackageAssetsEntry>{};
  final Set<VisibleAssetsCacheKey> _declined = <VisibleAssetsCacheKey>{};
  final Map<VisibleAssetsCacheKey, int> _findCalls =
      <VisibleAssetsCacheKey, int>{};

  VisiblePackageAssetsEntry? lookup(
    VisibleAssetsCacheKey key,
    Set<AssetId> blockedAssets,
  ) {
    final entry = _entries[key];
    if (entry == null || !identical(entry.blockedAssets, blockedAssets)) {
      return null;
    }
    return entry;
  }

  bool isDeclined(VisibleAssetsCacheKey key) => _declined.contains(key);

  int recordFindCall(VisibleAssetsCacheKey key) {
    final next = (_findCalls[key] ?? 0) + 1;
    _findCalls[key] = next;
    return next;
  }

  void put(VisibleAssetsCacheKey key, VisiblePackageAssetsEntry entry) {
    _entries[key] = entry;
  }

  void markDeclined(VisibleAssetsCacheKey key) {
    _declined.add(key);
  }

  Iterable<VisibleAssetsCacheKey> get keys => _entries.keys;

  void clear() {
    _entries.clear();
    _declined.clear();
    _findCalls.clear();
  }

  VisiblePackageAssetsSnapshot snapshot() => (
    entries: Map<VisibleAssetsCacheKey, VisiblePackageAssetsEntry>.of(_entries),
    declined: Set<VisibleAssetsCacheKey>.of(_declined),
    findCalls: Map<VisibleAssetsCacheKey, int>.of(_findCalls),
  );

  void restore(VisiblePackageAssetsSnapshot saved) {
    _entries
      ..clear()
      ..addAll(saved.entries);
    _declined
      ..clear()
      ..addAll(saved.declined);
    _findCalls
      ..clear()
      ..addAll(saved.findCalls);
  }
}

/// Mutable per-action state behind the long-lived current build_runner
/// [ReaderWriter]. The Rust side processes a worker's batch sequentially, so
/// changing the action view between requests is safe and lets the same
/// [BuilderFilesystem] remain attached to the resolver's analysis model.
class _RemoteActionState {
  _RemoteActionState({
    this.rpc,
    this.package = '',
    this.primaryInput,
    Set<AssetId>? blockedAssets,
    this.preferGlobCache = false,
  }) : blockedAssets = blockedAssets ?? <AssetId>{};

  final RpcSession? rpc;
  final String package;
  final AssetId? primaryInput;
  final Set<AssetId> blockedAssets;
  final bool preferGlobCache;
  final Map<AssetId, Uint8List> outputs = <AssetId, Uint8List>{};
  final Set<AssetId> observedReads = <AssetId>{};
  final Set<AssetId> resolverObservedReads = <AssetId>{};
  final Set<AssetId> observedGlobResults = <AssetId>{};
  final Map<ObservedGlob, List<AssetId>> observedGlobMembers = {};
  final Set<ObservedGlob> observedGlobs = <ObservedGlob>{};
}

class _RemoteIoState {
  _RemoteIoState({
    required this.readCache,
    required this.readableCache,
    required this.pathCache,
    required this.visibleAssetsCache,
    this.syncShadow,
  });

  SyncShadowAction? shadow;
  final SyncShadowSession? syncShadow;
  final AssetReadCache readCache;
  final Map<AssetId, String> pathCache;
  final Set<AssetId> readableCache;
  final VisiblePackageAssetsCache visibleAssetsCache;
  final List<_RemoteActionState> _actions = <_RemoteActionState>[];
  final _RemoteActionState _idle = _RemoteActionState();

  void beginAction({
    required RpcSession rpc,
    required String package,
    required AssetId? primaryInput,
    required Set<AssetId> blockedAssets,
    bool preferGlobCache = false,
  }) {
    _actions.add(
      _RemoteActionState(
        rpc: rpc,
        package: package,
        primaryInput: primaryInput,
        blockedAssets: blockedAssets,
        preferGlobCache: preferGlobCache,
      ),
    );
  }

  void endAction() {
    if (_actions.isEmpty) throw StateError('Remote IO is idle');
    _actions.removeLast();
  }

  bool get hasActiveAction => _actions.isNotEmpty;

  _RemoteActionState get _current => _actions.isEmpty ? _idle : _actions.last;

  RpcSession get activeRpc {
    if (_actions.isEmpty) throw StateError('Remote IO is idle');
    return _actions.last.rpc!;
  }

  String get package => _current.package;
  AssetId? get primaryInput => _current.primaryInput;
  bool get preferGlobCache => _current.preferGlobCache;
  Set<AssetId> get blockedAssets => _current.blockedAssets;
  Map<AssetId, Uint8List> get outputs => _current.outputs;
  Set<AssetId> get observedReads => _current.observedReads;
  Set<AssetId> get resolverObservedReads => _current.resolverObservedReads;
  Set<AssetId> get observedGlobResults => _current.observedGlobResults;
  Map<ObservedGlob, List<AssetId>> get observedGlobMembers =>
      _current.observedGlobMembers;
  Set<ObservedGlob> get observedGlobs => _current.observedGlobs;

  /// Identifies the action a resolver read scope belongs to: the
  /// active action state, or the idle sentinel while idle.
  Object get attributionToken => _current;

  /// Records a read of [id] with the current attribution: resolver
  /// loads land in [resolverObservedReads], direct builder reads in
  /// [observedReads]. Attribution follows the asynchronous call chain
  /// via zone value so concurrent builder reads and nested actions
  /// stay properly isolated (ADR 0056).
  void recordRead(AssetId id) {
    if (Zone.current[_resolverReadZoneKey] == attributionToken) {
      resolverObservedReads.add(id);
    } else {
      observedReads.add(id);
    }
  }
}

/// Batch dep-read resolution over the `resolve_assets` RPC. Disable with
/// `BUILD_RUNNER_ACCELERATOR_DEP_PREFETCH=0`.
final bool _depPrefetchEnabled =
    Platform.environment['BUILD_RUNNER_ACCELERATOR_DEP_PREFETCH'] != '0';

/// Phase-visible package listing cache over `list_visible_assets`. Disable with
/// `BUILD_RUNNER_ACCELERATOR_GLOB_CACHE=0`.
final bool _globCacheEnabled =
    Platform.environment['BUILD_RUNNER_ACCELERATOR_GLOB_CACHE'] != '0';

/// A current build_runner [ReaderWriter] whose file operations are served by
/// the Rust frontend through the existing asset RPC protocol.
class RemoteAssetReaderWriter extends ReaderWriter {
  factory RemoteAssetReaderWriter({
    required AssetReadCache readCache,
    required Set<AssetId> readableCache,
    Map<AssetId, String>? pathCache,
    VisiblePackageAssetsCache? visibleAssetsCache,
    SyncShadowSession? syncShadow,
  }) => RemoteAssetReaderWriter._(
    _RemoteIoState(
      readCache: readCache,
      readableCache: readableCache,
      pathCache: pathCache ?? <AssetId, String>{},
      visibleAssetsCache: visibleAssetsCache ?? VisiblePackageAssetsCache(),
      syncShadow: syncShadow,
    ),
  );

  RemoteAssetReaderWriter._(this._state)
    : super.using(
        assetFinder: _RemoteAssetFinder(_state),
        assetPathProvider: const _RemoteAssetPathProvider(),
        filesystem: IoFilesystem(),
      );

  final _RemoteIoState _state;

  SyncShadowAction? get shadow => _state.shadow;
  set shadow(SyncShadowAction? value) => _state.shadow = value;

  Map<AssetId, Uint8List> get outputs => _state.outputs;
  Set<AssetId> get observedReads => _state.observedReads;
  Set<AssetId> get resolverObservedReads => _state.resolverObservedReads;

  /// Enters [read] with resolver read attribution (ADR 0056) via a zone value
  /// covering its asynchronous call chain.
  T readAsResolver<T>(T Function() read) => runZoned(
    read,
    zoneValues: {_resolverReadZoneKey: _state.attributionToken},
  );

  /// Asynchronous alias for [readAsResolver].
  Future<T> runAsResolver<T>(Future<T> Function() body) => readAsResolver(body);

  Set<AssetId> get observedGlobResults => _state.observedGlobResults;
  Map<ObservedGlob, List<AssetId>> get observedGlobMembers =>
      _state.observedGlobMembers;
  Set<ObservedGlob> get observedGlobs => _state.observedGlobs;

  void beginAction({
    required RpcSession rpc,
    required String package,
    required AssetId? primaryInput,
    required Set<AssetId> blockedAssets,
    bool preferGlobCache = false,
  }) => _state.beginAction(
    rpc: rpc,
    package: package,
    primaryInput: primaryInput,
    blockedAssets: blockedAssets,
    preferGlobCache: preferGlobCache,
  );

  void endAction() => _state.endAction();

  String? digestOfAnalyzerText(AssetId id, String text) =>
      _state.readCache.contentFor(id)?.digestOfAnalyzerText(text);

  /// Batch-resolves [ids] through the `resolve_assets` RPC and warms the
  /// shared read/readable caches with the results, so the dep-walk's
  /// subsequent [canRead]/[readAsBytes] calls hit cache instead of paying a
  /// `can_read` + `read` round-trip plus a sequential file read per asset.
  ///
  /// Only assets the frontend resolves positively are cached; negative or
  /// malformed entries stay uncached so every failure replays sequentially.
  Future<void> prefetchAssets(
    Iterable<AssetId> ids, {
    SyncShadowAction? batchShadow,
  }) async {
    if (!_depPrefetchEnabled ||
        !_state.hasActiveAction ||
        // Post-process actions gate every non-input read before the caches,
        // so a prefetched entry would never be observed anyway.
        _state.primaryInput != null) {
      return;
    }
    final timer = resolverActionMetrics.startTimer();
    final requestIds = <String>[];
    final idsByKey = <String, AssetId>{};
    for (final id in ids) {
      final key = id.toString();
      if (idsByKey.containsKey(key) ||
          _state.outputs.containsKey(id) ||
          _isBlocked(id) ||
          _state.readCache.containsKey(id) ||
          _state.pathCache.containsKey(id) ||
          _state.readableCache.contains(id)) {
        continue;
      }
      idsByKey[key] = id;
      requestIds.add(key);
    }
    if (requestIds.isEmpty) return;
    batchShadow?.record('prefetch');
    JsonMap response;
    try {
      response = await _state.activeRpc.call(
        'resolve_assets',
        <String, dynamic>{'assets': requestIds},
      );
    } on Object {
      // A batch failure must not break the build: every candidate stays
      // uncached and takes the sequential `can_read`/`read` path as usual.
      return;
    }
    if (timer != null) {
      resolverActionMetrics
        ..add(ActionMetric.ipcResolveAssetsCalls)
        ..stopTimer(ActionMetric.ipcResolveAssetsUs, timer);
    }
    final entries = response['assets'];
    if (entries is! List || entries.length != requestIds.length) return;
    final payload = response['bytes'];
    final bytes = payload is Uint8List ? payload : null;
    for (var index = 0; index < entries.length; index++) {
      final entry = entries[index];
      if (entry is! Map) continue;
      final id = idsByKey[requestIds[index]]!;
      final status = entry['status'];
      if (status == 'path') {
        final path = entry['path'];
        if (path is! String || path.isEmpty) continue;
        // Defer disk I/O until readContent actually needs the bytes so
        // unread batch inputs pay neither file reads nor extra memory.
        _state.pathCache[id] = path;
        _state.readableCache.add(id);
        resolverActionMetrics.add(ActionMetric.depPrefetchAssets);
      } else if (status == 'bytes') {
        final offset = entry['offset'];
        final length = entry['length'];
        final payloadBytes = bytes;
        if (payloadBytes == null ||
            offset is! int ||
            length is! int ||
            offset < 0 ||
            length < 0 ||
            offset + length > payloadBytes.length) {
          continue;
        }
        // Copy only this asset's slice so cached entries do not pin the whole
        // resolve_assets response buffer.
        _state.readCache.putOwned(
          id,
          payloadBytes.sublist(offset, offset + length),
        );
        _state.pathCache.remove(id);
        _state.readableCache.add(id);
        resolverActionMetrics.add(ActionMetric.depPrefetchAssets);
      }
    }
    resolverActionMetrics.stopTimer(ActionMetric.depPrefetchUs, timer);
  }

  @override
  Future<bool> canRead(
    AssetId id, {
    bool inArtifactTree = false,
    bool hidden = false,
  }) async {
    _state.recordRead(id);
    final primaryInput = _state.primaryInput;
    if (primaryInput != null && id != primaryInput) return false;
    if (_state.outputs.containsKey(id)) return true;
    if (_isBlocked(id)) return false;
    if (_state.readCache.containsKey(id) ||
        _state.pathCache.containsKey(id) ||
        _state.readableCache.contains(id)) {
      if (primaryInput == null) _state.shadow?.record('cached_read');
      resolverActionMetrics.add(ActionMetric.ipcCanReadCacheHits);
      return true;
    }
    if (primaryInput == null &&
        _state.shadow != null &&
        (_state.syncShadow?.evictedIds.contains(id) ?? false)) {
      _state.shadow!.record('cached_read');
    }
    final timer = resolverActionMetrics.startTimer();
    if (resolverActionMetrics.enabled && resolverActionMetrics.traceEnabled) {
      resolverActionMetrics.canReadAssets.add(id.toString());
    }
    final response = await _state.activeRpc.call('can_read', <String, dynamic>{
      'asset': id.toString(),
    });
    if (timer != null) {
      resolverActionMetrics
        ..add(ActionMetric.ipcCanReadCalls)
        ..stopTimer(ActionMetric.ipcCanReadUs, timer);
    }
    final value = response['value'] == true;
    if (value) {
      _state.readableCache.add(id);
      final path = response['path'];
      if (path is String && path.isNotEmpty) {
        _state.pathCache[id] = path;
      }
    }
    return value;
  }

  @override
  Future<Digest> digest(
    AssetId id, {
    bool inArtifactTree = false,
    bool hidden = false,
  }) async => (await readContent(id)).digestFor(id);

  @override
  Stream<AssetId> findAssets(Glob glob) =>
      assetFinder.find(glob, package: _state.package);

  @override
  Future<List<int>> readAsBytes(
    AssetId id, {
    bool inArtifactTree = false,
    bool hidden = false,
  }) async =>
      // Typed copy: same mutation isolation as a boxed list copy without
      // the per-element boxing; stock disk reads also return Uint8List.
      Uint8List.fromList((await readContent(id)).bytes);

  /// Synchronous visibility check mirroring [readContent]'s action-local gates
  /// without recording a read or issuing an RPC.
  bool isVisibleToCurrentAction(AssetId id) {
    final primaryInput = _state.primaryInput;
    if (primaryInput != null && id != primaryInput) return false;
    if (_state.outputs.containsKey(id)) return true;
    if (_isBlocked(id)) return false;
    return true;
  }

  /// Internal immutable snapshot for collectors, decoding and hashing. Uses
  /// the same visibility and read tracking path as public builder reads.
  Future<AssetReadContent> readContent(AssetId id) async {
    _state.recordRead(id);
    final primaryInput = _state.primaryInput;
    if (primaryInput != null && id != primaryInput) {
      throw AssetNotFoundException(id);
    }
    final local = _state.outputs[id];
    if (local != null) return AssetReadContent(local);
    if (_isBlocked(id)) throw AssetNotFoundException(id);
    final cached = _state.readCache.contentFor(id);
    if (cached != null) {
      if (primaryInput == null) _state.shadow?.record('cached_read');
      resolverActionMetrics.add(ActionMetric.ipcReadCacheHits);
      return cached;
    }
    final cachedPath = _state.pathCache[id];
    if (cachedPath != null) {
      if (primaryInput == null) _state.shadow?.record('cached_read');
      try {
        final bytes = File(cachedPath).readAsBytesSync();
        _state.pathCache.remove(id);
        resolverActionMetrics.add(ActionMetric.ipcReadCacheHits);
        return _state.readCache.putOwned(id, bytes);
      } on FileSystemException {
        _state.pathCache.remove(id);
        _state.readableCache.remove(id);
        throw AssetNotFoundException(id);
      }
    }
    if (primaryInput == null &&
        _state.shadow != null &&
        (_state.syncShadow?.evictedIds.contains(id) ?? false)) {
      _state.shadow!.record('cached_read');
    }
    try {
      final timer = resolverActionMetrics.startTimer();
      final response = await _state.activeRpc.call('read', <String, dynamic>{
        'asset': id.toString(),
      });
      if (timer != null) {
        resolverActionMetrics
          ..add(ActionMetric.ipcReadCalls)
          ..stopTimer(ActionMetric.ipcReadUs, timer);
      }
      // The frontend answers disk-backed assets with their absolute path so
      // the worker reads them directly; only in-memory overlay values arrive
      // as binary payloads.
      final path = response['path'];
      if (path is String) {
        final bytes = File(path).readAsBytesSync();
        _state.pathCache.remove(id);
        return _state.readCache.putOwned(id, bytes);
      }
      final rawBytes = response['bytes'];
      if (rawBytes is! List) {
        throw const FormatException('Asset read response bytes must be a list');
      }
      final bytes = rawBytes is Uint8List
          ? rawBytes
          : Uint8List.fromList(List<int>.from(rawBytes));
      resolverActionMetrics.add(ActionMetric.ipcReadBytes, bytes.length);
      _state.pathCache.remove(id);
      return _state.readCache.putOwned(id, bytes);
    } on StateError catch (error) {
      if (error.message.toString().contains('asset not found')) {
        throw AssetNotFoundException(id);
      }
      rethrow;
    } on FileSystemException {
      throw AssetNotFoundException(id);
    }
  }

  @override
  Future<String> readAsString(
    AssetId id, {
    Encoding encoding = utf8,
    bool inArtifactTree = false,
    bool hidden = false,
  }) async => encoding.decode((await readContent(id)).bytes);

  @override
  Future<void> writeAsBytes(
    AssetId id,
    List<int> bytes, {
    bool inArtifactTree = false,
    bool hidden = false,
  }) async {
    _state.outputs[id] = Uint8List.fromList(bytes);
  }

  @override
  Future<void> writeAsString(
    AssetId id,
    String contents, {
    Encoding encoding = utf8,
    bool inArtifactTree = false,
    bool hidden = false,
  }) => writeAsBytes(
    id,
    encoding.encode(contents),
    inArtifactTree: inArtifactTree,
  );

  bool _isBlocked(AssetId id) => _state.blockedAssets.contains(id);
}

class _RemoteAssetFinder implements AssetFinder {
  _RemoteAssetFinder(this._state);

  final _RemoteIoState _state;

  @override
  Stream<AssetId> find(Glob glob, {required String package}) async* {
    final observed = ObservedGlob(package: package, pattern: glob.pattern);
    _state.observedGlobs.add(observed);
    final members =
        await _tryFindLocally(glob, package) ??
        await _findViaRpc(glob, package);
    _state.observedGlobMembers[observed] = members;
    for (final id in members) {
      // Rust applies phase visibility and existence checks before returning
      // glob results. Reuse that positive answer just like a successful
      // can_read. The normal read path still fetches bytes and tracks reads;
      // phase/reset deltas invalidate this cache in the worker runtime.
      _state.readableCache.add(id);
      _state.observedGlobResults.add(id);
      yield id;
    }
  }

  Future<List<AssetId>?> _tryFindLocally(Glob glob, String package) async {
    if (!_globCacheEnabled ||
        _state.primaryInput != null ||
        _state.activeRpc.postProcess ||
        !_isSimplePosixGlob(glob.pattern)) {
      return null;
    }
    final key = (
      package: package,
      phase: _state.activeRpc.phase,
      postProcess: false,
    );
    final cache = _state.visibleAssetsCache;
    final blockedAssets = _state.blockedAssets;
    var entry = cache.lookup(key, blockedAssets);
    if (entry != null) {
      _state.shadow?.record('glob');
      resolverActionMetrics.add(ActionMetric.ipcFindAssetsCacheHits);
      return _matchVisiblePackagePaths(entry, package, glob);
    }
    if (_state.shadow != null &&
        (_state.syncShadow?.evictedGlobKeys.contains(key) ?? false)) {
      _state.shadow!.record('glob');
    }
    if (cache.isDeclined(key)) return null;
    final calls = cache.recordFindCall(key);
    if (!_state.preferGlobCache && calls < 2) return null;

    final timer = resolverActionMetrics.startTimer();
    JsonMap response;
    try {
      response = await _state.activeRpc.call(
        'list_visible_assets',
        <String, dynamic>{'package': package},
      );
    } on Object {
      // Lazy/filtered builds and oversized responses decline package-wide
      // listing; remember the decline for this phase so subsequent globs go
      // directly to `find_assets` without retrying.
      cache.markDeclined(key);
      return null;
    }
    if (timer != null) {
      resolverActionMetrics
        ..add(ActionMetric.ipcListVisibleAssetsCalls)
        ..stopTimer(ActionMetric.ipcListVisibleAssetsUs, timer);
    }
    List<String>? parseStrings(Object? raw) {
      if (raw is! List) return null;
      final out = <String>[];
      for (final item in raw) {
        if (item is! String) return null;
        out.add(item);
      }
      return out;
    }

    final sources = parseStrings(response['sources']);
    final generated = parseStrings(response['generated']);
    if (sources == null || generated == null) {
      cache.markDeclined(key);
      return null;
    }
    entry = VisiblePackageAssetsEntry(
      blockedAssets: blockedAssets,
      sources: sources,
      generated: generated,
    );
    cache.put(key, entry);
    return _matchVisiblePackagePaths(entry, package, glob);
  }

  Future<List<AssetId>> _findViaRpc(Glob glob, String package) async {
    final timer = resolverActionMetrics.startTimer();
    final response = await _state.activeRpc.call(
      'find_assets',
      <String, dynamic>{'package': package, 'pattern': glob.pattern},
    );
    if (timer != null) {
      resolverActionMetrics
        ..add(ActionMetric.ipcFindAssetsCalls)
        ..stopTimer(ActionMetric.ipcFindAssetsUs, timer);
    }
    final assets = response['assets'];
    if (assets is! List) {
      throw const FormatException('Asset find response assets must be a list');
    }
    return [for (final rawAsset in assets) AssetId.parse(rawAsset as String)]
      ..removeWhere(_isBlocked);
  }

  List<AssetId> _matchVisiblePackagePaths(
    VisiblePackageAssetsEntry entry,
    String package,
    Glob glob,
  ) {
    final matcher = glob.caseSensitive && glob.context.style == p.Style.posix
        ? glob
        : Glob(glob.pattern, context: p.posix, caseSensitive: true);
    final prefix = _simpleGlobLiteralPrefix(glob.pattern);
    final members = <AssetId>[];
    void collect(List<String> sortedPaths) {
      for (
        var index = prefix.isEmpty ? 0 : _lowerBound(sortedPaths, prefix);
        index < sortedPaths.length &&
            (prefix.isEmpty || sortedPaths[index].startsWith(prefix));
        index++
      ) {
        final path = sortedPaths[index];
        if (!matcher.matches(path)) continue;
        final id = AssetId(package, path);
        if (!_isBlocked(id)) members.add(id);
      }
    }

    collect(entry.sources);
    collect(entry.generated);
    return members;
  }

  bool _isBlocked(AssetId id) => _state.blockedAssets.contains(id);
}

bool _isSimplePosixGlob(String pattern) {
  if (pattern.isEmpty || pattern.startsWith('/')) return false;
  for (var i = 0; i < pattern.length; i++) {
    final unit = pattern.codeUnitAt(i);
    if (unit == 0x5B /* [ */ ||
        unit == 0x5D /* ] */ ||
        unit == 0x7B /* { */ ||
        unit == 0x7D /* } */ ||
        unit == 0x5C /* \ */ ) {
      return false;
    }
  }
  for (final segment in pattern.split('/')) {
    if (segment.isEmpty || segment == '.' || segment == '..') return false;
  }
  return true;
}

String _simpleGlobLiteralPrefix(String pattern) {
  for (var i = 0; i < pattern.length; i++) {
    final unit = pattern.codeUnitAt(i);
    if (unit == 0x2A /* * */ || unit == 0x3F /* ? */ ) {
      return pattern.substring(0, i);
    }
  }
  return pattern;
}

int _lowerBound(List<String> sortedPaths, String prefix) {
  var low = 0;
  var high = sortedPaths.length;
  while (low < high) {
    final mid = low + ((high - low) >> 1);
    if (sortedPaths[mid].compareTo(prefix) < 0) {
      low = mid + 1;
    } else {
      high = mid;
    }
  }
  return low;
}

class _RemoteAssetPathProvider implements AssetPathProvider {
  const _RemoteAssetPathProvider();

  @override
  String pathFor(
    AssetId id, {
    bool inArtifactTree = false,
    bool hide = false,
    bool checkWriteAllowed = false,
  }) => '/${id.package}/${id.path}';
}

class ObservedGlob {
  const ObservedGlob({required this.package, required this.pattern});

  final String package;
  final String pattern;

  @override
  bool operator ==(Object other) =>
      other is ObservedGlob &&
      other.package == package &&
      other.pattern == pattern;

  @override
  int get hashCode => Object.hash(package, pattern);
}

class RemotePostProcessBuildStep implements PostProcessBuildStep {
  RemotePostProcessBuildStep({
    required this.inputId,
    required this.io,
    required void Function(AssetId) deletePrimaryInput,
  }) : _deletePrimaryInput = deletePrimaryInput;

  @override
  final AssetId inputId;
  final RemoteAssetReaderWriter io;
  final void Function(AssetId) _deletePrimaryInput;

  @override
  Future<Digest> digest(AssetId id) async {
    if (id != inputId) throw InvalidInputException(id);
    return io.digest(id);
  }

  @override
  Future<List<int>> readInputAsBytes() => io.readAsBytes(inputId);

  @override
  Future<String> readInputAsString({Encoding encoding = utf8}) =>
      io.readAsString(inputId, encoding: encoding);

  @override
  Future<void> writeAsBytes(AssetId id, FutureOr<List<int>> bytes) async {
    await io.writeAsBytes(id, await bytes);
  }

  @override
  Future<void> writeAsString(
    AssetId id,
    FutureOr<String> content, {
    Encoding encoding = utf8,
  }) async {
    await io.writeAsString(id, await content, encoding: encoding);
  }

  @override
  void deletePrimaryInput() => _deletePrimaryInput(inputId);

  @override
  Future<void> complete() async {}
}
