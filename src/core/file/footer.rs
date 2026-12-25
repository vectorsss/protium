//! The footer and the metadata blocks before it: where the data of every column is, and
//! what is known about it.
//!
//! A file ends like this:
//!
//! ```text
//! [metadata block]*  [footer]  [footer length: u64] [CRC32C of the footer: u32] [header]
//! ```
//!
//! A metadata block holds one [kind](BlockKind) of information about some columns that
//! follow each other, for all stripes. Opening a file reads the footer, which says where
//! the blocks are, and reading a column needs only the blocks with that column. Integers
//! are varints unless a type is given, and fixed-size integers are little-endian.
//!
//! ```text
//! footer:
//!   CRC32C of the compressed schema: u32      0 if the schema is not in the file
//!   length and name of what wrote the file
//!   rows per page
//!   number of stripes
//!   row count                                 for every stripe
//!   number of blocks
//!   kind: u8, columns, length, uncompressed length, CRC32C: u32      for every block
//! ```
//!
//! The blocks are next to each other in this order, and the last one ends where the
//! footer starts. Those of one kind together cover all columns, each going on where the
//! one before stopped. A block is compressed with zstd, or stored as it is if its two
//! lengths are equal. Readers ignore kinds that they do not know below [`NEEDED`], and
//! refuse files with others.

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, OnceLock};

use super::parts::Body;
use super::values::{
    ValueType, read_array, read_bytes, read_sorted, read_value, write_bytes, write_sorted,
    write_value,
};
use super::{HEADER_LEN, METADATA_ZSTD_LEVEL, check_crc32c};
use crate::coders::zstd_coder::decompress_frame;
use crate::core::error::{ProtiumError, Result};
use crate::core::footer_stats::{ContainmentFilter, PhysicalColumnStats};
use crate::core::registry::CoderSpec;
use crate::core::schema::Schema;
use crate::core::varint::{read_varint, write_varint};

/// What the files of this version say about their writer. If a version ever writes
/// something wrong, readers can tell its files by this.
pub(super) const WRITER: &str = concat!("protium ", env!("CARGO_PKG_VERSION"));

/// Blocks end at the first column after this many bytes, before compression. Small
/// enough that reading one column of many does not take long.
const BLOCK_SIZE: usize = 32 * 1024;

/// The first kind of metadata block that is needed to read the data. The kinds below only
/// say something about it, and a reader may ignore them.
const NEEDED: u8 = 128;

/// What a metadata block holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum BlockKind {
    /// Bounds and null counts: [`write_statistics`].
    Statistics = 1,
    /// The distinct values of leaves that have few: [`write_value_sets`].
    ValueSets = 2,
    /// Where the Bloom filters are: [`write_bloom_locations`].
    BloomFilters = 3,
    /// Where the leaves are: [`write_locations`].
    Locations = NEEDED,
    /// The column groups of all stripes: [`write_groups`]. One block, which belongs to no
    /// column.
    Groups = NEEDED + 1,
}

// ---------------------------------------------------------------------------
// What a writer collects
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(super) struct StripeIndex {
    pub(super) row_count: u64,
    /// One entry per column.
    pub(super) columns: Vec<ColumnEntry>,
    pub(super) groups: Vec<GroupLocation>,
}

/// Everything about one column in one stripe.
#[derive(Debug, Clone, Default)]
pub(super) struct ColumnEntry {
    /// See [`ColumnLocation::pages`].
    pub(super) pages: usize,
    pub(super) leaves: Vec<LeafEntry>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LeafEntry {
    pub(super) parts: Arc<LeafParts>,
    pub(super) stats: PhysicalColumnStats,
    pub(super) filter: Option<ContainmentFilter>,
}

/// Where a column of one stripe is.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ColumnLocation {
    /// The number of pages: as many as the rows need, or 1 if all of them are in one page.
    /// 0 if the rows are all equal, and the only page has just the first one.
    pub(super) pages: usize,
    pub(super) leaves: Vec<LeafParts>,
}

/// Where a leaf is.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct LeafParts {
    /// What is needed to decode any of the pages. Often empty.
    pub(super) shared: LeafLocation,
    /// The only entry of leaves that are not cut into pages.
    pub(super) pages: Vec<LeafLocation>,
}

impl LeafParts {
    pub(super) fn iter(&self) -> impl Iterator<Item = &LeafLocation> {
        std::iter::once(&self.shared).chain(&self.pages)
    }

    pub(super) fn length(&self) -> u64 {
        self.iter().map(|part| part.length).sum()
    }
}

/// Where some bytes are. Offsets start at the body.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct LeafLocation {
    pub(super) offset: u64,
    pub(super) length: u64,
    pub(super) crc32c: u32,
}

/// A Bloom filter in the section between the column data and the metadata blocks. The
/// stored bytes are the bit array; its length gives the number of bits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct BloomLocation {
    pub(super) bits: LeafLocation,
    /// Number of hash functions.
    pub(super) k: u8,
}

/// Columns of a stripe that are stored as a table of their distinct rows. Their leaves
/// hold the table, but statistics and filters describe the whole column.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct GroupLocation {
    /// Positions in the schema.
    pub(super) columns: Vec<usize>,
    /// Rows in the table.
    pub(super) distinct: u64,
    /// The row of the table for every row of the stripe, as `U32`. In one page, or in as
    /// many as the rows of the stripe need.
    pub(super) row_numbers: LeafParts,
    pub(super) encoding: Vec<CoderSpec>,
}

impl LeafLocation {
    /// Read the bytes and compare them with the checksum. `what` is named in errors.
    pub(super) fn read<R: Read + Seek>(
        &self,
        inner: &mut R,
        body_start: u64,
        what: &str,
    ) -> Result<Vec<u8>> {
        inner.seek(SeekFrom::Start(body_start + self.offset))?;
        let mut bytes = vec![0u8; self.length as usize];
        inner.read_exact(&mut bytes)?;
        self.check(&bytes, what)?;
        Ok(bytes)
    }

    /// Compare the checksum with that of `bytes`.
    pub(super) fn check(&self, bytes: &[u8], what: &str) -> Result<()> {
        check_crc32c(bytes, self.crc32c).map_err(|actual| ProtiumError::Corrupted {
            coder: what.into(),
            reason: format!(
                "CRC32C mismatch: stored {:#x}, computed {actual:#x}",
                self.crc32c
            ),
        })
    }
}

impl BloomLocation {
    pub(super) fn read<R: Read + Seek>(
        &self,
        inner: &mut R,
        body_start: u64,
    ) -> Result<ContainmentFilter> {
        let bits = self.bits.read(inner, body_start, "<bloom filter>")?;
        let m = u32::try_from(self.bits.length.saturating_mul(8))
            .ok()
            .filter(|&m| m > 0)
            .ok_or_else(|| ProtiumError::Corrupted {
                coder: "<bloom filter>".into(),
                reason: format!("invalid length {}", self.bits.length),
            })?;
        Ok(ContainmentFilter::Bloom { bits, m, k: self.k })
    }
}

// ---------------------------------------------------------------------------
// The content of the blocks
// ---------------------------------------------------------------------------

/// A location is stored as its length and, unless that is 0, the distance from the end of
/// the one before, zigzag-encoded. Most distances are 0. Negative ones lead to bytes that
/// are shared with something before, and the next distance is not counted from there but
/// from the same place. The checksums come after all locations, without those of length 0.
#[derive(Default)]
struct LocationList {
    end: u64,
    checksums: Vec<u8>,
}

impl LocationList {
    fn write(&mut self, out: &mut Vec<u8>, location: &LeafLocation) {
        write_varint(out, location.length);
        if location.length == 0 {
            return;
        }
        let distance = location.offset.wrapping_sub(self.end) as i64;
        write_varint(out, ((distance << 1) ^ (distance >> 63)) as u64);
        if distance >= 0 {
            self.end = location.offset + location.length;
        }
        self.checksums.extend(location.crc32c.to_le_bytes());
    }

    /// The checksum is not known yet.
    fn read(&mut self, src: &mut &[u8]) -> Option<LeafLocation> {
        let length = read_varint(src)?;
        if length == 0 {
            return Some(LeafLocation::default());
        }
        let bits = read_varint(src)?;
        let distance = (bits >> 1) as i64 ^ -((bits & 1) as i64);
        let offset = self.end.wrapping_add(distance as u64);
        let end = offset.checked_add(length)?;
        if distance >= 0 {
            self.end = end;
        }
        Some(LeafLocation {
            offset,
            length,
            crc32c: 0,
        })
    }

    /// The leaves of a column that has `pages` pages: first what is needed for all pages
    /// or is not cut, and then page after page.
    fn write_leaves<'a>(
        &mut self,
        out: &mut Vec<u8>,
        pages: usize,
        leaves: impl Iterator<Item = &'a LeafParts> + Clone,
    ) {
        for leaf in leaves.clone() {
            match &leaf.pages[..] {
                [page] => self.write(out, page),
                _ => self.write(out, &leaf.shared),
            }
        }
        for page in 0..pages {
            for leaf in leaves.clone().filter(|leaf| leaf.pages.len() > 1) {
                self.write(out, &leaf.pages[page]);
            }
        }
    }

    /// `paged` tells which leaves are cut into pages.
    fn read_leaves(
        &mut self,
        src: &mut &[u8],
        pages: usize,
        paged: &[bool],
    ) -> Option<Vec<LeafParts>> {
        let cut = |leaf: usize| pages > 1 && paged[leaf];
        let mut leaves = vec![LeafParts::default(); paged.len()];
        for (i, leaf) in leaves.iter_mut().enumerate() {
            let location = self.read(src)?;
            if cut(i) {
                leaf.shared = location;
            } else {
                leaf.pages.push(location);
            }
        }
        if (0..paged.len()).any(cut) {
            for _ in 0..pages {
                for (i, leaf) in leaves.iter_mut().enumerate() {
                    if cut(i) {
                        leaf.pages.push(self.read(src)?);
                    }
                }
            }
        }
        Some(leaves)
    }
}

/// Fill in the checksums, in the order of the locations.
fn read_checksums<'a>(
    src: &mut &[u8],
    locations: impl Iterator<Item = &'a mut LeafLocation>,
) -> Option<()> {
    for location in locations.filter(|location| location.length > 0) {
        location.crc32c = read_checksum(src)?;
    }
    Some(())
}

/// The locations in the order of [`LocationList::write_leaves`].
fn in_order(leaves: &mut [LeafParts]) -> Vec<&mut LeafLocation> {
    let mut first = Vec::with_capacity(leaves.len());
    let pages = leaves.iter().map(|leaf| leaf.pages.len()).max();
    let mut by_page: Vec<Vec<&mut LeafLocation>> = Vec::new();
    by_page.resize_with(pages.unwrap_or(0), Vec::new);
    for leaf in leaves {
        if leaf.pages.len() > 1 {
            first.push(&mut leaf.shared);
            for (page, location) in by_page.iter_mut().zip(&mut leaf.pages) {
                page.push(location);
            }
        } else {
            first.extend(&mut leaf.pages);
        }
    }
    first.extend(by_page.into_iter().flatten());
    first
}

fn read_checksum(src: &mut &[u8]) -> Option<u32> {
    read_array(src).map(u32::from_le_bytes)
}

/// For every stripe the number of pages of a column and the locations of its leaves, see
/// [`LocationList`].
fn write_locations(out: &mut Vec<u8>, stripes: &[StripeIndex], column: usize) {
    let mut list = LocationList::default();
    for stripe in stripes {
        let ColumnEntry { pages, leaves } = &stripe.columns[column];
        write_varint(out, *pages as u64);
        list.write_leaves(out, *pages, leaves.iter().map(|leaf| &*leaf.parts));
    }
    out.extend(list.checksums);
}

/// `paged` has one entry per leaf.
fn read_locations(src: &mut &[u8], stripes: usize, paged: &[bool]) -> Option<Vec<ColumnLocation>> {
    let mut list = LocationList::default();
    let mut columns = Vec::with_capacity(stripes);
    for _ in 0..stripes {
        let pages = usize::try_from(read_varint(src)?).ok()?;
        let leaves = list.read_leaves(src, pages, paged)?;
        columns.push(ColumnLocation { pages, leaves });
    }
    for column in &mut columns {
        let locations = in_order(&mut column.leaves);
        read_checksums(src, locations.into_iter())?;
    }
    Some(columns)
}

/// What is known about a leaf in a stripe: the first byte of its statistics.
mod known {
    pub(super) const NULL_COUNT: u8 = 1;
    /// The null count is not 0, and follows.
    pub(super) const NULLS: u8 = 1 << 1;
    pub(super) const MIN: u8 = 1 << 2;
    pub(super) const MAX: u8 = 1 << 3;
    /// The maximum is the minimum and is not stored.
    pub(super) const MAX_IS_MIN: u8 = 1 << 4;
    /// Whether there are NaN or infinite values.
    pub(super) const FINITENESS: u8 = 1 << 5;
    pub(super) const NON_FINITE: u8 = 1 << 6;
}

/// For every leaf of a column and every stripe a byte with the flags in [`known`], and
/// then in the same order the null counts and bounds that the flags announce.
fn write_statistics(out: &mut Vec<u8>, stripes: &[StripeIndex], column: usize) {
    let mut values = Vec::new();
    for stats in by_leaf(stripes, column).map(|leaf| &leaf.stats) {
        let mut flags = 0;
        if let Some(nulls) = stats.null_count {
            flags |= known::NULL_COUNT;
            if nulls > 0 {
                flags |= known::NULLS;
                write_varint(&mut values, nulls);
            }
        }
        if let Some(min) = &stats.min {
            flags |= known::MIN;
            write_value(&mut values, min);
        }
        if let Some(max) = &stats.max {
            flags |= known::MAX;
            let same = |min| encoded(min) == encoded(max);
            if stats.min.as_ref().is_some_and(same) {
                flags |= known::MAX_IS_MIN;
            } else {
                write_value(&mut values, max);
            }
        }
        if let Some(non_finite) = stats.has_non_finite {
            flags |= known::FINITENESS;
            if non_finite {
                flags |= known::NON_FINITE;
            }
        }
        out.push(flags);
    }
    out.extend(values);
}

fn encoded(value: &crate::core::MinMaxValue) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_value(&mut bytes, value);
    bytes
}

/// `types` has one entry per leaf.
fn read_statistics(
    src: &mut &[u8],
    stripes: usize,
    types: &[Option<ValueType>],
) -> Option<Vec<PhysicalColumnStats>> {
    let (flags, rest) = src.split_at_checked(stripes.checked_mul(types.len())?)?;
    *src = rest;
    let mut by_leaf = Vec::with_capacity(flags.len());
    for (i, &flags) in flags.iter().enumerate() {
        let ty = types[i / stripes].as_ref();
        let has = |flag| flags & flag != 0;
        let null_count = match (has(known::NULL_COUNT), has(known::NULLS)) {
            (true, true) => Some(read_varint(src)?),
            (true, false) => Some(0),
            _ => None,
        };
        let min = match has(known::MIN) {
            true => Some(read_value(src, ty?)?),
            false => None,
        };
        let max = match (has(known::MAX), has(known::MAX_IS_MIN)) {
            (true, true) => Some(min.clone()?),
            (true, false) => Some(read_value(src, ty?)?),
            _ => None,
        };
        by_leaf.push(PhysicalColumnStats {
            min,
            max,
            null_count,
            has_non_finite: has(known::FINITENESS).then(|| has(known::NON_FINITE)),
        });
    }
    Some(by_stripe(by_leaf, stripes))
}

/// For every leaf of a column and every stripe the distinct values, see
/// [`write_sorted`]. Without a set there are 0 of them.
fn write_value_sets(out: &mut Vec<u8>, stripes: &[StripeIndex], column: usize) {
    for leaf in by_leaf(stripes, column) {
        match &leaf.filter {
            Some(ContainmentFilter::DistinctSet(values)) => write_sorted(out, values),
            _ => write_varint(out, 0),
        }
    }
}

/// See [`ValueType::in_filters`] for their types.
fn read_value_sets(
    src: &mut &[u8],
    stripes: usize,
    types: &[Option<ValueType>],
) -> Option<Vec<Option<ContainmentFilter>>> {
    let mut by_leaf = Vec::with_capacity(stripes * types.len());
    for ty in types {
        let ty = ty.as_ref().map(ValueType::in_filters);
        for _ in 0..stripes {
            let values = match &ty {
                Some(ty) => read_sorted(src, ty)?,
                None if read_varint(src)? == 0 => Vec::new(),
                None => return None,
            };
            by_leaf.push((!values.is_empty()).then_some(ContainmentFilter::DistinctSet(values)));
        }
    }
    Some(by_stripe(by_leaf, stripes))
}

/// For every leaf of a column and every stripe the number of hash functions as a byte,
/// which is 0 without a filter, and then the locations of the filters, see
/// [`LocationList`].
fn write_bloom_locations(out: &mut Vec<u8>, filters: &[Option<BloomLocation>]) {
    out.extend(filters.iter().map(|f| f.map_or(0, |f| f.k)));
    let mut list = LocationList::default();
    for filter in filters.iter().flatten() {
        list.write(out, &filter.bits);
    }
    out.extend(list.checksums);
}

fn read_bloom_locations(
    src: &mut &[u8],
    stripes: usize,
    leaves: usize,
) -> Option<Vec<Option<BloomLocation>>> {
    let (hashes, rest) = src.split_at_checked(stripes.checked_mul(leaves)?)?;
    *src = rest;
    let count = hashes.iter().filter(|&&k| k > 0).count();
    let mut list = LocationList::default();
    let locations: Option<Vec<_>> = (0..count).map(|_| list.read(src)).collect();
    let mut locations = locations?;
    read_checksums(src, locations.iter_mut())?;
    let mut locations = locations.into_iter();
    let filters = hashes.iter().map(|&k| {
        let bits = if k > 0 { locations.next() } else { None };
        bits.map(|bits| BloomLocation { bits, k })
    });
    Some(by_stripe(filters.collect(), stripes))
}

/// For every stripe the number of groups, and for every group the number of its columns,
/// their positions in the schema, the number of distinct rows, the number of pages of the
/// row numbers, where these are, see [`LocationList`], and their encoding as JSON with its
/// length.
fn write_groups(out: &mut Vec<u8>, stripes: &[StripeIndex]) -> Result<()> {
    for stripe in stripes {
        write_varint(out, stripe.groups.len() as u64);
        for group in &stripe.groups {
            write_varint(out, group.columns.len() as u64);
            for &column in &group.columns {
                write_varint(out, column as u64);
            }
            write_varint(out, group.distinct);
            let pages = group.row_numbers.pages.len();
            write_varint(out, pages as u64);
            let mut list = LocationList::default();
            list.write_leaves(out, pages, std::iter::once(&group.row_numbers));
            out.extend(list.checksums);
            write_bytes(out, &serde_json::to_vec(&group.encoding)?);
        }
    }
    Ok(())
}

fn read_groups(src: &mut &[u8], stripes: usize) -> Option<Vec<Vec<GroupLocation>>> {
    let list = |src: &mut &[u8]| {
        let count = usize::try_from(read_varint(src)?).ok()?;
        // Every entry needs at least one byte.
        (count <= src.len()).then_some(count)
    };
    let mut all = Vec::with_capacity(stripes);
    for _ in 0..stripes {
        let mut groups = Vec::new();
        for _ in 0..list(src)? {
            let columns = (0..list(src)?)
                .map(|_| usize::try_from(read_varint(src)?).ok())
                .collect::<Option<_>>()?;
            let distinct = read_varint(src)?;
            let pages = usize::try_from(read_varint(src)?).ok()?;
            let mut row_numbers = LocationList::default().read_leaves(src, pages, &[true])?;
            read_checksums(src, in_order(&mut row_numbers).into_iter())?;
            groups.push(GroupLocation {
                columns,
                distinct,
                row_numbers: row_numbers.pop()?,
                encoding: serde_json::from_slice(read_bytes(src)?).ok()?,
            });
        }
        all.push(groups);
    }
    Some(all)
}

/// The leaves of a column in the order leaf, stripe. What the stripes know about a leaf is
/// similar, so this compresses better than the order stripe, leaf.
fn by_leaf(stripes: &[StripeIndex], column: usize) -> impl Iterator<Item = &LeafEntry> {
    let leaves = stripes
        .first()
        .map_or(0, |s| s.columns[column].leaves.len());
    let of_leaf = move |leaf: usize| {
        let entries = stripes.iter().map(move |s| &s.columns[column].leaves);
        entries.map(move |leaves| &leaves[leaf])
    };
    (0..leaves).flat_map(of_leaf)
}

/// Change the order leaf, stripe to stripe, leaf.
fn by_stripe<T>(by_leaf: Vec<T>, stripes: usize) -> Vec<T> {
    let leaves = by_leaf.len() / stripes.max(1);
    let mut entries: Vec<(usize, T)> = by_leaf
        .into_iter()
        .enumerate()
        .map(|(i, entry)| (i % stripes * leaves + i / stripes, entry))
        .collect();
    entries.sort_unstable_by_key(|&(place, _)| place);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Write the schema into the header of a self-contained file, and return the
/// CRC32C that goes into the footer.
pub(super) fn write_schema<W: Write>(dst: &mut W, schema: &Schema) -> Result<u32> {
    let compressed = compress(&schema.to_json()?)?;
    let schema_len: u32 = compressed
        .len()
        .try_into()
        .map_err(|_| ProtiumError::Format("compressed schema exceeds u32 length".into()))?;
    dst.write_all(&schema_len.to_le_bytes())?;
    dst.write_all(&compressed)?;
    Ok(crc32c::crc32c(&compressed))
}

fn compress(bytes: &[u8]) -> Result<Vec<u8>> {
    zstd::bulk::compress(bytes, METADATA_ZSTD_LEVEL)
        .map_err(|e| ProtiumError::Format(format!("zstd compress metadata: {e}")))
}

/// Writes metadata blocks and collects their entries in the footer.
struct BlockWriter<'a, W> {
    dst: &'a mut W,
    entries: Vec<u8>,
    count: u64,
}

impl<W: Write> BlockWriter<'_, W> {
    fn write(&mut self, kind: BlockKind, columns: usize, raw: &[u8]) -> Result<()> {
        let compressed = compress(raw)?;
        let stored = if compressed.len() < raw.len() {
            &compressed
        } else {
            raw
        };
        self.dst.write_all(stored)?;
        self.entries.push(kind as u8);
        write_varint(&mut self.entries, columns as u64);
        write_varint(&mut self.entries, stored.len() as u64);
        write_varint(&mut self.entries, raw.len() as u64);
        self.entries.extend(crc32c::crc32c(stored).to_le_bytes());
        self.count += 1;
        Ok(())
    }

    /// Write blocks with what `column` appends for every column.
    fn write_columns(
        &mut self,
        kind: BlockKind,
        columns: usize,
        column: impl Fn(&mut Vec<u8>, usize),
    ) -> Result<()> {
        let block_size = BLOCK_SIZE;
        #[cfg(test)]
        let block_size = super::future::block_size().unwrap_or(block_size);
        let mut raw = Vec::new();
        let mut first = 0;
        for next in 1..=columns {
            column(&mut raw, next - 1);
            if raw.len() >= block_size || next == columns {
                self.write(kind, next - first, &raw)?;
                raw.clear();
                first = next;
            }
        }
        Ok(())
    }
}

/// Write everything that follows the column data: the Bloom filters held in `stripes`,
/// the metadata blocks, the footer, and the trailer that repeats `header`.
///
/// The Bloom filters of one column are adjacent across stripes, because a query
/// needs all of them for the few columns it compares.
pub(super) fn write_tail<W: Write>(
    mut body: Body<W>,
    stripes: &[StripeIndex],
    writer: &str,
    page_rows: usize,
    schema_crc32c: Option<u32>,
    header: &[u8; HEADER_LEN],
) -> Result<W> {
    let columns = stripes.first().map_or(0, |s| s.columns.len());
    let mut blooms = Vec::with_capacity(columns);
    for column in 0..columns {
        let mut locations = Vec::new();
        for leaf in by_leaf(stripes, column) {
            let Some(ContainmentFilter::Bloom { bits, k, .. }) = &leaf.filter else {
                locations.push(None);
                continue;
            };
            locations.push(Some(BloomLocation {
                bits: body.add(bits)?,
                k: *k,
            }));
        }
        blooms.push(locations);
    }

    let mut dst = body.end();
    let mut blocks = BlockWriter {
        dst: &mut dst,
        entries: Vec::new(),
        count: 0,
    };
    let leaves = || {
        stripes
            .iter()
            .flat_map(|s| s.columns.iter().flat_map(|c| &c.leaves))
    };
    blocks.write_columns(BlockKind::Locations, columns, |out, column| {
        write_locations(out, stripes, column);
    })?;
    let known = |s: &PhysicalColumnStats| s.null_count.is_some() || s.min.is_some();
    if leaves().any(|leaf| known(&leaf.stats)) {
        blocks.write_columns(BlockKind::Statistics, columns, |out, column| {
            write_statistics(out, stripes, column);
        })?;
    }
    if leaves().any(|leaf| matches!(leaf.filter, Some(ContainmentFilter::DistinctSet(_)))) {
        blocks.write_columns(BlockKind::ValueSets, columns, |out, column| {
            write_value_sets(out, stripes, column);
        })?;
    }
    if blooms.iter().flatten().any(Option::is_some) {
        blocks.write_columns(BlockKind::BloomFilters, columns, |out, column| {
            write_bloom_locations(out, &blooms[column]);
        })?;
    }
    if stripes.iter().any(|stripe| !stripe.groups.is_empty()) {
        let mut raw = Vec::new();
        write_groups(&mut raw, stripes)?;
        blocks.write(BlockKind::Groups, 0, &raw)?;
    }

    let BlockWriter { entries, count, .. } = blocks;
    let mut footer = schema_crc32c.unwrap_or(0).to_le_bytes().to_vec();
    write_bytes(&mut footer, writer.as_bytes());
    write_varint(&mut footer, page_rows as u64);
    write_varint(&mut footer, stripes.len() as u64);
    for stripe in stripes {
        write_varint(&mut footer, stripe.row_count);
    }
    write_varint(&mut footer, count);
    footer.extend(entries);
    dst.write_all(&footer)?;
    dst.write_all(&(footer.len() as u64).to_le_bytes())?;
    dst.write_all(&crc32c::crc32c(&footer).to_le_bytes())?;
    dst.write_all(header)?;
    dst.flush()?;
    Ok(dst)
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

pub(super) fn corrupted(reason: impl Into<String>) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: "<footer>".into(),
        reason: reason.into(),
    }
}

/// The end of a file, which a reader keeps so that it needs no further reads for blocks
/// that are in there.
pub(super) struct Tail {
    pub(super) start: u64,
    pub(super) bytes: Vec<u8>,
}

/// A metadata block in the file.
struct Block {
    /// From the start of the file.
    offset: u64,
    length: u64,
    raw_length: u64,
    crc32c: u32,
}

impl Block {
    fn read<R: Read + Seek>(&self, inner: &mut R, tail: &Tail) -> Result<Vec<u8>> {
        let mut buffer = Vec::new();
        let kept = self.offset.checked_sub(tail.start).and_then(|start| {
            tail.bytes
                .get(start as usize..)?
                .get(..self.length as usize)
        });
        let stored = match kept {
            Some(bytes) => bytes,
            None => {
                inner.seek(SeekFrom::Start(self.offset))?;
                buffer.resize(self.length as usize, 0);
                inner.read_exact(&mut buffer)?;
                &buffer
            }
        };
        check_crc32c(stored, self.crc32c).map_err(|actual| {
            corrupted(format!(
                "metadata CRC32C mismatch: stored {:#x}, computed {actual:#x}",
                self.crc32c
            ))
        })?;
        if self.length == self.raw_length {
            return Ok(stored.to_vec());
        }
        let raw = decompress_frame(stored)?;
        if raw.len() as u64 != self.raw_length {
            return Err(corrupted("metadata has the wrong length"));
        }
        Ok(raw)
    }
}

/// The blocks of one kind. Each is read and decoded when one of its columns is first
/// needed, and then kept.
struct ColumnBlocks<T> {
    blocks: Vec<ColumnBlock<T>>,
}

struct ColumnBlock<T> {
    first_column: usize,
    columns: usize,
    block: Block,
    /// One entry per column.
    content: OnceLock<Vec<T>>,
}

impl<T> ColumnBlocks<T> {
    /// What the file has about a column, or `None` if it has no blocks of this kind.
    /// `decode` takes the entry of a column from the start of the bytes.
    fn column<R: Read + Seek>(
        &self,
        inner: &mut R,
        tail: &Tail,
        column: usize,
        decode: impl Fn(&mut &[u8], usize) -> Option<T>,
    ) -> Result<Option<&T>> {
        let after = |b: &ColumnBlock<T>| b.first_column <= column;
        let Some(block) = self.blocks.partition_point(after).checked_sub(1) else {
            return Ok(None);
        };
        let block = &self.blocks[block];
        let content = match block.content.get() {
            Some(content) => content,
            None => {
                let raw = block.block.read(inner, tail)?;
                #[cfg(test)]
                let raw = super::damage::of_metadata(raw);
                let mut src = &raw[..];
                let columns = block.first_column..block.first_column + block.columns;
                let content: Option<Vec<T>> =
                    columns.map(|column| decode(&mut src, column)).collect();
                let content = content
                    .filter(|_| src.is_empty())
                    .ok_or_else(|| corrupted("invalid metadata"))?;
                block.content.get_or_init(|| content)
            }
        };
        Ok(content.get(column - block.first_column))
    }
}

/// The footer, and the metadata blocks as far as they were needed.
///
/// Lists about a column have an entry for every stripe, or for every leaf of every stripe
/// in the order stripe, leaf.
pub(super) struct Footer {
    /// See [`WRITER`].
    pub(super) writer: String,
    pub(super) page_rows: usize,
    pub(super) row_counts: Vec<u64>,
    /// Where the metadata blocks start, from the start of the file.
    pub(super) blocks_start: u64,
    body_length: u64,
    /// For every column, see [`leaf_types`](super::values::leaf_types).
    leaf_types: Vec<Vec<Option<ValueType>>>,
    /// For every column, see [`paged_leaves`](crate::core::pages::paged_leaves).
    paged_leaves: Vec<Vec<bool>>,
    tail: Tail,
    locations: ColumnBlocks<Vec<ColumnLocation>>,
    statistics: ColumnBlocks<Vec<PhysicalColumnStats>>,
    value_sets: ColumnBlocks<Vec<Option<ContainmentFilter>>>,
    bloom_filters: ColumnBlocks<Vec<Option<BloomLocation>>>,
    groups: Option<Block>,
}

impl Footer {
    /// The CRC32C of the compressed schema that the footer has.
    pub(super) fn schema_checksum(mut footer: &[u8]) -> Result<u32> {
        read_checksum(&mut footer).ok_or_else(|| ProtiumError::Format("invalid footer".into()))
    }

    /// `tail` ends with the footer, which has `length` bytes. The body starts at
    /// `body_start`, and the schema has columns with `leaf_types` and `paged_leaves`.
    pub(super) fn parse(
        tail: Tail,
        length: usize,
        body_start: u64,
        leaf_types: Vec<Vec<Option<ValueType>>>,
        paged_leaves: Vec<Vec<bool>>,
    ) -> Result<Self> {
        let columns = leaf_types.len();
        let start = tail.start + (tail.bytes.len() - length) as u64;
        let mut src = &tail.bytes[tail.bytes.len() - length..];
        let invalid = || ProtiumError::Format("invalid footer".into());
        let src = &mut src;
        let count = |src: &mut &[u8]| {
            let count = usize::try_from(read_varint(src)?).ok()?;
            // Every entry needs at least one byte.
            (count <= src.len()).then_some(count)
        };

        // Compared before, see `schema_checksum`.
        read_checksum(src).ok_or_else(invalid)?;
        let writer = read_bytes(src)
            .and_then(|name| String::from_utf8(name.to_vec()).ok())
            .ok_or_else(invalid)?;
        let page_rows = read_varint(src)
            .and_then(|rows| usize::try_from(rows).ok())
            .filter(|&rows| rows > 0)
            .ok_or_else(invalid)?;
        let stripes = count(src).ok_or_else(invalid)?;
        let row_counts: Option<Vec<u64>> = (0..stripes).map(|_| read_varint(src)).collect();
        let row_counts = row_counts.ok_or_else(invalid)?;
        if row_counts.is_empty() {
            return Err(ProtiumError::Format("footer has no stripes".into()));
        }
        if row_counts
            .iter()
            .try_fold(0u64, |sum, &rows| sum.checked_add(rows))
            .is_none()
        {
            return Err(invalid());
        }

        let mut entries = Vec::new();
        let mut total = 0u64;
        for _ in 0..count(src).ok_or_else(invalid)? {
            let mut entry = || {
                let [kind] = read_array(src)?;
                let columns = usize::try_from(read_varint(src)?).ok()?;
                let block = Block {
                    offset: total,
                    length: read_varint(src)?,
                    raw_length: read_varint(src)?,
                    crc32c: read_checksum(src)?,
                };
                total = total.checked_add(block.length)?;
                Some((kind, columns, block))
            };
            entries.push(entry().ok_or_else(invalid)?);
        }
        let blocks_start = start
            .checked_sub(total)
            .filter(|&blocks_start| src.is_empty() && blocks_start >= body_start)
            .ok_or_else(invalid)?;

        let mut footer = Self {
            writer,
            page_rows,
            row_counts,
            blocks_start,
            body_length: blocks_start - body_start,
            leaf_types,
            paged_leaves,
            tail,
            locations: ColumnBlocks { blocks: Vec::new() },
            statistics: ColumnBlocks { blocks: Vec::new() },
            value_sets: ColumnBlocks { blocks: Vec::new() },
            bloom_filters: ColumnBlocks { blocks: Vec::new() },
            groups: None,
        };
        fn add<T>(blocks: &mut ColumnBlocks<T>, columns: usize, block: Block) {
            let first_column = blocks
                .blocks
                .last()
                .map_or(0, |b| b.first_column.saturating_add(b.columns));
            blocks.blocks.push(ColumnBlock {
                first_column,
                columns,
                block,
                content: OnceLock::new(),
            });
        }
        for (kind, columns, mut block) in entries {
            block.offset += blocks_start;
            match kind {
                k if k == BlockKind::Locations as u8 => add(&mut footer.locations, columns, block),
                k if k == BlockKind::Statistics as u8 => {
                    add(&mut footer.statistics, columns, block);
                }
                k if k == BlockKind::ValueSets as u8 => {
                    add(&mut footer.value_sets, columns, block);
                }
                k if k == BlockKind::BloomFilters as u8 => {
                    add(&mut footer.bloom_filters, columns, block);
                }
                k if k == BlockKind::Groups as u8 => {
                    if footer.groups.replace(block).is_some() {
                        return Err(invalid());
                    }
                }
                NEEDED.. => {
                    return Err(ProtiumError::Format(format!(
                        "the file needs something that this version of protium does not know \
                         (metadata kind {kind}). It was written by {}",
                        footer.writer
                    )));
                }
                _ => {}
            }
        }
        fn covered<T>(blocks: &ColumnBlocks<T>) -> usize {
            blocks
                .blocks
                .iter()
                .fold(0, |sum: usize, b| sum.saturating_add(b.columns))
        }
        let optional = [
            covered(&footer.statistics),
            covered(&footer.value_sets),
            covered(&footer.bloom_filters),
        ];
        if covered(&footer.locations) != columns || optional.iter().any(|&c| c != 0 && c != columns)
        {
            return Err(ProtiumError::Format(format!(
                "the footer does not describe the {columns} columns of the schema"
            )));
        }
        Ok(footer)
    }

    pub(super) fn stripes(&self) -> usize {
        self.row_counts.len()
    }

    pub(super) fn leaf_count(&self, column: usize) -> usize {
        self.leaf_types[column].len()
    }

    /// One entry per stripe.
    pub(super) fn locations<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<&[ColumnLocation]> {
        let decode = |src: &mut &[u8], column: usize| {
            let locations = read_locations(src, self.stripes(), &self.paged_leaves[column])?;
            let mut parts = locations.iter().flat_map(|l| &l.leaves);
            parts.all(|leaf| self.inside(leaf)).then_some(locations)
        };
        self.locations
            .column(inner, &self.tail, column, decode)?
            .map(Vec::as_slice)
            .ok_or_else(|| corrupted("a column has no location"))
    }

    /// Whether all parts of a leaf are in the body.
    fn inside(&self, leaf: &LeafParts) -> bool {
        let end = |part: &LeafLocation| part.offset.checked_add(part.length);
        leaf.iter()
            .all(|part| end(part).is_some_and(|end| end <= self.body_length))
    }

    /// `None` if the file has no statistics.
    pub(super) fn statistics<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<Option<&[PhysicalColumnStats]>> {
        let decode = |src: &mut &[u8], column: usize| {
            read_statistics(src, self.stripes(), &self.leaf_types[column])
        };
        let found = self.statistics.column(inner, &self.tail, column, decode)?;
        Ok(found.map(Vec::as_slice))
    }

    /// `None` if the file has no sets of distinct values.
    pub(super) fn value_sets<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<Option<&[Option<ContainmentFilter>]>> {
        let decode = |src: &mut &[u8], column: usize| {
            read_value_sets(src, self.stripes(), &self.leaf_types[column])
        };
        let found = self.value_sets.column(inner, &self.tail, column, decode)?;
        Ok(found.map(Vec::as_slice))
    }

    /// `None` if the file has no Bloom filters.
    pub(super) fn bloom_filters<R: Read + Seek>(
        &self,
        inner: &mut R,
        column: usize,
    ) -> Result<Option<&[Option<BloomLocation>]>> {
        let decode = |src: &mut &[u8], column: usize| {
            let filters = read_bloom_locations(src, self.stripes(), self.leaf_types[column].len())?;
            let inside = |f: &BloomLocation| f.bits.offset + f.bits.length <= self.body_length;
            filters.iter().flatten().all(inside).then_some(filters)
        };
        let found = self
            .bloom_filters
            .column(inner, &self.tail, column, decode)?;
        Ok(found.map(Vec::as_slice))
    }

    /// The column groups of every stripe.
    pub(super) fn groups<R: Read + Seek>(&self, inner: &mut R) -> Result<Vec<Vec<GroupLocation>>> {
        let Some(block) = &self.groups else {
            return Ok(vec![Vec::new(); self.stripes()]);
        };
        let raw = block.read(inner, &self.tail)?;
        #[cfg(test)]
        let raw = super::damage::of_metadata(raw);
        let mut src = &raw[..];
        let inside = |g: &GroupLocation| self.inside(&g.row_numbers);
        read_groups(&mut src, self.stripes())
            .filter(|groups| src.is_empty() && groups.iter().flatten().all(inside))
            .ok_or_else(|| corrupted("invalid column groups"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::values::leaf_types;
    use super::*;
    use crate::core::coder::{ColumnData, DataType};
    use crate::core::footer_stats::{
        MinMaxValue, compute_filters_for_logical_column, compute_stats_for_logical_column,
    };
    use crate::core::schema::{DateUnit, FieldSpec, LogicalColumn, LogicalType, TimeUnit};

    const HEADER: [u8; HEADER_LEN] = [7; HEADER_LEN];
    /// The body is not looked at here.
    const BODY: usize = 1 << 20;

    fn types(columns: usize) -> Vec<Vec<Option<ValueType>>> {
        let number = Some(ValueType::Number(DataType::I64));
        // One leaf, two leaves, and none, like an empty struct.
        let column = |c: usize| match c % 3 {
            0 => vec![number.clone()],
            1 => vec![None, Some(ValueType::Utf8)],
            _ => vec![],
        };
        (0..columns).map(column).collect()
    }

    const PAGE_ROWS: usize = 100;

    /// Every column has a leaf that is not cut into pages after the first.
    fn paged(columns: usize) -> Vec<Vec<bool>> {
        let types = types(columns).into_iter();
        types
            .map(|leaves| (0..leaves.len()).map(|leaf| leaf == 0).collect())
            .collect()
    }

    fn location(seed: usize) -> LeafLocation {
        match seed % 300 {
            0 => LeafLocation::default(),
            length => LeafLocation {
                offset: (seed * 7919 % 100_000) as u64,
                length: length as u64,
                crc32c: seed as u32 * 65_537,
            },
        }
    }

    /// The parts of a leaf in a column with 0, 1 or 4 pages.
    fn parts(seed: usize, pages: usize, paged: bool) -> LeafParts {
        if pages < 2 || !paged {
            return LeafParts {
                shared: LeafLocation::default(),
                pages: vec![location(seed)],
            };
        }
        LeafParts {
            shared: location(seed * 300 % 900),
            pages: (0..pages).map(|page| location(seed + page)).collect(),
        }
    }

    /// Entries that differ, and where everything is missing now and then.
    fn entry(ty: &Option<ValueType>, seed: usize, parts: LeafParts) -> LeafEntry {
        let value = |i: usize| match ty {
            Some(ValueType::Utf8) => MinMaxValue::Utf8(format!("text {i:06}")),
            _ => MinMaxValue::I64(i as i64 * 31 - 5000),
        };
        let known = ty.is_some() && !seed.is_multiple_of(5);
        LeafEntry {
            parts: Arc::new(parts),
            stats: PhysicalColumnStats {
                min: known.then(|| value(seed)),
                max: known.then(|| value(seed + seed % 3)),
                null_count: (!seed.is_multiple_of(4)).then_some((seed % 3) as u64),
                has_non_finite: [None, Some(false), Some(true)][seed % 3],
            },
            filter: match seed % 7 {
                1 if known => Some(ContainmentFilter::DistinctSet(
                    (seed..seed + 5).map(value).collect(),
                )),
                2 if known => Some(ContainmentFilter::Bloom {
                    bits: vec![seed as u8; 16],
                    m: 128,
                    k: 3,
                }),
                _ => None,
            },
        }
    }

    fn stripes(columns: usize, count: usize) -> Vec<StripeIndex> {
        let types = types(columns);
        let mut seed = 0;
        (0..count)
            .map(|stripe| StripeIndex {
                row_count: 1000 + stripe as u64,
                columns: types
                    .iter()
                    .enumerate()
                    .map(|(column, leaves)| {
                        let pages = [4, 1, 0][(stripe + column / 3) % 3];
                        let leaves = leaves.iter().enumerate().map(|(leaf, ty)| {
                            seed += 1;
                            entry(ty, seed, parts(seed, pages, leaf == 0))
                        });
                        let leaves = leaves.collect();
                        ColumnEntry { pages, leaves }
                    })
                    .collect(),
                groups: (0..stripe % 3)
                    .map(|group| GroupLocation {
                        columns: vec![group, group + 3],
                        distinct: 17,
                        row_numbers: parts(stripe, 1 + group * 3, true),
                        encoding: vec![CoderSpec::new("zstd").with_param("level", 6)],
                    })
                    .collect(),
            })
            .collect()
    }

    fn write(stripes: &[StripeIndex]) -> Vec<u8> {
        let mut body = Body::new(Vec::new());
        body.add(&[0; BODY]).unwrap();
        write_tail(body, stripes, "test 1", PAGE_ROWS, Some(42), &HEADER).unwrap()
    }

    /// Where the footer is, without the trailer.
    fn footer_range(file: &[u8]) -> std::ops::Range<usize> {
        let end = file.len() - 12 - HEADER_LEN;
        let length = u64::from_le_bytes(file[end..end + 8].try_into().unwrap());
        end - length as usize..end
    }

    fn open(file: &[u8], columns: usize) -> Result<Footer> {
        let range = footer_range(file);
        // The blocks are not in the tail, so they are read from the file.
        let tail = Tail {
            start: range.start as u64,
            bytes: file[range.clone()].to_vec(),
        };
        assert_eq!(Footer::schema_checksum(&tail.bytes)?, 42);
        Footer::parse(tail, range.len(), 0, types(columns), paged(columns))
    }

    fn check(file: &[u8], stripes: &[StripeIndex]) {
        let columns = stripes[0].columns.len();
        let footer = open(file, columns).unwrap();
        assert_eq!(footer.writer, "test 1");
        assert_eq!(footer.page_rows, PAGE_ROWS);
        let mut file = Cursor::new(file);
        assert!(
            footer
                .row_counts
                .iter()
                .eq(stripes.iter().map(|s| &s.row_count))
        );
        let groups = footer.groups(&mut file).unwrap();
        assert!(groups.iter().eq(stripes.iter().map(|s| &s.groups)));
        for column in (0..columns).rev() {
            let expected = || stripes.iter().flat_map(|s| &s.columns[column].leaves);
            let locations = footer.locations(&mut file, column).unwrap();
            assert_eq!(locations.len(), stripes.len());
            for (location, stripe) in locations.iter().zip(stripes) {
                let expected = &stripe.columns[column];
                assert_eq!(location.pages, expected.pages);
                let leaves = expected.leaves.iter().map(|leaf| &*leaf.parts);
                assert!(location.leaves.iter().eq(leaves));
            }
            let stats = footer.statistics(&mut file, column).unwrap().unwrap();
            let expected_stats: Vec<_> = expected().map(|leaf| &leaf.stats).collect();
            assert_eq!(format!("{stats:?}"), format!("{expected_stats:?}"));
            let sets = footer.value_sets(&mut file, column).unwrap().unwrap();
            assert_eq!(sets.len(), expected().count());
            let blooms = footer.bloom_filters(&mut file, column).unwrap();
            // Without a single filter there are no blocks for them.
            let blooms = blooms.map_or(vec![None; sets.len()], <[_]>::to_vec);
            for ((set, bloom), leaf) in sets.iter().zip(blooms).zip(expected()) {
                let filter = match bloom {
                    Some(bloom) => Some(bloom.read(&mut file, 0).unwrap()),
                    None => set.clone(),
                };
                assert_eq!(filter, leaf.filter);
            }
        }
    }

    #[test]
    fn everything_comes_back() {
        for (columns, count) in [(1, 1), (6, 1), (6, 40), (4000, 3)] {
            let stripes = stripes(columns, count);
            let file = write(&stripes);
            let blocks = open(&file, columns).unwrap().locations.blocks.len();
            assert_eq!(blocks > 1, columns == 4000, "{blocks} blocks");
            // One column does not have both kinds of filters.
            if columns > 1 {
                check(&file, &stripes);
            }
        }
    }

    /// `file` with 6 columns and 2 stripes, and another metadata block.
    fn with_block(file: &[u8], kind: u8) -> Vec<u8> {
        let footer = footer_range(file);
        let blocks_start = open(file, 6).unwrap().blocks_start as usize;

        // CRC32C, "test 1" with its length, rows per page, 2 stripes with row counts of 2
        // bytes, and the number of blocks.
        let count_at = footer.start + 4 + 7 + 1 + 1 + 2 * 2;
        let mut changed = file[footer.clone()].to_vec();
        changed[count_at - footer.start] += 1;
        let block = [kind, 0, 3, 3, 0, 0, 0, 0];
        changed.splice(
            count_at - footer.start + 1..count_at - footer.start + 1,
            block,
        );

        let mut new = file[..blocks_start].to_vec();
        new.extend([1, 2, 3]);
        new.extend(&file[blocks_start..footer.start]);
        new.extend(&changed);
        new.extend((changed.len() as u64).to_le_bytes());
        new.extend([0; 4]);
        new.extend(HEADER);
        new
    }

    /// Later versions may add blocks that this one does not know.
    #[test]
    fn unknown_blocks_are_ignored_unless_they_are_needed() {
        let stripes = stripes(6, 2);
        let file = write(&stripes);
        for kind in [0, 4, NEEDED - 1] {
            check(&with_block(&file, kind), &stripes);
        }
        for kind in [NEEDED + 2, 255] {
            let error = open(&with_block(&file, kind), 6).err().unwrap().to_string();
            let expected = format!("(metadata kind {kind}). It was written by test 1");
            assert!(error.contains(&expected), "{error}");
        }
        // There is one list of column groups.
        assert!(open(&with_block(&file, BlockKind::Groups as u8), 6).is_err());
    }

    #[test]
    fn damaged_blocks_are_errors() {
        let stripes = stripes(6, 2);
        let file = write(&stripes);
        let blocks = open(&file, 6).unwrap().blocks_start as usize..footer_range(&file).start;
        for at in blocks {
            let mut file = file.clone();
            file[at] ^= 1;
            let footer = open(&file, 6).unwrap();
            let mut file = Cursor::new(&file);
            let damaged = [
                footer.locations(&mut file, 0).is_err(),
                footer.statistics(&mut file, 0).is_err(),
                footer.value_sets(&mut file, 0).is_err(),
                footer.bloom_filters(&mut file, 0).is_err(),
                footer.groups(&mut file).is_err(),
            ];
            assert_eq!(damaged.iter().filter(|&&d| d).count(), 1, "{at}");
        }
    }

    /// Without the checksums, wrong bytes are an error or give wrong values, but nothing
    /// worse.
    #[test]
    fn wrong_bytes_do_not_panic() {
        let stripes = stripes(6, 3);
        let types = types(6);
        let mut contents: Vec<Vec<u8>> = vec![Vec::new(); 5];
        write_locations(&mut contents[0], &stripes, 1);
        write_statistics(&mut contents[1], &stripes, 1);
        write_value_sets(&mut contents[2], &stripes, 1);
        write_groups(&mut contents[3], &stripes).unwrap();
        contents[4] = file_footer(&stripes);
        let decode = |i: usize, bytes: &[u8]| {
            let src = &mut &bytes[..];
            match i {
                0 => read_locations(src, 3, &paged(6)[1]).is_some(),
                1 => read_statistics(src, 3, &types[1]).is_some(),
                2 => read_value_sets(src, 3, &types[1]).is_some(),
                3 => read_groups(src, 3).is_some(),
                _ => {
                    let tail = Tail {
                        start: BODY as u64,
                        bytes: bytes.to_vec(),
                    };
                    Footer::parse(tail, bytes.len(), 0, types.clone(), paged(6)).is_ok()
                }
            }
        };
        for (i, content) in contents.iter().enumerate() {
            assert!(decode(i, content), "{i}");
            for len in 0..content.len() {
                assert!(!decode(i, &content[..len]), "{i} {len}");
            }
            for at in 0..content.len() {
                for byte in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut content = content.clone();
                    content[at] = byte;
                    decode(i, &content);
                }
            }
        }
    }

    /// The types that follow from the schema are those of the values.
    #[test]
    fn statistics_of_every_type_come_back() {
        use LogicalColumn as C;
        use LogicalType as T;
        let times = || vec![-5i64, 7, 7, 1 << 40];
        let unit = TimeUnit::Micros;
        let decimals = || vec![-5i128, 0, 1 << 90];
        let (precision, scale) = (38, 4);
        let number = |data_type| T::Primitive { data_type };
        let nullable = |inner| T::Nullable {
            inner: Box::new(inner),
        };
        let utf8 = || C::utf8(["a", "", "é", &"x".repeat(300)]).unwrap();
        let mut cases = vec![
            (T::Bool, C::Bool(vec![true, false])),
            (T::Utf8, utf8()),
            (
                T::Binary,
                C::binary(vec![vec![0, 255], vec![7; 300]]).unwrap(),
            ),
            (T::Uuid, C::Uuid(vec![1, u128::MAX, 5])),
            (
                T::Date {
                    unit: DateUnit::Days,
                },
                C::Date32 {
                    values: vec![-3, 20_000],
                },
            ),
            (
                T::Date {
                    unit: DateUnit::Millis,
                },
                C::Date64 { values: times() },
            ),
            (
                T::Datetime {
                    unit,
                    timezone: Some("UTC".into()),
                },
                C::Datetime { values: times() },
            ),
            (T::Time { unit }, C::Time { values: times() }),
            (T::Duration { unit }, C::Duration { values: times() }),
            (
                T::Decimal128 { precision, scale },
                C::Decimal128 { values: decimals() },
            ),
            (
                T::Decimal256 { precision, scale },
                C::Decimal256 {
                    values: decimals().into_iter().map(Into::into).collect(),
                },
            ),
            (
                nullable(T::Dictionary {
                    inner: Box::new(T::Utf8),
                }),
                C::Nullable {
                    present: vec![true, false, true],
                    value: Box::new(C::Dictionary {
                        dictionary: Box::new(utf8()),
                        indices: vec![0, 3],
                    }),
                },
            ),
            (
                T::List {
                    inner: Box::new(number(DataType::I64)),
                },
                C::List {
                    offsets: vec![0, 1, 4],
                    values: Box::new(C::Primitive(ColumnData::I64(times()))),
                },
            ),
            (
                T::Map {
                    key: Box::new(T::Utf8),
                    value: Box::new(T::Time { unit }),
                },
                C::Map {
                    offsets: vec![0, 4],
                    keys: Box::new(utf8()),
                    values: Box::new(C::Time { values: times() }),
                },
            ),
            (
                T::Struct {
                    fields: vec![
                        FieldSpec::new("a", T::Uuid, vec![]),
                        FieldSpec::new("b", nullable(T::Bool), vec![]),
                    ],
                },
                C::Struct {
                    fields: vec![
                        ("a".into(), C::Uuid(vec![3, 4])),
                        (
                            "b".into(),
                            C::Nullable {
                                present: vec![false, true],
                                value: Box::new(C::Bool(vec![true])),
                            },
                        ),
                    ],
                },
            ),
            (
                T::Union {
                    variants: vec![("t".into(), T::Utf8), ("n".into(), number(DataType::F64))],
                },
                C::Union {
                    tags: vec![0, 1, 0, 0, 0],
                    variants: vec![
                        ("t".into(), utf8()),
                        ("n".into(), C::Primitive(ColumnData::F64(vec![1.5]))),
                    ],
                },
            ),
        ];
        for numbers in [
            ColumnData::I8(vec![-7, 3]),
            ColumnData::I16(vec![-7, 3]),
            ColumnData::I32(vec![-7, 3]),
            ColumnData::I64(vec![-7, 3]),
            ColumnData::U8(vec![7, 3]),
            ColumnData::U16(vec![7, 3]),
            ColumnData::U32(vec![7, 3]),
            ColumnData::U64(vec![7, u64::MAX]),
            ColumnData::F16(vec![half::f16::from_f32(0.5), half::f16::NAN]),
            ColumnData::F32(vec![0.1, f32::INFINITY]),
            ColumnData::F64(vec![-0.0, 0.1]),
        ] {
            cases.push((number(numbers.data_type()), C::Primitive(numbers)));
        }

        for (lt, column) in cases {
            let stats = compute_stats_for_logical_column(&column, &lt);
            let filters = compute_filters_for_logical_column(&column, &lt, false);
            assert_eq!(column.decompose(&lt).unwrap().len(), stats.len());
            let leaves = stats.into_iter().zip(filters);
            let leaves = leaves.map(|(stats, filter)| LeafEntry {
                parts: Arc::default(),
                stats,
                filter,
            });
            let stripe = [StripeIndex {
                row_count: 1,
                columns: vec![ColumnEntry {
                    pages: 1,
                    leaves: leaves.collect(),
                }],
                groups: Vec::new(),
            }];
            let mut bytes = Vec::new();
            write_statistics(&mut bytes, &stripe, 0);
            write_value_sets(&mut bytes, &stripe, 0);
            let src = &mut &bytes[..];
            let types = leaf_types(&lt);
            let stats = read_statistics(src, 1, &types).unwrap();
            let sets = read_value_sets(src, 1, &types).unwrap();
            assert!(src.is_empty());
            let written = &stripe[0].columns[0].leaves;
            assert_eq!((stats.len(), sets.len()), (written.len(), written.len()));
            for ((stats, set), leaf) in stats.iter().zip(&sets).zip(written) {
                assert_eq!(format!("{stats:?}"), format!("{:?}", leaf.stats), "{lt:?}");
                assert_eq!(format!("{set:?}"), format!("{:?}", leaf.filter), "{lt:?}");
            }
        }
    }

    fn file_footer(stripes: &[StripeIndex]) -> Vec<u8> {
        let file = write(stripes);
        file[footer_range(&file)].to_vec()
    }
}
