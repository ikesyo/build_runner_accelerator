import 'dart:io';

import 'package:build_runner_accelerator/src/resolver_host.dart'
    show ResolverInitializationProfile;
import 'package:build_runner_accelerator/src/worker_reset.dart'
    show PendingResolverReset;
import 'package:build_runner_accelerator/src/worker_runtime.dart';
import 'package:package_config/package_config.dart';
import 'package:test/test.dart';

void main() {
  late PackageConfig packageConfig;

  setUpAll(() async {
    packageConfig = await loadPackageConfig(
      File('.dart_tool/package_config.json').absolute,
    );
  });

  Future<({WorkerRuntime runtime, ResolverInitializationProfile profile})>
  createStartedRuntime({String package = 'build_runner_accelerator'}) async {
    final profile = ResolverInitializationProfile(enabled: true);
    final runtime = WorkerRuntime(packageConfig, profile);
    addTearDown(runtime.close);
    await runtime.startBuild(
      package,
      phaseCount: 4,
      inputRestrictions: const <String, List<String>>{},
    );
    return (runtime: runtime, profile: profile);
  }

  test('setPackage retains a healthy resolver without replacement', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;

    await runtime.setPackage('build');

    expect(identical(runtime.resolver, initialResolver), isTrue);
    expect(profile.resolverReplacements, 0);
    expect(runtime.currentPackage, 'build');
    expect(runtime.buildStarted, isTrue);
  });

  test('setPackage replaces a poisoned resolver and clears poison', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;
    runtime.resetState.resolverPoisoned = true;

    await runtime.setPackage('build');

    expect(identical(runtime.resolver, initialResolver), isFalse);
    expect(profile.resolverReplacements, 1);
    expect(runtime.resetState.resolverPoisoned, isFalse);
    expect(runtime.currentPackage, 'build');
    expect(runtime.buildStarted, isTrue);
  });

  test(
    'setPackage discards unapplied pending reset without replacing a healthy resolver',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final initialResolver = runtime.resolver;
      runtime.resetState.pendingReset = PendingResolverReset();

      await runtime.setPackage('build');

      expect(identical(runtime.resolver, initialResolver), isTrue);
      expect(profile.resolverReplacements, 0);
      expect(runtime.resetState.pendingReset, isNull);
      expect(runtime.resetState.resetsDiscarded, 1);
      expect(runtime.resetState.resetsApplied, 0);
      expect(runtime.currentPackage, 'build');
      expect(runtime.buildStarted, isTrue);
    },
  );

  test(
    'startBuild continues to replace the resolver across re-initialization',
    () async {
      final (:runtime, :profile) = await createStartedRuntime();
      final firstResolver = runtime.resolver;

      await runtime.startBuild(
        'build',
        phaseCount: 4,
        inputRestrictions: const <String, List<String>>{},
      );
      final secondResolver = runtime.resolver;

      expect(identical(secondResolver, firstResolver), isFalse);
      expect(profile.resolverReplacements, 1);
      expect(runtime.currentPackage, 'build');

      // Re-initializing for the same package still replaces the resolver.
      await runtime.startBuild(
        'build',
        phaseCount: 4,
        inputRestrictions: const <String, List<String>>{},
      );

      expect(identical(runtime.resolver, secondResolver), isFalse);
      expect(profile.resolverReplacements, 2);
    },
  );

  test('reset continues to replace the resolver', () async {
    final (:runtime, :profile) = await createStartedRuntime();
    final initialResolver = runtime.resolver;

    await runtime.reset();

    expect(identical(runtime.resolver, initialResolver), isFalse);
    expect(profile.resolverReplacements, 1);
    expect(runtime.buildStarted, isTrue);
  });
}
