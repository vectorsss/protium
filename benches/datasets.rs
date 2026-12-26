//! Generated columns for the benchmarks and `tests/coders/sizes.rs`: always the same values.

// Every program uses only some of them.
#![allow(dead_code)]

pub fn timestamps_uniform(n: usize) -> Vec<i64> {
    (0..n).map(|i| 1_700_000_000 + i as i64 * 30).collect()
}

pub fn timestamps_jittered(n: usize) -> Vec<i64> {
    let mut v = 1_700_000_000i64;
    (0..n)
        .map(|i| {
            v += 30 + ((i as i64 * 2654435761) % 7);
            v
        })
        .collect()
}

pub fn measurements_gauge_f64(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| {
            let t = i as f64 * 0.01;
            ((20.0 + t.sin() * 2.0) * 10.0).round() / 10.0
        })
        .collect()
}

pub fn tags_low_cardinality_i64(n: usize, card: usize) -> Vec<i64> {
    (0..n).map(|i| (i % card) as i64).collect()
}

pub fn sorted_unique_u32(n: usize, universe: u32) -> Vec<u32> {
    use std::collections::BTreeSet;
    let mut rng = 0x13374241u32;
    let mut set = BTreeSet::new();
    while set.len() < n {
        rng = rng.wrapping_mul(1103515245).wrapping_add(12345);
        set.insert(rng % universe);
    }
    set.into_iter().collect()
}

pub fn unsigned_small_u32(n: usize, max: u32) -> Vec<u32> {
    (0..n).map(|i| (i as u32 * 13) % max).collect()
}

/// Milliseconds, 30 seconds apart with up to 5 ms more or less.
pub fn timestamps_with_noise(n: usize) -> Vec<i64> {
    let mut rng = 0xCAFE_BABE_u32;
    let mut t = 1_700_000_000_000_i64;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let jitter = ((rng >> 16) % 11) as i64 - 5;
            t += 30_000 + jitter;
            t
        })
        .collect()
}

/// Whole numbers from -120 to -40 without an order, like a signal strength in dBm.
pub fn signal_strengths(n: usize) -> Vec<i32> {
    let mut rng = 0xDEAD_BEEF_u32;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            -120 + ((rng >> 16) % 81) as i32
        })
        .collect()
}

/// Sorted, 1 to 7 apart.
pub fn sorted_ids(n: usize) -> Vec<u32> {
    let mut rng = 0x1337_4241_u32;
    let mut v: u32 = 0;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            v = v.saturating_add(1 + (rng >> 16) % 7);
            v
        })
        .collect()
}

/// Nothing can make these smaller.
pub fn random_u64(n: usize) -> Vec<u64> {
    let mut rng = 0xFEED_FACE_CAFE_BABE_u64;
    (0..n)
        .map(|_| {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            rng
        })
        .collect()
}

/// Every value is close to the one before, with all digits of an `f64`.
pub fn prices(n: usize) -> Vec<f64> {
    let mut rng = 0x01BC_DEF0_u32;
    let mut price: f64 = 100.0;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let delta = ((rng >> 16) as f64 / 32768.0 - 0.5) * 0.1;
            price += delta;
            price
        })
        .collect()
}

/// From 0 to 1000, with all digits of an `f64` and without an order.
pub fn random_f64(n: usize) -> Vec<f64> {
    let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
    (0..n)
        .map(|_| {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (rng as f64 / u64::MAX as f64) * 1000.0
        })
        .collect()
}

/// Five texts, most of them `INFO`.
pub fn log_levels(n: usize) -> Vec<String> {
    let levels = ["DEBUG", "INFO", "WARN", "ERROR", "FATAL"];
    let weights = [2u32, 80, 10, 7, 1];
    let total: u32 = weights.iter().sum();
    let mut rng = 0x1234_u32;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let r = (rng >> 16) % total;
            let mut acc = 0u32;
            for (i, &w) in weights.iter().enumerate() {
                acc += w;
                if r < acc {
                    return levels[i].to_string();
                }
            }
            levels[1].to_string()
        })
        .collect()
}

/// 100 different texts of about 50 bytes.
pub fn user_agents(n: usize) -> Vec<String> {
    let uas: Vec<String> = (0..100)
        .map(|i| {
            format!(
                "Mozilla/5.0 (Client{i}) Gecko/20100101 Firefox/{}.0",
                100 + i
            )
        })
        .collect();
    let mut rng = 0xC0FF_EE00_u32;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            uas[((rng >> 16) as usize) % uas.len()].clone()
        })
        .collect()
}

/// Five sentences with other numbers in every row.
pub fn log_messages(n: usize) -> Vec<String> {
    let templates = [
        "request_id={} completed status=200 latency_ms={}",
        "user={} logged_in from_ip={} session={}",
        "query_id={} rows={} duration_ms={}",
        "cache miss key={} fallback=db duration_ms={}",
        "connection timeout peer={} elapsed_ms={}",
    ];
    let mut rng = 0xFACE_FEED_u32;
    (0..n)
        .map(|i| {
            rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let tmpl = templates[((rng >> 16) as usize) % templates.len()];
            let mut out = String::with_capacity(tmpl.len() + 32);
            let mut placeholders_seen = 0;
            for part in tmpl.split("{}") {
                out.push_str(part);
                if placeholders_seen < tmpl.matches("{}").count() {
                    rng = rng.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    out.push_str(&((i as u32).wrapping_add(rng >> 20) % 100000).to_string());
                    placeholders_seen += 1;
                }
            }
            out
        })
        .collect()
}

/// Random UUIDs as text.
pub fn uuids(n: usize) -> Vec<String> {
    let mut rng = 0x0123_4567_89AB_CDEF_u64;
    (0..n)
        .map(|_| {
            let mut lcg = || {
                rng = rng
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                rng
            };
            let a = lcg();
            let b = lcg();
            format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                (a >> 32) & 0xffff_ffff,
                (a >> 16) & 0xffff,
                a & 0xffff,
                (b >> 48) & 0xffff,
                b & 0xffff_ffff_ffff
            )
        })
        .collect()
}
