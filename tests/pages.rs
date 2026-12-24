//! Pages of a column that are decoded on their own.

use arbtest::arbtest;
use protium::{CoderRegistry, CoderSpec, ColumnData, DataType, Pipeline, f16};

fn pipeline(data_type: DataType, ids: &[&str]) -> Pipeline {
    let registry = CoderRegistry::default();
    let mut stages = Vec::new();
    let mut input = data_type;
    for id in ids {
        let stage = registry.build(&CoderSpec::new(*id), input).unwrap();
        input = stage.produced_output_type();
        stages.push(stage);
    }
    Pipeline::new(data_type, stages).unwrap()
}

/// Every pipeline that is used for a type.
fn pipelines(data: &ColumnData) -> Vec<Vec<&'static str>> {
    let mut pipelines = vec![];
    match data.data_type() {
        DataType::Bytes => {
            pipelines = vec![
                vec!["zstd"],
                vec!["lz4"],
                vec!["snappy"],
                vec!["datetime_text"],
            ];
            if data.len().is_multiple_of(16) {
                pipelines.push(vec!["uuid"]);
            }
        }
        DataType::F16 => pipelines.push(vec!["pcodec"]),
        DataType::F32 | DataType::F64 => {
            pipelines = vec![
                vec!["pcodec"],
                vec!["decimal_float"],
                vec!["gorilla", "zstd"],
            ];
        }
        data_type => {
            pipelines.push(vec!["pcodec"]);
            pipelines.push(vec!["pcodec", "zstd"]);
            pipelines.push(vec!["leb128", "zstd"]);
            pipelines.push(vec!["delta", "leb128", "lz4"]);
            pipelines.push(vec!["rle", "leb128", "zstd"]);
            pipelines.push(vec!["delta_of_delta", "leb128", "zstd"]);
            if data_type.is_unsigned_integer() {
                pipelines.push(vec!["bitpack_auto", "zstd"]);
                pipelines.push(vec!["deltamin", "bitpack_auto", "zstd"]);
            }
        }
    }
    pipelines
}

/// Encode `data` in pages that end at `ends`, and decode them together and one by one.
fn check(data: &ColumnData, ends: &[usize]) {
    let mut start = 0;
    let mut pages = Vec::new();
    for &end in ends {
        pages.push(data.slice(start, end - start).unwrap());
        start = end;
    }
    assert_eq!(start, data.len());
    // Debug output tells -0.0 from 0.0 and treats all NaN as equal.
    let same = |a: &ColumnData, b: &ColumnData| assert_eq!(format!("{a:?}"), format!("{b:?}"));
    for ids in pipelines(data) {
        let pipeline = pipeline(data.data_type(), &ids);
        let (shared, bytes) = pipeline.encode_pages(pages.clone()).unwrap();
        let back = pipeline.decode_pages(&shared, bytes.clone()).unwrap();
        assert_eq!(back.len(), pages.len());
        for i in (0..pages.len()).rev() {
            same(&back[i], &pages[i]);
            let one = pipeline.decode_pages(&shared, vec![bytes[i].clone()]);
            same(&one.unwrap()[0], &pages[i]);
        }

        // Wrong bytes are an error or give wrong values, but nothing worse. A page is
        // enough to find that out.
        let Some(first) = bytes.iter().find(|page| !page.is_empty()) else {
            continue;
        };
        let decode = |shared: &[u8], page: &[u8]| {
            let _ = pipeline.decode_pages(shared, vec![page.to_vec()]);
        };
        for at in (0..shared.len()).step_by(shared.len() / 20 + 1) {
            decode(&shared[..at], first);
            let mut shared = shared.clone();
            shared[at] ^= 1 << (at % 8);
            decode(&shared, first);
        }
        for at in (0..first.len()).step_by(first.len() / 20 + 1) {
            decode(&shared, &first[..at]);
            let mut page = first.clone();
            page[at] ^= 1 << (at % 8);
            decode(&shared, &page);
        }
    }
}

/// Up to six pages, of which some are empty.
fn cut(u: &mut arbtest::arbitrary::Unstructured, len: usize, step: usize) -> Vec<usize> {
    let count = u.int_in_range(1..=6).unwrap_or(1);
    let mut ends: Vec<usize> = (1..count)
        .map(|_| u.int_in_range(0..=len / step).unwrap_or(0) * step)
        .collect();
    ends.push(len);
    ends.sort_unstable();
    ends
}

#[test]
fn arbitrary_pages_come_back() {
    macro_rules! numbers {
        ($u:ident, $($variant:ident($ty:ty)),*) => {
            $(
                let values: Vec<$ty> = $u.arbitrary()?;
                check(&ColumnData::$variant(values.clone()), &cut($u, values.len(), 1));
            )*
        };
    }
    arbtest(|u| {
        numbers!(
            u,
            I8(i8),
            I16(i16),
            I32(i32),
            I64(i64),
            U8(u8),
            U16(u16),
            U32(u32),
            U64(u64),
            F32(f32),
            F64(f64),
            Bytes(u8)
        );
        let bits: Vec<u16> = u.arbitrary()?;
        let values: Vec<f16> = bits.into_iter().map(f16::from_bits).collect();
        check(&ColumnData::F16(values.clone()), &cut(u, values.len(), 1));
        Ok(())
    });
}

fn even(len: usize, page: usize) -> Vec<usize> {
    (0..len.div_ceil(page))
        .map(|i| ((i + 1) * page).min(len))
        .collect()
}

#[test]
fn long_columns_come_back() {
    let n = 40_000;
    let numbers = |f: fn(i64) -> i64| (0..n).map(f).collect::<Vec<i64>>();
    let decimals = |digits: i32| -> Vec<f64> {
        let scale = 10f64.powi(digits);
        numbers(|i| i * i % 100_003)
            .iter()
            .map(|&i| i as f64 / scale)
            .collect()
    };
    let mut mostly_decimals = decimals(2);
    for i in (0..mostly_decimals.len()).step_by(777) {
        mostly_decimals[i] = [f64::NAN, -0.0, 1.0 / 3.0, f64::INFINITY][i % 4];
    }
    // Significant digits, as with `%g`.
    let digits = numbers(|i| i * 7919 % 100_000);
    let digits = digits
        .iter()
        .enumerate()
        .map(|(i, &m)| m as f64 / [1.0, 10.0, 1000.0, 100_000.0][i % 4]);
    let time = |i: usize| {
        let fraction = match i % 10 {
            0 => String::new(),
            digit => format!(".{digit}00{digit}"),
        };
        format!(
            "2024-02-{:02} 10:00:{:02}{fraction}",
            i / 100 % 28 + 1,
            i % 60
        )
    };
    for data in [
        ColumnData::I64(numbers(|i| i * 1000)),
        ColumnData::I64(numbers(|_| 7)),
        ColumnData::U32((0..40_000).map(|i| i / 7 % 90).collect()),
        ColumnData::F64(decimals(3)),
        ColumnData::F32(decimals(1).iter().map(|&x| x as f32).collect()),
        ColumnData::F64(mostly_decimals),
        ColumnData::F64(digits.collect()),
        ColumnData::F64(numbers(|i| i).iter().map(|&i| (i as f64).sin()).collect()),
    ] {
        check(&data, &even(data.len(), 16_384));
        check(&data, &even(data.len(), 3_000));
    }

    // Text, whose pages do not have equal lengths.
    let texts: [Vec<String>; 3] = [
        (0..9_000).map(time).collect(),
        (0..9_000)
            .map(|i| format!("https://example.org/{}/", i * i % 1013))
            .collect(),
        // Not all of them are times.
        (0..9_000)
            .map(|i| if i == 8_000 { "?".into() } else { time(i) })
            .collect(),
    ];
    for texts in texts {
        let mut ends = Vec::new();
        let mut bytes = Vec::new();
        for page in texts.chunks(2_000) {
            bytes.extend(page.concat().into_bytes());
            ends.push(bytes.len());
        }
        check(&ColumnData::Bytes(bytes), &ends);
    }

    let uuid = |i: u128| {
        i.wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835)
            .to_be_bytes()
    };
    for distinct in [7, u128::MAX] {
        let bytes = (0..5_000).flat_map(|i| uuid(i % distinct)).collect();
        check(&ColumnData::Bytes(bytes), &even(80_000, 16 * 1_024));
    }
}

/// What the pages have in common is stored once.
#[test]
fn pages_share_what_they_have_in_common() {
    let size = |data: &ColumnData, id: &str, page: usize| {
        let pipeline = pipeline(data.data_type(), &[id]);
        let ends = even(data.len(), page);
        let mut start = 0;
        let pages = ends.iter().map(|&end| {
            let page = data.slice(start, end - start).unwrap();
            start = end;
            page
        });
        let pages: Vec<_> = pages.collect();
        let (shared, bytes) = pipeline.encode_pages(pages.clone()).unwrap();
        let together = shared.len() + bytes.iter().map(Vec::len).sum::<usize>();
        let alone = pages.into_iter().map(|page| {
            let ColumnData::Bytes(bytes) = pipeline.encode(page).unwrap() else {
                panic!();
            };
            bytes.len()
        });
        (together, alone.sum::<usize>())
    };

    let words = |i: usize| format!("word{:x};", i.wrapping_mul(0x9e37_79b9) % 4001);
    let text = ColumnData::Bytes((0..60_000).flat_map(|i| words(i).into_bytes()).collect());
    let uuid = |i: u128| (i % 500).wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835);
    let devices = ColumnData::Bytes((0..8_000).flat_map(|i| uuid(i).to_be_bytes()).collect());
    let skewed = |i: u64| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 50 >> (i * 7 % 11);
    let numbers = ColumnData::U64((0..32_000).map(skewed).collect());
    let floats = (0..32_000).map(|i| skewed(i) as f64 / 100.0).collect();
    for (data, id, page) in [
        (&text, "zstd", 32 * 1024),
        (&text, "datetime_text", 32 * 1024),
        (&devices, "uuid", 16 * 1024),
        (&numbers, "pcodec", 2_000),
        (&ColumnData::F64(floats), "decimal_float", 2_000),
    ] {
        let (together, alone) = size(data, id, page);
        assert!(together * 100 < alone * 97, "{id}: {together} {alone}");
    }
}

#[test]
fn equal_pages_give_equal_bytes() {
    // zstd compresses a page differently if it lies right behind its prefix in memory.
    // Here it does without spare capacity, at least with some allocators.
    let pipeline = pipeline(DataType::Bytes, &["zstd"]);
    let page = |n: u32, spare: usize| {
        let row = |i: u32| match (n * 16_384 + i).wrapping_mul(2_654_435_761) >> 22 {
            0..8 => b'E',
            8..40 => b'D',
            _ => b'T',
        };
        let mut bytes = Vec::with_capacity(16_384 + spare);
        bytes.extend((0..16_384).map(row));
        ColumnData::Bytes(bytes)
    };
    let encode = |spare: usize| {
        let pages = (0..4).map(|n| page(n, spare)).collect();
        pipeline.encode_pages(pages).unwrap()
    };
    assert!(encode(0) == encode(4096));
}
