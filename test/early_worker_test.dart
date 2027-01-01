import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:build_runner_accelerator/src/manifest/probe.dart';
import 'package:test/test.dart';

void main() {
  late Directory temporary;
  late File source, marker, executable;
  setUp(() {
    temporary = Directory.systemTemp.createTempSync('early-worker-');
    source = File('${temporary.path}/worker.dart')..writeAsStringSync('worker');
    executable = File('${temporary.path}/worker')
      ..writeAsStringSync('executable');
    marker = File('${temporary.path}/ready.json');
  });
  tearDown(() => temporary.deleteSync(recursive: true));

  void ready({String kind = 'aot', File? config}) {
    // Match the real publisher: readers must see complete pending/ready JSON,
    // never a truncated file while an asynchronous read is in flight.
    final next = File('${marker.path}.tmp')
      ..writeAsStringSync(
        jsonEncode({
          'state': 'ready',
          'source': 'worker',
          'path': executable.path,
          'kind': kind,
          if (config != null) 'package_config': config.path,
          if (config != null)
            'package_config_source': config.readAsStringSync(),
        }),
      );
    next.renameSync(marker.path);
  }

  test(
    'waits for the invocation marker then checks exact source contents',
    () async {
      marker.writeAsStringSync('{"state":"pending"}');
      final timer = Timer(const Duration(milliseconds: 10), ready);
      try {
        expect(
          (await waitForEarlyWorker(marker.path, source.path))?.executable,
          executable.path,
        );
      } finally {
        timer.cancel();
      }
      final timestamp = source.lastModifiedSync();
      source.writeAsStringSync('different');
      source.setLastModifiedSync(timestamp);
      expect(await waitForEarlyWorker(marker.path, source.path), isNull);
    },
  );

  test('declines malformed, unavailable and missing artifacts', () async {
    for (final contents in ['bad JSON', '[]', '{"state":"unavailable"}']) {
      marker.writeAsStringSync(contents);
      expect(await waitForEarlyWorker(marker.path, source.path), isNull);
    }
    ready();
    executable.deleteSync();
    expect(await waitForEarlyWorker(marker.path, source.path), isNull);
    marker.deleteSync();
    expect(await waitForEarlyWorker(marker.path, source.path), isNull);
  });

  test(
    'launches a kernel only with the package configuration it used',
    () async {
      final config = File('${temporary.path}/package_config.json')
        ..writeAsStringSync('original');
      ready(kind: 'kernel', config: config);
      final command = await waitForEarlyWorker(
        marker.path,
        source.path,
        packageConfig: config.path,
      );
      expect(command?.kind, 'kernel');
      expect(command?.executable, Platform.resolvedExecutable);
      expect(command?.arguments, [
        '--packages=${config.path}',
        executable.path,
      ]);

      config.writeAsStringSync('changed');
      expect(
        await waitForEarlyWorker(
          marker.path,
          source.path,
          packageConfig: config.path,
        ),
        isNull,
      );
    },
  );

  test('never waits indefinitely for compilation readiness', () async {
    marker.writeAsStringSync('{"state":"pending"}');
    expect(
      await waitForEarlyWorker(
        marker.path,
        source.path,
        timeout: Duration.zero,
      ),
      isNull,
    );
  });

  test('poll backoff follows 5/10/20/50ms schedule and caps to remaining', () {
    const generous = Duration(seconds: 10);
    expect(earlyWorkerPollDelay(0, generous), const Duration(milliseconds: 5));
    expect(earlyWorkerPollDelay(1, generous), const Duration(milliseconds: 10));
    expect(earlyWorkerPollDelay(2, generous), const Duration(milliseconds: 20));
    expect(earlyWorkerPollDelay(3, generous), const Duration(milliseconds: 50));
    expect(earlyWorkerPollDelay(4, generous), const Duration(milliseconds: 50));
    expect(
      earlyWorkerPollDelay(10, generous),
      const Duration(milliseconds: 50),
    );
    expect(
      earlyWorkerPollDelay(3, const Duration(milliseconds: 12)),
      const Duration(milliseconds: 12),
    );
    expect(
      earlyWorkerPollDelay(0, const Duration(milliseconds: 3)),
      const Duration(milliseconds: 3),
    );
  });

  test(
    'observes pending-to-ready transition and respects short timeout',
    () async {
      marker.writeAsStringSync('{"state":"pending"}');
      final timer = Timer(const Duration(milliseconds: 12), ready);
      try {
        final command = await waitForEarlyWorker(
          marker.path,
          source.path,
          timeout: const Duration(seconds: 2),
        );
        expect(command?.executable, executable.path);
      } finally {
        timer.cancel();
      }

      marker.writeAsStringSync('{"state":"pending"}');
      expect(
        await waitForEarlyWorker(
          marker.path,
          source.path,
          timeout: const Duration(milliseconds: 18),
        ),
        isNull,
      );
    },
  );
}
