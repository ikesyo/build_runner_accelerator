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
/// The cycle graph loader reads the current phase even on a cache hit.
/// A worker can reuse decoded [AssetDeps] across resolver resets. On a
/// miss in memory it checks the shared pack before parsing directives.
/// When learning API fingerprints, the loader can extract dependencies
/// from the full parse it needs for declarations.
///
/// Both layers key entries by importing asset and content. The asset ID
/// determines how relative URIs resolve. The loader can reuse a digest
/// from the frontend (ADR 0054) or the analyzer's file content cache.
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
  AssetDepsCache._(
    this._packed, {
    int maxEntries = maxResidentEntries,
    int maxEdges = maxResidentEdges,
  }) : _maxEntries = maxEntries,
       _maxEdges = maxEdges;

  /// Test-only constructor backed by [packed] with optional resident caps.
  AssetDepsCache.forTesting(
    IndexedBlobStore packed, {
    int maxEntries = maxResidentEntries,
    int maxEdges = maxResidentEdges,
  }) : this._(packed, maxEntries: maxEntries, maxEdges: maxEdges);

  static const _packedVersion = 'v5';
  static const int maxResidentEntries = 16384;
  static const int maxResidentEdges = 131072;

  /// Opens the shared pack with a fresh in-memory cache, or returns `null`
  /// when disabled.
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
  final int _maxEntries;
  final int _maxEdges;

  /// Cache key binding the importing asset and its exact content. Relative
  /// directive URIs resolve against [id], so identical content in different
  /// assets must not share an entry.
  String keyFor(AssetId id, String content) =>
      blake3Hex(utf8.encode('$id\n$content'));

  /// Reuses a digest of the exact source content to avoid hashing it again.
  /// The digest key and [keyFor] use different encodings.
  String keyForDigest(AssetId id, String contentDigest) {
    return '$id\n$contentDigest';
  }

  // AssetDeps owns an immutable BuiltSet. Keep a bounded LRU generation per
  // worker across resolver resets. The loader still reads the current phase.
  final _resident = <String, AssetDeps>{};
  int _edges = 0;

  void _remember(String key, AssetDeps deps) {
    final newEdges = deps.deps.length;
    if (newEdges > _maxEdges) return;
    final existing = _resident.remove(key);
    if (existing != null) {
      _edges -= existing.deps.length;
    }
    while (_resident.isNotEmpty &&
        (_resident.length >= _maxEntries || _edges + newEdges > _maxEdges)) {
      // Evict a batch of the oldest entries in one pass: repeatedly taking
      // keys.first rescans deleted LinkedHashMap slots, which degrades
      // under sustained overflow. A quarter batch keeps eviction amortized
      // while retaining most of the resident working set.
      final batch = _resident.length ~/ 4;
      final oldestKeys = _resident.keys.take(batch < 1 ? 1 : batch).toList();
      for (final oldestKey in oldestKeys) {
        final evicted = _resident.remove(oldestKey)!;
        _edges -= evicted.deps.length;
      }
    }
    if (_resident.length >= _maxEntries) return;
    _resident[key] = deps;
    _edges += newEdges;
  }

  AssetDeps? lookup(String key) {
    final timer = workerSummaryMetrics.startTimer();
    var deps = _resident.remove(key);
    final residentHit = deps != null;
    if (residentHit) {
      // Promote resident hit to the newest end of the LinkedHashMap (LRU).
      _resident[key] = deps;
    } else {
      deps = _lookup(key);
      if (deps != null) _remember(key, deps);
    }
    if (timer != null) {
      workerSummaryMetrics.recordDepParseCacheLookup(
        timer.elapsedMicroseconds,
        hit: deps != null,
        resident: residentHit,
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
    // Remember resident even when the packed write fails transiently
    // (for example under cross-process contention): the key binds the
    // exact asset and content, so the entry cannot go stale within
    // this process, and dropping it would force a re-parse on the
    // next lookup. An unavailable packed cache stays a miss, though:
    // nothing is served from a cache that could not open.
    if (_packed.put(key, utf8.encode(ids)) || _packed.isAvailable) {
      _remember(key, deps);
    }
  }
}
