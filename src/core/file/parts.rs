//! The encoded leaves of a column in one stripe, and how they are put into the file.
//!
//! ```text
//! [what the pages of leaf 0 share] [... of leaf 1] ...  [page 0 of leaf 0] [... of leaf 1] ...  [page 1 of leaf 0] ...
//! ```
//!
//! So a page is in one piece. Leaves that are not cut, such as the values of a
//! dictionary, are with the shared parts.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use super::footer::{LeafLocation, LeafParts};
use crate::core::error::Result;
use crate::core::pages::EncodedLeaf;

/// Where the leaves of a file are, by the hash of their bytes.
///
/// Equal leaves are stored once and share their place. This is common: columns that
/// are measured together are null in the same rows, so their null flags are equal.
#[derive(Default)]
pub(super) struct StoredLeaves(HashMap<blake3::Hash, Arc<LeafParts>>);

impl StoredLeaves {
    /// How many bytes writing `leaves` would add to the file.
    pub(super) fn added_bytes<'a>(&self, leaves: impl Iterator<Item = &'a EncodedLeaf>) -> u64 {
        let mut new = HashSet::new();
        leaves
            .filter(|leaf| !self.0.contains_key(&leaf.hash) && new.insert(leaf.hash))
            .map(|leaf| leaf.len() as u64)
            .sum()
    }

    /// Write the leaves of a column that the file does not have yet. Returns where all of
    /// them are.
    pub(super) fn write<W: Write>(
        &mut self,
        dst: &mut Body<W>,
        leaves: &[EncodedLeaf],
    ) -> Result<Vec<Arc<LeafParts>>> {
        let mut seen = HashSet::new();
        let is_new =
            |leaf: &&EncodedLeaf| !self.0.contains_key(&leaf.hash) && seen.insert(leaf.hash);
        let mut new: Vec<_> = leaves
            .iter()
            .filter(is_new)
            .map(|leaf| (leaf, LeafParts::default()))
            .collect();

        for (leaf, parts) in &mut new {
            parts.shared = dst.add(&leaf.shared)?;
            if let [page] = &leaf.pages[..] {
                parts.pages.push(dst.add(page)?);
            }
        }
        let pages = leaves.iter().map(|leaf| leaf.pages.len()).max();
        for page in 0..pages.unwrap_or(0) {
            for (leaf, parts) in &mut new {
                if leaf.pages.len() > 1 {
                    parts.pages.push(dst.add(&leaf.pages[page])?);
                }
            }
        }

        for (leaf, parts) in new {
            self.0.insert(leaf.hash, Arc::new(parts));
        }
        let place = |leaf: &EncodedLeaf| self.0.get(&leaf.hash).cloned();
        Ok(leaves.iter().filter_map(place).collect())
    }
}

/// The rest of a file after its schema. It only grows, and knows how long it is.
#[derive(Debug)]
pub(super) struct Body<W> {
    dst: W,
    length: u64,
}

impl<W: Write> Body<W> {
    /// `dst` has everything that comes before the body.
    pub(super) fn new(dst: W) -> Self {
        Self { dst, length: 0 }
    }

    /// Write bytes, and return where they are.
    pub(super) fn add(&mut self, bytes: &[u8]) -> Result<LeafLocation> {
        self.dst.write_all(bytes)?;
        let location = LeafLocation {
            offset: self.length,
            length: bytes.len() as u64,
            crc32c: crc32c::crc32c(bytes),
        };
        self.length += location.length;
        Ok(location)
    }

    /// The file, for what comes after the body.
    pub(super) fn end(self) -> W {
        self.dst
    }
}

/// Read parts of a file, in any order. Parts that follow each other are read at once.
/// The checksums are not compared.
pub(super) fn read_parts<R: Read + Seek>(
    inner: &mut R,
    body_start: u64,
    parts: &[LeafLocation],
) -> Result<Vec<Vec<u8>>> {
    let mut order: Vec<usize> = (0..parts.len())
        .filter(|&part| parts[part].length > 0)
        .collect();
    order.sort_by_key(|&part| parts[part].offset);
    let mut out = vec![Vec::new(); parts.len()];
    let mut buffer = Vec::new();
    let mut rest = &order[..];
    while let Some(&first) = rest.first() {
        let start = parts[first].offset;
        let mut end = start;
        let mut count = 0;
        while let Some(&next) = rest.get(count)
            && parts[next].offset <= end
        {
            end = end.max(parts[next].offset + parts[next].length);
            count += 1;
        }
        let (run, others) = rest.split_at(count);
        rest = others;
        inner.seek(SeekFrom::Start(body_start + start))?;
        if let [part] = run {
            out[*part].resize((end - start) as usize, 0);
            inner.read_exact(&mut out[*part])?;
            continue;
        }
        buffer.clear();
        buffer.resize((end - start) as usize, 0);
        inner.read_exact(&mut buffer)?;
        for &part in run {
            let from = (parts[part].offset - start) as usize;
            out[part] = buffer[from..from + parts[part].length as usize].to_vec();
        }
    }
    Ok(out)
}
