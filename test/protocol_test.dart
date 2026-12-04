import 'package:build_runner_accelerator/src/protocol.dart';
import 'package:test/test.dart';
import 'dart:io';
import 'package:build_runner_accelerator/src/frontend_binary_resolver.dart'
    show buildRunnerAcceleratorVersion;

void main() {
  group('WorkerMessage.decode', () {
    test('decodes cache deltas on clean resolver resets', () {
      final dictionary = <String>[];
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'reset_resolver',
        'id': 4,
        'asset_dict_add': [
          'app|lib/generated.dart',
          'app|lib/old.dart',
          'app|lib/generated.json',
          'app|lib/old.json',
        ],
        'updated_sources': <int>[0],
        'deleted_sources': <int>[1],
        'updated_cache': <int>[2],
        'deleted_cache': <int>[3],
        'incremental': false,
        'overlay_blob': null,
      }, assetDictionary: dictionary);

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
      expect(
        () => WorkerMessage.decode(<String, dynamic>{
          'v': 1,
          'type': 'api_fingerprint_query',
          'id': 8,
          'entries': <dynamic>[
            <String, dynamic>{'asset': 'app|lib/a.dart'},
          ],
        }),
        throwsFormatException,
      );
      expect(
        () => WorkerMessage.decode(<String, dynamic>{
          'v': 1,
          'type': 'api_fingerprint_query',
          'id': 8,
          'entries': 'app|lib/a.dart',
        }),
        throwsFormatException,
      );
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
      expect(
        () => WorkerMessage.decode(<String, dynamic>{
          'v': 1,
          'type': 'reset_resolver',
          'id': 6,
          'asset_dict_add': <String>[],
          'updated_sources': <int>[],
          'deleted_sources': <int>[],
          'updated_cache': <int>[],
          'deleted_cache': <int>[],
        }, assetDictionary: <String>[]),
        throwsA(isA<FormatException>()),
      );
    });

    test(
      'requires explicit overlay transport and preserves its descriptor',
      () {
        final message = <String, dynamic>{
          'v': 1,
          'type': 'reset_resolver',
          'id': 8,
          'asset_dict_add': ['app|lib/a.dart'],
          'updated_sources': <int>[0],
          'deleted_sources': <int>[],
          'updated_cache': <int>[],
          'deleted_cache': <int>[],
          'incremental': true,
        };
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
      final message = <String, dynamic>{
        'v': 1,
        'type': 'reset_resolver',
        'id': 9,
        'asset_dict_add': <String>[],
        'updated_sources': <int>[],
        'deleted_sources': <int>[],
        'updated_cache': <int>[],
        'deleted_cache': <int>[],
        'incremental': true,
      };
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
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'initialize',
        'id': 7,
        'package': 'app',
        'root': Directory.current.absolute.path,
        'resolver_mode': 'dart_local',
        'phase_count': 3,
        'input_restrictions': {
          'dep': ['lib/**'],
        },
        'accelerator_version': buildRunnerAcceleratorVersion,
      });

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
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'set_package',
        'id': 9,
        'package': 'other_app',
        'preserve_state': false,
      });

      expect(message, isA<WorkerSetPackageMessage>());
      final setPackage = message as WorkerSetPackageMessage;
      expect(setPackage.id, 9);
      expect(setPackage.package, 'other_app');
      expect(setPackage.assetDigestUpdates, isEmpty);
      expect(setPackage.preserveState, isFalse);

      final withDigests =
          WorkerMessage.decode(<String, dynamic>{
                'v': 1,
                'type': 'set_package',
                'id': 10,
                'package': 'other_app',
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
        {'v': 1, 'type': 'set_package', 'id': 9, 'preserve_state': false},
        {
          'v': 1,
          'type': 'set_package',
          'id': 9,
          'package': '',
          'preserve_state': false,
        },
        {
          'v': 1,
          'type': 'set_package',
          'id': 9,
          'package': 42,
          'preserve_state': false,
        },
        {
          'v': 1,
          'type': 'set_package',
          'package': 'other_app',
          'preserve_state': false,
        },
        {
          'v': 1,
          'type': 'set_package',
          'id': '9',
          'package': 'other_app',
          'preserve_state': false,
        },
        {'v': 1, 'type': 'set_package', 'id': 9, 'package': 'other_app'},
        {
          'v': 1,
          'type': 'set_package',
          'id': 9,
          'package': 'other_app',
          'preserve_state': false,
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
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'build',
        'id': 12,
        'otel_report_id': 1,
        'traceparent':
            '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01',
        'builder': 'app|copy',
        'input': 'app|lib/input.dart',
        'kind': 'normal',
        'allowed_outputs': <dynamic>['app|lib/output.dart'],
        'blocked_assets': <dynamic>['app|lib/blocked.dart'],
        'options': <String, dynamic>{'run_only_if_triggered': true},
        'phase': 2,
        'instance_key': 'copy#root',
        'is_root': false,
        'triggers': <dynamic>[
          <String, dynamic>{
            'kind': 'import',
            'value': 'package:shared/shared.dart',
          },
        ],
      });

      expect(message, isA<WorkerBuildMessage>());
      final request = (message as WorkerBuildMessage).request;
      expect(request.id, 12);
      expect(request.otelReportId, 1);
      expect(
        request.traceparent,
        '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01',
      );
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
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'build_batch',
        'id': 20,
        'asset_dict_add': [
          'app|lib/blocked.dart',
          'app|lib/one.dart',
          'app|lib/two.dart',
        ],
        'blocked_assets': <int>[0],
        'blocked_assets_reuse': false,
        'requests': <dynamic>[
          <String, dynamic>{
            'id': 21,
            'otel_report_id': 1,
            'traceparent':
                '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01',
            'builder': 'app|one',
            'input': 1,
            'kind': 'normal',
            'phase': 0,
            'instance_key': 'one',
            'is_root': true,
            'options': <String, dynamic>{},
            'allowed_outputs': <int>[],
            'triggers': <dynamic>[],
          },
          <String, dynamic>{
            'id': 22,
            'otel_report_id': 2,
            'traceparent':
                '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01',
            'builder': 'app|two',
            'input': 2,
            'kind': 'normal',
            'phase': 0,
            'instance_key': 'two',
            'is_root': false,
            'options': <String, dynamic>{},
            'allowed_outputs': <int>[],
            'triggers': <dynamic>[],
          },
        ],
      }, assetDictionary: <String>[]);

      expect(message, isA<WorkerBuildBatchMessage>());
      final batch = message as WorkerBuildBatchMessage;
      expect(batch.id, 20);
      expect(batch.blockedAssets, ['app|lib/blocked.dart']);
      expect(batch.requests, hasLength(2));
      expect(batch.requests[0].id, 21);
      expect(
        batch.requests[0].traceparent,
        '00-0123456789abcdef0123456789abcdef-0123456789abcdef-01',
      );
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
      final message = WorkerMessage.decode(<String, dynamic>{
        'v': 1,
        'type': 'build_batch',
        'id': 20,
        'asset_dict_add': [
          'app|lib/blocked.dart',
          'app|lib/one.dart',
          'app|lib/two.dart',
        ],
        'blocked_assets': <int>[0],
        'blocked_assets_reuse': false,
        'shared': <String, dynamic>{
          'builder': 'app|one',
          'phase': 0,
          'kind': 'normal',
          'part_phase_index': null,
          'instance_key': 'one',
          'is_root': true,
        },
        'requests': <dynamic>[
          <String, dynamic>{
            'id': 21,
            'input': 1,
            'options': <String, dynamic>{},
            'allowed_outputs': <int>[],
            'triggers': <dynamic>[],
          },
          <String, dynamic>{
            'id': 22,
            'input': 2,
            'is_root': false,
            'options': <String, dynamic>{},
            'allowed_outputs': <int>[],
            'triggers': <dynamic>[],
          },
        ],
      }, assetDictionary: <String>[]);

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
          WorkerMessage.decode(<String, dynamic>{
                'v': 1,
                'type': 'build_batch',
                'id': 30,
                'asset_dict_add': [
                  'app|lib/blocked.dart',
                  'app|lib/one.dart',
                  'app|lib/one.g.dart',
                ],
                'blocked_assets': [0],
                'blocked_assets_reuse': false,
                'requests': <dynamic>[
                  <String, dynamic>{
                    'id': 31,
                    'builder': 'app|one',
                    'input': 1,
                    'kind': 'normal',
                    'allowed_outputs': [2],
                    'options': <String, dynamic>{},
                    'phase': 0,
                    'part_phase_index': null,
                    'instance_key': 'one',
                    'is_root': true,
                    'triggers': <dynamic>[],
                  },
                ],
              }, assetDictionary: dictionary)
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
          WorkerMessage.decode(<String, dynamic>{
                'v': 1,
                'type': 'build_batch',
                'id': 32,
                'asset_dict_add': <String>[],
                'blocked_assets': [0],
                'blocked_assets_reuse': false,
                'requests': <dynamic>[],
              }, assetDictionary: dictionary)
              as WorkerBuildBatchMessage;
      expect(second.blockedAssets, ['app|lib/blocked.dart']);
      expect(dictionary, hasLength(3));
    });

    test(
      'decodes asset digests in interned batches and rejects malformed keys',
      () {
        final dictionary = <String>['app|lib/one.dart', 'app|lib/two.dart'];
        final interned =
            WorkerMessage.decode(<String, dynamic>{
                  'v': 1,
                  'type': 'build_batch',
                  'id': 35,
                  'asset_dict_add': <String>[],
                  'blocked_assets': <int>[],
                  'blocked_assets_reuse': false,
                  'requests': <dynamic>[],
                  'asset_digests': <String, dynamic>{'0': 'bbbb', '1': null},
                }, assetDictionary: dictionary)
                as WorkerBuildBatchMessage;
        expect(interned.assetDigestUpdates, {
          'app|lib/one.dart': 'bbbb',
          'app|lib/two.dart': null,
        });

        // A non-string digest value is a protocol error.
        expect(
          () => WorkerMessage.decode(<String, dynamic>{
            'v': 1,
            'type': 'build_batch',
            'id': 36,
            'asset_dict_add': <String>[],
            'blocked_assets': <int>[],
            'blocked_assets_reuse': false,
            'requests': <dynamic>[],
            'asset_digests': <String, dynamic>{'0': 42},
          }, assetDictionary: dictionary),
          throwsFormatException,
        );
        // An interned digest key outside the dictionary is a protocol error.
        expect(
          () => WorkerMessage.decode(<String, dynamic>{
            'v': 1,
            'type': 'build_batch',
            'id': 37,
            'asset_dict_add': <String>[],
            'blocked_assets': <int>[],
            'blocked_assets_reuse': false,
            'requests': <dynamic>[],
            'asset_digests': <String, dynamic>{'9': 'cccc'},
          }, assetDictionary: dictionary),
          throwsFormatException,
        );
      },
    );

    test('rejects interned messages with invalid references', () {
      final batch = <String, dynamic>{
        'v': 1,
        'type': 'build_batch',
        'id': 33,
        'asset_dict_add': ['app|lib/one.dart'],
        'blocked_assets': [1],
        'blocked_assets_reuse': false,
        'requests': <dynamic>[],
      };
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
      final stringRef = {
        ...batch,
        'blocked_assets': ['app|lib/one.dart'],
      };
      expect(
        () => WorkerMessage.decode(stringRef, assetDictionary: <String>[]),
        throwsFormatException,
      );
    });

    test('decodes interned resolver resets and overlay indexes', () {
      final dictionary = <String>[];
      final reset =
          WorkerMessage.decode(<String, dynamic>{
                'v': 1,
                'type': 'reset_resolver',
                'id': 34,
                'asset_dict_add': ['app|lib/a.dart', 'app|lib/b.dart'],
                'updated_sources': [0],
                'deleted_sources': <int>[],
                'updated_cache': [1],
                'deleted_cache': <int>[],
                'incremental': false,
                'overlay_blob': {
                  'path': '/tmp/reset.blob',
                  'length': 2,
                  'index': {
                    '1': {'offset': 0, 'length': 2},
                  },
                },
              }, assetDictionary: dictionary)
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
        expect(
          () => WorkerMessage.decode(<String, dynamic>{
            'v': 1,
            'type': 'reset_resolver',
            'id': 35,
            'asset_dict_add': ['app|lib/a.dart'],
            'updated_sources': [0],
            'deleted_sources': <int>[],
            'updated_cache': <int>[],
            'deleted_cache': <int>[],
            'incremental': false,
            'overlay_blob': {
              'path': '/tmp/reset.blob',
              'length': 4,
              'index': {
                '0': {'offset': 0, 'length': 2},
                '00': {'offset': 2, 'length': 2},
              },
            },
          }, assetDictionary: <String>[]),
          throwsFormatException,
        );
        expect(
          () => WorkerMessage.decode(<String, dynamic>{
            'v': 1,
            'type': 'reset_resolver',
            'id': 36,
            'asset_dict_add': ['app|lib/a.dart', 'app|lib/a.dart'],
            'updated_sources': [0],
            'deleted_sources': <int>[],
            'updated_cache': <int>[],
            'deleted_cache': <int>[],
            'incremental': false,
            'overlay_blob': {
              'path': '/tmp/reset.blob',
              'length': 4,
              'index': {
                '0': {'offset': 0, 'length': 2},
                '1': {'offset': 2, 'length': 2},
              },
            },
          }, assetDictionary: <String>[]),
          throwsFormatException,
        );
      },
    );

    test('decodes workspace delta resolver resets in interned form', () {
      final dictionary = <String>[];
      final interned =
          WorkerMessage.decode(<String, dynamic>{
                'v': 1,
                'type': 'reset_resolver',
                'id': 36,
                'epoch': 2,
                'base': 1,
                'target': 4,
                'asset_dict_add': [
                  'app|lib/put.dart',
                  'app|lib/del.dart',
                  'app|lib/del.json',
                  'app|lib/rel_s.dart',
                  'app|lib/rel_c.json',
                ],
                'updated_sources': [0],
                'deleted_sources': [1],
                'updated_cache': <int>[],
                'deleted_cache': [2],
                'released_sources': [3],
                'released_cache': [4],
                'incremental': true,
                'overlay_blob': {
                  'path': '/tmp/delta.blob',
                  'length': 3,
                  'index': {
                    '0': {'offset': 0, 'length': 3},
                  },
                },
              }, assetDictionary: dictionary)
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
      final valid = <String, dynamic>{
        'v': 1,
        'type': 'reset_resolver',
        'id': 37,
        'epoch': 1,
        'base': 0,
        'target': 1,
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
      };
      // Null overlay_blob is rejected on workspace delta resets.
      expect(
        () => WorkerMessage.decode({
          ...valid,
          'overlay_blob': null,
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
      // Partial delta fields are rejected.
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
      // Invalid epoch/base/target bounds are rejected.
      expect(
        () => WorkerMessage.decode({
          ...valid,
          'epoch': 0,
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
      expect(
        () => WorkerMessage.decode({
          ...valid,
          'base': -1,
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
      expect(
        () => WorkerMessage.decode({
          ...valid,
          'target': -1,
        }, assetDictionary: <String>[]),
        throwsFormatException,
      );
    });

    test('batch reuse preserves the prior list without global state', () {
      final full = <String, dynamic>{
        'v': 1,
        'type': 'build_batch',
        'id': 20,
        'asset_dict_add': ['app|lib/hidden.dart'],
        'blocked_assets': <int>[0],
        'blocked_assets_reuse': false,
        'requests': <dynamic>[],
      };
      final first =
          WorkerMessage.decode(full, assetDictionary: <String>[])
              as WorkerBuildBatchMessage;
      final reuse = {
        ...full,
        'asset_dict_add': <String>[],
        'blocked_assets': <int>[],
        'blocked_assets_reuse': true,
      };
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
          WorkerMessage.decode({
                ...full,
                'asset_dict_add': <String>[],
                'blocked_assets': <int>[],
              }, assetDictionary: <String>[])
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
                {
                  ...full,
                  'asset_dict_add': ['app|lib/new-phase.dart'],
                  'blocked_assets': <int>[0],
                  'blocked_assets_reuse': false,
                },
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
        final full = <String, dynamic>{
          'v': 1,
          'type': 'build_batch',
          'id': 20,
          'asset_dict_add': <String>[],
          'blocked_assets': <int>[],
          'requests': <dynamic>[],
        };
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
            {
              ...full,
              'asset_dict_add': ['app|lib/conflict.dart'],
              'blocked_assets': <int>[0],
              'blocked_assets_reuse': true,
            },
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
    final valid = <String, dynamic>{
      'v': 1,
      'type': 'initialize',
      'id': 1,
      'package': 'app',
      'root': Directory.current.absolute.path,
      'resolver_mode': 'dart_local',
      'phase_count': 1,
      'input_restrictions': <String, List<String>>{},
      'accelerator_version': buildRunnerAcceleratorVersion,
    };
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
    final valid = <String, dynamic>{
      'v': 1,
      'type': 'initialize',
      'id': 1,
      'package': 'app',
      'root': Directory.current.absolute.path,
      'resolver_mode': 'dart_local',
      'phase_count': 1,
      'input_restrictions': <String, List<String>>{},
      'accelerator_version': buildRunnerAcceleratorVersion,
    };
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
    final valid = <String, dynamic>{
      'v': 1,
      'type': 'build',
      'id': 1,
      'builder': 'app|copy',
      'input': 'app|lib/a.dart',
      'phase': 0,
      'kind': 'normal',
      'instance_key': 'copy',
      'is_root': false,
      'options': <String, dynamic>{},
      'allowed_outputs': <String>[],
      'blocked_assets': <String>[],
      'triggers': <dynamic>[],
    };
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
      expect(
        () => WorkerBuildRequest.fromJson(<String, dynamic>{
          'id': 1,
          'builder': 'app|copy',
          'input': 'app|lib/input.dart',
          'allowed_outputs': <dynamic>['app|lib/output.dart', 42],
        }, blockedAssets: const <String>[]),
        throwsA(isA<FormatException>()),
      );
      expect(
        () => WorkerBuildRequest.fromJson(<String, dynamic>{
          'id': 1,
          'builder': 'app|copy',
          'input': 'app|lib/input.dart',
          'options': <dynamic, dynamic>{1: 'not a string key'},
        }, blockedAssets: const <String>[]),
        throwsA(isA<FormatException>()),
      );
      expect(
        () => WorkerBuildRequest.fromJson(<String, dynamic>{
          'id': 1,
          'builder': 'app|copy',
          'input': 'app|lib/input.dart',
          'triggers': <dynamic>[
            <String, dynamic>{'kind': 'import'},
          ],
        }, blockedAssets: const <String>[]),
        throwsA(isA<FormatException>()),
      );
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
