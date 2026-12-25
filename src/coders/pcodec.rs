use pco::ChunkConfig;

use super::pco_chunks::{
    self, compress, compress_pages, decompress, decompress_into, decompress_joined,
    decompress_pages,
};
use crate::core::coder::{
    BlockCoder, Coder, CoderKind, ColumnData, DataType, EncodedPages, NumbersMut, for_numbers,
};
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

/// Evaluates `$body` with `$variant` as the variant of [`ColumnData`] for a data type.
macro_rules! with_variant {
    ($data_type:expr, $variant:ident => $body:expr) => {
        with_variant!($data_type, $variant => $body,
            [I8, I16, I32, I64, U8, U16, U32, U64, F16, F32, F64])
    };
    ($data_type:expr, $variant:ident => $body:expr, [$($name:ident),*]) => {
        match $data_type {
            $(DataType::$name => {
                use ColumnData::$name as $variant;
                $body
            })*
            DataType::Bytes => unreachable!("validated in new()"),
        }
    };
}

impl Pcodec {
    fn wrong_type(&self) -> ProtiumError {
        ProtiumError::RuntimeType {
            coder: ID.into(),
            expected: self.data_type,
        }
    }
}

fn all_bytes(pages: &[ColumnData]) -> Result<Vec<&[u8]>> {
    pages.iter().map(|page| page.as_bytes(ID)).collect()
}

impl BlockCoder for Pcodec {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let bytes = with_variant!(self.data_type, Numbers => match input {
            Numbers(xs) => compress(ID, xs, &self.config)?,
            _ => return Err(self.wrong_type()),
        });
        Ok(ColumnData::Bytes(bytes))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let src = input.as_bytes(ID)?;
        Ok(with_variant!(self.data_type, Numbers => Numbers(decompress(ID, src)?)))
    }

    fn encode_pages(&self, pages: &[ColumnData]) -> Result<EncodedPages> {
        let (shared, pages) = with_variant!(self.data_type, Numbers => {
            let mut slices = Vec::with_capacity(pages.len());
            for page in pages {
                let Numbers(xs) = page else {
                    return Err(self.wrong_type());
                };
                slices.push(&xs[..]);
            }
            compress_pages(ID, &slices, &self.config)?
        });
        Ok(EncodedPages::new(shared, pages))
    }

    fn decode_pages(&self, shared: &[u8], pages: &[ColumnData]) -> Result<Vec<ColumnData>> {
        let pages = all_bytes(pages)?;
        Ok(with_variant!(self.data_type, Numbers => {
            let pages = decompress_pages(ID, shared, &pages)?;
            pages.into_iter().map(Numbers).collect()
        }))
    }

    fn decode_joined(&self, shared: &[u8], pages: &[ColumnData]) -> Result<ColumnData> {
        if let ([page], []) = (pages, shared) {
            return self.decode_block(page);
        }
        let pages = all_bytes(pages)?;
        Ok(with_variant!(self.data_type, Numbers => {
            Numbers(decompress_joined(ID, shared, &pages, usize::MAX)?)
        }))
    }

    fn decode_start(
        &self,
        shared: &[u8],
        pages: &[ColumnData],
        count: usize,
    ) -> Result<ColumnData> {
        if shared.is_empty() {
            return self.decode_joined(shared, pages);
        }
        let pages = all_bytes(pages)?;
        Ok(with_variant!(self.data_type, Numbers => {
            Numbers(decompress_joined(ID, shared, &pages, count)?)
        }))
    }

    fn decode_into(&self, shared: &[u8], pages: &[ColumnData], out: NumbersMut<'_>) -> Result<()> {
        if out.data_type() != self.data_type {
            return Err(self.wrong_type());
        }
        let pages = all_bytes(pages)?;
        for_numbers!(out, values => decompress_into(ID, shared, &pages, values))
    }
}
