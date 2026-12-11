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

  Future<RandomAccessFile?> _acquire(
    Duration timeout,
    Iterable<String>? ownClosure,
  ) async {
    RandomAccessFile? handle;
    try {
      handle = await acquireExclusiveFileLock(
        File(lockPath),
        timeout: Duration.zero,
      );
      if (handle == null) {
        if (ownClosure != null && !_ownerCovers(ownClosure)) {
          _independent = true;
          _ready = true;
          return null;
        }
        handle = await acquireExclusiveFileLock(
          File(lockPath),
          timeout: timeout,
        );
      }
      if (handle == null) {
        _ready = true;
        return null;
      }
      // Check only after taking ownership: the previous owner may still be
      // writing its first library even if some linked entries already exist.
      if (isWarm()) {
        await handle.close();
        _ready = true;
        return null;
      }
      _publishClosure(ownClosure);
      return _handle = handle;
    } on FileSystemException {
      try {
        await handle?.close();
      } on FileSystemException {
        // Best-effort close.
      }
      // Cache locking is best-effort; avoid repeatedly timing out if unavailable.
      _ready = true;
      return null;
    } catch (_) {
      try {
        await handle?.close();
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
