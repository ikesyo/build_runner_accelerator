import 'dart:io';

import 'package:build/build.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/asset_deps.dart';
import 'package:build_runner_accelerator/src/asset_deps_cache.dart';
import 'package:build_runner_accelerator/src/indexed_blob_store.dart';
import 'package:test/test.dart';

void main() {
  final kernelDirectory =
      Platform.environment['BUILD_RUNNER_ACCELERATOR_TEST_KERNEL_DIR'];
  final helper = kernelDirectory == null
      ? 'test/asset_deps_cache_process.dart'
      : '$kernelDirectory/asset_deps_cache_process.dill';
  for (final packed in ['0', '1']) {
    test(
      'directive cache is packed despite retired PACKED_STORE=$packed',
      () async {
        final dir = Directory.systemTemp.createTempSync('asset-deps-cache-');
        addTearDown(() => dir.deleteSync(recursive: true));
        final result = await Process.run(
          Platform.resolvedExecutable,
          [
            '--packages=${File('.dart_tool/package_config.json').absolute.path}',
            helper,
          ],
          environment: {
            'BUILD_RUNNER_ACCELERATOR_CACHE': dir.path,
            'BUILD_RUNNER_ACCELERATOR_DEP_CACHE': '1',
            'BUILD_RUNNER_ACCELERATOR_PACKED_STORE': packed,
          },
        );
        expect(
          result.exitCode,
          0,
          reason: '${result.stdout}\n${result.stderr}',
        );
        final files = dir.listSync(recursive: true).whereType<File>();
        expect(
          files.where(
            (file) => file.path.endsWith('${Platform.pathSeparator}data'),
          ),
          hasLength(1),
        );
        expect(
          files.where((file) => file.path.endsWith('.json')),
          hasLength(2),
        );
      },
    );
  }
  test('DEP_CACHE=0 disables directive caching', () async {
    final dir = Directory.systemTemp.createTempSync('asset-deps-disabled-');
    addTearDown(() => dir.deleteSync(recursive: true));
    final result = await Process.run(
      Platform.resolvedExecutable,
      [
        '--packages=${File('.dart_tool/package_config.json').absolute.path}',
        helper,
        'disabled',
      ],
      environment: {
        'BUILD_RUNNER_ACCELERATOR_CACHE': dir.path,
        'BUILD_RUNNER_ACCELERATOR_DEP_CACHE': '0',
      },
    );
    expect(result.exitCode, 0, reason: '${result.stdout}\n${result.stderr}');
    expect(dir.listSync(), isEmpty);
  });

  test(
    'an unavailable packed cache is a miss and preserves the path',
    () async {
      final dir = Directory.systemTemp.createTempSync(
        'asset-deps-unavailable-',
      );
      addTearDown(() => dir.deleteSync(recursive: true));
      final blocked = File('${dir.path}/cache')..writeAsStringSync('keep');
      final result = await Process.run(
        Platform.resolvedExecutable,
        [
          '--packages=${File('.dart_tool/package_config.json').absolute.path}',
          helper,
          'unavailable',
        ],
        environment: {
          'BUILD_RUNNER_ACCELERATOR_CACHE': blocked.path,
          'BUILD_RUNNER_ACCELERATOR_DEP_CACHE': '1',
        },
      );
      expect(result.exitCode, 0, reason: '${result.stdout}\n${result.stderr}');
      expect(blocked.readAsStringSync(), 'keep');
    },
  );

  group('AssetDepsCache resident LRU', () {
    AssetDepsCache createCache({int? maxEntries, int? maxEdges}) {
      final dir = Directory.systemTemp.createTempSync('asset-deps-lru-');
      final store = IndexedBlobStore('${dir.path}/store.bin');
      addTearDown(() {
        store.close();
        dir.deleteSync(recursive: true);
      });
      return AssetDepsCache.forTesting(
        store,
        maxEntries: maxEntries ?? AssetDepsCache.maxResidentEntries,
        maxEdges: maxEdges ?? AssetDepsCache.maxResidentEdges,
      );
    }

    AssetDeps depsOf(int count, {String prefix = 'd'}) => AssetDeps([
      for (var i = 0; i < count; i++) AssetId('app', 'lib/$prefix$i.dart'),
    ]);

    test('evicts oldest entries without clearing newer resident entries', () {
      final cache = createCache(maxEntries: 3, maxEdges: 100);
      final depA = depsOf(1, prefix: 'a');
      final depB = depsOf(1, prefix: 'b');
      final depC = depsOf(1, prefix: 'c');
      final depD = depsOf(1, prefix: 'd');

      cache
        ..store('kA', depA)
        ..store('kB', depB)
        ..store('kC', depC)
        ..store('kD', depD);

      // B, C, and D stay resident; only A was evicted.
      expect(identical(cache.lookup('kB'), depB), isTrue);
      expect(identical(cache.lookup('kC'), depC), isTrue);
      expect(identical(cache.lookup('kD'), depD), isTrue);
      final reloadedA = cache.lookup('kA');
      expect(reloadedA, isNotNull);
      expect(reloadedA!.deps, depA.deps);
      expect(identical(reloadedA, depA), isFalse);
    });

    test('lookup promotes resident entry to newest (LRU)', () {
      final cache = createCache(maxEntries: 3, maxEdges: 100);
      final depA = depsOf(1, prefix: 'a');
      final depB = depsOf(1, prefix: 'b');
      final depC = depsOf(1, prefix: 'c');
      final depD = depsOf(1, prefix: 'd');

      cache
        ..store('kA', depA)
        ..store('kB', depB)
        ..store('kC', depC);

      // Touching kA promotes it ahead of kB and kC, so kD evicts kB.
      expect(identical(cache.lookup('kA'), depA), isTrue);
      cache.store('kD', depD);

      expect(identical(cache.lookup('kA'), depA), isTrue);
      expect(identical(cache.lookup('kC'), depC), isTrue);
      expect(identical(cache.lookup('kD'), depD), isTrue);
      final reloadedB = cache.lookup('kB');
      expect(reloadedB, isNotNull);
      expect(reloadedB!.deps, depB.deps);
      expect(identical(reloadedB, depB), isFalse);
    });

    test('replacing an existing key subtracts its previous edges', () {
      final cache = createCache(maxEntries: 10, maxEdges: 10);
      final depA6 = depsOf(6, prefix: 'a');
      final depB4 = depsOf(4, prefix: 'b');
      final depA2 = depsOf(2, prefix: 'a_small_');
      final depC4 = depsOf(4, prefix: 'c');

      cache
        ..store('kA', depA6)
        ..store('kB', depB4);

      // Shrinking kA from 6 to 2 frees 4 edges so kC (4 edges) fits alongside
      // kA (2) and kB (4) without evicting anything (2 + 4 + 4 = 10).
      cache
        ..store('kA', depA2)
        ..store('kC', depC4);

      expect(identical(cache.lookup('kA'), depA2), isTrue);
      expect(identical(cache.lookup('kB'), depB4), isTrue);
      expect(identical(cache.lookup('kC'), depC4), isTrue);
    });

    test('rejects oversized entries without evicting existing entries', () {
      final cache = createCache(maxEntries: 10, maxEdges: 5);
      final depA = depsOf(2, prefix: 'a');
      final depB = depsOf(2, prefix: 'b');
      final oversized = depsOf(6, prefix: 'big');

      cache
        ..store('kA', depA)
        ..store('kB', depB)
        ..store('kBig', oversized);

      expect(identical(cache.lookup('kA'), depA), isTrue);
      expect(identical(cache.lookup('kB'), depB), isTrue);
      // Oversized entry is still readable from the packed store, but never
      // retained resident.
      final loadedBig = cache.lookup('kBig');
      expect(loadedBig, isNotNull);
      expect(loadedBig!.deps, oversized.deps);
      expect(identical(loadedBig, oversized), isFalse);
      expect(identical(cache.lookup('kA'), depA), isTrue);
      expect(identical(cache.lookup('kB'), depB), isTrue);
    });

    test('multi-entry batch eviction keeps accounting and order', () {
      final cache = createCache(maxEntries: 8, maxEdges: 8);
      final entries = <AssetDeps>[
        for (var i = 0; i < 8; i++) depsOf(1, prefix: 'e${i}_'),
      ];
      for (var i = 0; i < entries.length; i++) {
        cache.store('k$i', entries[i]);
      }
      // Promote k0 to newest; order is now k1..k7, k0.
      expect(identical(cache.lookup('k0'), entries[0]), isTrue);

      // A 5-edge entry needs resident edges down to 3: batch eviction
      // removes k1, k2 (quarter batch), then k3, k4, k5 one by one.
      final big = depsOf(5, prefix: 'big_');
      cache.store('kBig', big);

      expect(identical(cache.lookup('k6'), entries[6]), isTrue);
      expect(identical(cache.lookup('k7'), entries[7]), isTrue);
      expect(identical(cache.lookup('k0'), entries[0]), isTrue);
      expect(identical(cache.lookup('kBig'), big), isTrue);
      for (final i in [1, 2, 3, 4, 5]) {
        final reloaded = cache.lookup('k$i');
        expect(reloaded, isNotNull);
        expect(identical(reloaded, entries[i]), isFalse);
      }
    });

    test('retains more than 8192 entries under default caps', () {
      final cache = createCache();
      const count = 9000;
      late AssetDeps first;
      late AssetDeps last;
      for (var i = 0; i < count; i++) {
        final deps = AssetDeps([AssetId('app', 'lib/d$i.dart')]);
        if (i == 0) first = deps;
        if (i == count - 1) last = deps;
        cache.store('k$i', deps);
      }
      expect(identical(cache.lookup('k0'), first), isTrue);
      expect(identical(cache.lookup('k${count - 1}'), last), isTrue);
    });

    test('resident entry survives a failed packed write', () {
      final dir = Directory.systemTemp.createTempSync('asset-deps-put-fail-');
      addTearDown(() => dir.deleteSync(recursive: true));
      // maxRecords 0 makes every packed put fail.
      final cache = AssetDepsCache.forTesting(
        IndexedBlobStore('${dir.path}/store.bin', maxRecords: 0),
      );
      final deps = AssetDeps([AssetId('app', 'lib/b.dart')]);
      // Open the pack first so the store is available; only the write
      // itself fails.
      expect(cache.lookup('k'), isNull);
      cache.store('k', deps);
      expect(identical(cache.lookup('k'), deps), isTrue);
    });
  });
}
