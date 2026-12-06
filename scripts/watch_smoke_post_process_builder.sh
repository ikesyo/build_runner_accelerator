#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { paired_watch_fail "$@"; }

paired_watch_init 'post-process-builder-watch' post_process_builder_app

prepare_package() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$fixture_dir/pubspec.lock" "$directory/pubspec.lock"
  cp "$fixture_dir/build.yaml" "$directory/build.yaml"
  cp "$fixture_dir/lib/post_process_builder.dart" \
    "$directory/lib/post_process_builder.dart"
  cp "$fixture_dir/lib/input.txt" "$directory/lib/input.txt"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" "${pub_get_args[@]}" || \
    fail "pub get failed for $directory"
}

prepare_package "$stock_dir"
prepare_package "$rust_dir"

paired_watch_start

stock_post_output() {
  local directory=$1
  printf '%s\n' "$directory/lib/input.gen.txt.post.txt"
}

rust_post_output() {
  local directory=$1
  printf '%s\n' "$directory/lib/input.gen.txt.post.txt"
}

paired_watch_wait_outputs lib/input.gen.txt lib/input.gen.txt.post.txt

# Initial outputs can appear before the Rust filesystem watcher is registered.
paired_watch_wait_native_ready

paired_watch_atomic_write 'changed\n' "$stock_dir/lib/input.txt" "$rust_dir/lib/input.txt"
wait_for_text "$stock_dir/lib/input.gen.txt" 'changed generated' "$stock_pid"
wait_for_text "$rust_dir/lib/input.gen.txt" 'changed generated' "$rust_pid"
wait_for_text "$(stock_post_output "$stock_dir")" 'changed generated' "$stock_pid"
wait_for_text "$(rust_post_output "$rust_dir")" 'changed generated' "$rust_pid"
assert_same_file "$stock_dir/lib/input.gen.txt" "$rust_dir/lib/input.gen.txt"
assert_same_file "$(stock_post_output "$stock_dir")" "$(rust_post_output "$rust_dir")"

mv "$stock_dir/lib/input.txt" "$stock_dir/lib/renamed.txt"
mv "$rust_dir/lib/input.txt" "$rust_dir/lib/renamed.txt"
wait_for_path "$stock_dir/lib/renamed.gen.txt" "$stock_pid"
wait_for_path "$rust_dir/lib/renamed.gen.txt" "$rust_pid"
wait_for_path \
  "$stock_dir/lib/renamed.gen.txt.post.txt" \
  "$stock_pid"
wait_for_path \
  "$rust_dir/lib/renamed.gen.txt.post.txt" \
  "$rust_pid"
sleep 1
assert_same_file "$stock_dir/lib/renamed.gen.txt" "$rust_dir/lib/renamed.gen.txt"
assert_same_file \
  "$stock_dir/lib/renamed.gen.txt.post.txt" \
  "$rust_dir/lib/renamed.gen.txt.post.txt"
assert_no_file "$stock_dir/lib/input.gen.txt"
assert_no_file "$rust_dir/lib/input.gen.txt"
assert_no_file "$(stock_post_output "$stock_dir")"
assert_no_file "$(rust_post_output "$rust_dir")"

rust_rebuilds=$(grep -Fc 'Change detected; rebuilding' "$rust_log" || true)
(( rust_rebuilds >= 2 )) || fail "Rust watch emitted only $rust_rebuilds rebuild events"

printf 'post-process-builder-watch: input-change=yes rename=yes\n'
