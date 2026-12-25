//! The scan of a `.protium` file as a DataFusion [`ExecutionPlan`].
//!
//! The stripes are divided among a few partitions, not more than the session wants, and
//! every partition reads its stripes one after the other: the next one when the batch of the
//! one before has been taken. So the number of threads and the memory do not depend on how
//! many stripes a file has, and a query with a limit stops early.

use std::any::Any;
use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use ::datafusion::common::Statistics;
use ::datafusion::error::{DataFusionError, Result as DfResult};
use ::datafusion::execution::{RecordBatchStream, TaskContext};
use ::datafusion::physical_expr::{EquivalenceProperties, Partitioning};
use ::datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use ::datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use ::datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, SendableRecordBatchStream,
};
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use futures_core::Stream;

use super::filter::{Condition, read_matches};
use crate::core::file::{FileMetadata, ProtiumReader};

/// Reads columns of a `.protium` file. See [`ProtiumTableProvider`](super::ProtiumTableProvider).
///
/// Only the wanted columns are read, and only in stripes that can have matching rows. Without
/// any column, as for `count(*)`, the batches have nothing but their number of rows.
#[derive(Debug, Clone)]
pub struct ProtiumExec {
    path: PathBuf,
    /// The header and the footer, which were read once for all partitions. The schema of a
    /// file in catalog mode is in here too.
    metadata: FileMetadata,
    /// The Arrow schema of all columns in the file.
    table: SchemaRef,
    /// The columns to read, and their fields.
    columns: Vec<usize>,
    schema: SchemaRef,
    /// The stripes to read: all others cannot have matching rows.
    stripes: Vec<usize>,
    /// Which of `stripes` every partition reads.
    partitions: Vec<Range<usize>>,
    /// No partition returns more rows than this.
    limit: Option<usize>,
    /// Pages where no row meets these are left out.
    conditions: Vec<Condition>,
    statistics: Statistics,
    properties: PlanProperties,
    metrics: ExecutionPlanMetricsSet,
}

impl ProtiumExec {
    /// Read `columns`, or all of them, from `stripes` of the file at `path`.
    ///
    /// `metadata`, `table` and `statistics` are those of the whole file.
    pub(super) fn new(
        path: PathBuf,
        metadata: FileMetadata,
        table: SchemaRef,
        columns: Option<&Vec<usize>>,
        stripes: Vec<usize>,
        statistics: Statistics,
    ) -> DfResult<Self> {
        let mut statistics = statistics.project(columns);
        if stripes.len() < metadata.stripes() {
            statistics = statistics.to_inexact();
        }
        let all = || (0..table.fields().len()).collect();
        let columns = columns.map_or_else(all, Clone::clone);
        let schema = Arc::new(table.project(&columns)?);
        let properties = PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(1),
            EmissionType::Incremental,
            Boundedness::Bounded,
        );
        Ok(Self {
            path,
            metadata,
            table,
            columns,
            schema,
            partitions: vec![0..stripes.len(); 1],
            stripes,
            limit: None,
            conditions: Vec::new(),
            statistics,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
        })
    }

    /// Return only rows that a query with these conditions needs: pages where no row meets
    /// all of them are left out, and other rows can be. They are checked in this order.
    pub(super) fn with_conditions(mut self, conditions: Vec<Condition>) -> Self {
        if !conditions.is_empty() {
            // The statistics also describe the rows that are left out.
            self.statistics = self.statistics.to_inexact();
        }
        self.conditions = conditions;
        self
    }

    /// Return at most this many rows from every partition.
    pub(super) fn with_limit(mut self, limit: Option<usize>) -> Self {
        self.limit = limit;
        self
    }

    /// Divide the stripes among up to `count` partitions with about as many rows.
    pub(super) fn with_partitions(mut self, count: usize) -> Self {
        let rows = |stripe: &usize| self.metadata.stripe_rows(*stripe) as u128;
        let total: u128 = self.stripes.iter().map(rows).sum();
        let count = count.min(self.stripes.len()).max(1);
        let mut partitions = Vec::with_capacity(count);
        let (mut start, mut seen) = (0, 0);
        for (i, stripe) in self.stripes.iter().enumerate() {
            seen += rows(stripe);
            let end = i + 1;
            let missing = count - partitions.len() - 1;
            let full = seen * count as u128 >= total * (partitions.len() as u128 + 1);
            // Every partition that follows gets a stripe too.
            if missing > 0 && (full || self.stripes.len() - end == missing) {
                partitions.push(start..end);
                start = end;
            }
        }
        partitions.push(start..self.stripes.len());
        self.properties = self
            .properties
            .with_partitioning(Partitioning::UnknownPartitioning(partitions.len()));
        self.partitions = partitions;
        self
    }

    /// The stripes that are read, counted from 0. Statistics and filters show that the
    /// others have no matching rows.
    pub fn stripes(&self) -> &[usize] {
        &self.stripes
    }
}

impl DisplayAs for ProtiumExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        let names: Vec<_> = self
            .schema
            .fields()
            .iter()
            .map(|field| field.name())
            .collect();
        write!(
            f,
            "ProtiumExec: path={}, stripes={}/{}, partitions={}, columns={names:?}",
            self.path.display(),
            self.stripes.len(),
            self.metadata.stripes(),
            self.partitions.len(),
        )?;
        if let Some(limit) = self.limit {
            write!(f, ", limit={limit}")?;
        }
        for (i, condition) in self.conditions.iter().enumerate() {
            let before = if i == 0 { ", filter=" } else { " AND " };
            write!(f, "{before}{condition}")?;
        }
        Ok(())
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
        vec![]
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DfResult<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(DataFusionError::Internal(
                "ProtiumExec has no children".into(),
            ))
        }
    }

    /// The statistics of the columns that are read. With an exact number of rows and exact
    /// minima and maxima, DataFusion answers `count(*)`, `min` and `max` without reading any
    /// data.
    fn statistics(&self) -> DfResult<Statistics> {
        Ok(self.statistics.clone())
    }

    /// `output_rows`, and how many stripes and pages were left out because of a filter.
    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn execute(
        &self,
        partition: usize,
        _context: Arc<TaskContext>,
    ) -> DfResult<SendableRecordBatchStream> {
        let Some(stripes) = self.partitions.get(partition) else {
            return Err(DataFusionError::Internal(format!(
                "ProtiumExec: partition {partition} out of range (have {})",
                self.partitions.len()
            )));
        };
        let count = |name| MetricBuilder::new(&self.metrics).counter(name, partition);
        if partition == 0 {
            count("stripes_skipped").add(self.metadata.stripes() - self.stripes.len());
        }
        Ok(Box::pin(Stripes {
            next: stripes.clone(),
            missing: self.limit.unwrap_or(usize::MAX),
            output_rows: MetricBuilder::new(&self.metrics).output_rows(partition),
            pages_skipped: count("pages_skipped"),
            scan: self.clone(),
        }))
    }
}

/// The batches of a partition: one for every stripe.
///
/// A batch is read when it is asked for, on the thread that asks, like the other operators of
/// DataFusion compute theirs.
struct Stripes {
    scan: ProtiumExec,
    /// Where the stripes that are left are in `scan.stripes`.
    next: Range<usize>,
    /// How many rows the limit still allows.
    missing: usize,
    output_rows: Count,
    pages_skipped: Count,
}

impl Stripes {
    fn read(&mut self, stripe: usize) -> DfResult<RecordBatch> {
        let scan = &self.scan;
        // The errors of `File` do not say which file it is.
        let file = File::open(&scan.path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", scan.path.display())))?;
        let mut reader = ProtiumReader::from_metadata(file, scan.metadata.clone())
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let mut rows = scan.metadata.stripe_rows(stripe) as usize;
        // The limit does not count rows that DataFusion removes later.
        if scan.conditions.is_empty() {
            rows = rows.min(self.missing);
        }
        let (batch, skipped) = read_matches(
            &mut reader,
            (stripe, rows),
            &scan.conditions,
            &scan.table,
            &scan.columns,
            &scan.schema,
        )?;
        if scan.conditions.is_empty() {
            self.missing -= batch.num_rows();
        }
        self.output_rows.add(batch.num_rows());
        self.pages_skipped.add(skipped);
        Ok(batch)
    }
}

impl Stream for Stripes {
    type Item = DfResult<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        while self.missing > 0
            && let Some(i) = self.next.next()
        {
            let stripe = self.scan.stripes[i];
            match self.read(stripe) {
                Ok(batch) if batch.num_rows() == 0 => {}
                batch => return Poll::Ready(Some(batch)),
            }
        }
        Poll::Ready(None)
    }
}

impl RecordBatchStream for Stripes {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.scan.schema)
    }
}
