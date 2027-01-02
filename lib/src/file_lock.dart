import 'dart:async';
import 'dart:io';

/// Whether a non-blocking file lock failed because another process owns a
/// conflicting lock (fcntl EAGAIN/EACCES on POSIX; ERROR_LOCK_VIOLATION on
/// Windows).
bool isLockContention(FileSystemException error, {String? operatingSystem}) {
  final code = error.osError?.errorCode;
  return switch (operatingSystem ?? Platform.operatingSystem) {
    'linux' => code == 11 || code == 13,
    'macos' => code == 35 || code == 13,
    'windows' => code == 33,
    _ => false,
  };
}

/// Acquires a non-blocking [FileLock.shared] or [FileLock.exclusive] lock on
/// [file], retrying on contention until [timeout] elapses.
///
/// Always makes at least one attempt, even when [timeout] is [Duration.zero].
/// Contention sleeps are clamped to the remaining time before [timeout].
/// Returns `null` on timeout when [throwOnTimeout] is false; otherwise throws
/// [TimeoutException]. Non-contention [FileSystemException]s are rethrown.
Future<RandomAccessFile?> acquireFileLock(
  File file, {
  required FileLock mode,
  required Duration timeout,
  Duration Function(Duration elapsed)? retryDelay,
  bool reopenPerAttempt = false,
  bool throwOnTimeout = false,
}) async {
  if (mode != FileLock.shared && mode != FileLock.exclusive) {
    throw ArgumentError.value(
      mode,
      'mode',
      'Only non-blocking FileLock.shared and FileLock.exclusive are supported',
    );
  }
  final elapsed = Stopwatch()..start();
  await file.parent.create(recursive: true);
  final delayFor = retryDelay ?? (_) => const Duration(milliseconds: 25);
  RandomAccessFile? handle;
  var attempted = false;
  try {
    while (true) {
      // The first attempt is guaranteed even for a zero timeout; later
      // attempts must not start after the deadline, however long the
      // clamped sleep actually took to resume.
      if (attempted && elapsed.elapsed >= timeout) {
        if (throwOnTimeout) {
          throw TimeoutException('Timed out waiting for lock: ${file.path}');
        }
        return null;
      }
      attempted = true;
      handle ??= await file.open(mode: FileMode.append);
      try {
        await handle.lock(mode);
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
        final now = elapsed.elapsed;
        final remaining = timeout - now;
        if (remaining <= Duration.zero) {
          if (throwOnTimeout) {
            throw TimeoutException('Timed out waiting for lock: ${file.path}');
          }
          return null;
        }
        final requested = delayFor(now);
        final delay = requested <= Duration.zero
            ? Duration.zero
            : (requested < remaining ? requested : remaining);
        await Future<void>.delayed(delay);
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

/// Acquires a non-blocking exclusive lock on [file], retrying while another
/// process holds a conflicting lock until [timeout] elapses.
Future<RandomAccessFile?> acquireExclusiveFileLock(
  File file, {
  required Duration timeout,
  Duration Function(Duration elapsed)? retryDelay,
  bool reopenPerAttempt = false,
  bool throwOnTimeout = false,
}) => acquireFileLock(
  file,
  mode: FileLock.exclusive,
  timeout: timeout,
  retryDelay: retryDelay,
  reopenPerAttempt: reopenPerAttempt,
  throwOnTimeout: throwOnTimeout,
);

/// Acquires a non-blocking shared lock on [file], retrying while another
/// process holds an exclusive lock until [timeout] elapses.
Future<RandomAccessFile?> acquireSharedFileLock(
  File file, {
  required Duration timeout,
  Duration Function(Duration elapsed)? retryDelay,
  bool reopenPerAttempt = false,
  bool throwOnTimeout = false,
}) => acquireFileLock(
  file,
  mode: FileLock.shared,
  timeout: timeout,
  retryDelay: retryDelay,
  reopenPerAttempt: reopenPerAttempt,
  throwOnTimeout: throwOnTimeout,
);
