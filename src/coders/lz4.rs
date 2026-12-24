use crate::core::coder::{BlockCoder, Coder, CoderKind, ColumnData, DataType};
use crate::core::error::{ProtiumError, Result};
use crate::core::sections::take_count;
use crate::core::varint::write_varint;

/// LZ4: `[uncompressed size: varint] [LZ4 block]`.
///
/// Block because LZ4, like any LZ77-family compressor, needs the whole buffer
/// to find repeated substrings.
pub struct Lz4;

/// No compressed byte stands for more than this many.
const MAX_RATIO: usize = 255;

impl Coder for Lz4 {
    fn id(&self) -> &'static str {
        "lz4"
    }
    fn kind(&self) -> CoderKind {
        CoderKind::Block
    }
    fn accepted_input_type(&self) -> DataType {
        DataType::Bytes
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
}

impl BlockCoder for Lz4 {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(src) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        let mut out = Vec::new();
        write_varint(&mut out, src.len() as u64);
        out.extend(lz4_flex::compress(src));
        Ok(ColumnData::Bytes(out))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(src) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        let corrupted = |reason: String| ProtiumError::Corrupted {
            coder: self.id().into(),
            reason,
        };
        let mut block = &src[..];
        let size = take_count(self.id(), &mut block)?;
        if size > block.len().saturating_mul(MAX_RATIO) {
            return Err(corrupted("the uncompressed size is too large".into()));
        }
        let out = lz4_flex::decompress(block, size).map_err(|e| corrupted(e.to_string()))?;
        if out.len() != size {
            return Err(corrupted("the uncompressed size is wrong".into()));
        }
        Ok(ColumnData::Bytes(out))
    }
}
