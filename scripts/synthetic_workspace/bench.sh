#!/usr/bin/env bash
# Benchmark runner for the synthetic workspace project.
#
# Usage (run at the generated project root):
#   ./bench.sh stock            # stock build_runner only
#   ./bench.sh acc              # build_runner_accelerator only
#   ./bench.sh both             # alternate stock / acc rounds and compare outputs
#
# Environment variables:
#   ROUNDS=1             number of alternating rounds (for `both`)
#   INCR=3               incremental edit/revert cycles (2 builds per cycle)
#   ACC_ARGS=""          extra arguments for the accelerator
#                        (e.g. "--api-cutoff mockito:mockBuilder")
#   COLD=0               set to 1 to also delete ~/.cache/build_runner_accelerator
#                        before a clean build
#   BUILD_RUNNER_ACCELERATOR_BIN and friends are passed through to the
#   accelerator as usual.
#
# Case names match the synthetic_app bench: clean, no-op-N, comment-N
# (append a comment to the target file) and comment-revert-N (restore it).
# Results: bench_out/times.tsv (name, seconds, exit code) and
# bench_out/*.sha (SHA-256 of the generated files).
set -u
cd "$(dirname "$0")"
MODE=${1:-both}
ROUNDS=${ROUNDS:-1}
INCR=${INCR:-3}
ACC_ARGS=${ACC_ARGS:-}
COLD=${COLD:-0}
OUT=bench_out
mkdir -p "$OUT"
TARGET=$(python3 -c 'import json;print(json.load(open("synth_meta.json"))["target"])')
mapfile -t MEMBERS < <(python3 - <<'PY'
import re
s = open('pubspec.yaml').read()
block = s.split('workspace:', 1)[1].split('\n\n', 1)[0]
for m in re.findall(r'^\s*-\s*(\S+)', block, re.M):
    print(m)
PY
)

gen_files() {
  for m in "${MEMBERS[@]}"; do
    [ "$m" = packages/api_proto ] && continue
    find "$m" -path '*/.dart_tool' -prune -o -type f \( -name '*.g.dart' -o -name '*.freezed.dart' -o -name '*.mocks.dart' -o -name '*.jsons.dart' \) -print
  done | sort
}
clean() {
  gen_files | xargs -r rm -f
  rm -rf .dart_tool/build .dart_tool/build_runner_accelerator
  for m in "${MEMBERS[@]}"; do rm -rf "$m/.dart_tool/build" "$m/.dart_tool/build_runner_accelerator"; done
  [ "$COLD" = 1 ] && rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/build_runner_accelerator"
  return 0
}
snapshot() { gen_files | xargs -r sha256sum > "$OUT/$1.sha"; wc -l < "$OUT/$1.sha"; }
timed() {
  local name=$1; shift
  local t0 t1 rc
  t0=$(date +%s.%N); "$@" > "$OUT/$name.log" 2>&1; rc=$?; t1=$(date +%s.%N)
  printf '%s\t%.2f\trc=%s\n' "$name" "$(echo "$t1 - $t0" | bc)" "$rc" | tee -a "$OUT/times.tsv"
  return $rc
}
cmd_for() {
  case $1 in
    stock) echo "dart run build_runner build --workspace" ;;
    acc) echo "dart run build_runner_accelerator build --workspace $ACC_ARGS" ;;
  esac
}
round() {
  local who=$1 r=$2 c
  c=$(cmd_for "$who")
  clean
  timed "${who}_${r}_clean" $c || { echo "build failed: see $OUT/${who}_${r}_clean.log"; return 1; }
  echo "  generated: $(snapshot "${who}_${r}_clean") files"
  timed "${who}_${r}_no-op-1" $c
  timed "${who}_${r}_no-op-2" $c
  cp "$TARGET" "$OUT/target.orig"
  for i in $(seq 1 "$INCR"); do
    echo '// bench edit' >> "$TARGET"; timed "${who}_${r}_comment-$i" $c
    cp "$OUT/target.orig" "$TARGET"; timed "${who}_${r}_comment-revert-$i" $c
  done
  snapshot "${who}_${r}_final" > /dev/null
}

dart pub get > "$OUT/pub_get.log" 2>&1 || { tail -20 "$OUT/pub_get.log"; exit 1; }
case $MODE in
  stock) round stock 1 ;;
  acc) round acc 1 ;;
  both)
    for r in $(seq 1 "$ROUNDS"); do round stock "$r" && round acc "$r"; done
    for r in $(seq 1 "$ROUNDS"); do
      for k in clean final; do
        d=$(diff "$OUT/stock_${r}_$k.sha" "$OUT/acc_${r}_$k.sha" | grep -c '^[<>]')
        echo "round $r $k: generated output diff between stock and acc: $d lines"
      done
    done
    ;;
  *) echo "usage: $0 [stock|acc|both]"; exit 2 ;;
esac
