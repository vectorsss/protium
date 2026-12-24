//! `ArrayRef → LogicalColumn` conversion.
//!
//! Converts an Arrow [`ArrayRef`] to a Protium [`LogicalColumn`]. Nullable and
//! nested arrays become `Nullable`, `List`, `Struct` and so on.
//!
//! # Null handling
//!
//! Arrow uses expanded representation (full-length buffer + null bitmap).
//! Protium `Nullable` uses compact inner storage (only non-null rows).
//! This module contracts the Arrow representation: it extracts only the valid
//! rows from the Arrow array to form the compact Protium inner column.
//!
//! A null where the target type does not allow one is an error. What Arrow stores in
//! its place, usually 0 or an empty string, must never end up in a file.

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, DictionaryArray, FixedSizeBinaryArray,
    GenericByteArray, Int32Array, ListArray, MapArray, StructArray, UInt32Array, UnionArray,
};
use arrow::datatypes::{
    ArrowPrimitiveType, BinaryType, ByteArrayType, DataType as ArrowDataType, Date32Type,
    Date64Type, Decimal128Type, Decimal256Type, DurationMicrosecondType, DurationMillisecondType,
    DurationNanosecondType, DurationSecondType, Float16Type, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, Time32MillisecondType, Time32SecondType,
    Time64MicrosecondType, Time64NanosecondType, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type, UnionMode, Utf8Type,
};

use crate::core::I256;
use crate::core::coder::ColumnData;
use crate::core::error::{ProtiumError, Result};
use crate::core::schema::{DateUnit, FieldSpec, LogicalColumn, LogicalType, TimeUnit};
use crate::core::slices::{Slice, SliceColumn};

/// Convert an Arrow [`ArrayRef`] to a Protium [`LogicalColumn`].
///
/// The `hint` parameter provides the target Protium `LogicalType`, which is
/// used to guide the conversion (e.g., to distinguish `Dictionary`
/// from `Primitive` or `Utf8` values).
///
/// # Inverse direction note
///
/// The returned `LogicalColumn` is always recursive-shaped:
/// - `Nullable { present, value }`
/// - `List { offsets, values }`
pub fn from_arrow_array(array: &ArrayRef, hint: &LogicalType) -> Result<LogicalColumn> {
    from_arrow_inner(array, hint)
}

fn from_arrow_inner(array: &ArrayRef, hint: &LogicalType) -> Result<LogicalColumn> {
    if let LogicalType::Nullable { inner } = hint {
        return from_arrow_nullable(array, inner);
    }
    if array.null_count() > 0 {
        return Err(null_err(array));
    }
    if let Some(column) = leaf(array, hint, None)? {
        return Ok(column);
    }
    match (array.data_type(), hint) {
        (ArrowDataType::List(_), LogicalType::List { inner }) => from_arrow_list(array, inner),
        (ArrowDataType::Map(_, _), LogicalType::Map { key, value }) => {
            from_arrow_map(array, key, value)
        }
        (ArrowDataType::Struct(_), LogicalType::Struct { fields }) => {
            from_arrow_struct(array, fields)
        }
        (ArrowDataType::Union(_, UnionMode::Dense), LogicalType::Union { variants }) => {
            from_arrow_union(array, variants)
        }
        (ArrowDataType::Dictionary(_, _), LogicalType::Dictionary { inner }) => {
            from_arrow_dict(array, inner)
        }
        _ => Err(ProtiumError::Format(format!(
            "from_arrow_array: Arrow type {} does not match Protium hint {hint:?}",
            array.data_type()
        ))),
    }
}

/// The values of a column whose type has no other types inside, or `None` for other types.
/// Only the rows that are `present`, if given.
fn leaf(
    array: &ArrayRef,
    lt: &LogicalType,
    present: Option<&[bool]>,
) -> Result<Option<LogicalColumn>> {
    use ArrowDataType as A;
    use LogicalColumn as LC;
    use LogicalType as LT;
    macro_rules! primitive {
        ($variant:ident, $type:ty) => {
            LC::Primitive(ColumnData::$variant(numbers::<$type>(array, present)?))
        };
    }
    Ok(Some(match (array.data_type(), lt) {
        (A::Int8, LT::Primitive { .. }) => primitive!(I8, Int8Type),
        (A::Int16, LT::Primitive { .. }) => primitive!(I16, Int16Type),
        (A::Int32, LT::Primitive { .. }) => primitive!(I32, Int32Type),
        (A::Int64, LT::Primitive { .. }) => primitive!(I64, Int64Type),
        (A::UInt8, LT::Primitive { .. }) => primitive!(U8, UInt8Type),
        (A::UInt16, LT::Primitive { .. }) => primitive!(U16, UInt16Type),
        (A::UInt32, LT::Primitive { .. }) => primitive!(U32, UInt32Type),
        (A::UInt64, LT::Primitive { .. }) => primitive!(U64, UInt64Type),
        (A::Float16, LT::Primitive { .. }) => primitive!(F16, Float16Type),
        (A::Float32, LT::Primitive { .. }) => primitive!(F32, Float32Type),
        (A::Float64, LT::Primitive { .. }) => primitive!(F64, Float64Type),
        (A::Utf8, LT::Utf8) => LC::Utf8(slices::<str, Utf8Type>(array, present)?),
        (A::Binary, LT::Binary) => LC::Binary(slices::<[u8], BinaryType>(array, present)?),
        (A::Boolean, LT::Bool) => {
            let values: &BooleanArray = array.as_boolean();
            LC::Bool(chosen(values.values().iter(), present))
        }
        (A::Decimal128(_, _), LT::Decimal128 { .. }) => LC::Decimal128 {
            values: numbers::<Decimal128Type>(array, present)?,
        },
        (A::Decimal256(_, _), LT::Decimal256 { .. }) => {
            let values = numbers::<Decimal256Type>(array, present)?.into_iter();
            let values = values.map(|v| {
                let (low, high) = v.to_parts();
                I256::from_parts(high, low)
            });
            LC::Decimal256 {
                values: values.collect(),
            }
        }
        (
            A::Date32,
            LT::Date {
                unit: DateUnit::Days,
            },
        ) => LC::Date32 {
            values: numbers::<Date32Type>(array, present)?,
        },
        (
            A::Date64,
            LT::Date {
                unit: DateUnit::Millis,
            },
        ) => LC::Date64 {
            values: numbers::<Date64Type>(array, present)?,
        },
        (A::Timestamp(_, _), LT::Datetime { unit, .. }) => LC::Datetime {
            values: match unit {
                TimeUnit::Seconds => numbers::<TimestampSecondType>(array, present)?,
                TimeUnit::Millis => numbers::<TimestampMillisecondType>(array, present)?,
                TimeUnit::Micros => numbers::<TimestampMicrosecondType>(array, present)?,
                TimeUnit::Nanos => numbers::<TimestampNanosecondType>(array, present)?,
            },
        },
        (A::Time32(_) | A::Time64(_), LT::Time { unit }) => LC::Time {
            values: match unit {
                TimeUnit::Seconds => widened(numbers::<Time32SecondType>(array, present)?),
                TimeUnit::Millis => widened(numbers::<Time32MillisecondType>(array, present)?),
                TimeUnit::Micros => numbers::<Time64MicrosecondType>(array, present)?,
                TimeUnit::Nanos => numbers::<Time64NanosecondType>(array, present)?,
            },
        },
        (A::Duration(_), LT::Duration { unit }) => LC::Duration {
            values: match unit {
                TimeUnit::Seconds => numbers::<DurationSecondType>(array, present)?,
                TimeUnit::Millis => numbers::<DurationMillisecondType>(array, present)?,
                TimeUnit::Micros => numbers::<DurationMicrosecondType>(array, present)?,
                TimeUnit::Nanos => numbers::<DurationNanosecondType>(array, present)?,
            },
        },
        (A::FixedSizeBinary(16), LT::Uuid) => {
            let values: &FixedSizeBinaryArray = array.as_fixed_size_binary();
            let values = (0..values.len()).map(|row| {
                let bytes = values.value(row).try_into();
                bytes.map(u128::from_be_bytes).unwrap_or_default()
            });
            LC::Uuid(chosen(values, present))
        }
        _ => return Ok(None),
    }))
}

/// The values of the rows that are `present`. All if there is no such list.
fn chosen<T>(values: impl Iterator<Item = T>, present: Option<&[bool]>) -> Vec<T> {
    match present {
        None => values.collect(),
        Some(present) => {
            let present = values.zip(present).filter(|(_, p)| **p);
            present.map(|(value, _)| value).collect()
        }
    }
}

fn numbers<T: ArrowPrimitiveType>(
    array: &ArrayRef,
    present: Option<&[bool]>,
) -> Result<Vec<T::Native>> {
    let array = array.as_primitive_opt::<T>().ok_or_else(|| {
        let expected = T::DATA_TYPE;
        ProtiumError::Format(format!(
            "from_arrow: the schema says {expected}, but the values are {}",
            array.data_type()
        ))
    })?;
    Ok(match present {
        None => array.values().to_vec(),
        present => chosen(array.values().iter().copied(), present),
    })
}

fn widened(values: Vec<i32>) -> Vec<i64> {
    values.into_iter().map(i64::from).collect()
}

fn slices<S: Slice + ?Sized, T: ByteArrayType<Offset = i32, Native: AsRef<S>>>(
    array: &ArrayRef,
    present: Option<&[bool]>,
) -> Result<SliceColumn<S>> {
    let array: &GenericByteArray<T> = array.as_bytes();
    if let Some(present) = present {
        return SliceColumn::from_values(
            chosen(0..array.len(), Some(present))
                .into_iter()
                .map(|row| array.value(row)),
        );
    }
    let (offsets, start, len) = rebase_offsets(array.offsets())?;
    let data = array.value_data()[start..start + len].to_vec();
    SliceColumn::from_parts(offsets, data)
}

// ---------------------------------------------------------------------------
// Nullable — extract present bitmap, compact inner values
// ---------------------------------------------------------------------------

fn from_arrow_nullable(array: &ArrayRef, inner_lt: &LogicalType) -> Result<LogicalColumn> {
    // The rows of a dictionary are also null if they refer to a value that is.
    let nulls = match array.data_type() {
        ArrowDataType::Dictionary(_, _) => array.logical_nulls(),
        _ => array.nulls().cloned(),
    };
    let nulls = nulls.filter(|nulls| nulls.null_count() > 0);
    let Some(nulls) = nulls else {
        return Ok(LogicalColumn::Nullable {
            present: vec![true; array.len()],
            value: Box::new(from_arrow_inner(array, inner_lt)?),
        });
    };
    let present: Vec<bool> = nulls.iter().collect();
    let value = match leaf(array, inner_lt, Some(&present))? {
        Some(value) => value,
        None => {
            // Leave out the other rows first.
            let rows = chosen(0..array.len() as u32, Some(&present));
            let array = arrow::compute::take(array.as_ref(), &UInt32Array::from(rows), None)
                .map_err(|e| ProtiumError::Format(format!("arrow::compute::take: {e}")))?;
            from_arrow_inner(&array, inner_lt)?
        }
    };
    Ok(LogicalColumn::Nullable {
        present,
        value: Box::new(value),
    })
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

/// Offsets that start at 0, plus the start and length of the child values they
/// cover. A sliced Arrow array still points into the whole child array.
fn rebase_offsets(offsets: &[i32]) -> Result<(Vec<u32>, usize, usize)> {
    let too_large =
        |o: i32| ProtiumError::Format(format!("Arrow offset {o} is not a valid position"));
    let first = offsets.first().copied().unwrap_or(0);
    let start = usize::try_from(first).map_err(|_| too_large(first))?;
    let rebased = offsets
        .iter()
        .map(|&o| u32::try_from(o - first).map_err(|_| too_large(o)))
        .collect::<Result<Vec<u32>>>()?;
    let len = rebased.last().map_or(0, |&o| o as usize);
    Ok((rebased, start, len))
}

fn from_arrow_list(array: &ArrayRef, inner_lt: &LogicalType) -> Result<LogicalColumn> {
    let arr = array
        .as_any()
        .downcast_ref::<ListArray>()
        .ok_or_else(|| type_err("ListArray"))?;

    let (offsets, start, len) = rebase_offsets(arr.offsets())?;
    let inner_col = from_arrow_inner(&arr.values().slice(start, len), inner_lt)?;

    Ok(LogicalColumn::List {
        offsets,
        values: Box::new(inner_col),
    })
}

// ---------------------------------------------------------------------------
// Map
// ---------------------------------------------------------------------------

fn from_arrow_map(
    array: &ArrayRef,
    key_lt: &LogicalType,
    val_lt: &LogicalType,
) -> Result<LogicalColumn> {
    let arr = array
        .as_any()
        .downcast_ref::<MapArray>()
        .ok_or_else(|| type_err("MapArray"))?;

    let (offsets, start, len) = rebase_offsets(arr.offsets())?;
    let keys_col = from_arrow_inner(&arr.keys().slice(start, len), key_lt)?;
    let vals_col = from_arrow_inner(&arr.values().slice(start, len), val_lt)?;

    Ok(LogicalColumn::Map {
        offsets,
        keys: Box::new(keys_col),
        values: Box::new(vals_col),
    })
}

// ---------------------------------------------------------------------------
// Struct
// ---------------------------------------------------------------------------

fn from_arrow_struct(array: &ArrayRef, spec_fields: &[FieldSpec]) -> Result<LogicalColumn> {
    let arr = array
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| type_err("StructArray"))?;

    if arr.num_columns() != spec_fields.len() {
        return Err(ProtiumError::Format(format!(
            "from_arrow_struct: expected {} fields but got {}",
            spec_fields.len(),
            arr.num_columns()
        )));
    }

    let mut fields = Vec::with_capacity(spec_fields.len());
    for (i, spec) in spec_fields.iter().enumerate() {
        let col_arr = arr.column(i);
        let col = from_arrow_inner(col_arr, &spec.logical_type)?;
        fields.push((spec.name.clone(), col));
    }

    Ok(LogicalColumn::Struct { fields })
}

// ---------------------------------------------------------------------------
// Union (dense)
// ---------------------------------------------------------------------------

fn from_arrow_union(
    array: &ArrayRef,
    spec_variants: &[(String, LogicalType)],
) -> Result<LogicalColumn> {
    let arr = array
        .as_any()
        .downcast_ref::<UnionArray>()
        .ok_or_else(|| type_err("UnionArray"))?;

    let n_variants = spec_variants.len();

    // Extract tags
    let type_ids = arr.type_ids();
    let tags: Vec<u8> = type_ids
        .iter()
        .map(|&t| {
            u8::try_from(t)
                .map_err(|_| ProtiumError::Format(format!("Union type_id {t} doesn't fit in u8")))
        })
        .collect::<Result<_>>()?;

    // Protium stores each variant's values in row order. Arrow finds them through
    // offsets, and the children of a sliced union still hold every row.
    let offsets = arr.offsets().ok_or_else(|| type_err("dense UnionArray"))?;
    let mut variants = Vec::with_capacity(n_variants);
    for (v_idx, (v_name, v_lt)) in spec_variants.iter().enumerate() {
        let child = arr.child(v_idx as i8);
        let rows: Int32Array = type_ids
            .iter()
            .zip(offsets.iter())
            .filter(|(t, _)| usize::try_from(**t) == Ok(v_idx))
            .map(|(_, &o)| o)
            .collect::<Vec<i32>>()
            .into();
        let child = arrow::compute::take(child, &rows, None)
            .map_err(|e| ProtiumError::Format(format!("reading Arrow union variant: {e}")))?;
        let col = from_arrow_inner(&child, v_lt)?;
        variants.push((v_name.clone(), col));
    }

    Ok(LogicalColumn::Union { tags, variants })
}

// ---------------------------------------------------------------------------
// Dictionary{inner} — recursive
// ---------------------------------------------------------------------------

/// Convert an Arrow `DictionaryArray<UInt32>` to a Protium recursive
/// [`LogicalColumn::Dictionary`].
///
/// The Arrow `values()` buffer becomes the Protium `dictionary` (converted
/// via [`from_arrow_inner`] with the `inner` hint), and `keys()` become
/// the `indices`.  If the Arrow key type is not UInt32 this function
/// returns a clear `ProtiumError::Format("unsupported")` rather than a wrong
/// mapping.
fn from_arrow_dict(array: &ArrayRef, inner: &LogicalType) -> Result<LogicalColumn> {
    let arr = array
        .as_any()
        .downcast_ref::<DictionaryArray<UInt32Type>>()
        .ok_or_else(|| {
            ProtiumError::Format(
                "Dictionary{inner}: unsupported Arrow dict key type — only UInt32 keys supported"
                    .into(),
            )
        })?;

    let mut indices: Vec<u32> = arr.keys().values().to_vec();
    let mut dict_array: ArrayRef = arr.values().clone();
    if dict_array.null_count() > 0 && !matches!(inner, LogicalType::Nullable { .. }) {
        // Leave out the null values. No row may refer to them.
        let arrow_err = |e| ProtiumError::Format(format!("reading Arrow dictionary: {e}"));
        let valid = arrow::compute::is_not_null(&dict_array).map_err(arrow_err)?;
        dict_array = arrow::compute::filter(&dict_array, &valid).map_err(arrow_err)?;
        let mut next = 0;
        let new_indices: Vec<Option<u32>> = valid
            .values()
            .iter()
            .map(|valid| {
                let index = next;
                next += u32::from(valid);
                valid.then_some(index)
            })
            .collect();
        for index in &mut indices {
            *index = new_indices
                .get(*index as usize)
                .copied()
                .flatten()
                .ok_or_else(|| null_err(array))?;
        }
    }
    let dictionary = from_arrow_inner(&dict_array, inner)?;

    Ok(LogicalColumn::Dictionary {
        dictionary: Box::new(dictionary),
        indices,
    })
}

// ---------------------------------------------------------------------------
// Helper
// ---------------------------------------------------------------------------

fn null_err(array: &ArrayRef) -> ProtiumError {
    ProtiumError::Format(format!(
        "from_arrow: values of type {} contain nulls, but the schema does not allow nulls there",
        array.data_type()
    ))
}

fn type_err(expected: &str) -> ProtiumError {
    ProtiumError::Format(format!(
        "from_arrow: expected {expected} but got a different array type"
    ))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrow::to_arrow::to_arrow_array;
    use crate::core::coder::DataType as HDataType;
    use crate::core::schema::FieldSpec;

    fn roundtrip(col: LogicalColumn, lt: LogicalType) -> LogicalColumn {
        let arr = to_arrow_array(col, &lt).unwrap();
        from_arrow_array(&arr, &lt).unwrap()
    }

    // ---------------------------------------------------------------------- //
    // 1. Primitive types — all numeric DataTypes                             //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_primitive_i8() {
        let col = LogicalColumn::Primitive(ColumnData::I8(vec![-1, 0, 127]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::I8,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_i16() {
        let col = LogicalColumn::Primitive(ColumnData::I16(vec![-300, 0, 300]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::I16,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_i32() {
        let col = LogicalColumn::Primitive(ColumnData::I32(vec![i32::MIN, 0, i32::MAX]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::I32,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_i64() {
        let col = LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::I64,
        };
        assert_eq!(
            roundtrip(col, lt),
            LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]))
        );
    }

    #[test]
    fn rt_primitive_u8() {
        let col = LogicalColumn::Primitive(ColumnData::U8(vec![0, 128, 255]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::U8,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_u16() {
        let col = LogicalColumn::Primitive(ColumnData::U16(vec![0, 1000, 65535]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::U16,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_u32() {
        let col = LogicalColumn::Primitive(ColumnData::U32(vec![0, u32::MAX / 2, u32::MAX]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::U32,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_u64() {
        let col = LogicalColumn::Primitive(ColumnData::U64(vec![0, 1_000_000_000_000]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::U64,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_f32() {
        let col = LogicalColumn::Primitive(ColumnData::F32(vec![0.0, 1.5, -2.5]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::F32,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_primitive_f64() {
        let col = LogicalColumn::Primitive(ColumnData::F64(vec![0.0, 1.234_567_89]));
        let lt = LogicalType::Primitive {
            data_type: HDataType::F64,
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 2. Utf8 and Binary                                                      //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_utf8() {
        let col = LogicalColumn::utf8(["hello", "world", ""]).unwrap();
        let lt = LogicalType::Utf8;
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_binary() {
        let col = LogicalColumn::binary(vec![vec![1, 2, 3], vec![], vec![255]]).unwrap();
        let lt = LogicalType::Binary;
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 3. Nullable<Primitive/Utf8/Binary> — with and without nulls            //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_nullable_i32_with_nulls() {
        let col = LogicalColumn::Nullable {
            present: vec![true, false, true, false, true],
            value: Box::new(LogicalColumn::Primitive(ColumnData::I32(vec![10, 30, 50]))),
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Primitive {
                data_type: HDataType::I32,
            }),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_nullable_all_present() {
        let col = LogicalColumn::Nullable {
            present: vec![true, true, true],
            value: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]))),
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Primitive {
                data_type: HDataType::I64,
            }),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_nullable_utf8_with_nulls() {
        let col = LogicalColumn::Nullable {
            present: vec![true, false, true],
            value: Box::new(LogicalColumn::utf8(["hello", "world"]).unwrap()),
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Utf8),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_nullable_binary_with_nulls() {
        let col = LogicalColumn::Nullable {
            present: vec![false, true, true],
            value: Box::new(LogicalColumn::binary(vec![vec![1, 2], vec![3, 4, 5]]).unwrap()),
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Binary),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 4. List<Primitive>, List<Utf8> with empty rows                         //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_list_primitive_with_empty_row() {
        let col = LogicalColumn::List {
            offsets: vec![0, 2, 2, 3],
            values: Box::new(LogicalColumn::Primitive(ColumnData::I32(vec![1, 2, 3]))),
        };
        let lt = LogicalType::List {
            inner: Box::new(LogicalType::Primitive {
                data_type: HDataType::I32,
            }),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_list_utf8_with_empty() {
        let col = LogicalColumn::List {
            offsets: vec![0, 2, 2],
            values: Box::new(LogicalColumn::utf8(["a", "b"]).unwrap()),
        };
        let lt = LogicalType::List {
            inner: Box::new(LogicalType::Utf8),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 5. Map<Utf8, Primitive>                                                 //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_map_utf8_to_i64() {
        let col = LogicalColumn::Map {
            offsets: vec![0, 2, 3],
            keys: Box::new(LogicalColumn::utf8(["a", "b", "c"]).unwrap()),
            values: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![10, 20, 30]))),
        };
        let lt = LogicalType::Map {
            key: Box::new(LogicalType::Utf8),
            value: Box::new(LogicalType::Primitive {
                data_type: HDataType::I64,
            }),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 6. Struct with primitive + utf8 fields                                  //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_struct_primitive_and_utf8() {
        let col = LogicalColumn::Struct {
            fields: vec![
                (
                    "id".into(),
                    LogicalColumn::Primitive(ColumnData::I32(vec![1, 2, 3])),
                ),
                ("name".into(), LogicalColumn::utf8(["a", "b", "c"]).unwrap()),
            ],
        };
        let lt = LogicalType::Struct {
            fields: vec![
                FieldSpec::primitive("id", HDataType::I32, vec![]),
                FieldSpec::utf8("name", vec![], vec![]),
            ],
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 7. Union with two variants                                              //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_union_two_variants() {
        let col = LogicalColumn::Union {
            tags: vec![0, 1, 0, 1],
            variants: vec![
                (
                    "int_val".into(),
                    LogicalColumn::Primitive(ColumnData::I32(vec![10, 30])),
                ),
                ("str_val".into(), LogicalColumn::utf8(["x", "y"]).unwrap()),
            ],
        };
        let lt = LogicalType::Union {
            variants: vec![
                (
                    "int_val".into(),
                    LogicalType::Primitive {
                        data_type: HDataType::I32,
                    },
                ),
                ("str_val".into(), LogicalType::Utf8),
            ],
        };
        let back = roundtrip(col.clone(), lt);
        // Compare tags and variant counts
        let LogicalColumn::Union {
            tags: back_tags,
            variants: back_vars,
        } = back
        else {
            panic!("expected Union");
        };
        let LogicalColumn::Union {
            tags: orig_tags,
            variants: orig_vars,
        } = col
        else {
            panic!("expected Union");
        };
        assert_eq!(back_tags, orig_tags);
        assert_eq!(back_vars.len(), orig_vars.len());
        for ((bn, bc), (on, oc)) in back_vars.iter().zip(orig_vars.iter()) {
            assert_eq!(bn, on);
            assert_eq!(bc, oc);
        }
    }

    // ---------------------------------------------------------------------- //
    // 8. Dict types                                                           //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_dict_utf8() {
        let col = LogicalColumn::Dictionary {
            dictionary: Box::new(LogicalColumn::utf8(["apple", "banana"]).unwrap()),
            indices: vec![0, 1, 0],
        };
        let lt = LogicalType::Dictionary {
            inner: Box::new(LogicalType::Utf8),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    #[test]
    fn rt_dict_prim() {
        let col = LogicalColumn::Dictionary {
            dictionary: Box::new(LogicalColumn::Primitive(ColumnData::I32(vec![10, 20, 30]))),
            indices: vec![2, 0, 1],
        };
        let lt = LogicalType::Dictionary {
            inner: Box::new(LogicalType::Primitive {
                data_type: HDataType::I32,
            }),
        };
        assert_eq!(roundtrip(col.clone(), lt), col);
    }

    // ---------------------------------------------------------------------- //
    // 9b. Nullable<List<Struct>> — demanding composition                    //
    // ---------------------------------------------------------------------- //

    #[test]
    fn rt_nullable_list_struct() {
        // Nullable<List<Struct{id: I32, val: I64}>>
        // Row 0: [{ id=1, val=10 }, { id=2, val=20 }]
        // Row 1: null
        // Row 2: [{ id=3, val=30 }]
        let inner_struct_lt = LogicalType::Struct {
            fields: vec![
                FieldSpec::primitive("id", HDataType::I32, vec![]),
                FieldSpec::primitive("val", HDataType::I64, vec![]),
            ],
        };
        let list_lt = LogicalType::List {
            inner: Box::new(inner_struct_lt.clone()),
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(list_lt.clone()),
        };

        // compact inner: rows 0 and 2 (row 1 is null)
        let compact_inner_list = LogicalColumn::List {
            offsets: vec![0, 2, 3],
            values: Box::new(LogicalColumn::Struct {
                fields: vec![
                    (
                        "id".into(),
                        LogicalColumn::Primitive(ColumnData::I32(vec![1, 2, 3])),
                    ),
                    (
                        "val".into(),
                        LogicalColumn::Primitive(ColumnData::I64(vec![10, 20, 30])),
                    ),
                ],
            }),
        };
        let col = LogicalColumn::Nullable {
            present: vec![true, false, true],
            value: Box::new(compact_inner_list),
        };

        let arr = to_arrow_array(col.clone(), &lt).unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr.null_count(), 1);
        let back = from_arrow_array(&arr, &lt).unwrap();
        assert_eq!(back, col);
    }

    /// A slice of an Arrow array still points into the whole child arrays.
    #[test]
    fn sliced_arrays_convert_only_their_own_rows() {
        let utf8 = || Box::new(LogicalType::Utf8);
        let ints = |v: Vec<i64>| Box::new(LogicalColumn::Primitive(ColumnData::I64(v)));
        let i64_type = || {
            Box::new(LogicalType::Primitive {
                data_type: HDataType::I64,
            })
        };
        let text =
            |n: usize| Box::new(LogicalColumn::utf8((0..n).map(|i| format!("v{i}"))).unwrap());
        let offsets = vec![0u32, 2, 2, 5, 6, 9, 9];
        let list = LogicalColumn::List {
            offsets: offsets.clone(),
            values: text(9),
        };
        let list_type = LogicalType::List { inner: utf8() };
        let cases = [
            (list.clone(), list_type.clone()),
            (
                LogicalColumn::Nullable {
                    present: vec![true; 6],
                    value: Box::new(list.clone()),
                },
                LogicalType::Nullable {
                    inner: Box::new(list_type.clone()),
                },
            ),
            (
                LogicalColumn::List {
                    offsets: vec![0, 1, 1, 3, 4, 6, 6],
                    values: Box::new(list),
                },
                LogicalType::List {
                    inner: Box::new(list_type),
                },
            ),
            (
                LogicalColumn::Map {
                    offsets,
                    keys: text(9),
                    values: ints((0..9).collect()),
                },
                LogicalType::Map {
                    key: utf8(),
                    value: i64_type(),
                },
            ),
            (
                LogicalColumn::Union {
                    tags: vec![0, 1, 1, 0, 1, 0],
                    variants: vec![
                        ("int".into(), *ints(vec![1, 2, 3])),
                        ("string".into(), *text(3)),
                    ],
                },
                LogicalType::Union {
                    variants: vec![("int".into(), *i64_type()), ("string".into(), *utf8())],
                },
            ),
        ];
        for (column, lt) in cases {
            let array = to_arrow_array(column.clone(), &lt).unwrap();
            for (start, len) in [(0, 6), (0, 3), (2, 3), (4, 2), (6, 0)] {
                let slice = array.slice(start, len);
                let back = from_arrow_array(&slice, &lt).unwrap();
                let again = to_arrow_array(back.clone(), &lt).unwrap();
                assert_eq!(&again, &slice, "{lt:?} rows {start}+{len}");
            }
        }
    }

    /// Rows that are null, with types inside that need a value there.
    #[test]
    fn nulls_around_every_type() {
        use LogicalColumn as LC;
        use LogicalType as LT;
        let number = LT::Primitive {
            data_type: HDataType::I64,
        };
        let numbers = |v: Vec<i64>| LC::Primitive(ColumnData::I64(v));
        let nullable = |lt: LogicalType| LT::Nullable {
            inner: Box::new(lt),
        };
        // Columns of `n` rows.
        type MakeColumn<'a> = Box<dyn Fn(usize) -> LogicalColumn + 'a>;
        let row_numbers = |n: usize| (0..n as i64).collect::<Vec<_>>();
        let texts = |n: usize| LC::utf8((0..n).map(|i| "é".repeat(i))).unwrap();
        let types: Vec<(LogicalType, MakeColumn)> = vec![
            (number.clone(), Box::new(|n| numbers(row_numbers(n)))),
            (LT::Utf8, Box::new(texts)),
            (
                LT::Binary,
                Box::new(|n| LC::binary(vec![b"ab"; n]).unwrap()),
            ),
            (LT::Bool, Box::new(|n| LC::Bool(vec![true; n]))),
            (LT::Uuid, Box::new(|n| LC::Uuid(vec![u128::MAX; n]))),
            (
                nullable(LT::Utf8),
                Box::new(|n| LC::Nullable {
                    present: (0..n).map(|i| i % 2 == 1).collect(),
                    value: Box::new(texts(n / 2)),
                }),
            ),
            (
                LT::List {
                    inner: Box::new(LT::Utf8),
                },
                Box::new(|n| LC::List {
                    offsets: (0..=n as u32).collect(),
                    values: Box::new(texts(n)),
                }),
            ),
            (
                LT::Map {
                    key: Box::new(LT::Utf8),
                    value: Box::new(number.clone()),
                },
                Box::new(|n| LC::Map {
                    offsets: (0..=n as u32).map(|i| i * 2).collect(),
                    keys: Box::new(texts(2 * n)),
                    values: Box::new(numbers(row_numbers(2 * n))),
                }),
            ),
            (
                LT::Dictionary {
                    inner: Box::new(LT::Utf8),
                },
                Box::new(|n| LC::dict_encode_utf8((0..n).map(|i| format!("{}", i % 2))).unwrap()),
            ),
            (
                LT::Union {
                    variants: vec![("n".into(), number.clone()), ("t".into(), LT::Utf8)],
                },
                Box::new(|n| LC::Union {
                    tags: vec![1; n],
                    variants: vec![("n".into(), numbers(vec![])), ("t".into(), texts(n))],
                }),
            ),
        ];
        // A struct with all of them.
        let fields = types
            .iter()
            .enumerate()
            .map(|(i, (lt, _))| FieldSpec::new(format!("f{i}"), lt.clone(), vec![]));
        let all = LT::Struct {
            fields: fields.collect(),
        };
        let make_all = |n: usize| {
            let named = types.iter().enumerate();
            LC::Struct {
                fields: named.map(|(i, (_, c))| (format!("f{i}"), c(n))).collect(),
            }
        };
        let nested = LT::Struct {
            fields: vec![FieldSpec::new("all", all.clone(), vec![])],
        };
        // Also longer than a block of 64 rows, with and without rows of both kinds in it.
        let patterns: [fn(usize) -> bool; 5] = [
            |row| row % 3 != 1,
            |row| row % 5 == 4,
            |row| (row / 70) % 2 == 0,
            |_| false,
            |_| true,
        ];
        let lengths = [0, 1, 2, 5, 8, 63, 64, 65, 300];
        let nulls = lengths.iter().flat_map(|&n| {
            let rows = move |pattern: fn(usize) -> bool| (0..n).map(pattern).collect();
            patterns.map(rows)
        });
        for present in nulls {
            let present: Vec<bool> = present;
            let count = present.iter().filter(|&&p| p).count();
            let column = LC::Nullable {
                present: present.clone(),
                value: Box::new(LC::Struct {
                    fields: vec![("all".into(), make_all(count))],
                }),
            };
            let lt = nullable(nested.clone());
            let array = to_arrow_array(column.clone(), &lt).unwrap();
            array.to_data().validate_full().unwrap();
            assert_eq!(array.len(), present.len());
            assert_eq!(array.null_count(), present.len() - count);
            let back = from_arrow_array(&array, &lt).unwrap();
            if count > 0 || present.is_empty() {
                assert_eq!(back, column, "{present:?}");
            }
            // Without any value, the dictionary has one that no row refers to.
            assert_eq!(&to_arrow_array(back, &lt).unwrap(), &array);
        }
    }
}
