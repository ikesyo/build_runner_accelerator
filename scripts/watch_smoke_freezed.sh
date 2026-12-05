#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { verification_watch_fail "freezed-watch-smoke" "$watch_dir" "$log_path" "$watch_pid" "$@"; }

watch_smoke_init "freezed-watch-smoke" "freezed_app" "freezed"
cp "$fixture_dir/pubspec.yaml" "$fixture_dir/pubspec.lock" "$fixture_dir/build.yaml" "$watch_dir/"
cp "$fixture_dir/lib/model.dart" "$fixture_dir/lib/serializable.dart" "$watch_dir/lib/"
watch_smoke_start
watch_smoke_wait_initial "lib/model.freezed.dart" "lib/serializable.g.dart"
cp "$watch_dir/lib/model.freezed.dart" "$results_dir/model.before.freezed.dart"

find "$watch_dir/lib" -maxdepth 1 -type f -name 'model.freezed.dart' -delete
wait_for_rebuild 1
sleep 1
rebuild_count=$(grep -Fc 'Change detected; rebuilding' "$log_path" || true)
((rebuild_count == 1)) || \
  fail "generated output deletion caused $rebuild_count rebuild events"
[[ -f "$watch_dir/lib/model.freezed.dart" ]] || \
  fail 'Freezed generated output was not restored'
cmp "$results_dir/model.before.freezed.dart" \
  "$watch_dir/lib/model.freezed.dart" || \
  fail 'restored Freezed output differs from baseline'

sed -i 's/displayName/displayNameChanged/g' "$watch_dir/lib/model.dart"
wait_for_rebuild 2
sleep 1
rebuild_count=$(grep -Fc 'Change detected; rebuilding' "$log_path" || true)
((rebuild_count == 2)) || fail "source edit caused $rebuild_count rebuild events"
if cmp -s "$results_dir/model.before.freezed.dart" \
  "$watch_dir/lib/model.freezed.dart"; then
  fail 'source edit did not change Freezed output'
fi

watch_smoke_assert_worker_retained 2
printf 'freezed-watch-smoke: generated-output-delete=yes source-edit=yes event-count=2\n'
