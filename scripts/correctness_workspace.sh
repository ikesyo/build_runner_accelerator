#!/usr/bin/env bash
set -euo pipefail
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)
source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
temporary_dir=$(mktemp -d)
workspace_root="$temporary_dir/workspace"
current_label=workspace
scheduler_results_dir=
opt_holder_pid=
watch_pid=
worker_prepared=0
declare -A ws_templates=()
cleanup() {
  local status=$?
  worker_stop_process_group "$watch_pid"
  if [[ -n "$opt_holder_pid" ]]; then
    kill "$opt_holder_pid" 2>/dev/null || true
    wait "$opt_holder_pid" 2>/dev/null || true
  fi
  if [[ -n "$scheduler_results_dir" ]]; then
    printf 'workspace-scheduler: results=%s status=%s\n' "$scheduler_results_dir" "$status" >&2
  fi
  VERIFY_KEEP_TEMP_ON_FAILURE=${VERIFY_KEEP_TEMP_ON_FAILURE:-1} \
    verification_cleanup_dirs "$status" "$temporary_dir"
}
trap cleanup EXIT
fail() { printf '%s: FAIL: %s\n' "$current_label" "$*" >&2; exit 1; }
pub_get_args=()
if [[ "${PUB_GET_OFFLINE:-0}" == 1 ]]; then pub_get_args+=(--offline); fi
worker_ensure_frontend
mkdir -p "$workspace_root/fixtures"
worker_attach "$workspace_root"
ensure_worker_prepared() {
  if (( worker_prepared == 0 )); then
    worker_prepare "${pub_get_args[@]}"
    worker_prepared=1
  fi
}
# One pub get per fixture, shared by every pristine copy a group needs: the
# copies sit at the same depth under the attached workspace root, so the
# resolved package config (relative member URIs, ../../.. accelerator path)
# stays valid.
ensure_ws_template() {
  local fixture=$1
  if [[ -z "${ws_templates[$fixture]:-}" ]]; then
    local template="$workspace_root/templates/$fixture"
    mkdir -p "$workspace_root/templates"
    cp -R "$repo_root/fixtures/$fixture" "$template"
    find "$template" -name .dart_tool -type d -prune -exec rm -rf {} +
    worker_pub_get "$template" "${pub_get_args[@]}"
    ws_templates[$fixture]=$template
  fi
}
copy_ws_template() {
  local fixture=$1 destination=$2
  ensure_ws_template "$fixture"
  rm -rf -- "$destination"
  cp -R "${ws_templates[$fixture]}" "$destination"
}

wait_for_watch_text() {
  local file=$1 expected=$2
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    [[ -f "$file" ]] && grep -Fq -- "$expected" "$file" && return 0
    kill -0 "$watch_pid" 2>/dev/null || break
    sleep 0.25
  done
  tail -n 80 "$log_path" >&2
  fail "watch did not write '$expected' to $file"
}

run_option_group() {
  current_label=workspace
  ensure_worker_prepared
  local opt_dir="$temporary_dir/option"
  local opt_stock="$workspace_root/fixtures/opt-stock"
  local opt_native="$workspace_root/fixtures/opt-native"
  mkdir -p "$opt_dir"
  cp -R "$repo_root/bin" "$workspace_root/bin"
  copy_ws_template workspace_option_app "$opt_stock"
  copy_ws_template workspace_option_app "$opt_native"
opt_run_stock() {
  verification_run_stock_build "$opt_stock" "workspace/stock/$1" "$opt_dir/stock-$1.log" "$dart_bin" "$pub_cache" build --workspace
}
opt_run_native() {
  local jobs=${2:-1}
  local mode=${3:---force-jit}
  VERIFY_COMMAND_LOG="$opt_dir/native-$1.log" VERIFY_WORKSPACE="$opt_native/a" \
    BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
    build --root "$opt_native/a" --dart "$dart_bin" --workspace "$mode" --jobs "$jobs"
}
opt_compare() {
  diff -r "$opt_stock/a/lib" "$opt_native/a/lib" || fail "member a outputs differ: $1"
  diff -r "$opt_stock/b/lib" "$opt_native/b/lib" || fail "member b outputs differ: $1"
}
opt_run_stock initial
opt_run_native initial
opt_compare initial
# Allow newly published files to settle before the member learns stamps.
sleep 3
opt_run_stock noop
verification_run_command_in_dir "$opt_native/a" "workspace/launcher/noop" "$opt_dir/launcher-noop.log" 300 \
  env PUB_CACHE="$pub_cache" BUILD_RUNNER_ACCELERATOR_BIN="$BUILD_RUNNER_ACCELERATOR_BIN" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 "$dart_bin" --suppress-analytics \
  run build_runner_accelerator build --workspace --dart "$dart_bin" --force-jit --jobs 1
cp "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/learned.graph"
VERIFY_COMMAND_LOG="$opt_dir/native-root.log" VERIFY_WORKSPACE="$opt_native" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  build --root "$opt_native" --dart "$dart_bin" --workspace --force-jit --jobs 1
opt_compare noop
grep -Fq 'No work to do (Rust frontend)' "$opt_dir/launcher-noop.log" || fail 'member no-op ran work'
grep -Fq 'No work to do (Rust frontend)' "$opt_dir/native-root.log" || fail 'root no-op ran work'
cmp "$opt_dir/learned.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'no-op changed graph'
cp "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/locked.graph"
for scope in member coordination; do
  if [[ "$scope" == member ]]; then
    lock="$opt_native/a/.dart_tool/build_runner_accelerator/.workspace.lock"
    kind=exclusive
  else
    lock="$opt_native/.dart_tool/build_runner_accelerator/.workspace-coordination.lock"
    kind=shared
  fi
  ready="$opt_dir/$scope.ready"
  release="$opt_dir/$scope.release"
  python3 - "$lock" "$kind" "$ready" "$release" <<'PY' &
import fcntl
from pathlib import Path
import sys
import time
with open(sys.argv[1], 'a+') as lock:
    fcntl.flock(lock, fcntl.LOCK_SH if sys.argv[2] == 'shared' else fcntl.LOCK_EX)
    Path(sys.argv[3]).touch()
    while not Path(sys.argv[4]).exists():
        time.sleep(0.05)
PY
  opt_holder_pid=$!
  for ((attempt=0; attempt<100; attempt++)); do
    [[ -e "$ready" ]] && break
    kill -0 "$opt_holder_pid" 2>/dev/null || fail "$scope lock holder exited"
    sleep 0.1
  done
  [[ -e "$ready" ]] || fail "$scope lock holder did not start"
  if opt_run_native "locked-$scope"; then fail "$scope lock conflict was accepted"; fi
  if [[ "$scope" == member ]]; then
    grep -Fq 'native workspace writer lock is already held for ' "$opt_dir/native-locked-member.log" || fail 'wrong member-lock rejection'
  else
    grep -Fq 'workspace build conflicts with a running prewarm' "$opt_dir/native-locked-coordination.log" || fail 'wrong coordination-lock rejection'
  fi
  cmp "$opt_dir/locked.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail "$scope lock conflict changed graph"
  touch "$release"
  wait "$opt_holder_pid"
  opt_holder_pid=
done
printf 'changed a\n' > "$opt_stock/a/lib/input.txt"
printf 'changed a\n' > "$opt_native/a/lib/input.txt"
printf 'changed second\n' > "$opt_stock/a/lib/second.txt"
printf 'changed second\n' > "$opt_native/a/lib/second.txt"
printf 'changed b\n' > "$opt_stock/b/lib/input.txt"
printf 'changed b\n' > "$opt_native/b/lib/input.txt"
opt_run_stock edit
BUILD_RUNNER_ACCELERATOR_METRICS=1 opt_run_native edit 2 --force-aot
grep -Eq 'workers_active=2[[:space:]]+worker_starts_total=' "$opt_dir/native-edit.log" || fail 'AOT edit did not run with two active workers'
opt_compare edit
rm "$opt_stock/b/lib/input.txt" "$opt_native/b/lib/input.txt"
opt_run_stock delete
opt_run_native delete
opt_compare delete
mv "$opt_stock/a/lib/input.txt" "$opt_stock/a/lib/renamed.txt"
mv "$opt_native/a/lib/input.txt" "$opt_native/a/lib/renamed.txt"
opt_run_stock rename
opt_run_native rename
opt_compare rename
cp "$opt_native/a/lib/renamed.gen" "$opt_dir/before.gen"
cp "$opt_native/a/lib/second.gen" "$opt_dir/before-second.gen"
cp "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/before.graph"
printf 'FAIL\n' > "$opt_native/a/lib/renamed.txt"
printf 'changed during failure\n' > "$opt_native/a/lib/second.txt"
printf 'new output\n' > "$opt_native/b/lib/new.txt"
if opt_run_native failure 2; then fail 'expected builder failure'; fi
cmp "$opt_dir/before.gen" "$opt_native/a/lib/renamed.gen" || fail 'failure changed output'
cmp "$opt_dir/before-second.gen" "$opt_native/a/lib/second.gen" || fail 'failure published another action output'
cmp "$opt_dir/before.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'failure changed graph'
[[ ! -e "$opt_native/b/lib/new.gen" ]] || fail 'failure published another member output'
printf 'recovered\n' > "$opt_stock/a/lib/renamed.txt"
printf 'recovered\n' > "$opt_native/a/lib/renamed.txt"
printf 'changed during failure\n' > "$opt_stock/a/lib/second.txt"
printf 'new output\n' > "$opt_stock/b/lib/new.txt"
opt_run_stock recovery
opt_run_native recovery
opt_compare recovery
if VERIFY_COMMAND_LOG="$opt_dir/single.log" VERIFY_WORKSPACE="$opt_native/a" worker_run_frontend build --root "$opt_native/a" --dart "$dart_bin" --force-jit --jobs 1; then
  fail 'individual build reused workspace outputs'
fi
if VERIFY_COMMAND_LOG="$opt_dir/prewarm.log" VERIFY_WORKSPACE="$opt_native/a" worker_run_frontend prewarm --root "$opt_native/a" --dart "$dart_bin"; then
  fail 'prewarm reused workspace state'
fi
cmp "$opt_dir/before.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" >/dev/null && fail 'recovery did not update graph'
cp "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/recovered.graph"
manifest="$opt_native/.dart_tool/build_runner_accelerator/builder-manifest.json"
cp "$manifest" "$opt_dir/manifest.json"
python3 - "$manifest" <<'PY'
import json
from pathlib import Path
import sys
path = Path(sys.argv[1])
data = json.loads(path.read_text())
next(builder for builder in data['builders'] if builder['package'] == 'ws_a')['is_root'] = False
path.write_text(json.dumps(data))
PY
if opt_run_native bad-scope; then fail 'inconsistent manifest output scope was accepted'; fi
grep -Fq 'manifest output-package markers disagree with the locked build scope' "$opt_dir/native-bad-scope.log" || fail 'wrong output-scope rejection'
cmp "$opt_dir/recovered.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'invalid manifest changed graph'
cp "$opt_dir/manifest.json" "$manifest"
python3 - "$manifest" <<'PY'
import json
from pathlib import Path
import sys
path = Path(sys.argv[1])
data = json.loads(path.read_text())
builder = next(item for item in data['builders'] if item['package'] == 'ws_a')
builder.update(package='build', target='build:build', is_root=False)
path.write_text(json.dumps(data))
PY
if opt_run_native bad-destination; then fail 'source builder in non-output package was accepted'; fi
grep -Fq 'source builders cannot write into non-output packages' "$opt_dir/native-bad-destination.log" || fail 'wrong non-output-package rejection'
cmp "$opt_dir/recovered.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'invalid destination changed graph'
cp "$opt_dir/manifest.json" "$manifest"
cp "$opt_native/gen/build.yaml" "$opt_dir/generator.yaml"
printf '    is_optional: true\n' >> "$opt_native/gen/build.yaml"
if opt_run_native unsupported; then fail 'optional workspace builder was accepted'; fi
grep -Fq -- '--workspace currently supports non-optional builders without shared parts' "$opt_dir/native-unsupported.log" || fail 'wrong optional-builder rejection'
cmp "$opt_dir/recovered.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'unsupported builder changed graph'
cp "$opt_dir/generator.yaml" "$opt_native/gen/build.yaml"
# Declared triggers without run_only_if_triggered run unconditionally, as in
# stock.
for fixture in "$opt_stock" "$opt_native"; do
  cat >> "$fixture/gen/build.yaml" <<'YAML'

triggers:
  ws_gen:copy:
    - annotation Deprecated
YAML
  printf 'disabled triggers\n' >> "$fixture/a/lib/input.txt"
done
opt_run_stock disabled-triggers
opt_run_native disabled-triggers
opt_compare disabled-triggers
python3 - "$opt_native/.dart_tool/build_runner_accelerator/builder-manifest.json" <<'PY'
import json
from pathlib import Path
import sys
data = json.loads(Path(sys.argv[1]).read_text())
triggers = [
    trigger
    for builder in data['builders']
    for trigger in builder.get('triggers', [])
]
assert {'kind': 'annotation', 'value': 'Deprecated'} in triggers, triggers
PY
# Opt into trigger-only execution via root global_options plus aggregated
# triggers (gen/build.yaml declares annotation Deprecated; root adds import).
for fixture in "$opt_stock" "$opt_native"; do
  cat > "$fixture/build.yaml" <<'YAML'
global_options:
  ws_gen:copy:
    options:
      run_only_if_triggered: true

triggers:
  ws_gen:copy:
    - import ws_a/marker.dart
YAML
done
opt_run_stock trigger-not-fired
BUILD_RUNNER_ACCELERATOR_METRICS=1 opt_run_native trigger-not-fired 2
opt_compare trigger-not-fired
[[ ! -e "$opt_native/a/lib/input.gen" && ! -e "$opt_native/a/lib/renamed.gen" && ! -e "$opt_native/a/lib/second.gen" && ! -e "$opt_native/b/lib/new.gen" ]] || fail 'untriggered workspace build left stale outputs'
grep -Eq '^trigger_filtered=4$' "$opt_dir/native-trigger-not-fired.log" || fail 'untriggered workspace build did not pre-skip untriggered actions'
python3 - "$opt_native/.dart_tool/build_runner_accelerator/builder-manifest.json" <<'PY'
import json
from pathlib import Path
import sys
data = json.loads(Path(sys.argv[1]).read_text())
triggers = [
    trigger
    for builder in data['builders']
    for trigger in builder.get('triggers', [])
]
assert {'kind': 'annotation', 'value': 'Deprecated'} in triggers, triggers
assert {'kind': 'import', 'value': 'ws_a/marker.dart'} in triggers, triggers
PY
for fixture in "$opt_stock" "$opt_native"; do
  printf "import 'package:ws_a/marker.dart';\nclass ImportTriggered {}\n" > "$fixture/a/lib/input.txt"
  printf "@Deprecated('workspace trigger')\nclass AnnotationTriggered {}\n" > "$fixture/b/lib/new.txt"
done
opt_run_stock trigger-fired
opt_run_native trigger-fired 2
opt_compare trigger-fired
[[ -f "$opt_native/a/lib/input.gen" && -f "$opt_native/b/lib/new.gen" ]] || fail 'triggered workspace inputs did not produce outputs'
[[ ! -e "$opt_native/a/lib/renamed.gen" && ! -e "$opt_native/a/lib/second.gen" ]] || fail 'untriggered workspace inputs unexpectedly produced outputs'
cp "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/recovered.graph"
rm "$opt_stock/build.yaml" "$opt_native/build.yaml"
python3 - "$opt_native/pubspec.yaml" <<'PY'
from pathlib import Path
import sys
path = Path(sys.argv[1])
path.write_text(path.read_text().replace('workspace: [a, b, gen]', 'workspace: [a, gen]'))
PY
worker_pub_get "$opt_native" "${pub_get_args[@]}"
if opt_run_native topology; then fail 'workspace topology change was accepted'; fi
grep -Fq 'workspace package topology changed or state marker is invalid' "$opt_dir/native-topology.log" || fail 'wrong topology rejection'
cmp "$opt_dir/recovered.graph" "$opt_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'topology failure changed graph'
standalone="$workspace_root/fixtures/opt-standalone"
mkdir -p "$standalone/lib"
cp "$repo_root/fixtures/workspace_option_app/gen/lib/builder.dart" "$standalone/lib/builder.dart"
printf 'standalone input\n' > "$standalone/lib/input.txt"
cat > "$standalone/pubspec.yaml" <<'YAML'
name: ws_gen
publish_to: none
environment:
  sdk: ">=3.11.0 <4.0.0"
dependencies:
  build: any
dev_dependencies:
  build_runner_accelerator:
    path: ../..
YAML
cp "$repo_root/fixtures/workspace_option_app/gen/build.yaml" "$standalone/build.yaml"
worker_pub_get "$standalone" "${pub_get_args[@]}"
VERIFY_COMMAND_LOG="$opt_dir/standalone.log" VERIFY_WORKSPACE="$standalone" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  build --root "$standalone" --dart "$dart_bin" --force-jit --jobs 1
cp "$standalone/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/standalone.graph"
VERIFY_COMMAND_LOG="$opt_dir/standalone-workspace.log" VERIFY_WORKSPACE="$standalone" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  build --root "$standalone" --dart "$dart_bin" --workspace --force-jit --jobs 1
cmp "$opt_dir/standalone.graph" "$standalone/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'workspace flag outside Pub workspace changed graph'
[[ ! -e "$standalone/.dart_tool/build_runner_accelerator/workspace-mode" ]] || fail 'standalone workspace flag created workspace marker'
previous="$workspace_root/fixtures/opt-previous"
copy_ws_template workspace_option_app "$previous"
VERIFY_COMMAND_LOG="$opt_dir/previous-single.log" VERIFY_WORKSPACE="$previous" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  build --root "$previous" --dart "$dart_bin" --force-jit --jobs 1
cp "$previous/.dart_tool/build_runner_accelerator/graph-v3.bin" "$opt_dir/previous.graph"
if VERIFY_COMMAND_LOG="$opt_dir/previous-workspace.log" VERIFY_WORKSPACE="$previous" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  build --root "$previous" --dart "$dart_bin" --workspace --force-jit --jobs 1; then
  fail 'workspace build reused individual root state'
fi
cmp "$opt_dir/previous.graph" "$previous/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'scope rejection changed individual graph'
[[ ! -e "$previous/.dart_tool/build_runner_accelerator/workspace-mode" ]] || fail 'scope rejection created workspace marker'

member_stock="$workspace_root/fixtures/opt-member-stock"
member_native="$workspace_root/fixtures/opt-member-native"
for fixture in "$member_stock" "$member_native"; do
  copy_ws_template workspace_option_app "$fixture"
  [[ ! -e "$fixture/a/.dart_tool/package_config.json" ]] || fail 'Pub created a member-local package config'
done
verification_run_stock_build "$member_stock/a" "workspace/stock/member-only" "$opt_dir/stock-member-only.log" "$dart_bin" "$pub_cache" build --force-jit
verification_run_command_in_dir "$member_native/a" "workspace/launcher/member-only" "$opt_dir/native-member-only.log" 300 \
  env PUB_CACHE="$pub_cache" BUILD_RUNNER_ACCELERATOR_BIN="$BUILD_RUNNER_ACCELERATOR_BIN" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 "$dart_bin" --suppress-analytics \
  run build_runner_accelerator build --dart "$dart_bin" --force-jit --jobs 1
[[ -f "$member_stock/a/lib/input.gen" ]] || fail 'stock member build did not generate output'
diff -r "$member_stock/a/lib" "$member_native/a/lib" || fail 'individual member output differs'
diff -r "$repo_root/fixtures/workspace_option_app/b/lib" "$member_native/b/lib" || fail 'individual build changed sibling output'
[[ ! -e "$member_native/a/.dart_tool/package_config.json" ]] || fail 'individual build wrote a member-local package config'
[[ -f "$member_native/a/.dart_tool/build_runner_accelerator/graph-v3.bin" ]] || fail 'individual build did not write its member graph'
[[ ! -e "$member_native/.dart_tool/build_runner_accelerator/graph-v3.bin" ]] || fail 'individual build wrote a workspace graph'

# Make the builder an ordinary path dependency so Pub can redirect it.
python3 - "$member_native" <<'PY'
from pathlib import Path
import sys

root = Path(sys.argv[1])
pubspec = root / 'pubspec.yaml'
pubspec.write_text(pubspec.read_text().replace('workspace: [a, b, gen]', 'workspace: [a, b]'))
generator = root / 'gen' / 'pubspec.yaml'
generator.write_text(generator.read_text().replace('resolution: workspace\n', ''))
config = root / 'gen' / 'build.yaml'
config.write_text(config.read_text() + '    defaults:\n      options:\n        prefix: copied\n')
builder = root / 'gen' / 'lib' / 'builder.dart'
builder.write_text(builder.read_text().replace(
    '=> CopyBuilder();', "=> CopyBuilder(options.config['prefix'] as String);"
).replace(
    'class CopyBuilder implements Builder {',
    'class CopyBuilder implements Builder {\n  CopyBuilder(this.prefix);\n  final String prefix;',
).replace('copied: $value', '$prefix: $value'))
PY
# Keep the new dependency outside every directory watched at startup.
replacement="$temporary_dir/replacement"
mkdir -p "$replacement/lib"
cp "$member_native/gen/pubspec.yaml" "$replacement/"
cp "$member_native/gen/lib/builder.dart" "$replacement/lib/"
sed 's/prefix: copied/prefix: replacement/' "$member_native/gen/build.yaml" >"$replacement/build.yaml"
worker_pub_get "$member_native" "${pub_get_args[@]}"
shared_config="$member_native/.dart_tool/package_config.json"
cp "$shared_config" "$opt_dir/before-watch-config.json"

log_path="$opt_dir/member-watch.log"
VERIFY_WORKSPACE="$member_native/a" worker_start_frontend_process_group "$log_path" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 -- \
  watch --root "$member_native/a" --dart "$dart_bin" --force-jit --jobs 1
watch_pid=$worker_last_pid

wait_for_watch_text "$log_path" '(native filesystem events)'
grep -Fq 'copied: ' "$member_native/a/lib/input.gen" || fail 'initial watch used the wrong builder'
cat >"$member_native/pubspec_overrides.yaml" <<'YAML'
dependency_overrides:
  ws_gen:
    path: ../../../replacement
YAML
worker_pub_get "$member_native" "${pub_get_args[@]}"
if cmp -s "$opt_dir/before-watch-config.json" "$shared_config"; then
  fail 'Pub did not update the shared package config'
fi
wait_for_watch_text "$member_native/a/lib/input.gen" 'replacement: '
sed 's/prefix: replacement/prefix: updated/' "$replacement/build.yaml" >"$opt_dir/updated-build.yaml"
mv "$opt_dir/updated-build.yaml" "$replacement/build.yaml"
wait_for_watch_text "$member_native/a/lib/input.gen" 'updated: '
wait_for_watch_text "$member_native/a/lib/second.gen" 'updated: '
diff -r "$repo_root/fixtures/workspace_option_app/b/lib" "$member_native/b/lib" || fail 'member watch changed sibling output'
worker_stop_process_group "$watch_pid"
watch_pid=
printf 'workspace: PASS stock/native=yes member-only=yes member-watch=yes aot=yes jobs=2 noop=yes edit=yes delete=yes rename=yes failure-recovery=yes triggers=yes state-transition=yes topology-rejection=yes\n'
}

run_json_group() {
  current_label=workspace-json
  ensure_worker_prepared
  local json_dir="$temporary_dir/json"
  local json_stock="$workspace_root/fixtures/json-stock"
  local json_native="$workspace_root/fixtures/json-native"
  mkdir -p "$json_dir"
  copy_ws_template workspace_json_app "$json_stock"
  copy_ws_template workspace_json_app "$json_native"
json_run_stock() {
  verification_run_stock_build "$json_stock" "workspace-json/stock/$1" "$json_dir/stock-$1.log" "$dart_bin" "$pub_cache" build --workspace
}
json_run_native() {
  VERIFY_COMMAND_LOG="$json_dir/native-$1.log" VERIFY_WORKSPACE="$json_native/a" \
    BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
    build --root "$json_native/a" --dart "$dart_bin" --workspace --force-jit --jobs 2
}
json_compare() {
  diff -r "$json_stock/a/lib" "$json_native/a/lib" || fail "member a differs: $1"
  diff -r "$json_stock/b/lib" "$json_native/b/lib" || fail "member b differs: $1"
}
for step in clean noop edit delete rename failure recovery; do
  case "$step" in
    edit)
      for base in "$json_stock" "$json_native"; do
        sed -i 's/final int value;/final double value;/' "$base/a/lib/model.dart"
      done ;;
    delete)
      rm "$json_stock/b/lib/model.dart" "$json_native/b/lib/model.dart" ;;
    rename)
      for base in "$json_stock" "$json_native"; do
        mv "$base/a/lib/model.dart" "$base/a/lib/renamed.dart"
        sed -i 's/model.g.dart/renamed.g.dart/' "$base/a/lib/renamed.dart"
      done ;;
    failure)
      cp "$json_native/a/lib/renamed.g.dart" "$json_dir/before.g.dart"
      cp "$json_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$json_dir/before.graph"
      cp "$json_native/a/lib/renamed.dart" "$json_dir/good.dart"
      printf '\nthis is invalid dart\n' >> "$json_native/a/lib/renamed.dart"
      if json_run_native failure; then fail 'invalid input succeeded'; fi
      cmp "$json_dir/before.g.dart" "$json_native/a/lib/renamed.g.dart" || fail 'failure changed output'
      cmp "$json_dir/before.graph" "$json_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'failure changed graph'
      continue ;;
    recovery)
      cp "$json_dir/good.dart" "$json_native/a/lib/renamed.dart" ;;
  esac
  json_run_stock "$step"
  json_run_native "$step"
  json_compare "$step"
  if [[ "$step" == noop ]]; then
    grep -Fq 'No work to do (Rust frontend)' "$json_dir/native-noop.log" || fail 'no-op performed work'
  fi
done
printf 'workspace-json: PASS stock/native=yes clean=yes noop=yes edit=yes delete=yes rename=yes failure-recovery=yes\n'
}

run_scheduler_group() {
  current_label=workspace-scheduler
  ensure_worker_prepared
  local sched_dir=${SCHEDULER_RESULTS_DIR:-$(mktemp -d)}
  local sched_stock="$workspace_root/fixtures/sched-stock"
  local sched_native="$workspace_root/fixtures/sched-native"
  mkdir -p "$sched_dir"
  scheduler_results_dir=$sched_dir
  copy_ws_template workspace_scheduler_app "$sched_stock"
  copy_ws_template workspace_scheduler_app "$sched_native"
  # Use exactly the same solved dependency versions for both implementations.
  cmp "$sched_stock/pubspec.lock" "$sched_native/pubspec.lock" || fail 'dependency solutions differ'
  "$dart_bin" --version > "$sched_dir/toolchain.txt" 2>&1
  RUSTUP_HOME="$worker_rustup_home" CARGO_HOME="$worker_cargo_home" "$(resolve_toolchain_cargo)" --version >> "$sched_dir/toolchain.txt"
sched_run_stock() {
  verification_run_stock_build "$sched_stock" "workspace-scheduler/stock/$1" "$sched_dir/stock-$1.log" "$dart_bin" "$pub_cache" build --workspace
}
sched_run_native() {
  local label=$1 jobs=$2 rendezvous=${3:-0} dag=${4:-0}
  local history="$sched_dir/history-$label"
  mkdir -p "$history"
  VERIFY_COMMAND_LOG="$sched_dir/native-$label.log" VERIFY_WORKSPACE="$sched_native" \
    SCHEDULER_HISTORY="$history" SCHEDULER_RENDEZVOUS="$rendezvous" \
    SCHEDULER_INPUT_RENDEZVOUS="$(( rendezvous == 1 && jobs == 3 ))" \
    BUILD_RUNNER_ACCELERATOR_EXPERIMENTAL_WORKSPACE_NORMAL_DAG="$dag" \
    BUILD_RUNNER_ACCELERATOR_METRICS=1 BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
    build --root "$sched_native" --dart "$dart_bin" --workspace --force-jit --jobs "$jobs"
}
sched_check_history() {
  python3 "$script_dir/check_workspace_scheduler_history.py" "$sched_dir/history-$1" "$2" "${3:-0}" "${4:-0}" "${5:-0}" "${6:-0}" | tee -a "$sched_dir/intervals.txt"
}
sched_compare() {
  local package
  for package in a b c helper; do
    diff -r "$sched_stock/$package/lib" "$sched_native/$package/lib" || fail "source bytes differ: $1/$package"
  done
  local reference="$sched_stock/.dart_tool/build/generated" actual="$sched_native/.dart_tool/build_runner_accelerator/cache"
  mkdir -p "$sched_dir/stock-cache" "$sched_dir/native-cache"
  # Compare only the fixture's declared cache assets (stock keeps unrelated
  # bootstrap/compiler state outside this inventory).
  python3 - "$reference" "$actual" <<'PY'
from pathlib import Path
import sys
left, right = map(Path, sys.argv[1:])
def assets(root):
    return {str(p.relative_to(root)): p.read_bytes() for p in root.rglob('*.made.dart')}
a, b = assets(left), assets(right)
assert a == b, (sorted(a), sorted(b))
PY
}
sched_run_stock clean
sched_clean_native_state() {
  rm -rf "$sched_native/.dart_tool/build_runner_accelerator/cache"
  rm -f "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$sched_native/.dart_tool/build_runner_accelerator/workspace-mode"
  find "$sched_native" -name '*.summary' -delete
}
for jobs in 1 2 3; do
  # Fresh native state and outputs for each bounded-concurrency observation.
  sched_clean_native_state
  if [[ "$jobs" == 1 ]]; then
    SCHEDULER_PHASE_VISIBILITY_PROBE='schedule_c|lib/input.seed' sched_run_native "clean-$jobs" "$jobs" "$(( jobs > 1 ))"
  else
    sched_run_native "clean-$jobs" "$jobs" "$(( jobs > 1 ))"
  fi
  sched_compare "clean-$jobs"
  sched_check_history "clean-$jobs" "$jobs" "$(( jobs > 1 ))" "$(( jobs == 3 ))"
  if [[ "$jobs" == 1 ]]; then
    python3 - "$sched_dir/history-clean-1/schedule_c-seed-input.seed-end.json" <<'PY'
import json
from pathlib import Path
import sys
record = json.loads(Path(sys.argv[1]).read_text())
assert record.get('later_phase_summary_readable') is False, record
PY
  fi
done
sched_clean_native_state
SCHEDULER_DELAYS='{"schedule_a":200,"schedule_b":2000,"schedule_c":1800}' sched_run_native ready-release 2
sched_compare ready-release
sched_check_history ready-release 2 1 0 1
for base in "$sched_stock" "$sched_native"; do printf 'b late\n' > "$base/b/lib/late.seed"; done
sched_run_stock dag-clean
sched_clean_native_state
SCHEDULER_PHASE_VISIBILITY_PROBE='schedule_b|lib/late.seed' \
  SCHEDULER_DELAYS='{"schedule_a|seed":50,"schedule_a|summary":50,"schedule_b|seed|lib/input.seed":5000,"schedule_b|seed|lib/late.seed":50,"schedule_b|summary":50,"schedule_c|seed":50,"schedule_c|summary":50}' \
  sched_run_native dag-clean 2 1 1
sched_compare dag-clean
sched_check_history dag-clean 2 1 0 0 1
rm -f "$sched_stock/b/lib/late.seed" "$sched_native/b/lib/late.seed"
sched_run_stock dag-clean-restore
sched_clean_native_state
BUILD_RUNNER_ACCELERATOR_BYTE_STORE=0 sched_run_native no-shared-store 2 1
sched_compare no-shared-store
sched_check_history no-shared-store 2 1
# Learn settled evidence before comparing the manifest refresh and no-op.
sleep 3
sched_run_native learn-stamps 2
[[ -z "$(find "$sched_dir/history-learn-stamps" -type f -print -quit)" ]] || fail 'learning stamps ran actions'
# Old on-disk manifests must regenerate scheduling metadata without requiring
# an unrelated configuration edit, rerunning actions, or changing the graph.
cp "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$sched_dir/metadata.graph"
manifest="$sched_native/.dart_tool/build_runner_accelerator/builder-manifest.json"
python3 - "$manifest" <<'PY'
import json
from pathlib import Path
import sys
path = Path(sys.argv[1])
data = json.loads(path.read_text())
for builder in data['builders']:
    builder.pop('target_dependencies', None)
    builder.pop('package_dependencies', None)
path.write_text(json.dumps(data))
PY
sched_run_native manifest-upgrade 2
cmp "$sched_dir/metadata.graph" "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'metadata refresh changed graph'
python3 - "$manifest" <<'PY'
import json
import sys
data = json.load(open(sys.argv[1]))
assert all('target_dependencies' in builder and 'package_dependencies' in builder for builder in data['builders'])
PY
# Distinct package options are checked independently of the stock comparison.
grep -Fq 'a input:a-seed:true' "$sched_native/a/lib/input.summary" || fail 'a options/isRoot differ'
grep -Fq 'b input:b-seed:true' "$sched_native/b/lib/input.summary" || fail 'b options/isRoot differ'
grep -Fq 'a input:a-seed:true' "$sched_native/c/lib/input.summary" || fail 'dependency cache output was not visible'
for step in noop edit broad delete rename failure recovery helper target; do
  case "$step" in
    noop) cp "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$sched_dir/noop.graph" ;;
    edit) for base in "$sched_stock" "$sched_native"; do printf 'a edited\n' > "$base/a/lib/input.seed"; done ;;
    broad) for base in "$sched_stock" "$sched_native"; do
      printf 'a broad\n' > "$base/a/lib/input.seed"
      printf 'a second broad\n' > "$base/a/lib/second.seed"
      printf 'b broad\n' > "$base/b/lib/input.seed"
    done ;;
    delete) rm "$sched_stock/a/lib/second.seed" "$sched_native/a/lib/second.seed" ;;
    rename) for base in "$sched_stock" "$sched_native"; do mv "$base/b/lib/input.seed" "$base/b/lib/renamed.seed"; done ;;
    failure)
      cp "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$sched_dir/before.graph"
      cp -R "$sched_native/a/lib" "$sched_dir/before-a"
      cp -R "$sched_native/b/lib" "$sched_dir/before-b"
      cp -R "$sched_native/c/lib" "$sched_dir/before-c"
      cp -R "$sched_native/.dart_tool/build_runner_accelerator/cache" "$sched_dir/before-cache"
      for base in "$sched_stock" "$sched_native"; do
        printf 'a staged success\n' > "$base/a/lib/input.seed"
        printf 'FAIL\n' > "$base/b/lib/renamed.seed"
      done
      if sched_run_stock failure; then fail 'stock accepted failure'; fi
      if sched_run_native failure 2; then fail 'native accepted failure'; fi
      cmp "$sched_dir/before.graph" "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'failure changed graph'
      for package in a b c; do
        diff -r --exclude='*.seed' "$sched_dir/before-$package" "$sched_native/$package/lib" || fail 'failure changed source outputs'
      done
      diff -r "$sched_dir/before-cache" "$sched_native/.dart_tool/build_runner_accelerator/cache" || fail 'failure changed cache outputs'
      continue ;;
    recovery) for base in "$sched_stock" "$sched_native"; do printf 'b recovered\n' > "$base/b/lib/renamed.seed"; done ;;
    helper) for base in "$sched_stock" "$sched_native"; do printf 'helper input\n' > "$base/helper/lib/input.seed"; done ;;
    target) for base in "$sched_stock" "$sched_native"; do printf 'extra input\n' > "$base/a/lib/extra.seed"; done ;;
  esac
  sched_run_stock "$step"
  sched_run_native "$step" 2
  sched_compare "$step"
  sched_check_history "$step" 2
  if [[ "$step" == noop ]]; then
    cmp "$sched_dir/noop.graph" "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'no-op changed graph'
    [[ -z "$(find "$sched_dir/history-noop" -type f -print -quit)" ]] || fail 'no-op ran actions'
  fi
done
grep -Fq 'helper input:helper-seed:false' "$sched_native/.dart_tool/build_runner_accelerator/cache/schedule_helper/lib/input.made.dart" || fail 'non-output package options/isRoot differ'
grep -Fq 'extra input:extra-seed:true' "$sched_native/a/lib/extra.summary" || fail 'target-specific options differ'
# A worker exiting during concurrent execution must join its successful peer and
# preserve the same publication boundary as an ordinary builder exception.
cp "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$sched_dir/crash.graph"
cp -R "$sched_native/.dart_tool/build_runner_accelerator/cache" "$sched_dir/crash-cache"
for package in a b c; do cp -R "$sched_native/$package/lib" "$sched_dir/crash-$package"; done
printf 'crash peer success\n' > "$sched_native/a/lib/input.seed"
printf 'crash request\n' > "$sched_native/b/lib/renamed.seed"
if SCHEDULER_CRASH=schedule_b sched_run_native worker-exit 2; then fail 'worker exit succeeded'; fi
cmp "$sched_dir/crash.graph" "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'worker exit changed graph'
diff -r "$sched_dir/crash-cache" "$sched_native/.dart_tool/build_runner_accelerator/cache" || fail 'worker exit changed cache'
for package in a b c; do
  diff -r --exclude='*.seed' "$sched_dir/crash-$package" "$sched_native/$package/lib" || fail 'worker exit changed outputs'
done
for package in a b; do cp "$sched_stock/$package/lib/"*.seed "$sched_native/$package/lib/"; done
sched_run_native worker-recovery 2
sched_compare worker-recovery
# Under the workspace normal-phase DAG, independent later-phase work that
# completes before another package fails must still roll back cleanly.
cp "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" "$sched_dir/dag-rollback.graph"
cp -R "$sched_native/.dart_tool/build_runner_accelerator/cache" "$sched_dir/dag-rollback-cache"
for package in a b c; do cp -R "$sched_native/$package/lib" "$sched_dir/dag-rollback-$package"; done
printf 'dag staged success\n' > "$sched_native/a/lib/input.seed"
printf 'FAIL\n' > "$sched_native/b/lib/renamed.seed"
if SCHEDULER_DELAYS='{"schedule_a|seed":50,"schedule_a|summary":50,"schedule_b|seed":4000,"schedule_c|seed":50,"schedule_c|summary":50}' \
  sched_run_native dag-rollback 2 0 1; then
  fail 'dag failure succeeded'
fi
cmp "$sched_dir/dag-rollback.graph" "$sched_native/.dart_tool/build_runner_accelerator/graph-v3.bin" || fail 'dag failure changed graph'
diff -r "$sched_dir/dag-rollback-cache" "$sched_native/.dart_tool/build_runner_accelerator/cache" || fail 'dag failure changed cache'
for package in a b c; do
  diff -r --exclude='*.seed' "$sched_dir/dag-rollback-$package" "$sched_native/$package/lib" || fail 'dag failure changed outputs'
done
sched_check_history dag-rollback 2 0 0 0 2
for package in a b; do cp "$sched_stock/$package/lib/"*.seed "$sched_native/$package/lib/"; done
sched_run_native dag-recovery 2 0 1
sched_compare dag-recovery
}

run_scheduler_reuse_group() {
  current_label=scheduler-reuse
  local reuse_dir=${SCHEDULER_REUSE_RESULTS_DIR:-$(mktemp -d)}
  local reuse_stock="$workspace_root/fixtures/reuse-stock"
  local reuse_native="$workspace_root/fixtures/reuse-native"
  mkdir -p "$reuse_dir"
  local variant root
  for variant in stock native; do
    root="$workspace_root/fixtures/reuse-$variant"
    copy_ws_template workspace_scheduler_app "$root"
    rm "$root/b/lib/input.seed" "$root/c/lib/input.seed"
    local input
    for input in input second extra; do printf 'EMPTY\n' > "$root/a/lib/$input.seed"; done
  done
for step in clean noop marker; do
  if [[ "$step" == marker ]]; then
    for root in "$reuse_stock" "$reuse_native"; do printf "const marker = 'edited';\n" > "$root/a/lib/marker.dart"; done
  fi
  verification_run_stock_build "$reuse_stock" "scheduler-reuse/stock/$step" "$reuse_dir/stock-$step.log" "$dart_bin" "$pub_cache" build --workspace
  history="$reuse_dir/history-$step"
  mkdir -p "$history"
  VERIFY_COMMAND_LOG="$reuse_dir/native-$step.log" VERIFY_WORKSPACE="$reuse_native" \
    SCHEDULER_HISTORY="$history" SCHEDULER_DELAYS='{"schedule_a":0}' \
    BUILD_RUNNER_ACCELERATOR_METRICS=1 BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
    build --root "$reuse_native" --dart "$dart_bin" --workspace --force-jit --jobs 1
  diff -r "$reuse_stock/a/lib" "$reuse_native/a/lib" || fail 'source bytes differ'
  python3 - "$reuse_stock" "$reuse_native" "$history" "$step" "$reuse_dir/native-$step.log" <<'PY'
from pathlib import Path
import json, re, sys
stock, native, history = map(Path, sys.argv[1:4])
step, log = sys.argv[4:]
def cache(root, suffix):
    base=root/suffix
    return {str(p.relative_to(base)):p.read_bytes() for p in base.rglob('*.made.dart')}
assert cache(stock,'.dart_tool/build/generated') == cache(native,'.dart_tool/build_runner_accelerator/cache') == {}
starts=[json.loads(p.read_text()) for p in history.glob('*-start.json')]
assert len(starts) == (0 if step=='noop' else 3), starts
if step!='noop':
    assert {row['input'] for row in starts} == {'lib/input.seed','lib/second.seed','lib/extra.seed'}, starts
    metrics=Path(log).read_text()
    assert re.search(r'worker_initializes_total=1\b',metrics), metrics
    assert re.search(r'resolver_resets_total=0\b',metrics), metrics
PY
done
printf 'scheduler-reuse: PASS stock/native=yes resolver-dependencies=yes options=yes resets=0\n'
}

run_config_group() {
  current_label=config
  ensure_worker_prepared
  local cfg_dir="$temporary_dir/config"
  local cfg_stock="$workspace_root/fixtures/config-stock"
  local cfg_native="$workspace_root/fixtures/config-native"
  mkdir -p "$cfg_dir"
  copy_ws_template workspace_config_app "$cfg_stock"
  copy_ws_template workspace_config_app "$cfg_native"
cfg_run_stock() {
  local step=$1 rel=$2
  shift 2
  verification_run_stock_build "$cfg_stock/$rel" "workspace-config/stock/$step" \
    "$cfg_dir/stock-$step.log" "$dart_bin" "$pub_cache" build --workspace "$@"
}
cfg_run_native() {
  local step=$1 rel=$2
  shift 2
  VERIFY_COMMAND_LOG="$cfg_dir/native-$step.log" VERIFY_WORKSPACE="$cfg_native/$rel" \
    BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
    build --root "$cfg_native/$rel" --dart "$dart_bin" --workspace --force-jit --jobs 1 "$@"
}
cfg_compare() {
  local dir
  for dir in lib producer/lib consumer/lib; do
    diff -r "$cfg_stock/$dir" "$cfg_native/$dir" || fail "outputs differ in $dir: $1"
  done
}
cfg_step() {
  local step=$1 rel=$2
  shift 2
  cfg_run_stock "$step" "$rel" "$@"
  cfg_run_native "$step" "$rel" "$@"
  cfg_compare "$step"
}
cfg_expect() {
  # root/producer/consumer label contents; '-' means the output is absent.
  local root_label=$1 producer_label=$2 consumer_label=$3 variant base
  for variant in stock native; do
    base="$workspace_root/fixtures/config-$variant"
    if [[ "$root_label" == - ]]; then
      [[ ! -e "$base/lib/root.label.txt" ]] || fail "$variant root label should be absent"
    else
      [[ $(cat "$base/lib/root.label.txt") == "$root_label" ]] || fail "$variant root label"
    fi
    [[ $(cat "$base/producer/lib/a.label.txt") == "$producer_label" ]] || fail "$variant producer label"
    if [[ "$consumer_label" == - ]]; then
      [[ ! -e "$base/consumer/lib/b.label.txt" ]] || fail "$variant consumer label should be absent"
    else
      [[ $(cat "$base/consumer/lib/b.label.txt") == "$consumer_label" ]] || fail "$variant consumer label"
    fi
  done
}
# Root global_options beat member target options in both implementations.
cfg_step default .
cfg_expect - root-global root-global
# The named config is the root package's build.alt.yaml; its target applies
# to the root package and its global_options to every member.
cfg_step config-alt . --config alt
cfg_expect root-alt-global root-alt-global root-alt-global
cfg_step config-alt-noop . --config alt
grep -Fq 'No work to do (Rust frontend)' "$cfg_dir/native-config-alt-noop.log" || fail 'config no-op ran work'
# Editing the selected root config invalidates; editing a member
# build.alt.yaml does not, because stock ignores it in workspace builds.
for variant in stock native; do
  sed -i 's/root-alt-global/root-alt-global2/' "$workspace_root/fixtures/config-$variant/build.alt.yaml"
done
cfg_step config-alt-edit . --config alt
cfg_expect root-alt-global2 root-alt-global2 root-alt-global2
for variant in stock native; do
  sed -i 's/from-consumer-alt/from-consumer-alt2/' "$workspace_root/fixtures/config-$variant/consumer/build.alt.yaml"
done
cfg_step member-alt-edit . --config alt
grep -Fq 'No work to do (Rust frontend)' "$cfg_dir/native-member-alt-edit.log" || fail 'member alt edit ran work'
# Invoking from a member still selects the root named config, and a
# root-relative define in the same invocation normalizes to that member.
cfg_step config-alt-from-producer producer --config alt
cfg_expect root-alt-global2 root-alt-global2 root-alt-global2
cfg_step config-and-colon-producer producer --config alt --define :label=label=combined
cfg_expect combined combined combined
cfg_step back-to-default .
cfg_expect - root-global root-global
# Qualified defines apply in every member; root-relative defines normalize
# against the invoking package.
cfg_step define-qualified . --define ws_cfg_producer:label=label=v1
cfg_expect - v1 v1
cfg_step define-colon-producer producer --define :label=label=colon
cfg_expect - colon colon
cfg_step define-colon-consumer consumer --define :label=label=colon
cfg_expect - root-global root-global
cfg_step define-duplicate-alias consumer --define :label=label=x --define ws_cfg_root:label=label=y
cfg_expect - root-global root-global
cfg_step define-and-config . --config alt --define ws_cfg_producer:label=label=v3
cfg_expect v3 v3 v3
# A root-level <package>.build.yaml override replaces that member's config
# and still applies under a named config.
for variant in stock native; do
  cat > "$workspace_root/fixtures/config-$variant/ws_cfg_consumer.build.yaml" <<'YAML'
targets:
  $default:
    builders:
      ws_cfg_producer:label:
        enabled: false
YAML
done
cfg_step override-and-config . --config alt
cfg_expect root-alt-global2 root-alt-global2 -
rm "$cfg_stock/ws_cfg_consumer.build.yaml" "$cfg_native/ws_cfg_consumer.build.yaml"
cfg_step override-removed . --config alt
cfg_expect root-alt-global2 root-alt-global2 root-alt-global2
# Missing named config fails in both, without publishing.
if cfg_run_stock config-missing . --config missing; then fail 'stock accepted missing config'; fi
if cfg_run_native config-missing . --config missing; then fail 'native accepted missing config'; fi
cfg_compare config-missing
# On a fresh workspace the same failure writes no workspace-mode marker,
# and background prewarm reports it synchronously instead of in its log.
cfg_fresh="$workspace_root/fixtures/config-fresh"
copy_ws_template workspace_config_app "$cfg_fresh"
if VERIFY_COMMAND_LOG="$cfg_dir/native-config-missing-fresh.log" VERIFY_WORKSPACE="$cfg_fresh" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  build --root "$cfg_fresh" --dart "$dart_bin" --workspace --force-jit --config missing; then
  fail 'native accepted missing config on fresh workspace'
fi
[[ ! -e "$cfg_fresh/.dart_tool/build_runner_accelerator/workspace-mode" ]] || fail 'missing config wrote workspace-mode marker'
if VERIFY_COMMAND_LOG="$cfg_dir/native-prewarm-missing.log" VERIFY_WORKSPACE="$cfg_fresh/producer" \
  worker_run_frontend \
  prewarm --background --root "$cfg_fresh/producer" --dart "$dart_bin" --workspace --config missing; then
  fail 'background prewarm accepted missing config'
fi
grep -Fq 'configuration file not found: build.missing.yaml' "$cfg_dir/native-prewarm-missing.log" || fail 'background prewarm missing-config message'
# Prewarm accepts the same combinations and the following build reuses them.
VERIFY_COMMAND_LOG="$cfg_dir/native-prewarm-config.log" VERIFY_WORKSPACE="$cfg_native" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  prewarm --root "$cfg_native" --dart "$dart_bin" --workspace --force-jit --config alt
cfg_run_native prewarm-config-build . --config alt
cfg_compare prewarm-config-build
VERIFY_COMMAND_LOG="$cfg_dir/native-prewarm-define.log" VERIFY_WORKSPACE="$cfg_native/producer" \
  BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 worker_run_frontend \
  prewarm --root "$cfg_native/producer" --dart "$dart_bin" --workspace --force-jit \
  --define :label=label=prewarmed
cfg_step prewarm-define-build producer --define :label=label=prewarmed
cfg_expect - prewarmed prewarmed
# Detached prewarm from a member forwards the invoking package; the build
# after it reuses the prewarmed manifest instead of regenerating it.
VERIFY_COMMAND_LOG="$cfg_dir/native-prewarm-background.log" VERIFY_WORKSPACE="$cfg_native/producer" \
  worker_run_frontend \
  prewarm --background --root "$cfg_native/producer" --dart "$dart_bin" --workspace \
  --define :label=label=background
cfg_generated="$cfg_native/.dart_tool/build_runner_accelerator"
cfg_deadline=$((SECONDS + 300))
until [[ -f "$cfg_generated/prewarm.log" ]] &&
    grep -Fq 'AOT prewarm ready:' "$cfg_generated/prewarm.log" &&
    [[ ! -f "$cfg_generated/.aot-background.lock" ]]; do
  (( SECONDS < cfg_deadline )) || fail 'background prewarm did not finish'
  sleep 0.5
done
grep -Fq '"label":"background"' "$cfg_generated/builder-manifest.json" || fail 'background prewarm manifest lost the invoking package'
cp "$cfg_generated/builder-manifest.json" "$cfg_dir/prewarmed-manifest.json"
cfg_step prewarm-background-build producer --define :label=label=background
cfg_expect - background background
cmp "$cfg_dir/prewarmed-manifest.json" "$cfg_generated/builder-manifest.json" || fail 'build regenerated the prewarmed manifest'
# Through the Dart launcher, a member invocation finds the root named
# config even when no member build.alt.yaml exists.
rm "$cfg_native/producer/build.alt.yaml" "$cfg_native/consumer/build.alt.yaml"
[[ -d "$workspace_root/bin" ]] || cp -R "$repo_root/bin" "$workspace_root/bin"
verification_run_command_in_dir "$cfg_native/producer" workspace-config/launcher \
  "$cfg_dir/launcher-config.log" 300 \
  env PUB_CACHE="$pub_cache" BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 \
  "$dart_bin" --suppress-analytics run build_runner_accelerator \
  build --workspace --force-jit --jobs 1 --config alt
[[ $(cat "$cfg_native/producer/lib/a.label.txt") == root-alt-global2 ]] || fail 'launcher member config label'
# Filters and output policies stay rejected with --workspace.
local rejected
for rejected in "--only-check" "--keep-modified-outputs" "--build-filter lib/root.label.txt"; do
  # shellcheck disable=SC2086
  if cfg_run_native "reject-$rejected" . $rejected; then fail "accepted $rejected"; fi
  grep -Fq -- '--workspace currently supports build, watch and prewarm without filters or output policies' \
    "$cfg_dir/native-reject-$rejected.log" || fail "wrong rejection for $rejected"
done
printf 'config: PASS named-config=yes define=yes invoking-package=yes prewarm=yes\n'
}

run_watch_group() {
  current_label=watch
  ensure_worker_prepared
  local app="$workspace_root/fixtures/watch" log_path="$temporary_dir/watch.log"
  local producer="$app/producer/lib/a.label.txt" consumer="$app/consumer/lib/b.label.txt"
  local graph="$app/.dart_tool/build_runner_accelerator/graph-v3.bin"
  copy_ws_template workspace_config_app "$app"
  local note="$app/producer/lib/note.label.txt"
  echo 'original' >"$note"
  worker_start_frontend_process_group "$log_path" BUILD_RUNNER_ACCELERATOR_WORKER_AOT=0 -- \
    watch --root "$app/producer" --dart "$dart_bin" --workspace --force-jit --jobs 1 \
    --config alt --define :label=track_source=true
  watch_pid=$worker_last_pid
  wait_for_watch_text "$log_path" '(native filesystem events)'
  wait_for_watch_text "$app/lib/root.label.txt" 'root-alt-global:'
  wait_for_watch_text "$producer" 'root-alt-global: class A'
  wait_for_watch_text "$consumer" 'class B {} / class A {} / original'

  # This tracked source shares the output suffix but has no producing action.
  echo 'revised' >"$note"
  wait_for_watch_text "$consumer" 'class B {} / class A {} / revised'

  echo 'class Edited {}' >"$app/producer/lib/a.dart"
  wait_for_watch_text "$producer" 'class Edited'
  wait_for_watch_text "$consumer" 'class B {} / class Edited {}'
  rm "$consumer"
  wait_for_watch_text "$consumer" 'class B {} / class Edited {}'
  wait_for_rebuild 3

  cp "$graph" "$temporary_dir/before-failure.graph"
  echo '// FAIL' >"$app/consumer/lib/b.dart"
  wait_for_watch_text "$log_path" 'watch build failed:'
  grep -Fq 'workspace fixture failure' "$log_path" || fail 'unexpected failure'
  grep -Fq 'class B {} / class Edited {}' "$consumer" || fail 'failure changed output'
  cmp "$graph" "$temporary_dir/before-failure.graph" || fail 'failure changed graph'
  echo 'class Recovered {}' >"$app/consumer/lib/b.dart"
  wait_for_watch_text "$consumer" 'class Recovered {} / class Edited {}'
  wait_for_rebuild 4

  cp "$graph" "$temporary_dir/before-shape.graph"
  cp -R "$app/consumer/lib" "$temporary_dir/before-shape"
  sed -i 's/enabled: true/enabled: false/' "$app/consumer/build.yaml"
  wait_for_watch_text "$log_path" 'builder applications or output topology; restart watch'
  # The frontend itself must exit nonzero; the wrapper shell around it can
  # linger in CI after the frontend has finished, so assert on the recorded
  # command end and then stop the process group.
  wait_for_watch_text "$log_path" 'verification: command-end label=rust-frontend status=1 '
  worker_stop_process_group "$watch_pid"
  watch_pid=
  diff -r "$temporary_dir/before-shape" "$app/consumer/lib" || fail 'shape change modified outputs'
  cmp "$graph" "$temporary_dir/before-shape.graph" || fail 'shape change modified graph'
}

known_groups=(option json scheduler scheduler-reuse config watch)
selection=${WORKSPACE_CASE_GROUP:-}
if [[ -z "$selection" || "$selection" == all ]]; then
  selection=$(IFS=','; printf '%s' "${known_groups[*]}")
fi
case "$selection" in
  ,*|*,|*,,*) printf 'workspace: empty WORKSPACE_CASE_GROUP entry in: %s\n' "$selection" >&2; exit 2 ;;
  *$'\n'*) printf 'workspace: WORKSPACE_CASE_GROUP must be a single line: %s\n' "$selection" >&2; exit 2 ;;
esac
IFS=',' read -r -a selected_groups <<< "$selection"
if (( ${#selected_groups[@]} == 0 )); then
  printf 'workspace: no groups selected\n' >&2; exit 2
fi
declare -A seen_groups=()
for group in "${selected_groups[@]}"; do
  known=0
  for candidate in "${known_groups[@]}"; do
    if [[ "$group" == "$candidate" ]]; then known=1; break; fi
  done
  if (( known == 0 )); then
    printf 'workspace: unknown WORKSPACE_CASE_GROUP entry: %s\n' "$group" >&2; exit 2
  fi
  if [[ -n "${seen_groups[$group]:-}" ]]; then
    printf 'workspace: duplicate WORKSPACE_CASE_GROUP entry: %s\n' "$group" >&2; exit 2
  fi
  seen_groups[$group]=1
done
if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
  : >"$VERIFY_GROUP_PROGRESS_FILE"
fi
group_progress() {
  local group=$1
  if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
    local progress_file=$VERIFY_GROUP_PROGRESS_FILE
    local pending="${progress_file}.tmp"
    printf '%s %s\n' "$(date +%s)" "$group" >"$pending"
    mv -- "$pending" "$progress_file"
  fi
}

overall_started=$(date +%s)
for group in "${selected_groups[@]}"; do
  group_started=$(date +%s)
  group_progress "$group"
  case "$group" in
    option) run_option_group ;;
    json) run_json_group ;;
    scheduler) run_scheduler_group ;;
    scheduler-reuse) run_scheduler_reuse_group ;;
    config) run_config_group ;;
    watch) run_watch_group ;;
  esac
  printf 'workspace: PASS group=%s elapsed=%ss\n' "$group" "$(( $(date +%s) - group_started ))"
done
if [[ -n "${VERIFY_GROUP_PROGRESS_FILE:-}" ]]; then
  : >"$VERIFY_GROUP_PROGRESS_FILE"
fi
printf 'workspace: PASS elapsed=%ss groups=%s\n' "$(( $(date +%s) - overall_started ))" "$selection"
