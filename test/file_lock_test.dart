import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:async/async.dart';
import 'package:build_runner_accelerator/src/file_lock.dart';
import 'package:test/test.dart';

void main() {
  late Directory dir;
  late Directory artifacts;
  late String script;
  final config = File('.dart_tool/package_config.json').absolute.path;
  final children = <Process>[];

  setUpAll(() async {
    artifacts = await Directory.systemTemp.createTemp('file-lock-helper-');
    script = '${artifacts.path}/helper.dill';
    final result = await Process.run(Platform.resolvedExecutable, [
      '--suppress-analytics',
      'compile',
      'kernel',
      '--packages=$config',
      '--output=$script',
      File('test/file_lock_process.dart').absolute.path,
    ]);
    expect(result.exitCode, 0, reason: '${result.stdout}\n${result.stderr}');
  });
  tearDownAll(() => artifacts.delete(recursive: true));

  setUp(() async {
    dir = await Directory.systemTemp.createTemp('file-lock-test-');
  });

  tearDown(() async {
    for (final process in children) {
      process.kill();
      await process.exitCode;
    }
    children.clear();
    await dir.delete(recursive: true);
  });

  Future<(Process, StreamQueue<String>)> start(String lockPath) async {
    final process = await Process.start(Platform.resolvedExecutable, [
      '--packages=$config',
      script,
      lockPath,
    ]);
    children.add(process);
    process.stderr.transform(utf8.decoder).listen((text) => fail(text));
    final output = StreamQueue(
      process.stdout.transform(utf8.decoder).transform(const LineSplitter()),
    );
    addTearDown(() => output.cancel());
    expect(await output.next.timeout(const Duration(seconds: 30)), 'ready');
    return (process, output);
  }

  Future<String> command(
    (Process, StreamQueue<String>) child,
    String cmd,
  ) async {
    child.$1.stdin.writeln(cmd);
    return child.$2.next.timeout(const Duration(seconds: 30));
  }

  test('rejects blocking lock modes with ArgumentError', () async {
    final file = File('${dir.path}/nested/test.lock');
    for (final mode in [FileLock.blockingShared, FileLock.blockingExclusive]) {
      await expectLater(
        acquireFileLock(file, mode: mode, timeout: Duration.zero),
        throwsArgumentError,
      );
    }
    // Parent directory creation still happens for valid modes.
    final handle = await acquireSharedFileLock(file, timeout: Duration.zero);
    expect(handle, isNotNull);
    await handle!.close();
  });

  test('shared locks are compatible across processes', () async {
    final lockPath = '${dir.path}/shared.lock';
    final a = await start(lockPath);
    final b = await start(lockPath);
    expect(await command(a, 'lock shared 0'), 'acquired');
    expect(await command(b, 'lock shared 0'), 'acquired');
    // Parent can also hold a shared lock at the same time.
    final parent = await acquireSharedFileLock(
      File(lockPath),
      timeout: Duration.zero,
    );
    expect(parent, isNotNull);
    await parent!.close();
    expect(await command(a, 'unlock'), 'unlocked');
    expect(await command(b, 'unlock'), 'unlocked');
  });

  test(
    'shared and exclusive locks exclude each other in both directions',
    () async {
      final lockPath = '${dir.path}/exclude.lock';
      final holder = await start(lockPath);
      final contender = await start(lockPath);

      // Shared blocks exclusive.
      expect(await command(holder, 'lock shared 0'), 'acquired');
      expect(await command(contender, 'lock exclusive 0'), 'timeout');
      expect(await command(holder, 'unlock'), 'unlocked');
      expect(await command(contender, 'lock exclusive 0'), 'acquired');

      // Exclusive blocks both shared and exclusive.
      expect(await command(holder, 'lock shared 0'), 'timeout');
      expect(await command(holder, 'lock exclusive 0'), 'timeout');
      expect(await command(contender, 'unlock'), 'unlocked');
      expect(await command(holder, 'lock shared 0'), 'acquired');
      expect(await command(holder, 'unlock'), 'unlocked');
    },
  );

  test('zero timeout makes a single attempt without sleeping', () async {
    final lockPath = '${dir.path}/zero.lock';
    final holder = await start(lockPath);
    expect(await command(holder, 'lock exclusive 0'), 'acquired');

    var retryCalls = 0;
    for (final mode in [FileLock.shared, FileLock.exclusive]) {
      final sw = Stopwatch()..start();
      final handle = await acquireFileLock(
        File(lockPath),
        mode: mode,
        timeout: Duration.zero,
        retryDelay: (_) {
          retryCalls++;
          return const Duration(seconds: 5);
        },
      );
      sw.stop();
      expect(handle, isNull);
      expect(retryCalls, 0);
      expect(sw.elapsedMilliseconds, lessThan(200));
    }

    expect(await command(holder, 'unlock'), 'unlocked');
  });

  test(
    'timeout returns null, throwOnTimeout throws, and deadline is not grossly overslept',
    () async {
      final lockPath = '${dir.path}/timeout.lock';
      final holder = await start(lockPath);
      expect(await command(holder, 'lock exclusive 0'), 'acquired');

      // Large retryDelay must be clamped to remaining time before timeout.
      const timeout = Duration(milliseconds: 50);
      const hugeDelay = Duration(seconds: 5);

      for (final mode in [FileLock.shared, FileLock.exclusive]) {
        final sw = Stopwatch()..start();
        final handle = await acquireFileLock(
          File(lockPath),
          mode: mode,
          timeout: timeout,
          retryDelay: (_) => hugeDelay,
        );
        sw.stop();
        expect(handle, isNull);
        expect(sw.elapsedMilliseconds, greaterThanOrEqualTo(35));
        expect(sw.elapsedMilliseconds, lessThan(500));
      }

      final sw = Stopwatch()..start();
      await expectLater(
        acquireExclusiveFileLock(
          File(lockPath),
          timeout: timeout,
          retryDelay: (_) => hugeDelay,
          throwOnTimeout: true,
        ),
        throwsA(isA<TimeoutException>()),
      );
      sw.stop();
      expect(sw.elapsedMilliseconds, greaterThanOrEqualTo(35));
      expect(sw.elapsedMilliseconds, lessThan(500));

      expect(await command(holder, 'unlock'), 'unlocked');
    },
  );

  test('no new attempt starts after the deadline expires', () async {
    final lockPath = '${dir.path}/expired.lock';
    final releaseRequest = File('${dir.path}/release-request');
    final released = File('${dir.path}/released');
    final holder = await start(lockPath);
    // The holder keeps the lock until the retry callback below asks for
    // the release via marker files, so the first attempt always fails
    // regardless of how long this process stalls before making it.
    expect(
      await command(
        holder,
        'lock-until-release-file ${releaseRequest.path} ${released.path}',
      ),
      'acquired',
    );

    // The retry callback releases the holder, then blocks this isolate
    // past the 50ms deadline, simulating a badly delayed wakeup. The next
    // attempt must not start even though the lock is now free.
    var blocked = false;
    final handle = await acquireExclusiveFileLock(
      File(lockPath),
      timeout: const Duration(milliseconds: 50),
      retryDelay: (_) {
        if (!blocked) {
          blocked = true;
          releaseRequest.createSync();
          final wait = Stopwatch()..start();
          while (!released.existsSync()) {
            if (wait.elapsed > const Duration(seconds: 10)) {
              throw StateError('holder did not release the lock');
            }
            sleep(const Duration(milliseconds: 5));
          }
          sleep(const Duration(milliseconds: 300));
        }
        return Duration.zero;
      },
    );
    expect(blocked, isTrue);
    expect(handle, isNull);

    // The lock really is free afterwards.
    final after = await acquireExclusiveFileLock(
      File(lockPath),
      timeout: Duration.zero,
    );
    expect(after, isNotNull);
    await after!.close();
  });
}
