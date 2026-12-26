# DuckDB extension

`read_protium` reads `.protium` files in [DuckDB](https://duckdb.org) 2.0 or later:

```sql
SELECT event_type, count(*) FROM read_protium('events.protium') GROUP BY event_type;
```

## Build and load it

This needs [Rust](https://rustup.rs) 1.88 or later, and takes about a minute:

```bash
git clone https://github.com/protium-data/protium && cd protium
bash duckdb/packaging/package.sh
```

The result is `duckdb/protium_duckdb.duckdb_extension`, for the system and the CPU of this computer.
It must keep this name. DuckDB loads extensions that are not signed only if you allow it:

```bash
duckdb -unsigned -c "LOAD 'duckdb/protium_duckdb.duckdb_extension'; SELECT * FROM read_protium('events.protium');"
```

In Python:

```python
import duckdb

con = duckdb.connect(config={"allow_unsigned_extensions": "true"})
con.execute("LOAD 'duckdb/protium_duckdb.duckdb_extension'")
print(con.execute("SELECT count(*) FROM read_protium('events.protium')").fetchall())
```

`INSTALL 'duckdb/protium_duckdb.duckdb_extension';` copies the extension into DuckDB's own folder.
After that, `LOAD protium_duckdb;` is enough, from every folder.

## What it can do

- It reads only the columns that a query needs.
- **It reads all rows of them.** DuckDB does not tell extensions of this kind what is in `WHERE`,
  and filters the rows afterwards. To find a few rows in a large file, use [`protium
  sql`](../docs/CLI.md#sql), which skips the parts that cannot match.
- Every call reads one local file. For several files, use `UNION ALL`. Patterns such as `*.protium`,
  addresses, and `SELECT * FROM 'events.protium'` do not work.
- Files that were written [with `--catalog`](../docs/CLI.md#catalog) need the directory with the
  schemas: `read_protium('events.protium', catalog := 'schemas')`.
- It does not write `.protium` files. `protium convert` makes them from CSV, JSON, Parquet and Avro.

## Types

| Protium | DuckDB |
|---|---|
| `I8`, `I16`, `I32`, `I64` | `TINYINT`, `SMALLINT`, `INTEGER`, `BIGINT` |
| `U8`, `U16`, `U32`, `U64` | `UTINYINT`, `USMALLINT`, `UINTEGER`, `UBIGINT` |
| `F16`, `F32`; `F64` | `FLOAT`; `DOUBLE` |
| `Bool`, `Utf8`, `Binary`, `Uuid` | `BOOLEAN`, `VARCHAR`, `BLOB`, `UUID` |
| `Decimal128`, `Decimal256` | `DECIMAL`; `VARCHAR` with more than 38 digits |
| `Date` in days; in milliseconds | `DATE`; `BIGINT` |
| `Datetime` without a time zone | `TIMESTAMP_S`, `TIMESTAMP_MS`, `TIMESTAMP`, `TIMESTAMP_NS` |
| `Datetime` with a time zone | `TIMESTAMPTZ`, which has microseconds: nanoseconds are rounded down |
| `Time` | `TIME`; `TIME_NS` for nanoseconds |
| `Duration` | `INTERVAL`; `BIGINT` for nanoseconds |
| `Struct`, `List`, `Map` | `STRUCT`, `LIST`, `MAP` |
| `Nullable`, `Dictionary` | the type inside |
| `Union` | not supported: a file with such a column cannot be read |

## Change it

The extension is a crate of its own in this folder, and uses the library in the folder above. After
a change, run the tests. They make files, load the extension into the `duckdb` in your `PATH`, and
compare what it reads:

```bash
bash duckdb/smoke.sh
```

[PACKAGING.md](PACKAGING.md) says how to build it for other platforms and how to publish it.
