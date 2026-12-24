//! The footer: where the data of every column is, and what is known about it.

use std::io::{Read, Seek, SeekFrom, Write};

use serde::{Deserialize, Serialize};

use super::{FOOTER_ZSTD_LEVEL, HEADER_LEN, SCHEMA_ZSTD_LEVEL};
use crate::core::error::{ProtiumError, Result};
use crate::core::footer_stats::{ContainmentFilter, MinMaxValue};
use crate::core::registry::CoderSpec;
use crate::core::schema::Schema;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Footer {
    /// CRC32C of the compressed schema in the header. Files in catalog mode do
    /// not have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) schema_crc32c: Option<u32>,
    pub(super) stripes: Vec<StripeIndex>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StripeIndex {
    pub(super) row_count: u64,
    pub(super) columns: Vec<LogicalLocation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) groups: Vec<GroupLocation>,
}

/// Columns of a stripe that are stored as a table of their distinct rows. Their
/// entries in [`StripeIndex::columns`] hold the table, but statistics and filters
/// describe the whole column.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct GroupLocation {
    /// Positions in the schema.
    pub(super) columns: Vec<usize>,
    /// Rows in the table.
    pub(super) distinct: u64,
    /// The row of the table for every row of the stripe, as `U32`.
    pub(super) offset: u64,
    pub(super) length: u64,
    pub(super) crc32c: u32,
    pub(super) encoding: Vec<CoderSpec>,
}

impl GroupLocation {
    pub(super) fn read_bytes<R: Read + Seek>(
        &self,
        inner: &mut R,
        body_start: u64,
    ) -> Result<Vec<u8>> {
        inner.seek(SeekFrom::Start(body_start + self.offset))?;
        let mut bytes = vec![0u8; self.length as usize];
        inner.read_exact(&mut bytes)?;
        let actual = crc32c::crc32c(&bytes);
        if actual != self.crc32c {
            return Err(corrupted_group(format!(
                "CRC32C mismatch: stored {:#x}, computed {actual:#x}",
                self.crc32c
            )));
        }
        Ok(bytes)
    }
}

pub(super) fn corrupted_group(reason: String) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: "<column group>".into(),
        reason,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct LogicalLocation {
    pub(super) physical: Vec<PhysicalLocation>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct PhysicalLocation {
    pub(super) offset: u64,
    pub(super) length: u64,
    /// CRC32C of the encoded bytes for this physical column. Always written by
    /// the writer; `#[serde(default)]` keeps deserialization total if absent.
    #[serde(default)]
    pub(super) crc32c: u32,
    /// Minimum value for this physical column. `None` if the column was
    /// empty, all-null, all-NaN (for floats), or stats were disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) min: Option<MinMaxValue>,
    /// Maximum value for this physical column. `None` for the same reasons
    /// as `min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max: Option<MinMaxValue>,
    /// Count of null/missing rows for this physical column. `None` if stats
    /// were disabled. Zero for non-nullable columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) null_count: Option<u64>,
    /// Whether a float leaf holds NaN or infinities, which `min`/`max` leave
    /// out. `None` for other types, or if stats were disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) has_non_finite: Option<bool>,
    /// The leaf's distinct values, if there are few enough. While a file is
    /// being written this also holds Bloom filters, which [`write_tail`] moves
    /// out of the footer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) filter: Option<ContainmentFilter>,
    /// Where the leaf's Bloom filter is stored, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) bloom: Option<BloomLocation>,
}

/// A Bloom filter in the section between the column data and the footer.
///
/// The stored bytes are the bit array; its length gives the number of bits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BloomLocation {
    /// Relative to the start of the body, like [`PhysicalLocation::offset`].
    pub(super) offset: u64,
    pub(super) length: u64,
    pub(super) crc32c: u32,
    /// Number of hash functions.
    pub(super) k: u8,
}

impl BloomLocation {
    pub(super) fn read<R: Read + Seek>(
        &self,
        inner: &mut R,
        body_start: u64,
    ) -> Result<ContainmentFilter> {
        let corrupted = |reason: String| ProtiumError::Corrupted {
            coder: "<bloom filter>".into(),
            reason,
        };
        let m = u32::try_from(self.length.saturating_mul(8))
            .ok()
            .filter(|&m| m > 0)
            .ok_or_else(|| corrupted(format!("invalid length {}", self.length)))?;
        inner.seek(SeekFrom::Start(body_start + self.offset))?;
        let mut bits = vec![0u8; self.length as usize];
        inner.read_exact(&mut bits)?;
        let actual = crc32c::crc32c(&bits);
        if actual != self.crc32c {
            return Err(corrupted(format!(
                "CRC32C mismatch: stored {:#x}, computed {actual:#x}",
                self.crc32c
            )));
        }
        Ok(ContainmentFilter::Bloom { bits, m, k: self.k })
    }
}

/// Write the schema into the header of a self-contained file, and return the
/// CRC32C that goes into the footer.
pub(super) fn write_schema<W: Write>(dst: &mut W, schema: &Schema) -> Result<u32> {
    let compressed = zstd::encode_all(&schema.to_json()?[..], SCHEMA_ZSTD_LEVEL)
        .map_err(|e| ProtiumError::Format(format!("zstd compress schema: {e}")))?;
    let schema_len: u32 = compressed
        .len()
        .try_into()
        .map_err(|_| ProtiumError::Format("compressed schema exceeds u32 length".into()))?;
    dst.write_all(&schema_len.to_le_bytes())?;
    dst.write_all(&compressed)?;
    Ok(crc32c::crc32c(&compressed))
}

/// Write everything that follows the column data: the Bloom filters held in
/// `stripes`, the footer, and the trailer that echoes `header`.
///
/// The Bloom filters of one column are adjacent across stripes, because a query
/// needs all of them for the few columns it compares.
pub(super) fn write_tail<W: Write + Seek>(
    dst: &mut W,
    body_start: u64,
    mut stripes: Vec<StripeIndex>,
    schema_crc32c: Option<u32>,
    header: &[u8; HEADER_LEN],
) -> Result<()> {
    let leaf_counts: Vec<usize> = stripes.first().map_or_else(Vec::new, |s| {
        s.columns.iter().map(|c| c.physical.len()).collect()
    });
    for (col, &leaves) in leaf_counts.iter().enumerate() {
        for leaf in 0..leaves {
            for stripe in &mut stripes {
                let loc = &mut stripe.columns[col].physical[leaf];
                if let Some(ContainmentFilter::Bloom { bits, k, .. }) = &loc.filter {
                    loc.bloom = Some(BloomLocation {
                        offset: dst.stream_position()? - body_start,
                        length: bits.len() as u64,
                        crc32c: crc32c::crc32c(bits),
                        k: *k,
                    });
                    dst.write_all(bits)?;
                    loc.filter = None;
                }
            }
        }
    }

    let footer_json = serde_json::to_vec(&Footer {
        schema_crc32c,
        stripes,
    })?;
    let footer_bytes = zstd::encode_all(&footer_json[..], FOOTER_ZSTD_LEVEL)
        .map_err(|e| ProtiumError::Format(format!("zstd compress footer: {e}")))?;
    // The CRC is over the compressed bytes, so corruption is detected before
    // decompression.
    let footer_crc = crc32c::crc32c(&footer_bytes);
    dst.write_all(&footer_bytes)?;
    dst.write_all(&(footer_bytes.len() as u64).to_le_bytes())?;
    dst.write_all(&footer_crc.to_le_bytes())?;
    dst.write_all(header)?;
    dst.flush()?;
    Ok(())
}
