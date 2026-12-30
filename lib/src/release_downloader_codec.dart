import 'dart:convert';

/// Lightweight internal request/response codec shared by the launcher and the
/// release downloader entrypoint.
///
/// Keep this file free of archive, crypto, and HTTP imports so the normal
/// launcher startup path stays small.
const invalidReleaseDownloaderInvocationMessage =
    'invalid release downloader invocation';

const _okKey = 'ok';
const _pathKey = 'path';
const _errorKey = 'error';
const _stackKey = 'stack';

class ReleaseDownloaderRequest {
  const ReleaseDownloaderRequest({
    required this.cacheDirectory,
    required this.baseUrl,
    required this.version,
    required this.target,
    required this.binaryName,
  });

  static const argumentCount = 5;

  final String cacheDirectory;
  final String baseUrl;
  final String version;
  final String target;
  final String binaryName;

  List<String> toArguments() => <String>[
    cacheDirectory,
    baseUrl,
    version,
    target,
    binaryName,
  ];

  static ReleaseDownloaderRequest? tryFromArguments(List<String> arguments) {
    if (arguments.length != argumentCount) return null;
    return ReleaseDownloaderRequest(
      cacheDirectory: arguments[0],
      baseUrl: arguments[1],
      version: arguments[2],
      target: arguments[3],
      binaryName: arguments[4],
    );
  }

  factory ReleaseDownloaderRequest.fromArguments(List<String> arguments) {
    final request = tryFromArguments(arguments);
    if (request == null) {
      throw const FormatException(invalidReleaseDownloaderInvocationMessage);
    }
    return request;
  }

  @override
  bool operator ==(Object other) =>
      other is ReleaseDownloaderRequest &&
      other.cacheDirectory == cacheDirectory &&
      other.baseUrl == baseUrl &&
      other.version == version &&
      other.target == target &&
      other.binaryName == binaryName;

  @override
  int get hashCode =>
      Object.hash(cacheDirectory, baseUrl, version, target, binaryName);

  @override
  String toString() =>
      'ReleaseDownloaderRequest('
      'cacheDirectory: $cacheDirectory, '
      'baseUrl: $baseUrl, '
      'version: $version, '
      'target: $target, '
      'binaryName: $binaryName)';
}

class ReleaseDownloaderResponse {
  const ReleaseDownloaderResponse.success(String this.path)
    : ok = true,
      error = null,
      stack = null;

  const ReleaseDownloaderResponse.failure(String this.error, {this.stack})
    : ok = false,
      path = null;

  factory ReleaseDownloaderResponse.fromWire(Object? value) {
    if (value is Map && value[_okKey] == true && value[_pathKey] is String) {
      return ReleaseDownloaderResponse.success(value[_pathKey] as String);
    }
    final error = value is Map ? value[_errorKey] : value;
    final stack = value is Map ? value[_stackKey] : null;
    return ReleaseDownloaderResponse.failure(
      '$error',
      stack: stack is String ? stack : null,
    );
  }

  factory ReleaseDownloaderResponse.decodeOutput(String output) {
    final trimmed = output.trim();
    final lastNewline = trimmed.lastIndexOf('\n');
    final lastLine = lastNewline == -1
        ? trimmed
        : trimmed.substring(lastNewline + 1);
    try {
      return ReleaseDownloaderResponse.fromWire(jsonDecode(lastLine));
    } on FormatException catch (error) {
      throw StateError(
        'release downloader process returned invalid JSON: $output\n$error',
      );
    }
  }

  final bool ok;
  final String? path;
  final String? error;
  final String? stack;

  Map<String, Object> toWire() => ok
      ? <String, Object>{_okKey: true, _pathKey: path!}
      : <String, Object>{
          _okKey: false,
          _errorKey: error!,
          if (stack != null) _stackKey: stack!,
        };

  String encodeJson() => jsonEncode(toWire());

  String unwrapPath() {
    if (ok && path != null) return path!;
    throw StateError(
      'release artifact download failed: $error'
      '${stack != null ? '\n$stack' : ''}',
    );
  }

  @override
  bool operator ==(Object other) =>
      other is ReleaseDownloaderResponse &&
      other.ok == ok &&
      other.path == path &&
      other.error == error &&
      other.stack == stack;

  @override
  int get hashCode => Object.hash(ok, path, error, stack);

  @override
  String toString() => ok
      ? 'ReleaseDownloaderResponse.success($path)'
      : 'ReleaseDownloaderResponse.failure($error'
            '${stack != null ? ', stack: $stack' : ''})';
}
