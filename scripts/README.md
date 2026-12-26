# scripts/

Reproducible benchmark tooling. Not part of the published crate (excluded
from `cargo publish`).

The guide to all measurements is [`../docs/BENCHMARKS.md`](../docs/BENCHMARKS.md). This page
describes the single scripts. `pip install -r scripts/requirements.txt` installs the Python
packages in the versions that were measured.

## `fetch-fixtures.sh` — download the data

```bash
scripts/fetch-fixtures.sh                              # ClickBench, 175 MB → hits_1.parquet
scripts/fetch-fixtures.sh --donext <dir>               # all of DoNext, 388 MB → <dir>, 4.8 GB
scripts/fetch-fixtures.sh --donext <dir> H-Bahn/cell_data.csv      # single tables
scripts/fetch-fixtures.sh --drive-tests <dir>          # eight other 4G/5G tables, 47 MB → <dir>
```

With `hits_1.parquet`, `PROTIUM_PARQUET_PATH=hits_1.parquet cargo test --release` also runs
the tests on real data. If there is a release build of the CLI, the script converts the file
to `hits_1.protium` for the Arrow examples.

## `clickbench.py` — memory, sizes and SQL queries

Prints the tables of `docs/PERFORMANCE.md` §2 and §3. Needs no Python packages:

```bash
cargo build --release --features cli,datafusion
python3 scripts/clickbench.py hits_1.parquet
```

## `without-pcodec.patch` — what pcodec contributes

Replaces pcodec by deltas, split bytes and zstd, for measuring only. See the
[guide](../docs/BENCHMARKS.md#8-without-pcodec).

## `donext_benchmark.sh` — real-data compression benchmark

Runs an apples-to-apples compression comparison on a real telecom CSV:
`csv.zst` vs `protium default` vs `protium optimized` vs `avro+zstd` /
`avro+deflate`. Built around the **DoNext** open 5G/4G measurement dataset.

### Easiest: `--fetch` (auto-download just the file it needs)

The full DoNext set is ~4.8 GB, but the benchmark only needs one file —
`H-Bahn/cell_data.csv` (~100 MB, the serving-cell Measurement-Report
workload). `--fetch` gets exactly that file (kept in `target/donext/full/`,
gitignored) and runs the benchmark on it:

```bash
cargo build --release --features cli      # one-time
scripts/donext_benchmark.sh --fetch        # downloads + benchmarks 100k rows
scripts/donext_benchmark.sh --fetch 20000  # fewer rows = faster
```

### Or point it at your own DoNext download

The dataset is CC BY 4.0: <https://doi.org/10.17877/TUDODATA-2026-T6MYPO>.
It is semicolon-separated CSV, split into `H-Bahn/`, `Mobile/`, `static/`
× `{cell,neighboring,latency,datarate,iperf}_data.csv`. The `cell_data.csv`
files are serving-cell Measurement Reports (RSRP / RSRQ / SINR / timestamp /
GNSS — the MR-shaped workload); `neighboring_data.csv` is the neighbor table.

```bash
cargo build --release --features cli
scripts/donext_benchmark.sh /path/to/DoNext/H-Bahn/cell_data.csv 100000 ';'
```

Args: `--fetch [max_rows]`, or `<csv> [max_rows] [delimiter]` (delimiter
defaults to `;`; max_rows defaults to 100000 with `--fetch`, whole file
otherwise — 100k keeps `optimize-schema` fast).

The `avro+zstd` / `avro+deflate` rows model how 5G Measurement Reports are
stored in production (Avro serialization, then the blob compressed). They
require `python3` + `fastavro` (`pip install fastavro`); if absent, the
script prints the other rows and notes the Avro rows were skipped.

### Sample output (DoNext H-Bahn cell_data, 100k rows × 34 cols)

```
format                          bytes     vs raw   vs csv.zst
raw csv                      19697621      1.00x            -
csv.zst (-3)                  4175073      4.72x        1.00x
avro (deflate)                6105184      3.23x        0.68x
avro (null)+zstd              5065593      3.89x        0.82x
protium default                1653439     11.91x        2.53x
protium optimized              1605892     12.27x        2.60x

protium-optimized vs csv.zst:       +62%
protium-optimized vs avro+zstd:     +68%
round-trip verify (opt.protium):        OK
```

## `donext_benchmark_all.sh` — comprehensive (all categories × types)

Runs `donext_benchmark.sh` over **every** DoNext data CSV (H-Bahn / Mobile /
static × cell / latency / iperf / datarate / neighboring) and prints one
combined table — so you can see how protium fares across the whole dataset,
not just `cell_data`.

```bash
cargo build --release --features cli

# Point it at a local DoNext download (the dir with H-Bahn/, Mobile/, static/):
scripts/donext_benchmark_all.sh /path/to/DoNext 100000

# …or let it download every *_data.csv first (388 MB, ~4.8 GB unpacked):
scripts/donext_benchmark_all.sh --fetch-all 100000
```

Args: `<dataset_dir> [max_rows]` or `--fetch-all [max_rows]` (default 100000
rows per file). The combined table prints to stdout and is saved to
`target/donext-benchmark-all.md`. Results are in
[`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md) §1.5.

## `donext_format_comparison.py` — protium vs parquet vs orc vs zstd

Writes the first N rows of every DoNext CSV as Protium (default and optimizer-chosen
encodings), Parquet (pyarrow, zstd level 3), ORC (pyarrow, zstd), and `csv.zst`
(raw zstd-3 baseline), all in a single row-group/stripe so the stripe size is
identical across the three columnar formats. Prints a per-file table of
compression ratios and Protium's size advantage vs Parquet/ORC.

```bash
cargo build --release --features cli
pip install -r scripts/requirements.txt     # there is no ORC writer in Rust
python3 scripts/donext_format_comparison.py /path/to/DoNext 100000
```

Args: `<dataset_dir> [n_rows=100000]`. Parquet and Protium use zstd level 3. pyarrow's ORC
writer does not expose a zstd level, so the ORC column uses Apache ORC's default level.
Results are in [`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md) §1.5.

## `vortex_comparison.py` — protium vs Vortex, Parquet and Avro

Compares sizes on the DoNext files as flat tables (`flat`), on nested
Measurement Reports built from the serving-cell and neighbour tables (`nested`),
and on many small files with the schema inside and outside the file (`small`).
`write` and `read` compare times with the same number of threads for all formats.
`parquet` and `parquet-speed` compare Protium and Parquet with the same compressor, zstd
or lz4, and with default or chosen encodings on both sides.
Results are in
[`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md) §1.4 and §1.6.

```bash
cargo build --release --features cli
pip install -r scripts/requirements.txt
(cd python && maturin develop --release)       # pyprotium from this repository
python3 scripts/vortex_comparison.py nested /path/to/DoNext
```

## `drive_tests.py` — other 4G/5G tables

Compares Protium with Parquet and Vortex on eight tables from four sources. Without an
argument it takes the two in [`../data/`](../data/README.md) and needs no download. Results
are in [`../docs/PERFORMANCE.md`](../docs/PERFORMANCE.md) §1.7.

```bash
python3 scripts/drive_tests.py                          # two tables, from data/
scripts/fetch-fixtures.sh --drive-tests <dir>
python3 scripts/drive_tests.py <dir>                    # all eight
python3 scripts/drive_tests.py <dir> "Salzburg 4G"      # only this one
```

## `csv_to_avro.py`

Helper used by the benchmark to encode a CSV as Avro, mirroring a
protium-inferred schema (so the comparison uses identical logical types).
Requires `fastavro`. Standalone usage:

```bash
python3 scripts/csv_to_avro.py <input.csv> <protium_schema.json> <out_prefix> [delimiter]
```
