//! Bit-packing coders — fixed and auto widths.
//!
//! Accepts any integer type (signed or unsigned). Values must be
//! non-negative at encode time; negative values are rejected with
//! `CoderFailed`. Decode preserves the original type, so compositions like
//! `deltamin(I64) → bitpack_auto(I64)` — where deltamin guarantees
//! non-negative output — work naturally.
//!
//! Output format (LSB-first packed bits):
//!
//! - `bitpack_fixed`: `[8B count u64 LE][packed bits]`
//! - `bitpack_auto`:  `[8B count u64 LE][1B width][packed bits]`

use crate::core::coder::{
    AccessPattern, BlockCoder, Coder, CoderKind, ColumnData, DataType, MAX_RUN, NonBlockCoder,
};
use crate::core::error::{ProtiumError, Result};

const MAX_WIDTH: u32 = 64;

/// Fixed-width bit-packing. Width is declared in the schema and every value
/// must fit in `width` bits. Non-block.
pub struct BitpackFixed {
    data_type: DataType,
    width: u32,
}

impl BitpackFixed {
    /// Create a new fixed-width bitpacker.
    ///
    /// `data_type` must be an integer type; `width` must be ≤ the type's bit width.
    pub fn new(data_type: DataType, width: u32) -> Result<Self> {
        if !data_type.is_integer() {
            return Err(ProtiumError::InvalidParam {
                coder: "bitpack_fixed".into(),
                param: "<input_type>".into(),
                reason: format!("bitpack_fixed only supports integer types, got {data_type:?}"),
            });
        }
        if width > MAX_WIDTH {
            return Err(ProtiumError::CoderFailed {
                coder: "bitpack_fixed".into(),
                reason: format!("width {width} exceeds max {MAX_WIDTH}"),
            });
        }
        let max_width = (data_type
            .byte_width()
            .ok_or_else(|| ProtiumError::InvalidParam {
                coder: "bitpack_fixed".into(),
                param: "<input_type>".into(),
                reason: format!("no byte width for {data_type:?}"),
            })?
            * 8) as u32;
        if width > max_width {
            return Err(ProtiumError::CoderFailed {
                coder: "bitpack_fixed".into(),
                reason: format!("width {width} exceeds {data_type:?}'s {max_width} bits"),
            });
        }
        Ok(Self { data_type, width })
    }

    /// Returns the bit-packing width (number of bits per value).
    pub fn width(&self) -> u32 {
        self.width
    }
}

impl Coder for BitpackFixed {
    fn id(&self) -> &'static str {
        "bitpack_fixed"
    }
    fn kind(&self) -> CoderKind {
        CoderKind::NonBlock
    }
    fn accepted_input_type(&self) -> DataType {
        self.data_type
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
    fn access_pattern(&self) -> AccessPattern {
        // i-th value lives at bit offset i * width in the packed region;
        // reading it is O(1) given the 8-byte count header is skipped.
        AccessPattern::RandomAccess
    }
}

impl NonBlockCoder for BitpackFixed {
    fn encode(&self, input: &ColumnData) -> Result<ColumnData> {
        let values = to_u64_vec(self.data_type, input, self.id())?;
        let max_allowed: u64 = if self.width == 0 {
            0
        } else if self.width == 64 {
            u64::MAX
        } else {
            (1u64 << self.width) - 1
        };
        for &v in &values {
            if v > max_allowed {
                return Err(ProtiumError::CoderFailed {
                    coder: self.id().into(),
                    reason: format!("value {v} exceeds {}-bit range", self.width),
                });
            }
        }
        if self.width == 0 && values.len() > MAX_RUN {
            return Err(ProtiumError::CoderFailed {
                coder: self.id().into(),
                reason: format!("more than {MAX_RUN} values with a width of 0 bits"),
            });
        }
        let mut out = Vec::with_capacity(8 + packed_byte_len(values.len(), self.width));
        out.extend_from_slice(&(values.len() as u64).to_le_bytes());
        pack_into(&values, self.width, &mut out);
        Ok(ColumnData::Bytes(out))
    }

    fn decode(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(bytes) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        let (count, rest) = read_count(bytes, self.id())?;
        unpack_as(self.data_type, rest, count, self.width, self.id())
    }
}

/// Auto-width bit-packing. Scans the column for max, derives width, stores
/// width in output header. Block.
pub struct BitpackAuto {
    data_type: DataType,
}

impl BitpackAuto {
    /// Create a new auto-width bitpacker for an integer `data_type`.
    pub fn new(data_type: DataType) -> Result<Self> {
        if !data_type.is_integer() {
            return Err(ProtiumError::InvalidParam {
                coder: "bitpack_auto".into(),
                param: "<input_type>".into(),
                reason: format!("bitpack_auto only supports integer types, got {data_type:?}"),
            });
        }
        Ok(Self { data_type })
    }
}

impl Coder for BitpackAuto {
    fn id(&self) -> &'static str {
        "bitpack_auto"
    }
    fn kind(&self) -> CoderKind {
        CoderKind::Block
    }
    fn accepted_input_type(&self) -> DataType {
        self.data_type
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
    fn access_pattern(&self) -> AccessPattern {
        // Width is stored in the 9-byte header; after reading it once,
        // i-th value is O(1) at bit offset i * width.
        AccessPattern::RandomAccess
    }
}

impl BlockCoder for BitpackAuto {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let values = to_u64_vec(self.data_type, input, self.id())?;
        let max = values.iter().copied().max().unwrap_or(0);
        let width = match max {
            0 if values.len() > MAX_RUN => 1,
            _ => u64::BITS - max.leading_zeros(),
        };
        let mut out = Vec::with_capacity(9 + packed_byte_len(values.len(), width));
        out.extend_from_slice(&(values.len() as u64).to_le_bytes());
        out.push(width as u8);
        pack_into(&values, width, &mut out);
        Ok(ColumnData::Bytes(out))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(bytes) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        let (count, rest) = read_count(bytes, self.id())?;
        if rest.is_empty() {
            return Err(ProtiumError::Corrupted {
                coder: self.id().into(),
                reason: "missing width byte".into(),
            });
        }
        let width = rest[0] as u32;
        if width > MAX_WIDTH {
            return Err(ProtiumError::Corrupted {
                coder: self.id().into(),
                reason: format!("width {width} exceeds max {MAX_WIDTH}"),
            });
        }
        unpack_as(self.data_type, &rest[1..], count, width, self.id())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn check_non_negative<T: Copy + PartialOrd + Default + std::fmt::Display>(
    xs: &[T],
    coder_id: &'static str,
) -> Result<()> {
    if let Some(&neg) = xs.iter().find(|&&v| v < T::default()) {
        return Err(ProtiumError::CoderFailed {
            coder: coder_id.into(),
            reason: format!("negative input value {neg} not supported"),
        });
    }
    Ok(())
}

fn to_u64_vec(dt: DataType, input: &ColumnData, coder_id: &'static str) -> Result<Vec<u64>> {
    Ok(match (dt, input) {
        (DataType::I8, ColumnData::I8(xs)) => {
            check_non_negative(xs, coder_id)?;
            xs.iter().map(|&x| x as u64).collect()
        }
        (DataType::I16, ColumnData::I16(xs)) => {
            check_non_negative(xs, coder_id)?;
            xs.iter().map(|&x| x as u64).collect()
        }
        (DataType::I32, ColumnData::I32(xs)) => {
            check_non_negative(xs, coder_id)?;
            xs.iter().map(|&x| x as u64).collect()
        }
        (DataType::I64, ColumnData::I64(xs)) => {
            check_non_negative(xs, coder_id)?;
            xs.iter().map(|&x| x as u64).collect()
        }
        (DataType::U8, ColumnData::U8(xs)) => xs.iter().map(|&x| x as u64).collect(),
        (DataType::U16, ColumnData::U16(xs)) => xs.iter().map(|&x| x as u64).collect(),
        (DataType::U32, ColumnData::U32(xs)) => xs.iter().map(|&x| x as u64).collect(),
        (DataType::U64, ColumnData::U64(xs)) => xs.clone(),
        _ => {
            return Err(ProtiumError::RuntimeType {
                coder: coder_id.into(),
                expected: dt,
            });
        }
    })
}

/// An integer type that packed values can have.
trait Packed: Copy + Default {
    /// The largest value.
    const MAX: u64;
    /// `value` must not be above [`Self::MAX`].
    fn from_bits(value: u64) -> Self;
}

macro_rules! impl_packed {
    ($($type:ty),*) => {
        $(impl Packed for $type {
            const MAX: u64 = <$type>::MAX as u64;
            fn from_bits(value: u64) -> Self {
                value as Self
            }
        })*
    };
}
impl_packed!(i8, i16, i32, i64, u8, u16, u32, u64);

fn unpack_as(
    data_type: DataType,
    bytes: &[u8],
    count: usize,
    width: u32,
    coder: &'static str,
) -> Result<ColumnData> {
    Ok(match data_type {
        DataType::I8 => ColumnData::I8(unpack(bytes, count, width, coder)?),
        DataType::I16 => ColumnData::I16(unpack(bytes, count, width, coder)?),
        DataType::I32 => ColumnData::I32(unpack(bytes, count, width, coder)?),
        DataType::I64 => ColumnData::I64(unpack(bytes, count, width, coder)?),
        DataType::U8 => ColumnData::U8(unpack(bytes, count, width, coder)?),
        DataType::U16 => ColumnData::U16(unpack(bytes, count, width, coder)?),
        DataType::U32 => ColumnData::U32(unpack(bytes, count, width, coder)?),
        DataType::U64 => ColumnData::U64(unpack(bytes, count, width, coder)?),
        _ => {
            return Err(ProtiumError::RuntimeType {
                coder: coder.into(),
                expected: data_type,
            });
        }
    })
}

fn packed_byte_len(count: usize, width: u32) -> usize {
    (count * width as usize).div_ceil(8)
}

/// Append the lowest `width` bits of every value. No value may need more bits.
fn pack_into(xs: &[u64], width: u32, out: &mut Vec<u8>) {
    let mut pending = 0u128;
    let mut bits = 0; // in `pending`, below 64 between values
    for &v in xs {
        pending |= u128::from(v) << bits;
        bits += width;
        if bits >= 64 {
            out.extend_from_slice(&(pending as u64).to_le_bytes());
            pending >>= 64;
            bits -= 64;
        }
    }
    out.extend_from_slice(&pending.to_le_bytes()[..bits.div_ceil(8) as usize]);
}

fn read_count<'a>(bytes: &'a [u8], coder_id: &'static str) -> Result<(usize, &'a [u8])> {
    if bytes.len() < 8 {
        return Err(ProtiumError::Corrupted {
            coder: coder_id.into(),
            reason: format!("header truncated: got {} bytes, need 8", bytes.len()),
        });
    }
    // SAFETY: bytes.len() >= 8 is checked above; bytes[..8] is exactly 8 bytes.
    let count = u64::from_le_bytes(bytes[..8].try_into().map_err(|_| ProtiumError::Corrupted {
        coder: coder_id.into(),
        reason: "header read failed".into(),
    })?) as usize;
    Ok((count, &bytes[8..]))
}

fn unpack<T: Packed>(
    bytes: &[u8],
    count: usize,
    width: u32,
    coder: &'static str,
) -> Result<Vec<T>> {
    if width == 0 && count <= MAX_RUN {
        return Ok(vec![T::default(); count]);
    }
    // In `u128`, because a damaged count can be anything.
    let needed = (count as u128 * u128::from(width)).div_ceil(8);
    if width == 0 || needed > bytes.len() as u128 {
        return Err(ProtiumError::Corrupted {
            coder: coder.into(),
            reason: format!(
                "{} packed bytes are too few for {count} values of {width} bits",
                bytes.len()
            ),
        });
    }
    let bytes = &bytes[..needed as usize];
    let mask = u64::MAX >> (u64::BITS - width);
    let width = width as usize;
    // Eight values fill `width` bytes. One value is in up to nine bytes.
    let mut out = Vec::with_capacity(count.next_multiple_of(8));
    let mut all_bits = 0;
    for start in (0..bytes.len()).step_by(width) {
        const WINDOW: usize = 72;
        let mut padded = [0; WINDOW];
        let window: &[u8; WINDOW] = match bytes[start..].first_chunk() {
            Some(window) => window,
            None => {
                let rest = &bytes[start..];
                padded[..rest.len()].copy_from_slice(rest);
                &padded
            }
        };
        let values: [u64; 8] = std::array::from_fn(|i| {
            let (byte, bit) = (i * width / 8, i * width % 8);
            let mut word = [0; 8];
            word.copy_from_slice(&window[byte..byte + 8]);
            let mut value = u64::from_le_bytes(word) >> bit;
            if bit + width > 64 {
                value |= u64::from(window[byte + 8]) << (64 - bit);
            }
            value & mask
        });
        all_bits = values.iter().fold(all_bits, |all, value| all | value);
        out.extend(values.map(T::from_bits));
    }
    // `MAX` has all the bits that a value can have.
    if all_bits > T::MAX {
        return Err(ProtiumError::Corrupted {
            coder: coder.into(),
            reason: format!("a value of {width} bits is above {}", T::MAX),
        });
    }
    out.truncate(count);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_width_comes_back() {
        for width in 1..=64 {
            for count in [1, 7, 8, 9, 63, 64, 65, 200] {
                let mask = u64::MAX >> (64 - width);
                let mut values: Vec<u64> = (1..=count)
                    .map(|i: u64| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) & mask)
                    .collect();
                values[0] = mask;
                let mut packed = Vec::new();
                pack_into(&values, width, &mut packed);
                assert_eq!(packed.len(), packed_byte_len(values.len(), width));
                let unpacked: Vec<u64> = unpack(&packed, values.len(), width, "test").unwrap();
                assert_eq!(unpacked, values, "{width} bits");
                // Bytes behind the values do not matter.
                packed.extend([0xff; 80]);
                let unpacked: Vec<u64> = unpack(&packed, values.len(), width, "test").unwrap();
                assert_eq!(unpacked, values, "{width} bits");
                let fits = unpack::<i16>(&packed, values.len(), width, "test").is_ok();
                assert_eq!(fits, width <= 15);
            }
        }
    }

    #[test]
    fn wrong_counts_are_errors() {
        let coder = BitpackAuto::new(DataType::U64).unwrap();
        for width in [0, 1, 17, 64] {
            for count in [1 << 25, 1 << 58, u64::MAX] {
                let mut block = count.to_le_bytes().to_vec();
                block.push(width);
                block.extend([0; 100]);
                assert!(coder.decode_block(&ColumnData::Bytes(block)).is_err());
            }
        }
    }

    #[test]
    fn many_zeros_come_back() {
        let coder = BitpackAuto::new(DataType::U8).unwrap();
        for len in [MAX_RUN, MAX_RUN + 1] {
            let zeros = ColumnData::U8(vec![0; len]);
            let block = coder.encode_block(&zeros).unwrap();
            assert!(coder.decode_block(&block).unwrap() == zeros);
        }
    }
}
