#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

fail() { verification_watch_fail 'drift-not-shared-watch' "$watch_dir" "$log_path" "$watch_pid" "$@"; }

watch_smoke_init 'drift-not-shared-watch' drift_analyzer_app drift-not-shared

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

cp "$fixture_dir/pubspec.yaml" "$watch_dir/pubspec.yaml"
cp "$fixture_dir/pubspec.lock" "$watch_dir/pubspec.lock"
cp "$fixture_dir/build.not_shared.failure.yaml" "$watch_dir/build.yaml"
cp -R "$fixture_dir/lib" "$watch_dir/"
watch_smoke_start --jobs 1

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

cp "$fixture_dir/lib/schema.drift" "$watch_dir/lib/schema.drift"
sed -i "s/@DriftDatabase()/@DriftDatabase(include: {'schema.drift'})/" \
  "$watch_dir/lib/database.dart"
wait_for_success_count 7
[[ -f "$watch_dir/lib/schema.drift_analyzer_probe.txt" ]] || \
  fail 'recreated input did not restore source output'
[[ -f "$watch_dir/.dart_tool/build_runner_accelerator/cache/drift_analyzer_app/lib/schema.drift.drift_module.json" ]] || \
  fail 'recreated input did not restore cache output'

printf 'drift-not-shared-watch: output-delete=yes sql-change=yes failure-atomic=yes recovery=yes rename=yes input-delete=yes recreate=yes\n'
