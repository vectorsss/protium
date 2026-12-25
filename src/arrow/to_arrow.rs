//! `LogicalColumn → ArrayRef` conversion.
//!
//! Converts every Protium logical-column variant to an Arrow
//! [`ArrayRef`]. See the module-level doc in `super` for the type mapping
//! table and null-handling semantics.

use std::sync::Arc;

use arrow::array::types::{
    ArrowPrimitiveType, BinaryType, ByteArrayType, Date32Type, Date64Type, Decimal128Type,
    Decimal256Type, DurationMicrosecondType, DurationMillisecondType, DurationNanosecondType,
    DurationSecondType, Float16Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, Time32MillisecondType, Time32SecondType, Time64MicrosecondType,
    Time64NanosecondType, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
    Utf8Type,
};
use arrow::array::{
    ArrayRef, BooleanArray, DictionaryArray, FixedSizeBinaryArray, GenericByteArray, ListArray,
    MapArray, PrimitiveArray, StructArray, UnionArray,
};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow::datatypes::{DataType, Field, Fields, UnionFields, i256};
use arrow::error::ArrowError;

use super::schema::logical_type_to_arrow_field;
use crate::core::coder::ColumnData;
use crate::core::error::{ProtiumError, Result};
use crate::core::rows::{can_group, take_rows};
use crate::core::schema::{LogicalColumn, LogicalType, TimeUnit, validate_offsets};
use crate::core::slices::{Slice, SliceColumn};

/// Like [`to_arrow_array`], but returns an array of type `target`, which may have
/// plain types where `lt` has dictionaries. See [`super::decode_dictionaries`].
pub fn to_arrow_array_as(
    column: LogicalColumn,
    lt: &LogicalType,
    target: &DataType,
) -> Result<ArrayRef> {
    let wanted = matches!(target, DataType::Dictionary(..));
    let array = match (column, lt) {
        // Not through an Arrow dictionary, which takes longer.
        (LogicalColumn::Nullable { present, value }, LogicalType::Nullable { inner })
            if !wanted && matches!(**inner, LogicalType::Dictionary { .. }) =>
        {
            let (value, inner) = decode_dictionary(*value, inner)?;
            let inner = Box::new(inner.clone());
            let value = Box::new(value);
            let column = LogicalColumn::Nullable { present, value };
            to_arrow_array(column, &LogicalType::Nullable { inner })?
        }
        (column, lt) if !wanted => {
            let (column, lt) = decode_dictionary(column, lt)?;
            to_arrow_array(column, lt)?
        }
        (column, lt) => to_arrow_array(column, lt)?,
    };
    if array.data_type() == target {
        return Ok(array);
    }
    arrow::compute::cast(&array, target)
        .map_err(|e| ProtiumError::Format(format!("decoding dictionary: {e}")))
}

/// The values that a dictionary column stands for, and their type. Leaves other columns, and
/// dictionaries with nested values, as they are.
fn decode_dictionary(
    column: LogicalColumn,
    lt: &LogicalType,
) -> Result<(LogicalColumn, &LogicalType)> {
    match (column, lt) {
        (
            LogicalColumn::Dictionary {
                dictionary,
                indices,
            },
            LogicalType::Dictionary { inner },
        ) if can_group(inner) => Ok((take_rows(&dictionary, &indices)?, inner)),
        (column, lt) => Ok((column, lt)),
    }
}

/// Convert a Protium [`LogicalColumn`] of type `lt` to an Arrow [`ArrayRef`].
///
/// The array takes over the buffers of the column where their layouts are the same: numbers,
/// texts and byte strings are not copied, unless there are nulls between them.
///
/// # Errors
///
/// Returns [`ProtiumError::Format`] if the column does not have the type `lt`, and if Arrow
/// cannot hold it, for example because an offset exceeds `i32::MAX`.
pub fn to_arrow_array(column: LogicalColumn, lt: &LogicalType) -> Result<ArrayRef> {
    convert(column, lt, None)
}

/// Which rows of an array have a value in a column. A column with nulls holds only the
/// values, and Arrow has a place for every row.
#[derive(Clone, Copy)]
struct Rows<'a> {
    present: &'a [bool],
    /// Whether the other rows are null. If not, they are inside of something that is, and
    /// have a value that means nothing.
    null: bool,
}

/// Without `rows` every row has a value.
fn convert(column: LogicalColumn, lt: &LogicalType, rows: Option<Rows>) -> Result<ArrayRef> {
    use LogicalColumn as LC;
    use LogicalType as LT;
    Ok(match (column, lt) {
        (LC::Primitive(values), LT::Primitive { .. }) => match values {
            ColumnData::I8(v) => numbers::<Int8Type>(v, rows)?,
            ColumnData::I16(v) => numbers::<Int16Type>(v, rows)?,
            ColumnData::I32(v) => numbers::<Int32Type>(v, rows)?,
            ColumnData::I64(v) => numbers::<Int64Type>(v, rows)?,
            ColumnData::U8(v) => numbers::<UInt8Type>(v, rows)?,
            ColumnData::U16(v) => numbers::<UInt16Type>(v, rows)?,
            ColumnData::U32(v) => numbers::<UInt32Type>(v, rows)?,
            ColumnData::U64(v) => numbers::<UInt64Type>(v, rows)?,
            ColumnData::F16(v) => numbers::<Float16Type>(v, rows)?,
            ColumnData::F32(v) => numbers::<Float32Type>(v, rows)?,
            ColumnData::F64(v) => numbers::<Float64Type>(v, rows)?,
            ColumnData::Bytes(_) => return Err(format_error("a column of single bytes")),
        },
        (LC::Utf8(v), LT::Utf8) => slices::<str, Utf8Type>(v, rows)?,
        (LC::Binary(v), LT::Binary) => slices::<[u8], BinaryType>(v, rows)?,
        (LC::Bool(v), LT::Bool) => {
            let values = spread(v, rows)?;
            Arc::new(BooleanArray::new(bits(&values), nulls(rows)))
        }
        (LC::Uuid(v), LT::Uuid) => {
            let values = spread(v, rows)?;
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
            let array = FixedSizeBinaryArray::try_new(16, bytes.into(), nulls(rows));
            Arc::new(array.map_err(arrow_error)?)
        }
        (LC::Decimal128 { values }, LT::Decimal128 { precision, scale }) => {
            let array = primitive::<Decimal128Type>(values, rows)?;
            let array = array.with_precision_and_scale(*precision, *scale as i8);
            Arc::new(array.map_err(arrow_error)?)
        }
        (LC::Decimal256 { values }, LT::Decimal256 { precision, scale }) => {
            let values = values.iter().map(|v| {
                let (high, low) = v.to_parts();
                i256::from_parts(low, high)
            });
            let array = primitive::<Decimal256Type>(values.collect(), rows)?;
            let array = array.with_precision_and_scale(*precision, *scale as i8);
            Arc::new(array.map_err(arrow_error)?)
        }
        (LC::Date32 { values }, LT::Date { .. }) => numbers::<Date32Type>(values, rows)?,
        (LC::Date64 { values }, LT::Date { .. }) => numbers::<Date64Type>(values, rows)?,
        (LC::Datetime { values }, LT::Datetime { unit, timezone }) => {
            let zone = timezone.as_deref().map(Arc::from);
            macro_rules! timestamps {
                ($type:ty) => {
                    Arc::new(primitive::<$type>(values, rows)?.with_timezone_opt::<Arc<str>>(zone))
                };
            }
            match unit {
                TimeUnit::Seconds => timestamps!(TimestampSecondType),
                TimeUnit::Millis => timestamps!(TimestampMillisecondType),
                TimeUnit::Micros => timestamps!(TimestampMicrosecondType),
                TimeUnit::Nanos => timestamps!(TimestampNanosecondType),
            }
        }
        (LC::Time { values }, LT::Time { unit }) => {
            let narrow = |values: Vec<i64>| {
                let values = values.into_iter().map(i32::try_from);
                let values: std::result::Result<Vec<i32>, _> = values.collect();
                values.map_err(|_| format_error("a time is too large for Arrow"))
            };
            match unit {
                TimeUnit::Seconds => numbers::<Time32SecondType>(narrow(values)?, rows)?,
                TimeUnit::Millis => numbers::<Time32MillisecondType>(narrow(values)?, rows)?,
                TimeUnit::Micros => numbers::<Time64MicrosecondType>(values, rows)?,
                TimeUnit::Nanos => numbers::<Time64NanosecondType>(values, rows)?,
            }
        }
        (LC::Duration { values }, LT::Duration { unit }) => match unit {
            TimeUnit::Seconds => numbers::<DurationSecondType>(values, rows)?,
            TimeUnit::Millis => numbers::<DurationMillisecondType>(values, rows)?,
            TimeUnit::Micros => numbers::<DurationMicrosecondType>(values, rows)?,
            TimeUnit::Nanos => numbers::<DurationNanosecondType>(values, rows)?,
        },

        (LC::Nullable { present, value }, LT::Nullable { inner }) => {
            let present = spread(present, rows)?;
            let rows = Rows {
                present: &present,
                null: true,
            };
            let any_null = present.contains(&false);
            convert(*value, inner, any_null.then_some(rows))?
        }
        (LC::List { offsets, values }, LT::List { inner }) => {
            validate_offsets(&offsets, values.row_count())?;
            let values = convert(*values, inner, None)?;
            let item = Arc::new(logical_type_to_arrow_field("item", inner));
            let array =
                ListArray::try_new(item, arrow_offsets(offsets, rows)?, values, nulls(rows));
            Arc::new(array.map_err(arrow_error)?)
        }
        (
            LC::Map {
                offsets,
                keys,
                values,
            },
            LT::Map { key, value },
        ) => {
            validate_offsets(&offsets, keys.row_count())?;
            let fields = Fields::from(vec![
                logical_type_to_arrow_field("key", key),
                logical_type_to_arrow_field("value", value),
            ]);
            let columns = vec![convert(*keys, key, None)?, convert(*values, value, None)?];
            let entries = StructArray::try_new(fields.clone(), columns, None);
            let field = Field::new("entries", DataType::Struct(fields), false);
            let array = MapArray::try_new(
                Arc::new(field),
                arrow_offsets(offsets, rows)?,
                entries.map_err(arrow_error)?,
                nulls(rows),
                false,
            );
            Arc::new(array.map_err(arrow_error)?)
        }
        (LC::Struct { fields }, LT::Struct { fields: specs }) => {
            if fields.len() != specs.len() {
                return Err(format_error("a struct has the wrong number of fields"));
            }
            let mut arrow_fields = Vec::with_capacity(fields.len());
            let mut arrays = Vec::with_capacity(fields.len());
            let inside = rows.map(|rows| Rows {
                null: false,
                ..rows
            });
            for ((name, column), spec) in fields.into_iter().zip(specs) {
                arrow_fields.push(logical_type_to_arrow_field(&name, &spec.logical_type));
                arrays.push(convert(column, &spec.logical_type, inside)?);
            }
            let array = StructArray::try_new(arrow_fields.into(), arrays, nulls(rows));
            Arc::new(array.map_err(arrow_error)?)
        }
        (LC::Union { tags, variants }, LT::Union { variants: specs }) => {
            union(tags, variants, specs, rows)?
        }
        (
            LC::Dictionary {
                dictionary,
                indices,
            },
            LT::Dictionary { inner },
        ) => {
            // The rows without a value have index 0, which must be there.
            let one_unused = Rows {
                present: &[false],
                null: false,
            };
            let empty = rows.is_some() && dictionary.row_count() == 0;
            let values = convert(*dictionary, inner, empty.then_some(one_unused))?;
            let indices = primitive::<UInt32Type>(indices, rows)?;
            let array = DictionaryArray::<UInt32Type>::try_new(indices, values);
            Arc::new(array.map_err(arrow_error)?)
        }
        (column, lt) => {
            return Err(ProtiumError::Format(format!(
                "to_arrow_array: logical type {lt:?} does not match column variant {}",
                variant_name(&column)
            )));
        }
    })
}

/// `values` at the places of their rows, and defaults at the others.
fn spread<T: Copy + Default>(values: Vec<T>, rows: Option<Rows>) -> Result<Vec<T>> {
    let Some(Rows { present, .. }) = rows else {
        return Ok(values);
    };
    let mut out = Vec::with_capacity(present.len());
    for (present, values) in blocks(present, &values)? {
        if values.len() == present.len() {
            out.extend_from_slice(values);
        } else if values.is_empty() {
            out.resize(out.len() + present.len(), T::default());
        } else {
            let mut next = 0;
            // Without branches, because such nulls are hard to predict.
            out.extend(present.iter().map(|&present| {
                let value = values.get(next).copied().unwrap_or_default();
                next += usize::from(present);
                if present { value } else { T::default() }
            }));
        }
    }
    Ok(out)
}

/// Like [`spread`], but writes to `out`, which must have only defaults.
pub(super) fn spread_into<T: Copy + Default>(
    present: &[bool],
    values: &[T],
    out: &mut [T],
) -> Result<()> {
    if out.len() != present.len() {
        return Err(format_error("the rows do not fill their room"));
    }
    let mut rest = out;
    for (present, values) in blocks(present, values)? {
        let Some(out) = rest.split_off_mut(..present.len()) else {
            break;
        };
        if values.len() == present.len() {
            out.copy_from_slice(values);
        } else if !values.is_empty() {
            let mut next = 0;
            // Without branches, as in `spread`.
            for (out, &present) in out.iter_mut().zip(present) {
                let value = values.get(next).copied().unwrap_or_default();
                next += usize::from(present);
                *out = if present { value } else { T::default() };
            }
        }
    }
    Ok(())
}

/// Cut `present` into blocks, with the `values` of each. Values and nulls often come in long
/// runs, so that many blocks have only one of the two.
fn blocks<'a, T>(
    present: &'a [bool],
    values: &'a [T],
) -> Result<impl Iterator<Item = (&'a [bool], &'a [T])>> {
    const BLOCK_ROWS: usize = 64;
    let count = |rows: &[bool]| rows.iter().filter(|&&present| present).count();
    if count(present) != values.len() {
        return Err(ProtiumError::Format(format!(
            "{} values for {} rows that are not null",
            values.len(),
            count(present)
        )));
    }
    let mut rest = values;
    Ok(present.chunks(BLOCK_ROWS).map(move |rows| {
        let (values, others) = rest.split_at(count(rows));
        rest = others;
        (rows, values)
    }))
}

fn nulls(rows: Option<Rows>) -> Option<NullBuffer> {
    let present = rows.filter(|rows| rows.null)?.present;
    Some(bits(present).into())
}

/// Eight values per byte, the first one in the lowest bit.
pub(super) fn bits(values: &[bool]) -> BooleanBuffer {
    let byte = |values: &[bool; 8]| {
        // The product has the lowest bit of byte `i` at bit `56 + i`.
        let lowest_bits = u64::from_le_bytes(values.map(u8::from));
        (lowest_bits.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
    };
    let (eights, rest) = values.as_chunks();
    let mut bytes: Vec<u8> = eights.iter().map(byte).collect();
    if !rest.is_empty() {
        let mut padded = [false; 8];
        padded[..rest.len()].copy_from_slice(rest);
        bytes.push(byte(&padded));
    }
    BooleanBuffer::new(bytes.into(), 0, values.len())
}

fn primitive<T: ArrowPrimitiveType>(
    values: Vec<T::Native>,
    rows: Option<Rows>,
) -> Result<PrimitiveArray<T>> {
    PrimitiveArray::try_new(spread(values, rows)?.into(), nulls(rows)).map_err(arrow_error)
}

fn numbers<T: ArrowPrimitiveType>(values: Vec<T::Native>, rows: Option<Rows>) -> Result<ArrayRef> {
    Ok(Arc::new(primitive::<T>(values, rows)?))
}

fn slices<S: Slice + ?Sized, T: ByteArrayType<Offset = i32>>(
    values: SliceColumn<S>,
    rows: Option<Rows>,
) -> Result<ArrayRef> {
    let (offsets, data) = values.into_parts();
    let offsets = arrow_offsets(offsets, rows)?;
    let array = GenericByteArray::<T>::try_new(offsets, Buffer::from_vec(data), nulls(rows));
    Ok(Arc::new(array.map_err(arrow_error)?))
}

/// The offsets of a column in ascending order, as Arrow has them. Rows without a value have
/// no elements.
fn arrow_offsets(mut offsets: Vec<u32>, rows: Option<Rows>) -> Result<OffsetBuffer<i32>> {
    if let Some(Rows { present, .. }) = rows {
        let ends = offsets.get(1..).unwrap_or_default();
        let mut end = 0;
        let mut spread = Vec::with_capacity(present.len() + 1);
        spread.push(end);
        for (present, ends) in blocks(present, ends)? {
            if ends.len() == present.len() {
                spread.extend_from_slice(ends);
            } else if ends.is_empty() {
                spread.resize(spread.len() + present.len(), end);
            } else {
                let mut ends = ends.iter();
                spread.extend(present.iter().map(|&present| {
                    if present {
                        end = ends.next().copied().unwrap_or(end);
                    }
                    end
                }));
            }
            end = ends.last().copied().unwrap_or(end);
        }
        offsets = spread;
    }
    let last = offsets.last().copied().unwrap_or(0);
    if i32::try_from(last).is_err() {
        return Err(ProtiumError::Format(format!(
            "offset {last} exceeds i32::MAX; cannot represent it in Arrow"
        )));
    }
    let count = offsets.len();
    // `u32` and `i32` are the same up to `i32::MAX`.
    let offsets = ScalarBuffer::new(Buffer::from_vec(offsets), 0, count);
    Ok(OffsetBuffer::new(offsets))
}

/// A dense union: its children hold only the rows of their variant, as in Protium.
fn union(
    tags: Vec<u8>,
    variants: Vec<(String, LogicalColumn)>,
    specs: &[(String, LogicalType)],
    rows: Option<Rows>,
) -> Result<ArrayRef> {
    if variants.len() != specs.len() {
        return Err(format_error("a union has the wrong number of variants"));
    }
    if rows.is_some_and(|rows| rows.null) {
        return Err(format_error("Arrow unions cannot be null"));
    }
    let mut next = vec![0; variants.len()];
    let mut offsets = Vec::with_capacity(tags.len());
    for &tag in &tags {
        let offset = next
            .get_mut(usize::from(tag))
            .ok_or_else(|| format_error("a union has a tag without a variant"))?;
        offsets.push(*offset);
        *offset += 1;
    }
    // Rows without a value refer to an additional one at the end of the first variant.
    let mut first = vec![true; next.first().copied().unwrap_or(0) as usize];
    let tags = spread(tags, rows)?;
    if let Some(Rows { present, .. }) = rows {
        offsets = spread(offsets, rows)?;
        for (offset, _) in offsets.iter_mut().zip(present).filter(|(_, p)| !**p) {
            *offset = first.len() as i32;
        }
        first.push(false);
    }
    let first = Rows {
        present: &first,
        null: false,
    };

    let mut fields = Vec::with_capacity(variants.len());
    let mut children = Vec::with_capacity(variants.len());
    for (id, ((name, column), (_, lt))) in variants.into_iter().zip(specs).enumerate() {
        fields.push((id as i8, Arc::new(logical_type_to_arrow_field(&name, lt))));
        let with_unused = rows.is_some() && id == 0;
        children.push(convert(column, lt, with_unused.then_some(first))?);
    }
    let array = UnionArray::try_new(
        fields.into_iter().collect::<UnionFields>(),
        tags.into_iter().map(|tag| tag as i8).collect(),
        Some(offsets.into()),
        children,
    );
    Ok(Arc::new(array.map_err(arrow_error)?))
}

fn format_error(message: &str) -> ProtiumError {
    ProtiumError::Format(message.into())
}

fn arrow_error(e: ArrowError) -> ProtiumError {
    ProtiumError::Format(format!("converting to Arrow: {e}"))
}

fn variant_name(column: &LogicalColumn) -> &'static str {
    match column {
        LogicalColumn::Primitive(_) => "Primitive",
        LogicalColumn::Utf8(_) => "Utf8",
        LogicalColumn::Binary(_) => "Binary",
        LogicalColumn::Dictionary { .. } => "Dictionary",
        LogicalColumn::Struct { .. } => "Struct",
        LogicalColumn::List { .. } => "List",
        LogicalColumn::Map { .. } => "Map",
        LogicalColumn::Nullable { .. } => "Nullable",
        LogicalColumn::Union { .. } => "Union",
        LogicalColumn::Bool(_) => "Bool",
        LogicalColumn::Decimal128 { .. } => "Decimal128",
        LogicalColumn::Date32 { .. } => "Date32",
        LogicalColumn::Date64 { .. } => "Date64",
        LogicalColumn::Datetime { .. } => "Datetime",
        LogicalColumn::Time { .. } => "Time",
        LogicalColumn::Duration { .. } => "Duration",
        LogicalColumn::Decimal256 { .. } => "Decimal256",
        LogicalColumn::Uuid(_) => "Uuid",
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FieldSpec;
    use arrow::array::{Array, Int64Array, StringArray};

    #[test]
    fn primitive_i64_no_nulls() {
        let col = LogicalColumn::Primitive(ColumnData::I64(vec![1, 2, 3]));
        let lt = LogicalType::Primitive {
            data_type: crate::core::coder::DataType::I64,
        };
        let arr = to_arrow_array(col, &lt).unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr.null_count(), 0);
    }

    #[test]
    fn nullable_i64_with_nulls() {
        let col = LogicalColumn::Nullable {
            present: vec![true, false, true],
            value: Box::new(LogicalColumn::Primitive(ColumnData::I64(vec![10, 30]))),
        };
        let lt = LogicalType::Nullable {
            inner: Box::new(LogicalType::Primitive {
                data_type: crate::core::coder::DataType::I64,
            }),
        };
        let arr = to_arrow_array(col, &lt).unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr.null_count(), 1);
        let int_arr = arr.as_any().downcast_ref::<Int64Array>().unwrap();
        assert_eq!(int_arr.value(0), 10);
        assert!(Array::is_null(int_arr, 1));
        assert_eq!(int_arr.value(2), 30);
    }

    #[test]
    fn utf8_basic() {
        let col = LogicalColumn::utf8(["hello", "world"]).unwrap();
        let lt = LogicalType::Utf8;
        let arr = to_arrow_array(col, &lt).unwrap();
        assert_eq!(arr.len(), 2);
        let str_arr = arr.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(str_arr.value(0), "hello");
        assert_eq!(str_arr.value(1), "world");
    }

    #[test]
    fn list_primitive() {
        let col = LogicalColumn::List {
            offsets: vec![0, 2, 2, 3],
            values: Box::new(LogicalColumn::Primitive(ColumnData::I32(vec![1, 2, 3]))),
        };
        let lt = LogicalType::List {
            inner: Box::new(LogicalType::Primitive {
                data_type: crate::core::coder::DataType::I32,
            }),
        };
        let arr = to_arrow_array(col, &lt).unwrap();
        assert_eq!(arr.len(), 3); // 3 rows
        let list_arr = arr.as_any().downcast_ref::<ListArray>().unwrap();
        assert_eq!(list_arr.value_length(0), 2); // row 0 has 2 elements
        assert_eq!(list_arr.value_length(1), 0); // row 1 is empty
        assert_eq!(list_arr.value_length(2), 1); // row 2 has 1 element
    }

    /// Dictionaries give the same values with and without an Arrow dictionary in between.
    #[test]
    fn decoded_dictionaries() {
        let nullable = |inner| LogicalType::Nullable {
            inner: Box::new(inner),
        };
        let dictionary = |inner| LogicalType::Dictionary {
            inner: Box::new(inner),
        };
        let texts = || LogicalColumn::utf8(["one", "", "three"]).unwrap();
        let with_null = LogicalColumn::Nullable {
            present: vec![true, false, true],
            value: Box::new(LogicalColumn::utf8(["one", "three"]).unwrap()),
        };
        let pair = LogicalColumn::Struct {
            fields: vec![("text".into(), texts())],
        };
        let pair_type = LogicalType::Struct {
            fields: vec![FieldSpec::new("text", LogicalType::Utf8, vec![])],
        };
        for (values, lt) in [
            (texts(), LogicalType::Utf8),
            (with_null, nullable(LogicalType::Utf8)),
            (pair, pair_type),
        ] {
            let column = |indices: &[u32]| LogicalColumn::Dictionary {
                dictionary: Box::new(values.clone()),
                indices: indices.to_vec(),
            };
            let with_nulls = LogicalColumn::Nullable {
                present: vec![false, true, true, false, true],
                value: Box::new(column(&[2, 0, 1])),
            };
            for (column, lt) in [
                (column(&[1, 1, 0, 2]), dictionary(lt.clone())),
                (with_nulls, nullable(dictionary(lt.clone()))),
            ] {
                let encoded = to_arrow_array(column.clone(), &lt).unwrap();
                let DataType::Dictionary(_, plain) = encoded.data_type() else {
                    panic!("not a dictionary");
                };
                let expected = arrow::compute::cast(&encoded, plain).unwrap();
                let decoded = to_arrow_array_as(column.clone(), &lt, plain).unwrap();
                assert_eq!(&decoded, &expected);
                let same = to_arrow_array_as(column, &lt, encoded.data_type()).unwrap();
                assert_eq!(&same, &encoded);
            }
        }
    }
}
