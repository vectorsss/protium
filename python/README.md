# pyprotium

Python bindings for the [Protium](https://github.com/protium-data/protium)
columnar compression library.

Two complementary APIs:

- a **numpy** API for numeric arrays and flat string/binary columns
  (`compress` / `decompress`, `write_protium` / `read_protium`); and
- an **Arrow / pandas** API (`write_table` / `read_table`) that round-trips the
  full Protium type set — nullable, nested (Struct / List / Map), and semantic
  (Date / Datetime / Time / Duration / Decimal / UUID) columns.

## Installation (development)

```bash
cd python/
python -m venv .venv && source .venv/bin/activate
pip install maturin numpy pytest   # needs Rust 1.88 or later too
pip install pyarrow pandas        # for the Arrow / pandas API
maturin develop
```

On x86-64, this library runs on every CPU. If yours has AVX2, like most since 2015, the library
reads about 20 % faster when it is built for it:

```bash
RUSTFLAGS="-C target-feature=+avx2,+bmi1,+bmi2,+lzcnt" maturin develop --release
```

Wheels for x86-64 contain both libraries, and `import pyprotium` chooses the right one. The
environment variable `PYPROTIUM_DISABLE_AVX2=1` turns the faster one off.

## Quick start

### Compress / decompress a numeric array

```python
import numpy as np
import pyprotium

arr = np.arange(100_000, dtype=np.int64)
buf = pyprotium.compress(arr)          # returns bytes (PTC0 format)
out = pyprotium.decompress(buf)        # returns numpy.ndarray
assert (arr == out).all()
```

Supported dtypes: `i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`,
`f16`, `f32`, `f64`.

### Write and read a flat .protium file (numpy / lists)

```python
import numpy as np
import pyprotium

data = {
    "id":    np.arange(1000, dtype=np.int64),
    "score": np.random.rand(1000).astype(np.float64),
    "label": [f"row-{i}" for i in range(1000)],
}
pyprotium.write_protium("events.protium", data)

result = pyprotium.read_protium("events.protium")
print(result["label"][:3])   # ['row-0', 'row-1', 'row-2']
```

`write_protium` accepts `numpy.ndarray` (numeric → `Primitive`, bool → `Bool`),
`list[str]` (→ `Utf8`), and `list[bytes]` (→ `Binary`). `read_protium` returns numpy arrays /
lists. For nullable, nested, or semantic columns use the Arrow API below;
`read_protium` raises `NotImplementedError` and points you to `read_table`.

### Arrow / pandas interop (full type set)

```python
import pyarrow as pa
import pandas as pd
import pyprotium

# Write a pyarrow Table, a RecordBatch, or a pandas DataFrame.
df = pd.DataFrame({
    "id":   pd.array([1, 2, None, 4], dtype="Int64"),                 # nullable
    "when": pd.to_datetime(["2020-01-01", "2020-01-02",
                            "2020-01-03", "2020-01-04"]),             # datetime
    "name": ["alice", "bob", "carol", "dave"],
})
pyprotium.write_table("people.protium", df)

table = pyprotium.read_table("people.protium")     # -> pyarrow.Table
print(table.to_pandas())
```

Nullable, `Struct`, `List`, `Map`, `Date32`/`Date64`, `Timestamp`,
`Time32`/`Time64`, `Duration`, `Decimal128`/`Decimal256`, `HalfFloat` and
`pa.uuid()` columns all round-trip. Dictionary columns, such as the categories of
pandas, come back as their values, and `fixed_size_binary` as `binary`. Arrays cross the Rust/Python boundary via the Arrow C
Data Interface (no IPC re-serialization).

#### Encoding control

`write_table` runs Protium's **optimizer** by default — it measures candidate
pipelines on your data and picks the smallest per column, so you get Protium's
real compression instead of fixed defaults. Pass `optimize=False` for the fast
default encodings:

```python
pyprotium.write_table("events.protium", table)                  # optimized (default)
pyprotium.write_table("events.protium", table, optimize=False)  # fast defaults
```

It measures on 100,000 rows spread over the table; `sample_rows` changes that. To
write many files of the same kind, choose the encodings once. That saves most of the
time. The schema also names the columns that repeat together, which are then stored as
one table:

```python
schema = pyprotium.optimize_schema(typical_table)   # JSON text, can be stored
for name, table in tables:
    pyprotium.write_table(name, table, schema=schema)
```

The sample should be about as large as one of the files. Values that do not occur in
it are fine, but the columns and their types must be the same.

Writing uses one thread per CPU. Pass `threads=1` when other processes need them.

#### Bloom filters

Name the columns that will be looked up by value and have many distinct values
(subscriber or session IDs, say). Equality queries on them can then skip stripes:

```python
pyprotium.write_table("calls.protium", table, bloom_filters=["imsi"])
```

#### Streaming + projection (bounded memory)

Tables are written in stripes (row groups) of 131,072 rows, or as many as you say. Read
back only the columns / stripes you need:

```python
# Multi-stripe write: at most 100k rows per stripe.
pyprotium.write_table("big.protium", table, stripe_rows=100_000)

# Column projection: decode only "id" and "label" (Protium reads just those bytes).
subset = pyprotium.read_table("big.protium", columns=["id", "label"])

# Stripe-range read: stripes [2, 5) only.
window = pyprotium.read_table("big.protium", stripe_range=(2, 5))

# A few rows: decodes only the pages that hold them, not whole stripes.
rows = pyprotium.read_table("big.protium", row_range=(1_000_000, 1_000_100))
```

`read_table` returns a Table with one chunk per stripe. It uses one thread; pass `threads=8`
to use up to eight.

On Linux, the columns of numbers of a large table share blocks of memory. A block is in use as
long as one of its columns is, so a single column that you keep can hold up to 32 MiB of others.
Copy it to keep only the column, for example with `pyarrow.compute.take`, or read only the
columns that you need.

## Scope & limitations

- **Dictionary** columns are written/read through their decoded form; the
  binding does not yet expose dictionary encoding as a Python-level option.
- `read_protium` / `write_protium` remain numpy/flat only by design; use `read_table` /
  `write_table` for everything else.

## Packaging

Wheels are built **abi3** (`cp39-abi3`) — one wheel per platform serves all
CPython >= 3.9. The `cibuildwheel` matrix and PyPI publish steps are documented
in [`PACKAGING.md`](PACKAGING.md); publishing is prepared but not yet enabled.
