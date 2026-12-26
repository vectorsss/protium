# Protium

[![CI](https://github.com/protium-data/protium/actions/workflows/ci.yml/badge.svg)](https://github.com/protium-data/protium/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/protium.svg)](https://crates.io/crates/protium)
[![docs.rs](https://img.shields.io/docsrs/protium)](https://docs.rs/protium)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-DEA584.svg?logo=rust)](Cargo.toml)
[![Python 3.9+](https://img.shields.io/badge/python-3.9%2B-3776AB.svg)](python/README.md)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Claude Code](https://img.shields.io/badge/built%20with-Claude%20Code-D97757.svg)

**Small files for structured data, queryable with SQL.** Protium is a columnar file format,
`.protium`, with a command line program, a Rust library, a Python package and a DuckDB extension.

- 🗜️ **Small.** An encoding for every column, chosen by measuring if you like.
- 🔎 **Queryable.** SQL through DataFusion. Filters skip the parts of a file that cannot match, and
  a query for a single row reads only a small part of the file. `count(*)`, `min` and `max` of a
  whole table usually need no data at all.
- 🔄 **Connected.** Converts CSV, JSON, Avro and Parquet in both directions, nested data included,
  and reads and writes Arrow tables in Rust and Python. Reads records in BER and DER too, such as
  the charging records of mobile networks.
- 📐 **One schema for all files of a kind.** It says how every column is typed and encoded. Values
  that do not fit are reported.
- 🗄️ **Made to be kept**, from version 1.0 on. [A description of every byte](docs/FORMAT.md), and
  checksums over the schema, the metadata and every page.

Sizes in MB, for the first 100,000 rows of real tables. Everything is compressed with zstd level 3,
and both formats have their default encodings:

| Table | csv.zst | Parquet | Protium | smaller than Parquet |
|---|---:|---:|---:|---:|
| 5G measurements (DoNext `H-Bahn/cell_data`) | 4.18 | 3.34 | **1.66** | 50 % |
| 5G measurements (DoNext `Mobile/cell_data`) | 3.31 | 3.42 | **1.10** | 68 % |
| Web analytics (ClickBench, 105 columns) | 13.09 | 9.15 | **7.57** | 17 % |

[DoNext](https://doi.org/10.17877/TUDODATA-2026-T6MYPO) has 4G and 5G measurements of TU Dortmund.
On all its 11 tables, Protium is 33 to 83 % smaller than Parquet. With encodings chosen by
measuring, it is 7 to 42 % smaller than the `compact` files of
[Vortex](https://github.com/vortex-data/vortex), another columnar format, which chooses them too.

Reading a whole table takes about as much CPU time as with Parquet, or a little more:

| CPU time for reading, Parquet = 1 | zstd | lz4 |
|---|---:|---:|
| Apple M1 Max, six tables | 0.7 to 1.1 | 0.9 to 1.4 |
| x86-64 server, median of eight other tables | 1.2 | 1.6 |
| the same, [built for AVX2](docs/CLI.md#faster-builds-for-x86-64) | 1.0 | 1.3 |

Writing takes 1.0 to 1.8 times as long as with Parquet. [PERFORMANCE.md](docs/PERFORMANCE.md) has
all numbers, and [BENCHMARKS.md](docs/BENCHMARKS.md) shows how to get them yourself.

> **Status:** before 1.0. The API and the file format may change between 0.x versions, so keep the
> originals of your data for now. Files of stable versions, from 1.0 on, will stay readable for the
> long term.
>
> **Systems:** Linux and macOS, on x86-64 and ARM.
>
> **Name:** protium is hydrogen-1, the lightest atom.

## Command line

Cargo builds the program from its source code. This needs [Rust](https://rustup.rs) 1.88 or later,
and takes a few minutes:

```bash
cargo install protium --locked --features cli,datafusion
```

```console
$ cat events.csv
ts,user_id,event_type,amount
2026-01-01T08:00:00Z,17,view,
2026-01-01T08:00:02Z,42,buy,19.90
2026-01-01T08:00:05Z,17,buy,5.25
2026-01-02T09:30:00Z,8,view,
2026-01-02T09:31:10Z,42,buy,7.00
2026-01-03T07:15:00Z,17,share,
$ protium convert events.csv -o events.protium
wrote 'events.protium'
$ protium sql "SELECT event_type, count(*) AS n, sum(amount) AS total
>     FROM events GROUP BY event_type ORDER BY event_type" events.protium
+------------+---+-------+
| event_type | n | total |
+------------+---+-------+
| buy        | 3 | 32.15 |
| share      | 1 |       |
| view       | 2 |       |
+------------+---+-------+
$ protium convert events.protium -o events.parquet
wrote 'events.parquet'
```

`protium convert --optimize` measures the encodings for even smaller files, and `protium stats`
shows what every column needs. More in the [command line guide](docs/CLI.md).

## Python

The package `pyprotium` reads and writes pyarrow tables and pandas data frames. It is not on PyPI
yet; [python/README.md](python/README.md) says how to build it.

```python
import pyprotium

table = pyprotium.read_table("events.protium", columns=["user_id", "amount"])
print(table.to_pandas())
pyprotium.write_table("copy.protium", table)
```

## Rust

```toml
[dependencies]
protium = "0.1"
```

```rust
use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, ColumnData, ColumnSpec, DataType, LogicalColumn, LogicalType, ProtiumReader,
    ProtiumWriter, Schema,
};
use std::fs::File;

fn main() -> protium::Result<()> {
    let number = LogicalType::Primitive { data_type: DataType::F64 };
    let schema = Schema::new(vec![
        ColumnSpec::new("city", LogicalType::Utf8, default_encodings(&LogicalType::Utf8)),
        ColumnSpec::new("degrees", number.clone(), default_encodings(&number)),
    ]);
    let degrees = LogicalColumn::Primitive(ColumnData::F64(vec![4.5, 13.0, 5.5]));
    let registry = CoderRegistry::default();
    let path = std::env::temp_dir().join("weather.protium");

    let mut writer = ProtiumWriter::new(File::create(&path)?, schema, &registry)?;
    writer.write_column("city", LogicalColumn::utf8(["Oslo", "Rome", "Oslo"])?)?;
    writer.write_column("degrees", degrees.clone())?;
    writer.finish()?;

    let mut reader = ProtiumReader::new(File::open(&path)?, &registry)?;
    assert_eq!(reader.row_count(), 3);
    assert_eq!(reader.read_column("degrees")?, degrees);
    Ok(())
}
```

The [library guide](docs/LIBRARY.md) goes on with nulls, nested types, large files, threads, Arrow
and SQL in your own program.

## DuckDB

The extension reads `.protium` files in DuckDB 2.0. [duckdb/README.md](duckdb/README.md) says how to
build it. Start DuckDB with `duckdb -unsigned`, because the extension is not signed:

```sql
LOAD 'duckdb/protium_duckdb.duckdb_extension';
SELECT event_type, count(*) FROM read_protium('events.protium') GROUP BY event_type;
```

## When not to use Protium

- **Many small files.** Protium needs rows to save space. Files with 100 rows of the DoNext tables
  are about twice as large as the same CSV with zstd. With 500 rows most of them are smaller, and
  with 1,000 rows all, by 15 to 55 %. So collect small batches into larger files, or
  [compress them with zstd](docs/PERFORMANCE.md#many-small-files).
- **Data that changes.** A file is written once. Rows cannot be added or changed later.
- **Files for everybody.** Most tools for data read Parquet. Protium files need Protium's own
  program, library, Python package or DuckDB extension. `protium convert` gives you the Parquet file
  when you need one.

## Documents

| Document | For |
|---|---|
| [Command line guide](docs/CLI.md) | Converting, schemas, SQL, and all options of `protium` |
| [Library guide](docs/LIBRARY.md) | The Rust library, with complete programs. [docs.rs](https://docs.rs/protium) has every function |
| [Python package](python/README.md) | `pyprotium` |
| [DuckDB extension](duckdb/README.md) | `read_protium` |
| [Performance](docs/PERFORMANCE.md) | Size, speed and memory, compared with Parquet, Vortex, Avro, ORC and CSV |
| [Benchmark guide](docs/BENCHMARKS.md) | How to measure all of this yourself: data, commands, rules |
| [File format](docs/FORMAT.md) | Every byte of a `.protium` file |
| [Changelog](CHANGELOG.md) | What changed in every version |
| [Contributing](CONTRIBUTING.md) | How to build, test and change Protium |

Found a problem, or miss something? [Open an issue](https://github.com/protium-data/protium/issues).

## License

[MIT](LICENSE)
