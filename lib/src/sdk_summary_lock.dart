import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

// ignore: implementation_imports
import 'package:build_runner/src/build/resolver/sdk_summary.dart';
import 'package:path/path.dart' as p;

import 'file_lock.dart';

/// Outcome of one [sharedSdkSummaryPath] resolution.
class SdkSummaryResult {
  const SdkSummaryResult(
    this.path, {
    required this.lockWaitUs,
    required this.generatorUs,
  });

  final String path;
  final int lockWaitUs;
  final int generatorUs;
}

// POSIX locks are per process, so also serialize calls within this isolate.
final _pending = <String, Future<SdkSummaryResult>>{};

bool isSdkSummaryLockContention(
  FileSystemException error, {
  required String operatingSystem,
}) => isLockContention(error, operatingSystem: operatingSystem);

/// Serialize SDK summary validation and generation across workers and prewarm.
///
/// Always hold the lock while the generator checks its cache: an existing
/// sdk.sum may still need rebuilding after an SDK or dependency change. The OS
/// releases the lock on process exit; lock failures or timeout fall back to
/// the stock generator.
Future<SdkSummaryResult> sharedSdkSummaryPath({
  Future<String> Function() generate = defaultSdkSummaryGenerator,
  Duration lockTimeout = const Duration(minutes: 3),
}) {
  final lockPath = p.absolute(
    '.dart_tool',
    'build_resolvers',
    '.sdk-summary.lock',
  );
  return _pending.putIfAbsent(
    lockPath,
    () => _resolve(lockPath, generate, lockTimeout).whenComplete(() {
      _pending.remove(lockPath);
    }),
  );
}

Future<SdkSummaryResult> _resolve(
  String lockPath,
  Future<String> Function() generate,
  Duration lockTimeout,
) async {
  final stopwatch = Stopwatch()..start();
  RandomAccessFile? handle;
  try {
    // Warm cache validation typically releases the lock in a few ms; retry
    // promptly at first, then back off during cold generation.
    handle = await acquireExclusiveFileLock(
      File(lockPath),
      timeout: lockTimeout,
      retryDelay: (elapsed) => elapsed < const Duration(milliseconds: 100)
          ? const Duration(milliseconds: 5)
          : const Duration(milliseconds: 25),
    );
  } on FileSystemException {
    handle = null;
  }
  final lockWaitUs = stopwatch.elapsedMicroseconds;
  final generatorStopwatch = Stopwatch()..start();
  try {
    return SdkSummaryResult(
      await generate(),
      lockWaitUs: lockWaitUs,
      generatorUs: generatorStopwatch.elapsedMicroseconds,
    );
  } finally {
    // Closing the handle releases the lock, without a delete/recreate race.
    await handle?.close();
  }
}

/// File metadata snapshot keying [SdkSummaryBytesCache].
///
/// Uses `(size, modified, changed)` (mtime + ctime). A replacement preserving
/// all three within the same process lifetime is not detected; callers must
/// run [sharedSdkSummaryPath] dependency validation first.
typedef SdkSummaryFileStamp = ({int size, DateTime modified, DateTime changed});

/// Process-local single-entry cache of immutable SDK summary bytes keyed by
/// normalized absolute path and [SdkSummaryFileStamp].
class SdkSummaryBytesCache {
  SdkSummaryBytesCache({
    Future<SdkSummaryFileStamp?> Function(String path)? stat,
    Future<Uint8List> Function(String path)? readBytes,
  }) : _stat = stat ?? _defaultStat,
       _readBytes = readBytes ?? _defaultReadBytes;

  final Future<SdkSummaryFileStamp?> Function(String path) _stat;
  final Future<Uint8List> Function(String path) _readBytes;

  String? _cachedPath;
  SdkSummaryFileStamp? _cachedStamp;
  Uint8List? _cachedBytes;

  /// Returns the cached unmodifiable view on a metadata hit, or reads from
  /// disk, wraps it in an unmodifiable view, and caches that view only if the
  /// pre- and post-read metadata match and [length] equals `size`.
  Future<Uint8List> read(String path) async {
    final normalizedPath = p.normalize(p.absolute(path));
    final before = await _stat(normalizedPath);
    if (before != null &&
        _cachedPath == normalizedPath &&
        _cachedStamp == before &&
        _cachedBytes != null) {
      return _cachedBytes!;
    }
    final bytes = (await _readBytes(normalizedPath)).asUnmodifiableView();
    if (before != null) {
      final after = await _stat(normalizedPath);
      if (after == before && bytes.length == after!.size) {
        _cachedPath = normalizedPath;
        _cachedStamp = after;
        _cachedBytes = bytes;
      }
    }
    return bytes;
  }

  void clear() {
    _cachedPath = null;
    _cachedStamp = null;
    _cachedBytes = null;
  }

  static Future<SdkSummaryFileStamp?> _defaultStat(String path) async {
    try {
      final stat = await File(path).stat();
      if (stat.type != FileSystemEntityType.file) return null;
      return (size: stat.size, modified: stat.modified, changed: stat.changed);
    } on FileSystemException {
      return null;
    }
  }

  static Future<Uint8List> _defaultReadBytes(String path) =>
      File(path).readAsBytes();
}

final _sharedSdkSummaryBytesCache = SdkSummaryBytesCache();

/// Reads the SDK summary at [path], reusing the cached immutable buffer when
/// the normalized absolute path, size, mtime, and ctime match.
///
/// Callers must run [sharedSdkSummaryPath] dependency validation earlier in
/// the same resolution before calling this function.
Future<Uint8List> readSharedSdkSummaryBytes(String path) =>
    _sharedSdkSummaryBytesCache.read(path);
