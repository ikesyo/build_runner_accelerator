part of 'probe.dart';

/// Whether the probe emitter can turn [request] into executable source —
/// a `package:` import and identifier-shaped factory names.
bool isProbeableRequest(FactoryProbeRequest request) {
  if (request.definition.isPostProcess) {
    final postProcess = request.definition.postProcess!;
    return postProcess.import.startsWith('package:') &&
        manifestIdentifierPattern.hasMatch(postProcess.builderFactory);
  }
  final normal = request.definition.normal!;
  return normal.import.startsWith('package:') &&
      normal.builderFactories.every(manifestIdentifierPattern.hasMatch);
}

/// Decodes a probe result and keeps only entries matching their requests.
/// Invalid JSON is treated like an unavailable probe.
Map<String, List<FactoryMapping>> decodeFactoryProbeResponse(
  String source,
  Iterable<FactoryProbeRequest> requests,
) {
  try {
    return decodeFactoryProbeResult(jsonDecode(source), requests);
  } on FormatException {
    return const {};
  }
}

Map<String, List<FactoryMapping>> decodeFactoryProbeResult(
  Object? decoded,
  Iterable<FactoryProbeRequest> requests,
) {
  if (decoded is! Map) return const {};

  final requestsById = <String, FactoryProbeRequest>{
    for (final request in requests) request.id: request,
  };
  final probed = <String, List<FactoryMapping>>{};
  for (final entry in decoded.entries) {
    final request = requestsById[entry.key];
    if (request == null || entry.value is! List) continue;
    final expectedFactories = request.definition.isPostProcess
        ? <String>[request.definition.postProcess!.builderFactory]
        : request.definition.normal!.builderFactories;
    final rawMappings = entry.value as List;
    if (rawMappings.length != expectedFactories.length) continue;
    final mappings = <FactoryMapping>[];
    var valid = true;
    for (var index = 0; index < rawMappings.length; index++) {
      final raw = rawMappings[index];
      if (raw is! Map || raw['factory'] != expectedFactories[index]) {
        valid = false;
        break;
      }
      final rawBuildExtensions = raw['build_extensions'];
      if (rawBuildExtensions is! Map) {
        valid = false;
        break;
      }
      final buildExtensions = <String, List<String>>{};
      for (final extension in rawBuildExtensions.entries) {
        final input = extension.key;
        final outputs = extension.value;
        if (input is! String ||
            outputs is! List ||
            outputs.any((output) => output is! String)) {
          valid = false;
          break;
        }
        buildExtensions[input] = outputs.cast<String>();
      }
      if (!valid) break;
      final rawInputExtensions = raw['input_extensions'];
      final inputExtensions = rawInputExtensions == null
          ? null
          : rawInputExtensions is List &&
                rawInputExtensions.every((input) => input is String)
          ? rawInputExtensions.cast<String>()
          : null;
      if (raw.containsKey('input_extensions') && inputExtensions == null) {
        valid = false;
        break;
      }
      final builderType = raw['builder_type'];
      mappings.add(
        FactoryMapping(
          factory: raw['factory'] as String,
          buildExtensions: buildExtensions,
          inputExtensions: inputExtensions,
          builderType: builderType is String ? builderType : null,
        ),
      );
    }
    if (valid) probed[request.id] = mappings;
  }
  return probed;
}

String _factoryProbeSource(Iterable<FactoryProbeRequest> requests) {
  // These values are later emitted into executable Dart source. Keep the
  // probe boundary as strict as the manifest converter: only package imports
  // and identifier-shaped factory names may cross it. In particular, a raw
  // factory value must never reach the importPrefix.factory expression below.
  final safeRequests = requests
      .where(isProbeableRequest)
      .toList(growable: false);
  final sorted = safeRequests.toList()
    ..sort((left, right) => left.id.compareTo(right.id));
  final imports = <String, String>{};
  for (final request in sorted) {
    final importUri = request.definition.isPostProcess
        ? request.definition.postProcess!.import
        : request.definition.normal!.import;
    imports.putIfAbsent(
      importUri,
      () => 'builderImport' + imports.length.toString(),
    );
  }

  final output = StringBuffer()
    ..writeln('import \'dart:convert\';')
    ..writeln('import \'dart:io\';')
    ..writeln(
      "import 'package:build/build.dart' show Builder, BuilderOptions, PostProcessBuilder;",
    );
  for (final entry in imports.entries) {
    output.writeln(
      'import ' + dartSourceString(entry.key) + ' as ' + entry.value + ';',
    );
  }
  output
    ..writeln()
    ..writeln('void main(List<String> args) {')
    ..writeln('  if (args.length != 2) {')
    ..writeln('    exitCode = 64;')
    ..writeln('    return;')
    ..writeln('  }')
    ..writeln('  File(args[1]).writeAsStringSync(\'ready\');')
    ..writeln('  final result = <String, dynamic>{};');
  for (final request in sorted) {
    final importUri = request.definition.isPostProcess
        ? request.definition.postProcess!.import
        : request.definition.normal!.import;
    final importPrefix = imports[importUri]!;
    final optionsLiteral = dartSourceString(jsonEncode(request.options));
    final builderOptions =
        'BuilderOptions('
        'Map<String, dynamic>.from(jsonDecode($optionsLiteral) as Map), '
        'isRoot: ${request.isRoot})';
    output
      ..writeln('    try {')
      ..writeln('      result[${dartSourceString(request.id)}] = <dynamic>[');
    if (request.definition.isPostProcess) {
      final factory = request.definition.postProcess!.builderFactory;
      output
        ..writeln('      <String, dynamic>{')
        ..writeln('        \'factory\': ${dartSourceString(factory)},')
        ..writeln("        'build_extensions': <String, List<String>>{},")
        ..writeln(
          '        \'input_extensions\': _postProcessInputExtensions('
          '$importPrefix.$factory($builderOptions)),',
        )
        ..writeln('      },');
    } else {
      for (final factory in request.definition.normal!.builderFactories) {
        output
          ..writeln('      _builderEntry(${dartSourceString(factory)},')
          ..writeln('          $importPrefix.$factory($builderOptions)),');
      }
    }
    output
      ..writeln('      ];')
      ..writeln('    } catch (error, stack) {')
      ..writeln('      stderr.writeln(error);')
      ..writeln('      stderr.writeln(stack);')
      ..writeln('    }');
  }
  output
    ..writeln('  File(args.first).writeAsStringSync(jsonEncode(result));')
    ..writeln('}')
    ..writeln()
    ..writeln(
      'Map<String, dynamic> _builderEntry(String factory, Builder builder) => '
      '<String, dynamic>{'
      "'factory': factory,"
      // The instantiated builder's runtime type drives the part-directive
      // pre-filter classification, so capture it next to the mapping.
      "'builder_type': builder.runtimeType.toString(),"
      "'build_extensions': <String, List<String>>{"
      'for (final entry in builder.buildExtensions.entries) '
      'entry.key: entry.value.toList(growable: false),'
      '},'
      '};',
    )
    ..writeln()
    ..writeln(
      'List<String> _postProcessInputExtensions(PostProcessBuilder builder) '
      '=> builder.inputExtensions.toList(growable: false);',
    );
  return output.toString();
}
