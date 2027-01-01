import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';
import 'package:path/path.dart' as p;
import 'package:yaml/yaml.dart';

import '../metrics_mode.dart';
import 'mapping.dart';
import '../cache_directory.dart';
import '../compiler_package_config.dart';
import 'model.dart';
import 'source.dart';
import 'trigger_input_codec.dart';

part 'probe_cache.dart';
part 'probe_helper.dart';
part 'probe_process.dart';
part 'probe_triggers.dart';

/// Probes selected builder factories for mappings that are only available
/// after the configured factory has been instantiated.
///
/// When [cacheKey] is provided the probe response is persisted under the
/// machine-wide cache directory (`<cache>/probe/<key>.json`) and reused
/// verbatim on a hit. The caller keys it by the workspace's builder-manifest
/// fingerprint. The identity of every mutable package in the probed packages'
/// dependency closure is mixed into the effective key, so editing a path
/// dependency invalidates the entry; the cache is skipped entirely when that
/// identity cannot be established.
Future<Map<String, List<FactoryMapping>>> probeFactoryMappings(
  String root,
  Iterable<FactoryProbeRequest> requests, {
  String? cacheKey,
  String? workerEntrypoint,
}) async {
  final probeRequests = requests.toList(growable: false);
  if (probeRequests.isEmpty) return const {};
  final packageConfig = _findPackageConfigPath(root);
  if (packageConfig == null) {
    throw FactoryProbeFailure(
      'setup',
      'package_config.json not found',
      probeRequests,
    );
  }

  // Memoize lazily per invocation so package_config.json, pubspecs, and
  // dependency lib/ sources are walked at most once. Inputs are assumed stable
  // for the duration of a single probeFactoryMappings call.
  Future<String?>? scopedSuffixFuture;
  Future<String?> scopedCacheKey(String baseKey) async {
    final suffix = await (scopedSuffixFuture ??= implementationCacheKeySuffix(
      root,
      packageConfig,
      probeRequests,
    ));
    return combineScopedCacheKey(baseKey, suffix);
  }

  File? cacheFile;
  if (cacheKey != null) {
    final scopedKey = await scopedCacheKey(cacheKey);
    if (scopedKey != null) {
      cacheFile = File(
        p.join(
          acceleratorCacheDirectory(workspaceRoot: root),
          'probe',
          '$scopedKey.json',
        ),
      );
    }
  }
  if (cacheFile != null) {
    final cached = _readProbeCache(cacheFile, probeRequests);
    if (cached != null) return cached;
  }

  Directory? temporary;
  try {
    temporary = await Directory.systemTemp.createTemp(
      'build-runner-accelerator-factory-probe-',
    );
    final probeFile = File(p.join(temporary.path, 'probe.dart'));
    final resultFile = File(p.join(temporary.path, 'result.json'));
    String? responseText;
    FactoryProbeFailure? workerFailure;
    if (workerEntrypoint != null) {
      final worker = await _earlyWorkerCommand(root, workerEntrypoint);
      if (worker != null) {
        try {
          responseText = await _probeWithWorker(
            root,
            worker,
            probeRequests,
            temporary,
          );
        } on FactoryProbeFailure catch (error) {
          workerFailure = error;
        }
      }
    }
    if (responseText == null) {
      final source = _factoryProbeSource(probeRequests);
      await probeFile.writeAsString(source);
      // This artifact identity is separate from the settings/response key.
      // Include resolution paths: a kernel embeds absolute package URIs.
      final helperKey = await scopedCacheKey(
        sha256
            .convert(
              utf8.encode(
                'factory-kernel-v1\n$source\n$packageConfig\n'
                '${await File(packageConfig).readAsString()}',
              ),
            )
            .toString(),
      );
      final kernel = File(p.join(temporary.path, 'probe.dill'));
      final helperCache = helperKey == null
          ? null
          : File(
              p.join(
                acceleratorCacheDirectory(workspaceRoot: root),
                'probe-kernel',
                '$helperKey.dill',
              ),
            );
      try {
        await compileFactoryProbeKernel(
          root: root,
          packageConfig: packageConfig,
          source: probeFile,
          kernel: kernel,
          cachedKernel: helperCache,
          requests: probeRequests,
        );
        final started = File(p.join(temporary.path, 'started'));
        responseText = await runFactoryProbeProcess(
          Platform.resolvedExecutable,
          [
            '--packages=$packageConfig',
            kernel.path,
            resultFile.path,
            started.path,
          ],
          root: root,
          result: resultFile,
          requests: probeRequests,
          started: started,
        );
      } on FactoryProbeFailure catch (error) {
        if (workerFailure != null) {
          throw FactoryProbeFailure(
            'all attempts',
            '$workerFailure\n$error',
            probeRequests,
          );
        }
        rethrow;
      }
      if (fullMetricsEnabled) {
        stderr.writeln('Dart manifest probe: executor=source');
      }
    }
    final decoded = decodeFactoryProbeResponse(responseText, probeRequests);
    // Only persist a response that produced a valid mapping for every
    // probeable request — a response missing entries (a factory threw)
    // must not be replayed as a hit and permanently skip the retry.
    if (_coversAllProbeableRequests(decoded, probeRequests)) {
      _writeProbeCache(cacheFile, responseText);
    }
    return decoded;
  } finally {
    if (temporary != null) {
      try {
        await temporary.delete(recursive: true);
      } catch (_) {
        // Cleanup is best effort; the probe must not fail the build.
      }
    }
  }
}

String? _findPackageConfigPath(String root) {
  final candidate = compilerPackageConfigPath(p.canonicalize(root));
  return File(candidate).existsSync() ? candidate : null;
}
