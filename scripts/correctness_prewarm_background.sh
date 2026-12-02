#!/usr/bin/env bash
set -euo pipefail

# Verify the public `prewarm --background` contract: detached background runs,
# idempotent second invocations, single-flight compile sharing with a concurrent
# build, stock output parity, and the Dart launcher path.

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
fixture_dir="$repo_root/fixtures/current_json_app"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
temporary_dir=$(mktemp -d)
# Keep the machine-wide accelerator cache hermetic: these scenarios assert
# on whether a workspace compiles or reuses its AOT worker.
export BUILD_RUNNER_ACCELERATOR_CACHE="$temporary_dir/shared-cache"
workspace_parent="$temporary_dir/workspaces"
workspace="$workspace_parent/b"

remove_tree() {
  local path=$1
  [[ -e "$path" || -L "$path" ]] || return 0
  if [[ -L "$path" ]]; then
    rm -f -- "$path"
    return 0
  fi
  find "$path" -depth -type f -delete
  find "$path" -depth -type l -delete
  find "$path" -depth -type d -empty -delete
}

cleanup() {
  remove_tree "$temporary_dir"
}
trap cleanup EXIT INT TERM

fail() {
  printf 'prewarm-background: FAIL: %s\n' "$*" >&2
  for log in "$temporary_dir"/*.log "$workspace/.dart_tool/build_runner_accelerator/prewarm.log"; do
    if [[ -f "$log" ]]; then
      printf '%s\n' "--- $log ---" >&2
      sed -n '1,260p' "$log" >&2
    fi
  done
  exit 1
}

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
worker_ensure_frontend || fail 'Rust frontend build failed'
fast_bin="$BUILD_RUNNER_ACCELERATOR_BIN"

mkdir -p "$workspace_parent"
worker_attach "$temporary_dir"
# worker_attach projects lib/tool only; the analysis sweep resolves its
# executable from the package's bin directory.
cp -R "$repo_root/bin" "$temporary_dir/bin"

setup_workspace() {
  local root=$1
  mkdir -p "$root/lib"
  cp "$fixture_dir/pubspec.yaml" "$root/pubspec.yaml"
  cp "$fixture_dir/pubspec.lock" "$root/pubspec.lock"
  cp "$fixture_dir/build.yaml" "$root/build.yaml"
  cp "$fixture_dir/lib"/*.dart "$root/lib/"
  (cd "$root" && PUB_CACHE="$pub_cache" "$dart_bin" \
    --suppress-analytics pub get --offline >/dev/null) || fail "pub get failed: $root"
}

run_runner() {
  local root=$1
  local log=$2
  shift 2
  VERIFY_COMMAND_LOG="$log" \
    BUILD_RUNNER_ACCELERATOR_WORKER_AOT=1 BUILD_RUNNER_ACCELERATOR_BIN="$fast_bin" \
    BUILD_RUNNER_ACCELERATOR_METRICS=1 \
    worker_run_frontend \
    "$@" --root "$root" --dart "$dart_bin"
}

aot_artifact() {
  local generated_dir="$1/.dart_tool/build_runner_accelerator"
  local aot_path="$generated_dir/aot-sdk/bin/dynamic_worker"
  if [[ ! -f "$aot_path" && -f "$aot_path.exe" ]]; then
    aot_path="$aot_path.exe"
  fi
  [[ -x "$aot_path" ]] && [[ -f "$aot_path.d" ]] && [[ -f "$aot_path.sdk" ]]
}

wait_for_background() {
  local root=$1
  local generated_dir="$root/.dart_tool/build_runner_accelerator"
  local waited=0
  # The ready line precedes the lock guard's drop. Wait for both so that
  # clearing caches or removing the temporary workspace cannot race the child.
  # The bound is generous because this script starts its first background
  # compile alongside every other lane in its CI job.
  until [[ -f "$generated_dir/prewarm.log" ]] &&
      grep -Fq 'AOT prewarm ready:' "$generated_dir/prewarm.log" &&
      [[ ! -f "$generated_dir/.aot-background.lock" ]]; do
    waited=$((waited + 1))
    (( waited < 480 )) || fail 'background prewarm did not finish in time'
    sleep 0.5
  done
}

setup_workspace "$workspace"

# --- --background detaches, idempotent, and logs to prewarm.log -----------
run_runner "$workspace" "$temporary_dir/bg1.log" prewarm --background ||
  fail 'background prewarm failed to start'
prewarm_log_file="$workspace/.dart_tool/build_runner_accelerator/prewarm.log"
lock_file="$workspace/.dart_tool/build_runner_accelerator/.aot-background.lock"
[[ -f "$lock_file" ]] || [[ -f "$prewarm_log_file" ]] ||
  fail 'background prewarm left no lock or log record'

# A second --background invocation while the first is running is a no-op.
run_runner "$workspace" "$temporary_dir/bg2.log" prewarm --background ||
  fail 'second background prewarm failed'
grep -Fq 'already running' "$temporary_dir/bg2.log" ||
  fail 'second background prewarm was not recognized as a no-op'

# Wait for the detached child to finish (bounded): the completion line is
# logged after the artifact is published, so poll on it (the artifact alone
# appears first and loses the race).
wait_for_background "$workspace"
aot_artifact "$workspace" ||
  fail 'background prewarm published no AOT artifact'

# --- Concurrent build shares the in-flight compile ------------------------
rm -rf -- "$workspace/.dart_tool/build_runner_accelerator/aot-sdk" \
  "$workspace/.dart_tool/build_runner_accelerator/.aot-background.lock"
# Keep manifest/worker sources but force a cold AOT compile: wipe the shared
# machine cache too so the build cannot restore from it.
remove_tree "$BUILD_RUNNER_ACCELERATOR_CACHE"
run_runner "$workspace" "$temporary_dir/bg3.log" prewarm --background ||
  fail 'background prewarm for concurrency test failed to start'
# The lock is taken before --background returns, so this build must either
# wait for the published artifact or reuse it — never a second compile.
run_runner "$workspace" "$temporary_dir/build-b.log" build ||
  fail 'build concurrent with background prewarm failed'
wait_for_background "$workspace"
[[ -f "$workspace/lib/model_01.g.dart" ]] || fail 'concurrent build produced no output'
# The detached child's output goes to prewarm.log, not the launcher log.
compiles=$(( $(grep -Fhc 'Rust worker AOT compile: elapsed_us=' "$prewarm_log_file" || true) +
             $(grep -Fhc 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/build-b.log" || true) ))
[[ "$compiles" == "1" ]] ||
  fail "expected exactly one compile across prewarm+build logs, saw $compiles"
wait_marker=no
if grep -Fq 'waiting for the published artifact' "$temporary_dir/build-b.log"; then
  wait_marker=yes
fi

# Check every generated output against stock build_runner after warming.
fast_outputs="$temporary_dir/fast-outputs"
mkdir -p "$fast_outputs"
cp "$workspace/lib"/*.g.dart "$fast_outputs/"
(cd "$workspace" && PUB_CACHE="$pub_cache" "$dart_bin" \
  --suppress-analytics run build_runner build --delete-conflicting-outputs) \
  >"$temporary_dir/stock.log" 2>&1 || fail 'stock reference build failed'
for reference in "$workspace/lib"/*.g.dart; do
  cmp "$reference" "$fast_outputs/$(basename "$reference")" ||
    fail 'post-prewarm output differs from stock'
done

# --- Dart launcher path -----------------------------------------------------
(cd "$repo_root" && env \
  "PUB_CACHE=$pub_cache" \
  "BUILD_RUNNER_ACCELERATOR_BIN=$fast_bin" \
  "BUILD_RUNNER_ACCELERATOR_CACHE=$BUILD_RUNNER_ACCELERATOR_CACHE" \
  "$dart_bin" run bin/build_runner_accelerator.dart prewarm \
  --root "$workspace") >"$temporary_dir/launcher.log" 2>&1 ||
  fail 'dart launcher prewarm failed'
grep -Fq 'AOT prewarm ready:' "$temporary_dir/launcher.log" ||
  fail 'dart launcher prewarm printed no artifact line'
if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/launcher.log"; then
  fail 'dart launcher prewarm recompiled a warm worker'
fi

printf 'prewarm-background: background=yes idempotent=yes single-flight=yes waited=%s launcher=yes\n' \
  "$wait_marker"
