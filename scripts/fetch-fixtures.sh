#!/usr/bin/env bash
#
# Fetch the optional benchmark / example fixtures. None of these are committed
# (they are gitignored: *.parquet, *.protium), so this script lets anyone reproduce
# the ClickBench numbers and run the Arrow examples against real data.
#
#   hits_1.parquet  ClickBench partition #1 (~1M rows × 105 cols), public.
#   hits_1.protium       the above converted to Protium — used by the arrow examples
#                   and by PROTIUM_PARQUET_PATH-gated tests / reports.
#
# The DoNext 5G/4G real-data set is NOT fetched here (it is ~4.5 GB, CC BY 4.0).
# See scripts/donext_benchmark.sh and the DOI printed at the end.
#
# Usage:
#   scripts/fetch-fixtures.sh
#
# Requires: curl. The .protium conversion additionally needs a release `protium`
# binary (cargo build --release --features cli); if absent it is skipped with
# instructions.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PARQUET_URL="https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_1.parquet"
PARQUET="$ROOT/hits_1.parquet"
OUT="$ROOT/hits_1.protium"

# --- 1. hits_1.parquet (ClickBench, public) ---
if [[ -f "$PARQUET" ]]; then
    echo "✓ hits_1.parquet already present"
else
    echo "Downloading ClickBench hits_1.parquet (~public dataset, large)…"
    echo "  $PARQUET_URL"
    curl -fL --progress-bar -o "$PARQUET" "$PARQUET_URL"
    echo "✓ wrote $PARQUET"
fi

# --- 2. hits_1.protium (convert via the CLI) ---
PROTIUM="${PROTIUM_BIN:-$ROOT/target/release/protium}"
if [[ -f "${OUT}" ]]; then
    echo "✓ hits_1.protium already present"
elif [[ -x "$PROTIUM" ]]; then
    echo "Converting hits_1.parquet → hits_1.protium…"
    "$PROTIUM" convert "$PARQUET" -o "${OUT}"
    echo "✓ wrote ${OUT}"
else
    echo "• protium binary not found at $PROTIUM — skipping .protium conversion."
    echo "  Build it then re-run:  cargo build --release --features cli"
    echo "  (or set PROTIUM_BIN=/path/to/protium)"
fi

echo
echo "ClickBench-gated tests/reports can now use:"
echo "  PROTIUM_PARQUET_PATH=$PARQUET cargo test --release -- --nocapture"
echo
echo "Second, optional fixture — DoNext 5G/4G real-data benchmark (NOT fetched"
echo "here; ~4.5 GB, CC BY 4.0):"
echo "  https://doi.org/10.17877/TUDODATA-2026-T6MYPO"
echo "  then: scripts/donext_benchmark.sh /path/to/DoNext/H-Bahn/cell_data.csv 100000 ';'"
