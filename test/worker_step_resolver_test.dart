import 'dart:async';
import 'dart:io';

import 'package:analyzer/dart/analysis/utilities.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/element/element.dart';
import 'package:analyzer/source/source.dart';
import 'package:build/build.dart';
import 'package:build_runner_accelerator/src/analysis_startup_gate.dart';
import 'package:build_runner_accelerator/src/worker_step_resolver.dart';
import 'package:test/test.dart';

class _Resolver implements ReleasableResolver {
  int releases = 0;
  int libraryCalls = 0;
  Future<void> Function()? linking;
  Stream<LibraryElement> libraryStream = const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');

  @override
  Future<AstNode?> astNodeFor(
    Fragment fragment, {
    bool resolve = false,
  }) async => null;

  @override
  Stream<LibraryElement> get libraries => libraryStream;

  @override
  Future<LibraryElement?> findLibraryByName(String name) async => null;

  @override
  Future<bool> isLibrary(AssetId asset) async => false;

  @override
  Future<CompilationUnit> compilationUnitFor(
    AssetId asset, {
    bool allowSyntaxErrors = false,
  }) async => throw StateError('syntax');

  @override
  Future<LibraryElement> libraryFor(
    AssetId asset, {
    bool allowSyntaxErrors = false,
  }) async {
    libraryCalls++;
    await linking?.call();
    throw StateError('linking');
  }

  @override
  void release() => releases++;
}

class _Fragment implements Fragment {
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

class _Library implements LibraryElement {
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

void main() {
  late Directory dir;
  late AnalysisStartupGate gate;
  late _Resolver delegate;
  late WorkerStepResolver resolver;
  var checks = 0;
  var warm = false;
  final asset = AssetId('app', 'lib/model.dart');

  setUp(() {
    dir = Directory.systemTemp.createTempSync('worker-step-resolver-');
    checks = 0;
    warm = false;
    gate = AnalysisStartupGate(
      '${dir.path}/startup.lock',
      isWarm: () {
        checks++;
        return warm;
      },
    );
    delegate = _Resolver();
    resolver = WorkerStepResolver(
      delegate,
      startupGate: gate,
      timingEnabled: false,
      primaryInput: asset,
    );
  });
  tearDown(() {
    resolver.release();
    dir.deleteSync(recursive: true);
  });

  test('syntax-only methods do not acquire the startup gate', () async {
    expect(await resolver.isLibrary(asset), isFalse);
    expect(await resolver.astNodeFor(_Fragment()), isNull);
    await expectLater(resolver.compilationUnitFor(asset), throwsStateError);
    expect(checks, 0);
    expect(File(gate.lockPath).existsSync(), isFalse);
  });

  for (final method in ['libraries', 'findLibraryByName', 'astNodeFor']) {
    test('$method acquires the gate before linking', () async {
      switch (method) {
        case 'libraries':
          await resolver.libraries.drain<void>();
        case 'findLibraryByName':
          await resolver.findLibraryByName('model');
        case 'astNodeFor':
          await resolver.astNodeFor(_Fragment(), resolve: true);
      }
      // Shared probe + exclusive recheck on cold acquire, plus release check.
      expect(checks, 3);
    });
  }

  test('failed linking releases ownership before the step ends', () async {
    await expectLater(resolver.libraryFor(asset), throwsStateError);
    // Shared probe + exclusive recheck on cold acquire, plus release check.
    expect(checks, 3);
    expect(delegate.libraryCalls, 1);
    resolver.release();
    expect(delegate.releases, 1);
    // No linked entries were published, so another action takes ownership.
    final next = await gate.acquire();
    expect(next, isNotNull);
    next!.release();
    expect(checks, 6);
  });

  test('concurrent linking calls share one lease', () async {
    final started = Completer<void>();
    final finishFirst = Completer<void>();
    final finishSecond = Completer<void>();
    delegate.linking = () {
      if (delegate.libraryCalls == 1) return finishFirst.future;
      started.complete();
      return finishSecond.future;
    };
    final pending = Future.wait([
      expectLater(resolver.libraryFor(asset), throwsStateError),
      expectLater(resolver.libraryFor(asset), throwsStateError),
    ]);
    await started.future;
    // Cold acquire checks under shared lock, then rechecks under exclusive.
    expect(checks, 2);
    finishFirst.complete();
    await Future<void>.delayed(Duration.zero);
    // The second concurrent analysis still owns the same lease.
    expect(checks, 2);
    warm = true;
    finishSecond.complete();
    await pending;
    expect(checks, 3);
    expect(delegate.libraryCalls, 2);
    expect(await gate.acquire(), isNull);
  });

  test('published analysis opens the gate before builder release', () async {
    delegate.linking = () async {
      warm = true;
    };
    await Future.wait([
      expectLater(resolver.libraryFor(asset), throwsStateError),
    ]);
    // Shared probe + exclusive recheck on cold acquire, plus release check.
    expect(checks, 3);
    expect(delegate.releases, 0);
    expect(await gate.acquire(), isNull);
  });

  test('library stream consumer does not retain cache ownership', () async {
    delegate.libraryStream = () async* {
      // Cold acquire checks under shared lock, then rechecks under exclusive.
      expect(checks, 2, reason: 'stream analysis starts only under ownership');
      warm = true;
      yield _Library();
    }();
    final iterator = StreamIterator(resolver.libraries);
    expect(await iterator.moveNext(), isTrue);
    expect(delegate.releases, 0);
    expect(checks, 3);
    expect(await gate.acquire(), isNull);
    await iterator.cancel();
  });

  group('poison rechecks across async windows', () {
    test(
      'poison during startup-gate wait fails before invoking delegate',
      () async {
        var poisoned = false;
        final closureEntered = Completer<void>();
        final releaseClosure = Completer<void>();
        final guarded = WorkerStepResolver(
          delegate,
          startupGate: gate,
          closureOf: (_) async {
            closureEntered.complete();
            await releaseClosure.future;
            return [asset];
          },
          isDriverPoisoned: () => poisoned,
          timingEnabled: false,
          primaryInput: asset,
        );
        addTearDown(guarded.release);

        final pending = expectLater(
          guarded.libraryFor(asset),
          throwsA(
            isA<StateError>().having(
              (e) => e.message,
              'message',
              contains('poisoned'),
            ),
          ),
        );
        await closureEntered.future;
        poisoned = true;
        releaseClosure.complete();
        await pending;
        expect(delegate.libraryCalls, 0);
      },
    );

    test(
      'poison during in-flight delegate call rejects returned result',
      () async {
        var poisoned = false;
        final recordingDelegate = _RecordingResolver();
        final guarded = WorkerStepResolver(
          recordingDelegate,
          isDriverPoisoned: () => poisoned,
          timingEnabled: false,
          primaryInput: asset,
        );
        addTearDown(guarded.release);

        final entered = Completer<void>();
        final release = Completer<void>();
        recordingDelegate.onCompilationUnit = () async {
          entered.complete();
          await release.future;
        };

        final pending = expectLater(
          guarded.compilationUnitFor(asset),
          throwsA(
            isA<StateError>().having(
              (e) => e.message,
              'message',
              contains('poisoned'),
            ),
          ),
        );
        await entered.future;
        poisoned = true;
        release.complete();
        await pending;
      },
    );

    test(
      'poison during libraries stream moveNext rejects before yielding',
      () async {
        var poisoned = false;
        final moveEntered = Completer<void>();
        final releaseMove = Completer<void>();
        delegate.libraryStream = () async* {
          moveEntered.complete();
          await releaseMove.future;
          yield _Library();
        }();
        final guarded = WorkerStepResolver(
          delegate,
          isDriverPoisoned: () => poisoned,
          timingEnabled: false,
          primaryInput: asset,
        );
        addTearDown(guarded.release);

        final iterator = StreamIterator(guarded.libraries);
        final pending = expectLater(
          iterator.moveNext(),
          throwsA(
            isA<StateError>().having(
              (e) => e.message,
              'message',
              contains('poisoned'),
            ),
          ),
        );
        await moveEntered.future;
        poisoned = true;
        releaseMove.complete();
        await pending;
        await iterator.cancel();
      },
    );
  });

  group('resolver content read recording (ADR 0056)', () {
    final primary = AssetId('app', 'lib/main.dart');
    final dep = AssetId('app', 'lib/dep.dart');
    late _RecordingResolver recordingDelegate;
    late WorkerStepResolver recording;

    setUp(() {
      recordingDelegate = _RecordingResolver();
      recording = WorkerStepResolver(
        recordingDelegate,
        timingEnabled: false,
        primaryInput: primary,
      );
    });

    test('compilationUnitFor records non-primary assets only', () async {
      await recording.compilationUnitFor(dep);
      await recording.compilationUnitFor(primary);
      expect(recording.contentReads, <AssetId>{dep});
    });

    test('astNodeFor records the fragment library asset', () async {
      final fragment = _RecordingFragment(
        _RecordingElement(_RecordingLibrary(dep)),
      );
      await recording.astNodeFor(fragment);
      await recording.astNodeFor(fragment);
      expect(recording.contentReads, <AssetId>{dep});
      expect(recordingDelegate.astNodeCalls, 2);
    });

    test('astNodeFor on the primary library records nothing', () async {
      final fragment = _RecordingFragment(
        _RecordingElement(_RecordingLibrary(primary)),
      );
      await recording.astNodeFor(fragment);
      expect(recording.contentReads, isEmpty);
    });

    test('astNodeFor records the part file of a fragment in a part', () async {
      final part = AssetId('app', 'lib/model_part.dart');
      final fragment = _RecordingFragment(
        _RecordingElement(_RecordingLibrary(primary)),
        libraryFragment: _RecordingLibraryFragment(
          _RecordingSource(Uri.parse('package:app/model_part.dart')),
        ),
      );
      await recording.astNodeFor(fragment);
      expect(recording.contentReads, <AssetId>{part});
    });

    test(
      'astNodeFor records nothing for a fragment in the primary unit',
      () async {
        final fragment = _RecordingFragment(
          _RecordingElement(_RecordingLibrary(dep)),
          libraryFragment: _RecordingLibraryFragment(
            _RecordingSource(Uri.parse('package:app/main.dart')),
          ),
        );
        await recording.astNodeFor(fragment);
        expect(recording.contentReads, isEmpty);
      },
    );

    test('astNodeFor records a part file under an asset URI', () async {
      // Units outside lib/ (a primary input under test/, say) carry
      // asset: URIs; their parts must record just like package: ones,
      // or the AST-access downgrade misses them.
      final testPrimary = AssetId('app', 'test/main.dart');
      final part = AssetId('app', 'test/model_part.dart');
      final local = WorkerStepResolver(
        recordingDelegate,
        timingEnabled: false,
        primaryInput: testPrimary,
      );
      final fragment = _RecordingFragment(
        _RecordingElement(_RecordingLibrary(testPrimary)),
        libraryFragment: _RecordingLibraryFragment(
          _RecordingSource(Uri.parse('asset:app/test/model_part.dart')),
        ),
      );
      await local.astNodeFor(fragment);
      expect(local.contentReads, <AssetId>{part});
    });

    test(
      'astNodeFor falls back to the library for a non-package unit',
      () async {
        final fragment = _RecordingFragment(
          _RecordingElement(_RecordingLibrary(dep)),
          libraryFragment: _RecordingLibraryFragment(
            _RecordingSource(Uri.parse('file:///app/lib/dep.dart')),
          ),
        );
        await recording.astNodeFor(fragment);
        expect(recording.contentReads, <AssetId>{dep});
      },
    );

    test('astNodeFor with an unresolvable library records nothing', () async {
      final sdkLibrary = _RecordingLibrary(AssetId('dart', 'lib/core.dart'));
      recordingDelegate.unresolvable.add(sdkLibrary);
      final fragment = _RecordingFragment(_RecordingElement(sdkLibrary));
      await recording.astNodeFor(fragment);
      expect(recording.contentReads, isEmpty);
    });
  });
}

/// A library element whose only working member is the asset the fake
/// resolver maps it to.
class _RecordingLibrary implements LibraryElement {
  _RecordingLibrary(this.asset);

  final AssetId asset;

  @override
  LibraryElement get library => this;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

class _RecordingElement implements Element {
  _RecordingElement(this.library);

  @override
  final LibraryElement library;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

class _RecordingFragment implements Fragment {
  _RecordingFragment(this.element, {this.libraryFragment});

  @override
  final Element element;

  @override
  final LibraryFragment? libraryFragment;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

class _RecordingLibraryFragment implements LibraryFragment {
  _RecordingLibraryFragment(this.source);

  @override
  final Source source;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

class _RecordingSource implements Source {
  _RecordingSource(this.uri);

  @override
  final Uri uri;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

class _RecordingResolver implements ReleasableResolver {
  final Set<LibraryElement> unresolvable = <LibraryElement>{};
  int astNodeCalls = 0;
  Future<void> Function()? onCompilationUnit;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');

  @override
  Future<AstNode?> astNodeFor(Fragment fragment, {bool resolve = false}) async {
    astNodeCalls++;
    return null;
  }

  @override
  Future<CompilationUnit> compilationUnitFor(
    AssetId assetId, {
    bool allowSyntaxErrors = false,
  }) async {
    await onCompilationUnit?.call();
    return parseString(content: 'class A {}').unit;
  }

  @override
  Future<AssetId> assetIdForElement(Element element) async {
    final library = element as _RecordingLibrary;
    if (unresolvable.contains(library)) {
      throw StateError('not backed by a readable asset');
    }
    return library.asset;
  }

  @override
  void release() {}
}
