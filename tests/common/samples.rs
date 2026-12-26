//! The sample files in `tests/fixtures/archive`, and what is in them.
//!
//! The values of a column follow from its name, its type and the row, so that a test needs
//! only the schema in a file to know what must be in it.

use std::io::Cursor;
use std::ops::Range;

use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, DateUnit, FieldSpec, I256,
    LogicalColumn, LogicalType, ProtiumWriter, Schema, TimeUnit, f16, schema_hash,
};

/// The number for a row. The first word of the column's name says what kind of numbers.
fn number(name: &str, row: u64) -> i64 {
    let row = row as i64;
    match name.split(' ').next() {
        Some("sorted") => row / 5,
        Some("increasing") => row * 3,
        Some("dense") => row,
        Some("constant") => 42,
        // Changes rarely enough for a single page.
        Some("steps") => row / 600,
        // Repeats together with the other columns with this name.
        Some("cell") => row / 10 * 7 % 5,
        _ => (row * 7919 + 13) % 251 - 125,
    }
}

/// Bits without any pattern.
fn random(n: u64) -> u128 {
    let mix = |n: u64| {
        let n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        n ^ (n >> 31)
    };
    let n = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    u128::from(mix(n)) << 64 | u128::from(mix(!n))
}

/// The values of a column of type `lt` in some rows.
pub fn data(name: &str, lt: &LogicalType, rows: Range<u64>) -> LogicalColumn {
    use LogicalColumn as LC;
    use LogicalType as LT;
    let numbers = || rows.clone().map(|row| number(name, row));
    let longs = |scale: i64| -> Vec<i64> { numbers().map(|n| n * scale).collect() };
    macro_rules! integers {
        ($variant:ident, $type:ty) => {{
            // Some coders need small or sorted numbers. The others use the whole type.
            let small = ["sorted", "increasing", "dense", "cell"]
                .iter()
                .any(|kind| name.starts_with(kind));
            let spread = |n: i64| {
                if small {
                    n
                } else {
                    n.wrapping_mul(0x0123_4567_89ab_cdef)
                }
            };
            ColumnData::$variant(numbers().map(|n| spread(n) as $type).collect())
        }};
    }
    // Rows of nested columns: how many elements each row has.
    let lengths = || rows.clone().map(|row| (row % 4) as u32);
    let offsets = || -> Vec<u32> {
        let ends = lengths().scan(0, |end, len| {
            *end += len;
            Some(*end)
        });
        std::iter::once(0).chain(ends).collect()
    };
    let elements = |name: &str, lt: &LogicalType| {
        let count: u32 = lengths().sum();
        Box::new(data(name, lt, rows.start..rows.start + u64::from(count)))
    };
    // Rows without null, at most as many as there are rows.
    let some = |present: &[bool], lt: &LogicalType| {
        let count = present.iter().filter(|&&p| p).count() as u64;
        data(name, lt, rows.start..rows.start + count)
    };
    match lt {
        LT::Unknown { .. } => unreachable!("it is never written"),
        LT::Primitive { data_type } => LC::Primitive(match data_type {
            DataType::I8 => integers!(I8, i8),
            DataType::I16 => integers!(I16, i16),
            DataType::I32 => integers!(I32, i32),
            DataType::I64 => integers!(I64, i64),
            DataType::U8 => integers!(U8, u8),
            DataType::U16 => integers!(U16, u16),
            DataType::U32 => integers!(U32, u32),
            // More bits than fit in 8 bytes, together with the bits before them.
            DataType::U64 if name.starts_with("wide") => {
                ColumnData::U64(rows.clone().map(|row| random(row) as u64 >> 3).collect())
            }
            DataType::U64 => integers!(U64, u64),
            DataType::F16 => {
                ColumnData::F16(numbers().map(|n| f16::from_f32(n as f32 / 8.0)).collect())
            }
            DataType::F32 if name.starts_with("mostly") => {
                let decimal = |n: i64| {
                    if n % 15 == 0 {
                        f32::NAN
                    } else {
                        n as f32 / 10.0
                    }
                };
                ColumnData::F32(numbers().map(decimal).collect())
            }
            DataType::F32 => ColumnData::F32(numbers().map(|n| n as f32 / 10.0).collect()),
            DataType::F64 if name.starts_with("special") => {
                let special = [f64::NAN, -0.0, f64::INFINITY, 1e-310, 0.1];
                ColumnData::F64(
                    numbers()
                        .map(|n| special[n.unsigned_abs() as usize % 5])
                        .collect(),
                )
            }
            DataType::F64 if name.starts_with("mostly") => {
                let decimal = |n: i64| if n % 15 == 0 { -0.0 } else { n as f64 / 100.0 };
                ColumnData::F64(numbers().map(decimal).collect())
            }
            // Six significant digits, wherever the point is.
            DataType::F64 if name.starts_with("digits") => {
                let digits = |n: i64| format!("{}e{}", 100_000 + n, n.rem_euclid(5) - 6);
                ColumnData::F64(numbers().map(|n| digits(n).parse().unwrap()).collect())
            }
            DataType::F64 => ColumnData::F64(numbers().map(|n| n as f64 / 100.0).collect()),
            DataType::Bytes => unreachable!("not a type of values"),
        }),
        LT::Utf8 if name.starts_with("time") => {
            let time = |n: i64| {
                format!(
                    "2026-03-{:02} {:02}:15:09.5",
                    n.abs() % 28 + 1,
                    n.abs() % 24
                )
            };
            LC::utf8(numbers().map(time)).unwrap()
        }
        LT::Utf8 if name.starts_with("random") => {
            LC::utf8(rows.clone().map(|row| format!("{:032x}", random(row)))).unwrap()
        }
        LT::Utf8 => LC::utf8(numbers().map(|n| format!("Zelle Nr. {n}, 5G é"))).unwrap(),
        LT::Binary => {
            LC::binary(numbers().map(|n| vec![n as u8; n.unsigned_abs() as usize % 5])).unwrap()
        }
        LT::Bool => LC::Bool(numbers().map(|n| n % 3 == 0).collect()),
        LT::Decimal128 { .. } => LC::Decimal128 {
            values: numbers()
                .map(|n| i128::from(n) * 10_i128.pow(20) + 7)
                .collect(),
        },
        LT::Decimal256 { .. } => LC::Decimal256 {
            values: numbers()
                .map(|n| I256::from_parts(i128::from(n) * 10_i128.pow(9), 12_345))
                .collect(),
        },
        LT::Date {
            unit: DateUnit::Days,
        } => LC::Date32 {
            values: numbers().map(|n| 20_000 + n as i32).collect(),
        },
        LT::Date {
            unit: DateUnit::Millis,
        } => LC::Date64 {
            values: longs(86_400_000),
        },
        LT::Datetime { .. } => LC::Datetime {
            values: numbers().map(|n| 1_772_000_000_000 + n * 40).collect(),
        },
        LT::Time { .. } => LC::Time {
            values: numbers().map(|n| 43_200 + n).collect(),
        },
        LT::Duration { .. } => LC::Duration {
            values: longs(1500),
        },
        LT::Uuid => LC::Uuid(numbers().map(|n| random(n as u64)).collect()),
        LT::Nullable { inner } => {
            let present: Vec<bool> = match name.split(' ').next() {
                Some("cell") => numbers().map(|n| n != 3).collect(),
                Some("constant") => vec![true; numbers().count()],
                _ => rows.clone().map(|row| row % 7 != 2).collect(),
            };
            LC::Nullable {
                value: Box::new(match name.split(' ').next() {
                    // The values must follow from the row, and not from their position.
                    Some("cell") => {
                        let kept = rows.clone().filter(|&row| number(name, row) != 3);
                        let pieces: Vec<_> =
                            kept.map(|row| data(name, inner, row..row + 1)).collect();
                        concat(pieces, inner)
                    }
                    _ => some(&present, inner),
                }),
                present,
            }
        }
        LT::List { inner } => LC::List {
            offsets: offsets(),
            values: elements(name, inner),
        },
        LT::Map { key, value } => LC::Map {
            offsets: offsets(),
            keys: elements("any key", key),
            values: elements("any value", value),
        },
        LT::Struct { fields } => LC::Struct {
            fields: fields
                .iter()
                .map(|f| (f.name.clone(), data(&f.name, &f.logical_type, rows.clone())))
                .collect(),
        },
        LT::Union { variants } => {
            let tags: Vec<u8> = rows
                .clone()
                .map(|row| (row % 5 % variants.len() as u64) as u8)
                .collect();
            let variants = variants.iter().enumerate().map(|(i, (name, lt))| {
                let count = tags.iter().filter(|&&tag| usize::from(tag) == i).count() as u64;
                (name.clone(), data(name, lt, rows.start..rows.start + count))
            });
            LC::Union {
                variants: variants.collect(),
                tags,
            }
        }
        LT::Dictionary { inner } => LC::Dictionary {
            dictionary: Box::new(data("sorted entries", inner, 0..40)),
            indices: numbers().map(|n| (n.unsigned_abs() % 40) as u32).collect(),
        },
    }
}

/// Texts and integers of single rows, put together.
fn concat(pieces: Vec<LogicalColumn>, lt: &LogicalType) -> LogicalColumn {
    match lt {
        LogicalType::Utf8 => {
            let text = |piece| match piece {
                LogicalColumn::Utf8(texts) => texts.get(0).unwrap().to_owned(),
                _ => unreachable!(),
            };
            LogicalColumn::utf8(pieces.into_iter().map(text)).unwrap()
        }
        _ => unreachable!("only texts are needed"),
    }
}

/// Coders by their IDs, with a number after the ID if it has a parameter.
fn coders(ids: &[&str]) -> Vec<CoderSpec> {
    let coder = |id: &&str| match id.split_once(' ') {
        Some((id, number)) => {
            let name = if id == "bitpack_fixed" {
                "width"
            } else {
                "level"
            };
            CoderSpec::new(id).with_param(name, number.parse::<i32>().unwrap())
        }
        None => CoderSpec::new(*id),
    };
    ids.iter().map(coder).collect()
}

/// An encoding for every leaf of a type.
fn usual_encodings(lt: &LogicalType) -> Vec<Vec<CoderSpec>> {
    if let LogicalType::Struct { .. } = lt {
        return Vec::new();
    }
    let leaves = lt.physical_fields();
    let usual = leaves.iter().map(|leaf| match leaf.data_type {
        DataType::Bytes => coders(&["zstd"]),
        DataType::F32 | DataType::F64 => coders(&["decimal_float"]),
        _ => coders(&["pcodec"]),
    });
    usual.take(lt.expected_encodings_len()).collect()
}

fn column(name: &str, lt: LogicalType) -> ColumnSpec {
    let encodings = usual_encodings(&lt);
    ColumnSpec::new(name, lt, encodings)
}

fn primitive(data_type: DataType) -> LogicalType {
    LogicalType::Primitive { data_type }
}

fn nullable(inner: LogicalType) -> LogicalType {
    let inner = Box::new(inner);
    LogicalType::Nullable { inner }
}

fn list(inner: LogicalType) -> LogicalType {
    let inner = Box::new(inner);
    LogicalType::List { inner }
}

fn dictionary(inner: LogicalType) -> LogicalType {
    let inner = Box::new(inner);
    LogicalType::Dictionary { inner }
}

fn structure(fields: Vec<(&str, LogicalType)>) -> LogicalType {
    let field = |(name, lt): (&str, LogicalType)| {
        let encodings = usual_encodings(&lt);
        FieldSpec::new(name, lt, encodings)
    };
    LogicalType::Struct {
        fields: fields.into_iter().map(field).collect(),
    }
}

const NUMBERS: [DataType; 11] = [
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

/// A column of every type.
fn types() -> Schema {
    use LogicalType as LT;
    let mut columns: Vec<ColumnSpec> = NUMBERS
        .iter()
        .map(|&t| column(&format!("any {t:?}"), primitive(t)))
        .collect();
    let long = || primitive(DataType::I64);
    let units = [
        TimeUnit::Seconds,
        TimeUnit::Millis,
        TimeUnit::Micros,
        TimeUnit::Nanos,
    ];
    for unit in units {
        let timezone = (unit == TimeUnit::Millis).then(|| "Europe/Berlin".to_owned());
        columns.push(column(
            &format!("any datetime {unit:?}"),
            LT::Datetime { unit, timezone },
        ));
        columns.push(column(&format!("any time {unit:?}"), LT::Time { unit }));
        columns.push(column(
            &format!("any duration {unit:?}"),
            LT::Duration { unit },
        ));
    }
    for (name, lt) in [
        ("any text", LT::Utf8),
        ("any bytes", LT::Binary),
        ("any bool", LT::Bool),
        ("any uuid", LT::Uuid),
        ("special f64", primitive(DataType::F64)),
        (
            "any decimal128",
            LT::Decimal128 {
                precision: 30,
                scale: 5,
            },
        ),
        (
            "any decimal256",
            LT::Decimal256 {
                precision: 60,
                scale: 40,
            },
        ),
        (
            "any days",
            LT::Date {
                unit: DateUnit::Days,
            },
        ),
        (
            "any date in ms",
            LT::Date {
                unit: DateUnit::Millis,
            },
        ),
        ("any or null", nullable(primitive(DataType::F64))),
        ("any text or null", nullable(LT::Utf8)),
        ("any list", list(LT::Utf8)),
        (
            "any list of nullable",
            list(nullable(primitive(DataType::I32))),
        ),
        ("any nullable list of lists", nullable(list(list(long())))),
        (
            "any map",
            LT::Map {
                key: Box::new(LT::Utf8),
                value: Box::new(nullable(primitive(DataType::F32))),
            },
        ),
        (
            "any struct",
            structure(vec![
                ("any a", long()),
                ("any b", nullable(LT::Utf8)),
                ("any c", structure(vec![("any d", list(LT::Bool))])),
            ]),
        ),
        (
            "any nullable struct",
            nullable(structure(vec![
                ("any a", LT::Uuid),
                ("any b", nullable(long())),
            ])),
        ),
        (
            "any union",
            LT::Union {
                variants: vec![
                    ("any number".into(), long()),
                    ("any text".into(), LT::Utf8),
                    ("any list".into(), list(long())),
                ],
            },
        ),
        ("any dictionary", dictionary(LT::Utf8)),
        (
            "any dictionary of numbers",
            dictionary(primitive(DataType::F64)),
        ),
        ("any nullable dictionary", nullable(dictionary(long()))),
        // The same bytes as before, which are stored once.
        ("any text again", LT::Utf8),
    ] {
        columns.push(column(name, lt));
    }
    Schema::new(columns)
}

/// A column for every coder and every type that it accepts.
fn all_coders() -> Schema {
    let registry = CoderRegistry::default();
    let integers: [(&str, &[&str]); 13] = [
        ("any", &["pcodec"]),
        ("any", &["pcodec 4"]),
        ("any", &["leb128", "zstd 7"]),
        ("any", &["leb128", "lz4"]),
        ("any", &["leb128", "snappy"]),
        ("any", &["delta", "leb128"]),
        ("any", &["delta_of_delta", "leb128"]),
        ("cell", &["rle", "leb128"]),
        ("sorted", &["deltamin", "bitpack_auto"]),
        ("sorted", &["bitpack_auto", "zstd"]),
        ("sorted", &["bitpack_fixed 7"]),
        ("increasing", &["elias_fano"]),
        ("dense", &["elias_fano"]),
    ];
    let floats: [(&str, &[&str]); 8] = [
        ("any", &["pcodec"]),
        ("any", &["decimal_float"]),
        ("special", &["decimal_float"]),
        ("mostly", &["decimal_float"]),
        ("digits", &["decimal_float"]),
        ("any", &["gorilla"]),
        ("cell", &["gorilla"]),
        ("special", &["gorilla", "zstd"]),
    ];
    let mut columns = Vec::new();
    for t in NUMBERS {
        let all = if t.is_float() {
            &floats[..]
        } else {
            &integers[..]
        };
        for &(values, ids) in all {
            if registry.build(&coders(ids)[0], t).is_ok() {
                let name = format!("{values} {t:?} {}", ids.join(" "));
                columns.push(ColumnSpec::primitive(name, t, coders(ids)));
            }
        }
    }
    let name = "wide U64 bitpack_auto";
    columns.push(ColumnSpec::primitive(
        name,
        DataType::U64,
        coders(&["bitpack_auto"]),
    ));
    let texts: [(&str, &[&str]); 6] = [
        ("any", &["zstd"]),
        ("any", &["lz4"]),
        ("any", &["snappy"]),
        ("any", &["datetime_text"]),
        ("time", &["datetime_text"]),
        ("random", &["datetime_text"]),
    ];
    for (values, ids) in texts {
        let name = format!("{values} text {}", ids.join(" "));
        columns.push(ColumnSpec::utf8(name, coders(&["pcodec"]), coders(ids)));
    }
    for (name, id) in [
        ("any uuid", "uuid"),
        ("cell uuid", "uuid"),
        ("sorted uuid", "uuid"),
        ("any uuid zstd", "zstd"),
    ] {
        columns.push(ColumnSpec::uuid(name, coders(&[id])));
    }
    Schema::new(columns)
}

/// Columns that repeat together, change rarely or never, and are in filters.
fn repeated() -> Schema {
    let long = || primitive(DataType::I64);
    let columns = vec![
        column("increasing id", long()),
        column("cell id", long()),
        column("cell name", LogicalType::Utf8),
        column("cell operator", nullable(LogicalType::Utf8)),
        column("constant number", primitive(DataType::F64)),
        column("constant text", nullable(LogicalType::Utf8)),
        column("steps", long()),
        column("increasing name", LogicalType::Utf8),
    ];
    let group = ["cell id", "cell name", "cell operator"].map(String::from);
    Schema::new(columns)
        .with_column_groups(vec![group.to_vec()])
        .with_null_values(vec!["".into(), "n/a".into()])
}

/// Columns with more values in a page than pcodec compresses at once.
fn long() -> Schema {
    let long = || primitive(DataType::I64);
    Schema::new(vec![
        column("sorted number", long()),
        column("sorted list", list(long())),
        column("sorted dictionary", dictionary(long())),
        column("sorted float", primitive(DataType::F64)),
        column("constant or null", nullable(long())),
    ])
}

/// The hash of a schema must not change either, whatever is in its names.
fn catalog() -> Schema {
    Schema::new(vec![
        column("any größe \u{212b} e\u{301} \"x\"\t", LogicalType::Utf8),
        ColumnSpec::primitive(
            "sorted 1",
            DataType::U32,
            coders(&["bitpack_fixed 7", "zstd"]),
        ),
        column("any 日本 🙂", dictionary(LogicalType::Utf8)),
    ])
}

/// A sample file: its name, its schema, and the number of rows of its stripes.
pub struct Sample {
    pub name: &'static str,
    pub schema: Schema,
    pub stripes: &'static [u64],
    pub page_rows: usize,
    /// Is the schema in the catalog, and not in the file?
    pub catalog: bool,
}

pub fn samples() -> Vec<Sample> {
    let sample = |name, schema, stripes| Sample {
        name,
        schema,
        stripes,
        page_rows: 64,
        catalog: false,
    };
    vec![
        sample("types", types(), &[300, 64]),
        sample("coders", all_coders(), &[300, 50, 0]),
        sample("repeated", repeated(), &[300, 700, 1]),
        sample("empty", repeated(), &[0]),
        Sample {
            page_rows: 200_000,
            ..sample("long", long(), &[300_000])
        },
        Sample {
            catalog: true,
            ..sample("catalog", catalog(), &[100])
        },
    ]
}

/// The bytes of a sample file.
pub fn write(sample: &Sample) -> Vec<u8> {
    let registry = CoderRegistry::default();
    let (file, schema) = (Cursor::new(Vec::new()), sample.schema.clone());
    let writer = if sample.catalog {
        let hash = schema_hash(&schema).unwrap();
        ProtiumWriter::with_catalog_ref(file, schema, hash, &registry)
    } else {
        ProtiumWriter::new(file, schema, &registry)
    };
    let mut writer = writer.unwrap().with_page_rows(sample.page_rows);
    let columns = ["increasing id", "increasing name"];
    if columns
        .iter()
        .all(|name| sample.schema.column(name).is_some())
    {
        writer = writer.with_bloom_filters(&columns).unwrap();
    }
    let mut start = 0;
    for count in sample.stripes {
        let rows = start..start + count;
        for spec in &sample.schema.columns {
            let column = data(&spec.name, &spec.logical_type, rows.clone());
            writer.write_column(&spec.name, column).unwrap();
        }
        writer.finish_stripe().unwrap();
        start = rows.end;
    }
    writer.finish().unwrap().into_inner()
}
