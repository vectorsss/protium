//! How the footer stores single values: the bounds of a column, and its distinct values.
//!
//! The bytes do not say what type a value has. That follows from the schema, see
//! [`leaf_types`].
//!
//! | Values | Bytes |
//! |---|---|
//! | signed integers, dates, times, durations | zigzag varint |
//! | unsigned integers | varint |
//! | booleans | one byte, 0 or 1 |
//! | floats | their bits, little-endian; `f16` as `f32` |
//! | strings, binary | length as varint, then the bytes |
//! | `Decimal128`, `Decimal256` | the unscaled value in 16 or 32 bytes, big-endian |
//! | UUIDs | 16 bytes, in the order of their text |

use crate::core::coder::DataType;
use crate::core::footer_stats::MinMaxValue;
use crate::core::int256::I256;
use crate::core::schema::{DateUnit, LogicalType, TimeUnit};
use crate::core::varint::{read_varint, write_varint};

/// The type of the values that the statistics of a leaf hold.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ValueType {
    Number(DataType),
    Bool,
    Utf8,
    Binary,
    Decimal128 {
        precision: u8,
        scale: u8,
    },
    Decimal256 {
        precision: u8,
        scale: u8,
    },
    Date(DateUnit),
    Datetime {
        unit: TimeUnit,
        timezone: Option<String>,
    },
    Time(TimeUnit),
    Duration(TimeUnit),
    Uuid,
}

impl ValueType {
    /// The type of the same values in filters, which hold dates and times as numbers.
    pub(super) fn in_filters(&self) -> Self {
        match self {
            Self::Date(DateUnit::Days) => Self::Number(DataType::I32),
            Self::Date(DateUnit::Millis)
            | Self::Datetime { .. }
            | Self::Time(_)
            | Self::Duration(_) => Self::Number(DataType::I64),
            other => other.clone(),
        }
    }
}

/// The type of the values in every leaf of a column. `None` for leaves that hold
/// structure, such as lengths and null flags, or a part of the values.
pub(super) fn leaf_types(lt: &LogicalType) -> Vec<Option<ValueType>> {
    fn after_structure(inner: &LogicalType) -> Vec<Option<ValueType>> {
        let mut leaves = vec![None];
        leaves.extend(leaf_types(inner));
        leaves
    }
    match lt {
        LogicalType::Primitive {
            data_type: DataType::Bytes,
        } => vec![None],
        LogicalType::Primitive { data_type } => vec![Some(ValueType::Number(*data_type))],
        LogicalType::Utf8 => vec![None, Some(ValueType::Utf8)],
        LogicalType::Binary => vec![None, Some(ValueType::Binary)],
        LogicalType::Bool => vec![Some(ValueType::Bool)],
        LogicalType::Date { unit } => vec![Some(ValueType::Date(*unit))],
        LogicalType::Datetime { unit, timezone } => vec![Some(ValueType::Datetime {
            unit: *unit,
            timezone: timezone.clone(),
        })],
        LogicalType::Time { unit } => vec![Some(ValueType::Time(*unit))],
        LogicalType::Duration { unit } => vec![Some(ValueType::Duration(*unit))],
        LogicalType::Uuid => vec![Some(ValueType::Uuid)],
        // The first leaf has the bounds of the whole values.
        &LogicalType::Decimal128 { precision, scale } => {
            vec![Some(ValueType::Decimal128 { precision, scale }), None]
        }
        &LogicalType::Decimal256 { precision, scale } => {
            let whole = Some(ValueType::Decimal256 { precision, scale });
            vec![whole, None, None, None]
        }
        LogicalType::Nullable { inner } | LogicalType::List { inner } => after_structure(inner),
        LogicalType::Map { key, value } => {
            let mut leaves = after_structure(key);
            leaves.extend(leaf_types(value));
            leaves
        }
        LogicalType::Struct { fields } => fields
            .iter()
            .flat_map(|field| leaf_types(&field.logical_type))
            .collect(),
        LogicalType::Union { variants } => {
            let mut leaves = vec![None];
            leaves.extend(variants.iter().flat_map(|(_, variant)| leaf_types(variant)));
            leaves
        }
        // The indices come last.
        LogicalType::Dictionary { inner } => {
            let mut leaves = leaf_types(inner);
            leaves.push(None);
            leaves
        }
        LogicalType::Unknown { .. } => Vec::new(),
    }
}

fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn from_zigzag(bits: u64) -> i64 {
    (bits >> 1) as i64 ^ -((bits & 1) as i64)
}

/// The value in two's complement if it is stored as an integer, and whether it has a sign.
fn integer(value: &MinMaxValue) -> Option<(u64, bool)> {
    use MinMaxValue as V;
    Some(match *value {
        V::I8(v) => (i64::from(v) as u64, true),
        V::I16(v) => (i64::from(v) as u64, true),
        V::I32(v) => (i64::from(v) as u64, true),
        V::I64(value)
        | V::Date { value, .. }
        | V::Datetime { value, .. }
        | V::Time { value, .. }
        | V::Duration { value, .. } => (value as u64, true),
        V::U8(v) => (v.into(), false),
        V::U16(v) => (v.into(), false),
        V::U32(v) => (v.into(), false),
        V::U64(v) => (v, false),
        _ => return None,
    })
}

/// The inverse of [`integer`]. `None` if the type is not an integer or too small.
fn from_integer(bits: u64, ty: &ValueType) -> Option<MinMaxValue> {
    use MinMaxValue as V;
    let value = bits as i64;
    Some(match ty {
        ValueType::Number(DataType::I8) => V::I8(value.try_into().ok()?),
        ValueType::Number(DataType::I16) => V::I16(value.try_into().ok()?),
        ValueType::Number(DataType::I32) => V::I32(value.try_into().ok()?),
        ValueType::Number(DataType::I64) => V::I64(value),
        ValueType::Number(DataType::U8) => V::U8(bits.try_into().ok()?),
        ValueType::Number(DataType::U16) => V::U16(bits.try_into().ok()?),
        ValueType::Number(DataType::U32) => V::U32(bits.try_into().ok()?),
        ValueType::Number(DataType::U64) => V::U64(bits),
        ValueType::Date(unit) => V::Date { value, unit: *unit },
        ValueType::Datetime { unit, timezone } => V::Datetime {
            value,
            unit: *unit,
            timezone: timezone.clone(),
        },
        ValueType::Time(unit) => V::Time { value, unit: *unit },
        ValueType::Duration(unit) => V::Duration { value, unit: *unit },
        _ => return None,
    })
}

fn is_signed(ty: &ValueType) -> Option<bool> {
    match ty {
        ValueType::Number(number) if number.is_integer() => Some(number.is_signed_integer()),
        ValueType::Date(_)
        | ValueType::Datetime { .. }
        | ValueType::Time(_)
        | ValueType::Duration(_) => Some(true),
        _ => None,
    }
}

pub(super) fn write_value(out: &mut Vec<u8>, value: &MinMaxValue) {
    use MinMaxValue as V;
    if let Some((bits, signed)) = integer(value) {
        write_varint(out, if signed { zigzag(bits as i64) } else { bits });
        return;
    }
    match value {
        V::Bool(v) => out.push((*v).into()),
        V::F16(v) | V::F32(v) => out.extend(v.to_le_bytes()),
        V::F64(v) => out.extend(v.to_le_bytes()),
        V::Utf8(text) => write_bytes(out, text.as_bytes()),
        V::Binary(bytes) => write_bytes(out, bytes),
        V::Decimal128 { high, low, .. } => {
            out.extend(high.to_be_bytes());
            out.extend(low.to_be_bytes());
        }
        V::Decimal256 { value, .. } => out.extend(value.to_be_bytes()),
        V::Uuid(v) => out.extend(v.to_be_bytes()),
        // Integers, see above.
        _ => {}
    }
}

/// Take a value from the start of `src`. `None` if there is no valid value.
pub(super) fn read_value(src: &mut &[u8], ty: &ValueType) -> Option<MinMaxValue> {
    use MinMaxValue as V;
    if let Some(signed) = is_signed(ty) {
        let bits = read_varint(src)?;
        let bits = if signed {
            from_zigzag(bits) as u64
        } else {
            bits
        };
        return from_integer(bits, ty);
    }
    Some(match *ty {
        ValueType::Bool => match read_array(src)? {
            [0] => V::Bool(false),
            [1] => V::Bool(true),
            _ => return None,
        },
        ValueType::Number(DataType::F16) => V::F16(f32::from_le_bytes(read_array(src)?)),
        ValueType::Number(DataType::F32) => V::F32(f32::from_le_bytes(read_array(src)?)),
        ValueType::Number(DataType::F64) => V::F64(f64::from_le_bytes(read_array(src)?)),
        ValueType::Utf8 => V::Utf8(String::from_utf8(read_bytes(src)?.to_vec()).ok()?),
        ValueType::Binary => V::Binary(read_bytes(src)?.to_vec()),
        ValueType::Decimal128 { precision, scale } => V::Decimal128 {
            high: i64::from_be_bytes(read_array(src)?),
            low: i64::from_be_bytes(read_array(src)?),
            precision,
            scale,
        },
        ValueType::Decimal256 { precision, scale } => V::Decimal256 {
            value: I256::from_be_bytes(read_array(src)?),
            precision,
            scale,
        },
        ValueType::Uuid => V::Uuid(u128::from_be_bytes(read_array(src)?)),
        _ => return None,
    })
}

/// Write how many values there are and the values, which must be sorted. Integers after
/// the first are stored as the difference to the one before.
pub(super) fn write_sorted(out: &mut Vec<u8>, values: &[MinMaxValue]) {
    write_varint(out, values.len() as u64);
    let mut previous = None;
    for value in values {
        let bits = integer(value).map(|(bits, _)| bits);
        match (previous, bits) {
            (Some(previous), Some(bits)) => write_varint(out, bits.wrapping_sub(previous)),
            _ => write_value(out, value),
        }
        previous = bits;
    }
}

/// The inverse of [`write_sorted`].
pub(super) fn read_sorted(src: &mut &[u8], ty: &ValueType) -> Option<Vec<MinMaxValue>> {
    let count = usize::try_from(read_varint(src)?).ok()?;
    // A value needs at least one byte.
    if count > src.len() {
        return None;
    }
    let mut values: Vec<MinMaxValue> = Vec::with_capacity(count);
    for _ in 0..count {
        let value = match values.last().and_then(integer) {
            Some((previous, _)) => from_integer(previous.wrapping_add(read_varint(src)?), ty)?,
            None => read_value(src, ty)?,
        };
        values.push(value);
    }
    Some(values)
}

pub(super) fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_varint(out, bytes.len() as u64);
    out.extend(bytes);
}

pub(super) fn read_bytes<'a>(src: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = usize::try_from(read_varint(src)?).ok()?;
    let (bytes, rest) = src.split_at_checked(len)?;
    *src = rest;
    Some(bytes)
}

pub(super) fn read_array<const N: usize>(src: &mut &[u8]) -> Option<[u8; N]> {
    let (array, rest) = src.split_first_chunk()?;
    *src = rest;
    Some(*array)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(data_type: DataType) -> ValueType {
        ValueType::Number(data_type)
    }

    #[test]
    fn values_come_back() {
        use MinMaxValue as V;
        let datetime = |value| V::Datetime {
            value,
            unit: TimeUnit::Millis,
            timezone: Some("UTC".into()),
        };
        let datetime_type = ValueType::Datetime {
            unit: TimeUnit::Millis,
            timezone: Some("UTC".into()),
        };
        let decimal = |value: i128| V::Decimal128 {
            high: (value >> 64) as i64,
            low: value as i64,
            precision: 20,
            scale: 3,
        };
        let decimal_type = ValueType::Decimal128 {
            precision: 20,
            scale: 3,
        };
        let wide = |value: i128| V::Decimal256 {
            value: value.into(),
            precision: 50,
            scale: 3,
        };
        let wide_type = ValueType::Decimal256 {
            precision: 50,
            scale: 3,
        };
        let sorted = [
            (
                number(DataType::I8),
                vec![V::I8(-128), V::I8(-1), V::I8(127)],
            ),
            (number(DataType::I16), vec![V::I16(-300), V::I16(300)]),
            (number(DataType::I32), vec![V::I32(i32::MIN), V::I32(7)]),
            (
                number(DataType::I64),
                vec![V::I64(i64::MIN), V::I64(0), V::I64(i64::MAX)],
            ),
            (number(DataType::U8), vec![V::U8(0), V::U8(255)]),
            (number(DataType::U16), vec![V::U16(1), V::U16(u16::MAX)]),
            (number(DataType::U32), vec![V::U32(1), V::U32(u32::MAX)]),
            (number(DataType::U64), vec![V::U64(0), V::U64(u64::MAX)]),
            (number(DataType::F16), vec![V::F16(-1.5), V::F16(0.25)]),
            (number(DataType::F32), vec![V::F32(-0.0), V::F32(0.1)]),
            (number(DataType::F64), vec![V::F64(-0.0), V::F64(0.1)]),
            (ValueType::Bool, vec![V::Bool(false), V::Bool(true)]),
            (
                ValueType::Utf8,
                vec![V::Utf8(String::new()), V::Utf8("é".into())],
            ),
            (
                ValueType::Binary,
                vec![V::Binary(vec![]), V::Binary(vec![255, 0])],
            ),
            (datetime_type, vec![datetime(-1), datetime(1_700_000_000)]),
            (
                decimal_type,
                vec![decimal(i128::MIN), decimal(-1), decimal(1)],
            ),
            (wide_type, vec![wide(i128::MIN), wide(5)]),
            (
                ValueType::Uuid,
                vec![V::Uuid(0), V::Uuid(1 << 100), V::Uuid(u128::MAX)],
            ),
        ];
        for (ty, values) in sorted {
            let mut bytes = Vec::new();
            for value in &values {
                write_value(&mut bytes, value);
            }
            write_sorted(&mut bytes, &values);
            let mut src = &bytes[..];
            for value in &values {
                // Compared as text, which tells -0.0 from 0.0.
                let read = read_value(&mut src, &ty);
                assert_eq!(format!("{read:?}"), format!("{:?}", Some(value)));
            }
            let read = read_sorted(&mut src, &ty);
            assert_eq!(format!("{read:?}"), format!("{:?}", Some(&values)));
            assert!(src.is_empty());
            for len in 0..bytes.len() {
                let mut src = &bytes[..len];
                let all = values.iter().try_for_each(|_| {
                    read_value(&mut src, &ty)?;
                    Some(())
                });
                assert!(all.is_none() || read_sorted(&mut src, &ty).is_none());
            }
        }
    }

    #[test]
    fn invalid_values_are_refused() {
        let mut too_large = Vec::new();
        write_varint(&mut too_large, 256);
        assert_eq!(read_value(&mut &too_large[..], &number(DataType::U8)), None);
        assert_eq!(read_value(&mut &[2][..], &ValueType::Bool), None);
        assert_eq!(read_value(&mut &[1, 0xff][..], &ValueType::Utf8), None);
        assert_eq!(read_value(&mut &[5, 1][..], &ValueType::Binary), None);
    }
}
