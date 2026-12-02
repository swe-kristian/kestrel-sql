#!/usr/bin/env bash
# Reproduces the PostgreSQL plan comparison in docs/BENCHMARKS.md.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

cargo run --release --example tpch_plans -- 0.01 docs/plans/kestrel
cargo run --release --example tpch_export -- 0.01 /tmp/kestrel-tpch
python3 scripts/pg_compare.py
