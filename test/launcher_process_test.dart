import 'dart:convert';
import 'dart:io';

import 'package:build_runner_accelerator/src/launcher_process.dart';
import 'package:build_runner_accelerator/src/release_cache_metadata.dart';
import 'package:build_runner_accelerator/src/release_downloader_codec.dart';
import 'package:crypto/crypto.dart' as crypto;
import 'package:path/path.dart' as p;
import 'package:test/test.dart';

const _archiveSha256 =
    'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';

void main() {
  final entrypoint = File(
    'lib/src/release_downloader_entrypoint.dart',
  ).absolute.uri;

  group('ReleaseDownloaderRequest', () {
    test('round-trips positional arguments in exact order', () {
      const request = ReleaseDownloaderRequest(
        cacheDirectory: '/tmp/cache',
        baseUrl: 'https://example.com/releases',
        version: '0.24.0',
        target: 'linux-x64',
        binaryName: 'build_runner_accelerator',
      );

      final arguments = request.toArguments();
      expect(arguments, <String>[
        '/tmp/cache',
        'https://example.com/releases',
        '0.24.0',
        'linux-x64',
        'build_runner_accelerator',
      ]);
      expect(ReleaseDownloaderRequest.tryFromArguments(arguments), request);
      expect(ReleaseDownloaderRequest.fromArguments(arguments), request);
    });

    test('rejects invalid argument counts', () {
      for (final invalid in const <List<String>>[
        <String>[],
        <String>['a', 'b', 'c', 'd'],
        <String>['a', 'b', 'c', 'd', 'e', 'f'],
      ]) {
        expect(ReleaseDownloaderRequest.tryFromArguments(invalid), isNull);
        expect(
          () => ReleaseDownloaderRequest.fromArguments(invalid),
          throwsA(
            isA<FormatException>().having(
              (error) => error.message,
              'message',
              invalidReleaseDownloaderInvocationMessage,
            ),
          ),
        );
      }
    });
  });

  group('ReleaseDownloaderResponse', () {
    test('decodes a valid release downloader response', () {
      final response = decodeReleaseDownloaderResponse(
        '{"ok":true,"path":"frontend"}',
      );
      expect(response, const ReleaseDownloaderResponse.success('frontend'));
      expect(response.toWire(), {'ok': true, 'path': 'frontend'});
      expect(response.unwrapPath(), 'frontend');
    });

    test('round-trips success and failure wire maps and JSON output', () {
      const success = ReleaseDownloaderResponse.success('/tmp/frontend');
      expect(success.toWire(), {'ok': true, 'path': '/tmp/frontend'});
      expect(ReleaseDownloaderResponse.fromWire(success.toWire()), success);
      expect(
        decodeReleaseDownloaderResponse(
          'debug line\n${success.encodeJson()}\n',
        ),
        success,
      );

      const failureWithoutStack = ReleaseDownloaderResponse.failure(
        'invalid release downloader invocation',
      );
      expect(failureWithoutStack.toWire(), {
        'ok': false,
        'error': 'invalid release downloader invocation',
      });
      expect(failureWithoutStack.toWire().containsKey('stack'), isFalse);
      expect(
        ReleaseDownloaderResponse.fromWire(failureWithoutStack.toWire()),
        failureWithoutStack,
      );
      expect(
        () => failureWithoutStack.unwrapPath(),
        throwsA(
          isA<StateError>().having(
            (error) => error.message,
            'message',
            'release artifact download failed: '
                'invalid release downloader invocation',
          ),
        ),
      );

      const failureWithStack = ReleaseDownloaderResponse.failure(
        'download error',
        stack: '#0 main',
      );
      expect(failureWithStack.toWire(), {
        'ok': false,
        'error': 'download error',
        'stack': '#0 main',
      });
      expect(
        decodeReleaseDownloaderResponse(failureWithStack.encodeJson()),
        failureWithStack,
      );
      expect(
        () => failureWithStack.unwrapPath(),
        throwsA(
          isA<StateError>().having(
            (error) => error.message,
            'message',
            'release artifact download failed: download error\n#0 main',
          ),
        ),
      );
    });

    test('normalizes malformed release downloader output to StateError', () {
      expect(
        () => decodeReleaseDownloaderResponse('debug output\nnot json'),
        throwsA(
          isA<StateError>().having(
            (error) => error.message,
            'message',
            allOf(contains('debug output'), contains('not json')),
          ),
        ),
      );
    });

    test(
      'normalizes malformed wire payloads to download failure StateError',
      () {
        for (final payload in <Object?>[
          null,
          'unexpected',
          <String, Object>{'ok': true},
          <String, Object>{'ok': true, 'path': 123},
        ]) {
          final response = ReleaseDownloaderResponse.fromWire(payload);
          expect(response.ok, isFalse);
          expect(
            () => response.unwrapPath(),
            throwsA(
              isA<StateError>().having(
                (error) => error.message,
                'message',
                startsWith('release artifact download failed: '),
              ),
            ),
          );
        }
      },
    );
  });

  group('transport round-trips', () {
    late Directory cacheDirectory;
    late String cachedBinaryPath;

    setUp(() async {
      cacheDirectory = await Directory.systemTemp.createTemp(
        'launcher-process-test-',
      );
      cachedBinaryPath = await _writeCachedBinary(
        cacheDirectory: cacheDirectory.path,
        version: '0.24.0',
        target: 'linux-x64',
        binaryName: 'build_runner_accelerator',
      );
    });

    tearDown(() => cacheDirectory.delete(recursive: true));

    ReleaseDownloaderRequest validRequest({
      String baseUrl = 'https://example.com/releases',
    }) => ReleaseDownloaderRequest(
      cacheDirectory: cacheDirectory.path,
      baseUrl: baseUrl,
      version: '0.24.0',
      target: 'linux-x64',
      binaryName: 'build_runner_accelerator',
    );

    test(
      'round-trips a request and response over the isolate transport',
      () async {
        final path = await ensureInstalledInSpawnedIsolate(
          validRequest(),
          entrypoint: entrypoint,
        );
        expect(path, cachedBinaryPath);
      },
    );

    test(
      'round-trips a request and response over the subprocess transport',
      () async {
        final path = await ensureInstalledInProcess(
          validRequest(),
          dartBinary: Platform.resolvedExecutable,
          workingDirectory: Directory.current.path,
          entrypoint: entrypoint,
        );
        expect(path, cachedBinaryPath);
      },
    );

    test('surfaces downloader failures from the isolate transport', () async {
      await expectLater(
        ensureInstalledInSpawnedIsolate(
          validRequest(baseUrl: 'http://example.com/releases'),
          entrypoint: entrypoint,
        ),
        throwsA(
          isA<StateError>().having(
            (error) => error.message,
            'message',
            allOf(
              contains('release artifact download failed:'),
              contains('must use HTTPS'),
            ),
          ),
        ),
      );
    });

    test(
      'surfaces downloader failures from the subprocess transport',
      () async {
        await expectLater(
          ensureInstalledInProcess(
            validRequest(baseUrl: 'http://example.com/releases'),
            dartBinary: Platform.resolvedExecutable,
            workingDirectory: Directory.current.path,
            entrypoint: entrypoint,
          ),
          throwsA(
            isA<StateError>().having(
              (error) => error.message,
              'message',
              allOf(
                contains('release downloader process failed (1):'),
                contains('must use HTTPS'),
              ),
            ),
          ),
        );
      },
    );

    test('falls back to subprocess when isolate spawn fails', () async {
      final missingEntrypoint = File(
        p.join(cacheDirectory.path, 'missing_entrypoint.dart'),
      ).absolute.uri;
      final installer = LauncherReleaseInstaller(
        runsFromDartSource: () => true,
        isolateEntrypoint: missingEntrypoint,
        processEntrypoint: entrypoint,
      );

      final path = await installer.ensureInstalled(
        cacheDirectory: cacheDirectory.path,
        baseUrl: 'https://example.com/releases',
        version: '0.24.0',
        target: 'linux-x64',
        binaryName: 'build_runner_accelerator',
        dartBinary: Platform.resolvedExecutable,
        workingDirectory: Directory.current.path,
      );
      expect(path, cachedBinaryPath);
    });

    test(
      'does not fall back to subprocess when the spawned isolate reports failure',
      () async {
        final installer = LauncherReleaseInstaller(
          runsFromDartSource: () => true,
          isolateEntrypoint: entrypoint,
          processEntrypoint: entrypoint,
        );

        await expectLater(
          installer.ensureInstalled(
            cacheDirectory: cacheDirectory.path,
            baseUrl: 'http://example.com/releases',
            version: '0.24.0',
            target: 'linux-x64',
            binaryName: 'build_runner_accelerator',
            dartBinary: p.join(cacheDirectory.path, 'missing-dart-binary'),
            workingDirectory: Directory.current.path,
          ),
          throwsA(
            isA<StateError>().having(
              (error) => error.message,
              'message',
              allOf(
                contains('release artifact download failed:'),
                contains('must use HTTPS'),
              ),
            ),
          ),
        );
      },
    );
  });
}

Future<String> _writeCachedBinary({
  required String cacheDirectory,
  required String version,
  required String target,
  required String binaryName,
}) async {
  final targetDirectory = Directory(p.join(cacheDirectory, version, target));
  await targetDirectory.create(recursive: true);
  final binaryBytes = utf8.encode('native frontend test binary\n');
  final binary = File(p.join(targetDirectory.path, binaryName));
  await binary.writeAsBytes(binaryBytes);
  final metadata = File(
    p.join(targetDirectory.path, releaseCacheMetadataFilename),
  );
  await metadata.writeAsString(
    jsonEncode(<String, Object>{
      'schema_version': 1,
      'package_version': version,
      'target': target,
      'binary': binaryName,
      'archive': ReleaseCacheMetadata.archiveFilename(target),
      'archive_size': 1,
      'archive_sha256': _archiveSha256,
      'binary_sha256': crypto.sha256.convert(binaryBytes).toString(),
    }),
  );
  return binary.absolute.path;
}
