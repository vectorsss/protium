//! Sizes of single columns with the default pipelines: the table "Single arrays" in
//! `docs/PERFORMANCE.md`.
//!
//! ```bash
//! cargo run --release --example codec_sizes
//! ```

use protium::{ColumnData, compress, decompress};

const VALUES: usize = 10_000;

/// Random numbers that are the same in every run (SplitMix64).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut random = Random(1);
    let start = 1_700_000_000_000_i64;

    let regular = (0..VALUES as i64).map(|i| start * 1000 + i * 10_000_000);
    let late = (0..VALUES as i64).map(|i| start + i * 1000 + random.below(1000) as i64);
    let columns = [
        (
            "timestamps at equal intervals (i64)",
            ColumnData::I64(regular.collect()),
        ),
        (
            "milliseconds, one per second, each 0 to 999 ms late at random (i64)",
            ColumnData::I64(late.collect()),
        ),
    ];
    let measurements = (0..VALUES).map(|_| (2000 + random.below(300)) as f64 / 100.0);
    let measurements = ColumnData::F64(measurements.collect());
    let noise = ColumnData::U64((0..VALUES).map(|_| random.next()).collect());
    let more = [
        (
            "measurements with two decimals, 300 different ones in random order (f64)",
            measurements,
        ),
        ("random u64", noise),
    ];

    println!("| Values | Compressed | Ratio |\n|---|---:|---:|");
    for (name, column) in columns.into_iter().chain(more) {
        let bytes = compress(column.clone())?;
        if decompress(&bytes)? != column {
            return Err(format!("{name}: other values came back").into());
        }
        let ratio = (VALUES * 8) as f64 / bytes.len() as f64;
        println!("| {name} | {} bytes | {ratio:.1} × |", bytes.len());
    }
    Ok(())
}
