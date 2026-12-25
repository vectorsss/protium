//! Reading record batches from a file, on several threads if wanted.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::ops::Range;

use arrow::array::{Array, ArrayData, ArrayRef, make_array};
use arrow::buffer::NullBuffer;
use arrow::datatypes::SchemaRef;
use arrow::error::ArrowError;
use arrow::record_batch::{RecordBatch, RecordBatchOptions};

use super::memory::Memory;
use super::schema::logical_type_to_arrow_field;
use super::to_arrow::{bits, spread_into, to_arrow_array_as};
use crate::core::coder::{ColumnData, DataType, NumbersMut};
use crate::core::error::{ProtiumError, Result};
use crate::core::file::{FileMetadata, Numbers, ProtiumReader, number_type};
use crate::core::parallel;
use crate::core::schema::LogicalType;

/// Read some rows of some columns, on up to `threads` threads.
///
/// Returns one batch for each range in `rows`, which are counted from the start of the file.
/// The batches have the types of `schema`, which has a field for each of `columns`. These can
/// be others than in the file, for example those of
/// [`decode_dictionaries`](super::decode_dictionaries): Arrow's `cast` converts the values.
///
/// `open` opens the file that `metadata` comes from. Every thread calls it once.
///
/// Columns of numbers share blocks of memory if there are many rows. An array keeps its block
/// in use, which has at most 32 MiB for other columns.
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
    // Room for the columns of numbers.
    let types = columns.iter().zip(schema.fields());
    let types = types.map(|(&column, field)| {
        let spec = metadata.schema().columns.get(column)?;
        let target = field.data_type();
        let number = match &spec.logical_type {
            LogicalType::Nullable { inner } => number_type(inner),
            other => number_type(other),
        };
        let same = logical_type_to_arrow_field("", &spec.logical_type).data_type() == target;
        // How it is stored, if that is how Arrow has it, and how many bytes a row has.
        Some((number.filter(|_| same), target.primitive_width()?))
    });
    let types: Vec<Option<(Option<DataType>, usize)>> = types.collect();
    let count = |rows: &Range<u64>| rows.end.saturating_sub(rows.start) as usize;
    let sizes = types.iter().map(|ty| {
        let &(_, width) = ty.as_ref()?;
        rows.iter()
            .map(|rows| count(rows).checked_mul(width))
            .collect()
    });
    let mut memory = Memory::new(sizes.collect());
    let rooms = memory.rooms().into_iter();
    let mut rooms: Vec<_> = rooms.map(|r| r.map(Vec::into_iter)).collect();

    // The rows that are a whole stripe.
    let mut end = 0;
    let stripes = (0..metadata.stripes()).map(|stripe| {
        end += metadata.stripe_rows(stripe);
        (end - metadata.stripe_rows(stripe)..end, stripe)
    });
    let stripes: HashMap<Range<u64>, usize> = stripes.collect();

    let mut jobs = Vec::with_capacity(rows.len() * columns.len());
    for rows in rows {
        for (field, rooms) in rooms.iter_mut().enumerate() {
            let room = rooms.as_mut().and_then(Iterator::next);
            jobs.push((rows, field, room));
        }
    }
    let read = |reader: &mut Option<ProtiumReader<R>>, (rows, field, room): Job| -> Result<Piece> {
        let column = columns[field];
        let spec = metadata.schema().columns.get(column).ok_or_else(|| {
            ProtiumError::Format(format!("the file does not have a column {column}"))
        })?;
        let reader = match reader {
            Some(reader) => reader,
            None => reader.insert(ProtiumReader::from_metadata(open()?, metadata.clone())?),
        };
        let mut room = room;
        if let (Some(room), Some(&stripe)) = (&mut room, stripes.get(rows))
            && let Some((Some(number), _)) = types[field]
            && let Some(nulls) = decode_numbers(reader, (column, stripe), number, room)?
        {
            return Ok(Piece::InRoom(nulls));
        }
        let values = reader.read_rows(&spec.name, rows.clone())?;
        let target = schema.field(field).data_type();
        let array = to_arrow_array_as(values, &spec.logical_type, target);
        let array = array.map_err(|e| ProtiumError::Schema {
            column: spec.name.clone(),
            reason: format!("Arrow conversion: {e}"),
        })?;
        let Some(room) = room else {
            return Ok(Piece::Array(array));
        };
        copy_numbers(&array, room).ok_or_else(|| wrong_values(&spec.name))?;
        Ok(Piece::InRoom(array.nulls().cloned()))
    };
    let pieces = parallel::map_with(jobs, threads, || None, read);
    drop(rooms);

    let buffers = memory.into_buffers().into_iter();
    let mut buffers: Vec<_> = buffers.map(|b| b.map(Vec::into_iter)).collect();
    let mut pieces = pieces.into_iter();
    let mut batches = Vec::with_capacity(rows.len());
    for rows in rows {
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(columns.len());
        for (field, buffers) in schema.fields().iter().zip(&mut buffers) {
            let buffer = buffers.as_mut().and_then(Iterator::next);
            arrays.push(match (pieces.next().transpose()?, buffer) {
                (Some(Piece::Array(array)), _) => array,
                (Some(Piece::InRoom(nulls)), Some(buffer)) => {
                    let data = ArrayData::builder(field.data_type().clone());
                    let data = data.len(count(rows)).nulls(nulls).add_buffer(buffer);
                    make_array(data.build().map_err(|e| batch_error(&e))?)
                }
                _ => return Err(wrong_values(field.name())),
            });
        }
        // Without columns, only the option says how many rows there are.
        let options = RecordBatchOptions::new().with_row_count(Some(count(rows)));
        let batch = RecordBatch::try_new_with_options(schema.clone(), arrays, &options);
        batches.push(batch.map_err(|e| batch_error(&e))?);
    }
    Ok(batches)
}

/// Some rows of a field, and where its numbers go if it has any.
type Job<'a> = (&'a Range<u64>, usize, Option<&'a mut [u8]>);

/// Some rows of a column.
enum Piece {
    Array(ArrayRef),
    /// The values are in the room for them.
    InRoom(Option<NullBuffer>),
}

fn batch_error(e: &ArrowError) -> ProtiumError {
    ProtiumError::Format(format!("record batch: {e}"))
}

fn wrong_values(column: &str) -> ProtiumError {
    ProtiumError::Schema {
        column: column.into(),
        reason: "Arrow conversion: the values do not fill their room".into(),
    }
}

/// Decode a column in a whole stripe into `room`. Returns which rows are null, if any, or `None`
/// if the column cannot be read like that.
fn decode_numbers<R: Read + Seek>(
    reader: &mut ProtiumReader<R>,
    (column, stripe): (usize, usize),
    number: DataType,
    room: &mut [u8],
) -> Result<Option<Option<NullBuffer>>> {
    let Some(out) = NumbersMut::from_bytes(number, room) else {
        return Ok(None);
    };
    let (present, values) = match reader.read_numbers(column, stripe, out)? {
        Some(Numbers::InPlace) => return Ok(Some(None)),
        Some(Numbers::WithNulls { present, values }) => (present, values),
        None => return Ok(None),
    };
    let Some(out) = NumbersMut::from_bytes(number, room) else {
        return Ok(None);
    };
    spread_numbers(&present, &values, out)?;
    Ok(Some(Some(bits(&present).into())))
}

/// Copy the values of an array of numbers to `room`. `None` if they do not fill it.
fn copy_numbers(array: &ArrayRef, room: &mut [u8]) -> Option<()> {
    let data = array.to_data();
    let width = data.data_type().primitive_width()?;
    let values = data.buffers().first()?.get(data.offset() * width..)?;
    let values = values.get(..data.len() * width)?;
    if values.len() != room.len() {
        return None;
    }
    room.copy_from_slice(values);
    Some(())
}

/// Put `values` at the places of the rows that are `present`. The others stay as they are.
fn spread_numbers(present: &[bool], values: &ColumnData, out: NumbersMut<'_>) -> Result<()> {
    macro_rules! spread {
        ($($name:ident),*) => {
            match (out, values) {
                $((NumbersMut::$name(out), ColumnData::$name(values)) => {
                    spread_into(present, values, out)
                })*
                (out, _) => out.copy_from(values),
            }
        };
    }
    spread!(I8, I16, I32, I64, U8, U16, U32, U64, F16, F32, F64)
}
