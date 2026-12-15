#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { paired_watch_fail "$@"; }

paired_watch_init 'trigger-builder-watch' trigger_builder_app
stock_log="$temporary_dir/stock.log"
rust_log="$temporary_dir/rust.log"

prepare_package() {
  local directory=$1
  mkdir -p "$directory/lib"
  cp "$fixture_dir/pubspec.yaml" "$directory/pubspec.yaml"
  cp "$fixture_dir/build.yaml" "$directory/build.yaml"
  cp "$fixture_dir/lib"/* "$directory/lib/"
  verification_run_pub_get "$directory" "pub-get/$(basename "$directory")" \
    "$dart_bin" "$pub_cache" || \
    fail "pub get failed for $directory"
}

prepare_package "$stock_dir"
prepare_package "$rust_dir"

BUILD_RUNNER_ACCELERATOR_METRICS=1 paired_watch_start

paired_watch_wait_outputs lib/generated_input.consumer.dart

# Initial outputs can appear before the Rust filesystem watcher is registered.
paired_watch_wait_native_ready

paired_watch_atomic_write "import 'package:trigger_builder_app/trigger_marker.dart';\nclass PlainInput {}\n" "$stock_dir/lib/plain_input.dart" "$rust_dir/lib/plain_input.dart"
wait_for_path "$stock_dir/lib/plain_input.triggered.dart" "$stock_pid"
wait_for_path "$rust_dir/lib/plain_input.triggered.dart" "$rust_pid"
assert_same_file \
  "$stock_dir/lib/plain_input.triggered.dart" \
  "$rust_dir/lib/plain_input.triggered.dart"

paired_watch_atomic_write 'class PlainInput {}\n' "$stock_dir/lib/plain_input.dart" "$rust_dir/lib/plain_input.dart"
wait_for_absent "$stock_dir/lib/plain_input.triggered.dart" "$stock_pid"
wait_for_absent "$rust_dir/lib/plain_input.triggered.dart" "$rust_pid"

paired_watch_atomic_write '// seed-watch-v2\nclass Seed {}\n' "$stock_dir/lib/seed.dart" "$rust_dir/lib/seed.dart"
wait_for_text "$stock_dir/lib/generated_input.consumer.dart" 'seed-watch-v2' "$stock_pid"
wait_for_text "$rust_dir/lib/generated_input.consumer.dart" 'seed-watch-v2' "$rust_pid"
assert_same_file \
  "$stock_dir/lib/generated_input.consumer.dart" \
  "$rust_dir/lib/generated_input.consumer.dart"

grep -Eq '"status":"not_triggered"|^trigger_filtered=[1-9]' "$rust_log" || \
  fail 'Rust watch did not record a trigger skip'
watch_smoke_assert_worker_retained '' "$rust_log"

printf 'trigger-builder-watch: trigger-transition=yes generated-chain=yes stock-match=yes worker-lifetime=yes\n'
