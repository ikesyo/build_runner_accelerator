import 'dart:convert';
import 'dart:io';
import 'dart:isolate';

import 'package:build_runner_accelerator/src/release_cache_metadata.dart';
import 'package:build_runner_accelerator/src/release_downloader_codec.dart';
import 'package:crypto/crypto.dart' as crypto;
import 'package:path/path.dart' as p;
import 'package:test/test.dart';

const _archiveSha256 =
    'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';

void main() {
  final entrypointFile = File(
    'lib/src/release_downloader_entrypoint.dart',
  ).absolute;

  Future<ProcessResult> runSubprocess(List<String> arguments) => Process.run(
    Platform.resolvedExecutable,
    ['--suppress-analytics', 'run', entrypointFile.path, ...arguments],
    workingDirectory: Directory.current.path,
  );

  Future<Object?> runIsolate(List<String> arguments) async {
    final responsePort = ReceivePort();
    Isolate? isolate;
    try {
      isolate = await Isolate.spawnUri(
        entrypointFile.uri,
        arguments,
        responsePort.sendPort,
      );
      return await responsePort.first.timeout(const Duration(seconds: 30));
    } finally {
      isolate?.kill(priority: Isolate.immediate);
      responsePort.close();
    }
  }

  test(
    'release downloader entrypoint rejects invalid arguments over subprocess',
    () async {
      const invalidCases = <List<String>>[
        <String>[],
        <String>['cache', 'https://example.com', '0.24.0', 'linux-x64'],
        <String>[
          'cache',
          'https://example.com',
          '0.24.0',
          'linux-x64',
          'a',
          'b',
        ],
      ];
      final results = await Future.wait(invalidCases.map(runSubprocess));
      for (final result in results) {
        expect(result.exitCode, 1);
        expect(result.stderr, isEmpty);
        final decoded = jsonDecode(result.stdout.toString().trim());
        expect(decoded, {
          'ok': false,
          'error': invalidReleaseDownloaderInvocationMessage,
        });
        expect(
          ReleaseDownloaderResponse.decodeOutput(result.stdout.toString()),
          const ReleaseDownloaderResponse.failure(
            invalidReleaseDownloaderInvocationMessage,
          ),
        );
      }
    },
  );

  test(
    'release downloader entrypoint rejects invalid arguments over isolate',
    () async {
      for (final invalid in const <List<String>>[
        <String>[],
        <String>['cache', 'https://example.com', '0.24.0', 'linux-x64'],
        <String>[
          'cache',
          'https://example.com',
          '0.24.0',
          'linux-x64',
          'a',
          'b',
        ],
      ]) {
        final raw = await runIsolate(invalid);

        expect(raw, {
          'ok': false,
          'error': invalidReleaseDownloaderInvocationMessage,
        });
        expect(
          ReleaseDownloaderResponse.fromWire(raw),
          const ReleaseDownloaderResponse.failure(
            invalidReleaseDownloaderInvocationMessage,
          ),
        );
      }
    },
  );

  group('valid request round-trips', () {
    late Directory cacheDirectory;
    late String cachedBinaryPath;
    late ReleaseDownloaderRequest request;

    setUp(() async {
      cacheDirectory = await Directory.systemTemp.createTemp(
        'release-downloader-entrypoint-test-',
      );
      final targetDirectory = Directory(
        p.join(cacheDirectory.path, '0.24.0', 'linux-x64'),
      );
      await targetDirectory.create(recursive: true);
      final binaryBytes = utf8.encode('native frontend test binary\n');
      final binary = File(
        p.join(targetDirectory.path, 'build_runner_accelerator'),
      );
      await binary.writeAsBytes(binaryBytes);
      cachedBinaryPath = binary.absolute.path;
      await File(
        p.join(targetDirectory.path, releaseCacheMetadataFilename),
      ).writeAsString(
        jsonEncode(<String, Object>{
          'schema_version': 1,
          'package_version': '0.24.0',
          'target': 'linux-x64',
          'binary': 'build_runner_accelerator',
          'archive': ReleaseCacheMetadata.archiveFilename('linux-x64'),
          'archive_size': 1,
          'archive_sha256': _archiveSha256,
          'binary_sha256': crypto.sha256.convert(binaryBytes).toString(),
        }),
      );
      request = ReleaseDownloaderRequest(
        cacheDirectory: cacheDirectory.path,
        baseUrl: 'https://example.com/releases',
        version: '0.24.0',
        target: 'linux-x64',
        binaryName: 'build_runner_accelerator',
      );
    });

    tearDown(() => cacheDirectory.delete(recursive: true));

    test('returns expected JSON and exit code 0 over subprocess', () async {
      final result = await runSubprocess(request.toArguments());

      expect(result.exitCode, 0, reason: '${result.stderr}');
      expect(result.stderr, isEmpty);
      expect(jsonDecode(result.stdout.toString().trim()), {
        'ok': true,
        'path': cachedBinaryPath,
      });
      expect(
        ReleaseDownloaderResponse.decodeOutput(result.stdout.toString()),
        ReleaseDownloaderResponse.success(cachedBinaryPath),
      );
    });

    test('returns expected wire map over isolate', () async {
      final raw = await runIsolate(request.toArguments());

      expect(raw, {'ok': true, 'path': cachedBinaryPath});
      expect(
        ReleaseDownloaderResponse.fromWire(raw),
        ReleaseDownloaderResponse.success(cachedBinaryPath),
      );
    });

    test(
      'returns failure JSON with stack and exit code 1 over subprocess',
      () async {
        final invalidUrlRequest = ReleaseDownloaderRequest(
          cacheDirectory: cacheDirectory.path,
          baseUrl: 'http://example.com/releases',
          version: '0.24.0',
          target: 'linux-x64',
          binaryName: 'build_runner_accelerator',
        );
        final result = await runSubprocess(invalidUrlRequest.toArguments());

        expect(result.exitCode, 1);
        expect(result.stderr, isEmpty);
        final response = ReleaseDownloaderResponse.decodeOutput(
          result.stdout.toString(),
        );
        expect(response.ok, isFalse);
        expect(response.error, contains('must use HTTPS'));
        expect(response.stack, isNotEmpty);
      },
    );

    test('returns failure wire map with stack over isolate', () async {
      final invalidUrlRequest = ReleaseDownloaderRequest(
        cacheDirectory: cacheDirectory.path,
        baseUrl: 'http://example.com/releases',
        version: '0.24.0',
        target: 'linux-x64',
        binaryName: 'build_runner_accelerator',
      );
      final raw = await runIsolate(invalidUrlRequest.toArguments());

      expect(raw, isA<Map>());
      final response = ReleaseDownloaderResponse.fromWire(raw);
      expect(response.ok, isFalse);
      expect(response.error, contains('must use HTTPS'));
      expect(response.stack, isNotEmpty);
    });
  });
}
