import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:async/async.dart';
import 'package:build_runner_accelerator/src/frontend_binary_resolver.dart'
    show buildRunnerAcceleratorVersion;
import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:test/test.dart';

import 'support/worker_test_harness.dart';

List<int> _frame(List<int> payload) {
  final header = ByteData(4)..setUint32(0, payload.length);
  return [...header.buffer.asUint8List(), ...payload];
}

Stream<List<int>> _resultMetadata(Stream<List<int>> input) async* {
  final pending = <int>[];
  await for (final chunk in input) {
    pending.addAll(chunk);
    while (pending.length >= 4) {
      final length = ByteData.sublistView(
        Uint8List.fromList(pending.sublist(0, 4)),
      ).getUint32(0);
      if (pending.length < length + 4) break;
      final payload = pending.sublist(4, length + 4);
      pending.removeRange(0, length + 4);
      if (payload.length >= 8 &&
          utf8.decode(payload.sublist(0, 4), allowMalformed: true) == 'BRAR') {
        final metadataLength = ByteData.sublistView(
          Uint8List.fromList(payload.sublist(4, 8)),
        ).getUint32(0);
        final metadata =
            jsonDecode(utf8.decode(payload.sublist(8, 8 + metadataLength)))
                as Map<String, dynamic>;
        var rawOffset = 8 + metadataLength;
        void attachOutputs(List<dynamic>? outputs) {
          if (outputs == null) return;
          for (final raw in outputs) {
            final output = raw as Map<String, dynamic>;
            final outputLength = output['length'] as int;
            output['content'] = utf8.decode(
              payload.sublist(rawOffset, rawOffset + outputLength),
            );
            rawOffset += outputLength;
          }
        }

        if (metadata['results'] case final List<dynamic> results) {
          for (final result in results) {
            attachOutputs((result as Map<String, dynamic>)['outputs'] as List?);
          }
        } else {
          attachOutputs(metadata['outputs'] as List?);
        }
        final encoded = utf8.encode(jsonEncode(metadata));
        final header = ByteData(4)..setUint32(0, encoded.length);
        yield [...header.buffer.asUint8List(), ...encoded];
      } else {
        final header = ByteData(4)..setUint32(0, payload.length);
        yield [...header.buffer.asUint8List(), ...payload];
      }
    }
  }
}

void main() {
  final kernelDirectory =
      Platform.environment['BUILD_RUNNER_ACCELERATOR_TEST_KERNEL_DIR'];
  final helper = kernelDirectory == null
      ? File('test/reset_directives_worker.dart').absolute.path
      : '$kernelDirectory/reset_directives_worker.dill';
  test(
    'phase reset compares pre-build and committed versions through delete/recreate, coalescing, clean restart, and next build',
    () async {
      final dir = Directory('.dart_tool').createTempSync('reset-directives-');
      final relDir = dir.path.replaceAll(r'\', '/');
      final package = 'build_runner_accelerator';
      final path = '$relDir/output.dart';
      final id = '$package|$path';
      File(path).writeAsStringSync("import 'a.dart';\nclass First {}");
      final triggerFile = File('${dir.path}/trigger.dart')
        ..writeAsStringSync('class Trigger {}');
      final diskFiles = <String, String>{
        '$package|$relDir/trigger.dart': triggerFile.absolute.path,
        'build_runner|$relDir/trigger.dart': triggerFile.absolute.path,
      };
      final overlay = <String, List<int>>{};
      final child = await Process.start(
        Platform.resolvedExecutable,
        [
          '--packages=${File('.dart_tool/package_config.json').absolute.path}',
          helper,
        ],
        environment: {
          'BUILD_RUNNER_ACCELERATOR_WALL_TRACE': '1',
          'BUILD_RUNNER_ACCELERATOR_METRICS': '1',
          'BUILD_RUNNER_ACCELERATOR_CACHE': '${dir.absolute.path}/cache',
        },
      );
      final reader = FrameReader(_resultMetadata(child.stdout));
      final writer = FrameWriter(child.stdin);
      final diagnostics = StreamQueue(
        child.stderr
            .transform(utf8.decoder)
            .transform(const LineSplitter())
            .where((line) => line.startsWith('BRA_RESET_TRACE ')),
      );
      addTearDown(() async {
        child.kill();
        await child.exitCode;
        await diagnostics.cancel();
        dir.deleteSync(recursive: true);
      });
      final interner = TestAssetInterner();
      var sequence = 0;
      Future<JsonMap> send(JsonMap message, {String? expectedError}) async {
        final request = ++sequence;
        await writer.send({'v': 1, 'id': request, ...interner.encode(message)});
        while (true) {
          final response = await reader.next().timeout(
            const Duration(seconds: 60),
          );
          expect(response, isNotNull);
          if (response!['type'] == 'asset_request') {
            final op = response['op'];
            final reqId = response['id'];
            if (op == 'can_read') {
              final asset = response['asset'] as String;
              final filePath = diskFiles[asset];
              await writer.send({
                'v': 1,
                'type': 'asset_response',
                'id': reqId,
                'ok': true,
                'value': filePath != null,
                if (filePath != null) 'path': filePath,
              });
            } else if (op == 'read' &&
                !overlay.containsKey(response['asset'])) {
              final asset = response['asset'] as String;
              final filePath = diskFiles[asset];
              await writer.send({
                'v': 1,
                'type': 'asset_response',
                'id': reqId,
                'ok': filePath != null,
                if (filePath != null) 'path': filePath,
                if (filePath == null) 'error': 'asset not found: $asset',
              });
            } else if (op == 'resolve_assets') {
              final assets = (response['assets'] as List).cast<String>();
              await writer.send({
                'v': 1,
                'type': 'asset_response',
                'id': reqId,
                'ok': true,
                'assets': [
                  for (final asset in assets)
                    if (diskFiles[asset] case final filePath?)
                      {'status': 'path', 'path': filePath}
                    else
                      {'status': 'not_found'},
                ],
              });
            } else if (op == 'read' && overlay.containsKey(response['asset'])) {
              final bytes = overlay[response['asset']]!;
              final metadata = utf8.encode(
                jsonEncode({
                  'v': 1,
                  'type': 'asset_response',
                  'id': reqId,
                  'ok': true,
                  'encoding': 'raw',
                  'length': bytes.length,
                }),
              );
              child.stdin.add(
                _frame([
                  ...ascii.encode('BRAB'),
                  ..._frame(metadata),
                  ...bytes,
                ]),
              );
              await child.stdin.flush();
            } else {
              fail('Unexpected asset RPC op: $response');
            }
            continue;
          }
          expect(response['id'], request);
          if (expectedError != null) {
            expect(response['type'], 'error', reason: '$response');
            expect(response['error'], contains(expectedError));
            return response;
          }
          final expectedType = switch (message['type']) {
            'initialize' => 'initialized',
            'build_batch' => 'build_batch_result',
            final other => other,
          };
          expect(response['type'], expectedType, reason: '$response');
          return response;
        }
      }

      Future<Map<String, dynamic>> nextTrace() async =>
          jsonDecode(
                (await diagnostics.next.timeout(
                  const Duration(seconds: 60),
                )).substring('BRA_RESET_TRACE '.length),
              )
              as Map<String, dynamic>;

      var activePackage = package;
      final initialize = <String, dynamic>{
        'type': 'initialize',
        'input_restrictions': <String, List<String>>{},
        'package': package,
        'phase_count': 8,
        'root': Directory.current.absolute.path,
        'resolver_mode': 'dart_local',
        'accelerator_version': buildRunnerAcceleratorVersion,
      };
      await send(initialize);

      Future<Map<String, dynamic>> resetOnly({
        String? content,
        List<int>? contentBytes,
        bool deleted = false,
        bool cache = false,
      }) async {
        final bytes =
            contentBytes ?? (content == null ? null : utf8.encode(content));
        if (bytes != null) {
          overlay[id] = bytes;
        } else if (deleted) {
          overlay.remove(id);
        }
        final blob = File('${dir.path}/reset.blob')
          ..writeAsBytesSync(bytes ?? []);
        await send({
          'type': 'reset_resolver',
          'incremental': true,
          'updated_sources': bytes != null && !cache ? [id] : [],
          'updated_cache': bytes != null && cache ? [id] : [],
          'deleted_sources': deleted ? [id] : [],
          'deleted_cache': [],
          'overlay_blob': {
            'path': blob.absolute.path,
            'length': bytes?.length ?? 0,
            'index': bytes == null
                ? {}
                : {
                    id: {'offset': 0, 'length': bytes.length},
                  },
          },
        });
        final receipt = await nextTrace();
        expect(receipt['deferred'], true, reason: '$receipt');
        expect(receipt['elapsed_us'], contains('receipt_end'));
        for (final counter in [
          'old_exists_checks',
          'old_reads',
          'updated_extracts',
          'old_extracts',
        ]) {
          expect(receipt['directive_stats'][counter] ?? 0, 0, reason: counter);
        }
        return receipt;
      }

      Future<JsonMap> resolveAction(
        String input,
        String output, {
        String? expectedError,
      }) async {
        final reply = await send({
          'type': 'build_batch',
          'blocked_assets': <String>[output],
          'requests': [
            {
              'id': 0,
              'builder': 'reset_directives_test:resolve',
              'kind': 'normal',
              'instance_key': 'resolve',
              'input': input,
              'phase': 0,
              'is_root': true,
              'options': <String, dynamic>{},
              'triggers': <dynamic>[],
              'allowed_outputs': [output],
            },
          ],
        }, expectedError: expectedError);
        if (expectedError != null) return reply;
        final results = (reply['results'] as List).cast<JsonMap>();
        expect(
          results.single['status'],
          'success',
          reason: '${results.single}',
        );
        return reply;
      }

      Future<Map<String, dynamic>> applyViaResolveAction({
        String? input,
        String? output,
      }) async {
        await resolveAction(
          input ?? '$activePackage|$relDir/trigger.dart',
          output ?? '$activePackage|$relDir/trigger.resolved',
        );
        final applied = await nextTrace();
        expect(applied['applied'], true, reason: '$applied');
        return applied;
      }

      Future<({Map<String, dynamic> receipt, Map<String, dynamic> apply})>
      resetAndApply({
        String? content,
        bool deleted = false,
        bool cache = false,
      }) async {
        final receipt = await resetOnly(
          content: content,
          deleted: deleted,
          cache: cache,
        );
        final apply = await applyViaResolveAction();
        return (receipt: receipt, apply: apply);
      }

      await resetOnly(content: "import 'discarded.dart';");
      await send({'type': 'reset'});

      final first = await resetAndApply(
        content: "import 'a.dart';\nclass First {}",
      );
      expect(first.apply['graph_cleared'], false);
      expect(first.apply['directive_stats']['old_reads'], 1);
      expect(first.apply['directive_stats']['old_same_content_reuses'], 1);
      expect(first.apply['directive_stats']['old_extracts'] ?? 0, 0);

      final same = await resetAndApply(
        content: "import 'a.dart';\nclass First {}",
        cache: true,
      );
      expect(same.apply['graph_cleared'], false);
      expect(same.apply['directive_stats']['updated_extracts'] ?? 0, 0);
      expect(same.apply['directive_stats']['updated_same_content_reuses'], 1);
      expect(same.apply['directive_stats']['old_cache_hits'], 1);
      expect(same.apply['directive_stats']['old_reads'], isNull);
      expect(same.receipt['directive_stats']['old_reads'], isNull);

      activePackage = 'build_runner';
      await send({...initialize, 'package': activePackage});
      final replay = await resetAndApply(
        content: "import 'a.dart';\nclass First {}",
      );
      expect(replay.apply['graph_cleared'], false);
      expect(replay.apply['directive_stats']['updated_same_content_reuses'], 1);
      expect(replay.apply['directive_stats']['old_reads'], 1);
      expect(replay.apply['directive_stats']['old_cache_hits'], isNull);

      for (final incremental in [false, true]) {
        // Request a clean restart, then an incremental reset that must
        // restart because the worker has no bytes for one of its updates.
        await send({
          'type': 'reset_resolver',
          'incremental': incremental,
          'updated_sources': incremental ? ['$id.missing'] : [],
          'updated_cache': [],
          'deleted_sources': [],
          'deleted_cache': [],
          'overlay_blob': null,
        });
        final afterRestart = await resetAndApply(
          content: "import 'a.dart';\nclass First {}",
        );
        expect(
          afterRestart.apply['directive_stats']['updated_extracts'],
          1,
          reason: incremental ? 'missing-output fallback' : 'clean restart',
        );
      }

      // Clean restart absorbing a pending reset (A -> pending B -> clean -> A)
      // must mark the asset's directive baseline unknown and force a clear.
      final outputResolved = '$package|$relDir/output.resolved';
      final pendingB = await resetOnly(
        content: "import 'b.dart';\nclass Intermediate {}",
      );
      expect(pendingB['pending_receipts'], 1);
      await send({
        'type': 'reset_resolver',
        'incremental': false,
        'updated_sources': [],
        'updated_cache': [],
        'deleted_sources': [],
        'deleted_cache': [],
        'overlay_blob': null,
      });
      await resetOnly(content: "import 'a.dart';\nclass First {}");
      final backToA = await applyViaResolveAction(
        input: id,
        output: outputResolved,
      );
      expect(backToA['graph_cleared'], true);

      // Drive A -> B -> clean -> A by resolving output.dart itself
      // (libraryFor walks the library-cycle graph transitively, so the
      // batch reply's dep_graph shows the edges that were loaded).
      final pendingB2 = await resetOnly(
        content: "import 'b.dart';\nclass Intermediate {}",
      );
      expect(pendingB2['pending_receipts'], 1);
      final replyB = await resolveAction(id, outputResolved);
      final applyB = await nextTrace();
      expect(applyB['applied'], true, reason: '$applyB');
      expect(applyB['graph_cleared'], true);
      expect(
        (replyB['dep_graph'] as Map<String, dynamic>)[id],
        contains('$package|$relDir/b.dart'),
        reason: '${replyB['dep_graph']}',
      );
      await send({
        'type': 'reset_resolver',
        'incremental': false,
        'updated_sources': [],
        'updated_cache': [],
        'deleted_sources': [],
        'deleted_cache': [],
        'overlay_blob': null,
      });
      await resetOnly(content: "import 'a.dart';\nclass First {}");
      final replyA = await resolveAction(id, outputResolved);
      final applyA = await nextTrace();
      expect(applyA['applied'], true, reason: '$applyA');
      expect(applyA['graph_cleared'], true);
      final depGraphA = replyA['dep_graph'] as Map<String, dynamic>;
      expect(
        depGraphA[id],
        contains('$package|$relDir/a.dart'),
        reason: '$depGraphA',
      );
      expect(depGraphA[id], isNot(contains('$package|$relDir/b.dart')));

      // Coalesce two consecutive resets without resolver use in between:
      // a single action applies both in one apply trace.
      await send({'type': 'reset'});
      final coalesce1 = await resetOnly(
        content: "import 'b.dart';\nclass Coalesce1 {}",
      );
      expect(coalesce1['pending_receipts'], 1);
      final coalesce2 = await resetOnly(
        content: "import 'a.dart';\nclass Coalesce2 {}",
      );
      expect(coalesce2['pending_receipts'], 2);
      expect(coalesce2['resets_coalesced'], greaterThanOrEqualTo(1));
      final coalescedApply = await applyViaResolveAction();
      expect(coalescedApply['coalesced_receipts'], 2);
      expect(coalescedApply['directive_stats']['old_reads'], 1);
      expect(coalescedApply['graph_cleared'], false);

      // An update superseded by a deletion within the same pending window
      // still clears the graph when its directives changed: applied on its
      // own, the update would have cleared it before the deletion arrived.
      await send({'type': 'reset'});
      await resetOnly(content: "import 'b.dart';\nclass Superseded {}");
      await resetOnly(deleted: true);
      final supersededApply = await applyViaResolveAction();
      expect(supersededApply['graph_cleared'], true);

      // The same sequence with unchanged directives does not clear.
      await resetOnly(content: "import 'a.dart';\nclass SupersededSame {}");
      await resetOnly(deleted: true);
      final supersededSameApply = await applyViaResolveAction();
      expect(supersededSameApply['graph_cleared'], false);

      final body = await resetAndApply(
        content: "import 'a.dart';\nclass Body {}",
      );
      expect(body.apply['graph_cleared'], false);
      expect(body.apply['directive_stats']['updated_extracts'], 1);

      final changed = await resetAndApply(
        content: "import 'b.dart';\nclass Body {}",
      );
      expect(changed.apply['graph_cleared'], true);

      expect(
        (await resetAndApply(deleted: true)).apply['graph_cleared'],
        false,
      );

      final recreated = await resetAndApply(
        content: "import 'b.dart';\nclass Body {}",
      );
      expect(recreated.apply['graph_cleared'], true);
      expect(recreated.apply['directive_stats']['old_cache_misses'], 1);
      expect(recreated.apply['directive_stats']['old_extracts'], 1);

      File(path).writeAsStringSync("import 'b.dart';\nclass OnDisk {}");
      // A watch build replaces the resolver and discards build-scoped extraction.
      await send({'type': 'reset'});
      final next = await resetAndApply(
        content: "import 'b.dart';\nclass Body {}",
      );
      expect(next.apply['graph_cleared'], false);
      expect(next.apply['directive_stats']['updated_extracts'], 1);
      expect(next.apply['directive_stats']['old_reads'], 1);

      await send({'type': 'reset'});
      await resetOnly(contentBytes: [0xff]);
      await resetOnly(deleted: true);
      expect((await applyViaResolveAction())['graph_cleared'], true);

      await send({'type': 'reset'});
      await resetOnly(contentBytes: [0xff]);
      for (final error in [
        'FormatException',
        'Resolver is poisoned by a failed reset apply',
      ]) {
        await resolveAction(
          '$package|$relDir/trigger.dart',
          '$package|$relDir/trigger.resolved',
          expectedError: error,
        );
      }

      File(path).writeAsBytesSync([0xff]);
      for (final superseded in [false, true]) {
        await send({'type': 'reset'});
        await resetOnly(content: 'class Valid {}');
        if (superseded) await resetOnly(deleted: true);
        final applied = await applyViaResolveAction();
        expect(applied['directive_stats']['old_reads'], 1);
        expect(applied['graph_cleared'], true);
        if (!superseded) {
          final next = await resetAndApply(content: 'class StillValid {}');
          expect(next.apply['directive_stats']['old_cache_hits'], 1);
          expect(next.apply['directive_stats']['old_reads'] ?? 0, 0);
          expect(next.apply['graph_cleared'], false);
        }
      }

      // A first generated asset has no old file/graph entry; nonempty directives
      // alone must not cause an unnecessary clear.
      File(path).deleteSync();
      await send({'type': 'reset'});
      expect(
        (await resetAndApply(content: "part of fresh;")).apply['graph_cleared'],
        false,
      );
      // Seed fixed empty dependencies through the reader while the package
      // path used for the disk baseline remains absent.
      final prior = File('${dir.path}/prior.dart')
        ..writeAsStringSync('class Prior {}');
      diskFiles[id] = prior.absolute.path;
      overlay.remove(id);
      activePackage = package;
      await send(initialize);
      await resolveAction(id, outputResolved);
      final newlyPresent = await resetAndApply(content: "import 'a.dart';");
      expect(newlyPresent.apply['directive_stats']['dep_lookups'], 1);
      expect(newlyPresent.apply['graph_cleared'], true);
    },
    timeout: const Timeout(Duration(minutes: 2)),
  );

  group('package switch driver reuse', () {
    late Directory sharedCacheDir;
    late String workerEntrypoint;

    setUpAll(() async {
      sharedCacheDir = Directory(
        '.dart_tool',
      ).createTempSync('pkg-switch-cache-');
      if (kernelDirectory != null) {
        workerEntrypoint = helper;
      } else {
        final compiled = '${sharedCacheDir.absolute.path}/worker.dill';
        final result = await Process.run(Platform.resolvedExecutable, [
          'compile',
          'kernel',
          helper,
          '-o',
          compiled,
        ]);
        workerEntrypoint = result.exitCode == 0 ? compiled : helper;
      }
    });

    tearDownAll(() {
      sharedCacheDir.deleteSync(recursive: true);
    });

    test('sync shadow records first operation and respects the gate', () async {
      const input = 'build_runner_accelerator|lib/entry.dart';
      const source = 'final inferred = 1;';
      final file = File('${sharedCacheDir.path}/shadow.dart')
        ..writeAsStringSync(source);
      for (final enabled in [true, false]) {
        final worker = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: {input: file.absolute.path},
          syncShadow: enabled,
        );
        try {
          await worker.initialize('build_runner_accelerator');
          await worker.send({
            'type': 'reset_resolver',
            'epoch': 1,
            'base': 0,
            'target': 7,
            'updated_sources': [],
            'updated_cache': [],
            'deleted_sources': [],
            'deleted_cache': [],
            'released_sources': [],
            'released_cache': [],
            'incremental': true,
            'overlay_blob': {'path': null, 'length': 0, 'index': {}},
          });
          final copy = await worker.runBuilder(
            builder: 'reset_directives_test:copy',
            input: input,
            output: 'build_runner_accelerator|lib/entry.copy',
            kind: 'post_process',
          );
          expect(copy.output, source);
          await worker.runBuilder(
            builder: 'reset_directives_test:inferred_type',
            input: input,
            output: 'build_runner_accelerator|lib/entry.types',
          );
        } finally {
          await worker.close();
        }
        if (enabled) {
          final reset = worker.shadowEvents.first;
          expect(reset, {
            'event': 'reset',
            'pid': worker._process.pid,
            'epoch': 1,
            'base': 0,
            'target': 7,
            'updated': 0,
            'deleted': 0,
            'released': 0,
            'elapsed_us': greaterThanOrEqualTo(0),
          });
          final batches = worker.shadowEvents.skip(1);
          expect(batches.map((e) => e['received_target']), [7, 7]);
          final actions = batches.map((e) => e['actions'].single);
          expect(actions.map((a) => a['first_sync_op']), [null, 'resolver']);
          expect(actions.map((a) => a['resolver_used']), [false, true]);
          expect(actions.map((a) => a['post_process']), [true, false]);
        } else {
          expect(worker.shadowEvents, isEmpty);
        }
      }
    }, timeout: const Timeout(Duration(minutes: 2)));

    test(
      'sync shadow classifies evicted canRead and post-reset glob misses',
      () async {
        const input = 'build_runner_accelerator|lib/entry.dart';
        const probe = 'build_runner_accelerator|lib/entry.txt';
        final file = File('${sharedCacheDir.path}/evicted.dart')
          ..writeAsStringSync('final x = 1;');
        final probeFile = File('${sharedCacheDir.path}/evicted.txt')
          ..writeAsStringSync('ok');
        final diskFiles = <String, String>{
          input: file.absolute.path,
          probe: probeFile.absolute.path,
        };
        final worker = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
          syncShadow: true,
        );
        try {
          await worker.initialize('build_runner_accelerator');
          // Populate readableCache and visibleAssetsCache (2nd glob populates).
          final read1 = await worker.runBuilder(
            builder: 'reset_directives_test:can_read',
            input: input,
            output: 'build_runner_accelerator|lib/entry.readable',
          );
          expect(read1.output, 'true');
          await worker.runBuilder(
            builder: 'reset_directives_test:glob',
            input: input,
            output: 'build_runner_accelerator|lib/entry.glob',
          );
          await worker.runBuilder(
            builder: 'reset_directives_test:glob',
            input: input,
            output: 'build_runner_accelerator|lib/entry.glob',
          );
          // Evict probe and clear visibleAssetsCache via a delta reset.
          await worker.send({
            'type': 'reset_resolver',
            'epoch': 1,
            'base': 0,
            'target': 1,
            'updated_sources': [],
            'updated_cache': [],
            'deleted_sources': [probe],
            'deleted_cache': [],
            'released_sources': [],
            'released_cache': [],
            'incremental': true,
            'overlay_blob': {'path': null, 'length': 0, 'index': {}},
          });
          // Remove from diskFiles so canRead misses cache and hits RPC.
          diskFiles.remove(probe);
          final read2 = await worker.runBuilder(
            builder: 'reset_directives_test:can_read',
            input: input,
            output: 'build_runner_accelerator|lib/entry.readable',
          );
          expect(read2.output, 'false');
          final globAfterReset = await worker.runBuilder(
            builder: 'reset_directives_test:glob',
            input: input,
            output: 'build_runner_accelerator|lib/entry.glob',
          );
          expect(globAfterReset.output, '1');
          // A new build clears the evicted shadow sets.
          await worker.send({'type': 'reset'});
          await worker.runBuilder(
            builder: 'reset_directives_test:can_read',
            input: input,
            output: 'build_runner_accelerator|lib/entry.readable',
          );
          await worker.runBuilder(
            builder: 'reset_directives_test:glob',
            input: input,
            output: 'build_runner_accelerator|lib/entry.glob',
          );
        } finally {
          await worker.close();
        }
        final batchOps = [
          for (final event in worker.shadowEvents)
            if (event['event'] == 'batch')
              (event['actions'] as List).single['first_sync_op'],
        ];
        // Batch 0 hits pathCache during BuildStepImpl.canRead preload; batches
        // 3 and 4 miss cleared caches but match evictedIds/evictedGlobKeys;
        // batches 5 and 6 run the same misses after a build reset clears them.
        expect(batchOps, [
          'cached_read',
          null,
          null,
          'cached_read',
          'glob',
          null,
          null,
        ]);
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );

    test('summary preserves resolver results and skips Dart metrics', () async {
      const input = 'build_runner_accelerator|lib/entry.dart';
      final file = File('${sharedCacheDir.path}/entry.dart')
        ..writeAsStringSync('final inferred = 1;');
      Future<JsonMap> build(String mode) async {
        final worker = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: {input: file.absolute.path},
          metricsMode: mode,
        );
        late JsonMap reply;
        try {
          await worker.initialize('build_runner_accelerator');
          final action = await worker.runBuilder(
            builder: 'reset_directives_test:inferred_type',
            input: input,
            output: 'build_runner_accelerator|lib/entry.types',
            waitForMetrics: mode == '1',
          );
          expect(action.output, 'inferred:int');
          reply = action.reply;
        } finally {
          await worker.close();
        }
        expect(worker.metricsLines, mode == '1' ? 1 : 0);
        expect(worker.actionMetricsLines, mode == '1' ? 1 : 0);
        (reply['results'] as List).single.remove('execution_us');
        return reply;
      }

      expect(await build('summary'), await build('1'));
    }, timeout: const Timeout(Duration(minutes: 2)));

    test(
      'reuses analysis driver on set_package while reflecting shared dependency type changes',
      () async {
        final dir = Directory('.dart_tool').createTempSync('pkg-switch-types-');
        addTearDown(() => dir.deleteSync(recursive: true));

        final sharedFile = File('${dir.path}/shared_api.dart')
          ..writeAsStringSync('int sharedValue() => 1;\n');
        final entryAFile = File('${dir.path}/entry_a.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            'final inferred = sharedValue();\n',
          );
        final entryBFile = File('${dir.path}/entry_b.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            'final inferred = sharedValue();\n',
          );

        final diskFiles = <String, String>{
          'path|lib/shared_api.dart': sharedFile.absolute.path,
          'build_runner_accelerator|lib/entry_a.dart': entryAFile.absolute.path,
          'build_runner|lib/entry_b.dart': entryBFile.absolute.path,
        };

        final reused = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
        );
        addTearDown(reused.close);
        final reinit = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
        );
        addTearDown(reinit.close);

        await reused.initialize('build_runner_accelerator');
        await reinit.initialize('build_runner_accelerator');

        final reusedA = await reused.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        final reinitA = await reinit.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        expect(reusedA.output, 'inferred:int');
        expect(reinitA.output, 'inferred:int');
        expect(reusedA.metrics['driver_creations'], 1);
        expect(reusedA.metrics['resolver_replacements'], 0);
        expect(reinitA.metrics['driver_creations'], 1);
        expect(reinitA.metrics['resolver_replacements'], 0);

        // Mutate the shared dependency so its inferred return type changes.
        sharedFile.writeAsStringSync("String sharedValue() => 'updated';\n");

        await reused.setPackage('build_runner');
        await reinit.initialize('build_runner');

        final reusedB = await reused.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
        );
        final reinitB = await reinit.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
        );

        expect(reusedB.output, 'inferred:String');
        expect(reusedB.output, reinitB.output);
        expect(reusedB.metrics['driver_creations'], 1);
        expect(reusedB.metrics['resolver_replacements'], 0);
        expect(reinitB.metrics['driver_creations'], 2);
        expect(reinitB.metrics['resolver_replacements'], 1);
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );

    test(
      'reflects deleted, recreated, and package-specific assets across A -> B -> A switches',
      () async {
        final dir = Directory(
          '.dart_tool',
        ).createTempSync('pkg-switch-visibility-');
        addTearDown(() => dir.deleteSync(recursive: true));

        final sharedFile = File('${dir.path}/shared_api.dart')
          ..writeAsStringSync('int sharedValue() => 1;\n');
        final entryAFile = File('${dir.path}/entry_a.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            "import 'package:build_runner_accelerator/a_only.dart';\n"
            'final v = sharedValue();\n'
            'final a = onlyInA();\n',
          );
        final entryBFile = File('${dir.path}/entry_b.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            "import 'package:build_runner_accelerator/a_only.dart';\n"
            "import 'package:build_runner/b_only.dart';\n"
            'final v = sharedValue();\n'
            'final a = onlyInA();\n'
            'final b = onlyInB();\n',
          );
        final bOnlyFile = File('${dir.path}/b_only.dart')
          ..writeAsStringSync('bool onlyInB() => true;\n');

        final diskFiles = <String, String>{
          'path|lib/shared_api.dart': sharedFile.absolute.path,
          'build_runner_accelerator|lib/entry_a.dart': entryAFile.absolute.path,
          'build_runner|lib/entry_b.dart': entryBFile.absolute.path,
        };
        final overlay = <String, String>{
          'build_runner_accelerator|lib/a_only.dart':
              'double onlyInA() => 1.5;\n',
        };

        final reused = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
          overlay: overlay,
        );
        addTearDown(reused.close);
        final reinit = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
          overlay: overlay,
        );
        addTearDown(reinit.close);

        await reused.initialize('build_runner_accelerator');
        await reinit.initialize('build_runner_accelerator');

        final reusedA1 = await reused.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        final reinitA1 = await reinit.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        expect(reusedA1.output, 'a:double\nv:int');
        expect(reusedA1.output, reinitA1.output);

        // Delete the shared file and remove A's overlay asset; expose b_only.
        diskFiles.remove('path|lib/shared_api.dart');
        sharedFile.deleteSync();
        overlay.remove('build_runner_accelerator|lib/a_only.dart');
        diskFiles['build_runner|lib/b_only.dart'] = bOnlyFile.absolute.path;

        await reused.setPackage('build_runner');
        await reinit.initialize('build_runner');

        final reusedB = await reused.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
        );
        final reinitB = await reinit.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
        );
        expect(reusedB.output, reinitB.output);
        expect(reusedB.output, contains('b:bool'));
        expect(reusedB.output, isNot(contains('v:int')));
        expect(reusedB.output, isNot(contains('a:double')));
        expect(reusedB.metrics['driver_creations'], 1);
        expect(reusedB.metrics['resolver_replacements'], 0);

        // Recreate the shared file with a new return type and switch back to A.
        sharedFile.writeAsStringSync('List<int> sharedValue() => const [1];\n');
        diskFiles['path|lib/shared_api.dart'] = sharedFile.absolute.path;

        await reused.setPackage('build_runner_accelerator');
        await reinit.initialize('build_runner_accelerator');

        final reusedA2 = await reused.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        final reinitA2 = await reinit.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        expect(reusedA2.output, reinitA2.output);
        expect(reusedA2.output, contains('v:List<int>'));
        expect(reusedA2.output, isNot(contains('a:double')));
        expect(reusedA2.metrics['driver_creations'], 1);
        expect(reusedA2.metrics['resolver_replacements'], 0);
        expect(reusedA2.metrics['cycle_graph_file_loads'], greaterThan(0));
        final depGraphA2 = reusedA2.reply['dep_graph'] as Map<String, dynamic>;
        expect(
          depGraphA2['build_runner_accelerator|lib/entry_a.dart'],
          contains('path|lib/shared_api.dart'),
          reason: '$depGraphA2',
        );
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );

    test(
      'discards unapplied pending reset and clears dep graph across set_package',
      () async {
        final dir = Directory(
          '.dart_tool',
        ).createTempSync('pkg-switch-pending-');
        addTearDown(() => dir.deleteSync(recursive: true));

        final sharedA = File('${dir.path}/shared_a.dart')
          ..writeAsStringSync('int aVal() => 1;\n');
        final sharedB = File('${dir.path}/shared_b.dart')
          ..writeAsStringSync('String bVal() => "b";\n');
        final entryA = File('${dir.path}/entry_a.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_a.dart';\n"
            'final inferred = aVal();\n',
          );
        final entryB = File('${dir.path}/entry_b.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_b.dart';\n"
            'final inferred = bVal();\n',
          );

        final diskFiles = <String, String>{
          'path|lib/shared_a.dart': sharedA.absolute.path,
          'path|lib/shared_b.dart': sharedB.absolute.path,
          'build_runner_accelerator|lib/entry_a.dart': entryA.absolute.path,
          'build_runner|lib/entry_b.dart': entryB.absolute.path,
        };

        final worker = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
        );
        addTearDown(worker.close);

        await worker.initialize('build_runner_accelerator');
        final resA = await worker.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        expect(resA.output, 'inferred:int');
        expect(resA.metrics['driver_creations'], 1);
        final depGraphA1 = resA.reply['dep_graph'] as Map<String, dynamic>;
        expect(
          depGraphA1['build_runner_accelerator|lib/entry_a.dart'],
          contains('path|lib/shared_a.dart'),
          reason: '$depGraphA1',
        );

        // Enqueue an incremental reset in package A without applying it.
        final overlayContent = utf8.encode(
          "import 'package:path/shared_a.dart';\nfinal pending = aVal();\n",
        );
        final blob = File('${dir.path}/pending.blob')
          ..writeAsBytesSync(overlayContent);
        const pendingAsset = 'build_runner_accelerator|lib/pending_a.dart';
        await worker.send({
          'type': 'reset_resolver',
          'incremental': true,
          'updated_sources': [pendingAsset],
          'updated_cache': <String>[],
          'deleted_sources': <String>[],
          'deleted_cache': <String>[],
          'overlay_blob': {
            'path': blob.absolute.path,
            'length': overlayContent.length,
            'index': {
              pendingAsset: {'offset': 0, 'length': overlayContent.length},
            },
          },
        });
        final receipt = await worker.nextResetTrace();
        expect(receipt['deferred'], true);

        // Switch directly to package B; the pending reset must be discarded.
        await worker.setPackage('build_runner');
        final resB = await worker.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
        );
        expect(resB.output, 'inferred:String');
        expect(resB.metrics['driver_creations'], 1);
        expect(resB.metrics['resolver_replacements'], 0);
        expect(
          worker.resetTraces.where((trace) => trace['applied'] == true),
          isEmpty,
        );
        final depGraphB = resB.reply['dep_graph'] as Map<String, dynamic>;
        expect(
          depGraphB['build_runner|lib/entry_b.dart'],
          contains('path|lib/shared_b.dart'),
        );
        expect(
          depGraphB.containsKey('build_runner_accelerator|lib/entry_a.dart'),
          isFalse,
        );
        expect(depGraphB.containsKey(pendingAsset), isFalse);

        // Change entry_a's import and return to package A (A -> B -> A).
        // Because set_package clears the library-cycle graph, returning to A
        // must re-walk entry_a and report its updated dependency edge instead
        // of serving stale graph entries from the first visit.
        entryA.writeAsStringSync(
          "import 'package:path/shared_b.dart';\n"
          'final inferred = bVal();\n',
        );
        await worker.setPackage('build_runner_accelerator');
        final resA2 = await worker.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
        );
        expect(resA2.output, 'inferred:String');
        expect(resA2.metrics['driver_creations'], 1);
        expect(resA2.metrics['resolver_replacements'], 0);
        expect(
          resA2.metrics['cycle_graph_file_loads'],
          greaterThanOrEqualTo(2),
        );
        final depGraphA2 = resA2.reply['dep_graph'] as Map<String, dynamic>;
        expect(
          depGraphA2['build_runner_accelerator|lib/entry_a.dart'],
          contains('path|lib/shared_b.dart'),
          reason: '$depGraphA2',
        );
        expect(
          depGraphA2['build_runner_accelerator|lib/entry_a.dart'],
          isNot(contains('path|lib/shared_a.dart')),
          reason: '$depGraphA2',
        );
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );

    test(
      'clears learned API fingerprints across set_package while reusing driver',
      () async {
        final dir = Directory(
          '.dart_tool',
        ).createTempSync('pkg-switch-fingerprints-');
        addTearDown(() => dir.deleteSync(recursive: true));

        final sharedA = File('${dir.path}/shared_a.dart')
          ..writeAsStringSync('int aVal() => 1;\n');
        final sharedB = File('${dir.path}/shared_b.dart')
          ..writeAsStringSync("String bVal() => 'b';\n");
        final entryA = File('${dir.path}/entry_a.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_a.dart';\n"
            'final inferred = aVal();\n',
          );
        final entryB = File('${dir.path}/entry_b.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_b.dart';\n"
            'final inferred = bVal();\n',
          );

        final worker = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: {
            'path|lib/shared_a.dart': sharedA.absolute.path,
            'path|lib/shared_b.dart': sharedB.absolute.path,
            'build_runner_accelerator|lib/entry_a.dart': entryA.absolute.path,
            'build_runner|lib/entry_b.dart': entryB.absolute.path,
          },
        );
        addTearDown(worker.close);

        await worker.initialize('build_runner_accelerator');
        final resA = await worker.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.types',
          apiCutoff: true,
        );
        expect(resA.output, 'inferred:int');
        expect(resA.metrics['driver_creations'], 1);
        expect(resA.metrics['resolver_replacements'], 0);
        final fpA = resA.reply['api_fingerprints'] as Map<String, dynamic>;
        expect(
          fpA['build_runner_accelerator|lib/entry_a.dart'],
          allOf(isA<Map<String, dynamic>>(), contains('fingerprint')),
          reason: '$fpA',
        );
        expect(
          fpA['path|lib/shared_a.dart'],
          allOf(isA<Map<String, dynamic>>(), contains('fingerprint')),
          reason: '$fpA',
        );

        await worker.setPackage('build_runner');
        final resB = await worker.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
          apiCutoff: true,
        );
        expect(resB.output, 'inferred:String');
        expect(resB.metrics['driver_creations'], 1);
        expect(resB.metrics['resolver_replacements'], 0);
        final fpB = resB.reply['api_fingerprints'] as Map<String, dynamic>;
        expect(
          fpB['build_runner|lib/entry_b.dart'],
          allOf(isA<Map<String, dynamic>>(), contains('fingerprint')),
          reason: '$fpB',
        );
        expect(
          fpB['path|lib/shared_b.dart'],
          allOf(isA<Map<String, dynamic>>(), contains('fingerprint')),
          reason: '$fpB',
        );
        expect(
          fpB.containsKey('build_runner_accelerator|lib/entry_a.dart'),
          isFalse,
          reason: '$fpB',
        );
        expect(
          fpB.containsKey('path|lib/shared_a.dart'),
          isFalse,
          reason: '$fpB',
        );
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );

    test(
      'creates the driver lazily in package B when package A never used the resolver',
      () async {
        final dir = Directory('.dart_tool').createTempSync('pkg-switch-lazy-');
        addTearDown(() => dir.deleteSync(recursive: true));

        final sharedFile = File('${dir.path}/shared_api.dart')
          ..writeAsStringSync('int sharedValue() => 1;\n');
        final entryAFile = File('${dir.path}/entry_a.dart')
          ..writeAsStringSync('class Unused {}\n');
        final entryBFile = File('${dir.path}/entry_b.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            'final inferred = sharedValue();\n',
          );

        final worker = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: {
            'path|lib/shared_api.dart': sharedFile.absolute.path,
            'build_runner_accelerator|lib/entry_a.dart':
                entryAFile.absolute.path,
            'build_runner|lib/entry_b.dart': entryBFile.absolute.path,
          },
        );
        addTearDown(worker.close);

        await worker.initialize('build_runner_accelerator');
        final resA = await worker.runBuilder(
          builder: 'reset_directives_test:noop',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.noop',
        );
        expect(resA.output, 'noop');
        expect(resA.metrics['driver_creations'], 0);
        expect(resA.metrics['resolver_replacements'], 0);

        await worker.setPackage('build_runner');
        final resB = await worker.runBuilder(
          builder: 'reset_directives_test:inferred_type',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.types',
        );
        expect(resB.output, 'inferred:int');
        expect(resB.metrics['driver_creations'], 1);
        expect(resB.metrics['resolver_replacements'], 0);
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );

    test(
      'keeps SDK library elements usable after set_package and file changes',
      () async {
        final dir = Directory('.dart_tool').createTempSync('pkg-switch-sdk-');
        addTearDown(() => dir.deleteSync(recursive: true));

        final sharedFile = File('${dir.path}/shared_api.dart')
          ..writeAsStringSync('int sharedValue() => 1;\n');
        final entryAFile = File('${dir.path}/entry_a.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            'final value = sharedValue();\n',
          );
        final entryBFile = File('${dir.path}/entry_b.dart')
          ..writeAsStringSync(
            "import 'package:path/shared_api.dart';\n"
            'final value = sharedValue();\n',
          );

        final diskFiles = <String, String>{
          'path|lib/shared_api.dart': sharedFile.absolute.path,
          'build_runner_accelerator|lib/entry_a.dart': entryAFile.absolute.path,
          'build_runner|lib/entry_b.dart': entryBFile.absolute.path,
        };

        final reused = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
        );
        addTearDown(reused.close);
        final reinit = await _WorkerSession.start(
          helper: workerEntrypoint,
          cacheDir: sharedCacheDir.absolute.path,
          diskFiles: diskFiles,
        );
        addTearDown(reinit.close);

        await reused.initialize('build_runner_accelerator');
        await reinit.initialize('build_runner_accelerator');

        final reusedA = await reused.runBuilder(
          builder: 'reset_directives_test:sdk_libraries',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.sdk',
        );
        final reinitA = await reinit.runBuilder(
          builder: 'reset_directives_test:sdk_libraries',
          input: 'build_runner_accelerator|lib/entry_a.dart',
          output: 'build_runner_accelerator|lib/entry_a.sdk',
        );
        expect(reusedA.output, reinitA.output);
        expect(
          reusedA.output,
          endsWith(',type=int,isInt=true,isString=false,sameSession=true'),
        );

        sharedFile.writeAsStringSync("String sharedValue() => 'after';\n");

        await reused.setPackage('build_runner');
        await reinit.initialize('build_runner');

        final reusedB = await reused.runBuilder(
          builder: 'reset_directives_test:sdk_libraries',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.sdk',
        );
        final reinitB = await reinit.runBuilder(
          builder: 'reset_directives_test:sdk_libraries',
          input: 'build_runner|lib/entry_b.dart',
          output: 'build_runner|lib/entry_b.sdk',
        );
        expect(reusedB.output, reinitB.output);
        expect(
          reusedB.output,
          endsWith(',type=String,isInt=false,isString=true,sameSession=true'),
        );
        expect(reusedB.metrics['driver_creations'], 1);
        expect(reusedB.metrics['resolver_replacements'], 0);
        expect(reinitB.metrics['driver_creations'], 2);
        expect(reinitB.metrics['resolver_replacements'], 1);
      },
      timeout: const Timeout(Duration(minutes: 2)),
    );
  });
}

class _WorkerSession {
  _WorkerSession._({
    required Process process,
    required Map<String, String> diskFiles,
    required Map<String, String> overlay,
  }) : _process = process,
       _diskFiles = diskFiles,
       _overlay = overlay,
       _reader = FrameReader(_resultMetadata(process.stdout)),
       _writer = FrameWriter(process.stdin) {
    _resetTraces = StreamQueue(_resetTraceController.stream);
    _actionMetrics = StreamQueue(_actionMetricsController.stream);
    _stderrDone = process.stderr
        .transform(utf8.decoder)
        .transform(const LineSplitter())
        .forEach((line) {
          if (line.startsWith('BRA_SYNC_SHADOW ')) {
            shadowEvents.add(
              jsonDecode(line.substring('BRA_SYNC_SHADOW '.length)) as JsonMap,
            );
          } else if (line.startsWith('BRA_RESET_TRACE ')) {
            final parsed =
                jsonDecode(line.substring('BRA_RESET_TRACE '.length))
                    as Map<String, dynamic>;
            resetTraces.add(parsed);
            _resetTraceController.add(parsed);
          } else if (line.startsWith('Dart metrics: ')) {
            metricsLines++;
          } else if (line.startsWith('Dart action metrics: ')) {
            actionMetricsLines++;
            final parsed =
                jsonDecode(line.substring('Dart action metrics: '.length))
                    as Map<String, dynamic>;
            _actionMetricsController.add(parsed);
          }
        });
  }

  static Future<_WorkerSession> start({
    required String helper,
    required String cacheDir,
    required Map<String, String> diskFiles,
    Map<String, String>? overlay,
    String metricsMode = '1',
    bool syncShadow = false,
  }) async {
    final child = await Process.start(
      Platform.resolvedExecutable,
      [
        '--packages=${File('.dart_tool/package_config.json').absolute.path}',
        helper,
      ],
      environment: {
        'BUILD_RUNNER_ACCELERATOR_WALL_TRACE': '1',
        'BUILD_RUNNER_ACCELERATOR_METRICS': metricsMode,
        'BUILD_RUNNER_ACCELERATOR_SYNC_SHADOW': syncShadow ? '1' : '0',
        'BUILD_RUNNER_ACCELERATOR_CACHE': cacheDir,
      },
    );
    return _WorkerSession._(
      process: child,
      diskFiles: diskFiles,
      overlay: overlay ?? <String, String>{},
    );
  }

  final Process _process;
  final Map<String, String> _diskFiles;
  final Map<String, String> _overlay;
  final FrameReader _reader;
  final FrameWriter _writer;
  final _resetTraceController = StreamController<Map<String, dynamic>>();
  final _actionMetricsController = StreamController<Map<String, dynamic>>();
  late final Future<void> _stderrDone;
  final shadowEvents = <JsonMap>[];
  int metricsLines = 0;
  int actionMetricsLines = 0;
  late final StreamQueue<Map<String, dynamic>> _resetTraces;
  late final StreamQueue<Map<String, dynamic>> _actionMetrics;
  final List<Map<String, dynamic>> resetTraces = <Map<String, dynamic>>[];
  final _interner = TestAssetInterner();
  var _sequence = 0;

  Future<JsonMap> send(JsonMap message) async {
    final request = ++_sequence;
    await _writer.send({'v': 1, 'id': request, ..._interner.encode(message)});
    while (true) {
      final response = await _reader.next().timeout(
        const Duration(seconds: 60),
      );
      expect(response, isNotNull);
      if (response!['type'] == 'asset_request') {
        await _handleAssetRequest(response);
        continue;
      }
      expect(response['id'], request);
      final expectedType = switch (message['type']) {
        'initialize' => 'initialized',
        'set_package' => 'package_set',
        'build_batch' => 'build_batch_result',
        final other => other,
      };
      expect(response['type'], expectedType, reason: '$response');
      return response;
    }
  }

  Future<void> _handleAssetRequest(JsonMap response) async {
    final op = response['op'];
    final reqId = response['id'];
    if (op == 'can_read') {
      final asset = response['asset'] as String;
      if (_overlay.containsKey(asset)) {
        await _writer.send({
          'v': 1,
          'type': 'asset_response',
          'id': reqId,
          'ok': true,
          'value': true,
        });
      } else {
        final filePath = _diskFiles[asset];
        await _writer.send({
          'v': 1,
          'type': 'asset_response',
          'id': reqId,
          'ok': true,
          'value': filePath != null,
          if (filePath != null) 'path': filePath,
        });
      }
    } else if (op == 'read') {
      final asset = response['asset'] as String;
      if (_overlay.containsKey(asset)) {
        final bytes = utf8.encode(_overlay[asset]!);
        final metadata = utf8.encode(
          jsonEncode({
            'v': 1,
            'type': 'asset_response',
            'id': reqId,
            'ok': true,
            'encoding': 'raw',
            'length': bytes.length,
          }),
        );
        _process.stdin.add(
          _frame([...ascii.encode('BRAB'), ..._frame(metadata), ...bytes]),
        );
        await _process.stdin.flush();
      } else {
        final filePath = _diskFiles[asset];
        await _writer.send({
          'v': 1,
          'type': 'asset_response',
          'id': reqId,
          'ok': filePath != null,
          if (filePath != null) 'path': filePath,
          if (filePath == null) 'error': 'asset not found: $asset',
        });
      }
    } else if (op == 'resolve_assets') {
      final assets = (response['assets'] as List).cast<String>();
      final entries = <Map<String, Object>>[];
      final rawBytes = BytesBuilder(copy: false);
      var hasOverlayBytes = false;
      for (final asset in assets) {
        if (_overlay.containsKey(asset)) {
          final bytes = utf8.encode(_overlay[asset]!);
          entries.add({
            'status': 'bytes',
            'offset': rawBytes.length,
            'length': bytes.length,
          });
          rawBytes.add(bytes);
          hasOverlayBytes = true;
        } else if (_diskFiles[asset] case final filePath?) {
          entries.add({'status': 'path', 'path': filePath});
        } else {
          entries.add({'status': 'not_found'});
        }
      }
      if (hasOverlayBytes) {
        final metadata = utf8.encode(
          jsonEncode({
            'v': 1,
            'type': 'asset_response',
            'id': reqId,
            'ok': true,
            'assets': entries,
          }),
        );
        _process.stdin.add(
          _frame([
            ...ascii.encode('BRAB'),
            ..._frame(metadata),
            ...rawBytes.takeBytes(),
          ]),
        );
        await _process.stdin.flush();
      } else {
        await _writer.send({
          'v': 1,
          'type': 'asset_response',
          'id': reqId,
          'ok': true,
          'assets': entries,
        });
      }
    } else if (op == 'list_visible_assets') {
      final package = response['package'] as String;
      final prefix = '$package|';
      final sources = [
        for (final asset in _diskFiles.keys)
          if (asset.startsWith(prefix)) asset.substring(prefix.length),
      ]..sort();
      await _writer.send({
        'v': 1,
        'type': 'asset_response',
        'id': reqId,
        'ok': true,
        'sources': sources,
        'generated': <String>[],
      });
    } else if (op == 'find_assets') {
      final package = response['package'] as String;
      final prefix = '$package|';
      final assets = [
        for (final asset in _diskFiles.keys)
          if (asset.startsWith(prefix)) asset,
      ]..sort();
      await _writer.send({
        'v': 1,
        'type': 'asset_response',
        'id': reqId,
        'ok': true,
        'assets': assets,
      });
    } else {
      fail('Unexpected asset RPC op: $response');
    }
  }

  Future<JsonMap> initialize(String package) => send({
    'type': 'initialize',
    'input_restrictions': <String, List<String>>{},
    'package': package,
    'phase_count': 8,
    'root': Directory.current.absolute.path,
    'resolver_mode': 'dart_local',
    'accelerator_version': buildRunnerAcceleratorVersion,
  });

  Future<JsonMap> setPackage(String package) =>
      send({'type': 'set_package', 'package': package});

  Future<({JsonMap reply, String output, Map<String, dynamic> metrics})>
  runBuilder({
    required String builder,
    required String input,
    required String output,
    bool apiCutoff = false,
    bool waitForMetrics = true,
    String kind = 'normal',
  }) async {
    final reply = await send({
      'type': 'build_batch',
      'blocked_assets': <String>[output],
      'requests': [
        {
          'id': 0,
          'builder': builder,
          'kind': kind,
          'instance_key': builder,
          'input': input,
          'phase': 0,
          'is_root': true,
          'options': <String, dynamic>{},
          'triggers': <dynamic>[],
          'allowed_outputs': [output],
          if (apiCutoff) 'api_cutoff': true,
        },
      ],
    });
    final results = (reply['results'] as List).cast<JsonMap>();
    final result = results.single;
    expect(result['status'], 'success', reason: '$result');
    final outputs = (result['outputs'] as List).cast<JsonMap>();
    final content = outputs.single['content'] as String;
    final metrics = waitForMetrics
        ? await _actionMetrics.next.timeout(const Duration(seconds: 60))
        : <String, dynamic>{};
    return (reply: reply, output: content, metrics: metrics);
  }

  Future<Map<String, dynamic>> nextResetTrace() =>
      _resetTraces.next.timeout(const Duration(seconds: 60));

  Future<void> close() async {
    _process.kill();
    await _process.exitCode;
    await _stderrDone;
    await _resetTraces.cancel(immediate: true);
    await _actionMetrics.cancel(immediate: true);
    await _resetTraceController.close();
    await _actionMetricsController.close();
  }
}
