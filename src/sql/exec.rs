//! Custom [`ExecutionPlan`] that scans a `.protium` file stripe by stripe.
//!
//! Each stripe is exposed as a separate partition so DataFusion can (in
//! principle) schedule them in parallel. Because Protium I/O is currently
//! synchronous, we wrap the blocking read inside
//! `tokio::task::block_in_place` when executing.
//!
//! ## Projection pushdown
//!
//! When DataFusion supplies a `projection` (a list of column indices from the
//! full schema), only those columns are read from disk — Protium's existing
//! column-pruning machinery handles the rest.
//!
//! ## Zero-column projection
//!
//! DataFusion sometimes requests a zero-column projection (e.g., for
//! `COUNT(*)`). In this case we build a zero-column `RecordBatch` with an
//! explicit row count taken from the pre-computed per-stripe row counts.

use std::any::Any;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use ::datafusion::common::Statistics;
use ::datafusion::error::Result as DfResult;
use ::datafusion::execution::TaskContext;
use ::datafusion::physical_expr::{EquivalenceProperties, Partitioning};
use ::datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use ::datafusion::physical_plan::memory::MemoryStream;
use ::datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder, MetricsSet};
use ::datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, SendableRecordBatchStream,
};
use arrow::datatypes::SchemaRef;

use super::filter::{Condition, read_matches};
use crate::arrow::read_batches;
use crate::core::file::{FileMetadata, ProtiumReader};

/// Custom [`ExecutionPlan`] that reads one Protium stripe per partition.
///
/// Each call to [`execute`](ProtiumExec::execute) (with `partition = stripe_idx`)
/// opens a file handle, reads only the requested columns for that stripe, and
/// returns a single-batch [`SendableRecordBatchStream`].
///
/// File I/O is synchronous; we use [`tokio::task::block_in_place`] to avoid
/// blocking the Tokio executor.
///
/// # Stripe pruning
///
/// When `keep_stripes` is `Some(indices)`, partitions whose stripe index is
/// not in `keep_stripes` return an **empty** `RecordBatch` immediately,
/// skipping all disk I/O for that stripe.  Partitioning is unchanged (still
/// `stripe_count` partitions) so DataFusion's scheduler remains consistent;
/// pruned partitions just emit zero rows very quickly.
#[derive(Debug, Clone)]
pub struct ProtiumExec {
    /// Path to the `.protium` file.
    pub(crate) path: PathBuf,
    /// Arrow schema for the *projected* output (subset of full schema).
    pub(crate) projected_schema: SchemaRef,
    /// `None` = all columns; `Some(indices)` = only these, in order.
    pub(crate) projection: Option<Vec<usize>>,
    /// Optional row limit pushed down from the query planner.
    pub(crate) limit: Option<usize>,
    /// Total number of stripes in the file (= number of partitions).
    pub(crate) stripe_count: usize,
    /// Per-stripe row counts — used to build zero-column batches for COUNT(*).
    pub(crate) stripe_row_counts: Vec<u64>,
    /// Stripe indices that survived predicate pruning.
    ///
    /// `None` means "keep all stripes" (no pruning applied or no filters
    /// provided).  `Some(indices)` lists stripe indices to actually read;
    /// any partition not in this set returns an empty batch immediately.
    pub(crate) keep_stripes: Option<Vec<usize>>,
    /// Header and footer parsed once by `ProtiumTableProvider` and shared by
    /// every partition. Parsing them per partition would make a scan quadratic
    /// in the stripe count, since the footer covers all stripes. It also means
    /// catalog-mode files need no catalog directory at read time.
    pub(crate) metadata: FileMetadata,
    /// Cached plan properties (partitioning, emission type, boundedness).
    pub(crate) properties: PlanProperties,
    /// File-wide statistics propagated from [`crate::sql::ProtiumTableProvider`].
    ///
    /// Projected via `Statistics::project` when a projection is active so
    /// DataFusion receives per-column stats in the projected order.
    pub(crate) protium_statistics: Statistics,
    /// Arrow schema of all columns in the file.
    full_schema: SchemaRef,
    /// Pages where no row meets these are left out.
    conditions: Vec<Condition>,
    metrics: ExecutionPlanMetricsSet,
}

impl ProtiumExec {
    /// Build a new `ProtiumExec`.
    ///
    /// `full_schema` is the Arrow schema for *all* columns in the file.
    /// `projection` narrows which columns are emitted (indices into `full_schema`).
    /// `stripe_row_counts` holds the row count for each stripe; must have length
    /// equal to `stripe_count`.
    /// `keep_stripes` is the set of stripe indices that survived predicate
    /// pruning; `None` means keep all stripes.
    /// `metadata` is the parsed header and footer of the file at `path`.
    /// `protium_statistics` is the file-wide statistics pre-computed by
    /// `ProtiumTableProvider`; projected as needed.
    // Each argument is a distinct piece of state needed by the plan node;
    // introducing a builder struct would add indirection without simplifying
    // call sites — the caller (ProtiumTableProvider::scan) has all pieces at hand.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        path: PathBuf,
        full_schema: SchemaRef,
        projection: Option<Vec<usize>>,
        limit: Option<usize>,
        stripe_count: usize,
        stripe_row_counts: Vec<u64>,
        keep_stripes: Option<Vec<usize>>,
        metadata: FileMetadata,
        protium_statistics: Statistics,
    ) -> Self {
        let projected_schema: SchemaRef = match &projection {
            None => Arc::clone(&full_schema),
            Some(indices) => {
                let fields: Vec<_> = indices
                    .iter()
                    .map(|&i| full_schema.field(i).clone())
                    .collect();
                Arc::new(arrow::datatypes::Schema::new(fields))
            }
        };

        // Project the file-wide statistics to match the output schema.
        let projected_statistics = protium_statistics.clone().project(projection.as_ref());

        let eq_props = EquivalenceProperties::new(Arc::clone(&projected_schema));
        // Use at least 1 partition even if the file has 0 stripes (degenerate case).
        let partitioning = Partitioning::UnknownPartitioning(stripe_count.max(1));
        let plan_props = PlanProperties::new(
            eq_props,
            partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        );

        Self {
            path,
            projected_schema,
            projection,
            limit,
            stripe_count,
            stripe_row_counts,
            keep_stripes,
            metadata,
            properties: plan_props,
            protium_statistics: projected_statistics,
            full_schema,
            conditions: Vec::new(),
            metrics: ExecutionPlanMetricsSet::new(),
        }
    }

    /// Leave out pages where no row meets all of these conditions, which are checked in this
    /// order. The rows of other pages can be left out too.
    pub(super) fn with_conditions(mut self, conditions: Vec<Condition>) -> Self {
        if !conditions.is_empty() {
            // The statistics also describe the rows that are left out.
            self.protium_statistics = self.protium_statistics.to_inexact();
        }
        self.conditions = conditions;
        self
    }

    /// The stripe-level pruning mask set at scan time.
    ///
    /// `None` = all stripes are kept.  `Some(indices)` = only these stripe
    /// indices will be actually read; others return empty batches immediately.
    ///
    /// Exposed for testing and observability (e.g., asserting pruning
    /// effectiveness in integration tests).
    pub fn keep_stripes(&self) -> Option<&[usize]> {
        self.keep_stripes.as_deref()
    }
}

impl DisplayAs for ProtiumExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "ProtiumExec: path={}, stripes={}, projection={:?}, limit={:?}",
            self.path.display(),
            self.stripe_count,
            self.projection,
            self.limit,
        )
    }
}

impl ExecutionPlan for ProtiumExec {
    fn name(&self) -> &str {
        "ProtiumExec"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn properties(&self) -> &PlanProperties {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        // Leaf node — no children.
        vec![]
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(::datafusion::error::DataFusionError::Internal(
                "ProtiumExec has no children".into(),
            ))
        }
    }

    /// Return the file-wide statistics projected to match the output schema.
    ///
    /// DataFusion uses these to optimize aggregate queries: an `Exact` row
    /// count lets the planner constant-fold `COUNT(*)` without scanning data;
    /// exact per-column `min`/`max` values enable metadata-only `MIN(col)` /
    /// `MAX(col)` results.
    fn statistics(&self) -> DfResult<Statistics> {
        Ok(self.protium_statistics.clone())
    }

    /// `output_rows`, and how many stripes and pages were left out because of a filter.
    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    /// Execute a single partition (= one Protium stripe).
    ///
    /// Protium I/O is synchronous. We use `tokio::task::block_in_place` to
    /// avoid blocking the Tokio executor thread. The resulting `RecordBatch`
    /// is wrapped into a `MemoryStream` (one batch per partition).
    ///
    /// If `keep_stripes` was set and `partition` is not in the keep list,
    /// returns an **empty** `RecordBatch` immediately (no disk I/O).
    fn execute(
        &self,
        partition: usize,
        _context: Arc<TaskContext>,
    ) -> DfResult<SendableRecordBatchStream> {
        if partition >= self.stripe_count.max(1) {
            return Err(::datafusion::error::DataFusionError::Internal(format!(
                "ProtiumExec: partition {partition} out of range (stripe_count={})",
                self.stripe_count
            )));
        }

        let projected_schema = Arc::clone(&self.projected_schema);

        // If stripe-level pruning is active, check whether this partition was
        // kept. If not, emit an empty batch immediately — no disk I/O needed.
        if let Some(ref keep) = self.keep_stripes
            && !keep.contains(&partition)
        {
            let empty_batch = arrow::record_batch::RecordBatch::try_new_with_options(
                Arc::clone(&projected_schema),
                // One null-array per projected column, length 0.
                (0..projected_schema.fields().len())
                    .map(|i| arrow::array::new_empty_array(projected_schema.field(i).data_type()))
                    .collect(),
                &arrow::record_batch::RecordBatchOptions::new().with_row_count(Some(0)),
            )
            .map_err(|e| {
                ::datafusion::error::DataFusionError::Internal(format!(
                    "ProtiumExec: empty batch for pruned partition {partition}: {e}"
                ))
            })?;
            MetricBuilder::new(&self.metrics)
                .counter("stripes_skipped", partition)
                .add(1);
            let stream =
                MemoryStream::try_new(vec![empty_batch], Arc::clone(&projected_schema), None)?;
            return Ok(Box::pin(stream));
        }

        let columns = match &self.projection {
            None => (0..self.metadata.schema().columns.len()).collect(),
            Some(projection) => projection.clone(),
        };
        // With a limit, only the first rows of a stripe are needed.
        let (before, others) = self.stripe_row_counts.split_at(partition);
        let start: u64 = before.iter().sum();
        let count = others.first().copied().unwrap_or(0);
        let rows = start..start + self.limit.map_or(count, |limit| count.min(limit as u64));

        // The errors of `File` do not say which file it is.
        let open = || {
            File::open(&self.path)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())))
        };
        let external = |e| ::datafusion::error::DataFusionError::External(Box::new(e));
        // Run the synchronous Protium I/O on a blocking thread to avoid
        // starving the async executor.
        let batches = tokio::task::block_in_place(|| {
            // The limit does not count rows that a filter removes later.
            if !self.conditions.is_empty() && partition < self.stripe_count {
                let file = open().map_err(|e| external(e.into()))?;
                let mut reader =
                    ProtiumReader::from_metadata(file, self.metadata.clone()).map_err(external)?;
                let (batch, skipped) = read_matches(
                    &mut reader,
                    partition,
                    &self.conditions,
                    &self.full_schema,
                    &columns,
                    &projected_schema,
                )?;
                MetricBuilder::new(&self.metrics)
                    .counter("pages_skipped", partition)
                    .add(skipped);
                return Ok(vec![batch]);
            }
            read_batches(
                &self.metadata,
                open,
                &columns,
                &[rows],
                &projected_schema,
                1,
            )
            .map_err(external)
        })?;
        MetricBuilder::new(&self.metrics)
            .output_rows(partition)
            .add(batches.iter().map(|batch| batch.num_rows()).sum());

        let stream = MemoryStream::try_new(batches, Arc::clone(&projected_schema), None)?;
        Ok(Box::pin(stream))
    }
}
