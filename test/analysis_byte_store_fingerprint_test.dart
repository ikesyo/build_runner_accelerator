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

  group('AnalysisByteStoreFingerprintMemo', () {
    test(
      'hits for identical buffer and snapshots experiments by value',
      () async {
        final dir = Directory.systemTemp.createTempSync('fp-memo-');
        addTearDown(() => dir.deleteSync(recursive: true));
        final snapshot = File('${dir.path}/sdk-fingerprint-v1');
        var calls = 0;
        final memo = AnalysisByteStoreFingerprintMemo(
          resolve:
              (
                bytes, {
                required experiments,
                required analyzerRoot,
                required snapshot,
              }) {
                calls++;
                return 'fp-$calls';
              },
        );
        final bytes = Uint8List.fromList([1, 2, 3, 4]);
        final flags = <String>['alpha'];

        final first = memo.resolve(
          bytes,
          experiments: flags,
          analyzerRoot: 'file:///analyzer-a/',
          cacheDir: dir.path,
          snapshot: snapshot,
        );
        expect(first, 'fp-1');
        expect(calls, 1);

        // Same buffer instance and equal settings hit without delegating.
        final second = memo.resolve(
          bytes,
          experiments: ['alpha'],
          analyzerRoot: 'file:///analyzer-a/',
          cacheDir: dir.path,
          snapshot: snapshot,
        );
        expect(second, 'fp-1');
        expect(calls, 1);

        // Mutating the caller's list after memoization must miss.
        flags.add('beta');
        final afterMutation = memo.resolve(
          bytes,
          experiments: flags,
          analyzerRoot: 'file:///analyzer-a/',
          cacheDir: dir.path,
          snapshot: snapshot,
        );
        expect(afterMutation, 'fp-2');
        expect(calls, 2);

        // Changing analyzerRoot misses.
        final afterRoot = memo.resolve(
          bytes,
          experiments: ['alpha', 'beta'],
          analyzerRoot: 'file:///analyzer-b/',
          cacheDir: dir.path,
          snapshot: snapshot,
        );
        expect(afterRoot, 'fp-3');
        expect(calls, 3);

        // Changing cacheDir misses.
        final afterCacheDir = memo.resolve(
          bytes,
          experiments: ['alpha', 'beta'],
          analyzerRoot: 'file:///analyzer-b/',
          cacheDir: '${dir.path}/other',
          snapshot: snapshot,
        );
        expect(afterCacheDir, 'fp-4');
        expect(calls, 4);

        // Changing only snapshot.path misses.
        final otherSnapshot = File('${dir.path}/sdk-fingerprint-v2');
        final afterSnapshotPath = memo.resolve(
          bytes,
          experiments: ['alpha', 'beta'],
          analyzerRoot: 'file:///analyzer-b/',
          cacheDir: '${dir.path}/other',
          snapshot: otherSnapshot,
        );
        expect(afterSnapshotPath, 'fp-5');
        expect(calls, 5);

        // Fresh byte instance always falls through to full comparison.
        final freshBytes = Uint8List.fromList(bytes);
        final afterFresh = memo.resolve(
          freshBytes,
          experiments: ['alpha', 'beta'],
          analyzerRoot: 'file:///analyzer-b/',
          cacheDir: '${dir.path}/other',
          snapshot: otherSnapshot,
        );
        expect(afterFresh, 'fp-6');
        expect(calls, 6);

        // Clearing drops the memoized entry.
        memo.clear();
        final afterClear = memo.resolve(
          freshBytes,
          experiments: ['alpha', 'beta'],
          analyzerRoot: 'file:///analyzer-b/',
          cacheDir: '${dir.path}/other',
          snapshot: otherSnapshot,
        );
        expect(afterClear, 'fp-7');
        expect(calls, 7);
      },
    );

    test(
      'fresh byte instances still run full cachedAnalysisByteStoreFingerprint comparison',
      () {
        final dir = Directory.systemTemp.createTempSync('fp-memo-fresh-');
        addTearDown(() => dir.deleteSync(recursive: true));
        final snapshot = File('${dir.path}/sdk-fingerprint-v1');
        final memo = AnalysisByteStoreFingerprintMemo();
        final firstBytes = Uint8List.fromList([1, 2, 3, 4, 5, 6, 7, 8]);
        final modifiedSameLength = Uint8List.fromList([9, 2, 3, 4, 5, 6, 7, 8]);

        final first = memo.resolve(
          firstBytes,
          experiments: const [],
          analyzerRoot: 'file:///analyzer/',
          cacheDir: dir.path,
          snapshot: snapshot,
        );
        final second = memo.resolve(
          modifiedSameLength,
          experiments: const [],
          analyzerRoot: 'file:///analyzer/',
          cacheDir: dir.path,
          snapshot: snapshot,
        );
        expect(second, isNot(first));
        expect(
          second,
          analysisByteStoreFingerprint(
            modifiedSameLength,
            experiments: const [],
            analyzerRoot: 'file:///analyzer/',
          ),
        );
      },
    );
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
