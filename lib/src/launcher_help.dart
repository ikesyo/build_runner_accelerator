/// Public launcher help. Informational requests never invoke the native frontend.
String launcherHelpFor(String? command) {
  if (command == null) return _overview;
  final buffer = StringBuffer()
    ..writeln(_descriptions[command])
    ..writeln()
    ..writeln('Usage: build_runner_accelerator $command [options]')
    ..writeln()
    ..writeln('Global options:')
    ..write(_globalOptions)
    ..writeln()
    ..writeln('Command options:')
    ..write(_workerOptions);
  if (command == 'build' || command == 'watch') {
    buffer.write(_buildOptions);
  }
  switch (command) {
    case 'build':
      buffer.write(
        '''  --only-check           Report I/M/U differences; exit 1 if outputs differ
  --keep-modified-outputs Retain modified outputs until the producer reruns
  --workspace            Build all Pub workspace packages (supported subset)

Output policies are mutually exclusive and support normal-builder demand only.
Workspace builds exclude filters and output policies; optional and
shared-part builders are unsupported in workspaces.
''',
      );
    case 'watch':
      buffer.write(
        '''  --interval-ms N        Debounce interval (positive integer)
  --workspace            Watch all Pub workspace packages (supported subset)

Workspace watch excludes filters, optional builders and shared parts.
Restart watch after builder application, topology or membership changes.
Watch after retained output history is unsupported.
''',
      );
    case 'prewarm':
      buffer.write(
        '''  --background           Prepare caches in a detached process
  --workspace            Prepare caches for all Pub workspace packages (supported subset)

Prepares caches without running builders. Build filters and output policies are
unsupported. Optional and shared-part builders are unsupported in workspaces.
''',
      );
  }
  buffer.write('''
Unsupported requests fail; stock build_runner is never started.
Configuration and compatibility limits:
https://github.com/ikesyo/build_runner_accelerator/blob/main/docs/launcher-and-release.md
State recovery and migration:
https://github.com/ikesyo/build_runner_accelerator/blob/main/docs/compatibility-cleanup.md#safe-recovery
''');
  return buffer.toString();
}

const _descriptions = {
  'build':
      'Builds the current package with the native frontend and a Dart worker.',
  'watch': 'Continuously builds the current package.',
  'prewarm': 'Prepares worker and analysis caches without running builders.',
};

const _globalOptions = '''  -h, --help             Print this usage information
  --version              Print the accelerator version
  --root PATH            Workspace directory
  --dart PATH            Dart SDK executable used by the worker
''';

const _workerOptions =
    '''  --jobs N               Worker count (positive integer)
  --force-aot            Force the AOT worker
  --force-jit            Force the non-AOT worker
  -r, --[no-]release     Select builder release settings
  -c, --config NAME      Select build.<name>.yaml
  --define BUILDER=OPTION=VALUE
                         Override a builder option
  --enable-experiment NAME
                         Enable Dart experiments; repeat or comma-separate
''';

const _buildOptions =
    '''  --build-filter PATTERN Select outputs; repeat or comma-separate
  --api-cutoff BUILDER   Opt a builder into API-signature early cutoff
                         (ADR 0056, no effect yet); repeatable
  -d, --delete-conflicting-outputs
                         Accepted retired stock flags; no effect
''';

const _overview =
    '''A Rust-accelerated frontend for build_runner.

Usage: build_runner_accelerator <command> [options]

Global options:
$_globalOptions
Available commands:
  build          Builds the current package (default when omitted)
  watch          Continuously builds the current package
  prewarm        Prepares worker and analysis caches
  help           Prints help for the accelerator or a command

Run "build_runner_accelerator help <command>" for more information about a command.

Unsupported requests fail; stock build_runner is never started.
Run dart run build_runner directly for stock-only features such as clean,
serve, run, test, stop, --output and logging options.
''';
