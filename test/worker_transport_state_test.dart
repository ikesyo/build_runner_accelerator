import 'package:build/build.dart';
import 'package:build_runner_accelerator/src/worker_runtime.dart';
import 'package:test/test.dart';

void main() {
  group('WorkerTransportState.resolveBatchBlockedAssets', () {
    test('reuses parsed AssetId instances across distinct lists', () {
      final state = WorkerTransportState();
      final firstList = <String>['pkg|lib/a.dart', 'pkg|lib/b.dart'];
      final secondList = <String>['pkg|lib/a.dart', 'pkg|lib/c.dart'];

      final firstSet = state.resolveBatchBlockedAssets(firstList);
      final secondSet = state.resolveBatchBlockedAssets(secondList);

      expect(identical(firstSet, secondSet), isFalse);
      expect(
        firstSet,
        equals(<AssetId>{
          AssetId('pkg', 'lib/a.dart'),
          AssetId('pkg', 'lib/b.dart'),
        }),
      );
      expect(
        secondSet,
        equals(<AssetId>{
          AssetId('pkg', 'lib/a.dart'),
          AssetId('pkg', 'lib/c.dart'),
        }),
      );

      final firstA = firstSet.lookup(AssetId('pkg', 'lib/a.dart'));
      final secondA = secondSet.lookup(AssetId('pkg', 'lib/a.dart'));
      expect(firstA, isNotNull);
      expect(identical(firstA, secondA), isTrue);

      expect(
        () => firstSet.add(AssetId('pkg', 'lib/x.dart')),
        throwsUnsupportedError,
      );
      expect(
        () => secondSet.add(AssetId('pkg', 'lib/x.dart')),
        throwsUnsupportedError,
      );
    });

    test('returns identical set when given the identical list instance', () {
      final state = WorkerTransportState();
      final list = <String>['pkg|lib/a.dart', 'pkg|lib/b.dart'];

      final firstSet = state.resolveBatchBlockedAssets(list);
      final secondSet = state.resolveBatchBlockedAssets(list);

      expect(identical(firstSet, secondSet), isTrue);
      expect(identical(state.batchBlockedAssets, list), isTrue);
    });

    test('creates a new set for a distinct list with identical contents', () {
      final state = WorkerTransportState();
      final firstList = <String>['pkg|lib/a.dart'];
      final secondList = <String>['pkg|lib/a.dart'];

      final firstSet = state.resolveBatchBlockedAssets(firstList);
      final secondSet = state.resolveBatchBlockedAssets(secondList);

      expect(identical(firstSet, secondSet), isFalse);
      expect(identical(firstSet.single, secondSet.single), isTrue);
      expect(identical(state.batchBlockedAssets, secondList), isTrue);
    });

    test('resetOnInitialize clears parsed cache and batchBlockedAssets', () {
      final state = WorkerTransportState();
      final beforeList = <String>['pkg|lib/a.dart'];
      final beforeSet = state.resolveBatchBlockedAssets(beforeList);
      expect(state.batchBlockedAssets, isNotNull);

      state.resetOnInitialize();
      expect(state.batchBlockedAssets, isNull);

      final afterList = <String>['pkg|lib/a.dart'];
      final afterSet = state.resolveBatchBlockedAssets(afterList);
      expect(afterSet.single, equals(beforeSet.single));
      expect(identical(beforeSet.single, afterSet.single), isFalse);
    });

    test(
      'leaves batchBlockedAssets unchanged on parse failure and recovers',
      () {
        final state = WorkerTransportState();
        final initialList = <String>['pkg|lib/a.dart'];
        final initialSet = state.resolveBatchBlockedAssets(initialList);

        final invalidList = <String>['pkg|lib/b.dart', 'invalid-asset-id'];
        expect(
          () => state.resolveBatchBlockedAssets(invalidList),
          throwsFormatException,
        );
        expect(identical(state.batchBlockedAssets, initialList), isTrue);
        expect(
          identical(state.resolveBatchBlockedAssets(initialList), initialSet),
          isTrue,
        );

        // The invalid entry must not have been cached.
        expect(
          () => state.resolveBatchBlockedAssets(<String>['invalid-asset-id']),
          throwsFormatException,
        );

        final recoveredList = <String>['pkg|lib/a.dart', 'pkg|lib/b.dart'];
        final recoveredSet = state.resolveBatchBlockedAssets(recoveredList);
        expect(identical(state.batchBlockedAssets, recoveredList), isTrue);
        expect(
          recoveredSet,
          equals(<AssetId>{
            AssetId('pkg', 'lib/a.dart'),
            AssetId('pkg', 'lib/b.dart'),
          }),
        );
      },
    );

    test('deduplicates repeated ids and handles empty lists', () {
      final state = WorkerTransportState();

      final emptySet = state.resolveBatchBlockedAssets(<String>[]);
      expect(emptySet, isEmpty);
      expect(
        () => emptySet.add(AssetId('pkg', 'lib/a.dart')),
        throwsUnsupportedError,
      );

      final dupSet = state.resolveBatchBlockedAssets(<String>[
        'pkg|lib/a.dart',
        'pkg|lib/a.dart',
        'pkg|lib/b.dart',
      ]);
      expect(dupSet.length, equals(2));
      expect(
        dupSet,
        equals(<AssetId>{
          AssetId('pkg', 'lib/a.dart'),
          AssetId('pkg', 'lib/b.dart'),
        }),
      );
    });
  });
}
