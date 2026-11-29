import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:async/async.dart';
import 'package:build_runner_accelerator/src/frontend_binary_resolver.dart'
    show buildRunnerAcceleratorVersion;
import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:test/test.dart';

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
      final overlay = <String, String>{};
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
      var sequence = 0;
      Future<JsonMap> send(JsonMap message) async {
        final request = ++sequence;
        await writer.send({'v': 1, 'id': request, ...message});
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
              final bytes = utf8.encode(overlay[response['asset']]!);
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
        bool deleted = false,
        bool cache = false,
      }) async {
        if (content != null) {
          overlay[id] = content;
        } else if (deleted) {
          overlay.remove(id);
        }
        final bytes = utf8.encode(content ?? '');
        final blob = File('${dir.path}/reset.blob')..writeAsBytesSync(bytes);
        await send({
          'type': 'reset_resolver',
          'incremental': true,
          'updated_sources': content != null && !cache ? [id] : [],
          'updated_cache': content != null && cache ? [id] : [],
          'deleted_sources': deleted ? [id] : [],
          'deleted_cache': [],
          'overlay_blob': {
            'path': blob.absolute.path,
            'length': bytes.length,
            'index': content == null
                ? {}
                : {
                    id: {'offset': 0, 'length': bytes.length},
                  },
          },
        });
        final receipt = await nextTrace();
        expect(receipt['deferred'], true, reason: '$receipt');
        return receipt;
      }

      Future<JsonMap> resolveAction(String input, String output) async {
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
        });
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

      final first = await resetAndApply(
        content: "import 'a.dart';\nclass First {}",
      );
      expect(first.apply['graph_cleared'], false);
      expect(first.receipt['directive_stats']['old_reads'], 1);
      expect(first.receipt['directive_stats']['old_same_content_reuses'], 1);
      expect(first.receipt['directive_stats']['old_extracts'] ?? 0, 0);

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
      expect(replay.receipt['directive_stats']['old_reads'], 1);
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
      expect(coalescedApply['graph_cleared'], false);

      // An update superseded by a deletion within the same pending window
      // still clears the graph when its directives changed: applied on its
      // own, the update would have cleared it before the deletion arrived.
      await resetOnly(content: "import 'b.dart';\nclass Superseded {}");
      await resetOnly(deleted: true);
      final supersededApply = await applyViaResolveAction();
      expect(supersededApply['graph_cleared'], true);

      // The same sequence with unchanged directives does not clear.
      await resetOnly(content: "import 'a.dart';\nclass Restored {}");
      await applyViaResolveAction();
      await resetOnly(content: "import 'a.dart';\nclass SupersededSame {}");
      await resetOnly(deleted: true);
      final supersededSameApply = await applyViaResolveAction();
      expect(supersededSameApply['graph_cleared'], false);

      final body = await resetAndApply(
        content: "import 'a.dart';\nclass Body {}",
      );
      expect(body.apply['graph_cleared'], false);
      // The receipt-time baseline capture already scanned this content, so
      // the apply reuses that extraction instead of scanning it again.
      expect(body.apply['directive_stats']['updated_extracts'] ?? 0, 0);
      expect(body.apply['directive_stats']['updated_same_content_reuses'], 1);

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
      expect(recreated.receipt['directive_stats']['old_extracts'], 1);

      // A watch build replaces the resolver and discards build-scoped extraction.
      await send({'type': 'reset'});
      final next = await resetAndApply(
        content: "import 'b.dart';\nclass Body {}",
      );
      expect(next.apply['graph_cleared'], true);
      expect(next.apply['directive_stats']['updated_extracts'] ?? 0, 0);
      expect(next.apply['directive_stats']['updated_same_content_reuses'], 1);
      expect(
        next.receipt['directive_stats']['old_same_content_reuses'] ?? 0,
        0,
      );
      expect(next.receipt['directive_stats']['old_reads'], 1);

      // A first generated asset has no old file/graph entry; nonempty directives
      // alone must not cause an unnecessary clear.
      File(path).deleteSync();
      await send({'type': 'reset'});
      expect(
        (await resetAndApply(content: "part of fresh;")).apply['graph_cleared'],
        false,
      );
    },
    timeout: const Timeout(Duration(minutes: 2)),
  );
}
