import 'package:build_runner_accelerator/src/manifest/ordering.dart';
import 'package:test/test.dart';

class _TargetNode {
  const _TargetNode(this.key, this.dependencies);

  final String key;
  final List<String> dependencies;
}

void main() {
  test('dependency closure retains unselected bridges and cycles', () {
    expect(
      targetDependencyClosure({
        'a:a': ['bridge:bridge'],
        'bridge:bridge': ['b:b'],
        'b:b': ['bridge:bridge'],
        'independent:independent': <String>[],
      }),
      {
        'a:a': ['b:b', 'bridge:bridge'],
        'bridge:bridge': ['b:b', 'bridge:bridge'],
        'b:b': ['b:b', 'bridge:bridge'],
        'independent:independent': <String>[],
      },
    );
  });
  test('orders target dependencies first and preserves SCC metadata', () {
    final result = orderTargets<_TargetNode>(
      const <_TargetNode>[
        _TargetNode('app:app', <String>['dependency:dependency']),
        _TargetNode('dependency:dependency', <String>[]),
      ],
      keyOf: (target) => target.key,
      dependenciesOf: (target) => target.dependencies,
    );

    expect(result.targets.map((target) => target.key), <String>[
      'dependency:dependency',
      'app:app',
    ]);
    expect(result.componentIndex['dependency:dependency'], 0);
    expect(result.componentIndex['app:app'], 1);
    expect(result.maxComponentSize, 1);
  });

  test('keeps cyclic targets in one stable component', () {
    final result = orderTargets<_TargetNode>(
      const <_TargetNode>[
        _TargetNode('a:a', <String>['b:b']),
        _TargetNode('b:b', <String>['a:a']),
      ],
      keyOf: (target) => target.key,
      dependenciesOf: (target) => target.dependencies,
    );

    expect(result.targets.map((target) => target.key), <String>['a:a', 'b:b']);
    expect(result.componentIndex['a:a'], 0);
    expect(result.componentIndex['b:b'], 0);
    expect(result.memberIndex['a:a'], 0);
    expect(result.memberIndex['b:b'], 1);
    expect(result.maxComponentSize, 2);
  });

  test('reports missing target dependencies', () {
    expect(
      () => orderTargets<_TargetNode>(
        const <_TargetNode>[
          _TargetNode('app:app', <String>['missing:missing']),
        ],
        keyOf: (target) => target.key,
        dependenciesOf: (target) => target.dependencies,
      ),
      throwsStateError,
    );
  });

  test('orders builders by required input outputs', () {
    final definitions = <String, BuilderOrderDefinition>{
      'consumer': const BuilderOrderDefinition(
        requiredInputs: <String>['.json'],
        buildExtensionOutputs: <Iterable<String>>[
          <String>['.json'],
        ],
        runsBefore: <String>[],
      ),
      'producer': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[
          <String>['.json'],
        ],
        runsBefore: <String>[],
      ),
    };

    expect(
      orderBuilders(<String>['consumer', 'producer'], definitions, const {}),
      <String>['producer', 'consumer'],
    );
  });

  test('orders builders by definition runsBefore', () {
    final definitions = <String, BuilderOrderDefinition>{
      'early': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>['late'],
      ),
      'late': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>[],
      ),
    };

    expect(
      orderBuilders(
        <String>['early', 'late'],
        definitions,
        const <String, Iterable<String>>{},
      ),
      <String>['early', 'late'],
    );
  });

  test('orders builders by global runsBefore', () {
    final definitions = <String, BuilderOrderDefinition>{
      'early': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>[],
      ),
      'late': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>[],
      ),
    };

    expect(
      orderBuilders(
        <String>['early', 'late'],
        definitions,
        const <String, Iterable<String>>{
          'early': <String>['late'],
        },
      ),
      <String>['early', 'late'],
    );
  });

  test('reports builder ordering cycles', () {
    final definitions = <String, BuilderOrderDefinition>{
      'a': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>['b'],
      ),
      'b': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>['a'],
      ),
    };

    expect(
      () => orderBuilders(
        <String>['a', 'b'],
        definitions,
        const <String, Iterable<String>>{},
      ),
      throwsStateError,
    );
  });

  test('orders non-shared .dart consumer after addsToLibrary producer', () {
    final definitions = <String, BuilderOrderDefinition>{
      'aaa_producer': const BuilderOrderDefinition(
        requiredInputs: <String>[],
        buildExtensionOutputs: <Iterable<String>>[
          <String>['.txt'],
        ],
        runsBefore: <String>[],
        addsToLibrary: true,
      ),
      'zzz_consumer': const BuilderOrderDefinition(
        requiredInputs: <String>['.dart'],
        buildExtensionOutputs: <Iterable<String>>[],
        runsBefore: <String>[],
      ),
    };

    expect(
      orderBuilders(
        <String>['aaa_producer', 'zzz_consumer'],
        definitions,
        const {},
      ),
      <String>['aaa_producer', 'zzz_consumer'],
    );
  });

  test(
    'does not order addsToLibrary .dart consumer after addsToLibrary producer',
    () {
      final definitions = <String, BuilderOrderDefinition>{
        'aaa_producer': const BuilderOrderDefinition(
          requiredInputs: <String>[],
          buildExtensionOutputs: <Iterable<String>>[
            <String>['.txt'],
          ],
          runsBefore: <String>[],
          addsToLibrary: true,
        ),
        'zzz_consumer': const BuilderOrderDefinition(
          requiredInputs: <String>['.dart'],
          buildExtensionOutputs: <Iterable<String>>[],
          runsBefore: <String>[],
          addsToLibrary: true,
        ),
      };

      expect(
        orderBuilders(
          <String>['aaa_producer', 'zzz_consumer'],
          definitions,
          const {},
        ),
        <String>['zzz_consumer', 'aaa_producer'],
      );
    },
  );

  test('runnerOrdersSharedParts requires build_runner >= 2.17.2', () {
    expect(runnerOrdersSharedParts(null), isFalse);
    expect(runnerOrdersSharedParts('2.16.2'), isFalse);
    expect(runnerOrdersSharedParts('2.17.1'), isFalse);
    expect(runnerOrdersSharedParts('2.17.2'), isTrue);
    expect(runnerOrdersSharedParts('2.17.3'), isTrue);
    expect(runnerOrdersSharedParts('2.18.0'), isTrue);
    expect(runnerOrdersSharedParts('2.17.2-dev'), isFalse);
    expect(runnerOrdersSharedParts('2.17.2+build.1'), isTrue);
    expect(runnerOrdersSharedParts('not-a-version'), isFalse);
  });
}
