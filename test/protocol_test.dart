import 'dart:io';

import 'package:build_runner_accelerator/src/frontend_binary_resolver.dart'
    show buildRunnerAcceleratorVersion;
import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:test/test.dart';

Map<String, dynamic> _resetMsg({
  int id = 4,
  List<String> dictAdd = const <String>[],
  List<int> updatedSources = const <int>[],
  List<int> deletedSources = const <int>[],
  List<int> updatedCache = const <int>[],
  List<int> deletedCache = const <int>[],
  bool incremental = false,
  Object? overlayBlob,
  bool includeOverlayBlob = true,
  Map<String, dynamic> extra = const {},
}) => <String, dynamic>{
  'v': 1,
  'type': 'reset_resolver',
  'id': id,
  'asset_dict_add': dictAdd,
  'updated_sources': updatedSources,
  'deleted_sources': deletedSources,
  'updated_cache': updatedCache,
  'deleted_cache': deletedCache,
  'incremental': incremental,
  if (includeOverlayBlob) 'overlay_blob': overlayBlob,
  ...extra,
};

Map<String, dynamic> _initMsg({
  int id = 1,
  String package = 'app',
  int phaseCount = 1,
  Map<String, List<String>> inputRestrictions = const <String, List<String>>{},
}) => <String, dynamic>{
  'v': 1,
  'type': 'initialize',
  'id': id,
  'package': package,
  'root': Directory.current.absolute.path,
  'resolver_mode': 'dart_local',
  'phase_count': phaseCount,
  'input_restrictions': inputRestrictions,
  'accelerator_version': buildRunnerAcceleratorVersion,
};

Map<String, dynamic> _batchMsg({
  int id = 20,
  List<String> dictAdd = const <String>[],
  List<int> blocked = const <int>[],
  bool? reuse = false,
  List<dynamic> requests = const <dynamic>[],
  Map<String, dynamic> extra = const {},
}) => <String, dynamic>{
  'v': 1,
  'type': 'build_batch',
  'id': id,
  'asset_dict_add': dictAdd,
  'blocked_assets': blocked,
  if (reuse != null) 'blocked_assets_reuse': reuse,
  'requests': requests,
  ...extra,
};

Map<String, dynamic> _batchItem({
  required int id,
  required int input,
  String? builder,
  String? instanceKey,
  bool? isRoot,
  int? phase,
  String? kind,
  List<int> allowedOutputs = const <int>[],
  Map<String, dynamic> extra = const {},
}) => <String, dynamic>{
  'id': id,
  if (builder != null) 'builder': builder,
  'input': input,
  if (kind != null) 'kind': kind,
  if (phase != null) 'phase': phase,
  if (instanceKey != null) 'instance_key': instanceKey,
  if (isRoot != null) 'is_root': isRoot,
  'options': <String, dynamic>{},
  'allowed_outputs': allowedOutputs,
  'triggers': <dynamic>[],
  ...extra,
};

Map<String, dynamic> _buildMsg({
  int id = 1,
  String builder = 'app|copy',
  String input = 'app|lib/a.dart',
  int phase = 0,
  String kind = 'normal',
  String instanceKey = 'copy',
  bool isRoot = false,
  Map<String, dynamic> options = const <String, dynamic>{},
  List<dynamic> allowedOutputs = const <String>[],
  List<dynamic> blockedAssets = const <String>[],
  List<dynamic> triggers = const <dynamic>[],
  Map<String, dynamic> extra = const {},
}) => <String, dynamic>{
  'v': 1,
  'type': 'build',
  'id': id,
  'builder': builder,
  'input': input,
  'phase': phase,
  'kind': kind,
  'instance_key': instanceKey,
  'is_root': isRoot,
  'options': options,
  'allowed_outputs': allowedOutputs,
  'blocked_assets': blockedAssets,
  'triggers': triggers,
  ...extra,
};

void main() {
  group('WorkerMessage.decode', () {
    test('decodes cache deltas on clean resolver resets', () {
      final dictionary = <String>[];
      final message = WorkerMessage.decode(
        _resetMsg(
          id: 4,
          dictAdd: const [
            'app|lib/generated.dart',
            'app|lib/old.dart',
            'app|lib/generated.json',
            'app|lib/old.json',
          ],
          updatedSources: const [0],
          deletedSources: const [1],
          updatedCache: const [2],
          deletedCache: const [3],
        ),
        assetDictionary: dictionary,
      );

      expect(message, isA<WorkerResetResolverMessage>());
      final reset = message as WorkerResetResolverMessage;
      expect(reset.id, 4);
      expect(reset.updatedSources, ['app|lib/generated.dart']);
      expect(reset.deletedSources, ['app|lib/old.dart']);
      expect(reset.updatedCache, ['app|lib/generated.json']);
      expect(reset.deletedCache, ['app|lib/old.json']);
      expect(reset.incremental, isFalse);
      expect(reset.overlayBlob, isNull);
    });

    test('decodes API fingerprint queries', () {
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'api_fingerprint_query',
        'id': 7,
        'entries': <dynamic>[
          <String, dynamic>{'asset': 'app|lib/a.dart', 'digest': 'aaa'},
          <String, dynamic>{'asset': 'app|lib/b.dart', 'digest': 'bbb'},
        ],
      });

      expect(message, isA<WorkerApiFingerprintQueryMessage>());
      final query = message as WorkerApiFingerprintQueryMessage;
      expect(query.id, 7);
      expect(query.entries, hasLength(2));
      expect(query.entries.first.asset, 'app|lib/a.dart');
      expect(query.entries.first.digest, 'aaa');
      expect(query.entries.last.asset, 'app|lib/b.dart');
    });

    test('rejects API fingerprint queries with malformed entries', () {
      for (final entries in <Object>[
        <dynamic>[
          <String, dynamic>{'asset': 'app|lib/a.dart'},
        ],
        'app|lib/a.dart',
      ]) {
        expect(
          () => WorkerMessage.decode(<String, dynamic>{
            'v': 1,
            'type': 'api_fingerprint_query',
            'id': 8,
            'entries': entries,
          }),
          throwsFormatException,
        );
      }
    });

    test('rejects resolver resets with omitted deltas or dictionary', () {
      expect(
        () => WorkerMessage.decode(<String, dynamic>{
          'v': 1,
          'type': 'reset_resolver',
          'id': 5,
          'asset_dict_add': <String>[],
          'incremental': false,
        }, assetDictionary: <String>[]),
        throwsA(isA<FormatException>()),
      );
      expect(
        () => WorkerMessage.decode(<String, dynamic>{
          'v': 1,
          'type': 'reset_resolver',
          'id': 5,
          'updated_sources': <String>[],
          'deleted_sources': <String>[],
          'updated_cache': <String>[],
          'deleted_cache': <String>[],
          'incremental': false,
          'overlay_blob': null,
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
    });

    test('requires the resolver reset mode', () {
      final msg = _resetMsg(id: 6, includeOverlayBlob: false)
        ..remove('incremental');
      expect(
        () => WorkerMessage.decode(msg, assetDictionary: <String>[]),
        throwsA(isA<FormatException>()),
      );
    });

    test(
      'requires explicit overlay transport and preserves its descriptor',
      () {
        final message = _resetMsg(
          id: 8,
          dictAdd: const ['app|lib/a.dart'],
          updatedSources: const [0],
          incremental: true,
          includeOverlayBlob: false,
        );
        expect(
          () => WorkerMessage.decode(message, assetDictionary: <String>[]),
          throwsFormatException,
        );
        final blob = {
          'path': '/tmp/reset.blob',
          'length': 2,
          'index': {
            '0': {'offset': 0, 'length': 2},
          },
        };
        final reset =
            WorkerMessage.decode({
                  ...message,
                  'overlay_blob': blob,
                }, assetDictionary: <String>[])
                as WorkerResetResolverMessage;
        expect(reset.overlayBlob, {
          'path': '/tmp/reset.blob',
          'length': 2,
          'index': {
            'app|lib/a.dart': {'offset': 0, 'length': 2},
          },
        });
      },
    );

    test('rejects non-object overlay transport and non-string keys', () {
      final message = _resetMsg(
        id: 9,
        incremental: true,
        includeOverlayBlob: false,
      );
      for (final value in [
        1,
        'blob',
        <Object?>[],
        <Object?, Object?>{1: 'invalid key'},
      ]) {
        expect(
          () => WorkerMessage.decode({
            ...message,
            'overlay_blob': value,
          }, assetDictionary: <String>[]),
          throwsFormatException,
        );
      }
    });

    test('decodes initialize messages into typed values', () {
      final message = WorkerMessage.decode(
        _initMsg(
          id: 7,
          phaseCount: 3,
          inputRestrictions: const {
            'dep': ['lib/**'],
          },
        ),
      );

      expect(message, isA<WorkerInitializeMessage>());
      final initialize = message as WorkerInitializeMessage;
      expect(initialize.id, 7);
      expect(initialize.package, 'app');
      expect(initialize.phaseCount, 3);
      expect(initialize.inputRestrictions, {
        'dep': ['lib/**'],
      });
      expect(initialize.retainedOutputGuard, isFalse);
    });

    test('decodes set_package messages and validates id and package', () {
      final base = <String, dynamic>{
        'v': 1,
        'type': 'set_package',
        'id': 9,
        'package': 'other_app',
        'preserve_state': false,
      };
      final message = WorkerMessage.decode(base);
      expect(message, isA<WorkerSetPackageMessage>());
      final setPackage = message as WorkerSetPackageMessage;
      expect(setPackage.id, 9);
      expect(setPackage.package, 'other_app');
      expect(setPackage.assetDigestUpdates, isEmpty);
      expect(setPackage.preserveState, isFalse);

      final withDigests =
          WorkerMessage.decode({
                ...base,
                'id': 10,
                'preserve_state': true,
                'asset_digests': <String, dynamic>{
                  'app|lib/a.dart': 'aaaa',
                  'app|lib/b.dart': null,
                },
              })
              as WorkerSetPackageMessage;
      expect(withDigests.preserveState, isTrue);
      expect(withDigests.assetDigestUpdates, {
        'app|lib/a.dart': 'aaaa',
        'app|lib/b.dart': null,
      });

      for (final invalid in <Map<String, dynamic>>[
        Map<String, dynamic>.of(base)..remove('package'),
        {...base, 'package': ''},
        {...base, 'package': 42},
        Map<String, dynamic>.of(base)..remove('id'),
        {...base, 'id': '9'},
        Map<String, dynamic>.of(base)..remove('preserve_state'),
        {
          ...base,
          'asset_digests': <String, dynamic>{'app|lib/a.dart': 42},
        },
      ]) {
        expect(() => WorkerMessage.decode(invalid), throwsFormatException);
      }
    });

    test('set_package preserve_state is required and strictly boolean', () {
      final valid = <String, dynamic>{
        'v': 1,
        'type': 'set_package',
        'id': 11,
        'package': 'other_app',
      };
      expect(() => WorkerMessage.decode(valid), throwsFormatException);
      for (final enabled in [false, true]) {
        final decoded =
            WorkerMessage.decode({...valid, 'preserve_state': enabled})
                as WorkerSetPackageMessage;
        expect(decoded.preserveState, enabled);
      }
      for (final invalid in [
        null,
        1,
        'true',
        <dynamic>[],
        <String, dynamic>{},
      ]) {
        expect(
          () => WorkerMessage.decode({...valid, 'preserve_state': invalid}),
          throwsFormatException,
        );
      }
    });

    test('decodes build messages and normalizes optional fields once', () {
      const traceparent =
          '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01';
      final message = WorkerMessage.decode(
        _buildMsg(
          id: 12,
          input: 'app|lib/input.dart',
          phase: 2,
          instanceKey: 'copy#root',
          allowedOutputs: const ['app|lib/output.dart'],
          blockedAssets: const ['app|lib/blocked.dart'],
          options: const {'run_only_if_triggered': true},
          triggers: const [
            {'kind': 'import', 'value': 'package:shared/shared.dart'},
          ],
          extra: const {'otel_report_id': 1, 'traceparent': traceparent},
        ),
      );

      expect(message, isA<WorkerBuildMessage>());
      final request = (message as WorkerBuildMessage).request;
      expect(request.id, 12);
      expect(request.otelReportId, 1);
      expect(request.traceparent, traceparent);
      expect(request.builder, 'app|copy');
      expect(request.input, 'app|lib/input.dart');
      expect(request.kind, 'normal');
      expect(request.isPostProcess, isFalse);
      expect(request.allowedOutputs, ['app|lib/output.dart']);
      expect(request.blockedAssets, ['app|lib/blocked.dart']);
      expect(request.options, {'run_only_if_triggered': true});
      expect(request.phase, 2);
      expect(request.instanceKey, 'copy#root');
      expect(request.isRoot, isFalse);
      expect(request.triggers.single.kind, 'import');
      expect(request.triggers.single.value, 'package:shared/shared.dart');
    });

    test('decodes build batches into typed child requests', () {
      const traceparent =
          '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01';
      final message = WorkerMessage.decode(
        _batchMsg(
          dictAdd: const [
            'app|lib/blocked.dart',
            'app|lib/one.dart',
            'app|lib/two.dart',
          ],
          blocked: const [0],
          requests: [
            _batchItem(
              id: 21,
              input: 1,
              builder: 'app|one',
              kind: 'normal',
              phase: 0,
              instanceKey: 'one',
              isRoot: true,
              extra: const {'otel_report_id': 1, 'traceparent': traceparent},
            ),
            _batchItem(
              id: 22,
              input: 2,
              builder: 'app|two',
              kind: 'normal',
              phase: 0,
              instanceKey: 'two',
              isRoot: false,
              extra: const {'otel_report_id': 2, 'traceparent': traceparent},
            ),
          ],
        ),
        assetDictionary: <String>[],
      );

      expect(message, isA<WorkerBuildBatchMessage>());
      final batch = message as WorkerBuildBatchMessage;
      expect(batch.id, 20);
      expect(batch.blockedAssets, ['app|lib/blocked.dart']);
      expect(batch.requests, hasLength(2));
      expect(batch.requests[0].id, 21);
      expect(batch.requests[0].traceparent, traceparent);
      expect(batch.requests[1].traceparent, batch.requests[0].traceparent);
      expect(batch.requests[0].otelReportId, 1);
      expect(batch.requests[1].otelReportId, 2);
      expect(batch.requests[0].isRoot, isTrue);
      expect(batch.requests[0].blockedAssets, ['app|lib/blocked.dart']);
      expect(batch.requests[0].blockedAssets, same(batch.blockedAssets));
      expect(batch.requests[1].id, 22);
      expect(batch.requests[1].isPostProcess, isFalse);
      expect(batch.requests[1].blockedAssets, same(batch.blockedAssets));
    });

    test('decodes build batches with shared fields merged per request', () {
      final message = WorkerMessage.decode(
        _batchMsg(
          dictAdd: const [
            'app|lib/blocked.dart',
            'app|lib/one.dart',
            'app|lib/two.dart',
          ],
          blocked: const [0],
          extra: const {
            'shared': <String, dynamic>{
              'builder': 'app|one',
              'phase': 0,
              'kind': 'normal',
              'part_phase_index': null,
              'instance_key': 'one',
              'is_root': true,
            },
          },
          requests: [
            _batchItem(id: 21, input: 1),
            _batchItem(id: 22, input: 2, isRoot: false),
          ],
        ),
        assetDictionary: <String>[],
      );

      expect(message, isA<WorkerBuildBatchMessage>());
      final batch = message as WorkerBuildBatchMessage;
      expect(batch.requests, hasLength(2));
      expect(batch.requests[0].builder, 'app|one');
      expect(batch.requests[0].phase, 0);
      expect(batch.requests[0].instanceKey, 'one');
      expect(batch.requests[0].isRoot, isTrue);
      expect(batch.requests[0].input, 'app|lib/one.dart');
      expect(batch.requests[0].blockedAssets, ['app|lib/blocked.dart']);
      // A field present on the request itself wins over the shared value.
      expect(batch.requests[1].isRoot, isFalse);
      expect(batch.requests[1].builder, 'app|one');
    });

    test('decodes interned batches by resolving dictionary indexes', () {
      final dictionary = <String>[];
      final message =
          WorkerMessage.decode(
                _batchMsg(
                  id: 30,
                  dictAdd: const [
                    'app|lib/blocked.dart',
                    'app|lib/one.dart',
                    'app|lib/one.g.dart',
                  ],
                  blocked: const [0],
                  requests: [
                    _batchItem(
                      id: 31,
                      input: 1,
                      builder: 'app|one',
                      kind: 'normal',
                      phase: 0,
                      instanceKey: 'one',
                      isRoot: true,
                      allowedOutputs: const [2],
                      extra: const {'part_phase_index': null},
                    ),
                  ],
                ),
                assetDictionary: dictionary,
              )
              as WorkerBuildBatchMessage;
      expect(dictionary, [
        'app|lib/blocked.dart',
        'app|lib/one.dart',
        'app|lib/one.g.dart',
      ]);
      expect(message.blockedAssets, ['app|lib/blocked.dart']);
      expect(message.requests.single.input, 'app|lib/one.dart');
      expect(message.requests.single.allowedOutputs, ['app|lib/one.g.dart']);

      // A later message with an empty addition list reuses the indexes.
      final second =
          WorkerMessage.decode(
                _batchMsg(id: 32, blocked: const [0]),
                assetDictionary: dictionary,
              )
              as WorkerBuildBatchMessage;
      expect(second.blockedAssets, ['app|lib/blocked.dart']);
      expect(dictionary, hasLength(3));
    });

    test(
      'decodes asset digests in interned batches and rejects malformed keys',
      () {
        final dictionary = <String>['app|lib/one.dart', 'app|lib/two.dart'];
        final interned =
            WorkerMessage.decode(
                  _batchMsg(
                    id: 35,
                    extra: const {
                      'asset_digests': <String, dynamic>{
                        '0': 'bbbb',
                        '1': null,
                      },
                    },
                  ),
                  assetDictionary: dictionary,
                )
                as WorkerBuildBatchMessage;
        expect(interned.assetDigestUpdates, {
          'app|lib/one.dart': 'bbbb',
          'app|lib/two.dart': null,
        });

        for (final badDigests in <Map<String, dynamic>>[
          {'0': 42},
          {'9': 'cccc'},
        ]) {
          expect(
            () => WorkerMessage.decode(
              _batchMsg(id: 36, extra: {'asset_digests': badDigests}),
              assetDictionary: dictionary,
            ),
            throwsFormatException,
          );
        }
      },
    );

    test('rejects interned messages with invalid references', () {
      final batch = _batchMsg(
        id: 33,
        dictAdd: const ['app|lib/one.dart'],
        blocked: const [1],
      );
      // Index 1 is out of range for a one-entry dictionary.
      expect(
        () => WorkerMessage.decode(batch, assetDictionary: <String>[]),
        throwsFormatException,
      );
      // asset_dict_add without a dictionary is an error.
      expect(() => WorkerMessage.decode(batch), throwsFormatException);
      // Omitting asset_dict_add on build_batch is an error.
      expect(
        () => WorkerMessage.decode(
          Map<String, dynamic>.of(batch)..remove('asset_dict_add'),
          assetDictionary: <String>[],
        ),
        throwsFormatException,
      );
      // A string where an index is required is an error.
      expect(
        () => WorkerMessage.decode({
          ...batch,
          'blocked_assets': ['app|lib/one.dart'],
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
    });

    test('decodes interned resolver resets and overlay indexes', () {
      final dictionary = <String>[];
      final reset =
          WorkerMessage.decode(
                _resetMsg(
                  id: 34,
                  dictAdd: const ['app|lib/a.dart', 'app|lib/b.dart'],
                  updatedSources: const [0],
                  updatedCache: const [1],
                  overlayBlob: const {
                    'path': '/tmp/reset.blob',
                    'length': 2,
                    'index': {
                      '1': {'offset': 0, 'length': 2},
                    },
                  },
                ),
                assetDictionary: dictionary,
              )
              as WorkerResetResolverMessage;
      expect(reset.updatedSources, ['app|lib/a.dart']);
      expect(reset.updatedCache, ['app|lib/b.dart']);
      expect(reset.overlayBlob?['index'], {
        'app|lib/b.dart': {'offset': 0, 'length': 2},
      });
      expect(reset.workspaceDelta, isNull);
    });

    test(
      'rejects interned overlay blob index keys that resolve to duplicates',
      () {
        for (final (dictAdd, index) in [
          (
            const ['app|lib/a.dart'],
            const {
              '0': {'offset': 0, 'length': 2},
              '00': {'offset': 2, 'length': 2},
            },
          ),
          (
            const ['app|lib/a.dart', 'app|lib/a.dart'],
            const {
              '0': {'offset': 0, 'length': 2},
              '1': {'offset': 2, 'length': 2},
            },
          ),
        ]) {
          expect(
            () => WorkerMessage.decode(
              _resetMsg(
                id: 35,
                dictAdd: dictAdd,
                updatedSources: const [0],
                overlayBlob: {
                  'path': '/tmp/reset.blob',
                  'length': 4,
                  'index': index,
                },
              ),
              assetDictionary: <String>[],
            ),
            throwsFormatException,
          );
        }
      },
    );

    test('decodes workspace delta resolver resets in interned form', () {
      final dictionary = <String>[];
      final interned =
          WorkerMessage.decode(
                _resetMsg(
                  id: 36,
                  dictAdd: const [
                    'app|lib/put.dart',
                    'app|lib/del.dart',
                    'app|lib/del.json',
                    'app|lib/rel_s.dart',
                    'app|lib/rel_c.json',
                  ],
                  updatedSources: const [0],
                  deletedSources: const [1],
                  deletedCache: const [2],
                  incremental: true,
                  overlayBlob: const {
                    'path': '/tmp/delta.blob',
                    'length': 3,
                    'index': {
                      '0': {'offset': 0, 'length': 3},
                    },
                  },
                  extra: const {
                    'epoch': 2,
                    'base': 1,
                    'target': 4,
                    'released_sources': [3],
                    'released_cache': [4],
                  },
                ),
                assetDictionary: dictionary,
              )
              as WorkerResetResolverMessage;
      final delta = interned.workspaceDelta!;
      expect(delta.epoch, 2);
      expect(delta.base, 1);
      expect(delta.target, 4);
      expect(delta.updatedSources, ['app|lib/put.dart']);
      expect(delta.deletedSources, ['app|lib/del.dart']);
      expect(delta.deletedCache, ['app|lib/del.json']);
      expect(delta.releasedSources, ['app|lib/rel_s.dart']);
      expect(delta.releasedCache, ['app|lib/rel_c.json']);
      expect(interned.overlayBlob, {
        'path': '/tmp/delta.blob',
        'length': 3,
        'index': {
          'app|lib/put.dart': {'offset': 0, 'length': 3},
        },
      });
    });

    test('rejects malformed workspace delta resolver resets', () {
      final valid = _resetMsg(
        id: 37,
        incremental: true,
        overlayBlob: const {
          'path': null,
          'length': 0,
          'index': <String, Object?>{},
        },
        extra: const {
          'epoch': 1,
          'base': 0,
          'target': 1,
          'released_sources': <int>[],
          'released_cache': <int>[],
        },
      );
      expect(
        () => WorkerMessage.decode({
          ...valid,
          'overlay_blob': null,
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
      for (final omitted in [
        'epoch',
        'base',
        'target',
        'released_sources',
        'released_cache',
      ]) {
        final partial = Map<String, dynamic>.of(valid)..remove(omitted);
        expect(
          () => WorkerMessage.decode(partial, assetDictionary: <String>[]),
          throwsFormatException,
        );
      }
      for (final bad in [
        {'epoch': 0},
        {'base': -1},
        {'target': -1},
      ]) {
        expect(
          () => WorkerMessage.decode({
            ...valid,
            ...bad,
          }, assetDictionary: <String>[]),
          throwsFormatException,
        );
      }
    });

    test('batch reuse preserves the prior list without global state', () {
      final full = _batchMsg(
        dictAdd: const ['app|lib/hidden.dart'],
        blocked: const [0],
      );
      final first =
          WorkerMessage.decode(full, assetDictionary: <String>[])
              as WorkerBuildBatchMessage;
      final reuse = _batchMsg(reuse: true);
      final second =
          WorkerMessage.decode(
                reuse,
                previousBatchBlockedAssets: first.blockedAssets,
                assetDictionary: <String>[],
              )
              as WorkerBuildBatchMessage;
      expect(second.blockedAssets, same(first.blockedAssets));
      expect(
        () => WorkerMessage.decode(reuse, assetDictionary: <String>[]),
        throwsFormatException,
      );
      expect(
        () => first.blockedAssets.add('app|lib/other.dart'),
        throwsUnsupportedError,
      );
      final empty =
          WorkerMessage.decode(_batchMsg(), assetDictionary: <String>[])
              as WorkerBuildBatchMessage;
      final reusedEmpty =
          WorkerMessage.decode(
                reuse,
                previousBatchBlockedAssets: empty.blockedAssets,
                assetDictionary: <String>[],
              )
              as WorkerBuildBatchMessage;
      expect(reusedEmpty.blockedAssets, isEmpty);
      expect(reusedEmpty.blockedAssets, same(empty.blockedAssets));
      final changed =
          WorkerMessage.decode(
                _batchMsg(
                  dictAdd: const ['app|lib/new-phase.dart'],
                  blocked: const [0],
                ),
                previousBatchBlockedAssets: first.blockedAssets,
                assetDictionary: <String>[],
              )
              as WorkerBuildBatchMessage;
      expect(changed.blockedAssets, ['app|lib/new-phase.dart']);
      final reusedChanged =
          WorkerMessage.decode(
                reuse,
                previousBatchBlockedAssets: changed.blockedAssets,
                assetDictionary: <String>[],
              )
              as WorkerBuildBatchMessage;
      expect(reusedChanged.blockedAssets, same(changed.blockedAssets));
      expect(first.blockedAssets, ['app|lib/hidden.dart']);
    });

    test(
      'batch reuse rejects missing/malformed flags and conflicting lists',
      () {
        final full = _batchMsg(reuse: null);
        expect(
          () => WorkerMessage.decode(
            full,
            previousBatchBlockedAssets: const [],
            assetDictionary: <String>[],
          ),
          throwsFormatException,
        );
        for (final flag in [null, 'true', 1, <dynamic>[]]) {
          expect(
            () => WorkerMessage.decode(
              {...full, 'blocked_assets_reuse': flag},
              previousBatchBlockedAssets: const [],
              assetDictionary: <String>[],
            ),
            throwsFormatException,
          );
        }
        expect(
          () => WorkerMessage.decode(
            _batchMsg(
              dictAdd: const ['app|lib/conflict.dart'],
              blocked: const [0],
              reuse: true,
            ),
            previousBatchBlockedAssets: const [],
            assetDictionary: <String>[],
          ),
          throwsFormatException,
        );
      },
    );

    test('retains unsupported messages for the worker error response', () {
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'future_message',
        'id': 30,
      });

      expect(message, isA<UnsupportedWorkerMessage>());
      final unsupported = message as UnsupportedWorkerMessage;
      expect(unsupported.id, 30);
      expect(unsupported.type, 'future_message');
    });
  });

  test('requires matching initialize version and valid phase count', () {
    final valid = _initMsg();
    for (final field in [
      'v',
      'phase_count',
      'accelerator_version',
      'root',
      'resolver_mode',
      'input_restrictions',
    ]) {
      final missing = {...valid}..remove(field);
      expect(() => WorkerMessage.decode(missing), throwsFormatException);
    }
    for (final change in [
      {'v': 2},
      {'v': 1.0},
      {'accelerator_version': '0.0.0'},
      {'phase_count': 0},
      {'phase_count': 1.5},
      {'input_restrictions': []},
      {
        'input_restrictions': {'dep': 'lib/**'},
      },
    ]) {
      expect(
        () => WorkerMessage.decode({...valid, ...change}),
        throwsFormatException,
      );
    }
  });

  test('retained output guard is optional but strictly boolean', () {
    final valid = _initMsg();
    for (final enabled in [false, true]) {
      final request =
          WorkerMessage.decode({...valid, 'retained_output_guard': enabled})
              as WorkerInitializeMessage;
      expect(request.retainedOutputGuard, enabled);
    }
    for (final invalid in [null, 1, 'true']) {
      expect(
        () =>
            WorkerMessage.decode({...valid, 'retained_output_guard': invalid}),
        throwsFormatException,
      );
    }
  });

  test('build requires current fields instead of legacy defaults', () {
    final valid = _buildMsg();
    expect(WorkerMessage.decode(valid), isA<WorkerBuildMessage>());
    for (final field in [
      'phase',
      'kind',
      'instance_key',
      'is_root',
      'options',
      'allowed_outputs',
      'blocked_assets',
      'triggers',
    ]) {
      final missing = {...valid}..remove(field);
      expect(
        () => WorkerMessage.decode(missing),
        throwsFormatException,
        reason: field,
      );
    }
    for (final change in [
      {'is_root': 'true'},
      {'phase': 0.5},
      {'phase': -1},
      {'instance_key': ''},
      {'kind': 'unknown'},
    ]) {
      expect(
        () => WorkerMessage.decode({...valid, ...change}),
        throwsFormatException,
      );
    }
  });

  group('WorkerBuildRequest.fromJson', () {
    test('rejects malformed fields at the protocol boundary', () {
      for (final extra in <Map<String, dynamic>>[
        {
          'allowed_outputs': <dynamic>['app|lib/output.dart', 42],
        },
        {
          'options': <dynamic, dynamic>{1: 'not a string key'},
        },
        {
          'triggers': <dynamic>[
            <String, dynamic>{'kind': 'import'},
          ],
        },
      ]) {
        expect(
          () => WorkerBuildRequest.fromJson(<String, dynamic>{
            'id': 1,
            'builder': 'app|copy',
            'input': 'app|lib/input.dart',
            ...extra,
          }, blockedAssets: const <String>[]),
          throwsA(isA<FormatException>()),
        );
      }
    });

    test('decodes api_cutoff, defaulting to false when absent', () {
      Map<String, dynamic> requestJson({bool? apiCutoff}) => <String, dynamic>{
        'id': 1,
        'builder': 'app:copy',
        'input': 'app|lib/input.dart',
        'kind': 'normal',
        'allowed_outputs': <String>['app|lib/output.dart'],
        'options': <String, dynamic>{},
        'phase': 0,
        'instance_key': 'app:default',
        'is_root': true,
        'triggers': <dynamic>[],
        if (apiCutoff != null) 'api_cutoff': apiCutoff,
      };
      expect(
        WorkerBuildRequest.fromJson(
          requestJson(),
          blockedAssets: const <String>[],
        ).apiCutoff,
        isFalse,
      );
      expect(
        WorkerBuildRequest.fromJson(
          requestJson(apiCutoff: true),
          blockedAssets: const <String>[],
        ).apiCutoff,
        isTrue,
      );
      expect(
        () => WorkerBuildRequest.fromJson(
          requestJson()..['api_cutoff'] = 'true',
          blockedAssets: const <String>[],
        ),
        throwsA(isA<FormatException>()),
      );
    });

    test('requires blocked_assets for direct build messages', () {
      expect(
        () => WorkerMessage.decode(<String, dynamic>{
          'v': 1,
          'type': 'build',
          'id': 1,
          'builder': 'app|copy',
          'input': 'app|lib/input.dart',
        }),
        throwsA(isA<FormatException>()),
      );
    });
  });
}
