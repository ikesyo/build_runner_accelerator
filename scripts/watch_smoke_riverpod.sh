#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { verification_watch_fail "riverpod-watch-smoke" "$watch_dir" "$log_path" "$watch_pid" "$@"; }

watch_smoke_init "riverpod-watch-smoke" "riverpod_app" "riverpod"
cp "$fixture_dir/pubspec.yaml" "$fixture_dir/pubspec.lock" "$fixture_dir/build.yaml" "$watch_dir/"
cp "$fixture_dir/lib/model.dart" "$fixture_dir/lib/secondary.dart" "$watch_dir/lib/"
watch_smoke_start
watch_smoke_wait_initial "lib/model.freezed.dart" "lib/model.g.dart"
cp "$watch_dir/lib/model.g.dart" "$results_dir/model.before.g.dart"

rm -f -- "$watch_dir/lib/model.g.dart"
wait_for_rebuild 1
sleep 1
(( $(grep -Fc 'Change detected; rebuilding' "$log_path" || true) == 1 )) || \
  fail 'generated output deletion caused multiple rebuild events'
[[ -f "$watch_dir/lib/model.g.dart" ]] || fail 'Riverpod generated output was not restored'
cmp "$results_dir/model.before.g.dart" "$watch_dir/lib/model.g.dart" || \
  fail 'restored Riverpod output differs from baseline'

sed -i 's/=> 42;/=> 43;/' "$watch_dir/lib/model.dart"
wait_for_rebuild 2
sleep 1
(( $(grep -Fc 'Change detected; rebuilding' "$log_path" || true) == 2 )) || \
  fail 'source edit caused multiple rebuild events'
cmp -s "$results_dir/model.before.g.dart" "$watch_dir/lib/model.g.dart" && \
  fail 'source edit did not change Riverpod output'

watch_smoke_assert_worker_retained
printf 'riverpod-watch-smoke: generated-output-delete=yes source-edit=yes event-count=2\n'
