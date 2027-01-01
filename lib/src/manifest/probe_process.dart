part of 'probe.dart';

const _factoryProbeCompileTimeout = Duration(minutes: 2);
const _factoryProbeTimeout = Duration(seconds: 30);
const _factoryProbeKillGracePeriod = Duration(seconds: 1);

/// Probe transport failures are distinct from valid but unsupported mappings.
class FactoryProbeFailure implements Exception {
  FactoryProbeFailure(
    this.kind,
    this.reason,
    Iterable<FactoryProbeRequest> requests, {
    this.stderrTail = '',
  }) : context = requests
           .map(
             (request) =>
                 '${request.id} (${request.definition.key}: '
                 '${request.definition.factories.join(', ')})',
           )
           .join('; ');

  final String kind;
  final String reason;
  final String context;
  final String stderrTail;

  @override
  String toString() =>
      'Factory probe $kind: $reason; $context'
      '${stderrTail.isEmpty ? '' : '\nstderr (tail):\n$stderrTail'}';
}

/// Drain both pipes concurrently, retain only a bounded stderr tail, and never
/// accept a timeout's late result. Live and cached mapping validation remain
/// separate: an incomplete live response must fail instead of publishing a
/// manifest with timing-dependent optional runtime metadata.
Future<String> runFactoryProbeProcess(
  String command,
  List<String> arguments, {
  required String root,
  required File result,
  required List<FactoryProbeRequest> requests,
  Duration timeout = _factoryProbeTimeout,
  File? started,
  Duration startupTimeout = _factoryProbeTimeout,
  bool validateMappings = true,
  String phase = 'factory',
}) async {
  const stderrLimit = 8192;
  var tail = <int>[];
  var activePhase = started == null ? phase : 'startup';
  FactoryProbeFailure failure(String kind, String reason) =>
      FactoryProbeFailure(
        kind,
        '$activePhase: $reason',
        requests,
        stderrTail: utf8.decode(tail, allowMalformed: true),
      );
  if (result.existsSync()) await result.delete();
  if (started != null && started.existsSync()) await started.delete();
  final timer = Stopwatch()..start();
  final Process process;
  try {
    process = await Process.start(command, arguments, workingDirectory: root);
  } on ProcessException catch (error) {
    throw failure('start failure', error.toString());
  }
  final stdoutDone = process.stdout.drain<void>();
  final stderrDone = process.stderr.forEach((chunk) {
    tail = [...tail, ...chunk];
    if (tail.length > stderrLimit)
      tail = tail.sublist(tail.length - stderrLimit);
  });
  Future<int> execution() async {
    if (started != null) {
      // Source main marks the boundary before instantiating any factory.
      int? exited;
      unawaited(
        process.exitCode.then((code) {
          exited = code;
        }),
      );
      final startup = Stopwatch()..start();
      while (!started.existsSync()) {
        if (startup.elapsed >= startupTimeout)
          throw TimeoutException('probe startup exceeded $startupTimeout');
        if (exited != null) return exited!;
        await Future<void>.delayed(const Duration(milliseconds: 10));
      }
      _probeMetric('startup', startup.elapsed);
      activePhase = 'factory';
      final factory = Stopwatch()..start();
      try {
        return await process.exitCode.timeout(timeout);
      } finally {
        _probeMetric('factory', factory.elapsed);
      }
    }
    return process.exitCode;
  }

  // The outer startup deadline includes the inner factory deadline; after the
  // marker each phase still has its own bound, without sharing a 30s budget.
  final code = await waitForProbeExit(
    exitCode: execution(),
    terminated: process.exitCode,
    kill: () {
      process.kill();
    },
    forceKill: () {
      process.kill(ProcessSignal.sigkill);
    },
    timeout: started == null ? timeout : startupTimeout + timeout,
  );
  if (started == null) _probeMetric(phase, timer.elapsed);
  // Descendants can inherit a pipe. Do not let EOF defeat the process timeout.
  await Future.wait([
    stdoutDone,
    stderrDone,
  ]).timeout(_factoryProbeKillGracePeriod, onTimeout: () => <void>[]);
  if (code == null) throw failure('timeout', 'deadline exceeded');
  if (code != 0) throw failure('nonzero exit', 'exit code $code');
  if (!result.existsSync()) throw failure('missing result', result.path);
  if (!validateMappings) return result.path;
  final String response;
  try {
    response = await result.readAsString();
    final decoded = decodeFactoryProbeResult(jsonDecode(response), requests);
    if (!_coversAllProbeableRequests(decoded, requests)) {
      throw const FormatException('missing or invalid factory entries');
    }
  } on FormatException catch (error) {
    throw failure('malformed response', error.toString());
  } on FileSystemException catch (error) {
    throw failure('result read failure', error.toString());
  }
  return response;
}

void _probeMetric(String phase, Duration elapsed, {String? cache}) {
  if (fullMetricsEnabled) {
    stderr.writeln(
      'Dart manifest probe: phase=$phase elapsed_ms=${elapsed.inMilliseconds}'
      '${cache == null ? '' : ' cache=$cache'}',
    );
  }
}

/// Compile separately from factory execution. Publish only a successful kernel;
/// a response failure never populates the mapping cache.
Future<void> compileFactoryProbeKernel({
  required String root,
  required String packageConfig,
  required File source,
  required File kernel,
  required List<FactoryProbeRequest> requests,
  File? cachedKernel,
  Duration timeout = _factoryProbeCompileTimeout,
}) async {
  final timer = Stopwatch()..start();
  if (cachedKernel != null && cachedKernel.existsSync()) {
    try {
      await cachedKernel.copy(kernel.path);
      _probeMetric('compile', timer.elapsed, cache: 'hit');
      return;
    } on FileSystemException {
      // A cache read failure is a miss.
    }
  }
  await runFactoryProbeProcess(
    Platform.resolvedExecutable,
    [
      'compile',
      'kernel',
      '--packages=$packageConfig',
      '-o',
      kernel.path,
      source.path,
    ],
    root: root,
    result: kernel,
    requests: requests,
    timeout: timeout,
    validateMappings: false,
    phase: 'compile',
  );
  if (cachedKernel != null) {
    File? pending;
    try {
      await cachedKernel.parent.create(recursive: true);
      pending = File(
        '${cachedKernel.path}.$pid.${DateTime.now().microsecondsSinceEpoch}.tmp',
      );
      await kernel.copy(pending.path);
      await pending.rename(cachedKernel.path);
    } on FileSystemException {
      // Cache publication is best effort and never exposes a partial kernel.
    } finally {
      try {
        if (pending != null && pending.existsSync()) await pending.delete();
      } on FileSystemException {
        // Best effort cleanup.
      }
    }
  }
}

typedef EarlyWorkerCommand = ({
  String executable,
  List<String> arguments,
  String kind,
});

Future<EarlyWorkerCommand?> _earlyWorkerCommand(
  String root,
  String workerEntrypoint,
) async {
  final readiness =
      Platform.environment['BUILD_RUNNER_ACCELERATOR_MANIFEST_WORKER_READY'];
  if (readiness == null || !File(workerEntrypoint).existsSync()) return null;
  return waitForEarlyWorker(
    readiness,
    workerEntrypoint,
    packageConfig: compilerPackageConfigPath(root),
  );
}

const _earlyWorkerPollBackoff = <Duration>[
  Duration(milliseconds: 5),
  Duration(milliseconds: 10),
  Duration(milliseconds: 20),
  Duration(milliseconds: 50),
];

/// Returns the next backoff delay for [attempt], capped to [remaining].
Duration earlyWorkerPollDelay(int attempt, Duration remaining) {
  final delay = attempt < _earlyWorkerPollBackoff.length
      ? _earlyWorkerPollBackoff[attempt]
      : _earlyWorkerPollBackoff.last;
  return delay < remaining ? delay : remaining;
}

/// An invocation-local readiness marker is useful only for identical inputs.
/// Waiting for compilation is bounded separately from factory execution.
Future<EarlyWorkerCommand?> waitForEarlyWorker(
  String readinessPath,
  String workerEntrypoint, {
  String? packageConfig,
  Duration timeout = const Duration(seconds: 90),
}) async {
  final timer = Stopwatch()..start();
  var attempt = 0;
  while (true) {
    try {
      final ready = jsonDecode(await File(readinessPath).readAsString());
      if (ready is! Map) return null;
      if (ready['state'] == 'ready') {
        final path = ready['path'];
        if (path is! String ||
            !File(path).existsSync() ||
            ready['source'] != await File(workerEntrypoint).readAsString()) {
          return null;
        }
        if (ready['kind'] == 'aot') {
          return (executable: path, arguments: const <String>[], kind: 'aot');
        }
        if (ready['kind'] == 'kernel' &&
            packageConfig != null &&
            ready['package_config'] == packageConfig &&
            ready['package_config_source'] ==
                await File(packageConfig).readAsString()) {
          return (
            executable: Platform.resolvedExecutable,
            arguments: ['--packages=$packageConfig', path],
            kind: 'kernel',
          );
        }
        return null;
      }
      if (ready['state'] != 'pending') return null;
    } on Object {
      return null;
    }
    final remaining = timeout - timer.elapsed;
    if (remaining <= Duration.zero) return null;
    await Future<void>.delayed(earlyWorkerPollDelay(attempt++, remaining));
  }
}

Future<String?> _probeWithWorker(
  String root,
  EarlyWorkerCommand worker,
  List<FactoryProbeRequest> requests,
  Directory temporary,
) async {
  // Keep attempts separate if a timed-out child ignores termination.
  final resultFile = File(p.join(temporary.path, 'worker-result.json'));
  try {
    final input = File(p.join(temporary.path, 'requests.json'));
    await input.writeAsString(
      jsonEncode([
        for (final request in requests.where(isProbeableRequest))
          <String, dynamic>{
            'id': request.id,
            'options': request.options,
            'is_root': request.isRoot,
            'post_process': request.definition.isPostProcess,
            'factories': request.definition.isPostProcess
                ? [
                    {
                      'id': request.definition.key,
                      'name': request.definition.postProcess!.builderFactory,
                    },
                  ]
                : [
                    for (
                      var i = 0;
                      i < request.definition.normal!.builderFactories.length;
                      i++
                    )
                      {
                        'id': manifestFactoryId(
                          request.definition.key,
                          i,
                          request.definition.normal!.builderFactories.length,
                        ),
                        'name': request.definition.normal!.builderFactories[i],
                      },
                  ],
          },
      ]),
    );
    final text = await runFactoryProbeProcess(
      worker.executable,
      [...worker.arguments, '--factory-probe', input.path, resultFile.path],
      root: root,
      result: resultFile,
      requests: requests,
    );
    if (fullMetricsEnabled) {
      stderr.writeln('Dart manifest probe: executor=worker-${worker.kind}');
    }
    return text;
  } finally {
    // A failed executable must not leave a result for the source retry to read.
    try {
      if (resultFile.existsSync()) await resultFile.delete();
    } on Object {
      // Cleanup must not prevent the source retry.
    }
  }
}

/// Waits for a probe process without allowing it to block manifest generation
/// indefinitely. A null result means that the process exceeded its timeout.
Future<int?> waitForProbeExit({
  required Future<int> exitCode,
  required void Function() kill,
  Future<int>? terminated,
  void Function()? forceKill,
  Duration timeout = _factoryProbeTimeout,
  Duration killGracePeriod = _factoryProbeKillGracePeriod,
}) async {
  try {
    return await exitCode.timeout(timeout);
  } on TimeoutException {
    kill();
    try {
      await (terminated ?? exitCode).timeout(killGracePeriod);
    } on TimeoutException {
      forceKill?.call();
      // Do not wait indefinitely for an unresponsive child after escalation.
      try {
        await (terminated ?? exitCode).timeout(killGracePeriod);
      } on TimeoutException {
        // The probe still must not keep manifest generation blocked.
      }
    }
    return null;
  }
}
