#!/usr/bin/env bash
# Reproduces the cube-db benchmark. It builds, generates the sample dataset, runs the latency and
# throughput suite and (if DuckDB is installed for Python) runs the same queries on DuckDB.
#
#   bench/run.sh                 # 10M orders (default)
#   ROWS=1000000 bench/run.sh    # smaller dataset
#   PYTHON=/path/to/python bench/run.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ROWS="${ROWS:-10000000}"
DATA="${DATA:-$ROOT/sample}"
ITERATIONS="${ITERATIONS:-20}"
DURATION="${DURATION:-4}"
PYTHON="${PYTHON:-python3}"
OUT="$ROOT/bench/results"
mkdir -p "$OUT"
STAMP="$(date +%Y%m%d-%H%M%S)"

cd "$ROOT"
echo "==> Building (release)"
cargo build --release --quiet

if [[ ! -f "$DATA/orders.csv" ]] || [[ "$(($(wc -l < "$DATA/orders.csv") - 1))" != "$ROWS" ]]; then
  echo "==> Generating $ROWS orders into $DATA"
  ./target/release/cube-db sample --rows "$ROWS" --out "$DATA"
fi

echo "==> Machine: $(uname -sm), $(sysctl -n machdep.cpu.brand_string 2>/dev/null || grep -m1 'model name' /proc/cpuinfo | cut -d: -f2), $(getconf _NPROCESSORS_ONLN) cores"

echo "==> Loading (first run builds the binary cache)"
./target/release/cube-db ingest -m "$DATA/model.yml" | grep "^loaded"

echo "==> cube-db bench"
./target/release/cube-db bench -m "$DATA/model.yml" --iterations "$ITERATIONS" --duration "$DURATION" \
  | tee "$OUT/cube-db-$STAMP.txt"

if "$PYTHON" -c 'import duckdb' 2>/dev/null; then
  echo "==> DuckDB comparison"
  "$PYTHON" bench/duckdb_compare.py "$DATA" | tee "$OUT/duckdb-$STAMP.txt"
else
  echo "==> Skipping DuckDB comparison (install with: $PYTHON -m pip install duckdb)"
fi

echo "==> Results saved in $OUT"
