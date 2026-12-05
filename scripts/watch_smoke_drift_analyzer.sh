#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { verification_watch_fail "drift-analyzer-watch" "$watch_dir" "$log_path" "$watch_pid" "$@"; }

watch_smoke_init "drift-analyzer-watch" "drift_analyzer_app" "drift-analyzer"
cp "$fixture_dir/pubspec.yaml" "$fixture_dir/pubspec.lock" "$fixture_dir/build.yaml" "$watch_dir/"
cp -R "$fixture_dir/lib" "$watch_dir/"
watch_smoke_start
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
