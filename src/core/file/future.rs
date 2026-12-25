//! Files as later versions may write them: what this version does not know must not hide
//! what it knows, and must never be taken for something else.

use std::cell::Cell;
use std::io::Cursor;

use serde_json::{Value, json};

use super::footer::WRITER;
use super::{CATALOG_SCHEMA_SLOT_LEN, FLAGS_AT, HEADER_LEN, ProtiumReader, ProtiumWriter};
use crate::catalog::Catalog;
use crate::coders::zstd_coder::decompress_frame;
use crate::core::canonicalize::canonicalize_json;
use crate::core::coder::ColumnData;
use crate::core::registry::CoderRegistry;
use crate::core::schema::{ColumnSpec, LogicalColumn, LogicalType, Schema};
use crate::core::slices::StringColumn;
use crate::schema::encodings::default_encodings;

thread_local! {
    static BLOCK_SIZE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// How large metadata blocks are, if a test wants another size.
pub(super) fn block_size() -> Option<usize> {
    BLOCK_SIZE.get()
}

const ROWS: usize = 40_000;

fn columns() -> Vec<(&'static str, LogicalType, LogicalColumn)> {
    let number = |i: usize| (i * i % 7919) as i64;
    let i64s = LogicalType::Primitive {
        data_type: crate::DataType::I64,
    };
    let texts = |i: usize| ["north", "south", "east"][i / 7 % 3];
    vec![
        (
            "number",
            i64s.clone(),
            LogicalColumn::Primitive(ColumnData::I64((0..ROWS).map(number).collect())),
        ),
        (
            "new",
            i64s,
            LogicalColumn::Primitive(ColumnData::I64(
                (0..ROWS).map(|i| (i / 7 % 3) as i64).collect(),
            )),
        ),
        (
            "text",
            LogicalType::Utf8,
            LogicalColumn::Utf8(StringColumn::from_values((0..ROWS).map(texts)).unwrap()),
        ),
    ]
}

fn schema(groups: Vec<Vec<String>>) -> Schema {
    let specs = columns().into_iter().map(|(name, lt, _)| ColumnSpec {
        name: name.into(),
        encodings: default_encodings(&lt),
        logical_type: lt,
    });
    Schema::new(specs.collect()).with_column_groups(groups)
}

fn fill(mut writer: ProtiumWriter<Vec<u8>>) -> Vec<u8> {
    for start in [0, ROWS / 2] {
        for (name, _, column) in columns() {
            let part = column.slice(start, ROWS / 2).unwrap();
            writer.write_column(name, part).unwrap();
        }
        writer.finish_stripe().unwrap();
    }
    writer.finish().unwrap()
}

/// A file in which every column has its own metadata blocks.
fn file(groups: Vec<Vec<String>>) -> Vec<u8> {
    BLOCK_SIZE.set(Some(1));
    let writer = ProtiumWriter::new(Vec::new(), schema(groups), &CoderRegistry::default());
    let file = fill(writer.unwrap());
    BLOCK_SIZE.set(None);
    file
}

/// Give a file another schema.
fn with_schema(file: &[u8], change: impl Fn(&mut Value)) -> Vec<u8> {
    let (header, rest) = file.split_at(HEADER_LEN);
    let (length, rest) = rest.split_at(4);
    let (stored, rest) = rest.split_at(u32::from_le_bytes(length.try_into().unwrap()) as usize);
    let mut schema = serde_json::from_slice(&decompress_frame(stored).unwrap()).unwrap();
    change(&mut schema);
    let stored = zstd::bulk::compress(&serde_json::to_vec(&schema).unwrap(), 3).unwrap();

    let (rest, trailer) = rest.split_at(rest.len() - 12 - HEADER_LEN);
    let footer_length = u64::from_le_bytes(trailer[..8].try_into().unwrap()) as usize;
    let (body, footer) = rest.split_at(rest.len() - footer_length);
    let mut footer = footer.to_vec();
    footer[..4].copy_from_slice(&crc32c::crc32c(&stored).to_le_bytes());
    let mut file = header.to_vec();
    file.extend((stored.len() as u32).to_le_bytes());
    file.extend(stored);
    file.extend(body);
    file.extend(&footer);
    file.extend(&trailer[..8]);
    file.extend(crc32c::crc32c(&footer).to_le_bytes());
    file.extend(header);
    file
}

fn open(file: &[u8]) -> ProtiumReader<Cursor<&[u8]>> {
    ProtiumReader::new(Cursor::new(file), &CoderRegistry::default()).unwrap()
}

/// All columns but those in `except` are as they were written.
fn check(file: &[u8], except: &[&str]) {
    let mut reader = open(file);
    assert_eq!(reader.row_count(), ROWS as u64);
    for (name, _, column) in columns() {
        if !except.contains(&name) {
            assert_eq!(reader.read_column(name).unwrap(), column, "{name}");
            assert_eq!(
                reader.read_rows(name, 20_000..20_010).unwrap().row_count(),
                10
            );
            assert_eq!(
                reader.stripe_column_stats(1, name).unwrap()[0].null_count,
                Some(0)
            );
        }
    }
}

/// What later versions may do with the column "new", and what this version says to it.
fn changes() -> Vec<(&'static str, Value, &'static str)> {
    vec![
        ("/encodings/0/0/id", json!("shiny"), "shiny"),
        ("/encodings/0", json!([]), "Bytes"),
        ("/encodings", json!([[], [], []]), "expects 1"),
        ("/logical_type", json!({ "kind": "ipv6" }), "ipv6"),
        ("/logical_type/data_type", json!("bf16"), "bf16"),
        (
            "/logical_type",
            json!({ "kind": "time", "unit": "picos" }),
            "picos",
        ),
        (
            "/logical_type",
            json!({ "kind": "nullable", "inner": { "kind": "ipv6" } }),
            "ipv6",
        ),
        ("/logical_type", json!("i64"), "i64"),
    ]
}

#[test]
fn a_column_that_is_not_known_does_not_hide_the_others() {
    let group = vec!["new".to_owned(), "text".to_owned()];
    let registry = CoderRegistry::default();
    for groups in [vec![], vec![group]] {
        let original = file(groups.clone());
        check(&original, &[]);
        assert_eq!(open(&original).group_bytes() > 0, !groups.is_empty());
        for (place, value, reason) in changes() {
            let file = with_schema(&original, |schema| {
                *schema["columns"][1].pointer_mut(place).unwrap() = value.clone();
            });
            check(&file, &["new"]);

            let mut reader = open(&file);
            let errors = [
                reader.read_column("new").unwrap_err().to_string(),
                reader.read_rows("new", 0..1).unwrap_err().to_string(),
                reader
                    .read_column_at_stripe("new", 1)
                    .unwrap_err()
                    .to_string(),
                reader.read_all().unwrap_err().to_string(),
            ];
            for error in errors {
                let told = ["new", reason, WRITER].iter().all(|s| error.contains(s));
                assert!(told, "{place}: {error}");
            }
            assert!(reader.shared_bytes().is_ok() && reader.bloom_filter_bytes().is_ok());
            let sizes = reader.column_byte_sizes().unwrap();
            assert!(
                sizes
                    .iter()
                    .any(|(name, bytes)| name == "text" && *bytes > 0)
            );

            // Copying does not need to understand the values, but nothing may get lost.
            let all = reader.project_to(&["number", "new", "text"], Vec::new(), &registry);
            assert!(all.is_err(), "{place}");
            let copy = reader.project_to(&["number", "text"], Vec::new(), &registry);
            check(&copy.unwrap(), &["new"]);
        }
    }
}

/// Mistakes that are not in a column stay errors, and so are all in a schema that a user
/// gives.
#[test]
fn other_mistakes_in_a_schema_are_errors() {
    let original = file(vec![]);
    let refused: [fn(&mut Value); 4] = [
        |schema| schema["version"] = json!(2),
        |schema| schema["columns"][1]["name"] = json!("text"),
        |schema| schema["columns"][1]["name"] = json!(""),
        |schema| schema["columns"] = json!({}),
    ];
    for change in refused {
        for unknown in [false, true] {
            let file = with_schema(&original, |schema| {
                if unknown {
                    schema["columns"][0]["logical_type"] = json!({ "kind": "ipv6" });
                }
                change(schema);
            });
            let reader = ProtiumReader::new(Cursor::new(file), &CoderRegistry::default());
            assert!(reader.is_err());
        }
    }
    let mut schema = serde_json::to_value(schema(vec![])).unwrap();
    schema["columns"][1]["logical_type"] = json!({ "kind": "ipv6" });
    let error = Schema::from_json(schema.to_string().as_bytes()).unwrap_err();
    assert!(error.to_string().contains("ipv6"), "{error}");
}

/// Later versions may say more about something in the schema.
fn add_keys(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            object.values_mut().for_each(add_keys);
            object.insert("semantic".into(), json!({ "since": [2, "0.2"] }));
        }
        Value::Array(list) => list.iter_mut().for_each(add_keys),
        _ => {}
    }
}

#[test]
fn unknown_keys_in_the_schema_are_ignored() {
    check(&with_schema(&file(vec![]), add_keys), &[]);
}

#[test]
fn unknown_keys_in_a_catalog_are_ignored() {
    let directory = tempfile::tempdir().unwrap();
    let catalog = Catalog::open(directory.path()).unwrap();
    let registry = CoderRegistry::default();
    let writer = catalog.open_writer(Vec::new(), schema(vec![]), &registry);
    let mut file = fill(writer.unwrap());

    let mut schema = serde_json::to_value(schema(vec![])).unwrap();
    add_keys(&mut schema);
    let json = canonicalize_json(schema.to_string().as_bytes()).unwrap();
    let hash = blake3::hash(&json);
    std::fs::write(catalog.path_for(&hash), json).unwrap();
    let slot = &mut file[HEADER_LEN..HEADER_LEN + CATALOG_SCHEMA_SLOT_LEN];
    slot[..32].copy_from_slice(hash.as_bytes());
    slot[32..].copy_from_slice(&crc32c::crc32c(hash.as_bytes()).to_le_bytes());

    let reader = ProtiumReader::new_with_resolver(Cursor::new(file), &registry, catalog.resolver());
    let mut reader = reader.unwrap();
    for (name, _, column) in columns() {
        assert_eq!(reader.read_column(name).unwrap(), column, "{name}");
    }
}

#[test]
fn flags_say_whether_a_reader_must_know_them() {
    let original = file(vec![]);
    let with_flag = |flag: u8| {
        let mut file = original.clone();
        let end = file.len() - 1;
        file[FLAGS_AT] |= flag;
        file[end] |= flag;
        file
    };
    for bit in 4..8 {
        check(&with_flag(1 << bit), &[]);
    }
    for bit in 1..4 {
        let file = Cursor::new(with_flag(1 << bit));
        assert!(ProtiumReader::new(file, &CoderRegistry::default()).is_err());
    }
}

/// A file can get more data by writing it, and new metadata, behind the old end. What is no
/// longer used stays where it is.
#[test]
fn bytes_that_are_not_used_do_not_matter() {
    let original = file(vec![]);
    let (header, body, _) = open(&original).region_sizes();
    let mut file = original.clone();
    file.extend([0xff; 1000]);
    file.extend(&original[(header + body) as usize..]);
    check(&file, &[]);
}

#[cfg(feature = "datafusion")]
#[test]
fn sql_works_around_a_column_that_is_not_known() {
    use datafusion::prelude::SessionContext;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let original = file(vec![]);
    for (i, (place, value, reason)) in changes().into_iter().enumerate() {
        let path = directory.path().join(format!("{i}.protium"));
        let file = with_schema(&original, |schema| {
            *schema["columns"][1].pointer_mut(place).unwrap() = value.clone();
        });
        std::fs::write(&path, file).unwrap();
        let table = crate::sql::ProtiumTableProvider::try_new(&path).unwrap();
        let context = SessionContext::new();
        context
            .register_table("t", std::sync::Arc::new(table))
            .unwrap();
        let run =
            |query: &str| runtime.block_on(async { context.sql(query).await?.collect().await });
        let query = "SELECT count(*), max(number) FROM t WHERE text = 'east'";
        assert_eq!(run(query).unwrap()[0].num_rows(), 1, "{place}");
        // What the footer does not answer is an error. Above all, a column of an unknown
        // type must not be taken for one without values.
        let known = place.starts_with("/encodings");
        for (query, answer) in [
            ("SELECT * FROM t", None),
            ("SELECT count(DISTINCT new) FROM t", None),
            ("SELECT count(new) FROM t", known.then_some(ROWS as i64)),
            (
                "SELECT count(*) FROM t WHERE new IS NULL",
                known.then_some(0),
            ),
        ] {
            match (run(query), answer) {
                (Err(error), _) => {
                    let error = error.to_string();
                    assert!(error.contains(reason), "{place}: {query}: {error}");
                }
                (Ok(result), Some(count)) => {
                    let counts = result[0].column(0).to_data();
                    assert_eq!(counts.buffer::<i64>(0)[0], count, "{place}: {query}");
                }
                (Ok(_), None) => panic!("{place}: {query} has a result"),
            }
        }
    }
}
