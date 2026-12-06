#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
builder_fixture_dir="$repo_root/fixtures/arbitrary_builder_app"
builder_source="$repo_root/fixtures/arbitrary_dependency_app/lib/dependency_builder.dart"
lock_source="$repo_root/fixtures/arbitrary_dependency_app/pubspec.lock"

known_groups=(
  builder
  dependency-target
  package-target
  watch
)

selected_groups=()
if [[ -z "${ARBITRARY_CASE_GROUP:-}" || "${ARBITRARY_CASE_GROUP:-}" == all ]]; then
  selected_groups=("${known_groups[@]}")
else
  IFS=',' read -r -a selected_groups <<<"$ARBITRARY_CASE_GROUP"
fi
for group in "${selected_groups[@]}"; do
  valid=0
  for known in "${known_groups[@]}"; do
    [[ "$group" == "$known" ]] && valid=1
  done
  if ((valid == 0)); then
    printf 'arbitrary: invalid case groups: %s; expected all or comma-separated %s\n' \
      "$ARBITRARY_CASE_GROUP" "${known_groups[*]}" >&2
    exit 2
  fi
done

pub_get_args=()
if [[ "${PUB_GET_OFFLINE:-0}" == 1 ]]; then
  pub_get_args=(--offline)
fi

temporary_dir=$(mktemp -d)
workspace_root="$temporary_dir/workspace"
fixture_root="$workspace_root/fixtures"
builder_root="$temporary_dir/builder"
dep_root="$temporary_dir/dependency-target"
pkg_root="$temporary_dir/package-target"
stock_pid=
rust_pid=
watch_active=0
current_label=arbitrary
current_log_dir=$temporary_dir

cleanup() {
  local cleanup_status=$?
  paired_watch_stop
  verification_cleanup_dirs "$cleanup_status" "$temporary_dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  if ((watch_active == 1)); then
    paired_watch_fail "$@"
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

run_stock() { verification_run_stock_default "$1" "$2"; }
run_rust() {
  local directory=$1
  local log=$2
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$directory" worker_run_frontend \
    build --root "$directory" --dart "$dart_bin"
}

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
worker_ensure_frontend || fail 'Rust frontend build failed'
mkdir -p "$fixture_root"
worker_attach "$workspace_root"

run_group_builder() {
  current_label=arbitrary-builder
  current_log_dir=$builder_root
  watch_active=0
  case_filter=${CASE_FILTER:-all}
  test_fixtures_dir="$fixture_root"
  test_baselines_dir="$workspace_root/baselines"
  stock_dir="$test_fixtures_dir/builder-stock"
  rust_dir="$test_fixtures_dir/builder-rust"
  stock_baseline_dir="$test_baselines_dir/builder-stock"
  rust_baseline_dir="$test_baselines_dir/builder-rust"
  baseline_ready=0
  no_op_checked=0
  mkdir -p "$test_fixtures_dir"
all_cases=(
  generated-output-delete
  input-delete
  rename
  failure-recovery
  affected-actions
  exclude-glob
  target-sources
  exact-extension
  output-conflict
)

case_selected() {
  local wanted=$1
  local item
  local -a requested
  [[ "$case_filter" == all ]] && return 0
  IFS=',' read -r -a requested <<<"$case_filter"
  for item in "${requested[@]}"; do
    item=${item//[[:space:]]/}
    [[ "$item" == "$wanted" ]] && return 0
  done
  return 1
}

validate_case_filter() {
  [[ "$case_filter" == all ]] && return 0
  local item known
  local -a requested
  IFS=',' read -r -a requested <<<"$case_filter"
  ((${#requested[@]} > 0)) || fail 'CASE_FILTER is empty'
  for item in "${requested[@]}"; do
    item=${item//[[:space:]]/}
    [[ -n "$item" ]] || fail 'CASE_FILTER contains an empty case'
    known=0
    for known_case in "${all_cases[@]}"; do
      if [[ "$item" == "$known_case" ]]; then
        known=1
        break
      fi
    done
    ((known == 1)) || fail "unknown CASE_FILTER case: $item"
  done
}

validate_case_filter

worker_prepare "${pub_get_args[@]}" >/dev/null || fail 'worker pub get failed'

assert_failure_diagnostic() {
  local file=$1
  grep -Eiq 'error|exception|failed|invalid|type' "$file" || {
    printf '%s\n' "--- $file ---" >&2
    sed -n '1,180p' "$file" >&2
    fail "${file##*/} does not contain a failure diagnostic"
  }
}

prepare_package() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$builder_fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$builder_fixture_dir/pubspec.lock" "$directory/pubspec.lock"
  cp "$builder_fixture_dir/build.yaml" "$directory/build.yaml"
  cp "$builder_fixture_dir/lib/arbitrary_builder.dart" "$directory/lib/arbitrary_builder.dart"
  cp "$builder_fixture_dir/lib/input.txt" "$directory/lib/input.txt"
  printf 'special\n' >"$directory/lib/special.txt"
  printf 'ignored\n' >"$directory/lib/ignored.txt"
  printf 'target ignored\n' >"$directory/lib/target-ignored.txt"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" "${pub_get_args[@]}"
}

assert_baseline() {
  local name=$1
  assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
  assert_same_file "$stock_dir/lib/input.meta.txt" "$rust_dir/lib/input.meta.txt"
  assert_same_file "$stock_dir/lib/special.generated.txt" \
    "$rust_dir/lib/special.generated.txt"
  assert_no_file "$stock_dir/lib/ignored.gen.txt"
  assert_no_file "$stock_dir/lib/ignored.meta.txt"
  assert_no_file "$rust_dir/lib/ignored.gen.txt"
  assert_no_file "$rust_dir/lib/ignored.meta.txt"
  assert_no_file "$stock_dir/lib/target-ignored.gen.txt"
  assert_no_file "$stock_dir/lib/target-ignored.meta.txt"
  assert_no_file "$rust_dir/lib/target-ignored.gen.txt"
  assert_no_file "$rust_dir/lib/target-ignored.meta.txt"
  assert_contains "$builder_root/$name.rust.initial.log" \
    'Rust frontend: 4 build action(s)'
}

setup_case() {
  local name=$1
  if ((baseline_ready == 0)); then
    mkdir -p "$test_fixtures_dir" "$test_baselines_dir" "$stock_dir" "$rust_dir"
    prepare_package "$stock_dir"
    prepare_package "$rust_dir"
    run_stock "$stock_dir" "$builder_root/baseline.stock.initial.log"
    run_rust "$rust_dir" "$builder_root/baseline.rust.initial.log"
    cp -Rp "$stock_dir" "$stock_baseline_dir"
    cp -Rp "$rust_dir" "$rust_baseline_dir"
    baseline_ready=1
  else
    restore_baseline "$stock_baseline_dir" "$stock_dir"
    restore_baseline "$rust_baseline_dir" "$rust_dir"
  fi
  cp "$builder_root/baseline.stock.initial.log" \
    "$builder_root/$name.stock.initial.log"
  cp "$builder_root/baseline.rust.initial.log" \
    "$builder_root/$name.rust.initial.log"
  # The exact builder's source output is a .txt input to echo_builder, so the
  # official generated-input dependency adds a fourth native action.
  assert_baseline "$name"
  if (( no_op_checked == 0 )); then
    run_rust "$rust_dir" "$builder_root/$name.rust.no-op.log"
    assert_contains "$builder_root/$name.rust.no-op.log" \
      'No work to do (Rust frontend)'
    no_op_checked=1
  fi
}

run_case_generated_output_delete() {
  local name=generated-output-delete
  setup_case "$name"
  rm -f -- \
    "$stock_dir/lib/input.gen.txt" "$stock_dir/lib/input.meta.txt" \
    "$rust_dir/lib/input.gen.txt" "$rust_dir/lib/input.meta.txt"

  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
  assert_same_file "$stock_dir/lib/input.meta.txt" "$rust_dir/lib/input.meta.txt"
  printf 'arbitrary-builder: generated-output-delete: pass\n'
}

run_case_input_delete() {
  local name=input-delete
  setup_case "$name"
  rm -f -- "$stock_dir/lib/input.txt" "$rust_dir/lib/input.txt"

  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_no_file "$stock_dir/lib/input.gen.txt"
  assert_no_file "$stock_dir/lib/input.meta.txt"
  assert_no_file "$rust_dir/lib/input.gen.txt"
  assert_no_file "$rust_dir/lib/input.meta.txt"
  assert_contains "$builder_root/$name.rust.change.log" \
    'Rust frontend: 0 build action(s)'
  printf 'arbitrary-builder: input-delete: pass\n'
}

run_case_rename() {
  local name=rename
  setup_case "$name"
  mv "$stock_dir/lib/input.txt" "$stock_dir/lib/renamed.txt"
  mv "$rust_dir/lib/input.txt" "$rust_dir/lib/renamed.txt"

  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_same_file "$stock_dir/lib/renamed.gen.txt" "$rust_dir/lib/renamed.gen.txt"
  assert_same_file "$stock_dir/lib/renamed.meta.txt" "$rust_dir/lib/renamed.meta.txt"
  assert_no_file "$stock_dir/lib/input.gen.txt"
  assert_no_file "$stock_dir/lib/input.meta.txt"
  assert_no_file "$rust_dir/lib/input.gen.txt"
  assert_no_file "$rust_dir/lib/input.meta.txt"
  printf 'arbitrary-builder: rename: pass\n'
}

run_case_failure_recovery() {
  local name=failure-recovery
  setup_case "$name"
  cp "$stock_dir/lib/input.gen.txt" "$builder_root/$name.baseline.gen.txt"
  cp "$stock_dir/lib/input.meta.txt" "$builder_root/$name.baseline.meta.txt"

  sed -i 's/suffix: " generated"/suffix: 123/' \
    "$stock_dir/build.yaml" "$rust_dir/build.yaml"
  if run_stock "$stock_dir" "$builder_root/$name.stock.failure.log"; then
    fail 'stock build unexpectedly succeeded with invalid builder options'
  fi
  if run_rust "$rust_dir" "$builder_root/$name.rust.failure.log"; then
    fail 'Rust build unexpectedly succeeded with invalid builder options'
  fi
  assert_failure_diagnostic "$builder_root/$name.stock.failure.log"
  assert_failure_diagnostic "$builder_root/$name.rust.failure.log"

  local stock_output_state=absent
  local rust_output_state=absent
  [[ -e "$stock_dir/lib/input.gen.txt" ]] && stock_output_state=present
  [[ -e "$rust_dir/lib/input.gen.txt" ]] && rust_output_state=present
  [[ "$stock_output_state" == "$rust_output_state" ]] || \
    fail "failure output state differs: stock=$stock_output_state rust=$rust_output_state"

  sed -i 's/suffix: 123/suffix: " generated"/' \
    "$stock_dir/build.yaml" "$rust_dir/build.yaml"
  run_stock "$stock_dir" "$builder_root/$name.stock.recovery.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.recovery.log"
  assert_same_file "$builder_root/$name.baseline.gen.txt" \
    "$stock_dir/lib/input.gen.txt"
  assert_same_file "$builder_root/$name.baseline.gen.txt" \
    "$rust_dir/lib/input.gen.txt"
  assert_same_file "$builder_root/$name.baseline.meta.txt" \
    "$stock_dir/lib/input.meta.txt"
  assert_same_file "$builder_root/$name.baseline.meta.txt" \
    "$rust_dir/lib/input.meta.txt"
  printf 'arbitrary-builder: failure-recovery: pass\n'
}

run_case_affected_actions() {
  local name=affected-actions
  setup_case "$name"
  printf 'other\n' >"$stock_dir/lib/other.txt"
  printf 'other\n' >"$rust_dir/lib/other.txt"
  run_stock "$stock_dir" "$builder_root/$name.stock.add.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.add.log"
  assert_same_file "$stock_dir/lib/other.gen.txt" "$rust_dir/lib/other.gen.txt"
  assert_same_file "$stock_dir/lib/other.meta.txt" "$rust_dir/lib/other.meta.txt"
  assert_contains "$builder_root/$name.rust.add.log" \
    'Rust frontend: 1 build action(s)'
  cp "$rust_dir/lib/other.gen.txt" "$builder_root/$name.other.before.gen.txt"
  cp "$rust_dir/lib/other.meta.txt" "$builder_root/$name.other.before.meta.txt"

  printf 'changed\n' >"$stock_dir/lib/input.txt"
  printf 'changed\n' >"$rust_dir/lib/input.txt"
  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
  assert_same_file "$stock_dir/lib/input.meta.txt" "$rust_dir/lib/input.meta.txt"
  assert_same_file "$builder_root/$name.other.before.gen.txt" \
    "$rust_dir/lib/other.gen.txt"
  assert_same_file "$builder_root/$name.other.before.meta.txt" \
    "$rust_dir/lib/other.meta.txt"
  assert_contains "$builder_root/$name.rust.change.log" \
    'Rust frontend: 1 build action(s)'
  printf 'arbitrary-builder: affected-actions: pass\n'
}

run_case_exclude_glob() {
  local name=exclude-glob
  setup_case "$name"
  printf 'ignored changed\n' >"$stock_dir/lib/ignored.txt"
  printf 'ignored changed\n' >"$rust_dir/lib/ignored.txt"
  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_no_file "$stock_dir/lib/ignored.gen.txt"
  assert_no_file "$stock_dir/lib/ignored.meta.txt"
  assert_no_file "$rust_dir/lib/ignored.gen.txt"
  assert_no_file "$rust_dir/lib/ignored.meta.txt"
  assert_contains "$builder_root/$name.rust.change.log" \
    'No work to do (Rust frontend)'
  printf 'arbitrary-builder: exclude-glob: pass\n'
}

run_case_target_sources() {
  local name=target-sources
  setup_case "$name"
  printf 'target ignored changed\n' >"$stock_dir/lib/target-ignored.txt"
  printf 'target ignored changed\n' >"$rust_dir/lib/target-ignored.txt"
  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_no_file "$stock_dir/lib/target-ignored.gen.txt"
  assert_no_file "$stock_dir/lib/target-ignored.meta.txt"
  assert_no_file "$rust_dir/lib/target-ignored.gen.txt"
  assert_no_file "$rust_dir/lib/target-ignored.meta.txt"
  assert_contains "$builder_root/$name.rust.change.log" \
    'No work to do (Rust frontend)'
  printf 'arbitrary-builder: target-sources: pass\n'
}

run_case_exact_extension() {
  local name=exact-extension
  setup_case "$name"
  printf 'special changed\n' >"$stock_dir/lib/special.txt"
  printf 'special changed\n' >"$rust_dir/lib/special.txt"
  run_stock "$stock_dir" "$builder_root/$name.stock.change.log"
  run_rust "$rust_dir" "$builder_root/$name.rust.change.log"
  assert_same_file "$stock_dir/lib/special.generated.txt" \
    "$rust_dir/lib/special.generated.txt"
  # exact_builder's source output is also a .txt input to echo_builder, so
  # the generated-input dependency contributes one additional action.
  assert_contains "$builder_root/$name.rust.change.log" \
    'Rust frontend: 3 build action(s)'
  printf 'arbitrary-builder: exact-extension: pass\n'
}

write_conflict_build_yaml() {
  local directory=$1
  printf '%s\n' \
    'builders:' \
    '  exact_one:' \
    '    import: "package:arbitrary_builder_app/arbitrary_builder.dart"' \
    '    builder_factories:' \
    '      - exactBuilder' \
    '    build_extensions:' \
    '      "^lib/special.txt":' \
    '        - "lib/special.generated.txt"' \
    '    auto_apply: none' \
    '    build_to: source' \
    '  exact_two:' \
    '    import: "package:arbitrary_builder_app/arbitrary_builder.dart"' \
    '    builder_factories:' \
    '      - exactBuilder' \
    '    build_extensions:' \
    '      "^lib/special.txt":' \
    '        - "lib/special.generated.txt"' \
    '    auto_apply: none' \
    '    build_to: source' \
    '' \
    'targets:' \
    '  $default:' \
    '    sources:' \
    '      include:' \
    '        - lib/**' \
    '    builders:' \
    '      arbitrary_builder_app:exact_one:' \
    '        generate_for:' \
    '          - lib/special.txt' \
    '      arbitrary_builder_app:exact_two:' \
    '        generate_for:' \
    '          - lib/special.txt' >"$directory/build.yaml"
}

run_case_output_conflict() {
  local name=output-conflict
  stock_dir="$test_fixtures_dir/${name}-stock"
  rust_dir="$test_fixtures_dir/${name}-rust"
  prepare_package "$stock_dir"
  prepare_package "$rust_dir"
  write_conflict_build_yaml "$stock_dir"
  write_conflict_build_yaml "$rust_dir"

  if run_stock "$stock_dir" "$builder_root/$name.stock.log"; then
    fail 'stock build unexpectedly accepted colliding outputs'
  fi
  if run_rust "$rust_dir" "$builder_root/$name.rust.log"; then
    fail 'Rust build unexpectedly accepted colliding outputs'
  fi
  assert_contains "$builder_root/$name.stock.log" \
    'outputs collide'
  assert_contains "$builder_root/$name.rust.log" \
    'builder outputs collide'
  printf 'arbitrary-builder: output-conflict: pass\n'
}

run_selected() {
  local name=$1
  shift
  if case_selected "$name"; then
    verification_run_case "arbitrary/$name" "$@"
  fi
}

run_selected generated-output-delete run_case_generated_output_delete
run_selected input-delete run_case_input_delete
run_selected rename run_case_rename
run_selected failure-recovery run_case_failure_recovery
run_selected affected-actions run_case_affected_actions
run_selected exclude-glob run_case_exclude_glob
run_selected target-sources run_case_target_sources
run_selected exact-extension run_case_exact_extension
run_selected output-conflict run_case_output_conflict

printf 'arbitrary-builder: cases=%s pass\n' "$case_filter"
}

run_group_dependency_target() {
  current_label=arbitrary-dependency-target
  current_log_dir=$dep_root
  watch_active=0
  local stock_dir="$fixture_root/dep-stock"
  local rust_dir="$fixture_root/dep-rust"
  worker_prepare >/dev/null || fail 'worker pub get failed'
write_root_pubspec() {
  local directory=$1
  mkdir -p "$directory/lib" "$directory/packages/dependency_target_package"
  cat >"$directory/pubspec.yaml" <<'EOF'
name: arbitrary_dependency_target_app
publish_to: none

environment:
  sdk: ">=3.13.0 <4.0.0"

dependencies:
  build: 4.0.10
  dependency_target_package:
    path: packages/dependency_target_package

dev_dependencies:
  build_runner: 2.16.2
  build_runner_accelerator:
    path: ../..
EOF
  cat >"$directory/build.yaml" <<'EOF'
targets:
  $default:
    sources:
      include:
        - lib/**
    builders:
      dependency_target_package:package_target_seed:
        generate_for:
          - lib/root.txt
EOF
  cat >"$directory/lib/root.dart" <<'EOF'
void main() {}
EOF
  printf 'hello root\n' >"$directory/lib/root.txt"
}

write_dependency_package() {
  local directory=$1
  local package_directory="$directory/packages/dependency_target_package"
  mkdir -p "$package_directory/lib"
  cat >"$package_directory/pubspec.yaml" <<'EOF'
name: dependency_target_package
publish_to: none

environment:
  sdk: ">=3.13.0 <4.0.0"

dependencies:
  build: 4.0.10
EOF
  cat >"$package_directory/build.yaml" <<'EOF'
builders:
  package_target_seed:
    import: "package:dependency_target_package/dependency_builder.dart"
    builder_factories:
      - seedBuilder
    build_extensions:
      ".txt":
        - ".seed.txt"
    auto_apply: none
    build_to: cache

targets:
  $default:
    sources:
      include:
        - lib/**
    builders:
      dependency_target_package:package_target_seed:
        generate_for:
          - lib/input.txt
EOF
  cp "$repo_root/fixtures/arbitrary_dependency_app/lib/dependency_builder.dart" \
    "$package_directory/lib/dependency_builder.dart"
  printf 'hello dependency\n' >"$package_directory/lib/input.txt"
}

prepare_package() {
  local directory=$1
  write_root_pubspec "$directory"
  write_dependency_package "$directory"
  cp "$repo_root/fixtures/arbitrary_dependency_app/pubspec.lock" "$directory/pubspec.lock"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" || \
    fail "pub get failed for $directory"
}

prepare_package "$stock_dir"
prepare_package "$rust_dir"
if ! run_stock "$stock_dir" "$dep_root/stock.initial.log"; then
  fail 'stock initial build failed'
fi
if ! run_rust "$rust_dir" "$dep_root/rust.initial.log"; then
  fail 'Rust initial build failed'
fi

stock_cache=$(find "$stock_dir/.dart_tool/build" -type f -name 'input.seed.txt' -print -quit)
[[ -n "$stock_cache" ]] || fail 'stock dependency target did not produce a cache output'
rust_cache="$rust_dir/.dart_tool/build_runner_accelerator/cache/dependency_target_package/lib/input.seed.txt"
assert_same_file "$stock_cache" "$rust_cache"
stock_root_cache=$(find "$stock_dir/.dart_tool/build" -type f -name 'root.seed.txt' -print -quit)
[[ -n "$stock_root_cache" ]] || fail 'stock root target did not produce a cache output'
rust_root_cache="$rust_dir/.dart_tool/build_runner_accelerator/cache/arbitrary_dependency_target_app/lib/root.seed.txt"
assert_same_file "$stock_root_cache" "$rust_root_cache"
assert_contains "$dep_root/rust.initial.log" 'Rust frontend: 2 build action(s)'

if ! VERIFY_COMMAND_LOG="$dep_root/rust.no-op.log" VERIFY_WORKSPACE="$rust_dir" worker_run_frontend build --root "$rust_dir" --dart "$dart_bin" \
   ; then
  fail 'Rust no-op build failed'
fi
assert_contains "$dep_root/rust.no-op.log" 'No work to do (Rust frontend)'

printf 'changed dependency\n' >"$stock_dir/packages/dependency_target_package/lib/input.txt"
printf 'changed dependency\n' >"$rust_dir/packages/dependency_target_package/lib/input.txt"
if ! run_stock "$stock_dir" "$dep_root/stock.dependency-change.log"; then
  fail 'stock dependency input-change build failed'
fi
if ! VERIFY_COMMAND_LOG="$dep_root/rust.dependency-change.log" VERIFY_WORKSPACE="$rust_dir" worker_run_frontend build --root "$rust_dir" --dart "$dart_bin" \
   ; then
  fail 'Rust dependency input-change build failed'
fi
assert_same_file "$stock_cache" "$rust_cache"
assert_same_file "$stock_root_cache" "$rust_root_cache"
assert_contains "$dep_root/rust.dependency-change.log" 'Rust frontend: 1 build action(s)'

printf 'changed root\n' >"$stock_dir/lib/root.txt"
printf 'changed root\n' >"$rust_dir/lib/root.txt"
if ! run_stock "$stock_dir" "$dep_root/stock.root-change.log"; then
  fail 'stock root input-change build failed'
fi
if ! VERIFY_COMMAND_LOG="$dep_root/rust.root-change.log" VERIFY_WORKSPACE="$rust_dir" worker_run_frontend build --root "$rust_dir" --dart "$dart_bin" \
   ; then
  fail 'Rust root input-change build failed'
fi
assert_same_file "$stock_root_cache" "$rust_root_cache"
assert_contains "$dep_root/rust.root-change.log" 'Rust frontend: 1 build action(s)'

printf 'arbitrary-dependency-target: dependency-owned-target=yes multiple-targets=yes cache-output=yes incremental=yes\n'
}

run_group_package_target() {
  current_label=arbitrary-package-target
  current_log_dir=$pkg_root
  watch_active=0
  local stock_dir="$fixture_root/pkg-stock"
  local rust_dir="$fixture_root/pkg-rust"
  worker_prepare >/dev/null || fail 'worker pub get failed'
write_package_pubspec() {
  local directory=$1
  printf '%s\n' \
    'name: arbitrary_package_target_app' \
    'publish_to: none' \
    '' \
    'environment:' \
    '  sdk: ">=3.13.0 <4.0.0"' \
    '' \
    'dependencies:' \
    '  build: ">=4.0.9 <5.1.0"' \
    '  dependency_builder_package:' \
    '    path: packages/dependency_builder_package' \
    '' \
    'dev_dependencies:' \
    '  build_runner: 2.16.2' \
    '  build_runner_accelerator:' \
    '    path: ../..' >"$directory/pubspec.yaml"
}

write_dependency_pubspec() {
  local directory=$1
  printf '%s\n' \
    'name: dependency_builder_package' \
    'publish_to: none' \
    '' \
    'environment:' \
    '  sdk: ">=3.13.0 <4.0.0"' \
    '' \
    'dependencies:' \
    '  build: ">=4.0.9 <5.1.0"' >"$directory/pubspec.yaml"
}

write_dependency_build_yaml() {
  local directory=$1
  printf '%s\n' \
    'builders:' \
    '  package_seed_builder:' \
    '    import: "package:dependency_builder_package/dependency_builder.dart"' \
    '    builder_factories:' \
    '      - seedBuilder' \
    '    build_extensions:' \
    '      ".txt":' \
    '        - ".seed.txt"' \
    '    defaults:' \
    '      generate_for:' \
    '        include:' \
    '          - lib/**/*.txt' \
    '        exclude:' \
    '          - lib/**/*.seed.txt' \
    '          - lib/**/*.summary.txt' \
    '    auto_apply: dependents' \
    '    build_to: cache' \
    '  package_summary_builder:' \
    '    import: "package:dependency_builder_package/dependency_builder.dart"' \
    '    builder_factories:' \
    '      - summaryBuilder' \
    '    build_extensions:' \
    '      ".txt":' \
    '        - ".summary.txt"' \
    '    required_inputs:' \
    '      - ".seed.txt"' \
    '    defaults:' \
    '      generate_for:' \
    '        include:' \
    '          - lib/**/*.txt' \
    '        exclude:' \
    '          - lib/**/*.seed.txt' \
    '          - lib/**/*.summary.txt' \
    '    auto_apply: dependents' \
    '    build_to: source' >"$directory/build.yaml"
}

write_root_build_yaml() {
  local directory=$1
  printf '%s\n' \
    'targets:' \
    '  $default:' \
    '    sources:' \
    '      include:' \
    '        - lib/**' \
    '      exclude:' \
    '        - lib/ignored.txt' >"$directory/build.yaml"
}

prepare_package() {
  local directory=$1
  local dependency_directory="$directory/packages/dependency_builder_package"
  mkdir -p "$directory/lib" "$dependency_directory/lib"
  write_package_pubspec "$directory"
  write_dependency_pubspec "$dependency_directory"
  write_dependency_build_yaml "$dependency_directory"
  write_root_build_yaml "$directory"
  cp "$builder_source" "$dependency_directory/lib/dependency_builder.dart"
  cp "$lock_source" "$directory/pubspec.lock"
  printf 'hello\n' >"$directory/lib/input.txt"
  printf 'ignored\n' >"$directory/lib/ignored.txt"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" || \
    fail "pub get failed for $directory"
}

run_required() {
  local label=$1
  shift
  if ! "$@"; then
    fail "$label failed"
  fi
}

prepare_package "$stock_dir"
prepare_package "$rust_dir"
run_required 'stock initial build' \
  run_stock "$stock_dir" "$pkg_root/stock.initial.log"
run_required 'Rust initial build' \
  run_rust "$rust_dir" "$pkg_root/rust.initial.log"
assert_same_file "$stock_dir/lib/input.summary.txt" \
  "$rust_dir/lib/input.summary.txt"
assert_contains "$stock_dir/lib/input.summary.txt" 'hello seed summary'
assert_no_file "$stock_dir/lib/ignored.summary.txt"
assert_no_file "$rust_dir/lib/ignored.summary.txt"
assert_contains "$pkg_root/rust.initial.log" \
  'Rust frontend: 2 build action(s)'

run_required 'Rust no-op build' \
  run_rust "$rust_dir" "$pkg_root/rust.no-op.log"
assert_contains "$pkg_root/rust.no-op.log" \
  'No work to do (Rust frontend)'

printf 'changed\n' >"$stock_dir/lib/input.txt"
printf 'changed\n' >"$rust_dir/lib/input.txt"
run_required 'stock input-change build' \
  run_stock "$stock_dir" "$pkg_root/stock.change.log"
run_required 'Rust input-change build' \
  run_rust "$rust_dir" "$pkg_root/rust.change.log"
assert_same_file "$stock_dir/lib/input.summary.txt" \
  "$rust_dir/lib/input.summary.txt"
assert_contains "$stock_dir/lib/input.summary.txt" 'changed seed summary'
assert_contains "$pkg_root/rust.change.log" \
  'Rust frontend: 2 build action(s)'

printf 'arbitrary-package-target: auto-apply=yes target-boundary=yes phase-order=yes\n'
}

prepare_arbitrary_watch_package() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$builder_fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$builder_fixture_dir/pubspec.lock" "$directory/pubspec.lock"
  cp "$builder_fixture_dir/build.yaml" "$directory/build.yaml"
  cp "$builder_fixture_dir/lib/arbitrary_builder.dart" \
    "$directory/lib/arbitrary_builder.dart"
  cp "$builder_fixture_dir/lib/input.txt" "$directory/lib/input.txt"
  mkdir -p "$directory/lib/assets/nested"
  printf 'capture watch\n' >"$directory/lib/assets/nested/input.txt"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" || \
    fail "pub get failed for $directory"
}

run_group_watch() {
  watch_active=1
  local stock_dir="$fixture_root/watch-stock"
  local rust_dir="$fixture_root/watch-rust"
  mkdir -p "$temporary_dir/logs/watch"
  paired_watch_bind 'arbitrary-builder-watch' "$workspace_root" "$stock_dir" "$rust_dir" \
    "$temporary_dir/logs/watch/stock-watch.log" \
    "$temporary_dir/logs/watch/rust-watch.log"
  prepare_arbitrary_watch_package "$stock_dir"
  prepare_arbitrary_watch_package "$rust_dir"
  paired_watch_start
wait_for_initial_outputs() {
  wait_for_path "$stock_dir/lib/input.gen.txt" "$stock_pid"
  wait_for_path "$stock_dir/lib/input.meta.txt" "$stock_pid"
  wait_for_path "$stock_dir/lib/generated/nested/input.dart" "$stock_pid"
  wait_for_path "$rust_dir/lib/input.gen.txt" "$rust_pid"
  wait_for_path "$rust_dir/lib/input.meta.txt" "$rust_pid"
  wait_for_path "$rust_dir/lib/generated/nested/input.dart" "$rust_pid"
  assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
  assert_same_file "$stock_dir/lib/input.meta.txt" "$rust_dir/lib/input.meta.txt"
  assert_same_file \
    "$stock_dir/lib/generated/nested/input.dart" \
    "$rust_dir/lib/generated/nested/input.dart"
}

wait_for_initial_outputs

# Initial outputs can appear before the Rust filesystem watcher is registered.
wait_for_text "$rust_log" "Watching $rust_dir (native filesystem events)" "$rust_pid"

rm -f -- \
  "$stock_dir/lib/input.gen.txt" "$stock_dir/lib/input.meta.txt" \
  "$rust_dir/lib/input.gen.txt" "$rust_dir/lib/input.meta.txt"
wait_for_path "$stock_dir/lib/input.gen.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.meta.txt" "$stock_pid"
wait_for_path "$rust_dir/lib/input.gen.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.meta.txt" "$rust_pid"
assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
assert_same_file "$stock_dir/lib/input.meta.txt" "$rust_dir/lib/input.meta.txt"

paired_watch_atomic_write 'changed\n' "$stock_dir/lib/input.txt" "$rust_dir/lib/input.txt"
wait_for_text "$stock_dir/lib/input.gen.txt" 'changed generated' "$stock_pid"
wait_for_text "$rust_dir/lib/input.gen.txt" 'changed generated' "$rust_pid"
assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
assert_same_file "$stock_dir/lib/input.meta.txt" "$rust_dir/lib/input.meta.txt"

paired_watch_atomic_write 'changed\n' "$stock_dir/lib/assets/nested/input.txt" "$rust_dir/lib/assets/nested/input.txt"
wait_for_text "$stock_dir/lib/generated/nested/input.dart" \
  'changed captured' "$stock_pid"
wait_for_text "$rust_dir/lib/generated/nested/input.dart" \
  'changed captured' "$rust_pid"
assert_same_file \
  "$stock_dir/lib/generated/nested/input.dart" \
  "$rust_dir/lib/generated/nested/input.dart"

mv "$stock_dir/lib/input.txt" "$stock_dir/lib/renamed.txt"
mv "$rust_dir/lib/input.txt" "$rust_dir/lib/renamed.txt"
wait_for_path "$stock_dir/lib/renamed.gen.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/renamed.meta.txt" "$stock_pid"
wait_for_path "$rust_dir/lib/renamed.gen.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/renamed.meta.txt" "$rust_pid"
sleep 1
assert_same_file "$stock_dir/lib/renamed.gen.txt" "$rust_dir/lib/renamed.gen.txt"
assert_same_file "$stock_dir/lib/renamed.meta.txt" "$rust_dir/lib/renamed.meta.txt"
assert_no_file "$stock_dir/lib/input.gen.txt"
assert_no_file "$stock_dir/lib/input.meta.txt"
assert_no_file "$rust_dir/lib/input.gen.txt"
assert_no_file "$rust_dir/lib/input.meta.txt"

rust_rebuilds=$(grep -Fc 'Change detected; rebuilding' "$rust_log" || true)
(( rust_rebuilds >= 3 )) || fail "Rust watch emitted only $rust_rebuilds rebuild events"

printf 'arbitrary-builder-watch: output-delete=yes atomic-save=yes rename=yes\n'
  paired_watch_stop
}

if group_selected builder; then
  group_progress builder
  run_group_builder
fi
if group_selected dependency-target; then
  group_progress dependency-target
  run_group_dependency_target
fi
if group_selected package-target; then
  group_progress package-target
  run_group_package_target
fi
if group_selected watch; then
  group_progress watch
  run_group_watch
fi
if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
  : >"$VERIFY_GROUP_PROGRESS_FILE"
fi
printf 'arbitrary: PASS\n'
