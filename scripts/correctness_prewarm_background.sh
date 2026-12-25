#!/usr/bin/env bash
set -euo pipefail

# Verify the public `prewarm --background` contract: detached background runs,
# idempotent second invocations, single-flight compile sharing with a concurrent
# build, stock output parity, and the Dart launcher path.

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
fixture_dir="$repo_root/fixtures/current_json_app"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
temporary_dir=$(mktemp -d)
temporary_dir=$(cd -P -- "$temporary_dir" && pwd -P)
# Keep the machine-wide accelerator cache hermetic: these scenarios assert
# on whether a workspace compiles or reuses its AOT worker.
export BUILD_RUNNER_ACCELERATOR_CACHE="$temporary_dir/shared-cache"
workspace_parent="$temporary_dir/workspaces"
workspace=
ws_bg=
wait_marker=skipped
ws_kf_status=skipped

cleanup() {
  remove_tree "$temporary_dir"
}
trap cleanup EXIT INT TERM

fail() {
  local log_root
  for log_root in "${workspace:-}" "${ws_bg:-}"; do
    [[ -n "$log_root" ]] || continue
    local prewarm_log="$log_root/.dart_tool/build_runner_accelerator/prewarm.log"
    if [[ -f "$prewarm_log" ]]; then
      printf '%s\n' "--- $prewarm_log ---" >&2
      sed -n '1,260p' "$prewarm_log" >&2
    fi
  done
  VERIFY_SCRIPT_LABEL=prewarm-background VERIFY_FAIL_LOG_DIR="$temporary_dir" verification_fail "$@"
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
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_BUILD_TIMEOUT_SECONDS 300) || exit 2
  local deadline=$((SECONDS + timeout_seconds))
  # The ready line precedes the lock guard's drop. Wait for both so that
  # clearing caches or removing the temporary workspace cannot race the child.
  # Give the detached build the same time budget as a foreground build.
  # Parallel CI lanes can consume most of it during manifest generation.
  until [[ -f "$generated_dir/prewarm.log" ]] &&
      grep -Fq 'AOT prewarm ready:' "$generated_dir/prewarm.log" &&
      [[ ! -f "$generated_dir/.aot-background.lock" ]]; do
    (( SECONDS < deadline )) || fail "background prewarm did not finish within ${timeout_seconds}s"
    sleep 0.5
  done
}

run_single_package_group() {
workspace="$workspace_parent/b"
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
if grep -Fq 'waiting for the published artifact' "$prewarm_log_file"; then
  fail 'detached prewarm child waited on its own compile lock'
fi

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
}

run_workspace_group() {
# --- Pub workspace detached prewarm -----------------------------------------
ws_bg_fixture_dir="$repo_root/fixtures/workspace_json_app"
ws_bg="$workspace_parent/ws-bg"
ws_bg_cache="$temporary_dir/shared-cache-ws-bg"
cp -R "$ws_bg_fixture_dir" "$ws_bg"
find "$ws_bg" -name .dart_tool -type d -prune -exec rm -rf {} +
(cd "$ws_bg" && PUB_CACHE="$pub_cache" "$dart_bin" \
  --suppress-analytics pub get --offline >/dev/null) ||
  fail "pub get failed: $ws_bg"

BUILD_RUNNER_ACCELERATOR_CACHE="$ws_bg_cache" \
  run_runner "$ws_bg/a" "$temporary_dir/ws-bg1.log" prewarm --background --workspace ||
  fail 'workspace background prewarm failed to start'
BUILD_RUNNER_ACCELERATOR_CACHE="$ws_bg_cache" \
  run_runner "$ws_bg" "$temporary_dir/ws-bg2.log" prewarm --background --workspace ||
  fail 'second workspace background prewarm failed'
grep -Fq 'already running' "$temporary_dir/ws-bg2.log" ||
  fail 'second workspace background prewarm was not recognized as a no-op'

wait_for_background "$ws_bg"
aot_artifact "$ws_bg" ||
  fail 'workspace background prewarm published no AOT artifact'
if grep -Fq 'waiting for the published artifact' \
    "$ws_bg/.dart_tool/build_runner_accelerator/prewarm.log"; then
  fail 'detached workspace prewarm child waited on its own compile lock'
fi

BUILD_RUNNER_ACCELERATOR_CACHE="$ws_bg_cache" \
  run_runner "$ws_bg" "$temporary_dir/ws-bg-build.log" build --workspace ||
  fail 'workspace build after background prewarm failed'
[[ -f "$ws_bg/a/lib/model.g.dart" && -f "$ws_bg/b/lib/model.g.dart" ]] ||
  fail 'workspace build after background prewarm produced no member outputs'
if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/ws-bg-build.log"; then
  fail 'workspace build after background prewarm recompiled the worker AOT'
fi

# Leaked helper/lock/after-exit env vars on a user `prewarm --workspace` must
# neither claim nor delete another process's compile lock, nor exit 0 early.
# Invoke `$fast_bin` directly so worker.sh's env allowlist does not strip the
# leaked helper/after-exit/spawner variables.
ws_bg_lock="$ws_bg/.dart_tool/build_runner_accelerator/.aot-background.lock"
printf 'pid=999999\nowner=prewarm\ntoken=foreign-generation-token\n' >"$ws_bg_lock"
if env \
    "PUB_CACHE=$pub_cache" \
    "BUILD_RUNNER_ACCELERATOR_CACHE=$ws_bg_cache" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT=1" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_HELPER=1" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_LOCK=$ws_bg_lock" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_LOCK_TOKEN=foreign-generation-token" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_AFTER_EXIT=1" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_SPAWNER=$$" \
    "$fast_bin" prewarm --workspace --root "$ws_bg" --dart "$dart_bin" \
    >"$temporary_dir/ws-bg-leaked-env.log" 2>&1; then
  rm -f -- "$ws_bg_lock"
  fail 'user prewarm --workspace with leaked helper env unexpectedly succeeded over foreign prewarm lock'
fi
if [[ ! -f "$ws_bg_lock" ]] || ! grep -Fq 'token=foreign-generation-token' "$ws_bg_lock"; then
  fail 'user prewarm --workspace with leaked helper env modified or deleted foreign compile lock'
fi

# Leaked lock env alone (or with a mismatched token) must not inherit or delete
# another process's same-kind `owner=prewarm` compile lock.
if env \
    "PUB_CACHE=$pub_cache" \
    "BUILD_RUNNER_ACCELERATOR_CACHE=$ws_bg_cache" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT=1" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_LOCK=$ws_bg_lock" \
    "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_LOCK_TOKEN=wrong-generation-token" \
    "$fast_bin" prewarm --workspace --root "$ws_bg" --dart "$dart_bin" \
    >"$temporary_dir/ws-bg-leaked-token.log" 2>&1; then
  rm -f -- "$ws_bg_lock"
  fail 'user prewarm --workspace with mismatched lock token unexpectedly succeeded over foreign prewarm lock'
fi
if [[ ! -f "$ws_bg_lock" ]] || ! grep -Fq 'token=foreign-generation-token' "$ws_bg_lock"; then
  fail 'user prewarm --workspace with mismatched lock token modified or deleted foreign compile lock'
fi
rm -f -- "$ws_bg_lock"

# Verified non-deferred helper whose worker entrypoint disappeared at startup
# must exit cleanly (0) with a diagnostic and release its token-matched lock
# without demoting to User or regenerating the worker.
ws_bg_worker="$ws_bg/.dart_tool/build_runner_accelerator/dynamic_worker.dart"
ws_bg_worker_backup="$temporary_dir/ws-bg-dynamic-worker.dart"
mv "$ws_bg_worker" "$ws_bg_worker_backup"
printf 'pid=999999\nowner=helper\ntoken=absent-worker-helper-token\n' >"$ws_bg_lock"
env \
  "PUB_CACHE=$pub_cache" \
  "BUILD_RUNNER_ACCELERATOR_CACHE=$ws_bg_cache" \
  "BUILD_RUNNER_ACCELERATOR_WORKER_AOT=1" \
  "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_HELPER=1" \
  "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_LOCK=$ws_bg_lock" \
  "BUILD_RUNNER_ACCELERATOR_WORKER_AOT_BACKGROUND_LOCK_TOKEN=absent-worker-helper-token" \
  "$fast_bin" prewarm --root "$ws_bg" --dart "$dart_bin" --worker "$ws_bg_worker" \
  >"$temporary_dir/ws-bg-absent-worker.log" 2>&1 ||
  fail 'verified helper with absent worker entrypoint failed instead of exiting cleanly'
grep -Fq 'worker entrypoint is absent' "$temporary_dir/ws-bg-absent-worker.log" ||
  fail 'verified helper with absent worker did not log absence diagnostic'
[[ ! -f "$ws_bg_lock" ]] ||
  fail 'verified helper with absent worker did not release its inherited compile lock'
[[ ! -e "$ws_bg_worker" ]] ||
  fail 'verified helper with absent worker unexpectedly regenerated worker entrypoint'
mv "$ws_bg_worker_backup" "$ws_bg_worker"

# --- Pub workspace kernel-first + background AOT helper (Unix) --------------
ws_kf_status=skipped
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) ;;
  *)
    ws_kf="$workspace_parent/ws-kf"
    ws_kf_cache="$temporary_dir/shared-cache-ws-kf"
    cp -R "$ws_bg_fixture_dir" "$ws_kf"
    find "$ws_kf" -name .dart_tool -type d -prune -exec rm -rf {} +
    (cd "$ws_kf" && PUB_CACHE="$pub_cache" "$dart_bin" \
      --suppress-analytics pub get --offline >/dev/null) ||
      fail "pub get failed: $ws_kf"

    # (a) Cold workspace build starts on kernel and spawns an after-exit helper.
    BUILD_RUNNER_ACCELERATOR_CACHE="$ws_kf_cache" \
      run_runner "$ws_kf" "$temporary_dir/ws-kf-cold.log" build --workspace ||
      fail 'cold workspace kernel-first build failed'
    [[ -f "$ws_kf/a/lib/model.g.dart" && -f "$ws_kf/b/lib/model.g.dart" ]] ||
      fail 'cold workspace kernel-first build produced no member outputs'
    grep -Fq 'Rust worker AOT cache miss; using kernel while AOT compiles in background' \
      "$temporary_dir/ws-kf-cold.log" ||
      fail 'cold workspace build did not start on kernel with background AOT helper'
    if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/ws-kf-cold.log"; then
      fail 'cold workspace build compiled worker AOT synchronously'
    fi

    ws_kf_generated="$ws_kf/.dart_tool/build_runner_accelerator"
    ws_kf_lock="$ws_kf_generated/.aot-background.lock"
    shared_aot_ready() {
      local cache_dir=$1
      [[ -d "$cache_dir/worker-aot" ]] &&
        find "$cache_dir/worker-aot" -maxdepth 2 -type f -name '*.sdk' 2>/dev/null | grep -q .
    }
    kf_timeout_seconds=$(verification_timeout_seconds VERIFY_BUILD_TIMEOUT_SECONDS 300) || exit 2
    kf_deadline=$((SECONDS + kf_timeout_seconds))
    kf_helper_overlapped=yes
    until [[ -f "$ws_kf_lock" ]] && grep -Fq 'owner=helper' "$ws_kf_lock" 2>/dev/null; do
      if shared_aot_ready "$ws_kf_cache"; then
        kf_helper_overlapped=no
        printf 'prewarm-background: note: workspace background AOT helper finished before concurrent rebuild started; continuing remaining checks (Rust tests cover fixed overlap order)\n' >&2
        break
      fi
      (( SECONDS < kf_deadline )) ||
        fail "workspace background AOT helper did not start within ${kf_timeout_seconds}s"
      sleep 0.05
    done

    # (b) Immediate rebuild while helper is running succeeds without lock errors.
    kf_expect_no_local_aot_sdk=yes
    if [[ "$kf_helper_overlapped" == "yes" ]]; then
      cp "$ws_kf/a/lib/model.dart" "$temporary_dir/ws-kf-a-model.orig.dart"
      printf '\n// rebuild while helper runs\n' >>"$ws_kf/a/lib/model.dart"
      BUILD_RUNNER_ACCELERATOR_CACHE="$ws_kf_cache" \
        run_runner "$ws_kf" "$temporary_dir/ws-kf-during.log" build --workspace ||
        fail 'workspace rebuild while background AOT helper is running failed'
      if ! grep -Fq 'using kernel' "$temporary_dir/ws-kf-during.log"; then
        if shared_aot_ready "$ws_kf_cache"; then
          kf_expect_no_local_aot_sdk=no
          printf 'prewarm-background: note: workspace background AOT helper published before concurrent rebuild resolved worker; continuing remaining checks\n' >&2
        else
          fail 'workspace rebuild while helper was active did not run on kernel'
        fi
      fi
    fi

    # Wait for the helper to publish to the shared cache and release its lock.
    kf_deadline=$((SECONDS + kf_timeout_seconds))
    until shared_aot_ready "$ws_kf_cache" && [[ ! -f "$ws_kf_lock" ]]; do
      (( SECONDS < kf_deadline )) ||
        fail "workspace background AOT helper did not finish within ${kf_timeout_seconds}s"
      sleep 0.5
    done
    if [[ "$kf_expect_no_local_aot_sdk" == "yes" ]] && [[ -e "$ws_kf_generated/aot-sdk" ]]; then
      fail 'workspace background AOT helper mutated workspace-local aot-sdk'
    fi

    # (c) Dirty build after helper finishes restores and uses AOT without recompiling.
    if [[ "$kf_helper_overlapped" == "yes" ]]; then
      cp "$temporary_dir/ws-kf-a-model.orig.dart" "$ws_kf/a/lib/model.dart"
    else
      rm -f -- "$ws_kf/a/lib/model.g.dart"
    fi
    BUILD_RUNNER_ACCELERATOR_CACHE="$ws_kf_cache" \
      run_runner "$ws_kf" "$temporary_dir/ws-kf-after.log" build --workspace ||
      fail 'workspace build after background AOT helper failed'
    aot_artifact "$ws_kf" ||
      fail 'workspace build after helper did not materialize the AOT artifact'
    if grep -Fq 'Rust worker AOT compile: elapsed_us=' "$temporary_dir/ws-kf-after.log"; then
      fail 'workspace build after helper recompiled the worker AOT'
    fi
    if grep -Fq 'Rust worker AOT cache miss' "$temporary_dir/ws-kf-after.log"; then
      fail 'workspace build after helper missed the shared AOT cache'
    fi

    # (d) Generated workspace outputs match stock build_runner byte-for-byte.
    ws_kf_fast_outputs="$temporary_dir/ws-kf-fast-outputs"
    mkdir -p "$ws_kf_fast_outputs/a" "$ws_kf_fast_outputs/b"
    cp "$ws_kf/a/lib"/*.g.dart "$ws_kf_fast_outputs/a/"
    cp "$ws_kf/b/lib"/*.g.dart "$ws_kf_fast_outputs/b/"
    ws_kf_stock="$workspace_parent/ws-kf-stock"
    cp -R "$ws_bg_fixture_dir" "$ws_kf_stock"
    find "$ws_kf_stock" -name .dart_tool -type d -prune -exec rm -rf {} +
    (cd "$ws_kf_stock" && PUB_CACHE="$pub_cache" "$dart_bin" \
      --suppress-analytics pub get --offline >/dev/null) ||
      fail "pub get failed: $ws_kf_stock"
    (cd "$ws_kf_stock" && PUB_CACHE="$pub_cache" "$dart_bin" \
      --suppress-analytics run build_runner build --workspace) \
      >"$temporary_dir/ws-kf-stock.log" 2>&1 ||
      fail 'stock workspace reference build failed'
    for member in a b; do
      for reference in "$ws_kf_stock/$member/lib"/*.g.dart; do
        cmp "$reference" "$ws_kf_fast_outputs/$member/$(basename "$reference")" ||
          fail "workspace kernel-first output differs from stock ($member/$(basename "$reference"))"
      done
    done
    ws_kf_status=yes
    ;;
esac
}

known_groups=(single-package workspace)
selection=${PREWARM_BACKGROUND_CASE_GROUP:-}
if [[ -z "$selection" || "$selection" == all ]]; then
  selection=$(IFS=','; printf '%s' "${known_groups[*]}")
fi
case "$selection" in
  ,*|*,|*,,*) printf 'prewarm-background: empty PREWARM_BACKGROUND_CASE_GROUP entry in: %s\n' "$selection" >&2; exit 2 ;;
  *$'\n'*) printf 'prewarm-background: PREWARM_BACKGROUND_CASE_GROUP must be a single line: %s\n' "$selection" >&2; exit 2 ;;
esac
IFS=',' read -r -a selected_groups <<< "$selection"
if (( ${#selected_groups[@]} == 0 )); then
  printf 'prewarm-background: no groups selected\n' >&2; exit 2
fi
declare -A seen_groups=()
for group in "${selected_groups[@]}"; do
  known=0
  for candidate in "${known_groups[@]}"; do
    if [[ "$group" == "$candidate" ]]; then known=1; break; fi
  done
  if (( known == 0 )); then
    printf 'prewarm-background: unknown PREWARM_BACKGROUND_CASE_GROUP entry: %s\n' "$group" >&2; exit 2
  fi
  if [[ -n "${seen_groups[$group]:-}" ]]; then
    printf 'prewarm-background: duplicate PREWARM_BACKGROUND_CASE_GROUP entry: %s\n' "$group" >&2; exit 2
  fi
  seen_groups[$group]=1
done

for group in "${selected_groups[@]}"; do
  case "$group" in
    single-package) run_single_package_group ;;
    workspace) run_workspace_group ;;
  esac
done

printf 'prewarm-background: groups=%s waited=%s workspace_kernel_first=%s\n' \
  "$selection" "$wait_marker" "$ws_kf_status"
