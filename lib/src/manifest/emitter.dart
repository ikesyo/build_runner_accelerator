import 'dart:convert';
import 'dart:io';

import 'model.dart';
import 'source.dart';
import 'shared_parts_source.dart';

const _manifestVersion = 11;

/// Writes just the worker entrypoint. `generate_builder_manifest` emits it
/// early — before the factory probe — so the frontend can overlap the
/// synchronous worker AOT compile with the probe window. The catalog must be
/// a superset of the final manifest's entries: an entry that later drops out
/// (a builder that fails conversion) only wastes the overlapping compile.
Future<void> emitWorkerEntrypoint(
  String workerEntrypoint,
  Iterable<CatalogEntry> catalogEntries, {
  List<String> experiments = const [],
}) async {
  final workerFile = File(workerEntrypoint);
  await workerFile.parent.create(recursive: true);
  final source = workerSource(catalogEntries, experiments: experiments);
  // Keep an identical early catalog untouched so an overlapping early kernel
  // compile does not see its entrypoint's mtime advance mid-compile.
  if (!await _hasWorkerSource(workerFile, source)) {
    await _writeAtomically(workerFile, source);
  }
}

/// Publishes each artifact atomically, binding the manifest to its worker source.
Future<void> emitManifestArtifacts({
  required String manifestPath,
  required String workerEntrypoint,
  required String fingerprint,
  required Iterable<Map<String, dynamic>> builders,
  required Iterable<Map<String, dynamic>> definitions,
  required Iterable<CatalogEntry> catalogEntries,
  required String triggerDigest,
  required Map<String, dynamic> assetSources,
  List<String> experiments = const [],
}) async {
  final manifestFile = File(manifestPath);
  final workerFile = File(workerEntrypoint);
  await manifestFile.parent.create(recursive: true);
  await workerFile.parent.create(recursive: true);
  final source = workerSource(catalogEntries, experiments: experiments);
  // Keep the worker's dependency stamp valid when the finalized catalog
  // produces the same source as the entrypoint used for the manifest probes.
  if (!await _hasWorkerSource(workerFile, source)) {
    await _writeAtomically(workerFile, source);
  }
  final manifest = <String, dynamic>{
    'version': _manifestVersion,
    'fingerprint': fingerprint,
    'trigger_digest': triggerDigest,
    'worker_entrypoint': workerFile.absolute.path,
    'worker_source_digest': workerSourceDigest(source),
    'builders': builders.toList(),
    'definitions': definitions.toList(),
    'asset_sources': assetSources,
  };
  await _writeAtomically(manifestFile, jsonEncode(manifest) + '\n');
}

Future<bool> _hasWorkerSource(File file, String source) async {
  try {
    return await file.readAsString() == source;
  } on FileSystemException {
    return false;
  }
}

/// FNV-1a over UTF-8, matching Rust's manifest `worker_source_digest` identity.
String workerSourceDigest(String source) {
  var hash = 0xcbf29ce484222325;
  for (final byte in utf8.encode(source)) {
    hash = (hash ^ byte) * 0x100000001b3;
  }
  return (hash >>> 32).toRadixString(16).padLeft(8, '0') +
      (hash & 0xffffffff).toRadixString(16).padLeft(8, '0');
}

String workerSource(
  Iterable<CatalogEntry> entries, {
  List<String> experiments = const [],
}) {
  final sorted = entries.toList()
    ..sort((left, right) => left.id.compareTo(right.id));
  final imports = <String, String>{};
  for (final entry in sorted) {
    imports.putIfAbsent(
      entry.importUri,
      () => 'builderImport' + imports.length.toString(),
    );
  }

  final output = StringBuffer()
    ..writeln(
      "import 'package:build/build.dart' show BuilderFactory, PostProcessBuilderFactory;",
    )
    ..writeln("import 'package:build_runner_accelerator/src/worker.dart';");
  if (experiments.isNotEmpty)
    output.writeln(
      "import 'package:build/experiments.dart' show withEnabledExperiments;",
    );
  final sharedParts = sorted.any((entry) => entry.addsToLibrary);
  if (sharedParts) {
    output.writeln(sharedPartsImports);
  }
  for (final entry in imports.entries) {
    output.writeln(
      'import ' + dartSourceString(entry.key) + ' as ' + entry.value + ';',
    );
  }
  output
    ..writeln()
    ..writeln(
      'Future<void> main(List<String> args) => ${experiments.isEmpty ? '' : 'withEnabledExperiments(() => '}runWorker(',
    )
    ..writeln('  arguments: args,')
    ..write(
      sharedParts
          ? '  sharedPartEncoder: encodeSharedPart,\n  sharedPartStepFactory: createSharedPartStep,\n'
          : '',
    );

  void emitCatalog(String field, String typeName, bool postProcess) {
    output.writeln('  $field: <String, $typeName>{');
    for (final entry in sorted.where((e) => e.isPostProcess == postProcess)) {
      output.writeln(
        '    ${dartSourceString(entry.id)}: ${imports[entry.importUri]!}.${entry.factory},',
      );
    }
    output.writeln('  },');
  }

  emitCatalog('catalog', 'BuilderFactory', false);
  emitCatalog('postProcessCatalog', 'PostProcessBuilderFactory', true);
  output.writeln(
    experiments.isEmpty
        ? ');'
        : '), const [${experiments.map(dartSourceString).join(', ')}]);',
  );
  if (sharedParts) output.writeln(sharedPartsImplementation);
  return output.toString();
}

Future<void> _writeAtomically(File file, String contents) async {
  final temporary = File(file.path + '.tmp.' + pid.toString());
  await temporary.writeAsString(contents);
  await temporary.rename(file.path);
}
