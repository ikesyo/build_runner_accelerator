import 'package:build_runner_accelerator/src/current_build_runtime.dart';
import 'package:package_config/package_config.dart';
import 'package:test/test.dart';

PackageConfig configOf(List<String> names) => PackageConfig([
  for (final name in names)
    Package(
      name,
      Uri.file('/packages/$name/'),
      packageUriRoot: Uri.parse('lib/'),
      languageVersion: LanguageVersion(3, 11),
    ),
]);

void main() {
  test('derived views equal computed views field for field', () {
    // Names whose sorted order differs from insertion order, so package
    // map and dependency iteration orders are exercised.
    final names = [
      for (var i = 0; i < 40; i++) 'pkg_$i',
      'aaa',
      'zzz',
      'build_runner',
    ];
    final config = configOf(names);
    final views = BuildPackagesViews(config);

    // First view is the computed template; the rest are derived.
    for (final current in ['pkg_10', 'pkg_0', 'pkg_39', 'aaa', 'zzz']) {
      final expected = buildPackagesFor(config, current);
      final actual = views.viewFor(current);
      expect(actual.currentPackage, expected.currentPackage);
      expect(actual.singleOutputPackage, expected.singleOutputPackage);
      expect(actual.outputRoot, expected.outputRoot);
      expect(actual.packages, expected.packages);
      expect(
        actual.packages.keys.toList(),
        expected.packages.keys.toList(),
        reason: 'package map order for $current',
      );
      expect(actual.orderedPackages, expected.orderedPackages);
      expect(actual.outputPackages, expected.outputPackages);
      expect(
        actual.asPackageConfig.packages.map((package) => package.name),
        expected.asPackageConfig.packages.map((package) => package.name),
      );
      for (final name in [...names, r'$sdk']) {
        expect(
          actual.transitiveDepsOf(name),
          expected.transitiveDepsOf(name),
          reason: 'transitive deps of $name in $current view',
        );
        expect(
          actual.transitiveDepsOf(name).toList(),
          expected.transitiveDepsOf(name).toList(),
          reason: 'transitive dep order of $name in $current view',
        );
        expect(
          actual.peersOf(name),
          expected.peersOf(name),
          reason: 'peers of $name in $current view',
        );
        expect(
          actual.peersOf(name).toList(),
          expected.peersOf(name).toList(),
          reason: 'peer order of $name in $current view',
        );
      }
    }
  });

  test('views are cached by package', () {
    final views = BuildPackagesViews(configOf(['a', 'b', 'c']));
    expect(identical(views.viewFor('a'), views.viewFor('a')), isTrue);
    expect(identical(views.viewFor('b'), views.viewFor('b')), isTrue);
  });

  test('unknown package throws like buildPackagesFor', () {
    final views = BuildPackagesViews(configOf(['a', 'b']));
    views.viewFor('a');
    expect(() => views.viewFor('missing'), throwsStateError);
  });
}
