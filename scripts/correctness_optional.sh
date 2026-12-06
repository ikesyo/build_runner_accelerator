#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
builder_fixture_dir="$repo_root/fixtures/optional_builder_app"
cleanup_fixture_dir="$repo_root/fixtures/optional_cleanup_app"

known_groups=(
  builder
  cleanup
  builder-watch
  cleanup-watch
)

selected_groups=()
if [[ -z "${OPTIONAL_CASE_GROUP:-}" || "${OPTIONAL_CASE_GROUP:-}" == all ]]; then
  selected_groups=("${known_groups[@]}")
else
  IFS=',' read -r -a selected_groups <<<"$OPTIONAL_CASE_GROUP"
fi
for group in "${selected_groups[@]}"; do
  valid=0
  for known in "${known_groups[@]}"; do
    [[ "$group" == "$known" ]] && valid=1
  done
  if ((valid == 0)); then
    printf 'optional: invalid case groups: %s; expected all or comma-separated %s\n' \
      "$OPTIONAL_CASE_GROUP" "${known_groups[*]}" >&2
    exit 2
  fi
done

temporary_dir=$(mktemp -d)
workspace_root="$temporary_dir/workspace"
fixture_root="$workspace_root/fixtures"
baselines_dir="$workspace_root/baselines"
builder_log_dir="$temporary_dir/logs/builder"
stock_pid=
rust_pid=
watch_active=0
current_label=optional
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

prepare_optional_builder_package() {
  local directory=$1
  local config=${2:-build.yaml}
  mkdir -p "$directory/lib"
  cp "$builder_fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$builder_fixture_dir/pubspec.lock" "$directory/pubspec.lock"
  cp "$builder_fixture_dir/$config" "$directory/build.yaml"
  cp "$builder_fixture_dir/lib/optional_builder.dart" \
    "$directory/lib/optional_builder.dart"
  cp "$builder_fixture_dir/lib/input.txt" "$directory/lib/input.txt"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" || \
    fail "pub get failed for $directory"
}

prepare_optional_cleanup_package() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$cleanup_fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$cleanup_fixture_dir/pubspec.lock" "$directory/pubspec.lock"
  cp "$cleanup_fixture_dir/build.yaml" "$directory/build.yaml"
  cp "$cleanup_fixture_dir/lib/"* "$directory/lib/"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" || \
    fail "pub get failed for $directory"
}

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"

run_cleanup_stock_only() {
  current_label=optional-cleanup
  watch_active=0
  CONFIG=${CONFIG:-build.yaml}
  cleanup_dir="$temporary_dir/cleanup-stock-only"
  mkdir -p "$cleanup_dir"
  current_log_dir=$cleanup_dir
  c_stock="$cleanup_dir/workspace/fixtures/stock"
  c_rust="$cleanup_dir/workspace/fixtures/rust"
  worker_attach "$cleanup_dir/workspace"
  cleanup_prepare "$c_stock"
  cleanup_run_stock initial
  find "$c_stock/lib" -type f | sort
  printf 'stock observation: %s\n' "$cleanup_dir"
}

run_group_builder() {
  current_label=optional-builder
  current_log_dir=$builder_log_dir
  watch_active=0
  stock_dir=
  rust_dir=
  stock_baseline_dir="$baselines_dir/stock"
  rust_baseline_dir="$baselines_dir/rust"
  baseline_ready=0
  case_filter=${CASE_FILTER:-all}
run_stock() { verification_run_stock_default "$1" "$2"; }
run_rust() { verification_run_rust_default "$1" "$2"; }
prepare_package() {
  prepare_optional_builder_package "$1" "$2"
}

setup_pair() {
  local name=$1
  local config=$2
  if [[ "$config" == build.yaml ]]; then
    stock_dir="$fixture_root/standard-stock"
    rust_dir="$fixture_root/standard-rust"
    if ((baseline_ready == 0)); then
      mkdir -p "$baselines_dir" "$stock_dir" "$rust_dir"
      prepare_package "$stock_dir" "$config"
      prepare_package "$rust_dir" "$config"
      run_stock "$stock_dir" "$builder_log_dir/baseline.stock.initial.log" || \
        fail 'stock optional baseline build failed'
      run_rust "$rust_dir" "$builder_log_dir/baseline.rust.initial.log" || \
        fail 'Rust optional baseline build failed'
      assert_same_outputs \
        lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
        lib/input.glob.txt
      assert_contains "$builder_log_dir/baseline.rust.initial.log" \
        'Rust frontend: 3 build action(s)'
      cp -Rp "$stock_dir" "$stock_baseline_dir"
      cp -Rp "$rust_dir" "$rust_baseline_dir"
      baseline_ready=1
    else
      restore_baseline "$stock_baseline_dir" "$stock_dir"
      restore_baseline "$rust_baseline_dir" "$rust_dir"
    fi
    cp "$builder_log_dir/baseline.stock.initial.log" \
      "$builder_log_dir/$name.stock.initial.log"
    cp "$builder_log_dir/baseline.rust.initial.log" \
      "$builder_log_dir/$name.rust.initial.log"
  else
    stock_dir="$fixture_root/${name}-stock"
    rust_dir="$fixture_root/${name}-rust"
    prepare_package "$stock_dir" "$config"
    prepare_package "$rust_dir" "$config"
  fi
}

assert_same_outputs() {
  local relative
  for relative in "$@"; do
    assert_same_file "$stock_dir/$relative" "$rust_dir/$relative"
  done
}

assert_no_outputs() {
  local directory=$1
  shift
  local relative
  for relative in "$@"; do
    [[ ! -e "$directory/$relative" ]] || \
      fail "unexpected output remains: $directory/$relative"
  done
}

should_run() {
  [[ "$case_filter" == all || "$case_filter" == "$1" ]]
}

if should_run demand; then
  setup_pair demand build.yaml
  assert_same_outputs \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt
  assert_contains "$builder_log_dir/demand.rust.initial.log" \
    'Rust frontend: 3 build action(s)'

  run_rust "$rust_dir" "$builder_log_dir/demand.rust.no-op.log" || \
    fail 'Rust optional-builder no-op failed'
  assert_contains "$builder_log_dir/demand.rust.no-op.log" \
    'No work to do (Rust frontend)'
  printf 'optional-builder: demand: primary=yes secondary=yes no-op=yes\n'
fi

if should_run no-demand; then
  setup_pair no-demand build.no_consumer.yaml
  run_stock "$stock_dir" "$builder_log_dir/no-demand.stock.log" || \
    fail 'stock no-demand build failed'
  run_rust "$rust_dir" "$builder_log_dir/no-demand.rust.log" || \
    fail 'Rust no-demand build failed'
  assert_no_outputs "$stock_dir" lib/input.optional.txt
  assert_no_outputs "$rust_dir" lib/input.optional.txt
  assert_contains "$builder_log_dir/no-demand.rust.log" \
    'No work to do (Rust frontend)'
  printf 'optional-builder: no-demand: skipped=yes\n'
fi

if should_run incremental; then
  setup_pair incremental build.yaml
  printf 'changed optional\n' >"$stock_dir/lib/input.txt"
  printf 'changed optional\n' >"$rust_dir/lib/input.txt"
  run_stock "$stock_dir" "$builder_log_dir/incremental.stock.change.log" || \
    fail 'stock optional incremental build failed'
  run_rust "$rust_dir" "$builder_log_dir/incremental.rust.change.log" || \
    fail 'Rust optional incremental build failed'
  assert_same_outputs \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt
  printf 'optional-builder: incremental: input-change=yes\n'
fi

if should_run failure; then
  setup_pair failure build.failure.yaml
  if run_stock "$stock_dir" "$builder_log_dir/failure.stock.log"; then
    fail 'stock optional failure unexpectedly succeeded'
  fi
  if run_rust "$rust_dir" "$builder_log_dir/failure.rust.log"; then
    fail 'Rust optional failure unexpectedly succeeded'
  fi
  assert_contains "$builder_log_dir/failure.stock.log" 'optional builder failure'
  assert_contains "$builder_log_dir/failure.rust.log" 'optional builder failure'
  assert_no_outputs "$stock_dir" \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt
  assert_no_outputs "$rust_dir" \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt

  cp "$builder_fixture_dir/build.yaml" "$stock_dir/build.yaml"
  cp "$builder_fixture_dir/build.yaml" "$rust_dir/build.yaml"
  run_stock "$stock_dir" "$builder_log_dir/failure.stock.recovery.log" || \
    fail 'stock optional failure recovery failed'
  run_rust "$rust_dir" "$builder_log_dir/failure.rust.recovery.log" || \
    fail 'Rust optional failure recovery failed'
  assert_same_outputs \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt
  printf 'optional-builder: failure-recovery: atomic=yes\n'
fi

if should_run delete; then
  setup_pair delete build.yaml
  rm -f -- "$stock_dir/lib/input.txt" "$rust_dir/lib/input.txt"
  run_stock "$stock_dir" "$builder_log_dir/delete.stock.change.log" || \
    fail 'stock optional input deletion failed'
  run_rust "$rust_dir" "$builder_log_dir/delete.rust.change.log" || \
    fail 'Rust optional input deletion failed'
  assert_no_outputs "$stock_dir" \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt
  assert_no_outputs "$rust_dir" \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt \
    lib/input.glob.txt
  printf 'optional-builder: delete: generated-chain-removed=yes\n'
fi

if should_run rename; then
  setup_pair rename build.yaml
  mv "$stock_dir/lib/input.txt" "$stock_dir/lib/renamed.txt"
  mv "$rust_dir/lib/input.txt" "$rust_dir/lib/renamed.txt"
  run_stock "$stock_dir" "$builder_log_dir/rename.stock.change.log" || \
    fail 'stock optional rename failed'
  run_rust "$rust_dir" "$builder_log_dir/rename.rust.change.log" || \
    fail 'Rust optional rename failed'
  assert_same_outputs lib/renamed.optional.txt lib/renamed.primary.txt
  assert_no_outputs "$stock_dir" \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt
  assert_no_outputs "$rust_dir" \
    lib/input.optional.txt lib/input.final.txt lib/input.primary.txt
  printf 'optional-builder: rename: primary-rebuilt=yes stale-chain-removed=yes\n'
fi

printf 'optional-builder: PASS\n'
}

cleanup_prepare() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$cleanup_fixture_dir/pubspec.yaml" "$cleanup_fixture_dir/pubspec.lock" "$directory/"
  cp "$cleanup_fixture_dir/${CONFIG:-build.yaml}" "$directory/build.yaml"
  cp "$cleanup_fixture_dir/lib/"* "$directory/lib/"
  if [[ "${CONFIG:-build.yaml}" == build.secondary.yaml ]]; then
    printf 'skip\n' >"$directory/lib/input.request"
  fi
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" "$dart_bin" "$pub_cache"
}
cleanup_run_stock() {
  verification_run_stock_build "$c_stock" stock "$cleanup_dir/$1.stock.log" \
    "$dart_bin" "$pub_cache" build --delete-conflicting-outputs
}
cleanup_run_rust() {
  VERIFY_COMMAND_LOG="$cleanup_dir/$1.rust.log" VERIFY_WORKSPACE="$c_rust" worker_run_frontend \
    build --root "$c_rust" --dart "$dart_bin" --jobs 1
}

compare() {
  diff -ru "$c_stock/lib" "$c_rust/lib" || fail "$1 output mismatch"
  local empty="$cleanup_dir/empty" stock_cache rust_cache
  mkdir -p "$empty"
  stock_cache="$c_stock/.dart_tool/build/generated/optional_cleanup_app"
  rust_cache="$c_rust/.dart_tool/build_runner_accelerator/cache/optional_cleanup_app"
  [[ -d "$stock_cache" ]] || stock_cache=$empty
  [[ -d "$rust_cache" ]] || rust_cache=$empty
  (cd "$stock_cache" && find . -type f | sort) >"$cleanup_dir/stock-cache-files"
  (cd "$rust_cache" && find . -type f | sort) >"$cleanup_dir/rust-cache-files"
  diff -u "$cleanup_dir/stock-cache-files" "$cleanup_dir/rust-cache-files" || fail "$1 cache asset mismatch"
  local asset
  while IFS= read -r asset; do
    cmp "$stock_cache/$asset" "$rust_cache/$asset" || fail "$1 cache bytes: $asset"
  done <"$cleanup_dir/stock-cache-files"
}
check_absent() {
  local directory=$1
  local suffix
  for suffix in stage ready final stage.receipt ready.receipt; do
    [[ ! -e "$directory/lib/input.$suffix" ]] || fail "unexpected output: input.$suffix"
  done
}

run_cleanup_config() {
  local config=$1
  CONFIG=$config
  local config_name=${config%.yaml}
  cleanup_dir="$temporary_dir/cleanup-${config_name//./-}"
  mkdir -p "$cleanup_dir"
  current_label=optional-cleanup
  current_log_dir=$cleanup_dir
  watch_active=0
  c_stock="$cleanup_dir/workspace/fixtures/stock"
  c_rust="$cleanup_dir/workspace/fixtures/rust"
  worker_attach "$cleanup_dir/workspace"
cleanup_prepare "$c_stock"
cleanup_run_stock initial
if [[ "${STOCK_ONLY:-0}" == 1 ]]; then
  find "$c_stock/lib" -type f | sort
  printf 'stock observation: %s\n' "$cleanup_dir"
  return 0
fi
worker_ensure_frontend
cleanup_prepare "$c_rust"
cleanup_run_rust initial
compare initial
cleanup_run_stock no-op
cleanup_run_rust no-op
compare no-op
grep -Fq 'No work to do (Rust frontend)' "$cleanup_dir/no-op.rust.log" || fail 'native no-op dispatched actions'
if [[ "${CONFIG:-build.yaml}" == build.no_demand.yaml ]]; then
  check_absent "$c_stock"
  check_absent "$c_rust"
  printf 'optional-cleanup: no-demand PASS\n'
  return 0
fi
if [[ "${CONFIG:-build.yaml}" == build.secondary.yaml ]]; then
  for directory in "$c_stock" "$c_rust"; do
    [[ ! -e "$directory/lib/input.stage.receipt" ]] || fail 'cleanup created demand'
    printf 'demand\n' >"$directory/lib/input.request"
  done
  cleanup_run_stock secondary-demand
  cleanup_run_rust secondary-demand
  compare secondary-demand
  for suffix in stage.receipt ready.receipt; do
    [[ -f "$c_rust/lib/input.$suffix" ]] || fail "missing cleanup after new secondary demand: $suffix"
  done
  cleanup_run_stock secondary-no-op
  cleanup_run_rust secondary-no-op
  compare secondary-no-op
  grep -Fq 'No work to do (Rust frontend)' "$cleanup_dir/secondary-no-op.rust.log" || fail 'secondary demand no-op dispatched actions'
  printf 'optional-cleanup: secondary-demand PASS\n'
  return 0
fi
# Removing normal demand must not let cleanup resurrect an optional chain.
for directory in "$c_stock" "$c_rust"; do
  sed -i '/optional_cleanup_app:consumer:/{n;s/generate_for: .*/enabled: false/;}' "$directory/build.yaml"
done
cleanup_run_stock remove-demand
cleanup_run_rust remove-demand
compare remove-demand
for directory in "$c_stock" "$c_rust"; do
  cp "$cleanup_fixture_dir/${CONFIG:-build.yaml}" "$directory/build.yaml"
done
cleanup_run_stock restore-demand
cleanup_run_rust restore-demand
compare restore-demand
# A missing normal output reuses optional inputs and preserves cleanup bytes.
rm "$c_stock/lib/input.final" "$c_rust/lib/input.final"
cleanup_run_stock output-delete
cleanup_run_rust output-delete
compare output-delete
for directory in "$c_stock" "$c_rust"; do
  printf 'changed\n' >"$directory/lib/input.seed"
done
cleanup_run_stock change
cleanup_run_rust change
compare change
for directory in "$c_stock" "$c_rust"; do
  printf 'OMIT\n' >"$directory/lib/input.seed"
done
cleanup_run_stock omit
cleanup_run_rust omit
compare omit
cleanup_run_stock omit-no-op
cleanup_run_rust omit-no-op
compare omit-no-op
check_absent "$c_stock"
check_absent "$c_rust"
for directory in "$c_stock" "$c_rust"; do
  printf 'restored\n' >"$directory/lib/input.seed"
done
cleanup_run_stock restore
cleanup_run_rust restore
compare restore
for failure_marker in FAIL CLEANUP_ERROR; do
  # Failure must retain the native graph and every previously committed byte.
  cp "$c_rust/.dart_tool/build_runner_accelerator/graph-v3.bin" "$cleanup_dir/graph.before"
  rm -rf "$cleanup_dir/lib.before"
  cp -R "$c_rust/lib" "$cleanup_dir/lib.before"
  native_cache="$c_rust/.dart_tool/build_runner_accelerator/cache"
  rm -rf "$cleanup_dir/cache.before"
  if [[ -d "$native_cache" ]]; then cp -R "$native_cache" "$cleanup_dir/cache.before"; fi
  for directory in "$c_stock" "$c_rust"; do
    printf '%s\n' "$failure_marker" >"$directory/lib/input.seed"
  done
  if cleanup_run_stock "$failure_marker-failure"; then fail 'stock failure succeeded'; fi
  if cleanup_run_rust "$failure_marker-failure"; then fail 'native failure succeeded'; fi
  cmp "$cleanup_dir/graph.before" "$c_rust/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'graph published on failure'
  cp "$c_rust/lib/input.seed" "$cleanup_dir/lib.before/input.seed"
  diff -ru "$cleanup_dir/lib.before" "$c_rust/lib" || fail 'outputs published on failure'
  if [[ -d "$cleanup_dir/cache.before" ]]; then
    diff -ru "$cleanup_dir/cache.before" "$native_cache" || fail 'cache published on failure'
  fi
  for directory in "$c_stock" "$c_rust"; do
    printf 'recovered\n' >"$directory/lib/input.seed"
  done
  cleanup_run_stock "$failure_marker-recovery"
  cleanup_run_rust "$failure_marker-recovery"
  compare recovery
done
for directory in "$c_stock" "$c_rust"; do
  mv "$directory/lib/input.seed" "$directory/lib/renamed.seed"
done
cleanup_run_stock rename
cleanup_run_rust rename
compare rename
check_absent "$c_stock"
check_absent "$c_rust"
for directory in "$c_stock" "$c_rust"; do
  rm "$directory/lib/renamed.seed"
done
cleanup_run_stock delete
cleanup_run_rust delete
compare delete
printf 'optional-cleanup: PASS\n'
}

run_group_cleanup() {
  if [[ -n "${CONFIG:-}" ]]; then
    run_cleanup_config "$CONFIG"
  else
    local config
    for config in build.no_demand.yaml build.secondary.yaml build.cache.yaml build.yaml; do
      run_cleanup_config "$config"
    done
  fi
}

run_group_builder_watch() {
  watch_active=1
  local stock_dir="$fixture_root/builder-watch-stock"
  local rust_dir="$fixture_root/builder-watch-rust"
  mkdir -p "$temporary_dir/logs/builder-watch"
  paired_watch_bind 'optional-builder-watch' "$workspace_root" "$stock_dir" "$rust_dir" \
    "$temporary_dir/logs/builder-watch/stock-watch.log" \
    "$temporary_dir/logs/builder-watch/rust-watch.log"
  prepare_optional_builder_package "$stock_dir" build.yaml
  prepare_optional_builder_package "$rust_dir" build.yaml
  paired_watch_start
wait_for_path "$stock_dir/lib/input.optional.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.final.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.primary.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.glob.txt" "$stock_pid"
wait_for_path "$rust_dir/lib/input.optional.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.final.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.primary.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.glob.txt" "$rust_pid"
assert_same_file "$stock_dir/lib/input.optional.txt" "$rust_dir/lib/input.optional.txt"
assert_same_file "$stock_dir/lib/input.final.txt" "$rust_dir/lib/input.final.txt"
assert_same_file "$stock_dir/lib/input.primary.txt" "$rust_dir/lib/input.primary.txt"
assert_same_file "$stock_dir/lib/input.glob.txt" "$rust_dir/lib/input.glob.txt"

# Initial outputs can exist just before the Rust native watcher is armed.
# Wait for its readiness marker so the first atomic write cannot be missed.
wait_for_text "$rust_log" "Watching $rust_dir (native filesystem events)" "$rust_pid"

paired_watch_atomic_write 'changed optional\n' "$stock_dir/lib/input.txt" "$rust_dir/lib/input.txt"
wait_for_text "$stock_dir/lib/input.optional.txt" 'changed optional' "$stock_pid"
wait_for_text "$rust_dir/lib/input.optional.txt" 'changed optional' "$rust_pid"
wait_for_text "$stock_dir/lib/input.final.txt" 'changed optional' "$stock_pid"
wait_for_text "$rust_dir/lib/input.final.txt" 'changed optional' "$rust_pid"
wait_for_text "$stock_dir/lib/input.primary.txt" 'changed optional' "$stock_pid"
wait_for_text "$rust_dir/lib/input.primary.txt" 'changed optional' "$rust_pid"
wait_for_text "$stock_dir/lib/input.glob.txt" 'changed optional' "$stock_pid"
wait_for_text "$rust_dir/lib/input.glob.txt" 'changed optional' "$rust_pid"
assert_same_file "$stock_dir/lib/input.optional.txt" "$rust_dir/lib/input.optional.txt"
assert_same_file "$stock_dir/lib/input.final.txt" "$rust_dir/lib/input.final.txt"
assert_same_file "$stock_dir/lib/input.primary.txt" "$rust_dir/lib/input.primary.txt"
assert_same_file "$stock_dir/lib/input.glob.txt" "$rust_dir/lib/input.glob.txt"

rm -f -- \
  "$stock_dir/lib/input.optional.txt" "$stock_dir/lib/input.final.txt" \
  "$stock_dir/lib/input.primary.txt" "$stock_dir/lib/input.glob.txt" \
  "$rust_dir/lib/input.optional.txt" "$rust_dir/lib/input.final.txt" \
  "$rust_dir/lib/input.primary.txt" "$rust_dir/lib/input.glob.txt"
wait_for_path "$stock_dir/lib/input.optional.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.final.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.primary.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/input.glob.txt" "$stock_pid"
wait_for_path "$rust_dir/lib/input.optional.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.final.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.primary.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/input.glob.txt" "$rust_pid"
assert_same_file "$stock_dir/lib/input.optional.txt" "$rust_dir/lib/input.optional.txt"
assert_same_file "$stock_dir/lib/input.final.txt" "$rust_dir/lib/input.final.txt"
assert_same_file "$stock_dir/lib/input.primary.txt" "$rust_dir/lib/input.primary.txt"
assert_same_file "$stock_dir/lib/input.glob.txt" "$rust_dir/lib/input.glob.txt"

mv "$stock_dir/lib/input.txt" "$stock_dir/lib/renamed.txt"
mv "$rust_dir/lib/input.txt" "$rust_dir/lib/renamed.txt"
wait_for_path "$stock_dir/lib/renamed.optional.txt" "$stock_pid"
wait_for_path "$stock_dir/lib/renamed.primary.txt" "$stock_pid"
wait_for_path "$rust_dir/lib/renamed.optional.txt" "$rust_pid"
wait_for_path "$rust_dir/lib/renamed.primary.txt" "$rust_pid"
wait_for_absent "$stock_dir/lib/input.optional.txt" "$stock_pid"
wait_for_absent "$stock_dir/lib/input.final.txt" "$stock_pid"
wait_for_absent "$stock_dir/lib/input.primary.txt" "$stock_pid"
wait_for_absent "$stock_dir/lib/input.glob.txt" "$stock_pid"
wait_for_absent "$rust_dir/lib/input.optional.txt" "$rust_pid"
wait_for_absent "$rust_dir/lib/input.final.txt" "$rust_pid"
wait_for_absent "$rust_dir/lib/input.primary.txt" "$rust_pid"
wait_for_absent "$rust_dir/lib/input.glob.txt" "$rust_pid"
assert_same_file "$stock_dir/lib/renamed.optional.txt" "$rust_dir/lib/renamed.optional.txt"
assert_same_file "$stock_dir/lib/renamed.primary.txt" "$rust_dir/lib/renamed.primary.txt"

rust_rebuilds=$(grep -Fc 'Change detected; rebuilding' "$rust_log" || true)
(( rust_rebuilds >= 3 )) || fail "Rust watch emitted only $rust_rebuilds rebuild events"

printf 'optional-builder-watch: demand=yes output-delete=yes rename=yes\n'
  paired_watch_stop
}

run_group_cleanup_watch() {
  watch_active=1
  local stock_dir="$fixture_root/cleanup-watch-stock"
  local rust_dir="$fixture_root/cleanup-watch-rust"
  mkdir -p "$temporary_dir/logs/cleanup-watch"
  paired_watch_bind 'optional-cleanup-watch' "$workspace_root" "$stock_dir" "$rust_dir" \
    "$temporary_dir/logs/cleanup-watch/stock-watch.log" \
    "$temporary_dir/logs/cleanup-watch/rust-watch.log"
  prepare_optional_cleanup_package "$stock_dir"
  prepare_optional_cleanup_package "$rust_dir"
  paired_watch_start_stock --delete-conflicting-outputs
  # Start sequentially to avoid competing stock/native compiler work.
  paired_watch_wait_stock_ready 'Built with build_runner'
  paired_watch_start_rust --jobs 1
wait_for_native_successes() {
  local expected=$1 count
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    count=$(grep -Fc 'Build completed (Rust frontend)' "$rust_log" || true)
    ((count >= expected)) && return 0
    kill -0 "$rust_pid" 2>/dev/null || fail 'native watch exited'
    sleep 0.25
  done
  fail "timed out waiting for $expected successful native builds"
}

outputs=(input.stage input.ready input.final input.stage.receipt input.ready.receipt)
check_outputs() {
  local prefix=$1 text=$2
  local output
  for output in "${outputs[@]}"; do
    output=${output/input./$prefix.}
    wait_for_text "$stock_dir/lib/$output" "$text" "$stock_pid"
    wait_for_text "$rust_dir/lib/$output" "$text" "$rust_pid"
    assert_same_file "$stock_dir/lib/$output" "$rust_dir/lib/$output"
  done
}
check_outputs input initial
wait_for_text "$rust_log" "Watching $rust_dir (native filesystem events)" "$rust_pid"
paired_watch_atomic_write 'changed optional\n' "$stock_dir/lib/input.seed" "$rust_dir/lib/input.seed"
check_outputs input 'changed optional'
wait_for_native_successes 2
# An optional builder error leaves all native committed files and graph intact.
cp "$rust_dir/.dart_tool/build_runner_accelerator/graph-v3.bin" "$temporary_dir/graph.before"
cp -R "$rust_dir/lib" "$temporary_dir/lib.before"
for directory in "$stock_dir" "$rust_dir"; do
  printf 'FAIL\n' >"$temporary_dir/failing.seed"
  cp "$temporary_dir/failing.seed" "$directory/lib/input.seed"
done
wait_for_text "$stock_log" 'optional cleanup failure' "$stock_pid"
wait_for_text "$rust_log" 'optional cleanup failure' "$rust_pid"
cmp "$temporary_dir/graph.before" "$rust_dir/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'graph published on failure'
cp "$rust_dir/lib/input.seed" "$temporary_dir/lib.before/input.seed"
diff -ru "$temporary_dir/lib.before" "$rust_dir/lib" || fail 'output published on failure'
printf 'recovered\n' >"$stock_dir/lib/input.seed"
printf 'recovered\n' >"$rust_dir/lib/input.seed"
check_outputs input recovered
wait_for_native_successes 3
for directory in "$stock_dir" "$rust_dir"; do
  mv "$directory/lib/input.seed" "$directory/lib/renamed.seed"
done
check_outputs renamed recovered
for output in "${outputs[@]}"; do
  wait_for_absent "$stock_dir/lib/$output" "$stock_pid"
  wait_for_absent "$rust_dir/lib/$output" "$rust_pid"
done
rm "$stock_dir/lib/renamed.seed" "$rust_dir/lib/renamed.seed"
for output in "${outputs[@]}"; do
  output=${output/input./renamed.}
  wait_for_absent "$stock_dir/lib/$output" "$stock_pid"
  wait_for_absent "$rust_dir/lib/$output" "$rust_pid"
done
printf 'restored\n' >"$stock_dir/lib/input.seed"
printf 'restored\n' >"$rust_dir/lib/input.seed"
check_outputs input restored
printf 'optional-cleanup-watch: change=yes failure-recovery=yes rename=yes delete=yes restore=yes\n'
  paired_watch_stop
}

if [[ "${STOCK_ONLY:-0}" == 1 ]]; then
  case "${OPTIONAL_CASE_GROUP:-}" in
    ''|all|cleanup) ;;
    *) printf 'optional: STOCK_ONLY supports only the cleanup group, not: %s\n' "$OPTIONAL_CASE_GROUP" >&2; exit 2 ;;
  esac
  mkdir -p "$fixture_root" "$builder_log_dir"
  run_cleanup_stock_only
  exit 0
fi

worker_ensure_frontend || fail 'Rust frontend build failed'
mkdir -p "$fixture_root" "$builder_log_dir"
worker_attach "$workspace_root"


if group_selected builder; then
  group_progress builder
  run_group_builder
fi
if group_selected cleanup; then
  group_progress cleanup
  run_group_cleanup
fi
if group_selected builder-watch; then
  group_progress builder-watch
  run_group_builder_watch
fi
if group_selected cleanup-watch; then
  group_progress cleanup-watch
  run_group_cleanup_watch
fi
if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
  : >"$VERIFY_GROUP_PROGRESS_FILE"
fi
printf 'optional: PASS\n'
