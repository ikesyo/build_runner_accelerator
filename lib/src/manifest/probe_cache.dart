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

/// Combines [baseKey] with a three-state suffix returned by
/// [implementationCacheKeySuffix]: `''` (no package imports), `null` (unknown
/// identity, skipping the cache), or `'-<sha256>'`.
String? combineScopedCacheKey(String baseKey, String? suffix) =>
    suffix == null ? null : '$baseKey$suffix';

/// Computes the implementation-identity suffix shared by the probe response
/// and kernel-helper cache keys:
/// - `''` when no request imports a `package:` URI
/// - `null` when any reachable package's identity cannot be established
/// - `'-<sha256>'` mixing the Dart SDK version and sorted package identities
///
/// A probed factory's observable behavior is set by all the code it can reach,
/// so the identity covers mutable (path/local) transitive dependencies — not
/// only the directly probed packages. Entries under the pub cache (hosted/git)
/// are addressed by name plus their versioned directory. Everywhere else the
/// sources under `lib/` are digested. The traversal follows `dev_dependencies`
/// and `dependency_overrides` for the workspace's own packages.
Future<String?> implementationCacheKeySuffix(
  String workspaceRoot,
  String packageConfigPath,
  List<FactoryProbeRequest> requests,
) async {
  final packageNames = <String?>{
    for (final request in requests) _importPackage(request),
  }..remove(null);
  if (packageNames.isEmpty) return '';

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
  return '-${sha256.convert(utf8.encode(keyMaterial))}';
}

Future<Map?> _loadPubspecMap(String root) async {
  try {
    final file = File(p.join(root, 'pubspec.yaml'));
    if (!file.existsSync()) return null;
    final doc = loadYaml(await file.readAsString());
    return doc is Map ? doc : null;
  } on Object {
    return null;
  }
}

/// The workspace's package directories — [root] itself plus every member
/// listed in the root pubspec's `workspace:` section — as canonical paths.
Future<Set<String>?> _workspacePackageDirs(String root) async {
  final doc = await _loadPubspecMap(root);
  if (doc == null) return null;
  final workspace = doc['workspace'];
  return <String>{
    p.canonicalize(root),
    if (workspace is List)
      for (final member in workspace)
        if (member is String) p.canonicalize(p.join(root, member)),
  };
}

/// Dependency names declared in [packageRoot]'s pubspec (`dev_dependencies`
/// only for workspace packages; `dependency_overrides` only for workspace root).
Future<Set<String>?> _dependencyNames(
  String packageRoot, {
  required bool isWorkspacePackage,
  required bool isWorkspaceRoot,
}) async {
  final doc = await _loadPubspecMap(packageRoot);
  if (doc == null) return null;
  return <String>{
    for (final section in [
      'dependencies',
      if (isWorkspacePackage) 'dev_dependencies',
      if (isWorkspaceRoot) 'dependency_overrides',
    ])
      if (doc[section] is Map)
        for (final name in (doc[section] as Map).keys)
          if (name is String) name,
  };
}

/// The package name a `package:` import URI resolves to, or null for other schemes.
String? _importPackage(FactoryProbeRequest request) {
  final import = request.definition.importUri;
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
        .map(
          (file) => (name: p.relative(file.path, from: lib.path), file: file),
        )
        .toList();
    files.sort((a, b) => a.name.compareTo(b.name));
    // The one-shot generator avoids an async round trip per source file.
    final buffer = BytesBuilder(copy: false);
    for (final entry in files) {
      buffer.add(utf8.encode('${entry.name}\x00'));
      buffer.add(entry.file.readAsBytesSync());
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
