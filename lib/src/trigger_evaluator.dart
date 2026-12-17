import 'package:analyzer/dart/analysis/utilities.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:build/build.dart';
import 'package:build_runner/src/build/builder_filesystem.dart'
    show BuilderFilesystem;
import 'package:build_runner/src/build/input_tracker.dart' show InputTracker;
import 'package:build_runner/src/build_plan/build_triggers.dart'
    show AnnotationBuildTrigger, BuildTrigger, ImportBuildTrigger;

import 'protocol_messages.dart' show WorkerBuildTrigger;

/// Evaluates a normal action's run-only trigger gate.
///
/// The returned [InputTracker] contains the primary input and every part
/// directive consulted by an annotation trigger (including parts that are not
/// currently readable, such as shared parts that may become readable later).
/// This makes the heuristic itself part of invalidation, matching
/// build_runner's trigger implementation.
Future<bool> evaluateBuildTriggers({
  required List<WorkerBuildTrigger> triggers,
  required AssetId primaryInput,
  required int phase,
  required BuilderFilesystem filesystem,
  required InputTracker inputTracker,
}) async {
  if (triggers.isEmpty) return false;

  inputTracker.add(primaryInput);
  final primarySource = (await filesystem.contentOf(
    primaryInput,
  )).stringValue();
  final primaryUnit = parseString(
    content: primarySource,
    throwIfDiagnostics: false,
  ).unit;
  List<CompilationUnit>? compilationUnits;

  for (final raw in triggers) {
    final trigger = _toBuildTrigger(raw);
    if (trigger.checksParts) {
      compilationUnits ??= await _readCompilationUnits(
        primaryInput: primaryInput,
        primaryUnit: primaryUnit,
        phase: phase,
        filesystem: filesystem,
        inputTracker: inputTracker,
      );
      if (trigger.triggersOn(compilationUnits)) return true;
    } else if (trigger.triggersOn(<CompilationUnit>[primaryUnit])) {
      return true;
    }
  }
  return false;
}

BuildTrigger _toBuildTrigger(WorkerBuildTrigger trigger) =>
    switch (trigger.kind) {
      'import' => ImportBuildTrigger(trigger.value),
      'annotation' => AnnotationBuildTrigger(trigger.value),
      final kind => throw FormatException(
        'unsupported build trigger kind: $kind',
      ),
    };

Future<List<CompilationUnit>> _readCompilationUnits({
  required AssetId primaryInput,
  required CompilationUnit primaryUnit,
  required int phase,
  required BuilderFilesystem filesystem,
  required InputTracker inputTracker,
}) async {
  final result = <CompilationUnit>[primaryUnit];
  for (final directive in primaryUnit.directives) {
    if (directive is! PartDirective) continue;
    final partId = AssetId.resolve(
      Uri.parse(directive.uri.stringValue!),
      from: primaryInput,
    );
    inputTracker.add(partId);
    if (!await filesystem.isReadable(partId, phase, catchInvalidInputs: true)) {
      continue;
    }
    final partSource = (await filesystem.contentOf(partId)).stringValue();
    result.add(
      parseString(content: partSource, throwIfDiagnostics: false).unit,
    );
  }
  return result;
}
