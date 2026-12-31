import 'dart:convert';
import 'dart:io';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner_accelerator/src/remote_build_step.dart'
    show VisiblePackageAssetsEntry;
import 'package:build_runner_accelerator/src/reset_directives.dart'
    show ResetDirectiveContent;
import 'package:build_runner_accelerator/src/resolver_host.dart'
    show ResolverInitializationProfile;
import 'package:build_runner_accelerator/src/worker_reset.dart'
    show PendingResolverReset;
import 'package:build_runner_accelerator/src/worker_resolvers.dart'
    show WorkerResolversImpl;
import 'package:build_runner_accelerator/src/worker_runtime.dart';
import 'package:package_config/package_config.dart';
import 'package:test/test.dart';

class _NoopBuilder implements Builder {
  @override
  final buildExtensions = const {
    '.dart': ['.noop'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {}
}

class _ModelPoisonProbe implements WorkerResolversImpl {
  _ModelPoisonProbe(this.delegate, {required this.poisoned});

  final WorkerResolversImpl delegate;
  bool poisoned;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);

  @override
  bool get isPoisoned => poisoned || delegate.isPoisoned;

  @override
  void reset({bool clearGraph = true}) =>
      delegate.reset(clearGraph: clearGraph);
}

void main() {
  late PackageConfig packageConfig;

  setUpAll(() async {
    packageConfig = await loadPackageConfig(
      File('.dart_tool/package_config.json').absolute,
    );
  });

  Future<({WorkerRuntime runtime, ResolverInitializationProfile profile})>
  createStartedRuntime({
    String package = 'build_runner_accelerator',
    Map<String, List<String>> inputRestrictions =
        const <String, List<String>>{},
  }) async {
    final profile = ResolverInitializationProfile(enabled: true);
    final runtime = WorkerRuntime(packageConfig, profile);
    addTearDown(runtime.close);
    await runtime.startBuild(
      package,
      phaseCount: 4,
      inputRestrictions: inputRestrictions,
    );
    return (runtime: runtime, profile: profile);
  }

  test('setPackage retains a healthy resolver without replacement', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;

    await runtime.setPackage('build');

    expect(identical(runtime.resolver, initialResolver), isTrue);
    expect(profile.resolverReplacements, 0);
    expect(runtime.currentPackage, 'build');
    expect(runtime.buildStarted, isTrue);
  });

  test('setPackage reuses the cached BuildPackages view on return', () async {
    final (:runtime, profile: _) = await createStartedRuntime();
    final initial = runtime.buildPackages;

    await runtime.setPackage('build', preserveState: true);
    final switched = runtime.buildPackages;
    expect(identical(switched, initial), isFalse);
    expect(switched.currentPackage, 'build');

    await runtime.setPackage('build_runner_accelerator', preserveState: true);
    expect(identical(runtime.buildPackages, initial), isTrue);

    await runtime.setPackage('build', preserveState: true);
    expect(identical(runtime.buildPackages, switched), isTrue);
  });

  test('setPackage replaces a poisoned resolver and clears poison', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;
    runtime.resetState.resolverPoisoned = true;

    await runtime.setPackage('build');

    expect(identical(runtime.resolver, initialResolver), isFalse);
    expect(profile.resolverReplacements, 1);
    expect(runtime.resetState.resolverPoisoned, isFalse);
    expect(runtime.currentPackage, 'build');
    expect(runtime.buildStarted, isTrue);
  });

  test(
    'setPackage rejects unknown target before clearing poisoned recovery state',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      final initialEpoch = runtime.resetState.receivedBaseline.epoch;
      runtime.transport.applyAssetDigestUpdates(const {
        'build_runner_accelerator|lib/existing.dart': 'd1',
      });
      runtime.resetState.resolverPoisoned = true;

      await expectLater(
        () => runtime.setPackage(
          'unknown_package',
          assetDigestUpdates: const {'unknown_package|lib/a.dart': 'd2'},
          preserveState: true,
        ),
        throwsA(isA<StateError>()),
      );

      // Failed validation must leave poison, resolver, build, and transport
      // state intact so a corrected retry can still recover.
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.resetState.resolverPoisoned, isTrue);
      expect(runtime.currentPackage, 'build_runner_accelerator');
      expect(runtime.buildStarted, isTrue);
      expect(runtime.resetState.receivedBaseline.epoch, initialEpoch);
      expect(runtime.transport.assetDigests, {
        'build_runner_accelerator|lib/existing.dart': 'd1',
      });

      final preserved = await runtime.setPackage('build', preserveState: true);
      expect(preserved, isFalse);
      expect(identical(runtime.resolver, initialResolver), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.resetState.resolverPoisoned, isFalse);
      expect(runtime.currentPackage, 'build');
      expect(runtime.buildStarted, isTrue);
      expect(runtime.resetState.receivedBaseline.epoch, initialEpoch + 1);
    },
  );

  test(
    'setPackage rejects unknown target on healthy non-preserve switch without losing state',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      final initialEpoch = runtime.resetState.receivedBaseline.epoch;
      final cached = AssetId('build_runner_accelerator', 'lib/cached.dart');
      runtime.readCache[cached] = utf8.encode('cached');
      runtime.transport.applyAssetDigestUpdates(const {
        'build_runner_accelerator|lib/existing.dart': 'd1',
      });

      await expectLater(
        () => runtime.setPackage(
          'unknown_package',
          assetDigestUpdates: const {'unknown_package|lib/a.dart': 'd2'},
        ),
        throwsA(isA<StateError>()),
      );

      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.currentPackage, 'build_runner_accelerator');
      expect(runtime.buildStarted, isTrue);
      expect(runtime.resetState.receivedBaseline.epoch, initialEpoch);
      expect(utf8.decode(runtime.readCache[cached]!), 'cached');
      expect(runtime.transport.assetDigests, {
        'build_runner_accelerator|lib/existing.dart': 'd1',
      });

      expect(await runtime.setPackage('build'), isFalse);
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.currentPackage, 'build');
      expect(runtime.buildStarted, isTrue);
    },
  );

  test(
    'setPackage discards unapplied pending reset without replacing a healthy resolver',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      runtime.resetState.pendingReset = PendingResolverReset();

      await runtime.setPackage('build');

      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.resetState.pendingReset, isNull);
      expect(runtime.resetState.resetsDiscarded, 1);
      expect(runtime.resetState.resetsApplied, 0);
      expect(runtime.currentPackage, 'build');
      expect(runtime.buildStarted, isTrue);
    },
  );

  test(
    'startBuild continues to replace the resolver across re-initialization',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final firstResolver = runtime.resolver;

      await runtime.startBuild(
        'build',
        phaseCount: 4,
        inputRestrictions: const <String, List<String>>{},
      );
      final secondResolver = runtime.resolver;

      expect(identical(secondResolver, firstResolver), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.currentPackage, 'build');

      // Re-initializing for the same package still replaces the resolver.
      await runtime.startBuild(
        'build',
        phaseCount: 4,
        inputRestrictions: const <String, List<String>>{},
      );

      expect(identical(runtime.resolver, secondResolver), isFalse);
      expect(profile.resolverReplacements, 2);
    },
  );

  test('reset retains a healthy resolver and clears per-build state', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;
    final cached = AssetId('build_runner_accelerator', 'lib/cached.dart');
    var disposed = 0;
    final res = Resource<String>(() => 'live', dispose: (_) => disposed++);
    expect(await runtime.resourceManager.fetch(res), 'live');

    runtime.readCache[cached] = utf8.encode('cached');
    runtime.pathCache[cached] = '/tmp/cached.dart';
    runtime.readableCache.add(cached);
    runtime.visibleAssetsCache.put(
      (package: 'build_runner_accelerator', phase: 0, postProcess: false),
      VisiblePackageAssetsEntry(
        blockedAssets: <AssetId>{},
        sources: const ['lib/a.dart'],
        generated: const [],
      ),
    );
    runtime.producedOutputs[cached] = AssetContent.bytes(utf8.encode('out'));
    runtime.sentDepGraphValues[cached] = Object();
    runtime.sentApiFingerprints[cached.toString()] = (
      digest: 'd1',
      fingerprint: 'fp1',
    );
    runtime.resolver.model.learnedApiFingerprints()[cached.toString()] = (
      digest: 'd1',
      fingerprint: 'fp1',
    );
    runtime.builders[('test:builder', 'test:builder')] = _NoopBuilder();
    runtime.resetState.previousOverlayExtractions = {
      cached: ResetDirectiveContent('x'),
    };
    await runtime.drainPendingDepLoadsForPhase(2);
    expect(runtime.lastDepDrainPhase, 2);
    runtime.resetState.pendingReset = PendingResolverReset();

    await runtime.reset();

    expect(identical(runtime.resolver, initialResolver), isTrue);
    expect(profile.resolverReplacements, 0);
    expect(runtime.buildStarted, isTrue);
    expect(disposed, 1);
    expect(runtime.readCache, isEmpty);
    expect(runtime.pathCache, isEmpty);
    expect(runtime.readableCache, isEmpty);
    expect(runtime.visibleAssetsCache.keys, isEmpty);
    expect(runtime.producedOutputs, isEmpty);
    expect(runtime.sentDepGraphValues, isEmpty);
    expect(runtime.sentApiFingerprints, isEmpty);
    expect(runtime.resolver.model.learnedApiFingerprints(), isEmpty);
    expect(runtime.builders, isEmpty);
    expect(runtime.resetState.pendingReset, isNull);
    expect(runtime.resetState.resetsDiscarded, 1);
    expect(runtime.resetState.previousOverlayExtractions, isEmpty);
    expect(runtime.lastDepDrainPhase, -1);
  });

  test(
    'reset replaces resolver when resetState latch or model poison is set',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final first = runtime.resolver;
      runtime.resetState.resolverPoisoned = true;

      await runtime.reset();
      expect(identical(runtime.resolver, first), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.resetState.resolverPoisoned, isFalse);
      expect(runtime.buildStarted, isTrue);

      final second = runtime.resolver;
      final probe = _ModelPoisonProbe(second, poisoned: true);
      runtime.resolver = probe;
      expect(runtime.resetState.resolverPoisoned, isFalse);

      await runtime.reset();
      expect(identical(runtime.resolver, probe), isFalse);
      expect(identical(runtime.resolver, second), isFalse);
      expect(profile.resolverReplacements, 2);
      expect(runtime.resolver.isPoisoned, isFalse);
      expect(runtime.resetState.resolverPoisoned, isFalse);
      expect(runtime.buildStarted, isTrue);
    },
  );

  test(
    'reset rechecks poison after disposeAll before clearing per-build state',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      final res = Resource<String>(
        () => 'live',
        dispose: (_) {
          runtime.resetState.resolverPoisoned = true;
        },
      );
      await runtime.resourceManager.fetch(res);

      await runtime.reset();

      expect(identical(runtime.resolver, initialResolver), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.resetState.resolverPoisoned, isFalse);
      expect(runtime.buildStarted, isTrue);
    },
  );

  test(
    'reset latches poison on startup failure and recovers with replacement on retry',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      final savedPackage = runtime.currentPackage;
      runtime.currentPackage = null;

      await expectLater(runtime.reset(), throwsStateError);
      expect(runtime.buildStarted, isFalse);
      expect(runtime.resetState.resolverPoisoned, isTrue);
      // Initial failed attempt retained the healthy resolver before _startBuild failed.
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);

      runtime.currentPackage = savedPackage;
      await runtime.reset();

      expect(runtime.buildStarted, isTrue);
      expect(runtime.resetState.resolverPoisoned, isFalse);
      expect(identical(runtime.resolver, initialResolver), isFalse);
      expect(profile.resolverReplacements, 1);
    },
  );

  test(
    'restartCleanAfterReset retains healthy resolver, replaces when poisoned, and latches startup failure',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      final unchanged = AssetId('build_runner_accelerator', 'lib/keep.dart');
      runtime.producedOutputs[unchanged] = AssetContent.bytes(
        utf8.encode('keep'),
      );
      runtime.resolver.model.learnedApiFingerprints()[unchanged.toString()] = (
        digest: 'd1',
        fingerprint: 'fp1',
      );
      runtime.resetState.previousOverlayExtractions = {
        unchanged: ResetDirectiveContent('x'),
      };

      await runtime.restartCleanAfterReset();
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.buildStarted, isTrue);
      expect(runtime.producedOutputs.containsKey(unchanged), isTrue);
      expect(
        runtime.resolver.model.learnedApiFingerprints()[unchanged.toString()],
        (digest: 'd1', fingerprint: 'fp1'),
      );
      expect(runtime.resetState.previousOverlayExtractions, isEmpty);

      // Poisoned via model latch only.
      final probe = _ModelPoisonProbe(initialResolver, poisoned: true);
      runtime.resolver = probe;
      await runtime.restartCleanAfterReset();
      expect(identical(runtime.resolver, probe), isFalse);
      expect(identical(runtime.resolver, initialResolver), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.resolver.isPoisoned, isFalse);
      expect(runtime.buildStarted, isTrue);

      // Startup failure latches poison and leaves buildStarted false; retry replaces.
      final beforeFailure = runtime.resolver;
      final savedPackage = runtime.currentPackage;
      runtime.currentPackage = null;
      await expectLater(runtime.restartCleanAfterReset(), throwsStateError);
      expect(runtime.buildStarted, isFalse);
      expect(runtime.resetState.resolverPoisoned, isTrue);
      expect(identical(runtime.resolver, beforeFailure), isTrue);
      expect(profile.resolverReplacements, 1);

      runtime.currentPackage = savedPackage;
      await runtime.resetResolver(incremental: false);
      expect(runtime.buildStarted, isTrue);
      expect(runtime.resetState.resolverPoisoned, isFalse);
      expect(identical(runtime.resolver, beforeFailure), isFalse);
      expect(profile.resolverReplacements, 2);
    },
  );

  AssetId pkgAsset(String name) =>
      AssetId('build_runner_accelerator', 'lib/$name');

  test('setPackage preserveState keeps resolver, live FS, caches', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;

    final committed = pkgAsset('committed.dart');
    final localOnly = pkgAsset('local_only.dart');
    final cached = pkgAsset('cached.dart');
    final committedContent = AssetContent.bytes(utf8.encode('class C {}'));
    final localContent = AssetContent.bytes(utf8.encode('class L {}'));

    runtime.producedOutputs[committed] = committedContent;
    runtime.refreshActionFilesystem();
    runtime.producedOutputs[localOnly] = localContent;

    final liveFs = runtime.buildFilesystem;
    final liveState = runtime.buildState;
    final pending = PendingResolverReset();
    runtime.resetState.pendingReset = pending;
    runtime.readCache[cached] = utf8.encode('cached');
    runtime.pathCache[cached] = '/tmp/cached.dart';
    runtime.readableCache.add(cached);
    runtime.transport.applyAssetDigestUpdates(const {
      'build_runner_accelerator|lib/existing.dart': 'd1',
      'build_runner_accelerator|lib/removed.dart': 'd2',
    });

    var disposed = 0;
    final res = Resource<String>(() => 'live', dispose: (_) => disposed++);
    expect(await runtime.resourceManager.fetch(res), 'live');
    runtime.builders[('test:builder', 'test:builder')] = _NoopBuilder();
    const globKey = (
      package: 'build_runner_accelerator',
      phase: 0,
      postProcess: false,
    );
    const declinedKey = (package: 'build', phase: 1, postProcess: false);
    runtime.visibleAssetsCache.put(
      globKey,
      VisiblePackageAssetsEntry(
        blockedAssets: <AssetId>{},
        sources: const ['lib/a.dart'],
        generated: const [],
      ),
    );
    runtime.visibleAssetsCache.markDeclined(declinedKey);

    final preserved = await runtime.setPackage(
      'build',
      assetDigestUpdates: const {
        'build|lib/new.dart': 'd3',
        'build_runner_accelerator|lib/removed.dart': null,
      },
      preserveState: true,
    );

    expect(preserved, isTrue);
    expect(runtime.currentPackage, 'build');
    expect(identical(runtime.resolver, initialResolver), isTrue);
    expect(profile.resolverReplacements, 0);
    expect(identical(runtime.buildFilesystem, liveFs), isTrue);
    expect(identical(runtime.buildState, liveState), isTrue);
    expect(
      runtime.buildState.committedContentOf(committed),
      same(committedContent),
    );
    expect(runtime.producedOutputs[committed], same(committedContent));
    expect(runtime.producedOutputs[localOnly], same(localContent));
    expect(runtime.buildState.committedContentOf(localOnly), isNull);
    expect(utf8.decode(runtime.readCache[cached]!), 'cached');
    expect(runtime.pathCache[cached], '/tmp/cached.dart');
    expect(runtime.readableCache, contains(cached));
    expect(runtime.transport.assetDigests, {
      'build_runner_accelerator|lib/existing.dart': 'd1',
      'build|lib/new.dart': 'd3',
    });
    expect(identical(runtime.resetState.pendingReset, pending), isTrue);
    expect(runtime.resetState.resetsDiscarded, 0);
    expect(disposed, 1);
    expect(runtime.builders, isEmpty);
    expect(runtime.visibleAssetsCache.keys, isEmpty);
    expect(runtime.visibleAssetsCache.isDeclined(declinedKey), isFalse);
  });

  test('setPackage preserveState updates package view/restrictions', () async {
    final (:runtime, profile: _) = await createStartedRuntime(
      package: 'build_runner_accelerator',
      inputRestrictions: const {
        'build': ['lib/public/**'],
        'glob': ['lib/allowed/**'],
      },
    );
    final fs = runtime.buildFilesystem;
    expect(runtime.buildPackages['build_runner_accelerator']!.isOutput, isTrue);
    expect(runtime.buildPackages['build']!.isOutput, isFalse);

    expect(await runtime.setPackage('build', preserveState: true), isTrue);
    expect(identical(runtime.buildFilesystem, fs), isTrue);
    expect(identical(fs.buildPackages, runtime.buildPackages), isTrue);
    expect(runtime.buildPackages['build']!.isOutput, isTrue);
    expect(
      runtime.buildPackages['build_runner_accelerator']!.isOutput,
      isFalse,
    );
    expect(
      runtime.buildPackages['build']!.dependencies,
      contains('build_runner_accelerator'),
    );
    expect(
      runtime.buildPackages['build_runner_accelerator']!.dependencies,
      isEmpty,
    );

    void expectInvalid(AssetId id) => expect(
      () => fs.checkInvalidInput(id),
      throwsA(isA<InvalidInputException>()),
    );
    fs.checkInvalidInput(AssetId('build', 'lib/public/a.dart'));
    expectInvalid(AssetId('build', 'lib/src/private.dart'));
    fs.checkInvalidInput(AssetId('glob', 'lib/allowed/x.dart'));
    expectInvalid(AssetId('glob', 'lib/other.dart'));
    fs.checkInvalidInput(pkgAsset('private.dart'));
    expect(
      () => fs.checkInvalidInput(AssetId('unknown_package', 'lib/a.dart')),
      throwsA(isA<PackageNotFoundException>()),
    );
  });

  test('dep drain phase resets on a preserved package switch', () async {
    final (:runtime, profile: _) = await createStartedRuntime();

    await runtime.drainPendingDepLoadsForPhase(3);
    expect(runtime.lastDepDrainPhase, 3);

    expect(await runtime.setPackage('build', preserveState: true), isTrue);
    expect(runtime.lastDepDrainPhase, -1);

    // The new package's phase series starts below the previous package's
    // high-water mark; the drain must run again instead of leaving the
    // retained graph's expired loads to the next action.
    await runtime.drainPendingDepLoadsForPhase(1);
    expect(runtime.lastDepDrainPhase, 1);
    await runtime.drainPendingDepLoadsForPhase(1);
    expect(runtime.lastDepDrainPhase, 1);

    // A switch back also resets, so a first action at the same phase
    // number the previous package last drained still drains.
    expect(
      await runtime.setPackage('build_runner_accelerator', preserveState: true),
      isTrue,
    );
    expect(runtime.lastDepDrainPhase, -1);
    await runtime.drainPendingDepLoadsForPhase(1);
    expect(runtime.lastDepDrainPhase, 1);
  });

  test('preserveState poisoned fallback and startBuild full reset', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final asset = pkgAsset('poison.dart');
    var disposed = 0;
    final res = Resource<String>(() => 'r', dispose: (_) => disposed++);
    await runtime.resourceManager.fetch(res);
    runtime.builders[('test:builder', 'test:builder')] = _NoopBuilder();
    runtime.readCache[asset] = utf8.encode('cached');
    runtime.producedOutputs[asset] = AssetContent.bytes(utf8.encode('out'));
    runtime.resetState.pendingReset = PendingResolverReset();
    final initialResolver = runtime.resolver;
    final initialFs = runtime.buildFilesystem;

    runtime.resetState.resolverPoisoned = true;
    expect(await runtime.setPackage('build', preserveState: true), isFalse);
    expect(identical(runtime.resolver, initialResolver), isFalse);
    expect(identical(runtime.buildFilesystem, initialFs), isFalse);
    expect(profile.resolverReplacements, 1);
    expect(runtime.resetState.resolverPoisoned, isFalse);
    expect(disposed, 1);
    expect(runtime.builders, isEmpty);
    expect(runtime.readCache, isEmpty);
    expect(runtime.producedOutputs, isEmpty);
    expect(runtime.resetState.pendingReset, isNull);
    expect(runtime.resetState.receivedBaseline.epoch, 2);
    expect(runtime.resetState.receivedBaseline.baselineId, 0);

    final resolverBefore = runtime.resolver;
    final fsBefore = runtime.buildFilesystem;
    runtime.readCache[asset] = utf8.encode('next');
    runtime.producedOutputs[asset] = AssetContent.bytes(utf8.encode('next'));
    await runtime.startBuild(
      'build_runner_accelerator',
      phaseCount: 4,
      inputRestrictions: const <String, List<String>>{},
    );
    expect(identical(runtime.resolver, resolverBefore), isFalse);
    expect(identical(runtime.buildFilesystem, fsBefore), isFalse);
    expect(profile.resolverReplacements, 2);
    expect(runtime.readCache, isEmpty);
    expect(runtime.producedOutputs, isEmpty);
    expect(runtime.resetState.receivedBaseline.epoch, 3);
    expect(runtime.resetState.receivedBaseline.baselineId, 0);
  });
}
