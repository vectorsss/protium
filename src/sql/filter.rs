//! Reading only the pages of a stripe that hold rows which a query wants.
//!
//! The conditions of a query are checked one after the other, on nothing but the columns
//! that they need. Pages where no row meets them are left out when further columns are
//! read. DataFusion checks all conditions again, so it is safe to return more rows than
//! necessary, for example when a condition cannot be computed here.

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Seek};
use std::ops::Range;
use std::sync::Arc;

use ::datafusion::error::{DataFusionError, Result as DfResult};
use ::datafusion::physical_expr::PhysicalExpr;
use ::datafusion::physical_expr::utils::{collect_columns, reassign_predicate_columns};
use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, BooleanBufferBuilder, DictionaryArray, UInt32Array,
};
use arrow::compute::{FilterBuilder, and, prep_null_mask_filter, take};
use arrow::datatypes::{SchemaRef, UInt32Type};
use arrow::record_batch::{RecordBatch, RecordBatchOptions};

use crate::arrow::to_arrow_array_as;
use crate::core::file::ProtiumReader;

/// What the rows of a query must meet, or a part of it.
#[derive(Debug, Clone)]
pub(super) struct Condition {
    /// Refers to the fields of `schema`.
    expression: Arc<dyn PhysicalExpr>,
    /// The columns of the file that the expression needs.
    columns: Vec<usize>,
    /// The fields of `columns`.
    schema: SchemaRef,
}

impl Condition {
    /// `expression` refers to the fields of `table`, which are the columns of the file.
    pub(super) fn new(expression: Arc<dyn PhysicalExpr>, table: &SchemaRef) -> DfResult<Self> {
        let mut columns: Vec<usize> = collect_columns(&expression)
            .iter()
            .map(|column| column.index())
            .collect();
        columns.sort_unstable();
        let schema = Arc::new(table.project(&columns)?);
        Ok(Self {
            expression: reassign_predicate_columns(expression, &schema, false)?,
            columns,
            schema,
        })
    }

    pub(super) fn columns(&self) -> &[usize] {
        &self.columns
    }

    /// Which of `count` rows meet the condition. `arrays` has their values in `columns`.
    fn check(&self, arrays: Vec<ArrayRef>, count: usize) -> DfResult<BooleanArray> {
        // The same value always gives the same answer.
        if let [array] = &arrays[..]
            && let Some((values, places)) = distinct_values(array)
        {
            let count = values.len();
            let matches = self.evaluate(vec![values], count)?;
            return Ok(take(&matches, &places, None)?.as_boolean().clone());
        }
        self.evaluate(arrays, count)
    }

    fn evaluate(&self, arrays: Vec<ArrayRef>, count: usize) -> DfResult<BooleanArray> {
        let options = RecordBatchOptions::new().with_row_count(Some(count));
        let batch = RecordBatch::try_new_with_options(Arc::clone(&self.schema), arrays, &options)?;
        let matches = self.expression.evaluate(&batch)?.into_array(count)?;
        let matches = matches.as_boolean_opt().ok_or_else(|| {
            DataFusionError::Internal(format!("{} is not a condition", self.expression))
        })?;
        Ok(match matches.null_count() {
            0 => matches.clone(),
            _ => prep_null_mask_filter(matches),
        })
    }
}

/// The values of a dictionary, as an array of the same type, and where the value of every row
/// is in it. `None` if this is not a dictionary, or if there are not fewer values than rows.
fn distinct_values(array: &ArrayRef) -> Option<(ArrayRef, UInt32Array)> {
    let dictionary = array.as_dictionary_opt::<UInt32Type>()?;
    let keys = dictionary.keys();
    let count = dictionary.values().len();
    if count >= keys.len() {
        return None;
    }
    let null = u32::try_from(count).ok()?;
    let (each, places): (UInt32Array, UInt32Array) = match keys.null_count() {
        0 => ((0..null).collect::<Vec<_>>().into(), keys.clone()),
        _ => (
            (0..null).map(Some).chain([None]).collect(),
            keys.iter().map(|key| Some(key.unwrap_or(null))).collect(),
        ),
    };
    let values = DictionaryArray::try_new(each, Arc::clone(dictionary.values())).ok()?;
    Some((Arc::new(values), places))
}

/// Some pages of a stripe.
struct Selection<'a, R: Read + Seek> {
    reader: &'a mut ProtiumReader<R>,
    table: &'a SchemaRef,
    stripe: usize,
    /// How many rows of the stripe are wanted, from its start.
    rows: usize,
    page_rows: usize,
    pages: Vec<usize>,
    /// Which rows of `pages` meet the conditions that were checked.
    matches: BooleanArray,
    /// The columns that were read. They have the rows of `pages`.
    arrays: HashMap<usize, ArrayRef>,
}

impl<R: Read + Seek> Selection<'_, R> {
    fn rows_of(&self, page: usize) -> Range<usize> {
        let start = page * self.page_rows;
        start..self.rows.min(start + self.page_rows)
    }

    /// The values of some columns in all rows of `pages`. If a column has not been read yet,
    /// the pages without a match are dropped first.
    fn columns(&mut self, columns: &[usize]) -> DfResult<Vec<ArrayRef>> {
        for &column in columns {
            if !self.arrays.contains_key(&column) {
                self.drop_pages()?;
                let array = self.read(column)?;
                self.arrays.insert(column, array);
            }
        }
        let arrays = columns
            .iter()
            .map(|column| Arc::clone(&self.arrays[column]));
        Ok(arrays.collect())
    }

    fn read(&mut self, column: usize) -> DfResult<ArrayRef> {
        let ranges: Vec<_> = self.pages.iter().map(|&page| self.rows_of(page)).collect();
        let values = self.reader.read_ranges(column, self.stripe, &ranges);
        let logical_type = &self.reader.schema().columns[column].logical_type;
        let target = self.table.field(column).data_type();
        values
            .and_then(|values| to_arrow_array_as(values, logical_type, target))
            .map_err(|e| DataFusionError::External(Box::new(e)))
    }

    fn drop_pages(&mut self) -> DfResult<()> {
        let mut kept = Vec::new();
        let mut keep = BooleanBufferBuilder::new(self.matches.len());
        for &page in &self.pages {
            let rows = self.rows_of(page).len();
            let matches = self.matches.slice(keep.len(), rows).true_count();
            keep.append_n(rows, matches > 0);
            if matches > 0 {
                kept.push(page);
            }
        }
        if kept.len() < self.pages.len() {
            let keep = BooleanArray::new(keep.finish(), None);
            let keep = FilterBuilder::new(&keep).optimize().build();
            for array in self.arrays.values_mut() {
                *array = keep.filter(array)?;
            }
            self.matches = keep.filter(&self.matches)?.as_boolean().clone();
            self.pages = kept;
        }
        Ok(())
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.expression.fmt(f)
    }
}

/// Read those of the first `rows` rows of a stripe that meet `conditions`, and maybe others.
///
/// `table` has the types that the columns of the file should have, `columns` says which of
/// them are wanted, and `schema` has their fields. Also returns how many pages were left out.
pub(super) fn read_matches<R: Read + Seek>(
    reader: &mut ProtiumReader<R>,
    (stripe, rows): (usize, usize),
    conditions: &[Condition],
    table: &SchemaRef,
    columns: &[usize],
    schema: &SchemaRef,
) -> DfResult<(RecordBatch, usize)> {
    let page_rows = reader.metadata().page_rows();
    let pages = rows.div_ceil(page_rows);
    let mut selection = Selection {
        reader,
        table,
        stripe,
        rows,
        page_rows,
        pages: (0..pages).collect(),
        matches: vec![true; rows].into(),
        arrays: HashMap::new(),
    };
    for (i, condition) in conditions.iter().enumerate() {
        let arrays = selection.columns(&condition.columns)?;
        let later = conditions[i + 1..].iter().flat_map(|c| &c.columns);
        if later
            .chain(columns)
            .all(|c| selection.arrays.contains_key(c))
        {
            // Nothing is left to read, so checking twice would only take time.
            break;
        }
        let Ok(matches) = condition.check(arrays, selection.matches.len()) else {
            continue;
        };
        selection.matches = and(&selection.matches, &matches)?;
        if selection.matches.true_count() == 0 {
            return Ok((RecordBatch::new_empty(Arc::clone(schema)), pages));
        }
    }
    let mut arrays = selection.columns(columns)?;
    let count = selection.matches.true_count();
    if count < selection.matches.len() {
        let matches = FilterBuilder::new(&selection.matches).optimize().build();
        for array in &mut arrays {
            *array = matches.filter(array)?;
        }
    }
    let options = RecordBatchOptions::new().with_row_count(Some(count));
    let batch = RecordBatch::try_new_with_options(Arc::clone(schema), arrays, &options)?;
    Ok((batch, pages - selection.pages.len()))
}
