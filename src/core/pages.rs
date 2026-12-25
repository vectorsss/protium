//! Pages: the rows of a column in one stripe, cut into pieces that can be read on their
//! own.
//!
//! All pages have the same number of rows, except the last one, so that the page of a row
//! follows from its number. The leaves of a nested column are cut where the elements of
//! these rows end. Only the values of a dictionary are not cut, because any row can need
//! any of them.
//!
//! Not every column is cut. One that hardly changes is a single page, since it is short
//! anyway, and one whose rows are all equal is stored as a single row.

use super::coder::{ColumnData, MAX_RUN};
use super::error::{ProtiumError, Result};
use super::pipeline::Pipeline;
use super::rows::can_group;
use super::schema::{LogicalColumn, LogicalType};
use super::slices::{Slice, SliceColumn};

/// Rows per page, unless a writer is told otherwise.
pub(crate) const PAGE_ROWS: usize = 16 * 1024;

/// A column is a single page if it changes less than once in this many rows. Pages would
/// then be larger than the values in them.
const ROWS_PER_CHANGE: usize = 4096;

/// The values of a column, ready to be written.
pub(crate) struct EncodedColumn {
    /// The number of pages, or 0 if only the first row is stored because all others are
    /// equal.
    pub(crate) pages: usize,
    pub(crate) leaves: Vec<EncodedLeaf>,
}

/// One leaf, ready to be written.
pub(crate) struct EncodedLeaf {
    /// What is needed to decode any page.
    pub(crate) shared: Vec<u8>,
    pub(crate) pages: Vec<Vec<u8>>,
    /// Of all bytes and of how they are cut.
    pub(crate) hash: blake3::Hash,
}

impl EncodedLeaf {
    pub(crate) fn new(shared: Vec<u8>, pages: Vec<Vec<u8>>) -> Self {
        let mut hasher = blake3::Hasher::new();
        for part in std::iter::once(&shared).chain(&pages) {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        Self {
            shared,
            pages,
            hash: hasher.finalize(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.len() + self.pages.iter().map(Vec::len).sum::<usize>()
    }
}

impl EncodedColumn {
    pub(crate) fn len(&self) -> usize {
        self.leaves.iter().map(EncodedLeaf::len).sum()
    }
}

/// Encode a column of a stripe in pages of `page_rows` rows.
pub(crate) fn encode_column(
    data: LogicalColumn,
    lt: &LogicalType,
    pipelines: &[Pipeline],
    page_rows: usize,
) -> Result<EncodedColumn> {
    let error = |reason: String| ProtiumError::Schema {
        column: "<column>".into(),
        reason,
    };
    let pages = count_pages(&data, lt, page_rows);
    let data = if pages == 0 { data.slice(0, 1)? } else { data };
    let ends = page_ends(data.row_count(), pages, page_rows);
    let parts = data.decompose(lt)?;
    if parts.len() != pipelines.len() {
        return Err(error(format!(
            "decomposed to {} physical parts but schema has {} pipelines",
            parts.len(),
            pipelines.len()
        )));
    }
    let ends = leaf_ends(&parts, lt, &ends)?;
    let mut leaves = Vec::with_capacity(parts.len());
    for ((part, ends), pipeline) in parts.into_iter().zip(ends).zip(pipelines) {
        let pages = match ends {
            Some(ends) => split(part, &ends)?,
            None => vec![part],
        };
        let (shared, pages) = pipeline
            .encode_pages(pages)
            .map_err(|e| error(e.to_string()))?;
        leaves.push(EncodedLeaf::new(shared, pages));
    }
    Ok(EncodedColumn { pages, leaves })
}

/// How many pages a column of a stripe gets, or 0 if only its first row has to be stored
/// because all others are equal.
pub(crate) fn count_pages(column: &LogicalColumn, lt: &LogicalType, page_rows: usize) -> usize {
    let rows = column.row_count();
    if rows <= 1 {
        return 1;
    }
    let changes = count_changes(column);
    if changes == 0 && rows <= MAX_RUN && can_group(lt) {
        return 0;
    }
    pages_for(rows, changes, page_rows)
}

/// The number of pages for `rows` rows that differ from the row before `changes` times.
pub(crate) fn pages_for(rows: usize, changes: usize, page_rows: usize) -> usize {
    if changes < rows / ROWS_PER_CHANGE {
        1
    } else {
        rows.div_ceil(page_rows).max(1)
    }
}

/// Where the pages end.
pub(crate) fn page_ends(rows: usize, pages: usize, page_rows: usize) -> Vec<usize> {
    let mut ends: Vec<usize> = (1..pages).map(|page| page * page_rows).collect();
    ends.push(rows);
    ends
}

pub(crate) fn changes<T: PartialEq>(values: &[T]) -> usize {
    values.windows(2).filter(|pair| pair[0] != pair[1]).count()
}

/// How often a value differs from the one before, in all leaves that are cut into pages.
fn count_changes(column: &LogicalColumn) -> usize {
    use LogicalColumn as LC;
    fn bits<T: Copy, B: PartialEq>(values: &[T], bits: impl Fn(T) -> B) -> usize {
        let differ = |pair: &&[T]| bits(pair[0]) != bits(pair[1]);
        values.windows(2).filter(differ).count()
    }
    let lengths = |offsets: &[u32]| {
        let differ = |ends: &&[u32]| ends[1].wrapping_sub(ends[0]) != ends[2].wrapping_sub(ends[1]);
        offsets.windows(3).filter(differ).count()
    };
    fn slices<T: Slice + ?Sized>(values: &SliceColumn<T>) -> usize {
        let pairs = values.iter().zip(values.iter().skip(1));
        pairs.filter(|(a, b)| a != b).count()
    }
    match column {
        LC::Primitive(values) => match values {
            ColumnData::I8(v) => changes(v),
            ColumnData::I16(v) => changes(v),
            ColumnData::I32(v) => changes(v),
            ColumnData::I64(v) => changes(v),
            ColumnData::U8(v) | ColumnData::Bytes(v) => changes(v),
            ColumnData::U16(v) => changes(v),
            ColumnData::U32(v) => changes(v),
            ColumnData::U64(v) => changes(v),
            ColumnData::F16(v) => bits(v, |x| x.to_bits()),
            ColumnData::F32(v) => bits(v, f32::to_bits),
            ColumnData::F64(v) => bits(v, f64::to_bits),
        },
        LC::Utf8(v) => slices(v),
        LC::Binary(v) => slices(v),
        LC::Bool(v) => changes(v),
        LC::Decimal128 { values } => changes(values),
        LC::Decimal256 { values } => changes(values),
        LC::Date32 { values } => changes(values),
        LC::Date64 { values }
        | LC::Datetime { values }
        | LC::Time { values }
        | LC::Duration { values } => changes(values),
        LC::Uuid(v) => changes(v),
        LC::Dictionary { indices, .. } => changes(indices),
        LC::Nullable { present, value } => changes(present) + count_changes(value),
        LC::Struct { fields } => fields.iter().map(|(_, field)| count_changes(field)).sum(),
        LC::List { offsets, values } => lengths(offsets) + count_changes(values),
        LC::Map {
            offsets,
            keys,
            values,
        } => lengths(offsets) + count_changes(keys) + count_changes(values),
        LC::Union { tags, variants } => {
            let variants = variants.iter().map(|(_, variant)| count_changes(variant));
            changes(tags) + variants.sum::<usize>()
        }
    }
}

/// For every leaf whether it is cut into pages.
pub(crate) fn paged_leaves(lt: &LogicalType) -> Vec<bool> {
    fn visit(lt: &LogicalType, paged: bool, out: &mut Vec<bool>) {
        match lt {
            LogicalType::Nullable { inner } | LogicalType::List { inner } => {
                out.push(paged);
                visit(inner, paged, out);
            }
            LogicalType::Map { key, value } => {
                out.push(paged);
                visit(key, paged, out);
                visit(value, paged, out);
            }
            LogicalType::Struct { fields } => {
                for field in fields {
                    visit(&field.logical_type, paged, out);
                }
            }
            LogicalType::Union { variants } => {
                out.push(paged);
                for (_, variant) in variants {
                    visit(variant, paged, out);
                }
            }
            LogicalType::Dictionary { inner } => {
                visit(inner, false, out);
                out.push(paged);
            }
            _ => out.extend(vec![paged; lt.physical_fields().len()]),
        }
    }
    let mut out = Vec::new();
    visit(lt, true, &mut out);
    out
}

/// Where the pages end in every leaf of a column whose pages end at the rows `ends`.
/// `None` for leaves that are not cut.
fn leaf_ends(
    leaves: &[ColumnData],
    lt: &LogicalType,
    ends: &[usize],
) -> Result<Vec<Option<Vec<usize>>>> {
    let mut out = Vec::with_capacity(leaves.len());
    let mut rest = leaves.iter();
    visit_ends(&mut rest, lt, Some(ends), &mut out)
        .filter(|()| rest.next().is_none())
        .ok_or_else(|| ProtiumError::Format("cannot cut a column into pages".into()))?;
    Ok(out)
}

/// `None` if the leaves do not have the types of `lt`.
fn visit_ends(
    leaves: &mut std::slice::Iter<'_, ColumnData>,
    lt: &LogicalType,
    ends: Option<&[usize]>,
    out: &mut Vec<Option<Vec<usize>>>,
) -> Option<()> {
    fn elements<T: Copy>(
        rows: &[T],
        ends: Option<&[usize]>,
        count: impl Fn(T) -> usize,
    ) -> Option<Vec<usize>> {
        ends.map(|ends| element_ends(rows, ends, count))
    }
    let own = ends.map(<[usize]>::to_vec);
    match lt {
        LogicalType::Utf8 | LogicalType::Binary => {
            let ColumnData::U32(lengths) = leaves.next()? else {
                return None;
            };
            leaves.next()?;
            out.push(own);
            out.push(elements(lengths, ends, |n| n as usize));
        }
        LogicalType::List { inner } => {
            let ColumnData::U32(lengths) = leaves.next()? else {
                return None;
            };
            out.push(own);
            let ends = elements(lengths, ends, |n| n as usize);
            visit_ends(leaves, inner, ends.as_deref(), out)?;
        }
        LogicalType::Map { key, value } => {
            let ColumnData::U32(lengths) = leaves.next()? else {
                return None;
            };
            out.push(own);
            let ends = elements(lengths, ends, |n| n as usize);
            visit_ends(leaves, key, ends.as_deref(), out)?;
            visit_ends(leaves, value, ends.as_deref(), out)?;
        }
        LogicalType::Nullable { inner } => {
            let ColumnData::U8(present) = leaves.next()? else {
                return None;
            };
            out.push(own);
            let ends = elements(present, ends, usize::from);
            visit_ends(leaves, inner, ends.as_deref(), out)?;
        }
        LogicalType::Union { variants } => {
            let ColumnData::U8(tags) = leaves.next()? else {
                return None;
            };
            out.push(own);
            for (i, (_, variant)) in variants.iter().enumerate() {
                let ends = elements(tags, ends, |tag| usize::from(usize::from(tag) == i));
                visit_ends(leaves, variant, ends.as_deref(), out)?;
            }
        }
        LogicalType::Struct { fields } => {
            for field in fields {
                visit_ends(leaves, &field.logical_type, ends, out)?;
            }
        }
        LogicalType::Dictionary { inner } => {
            visit_ends(leaves, inner, None, out)?;
            leaves.next()?;
            out.push(own);
        }
        LogicalType::Uuid => {
            leaves.next()?;
            out.push(ends.map(|ends| ends.iter().map(|end| end * 16).collect()));
        }
        _ => {
            for _ in lt.physical_fields() {
                leaves.next()?;
                out.push(own.clone());
            }
        }
    }
    Some(())
}

/// How many elements there are up to each of `ends`, where a row has `count` of them.
pub(crate) fn element_ends<T: Copy>(
    rows: &[T],
    ends: &[usize],
    count: impl Fn(T) -> usize,
) -> Vec<usize> {
    let mut start = 0;
    let mut total = 0;
    let ends = ends.iter().map(|&end| {
        let page = rows.get(start..end).unwrap_or_default();
        total += page.iter().map(|&row| count(row)).sum::<usize>();
        start = end;
        total
    });
    ends.collect()
}

/// Cut a leaf at `ends`.
pub(crate) fn split(leaf: ColumnData, ends: &[usize]) -> Result<Vec<ColumnData>> {
    if ends.len() == 1 && ends[0] == leaf.len() {
        return Ok(vec![leaf]);
    }
    let mut start = 0;
    let pages = ends.iter().map(|&end| {
        let page = leaf.slice(start, end - start);
        start = end;
        page
    });
    pages.collect()
}
