import 'dart:async';
import 'dart:io';

/// Whether a non-blocking exclusive lock failed because another process owns
/// the range (fcntl EAGAIN/EACCES on POSIX; ERROR_LOCK_VIOLATION on Windows).
bool isLockContention(FileSystemException error, {String? operatingSystem}) {
  final code = error.osError?.errorCode;
  return switch (operatingSystem ?? Platform.operatingSystem) {
    'linux' => code == 11 || code == 13,
    'macos' => code == 35 || code == 13,
    'windows' => code == 33,
    _ => false,
  };
}

/// Acquires a non-blocking exclusive lock on [file], retrying while another
/// process holds it until [timeout] elapses.
///
/// Returns `null` on timeout when [throwOnTimeout] is false; otherwise throws
/// [TimeoutException]. Non-contention [FileSystemException]s are rethrown.
Future<RandomAccessFile?> acquireExclusiveFileLock(
  File file, {
  required Duration timeout,
  Duration Function(Duration elapsed)? retryDelay,
  bool reopenPerAttempt = false,
  bool throwOnTimeout = false,
}) async {
  await file.parent.create(recursive: true);
  final elapsed = Stopwatch()..start();
  final delayFor = retryDelay ?? (_) => const Duration(milliseconds: 25);
  RandomAccessFile? handle;
  try {
    while (true) {
      handle ??= await file.open(mode: FileMode.append);
      try {
        await handle.lock(FileLock.exclusive);
        final acquired = handle;
        handle = null;
        return acquired;
      } on FileSystemException catch (error, stack) {
        if (reopenPerAttempt) {
          final closing = handle;
          handle = null;
          try {
            await closing?.close();
          } on Object {
            Error.throwWithStackTrace(error, stack);
          }
        }
        if (!isLockContention(error)) rethrow;
        if (elapsed.elapsed >= timeout) {
          if (throwOnTimeout) {
            throw TimeoutException('Timed out waiting for lock: ${file.path}');
          }
          return null;
        }
        await Future<void>.delayed(delayFor(elapsed.elapsed));
      }
    }
  } finally {
    try {
      await handle?.close();
    } on Object {
      // Best-effort cleanup of an unlocked descriptor.
    }
  }
}
