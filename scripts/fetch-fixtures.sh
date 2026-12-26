#!/usr/bin/env bash
#
# Download the public data that docs/PERFORMANCE.md was measured with. Two small tables are in
# data/ already. docs/BENCHMARKS.md explains the measurements.
#
# Usage:
#   scripts/fetch-fixtures.sh                  ClickBench, 175 MB, to the root of the repository
#   scripts/fetch-fixtures.sh --donext <dir>   DoNext, all 11 tables, to <dir>: downloads 388 MB,
#                                              which are 4.8 GB unpacked
#   scripts/fetch-fixtures.sh --donext <dir> H-Bahn/cell_data.csv …    only these tables
#   scripts/fetch-fixtures.sh --drive-tests <dir>    eight other 4G/5G tables, 47 MB, to <dir>
#
# ClickBench: hits_1.parquet, 1 M rows x 105 columns of web analytics. It is also converted
# to hits_1.protium for the Arrow examples, if there is a release build of the CLI.
#
# DoNext: 5G/4G measurements of TU Dortmund, CC BY 4.0,
# https://doi.org/10.17877/TUDODATA-2026-T6MYPO, version 2.
#
# DoNext and the drive tests come from https://github.com/protium-data/benchmark-data, which names their
# authors and licenses. To take them from a clone of that repository, set
# PROTIUM_DATA=file:///path/to/benchmark-data.
#
# Every file must have the SHA-256 that is written here. Files that are already there and have it
# are kept. Requires curl, sha256sum or shasum, and zstd for DoNext.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DATA="${PROTIUM_DATA:-https://raw.githubusercontent.com/protium-data/benchmark-data/main}"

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

# download <url> <file>
download() {
    local progress=--progress-bar
    [[ -t 2 ]] || progress=-sS
    curl -fL "$progress" --retry 5 --retry-all-errors -o "$2" "$1"
}

# fetch <url> <file> <bytes> <SHA-256> [pieces]: only a complete file gets its name. With a number
# of pieces, they are at <url>.1.zst, <url>.2.zst, …, and the file is what they contain.
fetch() {
    if complete "$2" "$3" "$4"; then
        echo "✓ already there: $2" >&2
        return
    fi
    mkdir -p "$(dirname "$2")"
    if [[ -z "${5:-}" ]]; then
        echo "Downloading $2 ($(($3 / 1000000)) MB)…" >&2
        download "$1" "$2.part"
    else
        echo "Downloading and unpacking $2 ($(($3 / 1000000)) MB unpacked)…" >&2
        : > "$2.part"
        for ((piece = 1; piece <= $5; piece++)); do
            download "$1.$piece.zst" "$2.zst.part"
            zstd -dcq "$2.zst.part" >> "$2.part"
        done
        rm "$2.zst.part"
    fi
    if ! complete "$2.part" "$3" "$4"; then
        echo "$2.part is not the expected file ($3 bytes, SHA-256 $4); was the source changed?" >&2
        exit 1
    fi
    mv "$2.part" "$2"
}

# Table, number of pieces, bytes, SHA-256.
DONEXT="
H-Bahn/cell_data.csv 1 100432048 af8f0a2649644ae50e36a728a79f77c3d9e4041763ebf90e12d76f2fc6621808
H-Bahn/datarate_data.csv 1 22417851 38466155bb137d15702508d5ec923bced26e09cf4fce6c65bc2ebb0237272d37
H-Bahn/iperf_data.csv 1 22261436 fe4e114d2f65a11a01ed7957ce92d6fad31955cb69dec765f762c40f8e11f70c
H-Bahn/latency_data.csv 2 440426239 2e579876c1701ba44f2727e57a90e05a3804f13182e7f6fbdb5c884dc981316a
H-Bahn/neighboring_data.csv 1 112316449 1e5d9e35c1b82433acff69ddce53c262c64e8068be66320176949c890376e54f
Mobile/cell_data.csv 2 455449414 73af3416395348367342e7209329441f7fdfbde8de675cdbcd44076e287f6253
Mobile/iperf_data.csv 1 84513700 bb9b3e464650410d65dfc7d780a2c8ffcba045653c69546f4d999b24da32cbac
Mobile/latency_data.csv 2 415230144 0c5f75c5719c1b3ccb7a249b631ce7e891de003e02e712f473c97d84f7af6a8b
Mobile/neighboring_data.csv 1 256502529 7dc02b62d866c9b127daaa9120bf03b419869e663ee134d8c75eedf7568f2268
static/cell_data.csv 7 1792642268 ef6e201f06b178ad47d72dc49343c4fa5846d4e88e619608887737716455eefc
static/latency_data.csv 4 1061527707 f9868834484721a50c5aef9bac7a9be97f7f1d5be7f94bf1c790006c7ea270c3
"

# File, bytes, SHA-256.
DRIVE_TESTS="
dtu-4g.csv.zst 548535 70c7bb85dda20249e204d82841ed0719f6c66edad686c4f426575f42aba38523
salzburg-4g.csv.zst 5954723 f3ac4f1463c982b59927af4354968a31c86db4a952d842270fdf235ff82cb37c
ucc-4g.tar.zst 1548465 995cc266a52544d88758a1a714ac7b32231b054bd0213467aae99eaa748b160b
ucc-simulated-4g.tar.zst 2507410 1713b284cf74a77f908e45f9c4992cb4440d61bdf055db69158b7d4fcf522173
vienna-phone-4g.csv.zst 11625877 b40692b7791f7c522ea4b570030bd8c2c106b7e83b37d01129216974452355b7
vienna-phone-5g.csv.zst 1893288 ce24015124bd7b0d20cd429c9e79a5579c40ead91eeb2d709e997fa212dc75fd
vienna-scanner-4g.csv.zst 7757456 245897afc5bf920d366b36e843e8befe86a59915aab5fd1e9cf8425818e30a0f
vienna-scanner-5g.csv.zst 14948909 492e54e5d17ef08e5ae8cc58514437e44d88f2d1db5206649b2b966211ececc0
"

if [[ "${1:-}" == "--donext" ]]; then
    if [[ $# -lt 2 ]]; then
        echo "usage: $0 --donext <dir> [table …]" >&2
        exit 2
    fi
    if ! command -v zstd > /dev/null; then
        echo "zstd is needed to unpack DoNext" >&2
        exit 1
    fi
    dir="$2"
    shift 2
    for table in "$@"; do
        if ! grep -q "^$table " <<< "$DONEXT"; then
            echo "no table $table in DoNext" >&2
            exit 2
        fi
    done
    while read -r table pieces bytes sum; do
        [[ -z "$table" ]] && continue
        if [[ $# -eq 0 || " $* " == *" $table "* ]]; then
            fetch "$DATA/donext-v2/$table" "$dir/$table" "$bytes" "$sum" "$pieces"
        fi
    done <<< "$DONEXT"
    exit
elif [[ "${1:-}" == "--drive-tests" && $# -eq 2 ]]; then
    while read -r file bytes sum; do
        [[ -z "$file" ]] && continue
        fetch "$DATA/drive-tests/$file" "$2/$file" "$bytes" "$sum"
    done <<< "$DRIVE_TESTS"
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
