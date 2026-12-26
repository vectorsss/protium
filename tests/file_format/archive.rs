//! Files stay readable as long as the version of the format is the same.
//!
//! So the files in `tests/fixtures/archive` stay as they are: a change that cannot read them any more
//! needs a new `FORMAT_VERSION`. New samples can be added.

#[path = "../common/samples.rs"]
mod samples;

use std::fs;
use std::io::Cursor;
use std::path::PathBuf;

use protium::catalog::Catalog;
use protium::{
    CoderRegistry, ColumnData, LogicalColumn, MinMaxValue, ProtiumReader, filter_might_contain_mmv,
};
use samples::{Sample, data, samples};

fn directory() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/archive")
}

fn path(name: &str) -> PathBuf {
    directory().join(name).with_extension("protium")
}

/// Write the sample files that are missing: `cargo test --test file_format -- --ignored`
#[test]
#[ignore = "writes files"]
fn write_new_samples() {
    for sample in samples() {
        if sample.catalog {
            let catalog = Catalog::open(directory()).unwrap();
            catalog.add_schema(&sample.schema).unwrap();
        }
        let path = path(sample.name);
        if !path.exists() {
            fs::write(path, samples::write(&sample)).unwrap();
        }
    }
}

/// Check all that is in a file against what [`data`] says.
fn check(sample: &Sample, file: &[u8]) {
    let registry = CoderRegistry::default();
    let catalog = Catalog::open(directory()).unwrap().resolver();
    let reader = ProtiumReader::new_with_resolver(Cursor::new(file), &registry, catalog);
    let mut reader = reader.unwrap();
    let columns = reader.schema().columns.clone();
    assert_eq!(reader.stripe_count(), sample.stripes.len());
    let mut start = 0;
    for (stripe, count) in sample.stripes.iter().enumerate() {
        assert_eq!(reader.stripe_row_count(stripe), Some(*count));
        let rows = start..start + count;
        for spec in &columns {
            let expected = data(&spec.name, &spec.logical_type, rows.clone());
            let read = reader.read_column_at_stripe(&spec.name, stripe).unwrap();
            // As text, because NaN does not equal NaN.
            let same = format!("{read:?}") == format!("{expected:?}");
            assert!(same, "{}: {} in stripe {stripe}", sample.name, spec.name);

            let Some(values) = plain_values(&expected).filter(|values| !values.is_empty()) else {
                continue;
            };
            let stats = reader.stripe_column_stats(stripe, &spec.name).unwrap();
            assert_eq!(stats[0].null_count, Some(0));
            // The statistics of texts are with their bytes.
            let stats = stats.iter().find(|stats| stats.min.is_some()).unwrap();
            let compare = |a: &&MinMaxValue, b: &&MinMaxValue| match (a, b) {
                (MinMaxValue::I64(a), MinMaxValue::I64(b)) => a.cmp(b),
                (MinMaxValue::Utf8(a), MinMaxValue::Utf8(b)) => a.cmp(b),
                _ => unreachable!(),
            };
            assert_eq!(stats.exact_min(), values.iter().min_by(compare));
            assert_eq!(stats.exact_max(), values.iter().max_by(compare));
            let filters = reader.stripe_column_filter(stripe, &spec.name).unwrap();
            for filter in filters.iter().flatten() {
                let might_contain = |value| filter_might_contain_mmv(filter, value);
                assert!(values.iter().all(might_contain), "{}", spec.name);
                assert!(!might_contain(&match values[0] {
                    MinMaxValue::I64(_) => MinMaxValue::I64(-1_000_000_007),
                    _ => MinMaxValue::Utf8("not in the file".into()),
                }));
            }
        }
        start = rows.end;
    }
}

/// The values of a column of `i64` or texts, as they are in statistics and filters.
fn plain_values(column: &LogicalColumn) -> Option<Vec<MinMaxValue>> {
    match column {
        LogicalColumn::Primitive(ColumnData::I64(values)) => {
            Some(values.iter().copied().map(MinMaxValue::I64).collect())
        }
        LogicalColumn::Utf8(texts) => {
            let text = |text: &str| MinMaxValue::Utf8(text.into());
            Some(texts.iter().map(text).collect())
        }
        _ => None,
    }
}

#[test]
fn sample_files_are_readable() {
    for sample in samples() {
        let path = path(sample.name);
        let file = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        check(&sample, &file);
    }
}

/// What this version writes has the same content, though not always the same bytes.
#[test]
fn samples_come_back() {
    for sample in samples() {
        check(&sample, &samples::write(&sample));
    }
}

/// The samples use every coder.
#[test]
fn samples_have_every_coder() {
    let samples = samples().into_iter();
    let schemas: Vec<String> = samples
        .map(|sample| String::from_utf8(sample.schema.to_json().unwrap()).unwrap())
        .collect();
    for id in CoderRegistry::default().ids() {
        let id = format!("\"id\":\"{id}\"");
        assert!(schemas.iter().any(|schema| schema.contains(&id)), "{id}");
    }
}
