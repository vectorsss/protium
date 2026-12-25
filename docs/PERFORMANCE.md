# Performance

Times are for the machine below and vary by about 10 %. The commands that produce the
numbers are next to them.

> **In short**: on the 11 files of the DoNext 5G/4G measurements, optimized Protium files
> are 47 to 86 % smaller than Parquet with zstd (median 60 %), 45 to 75 % smaller than
> ORC, 61 to 83 % smaller than Avro with zstd, and smaller than Vortex `compact` on
> every file (median 18 %, and 23 % with a million rows per file). The default encodings
> come close: the optimizer saves another 2 to 28 % (median 5 %). On ClickBench web
> analytics Protium is 35 % smaller than Parquet. Reading a whole table takes about as
> much CPU time as with Vortex `compact` or Parquet.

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

At 100,000 rows × 105 columns. The report itself shows units of 2^20 bytes:

| Format / Configuration | MB | vs csv | vs parquet/snappy |
|---|---:|---:|---:|
| **protium optimized** | **6.32** | 15.1 × | **2.02 ×** |
| protium optimized (10k-row stripes) | 6.97 | 13.7 × | 1.83 × |
| protium default | 7.57 | 12.6 × | 1.68 × |
| protium default (10k-row stripes) | 7.97 | 12.0 × | 1.60 × |
| zstd-3 on the raw bytes of the columns | 8.27 | 11.5 × | 1.54 × |
| parquet (zstd-3) | 9.69 | 9.8 × | 1.32 × |
| protium optimized (lz4 instead of zstd) | 10.48 | 9.1 × | 1.22 × |
| parquet (lz4_raw) | 12.34 | 7.7 × | 1.03 × |
| lz4 on the raw bytes of the columns | 12.43 | 7.7 × | 1.02 × |
| parquet (snappy) | 12.74 | 7.5 × | 1.00 × |
| csv.zst (zstd-3) | 13.09 | 7.3 × | 0.97 × |
| ndjson.zst (zstd-3) | 14.99 | 6.4 × | 0.85 × |
| avro (deflate) | 15.90 | 6.0 × | 0.80 × |
| csv | 95.28 | 1.0 × | 0.13 × |
| ndjson | 249.78 | 0.4 × | 0.05 × |

- Protium is 35 % smaller than Parquet with zstd, and 24 % smaller than zstd on the raw
  bytes. With 10,000 rows it is 30 % smaller than Parquet (668 KB and 954 KB).
- The optimizer saves 17 % here, mostly by storing columns that repeat together as one
  table, and with a higher level of zstd for texts.
- Stripes of 10,000 rows cost 10 %. In return, queries can skip more.
- lz4 instead of zstd makes the files 66 % larger.
- In catalog mode a file is about 1 KB smaller, because the schema is stored elsewhere.

## 1.5 DoNext 5G/4G — vs csv.zst, Avro, Parquet and ORC

**DoNext** (TU Dortmund, doi:10.17877/TUDODATA-2026-T6MYPO, CC BY 4.0) holds 5G/4G
measurements as semicolon-separated CSV. "Avro + zstd" models how such reports are
commonly stored: Avro without compression, then zstd-3 over the file. Parquet and ORC
are written by pyarrow with zstd, all rows in one row group. The first 100,000 rows of
each file (or all, if it has fewer), sizes in MB:

| file | raw csv | csv.zst | avro + zstd | parquet | orc | protium default | protium optimized | smaller than parquet |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell_data | 19.70 | 4.18 | 5.07 | 3.34 | 3.78 | 1.66 | **1.60** | 52% |
| H-Bahn/datarate_data | 22.42 | 6.32 | 7.31 | 5.18 | 5.01 | 2.82 | **2.73** | 47% |
| H-Bahn/iperf_data | 22.26 | 6.33 | 7.32 | 5.22 | 5.04 | 2.83 | **2.75** | 47% |
| H-Bahn/latency_data | 23.74 | 2.17 | 2.45 | 1.80 | 2.16 | 1.03 | **0.92** | 49% |
| H-Bahn/neighboring_data | 11.84 | 2.84 | 4.06 | 3.69 | 3.55 | 1.33 | **1.31** | 65% |
| Mobile/cell_data | 18.47 | 3.31 | 4.08 | 3.42 | 2.85 | 1.10 | **1.06** | 69% |
| Mobile/iperf_data | 28.75 | 7.70 | 8.71 | 6.40 | 6.88 | 3.94 | **3.40** | 47% |
| Mobile/latency_data | 23.58 | 3.19 | 3.77 | 3.42 | 3.09 | 1.80 | **1.30** | 62% |
| Mobile/neighboring_data | 12.46 | 1.61 | 1.97 | 1.93 | 1.64 | 0.71 | **0.58** | 70% |
| static/cell_data | 19.62 | 0.86 | 0.62 | 0.72 | 0.42 | 0.12 | **0.10** | 86% |
| static/latency_data | 25.69 | 2.78 | 3.01 | 2.35 | 2.06 | 0.99 | **0.94** | 60% |

- Optimized Protium is the smallest on all 11 files: 54 to 88 % smaller than
  `csv.zst`, 61 to 83 % than Avro + zstd, 47 to 86 % than Parquet, 45 to 75 %
  than ORC.
- Most of the difference comes from floating-point columns (see §1.6).
- Parquet and Protium use zstd level 3, but the optimizer takes level 7 for a column where
  that saves more than 3 %. With level 7 for everything, Parquet files are 1 to 8 % smaller
  here and 7 % on ClickBench. pyarrow does not let ORC's level be set.

```bash
cargo build --release --features cli
pip install pyarrow fastavro
scripts/donext_benchmark_all.sh /path/to/DoNext 100000          # csv.zst and Avro
python3 scripts/donext_format_comparison.py /path/to/DoNext 100000   # Parquet and ORC
```

## 1.6 DoNext — vs Vortex

[Vortex](https://github.com/vortex-data/vortex) is the closest competitor on
file size: its `compact` profile, like Protium, uses pcodec for numbers and zstd
for text. Measured with `vortex-data` 0.98.0, 100 k rows
per Protium stripe and Parquet row group. All formats get the same Arrow table,
and every file is read back and compared with it.

**Protium is smaller on all 11 files.** First 100 k rows of each file, sizes
in MB:

| file | parquet zstd-3 | vortex default | vortex compact | protium default | protium optimized | optimized vs compact |
|---|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell_data | 3.339 | 2.929 | 1.780 | 1.663 | 1.597 | +10.3% |
| H-Bahn/datarate_data | 5.184 | 4.409 | 2.964 | 2.822 | 2.732 | +7.8% |
| H-Bahn/iperf_data | 5.220 | 4.505 | 2.965 | 2.829 | 2.748 | +7.3% |
| H-Bahn/latency_data | 1.795 | 2.119 | 1.580 | 1.034 | 0.921 | +41.7% |
| H-Bahn/neighboring_data | 3.692 | 2.718 | 1.599 | 1.330 | 1.310 | +18.1% |
| Mobile/cell_data | 3.419 | 2.686 | 1.377 | 1.103 | 1.056 | +23.3% |
| Mobile/iperf_data | 6.404 | 6.145 | 4.136 | 3.938 | 3.396 | +17.9% |
| Mobile/latency_data | 3.419 | 4.080 | 1.948 | 1.800 | 1.298 | +33.3% |
| Mobile/neighboring_data | 1.935 | 3.253 | 1.047 | 0.710 | 0.580 | +44.6% |
| static/cell_data | 0.716 | 0.776 | 0.156 | 0.123 | 0.103 | +33.7% |
| static/latency_data | 2.350 | 2.136 | 1.050 | 0.993 | 0.941 | +10.3% |

Median +18.1 %. With the first 1 M rows of each file the median is +22.5 % (range
+7.3 % to +41.3 %).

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
| protium optimized | 6.88 | -24.2% |

"Avro + zstd-3" is how such reports are commonly stored; Protium needs 71 % less
space.

**Reading.** Wall time / CPU time in milliseconds for reading a whole table into Arrow,
first 1 M rows of each file and 500,000 rows of the nested table. "One row" is the wall time
for a single row with all its columns, on average for 20 random ones:

| table | format | MB | 1 thread | 8 threads | one row |
|---|---|---:|---:|---:|---:|
| H-Bahn/cell | parquet zstd-3 | 16.95 | 72 / 72 | 14 / 86 | 4.0 |
| H-Bahn/cell | vortex compact | 9.27 | 20 / 75 | 13 / 84 | 1.7 |
| H-Bahn/cell | protium default | 8.56 | 65 / 65 | 12 / 85 | 2.3 |
| H-Bahn/cell | protium optimized | 8.22 | 69 / 69 | 13 / 93 | 2.4 |
| Mobile/cell | parquet zstd-3 | 36.14 | 134 / 135 | 26 / 158 | 3.6 |
| Mobile/cell | vortex compact | 15.67 | 21 / 104 | 20 / 123 | 1.4 |
| Mobile/cell | protium default | 12.21 | 123 / 123 | 21 / 157 | 2.9 |
| Mobile/cell | protium optimized | 11.88 | 133 / 133 | 22 / 166 | 2.9 |
| Mobile/iperf | parquet zstd-3 | 16.26 | 53 / 53 | 11 / 60 | 4.4 |
| Mobile/iperf | vortex compact | 11.72 | 14 / 45 | 14 / 47 | 2.4 |
| Mobile/iperf | protium default | 10.43 | 47 / 47 | 8 / 60 | 3.7 |
| Mobile/iperf | protium optimized | 8.70 | 48 / 48 | 9 / 62 | 4.0 |
| Mobile/latency | parquet zstd-3 | 39.09 | 165 / 171 | 28 / 198 | 4.6 |
| Mobile/latency | vortex compact | 21.28 | 38 / 167 | 30 / 203 | 2.0 |
| Mobile/latency | protium default | 24.12 | 180 / 180 | 31 / 232 | 4.0 |
| Mobile/latency | protium optimized | 16.33 | 180 / 180 | 32 / 240 | 4.1 |
| measurement reports | parquet zstd-3 | 20.70 | 99 / 99 | 21 / 110 | 9.6 |
| measurement reports | vortex compact | 9.08 | 22 / 94 | 19 / 130 | 1.5 |
| measurement reports | protium default | 7.09 | 77 / 77 | 15 / 98 | 3.3 |
| measurement reports | protium optimized | 6.88 | 84 / 84 | 16 / 106 | 3.3 |

- With one thread, optimized Protium takes 0.9 to 1.3 times the CPU time of Vortex
  `compact`, and 0.8 to 1.1 times that of Parquet.
- Vortex uses more than one thread even when limited to one, so its wall time is lower
  there.
- For a single row, Protium decodes one page of 16,384 rows in every column, and what the
  pages of a column share. Vortex is 1.4 to 2.2 times as fast. pyarrow reads a whole row
  group of a Parquet file.

**Writing.** Wall time / CPU time in seconds, with the same number of threads for
both formats, first 1 M rows of each file and 500,000 rows of the nested table:

| table | MB in memory | threads | vortex default | vortex compact | protium default | protium, schema given | protium optimized |
|---|---:|---:|---:|---:|---:|---:|---:|
| H-Bahn/cell | 138 | 1 | 0.11 / 0.37 | 0.56 / 0.58 | 0.49 / 0.49 | 0.44 / 0.44 | 1.37 / 1.37 |
| H-Bahn/cell | 138 | 8 | 0.12 / 0.46 | 0.17 / 0.71 | 0.08 / 0.54 | 0.11 / 0.53 | 0.28 / 1.53 |
| Mobile/cell | 261 | 1 | 0.29 / 0.63 | 0.90 / 0.92 | 0.87 / 0.86 | 0.71 / 0.71 | 1.43 / 1.43 |
| Mobile/cell | 261 | 8 | 0.20 / 0.77 | 0.26 / 1.10 | 0.15 / 1.01 | 0.14 / 0.82 | 0.29 / 1.64 |
| Mobile/iperf | 97 | 1 | 0.10 / 0.28 | 0.41 / 0.42 | 0.45 / 0.45 | 0.31 / 0.31 | 1.54 / 1.53 |
| Mobile/iperf | 97 | 8 | 0.09 / 0.35 | 0.12 / 0.52 | 0.09 / 0.52 | 0.06 / 0.36 | 0.29 / 1.74 |
| Mobile/latency | 377 | 1 | 0.76 / 0.96 | 1.36 / 1.39 | 1.39 / 1.39 | 1.54 / 1.54 | 2.91 / 2.90 |
| Mobile/latency | 377 | 8 | 0.28 / 1.18 | 0.40 / 1.71 | 0.27 / 1.59 | 0.39 / 1.88 | 0.72 / 3.43 |
| measurement reports | 162 | 1 | 0.28 / 0.43 | 0.61 / 0.63 | 0.54 / 0.54 | 0.46 / 0.46 | 1.24 / 1.24 |
| measurement reports | 162 | 8 | 0.14 / 0.55 | 0.18 / 0.78 | 0.17 / 0.58 | 0.14 / 0.49 | 0.37 / 1.38 |

- With the default encodings, writing takes about as long as with Vortex `compact`.
- The optimizer costs time: with 8 threads, optimized Protium takes 1.1 to 2.4 times as long
  as Vortex `compact`; with one thread, 1.6 to 3.8 times. `write_table` measures encodings
  on 100,000 rows spread over the table. For many files of the same kind, choose the
  encodings once with `pyprotium.optimize_schema` and pass them as `schema`.
- Vortex `default` uses more than one thread even when limited to one.

**Many small files**, average bytes per file, each written with default options. The same nested table is cut into
files of the given number of rows. The last three columns keep the schema outside
the file:

| rows per file | avro + zstd-3 | parquet zstd-3 | vortex compact | protium | avro records + zstd-3 | vortex compact, no schema | protium, shared schema |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 6,261 | 19,199 | 25,407 | 8,502 | 5,752 | 24,343 | 7,796 |
| 1,000 | 59,741 | 65,574 | 45,110 | 23,529 | 59,214 | 44,046 | 22,823 |
| 10,000 | 524,095 | 475,782 | 208,371 | 155,163 | 523,550 | 207,307 | 154,457 |
| 100,000 | 4,745,432 | 4,036,805 | 1,735,336 | 1,317,261 | 4,743,313 | 1,734,272 | 1,316,555 |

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

As Parquet with zstd level 3 and 131,072 rows per row group, the same table takes 114.8 MB.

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
python3 scripts/vortex_comparison.py flat /path/to/DoNext            # also: nested, small, write, read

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
