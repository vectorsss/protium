//! Several streams in one block: how the coders that split their input into several
//! columns of integers put these next to each other.
//!
//! A section is `[length: varint] [bytes]`. The last stream of a block needs no length.

use super::error::{ProtiumError, Result};
use super::varint::{read_varint, write_varint};

pub(crate) fn push_section(out: &mut Vec<u8>, bytes: &[u8]) {
    write_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// `coder` is the ID to name in errors.
pub(crate) fn take_section<'a>(coder: &str, src: &mut &'a [u8]) -> Result<&'a [u8]> {
    let section = read_varint(src)
        .and_then(|len| usize::try_from(len).ok())
        .and_then(|len| src.split_at_checked(len))
        .ok_or_else(|| ProtiumError::Corrupted {
            coder: coder.into(),
            reason: "truncated".into(),
        })?;
    *src = section.1;
    Ok(section.0)
}

/// Take a number of values or bytes, stored as a varint.
pub(crate) fn take_count(coder: &str, src: &mut &[u8]) -> Result<usize> {
    read_varint(src)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| ProtiumError::Corrupted {
            coder: coder.into(),
            reason: "invalid number of values".into(),
        })
}

/// What the pages of a column share, and the pages.
pub(crate) type Paged = (Vec<u8>, Vec<Vec<u8>>);

/// Append a stream to every page and to what they share.
pub(crate) fn push_paged(out: &mut Paged, (shared, pages): &Paged) {
    push_section(&mut out.0, shared);
    for (out, page) in out.1.iter_mut().zip(pages) {
        push_section(out, page);
    }
}

/// Like [`push_paged`], for the last stream.
pub(crate) fn push_last_paged(out: &mut Paged, (shared, pages): &Paged) {
    out.0.extend_from_slice(shared);
    for (out, page) in out.1.iter_mut().zip(pages) {
        out.extend_from_slice(page);
    }
}

/// The inverse of [`push_paged`].
pub(crate) fn take_paged<'a>(
    coder: &str,
    shared: &mut &'a [u8],
    pages: &mut [&'a [u8]],
) -> Result<(&'a [u8], Vec<&'a [u8]>)> {
    let stream = take_section(coder, shared)?;
    let pages = pages.iter_mut().map(|page| take_section(coder, page));
    Ok((stream, pages.collect::<Result<_>>()?))
}
