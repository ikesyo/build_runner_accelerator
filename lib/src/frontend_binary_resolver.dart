import 'dart:ffi';
import 'dart:io';

import 'package:path/path.dart' as p;

import 'cache_directory.dart';
import 'launcher_process.dart';
import 'release_cache_metadata.dart';
import 'release_downloader_api.dart';

const buildRunnerAcceleratorVersion = '0.24.0';

/// Resolves the native frontend in the same order as the launcher contract:
/// explicit override, workspace output, user cache, then release download.
class FrontendBinaryResolver {
  FrontendBinaryResolver({
    String? environmentCache,
    ReleaseArtifactDownloader? releaseDownloader,
    FrontendReleaseInstaller? releaseInstaller,
  }) : environmentCache =
           environmentCache ??
           Platform.environment['BUILD_RUNNER_ACCELERATOR_CACHE'],
       releaseDownloader = releaseDownloader,
       releaseInstaller = releaseInstaller ?? const LauncherReleaseInstaller();

  final String? environmentCache;
  final ReleaseArtifactDownloader? releaseDownloader;
  final FrontendReleaseInstaller releaseInstaller;

  Future<String?> resolve(String workspaceRoot, {String? dartBinary}) async {
    final override = Platform.environment['BUILD_RUNNER_ACCELERATOR_BIN'];
    if (override != null && override.isNotEmpty) {
      return _existingFile(_resolvePath(override, Directory.current.path));
    }

    final binaryName = Platform.isWindows
        ? 'build_runner_accelerator.exe'
        : 'build_runner_accelerator';
    final workspaceCandidate = p.join(
      workspaceRoot,
      '.dart_tool',
      'build_runner_accelerator',
      'bin',
      binaryName,
    );
    final workspaceBinary = _existingFile(workspaceCandidate);
    if (workspaceBinary != null) return workspaceBinary;

    final target = await detectTarget();

    final configuredDownloader = releaseDownloader;
    if (configuredDownloader != null) {
      return configuredDownloader.ensureInstalled(
        version: buildRunnerAcceleratorVersion,
        target: target,
        binaryName: binaryName,
      );
    }

    final releaseCacheDirectory = cacheDirectory(workspaceRoot);
    final cachedRelease = await ReleaseCacheMetadata.validBinary(
      cacheDirectory: releaseCacheDirectory,
      version: buildRunnerAcceleratorVersion,
      target: target,
      binaryName: binaryName,
    );
    if (cachedRelease != null) return cachedRelease;

    return releaseInstaller.ensureInstalled(
      cacheDirectory: releaseCacheDirectory,
      baseUrl:
          Platform.environment['BUILD_RUNNER_ACCELERATOR_RELEASE_BASE_URL'] ??
          releaseBaseUrl,
      version: buildRunnerAcceleratorVersion,
      target: target,
      binaryName: binaryName,
      dartBinary: dartBinary,
      workingDirectory: workspaceRoot,
    );
  }

  String cacheDirectory(String workspaceRoot) => acceleratorCacheDirectory(
    environmentCache: environmentCache,
    workspaceRoot: workspaceRoot,
  );

  static Future<String> detectTarget() => resolveTarget(
    operatingSystem: Platform.operatingSystem,
    environment: Platform.environment,
    abi: Platform.isLinux || Platform.isMacOS ? _currentAbi() : null,
    readFallbackArchitecture: () async {
      final result = await Process.run('uname', ['-m']);
      return result.exitCode == 0 ? result.stdout.toString().trim() : '';
    },
  );

  /// Maps supported Linux and macOS ABIs to release target architectures.
  /// Returns null for unrecognized or cross-OS ABIs so callers fall back.
  static String? architectureFromAbi(String os, Abi abi) => switch ((os, abi)) {
    ('linux', Abi.linuxX64) || ('macos', Abi.macosX64) => 'x64',
    ('linux', Abi.linuxArm64) || ('macos', Abi.macosArm64) => 'arm64',
    _ => null,
  };

  /// Resolves the release target using environment precedence, then [abi] on
  /// POSIX platforms, and [readFallbackArchitecture] only when both are absent
  /// or unrecognized.
  static Future<String> resolveTarget({
    required String operatingSystem,
    required Map<String, String> environment,
    Abi? abi,
    Future<String> Function()? readFallbackArchitecture,
  }) async {
    final os = switch (operatingSystem) {
      'macos' || 'windows' || 'linux' => operatingSystem,
      _ => throw UnsupportedError(
        'Unsupported operating system: $operatingSystem',
      ),
    };
    var architecture = environment['PROCESSOR_ARCHITECTURE'] ?? '';
    if (os == 'windows') {
      final emulatedArchitecture = environment['PROCESSOR_ARCHITEW6432'] ?? '';
      if (architecture.isEmpty || architecture.toLowerCase() == 'x86') {
        architecture = emulatedArchitecture;
      }
    } else if (architecture.isEmpty) {
      if (abi != null) {
        architecture = architectureFromAbi(os, abi) ?? '';
      }
      if (architecture.isEmpty && readFallbackArchitecture != null) {
        architecture = await readFallbackArchitecture();
      }
    }
    architecture = switch (architecture.toLowerCase()) {
      'aarch64' || 'arm64' || 'armv8' => 'arm64',
      'x86_64' || 'amd64' || 'x64' => 'x64',
      _ => throw UnsupportedError(
        'Unsupported CPU architecture: $architecture',
      ),
    };
    if (os == 'macos' && architecture == 'x64') {
      throw UnsupportedError(
        'macOS Intel (x86_64) is not supported by released frontend artifacts. '
        'Set BUILD_RUNNER_ACCELERATOR_BIN or run dart run build_runner directly.',
      );
    }
    return '$os-$architecture';
  }

  static Abi? _currentAbi() {
    try {
      return Abi.current();
    } on UnsupportedError {
      return null;
    }
  }

  static String? _existingFile(String path) {
    final file = File(path);
    return file.existsSync() ? file.absolute.path : null;
  }

  static String _resolvePath(String path, String base) =>
      p.isAbsolute(path) ? path : p.join(base, path);
}
