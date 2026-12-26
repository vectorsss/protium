//! `pyprotium` — Python bindings for the Protium columnar compression library.
//!
//! Two complementary APIs are exposed:
//!
//! Numeric / flat (no Arrow dependency on the Python side):
//! - `compress(values, dtype=None) -> bytes`
//! - `decompress(buf: bytes) -> numpy.ndarray`
//! - `write_protium(path, data: dict) -> None`
//! - `read_protium(path) -> dict`
//!
//! Arrow / pandas interop (full recursive type set — nullable, nested, semantic):
//! - `write_table(path, table_or_df, optimize=True, stripe_rows=None, ...) -> None`
//! - `optimize_schema(table_or_df) -> str`
//! - `read_table(path, columns=None, stripe_range=None, row_range=None, threads=1) -> pyarrow.Table`
//!
//! The Arrow path reuses Protium's `arrow` bridge (`LogicalColumn` <-> `ArrayRef`),
//! moving arrays across the FFI boundary via the Arrow C Data Interface, so it
//! lifts the flat-only limitation of `write_protium`/`read_protium`: nullable, nested
//! (Struct/List/Map), and semantic (Date/Datetime/Decimal) columns round-trip.

use std::fs::File;
use std::io::BufReader;
use std::ops::Range;
use std::sync::Arc;

use arrow::array::{Array, ArrayData, RecordBatch, RecordBatchOptions, make_array};
use arrow::compute::concat;
use arrow::datatypes::{
    DataType as ArrowDataType, Field as ArrowField, FieldRef, Schema as ArrowSchema,
};
use arrow::pyarrow::{FromPyArrow, ToPyArrow};
use numpy::{PyArray1, PyReadonlyArray1};
use pyo3::exceptions::{
    PyImportError, PyNotImplementedError, PyRuntimeError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedStr;
use pyo3::types::{PyBytes, PyDict, PyList, PyString};

use protium::arrow::{
    decode_dictionaries, from_arrow_array, read_batches, schema_from_arrow, schema_to_arrow,
};
use protium::optimizer::{Optimizer, reshape_to_schema_type};
use protium::{
    BytesColumn, CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DEFAULT_STRIPE_ROWS, DataType,
    LogicalColumn, ProtiumReader, ProtiumWriter, Schema, StringColumn, f16,
};

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

/// Convert a `protium::ProtiumError` to a Python `ValueError`.
fn protium_err(e: protium::ProtiumError) -> PyErr {
    PyValueError::new_err(format!("{e}"))
}

// ---------------------------------------------------------------------------
// Dtype string parsing
// ---------------------------------------------------------------------------

/// Parse a dtype string ("i8", "i16", …, "f64") into a `DataType`.
///
/// Returns `Err(PyTypeError)` for any unrecognised or unsupported dtype.
fn parse_dtype_str(s: &str) -> PyResult<DataType> {
    match s {
        "i8" => Ok(DataType::I8),
        "i16" => Ok(DataType::I16),
        "i32" => Ok(DataType::I32),
        "i64" => Ok(DataType::I64),
        "u8" => Ok(DataType::U8),
        "u16" => Ok(DataType::U16),
        "u32" => Ok(DataType::U32),
        "u64" => Ok(DataType::U64),
        "f16" => Ok(DataType::F16),
        "f32" => Ok(DataType::F32),
        "f64" => Ok(DataType::F64),
        other => Err(PyTypeError::new_err(format!(
            "unsupported dtype {other:?}: must be one of i8/i16/i32/i64/u8/u16/u32/u64/f16/f32/f64"
        ))),
    }
}

/// Infer a `DataType` from a numpy dtype descriptor string such as
/// `"int64"`, `"float32"`, `">u2"`, etc.
fn infer_dtype_from_numpy(descr: &str) -> PyResult<DataType> {
    // Strip endian prefix: '<', '>', '|', '='
    let stripped = descr.trim_start_matches(['<', '>', '|', '=']);
    match stripped {
        "i1" | "int8" => Ok(DataType::I8),
        "i2" | "int16" => Ok(DataType::I16),
        "i4" | "int32" => Ok(DataType::I32),
        "i8" | "int64" => Ok(DataType::I64),
        "u1" | "uint8" => Ok(DataType::U8),
        "u2" | "uint16" => Ok(DataType::U16),
        "u4" | "uint32" => Ok(DataType::U32),
        "u8" | "uint64" => Ok(DataType::U64),
        "f2" | "float16" => Ok(DataType::F16),
        "f4" | "float32" => Ok(DataType::F32),
        "f8" | "float64" => Ok(DataType::F64),
        other => Err(PyTypeError::new_err(format!(
            "unsupported numpy dtype {other:?}: \
             compress/decompress only support numeric arrays \
             (i8/i16/i32/i64/u8/u16/u32/u64/f16/f32/f64)"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Numpy array → ColumnData
// ---------------------------------------------------------------------------

/// Extract a `ColumnData` from a numpy ndarray `PyAny`.
///
/// Reads the numpy dtype string to pick the matching variant, then copies the
/// contiguous buffer.  Raises `TypeError` for non-numeric dtypes.
fn array_to_column_data(_py: Python<'_>, arr: &Bound<'_, PyAny>) -> PyResult<ColumnData> {
    // Pull out the dtype name via numpy's `dtype.str` attribute, which gives
    // the canonical two-char type code with endian prefix (e.g. "<i8").
    let dtype_str: String = arr.getattr("dtype")?.getattr("str")?.extract()?;
    let data_type = infer_dtype_from_numpy(&dtype_str)?;

    // Flatten to a contiguous 1-D array via `np.asarray(arr).ravel()`.
    // We call `ravel()` on whatever shape was passed so callers can pass
    // 1-D arrays directly and we tolerate higher-dimensional ones.
    let flat = arr.call_method0("ravel")?;

    macro_rules! extract_vec {
        ($T:ty, $variant:ident) => {{
            let ro: PyReadonlyArray1<$T> = flat.extract()?;
            Ok(ColumnData::$variant(ro.as_slice()?.to_vec()))
        }};
    }

    match data_type {
        DataType::I8 => extract_vec!(i8, I8),
        DataType::I16 => extract_vec!(i16, I16),
        DataType::I32 => extract_vec!(i32, I32),
        DataType::I64 => extract_vec!(i64, I64),
        DataType::U8 => extract_vec!(u8, U8),
        DataType::U16 => extract_vec!(u16, U16),
        DataType::U32 => extract_vec!(u32, U32),
        DataType::U64 => extract_vec!(u64, U64),
        DataType::F16 => extract_vec!(f16, F16),
        DataType::F32 => extract_vec!(f32, F32),
        DataType::F64 => extract_vec!(f64, F64),
        DataType::Bytes => {
            // Should be unreachable because infer_dtype_from_numpy never
            // returns Bytes, but keep the arm for exhaustiveness.
            Err(PyTypeError::new_err(
                "Bytes dtype is not supported by compress/decompress; \
                 use write_protium/read_protium for string/binary columns",
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Python list + explicit dtype → ColumnData
// ---------------------------------------------------------------------------

/// Build a `ColumnData` from a Python list and an explicit dtype string.
fn list_to_column_data(
    _py: Python<'_>,
    list: &Bound<'_, PyList>,
    dtype: &str,
) -> PyResult<ColumnData> {
    let data_type = parse_dtype_str(dtype)?;

    macro_rules! collect_list {
        ($T:ty, $variant:ident) => {{
            let mut v: Vec<$T> = Vec::with_capacity(list.len());
            for item in list.iter() {
                v.push(item.extract::<$T>()?);
            }
            Ok(ColumnData::$variant(v))
        }};
    }

    match data_type {
        DataType::I8 => collect_list!(i8, I8),
        DataType::I16 => collect_list!(i16, I16),
        DataType::I32 => collect_list!(i32, I32),
        DataType::I64 => collect_list!(i64, I64),
        DataType::U8 => collect_list!(u8, U8),
        DataType::U16 => collect_list!(u16, U16),
        DataType::U32 => collect_list!(u32, U32),
        DataType::U64 => collect_list!(u64, U64),
        DataType::F16 => list
            .iter()
            .map(|item| item.extract().map(f16::from_f64))
            .collect::<PyResult<_>>()
            .map(ColumnData::F16),
        DataType::F32 => collect_list!(f32, F32),
        DataType::F64 => collect_list!(f64, F64),
        DataType::Bytes => Err(PyTypeError::new_err(
            "dtype='bytes' is not supported by compress; use write_protium/read_protium",
        )),
    }
}

// ---------------------------------------------------------------------------
// ColumnData → numpy array (for decompress return value)
// ---------------------------------------------------------------------------

/// Convert a `ColumnData` to an owned numpy `ndarray`.
fn column_data_to_array<'py>(py: Python<'py>, cd: ColumnData) -> PyResult<Bound<'py, PyAny>> {
    macro_rules! to_array {
        ($v:expr, $T:ty) => {{
            // PyArray1::from_vec returns Bound<'_, PyArray1<T>>.
            let arr: Bound<'py, PyArray1<$T>> = PyArray1::from_vec(py, $v);
            Ok(arr.into_any())
        }};
    }

    match cd {
        ColumnData::I8(v) => to_array!(v, i8),
        ColumnData::I16(v) => to_array!(v, i16),
        ColumnData::I32(v) => to_array!(v, i32),
        ColumnData::I64(v) => to_array!(v, i64),
        ColumnData::U8(v) => to_array!(v, u8),
        ColumnData::U16(v) => to_array!(v, u16),
        ColumnData::U32(v) => to_array!(v, u32),
        ColumnData::U64(v) => to_array!(v, u64),
        ColumnData::F16(v) => to_array!(v, f16),
        ColumnData::F32(v) => to_array!(v, f32),
        ColumnData::F64(v) => to_array!(v, f64),
        ColumnData::Bytes(_) => Err(PyValueError::new_err(
            "decompress returned a raw Bytes buffer; this should not happen \
             for PTC0 self-describing streams",
        )),
    }
}

// ---------------------------------------------------------------------------
// Schema building helpers for write_protium
// ---------------------------------------------------------------------------

/// Default pipeline specs for a numeric primitive column.
///
/// - Integer types (`i8`..`u64`): `leb128` → `zstd`.  `leb128` accepts all
///   integer dtypes and emits `Bytes`; `zstd` then compresses those bytes.
/// - `f16`: `pcodec`.
/// - Float types (`f32`, `f64`): `gorilla` → `zstd`.  `gorilla` (XOR-delta)
///   converts floats to `Bytes`; `zstd` does the final compression.
fn default_prim_coders(data_type: DataType) -> Vec<CoderSpec> {
    if data_type == DataType::F16 {
        vec![CoderSpec::new("pcodec")]
    } else if data_type.is_float() {
        vec![CoderSpec::new("gorilla"), CoderSpec::new("zstd")]
    } else {
        // All integer variants (signed and unsigned) are supported by leb128.
        vec![CoderSpec::new("leb128"), CoderSpec::new("zstd")]
    }
}

/// Default pipeline specs for offsets (U32).
fn default_offset_coders() -> Vec<CoderSpec> {
    vec![
        CoderSpec::new("delta"),
        CoderSpec::new("leb128"),
        CoderSpec::new("zstd"),
    ]
}

/// Default pipeline specs for string/binary data bytes.
fn default_data_coders() -> Vec<CoderSpec> {
    vec![CoderSpec::new("zstd")]
}

// ---------------------------------------------------------------------------
// Column value helpers for write_protium
// ---------------------------------------------------------------------------

/// Detect and extract the `LogicalColumn` and a placeholder `ColumnSpec` for one column in `write_protium`.
///
/// Supports:
/// - `numpy.ndarray` (numeric dtypes) → `Primitive`
/// - `numpy.ndarray` (bool) → `Bool`
/// - `list[str]` → `Utf8`
/// - `list[bytes]` → `Binary`
///
/// The returned `ColumnSpec` has `name = "__placeholder__"`; the caller
/// must overwrite `spec.name` before passing to `Schema::new`.
fn extract_logical_column(
    py: Python<'_>,
    value: &Bound<'_, PyAny>,
) -> PyResult<(LogicalColumn, ColumnSpec)> {
    // --- numpy ndarray path ---
    // Check if the object has a `dtype` attribute (numpy-like).
    if value.hasattr("dtype")? && value.hasattr("ravel")? {
        if value
            .getattr("dtype")?
            .getattr("kind")?
            .extract::<String>()?
            == "b"
        {
            let flat: PyReadonlyArray1<bool> = value.call_method0("ravel")?.extract()?;
            let col = LogicalColumn::Bool(flat.as_slice()?.to_vec());
            let spec = ColumnSpec::bool("__placeholder__", vec![CoderSpec::new("pcodec")]);
            return Ok((col, spec));
        }
        let cd = array_to_column_data(py, value)?;
        let data_type = cd.data_type();
        let col = LogicalColumn::Primitive(cd);
        let spec =
            ColumnSpec::primitive("__placeholder__", data_type, default_prim_coders(data_type));
        return Ok((col, spec));
    }

    // --- Python list path ---
    if let Ok(list) = value.downcast::<PyList>() {
        if list.is_empty() {
            // Can't infer type from empty list; default to Utf8.
            let col = LogicalColumn::Utf8(StringColumn::new());
            let spec = ColumnSpec::utf8(
                "__placeholder__",
                default_offset_coders(),
                default_data_coders(),
            );
            return Ok((col, spec));
        }

        // Peek at the first element to decide the column type.
        let first = list.get_item(0)?;
        if first.is_instance_of::<PyString>() {
            let mut strings = StringColumn::with_capacity(list.len(), 0);
            for item in list.iter() {
                let s: PyBackedStr = item.extract().map_err(|_| {
                    PyTypeError::new_err("list elements must all be str for a string column")
                })?;
                strings.push(&s).map_err(protium_err)?;
            }
            let col = LogicalColumn::Utf8(strings);
            let spec = ColumnSpec::utf8(
                "__placeholder__",
                default_offset_coders(),
                default_data_coders(),
            );
            return Ok((col, spec));
        }

        if first.is_instance_of::<PyBytes>() {
            let mut blobs = BytesColumn::with_capacity(list.len(), 0);
            for item in list.iter() {
                let b = item.downcast::<PyBytes>().map_err(|_| {
                    PyTypeError::new_err("list elements must all be bytes for a binary column")
                })?;
                blobs.push(b.as_bytes()).map_err(protium_err)?;
            }
            let col = LogicalColumn::Binary(blobs);
            let spec = ColumnSpec::binary(
                "__placeholder__",
                default_offset_coders(),
                default_data_coders(),
            );
            return Ok((col, spec));
        }

        return Err(PyTypeError::new_err(
            "list column elements must be str or bytes; \
             for numeric data pass a numpy.ndarray",
        ));
    }

    Err(PyTypeError::new_err(
        "column values must be a numpy.ndarray (numeric or bool) or a list of str/bytes",
    ))
}

// ---------------------------------------------------------------------------
// Public API — codec
// ---------------------------------------------------------------------------

/// Compress a numeric column to self-describing `PTC0` bytes.
///
/// Parameters
/// ----------
/// values : numpy.ndarray or list
///     The data to compress.  numpy arrays are preferred; their dtype is
///     auto-detected.  Plain Python lists require an explicit ``dtype``
///     keyword argument.
/// dtype : str, optional
///     One of ``"i8"``, ``"i16"``, ``"i32"``, ``"i64"``,
///     ``"u8"``, ``"u16"``, ``"u32"``, ``"u64"``, ``"f32"``, ``"f64"``.
///     Required when *values* is a plain Python list.
///
/// Returns
/// -------
/// bytes
///     Self-describing compressed bytes starting with the ``PTC0`` magic.
///     Pass directly to :func:`decompress`.
#[pyfunction]
#[pyo3(signature = (values, dtype=None))]
fn compress(
    py: Python<'_>,
    values: &Bound<'_, PyAny>,
    dtype: Option<&str>,
) -> PyResult<Py<PyBytes>> {
    let cd = if let Ok(list) = values.downcast::<PyList>() {
        let dt = dtype.ok_or_else(|| {
            PyTypeError::new_err("dtype argument required when values is a list; e.g. dtype='i64'")
        })?;
        list_to_column_data(py, list, dt)?
    } else if values.hasattr("dtype").unwrap_or(false) && values.hasattr("ravel").unwrap_or(false) {
        // numpy array or compatible array-like.
        // unwrap_or(false): if hasattr itself raises (PyErr), treat as absent —
        // the caller will get a clear TypeError from the else branch below.
        array_to_column_data(py, values)?
    } else {
        return Err(PyTypeError::new_err(
            "compress() requires a numpy.ndarray or a list; \
             for lists, also provide dtype='i64' (or other numeric dtype string)",
        ));
    };

    let compressed = protium::compress(cd).map_err(protium_err)?;
    Ok(PyBytes::new(py, &compressed).into())
}

/// Decompress `PTC0` bytes back to a numpy array.
#[pyfunction]
fn decompress(py: Python<'_>, buf: &[u8]) -> PyResult<PyObject> {
    let cd = protium::decompress(buf).map_err(protium_err)?;
    let arr = column_data_to_array(py, cd)?;
    Ok(arr.into())
}

// ---------------------------------------------------------------------------
// Public API — flat dict file I/O
// ---------------------------------------------------------------------------

/// Write a flat dict of columns to a ``.protium`` file.
///
/// Parameters
/// ----------
/// path : str
///     Destination file path (created or overwritten).
/// data : dict[str, numpy.ndarray | list]
///     Column name → column values.  Values may be:
///
///     - ``numpy.ndarray`` with a numeric dtype → ``Primitive`` column.
///     - ``numpy.ndarray`` of bool → ``Bool`` column.
///     - ``list[str]`` → ``Utf8`` column.
///     - ``list[bytes]`` → ``Binary`` column.
///
/// For nullable / nested / semantic columns use :func:`write_table` with a
/// pyarrow Table or a pandas DataFrame instead.
#[pyfunction]
fn write_protium(py: Python<'_>, path: &str, data: &Bound<'_, PyDict>) -> PyResult<()> {
    // Build schema + collect columns.
    let mut specs: Vec<ColumnSpec> = Vec::new();
    let mut columns: Vec<(String, LogicalColumn)> = Vec::new();

    for (key, value) in data.iter() {
        let name: String = key
            .extract()
            .map_err(|_| PyTypeError::new_err("column names must be strings"))?;

        let (col, mut spec) = extract_logical_column(py, &value)?;
        // Inject the real column name into the spec.
        spec.name = name.clone();
        specs.push(spec);
        columns.push((name, col));
    }

    let schema = Schema::new(specs);
    let registry = CoderRegistry::with_builtins();

    let file = File::create(path).map_err(|e| PyRuntimeError::new_err(format!("{e}")))?;
    let mut writer = ProtiumWriter::new(file, schema, &registry).map_err(protium_err)?;

    for (name, col) in columns {
        writer.write_column(&name, col).map_err(protium_err)?;
    }
    writer.finish().map_err(protium_err)?;

    Ok(())
}

/// Read a flat-column ``.protium`` file as a dict of numpy arrays / Python lists.
///
/// Primitive and boolean columns are returned as numpy ndarrays; ``Utf8`` columns as
/// ``list[str]``; ``Binary`` columns as ``list[bytes]``.
///
/// Raises ``NotImplementedError`` for nullable / nested / dict / semantic
/// columns — use :func:`read_table` for those (returns a pyarrow Table).
#[pyfunction]
fn read_protium(py: Python<'_>, path: &str) -> PyResult<PyObject> {
    let file = File::open(path).map_err(|e| PyValueError::new_err(format!("{e}")))?;
    let reader = BufReader::new(file);
    let registry = CoderRegistry::with_builtins();
    let mut protium_reader = ProtiumReader::new(reader, &registry).map_err(protium_err)?;

    let all = protium_reader.read_all().map_err(protium_err)?;

    let dict = PyDict::new(py);
    for (name, col) in all {
        let value = logical_column_to_python(py, col)?;
        dict.set_item(name, value)?;
    }

    Ok(dict.into())
}

/// Convert a `LogicalColumn` to a Python object suitable for the `read_protium` return dict.
///
/// Supports only flat (non-nested) columns; nested / nullable / semantic
/// columns raise `NotImplementedError` directing the caller to `read_table`.
fn logical_column_to_python(py: Python<'_>, col: LogicalColumn) -> PyResult<PyObject> {
    match col {
        LogicalColumn::Primitive(cd) => {
            let arr = column_data_to_array(py, cd)?;
            Ok(arr.into())
        }
        LogicalColumn::Bool(values) => Ok(PyArray1::from_vec(py, values).into_any().unbind()),
        LogicalColumn::Utf8(strings) => {
            let list = PyList::new(py, strings.iter())?;
            Ok(list.into())
        }
        LogicalColumn::Binary(blobs) => {
            let list = PyList::new(py, blobs.iter().map(|b| PyBytes::new(py, b)))?;
            Ok(list.into())
        }
        // Nested / nullable / dict / semantic types are bridged to Python via
        // the Arrow path (`read_table`), not the flat dict API.
        LogicalColumn::Dictionary { .. }
        | LogicalColumn::Struct { .. }
        | LogicalColumn::List { .. }
        | LogicalColumn::Map { .. }
        | LogicalColumn::Nullable { .. }
        | LogicalColumn::Union { .. }
        | LogicalColumn::Decimal128 { .. }
        | LogicalColumn::Date32 { .. }
        | LogicalColumn::Date64 { .. }
        | LogicalColumn::Datetime { .. }
        | LogicalColumn::Time { .. }
        | LogicalColumn::Duration { .. }
        | LogicalColumn::Decimal256 { .. }
        | LogicalColumn::Uuid(_) => Err(PyNotImplementedError::new_err(
            "read_protium returns numpy/list only for flat Primitive/Bool/Utf8/Binary columns; \
             this file has nullable, nested, dict, or semantic-type columns — \
             use read_table() to get a pyarrow.Table instead",
        )),
    }
}

// ---------------------------------------------------------------------------
// Public API — Arrow / pandas interop
// ---------------------------------------------------------------------------

/// Import a `pyarrow.RecordBatch`.
///
/// `RecordBatch::from_pyarrow_bound` panics if a struct inside another struct has an
/// offset, which it has in a slice of a table: arrow applies the offset twice.
fn import_batch(batch: &Bound<'_, PyAny>) -> PyResult<RecordBatch> {
    let schema = ArrowSchema::from_pyarrow_bound(&batch.getattr("schema")?)?;
    let mut columns = Vec::with_capacity(schema.fields().len());
    for column in batch.getattr("columns")?.try_iter()? {
        let mut data = ArrayData::from_pyarrow_bound(&column?)?;
        data.align_buffers();
        let rows = data.len();
        columns.push(make_array(without_struct_offsets(&data, 0, rows)));
    }
    let rows = batch.getattr("num_rows")?.extract()?;
    let options = RecordBatchOptions::new().with_row_count(Some(rows));
    RecordBatch::try_new_with_options(Arc::new(schema), columns, &options)
        .map_err(|e| PyValueError::new_err(format!("reading Arrow data: {e}")))
}

/// `len` rows of `data` from `offset`, where structs have no offset but the fields in
/// them do. Does not copy values.
fn without_struct_offsets(data: &ArrayData, offset: usize, len: usize) -> ArrayData {
    if data.child_data().is_empty() {
        return data.slice(offset, len);
    }
    let is_struct = matches!(data.data_type(), ArrowDataType::Struct(_));
    let children = data
        .child_data()
        .iter()
        .map(|child| {
            if is_struct {
                without_struct_offsets(child, data.offset() + offset, len)
            } else {
                without_struct_offsets(child, 0, child.len())
            }
        })
        .collect();
    let builder = if is_struct {
        ArrayData::builder(data.data_type().clone())
            .len(len)
            .nulls(data.nulls().map(|nulls| nulls.slice(offset, len)))
    } else {
        data.slice(offset, len).into_builder()
    };
    // SAFETY: these are the buffers of `data`, and `slice` checks that the rows are in
    // range. The safe `build` rejects dictionaries without values, whose rows are null.
    unsafe { builder.child_data(children).build_unchecked() }
}

/// Coerce a Python object into a pyarrow Table, then into a list of RecordBatches.
///
/// Accepts a pyarrow Table, a pyarrow RecordBatch, or a pandas DataFrame
/// (converted with `pyarrow.Table.from_pandas`). Returns the batches plus the
/// table's Arrow schema (carrying the nullable flags that drive Protium's
/// `Nullable` wrapping). Times and decimals get the units and scales of `target`.
fn coerce_to_batches(
    py: Python<'_>,
    obj: &Bound<'_, PyAny>,
    target: Option<&Schema>,
) -> PyResult<(Arc<ArrowSchema>, Vec<RecordBatch>)> {
    let pa = py.import("pyarrow")?;
    if !py.import("pyarrow.types")?.hasattr("is_string_view")? {
        let version = pa.getattr("__version__")?;
        return Err(PyImportError::new_err(format!(
            "pyprotium needs pyarrow 16 or later, but {version} is installed"
        )));
    }
    let table_cls = pa.getattr("Table")?;
    let batch_cls = pa.getattr("RecordBatch")?;

    // Normalise the input to a pyarrow.Table.
    let table: Bound<'_, PyAny> = if obj.is_instance(&table_cls)? {
        obj.clone()
    } else if obj.is_instance(&batch_cls)? {
        // Table.from_batches([batch])
        let batches = PyList::new(py, [obj])?;
        table_cls.call_method1("from_batches", (batches,))?
    } else if obj.hasattr("__dataframe__")? || obj.hasattr("to_records")? {
        // Looks like a pandas DataFrame. preserve_index=False keeps the schema
        // to just the user's columns (no implicit __index_level_0__).
        let kwargs = PyDict::new(py);
        kwargs.set_item("preserve_index", false)?;
        table_cls.call_method("from_pandas", (obj,), Some(&kwargs))?
    } else {
        return Err(PyTypeError::new_err(
            "write_table expects a pyarrow.Table, a pyarrow.RecordBatch, \
             or a pandas.DataFrame",
        ));
    };

    // Normalise types the Protium bridge does not model 1:1 (pandas/pyarrow emit
    // 64-bit-offset large variants by default) down to their 32-bit-offset
    // equivalents that Protium supports: LargeUtf8->Utf8, LargeBinary->Binary,
    // LargeList->List, LargeString in nested fields, etc. Done entirely on the
    // pyarrow side via `Table.cast`, so the main crate is untouched.
    let mut table = normalize_table(py, &table)?;
    if let Some(target) = target {
        table = with_units_of(&table, target)?;
    }

    // Combine chunks so each column is a single contiguous array, then split
    // into one RecordBatch (the whole table). For streaming the caller asks
    // for stripe_rows and we re-slice below.
    let combined = table.call_method0("combine_chunks")?;
    let batches_obj = combined.call_method0("to_batches")?;
    let batch_list = batches_obj.downcast::<PyList>()?;

    let mut batches = Vec::with_capacity(batch_list.len());
    for b in batch_list.iter() {
        batches.push(import_batch(&b)?);
    }

    // An empty pyarrow table yields zero batches; synthesize one empty batch so
    // the schema (and an empty .protium file) is still written.
    let arrow_schema = if let Some(first) = batches.first() {
        first.schema()
    } else {
        let schema_obj = combined.getattr("schema")?;
        Arc::new(ArrowSchema::from_pyarrow_bound(&schema_obj)?)
    };

    Ok((arrow_schema, batches))
}

/// Convert times and decimals to the units and scales of `target`. pyarrow raises an error if
/// that would change a value. Other differences are left for the writer to reject.
fn with_units_of<'py>(table: &Bound<'py, PyAny>, target: &Schema) -> PyResult<Bound<'py, PyAny>> {
    fn field_like(from: &FieldRef, to: Option<&FieldRef>) -> FieldRef {
        let like = to.map_or(from.data_type().clone(), |to| {
            type_like(from.data_type(), to.data_type())
        });
        Arc::new(from.as_ref().clone().with_data_type(like))
    }
    fn type_like(from: &ArrowDataType, to: &ArrowDataType) -> ArrowDataType {
        use ArrowDataType as T;
        match (from, to) {
            (T::Timestamp(..), T::Timestamp(..))
            | (T::Time32(_) | T::Time64(_), T::Time32(_) | T::Time64(_))
            | (T::Duration(_), T::Duration(_))
            | (T::Decimal128(..) | T::Decimal256(..), T::Decimal128(..) | T::Decimal256(..)) => {
                to.clone()
            }
            (T::List(from), T::List(to)) => T::List(field_like(from, Some(to))),
            (T::Map(from, sorted), T::Map(to, _)) => T::Map(field_like(from, Some(to)), *sorted),
            (T::Struct(from), T::Struct(to)) => {
                let fields = from.iter().enumerate();
                T::Struct(
                    fields
                        .map(|(i, from)| field_like(from, to.get(i)))
                        .collect(),
                )
            }
            _ => from.clone(),
        }
    }

    let py = table.py();
    let schema = ArrowSchema::from_pyarrow_bound(&table.getattr("schema")?)?;
    let target = decode_dictionaries(&schema_to_arrow(target), |_| true);
    let mut table = table.clone();
    for (i, from) in schema.fields().iter().enumerate() {
        let to = target.field_with_name(from.name()).ok().cloned();
        let field = field_like(from, to.map(Arc::new).as_ref());
        if field.data_type() != from.data_type() {
            let column = table
                .call_method1("column", (i,))?
                .call_method1("cast", (field.data_type().to_pyarrow(py)?,))
                .map_err(|e| {
                    PyValueError::new_err(format!("column '{}': {}", from.name(), e.value(py)))
                })?;
            table = table.call_method1("set_column", (i, field.to_pyarrow(py)?, column))?;
        }
    }
    Ok(table)
}

/// Cast a pyarrow Table so every column uses a type the Protium Arrow bridge
/// models. pandas / pyarrow default to 64-bit-offset "large" variants
/// (`large_string`, `large_binary`, `large_list`) which Protium maps to its
/// 32-bit-offset `Utf8` / `Binary` / `List`. We build a normalized pyarrow
/// schema (recursively) and `Table.cast` to it. If no field needs changing the
/// original table is returned unchanged.
fn normalize_table<'py>(py: Python<'py>, table: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let pa = py.import("pyarrow")?;
    let schema = table.getattr("schema")?;
    let num_fields: usize = schema.call_method0("__len__")?.extract()?;

    let mut changed = false;
    let new_fields = PyList::empty(py);
    for i in 0..num_fields {
        let field = schema.call_method1("field", (i,))?;
        let dtype = field.getattr("type")?;
        let (norm_type, field_changed) = normalize_pa_type(py, &pa, &dtype)?;
        if field_changed {
            changed = true;
            let new_field = field.call_method1("with_type", (norm_type,))?;
            new_fields.append(new_field)?;
        } else {
            new_fields.append(field)?;
        }
    }

    if !changed {
        return Ok(table.clone());
    }
    let new_schema = pa.call_method1("schema", (new_fields,))?;
    table.call_method1("cast", (new_schema,))
}

/// Recursively normalize a single pyarrow DataType, returning `(type, changed)`.
fn normalize_pa_type<'py>(
    py: Python<'py>,
    pa: &Bound<'py, PyModule>,
    dtype: &Bound<'py, PyAny>,
) -> PyResult<(Bound<'py, PyAny>, bool)> {
    let types = py.import("pyarrow.types")?;
    let is =
        |name: &str| -> PyResult<bool> { types.call_method1(name, (dtype,))?.extract::<bool>() };

    if is("is_large_string")? {
        return Ok((pa.call_method0("utf8")?, true));
    }
    if is("is_large_binary")? {
        return Ok((pa.call_method0("binary")?, true));
    }
    if is("is_string_view")? {
        return Ok((pa.call_method0("utf8")?, true));
    }
    if is("is_binary_view")? {
        return Ok((pa.call_method0("binary")?, true));
    }
    // pyprotium decides itself which columns to store as a dictionary.
    if is("is_dictionary")? {
        let (values, _) = normalize_pa_type(py, pa, &dtype.getattr("value_type")?)?;
        return Ok((values, true));
    }
    // UUIDs have a type of their own, which is not a "fixed size binary" here.
    if is("is_fixed_size_binary")? {
        return Ok((pa.call_method0("binary")?, true));
    }
    if is("is_large_list")? || is("is_list")? {
        let value_field = dtype.getattr("value_field")?;
        let value_type = value_field.getattr("type")?;
        let (norm_inner, inner_changed) = normalize_pa_type(py, pa, &value_type)?;
        let is_large = is("is_large_list")?;
        if is_large || inner_changed {
            let new_value_field = value_field.call_method1("with_type", (norm_inner,))?;
            return Ok((pa.call_method1("list_", (new_value_field,))?, true));
        }
        return Ok((dtype.clone(), false));
    }
    if is("is_struct")? {
        let n: usize = dtype.call_method0("__len__")?.extract()?;
        let new_fields = PyList::empty(py);
        let mut any = false;
        for i in 0..n {
            let f = dtype.call_method1("field", (i,))?;
            let ft = f.getattr("type")?;
            let (nt, c) = normalize_pa_type(py, pa, &ft)?;
            if c {
                any = true;
                new_fields.append(f.call_method1("with_type", (nt,))?)?;
            } else {
                new_fields.append(f)?;
            }
        }
        if any {
            return Ok((pa.call_method1("struct", (new_fields,))?, true));
        }
        return Ok((dtype.clone(), false));
    }
    if is("is_map")? {
        let key_field = dtype.getattr("key_field")?;
        let item_field = dtype.getattr("item_field")?;
        let (nk, kc) = normalize_pa_type(py, pa, &key_field.getattr("type")?)?;
        let (nv, vc) = normalize_pa_type(py, pa, &item_field.getattr("type")?)?;
        if kc || vc {
            return Ok((pa.call_method1("map_", (nk, nv))?, true));
        }
        return Ok((dtype.clone(), false));
    }

    Ok((dtype.clone(), false))
}

/// How `optimize_schema` and `write_table` choose encodings.
struct OptimizeOptions {
    sample_rows: usize,
    zstd_level: Option<i32>,
    threads: Option<usize>,
}

impl OptimizeOptions {
    /// Measure candidate pipelines on a sample of `batches` and keep the smallest for
    /// each column of `source`.
    fn choose(&self, source: &Schema, batches: &[RecordBatch]) -> protium::Result<Schema> {
        if batches.is_empty() {
            return Ok(source.clone());
        }
        let batches = sample(batches, self.sample_rows);
        let mut columns = Vec::with_capacity(source.columns.len());
        for (i, spec) in source.columns.iter().enumerate() {
            let arrays: Vec<&dyn Array> = batches.iter().map(|b| b.column(i).as_ref()).collect();
            let array = concat(&arrays).map_err(|e| protium::ProtiumError::Schema {
                column: spec.name.clone(),
                reason: format!("arrow concat failed: {e}"),
            })?;
            let column = from_arrow_array(&array, &spec.logical_type)?;
            columns.push((spec.name.clone(), spec.logical_type.clone(), column));
        }
        let mut optimizer = Optimizer::new();
        if let Some(level) = self.zstd_level {
            optimizer = optimizer.with_zstd_level(level);
        }
        if let Some(threads) = self.threads {
            optimizer = optimizer.with_threads(threads);
        }
        optimizer.optimize(columns)
    }
}

/// About `rows` rows of the table, or all if `rows` is 0.
///
/// They are runs of neighbouring rows, because encodings profit from what neighbours
/// have in common, spread evenly over the table, because its start may not be typical.
fn sample(batches: &[RecordBatch], rows: usize) -> Vec<RecordBatch> {
    const RUNS: usize = 8;
    let total: usize = batches.iter().map(RecordBatch::num_rows).sum();
    let run = rows.div_ceil(RUNS);
    if rows == 0 || rows >= total || run * RUNS >= total {
        return batches.to_vec();
    }
    let mut out = Vec::new();
    for i in 0..RUNS {
        let start = i * (total - run) / (RUNS - 1);
        let mut batch_start = 0;
        for batch in batches {
            let batch_end = batch_start + batch.num_rows();
            let (from, to) = (start.max(batch_start), (start + run).min(batch_end));
            if from < to {
                out.push(batch.slice(from - batch_start, to - from));
            }
            batch_start = batch_end;
        }
    }
    out
}

/// Choose the smallest encoding for each column of a table.
///
/// Returns a schema as JSON text for the ``schema`` argument of `write_table`. Use it
/// to write many files of the same kind without choosing encodings for each of them.
/// The ``protium convert --schema`` command accepts it too.
///
/// Parameters
/// ----------
/// table : pyarrow.Table | pyarrow.RecordBatch | pandas.DataFrame
///     Typical data. Best about as large as one file or stripe.
/// sample_rows : int, default 100_000
///     Measure on this many rows, spread over the table. 0 uses all rows.
/// zstd_level, threads
///     See `write_table`.
#[pyfunction]
#[pyo3(signature = (table, sample_rows=DEFAULT_SAMPLE_ROWS, zstd_level=None, threads=None))]
fn optimize_schema(
    py: Python<'_>,
    table: &Bound<'_, PyAny>,
    sample_rows: usize,
    zstd_level: Option<i32>,
    threads: Option<usize>,
) -> PyResult<String> {
    let (arrow_schema, batches) = coerce_to_batches(py, table, None)?;
    let source = schema_from_arrow(&arrow_schema).map_err(protium_err)?;
    let options = OptimizeOptions {
        sample_rows,
        zstd_level,
        threads,
    };
    let schema = py.allow_threads(|| options.choose(&source, &batches));
    let json = schema.and_then(|s| s.to_json()).map_err(protium_err)?;
    String::from_utf8(json).map_err(|e| PyValueError::new_err(e.to_string()))
}

const DEFAULT_SAMPLE_ROWS: usize = 100_000;

/// Write a pyarrow Table / RecordBatch / pandas DataFrame to a ``.protium`` file.
///
/// Parameters
/// ----------
/// path : str
///     Destination file path (created or overwritten).
/// table : pyarrow.Table | pyarrow.RecordBatch | pandas.DataFrame
///     Tabular data. Nullable, nested (Struct/List/Map) and semantic
///     (Date/Datetime/Decimal) columns are all supported.
/// optimize : bool, default True
///     When true, run Protium's optimizer to choose the smallest per-column
///     encoding pipeline (measured on a sample). When false, use fast default
///     encodings.
/// stripe_rows : int, default 131_072
///     The table is written in stripes (row groups) of at most this many rows.
///     Readers can skip stripes, and read a file stripe by stripe. With 0 the
///     whole table is one stripe.
/// zstd_level : int, optional
///     zstd compression level (1–22) for all columns. Without it, the level is 3, or 7
///     for columns that get more than 3 % smaller with it. Higher levels take longer to
///     write, but not to read. Only takes effect when the optimizer runs (the
///     default-encoding path always uses level 3).
/// bloom_filters : list[str], optional
///     Columns to write Bloom filters for, so that equality predicates can skip
///     stripes without the value. Worth it for columns with many distinct
///     values that are looked up by value; costs about 1.2 bytes per distinct
///     value per stripe.
/// sample_rows : int, default 100_000
///     The optimizer measures on this many rows, spread over the table. 0 uses all
///     rows, which takes longer and rarely saves more than a percent.
/// schema : str, optional
///     Encodings chosen before, by `optimize_schema` or ``protium optimize-schema``.
///     The optimizer does not run then. Times and decimals are converted to the units
///     and scales of the schema, or it is an error if that would change a value.
/// threads : int, optional
///     Use at most this many threads. The default is one per CPU.
#[pyfunction]
#[pyo3(signature = (
    path, table, optimize=true, stripe_rows=None, zstd_level=None, bloom_filters=None,
    sample_rows=DEFAULT_SAMPLE_ROWS, schema=None, threads=None,
))]
#[allow(clippy::too_many_arguments)] // Keyword arguments in Python.
fn write_table(
    py: Python<'_>,
    path: &str,
    table: &Bound<'_, PyAny>,
    optimize: bool,
    stripe_rows: Option<usize>,
    zstd_level: Option<i32>,
    bloom_filters: Option<Vec<String>>,
    sample_rows: usize,
    schema: Option<&str>,
    threads: Option<usize>,
) -> PyResult<()> {
    let schema = schema.map(|json| Schema::from_json(json.as_bytes()).map_err(protium_err));
    let schema = schema.transpose()?;
    let (arrow_schema, batches) = coerce_to_batches(py, table, schema.as_ref())?;
    let source = schema_from_arrow(&arrow_schema).map_err(protium_err)?;
    let options = OptimizeOptions {
        sample_rows,
        zstd_level,
        threads,
    };
    let bloom_filters = bloom_filters.unwrap_or_default();
    // Other Python threads can run while this one works.
    py.allow_threads(|| {
        let schema = match schema {
            Some(schema) => schema,
            None if optimize => options.choose(&source, &batches).map_err(protium_err)?,
            None => source.clone(),
        };
        let registry = CoderRegistry::with_builtins();
        let file = File::create(path).map_err(|e| PyRuntimeError::new_err(format!("{e}")))?;
        let mut writer = ProtiumWriter::new(file, schema, &registry)
            .and_then(|w| w.with_bloom_filters(&bloom_filters))
            .map_err(protium_err)?;
        if let Some(threads) = threads {
            writer = writer.with_threads(threads);
        }

        // Each entry is (batch_idx, offset, len).
        let stripe_plan = plan_stripes(&batches, stripe_rows);
        if stripe_plan.is_empty() {
            // No rows at all: write one empty stripe.
            let empty = RecordBatch::new_empty(arrow_schema);
            write_stripe(&mut writer, &source, &empty).map_err(protium_err)?;
        }
        for (s, (batch_idx, offset, len)) in stripe_plan.into_iter().enumerate() {
            if s > 0 {
                writer.finish_stripe().map_err(protium_err)?;
            }
            write_stripe(&mut writer, &source, &batches[batch_idx].slice(offset, len))
                .map_err(protium_err)?;
        }
        writer.finish().map_err(protium_err)?;
        Ok(())
    })
}

/// Write one stripe. `source` has the types of the Arrow columns.
fn write_stripe(
    writer: &mut ProtiumWriter<File>,
    source: &Schema,
    batch: &RecordBatch,
) -> protium::Result<()> {
    // The optimizer may have turned a column into a dictionary, so convert to the Arrow
    // column's own type first.
    let schema = writer.schema().clone();
    let columns = source.columns.iter().zip(batch.columns());
    let columns = columns.map(|(from, array)| {
        let to = schema.column_index(&from.name).map(|i| &schema.columns[i]);
        let convert = move || {
            let column = from_arrow_array(array, &from.logical_type)?;
            match to {
                Some(to) => reshape_to_schema_type(column, &to.logical_type),
                None => Ok(column),
            }
        };
        (from.name.as_str(), convert)
    });
    writer.write_columns(columns.collect())
}

/// Split the batches into stripe slices of at most `stripe_rows` rows each.
///
/// Returns a list of `(batch_idx, offset_within_batch, len)`. When
/// `stripe_rows` is 0 each batch becomes exactly one stripe.
fn plan_stripes(batches: &[RecordBatch], stripe_rows: Option<usize>) -> Vec<(usize, usize, usize)> {
    let stripe_rows = match stripe_rows.unwrap_or(DEFAULT_STRIPE_ROWS) {
        0 => usize::MAX,
        rows => rows,
    };
    let mut plan = Vec::new();
    for (bi, batch) in batches.iter().enumerate() {
        let rows = batch.num_rows();
        let mut off = 0;
        while off < rows {
            let len = stripe_rows.min(rows - off);
            plan.push((bi, off, len));
            off += len;
        }
    }
    plan
}

/// Read a ``.protium`` file into a pyarrow Table: all of it, or only some columns and rows.
///
/// Parameters
/// ----------
/// path : str
///     Path to a ``.protium`` file.
/// columns : list[str], optional
///     When given, only these columns are decoded (column pruning — Protium
///     reads only the bytes for the requested columns). Order is preserved.
/// stripe_range : tuple[int, int], optional
///     ``(start, end)`` half-open stripe index range. When given, only stripes
///     ``start..end`` are read. Defaults to all stripes.
/// row_range : tuple[int, int], optional
///     ``(start, end)`` half-open range of rows, counted from the start of the file. Only
///     the pages with these rows are decoded, so a few rows take far less time than a
///     stripe. Not together with ``stripe_range``.
/// threads : int, optional
///     Use at most this many threads. The default is one.
///
/// Returns
/// -------
/// pyarrow.Table
///     A table with one chunk per stripe. Nullable, nested, and semantic
///     columns are reconstructed via Protium's Arrow bridge.
#[pyfunction]
#[pyo3(signature = (path, columns=None, stripe_range=None, row_range=None, threads=1))]
fn read_table(
    py: Python<'_>,
    path: &str,
    columns: Option<Vec<String>>,
    stripe_range: Option<(usize, usize)>,
    row_range: Option<(u64, u64)>,
    threads: usize,
) -> PyResult<PyObject> {
    let open = || File::open(path).map(BufReader::new);
    let reader = open().map_err(|e| PyValueError::new_err(format!("{e}")))?;
    let registry = CoderRegistry::with_builtins();
    let protium_reader = ProtiumReader::new(reader, &registry).map_err(protium_err)?;
    let full_schema = protium_reader.schema();

    // The projected columns, in the requested order.
    let projected: Vec<usize> = match &columns {
        None => (0..full_schema.columns.len()).collect(),
        Some(names) => names
            .iter()
            .map(|name| {
                let position = full_schema.columns.iter().position(|c| &c.name == name);
                position.ok_or_else(|| {
                    PyValueError::new_err(format!("column {name:?} not found in {path:?}"))
                })
            })
            .collect::<PyResult<_>>()?,
    };

    // Build the Arrow schema for the projected set.
    let specs = projected.iter().map(|&i| full_schema.columns[i].clone());
    let proj_schema = Schema::new(specs.collect());
    // Whether a column is stored as a dictionary is the optimizer's choice, so
    // callers should not see it in the types they get back.
    let arrow_schema = Arc::new(decode_dictionaries(&schema_to_arrow(&proj_schema), |_| {
        true
    }));

    let batch_rows = chosen_rows(&protium_reader.stripe_row_counts(), stripe_range, row_range)
        .map_err(PyValueError::new_err)?;

    let metadata = protium_reader.metadata();
    // Other Python threads can run while this one works.
    let batches = py
        .allow_threads(|| {
            read_batches(
                &metadata,
                open,
                &projected,
                &batch_rows,
                &arrow_schema,
                threads,
            )
        })
        .map_err(protium_err)?;

    // Assemble a pyarrow.Table from the batches (one chunk per stripe).
    let pa = py.import("pyarrow")?;
    let table_cls = pa.getattr("Table")?;
    let py_schema = arrow_schema_to_py(py, &arrow_schema)?;

    let py_batches = PyList::empty(py);
    for b in &batches {
        py_batches.append(b.to_pyarrow(py)?)?;
    }
    let kwargs = PyDict::new(py);
    kwargs.set_item("schema", py_schema)?;
    let table = table_cls.call_method("from_batches", (py_batches,), Some(&kwargs))?;
    Ok(table.into())
}

/// The rows to read from each stripe that has any, counted from the start of the file.
fn chosen_rows(
    stripe_rows: &[u64],
    stripe_range: Option<(usize, usize)>,
    row_range: Option<(u64, u64)>,
) -> Result<Vec<Range<u64>>, String> {
    let mut end = 0;
    let stripes = stripe_rows.iter().map(|count| {
        end += count;
        end - count..end
    });
    let mut stripes: Vec<Range<u64>> = stripes.collect();
    match (stripe_range, row_range) {
        (Some(_), Some(_)) => return Err("give either stripe_range or row_range".into()),
        (Some((s, e)), None) => {
            stripes = stripes.get(s..e).map(<[_]>::to_vec).ok_or_else(|| {
                let count = stripe_rows.len();
                format!("stripe_range ({s}, {e}) out of bounds; file has {count} stripes")
            })?;
        }
        (None, Some((s, e))) => {
            if s > e || e > end {
                return Err(format!(
                    "row_range ({s}, {e}) out of bounds; file has {end} rows"
                ));
            }
            for rows in &mut stripes {
                *rows = rows.start.max(s)..rows.end.min(e);
            }
            stripes.retain(|rows| rows.start < rows.end);
        }
        (None, None) => {}
    }
    Ok(stripes)
}

/// Convert a Rust Arrow schema to a pyarrow Schema object.
fn arrow_schema_to_py<'py>(py: Python<'py>, schema: &ArrowSchema) -> PyResult<Bound<'py, PyAny>> {
    // Build a pyarrow.schema from fields; ToPyArrow is implemented for Field.
    let pa = py.import("pyarrow")?;
    let fields = PyList::empty(py);
    for f in schema.fields() {
        let arc_field: ArrowField = (**f).clone();
        let py_field = arc_field.to_pyarrow(py)?;
        fields.append(py_field)?;
    }
    pa.call_method1("schema", (fields,))
}

// ---------------------------------------------------------------------------
// Module entry point
// ---------------------------------------------------------------------------

/// `pyprotium` — Python bindings for the Protium columnar compression library.
/// Whether the CPU can run `_pyprotium_avx2`, which `build_avx2.py` compiles with these features.
#[pyfunction]
fn cpu_supports_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("bmi1")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("lzcnt")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// The library under its second name. Python finds a library by the name of its file.
#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
#[pymodule]
fn _pyprotium_avx2(m: &Bound<'_, PyModule>) -> PyResult<()> {
    _pyprotium(m)
}

#[pymodule]
fn _pyprotium(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(cpu_supports_avx2, m)?)?;
    m.add_function(wrap_pyfunction!(compress, m)?)?;
    m.add_function(wrap_pyfunction!(decompress, m)?)?;
    m.add_function(wrap_pyfunction!(write_protium, m)?)?;
    m.add_function(wrap_pyfunction!(read_protium, m)?)?;
    m.add_function(wrap_pyfunction!(write_table, m)?)?;
    m.add_function(wrap_pyfunction!(optimize_schema, m)?)?;
    m.add_function(wrap_pyfunction!(read_table, m)?)?;
    Ok(())
}
