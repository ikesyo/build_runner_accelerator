import 'dart:typed_data';

// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/byte_store.dart';
import 'package:path/path.dart' as p;

import 'indexed_blob_store.dart';
import 'resolver_metrics.dart';

/// Bounded generations of v2 analyzer packs. Single-pack caches are ignored.
final class PackedAnalysisByteStore implements ByteStore {
  PackedAnalysisByteStore(String dir)
    : _store = IndexedBlobStore(p.join(dir, 'store.v2.bin'));

  final IndexedBlobStore _store;

  bool get hasLinkedEntries => _store.containsKeySuffix('.linked');

  @override
  Uint8List? get(String key) {
    final timer = workerSummaryMetrics.startTimer();
    final bytes = _store.get(key);
    if (timer != null) {
      workerSummaryMetrics.recordByteStoreGet(
        timer.elapsedMicroseconds,
        hit: bytes != null,
      );
    }
    return bytes;
  }

  @override
  Uint8List putGet(String key, Uint8List bytes) {
    final timer = workerSummaryMetrics.startTimer();
    _store.put(key, bytes);
    if (timer != null) {
      workerSummaryMetrics.recordByteStorePut(timer.elapsedMicroseconds);
    }
    return bytes;
  }

  @override
  void release(Iterable<String> keys) {}

  void close() => _store.close();
}
