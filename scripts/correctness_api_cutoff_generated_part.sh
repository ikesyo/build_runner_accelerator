#!/usr/bin/env bash
set -euo pipefail

# Compare generated-part cutoff, boundary fallback, and shared-part replay
# with cutoff disabled and with stock build_runner.

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
lockfile_source="$repo_root/pubspec.lock"
temporary_dir=$(mktemp -d)
workspace_root="$temporary_dir/workspace"
fixture_root="$workspace_root/fixtures"
pub_get_args=()
if [[ "${PUB_GET_OFFLINE:-0}" == 1 ]]; then
  pub_get_args+=(--offline)
fi

remove_tree() {
  local path=$1
  [[ -e "$path" || -L "$path" ]] || return 0
  if [[ -L "$path" ]]; then
    rm -f -- "$path"
    return 0
  fi
  find "$path" -depth -type f -delete
  find "$path" -depth -type l -delete
  find "$path" -depth -type d -empty -delete
}

cleanup() {
  local cleanup_status=$?
  if ((cleanup_status != 0)) && [[ "${VERIFY_KEEP_TEMP_ON_FAILURE:-1}" != 0 ]]; then
    printf 'verification: retaining failure workspace(s) and logs\n' >&2
    return 0
  fi
  remove_tree "$temporary_dir"
}
trap cleanup EXIT

fail() {
  printf 'api-cutoff-generated-part: FAIL: %s\n' "$*" >&2
  for log in "$temporary_dir"/*.log; do
    [[ -f "$log" ]] || continue
    printf '%s\n' "--- $log ---" >&2
    sed -n '1,240p' "$log" >&2
  done
  exit 1
}

assert_contains() {
  local file=$1
  local expected=$2
  grep -Fq -- "$expected" "$file" || fail "${file##*/} does not contain: $expected"
}

assert_same_file() {
  local expected=$1
  local actual=$2
  [[ -f "$expected" ]] || fail "missing expected file: $expected"
  [[ -f "$actual" ]] || fail "missing actual file: $actual"
  cmp "$expected" "$actual" || fail "file mismatch: $expected vs $actual"
}

assert_metrics_line() {
  local file=$1
  local stage=$2
  local fragment=$3
  local line
  line=$(grep -F "Rust cutoff metrics: stage=$stage builder=api_cutoff_fanout_app:summary" "$file" | head -1) \
    || fail "${file##*/} has no stage=$stage cutoff metrics line"
  [[ "$line" == *"$fragment"* ]] \
    || fail "${file##*/} stage=$stage line lacks '$fragment': $line"
}

assert_dispatch() {
  local file=$1 builder=$2 dispatched=$3 replay_dispatched=${4:-0}
  local prefix="Rust execution metrics: builder=api_cutoff_fanout_app:$builder "
  if [[ "$dispatched" == 0 ]]; then
    if grep -Fq "$prefix" "$file"; then
      fail "${file##*/} unexpectedly dispatched $builder"
    fi
  else
    grep -Fxq "${prefix}dispatched=$dispatched replay_dispatched=$replay_dispatched" "$file" \
      || fail "${file##*/} expected $dispatched $builder dispatches ($replay_dispatched on replay)"
  fi
}

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
worker_ensure_frontend || fail 'Rust frontend build failed'
mkdir -p "$fixture_root"
worker_attach "$workspace_root" || fail 'unable to attach repository package'

GENERATED_PART=1 bash "$script_dir/generate_api_cutoff_fanout_fixture.sh" 3 \
  "$fixture_root/app-src" >"$temporary_dir/generate.log" 2>&1 \
  || fail 'fixture generation failed'

# Partgen observes two typed body markers. The first controls a method
# name and the second changes only the generated method body.
python3 - "$fixture_root/app-src/lib" <<'PYEOF'
from pathlib import Path
import sys

lib = Path(sys.argv[1])
shared = lib / "shared.dart"
source = shared.read_text()
shared.write_text(source.replace(
    "  int compute",
    "  String partMethod() => 'method-v1';\n"
    "  String partBody() => 'part-body-v1';\n\n"
    "  int compute",
))
builder = lib / "builder.dart"
source = builder.read_text()
anchor = "    await buildStep.writeAsString(\n      buildStep.inputId.changeExtension('.g.dart'),"
assert source.count(anchor) == 1
source = source.replace(anchor, """    final method = source.contains("'method-v2'") ? 'partUpdated' : 'partGreeting';
    final body = source.contains("'part-body-v2'") ? 'changed body' : 'generated part';
""" + anchor)
anchor = "String partGreeting() => 'generated part';"
assert source.count(anchor) == 1
builder.write_text(source.replace(anchor, "String $method() => '$body';"))
PYEOF

prepare_copy() {
  local directory=$1
  cp -R "$fixture_root/app-src" "$directory"
  cp "$lockfile_source" "$directory/pubspec.lock"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" "${pub_get_args[@]}" || fail "pub get failed for $directory"
}

stock_dir="$fixture_root/app-stock"
on_dir="$fixture_root/app-on"
off_dir="$fixture_root/app-off"
prepare_copy "$stock_dir"
prepare_copy "$on_dir"
prepare_copy "$off_dir"

run_stock() {
  local directory=$1
  local log=$2
  verification_run_stock_build "$directory" "build/stock/$(basename "$directory")" "$log" \
    "$dart_bin" "$pub_cache" build --force-jit --delete-conflicting-outputs
}

run_rust() {
  local directory=$1
  local log=$2
  shift 2
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$directory" worker_run_frontend build \
    --root "$directory" --dart "$dart_bin" --jobs 2 --force-jit "$@"
}

run_on() {
  run_rust "$on_dir" "$1" --api-cutoff api_cutoff_fanout_app:summary
}

run_off() {
  run_rust "$off_dir" "$1"
}

edit_literal() {
  local file=$1 old=$2 new=$3
  python3 - "$file" "$old" "$new" <<'PYEOF' || fail "edit failed for $file"
from pathlib import Path
import sys

path = Path(sys.argv[1])
old, new = (f"'{argument}'" for argument in sys.argv[2:])
source = path.read_text()
assert source.count(old) == 1, f"edit anchor {old} not found exactly once"
path.write_text(source.replace(old, new))
PYEOF
}

edit_shared() {
  local directory
  for directory in "$stock_dir" "$off_dir" "$on_dir"; do
    edit_literal "$directory/lib/shared.dart" "$1" "$2"
  done
}

compare_outputs() {
  local left=$1
  local right=$2
  local index
  for index in 001 002 003; do
    assert_same_file "$left/lib/consumer_$index.summary.txt" \
      "$right/lib/consumer_$index.summary.txt"
  done
  assert_same_file "$left/lib/shared.g.dart" "$right/lib/shared.g.dart"
}

# Initial builds: stock proves the byte-parity baseline for this
# shape; the cutoff-on build learns fingerprint evidence.
run_stock "$stock_dir" "$temporary_dir/initial.stock.log" || fail 'stock initial build failed'
run_on "$temporary_dir/initial.on.log" || fail 'cutoff-on initial build failed'
run_off "$temporary_dir/initial.off.log" || fail 'cutoff-off initial build failed'
assert_contains "$temporary_dir/initial.on.log" 'Rust frontend: 4 build action(s)'
# The summaries record the mixin the generated part declares,
# which proves the summary builders resolved the part itself,
# not just its file.
assert_contains "$on_dir/lib/consumer_001.summary.txt" '_SharedParts [partGreeting]'
compare_outputs "$stock_dir" "$on_dir"
compare_outputs "$stock_dir" "$off_dir"

# No-op builds learn nothing and run nothing.
run_on "$temporary_dir/noop.on.log" || fail 'cutoff-on no-op build failed'
assert_contains "$temporary_dir/noop.on.log" 'No work to do (Rust frontend)'

# The very first edit can use the committed generated part as its baseline.
edit_shared shared-v1 shared-v2
run_stock "$stock_dir" "$temporary_dir/body.stock.log" || fail 'stock body build failed'
BUILD_RUNNER_ACCELERATOR_METRICS=1 run_on "$temporary_dir/body.on.log" \
  || fail 'cutoff-on body build failed'
BUILD_RUNNER_ACCELERATOR_METRICS=1 run_off "$temporary_dir/body.off.log" \
  || fail 'cutoff-off body build failed'
assert_metrics_line "$temporary_dir/body.on.log" assess 'candidates=3'
assert_metrics_line "$temporary_dir/body.on.log" evaluate 'deferred=3'
assert_metrics_line "$temporary_dir/body.on.log" boundary 'waived_identical=3'
grep -Eq '^Rust cutoff metrics: changed_units=.* baseline_units=1($| )' "$temporary_dir/body.on.log" \
  || fail 'body.on.log expected baseline_units=1 in cutoff metrics'
assert_dispatch "$temporary_dir/body.on.log" partgen 1
assert_dispatch "$temporary_dir/body.on.log" summary 0
assert_dispatch "$temporary_dir/body.off.log" partgen 1
assert_dispatch "$temporary_dir/body.off.log" summary 3
compare_outputs "$on_dir" "$off_dir"
compare_outputs "$stock_dir" "$on_dir"

# Producer-stability inheritance: prime the part's fingerprint
# record with a build the producer sits out (a comment-only edit
# to one consumer reruns just its summary, whose dep walk learns
# the part's fingerprint while the producer does not rewrite it),
# then edit a library only the consumers observe.
python3 - "$on_dir/lib/consumer_002.dart" <<'PYEOF' || fail 'priming edit failed'
import sys

path = sys.argv[1]
source = open(path).read()
anchor = "class Consumer002 {"
if source.count(anchor) != 1:
    raise SystemExit("priming anchor not found")
open(path, "w").write(source.replace(anchor, anchor + "\n  // Priming revision."))
PYEOF
run_on "$temporary_dir/prime.on.log" || fail 'cutoff-on priming build failed'
assert_contains "$temporary_dir/prime.on.log" 'Rust frontend: 1 build action(s)'

edit_util() {
  local directory=$1
  python3 - "$directory/lib/util.dart" <<'PYEOF' || fail "util edit failed for $directory"
import sys

path = sys.argv[1]
source = open(path).read()
if source.count("'util-v1'") != 1:
    raise SystemExit("util edit anchor not found")
open(path, "w").write(source.replace("'util-v1'", "'util-v2'"))
PYEOF
}
edit_util "$stock_dir"
edit_util "$on_dir"
edit_util "$off_dir"
run_stock "$stock_dir" "$temporary_dir/util.stock.log" || fail 'stock util build failed'
BUILD_RUNNER_ACCELERATOR_METRICS=1 run_on "$temporary_dir/util.on.log" \
  || fail 'cutoff-on util build failed'
assert_contains "$temporary_dir/util.on.log" 'No work to do (Rust frontend)'
assert_metrics_line "$temporary_dir/util.on.log" assess 'candidates=3'
assert_metrics_line "$temporary_dir/util.on.log" evaluate 'signature_unchanged=3'
assert_metrics_line "$temporary_dir/util.on.log" evaluate 'generated_asset=0'
run_off "$temporary_dir/util.off.log" || fail 'cutoff-off util build failed'
compare_outputs "$stock_dir" "$on_dir"
compare_outputs "$off_dir" "$on_dir"

changed_generated() {
  local lane=$1 old=$2 new=$3
  edit_shared "$old" "$new"
  run_stock "$stock_dir" "$temporary_dir/$lane.stock.log" || fail "$lane stock build failed"
  run_off "$temporary_dir/$lane.off.log" || fail "$lane cutoff-off build failed"
  BUILD_RUNNER_ACCELERATOR_METRICS=1 run_on "$temporary_dir/$lane.on.log" \
    || fail "$lane cutoff-on build failed"
  assert_metrics_line "$temporary_dir/$lane.on.log" evaluate 'deferred=3'
  assert_metrics_line "$temporary_dir/$lane.on.log" boundary 'ran_changed_bytes=3'
  assert_dispatch "$temporary_dir/$lane.on.log" partgen 1
  assert_dispatch "$temporary_dir/$lane.on.log" summary 3
  compare_outputs "$stock_dir" "$on_dir"
  compare_outputs "$off_dir" "$on_dir"
}

changed_generated method method-v1 method-v2
for index in 001 002 003; do
  assert_contains "$on_dir/lib/consumer_$index.summary.txt" '_SharedParts [partUpdated]'
done

# This becomes the positive waiver case once the worker can fingerprint
# changed generated bytes from the transaction overlay.
changed_generated generated-body part-body-v1 part-body-v2
assert_contains "$on_dir/lib/shared.g.dart" "String partUpdated() => 'changed body';"

# Add a real shared-library contributor beside the ordinary part. Partgen
# reads the owner input so a directive edit also schedules it during replay.
python3 - "$fixture_root/app-src" <<'PYEOF'
from pathlib import Path
import sys

root = Path(sys.argv[1])
pubspec = root / "pubspec.yaml"
source = pubspec.read_text()
assert source.count("build_runner: 2.16.2") == 1
assert source.count("build: 4.0.11") == 1
pubspec.write_text(source.replace("build_runner: 2.16.2", "build_runner: 2.17.1")
                         .replace("build: 4.0.11", "build: 5.0.0"))
config = root / "build.yaml"
source = config.read_text().replace(
    "builders:\n  summary:",
    """      api_cutoff_fanout_app:contributor:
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
  summary:""",
)
config.write_text(source)
builder = root / "lib/builder.dart"
source = builder.read_text()
source = "import 'dart:io';\n\n" + source
anchor = "    final source = await buildStep.readAsString(buildStep.inputId);"
assert source.count(anchor) == 1
source = source.replace(anchor, anchor + """
    await buildStep.readAsString(AssetId(buildStep.inputId.package, 'lib/mixed.dart'));
""".rstrip())
anchor = "    final library = await buildStep.resolver.libraryFor(buildStep.inputId);"
assert source.count(anchor) == 1
source = source.replace(anchor, """    if (Platform.environment['BRA_CUTOFF_FAIL_SUMMARY'] == '1') {
      final owner = await buildStep.readAsString(
        AssetId(buildStep.inputId.package, 'lib/mixed.dart'),
      );
      if (owner.contains("part '_br_/mixed.part.dart';")) {
        throw StateError('requested cutoff replay failure');
      }
    }
""" + anchor)
builder.write_text(source + """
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
""")
(root / "lib/mixed.dart").write_text("String mixedValueInput() => 'mixed-v1';\n")
PYEOF

stock_dir="$fixture_root/mixed-stock"
on_dir="$fixture_root/mixed-on"
off_dir="$fixture_root/mixed-off"
prepare_copy "$stock_dir"
prepare_copy "$on_dir"
prepare_copy "$off_dir"

mixed_build() {
  local lane=$1
  run_stock "$stock_dir" "$temporary_dir/$lane.stock.log" || fail "$lane stock build failed"
  run_off "$temporary_dir/$lane.off.log" || fail "$lane cutoff-off build failed"
  BUILD_RUNNER_ACCELERATOR_METRICS=1 run_on "$temporary_dir/$lane.on.log" \
    || fail "$lane cutoff-on build failed"
  diff -r "$stock_dir/lib" "$on_dir/lib" || fail "$lane differs from stock"
  diff -r "$off_dir/lib" "$on_dir/lib" || fail "$lane differs from cutoff-off"
}

edit_mixed() {
  local directory
  for directory in "$stock_dir" "$off_dir" "$on_dir"; do
    edit_literal "$directory/lib/mixed.dart" "$1" "$2"
  done
}

assert_mixed_boundary() {
  local lane=$1
  local log="$temporary_dir/$lane.on.log"
  assert_metrics_line "$log" assess 'candidates=3'
  assert_metrics_line "$log" evaluate 'deferred=3'
  assert_metrics_line "$log" boundary 'waived_identical=3 ran_changed_bytes=0 ran_missing_outcome=0 ran_other_dirty=0'
  [[ "$(grep -Fc 'stage=boundary builder=api_cutoff_fanout_app:summary ' "$log")" == 1 ]] \
    || fail "$lane counted a boundary decision more than once"
}

# A directive replay can leave a summary with an incidental resolver read
# of the edited owner. Record the independent summaries with the contributor
# idle before measuring eligibility for the next transition.
prime_mixed_summaries() {
  local lane=$1 directory index
  for directory in "$stock_dir" "$off_dir" "$on_dir"; do
    for index in 001 002 003; do
      printf '\n// %s\n' "$lane" >>"$directory/lib/consumer_$index.dart"
    done
  done
  mixed_build "$lane"
  assert_dispatch "$temporary_dir/$lane.on.log" contributor 0
  assert_dispatch "$temporary_dir/$lane.on.log" partgen 0
  assert_dispatch "$temporary_dir/$lane.on.log" summary 3
}

mixed_build mixed-initial
prime_mixed_summaries mixed-prime-stable
edit_shared shared-v1 shared-v2
edit_mixed mixed-v1 mixed-v2
mixed_build mixed-stable
assert_mixed_boundary mixed-stable
assert_dispatch "$temporary_dir/mixed-stable.on.log" contributor 1
assert_dispatch "$temporary_dir/mixed-stable.on.log" partgen 1
assert_dispatch "$temporary_dir/mixed-stable.on.log" summary 0
assert_contains "$on_dir/lib/_br_/mixed.part.dart" 'const mixedValue = 2;'

edit_shared shared-v2 shared-v3
edit_mixed mixed-v2 empty
mixed_build mixed-remove
assert_mixed_boundary mixed-remove
assert_dispatch "$temporary_dir/mixed-remove.on.log" partgen 2 1
assert_dispatch "$temporary_dir/mixed-remove.on.log" summary 3 3
[[ ! -e "$on_dir/lib/_br_/mixed.part.dart" ]] || fail 'assembled part survived removal'
if grep -Fq "part '_br_/mixed.part.dart';" "$on_dir/lib/mixed.dart"; then
  fail 'owner directive survived removal'
fi

prime_mixed_summaries mixed-prime-add
edit_shared shared-v3 shared-v4
edit_mixed empty mixed-v3
graph="$on_dir/.dart_tool/build_runner_accelerator/graph-v3.bin"
cp "$graph" "$temporary_dir/previous-graph"
cp -R "$on_dir/lib" "$temporary_dir/previous-lib"
if BRA_CUTOFF_FAIL_SUMMARY=1 BUILD_RUNNER_ACCELERATOR_METRICS=1 \
    run_on "$temporary_dir/replay-failure.on.log"; then
  fail 'expected a failure when summaries run on the directive replay'
fi
assert_contains "$temporary_dir/replay-failure.on.log" 'requested cutoff replay failure'
assert_same_file "$temporary_dir/previous-graph" "$graph"
diff -r "$temporary_dir/previous-lib" "$on_dir/lib" || fail 'replay failure published files'
mixed_build mixed-add
assert_mixed_boundary mixed-add
assert_dispatch "$temporary_dir/mixed-add.on.log" partgen 2 1
assert_dispatch "$temporary_dir/mixed-add.on.log" summary 3 3
assert_contains "$on_dir/lib/mixed.dart" "part '_br_/mixed.part.dart';"
assert_contains "$on_dir/lib/_br_/mixed.part.dart" 'const mixedValue = 1;'

printf 'api-cutoff-generated-part: PASS\n'
