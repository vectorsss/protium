//! Compression ratio + speed comparison vs gzip / lz4 / zstd / pcodec.
//!
//! Runs every dataset × every compressor at 10k and 100k rows, measures
//! encoded size, encode time, and decode time, and writes a Markdown
//! report to `target/compression-report.md`.
//!
//! Run with `cargo bench --bench compression_report`.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::time::Instant;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use pco::ChunkConfig;
use protium::{
    BlockCoder, CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, Delta, DeltaOfDelta,
    EliasFano, GorillaXor, Leb128, LogicalColumn, LogicalType, NonBlockCoder, Pcodec, Pipeline,
    Schema, StageCoder, Zstd,
};

mod datasets;

// ===========================================================================
// Raw-byte flattening (what the baselines compress)
// ===========================================================================

fn flatten_i32(xs: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(xs.len() * 4);
    for &x in xs {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}
fn flatten_i64(xs: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(xs.len() * 8);
    for &x in xs {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}
fn flatten_u32(xs: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(xs.len() * 4);
    for &x in xs {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}
fn flatten_u64(xs: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(xs.len() * 8);
    for &x in xs {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}
fn flatten_f64(xs: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(xs.len() * 8);
    for &x in xs {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

fn flatten_strings(xs: &[String]) -> Vec<u8> {
    // Newline-joined: baselines need some separator to recover boundaries.
    let mut out = Vec::new();
    for s in xs {
        out.extend_from_slice(s.as_bytes());
        out.push(b'\n');
    }
    out
}

// ===========================================================================
// Measurement helpers
// ===========================================================================

#[derive(Debug, Clone, Copy)]
struct Measure {
    encoded: usize,
    encode_ns: u128,
    decode_ns: u128,
}

fn time_median<F: FnMut() -> R, R>(iters: usize, mut f: F) -> (u128, R) {
    // Always keep the last result; measure each iteration and return the median ns.
    let mut times = Vec::with_capacity(iters);
    let mut last: Option<R> = None;
    for _ in 0..iters {
        let start = Instant::now();
        let r = f();
        times.push(start.elapsed().as_nanos());
        last = Some(r);
    }
    times.sort_unstable();
    (times[iters / 2], last.unwrap())
}

// ---- Baselines on raw bytes ----

fn gzip_encode(raw: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), Compression::default());
    e.write_all(raw).unwrap();
    e.finish().unwrap()
}
fn gzip_decode(enc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzDecoder::new(enc).read_to_end(&mut out).unwrap();
    out
}

fn bench_gzip(raw: &[u8], iters: usize) -> Measure {
    // Correctness: round-trip once and byte-compare.
    let encoded_once = gzip_encode(raw);
    let decoded_once = gzip_decode(&encoded_once);
    assert_eq!(decoded_once.as_slice(), raw, "gzip round-trip mismatch");

    let (encode_ns, encoded) = time_median(iters, || gzip_encode(raw));
    let (decode_ns, _) = time_median(iters, || gzip_decode(&encoded));
    Measure {
        encoded: encoded.len(),
        encode_ns,
        decode_ns,
    }
}

fn bench_lz4_raw(raw: &[u8], iters: usize) -> Measure {
    let encoded_once = lz4_flex::compress_prepend_size(raw);
    let decoded_once = lz4_flex::decompress_size_prepended(&encoded_once).unwrap();
    assert_eq!(decoded_once.as_slice(), raw, "lz4 round-trip mismatch");

    let (encode_ns, encoded) = time_median(iters, || lz4_flex::compress_prepend_size(raw));
    let (decode_ns, _) = time_median(iters, || {
        lz4_flex::decompress_size_prepended(&encoded).unwrap()
    });
    Measure {
        encoded: encoded.len(),
        encode_ns,
        decode_ns,
    }
}

fn bench_zstd_raw(raw: &[u8], iters: usize) -> Measure {
    let encoded_once = zstd::stream::encode_all(raw, 3).unwrap();
    let decoded_once = zstd::stream::decode_all(&encoded_once[..]).unwrap();
    assert_eq!(decoded_once.as_slice(), raw, "zstd round-trip mismatch");

    let (encode_ns, encoded) = time_median(iters, || zstd::stream::encode_all(raw, 3).unwrap());
    let (decode_ns, _) = time_median(iters, || zstd::stream::decode_all(&encoded[..]).unwrap());
    Measure {
        encoded: encoded.len(),
        encode_ns,
        decode_ns,
    }
}

// ---- pcodec baseline (typed) ----

fn bench_pcodec_typed<T>(values: &[T], iters: usize) -> Measure
where
    T: pco::data_types::Number + PartialEq + std::fmt::Debug,
{
    let cfg = ChunkConfig::default();
    let encoded_once = pco::standalone::simple_compress::<T>(values, &cfg).unwrap();
    let decoded_once = pco::standalone::simple_decompress::<T>(&encoded_once).unwrap();
    assert_eq!(
        decoded_once.as_slice(),
        values,
        "pcodec round-trip mismatch"
    );

    let (encode_ns, encoded) = time_median(iters, || {
        pco::standalone::simple_compress::<T>(values, &cfg).unwrap()
    });
    let (decode_ns, _) = time_median(iters, || {
        pco::standalone::simple_decompress::<T>(&encoded).unwrap()
    });
    Measure {
        encoded: encoded.len(),
        encode_ns,
        decode_ns,
    }
}

// ---- protium pipeline ----

fn bench_protium_pipeline(pipeline: &Pipeline, data: ColumnData, iters: usize) -> Measure {
    let encoded_once = pipeline.encode(data.clone()).unwrap();
    let decoded_once = pipeline.decode(encoded_once.clone()).unwrap();
    assert_eq!(decoded_once, data, "protium pipeline round-trip mismatch");

    let (encode_ns, encoded) = time_median(iters, || pipeline.encode(data.clone()).unwrap());
    let (decode_ns, _) = time_median(iters, || pipeline.decode(encoded.clone()).unwrap());
    Measure {
        encoded: encoded.len(),
        encode_ns,
        decode_ns,
    }
}

// ---- protium full file pipeline (for strings via LogicalColumn) ----

fn bench_protium_logical(
    schema: &Schema,
    column: LogicalColumn,
    column_name: &str,
    iters: usize,
) -> Measure {
    let registry = CoderRegistry::default();
    // Measure the column's encoded payload — not the whole file — so we
    // compare bytes-per-column with the baselines fairly.
    let pipelines = schema.resolve_all(&registry).unwrap();
    let idx = schema.column_index(column_name).unwrap();
    let col_pipelines = &pipelines[idx];
    let lt = schema.columns[idx].logical_type.clone();
    let row_count = column.row_count();

    // Correctness: decompose → encode every physical → decode every physical
    // → compose → compare to the original LogicalColumn.
    {
        let parts = column.clone().decompose(&lt).unwrap();
        let mut encoded = Vec::with_capacity(parts.len());
        for (part, pipe) in parts.into_iter().zip(col_pipelines.iter()) {
            encoded.push(pipe.encode(part).unwrap());
        }
        let mut decoded = Vec::with_capacity(encoded.len());
        for (e, pipe) in encoded.into_iter().zip(col_pipelines.iter()) {
            decoded.push(pipe.decode(e).unwrap());
        }
        let composed = LogicalColumn::compose(decoded, &lt, row_count).unwrap();
        assert_eq!(composed, column, "protium logical round-trip mismatch");
    }

    let (encode_ns, encoded_bytes) = time_median(iters, || {
        let parts = column.clone().decompose(&lt).unwrap();
        let mut total_size = 0usize;
        let mut physicals = Vec::with_capacity(col_pipelines.len());
        for (part, pipe) in parts.into_iter().zip(col_pipelines.iter()) {
            let encoded = pipe.encode(part).unwrap();
            if let ColumnData::Bytes(b) = &encoded {
                total_size += b.len();
            }
            physicals.push(encoded);
        }
        (total_size, physicals)
    });

    let encoded_size = encoded_bytes.0;
    let physicals = encoded_bytes.1;

    let (decode_ns, _) = time_median(iters, || {
        let mut decoded = Vec::with_capacity(physicals.len());
        for (p, pipe) in physicals.iter().zip(col_pipelines.iter()) {
            decoded.push(pipe.decode(p.clone()).unwrap());
        }
        let _ = LogicalColumn::compose(decoded, &lt, row_count).unwrap();
    });

    Measure {
        encoded: encoded_size,
        encode_ns,
        decode_ns,
    }
}

// ===========================================================================
// One row in the report
// ===========================================================================

#[derive(Debug)]
struct Row {
    dataset: String,
    raw_bytes: usize,
    gzip: Measure,
    lz4: Measure,
    zstd: Measure,
    pcodec: Option<Measure>,
    /// Protium pipeline ending in zstd (the "classic" tail).
    protium: Measure,
    protium_label: String,
    /// Optional alternative protium pipeline with the zstd block replaced by
    /// pcodec — measures whether protium's shaping stages give pcodec extra
    /// leverage beyond pcodec alone. `None` where the swap isn't
    /// semantically meaningful (elias_fano has no zstd; Utf8 data is bytes
    /// that pcodec can't consume; float pipelines collapse to "just pcodec"
    /// which is already its own column).
    protium_pco: Option<Measure>,
    protium_pco_label: Option<String>,
}

// ===========================================================================
// Pipeline + column helpers
// ===========================================================================

fn nb<T: 'static + NonBlockCoder>(c: T) -> StageCoder {
    StageCoder::NonBlock(Box::new(c))
}
fn blk<T: 'static + BlockCoder>(c: T) -> StageCoder {
    StageCoder::Block(Box::new(c))
}

// ===========================================================================
// Rows (one per dataset)
// ===========================================================================

fn row_ts_uniform(n: usize, iters: usize) -> Row {
    let xs = datasets::timestamps_uniform(n);
    let raw = flatten_i64(&xs);
    let pipeline = Pipeline::new(
        DataType::I64,
        vec![
            nb(DeltaOfDelta::new(DataType::I64).unwrap()),
            nb(Leb128::new(DataType::I64).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    let pipeline_pco = Pipeline::new(
        DataType::I64,
        vec![
            nb(DeltaOfDelta::new(DataType::I64).unwrap()),
            blk(Pcodec::new(DataType::I64, None).unwrap()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("ts_uniform_i64 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::I64(xs.clone()), iters),
        protium_label: "dod+leb128+zstd".into(),
        protium_pco: Some(bench_protium_pipeline(
            &pipeline_pco,
            ColumnData::I64(xs),
            iters,
        )),
        protium_pco_label: Some("dod+pcodec".into()),
    }
}

fn row_ts_jittered(n: usize, iters: usize) -> Row {
    let xs = datasets::timestamps_with_noise(n);
    let raw = flatten_i64(&xs);
    let pipeline = Pipeline::new(
        DataType::I64,
        vec![
            nb(Delta::new(DataType::I64).unwrap()),
            nb(Leb128::new(DataType::I64).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    let pipeline_pco = Pipeline::new(
        DataType::I64,
        vec![
            nb(Delta::new(DataType::I64).unwrap()),
            blk(Pcodec::new(DataType::I64, None).unwrap()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("ts_jittered_i64 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::I64(xs.clone()), iters),
        protium_label: "delta+leb128+zstd".into(),
        protium_pco: Some(bench_protium_pipeline(
            &pipeline_pco,
            ColumnData::I64(xs),
            iters,
        )),
        protium_pco_label: Some("delta+pcodec".into()),
    }
}

fn row_rsrp(n: usize, iters: usize) -> Row {
    // RSRP is naturally negative (dBm), so the deltamin+bitpack combination
    // does not apply directly (deltamin prepends a negative min, which
    // bitpack rejects). delta+leb128+zstd handles narrow signed ranges
    // well via zigzag inside leb128.
    let xs = datasets::signal_strengths(n);
    let raw = flatten_i32(&xs);
    let pipeline = Pipeline::new(
        DataType::I32,
        vec![
            nb(Delta::new(DataType::I32).unwrap()),
            nb(Leb128::new(DataType::I32).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    let pipeline_pco = Pipeline::new(
        DataType::I32,
        vec![
            nb(Delta::new(DataType::I32).unwrap()),
            blk(Pcodec::new(DataType::I32, None).unwrap()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("rsrp_i32 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::I32(xs.clone()), iters),
        protium_label: "delta+leb128+zstd".into(),
        protium_pco: Some(bench_protium_pipeline(
            &pipeline_pco,
            ColumnData::I32(xs),
            iters,
        )),
        protium_pco_label: Some("delta+pcodec".into()),
    }
}

fn row_ids_sorted(n: usize, iters: usize) -> Row {
    let xs = datasets::sorted_ids(n);
    let raw = flatten_u32(&xs);
    let pipeline = Pipeline::new(
        DataType::U32,
        vec![blk(EliasFano::new(DataType::U32).unwrap())],
    )
    .unwrap();
    Row {
        dataset: format!("ids_sorted_u32 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::U32(xs), iters),
        protium_label: "elias_fano".into(),
        protium_pco: None,
        protium_pco_label: None,
    }
}

fn row_random_u64(n: usize, iters: usize) -> Row {
    let xs = datasets::random_u64(n);
    let raw = flatten_u64(&xs);
    // Random u64 is hard. Pipeline is leb128+zstd; expected to barely beat 1x.
    let pipeline = Pipeline::new(
        DataType::U64,
        vec![
            nb(Leb128::new(DataType::U64).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("random_u64 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::U64(xs), iters),
        protium_label: "leb128+zstd".into(),
        protium_pco: None, // swap would collapse to bare pcodec (same as pcodec column)
        protium_pco_label: None,
    }
}

fn row_temp_gauge(n: usize, iters: usize) -> Row {
    let xs = datasets::measurements_gauge_f64(n);
    let raw = flatten_f64(&xs);
    let pipeline = Pipeline::new(
        DataType::F64,
        vec![
            nb(GorillaXor::new(DataType::F64).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("temp_gauge_f64 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::F64(xs), iters),
        protium_label: "gorilla+zstd".into(),
        protium_pco: None, // gorilla→pcodec isn't a type chain; bare pcodec == pcodec column
        protium_pco_label: None,
    }
}

fn row_stock_prices(n: usize, iters: usize) -> Row {
    let xs = datasets::prices(n);
    let raw = flatten_f64(&xs);
    let pipeline = Pipeline::new(
        DataType::F64,
        vec![
            nb(GorillaXor::new(DataType::F64).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("stock_prices_f64 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::F64(xs), iters),
        protium_label: "gorilla+zstd".into(),
        protium_pco: None,
        protium_pco_label: None,
    }
}

fn row_random_f64(n: usize, iters: usize) -> Row {
    let xs = datasets::random_f64(n);
    let raw = flatten_f64(&xs);
    let pipeline = Pipeline::new(
        DataType::F64,
        vec![
            nb(GorillaXor::new(DataType::F64).unwrap()),
            blk(Zstd::default()),
        ],
    )
    .unwrap();
    Row {
        dataset: format!("random_f64 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: Some(bench_pcodec_typed(&xs, iters)),
        protium: bench_protium_pipeline(&pipeline, ColumnData::F64(xs), iters),
        protium_label: "gorilla+zstd".into(),
        protium_pco: None,
        protium_pco_label: None,
    }
}

fn row_log_levels(n: usize, iters: usize) -> Row {
    let xs = datasets::log_levels(n);
    let raw = flatten_strings(&xs);
    let dict_lt = LogicalType::Dictionary {
        inner: Box::new(LogicalType::Utf8),
    };
    let schema = Schema::new(vec![ColumnSpec::new(
        "s",
        dict_lt.clone(),
        vec![
            vec![CoderSpec::new("leb128"), CoderSpec::new("zstd")],
            vec![CoderSpec::new("zstd")],
            vec![CoderSpec::new("bitpack_auto"), CoderSpec::new("zstd")],
        ],
    )]);
    let schema_pco = Schema::new(vec![ColumnSpec::new(
        "s",
        dict_lt,
        vec![
            vec![CoderSpec::new("leb128"), CoderSpec::new("zstd")],
            vec![CoderSpec::new("zstd")],
            vec![CoderSpec::new("pcodec")],
        ],
    )]);
    let col = LogicalColumn::dict_encode_utf8(xs).unwrap();
    Row {
        dataset: format!("log_levels_utf8 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: None,
        protium: bench_protium_logical(&schema, col.clone(), "s", iters),
        protium_label: "Dict<Utf8>(bitpack_auto+zstd)".into(),
        protium_pco: Some(bench_protium_logical(&schema_pco, col, "s", iters)),
        protium_pco_label: Some("Dict<Utf8>(pcodec)".into()),
    }
}

fn row_user_agents(n: usize, iters: usize) -> Row {
    let xs = datasets::user_agents(n);
    let raw = flatten_strings(&xs);
    let dict_lt = LogicalType::Dictionary {
        inner: Box::new(LogicalType::Utf8),
    };
    let schema = Schema::new(vec![ColumnSpec::new(
        "s",
        dict_lt.clone(),
        vec![
            vec![CoderSpec::new("leb128"), CoderSpec::new("zstd")],
            vec![CoderSpec::new("zstd")],
            vec![CoderSpec::new("bitpack_auto"), CoderSpec::new("zstd")],
        ],
    )]);
    let schema_pco = Schema::new(vec![ColumnSpec::new(
        "s",
        dict_lt,
        vec![
            vec![CoderSpec::new("leb128"), CoderSpec::new("zstd")],
            vec![CoderSpec::new("zstd")],
            vec![CoderSpec::new("pcodec")],
        ],
    )]);
    let col = LogicalColumn::dict_encode_utf8(xs).unwrap();
    Row {
        dataset: format!("user_agents_utf8 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: None,
        protium: bench_protium_logical(&schema, col.clone(), "s", iters),
        protium_label: "Dict<Utf8>(bitpack_auto+zstd)".into(),
        protium_pco: Some(bench_protium_logical(&schema_pco, col, "s", iters)),
        protium_pco_label: Some("Dict<Utf8>(pcodec)".into()),
    }
}

fn row_log_messages(n: usize, iters: usize) -> Row {
    let xs = datasets::log_messages(n);
    let raw = flatten_strings(&xs);
    let schema = Schema::new(vec![ColumnSpec::utf8(
        "s",
        vec![
            CoderSpec::new("delta"),
            CoderSpec::new("leb128"),
            CoderSpec::new("zstd"),
        ],
        vec![CoderSpec::new("zstd").with_param("level", 6)],
    )]);
    let col = LogicalColumn::utf8(xs).unwrap();
    Row {
        dataset: format!("log_messages_utf8 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: None,
        protium: bench_protium_logical(&schema, col, "s", iters),
        protium_label: "Utf8(zstd L6 on data)".into(),
        protium_pco: None, // Utf8 data is Bytes; pcodec only consumes typed numerics
        protium_pco_label: None,
    }
}

fn row_uuids(n: usize, iters: usize) -> Row {
    let xs = datasets::uuids(n);
    let raw = flatten_strings(&xs);
    let schema = Schema::new(vec![ColumnSpec::utf8(
        "s",
        vec![
            CoderSpec::new("delta"),
            CoderSpec::new("leb128"),
            CoderSpec::new("zstd"),
        ],
        vec![CoderSpec::new("zstd")],
    )]);
    let col = LogicalColumn::utf8(xs).unwrap();
    Row {
        dataset: format!("uuids_utf8 [{n}]"),
        raw_bytes: raw.len(),
        gzip: bench_gzip(&raw, iters),
        lz4: bench_lz4_raw(&raw, iters),
        zstd: bench_zstd_raw(&raw, iters),
        pcodec: None,
        protium: bench_protium_logical(&schema, col, "s", iters),
        protium_label: "Utf8(zstd)".into(),
        protium_pco: None,
        protium_pco_label: None,
    }
}

fn collect_rows(n: usize, iters: usize) -> Vec<Row> {
    vec![
        row_ts_uniform(n, iters),
        row_ts_jittered(n, iters),
        row_rsrp(n, iters),
        row_ids_sorted(n, iters),
        row_random_u64(n, iters),
        row_temp_gauge(n, iters),
        row_stock_prices(n, iters),
        row_random_f64(n, iters),
        row_log_levels(n, iters),
        row_user_agents(n, iters),
        row_log_messages(n, iters),
        row_uuids(n, iters),
    ]
}

// ===========================================================================
// Table formatting
// ===========================================================================

// Kept compact — formats ratios as "Nx" and throughput as MB/s.
fn fmt_bytes(b: usize) -> String {
    if b >= 1024 * 1024 {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn ratio(raw: usize, encoded: usize) -> f64 {
    raw as f64 / encoded.max(1) as f64
}

fn mbps(bytes: usize, ns: u128) -> f64 {
    if ns == 0 {
        return f64::INFINITY;
    }
    let sec = ns as f64 / 1e9;
    (bytes as f64 / 1_048_576.0) / sec
}

/// Find the index of the maximum among `values`, skipping `None`s. If all
/// are `None`, returns `None` (no winner). Ties go to the first entry.
fn best_index(values: &[Option<f64>]) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (i, v) in values.iter().enumerate() {
        if let Some(x) = v {
            match best {
                None => best = Some((i, *x)),
                Some((_, b)) if *x > b => best = Some((i, *x)),
                _ => {}
            }
        }
    }
    best.map(|(i, _)| i)
}

fn fmt_cell_ratio(val: Option<f64>, is_best: bool) -> String {
    match val {
        None => "—".into(),
        Some(v) => {
            let s = format!("{v:.1}x");
            if is_best { format!("**{s}**") } else { s }
        }
    }
}

fn fmt_cell_mbps(val: Option<f64>, is_best: bool) -> String {
    match val {
        None => "—".into(),
        Some(v) => {
            let s = format!("{v:.0}");
            if is_best { format!("**{s}**") } else { s }
        }
    }
}

fn write_ratio_table(out: &mut String, rows: &[Row]) {
    writeln!(
        out,
        "\n### Compression ratio (raw / encoded, higher = better; **bold** = best in row)\n"
    )
    .unwrap();
    writeln!(
        out,
        "| Dataset | Raw | gzip | lz4 | zstd | pcodec | protium(zstd) | protium(pco) | protium pipeline | +pco pipeline |"
    )
    .unwrap();
    writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---:|---|---|").unwrap();
    for r in rows {
        let vals = [
            Some(ratio(r.raw_bytes, r.gzip.encoded)),
            Some(ratio(r.raw_bytes, r.lz4.encoded)),
            Some(ratio(r.raw_bytes, r.zstd.encoded)),
            r.pcodec.map(|m| ratio(r.raw_bytes, m.encoded)),
            Some(ratio(r.raw_bytes, r.protium.encoded)),
            r.protium_pco.map(|m| ratio(r.raw_bytes, m.encoded)),
        ];
        let best = best_index(&vals);
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            r.dataset,
            fmt_bytes(r.raw_bytes),
            fmt_cell_ratio(vals[0], best == Some(0)),
            fmt_cell_ratio(vals[1], best == Some(1)),
            fmt_cell_ratio(vals[2], best == Some(2)),
            fmt_cell_ratio(vals[3], best == Some(3)),
            fmt_cell_ratio(vals[4], best == Some(4)),
            fmt_cell_ratio(vals[5], best == Some(5)),
            r.protium_label,
            r.protium_pco_label.as_deref().unwrap_or("—"),
        )
        .unwrap();
    }
}

fn write_encode_throughput_table(out: &mut String, rows: &[Row]) {
    writeln!(
        out,
        "\n### Encode throughput (MB/s of raw input, higher = better; **bold** = best in row)\n"
    )
    .unwrap();
    writeln!(
        out,
        "| Dataset | gzip | lz4 | zstd | pcodec | protium(zstd) | protium(pco) |"
    )
    .unwrap();
    writeln!(out, "|---|---:|---:|---:|---:|---:|---:|").unwrap();
    for r in rows {
        let vals = [
            Some(mbps(r.raw_bytes, r.gzip.encode_ns)),
            Some(mbps(r.raw_bytes, r.lz4.encode_ns)),
            Some(mbps(r.raw_bytes, r.zstd.encode_ns)),
            r.pcodec.map(|m| mbps(r.raw_bytes, m.encode_ns)),
            Some(mbps(r.raw_bytes, r.protium.encode_ns)),
            r.protium_pco.map(|m| mbps(r.raw_bytes, m.encode_ns)),
        ];
        let best = best_index(&vals);
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} |",
            r.dataset,
            fmt_cell_mbps(vals[0], best == Some(0)),
            fmt_cell_mbps(vals[1], best == Some(1)),
            fmt_cell_mbps(vals[2], best == Some(2)),
            fmt_cell_mbps(vals[3], best == Some(3)),
            fmt_cell_mbps(vals[4], best == Some(4)),
            fmt_cell_mbps(vals[5], best == Some(5)),
        )
        .unwrap();
    }
}

fn write_decode_throughput_table(out: &mut String, rows: &[Row]) {
    writeln!(
        out,
        "\n### Decode throughput (MB/s of raw output, higher = better; **bold** = best in row)\n"
    )
    .unwrap();
    writeln!(
        out,
        "| Dataset | gzip | lz4 | zstd | pcodec | protium(zstd) | protium(pco) |"
    )
    .unwrap();
    writeln!(out, "|---|---:|---:|---:|---:|---:|---:|").unwrap();
    for r in rows {
        let vals = [
            Some(mbps(r.raw_bytes, r.gzip.decode_ns)),
            Some(mbps(r.raw_bytes, r.lz4.decode_ns)),
            Some(mbps(r.raw_bytes, r.zstd.decode_ns)),
            r.pcodec.map(|m| mbps(r.raw_bytes, m.decode_ns)),
            Some(mbps(r.raw_bytes, r.protium.decode_ns)),
            r.protium_pco.map(|m| mbps(r.raw_bytes, m.decode_ns)),
        ];
        let best = best_index(&vals);
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} |",
            r.dataset,
            fmt_cell_mbps(vals[0], best == Some(0)),
            fmt_cell_mbps(vals[1], best == Some(1)),
            fmt_cell_mbps(vals[2], best == Some(2)),
            fmt_cell_mbps(vals[3], best == Some(3)),
            fmt_cell_mbps(vals[4], best == Some(4)),
            fmt_cell_mbps(vals[5], best == Some(5)),
        )
        .unwrap();
    }
}

// ===========================================================================
// The test
// ===========================================================================

fn main() {
    let mut report = String::new();
    writeln!(&mut report, "# protium compression report").unwrap();
    writeln!(
        &mut report,
        "\nEvery dataset is compared against gzip / lz4 / zstd on raw bytes,\
        \npcodec on typed numerics, and two protium pipelines chosen for the\
        \ncolumn shape:\
        \n\n- **protium(zstd)** — protium shaping stages ending in zstd.\
        \n- **protium(pco)** — same shaping stages, but the final zstd block is\
        \n  swapped for pcodec. Measures whether protium's shaping buys pcodec\
        \n  any extra leverage versus pcodec alone. `—` where the swap is not\
        \n  semantically defined (elias_fano is a whole-stack coder; Utf8 data\
        \n  is bytes that pcodec can't consume; float pipelines collapse to\
        \n  bare pcodec, already in its own column).\
        \n\nHigher compression ratio is better; higher throughput is better.\
        \nNumbers are medians of multiple iterations.\
        \n\n**Every entry is round-trip verified** — encode then decode is\
        \nasserted byte- (or value-) identical to the input before the timing\
        \nloop runs.\n"
    )
    .unwrap();

    for (n, iters) in [(10_000usize, 11usize), (100_000usize, 5usize)] {
        writeln!(&mut report, "\n## {n} rows\n").unwrap();
        let rows = collect_rows(n, iters);
        write_ratio_table(&mut report, &rows);
        write_encode_throughput_table(&mut report, &rows);
        write_decode_throughput_table(&mut report, &rows);
    }

    print!("{report}");

    std::fs::create_dir_all("target").ok();
    std::fs::write("target/compression-report.md", &report).expect("write report");
}
