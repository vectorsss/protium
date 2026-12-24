//! Reading `.protium` files.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use super::concat::concat_logical_columns;
use super::footer::{
    Footer, GroupLocation, LogicalLocation, PhysicalLocation, StripeIndex, corrupted_group,
    write_schema, write_tail,
};
use super::writer::{StoredLeaves, resolve_and_validate_pipelines};
use super::{
    CATALOG_SCHEMA_SLOT_LEN, FLAG_COLUMN_GROUPS, FLAG_EXTERNAL_SCHEMA, FLAGS_AT,
    FLAGS_INCOMPAT_MASK, HEADER_LEN, KNOWN_INCOMPAT_FLAGS, MAGIC, MAX_FORMAT_VERSION,
    SchemaResolver, TRAILER_LEN, VERSION_AT, file_header,
};
use crate::core::coder::{ColumnData, DataType};
use crate::core::error::{ProtiumError, Result};
use crate::core::footer_stats::{ContainmentFilter, PhysicalColumnStats};
use crate::core::pipeline::Pipeline;
use crate::core::registry::CoderRegistry;
use crate::core::rows::{can_group, take_rows};
use crate::core::schema::{LogicalColumn, Schema, build_single_pipeline};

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
    /// Row numbers of column groups, by their place in the file. All columns of a
    /// group need the same ones.
    row_numbers: HashMap<(u64, u64), Arc<Vec<u32>>>,
}

/// How many row numbers a reader keeps: 64 MB. Beyond that it starts again.
const MAX_ROW_NUMBERS: usize = 16 << 20;

/// The parsed header and footer of a `.protium` file.
///
/// Parsing them dominates the cost of opening a file: the footer holds an entry
/// per stripe per physical column, including statistics and filters. A caller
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
}

impl fmt::Debug for FileMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileMetadata")
            .field("columns", &self.0.schema.columns.len())
            .field("stripes", &self.0.stripes.len())
            .field("file_len", &self.0.file_len)
            .finish_non_exhaustive()
    }
}

struct MetadataInner {
    schema: Schema,
    pipelines: Vec<Vec<Pipeline>>,
    body_start: u64,
    /// Total file size in bytes at open time. Used by
    /// [`ProtiumReader::region_sizes`] and to detect a replaced file in
    /// [`ProtiumReader::from_metadata`].
    file_len: u64,
    /// On-disk byte length of the (zstd-compressed) footer payload.
    footer_len: u64,
    stripes: Vec<StripeIndex>,
    /// Pipelines of the row numbers, per stripe and group.
    group_pipelines: Vec<Vec<Pipeline>>,
    /// On-disk format generation.
    version: u8,
    /// Whether the schema is stored externally (catalog mode).
    external_schema: bool,
}

impl<R: Read + Seek> fmt::Debug for ProtiumReader<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtiumReader")
            .field("schema", &self.meta.schema)
            .field("version", &self.meta.version)
            .field("stripes", &self.meta.stripes.len())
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
                 {MAX_FORMAT_VERSION} — regenerate the file from source"
            )));
        }
        let flags = header[FLAGS_AT];
        // An incompatible flag we don't understand means we cannot parse the
        // file safely; compatible (high-nibble) flags are ignored if unknown.
        let unknown_incompat = flags & FLAGS_INCOMPAT_MASK & !KNOWN_INCOMPAT_FLAGS;
        if unknown_incompat != 0 {
            return Err(ProtiumError::Format(format!(
                "unsupported .protium format features (incompatible flags {unknown_incompat:#010b}) \
                 — regenerate the file from source"
            )));
        }
        let external_schema = flags & FLAG_EXTERNAL_SCHEMA != 0;

        // The checksum of an embedded schema is in the footer. Until that is read,
        // keep an error in the schema, which the checksum explains better.
        let (schema, schema_crc32c) = if external_schema {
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
            let actual_crc = crc32c::crc32c(&hash_bytes);
            if actual_crc != stored_crc {
                return Err(ProtiumError::Format(format!(
                    "catalog schema-slot CRC mismatch: stored {stored_crc:#x}, computed {actual_crc:#x}"
                )));
            }
            let hash = blake3::Hash::from_bytes(hash_bytes);
            (Ok(resolver(&hash)?), None)
        } else {
            // Self-contained mode: schema_len (u32 LE) + zstd-compressed schema.
            let mut len_buf = [0u8; 4];
            inner.read_exact(&mut len_buf)?;
            let schema_len = u32::from_le_bytes(len_buf) as usize;
            let mut schema_bytes = vec![0u8; schema_len];
            inner.read_exact(&mut schema_bytes)?;
            let schema = zstd::decode_all(&schema_bytes[..])
                .map_err(|e| ProtiumError::Format(format!("zstd decompress schema: {e}")))
                .and_then(|json| Schema::from_json(&json));
            (schema, Some(crc32c::crc32c(&schema_bytes)))
        };
        let body_start = inner.stream_position()?;

        let file_len = inner.seek(SeekFrom::End(0))?;
        if file_len < body_start + TRAILER_LEN {
            return Err(ProtiumError::Format("file truncated: no footer".into()));
        }
        inner.seek(SeekFrom::End(-(TRAILER_LEN as i64)))?;
        let mut fl_buf = [0u8; 8];
        inner.read_exact(&mut fl_buf)?;
        let footer_len = u64::from_le_bytes(fl_buf);

        let mut crc_buf = [0u8; 4];
        inner.read_exact(&mut crc_buf)?;
        let stored_crc = u32::from_le_bytes(crc_buf);

        let mut end_magic = [0u8; HEADER_LEN];
        inner.read_exact(&mut end_magic)?;
        if end_magic != header {
            return Err(ProtiumError::Format(format!(
                "bad end magic: {end_magic:02x?}"
            )));
        }
        if footer_len > file_len - TRAILER_LEN - body_start {
            return Err(ProtiumError::Format(format!(
                "footer length {footer_len} overruns body"
            )));
        }
        inner.seek(SeekFrom::Start(file_len - TRAILER_LEN - footer_len))?;
        let mut footer_bytes = vec![0u8; footer_len as usize];
        inner.read_exact(&mut footer_bytes)?;
        // CRC is over the on-disk (zstd-compressed) bytes, so corruption is
        // caught before decompression.
        let actual = crc32c::crc32c(&footer_bytes);
        if actual != stored_crc {
            return Err(ProtiumError::Corrupted {
                coder: "<footer>".into(),
                reason: format!(
                    "footer CRC32C mismatch: expected {stored_crc:#x}, got {actual:#x}"
                ),
            });
        }
        // zstd-decompress the footer before parsing JSON.
        let footer_json: Vec<u8> = zstd::decode_all(&footer_bytes[..])
            .map_err(|e| ProtiumError::Format(format!("zstd decompress footer: {e}")))?;
        let footer: Footer = serde_json::from_slice(&footer_json)?;

        if let (Some(stored), Some(actual)) = (footer.schema_crc32c, schema_crc32c)
            && stored != actual
        {
            return Err(ProtiumError::Corrupted {
                coder: "<schema>".into(),
                reason: format!("schema CRC32C mismatch: stored {stored:#x}, computed {actual:#x}"),
            });
        }
        let schema = schema?;
        let pipelines = schema.resolve_all(registry)?;

        if footer.stripes.is_empty() {
            return Err(ProtiumError::Format("footer has no stripes".into()));
        }
        for (s_idx, stripe) in footer.stripes.iter().enumerate() {
            if stripe.columns.len() != schema.columns.len() {
                return Err(ProtiumError::Format(format!(
                    "stripe {s_idx} has {} column entries but schema has {}",
                    stripe.columns.len(),
                    schema.columns.len()
                )));
            }
            for (c_idx, (spec, loc)) in schema.columns.iter().zip(stripe.columns.iter()).enumerate()
            {
                let expected = spec.logical_type.physical_fields().len();
                if loc.physical.len() != expected {
                    return Err(ProtiumError::Format(format!(
                        "stripe {s_idx} column {c_idx} ('{}') has {} physical entries, expected {expected}",
                        spec.name,
                        loc.physical.len()
                    )));
                }
            }
        }

        let mut group_pipelines = Vec::with_capacity(footer.stripes.len());
        for (s_idx, stripe) in footer.stripes.iter().enumerate() {
            let mut used = HashSet::new();
            let mut pipelines = Vec::with_capacity(stripe.groups.len());
            for group in &stripe.groups {
                let valid = flags & FLAG_COLUMN_GROUPS != 0
                    && group.distinct <= stripe.row_count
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
                let pipeline = build_single_pipeline(
                    DataType::U32,
                    &group.encoding,
                    "<column group>",
                    registry,
                )?;
                pipelines.push(pipeline);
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
                footer_len,
                stripes: footer.stripes,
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

    /// Total row count across all stripes.
    pub fn row_count(&self) -> u64 {
        self.meta.stripes.iter().map(|s| s.row_count).sum()
    }

    /// Number of stripes in this file.
    pub fn stripe_count(&self) -> usize {
        self.meta.stripes.len()
    }

    /// Row count for a specific stripe (0-indexed).
    ///
    /// Returns `None` if `stripe_idx` is out of range.
    pub fn stripe_row_count(&self, stripe_idx: usize) -> Option<u64> {
        self.meta.stripes.get(stripe_idx).map(|s| s.row_count)
    }

    /// Per-stripe row counts, in order.
    pub fn stripe_row_counts(&self) -> Vec<u64> {
        self.meta.stripes.iter().map(|s| s.row_count).collect()
    }

    /// Per-stripe per-physical-column statistics for a logical column.
    ///
    /// Returns one [`PhysicalColumnStats`] per **physical** leaf of the
    /// logical column, in the same order as
    /// `Schema::column().logical_type.physical_fields()`. Returns `None`
    /// if `stripe_idx` is out of range or `column_name` is not in the
    /// schema.
    ///
    /// All fields inside a [`PhysicalColumnStats`] are `None` for files
    /// written without stats.
    pub fn stripe_column_stats(
        &self,
        stripe_idx: usize,
        column_name: &str,
    ) -> Option<Vec<PhysicalColumnStats>> {
        let col_idx = self.meta.schema.column_index(column_name)?;
        let stripe = self.meta.stripes.get(stripe_idx)?;
        let locs = &stripe.columns[col_idx].physical;
        Some(
            locs.iter()
                .map(|loc| PhysicalColumnStats {
                    min: loc.min.clone(),
                    max: loc.max.clone(),
                    null_count: loc.null_count,
                    has_non_finite: loc.has_non_finite,
                })
                .collect(),
        )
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
        let leaves = self.meta.stripes[stripe_idx].columns[col_idx]
            .physical
            .len();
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
        (0..self.meta.stripes.len())
            .map(|stripe_idx| self.leaf_filter(stripe_idx, col_idx, leaf))
            .collect()
    }

    fn leaf_filter(
        &mut self,
        stripe_idx: usize,
        col_idx: usize,
        leaf: usize,
    ) -> Result<Option<ContainmentFilter>> {
        let meta = &self.meta;
        let loc = &meta.stripes[stripe_idx].columns[col_idx].physical[leaf];
        match &loc.bloom {
            Some(bloom) => bloom.read(&mut self.inner, meta.body_start).map(Some),
            None => Ok(loc.filter.clone()),
        }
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
        if stripe_idx >= self.meta.stripes.len() {
            return Err(ProtiumError::Format(format!(
                "stripe index {stripe_idx} out of range (have {})",
                self.meta.stripes.len()
            )));
        }
        Ok(col_idx)
    }

    /// Bytes of Bloom filters stored outside the footer.
    pub fn bloom_filter_bytes(&self) -> u64 {
        self.meta
            .stripes
            .iter()
            .flat_map(|s| &s.columns)
            .flat_map(|c| &c.physical)
            .filter_map(|p| p.bloom.as_ref())
            .map(|b| b.length)
            .sum()
    }

    /// Bytes saved because equal physical columns are stored once.
    ///
    /// [`column_byte_sizes`](ProtiumReader::column_byte_sizes) and
    /// [`group_bytes`](ProtiumReader::group_bytes) count such bytes every time they are
    /// used, so their sum exceeds the stored bytes by this much.
    pub fn shared_bytes(&self) -> u64 {
        let mut seen = HashSet::new();
        self.meta
            .stripes
            .iter()
            .flat_map(|s| {
                let leaves = s.columns.iter().flat_map(|c| &c.physical);
                let groups = s.groups.iter().map(|g| (g.offset, g.length));
                leaves.map(|p| (p.offset, p.length)).chain(groups)
            })
            .filter(|&(offset, length)| length > 0 && !seen.insert(offset))
            .map(|(_, length)| length)
            .sum()
    }

    /// Bytes of the row numbers of column groups, which belong to no single column.
    /// Zero if the file has no groups. See [`Schema::with_column_groups`].
    pub fn group_bytes(&self) -> u64 {
        let groups = self.meta.stripes.iter().flat_map(|s| &s.groups);
        groups.map(|g| g.length).sum()
    }

    /// The column groups of a stripe: the names of their columns, and how many distinct
    /// rows they have. Empty if `stripe_idx` is out of range.
    pub fn stripe_column_groups(&self, stripe_idx: usize) -> Vec<(Vec<&str>, u64)> {
        let name = |&column: &usize| self.meta.schema.columns[column].name.as_str();
        let groups = self.meta.stripes.get(stripe_idx).map(|s| &s.groups);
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
    pub fn column_byte_sizes(&self) -> Vec<(String, u64)> {
        self.meta
            .schema
            .columns
            .iter()
            .enumerate()
            .map(|(col_idx, spec)| {
                let total: u64 = self
                    .meta
                    .stripes
                    .iter()
                    .map(|stripe| {
                        stripe.columns[col_idx]
                            .physical
                            .iter()
                            .map(|loc| loc.length)
                            .sum::<u64>()
                    })
                    .sum();
                (spec.name.clone(), total)
            })
            .collect()
    }

    /// Approximate on-disk region sizes: `(header_bytes, body_bytes, footer_bytes)`.
    ///
    /// - `header_bytes` = byte offset where the body starts (everything before
    ///   the first stripe: magic + schema slot).
    /// - `body_bytes` = total file size minus header and footer regions. This
    ///   includes [`bloom_filter_bytes`](ProtiumReader::bloom_filter_bytes).
    /// - `footer_bytes` = on-disk footer payload length plus the 21-byte
    ///   trailer (footer_len field + CRC32C field + end magic).
    ///
    /// These numbers are derived from metadata cached at open time — no extra
    /// I/O is required.
    pub fn region_sizes(&self) -> (u64, u64, u64) {
        let footer_region = self.meta.footer_len + TRAILER_LEN;
        let body_bytes = self
            .meta
            .file_len
            .saturating_sub(self.meta.body_start + footer_region);
        (self.meta.body_start, body_bytes, footer_region)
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
        let stripe_count = self.meta.stripes.len();
        if stripe_count == 1 {
            return self.read_column_piece(idx, 0);
        }

        let logical_type = self.meta.schema.columns[idx].logical_type.clone();
        let mut pieces = Vec::with_capacity(stripe_count);
        for s_idx in 0..stripe_count {
            pieces.push(self.read_column_piece(idx, s_idx)?);
        }
        concat_logical_columns(pieces, &logical_type).map_err(|e| match e {
            ProtiumError::Schema { reason, .. } => ProtiumError::Schema {
                column: name.into(),
                reason,
            },
            other => other,
        })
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
    pub fn project_to<W: Write + Seek>(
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

        // Snapshot the leaf metadata we need (offsets/length/crc/stats), which
        // releases the borrow on `self` so we can read from `self.inner` below.
        let body_start = self.meta.body_start;
        let plan: Vec<(u64, Vec<LogicalLocation>, Vec<GroupLocation>)> = self
            .meta
            .stripes
            .iter()
            .map(|s| {
                let cols: Vec<LogicalLocation> = col_indices
                    .iter()
                    .map(|&ci| s.columns[ci].clone())
                    .collect();
                let groups = s.groups.iter().filter_map(|group| {
                    let mut group = group.clone();
                    let kept = |old| col_indices.iter().position(|&ci| ci == old);
                    group.columns = group.columns.into_iter().filter_map(kept).collect();
                    (!group.columns.is_empty()).then_some(group)
                });
                (s.row_count, cols, groups.collect())
            })
            .collect();

        // --- Write the self-contained header ---
        let grouped = plan.iter().any(|(_, _, groups)| !groups.is_empty());
        let header = file_header(if grouped { FLAG_COLUMN_GROUPS } else { 0 });
        dst.write_all(&header)?;
        let schema_crc32c = write_schema(&mut dst, &subset)?;
        let new_body_start = dst.stream_position()?;

        // --- Copy leaf bytes verbatim, recomputing offsets, reusing metadata ---
        let mut buf: Vec<u8> = Vec::new();
        let mut stored = StoredLeaves::default();
        let mut new_stripes = Vec::with_capacity(plan.len());
        for (row_count, src_cols, mut groups) in plan {
            let mut new_columns = Vec::with_capacity(src_cols.len());
            for loc in &src_cols {
                let mut new_physical = Vec::with_capacity(loc.physical.len());
                for p in &loc.physical {
                    self.inner.seek(SeekFrom::Start(body_start + p.offset))?;
                    buf.resize(p.length as usize, 0);
                    self.inner.read_exact(&mut buf)?;
                    let actual = crc32c::crc32c(&buf);
                    if actual != p.crc32c {
                        return Err(ProtiumError::Corrupted {
                            coder: "<slice>".into(),
                            reason: format!(
                                "source leaf CRC32C mismatch during slice: stored {:#x}, got {actual:#x}",
                                p.crc32c
                            ),
                        });
                    }
                    let new_offset =
                        stored.write(&mut dst, new_body_start, &buf, blake3::hash(&buf))?;
                    let filter = match &p.bloom {
                        Some(bloom) => Some(bloom.read(&mut self.inner, body_start)?),
                        None => p.filter.clone(),
                    };
                    new_physical.push(PhysicalLocation {
                        offset: new_offset,
                        length: p.length,
                        crc32c: p.crc32c,
                        min: p.min.clone(),
                        max: p.max.clone(),
                        null_count: p.null_count,
                        has_non_finite: p.has_non_finite,
                        filter,
                        bloom: None,
                    });
                }
                new_columns.push(LogicalLocation {
                    physical: new_physical,
                });
            }
            for group in &mut groups {
                let bytes = group.read_bytes(&mut self.inner, body_start)?;
                group.offset =
                    stored.write(&mut dst, new_body_start, &bytes, blake3::hash(&bytes))?;
            }
            new_stripes.push(StripeIndex {
                row_count,
                columns: new_columns,
                groups,
            });
        }

        write_tail(
            &mut dst,
            new_body_start,
            new_stripes,
            Some(schema_crc32c),
            &header,
        )?;
        Ok(dst)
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

        if stripe_idx >= self.meta.stripes.len() {
            return Err(ProtiumError::Format(format!(
                "stripe index {stripe_idx} out of range (have {})",
                self.meta.stripes.len()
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
            let arr = to_arrow_array(&col, &lt).map_err(|e| ProtiumError::Schema {
                column: name.clone(),
                reason: format!("Arrow conversion failed: {e}"),
            })?;
            arrays.push(arr);
        }

        arrow::record_batch::RecordBatch::try_new(arrow_schema, arrays)
            .map_err(|e| ProtiumError::Format(format!("RecordBatch::try_new: {e}")))
    }

    fn read_column_piece(&mut self, col_idx: usize, stripe_idx: usize) -> Result<LogicalColumn> {
        let spec = &self.meta.schema.columns[col_idx];
        let pipes = &self.meta.pipelines[col_idx];
        let stripe = &self.meta.stripes[stripe_idx];
        let locs = &stripe.columns[col_idx].physical;
        let group = stripe
            .groups
            .iter()
            .position(|group| group.columns.contains(&col_idx));
        // A group stores only its distinct rows.
        let row_count = match group {
            Some(group) => stripe.groups[group].distinct as usize,
            None => stripe.row_count as usize,
        };
        let column_name = spec.name.clone();

        // Leaf-path names (dotted) for richer error context on CRC / decode
        // failures inside a deeply-nested type: failures must pinpoint the
        // failing leaf.
        let physical_field_names = spec.logical_type.physical_fields();

        let mut physical_parts = Vec::with_capacity(locs.len());
        for ((loc, pipe), field) in locs
            .iter()
            .zip(pipes.iter())
            .zip(physical_field_names.iter())
        {
            self.inner
                .seek(SeekFrom::Start(self.meta.body_start + loc.offset))?;
            let mut bytes = vec![0u8; loc.length as usize];
            self.inner
                .read_exact(&mut bytes)
                .map_err(|e| ProtiumError::Schema {
                    column: column_name.clone(),
                    reason: format!(
                        "reading physical column bytes for leaf '{}': {e}",
                        field.role
                    ),
                })?;
            // Files always carry a per-leaf CRC32C.
            let actual = crc32c::crc32c(&bytes);
            if actual != loc.crc32c {
                return Err(ProtiumError::Corrupted {
                    coder: column_name.clone(),
                    reason: format!(
                        "stripe {stripe_idx} leaf '{}' CRC32C mismatch: \
                         stored {:#x}, computed {actual:#x}",
                        field.role, loc.crc32c
                    ),
                });
            }
            let decoded =
                pipe.decode(ColumnData::Bytes(bytes))
                    .map_err(|e| ProtiumError::Schema {
                        column: column_name.clone(),
                        reason: format!("leaf '{}': {e}", field.role),
                    })?;
            physical_parts.push(decoded);
        }

        let column = LogicalColumn::compose(physical_parts, &spec.logical_type, row_count)
            .map_err(|e| match e {
                ProtiumError::Schema { reason, .. } => ProtiumError::Schema {
                    column: column_name.clone(),
                    reason,
                },
                other => other,
            })?;
        match group {
            Some(group) => take_rows(&column, &self.row_numbers(stripe_idx, group)?),
            None => Ok(column),
        }
    }

    /// The row numbers of a column group.
    fn row_numbers(&mut self, stripe_idx: usize, group_idx: usize) -> Result<Arc<Vec<u32>>> {
        let stripe = &self.meta.stripes[stripe_idx];
        let group = &stripe.groups[group_idx];
        let rows = stripe.row_count as usize;
        let key = (group.offset, group.length);
        if let Some(ids) = self.row_numbers.get(&key).filter(|ids| ids.len() == rows) {
            return Ok(Arc::clone(ids));
        }
        let bytes = group.read_bytes(&mut self.inner, self.meta.body_start)?;
        let pipeline = &self.meta.group_pipelines[stripe_idx][group_idx];
        let ids = match pipeline.decode(ColumnData::Bytes(bytes))? {
            ColumnData::U32(ids) if ids.len() == rows => Arc::new(ids),
            _ => {
                return Err(corrupted_group(format!(
                    "stripe {stripe_idx} does not have {rows} row numbers"
                )));
            }
        };
        let kept: usize = self.row_numbers.values().map(|ids| ids.len()).sum();
        if kept + rows > MAX_ROW_NUMBERS {
            self.row_numbers.clear();
        }
        self.row_numbers.insert(key, Arc::clone(&ids));
        Ok(ids)
    }
}
