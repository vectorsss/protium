//! Reading record batches from a file, on several threads if wanted.

use std::io::{Read, Seek};
use std::ops::Range;

use arrow::array::ArrayRef;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::{RecordBatch, RecordBatchOptions};

use super::to_arrow_array_as;
use crate::core::error::{ProtiumError, Result};
use crate::core::file::{FileMetadata, ProtiumReader};
use crate::core::parallel;

/// Read some rows of some columns, on up to `threads` threads.
///
/// Returns one batch for each range in `rows`, which are counted from the start of the file.
/// The batches have the types of `schema`, which has a field for each of `columns`. These can
/// be others than in the file, for example those of
/// [`decode_dictionaries`](super::decode_dictionaries): Arrow's `cast` converts the values.
///
/// `open` opens the file that `metadata` comes from. Every thread calls it once.
///
/// # Errors
///
/// Fails if a column or row does not exist, if the file cannot be read or is damaged, or if
/// a column cannot be converted to the type in `schema`.
///
/// ```
/// use std::io::Cursor;
/// use std::sync::Arc;
/// use protium::arrow::{read_batches, schema_to_arrow};
/// use protium::{CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, LogicalColumn};
/// use protium::{ProtiumReader, ProtiumWriter, Schema};
///
/// # fn main() -> protium::Result<()> {
/// let registry = CoderRegistry::default();
/// let encoding = vec![CoderSpec::new("pcodec")];
/// let schema = Schema::new(vec![ColumnSpec::primitive("x", DataType::I64, encoding)]);
/// let mut writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema, &registry)?;
/// writer.write_column("x", LogicalColumn::Primitive(ColumnData::I64((0..100).collect())))?;
/// let file = writer.finish()?.into_inner();
///
/// let metadata = ProtiumReader::new(Cursor::new(&file), &registry)?.metadata();
/// let schema = Arc::new(schema_to_arrow(metadata.schema()));
/// let open = || Ok(Cursor::new(&file));
/// let batches = read_batches(&metadata, open, &[0], &[10..15, 90..100], &schema, 2)?;
/// assert_eq!((batches[0].num_rows(), batches[1].num_rows()), (5, 10));
/// # Ok(())
/// # }
/// ```
pub fn read_batches<R: Read + Seek>(
    metadata: &FileMetadata,
    open: impl Fn() -> std::io::Result<R> + Sync,
    columns: &[usize],
    rows: &[Range<u64>],
    schema: &SchemaRef,
    threads: usize,
) -> Result<Vec<RecordBatch>> {
    if columns.len() != schema.fields().len() {
        return Err(ProtiumError::Format(format!(
            "{} columns for a schema with {} fields",
            columns.len(),
            schema.fields().len()
        )));
    }
    if let Some(rows) = rows.iter().find(|rows| rows.end > metadata.row_count()) {
        return Err(ProtiumError::Format(format!(
            "rows {}..{} out of range (have {})",
            rows.start,
            rows.end,
            metadata.row_count()
        )));
    }
    let read = |reader: &mut Option<ProtiumReader<R>>, (rows, field): (&Range<u64>, usize)| {
        let column = columns[field];
        let spec = metadata.schema().columns.get(column).ok_or_else(|| {
            ProtiumError::Format(format!("the file does not have a column {column}"))
        })?;
        let reader = match reader {
            Some(reader) => reader,
            None => reader.insert(ProtiumReader::from_metadata(open()?, metadata.clone())?),
        };
        let values = reader.read_rows(&spec.name, rows.clone())?;
        let target = schema.field(field).data_type();
        to_arrow_array_as(values, &spec.logical_type, target).map_err(|e| ProtiumError::Schema {
            column: spec.name.clone(),
            reason: format!("Arrow conversion: {e}"),
        })
    };
    let jobs = rows
        .iter()
        .flat_map(|rows| (0..columns.len()).map(move |field| (rows, field)));
    let mut arrays = parallel::map_with(jobs.collect(), threads, || None, read).into_iter();
    let mut batches = Vec::with_capacity(rows.len());
    for rows in rows {
        let arrays: Vec<ArrayRef> = arrays.by_ref().take(columns.len()).collect::<Result<_>>()?;
        // Without columns, only the option says how many rows there are.
        let count = rows.end.saturating_sub(rows.start) as usize;
        let options = RecordBatchOptions::new().with_row_count(Some(count));
        let batch = RecordBatch::try_new_with_options(schema.clone(), arrays, &options);
        batches.push(batch.map_err(|e| ProtiumError::Format(format!("record batch: {e}")))?);
    }
    Ok(batches)
}
