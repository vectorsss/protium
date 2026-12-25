#!/usr/bin/env bash
#
# Download the public data that docs/PERFORMANCE.md was measured with. None of it is
# committed. docs/BENCHMARKS.md explains the measurements.
#
# Usage:
#   scripts/fetch-fixtures.sh                  ClickBench, 175 MB, to the root of the repository
#   scripts/fetch-fixtures.sh --donext <dir>   DoNext, all 11 tables, 4.8 GB, to <dir>
#   scripts/fetch-fixtures.sh --donext <dir> H-Bahn/cell_data.csv …    only these tables
#
# ClickBench: hits_1.parquet, 1 M rows x 105 columns of web analytics. It is also converted
# to hits_1.protium for the Arrow examples, if there is a release build of the CLI.
#
# DoNext: 5G/4G measurements of TU Dortmund, CC BY 4.0,
# https://doi.org/10.17877/TUDODATA-2026-T6MYPO
#
# Files that are already there and complete are kept. Requires curl.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# fetch <url> <file> <bytes>: an interrupted download never looks like a complete one.
fetch() {
    if [[ -f "$2" && "$(wc -c < "$2")" -eq "$3" ]]; then
        echo "✓ already there: $2" >&2
        return
    fi
    echo "Downloading $2 ($(($3 / 1000000)) MB)…" >&2
    mkdir -p "$(dirname "$2")"
    local progress=--progress-bar
    [[ -t 2 ]] || progress=-sS
    curl -fL "$progress" --retry 5 --retry-all-errors -o "$2.part" "$1"
    if [[ "$(wc -c < "$2.part")" -ne "$3" ]]; then
        echo "$2.part does not have the expected $3 bytes; was the source changed?" >&2
        exit 1
    fi
    mv "$2.part" "$2"
}

# Table, number of the file on data.tu-dortmund.de, bytes.
DONEXT="
H-Bahn/cell_data.csv 81633 100432048
H-Bahn/datarate_data.csv 81635 22417851
H-Bahn/iperf_data.csv 81634 22261436
H-Bahn/latency_data.csv 81631 440426239
H-Bahn/neighboring_data.csv 81632 112316449
Mobile/cell_data.csv 81638 455449414
Mobile/iperf_data.csv 81639 73580541
Mobile/latency_data.csv 81637 415230144
Mobile/neighboring_data.csv 81636 334455015
static/cell_data.csv 121033 1792642268
static/latency_data.csv 121031 1061527707
"

if [[ "${1:-}" == "--donext" ]]; then
    if [[ $# -lt 2 ]]; then
        echo "usage: $0 --donext <dir> [table …]" >&2
        exit 2
    fi
    dir="$2"
    shift 2
    for table in "$@"; do
        if ! grep -q "^$table " <<< "$DONEXT"; then
            echo "no table $table in DoNext" >&2
            exit 2
        fi
    done
    while read -r table id bytes; do
        [[ -z "$table" ]] && continue
        if [[ $# -eq 0 || " $* " == *" $table "* ]]; then
            fetch "https://data.tu-dortmund.de/api/access/datafile/$id" "$dir/$table" "$bytes"
        fi
    done <<< "$DONEXT"
    exit
elif [[ $# -gt 0 ]]; then
    echo "usage: $0 [--donext <dir> [table …]]" >&2
    exit 2
fi

fetch "https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_1.parquet" \
    "$ROOT/hits_1.parquet" 174965044

PROTIUM="${PROTIUM_BIN:-$ROOT/target/release/protium}"
if [[ -f "$ROOT/hits_1.protium" ]]; then
    echo "✓ already there: $ROOT/hits_1.protium"
elif [[ -x "$PROTIUM" ]]; then
    "$PROTIUM" convert "$ROOT/hits_1.parquet" -o "$ROOT/hits_1.protium"
else
    echo "No hits_1.protium, because there is no $PROTIUM."
    echo "Build it (cargo build --release --features cli) and run this again."
fi
