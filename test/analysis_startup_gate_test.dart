import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:async/async.dart';
import 'package:build_runner_accelerator/src/analysis_startup_gate.dart';
import 'package:build_runner_accelerator/src/packed_analysis_byte_store.dart';
import 'package:test/test.dart';

void main() {
  late Directory dir;
  late Directory artifacts;
  late String script;
  final config = File('.dart_tool/package_config.json').absolute.path;
  final children = <Process>[];

  setUpAll(() async {
    artifacts = await Directory.systemTemp.createTemp(
      'analysis-startup-helper-',
    );
    script = '${artifacts.path}/helper.dill';
    final result = await Process.run(Platform.resolvedExecutable, [
      '--suppress-analytics',
      'compile',
      'kernel',
      '--packages=$config',
      '--output=$script',
      File('test/analysis_startup_gate_process.dart').absolute.path,
    ]);
    expect(result.exitCode, 0, reason: '${result.stdout}\n${result.stderr}');
  });
  tearDownAll(() => artifacts.delete(recursive: true));
  setUp(() async {
    dir = await Directory.systemTemp.createTemp('analysis-startup-test-');
  });
  tearDown(() async {
    for (final process in children) {
      process.kill();
      await process.exitCode;
    }
    children.clear();
    await dir.delete(recursive: true);
  });

  Future<(Process, StreamQueue<String>)> start({
    bool timeout = false,
    bool fresh = false,
    (String, String)? barrier,
  }) async {
    final process = await Process.start(Platform.resolvedExecutable, [
      '--packages=$config',
      script,
      dir.path,
      if (timeout) 'timeout',
      if (fresh) 'fresh',
      if (barrier != null) 'barrier=${barrier.$1},${barrier.$2}',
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

  Future<void> command(
    (Process, StreamQueue<String>) child,
    String command,
    String expected,
  ) async {
    child.$1.stdin.writeln(command);
    expect(await child.$2.next.timeout(const Duration(seconds: 30)), expected);
  }

  test('waiters see published entries and then run concurrently', () async {
    final owner = await start();
    final waiters = [await start(), await start()];
    await command(owner, 'acquire', 'waiting');
    expect(await owner.$2.next, 'owner');
    await command(owner, 'write', 'written');
    // Even after some entries exist, wait for the owning action to finish.
    for (final waiter in waiters) {
      await command(waiter, 'acquire', 'waiting');
    }
    await Future<void>.delayed(const Duration(milliseconds: 100));
    for (final waiter in waiters) {
      expect(
        await waiter.$2.hasNext.timeout(
          const Duration(milliseconds: 50),
          onTimeout: () => false,
        ),
        isFalse,
      );
    }
    await command(owner, 'release', 'released');
    for (final waiter in waiters) {
      expect(await waiter.$2.next.timeout(const Duration(seconds: 30)), 'warm');
      await command(waiter, 'read', 'hit');
    }
    // Neither warm waiter holds the lock waiting for an action release.
    final later = await start();
    await command(later, 'acquire', 'waiting');
    expect(await later.$2.next, 'warm');
  });

  test('a waiter covered by the owner closure waits for it', () async {
    final owner = await start();
    final waiter = await start();
    await command(owner, 'acquire a,b,c,d,e,f,g,h,i,j', 'waiting');
    expect(await owner.$2.next, 'owner');
    // Nine of ten libraries are covered: exactly the wait threshold.
    await command(waiter, 'acquire a,b,c,d,e,f,g,h,i,x', 'waiting');
    expect(
      await waiter.$2.hasNext.timeout(
        const Duration(milliseconds: 200),
        onTimeout: () => false,
      ),
      isFalse,
    );
    await command(owner, 'write', 'written');
    await command(owner, 'release', 'released');
    expect(await waiter.$2.next.timeout(const Duration(seconds: 30)), 'warm');
    await command(waiter, 'read', 'hit');
  });

  test(
    'a waiter mostly outside the owner closure links independently',
    () async {
      final owner = await start();
      await command(owner, 'acquire a,b', 'waiting');
      expect(await owner.$2.next, 'owner');
      final waiter = await start();
      await command(waiter, 'acquire a,b,c,d,e,f,g,h,i,j', 'waiting');
      // No wait for the owner's release, and no later acquisition waits either.
      expect(
        await waiter.$2.next.timeout(const Duration(seconds: 5)),
        'independent',
      );
      await command(waiter, 'acquire a,b', 'waiting');
      expect(await waiter.$2.next, 'independent');
      await command(owner, 'release', 'released');
    },
  );

  test('a waiter without a closure or publication keeps waiting', () async {
    final owner = await start();
    final withoutClosure = await start();
    final withClosure = await start();
    // An owner without a closure removes any stale publication.
    File('${dir.path}/.analysis-startup.lock.closure').writeAsStringSync('z');
    await command(owner, 'acquire', 'waiting');
    expect(await owner.$2.next, 'owner');
    await command(withoutClosure, 'acquire', 'waiting');
    await command(withClosure, 'acquire x,y', 'waiting');
    for (final waiter in [withoutClosure, withClosure]) {
      expect(
        await waiter.$2.hasNext.timeout(
          const Duration(milliseconds: 200),
          onTimeout: () => false,
        ),
        isFalse,
      );
    }
    await command(owner, 'write', 'written');
    await command(owner, 'release', 'released');
    for (final waiter in [withoutClosure, withClosure]) {
      expect(await waiter.$2.next.timeout(const Duration(seconds: 30)), 'warm');
    }
  });

  test('nested leases share ownership until the last release', () async {
    final store = PackedAnalysisByteStore(dir.path);
    addTearDown(store.close);
    final gate = AnalysisStartupGate(
      '${dir.path}/.analysis-startup.lock',
      isWarm: () => store.hasLinkedEntries,
    );
    final leases = await Future.wait([gate.acquire(), gate.acquire()]);
    expect(leases.every((lease) => lease != null), isTrue);
    store.putGet('library.linked', Uint8List.fromList([42]));
    leases.first!.release();
    leases.first!.release();
    final waiter = await start(timeout: true);
    await command(waiter, 'acquire', 'waiting');
    expect(
      await waiter.$2.next,
      'timeout',
    ); // Timeout fallback, owner still holds.
    leases.last!.release();
    expect(await gate.acquire(), isNull);
  });

  test('a warm cache skips the closure walk', () async {
    final store = PackedAnalysisByteStore(dir.path);
    addTearDown(store.close);
    final gate = AnalysisStartupGate(
      '${dir.path}/.analysis-startup.lock',
      isWarm: () => store.hasLinkedEntries,
    );
    store.putGet('library.linked', Uint8List.fromList([1]));
    int walks = 0;
    expect(
      await gate.acquire(
        closure: () async {
          walks++;
          return ['package:app/a.dart'];
        },
      ),
      isNull,
    );
    expect(walks, 0);
  });

  test('a cold cache walks the closure before taking ownership', () async {
    final gate = AnalysisStartupGate(
      '${dir.path}/.analysis-startup.lock',
      isWarm: () => false,
    );
    int walks = 0;
    final lease = await gate.acquire(
      closure: () async {
        walks++;
        return ['package:app/a.dart'];
      },
    );
    expect(walks, 1);
    expect(lease, isNotNull);
    lease!.release();
  });

  test('a closure walk can await a nested linking action', () async {
    final store = PackedAnalysisByteStore(dir.path);
    addTearDown(store.close);
    final gate = AnalysisStartupGate(
      '${dir.path}/.analysis-startup.lock',
      isWarm: () => store.hasLinkedEntries,
    );
    final outer = await gate
        .acquire(
          closure: () async {
            // A remote asset read can yield before starting a nested build.
            await Future<void>.delayed(Duration.zero);
            final nested = await gate.acquire();
            expect(nested, isNotNull);
            try {
              store.putGet('nested.linked', Uint8List.fromList([1]));
            } finally {
              nested!.release();
            }
            return ['package:app/later.dart'];
          },
        )
        .timeout(const Duration(seconds: 2));
    expect(outer, isNull);
    expect(gate.isReady, isTrue);
  });

  test('syntax-only actions leave linking eligible for a new owner', () async {
    final store = PackedAnalysisByteStore(dir.path);
    addTearDown(store.close);
    final gate = AnalysisStartupGate(
      '${dir.path}/.analysis-startup.lock',
      isWarm: () => store.hasLinkedEntries,
    );
    final first = await gate.acquire();
    store.putGet('library.unlinked2', Uint8List.fromList([1]));
    first!.release();
    final second = await gate.acquire();
    expect(second, isNotNull);
    second!.release();
  });

  test(
    'unavailable lock falls back without blocking subsequent actions',
    () async {
      final blocked = File('${dir.path}/not-a-directory')
        ..writeAsStringSync('x');
      final gate = AnalysisStartupGate(
        '${blocked.path}/startup.lock',
        isWarm: () => false,
      );
      expect(await gate.acquire(), isNull);
      expect(await gate.acquire(), isNull);
    },
  );

  test('killed cold owner lets a waiter take over', () async {
    final owner = await start();
    await command(owner, 'acquire', 'waiting');
    expect(await owner.$2.next, 'owner');
    final waiter = await start();
    await command(waiter, 'acquire', 'waiting');
    owner.$1.kill(ProcessSignal.sigkill);
    await owner.$1.exitCode;
    expect(await waiter.$2.next.timeout(const Duration(seconds: 30)), 'owner');
    await command(waiter, 'release', 'released');
  }, skip: Platform.isWindows);

  test(
    'published entries survive an owner killed before close',
    () async {
      final owner = await start();
      final waiter = await start();
      await command(owner, 'acquire', 'waiting');
      expect(await owner.$2.next, 'owner');
      await command(owner, 'write', 'written');
      await command(waiter, 'acquire', 'waiting');
      // No graceful close or explicit flush: completing the write publishes
      // bytes, and process termination releases the startup lock.
      owner.$1.kill(ProcessSignal.sigkill);
      await owner.$1.exitCode;
      expect(await waiter.$2.next.timeout(const Duration(seconds: 30)), 'warm');
      await command(waiter, 'read', 'hit');
    },
    // Uses POSIX process termination.
    skip: Platform.isWindows,
  );

  test(
    'six warm workers pass the locked warmth check concurrently under shared lock',
    () async {
      final seed = PackedAnalysisByteStore(dir.path);
      seed.putGet('library.linked', Uint8List.fromList([42]));
      seed.close();

      final releasePath = '${dir.path}/barrier.release';
      final markers = [
        for (var i = 0; i < 6; i++) '${dir.path}/barrier-$i.marker',
      ];
      final workers = await Future.wait([
        for (var i = 0; i < 6; i++) start(barrier: (markers[i], releasePath)),
      ]);
      for (final worker in workers) {
        await command(worker, 'acquire', 'waiting');
      }

      // All six workers must reach the synchronous barrier inside isWarm()
      // simultaneously; an exclusive lock would serialize and deadlock here.
      final deadline = Stopwatch()..start();
      while (markers.any((path) => !File(path).existsSync())) {
        if (deadline.elapsed > const Duration(seconds: 10)) {
          fail(
            'Only ${markers.where((path) => File(path).existsSync()).length}/6 '
            'warm workers reached the barrier concurrently',
          );
        }
        await Future<void>.delayed(const Duration(milliseconds: 10));
      }

      // The workers are inside the locked check, not merely past it: an
      // exclusive probe from the parent must conflict with their shared
      // locks.
      final probe = File(
        '${dir.path}/.analysis-startup.lock',
      ).openSync(mode: FileMode.append);
      expect(
        () => probe.lockSync(FileLock.exclusive),
        throwsA(isA<FileSystemException>()),
      );
      probe.closeSync();

      File(releasePath).writeAsStringSync('go');
      final results = await Future.wait([
        for (final worker in workers)
          worker.$2.next.timeout(const Duration(seconds: 30)),
      ]);
      expect(results, everyElement('warm'));
      for (final worker in workers) {
        await command(worker, 'read', 'hit');
      }
    },
  );

  test(
    'covered waiters pass concurrently after cold owner writes and releases',
    () async {
      final owner = await start();
      final releasePath = '${dir.path}/covered-barrier.release';
      final markers = [
        for (var i = 0; i < 3; i++) '${dir.path}/covered-$i.marker',
      ];
      final waiters = await Future.wait([
        for (var i = 0; i < 3; i++) start(barrier: (markers[i], releasePath)),
      ]);

      await command(owner, 'acquire a,b,c,d,e,f,g,h,i,j', 'waiting');
      expect(await owner.$2.next, 'owner');
      for (final waiter in waiters) {
        await command(waiter, 'acquire a,b,c,d,e,f,g,h,i,x', 'waiting');
      }
      await Future<void>.delayed(const Duration(milliseconds: 100));
      expect(markers.any((path) => File(path).existsSync()), isFalse);

      await command(owner, 'write', 'written');
      await command(owner, 'release', 'released');

      // All covered waiters must enter the shared warm check concurrently.
      final deadline = Stopwatch()..start();
      while (markers.any((path) => !File(path).existsSync())) {
        if (deadline.elapsed > const Duration(seconds: 10)) {
          fail('Not all covered waiters reached the warm barrier concurrently');
        }
        await Future<void>.delayed(const Duration(milliseconds: 10));
      }

      File(releasePath).writeAsStringSync('go');
      final results = await Future.wait([
        for (final waiter in waiters)
          waiter.$2.next.timeout(const Duration(seconds: 30)),
      ]);
      expect(results, everyElement('warm'));
      for (final waiter in waiters) {
        await command(waiter, 'read', 'hit');
      }
    },
  );

  test(
    'when cold owner releases without warming, exactly one successor takes ownership',
    () async {
      final owner = await start();
      final waiters = await Future.wait([start(), start(), start()]);
      await command(owner, 'acquire', 'waiting');
      expect(await owner.$2.next, 'owner');
      for (final waiter in waiters) {
        await command(waiter, 'acquire', 'waiting');
      }
      await command(owner, 'release', 'released');

      // Race the waiters' next stdout line to find the single successor owner.
      final first = Completer<(int, String)>();
      final pending = <Future<String>>[];
      for (var i = 0; i < waiters.length; i++) {
        final future = waiters[i].$2.next.timeout(const Duration(seconds: 30));
        pending.add(future);
        future.then((value) {
          if (!first.isCompleted) first.complete((i, value));
        });
      }
      final (successorIndex, successorResult) = await first.future.timeout(
        const Duration(seconds: 10),
      );
      expect(successorResult, 'owner');

      // Other waiters must remain blocked while the successor holds ownership.
      final otherCompleted = <int>[];
      for (var i = 0; i < waiters.length; i++) {
        if (i == successorIndex) continue;
        pending[i].then((_) => otherCompleted.add(i));
      }
      await Future<void>.delayed(const Duration(milliseconds: 150));
      expect(otherCompleted, isEmpty);

      await command(waiters[successorIndex], 'write', 'written');
      await command(waiters[successorIndex], 'release', 'released');

      for (var i = 0; i < waiters.length; i++) {
        if (i == successorIndex) continue;
        expect(await pending[i], 'warm');
        await command(waiters[i], 'read', 'hit');
      }
    },
  );

  test(
    'six fresh warm workers attach without pre-get and all pass warm with read hits',
    () async {
      final seed = PackedAnalysisByteStore(dir.path);
      seed.putGet('library.linked', Uint8List.fromList([42]));
      seed.close();

      final workers = await Future.wait([
        for (var i = 0; i < 6; i++) start(fresh: true),
      ]);
      for (final worker in workers) {
        worker.$1.stdin.writeln('acquire');
      }
      for (final worker in workers) {
        expect(
          await worker.$2.next.timeout(const Duration(seconds: 30)),
          'waiting',
        );
      }
      final results = await Future.wait([
        for (final worker in workers)
          worker.$2.next.timeout(const Duration(seconds: 30)),
      ]);
      expect(results, everyElement('warm'));
      for (final worker in workers) {
        await command(worker, 'read', 'hit');
      }
    },
  );
}
