part of 'probe.dart';

const _probeCacheVersion = 1;

/// Reads a cached probe response, returning null on a miss. A cached
/// entry is a hit only when it decodes into a valid mapping for every
/// probeable request — a partial response must be reprobed.
Map<String, List<FactoryMapping>>? _readProbeCache(
  File cacheFile,
  List<FactoryProbeRequest> requests,
) {
  try {
    final decoded = jsonDecode(cacheFile.readAsStringSync());
    if (decoded is! Map || decoded['version'] != _probeCacheVersion) {
      return null;
    }
    // Reuse the live response validation path so a stale or malformed entry
    // degrades to a miss instead of trusting cached strings.
    final result = decodeFactoryProbeResult(decoded['response'], requests);
    return _coversAllProbeableRequests(result, requests) ? result : null;
  } on FormatException {
    return null;
  } on FileSystemException {
    return null;
  }
}

/// Whether [decoded] carries a mapping for every request that can be probed
/// at all (the same shape check the probe emitter applies).
bool _coversAllProbeableRequests(
  Map<String, List<FactoryMapping>> decoded,
  List<FactoryProbeRequest> requests,
) {
  final ids = decoded.keys.toSet();
  return requests.every(
    (request) => !isProbeableRequest(request) || ids.contains(request.id),
  );
}

/// Writes [responseText] under [cacheFile] atomically, best-effort.
void _writeProbeCache(File? cacheFile, String responseText) {
  if (cacheFile == null) return;
  try {
    final wrapped = jsonEncode(<String, dynamic>{
      'version': _probeCacheVersion,
      'response': jsonDecode(responseText),
    });
    cacheFile.parent.createSync(recursive: true);
    final temporary = File('${cacheFile.path}.tmp.${pid}');
    temporary.writeAsStringSync(wrapped);
    temporary.renameSync(cacheFile.path);
  } on Object {
    // The probe cache is an optimization; never fail manifest generation.
  }
}

/// Derives the effective probe-cache key by mixing [cacheKey] with the Dart
/// SDK version and an identity for every package in the probed packages'
/// transitive dependency closure. A probed factory's observable behavior
/// is set by all the code it can reach, so the identity must cover mutable
/// (path/local) transitive dependencies — not only the directly probed
/// packages. Entries under the pub cache (hosted/git) are addressed by
/// name plus their versioned directory — they are immutable for a given
/// version. Everywhere else the sources under `lib/` are digested, so
/// editing a factory implementation or any code it depends on invalidates
/// the cached mapping. The traversal follows `dev_dependencies` and
/// `dependency_overrides` for the workspace's own packages — pub resolves
/// those for the workspace, unlike in dependency pubspecs. Returns null
/// when any reachable package's identity cannot be established; the caller
/// then skips the cache entirely.
Future<String?> _implementationScopedCacheKey(
  String workspaceRoot,
  String packageConfigPath,
  String cacheKey,
  List<FactoryProbeRequest> requests,
) async {
  final packageNames = <String?>{
    for (final request in requests) _importPackage(request),
  }..remove(null);
  if (packageNames.isEmpty) return cacheKey;

  Map<String, String> packageRoots;
  try {
    final decoded = jsonDecode(await File(packageConfigPath).readAsString());
    if (decoded is! Map || decoded['packages'] is! List) return null;
    packageRoots = {
      for (final entry in decoded['packages'] as List)
        if (entry is Map &&
            entry['name'] is String &&
            entry['rootUri'] is String)
          entry['name'] as String: entry['rootUri'] as String,
    };
  } on Object {
    return null;
  }

  final workspacePackages = await _workspacePackageDirs(workspaceRoot);
  if (workspacePackages == null) return null;
  final canonicalRoot = p.canonicalize(workspaceRoot);
  final configDir = p.dirname(packageConfigPath);
  final pubCache = _pubCacheDirectory();
  final identities = <String>[];
  final visited = <String>{};
  final queue = packageNames.nonNulls.toList();
  while (queue.isNotEmpty) {
    final name = queue.removeLast();
    if (!visited.add(name)) continue;
    final rootUri = packageRoots[name];
    if (rootUri == null) return null;
    final rootDir = _resolveRootUri(rootUri, configDir);
    if (rootDir == null) return null;
    if (pubCache != null && p.isWithin(pubCache, rootDir)) {
      // Hosted and git pub-cache entries carry the version/commit in the
      // directory name, and their contents are immutable for that identity.
      identities.add('$name@${p.basename(rootDir)}');
    } else {
      final digest = await _libSourcesDigest(rootDir);
      if (digest == null) return null;
      identities.add('$name@$digest');
    }
    final dependencies = await _dependencyNames(
      rootDir,
      isWorkspacePackage: workspacePackages.contains(rootDir),
      isWorkspaceRoot: rootDir == canonicalRoot,
    );
    if (dependencies == null) return null;
    queue.addAll(dependencies);
  }
  identities.sort();
  // The probe compiles and runs factories under the resolved Dart SDK, so
  // the recorded runtime types and mappings can change with it.
  final keyMaterial = 'dart-sdk:${Platform.version}\n${identities.join('\n')}';
  return '$cacheKey-${sha256.convert(utf8.encode(keyMaterial))}';
}

/// The workspace's package directories — [root] itself plus every member
/// listed in the root pubspec's `workspace:` section — as canonical paths,
/// matching the spelling `_findPackageConfigPath` and `_resolveRootUri`
/// produce so membership checks compare like for like. Pub resolves
/// `dev_dependencies` only for these packages, so they are the only ones
/// whose dev dependencies can contribute to the closure. Null when the root
/// pubspec cannot be read, since membership is then unknowable.
Future<Set<String>?> _workspacePackageDirs(String root) async {
  try {
    final file = File(p.join(root, 'pubspec.yaml'));
    if (!file.existsSync()) return null;
    final doc = loadYaml(await file.readAsString());
    if (doc is! Map) return null;
    final dirs = <String>{p.canonicalize(root)};
    final workspace = doc['workspace'];
    if (workspace is List) {
      for (final member in workspace) {
        if (member is String) {
          dirs.add(p.canonicalize(p.join(root, member)));
        }
      }
    }
    return dirs;
  } on Object {
    return null;
  }
}

/// Dependency names declared in [packageRoot]'s pubspec — the packages whose
/// code a factory in this package can reach. `dev_dependencies` qualify only
/// for workspace packages ([isWorkspacePackage]): a non-root pubspec's dev
/// dependencies are neither resolved into the package config nor importable
/// from `lib/`. `dependency_overrides` qualify only for the workspace root
/// ([isWorkspaceRoot]) — the only pubspec whose overrides pub honors. Null
/// when the pubspec cannot be read or parsed, since the closure is then
/// unknowable.
Future<Set<String>?> _dependencyNames(
  String packageRoot, {
  required bool isWorkspacePackage,
  required bool isWorkspaceRoot,
}) async {
  try {
    final file = File(p.join(packageRoot, 'pubspec.yaml'));
    if (!file.existsSync()) return null;
    final doc = loadYaml(await file.readAsString());
    if (doc is! Map) return null;
    final names = <String>{};
    for (final section in [
      'dependencies',
      if (isWorkspacePackage) 'dev_dependencies',
      if (isWorkspaceRoot) 'dependency_overrides',
    ]) {
      final dependencies = doc[section];
      if (dependencies is! Map) continue;
      for (final name in dependencies.keys) {
        if (name is String) names.add(name);
      }
    }
    return names;
  } on Object {
    return null;
  }
}

/// The package name a `package:` import URI resolves to, or null for other
/// schemes (non-package imports can never be emitted into the probe).
String? _importPackage(FactoryProbeRequest request) {
  final import = request.definition.isPostProcess
      ? request.definition.postProcess!.import
      : request.definition.normal!.import;
  if (!import.startsWith('package:')) return null;
  final slash = import.indexOf('/', 'package:'.length);
  return slash < 0 ? null : import.substring('package:'.length, slash);
}

/// Resolves a package_config `rootUri` — absolute or relative to the config
/// file — into a filesystem path, or null when the URI cannot be resolved.
String? _resolveRootUri(String rootUri, String configDir) {
  try {
    // p.fromUri already decodes percent escapes (file: URIs through
    // toFilePath, other URIs through Uri.path); decoding again would throw
    // on paths that literally contain '%'.
    final decoded = p.fromUri(rootUri);
    return p.canonicalize(
      p.isAbsolute(decoded) ? decoded : p.join(configDir, decoded),
    );
  } on Object {
    return null;
  }
}

/// Digest of every Dart source under the package's `lib/` — the identity of
/// a mutable (path/local) package for cache purposes.
Future<String?> _libSourcesDigest(String packageRoot) async {
  try {
    final lib = Directory(p.join(packageRoot, 'lib'));
    if (!lib.existsSync()) return null;
    final files = await lib
        .list(recursive: true)
        .where((entity) => entity is File && entity.path.endsWith('.dart'))
        .cast<File>()
        .toList();
    files.sort(
      (a, b) => p
          .relative(a.path, from: lib.path)
          .compareTo(p.relative(b.path, from: lib.path)),
    );
    final buffer = BytesBuilder(copy: false);
    for (final file in files) {
      buffer.add(utf8.encode('${p.relative(file.path, from: lib.path)}\x00'));
      buffer.add(await file.readAsBytes());
      buffer.addByte(0);
    }
    return sha256.convert(buffer.toBytes()).toString();
  } on Object {
    return null;
  }
}

/// The pub cache root, using the same precedence as the Dart tools.
String? _pubCacheDirectory() {
  final override = Platform.environment['PUB_CACHE'];
  if (override != null && override.isNotEmpty) {
    return p.normalize(p.absolute(override));
  }
  if (Platform.isWindows) {
    final localAppData = Platform.environment['LOCALAPPDATA'];
    return localAppData == null
        ? null
        : p.normalize(p.join(localAppData, 'Pub', 'Cache'));
  }
  final home = Platform.environment['HOME'];
  return home == null ? null : p.normalize(p.join(home, '.pub-cache'));
}
