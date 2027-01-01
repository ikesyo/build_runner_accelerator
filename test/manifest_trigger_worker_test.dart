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
    for (final (invalid, message) in <(String, String)>[
      ('{', 'Unexpected end of input'),
      ('[]', 'Invalid trigger input payload'),
      ('{}', 'Invalid trigger input package list'),
      ('{"packages":[]}', 'Invalid trigger input node table'),
      ('{"packages":[],"nodes":{}}', 'Invalid trigger input node table'),
      (
        '{"packages":[["a",[]],["a",[]]],"nodes":[]}',
        'Duplicate trigger input package: a',
      ),
      (
        '{"packages":[["a",[["b",1],["b",2]]]],"nodes":[]}',
        'Duplicate trigger input builder for a: b',
      ),
      (
        '{"packages":[["a",[["b",null]]]],"nodes":[]}',
        'Null trigger value for a:b',
      ),
      (
        '{"packages":[["a",[["b",["x",1]]]]],"nodes":[]}',
        'Unknown trigger value tag: x',
      ),
      (
        '{"packages":[["a",[["b",["l",[]]]]]],"nodes":[]}',
        'Unknown trigger value tag: l',
      ),
      (
        '{"packages":[["a",[["b",["m",[]]]]]],"nodes":[]}',
        'Unknown trigger value tag: m',
      ),
      (
        '{"packages":[["a",[["b",["d","not-a-double"]]]]],"nodes":[]}',
        'Invalid double trigger value: not-a-double',
      ),
      (
        '{"packages":[["a",[["b",["d",1.0]]]]],"nodes":[]}',
        'Invalid encoded double trigger value',
      ),
      (
        '{"packages":[["a",[["b",["r",-1]]]]],"nodes":[]}',
        'Invalid trigger node reference: -1',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[]}',
        'Invalid trigger node reference: 0',
      ),
      (
        '{"packages":[["a",[["b",["r","0"]]]]],"nodes":[]}',
        'Invalid trigger node reference',
      ),
      (
        '{"packages":[["a",[["b",["r",0.0]]]]],"nodes":[]}',
        'Invalid trigger node reference',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["x",[]]]}',
        'Unknown trigger node tag: x',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["l",{}]]}',
        'Invalid trigger input node body',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[["only-one"]]]]}',
        'Invalid encoded map trigger entry',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[[1,"x"],[1,"y"]]]]}',
        'Duplicate trigger input map key: 1',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[["k","x"],["k","y"]]]]}',
        'Duplicate trigger input map key: k',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[[1,"x"],[["d","1.0"],"y"]]]]}',
        'Duplicate trigger input map key: 1.0',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[[["d","-0.0"],"x"],[["d","0.0"],"y"]]]]}',
        'Duplicate trigger input map key: 0.0',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[[["d","NaN"],"x"],[["d","NaN"],"y"]]]]}',
        'Duplicate trigger input map key: NaN',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[[["r",1],"x"],[["r",1],"y"]]],["l",[]]]}',
        'Duplicate trigger input map key: node 1',
      ),
      (
        '{"packages":[["a",[["b",["r",0]]]]],"nodes":[["m",[[["r",0],"x"],[["r",0],"y"]]]]}',
        'Duplicate trigger input map key: node 0',
      ),
    ]) {
      expect(
        () => decodeManifestTriggerInputs(invalid),
        throwsA(
          isA<FormatException>().having((e) => e.message, 'message', message),
        ),
        reason: 'expected FormatException("$message") for $invalid',
      );
    }
  });

  test('trigger input codec keeps YAML alias chains compact and equal', () {
    final yaml = StringBuffer()
      ..writeln('triggers:')
      ..writeln('  sample:builder:')
      ..writeln('    - &a0 [x]');
    for (var i = 1; i <= 15; i++) {
      yaml.writeln('    - &a$i [*a${i - 1}, *a${i - 1}]');
    }
    yaml.writeln('    - annotation Marker');

    final parsed = BuildConfig.parse('sample', const [], yaml.toString());
    final encoded = encodeManifestTriggerInputs({
      'sample': parsed.triggersByBuilder,
    });
    expect(encoded.length, lessThan(2048));

    final decoded = decodeManifestTriggerInputs(encoded);
    final decodedList = decoded['sample']!['sample:builder'] as List;
    // Verify shared alias identity is preserved across decoding.
    final a0 = decodedList[0];
    final a1 = decodedList[1] as List;
    expect(identical(a1[0], a0), isTrue);
    expect(identical(a1[1], a0), isTrue);
    final a15 = decodedList[15] as List;
    expect(identical(a15[0], decodedList[14]), isTrue);
    expect(identical(a15[1], decodedList[14]), isTrue);

    final directConfigs = {'sample': parsed};
    final roundTrippedConfigs = {
      for (final entry in decoded.entries) entry.key: config(entry.value),
    };
    expect(
      manifestTriggerData(roundTrippedConfigs),
      manifestTriggerData(directConfigs),
    );
    expect(
      BuildTriggers.fromConfigs(
        BuiltMap.from(roundTrippedConfigs),
      ).renderWarnings,
      BuildTriggers.fromConfigs(BuiltMap.from(directConfigs)).renderWarnings,
    );
  });

  test('trigger input codec interns long YAML scalar aliases', () {
    final longValue = 'a' * 4096;
    final yaml = StringBuffer()
      ..writeln('triggers:')
      ..writeln('  sample:builder:')
      ..writeln('    - - &long "$longValue"');
    for (var i = 0; i < 256; i++) {
      yaml.writeln('      - *long');
    }
    yaml.writeln('    - annotation Marker');

    final parsed = BuildConfig.parse('sample', const [], yaml.toString());
    final encoded = encodeManifestTriggerInputs({
      'sample': parsed.triggersByBuilder,
    });
    expect(encoded.length, lessThan(16384));

    final decoded = decodeManifestTriggerInputs(encoded);
    final decodedItems =
        (decoded['sample']!['sample:builder'] as List)[0] as List;
    expect(decodedItems, hasLength(257));
    expect(decodedItems.every((item) => item == longValue), isTrue);

    final directConfigs = {'sample': parsed};
    final roundTrippedConfigs = {
      for (final entry in decoded.entries) entry.key: config(entry.value),
    };
    expect(
      manifestTriggerData(roundTrippedConfigs),
      manifestTriggerData(directConfigs),
    );
    expect(
      BuildTriggers.fromConfigs(
        BuiltMap.from(roundTrippedConfigs),
      ).renderWarnings,
      BuildTriggers.fromConfigs(BuiltMap.from(directConfigs)).renderWarnings,
    );
  });

  test(
    'trigger input codec rejects deeply nested reference IDs without overflow',
    () {
      const depth = 10000;
      final nestedId = '${'[' * depth}0${']' * depth}';
      final payload = '{"packages":[["a",[["b",["r",$nestedId]]]]],"nodes":[]}';
      expect(
        () => decodeManifestTriggerInputs(payload),
        throwsA(
          isA<FormatException>().having(
            (e) => e.message,
            'message',
            'Invalid trigger node reference',
          ),
        ),
      );
    },
  );

  test('trigger input codec handles deeply nested lists without overflow', () {
    const depth = 3000;
    final yaml =
        'triggers:\n'
        '  sample:builder:\n'
        '    - ${'[' * depth}1${']' * depth}\n'
        '    - annotation Marker\n';
    final parsed = BuildConfig.parse('sample', const [], yaml);
    final encoded = encodeManifestTriggerInputs({
      'sample': parsed.triggersByBuilder,
    });
    final decoded = decodeManifestTriggerInputs(encoded);

    final directConfigs = {'sample': parsed};
    final roundTrippedConfigs = {
      for (final entry in decoded.entries) entry.key: config(entry.value),
    };
    expect(
      manifestTriggerData(roundTrippedConfigs),
      manifestTriggerData(directConfigs),
    );
  });

  test('trigger input codec preserves shared identity and cycles', () {
    final shared = <Object?>['annotation Shared'];
    final cyclic = <Object?>[];
    cyclic.add(cyclic);
    final raw = <String, Map<String, Object>>{
      'sample': {
        'sample:first': shared,
        'sample:second': shared,
        'sample:cyclic': cyclic,
      },
    };
    final decoded = decodeManifestTriggerInputs(
      encodeManifestTriggerInputs(raw),
    );
    expect(
      identical(
        decoded['sample']!['sample:first'],
        decoded['sample']!['sample:second'],
      ),
      isTrue,
    );
    final decodedCyclic = decoded['sample']!['sample:cyclic'] as List;
    expect(identical(decodedCyclic[0], decodedCyclic), isTrue);
  });
}
