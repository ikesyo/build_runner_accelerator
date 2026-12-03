#!/usr/bin/env bash
set -euo pipefail

# Compare cross-package Pub workspace API-cutoff deferral and boundary
# settlement against cutoff-off and independent stock `build_runner build --workspace`.

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd -- "$script_dir/.." && pwd)

source "$script_dir/toolchain.sh"
source "$script_dir/worker.sh"
source "$script_dir/verification_support.sh"

dart_bin=$(resolve_toolchain_dart)
pub_cache=$(resolve_toolchain_pub_cache)

producer_pkg=ws_api_cutoff_producer
consumer_a_pkg=ws_api_cutoff_consumer_a
consumer_b_pkg=ws_api_cutoff_consumer_b
summary_builder="${producer_pkg}:summary"

temporary_dir=$(mktemp -d)
workspace_root="$temporary_dir/workspace"
fixture_root="$workspace_root/fixtures"
log_dir="$temporary_dir/logs"
mkdir -p "$log_dir" "$fixture_root"

cleanup() {
  local cleanup_status=$?
  verification_stop_active_command
  if ((cleanup_status != 0)) && [[ "${VERIFY_KEEP_TEMP_ON_FAILURE:-1}" != 0 ]]; then
    printf 'workspace-api-cutoff: retaining failure workspace: %s\n' "$temporary_dir" >&2
    return 0
  fi
  [[ -d "$temporary_dir" ]] || return 0
  find "$temporary_dir" -depth -type f -delete
  find "$temporary_dir" -depth -type l -delete
  find "$temporary_dir" -depth -type d -empty -delete
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  local message=$1
  shift
  printf 'workspace-api-cutoff: FAIL: %s\n' "$message" >&2
  local log
  for log in "$@"; do
    [[ -f "$log" ]] || continue
    printf '%s\n' "--- ${log##*/} (tail) ---" >&2
    tail -n 80 "$log" >&2 || true
  done
  exit 1
}

now_ms() {
  python3 -c 'import time; print(int(time.monotonic() * 1000))'
}

assert_contains() {
  local file=$1 expected=$2
  grep -Fq -- "$expected" "$file" \
    || fail "${file##*/} does not contain: $expected" "$file"
}

assert_not_contains() {
  local file=$1 unexpected=$2
  if grep -Fq -- "$unexpected" "$file"; then
    fail "${file##*/} unexpectedly contains: $unexpected" "$file"
  fi
}

assert_metrics_line() {
  local file=$1 stage=$2 fragment=$3 line
  line=$(grep -Fm1 -- "Rust cutoff metrics: stage=$stage builder=${summary_builder}" "$file") \
    || fail "${file##*/} has no stage=$stage cutoff metrics line" "$file"
  [[ "$line" == *"$fragment"* ]] \
    || fail "${file##*/} stage=$stage line lacks '$fragment': $line" "$file"
}

assert_dispatch() {
  local file=$1 builder=$2 expected=$3
  local prefix="Rust execution metrics: builder=${producer_pkg}:${builder} "
  if [[ "$expected" == 0 ]]; then
    if grep -Fq -- "$prefix" "$file"; then
      fail "${file##*/} unexpectedly dispatched $builder" "$file"
    fi
    return 0
  fi
  grep -Fxq -- "${prefix}dispatched=${expected} replay_dispatched=0" "$file" \
    || fail "${file##*/} expected $expected $builder dispatches (replay_dispatched=0)" "$file"
}

edit_all_lanes() {
  local rel_path=$1 old=$2 new=$3
  python3 - "$rel_path" "$old" "$new" "$stock_dir" "$off_dir" "$on_dir" <<'PYEOF' || fail "edit failed for $rel_path"
from pathlib import Path
import sys

rel_path, old, new = sys.argv[1], f"'{sys.argv[2]}'", f"'{sys.argv[3]}'"
for root in sys.argv[4:]:
    path = Path(root) / rel_path
    source = path.read_text()
    assert source.count(old) == 1, f"edit anchor {old} not found exactly once in {path}"
    path.write_text(source.replace(old, new))
PYEOF
}

[[ -x "$dart_bin" ]] || fail "Dart executable not found: $dart_bin"
worker_ensure_frontend || fail 'Rust frontend build failed'
worker_attach "$workspace_root" || fail 'unable to attach repository package'

template_dir="$temporary_dir/template"
GENERATED_PART=1 bash "$script_dir/generate_api_cutoff_fanout_fixture.sh" 3 \
  "$template_dir" >"$log_dir/generate.log" 2>&1 \
  || fail 'template fixture generation failed' "$log_dir/generate.log"

src_dir="$fixture_root/ws-src"
mkdir -p "$src_dir/producer/lib" "$src_dir/consumer_a/lib" "$src_dir/consumer_b/lib"

cat >"$src_dir/pubspec.yaml" <<'YAML'
name: ws_api_cutoff_root
publish_to: none

environment:
  sdk: ">=3.11.0 <4.0.0"

workspace:
  - producer
  - consumer_a
  - consumer_b

dev_dependencies:
  build_runner: 2.16.2
  build_runner_accelerator:
    path: ../..
YAML

cat >"$src_dir/producer/pubspec.yaml" <<YAML
name: ${producer_pkg}
publish_to: none
resolution: workspace

environment:
  sdk: ">=3.11.0 <4.0.0"

dependencies:
  analyzer: ">=13.3.0 <15.0.0"
  build: 4.0.11
YAML

cat >"$src_dir/producer/build.yaml" <<YAML
targets:
  \$default:
    builders:
      ${producer_pkg}:partgen:
        enabled: true
        generate_for:
          - lib/shared.dart
builders:
  summary:
    import: "package:${producer_pkg}/builder.dart"
    builder_factories:
      - summaryBuilder
    build_extensions:
      ".dart":
        - ".summary.txt"
    auto_apply: none
    build_to: source
  partgen:
    import: "package:${producer_pkg}/builder.dart"
    builder_factories:
      - partgenBuilder
    build_extensions:
      ".dart":
        - ".g.dart"
    auto_apply: none
    build_to: source
    runs_before:
      - ${producer_pkg}:summary
YAML

write_consumer_package() {
  local dir=$1 pkg_name=$2
  cat >"$dir/pubspec.yaml" <<YAML
name: ${pkg_name}
publish_to: none
resolution: workspace

environment:
  sdk: ">=3.11.0 <4.0.0"

dependencies:
  ${producer_pkg}:
    path: ../producer
YAML

  cat >"$dir/build.yaml" <<YAML
targets:
  \$default:
    builders:
      ${producer_pkg}:summary:
        enabled: true
        generate_for:
          - lib/consumer_*.dart
YAML
}

write_consumer_package "$src_dir/consumer_a" "$consumer_a_pkg"
write_consumer_package "$src_dir/consumer_b" "$consumer_b_pkg"

cp "$template_dir/lib/builder.dart" "$src_dir/producer/lib/builder.dart"
cp "$template_dir/lib/shared.dart" "$src_dir/producer/lib/shared.dart"
cp "$template_dir/lib/util.dart" "$src_dir/producer/lib/util.dart"

python3 - "$src_dir/producer/lib/builder.dart" "$template_dir/lib" "$src_dir" "$producer_pkg" <<'PYEOF' || fail 'fixture assembly failed'
from pathlib import Path
import sys

builder_path = Path(sys.argv[1])
template_lib = Path(sys.argv[2])
src_dir = Path(sys.argv[3])
producer_pkg = sys.argv[4]

source = builder_path.read_text()
write_anchor = "    await buildStep.writeAsString(\n      buildStep.inputId.changeExtension('.g.dart'),"
assert source.count(write_anchor) == 1, "writeAsString anchor not found"
source = source.replace(
    write_anchor,
    "    if (source.contains(\"'shared-missing'\")) {\n"
    "      return;\n"
    "    }\n"
    "    final method = source.contains(\"'shared-changed'\")\n"
    "        ? 'partUpdated'\n"
    "        : 'partGreeting';\n"
    + write_anchor,
)
method_anchor = "String partGreeting() => 'generated part';"
assert source.count(method_anchor) == 1, "partGreeting anchor not found"
builder_path.write_text(
    source.replace(method_anchor, "String $method() => 'generated part';")
)

consumer_targets = {
    "consumer_001.dart": src_dir / "consumer_a/lib/consumer_001.dart",
    "consumer_002.dart": src_dir / "consumer_a/lib/consumer_002.dart",
    "consumer_003.dart": src_dir / "consumer_b/lib/consumer_003.dart",
}
for name, destination in consumer_targets.items():
    content = (template_lib / name).read_text()
    content = content.replace("import 'shared.dart';", f"import 'package:{producer_pkg}/shared.dart';")
    content = content.replace("import 'util.dart';", f"import 'package:{producer_pkg}/util.dart';")
    assert f"package:{producer_pkg}/shared.dart" in content
    assert f"package:{producer_pkg}/util.dart" in content
    destination.write_text(content)
PYEOF

prepare_lane() {
  local lane=$1
  local directory="$fixture_root/ws-$lane"
  cp -R "$src_dir" "$directory"
  VERIFY_PUB_GET_LOG="$log_dir/pub-get-$lane.log" worker_pub_get "$directory" \
    || fail "pub get failed for $lane"
}

stock_dir="$fixture_root/ws-stock"
off_dir="$fixture_root/ws-off"
on_dir="$fixture_root/ws-on"
prepare_lane stock
prepare_lane off
prepare_lane on

run_rust() {
  local directory=$1 log=$2
  shift 2
  VERIFY_COMMAND_LOG="$log" VERIFY_WORKSPACE="$directory" \
    BUILD_RUNNER_ACCELERATOR_METRICS=1 worker_run_frontend build \
    --root "$directory" --dart "$dart_bin" --workspace --jobs 2 --force-jit "$@"
}

run_paired_case() {
  local case_name=$1 started
  started=$(now_ms)
  verification_run_stock_build "$stock_dir" "workspace-api-cutoff/stock/$case_name" \
    "$log_dir/${case_name}.stock.log" "$dart_bin" "$pub_cache" \
    build --workspace --force-jit || fail "$case_name stock build failed"
  last_stock_ms=$(($(now_ms) - started))

  started=$(now_ms)
  run_rust "$off_dir" "$log_dir/${case_name}.off.log" || fail "$case_name cutoff-off build failed"
  last_off_ms=$(($(now_ms) - started))

  started=$(now_ms)
  run_rust "$on_dir" "$log_dir/${case_name}.on.log" --api-cutoff "$summary_builder" \
    || fail "$case_name cutoff-on build failed"
  last_on_ms=$(($(now_ms) - started))
}

compare_lanes() {
  local part_state=$1
  local part_file="$on_dir/producer/lib/shared.g.dart"
  if [[ "$part_state" == present ]]; then
    [[ -f "$part_file" ]] || fail "missing generated part: $part_file"
  else
    [[ ! -e "$part_file" ]] || fail "unexpected generated part: $part_file"
  fi
  local lane_dir pkg
  for lane_dir in "$stock_dir" "$off_dir"; do
    for pkg in producer consumer_a consumer_b; do
      diff -r "$lane_dir/$pkg/lib" "$on_dir/$pkg/lib" \
        || fail "output mismatch in $pkg/lib: ${lane_dir##*/} vs ${on_dir##*/}"
    done
  done
}

summary_files=(
  consumer_a/lib/consumer_001.summary.txt
  consumer_a/lib/consumer_002.summary.txt
  consumer_b/lib/consumer_003.summary.txt
)

# case | off_p | off_s | on_p | on_s | boundary(w,c,m) | part | summary_has | summary_lacks
cases=(
  "clean|1|3|1|3|-|present|package:${producer_pkg}/shared.dart: _SharedParts [partGreeting]|"
  "noop|0|0|0|0|-|present|package:${producer_pkg}/shared.dart: _SharedParts [partGreeting]|"
  "identical|1|3|1|0|3,0,0|present|package:${producer_pkg}/shared.dart: _SharedParts [partGreeting]|"
  "broad|1|3|1|0|3,0,0|present|package:${producer_pkg}/shared.dart: _SharedParts [partGreeting]|"
  "changed|1|3|1|3|0,3,0|present|package:${producer_pkg}/shared.dart: _SharedParts [partUpdated]|_SharedParts [partGreeting]"
  "missing|1|3|1|3|0,0,3|missing|package:${producer_pkg}/shared.dart: Shared [|_SharedParts"
)

summary_rows=()
for spec in "${cases[@]}"; do
  IFS='|' read -r case_name off_p off_s on_p on_s boundary part_state summary_has summary_lacks <<<"$spec"
  case "$case_name" in
    identical) edit_all_lanes producer/lib/shared.dart shared-v1 shared-v2 ;;
    broad)
      edit_all_lanes producer/lib/shared.dart shared-v2 shared-v3
      edit_all_lanes producer/lib/util.dart util-v1 util-v2
      ;;
    changed) edit_all_lanes producer/lib/shared.dart shared-v3 shared-changed ;;
    missing) edit_all_lanes producer/lib/shared.dart shared-changed shared-missing ;;
  esac

  run_paired_case "$case_name"
  off_log="$log_dir/${case_name}.off.log"
  on_log="$log_dir/${case_name}.on.log"

  case "$case_name" in
    clean) assert_contains "$on_log" 'Rust frontend: 4 build action(s)' ;;
    noop)
      assert_contains "$off_log" 'No work to do (Rust frontend)'
      assert_contains "$on_log" 'No work to do (Rust frontend)'
      ;;
    identical|broad)
      assert_contains "$on_log" 'worker_starts_total=1 worker_initializes_total=1'
      ;;
    changed) assert_contains "$on_dir/producer/lib/shared.g.dart" "String partUpdated() => 'generated part';" ;;
    missing) assert_contains "$on_dir/producer/lib/shared.dart" "part 'shared.g.dart';" ;;
  esac

  assert_dispatch "$off_log" partgen "$off_p"
  assert_dispatch "$off_log" summary "$off_s"
  assert_dispatch "$on_log" partgen "$on_p"
  assert_dispatch "$on_log" summary "$on_s"

  boundary_summary='-'
  if [[ "$boundary" != '-' ]]; then
    IFS=',' read -r waived changed missing <<<"$boundary"
    assert_metrics_line "$on_log" assess 'candidates=3'
    assert_metrics_line "$on_log" evaluate 'deferred=3'
    assert_metrics_line "$on_log" boundary \
      "waived_identical=${waived} ran_changed_bytes=${changed} ran_missing_outcome=${missing} ran_other_dirty=0"
    [[ "$(grep -Fc -- "Rust cutoff metrics: stage=boundary builder=${summary_builder} " "$on_log")" == 1 ]] \
      || fail "$case_name emitted stage=boundary more than once" "$on_log"
    boundary_summary="deferred:3,waived_identical:${waived},ran_changed_bytes:${changed},ran_missing_outcome:${missing}"
  fi

  for summary_file in "${summary_files[@]}"; do
    [[ -z "$summary_has" ]] || assert_contains "$on_dir/$summary_file" "$summary_has"
    [[ -z "$summary_lacks" ]] || assert_not_contains "$on_dir/$summary_file" "$summary_lacks"
  done
  compare_lanes "$part_state"

  summary_rows+=(
    "case=${case_name} stock_ms=${last_stock_ms} off_ms=${last_off_ms} on_ms=${last_on_ms} off_dispatch=partgen:${off_p},summary:${off_s} on_dispatch=partgen:${on_p},summary:${on_s} boundary=${boundary_summary} bytes=identical"
  )
done

printf 'workspace-api-cutoff: summary (jobs=2 producer=%s consumers=%s(2)+%s(1))\n' \
  "$producer_pkg" "$consumer_a_pkg" "$consumer_b_pkg"
printf '  %s\n' "${summary_rows[@]}"
printf 'workspace-api-cutoff: PASS cases=%s\n' "${#summary_rows[@]}"
