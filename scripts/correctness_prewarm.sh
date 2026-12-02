#!/usr/bin/env bash
set -euo pipefail

# Verify the public `prewarm` foreground contract: cold and warm foreground
# runs, analysis prewarm shards and opt-out, and native-only failures.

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
workspace="$workspace_parent/a"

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
  printf 'prewarm: FAIL: %s\n' "$*" >&2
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

setup_workspace "$workspace"

# --- Foreground prewarm populates the caches a build consults -------------
run_runner "$workspace" "$temporary_dir/prewarm-a.log" prewarm ||
  fail 'foreground prewarm failed'
grep -Fq 'AOT prewarm ready:' "$temporary_dir/prewarm-a.log" ||
  fail 'foreground prewarm printed no artifact line'
aot_artifact "$workspace" || fail 'foreground prewarm published no AOT artifact'
[[ -f "$workspace/.dart_tool/build_runner_accelerator/builder-manifest.json" ]] ||
  fail 'prewarm produced no builder manifest'
[[ ! -f "$workspace/lib/model_01.g.dart" ]] ||
  fail 'prewarm ran build actions'

# A second foreground prewarm must reuse the published artifact, not
# recompile.
run_runner "$workspace" "$temporary_dir/prewarm-a2.log" prewarm ||
  fail 'warm prewarm rerun failed'
if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/prewarm-a2.log"; then
  fail 'warm prewarm rerun recompiled the worker'
fi
analysis_prewarm_ran=no
if grep -Fq 'analysis prewarm[prewarm]' "$temporary_dir/prewarm-a2.log"; then
  analysis_prewarm_ran=yes
fi
[[ "$analysis_prewarm_ran" == yes ]] || fail 'default prewarm spawned no analysis shards'

# BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM=0 opts out of the byte-store sweep.
BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM=0 \
  run_runner "$workspace" "$temporary_dir/prewarm-a3.log" prewarm ||
  fail 'prewarm with analysis prewarm disabled failed'
if grep -Fq 'analysis prewarm[prewarm]' "$temporary_dir/prewarm-a3.log"; then
  fail 'ANALYSIS_PREWARM=0 still spawned analysis shards'
fi

# --- Native-only contract ---------------------------------------------------
for mode in auto rust dart; do
  if "$fast_bin" prewarm --mode "$mode" >"$temporary_dir/removed-mode.log" 2>&1; then
    fail 'removed --mode unexpectedly succeeded'
  fi
  grep -Fq -- '--mode was removed in 0.14.0' "$temporary_dir/removed-mode.log"
done

if "$fast_bin" build --root "$workspace" --dart "$dart_bin" \
  --background >"$temporary_dir/bg-build.log" 2>&1; then
  fail '--background outside prewarm did not error'
fi
grep -Fq 'only supported with prewarm' "$temporary_dir/bg-build.log" ||
  fail '--background rejection missing from usage error'

printf 'prewarm: foreground=yes idempotent=yes removed-modes=yes analysis-prewarm=%s analysis-opt-out=yes\n' \
  "$analysis_prewarm_ran"
