# Benchmark guide

How to measure Protium's compression ratio and speed yourself, and how to reproduce every
table in [`PERFORMANCE.md`](PERFORMANCE.md). All data is public.

- [Quick start](#quick-start): a first result in a few minutes, without a download or with one
  of 175 MB
- [1. What you need](#1-what-you-need)
- [2. Get the data](#2-get-the-data)
- [3. Set up](#3-set-up)
- [4. Compression ratio](#4-compression-ratio)
- [5. Speed](#5-speed)
- [6. Which command makes which table](#6-which-command-makes-which-table)
- [7. Your own data](#7-your-own-data)
- [8. Without pcodec](#8-without-pcodec)
- [9. Rules for a fair comparison](#9-rules-for-a-fair-comparison)
- [10. If your numbers differ](#10-if-your-numbers-differ)

Run all commands in the root of the repository. No path is fixed: the data can be anywhere.

## Quick start

```bash
git clone https://github.com/protium-data/protium && cd protium
cargo build --release --features cli,datafusion

# Two tables of 4G measurements are in the repository:
target/release/protium convert data/ucc-4g.parquet -o ucc.protium --optimize
target/release/protium stats ucc.protium --no-values

scripts/fetch-fixtures.sh                      # ClickBench, 175 MB
python3 scripts/clickbench.py hits_1.parquet   # size, memory and SQL queries
```

This needs no Python packages. The comparisons with Parquet, Vortex, ORC and Avro need the
steps below.

## 1. What you need

| | For |
|---|---|
| Rust 1.88 or later | everything |
| Python 3.12 or later | the comparisons with other formats |
| `curl` | the downloads |
| `zstd` (the command) | DoNext, and the comparison with `csv.zst` |
| 6 GB of disk space, and 5 GB more for all of DoNext | builds and data |
| 8 GB of memory | one table at a time is in memory |

The scripts run on Linux and macOS.

## 2. Get the data

| Data | What it is | Size | License | Source |
|---|---|---:|---|---|
| ClickBench `hits_1.parquet` | web analytics: 1 M rows, 105 columns, mostly integers and texts | 175 MB | see [ClickBench](https://github.com/ClickHouse/ClickBench) | [download](https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_1.parquet) |
| DoNext | 5G/4G measurements of TU Dortmund: 11 CSV tables, many decimal numbers | 4.8 GB, 388 MB to download | CC BY 4.0 | [benchmark-data](https://github.com/protium-data/benchmark-data) |
| UCC | 4G traces of a phone, University College Cork | 1.5 MB | CC BY 4.0 | [benchmark-data](https://github.com/protium-data/benchmark-data) |
| DTU | 4G signals around a campus, Technical University of Denmark | 0.5 MB | CC BY 4.0 | [benchmark-data](https://github.com/protium-data/benchmark-data) |
| Vienna | 4G/5G drive tests with phones and a scanner, TU Wien: 4 tables | 36 MB | CC BY 4.0 | [benchmark-data](https://github.com/protium-data/benchmark-data) |
| Salzburg | 4G drive tests, Salzburg Research | 6 MB | Apache-2.0 | [benchmark-data](https://github.com/protium-data/benchmark-data) |
| UCC, simulated | 4G simulation with ns-3, University College Cork | 2.5 MB | CC BY 4.0 | [benchmark-data](https://github.com/protium-data/benchmark-data) |

```bash
scripts/fetch-fixtures.sh                       # ClickBench → hits_1.parquet

export DONEXT="$HOME/DoNext"                    # any directory
scripts/fetch-fixtures.sh --donext "$DONEXT"    # all 11 tables of DoNext

export DRIVE_TESTS="$HOME/drive-tests"          # any directory
scripts/fetch-fixtures.sh --drive-tests "$DRIVE_TESTS"   # Vienna, Salzburg, UCC, DTU
```

[benchmark-data](https://github.com/protium-data/benchmark-data) has the tables as they were
published, but compressed, and names their authors and sources. Those of UCC and DTU are also in
[`data/`](../data/README.md), as Parquet files for the tests.

Every file must have the SHA-256 that is written in the script. Files that are complete are
kept, so the command can be repeated after an interruption.

To start with less, name single tables. `flat` and `parquet` below use the tables they find:

```bash
scripts/fetch-fixtures.sh --donext "$DONEXT" H-Bahn/cell_data.csv Mobile/iperf_data.csv   # 30 MB
```

All numbers here are for version 2 of DoNext, of July 2026. Version 1 has other files for
`Mobile/iperf_data.csv` and `Mobile/neighboring_data.csv`. If you download DoNext by hand, keep its
directories:

```text
DoNext/H-Bahn/{cell,datarate,iperf,latency,neighboring}_data.csv
DoNext/Mobile/{cell,iperf,latency,neighboring}_data.csv
DoNext/static/{cell,latency}_data.csv
```

## 3. Set up

```bash
cargo build --release --features cli,datafusion

python3 -m venv .venv && source .venv/bin/activate
pip install -r scripts/requirements.txt         # pyarrow, Vortex, …: the measured versions
(cd python && maturin develop --release)        # Protium's Python package, from this clone

export DONEXT="$HOME/DoNext"
export PROTIUM_PARQUET_PATH="$PWD/hits_1.parquet"   # adds ClickBench to the comparisons
```

Without `PROTIUM_PARQUET_PATH`, the scripts measure DoNext alone, and the report for
[all formats](PERFORMANCE.md#all-formats-on-web-analytics) takes a small generated table instead of
ClickBench.

On x86-64, put `RUSTFLAGS="-C target-feature=+avx2,+bmi1,+bmi2,+lzcnt"` before both builds, or
the times will be those for CPUs without AVX2. The packages of pyarrow and Vortex contain code
for newer CPUs, too, and choose it when they run.

## 4. Compression ratio

```bash
# Against Parquet: zstd and lz4, with default and with chosen encodings
python3 scripts/vortex_comparison.py parquet "$DONEXT"

# Against Vortex
python3 scripts/vortex_comparison.py flat    "$DONEXT"      # plain tables
python3 scripts/vortex_comparison.py nested  "$DONEXT"      # measurement reports with lists
python3 scripts/vortex_comparison.py small   "$DONEXT"      # many small files

# Against csv.zst and Avro, then against ORC
scripts/donext_benchmark_all.sh "$DONEXT" 100000
python3 scripts/donext_format_comparison.py "$DONEXT" 100000

# Against Parquet and Vortex on the drive tests, with reading times
python3 scripts/drive_tests.py                      # UCC and DTU, from data/
python3 scripts/drive_tests.py "$DRIVE_TESTS"       # all eight tables
```

`parquet` ends like this:

```text
Protium is smaller by, on the DoNext files:
- zstd-3, default encodings: median 50 %, range 33 to 83 %
- lz4, default encodings: median 59 %, range 43 to 91 %
- zstd-3, encodings chosen by size: median 46 %, range 32 to 57 %
```

`parquet`, `flat` and `nested` take the number of rows as another argument: the first 100,000
of each table for `parquet` and `flat`, 500,000 for `nested`. Every Protium, Parquet and
Vortex file is read back and compared with its input. A difference stops the script.

Sizes do not depend on the computer. With the versions in `scripts/requirements.txt` they
should match `PERFORMANCE.md` to the last digit shown, or nearly.

## 5. Speed

Close other programs, connect the power supply, and run one command at a time:

```bash
python3 scripts/vortex_comparison.py parquet-speed "$DONEXT"   # read and write against Parquet
python3 scripts/vortex_comparison.py read          "$DONEXT"   # whole tables and single rows
python3 scripts/vortex_comparison.py write         "$DONEXT"   # 1 and 8 threads
python3 scripts/clickbench.py hits_1.parquet                   # SQL queries, and memory of convert
```

- `parquet-speed` gives CPU time with one thread, `read` and `write` give wall time and CPU
  time. Compare CPU time if the formats do not use the same number of threads.
- The files are in the cache of the operating system, so this measures decoding and not the
  disk.
- Compare the formats with each other on your computer. Milliseconds from another computer
  say little.

For work on Protium itself, there are measurements of single coders and pipelines on
generated data. They need no download:

```bash
cargo bench                                                   # all, with criterion
cargo bench --bench pipelines -- timestamps                   # one group
cargo test --test compression_report --release -- --nocapture # ratio and MB/s per coder
```

## 6. Which command makes which table

The times are for an Apple M1 Max, without building.

| In `PERFORMANCE.md` | Command | Time |
|---|---|---:|
| [All formats on web analytics](PERFORMANCE.md#all-formats-on-web-analytics) | `PROTIUM_REPORT_MAX_ROWS=100000 cargo test --test format_comparison_report --release --all-features -- --nocapture` | 50 s |
| [Against Parquet](PERFORMANCE.md#against-parquet) | `python3 scripts/vortex_comparison.py parquet "$DONEXT"` | 8 s |
| [Without pcodec](PERFORMANCE.md#without-pcodec) | see [section 8](#8-without-pcodec) | 18 s each |
| [Speed](PERFORMANCE.md#speed) | `python3 scripts/vortex_comparison.py parquet-speed "$DONEXT"` | 55 s |
| [Against csv.zst and Avro](PERFORMANCE.md#against-csvzst-avro-and-orc) | `scripts/donext_benchmark_all.sh "$DONEXT" 100000` | 60 s |
| [Against ORC](PERFORMANCE.md#against-csvzst-avro-and-orc) | `python3 scripts/donext_format_comparison.py "$DONEXT" 100000` | 13 s |
| Against Vortex: [plain tables](PERFORMANCE.md#plain-tables) | `python3 scripts/vortex_comparison.py flat "$DONEXT"` | 9 s |
| Against Vortex: [measurement reports](PERFORMANCE.md#measurement-reports) | `python3 scripts/vortex_comparison.py nested "$DONEXT"` | 22 s |
| Against Vortex: [reading](PERFORMANCE.md#reading) | `python3 scripts/vortex_comparison.py read "$DONEXT"` | 25 s |
| Against Vortex: [writing](PERFORMANCE.md#writing) | `python3 scripts/vortex_comparison.py write "$DONEXT"` | 85 s |
| Against Vortex: [many small files](PERFORMANCE.md#many-small-files) | `python3 scripts/vortex_comparison.py small "$DONEXT"` | 45 s |
| [Drive tests](PERFORMANCE.md#drive-tests-from-four-other-sources) | `python3 scripts/drive_tests.py "$DRIVE_TESTS"` | 26 s |
| [SQL queries](PERFORMANCE.md#sql-queries), and [memory](PERFORMANCE.md#memory-and-size-by-rows-per-stripe) | `python3 scripts/clickbench.py hits_1.parquet` | 22 s |
| [Single arrays](PERFORMANCE.md#single-arrays) | `cargo run --release --example codec_sizes` | 1 s |
| [Size of the metadata](PERFORMANCE.md#size-of-the-metadata) | `target/release/protium convert hits_1.parquet -o hits_1.protium`, then `target/release/protium stats --no-values hits_1.protium` | 2 s |

## 7. Your own data

```bash
target/release/protium convert data.csv -o default.protium
target/release/protium convert data.csv -o optimized.protium --optimize
target/release/protium verify  optimized.protium
target/release/protium stats   optimized.protium --no-values     # bytes per column
```

`convert` also reads Parquet, Avro and JSON. For CSV files with semicolons, add
`--delimiter ';'`. For a fair Parquet file of the same data:

```python
import pyarrow.csv, pyarrow.parquet
table = pyarrow.csv.read_csv("data.csv")
pyarrow.parquet.write_table(table, "data.parquet", compression="zstd", compression_level=3,
                            row_group_size=131_072, data_page_version="1.0")
```

Compare it with `default.protium`. The optimizer may choose zstd level 7 for single columns.
To keep it at level 3, choose the schema first:

```bash
target/release/protium optimize-schema data.csv --zstd-level 3 --out schema.json
target/release/protium convert data.csv -o optimized.protium --schema schema.json
```

## 8. Without pcodec

[`scripts/without-pcodec.patch`](../scripts/without-pcodec.patch) replaces pcodec by what
Parquet has too: deltas, bytes split by their place, and zstd-3. It shows how much of the
difference to Parquet is due to pcodec. Use it in a second clone, with its own environment:
its files are not Protium files.

```bash
git clone . ../protium-without-pcodec && cd ../protium-without-pcodec
git checkout v0.1.0 -- src                      # the patch belongs to this version
git apply scripts/without-pcodec.patch
cargo build --release --features cli
python3 -m venv .venv && source .venv/bin/activate
pip install -r scripts/requirements.txt
(cd python && maturin develop --release)

python3 scripts/vortex_comparison.py parquet "$DONEXT"
# Floats as they are, too, instead of their decimal digits:
WITHOUT_DECIMALS=1 python3 scripts/vortex_comparison.py parquet "$DONEXT"
# The same for the drive tests:
python3 scripts/drive_tests.py "$DRIVE_TESTS"
```

## 9. Rules for a fair comparison

The scripts follow these rules. Please keep to them if you publish other numbers:

1. **The same compressor and level**: zstd-3 against zstd-3, lz4 against lz4. pyarrow's own
   default for zstd is level 1.
2. **Default encodings against default encodings, chosen against chosen.** Do not compare
   `--optimize` with a Parquet file that has default encodings.
3. **The same rows** per stripe and row group, and the same types.
4. **The same number of threads**, or CPU time.
5. **Read the files back** and compare the values. Only `donext_benchmark.sh` and
   `donext_format_comparison.py` do not.
6. **Name the versions.** pyarrow 27, for example, has data pages 2.0 as its default, which
   made these Parquet files up to 4 % larger. The scripts use 1.0, the smaller ones.

## 10. If your numbers differ

- **Sizes** differ with other versions of pyarrow, Vortex, zstd or lz4. Compare
  `pip freeze` with `scripts/requirements.txt`.
- **Times** vary by about 10 % between runs, and much more on a computer that is busy, hot or
  on battery.
- **On Linux**, reading a large table includes the time to get new memory from the system.
  To measure with less of it, let the C library keep its memory:
  `MALLOC_MMAP_THRESHOLD_=4294967296 MALLOC_TRIM_THRESHOLD_=17179869184 python3 …`
  It makes a difference for Vortex, and for texts in Protium.
- **CPU time in the first 100 ms of a Python process** can include threads of numpy that only
  wait. Set `OPENBLAS_NUM_THREADS=1` if you measure the first read.
- **`protium binary not found`**: build it (section 3), or name it with `PROTIUM_BIN`.
- **`No module named pyprotium`**: run `maturin develop --release` with `.venv` active.
- **An old build**: repeat both builds of section 3 after `git pull`.

If a number still does not match, please open an issue with your command, its output and
`pip freeze`.
