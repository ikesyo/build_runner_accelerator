#!/usr/bin/env bash
set -euo pipefail

# Verify the public `prewarm` foreground contract: cold and warm foreground
# runs, analysis prewarm shards and opt-out, Pub workspace prewarm, and
# native-only failures.

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
fixture_dir="$repo_root/fixtures/current_json_app"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
temporary_dir=$(mktemp -d)
# Keep the machine-wide accelerator cache hermetic: these scenarios assert
# on whether a workspace compiles or reuses its AOT worker.
export BUILD_RUNNER_ACCELERATOR_CACHE="$temporary_dir/shared-cache"
workspace_parent="$temporary_dir/workspaces"
workspace="$workspace_parent/a"

cleanup() {
  remove_tree "$temporary_dir"
}
trap cleanup EXIT INT TERM

fail() { VERIFY_SCRIPT_LABEL=prewarm VERIFY_FAIL_LOG_DIR="$temporary_dir" verification_fail "$@"; }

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

# --workspace outside a Pub workspace falls back to single-package prewarm.
run_runner "$workspace" "$temporary_dir/prewarm-solo-ws.log" prewarm --workspace ||
  fail 'prewarm --workspace fallback outside a Pub workspace failed'
if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/prewarm-solo-ws.log"; then
  fail 'prewarm --workspace fallback recompiled a warm single-package worker'
fi

# --- Pub workspace prewarm --------------------------------------------------
ws_fixture_dir="$repo_root/fixtures/workspace_json_app"
ws_workspace="$workspace_parent/ws"
ws_cache="$temporary_dir/shared-cache-ws"
cp -R "$ws_fixture_dir" "$ws_workspace"
find "$ws_workspace" -name .dart_tool -type d -prune -exec rm -rf {} +
(cd "$ws_workspace" && PUB_CACHE="$pub_cache" "$dart_bin" \
  --suppress-analytics pub get --offline >/dev/null) ||
  fail "pub get failed: $ws_workspace"

sum_warmed_files() {
  local log=$1
  awk '
    /prewarm\[[0-9]+\]: done, [0-9]+ files in / {
      line = $0
      sub(/^.*prewarm\[[0-9]+\]: done, /, "", line)
      sub(/ files in .*$/, "", line)
      sum += line + 0
    }
    END { print sum + 0 }
  ' "$log"
}

manifest_identity() {
  local path=$1
  python3 -c 'import os, sys; st = os.stat(sys.argv[1]); print(f"{st.st_ino}:{st.st_mtime_ns}")' "$path"
}

BUILD_RUNNER_ACCELERATOR_CACHE="$ws_cache" \
  BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS= \
  run_runner "$ws_workspace" "$temporary_dir/ws-prewarm-1.log" prewarm --workspace ||
  fail 'workspace prewarm failed'
grep -Fq 'AOT prewarm ready:' "$temporary_dir/ws-prewarm-1.log" ||
  fail 'workspace prewarm printed no artifact line'
aot_artifact "$ws_workspace" || fail 'workspace prewarm published no AOT artifact'
ws_manifest="$ws_workspace/.dart_tool/build_runner_accelerator/builder-manifest.json"
[[ -f "$ws_manifest" ]] || fail 'workspace prewarm produced no builder manifest'
[[ -f "$ws_workspace/.dart_tool/build_runner_accelerator/workspace-mode" ]] ||
  fail 'workspace prewarm created no workspace-mode marker'
[[ ! -f "$ws_workspace/a/lib/model.g.dart" && ! -f "$ws_workspace/b/lib/model.g.dart" ]] ||
  fail 'workspace prewarm ran build actions'
grep -Fq 'analysis prewarm[prewarm]: 1 shard(s) warming SDK summary' "$temporary_dir/ws-prewarm-1.log" ||
  fail 'default workspace prewarm did not warm SDK summary only'
grep -Fq 'prewarm[0]: SDK summary ready' "$temporary_dir/ws-prewarm-1.log" ||
  fail 'default workspace prewarm SDK summary shard did not complete'
if grep -Fq 'resolving workspace sources' "$temporary_dir/ws-prewarm-1.log"; then
  fail 'default workspace prewarm unexpectedly swept member sources'
fi
ws_warmed_files=$(sum_warmed_files "$temporary_dir/ws-prewarm-1.log")
(( ws_warmed_files == 0 )) ||
  fail "default workspace prewarm expected 0 swept member files, saw $ws_warmed_files"
ws_manifest_before=$(manifest_identity "$ws_manifest")

# Workspace prewarm alone establishes workspace scope; individual prewarm in a
# member must be rejected even before any workspace build runs.
if BUILD_RUNNER_ACCELERATOR_CACHE="$ws_cache" \
  run_runner "$ws_workspace/a" "$temporary_dir/ws-individual-reject-prebuild.log" prewarm; then
  fail 'individual prewarm in a member after workspace prewarm (before build) was not rejected'
fi
grep -Fq 'individual build after workspace state requires recovery' \
  "$temporary_dir/ws-individual-reject-prebuild.log" ||
  fail 'missing workspace-state rejection message for pre-build individual member prewarm'

# Follow-up build --workspace must reuse both manifest and AOT worker without
# recompiling (key-identity proof).
BUILD_RUNNER_ACCELERATOR_CACHE="$ws_cache" \
  run_runner "$ws_workspace" "$temporary_dir/ws-build.log" build --workspace ||
  fail 'workspace build after prewarm failed'
[[ -f "$ws_workspace/a/lib/model.g.dart" && -f "$ws_workspace/b/lib/model.g.dart" ]] ||
  fail 'workspace build produced no member outputs'
grep -Fq '_$ExampleFromJson' "$ws_workspace/a/lib/model.g.dart" ||
  fail 'member a output missing generated json serializer'
grep -Fq '_$ExampleFromJson' "$ws_workspace/b/lib/model.g.dart" ||
  fail 'member b output missing generated json serializer'
if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/ws-build.log"; then
  fail 'workspace build after prewarm recompiled the worker AOT'
fi
ws_manifest_after=$(manifest_identity "$ws_manifest")
[[ "$ws_manifest_before" == "$ws_manifest_after" ]] ||
  fail 'workspace build after prewarm regenerated the builder manifest'

# Second prewarm --workspace (invoked from a member) is idempotent and honors
# BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS per output package.
BUILD_RUNNER_ACCELERATOR_CACHE="$ws_cache" \
  BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_DIRS=lib \
  BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM_JOBS=1 \
  run_runner "$ws_workspace/a" "$temporary_dir/ws-prewarm-2.log" prewarm --workspace ||
  fail 'warm workspace prewarm rerun failed'
if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/ws-prewarm-2.log"; then
  fail 'warm workspace prewarm rerun recompiled the worker'
fi
grep -Fq 'resolving workspace sources' "$temporary_dir/ws-prewarm-2.log" ||
  fail 'opt-in workspace prewarm did not log source resolution'
ws_a_lib_files=$(find "$ws_workspace/a/lib" -type f -name '*.dart' | wc -l | tr -d ' ')
ws_b_lib_files=$(find "$ws_workspace/b/lib" -type f -name '*.dart' | wc -l | tr -d ' ')
(( ws_a_lib_files > 0 && ws_b_lib_files > 0 )) ||
  fail "expected Dart files in both workspace members, saw a=$ws_a_lib_files b=$ws_b_lib_files"
ws_expected_lib_files=$(( ws_a_lib_files + ws_b_lib_files ))
ws_warmed_lib=$(sum_warmed_files "$temporary_dir/ws-prewarm-2.log")
(( ws_warmed_lib == ws_expected_lib_files )) ||
  fail "workspace prewarm with DIRS=lib expected $ws_expected_lib_files member files (a=$ws_a_lib_files + b=$ws_b_lib_files), saw $ws_warmed_lib"

# Individual prewarm in a member after workspace state is rejected.
if BUILD_RUNNER_ACCELERATOR_CACHE="$ws_cache" \
  run_runner "$ws_workspace/a" "$temporary_dir/ws-individual-reject.log" prewarm; then
  fail 'individual prewarm in a member after workspace state was not rejected'
fi
grep -Fq 'individual build after workspace state requires recovery' \
  "$temporary_dir/ws-individual-reject.log" ||
  fail 'missing workspace-state rejection message for individual member prewarm'

printf 'prewarm: foreground=yes idempotent=yes removed-modes=yes analysis-prewarm=%s analysis-opt-out=yes workspace=yes workspace-default-warmed=%s workspace-opt-in-warmed=%s\n' \
  "$analysis_prewarm_ran" "$ws_warmed_files" "$ws_warmed_lib"
