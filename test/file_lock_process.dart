import 'dart:convert';
import 'dart:io';

import 'package:build_runner_accelerator/src/file_lock.dart';

Future<void> main(List<String> args) async {
  final lockFile = File(args[0]);
  final commands = stdin
      .transform(utf8.decoder)
      .transform(const LineSplitter());
  stdout.writeln('ready');
  await stdout.flush();
  RandomAccessFile? held;
  try {
    await for (final line in commands) {
      final parts = line.split(' ');
      switch (parts[0]) {
        case 'lock':
          final mode = parts[1] == 'shared'
              ? FileLock.shared
              : FileLock.exclusive;
          final timeoutMs = parts.length > 2 ? int.parse(parts[2]) : 0;
          await held?.close();
          held = await acquireFileLock(
            lockFile,
            mode: mode,
            timeout: Duration(milliseconds: timeoutMs),
          );
          stdout.writeln(held != null ? 'acquired' : 'timeout');
          await stdout.flush();
        case 'lock-until-release-file':
          await held?.close();
          held = await acquireFileLock(
            lockFile,
            mode: FileLock.exclusive,
            timeout: Duration.zero,
          );
          stdout.writeln(held != null ? 'acquired' : 'timeout');
          await stdout.flush();
          // Release only when the parent creates the request marker, then
          // confirm with the released marker. This keeps the parent's
          // timing independent of any fixed hold duration. Marker paths
          // derive from the lock path (passed as an argument, so spaces
          // survive) instead of travelling through the space-split
          // command line.
          final request = File('${lockFile.path}.release-request');
          while (!request.existsSync()) {
            await Future<void>.delayed(const Duration(milliseconds: 5));
          }
          await held?.close();
          held = null;
          File('${lockFile.path}.released').createSync();
        case 'unlock':
          await held?.close();
          held = null;
          stdout.writeln('unlocked');
          await stdout.flush();
        case 'exit':
          await held?.close();
          held = null;
          stdout.writeln('exiting');
          await stdout.flush();
          exit(0);
      }
    }
  } finally {
    await held?.close();
  }
}
