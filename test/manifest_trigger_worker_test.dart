import 'dart:convert';
import 'dart:io';
import 'dart:isolate';

import 'package:build_config/build_config.dart';
import 'package:build_runner/src/build_plan/build_triggers.dart';
import 'package:build_runner_accelerator/src/manifest/trigger_input_codec.dart';
import 'package:build_runner_accelerator/src/manifest/trigger_worker.dart';
import 'package:build_runner_accelerator/src/manifest/probe.dart'
    show decodeManifestTriggers;
import 'package:built_collection/built_collection.dart';
import 'package:test/test.dart';

void main() {
  BuildConfig config(Map<String, Object> triggers) => BuildConfig(
    packageName: 'sample',
    buildTargets: {},
    triggersByBuilder: triggers,
  );

  test('preserves official digest and cross-package trigger union', () {
    final configs = {
      'root': config({
        'sample:builder': [
          'import sample/annotation.dart',
          'annotation Marker',
        ],
      }),
      'dependency': config({
        'sample:builder': ['annotation Marker', 'annotation Additional'],
        'sample:other': ['import sample/other.dart'],
      }),
    };
    final result = manifestTriggerData(configs);
    expect(
      result['digest'],
      BuildTriggers.fromConfigs(BuiltMap.from(configs)).digest.toString(),
    );
    expect(result['triggers'], {
      'sample:builder': [
        {'kind': 'import', 'value': 'sample/annotation.dart'},
        {'kind': 'annotation', 'value': 'Marker'},
        {'kind': 'annotation', 'value': 'Additional'},
      ],
      'sample:other': [
        {'kind': 'import', 'value': 'sample/other.dart'},
      ],
    });
  });

  test('empty trigger digest matches stock build_runner', () {
    expect(manifestTriggerData({'root': config({})}), {
      'digest': '99914b932bd37a50b983c5e7c90ae93b',
      'triggers': {},
    });
  });

  test('official warnings still reject unsupported configuration', () {
    for (final triggers in <Map<String, Object>>[
      {
        'invalid': ['annotation Valid'],
      },
      {
        'sample:builder': ['unknown trigger'],
      },
      {
        'sample:builder': ['import INVALID'],
      },
      {'sample:builder': 'annotation Valid'},
    ]) {
      expect(
        () => manifestTriggerData({'root': config(triggers)}),
        throwsA(
          isA<StateError>().having(
            (e) => e.message,
            'diagnostics',
            contains('Unsupported build trigger configuration'),
          ),
        ),
      );
    }
  });

  test('helper writes structured diagnostics before nonzero exit', () async {
    final root = await Directory.systemTemp.createTemp('trigger-error-test-');
    addTearDown(() => root.delete(recursive: true));
    final input = File('${root.path}/input.json')
      ..writeAsStringSync(
        encodeManifestTriggerInputs({
          'sample': {
            'sample:builder': ['unknown trigger'],
          },
        }),
      );
    final helper = await Isolate.resolvePackageUri(
      Uri.parse(
        'package:build_runner_accelerator/src/manifest/trigger_worker.dart',
      ),
    );
    final result = File('${root.path}/result.json');
    final process = await Process.run(Platform.resolvedExecutable, [
      '--packages=${File('.dart_tool/package_config.json').absolute.path}',
      helper!.toFilePath(),
      input.path,
      result.path,
    ]);
    expect(process.exitCode, 1);
    final response = await result.readAsString();
    final error = (jsonDecode(response) as Map)['error'] as Map;
    expect(error['kind'], 'unsupported-trigger-configuration');
    expect(
      error['message'],
      startsWith('Unsupported build trigger configuration:'),
    );
    expect(process.stderr, isEmpty);
    expect(
      () => decodeManifestTriggers(response),
      throwsA(
        isA<StateError>().having(
          (error) => error.message,
          'message',
          error['message'],
        ),
      ),
    );
  }, timeout: const Timeout(Duration(minutes: 2)));

  test('non-string list entries follow the official parser behavior', () {
    final result = manifestTriggerData({
      'root': config({
        'sample:builder': [null, 12, 'annotation Marker'],
      }),
    });
    expect(result['triggers'], {
      'sample:builder': [
        {'kind': 'annotation', 'value': 'Marker'},
      ],
    });
  });

  test(
    'trigger input codec preserves order, arbitrary YAML values, and warning text',
    () {
      final raw = <String, Map<String, Object>>{
        'zeta': {
          'sample:second': <Object?>[
            null,
            true,
            12,
            1.0,
            double.nan,
            'annotation First',
          ],
          'sample:first': <Object?>[
            'import sample/a.dart',
            'annotation First',
            'annotation Second',
          ],
        },
        'alpha': {
          'sample:second': <Object?>[
            'annotation Second',
            'import sample/b.dart',
          ],
        },
      };
      final decoded = decodeManifestTriggerInputs(
        encodeManifestTriggerInputs(raw),
      );
      expect(decoded.keys.toList(), ['zeta', 'alpha']);
      expect(decoded['zeta']!.keys.toList(), ['sample:second', 'sample:first']);
      final directConfigs = {
        for (final entry in raw.entries) entry.key: config(entry.value),
      };
      final roundTrippedConfigs = {
        for (final entry in decoded.entries) entry.key: config(entry.value),
      };
      expect(
        manifestTriggerData(roundTrippedConfigs),
        manifestTriggerData(directConfigs),
      );
      expect(
        (manifestTriggerData(roundTrippedConfigs)['triggers'] as Map).keys
            .toList(),
        ['sample:second', 'sample:first'],
      );

      final nested = <String, Map<String, Object>>{
        'root': {
          'scalar_str': 'annotation Valid',
          'scalar_int': 42,
          'scalar_double': 1.0,
          'scalar_nan': double.nan,
          'scalar_inf': double.infinity,
          'scalar_ninf': double.negativeInfinity,
          'scalar_nzero': -0.0,
          'scalar_bool': false,
          'map_val': <Object?, Object?>{
            1: 'one',
            null: true,
            2.5: <Object?>['x', double.infinity, null],
            'nested': <Object?, Object?>{'k': 1.0},
          },
          'mixed_list': <Object?>[
            null,
            false,
            1,
            1.0,
            <Object?, Object?>{true: 'yes'},
            ['annotation Nested'],
          ],
        },
      };
      final roundTrippedNested = decodeManifestTriggerInputs(
        encodeManifestTriggerInputs(nested),
      );
      expect(
        roundTrippedNested['root']!['scalar_double'],
        isA<double>().having((v) => v, 'value', 1.0),
      );
      expect(
        (roundTrippedNested['root']!['scalar_nan'] as double).isNaN,
        isTrue,
      );
      expect(roundTrippedNested['root']!['scalar_inf'], double.infinity);
      expect(
        roundTrippedNested['root']!['scalar_ninf'],
        double.negativeInfinity,
      );
      expect(
        (roundTrippedNested['root']!['scalar_nzero'] as double).isNegative,
        isTrue,
      );
      expect(
        roundTrippedNested['root']!['map_val'].toString(),
        nested['root']!['map_val'].toString(),
      );
      expect(
        roundTrippedNested['root']!['mixed_list'].toString(),
        nested['root']!['mixed_list'].toString(),
      );

      final directWarnings = BuildTriggers.fromConfigs(
        BuiltMap.from({'root': config(nested['root']!)}),
      ).renderWarnings;
      final roundTrippedWarnings = BuildTriggers.fromConfigs(
        BuiltMap.from({'root': config(roundTrippedNested['root']!)}),
      ).renderWarnings;
      expect(roundTrippedWarnings, directWarnings);
    },
  );

  test('trigger input codec rejects malformed or duplicate payloads', () {
    for (final invalid in [
      '{',
      '[]',
      '{}',
      '{"packages":[["a",[]],["a",[]]]}',
      '{"packages":[["a",[["b",1],["b",2]]]]}',
      '{"packages":[["a",[["b",null]]]]}',
      '{"packages":[["a",[["b",["x",1]]]]]}',
      '{"packages":[["a",[["b",["d","not-a-double"]]]]]}',
    ]) {
      expect(() => decodeManifestTriggerInputs(invalid), throwsFormatException);
    }
  });
}
