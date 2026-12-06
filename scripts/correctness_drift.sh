#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
drift_fixture_dir="$repo_root/fixtures/drift_app"
analyzer_fixture_dir="$repo_root/fixtures/drift_analyzer_app"

known_groups=(
  monolithic
  analyzer-core
  analyzer-rename-delete
  analyzer-failure
  not-shared
  watch-analyzer
  watch-not-shared
)

selected_groups=()
if [[ -z "${DRIFT_CASE_GROUP:-}" || "${DRIFT_CASE_GROUP:-}" == all ]]; then
  selected_groups=("${known_groups[@]}")
else
  IFS=',' read -r -a selected_groups <<<"$DRIFT_CASE_GROUP"
fi
for group in "${selected_groups[@]}"; do
  valid=0
  for known in "${known_groups[@]}"; do
    [[ "$group" == "$known" ]] && valid=1
  done
  if ((valid == 0)); then
    printf 'drift: invalid case groups: %s; expected all or comma-separated %s\n' \
      "$DRIFT_CASE_GROUP" "${known_groups[*]}" >&2
    exit 2
  fi
done

temporary_dir=$(mktemp -d "${TMPDIR:-/tmp}/build-runner-accelerator-drift.XXXXXX")
workspace_root="$temporary_dir/workspace"
fixture_root="$workspace_root/fixtures"
mono_log_dir="$temporary_dir/monolithic"
analyzer_log_dir="$temporary_dir/analyzer"
ns_log_dir="$temporary_dir/not-shared"
analyzer_results_dir="$temporary_dir/analyzer-results"
ns_results_dir="$temporary_dir/not-shared-results"
analyzer_stock_dir="$fixture_root/analyzer-stock"
analyzer_rust_dir="$fixture_root/analyzer-rust"
analyzer_stock_baseline="$workspace_root/baselines/analyzer-stock"
analyzer_rust_baseline="$workspace_root/baselines/analyzer-rust"
analyzer_template="$workspace_root/templates/drift_analyzer_app"
drift_app_template="$workspace_root/templates/drift_app"
pub_get_args=()
if [[ "${PUB_GET_OFFLINE:-0}" == 1 ]]; then
  pub_get_args+=(--offline)
fi
stock_pid=
rust_pid=
watch_pid=
watch_dir=
log_path=
watch_label=
watch_active=0
current_label=drift
current_log_dir=$temporary_dir
analyzer_baseline_ready=0
analyzer_template_ready=0
drift_app_template_ready=0

cleanup() {
  local cleanup_status=$?
  if [[ -n "$watch_pid" ]]; then
    worker_stop_process_group "$watch_pid"
    watch_pid=
  fi
  verification_cleanup_dirs "$cleanup_status" "$temporary_dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  if ((watch_active == 1)); then
    verification_watch_fail "$watch_label" "$watch_dir" "$log_path" "$watch_pid" "$@"
  else
    VERIFY_SCRIPT_LABEL="$current_label" VERIFY_FAIL_LOG_DIR="$current_log_dir" \
      verification_fail "$@"
  fi
}

group_selected() {
  local wanted=$1
  local group
  for group in "${selected_groups[@]}"; do
    [[ "$group" == "$wanted" ]] && return 0
  done
  return 1
}

group_progress() {
  local group=$1
  if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
    local progress_file=$VERIFY_GROUP_PROGRESS_FILE
    local pending="${progress_file}.tmp"
    printf '%s %s\n' "$(date +%s)" "$group" >"$pending"
    mv -- "$pending" "$progress_file"
  fi
}

assert_same_tree() {
  local expected_root=$1
  local actual_root=$2
  [[ -d "$expected_root" ]] || fail "missing expected directory: $expected_root"
  [[ -d "$actual_root" ]] || fail "missing actual directory: $actual_root"

  local expected_files actual_files file
  expected_files=$(cd "$expected_root" && find . -type f -printf '%P\n' | sort)
  actual_files=$(cd "$actual_root" && find . -type f -printf '%P\n' | sort)
  [[ "$expected_files" == "$actual_files" ]] || {
    printf '%s\n' "--- generated file list mismatch ---" >&2
    diff -u <(printf '%s\n' "$expected_files") <(printf '%s\n' "$actual_files") >&2 || true
    fail "generated file lists differ: $expected_root vs $actual_root"
  }
  [[ -n "$expected_files" ]] || return 0
  while IFS= read -r file; do
    assert_same_file "$expected_root/$file" "$actual_root/$file"
  done <<<"$expected_files"
}

assert_missing() {
  local path=$1
  [[ ! -e "$path" ]] || fail "unexpected stale output: $path"
}

copy_template() {
  local template=$1
  local directory=$2
  remove_tree "$directory"
  mkdir -p "$(dirname -- "$directory")"
  cp -R "$template" "$directory"
}

prepare_template() {
  local fixture=$1
  local template=$2
  mkdir -p "$template/lib"
  cp "$fixture/pubspec.yaml" "$template/pubspec.yaml"
  cp "$fixture/pubspec.lock" "$template/pubspec.lock"
  cp "$fixture/build.yaml" "$template/build.yaml"
  cp -R "$fixture/lib" "$template/"
  verification_run_pub_get "$template" "pub-get/$(basename "$template")" \
    "$dart_bin" "$pub_cache" "${pub_get_args[@]}" || \
    fail "pub get failed in $template"
}

ensure_analyzer_template() {
  if ((analyzer_template_ready == 0)); then
    prepare_template "$analyzer_fixture_dir" "$analyzer_template"
    analyzer_template_ready=1
  fi
}

ensure_drift_app_template() {
  if ((drift_app_template_ready == 0)); then
    prepare_template "$drift_fixture_dir" "$drift_app_template"
    drift_app_template_ready=1
  fi
}

drift_watch_begin() {
  local name=$1
  local build_yaml=$2
  shift 2
  watch_dir="$fixture_root/$name-watch"
  results_dir="$temporary_dir/$name-watch-results"
  log_path="$results_dir/watch.log"
  mkdir -p "$watch_dir/lib" "$results_dir"
  cp "$analyzer_fixture_dir/pubspec.yaml" "$watch_dir/pubspec.yaml"
  cp "$analyzer_fixture_dir/pubspec.lock" "$watch_dir/pubspec.lock"
  cp "$build_yaml" "$watch_dir/build.yaml"
  cp -R "$analyzer_fixture_dir/lib" "$watch_dir/"
  watch_smoke_start "$@"
}

drift_watch_end() {
  worker_stop_process_group "$watch_pid"
  watch_pid=
}

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
worker_ensure_frontend || fail 'Rust frontend build failed'
mkdir -p "$fixture_root" "$mono_log_dir" "$analyzer_log_dir" "$ns_log_dir"
worker_attach "$workspace_root"

run_group_monolithic() {
  current_label=drift-compatibility
  current_log_dir=$mono_log_dir
  watch_active=0
  ensure_drift_app_template
  stock_dir="$fixture_root/mono-stock"
  rust_dir="$fixture_root/mono-rust"
  copy_template "$drift_app_template" "$stock_dir"
  copy_template "$drift_app_template" "$rust_dir"
mono_run_stock() { verification_run_stock_default "$1" "$2"; }
mono_run_rust() {
  local directory=$1
  local log=$2
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$directory" worker_run_frontend build --root "$directory" --dart "$dart_bin" \
    --jobs 1
}
mono_run_stock "$stock_dir" "$mono_log_dir/initial.stock.log" || fail 'stock build failed'
mono_run_rust "$rust_dir" "$mono_log_dir/initial.rust.log" || fail 'Rust build failed'

assert_same_tree \
  "$stock_dir/.dart_tool/build/generated/drift_app" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app"
assert_same_tree "$stock_dir/lib" "$rust_dir/lib"
assert_same_file "$stock_dir/lib/database.g.dart" "$rust_dir/lib/database.g.dart"
assert_same_file \
  "$stock_dir/.dart_tool/build/generated/drift_app/lib/database.drift.g.part" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app/lib/database.drift.g.part"
assert_same_file \
  "$stock_dir/.dart_tool/build/generated/drift_app/lib/schema.drift.drift_elements.json" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app/lib/schema.drift.drift_elements.json"
grep -Fq 'Rust frontend:' "$mono_log_dir/initial.rust.log" || \
  fail 'Rust drift build did not execute actions'

mono_run_rust "$rust_dir" "$mono_log_dir/no-op.rust.log" || fail 'Rust no-op failed'
grep -Fq 'No work to do (Rust frontend)' "$mono_log_dir/no-op.rust.log" || \
  fail 'Rust drift no-op was not reported'

printf 'CREATE TABLE users (\n  id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,\n  name TEXT NOT NULL,\n  email TEXT NOT NULL\n);\n' >"$stock_dir/lib/schema.drift"
printf 'CREATE TABLE users (\n  id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,\n  name TEXT NOT NULL,\n  email TEXT NOT NULL\n);\n' >"$rust_dir/lib/schema.drift"
mono_run_stock "$stock_dir" "$mono_log_dir/change.stock.log" || fail 'stock changed build failed'
mono_run_rust "$rust_dir" "$mono_log_dir/change.rust.log" || fail 'Rust changed build failed'
assert_same_tree \
  "$stock_dir/.dart_tool/build/generated/drift_app" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app"
assert_same_tree "$stock_dir/lib" "$rust_dir/lib"
assert_same_file "$stock_dir/lib/database.g.dart" "$rust_dir/lib/database.g.dart"
assert_same_file \
  "$stock_dir/.dart_tool/build/generated/drift_app/lib/database.drift.g.part" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app/lib/database.drift.g.part"
assert_same_file \
  "$stock_dir/.dart_tool/build/generated/drift_app/lib/schema.drift.drift_elements.json" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app/lib/schema.drift.drift_elements.json"

# Remove the schema and its include together so both runners exercise stale
# generated-output cleanup without turning the source into an invalid Drift
# program. This is the valid deletion path; a dangling include is expected to
# fail in both implementations and is covered by the failure probes.
sed -i "s/@DriftDatabase(include: {'schema.drift'})/@DriftDatabase()/" \
  "$stock_dir/lib/database.dart" "$rust_dir/lib/database.dart"
rm -f -- "$stock_dir/lib/schema.drift" "$rust_dir/lib/schema.drift"
mono_run_stock "$stock_dir" "$mono_log_dir/delete.stock.log" || fail 'stock delete build failed'
mono_run_rust "$rust_dir" "$mono_log_dir/delete.rust.log" || fail 'Rust delete build failed'
assert_same_tree \
  "$stock_dir/.dart_tool/build/generated/drift_app" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_app"
assert_same_tree "$stock_dir/lib" "$rust_dir/lib"
assert_same_file "$stock_dir/lib/database.g.dart" "$rust_dir/lib/database.g.dart"

printf 'drift-compatibility: multi-factory=yes per-factory-mapping=yes drift-input=yes cleanup=yes\n'
}

assert_manifest_chain() {
  local manifest=$1
  MANIFEST_PATH="$manifest" python3 - <<'PY' || exit 1
import json
import os

with open(os.environ["MANIFEST_PATH"], encoding="utf-8") as manifest_file:
    entries = json.load(manifest_file)["builders"]
by_id = {entry["id"]: entry for entry in entries}

required = [
    "drift_dev:preparing_builder",
    "drift_dev:analyzer#factory0",
    "drift_dev:analyzer#factory1",
    "drift_dev:modular",
    "drift_analyzer_app:analyzer_probe",
]
missing = [builder_id for builder_id in required if builder_id not in by_id]
if missing:
    raise AssertionError(f"manifest is missing builders: {missing}")

phases = {builder_id: by_id[builder_id]["phase"] for builder_id in required}
if not (
    phases["drift_dev:preparing_builder"]
    < phases["drift_dev:analyzer#factory0"]
    < phases["drift_dev:analyzer#factory1"]
    < phases["drift_dev:modular"]
    < phases["drift_analyzer_app:analyzer_probe"]
):
    raise AssertionError(f"unexpected phase chain: {phases}")

modular = by_id["drift_dev:modular"]
if modular["build_to"] != "source":
    raise AssertionError(f"modular build_to is not source: {modular}")
if modular["required_input_suffixes"] != [".drift.drift_module.json"]:
    raise AssertionError(f"unexpected modular required inputs: {modular}")
if {suffix for extension in modular["extensions"] for suffix in extension["output_suffixes"]} != {".drift.dart"}:
    raise AssertionError(f"unexpected modular outputs: {modular}")
modular_extensions = {
    extension["input_suffix"]: extension["output_suffixes"]
    for extension in modular["extensions"]
}
if modular_extensions != {
    ".dart": [".drift.dart"],
    ".drift": [".drift.dart"],
}:
    raise AssertionError(f"unexpected modular mappings: {modular_extensions}")

analyzer = by_id["drift_dev:analyzer#factory1"]
if not {
    ".dart.drift_module.json",
    ".drift.drift_module.json",
}.issubset({suffix for extension in analyzer["extensions"] for suffix in extension["output_suffixes"]}):
    raise AssertionError(f"analyzer does not publish both module artifacts: {analyzer}")
PY
}

analyzer_compare_outputs() {
  local label=$1
  local schema_stem=${2:-schema}
  assert_same_tree \
    "$stock_dir/.dart_tool/build/generated/drift_analyzer_app" \
    "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app"
  assert_same_tree "$stock_dir/lib" "$rust_dir/lib"

  local generated_stock="$stock_dir/.dart_tool/build/generated/drift_analyzer_app/lib"
  local generated_rust="$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib"
  [[ -f "$generated_stock/database.dart.drift_elements.json" ]] || \
    fail "$label missing discover output"
  [[ -f "$generated_stock/database.dart.drift_module.json" ]] || \
    fail "$label missing analyzer module output"
  [[ -f "$generated_stock/${schema_stem}.drift.drift_elements.json" ]] || \
    fail "$label missing Drift discover output"
  [[ -f "$generated_stock/${schema_stem}.drift.drift_module.json" ]] || \
    fail "$label missing Drift analyzer module output"
  [[ -f "$generated_stock/${schema_stem}.drift.types.temp.dart" ]] || \
    fail "$label missing generated type helper output"
  [[ -f "$generated_rust/${schema_stem}.drift.types.temp.dart" ]] || \
    fail "$label missing native generated type helper output"
  assert_same_file "$stock_dir/lib/database.drift.dart" "$rust_dir/lib/database.drift.dart"
  assert_same_file "$stock_dir/lib/${schema_stem}.drift.dart" \
    "$rust_dir/lib/${schema_stem}.drift.dart"
  assert_missing \
    "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/database.drift.dart"
  assert_missing \
    "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/${schema_stem}.drift.dart"
  grep -Fq 'elements=present:' "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label did not read discover cache artifact"
  grep -Fq 'module=present:' "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label did not read analyzer cache artifact"
  grep -Fq 'module=present:' "$rust_dir/lib/${schema_stem}.drift_analyzer_probe.txt" || \
    fail "$label did not read the Drift analyzer cache artifact"
  grep -Fq 'types=present:' "$rust_dir/lib/${schema_stem}.drift_analyzer_probe.txt" || \
    fail "$label did not observe the optional type helper"
  grep -Fq 'input_library=drift_analyzer_app' \
    "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label inputLibrary was not available"
  grep -Fq 'library_for=drift_analyzer_app' \
    "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label resolver.libraryFor was not available"
  grep -Fq 'find_library_by_name=drift_analyzer_app' \
    "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label resolver.findLibraryByName was not available"
  grep -Fq 'asset_id_for_element=lib/database.dart' \
    "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label resolver.assetIdForElement was not available"
  grep -Fq 'language_version=3.13' \
    "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label package language version was not visible"
}

analyzer_run_stock() {
  local directory=$1
  local log=$2
  verification_run_stock_build "$directory" "build/stock/$(basename "$directory")" "$log" \
    "$dart_bin" "$pub_cache" build
}

analyzer_run_rust() {
  local directory=$1
  local log=$2
  local jobs=$3
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$directory" worker_run_frontend build \
    --root "$directory" --dart "$dart_bin" --jobs "$jobs"
}

run_clean_baseline() {
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/clean.stock.log" || fail 'stock clean build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/clean.rust.log" 1 || fail 'Rust clean build failed'
analyzer_compare_outputs clean
assert_manifest_chain \
  "$rust_dir/.dart_tool/build_runner_accelerator/builder-manifest.json"
grep -Fq 'drift_dev:analyzer#factory0' \
  "$rust_dir/.dart_tool/build_runner_accelerator/builder-manifest.json" || \
  fail 'manifest did not expand the discover factory'
grep -Fq 'drift_dev:analyzer#factory1' \
  "$rust_dir/.dart_tool/build_runner_accelerator/builder-manifest.json" || \
  fail 'manifest did not expand the analyzer factory'
}

run_core_cases() {
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/no-op.rust.log" 1 || fail 'Rust no-op failed'
grep -Fq 'No work to do (Rust frontend)' "$analyzer_log_dir/no-op.rust.log" || \
  fail 'Rust analyzer no-op was not reported'

# Exercise a Dart source change while keeping the library resolvable.
sed -i 's/class AppDatabase/class AppDatabaseV2/' \
  "$stock_dir/lib/database.dart" "$rust_dir/lib/database.dart"
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/dart-change.stock.log" || \
  fail 'stock Dart change build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/dart-change.rust.log" 2 || \
  fail 'Rust Dart change build failed'
analyzer_compare_outputs dart-change

# Exercise a Drift source change and the generated type-helper output.
sed -i 's/name TEXT NOT NULL,/name TEXT NOT NULL, email TEXT NOT NULL,/' \
  "$stock_dir/lib/schema.drift" "$rust_dir/lib/schema.drift"
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/drift-change.stock.log" || \
  fail 'stock Drift change build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/drift-change.rust.log" 1 || \
  fail 'Rust Drift change build failed'
analyzer_compare_outputs drift-change
}

run_rename_delete_cases() {
# A rename must remove the old inventory and publish the new mapping.
for directory in "$stock_dir" "$rust_dir"; do
  mv "$directory/lib/schema.drift" "$directory/lib/schema_renamed.drift"
  sed -i "s/schema.drift/schema_renamed.drift/" "$directory/lib/database.dart"
done
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/rename.stock.log" || fail 'stock rename build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/rename.rust.log" 2 || fail 'Rust rename build failed'
analyzer_compare_outputs rename schema_renamed
assert_missing \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema.drift.drift_elements.json"

# Remove the include and the input together, so the deletion is valid and
# exercises stale cache/source output inventory instead of a dangling include.
for directory in "$stock_dir" "$rust_dir"; do
  sed -i "s/@DriftDatabase(include: {'schema_renamed.drift'})/@DriftDatabase()/" \
    "$directory/lib/database.dart"
  find "$directory/lib" -maxdepth 1 -type f -name 'schema_renamed.drift' -delete
done
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/delete.stock.log" || fail 'stock deletion build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/delete.rust.log" 1 || fail 'Rust deletion build failed'
assert_same_tree \
  "$stock_dir/.dart_tool/build/generated/drift_analyzer_app" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app"
assert_same_tree "$stock_dir/lib" "$rust_dir/lib"
assert_missing \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema_renamed.drift.drift_elements.json"
assert_missing "$rust_dir/lib/schema_renamed.drift.dart"
assert_missing "$rust_dir/lib/schema_renamed.drift.drift_analyzer_probe.txt"
assert_missing \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema_renamed.drift.drift_module.json"
assert_missing \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema_renamed.drift.types.temp.dart"
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/delete-no-op.rust.log" 2 || \
  fail 'Rust deletion no-op failed'
grep -Fq 'No work to do (Rust frontend)' "$analyzer_log_dir/delete-no-op.rust.log" || \
  fail 'Rust deletion no-op was not reported'
}

run_failure_cases() {
# Restore a valid analyzer input before exercising failure and recovery. The
# deletion case above intentionally leaves no type helper to compare.
for directory in "$stock_dir" "$rust_dir"; do
  cp "$analyzer_fixture_dir/lib/schema.drift" "$directory/lib/schema.drift"
  printf '%s\n' \
    "import 'package:drift/drift.dart';" \
    '' \
    'class ExtraTable extends Table {' \
    '  IntColumn get id => integer()();' \
    '}' \
    > "$directory/lib/extra.dart"
  sed -i \
    -e "s/@DriftDatabase()/@DriftDatabase(include: {'schema.drift', 'extra.dart'})/" \
    -e "s/@DriftDatabase(include: {'schema.drift'})/@DriftDatabase(include: {'schema.drift', 'extra.dart'})/" \
    "$directory/lib/database.dart"
done
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/failure-baseline.stock.log" || \
  fail 'stock failure baseline build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/failure-baseline.rust.log" 1 || \
  fail 'Rust failure baseline build failed'
analyzer_compare_outputs failure-baseline

# Make the modular actions dirty before switching to a configuration that
# raises after their writeAsString call. This is the semantic-warning case
# covered by drift_dev's fatal_warnings behavior: generation still proceeds,
# but the Builder raises after publishing its in-memory source output.
for directory in "$stock_dir" "$rust_dir"; do
  sed -i "s/@DriftDatabase(include: {'schema.drift', 'extra.dart'})/@DriftDatabase(include: {'schema.drift', 'extra.dart'}, queries: {'brokenQuery': 'SELECT * FROM another'})/" \
    "$directory/lib/database.dart"
  printf '\nCREATE TABLE broken (\n  id INTEGER NOT NULL PRIMARY KEY,\n  unknown INTEGER NOT NULL REFERENCES another ("table")\n);\n' \
    >> "$directory/lib/schema.drift"
done

# The modular Builder writes its output before raising FatalWarningException.
# Native must keep both source and cache inventories unchanged until the full
# dirty batch succeeds. Keep the successful inventory as the recovery oracle.
for file in "$rust_dir"/lib/*.drift_analyzer_probe.txt; do
  cp "$file" "$analyzer_results_dir/$(basename "$file")"
done
for file in "$rust_dir"/lib/*.drift.dart; do
  cp "$file" "$analyzer_results_dir/failure-before.$(basename "$file")"
done
mkdir -p "$analyzer_results_dir/failure-cache-before"
cp -R \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/." \
  "$analyzer_results_dir/failure-cache-before/"
for directory in "$stock_dir" "$rust_dir"; do
  cp "$analyzer_fixture_dir/build.failure.yaml" "$directory/build.yaml"
done
if analyzer_run_stock "$stock_dir" "$analyzer_log_dir/failure.stock.log"; then
  fail 'stock failure probe unexpectedly succeeded'
fi
if analyzer_run_rust "$rust_dir" "$analyzer_log_dir/failure.rust.log" 2; then
  fail 'Rust failure probe unexpectedly succeeded'
fi
grep -Fq 'drift_dev:modular' "$analyzer_log_dir/failure.stock.log" || \
  fail 'stock failure did not reach drift_dev:modular'
grep -Fq 'Drift emitted warnings and the `fatal_warnings` build option is enabled.' \
  "$analyzer_log_dir/failure.rust.log" || \
  fail 'Rust failure did not come from modular fatal warnings'
for file in "$analyzer_results_dir"/*.drift_analyzer_probe.txt; do
  assert_same_file "$file" "$rust_dir/lib/$(basename "$file")"
done
for file in "$analyzer_results_dir"/failure-before.*.drift.dart; do
  output=$(basename "$file" | sed 's/^failure-before\.//')
  assert_same_file "$file" "$rust_dir/lib/$output"
done
assert_same_tree \
  "$analyzer_results_dir/failure-cache-before" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app"

for directory in "$stock_dir" "$rust_dir"; do
  cp "$analyzer_fixture_dir/build.yaml" "$directory/build.yaml"
done
analyzer_run_stock "$stock_dir" "$analyzer_log_dir/recovery.stock.log" || \
  fail 'stock recovery build failed'
analyzer_run_rust "$rust_dir" "$analyzer_log_dir/recovery.rust.log" 1 || \
  fail 'Rust recovery build failed'
analyzer_compare_outputs recovery
}


ensure_analyzer_baseline() {
  if ((analyzer_baseline_ready == 1)); then
    restore_baseline "$analyzer_stock_baseline" "$analyzer_stock_dir"
    restore_baseline "$analyzer_rust_baseline" "$analyzer_rust_dir"
    stock_dir=$analyzer_stock_dir
    rust_dir=$analyzer_rust_dir
    return 0
  fi
  ensure_analyzer_template
  stock_dir=$analyzer_stock_dir
  rust_dir=$analyzer_rust_dir
  copy_template "$analyzer_template" "$stock_dir"
  copy_template "$analyzer_template" "$rust_dir"
  mkdir -p "$analyzer_results_dir"
  run_clean_baseline
  mkdir -p "$(dirname -- "$analyzer_stock_baseline")"
  cp -Rp "$stock_dir" "$analyzer_stock_baseline"
  cp -Rp "$rust_dir" "$analyzer_rust_baseline"
  analyzer_baseline_ready=1
}

run_group_analyzer() {
  local group=$1
  current_label=drift-analyzer-compatibility
  current_log_dir=$analyzer_log_dir
  watch_active=0
  ensure_analyzer_baseline
  case "$group" in
    analyzer-core) run_core_cases ;;
    analyzer-rename-delete) run_rename_delete_cases ;;
    analyzer-failure) run_failure_cases ;;
  esac
  printf 'drift-analyzer-compatibility: case=%s chain=preparing-analyzer-modular factories=2 input-mappings=2 required-input=cache-artifact cache-read=yes resolver-api=yes type-helper=yes source-output=yes source-cache=yes\n' "${group#analyzer-}"
}

run_group_not_shared() {
  current_label=drift-not-shared-compatibility
  current_log_dir=$ns_log_dir
  watch_active=0
  ensure_analyzer_template
  stock_dir="$fixture_root/ns-stock"
  rust_dir="$fixture_root/ns-rust"
  copy_template "$analyzer_template" "$stock_dir"
  copy_template "$analyzer_template" "$rust_dir"
  cp "$analyzer_fixture_dir/build.not_shared.yaml" "$stock_dir/build.yaml"
  cp "$analyzer_fixture_dir/build.not_shared.yaml" "$rust_dir/build.yaml"
  mkdir -p "$ns_results_dir"
  results_dir=$ns_results_dir
ns_compare_outputs() {
  local label=$1
  local schema_stem=${2:-schema}
  local stock_cache="$stock_dir/.dart_tool/build/generated/drift_analyzer_app"
  local rust_cache="$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app"
  assert_same_tree "$stock_cache" "$rust_cache"
  assert_same_tree "$stock_dir/lib" "$rust_dir/lib"
  assert_same_file "$stock_dir/lib/database.drift.dart" "$rust_dir/lib/database.drift.dart"
  for suffix in \
    drift_elements.json drift_module.json types.temp.dart; do
    [[ -f "$stock_cache/lib/${schema_stem}.drift.$suffix" ]] || \
      fail "$label missing stock analyzer artifact: ${schema_stem}.drift.$suffix"
  done
  [[ -f "$stock_cache/lib/${schema_stem}.drift_prep.json" ]] || \
    fail "$label missing physical preparing artifact"
  [[ -f "$stock_cache/lib/${schema_stem}.expr.temp.dart" ]] || \
    fail "$label missing physical expression helper"
  grep -Fq 'module=present:' "$rust_dir/lib/database.drift_analyzer_probe.txt" || \
    fail "$label did not expose the module artifact to a later normal builder"
  grep -Fq 'types=present:' "$rust_dir/lib/${schema_stem}.drift_analyzer_probe.txt" || \
    fail "$label did not expose the optional type helper before cleanup"
}

assert_manifest_contract() {
  local manifest=$1
  MANIFEST_PATH="$manifest" python3 - <<'PY' || exit 1
import json
import os

with open(os.environ['MANIFEST_PATH'], encoding='utf-8') as manifest_file:
    builders = json.load(manifest_file)['builders']
by_id = {builder['id']: builder for builder in builders}
required = [
    'drift_dev:preparing_builder',
    'drift_dev:analyzer#factory0',
    'drift_dev:analyzer#factory1',
    'drift_dev:not_shared',
    'drift_analyzer_app:analyzer_probe',
    'drift_dev:cleanup',
]
missing = [builder_id for builder_id in required if builder_id not in by_id]
if missing:
    raise AssertionError(f'missing builders: {missing}')

normal = required[:-1]
phases = [by_id[builder_id]['phase'] for builder_id in normal]
if phases != sorted(phases) or len(set(phases)) != len(phases):
    raise AssertionError(f'unexpected normal phase order: {dict(zip(normal, phases))}')

not_shared = by_id['drift_dev:not_shared']
if not_shared['build_to'] != 'source':
    raise AssertionError(f'not_shared does not build to source: {not_shared}')
if not_shared['is_optional']:
    raise AssertionError(f'not_shared unexpectedly became an optional builder: {not_shared}')
if not_shared['required_input_suffixes'] != ['.drift_prep.json']:
    raise AssertionError(f'unexpected not_shared required inputs: {not_shared}')
if not_shared['extensions'] != [{
    'input_suffix': '.dart',
    'input_match': 'suffix',
    'input_anchored': False,
    'output_suffixes': ['.drift.dart'],
}]:
    raise AssertionError(f'unexpected not_shared mapping: {not_shared}')

cleanup = by_id['drift_dev:cleanup']
if cleanup['kind'] != 'post_process':
    raise AssertionError(f'cleanup is not post-process: {cleanup}')
if cleanup['input_extensions'] != [
    '.temp.dart', '.drift_prep.json', '.drift_module.json'
]:
    raise AssertionError(f'cleanup did not retain full runtime inputs: {cleanup}')
PY
}

ns_run_stock() {
  local log=$1
  verification_run_stock_build "$stock_dir" "build/stock" "$log" \
    "$dart_bin" "$pub_cache" build
}

ns_run_rust() {
  local log=$1
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$rust_dir" \
    worker_run_frontend build --root "$rust_dir" --dart "$dart_bin" --jobs 1
}

ns_run_stock "$ns_log_dir/clean.stock.log" || fail 'stock clean build failed'
ns_run_rust "$ns_log_dir/clean.rust.log" || fail 'native clean build failed'
ns_compare_outputs clean
assert_manifest_contract \
  "$rust_dir/.dart_tool/build_runner_accelerator/builder-manifest.json"
grep -Fq '"postProcessResults"' "$stock_dir/.dart_tool/build/asset_graph.json" || \
  fail 'stock graph did not record post-process cleanup'
grep -Fq '"deletedPrimaryInput",true' "$stock_dir/.dart_tool/build/asset_graph.json" || \
  fail 'stock cleanup did not logically delete its primary inputs'

ns_run_stock "$ns_log_dir/no-op.stock.log" || fail 'stock no-op failed'
ns_run_rust "$ns_log_dir/no-op.rust.log" || fail 'native no-op failed'
ns_compare_outputs no-op
grep -Fq 'No work to do (Rust frontend)' "$ns_log_dir/no-op.rust.log" || \
  fail 'native no-op was not reported'

sed -i 's/class AppDatabase/class AppDatabaseV2/' \
  "$stock_dir/lib/database.dart" "$rust_dir/lib/database.dart"
ns_run_stock "$ns_log_dir/dart-change.stock.log" || fail 'stock Dart change failed'
ns_run_rust "$ns_log_dir/dart-change.rust.log" || fail 'native Dart change failed'
ns_compare_outputs dart-change

sed -i 's/name TEXT NOT NULL,/name TEXT NOT NULL, email TEXT NOT NULL,/' \
  "$stock_dir/lib/schema.drift" "$rust_dir/lib/schema.drift"
ns_run_stock "$ns_log_dir/sql-change.stock.log" || fail 'stock SQL change failed'
ns_run_rust "$ns_log_dir/sql-change.rust.log" || fail 'native SQL change failed'
ns_compare_outputs sql-change

for directory in "$stock_dir" "$rust_dir"; do
  cp "$analyzer_fixture_dir/lib/schema.drift" "$directory/lib/extra.drift"
  sed -i "s/{'schema.drift'}/{'schema.drift', 'extra.drift'}/" \
    "$directory/lib/database.dart"
done
ns_run_stock "$ns_log_dir/add.stock.log" || fail 'stock input addition failed'
ns_run_rust "$ns_log_dir/add.rust.log" || fail 'native input addition failed'
ns_compare_outputs add extra

for directory in "$stock_dir" "$rust_dir"; do
  mv "$directory/lib/extra.drift" "$directory/lib/renamed.drift"
  sed -i 's/extra.drift/renamed.drift/' "$directory/lib/database.dart"
done
ns_run_stock "$ns_log_dir/rename.stock.log" || fail 'stock input rename failed'
ns_run_rust "$ns_log_dir/rename.rust.log" || fail 'native input rename failed'
ns_compare_outputs rename renamed
assert_missing "$rust_dir/lib/extra.drift_analyzer_probe.txt"
assert_missing "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/extra.drift.drift_module.json"

for directory in "$stock_dir" "$rust_dir"; do
  sed -i "s/, 'renamed.drift'//" "$directory/lib/database.dart"
  find "$directory/lib" -maxdepth 1 -type f -name 'renamed.drift' -delete
done
ns_run_stock "$ns_log_dir/delete.stock.log" || fail 'stock input deletion failed'
ns_run_rust "$ns_log_dir/delete.rust.log" || fail 'native input deletion failed'
ns_compare_outputs delete
assert_missing "$rust_dir/lib/renamed.drift_analyzer_probe.txt"
assert_missing "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/renamed.drift.drift_module.json"

# The not_shared builder emits its source output before fatal_warnings raises.
# Native must retain the preceding successful output/cache/graph transaction.
cp "$rust_dir/lib/database.drift.dart" "$ns_results_dir/database.before-failure.dart"
cp -R "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app" \
  "$ns_results_dir/cache-before-failure"
cp "$rust_dir/.dart_tool/build_runner_accelerator/graph-v3.bin" \
  "$ns_results_dir/graph-before-failure.bin"
for directory in "$stock_dir" "$rust_dir"; do
  sed -i "s/@DriftDatabase(include: {'schema.drift'})/@DriftDatabase(include: {'schema.drift'}, queries: {'brokenQuery': 'SELECT * FROM missing_table'})/" \
    "$directory/lib/database.dart"
  cp "$analyzer_fixture_dir/build.not_shared.failure.yaml" "$directory/build.yaml"
done
if ns_run_stock "$ns_log_dir/failure.stock.log"; then
  fail 'stock failure probe unexpectedly succeeded'
fi
if ns_run_rust "$ns_log_dir/failure.rust.log"; then
  fail 'native failure probe unexpectedly succeeded'
fi
grep -Fq 'Drift emitted warnings and the `fatal_warnings` build option is enabled.' \
  "$ns_log_dir/failure.rust.log" || \
  fail 'native failure did not come from not_shared fatal warnings'
assert_same_file "$ns_results_dir/database.before-failure.dart" \
  "$rust_dir/lib/database.drift.dart"
assert_same_tree "$ns_results_dir/cache-before-failure" \
  "$rust_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app"
assert_same_file "$ns_results_dir/graph-before-failure.bin" \
  "$rust_dir/.dart_tool/build_runner_accelerator/graph-v3.bin"

for directory in "$stock_dir" "$rust_dir"; do
  sed -i "/queries: {'brokenQuery'/s/, queries: {'brokenQuery': 'SELECT \* FROM missing_table'}//" \
    "$directory/lib/database.dart"
  cp "$analyzer_fixture_dir/build.not_shared.yaml" "$directory/build.yaml"
done
ns_run_stock "$ns_log_dir/recovery.stock.log" || fail 'stock recovery failed'
ns_run_rust "$ns_log_dir/recovery.rust.log" || fail 'native recovery failed'
ns_compare_outputs recovery

printf 'drift-not-shared-compatibility: not-shared=yes cleanup=full logical-delete=yes physical-cache=yes normal-visibility=yes clean-noop=yes dart-sql-change=yes add-delete-rename=yes stale-cleanup=yes failure-atomic=yes recovery=yes\n'
}

run_group_watch_analyzer() {
  watch_active=1
  watch_label=drift-analyzer-watch
  drift_watch_begin analyzer "$analyzer_fixture_dir/build.yaml"
watch_smoke_wait_initial \
  "lib/schema.drift_analyzer_probe.txt" \
  "lib/database.drift_analyzer_probe.txt" \
  "lib/schema.drift.dart" \
  "lib/database.drift.dart"
cp "$watch_dir/lib/schema.drift.dart" "$results_dir/schema.before.drift.dart"
cp "$watch_dir/lib/schema.drift_analyzer_probe.txt" \
  "$results_dir/schema.before.drift_analyzer_probe.txt"
# Let the watch loop enter its receive state after the initial build before
# removing an output that it must classify as a user-triggered deletion.
sleep 1

find "$watch_dir/lib" -maxdepth 1 -type f \
  -name 'schema.drift.dart' -delete
wait_for_rebuild 1
sleep 1
rebuild_count=$(grep -Fc 'Change detected; rebuilding' "$log_path" || true)
((rebuild_count == 1)) || \
  fail "generated output deletion caused $rebuild_count rebuild events"
[[ -f "$watch_dir/lib/schema.drift.dart" ]] || \
  fail 'drift_dev:modular source output was not restored'
cmp "$results_dir/schema.before.drift.dart" "$watch_dir/lib/schema.drift.dart" || \
  fail 'restored modular source output differs from baseline'

sed -i 's/name TEXT NOT NULL,/name TEXT NOT NULL, email TEXT NOT NULL,/' \
  "$watch_dir/lib/schema.drift"
wait_for_rebuild 2
sleep 1
rebuild_count=$(grep -Fc 'Change detected; rebuilding' "$log_path" || true)
((rebuild_count == 2)) || fail "Drift source edit caused $rebuild_count rebuild events"
if cmp -s "$results_dir/schema.before.drift_analyzer_probe.txt" \
  "$watch_dir/lib/schema.drift_analyzer_probe.txt"; then
  fail 'Drift source edit did not change analyzer probe output'
fi
if cmp -s "$results_dir/schema.before.drift.dart" "$watch_dir/lib/schema.drift.dart"; then
  fail 'Drift source edit did not change modular source output'
fi
grep -Fq 'email' \
  "$watch_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema.drift.drift_module.json" || \
  fail 'Drift source edit did not update the analyzer cache artifact'

watch_smoke_assert_worker_retained 2
printf 'drift-analyzer-watch: generated-output-delete=yes drift-edit=yes event-count=2\n'
  drift_watch_end
}

run_group_watch_not_shared() {
  watch_active=1
  watch_label=drift-not-shared-watch
  drift_watch_begin not-shared "$analyzer_fixture_dir/build.not_shared.failure.yaml" --jobs 1
wait_for_success_count() {
  local expected=$1
  for _ in $(seq 1 "$(verification_watch_poll_iterations 300)"); do
    local succeeded
    succeeded=$(grep -Ec 'Rust watch cycle metrics: .* success=true' "$log_path" || true)
    if ((succeeded >= expected)); then return 0; fi
    kill -0 "$watch_pid" 2>/dev/null || fail 'watch process exited'
    sleep 0.2
  done
  fail "watch completion timed out at count $expected"
}

wait_for_failure_count() {
  local expected=$1
  for _ in $(seq 1 "$(verification_watch_poll_iterations 300)"); do
    local failures
    failures=$(grep -Fc 'fatal_warnings' "$log_path" || true)
    if ((failures >= expected)); then return 0; fi
    kill -0 "$watch_pid" 2>/dev/null || fail 'watch process exited after failure'
    sleep 0.2
  done
  fail 'watch failure was not observed'
}

wait_for_success_count 1
[[ -f "$watch_dir/lib/database.drift.dart" ]] || fail 'initial not_shared output missing'
[[ -f "$watch_dir/lib/schema.drift_analyzer_probe.txt" ]] || fail 'initial analyzer probe missing'
cp "$watch_dir/lib/database.drift.dart" "$results_dir/database.initial.dart"
sleep 1

find "$watch_dir/lib" -maxdepth 1 -type f -name 'database.drift.dart' -delete
wait_for_success_count 2
assert_restored="$watch_dir/lib/database.drift.dart"
[[ -f "$assert_restored" ]] || fail 'deleted not_shared output was not restored'
cmp "$results_dir/database.initial.dart" "$assert_restored" >/dev/null || \
  fail 'restored not_shared output differs from baseline'

sed -i 's/name TEXT NOT NULL,/name TEXT NOT NULL, email TEXT NOT NULL,/' \
  "$watch_dir/lib/schema.drift"
wait_for_success_count 3
if cmp -s "$results_dir/database.initial.dart" "$watch_dir/lib/database.drift.dart"; then
  fail 'SQL edit did not update not_shared output'
fi
cp "$watch_dir/lib/database.drift.dart" "$results_dir/database.before-failure.dart"
cp "$watch_dir/.dart_tool/build_runner_accelerator/graph-v3.bin" \
  "$results_dir/graph.before-failure.bin"

sed -i "s/@DriftDatabase(include: {'schema.drift'})/@DriftDatabase(include: {'schema.drift'}, queries: {'brokenQuery': 'SELECT * FROM missing_table'})/" \
  "$watch_dir/lib/database.dart"
wait_for_failure_count 1
sleep 1
cmp "$results_dir/database.before-failure.dart" "$watch_dir/lib/database.drift.dart" >/dev/null || \
  fail 'failed watch attempt published not_shared output'
cmp "$results_dir/graph.before-failure.bin" \
  "$watch_dir/.dart_tool/build_runner_accelerator/graph-v3.bin" >/dev/null || \
  fail 'failed watch attempt published graph state'

sed -i "/queries: {'brokenQuery'/s/, queries: {'brokenQuery': 'SELECT \* FROM missing_table'}//" \
  "$watch_dir/lib/database.dart"
wait_for_success_count 4

mv "$watch_dir/lib/schema.drift" "$watch_dir/lib/schema_renamed.drift"
sed -i 's/schema.drift/schema_renamed.drift/' "$watch_dir/lib/database.dart"
wait_for_success_count 5
[[ -f "$watch_dir/lib/schema_renamed.drift_analyzer_probe.txt" ]] || \
  fail 'renamed input output missing'
[[ ! -e "$watch_dir/lib/schema.drift_analyzer_probe.txt" ]] || \
  fail 'renamed input left stale source output'
[[ ! -e "$watch_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema.drift.drift_module.json" ]] || \
  fail 'renamed input left stale cache output'

sed -i "s/@DriftDatabase(include: {'schema_renamed.drift'})/@DriftDatabase()/" \
  "$watch_dir/lib/database.dart"
find "$watch_dir/lib" -maxdepth 1 -type f -name 'schema_renamed.drift' -delete
wait_for_success_count 6
[[ ! -e "$watch_dir/lib/schema_renamed.drift_analyzer_probe.txt" ]] || \
  fail 'deleted input left stale source output'

cp "$analyzer_fixture_dir/lib/schema.drift" "$watch_dir/lib/schema.drift"
sed -i "s/@DriftDatabase()/@DriftDatabase(include: {'schema.drift'})/" \
  "$watch_dir/lib/database.dart"
wait_for_success_count 7
[[ -f "$watch_dir/lib/schema.drift_analyzer_probe.txt" ]] || \
  fail 'recreated input did not restore source output'
[[ -f "$watch_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema.drift.drift_module.json" ]] || \
  fail 'recreated input did not restore cache output'

printf 'drift-not-shared-watch: output-delete=yes sql-change=yes failure-atomic=yes recovery=yes rename=yes input-delete=yes recreate=yes\n'
  drift_watch_end
}

if group_selected monolithic; then
  group_progress monolithic
  run_group_monolithic
fi
for analyzer_group in analyzer-core analyzer-rename-delete analyzer-failure; do
  if group_selected "$analyzer_group"; then
    group_progress "$analyzer_group"
    run_group_analyzer "$analyzer_group"
  fi
done
if group_selected not-shared; then
  group_progress not-shared
  run_group_not_shared
fi
if group_selected watch-analyzer; then
  group_progress watch-analyzer
  run_group_watch_analyzer
fi
if group_selected watch-not-shared; then
  group_progress watch-not-shared
  run_group_watch_not_shared
fi
if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
  : >"$VERIFY_GROUP_PROGRESS_FILE"
fi
printf 'drift: PASS\n'
