import 'dart:convert';
import 'dart:typed_data';

import 'package:build/build.dart';
import 'package:build_runner/src/build/asset_content.dart';
import 'package:build_runner/src/build/builder_filesystem.dart';
import 'package:build_runner/src/build/input_tracker.dart';
import 'package:build_runner/src/io/filesystem.dart';
import 'package:build_runner_accelerator/src/protocol_messages.dart';
import 'package:build_runner_accelerator/src/trigger_evaluator.dart';
import 'package:test/test.dart';

class _FakeFilesystem implements Filesystem {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeBuilderFilesystem implements BuilderFilesystem {
  _FakeBuilderFilesystem(this._contents);

  final Map<AssetId, String> _contents;
  final List<AssetId> readabilityChecks = <AssetId>[];

  @override
  Future<bool> isReadable(
    AssetId id,
    int phase, {
    bool catchInvalidInputs = false,
  }) async {
    readabilityChecks.add(id);
    return _contents.containsKey(id);
  }

  @override
  Future<AssetContent> contentOf(AssetId id, {int? phase}) async {
    final content = _contents[id];
    if (content == null) {
      throw AssetNotFoundException(id);
    }
    return AssetContent.bytes(Uint8List.fromList(utf8.encode(content)));
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test(
    'import trigger before annotation short-circuits without reading parts',
    () async {
      final primary = AssetId('app', 'lib/main.dart');
      final part = AssetId('app', 'lib/part.dart');
      final filesystem = _FakeBuilderFilesystem({
        primary: "import 'package:app/marker.dart';\npart 'part.dart';\n",
        part: "part of 'main.dart';\nclass Part {}\n",
      });
      final tracker = InputTracker(
        _FakeFilesystem(),
        primaryInput: primary,
        builderLabel: 'app:builder',
      );

      final triggered = await evaluateBuildTriggers(
        triggers: const [
          WorkerBuildTrigger(kind: 'import', value: 'app/marker.dart'),
          WorkerBuildTrigger(kind: 'annotation', value: 'Marker'),
        ],
        primaryInput: primary,
        phase: 0,
        filesystem: filesystem,
        inputTracker: tracker,
      );

      expect(triggered, isTrue);
      expect(filesystem.readabilityChecks, isEmpty);
      expect(tracker.inputs, {primary});
    },
  );

  test(
    'missing and readable parts are both recorded in InputTracker',
    () async {
      final primary = AssetId('app', 'lib/main.dart');
      final missingPart = AssetId('app', 'lib/missing.dart');
      final readablePart = AssetId('app', 'lib/readable.dart');
      final filesystem = _FakeBuilderFilesystem({
        primary: "part 'missing.dart';\npart 'readable.dart';\n",
        readablePart: "part of 'main.dart';\nclass Plain {}\n",
      });
      final tracker = InputTracker(
        _FakeFilesystem(),
        primaryInput: primary,
        builderLabel: 'app:builder',
      );

      final triggered = await evaluateBuildTriggers(
        triggers: const [
          WorkerBuildTrigger(kind: 'annotation', value: 'Marker'),
        ],
        primaryInput: primary,
        phase: 0,
        filesystem: filesystem,
        inputTracker: tracker,
      );

      expect(triggered, isFalse);
      expect(filesystem.readabilityChecks, [missingPart, readablePart]);
      expect(tracker.inputs, {primary, missingPart, readablePart});
    },
  );
}
