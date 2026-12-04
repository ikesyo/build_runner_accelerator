#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
fixture_dir="$repo_root/fixtures/current_json_app"
temporary_dir=$(mktemp -d)
workspace_root="$temporary_dir/workspace"
fixture_root="$workspace_root/fixtures"
stock_dir="$fixture_root/stock"
rust_dir="$fixture_root/rust"
stock_log="$temporary_dir/stock-watch.log"
rust_log="$temporary_dir/rust-watch.log"
stock_pid=
rust_pid=

cleanup() {
  local cleanup_status=$?
  worker_stop_process_group "$stock_pid"
  worker_stop_process_group "$rust_pid"
  verification_cleanup_dirs "$cleanup_status" "$temporary_dir"
}
trap cleanup EXIT INT TERM

fail() { verification_paired_watch_fail "current-json-watch" "$workspace_root" "$stock_log" "$stock_pid" "$rust_log" "$rust_pid" "$@"; }

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
worker_ensure_frontend || fail 'Rust frontend build failed'

prepare_package() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$fixture_dir/pubspec.lock" "$directory/pubspec.lock"
  cp "$fixture_dir/build.yaml" "$directory/build.yaml"
  cp "$fixture_dir/lib"/*.dart "$directory/lib/"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" --offline || \
    fail "pub get failed for $directory"
}

mkdir -p "$fixture_root"
worker_attach "$workspace_root"
prepare_package "$stock_dir"
prepare_package "$rust_dir"

worker_start_process_group_in_dir "$stock_dir" "$stock_log" \
  env PUB_CACHE="$pub_cache" \
  "$dart_bin" --suppress-analytics run build_runner watch
stock_pid=$worker_last_pid

worker_start_frontend_process_group "$rust_log" \
  BUILD_RUNNER_ACCELERATOR_BIN="$BUILD_RUNNER_ACCELERATOR_BIN" \
  PUB_CACHE="$pub_cache" -- \
  watch --root "$rust_dir" --dart "$dart_bin" --interval-ms 200
rust_pid=$worker_last_pid

assert_same_outputs() {
  local phase=$1
  local -a stock_outputs=()
  local -a rust_outputs=()
  mapfile -t stock_outputs < <(find "$stock_dir/lib" -maxdepth 1 -type f \
    -name '*.g.dart' -printf '%f\n' | sort)
  mapfile -t rust_outputs < <(find "$rust_dir/lib" -maxdepth 1 -type f \
    -name '*.g.dart' -printf '%f\n' | sort)
  [[ "${#stock_outputs[@]}" -eq "${#rust_outputs[@]}" ]] || \
    fail "$phase: generated output counts differ"
  for output in "${stock_outputs[@]}"; do
    [[ -f "$rust_dir/lib/$output" ]] || fail "$phase: missing Rust output $output"
    cmp "$stock_dir/lib/$output" "$rust_dir/lib/$output" || \
      fail "$phase: generated output differs: $output"
  done
}

atomic_write() {
  local path=$1
  local temporary_path="${path}.tmp"
  printf '%s\n' "${2:-changed}" >"$temporary_path"
  mv -- "$temporary_path" "$path"
}

wait_for_path "$stock_dir/lib/model_01.g.dart" "$stock_pid"
wait_for_path "$rust_dir/lib/model_01.g.dart" "$rust_pid"
assert_same_outputs initial

# Initial outputs can appear before the Rust filesystem watcher is registered.
wait_for_text "$rust_log" "Watching $rust_dir (native filesystem events)" "$rust_pid"

sed -i 's/displayName/title/g' \
  "$stock_dir/lib/model_01.dart" "$rust_dir/lib/model_01.dart"
wait_for_text "$stock_dir/lib/model_01.g.dart" title "$stock_pid"
wait_for_text "$rust_dir/lib/model_01.g.dart" title "$rust_pid"
assert_same_outputs input-change

rm -f -- "$stock_dir/lib/model_02.g.dart" "$rust_dir/lib/model_02.g.dart"
wait_for_path "$stock_dir/lib/model_02.g.dart" "$stock_pid"
wait_for_path "$rust_dir/lib/model_02.g.dart" "$rust_pid"
assert_same_outputs output-delete

mv "$stock_dir/lib/model_03.dart" "$stock_dir/lib/model_03_renamed.dart"
mv "$rust_dir/lib/model_03.dart" "$rust_dir/lib/model_03_renamed.dart"
sed -i "s/model_03.g.dart/model_03_renamed.g.dart/" \
  "$stock_dir/lib/model_03_renamed.dart" "$rust_dir/lib/model_03_renamed.dart"
wait_for_path "$stock_dir/lib/model_03_renamed.g.dart" "$stock_pid"
wait_for_path "$rust_dir/lib/model_03_renamed.g.dart" "$rust_pid"
sleep 1
assert_same_outputs rename
assert_no_file "$stock_dir/lib/model_03.g.dart"
assert_no_file "$rust_dir/lib/model_03.g.dart"

rust_rebuilds=$(grep -Fc 'Change detected; rebuilding' "$rust_log" || true)
(( rust_rebuilds >= 3 )) || \
  fail "Rust watch emitted only $rust_rebuilds rebuild events"

printf 'current-json-watch: input-change=yes output-delete=yes rename=yes stock-match=yes\n'
