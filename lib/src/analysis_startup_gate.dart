import 'dart:async';
import 'dart:io';

import 'file_lock.dart';

/// The share of a waiting action's transitive library closure that the
/// current owner's closure must contain before the action waits for it.
///
/// Waiting pays off only when the owner links most of what the waiter would
/// link itself; otherwise the waiter pays the wait and still links its
/// uncovered libraries afterwards (ADR 0066).
const double analysisStartupWaitCoverage = 0.9;

/// Cold linking calls own the cache until their analysis completes.
///
/// Keep one gate per cache fingerprint in an isolate. POSIX locks are per
/// process; sharing the acquisition and reference-counting leases also permits
/// nested optional builders to use the same owner without waiting on themselves.
///
/// An owner publishes the transitive library closure of its linking call next
/// to the lock. A contending caller that supplies its own closure waits only
/// when the owner covers at least [analysisStartupWaitCoverage] of it, and
/// otherwise links independently.
class AnalysisStartupGate {
  AnalysisStartupGate(this.lockPath, {required this.isWarm})
    : closurePath = '$lockPath.closure';

  final String lockPath;

  /// The owner's published closure, one library per line.
  final String closurePath;
  final bool Function() isWarm;
  bool _ready = false;
  bool get isReady => _ready;

  /// Whether this process stopped waiting because the owner's closure did
  /// not cover its own.
  bool get linksIndependently => _independent;
  bool _independent = false;
  Future<RandomAccessFile?>? _acquiring;
  RandomAccessFile? _handle;
  int _leases = 0;

  /// Acquires ownership, or returns null when the cache is warm or this
  /// process links independently.
  ///
  /// [closure] computes the caller's transitive library closure. It is only
  /// evaluated while the gate is not ready, no acquisition is pending, and
  /// the cache has no linked entries. Without it, contention waits for the
  /// owner.
  Future<AnalysisStartupLease?> acquire({
    Duration timeout = const Duration(minutes: 3),
    Future<Iterable<String>?> Function()? closure,
  }) async {
    if (_ready) return null;
    Iterable<String>? ownClosure;
    if (_acquiring == null && closure != null) {
      try {
        // This walk can build and resolve an earlier-phase output on this
        // worker. Leave _acquiring unset so that action can take its own lease.
        if (!isWarm()) ownClosure = await closure();
      } on FileSystemException {
        // Keep the normal lock path when the coverage check is unavailable.
      }
      if (_ready) return null;
    }
    _leases++;
    final pending = _acquiring ??= _acquire(timeout, ownClosure);
    RandomAccessFile? handle;
    try {
      handle = await pending;
    } catch (_) {
      if (--_leases == 0) _acquiring = null;
      rethrow;
    }
    if (handle == null) {
      _leases--;
      return null;
    }
    return AnalysisStartupLease._(this);
  }

  static Duration _backoffDelay(Duration elapsed) {
    final baseMs = elapsed < const Duration(milliseconds: 10)
        ? 2
        : elapsed < const Duration(milliseconds: 50)
        ? 5
        : elapsed < const Duration(milliseconds: 200)
        ? 10
        : 25;
    // Small deterministic per-process jitter spreads synchronized retries
    // when multiple workers wake after a cold owner releases.
    return Duration(milliseconds: baseMs + (pid % 3));
  }

  Future<RandomAccessFile?> _acquire(
    Duration timeout,
    Iterable<String>? ownClosure,
  ) async {
    final file = File(lockPath);
    final deadline = Stopwatch()..start();
    RandomAccessFile? handle;
    Future<void> closeHandle() async {
      final current = handle;
      handle = null;
      await current?.close();
    }

    var firstIteration = true;
    try {
      while (true) {
        if (!firstIteration && deadline.elapsed >= timeout) {
          _ready = true;
          return null;
        }
        firstIteration = false;
        // Probe under a shared lock first so warm workers pass concurrently.
        handle = await acquireSharedFileLock(file, timeout: Duration.zero);
        if (handle == null) {
          // Shared lock contended: an exclusive cold owner currently holds it.
          if (ownClosure != null && !_ownerCovers(ownClosure)) {
            _independent = true;
            _ready = true;
            return null;
          }
          final remaining = timeout - deadline.elapsed;
          if (remaining <= Duration.zero) {
            _ready = true;
            return null;
          }
          handle = await acquireSharedFileLock(
            file,
            timeout: remaining,
            retryDelay: (_) => _backoffDelay(deadline.elapsed),
          );
          if (handle == null) {
            _ready = true;
            return null;
          }
        }

        // Check warmth while holding the shared lock so readers see entries
        // published before any exclusive owner released.
        if (isWarm()) {
          await closeHandle();
          _ready = true;
          return null;
        }

        // Cold: release the shared lock before attempting exclusive ownership
        // so this process never holds two startup-lock handles at once.
        await closeHandle();
        if (timeout > Duration.zero && deadline.elapsed >= timeout) {
          _ready = true;
          return null;
        }
        handle = await acquireExclusiveFileLock(file, timeout: Duration.zero);
        if (handle != null) {
          // Recheck under exclusive ownership in case a sibling warmed the
          // cache between releasing the shared lock and acquiring exclusive.
          if (isWarm()) {
            await closeHandle();
            _ready = true;
            return null;
          }
          _publishClosure(ownClosure);
          final acquired = handle;
          handle = null;
          return _handle = acquired;
        }

        // Exclusive attempt contended (transient shared readers or a cold
        // owner won). Back off and re-probe shared so coverage remains
        // available on the next iteration.
        final remaining = timeout - deadline.elapsed;
        if (remaining <= Duration.zero) {
          _ready = true;
          return null;
        }
        final delay = _backoffDelay(deadline.elapsed);
        await Future<void>.delayed(delay < remaining ? delay : remaining);
      }
    } on FileSystemException {
      try {
        await closeHandle();
      } on FileSystemException {
        // Best-effort close.
      }
      // Cache locking is best-effort; avoid repeatedly timing out if unavailable.
      _ready = true;
      return null;
    } catch (_) {
      try {
        await closeHandle();
      } on FileSystemException {
        // Best-effort close.
      }
      rethrow;
    }
  }

  /// Whether the current owner's published closure contains enough of
  /// [ownClosure] to wait for it. An unreadable or missing publication, such
  /// as an owner that has not written it yet or that linked without a
  /// closure, keeps the conservative wait.
  bool _ownerCovers(Iterable<String> ownClosure) {
    final own = ownClosure.toSet();
    if (own.isEmpty) return true;
    final Set<String> owner;
    try {
      final file = File(closurePath);
      if (!file.existsSync()) return true;
      owner = file.readAsLinesSync().toSet();
    } on FileSystemException {
      return true;
    }
    if (owner.isEmpty) return true;
    final covered = own.where(owner.contains).length;
    return covered >= own.length * analysisStartupWaitCoverage;
  }

  /// Publishes the owner's closure atomically. Without one, a stale
  /// publication is removed so contenders keep the conservative wait.
  void _publishClosure(Iterable<String>? closure) {
    try {
      if (closure == null) {
        final file = File(closurePath);
        if (file.existsSync()) file.deleteSync();
        return;
      }
      final temp = File('$closurePath.$pid.tmp');
      temp.writeAsStringSync(closure.join('\n'));
      temp.renameSync(closurePath);
    } on FileSystemException {
      // Publication is an optimization; contenders then wait as before.
    }
  }

  void _release() {
    if (--_leases != 0) return;
    try {
      _ready = isWarm();
    } on FileSystemException {
      _ready = false;
    } finally {
      try {
        _handle?.closeSync();
      } on FileSystemException {
        // Releasing an optional optimization must not fail an action.
      }
      _handle = null;
      _acquiring = null;
    }
  }
}

class AnalysisStartupLease {
  AnalysisStartupLease._(this._gate);
  AnalysisStartupGate? _gate;

  void release() {
    final gate = _gate;
    _gate = null;
    gate?._release();
  }
}
