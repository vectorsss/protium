#!/usr/bin/env bash
#
# Comprehensive DoNext benchmark. Runs the per-file compression comparison
# (csv.zst / protium default / protium optimized / avro+zstd / avro+deflate) over
# EVERY category × data-type CSV in the DoNext dataset and prints one combined
# table. Wraps scripts/donext_benchmark.sh (one row per file via DONEXT_TSV).
#
# Usage:
#   scripts/donext_benchmark_all.sh <dataset_dir> [max_rows]
#   scripts/donext_benchmark_all.sh --fetch-all    [max_rows]
#
#   <dataset_dir>  a local DoNext download — the dir containing H-Bahn/, Mobile/,
#                  static/ with their *_data.csv files.
#   --fetch-all    download every *_data.csv (~4.8 GB) from TU Dortmund's
#                  Dataverse into target/donext/full/ first, then benchmark.
#   max_rows       per-file row cap (default 100000; keeps optimize-schema fast).
#
# Requires: release protium (cargo build --release --features cli), zstd, and
#           optionally python3 + fastavro for the avro rows. CC BY 4.0 dataset:
#           https://doi.org/10.17877/TUDODATA-2026-T6MYPO
#
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BENCH="$ROOT/scripts/donext_benchmark.sh"

if [[ $# -lt 1 ]]; then
    awk 'NR==1{next} /^#/{sub(/^# ?/,""); print; next} {exit}' "${BASH_SOURCE[0]}"
    exit 2
fi

# --- resolve the dataset directory ---
if [[ "$1" == "--fetch-all" ]]; then
    shift
    MAX_ROWS="${1:-100000}"
    DIR="$ROOT/target/donext/full"
    "$ROOT/scripts/fetch-fixtures.sh" --donext "$DIR"
else
    DIR="$1"
    MAX_ROWS="${2:-100000}"
fi
[[ -d "$DIR" ]] || { echo "dataset dir not found: $DIR" >&2; exit 1; }

# --- discover the data CSVs (the *_data.csv files; skips static_locations etc.) ---
FILES=()
while IFS= read -r line; do FILES+=("$line"); done < <(find "$DIR" -type f -name '*_data.csv' | sort)
[[ ${#FILES[@]} -gt 0 ]] || { echo "no *_data.csv files under $DIR" >&2; exit 1; }

echo "Benchmarking ${#FILES[@]} files from $DIR (first $MAX_ROWS rows each)…" >&2

OUT="$ROOT/target/donext-benchmark-all.md"
mkdir -p "$ROOT/target"
{
    echo "# DoNext comprehensive benchmark"
    echo
    echo "Per-file compression, first $MAX_ROWS rows each. Sizes in bytes."
    echo "\`opt\` = protium optimized schema; \`def\` = protium default schema."
    echo
    echo "| file | rows | cols | raw | csv.zst | avro+zstd | protium-def | protium-opt | opt vs zst | opt vs avro |"
    echo "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
} > "$OUT"

for f in "${FILES[@]}"; do
    label="${f#"$DIR"/}"
    echo "  • $label" >&2
    # TSV fields: SRC NROWS NCOLS RAW ZST AV_DEFLATE AV_ZSTD HD HO RT
    line="$(DONEXT_TSV=1 "$BENCH" "$f" "$MAX_ROWS" ';')" || echo "    round-trip FAILED on $label" >&2
    IFS=$'\t' read -r _src nrows ncols raw zst _avd avz hd ho _rt <<<"$line"
    optvszst="$(awk "BEGIN{printf \"%+.0f%%\", (1-$ho/$zst)*100}")"
    if [[ "${avz:-0}" != "0" && -n "${avz:-}" ]]; then
        optvsavro="$(awk "BEGIN{printf \"%+.0f%%\", (1-$ho/$avz)*100}")"
        avzcol="$avz"
    else
        optvsavro="—"; avzcol="—"
    fi
    printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' \
        "$label" "$nrows" "$ncols" "$raw" "$zst" "$avzcol" "$hd" "$ho" "$optvszst" "$optvsavro" >> "$OUT"
done

echo >&2
cat "$OUT"
echo >&2
echo "Combined table written to $OUT" >&2
