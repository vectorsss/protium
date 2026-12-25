#!/usr/bin/env bash
#
# Download the public data that docs/PERFORMANCE.md was measured with. Two small tables are in
# data/ already, the rest is not committed. docs/BENCHMARKS.md explains the measurements.
#
# Usage:
#   scripts/fetch-fixtures.sh                  ClickBench, 175 MB, to the root of the repository
#   scripts/fetch-fixtures.sh --donext <dir>   DoNext, all 11 tables, 4.8 GB, to <dir>
#   scripts/fetch-fixtures.sh --donext <dir> H-Bahn/cell_data.csv …    only these tables
#   scripts/fetch-fixtures.sh --drive-tests <dir>    other 4G/5G tables, 806 MB, to <dir>
#
# ClickBench: hits_1.parquet, 1 M rows x 105 columns of web analytics. It is also converted
# to hits_1.protium for the Arrow examples, if there is a release build of the CLI.
#
# DoNext: 5G/4G measurements of TU Dortmund, CC BY 4.0,
# https://doi.org/10.17877/TUDODATA-2026-T6MYPO. Mobile/iperf and Mobile/neighboring are those
# of version 1 of the dataset. Version 2 has other files for them.
#
# Drive tests, https://creativecommons.org/licenses/by/4.0/ unless it says otherwise:
#   Vienna     TU Wien, https://doi.org/10.5281/zenodo.21372657
#   Salzburg   Salzburg Research, https://github.com/mherlich/wireless-data-set, Apache-2.0
#   ns-3       simulated, University College Cork, https://doi.org/10.5281/zenodo.1219679
#
# Every file must have the SHA-256 that is written here. Files that are already there and have it
# are kept. Requires curl, sha256sum or shasum, and unzip for the drive tests.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

sha256() {
    if command -v sha256sum > /dev/null; then
        sha256sum < "$1"
    else
        shasum -a 256 < "$1"
    fi | cut -d ' ' -f 1
}

# complete <file> <bytes> <SHA-256>. The size is quicker to compare.
complete() {
    [[ -f "$1" && "$(wc -c < "$1")" -eq "$2" && "$(sha256 "$1")" == "$3" ]]
}

# fetch <url> <file> <bytes> <SHA-256>: only a complete download gets its name.
fetch() {
    if complete "$2" "$3" "$4"; then
        echo "✓ already there: $2" >&2
        return
    fi
    echo "Downloading $2 ($(($3 / 1000000)) MB)…" >&2
    mkdir -p "$(dirname "$2")"
    local progress=--progress-bar
    [[ -t 2 ]] || progress=-sS
    curl -fL "$progress" --retry 5 --retry-all-errors -o "$2.part" "$1"
    if ! complete "$2.part" "$3" "$4"; then
        echo "$2.part is not the expected file ($3 bytes, SHA-256 $4); was the source changed?" >&2
        exit 1
    fi
    mv "$2.part" "$2"
}

# Table, number of the file on data.tu-dortmund.de, bytes, SHA-256.
DONEXT="
H-Bahn/cell_data.csv 81633 100432048 af8f0a2649644ae50e36a728a79f77c3d9e4041763ebf90e12d76f2fc6621808
H-Bahn/datarate_data.csv 81635 22417851 38466155bb137d15702508d5ec923bced26e09cf4fce6c65bc2ebb0237272d37
H-Bahn/iperf_data.csv 81634 22261436 fe4e114d2f65a11a01ed7957ce92d6fad31955cb69dec765f762c40f8e11f70c
H-Bahn/latency_data.csv 81631 440426239 2e579876c1701ba44f2727e57a90e05a3804f13182e7f6fbdb5c884dc981316a
H-Bahn/neighboring_data.csv 81632 112316449 1e5d9e35c1b82433acff69ddce53c262c64e8068be66320176949c890376e54f
Mobile/cell_data.csv 81638 455449414 73af3416395348367342e7209329441f7fdfbde8de675cdbcd44076e287f6253
Mobile/iperf_data.csv 81639 73580541 630d8e9af3a197ef959016103a5356f469bdf8ec20829764e165c82187a7c95f
Mobile/latency_data.csv 81637 415230144 0c5f75c5719c1b3ccb7a249b631ce7e891de003e02e712f473c97d84f7af6a8b
Mobile/neighboring_data.csv 81636 334455015 64aa5b49a474b7d04e5a3fdb817407b60c95f97987766a3d3f7f7a2dbe4b7dcd
static/cell_data.csv 121033 1792642268 ef6e201f06b178ad47d72dc49343c4fa5846d4e88e619608887737716455eefc
static/latency_data.csv 121031 1061527707 f9868834484721a50c5aef9bac7a9be97f7f1d5be7f94bf1c790006c7ea270c3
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
    while read -r table id bytes sum; do
        [[ -z "$table" ]] && continue
        if [[ $# -eq 0 || " $* " == *" $table "* ]]; then
            fetch "https://data.tu-dortmund.de/api/access/datafile/$id" "$dir/$table" "$bytes" "$sum"
        fi
    done <<< "$DONEXT"
    exit
elif [[ "${1:-}" == "--drive-tests" && $# -eq 2 ]]; then
    dir="$2"
    fetch "https://zenodo.org/api/records/21372657/files/Vienna-full-4G-5G-dataset-v1.0.5.zip/content" \
        "$dir/vienna.zip" 754313354 4b2814584b2194c22b7ec1fc8323e883ee81b144f1dac18721ea34804ae6f23f
    fetch "https://raw.githubusercontent.com/mherlich/wireless-data-set/4440c7efbb17b2d91c90b712f09381e1933c60e9/SRFG-v1.csv" \
        "$dir/SRFG-v1.csv" 46993726 0dad68b122e4625feeec5506de80b8f37b73755f5ae33f4bffa32e40da3825b7
    fetch "https://zenodo.org/api/records/1219679/files/ns3_dataset.zip/content" \
        "$dir/ucc-ns3.zip" 4218482 9cdbcdfdc72c3a68c910809dae4482faad281f1c85c20ca4b52af0c3286d2dbf
    unzip -qo "$dir/vienna.zip" "*/phone/*.csv" "*/scanner/*.csv" -d "$dir"
    unzip -qo "$dir/ucc-ns3.zip" "sampling_interval/250ms/*" -d "$dir/ucc-ns3"
    exit
elif [[ $# -gt 0 ]]; then
    echo "usage: $0 [--donext <dir> [table …] | --drive-tests <dir>]" >&2
    exit 2
fi

fetch "https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_1.parquet" \
    "$ROOT/hits_1.parquet" 174965044 04f5af123af25d9a6e65584b8fd166fb9b651da11c777ed51379a79bcd52bee3

PROTIUM="${PROTIUM_BIN:-$ROOT/target/release/protium}"
if [[ -f "$ROOT/hits_1.protium" ]]; then
    echo "✓ already there: $ROOT/hits_1.protium"
elif [[ -x "$PROTIUM" ]]; then
    "$PROTIUM" convert "$ROOT/hits_1.parquet" -o "$ROOT/hits_1.protium"
else
    echo "No hits_1.protium, because there is no $PROTIUM."
    echo "Build it (cargo build --release --features cli) and run this again."
fi
