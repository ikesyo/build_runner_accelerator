import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner/src/build/build_step_impl.dart' show BuildStepImpl;
import 'package:build_runner/src/build/input_tracker.dart' show InputTracker;
import 'package:build_runner_accelerator/src/protocol.dart'
    show FrameReader, FrameWriter, RpcSession;
import 'package:build_runner_accelerator/src/remote_build_step.dart'
    show VisiblePackageAssetsEntry;
import 'package:build_runner_accelerator/src/reset_directives.dart'
    show ResetDirectiveContent;
import 'package:build_runner_accelerator/src/resolver_host.dart'
    show ResolverInitializationProfile;
import 'package:build_runner_accelerator/src/resolver_metrics.dart'
    show ActionMetric, resolverActionMetrics;
import 'package:build_runner_accelerator/src/resolver_reads.dart'
    show collectResolverReads;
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

  test(
    'drain gate skips pending reset when graph has no expired entries and still enforces poison',
    () async {
      final (:runtime, profile: _) = await createStartedRuntime();
      final leaf = pkgAsset('_drain_gate_leaf.dart');
      final generated = pkgAsset('_drain_gate_other.g.dart');
      runtime.readCache[leaf] = utf8.encode('class Leaf {}\n');
      runtime.readableCache.add(leaf);

      // Seed the dep graph with a non-expired fixed entry at phase 0.
      runtime.io.beginAction(
        rpc: _missingRpc(),
        package: 'build_runner_accelerator',
        primaryInput: null,
        blockedAssets: const <AssetId>{},
      );
      try {
        final step = BuildStepImpl(
          inputId: leaf,
          expectedOutputs: const [],
          inputTracker: InputTracker(
            runtime.io.filesystem,
            primaryInput: leaf,
            builderLabel: 'test:builder',
          ),
          buildFilesystem: runtime.buildFilesystem,
          phase: 0,
          resolvers: runtime.resolver,
          resourceManager: runtime.resourceManager,
        );
        await runtime.resolver.model.resolverClosureOf(step, leaf);
      } finally {
        runtime.io.endAction();
      }
      expect(
        runtime.resolver.phasedAssetDeps().assetDeps.containsKey(leaf),
        isTrue,
      );

      // Queue an incremental reset without applying it yet.
      runtime.producedOutputs[generated] = AssetContent.bytes(
        utf8.encode('class Gen {}\n'),
      );
      await runtime.resetResolver(
        updatedSources: {generated},
        incremental: true,
      );
      final pendingBefore = runtime.resetState.pendingReset;
      expect(pendingBefore, isNotNull);
      expect(runtime.resetState.resetsApplied, 0);

      // Phase 1 drain sees no expired entries: must record the phase without
      // applying the pending reset.
      final drained = await runtime.drainPendingDepLoadsForPhase(1);
      expect(drained.reads, isEmpty);
      expect(drained.resolverReads, isEmpty);
      expect(runtime.lastDepDrainPhase, 1);
      expect(runtime.resetState.resetsApplied, 0);
      expect(identical(runtime.resetState.pendingReset, pendingBefore), isTrue);

      // Poisoned + non-expired graph must still force ensureResolverCurrent
      // and surface the poison failure rather than skipping.
      runtime.resetState.resolverPoisoned = true;
      await expectLater(
        runtime.drainPendingDepLoadsForPhase(2),
        throwsStateError,
      );
    },
  );

  test(
    'drain reloads expired entries after pending reset and isolates bookkeeping reads',
    () async {
      final (:runtime, profile: _) = await createStartedRuntime();
      final root = pkgAsset('_drain_expired_root.dart');
      final gen = pkgAsset('_drain_expired_gen.g.dart');
      final depOfGen = pkgAsset('_drain_expired_dep.dart');
      final unrelated = pkgAsset('_drain_expired_unrelated.dart');

      runtime.readCache[root] = utf8.encode(
        "import '_drain_expired_gen.g.dart';\nclass Root {}\n",
      );
      runtime.readCache[depOfGen] = utf8.encode('class DepOfGen {}\n');
      runtime.readCache[unrelated] = utf8.encode('class Unrelated {}\n');
      runtime.readableCache.addAll({root, depOfGen, unrelated});

      // Phase 0: `gen` is blocked so readPhased records an entry expiring
      // after phase 0.
      runtime.io.beginAction(
        rpc: _missingRpc(),
        package: 'build_runner_accelerator',
        primaryInput: null,
        blockedAssets: {gen},
      );
      try {
        final step = BuildStepImpl(
          inputId: root,
          expectedOutputs: const [],
          inputTracker: InputTracker(
            runtime.io.filesystem,
            primaryInput: root,
            builderLabel: 'test:builder',
          ),
          buildFilesystem: runtime.buildFilesystem,
          phase: 0,
          resolvers: runtime.resolver,
          resourceManager: runtime.resourceManager,
        );
        await runtime.resolver.model.resolverClosureOf(step, root);
      } finally {
        runtime.io.endAction();
      }
      expect(
        runtime.resolver.phasedAssetDeps().assetDeps[gen]?.expiresAfter,
        0,
      );

      // Commit `gen` via a pending incremental reset; its content imports
      // `depOfGen`.
      runtime.producedOutputs[gen] = AssetContent.bytes(
        utf8.encode("import '_drain_expired_dep.dart';\nclass Gen {}\n"),
      );
      await runtime.resetResolver(updatedSources: {gen}, incremental: true);
      expect(runtime.resetState.pendingReset, isNotNull);
      expect(runtime.resetState.resetsApplied, 0);

      // The unavailable entry is transmitted as an empty dep list first.
      expect(runtime.encodeDepGraphDelta({root}), {
        root.toString(): [gen.toString()],
        gen.toString(): <String>[],
      });

      // Phase 1 action for an unrelated input: drain must force the pending
      // reset, reload `gen` (and `depOfGen`), and return those bookkeeping
      // reads so the action can subtract them from its own reads.
      runtime.io.beginAction(
        rpc: _missingRpc(),
        package: 'build_runner_accelerator',
        primaryInput: null,
        blockedAssets: const <AssetId>{},
      );
      try {
        final drained = await runtime.drainPendingDepLoadsForPhase(1);
        expect(runtime.resetState.resetsApplied, 1);
        expect(runtime.resetState.pendingReset, isNull);
        expect(runtime.lastDepDrainPhase, 1);
        expect(drained.resolverReads, containsAll([gen, depOfGen]));
        expect(
          runtime.io.resolverObservedReads.difference(drained.resolverReads),
          isEmpty,
        );
        expect(
          runtime.resolver.phasedAssetDeps().assetDeps[gen]?.isComplete,
          isTrue,
        );
        expect(
          runtime.resolver.phasedAssetDeps().assetDeps[gen]?.lastValue.deps,
          contains(depOfGen),
        );
        // The reload refreshed the mirror/reverse index: encoding through
        // the original parent now emits gen's new edges (replacing the
        // empty list sent above) and depOfGen's empty list.
        expect(runtime.encodeDepGraphDelta({root}), {
          gen.toString(): [depOfGen.toString()],
          depOfGen.toString(): <String>[],
        });
        expect(runtime.encodeDepGraphDelta({root}), isEmpty);
      } finally {
        runtime.io.endAction();
      }
    },
  );

  test(
    'resolverDependencyCache is retained across reset receipts and recomputes changed assets',
    () async {
      final (:runtime, profile: _) = await createStartedRuntime();
      final unchanged = pkgAsset('_cache_retain_unchanged.dart');
      final changed = pkgAsset('_cache_retain_changed.dart');
      final condOld = pkgAsset('_cache_retain_cond_old.dart');
      final condNew = pkgAsset('_cache_retain_cond_new.dart');

      runtime.readCache[unchanged] = utf8.encode(
        "import '_cache_retain_cond_old.dart' if (dart.library.io) 'dart:io';\n",
      );
      runtime.readCache[changed] = utf8.encode(
        "import '_cache_retain_cond_old.dart' if (dart.library.io) 'dart:io';\n",
      );
      runtime.readCache[condOld] = utf8.encode('class Old {}\n');
      runtime.readCache[condNew] = utf8.encode('class New {}\n');

      Future<Set<AssetId>> collectFor(AssetId seed) async {
        runtime.io.beginAction(
          rpc: _missingRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const <AssetId>{},
        );
        try {
          runtime.io.observedReads.add(seed);
          await collectResolverReads(
            runtime.io,
            runtime.packageConfig,
            runtime.resolverDependencyCache,
          );
          return Set<AssetId>.of(runtime.io.observedReads);
        } finally {
          runtime.io.endAction();
        }
      }

      expect(await collectFor(unchanged), contains(condOld));
      expect(await collectFor(changed), contains(condOld));
      final countBeforeReset =
          runtime.resolverDependencyCache.scannedAssetCount;
      expect(countBeforeReset, greaterThanOrEqualTo(3));

      // Reset receipt updates `changed` and leaves `unchanged` intact.
      final updatedBytes = utf8.encode(
        "import '_cache_retain_cond_new.dart' if (dart.library.io) 'dart:io';\n",
      );
      runtime.producedOutputs[changed] = AssetContent.bytes(updatedBytes);
      await runtime.resetResolver(updatedSources: {changed}, incremental: true);

      // Entries survive the reset receipt.
      expect(
        runtime.resolverDependencyCache.scannedAssetCount,
        countBeforeReset,
      );

      // Unchanged asset hits in-memory cache without recomputing.
      resolverActionMetrics.beginAction();
      expect(await collectFor(unchanged), contains(condOld));
      expect(
        resolverActionMetrics[ActionMetric.resolverReadsMemoryHits],
        greaterThanOrEqualTo(2),
      );

      // Changed asset mismatches digest and recomputes its new conditional dep.
      runtime.readCache[changed] = updatedBytes;
      final afterChange = await collectFor(changed);
      expect(afterChange, contains(condNew));
      expect(afterChange, isNot(contains(condOld)));

      // A full build reset still clears resolverDependencyCache.
      await runtime.reset();
      expect(runtime.resolverDependencyCache.scannedAssetCount, 0);
    },
  );
}

RpcSession _missingRpc() {
  final responses = StreamController<List<int>>();
  final reader = FrameReader(responses.stream);
  final writer = FrameWriter(IOSink(_CanReadFalseConsumer(responses)));
  return RpcSession(reader, writer, buildId: 1, phase: 0, postProcess: false);
}

class _CanReadFalseConsumer implements StreamConsumer<List<int>> {
  _CanReadFalseConsumer(this._responses);

  final StreamController<List<int>> _responses;

  @override
  Future<void> addStream(Stream<List<int>> stream) async {
    final buffer = <int>[];
    await for (final chunk in stream) {
      buffer.addAll(chunk);
      while (buffer.length >= 4) {
        final len =
            (buffer[0] << 24) |
            (buffer[1] << 16) |
            (buffer[2] << 8) |
            buffer[3];
        if (buffer.length < 4 + len) break;
        final payloadBytes = buffer.sublist(4, 4 + len);
        buffer.removeRange(0, 4 + len);
        final message = jsonDecode(utf8.decode(payloadBytes)) as Map;
        final response = utf8.encode(
          jsonEncode(<String, dynamic>{
            'v': 1,
            'type': 'asset_response',
            'id': message['id'],
            'ok': true,
            'value': false,
          }),
        );
        _responses.add([
          (response.length >> 24) & 0xff,
          (response.length >> 16) & 0xff,
          (response.length >> 8) & 0xff,
          response.length & 0xff,
          ...response,
        ]);
      }
    }
  }

  @override
  Future<void> close() async {
    await _responses.close();
  }
}
