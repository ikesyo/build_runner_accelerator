import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:build_runner_accelerator/src/analysis_startup_gate.dart';
import 'package:build_runner_accelerator/src/packed_analysis_byte_store.dart';

Future<void> main(List<String> args) async {
  final dir = args[0];
  final fresh = args.contains('fresh');
  String? barrierMarker;
  String? barrierRelease;
  for (final arg in args.skip(1)) {
    if (arg.startsWith('barrier=')) {
      final parts = arg.substring('barrier='.length).split(',');
      barrierMarker = parts[0];
      barrierRelease = parts[1];
    }
  }
  final store = PackedAnalysisByteStore(dir);
  if (!fresh) {
    // Deliberately index the empty pack before the owner writes to it.
    store.get('library.linked');
  }
  var warmChecks = 0;
  var lastWarm = false;
  var barrierTripped = false;
  // With a closure, acquire() first checks warmth unlocked; the barrier
  // must only trip on the locked check after the closure was computed.
  var expectClosure = false;
  var closureComputed = false;
  final gate = AnalysisStartupGate(
    '$dir/.analysis-startup.lock',
    isWarm: () {
      warmChecks++;
      final warm = store.hasLinkedEntries;
      lastWarm = warm;
      if (warm &&
          !barrierTripped &&
          (!expectClosure || closureComputed) &&
          barrierMarker != null &&
          barrierRelease != null) {
        barrierTripped = true;
        File(barrierMarker).writeAsStringSync('$pid');
        // Longer than the parent's watchdog: expiry is a test failure,
        // never a silent pass.
        final watchdog = Stopwatch()..start();
        while (!File(barrierRelease).existsSync()) {
          if (watchdog.elapsed > const Duration(seconds: 60)) {
            throw StateError('barrier release never arrived');
          }
          sleep(const Duration(milliseconds: 5));
        }
      }
      return warm;
    },
  );
  final commands = stdin
      .transform(utf8.decoder)
      .transform(const LineSplitter());
  stdout.writeln('ready');
  AnalysisStartupLease? lease;
  try {
    await for (final command in commands) {
      // `acquire` waits like a caller without a closure; `acquire a,b`
      // supplies the libraries the linking call would load.
      final [name, ...rest] = command.split(' ');
      switch (name) {
        case 'acquire':
          final closure = rest.isEmpty ? null : rest.single.split(',');
          final wasReady = gate.isReady;
          if (!wasReady) {
            warmChecks = 0;
            lastWarm = false;
          }
          var closureRan = false;
          expectClosure = closure != null;
          closureComputed = false;
          stdout.writeln('waiting');
          lease = await gate.acquire(
            timeout: args.contains('timeout')
                ? const Duration(milliseconds: 100)
                : const Duration(seconds: 30),
            closure: closure == null
                ? null
                : () async {
                    closureRan = true;
                    closureComputed = true;
                    return closure;
                  },
          );
          final sawLockedWarm =
              wasReady ||
              (lastWarm &&
                  (closure == null
                      ? warmChecks >= 1
                      : (closureRan || warmChecks >= 2)));
          stdout.writeln(
            lease != null
                ? 'owner'
                : gate.linksIndependently
                ? 'independent'
                : sawLockedWarm
                ? 'warm'
                : 'timeout',
          );
        case 'status':
          stdout.writeln(
            'ready=${gate.isReady} independent=${gate.linksIndependently} warm=$lastWarm',
          );
        case 'write':
          store.putGet('library.linked', Uint8List.fromList([42]));
          stdout.writeln('written');
        case 'read':
          stdout.writeln(
            store.get('library.linked')?.single == 42 ? 'hit' : 'miss',
          );
        case 'release':
          lease?.release();
          lease = null;
          stdout.writeln('released');
      }
    }
  } finally {
    lease?.release();
    store.close();
  }
}
