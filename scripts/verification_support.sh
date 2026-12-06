#!/usr/bin/env bash
set -euo pipefail

verification_timeout_seconds() {
  local variable_name=$1
  local default_value=$2
  local value=${!variable_name:-$default_value}
  if [[ ! "$value" =~ ^[1-9][0-9]*$ ]]; then
    printf 'verification: invalid %s=%q; expected a positive integer\n' "$variable_name" "$value" >&2
    return 2
  fi
  printf '%s\n' "$value"
}

verification_now() {
  date +%s
}

verification_command_text() {
  local argument
  local command_line=
  for argument in "$@"; do
    printf -v argument '%q' "$argument"
    command_line+="$argument "
  done
  printf '%s' "${command_line% }"
}

verification_process_group_ids() {
  local root_pid=$1
  local root_group
  root_group=$(ps -o pgid= -p "$root_pid" 2>/dev/null | tr -d ' ') || true
  [[ "$root_group" =~ ^[0-9]+$ ]] && printf '%s\n' "$root_group"
  local snapshot
  snapshot=$(ps -eo pid=,ppid=,pgid= 2>/dev/null || true)
  printf '%s\n' "$snapshot" | awk -v root="$root_pid" '
    {
      pid[NR] = $1
      parent_by_pid[$1] = $2
      group[NR] = $3
    }
    END {
      for (i = 1; i <= NR; i++) {
        current = pid[i]
        for (j = 1; j <= NR; j++) {
          if (current == root) {
            if (group[i] ~ /^[0-9]+$/) print group[i]
            break
          }
          # Snapshot lookup must not rescan every unrelated process for
          # each ancestor. Cleanup runs inside the enclosing watchdog budget.
          next_current = parent_by_pid[current]
          if (next_current == "" || next_current == current) break
          current = next_current
        }
      }
    }
  ' | sort -nu
}

verification_report_process_tree() {
  local pid=$1
  printf 'verification: process-tree pid=%s\n' "$pid"
  if command -v pstree >/dev/null 2>&1; then
    pstree -ap "$pid" 2>&1 || true
  else
    ps -e -o pid=,ppid=,pgid=,etimes=,state=,args= --forest 2>&1 || true
  fi
  printf 'verification: process-rows pid=%s\n' "$pid"
  ps -e -o pid=,ppid=,pgid=,etimes=,state=,args= 2>&1 | awk -v root="$pid" 'NR == 1 || $1 == root || $2 == root { print }' || true
}

verification_stop_process_group() {
  local root_pid=${1:-}
  [[ "$root_pid" =~ ^[1-9][0-9]*$ ]] || return 0
  local own_group
  own_group=$(ps -o pgid= -p "$$" 2>/dev/null | tr -d ' ') || true
  local groups
  groups=$(verification_process_group_ids "$root_pid" || true)
  local known_groups="$groups"
  local group
  for group in $groups; do
    [[ "$group" =~ ^[1-9][0-9]*$ ]] || continue
    [[ "$group" == "$own_group" ]] && continue
    kill -TERM -- "-$group" 2>/dev/null || true
  done
  kill -TERM "$root_pid" 2>/dev/null || true
  local grace
  grace=$(verification_timeout_seconds VERIFY_TIMEOUT_GRACE_SECONDS 5) || grace=5
  local deadline=$(($(verification_now) + grace))
  while kill -0 "$root_pid" 2>/dev/null; do
    (( $(verification_now) >= deadline )) && break
    sleep 0.1
  done
  local remaining_groups
  remaining_groups=$(verification_process_group_ids "$root_pid" || true)
  groups=$(printf '%s\n%s\n' "$known_groups" "$remaining_groups" | sort -nu)
  for group in $groups; do
    [[ "$group" =~ ^[1-9][0-9]*$ ]] || continue
    [[ "$group" == "$own_group" ]] && continue
    kill -KILL -- "-$group" 2>/dev/null || true
  done
  kill -KILL "$root_pid" 2>/dev/null || true
  wait "$root_pid" 2>/dev/null || true
}

verification_report_failure_context() {
  local label=$1
  local pid=$2
  local log_path=$3
  local workspace=$4
  { printf 'verification: timeout label=%s pid=%s workspace=%s log=%s\n' "$label" "$pid" "$workspace" "$log_path"; verification_report_process_tree "$pid"; printf 'verification: log-tail label=%s\n' "$label"; tail -n 120 "$log_path" 2>/dev/null || true; } | tee -a "$log_path" >&2
}

verification_report_watch_timeout() {
  local label=$1
  local workspace=$2
  shift 2
  while (($# >= 2)); do
    local log_path=$1
    local pid=$2
    shift 2
    mkdir -p -- "$(dirname -- "$log_path")"
    {
      printf 'verification: watch-timeout label=%s pid=%s workspace=%s log=%s\n' \
        "$label" "$pid" "$workspace" "$log_path"
      if [[ "$pid" =~ ^[1-9][0-9]*$ ]]; then
        verification_report_process_tree "$pid"
      fi
      printf 'verification: log-tail label=%s\n' "$label"
      tail -n 120 "$log_path" 2>/dev/null || true
    } | tee -a "$log_path" >&2 || true
  done
}
# The verification entry point calls this on exit to stop an interrupted command.
verification_active_command_pid=
verification_active_tail_pid=
verification_stop_active_command() {
  if [[ -n "$verification_active_command_pid" ]]; then
    verification_stop_process_group "$verification_active_command_pid"
    verification_active_command_pid=
  fi
  if [[ -n "$verification_active_tail_pid" ]]; then
    kill "$verification_active_tail_pid" 2>/dev/null || true
    wait "$verification_active_tail_pid" 2>/dev/null || true
    verification_active_tail_pid=
  fi
}

verification_run_command() {
  local label=$1
  local timeout_seconds=$2
  local log_path=$3
  shift 3
  (($# > 0)) || { printf 'verification: command is empty label=%s\n' "$label" >&2; return 2; }
  [[ "$timeout_seconds" =~ ^[1-9][0-9]*$ ]] || { printf 'verification: invalid timeout label=%s value=%q\n' "$label" "$timeout_seconds" >&2; return 2; }
  local group_progress=${VERIFY_GROUP_PROGRESS_FILE:-}
  local group_timeout=
  if [[ -n "$group_progress" ]]; then
    group_timeout=$(verification_timeout_seconds VERIFY_CASE_TIMEOUT_SECONDS 1200) || return 2
  fi
  local workspace=${VERIFY_WORKSPACE:-$(pwd)}
  mkdir -p -- "$(dirname -- "$log_path")"
  if [[ "${VERIFY_COMMAND_LOG_APPEND:-0}" == 1 ]]; then
    : >>"$log_path"
  else
    : >"$log_path"
  fi
  local command_line
  command_line=$(verification_command_text "$@")
  local started
  started=$(verification_now)
  printf 'verification: command-start label=%s timeout=%ss workspace=%s log=%s command=%s\n' "$label" "$timeout_seconds" "$workspace" "$log_path" "$command_line" | tee -a "$log_path" >&2
  setsid "$@" >>"$log_path" 2>&1 &
  local pid=$!
  verification_active_command_pid=$pid
  local tail_pid=
  if [[ "${VERIFY_STREAM_LOGS:-0}" == 1 ]]; then
    tail -n +1 -F "$log_path" >&2 &
    tail_pid=$!
    verification_active_tail_pid=$tail_pid
  fi
  local status=0
  while kill -0 "$pid" 2>/dev/null; do
    if (( $(verification_now) - started >= timeout_seconds )); then
      verification_report_failure_context "$label" "$pid" "$log_path" "$workspace"
      verification_stop_process_group "$pid"
      status=124
      break
    fi
    if [[ -n "$group_progress" && -f "$group_progress" ]]; then
      local group_started= group_name=
      read -r group_started group_name <"$group_progress" || true
      if [[ "$group_started" =~ ^[0-9]+$ && -n "$group_name" ]] &&
          (( $(verification_now) - group_started >= group_timeout )); then
        verification_report_failure_context "$label/group/$group_name" "$pid" "$log_path" "$workspace"
        verification_stop_process_group "$pid"
        status=124
        break
      fi
    fi
    sleep 0.2
  done
  if ((status == 0)); then
    wait "$pid" || status=$?
  else
    wait "$pid" 2>/dev/null || true
  fi
  if [[ -n "$tail_pid" ]]; then
    kill "$tail_pid" 2>/dev/null || true
    wait "$tail_pid" 2>/dev/null || true
  fi
  verification_active_command_pid=
  verification_active_tail_pid=
  local elapsed=$(($(verification_now) - started))
  printf 'verification: command-end label=%s status=%s elapsed=%ss workspace=%s log=%s\n' "$label" "$status" "$elapsed" "$workspace" "$log_path" | tee -a "$log_path" >&2
  if ((status != 0 && status != 124)); then
    printf 'verification: log-tail label=%s\n' "$label" | tee -a "$log_path" >&2
    tail -n 120 "$log_path" >&2 || true
  fi
  return "$status"
}

verification_run_command_in_dir() {
  local workdir=$1
  local label=$2
  local log_path=$3
  local timeout_seconds=$4
  shift 4
  [[ -d "$workdir" ]] || { printf 'verification: workspace not found label=%s workspace=%s\n' "$label" "$workdir" >&2; return 2; }
  VERIFY_WORKSPACE="$workdir" verification_run_command "$label" "$timeout_seconds" "$log_path" bash -c 'cd -- "$1" && shift && exec "$@"' verification-workdir "$workdir" "$@"
}

verification_run_pub_get() {
  local workdir=$1
  local label=$2
  local dart_bin=$3
  local pub_cache=$4
  shift 4
  local log_path=${VERIFY_PUB_GET_LOG:-$workdir/.dart_tool/build_runner_accelerator/verification/pub-get.log}
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_PUB_GET_TIMEOUT_SECONDS 180) || return 2
  verification_run_command_in_dir "$workdir" "$label" "$log_path" "$timeout_seconds" env PUB_CACHE="$pub_cache" "$dart_bin" --suppress-analytics pub get "$@"
}

verification_run_stock_build() {
  local workdir=$1
  local label=$2
  local log_path=$3
  local dart_bin=$4
  local pub_cache=$5
  shift 5
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_BUILD_TIMEOUT_SECONDS 300) || return 2
  verification_run_command_in_dir "$workdir" "$label" "$log_path" "$timeout_seconds" env PUB_CACHE="$pub_cache" "$dart_bin" --suppress-analytics run build_runner "$@"
}

verification_run_case() {
  local label=$1
  shift
  (($# > 0)) || return 2
  local started
  started=$(verification_now)
  printf 'verification: case-start label=%s workspace=%s\n' "$label" "${VERIFY_WORKSPACE:-$(pwd)}" >&2
  local status=0
  if "$@"; then status=0; else status=$?; fi
  local elapsed=$(($(verification_now) - started))
  printf 'verification: case-end label=%s status=%s elapsed=%ss workspace=%s\n' "$label" "$status" "$elapsed" "${VERIFY_WORKSPACE:-$(pwd)}" >&2
  return "$status"
}

verification_watch_poll_iterations() {
  local interval_ms=${1:-200}
  [[ "$interval_ms" =~ ^[1-9][0-9]*$ ]] || {
    printf 'verification: invalid watch poll interval: %s\n' "$interval_ms" >&2
    return 2
  }
  local timeout_seconds
  timeout_seconds=$(verification_timeout_seconds VERIFY_WATCH_TIMEOUT_SECONDS 300) || return 2
  printf '%s\n' "$(((timeout_seconds * 1000) / interval_ms + 3))"
}

remove_tree() {
  local path=$1
  [[ -e "$path" || -L "$path" ]] || return 0
  rm -rf -- "$path"
}

restore_baseline() {
  local baseline_dir=$1
  local active_dir=$2
  remove_tree "$active_dir"
  cp -Rp "$baseline_dir" "$active_dir"
}

assert_same_file() {
  local expected=$1
  local actual=$2
  [[ -f "$expected" ]] || fail "missing expected file: $expected"
  [[ -f "$actual" ]] || fail "missing actual file: $actual"
  cmp "$expected" "$actual" || fail "file mismatch: $expected vs $actual"
}

assert_no_file() {
  local file=$1
  [[ ! -e "$file" ]] || fail "unexpected file remains: $file"
}

assert_contains() {
  local file=$1
  local text=$2
  grep -Fq -- "$text" "$file" || {
    printf '%s\n' "--- $file ---" >&2
    sed -n '1,180p' "$file" >&2
    fail "${file##*/} does not contain: $text"
  }
}

assert_different_status() {
  local label=$1
  shift
  if "$@"; then
    fail "$label unexpectedly succeeded"
  fi
}

verification_cleanup_dirs() {
  local cleanup_status=$1
  shift
  if ((cleanup_status != 0)) && [[ "${VERIFY_KEEP_TEMP_ON_FAILURE:-1}" != 0 ]]; then
    printf 'verification: retaining failure workspace(s) and logs\n' >&2
    return 0
  fi
  if [[ "${KEEP_TEMP:-0}" == 1 ]]; then
    printf '%s: keeping temp workspace %s\n' "${VERIFY_SCRIPT_LABEL:-verification}" "${1:-}" >&2
    return 0
  fi
  local dir
  for dir in "$@"; do
    [[ -n "$dir" ]] && remove_tree "$dir"
  done
}

verification_fail() {
  local label=${VERIFY_SCRIPT_LABEL:-verification}
  printf '%s: FAIL: %s\n' "$label" "$*" >&2
  if [[ -n "${VERIFY_FAIL_LOG_DIR:-}" && -d "$VERIFY_FAIL_LOG_DIR" ]]; then
    local log
    for log in "$VERIFY_FAIL_LOG_DIR"/*.log; do
      [[ -f "$log" ]] || continue
      printf '%s\n' "--- $log ---" >&2
      sed -n '1,220p' "$log" >&2
    done
  fi
  exit 1
}

verification_watch_fail() {
  local label=$1 workspace=$2 log_path=$3 watch_pid=$4
  shift 4
  printf '%s: FAIL: %s\n' "$label" "$*" >&2
  verification_report_watch_timeout "$label" "$workspace" "$log_path" "$watch_pid"
  if [[ -f "$log_path" ]]; then
    sed -n '1,240p' "$log_path" >&2
  fi
  exit 1
}

verification_paired_watch_fail() {
  local label=$1 workspace=$2 stock_log=$3 stock_pid=$4 rust_log=$5 rust_pid=$6
  shift 6
  printf '%s: FAIL: %s\n' "$label" "$*" >&2
  verification_report_watch_timeout "$label" "$workspace" "$stock_log" "$stock_pid" "$rust_log" "$rust_pid"
  local log
  for log in "$stock_log" "$rust_log"; do
    if [[ -f "$log" ]]; then
      printf '%s\n' "--- $log ---" >&2
      sed -n '1,260p' "$log" >&2
    fi
  done
  exit 1
}

wait_for_path() {
  local path=$1 pid=$2
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    [[ -f "$path" ]] && return 0
    kill -0 "$pid" 2>/dev/null || fail "watch exited before creating $path"
    sleep 0.25
  done
  fail "timed out waiting for $path"
}

wait_for_absent() {
  local path=$1 pid=$2
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    [[ ! -e "$path" ]] && return 0
    kill -0 "$pid" 2>/dev/null || fail "watch exited before removing $path"
    sleep 0.25
  done
  fail "timed out waiting for removal of $path"
}

wait_for_text() {
  local path=$1 expected=$2 pid=$3
  for _ in $(seq 1 "$(verification_watch_poll_iterations 250)"); do
    if [[ -f "$path" ]] && grep -Fq -- "$expected" "$path"; then
      return 0
    fi
    kill -0 "$pid" 2>/dev/null || fail "watch exited before writing $expected"
    sleep 0.25
  done
  fail "timed out waiting for $expected in $path"
}

wait_for_rebuild() {
  local expected_count=$1 rebuild_count completed_count
  for _ in $(seq 1 "$(verification_watch_poll_iterations 200)"); do
    rebuild_count=$(grep -Fc 'Change detected; rebuilding' "$log_path" || true)
    completed_count=$(grep -Fc 'Build completed (Rust frontend)' "$log_path" || true)
    if ((rebuild_count >= expected_count && completed_count >= expected_count + 1)); then
      return 0
    fi
    kill -0 "$watch_pid" 2>/dev/null || fail 'watch process exited during rebuild'
    sleep 0.2
  done
  fail "watch rebuild timed out at event count $expected_count"
}

verification_run_stock_default() {
  local directory=$1
  local log=$2
  shift 2
  verification_run_stock_build "$directory" "build/stock/$(basename "$directory")" "$log" \
    "$dart_bin" "$pub_cache" build --delete-conflicting-outputs "$@"
}

verification_run_rust_default() {
  local directory=$1
  local log=$2
  shift 2
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$directory" worker_run_frontend \
    build --root "$directory" --dart "$dart_bin" "$@"
}

verification_bench_measure() {
  local label=$1
  shift
  local status=0
  if [[ -x /usr/bin/time && "$(type -t "$1" || true)" == file ]] && \
    /usr/bin/time -f '' true >/dev/null 2>&1; then
    /usr/bin/time -f "$label real=%e user=%U sys=%S maxrss_kb=%M" \
      "$@" >"$results_dir/$label.stdout" 2>"$results_dir/$label.stderr" || status=$?
  else
    TIMEFORMAT="$label real=%3R user=%3U sys=%3S maxrss_kb=unavailable"
    { time "$@"; } >"$results_dir/$label.stdout" 2>"$results_dir/$label.stderr" || status=$?
  fi
  if ((status != 0)); then
    cat "$results_dir/$label.stdout" "$results_dir/$label.stderr" >&2 || true
    return "$status"
  fi
  if [[ "${VERIFY_BENCH_FILTER_METRICS:-0}" == 1 ]]; then
    rg 'real=|maxrss_kb=' "$results_dir/$label.stderr" >>"$metrics_path" || \
      fail "timing output missing for $label"
    rg '^(Dart resolver metrics:|Dart metrics:|Rust (metrics|filesystem metrics|graph metrics|workspace metrics):)' \
      "$results_dir/$label.stderr" >>"$metrics_path" || true
  else
    cat "$results_dir/$label.stderr" >>"$metrics_path"
  fi
}

watch_smoke_init() {
  local label=$1
  local fixture_name=$2
  local prefix=$3
  watch_smoke_label=$label
  dart_bin=$(resolve_toolchain_dart)
  pub_cache=$(resolve_toolchain_pub_cache)
  fixture_dir="$repo_root/fixtures/$fixture_name"
  test_root=$(mktemp -d "${TMPDIR:-/tmp}/build-runner-accelerator-${prefix}-watch-root.XXXXXX")
  watch_dir="$test_root/fixtures/watch"
  results_dir=$(mktemp -d)
  pub_get_args=()
  if [[ "${PUB_GET_OFFLINE:-0}" == 1 ]]; then
    pub_get_args+=(--offline)
  fi
  log_path="$results_dir/watch.log"
  watch_pid=
  trap 'watch_smoke_cleanup $?' EXIT INT TERM
  [[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
  worker_ensure_frontend || fail 'Rust frontend build failed'
  mkdir -p "$watch_dir/lib"
  worker_attach "$test_root"
}

watch_smoke_cleanup() {
  local cleanup_status=$1
  worker_stop_process_group "${watch_pid:-}"
  verification_cleanup_dirs "$cleanup_status" "${test_root:-}" "${results_dir:-}"
}

watch_smoke_start() {
  verification_run_pub_get "$watch_dir" "pub-get/watch" "$dart_bin" "$pub_cache"     "${pub_get_args[@]}"
  worker_start_frontend_process_group "$log_path"     BUILD_RUNNER_ACCELERATOR_METRICS=1 PUB_CACHE="$pub_cache"     BUILD_RUNNER_ACCELERATOR_BIN="$BUILD_RUNNER_ACCELERATOR_BIN" --     watch --root "$watch_dir" --dart "$dart_bin" --interval-ms 200 "$@"
  watch_pid=$worker_last_pid
}

watch_smoke_wait_initial() {
  local rel all_present
  for _ in $(seq 1 "$(verification_watch_poll_iterations 200)"); do
    if grep -Fq 'Watching ' "$log_path"; then
      all_present=1
      for rel in "$@"; do
        if [[ ! -f "$watch_dir/$rel" ]]; then
          all_present=0
          break
        fi
      done
      if ((all_present == 1)); then
        return 0
      fi
    fi
    kill -0 "$watch_pid" 2>/dev/null || fail 'watch process exited during startup'
    sleep 0.2
  done
  fail 'watch startup timed out'
}

watch_smoke_assert_worker_retained() {
  local expected_rebuilds=${1:-}
  local target_log=${2:-$log_path}
  local starts_variants metrics_count final_metrics starts_total resets_total
  # The resident pool may scale out during the first build (--jobs defaults to
  # the CPU count); the invariant is that later builds never spawn again.
  if [[ -n "$expected_rebuilds" ]]; then
    metrics_count=$(grep -Fc 'Rust metrics:' "$target_log" || true)
    ((metrics_count >= expected_rebuilds + 1)) ||       fail "watch emitted only $metrics_count metrics lines"
  fi
  starts_variants=$(grep -o 'worker_starts_total=[0-9]*' "$target_log" | sort -u | wc -l || true)
  ((starts_variants == 1)) || fail 'watch did not retain the initial worker'
  if [[ -n "$expected_rebuilds" ]]; then
    final_metrics=$(grep -F 'Rust metrics:' "$target_log" | tail -n 1 || true)
    starts_total=$(grep -o 'worker_starts_total=[0-9]*' <<<"$final_metrics" | grep -o '[0-9]*')
    resets_total=$(grep -o 'worker_resets_total=[0-9]*' <<<"$final_metrics" | grep -o '[0-9]*')
    ((resets_total == starts_total * expected_rebuilds)) ||       fail 'watch did not reset the resident worker between builds'
  fi
}

paired_watch_init() {
  paired_watch_label=$1
  dart_bin=$(resolve_toolchain_dart)
  pub_cache=$(resolve_toolchain_pub_cache)
  fixture_dir=
  if [[ -n "$2" ]]; then
    fixture_dir="$repo_root/fixtures/$2"
  fi
  temporary_dir=$(mktemp -d)
  workspace_root="$temporary_dir/workspace"
  fixture_root="$workspace_root/fixtures"
  stock_dir="$fixture_root/stock"
  rust_dir="$fixture_root/rust"
  stock_log="$temporary_dir/stock-watch.log"
  rust_log="$temporary_dir/rust-watch.log"
  stock_pid=
  rust_pid=
  pub_get_args=()
  if [[ "${PUB_GET_OFFLINE:-0}" == 1 ]]; then
    pub_get_args+=(--offline)
  fi
  trap 'paired_watch_cleanup $?' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  [[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
  worker_ensure_frontend || fail 'Rust frontend build failed'
  mkdir -p "$fixture_root"
  worker_attach "$workspace_root"
}

paired_watch_bind() {
  paired_watch_label=$1
  workspace_root=$2
  stock_dir=$3
  rust_dir=$4
  stock_log=$5
  rust_log=$6
  stock_pid=
  rust_pid=
}

paired_watch_fail() {
  verification_paired_watch_fail "$paired_watch_label" "$workspace_root" \
    "$stock_log" "$stock_pid" "$rust_log" "$rust_pid" "$@"
}

paired_watch_stop() {
  worker_stop_process_group "$stock_pid"
  worker_stop_process_group "$rust_pid"
  stock_pid=
  rust_pid=
}

paired_watch_cleanup() {
  local cleanup_status=$1
  paired_watch_stop
  verification_cleanup_dirs "$cleanup_status" "${temporary_dir:-}"
}

paired_watch_start_stock() {
  worker_start_process_group_in_dir "$stock_dir" "$stock_log" \
    env PUB_CACHE="$pub_cache" \
    "$dart_bin" --suppress-analytics run build_runner watch "$@"
  stock_pid=$worker_last_pid
}

paired_watch_wait_stock_ready() {
  local marker=${1:-'Built with build_runner'}
  wait_for_text "$stock_log" "$marker" "$stock_pid"
}

paired_watch_start_rust() {
  local -a environment=(
    "PUB_CACHE=$pub_cache"
    "BUILD_RUNNER_ACCELERATOR_BIN=$BUILD_RUNNER_ACCELERATOR_BIN"
  )
  if [[ -v BUILD_RUNNER_ACCELERATOR_METRICS ]]; then
    environment+=("BUILD_RUNNER_ACCELERATOR_METRICS=$BUILD_RUNNER_ACCELERATOR_METRICS")
  fi
  worker_start_frontend_process_group "$rust_log" \
    "${environment[@]}" -- \
    watch --root "$rust_dir" --dart "$dart_bin" --interval-ms 200 "$@"
  rust_pid=$worker_last_pid
}

paired_watch_start() {
  paired_watch_start_stock --delete-conflicting-outputs
  paired_watch_start_rust "$@"
}

paired_watch_wait_outputs() {
  local rel
  for rel in "$@"; do
    wait_for_path "$stock_dir/$rel" "$stock_pid"
    wait_for_path "$rust_dir/$rel" "$rust_pid"
    assert_same_file "$stock_dir/$rel" "$rust_dir/$rel"
  done
}

paired_watch_wait_native_ready() {
  wait_for_text "$rust_log" "Watching $rust_dir (native filesystem events)" \
    "$rust_pid"
}

paired_watch_atomic_write() {
  local content=$1
  shift
  local path
  for path in "$@"; do
    printf '%b' "$content" >"$path.tmp"
    mv -- "$path.tmp" "$path"
  done
}
