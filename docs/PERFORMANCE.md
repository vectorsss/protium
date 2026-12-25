# Performance

Times are for the machine below and vary by about 10 %. The commands that produce the
numbers are next to them.

> **In short**: with the same compressor and default encodings on both sides, Protium
> files are smaller than Parquet files on all 12 tables here. On the 11 files of the
> DoNext 5G/4G measurements the median is 50 % with zstd (39 to 83 %) and 59 % with lz4
> (47 to 91 %); on ClickBench web analytics it is 17 % and 15 %. With encodings chosen
> for each column on both sides, it is 46 % (32 to 57 %) and 13 %. Protium is also smaller
> than Vortex `compact` on every DoNext file (median 18 %). Reading takes 0.8 to
> 1.1 times the CPU time of Parquet with zstd, and 0.9 to 1.4 times with lz4.

## How the comparisons are made

- **The same compressor on both sides**: zstd against zstd, lz4 against lz4.
- **zstd always has level 3.** By itself, Protium's optimizer takes level 7 for columns
  where that saves more than 3 %. Here it is told not to. With that choice, Protium files
  are another 0.1 to 3 % smaller on DoNext and 8 % on ClickBench; Parquet files with level
  7 are 1 to 8 % and 7 % smaller.
- **Default encodings against default encodings, chosen against chosen.** "Protium
  optimized" has encodings that were measured for each column. Its counterpart is
  Parquet with the smallest encoding for each column, not Parquet's defaults. Vortex
  `compact` always chooses encodings by itself.
- **Every format with the encodings it has.** Vortex `compact` uses pcodec for numbers, as
  Protium does. Parquet has no pcodec, so its numbers get the best of dictionary, delta and
  byte stream split. §1.4 also shows how much of the difference is due to pcodec. Parquet's
  newer encoding for floats, ALP, stores decimal numbers as integers too. It is missing
  here, because pyarrow 27 cannot write it.
- **The same data**, the same number of rows per stripe and row group, and the same number
  of threads. For §1.4 and §1.6 every file is read back and compared with its input.

The numbers in a Protium file are mostly stored with pcodec and `decimal_float`, which
need no further compressor. zstd or lz4 only follow for texts, dictionaries and similar
columns. That is why the choice between them changes little on measurements.

## Test environment

| Item | Value |
|---|---|
| CPU | Apple M1 Max (aarch64) |
| OS | macOS 27.2 |
| Rust | rustc 1.100.1 |
| Build | `--release`, `cargo` default LTO settings |
| Dataset | ClickBench `hits_1.parquet`, 1 M rows × 105 flat columns |
| `protium` features | `cli,datafusion` |

For Linux numbers, use `/usr/bin/time -v` instead of `/usr/bin/time -l` and substitute `time` itself for shell wall-clock.

## Get the dataset

```bash
# Easiest: fetch hits_1.parquet (+ convert to hits_1.protium) via the helper.
scripts/fetch-fixtures.sh

# Or download ClickBench's hits_1.parquet directly (~175 MB, 1M rows × 105 cols):
curl -O https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_1.parquet
# Or use any Parquet file with predominantly flat columns; substitute the path
# below as needed.
```

## 1. Compression ratios — Protium vs Parquet vs pure zstd / lz4

```bash
# Default 10k rows:
PROTIUM_PARQUET_PATH=hits_1.parquet \
  cargo test --test format_comparison_report --release --all-features -- --nocapture

# Full or representative scale via env override (100k rows ≈ 1 min):
PROTIUM_REPORT_MAX_ROWS=100000 PROTIUM_PARQUET_PATH=hits_1.parquet \
  cargo test --test format_comparison_report --release --all-features -- --nocapture
# Persists to target/format-comparison.md.
```

At 100,000 rows × 105 columns, all with default encodings unless it says optimized:

| Format | none | zstd-3 | lz4 | snappy |
|---|---:|---:|---:|---:|
| **protium, optimized** | | **6.88** | **9.44** | |
| **protium** | | **7.57** | **10.47** | |
| parquet | | 9.14 | 12.34 | 12.74 |
| the raw bytes of the columns | | 8.27 | 12.43 | |
| csv | 95.28 | 13.09 | | |
| ndjson | 249.78 | 14.99 | | |

Sizes in MB. Avro with deflate takes 15.90 MB. The Parquet files here are written by the
Rust library, those in §1.4 by pyarrow.

- With zstd Protium is 17 % smaller than Parquet, with lz4 15 %.
- The optimizer saves another 9 to 10 %, nearly all of it by storing columns that repeat
  together as one table. When it may also choose the level of zstd, the file has 6.32 MB.
- lz4 instead of zstd makes the files 37 to 38 % larger. Here most columns are texts and
  small integers.
- Stripes of 10,000 rows cost 5 to 8 %. In return, queries can skip more.
- In catalog mode a file is about 1 KB smaller, because the schema is stored elsewhere.

## 1.4 Protium vs Parquet with the same compressor

The first 100,000 rows of each table (or all, if it has fewer), sizes in MB. Parquet is
written by pyarrow with one row group:

| file | zstd-3: Parquet | Protium | smaller by | lz4: Parquet | Protium | smaller by | zstd-3, encodings chosen by size: Parquet | Protium | smaller by |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell_data | 3.34 | 1.66 | **50 %** | 4.12 | 1.68 | **59 %** | 2.97 | 1.60 | **46 %** |
| H-Bahn/datarate_data | 5.18 | 2.82 | **46 %** | 6.09 | 2.84 | **53 %** | 4.45 | 2.73 | **39 %** |
| H-Bahn/iperf_data | 5.22 | 2.83 | **46 %** | 6.14 | 2.84 | **54 %** | 4.51 | 2.75 | **39 %** |
| H-Bahn/latency_data | 1.80 | 1.03 | **42 %** | 2.09 | 1.04 | **50 %** | 1.63 | 0.92 | **43 %** |
| H-Bahn/neighboring_data | 3.69 | 1.33 | **64 %** | 4.39 | 1.34 | **70 %** | 3.08 | 1.32 | **57 %** |
| Mobile/cell_data | 3.42 | 1.10 | **68 %** | 4.33 | 1.11 | **74 %** | 2.37 | 1.06 | **55 %** |
| Mobile/iperf_data | 6.40 | 3.94 | **39 %** | 7.43 | 3.95 | **47 %** | 5.29 | 3.41 | **36 %** |
| Mobile/latency_data | 3.42 | 1.80 | **47 %** | 4.15 | 1.81 | **56 %** | 2.71 | 1.30 | **52 %** |
| Mobile/neighboring_data | 1.93 | 0.71 | **63 %** | 2.43 | 0.72 | **71 %** | 1.36 | 0.58 | **57 %** |
| static/cell_data | 0.72 | 0.12 | **83 %** | 1.33 | 0.12 | **91 %** | 0.16 | 0.11 | **32 %** |
| static/latency_data | 2.35 | 0.99 | **58 %** | 3.09 | 0.99 | **68 %** | 1.78 | 0.94 | **47 %** |
| ClickBench hits | 9.15 | 7.57 | **17 %** | 12.32 | 10.47 | **15 %** | 7.90 | 6.88 | **13 %** |

"Encodings chosen by size" is the smallest of dictionary, plain, delta and byte stream
split for every column of the Parquet file, and Protium's optimizer.

**Without pcodec.** Parquet does not have pcodec. To see what that means, every use of
pcodec in Protium was replaced by what Parquet has too: deltas, bytes split by their
place, and zstd-3, whichever is smallest. Protium files are then smaller than Parquet by:

| zstd-3 | Protium | Protium without pcodec |
|---|---:|---:|
| DoNext, default encodings: median (range) | 50 % (39 to 83 %) | 47 % (34 to 84 %) |
| DoNext, encodings chosen by size: median (range) | 46 % (32 to 57 %) | 41 % (29 to 54 %) |
| ClickBench, default encodings | 17 % | 14 % |
| ClickBench, encodings chosen by size | 13 % | 8 % |

Without pcodec the DoNext files are 9 % larger with default encodings (median) and 7 % with
chosen ones. Far more comes from `decimal_float`, which stores the digits of decimal numbers
instead of their binary fractions: without that too, the median with default encodings falls
from 47 to 21 % (range -2 to 80 %). ClickBench has no floats.

**Speed.** CPU time with one thread and default encodings, for the first 1 M rows of each
table, and 500,000 rows of the measurement reports and of ClickBench:

| table | compressor | Parquet: MB | read, ms | write, s | Protium: MB | read, ms | write, s |
|---|---|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell | zstd-3 | 16.95 | 74 | 0.40 | 8.56 | 66 | 0.49 |
| H-Bahn/cell | lz4 | 21.00 | 58 | 0.35 | 8.68 | 65 | 0.48 |
| Mobile/cell | zstd-3 | 36.14 | 137 | 0.75 | 12.21 | 130 | 0.87 |
| Mobile/cell | lz4 | 46.07 | 99 | 0.64 | 12.28 | 132 | 0.86 |
| Mobile/iperf | zstd-3 | 16.26 | 54 | 0.29 | 10.43 | 49 | 0.45 |
| Mobile/iperf | lz4 | 18.89 | 39 | 0.25 | 10.45 | 49 | 0.45 |
| Mobile/latency | zstd-3 | 39.09 | 171 | 1.01 | 24.12 | 190 | 1.39 |
| Mobile/latency | lz4 | 47.16 | 133 | 0.87 | 24.23 | 192 | 1.36 |
| measurement reports | zstd-3 | 20.70 | 102 | 0.57 | 7.09 | 81 | 0.54 |
| measurement reports | lz4 | 26.14 | 79 | 0.50 | 7.15 | 83 | 0.53 |
| ClickBench hits | zstd-3 | 63.95 | 339 | 1.31 | 54.22 | 256 | 1.34 |
| ClickBench hits | lz4 | 94.56 | 257 | 1.11 | 84.96 | 225 | 1.10 |

- **Reading with zstd**, Protium takes 0.8 to 1.1 times the CPU time of Parquet.
- **Reading with lz4**, Parquet is faster on the measurements: Protium takes 1.0 to 1.4
  times as long there, and 0.9 times on ClickBench. With lz4 instead of zstd, Parquet needs
  22 to 28 % less time. Protium does not get faster on measurements, because most of the
  time goes into numbers, which use neither.
- **Writing** takes Protium 0.9 to 1.6 times as long with zstd, and 1.0 to 1.8 times with
  lz4.
- On measurements, lz4 therefore has no advantage in Protium. On ClickBench it reads 12 %
  faster, for files that are 57 % larger.

```bash
cargo build --release --features cli
pip install pyarrow numpy fastavro vortex-data maturin
(cd python && maturin develop --release)
export PROTIUM_PARQUET_PATH=hits_1.parquet      # for the rows of ClickBench
python3 scripts/vortex_comparison.py parquet       /path/to/DoNext
python3 scripts/vortex_comparison.py parquet-speed /path/to/DoNext
```

## 1.5 DoNext 5G/4G — vs csv.zst, Avro and ORC

**DoNext** (TU Dortmund, doi:10.17877/TUDODATA-2026-T6MYPO, CC BY 4.0) holds 5G/4G
measurements as semicolon-separated CSV. "Avro + zstd" models how such reports are
commonly stored: Avro without compression, then zstd-3 over the file. Parquet and ORC
are written by pyarrow with zstd, all rows in one row group. The first 100,000 rows of
each file (or all, if it has fewer), sizes in MB:

| file | raw csv | csv.zst | avro + zstd | orc | parquet | protium default | protium optimized |
|---|---:|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell_data | 19.70 | 4.18 | 5.07 | 3.78 | 3.34 | 1.66 | **1.60** |
| H-Bahn/datarate_data | 22.42 | 6.32 | 7.31 | 5.01 | 5.18 | 2.82 | **2.73** |
| H-Bahn/iperf_data | 22.26 | 6.33 | 7.32 | 5.04 | 5.22 | 2.83 | **2.75** |
| H-Bahn/latency_data | 23.74 | 2.17 | 2.45 | 2.16 | 1.80 | 1.03 | **0.92** |
| H-Bahn/neighboring_data | 11.84 | 2.84 | 4.06 | 3.55 | 3.69 | 1.33 | **1.32** |
| Mobile/cell_data | 18.47 | 3.31 | 4.08 | 2.85 | 3.42 | 1.10 | **1.06** |
| Mobile/iperf_data | 28.75 | 7.70 | 8.71 | 6.88 | 6.40 | 3.94 | **3.41** |
| Mobile/latency_data | 23.58 | 3.19 | 3.77 | 3.09 | 3.42 | 1.80 | **1.30** |
| Mobile/neighboring_data | 12.46 | 1.61 | 1.97 | 1.64 | 1.93 | 0.71 | **0.58** |
| static/cell_data | 19.62 | 0.86 | 0.62 | 0.42 | 0.72 | 0.12 | **0.11** |
| static/latency_data | 25.69 | 2.78 | 3.01 | 2.06 | 2.35 | 0.99 | **0.94** |

- With its default encodings, Protium is the smallest on all 11 files: 44 to 86 % smaller
  than `csv.zst`, 52 to 81 % than Avro + zstd, 42 to 71 % than ORC. For Parquet see
  §1.4. The optimizer saves another 1 to 28 % (median 5 %).
- Most of the difference comes from floating-point columns (see §1.6).
- pyarrow does not let ORC's level of zstd be set, so ORC has the default of its library.

```bash
cargo build --release --features cli
pip install pyarrow fastavro
scripts/donext_benchmark_all.sh /path/to/DoNext 100000          # csv.zst and Avro
python3 scripts/donext_format_comparison.py /path/to/DoNext 100000   # Parquet and ORC
```

## 1.6 DoNext — vs Vortex

[Vortex](https://github.com/vortex-data/vortex) is the closest competitor on
file size: its `compact` profile, like Protium, uses pcodec for numbers and zstd
for text. Its `default` profile uses neither. Measured with `vortex-data` 0.98.0, 100 k rows
per Protium stripe and Parquet row group. All formats get the same Arrow table,
and every file is read back and compared with it.

**Protium is smaller on all 11 files.** First 100 k rows of each file, sizes
in MB:

| file | parquet zstd-3 | vortex default | vortex compact | protium default | protium optimized | optimized vs compact |
|---|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell_data | 3.339 | 2.929 | 1.780 | 1.663 | 1.601 | +10.1% |
| H-Bahn/datarate_data | 5.184 | 4.409 | 2.964 | 2.822 | 2.734 | +7.8% |
| H-Bahn/iperf_data | 5.220 | 4.505 | 2.965 | 2.829 | 2.750 | +7.3% |
| H-Bahn/latency_data | 1.795 | 2.119 | 1.580 | 1.034 | 0.923 | +41.6% |
| H-Bahn/neighboring_data | 3.692 | 2.718 | 1.599 | 1.330 | 1.316 | +17.7% |
| Mobile/cell_data | 3.419 | 2.686 | 1.377 | 1.103 | 1.059 | +23.0% |
| Mobile/iperf_data | 6.404 | 6.145 | 4.136 | 3.938 | 3.408 | +17.6% |
| Mobile/latency_data | 3.419 | 4.080 | 1.948 | 1.800 | 1.304 | +33.1% |
| Mobile/neighboring_data | 1.935 | 3.253 | 1.047 | 0.710 | 0.583 | +44.3% |
| static/cell_data | 0.716 | 0.776 | 0.156 | 0.123 | 0.107 | +31.6% |
| static/latency_data | 2.350 | 2.136 | 1.050 | 0.993 | 0.944 | +10.1% |

Median +17.7 %. With the first 1 M rows of each file the median is +22.5 % (range
+7.3 % to +41.2 %). With its default encodings, too, Protium is smaller than `compact` on
all 11 files, by 5 to 35 %.

On ClickBench the two are close. The first 100,000 rows take 7.27 MB with Vortex `compact`
(0.99.0), 7.57 MB with Protium's default encodings and 6.88 MB optimized.

Most of the lead comes from floating-point columns. Loggers print numbers as decimal
text, often with six significant digits, and `decimal_float` stores those digits
instead of the binary fraction. Averages repeat, so they go into dictionaries.

**Measurement Reports** (nested): 500,000 serving-cell rows from `Mobile`, each
with the list of neighbour cells from the same scan (413,546 in total):

| format | MB | vs vortex compact |
|---|---:|---:|
| avro + zstd-3 | 23.79 | +162.1% |
| parquet zstd-3 | 20.70 | +128.0% |
| vortex default | 17.49 | +92.6% |
| vortex compact | 9.08 | +0.0% |
| protium default | 7.09 | -21.9% |
| protium optimized | 6.92 | -23.8% |

"Avro + zstd-3" is how such reports are commonly stored; Protium needs 71 % less
space.

**Reading.** Wall time / CPU time in milliseconds for reading a whole table into Arrow,
first 1 M rows of each file and 500,000 rows of the nested table. "One row" is the wall time
for a single row with all its columns, on average for 20 random ones:

| table | format | MB | 1 thread | 8 threads | one row |
|---|---|---:|---:|---:|---:|
| H-Bahn/cell | parquet zstd-3 | 16.95 | 73 / 73 | 15 / 86 | 4.4 |
| H-Bahn/cell | vortex compact | 9.27 | 16 / 79 | 16 / 88 | 1.8 |
| H-Bahn/cell | protium default | 8.56 | 67 / 67 | 12 / 86 | 2.4 |
| H-Bahn/cell | protium optimized | 8.23 | 69 / 69 | 13 / 93 | 2.4 |
| Mobile/cell | parquet zstd-3 | 36.14 | 136 / 137 | 25 / 152 | 3.5 |
| Mobile/cell | vortex compact | 15.67 | 20 / 106 | 18 / 121 | 1.5 |
| Mobile/cell | protium default | 12.21 | 124 / 124 | 21 / 160 | 3.0 |
| Mobile/cell | protium optimized | 11.90 | 135 / 135 | 23 / 171 | 2.9 |
| Mobile/iperf | parquet zstd-3 | 16.26 | 53 / 53 | 11 / 64 | 4.9 |
| Mobile/iperf | vortex compact | 11.72 | 14 / 43 | 14 / 47 | 2.4 |
| Mobile/iperf | protium default | 10.43 | 48 / 48 | 9 / 67 | 3.9 |
| Mobile/iperf | protium optimized | 8.74 | 49 / 49 | 9 / 63 | 3.9 |
| Mobile/latency | parquet zstd-3 | 39.09 | 164 / 170 | 29 / 201 | 4.7 |
| Mobile/latency | vortex compact | 21.28 | 33 / 172 | 30 / 205 | 2.1 |
| Mobile/latency | protium default | 24.12 | 185 / 185 | 30 / 223 | 4.0 |
| Mobile/latency | protium optimized | 16.42 | 186 / 186 | 32 / 245 | 4.3 |
| measurement reports | parquet zstd-3 | 20.70 | 99 / 100 | 23 / 115 | 9.8 |
| measurement reports | vortex compact | 9.08 | 25 / 95 | 20 / 132 | 1.5 |
| measurement reports | protium default | 7.09 | 78 / 78 | 15 / 99 | 3.4 |
| measurement reports | protium optimized | 6.92 | 86 / 86 | 16 / 105 | 3.4 |

- With one thread, optimized Protium takes 0.9 to 1.3 times the CPU time of Vortex
  `compact`. For Parquet see §1.4.
- Vortex uses more than one thread even when limited to one, so its wall time is lower
  there.
- For a single row, Protium decodes one page of 16,384 rows in every column, and what the
  pages of a column share. Vortex is 1.3 to 2.3 times as fast. pyarrow reads a whole row
  group of a Parquet file.

**Writing.** Wall time / CPU time in seconds, with the same number of threads for
both formats, first 1 M rows of each file and 500,000 rows of the nested table:

| table | MB in memory | threads | vortex default | vortex compact | protium default | protium, schema given | protium optimized |
|---|---:|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell | 138 | 1 | 0.13 / 0.38 | 0.56 / 0.58 | 0.48 / 0.48 | 0.40 / 0.40 | 1.28 / 1.28 |
| H-Bahn/cell | 138 | 8 | 0.12 / 0.47 | 0.16 / 0.71 | 0.09 / 0.56 | 0.10 / 0.51 | 0.28 / 1.53 |
| Mobile/cell | 261 | 1 | 0.33 / 0.63 | 0.90 / 0.92 | 0.86 / 0.86 | 0.70 / 0.70 | 1.40 / 1.40 |
| Mobile/cell | 261 | 8 | 0.21 / 0.78 | 0.27 / 1.12 | 0.15 / 1.00 | 0.14 / 0.81 | 0.28 / 1.61 |
| Mobile/iperf | 97 | 1 | 0.10 / 0.29 | 0.42 / 0.43 | 0.45 / 0.45 | 0.30 / 0.30 | 1.44 / 1.44 |
| Mobile/iperf | 97 | 8 | 0.09 / 0.35 | 0.13 / 0.52 | 0.09 / 0.50 | 0.05 / 0.34 | 0.27 / 1.65 |
| Mobile/latency | 377 | 1 | 0.88 / 0.98 | 1.39 / 1.41 | 1.38 / 1.38 | 1.44 / 1.44 | 2.76 / 2.75 |
| Mobile/latency | 377 | 8 | 0.27 / 1.16 | 0.38 / 1.64 | 0.26 / 1.58 | 0.37 / 1.77 | 0.68 / 3.25 |
| measurement reports | 162 | 1 | 0.15 / 0.45 | 0.63 / 0.64 | 0.53 / 0.53 | 0.42 / 0.42 | 1.17 / 1.17 |
| measurement reports | 162 | 8 | 0.15 / 0.57 | 0.19 / 0.80 | 0.17 / 0.61 | 0.13 / 0.47 | 0.34 / 1.32 |

- With the default encodings, writing takes about as long as with Vortex `compact`.
- The optimizer costs time: with 8 threads, optimized Protium takes 1.0 to 2.1 times as long
  as Vortex `compact`; with one thread, 1.6 to 3.4 times. `write_table` measures encodings
  on 100,000 rows spread over the table. For many files of the same kind, choose the
  encodings once with `pyprotium.optimize_schema` and pass them as `schema`.
- Vortex `default` uses more than one thread even when limited to one.

**Many small files**, average bytes per file. The same nested table is cut into files
of the given number of rows. Protium has encodings that were chosen once, beforehand. The
last three columns keep the schema outside the file:

| rows per file | avro + zstd-3 | parquet zstd-3 | vortex compact | protium | avro records + zstd-3 | vortex compact, no schema | protium, shared schema |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 6,261 | 19,199 | 25,407 | 8,473 | 5,752 | 24,343 | 7,808 |
| 1,000 | 59,741 | 65,574 | 45,110 | 23,563 | 59,214 | 44,046 | 22,898 |
| 10,000 | 524,095 | 475,782 | 208,371 | 155,842 | 523,550 | 207,307 | 155,177 |
| 100,000 | 4,745,416 | 4,036,805 | 1,735,336 | 1,322,736 | 4,743,313 | 1,734,272 | 1,322,072 |

- With 100,000 rows per file Protium is 24 % smaller than Vortex, with 1,000 rows
  48 %, with 100 rows 67 %. The growing difference is per-file overhead.
- The encodings here were chosen on a sample of 100,000 rows. For small files, give
  `optimize-schema` some of the files instead of one large sample: it measures them one
  by one, and dictionaries that pay off in a large file cost space in a small one. With a
  sample of 100 rows, files of 100 rows are 7 % smaller.
- Keeping the schema outside saves only about 700 bytes per file, because the
  embedded schema is compressed. It is also not unique to Protium: Vortex can leave
  its schema out too (`exclude_dtype` in Rust). Its Python package cannot, so that
  column subtracts the size of the schema from the file.
- With 100 rows per file, Avro + zstd is smaller than every columnar format.

Reproduce (each part takes less than a minute and a half):
```bash
cargo build --release --features cli
pip install pyarrow numpy fastavro vortex-data maturin
(cd python && maturin develop --release)
python3 scripts/vortex_comparison.py flat   /path/to/DoNext
python3 scripts/vortex_comparison.py nested /path/to/DoNext
python3 scripts/vortex_comparison.py small  /path/to/DoNext
python3 scripts/vortex_comparison.py write  /path/to/DoNext
python3 scripts/vortex_comparison.py read   /path/to/DoNext
```

## 2. SQL query latency — DataFusion via `protium sql`

```bash
cargo build --release --features cli,datafusion
target/release/protium convert hits_1.parquet -o hits.protium
# The same with 100 stripes of 10,000 rows, and as one stripe:
target/release/protium convert hits_1.parquet -o hits_100.protium --stripe-rows 10000
target/release/protium convert hits_1.parquet -o hits_one.protium --stripe-rows 0

time target/release/protium sql "<QUERY>" hits.protium
```

Wall time of the whole command in milliseconds, median of 10 runs. Starting the program and
planning a query takes 9 of them:

| Query | 8 stripes (default) | 100 stripes | 1 stripe | What it reads |
|---|---:|---:|---:|---|
| `SELECT count(*) FROM hits` | 9 | 10 | 10 | only the footer |
| `SELECT max(EventTime), min(EventTime) FROM hits` | 10 | 10 | 10 | only the footer and statistics |
| `SELECT WatchID, EventTime FROM hits LIMIT 5` | 10 | 10 | 10 | one page of two columns |
| `SELECT * FROM hits LIMIT 5` | 30 | 29 | 47 | one page of all 105 columns |
| `… count(*) … WHERE EventTime > 9999999999` | 10 | 11 | 10 | statistics: no stripe can match |
| `… count(*) … WHERE RegionID = 9999999` | 11 | 11 | 10 | statistics: no stripe can match |
| `… count(*) … WHERE EventTime > 1373893800` | 13 | 13 | 19 | one column; 22 % of the rows match |
| `… count(*) … WHERE RegionID = 229` | 13 | 15 | 18 | one column; 20 % of the rows match |
| `… count(*) … WHERE URL LIKE '%google%'` | 46 | 29 | 110 | one column with long texts |
| `SELECT URL, Title … WHERE WatchID = <one row>` | 15 | 13 | 22 | `WatchID`, and one page of the others |
| `SELECT * … WHERE WatchID = <one row>` | 29 | 28 | 56 | `WatchID`, and one page of the others |
| `SELECT RegionID, count(*) AS c … GROUP BY RegionID ORDER BY c DESC LIMIT 10` | 18 | 15 | 24 | one column |

- **`count(*)`, `min` and `max` do not depend on the size of the table**: they need nothing
  but the footer and the statistics.
- **Filters are read first.** Stripes whose minimum and maximum rule out a match are not
  read at all. In the others, the columns of the filter are read first, and further columns
  only in pages with a match. That is why a single row with all 105 columns takes little
  longer than one with two.
- **A query uses as many threads as the session wants**, each with one stripe at a time. A
  file with a single stripe is read by one thread.
- **Bloom filters help little here.** They let a lookup skip whole stripes, but on this file
  reading the filter column takes only a few milliseconds. The three of
  `--bloom WatchID,UserID,URLHash` add 2.2 MB to a file of 101.6 MB. They pay off for files
  with many more rows.

## 3. Memory and size by rows per stripe

`convert` reads and writes one stripe after the other, so its memory depends on the rows
per stripe and not on the file:

```bash
/usr/bin/time -l target/release/protium convert hits_1.parquet -o hits.protium
# Look for "maximum resident set size". On Linux: /usr/bin/time -v
```

| `--stripe-rows` | Peak RSS | Wall-clock | File |
|---|---:|---:|---:|
| `10000` | 0.16 GB | 1.5 s | 101.6 MB |
| `131072` (default) | 0.80 GB | 1.4 s | 97.2 MB |
| `131072 --optimize` | 0.84 GB | 6.8 s | 81.1 MB |
| `0` (one stripe) | 2.6 GB | 1.4 s | 98.4 MB |

As Parquet with zstd level 3 and 131,072 rows per row group, the same table takes 114.8 MB:
the counterpart of the 97.2 MB, because both have default encodings.

More rows per stripe do not always give a smaller file: encodings that adapt to the data,
such as dictionaries, start again with every stripe.

With one stripe all rows must fit in memory, here about 15 times the size of the Parquet
file. JSON files that are one large array are always read as a whole.

## 4. Standalone codec API

```rust
use protium::{ColumnData, compress, decompress};

let ts: Vec<i64> = (0..10_000)
    .map(|i| 1_700_000_000_000_000i64 + i * 10_000_000)
    .collect();
let raw_bytes = ts.len() * 8;                // 80,000 bytes
let encoded   = compress(ColumnData::I64(ts.clone())).unwrap();
let decoded   = decompress(&encoded).unwrap();

assert_eq!(decoded, ColumnData::I64(ts));
println!("{} → {}  ({:.0}× compression)",
         raw_bytes, encoded.len(),
         raw_bytes as f64 / encoded.len() as f64);
```

Sizes with the default pipelines, 10,000 values of 8 bytes (80,000 bytes) each:

| Values | Pipeline | Compressed | Ratio |
|---|---|---:|---:|
| timestamps at equal intervals (i64) | `pcodec` | 59 bytes | 1,356 × |
| milliseconds, one per second, each 0 to 999 ms late at random (i64) | `pcodec` | 13.5 KB | 5.9 × |
| measurements with two decimals, 300 different ones in random order (f64) | `decimal_float` | 10.4 KB | 7.7 × |
| random u64 | `pcodec` | 80 KB | 1 × |

## 5. File-format overhead reference

For a 1 M-row × 105-column `.protium` file with default writer settings:

| Component | Size | % of file | Notes |
|---|---:|---:|---|
| Schema header (zstd-compressed JSON) | 1.1 KB | < 0.01 % | `METADATA_ZSTD_LEVEL = 3` |
| Body (encoded column data) | 97.1 MB | > 99 % | Per-column pipeline output |
| Footer and metadata blocks | 86 KB; 67 KB with one stripe, 0.27 MB with 100 | < 0.3 % | Where the pages are, minima, maxima and small sets of distinct values |
| Per-stripe min/max stats | included in footer | — | a few bytes per leaf |
| Per-stripe distinct values | included in footer | — | At most 256 values and 8 KB of text per column per stripe |
| Bloom filters | 0 by default | — | Opt-in per column; ~1.2 bytes per distinct value per stripe, outside the footer |

`protium stats --no-values` on the file with 100 stripes takes 10 ms: sizes, minima and
maxima come from the footer. Only files without statistics are read completely.

## 6. Reproducing this document

All commands in one place:

```bash
# 0. Real-data DoNext benchmark — after downloading the dataset:
scripts/donext_benchmark_all.sh /path/to/DoNext 100000      # full per-file matrix
python3 scripts/donext_format_comparison.py /path/to/DoNext 100000   # Parquet, ORC
python3 scripts/vortex_comparison.py flat /path/to/DoNext
# also instead of flat: nested, small, write, read, parquet, parquet-speed

# 1. Compression numbers (writes target/format-comparison.md):
PROTIUM_PARQUET_PATH=hits_1.parquet \
  cargo test --test format_comparison_report --release --all-features -- --nocapture

# 2. SQL latencies: see section 2.

# 3. Memory profile:
/usr/bin/time -l target/release/protium convert hits_1.parquet -o hits.protium
```

## 7. Known limitations / where protium is slow

Honest accounting of where the current implementation underperforms:

- **All coders are scalar.** Bit-packing with SIMD instructions (the TurboPFor family) is not
  implemented.
- **Single rows** take longer than with Vortex, because pages are larger (§1.6).
- **No external storage backend.** Local filesystem only; `object_store` (S3 / GCS) is a follow-up.
