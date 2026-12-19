import 'dart:convert';
import 'dart:io';

import 'package:build/build.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/asset_deps.dart';
import 'package:path/path.dart' as p;

import 'blake3.dart';
import 'cache_directory.dart';
import 'indexed_blob_store.dart';
import 'resolver_metrics.dart';

/// Content-keyed cache of parsed import/export/part dependencies.
///
/// Every worker's `LibraryCycleGraphLoader` walk parses each transitively
/// imported file with `parseString` to recover its directive dependencies.
/// That parse is the dominant per-worker startup cost and is identical across
/// workers and builds: the result depends only on the file content and the
/// importing asset's id (needed for relative URI resolution). This cache keys
/// `AssetDeps` by `blake3(assetId + content)` so later workers and later
/// builds reuse it instead of re-parsing. The key digest is BLAKE3, the
/// same function the frontend uses, so a frontend-supplied content digest
/// can address an entry directly (ADR 0054).
///
/// Entries live in bounded pack generations per SDK under the shared
/// accelerator cache directory (`v5-<sdk>/store.bin.generations`), read through
/// an in-memory offset index — one metadata scan per worker instead of ~900 individual file
/// opens during the dep walk. The store is namespaced by the running SDK
/// version because directive parsing is grammar-dependent. Because the key
/// binds the exact content, a stale entry can never be selected: any content
/// change produces a different key. A corrupt or unreadable entry is treated
/// as a miss and falls back to parsing.
///
/// Disable with `BUILD_RUNNER_ACCELERATOR_DEP_CACHE=0`.
final class AssetDepsCache {
  AssetDepsCache._(this._packed);

  static const _packedVersion = 'v5';

  /// The shared process-wide cache, or `null` when disabled.
  static AssetDepsCache? shared() {
    final env = Platform.environment['BUILD_RUNNER_ACCELERATOR_DEP_CACHE'];
    if (env == '0') return null;
    final sdk = Platform.version.split(' ').first;
    return AssetDepsCache._(
      IndexedBlobStore(
        p.join(
          acceleratorCacheDirectory(),
          'dep_parse',
          '$_packedVersion-$sdk',
          'store.bin',
        ),
      ),
    );
  }

  final IndexedBlobStore _packed;

  /// Cache key binding the importing asset and its exact content. Relative
  /// directive URIs resolve against [id], so identical content in different
  /// assets must not share an entry.
  String keyFor(AssetId id, String content) =>
      blake3Hex(utf8.encode('$id\n$content'));

  /// Cache key reusing an already-computed content digest — the analyzer's
  /// own md5 `contentHash` — so the lookup path skips hashing ~8KB of source
  /// per dep file. Callers must only pass a digest that provably covers the
  /// same content; the returned key binds [id] exactly like [keyFor] and
  /// shares the same key space.
  String keyForDigest(AssetId id, String contentDigest) {
    return '$id\n$contentDigest';
  }

  // AssetDeps owns an immutable BuiltSet. Keep one bounded generation per
  // worker across resolver resets. The loader still reads the current phase.
  final _resident = <String, AssetDeps>{};
  int _edges = 0;

  void _remember(String key, AssetDeps deps) {
    if (deps.deps.length > 65536) return;
    if (_resident.length >= 8192 || _edges + deps.deps.length > 65536) {
      _resident.clear();
      _edges = 0;
    }
    _resident[key] = deps;
    _edges += deps.deps.length;
  }

  AssetDeps? lookup(String key) {
    final timer = workerSummaryMetrics.startTimer();
    var deps = _resident[key];
    if (deps == null) {
      deps = _lookup(key);
      if (deps != null) _remember(key, deps);
    }
    if (timer != null) {
      workerSummaryMetrics.recordDepParseCacheLookup(
        timer.elapsedMicroseconds,
        hit: deps != null,
      );
    }
    return deps;
  }

  AssetDeps? _lookup(String key) {
    final bytes = _packed.get(key);
    if (bytes == null) return null;
    try {
      final text = utf8.decode(bytes);
      if (text.isEmpty) return AssetDeps(const <AssetId>[]);
      return AssetDeps(text.split('\n').map(AssetId.parse));
    } on Object {
      return null;
    }
  }

  void store(String key, AssetDeps deps) {
    final ids = deps.deps.map((id) => id.toString()).join('\n');
    _edges -= _resident.remove(key)?.deps.length ?? 0;
    if (_packed.put(key, utf8.encode(ids))) _remember(key, deps);
  }
}
