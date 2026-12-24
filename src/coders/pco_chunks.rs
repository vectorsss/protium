//! The one place that calls the pco library.
//!
//! Protium stores pco's "wrapped" form with its own framing, so that the bytes in a
//! file do not depend on what the library puts around them:
//!
//! ```text
//! chunk*: [number of values: varint] [pco chunk metadata] [pco page with all values]
//! ```
//!
//! No values are no bytes. Pages of a column share the metadata of their chunks:
//!
//! ```text
//! shared: [pco chunk metadata]*
//! page:   ([chunk: varint] [number of values - 1: varint] [pco page])*
//! ```
//!
//! The number of the chunk is left out if there is only one. A page has several parts
//! only if it has more values than fit in a chunk.
//!
//! The version of pco's format is not stored, because it is part of what the coder IDs
//! mean: see [`FORMAT`].

use pco::ChunkConfig;
use pco::PagingSpec;
use pco::data_types::Number;
use pco::errors::PcoError;
use pco::wrapped::{ChunkDecompressor, FileCompressor, FileDecompressor};

use crate::core::error::{ProtiumError, Result};
use crate::core::sections::Paged;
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
    let failed = |e| failed(coder, e);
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

fn failed(coder: &str, e: PcoError) -> ProtiumError {
    ProtiumError::CoderFailed {
        coder: coder.into(),
        reason: e.to_string(),
    }
}

fn corrupted(coder: &str, reason: impl ToString) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: coder.into(),
        reason: reason.to_string(),
    }
}

/// The inverse of [`compress`].
pub(super) fn decompress<T: Number>(coder: &str, mut src: &[u8]) -> Result<Vec<T>> {
    let damaged = |e: PcoError| corrupted(coder, e);
    let (file, _) = FileDecompressor::new(&FORMAT[..]).map_err(damaged)?;
    let mut out = Vec::new();
    while !src.is_empty() {
        let count = read_varint(&mut src).unwrap_or(0);
        let (mut chunk, rest) = file.chunk_decompressor(src).map_err(damaged)?;
        src = rest;
        read_page(coder, &mut chunk, count, &mut src, &mut out)?;
    }
    Ok(out)
}

/// Append the `count` values of a page to `out`.
fn read_page<T: Number>(
    coder: &str,
    chunk: &mut ChunkDecompressor<T>,
    count: u64,
    src: &mut &[u8],
    out: &mut Vec<T>,
) -> Result<()> {
    if !(1..=MAX_CHUNK).contains(&count) {
        return Err(corrupted(coder, "invalid number of values"));
    }
    let damaged = |e: PcoError| corrupted(coder, e);
    let mut page = chunk
        .page_decompressor(*src, count as usize)
        .map_err(damaged)?;
    let start = out.len();
    out.resize(start + count as usize, T::default());
    if !page.read(&mut out[start..]).map_err(damaged)?.finished {
        return Err(corrupted(coder, "too few values"));
    }
    *src = page.into_src();
    Ok(())
}

/// Compress pages that can be read on their own.
pub(super) fn compress_pages<T: Number>(
    coder: &str,
    pages: &[&[T]],
    config: &ChunkConfig,
) -> Result<Paged> {
    // The parts of the pages in every chunk: the page and the number of values.
    let mut chunks: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut room = 0;
    for (i, page) in pages.iter().enumerate() {
        for part in page.chunks(CHUNK) {
            if part.len() > room {
                chunks.push(Vec::new());
                room = CHUNK;
            }
            room -= part.len();
            if let Some(chunk) = chunks.last_mut() {
                chunk.push((i, part.len()));
            }
        }
    }

    let failed = |e| failed(coder, e);
    let file = FileCompressor::default();
    let values = pages.concat();
    let mut values = &values[..];
    let mut shared = Vec::new();
    let mut out = vec![Vec::new(); pages.len()];
    for (number, parts) in chunks.iter().enumerate() {
        let lengths: Vec<usize> = parts.iter().map(|&(_, count)| count).collect();
        let (chunk, rest) = values.split_at(lengths.iter().sum());
        values = rest;
        let config = config.clone().with_paging_spec(PagingSpec::Exact(lengths));
        let mut chunk = file.chunk_compressor(chunk, &config).map_err(failed)?;
        shared = chunk.write_meta(shared).map_err(failed)?;
        for (i, &(page, count)) in parts.iter().enumerate() {
            let mut bytes = std::mem::take(&mut out[page]);
            if chunks.len() > 1 {
                write_varint(&mut bytes, number as u64);
            }
            write_varint(&mut bytes, count as u64 - 1);
            out[page] = chunk.write_page(i, bytes).map_err(failed)?;
        }
    }
    Ok((shared, out))
}

/// The inverse of [`compress_pages`], for some of the pages.
pub(super) fn decompress_pages<T: Number>(
    coder: &str,
    mut shared: &[u8],
    pages: &[&[u8]],
) -> Result<Vec<Vec<T>>> {
    let damaged = |e: PcoError| corrupted(coder, e);
    let (file, _) = FileDecompressor::new(&FORMAT[..]).map_err(damaged)?;
    let mut chunks = Vec::new();
    while !shared.is_empty() {
        let (chunk, rest) = file.chunk_decompressor(shared).map_err(damaged)?;
        chunks.push(chunk);
        shared = rest;
    }
    let several = chunks.len() > 1;
    let decompress = |mut src: &[u8]| {
        let mut out = Vec::new();
        while !src.is_empty() {
            let number = if several {
                read_varint(&mut src)
            } else {
                Some(0)
            };
            let chunk = number
                .and_then(|number| chunks.get_mut(usize::try_from(number).ok()?))
                .ok_or_else(|| corrupted(coder, "a page of an unknown chunk"))?;
            let count = read_varint(&mut src).map_or(0, |n| n.saturating_add(1));
            read_page(coder, chunk, count, &mut src, &mut out)?;
        }
        Ok(out)
    };
    pages.iter().copied().map(decompress).collect()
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
    #[test]
    fn pages_come_back() {
        for lengths in [
            vec![],
            vec![0, 0],
            vec![0, 1, 0, 300],
            vec![100; 20],
            vec![CHUNK / 2, CHUNK / 2, 1],
            vec![CHUNK, 7, 0, CHUNK - 7, 9],
            vec![5, 2 * CHUNK + 3, 5],
        ] {
            let mut next = 0;
            let pages: Vec<Vec<i64>> = lengths
                .iter()
                .map(|&count| {
                    next += count as i64;
                    (next - count as i64..next).map(|i| i * i % 1000).collect()
                })
                .collect();
            let slices: Vec<&[i64]> = pages.iter().map(Vec::as_slice).collect();
            let (shared, bytes) = compress_pages("test", &slices, &config(None)).unwrap();
            assert_eq!(shared.is_empty(), next == 0);
            let bytes: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
            let back = decompress_pages::<i64>("test", &shared, &bytes).unwrap();
            assert_eq!(back, pages);
            for (page, values) in bytes.iter().zip(&pages) {
                let back = decompress_pages::<i64>("test", &shared, &[page]).unwrap();
                assert_eq!(&back[0], values);
            }
        }
    }

    #[test]
    fn damaged_pages_are_errors() {
        let values: Vec<u32> = (0..1000).map(|i| i * 7 % 113).collect();
        let (shared, pages) =
            compress_pages("test", &[&values[..500], &values[500..]], &config(None)).unwrap();
        let page = &pages[1][..];
        let decompress = |shared, page| decompress_pages::<u32>("test", shared, &[page]);
        for len in 0..shared.len() {
            assert!(decompress(&shared[..len], page).is_err(), "{len}");
        }
        for len in 1..page.len() {
            assert!(decompress(&shared, &page[..len]).is_err(), "{len}");
        }
    }
}
