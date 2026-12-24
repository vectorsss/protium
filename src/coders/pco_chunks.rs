//! The one place that calls the pco library.
//!
//! Protium stores pco's "wrapped" form with its own framing, so that the bytes in a
//! file do not depend on what the library puts around them:
//!
//! ```text
//! chunk*: [number of values: varint] [pco chunk metadata] [pco page with all values]
//! ```
//!
//! No values are no bytes. The version of pco's format is not stored, because it is
//! part of what the coder IDs mean: see [`FORMAT`].

use pco::ChunkConfig;
use pco::PagingSpec;
use pco::data_types::Number;
use pco::errors::PcoError;
use pco::wrapped::{FileCompressor, FileDecompressor};

use crate::core::error::{ProtiumError, Result};
use crate::core::varint::{read_varint, write_varint};

/// The version of pco's format in Protium files, major and minor. A library that writes
/// another one needs new coder IDs, or old readers could not read new files.
const FORMAT: [u8; 2] = [4, 1];

/// Values per chunk. Each chunk has its own statistics.
const CHUNK: usize = 1 << 18;

/// The most values that pco allows in a chunk.
const MAX_CHUNK: u64 = 1 << 24;

/// pco's settings for a compression level of 0 to 12, or for its default one.
pub(super) fn config(level: Option<usize>) -> ChunkConfig {
    // pco asks for consent to compress 8-bit types, because that is often a mistake.
    // Here it is not: they are flags and exponents, or the optimizer measured it.
    let config = ChunkConfig::default().with_enable_8_bit(true);
    match level {
        Some(level) => config.with_compression_level(level),
        None => config,
    }
}

/// `coder` is the ID to name in errors.
pub(super) fn compress<T: Number>(
    coder: &str,
    values: &[T],
    config: &ChunkConfig,
) -> Result<Vec<u8>> {
    let failed = |e: PcoError| ProtiumError::CoderFailed {
        coder: coder.into(),
        reason: e.to_string(),
    };
    let file = FileCompressor::default();
    let mut out = Vec::new();
    for values in values.chunks(CHUNK) {
        let one_page = PagingSpec::Exact(vec![values.len()]);
        let config = config.clone().with_paging_spec(one_page);
        let mut chunk = file.chunk_compressor(values, &config).map_err(failed)?;
        write_varint(&mut out, values.len() as u64);
        out = chunk.write_meta(out).map_err(failed)?;
        out = chunk.write_page(0, out).map_err(failed)?;
    }
    Ok(out)
}

/// The inverse of [`compress`].
pub(super) fn decompress<T: Number>(coder: &str, mut src: &[u8]) -> Result<Vec<T>> {
    let corrupted = |reason: String| ProtiumError::Corrupted {
        coder: coder.into(),
        reason,
    };
    let damaged = |e: PcoError| corrupted(e.to_string());
    let (file, _) = FileDecompressor::new(&FORMAT[..]).map_err(damaged)?;
    let mut out = Vec::new();
    while !src.is_empty() {
        let count = read_varint(&mut src)
            .filter(|n| (1..=MAX_CHUNK).contains(n))
            .ok_or_else(|| corrupted("invalid number of values".into()))?
            as usize;
        let (mut chunk, rest) = file.chunk_decompressor::<T, _>(src).map_err(damaged)?;
        let mut page = chunk.page_decompressor(rest, count).map_err(damaged)?;
        let start = out.len();
        out.resize(start + count, T::default());
        if !page.read(&mut out[start..]).map_err(damaged)?.finished {
            return Err(corrupted("too few values".into()));
        }
        src = page.into_src();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If this fails after an update of pco, the update changes the files that Protium
    /// writes. See [`FORMAT`].
    #[test]
    fn the_library_writes_the_expected_format() {
        let header = FileCompressor::default().write_header(Vec::new()).unwrap();
        assert_eq!(header, FORMAT);
    }

    #[test]
    fn chunks_come_back() {
        for count in [
            0,
            1,
            255,
            256,
            257,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            2 * CHUNK + 3,
        ] {
            let values: Vec<i64> = (0..count as i64).map(|i| i * i % 1000).collect();
            let bytes = compress("test", &values, &config(None)).unwrap();
            assert_eq!(bytes.is_empty(), count == 0);
            assert_eq!(decompress::<i64>("test", &bytes).unwrap(), values);
        }
    }

    #[test]
    fn damaged_chunks_are_errors() {
        let values: Vec<u32> = (0..1000).map(|i| i * 7 % 113).collect();
        let bytes = compress("test", &values, &config(None)).unwrap();
        for len in 1..bytes.len() {
            assert!(decompress::<u32>("test", &bytes[..len]).is_err(), "{len}");
        }
        assert!(decompress::<u32>("test", &[0]).is_err());
        assert!(decompress::<u32>("test", &[0xff; 20]).is_err());
    }
}
