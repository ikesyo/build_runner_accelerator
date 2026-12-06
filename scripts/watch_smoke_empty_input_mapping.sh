#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { VERIFY_SCRIPT_LABEL=empty-input-mapping-watch VERIFY_FAIL_LOG_DIR="$temporary_dir" verification_fail "$@"; }

paired_watch_init 'empty-input-mapping-watch' empty_input_mapping_app
lockfile_source="$repo_root/pubspec.lock"

write_package() {
  local directory=$1
  mkdir -p "$directory/lib" "$directory/assets"
  cp "$fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$lockfile_source" "$directory/pubspec.lock"
  cp "$fixture_dir/build.yaml" "$directory/build.yaml"
  cp -R "$fixture_dir/lib/." "$directory/lib/"
  cp -R "$fixture_dir/assets/." "$directory/assets/"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" "${pub_get_args[@]}" || fail "pub get failed for $directory"
}

wait_for_outputs() {
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    if [[ -f "$stock_dir/lib/input.dart.empty_mapping.out" && \
      -f "$rust_dir/lib/input.dart.empty_mapping.out" && \
      -f "$stock_dir/lib/input.dart.consumed.out" && \
      -f "$rust_dir/lib/input.dart.consumed.out" ]] && \
      grep -Fq "Watching $rust_dir (native filesystem events)" "$rust_log"; then
      return 0
    fi
    kill -0 "$stock_pid" 2>/dev/null || fail 'stock watch process exited during startup'
    kill -0 "$rust_pid" 2>/dev/null || fail 'Rust watch process exited during startup'
    sleep 0.25
  done
  fail 'watch startup timed out'
}

wait_for_changed_output() {
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    if grep -Fq 'content=changed by watch' "$stock_dir/lib/input.dart.empty_mapping.out" 2>/dev/null && \
      grep -Fq 'content=changed by watch' "$rust_dir/lib/input.dart.empty_mapping.out" 2>/dev/null && \
      grep -Fq 'content=changed by watch' "$stock_dir/lib/input.dart.consumed.out" 2>/dev/null && \
      grep -Fq 'content=changed by watch' "$rust_dir/lib/input.dart.consumed.out" 2>/dev/null; then
      return 0
    fi
    kill -0 "$stock_pid" 2>/dev/null || fail 'stock watch process exited during rebuild'
    kill -0 "$rust_pid" 2>/dev/null || fail 'Rust watch process exited during rebuild'
    sleep 0.25
  done
  fail 'watch rebuild timed out'
}

write_package "$stock_dir"
write_package "$rust_dir"

paired_watch_start

wait_for_outputs
assert_same_file "$stock_dir/lib/input.dart.empty_mapping.out" \
  "$rust_dir/lib/input.dart.empty_mapping.out"
assert_same_file "$stock_dir/lib/input.dart.consumed.out" \
  "$rust_dir/lib/input.dart.consumed.out"

printf 'changed by watch\n' >"$stock_dir/lib/input.dart"
printf 'changed by watch\n' >"$rust_dir/lib/input.dart"
wait_for_changed_output
assert_same_file "$stock_dir/lib/input.dart.empty_mapping.out" \
  "$rust_dir/lib/input.dart.empty_mapping.out"
assert_same_file "$stock_dir/lib/input.dart.consumed.out" \
  "$rust_dir/lib/input.dart.consumed.out"

# build_runner 2.16 reports the initial build as "Built with
# build_runner/aot" and announces subsequent builds with "Starting build".
# Keep the older event spellings for compatibility with earlier SDKs.
stock_events=$(grep -Ec 'Build completed|Succeeded after|Built with build_runner/aot in|Starting build #' "$stock_log" || true)
rust_events=$(grep -Fc 'Build completed (Rust frontend)' "$rust_log" || true)
((stock_events >= 2)) || fail "stock watch completed only $stock_events builds"
((rust_events >= 2)) || fail "Rust watch completed only $rust_events builds"

printf 'empty-input-mapping-watch: stock/native=yes source-output=yes generated-consumer=yes source-edit=yes\n'
