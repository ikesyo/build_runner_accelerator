// Copyright (c) 2026, the Dart project authors.  Please see the AUTHORS file
// for details. All rights reserved. Use of this source code is governed by a
// BSD-style license that can be found in the LICENSE file.

import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:analyzer/dart/analysis/features.dart';
import 'package:analyzer/file_system/file_system.dart' show ResourceProvider;
// ignore: implementation_imports
import 'package:analyzer/src/clients/build_resolvers/build_resolvers.dart';
// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/byte_store.dart';
// ignore: implementation_imports
import 'package:analyzer/src/dart/analysis/file_content_cache.dart';
import 'package:build/build.dart';
import 'package:build/experiments.dart';
import 'package:package_config/package_config.dart' hide Package;
import 'package:path/path.dart' as p;
import 'package:pool/pool.dart';
import 'package:pub_semver/pub_semver.dart';

import 'analysis_startup_gate.dart';
import 'api_fingerprint.dart';
import 'cache_directory.dart';
import 'analysis_byte_store_fingerprint.dart';
import 'packed_analysis_byte_store.dart';

// ignore: implementation_imports
import 'package:build_runner/src/bootstrap/build_process_state.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build_plan/build_inputs.dart';
// ignore: implementation_imports
import 'package:build_runner/src/logging/build_log.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/build_step_impl.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/builder_filesystem.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/phased_asset_deps.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/analysis_driver.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/analysis_driver_filesystem.dart';
import 'current_build_runtime.dart' show RemoteBuilderFilesystem;
import 'resolver_host.dart' show ResolverInitializationProfile;
import 'resolver_metrics.dart';
import 'sdk_summary_lock.dart';
import 'worker_analysis_driver_model.dart';
import 'worker_analysis_options.dart';
import 'worker_step_resolver.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/build_resolver.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/build_step_resolver.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/sdk_summary.dart'
    show isFlutter;

/// The [Resolvers] used in the build.
///
/// Forked from build_runner's `ResolversImpl` to use
/// [WorkerAnalysisDriverModel], which can keep the library-cycle graph across
/// an in-build resolver reset.
///
/// Factory for [BuildStepResolver] instances that provide analysis for one
/// build step. These provide access to a single underlying [BuildResolver]
/// which has one analysis driver and manages it via one [AnalysisDriverModel].
class WorkerResolversImpl implements Resolvers {
  /// Guards initialization of this class.
  final _initializationPool = Pool(1);

  /// Guards access to the analysis driver and rejects queued or new entries
  /// once the driver model is poisoned.
  late final Pool _driverPool = _PoisonGuardedPool(
    1,
    isPoisoned: () => _analysisDriverModel.isPoisoned,
  );

  /// The main build resolver backed by an analysis driver.
  BuildResolver? _buildResolver;
  AnalysisStartupGate? _startupGate;

  /// Step resolvers vended by [get], keyed by their build step, so a
  /// finished action's recorded resolver content reads (ADR 0056) can
  /// be collected at result assembly. Entries are removed on read.
  final Map<BuildStep, WorkerStepResolver> _stepResolvers =
      <BuildStep, WorkerStepResolver>{};

  /// State supporting the analysis driver.
  WorkerAnalysisDriverModel _analysisDriverModel;

  /// Specifies the language version for each package during analysis.
  PackageConfig? _packageConfig;

  /// Optional diagnostics sink for the lazy resolver initialization path.
  final ResolverInitializationProfile? _profile;

  /// Hook called immediately before the resolver is used so deferred
  /// incremental resolver resets can be applied lazily.
  Future<void> Function()? onBeforeUse;

  /// Creates a new resolvers instance.
  ///
  /// Specify [packageConfig] to override package language versions for
  /// analysis. Otherwise, it will be created from
  /// `buildProcessState.packageConfigUri`.
  ///
  /// A new [AnalysisDriverModel] will be created, or pass one as
  /// [analysisDriverModel].
  factory WorkerResolversImpl.custom({
    PackageConfig? packageConfig,
    WorkerAnalysisDriverModel? analysisDriverModel,
    ResolverInitializationProfile? profile,
  }) => WorkerResolversImpl(
    packageConfig: packageConfig,
    analysisDriverModel: analysisDriverModel ?? WorkerAnalysisDriverModel(),
    profile: profile,
  );

  WorkerResolversImpl({
    PackageConfig? packageConfig,
    required WorkerAnalysisDriverModel analysisDriverModel,
    ResolverInitializationProfile? profile,
  }) : _packageConfig = packageConfig,
       _analysisDriverModel = analysisDriverModel,
       _profile = profile {
    // The preflight query path never triggers the lazy resolver
    // initialization in get(), so record the fingerprint context
    // eagerly when the configuration is already in hand.
    if (packageConfig != null) _recordFingerprintContext(packageConfig);
  }

  @override
  Future<ReleasableResolver> get(BuildStep buildStep) async {
    // Apply any deferred resolver reset immediately before the resolver is
    // actually used.
    await onBeforeUse?.call();
    if (_analysisDriverModel.isPoisoned) {
      throw StateError('Analysis driver is poisoned by a failed update');
    }
    await _initializationPool.withResource(() async {
      if (_buildResolver != null) return;
      _warnOnLanguageVersionMismatch();
      final loadedConfig = _packageConfig ??= await loadPackageConfigUri(
        Uri.parse(buildProcessState.packageConfigUri),
      );
      _recordFingerprintContext(loadedConfig);
      // Concurrent worker processes take the same `.sdk-summary.lock` the
      // prewarm shards hold, so a cold workspace builds `sdk.sum` once
      // instead of once per worker.
      final sdkSummaryStopwatch = _profile?.enabled == true
          ? (Stopwatch()..start())
          : null;
      final sdkSummary = await sharedSdkSummaryPath();
      if (sdkSummaryStopwatch != null) {
        _profile?.sdkSummaryUs = sdkSummaryStopwatch.elapsedMicroseconds;
        _profile?.sdkSummaryLockWaitUs = sdkSummary.lockWaitUs;
        _profile?.sdkSummaryAfterLockUs = sdkSummary.generatorUs;
      }
      final sdkSummaryReadTimer = _profile?.enabled == true
          ? (Stopwatch()..start())
          : null;
      final sdkSummaryBytes = await readSharedSdkSummaryBytes(sdkSummary.path);
      if (sdkSummaryReadTimer != null) {
        _profile?.sdkSummaryReadUs = sdkSummaryReadTimer.elapsedMicroseconds;
      }
      final driverCreateTimer = _profile?.enabled == true
          ? (Stopwatch()..start())
          : null;
      final byteStore = sharedAnalysisByteStore(sdkSummaryBytes, loadedConfig);
      _startupGate = _sharedStartupGates[byteStore];
      final driver = _analysisDriver(
        _analysisDriverModel,
        workerAnalysisOptions(
          _featureSet(enableExperiments: enabledExperiments),
        ),
        sdkSummaryBytes,
        loadedConfig,
        byteStore,
      );
      if (driverCreateTimer != null) {
        _profile?.driverCreateUs = driverCreateTimer.elapsedMicroseconds;
      }

      final buildResolverTimer = _profile?.enabled == true
          ? (Stopwatch()..start())
          : null;
      _buildResolver = BuildResolver(driver, _driverPool, _analysisDriverModel);
      if (_profile?.enabled == true) _profile!.driverCreations++;
      if (buildResolverTimer != null) {
        _profile?.buildResolverCtorUs = buildResolverTimer.elapsedMicroseconds;
      }
    });
    if (_analysisDriverModel.isPoisoned) {
      throw StateError('Analysis driver is poisoned by a failed update');
    }

    final stepResolver = BuildStepResolver(
      _buildResolver!,
      buildStep as BuildStepImpl,
    );
    // The wrapper is unconditional: besides the startup gate and
    // timing, it records the step's resolver content reads (ADR 0056),
    // which must not depend on whether profiling happens to be on.
    // The reader/writer lets it attribute the delegate's internal
    // readability probes to the resolver channel.
    final stepFilesystem = buildStep.buildFilesystem;
    final model = _analysisDriverModel;
    final wrapper = WorkerStepResolver(
      stepResolver,
      startupGate: _startupGate,
      // Not under the driver pool: like the walk in `updateDriver`, it can
      // read an unbuilt earlier-phase output whose action resolves through
      // this same pool.
      closureOf: (entrypoint) => model.resolverClosureOf(buildStep, entrypoint),
      isDriverPoisoned: () => model.isPoisoned,
      timingEnabled: _profile?.enabled == true,
      primaryInput: buildStep.inputId,
      readerWriter: stepFilesystem is RemoteBuilderFilesystem
          ? stepFilesystem.readerWriter
          : null,
    );
    _stepResolvers[buildStep] = wrapper;
    return wrapper;
  }

  /// The resolver content reads recorded for [buildStep]'s action
  /// (ADR 0056), or an empty set when the step never touched the
  /// resolver. Consumes the step's entry.
  Set<AssetId> contentReadsFor(BuildStep buildStep) =>
      _stepResolvers.remove(buildStep)?.contentReads ?? const <AssetId>{};

  /// The underlying analysis driver model, used by the worker runtime to
  /// manage fingerprints, dep-load draining, and preflight queries.
  WorkerAnalysisDriverModel get model => _analysisDriverModel;

  /// Whether the underlying analysis driver model has been poisoned by a
  /// failed driver update and must be replaced before further resolution.
  bool get isPoisoned => _analysisDriverModel.isPoisoned;

  /// Starts a build.
  ///
  /// If another build has the lock, waits for it to finish.
  /// The lock is released on [reset].
  Future<void> takeLockAndStartBuild({
    required BuilderFilesystem builderFilesystem,
    required BuildInputs buildInputs,
  }) => _analysisDriverModel.takeLockAndStartBuild(
    builderFilesystem: builderFilesystem,
    buildInputs: buildInputs,
  );

  PhasedAssetDeps phasedAssetDeps() => _analysisDriverModel.phasedAssetDeps();

  /// Frees the lock taken by [takeLockAndStartBuild].
  ///
  /// Or if none was taken, does nothing.
  ///
  /// With [clearGraph] false the library-cycle graph is kept for reuse by the
  /// next build started under this resolver.
  void reset({bool clearGraph = true}) {
    // Entries for steps whose actions failed before result assembly
    // are never consumed; a build boundary bounds their lifetime.
    _stepResolvers.clear();
    _analysisDriverModel.endBuildAndUnlock(clearGraph: clearGraph);
  }
}

/// A [Pool] that refuses to enter driver operations once [isPoisoned] becomes
/// true, including requests already queued on the pool or skipping
/// `updateDriver` after a concurrent entrypoint failure.
class _PoisonGuardedPool extends Pool {
  _PoisonGuardedPool(super.maxAllocatedResources, {required this.isPoisoned});

  final bool Function() isPoisoned;

  void _checkNotPoisoned() {
    if (isPoisoned()) {
      throw StateError('Analysis driver is poisoned by a failed update');
    }
  }

  @override
  Future<PoolResource> request() async {
    _checkNotPoisoned();
    final resource = await super.request();
    if (isPoisoned()) {
      resource.release();
      throw StateError('Analysis driver is poisoned by a failed update');
    }
    return resource;
  }

  @override
  Future<T> withResource<T>(FutureOr<T> Function() callback) async {
    _checkNotPoisoned();
    return super.withResource(() async {
      _checkNotPoisoned();
      final result = await callback();
      _checkNotPoisoned();
      return result;
    });
  }
}

/// Builds an [AnalysisDriverForPackageBuild] backed by a summary SDK and a
/// shared on-disk byte store.
///
/// Forked from build_runner's `analysisDriver` to pass [byteStore]; it must
/// stay in sync with `package:build_runner/src/build/resolver/analysis_driver.dart`.
AnalysisDriverForPackageBuild _analysisDriver(
  WorkerAnalysisDriverModel analysisDriverModel,
  AnalysisOptions analysisOptions,
  Uint8List sdkSummaryBytes,
  PackageConfig packageConfig,
  ByteStore byteStore,
) => createAnalysisDriver(
  analysisOptions: analysisOptions,
  packages: _buildAnalyzerPackages(
    packageConfig,
    analysisDriverModel.filesystem,
  ),
  resourceProvider: analysisDriverModel.filesystem,
  fileContentCache: resolverActionMetrics.enabled
      ? _MetricsFileContentCache(analysisDriverModel.filesystem)
      : analysisDriverModel.filesystem,
  sdkSummaryBytes: sdkSummaryBytes,
  uriResolvers: [analysisDriverModel.filesystem],
  byteStore: byteStore,
);

/// Records the process-wide fingerprint context (ADR 0056) from
/// [packageConfig]: the resolved analyzer's root, which namespaces
/// the fingerprint store the same way as the analysis byte store,
/// and each package's language version, under which that package's
/// fingerprints are computed (mirroring [_buildAnalyzerPackages]:
/// packages without a configured version get the SDK language
/// version).
void _recordFingerprintContext(PackageConfig packageConfig) {
  ApiFingerprintCache.sharedAnalyzerRoot = packageConfig['analyzer']?.root
      .toString();
  ApiFingerprintCache.packageLanguageVersions = {
    for (final package in packageConfig.packages)
      package.name: package.languageVersion == null
          ? '${sdkLanguageVersion.major}.${sdkLanguageVersion.minor}'
          : '${package.languageVersion!.major}'
                '.${package.languageVersion!.minor}',
  };
}

/// Mirrors build_runner's private `_buildAnalyzerPackages`; see
/// `package:build_runner/src/build/resolver/analysis_driver.dart`.
Packages _buildAnalyzerPackages(
  PackageConfig packageConfig,
  ResourceProvider resourceProvider,
) => Packages({
  for (final package in packageConfig.packages)
    package.name: Package(
      name: package.name,
      languageVersion: package.languageVersion == null
          ? sdkLanguageVersion
          : Version(
              package.languageVersion!.major,
              package.languageVersion!.minor,
              0,
            ),
      // Analyzer does not see the original file paths at all, we need to
      // make them match the paths that we give it, so we use the
      // `assetPath` function to create those.
      rootFolder: resourceProvider.getFolder(
        p.url.normalize(
          AnalysisDriverFilesystem.assetPathFor(
            package: package.name,
            path: '',
          ),
        ),
      ),
      libFolder: resourceProvider.getFolder(
        p.url.normalize(
          AnalysisDriverFilesystem.assetPathFor(
            package: package.name,
            path: 'lib',
          ),
        ),
      ),
    ),
});

/// Environment variable that disables the shared on-disk byte store when set
/// to `0`, `false`, or `off`.
const _byteStoreEnv = 'BUILD_RUNNER_ACCELERATOR_BYTE_STORE';

/// Byte-store instances per fingerprint for this process. Phase resets can
/// rebuild the analysis driver; keeping the on-disk [PackedAnalysisByteStore]
/// alive across those rebuilds preserves its in-memory index and avoids
/// re-scanning the journal. There is no separate in-memory caching layer in
/// front of the disk store: an LRU layer had effectively zero hits on the
/// measured warm clean workload, so it only added retention overhead, and
/// repeat lookups read through the disk store directly. Keys are content-
/// and version-addressed, so entries stay valid and missed keys are simply
/// recomputed.
final _sharedByteStores = <String, ByteStore>{};
final _sharedStartupGates = <ByteStore, AnalysisStartupGate>{};
final _sharedByteStoreFingerprintMemo = AnalysisByteStoreFingerprintMemo();

/// A [ByteStore] shared between workers and across builds.
///
/// Analyzer byte-store keys are content- and version-addressed (salt,
/// feature set, language version, file content), so entries produced by other
/// workers or previous builds are reusable and stale keys are simply ignored.
/// Because the key does not include SDK or analyzer identity, the cache
/// directory is namespaced by a fingerprint of the SDK summary, the resolved
/// analyzer package, and the enabled experiments so that upgrading any of
/// them cannot reuse element models built against a different toolchain.
/// The store lives under the machine-wide accelerator cache so fresh
/// checkouts and sibling workspaces reuse it instead of rebuilding per
/// workspace.
ByteStore sharedAnalysisByteStore(
  Uint8List sdkSummaryBytes,
  PackageConfig packageConfig,
) {
  final disabled = switch ((Platform.environment[_byteStoreEnv] ?? '')
      .toLowerCase()) {
    '0' || 'false' || 'off' => true,
    _ => false,
  };
  if (disabled) return MemoryByteStore();

  final cache = acceleratorCacheDirectory();
  final fingerprint = _sharedByteStoreFingerprintMemo.resolve(
    sdkSummaryBytes,
    cacheDir: cache,
    snapshot: File(p.join(cache, 'byte_store', 'sdk-fingerprint-v1')),
    experiments: enabledExperiments,
    analyzerRoot: packageConfig['analyzer']?.root.toString() ?? '',
  );
  final dir = p.joinAll([cache, 'byte_store', 'v3', fingerprint]);
  // The store does not create the directory itself; without it writes fail.
  return _sharedByteStores.putIfAbsent(fingerprint, () {
    try {
      Directory(dir).createSync(recursive: true);
    } on FileSystemException {
      return MemoryByteStore();
    }
    final disk = PackedAnalysisByteStore(dir);
    final result = resolverActionMetrics.enabled
        ? _MetricsByteStore(disk)
        : disk;
    // Closure-aware single-flight is the default (ADR 0066); `0` restores
    // simultaneous cold linking.
    if (Platform
            .environment['BUILD_RUNNER_ACCELERATOR_ANALYSIS_SINGLE_FLIGHT'] !=
        '0') {
      _sharedStartupGates[result] = AnalysisStartupGate(
        p.join(dir, '.analysis-startup.lock'),
        isWarm: () => disk.hasLinkedEntries,
      );
    }
    return result;
  });
}

/// Counts hits, misses and time on the shared [ByteStore] for the resolver
/// startup breakdown, split by key suffix. Keys are content-addressed, so
/// counters are the only behavioral difference.
class _MetricsByteStore implements ByteStore {
  _MetricsByteStore(this._delegate);

  final ByteStore _delegate;

  @override
  Uint8List? get(String key) {
    final timer = Stopwatch()..start();
    final bytes = _delegate.get(key);
    final us = timer.elapsedMicroseconds;
    final (countMetric, usMetric) = key.endsWith('.unlinked2')
        ? (
            ActionMetric.byteStoreGetsUnlinked,
            ActionMetric.byteStoreGetUnlinkedUs,
          )
        : key.endsWith('.linked')
        ? (ActionMetric.byteStoreGetsLinked, ActionMetric.byteStoreGetLinkedUs)
        : (ActionMetric.byteStoreGetsOther, ActionMetric.byteStoreGetOtherUs);
    resolverActionMetrics
      ..add(ActionMetric.byteStoreGets)
      ..add(ActionMetric.byteStoreGetUs, us)
      ..add(countMetric)
      ..add(usMetric, us);
    if (bytes != null) resolverActionMetrics.add(ActionMetric.byteStoreHits);
    if (bytes == null && resolverActionMetrics.traceEnabled) {
      resolverActionMetrics.byteStoreMissKeys.add(key);
    }
    return bytes;
  }

  @override
  Uint8List putGet(String key, Uint8List bytes) {
    final timer = Stopwatch()..start();
    final result = _delegate.putGet(key, bytes);
    resolverActionMetrics
      ..add(ActionMetric.byteStorePuts)
      ..add(ActionMetric.byteStorePutUs, timer.elapsedMicroseconds)
      ..add(ActionMetric.byteStorePutBytes, bytes.length);
    return result;
  }

  @override
  void release(Iterable<String> keys) => _delegate.release(keys);
}

/// Times `FileContentCache.get` — the `AnalysisDriverFilesystem._data` reads
/// that `FileState.refresh` performs inside `libraryFor`/`updateDriver`.
class _MetricsFileContentCache implements FileContentCache {
  _MetricsFileContentCache(this._delegate);

  final FileContentCache _delegate;

  @override
  FileContent get(String path) {
    if (resolverActionMetrics.traceEnabled) {
      resolverActionMetrics.fileContentPaths.add(path);
    }
    final timer = Stopwatch()..start();
    try {
      return _delegate.get(path);
    } finally {
      resolverActionMetrics
        ..add(ActionMetric.fileContentGets)
        ..add(ActionMetric.fileContentGetUs, timer.elapsedMicroseconds);
    }
  }

  @override
  void invalidate(String path) => _delegate.invalidate(path);

  @override
  void invalidateAll() => _delegate.invalidateAll();
}

/// Checks that the current analyzer version supports the current language
/// version.
void _warnOnLanguageVersionMismatch() async {
  if (sdkLanguageVersion <= ExperimentStatus.currentVersion) return;

  final upgradeCommand = isFlutter
      ? 'flutter packages upgrade'
      : 'dart pub upgrade';
  buildLog.warning(
    'SDK language version $sdkLanguageVersion is newer than `analyzer` '
    'language version ${ExperimentStatus.currentVersion}. '
    'Run `$upgradeCommand`.',
  );
}

/// The current feature set based on the current sdk version and enabled
/// experiments.
FeatureSet _featureSet({List<String> enableExperiments = const []}) {
  if (enableExperiments.isNotEmpty &&
      sdkLanguageVersion > ExperimentStatus.currentVersion) {
    buildLog.warning('''
Attempting to enable experiments `$enableExperiments`, but the current SDK
language version does not match your `analyzer` package language version:

Analyzer language version: ${ExperimentStatus.currentVersion}
SDK language version: $sdkLanguageVersion

In order to use experiments you may need to upgrade or downgrade your
`analyzer` package dependency such that its language version matches that of
your current SDK, see https://github.com/dart-lang/build/issues/2685.

Note that you may or may not have a direct dependency on the `analyzer`
package in your `pubspec.yaml`, so you may have to add that. You can see your
current version by running `pub deps`.
''');
  }
  return FeatureSet.fromEnableFlags2(
    sdkLanguageVersion: sdkLanguageVersion,
    flags: enableExperiments,
  );
}
