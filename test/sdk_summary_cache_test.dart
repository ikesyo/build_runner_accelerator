import 'dart:io';
import 'dart:typed_data';

import 'package:build_runner_accelerator/src/sdk_summary_lock.dart';
import 'package:path/path.dart' as p;
import 'package:test/test.dart';

void main() {
  group('SdkSummaryBytesCache', () {
    SdkSummaryFileStamp stamp(int size, int modifiedMs, int changedMs) => (
      size: size,
      modified: DateTime.fromMillisecondsSinceEpoch(modifiedMs, isUtc: true),
      changed: DateTime.fromMillisecondsSinceEpoch(changedMs, isUtc: true),
    );

    test('returns identical unmodifiable view on metadata hit', () async {
      var reads = 0;
      final current = stamp(4, 1000, 1000);
      final cache = SdkSummaryBytesCache(
        stat: (_) async => current,
        readBytes: (_) async {
          reads++;
          return Uint8List.fromList([1, 2, 3, 4]);
        },
      );

      final first = await cache.read('/tmp/sdk.sum');
      final second = await cache.read('/tmp/./sdk.sum');

      expect(identical(second, first), isTrue);
      expect(reads, 1);
      expect(() => first[0] = 9, throwsUnsupportedError);
      expect(() => second[0] = 9, throwsUnsupportedError);
      expect(first, [1, 2, 3, 4]);
    });

    test('re-reads when size, mtime, ctime, or path changes', () async {
      var reads = 0;
      final stamps = <String, SdkSummaryFileStamp>{
        p.normalize(p.absolute('/tmp/sdk-a.sum')): stamp(4, 1000, 1000),
        p.normalize(p.absolute('/tmp/sdk-b.sum')): stamp(4, 1000, 1000),
      };
      final cache = SdkSummaryBytesCache(
        stat: (path) async => stamps[path],
        readBytes: (path) async {
          reads++;
          final size = stamps[path]!.size;
          return Uint8List(size)..[0] = reads;
        },
      );

      final pathA = p.normalize(p.absolute('/tmp/sdk-a.sum'));
      final pathB = p.normalize(p.absolute('/tmp/sdk-b.sum'));

      final initial = await cache.read(pathA);
      expect(reads, 1);

      stamps[pathA] = stamp(5, 1000, 1000);
      final afterSize = await cache.read(pathA);
      expect(reads, 2);
      expect(identical(afterSize, initial), isFalse);
      expect(afterSize.length, 5);

      stamps[pathA] = stamp(5, 2000, 1000);
      final afterMtime = await cache.read(pathA);
      expect(reads, 3);
      expect(identical(afterMtime, afterSize), isFalse);

      stamps[pathA] = stamp(5, 2000, 3000);
      final afterCtime = await cache.read(pathA);
      expect(reads, 4);
      expect(identical(afterCtime, afterMtime), isFalse);

      final otherPath = await cache.read(pathB);
      expect(reads, 5);
      expect(identical(otherPath, afterCtime), isFalse);

      // Single-entry cache evicts pathA when pathB is stored.
      final reloadedA = await cache.read(pathA);
      expect(reads, 6);
      expect(identical(reloadedA, afterCtime), isFalse);
    });

    test(
      'does not cache when metadata changes during read or length mismatches',
      () async {
        var reads = 0;
        var statCall = 0;
        final statSequence = <SdkSummaryFileStamp?>[
          stamp(4, 1000, 1000), // read 1 before
          stamp(4, 2000, 2000), // read 1 after (changed mid-read)
          stamp(4, 2000, 2000), // read 2 before
          stamp(4, 2000, 2000), // read 2 after (length mismatch below)
          stamp(4, 2000, 2000), // read 3 before
          stamp(4, 2000, 2000), // read 3 after (matches, cached)
          stamp(4, 2000, 2000), // read 4 hit
        ];
        final cache = SdkSummaryBytesCache(
          stat: (_) async => statSequence[statCall++],
          readBytes: (_) async {
            reads++;
            return reads == 2
                ? Uint8List.fromList([1, 2]) // length != 4
                : Uint8List.fromList([reads, 2, 3, 4]);
          },
        );

        final first = await cache.read('/tmp/sdk.sum');
        expect(first, [1, 2, 3, 4]);
        expect(reads, 1);

        final second = await cache.read('/tmp/sdk.sum');
        expect(second, [1, 2]);
        expect(reads, 2);

        final third = await cache.read('/tmp/sdk.sum');
        expect(third, [3, 2, 3, 4]);
        expect(reads, 3);

        final fourth = await cache.read('/tmp/sdk.sum');
        expect(identical(fourth, third), isTrue);
        expect(reads, 3);
      },
    );

    test('does not cache when stat returns null', () async {
      var reads = 0;
      final cache = SdkSummaryBytesCache(
        stat: (_) async => null,
        readBytes: (_) async {
          reads++;
          return Uint8List.fromList([reads]);
        },
      );

      final first = await cache.read('/tmp/missing.sum');
      final second = await cache.read('/tmp/missing.sum');
      expect(identical(second, first), isFalse);
      expect(() => first[0] = 9, throwsUnsupportedError);
      expect(reads, 2);
    });

    test(
      'real file hits on unchanged stat and misses on rewrite or mtime',
      () async {
        final dir = Directory.systemTemp.createTempSync('sdk-summary-cache-');
        addTearDown(() => dir.deleteSync(recursive: true));
        final file = File(p.join(dir.path, 'sdk.sum'))
          ..writeAsBytesSync([1, 2, 3, 4]);
        final cache = SdkSummaryBytesCache();

        final first = await cache.read(file.path);
        final second = await cache.read(file.path);
        expect(identical(second, first), isTrue);

        file.setLastModifiedSync(
          file.lastModifiedSync().add(const Duration(seconds: 2)),
        );
        final afterMtime = await cache.read(file.path);
        expect(identical(afterMtime, first), isFalse);
        expect(afterMtime, [1, 2, 3, 4]);

        file.writeAsBytesSync([1, 2, 3, 4, 5]);
        final afterSize = await cache.read(file.path);
        expect(identical(afterSize, afterMtime), isFalse);
        expect(afterSize, [1, 2, 3, 4, 5]);
      },
    );
  });
}
