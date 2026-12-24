//! Pages in files: any range of rows comes back, and only its pages are read.

use std::cell::Cell;
use std::io::{Cursor, Read, Result as IoResult, Seek, SeekFrom};
use std::ops::Range;
use std::rc::Rc;

use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, ColumnData, ColumnSpec, DataType, FieldSpec, I256, LogicalColumn, LogicalType,
    ProtiumReader, ProtiumWriter, Schema, TimeUnit,
};

type Columns = Vec<(&'static str, LogicalType, LogicalColumn)>;

fn primitive(data_type: DataType) -> LogicalType {
    LogicalType::Primitive { data_type }
}

fn nullable(inner: LogicalType) -> LogicalType {
    LogicalType::Nullable {
        inner: Box::new(inner),
    }
}

fn dictionary(inner: LogicalType) -> LogicalType {
    LogicalType::Dictionary {
        inner: Box::new(inner),
    }
}

fn list(inner: LogicalType) -> LogicalType {
    LogicalType::List {
        inner: Box::new(inner),
    }
}

/// A number that does not follow a pattern.
fn mix(row: usize) -> usize {
    (row.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) % 1000
}

fn offsets(lengths: impl Iterator<Item = usize>) -> Vec<u32> {
    let mut offsets = vec![0];
    let mut end = 0;
    for length in lengths {
        end += length as u32;
        offsets.push(end);
    }
    offsets
}

/// A list column whose rows have 0 to 3 elements, and none for a long time in between.
fn list_of(
    rows: usize,
    inner: LogicalType,
    values: fn(usize) -> LogicalColumn,
) -> (LogicalType, LogicalColumn) {
    let offsets = offsets((0..rows).map(|row| if row % 500 < 200 { 0 } else { mix(row) % 4 }));
    let values = Box::new(values(offsets[rows] as usize));
    (list(inner), LogicalColumn::List { offsets, values })
}

fn texts(n: usize) -> LogicalColumn {
    let text = |i| match mix(i) % 5 {
        0 => String::new(),
        k => format!("text {} {}", mix(i), "x".repeat(k)),
    };
    LogicalColumn::Utf8((0..n).map(text).collect())
}

fn integers(n: usize) -> LogicalColumn {
    LogicalColumn::Primitive(ColumnData::I64(
        (0..n).map(|i| mix(i) as i64 - 500).collect(),
    ))
}

/// `inner` has as many values as there are rows with one.
fn with_nulls(rows: usize, inner: fn(usize) -> LogicalColumn) -> LogicalColumn {
    let present: Vec<bool> = (0..rows)
        .map(|row| row % 700 > 300 && !mix(row).is_multiple_of(3))
        .collect();
    let values = present.iter().filter(|&&p| p).count();
    LogicalColumn::Nullable {
        present,
        value: Box::new(inner(values)),
    }
}

/// A column of every kind of type.
fn columns(rows: usize) -> Columns {
    use LogicalColumn as C;
    use LogicalType as T;
    let per_row = 0..rows;
    let unit = TimeUnit::Micros;
    let floats = per_row.clone().map(|row| mix(row) as f64 / 100.0);
    let decimals = || per_row.clone().map(|row| (mix(row) as i128 - 500) << 70);
    let uuids = per_row
        .clone()
        .map(|row| (row as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c));
    let indices: Vec<u32> = per_row.clone().map(|row| mix(row) as u32 % 7).collect();
    let small_dictionary = || Box::new(texts(7));
    let (list_type, lists) = list_of(rows, T::Utf8, texts);
    let (nested_type, nested) = list_of(rows, nullable(primitive(DataType::I64)), |n| {
        with_nulls(n, integers)
    });
    let (list_of_dictionary_type, list_of_dictionary) =
        list_of(rows, dictionary(T::Utf8), |n| C::Dictionary {
            dictionary: Box::new(texts(9)),
            indices: (0..n).map(|i| mix(i) as u32 % 9).collect(),
        });
    let map_offsets = offsets((0..rows).map(|row| mix(row) % 3));
    let entries = map_offsets[rows] as usize;
    let tags: Vec<u8> = per_row.clone().map(|row| (mix(row) % 2) as u8).collect();
    let first = tags.iter().filter(|&&tag| tag == 0).count();
    let struct_fields = vec![
        FieldSpec::new("a", T::Utf8, default_encodings(&T::Utf8)),
        FieldSpec::new(
            "b",
            nullable(primitive(DataType::I64)),
            default_encodings(&nullable(primitive(DataType::I64))),
        ),
    ];
    let mut columns: Columns = vec![
        ("i64", primitive(DataType::I64), integers(rows)),
        (
            "f64",
            primitive(DataType::F64),
            C::Primitive(ColumnData::F64(floats.clone().collect())),
        ),
        (
            "f32",
            primitive(DataType::F32),
            C::Primitive(ColumnData::F32(floats.map(|x| x as f32).collect())),
        ),
        (
            "bool",
            T::Bool,
            C::Bool(
                per_row
                    .clone()
                    .map(|row| mix(row).is_multiple_of(2))
                    .collect(),
            ),
        ),
        ("utf8", T::Utf8, texts(rows)),
        (
            "binary",
            T::Binary,
            C::Binary(
                per_row
                    .clone()
                    .map(|row| vec![row as u8; mix(row) % 6])
                    .collect(),
            ),
        ),
        ("uuid", T::Uuid, C::Uuid(uuids.collect())),
        (
            "decimal128",
            T::Decimal128 {
                precision: 38,
                scale: 2,
            },
            C::Decimal128 {
                values: decimals().collect(),
            },
        ),
        (
            "decimal256",
            T::Decimal256 {
                precision: 76,
                scale: 2,
            },
            C::Decimal256 {
                values: decimals().map(I256::from).collect(),
            },
        ),
        (
            "datetime",
            T::Datetime {
                unit,
                timezone: None,
            },
            C::Datetime {
                values: per_row
                    .clone()
                    .map(|row| (row * 1000 + mix(row)) as i64)
                    .collect(),
            },
        ),
        (
            "nullable",
            nullable(primitive(DataType::I64)),
            with_nulls(rows, integers),
        ),
        ("nullable text", nullable(T::Utf8), with_nulls(rows, texts)),
        (
            "dictionary",
            dictionary(T::Utf8),
            C::Dictionary {
                dictionary: small_dictionary(),
                indices: indices.clone(),
            },
        ),
        (
            "nullable dictionary",
            nullable(dictionary(T::Utf8)),
            with_nulls(rows, |n| C::Dictionary {
                dictionary: Box::new(texts(7)),
                indices: (0..n).map(|i| mix(i) as u32 % 7).collect(),
            }),
        ),
        (
            "struct",
            T::Struct {
                fields: struct_fields,
            },
            C::Struct {
                fields: vec![
                    ("a".into(), texts(rows)),
                    ("b".into(), with_nulls(rows, integers)),
                ],
            },
        ),
        (
            "empty struct",
            T::Struct { fields: vec![] },
            C::Struct { fields: vec![] },
        ),
        ("list", list_type, lists),
        ("list of nullable", nested_type, nested),
        (
            "list of dictionary",
            list_of_dictionary_type,
            list_of_dictionary,
        ),
        (
            "map",
            T::Map {
                key: Box::new(T::Utf8),
                value: Box::new(nullable(primitive(DataType::I64))),
            },
            C::Map {
                offsets: map_offsets,
                keys: Box::new(texts(entries)),
                values: Box::new(with_nulls(entries, integers)),
            },
        ),
        (
            "union",
            T::Union {
                variants: vec![
                    ("t".into(), T::Utf8),
                    ("n".into(), primitive(DataType::I64)),
                ],
            },
            C::Union {
                variants: vec![
                    ("t".into(), texts(first)),
                    ("n".into(), integers(rows - first)),
                ],
                tags,
            },
        ),
        // Columns that are not cut, or stored as one row.
        ("constant", T::Utf8, C::Utf8(vec!["same".into(); rows])),
        (
            "constant dictionary",
            dictionary(T::Utf8),
            C::Dictionary {
                dictionary: small_dictionary(),
                indices: vec![3; rows],
            },
        ),
        (
            "only nulls",
            nullable(T::Utf8),
            C::Nullable {
                present: vec![false; rows],
                value: Box::new(C::Utf8(vec![])),
            },
        ),
        (
            "constant with nulls",
            nullable(primitive(DataType::U8)),
            C::Nullable {
                present: vec![true; rows],
                value: Box::new(C::Primitive(ColumnData::U8(vec![9; rows]))),
            },
        ),
        (
            "constant list",
            list(primitive(DataType::U8)),
            C::List {
                offsets: offsets(vec![2; rows].into_iter()),
                values: Box::new(C::Primitive(ColumnData::U8(vec![1; 2 * rows]))),
            },
        ),
        (
            "rare changes",
            primitive(DataType::U32),
            C::Primitive(ColumnData::U32(
                per_row.map(|row| (row / 900) as u32).collect(),
            )),
        ),
    ];
    // An empty struct does not know how many rows it has.
    columns.retain(|(name, _, column)| *name != "empty struct" || column.row_count() == rows);
    columns
}

fn schema(columns: &Columns) -> Schema {
    let specs = columns
        .iter()
        .map(|(name, lt, _)| ColumnSpec::new(*name, lt.clone(), default_encodings(lt)));
    Schema::new(specs.collect())
}

/// Write a file with a stripe for each of `stripes`, which are columns with one schema.
fn write(stripes: &[Columns], schema: Schema, page_rows: usize) -> Vec<u8> {
    let file = Cursor::new(Vec::new());
    let mut writer = ProtiumWriter::new(file, schema, &CoderRegistry::default())
        .unwrap()
        .with_page_rows(page_rows);
    for columns in stripes {
        for (name, _, data) in columns {
            writer.write_column(name, data.clone()).unwrap();
        }
        writer.finish_stripe().unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn open(bytes: &[u8]) -> ProtiumReader<Cursor<&[u8]>> {
    ProtiumReader::new(Cursor::new(bytes), &CoderRegistry::default()).unwrap()
}

/// Ranges of rows around the ends of the pages.
fn ranges(rows: usize, page_rows: usize) -> Vec<Range<usize>> {
    let mut at = vec![0, 1, rows / 2, rows - 1, rows];
    for page in [1, 2, rows / page_rows] {
        let end = page * page_rows;
        at.extend([end.saturating_sub(1), end, end + 1]);
    }
    at.retain(|&row| row <= rows);
    at.sort_unstable();
    at.dedup();
    let pairs = at.iter().enumerate();
    pairs
        .flat_map(|(i, &start)| at[i..].iter().map(move |&end| start..end))
        .collect()
}

#[test]
fn any_rows_of_every_type_come_back() {
    for (rows, page_rows) in [
        (1000, 64),
        (1000, 1000),
        (1000, 999),
        (1000, 1 << 40),
        (1, 1),
        (7, 1),
    ] {
        let columns = columns(rows);
        let bytes = write(std::slice::from_ref(&columns), schema(&columns), page_rows);
        let mut reader = open(&bytes);
        for (name, _, column) in &columns {
            assert_eq!(&reader.read_column(name).unwrap(), column, "{name}");
            for range in ranges(rows, page_rows.min(rows)) {
                let read = reader.read_rows(name, range.start as u64..range.end as u64);
                let expected = column.slice(range.start, range.len()).unwrap();
                assert_eq!(read.unwrap(), expected, "{name} {range:?} {page_rows}");
            }
        }
    }
}

#[test]
fn empty_stripes_come_back() {
    let columns = columns(0);
    let bytes = write(&[columns.clone(), columns.clone()], schema(&columns), 64);
    let mut reader = open(&bytes);
    assert_eq!((reader.row_count(), reader.stripe_count()), (0, 2));
    for (name, _, column) in &columns {
        assert_eq!(reader.read_column(name).unwrap().row_count(), 0);
        assert_eq!(
            &reader.read_column_at_stripe(name, 1).unwrap(),
            column,
            "{name}"
        );
        assert_eq!(reader.read_rows(name, 0..0).unwrap().row_count(), 0);
    }
}

#[test]
fn rows_can_be_in_several_stripes() {
    let stripes = [columns(300), columns(5), columns(400)];
    let schema = schema(&stripes[0]);
    let bytes = write(&stripes, schema, 64);
    let mut reader = open(&bytes);
    for (name, lt, _) in &stripes[0] {
        // Joining the dictionaries of stripes changes the indices.
        if format!("{lt:?}").contains("Dictionary") {
            continue;
        }
        let all = reader.read_column(name).unwrap();
        for range in [
            0..705,
            299..300,
            300..305,
            290..310,
            200..500,
            704..705,
            305..305,
        ] {
            let read = reader.read_rows(name, range.start as u64..range.end as u64);
            let expected = all.slice(range.start, range.len()).unwrap();
            assert_eq!(read.unwrap(), expected, "{name} {range:?}");
        }
    }
    assert!(reader.read_rows("i64", 0..706).is_err());
    #[allow(clippy::reversed_empty_ranges)]
    let reversed = 5..4;
    assert!(reader.read_rows("i64", reversed).is_err());
    assert!(reader.read_rows("nothing", 0..1).is_err());
}

/// Rows of columns that are stored as a table of their distinct rows.
#[test]
fn rows_of_column_groups_come_back() {
    const ROWS: usize = 6000;
    // More distinct rows than fit in a page.
    let place = |row: usize| (row / 5) * 7 % 550;
    let ids: Vec<usize> = (0..ROWS).map(place).collect();
    let columns: Columns = vec![
        (
            "cell",
            LogicalType::Utf8,
            LogicalColumn::Utf8(ids.iter().map(|id| format!("cell {}", mix(*id))).collect()),
        ),
        (
            "frequency",
            nullable(primitive(DataType::F64)),
            LogicalColumn::Nullable {
                present: ids.iter().map(|id| id % 3 > 0).collect(),
                value: Box::new(LogicalColumn::Primitive(ColumnData::F64(
                    ids.iter()
                        .filter(|&id| id % 3 > 0)
                        .map(|&id| mix(id) as f64 / 10.0)
                        .collect(),
                ))),
            },
        ),
        (
            "name",
            dictionary(LogicalType::Utf8),
            LogicalColumn::Dictionary {
                dictionary: Box::new(texts(40)),
                indices: ids.iter().map(|id| (mix(id + 1) % 40) as u32).collect(),
            },
        ),
        (
            "country",
            LogicalType::Utf8,
            LogicalColumn::Utf8(vec!["DE".into(); ROWS]),
        ),
    ];
    let names = columns
        .iter()
        .map(|(name, ..)| (*name).to_owned())
        .collect();
    let schema = schema(&columns).with_column_groups(vec![names]);
    let bytes = write(std::slice::from_ref(&columns), schema, 100);
    let mut reader = open(&bytes);
    let groups = reader.stripe_column_groups(0);
    assert_eq!(groups.len(), 1);
    assert!(groups[0].1 > 100, "{groups:?}");
    for (name, _, column) in &columns {
        assert_eq!(&reader.read_column(name).unwrap(), column);
        for range in ranges(ROWS, 100) {
            let read = reader.read_rows(name, range.start as u64..range.end as u64);
            let expected = column.slice(range.start, range.len()).unwrap();
            assert_eq!(read.unwrap(), expected, "{name} {range:?}");
        }
    }

    let sliced = reader.project_to(
        &["name", "cell"],
        Cursor::new(Vec::new()),
        &CoderRegistry::default(),
    );
    let sliced = sliced.unwrap().into_inner();
    let mut reader = open(&sliced);
    for name in ["cell", "name"] {
        let column = &columns.iter().find(|(n, ..)| *n == name).unwrap().2;
        assert_eq!(&reader.read_column(name).unwrap(), column);
        let read = reader.read_rows(name, 1234..1240).unwrap();
        assert_eq!(read, column.slice(1234, 6).unwrap());
    }
}

/// Copying columns to a new file keeps their pages.
#[test]
fn slices_keep_the_pages() {
    let stripes = [columns(700), columns(300)];
    let bytes = write(&stripes, schema(&stripes[0]), 64);
    let mut reader = open(&bytes);
    let names: Vec<&str> = stripes[0].iter().rev().map(|(name, ..)| *name).collect();
    let registry = CoderRegistry::default();
    let slice = reader
        .project_to(&names, Cursor::new(Vec::new()), &registry)
        .unwrap();
    let slice = slice.into_inner();
    let mut slice = open(&slice);
    for name in names {
        assert_eq!(
            slice.read_column(name).unwrap(),
            reader.read_column(name).unwrap()
        );
        assert_eq!(
            slice.read_rows(name, 650..720).unwrap(),
            reader.read_rows(name, 650..720).unwrap()
        );
    }
    assert_eq!(
        slice
            .column_byte_sizes()
            .unwrap()
            .iter()
            .map(|c| c.1)
            .sum::<u64>(),
        reader
            .column_byte_sizes()
            .unwrap()
            .iter()
            .map(|c| c.1)
            .sum::<u64>()
    );
    assert_eq!(
        slice.shared_bytes().unwrap(),
        reader.shared_bytes().unwrap()
    );
}

/// Counts what is read.
struct Counted<'a> {
    file: Cursor<&'a [u8]>,
    bytes: Rc<Cell<usize>>,
    reads: Rc<Cell<usize>>,
}

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        let n = self.file.read(buf)?;
        self.bytes.set(self.bytes.get() + n);
        self.reads.set(self.reads.get() + 1);
        Ok(n)
    }
}

impl Seek for Counted<'_> {
    fn seek(&mut self, to: SeekFrom) -> IoResult<u64> {
        self.file.seek(to)
    }
}

/// A row needs one page of a column, which is read at once.
#[test]
fn only_the_needed_pages_are_read() {
    const ROWS: usize = 200_000;
    let texts = |i: usize| format!("{:x}", i.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let columns: Columns = vec![
        (
            "text",
            LogicalType::Utf8,
            LogicalColumn::Utf8((0..ROWS).map(texts).collect()),
        ),
        (
            "number",
            nullable(primitive(DataType::I64)),
            with_nulls(ROWS, integers),
        ),
        (
            "constant",
            LogicalType::Utf8,
            LogicalColumn::Utf8(vec!["same".into(); ROWS]),
        ),
    ];
    let schema = schema(&columns);
    let bytes = write(std::slice::from_ref(&columns), schema, 16 * 1024);
    let (count, reads) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let file = Counted {
        file: Cursor::new(&bytes),
        bytes: Rc::clone(&count),
        reads: Rc::clone(&reads),
    };
    let mut reader = ProtiumReader::new(file, &CoderRegistry::default()).unwrap();
    let sizes = reader.column_byte_sizes().unwrap();
    for ((name, _, column), (_, size)) in columns.iter().zip(&sizes) {
        for row in [0, 100_000, ROWS - 1] {
            count.set(0);
            reads.set(0);
            let read = reader.read_rows(name, row as u64..row as u64 + 1).unwrap();
            assert_eq!(read, column.slice(row, 1).unwrap());
            // There are 13 pages. Those of the text need the first one too.
            assert!(
                count.get() as u64 <= size / 5 + 100,
                "{name}: {} {size}",
                count.get()
            );
            assert!(reads.get() <= 2, "{name}: {}", reads.get());
        }
        count.set(0);
        reads.set(0);
        assert_eq!(&reader.read_column(name).unwrap(), column);
        assert_eq!((count.get() as u64, reads.get()), (*size, 1), "{name}");
    }
    assert!(sizes[2].1 < 50, "one row: {}", sizes[2].1);
}

/// Every byte of a column belongs to a part with a checksum.
#[test]
fn damage_is_found_in_every_part() {
    let columns: Columns = columns(300)
        .into_iter()
        .filter(|(name, ..)| ["nullable text", "f64", "list of dictionary"].contains(name))
        .collect();
    let bytes = write(std::slice::from_ref(&columns), schema(&columns), 64);
    let (body_start, body, _) = open(&bytes).region_sizes();
    for at in body_start..body_start + body {
        let mut bytes = bytes.clone();
        bytes[at as usize] ^= 0x10;
        let mut reader = open(&bytes);
        let damaged = columns.iter().filter(|(name, _, column)| {
            let read = reader.read_column(name);
            assert!(read.as_ref().map_or(true, |read| read == column));
            read.is_err()
        });
        assert_eq!(damaged.count(), 1, "{at}");
    }
}
