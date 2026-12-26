//! Typical columns do not get larger. Every limit is about 3 % above the size when this test
//! was written.

#[path = "../../benches/datasets.rs"]
mod datasets;

use protium::schema::encodings::default_encodings;
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, LogicalColumn, LogicalType, Schema,
    parse_uuid,
};

const ROWS: usize = 100_000;

/// The bytes of a column in a file, without the metadata.
fn size(
    column: LogicalColumn,
    logical_type: &LogicalType,
    encodings: Vec<Vec<CoderSpec>>,
) -> usize {
    let spec = ColumnSpec::new("column", logical_type.clone(), encodings);
    let schema = Schema::new(vec![spec]);
    let pipelines = schema.resolve_all(&CoderRegistry::default()).unwrap();
    let leaves = column.decompose(logical_type).unwrap();
    let encoded = leaves.into_iter().zip(&pipelines[0]);
    encoded
        .map(|(leaf, pipeline)| match pipeline.encode(leaf).unwrap() {
            ColumnData::Bytes(bytes) => bytes.len(),
            other => panic!("{:?} instead of bytes", other.data_type()),
        })
        .sum()
}

/// Which columns are larger than their limits.
fn compare(sizes: &[(&str, usize)], limits: &[usize]) {
    assert_eq!(sizes.len(), limits.len());
    let pairs = sizes.iter().zip(limits);
    let larger: Vec<_> = pairs.filter(|((_, size), limit)| size > limit).collect();
    assert!(larger.is_empty(), "sizes and limits: {larger:#?}");
}

#[test]
fn numbers() {
    use ColumnData::{F64, I32, I64, U32, U64};
    use datasets::*;
    let columns = [
        ("delta_of_delta leb128 zstd", I64(timestamps_uniform(ROWS))),
        ("delta leb128 zstd", I64(timestamps_with_noise(ROWS))),
        ("delta leb128 zstd", I32(signal_strengths(ROWS))),
        ("elias_fano", U32(sorted_ids(ROWS))),
        ("leb128 zstd", U64(random_u64(ROWS))),
        ("gorilla zstd", F64(measurements_gauge_f64(ROWS))),
        ("gorilla zstd", F64(prices(ROWS))),
        ("gorilla zstd", F64(random_f64(ROWS))),
    ];
    let mut sizes = Vec::new();
    let mut default_sizes = Vec::new();
    for (coders, values) in columns {
        let logical_type = LogicalType::Primitive {
            data_type: values.data_type(),
        };
        let column = LogicalColumn::Primitive(values);
        let encodings = vec![coders.split(' ').map(CoderSpec::new).collect()];
        sizes.push((coders, size(column.clone(), &logical_type, encodings)));
        let encodings = default_encodings(&logical_type);
        default_sizes.push((coders, size(column, &logical_type, encodings)));
    }
    compare(
        &sizes,
        &[40, 69_200, 94_300, 51_600, 890_000, 5_910, 432_000, 820_000],
    );
    compare(
        &default_sizes,
        &[50, 44_700, 82_200, 36_300, 801_000, 8_800, 518_000, 696_000],
    );
}

#[test]
fn texts() {
    let dictionary = LogicalType::Dictionary {
        inner: Box::new(LogicalType::Utf8),
    };
    let levels = LogicalColumn::dict_encode_utf8(datasets::log_levels(ROWS)).unwrap();
    let agents = LogicalColumn::dict_encode_utf8(datasets::user_agents(ROWS)).unwrap();
    let messages = LogicalColumn::utf8(datasets::log_messages(ROWS)).unwrap();
    let uuids = datasets::uuids(ROWS);
    let parsed = uuids.iter().map(|uuid| parse_uuid(uuid).unwrap()).collect();
    let uuid_texts = LogicalColumn::utf8(uuids).unwrap();
    let columns = [
        ("levels", levels, dictionary.clone()),
        ("agents", agents, dictionary),
        ("messages", messages, LogicalType::Utf8),
        ("UUIDs as text", uuid_texts, LogicalType::Utf8),
        ("UUIDs", LogicalColumn::Uuid(parsed), LogicalType::Uuid),
    ];
    let sizes = columns.map(|(name, column, logical_type)| {
        (
            name,
            size(column, &logical_type, default_encodings(&logical_type)),
        )
    });
    compare(&sizes, &[13_450, 86_600, 970_000, 1_963_000, 1_622_000]);
}
