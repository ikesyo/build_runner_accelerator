import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:analyzer/dart/analysis/session.dart';
import 'package:analyzer/dart/analysis/uri_converter.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/element/element.dart';
import 'package:analyzer/src/clients/build_resolvers/build_resolvers.dart'
    show AnalysisDriverForPackageBuild;
import 'package:analyzer/src/dart/analysis/file_state.dart'
    show LibraryFileKind;
import 'package:analyzer/src/dart/analysis/uri_converter.dart'
    show DriverBasedUriConverter;
import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart' show AssetContent;
import 'package:build_runner/src/build/build_step_impl.dart' show BuildStepImpl;
import 'package:build_runner/src/build/input_tracker.dart' show InputTracker;
import 'package:build_runner/src/build/resolver/analysis_driver_filesystem.dart'
    show AssetIdExtensions;
import 'package:build_runner/src/build/library_cycle_graph/asset_deps.dart'
    show AssetDeps;
import 'package:build_runner/src/build_plan/build_inputs.dart' show BuildInputs;
import 'package:build_runner_accelerator/src/api_fingerprint.dart';
import 'package:build_runner_accelerator/src/asset_deps_cache.dart';
import 'package:build_runner_accelerator/src/asset_read_cache.dart';
import 'package:build_runner_accelerator/src/blake3.dart';
import 'package:build_runner_accelerator/src/current_build_runtime.dart';
import 'package:build_runner_accelerator/src/indexed_blob_store.dart';
import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:build_runner_accelerator/src/remote_build_step.dart';
import 'package:build_runner_accelerator/src/resolver_host.dart'
    show ResolverInitializationProfile;
import 'package:build_runner_accelerator/src/resolver_metrics.dart';
import 'package:build_runner_accelerator/src/worker_action_runner.dart';
import 'package:build_runner_accelerator/src/worker_analysis_driver_model.dart';
import 'package:build_runner_accelerator/src/worker_resolvers.dart';
import 'package:build_runner_accelerator/src/worker_runtime.dart';
import 'package:package_config/package_config.dart';
import 'package:test/test.dart';

void main() {
  final idA = AssetId('app', 'lib/a.dart');
  final idB = AssetId('app', 'lib/b.dart');
  const sourceA = 'int alpha() => 1;\n';
  const sourceB = 'String beta() => "b";\n';

  group('ApiFingerprintLedger', () {
    late Directory dir;
    late ApiFingerprintCache cache;

    setUp(() {
      final previousVersions = ApiFingerprintCache.packageLanguageVersions;
      addTearDown(
        () => ApiFingerprintCache.packageLanguageVersions = previousVersions,
      );
      ApiFingerprintCache.packageLanguageVersions = {'app': '3.13'};

      dir = Directory.systemTemp.createTempSync('api-fingerprint-ledger-');
      addTearDown(() => dir.deleteSync(recursive: true));
      cache = ApiFingerprintCache(
        store: IndexedBlobStore('${dir.path}/store.bin'),
      );
    });

    test('defaults to learning disabled and an empty learned map', () {
      final ledger = ApiFingerprintLedger();
      expect(ledger.learningEnabled, isFalse);
      expect(ledger.learned, isEmpty);
    });

    test('two ledgers do not share learning flag or learned entries', () {
      final ledgerA = ApiFingerprintLedger();
      final ledgerB = ApiFingerprintLedger();

      ledgerA.learningEnabled = true;
      expect(ledgerA.learningEnabled, isTrue);
      expect(ledgerB.learningEnabled, isFalse);

      ledgerA.record(idA, sourceA, cache: cache);
      expect(ledgerA.learned.keys, [idA.toString()]);
      expect(ledgerB.learned, isEmpty);

      ledgerB.record(idB, sourceB, cache: cache);
      expect(ledgerB.learned.keys, [idB.toString()]);

      ledgerA.clear();
      expect(ledgerA.learned, isEmpty);
      expect(ledgerB.learned.keys, [idB.toString()]);
    });

    test('invalidate removes only specified assets and clears their memos', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final keyB = idB.toString();
      final expectedDigestA = blake3Hex(utf8.encode(sourceA));
      final expectedFingerprintA = apiFingerprintForContent(
        sourceA,
        package: 'app',
      );
      expect(expectedFingerprintA, isNotNull);

      ledger.record(idA, sourceA, cache: cache);
      ledger.record(idB, sourceB, cache: cache);
      final entryB = ledger.learned[keyB];
      expect(entryB, isNotNull);

      // With identical content memoized, record returns early without
      // overwriting the learned entry.
      const sentinel = (digest: 'sentinel', fingerprint: 'sentinel');
      ledger.learned[keyA] = sentinel;
      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA], sentinel);

      // Invalidating idA drops both its learned value and its memos, while
      // leaving idB untouched.
      ledger.invalidate([idA]);
      expect(ledger.learned.containsKey(keyA), isFalse);
      expect(ledger.learned[keyB], entryB);

      // Recording the exact same sourceA instance after invalidate must
      // recompute rather than hit a stale memo.
      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA], (
        digest: expectedDigestA,
        fingerprint: expectedFingerprintA,
      ));
    });

    test('clear empties learned entries and resets memos', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final expectedDigestA = blake3Hex(utf8.encode(sourceA));
      final expectedFingerprintA = apiFingerprintForContent(
        sourceA,
        package: 'app',
      );

      ledger.record(idA, sourceA, cache: cache);
      ledger.record(idB, sourceB, cache: cache);
      expect(ledger.learned, hasLength(2));

      ledger.clear();
      expect(ledger.learned, isEmpty);

      // Re-recording the same content instance after clear repopulates learned.
      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA], (
        digest: expectedDigestA,
        fingerprint: expectedFingerprintA,
      ));
    });

    test('frontendDigest path binds cached entry only to matching bytes', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final digestA = blake3Hex(utf8.encode(sourceA));
      final digestB = blake3Hex(utf8.encode(sourceB));
      final fingerprintA = cache.fingerprintFor(
        digestA,
        sourceA,
        package: 'app',
      );
      final fingerprintB = apiFingerprintForContent(sourceB, package: 'app');
      expect(fingerprintA, isNotNull);
      expect(fingerprintB, isNotNull);

      ledger.record(idA, sourceA, cache: cache, frontendDigest: digestA);
      expect(ledger.learned[keyA], (
        digest: digestA,
        fingerprint: fingerprintA,
      ));

      // Newer content arriving under the stale snapshot digest must not reuse
      // the cached fingerprint for digestA.
      ledger.record(idA, sourceB, cache: cache, frontendDigest: digestA);
      expect(ledger.learned[keyA], (
        digest: digestB,
        fingerprint: fingerprintB,
      ));
    });

    test('record trusts a caller-supplied content digest', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final expectedFingerprintA = apiFingerprintForContent(
        sourceA,
        package: 'app',
      );

      // A digest the caller computed over this content is used as
      // given, not recomputed: the learned entry carries it verbatim.
      ledger.record(idA, sourceA, cache: cache, contentDigest: 'caller');
      expect(ledger.learned[keyA], (
        digest: 'caller',
        fingerprint: expectedFingerprintA,
      ));
    });

    test('frontendDigest verification uses the caller-supplied digest', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final digestA = blake3Hex(utf8.encode(sourceA));
      final digestB = blake3Hex(utf8.encode(sourceB));
      final fingerprintA = cache.fingerprintFor(
        digestA,
        sourceA,
        package: 'app',
      );
      final fingerprintB = apiFingerprintForContent(sourceB, package: 'app');
      expect(fingerprintA, isNotNull);
      expect(fingerprintB, isNotNull);

      // The supplied digest of the actual bytes (sourceB) does not
      // match the frontend digest (sourceA's), so the cached
      // fingerprint for digestA must not be bound to sourceB.
      ledger.record(
        idA,
        sourceB,
        cache: cache,
        frontendDigest: digestA,
        contentDigest: digestB,
      );
      expect(ledger.learned[keyA], (
        digest: digestB,
        fingerprint: fingerprintB,
      ));

      // When the supplied digest matches the frontend digest, the
      // cached fingerprint is bound exactly as the hashing path does.
      final ledger2 = ApiFingerprintLedger();
      ledger2.record(
        idA,
        sourceA,
        cache: cache,
        frontendDigest: digestA,
        contentDigest: digestA,
      );
      expect(ledger2.learned[keyA], (
        digest: digestA,
        fingerprint: fingerprintA,
      ));
    });

    test('closing AST model gate replaces memoized value with unavailable', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final digestA = blake3Hex(utf8.encode(sourceA));

      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA]?.fingerprint, isNotNull);

      debugSetAstModelSupported(false);
      addTearDown(() => debugSetAstModelSupported(null));

      // Even with the identical content string, closing the AST model gate must
      // record the unavailable marker instead of memo-hitting the old value.
      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA], (digest: digestA, fingerprint: null));

      // Subsequent visit with identical content while closed keeps unavailable.
      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA], (digest: digestA, fingerprint: null));
    });

    test('snapshot and restore roll back learned entries and memos', () {
      final ledger = ApiFingerprintLedger();
      final keyA = idA.toString();
      final keyB = idB.toString();
      final digestA = blake3Hex(utf8.encode(sourceA));
      final fingerprintA = apiFingerprintForContent(sourceA, package: 'app');
      final digestB = blake3Hex(utf8.encode(sourceB));
      final fingerprintB = apiFingerprintForContent(sourceB, package: 'app');

      ledger.record(idA, sourceA, cache: cache);
      final saved = ledger.snapshot();

      // Mutate learned entries and memos: overwrite idA with a new source and
      // add idB as a baseline query would.
      ledger.record(idA, sourceB, cache: cache);
      ledger.record(idB, sourceB, cache: cache);
      expect(ledger.learned[keyA], (
        digest: digestB,
        fingerprint: fingerprintB,
      ));
      expect(ledger.learned.containsKey(keyB), isTrue);

      ledger.restore(saved);
      expect(ledger.learned.keys, [keyA]);
      expect(ledger.learned[keyA], (
        digest: digestA,
        fingerprint: fingerprintA,
      ));

      // Changed content after the restore must not memo-hit either
      // restored memo map: recording sourceB recomputes both values
      // instead of keeping sourceA's fingerprint for new content.
      ledger.record(idA, sourceB, cache: cache);
      expect(ledger.learned[keyA], (
        digest: digestB,
        fingerprint: fingerprintB,
      ));
      ledger.restore(saved);

      // Verify _learnedContents/_learnedDigests memos were also restored:
      // idA still memo-hits on sourceA (keeping a sentinel), while idB's
      // memo was cleared so recording sourceB recomputes it.
      const sentinel = (digest: 'sentinel', fingerprint: 'sentinel');
      ledger.learned[keyA] = sentinel;
      ledger.record(idA, sourceA, cache: cache);
      expect(ledger.learned[keyA], sentinel);

      ledger.record(idB, sourceB, cache: cache);
      expect(ledger.learned[keyB], (
        digest: digestB,
        fingerprint: fingerprintB,
      ));
    });

    test(
      'dirty tracking records changes, ignores unchanged, clears on invalidate, and restores snapshots',
      () {
        final ledger = ApiFingerprintLedger();
        final keyA = idA.toString();
        final keyB = idB.toString();

        // Recording marks dirty; draining clears dirty.
        ledger.record(idA, sourceA, cache: cache);
        expect(ledger.dirtyKeys, {keyA});
        final drained1 = <String, LearnedApiFingerprint>{};
        ledger.drainDirty((k, v) => drained1[k] = v);
        expect(drained1.keys, [keyA]);
        expect(ledger.dirtyKeys, isEmpty);

        // Re-recording unchanged content (even as a distinct String instance)
        // does not re-mark dirty.
        final sourceACopy = String.fromCharCodes(sourceA.codeUnits);
        expect(identical(sourceA, sourceACopy), isFalse);
        ledger.record(idA, sourceACopy, cache: cache);
        expect(ledger.dirtyKeys, isEmpty);

        // Closing the AST gate transitions value to unavailable (marks dirty);
        // repeating with a new string instance while closed stays identical and
        // does not re-mark dirty.
        debugSetAstModelSupported(false);
        addTearDown(() => debugSetAstModelSupported(null));
        ledger.record(idA, sourceA, cache: cache);
        expect(ledger.dirtyKeys, {keyA});
        expect(ledger.learned[keyA]?.fingerprint, isNull);
        ledger.drainDirty((_, _) {});
        ledger.record(idA, sourceACopy, cache: cache);
        expect(ledger.dirtyKeys, isEmpty);
        debugSetAstModelSupported(null);

        // Invalidate removes dirty key before drain and allows identical relearn
        // to mark dirty again.
        ledger.record(idB, sourceB, cache: cache);
        expect(ledger.dirtyKeys, {keyB});
        ledger.invalidate([idB]);
        expect(ledger.dirtyKeys, isEmpty);
        ledger.record(idB, sourceB, cache: cache);
        expect(ledger.dirtyKeys, {keyB});

        // Snapshot/restore carries an independent copy of the dirty set.
        final saved = ledger.snapshot();
        ledger.record(idA, sourceB, cache: cache);
        expect(ledger.dirtyKeys, {keyA, keyB});
        ledger.drainDirty((_, _) {});
        expect(ledger.dirtyKeys, isEmpty);

        ledger.restore(saved);
        expect(ledger.dirtyKeys, {keyB});
        // Mutating after restore must not corrupt the saved snapshot.
        ledger.drainDirty((_, _) {});
        expect(ledger.dirtyKeys, isEmpty);
        ledger.restore(saved);
        expect(ledger.dirtyKeys, {keyB});
      },
    );
  });

  group('WorkerAnalysisDriverModel', () {
    test('two instances isolate fingerprintLearningEnabled', () {
      final modelA = WorkerAnalysisDriverModel();
      final modelB = WorkerAnalysisDriverModel();

      expect(modelA.fingerprintLearningEnabled, isFalse);
      expect(modelB.fingerprintLearningEnabled, isFalse);

      modelA.setFingerprintLearningEnabled(true);
      expect(modelA.fingerprintLearningEnabled, isTrue);
      expect(modelB.fingerprintLearningEnabled, isFalse);

      modelB.setFingerprintLearningEnabled(true);
      modelA.setFingerprintLearningEnabled(false);
      expect(modelA.fingerprintLearningEnabled, isFalse);
      expect(modelB.fingerprintLearningEnabled, isTrue);
    });

    test(
      'two instances isolate learnedApiFingerprints, invalidate, and clear',
      () {
        final modelA = WorkerAnalysisDriverModel();
        final modelB = WorkerAnalysisDriverModel();
        final keyA = idA.toString();
        final keyB = idB.toString();
        const entryA = (digest: 'digest-a', fingerprint: 'fp-a');
        const entryB = (digest: 'digest-b', fingerprint: 'fp-b');

        expect(modelA.learnedApiFingerprints(), isEmpty);
        expect(modelB.learnedApiFingerprints(), isEmpty);
        expect(
          modelA.learnedApiFingerprints(),
          isNot(same(modelB.learnedApiFingerprints())),
        );

        modelA.learnedApiFingerprints()[keyA] = entryA;
        modelA.learnedApiFingerprints()[keyB] = entryB;
        modelB.learnedApiFingerprints()[keyA] = entryA;

        modelA.invalidatePendingFingerprints([idA]);
        expect(modelA.learnedApiFingerprints().containsKey(keyA), isFalse);
        expect(modelA.learnedApiFingerprints()[keyB], entryB);
        expect(modelB.learnedApiFingerprints()[keyA], entryA);

        modelA.clearLearnedApiFingerprints();
        expect(modelA.learnedApiFingerprints(), isEmpty);
        expect(modelB.learnedApiFingerprints()[keyA], entryA);
      },
    );

    test('snapshotApiFingerprintLedger and restoreApiFingerprintLedger', () {
      final model = WorkerAnalysisDriverModel();
      final keyA = idA.toString();
      final keyB = idB.toString();
      const entryA = (digest: 'digest-a', fingerprint: 'fp-a');
      const entryB = (digest: 'digest-b', fingerprint: 'fp-b');

      model.learnedApiFingerprints()[keyA] = entryA;
      final saved = model.snapshotApiFingerprintLedger();

      model.learnedApiFingerprints()[keyB] = entryB;
      model.learnedApiFingerprints().remove(keyA);
      expect(model.learnedApiFingerprints().keys, [keyB]);

      model.restoreApiFingerprintLedger(saved);
      expect(model.learnedApiFingerprints(), {keyA: entryA});
    });

    test(
      'updateDriver falls back conservatively with full unfiltered paths on unsupported driver shape and poisons on failure',
      () async {
        final model = WorkerAnalysisDriverModel();
        final summaries = <DriverUpdateSummary>[];
        model.onDriverUpdateForTesting = summaries.add;
        var poisonedCalls = 0;
        model.onDriverPoisoned = () => poisonedCalls++;

        final io = RemoteAssetReaderWriter(
          readCache: AssetReadCache({
            idA: utf8.encode(sourceA),
            idB: utf8.encode(sourceB),
          }),
          readableCache: {idA, idB},
        );
        final packages = buildPackagesFor(
          PackageConfig([Package('app', Uri.file('/app/'))]),
          'app',
        );
        final buildState = RemoteBuildState(
          {'app'},
          phaseCount: 2,
          committedContents: {
            idA: AssetContent.string(sourceA),
            idB: AssetContent.string(sourceB),
          },
        );
        final fs = RemoteBuilderFilesystem(
          buildPackages: packages,
          buildState: buildState,
          readerWriter: io,
          inputRestrictions: const {},
        );
        await model.takeLockAndStartBuild(
          builderFilesystem: fs,
          buildInputs: cleanBuildInputs(),
        );
        addTearDown(() => model.endBuildAndUnlock());

        final fakeDriver = _RecordingDriver();
        Future<void> runUpdate(
          RemoteBuilderFilesystem currentFs,
          AssetId entrypoint,
        ) {
          io.beginAction(
            rpc: _missingRpc(),
            package: 'app',
            primaryInput: null,
            blockedAssets: const {},
          );
          final step = BuildStepImpl(
            inputId: entrypoint,
            expectedOutputs: const [],
            inputTracker: InputTracker(
              io.filesystem,
              primaryInput: entrypoint,
              builderLabel: 'test:builder',
            ),
            buildFilesystem: currentFs,
            phase: 0,
            resolvers: _UnusedResolvers(),
            resourceManager: ResourceManager(),
          );
          return model
              .updateDriver(
                withDriver: (fn) => fn(fakeDriver),
                buildStep: step,
                entrypoint: entrypoint,
                transitive: false,
              )
              .whenComplete(io.endAction);
        }

        // Unsupported driver shape (no DriverBasedUriConverter): must NOT skip
        // either path and must forward the full unfiltered change set.
        expect(
          model.filesystem.changedPaths,
          unorderedEquals([idA.asPath, idB.asPath]),
        );
        await runUpdate(fs, idA);
        expect(
          fakeDriver.changedPaths,
          unorderedEquals([idA.asPath, idB.asPath]),
        );
        expect(fakeDriver.applyCount, 1);
        expect(summaries, hasLength(1));
        expect(summaries.single.fastPathEligible, isFalse);
        expect(summaries.single.fellBackToStock, isTrue);
        expect(summaries.single.unseenSkipped, 0);
        expect(summaries.single.unchangedSkipped, 0);
        expect(summaries.single.stockNotifiedCount, 2);

        // If the stock apply throws after changedPaths was cleared, the model
        // must poison itself and refuse subsequent updates.
        model.endBuildAndUnlock(clearGraph: false);
        final fs2 = RemoteBuilderFilesystem(
          buildPackages: packages,
          buildState: RemoteBuildState(
            {'app'},
            phaseCount: 2,
            committedContents: {
              idA: AssetContent.string('int alpha() => 2;\n'),
            },
          ),
          readerWriter: io,
          inputRestrictions: const {},
        );
        await model.takeLockAndStartBuild(
          builderFilesystem: fs2,
          buildInputs: cleanBuildInputs(),
        );
        fakeDriver.reset();
        fakeDriver.throwOnApply = StateError('injected apply failure');

        await expectLater(runUpdate(fs2, idA), throwsA(isA<StateError>()));
        expect(model.isPoisoned, isTrue);
        expect(poisonedCalls, 1);

        // Subsequent update fails closed before touching the driver again.
        fakeDriver.reset();
        await expectLater(runUpdate(fs2, idA), throwsA(isA<StateError>()));
        expect(fakeDriver.changedPaths, isEmpty);
        expect(fakeDriver.applyCount, 0);
      },
    );

    test(
      'real driver falls back conservatively when priorityFiles, addedFiles, or evicted knownFilePaths are present',
      () async {
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        const pkg = 'build_runner_accelerator';
        final libA = AssetId(pkg, 'lib/_spike_fallback_a.dart');
        final libB = AssetId(pkg, 'lib/_spike_fallback_b.dart');
        const srcA = 'class FallbackA {}\n';
        const srcB = 'class FallbackB {}\n';

        final resolvers = WorkerResolversImpl.custom(
          packageConfig: packageConfig,
        );
        final summaries = <DriverUpdateSummary>[];
        resolvers.model.onDriverUpdateForTesting = summaries.add;

        final buildPackages = buildPackagesFor(packageConfig, pkg);
        final io = RemoteAssetReaderWriter(
          readCache: AssetReadCache({
            libA: utf8.encode(srcA),
            libB: utf8.encode(srcB),
          }),
          readableCache: {libA, libB},
        );
        final resourceManager = ResourceManager();
        addTearDown(resourceManager.disposeAll);
        addTearDown(() => resolvers.reset());

        Future<RemoteBuilderFilesystem> startClean(
          Map<AssetId, AssetContent> committed,
        ) async {
          final state = RemoteBuildState(
            buildPackages.packages.keys.toSet(),
            phaseCount: 2,
            committedContents: committed,
          );
          final fs = RemoteBuilderFilesystem(
            buildPackages: buildPackages,
            buildState: state,
            readerWriter: io,
            inputRestrictions: const {},
          );
          await resolvers.takeLockAndStartBuild(
            builderFilesystem: fs,
            buildInputs: cleanBuildInputs(),
          );
          return fs;
        }

        Future<LibraryElement> resolveLib(
          RemoteBuilderFilesystem fs,
          AssetId target,
        ) async {
          io.beginAction(
            rpc: _missingRpc(),
            package: pkg,
            primaryInput: null,
            blockedAssets: const {},
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                io.filesystem,
                primaryInput: target,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: fs,
              phase: 0,
              resolvers: resolvers,
              resourceManager: resourceManager,
            );
            final r = await resolvers.get(step);
            try {
              return await r.libraryFor(target);
            } finally {
              r.release();
            }
          } finally {
            io.endAction();
          }
        }

        final fs0 = await startClean({
          libA: AssetContent.string(srcA),
          libB: AssetContent.string(srcB),
        });
        final elemA = await resolveLib(fs0, libA);
        final internalDriver =
            (elemA.session.uriConverter as DriverBasedUriConverter).driver;

        // 1. priorityFiles non-empty -> fast path ineligible -> full unfiltered
        // stock notification (even though libA is unchanged and libB is unseen).
        resolvers.reset(clearGraph: false);
        final fs1 = await startClean({
          libA: AssetContent.string(srcA),
          libB: AssetContent.string(srcB),
        });
        expect(
          resolvers.model.filesystem.changedPaths,
          containsAll([libA.asPath, libB.asPath]),
        );
        internalDriver.priorityFiles = [libA.asPath];
        summaries.clear();
        await resolveLib(fs1, libA);
        expect(summaries, hasLength(1));
        expect(summaries.single.fastPathEligible, isFalse);
        expect(summaries.single.fellBackToStock, isTrue);
        expect(summaries.single.unseenSkipped, 0);
        expect(summaries.single.unchangedSkipped, 0);
        expect(
          summaries.single.stockNotifiedCount,
          summaries.single.totalChanged,
        );
        internalDriver.priorityFiles = const [];

        // 2. addedFiles non-empty -> fast path ineligible -> full unfiltered
        // stock notification.
        resolvers.reset(clearGraph: false);
        final fsAdded = await startClean({
          libA: AssetContent.string(srcA),
          libB: AssetContent.string(srcB),
        });
        internalDriver.addFile(libA.asPath);
        await internalDriver.applyPendingFileChanges();
        expect(internalDriver.addedFiles, contains(libA.asPath));
        summaries.clear();
        await resolveLib(fsAdded, libA);
        expect(summaries, hasLength(1));
        expect(summaries.single.fastPathEligible, isFalse);
        expect(summaries.single.fellBackToStock, isTrue);
        expect(summaries.single.unseenSkipped, 0);
        expect(summaries.single.unchangedSkipped, 0);
        expect(
          summaries.single.stockNotifiedCount,
          summaries.single.totalChanged,
        );
        internalDriver.removeFile(libA.asPath);
        await internalDriver.applyPendingFileChanges();
        // Reload libA into fsState after removeFile cleared files.
        await resolveLib(fsAdded, libA);

        // 3. Evicted path still in knownFilePaths without an active FileState ->
        // unexpected discrepancy -> fall back to full unfiltered stock loop.
        resolvers.reset(clearGraph: false);
        final fs2 = await startClean({
          libA: AssetContent.string(srcA),
          libB: AssetContent.string(srcB),
        });
        internalDriver.fsState.changeFile(libA.asPath);
        expect(internalDriver.fsState.getExistingFromPath(libA.asPath), isNull);
        expect(
          internalDriver.fsState.knownFilePaths.contains(libA.asPath),
          isTrue,
        );
        summaries.clear();
        final elemA2 = await resolveLib(fs2, libA);
        expect(elemA2.classes.map((c) => c.name), ['FallbackA']);
        expect(summaries, hasLength(1));
        expect(summaries.single.fastPathEligible, isTrue);
        expect(summaries.single.fellBackToStock, isTrue);
        expect(
          summaries.single.stockNotifiedCount,
          summaries.single.totalChanged,
        );

        // 4. Reciprocal discrepancy: active FileState missing from
        // knownFilePaths -> fall back to full unfiltered stock loop.
        resolvers.reset(clearGraph: false);
        final fs3 = await startClean({
          libA: AssetContent.string(srcA),
          libB: AssetContent.string(srcB),
        });
        expect(
          internalDriver.fsState.getExistingFromPath(libA.asPath),
          isNotNull,
        );
        internalDriver.fsState.knownFilePaths.remove(libA.asPath);
        expect(
          internalDriver.fsState.knownFilePaths.contains(libA.asPath),
          isFalse,
        );
        summaries.clear();
        final elemA3 = await resolveLib(fs3, libA);
        expect(elemA3.classes.map((c) => c.name), ['FallbackA']);
        expect(summaries, hasLength(1));
        expect(summaries.single.fastPathEligible, isTrue);
        expect(summaries.single.fellBackToStock, isTrue);
        expect(summaries.single.unseenSkipped, 0);
        expect(summaries.single.unchangedSkipped, 0);
        expect(
          summaries.single.stockNotifiedCount,
          summaries.single.totalChanged,
        );
      },
    );

    test(
      'real driver skips unseen and unchanged paths across clean restarts, delete/recreate, edit/restore, and package switches',
      () async {
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        const pkg = 'build_runner_accelerator';
        final libA = AssetId(pkg, 'lib/_spike_unchanged_a.dart');
        final partA = AssetId(pkg, 'lib/_spike_unchanged_a.g.dart');
        final libUnseen = AssetId(pkg, 'lib/_spike_unseen_u.dart');

        const srcLibA = "part '_spike_unchanged_a.g.dart';\nclass OwnerA {}\n";
        const srcPartAV1 =
            "part of '_spike_unchanged_a.dart';\nclass PartV1 {}\n";
        const srcPartAV2 =
            "part of '_spike_unchanged_a.dart';\nclass PartV2 {}\n";
        const srcUnseen = 'class NeverResolved {}\n';

        final resolvers = WorkerResolversImpl.custom(
          packageConfig: packageConfig,
        );
        final summaries = <DriverUpdateSummary>[];
        resolvers.model.onDriverUpdateForTesting = summaries.add;

        final buildPackages = buildPackagesFor(packageConfig, pkg);
        final readableCache = <AssetId>{libA, partA, libUnseen};
        final readCache = AssetReadCache({
          libA: utf8.encode(srcLibA),
          partA: utf8.encode(srcPartAV1),
          libUnseen: utf8.encode(srcUnseen),
        });
        final io = RemoteAssetReaderWriter(
          readCache: readCache,
          readableCache: readableCache,
        );
        final resourceManager = ResourceManager();
        addTearDown(resourceManager.disposeAll);
        addTearDown(() => resolvers.reset());

        Future<RemoteBuilderFilesystem> startPhase({
          required Map<AssetId, AssetContent> committed,
          required BuildInputs buildInputs,
        }) async {
          final state = RemoteBuildState(
            buildPackages.packages.keys.toSet(),
            phaseCount: 4,
            committedContents: committed,
          );
          final fs = RemoteBuilderFilesystem(
            buildPackages: buildPackages,
            buildState: state,
            readerWriter: io,
            inputRestrictions: const {},
          );
          await resolvers.takeLockAndStartBuild(
            builderFilesystem: fs,
            buildInputs: buildInputs,
          );
          return fs;
        }

        Future<Set<String>> resolveClasses(
          RemoteBuilderFilesystem fs,
          AssetId target, {
          int phase = 0,
        }) async {
          io.beginAction(
            rpc: _missingRpc(),
            package: pkg,
            primaryInput: null,
            blockedAssets: const {},
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                io.filesystem,
                primaryInput: target,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: fs,
              phase: phase,
              resolvers: resolvers,
              resourceManager: resourceManager,
            );
            final r = await resolvers.get(step);
            try {
              final lib = await r.libraryFor(target);
              return {for (final c in lib.classes) c.name ?? ''};
            } finally {
              r.release();
            }
          } finally {
            io.endAction();
          }
        }

        // Initial resolve loads libA and partA, leaving libUnseen untouched.
        final fs0 = await startPhase(
          committed: {
            libA: AssetContent.string(srcLibA),
            partA: AssetContent.string(srcPartAV1),
            libUnseen: AssetContent.string(srcUnseen),
          },
          buildInputs: cleanBuildInputs(),
        );
        expect(await resolveClasses(fs0, libA), {'OwnerA', 'PartV1'});

        // 1. Clean filesystem restart on the same retained model with identical
        // bytes: assert libA and partA ARE in changedPaths before updateDriver,
        // and that the optimization actually skips both as unchanged (and
        // skips libUnseen as unseen) with zero driver notifications!
        resolvers.reset(clearGraph: false);
        final fs1 = await startPhase(
          committed: {
            libA: AssetContent.string(srcLibA),
            partA: AssetContent.string(srcPartAV1),
            libUnseen: AssetContent.string(srcUnseen),
          },
          buildInputs: cleanBuildInputs(),
        );
        expect(
          resolvers.model.filesystem.changedPaths,
          containsAll([libA.asPath, partA.asPath, libUnseen.asPath]),
        );
        summaries.clear();
        expect(await resolveClasses(fs1, libA), {'OwnerA', 'PartV1'});
        expect(summaries, hasLength(1));
        expect(summaries.single.fastPathEligible, isTrue);
        expect(summaries.single.fellBackToStock, isFalse);
        expect(summaries.single.unchangedSkipped, 2);
        expect(summaries.single.unseenSkipped, 1);
        expect(summaries.single.batchedCount, 0);
        expect(summaries.single.stockNotifiedCount, 0);

        // 2. visible -> missing -> visible with identical bytes across applied
        // resets: deletion notifies visibility-lost, recreation with identical
        // bytes notifies newly-visible (not skipped!).
        resolvers.reset(clearGraph: false);
        readableCache.remove(partA);
        final fs2 = await startPhase(
          committed: {libA: AssetContent.string(srcLibA)},
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.deletedSources.add(partA);
          }),
        );
        expect(resolvers.model.filesystem.changedPaths, contains(partA.asPath));
        summaries.clear();
        expect(await resolveClasses(fs2, libA, phase: 1), {'OwnerA'});
        expect(summaries.single.stockNotifiedCount, 1);
        expect(summaries.single.unchangedSkipped, 0);

        resolvers.reset(clearGraph: false);
        readableCache.add(partA);
        final fs3 = await startPhase(
          committed: {
            libA: AssetContent.string(srcLibA),
            partA: AssetContent.string(srcPartAV1),
          },
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.add(partA);
          }),
        );
        expect(resolvers.model.filesystem.changedPaths, contains(partA.asPath));
        summaries.clear();
        expect(await resolveClasses(fs3, libA, phase: 1), {'OwnerA', 'PartV1'});
        expect(summaries.single.stockNotifiedCount, 1);
        expect(summaries.single.unchangedSkipped, 0);

        // 3. Edit -> restore before the next driver update: driver still holds
        // srcPartAV1, filesystem briefly changed to srcPartAV2 and back to
        // srcPartAV1, so partA is in changedPaths but matches FileState -> skipped!
        resolvers.reset(clearGraph: false);
        await startPhase(
          committed: {
            libA: AssetContent.string(srcLibA),
            partA: AssetContent.string(srcPartAV2),
          },
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.add(partA);
          }),
        );
        resolvers.reset(clearGraph: false);
        final fs4 = await startPhase(
          committed: {
            libA: AssetContent.string(srcLibA),
            partA: AssetContent.string(srcPartAV1),
          },
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.add(partA);
          }),
        );
        expect(resolvers.model.filesystem.changedPaths, contains(partA.asPath));
        summaries.clear();
        expect(await resolveClasses(fs4, libA, phase: 1), {'OwnerA', 'PartV1'});
        expect(summaries.single.unchangedSkipped, 1);
        expect(summaries.single.stockNotifiedCount, 0);
        expect(summaries.single.batchedCount, 0);

        // 4. Package switch (`setPackage`) with an unchanged shared dependency
        // and a changed shared dependency on a retained driver.
        final sharedUnchanged = AssetId('build', 'lib/_spike_shared_u.dart');
        final sharedChanged = AssetId('build', 'lib/_spike_shared_c.dart');
        final pkgAConsumer = AssetId(
          'build_runner_accelerator',
          'lib/_spike_pkg_a_consumer.dart',
        );
        final pkgBConsumer = AssetId('build', 'lib/_spike_pkg_b_consumer.dart');
        const sharedUSrc = 'class SharedU { int u() => 1; }\n';
        const sharedCSrcV1 = 'class SharedC1 {}\n';
        const sharedCSrcV2 = 'class SharedC2 {}\n';
        const consumerASrc =
            "import 'package:build/_spike_shared_u.dart';\n"
            "import 'package:build/_spike_shared_c.dart';\n"
            'SharedU? u; SharedC1? c;\n';
        const consumerBSrc =
            "import 'package:build/_spike_shared_u.dart';\n"
            "import 'package:build/_spike_shared_c.dart';\n"
            'SharedU? u; SharedC2? c;\n';

        final runtime = WorkerRuntime(
          packageConfig,
          ResolverInitializationProfile(enabled: true),
        );
        addTearDown(runtime.close);
        await runtime.startBuild(
          'build_runner_accelerator',
          phaseCount: 2,
          inputRestrictions: const {},
        );
        final switchSummaries = <DriverUpdateSummary>[];
        runtime.resolver.model.onDriverUpdateForTesting = switchSummaries.add;
        final initialResolver = runtime.resolver;

        Future<LibraryElement> resolveInRuntime(AssetId target) async {
          runtime.io.beginAction(
            rpc: _missingRpc(),
            package: runtime.currentPackage!,
            primaryInput: null,
            blockedAssets: const {},
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                runtime.io.filesystem,
                primaryInput: target,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: runtime.buildFilesystem,
              phase: 0,
              resolvers: runtime.resolver,
              resourceManager: runtime.resourceManager,
            );
            final r = await runtime.resolver.get(step);
            try {
              return await r.libraryFor(target);
            } finally {
              r.release();
            }
          } finally {
            runtime.io.endAction();
          }
        }

        runtime.readCache[sharedUnchanged] = utf8.encode(sharedUSrc);
        runtime.readCache[sharedChanged] = utf8.encode(sharedCSrcV1);
        runtime.readCache[pkgAConsumer] = utf8.encode(consumerASrc);
        runtime.readableCache.addAll([
          sharedUnchanged,
          sharedChanged,
          pkgAConsumer,
        ]);

        final libA0 = await resolveInRuntime(pkgAConsumer);
        expect(
          libA0.topLevelVariables
              .firstWhere((v) => v.name == 'c')
              .type
              .getDisplayString(),
          'SharedC1?',
        );

        // Switch package: retains the healthy driver and restarts filesystem
        // with cleanBuildInputs (putting all previously loaded paths into
        // changedPaths).
        await runtime.setPackage('build');
        expect(identical(runtime.resolver, initialResolver), isTrue);

        runtime.readCache[sharedUnchanged] = utf8.encode(sharedUSrc);
        runtime.readCache[sharedChanged] = utf8.encode(sharedCSrcV2);
        runtime.readCache[pkgBConsumer] = utf8.encode(consumerBSrc);
        runtime.readableCache.addAll([
          sharedUnchanged,
          sharedChanged,
          pkgBConsumer,
        ]);

        expect(
          runtime.resolver.model.filesystem.changedPaths,
          containsAll([sharedUnchanged.asPath, sharedChanged.asPath]),
        );
        switchSummaries.clear();
        final libB0 = await resolveInRuntime(pkgBConsumer);
        expect(
          libB0.topLevelVariables
              .firstWhere((v) => v.name == 'u')
              .type
              .getDisplayString(),
          'SharedU?',
        );
        expect(
          libB0.topLevelVariables
              .firstWhere((v) => v.name == 'c')
              .type
              .getDisplayString(),
          'SharedC2?',
        );
        // sharedUnchanged was skipped as unchanged; sharedChanged (and the now
        // missing pkgAConsumer) were notified!
        expect(switchSummaries, hasLength(1));
        expect(
          switchSummaries.single.unchangedSkipped,
          greaterThanOrEqualTo(1),
        );
        expect(
          switchSummaries.single.batchedCount +
              switchSummaries.single.stockNotifiedCount,
          greaterThanOrEqualTo(1),
        );
      },
    );

    test(
      'retained stock-versus-batch differential test matches after every transition while preserving untouched element identity on optimized side',
      () async {
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        const pkg = 'build_runner_accelerator';
        final libA = AssetId(pkg, 'lib/_spike_cycle_a.dart');
        final partA = AssetId(pkg, 'lib/_spike_cycle_a.g.dart');
        final partARenamed = AssetId(pkg, 'lib/_spike_cycle_a_v2.g.dart');
        final libB = AssetId(pkg, 'lib/_spike_cycle_b.dart');
        final partB = AssetId(pkg, 'lib/_spike_cycle_b.g.dart');
        final libC = AssetId(pkg, 'lib/_spike_disjoint_c.dart');
        final partC = AssetId(pkg, 'lib/_spike_disjoint_c.g.dart');
        final libD = AssetId(pkg, 'lib/_spike_untouched_d.dart');
        final libE = AssetId(pkg, 'lib/_spike_consumer_e.dart');
        final libNamed = AssetId(pkg, 'lib/_spike_named_owner.dart');
        final partNamed = AssetId(pkg, 'lib/_spike_named_part.dart');
        final allLibraries = [libA, libB, libC, libD, libE, libNamed];

        const srcA =
            "import '_spike_cycle_b.dart';\n"
            "part '_spike_cycle_a.g.dart';\n"
            'class A { B? b; }\n';
        const srcB =
            "import '_spike_cycle_a.dart';\n"
            "part '_spike_cycle_b.g.dart';\n"
            'class B { A? a; }\n';
        const srcC =
            "part '_spike_disjoint_c.g.dart';\n"
            'class C {}\n';
        const srcD = 'class UntouchedD { int answer() => 42; }\n';
        const srcE =
            "import '_spike_cycle_a.dart';\n"
            "import '_spike_cycle_b.dart';\n"
            'final consumerA = makeA();\n'
            'final consumerB = makeB();\n';
        const srcNamedOwner =
            'library spike.named;\n'
            "import '_spike_cycle_a.dart';\n"
            "part '_spike_named_part.dart';\n"
            'final namedFromA = makeA();\n';
        const srcNamedPart =
            'part of spike.named;\n'
            'final namedPartFromA = makeA();\n';

        final buildPackages = buildPackagesFor(packageConfig, pkg);
        final resourceManager = ResourceManager();
        addTearDown(resourceManager.disposeAll);

        // Two completely independent retained real drivers: one running the
        // optimized skip/batch path, and one forced through the full unfiltered
        // stock notification path on every update.
        final initialReadEntries = <AssetId, List<int>>{
          libA: utf8.encode(srcA),
          libB: utf8.encode(srcB),
          libC: utf8.encode(srcC),
          libD: utf8.encode(srcD),
          libE: utf8.encode(srcE),
          libNamed: utf8.encode(srcNamedOwner),
          partNamed: utf8.encode(srcNamedPart),
        };
        final initialReadable = <AssetId>{
          libA,
          libB,
          libC,
          libD,
          libE,
          libNamed,
          partNamed,
        };

        final optimizedResolvers = WorkerResolversImpl.custom(
          packageConfig: packageConfig,
        );
        final optimizedSummaries = <DriverUpdateSummary>[];
        optimizedResolvers.model.onDriverUpdateForTesting =
            optimizedSummaries.add;
        final optimizedReadCache = AssetReadCache(Map.of(initialReadEntries));
        final optimizedReadable = Set<AssetId>.of(initialReadable);
        final optimizedIo = RemoteAssetReaderWriter(
          readCache: optimizedReadCache,
          readableCache: optimizedReadable,
        );
        addTearDown(() => optimizedResolvers.reset());

        final stockResolvers = WorkerResolversImpl.custom(
          packageConfig: packageConfig,
        );
        stockResolvers.model.debugForceStockFileChanges = true;
        final stockSummaries = <DriverUpdateSummary>[];
        stockResolvers.model.onDriverUpdateForTesting = stockSummaries.add;
        final stockReadCache = AssetReadCache(Map.of(initialReadEntries));
        final stockReadable = Set<AssetId>.of(initialReadable);
        final stockIo = RemoteAssetReaderWriter(
          readCache: stockReadCache,
          readableCache: stockReadable,
        );
        addTearDown(() => stockResolvers.reset());

        void updateBothSources({
          Map<AssetId, String> contents = const {},
          Iterable<AssetId> addReadable = const [],
          Iterable<AssetId> removeReadable = const [],
        }) {
          for (final entry in contents.entries) {
            final bytes = utf8.encode(entry.value);
            optimizedReadCache[entry.key] = bytes;
            stockReadCache[entry.key] = bytes;
          }
          optimizedReadable
            ..addAll(addReadable)
            ..removeAll(removeReadable);
          stockReadable
            ..addAll(addReadable)
            ..removeAll(removeReadable);
        }

        Future<
          ({
            RemoteBuilderFilesystem optimizedFs,
            RemoteBuilderFilesystem stockFs,
          })
        >
        startPhasePair({
          required Map<AssetId, AssetContent> committed,
          required BuildInputs buildInputs,
          bool resetFirst = false,
        }) async {
          if (resetFirst) {
            optimizedResolvers.reset(clearGraph: false);
            stockResolvers.reset(clearGraph: false);
          }
          final optimizedFs = RemoteBuilderFilesystem(
            buildPackages: buildPackages,
            buildState: RemoteBuildState(
              buildPackages.packages.keys.toSet(),
              phaseCount: 7,
              committedContents: Map.of(committed),
            ),
            readerWriter: optimizedIo,
            inputRestrictions: const {},
          );
          final stockFs = RemoteBuilderFilesystem(
            buildPackages: buildPackages,
            buildState: RemoteBuildState(
              buildPackages.packages.keys.toSet(),
              phaseCount: 7,
              committedContents: Map.of(committed),
            ),
            readerWriter: stockIo,
            inputRestrictions: const {},
          );
          await optimizedResolvers.takeLockAndStartBuild(
            builderFilesystem: optimizedFs,
            buildInputs: buildInputs,
          );
          await stockResolvers.takeLockAndStartBuild(
            builderFilesystem: stockFs,
            buildInputs: buildInputs,
          );
          return (optimizedFs: optimizedFs, stockFs: stockFs);
        }

        Future<
          ({
            LibraryElement library,
            Set<String> classNames,
            Map<String, Map<String, String>> classFieldTypes,
            Map<String, String> topLevelVarTypes,
            Map<String, String> topLevelFunctionReturnTypes,
            Map<String, String?> resolvedInitializerTypes,
            List<String> fragmentUris,
          })
        >
        inspectLibrary(
          WorkerResolversImpl targetResolvers,
          RemoteAssetReaderWriter targetIo,
          RemoteBuilderFilesystem fs,
          AssetId target, {
          required int phase,
          Set<AssetId> blocked = const {},
        }) async {
          targetIo.beginAction(
            rpc: _missingRpc(),
            package: pkg,
            primaryInput: null,
            blockedAssets: blocked,
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                targetIo.filesystem,
                primaryInput: target,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: fs,
              phase: phase,
              resolvers: targetResolvers,
              resourceManager: resourceManager,
            );
            final r = await targetResolvers.get(step);
            try {
              final library = await r.libraryFor(target);
              final classFieldTypes = <String, Map<String, String>>{};
              for (final cls in library.classes) {
                classFieldTypes[cls.name ?? ''] = {
                  for (final field in cls.fields)
                    if (field.isOriginDeclaration)
                      field.name ?? '': field.type.getDisplayString(),
                };
              }
              final varTypes = <String, String>{};
              final initTypes = <String, String?>{};
              for (final variable in library.topLevelVariables) {
                final name = variable.name ?? '';
                varTypes[name] = variable.type.getDisplayString();
                final astNode = await r.astNodeFor(
                  variable.firstFragment,
                  resolve: true,
                );
                if (astNode is VariableDeclaration) {
                  initTypes[name] = astNode.initializer?.staticType
                      ?.getDisplayString();
                }
              }
              final fnReturnTypes = <String, String>{
                for (final fn in library.topLevelFunctions)
                  fn.name ?? '': fn.returnType.getDisplayString(),
              };
              final fragmentUris = [
                for (final fragment in library.fragments)
                  fragment.source.uri.toString(),
              ];
              return (
                library: library,
                classNames: {for (final c in library.classes) c.name ?? ''},
                classFieldTypes: classFieldTypes,
                topLevelVarTypes: varTypes,
                topLevelFunctionReturnTypes: fnReturnTypes,
                resolvedInitializerTypes: initTypes,
                fragmentUris: fragmentUris,
              );
            } finally {
              r.release();
            }
          } finally {
            targetIo.endAction();
          }
        }

        Future<
          Map<
            AssetId,
            ({
              LibraryElement library,
              Set<String> classNames,
              Map<String, Map<String, String>> classFieldTypes,
              Map<String, String> topLevelVarTypes,
              Map<String, String> topLevelFunctionReturnTypes,
              Map<String, String?> resolvedInitializerTypes,
              List<String> fragmentUris,
            })
          >
        >
        inspectAndComparePhase(
          String label, {
          required RemoteBuilderFilesystem optimizedFs,
          required RemoteBuilderFilesystem stockFs,
          required int phase,
          Set<AssetId> blocked = const {},
        }) async {
          final optimizedResults =
              <
                AssetId,
                ({
                  LibraryElement library,
                  Set<String> classNames,
                  Map<String, Map<String, String>> classFieldTypes,
                  Map<String, String> topLevelVarTypes,
                  Map<String, String> topLevelFunctionReturnTypes,
                  Map<String, String?> resolvedInitializerTypes,
                  List<String> fragmentUris,
                })
              >{};
          for (final target in allLibraries) {
            final targetBlocked = target == libD ? const <AssetId>{} : blocked;
            final opt = await inspectLibrary(
              optimizedResolvers,
              optimizedIo,
              optimizedFs,
              target,
              phase: phase,
              blocked: targetBlocked,
            );
            final stk = await inspectLibrary(
              stockResolvers,
              stockIo,
              stockFs,
              target,
              phase: phase,
              blocked: targetBlocked,
            );
            expect(
              opt.classNames,
              stk.classNames,
              reason: '$label $target classNames',
            );
            expect(
              opt.classFieldTypes,
              stk.classFieldTypes,
              reason: '$label $target classFieldTypes',
            );
            expect(
              opt.topLevelVarTypes,
              stk.topLevelVarTypes,
              reason: '$label $target topLevelVarTypes',
            );
            expect(
              opt.topLevelFunctionReturnTypes,
              stk.topLevelFunctionReturnTypes,
              reason: '$label $target topLevelFunctionReturnTypes',
            );
            expect(
              opt.resolvedInitializerTypes,
              stk.resolvedInitializerTypes,
              reason: '$label $target resolvedInitializerTypes',
            );
            expect(
              opt.fragmentUris,
              stk.fragmentUris,
              reason: '$label $target fragmentUris',
            );
            optimizedResults[target] = opt;
          }
          return optimizedResults;
        }

        void expectStockUsedFullPath(String label) {
          expect(stockSummaries, hasLength(1), reason: '$label stock summary');
          expect(stockSummaries.single.fastPathEligible, isFalse);
          expect(stockSummaries.single.fellBackToStock, isTrue);
          expect(stockSummaries.single.batchedCount, 0);
          expect(stockSummaries.single.unseenSkipped, 0);
          expect(stockSummaries.single.unchangedSkipped, 0);
          expect(
            stockSummaries.single.stockNotifiedCount,
            stockSummaries.single.totalChanged,
          );
        }

        // Phase 0: parts are not yet generated/visible.
        final phase0 = await startPhasePair(
          committed: const {},
          buildInputs: cleanBuildInputs(),
        );
        final res0 = await inspectAndComparePhase(
          'phase0',
          optimizedFs: phase0.optimizedFs,
          stockFs: phase0.stockFs,
          phase: 0,
          blocked: {partA, partB, partC},
        );
        final d0 = res0[libD]!;
        expect(res0[libA]!.classNames, {'A'});
        expect(res0[libB]!.classNames, {'B'});
        expect(res0[libC]!.classNames, {'C'});
        expect(d0.classNames, {'UntouchedD'});
        expect(res0[libE]!.topLevelVarTypes['consumerA'], isNot('GenA1'));
        expect(res0[libNamed]!.topLevelVarTypes['namedFromA'], isNot('GenA1'));

        // Phase 1: all three parts become visible at once -> batch size 3.
        const partASrcV1 =
            "part of '_spike_cycle_a.dart';\n"
            'class GenA1 { GenB1? b; }\n'
            'GenA1 makeA() => GenA1();\n';
        const partBSrcV1 =
            "part of '_spike_cycle_b.dart';\n"
            'class GenB1 { GenA1? a; }\n'
            'GenB1 makeB() => GenB1();\n';
        const partCSrcV1 =
            "part of '_spike_disjoint_c.dart';\nclass GenC1 {}\n";
        updateBothSources(addReadable: [partA, partB, partC]);
        final phase1 = await startPhasePair(
          resetFirst: true,
          committed: {
            partA: AssetContent.string(partASrcV1),
            partB: AssetContent.string(partBSrcV1),
            partC: AssetContent.string(partCSrcV1),
          },
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.addAll([partA, partB, partC]);
          }),
        );

        optimizedSummaries.clear();
        stockSummaries.clear();
        final res1 = await inspectAndComparePhase(
          'phase1',
          optimizedFs: phase1.optimizedFs,
          stockFs: phase1.stockFs,
          phase: 1,
        );

        expect(optimizedSummaries, hasLength(1));
        expect(optimizedSummaries.single.batchedCount, 3);
        expect(optimizedSummaries.single.fellBackToStock, isFalse);
        expectStockUsedFullPath('phase1');
        // Untouched library D retains element identity on the optimized side.
        expect(identical(res1[libD]!.library, d0.library), isTrue);
        expect(res1[libA]!.classNames, {'A', 'GenA1'});
        expect(res1[libA]!.classFieldTypes['GenA1'], {'b': 'GenB1?'});
        expect(res1[libB]!.classNames, {'B', 'GenB1'});
        expect(res1[libB]!.classFieldTypes['GenB1'], {'a': 'GenA1?'});
        expect(res1[libC]!.classNames, {'C', 'GenC1'});
        expect(res1[libE]!.topLevelVarTypes, {
          'consumerA': 'GenA1',
          'consumerB': 'GenB1',
        });
        expect(res1[libE]!.resolvedInitializerTypes, {
          'consumerA': 'GenA1',
          'consumerB': 'GenB1',
        });
        expect(res1[libNamed]!.topLevelVarTypes, {
          'namedFromA': 'GenA1',
          'namedPartFromA': 'GenA1',
        });

        // Phase 2: update partA and partC, delete partB (visibility loss) ->
        // batch size 3.
        const partASrcV2 =
            "part of '_spike_cycle_a.dart';\n"
            'class GenA2 {}\n'
            'GenA2 makeA() => GenA2();\n';
        const partCSrcV2 =
            "part of '_spike_disjoint_c.dart';\nclass GenC2 {}\n";
        updateBothSources(removeReadable: [partB]);
        final phase2 = await startPhasePair(
          resetFirst: true,
          committed: {
            partA: AssetContent.string(partASrcV2),
            partC: AssetContent.string(partCSrcV2),
          },
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.addAll([partA, partC]);
            b.deletedSources.add(partB);
          }),
        );

        optimizedSummaries.clear();
        stockSummaries.clear();
        final res2 = await inspectAndComparePhase(
          'phase2',
          optimizedFs: phase2.optimizedFs,
          stockFs: phase2.stockFs,
          phase: 2,
        );

        expect(optimizedSummaries, hasLength(1));
        expect(optimizedSummaries.single.batchedCount, 3);
        expect(optimizedSummaries.single.fellBackToStock, isFalse);
        expectStockUsedFullPath('phase2');
        expect(identical(res2[libD]!.library, d0.library), isTrue);
        expect(res2[libA]!.classNames, {'A', 'GenA2'});
        expect(res2[libB]!.classNames, {'B'});
        expect(res2[libC]!.classNames, {'C', 'GenC2'});
        expect(res2[libE]!.topLevelVarTypes['consumerA'], 'GenA2');
        expect(res2[libE]!.resolvedInitializerTypes['consumerA'], 'GenA2');
        expect(res2[libE]!.topLevelVarTypes['consumerB'], isNot('GenB1'));
        expect(res2[libNamed]!.topLevelVarTypes, {
          'namedFromA': 'GenA2',
          'namedPartFromA': 'GenA2',
        });

        // Phase 3: recreate partB and update partC -> batch size 2.
        const partBSrcV2 =
            "part of '_spike_cycle_b.dart';\n"
            'class GenB2 {}\n'
            'GenB2 makeB() => GenB2();\n';
        const partCSrcV3 =
            "part of '_spike_disjoint_c.dart';\nclass GenC3 {}\n";
        updateBothSources(addReadable: [partB]);
        final phase3 = await startPhasePair(
          resetFirst: true,
          committed: {
            partA: AssetContent.string(partASrcV2),
            partB: AssetContent.string(partBSrcV2),
            partC: AssetContent.string(partCSrcV3),
          },
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.addAll([partB, partC]);
          }),
        );

        optimizedSummaries.clear();
        stockSummaries.clear();
        final res3 = await inspectAndComparePhase(
          'phase3',
          optimizedFs: phase3.optimizedFs,
          stockFs: phase3.stockFs,
          phase: 3,
        );

        expect(optimizedSummaries, hasLength(1));
        expect(optimizedSummaries.single.batchedCount, 2);
        expect(optimizedSummaries.single.fellBackToStock, isFalse);
        expectStockUsedFullPath('phase3');
        expect(identical(res3[libD]!.library, d0.library), isTrue);
        expect(res3[libC]!.classNames, {'C', 'GenC3'});
        expect(res3[libE]!.topLevelVarTypes, {
          'consumerA': 'GenA2',
          'consumerB': 'GenB2',
        });
        expect(res3[libE]!.resolvedInitializerTypes, {
          'consumerA': 'GenA2',
          'consumerB': 'GenB2',
        });

        // Phase 4: mixed directive batch with changed owner (part rename on
        // libA), deleted old partA, new partARenamed, and directive removal on
        // libB.
        const srcAUpdated =
            "import '_spike_cycle_b.dart';\n"
            "part '_spike_cycle_a_v2.g.dart';\n"
            'class A { B? b; }\n'
            'class AOwnerUpdated {}\n';
        const partARenamedSrc =
            "part of '_spike_cycle_a.dart';\n"
            'class GenARenamed {}\n'
            'GenARenamed makeA() => GenARenamed();\n';
        const srcBUpdated =
            "import '_spike_cycle_a.dart';\n"
            'class B { A? a; }\n'
            'class BOwnerNoPart {}\n'
            'BOwnerNoPart makeB() => BOwnerNoPart();\n';

        updateBothSources(
          contents: {
            libA: srcAUpdated,
            libB: srcBUpdated,
            partARenamed: partARenamedSrc,
          },
          addReadable: [partARenamed],
          removeReadable: [partA],
        );

        final phase4Committed = <AssetId, AssetContent>{
          libA: AssetContent.string(srcAUpdated),
          libB: AssetContent.string(srcBUpdated),
          partARenamed: AssetContent.string(partARenamedSrc),
          partB: AssetContent.string(partBSrcV2),
          partC: AssetContent.string(partCSrcV3),
        };
        final phase4 = await startPhasePair(
          resetFirst: true,
          committed: phase4Committed,
          buildInputs: BuildInputs((b) {
            b.cleanBuild = false;
            b.updatedSources.addAll([libA, libB, partARenamed]);
            b.deletedSources.add(partA);
          }),
        );

        optimizedSummaries.clear();
        stockSummaries.clear();
        final res4 = await inspectAndComparePhase(
          'phase4',
          optimizedFs: phase4.optimizedFs,
          stockFs: phase4.stockFs,
          phase: 4,
        );

        expect(optimizedSummaries, hasLength(1));
        expect(optimizedSummaries.single.batchedCount, 3);
        expect(optimizedSummaries.single.fellBackToStock, isFalse);
        expectStockUsedFullPath('phase4');
        expect(identical(res4[libD]!.library, d0.library), isTrue);
        expect(res4[libE]!.topLevelVarTypes, {
          'consumerA': 'GenARenamed',
          'consumerB': 'BOwnerNoPart',
        });
        expect(res4[libNamed]!.topLevelVarTypes, {
          'namedFromA': 'GenARenamed',
          'namedPartFromA': 'GenARenamed',
        });

        // Phase 5: clean filesystem restart mixing unchanged loaded libraries
        // (skipped on optimized side) with two updated generated parts (batched
        // on optimized side) versus full unfiltered stock replay.
        const partARenamedSrcV2 =
            "part of '_spike_cycle_a.dart';\n"
            'class GenARenamedV2 {}\n'
            'GenARenamedV2 makeA() => GenARenamedV2();\n';
        const partCSrcV4 =
            "part of '_spike_disjoint_c.dart';\nclass GenC4 {}\n";
        updateBothSources(contents: {partARenamed: partARenamedSrcV2});
        final phase5 = await startPhasePair(
          resetFirst: true,
          committed: {
            libA: AssetContent.string(srcAUpdated),
            libB: AssetContent.string(srcBUpdated),
            libC: AssetContent.string(srcC),
            libD: AssetContent.string(srcD),
            libE: AssetContent.string(srcE),
            libNamed: AssetContent.string(srcNamedOwner),
            partNamed: AssetContent.string(srcNamedPart),
            partARenamed: AssetContent.string(partARenamedSrcV2),
            partB: AssetContent.string(partBSrcV2),
            partC: AssetContent.string(partCSrcV4),
          },
          buildInputs: cleanBuildInputs(),
        );

        optimizedSummaries.clear();
        stockSummaries.clear();
        final res5 = await inspectAndComparePhase(
          'phase5',
          optimizedFs: phase5.optimizedFs,
          stockFs: phase5.stockFs,
          phase: 5,
        );

        expect(optimizedSummaries, hasLength(1));
        expect(optimizedSummaries.single.fellBackToStock, isFalse);
        expect(
          optimizedSummaries.single.unchangedSkipped,
          greaterThanOrEqualTo(6),
        );
        expect(optimizedSummaries.single.batchedCount, 2);
        expectStockUsedFullPath('phase5');
        expect(identical(res5[libD]!.library, d0.library), isTrue);
        expect(res5[libC]!.classNames, {'C', 'GenC4'});
        expect(res5[libE]!.topLevelVarTypes, {
          'consumerA': 'GenARenamedV2',
          'consumerB': 'BOwnerNoPart',
        });
        expect(res5[libNamed]!.topLevelVarTypes, {
          'namedFromA': 'GenARenamedV2',
          'namedPartFromA': 'GenARenamedV2',
        });
      },
    );

    test(
      'fault during second direct batch refresh poisons resolver, blocks reuse on same step, and recovers via reset and package switch',
      () async {
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        const pkg = 'build_runner_accelerator';
        final libA = AssetId(pkg, 'lib/_spike_fault_a.dart');
        final partA = AssetId(pkg, 'lib/_spike_fault_a.g.dart');
        final libB = AssetId(pkg, 'lib/_spike_fault_b.dart');
        final partB = AssetId(pkg, 'lib/_spike_fault_b.g.dart');
        final libC = AssetId(pkg, 'lib/_spike_fault_c.dart');
        final partC = AssetId(pkg, 'lib/_spike_fault_c.g.dart');

        const srcA = "part '_spike_fault_a.g.dart';\nclass FA {}\n";
        const srcB = "part '_spike_fault_b.g.dart';\nclass FB {}\n";
        const srcC = "part '_spike_fault_c.g.dart';\nclass FC {}\n";
        const partASrc = "part of '_spike_fault_a.dart';\nclass GenFA {}\n";
        const partBSrc = "part of '_spike_fault_b.dart';\nclass GenFB {}\n";
        const partCSrc = "part of '_spike_fault_c.dart';\nclass GenFC {}\n";

        final profile = ResolverInitializationProfile(enabled: true);
        final runtime = WorkerRuntime(packageConfig, profile);
        addTearDown(runtime.close);
        await runtime.startBuild(
          pkg,
          phaseCount: 4,
          inputRestrictions: const {},
        );

        void seedSources({bool withParts = false}) {
          runtime.readCache[libA] = utf8.encode(srcA);
          runtime.readCache[libB] = utf8.encode(srcB);
          runtime.readCache[libC] = utf8.encode(srcC);
          runtime.readableCache.addAll([libA, libB, libC]);
          if (withParts) {
            runtime.producedOutputs[partA] = AssetContent.string(partASrc);
            runtime.producedOutputs[partB] = AssetContent.string(partBSrc);
            runtime.producedOutputs[partC] = AssetContent.string(partCSrc);
            runtime.readableCache.addAll([partA, partB, partC]);
          }
        }

        Future<Set<String>> resolveClassesInRuntime(
          AssetId target, {
          int phase = 0,
          Set<AssetId> blocked = const {},
        }) async {
          runtime.io.beginAction(
            rpc: _missingRpc(),
            package: runtime.currentPackage!,
            primaryInput: null,
            blockedAssets: blocked,
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                runtime.io.filesystem,
                primaryInput: target,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: runtime.buildFilesystem,
              phase: phase,
              resolvers: runtime.resolver,
              resourceManager: runtime.resourceManager,
            );
            final r = await runtime.resolver.get(step);
            try {
              final lib = await r.libraryFor(target);
              return {for (final c in lib.classes) c.name ?? ''};
            } finally {
              r.release();
            }
          } finally {
            runtime.io.endAction();
          }
        }

        // Phase 0: resolve all 3 libraries with parts missing.
        seedSources();
        expect(
          await resolveClassesInRuntime(libA, blocked: {partA, partB, partC}),
          {'FA'},
        );
        expect(
          await resolveClassesInRuntime(libB, blocked: {partA, partB, partC}),
          {'FB'},
        );
        expect(
          await resolveClassesInRuntime(libC, blocked: {partA, partB, partC}),
          {'FC'},
        );

        // Expose all 3 parts via an incremental resolver reset.
        seedSources(withParts: true);
        await runtime.resetResolver(
          updatedSources: {partA, partB, partC},
          incremental: true,
        );

        // Inject a failure during the SECOND direct FileState.refresh() (after
        // libraryContext.remove, disposeLibraryCycle, and the 1st refresh).
        final poisonedResolver = runtime.resolver;
        final refreshIndices = <int>[];
        runtime.resolver.model.debugBeforeBatchFileRefresh = (path, index) {
          refreshIndices.add(index);
          if (index == 1) {
            throw StateError('injected second direct refresh failure');
          }
        };

        // Acquire a step resolver and simulate a builder catching the exception
        // and trying to keep resolving on the same step resolver!
        runtime.io.beginAction(
          rpc: _missingRpc(),
          package: pkg,
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final step = BuildStepImpl(
            inputId: libA,
            expectedOutputs: const [],
            inputTracker: InputTracker(
              runtime.io.filesystem,
              primaryInput: libA,
              builderLabel: 'test:builder',
            ),
            buildFilesystem: runtime.buildFilesystem,
            phase: 1,
            resolvers: runtime.resolver,
            resourceManager: runtime.resourceManager,
          );
          final stepResolver = await runtime.resolver.get(step);
          try {
            await expectLater(
              stepResolver.libraryFor(libA),
              throwsA(
                isA<StateError>().having(
                  (e) => e.message,
                  'message',
                  contains('injected second direct refresh failure'),
                ),
              ),
            );
            expect(refreshIndices, [0, 1]);
            expect(runtime.resolver.isPoisoned, isTrue);
            expect(runtime.resetState.resolverPoisoned, isTrue);

            // Even on the ALREADY-ACQUIRED stepResolver (where BuildStepResolver
            // already recorded libA in _entryPoints!), every further call must
            // fail closed!
            await expectLater(
              stepResolver.libraryFor(libA),
              throwsA(isA<StateError>()),
            );
            await expectLater(
              stepResolver.libraryFor(libB),
              throwsA(isA<StateError>()),
            );
            await expectLater(
              stepResolver.isLibrary(libA),
              throwsA(isA<StateError>()),
            );
            await expectLater(
              stepResolver.compilationUnitFor(libA),
              throwsA(isA<StateError>()),
            );
            await expectLater(
              stepResolver.libraries.first,
              throwsA(isA<StateError>()),
            );
          } finally {
            stepResolver.release();
          }

          // Getting a new step resolver before recovery must also fail closed.
          await expectLater(
            runtime.resolver.get(step),
            throwsA(isA<StateError>()),
          );
        } finally {
          runtime.io.endAction();
        }

        // Recovery 1: incremental resetResolver sees resolverPoisoned and
        // replaces the resolver instead of reusing the partially mutated driver.
        await runtime.resetResolver(
          updatedSources: {partA, partB, partC},
          incremental: true,
        );
        expect(identical(runtime.resolver, poisonedResolver), isFalse);
        expect(profile.resolverReplacements, 1);
        expect(runtime.resetState.resolverPoisoned, isFalse);
        expect(runtime.resolver.isPoisoned, isFalse);

        // Results after recovery match a fresh driver.
        seedSources(withParts: true);
        expect(await resolveClassesInRuntime(libA, phase: 1), {'FA', 'GenFA'});
        expect(await resolveClassesInRuntime(libB, phase: 1), {'FB', 'GenFB'});
        expect(await resolveClassesInRuntime(libC, phase: 1), {'FC', 'GenFC'});

        // Recovery 2: poison again on a second batch fault, then switch package
        // with preserveState: true -> must refuse state preservation, replace
        // the poisoned resolver, clear poison, and resolve cleanly!
        runtime.producedOutputs[partA] = AssetContent.string(
          "part of '_spike_fault_a.dart';\nclass GenFA2 {}\n",
        );
        runtime.producedOutputs[partB] = AssetContent.string(
          "part of '_spike_fault_b.dart';\nclass GenFB2 {}\n",
        );
        runtime.producedOutputs[partC] = AssetContent.string(
          "part of '_spike_fault_c.dart';\nclass GenFC2 {}\n",
        );
        await runtime.resetResolver(
          updatedSources: {partA, partB, partC},
          incremental: true,
        );
        final poisonedResolver2 = runtime.resolver;
        runtime.resolver.model.debugBeforeBatchFileRefresh = (path, index) {
          if (index == 1) {
            throw StateError('injected second batch failure');
          }
        };
        await expectLater(
          resolveClassesInRuntime(libA, phase: 2),
          throwsA(isA<StateError>()),
        );
        expect(runtime.resetState.resolverPoisoned, isTrue);

        final preserved = await runtime.setPackage(
          'build',
          preserveState: true,
        );
        expect(preserved, isFalse);
        expect(identical(runtime.resolver, poisonedResolver2), isFalse);
        expect(profile.resolverReplacements, 2);
        expect(runtime.resetState.resolverPoisoned, isFalse);
        expect(runtime.resolver.isPoisoned, isFalse);

        final pkgBLib = AssetId('build', 'lib/_spike_post_switch.dart');
        runtime.readCache[pkgBLib] = utf8.encode('class PostSwitchOk {}\n');
        runtime.readableCache.add(pkgBLib);
        expect(await resolveClassesInRuntime(pkgBLib), {'PostSwitchOk'});
      },
    );

    test(
      'builder catching a partial batch refresh failure cannot publish catch-path output',
      () async {
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        const pkg = 'build_runner_accelerator';
        final libA = AssetId(pkg, 'lib/_spike_catch_a.dart');
        final partA = AssetId(pkg, 'lib/_spike_catch_a.g.dart');
        final libB = AssetId(pkg, 'lib/_spike_catch_b.dart');
        final partB = AssetId(pkg, 'lib/_spike_catch_b.g.dart');
        final libC = AssetId(pkg, 'lib/_spike_catch_c.dart');
        final partC = AssetId(pkg, 'lib/_spike_catch_c.g.dart');
        final outA = AssetId(pkg, 'lib/_spike_catch_a.out');

        final runtime = WorkerRuntime(
          packageConfig,
          ResolverInitializationProfile(enabled: false),
        );
        addTearDown(runtime.close);
        await runtime.startBuild(
          pkg,
          phaseCount: 4,
          inputRestrictions: const {},
        );
        runtime.readCache[libA] = utf8.encode(
          "part '_spike_catch_a.g.dart';\nclass CA {}\n",
        );
        runtime.readCache[libB] = utf8.encode(
          "part '_spike_catch_b.g.dart';\nclass CB {}\n",
        );
        runtime.readCache[libC] = utf8.encode(
          "part '_spike_catch_c.g.dart';\nclass CC {}\n",
        );
        runtime.readableCache.addAll([libA, libB, libC]);

        // Seed Phase 0 so all 3 libraries and their missing parts are in fsState.
        for (final target in [libA, libB, libC]) {
          runtime.io.beginAction(
            rpc: _missingRpc(),
            package: pkg,
            primaryInput: null,
            blockedAssets: {partA, partB, partC},
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                runtime.io.filesystem,
                primaryInput: target,
                builderLabel: 'test:seed',
              ),
              buildFilesystem: runtime.buildFilesystem,
              phase: 0,
              resolvers: runtime.resolver,
              resourceManager: runtime.resourceManager,
            );
            final r = await runtime.resolver.get(step);
            try {
              await r.libraryFor(target);
            } finally {
              r.release();
            }
          } finally {
            runtime.io.endAction();
          }
        }

        // Expose all 3 parts and inject a fault on the 2nd direct refresh.
        runtime.producedOutputs[partA] = AssetContent.string(
          "part of '_spike_catch_a.dart';\nclass GenCA {}\n",
        );
        runtime.producedOutputs[partB] = AssetContent.string(
          "part of '_spike_catch_b.dart';\nclass GenCB {}\n",
        );
        runtime.producedOutputs[partC] = AssetContent.string(
          "part of '_spike_catch_c.dart';\nclass GenCC {}\n",
        );
        runtime.readableCache.addAll([partA, partB, partC]);
        await runtime.resetResolver(
          updatedSources: {partA, partB, partC},
          incremental: true,
        );
        runtime.resolver.model.debugBeforeBatchFileRefresh = (path, index) {
          if (index == 1) {
            throw StateError('injected refresh failure caught by builder');
          }
        };

        // Run through WorkerActionRunner with a builder that catches the
        // resolver exception, writes a fallback output, and returns normally.
        final reader = FrameReader(const Stream<List<int>>.empty());
        final sentFrames = <Map<String, dynamic>>[];
        final writer = FrameWriter(IOSink(_CapturingFrameConsumer(sentFrames)));
        final runner = WorkerActionRunner(
          reader: reader,
          writer: writer,
          runtime: runtime,
          builderCatalog: {'test:catching': (_) => _CatchingResolverBuilder()},
          postProcessCatalog: const {},
        );

        final request = WorkerBuildRequest(
          id: 1,
          builder: 'test:catching',
          instanceKey: 'test:catching',
          input: libA.toString(),
          kind: 'normal',
          phase: 1,
          isRoot: true,
          options: const <String, dynamic>{},
          triggers: const <WorkerBuildTrigger>[],
          allowedOutputs: [outA.toString()],
          blockedAssets: const <String>[],
          partPhaseIndex: null,
          apiCutoff: false,
          traceparent: null,
          otelReportId: null,
        );

        await expectLater(
          runner.handleBuild(request),
          throwsA(
            isA<StateError>().having(
              (e) => e.message,
              'message',
              contains('poisoned'),
            ),
          ),
        );
        expect(runtime.producedOutputs.containsKey(outA), isFalse);
        expect(sentFrames, isEmpty);
        expect(runtime.resetState.resolverPoisoned, isTrue);
      },
    );

    test(
      'concurrent same-entrypoint calls fail closed without entering analyzer resolution after poisoning',
      () async {
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        const pkg = 'build_runner_accelerator';
        final libA = AssetId(pkg, 'lib/_spike_concurrent_a.dart');
        final partA = AssetId(pkg, 'lib/_spike_concurrent_a.g.dart');
        final libB = AssetId(pkg, 'lib/_spike_concurrent_b.dart');
        final partB = AssetId(pkg, 'lib/_spike_concurrent_b.g.dart');
        final libC = AssetId(pkg, 'lib/_spike_concurrent_c.dart');
        final partC = AssetId(pkg, 'lib/_spike_concurrent_c.g.dart');

        final runtime = WorkerRuntime(
          packageConfig,
          ResolverInitializationProfile(enabled: false),
        );
        addTearDown(runtime.close);
        await runtime.startBuild(
          pkg,
          phaseCount: 4,
          inputRestrictions: const {},
        );
        runtime.readCache[libA] = utf8.encode(
          "part '_spike_concurrent_a.g.dart';\nclass ConA {}\n",
        );
        runtime.readCache[libB] = utf8.encode(
          "part '_spike_concurrent_b.g.dart';\nclass ConB {}\n",
        );
        runtime.readCache[libC] = utf8.encode(
          "part '_spike_concurrent_c.g.dart';\nclass ConC {}\n",
        );
        runtime.readableCache.addAll([libA, libB, libC]);

        // Phase 0: seed all three libraries with missing parts and capture the
        // underlying AnalysisDriver for direct state verification.
        LibraryElement? seededLibA;
        for (final target in [libA, libB, libC]) {
          runtime.io.beginAction(
            rpc: _missingRpc(),
            package: pkg,
            primaryInput: null,
            blockedAssets: {partA, partB, partC},
          );
          try {
            final step = BuildStepImpl(
              inputId: target,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                runtime.io.filesystem,
                primaryInput: target,
                builderLabel: 'test:seed',
              ),
              buildFilesystem: runtime.buildFilesystem,
              phase: 0,
              resolvers: runtime.resolver,
              resourceManager: runtime.resourceManager,
            );
            final r = await runtime.resolver.get(step);
            try {
              final lib = await r.libraryFor(target);
              if (target == libA) seededLibA = lib;
            } finally {
              r.release();
            }
          } finally {
            runtime.io.endAction();
          }
        }
        final internalDriver =
            (seededLibA!.session.uriConverter as DriverBasedUriConverter)
                .driver;

        // Phase 1: expose all 3 parts via an incremental resolver reset and
        // inject a fault on the second direct FileState.refresh().
        runtime.producedOutputs[partA] = AssetContent.string(
          "part of '_spike_concurrent_a.dart';\nclass GenConA {}\n",
        );
        runtime.producedOutputs[partB] = AssetContent.string(
          "part of '_spike_concurrent_b.dart';\nclass GenConB {}\n",
        );
        runtime.producedOutputs[partC] = AssetContent.string(
          "part of '_spike_concurrent_c.dart';\nclass GenConC {}\n",
        );
        runtime.readableCache.addAll([partA, partB, partC]);
        await runtime.resetResolver(
          updatedSources: {partA, partB, partC},
          incremental: true,
        );

        final refreshIndices = <int>[];
        runtime.resolver.model.debugBeforeBatchFileRefresh = (path, index) {
          refreshIndices.add(index);
          if (index == 1) {
            throw StateError('injected concurrent refresh failure');
          }
        };

        runtime.io.beginAction(
          rpc: _missingRpc(),
          package: pkg,
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final step = BuildStepImpl(
            inputId: libA,
            expectedOutputs: const [],
            inputTracker: InputTracker(
              runtime.io.filesystem,
              primaryInput: libA,
              builderLabel: 'test:concurrent',
            ),
            buildFilesystem: runtime.buildFilesystem,
            phase: 1,
            resolvers: runtime.resolver,
            resourceManager: runtime.resourceManager,
          );
          final stepResolver = await runtime.resolver.get(step);
          try {
            // Launch two concurrent libraryFor(libA) calls plus concurrent
            // isLibrary/compilationUnitFor calls before poisoning occurs.
            // Call 1 adds libA to BuildStepResolver._entryPoints, enters
            // updateDriver, fails mid-batch, and poisons the driver. Call 2
            // finds libA already cached in _entryPoints and skips updateDriver;
            // the guarded driver pool must reject Call 2 (and the sibling calls)
            // with the poison error before entering analyzer resolution.
            Object? firstError;
            Object? secondError;
            Object? isLibError;
            Object? unitError;
            await Future.wait([
              stepResolver
                  .libraryFor(libA)
                  .then<void>(
                    (_) => fail(
                      'first libraryFor should fail with injected error',
                    ),
                    onError: (Object e) => firstError = e,
                  ),
              stepResolver
                  .libraryFor(libA)
                  .then<void>(
                    (_) =>
                        fail('queued libraryFor should fail with poison error'),
                    onError: (Object e) => secondError = e,
                  ),
              stepResolver
                  .isLibrary(libA)
                  .then<void>(
                    (_) =>
                        fail('queued isLibrary should fail with poison error'),
                    onError: (Object e) => isLibError = e,
                  ),
              stepResolver
                  .compilationUnitFor(libA)
                  .then<void>(
                    (_) => fail(
                      'queued compilationUnitFor should fail with poison error',
                    ),
                    onError: (Object e) => unitError = e,
                  ),
            ]);

            expect(refreshIndices, [0, 1]);
            expect(runtime.resolver.isPoisoned, isTrue);
            expect(runtime.resetState.resolverPoisoned, isTrue);
            expect(
              firstError,
              isA<StateError>().having(
                (e) => e.message,
                'message',
                contains('injected concurrent refresh failure'),
              ),
            );
            for (final queuedError in [secondError, isLibError, unitError]) {
              expect(
                queuedError,
                isA<StateError>().having(
                  (e) => e.message,
                  'message',
                  contains('poisoned'),
                ),
              );
            }

            // Verify analyzer resolution did NOT run after poisoning:
            // disposeLibraryCycle() cleared libA's library cycle before the
            // fault, and entering getLibraryByUri(libA) on the poisoned driver
            // would have recomputed and reloaded it.
            final libAFile = internalDriver.fsState.getExistingFromPath(
              libA.asPath,
            );
            expect(libAFile, isNotNull);
            final libAKind = libAFile!.kind as LibraryFileKind;
            expect(libAKind.internal_libraryCycle, isNull);
          } finally {
            stepResolver.release();
          }
        } finally {
          runtime.io.endAction();
        }
      },
    );

    test(
      'depLoadDrainTrigger gates on expiry and prefers non-expired leaf, then non-expired, then first expired',
      () async {
        final model = WorkerAnalysisDriverModel();
        final packages = buildPackagesFor(
          PackageConfig([Package('app', Uri.file('/app/'))]),
          'app',
        );
        final root = AssetId('app', 'lib/root.dart');
        final leaf = AssetId('app', 'lib/leaf.dart');
        final gen = AssetId('app', 'lib/gen.g.dart');
        final readCache = AssetReadCache({
          root: utf8.encode(
            "import 'leaf.dart';\nimport 'gen.g.dart';\nclass Root {}\n",
          ),
          leaf: utf8.encode('class Leaf {}\n'),
        });
        final readableCache = <AssetId>{root, leaf};
        final io = RemoteAssetReaderWriter(
          readCache: readCache,
          readableCache: readableCache,
        );
        final fs = RemoteBuilderFilesystem(
          buildPackages: packages,
          buildState: RemoteBuildState({'app'}, phaseCount: 4),
          readerWriter: io,
          inputRestrictions: const {},
        );
        await model.takeLockAndStartBuild(
          builderFilesystem: fs,
          buildInputs: cleanBuildInputs(),
        );
        addTearDown(() => model.endBuildAndUnlock());

        // Empty graph -> null.
        expect(model.depLoadDrainTrigger(0), isNull);
        expect(model.depLoadDrainTrigger(1), isNull);

        Future<void> loadAt(
          AssetId entry, {
          int phase = 0,
          Set<AssetId> blocked = const {},
        }) async {
          io.beginAction(
            rpc: _missingRpc(),
            package: 'app',
            primaryInput: null,
            blockedAssets: blocked,
          );
          try {
            final step = BuildStepImpl(
              inputId: entry,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                io.filesystem,
                primaryInput: entry,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: fs,
              phase: phase,
              resolvers: _UnusedResolvers(),
              resourceManager: ResourceManager(),
            );
            await model.resolverClosureOf(step, entry);
          } finally {
            io.endAction();
          }
        }

        // Load only an expired entry at phase 0.
        await loadAt(gen, phase: 0, blocked: {gen});
        expect(model.depLoadDrainTrigger(0), isNull);
        // Only expired entry exists -> returns first expired entry.
        expect(model.depLoadDrainTrigger(1), gen);

        // Add a non-expired non-leaf (`root`, blocking `leaf` isn't desired;
        // load a non-leaf that imports `gen` only).
        final nonLeaf = AssetId('app', 'lib/non_leaf.dart');
        readCache[nonLeaf] = utf8.encode(
          "import 'gen.g.dart';\nclass NonLeaf {}\n",
        );
        readableCache.add(nonLeaf);
        await loadAt(nonLeaf, phase: 0, blocked: {gen});
        // No non-expired leaf yet -> prefers non-expired entry over expired.
        expect(model.depLoadDrainTrigger(1), nonLeaf);

        // Add a non-expired leaf (`leaf`, empty deps) -> prefers leaf.
        await loadAt(leaf, phase: 0, blocked: {gen});
        expect(model.depLoadDrainTrigger(1), leaf);

        // Fresh model with only non-expired entries -> null at any phase.
        final model2 = WorkerAnalysisDriverModel();
        final fs2 = RemoteBuilderFilesystem(
          buildPackages: packages,
          buildState: RemoteBuildState({'app'}, phaseCount: 4),
          readerWriter: io,
          inputRestrictions: const {},
        );
        await model2.takeLockAndStartBuild(
          builderFilesystem: fs2,
          buildInputs: cleanBuildInputs(),
        );
        addTearDown(() => model2.endBuildAndUnlock());
        io.beginAction(
          rpc: _missingRpc(),
          package: 'app',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final step = BuildStepImpl(
            inputId: leaf,
            expectedOutputs: const [],
            inputTracker: InputTracker(
              io.filesystem,
              primaryInput: leaf,
              builderLabel: 'test:builder',
            ),
            buildFilesystem: fs2,
            phase: 0,
            resolvers: _UnusedResolvers(),
            resourceManager: ResourceManager(),
          );
          await model2.resolverClosureOf(step, leaf);
        } finally {
          io.endAction();
        }
        expect(model2.depLoadDrainTrigger(3), isNull);
      },
    );

    test(
      'encodeDepGraphDelta emits reachable dirty once, retains unreachable dirty, sends empty deps, clears on graph clear, and isolates nested entrypoints',
      () async {
        final model = WorkerAnalysisDriverModel();
        final packages = buildPackagesFor(
          PackageConfig([Package('app', Uri.file('/app/'))]),
          'app',
        );
        final outerA = AssetId('app', 'lib/outer_a.dart');
        final outerLeaf = AssetId('app', 'lib/outer_leaf.dart');
        final nestedEntry = AssetId('app', 'lib/nested.dart');
        final nestedLeaf = AssetId('app', 'lib/nested_leaf.dart');

        final readCache = AssetReadCache({
          outerA: utf8.encode("import 'outer_leaf.dart';\nclass OuterA {}\n"),
          outerLeaf: utf8.encode('class OuterLeaf {}\n'),
          nestedEntry: utf8.encode(
            "import 'nested_leaf.dart';\nclass Nested {}\n",
          ),
          nestedLeaf: utf8.encode('class NestedLeaf {}\n'),
        });
        final readableCache = <AssetId>{
          outerA,
          outerLeaf,
          nestedEntry,
          nestedLeaf,
        };
        final io = RemoteAssetReaderWriter(
          readCache: readCache,
          readableCache: readableCache,
        );
        final fs = RemoteBuilderFilesystem(
          buildPackages: packages,
          buildState: RemoteBuildState({'app'}, phaseCount: 4),
          readerWriter: io,
          inputRestrictions: const {},
        );
        await model.takeLockAndStartBuild(
          builderFilesystem: fs,
          buildInputs: cleanBuildInputs(),
        );
        addTearDown(() => model.endBuildAndUnlock());

        Future<void> loadClosure(AssetId entry, {int phase = 0}) async {
          io.beginAction(
            rpc: _missingRpc(),
            package: 'app',
            primaryInput: null,
            blockedAssets: const {},
          );
          try {
            final step = BuildStepImpl(
              inputId: entry,
              expectedOutputs: const [],
              inputTracker: InputTracker(
                io.filesystem,
                primaryInput: entry,
                builderLabel: 'test:builder',
              ),
              buildFilesystem: fs,
              phase: phase,
              resolvers: _UnusedResolvers(),
              resourceManager: ResourceManager(),
            );
            await model.resolverClosureOf(step, entry);
          } finally {
            io.endAction();
          }
        }

        // Load both outer and nested subgraphs before encoding.
        await loadClosure(outerA);
        await loadClosure(nestedEntry);

        final sent = <AssetId, Object>{};

        // Nested single build encodes with its own entrypoint only:
        // must send nestedEntry + empty-deps nestedLeaf, and NOT consume outer
        // dirty entries.
        final nestedDelta = model.encodeDepGraphDelta({nestedEntry}, sent);
        expect(nestedDelta, {
          nestedEntry.toString(): [nestedLeaf.toString()],
          nestedLeaf.toString(): <String>[],
        });

        // Second encode for nestedEntry is empty.
        expect(model.encodeDepGraphDelta({nestedEntry}, sent), isEmpty);

        // Outer encode still receives the retained outer dirty entries,
        // including outerLeaf's empty dep list.
        final outerDelta = model.encodeDepGraphDelta({outerA}, sent);
        expect(outerDelta, {
          outerA.toString(): [outerLeaf.toString()],
          outerLeaf.toString(): <String>[],
        });

        // Second outer encode is empty.
        expect(model.encodeDepGraphDelta({outerA}, sent), isEmpty);

        // Large dirty batch (> 64 entries) exercises forward-walk fallback,
        // emitting only reachable entries and keeping unreachable ones dirty.
        final chain = <AssetId>[
          for (var i = 0; i < 70; i++) AssetId('app', 'lib/chain_$i.dart'),
        ];
        final unreached = AssetId('app', 'lib/unreached.dart');
        for (var i = 0; i < chain.length; i++) {
          final src = i + 1 < chain.length
              ? "import 'chain_${i + 1}.dart';\nclass C$i {}\n"
              : 'class C$i {}\n';
          readCache[chain[i]] = utf8.encode(src);
          readableCache.add(chain[i]);
        }
        readCache[unreached] = utf8.encode('class Unreached {}\n');
        readableCache.add(unreached);

        await loadClosure(chain.first);
        await loadClosure(unreached);

        final forwardDelta = model.encodeDepGraphDelta({chain.first}, sent);
        expect(forwardDelta.length, chain.length);
        expect(forwardDelta.containsKey(unreached.toString()), isFalse);
        expect(forwardDelta[chain.last.toString()], isEmpty);

        // Unreached entry stayed dirty and is sent once reachable.
        final unreachedDelta = model.encodeDepGraphDelta({unreached}, sent);
        expect(unreachedDelta, {unreached.toString(): <String>[]});

        // Reverse visited-cap overflow falls back to the forward walk even
        // with a small dirty set.
        model.debugReverseReachabilityMaxVisited = 2;
        final capChain = <AssetId>[
          for (var i = 0; i < 5; i++) AssetId('app', 'lib/cap_chain_$i.dart'),
        ];
        for (var i = 0; i < capChain.length; i++) {
          final src = i + 1 < capChain.length
              ? "import 'cap_chain_${i + 1}.dart';\nclass CapC$i {}\n"
              : 'class CapC$i {}\n';
          readCache[capChain[i]] = utf8.encode(src);
          readableCache.add(capChain[i]);
        }
        await loadClosure(capChain.first);
        final capDelta = model.encodeDepGraphDelta({capChain.first}, sent);
        expect(capDelta.length, capChain.length);
        expect(capDelta[capChain.last.toString()], isEmpty);
        model.debugReverseReachabilityMaxVisited = 8192;

        // Graph clear drops unemitted dirty entries.
        final dropped = AssetId('app', 'lib/dropped.dart');
        readCache[dropped] = utf8.encode('class Dropped {}\n');
        readableCache.add(dropped);
        await loadClosure(dropped);

        model.endBuildAndUnlock(clearGraph: true);
        expect(model.encodeDepGraphDelta({dropped}, sent), isEmpty);
      },
    );

    test(
      'WorkerRuntime encodeApiFingerprintsDelta sends dirty only, handles invalidate+relearn, and preflight rolls back dirty',
      () async {
        final previousVersions = ApiFingerprintCache.packageLanguageVersions;
        addTearDown(
          () => ApiFingerprintCache.packageLanguageVersions = previousVersions,
        );
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        final runtime = WorkerRuntime(
          packageConfig,
          ResolverInitializationProfile(enabled: false),
        );
        addTearDown(runtime.close);
        await runtime.startBuild(
          'build_runner_accelerator',
          phaseCount: 4,
          inputRestrictions: const {},
        );

        final assetA = AssetId('build_runner_accelerator', 'lib/_fp_a.dart');
        final assetB = AssetId('build_runner_accelerator', 'lib/_fp_b.dart');
        const srcA = 'int fpA() => 1;\n';
        const srcB = 'String fpB() => "b";\n';
        runtime.readCache[assetA] = utf8.encode(srcA);
        runtime.readCache[assetB] = utf8.encode(srcB);
        runtime.readableCache.addAll({assetA, assetB});

        // Learn assetA through preflightUnitDeps with learning enabled.
        runtime.resolver.model.setFingerprintLearningEnabled(true);
        runtime.resolver.model.preflightUnitDeps(
          assetA,
          srcA,
          builderFilesystem: runtime.buildFilesystem,
          phase: 0,
        );
        final firstDelta = runtime.encodeApiFingerprintsDelta();
        expect(firstDelta.keys, [assetA.toString()]);
        expect(runtime.encodeApiFingerprintsDelta(), isEmpty);

        // Re-recording unchanged content does not re-send.
        runtime.resolver.model.preflightUnitDeps(
          assetA,
          String.fromCharCodes(srcA.codeUnits),
          builderFilesystem: runtime.buildFilesystem,
          phase: 0,
        );
        expect(runtime.encodeApiFingerprintsDelta(), isEmpty);

        // Preflight query runs inside snapshot/restore and must roll back
        // dirty marks for assetB so it does not leak into the next delta.
        runtime.io.beginAction(
          rpc: _missingRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final queryResult = await runtime.apiFingerprintQuery([
            (
              asset: assetB.toString(),
              digest: 'b3-${blake3Hex(utf8.encode(srcB))}',
            ),
          ]);
          expect(
            (queryResult[assetB.toString()] as Map)['fingerprint'],
            isNotNull,
          );
        } finally {
          runtime.io.endAction();
        }
        expect(runtime.encodeApiFingerprintsDelta(), isEmpty);

        // Invalidate + clear sent (as reset does) + relearn identical value
        // must re-send assetA.
        runtime.resolver.model.invalidatePendingFingerprints([assetA]);
        runtime.sentApiFingerprints.remove(assetA.toString());
        runtime.resolver.model.preflightUnitDeps(
          assetA,
          srcA,
          builderFilesystem: runtime.buildFilesystem,
          phase: 0,
        );
        final relearnedDelta = runtime.encodeApiFingerprintsDelta();
        expect(relearnedDelta.keys, [assetA.toString()]);
        expect(
          relearnedDelta[assetA.toString()],
          firstDelta[assetA.toString()],
        );
      },
    );

    test(
      'loader digestHit fast path populates cachedContentDigest when learning is enabled and respects BOM',
      () async {
        final previousVersions = ApiFingerprintCache.packageLanguageVersions;
        addTearDown(
          () => ApiFingerprintCache.packageLanguageVersions = previousVersions,
        );
        ApiFingerprintCache.packageLanguageVersions = {'app': '3.13'};

        final packages = buildPackagesFor(
          PackageConfig([Package('app', Uri.file('/app/'))]),
          'app',
        );
        final plainId = AssetId('app', 'lib/digest_hit_plain.dart');
        final bomId = AssetId('app', 'lib/digest_hit_bom.dart');
        const plainSrc = 'int digestHitPlain() => 42;\n';
        const bomBody = 'int digestHitBom() => 7;\n';
        final plainBytes = utf8.encode(plainSrc);
        final bomBytes = <int>[0xef, 0xbb, 0xbf, ...utf8.encode(bomBody)];
        final plainDigest = blake3Hex(plainBytes);
        final bomDigest = blake3Hex(bomBytes);
        final bomTextDigest = blake3Hex(utf8.encode(bomBody));

        Future<void> runLoad(
          AssetId id,
          List<int> bytes,
          String frontendDigest, {
          required bool learningEnabled,
          required void Function(
            WorkerAnalysisDriverModel model,
            AssetReadCache readCache,
          )
          check,
        }) async {
          final model = WorkerAnalysisDriverModel();
          model.setFingerprintLearningEnabled(learningEnabled);
          final readCache = AssetReadCache({id: bytes});
          final readableCache = <AssetId>{id};
          final io = RemoteAssetReaderWriter(
            readCache: readCache,
            readableCache: readableCache,
          );
          final fs = RemoteBuilderFilesystem(
            buildPackages: packages,
            buildState: RemoteBuildState({'app'}, phaseCount: 4),
            readerWriter: io,
            inputRestrictions: const {},
            assetDigests: {id.toString(): frontendDigest},
          );
          await model.takeLockAndStartBuild(
            builderFilesystem: fs,
            buildInputs: cleanBuildInputs(),
          );
          try {
            io.beginAction(
              rpc: _missingRpc(),
              package: 'app',
              primaryInput: null,
              blockedAssets: const {},
            );
            try {
              final step = BuildStepImpl(
                inputId: id,
                expectedOutputs: const [],
                inputTracker: InputTracker(
                  io.filesystem,
                  primaryInput: id,
                  builderLabel: 'test:builder',
                ),
                buildFilesystem: fs,
                phase: 0,
                resolvers: _UnusedResolvers(),
                resourceManager: ResourceManager(),
              );
              await model.resolverClosureOf(step, id);
            } finally {
              io.endAction();
            }
            check(model, readCache);
          } finally {
            model.endBuildAndUnlock(clearGraph: true);
          }
        }

        // First load warms AssetDepsCache under keyForDigest for both assets.
        await runLoad(
          plainId,
          plainBytes,
          plainDigest,
          learningEnabled: false,
          check: (_, _) {},
        );
        await runLoad(
          bomId,
          bomBytes,
          bomDigest,
          learningEnabled: false,
          check: (_, _) {},
        );

        // Warm digestHit with learning disabled must not hash bytes eagerly.
        await runLoad(
          plainId,
          plainBytes,
          plainDigest,
          learningEnabled: false,
          check: (model, readCache) {
            expect(readCache.contentFor(plainId)!.cachedContentDigest, isNull);
            expect(model.learnedApiFingerprints(), isEmpty);
          },
        );

        // Warm digestHit with learning enabled populates cachedContentDigest
        // via digestOfAnalyzerText and learns the fingerprint under that digest.
        await runLoad(
          plainId,
          plainBytes,
          plainDigest,
          learningEnabled: true,
          check: (model, readCache) {
            expect(
              readCache.contentFor(plainId)!.cachedContentDigest,
              plainDigest,
            );
            expect(model.learnedApiFingerprints()[plainId.toString()], (
              digest: plainDigest,
              fingerprint: apiFingerprintForContent(plainSrc, package: 'app'),
            ));
          },
        );

        // BOM bytes make digestOfAnalyzerText return null so the ledger hashes
        // the decoded BOM-stripped text instead of binding to the raw BOM digest.
        await runLoad(
          bomId,
          bomBytes,
          bomDigest,
          learningEnabled: true,
          check: (model, readCache) {
            expect(readCache.contentFor(bomId)!.cachedContentDigest, isNull);
            expect(model.learnedApiFingerprints()[bomId.toString()], (
              digest: bomTextDigest,
              fingerprint: apiFingerprintForContent(bomBody, package: 'app'),
            ));
          },
        );
      },
    );

    test(
      'WorkerRuntime apiFingerprintQuery handles BOM, rolls back caches on match/mismatch, hits keyForDigest cache, and batches via resolve_assets',
      () async {
        final previousVersions = ApiFingerprintCache.packageLanguageVersions;
        addTearDown(
          () => ApiFingerprintCache.packageLanguageVersions = previousVersions,
        );
        final packageConfig = await loadPackageConfig(
          File('.dart_tool/package_config.json').absolute,
        );
        final runtime = WorkerRuntime(
          packageConfig,
          ResolverInitializationProfile(enabled: false),
        );
        addTearDown(runtime.close);
        await runtime.startBuild(
          'build_runner_accelerator',
          phaseCount: 4,
          inputRestrictions: const {},
        );

        final tmpDir = Directory.systemTemp.createTempSync('fp-query-batch-');
        addTearDown(() => tmpDir.deleteSync(recursive: true));

        final asset1 = AssetId(
          'build_runner_accelerator',
          'lib/_query_unit_1.dart',
        );
        final asset2 = AssetId(
          'build_runner_accelerator',
          'lib/_query_unit_2.dart',
        );
        final bomAsset = AssetId(
          'build_runner_accelerator',
          'lib/_query_bom.dart',
        );
        const src1 = "import '_query_unit_2.dart';\nint unit1() => 1;\n";
        const src2 = 'int unit2() => 2;\n';
        const bomBody = "import '_query_unit_2.dart';\nint bomFn() => 3;\n";
        final bytes1 = utf8.encode(src1);
        final bytes2 = utf8.encode(src2);
        final bomBytes = <int>[0xef, 0xbb, 0xbf, ...utf8.encode(bomBody)];
        final digest1 = blake3Hex(bytes1);
        final digest2 = blake3Hex(bytes2);
        final bomDigest = blake3Hex(bomBytes);

        final file1 = File('${tmpDir.path}/u1.dart')..writeAsBytesSync(bytes1);
        final file2 = File('${tmpDir.path}/u2.dart')..writeAsBytesSync(bytes2);
        final fileBom = File('${tmpDir.path}/bom.dart')
          ..writeAsBytesSync(bomBytes);
        final pathsByAsset = <String, String>{
          asset1.toString(): file1.path,
          asset2.toString(): file2.path,
          bomAsset.toString(): fileBom.path,
        };

        final ops = <String>[];
        RpcSession makeRpc() => _pathServingRpc(pathsByAsset, ops);

        // 0. An entry stored under the normal-build digest key
        // (keyForDigest, as the dep loader writes it) answers the query
        // without a parse: the query must form the same key.
        final depsCache = AssetDepsCache.shared();
        expect(depsCache, isNotNull);
        depsCache!.store(
          depsCache.keyForDigest(asset1, digest1),
          AssetDeps([asset2]),
        );
        resolverActionMetrics.beginAction();
        runtime.io.beginAction(
          rpc: makeRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final results = await runtime.apiFingerprintQuery([
            (asset: asset1.toString(), digest: 'b3-$digest1'),
          ]);
          final r1 = results[asset1.toString()] as Map<String, Object?>;
          expect(r1['deps'], [asset2.toString()]);
        } finally {
          runtime.io.endAction();
        }
        expect(resolverActionMetrics[ActionMetric.depParseCacheHits], 1);
        expect(resolverActionMetrics[ActionMetric.depParseCacheMisses], 0);
        ops.clear();

        // 1. >=2 valid entries batch through resolve_assets while isolating a
        // malformed entry; all caches and ledger roll back completely.
        runtime.io.beginAction(
          rpc: makeRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final results = await runtime.apiFingerprintQuery([
            (asset: asset1.toString(), digest: 'b3-$digest1'),
            (asset: 'not-an-asset-id', digest: 'b3-$digest1'),
            (asset: asset2.toString(), digest: 'b3-$digest2'),
          ]);
          expect(ops, ['resolve_assets']);
          final r1 = results[asset1.toString()] as Map<String, Object?>;
          final r2 = results[asset2.toString()] as Map<String, Object?>;
          final rBad = results['not-an-asset-id'] as Map<String, Object?>;
          expect(
            r1['fingerprint'],
            apiFingerprintForContent(src1, package: 'build_runner_accelerator'),
          );
          expect(r1['deps'], [asset2.toString()]);
          expect(
            r2['fingerprint'],
            apiFingerprintForContent(src2, package: 'build_runner_accelerator'),
          );
          expect(r2['deps'], isEmpty);
          expect(rBad, {'fingerprint': null, 'deps': null});
        } finally {
          runtime.io.endAction();
        }
        expect(runtime.readCache.containsKey(asset1), isFalse);
        expect(runtime.readCache.containsKey(asset2), isFalse);
        expect(runtime.pathCache.containsKey(asset1), isFalse);
        expect(runtime.pathCache.containsKey(asset2), isFalse);
        expect(runtime.readableCache.contains(asset1), isFalse);
        expect(runtime.readableCache.contains(asset2), isFalse);
        expect(runtime.encodeApiFingerprintsDelta(), isEmpty);

        // 2. Second query for asset1 hits AssetDepsCache via keyForDigest
        // without re-parsing (depParseCacheHits == 1, depParseCacheMisses == 0).
        ops.clear();
        resolverActionMetrics.beginAction();
        runtime.io.beginAction(
          rpc: makeRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final results = await runtime.apiFingerprintQuery([
            (asset: asset1.toString(), digest: 'b3-$digest1'),
          ]);
          final r1 = results[asset1.toString()] as Map<String, Object?>;
          expect(r1['deps'], [asset2.toString()]);
          expect(
            r1['fingerprint'],
            apiFingerprintForContent(src1, package: 'build_runner_accelerator'),
          );
        } finally {
          runtime.io.endAction();
        }
        expect(resolverActionMetrics[ActionMetric.depParseCacheHits], 1);
        expect(resolverActionMetrics[ActionMetric.depParseCacheMisses], 0);
        expect(runtime.readCache.containsKey(asset1), isFalse);

        // 3. BOM query returns deps, null fingerprint, and rolls back caches.
        runtime.io.beginAction(
          rpc: makeRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final results = await runtime.apiFingerprintQuery([
            (asset: bomAsset.toString(), digest: 'b3-$bomDigest'),
          ]);
          final rBom = results[bomAsset.toString()] as Map<String, Object?>;
          expect(rBom['deps'], [asset2.toString()]);
          expect(rBom['fingerprint'], isNull);
        } finally {
          runtime.io.endAction();
        }
        expect(runtime.readCache.containsKey(bomAsset), isFalse);
        expect(runtime.pathCache.containsKey(bomAsset), isFalse);
        expect(runtime.readableCache.contains(bomAsset), isFalse);

        // 4. Mismatched digest returns null deps/fingerprint and evicts caches.
        runtime.io.beginAction(
          rpc: makeRpc(),
          package: 'build_runner_accelerator',
          primaryInput: null,
          blockedAssets: const {},
        );
        try {
          final results = await runtime.apiFingerprintQuery([
            (asset: asset1.toString(), digest: 'b3-${'0' * 64}'),
          ]);
          expect(results[asset1.toString()], {
            'fingerprint': null,
            'deps': null,
          });
        } finally {
          runtime.io.endAction();
        }
        expect(runtime.readCache.containsKey(asset1), isFalse);
        expect(runtime.pathCache.containsKey(asset1), isFalse);
        expect(runtime.readableCache.contains(asset1), isFalse);
      },
    );
  });
}

class _RecordingDriver implements AnalysisDriverForPackageBuild {
  final List<String> changedPaths = <String>[];
  int applyCount = 0;
  Object? throwOnApply;

  void reset() {
    changedPaths.clear();
    applyCount = 0;
    throwOnApply = null;
  }

  @override
  void changeFile(String path) => changedPaths.add(path);

  @override
  Future<void> applyPendingFileChanges() async {
    applyCount++;
    final error = throwOnApply;
    if (error != null) throw error;
  }

  @override
  AnalysisSession get currentSession => _FakeSession();

  @override
  void discardMemoryExpensiveData() {}

  @override
  bool isUriOfExistingFile(Uri uri) => false;

  @override
  List<Uri> get sdkLibraryUris => const [];
}

class _FakeSession implements AnalysisSession {
  @override
  UriConverter get uriConverter => _FakeUriConverter();

  @override
  dynamic noSuchMethod(Invocation invocation) => null;
}

class _FakeUriConverter implements UriConverter {
  @override
  String? uriToPath(Uri uri) => null;

  @override
  Uri? pathToUri(String path, {String? containingPath}) => null;
}

class _UnusedResolvers implements Resolvers {
  @override
  Future<ReleasableResolver> get(BuildStep buildStep) =>
      throw UnimplementedError();

  @override
  void reset() {}
}

RpcSession _missingRpc() {
  final responses = StreamController<List<int>>();
  final reader = FrameReader(responses.stream);
  final writer = FrameWriter(IOSink(_CanReadFalseConsumer(responses)));
  return RpcSession(reader, writer, buildId: 1, phase: 0, postProcess: false);
}

RpcSession _pathServingRpc(
  Map<String, String> pathsByAsset,
  List<String> recordedOps,
) {
  final responses = StreamController<List<int>>();
  final reader = FrameReader(responses.stream);
  final writer = FrameWriter(
    IOSink(_PathServingConsumer(responses, pathsByAsset, recordedOps)),
  );
  return RpcSession(reader, writer, buildId: 1, phase: 0, postProcess: false);
}

class _PathServingConsumer implements StreamConsumer<List<int>> {
  _PathServingConsumer(this._responses, this._pathsByAsset, this._recordedOps);

  final StreamController<List<int>> _responses;
  final Map<String, String> _pathsByAsset;
  final List<String> _recordedOps;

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
        final op = message['op'] as String;
        _recordedOps.add(op);
        Map<String, dynamic> body;
        if (op == 'resolve_assets') {
          final assets = (message['assets'] as List).cast<String>();
          body = <String, dynamic>{
            'v': 1,
            'type': 'asset_response',
            'id': message['id'],
            'ok': true,
            'assets': [
              for (final asset in assets)
                if (_pathsByAsset.containsKey(asset))
                  {'status': 'path', 'path': _pathsByAsset[asset]}
                else
                  {'status': 'missing'},
            ],
          };
        } else if (op == 'read') {
          final asset = message['asset'] as String;
          final path = _pathsByAsset[asset];
          body = path != null
              ? <String, dynamic>{
                  'v': 1,
                  'type': 'asset_response',
                  'id': message['id'],
                  'ok': true,
                  'path': path,
                }
              : <String, dynamic>{
                  'v': 1,
                  'type': 'asset_response',
                  'id': message['id'],
                  'ok': false,
                  'error': 'not found',
                };
        } else {
          body = <String, dynamic>{
            'v': 1,
            'type': 'asset_response',
            'id': message['id'],
            'ok': true,
            'value': false,
          };
        }
        final response = utf8.encode(jsonEncode(body));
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

class _CatchingResolverBuilder implements Builder {
  @override
  final buildExtensions = const {
    '.dart': ['.out'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    try {
      await buildStep.resolver.libraryFor(buildStep.inputId);
    } catch (_) {
      await buildStep.writeAsString(
        buildStep.inputId.changeExtension('.out'),
        'stale fallback output',
      );
    }
  }
}

class _CapturingFrameConsumer implements StreamConsumer<List<int>> {
  _CapturingFrameConsumer(this.frames);

  final List<Map<String, dynamic>> frames;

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
        final payload = buffer.sublist(4, 4 + len);
        buffer.removeRange(0, 4 + len);
        frames.add(
          Map<String, dynamic>.from(jsonDecode(utf8.decode(payload)) as Map),
        );
      }
    }
  }

  @override
  Future<void> close() async {}
}
