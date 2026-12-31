import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';

/// Computes the toolchain fingerprint without copying the SDK summary
/// into a boxed integer list. Chunk boundaries do not enter the digest.
String analysisByteStoreFingerprint(
  Uint8List sdkSummaryBytes, {
  required List<String> experiments,
  required String analyzerRoot,
}) {
  final output = _DigestSink();
  final input = sha256.startChunkedConversion(output);
  input.add(sdkSummaryBytes);
  input.add(utf8.encode(experiments.join(' ')));
  input.add(utf8.encode(analyzerRoot));
  input.close();
  return output.digest.toString().substring(0, 16);
}

class _DigestSink implements Sink<Digest> {
  late Digest digest;

  @override
  void add(Digest data) => digest = data;

  @override
  void close() {}
}

/// A single replaceable snapshot shared by worker and prewarm processes.
/// Compare the actual input, even when sdk.sum was replaced with identical
/// size and timestamps. A race can evict a snapshot but cannot mix records.
String cachedAnalysisByteStoreFingerprint(
  Uint8List bytes, {
  required List<String> experiments,
  required String analyzerRoot,
  required File snapshot,
}) {
  // 16 ASCII hex digits followed by a checksum binding them to the settings.
  const headerSize = 16 + 32;
  List<int> checksum(String fingerprint) => sha256
      .convert(
        utf8.encode(jsonEncode([experiments, analyzerRoot, fingerprint])),
      )
      .bytes;

  try {
    if (snapshot.lengthSync() == headerSize + bytes.length) {
      final record = snapshot.readAsBytesSync();
      if (record.length == headerSize + bytes.length) {
        final key = String.fromCharCodes(record, 0, 16);
        if (RegExp(r'^[0-9a-f]{16}$').hasMatch(key) &&
            _matches(record, 16, checksum(key)) &&
            _matches(record, headerSize, bytes)) {
          return key;
        }
      }
    }
  } on FileSystemException {
    // A missing or unreadable snapshot is a cache miss.
  }

  final key = analysisByteStoreFingerprint(
    bytes,
    experiments: experiments,
    analyzerRoot: analyzerRoot,
  );
  try {
    snapshot.parent.createSync(recursive: true);
    final temp = snapshot.parent.createTempSync('.fingerprint-');
    try {
      final file = File('${temp.path}/record');
      final output = file.openSync(mode: FileMode.write);
      try {
        output.writeFromSync([...key.codeUnits, ...checksum(key)]);
        output.writeFromSync(bytes);
      } finally {
        output.closeSync();
      }
      file.renameSync(snapshot.path);
    } finally {
      temp.deleteSync(recursive: true);
    }
  } on FileSystemException {
    // Persistence is optional, including on read-only filesystems.
  }
  return key;
}

bool _matches(Uint8List record, int offset, List<int> input) {
  var i = 0;
  // Compare aligned summaries a machine word at a time.
  if (input is Uint8List &&
      input.offsetInBytes % 8 == 0 &&
      (record.offsetInBytes + offset) % 8 == 0) {
    final count = input.length ~/ 8;
    final a = Uint64List.view(input.buffer, input.offsetInBytes, count);
    final b = Uint64List.view(
      record.buffer,
      record.offsetInBytes + offset,
      count,
    );
    for (var word = 0; word < count; word++) {
      if (a[word] != b[word]) return false;
    }
    i = count * 8;
  }
  for (; i < input.length; i++) {
    if (record[offset + i] != input[i]) return false;
  }
  return true;
}

/// Process-local identity memo over [cachedAnalysisByteStoreFingerprint] for
/// loader-owned immutable SDK summary byte buffers.
///
/// Matches on exact [bytes] identity, snapshot-by-value [experiments],
/// [analyzerRoot], [cacheDir], and [snapshot] path. Fresh byte instances
/// always fall through to [cachedAnalysisByteStoreFingerprint] for
/// full-content comparison.
class AnalysisByteStoreFingerprintMemo {
  AnalysisByteStoreFingerprintMemo({
    String Function(
      Uint8List bytes, {
      required List<String> experiments,
      required String analyzerRoot,
      required File snapshot,
    })?
    resolve,
  }) : _resolve = resolve ?? cachedAnalysisByteStoreFingerprint;

  final String Function(
    Uint8List bytes, {
    required List<String> experiments,
    required String analyzerRoot,
    required File snapshot,
  })
  _resolve;

  ({
    Uint8List bytes,
    List<String> experiments,
    String analyzerRoot,
    String cacheDir,
    String snapshotPath,
    String fingerprint,
  })?
  _last;

  String resolve(
    Uint8List bytes, {
    required List<String> experiments,
    required String analyzerRoot,
    required String cacheDir,
    required File snapshot,
  }) {
    final last = _last;
    if (last != null &&
        identical(last.bytes, bytes) &&
        last.cacheDir == cacheDir &&
        last.snapshotPath == snapshot.path &&
        last.analyzerRoot == analyzerRoot &&
        _stringListEquals(last.experiments, experiments)) {
      return last.fingerprint;
    }
    final fingerprint = _resolve(
      bytes,
      snapshot: snapshot,
      experiments: experiments,
      analyzerRoot: analyzerRoot,
    );
    _last = (
      bytes: bytes,
      experiments: List<String>.unmodifiable(experiments),
      analyzerRoot: analyzerRoot,
      cacheDir: cacheDir,
      snapshotPath: snapshot.path,
      fingerprint: fingerprint,
    );
    return fingerprint;
  }

  void clear() {
    _last = null;
  }
}

bool _stringListEquals(List<String> a, List<String> b) {
  if (a.length != b.length) return false;
  for (var i = 0; i < a.length; i++) {
    if (a[i] != b[i]) return false;
  }
  return true;
}
