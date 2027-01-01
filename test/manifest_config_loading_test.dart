import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:build_config/build_config.dart';
import 'package:build_runner_accelerator/src/manifest/catalog.dart';
import 'package:build_runner_accelerator/src/manifest/model.dart';
import 'package:build_runner_accelerator/src/manifest/package_graph.dart';
import 'package:build_runner_accelerator/src/manifest/settings.dart';
import 'package:path/path.dart' as p;
import 'package:test/test.dart';

void main() {
  late Directory root;
  setUp(() async {
    root = await Directory.systemTemp.createTemp('manifest-config-loading-');
    final packages = {
      'root': 'name: root\nworkspace: [member]\ndependencies:\n  dep: any\n',
      'member': 'name: member\nresolution: workspace\n',
      'dep': 'name: dep\n',
    };
    for (final entry in packages.entries) {
      final dir = entry.key == 'root'
          ? root
          : Directory(p.join(root.path, entry.key));
      await dir.create(recursive: true);
      await File(p.join(dir.path, 'pubspec.yaml')).writeAsString(entry.value);
    }
    await File(
      p.join(root.path, 'pubspec.lock'),
    ).writeAsString('packages: {}\n');
    final dartTool = Directory(p.join(root.path, '.dart_tool'));
    await dartTool.create();
    await File(p.join(dartTool.path, 'package_config.json')).writeAsString(
      jsonEncode({
        'configVersion': 2,
        'packages': [
          for (final name in packages.keys)
            {
              'name': name,
              'rootUri': name == 'root' ? '../' : '../$name/',
              'packageUri': 'lib/',
            },
        ],
      }),
    );
    await File(p.join(dartTool.path, 'package_graph.json')).writeAsString(
      jsonEncode({
        'roots': ['root', 'member'],
        'packages': [],
      }),
    );
    for (final entry in {'root': '../..', 'member': '../../..'}.entries) {
      final dir = entry.key == 'root'
          ? root.path
          : p.join(root.path, entry.key);
      final pubDir = Directory(p.join(dir, '.dart_tool', 'pub'));
      await pubDir.create(recursive: true);
      await File(
        p.join(pubDir.path, 'workspace_ref.json'),
      ).writeAsString(jsonEncode({'workspaceRoot': entry.value}));
    }
  });
  tearDown(() async => root.delete(recursive: true));

  test(
    'root override replaces only root without mutating definition configs',
    () async {
      await File(p.join(root.path, 'build.yaml')).writeAsString('''
builders:
  orig:
    import: "package:root/orig.dart"
    builder_factories: ["orig"]
    build_extensions: {".txt": [".out"]}
    auto_apply: root_package
    build_to: source
targets:
  \$default:
    builders:
      root:orig:
        enabled: true
''');
      await File(p.join(root.path, 'root.build.yaml')).writeAsString('''
builders:
  override_def:
    import: "package:root/override_def.dart"
    builder_factories: ["overrideDef"]
    build_extensions: {".txt": [".out"]}
    auto_apply: root_package
    build_to: source
targets:
  \$default:
    builders:
      root:override_def:
        enabled: true
''');
      await File(p.join(root.path, 'build.alt.yaml')).writeAsString('''
builders:
  alt_def:
    import: "package:root/alt_def.dart"
    builder_factories: ["altDef"]
    build_extensions: {".txt": [".alt"]}
    auto_apply: root_package
    build_to: source
targets:
  \$default:
    builders:
      root:override_def:
        options:
          mode: alt
''');
      final graph = await loadPackageGraph(root.path, buildWorkspace: true);
      final definitionConfigs = await loadBuildConfigs(graph);
      final effective = applyRootBuildConfigOverride(
        graph,
        definitionConfigs,
        'alt',
      );
      expect(effective.keys.toList(), definitionConfigs.keys.toList());
      expect(
        definitionConfigs['root']!.builderDefinitions.keys,
        contains('root:override_def'),
      );
      expect(
        definitionConfigs['root']!.builderDefinitions.keys,
        isNot(contains('root:alt_def')),
      );
      expect(
        effective['root']!.builderDefinitions.keys,
        contains('root:alt_def'),
      );
      expect(
        effective['root']!.builderDefinitions.keys,
        isNot(contains('root:override_def')),
      );
      expect(effective['dep'], same(definitionConfigs['dep']));
      expect(effective['member'], same(definitionConfigs['member']));

      // Whole-config replacement: alt config replaces root.build.yaml target
      // options, while definition catalog still comes from definitionConfigs.
      final loaded = await loadManifestCatalog(
        p.join(root.path, 'member'),
        settings: BuildSettings.parse(['--config', 'alt']),
        buildWorkspace: true,
      );
      expect(loaded.resolved.definitions.keys, contains('root:override_def'));
      expect(loaded.resolved.definitions.keys, isNot(contains('root:alt_def')));
      expect(
        loaded
            .resolved
            .rootConfig
            .buildTargets['root:root']!
            .builders['root:override_def']!
            .options,
        {'mode': 'alt'},
      );
    },
  );

  test(
    'root override preserves missing-config error and path diagnostics',
    () async {
      final graph = await loadPackageGraph(root.path);
      final configs = await loadBuildConfigs(graph);
      expect(
        () => applyRootBuildConfigOverride(graph, configs, 'missing'),
        throwsA(
          isA<StateError>().having(
            (e) => e.message,
            'message',
            'Cannot find build.missing.yaml for specified config.',
          ),
        ),
      );
      expect(
        () => applyRootBuildConfigOverride(graph, configs, '/../../escape'),
        throwsFormatException,
      );
      final badPath = p.join(root.path, 'build.bad.yaml');
      await File(badPath).writeAsString('builders:\n  bad: [not a map]\n');
      expect(
        () => applyRootBuildConfigOverride(graph, configs, 'bad'),
        throwsA(
          isA<Object>().having(
            (e) => e.toString(),
            'message',
            contains(badPath),
          ),
        ),
      );
    },
  );

  test(
    'unknown-package override warning is emitted once with --config',
    () async {
      await File(
        p.join(root.path, 'unknown.build.yaml'),
      ).writeAsString('targets:\n  \$default: {}\n');
      await File(
        p.join(root.path, 'build.alt.yaml'),
      ).writeAsString('targets:\n  \$default: {}\n');
      final script = File(p.join(root.path, 'run_catalog.dart'))
        ..writeAsStringSync('''
import 'package:build_runner_accelerator/src/manifest/catalog.dart';
import 'package:build_runner_accelerator/src/manifest/settings.dart';
Future<void> main(List<String> args) async {
  await loadManifestCatalog(
    args.single,
    settings: BuildSettings.parse(['--config', 'alt']),
  );
}
''');
      final result = await Process.run(Platform.resolvedExecutable, [
        '--packages=${File('.dart_tool/package_config.json').absolute.path}',
        script.path,
        root.path,
      ]);
      expect(result.exitCode, 0, reason: '${result.stderr}');
      final matches = RegExp(
        r'Ignoring build config override for unknown package: unknown',
      ).allMatches(result.stderr.toString());
      expect(matches, hasLength(1));
    },
    timeout: const Timeout(Duration(minutes: 2)),
  );

  test(
    'bounded parallel loader preserves graph order and respects concurrency cap',
    () async {
      final packages = [
        for (var i = 0; i < 12; i++)
          PackageInfo(
            name: 'pkg_${i.toString().padLeft(2, '0')}',
            path: root.path,
            isRoot: false,
          ),
      ];
      var active = 0;
      var maxActive = 0;
      final loaded = await loadPackageConfigsBounded(packages, (package) async {
        active++;
        if (active > maxActive) maxActive = active;
        final index = int.parse(package.name.split('_').last);
        // Complete out of order.
        await Future<void>.delayed(Duration(milliseconds: (12 - index) * 2));
        active--;
        return BuildConfig(packageName: package.name, buildTargets: const {});
      });
      expect(maxActive, lessThanOrEqualTo(8));
      expect(maxActive, greaterThan(1));
      expect(loaded.keys.toList(), [for (final pkg in packages) pkg.name]);
    },
  );

  test(
    'bounded parallel loader rethrows earliest graph-order error with original stack',
    () async {
      final packages = [
        for (var i = 0; i < 6; i++)
          PackageInfo(name: 'pkg_$i', path: root.path, isRoot: false),
      ];
      final earlyError = StateError('early at 1');
      final earlyStack = StackTrace.fromString('stack-at-1');
      final lateError = StateError('late at 4');
      final lateStack = StackTrace.fromString('stack-at-4');
      try {
        await loadPackageConfigsBounded(packages, (package) async {
          if (package.name == 'pkg_4') {
            Error.throwWithStackTrace(lateError, lateStack);
          }
          if (package.name == 'pkg_1') {
            await Future<void>.delayed(const Duration(milliseconds: 20));
            Error.throwWithStackTrace(earlyError, earlyStack);
          }
          return BuildConfig(packageName: package.name, buildTargets: const {});
        });
        fail('expected earliest graph-order error');
      } on Object catch (error, stackTrace) {
        expect(error, same(earlyError));
        expect(stackTrace.toString(), 'stack-at-1');
      }
    },
  );

  test(
    'loadBuildConfigs reports earliest malformed build.yaml in graph order',
    () async {
      final memberBuildYaml = p.join(root.path, 'member', 'build.yaml');
      final depBuildYaml = p.join(root.path, 'dep', 'build.yaml');
      await File(memberBuildYaml).writeAsString('builders:\n  bad: [1, 2]\n');
      await File(depBuildYaml).writeAsString('builders:\n  bad: [3, 4]\n');
      final graph = await loadPackageGraph(root.path, buildWorkspace: true);
      // Sorted order: dep, member, root.
      expect(graph.allPackages.keys.toList(), ['dep', 'member', 'root']);
      await expectLater(
        loadBuildConfigs(graph),
        throwsA(
          isA<Object>().having(
            (e) => e.toString(),
            'message',
            contains(depBuildYaml),
          ),
        ),
      );
    },
  );
}
