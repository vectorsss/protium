//! Reading many rows as record batches, where the numbers of all columns share memory. The
//! values must be the same as those of columns that are read and converted one by one.

#![cfg(feature = "arrow")]

#[path = "../common/random.rs"]
mod random;

use std::io::Cursor;
use std::ops::Range;
use std::sync::Arc;

use arrow::array::{Array, ArrayData, make_array};
use arrow::datatypes::{DataType as ArrowType, Schema as ArrowSchema};
use arrow::record_batch::RecordBatch;
use protium::arrow::{decode_dictionaries, read_batches, schema_to_arrow, to_arrow_array_as};
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, DateUnit, I256, LogicalColumn,
    LogicalType, ProtiumReader, ProtiumWriter, Schema, TimeUnit, f16,
};
use random::Random;

const STRIPES: [usize; 4] = [5_000, 1, 8_000, 2_000];

type Values = Box<dyn FnMut(usize) -> LogicalColumn>;

/// A column with the values for any number of rows.
struct Column {
    spec: ColumnSpec,
    values: Values,
}

fn numbers(name: &str, coders: &[&str], ty: DataType, values: fn(&mut Random) -> f64) -> Column {
    let mut random = Random(name.len() as u64);
    let coders = coders.iter().map(|&id| CoderSpec::new(id)).collect();
    let make = move |rows: usize| {
        let values = (0..rows).map(|_| values(&mut random));
        LogicalColumn::Primitive(match ty {
            DataType::I8 => ColumnData::I8(values.map(|v| v as i8).collect()),
            DataType::I16 => ColumnData::I16(values.map(|v| v as i16).collect()),
            DataType::I32 => ColumnData::I32(values.map(|v| v as i32).collect()),
            DataType::I64 => ColumnData::I64(values.map(|v| v as i64).collect()),
            DataType::U8 => ColumnData::U8(values.map(|v| v as u8).collect()),
            DataType::U16 => ColumnData::U16(values.map(|v| v as u16).collect()),
            DataType::U32 => ColumnData::U32(values.map(|v| v as u32).collect()),
            DataType::U64 => ColumnData::U64(values.map(|v| v as u64).collect()),
            DataType::F16 => ColumnData::F16(values.map(f16::from_f64).collect()),
            DataType::F32 => ColumnData::F32(values.map(|v| v as f32).collect()),
            DataType::F64 => ColumnData::F64(values.collect()),
            DataType::Bytes => unreachable!(),
        })
    };
    Column {
        spec: ColumnSpec::primitive(name, ty, coders),
        values: Box::new(make),
    }
}

fn other(
    name: &str,
    ty: LogicalType,
    values: impl Fn(Vec<i64>) -> LogicalColumn + 'static,
) -> Column {
    let mut random = Random(name.len() as u64);
    let pcodec = vec![CoderSpec::new("pcodec")];
    let coders = vec![pcodec; ty.physical_fields().len()];
    Column {
        spec: ColumnSpec::new(name, ty, coders),
        values: Box::new(move |rows| {
            values(
                (0..rows)
                    .map(|_| random.below(80_000) as i64 - 40_000)
                    .collect(),
            )
        }),
    }
}

/// `column` with a null in the rows for which `null` is true.
fn with_nulls(column: Column, suffix: &str, null: fn(usize, usize) -> bool) -> Column {
    let Column { spec, mut values } = column;
    let mut encodings = vec![vec![CoderSpec::new("bitpack_auto"), CoderSpec::new("zstd")]];
    encodings.extend(spec.encodings);
    let inner = Box::new(spec.logical_type);
    let mut stripe = 0;
    Column {
        spec: ColumnSpec::new(
            format!("{}, {suffix}", spec.name),
            LogicalType::Nullable { inner },
            encodings,
        ),
        values: Box::new(move |rows| {
            let present: Vec<bool> = (0..rows).map(|row| !null(stripe, row)).collect();
            stripe += 1;
            let count = present.iter().filter(|&&present| present).count();
            LogicalColumn::Nullable {
                present,
                value: Box::new(values(count)),
            }
        }),
    }
}

fn columns() -> Vec<Column> {
    let any = |random: &mut Random| random.below(200) as f64 - 100.0;
    let decimal = |random: &mut Random| random.below(20_000) as f64 / 100.0 - 100.0;
    let float = |random: &mut Random| match random.below(50) {
        0 => f64::NAN,
        1 => -0.0,
        2 => f64::INFINITY,
        x => (x as f64).sin() * random.below(1 << 30) as f64,
    };
    let all = [
        DataType::I8,
        DataType::I16,
        DataType::I32,
        DataType::I64,
        DataType::U8,
        DataType::U16,
        DataType::U32,
        DataType::U64,
        DataType::F16,
        DataType::F32,
        DataType::F64,
    ];
    let mut columns = Vec::new();
    for ty in all {
        columns.push(numbers(&format!("{ty:?}"), &["pcodec"], ty, any));
        for (suffix, null) in [
            (
                "some null",
                (|_, row| row % 7 < 3) as fn(usize, usize) -> bool,
            ),
            ("long runs", |_, row| row / 1000 % 3 == 1),
            ("in one stripe", |stripe, _| stripe == 2),
            ("without nulls", |_, _| false),
            ("only nulls", |_, _| true),
        ] {
            let column = numbers(&format!("{ty:?}"), &["pcodec"], ty, any);
            columns.push(with_nulls(column, suffix, null));
        }
    }
    let every_third = |_: usize, row: usize| row.is_multiple_of(3);
    for ty in [DataType::F32, DataType::F64] {
        for (what, values) in [
            ("decimals", decimal as fn(&mut Random) -> f64),
            ("floats", float),
        ] {
            let make = || numbers(&format!("{ty:?} {what}"), &["decimal_float"], ty, values);
            columns.extend([make(), with_nulls(make(), "some null", every_third)]);
        }
    }
    let same = |_: &mut Random| 7.0;
    columns.extend([
        numbers("delta", &["delta", "leb128", "zstd"], DataType::I64, any),
        numbers(
            "lz4",
            &["delta", "bitpack_auto", "lz4"],
            DataType::U32,
            |r| r.below(9) as f64,
        ),
        numbers("one value", &["pcodec"], DataType::I64, same),
        with_nulls(
            numbers("one value", &["pcodec"], DataType::I64, same),
            "some null",
            every_third,
        ),
        // Names of the same length give the same random numbers.
        numbers("group a", &["pcodec"], DataType::I64, |r| {
            (r.below(300) * 1_000_003) as f64
        }),
        numbers("group b", &["pcodec"], DataType::I32, |r| {
            (r.below(300) * 77_773 % 100_003) as f64
        }),
    ]);

    let i32s = |v: Vec<i64>| v.into_iter().map(|v| v as i32).collect::<Vec<_>>();
    columns.push(other(
        "days",
        LogicalType::Date {
            unit: DateUnit::Days,
        },
        move |v| LogicalColumn::Date32 { values: i32s(v) },
    ));
    columns.push(other(
        "milliseconds",
        LogicalType::Date {
            unit: DateUnit::Millis,
        },
        |v| {
            let values = v.into_iter().map(|v| v * 86_400_000).collect();
            LogicalColumn::Date64 { values }
        },
    ));
    for unit in [
        TimeUnit::Seconds,
        TimeUnit::Millis,
        TimeUnit::Micros,
        TimeUnit::Nanos,
    ] {
        let timezone = (unit == TimeUnit::Micros).then(|| "Europe/Vienna".to_string());
        let ty = LogicalType::Datetime { unit, timezone };
        let datetime = || {
            other(&format!("datetime {unit:?}"), ty.clone(), |values| {
                LogicalColumn::Datetime { values }
            })
        };
        columns.extend([datetime(), with_nulls(datetime(), "some null", every_third)]);
        columns.push(other(
            &format!("time {unit:?}"),
            LogicalType::Time { unit },
            |v| LogicalColumn::Time {
                values: v.into_iter().map(i64::abs).collect(),
            },
        ));
        let ty = LogicalType::Duration { unit };
        columns.push(other(&format!("duration {unit:?}"), ty, |values| {
            LogicalColumn::Duration { values }
        }));
    }
    let (precision, scale) = (20, 2);
    columns.push(other(
        "128 bits",
        LogicalType::Decimal128 { precision, scale },
        |v| LogicalColumn::Decimal128 {
            values: v.into_iter().map(i128::from).collect(),
        },
    ));
    let decimals = LogicalType::Decimal256 { precision, scale };
    columns.push(other("256 bits", decimals, |v| LogicalColumn::Decimal256 {
        values: v.into_iter().map(|v| I256::from(i128::from(v))).collect(),
    }));
    columns.push(other("bool", LogicalType::Bool, |v| {
        LogicalColumn::Bool(v.into_iter().map(|v| v > 0).collect())
    }));
    let inner = LogicalType::Primitive {
        data_type: DataType::I64,
    };
    let dictionary = || {
        let ty = LogicalType::Dictionary {
            inner: Box::new(inner.clone()),
        };
        other("dictionary", ty, |v| {
            let values = v.into_iter().map(|v| v % 50 * 1_000_003).collect();
            LogicalColumn::dict_encode_primitive(ColumnData::I64(values)).unwrap()
        })
    };
    columns.extend([
        dictionary(),
        with_nulls(dictionary(), "some null", every_third),
    ]);
    columns
}

fn file(columns: Vec<Column>, registry: &CoderRegistry) -> Vec<u8> {
    let (specs, mut values): (Vec<_>, Vec<_>) =
        columns.into_iter().map(|c| (c.spec, c.values)).unzip();
    let names: Vec<String> = specs.iter().map(|spec| spec.name.clone()).collect();
    let mut schema = Schema::new(specs);
    if names.iter().any(|name| name == "group a") {
        schema = schema.with_column_groups(vec![vec!["group a".into(), "group b".into()]]);
    }
    let writer = ProtiumWriter::new(Cursor::new(Vec::new()), schema, registry).unwrap();
    let mut writer = writer.with_page_rows(4096);
    for rows in STRIPES {
        for (name, values) in names.iter().zip(&mut values) {
            writer.write_column(name, values(rows)).unwrap();
        }
        writer.finish_stripe().unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// The bytes of the values, to compare floats by their bits. `None` if they have others.
fn bytes(data: &ArrayData) -> Option<&[u8]> {
    let width = data.data_type().primitive_width()?;
    Some(&data.buffers()[0][data.offset() * width..][..data.len() * width])
}

fn assert_same(got: &dyn Array, wanted: &dyn Array, what: &str) {
    assert_eq!(got.data_type(), wanted.data_type(), "{what}");
    let (got, wanted) = (got.to_data(), wanted.to_data());
    assert_eq!(got.len(), wanted.len(), "{what}");
    let nulls = |data: &ArrayData| data.nulls().filter(|n| n.null_count() > 0).cloned();
    assert_eq!(nulls(&got), nulls(&wanted), "{what}");
    match bytes(&wanted) {
        Some(wanted) => assert!(bytes(&got) == Some(wanted), "{what}"),
        None => assert_eq!(&make_array(got), &make_array(wanted), "{what}"),
    }
}

fn check(file: &[u8], registry: &CoderRegistry, rows: &[Range<u64>], schema: &ArrowSchema) {
    let mut reader = ProtiumReader::new(Cursor::new(file), registry).unwrap();
    let metadata = reader.metadata();
    let columns: Vec<usize> = (0..schema.fields().len()).collect();
    let schema = Arc::new(schema.clone());
    let read = |threads| -> Vec<RecordBatch> {
        let open = || Ok(Cursor::new(file));
        read_batches(&metadata, open, &columns, rows, &schema, threads).unwrap()
    };
    for batches in [read(1), read(4)] {
        assert_eq!(batches.len(), rows.len());
        for (batch, rows) in batches.iter().zip(rows) {
            assert_eq!(batch.num_rows() as u64, rows.end - rows.start);
            for (i, spec) in metadata.schema().columns.iter().enumerate() {
                let values = reader.read_rows(&spec.name, rows.clone()).unwrap();
                let target = schema.field(i).data_type();
                let wanted = to_arrow_array_as(values, &spec.logical_type, target).unwrap();
                let what = format!("{} in {rows:?}", spec.name);
                assert_same(batch.column(i), &wanted, &what);
            }
        }
    }
}

fn plain(metadata: &protium::FileMetadata) -> ArrowSchema {
    decode_dictionaries(&schema_to_arrow(metadata.schema()), |_| true)
}

/// The rows of every stripe.
fn stripes() -> Vec<Range<u64>> {
    let mut end = 0;
    let rows = STRIPES.iter().map(|&rows| {
        end += rows as u64;
        end - rows as u64..end
    });
    rows.collect()
}

#[test]
fn values_are_the_same_as_one_by_one() {
    let registry = CoderRegistry::default();
    let file = file(columns(), &registry);
    let reader = ProtiumReader::new(Cursor::new(&file[..]), &registry).unwrap();
    let groups = (0..STRIPES.len()).map(|stripe| reader.stripe_column_groups(stripe).len());
    assert!(groups.sum::<usize>() > 0);
    let metadata = reader.metadata();
    let schema = plain(&metadata);
    let stripes = stripes();
    let end = metadata.row_count();
    check(&file, &registry, &stripes, &schema);
    // Parts of stripes, no rows, rows that are read twice, and all rows at once.
    let parts = [3..4_900, 4_999..5_002, 9..9, 100..14_000, 0..end];
    check(&file, &registry, &parts, &schema);
}

/// Only on Linux, see `src/arrow/memory.rs`.
#[test]
#[cfg(target_os = "linux")]
fn numbers_share_memory() {
    let registry = CoderRegistry::default();
    let file = file(columns(), &registry);
    let reader = ProtiumReader::new(Cursor::new(&file[..]), &registry).unwrap();
    let metadata = reader.metadata();
    let schema = plain(&metadata);
    let stripes = stripes();
    let batches = |schema: &ArrowSchema| {
        let columns: Vec<usize> = (0..schema.fields().len()).collect();
        let open = || Ok(Cursor::new(&file[..]));
        let schema = Arc::new(schema.clone());
        read_batches(&metadata, open, &columns, &stripes, &schema, 1).unwrap()
    };
    let batches = batches(&schema);
    let memory =
        |batch: &RecordBatch, column: usize| batch.column(column).to_data().buffers()[0].data_ptr();
    let first = memory(&batches[0], 0);
    let columns_there = (0..schema.fields().len())
        .filter(|&i| schema.field(i).data_type().primitive_width().is_some())
        .filter(|&i| batches.iter().all(|batch| memory(batch, i) == first));
    assert!(columns_there.count() > 50);
}

#[test]
fn other_types_are_converted() {
    let registry = CoderRegistry::default();
    let file = file(columns(), &registry);
    let reader = ProtiumReader::new(Cursor::new(&file[..]), &registry).unwrap();
    let metadata = reader.metadata();
    let fields = plain(&metadata).fields;
    let fields = fields.iter().map(|field| {
        let other = match field.data_type() {
            ArrowType::Int8 | ArrowType::Int32 => ArrowType::Int64,
            // As wide as before.
            ArrowType::Int64 | ArrowType::UInt64 => ArrowType::Float64,
            ArrowType::Float64 => ArrowType::Float32,
            ArrowType::UInt16 => ArrowType::Utf8,
            same => same.clone(),
        };
        field
            .as_ref()
            .clone()
            .with_data_type(other)
            .with_nullable(true)
    });
    let schema = ArrowSchema::new(fields.collect::<Vec<_>>());
    check(
        &file,
        &registry,
        &[0..5_000, 5_001..13_001, 7..5_002],
        &schema,
    );
}

#[test]
fn damaged_files_are_errors() {
    let registry = CoderRegistry::default();
    let any = |random: &mut Random| random.below(1000) as f64;
    let make = |name: &str, coder: &str, ty| numbers(name, &[coder], ty, any);
    let mut columns = vec![
        make("a", "pcodec", DataType::I64),
        make("b", "decimal_float", DataType::F64),
        with_nulls(make("c", "pcodec", DataType::I64), "null", |_, row| {
            row.is_multiple_of(5)
        }),
    ];
    for i in 0..20 {
        columns.push(make(&format!("{i}"), "pcodec", DataType::I64));
    }
    let file = file(columns, &registry);
    let mut random = Random(3);
    let mut errors = 0;
    for _ in 0..60 {
        let mut damaged = file.clone();
        random.damage(&mut damaged);
        let Ok(reader) = ProtiumReader::new(Cursor::new(&damaged[..]), &registry) else {
            errors += 1;
            continue;
        };
        let metadata = reader.metadata();
        let columns: Vec<usize> = (0..metadata.schema().columns.len()).collect();
        let open = || Ok(Cursor::new(&damaged[..]));
        let schema = Arc::new(plain(&metadata));
        let rows = [0..5_000, 5_000..5_001, 5_001..13_001];
        errors += usize::from(read_batches(&metadata, open, &columns, &rows, &schema, 2).is_err());
    }
    assert!(errors > 50, "{errors}");
}

/// Reading a few rows must give the same as cutting them out of the whole column.
#[test]
fn a_few_rows_are_the_same_as_those_of_the_column() {
    let registry = CoderRegistry::default();
    let file = file(columns(), &registry);
    let mut reader = ProtiumReader::new(Cursor::new(&file[..]), &registry).unwrap();
    let names: Vec<String> = reader
        .schema()
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let mut random = Random(5);
    let mut ranges = vec![
        0..0,
        0..1,
        4095..4096,
        4096..4097,
        4095..4097,
        4999..5002,
        9097..9098,
    ];
    for length in [1, 1, 1, 1, 300, 5000] {
        let start = random.below(15_001 - length) as u64;
        ranges.push(start..start + length as u64);
    }
    for name in names {
        let column = reader.read_column(&name).unwrap();
        for rows in &ranges {
            let start = rows.start as usize;
            let wanted = column
                .slice(start, (rows.end - rows.start) as usize)
                .unwrap();
            let got = reader.read_rows(&name, rows.clone()).unwrap();
            let what = format!("{name} in {rows:?}");
            // Every stripe has its own dictionary, so compare what it stands for.
            if name.starts_with("dictionary") {
                let lt = &reader.schema().column(&name).unwrap().logical_type;
                let plain = |c| to_arrow_array_as(c, lt, &ArrowType::Int64).unwrap();
                assert_same(&plain(got), &plain(wanted), &what);
            } else {
                assert_eq!(format!("{got:?}"), format!("{wanted:?}"), "{what}");
            }
        }
    }
}
