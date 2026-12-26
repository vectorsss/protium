# Performance

Times are for the machine below and vary by about 10 %. [`BENCHMARKS.md`](BENCHMARKS.md)
explains where to get the data and which command makes which table.

> **In short**: with the same compressor and default encodings on both sides, Protium
> files are smaller than Parquet files on all 12 tables here. On the 11 files of the
> DoNext 5G/4G measurements the median is 50 % with zstd (33 to 83 %) and 59 % with lz4
> (43 to 91 %); on ClickBench web analytics it is 17 % and 15 %. With encodings chosen
> for each column on both sides, it is 46 % (32 to 57 %) and 13 %. Protium is also smaller
> than Vortex `compact` on every DoNext file (median 18 %). Reading takes 0.7 to
> 1.1 times the CPU time of Parquet with zstd, and 0.9 to 1.4 times with lz4. On eight 4G/5G
> tables from [four other sources](#drive-tests-from-four-other-sources) the files are 28 to
> 63 % smaller than Parquet with zstd.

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
  byte stream split. [Without pcodec](#without-pcodec) shows how much of the difference is due
  to it. Parquet's newer encoding for floats, ALP, stores decimal numbers as integers too. It
  is missing here, because pyarrow 27 cannot write it. Parquet has data pages 1.0, because
  pyarrow 27 makes files that are up to 4 % larger with its default, 2.0.
- **The same data**, the same number of rows per stripe and row group, and the same number
  of threads. Under [Against Parquet](#against-parquet) and [Against Vortex](#against-vortex),
  every Protium, Parquet and Vortex file whose size is given is read back and compared with its
  input.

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

## All formats on web analytics

ClickBench, 100,000 rows × 105 columns, all with default encodings unless it says optimized:

| Format | none | zstd-3 | lz4 | snappy |
|---|---:|---:|---:|---:|
| **protium, optimized** | | **6.88** | **9.44** | |
| **protium** | | **7.57** | **10.47** | |
| parquet | | 9.14 | 12.34 | 12.74 |
| the raw bytes of the columns | | 8.27 | 12.43 | |
| csv | 95.28 | 13.09 | | |
| ndjson | 249.78 | 14.99 | | |

Sizes in MB. Avro with deflate takes 15.90 MB. The Parquet files here are written by the
Rust library, those in the next section by pyarrow.

- With zstd Protium is 17 % smaller than Parquet, with lz4 15 %.
- The optimizer saves another 9 to 10 %, nearly all of it by storing columns that repeat
  together as one table. When it may also choose the level of zstd, the file has 6.32 MB.
- lz4 instead of zstd makes the files 37 to 38 % larger. Here most columns are texts and
  small integers.
- Stripes of 10,000 rows cost 5 to 8 %. In return, queries can skip more.
- With [`--catalog`](CLI.md#catalog) a file is about 1 KB smaller, because the schema is stored
  elsewhere.

## Against Parquet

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
| Mobile/iperf_data | 6.85 | 4.57 | **33 %** | 7.99 | 4.58 | **43 %** | 5.68 | 3.69 | **35 %** |
| Mobile/latency_data | 3.42 | 1.80 | **47 %** | 4.15 | 1.81 | **56 %** | 2.71 | 1.30 | **52 %** |
| Mobile/neighboring_data | 4.20 | 1.41 | **66 %** | 5.27 | 1.42 | **73 %** | 3.22 | 1.39 | **57 %** |
| static/cell_data | 0.72 | 0.12 | **83 %** | 1.33 | 0.12 | **91 %** | 0.16 | 0.11 | **32 %** |
| static/latency_data | 2.35 | 0.99 | **58 %** | 3.09 | 0.99 | **68 %** | 1.78 | 0.94 | **47 %** |
| ClickBench hits | 9.15 | 7.57 | **17 %** | 12.28 | 10.47 | **15 %** | 7.90 | 6.88 | **13 %** |

"Encodings chosen by size" is the smallest of dictionary, plain, delta and byte stream
split for every column of the Parquet file, and Protium's optimizer.

### Without pcodec

Parquet does not have pcodec. To see what that means, every use of
pcodec in Protium was replaced by what Parquet has too: deltas, bytes split by their
place, and zstd-3, whichever is smallest
([`scripts/without-pcodec.patch`](../scripts/without-pcodec.patch)). Protium files are
then smaller than Parquet by:

| zstd-3 | Protium | Protium without pcodec |
|---|---:|---:|
| DoNext, default encodings: median (range) | 50 % (33 to 83 %) | 47 % (35 to 84 %) |
| DoNext, encodings chosen by size: median (range) | 46 % (32 to 57 %) | 41 % (29 to 52 %) |
| ClickBench, default encodings | 17 % | 14 % |
| ClickBench, encodings chosen by size | 13 % | 8 % |

Without pcodec the DoNext files are 9 % larger with default encodings (median) and 7 % with
chosen ones. Far more comes from `decimal_float`, which stores the digits of decimal numbers
instead of their binary fractions: without that too, the median with default encodings falls
from 47 to 20 % (range -2 to 80 %). ClickBench has no floats.

### Speed

CPU time with one thread and default encodings, for the first 1 M rows of each
table, and 500,000 rows of the measurement reports and of ClickBench:

| table | compressor | Parquet: MB | read, ms | write, s | Protium: MB | read, ms | write, s |
|---|---|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell | zstd-3 | 16.95 | 66 | 0.40 | 8.56 | 55 | 0.51 |
| H-Bahn/cell | lz4 | 21.01 | 50 | 0.35 | 8.68 | 55 | 0.50 |
| Mobile/cell | zstd-3 | 36.14 | 120 | 0.77 | 12.21 | 109 | 0.89 |
| Mobile/cell | lz4 | 46.07 | 83 | 0.64 | 12.28 | 109 | 0.89 |
| Mobile/iperf | zstd-3 | 17.28 | 52 | 0.33 | 11.39 | 47 | 0.51 |
| Mobile/iperf | lz4 | 20.13 | 36 | 0.28 | 11.40 | 48 | 0.51 |
| Mobile/latency | zstd-3 | 39.09 | 148 | 1.02 | 24.12 | 161 | 1.43 |
| Mobile/latency | lz4 | 47.13 | 113 | 0.89 | 24.23 | 163 | 1.42 |
| measurement reports | zstd-3 | 20.81 | 95 | 0.58 | 7.08 | 69 | 0.57 |
| measurement reports | lz4 | 26.28 | 71 | 0.51 | 7.14 | 70 | 0.56 |
| ClickBench hits | zstd-3 | 63.95 | 295 | 1.34 | 54.22 | 224 | 1.42 |
| ClickBench hits | lz4 | 93.92 | 216 | 1.14 | 84.96 | 202 | 1.13 |

- **Reading with zstd**, Protium takes 0.7 to 1.1 times the CPU time of Parquet.
- **Reading with lz4**, Parquet is faster on the measurements: Protium takes 1.0 to 1.4
  times as long there, and 0.9 times on ClickBench. With lz4 instead of zstd, Parquet
  needs 24 to 31 % less time. Protium does not get faster on measurements, because
  most of the time goes into numbers, which use neither.
- **Writing** takes Protium 1.0 to 1.5 times as long with zstd, and 1.0 to 1.8 times with
  lz4.
- On measurements, lz4 therefore has no advantage in Protium. On ClickBench it reads 10 %
  faster, for files that are 57 % larger.

## Against csv.zst, Avro and ORC

**DoNext** (TU Dortmund, doi:10.17877/TUDODATA-2026-T6MYPO, version 2, CC BY 4.0) holds
5G/4G measurements as semicolon-separated CSV. "Avro + zstd" models how such reports are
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
| Mobile/iperf_data | 30.22 | 8.11 | 9.27 | 7.24 | 6.85 | 4.57 | **3.68** |
| Mobile/latency_data | 23.58 | 3.19 | 3.77 | 3.09 | 3.42 | 1.80 | **1.30** |
| Mobile/neighboring_data | 13.78 | 3.42 | 4.54 | 3.73 | 4.20 | 1.41 | **1.39** |
| static/cell_data | 19.62 | 0.86 | 0.62 | 0.42 | 0.72 | 0.12 | **0.11** |
| static/latency_data | 25.69 | 2.78 | 3.01 | 2.06 | 2.35 | 0.99 | **0.94** |

- With its default encodings, Protium is the smallest on all 11 files: 44 to 86 % smaller
  than `csv.zst`, 51 to 80 % than Avro + zstd, 37 to 71 % than ORC. For Parquet see
  [above](#against-parquet). The optimizer saves another 1 to 28 % (median 4 %).
- Most of the difference comes from floating-point columns (see [Against Vortex](#against-vortex)).
- pyarrow does not let ORC's level of zstd be set, so ORC has the default of its library.

## Against Vortex

[Vortex](https://github.com/vortex-data/vortex) is the closest competitor on
file size: its `compact` profile, like Protium, uses pcodec for numbers and zstd
for text. Its `default` profile uses neither. Measured with `vortex-data` 0.99.0, 100 k rows
per Protium stripe and Parquet row group. All formats get the same Arrow table.

### Plain tables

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
| Mobile/iperf_data | 6.847 | 6.815 | 4.824 | 4.573 | 3.685 | +23.6% |
| Mobile/latency_data | 3.419 | 4.080 | 1.948 | 1.800 | 1.304 | +33.1% |
| Mobile/neighboring_data | 4.196 | 3.014 | 1.693 | 1.410 | 1.394 | +17.7% |
| static/cell_data | 0.716 | 0.776 | 0.156 | 0.123 | 0.107 | +31.6% |
| static/latency_data | 2.350 | 2.136 | 1.050 | 0.993 | 0.944 | +10.1% |

Median +17.7 %. With the first 1 M rows of each file the median is +22.5 % (range
+7.3 % to +33.0 %). With its default encodings, too, Protium is smaller than `compact` on
all 11 files, by 5 to 35 %.

On ClickBench the two are close. The first 100,000 rows take 7.27 MB with Vortex `compact`,
7.57 MB with Protium's default encodings and 6.88 MB optimized.

Most of the lead comes from floating-point columns. Loggers print numbers as decimal
text, often with six significant digits, and `decimal_float` stores those digits
instead of the binary fraction. Averages repeat, so they go into dictionaries.

### Measurement reports

A nested table: 500,000 serving-cell rows from `Mobile`, each
with the list of neighbour cells from the same scan (410,962 in total):

| format | MB | vs vortex compact |
|---|---:|---:|
| avro + zstd-3 | 23.67 | +161.5% |
| parquet zstd-3 | 20.81 | +129.9% |
| vortex default | 17.50 | +93.3% |
| vortex compact | 9.05 | +0.0% |
| protium default | 7.08 | -21.8% |
| protium optimized | 6.89 | -23.9% |

"Avro + zstd-3" is how such reports are commonly stored; Protium needs 71 % less
space.

### Reading

Wall time / CPU time in milliseconds for reading a whole table into Arrow,
first 1 M rows of each file and 500,000 rows of the nested table. "One row" is the wall time
for a single row with all its columns, on average for 20 random ones:

| table | format | MB | 1 thread | 8 threads | one row |
|---|---|---:|---:|---:|---:|
| H-Bahn/cell | parquet zstd-3 | 16.95 | 69 / 68 | 16 / 82 | 4.5 |
| H-Bahn/cell | vortex compact | 9.27 | 21 / 72 | 18 / 81 | 1.2 |
| H-Bahn/cell | protium default | 8.56 | 56 / 56 | 11 / 73 | 1.6 |
| H-Bahn/cell | protium optimized | 8.23 | 68 / 68 | 14 / 87 | 2.1 |
| Mobile/cell | parquet zstd-3 | 36.14 | 120 / 120 | 26 / 144 | 3.6 |
| Mobile/cell | vortex compact | 15.67 | 30 / 108 | 20 / 123 | 1.1 |
| Mobile/cell | protium default | 12.21 | 111 / 111 | 25 / 132 | 2.3 |
| Mobile/cell | protium optimized | 11.90 | 134 / 134 | 22 / 158 | 2.7 |
| Mobile/iperf | parquet zstd-3 | 17.28 | 51 / 51 | 12 / 61 | 5.3 |
| Mobile/iperf | vortex compact | 12.22 | 16 / 56 | 15 / 56 | 1.7 |
| Mobile/iperf | protium default | 11.39 | 47 / 47 | 9 / 58 | 3.2 |
| Mobile/iperf | protium optimized | 9.32 | 58 / 58 | 11 / 70 | 3.9 |
| Mobile/latency | parquet zstd-3 | 39.09 | 140 / 146 | 29 / 176 | 4.6 |
| Mobile/latency | vortex compact | 21.28 | 49 / 175 | 33 / 200 | 1.5 |
| Mobile/latency | protium default | 24.12 | 161 / 161 | 29 / 195 | 3.0 |
| Mobile/latency | protium optimized | 16.42 | 186 / 185 | 35 / 239 | 4.1 |
| measurement reports | parquet zstd-3 | 20.81 | 93 / 93 | 24 / 108 | 10.7 |
| measurement reports | vortex compact | 9.05 | 26 / 103 | 22 / 134 | 1.2 |
| measurement reports | protium default | 7.08 | 69 / 68 | 14 / 86 | 2.7 |
| measurement reports | protium optimized | 6.89 | 84 / 84 | 17 / 101 | 3.1 |

- With one thread, optimized Protium takes 0.8 to 1.2 times the CPU time of Vortex
  `compact`. For Parquet see [above](#speed).
- Vortex uses more than one thread even when limited to one, so its wall time is lower
  there.
- For a single row, Protium reads one page of 16,384 rows in every column, and what the
  pages of a column share. It decodes numbers up to the row, and texts of the whole page.
  Vortex is 1.3 to 2.7 times as fast. pyarrow reads a whole row group of a Parquet file.

### Writing

Wall time / CPU time in seconds, with the same number of threads for
both formats, first 1 M rows of each file and 500,000 rows of the nested table:

| table | MB in memory | threads | vortex default | vortex compact | protium default | protium, schema given | protium optimized |
|---|---:|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell | 138 | 1 | 0.14 / 0.40 | 0.59 / 0.60 | 0.51 / 0.50 | 0.41 / 0.41 | 1.33 / 1.32 |
| H-Bahn/cell | 138 | 8 | 0.12 / 0.49 | 0.19 / 0.77 | 0.12 / 0.60 | 0.14 / 0.52 | 0.31 / 1.58 |
| Mobile/cell | 261 | 1 | 0.37 / 0.65 | 0.93 / 0.94 | 0.90 / 0.90 | 0.72 / 0.72 | 1.44 / 1.44 |
| Mobile/cell | 261 | 8 | 0.22 / 0.81 | 0.30 / 1.18 | 0.17 / 1.05 | 0.15 / 0.86 | 0.31 / 1.71 |
| Mobile/iperf | 108 | 1 | 0.13 / 0.35 | 0.52 / 0.53 | 0.51 / 0.50 | 0.35 / 0.35 | 1.53 / 1.53 |
| Mobile/iperf | 108 | 8 | 0.12 / 0.44 | 0.17 / 0.67 | 0.10 / 0.58 | 0.07 / 0.41 | 0.29 / 1.73 |
| Mobile/latency | 377 | 1 | 0.87 / 1.01 | 1.43 / 1.45 | 1.44 / 1.43 | 1.54 / 1.53 | 2.91 / 2.89 |
| Mobile/latency | 377 | 8 | 0.32 / 1.25 | 0.48 / 1.80 | 0.31 / 1.64 | 0.44 / 1.90 | 0.82 / 3.48 |
| measurement reports | 164 | 1 | 0.20 / 0.49 | 0.69 / 0.70 | 0.57 / 0.57 | 0.45 / 0.44 | 1.22 / 1.21 |
| measurement reports | 164 | 8 | 0.18 / 0.62 | 0.22 / 0.86 | 0.19 / 0.65 | 0.14 / 0.50 | 0.37 / 1.42 |

- With the default encodings, writing takes about as long as with Vortex `compact`.
- The optimizer costs time: with 8 threads, optimized Protium takes 1.0 to 1.7 times as long
  as Vortex `compact`; with one thread, 1.5 to 2.9 times. `write_table` measures encodings
  on 100,000 rows spread over the table. For many files of the same kind, choose the
  encodings once with `pyprotium.optimize_schema` and pass them as `schema`.
- Vortex `default` uses more than one thread even when limited to one.

### Many small files

Average bytes per file. The same nested table is cut into files
of the given number of rows. Protium has encodings that were chosen once, beforehand. The
last three columns keep the schema outside the file:

| rows per file | avro + zstd-3 | parquet zstd-3 | vortex compact | protium | avro records + zstd-3 | vortex compact, no schema | protium, shared schema |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 6,261 | 19,532 | 25,440 | 8,612 | 5,751 | 24,368 | 7,908 |
| 1,000 | 59,663 | 66,486 | 45,166 | 23,870 | 59,124 | 44,094 | 23,166 |
| 10,000 | 525,076 | 484,451 | 211,132 | 155,304 | 524,440 | 210,060 | 154,600 |
| 100,000 | 4,748,206 | 4,097,704 | 1,753,088 | 1,331,382 | 4,747,086 | 1,752,016 | 1,330,678 |

- With 100,000 rows per file Protium is 24 % smaller than Vortex, with 1,000 rows
  47 %, with 100 rows 66 %. The growing difference is per-file overhead.
- The encodings here were chosen on a sample of 100,000 rows. For small files, give
  `optimize-schema` some of the files instead of one large sample: it measures them one
  by one, and dictionaries that pay off in a large file cost space in a small one. With a
  sample of 100 rows, files of 100 rows are 8 % smaller.
- Keeping the schema outside saves only about 700 bytes per file, because the
  embedded schema is compressed. It is also not unique to Protium: Vortex can leave
  its schema out too (`exclude_dtype` in Rust). Its Python package cannot, so that
  column subtracts the size of the schema from the file.
- The first rows of the 11 DoNext tables, converted with the default encodings, against the same CSV
  file with `zstd -3`: with 100 rows, Protium is 1.7 to 2.3 times as large, with 300 rows 0.7 to 2.0
  times (median 1.0), with 500 rows 0.6 to 1.2 times (0.75), and with 1,000 rows 0.45 to 0.85 times
  (0.56).
- With 100 rows per file, Avro + zstd is smaller than every columnar format. For even fewer rows, a
  dictionary made with `zstd --train` helps: rows of two DoNext tables as CSV, JSON and Avro got 18
  to 38 % smaller with it in batches of 10 rows, and 10 to 19 % in batches of 32.

## Drive tests from four other sources

Eight tables of 4G/5G measurements from the TU Wien, Salzburg Research, University College
Cork (UCC) and the Technical University of Denmark (DTU).
[`BENCHMARKS.md`](BENCHMARKS.md#2-get-the-data) has the sources. All rows, 100,000 per stripe
and row group, sizes in MB:

| table | rows × columns | zstd-3: Parquet | Protium | smaller by | lz4: Parquet | Protium | smaller by | zstd-3, encodings chosen by size: Parquet | Protium | smaller by |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Vienna, phone, 4G | 596,543 × 20 | 15.24 | 7.38 | **52 %** | 21.32 | 7.40 | **65 %** | 9.47 | 5.43 | **43 %** |
| Vienna, phone, 5G | 164,144 × 20 | 2.26 | 1.21 | **46 %** | 2.82 | 1.23 | **57 %** | 1.53 | 0.74 | **51 %** |
| Vienna, scanner, 4G | 529,724 × 16 | 11.07 | 4.71 | **57 %** | 14.63 | 4.71 | **68 %** | 6.94 | 3.16 | **55 %** |
| Vienna, scanner, 5G | 1,602,718 × 18 | 13.66 | 9.90 | **28 %** | 16.04 | 9.91 | **38 %** | 11.66 | 6.65 | **43 %** |
| Salzburg 4G | 267,198 × 22 | 6.03 | 2.22 | **63 %** | 8.11 | 2.23 | **72 %** | 4.89 | 1.93 | **61 %** |
| UCC 4G | 174,523 × 21 | 1.62 | 0.82 | **49 %** | 2.43 | 0.83 | **66 %** | 1.08 | 0.75 | **31 %** |
| DTU 4G | 22,877 × 28 | 0.76 | 0.40 | **47 %** | 0.91 | 0.40 | **56 %** | 0.64 | 0.32 | **49 %** |
| UCC, simulated 4G | 196,000 × 15 | 1.98 | 1.21 | **39 %** | 2.25 | 1.21 | **46 %** | 1.82 | 1.16 | **36 %** |

### Drive tests without pcodec

All three comparisons above have pcodec in the Protium files, for numbers;
zstd or lz4 only follow for texts and dictionaries. Protium is smaller than Parquet by, median
and range, if pcodec is replaced as [above](#without-pcodec), and if floats are also stored as
they are instead of their decimal digits:

| compared with Parquet | Protium | without pcodec | also without `decimal_float` |
|---|---:|---:|---:|
| zstd-3, default encodings | 48 % (28 to 63 %) | 47 % (17 to 59 %) | 29 % (-18 to 40 %) |
| lz4, default encodings | 61 % (38 to 72 %) | 59 % (30 to 71 %) | 45 % (-4 to 60 %) |
| zstd-3, encodings chosen by size | 46 % (31 to 61 %) | 42 % (25 to 56 %) | 38 % (22 to 50 %) |

With chosen encodings, the files are 3 to 14 % larger without pcodec (median 9 %). With default
encodings it is not always the better choice: the two tables of phones in Vienna are 16 and 3 %
smaller without it.

### Drive tests against Vortex

Sizes in MB, and CPU time in milliseconds for reading a whole table
into Arrow with one thread:

| table | Vortex compact | Protium default | Protium optimized | optimized smaller by | read: Parquet zstd-3 | Protium zstd-3 | Parquet lz4 | Protium lz4 | Vortex compact | Protium optimized |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Vienna, phone, 4G | 6.96 | 7.38 | 5.43 | **22 %** | 42.9 | 39.8 | 27.0 | 40.8 | 42.6 | 34.5 |
| Vienna, phone, 5G | 1.00 | 1.21 | 0.74 | **26 %** | 10.9 | 10.1 | 8.6 | 10.4 | 8.6 | 12.8 |
| Vienna, scanner, 4G | 5.09 | 4.71 | 3.16 | **38 %** | 26.8 | 26.4 | 18.1 | 27.9 | 22.7 | 19.9 |
| Vienna, scanner, 5G | 11.76 | 9.90 | 6.65 | **43 %** | 69.2 | 77.2 | 55.0 | 81.2 | 61.8 | 54.3 |
| Salzburg 4G | 2.50 | 2.22 | 1.93 | **23 %** | 26.8 | 23.2 | 20.5 | 23.6 | 19.4 | 26.5 |
| UCC 4G | 1.27 | 0.82 | 0.75 | **41 %** | 16.2 | 17.0 | 13.6 | 17.2 | 14.6 | 18.9 |
| DTU 4G | 0.48 | 0.40 | 0.32 | **33 %** | 4.2 | 2.7 | 3.4 | 2.7 | 2.6 | 2.7 |
| UCC, simulated 4G | 1.34 | 1.21 | 1.16 | **14 %** | 7.2 | 8.8 | 5.6 | 8.9 | 8.9 | 11.9 |

- **Protium optimized is the smallest on all eight.** With its default encodings it is larger
  than Vortex `compact` on the two tables of phones in Vienna, by 6 and 21 %.
- **Reading** takes Protium 0.6 to 1.2 times as long as Parquet with zstd, and 0.8 to 1.6
  times with lz4. Optimized files take 0.8 to 1.5 times as long as Vortex `compact`.
- **These times are from the Apple M1 Max.** The next table is from a Linux server with an
  AMD EPYC 7642. There, the system needs a good part of the time to clear new memory. pyarrow
  keeps its memory for the next read. Protium gives it back, but asks for pages of 2 MB, which
  take less time. Vortex gets pages of 4 KB again for every read. In the last column, the C
  library keeps the memory, which helps Vortex most, see the
  [benchmark guide](BENCHMARKS.md#10-if-your-numbers-differ).

  | reading on the server, times as long, median and range | for every x86-64 CPU | with AVX2 | with AVX2, memory kept |
  |---|---:|---:|---:|
  | Protium against Parquet, zstd-3 | 1.2 (0.8 to 1.6) | 1.0 (0.7 to 1.4) | 1.0 (0.7 to 1.3) |
  | Protium against Parquet, lz4 | 1.6 (0.9 to 2.1) | 1.3 (0.8 to 1.7) | 1.3 (0.8 to 1.7) |
  | Protium optimized against Vortex `compact` | 1.0 (0.7 to 1.4) | 0.8 (0.6 to 1.2) | 1.2 (1.0 to 1.5) |

  These are the fastest of several reads in a process. Many programs read a table only once.
  The next table is about the first read, with one thread: the CPU time in milliseconds, and by
  how many MiB the process grows, while it has the table and after it has dropped it.

  | first read on the server, with AVX2, zstd-3 | table, MiB | Parquet: ms | MiB with the table | MiB after it | Protium: ms | MiB with the table | MiB after it |
  |---|---:|---:|---:|---:|---:|---:|---:|
  | Vienna, phone, 4G | 90 | 80 | 160 | 175 | 63 | 90 | 8 |
  | Vienna, scanner, 5G | 216 | 134 | 328 | 379 | 130 | 216 | 11 |
  | UCC, simulated 4G | 29 | 14 | 38 | 50 | 22 | 29 | 5 |
  | DTU 4G | 5 | 7 | 8 | 22 | 4 | 5 | 5 |

  Wheels of the Python package contain both libraries and choose by the CPU. For other builds,
  see the [command line guide](CLI.md#faster-builds-for-x86-64).
- Protium was developed with some of these tables too: it knows the times of UCC, such as
  `2017.12.14_17.49.58`, and Vienna's columns that describe a cell were an example for storing
  columns that repeat together as one table.

## SQL queries

Wall time of the whole command `protium sql` in milliseconds, on 1 M rows of ClickBench,
median of 10 runs. Starting the program and
planning a query takes 9 of them:

| Query | 8 stripes (default) | 100 stripes | 1 stripe | What it reads |
|---|---:|---:|---:|---|
| `SELECT count(*) FROM hits` | 9 | 10 | 10 | only the footer |
| `SELECT max(EventTime), min(EventTime) FROM hits` | 10 | 10 | 10 | only the footer and statistics |
| `SELECT WatchID, EventTime FROM hits LIMIT 5` | 10 | 10 | 10 | two columns: one page per thread |
| `SELECT * FROM hits LIMIT 5` | 30 | 29 | 47 | all 105 columns: one page per thread |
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
  only in pages with a match. That is why a single row with all 105 columns takes only about
  twice as long as one with two.
- **A query uses as many threads as the session wants**, each with one stripe at a time. A
  file with a single stripe is read by one thread.
- **Bloom filters help little here.** They let a lookup skip whole stripes, but on this file
  reading the filter column takes only a few milliseconds. The three of
  `--bloom WatchID,UserID,URLHash` add 2.2 MB to a file of 101.6 MB. They pay off for files
  with many more rows.

## Memory and size by rows per stripe

`convert` reads a Parquet file and writes one stripe after the other, so its memory depends on
the rows per stripe and not on the file:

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
file. CSV and JSON files are first read as a whole to find the types, unless `--schema` has
them. A JSON file that is one large array is always read as a whole.

## Single arrays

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

## Size of the metadata

For a 1 M-row × 105-column `.protium` file with default writer settings:

| Component | Size | % of file | Notes |
|---|---:|---:|---|
| Schema header (zstd-compressed JSON) | 1.1 KB | < 0.01 % | `METADATA_ZSTD_LEVEL = 3` |
| Body (encoded column data) | 97.1 MB | > 99 % | Per-column pipeline output |
| Footer and metadata blocks | 86 KB; 67 KB with one stripe, 0.27 MB with 100 | < 0.3 % | Where the pages are, minima, maxima and small sets of distinct values |
| Per-stripe min/max stats | included above | — | a few bytes per leaf |
| Per-stripe distinct values | included above | — | At most 256 values and 8 KB of text per column per stripe |
| Bloom filters | 0 by default | — | Opt-in per column; ~1.2 bytes per distinct value per stripe, between the data and the metadata |

`protium stats` on the file with 100 stripes takes 13 ms: sizes, minima and maxima come from the
metadata. Data is only read for columns without statistics.

## Limits

- **All coders are scalar.** Bit-packing with SIMD instructions (the TurboPFor family) is not
  implemented.
- **Single rows** take longer than with Vortex, because pages are larger ([times](#reading)).
- **Only local files.** The program cannot open files in S3 or similar stores. The library reads
  everything that has `Read` and `Seek`.
