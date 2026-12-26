# pyprotium

Reads and writes [Protium](https://github.com/protium-data/protium) files with pyarrow, pandas and
numpy. `.protium` is a columnar file format. Measurements, such as those of mobile networks, need
about half as much space in it as in Parquet.

```python
import pandas as pd
import pyprotium

df = pd.DataFrame({
    "cell": [101, 102, 103],
    "operator": ["A", "B", "A"],
    "rsrp": [-95.5, -101.0, None],
})
pyprotium.write_table("cells.protium", df)

table = pyprotium.read_table("cells.protium", columns=["cell", "rsrp"])   # a pyarrow.Table
print(table.to_pandas())
```

```text
   cell   rsrp
0   101  -95.5
1   102 -101.0
2   103    NaN
```

## Install

The package is not on PyPI yet. To build it you need Python 3.9 or later and
[Rust](https://rustup.rs) 1.88 or later:

```bash
git clone https://github.com/protium-data/protium && cd protium/python
python3 -m venv .venv && source .venv/bin/activate
pip install maturin numpy pyarrow pandas
maturin develop --release
```

Do not leave out `--release`: without it, reading takes about 30 times as long. `write_table` and
`read_table` need pyarrow 16 or later. The [functions for numpy](#without-pyarrow) work without it.

On x86-64, this library runs on every CPU. If yours has AVX2, like most since 2015, reading takes
about 20 % less time when it is built for it, more or less depending on the data:

```bash
RUSTFLAGS="-C target-feature=+avx2,+bmi1,+bmi2,+lzcnt" maturin develop --release
```

Wheels for x86-64 contain both libraries, and `import pyprotium` chooses the right one. The
environment variable `PYPROTIUM_DISABLE_AVX2=1` turns the faster one off.

## Write tables

`write_table(path, table)` takes a pyarrow `Table` or `RecordBatch`, or a pandas `DataFrame`.

| Parameter | Default | Meaning |
|---|---|---|
| `optimize` | `True` | Measures several encodings for every column and takes the smallest. `False` is faster, but the files are larger |
| `sample_rows` | `100_000` | How many rows to measure. They are spread over the table. `0` means all |
| `zstd_level` | `None` | The level where zstd is used, 1 to 22. By default 3, or 7 where that saves more than 3 % |
| `schema` | `None` | Encodings that `optimize_schema` has chosen before |
| `stripe_rows` | `None` | Rows per stripe, by default 131,072. `0` puts all into one |
| `bloom_filters` | `None` | Names of columns in which SQL looks for single values, such as subscriber IDs. `protium sql` can then skip stripes without the value |
| `threads` | `None` | The most threads to use, by default one per CPU |

To write many files of one kind, choose the encodings once. This saves most of the time:

```python
days = {"monday.protium": df, "tuesday.protium": df}
schema = pyprotium.optimize_schema(days["monday.protium"])   # JSON text, can be kept in a file
for path, day in days.items():
    pyprotium.write_table(path, day, schema=schema)
```

The table for `optimize_schema` should be about as large as one of the files. The columns and their
types must be the same as in the files, but new values are fine. `sample_rows`, `zstd_level` and
`threads` work as for `write_table`, and `protium convert --schema` reads the result too.

## Read tables

`read_table(path)` returns a pyarrow `Table`. It reads only the parts of the file that it needs:

| Parameter | Default | Meaning |
|---|---|---|
| `columns` | `None` | Names of columns, in the order that you want. By default all |
| `row_range` | `None` | `(start, end)`: the rows from `start` up to, but not including, `end` |
| `stripe_range` | `None` | The same for stripes |
| `threads` | `1` | The most threads to use |

A file that is larger than the memory can be read in parts:

```python
rows = pyprotium.read_table("cells.protium", columns=[]).num_rows
for start in range(0, rows, 131_072):
    part = pyprotium.read_table("cells.protium", row_range=(start, min(start + 131_072, rows)))
    print(part.num_rows, "rows")
```

```text
3 rows
```

On Linux, the columns of numbers of a large table share blocks of memory. A block is in use as long
as one of its columns is, so a single column that you keep can hold up to 32 MiB of others. To keep
only that one, copy it, for example with `pyarrow.compute.take`, or read only the columns that you
need.

For SQL, see the [DuckDB
extension](https://github.com/protium-data/protium/blob/main/duckdb/README.md) and [`protium
sql`](https://github.com/protium-data/protium/blob/main/docs/CLI.md#sql).

## Types

| Written | Read |
|---|---|
| integers, floats (16, 32 and 64 bits), bool, string, binary, date32, date64, timestamp, time32, time64, duration, decimal128, decimal256, uuid, struct, list, map, dense union | the same |
| dictionary, and categories of pandas | their values |
| large_string, string_view | string |
| large_binary, binary_view, fixed_size_binary | binary |
| large_list | list |

- Other types are an error, such as fixed_size_list, sparse union and intervals.
- A column without any value often has the type `null`, which is an error too. Give it a type first,
  for example with `table.cast`, or `df.astype({"note": "string"})` in pandas.
- The index of a data frame is not written, and neither is metadata of the table or its fields.

## Without pyarrow

```python
import numpy as np

pyprotium.write_protium("signal.protium", {
    "time": np.arange(1000),
    "city": ["Oslo", "Rome"] * 500,
})
columns = pyprotium.read_protium("signal.protium")   # a dict with an array and a list
print(columns["time"][:3], columns["city"][:3])

packed = pyprotium.compress(np.arange(100_000))      # bytes
print(len(packed), "bytes for", len(pyprotium.decompress(packed)), "numbers")
```

```text
[0 1 2] ['Oslo', 'Rome', 'Oslo']
42 bytes for 100000 numbers
```

`write_protium` takes arrays of numbers or `bool`, and lists of `str` or of `bytes`, all without
nulls. It does not measure encodings, so `write_table` often makes files of half the size.
`read_protium` reads files with such columns only. For nulls, dates and nested data, use
`read_table`.

## Errors

Files that do not exist or are damaged, unknown columns, and tables that do not fit a schema are a
`ValueError`. If a file cannot be written, it is a `RuntimeError`.

How the wheels are built and published is described in
[PACKAGING.md](https://github.com/protium-data/protium/blob/main/python/PACKAGING.md).
