#!/usr/bin/env bash
# Reproducible multi-core (4-16 CPU) validation runner for adaptive-v2.
# Run from the repository root:
#   bash scripts/run_adaptive_v2_multicore.sh [output_dir_name]
set -euo pipefail

REPO_ROOT="$(pwd)"
CPUS="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)"
HOST_TAG="${1:-$(uname -s | tr '[:upper:]' '[:lower:]')-$(uname -m)-${CPUS}cpu}"
OUT_DIR="${REPO_ROOT}/docs/benchmarks/process-pool/${HOST_TAG}"
mkdir -p "$(dirname "$OUT_DIR")"
mkdir "$OUT_DIR"
export BUILD_RUNNER_ACCELERATOR_ANALYSIS_PREWARM=0

# Choose default jobs and sweep automatically from available CPUs.
if [ "${CPUS}" -ge 16 ]; then
  DEFAULT_JOBS="${POOL_VALIDATION_JOBS:-8}"
  JOBS_SWEEP="${POOL_VALIDATION_JOBS_SWEEP:-1,2,4,8,16}"
elif [ "${CPUS}" -ge 8 ]; then
  DEFAULT_JOBS="${POOL_VALIDATION_JOBS:-8}"
  JOBS_SWEEP="${POOL_VALIDATION_JOBS_SWEEP:-1,2,4,8}"
else
  DEFAULT_JOBS="${POOL_VALIDATION_JOBS:-4}"
  JOBS_SWEEP="${POOL_VALIDATION_JOBS_SWEEP:-1,2,4,8}"
fi

echo "==> Host: ${HOST_TAG} (CPUs=${CPUS}, DEFAULT_JOBS=${DEFAULT_JOBS}, JOBS_SWEEP=${JOBS_SWEEP})"
echo "==> Output: ${OUT_DIR}"

# 1. Record environment snapshot
{
  echo "date=$(date -u +%FT%TZ)"
  echo "uname=$(uname -smr)"
  echo "cpus=${CPUS}"
  echo "default_jobs=${DEFAULT_JOBS}"
  echo "jobs_sweep=${JOBS_SWEEP}"
  echo "rustc=$(rustc --version)"
  echo "cargo=$(cargo --version)"
  echo "dart=$(dart --version 2>&1)"
  if command -v lscpu >/dev/null 2>&1; then
    echo "--- lscpu ---"
    cat /sys/fs/cgroup/cpu.max 2>/dev/null || true
    lscpu
  elif command -v sysctl >/dev/null 2>&1; then
    echo "--- sysctl ---"
    sysctl -n machdep.cpu.brand_string hw.physicalcpu hw.logicalcpu hw.memsize 2>/dev/null || true
  fi
} > "${OUT_DIR}/environment.txt"

python3 -c "import numpy as np; np.percentile([0], 95, method='inverted_cdf')"

# 2. Build release binary (same binary used for off and adaptive-v2)
cargo build --release --locked --manifest-path rust/Cargo.toml
CANDIDATE="${REPO_ROOT}/rust/target/release/build_runner_accelerator"
export BASELINE="${BASELINE:-${CANDIDATE}}"
export POOL_VALIDATION_OUT="${OUT_DIR}"
export POOL_VALIDATION_JOBS="${DEFAULT_JOBS}"
export POOL_VALIDATION_JOBS_SWEEP="${JOBS_SWEEP}"

# 3. Prewarm all fixtures once (excluded from benchmark timing)
python3 scripts/process_pool.py prepare
python3 scripts/pool_validation_v2.py prepare-skew

# 4. Run full randomized off vs adaptive-v2 suite
python3 scripts/pool_validation_v2.py diag json10 jobs other skew scale watch_short watch_long
python3 scripts/pool_validation_v2.py incremental

# 5. Generate paired block bootstrap summary
python3 scripts/summarize_pool_validation_v2.py | tee "${OUT_DIR}/v2_summary_report.txt"

PYTHONPATH=scripts python3 -c "import pool_validation_v2; pool_validation_v2.check()" | grep -E "identical$|recovery passed$" > "$OUT_DIR/stock.txt"

echo "==> Completed. Results saved under ${OUT_DIR}"
