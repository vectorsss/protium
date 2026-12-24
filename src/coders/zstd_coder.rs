use ::zstd::zstd_safe::{CCtx, CParameter, DCtx};

use crate::core::coder::{BlockCoder, Coder, CoderKind, ColumnData, DataType, EncodedPages};
use crate::core::error::{ProtiumError, Result};

/// Zstandard. Block coder: compresses the whole input buffer at once.
pub struct Zstd {
    level: i32,
}

impl Zstd {
    /// Create a new Zstandard block compressor at the given `level` (1–22;
    /// level 3 is the zstd default).
    pub fn new(level: i32) -> Self {
        Self { level }
    }
}

impl Default for Zstd {
    fn default() -> Self {
        Self::new(3)
    }
}

impl Coder for Zstd {
    fn id(&self) -> &'static str {
        "zstd"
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

/// The pages of a column use the first one as a dictionary if that saves at least this
/// part of the second one. Then reading a page decompresses the first one too.
const MIN_SAVING: usize = 50;

/// No compressed byte stands for more than this many: the shortest block has 4 bytes and
/// stands for up to 128 KB.
const MAX_RATIO: u64 = 32 * 1024;

fn error(code: usize) -> ProtiumError {
    ProtiumError::CoderFailed {
        coder: "zstd".into(),
        reason: ::zstd::zstd_safe::get_error_name(code).into(),
    }
}

fn corrupted(reason: &str) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: "zstd".into(),
        reason: reason.into(),
    }
}

/// One frame, which tells its uncompressed size. `prefix` is what comes before `src`.
fn compress<'a>(context: &mut CCtx<'a>, src: &[u8], prefix: &'a [u8]) -> Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(::zstd::zstd_safe::compress_bound(src.len()));
    // The prefix holds for one frame.
    context.ref_prefix(prefix).map_err(error)?;
    context.compress2(&mut frame, src).map_err(error)?;
    Ok(frame)
}

fn decompress<'a>(context: &mut DCtx<'a>, frame: &[u8], prefix: &'a [u8]) -> Result<Vec<u8>> {
    let size = ::zstd::zstd_safe::get_frame_content_size(frame)
        .ok()
        .flatten()
        .ok_or_else(|| corrupted("no uncompressed size"))?;
    if size > (frame.len() as u64).saturating_mul(MAX_RATIO) {
        return Err(corrupted("the uncompressed size is too large"));
    }
    let mut out = Vec::with_capacity(size as usize);
    context.ref_prefix(prefix).map_err(error)?;
    context
        .decompress(&mut out, frame)
        .map_err(|code| corrupted(::zstd::zstd_safe::get_error_name(code)))?;
    if out.len() as u64 != size {
        return Err(corrupted("the uncompressed size is wrong"));
    }
    Ok(out)
}

/// The content of one frame that stands alone.
pub(crate) fn decompress_frame(frame: &[u8]) -> Result<Vec<u8>> {
    decompress(&mut DCtx::create(), frame, &[])
}

impl Zstd {
    fn compressor(&self) -> Result<CCtx<'_>> {
        let mut context = CCtx::create();
        let level = CParameter::CompressionLevel(self.level);
        context.set_parameter(level).map_err(error)?;
        Ok(context)
    }

    /// A frame with `src`, whose prefix is the first `prefix` bytes of `joined`.
    ///
    /// zstd compresses `src` in another way if it lies behind the prefix in memory. So
    /// that equal data gives equal files, it always does here, which is also faster and
    /// gives smaller frames.
    fn compress_after(&self, joined: &mut Vec<u8>, prefix: usize, src: &[u8]) -> Result<Vec<u8>> {
        joined.truncate(prefix);
        joined.extend_from_slice(src);
        let (prefix, src) = joined.split_at(prefix);
        compress(&mut self.compressor()?, src, prefix)
    }
}

/// If the pages share anything, it is the first page, which then is empty itself. It is
/// the prefix of all others.
impl BlockCoder for Zstd {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let src = input.as_bytes(self.id())?;
        let frame = compress(&mut self.compressor()?, src, &[])?;
        Ok(ColumnData::Bytes(frame))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let frame = input.as_bytes(self.id())?;
        decompress_frame(frame).map(ColumnData::Bytes)
    }

    fn encode_pages(&self, pages: &[ColumnData]) -> Result<EncodedPages> {
        let mut sources = Vec::with_capacity(pages.len());
        for page in pages {
            sources.push(page.as_bytes(self.id())?);
        }
        let mut frames = Vec::with_capacity(pages.len());
        if let [first, second, rest @ ..] = &sources[..] {
            let alone = compress(&mut self.compressor()?, second, &[])?;
            let mut joined = first.to_vec();
            let after_first = self.compress_after(&mut joined, first.len(), second)?;
            if after_first.len() + alone.len() / MIN_SAVING < alone.len() {
                frames.extend([Vec::new(), after_first]);
                for src in rest {
                    frames.push(self.compress_after(&mut joined, first.len(), src)?);
                }
                let shared = compress(&mut self.compressor()?, first, &[])?;
                return Ok(EncodedPages::new(shared, frames));
            }
        }
        let mut context = self.compressor()?;
        for src in sources {
            frames.push(compress(&mut context, src, &[])?);
        }
        Ok(EncodedPages::new(Vec::new(), frames))
    }

    fn decode_pages(&self, shared: &[u8], pages: &[ColumnData]) -> Result<Vec<ColumnData>> {
        let first = decompress(&mut DCtx::create(), shared, &[])?;
        let mut context = DCtx::create();
        let mut out = Vec::with_capacity(pages.len());
        for page in pages {
            let frame = page.as_bytes(self.id())?;
            out.push(ColumnData::Bytes(match frame {
                [] => first.clone(),
                _ => decompress(&mut context, frame, &first)?,
            }));
        }
        Ok(out)
    }
}
