#!/usr/bin/env python3
"""Consolidated API-cutoff correctness suite: diff, watch, generated-part, and workspace."""
import atexit
import fcntl
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import time

from correctness_groups import PreparedFixture, run_groups


REPO = Path(__file__).resolve().parents[1]
SCRIPT_DIR = Path(__file__).resolve().parent
FIXTURE_DIR = REPO / 'fixtures/api_cutoff_app'
LOCKFILE_SOURCE = REPO / 'pubspec.lock'
FANOUT_GENERATOR = SCRIPT_DIR / 'generate_api_cutoff_fanout_fixture.sh'

DART = os.environ.get('DART_BIN') or str(REPO / '.toolchains/dart-wrapper')
PUB_CACHE = os.environ.get('PUB_CACHE') or str(REPO / '.pub-cache')
NATIVE = os.environ.get('BUILD_RUNNER_ACCELERATOR_BIN') or str(
    REPO / 'rust/target/debug/build_runner_accelerator')

DIFF_OUTPUTS = (
    'lib/consumer.summary.txt', 'lib/consumer.echo.txt',
    'lib/consumer.probe.txt', 'lib/consumer.ast.txt', 'lib/consumer.combined.txt',
)
DIFF_CUTOFF_FLAGS = (
    '--api-cutoff', 'api_cutoff_app:summary', '--api-cutoff', 'api_cutoff_app:echo',
    '--api-cutoff', 'api_cutoff_app:probe', '--api-cutoff', 'api_cutoff_app:ast',
)
PRODUCER_PKG = 'ws_api_cutoff_producer'
CONSUMER_A_PKG = 'ws_api_cutoff_consumer_a'
CONSUMER_B_PKG = 'ws_api_cutoff_consumer_b'
WS_SUMMARY_BUILDER = f'{PRODUCER_PKG}:summary'

_ACTIVE_WATCHES = set()
_templates = None


def _cleanup_active_watches():
    for handle in list(_ACTIVE_WATCHES):
        try:
            handle.stop()
        except BaseException:
            pass


atexit.register(_cleanup_active_watches)


def positive_int_env(name, default):
    raw = os.environ.get(name)
    if not raw:
        return default
    if not re.fullmatch(r'[1-9][0-9]*', raw):
        raise ValueError(f'invalid {name}={raw!r}; expected a positive integer')
    return int(raw)


def base_env(extra=None):
    env = dict(os.environ)
    env.setdefault('PUB_CACHE', PUB_CACHE)
    env['DART_SUPPRESS_ANALYTICS'] = 'true'
    if extra:
        env.update(extra)
    return env


def tail_text(text, lines=80):
    return '\n'.join(text.splitlines()[-lines:])


def yaml_quoted_path(path):
    return '"' + str(path).replace('\\', '\\\\').replace('"', '\\"') + '"'


def rewrite_repo_path(pubspec_path):
    source = pubspec_path.read_text()
    target = '    path: ../..'
    assert source.count(target) == 1, f'expected unique repo path in {pubspec_path}'
    pubspec_path.write_text(source.replace(target, f'    path: {yaml_quoted_path(REPO)}', 1))


class CommandResult:
    """Completed command with combined output, mirroring subprocess.run."""

    def __init__(self, returncode, stdout):
        self.returncode = returncode
        self.stdout = stdout


def run_logged(args, *, cwd, env, log_path, timeout):
    """Run a command in its own process group, streaming output to a log.

    On timeout the whole process group is terminated, so compiler and
    worker descendants cannot outlive the command or leak into later
    groups; the partial log is preserved either way. Returns a
    CommandResult; a timeout is reported as exit code 124.
    """
    log_path = Path(log_path)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with log_path.open('w') as stream:
        proc = subprocess.Popen(args, cwd=cwd, env=env, text=True,
                                stdout=stream, stderr=subprocess.STDOUT,
                                start_new_session=True)
        try:
            returncode = proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            # Terminate the whole group, not just the leader: a descendant
            # that ignores SIGTERM must still receive SIGKILL, and the log
            # is only final once every group member is gone.
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
            returncode = 124
        except BaseException:
            # Interrupts and exits must not strand the command: it runs in
            # its own session, so terminal signals never reach it. The
            # native supervisor runs the real build in a separate process
            # group and forwards SIGTERM to it, so terminate gracefully
            # first and only fall back to SIGKILL once that window passes.
            if proc.poll() is None:
                try:
                    os.killpg(proc.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    pass
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()
            raise
    return CommandResult(returncode, log_path.read_text(errors='replace'))


def pub_get(root, log_path=None):
    args = [DART, '--suppress-analytics', 'pub', 'get']
    if os.environ.get('PUB_GET_OFFLINE') == '1':
        args.append('--offline')
    timeout = positive_int_env('VERIFY_PUB_GET_TIMEOUT_SECONDS', 180)
    lock_file = REPO / '.dart_tool/worker-pub-get.lock'
    lock_file.parent.mkdir(parents=True, exist_ok=True)
    with lock_file.open('a') as lock:
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
        result = run_logged(args, cwd=root, env=base_env(),
                            log_path=Path(root) / '.dart_tool' / 'api-cutoff-pub-get.log',
                            timeout=timeout)
    if log_path is not None:
        log_path = Path(log_path)
        log_path.parent.mkdir(parents=True, exist_ok=True)
        log_path.write_text(result.stdout)
    assert result.returncode == 0, f'pub get failed for {root} (exit {result.returncode}):\n{tail_text(result.stdout)}'
    return result.stdout


def run_stock(root, flags, log_path):
    timeout = positive_int_env('VERIFY_BUILD_TIMEOUT_SECONDS', 300)
    log_path = Path(log_path)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    result = run_logged([DART, '--suppress-analytics', 'run', 'build_runner', *flags],
                        cwd=root, env=base_env(), log_path=log_path, timeout=timeout)
    assert result.returncode == 0, f'stock build failed ({log_path.name}, exit {result.returncode}):\n{tail_text(result.stdout)}'
    return result.stdout


def run_native(root, flags, log_path, *, metrics=True, extra_env=None, check=True):
    timeout = positive_int_env('VERIFY_BUILD_TIMEOUT_SECONDS', 300)
    log_path = Path(log_path)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    env_overrides = {'BUILD_RUNNER_ACCELERATOR_METRICS': '1'} if metrics else {}
    if extra_env:
        env_overrides.update(extra_env)
    result = run_logged([NATIVE, 'build', '--root', str(root), '--dart', DART, *flags],
                        cwd=root, env=base_env(env_overrides), log_path=log_path, timeout=timeout)
    if check:
        assert result.returncode == 0, f'native build failed ({log_path.name}, exit {result.returncode}):\n{tail_text(result.stdout)}'
    return result.returncode, result.stdout


def edit_unique(path, old, new):
    path = Path(path)
    source = path.read_text()
    assert source.count(old) == 1, f'edit anchor not unique in {path}: {old!r}'
    path.write_text(source.replace(old, new, 1))


def edit_literal(path, old, new):
    edit_unique(path, f"'{old}'", f"'{new}'")


def snapshot_tree(root):
    root = Path(root)
    return {p.relative_to(root).as_posix(): p.read_bytes()
            for p in sorted(root.rglob('*')) if p.is_file()}


def compare_trees(left, right, subpaths=('lib',), label=''):
    prefix = f'{label}: ' if label else ''
    for subpath in subpaths:
        left_files = snapshot_tree(Path(left) / subpath)
        right_files = snapshot_tree(Path(right) / subpath)
        if set(left_files) != set(right_files):
            only_left = sorted(set(left_files) - set(right_files))
            only_right = sorted(set(right_files) - set(left_files))
            raise AssertionError(f'{prefix}{subpath} file set differs between {left} and {right}: '
                                 f'only_left={only_left} only_right={only_right}')
        for rel, expected_bytes in left_files.items():
            if right_files[rel] != expected_bytes:
                raise AssertionError(f'{prefix}file differs between {left} and {right}: {subpath}/{rel}')


def assert_same_file(expected, actual, label=''):
    expected, actual = Path(expected), Path(actual)
    prefix = f'{label}: ' if label else ''
    assert expected.is_file(), f'{prefix}missing expected file: {expected}'
    assert actual.is_file(), f'{prefix}missing actual file: {actual}'
    assert expected.read_bytes() == actual.read_bytes(), f'{prefix}file mismatch: {expected} vs {actual}'


def assert_contains(text_or_path, fragment, label=''):
    if isinstance(text_or_path, Path):
        label = label or text_or_path.name
        text = text_or_path.read_text()
    else:
        text = text_or_path
    assert fragment in text, f'{label}: does not contain {fragment!r}\n{tail_text(text)}'


def assert_not_contains(text_or_path, fragment, label=''):
    if isinstance(text_or_path, Path):
        label = label or text_or_path.name
        text = text_or_path.read_text()
    else:
        text = text_or_path
    assert fragment not in text, f'{label}: unexpectedly contains {fragment!r}\n{tail_text(text)}'


def count_builder_runs(log_text, pkg, builder):
    marker = f'Dart action metrics: {{"builder":"{pkg}:{builder}"'
    return sum(1 for line in log_text.splitlines() if marker in line)


def assert_cutoff_metrics(log_text, builder, stage, fragment, label=''):
    marker = f'Rust cutoff metrics: stage={stage} builder={builder}'
    line = next((entry for entry in log_text.splitlines() if marker in entry), None)
    assert line is not None, f'{label}: has no stage={stage} cutoff metrics line\n{tail_text(log_text)}'
    assert fragment in line, f'{label}: stage={stage} line lacks {fragment!r}: {line}'


def assert_dispatch(log_text, pkg, builder, expected, replay=0, label=''):
    prefix = f'Rust execution metrics: builder={pkg}:{builder} '
    lines = log_text.splitlines()
    if expected == 0:
        assert not any(prefix in line for line in lines), f'{label}: unexpectedly dispatched {builder}\n{tail_text(log_text)}'
        return
    exact = f'{prefix}dispatched={expected} replay_dispatched={replay}'
    assert exact in lines, f'{label}: expected {expected} {builder} dispatches ({replay} on replay)\n{tail_text(log_text)}'


class WatchHandle:
    """Manage a live native watch process group and quiescence polling."""

    def __init__(self, root, flags, log_path):
        self.root = Path(root)
        self.log_path = Path(log_path)
        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self.stopped = False
        self.stream = self.log_path.open('wb')
        try:
            self.proc = subprocess.Popen(
                [NATIVE, 'watch', '--root', str(self.root), '--dart', DART, *flags],
                cwd=self.root, env=base_env({'BUILD_RUNNER_ACCELERATOR_METRICS': '1'}),
                stdout=self.stream, stderr=subprocess.STDOUT, start_new_session=True)
        except BaseException:
            self.stream.close()
            raise
        _ACTIVE_WATCHES.add(self)

    def read_log(self):
        return self.log_path.read_text(errors='replace')

    def _poll_iterations(self):
        return (positive_int_env('VERIFY_WATCH_TIMEOUT_SECONDS', 300) * 1000) // 250 + 3

    def wait_for_initial_build(self):
        summary_file = self.root / 'lib/consumer.summary.txt'
        for _ in range(self._poll_iterations()):
            text = self.read_log()
            if 'Watching ' in text and summary_file.is_file():
                return
            assert self.proc.poll() is None, (
                f'watch process exited during startup (exit {self.proc.returncode}):\n{tail_text(text, 160)}')
            time.sleep(0.25)
        raise AssertionError(f'watch startup timed out:\n{tail_text(self.read_log(), 160)}')

    def wait_for_stable_state(self, expected_rebuilds, expected_completed):
        stable_samples = 0
        last_signature = None
        for _ in range(self._poll_iterations()):
            raw = self.log_path.read_bytes()
            text = raw.decode('utf-8', errors='replace')
            lines = text.splitlines()
            rebuilds = sum(1 for line in lines if 'Change detected; rebuilding' in line)
            completed = sum(1 for line in lines if 'Build completed (Rust frontend)' in line)
            if rebuilds > expected_rebuilds or completed > expected_completed:
                raise AssertionError(
                    f'watch observed extra work (rebuilds={rebuilds} completed={completed}; '
                    f'expected={expected_rebuilds}/{expected_completed}):\n{tail_text(text, 160)}')
            if rebuilds == expected_rebuilds and completed == expected_completed:
                signature = (rebuilds, completed, len(raw))
                stable_samples = stable_samples + 1 if signature == last_signature else 0
                if stable_samples >= 8:
                    assert self.proc.poll() is None, (
                        f'watch process exited before the stable sample '
                        f'(exit {self.proc.returncode}):\n{tail_text(text, 160)}')
                    return text
                last_signature = signature
            else:
                stable_samples, last_signature = 0, None
            assert self.proc.poll() is None, (
                f'watch process exited during rebuild (exit {self.proc.returncode}):\n{tail_text(text, 160)}')
            time.sleep(0.25)
        raise AssertionError(
            f'watch state did not settle at rebuild/completion counts '
            f'{expected_rebuilds}/{expected_completed}:\n{tail_text(self.read_log(), 160)}')

    def stop(self):
        _ACTIVE_WATCHES.discard(self)
        if self.stopped:
            return
        self.stopped = True
        grace = positive_int_env('VERIFY_TIMEOUT_GRACE_SECONDS', 5)
        try:
            try:
                os.killpg(self.proc.pid, signal.SIGTERM)
            except (ProcessLookupError, PermissionError):
                pass
            try:
                self.proc.wait(timeout=grace)
            except subprocess.TimeoutExpired:
                pass
        finally:
            try:
                try:
                    os.killpg(self.proc.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
                self.proc.wait()
            finally:
                self.stream.close()


class Templates:
    """Lazy process-local PreparedFixture templates and shared fanout source."""

    def __init__(self, tmp):
        self.root = tmp / 'templates'
        self.root.mkdir(parents=True, exist_ok=True)
        self.use_prepared = os.environ.get('VERIFY_PREPARED_FIXTURES', '1') != '0'
        self._fanout_src = None
        self.api_cutoff_app = PreparedFixture(self.root / 'api_cutoff_app')
        self.generated_part_ordinary = PreparedFixture(self.root / 'generated_part_ordinary')
        self.generated_part_mixed = PreparedFixture(self.root / 'generated_part_mixed')
        self.combining_part = PreparedFixture(self.root / 'combining_part')
        self.conditional_closure = PreparedFixture(self.root / 'conditional_closure')
        self.workspace = PreparedFixture(self.root / 'workspace')
        self._combining_src = None

    def fanout_src(self):
        if self._fanout_src is None:
            dest = self.root / 'fanout_src'
            result = subprocess.run(['bash', str(FANOUT_GENERATOR), '3', str(dest)],
                                    cwd=REPO, env=base_env({'GENERATED_PART': '1'}),
                                    text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180)
            (self.root / 'generate.log').write_text(result.stdout)
            assert result.returncode == 0, f'fanout fixture generation failed:\n{tail_text(result.stdout)}'
            self._fanout_src = dest
        return self._fanout_src

    def combining_src(self):
        if self._combining_src is None:
            dest = self.root / 'combining_src'
            result = subprocess.run(['bash', str(FANOUT_GENERATOR), '3', str(dest)],
                                    cwd=REPO, env=base_env({'COMBINING_PART': '1'}),
                                    text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180)
            (self.root / 'generate-combining.log').write_text(result.stdout)
            assert result.returncode == 0, f'combining fixture generation failed:\n{tail_text(result.stdout)}'
            self._combining_src = dest
        return self._combining_src

    def copy(self, fixture, dest, prepare_fn):
        if self.use_prepared:
            fixture.copy(dest, prepare_fn)
        else:
            prepare_fn(dest)


def prepare_api_cutoff_app(dest):
    dest = Path(dest)
    (dest / 'lib').mkdir(parents=True, exist_ok=True)
    shutil.copy2(FIXTURE_DIR / 'pubspec.yaml', dest / 'pubspec.yaml')
    shutil.copy2(LOCKFILE_SOURCE, dest / 'pubspec.lock')
    shutil.copy2(FIXTURE_DIR / 'build.yaml', dest / 'build.yaml')
    shutil.copytree(FIXTURE_DIR / 'lib', dest / 'lib', dirs_exist_ok=True)
    rewrite_repo_path(dest / 'pubspec.yaml')
    pub_get(dest)


def apply_generated_part_ordinary_mutations(dest):
    dest = Path(dest)
    edit_unique(dest / 'lib/shared.dart', '  int compute',
                "  String partMethod() => 'method-v1';\n  String partBody() => 'part-body-v1';\n\n  int compute")
    builder = dest / 'lib/builder.dart'
    write_anchor = "    await buildStep.writeAsString(\n      buildStep.inputId.changeExtension('.g.dart'),"
    edit_unique(builder, write_anchor,
                "    final method = source.contains(\"'method-v2'\") ? 'partUpdated' : 'partGreeting';\n"
                "    final body = source.contains(\"'part-body-v2'\") ? 'changed body' : 'generated part';\n"
                + write_anchor)
    edit_unique(builder, "String partGreeting() => 'generated part';", "String $method() => '$body';")


def prepare_generated_part_ordinary(dest):
    dest = Path(dest)
    shutil.copytree(_templates.fanout_src(), dest)
    apply_generated_part_ordinary_mutations(dest)
    shutil.copy2(LOCKFILE_SOURCE, dest / 'pubspec.lock')
    pub_get(dest)


def apply_combining_part_mutations(dest):
    dest = Path(dest)
    edit_unique(dest / 'lib/shared.dart', '  int compute',
                "  String partMethod() => 'method-v1';\n  String partBody() => 'part-body-v1';\n\n  int compute")
    builder = dest / 'lib/builder.dart'
    write_anchor = "    await buildStep.writeAsString(\n      buildStep.inputId.changeExtension('.one.g.part'),"
    edit_unique(builder, write_anchor,
                "    final method = source.contains(\"'method-v2'\") ? 'partUpdated' : 'partGreeting';\n"
                "    final body = source.contains(\"'part-body-v2'\") ? 'changed body' : 'generated part';\n"
                + write_anchor)
    edit_unique(builder,
                "buildStep.inputId.changeExtension('.one.g.part'),\n"
                "      '/// Part generated for the shared library.\\n'\n"
                "      'mixin _SharedParts {\\n'\n"
                "      \"  String partGreeting() => 'generated part';\\n\"",
                "buildStep.inputId.changeExtension('.one.g.part'),\n"
                "      '/// Part generated for the shared library.\\n'\n"
                "      'mixin _SharedParts {\\n'\n"
                "      \"  String $method() => '$body';\\n\"")


def prepare_combining_part(dest):
    dest = Path(dest)
    shutil.copytree(_templates.combining_src(), dest)
    apply_combining_part_mutations(dest)
    shutil.copy2(LOCKFILE_SOURCE, dest / 'pubspec.lock')
    pub_get(dest)


MIXED_BUILD_YAML_INSERT = """      api_cutoff_fanout_app:contributor:
        generate_for: [lib/mixed.dart]
builders:
  contributor:
    import: "package:api_cutoff_fanout_app/builder.dart"
    builder_factories: [contributorBuilder]
    build_extensions: {".dart": []}
    auto_apply: none
    build_to: source
    adds_to_library: true
    runs_before: [api_cutoff_fanout_app:summary]
  summary:"""

MIXED_FAIL_HOOK = """    if (Platform.environment['BRA_CUTOFF_FAIL_SUMMARY'] == '1') {
      final owner = await buildStep.readAsString(
        AssetId(buildStep.inputId.package, 'lib/mixed.dart'),
      );
      if (owner.contains("part '_br_/mixed.part.dart';")) {
        throw StateError('requested cutoff replay failure');
      }
    }
"""

MIXED_CONTRIBUTOR_DART = """
Builder contributorBuilder(BuilderOptions options) => _Contributor();

class _Contributor implements Builder {
  @override
  Map<String, List<String>> get buildExtensions => const {'.dart': []};

  @override
  Future<void> build(BuildStep step) async {
    final source = await step.readAsString(step.inputId);
    if (source.contains("'empty'")) return;
    final value = source.contains("'mixed-v2'") ? 2 : 1;
    final sink = await step.librarySourceSink;
    sink!.add('const mixedValue = $value;');
  }
}
"""


def prepare_generated_part_mixed(dest):
    dest = Path(dest)
    shutil.copytree(_templates.fanout_src(), dest)
    apply_generated_part_ordinary_mutations(dest)
    edit_unique(dest / 'pubspec.yaml', 'build_runner: 2.16.2', 'build_runner: 2.17.1')
    edit_unique(dest / 'pubspec.yaml', 'build: 4.0.11', 'build: 5.0.0')
    edit_unique(dest / 'build.yaml', 'builders:\n  summary:', MIXED_BUILD_YAML_INSERT)
    builder = dest / 'lib/builder.dart'
    builder.write_text("import 'dart:io';\n\n" + builder.read_text())
    read_anchor = '    final source = await buildStep.readAsString(buildStep.inputId);'
    edit_unique(builder, read_anchor,
                read_anchor + "\n    await buildStep.readAsString(AssetId(buildStep.inputId.package, 'lib/mixed.dart'));")
    resolve_anchor = '    final library = await buildStep.resolver.libraryFor(buildStep.inputId);'
    edit_unique(builder, resolve_anchor, MIXED_FAIL_HOOK + resolve_anchor)
    builder.write_text(builder.read_text() + MIXED_CONTRIBUTOR_DART)
    (dest / 'lib/mixed.dart').write_text("String mixedValueInput() => 'mixed-v1';\n")
    shutil.copy2(LOCKFILE_SOURCE, dest / 'pubspec.lock')
    pub_get(dest)


def prepare_workspace(dest):
    dest = Path(dest)
    fanout = _templates.fanout_src()
    for pkg in ('producer', 'consumer_a', 'consumer_b'):
        (dest / pkg / 'lib').mkdir(parents=True, exist_ok=True)
    (dest / 'pubspec.yaml').write_text(f"""name: ws_api_cutoff_root
publish_to: none

environment:
  sdk: ">=3.11.0 <4.0.0"

workspace:
  - producer
  - consumer_a
  - consumer_b

dev_dependencies:
  build_runner: 2.16.2
  build_runner_accelerator:
    path: {yaml_quoted_path(REPO)}
""")
    (dest / 'producer/pubspec.yaml').write_text(f"""name: {PRODUCER_PKG}
publish_to: none
resolution: workspace

environment:
  sdk: ">=3.11.0 <4.0.0"

dependencies:
  analyzer: ">=13.3.0 <15.0.0"
  build: 4.0.11
""")
    (dest / 'producer/build.yaml').write_text(f"""targets:
  $default:
    builders:
      {PRODUCER_PKG}:partgen:
        enabled: true
        generate_for:
          - lib/shared.dart
builders:
  summary:
    import: "package:{PRODUCER_PKG}/builder.dart"
    builder_factories:
      - summaryBuilder
    build_extensions:
      ".dart":
        - ".summary.txt"
    auto_apply: none
    build_to: source
  partgen:
    import: "package:{PRODUCER_PKG}/builder.dart"
    builder_factories:
      - partgenBuilder
    build_extensions:
      ".dart":
        - ".g.dart"
    auto_apply: none
    build_to: source
    runs_before:
      - {PRODUCER_PKG}:summary
""")
    for subdir, pkg_name in (('consumer_a', CONSUMER_A_PKG), ('consumer_b', CONSUMER_B_PKG)):
        (dest / subdir / 'pubspec.yaml').write_text(f"""name: {pkg_name}
publish_to: none
resolution: workspace

environment:
  sdk: ">=3.11.0 <4.0.0"

dependencies:
  {PRODUCER_PKG}:
    path: ../producer
""")
        (dest / subdir / 'build.yaml').write_text(f"""targets:
  $default:
    builders:
      {PRODUCER_PKG}:summary:
        enabled: true
        generate_for:
          - lib/consumer_*.dart
""")
    for name in ('builder.dart', 'shared.dart', 'util.dart'):
        shutil.copy2(fanout / 'lib' / name, dest / 'producer/lib' / name)
    builder = dest / 'producer/lib/builder.dart'
    # The opted-out part generator also resolves its input library, like
    # real code generators. On a single worker this caches shared.dart
    # with fingerprint learning disabled before the opted-in
    # summary actions run, so its fingerprint only exists if the
    # workspace build backfills it after dispatch; without backfill the
    # first body-only edit below reports missing evidence for all three
    # consumers instead of waiving them.
    edit_unique(builder,
                "    final source = await buildStep.readAsString(buildStep.inputId);\n"
                "    if (!source.contains('class Shared')) {",
                "    await buildStep.resolver.libraryFor(buildStep.inputId);\n"
                "    final source = await buildStep.readAsString(buildStep.inputId);\n"
                "    if (!source.contains('class Shared')) {")
    write_anchor = "    await buildStep.writeAsString(\n      buildStep.inputId.changeExtension('.g.dart'),"
    edit_unique(builder, write_anchor,
                "    if (source.contains(\"'shared-missing'\")) {\n      return;\n    }\n"
                "    final method = source.contains(\"'shared-changed'\")\n"
                "        ? 'partUpdated'\n        : 'partGreeting';\n" + write_anchor)
    edit_unique(builder, "String partGreeting() => 'generated part';", "String $method() => 'generated part';")
    for name, destination in (
        ('consumer_001.dart', dest / 'consumer_a/lib/consumer_001.dart'),
        ('consumer_002.dart', dest / 'consumer_a/lib/consumer_002.dart'),
        ('consumer_003.dart', dest / 'consumer_b/lib/consumer_003.dart'),
    ):
        content = (fanout / 'lib' / name).read_text()
        content = content.replace("import 'shared.dart';", f"import 'package:{PRODUCER_PKG}/shared.dart';")
        content = content.replace("import 'util.dart';", f"import 'package:{PRODUCER_PKG}/util.dart';")
        assert f'package:{PRODUCER_PKG}/shared.dart' in content
        assert f'package:{PRODUCER_PKG}/util.dart' in content
        destination.write_text(content)
    pub_get(dest)


def prepare_conditional_closure(dest):
    dest = Path(dest)
    pkg = 'api_cutoff_conditional_app'
    (dest / 'lib').mkdir(parents=True, exist_ok=True)
    (dest / 'pubspec.yaml').write_text(f"""name: {pkg}
publish_to: none

environment:
  sdk: ">=3.11.0 <4.0.0"

dependencies:
  analyzer: ">=13.3.0 <15.0.0"
  build: 4.0.11

dev_dependencies:
  build_runner: 2.16.2
  build_runner_accelerator:
    path: {yaml_quoted_path(REPO)}
""")
    (dest / 'build.yaml').write_text(f"""targets:
  $default:
    builders:
      {pkg}:libgen:
        generate_for:
          - lib/source.dart
      {pkg}:summary:
        generate_for:
          - lib/consumer_*.dart
builders:
  libgen:
    import: "package:{pkg}/builder.dart"
    builder_factories:
      - libgenBuilder
    build_extensions:
      ".dart":
        - ".gen.dart"
    auto_apply: none
    build_to: source
    runs_before:
      - {pkg}:summary
  summary:
    import: "package:{pkg}/builder.dart"
    builder_factories:
      - summaryBuilder
    build_extensions:
      ".dart":
        - ".summary.txt"
    auto_apply: none
    build_to: source
""")
    (dest / 'lib/builder.dart').write_text("""import 'package:analyzer/dart/element/element.dart';
import 'package:build/build.dart';

Builder libgenBuilder(BuilderOptions options) => _LibgenBuilder();

class _LibgenBuilder implements Builder {
  @override
  Map<String, List<String>> get buildExtensions => const {
    '.dart': ['.gen.dart'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    final source = await buildStep.readAsString(buildStep.inputId);
    final method = source.contains("'gen-api-v2'")
        ? 'helperUpdated'
        : 'helperGreeting';
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.gen.dart'),
      '// Standalone generated library.\\n'
      'class GeneratedHelper {\\n'
      "  String $method() => 'gen-v1';\\n"
      '}\\n',
    );
  }
}

Builder summaryBuilder(BuilderOptions options) => _SummaryBuilder();

class _SummaryBuilder implements Builder {
  @override
  Map<String, List<String>> get buildExtensions => const {
    '.dart': ['.summary.txt'],
  };

  @override
  Future<void> build(BuildStep buildStep) async {
    final library = await buildStep.resolver.libraryFor(buildStep.inputId);
    final pkg = buildStep.inputId.package;
    final seen = <String>{};
    final lines = <String>[];
    void visit(LibraryElement lib) {
      if (!seen.add(lib.uri.toString())) return;
      if (!lib.uri.isScheme('package') ||
          lib.uri.pathSegments.isEmpty ||
          lib.uri.pathSegments.first != pkg) {
        return;
      }
      for (final cls in lib.classes) {
        final methods = cls.methods.map((method) => method.name).join(',');
        lines.add('${lib.uri}: ${cls.name} [$methods]');
      }
      for (final imported in lib.firstFragment.importedLibraries) {
        visit(imported);
      }
    }

    visit(library);
    lines.sort();
    await buildStep.writeAsString(
      buildStep.inputId.changeExtension('.summary.txt'),
      lines.join('\\n'),
    );
  }
}
""")
    (dest / 'lib/source.dart').write_text("""class SourceModel {
  String label() => 'source-body-v1';
  String genMode() => 'gen-api-v1';
}
""")
    (dest / 'lib/middle.dart').write_text(f"""import 'package:build/build.dart';
import 'package:build/missing_external_stub.dart'
    if (dart.library.io) 'package:build/build.dart' as ext_build;

import 'source.dart';
import 'source.gen.dart';

class MiddleService {{
  final SourceModel source = SourceModel();
  final GeneratedHelper helper = GeneratedHelper();

  AssetId describeId() => ext_build.AssetId('{pkg}', 'lib/middle.dart');
}}
""")
    for index in ('001', '002', '003'):
        (dest / f'lib/consumer_{index}.dart').write_text(f"""import 'middle.dart';

class Consumer{index} {{
  final MiddleService service = MiddleService();
}}
""")
    shutil.copy2(LOCKFILE_SOURCE, dest / 'pubspec.lock')
    pub_get(dest)


DIFF_EDITS = {
    'body': ('lib/api.dart', "'widget-v1'", "'widget-v2'"),
    'body2': ('lib/api.dart', "'widget-v2'", "'widget-v3'"),
    'doc': ('lib/api.dart', '/// Renders the widget.', '/// Renders the widget nicely.'),
    'comment': ('lib/api.dart',
                '// A plain comment: not documentation, so it is outside the API',
                '// A plain comment: still not documentation, outside the API'),
    'const': ('lib/api.dart', 'this.maxItems = 10', 'this.maxItems = 20'),
    'const-init': ('lib/api.dart', 'ceiling = 100', 'ceiling = 200'),
    'api': ('lib/api.dart',
            "  /// Extra rendering.\n  String extra() => 'extra';\n}",
            "  /// Extra rendering.\n  String extra() => 'extra';\n\n"
            '  /// Whether the widget is ready.\n  bool ready() => true;\n}'),
    'part-body': ('lib/api_part.dart', "'part-v1'", "'part-v2'"),
    'part-api': ('lib/api_part.dart',
                 "  String renderPart() => 'part-v2';\n}",
                 "  String renderPart() => 'part-v2';\n\n"
                 '  /// Whether the part widget is ready.\n  bool partReady() => true;\n}'),
    'cycle-body': ('lib/cycle_b.dart', "'cycle-b-v1'", "'cycle-b-v2'"),
    'ast-cycle-body': ('lib/cycle_a.dart', 'int valueA() => 1;', 'int valueA() => 2;'),
    'cycle-api': ('lib/cycle_b.dart',
                  '  int valueB() => CycleA().valueA();\n}',
                  '  int valueB() => CycleA().valueA();\n\n'
                  '  /// An extra value from this side.\n  int extraB() => 2;\n}'),
}

# (step, edit_mode, (summary, probe, echo, ast, combine) or None, total,
#  expected output substrings, plain control ('resolver'|'summary'|None), cutoff flags)
DIFF_STEPS = (
    ('initial', None, (1, 1, 1, 1, 1), 5, (), None, DIFF_CUTOFF_FLAGS),
    ('noop', None, None, 0, (), None, DIFF_CUTOFF_FLAGS),
    ('body', 'body', (0, 0, 1, 1, 0), 2, (('lib/consumer.echo.txt', 'widget-v2'),), 'resolver', DIFF_CUTOFF_FLAGS),
    ('doc', 'doc', (1, 1, 1, 1, 1), 5, (('lib/consumer.summary.txt', 'Renders the widget nicely'),), None, DIFF_CUTOFF_FLAGS),
    ('comment', 'comment', (0, 0, 1, 1, 0), 2, (), 'resolver', DIFF_CUTOFF_FLAGS),
    ('const', 'const', (1, 1, 1, 1, 1), 5, (('lib/consumer.summary.txt', 'maxItems=20'),), None, DIFF_CUTOFF_FLAGS),
    ('const-init', 'const-init', (1, 1, 1, 1, 1), 5, (('lib/consumer.summary.txt', 'init=200'),), None, DIFF_CUTOFF_FLAGS),
    ('api', 'api', (1, 1, 1, 1, 1), 5,
     (('lib/consumer.summary.txt', 'ready'), ('lib/consumer.echo.txt', 'ready'), ('lib/consumer.probe.txt', 'ready')),
     None, DIFF_CUTOFF_FLAGS),
    ('part-body', 'part-body', None, 0, (), 'resolver', DIFF_CUTOFF_FLAGS),
    ('part-api', 'part-api', (1, 1, 1, 0, 1), 4, (('lib/consumer.summary.txt', 'partReady'),), None, DIFF_CUTOFF_FLAGS),
    ('cycle-body', 'cycle-body', (0, 0, 0, 1, 0), 1, (), 'resolver', DIFF_CUTOFF_FLAGS),
    ('ast-cycle-body', 'ast-cycle-body', (0, 0, 0, 1, 0), 1, (), 'summary', DIFF_CUTOFF_FLAGS),
    ('cycle-api', 'cycle-api', (1, 1, 1, 1, 1), 5, (('lib/consumer.summary.txt', 'extraB'),), None, DIFF_CUTOFF_FLAGS),
    ('unflagged', 'body2', (1, 1, 1, 1, 1), 5, (('lib/consumer.echo.txt', 'widget-v3'),), None, ()),
)


def apply_diff_edit(root, mode):
    relpath, old, new = DIFF_EDITS[mode]
    edit_unique(Path(root) / relpath, old, new)


# The default diff run keeps the steps that pin the cutoff contract
# end to end (baseline, no-op, body-only waiver, API rerun, and the
# unflagged control). The remaining steps (doc comments, constants,
# generated parts, import cycles) stay available with --full; the
# model-based test in rust/specs/api_cutoff.qnt covers the evidence
# lifecycle they exercise only indirectly.
DIFF_DEFAULT_STEPS = ('initial', 'noop', 'body', 'api', 'unflagged')


def run_diff(tmp):
    if '--full' in sys.argv or os.environ.get('API_CUTOFF_DIFF_FULL') == '1':
        steps = DIFF_STEPS
    else:
        steps = tuple(step for step in DIFF_STEPS if step[0] in DIFF_DEFAULT_STEPS)
    logs = tmp / 'logs'
    stock_dir, cutoff_dir, plain_dir = tmp / 'app-stock', tmp / 'app-cutoff', tmp / 'app-plain'
    for directory in (stock_dir, cutoff_dir, plain_dir):
        _templates.copy(_templates.api_cutoff_app, directory, prepare_api_cutoff_app)

    for step, edit_mode, pattern, total, expected_outputs, plain_control, cutoff_flags in steps:
        if edit_mode is not None:
            for directory in (stock_dir, cutoff_dir, plain_dir):
                apply_diff_edit(directory, edit_mode)
        run_stock(stock_dir, ['build', '--delete-conflicting-outputs'], logs / f'{step}.stock.log')
        _, cutoff_log = run_native(cutoff_dir, ['--jobs', '2', *cutoff_flags],
                                   logs / f'{step}.cutoff.log', metrics=True)
        _, plain_log = run_native(plain_dir, ['--jobs', '2'], logs / f'{step}.plain.log', metrics=True)
        compare_trees(stock_dir, cutoff_dir, ('lib',), label=f'step {step} (cutoff vs stock)')
        compare_trees(stock_dir, plain_dir, ('lib',), label=f'step {step} (plain vs stock)')
        for output in DIFF_OUTPUTS:
            assert_same_file(stock_dir / output, cutoff_dir / output, label=f'step {step} cutoff')
            assert_same_file(stock_dir / output, plain_dir / output, label=f'step {step} plain')

        if pattern is not None:
            for builder, expected in zip(('summary', 'probe', 'echo', 'ast', 'combine'), pattern):
                if expected is None:
                    continue
                actual = count_builder_runs(cutoff_log, 'api_cutoff_app', builder)
                assert actual == expected, f'step {step}: builder {builder} ran {actual} time(s), expected {expected}'
        if total == 0:
            if ('No work to do (Rust frontend)' not in cutoff_log
                    and 'Rust frontend: 0 build action(s)' not in cutoff_log):
                actions = [line for line in cutoff_log.splitlines() if 'build action' in line]
                raise AssertionError(f'step {step}: expected no cutoff work, log shows: {actions}')
        else:
            assert_contains(cutoff_log, f'Rust frontend: {total} build action(s)', f'step {step}')
        for relpath, expected in expected_outputs:
            assert_contains(cutoff_dir / relpath, expected, f'step {step}')
        if plain_control == 'resolver':
            for builder in ('summary', 'probe'):
                actual = count_builder_runs(plain_log, 'api_cutoff_app', builder)
                assert actual == 1, f'step {step}: unflagged {builder} ran {actual} time(s), expected 1 (control)'
        elif plain_control == 'summary':
            actual = count_builder_runs(plain_log, 'api_cutoff_app', 'summary')
            assert actual == 1, f'step {step}: unflagged summary ran {actual} time(s), expected 1 (control)'

    print(f'api-cutoff-diff: PASS steps={len(steps)} stock-identical=yes plain-identical=yes', flush=True)


def run_watch(tmp):
    logs = tmp / 'logs'
    watch_dir, stock_dir = tmp / 'app-watch', tmp / 'app-stock'
    _templates.copy(_templates.api_cutoff_app, watch_dir, prepare_api_cutoff_app)

    handle = WatchHandle(watch_dir, ['--interval-ms', '200', *DIFF_CUTOFF_FLAGS], logs / 'watch.log')
    try:
        handle.wait_for_initial_build()
        log_text = handle.wait_for_stable_state(0, 1)
        summary_before = count_builder_runs(log_text, 'api_cutoff_app', 'summary')
        echo_before = count_builder_runs(log_text, 'api_cutoff_app', 'echo')
        probe_before = count_builder_runs(log_text, 'api_cutoff_app', 'probe')
        ast_before = count_builder_runs(log_text, 'api_cutoff_app', 'ast')
        combine_before = count_builder_runs(log_text, 'api_cutoff_app', 'combine')
        assert summary_before >= 1, 'summary action did not run in the initial watch build'
        assert echo_before >= 1, 'echo action did not run in the initial watch build'
        assert probe_before >= 1, 'probe action did not run in the initial watch build'
        assert ast_before >= 1, 'ast action did not run in the initial watch build'

        summary_initial = (watch_dir / 'lib/consumer.summary.txt').read_bytes()
        probe_initial = (watch_dir / 'lib/consumer.probe.txt').read_bytes()
        combined_initial = (watch_dir / 'lib/consumer.combined.txt').read_bytes()

        # Body-only edit: summary, probe, and downstream combine stay idle;
        # direct-read echo and AST-downgraded ast rerun immediately.
        apply_diff_edit(watch_dir, 'body')
        log_text = handle.wait_for_stable_state(1, 2)
        summary_after_body = count_builder_runs(log_text, 'api_cutoff_app', 'summary')
        assert summary_after_body == summary_before, 'summary action reran after a body-only edit in watch mode'
        assert count_builder_runs(log_text, 'api_cutoff_app', 'probe') == probe_before, 'probe action reran after a body-only edit in watch mode'
        assert count_builder_runs(log_text, 'api_cutoff_app', 'echo') > echo_before, 'echo action did not rerun after a body-only edit in watch mode'
        assert count_builder_runs(log_text, 'api_cutoff_app', 'ast') > ast_before, 'ast action did not rerun after a body-only edit in watch mode'
        assert_contains(watch_dir / 'lib/consumer.ast.txt', 'widget-v2', 'watch body edit')
        assert (watch_dir / 'lib/consumer.summary.txt').read_bytes() == summary_initial, 'summary output changed after a body-only edit in watch mode'
        assert (watch_dir / 'lib/consumer.probe.txt').read_bytes() == probe_initial, 'probe output changed after a body-only edit in watch mode'
        assert (watch_dir / 'lib/consumer.combined.txt').read_bytes() == combined_initial, 'combined output changed after a body-only edit in watch mode'
        assert count_builder_runs(log_text, 'api_cutoff_app', 'combine') == combine_before, 'combine action reran after a body-only edit in watch mode'
        assert_contains(watch_dir / 'lib/consumer.echo.txt', 'widget-v2', 'watch body edit')
        summary_before = summary_after_body

        # API edit on the same resident worker: summary and combine must advance.
        apply_diff_edit(watch_dir, 'api')
        log_text = handle.wait_for_stable_state(2, 3)
        assert count_builder_runs(log_text, 'api_cutoff_app', 'summary') > summary_before, 'summary action did not rerun after an API edit in watch mode'
        assert_contains(watch_dir / 'lib/consumer.summary.txt', 'ready', 'watch api edit')
        assert count_builder_runs(log_text, 'api_cutoff_app', 'combine') > combine_before, 'combine action did not rerun after the API edit in watch mode'
        assert_contains(watch_dir / 'lib/consumer.probe.txt', 'ready', 'watch api edit')
    finally:
        handle.stop()

    _templates.copy(_templates.api_cutoff_app, stock_dir, prepare_api_cutoff_app)
    shutil.copy2(watch_dir / 'lib/api.dart', stock_dir / 'lib/api.dart')
    run_stock(stock_dir, ['build', '--delete-conflicting-outputs'], logs / 'stock.log')
    for output in DIFF_OUTPUTS:
        assert_same_file(stock_dir / output, watch_dir / output, label=f'watch vs stock {output}')
    print('api-cutoff-watch: PASS body-only-skip=yes api-rerun=yes stock-identical=yes', flush=True)


def run_generated_part(tmp):
    logs = tmp / 'logs'
    pkg = 'api_cutoff_fanout_app'
    summary_builder = f'{pkg}:summary'
    stock_flags = ['build', '--force-jit', '--delete-conflicting-outputs']
    on_flags = ['--jobs', '2', '--force-jit', '--api-cutoff', summary_builder]
    off_flags = ['--jobs', '2', '--force-jit']

    # Part 1: ordinary generated part (.g.dart).
    stock_dir, on_dir, off_dir = tmp / 'app-stock', tmp / 'app-on', tmp / 'app-off'
    for directory in (stock_dir, on_dir, off_dir):
        _templates.copy(_templates.generated_part_ordinary, directory, prepare_generated_part_ordinary)

    def compare_ordinary(left, right, label):
        for index in ('001', '002', '003'):
            assert_same_file(left / f'lib/consumer_{index}.summary.txt',
                             right / f'lib/consumer_{index}.summary.txt', label=label)
        assert_same_file(left / 'lib/shared.g.dart', right / 'lib/shared.g.dart', label=label)

    def edit_shared_all(dirs, old, new):
        for directory in dirs:
            edit_literal(directory / 'lib/shared.dart', old, new)

    run_stock(stock_dir, stock_flags, logs / 'initial.stock.log')
    _, initial_on = run_native(on_dir, on_flags, logs / 'initial.on.log', metrics=False)
    run_native(off_dir, off_flags, logs / 'initial.off.log', metrics=False)
    assert_contains(initial_on, 'Rust frontend: 4 build action(s)', 'initial.on.log')
    assert_contains(on_dir / 'lib/consumer_001.summary.txt', '_SharedParts [partGreeting]')
    compare_ordinary(stock_dir, on_dir, 'initial stock vs on')
    compare_ordinary(stock_dir, off_dir, 'initial stock vs off')

    _, noop_on = run_native(on_dir, on_flags, logs / 'noop.on.log', metrics=False)
    assert_contains(noop_on, 'No work to do (Rust frontend)', 'noop.on.log')

    edit_shared_all((stock_dir, off_dir, on_dir), 'shared-v1', 'shared-v2')
    run_stock(stock_dir, stock_flags, logs / 'body.stock.log')
    _, body_on = run_native(on_dir, on_flags, logs / 'body.on.log', metrics=True)
    _, body_off = run_native(off_dir, off_flags, logs / 'body.off.log', metrics=True)
    assert_cutoff_metrics(body_on, summary_builder, 'assess', 'candidates=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'evaluate', 'deferred=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'boundary', 'waived_identical=3', 'body.on.log')
    assert re.search(r'^Rust cutoff metrics: changed_units=.* baseline_units=1($| )', body_on, re.M), (
        f'body.on.log expected baseline_units=1 in cutoff metrics:\n{tail_text(body_on)}')
    assert_dispatch(body_on, pkg, 'partgen', 1, label='body.on.log')
    assert_dispatch(body_on, pkg, 'summary', 0, label='body.on.log')
    assert_dispatch(body_off, pkg, 'partgen', 1, label='body.off.log')
    assert_dispatch(body_off, pkg, 'summary', 3, label='body.off.log')
    compare_ordinary(on_dir, off_dir, 'body on vs off')
    compare_ordinary(stock_dir, on_dir, 'body stock vs on')

    edit_unique(on_dir / 'lib/consumer_002.dart', 'class Consumer002 {',
                'class Consumer002 {\n  // Priming revision.')
    _, prime_on = run_native(on_dir, on_flags, logs / 'prime.on.log', metrics=False)
    assert_contains(prime_on, 'Rust frontend: 1 build action(s)', 'prime.on.log')

    for directory in (stock_dir, on_dir, off_dir):
        edit_literal(directory / 'lib/util.dart', 'util-v1', 'util-v2')
    run_stock(stock_dir, stock_flags, logs / 'util.stock.log')
    _, util_on = run_native(on_dir, on_flags, logs / 'util.on.log', metrics=True)
    assert_contains(util_on, 'No work to do (Rust frontend)', 'util.on.log')
    assert_cutoff_metrics(util_on, summary_builder, 'assess', 'candidates=3', 'util.on.log')
    assert_cutoff_metrics(util_on, summary_builder, 'evaluate', 'signature_unchanged=3', 'util.on.log')
    assert_cutoff_metrics(util_on, summary_builder, 'evaluate', 'generated_asset=0', 'util.on.log')
    run_native(off_dir, off_flags, logs / 'util.off.log', metrics=False)
    compare_ordinary(stock_dir, on_dir, 'util stock vs on')
    compare_ordinary(off_dir, on_dir, 'util off vs on')

    def changed_generated(lane, old, new):
        edit_shared_all((stock_dir, off_dir, on_dir), old, new)
        run_stock(stock_dir, stock_flags, logs / f'{lane}.stock.log')
        run_native(off_dir, off_flags, logs / f'{lane}.off.log', metrics=False)
        _, lane_on = run_native(on_dir, on_flags, logs / f'{lane}.on.log', metrics=True)
        assert_cutoff_metrics(lane_on, summary_builder, 'evaluate', 'deferred=3', f'{lane}.on.log')
        assert_cutoff_metrics(lane_on, summary_builder, 'boundary', 'ran_changed_bytes=3', f'{lane}.on.log')
        assert_dispatch(lane_on, pkg, 'partgen', 1, label=f'{lane}.on.log')
        assert_dispatch(lane_on, pkg, 'summary', 3, label=f'{lane}.on.log')
        compare_ordinary(stock_dir, on_dir, f'{lane} stock vs on')
        compare_ordinary(off_dir, on_dir, f'{lane} off vs on')

    changed_generated('method', 'method-v1', 'method-v2')
    for index in ('001', '002', '003'):
        assert_contains(on_dir / f'lib/consumer_{index}.summary.txt', '_SharedParts [partUpdated]')
    changed_generated('generated-body', 'part-body-v1', 'part-body-v2')
    assert_contains(on_dir / 'lib/shared.g.dart', "String partUpdated() => 'changed body';")

    # Part 2: mixed shared-library contributor (adds_to_library: true, build_runner 2.17.1).
    m_stock, m_on, m_off = tmp / 'mixed-stock', tmp / 'mixed-on', tmp / 'mixed-off'
    for directory in (m_stock, m_on, m_off):
        _templates.copy(_templates.generated_part_mixed, directory, prepare_generated_part_mixed)

    def mixed_build(lane):
        run_stock(m_stock, stock_flags, logs / f'{lane}.stock.log')
        run_native(m_off, off_flags, logs / f'{lane}.off.log', metrics=False)
        _, lane_on = run_native(m_on, on_flags, logs / f'{lane}.on.log', metrics=True)
        compare_trees(m_stock, m_on, ('lib',), label=f'{lane} stock vs on')
        compare_trees(m_off, m_on, ('lib',), label=f'{lane} off vs on')
        return lane_on

    def edit_mixed_all(old, new):
        for directory in (m_stock, m_off, m_on):
            edit_literal(directory / 'lib/mixed.dart', old, new)

    def assert_mixed_boundary(lane, log_text):
        assert_cutoff_metrics(log_text, summary_builder, 'assess', 'candidates=3', lane)
        assert_cutoff_metrics(log_text, summary_builder, 'evaluate', 'deferred=3', lane)
        assert_cutoff_metrics(
            log_text, summary_builder, 'boundary',
            'waived_identical=3 ran_changed_bytes=0 ran_missing_outcome=0 ran_other_dirty=0', lane)
        boundary_count = sum(1 for line in log_text.splitlines()
                             if f'stage=boundary builder={summary_builder} ' in line)
        assert boundary_count == 1, f'{lane} counted a boundary decision {boundary_count} time(s)'

    def prime_mixed_summaries(lane):
        for directory in (m_stock, m_off, m_on):
            for index in ('001', '002', '003'):
                path = directory / f'lib/consumer_{index}.dart'
                path.write_text(path.read_text() + f'\n// {lane}\n')
        lane_on = mixed_build(lane)
        assert_dispatch(lane_on, pkg, 'contributor', 0, label=lane)
        assert_dispatch(lane_on, pkg, 'partgen', 0, label=lane)
        assert_dispatch(lane_on, pkg, 'summary', 3, label=lane)

    mixed_build('mixed-initial')
    prime_mixed_summaries('mixed-prime-stable')

    edit_shared_all((m_stock, m_off, m_on), 'shared-v1', 'shared-v2')
    edit_mixed_all('mixed-v1', 'mixed-v2')
    stable_on = mixed_build('mixed-stable')
    assert_mixed_boundary('mixed-stable', stable_on)
    assert_dispatch(stable_on, pkg, 'contributor', 1, label='mixed-stable')
    assert_dispatch(stable_on, pkg, 'partgen', 1, label='mixed-stable')
    assert_dispatch(stable_on, pkg, 'summary', 0, label='mixed-stable')
    assert_contains(m_on / 'lib/_br_/mixed.part.dart', 'const mixedValue = 2;')

    edit_shared_all((m_stock, m_off, m_on), 'shared-v2', 'shared-v3')
    edit_mixed_all('mixed-v2', 'empty')
    remove_on = mixed_build('mixed-remove')
    assert_mixed_boundary('mixed-remove', remove_on)
    assert_dispatch(remove_on, pkg, 'partgen', 2, replay=1, label='mixed-remove')
    assert_dispatch(remove_on, pkg, 'summary', 3, replay=3, label='mixed-remove')
    assert not (m_on / 'lib/_br_/mixed.part.dart').exists(), 'assembled part survived removal'
    assert_not_contains(m_on / 'lib/mixed.dart', "part '_br_/mixed.part.dart';")

    prime_mixed_summaries('mixed-prime-add')
    edit_shared_all((m_stock, m_off, m_on), 'shared-v3', 'shared-v4')
    edit_mixed_all('empty', 'mixed-v3')
    graph = m_on / '.dart_tool/build_runner_accelerator/graph-v3.bin'
    previous_graph, previous_lib = graph.read_bytes(), snapshot_tree(m_on / 'lib')
    fail_code, fail_log = run_native(m_on, on_flags, logs / 'replay-failure.on.log',
                                     metrics=True, extra_env={'BRA_CUTOFF_FAIL_SUMMARY': '1'}, check=False)
    assert fail_code != 0, 'expected a failure when summaries run on the directive replay'
    assert fail_code != 124, 'replay-failure build timed out instead of failing on its own'
    assert_contains(fail_log, 'requested cutoff replay failure', 'replay-failure.on.log')
    assert graph.read_bytes() == previous_graph, 'replay failure modified graph-v3.bin'
    assert snapshot_tree(m_on / 'lib') == previous_lib, 'replay failure published files'

    add_on = mixed_build('mixed-add')
    assert_mixed_boundary('mixed-add', add_on)
    assert_dispatch(add_on, pkg, 'partgen', 2, replay=1, label='mixed-add')
    assert_dispatch(add_on, pkg, 'summary', 3, replay=3, label='mixed-add')
    assert_contains(m_on / 'lib/mixed.dart', "part '_br_/mixed.part.dart';")
    assert_contains(m_on / 'lib/_br_/mixed.part.dart', 'const mixedValue = 1;')
    print('api-cutoff-generated-part: PASS', flush=True)


def run_combining_part(tmp):
    logs = tmp / 'logs'
    pkg = 'api_cutoff_fanout_app'
    summary_builder = f'{pkg}:summary'
    stock_flags = ['build', '--force-jit', '--delete-conflicting-outputs']
    on_flags = ['--jobs', '2', '--force-jit', '--api-cutoff', summary_builder]
    off_flags = ['--jobs', '2', '--force-jit']

    stock_dir, on_dir, off_dir = tmp / 'app-stock', tmp / 'app-on', tmp / 'app-off'
    for directory in (stock_dir, on_dir, off_dir):
        _templates.copy(_templates.combining_part, directory, prepare_combining_part)

    def compare(left, right, label):
        for index in ('001', '002', '003'):
            assert_same_file(left / f'lib/consumer_{index}.summary.txt',
                             right / f'lib/consumer_{index}.summary.txt', label=label)
        assert_same_file(left / 'lib/shared.g.dart', right / 'lib/shared.g.dart', label=label)

    def edit_shared_all(old, new):
        for directory in (stock_dir, off_dir, on_dir):
            edit_literal(directory / 'lib/shared.dart', old, new)

    run_stock(stock_dir, stock_flags, logs / 'initial.stock.log')
    _, initial_on = run_native(on_dir, on_flags, logs / 'initial.on.log', metrics=False)
    run_native(off_dir, off_flags, logs / 'initial.off.log', metrics=False)
    assert_contains(initial_on, 'Rust frontend: 6 build action(s)', 'initial.on.log')
    assert_contains(on_dir / 'lib/consumer_001.summary.txt', '_SharedParts [partGreeting]')
    assert_contains(on_dir / 'lib/consumer_001.summary.txt', '_SharedPartsTwo [secondGreeting]')
    assert_contains(on_dir / 'lib/shared.g.dart', "part of 'shared.dart';")
    compare(stock_dir, on_dir, 'initial stock vs on')
    compare(stock_dir, off_dir, 'initial stock vs off')

    _, noop_on = run_native(on_dir, on_flags, logs / 'noop.on.log', metrics=False)
    assert_contains(noop_on, 'No work to do (Rust frontend)', 'noop.on.log')

    # Body-only edit: both part builders and the combiner rerun and
    # reproduce identical bytes, so the summaries are deferred on the
    # combiner's obligation and waived at the boundary. The combiner
    # sits on a consumption cycle (its contributors resolve the
    # library whose part it assembles), which blocked this lane
    # outright before published outputs could carry obligations.
    edit_shared_all('shared-v1', 'shared-v2')
    run_stock(stock_dir, stock_flags, logs / 'body.stock.log')
    _, body_on = run_native(on_dir, on_flags, logs / 'body.on.log', metrics=True)
    _, body_off = run_native(off_dir, off_flags, logs / 'body.off.log', metrics=True)
    assert_cutoff_metrics(body_on, summary_builder, 'assess', 'candidates=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'evaluate', 'deferred=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'boundary', 'waived_identical=3', 'body.on.log')
    assert re.search(r'^Rust cutoff metrics: changed_units=.* baseline_units=1($| )', body_on, re.M), (
        f'body.on.log expected baseline_units=1 in cutoff metrics:\n{tail_text(body_on)}')
    assert_dispatch(body_on, pkg, 'partgen_one', 1, label='body.on.log')
    assert_dispatch(body_on, pkg, 'partgen_two', 1, label='body.on.log')
    assert_dispatch(body_on, pkg, 'combiner', 1, label='body.on.log')
    assert_dispatch(body_on, pkg, 'summary', 0, label='body.on.log')
    assert_dispatch(body_off, pkg, 'summary', 3, label='body.off.log')
    compare(on_dir, off_dir, 'body on vs off')
    compare(stock_dir, on_dir, 'body stock vs on')

    # An edit only the summaries observe, through a utility library:
    # the combiner is idle and its output is stable, but the priming
    # builds wrote it, so no fingerprint is bound to its bytes. The
    # baseline query over the committed bytes rescues the waiver
    # instead of blocking on the generated asset.
    for directory in (stock_dir, on_dir, off_dir):
        edit_literal(directory / 'lib/util.dart', 'util-v1', 'util-v2')
    run_stock(stock_dir, stock_flags, logs / 'util.stock.log')
    _, util_on = run_native(on_dir, on_flags, logs / 'util.on.log', metrics=True)
    assert_contains(util_on, 'No work to do (Rust frontend)', 'util.on.log')
    assert_cutoff_metrics(util_on, summary_builder, 'assess', 'candidates=3', 'util.on.log')
    assert_cutoff_metrics(util_on, summary_builder, 'evaluate', 'signature_unchanged=3', 'util.on.log')
    assert_cutoff_metrics(util_on, summary_builder, 'evaluate', 'generated_asset=0', 'util.on.log')
    assert re.search(r'^Rust cutoff metrics: changed_units=.* baseline_units=1($| )', util_on, re.M), (
        f'util.on.log expected baseline_units=1 in cutoff metrics:\n{tail_text(util_on)}')
    run_native(off_dir, off_flags, logs / 'util.off.log', metrics=False)
    compare(stock_dir, on_dir, 'util stock vs on')
    compare(off_dir, on_dir, 'util off vs on')

    # Edits that change a contributor's generated bytes change the
    # combined output: the boundary runs the summaries.
    def changed_generated(lane, old, new):
        edit_shared_all(old, new)
        run_stock(stock_dir, stock_flags, logs / f'{lane}.stock.log')
        run_native(off_dir, off_flags, logs / f'{lane}.off.log', metrics=False)
        _, lane_on = run_native(on_dir, on_flags, logs / f'{lane}.on.log', metrics=True)
        assert_cutoff_metrics(lane_on, summary_builder, 'evaluate', 'deferred=3', f'{lane}.on.log')
        assert_cutoff_metrics(lane_on, summary_builder, 'boundary', 'ran_changed_bytes=3', f'{lane}.on.log')
        assert_dispatch(lane_on, pkg, 'combiner', 1, label=f'{lane}.on.log')
        assert_dispatch(lane_on, pkg, 'summary', 3, label=f'{lane}.on.log')
        compare(stock_dir, on_dir, f'{lane} stock vs on')
        compare(off_dir, on_dir, f'{lane} off vs on')

    changed_generated('method', 'method-v1', 'method-v2')
    for index in ('001', '002', '003'):
        assert_contains(on_dir / f'lib/consumer_{index}.summary.txt', '_SharedParts [partUpdated]')
    changed_generated('generated-body', 'part-body-v1', 'part-body-v2')
    assert_contains(on_dir / 'lib/shared.g.dart', "String partUpdated() => 'changed body';")

    print('combining-part-api-cutoff: PASS', flush=True)


def run_conditional_closure(tmp):
    logs = tmp / 'logs'
    pkg = 'api_cutoff_conditional_app'
    summary_builder = f'{pkg}:summary'
    stock_flags = ['build', '--force-jit', '--delete-conflicting-outputs']
    on_flags = ['--jobs', '2', '--force-jit', '--api-cutoff', summary_builder]
    off_flags = ['--jobs', '2', '--force-jit']

    stock_dir, on_dir, off_dir = tmp / 'app-stock', tmp / 'app-on', tmp / 'app-off'
    for directory in (stock_dir, on_dir, off_dir):
        _templates.copy(_templates.conditional_closure, directory, prepare_conditional_closure)

    def compare(left, right, label):
        for index in ('001', '002', '003'):
            assert_same_file(left / f'lib/consumer_{index}.summary.txt',
                             right / f'lib/consumer_{index}.summary.txt', label=label)
        assert_same_file(left / 'lib/source.gen.dart', right / 'lib/source.gen.dart', label=label)

    def assert_closure_external_folded(log_text, label):
        match = re.search(
            r'^Rust cutoff metrics: stage=evaluate closure_units=(\d+) '
            r'external_units=(\d+) '
            r'missing_units=(\d+) missing_generated_units=(\d+) '
            r'missing_external_units=(\d+) missing_other_units=(\d+)$',
            log_text, re.M,
        )
        assert match is not None, f'{label}: missing stage=evaluate closure breakdown\n{tail_text(log_text)}'
        closure_units, external_units, missing, missing_gen, missing_ext, missing_other = map(int, match.groups())
        # Closure contains the 6 local units (3 consumers, middle, source,
        # source.gen) plus pub-cache external units from package:build.
        assert closure_units > 6, f'{label}: expected external units in closure, got closure_units={closure_units}'
        assert external_units > 0, (
            f'{label}: expected constant-folded pub-cache external units, got external_units={external_units}')
        assert (missing, missing_gen, missing_ext, missing_other) == (0, 0, 0, 0), (
            f'{label}: unexpected missing evidence: {match.group(0)}')
        print(
            f'conditional-closure-api-cutoff: {label} closure_units={closure_units} external_units={external_units}',
            flush=True,
        )

    run_stock(stock_dir, stock_flags, logs / 'initial.stock.log')
    _, initial_on = run_native(on_dir, on_flags, logs / 'initial.on.log', metrics=False)
    run_native(off_dir, off_flags, logs / 'initial.off.log', metrics=False)
    assert_contains(initial_on, 'Rust frontend: 4 build action(s)', 'initial.on.log')
    assert_not_contains(on_dir / 'lib/source.gen.dart', 'part of', 'standalone generated library')
    assert_contains(on_dir / 'lib/consumer_001.summary.txt', 'GeneratedHelper [helperGreeting]')
    compare(stock_dir, on_dir, 'initial stock vs on')
    compare(stock_dir, off_dir, 'initial stock vs off')

    _, noop_on = run_native(on_dir, on_flags, logs / 'noop.on.log', metrics=False)
    assert_contains(noop_on, 'No work to do (Rust frontend)', 'noop.on.log')

    # 1. Body-only edit to source.dart: libgen reruns with identical
    # standalone library bytes; consumers reach source.gen.dart and
    # external package:build through middle.dart and are waived.
    for directory in (stock_dir, off_dir, on_dir):
        edit_literal(directory / 'lib/source.dart', 'source-body-v1', 'source-body-v2')
    run_stock(stock_dir, stock_flags, logs / 'body.stock.log')
    _, body_on = run_native(on_dir, on_flags, logs / 'body.on.log', metrics=True)
    _, body_off = run_native(off_dir, off_flags, logs / 'body.off.log', metrics=True)
    assert_cutoff_metrics(body_on, summary_builder, 'assess', 'candidates=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'assess', 'potentially_deferrable=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'evaluate', 'deferred=3', 'body.on.log')
    assert_cutoff_metrics(body_on, summary_builder, 'boundary', 'waived_identical=3', 'body.on.log')
    assert re.search(r'^Rust cutoff metrics: changed_units=.* baseline_units=1($| )', body_on, re.M), (
        f'body.on.log expected baseline_units=1 in cutoff metrics:\n{tail_text(body_on)}')
    assert_closure_external_folded(body_on, 'body.on.log')
    assert_dispatch(body_on, pkg, 'libgen', 1, label='body.on.log')
    assert_dispatch(body_on, pkg, 'summary', 0, label='body.on.log')
    assert_dispatch(body_off, pkg, 'libgen', 1, label='body.off.log')
    assert_dispatch(body_off, pkg, 'summary', 3, label='body.off.log')
    compare(stock_dir, on_dir, 'body stock vs on')
    compare(off_dir, on_dir, 'body off vs on')

    # 2. API edit to source.dart: consumers waive 0 and rerun.
    for directory in (stock_dir, off_dir, on_dir):
        edit_unique(
            directory / 'lib/source.dart',
            "  String genMode() => 'gen-api-v1';\n}",
            "  String genMode() => 'gen-api-v1';\n  String extraApi() => 'extra';\n}",
        )
    run_stock(stock_dir, stock_flags, logs / 'api.stock.log')
    _, api_on = run_native(on_dir, on_flags, logs / 'api.on.log', metrics=True)
    run_native(off_dir, off_flags, logs / 'api.off.log', metrics=False)
    assert_cutoff_metrics(api_on, summary_builder, 'evaluate', 'signature_changed=3', 'api.on.log')
    assert_cutoff_metrics(api_on, summary_builder, 'evaluate', 'deferred=0', 'api.on.log')
    assert_cutoff_metrics(api_on, summary_builder, 'evaluate', 'signature_unchanged=0', 'api.on.log')
    assert_closure_external_folded(api_on, 'api.on.log')
    assert_dispatch(api_on, pkg, 'libgen', 1, label='api.on.log')
    assert_dispatch(api_on, pkg, 'summary', 3, label='api.on.log')
    for index in ('001', '002', '003'):
        assert_contains(on_dir / f'lib/consumer_{index}.summary.txt', 'extraApi')
    compare(stock_dir, on_dir, 'api stock vs on')
    compare(off_dir, on_dir, 'api off vs on')

    # 3. Generated bytes/API change: source.dart body triggers new
    # generated API; consumers defer at preflight and rerun at the
    # boundary so outputs reflect the updated generated API.
    for directory in (stock_dir, off_dir, on_dir):
        edit_literal(directory / 'lib/source.dart', 'gen-api-v1', 'gen-api-v2')
    run_stock(stock_dir, stock_flags, logs / 'gen-api.stock.log')
    _, gen_on = run_native(on_dir, on_flags, logs / 'gen-api.on.log', metrics=True)
    run_native(off_dir, off_flags, logs / 'gen-api.off.log', metrics=False)
    assert_cutoff_metrics(gen_on, summary_builder, 'evaluate', 'deferred=3', 'gen-api.on.log')
    assert_cutoff_metrics(gen_on, summary_builder, 'boundary', 'ran_changed_bytes=3', 'gen-api.on.log')
    assert_closure_external_folded(gen_on, 'gen-api.on.log')
    assert_dispatch(gen_on, pkg, 'libgen', 1, label='gen-api.on.log')
    assert_dispatch(gen_on, pkg, 'summary', 3, label='gen-api.on.log')
    for index in ('001', '002', '003'):
        assert_contains(on_dir / f'lib/consumer_{index}.summary.txt', 'GeneratedHelper [helperUpdated]')
    compare(stock_dir, on_dir, 'gen-api stock vs on')
    compare(off_dir, on_dir, 'gen-api off vs on')

    print('conditional-closure-api-cutoff: PASS', flush=True)


def run_same_phase(tmp):
    logs = tmp / 'logs'
    pkg = 'api_cutoff_conditional_app'
    builder = f'{pkg}:generate'
    stock, native = tmp / 'stock', tmp / 'native'
    for root in (stock, native):
        _templates.copy(_templates.conditional_closure, root, prepare_conditional_closure)
        (root / 'build.yaml').write_text(f"""targets:
  $default:
    builders:
      {builder}:
        generate_for: [lib/source.dart, lib/consumer.dart]
builders:
  generate:
    import: "package:{pkg}/builder.dart"
    builder_factories: [generate]
    build_extensions:
      ".dart": [".gen.dart"]
    auto_apply: none
    build_to: source
""")
        (root / 'lib/consumer.dart').write_text("""import 'source.dart';
import 'source.gen.dart';

class Consumer {
  final source = SourceModel();
}
""")
        # The resolver records the import, but same-phase outputs remain
        # hidden. The summary observes the handwritten API only.
        (root / 'lib/builder.dart').write_text(r"""import 'package:build/build.dart';

Builder generate(BuilderOptions options) => _Generate();

class _Generate implements Builder {
  @override
  Map<String, List<String>> get buildExtensions => const {
    '.dart': ['.gen.dart'],
  };

  @override
  Future<void> build(BuildStep step) async {
    final output = step.inputId.changeExtension('.gen.dart');
    if (step.inputId.path == 'lib/source.dart') {
      final source = await step.readAsString(step.inputId);
      final version = source.contains('gen-api-v2') ? 2 : 1;
      await step.writeAsString(
        output,
        "import 'source.dart';\nconst version = $version;\n",
      );
      return;
    }
    final library = await step.resolver.libraryFor(step.inputId);
    final model = library.firstFragment.importedLibraries
        .expand((lib) => lib.classes)
        .singleWhere((cls) => cls.name == 'SourceModel');
    final methods = model.methods.map((method) => method.name).join(',');
    await step.writeAsString(output, '// $methods\n');
  }
}
""")

    def build(case, old=None, new=None):
        if old:
            for root in (stock, native):
                edit_unique(root / 'lib/source.dart', old, new)
        run_stock(stock, ['build', '--force-jit'], logs / f'{case}.stock.log')
        _, log = run_native(native, ['--jobs', '2', '--force-jit', '--api-cutoff', builder],
                            logs / f'{case}.native.log')
        compare_trees(stock, native, label=case)
        return log

    build('initial')
    body = build('body', 'source-body-v1', 'source-body-v2')
    assert_cutoff_metrics(body, builder, 'evaluate', 'deferred=1')
    assert_cutoff_metrics(body, builder, 'boundary', 'waived_identical=1')
    assert_dispatch(body, pkg, 'generate', 1)

    api = build('api', '  String label()', "  String extraApi() => 'extra';\n  String label()")
    assert_cutoff_metrics(api, builder, 'evaluate', 'signature_unchanged=0 deferred=0')
    assert_cutoff_metrics(api, builder, 'evaluate', 'signature_changed=1')
    assert_dispatch(api, pkg, 'generate', 2)
    assert_contains(native / 'lib/consumer.gen.dart', 'extraApi')

    changed = build('generated', 'gen-api-v1', 'gen-api-v2')
    assert_cutoff_metrics(changed, builder, 'boundary', 'waived_identical=0 ran_changed_bytes=1')
    assert_dispatch(changed, pkg, 'generate', 2)
    assert_contains(native / 'lib/source.gen.dart', 'version = 2')


def run_workspace(tmp):
    logs = tmp / 'logs'
    stock_dir, off_dir, on_dir = tmp / 'ws-stock', tmp / 'ws-off', tmp / 'ws-on'
    for directory in (stock_dir, off_dir, on_dir):
        _templates.copy(_templates.workspace, directory, prepare_workspace)
        # PreparedFixture copies keep only Pub metadata and the stock CLI, so
        # the workspace root's .dart_tool/pub/workspace_ref.json is dropped;
        # without it the copy is not recognized as a Pub workspace and no
        # member builders load. A repeat pub get restores it (resolution is
        # already locked, so this is a fast no-op).
        pub_get(directory)

    summary_files = ('consumer_a/lib/consumer_001.summary.txt',
                     'consumer_a/lib/consumer_002.summary.txt',
                     'consumer_b/lib/consumer_003.summary.txt')
    ws_subpaths = ('producer/lib', 'consumer_a/lib', 'consumer_b/lib')
    stock_flags = ['build', '--workspace', '--force-jit']
    off_flags = ['--workspace', '--jobs', '2', '--force-jit']
    # One worker for the cutoff lane: the opted-out partgen action must warm
    # the same worker the summary actions run on (see prepare_workspace).
    on_flags = ['--workspace', '--jobs', '1', '--force-jit',
                '--api-cutoff', WS_SUMMARY_BUILDER]
    cases = (
        ('clean', 1, 3, 1, 3, None, 'present', f'package:{PRODUCER_PKG}/shared.dart: _SharedParts [partGreeting]', ''),
        ('noop', 0, 0, 0, 0, None, 'present', f'package:{PRODUCER_PKG}/shared.dart: _SharedParts [partGreeting]', ''),
        ('identical', 1, 3, 1, 0, (3, 0, 0), 'present', f'package:{PRODUCER_PKG}/shared.dart: _SharedParts [partGreeting]', ''),
        ('broad', 1, 3, 1, 0, (3, 0, 0), 'present', f'package:{PRODUCER_PKG}/shared.dart: _SharedParts [partGreeting]', ''),
        ('changed', 1, 3, 1, 3, (0, 3, 0), 'present', f'package:{PRODUCER_PKG}/shared.dart: _SharedParts [partUpdated]', '_SharedParts [partGreeting]'),
        ('missing', 1, 3, 1, 3, (0, 0, 3), 'missing', f'package:{PRODUCER_PKG}/shared.dart: Shared [', '_SharedParts'),
    )

    def edit_all_lanes(rel_path, old, new):
        for root in (stock_dir, off_dir, on_dir):
            edit_literal(root / rel_path, old, new)

    summary_rows = []
    for case_name, off_p, off_s, on_p, on_s, boundary, part_state, summary_has, summary_lacks in cases:
        if case_name == 'identical':
            edit_all_lanes('producer/lib/shared.dart', 'shared-v1', 'shared-v2')
        elif case_name == 'broad':
            edit_all_lanes('producer/lib/shared.dart', 'shared-v2', 'shared-v3')
            edit_all_lanes('producer/lib/util.dart', 'util-v1', 'util-v2')
        elif case_name == 'changed':
            edit_all_lanes('producer/lib/shared.dart', 'shared-v3', 'shared-changed')
        elif case_name == 'missing':
            edit_all_lanes('producer/lib/shared.dart', 'shared-changed', 'shared-missing')

        started = time.monotonic()
        run_stock(stock_dir, stock_flags, logs / f'{case_name}.stock.log')
        stock_ms = int((time.monotonic() - started) * 1000)

        started = time.monotonic()
        _, off_log = run_native(off_dir, off_flags, logs / f'{case_name}.off.log', metrics=True)
        off_ms = int((time.monotonic() - started) * 1000)

        started = time.monotonic()
        _, on_log = run_native(on_dir, on_flags, logs / f'{case_name}.on.log', metrics=True)
        on_ms = int((time.monotonic() - started) * 1000)

        if case_name == 'clean':
            assert_contains(on_log, 'Rust frontend: 4 build action(s)', f'{case_name}.on.log')
        elif case_name == 'noop':
            assert_contains(off_log, 'No work to do (Rust frontend)', f'{case_name}.off.log')
            assert_contains(on_log, 'No work to do (Rust frontend)', f'{case_name}.on.log')
        elif case_name in ('identical', 'broad'):
            assert_contains(on_log, 'worker_starts_total=1 worker_initializes_total=1', f'{case_name}.on.log')
        elif case_name == 'changed':
            assert_contains(on_dir / 'producer/lib/shared.g.dart', "String partUpdated() => 'generated part';")
        elif case_name == 'missing':
            assert_contains(on_dir / 'producer/lib/shared.dart', "part 'shared.g.dart';")

        assert_dispatch(off_log, PRODUCER_PKG, 'partgen', off_p, label=f'{case_name}.off.log')
        assert_dispatch(off_log, PRODUCER_PKG, 'summary', off_s, label=f'{case_name}.off.log')
        assert_dispatch(on_log, PRODUCER_PKG, 'partgen', on_p, label=f'{case_name}.on.log')
        assert_dispatch(on_log, PRODUCER_PKG, 'summary', on_s, label=f'{case_name}.on.log')

        boundary_summary = '-'
        if boundary is not None:
            waived, changed, missing = boundary
            assert_cutoff_metrics(on_log, WS_SUMMARY_BUILDER, 'assess', 'candidates=3', f'{case_name}.on.log')
            assert_cutoff_metrics(on_log, WS_SUMMARY_BUILDER, 'evaluate', 'deferred=3', f'{case_name}.on.log')
            assert_cutoff_metrics(
                on_log, WS_SUMMARY_BUILDER, 'boundary',
                f'waived_identical={waived} ran_changed_bytes={changed} ran_missing_outcome={missing} ran_other_dirty=0',
                f'{case_name}.on.log')
            boundary_count = sum(1 for line in on_log.splitlines()
                                 if f'Rust cutoff metrics: stage=boundary builder={WS_SUMMARY_BUILDER} ' in line)
            assert boundary_count == 1, f'{case_name} emitted stage=boundary {boundary_count} time(s)'
            boundary_summary = f'deferred:3,waived_identical:{waived},ran_changed_bytes:{changed},ran_missing_outcome:{missing}'

        for summary_file in summary_files:
            if summary_has:
                assert_contains(on_dir / summary_file, summary_has, f'{case_name} {summary_file}')
            if summary_lacks:
                assert_not_contains(on_dir / summary_file, summary_lacks, f'{case_name} {summary_file}')

        part_file = on_dir / 'producer/lib/shared.g.dart'
        if part_state == 'present':
            assert part_file.is_file(), f'missing generated part: {part_file}'
        else:
            assert not part_file.exists(), f'unexpected generated part: {part_file}'
        compare_trees(stock_dir, on_dir, ws_subpaths, label=f'{case_name} stock vs on')
        compare_trees(off_dir, on_dir, ws_subpaths, label=f'{case_name} off vs on')

        summary_rows.append(
            f'case={case_name} stock_ms={stock_ms} off_ms={off_ms} on_ms={on_ms} '
            f'off_dispatch=partgen:{off_p},summary:{off_s} on_dispatch=partgen:{on_p},summary:{on_s} '
            f'boundary={boundary_summary} bytes=identical')

    print(f'workspace-api-cutoff: summary (jobs=1 producer={PRODUCER_PKG} '
          f'consumers={CONSUMER_A_PKG}(2)+{CONSUMER_B_PKG}(1))', flush=True)
    for row in summary_rows:
        print(f'  {row}', flush=True)
    print(f'workspace-api-cutoff: PASS cases={len(summary_rows)}', flush=True)


GROUPS = {
    'diff': run_diff,
    'watch': run_watch,
    'generated-part': run_generated_part,
    'combining-part': run_combining_part,
    'conditional-closure': run_conditional_closure,
    'same-phase': run_same_phase,
    'workspace': run_workspace,
}


def main():
    signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(SystemExit(143)))

    def setup(tmp):
        global _templates
        assert os.access(DART, os.X_OK), f'Dart executable not found: {DART}'
        assert os.access(NATIVE, os.X_OK), f'Rust frontend binary not executable: {NATIVE}'
        assert (FIXTURE_DIR / 'build.yaml').is_file(), f'fixture not found: {FIXTURE_DIR}'
        _templates = Templates(tmp)

    run_groups('api-cutoff', 'API_CUTOFF_CASE_GROUP', GROUPS,
               lambda name, tmp: GROUPS[name](tmp), setup=setup)
    print('api-cutoff: PASS', flush=True)


if __name__ == '__main__':
    main()
