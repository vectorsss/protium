# Changelog

All notable changes to this project are documented here. The format is based
on [Keep a Changelog](https://keepachangelog.com/); the project follows
[Semantic Versioning](https://semver.org/) with the usual pre-1.0 caveat —
**0.x minor releases may include breaking changes of the API and of the file format.** Files
of stable releases, from 1.0 on, will stay readable for the long term.

## [Unreleased]

### Changed
- Reading takes 5 to 15 % less CPU time with default encodings (nine tables). Bits are unpacked
  faster, and the pages of a column are decoded into one buffer. The files stay the same.
- On Linux, the first read of a table in Python takes 19 to 42 % less CPU time (four tables).
  Numbers are decoded straight into the arrays, whose memory comes in large blocks with pages
  of 2 MB. The process needs no more memory than before, and gives nearly all of it back.
- Reading a single row takes up to 30 % less time. Numbers are decoded only up to the last row
  that is needed, not to the end of the page.
- The CLI is half as large: 58 instead of 114 MB with SQL, and 8 MB without.
- The repository is at <https://github.com/protium-data/protium>. The old address leads there.
- The supported systems are Linux and macOS, on x86-64 and ARM. Windows is not supported.
- The README is short. [`docs/CLI.md`](docs/CLI.md) describes the program, and
  [`docs/LIBRARY.md`](docs/LIBRARY.md) the library. The help of the program is easier to read.

### Added
- Python wheels for x86-64 contain a second library for CPUs with AVX2, which can read about 20 %
  faster, depending on the data. `import pyprotium` chooses the right one.
- The guides say how to compile the CLI and your own programs for CPUs with AVX2.
- `BlockCoder::decode_joined`, `decode_into` and `decode_start`, which a coder can implement to
  save copies, or to stop early.
- [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md), a guide to reproduce all measurements.
- [`data/`](data/README.md): two tables of real 4G measurements (CC BY 4.0) for tests and
  benchmarks. They are in the repository, not in the package.

### Fixed
- Python: `write_table` with a `schema` whose units of time or decimal scales differ from those
  of the table wrote wrong values: 5 seconds became 5 milliseconds. They are converted now,
  and it is an error if that would change a value.
- Python: with pyarrow 14 and 15, `write_table` failed with an `AttributeError`. The package
  needs pyarrow 16 or later, and says so if it finds an older one.

## [0.1.0] - 2026-12-25

The first release.

### Compression
- Typed pipelines of coders: `delta`, `delta_of_delta`, `leb128`, `rle`, `deltamin`,
  `bitpack_fixed`, `bitpack_auto`, `gorilla`, `elias_fano`, `zstd`, `lz4`, `snappy`,
  `pcodec`, `decimal_float` for floats that come from decimal text, `datetime_text` for
  dates and times that are text, and `uuid`.
- `protium::compress` and `protium::decompress` for single arrays, without a schema.
- An optimizer that chooses the encoding of every column by measuring candidates on a
  sample, for one file or for several files of the same kind.
- Columns that repeat together, such as the operator, frequency and ID of a cell, can be
  stored as a table of their distinct rows and a number per row.

### Types
- Integers, `f16`, `f32`, `f64`, `Bool`, `Utf8`, `Binary`, `Decimal128`, `Decimal256`,
  `Date`, `Datetime`, `Time`, `Duration` and `Uuid`.
- `Struct`, `List`, `Map`, `Nullable`, `Union` and `Dictionary`, nested in any way.

### Files
- `.protium` files with the schema inside, or with a reference to a shared catalog of
  schemas.
- Stripes of 131,072 rows unless asked for others, so that large inputs need little memory,
  with minimum, maximum, null count and small sets of distinct values, so that
  queries can skip them. Bloom filters for the columns that ask for them.
- Checksums over the schema, the footer and every page.
- Files say which version wrote them.
- Files are written from start to end, so they can go into a pipe or an upload.
- A description of every byte in `docs/FORMAT.md`, and of how later versions may add to it.
- Files of later versions can be read as far as this one understands them: a column with an
  unknown type or coder does not hide the others.
- Reading and copying single columns without touching the others, and reading any range of
  rows without decoding whole stripes.

### Import, export and queries
- CSV, JSON, Avro and Parquet in both directions, nested data included.
- Records in BER and DER, such as the charging records in 3GPP TS 32.298, with the ASN.1
  modules that describe them. Files can have the headers of TS 32.297.
- A schema can be used for many files. Values that do not fit it widen the type of the
  column with a warning, or are an error with `--strict-schema`. For CSV files it also
  keeps the texts that mean null.
- An Arrow bridge that hands over numbers and texts without copying them, and SQL through a
  DataFusion `TableProvider`. Record batches can be read on several threads. SQL queries
  read the columns of their filters first, and the others only where rows match.
- The `protium` command: `convert`, `infer-schema`, `optimize-schema`, `compare`, `slice`,
  `verify`, `stats`, `catalog` and `sql`.
- In the repository, but not in this crate: Python bindings and a DuckDB extension.
