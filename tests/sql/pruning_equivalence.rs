//! Pruning must never change a query's answer.
//!
//! Every query here runs against three tables with the same rows: a file with
//! statistics and filters, a file without either (so no stripe is left out, only
//! pages), and a table in memory. The results must match.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../common/samples.rs"]
mod samples;

use std::path::Path;
use std::sync::Arc;

use datafusion::arrow::datatypes::DataType as ArrowType;
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::arrow::util::display::array_value_to_string;
use datafusion::datasource::MemTable;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::SessionContext;
use protium::sql::{ProtiumExec, ProtiumTableProvider};
use protium::{
    CoderRegistry, CoderSpec, ColumnData, ColumnSpec, DataType, DateUnit, I256, LogicalColumn,
    LogicalType, ProtiumWriter, Schema, TimeUnit, f16,
};
use tempfile::TempDir;

/// SplitMix64: enough randomness for test data, and the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `lo..hi`.
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo) as u64) as i64
    }

    fn percent(&mut self, p: i64) -> bool {
        self.range(0, 100) < p
    }

    fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
        options[self.range(0, options.len() as i64) as usize]
    }
}

fn zstd() -> Vec<CoderSpec> {
    vec![CoderSpec::new("leb128"), CoderSpec::new("zstd")]
}

fn prim(data_type: DataType) -> LogicalType {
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

/// `f`: floats with NaN, infinities and both zeros. `n`: nullable integers.
/// `s`: strings, some longer than the footer keeps. `d`: dictionary strings.
/// `k`: nullable dictionary integers. `h`: mostly distinct integers, with a Bloom
/// filter. `x`: floats with many digits. `e`: the same, as a nullable dictionary.
/// `b`: nullable booleans. `c`: booleans. `g`: nullable 16-bit floats. `i`: nullable
/// UUIDs. `j`: dictionary UUIDs. `l`: times of day. `m`: durations. `o`: decimals.
/// `p`: decimals with 256 bits. `q`: dates in days. `r`: nullable dates in milliseconds.
/// `u`: nullable times with a time zone.
fn schema() -> Schema {
    let floats = vec![CoderSpec::new("gorilla"), CoderSpec::new("zstd")];
    let bytes = vec![CoderSpec::new("zstd")];
    let ints = vec![
        CoderSpec::new("delta"),
        CoderSpec::new("leb128"),
        CoderSpec::new("zstd"),
    ];
    Schema::new(vec![
        ColumnSpec::new("f", prim(DataType::F64), vec![floats.clone()]),
        ColumnSpec::new("x", prim(DataType::F64), vec![floats.clone()]),
        ColumnSpec::new(
            "e",
            nullable(dictionary(prim(DataType::F64))),
            vec![zstd(), floats, zstd()],
        ),
        ColumnSpec::new(
            "n",
            nullable(prim(DataType::I64)),
            vec![zstd(), ints.clone()],
        ),
        ColumnSpec::new("s", LogicalType::Utf8, vec![zstd(), bytes.clone()]),
        ColumnSpec::new(
            "d",
            dictionary(LogicalType::Utf8),
            vec![zstd(), bytes, zstd()],
        ),
        ColumnSpec::new(
            "k",
            nullable(dictionary(prim(DataType::I64))),
            vec![zstd(), ints.clone(), zstd()],
        ),
        ColumnSpec::new("h", prim(DataType::I64), vec![ints]),
        ColumnSpec::new("b", nullable(LogicalType::Bool), vec![zstd(), zstd()]),
        ColumnSpec::new("c", LogicalType::Bool, vec![zstd()]),
        with_defaults("g", nullable(prim(DataType::F16))),
        with_defaults("i", nullable(LogicalType::Uuid)),
        with_defaults("j", dictionary(LogicalType::Uuid)),
        with_defaults(
            "l",
            LogicalType::Time {
                unit: TimeUnit::Millis,
            },
        ),
        with_defaults(
            "m",
            LogicalType::Duration {
                unit: TimeUnit::Micros,
            },
        ),
        with_defaults(
            "o",
            LogicalType::Decimal128 {
                precision: 30,
                scale: 2,
            },
        ),
        with_defaults(
            "p",
            LogicalType::Decimal256 {
                precision: 60,
                scale: 2,
            },
        ),
        with_defaults(
            "q",
            LogicalType::Date {
                unit: DateUnit::Days,
            },
        ),
        with_defaults(
            "r",
            nullable(LogicalType::Date {
                unit: DateUnit::Millis,
            }),
        ),
        with_defaults(
            "u",
            nullable(LogicalType::Datetime {
                unit: TimeUnit::Micros,
                timezone: Some("UTC".into()),
            }),
        ),
    ])
}

fn with_defaults(name: &str, lt: LogicalType) -> ColumnSpec {
    let encodings = protium::schema::encodings::default_encodings(&lt);
    ColumnSpec::new(name, lt, encodings)
}

/// A UUID that grows with `v`; the top bit is set for half of them.
fn uuid(v: i64) -> u128 {
    ((v + 1) as u128) * (u128::MAX / 26)
}

/// A decimal that grows with `v` and needs more than 64 bits.
const WIDE: i128 = 10i128.pow(25);

/// Milliseconds in a day.
const DAY_MS: i64 = 86_400_000;

/// A number that needs 17 digits, such as -125.61538461538461. It grows with `v`.
fn average(v: i64) -> f64 {
    (v * 97 - 12_001) as f64 / 91.0
}

/// Stripe `stripe` draws from a shifted value range, so predicates separate
/// some stripes and not others.
fn stripe_columns(rng: &mut Rng, stripe: i64, rows: usize) -> Vec<(&'static str, LogicalColumn)> {
    let base = stripe * 4;
    let f = (0..rows)
        .map(|_| match rng.range(0, 400) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => -0.0,
            4 => 0.0,
            _ => (base + rng.range(0, 6)) as f64,
        })
        .collect();
    let present: Vec<bool> = (0..rows).map(|_| rng.percent(80)).collect();
    let n = present
        .iter()
        .filter(|&&p| p)
        .map(|_| base + rng.range(0, 6))
        .collect();
    let s: Vec<String> = (0..rows)
        .map(|_| {
            let v = base + rng.range(0, 6);
            if rng.percent(5) {
                format!("v{v:02}{}", "z".repeat(300))
            } else {
                format!("v{v:02}")
            }
        })
        .collect();
    let d: Vec<String> = (0..rows)
        .map(|_| format!("v{:02}", base + rng.range(0, 6)))
        .collect();
    let k_present: Vec<bool> = (0..rows).map(|_| rng.percent(80)).collect();
    let k = k_present
        .iter()
        .filter(|&&p| p)
        .map(|_| base + rng.range(0, 6))
        .collect();
    let h = (0..rows).map(|_| rng.range(0, 2000)).collect();
    let x = (0..rows).map(|_| average(base + rng.range(0, 6))).collect();
    let e_present: Vec<bool> = (0..rows).map(|_| rng.percent(80)).collect();
    let e = e_present
        .iter()
        .filter(|&&p| p)
        .map(|_| match rng.range(0, 1000) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            _ => average(base + rng.range(0, 6)),
        })
        .collect();
    // Stripes with only false, only true, only nulls, and both.
    let b_present: Vec<bool> = (0..rows).map(|_| stripe != 2 && rng.percent(80)).collect();
    let mut booleans = |count: usize| {
        LogicalColumn::Bool(
            (0..count)
                .map(|_| stripe == 1 || (stripe > 1 && rng.percent(50)))
                .collect(),
        )
    };
    let b = booleans(b_present.iter().filter(|&&p| p).count());
    let c = booleans(rows);
    let mut draw =
        |count: usize| -> Vec<i64> { (0..count).map(|_| base + rng.range(0, 6)).collect() };
    let nulls = |value| LogicalColumn::Nullable {
        present: (0..rows).map(|row| row % 4 != 0).collect(),
        value: Box::new(value),
    };
    let present_rows = (0..rows).filter(|row| row % 4 != 0).count();
    let g = draw(present_rows)
        .into_iter()
        .enumerate()
        .map(|(row, v)| match row {
            7 if stripe == 1 => f16::NAN,
            8 if stripe == 2 => f16::INFINITY,
            9 => f16::NEG_ZERO,
            _ => f16::from_f64(v as f64),
        })
        .collect();
    let uuids = |v: Vec<i64>| -> Vec<u128> { v.into_iter().map(uuid).collect() };
    let new_types = vec![
        ("g", nulls(LogicalColumn::Primitive(ColumnData::F16(g)))),
        ("i", nulls(LogicalColumn::Uuid(uuids(draw(present_rows))))),
        (
            "j",
            LogicalColumn::Dictionary {
                dictionary: Box::new(LogicalColumn::Uuid(uuids((base..base + 6).collect()))),
                indices: draw(rows).iter().map(|v| (v - base) as u32).collect(),
            },
        ),
        ("l", LogicalColumn::Time { values: draw(rows) }),
        ("m", LogicalColumn::Duration { values: draw(rows) }),
        (
            "o",
            LogicalColumn::Decimal128 {
                values: draw(rows)
                    .iter()
                    .map(|&v| (i128::from(v) - 10) * WIDE)
                    .collect(),
            },
        ),
        (
            "p",
            LogicalColumn::Decimal256 {
                values: draw(rows)
                    .iter()
                    .map(|&v| I256::from((i128::from(v) - 10) * WIDE))
                    .collect(),
            },
        ),
        (
            "q",
            LogicalColumn::Date32 {
                values: draw(rows).iter().map(|&v| v as i32).collect(),
            },
        ),
        (
            "r",
            nulls(LogicalColumn::Date64 {
                values: draw(present_rows).iter().map(|v| v * DAY_MS).collect(),
            }),
        ),
        (
            "u",
            nulls(LogicalColumn::Datetime {
                values: draw(present_rows),
            }),
        ),
    ];
    let mut columns = vec![
        (
            "b",
            LogicalColumn::Nullable {
                present: b_present,
                value: Box::new(b),
            },
        ),
        ("c", c),
        (
            "e",
            LogicalColumn::Nullable {
                present: e_present,
                value: Box::new(LogicalColumn::dict_encode_primitive(ColumnData::F64(e)).unwrap()),
            },
        ),
        ("x", LogicalColumn::Primitive(ColumnData::F64(x))),
        ("h", LogicalColumn::Primitive(ColumnData::I64(h))),
        ("f", LogicalColumn::Primitive(ColumnData::F64(f))),
        (
            "n",
            LogicalColumn::Nullable {
                present,
                value: Box::new(LogicalColumn::Primitive(ColumnData::I64(n))),
            },
        ),
        ("s", LogicalColumn::utf8(s).unwrap()),
        ("d", LogicalColumn::dict_encode_utf8(d).unwrap()),
        (
            "k",
            LogicalColumn::Nullable {
                present: k_present,
                value: Box::new(LogicalColumn::dict_encode_primitive(ColumnData::I64(k)).unwrap()),
            },
        ),
    ];
    columns.extend(new_types);
    columns
}

fn write(path: &Path, seed: u64, pruning: bool) {
    let registry = CoderRegistry::default();
    let file = std::fs::File::create(path).unwrap();
    let mut w = ProtiumWriter::new(file, schema(), &registry)
        .unwrap()
        .with_page_rows(40);
    w = if pruning {
        w.with_bloom_filters(&["h"]).unwrap()
    } else {
        w.with_stats_disabled().with_filters_disabled()
    };
    let mut rng = Rng(seed);
    for stripe in 0..5 {
        if stripe > 0 {
            w.finish_stripe().unwrap();
        }
        for (name, col) in stripe_columns(&mut rng, stripe, 300) {
            w.write_column(name, col).unwrap();
        }
    }
    w.finish().unwrap();
}

fn predicate(rng: &mut Rng) -> String {
    let op = rng.pick(&["=", "<>", "<", "<=", ">", ">="]);
    let v = rng.range(-1, 24);
    let w = rng.range(-1, 24);
    let not = rng.pick(&["", "NOT "]);
    let truth = rng.pick(&["TRUE", "FALSE"]);
    let flag = rng.pick(&["b", "c"]);
    let literal = |column: &str, v: i64| match column {
        "g" => format!("arrow_cast({v}, 'Float16')"),
        "i" | "j" => format!("arrow_cast(X'{:032x}', 'FixedSizeBinary(16)')", uuid(v)),
        "l" => format!("arrow_cast(arrow_cast({v}, 'Int32'), 'Time32(Millisecond)')"),
        "m" => format!("arrow_cast({v}, 'Duration(Microsecond)')"),
        "q" => format!("arrow_cast(arrow_cast({v}, 'Int32'), 'Date32')"),
        "r" => format!("arrow_cast({}, 'Date64')", v * DAY_MS),
        "u" => format!("arrow_cast({v}, 'Timestamp(Microsecond, Some(\"UTC\"))')"),
        "o" => format!(
            "arrow_cast('{}.00', 'Decimal128(30, 2)')",
            (v as i128 - 10) * WIDE / 100
        ),
        _ => format!(
            "arrow_cast('{}.00', 'Decimal256(60, 2)')",
            (v as i128 - 10) * WIDE / 100
        ),
    };
    let typed = rng.pick(&["g", "i", "j", "l", "m", "o", "p", "q", "r", "u"]);
    match rng.range(0, 46) {
        25..36 => format!("{typed} {op} {}", literal(typed, v)),
        36..45 => format!(
            "{typed} {not}IN ({}, {})",
            literal(typed, v),
            literal(typed, w)
        ),
        45 => format!("{} IS {not}NULL", rng.pick(&["g", "i", "r", "u"])),
        0 => format!("f {op} {v}.0"),
        1 => format!(
            "f {op} CAST('{}' AS DOUBLE)",
            rng.pick(&["NaN", "Infinity", "-Infinity"])
        ),
        2 => format!("f {op} {}", rng.pick(&["0.0", "-0.0"])),
        3 => format!("f {not}IN ({v}.0, CAST('Infinity' AS DOUBLE))"),
        4 => format!("n {op} {v}"),
        5 => format!("n {not}IN ({v}, {w})"),
        6 => format!("n IS {not}NULL"),
        7 => format!("s {op} 'v{:02}'", v.max(0)),
        8 => format!("s {op} 'v{:02}{}'", v.max(0), "z".repeat(300)),
        9 => format!("s {not}IN ('v{:02}', 'v{:02}')", v.max(0), w.max(0)),
        10 => format!("d {op} 'v{:02}'", v.max(0)),
        11 => format!("d {not}IN ('v{:02}', 'v{:02}')", v.max(0), w.max(0)),
        12 => format!("k {op} {v}"),
        13 => format!("k {not}IN ({v}, {w})"),
        14 => format!("h {op} {}", rng.range(0, 2000)),
        15 => format!("x {op} {:?}", average(v)),
        16 => format!("x {not}IN ({:?}, {:?})", average(v), average(w)),
        17 => format!("e {op} {:?}", average(v)),
        18 => format!("e {not}IN ({:?}, {:?})", average(v), average(w)),
        19 => format!("e IS {not}NULL"),
        20 => format!("{not}{flag}"),
        21 => format!("{flag} {op} {truth}"),
        22 => format!("{flag} IS {not}{truth}"),
        23 => format!("b IS {not}NULL"),
        _ => format!("h {not}IN ({}, {})", rng.range(0, 2000), rng.range(0, 2000)),
    }
}

async fn rows(ctx: &SessionContext, sql: &str) -> Vec<String> {
    texts(&ctx.sql(sql).await.unwrap().collect().await.unwrap())
}

fn texts(batches: &[RecordBatch]) -> Vec<String> {
    let mut out = Vec::new();
    for b in batches {
        for row in 0..b.num_rows() {
            let cells: Vec<String> = b
                .columns()
                .iter()
                .map(|c| array_value_to_string(c, row).unwrap())
                .collect();
            out.push(cells.join("|"));
        }
    }
    out.sort();
    out
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// Read a whole table and register it as `in_memory`.
async fn copy_into_memory(ctx: &SessionContext, table: &str) -> Vec<RecordBatch> {
    let all = ctx.sql(&format!("SELECT * FROM {table}")).await.unwrap();
    let batches = all.collect().await.unwrap();
    let table = MemTable::try_new(batches[0].schema(), vec![batches.clone()]).unwrap();
    ctx.register_table("in_memory", Arc::new(table)).unwrap();
    batches
}

/// How many pages the scan of a plan left out after it was executed.
fn pages_skipped(plan: &Arc<dyn ExecutionPlan>) -> usize {
    match plan.as_any().downcast_ref::<ProtiumExec>() {
        Some(scan) => {
            let metrics = scan.metrics().unwrap();
            let skipped = metrics.sum_by_name("pages_skipped");
            skipped.map_or(0, |count| count.as_usize())
        }
        None => plan.children().into_iter().map(pages_skipped).sum(),
    }
}

/// Every type, every coder, groups of columns and columns with a single value: reading only
/// the pages with a match returns the same rows.
#[test]
fn pages_without_a_match_are_left_out() {
    let runtime = runtime();
    let dir = TempDir::new().unwrap();
    for sample in samples::samples() {
        let total: u64 = sample.stripes.iter().sum();
        if sample.catalog || total == 0 {
            continue;
        }
        let path = dir.path().join(sample.name);
        std::fs::write(&path, samples::write(&sample)).unwrap();
        let ctx = SessionContext::new();
        let table = ProtiumTableProvider::try_new(&path).unwrap();
        ctx.register_table("t", Arc::new(table)).unwrap();
        let mut batches = runtime.block_on(copy_into_memory(&ctx, "t"));
        batches.retain(|batch| batch.num_rows() > 0);

        let mut skipped = 0;
        let mut rng = Rng(7);
        for _ in 0..if total > 10_000 { 3 } else { 40 } {
            // A condition on one or two columns that at least one row meets.
            let batch = &batches[rng.range(0, batches.len() as i64) as usize];
            let row = rng.range(0, batch.num_rows() as i64) as usize;
            let fields = batch.schema().fields().clone();
            let of_row = |rng: &mut Rng| loop {
                let column = rng.range(0, fields.len() as i64) as usize;
                let name = fields[column].name();
                let value = array_value_to_string(batch.column(column), row).unwrap();
                break match fields[column].data_type() {
                    _ if batch.column(column).is_null(row) => format!("\"{name}\" IS NULL"),
                    ArrowType::Int64 | ArrowType::Int32 | ArrowType::UInt32 => {
                        format!("\"{name}\" = {value}")
                    }
                    ArrowType::Utf8 | ArrowType::Dictionary(..) => {
                        format!("\"{name}\" = '{value}'")
                    }
                    _ => continue,
                };
            };
            let conditions = [of_row(&mut rng), of_row(&mut rng)].join(" AND ");
            let query = format!("SELECT * FROM t WHERE {conditions}");
            let (found, expected) = runtime.block_on(async {
                let plan = ctx.sql(&query).await.unwrap();
                let plan = plan.create_physical_plan().await.unwrap();
                let found = collect(Arc::clone(&plan), ctx.task_ctx()).await.unwrap();
                skipped += pages_skipped(&plan);
                let expected = rows(&ctx, &query.replace("FROM t", "FROM in_memory")).await;
                (texts(&found), expected)
            });
            assert!(!expected.is_empty(), "{}: {query}", sample.name);
            assert_eq!(found, expected, "{}: {query}", sample.name);
        }
        assert!(skipped > 0, "{}", sample.name);
    }
}

#[test]
fn pruned_and_unpruned_queries_agree() {
    let runtime = runtime();
    let dir = TempDir::new().unwrap();
    for seed in 0..8 {
        let (pruned, full) = (
            dir.path().join("pruned.protium"),
            dir.path().join("full.protium"),
        );
        write(&pruned, seed, true);
        write(&full, seed, false);
        let ctx = SessionContext::new();
        for (name, path) in [("pruned", &pruned), ("full_scan", &full)] {
            let table = ProtiumTableProvider::try_new(path).unwrap();
            ctx.register_table(name, Arc::new(table)).unwrap();
        }
        runtime.block_on(copy_into_memory(&ctx, "full_scan"));

        let mut rng = Rng(1000 + seed);
        let mut queries: Vec<String> = (0..60)
            .map(|_| {
                let (a, b) = (predicate(&mut rng), predicate(&mut rng));
                let filter = match rng.range(0, 5) {
                    0 => format!("{a} AND {b}"),
                    1 => format!("{a} OR {b}"),
                    2 => format!("{a} AND {b} AND h < {}", rng.range(0, 40)),
                    _ => a,
                };
                let columns = rng.pick(&["*", "h, s, d", "f, n, e, b", "k", "count(*)"]);
                format!("SELECT {columns} FROM t WHERE {filter}")
            })
            .collect();
        queries.push(
            "SELECT min(f), max(f), min(x), max(x), min(n), max(n), min(s), max(s) FROM t".into(),
        );
        queries.push("SELECT count(*), count(n), count(k), count(e), min(e), max(e) FROM t".into());
        queries
            .push("SELECT min(g), max(g), count(g), min(l), max(l), min(m), max(m) FROM t".into());
        queries.push("SELECT min(o), max(o), min(p), max(p), count(i) FROM t".into());
        queries
            .push("SELECT min(q), max(q), min(r), max(r), count(r), min(u), max(u) FROM t".into());
        queries.push("SELECT min(b), max(b), count(b), min(c), max(c) FROM t".into());

        for query in &queries {
            let on = |table: &str| query.replace("FROM t", &format!("FROM {table}"));
            let (with, without, expected) = runtime.block_on(async {
                (
                    rows(&ctx, &on("pruned")).await,
                    rows(&ctx, &on("full_scan")).await,
                    rows(&ctx, &on("in_memory")).await,
                )
            });
            assert_eq!(with, expected, "seed {seed}: {query}");
            assert_eq!(without, expected, "seed {seed}: {query}");
        }
    }
}
