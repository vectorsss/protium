//! Reading `.protium` files.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::sync::Arc;

use super::concat::concat_logical_columns;
use super::footer::{
    ColumnEntry, ColumnLocation, Footer, GroupLocation, LeafEntry, LeafLocation, LeafParts,
    StripeIndex, Tail, write_schema, write_tail,
};
use super::parts::{Body, StoredLeaves, read_parts};
use super::values::leaf_types;
use super::writer::{file_pipelines, resolve_and_validate_pipelines};
use super::{
    CATALOG_SCHEMA_SLOT_LEN, FLAG_EXTERNAL_SCHEMA, FLAGS_AT, FLAGS_INCOMPAT_MASK, HEADER_LEN,
    KNOWN_INCOMPAT_FLAGS, MAGIC, MAX_FORMAT_VERSION, SchemaResolver, TRAILER_LEN, VERSION_AT,
    check_crc32c, file_header, in_column,
};
use crate::coders::zstd_coder::decompress_frame;
#[cfg(feature = "arrow")]
use crate::core::coder::NumbersMut;
use crate::core::coder::{ColumnData, DataType, MAX_RUN};
use crate::core::error::{ProtiumError, Result};
use crate::core::footer_stats::{ContainmentFilter, PhysicalColumnStats};
use crate::core::pages::{EncodedLeaf, paged_leaves};
use crate::core::pipeline::Pipeline;
use crate::core::registry::CoderRegistry;
use crate::core::rows::{can_group, take_rows};
#[cfg(feature = "arrow")]
use crate::core::schema::{DateUnit, TimeUnit, bytes_to_bools};
use crate::core::schema::{LogicalColumn, LogicalType, Schema, build_single_pipeline};

/// Reads a `.protium` file column-by-column, stripe-by-stripe.
///
/// Obtain one via [`ProtiumReader::new`]. Call [`read_column`] to decode a
/// full logical column across all stripes, or [`read_column_at_stripe`] for a
/// single stripe.
///
/// [`read_column`]: ProtiumReader::read_column
/// [`read_column_at_stripe`]: ProtiumReader::read_column_at_stripe
pub struct ProtiumReader<R: Read + Seek> {
    inner: R,
    meta: Arc<MetadataInner>,
    /// Row numbers of column groups, which all columns of a group need.
    row_numbers: HashMap<RowNumbersKey, Arc<Vec<u32>>>,
}

/// Which row numbers: those of a stripe, of a group in it, and of some pages.
type RowNumbersKey = (usize, usize, Range<usize>);

/// How much of the end of a file is read at once when it is opened.
const TAIL_LEN: u64 = 64 * 1024;

/// What errors in a column group name.
const COLUMN_GROUP: &str = "<column group>";

/// How many row numbers a reader keeps: 64 MB. Beyond that it starts again.
const MAX_ROW_NUMBERS: usize = 16 << 20;

/// The parsed header and footer of a `.protium` file.
///
/// Where the columns are, their statistics and their filters are read when a column is
/// first needed, and are then kept for all readers with the same metadata. A caller
/// that needs several readers over one file (for example one per stripe, on
/// different threads) should open it once, take [`ProtiumReader::metadata`], and
/// build the others with [`ProtiumReader::from_metadata`].
///
/// Cloning only bumps a reference count.
#[derive(Clone)]
pub struct FileMetadata(Arc<MetadataInner>);

impl FileMetadata {
    /// The file's schema.
    pub fn schema(&self) -> &Schema {
        &self.0.schema
    }

    /// Total number of rows in the file.
    pub fn row_count(&self) -> u64 {
        self.0.footer.row_counts.iter().sum()
    }

    #[cfg(feature = "arrow")]
    pub(crate) fn stripes(&self) -> usize {
        self.0.footer.stripes()
    }

    #[cfg(feature = "arrow")]
    pub(crate) fn stripe_rows(&self, stripe: usize) -> u64 {
        self.0.footer.row_counts[stripe]
    }

    /// The number of rows in every page of a stripe but the last.
    #[cfg(feature = "datafusion")]
    pub(crate) fn page_rows(&self) -> usize {
        self.0.footer.page_rows
    }
}

impl fmt::Debug for FileMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileMetadata")
            .field("columns", &self.0.schema.columns.len())
            .field("stripes", &self.0.footer.stripes())
            .field("file_len", &self.0.file_len)
            .finish_non_exhaustive()
    }
}

struct MetadataInner {
    schema: Schema,
    /// For every column its pipelines, or why this version cannot read it.
    pipelines: Vec<std::result::Result<Vec<Pipeline>, String>>,
    body_start: u64,
    /// Total file size in bytes at open time. Used by
    /// [`ProtiumReader::region_sizes`] and to detect a replaced file in
    /// [`ProtiumReader::from_metadata`].
    file_len: u64,
    footer: Footer,
    /// The column groups of every stripe.
    groups: Vec<Vec<GroupLocation>>,
    /// Pipelines of the row numbers, per stripe and group, or why this version cannot read
    /// them.
    group_pipelines: Vec<Vec<std::result::Result<Pipeline, String>>>,
    /// On-disk format generation.
    version: u8,
    /// Whether the schema is stored externally (catalog mode).
    external_schema: bool,
}

impl MetadataInner {
    /// The pipelines of a column, or an error if this version cannot read it.
    fn pipelines(&self, column: usize) -> Result<&[Pipeline]> {
        let pipelines = self.pipelines[column].as_deref();
        pipelines.map_err(|reason| self.not_readable(&self.schema.columns[column].name, reason))
    }

    /// What this version does not know about the type of a column, or `None`.
    fn unknown_type(&self, column: usize) -> Option<&str> {
        match &self.schema.columns[column].logical_type {
            LogicalType::Unknown { reason } => Some(reason),
            _ => None,
        }
    }

    fn not_readable(&self, column: &str, reason: &str) -> ProtiumError {
        ProtiumError::Schema {
            column: column.into(),
            reason: format!(
                "this version of protium cannot read it: {reason}. The file was written by {}",
                self.footer.writer
            ),
        }
    }
}

impl<R: Read + Seek> fmt::Debug for ProtiumReader<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtiumReader")
            .field("schema", &self.meta.schema)
            .field("version", &self.meta.version)
            .field("written_by", &self.meta.footer.writer)
            .field("stripes", &self.meta.footer.stripes())
            .field("total_rows", &self.row_count())
            .finish_non_exhaustive()
    }
}

impl<R: Read + Seek> ProtiumReader<R> {
    /// Open a self-contained `.protium` file (schema embedded in the header).
    ///
    /// **Catalog-mode files (external schema, opt-in) require
    /// [`new_with_resolver`].** Such a file seen by this constructor surfaces as
    /// `ProtiumError::Format("catalog-mode file requires a schema resolver but none was provided")`
    /// — never silent corruption.
    ///
    /// [`new_with_resolver`]: ProtiumReader::new_with_resolver
    pub fn new(inner: R, registry: &CoderRegistry) -> Result<Self> {
        Self::new_inner(inner, registry, None)
    }

    /// Open a `.protium` file with a schema resolver for catalog-mode files.
    ///
    /// For self-contained files the resolver is ignored — the schema is embedded
    /// in the header. For catalog-mode files, the resolver is called with the
    /// 32-byte BLAKE3 hash from the schema slot and must return the matching
    /// `Schema` (typically by looking it up in a catalog directory).
    ///
    /// Resolver-returned errors propagate as-is.
    pub fn new_with_resolver<F>(inner: R, registry: &CoderRegistry, resolver: F) -> Result<Self>
    where
        F: Fn(&blake3::Hash) -> Result<Schema>,
    {
        Self::new_inner(inner, registry, Some(&resolver))
    }

    fn new_inner(
        mut inner: R,
        registry: &CoderRegistry,
        resolver: Option<SchemaResolver<'_>>,
    ) -> Result<Self> {
        let mut header = [0u8; HEADER_LEN];
        inner
            .read_exact(&mut header)
            .map_err(|e| ProtiumError::Format(format!("cannot read file header: {e}")))?;
        if &header[..VERSION_AT] != MAGIC {
            return Err(ProtiumError::Format(format!(
                "not a Protium file: bad magic {:02x?}",
                &header[..VERSION_AT]
            )));
        }
        let version = header[VERSION_AT];
        if version == 0 || version > MAX_FORMAT_VERSION {
            return Err(ProtiumError::Format(format!(
                "unsupported .protium format generation {version}: this build reads up to \
                 {MAX_FORMAT_VERSION}, a newer one is needed"
            )));
        }
        let flags = header[FLAGS_AT];
        // An incompatible flag we don't understand means we cannot parse the
        // file safely; compatible (high-nibble) flags are ignored if unknown.
        let unknown_incompat = flags & FLAGS_INCOMPAT_MASK & !KNOWN_INCOMPAT_FLAGS;
        if unknown_incompat != 0 {
            return Err(ProtiumError::Format(format!(
                "unsupported .protium format features (incompatible flags \
                 {unknown_incompat:#010b}): a newer build is needed"
            )));
        }
        let external_schema = flags & FLAG_EXTERNAL_SCHEMA != 0;

        let file_len = inner.seek(SeekFrom::End(0))?;
        inner.seek(SeekFrom::Start(HEADER_LEN as u64))?;

        // The checksum of an embedded schema is in the footer. Until that is read,
        // keep an error in the schema, which the checksum explains better.
        let (schema, schema_bytes) = if external_schema {
            // Catalog mode: a 36-byte schema slot (32-byte BLAKE3 + 4-byte
            // CRC32C of the hash), resolved out-of-band via the resolver.
            let resolver = resolver.ok_or_else(|| {
                ProtiumError::Format(
                    "catalog-mode file requires a schema resolver but none was provided".into(),
                )
            })?;
            let mut slot = [0u8; CATALOG_SCHEMA_SLOT_LEN];
            inner.read_exact(&mut slot)?;
            let mut hash_bytes = [0u8; 32];
            hash_bytes.copy_from_slice(&slot[..32]);
            // slot is exactly CATALOG_SCHEMA_SLOT_LEN=36 bytes; [32..36] is 4 bytes.
            let stored_crc = u32::from_le_bytes(
                slot[32..36]
                    .try_into()
                    .map_err(|_| ProtiumError::Format("catalog schema-slot read failed".into()))?,
            );
            check_crc32c(&hash_bytes, stored_crc).map_err(|actual| {
                ProtiumError::Format(format!(
                    "catalog schema-slot CRC mismatch: stored {stored_crc:#x}, computed {actual:#x}"
                ))
            })?;
            let hash = blake3::Hash::from_bytes(hash_bytes);
            (Ok(resolver(&hash)?), None)
        } else {
            // Self-contained mode: schema_len (u32 LE) + zstd-compressed schema.
            let mut len_buf = [0u8; 4];
            inner.read_exact(&mut len_buf)?;
            let schema_len = u64::from(u32::from_le_bytes(len_buf));
            let start = inner.stream_position()?;
            if schema_len > file_len.saturating_sub(start) {
                return Err(ProtiumError::Format("file truncated: no schema".into()));
            }
            let schema_bytes = read_range(&mut inner, start, start + schema_len)?;
            let schema = decompress_frame(&schema_bytes).and_then(|json| Schema::from_file(&json));
            (schema, Some(schema_bytes))
        };
        let body_start = inner.stream_position()?;

        if file_len < body_start + TRAILER_LEN {
            return Err(ProtiumError::Format("file truncated: no footer".into()));
        }
        // The metadata is usually short enough to come with this first read.
        let tail_start = file_len.saturating_sub(TAIL_LEN).max(body_start);
        let mut tail = read_range(&mut inner, tail_start, file_len)?;
        let trailer = tail.split_off(tail.len() - TRAILER_LEN as usize);
        let (footer_len, rest) = trailer.split_at(8);
        let (stored_crc, end_magic) = rest.split_at(4);
        if end_magic != header {
            return Err(ProtiumError::Format(format!(
                "bad end magic: {end_magic:02x?}"
            )));
        }
        let footer_len = u64::from_le_bytes(footer_len.try_into().unwrap_or_default());
        let stored_crc = u32::from_le_bytes(stored_crc.try_into().unwrap_or_default());
        let footer_end = file_len - TRAILER_LEN;
        if footer_len > footer_end - body_start {
            return Err(ProtiumError::Format(format!(
                "footer length {footer_len} overruns body"
            )));
        }
        let mut tail = Tail {
            start: tail_start,
            bytes: tail,
        };
        if footer_len > tail.bytes.len() as u64 {
            tail.start = footer_end - footer_len;
            tail.bytes = read_range(&mut inner, tail.start, footer_end)?;
        }
        let footer_len = footer_len as usize;
        let footer = &tail.bytes[tail.bytes.len() - footer_len..];
        check_crc32c(footer, stored_crc).map_err(|actual| ProtiumError::Corrupted {
            coder: "<footer>".into(),
            reason: format!("footer CRC32C mismatch: expected {stored_crc:#x}, got {actual:#x}"),
        })?;
        if let Some(bytes) = schema_bytes {
            let stored = Footer::schema_checksum(footer)?;
            check_crc32c(&bytes, stored).map_err(|actual| ProtiumError::Corrupted {
                coder: "<schema>".into(),
                reason: format!("schema CRC32C mismatch: stored {stored:#x}, computed {actual:#x}"),
            })?;
        }
        let schema = schema?;
        // A file of a later version may have coders and types that this one does not know.
        // The other columns can be read.
        let pipelines = schema
            .columns
            .iter()
            .map(|spec| file_pipelines(spec, registry).map_err(reason_of));
        let pipelines = pipelines.collect();
        let types = schema.columns.iter().map(|c| leaf_types(&c.logical_type));
        let paged = schema.columns.iter().map(|c| paged_leaves(&c.logical_type));
        let footer = Footer::parse(
            tail,
            footer_len,
            body_start,
            types.collect(),
            paged.collect(),
        )?;
        let groups = footer.groups(&mut inner)?;

        let mut group_pipelines = Vec::with_capacity(groups.len());
        for (s_idx, (groups, &row_count)) in groups.iter().zip(&footer.row_counts).enumerate() {
            let mut used = HashSet::new();
            let mut pipelines = Vec::with_capacity(groups.len());
            for group in groups {
                let valid = group.distinct <= row_count
                    && group.columns.iter().all(|&column| {
                        used.insert(column)
                            && schema
                                .columns
                                .get(column)
                                .is_some_and(|spec| can_group(&spec.logical_type))
                    });
                if !valid {
                    return Err(ProtiumError::Format(format!(
                        "stripe {s_idx} has a column group that is not valid"
                    )));
                }
                let pipeline =
                    build_single_pipeline(DataType::U32, &group.encoding, COLUMN_GROUP, registry);
                pipelines.push(pipeline.map_err(reason_of));
            }
            group_pipelines.push(pipelines);
        }

        Ok(Self {
            inner,
            row_numbers: HashMap::new(),
            meta: Arc::new(MetadataInner {
                schema,
                pipelines,
                body_start,
                file_len,
                footer,
                groups,
                group_pipelines,
                version,
                external_schema,
            }),
        })
    }

    /// The parsed header and footer, for sharing with other readers of the
    /// same file via [`from_metadata`](ProtiumReader::from_metadata).
    pub fn metadata(&self) -> FileMetadata {
        FileMetadata(Arc::clone(&self.meta))
    }

    /// Open another reader over a file whose metadata is already parsed.
    ///
    /// `inner` must be the file `metadata` came from. No header or footer bytes
    /// are read; only the length is checked, so a file that was replaced by one
    /// of a different size is rejected here. Changed column data of the same
    /// size is caught by the per-column CRC32C when it is read.
    ///
    /// # Errors
    ///
    /// Returns [`ProtiumError::Format`] if the length of `inner` differs from
    /// the length recorded in `metadata`.
    pub fn from_metadata(mut inner: R, metadata: FileMetadata) -> Result<Self> {
        let len = inner.seek(SeekFrom::End(0))?;
        let expected = metadata.0.file_len;
        if len != expected {
            return Err(ProtiumError::Format(format!(
                "file changed since its metadata was read: expected {expected} bytes, found {len}"
            )));
        }
        Ok(Self {
            inner,
            row_numbers: HashMap::new(),
            meta: metadata.0,
        })
    }

    /// Returns the schema embedded in this file.
    pub fn schema(&self) -> &Schema {
        &self.meta.schema
    }

    /// The program that wrote this file and its version, such as `protium 0.1.0`. For a
    /// file with columns of another one, see [`project_to`](ProtiumReader::project_to), it
    /// is what wrote that one.
    pub fn written_by(&self) -> &str {
        &self.meta.footer.writer
    }

    /// Total row count across all stripes.
    pub fn row_count(&self) -> u64 {
        self.meta.footer.row_counts.iter().sum()
    }

    /// Number of stripes in this file.
    pub fn stripe_count(&self) -> usize {
        self.meta.footer.stripes()
    }

    /// Row count for a specific stripe (0-indexed).
    ///
    /// Returns `None` if `stripe_idx` is out of range.
    pub fn stripe_row_count(&self, stripe_idx: usize) -> Option<u64> {
        self.meta.footer.row_counts.get(stripe_idx).copied()
    }

    /// Per-stripe row counts, in order.
    pub fn stripe_row_counts(&self) -> Vec<u64> {
        self.meta.footer.row_counts.clone()
    }

    /// Per-stripe per-physical-column statistics for a logical column.
    ///
    /// Returns one [`PhysicalColumnStats`] per **physical** leaf of the
    /// logical column, in the same order as
    /// `Schema::column().logical_type.physical_fields()`. All fields inside are `None`
    /// for files written without statistics.
    ///
    /// # Errors
    ///
    /// Returns an error if the column or stripe does not exist, or if the statistics
    /// cannot be read.
    pub fn stripe_column_stats(
        &mut self,
        stripe_idx: usize,
        column_name: &str,
    ) -> Result<Vec<PhysicalColumnStats>> {
        let column = self.locate(column_name, stripe_idx)?;
        let leaves = self.leaf_count(column);
        let meta = &self.meta;
        Ok(match meta.footer.statistics(&mut self.inner, column)? {
            Some(stats) => stats[stripe_idx * leaves..][..leaves].to_vec(),
            None => vec![PhysicalColumnStats::default(); leaves],
        })
    }

    /// The equality filters of a logical column in one stripe.
    ///
    /// Returns one `Option<ContainmentFilter>` per **physical** leaf of the
    /// logical column, in the same order as
    /// `Schema::column().logical_type.physical_fields()`. `None` means the leaf
    /// has no filter, so any value might be present.
    ///
    /// Sets of distinct values come from the footer; Bloom filters are read from
    /// the file.
    ///
    /// # Errors
    ///
    /// Returns an error if the column or stripe does not exist, or if a Bloom
    /// filter cannot be read or fails its CRC32C check.
    pub fn stripe_column_filter(
        &mut self,
        stripe_idx: usize,
        column_name: &str,
    ) -> Result<Vec<Option<ContainmentFilter>>> {
        let col_idx = self.locate(column_name, stripe_idx)?;
        let leaves = self.leaf_count(col_idx);
        (0..leaves)
            .map(|leaf| self.leaf_filter(stripe_idx, col_idx, leaf))
            .collect()
    }

    /// The filters of one physical leaf across all stripes.
    #[cfg(feature = "datafusion")]
    pub(crate) fn leaf_filters(
        &mut self,
        column_name: &str,
        leaf: usize,
    ) -> Result<Vec<Option<ContainmentFilter>>> {
        let col_idx = self.locate(column_name, 0)?;
        (0..self.stripe_count())
            .map(|stripe_idx| self.leaf_filter(stripe_idx, col_idx, leaf))
            .collect()
    }

    fn leaf_filter(
        &mut self,
        stripe_idx: usize,
        col_idx: usize,
        leaf: usize,
    ) -> Result<Option<ContainmentFilter>> {
        let entry = stripe_idx * self.leaf_count(col_idx) + leaf;
        let meta = &self.meta;
        let blooms = meta.footer.bloom_filters(&mut self.inner, col_idx)?;
        if let Some(bloom) = blooms.and_then(|blooms| blooms[entry]) {
            return bloom.read(&mut self.inner, meta.body_start).map(Some);
        }
        let sets = meta.footer.value_sets(&mut self.inner, col_idx)?;
        Ok(sets.and_then(|sets| sets[entry].clone()))
    }

    fn leaf_count(&self, column: usize) -> usize {
        self.meta.footer.leaf_count(column)
    }

    /// The index of a column, after checking that `stripe_idx` exists too.
    fn locate(&self, column_name: &str, stripe_idx: usize) -> Result<usize> {
        let col_idx =
            self.meta
                .schema
                .column_index(column_name)
                .ok_or_else(|| ProtiumError::Schema {
                    column: column_name.into(),
                    reason: "column not in schema".into(),
                })?;
        if stripe_idx >= self.stripe_count() {
            return Err(ProtiumError::Format(format!(
                "stripe index {stripe_idx} out of range (have {})",
                self.stripe_count()
            )));
        }
        match self.meta.unknown_type(col_idx) {
            Some(reason) => Err(self.meta.not_readable(column_name, reason)),
            None => Ok(col_idx),
        }
    }

    /// The columns with a type that this version knows. What the metadata says about the
    /// others cannot be understood.
    fn known_columns(&self) -> impl Iterator<Item = usize> + use<R> {
        let meta = Arc::clone(&self.meta);
        (0..meta.pipelines.len()).filter(move |&column| meta.unknown_type(column).is_none())
    }

    /// Bytes of all Bloom filters.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata of a column cannot be read.
    pub fn bloom_filter_bytes(&mut self) -> Result<u64> {
        let meta = &self.meta;
        let mut total = 0;
        for column in self.known_columns() {
            let blooms = meta.footer.bloom_filters(&mut self.inner, column)?;
            let blooms = blooms.into_iter().flatten().flatten();
            total += blooms.map(|bloom| bloom.bits.length).sum::<u64>();
        }
        Ok(total)
    }

    /// Bytes saved because equal physical columns are stored once.
    ///
    /// [`column_byte_sizes`](ProtiumReader::column_byte_sizes) and
    /// [`group_bytes`](ProtiumReader::group_bytes) count such bytes every time they are
    /// used, so their sum exceeds the stored bytes by this much.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata of a column cannot be read.
    pub fn shared_bytes(&mut self) -> Result<u64> {
        let meta = &self.meta;
        let mut seen = HashSet::new();
        let mut shared = 0;
        let mut count = |leaf: &LeafParts| {
            for location in leaf.iter() {
                if location.length > 0 && !seen.insert(location.offset) {
                    shared += location.length;
                }
            }
        };
        for column in self.known_columns() {
            let locations = meta.footer.locations(&mut self.inner, column)?;
            let leaves = locations.iter().flat_map(|location| &location.leaves);
            leaves.for_each(&mut count);
        }
        let groups = meta.groups.iter().flatten();
        groups.for_each(|group| count(&group.row_numbers));
        Ok(shared)
    }

    /// Bytes of the row numbers of column groups, which belong to no single column.
    /// Zero if the file has no groups. See [`Schema::with_column_groups`].
    pub fn group_bytes(&self) -> u64 {
        let groups = self.meta.groups.iter().flatten();
        groups.map(|g| g.row_numbers.length()).sum()
    }

    /// The column groups of a stripe: the names of their columns, and how many distinct
    /// rows they have. Empty if `stripe_idx` is out of range.
    pub fn stripe_column_groups(&self, stripe_idx: usize) -> Vec<(Vec<&str>, u64)> {
        let name = |&column: &usize| self.meta.schema.columns[column].name.as_str();
        let groups = self.meta.groups.get(stripe_idx);
        groups
            .into_iter()
            .flatten()
            .map(|g| (g.columns.iter().map(name).collect(), g.distinct))
            .collect()
    }

    /// Iterator over all logical column names in schema order.
    pub fn column_names(&self) -> impl Iterator<Item = &str> {
        self.meta.schema.columns.iter().map(|c| c.name.as_str())
    }

    /// Per-stripe per-logical-column on-disk byte size summary.
    ///
    /// Returns a vector of `(column_name, total_encoded_bytes_across_stripes)`
    /// in schema column order. The byte count is the sum of all physical-leaf
    /// encoded sizes for that logical column, across every stripe. This is the
    /// **on-disk** encoded size, not the in-memory decoded size. Bytes that several
    /// columns share (see [`shared_bytes`](ProtiumReader::shared_bytes)) count for each.
    ///
    /// Useful for `protium stats` and any other tool that needs to understand
    /// the storage breakdown of a `.protium` file without reading the column data.
    /// Columns of a [type that this version does not know](LogicalType::Unknown) are left
    /// out.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata of a column cannot be read.
    pub fn column_byte_sizes(&mut self) -> Result<Vec<(String, u64)>> {
        let meta = &self.meta;
        self.known_columns()
            .map(|column| {
                let locations = meta.footer.locations(&mut self.inner, column)?;
                let name = &meta.schema.columns[column].name;
                Ok((name.clone(), total_length(locations)))
            })
            .collect()
    }

    /// The entry of [`column_byte_sizes`](ProtiumReader::column_byte_sizes) for one column.
    #[cfg(feature = "datafusion")]
    pub(crate) fn column_bytes(&mut self, name: &str) -> Result<u64> {
        let column = self.locate(name, 0)?;
        let locations = self.meta.footer.locations(&mut self.inner, column)?;
        Ok(total_length(locations))
    }

    /// Approximate on-disk region sizes: `(header_bytes, body_bytes, footer_bytes)`.
    ///
    /// - `header_bytes` = byte offset where the body starts (everything before
    ///   the first stripe: magic + schema slot).
    /// - `body_bytes` = total file size minus header and footer regions. This
    ///   includes [`bloom_filter_bytes`](ProtiumReader::bloom_filter_bytes).
    /// - `footer_bytes` = everything after that: the metadata of the columns, the footer
    ///   and the 21-byte trailer.
    pub fn region_sizes(&self) -> (u64, u64, u64) {
        let meta = &self.meta;
        let blocks_start = meta.footer.blocks_start;
        (
            meta.body_start,
            blocks_start - meta.body_start,
            meta.file_len - blocks_start,
        )
    }

    /// Return a human-readable format descriptor for display (e.g. `protium
    /// stats`): the generation plus the storage mode, such as
    /// `"v1"` (self-contained) or `"v1 (catalog)"`.
    pub fn version_str(&self) -> String {
        if self.meta.external_schema {
            format!("v{} (catalog)", self.meta.version)
        } else {
            format!("v{}", self.meta.version)
        }
    }

    /// Read a logical column at a specific stripe (0-indexed).
    pub fn read_column_at_stripe(
        &mut self,
        name: &str,
        stripe_idx: usize,
    ) -> Result<LogicalColumn> {
        let idx = self.locate(name, stripe_idx)?;
        self.read_column_piece(idx, stripe_idx)
    }

    /// Read the given rows of a column. Rows are counted from the start of the file.
    ///
    /// Only the pages with these rows are read and decoded, so a few rows of a large file
    /// take far less time than a stripe. See
    /// [`with_page_rows`](crate::ProtiumWriter::with_page_rows).
    ///
    /// # Errors
    ///
    /// Returns an error if the column or a row does not exist, or if the data is damaged.
    pub fn read_rows(&mut self, name: &str, rows: Range<u64>) -> Result<LogicalColumn> {
        let column = self.locate(name, 0)?;
        if rows.start > rows.end || rows.end > self.row_count() {
            return Err(ProtiumError::Format(format!(
                "rows {}..{} out of range (have {})",
                rows.start,
                rows.end,
                self.row_count()
            )));
        }
        let mut pieces = Vec::new();
        let mut start = 0;
        for (stripe, count) in self.stripe_row_counts().into_iter().enumerate() {
            let from = rows.start.clamp(start, start + count) - start;
            let to = rows.end.clamp(start, start + count) - start;
            start += count;
            if from < to {
                let rows = from as usize..to as usize;
                pieces.push(self.read_ranges(column, stripe, std::slice::from_ref(&rows))?);
            }
        }
        if pieces.is_empty() {
            return self.read_ranges(column, 0, &[]);
        }
        self.join_pieces(column, pieces)
    }

    /// Read a logical column across *all* stripes, concatenating results.
    ///
    /// Each stripe of a `Dictionary` column has its own dictionary. They are
    /// merged into one, and the indices refer to the merged dictionary.
    pub fn read_column(&mut self, name: &str) -> Result<LogicalColumn> {
        let idx = self
            .meta
            .schema
            .column_index(name)
            .ok_or_else(|| ProtiumError::Schema {
                column: name.into(),
                reason: "column not in schema".into(),
            })?;
        let stripe_count = self.stripe_count();
        if stripe_count == 1 {
            return self.read_column_piece(idx, 0);
        }

        let mut pieces = Vec::with_capacity(stripe_count);
        for s_idx in 0..stripe_count {
            pieces.push(self.read_column_piece(idx, s_idx)?);
        }
        self.join_pieces(idx, pieces)
    }

    fn join_pieces(&self, column: usize, mut pieces: Vec<LogicalColumn>) -> Result<LogicalColumn> {
        if pieces.len() == 1
            && let Some(piece) = pieces.pop()
        {
            return Ok(piece);
        }
        let spec = &self.meta.schema.columns[column];
        concat_logical_columns(pieces, &spec.logical_type).map_err(|e| in_column(&spec.name, e))
    }

    /// Project a subset of columns into a new `.protium` file (a column "slice").
    ///
    /// Writes `columns` (in the given order) to `dst` as a fresh self-contained
    /// file whose schema is [`Schema::project`]ed to exactly those columns,
    /// preserving each column's encodings and the source's stripe boundaries.
    /// Returns the `dst` sink (like
    /// [`ProtiumWriter::finish`](crate::ProtiumWriter::finish)).
    ///
    /// **Zero-copy**: the already-encoded leaf bytes are copied verbatim — no
    /// coder runs, and each leaf's stored CRC32C, min/max, null-count and
    /// filters are reused from the source file (they cannot change when the
    /// bytes don't). Only the byte offsets are recomputed.
    /// The columns of a group stay in it, also when only some of them are kept.
    /// Every leaf's CRC is re-checked against the source footer during the copy,
    /// so corruption surfaces here rather than being propagated. Works for every
    /// logical type, including `Dictionary` columns in multi-stripe files.
    ///
    /// `registry` is used only to validate that the projected schema resolves
    /// (every kept column's pipeline is buildable); no encoding is performed.
    ///
    /// Errors if `columns` is empty, or any name is absent / requested twice.
    ///
    /// [`Schema::project`]: crate::Schema::project
    pub fn project_to<W: Write>(
        &mut self,
        columns: &[&str],
        mut dst: W,
        registry: &CoderRegistry,
    ) -> Result<W> {
        if columns.is_empty() {
            return Err(ProtiumError::Schema {
                column: "<projection>".into(),
                reason: "projection must select at least one column".into(),
            });
        }
        let subset = self.meta.schema.project(columns)?;
        // Validate the projected schema resolves with this registry (no encode).
        resolve_and_validate_pipelines(&subset, registry)?;

        // Source column indices for the kept columns, in output order.
        let mut col_indices = Vec::with_capacity(columns.len());
        for &name in columns {
            let idx = self
                .meta
                .schema
                .column_index(name)
                .ok_or_else(|| ProtiumError::Schema {
                    column: name.into(),
                    reason: "column not in schema".into(),
                })?;
            col_indices.push(idx);
        }

        // The columns of a group stay in it.
        let kept = |old| col_indices.iter().position(|&ci| ci == old);
        let groups = self.meta.groups.iter().map(|groups| {
            let groups = groups.iter().filter_map(|group| {
                let mut group = group.clone();
                group.columns = group.columns.into_iter().filter_map(kept).collect();
                (!group.columns.is_empty()).then_some(group)
            });
            groups.collect::<Vec<_>>()
        });
        let groups: Vec<_> = groups.collect();

        // --- Write the self-contained header ---
        let header = file_header(0);
        dst.write_all(&header)?;
        let schema_crc32c = write_schema(&mut dst, &subset)?;
        let mut body = Body::new(dst);

        // --- Copy leaf bytes verbatim, recomputing offsets, reusing metadata ---
        let meta = Arc::clone(&self.meta);
        let body_start = meta.body_start;
        let mut stored = StoredLeaves::default();
        let mut new_stripes = Vec::with_capacity(groups.len());
        for (stripe_idx, mut groups) in groups.into_iter().enumerate() {
            let mut new_columns = Vec::with_capacity(col_indices.len());
            for (&column, name) in col_indices.iter().zip(columns) {
                let stats = self.stripe_column_stats(stripe_idx, name)?;
                let location = &meta.footer.locations(&mut self.inner, column)?[stripe_idx];
                let leaves = read_leaves(&mut self.inner, body_start, &location.leaves)?;
                let parts = stored.write(&mut body, &leaves)?;
                let mut leaves = Vec::with_capacity(parts.len());
                for (leaf, (parts, stats)) in parts.into_iter().zip(stats).enumerate() {
                    leaves.push(LeafEntry {
                        parts,
                        stats,
                        filter: self.leaf_filter(stripe_idx, column, leaf)?,
                    });
                }
                new_columns.push(ColumnEntry {
                    pages: location.pages,
                    leaves,
                });
            }
            for group in &mut groups {
                let numbers = std::slice::from_ref(&group.row_numbers);
                let numbers = read_leaves(&mut self.inner, body_start, numbers)?;
                let parts = stored.write(&mut body, &numbers)?;
                if let Some(parts) = parts.first() {
                    group.row_numbers = LeafParts::clone(parts);
                }
            }
            new_stripes.push(StripeIndex {
                row_count: self.meta.footer.row_counts[stripe_idx],
                columns: new_columns,
                groups,
            });
        }

        write_tail(
            body,
            &new_stripes,
            // It encoded the data, which is copied as it is.
            &meta.footer.writer,
            meta.footer.page_rows,
            Some(schema_crc32c),
            &header,
        )
    }

    /// Read all columns across all stripes into a `name → LogicalColumn` map.
    ///
    /// Equivalent to calling [`read_column`] for every column name. Returns an
    /// error if any column fails to decode.
    ///
    /// [`read_column`]: ProtiumReader::read_column
    pub fn read_all(&mut self) -> Result<HashMap<String, LogicalColumn>> {
        let names: Vec<String> = self
            .meta
            .schema
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let mut out = HashMap::with_capacity(names.len());
        for name in names {
            let data = self.read_column(&name)?;
            out.insert(name, data);
        }
        Ok(out)
    }

    /// Read one stripe as an Arrow `RecordBatch`.
    ///
    /// Convenience for callers that want to pipe Protium data through
    /// Arrow-native consumers (DataFusion, polars, Arrow Flight, etc.).
    ///
    /// Uses [`ProtiumReader::read_column_at_stripe`] per column under the hood,
    /// then converts each [`LogicalColumn`] to an Arrow array using
    /// [`crate::arrow::to_arrow_array`], and wraps the result in a
    /// `RecordBatch` with the schema returned by
    /// [`crate::arrow::schema_to_arrow`].
    ///
    /// # Dict columns
    ///
    /// Dict columns are safe to use here because this method reads one stripe
    /// at a time — each stripe's dictionary is self-contained.
    ///
    /// # Errors
    ///
    /// Returns an error if `stripe_idx` is out of range, if any column fails
    /// to decode, or if any [`LogicalColumn`] → Arrow conversion fails.
    #[cfg(feature = "arrow")]
    pub fn read_record_batch(
        &mut self,
        stripe_idx: usize,
    ) -> Result<arrow::record_batch::RecordBatch> {
        use crate::arrow::{schema_to_arrow, to_arrow_array};

        if stripe_idx >= self.stripe_count() {
            return Err(ProtiumError::Format(format!(
                "stripe index {stripe_idx} out of range (have {})",
                self.stripe_count()
            )));
        }

        let arrow_schema = Arc::new(schema_to_arrow(&self.meta.schema));
        let col_count = self.meta.schema.columns.len();
        let mut arrays = Vec::with_capacity(col_count);

        for i in 0..col_count {
            let spec = &self.meta.schema.columns[i];
            let name = spec.name.clone();
            let lt = spec.logical_type.clone();
            let col = self.read_column_piece(i, stripe_idx)?;
            let arr = to_arrow_array(col, &lt).map_err(|e| ProtiumError::Schema {
                column: name.clone(),
                reason: format!("Arrow conversion failed: {e}"),
            })?;
            arrays.push(arr);
        }

        arrow::record_batch::RecordBatch::try_new(arrow_schema, arrays)
            .map_err(|e| ProtiumError::Format(format!("RecordBatch::try_new: {e}")))
    }

    fn read_column_piece(&mut self, col_idx: usize, stripe_idx: usize) -> Result<LogicalColumn> {
        let rows = self.meta.footer.row_counts[stripe_idx] as usize;
        self.read_ranges(col_idx, stripe_idx, std::slice::from_ref(&(0..rows)))
    }

    /// Read some rows of a column in one stripe, which must have them. The ranges must be
    /// in order and must not overlap.
    pub(crate) fn read_ranges(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        ranges: &[Range<usize>],
    ) -> Result<LogicalColumn> {
        let ranges = || ranges.iter().filter(|rows| !rows.is_empty());
        let count: usize = ranges().map(|rows| rows.len()).sum();
        let meta = Arc::clone(&self.meta);
        meta.pipelines(col_idx)?;
        let location = &meta.footer.locations(&mut self.inner, col_idx)?[stripe_idx];
        let groups = &meta.groups[stripe_idx];
        let group = groups
            .iter()
            .position(|group| group.columns.contains(&col_idx));
        // A group stores only its distinct rows.
        let stored_rows = match group {
            Some(group) => groups[group].distinct as usize,
            None => meta.footer.row_counts[stripe_idx] as usize,
        };
        let name = &meta.schema.columns[col_idx].name;
        let invalid = |reason: &str| ProtiumError::Corrupted {
            coder: name.clone(),
            reason: format!("stripe {stripe_idx} {reason}"),
        };

        if location.pages == 0 {
            let valid = (1..=MAX_RUN).contains(&stored_rows)
                && can_group(&meta.schema.columns[col_idx].logical_type);
            if !valid {
                return Err(invalid("cannot have a single row"));
            }
            // The footer alone does not prove that a group has so many rows.
            if let Some(group) = group {
                for rows in ranges() {
                    self.row_numbers(stripe_idx, group, rows)?;
                }
            }
            let first = self.read_pages(col_idx, stripe_idx, location, (1, 1), &[0], 1)?;
            return take_rows(&first, &vec![0; count]);
        }
        let page_rows = match location.pages {
            1 => stored_rows.max(1),
            pages if pages == stored_rows.div_ceil(meta.footer.page_rows) => meta.footer.page_rows,
            pages => return Err(invalid(&format!("cannot have {pages} pages"))),
        };

        let Some(group) = group else {
            let mut pages = Vec::new();
            // Where the pages with a range start, counted in pages that are read.
            let mut starts = Vec::new();
            for rows in ranges() {
                let first = rows.start / page_rows;
                // The range before can end in the same page.
                let known = pages.last() == Some(&first);
                starts.push(pages.len() - usize::from(known));
                pages.extend(first + usize::from(known)..rows.end.div_ceil(page_rows));
            }
            // Without any row, a page tells the type.
            if pages.is_empty() {
                pages.push(0);
            }
            let end = |(rows, &start): (&Range<usize>, &usize)| {
                start * page_rows + rows.start % page_rows + rows.len()
            };
            let end = ranges().zip(&starts).last().map_or(0, end);
            let stored = (stored_rows, page_rows);
            let column = self.read_pages(col_idx, stripe_idx, location, stored, &pages, end)?;
            if count == column.row_count() {
                return Ok(column);
            }
            if count == 0 {
                return column.slice(0, 0);
            }
            let pieces = ranges().zip(starts).map(|(rows, start)| {
                column.slice(start * page_rows + rows.start % page_rows, rows.len())
            });
            return self.join_pieces(col_idx, pieces.collect::<Result<_>>()?);
        };

        let mut ids = Arc::new(Vec::new());
        for rows in ranges() {
            let more = self.row_numbers(stripe_idx, group, rows)?;
            if more.len() == count {
                ids = more;
            } else {
                Arc::make_mut(&mut ids).extend_from_slice(&more);
            }
        }
        let page_count = stored_rows.div_ceil(page_rows).max(1);
        let mut needed = vec![page_count == 1; page_count];
        if page_count > 1 {
            for &id in ids.iter() {
                *needed
                    .get_mut(id as usize / page_rows)
                    .ok_or_else(|| invalid("has a row number out of range"))? = true;
            }
            // Without any row, a page tells the type.
            needed[0] |= ids.is_empty();
        }
        let pages: Vec<usize> = (0..page_count).filter(|&page| needed[page]).collect();
        let stored = (stored_rows, page_rows);
        let table = self.read_pages(col_idx, stripe_idx, location, stored, &pages, stored_rows)?;
        if pages.len() < page_count {
            // How many rows are left out before every page.
            let mut skipped = vec![0; page_count];
            let mut missing = 0usize;
            for (page, &needed) in needed.iter().enumerate() {
                skipped[page] = missing;
                missing += if needed { 0 } else { page_rows };
            }
            let of_table = ids.iter().map(|&id| {
                let id = id as usize;
                (id - skipped[id / page_rows]) as u32
            });
            ids = Arc::new(of_table.collect());
        }
        take_rows(&table, &ids)
    }

    /// Read a column of numbers in a whole stripe into `out`, which must have room for its rows.
    /// Returns `None` if the column has other values, or stores them in a way that takes more
    /// than decoding, and if something is wrong with the pages. `read_ranges` reads them all,
    /// and says what is wrong.
    #[cfg(feature = "arrow")]
    pub(crate) fn read_numbers(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        out: NumbersMut<'_>,
    ) -> Result<Option<Numbers>> {
        let meta = Arc::clone(&self.meta);
        let (Some(spec), Some(&rows)) = (
            meta.schema.columns.get(col_idx),
            meta.footer.row_counts.get(stripe_idx),
        ) else {
            return Ok(None);
        };
        let rows = rows as usize;
        let (nullable, number) = match &spec.logical_type {
            LogicalType::Nullable { inner } => (true, &**inner),
            other => (false, other),
        };
        let grouped = meta.groups[stripe_idx]
            .iter()
            .any(|group| group.columns.contains(&col_idx));
        if rows == 0 || grouped || rows != out.len() || number_type(number) != Some(out.data_type())
        {
            return Ok(None);
        }
        let pipelines = meta.pipelines(col_idx)?;
        let location = &meta.footer.locations(&mut self.inner, col_idx)?[stripe_idx];
        if location.pages != 1 && location.pages != rows.div_ceil(meta.footer.page_rows) {
            return Ok(None);
        }
        let pages: Vec<usize> = (0..location.pages).collect();
        let mut leaves = self.leaf_parts(col_idx, stripe_idx, location, &pages)?;
        let ([.., pipeline], Some(values)) = (pipelines, leaves.pop()) else {
            return Ok(None);
        };
        let in_leaf = |e: ProtiumError| ProtiumError::Schema {
            column: spec.name.clone(),
            reason: format!("leaf 'values': {e}"),
        };
        let present = match (nullable, pipelines, leaves.pop()) {
            (true, [flags, _], Some(parts)) => {
                let ColumnData::U8(flags) = decode_leaf(flags, parts).map_err(in_leaf)? else {
                    return Ok(None);
                };
                let present = bytes_to_bools(&flags, rows, "present");
                present.map_err(|e| in_column(&spec.name, e))?
            }
            _ => Vec::new(),
        };
        if !present.contains(&false) {
            decode_leaf_into(pipeline, values, out).map_err(in_leaf)?;
            return Ok(Some(Numbers::InPlace));
        }
        let values = decode_leaf(pipeline, values).map_err(in_leaf)?;
        Ok(Some(Numbers::WithNulls { present, values }))
    }

    /// Read and decode some pages of a column, which stores `rows` rows in pages of
    /// `page_rows`. Returns the rows of these pages one after the other. Only the first `end`
    /// of them are needed, and the others can be missing.
    fn read_pages(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        location: &ColumnLocation,
        (rows, page_rows): (usize, usize),
        pages: &[usize],
        end: usize,
    ) -> Result<LogicalColumn> {
        let leaves = self.leaf_parts(col_idx, stripe_idx, location, pages)?;
        let spec = &self.meta.schema.columns[col_idx];
        let fields = spec.logical_type.physical_fields();
        let pipelines = self.meta.pipelines(col_idx)?;
        let of_page = |&page: &usize| page_rows.min(rows - page * page_rows);
        let mut rows: usize = pages.iter().map(of_page).sum();

        let nullable = matches!(spec.logical_type, LogicalType::Nullable { .. });
        let cut = end < rows && ends_with_numbers(&spec.logical_type);
        // How many values of the last leaf are needed.
        let mut count = end;
        let mut decoded = Vec::with_capacity(leaves.len());
        for (i, ((parts, field), pipeline)) in
            leaves.into_iter().zip(&fields).zip(pipelines).enumerate()
        {
            let last = i + 1 == fields.len();
            let leaf = if cut && last {
                decode_leaf_start(pipeline, parts, count)
            } else {
                decode_leaf(pipeline, parts)
            };
            let mut leaf = leaf.map_err(|e| ProtiumError::Schema {
                column: spec.name.clone(),
                reason: format!("leaf '{}': {e}", field.role),
            })?;
            if cut && nullable && i == 0 {
                let ColumnData::U8(flags) = &mut leaf else {
                    return Err(in_column(&spec.name, wrong_flags()));
                };
                if flags.len() != rows {
                    return Err(in_column(&spec.name, wrong_flags()));
                }
                flags.truncate(end);
                count = flags.iter().filter(|&&flag| flag != 0).count();
            }
            decoded.push(leaf);
        }
        if cut {
            rows = end;
        }
        LogicalColumn::compose(decoded, &spec.logical_type, rows)
            .map_err(|e| in_column(&spec.name, e))
    }

    /// Read some pages of a column and compare their checksums. Returns for every leaf what
    /// its pages share, and the pages.
    fn leaf_parts(
        &mut self,
        col_idx: usize,
        stripe_idx: usize,
        location: &ColumnLocation,
        pages: &[usize],
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        let spec = &self.meta.schema.columns[col_idx];
        // What needs to be read for every leaf: what its pages share, and pages.
        let mut wanted: Vec<LeafLocation> = Vec::new();
        for leaf in &location.leaves {
            wanted.push(leaf.shared);
            match &leaf.pages[..] {
                [page] => wanted.push(*page),
                all => wanted.extend(pages.iter().map(|&page| all[page])),
            }
        }
        let parts = read_parts(&mut self.inner, self.meta.body_start, &wanted).map_err(|e| {
            ProtiumError::Schema {
                column: spec.name.clone(),
                reason: format!("reading the bytes of stripe {stripe_idx}: {e}"),
            }
        })?;
        let mut parts = parts.into_iter().zip(&wanted);

        // Leaf-path names (dotted), so that errors tell which leaf of a nested type is
        // damaged.
        let fields = spec.logical_type.physical_fields();
        let mut leaves = Vec::with_capacity(fields.len());
        for (leaf, field) in location.leaves.iter().zip(&fields) {
            let count = if leaf.pages.len() == 1 {
                1
            } else {
                pages.len()
            };
            let of_leaf: Vec<_> = parts.by_ref().take(1 + count).collect();
            for (bytes, location) in &of_leaf {
                let what = format!("stripe {stripe_idx} leaf '{}'", field.role);
                if location.length > 0 {
                    location.check(bytes, &spec.name).map_err(|e| match e {
                        ProtiumError::Corrupted { coder, reason } => ProtiumError::Corrupted {
                            coder,
                            reason: format!("{what} {reason}"),
                        },
                        e => e,
                    })?;
                }
            }
            leaves.push(of_leaf.into_iter().map(|(bytes, _)| bytes).collect());
        }
        Ok(leaves)
    }

    /// The row numbers of a column group for some rows of a stripe, at least one.
    fn row_numbers(
        &mut self,
        stripe_idx: usize,
        group_idx: usize,
        rows: &Range<usize>,
    ) -> Result<Arc<Vec<u32>>> {
        let location = &self.meta.groups[stripe_idx][group_idx].row_numbers;
        let stripe_rows = self.meta.footer.row_counts[stripe_idx] as usize;
        let invalid = |what: &str| ProtiumError::Corrupted {
            coder: COLUMN_GROUP.into(),
            reason: format!("stripe {stripe_idx} does not have {what}"),
        };
        let page_rows = match location.pages.len() {
            1 => stripe_rows.max(1),
            pages if pages == stripe_rows.div_ceil(self.meta.footer.page_rows) => {
                self.meta.footer.page_rows
            }
            _ => return Err(invalid("the right number of pages")),
        };
        let pages = rows.start / page_rows..rows.end.div_ceil(page_rows);
        let wanted = (pages.end * page_rows).min(stripe_rows) - pages.start * page_rows;
        // From the row numbers of these pages, or of more.
        let exactly = |ids: &Arc<Vec<u32>>, pages: &Range<usize>| {
            if rows.len() == ids.len() {
                return Arc::clone(ids);
            }
            let start = rows.start - pages.start * page_rows;
            Arc::new(ids[start..start + rows.len()].to_vec())
        };

        let known = self.row_numbers.iter().find(|((stripe, group, known), _)| {
            (*stripe, *group) == (stripe_idx, group_idx)
                && known.start <= pages.start
                && pages.end <= known.end
        });
        if let Some(((_, _, pages), ids)) = known {
            return Ok(exactly(ids, pages));
        }
        let mut parts = vec![location.shared];
        parts.extend(&location.pages[pages.clone()]);
        let bytes = read_parts(&mut self.inner, self.meta.body_start, &parts)?;
        for (bytes, part) in bytes.iter().zip(&parts) {
            if part.length > 0 {
                part.check(bytes, COLUMN_GROUP)?;
            }
        }
        let pipeline = &self.meta.group_pipelines[stripe_idx][group_idx];
        let pipeline = pipeline
            .as_ref()
            .map_err(|reason| self.meta.not_readable(COLUMN_GROUP, reason))?;
        let ids = match decode_leaf(pipeline, bytes)? {
            ColumnData::U32(ids) if ids.len() == wanted => Arc::new(ids),
            _ => return Err(invalid(&format!("{stripe_rows} row numbers"))),
        };
        let exact = exactly(&ids, &pages);
        let kept: usize = self.row_numbers.values().map(|ids| ids.len()).sum();
        if kept + wanted > MAX_ROW_NUMBERS {
            self.row_numbers.clear();
        }
        self.row_numbers.insert((stripe_idx, group_idx, pages), ids);
        Ok(exact)
    }
}

/// Why something in the schema cannot be used, without the name of the column.
fn reason_of(error: ProtiumError) -> String {
    match error {
        ProtiumError::Schema { reason, .. } => reason,
        error => error.to_string(),
    }
}

/// Decode what the pages of a leaf share and at least one page.
fn decode_leaf(pipeline: &Pipeline, mut parts: Vec<Vec<u8>>) -> Result<ColumnData> {
    let mut pages = parts.split_off(1);
    let shared = parts.pop().unwrap_or_default();
    if shared.is_empty()
        && pages.len() == 1
        && let Some(page) = pages.pop()
    {
        return pipeline.decode(ColumnData::Bytes(page));
    }
    pipeline.decode_joined(&shared, pages)
}

/// Like [`decode_leaf`], but returns only the first `count` values.
fn decode_leaf_start(
    pipeline: &Pipeline,
    mut parts: Vec<Vec<u8>>,
    count: usize,
) -> Result<ColumnData> {
    let pages = parts.split_off(1);
    let shared = parts.pop().unwrap_or_default();
    pipeline
        .decode_start(&shared, pages, count)?
        .slice(0, count)
}

fn wrong_flags() -> ProtiumError {
    ProtiumError::Format("the null flags do not match the rows".into())
}

/// Whether the last leaf of a column has a number for every row that is not null. Then the
/// first rows do not need the rest of that leaf.
fn ends_with_numbers(lt: &LogicalType) -> bool {
    let inner = match lt {
        LogicalType::Nullable { inner } => inner,
        other => other,
    };
    match inner {
        LogicalType::Primitive { data_type } => *data_type != DataType::Bytes,
        LogicalType::Date { .. }
        | LogicalType::Datetime { .. }
        | LogicalType::Time { .. }
        | LogicalType::Duration { .. }
        // The number of an entry.
        | LogicalType::Dictionary { .. } => true,
        _ => false,
    }
}

/// Like [`decode_leaf`], but writes the values to `out`.
#[cfg(feature = "arrow")]
fn decode_leaf_into(
    pipeline: &Pipeline,
    mut parts: Vec<Vec<u8>>,
    out: NumbersMut<'_>,
) -> Result<()> {
    let pages = parts.split_off(1);
    pipeline.decode_into(&parts.pop().unwrap_or_default(), pages, out)
}

/// The numbers of a column that [`ProtiumReader::read_numbers`] has read.
#[cfg(feature = "arrow")]
pub(crate) enum Numbers {
    /// Every row has a value, and they are where the caller wants them.
    InPlace,
    /// Some rows are null. `values` has the numbers of the others.
    WithNulls {
        present: Vec<bool>,
        values: ColumnData,
    },
}

/// How a column is stored that has one number for every row, and Arrow has it the same way.
#[cfg(feature = "arrow")]
pub(crate) fn number_type(lt: &LogicalType) -> Option<DataType> {
    Some(match lt {
        LogicalType::Primitive { data_type } if *data_type != DataType::Bytes => *data_type,
        LogicalType::Date {
            unit: DateUnit::Days,
        } => DataType::I32,
        LogicalType::Date { .. } | LogicalType::Datetime { .. } | LogicalType::Duration { .. } => {
            DataType::I64
        }
        LogicalType::Time {
            unit: TimeUnit::Micros | TimeUnit::Nanos,
        } => DataType::I64,
        _ => return None,
    })
}

/// Read all parts of some leaves and compare their checksums.
fn read_leaves<R: Read + Seek>(
    inner: &mut R,
    body_start: u64,
    leaves: &[LeafParts],
) -> Result<Vec<EncodedLeaf>> {
    let locations: Vec<LeafLocation> = leaves.iter().flat_map(LeafParts::iter).copied().collect();
    let parts = read_parts(inner, body_start, &locations)?;
    for (bytes, location) in parts.iter().zip(&locations) {
        if location.length > 0 {
            location.check(bytes, "<slice>")?;
        }
    }
    let mut parts = parts.into_iter();
    let leaves = leaves.iter().map(|leaf| {
        let shared = parts.next().unwrap_or_default();
        EncodedLeaf::new(shared, parts.by_ref().take(leaf.pages.len()).collect())
    });
    Ok(leaves.collect())
}

fn total_length(locations: &[ColumnLocation]) -> u64 {
    let leaves = locations.iter().flat_map(|location| &location.leaves);
    leaves.map(LeafParts::length).sum()
}

fn read_range<R: Read + Seek>(inner: &mut R, start: u64, end: u64) -> Result<Vec<u8>> {
    inner.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0u8; (end - start) as usize];
    inner.read_exact(&mut bytes)?;
    Ok(bytes)
}
