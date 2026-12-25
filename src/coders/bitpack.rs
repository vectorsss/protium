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
//! - `bitpack_fixed`: `[count: varint] [packed bits]`
//! - `bitpack_auto`:  `[count: varint] [width: u8] [packed bits]`

use crate::core::coder::{
    AccessPattern, BlockCoder, Coder, CoderKind, ColumnData, DataType, MAX_RUN, NonBlockCoder,
};
use crate::core::error::{ProtiumError, Result};
use crate::core::sections::take_count;
use crate::core::varint::write_varint;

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
        // reading it is O(1) behind the count.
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
        let mut out = Vec::with_capacity(10 + packed_byte_len(values.len(), self.width));
        write_varint(&mut out, values.len() as u64);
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
        let mut bytes = &bytes[..];
        let block = Block {
            count: take_count(self.id(), &mut bytes)?,
            width: self.width,
            bytes,
        };
        unpack_as(self.data_type, &[block], self.id())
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

impl BitpackAuto {
    fn block<'a>(&self, input: &'a ColumnData) -> Result<Block<'a>> {
        let mut bytes = input.as_bytes(self.id())?;
        let count = take_count(self.id(), &mut bytes)?;
        let Some((&width, packed)) = bytes.split_first() else {
            return Err(ProtiumError::Corrupted {
                coder: self.id().into(),
                reason: "missing width byte".into(),
            });
        };
        let width = u32::from(width);
        if width > MAX_WIDTH {
            return Err(ProtiumError::Corrupted {
                coder: self.id().into(),
                reason: format!("width {width} exceeds max {MAX_WIDTH}"),
            });
        }
        Ok(Block {
            count,
            width,
            bytes: packed,
        })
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
        // The width is stored in front of the values; after reading it once,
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
        let mut out = Vec::with_capacity(11 + packed_byte_len(values.len(), width));
        write_varint(&mut out, values.len() as u64);
        out.push(width as u8);
        pack_into(&values, width, &mut out);
        Ok(ColumnData::Bytes(out))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        unpack_as(self.data_type, &[self.block(input)?], self.id())
    }

    fn decode_joined(&self, shared: &[u8], pages: &[ColumnData]) -> Result<ColumnData> {
        if !shared.is_empty() {
            // This is an error.
            return ColumnData::concat(self.decode_pages(shared, pages)?);
        }
        let blocks = pages.iter().map(|page| self.block(page));
        unpack_as(
            self.data_type,
            &blocks.collect::<Result<Vec<_>>>()?,
            self.id(),
        )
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

/// Packed values.
struct Block<'a> {
    count: usize,
    width: u32,
    bytes: &'a [u8],
}

/// The values of all blocks, one after the other.
fn unpack_as(data_type: DataType, blocks: &[Block], coder: &'static str) -> Result<ColumnData> {
    fn all<T: Packed>(blocks: &[Block], coder: &'static str) -> Result<Vec<T>> {
        let mut out = Vec::new();
        for (i, block) in blocks.iter().enumerate() {
            unpack(block, coder, &mut out)?;
            if i == 0 && blocks.len() > 1 {
                // The other blocks have as many values, or fewer.
                out.reserve_exact(out.len() * (blocks.len() - 1) + 8);
            }
        }
        Ok(out)
    }
    Ok(match data_type {
        DataType::I8 => ColumnData::I8(all(blocks, coder)?),
        DataType::I16 => ColumnData::I16(all(blocks, coder)?),
        DataType::I32 => ColumnData::I32(all(blocks, coder)?),
        DataType::I64 => ColumnData::I64(all(blocks, coder)?),
        DataType::U8 => ColumnData::U8(all(blocks, coder)?),
        DataType::U16 => ColumnData::U16(all(blocks, coder)?),
        DataType::U32 => ColumnData::U32(all(blocks, coder)?),
        DataType::U64 => ColumnData::U64(all(blocks, coder)?),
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

/// Append the values of a block to `out`.
fn unpack<T: Packed>(block: &Block, coder: &'static str, out: &mut Vec<T>) -> Result<()> {
    let &Block {
        count,
        width,
        bytes,
    } = block;
    let start = out.len();
    if width == 0 && count <= MAX_RUN {
        out.resize(start + count, T::default());
        return Ok(());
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
    out.reserve_exact(count.next_multiple_of(8));
    // With a constant width the compiler makes much faster code. These are the widths of
    // flags, lengths and row numbers in dictionaries.
    let all_bits = match width {
        1 => unpack_flags(bytes, out),
        2 => unpack_eights(bytes, 2, out),
        3 => unpack_eights(bytes, 3, out),
        4 => unpack_eights(bytes, 4, out),
        5 => unpack_eights(bytes, 5, out),
        6 => unpack_eights(bytes, 6, out),
        7 => unpack_eights(bytes, 7, out),
        8 => unpack_eights(bytes, 8, out),
        9 => unpack_eights(bytes, 9, out),
        10 => unpack_eights(bytes, 10, out),
        11 => unpack_eights(bytes, 11, out),
        12 => unpack_eights(bytes, 12, out),
        13 => unpack_eights(bytes, 13, out),
        14 => unpack_eights(bytes, 14, out),
        15 => unpack_eights(bytes, 15, out),
        16 => unpack_eights(bytes, 16, out),
        width => unpack_eights(bytes, width as usize, out),
    };
    // `MAX` has all the bits that a value can have.
    if all_bits > T::MAX {
        return Err(ProtiumError::Corrupted {
            coder: coder.into(),
            reason: format!("a value of {width} bits is above {}", T::MAX),
        });
    }
    out.truncate(start + count);
    Ok(())
}

/// Append the bits of `bytes` as values, the lowest one of every byte first. Returns all
/// bits that a value has.
fn unpack_flags<T: Packed>(bytes: &[u8], out: &mut Vec<T>) -> u64 {
    out.extend(bytes.iter().flat_map(|&byte| {
        // Byte `i` keeps bit `i`, and the addition moves it to the highest one.
        let spread = (u64::from(byte) * 0x0101_0101_0101_0101) & 0x8040_2010_0804_0201;
        let flags = (spread + 0x7F7F_7F7F_7F7F_7F7F) >> 7 & 0x0101_0101_0101_0101;
        flags
            .to_le_bytes()
            .map(|flag| T::from_bits(u64::from(flag)))
    }));
    1
}

/// Append values of `width` bits. Eight of them fill `width` bytes. Returns all bits that a
/// value has.
#[inline(always)]
fn unpack_eights<T: Packed>(bytes: &[u8], width: usize, out: &mut Vec<T>) -> u64 {
    let mask = u64::MAX >> (64 - width);
    let mut all_bits = 0;
    // One value is in up to nine bytes.
    let mut unpack = |window: &[u8; 72]| {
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
        out.extend_from_slice(&values.map(T::from_bits));
    };
    let mut rest = bytes;
    while let Some(window) = rest.first_chunk() {
        unpack(window);
        rest = &rest[width..];
    }
    while !rest.is_empty() {
        let mut window = [0; 72];
        window[..rest.len()].copy_from_slice(rest);
        unpack(&window);
        rest = rest.get(width..).unwrap_or_default();
    }
    all_bits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack<T: Packed>(bytes: &[u8], count: usize, width: u32) -> Result<Vec<T>> {
        let mut out = vec![T::from_bits(7); 3];
        let block = Block {
            count,
            width,
            bytes,
        };
        super::unpack(&block, "test", &mut out)?;
        Ok(out.split_off(3))
    }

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
                let unpacked: Vec<u64> = unpack(&packed, values.len(), width).unwrap();
                assert_eq!(unpacked, values, "{width} bits");
                // Bytes behind the values do not matter.
                packed.extend([0xff; 80]);
                let unpacked: Vec<u64> = unpack(&packed, values.len(), width).unwrap();
                assert_eq!(unpacked, values, "{width} bits");
                let fits = unpack::<i16>(&packed, values.len(), width).is_ok();
                assert_eq!(fits, width <= 15);
            }
        }
    }

    #[test]
    fn wrong_counts_are_errors() {
        let coder = BitpackAuto::new(DataType::U64).unwrap();
        for width in [0, 1, 17, 64] {
            for count in [1 << 25, 1 << 58, u64::MAX] {
                let mut block = Vec::new();
                write_varint(&mut block, count);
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
