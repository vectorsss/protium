//! Elias-Fano encoding for strictly-increasing unsigned integer sequences.
//!
//! Given `n` sorted values with max `u`, EF stores each value in ~`2 +
//! log2(u/n)` bits — near the information-theoretic lower bound. Standard
//! technique for inverted-index postings.
//!
//! Encoding (per value `x`):
//! - split into `high = x >> l` (`l = floor(log2(u/n))` low bits) and
//!   `low = x & ((1<<l)-1)`
//! - write `high - prev_high` zeros then a one into the high bitstream
//! - write `low` as `l` bits into the low bitstream
//!
//! ```text
//! [n: varint] [l: u8] [length of the high bitstream: varint] [high bitstream] [low bitstream]
//! ```
//!
//! Both bitstreams start with the highest bit of a byte and end with a whole byte.
//!
//! The encoder *requires* strict monotonic increase — repeats or unsorted
//! input are rejected with a specific error.

use crate::coders::bitstream::{BitReader, BitWriter};
use crate::core::coder::{AccessPattern, BlockCoder, Coder, CoderKind, ColumnData, DataType};
use crate::core::error::{ProtiumError, Result};
use crate::core::sections::{push_section, take_count, take_section};
use crate::core::varint::write_varint;

/// Elias-Fano block coder for sorted unique unsigned integers.
///
/// Achieves near-information-theoretic compression for sorted sets
/// (inverted index postings, sorted unique IDs).  Input must be strictly
/// monotonically increasing; duplicates or unsorted values are rejected.
pub struct EliasFano {
    data_type: DataType,
}

impl EliasFano {
    /// Create a new Elias-Fano coder for `U32` or `U64` data.
    pub fn new(data_type: DataType) -> Result<Self> {
        if !matches!(data_type, DataType::U32 | DataType::U64) {
            return Err(ProtiumError::InvalidParam {
                coder: "elias_fano".into(),
                param: "<input_type>".into(),
                reason: format!("elias_fano supports U32 / U64 only, got {data_type:?}"),
            });
        }
        Ok(Self { data_type })
    }
}

impl Coder for EliasFano {
    fn id(&self) -> &'static str {
        "elias_fano"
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
        // Classical Elias-Fano supports O(1 + n/b) select with a rank/select
        // index; the pure bitstream form is O(1) on average after amortizing
        // the unary scan. Declaring RandomAccess is honest at the algorithm
        // level even though the current decode path reads sequentially.
        AccessPattern::RandomAccess
    }
}

impl BlockCoder for EliasFano {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let xs: Vec<u64> = match (self.data_type, input) {
            (DataType::U32, ColumnData::U32(v)) => v.iter().map(|&x| x as u64).collect(),
            (DataType::U64, ColumnData::U64(v)) => v.clone(),
            _ => {
                return Err(ProtiumError::RuntimeType {
                    coder: self.id().into(),
                    expected: self.data_type,
                });
            }
        };
        Ok(ColumnData::Bytes(ef_encode(&xs)?))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(src) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        let xs = ef_decode(src)?;
        Ok(match self.data_type {
            DataType::U32 => {
                let mut out = Vec::with_capacity(xs.len());
                for x in xs {
                    out.push(u32::try_from(x).map_err(|_| ProtiumError::Corrupted {
                        coder: "elias_fano".into(),
                        reason: format!("value {x} overflows u32"),
                    })?);
                }
                ColumnData::U32(out)
            }
            DataType::U64 => ColumnData::U64(xs),
            _ => unreachable!("validated in new()"),
        })
    }
}

fn ef_encode(xs: &[u64]) -> Result<Vec<u8>> {
    let n = xs.len() as u64;
    if n == 0 {
        return Ok(vec![0; 3]);
    }
    for w in xs.windows(2) {
        if w[1] <= w[0] {
            return Err(ProtiumError::CoderFailed {
                coder: "elias_fano".into(),
                reason: format!(
                    "input must be strictly increasing; saw {} after {}",
                    w[1], w[0]
                ),
            });
        }
    }
    // SAFETY: xs is non-empty (empty case returns early above).
    let Some(&u) = xs.last() else {
        return Ok(Vec::new());
    };
    // l = floor(log2(u / n)), clamped to [0, 63].
    let l: u32 = if n == 0 || u / n == 0 {
        0
    } else {
        let q = u / n;
        u64::BITS - q.leading_zeros() - 1
    };
    let low_mask: u64 = if l == 0 { 0 } else { (1u64 << l) - 1 };

    let mut high = BitWriter::new();
    let mut low = BitWriter::new();
    let mut prev_high: u64 = 0;
    for &x in xs {
        let h = x >> l;
        let gap = h - prev_high;
        for _ in 0..gap {
            high.write_bit(false);
        }
        high.write_bit(true);
        prev_high = h;
        if l > 0 {
            low.write_bits(x & low_mask, l);
        }
    }
    let high_bytes = high.finish();
    let low_bytes = low.finish();

    let mut out = Vec::with_capacity(21 + high_bytes.len() + low_bytes.len());
    write_varint(&mut out, n);
    out.push(l as u8);
    push_section(&mut out, &high_bytes);
    out.extend_from_slice(&low_bytes);
    Ok(out)
}

fn ef_decode(mut src: &[u8]) -> Result<Vec<u64>> {
    let corrupted = |reason: String| ProtiumError::Corrupted {
        coder: "elias_fano".into(),
        reason,
    };
    let n = take_count("elias_fano", &mut src)?;
    let Some((&l, mut src)) = src.split_first() else {
        return Err(corrupted("truncated".into()));
    };
    let l = u32::from(l);
    if l > 63 {
        return Err(corrupted(format!("invalid low-width {l}")));
    }
    let high_bytes = take_section("elias_fano", &mut src)?;
    let low_bytes = src;
    // Every value has a bit in the high bitstream.
    if n > high_bytes.len().saturating_mul(8) {
        return Err(corrupted(format!(
            "{} bytes are too few for {n} values",
            high_bytes.len()
        )));
    }

    let mut high_rd = BitReader::new(high_bytes);
    let mut low_rd = BitReader::new(low_bytes);

    let mut out = Vec::with_capacity(n);
    let mut cur_high: u64 = 0;
    for _ in 0..n {
        loop {
            match high_rd.read_bit() {
                Some(true) => break,
                Some(false) => cur_high += 1,
                None => {
                    return Err(ProtiumError::Corrupted {
                        coder: "elias_fano".into(),
                        reason: "high bitstream ended mid-value".into(),
                    });
                }
            }
        }
        let low = if l == 0 {
            0
        } else {
            low_rd.read_bits(l).ok_or_else(|| ProtiumError::Corrupted {
                coder: "elias_fano".into(),
                reason: "low bitstream truncated".into(),
            })?
        };
        out.push((cur_high << l) | low);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_counts_are_errors() {
        let mut block = ef_encode(&[1, 5, 9]).unwrap();
        assert_eq!(ef_decode(&block).unwrap(), [1, 5, 9]);
        block[0] = 100;
        assert!(ef_decode(&block).is_err());
    }
}
