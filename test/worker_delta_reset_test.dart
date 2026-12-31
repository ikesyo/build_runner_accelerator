import 'dart:convert';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner/src/build/builder_filesystem.dart'
    show BuilderFilesystem;
import 'package:build_runner/src/build/library_cycle_graph/phased_asset_deps.dart'
    show PhasedAssetDeps;
import 'package:build_runner/src/build_plan/build_inputs.dart' show BuildInputs;
import 'package:build_runner_accelerator/src/worker_resolvers.dart'
    show WorkerResolversImpl;
import 'package:build_runner_accelerator/src/frontend_binary_resolver.dart'
    show buildRunnerAcceleratorVersion;
import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:build_runner_accelerator/src/resolver_host.dart'
    show ResolverInitializationProfile;
import 'package:build_runner_accelerator/src/worker_analysis_driver_model.dart'
    show WorkerAnalysisDriverModel;
import 'package:build_runner_accelerator/src/worker_runtime.dart';
import 'package:package_config/package_config.dart';
import 'package:test/test.dart';

Map<String, Object?> _writeBlob(
  Directory dir,
  String name,
  Map<String, List<int>> entries,
) {
  if (entries.isEmpty) {
    return <String, Object?>{
      'path': null,
      'length': 0,
      'index': <String, Object?>{},
    };
  }
  final file = File('${dir.path}/$name.blob');
  final builder = BytesBuilder(copy: false);
  final index = <String, Object?>{};
  var offset = 0;
  final keys = entries.keys.toList()..sort();
  for (final key in keys) {
    final bytes = entries[key]!;
    builder.add(bytes);
    index[key] = <String, Object?>{'offset': offset, 'length': bytes.length};
    offset += bytes.length;
  }
  file.writeAsBytesSync(builder.takeBytes());
  return <String, Object?>{
    'path': file.absolute.path,
    'length': offset,
    'index': index,
  };
}

// Observe the apply boundary while forwarding the real Analyzer restart.
class _ApplyProbe implements WorkerResolversImpl {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);

  _ApplyProbe(this.delegate);
  final WorkerResolversImpl delegate;
  late BuildInputs inputs;
  late bool cleared;
  bool failRestart = false;

  @override
  bool get isPoisoned => delegate.isPoisoned;

  @override
  PhasedAssetDeps phasedAssetDeps() => delegate.phasedAssetDeps();

  @override
  void reset({bool clearGraph = true}) {
    cleared = clearGraph;
    delegate.reset(clearGraph: clearGraph);
  }

  @override
  Future<void> takeLockAndStartBuild({
    required BuilderFilesystem builderFilesystem,
    required BuildInputs buildInputs,
  }) async {
    inputs = buildInputs;
    if (failRestart) throw StateError('injected Analyzer restart failure');
    await delegate.takeLockAndStartBuild(
      builderFilesystem: builderFilesystem,
      buildInputs: buildInputs,
    );
  }
}

void main() {
  late PackageConfig packageConfig;
  late Directory tempDir;

  setUpAll(() async {
    packageConfig = await loadPackageConfig(
      File('.dart_tool/package_config.json').absolute,
    );
  });

  setUp(() {
    tempDir = Directory.systemTemp.createTempSync('worker-delta-reset-');
  });

  tearDown(() {
    if (tempDir.existsSync()) {
      tempDir.deleteSync(recursive: true);
    }
  });

  Future<WorkerRuntime> startRuntime({
    String package = 'build_runner_accelerator',
    ResolverInitializationProfile? profile,
  }) async {
    final runtime = WorkerRuntime(
      packageConfig,
      profile ?? ResolverInitializationProfile(enabled: false),
    );
    addTearDown(runtime.close);
    await runtime.startBuild(
      package,
      phaseCount: 4,
      inputRestrictions: const <String, List<String>>{},
    );
    return runtime;
  }

  Future<void> receive(
    WorkerRuntime runtime, {
    Map<AssetId, List<int>> sources = const {},
    Map<AssetId, List<int>> cache = const {},
    Set<AssetId> deletedSources = const {},
    Set<AssetId> deletedCache = const {},
    Set<AssetId> releasedSources = const {},
    Set<AssetId> releasedCache = const {},
    bool incremental = true,
  }) {
    final ledger = runtime.resetState.receivedBaseline;
    List<String> keys(Iterable<AssetId> ids) => [for (final id in ids) '$id'];
    return runtime.resetResolverDelta(
      delta: WorkspaceResetDelta(
        epoch: ledger.epoch,
        base: ledger.baselineId,
        target: ledger.baselineId + 1,
        updatedSources: keys(sources.keys),
        updatedCache: keys(cache.keys),
        deletedSources: keys(deletedSources),
        deletedCache: keys(deletedCache),
        releasedSources: keys(releasedSources),
        releasedCache: keys(releasedCache),
      ),
      incremental: incremental,
      overlayBlob: _writeBlob(tempDir, 'receipt', {
        for (final entry in [...sources.entries, ...cache.entries])
          '${entry.key}': entry.value,
      }),
    );
  }

  Future<_ApplyProbe> apply(
    WorkerRuntime runtime, {
    bool failRestart = false,
  }) async {
    final probe = _ApplyProbe(runtime.resolver)..failRestart = failRestart;
    runtime.resolver = probe;
    try {
      await runtime.ensureResolverCurrent();
    } finally {
      runtime.resolver = probe.delegate;
    }
    return probe;
  }

  AssetId asset(String name) =>
      AssetId('build_runner_accelerator', 'lib/$name');

  test(
    'one put after a 40-asset baseline narrows pending and Analyzer inputs',
    () async {
      final runtime = await startRuntime();
      final baseline = {
        for (var i = 0; i < 40; i++)
          asset('gen$i.dart'): utf8.encode('class Generated$i {}'),
      };
      await receive(runtime, sources: baseline);
      await runtime.ensureResolverCurrent();
      final changed = baseline.keys.last;
      final unchanged = runtime.producedOutputs[baseline.keys.first]!;
      await receive(
        runtime,
        sources: {changed: utf8.encode('class Changed {}')},
      );
      expect(runtime.producedOutputs[baseline.keys.first], same(unchanged));
      expect(runtime.resetState.pendingReset!.updated, {changed});
      final probe = await apply(runtime);
      expect(probe.inputs.updatedSources, [changed]);
      expect(probe.inputs.deletedSources, isEmpty);
      await receive(runtime);
      expect((await apply(runtime)).inputs.updatedSources, isEmpty);
      expect(runtime.resetState.resetsApplied, 3);
    },
  );

  test(
    'empty receipt repairs moved, missing and recreated cache entries before release',
    () async {
      final runtime = await startRuntime();
      final moved = asset('moved.txt'),
          missing = asset('missing.txt'),
          tomb = asset('tomb.txt');
      await receive(
        runtime,
        sources: {
          moved: [1],
        },
        cache: {
          missing: [2],
        },
        deletedCache: {tomb},
      );
      await receive(
        runtime,
        cache: {
          moved: [1],
        },
      );
      await runtime.ensureResolverCurrent();
      runtime.producedOutputs[moved] = AssetContent.bytes([9]);
      runtime.producedOutputs.remove(missing);
      runtime.producedOutputs[tomb] = AssetContent.bytes([8]);
      runtime.readableCache
        ..clear()
        ..add(tomb);
      await receive(runtime);
      final ledger = runtime.resetState.receivedBaseline;
      expect(ledger.overlayCache, {
        moved: [1],
        missing: [2],
      });
      expect(ledger.overlaySources, isEmpty);
      expect(ledger.deletedCache, {tomb});
      for (final entry in ledger.overlayCache.entries) {
        expect(
          runtime.buildState.committedContentOf(entry.key)?.bytes,
          entry.value,
        );
        expect(runtime.readableCache, contains(entry.key));
      }
      expect(runtime.buildState.committedContentOf(tomb), isNull);
      expect(runtime.readableCache, isNot(contains(tomb)));
      final inputs = (await apply(runtime)).inputs;
      expect(inputs.updatedSources.toSet(), {moved, missing});
      expect(inputs.deletedSources.toSet(), {tomb});
      await receive(runtime, releasedCache: {moved});
      expect(runtime.producedOutputs[moved], isNull);
    },
  );

  test(
    'coalesced delete captures the prior generation and a later put supersedes it',
    () async {
      final runtime = await startRuntime();
      final a = asset('ordered.dart'), b = asset('other.txt');
      final first = utf8.encode('class A {}');
      await receive(runtime, sources: {a: first});
      final pending = runtime.resetState.pendingReset!;
      await receive(
        runtime,
        sources: {
          b: [2],
        },
      );
      await receive(runtime, deletedSources: {a});
      expect(pending.updated, {b});
      expect(pending.deleted, {a});
      expect(pending.supersededContents[a]?.bytes, first);
      await receive(runtime, sources: {a: utf8.encode('class B {}')});
      expect(pending.supersededContents, isEmpty);
      expect(pending.deleted, isEmpty);
      expect(pending.updated, {a, b});
      final inputs = (await apply(runtime)).inputs;
      expect(inputs.updatedSources.toSet(), {a, b});
      expect(
        runtime.buildState.committedContentOf(a)?.stringValue(),
        'class B {}',
      );
    },
  );

  test('retained bytes cannot mask a superseded directive change', () async {
    final runtime = await startRuntime();
    final id = asset('retained.dart');
    final original = utf8.encode("import 'a.dart';");
    await receive(runtime, sources: {id: original});
    await runtime.ensureResolverCurrent();

    await receive(runtime, sources: {id: utf8.encode("import 'b.dart';")});
    final retained = (await runtime.buildFilesystem.contentOf(id)).bytes;
    await receive(runtime, deletedSources: {id});
    retained.setAll(0, original);

    final probe = await apply(runtime);
    expect(probe.cleared, isTrue);
  });

  test('clean and poison recovery mark untouched target Dart keys', () async {
    final runtime = await startRuntime();
    final a = asset('stable.dart'), b = asset('pending.dart');
    final state = runtime.resetState;
    await receive(runtime, sources: {a: utf8.encode('class A {}')});
    await runtime.ensureResolverCurrent();
    await receive(runtime, sources: {b: utf8.encode('class B {}')});
    await receive(runtime, incremental: false);
    expect(state.resetsDiscarded, 1);
    expect(state.resetsReceived, 2);
    expect(state.unknownDirectiveKeys, containsAll(['$a', '$b']));
    await receive(runtime, sources: {a: utf8.encode('class Aa {}')});
    expect((await apply(runtime)).cleared, isTrue);
    await receive(runtime, deletedSources: {b});
    await expectLater(apply(runtime, failRestart: true), throwsStateError);
    expect(state.resolverPoisoned, isTrue);
    await receive(runtime);
    expect(state.resolverPoisoned, isFalse);
    expect(state.unknownDirectiveKeys, containsAll(['$a', '$b']));
    await receive(runtime, sources: {a: utf8.encode('class Aaa {}')});
    expect((await apply(runtime)).cleared, isTrue);
  });

  test(
    'seeded target transitions preserve ledger, committed bytes and receipt counters',
    () async {
      final runtime = await startRuntime();
      final rng = Random(6002);
      final ids = [for (var i = 0; i < 5; i++) asset('random$i.txt')];
      final target = <AssetId, ({bool cache, List<int>? bytes})>{};
      var received = 0, restarts = 0, applied = 0, deferred = 0, discarded = 0;
      var pending = false;
      for (var i = 0; i < 80; i++) {
        final id = ids[rng.nextInt(ids.length)];
        final old = target[id];
        final op = rng.nextInt(5);
        final cache = rng.nextBool();
        final release = op == 3 && old != null;
        if (op < 2) {
          final bytes = op == 0 ? [i] : <int>[];
          target[id] = (cache: cache, bytes: bytes);
          await receive(
            runtime,
            sources: cache ? {} : {id: bytes},
            cache: cache ? {id: bytes} : {},
          );
        } else if (op == 2) {
          target[id] = (cache: cache, bytes: null);
          await receive(
            runtime,
            deletedSources: cache ? {} : {id},
            deletedCache: cache ? {id} : {},
          );
        } else if (release) {
          target.remove(id);
          await receive(
            runtime,
            releasedSources: old.cache ? {} : {id},
            releasedCache: old.cache ? {id} : {},
          );
        } else {
          await receive(runtime);
        }
        if (release) {
          restarts++;
          if (pending) discarded++;
          pending = false;
        } else {
          received++;
          if (!pending) deferred++;
          pending = true;
        }
        if ((rng.nextBool() || i == 79) && pending) {
          await runtime.ensureResolverCurrent();
          restarts++;
          applied++;
          pending = false;
        }
        final state = runtime.resetState;
        expect(state.resetsApplied, applied);
        expect(state.resetsDeferred, deferred);
        expect(state.resetsCoalesced, received - deferred);
        expect(state.resetsDiscarded, discarded);
        expect(state.analyzerRestarts, restarts);
        expect(state.resetsReceived, received);
        final ledger = state.receivedBaseline;
        expect(ledger.baselineId, i + 1);
        for (final cache in [false, true]) {
          final entries = target.entries.where((e) => e.value.cache == cache);
          expect(cache ? ledger.overlayCache : ledger.overlaySources, {
            for (final e in entries)
              if (e.value.bytes != null) e.key: e.value.bytes,
          });
          expect(cache ? ledger.deletedCache : ledger.deletedSources, {
            for (final e in entries)
              if (e.value.bytes == null) e.key,
          });
        }
        for (final key in ids) {
          expect(runtime.producedOutputs[key]?.bytes, target[key]?.bytes);
          expect(
            runtime.buildState.committedContentOf(key)?.bytes,
            target[key]?.bytes,
          );
        }
      }
    },
  );

  void expectEquivalentState(WorkerRuntime full, WorkerRuntime delta) {
    expect(
      delta.producedOutputs.keys.toSet(),
      equals(full.producedOutputs.keys.toSet()),
    );
    for (final id in full.producedOutputs.keys) {
      expect(
        delta.producedOutputs[id]!.bytes,
        equals(full.producedOutputs[id]!.bytes),
        reason: 'producedOutputs mismatch for $id',
      );
    }
    for (final id in full.producedOutputs.keys) {
      expect(delta.readableCache.contains(id), full.readableCache.contains(id));
      expect(
        delta.buildState.committedContentOf(id)?.bytes,
        full.buildState.committedContentOf(id)?.bytes,
      );
    }
    expect(
      delta.resetState.resetsReceived,
      equals(full.resetState.resetsReceived),
    );
    expect(
      delta.resetState.resetsDeferred,
      equals(full.resetState.resetsDeferred),
    );
    expect(
      delta.resetState.resetsCoalesced,
      equals(full.resetState.resetsCoalesced),
    );
    expect(
      delta.resetState.analyzerRestarts,
      equals(full.resetState.analyzerRestarts),
    );
  }

  test(
    'delta processing matches full reset across updates, deletes, empty delta, and local producedOutputs',
    () async {
      final fullRuntime = await startRuntime();
      final deltaRuntime = await startRuntime();

      const pkg = 'build_runner_accelerator';
      final keepSrc = AssetId(pkg, 'lib/gen_keep.dart');
      final modSrc = AssetId(pkg, 'lib/gen_mod.dart');
      final delSrc = AssetId(pkg, 'lib/gen_del.dart');
      final emptySrc = AssetId(pkg, 'lib/gen_empty.dart');
      final cacheAsset = AssetId(pkg, 'lib/gen_cache.json');
      final localOnly = AssetId(pkg, 'lib/local_only.dart');

      // Step 1: initial baseline (epoch 1, 0 -> 10)
      final step1Entries = <String, List<int>>{
        '$keepSrc': utf8.encode('class Keep {}'),
        '$modSrc': utf8.encode('class ModV1 {}'),
        '$emptySrc': <int>[],
        '$cacheAsset': utf8.encode('{"v":1}'),
      };
      final step1Blob = _writeBlob(tempDir, 'step1', step1Entries);

      await fullRuntime.resetResolver(
        updatedSources: {keepSrc, modSrc, emptySrc},
        deletedSources: {delSrc},
        updatedCache: {cacheAsset},
        incremental: true,
        overlayBlob: step1Blob,
      );
      await deltaRuntime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 0,
          target: 10,
          updatedSources: ['$keepSrc', '$modSrc', '$emptySrc'],
          deletedSources: ['$delSrc'],
          updatedCache: ['$cacheAsset'],
          deletedCache: const <String>[],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: step1Blob,
      );
      expectEquivalentState(fullRuntime, deltaRuntime);
      final keepBufferRef =
          deltaRuntime.resetState.receivedBaseline.overlaySources[keepSrc]!;

      // Simulate worker locally writing producedOutputs between resets:
      // 1) overwriting an asset that stays unchanged in the next baseline,
      // 2) adding a local-only asset absent from both baselines.
      for (final rt in [fullRuntime, deltaRuntime]) {
        rt.producedOutputs[keepSrc] = AssetContent.bytes(
          utf8.encode('class LocalOverwrite {}'),
        );
        rt.producedOutputs[localOnly] = AssetContent.bytes(
          utf8.encode('class LocalOnly {}'),
        );
      }

      // Step 2: modify modSrc, recreate delSrc, delete cacheAsset; keepSrc and
      // emptySrc are unchanged so the delta omits them.
      final fullStep2Blob = _writeBlob(tempDir, 'full2', {
        '$keepSrc': utf8.encode('class Keep {}'),
        '$modSrc': utf8.encode('class ModV2 {}'),
        '$delSrc': utf8.encode('class Reborn {}'),
        '$emptySrc': <int>[],
      });
      final deltaStep2Blob = _writeBlob(tempDir, 'delta2', {
        '$modSrc': utf8.encode('class ModV2 {}'),
        '$delSrc': utf8.encode('class Reborn {}'),
      });
      await fullRuntime.resetResolver(
        updatedSources: {keepSrc, modSrc, delSrc, emptySrc},
        deletedCache: {cacheAsset},
        incremental: true,
        overlayBlob: fullStep2Blob,
      );
      await deltaRuntime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 10,
          target: 20,
          updatedSources: ['$modSrc', '$delSrc'],
          deletedSources: const <String>[],
          updatedCache: const <String>[],
          deletedCache: ['$cacheAsset'],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: deltaStep2Blob,
      );
      expectEquivalentState(fullRuntime, deltaRuntime);
      // Unchanged asset restored over worker's local overwrite; ledger retains
      // its pristine buffer while producedOutputs receives an isolated copy.
      expect(
        utf8.decode(deltaRuntime.producedOutputs[keepSrc]!.bytes),
        'class Keep {}',
      );
      expect(
        identical(
          deltaRuntime.resetState.receivedBaseline.overlaySources[keepSrc],
          keepBufferRef,
        ),
        isTrue,
      );
      expect(
        identical(deltaRuntime.producedOutputs[keepSrc]!.bytes, keepBufferRef),
        isFalse,
      );
      // Local-only output not in the baseline remains untouched on both paths.
      expect(deltaRuntime.producedOutputs.containsKey(localOnly), isTrue);

      // Step 3: empty delta (20 -> 25) still preserves the reset boundary.
      final emptyBlob = _writeBlob(tempDir, 'empty3', const {});
      await fullRuntime.resetResolver(
        updatedSources: {keepSrc, modSrc, delSrc, emptySrc},
        deletedCache: {cacheAsset},
        incremental: true,
        overlayBlob: fullStep2Blob,
      );
      await deltaRuntime.resetResolverDelta(
        delta: const WorkspaceResetDelta(
          epoch: 1,
          base: 20,
          target: 25,
          updatedSources: <String>[],
          deletedSources: <String>[],
          updatedCache: <String>[],
          deletedCache: <String>[],
          releasedSources: <String>[],
          releasedCache: <String>[],
        ),
        incremental: true,
        overlayBlob: emptyBlob,
      );
      expectEquivalentState(fullRuntime, deltaRuntime);
      expect(deltaRuntime.resetState.receivedBaseline.baselineId, 25);
      expect(deltaRuntime.resetState.resetsReceived, 3);
    },
  );

  test(
    'release drops reset-owned overrides and triggers a clean resolver rebuild',
    () async {
      final runtime = await startRuntime();
      const pkg = 'build_runner_accelerator';
      final srcAsset = AssetId(pkg, 'lib/rel_src.dart');
      final cacheAsset = AssetId(pkg, 'lib/rel_cache.json');

      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 0,
          target: 1,
          updatedSources: ['$srcAsset'],
          deletedSources: const <String>[],
          updatedCache: ['$cacheAsset'],
          deletedCache: const <String>[],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'rel1', {
          '$srcAsset': utf8.encode('class S {}'),
          '$cacheAsset': utf8.encode('{}'),
        }),
      );
      expect(runtime.producedOutputs.containsKey(srcAsset), isTrue);
      expect(runtime.producedOutputs.containsKey(cacheAsset), isTrue);
      expect(runtime.readableCache.contains(srcAsset), isTrue);
      expect(runtime.resetState.pendingReset, isNotNull);

      final restartsBefore = runtime.resetState.analyzerRestarts;
      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 1,
          target: 2,
          updatedSources: const <String>[],
          deletedSources: const <String>[],
          updatedCache: const <String>[],
          deletedCache: const <String>[],
          releasedSources: ['$srcAsset'],
          releasedCache: ['$cacheAsset'],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'rel2', const {}),
      );

      expect(runtime.resetState.receivedBaseline.baselineId, 2);
      expect(runtime.resetState.receivedBaseline.overlaySources, isEmpty);
      expect(runtime.resetState.receivedBaseline.overlayCache, isEmpty);
      expect(runtime.producedOutputs.containsKey(srcAsset), isFalse);
      expect(runtime.producedOutputs.containsKey(cacheAsset), isFalse);
      expect(runtime.readableCache.contains(srcAsset), isFalse);
      expect(runtime.resetState.pendingReset, isNull);
      expect(runtime.resetState.analyzerRestarts, restartsBefore + 1);
    },
  );

  test(
    'retained bytes cannot mutate committed content after a reset',
    () async {
      final runtime = await startRuntime();
      final a = asset('retained.txt');
      final original = utf8.encode('original');
      await receive(runtime, sources: {a: original});
      final retained = (await runtime.buildFilesystem.contentOf(a)).bytes;

      await receive(
        runtime,
        sources: {
          asset('other.txt'): [1],
        },
      );
      retained[0] ^= 0x20;
      await receive(runtime);

      expect(runtime.producedOutputs[a]!.bytes, original);
      expect(runtime.buildState.committedContentOf(a)!.bytes, original);
    },
  );

  test('reset discards a string decoded during a temporary mutation', () async {
    final runtime = await startRuntime();
    final a = asset('decoded.txt');
    final original = utf8.encode('original');
    await receive(runtime, sources: {a: original});
    final exposed = await runtime.buildFilesystem.contentOf(a);
    exposed.bytes[0] ^= 0x20;
    expect(exposed.stringValue(), 'Original');
    exposed.bytes[0] = original[0];

    await receive(runtime);
    final repaired = runtime.buildState.committedContentOf(a)!;
    expect(repaired.stringValue(), 'original');
    expect(repaired.bytes, original);
  });

  test(
    'in-place mutation of builder-visible bytes does not corrupt ledger replay',
    () async {
      final runtime = await startRuntime();
      const pkg = 'build_runner_accelerator';
      final asset = AssetId(pkg, 'lib/mutable_probe.dart');
      final original = utf8.encode('class Original {}');

      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 0,
          target: 1,
          updatedSources: ['$asset'],
          deletedSources: const <String>[],
          updatedCache: const <String>[],
          deletedCache: const <String>[],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'mut1', {'$asset': original}),
      );

      // Mutate the builder-visible buffer in place (as a builder calling
      // readAsBytes can).
      final builderVisible = await runtime.buildFilesystem.contentOf(asset);
      final mutatedByte = builderVisible.bytes[0] ^ 0x20;
      builderVisible.bytes[0] = mutatedByte;
      expect(runtime.producedOutputs[asset]!.bytes[0], mutatedByte);

      // An empty delta omits the asset and replays it from the ledger.
      await runtime.resetResolverDelta(
        delta: const WorkspaceResetDelta(
          epoch: 1,
          base: 1,
          target: 2,
          updatedSources: <String>[],
          deletedSources: <String>[],
          updatedCache: <String>[],
          deletedCache: <String>[],
          releasedSources: <String>[],
          releasedCache: <String>[],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'mut2', const {}),
      );

      final replayed = runtime.producedOutputs[asset]!.bytes;
      expect(replayed, equals(original));
      expect(replayed[0], isNot(equals(mutatedByte)));
      expect(
        identical(
          replayed,
          runtime.resetState.receivedBaseline.overlaySources[asset],
        ),
        isFalse,
      );
    },
  );

  test(
    'release preserves locally produced outputs that replaced reset state',
    () async {
      final runtime = await startRuntime();
      const pkg = 'build_runner_accelerator';
      final deletedThenWritten = AssetId(pkg, 'lib/del_then_written.dart');
      final overlayThenReplaced = AssetId(pkg, 'lib/overlay_replaced.json');
      final resetOwned = AssetId(pkg, 'lib/reset_owned.dart');

      // Step 1: baseline holds a deletion for deletedThenWritten and overlay
      // entries for overlayThenReplaced and resetOwned.
      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 0,
          target: 1,
          updatedSources: ['$resetOwned'],
          deletedSources: ['$deletedThenWritten'],
          updatedCache: ['$overlayThenReplaced'],
          deletedCache: const <String>[],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'rel_keep1', {
          '$resetOwned': utf8.encode('class ResetOwned {}'),
          '$overlayThenReplaced': utf8.encode('{"from":"reset"}'),
        }),
      );

      // Step 2: a local action writes deletedThenWritten and replaces
      // overlayThenReplaced, while leaving resetOwned untouched.
      final writtenBytes = utf8.encode('class ActionWritten {}');
      final replacedBytes = utf8.encode('{"from":"action"}');
      runtime.producedOutputs[deletedThenWritten] = AssetContent.bytes(
        writtenBytes,
      );
      runtime.producedOutputs[overlayThenReplaced] = AssetContent.bytes(
        replacedBytes,
      );
      // Stale cache entries for the locally written asset, seeded as if a
      // read happened before the local write.
      runtime.readCache[deletedThenWritten] = utf8.encode('stale');
      runtime.pathCache[deletedThenWritten] = 'stale/path.dart';
      runtime.readableCache.add(deletedThenWritten);

      // Step 3: delta releases all three assets.
      final restartsBefore = runtime.resetState.analyzerRestarts;
      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 1,
          target: 2,
          updatedSources: const <String>[],
          deletedSources: const <String>[],
          updatedCache: const <String>[],
          deletedCache: const <String>[],
          releasedSources: ['$deletedThenWritten', '$resetOwned'],
          releasedCache: ['$overlayThenReplaced'],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'rel_keep2', const {}),
      );

      // Action-owned values survive release; reset-owned value is evicted.
      expect(
        runtime.producedOutputs[deletedThenWritten]?.bytes,
        equals(writtenBytes),
      );
      expect(
        runtime.buildState.committedContentOf(deletedThenWritten)?.bytes,
        equals(writtenBytes),
      );
      expect(
        runtime.producedOutputs[overlayThenReplaced]?.bytes,
        equals(replacedBytes),
      );
      expect(runtime.producedOutputs.containsKey(resetOwned), isFalse);
      // Release invalidates the caches for every released asset, including
      // the locally replaced one whose produced value survived.
      expect(runtime.readCache.containsKey(deletedThenWritten), isFalse);
      expect(runtime.pathCache.containsKey(deletedThenWritten), isFalse);
      expect(runtime.readableCache.contains(deletedThenWritten), isFalse);
      // Conservative clean rebuild still runs on release.
      expect(runtime.resetState.pendingReset, isNull);
      expect(runtime.resetState.analyzerRestarts, restartsBefore + 1);
    },
  );

  test(
    'rejects epoch/base mismatch, overlapping sets, and bad blobs without mutating state',
    () async {
      final runtime = await startRuntime();
      const pkg = 'build_runner_accelerator';
      final a = AssetId(pkg, 'lib/a.dart');
      final b = AssetId(pkg, 'lib/b.dart');

      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 0,
          target: 7,
          updatedSources: ['$a'],
          deletedSources: const <String>[],
          updatedCache: const <String>[],
          deletedCache: const <String>[],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'good', {'$a': utf8.encode('v1')}),
      );

      void expectUnchanged() {
        final ledger = runtime.resetState.receivedBaseline;
        expect(ledger.epoch, 1);
        expect(ledger.baselineId, 7);
        expect(ledger.overlaySources.keys, [a]);
        expect(utf8.decode(ledger.overlaySources[a]!), 'v1');
        expect(ledger.overlayCache, isEmpty);
        expect(ledger.deletedSources, isEmpty);
        expect(ledger.deletedCache, isEmpty);
        expect(runtime.resetState.resetsReceived, 1);
        expect(utf8.decode(runtime.producedOutputs[a]!.bytes), 'v1');
      }

      final emptyBlob = _writeBlob(tempDir, 'empty', const {});
      // Stale epoch
      await expectLater(
        () => runtime.resetResolverDelta(
          delta: const WorkspaceResetDelta(
            epoch: 2,
            base: 7,
            target: 8,
            updatedSources: <String>[],
            deletedSources: <String>[],
            updatedCache: <String>[],
            deletedCache: <String>[],
            releasedSources: <String>[],
            releasedCache: <String>[],
          ),
          incremental: true,
          overlayBlob: emptyBlob,
        ),
        throwsFormatException,
      );
      expectUnchanged();

      // Stale base
      await expectLater(
        () => runtime.resetResolverDelta(
          delta: const WorkspaceResetDelta(
            epoch: 1,
            base: 0,
            target: 8,
            updatedSources: <String>[],
            deletedSources: <String>[],
            updatedCache: <String>[],
            deletedCache: <String>[],
            releasedSources: <String>[],
            releasedCache: <String>[],
          ),
          incremental: true,
          overlayBlob: emptyBlob,
        ),
        throwsFormatException,
      );
      expectUnchanged();

      // Overlapping operation sets (put + delete)
      await expectLater(
        () => runtime.resetResolverDelta(
          delta: WorkspaceResetDelta(
            epoch: 1,
            base: 7,
            target: 8,
            updatedSources: ['$b'],
            deletedSources: ['$b'],
            updatedCache: const <String>[],
            deletedCache: const <String>[],
            releasedSources: const <String>[],
            releasedCache: const <String>[],
          ),
          incremental: true,
          overlayBlob: _writeBlob(tempDir, 'overlap', {'$b': utf8.encode('x')}),
        ),
        throwsFormatException,
      );
      expectUnchanged();

      // Missing blob entry for a put key
      await expectLater(
        () => runtime.resetResolverDelta(
          delta: WorkspaceResetDelta(
            epoch: 1,
            base: 7,
            target: 8,
            updatedSources: ['$b'],
            deletedSources: const <String>[],
            updatedCache: const <String>[],
            deletedCache: const <String>[],
            releasedSources: const <String>[],
            releasedCache: const <String>[],
          ),
          incremental: true,
          overlayBlob: emptyBlob,
        ),
        throwsFormatException,
      );
      expectUnchanged();

      // Extra blob entry not in puts
      await expectLater(
        () => runtime.resetResolverDelta(
          delta: const WorkspaceResetDelta(
            epoch: 1,
            base: 7,
            target: 8,
            updatedSources: <String>[],
            deletedSources: <String>[],
            updatedCache: <String>[],
            deletedCache: <String>[],
            releasedSources: <String>[],
            releasedCache: <String>[],
          ),
          incremental: true,
          overlayBlob: _writeBlob(tempDir, 'extra', {'$b': utf8.encode('x')}),
        ),
        throwsFormatException,
      );
      expectUnchanged();

      // Truncated blob file
      final truncBlob = _writeBlob(tempDir, 'trunc', {
        '$b': utf8.encode('longer'),
      });
      File(truncBlob['path'] as String).writeAsBytesSync([1]);
      await expectLater(
        () => runtime.resetResolverDelta(
          delta: WorkspaceResetDelta(
            epoch: 1,
            base: 7,
            target: 8,
            updatedSources: ['$b'],
            deletedSources: const <String>[],
            updatedCache: const <String>[],
            deletedCache: const <String>[],
            releasedSources: const <String>[],
            releasedCache: const <String>[],
          ),
          incremental: true,
          overlayBlob: truncBlob,
        ),
        throwsFormatException,
      );
      expectUnchanged();
    },
  );

  test(
    'setPackage preserveState keeps delta ledger while clearing switches bump epoch',
    () async {
      final runtime = await startRuntime(package: 'build_runner_accelerator');
      expect(runtime.resetState.receivedBaseline.epoch, 1);
      expect(runtime.resetState.receivedBaseline.baselineId, 0);

      final src = AssetId('build_runner_accelerator', 'lib/x.dart');
      final cache = AssetId('build_runner_accelerator', 'lib/x.json');
      final deleted = AssetId('build_runner_accelerator', 'lib/del.dart');
      await runtime.resetResolverDelta(
        delta: WorkspaceResetDelta(
          epoch: 1,
          base: 0,
          target: 4,
          updatedSources: ['$src'],
          deletedSources: ['$deleted'],
          updatedCache: ['$cache'],
          deletedCache: const <String>[],
          releasedSources: const <String>[],
          releasedCache: const <String>[],
        ),
        incremental: true,
        overlayBlob: _writeBlob(tempDir, 'pkg1', {
          '$src': utf8.encode('x'),
          '$cache': utf8.encode('{}'),
        }),
      );
      expect(runtime.resetState.receivedBaseline.baselineId, 4);

      // preserveState retains the nonempty ledger and allows delta continuity.
      expect(await runtime.setPackage('build', preserveState: true), isTrue);
      final ledger = runtime.resetState.receivedBaseline;
      expect(ledger.epoch, 1);
      expect(ledger.baselineId, 4);
      expect(ledger.overlaySources.keys, [src]);
      expect(ledger.overlayCache.keys, [cache]);
      expect(ledger.deletedSources, {deleted});
      await receive(runtime);
      expect(runtime.resetState.receivedBaseline.epoch, 1);
      expect(runtime.resetState.receivedBaseline.baselineId, 5);

      // setPackage clears ledger and bumps epoch to 2.
      expect(await runtime.setPackage('build'), isFalse);
      expect(runtime.resetState.receivedBaseline.epoch, 2);
      expect(runtime.resetState.receivedBaseline.baselineId, 0);
      expect(runtime.resetState.receivedBaseline.overlaySources, isEmpty);

      // Switching back A -> B -> A bumps epoch to 3 and does not resurrect epoch 1.
      await runtime.setPackage('build_runner_accelerator');
      expect(runtime.resetState.receivedBaseline.epoch, 3);
      expect(runtime.resetState.receivedBaseline.baselineId, 0);
      expect(runtime.resetState.receivedBaseline.overlaySources, isEmpty);

      // Re-initialize via startBuild clears ledger and bumps epoch to 4.
      await runtime.startBuild(
        'build_runner_accelerator',
        phaseCount: 4,
        inputRestrictions: const <String, List<String>>{},
      );
      expect(runtime.resetState.receivedBaseline.epoch, 4);
      expect(runtime.resetState.receivedBaseline.baselineId, 0);
      expect(runtime.resetState.receivedBaseline.overlaySources, isEmpty);
    },
  );

  test(
    'worker process echoes delta epoch/target and set_package preserve_state',
    () async {
      final helper = File('test/reset_directives_worker.dart').absolute.path;
      final child = await Process.start(Platform.resolvedExecutable, [
        '--packages=${File('.dart_tool/package_config.json').absolute.path}',
        helper,
      ]);
      final reader = FrameReader(child.stdout);
      final writer = FrameWriter(child.stdin);
      addTearDown(() async {
        child.kill();
        await child.exitCode;
      });

      var seq = 0;
      Future<JsonMap> send(JsonMap message) async {
        final id = ++seq;
        await writer.send({'v': 1, 'id': id, ...message});
        final reply = await reader.next().timeout(const Duration(seconds: 60));
        expect(reply, isNotNull);
        expect(reply!['id'], id);
        return reply;
      }

      final init = await send({
        'type': 'initialize',
        'input_restrictions': <String, List<String>>{},
        'package': 'build_runner_accelerator',
        'phase_count': 4,
        'root': Directory.current.absolute.path,
        'resolver_mode': 'dart_local',
        'accelerator_version': buildRunnerAcceleratorVersion,
      });
      expect(init['type'], 'initialized');

      final asset = 'build_runner_accelerator|lib/delta_ipc_probe.dart';
      final blob1 = _writeBlob(tempDir, 'ipc1', {
        asset: utf8.encode('class DeltaProbe {}'),
      });
      final ack1 = await send({
        'type': 'reset_resolver',
        'epoch': 1,
        'base': 0,
        'target': 11,
        'asset_dict_add': [asset],
        'updated_sources': [0],
        'deleted_sources': <int>[],
        'updated_cache': <int>[],
        'deleted_cache': <int>[],
        'released_sources': <int>[],
        'released_cache': <int>[],
        'incremental': true,
        'overlay_blob': {
          'path': blob1['path'],
          'length': blob1['length'],
          'index': {'0': (blob1['index'] as Map)[asset]},
        },
      });
      expect(ack1, {
        'v': 1,
        'type': 'reset_resolver',
        'id': 2,
        'epoch': 1,
        'target': 11,
      });

      Future<JsonMap> sendEmptyDelta(int epoch, int base, int target) => send({
        'type': 'reset_resolver',
        'epoch': epoch,
        'base': base,
        'target': target,
        'asset_dict_add': <String>[],
        'updated_sources': <int>[],
        'deleted_sources': <int>[],
        'updated_cache': <int>[],
        'deleted_cache': <int>[],
        'released_sources': <int>[],
        'released_cache': <int>[],
        'incremental': true,
        'overlay_blob': {
          'path': null,
          'length': 0,
          'index': <String, Object?>{},
        },
      });

      // Stale base is rejected with an error without advancing the ledger.
      final badAck = await sendEmptyDelta(1, 0, 12);
      expect(badAck['type'], 'error');

      // set_package preserve_state: true echoes the flag and keeps epoch/base.
      expect(
        await send({
          'type': 'set_package',
          'package': 'build',
          'preserve_state': true,
        }),
        {
          'v': 1,
          'type': 'package_set',
          'id': 4,
          'package': 'build',
          'preserve_state': true,
        },
      );
      expect(await sendEmptyDelta(1, 11, 12), {
        'v': 1,
        'type': 'reset_resolver',
        'id': 5,
        'epoch': 1,
        'target': 12,
      });

      // Malformed or omitted preserve_state fails without mutating epoch/baseline.
      expect(
        (await send({
          'type': 'set_package',
          'package': 'build',
          'preserve_state': 'true',
        }))['type'],
        'error',
      );
      expect(
        (await send({'type': 'set_package', 'package': 'build'}))['type'],
        'error',
      );

      // preserve_state: false echoes false and bumps epoch.
      expect(
        await send({
          'type': 'set_package',
          'package': 'build_runner_accelerator',
          'preserve_state': false,
        }),
        {
          'v': 1,
          'type': 'package_set',
          'id': 8,
          'package': 'build_runner_accelerator',
          'preserve_state': false,
        },
      );
      expect(await sendEmptyDelta(2, 0, 3), {
        'v': 1,
        'type': 'reset_resolver',
        'id': 9,
        'epoch': 2,
        'target': 3,
      });
    },
    timeout: const Timeout(Duration(minutes: 2)),
  );

  test('resolver reset keeps the parsed batch AssetId cache', () async {
    final runtime = await startRuntime();
    final before = runtime.transport.resolveBatchBlockedAssets([
      'build_runner_accelerator|lib/a.dart',
      'build_runner_accelerator|lib/b.dart',
    ]);

    await runtime.resetResolver(incremental: true);

    final after = runtime.transport.resolveBatchBlockedAssets([
      'build_runner_accelerator|lib/a.dart',
      'build_runner_accelerator|lib/c.dart',
    ]);
    expect(identical(before, after), isFalse);
    expect(
      identical(before.lookup(asset('a.dart')), after.lookup(asset('a.dart'))),
      isTrue,
    );
  });

  test(
    'healthy clean restarts retain resolver across non-incremental, missing-overlay, repeated resets, and fingerprint survival',
    () async {
      final profile = ResolverInitializationProfile(enabled: true);
      final runtime = await startRuntime(profile: profile);
      final initialResolver = runtime.resolver;

      final unchanged = asset('unchanged.dart');
      final changed = asset('changed.dart');
      final missing = asset('missing.dart');
      runtime.producedOutputs[unchanged] = AssetContent.bytes(
        utf8.encode('class U {}'),
      );
      runtime.readCache[unchanged] = utf8.encode('class U {}');
      runtime.resolver.model.learnedApiFingerprints()[unchanged.toString()] = (
        digest: 'u1',
        fingerprint: 'fp-u1',
      );
      runtime.sentApiFingerprints[unchanged.toString()] = (
        digest: 'u1',
        fingerprint: 'fp-u1',
      );
      runtime.resolver.model.learnedApiFingerprints()[changed.toString()] = (
        digest: 'c1',
        fingerprint: 'fp-c1',
      );
      runtime.sentApiFingerprints[changed.toString()] = (
        digest: 'c1',
        fingerprint: 'fp-c1',
      );

      // Non-incremental clean reset.
      await runtime.resetResolver(
        updatedSources: {changed},
        incremental: false,
        overlayBlob: _writeBlob(tempDir, 'clean1', {
          '$changed': utf8.encode('class C2 {}'),
        }),
      );
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.producedOutputs.containsKey(unchanged), isTrue);
      expect(runtime.readCache.containsKey(unchanged), isTrue);
      expect(
        runtime.resolver.model.learnedApiFingerprints()[unchanged.toString()],
        (digest: 'u1', fingerprint: 'fp-u1'),
      );
      expect(runtime.sentApiFingerprints[unchanged.toString()], (
        digest: 'u1',
        fingerprint: 'fp-u1',
      ));
      expect(
        runtime.resolver.model.learnedApiFingerprints().containsKey(
          changed.toString(),
        ),
        isFalse,
      );
      expect(
        runtime.sentApiFingerprints.containsKey(changed.toString()),
        isFalse,
      );

      // Missing-overlay fallback.
      await runtime.resetResolver(updatedSources: {missing}, incremental: true);
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(
        runtime.resolver.model.learnedApiFingerprints()[unchanged.toString()],
        (digest: 'u1', fingerprint: 'fp-u1'),
      );

      // Repeated clean reset.
      await runtime.resetResolver(incremental: false);
      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);

      // Model-poison-only union forces clean restart and replaces resolver.
      final probe = _ModelPoisonProbe(initialResolver, poisoned: true);
      runtime.resolver = probe;
      expect(runtime.resetState.resolverPoisoned, isFalse);
      await runtime.resetResolver(incremental: true);
      expect(identical(runtime.resolver, probe), isFalse);
      expect(identical(runtime.resolver, initialResolver), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.resolver.isPoisoned, isFalse);
      expect(runtime.resetState.resolverPoisoned, isFalse);
    },
  );

  test(
    'delta release retains healthy resolver while invalidating released asset fingerprint',
    () async {
      final profile = ResolverInitializationProfile(enabled: true);
      final runtime = await startRuntime(profile: profile);
      final initialResolver = runtime.resolver;
      final kept = asset('kept_release.dart');
      final released = asset('released_fp.dart');

      await receive(
        runtime,
        sources: {
          kept: utf8.encode('class K {}'),
          released: utf8.encode('class R {}'),
        },
      );
      runtime.resolver.model.learnedApiFingerprints()[kept.toString()] = (
        digest: 'k1',
        fingerprint: 'fp-k1',
      );
      runtime.sentApiFingerprints[kept.toString()] = (
        digest: 'k1',
        fingerprint: 'fp-k1',
      );
      runtime.resolver.model.learnedApiFingerprints()[released.toString()] = (
        digest: 'r1',
        fingerprint: 'fp-r1',
      );
      runtime.sentApiFingerprints[released.toString()] = (
        digest: 'r1',
        fingerprint: 'fp-r1',
      );

      await receive(runtime, releasedSources: {released});

      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.resolver.model.learnedApiFingerprints()[kept.toString()], (
        digest: 'k1',
        fingerprint: 'fp-k1',
      ));
      expect(
        runtime.resolver.model.learnedApiFingerprints().containsKey(
          released.toString(),
        ),
        isFalse,
      );
      expect(
        runtime.sentApiFingerprints.containsKey(released.toString()),
        isFalse,
      );
    },
  );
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
  WorkerAnalysisDriverModel get model => delegate.model;

  @override
  void reset({bool clearGraph = true}) =>
      delegate.reset(clearGraph: clearGraph);
}
