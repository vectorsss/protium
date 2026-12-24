use pco::ChunkConfig;

use super::pco_chunks::{self, compress, decompress};
use crate::core::coder::{BlockCoder, Coder, CoderKind, ColumnData, DataType};
use crate::core::error::{ProtiumError, Result};

const ID: &str = "pcodec";

/// pcodec / pco. Typed-numeric block compressor for every integer width
/// (`i8`…`i64`, `u8`…`u64`) plus `f16`, `f32` and `f64`.
pub struct Pcodec {
    data_type: DataType,
    config: ChunkConfig,
}

impl Pcodec {
    /// Create a new pcodec block compressor.
    ///
    /// `data_type` must be an integer (`I8`…`I64`, `U8`…`U64`) or `F16` / `F32` / `F64`.
    /// `level` is the pco compression level (0–12); `None` uses the pco default.
    pub fn new(data_type: DataType, level: Option<usize>) -> Result<Self> {
        if !matches!(
            data_type,
            DataType::I8
                | DataType::I16
                | DataType::I32
                | DataType::I64
                | DataType::U8
                | DataType::U16
                | DataType::U32
                | DataType::U64
                | DataType::F16
                | DataType::F32
                | DataType::F64
        ) {
            return Err(ProtiumError::InvalidParam {
                coder: ID.into(),
                param: "<input_type>".into(),
                reason: format!(
                    "pcodec supports integer (i8..i64, u8..u64) and f16/f32/f64, got {data_type:?}"
                ),
            });
        }
        let config = pco_chunks::config(level);
        Ok(Self { data_type, config })
    }
}

impl Coder for Pcodec {
    fn id(&self) -> &'static str {
        ID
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
}

impl BlockCoder for Pcodec {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let bytes = match (self.data_type, input) {
            (DataType::I8, ColumnData::I8(xs)) => compress::<i8>(ID, xs, &self.config)?,
            (DataType::I16, ColumnData::I16(xs)) => compress::<i16>(ID, xs, &self.config)?,
            (DataType::I32, ColumnData::I32(xs)) => compress::<i32>(ID, xs, &self.config)?,
            (DataType::I64, ColumnData::I64(xs)) => compress::<i64>(ID, xs, &self.config)?,
            (DataType::U8, ColumnData::U8(xs)) => compress::<u8>(ID, xs, &self.config)?,
            (DataType::U16, ColumnData::U16(xs)) => compress::<u16>(ID, xs, &self.config)?,
            (DataType::U32, ColumnData::U32(xs)) => compress::<u32>(ID, xs, &self.config)?,
            (DataType::U64, ColumnData::U64(xs)) => compress::<u64>(ID, xs, &self.config)?,
            (DataType::F16, ColumnData::F16(xs)) => compress::<half::f16>(ID, xs, &self.config)?,
            (DataType::F32, ColumnData::F32(xs)) => compress::<f32>(ID, xs, &self.config)?,
            (DataType::F64, ColumnData::F64(xs)) => compress::<f64>(ID, xs, &self.config)?,
            _ => {
                return Err(ProtiumError::RuntimeType {
                    coder: self.id().into(),
                    expected: self.data_type,
                });
            }
        };
        Ok(ColumnData::Bytes(bytes))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(src) = input else {
            return Err(ProtiumError::RuntimeType {
                coder: self.id().into(),
                expected: DataType::Bytes,
            });
        };
        Ok(match self.data_type {
            DataType::I8 => ColumnData::I8(decompress::<i8>(ID, src)?),
            DataType::I16 => ColumnData::I16(decompress::<i16>(ID, src)?),
            DataType::I32 => ColumnData::I32(decompress::<i32>(ID, src)?),
            DataType::I64 => ColumnData::I64(decompress::<i64>(ID, src)?),
            DataType::U8 => ColumnData::U8(decompress::<u8>(ID, src)?),
            DataType::U16 => ColumnData::U16(decompress::<u16>(ID, src)?),
            DataType::U32 => ColumnData::U32(decompress::<u32>(ID, src)?),
            DataType::U64 => ColumnData::U64(decompress::<u64>(ID, src)?),
            DataType::F16 => ColumnData::F16(decompress::<half::f16>(ID, src)?),
            DataType::F32 => ColumnData::F32(decompress::<f32>(ID, src)?),
            DataType::F64 => ColumnData::F64(decompress::<f64>(ID, src)?),
            _ => unreachable!("validated in new()"),
        })
    }
}
