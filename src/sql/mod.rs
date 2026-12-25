//! DataFusion SQL query support for `.protium` files.
//!
//! This module exposes [`crate::sql::ProtiumTableProvider`], which implements
//! DataFusion's `TableProvider` trait so that `.protium` files can be
//! registered with a `SessionContext` and queried via SQL.
//!
//! # Feature gate
//!
//! This module is only compiled when the `datafusion` Cargo feature is
//! enabled. The feature transitively enables the `arrow` feature.
//!
//! # Example
//!
//! ```rust,no_run
//! # #[cfg(feature = "datafusion")]
//! # async fn example() -> datafusion::error::Result<()> {
//! use datafusion::prelude::*;
//! use protium::sql::ProtiumTableProvider;
//!
//! let provider = ProtiumTableProvider::try_new("data.protium").unwrap();
//! let ctx = SessionContext::new();
//! ctx.register_table("my_table", std::sync::Arc::new(provider))?;
//! let df = ctx.sql("SELECT count(*) FROM my_table").await?;
//! df.show().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Projection pushdown
//!
//! When DataFusion requests a column subset, [`crate::sql::ProtiumTableProvider`]
//! passes the projection down to the underlying `ProtiumExec`, which
//! reads only the requested columns from disk — Protium's existing
//! column-pruning machinery handles the byte-level work.
//!
//! # Filter pushdown
//!
//! All filters are reported as `TableProviderFilterPushDown::Inexact`.
//! DataFusion applies every filter in memory after the scan to guarantee
//! correctness.
//!
//! Additionally, the min/max statistics embedded in the `.protium` footer (per
//! stripe per physical column) are used to **prune entire stripes** at scan
//! time via DataFusion's `PruningPredicate` machinery.  Stripes that are
//! proven to contain no matching rows are skipped without reading their body
//! bytes, yielding a near-instant result when all stripes are prunable.
//!
//! In the other stripes, the columns that the filters need are read first, the
//! smallest before the others.  Pages where no row matches are left out when further
//! columns are read, so a query for a few rows decodes little more than its filter
//! columns.  `EXPLAIN ANALYZE` shows how many stripes and pages were left out.
//!
//! # Async I/O
//!
//! DataFusion's `execute` method is called from an async context but
//! Protium I/O is synchronous. We use `tokio::task::block_in_place` inside
//! `ProtiumExec::execute` to avoid blocking the Tokio thread pool.
//!
//! [`TableProvider`]: ::datafusion::catalog::TableProvider
//! [`SessionContext`]: ::datafusion::prelude::SessionContext
//! [`PruningPredicate`]: ::datafusion::physical_optimizer::pruning::PruningPredicate

pub mod exec;
mod filter;
pub mod pruning;

pub use exec::ProtiumExec;
pub use pruning::ProtiumPruningStatistics;

use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ::async_trait::async_trait;
use ::datafusion::catalog::{Session, TableProvider};
use ::datafusion::common::stats::Precision;
use ::datafusion::common::{ColumnStatistics, DFSchema, Statistics};
use ::datafusion::datasource::TableType;
use ::datafusion::error::{DataFusionError, Result as DfResult};
use ::datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
use ::datafusion::physical_expr::create_physical_expr;
use ::datafusion::physical_optimizer::pruning::PruningPredicate;
use ::datafusion::physical_plan::ExecutionPlan;
use arrow::datatypes::{DataType, SchemaRef};

use crate::arrow::{decode_dictionaries, schema_to_arrow};
use crate::core::file::FileMetadata;
use crate::core::registry::CoderRegistry;
use crate::core::schema::Schema as ProtiumSchema;
use crate::sql::filter::Condition;
use crate::sql::pruning::{ColumnCache, min_max_to_scalar};

/// DataFusion [`TableProvider`] for a `.protium` file.
///
/// Created with [`ProtiumTableProvider::try_new`]. The file is opened once at
/// construction time to read the schema, the stripe count and the total row count.
/// Statistics and filters of a column are read when a query first needs them, and
/// the data when it is executed.
///
/// Register with [`SessionContext::register_table`] and query via SQL.
///
/// [`TableProvider`]: ::datafusion::catalog::TableProvider
/// [`SessionContext::register_table`]: ::datafusion::prelude::SessionContext::register_table
#[derive(Debug)]
pub struct ProtiumTableProvider {
    /// Path to the `.protium` file.
    path: PathBuf,
    /// Arrow schema derived from the Protium schema (all columns).
    arrow_schema: SchemaRef,
    /// Parsed header and footer, shared with every partition of every scan.
    metadata: FileMetadata,
    /// Number of stripes in the file.
    stripe_count: usize,
    /// Total row count across all stripes.
    total_rows: u64,
    /// Per-stripe row counts (needed by `ProtiumExec` for zero-column projections
    /// and for `PruningStatistics::row_counts`).
    stripe_row_counts: Vec<u64>,
    /// The statistics and filters of the columns, per stripe.
    /// Used in `scan()` to evaluate `PruningPredicate`s before constructing
    /// `ProtiumExec`, allowing us to skip stripes with no matching rows.
    pruning_stats: ProtiumPruningStatistics,
    /// See [`file_statistics`](Self::file_statistics).
    file_statistics: OnceLock<Statistics>,
}

impl ProtiumTableProvider {
    /// Open a `.protium` file and extract its schema + stripe metadata.
    ///
    /// The file is closed after reading the header/footer — body data is not
    /// loaded until [`scan`] is called.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::ProtiumError`] if the file cannot be opened or
    /// if its schema is not representable as an Arrow schema.
    ///
    /// [`scan`]: ProtiumTableProvider::scan
    pub fn try_new(path: impl Into<PathBuf>) -> crate::Result<Self> {
        use std::fs::File;

        let path: PathBuf = path.into();
        let file = File::open(&path).map_err(|e| {
            crate::ProtiumError::Format(format!(
                "ProtiumTableProvider: cannot open {}: {e}",
                path.display()
            ))
        })?;

        let registry = CoderRegistry::default();
        let reader = crate::ProtiumReader::new(file, &registry)?;
        Self::from_reader(path, reader)
    }

    /// Open a catalog-mode `.protium` file with a schema resolver.
    ///
    /// The resolver is called with the BLAKE3 hash stored in the file header to
    /// look up the schema from the caller's catalog directory.  For self-contained
    /// files the resolver is ignored.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::ProtiumError`] if the file cannot be opened, the hash
    /// is not found by the resolver, or the schema cannot be represented as an
    /// Arrow schema.
    pub fn try_new_with_catalog(
        path: impl Into<PathBuf>,
        resolver: impl Fn(&blake3::Hash) -> crate::Result<crate::core::schema::Schema> + 'static,
    ) -> crate::Result<Self> {
        use std::fs::File;

        let path: PathBuf = path.into();
        let file = File::open(&path).map_err(|e| {
            crate::ProtiumError::Format(format!(
                "ProtiumTableProvider: cannot open {}: {e}",
                path.display()
            ))
        })?;

        let registry = CoderRegistry::default();
        let reader = crate::ProtiumReader::new_with_resolver(file, &registry, resolver)?;
        Self::from_reader(path, reader)
    }

    /// Shared initialization from an already-opened `ProtiumReader`.
    fn from_reader(
        path: PathBuf,
        reader: crate::ProtiumReader<std::fs::File>,
    ) -> crate::Result<Self> {
        let metadata = reader.metadata();
        let protium_schema = metadata.schema();
        let stripe_count = reader.stripe_count();
        let total_rows = reader.row_count();
        let stripe_row_counts = reader.stripe_row_counts();
        // Many DataFusion functions (`abs`, `median`, unary minus) do not accept
        // dictionaries of numbers. Dictionaries of strings speed up GROUP BY. Arrow
        // cannot mark a dictionary as one of UUIDs.
        let arrow_schema = Arc::new(decode_dictionaries(&schema_to_arrow(protium_schema), |t| {
            t.is_primitive() || matches!(t, DataType::FixedSizeBinary(_))
        }));

        let columns = protium_schema.columns.iter();
        let pruning_stats = ProtiumPruningStatistics {
            stripe_count,
            stripe_row_counts: stripe_row_counts.clone(),
            column_types: columns
                .map(|column| (column.name.clone(), column.logical_type.clone()))
                .collect(),
            stats: ColumnCache::new(path.clone(), metadata.clone()),
            filters: ColumnCache::new(path.clone(), metadata.clone()),
        };

        Ok(Self {
            path,
            arrow_schema,
            metadata,
            stripe_count,
            total_rows,
            stripe_row_counts,
            pruning_stats,
            file_statistics: OnceLock::new(),
        })
    }

    /// Statistics where only `columns` are known. The size is the encoded size of these
    /// columns. DataFusion uses it to estimate costs, so it need not be the size in
    /// memory.
    fn statistics_of(&self, columns: impl Iterator<Item = usize>) -> Statistics {
        let schema = self.metadata.schema();
        let mut column_statistics = vec![ColumnStatistics::new_unknown(); schema.columns.len()];
        let mut names = Vec::new();
        for column in columns {
            let spec = &schema.columns[column];
            let stats = self.pruning_stats.column_stats(&spec.name);
            column_statistics[column] = build_column_statistics(
                &spec.name,
                &spec.logical_type,
                stats.as_deref(),
                self.stripe_count,
            );
            names.push(spec.name.as_str());
        }
        let bytes = || -> crate::Result<u64> {
            let file = std::fs::File::open(&self.path)?;
            let mut reader = crate::ProtiumReader::from_metadata(file, self.metadata.clone())?;
            let sizes = names.iter().map(|name| reader.column_bytes(name));
            let columns: u64 = sizes.sum::<crate::Result<u64>>()?;
            Ok(columns + reader.group_bytes())
        };
        Statistics {
            num_rows: Precision::Exact(self.total_rows as usize),
            total_byte_size: bytes().map_or(Precision::Absent, |b| Precision::Exact(b as usize)),
            column_statistics,
        }
    }

    /// Conditions on small columns first: if they rule out pages, less of the large ones
    /// needs to be read.
    fn in_best_order(&self, mut conditions: Vec<Condition>) -> Vec<Condition> {
        // Without columns, there is nothing to read before the condition is checked.
        conditions.retain(|condition| !condition.columns().is_empty());
        if conditions.len() > 1
            && let Ok(file) = std::fs::File::open(&self.path)
            && let Ok(mut reader) = crate::ProtiumReader::from_metadata(file, self.metadata.clone())
        {
            conditions.sort_by_cached_key(|condition| {
                let names = condition.columns().iter();
                let names = names.map(|&column| &self.metadata.schema().columns[column].name);
                let sizes = names.map(|name| reader.column_bytes(name).unwrap_or(u64::MAX));
                sizes.fold(0, u64::saturating_add)
            });
        }
        conditions
    }

    /// The Protium schema as read from the `.protium` file header.
    pub fn protium_schema(&self) -> &ProtiumSchema {
        self.metadata.schema()
    }

    /// The Arrow schema (all columns, pre-computed at open time).
    pub fn arrow_schema(&self) -> &SchemaRef {
        &self.arrow_schema
    }

    /// The stripe-level pruning statistics.
    ///
    /// Exposed for testing and tooling that wants to inspect stats directly.
    pub fn pruning_stats(&self) -> &ProtiumPruningStatistics {
        &self.pruning_stats
    }

    /// Total row count across all stripes.
    pub fn total_rows(&self) -> u64 {
        self.total_rows
    }

    /// Number of stripes (partitions) in the file.
    pub fn stripe_count(&self) -> usize {
        self.stripe_count
    }

    /// DataFusion [`Statistics`] of all columns.
    ///
    /// Exposed for testing and tooling that wants to inspect statistics directly.
    pub fn file_statistics(&self) -> &Statistics {
        self.file_statistics
            .get_or_init(|| self.statistics_of(0..self.metadata.schema().columns.len()))
    }
}

#[async_trait]
impl TableProvider for ProtiumTableProvider {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.arrow_schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    /// Create a scan plan for this table.
    ///
    /// - `projection`: column indices to include (None = all columns).
    /// - `filters`: filter expressions. We report `Inexact` for all of them
    ///   so DataFusion re-applies them after the scan. **Additionally**, we use
    ///   DataFusion's `PruningPredicate` machinery to skip entire stripes whose
    ///   min/max statistics prove no rows can match the predicate.
    /// - `limit`: optional row limit to push down.
    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&Vec<usize>>,
        filters: &[Expr],
        limit: Option<usize>,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        // Validate projection indices.
        if let Some(proj) = projection {
            let ncols = self.arrow_schema.fields().len();
            for &idx in proj {
                if idx >= ncols {
                    return Err(DataFusionError::Plan(format!(
                        "ProtiumTableProvider: projection index {idx} out of range \
                         (schema has {ncols} columns)"
                    )));
                }
            }
        }

        // ----------------------------------------------------------------
        // Stripe-level predicate pruning
        // ----------------------------------------------------------------
        // Build a keep-mask over stripes using min/max statistics. We start
        // with all stripes kept, then AND in each filter's pruning result.
        // If PruningPredicate construction or evaluation fails for any filter
        // we conservatively keep all stripes (never drops rows incorrectly).
        let mut keep: Vec<bool> = vec![true; self.stripe_count.max(1)];
        let mut conditions = Vec::new();

        if self.stripe_count > 0 && !filters.is_empty() {
            // Build a DFSchema from the Arrow schema (unqualified, no table alias).
            if let Ok(df_schema) = DFSchema::try_from(self.arrow_schema.as_ref().clone()) {
                let execution_props = state.execution_props();
                for filter in filters {
                    // Convert the logical Expr to a PhysicalExpr.
                    let phys_expr = match create_physical_expr(filter, &df_schema, execution_props)
                    {
                        Ok(e) => e,
                        Err(_) => continue, // unsupported expr — keep all
                    };
                    conditions.extend(Condition::new(Arc::clone(&phys_expr), &self.arrow_schema));
                    // Build and evaluate the PruningPredicate.
                    let pp = match PruningPredicate::try_new(
                        phys_expr,
                        Arc::clone(&self.arrow_schema),
                    ) {
                        Ok(pp) => pp,
                        Err(_) => continue, // can't build — keep all
                    };
                    match pp.prune(&self.pruning_stats) {
                        Ok(stripe_keep) => {
                            for (i, k) in stripe_keep.iter().enumerate() {
                                if !k {
                                    keep[i] = false;
                                }
                            }
                        }
                        Err(_) => {
                            // Evaluation failed — conservatively keep all stripes.
                        }
                    }
                }
            }
        }

        let keep_stripes: Vec<usize> = keep
            .iter()
            .enumerate()
            .filter(|(_, k)| **k)
            .map(|(i, _)| i)
            .collect();

        // Only the statistics of the columns that the query needs are read.
        let statistics = match projection {
            Some(columns) => self.statistics_of(columns.iter().copied()),
            None => self.file_statistics().clone(),
        };
        let exec = ProtiumExec::new(
            self.path.clone(),
            Arc::clone(&self.arrow_schema),
            projection.cloned(),
            limit,
            self.stripe_count,
            self.stripe_row_counts.clone(),
            Some(keep_stripes),
            self.metadata.clone(),
            statistics,
        )
        .with_conditions(self.in_best_order(conditions));

        Ok(Arc::new(exec))
    }

    /// Report filter pushdown support.
    ///
    /// We return [`Inexact`] for every filter: DataFusion will pass them to
    /// `scan()` and then re-evaluate them in memory. This is always safe —
    /// no rows are ever silently dropped. `Exact` would be wrong: statistics
    /// rule out whole stripes, and the others can hold rows that do not match.
    ///
    /// [`Inexact`]: TableProviderFilterPushDown::Inexact
    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DfResult<Vec<TableProviderFilterPushDown>> {
        Ok(filters
            .iter()
            .map(|_| TableProviderFilterPushDown::Inexact)
            .collect())
    }

    /// Return the statistics of all columns.
    ///
    /// - `num_rows`: `Exact` — sum of per-stripe row counts from the footer.
    /// - `total_byte_size`: `Exact` — total on-disk encoded (compressed) size
    ///   across all columns and stripes.  This is the compressed size; DataFusion
    ///   uses it for cost estimation only, so the approximation is acceptable.
    /// - Per-column `min_value` / `max_value`: `Exact` when all stripes have
    ///   stats for that column; `Absent` if any stripe is missing stats.
    /// - Per-column `null_count`: same rule as min/max.
    /// - `distinct_count` and `sum_value`: always `Absent` (not tracked).
    fn statistics(&self) -> Option<Statistics> {
        Some(self.file_statistics().clone())
    }
}

// ---------------------------------------------------------------------------
// Statistics helper
// ---------------------------------------------------------------------------

/// Aggregate per-stripe physical-leaf stats for one logical column into a
/// single DataFusion [`ColumnStatistics`].
///
/// Rules (all-or-nothing):
/// - If **every** stripe has stats for the relevant leaf → `Exact`.
/// - If **any** stripe is missing stats (or the column type is unsupported
///   for min/max, e.g. Struct/List/Map) → `Absent`.
///
/// This is conservative: partial stats are worse than no stats for the
/// DataFusion planner (it might make wrong cost-model assumptions).
fn build_column_statistics(
    col_name: &str,
    logical_type: &crate::LogicalType,
    per_stripe: Option<&Vec<Vec<crate::PhysicalColumnStats>>>,
    stripe_count: usize,
) -> ColumnStatistics {
    use crate::core::schema::LogicalType;
    use datafusion::common::ScalarValue;

    // Determine which physical leaf holds meaningful min/max data.
    // This is `LeafSelection::leaf_indices` in `pruning.rs` without dictionaries:
    // they may hold values that no row uses, so their bounds are not exact.
    let (data_leaf_idx, null_count_leaf_idx): (usize, Option<usize>) = match logical_type {
        LogicalType::Primitive { .. } | LogicalType::Bool => (0, None),
        LogicalType::Utf8 | LogicalType::Binary => (1, None),
        LogicalType::Nullable { inner } => match inner.as_ref() {
            LogicalType::Primitive { .. } | LogicalType::Bool => (1, Some(0)),
            LogicalType::Utf8 | LogicalType::Binary => (2, Some(0)),
            LogicalType::Date { .. }
            | LogicalType::Datetime { .. }
            | LogicalType::Time { .. }
            | LogicalType::Duration { .. } => (1, Some(0)),
            LogicalType::Decimal128 { .. } | LogicalType::Decimal256 { .. } | LogicalType::Uuid => {
                (1, Some(0))
            }
            _ => return ColumnStatistics::new_unknown(),
        },
        LogicalType::Date { .. }
        | LogicalType::Datetime { .. }
        | LogicalType::Time { .. }
        | LogicalType::Duration { .. } => (0, None),
        LogicalType::Decimal128 { .. } | LogicalType::Decimal256 { .. } | LogicalType::Uuid => {
            (0, None)
        }
        _ => return ColumnStatistics::new_unknown(),
    };

    let per_stripe = match per_stripe {
        Some(s) => s,
        None => return ColumnStatistics::new_unknown(),
    };

    // Degenerate: no stripes (empty file).
    if stripe_count == 0 {
        return ColumnStatistics::new_unknown();
    }

    // Collect per-stripe scalars — bail out on any missing value.
    let mut min_scalar: Option<ScalarValue> = None;
    let mut max_scalar: Option<ScalarValue> = None;
    let mut total_null_count: u64 = 0;
    let mut null_count_valid = null_count_leaf_idx.is_some();

    for (stripe_idx, stripe_leaves) in per_stripe.iter().enumerate() {
        let data_leaf = match stripe_leaves.get(data_leaf_idx) {
            Some(l) => l,
            None => {
                // This stripe is missing the leaf entirely — stats are absent.
                let _ = col_name; // suppress unused-var hint in release
                let _ = stripe_idx;
                return ColumnStatistics::new_unknown();
            }
        };

        // Min value for this stripe.
        match data_leaf.exact_min() {
            None => return ColumnStatistics::new_unknown(),
            Some(mmv) => {
                let sv = match min_max_to_scalar(mmv) {
                    Some(sv) => sv,
                    None => return ColumnStatistics::new_unknown(),
                };
                min_scalar = Some(match min_scalar {
                    None => sv.clone(),
                    Some(existing) => scalar_min(existing, sv),
                });
            }
        }

        // Max value for this stripe.
        match data_leaf.exact_max() {
            None => return ColumnStatistics::new_unknown(),
            Some(mmv) => {
                let sv = match min_max_to_scalar(mmv) {
                    Some(sv) => sv,
                    None => return ColumnStatistics::new_unknown(),
                };
                max_scalar = Some(match max_scalar {
                    None => sv.clone(),
                    Some(existing) => scalar_max(existing, sv),
                });
            }
        }

        // Null count.
        if null_count_valid && let Some(nc_idx) = null_count_leaf_idx {
            match stripe_leaves.get(nc_idx).and_then(|l| l.null_count) {
                Some(nc) => total_null_count += nc,
                None => null_count_valid = false,
            }
        }
    }

    let min_value = min_scalar
        .map(Precision::Exact)
        .unwrap_or(Precision::Absent);
    let max_value = max_scalar
        .map(Precision::Exact)
        .unwrap_or(Precision::Absent);
    let null_count = if null_count_valid && null_count_leaf_idx.is_some() {
        Precision::Exact(total_null_count as usize)
    } else {
        Precision::Absent
    };

    ColumnStatistics {
        null_count,
        max_value,
        min_value,
        sum_value: Precision::Absent,
        distinct_count: Precision::Absent,
    }
}

/// Return the lex-min of two [`datafusion::common::ScalarValue`]s.
///
/// If the comparison fails (type mismatch), returns `a` conservatively.
fn scalar_min(
    a: datafusion::common::ScalarValue,
    b: datafusion::common::ScalarValue,
) -> datafusion::common::ScalarValue {
    match a.partial_cmp(&b) {
        Some(std::cmp::Ordering::Greater) => b,
        _ => a,
    }
}

/// Return the lex-max of two [`datafusion::common::ScalarValue`]s.
///
/// If the comparison fails (type mismatch), returns `a` conservatively.
fn scalar_max(
    a: datafusion::common::ScalarValue,
    b: datafusion::common::ScalarValue,
) -> datafusion::common::ScalarValue {
    match a.partial_cmp(&b) {
        Some(std::cmp::Ordering::Less) => b,
        _ => a,
    }
}
