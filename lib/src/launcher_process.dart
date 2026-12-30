import 'dart:async';
import 'dart:io';
import 'dart:isolate';

import 'package:path/path.dart' as p;

import 'release_downloader_codec.dart';

const _releaseDownloaderEntrypoint = 'release_downloader_entrypoint.dart';

abstract interface class FrontendReleaseInstaller {
  Future<String> ensureInstalled({
    required String cacheDirectory,
    required String baseUrl,
    required String version,
    required String target,
    required String binaryName,
    required String? dartBinary,
    required String workingDirectory,
  });
}

/// Runs the release downloader without adding its archive and crypto
/// dependencies to the launcher's normal startup path.
class LauncherReleaseInstaller implements FrontendReleaseInstaller {
  const LauncherReleaseInstaller({
    bool Function()? runsFromDartSource,
    Uri? isolateEntrypoint,
    Uri? processEntrypoint,
  }) : _runsFromDartSource = runsFromDartSource,
       _isolateEntrypoint = isolateEntrypoint,
       _processEntrypoint = processEntrypoint;

  final bool Function()? _runsFromDartSource;
  final Uri? _isolateEntrypoint;
  final Uri? _processEntrypoint;

  @override
  Future<String> ensureInstalled({
    required String cacheDirectory,
    required String baseUrl,
    required String version,
    required String target,
    required String binaryName,
    required String? dartBinary,
    required String workingDirectory,
  }) async {
    final request = ReleaseDownloaderRequest(
      cacheDirectory: cacheDirectory,
      baseUrl: baseUrl,
      version: version,
      target: target,
      binaryName: binaryName,
    );
    if (!(_runsFromDartSource ?? _launcherRunsFromDartSource)()) {
      return ensureInstalledInProcess(
        request,
        dartBinary: dartBinary,
        workingDirectory: workingDirectory,
        entrypoint: _processEntrypoint,
      );
    }
    try {
      return await ensureInstalledInSpawnedIsolate(
        request,
        entrypoint: _isolateEntrypoint,
      );
    } on _DownloaderSpawnFailure {
      return ensureInstalledInProcess(
        request,
        dartBinary: dartBinary,
        workingDirectory: workingDirectory,
        entrypoint: _processEntrypoint,
      );
    }
  }
}

class LauncherProcessRunner {
  const LauncherProcessRunner();

  Future<int> run(
    String executable,
    List<String> arguments,
    String workingDirectory,
  ) async {
    final process = await Process.start(
      executable,
      arguments,
      workingDirectory: workingDirectory,
      mode: ProcessStartMode.inheritStdio,
    );
    final subscriptions = <StreamSubscription<ProcessSignal>>[];
    ProcessSignal? interrupted;
    if (!Platform.isWindows) {
      for (final signal in [
        ProcessSignal.sigint,
        ProcessSignal.sigterm,
        ProcessSignal.sighup,
      ]) {
        subscriptions.add(
          signal.watch().listen((_) {
            interrupted ??= signal;
            process.kill(signal);
          }),
        );
      }
    }
    try {
      final code = await process.exitCode;
      if (interrupted != null) return 128 + interrupted!.signalNumber;
      return code < 0 ? 128 - code : code;
    } finally {
      for (final subscription in subscriptions) {
        await subscription.cancel();
      }
    }
  }
}

class _DownloaderSpawnFailure implements Exception {
  _DownloaderSpawnFailure(this.error);

  final Object error;
}

Future<String> ensureInstalledInSpawnedIsolate(
  ReleaseDownloaderRequest request, {
  Uri? entrypoint,
}) async {
  final downloaderEntrypoint = entrypoint ?? _findReleaseDownloaderEntrypoint();
  final responsePort = ReceivePort();
  final errorPort = ReceivePort();
  Isolate? downloaderIsolate;
  try {
    try {
      downloaderIsolate = await Isolate.spawnUri(
        downloaderEntrypoint,
        request.toArguments(),
        responsePort.sendPort,
        errorsAreFatal: false,
        onError: errorPort.sendPort,
      );
    } on Object catch (error) {
      throw _DownloaderSpawnFailure(error);
    }
    final response =
        await Future.any<ReleaseDownloaderResponse>([
          responsePort.first.then(ReleaseDownloaderResponse.fromWire),
          errorPort.first.then(
            (error) => ReleaseDownloaderResponse.failure(
              'release downloader isolate failed: $error',
            ),
          ),
        ]).timeout(
          const Duration(minutes: 2),
          onTimeout: () => const ReleaseDownloaderResponse.failure(
            'release downloader isolate timed out',
          ),
        );
    return response.unwrapPath();
  } on TimeoutException {
    throw StateError('release downloader isolate timed out');
  } finally {
    downloaderIsolate?.kill(priority: Isolate.immediate);
    responsePort.close();
    errorPort.close();
  }
}

Future<String> ensureInstalledInProcess(
  ReleaseDownloaderRequest request, {
  required String? dartBinary,
  required String workingDirectory,
  Uri? entrypoint,
}) async {
  final downloaderEntrypoint = entrypoint ?? _findReleaseDownloaderEntrypoint();
  final packageConfig = Isolate.packageConfigSync;
  final arguments = <String>[
    '--suppress-analytics',
    'run',
    if (packageConfig != null && packageConfig.isScheme('file'))
      '--packages=${packageConfig.toFilePath()}',
    downloaderEntrypoint.toFilePath(),
    ...request.toArguments(),
  ];
  final result = await Process.run(
    dartBinary ?? 'dart',
    arguments,
    workingDirectory: workingDirectory,
  );
  if (result.exitCode != 0) {
    final stderr = result.stderr.toString().trim();
    final stdout = result.stdout.toString().trim();
    throw StateError(
      'release downloader process failed (${result.exitCode}): '
      '${stderr.isNotEmpty ? stderr : stdout}',
    );
  }
  final output = result.stdout.toString().trim();
  if (output.isEmpty) {
    throw StateError('release downloader process returned no result');
  }
  return decodeReleaseDownloaderResponse(output).unwrapPath();
}

ReleaseDownloaderResponse decodeReleaseDownloaderResponse(String output) =>
    ReleaseDownloaderResponse.decodeOutput(output);

bool _launcherRunsFromDartSource() {
  final script = Platform.script;
  return script.isScheme('file') && p.extension(script.toFilePath()) == '.dart';
}

Uri _findReleaseDownloaderEntrypoint() {
  final candidates = <String>[
    p.join(
      File.fromUri(Platform.script).absolute.parent.path,
      '..',
      'lib',
      'src',
      _releaseDownloaderEntrypoint,
    ),
    p.join(Directory.current.path, 'lib', 'src', _releaseDownloaderEntrypoint),
  ];
  for (final candidate in candidates) {
    final file = File(candidate);
    if (file.existsSync()) return file.absolute.uri;
  }
  try {
    final packageUri = Isolate.resolvePackageUriSync(
      Uri.parse(
        'package:build_runner_accelerator/src/$_releaseDownloaderEntrypoint',
      ),
    );
    if (packageUri != null) {
      final file = File.fromUri(packageUri);
      if (file.existsSync()) return file.absolute.uri;
    }
  } on Object {
    // A compiled or embedded launcher may not expose package resolution.
  }
  throw StateError(
    'release downloader entrypoint is unavailable; reinstall the package',
  );
}
