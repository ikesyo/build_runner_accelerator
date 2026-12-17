import 'package:build/build.dart';
import 'dart:io';

void _record(BuildStep step, String builder) {
  final history = Platform.environment['SHARED_ACTION_HISTORY'];
  if (history != null) {
    File(
      history,
    ).writeAsStringSync('$builder:${step.inputId}\n', mode: FileMode.append);
  }
}

Builder first(BuilderOptions options) => _Contributor(false);
Builder second(BuilderOptions options) => _Contributor(true);
Builder summary(BuilderOptions options) => _Summary();
Builder optionalPayload(BuilderOptions options) => _OptionalPayload();

class _OptionalPayload implements Builder {
  @override
  Map<String, List<String>> get buildExtensions => {
    '.dart': ['.optional.txt'],
  };
  @override
  Future<void> build(BuildStep step) async {
    final source = await step.readAsString(step.inputId);
    final history = Platform.environment['SHARED_OPTIONAL_HISTORY'];
    if (history != null) {
      File(history).writeAsStringSync(
        '${step.inputId}:${source.length}\n',
        mode: FileMode.append,
      );
    }
    await step.writeAsString(step.allowedOutputs.single, source);
  }
}

class _Contributor implements Builder {
  _Contributor(this.second);
  final bool second;
  @override
  Map<String, List<String>> get buildExtensions => {
    '.dart': second ? [] : ['.first.txt'],
  };
  @override
  Future<void> build(BuildStep step) async {
    _record(step, second ? 'second' : 'first');
    final source = await step.readAsString(step.inputId);
    final sink = await step.librarySourceSink;
    if (sink == null) return;
    if (source.contains('// imports-only')) {
      if (!second) {
        sink.addImport(
          'dart:math',
          as: '${sink.importPrefix}math',
          show: ['pi'],
        );
      }
    } else if (!source.contains('// empty')) {
      if (second) {
        final library = await step.resolver.libraryFor(step.inputId);
        final seesFirst = library.classes.any(
          (element) => element.name == 'FirstGenerated',
        );
        sink.add('const seesFirst = $seesFirst; class SecondGenerated {}');
      } else {
        if (source.contains('// optional')) {
          final payload = await step.readAsString(
            step.inputId.changeExtension('.optional.txt'),
          );
          sink.add('const optionalLength = ${payload.length};');
        }
        if (source.contains('// imports')) {
          final prefix = '${sink.importPrefix}math';
          sink.addImport('dart:math', as: prefix, show: ['pi']);
          sink.add('const importedMarker = $prefix.pi;');
        }
        // Marker text in a string literal must never be parsed as codec framing.
        sink.add(
          "const markerText = '''\n// === shared_parts_app:first imports.\n''';\nclass FirstGenerated {}",
        );
      }
    }
    if (!second)
      await step.writeAsString(
        step.inputId.changeExtension('.first.txt'),
        source,
      );
    if (source.contains('// fail') ||
        (source.contains('// replay-failure') && source.contains('part ')))
      throw StateError('requested shared-part failure');
  }
}

AssetId _sharedPartId(AssetId inputId) {
  final partPath = inputId.changeExtension('.part.dart').path;
  final path = partPath.startsWith('lib/')
      ? 'lib/_br_/${partPath.substring('lib/'.length)}'
      : '_br_/$partPath';
  return AssetId(inputId.package, path);
}

class _Summary implements Builder {
  @override
  Map<String, List<String>> get buildExtensions => {
    '.dart': ['.summary'],
  };
  @override
  Future<void> build(BuildStep step) async {
    _record(step, 'summary');
    final library = await step.resolver.libraryFor(step.inputId);
    final names = library.classes.map((element) => element.name).toList()
      ..sort();
    final partId = _sharedPartId(step.inputId);
    final readable = await step.canRead(partId);
    final partContent = readable ? await step.readAsString(partId) : '';
    final hasFirst = readable && partContent.contains('FirstGenerated');
    final hasSecond = readable && partContent.contains('SecondGenerated');
    await step.writeAsString(
      step.allowedOutputs.single,
      '${names.join(',')}\n'
      'part readable=$readable first=$hasFirst second=$hasSecond\n',
    );
  }
}
