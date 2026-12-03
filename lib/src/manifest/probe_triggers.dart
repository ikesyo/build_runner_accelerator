part of 'probe.dart';

// Source trigger parsing cold-compiles build_runner and Analyzer. Allow more
// time than factory probes, especially when CI runs several cold builds.
const _sourceTriggerTimeout = Duration(minutes: 2);

class ManifestTriggers {
  ManifestTriggers(this.digest, this.triggers);

  final String digest;
  final Map<String, List<ManifestTrigger>> triggers;
}

/// Use the official parser without compiling Analyzer into the generator.
/// The source helper preserves internal worker overrides and non-AOT paths.
Future<ManifestTriggers> loadManifestTriggers(
  String root,
  String workerEntrypoint, {
  String? configKey,
  bool buildWorkspace = false,
}) async {
  final temporary = await Directory.systemTemp.createTemp('manifest-triggers-');
  // A timed-out worker may survive termination. Never share its output path
  // with the source retry, or accept a response after a timeout.
  final workerResult = File(p.join(temporary.path, 'worker-result.json'));
  final sourceResult = File(p.join(temporary.path, 'source-result.json'));
  try {
    final readiness =
        Platform.environment['BUILD_RUNNER_ACCELERATOR_MANIFEST_WORKER_AOT'];
    String? executable;
    if (readiness != null && File(workerEntrypoint).existsSync()) {
      executable = await waitForEarlyWorkerAot(readiness, workerEntrypoint);
    }
    Future<ManifestTriggers?> run(
      String command,
      List<String> arguments,
      File result, {
      Duration timeout = _factoryProbeTimeout,
    }) => runManifestTriggerProcess(
      command,
      arguments,
      root: root,
      result: result,
      timeout: timeout,
    );

    var usedWorker = false;
    final parsed = await resolveManifestTriggerAttempts(
      worker: () async {
        if (executable == null) return null;
        try {
          final parsed = await run(executable, [
            '--manifest-triggers',
            root,
            workerResult.path,
            jsonEncode(configKey),
            if (buildWorkspace) 'true',
          ], workerResult);
          usedWorker = parsed != null;
          return parsed;
        } on ProcessException {
          return null;
        }
      },
      helper: () async {
        final helper = await Isolate.resolvePackageUri(
          Uri.parse(
            'package:build_runner_accelerator/src/manifest/trigger_worker.dart',
          ),
        );
        final config = _findPackageConfigPath(root);
        if (helper == null || config == null) return null;
        return run(
          Platform.resolvedExecutable,
          [
            '--packages=$config',
            helper.toFilePath(),
            root,
            sourceResult.path,
            jsonEncode(configKey),
            if (buildWorkspace) 'true',
          ],
          sourceResult,
          timeout: _sourceTriggerTimeout,
        );
      },
    );
    if (fullMetricsEnabled) {
      stderr.writeln(
        'Dart manifest triggers: executor=${usedWorker ? 'worker-aot' : 'source'}',
      );
    }
    return parsed;
  } finally {
    await temporary.delete(recursive: true);
  }
}

/// Accept only a complete response from a successful process, or a recognized
/// deterministic parser error even when the process exits unsuccessfully.
Future<ManifestTriggers?> runManifestTriggerProcess(
  String command,
  List<String> arguments, {
  required String root,
  required File result,
  Duration timeout = _factoryProbeTimeout,
}) async {
  if (result.existsSync()) await result.delete();
  final process = await Process.start(
    command,
    arguments,
    workingDirectory: root,
  );
  unawaited(process.stdout.drain<void>());
  unawaited(process.stderr.forEach(stderr.add).catchError((Object _) {}));
  final code = await waitForProbeExit(
    exitCode: process.exitCode,
    kill: process.kill,
    timeout: timeout,
  );
  if (code == null) {
    stderr.writeln(
      'Manifest trigger process timed out after ${timeout.inSeconds}s: $command',
    );
    return null;
  }
  if (!result.existsSync()) return null;
  try {
    final parsed = decodeManifestTriggers(await result.readAsString());
    return code == 0 ? parsed : null;
  } on FormatException {
    return null;
  } on FileSystemException {
    return null;
  }
}

/// Retry transport failures, but preserve deterministic parser errors.
Future<ManifestTriggers> resolveManifestTriggerAttempts({
  required Future<ManifestTriggers?> Function() worker,
  required Future<ManifestTriggers?> Function() helper,
}) async {
  return await worker() ??
      await helper() ??
      (throw StateError('Official build trigger parsing failed'));
}

/// Validate the complete response before accepting a worker attempt.
ManifestTriggers decodeManifestTriggers(String response) {
  final decoded = jsonDecode(response);
  if (decoded is! Map) throw const FormatException('Invalid trigger response');
  final error = decoded['error'];
  if (error is Map &&
      error['kind'] == 'unsupported-trigger-configuration' &&
      error['message'] is String) {
    throw StateError(error['message'] as String);
  }
  final digest = decoded['digest'];
  final triggers = decoded['triggers'];
  if (digest is! String || triggers is! Map) {
    throw const FormatException('Invalid trigger response');
  }
  final normalized = <String, List<ManifestTrigger>>{};
  for (final entry in triggers.entries) {
    if (entry.value is! List) {
      throw const FormatException('Invalid trigger mapping');
    }
    final values = <ManifestTrigger>[];
    for (final trigger in entry.value as List) {
      if (trigger is! Map ||
          (trigger['kind'] != 'import' && trigger['kind'] != 'annotation') ||
          trigger['value'] is! String) {
        throw const FormatException('Invalid trigger entry');
      }
      values.add(
        ManifestTrigger(
          kind: trigger['kind'] as String,
          value: trigger['value'] as String,
        ),
      );
    }
    normalized[entry.key as String] = values;
  }
  return ManifestTriggers(digest, normalized);
}
