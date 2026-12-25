//! Writing `.protium` files.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;

use super::footer::{
    ColumnEntry, GroupLocation, LeafEntry, LeafParts, StripeIndex, WRITER, write_schema, write_tail,
};
use super::parts::StoredLeaves;
use super::{
    FLAG_COLUMN_GROUPS, FLAG_EXTERNAL_SCHEMA, FLAGS_AT, HEADER_LEN, file_header, in_column,
};
use crate::core::coder::DataType;
use crate::core::error::{ProtiumError, Result};
use crate::core::footer_stats::{
    ContainmentFilter, PhysicalColumnStats, compute_filters_for_logical_column,
    compute_stats_for_logical_column, equality_leaf,
};
use crate::core::pages::{EncodedColumn, EncodedLeaf, PAGE_ROWS, encode_column};
use crate::core::parallel;
use crate::core::pipeline::Pipeline;
use crate::core::registry::{CoderRegistry, CoderSpec};
use crate::core::rows::{
    DistinctRows, GROUP_OVERHEAD, distinct_rows, encode_row_numbers, number_values, take_rows,
};
use crate::core::schema::{ColumnSpec, LogicalColumn, Schema};

/// Validate the schema's pipelines and return them. Shared between the
/// self-contained and catalog-mode writer constructors.
pub(super) fn resolve_and_validate_pipelines(
    schema: &Schema,
    registry: &CoderRegistry,
) -> Result<Vec<Vec<Pipeline>>> {
    let pipelines = schema.resolve_all(registry)?;
    for (spec, col_pipes) in schema.columns.iter().zip(pipelines.iter()) {
        for (field, pipe) in spec
            .logical_type
            .physical_fields()
            .iter()
            .zip(col_pipes.iter())
        {
            if pipe.output_type() != DataType::Bytes {
                return Err(ProtiumError::Schema {
                    column: spec.name.clone(),
                    reason: format!(
                        "physical field '{}' pipeline must terminate in Bytes, got {:?}",
                        field.role,
                        pipe.output_type()
                    ),
                });
            }
        }
    }
    Ok(pipelines)
}

/// Writes a `.protium` file column-by-column, stripe-by-stripe.
///
/// Obtain one via [`ProtiumWriter::new`]. Call [`write_column`] for every
/// column in every stripe, then [`finish_stripe`] between stripes, and
/// finally [`finish`] to flush the footer. Writing columns out of order or
/// omitting a column raises an error at [`finish_stripe`] time.
///
/// [`write_column`]: ProtiumWriter::write_column
/// [`finish_stripe`]: ProtiumWriter::finish_stripe
/// [`finish`]: ProtiumWriter::finish
///
/// If the schema has [column groups](Schema::with_column_groups), their data is kept in
/// memory until the last column of a group is written, and [`finish`] overwrites a byte
/// of the header, so a file opened for appending does not work.
pub struct ProtiumWriter<W: Write + Seek> {
    inner: W,
    schema: Schema,
    pipelines: Vec<Vec<Pipeline>>,
    column_index: HashMap<String, usize>,
    body_start: u64,
    current_written: Vec<Option<ColumnEntry>>,
    current_row_count: Option<usize>,
    stripes: Vec<StripeIndex>,
    stored: StoredLeaves,
    finished: bool,
    /// The file header, echoed verbatim at the end of the file as a completeness
    /// sentinel, so the reader can detect truncation.
    end_magic: [u8; HEADER_LEN],
    /// CRC32C of the schema in the header; `None` in catalog mode.
    schema_crc32c: Option<u32>,
    /// Whether to compute and embed per-column min/max statistics in the
    /// footer. Defaults to `true`. Disable via [`ProtiumWriter::with_stats_disabled`].
    stats_enabled: bool,
    /// Whether to write equality filters at all. Defaults to `true`. Disable via
    /// [`ProtiumWriter::with_filters_disabled`].
    filters_enabled: bool,
    /// Per column, whether a stripe with too many distinct values for an exact
    /// set gets a Bloom filter. See [`ProtiumWriter::with_bloom_filters`].
    bloom_columns: Vec<bool>,
    /// How many threads [`ProtiumWriter::write_columns`] may use.
    threads: usize,
    /// See [`ProtiumWriter::with_page_rows`].
    page_rows: usize,
    groups: Vec<ColumnGroup>,
    /// The locations of the groups in the current stripe.
    current_groups: Vec<GroupLocation>,
}

/// Columns that repeat together. See [`Schema::with_column_groups`].
struct ColumnGroup {
    /// Positions in the schema.
    columns: Vec<usize>,
    /// The columns of the current stripe that wait for the others.
    waiting: Vec<Option<LogicalColumn>>,
}

/// A group that has all its columns.
struct CompleteGroup {
    columns: Vec<usize>,
    data: Vec<LogicalColumn>,
    /// `None` if rows hardly repeat.
    table: Option<GroupTable>,
}

/// The distinct rows of a group, encoded.
struct GroupTable {
    distinct: u64,
    /// One entry per column.
    columns: Vec<EncodedColumn>,
    encoding: Vec<CoderSpec>,
    row_numbers: EncodedLeaf,
}

/// A part of a [`GroupTable`] to encode.
enum TableJob<'a> {
    Column(ColumnEncoder<'a>, &'a LogicalColumn, &'a DistinctRows),
    RowNumbers(&'a DistinctRows, usize),
}

enum TablePart {
    Column(EncodedColumn),
    RowNumbers(Vec<CoderSpec>, EncodedLeaf),
}

impl TableJob<'_> {
    fn run(self) -> Result<TablePart> {
        Ok(match self {
            Self::Column(encoder, data, rows) => {
                TablePart::Column(encoder.encode_values(take_rows(data, &rows.first)?)?)
            }
            Self::RowNumbers(rows, page_rows) => {
                let (encoding, numbers) = encode_row_numbers(rows, page_rows, 1)?;
                TablePart::RowNumbers(encoding, numbers)
            }
        })
    }
}

/// Everything needed to encode one column, without access to the file.
struct ColumnEncoder<'a> {
    spec: &'a ColumnSpec,
    pipelines: &'a [Pipeline],
    stats: bool,
    filters: bool,
    bloom: bool,
    page_rows: usize,
}

/// What [`ProtiumWriter::write_columns`] prepares on its threads.
enum Prepared {
    Encoded(EncodedColumn, ColumnSummary),
    /// Encoded when the group is complete.
    ForGroup(LogicalColumn),
}

impl ColumnEncoder<'_> {
    /// Compute the statistics and filters.
    fn summarize(&self, data: &LogicalColumn) -> ColumnSummary {
        let logical_type = &self.spec.logical_type;
        ColumnSummary {
            stats: self
                .stats
                .then(|| compute_stats_for_logical_column(data, logical_type)),
            filters: self
                .filters
                .then(|| compute_filters_for_logical_column(data, logical_type, self.bloom)),
        }
    }

    fn encode_values(&self, data: LogicalColumn) -> Result<EncodedColumn> {
        let logical_type = &self.spec.logical_type;
        encode_column(data, logical_type, self.pipelines, self.page_rows)
            .map_err(|e| in_column(&self.spec.name, e))
    }
}

/// What the footer says about the values of a column. Each list has one entry per leaf.
struct ColumnSummary {
    stats: Option<Vec<PhysicalColumnStats>>,
    filters: Option<Vec<Option<ContainmentFilter>>>,
}

impl ColumnSummary {
    /// The entry of a column in the footer.
    fn entry(self, pages: usize, leaves: Vec<Arc<LeafParts>>) -> ColumnEntry {
        let mut stats = self.stats.into_iter().flatten();
        let mut filters = self.filters.into_iter().flatten();
        let leaves = leaves.into_iter().map(|parts| LeafEntry {
            parts,
            stats: stats.next().unwrap_or_default(),
            filter: filters.next().flatten(),
        });
        ColumnEntry {
            pages,
            leaves: leaves.collect(),
        }
    }
}

impl<W: Write + Seek> fmt::Debug for ProtiumWriter<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProtiumWriter")
            .field("schema", &self.schema)
            .field("current_row_count", &self.current_row_count)
            .field("stripes_so_far", &self.stripes.len())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<W: Write + Seek> ProtiumWriter<W> {
    /// Open a writer for a self-contained file: its header holds the schema as
    /// zstd-compressed JSON. This is the default.
    pub fn new(mut inner: W, schema: Schema, registry: &CoderRegistry) -> Result<Self> {
        schema.validate()?;
        let pipelines = resolve_and_validate_pipelines(&schema, registry)?;

        // Self-contained mode: no flags set. Schema JSON is zstd-compressed
        // before being embedded; the compressed length is what the schema_len
        // field on disk reports.
        let header = file_header(0);
        inner.write_all(&header)?;
        let schema_crc32c = write_schema(&mut inner, &schema)?;

        Self::finish_init(inner, schema, pipelines, header, Some(schema_crc32c))
    }

    /// Open a writer that emits **catalog-mode magic** + a 36-byte schema
    /// slot (32-byte BLAKE3 hash + 4-byte CRC32C of those bytes). The actual
    /// schema is *not* embedded; readers must resolve the hash via
    /// [`ProtiumReader::new_with_resolver`](crate::ProtiumReader::new_with_resolver)
    /// backed by a catalog directory.
    ///
    /// This constructor takes the schema **and** the precomputed hash
    /// separately:
    /// - `schema` is needed in-memory for column write-time validation,
    ///   `physical_fields()` decomposition, and per-leaf pipeline construction.
    /// - `schema_hash` is the on-disk identity — the writer embeds it in the
    ///   catalog-mode schema slot. The caller is responsible for computing the
    ///   hash via the catalog canonicalizer. protium does not depend
    ///   on the canonicalizer to keep the format-only surface clean.
    ///
    /// Convenience: use [`crate::catalog::Catalog::open_writer`],
    /// which canonicalizes and registers the schema, then forwards here.
    ///
    /// Default writer behaviour (`ProtiumWriter::new`) is unchanged: catalog
    /// mode is **opt-in**.
    pub fn with_catalog_ref(
        mut inner: W,
        schema: Schema,
        schema_hash: blake3::Hash,
        registry: &CoderRegistry,
    ) -> Result<Self> {
        schema.validate()?;

        // Assert the caller-supplied hash matches the schema's canonical hash.
        // Catches the most likely caller bug —
        // passing a hash for the wrong schema, which would silently produce a
        // .protium file that resolves to the wrong schema in the catalog.
        let expected_hash = crate::core::canonicalize::schema_hash(&schema)?;
        if expected_hash != schema_hash {
            return Err(ProtiumError::Schema {
                column: "<header>".into(),
                reason: format!(
                    "schema_hash {} passed to ProtiumWriter::with_catalog_ref does not \
                     match canonicalize_and_hash(&schema) = {}",
                    schema_hash.to_hex(),
                    expected_hash.to_hex(),
                ),
            });
        }

        let pipelines = resolve_and_validate_pipelines(&schema, registry)?;

        // Catalog mode: the external-schema flag, then a 36-byte schema slot
        // = 32-byte BLAKE3 hash + 4-byte CRC32C of those bytes.
        let header = file_header(FLAG_EXTERNAL_SCHEMA);
        inner.write_all(&header)?;
        let hash_bytes: &[u8; 32] = schema_hash.as_bytes();
        inner.write_all(hash_bytes)?;
        let crc = crc32c::crc32c(hash_bytes);
        inner.write_all(&crc.to_le_bytes())?;

        Self::finish_init(inner, schema, pipelines, header, None)
    }

    /// Finish initialization after the version-specific header has been
    /// written. Computes `body_start`, builds the column-name index, and
    /// constructs the writer.
    fn finish_init(
        mut inner: W,
        schema: Schema,
        pipelines: Vec<Vec<Pipeline>>,
        end_magic: [u8; HEADER_LEN],
        schema_crc32c: Option<u32>,
    ) -> Result<Self> {
        let body_start = inner.stream_position()?;
        let column_index = schema
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.clone(), i))
            .collect();
        let n = schema.columns.len();
        let groups = schema.column_group_positions()?.into_iter();
        let groups = groups.map(|columns| ColumnGroup {
            waiting: vec![None; columns.len()],
            columns,
        });
        let groups = groups.collect();

        Ok(Self {
            inner,
            schema,
            pipelines,
            column_index,
            body_start,
            current_written: vec![None; n],
            current_row_count: None,
            stripes: Vec::new(),
            stored: StoredLeaves::default(),
            finished: false,
            end_magic,
            schema_crc32c,
            stats_enabled: true,
            filters_enabled: true,
            bloom_columns: vec![false; n],
            threads: parallel::default_threads(),
            page_rows: PAGE_ROWS,
            groups,
            current_groups: Vec::new(),
        })
    }

    /// Returns the schema this writer was constructed with.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Disable per-column min/max statistics writing.
    ///
    /// When disabled the footer grows by no stats overhead, but no predicate
    /// pushdown information is available to readers. Default is stats-on.
    ///
    /// Must be called before the first [`write_column`] call to take effect.
    ///
    /// [`write_column`]: ProtiumWriter::write_column
    pub fn with_stats_disabled(mut self) -> Self {
        self.stats_enabled = false;
        self
    }

    /// Write Bloom filters for `columns`, so `WHERE col = x` and
    /// `WHERE col IN (...)` can skip stripes that do not contain the value.
    ///
    /// Ask for this on columns with many distinct values that are looked up by
    /// value, such as subscriber or session IDs. Columns with few distinct
    /// values do not need it: any stripe where a column has at most 256 gets an
    /// exact set by default. Range predicates use min/max and do not need it
    /// either.
    ///
    /// A filter costs about 1.2 bytes per distinct value per stripe, which on a
    /// well-compressed column can exceed the column itself. It is stored outside
    /// the footer and read only by queries that compare the column.
    ///
    /// Must be called before the first [`write_column`] call to take effect, and
    /// has no effect together with [`with_filters_disabled`].
    ///
    /// # Errors
    ///
    /// Returns [`ProtiumError::Schema`] if a column is not in the schema, or if
    /// its type has no single value per row to compare: nested types other than
    /// `Nullable` and `Dictionary`, and `Decimal128`.
    ///
    /// [`write_column`]: ProtiumWriter::write_column
    /// [`with_filters_disabled`]: ProtiumWriter::with_filters_disabled
    pub fn with_bloom_filters<S: AsRef<str>>(mut self, columns: &[S]) -> Result<Self> {
        for name in columns {
            let name = name.as_ref();
            let err = |reason: &str| ProtiumError::Schema {
                column: name.into(),
                reason: reason.into(),
            };
            let &idx = self
                .column_index
                .get(name)
                .ok_or_else(|| err("column not in schema"))?;
            if equality_leaf(&self.schema.columns[idx].logical_type).is_none() {
                return Err(err("columns of this type cannot have a Bloom filter"));
            }
            self.bloom_columns[idx] = true;
        }
        Ok(self)
    }

    /// Write no equality filters: neither the sets of distinct values that
    /// columns get by default, nor Bloom filters.
    ///
    /// `WHERE col = x` / `WHERE col IN (...)` can then skip stripes only by
    /// min/max. Range pushdown (`WHERE col > x`) is **not** affected.
    ///
    /// Must be called before the first [`write_column`] call to take effect.
    ///
    /// [`write_column`]: ProtiumWriter::write_column
    pub fn with_filters_disabled(mut self) -> Self {
        self.filters_enabled = false;
        self
    }

    /// Limit the threads that [`write_columns`] uses. The default is one per CPU.
    ///
    /// [`write_columns`]: ProtiumWriter::write_columns
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }

    /// Set the number of rows per page. The default is 16,384.
    ///
    /// Pages are the smallest part of a column that can be read, for example by
    /// [`read_rows`](crate::ProtiumReader::read_rows). Smaller pages make reading a few
    /// rows faster and the file a bit larger. A stripe with fewer rows has one page.
    ///
    /// Must be called before the first [`write_column`] call. All stripes of a file have
    /// pages of one size.
    ///
    /// [`write_column`]: ProtiumWriter::write_column
    pub fn with_page_rows(mut self, rows: usize) -> Self {
        self.page_rows = rows.max(1);
        self
    }

    /// Encode one logical column and write it to the current stripe.
    ///
    /// Each column must be written exactly once per stripe. Call
    /// [`finish_stripe`] after all columns have been written to commit the
    /// stripe to disk.
    ///
    /// [`finish_stripe`]: ProtiumWriter::finish_stripe
    pub fn write_column(&mut self, name: &str, data: LogicalColumn) -> Result<()> {
        let idx = self.unwritten_column(name)?;
        self.check_row_count(name, data.row_count())?;
        if self.group_slot(idx).is_some() {
            self.add_to_group(idx, data);
            return match self.take_complete_groups()?.pop() {
                Some(group) => self.append_group(group),
                None => Ok(()),
            };
        }
        let encoder = self.column_encoder(idx);
        let summary = encoder.summarize(&data);
        let encoded = encoder.encode_values(data)?;
        self.append_column(idx, encoded, summary)
    }

    /// Encode several columns of the current stripe on several threads and write them
    /// in the given order. The file is the same as after calling [`write_column`] for
    /// each of them.
    ///
    /// Each column comes as a function that returns its data. It runs on the same
    /// thread as the encoding, so that preparing the data is done in parallel too, and
    /// only the columns being encoded, and those of incomplete groups, need to be in
    /// memory.
    ///
    /// ```
    /// use protium::{
    ///     CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, ProtiumWriter,
    ///     LogicalColumn, Schema,
    /// };
    ///
    /// let names = ["a", "b", "c"];
    /// let spec = |name| ColumnSpec::primitive(name, DataType::I64, vec![CoderSpec::new("pcodec")]);
    /// let schema = Schema::new(names.map(spec).to_vec());
    /// let file = std::io::Cursor::new(Vec::new());
    /// let mut writer = ProtiumWriter::new(file, schema, &CoderRegistry::default())?;
    /// let column = || Ok(LogicalColumn::Primitive(ColumnData::I64((0..1000).collect())));
    /// writer.write_columns(names.map(|name| (name, column)).into())?;
    /// writer.finish()?;
    /// # Ok::<(), protium::ProtiumError>(())
    /// ```
    ///
    /// [`write_column`]: ProtiumWriter::write_column
    pub fn write_columns<F>(&mut self, columns: Vec<(&str, F)>) -> Result<()>
    where
        F: FnOnce() -> Result<LogicalColumn> + Send,
    {
        let mut jobs = Vec::with_capacity(columns.len());
        let mut names = Vec::with_capacity(columns.len());
        for (name, data) in columns {
            let idx = self.unwritten_column(name)?;
            let encoder = match self.group_slot(idx) {
                Some(_) => None,
                None => Some(self.column_encoder(idx)),
            };
            jobs.push((encoder, data));
            names.push((name, idx));
        }
        let encode = |(encoder, data): (Option<ColumnEncoder<'_>>, F)| -> Result<_> {
            let data = data()?;
            let rows = data.row_count();
            let prepared = match encoder {
                Some(encoder) => {
                    let summary = encoder.summarize(&data);
                    Prepared::Encoded(encoder.encode_values(data)?, summary)
                }
                None => Prepared::ForGroup(data),
            };
            Ok((rows, prepared))
        };
        let encoded = parallel::map(jobs, self.threads, encode);
        let mut columns = Vec::with_capacity(names.len());
        for ((name, idx), result) in names.into_iter().zip(encoded) {
            let (rows, prepared) = result?;
            // A name may be in the list twice.
            self.unwritten_column(name)?;
            self.check_row_count(name, rows)?;
            match prepared {
                Prepared::Encoded(encoded, summary) => {
                    columns.push((name, idx, Some((encoded, summary))));
                }
                Prepared::ForGroup(data) => {
                    self.add_to_group(idx, data);
                    columns.push((name, idx, None));
                }
            }
        }
        // A group is written in the place of its last column.
        let mut groups = Vec::new();
        for group in self.take_complete_groups()? {
            let last = columns
                .iter()
                .rposition(|(_, i, _)| group.columns.contains(i));
            groups.push((last, group));
        }
        for (i, (name, idx, encoded)) in columns.into_iter().enumerate() {
            if let Some((encoded, summary)) = encoded {
                self.unwritten_column(name)?;
                self.append_column(idx, encoded, summary)?;
            } else if let Some(group) = groups.iter().position(|(last, _)| *last == Some(i)) {
                self.append_group(groups.swap_remove(group).1)?;
            }
        }
        Ok(())
    }

    /// The index of a column that the current stripe does not have yet.
    fn unwritten_column(&self, name: &str) -> Result<usize> {
        if self.finished {
            return Err(ProtiumError::Format("writer already finished".into()));
        }
        let idx = *self
            .column_index
            .get(name)
            .ok_or_else(|| ProtiumError::Schema {
                column: name.into(),
                reason: "column not in schema".into(),
            })?;
        let waiting = self
            .group_slot(idx)
            .is_some_and(|(group, slot)| self.groups[group].waiting[slot].is_some());
        if waiting || self.current_written[idx].is_some() {
            return Err(ProtiumError::Schema {
                column: name.into(),
                reason: "column written twice in the current stripe".into(),
            });
        }
        Ok(idx)
    }

    /// All columns of a stripe must have as many rows as the first.
    fn check_row_count(&mut self, name: &str, rows: usize) -> Result<()> {
        let expected = *self.current_row_count.get_or_insert(rows);
        if rows != expected {
            return Err(ProtiumError::Schema {
                column: name.into(),
                reason: format!("row count {rows} != first column's {expected} in this stripe"),
            });
        }
        Ok(())
    }

    fn column_encoder(&self, idx: usize) -> ColumnEncoder<'_> {
        ColumnEncoder {
            spec: &self.schema.columns[idx],
            pipelines: &self.pipelines[idx],
            stats: self.stats_enabled,
            filters: self.filters_enabled,
            bloom: self.bloom_columns[idx],
            page_rows: self.page_rows,
        }
    }

    fn append_column(
        &mut self,
        idx: usize,
        encoded: EncodedColumn,
        summary: ColumnSummary,
    ) -> Result<()> {
        let EncodedColumn { pages, leaves } = encoded;
        let parts = self
            .stored
            .write(&mut self.inner, self.body_start, &leaves)?;
        self.current_written[idx] = Some(summary.entry(pages, parts));
        Ok(())
    }

    /// The group of a column, and its place there.
    fn group_slot(&self, idx: usize) -> Option<(usize, usize)> {
        self.groups.iter().enumerate().find_map(|(group, g)| {
            let slot = g.columns.iter().position(|&column| column == idx)?;
            Some((group, slot))
        })
    }

    /// Keep a column until its group is complete.
    fn add_to_group(&mut self, idx: usize, data: LogicalColumn) {
        if let Some((group, slot)) = self.group_slot(idx) {
            self.groups[group].waiting[slot] = Some(data);
        }
    }

    /// Take the groups that have all their columns, and encode their distinct rows.
    fn take_complete_groups(&mut self) -> Result<Vec<CompleteGroup>> {
        let mut groups = Vec::new();
        for group in &mut self.groups {
            if group.waiting.iter().all(Option::is_some) {
                groups.push(CompleteGroup {
                    columns: group.columns.clone(),
                    data: group.waiting.iter_mut().filter_map(Option::take).collect(),
                    table: None,
                });
            }
        }
        if groups.is_empty() {
            return Ok(groups);
        }

        let all = groups.iter().flat_map(|group| &group.data).collect();
        let mut numbered = parallel::map(all, self.threads, number_values).into_iter();
        let numbered = groups.iter().map(|group| {
            let numbered = numbered.by_ref().take(group.columns.len());
            numbered.collect::<Vec<_>>()
        });
        let distinct = parallel::map(numbered.collect(), self.threads, |numbered| {
            let numbered: Option<Vec<_>> = numbered.iter().map(Option::as_deref).collect();
            distinct_rows(&numbered?)
        });

        // Encode the parts of all tables at once, so that no thread waits for a long
        // column.
        let mut jobs = Vec::new();
        for (group, distinct) in groups.iter().zip(&distinct) {
            if let Some(rows) = distinct {
                let columns = group.columns.iter().zip(&group.data);
                jobs.extend(
                    columns
                        .map(|(&idx, data)| TableJob::Column(self.column_encoder(idx), data, rows)),
                );
                jobs.push(TableJob::RowNumbers(rows, self.page_rows));
            }
        }
        let mut parts = parallel::map(jobs, self.threads, TableJob::run).into_iter();
        for (group, distinct) in groups.iter_mut().zip(&distinct) {
            let Some(rows) = distinct else { continue };
            let mut columns = Vec::with_capacity(group.columns.len());
            for part in parts.by_ref() {
                match part? {
                    TablePart::Column(encoded) => columns.push(encoded),
                    // The last part of a table.
                    TablePart::RowNumbers(encoding, row_numbers) => {
                        group.table = Some(GroupTable {
                            distinct: rows.first.len() as u64,
                            columns,
                            encoding,
                            row_numbers,
                        });
                        break;
                    }
                }
            }
        }
        Ok(groups)
    }

    /// Write a group as a table of its distinct rows if that is smaller, and as separate
    /// columns if not.
    fn append_group(&mut self, group: CompleteGroup) -> Result<()> {
        let CompleteGroup {
            columns,
            data,
            table,
        } = group;
        // Statistics and filters always describe the whole columns.
        let encoders = columns.iter().map(|&idx| self.column_encoder(idx));
        let summaries = parallel::map(
            encoders.zip(&data).collect(),
            self.threads,
            |(encoder, data)| encoder.summarize(data),
        );

        let separate = self.encode_separately(&columns, &data, table.as_ref())?;
        let encoded = match (separate, table) {
            (Some(separate), _) => separate,
            (None, Some(table)) => {
                let row_numbers = std::slice::from_ref(&table.row_numbers);
                let row_numbers =
                    self.stored
                        .write(&mut self.inner, self.body_start, row_numbers)?;
                let row_numbers = row_numbers.first().map(|parts| LeafParts::clone(parts));
                self.current_groups.push(GroupLocation {
                    columns: columns.clone(),
                    distinct: table.distinct,
                    row_numbers: row_numbers.unwrap_or_default(),
                    encoding: table.encoding,
                });
                table.columns
            }
            // Without a table the columns are always separate.
            (None, None) => Vec::new(),
        };
        for ((idx, encoded), summary) in columns.into_iter().zip(encoded).zip(summaries) {
            self.append_column(idx, encoded, summary)?;
        }
        Ok(())
    }

    /// Encode the columns of a group one by one, unless `table` is smaller. In that case
    /// this returns `None` as soon as the columns encoded so far need more bytes than the
    /// table, which is often after a few of them.
    fn encode_separately(
        &self,
        columns: &[usize],
        data: &[LogicalColumn],
        table: Option<&GroupTable>,
    ) -> Result<Option<Vec<EncodedColumn>>> {
        let mut order: Vec<usize> = (0..columns.len()).collect();
        let mut at_once = order.len();
        let mut limit = u64::MAX;
        if let Some(table) = table {
            // The columns that are large in the table reach the limit soonest.
            let sizes: Vec<usize> = table.columns.iter().map(EncodedColumn::len).collect();
            order.sort_by_key(|&column| Reverse(sizes[column]));
            at_once = self.threads;
            limit = self
                .stored
                .added_bytes(table.columns.iter().flat_map(|c| &c.leaves))
                + table.row_numbers.len() as u64
                + GROUP_OVERHEAD;
        }

        let mut encoded: Vec<Option<EncodedColumn>> = columns.iter().map(|_| None).collect();
        for some in order.chunks(at_once.max(1)) {
            let encoder = |&column: &usize| self.column_encoder(columns[column]);
            let jobs = some.iter().map(encoder).zip(some).collect();
            let results = parallel::map(jobs, self.threads, |(encoder, &column)| {
                encoder.encode_values(data[column].clone())
            });
            for (&column, result) in some.iter().zip(results) {
                encoded[column] = Some(result?);
            }
            let leaves = encoded.iter().flatten().flat_map(|column| &column.leaves);
            if self.stored.added_bytes(leaves) > limit {
                return Ok(None);
            }
        }
        Ok(encoded.into_iter().collect())
    }

    /// Close the current stripe and start a new one. All columns must have
    /// been written in the current stripe. After this call the writer
    /// accepts `write_column` again for the next stripe.
    pub fn finish_stripe(&mut self) -> Result<()> {
        if self.finished {
            return Err(ProtiumError::Format("writer already finished".into()));
        }
        for (i, loc) in self.current_written.iter().enumerate() {
            let waiting = self
                .group_slot(i)
                .is_some_and(|(group, slot)| self.groups[group].waiting[slot].is_some());
            if loc.is_none() && !waiting {
                return Err(ProtiumError::Schema {
                    column: self.schema.columns[i].name.clone(),
                    reason: "column missing from current stripe".into(),
                });
            }
        }
        let row_count = self.current_row_count.unwrap_or(0) as u64;
        // All entries are Some — verified by the loop above.
        let columns: Vec<ColumnEntry> = self
            .current_written
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        self.stripes.push(StripeIndex {
            row_count,
            columns,
            groups: std::mem::take(&mut self.current_groups),
        });
        self.current_row_count = None;
        Ok(())
    }

    /// Finalize. If there is an in-progress stripe (at least one column
    /// written since the last boundary) it is finalized first.
    pub fn finish(mut self) -> Result<W> {
        let mut waiting = self.groups.iter().flat_map(|group| &group.waiting);
        let has_in_progress = self.current_written.iter().any(|w| w.is_some())
            || waiting.any(|column| column.is_some());
        if has_in_progress || self.stripes.is_empty() {
            self.finish_stripe()?;
        }

        let stripes = std::mem::take(&mut self.stripes);
        if stripes.iter().any(|stripe| !stripe.groups.is_empty()) {
            self.end_magic[FLAGS_AT] |= FLAG_COLUMN_GROUPS;
            let end = self.inner.stream_position()?;
            self.inner.seek(SeekFrom::Start(FLAGS_AT as u64))?;
            self.inner.write_all(&self.end_magic[FLAGS_AT..])?;
            self.inner.seek(SeekFrom::Start(end))?;
        }
        write_tail(
            &mut self.inner,
            self.body_start,
            &stripes,
            WRITER,
            self.page_rows,
            self.schema_crc32c,
            &self.end_magic,
        )?;
        self.finished = true;
        Ok(self.inner)
    }
}
