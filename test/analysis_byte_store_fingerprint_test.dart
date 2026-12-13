import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:build_runner_accelerator/src/analysis_byte_store_fingerprint.dart';
import 'package:crypto/crypto.dart';
import 'package:test/test.dart';

void main() {
  group('shared fingerprint snapshot', () {
    late File snapshot;
    late Uint8List bytes;
    setUp(() {
      final dir = Directory.systemTemp.createTempSync('sdk-fingerprint-');
      addTearDown(() => dir.deleteSync(recursive: true));
      snapshot = File('${dir.path}/record');
      bytes = Uint8List(17);
    });

    String check({List<String> flags = const ['a', 'b'], String root = '解析'}) {
      final key = cachedAnalysisByteStoreFingerprint(
        bytes,
        experiments: flags,
        analyzerRoot: root,
        snapshot: snapshot,
      );
      expect(
        key,
        analysisByteStoreFingerprint(
          bytes,
          experiments: flags,
          analyzerRoot: root,
        ),
      );
      return key;
    }

    test('identical inputs reuse a record across independent reads', () {
      final key = check();
      snapshot.setLastModifiedSync(DateTime.utc(2001));
      final modified = snapshot.lastModifiedSync();
      bytes = Uint8List.fromList(bytes);
      expect(check(), key);
      expect(snapshot.lastModifiedSync(), modified);
    });

    test('checks full words, trailing bytes, length, flags and root', () {
      final first = check();
      bytes[7] = 1;
      final second = check();
      expect(second, isNot(first));
      bytes.last = 2;
      expect(check(), isNot(second));
      bytes = Uint8List.sublistView(bytes, 1);
      check();
      check();
      check(flags: ['b', 'a']);
      check(flags: ['b', 'a'], root: 'other');
    });

    test('repairs corrupt and truncated records and tolerates IO failure', () {
      final key = check();
      final valid = snapshot.readAsBytesSync();
      for (final index in [0, 16, valid.length - 1]) {
        final corrupt = Uint8List.fromList(valid)..[index] ^= 1;
        snapshot.writeAsBytesSync(corrupt);
        expect(check(), key);
        expect(snapshot.readAsBytesSync(), valid);
      }
      snapshot.writeAsBytesSync([1]);
      expect(check(), key);
      snapshot = File('${snapshot.path}/blocked');
      expect(check(), key);
    });
  });

  test('fingerprint is deterministic across chunk and SHA block boundaries', () {
    for (final length in [0, 1, 55, 56, 63, 64, 65, 127, 128, 129, 4096]) {
      final bytes = Uint8List.fromList([
        for (var i = 0; i < length; i++) (i * 37) % 256,
      ]);
      for (final experiments in [
        <String>[],
        ['a'],
        ['a', 'b'],
      ]) {
        for (final root in [
          '',
          'file:///cache/analyzer-14.3.0/',
          'file:///解析/',
        ]) {
          // Keep fingerprint determinism covered independently of the disposable namespace.
          final old = sha256
              .convert([
                ...bytes,
                ...utf8.encode(experiments.join(' ')),
                ...utf8.encode(root),
              ])
              .toString()
              .substring(0, 16);
          expect(
            analysisByteStoreFingerprint(
              bytes,
              experiments: experiments,
              analyzerRoot: root,
            ),
            old,
            reason:
                'summary length=$length experiments=$experiments root=$root',
          );
        }
      }
    }
  });
}
