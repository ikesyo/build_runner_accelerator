#!/usr/bin/env bash
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"
source "$script_dir/verification_pool.sh"
dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)
results_dir=${VERIFY_RESULTS_DIR:-$(mktemp -d)}
: "${VERIFY_STREAM_LOGS:=1}"
verify_level=${VERIFY_LEVEL:-quick}
verify_cases=${VERIFY_CASES:-failure,conditional-dependency}
verify_full_suites=${VERIFY_FULL_SUITES:-all}
if [[ -n "${VERIFY_CACHE_DIR:-}" ]]; then
  if [[ "$VERIFY_CACHE_DIR" != /* ]]; then
    printf 'verify: FAIL: VERIFY_CACHE_DIR must be an absolute path: %s\n' "$VERIFY_CACHE_DIR" >&2
    exit 2
  fi
  export BUILD_RUNNER_ACCELERATOR_CACHE="$VERIFY_CACHE_DIR"
fi

full_suites=(
  output-policies
  core
  current-codegen
  compatibility-lifecycle
  compatibility-graph
  compatibility-mapping
)

all_cases=(
  generated-output-delete
  input-delete
  rename
  failure
  affected-actions
  generate-for
  builder-options
  glob-membership
  conditional-dependency
  empty-options
  part-comment
  empty-producer
)

cleanup() {
  local cleanup_status=$?
  verification_pool_stop
  verification_stop_active_command
  if ((cleanup_status != 0)) && [[ "${VERIFY_KEEP_TEMP_ON_FAILURE:-1}" != 0 ]]; then
    printf 'verification: retaining full-verification logs: %s\n' "$results_dir" >&2
    return 0
  fi
  [[ -d "$results_dir" ]] || return 0
  find "$results_dir" -depth -type f -delete
  find "$results_dir" -depth -type d -empty -delete
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() { VERIFY_SCRIPT_LABEL=verify verification_fail "$@"; }

if [[ "$verify_level" == full ]]; then
  verify_jobs=${VERIFY_JOBS:-1}
  [[ "$verify_jobs" =~ ^[1-4]$ ]] || fail "VERIFY_JOBS must be an integer from 1 to 4: $verify_jobs"
fi

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
if ! python3 "$script_dir/sync_release_metadata.py" --check; then
  fail 'fixture lockfiles are inconsistent with pubspec.yaml'
fi
if [[ "$verify_level" == full && "${VERIFY_FULL_TIMEOUT_GUARD:-0}" != 1 ]]; then
  full_timeout=$(verification_timeout_seconds VERIFY_FULL_TIMEOUT_SECONDS 3600) || exit 2
  full_log=${VERIFY_FULL_LOG:-$results_dir/full-verification.log}
  if VERIFY_WORKSPACE="$repo_root" VERIFY_FULL_TIMEOUT_GUARD=1 verification_run_command "full-verification" "$full_timeout" "$full_log" env VERIFY_FULL_TIMEOUT_GUARD=1 bash "$script_dir/verify.sh" "$@"; then
    exit 0
  else
    exit $?
  fi
fi

worker_ensure_frontend || fail 'Rust frontend build failed'

is_known_case() {
  local wanted=$1
  local known
  for known in "${all_cases[@]}"; do
    [[ "$wanted" == "$known" ]] && return 0
  done
  return 1
}

select_cases() {
  local raw=$1
  local item
  local -a requested
  if [[ "$raw" == all ]]; then
    printf '%s\n' "${all_cases[@]}"
    return 0
  fi

  IFS=',' read -r -a requested <<<"$raw"
  ((${#requested[@]} > 0)) || fail 'VERIFY_CASES is empty'
  for item in "${requested[@]}"; do
    item=${item//[[:space:]]/}
    [[ -n "$item" ]] || fail "VERIFY_CASES contains an empty case"
    is_known_case "$item" || fail "unknown correctness case: $item"
    printf '%s\n' "$item"
  done
}

is_known_full_suite() {
  local wanted=$1
  local known
  for known in "${full_suites[@]}"; do
    [[ "$wanted" == "$known" ]] && return 0
  done
  return 1
}

select_full_suites() {
  local raw=$1
  local item
  local -a requested
  if [[ "$raw" == all ]]; then
    printf '%s\n' "${full_suites[@]}"
    return 0
  fi

  IFS=',' read -r -a requested <<<"$raw"
  ((${#requested[@]} > 0)) || fail 'VERIFY_FULL_SUITES is empty'
  for item in "${requested[@]}"; do
    item=${item//[[:space:]]/}
    [[ -n "$item" ]] || fail "VERIFY_FULL_SUITES contains an empty suite"
    is_known_full_suite "$item" || fail "unknown full verification suite: $item"
    printf '%s\n' "$item"
  done
}

run_case() {
  local case_name=$1
  local log="$results_dir/$case_name.log"
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  verification_run_command_in_dir "$repo_root" "case/json/$case_name" "$log" "$timeout_seconds" env CASE_FILTER="$case_name" bash "$script_dir/correctness_json_serializable.sh"
}

run_cases() {
  local -a cases=("$@")
  local case_name
  for case_name in "${cases[@]}"; do
    if ! run_case "$case_name"; then
      printf '%s\n' "--- $case_name ---" >&2
      tail -n 160 "$results_dir/$case_name.log" >&2 || true
      return 1
    fi
  done
}

run_all_json_cases() {
  local log="$results_dir/json-cases.log"
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_JSON_SUITE_TIMEOUT_SECONDS 3600) || return 2
  verification_run_command_in_dir "$repo_root" "case/json/all" "$log" "$timeout_seconds" \
    env CASE_FILTER=all bash "$script_dir/correctness_json_serializable.sh" || {
    printf '%s\n' '--- all JSON serializable cases ---' >&2
    tail -n 200 "$log" >&2 || true
    return 1
  }
}

run_freezed_correctness() {
  local log="$results_dir/freezed.log"
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  verification_run_command_in_dir "$repo_root" "case/freezed" "$log" "$timeout_seconds" env CASE_FILTER=all bash "$script_dir/correctness_freezed.sh" || {
    printf '%s\n' "--- freezed ---" >&2
    tail -n 200 "$log" >&2 || true
    return 1
  }
}

run_built_value_correctness() {
  local log="$results_dir/built_value.log"
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  verification_run_command_in_dir "$repo_root" "case/built-value" "$log" "$timeout_seconds" env bash "$script_dir/correctness_built_value.sh" || {
    printf '%s\n' "--- built-value ---" >&2
    tail -n 200 "$log" >&2 || true
    return 1
  }
}

run_trigger_correctness() {
  local log="$results_dir/trigger_builder.log"
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  verification_run_command_in_dir "$repo_root" "case/trigger-builder" "$log" "$timeout_seconds" env bash "$script_dir/correctness_trigger_builder.sh" || {
    printf '%s\n' "--- trigger-builder ---" >&2
    tail -n 200 "$log" >&2 || true
    return 1
  }
}

run_riverpod_correctness() {
  local log="$results_dir/riverpod.log"
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  verification_run_command_in_dir "$repo_root" "case/riverpod" "$log" "$timeout_seconds" env CASE_FILTER=all bash "$script_dir/correctness_riverpod.sh" || {
    printf '%s\n' "--- riverpod ---" >&2
    tail -n 200 "$log" >&2 || true
    return 1
  }
}

run_script_probe() {
  local probe_name=$1
  local script_name=$2
  local output_prefix=$3
  local log="$results_dir/$probe_name.log"
  local case_timeout_seconds
  case_timeout_seconds=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  local timeout_seconds
  timeout_seconds=${4:-$case_timeout_seconds}
  local interpreter=bash
  [[ "$script_name" != *.py ]] || interpreter=python3
  if verification_run_command_in_dir "$repo_root" "case/$probe_name" "$log" "$timeout_seconds" "$interpreter" "$script_dir/$script_name" "${@:5}"; then
    grep -F -- "$output_prefix" "$log" || {
      printf 'missing expected output: %s\n' "$output_prefix" >&2
      return 1
    }
  else
    printf '%s\n' "--- $probe_name ---" >&2
    tail -n 200 "$log" >&2 || true
    return 1
  fi
}

run_quick() {
  printf 'verify: level=quick\n'
  worker_prepare
  (cd "$repo_root" && \
    PUB_CACHE="$pub_cache" "$dart_bin" --suppress-analytics analyze \
      lib bin test tool)
  bash "$script_dir/smoke.sh"
  bash "$script_dir/correctness_manifest_snapshot.sh"
  bash "$script_dir/correctness_early_catalog.sh"
  bash "$script_dir/correctness_upgrade.sh"
  run_trigger_correctness
  if [[ "${VERIFY_ARBITRARY_BUILDER:-0}" == 1 ]]; then
    ARBITRARY_CASE_GROUP=builder,package-target \
      bash "$script_dir/correctness_arbitrary.sh"
  fi
  if [[ "${VERIFY_WATCH:-0}" == 1 ]]; then
    bash "$script_dir/watch_smoke.sh"
    bash "$script_dir/watch_smoke_freezed.sh"
    bash "$script_dir/watch_smoke_riverpod.sh"
    bash "$script_dir/watch_smoke_trigger_builder.sh"
    ARBITRARY_CASE_GROUP=watch bash "$script_dir/correctness_arbitrary.sh"
  fi
}

run_targeted() {
  local -a cases
  mapfile -t cases < <(select_cases "$verify_cases")
  printf 'verify: level=targeted cases=%s\n' "$verify_cases"
  if ! run_cases "${cases[@]}"; then
    fail 'targeted correctness case failed'
  fi
}

run_output_policies_suite() {
  worker_prepare
  local suite_timeout
  suite_timeout=$(verification_timeout_seconds VERIFY_SUITE_TIMEOUT_SECONDS 1800) || return 2
  local progress_dir
  progress_dir=$(mkdir -p -- "$results_dir" && cd -- "$results_dir" && pwd) || return 2
  local progress_file="$progress_dir/output-policies-group-start"
  rm -f -- "$progress_file"
  VERIFY_GROUP_PROGRESS_FILE="$progress_file" \
    OUTPUT_POLICY_CASE_GROUP=routing,modes,source,source-filtered,cache,cache-filtered,failure,api run_script_probe output-policies \
    run_python_correctness.sh 'output-policies stock/native comparisons passed' "$suite_timeout" scripts/correctness_output_policies.py
}

run_core_suite() {
  local suite_timeout
  suite_timeout=$(verification_timeout_seconds VERIFY_SUITE_TIMEOUT_SECONDS 1800) || return 2
  local cutoff_timeout
  cutoff_timeout=$(verification_timeout_seconds VERIFY_API_CUTOFF_TIMEOUT_SECONDS 4800) || return 2
  local progress_dir
  progress_dir=$(mkdir -p -- "$results_dir" && cd -- "$results_dir" && pwd) || return 2
  VERIFY_WATCH=0 run_quick
  run_script_probe compile-isolation correctness_compile_isolation.py 'compile-isolation: PASS'
  run_script_probe cli run_python_correctness.sh 'cli-compatibility: PASS' '' scripts/correctness_cli.py
  run_script_probe settings correctness_settings.sh 'settings-compatibility: PASS'
  run_script_probe build-filter run_python_correctness.sh 'build-filter stock/native comparisons passed' '' scripts/correctness_build_filter.py
  run_script_probe nested-packages run_python_correctness.sh 'nested-packages: PASS' '' scripts/correctness_nested_packages.py
  run_script_probe commit-recovery correctness_commit_recovery.sh 'commit-recovery: PASS'
  VERIFY_GROUP_PROGRESS_FILE="$progress_dir/api-cutoff-group-start" \
    API_CUTOFF_CASE_GROUP=all \
    run_script_probe api-cutoff run_python_correctness.sh 'api-cutoff: PASS' "$cutoff_timeout" scripts/correctness_api_cutoff.py
  run_script_probe watch watch_smoke.sh 'watch-smoke:'
  run_all_json_cases
  run_built_value_correctness
}

run_current_codegen_suite() {
  run_freezed_correctness
  run_script_probe freezed-watch watch_smoke_freezed.sh 'freezed-watch-smoke:'
  run_riverpod_correctness
  run_script_probe riverpod-watch watch_smoke_riverpod.sh 'riverpod-watch-smoke:'
}

run_compatibility_lifecycle_suite() {
  local suite_timeout
  suite_timeout=$(verification_timeout_seconds VERIFY_SUITE_TIMEOUT_SECONDS 1800) || return 2
  local progress_dir
  progress_dir=$(mkdir -p -- "$results_dir" && cd -- "$results_dir" && pwd) || return 2
  run_script_probe lifetime correctness_lifetime_compatibility.sh 'lifetime-compatibility:'
  VERIFY_GROUP_PROGRESS_FILE="$progress_dir/optional-group-start" \
    OPTIONAL_CASE_GROUP=all \
    run_script_probe optional correctness_optional.sh 'optional: PASS' "$suite_timeout"
  run_script_probe post-process correctness_post_process_builder.sh 'post-process-builder:'
  run_script_probe post-process-watch watch_smoke_post_process_builder.sh 'post-process-builder-watch:'
  run_script_probe trigger-builder-watch watch_smoke_trigger_builder.sh 'trigger-builder-watch:'
}

run_compatibility_graph_suite() {
  local suite_timeout
  suite_timeout=$(verification_timeout_seconds VERIFY_SUITE_TIMEOUT_SECONDS 1800) || return 2
  local progress_dir
  progress_dir=$(mkdir -p -- "$results_dir" && cd -- "$results_dir" && pwd) || return 2
  VERIFY_GROUP_PROGRESS_FILE="$progress_dir/workspace-group-start" \
    WORKSPACE_CASE_GROUP=all \
    run_script_probe workspace correctness_workspace.sh 'workspace: PASS' "$suite_timeout"
  run_script_probe single-package-scheduler correctness_single_package_scheduler.sh 'single-scheduler: PASS stock/native=yes'
  run_script_probe target-cycle correctness_target_cycle.sh 'target-cycle:'
  ARBITRARY_CASE_GROUP=dependency-target \
    run_script_probe dependency-target correctness_arbitrary.sh 'arbitrary: PASS'
  run_script_probe applies-builders correctness_applies_builder.sh 'applies-builders:'
}

run_compatibility_mapping_suite() {
  local suite_timeout
  suite_timeout=$(verification_timeout_seconds VERIFY_SUITE_TIMEOUT_SECONDS 1800) || return 2
  local progress_dir
  progress_dir=$(mkdir -p -- "$results_dir" && cd -- "$results_dir" && pwd) || return 2
  run_script_probe registry-builder correctness_registry_builder.sh 'registry-builder: PASS stock-only='
  run_script_probe registry-override correctness_registry_override.sh 'registry-override: PASS'
  run_script_probe registry-override-watch watch_smoke_registry_override.sh 'registry-override-watch: PASS'
  run_script_probe capture correctness_capture_builder.sh 'capture-builder:'
  run_script_probe multi-mapping correctness_multi_mapping_builder.sh 'multi-mapping-builder:'
  run_script_probe web-compilers correctness_web_compilers.sh 'web-compilers: PASS'
  run_script_probe web-compilers-watch watch_smoke_web_compilers.sh 'web-compilers-watch: PASS'
  WEB_COMPILERS_FIXTURE=build_web_compilers_ddc_app WEB_COMPILERS_MODE=ddc run_script_probe web-compilers-ddc correctness_web_compilers.sh 'web-compilers: PASS'
  WEB_COMPILERS_FIXTURE=build_web_compilers_ddc_app WEB_COMPILERS_MODE=ddc run_script_probe web-compilers-ddc-watch watch_smoke_web_compilers.sh 'web-compilers-watch: PASS'
  run_script_probe empty-input-mapping correctness_empty_input_mapping.sh 'empty-input-mapping:'
  run_script_probe empty-input-mapping-watch watch_smoke_empty_input_mapping.sh 'empty-input-mapping-watch:'
  VERIFY_GROUP_PROGRESS_FILE="$progress_dir/drift-group-start" \
    DRIFT_CASE_GROUP=all \
    run_script_probe drift correctness_drift.sh 'drift: PASS' "$suite_timeout"
}

verification_pool_run_item() {
  local suite=$1
  local index=$2
  local suite_log="$results_dir/suite-$suite.log"
  local suite_results_dir="$results_dir/suite-$suite"
  # A repeated selection needs distinct paths when suites run concurrently.
  if ((jobs > 1)); then
    suite_log="$results_dir/suite-$index-$suite.log"
    suite_results_dir="$results_dir/suite-$index-$suite"
  fi
  mkdir -p -- "$suite_results_dir" || return $?
  local stream_logs=$VERIFY_STREAM_LOGS
  if ((jobs > 1)); then
    stream_logs=0
    export VERIFY_LOG_DIR="${VERIFY_LOG_DIR:-$results_dir}/suite-$index-$suite-worker-logs"
  fi
  VERIFY_STREAM_LOGS="$stream_logs" VERIFY_WORKSPACE="$repo_root" verification_run_command "suite/$suite" "$suite_timeout" "$suite_log" env VERIFY_FULL_TIMEOUT_GUARD=1 VERIFY_SUITE_BODY="$suite" VERIFY_RESULTS_DIR="$suite_results_dir" bash "$script_dir/verify.sh"
}

run_full() {
  local -a suites
  local selected
  local suite_timeout
  if [[ -n "${VERIFY_SUITE_BODY:-}" ]]; then
    case "$VERIFY_SUITE_BODY" in
      output-policies) run_output_policies_suite ;;
      core) run_core_suite ;;
      current-codegen) run_current_codegen_suite ;;
      compatibility-lifecycle) run_compatibility_lifecycle_suite ;;
      compatibility-graph) run_compatibility_graph_suite ;;
      compatibility-mapping) run_compatibility_mapping_suite ;;
      *) fail "unknown suite body: $VERIFY_SUITE_BODY" ;;
    esac
    return
  fi
  if ! selected=$(select_full_suites "$verify_full_suites"); then
    fail 'invalid VERIFY_FULL_SUITES selection'
  fi
  mapfile -t suites <<<"$selected"
  printf 'verify: level=full suites=%s\n' "$(IFS=,; printf '%s' "${suites[*]}")"
  suite_timeout=$(verification_timeout_seconds VERIFY_SUITE_TIMEOUT_SECONDS 1800) || return 2
  local jobs=$verify_jobs
  if ((jobs > 1)); then
    local suite other
    local -a seen=()
    for suite in "${suites[@]}"; do
      for other in "${seen[@]}"; do
        [[ "$suite" != "$other" ]] || fail "duplicate suite cannot run in parallel: $suite"
      done
      seen+=("$suite")
    done
  fi
  printf 'verify: suite jobs=%s\n' "$jobs"
  verification_pool_run "$jobs" "${suites[@]}" || return $?
  if [[ "${VERIFY_BENCHMARK:-0}" == 1 ]]; then
    COUNT=${VERIFY_COUNT:-10} JOBS=${VERIFY_BENCHMARK_JOBS:-1} bash "$script_dir/benchmark_json_serializable.sh"
    JOBS=${VERIFY_BENCHMARK_JOBS:-1} bash "$script_dir/benchmark_freezed.sh"
    JOBS=${VERIFY_BENCHMARK_JOBS:-1} bash "$script_dir/benchmark_riverpod.sh"
  fi
}

case "$verify_level" in
  quick)
    run_quick
    ;;
  targeted)
    run_targeted
    ;;
  full)
    run_full
    ;;
  *)
    fail "VERIFY_LEVEL must be quick, targeted, or full: $verify_level"
    ;;
esac

printf 'verify: pass level=%s\n' "$verify_level"
