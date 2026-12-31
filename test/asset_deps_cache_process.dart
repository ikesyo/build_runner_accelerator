import 'dart:convert';
import 'dart:io';

import 'package:build/build.dart';
// ignore: implementation_imports
import 'package:build_runner/src/build/library_cycle_graph/asset_deps.dart';
import 'package:build_runner_accelerator/src/asset_deps_cache.dart';
import 'package:crypto/crypto.dart';

void main(List<String> args) {
  if (args.contains('disabled')) {
    if (AssetDepsCache.shared() != null) {
      throw StateError('DEP_CACHE=0 did not disable the cache');
    }
    return;
  }
  final cache = AssetDepsCache.shared()!;
  final id = AssetId('app', 'lib/nested/model.dart');
  final key = cache.keyForDigest(id, '0123456789abcdef');
  final dep = AssetId('app', 'lib/dependency.dart');
  if (args.contains('unavailable')) {
    cache.store(key, AssetDeps([dep]));
    if (cache.lookup(key) != null) {
      throw StateError('An unavailable cache must be a miss');
    }
    return;
  }
  // Poison both retired per-key namespaces with a valid but wrong dependency.
  final sdk = Platform.version.split(' ').first;
  final oldKey = sha256.convert(utf8.encode('$id\n0123456789abcdef'));
  final oldFiles = [
    for (final version in ['v1', 'per-key-v1'])
      File(
        '${Platform.environment['BUILD_RUNNER_ACCELERATOR_CACHE']}'
        '/dep_parse/$version-$sdk/$oldKey.json',
      ),
  ];
  const oldPayload = '{"d":["app|lib/wrong.dart"]}';
  for (final file in oldFiles) {
    file.parent.createSync(recursive: true);
    file.writeAsStringSync(oldPayload);
  }
  if (cache.lookup(key) != null) {
    throw StateError('A retired per-key entry was selected');
  }
  final original = AssetDeps([dep]);
  cache.store(key, original);
  if (!identical(cache.lookup(key), original)) {
    throw StateError('A successful store did not retain the parsed directives');
  }
  if (cache.lookup(cache.keyForDigest(id, 'changed')) != null ||
      cache.lookup(cache.keyForDigest(dep, '0123456789abcdef')) != null) {
    throw StateError('Dependencies crossed an asset or digest boundary');
  }
  final reopened = AssetDepsCache.shared()!;
  final loaded = reopened.lookup(key);
  if (loaded?.deps.single != dep || !identical(loaded, reopened.lookup(key))) {
    throw StateError('Digest-keyed dependency cache did not persist');
  }
  // Fill the edge budget without opening thousands of records. A rollover
  // must still find the original via the pack and admit it again.
  final wide = AssetDeps([
    for (var i = 0; i < 1024; i++) AssetId('app', 'lib/d$i.dart'),
  ]);
  for (var i = 0; i < AssetDepsCache.maxResidentEdges ~/ 1024; i++) {
    reopened.store(reopened.keyForDigest(id, 'v$i'), wide);
  }
  final reloaded = reopened.lookup(key);
  if (reloaded?.deps.single != dep ||
      identical(loaded, reloaded) ||
      !identical(reloaded, reopened.lookup(key))) {
    throw StateError('Rollover lost the original dependency record');
  }
  if (oldFiles.any((file) => file.readAsStringSync() != oldPayload)) {
    throw StateError('A retired cache entry was changed or removed');
  }
}
