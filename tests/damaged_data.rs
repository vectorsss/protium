//! Damaged data gives errors, or other values where nothing can tell. It never panics and
//! never asks for much more memory than the data can need.

use protium::{CoderRegistry, CoderSpec, ColumnData, DataType, EncodedPages, StageCoder, f16};

/// A small random number generator, so that every run tests the same.
struct Random(u64);

impl Random {
    /// A number below `end`.
    fn below(&mut self, end: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        ((self.0 >> 33) as usize) % end.max(1)
    }

    /// Change `bytes` in one of the ways in which data gets damaged.
    fn damage(&mut self, bytes: &mut Vec<u8>) {
        let len = bytes.len();
        let at = self.below(len);
        match self.below(8) {
            0..=2 if len > 0 => bytes[at] ^= 1 << self.below(8),
            3 if len > 0 => bytes[at] = [0, 0x7f, 0x80, 0xff][self.below(4)],
            4 => bytes.truncate(at),
            5 => bytes.extend((0..1 + self.below(12)).map(|i| (at * i) as u8)),
            6 if len > 0 => {
                bytes.remove(at);
            }
            // Often the first bytes have the lengths.
            _ if len > 0 => bytes[at % 12 % len] = self.below(256) as u8,
            _ => bytes.push(at as u8),
        }
    }
}

/// Values that suit at least some of the coders, of type `t`.
fn samples(t: DataType) -> Vec<ColumnData> {
    macro_rules! integers {
        ($variant:ident, $type:ty) => {
            vec![
                ColumnData::$variant((0..300).map(|i| (i / 3) as $type).collect()),
                ColumnData::$variant((0..300).map(|i| (i * i * 7 % 101) as $type).collect()),
                ColumnData::$variant(vec![5; 300]),
                ColumnData::$variant(vec![<$type>::MAX, 0, 1]),
                ColumnData::$variant(vec![]),
            ]
        };
    }
    macro_rules! floats {
        ($variant:ident, $convert:expr) => {
            vec![
                ColumnData::$variant((0..300).map(|i| $convert(f64::from(i) / 10.0)).collect()),
                ColumnData::$variant((0..300).map(|i| $convert(f64::from(i).sin())).collect()),
                ColumnData::$variant([f64::NAN, -0.0, 1e300, 0.1].map($convert).to_vec()),
                ColumnData::$variant(vec![]),
            ]
        };
    }
    match t {
        DataType::I8 => integers!(I8, i8),
        DataType::I16 => integers!(I16, i16),
        DataType::I32 => integers!(I32, i32),
        DataType::I64 => integers!(I64, i64),
        DataType::U8 => integers!(U8, u8),
        DataType::U16 => integers!(U16, u16),
        DataType::U32 => integers!(U32, u32),
        DataType::U64 => integers!(U64, u64),
        DataType::F16 => floats!(F16, f16::from_f64),
        DataType::F32 => floats!(F32, |x| x as f32),
        DataType::F64 => floats!(F64, |x| x),
        DataType::Bytes => {
            let times = |step: u32| -> Vec<u8> {
                let time = |i| format!("2026-03-{:02} 12:{:02}:07", i / 60 % 28 + 1, i % 60);
                (0..300).flat_map(|i| time(i * step).into_bytes()).collect()
            };
            vec![
                ColumnData::Bytes(times(1)),
                ColumnData::Bytes(times(17)),
                ColumnData::Bytes((0..4096u32).map(|i| ((i * i) >> 3) as u8).collect()),
                ColumnData::Bytes(vec![7; 3200]),
                ColumnData::Bytes(vec![]),
            ]
        }
    }
}

const TYPES: [DataType; 12] = [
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
    DataType::Bytes,
];

fn encode(coder: &StageCoder, data: &ColumnData) -> Option<ColumnData> {
    match coder {
        StageCoder::NonBlock(coder) => coder.encode(data).ok(),
        StageCoder::Block(coder) => coder.encode_block(data).ok(),
    }
}

/// The most values that a few hundred damaged bytes can stand for.
const MOST_VALUES: usize = 1 << 25;

fn decode(coder: &StageCoder, data: &ColumnData) {
    let decoded = match coder {
        StageCoder::NonBlock(coder) => coder.decode(data),
        StageCoder::Block(coder) => coder.decode_block(data),
    };
    if let Ok(decoded) = decoded {
        assert!(decoded.len() <= MOST_VALUES, "{} values", decoded.len());
    }
}

#[test]
fn damaged_blocks() {
    let registry = CoderRegistry::default();
    let mut ids: Vec<&str> = registry.ids().collect();
    ids.sort_unstable();
    let mut random = Random(1);
    for id in ids {
        let mut tested = 0;
        for t in TYPES {
            let mut spec = CoderSpec::new(id);
            if id == "bitpack_fixed" {
                spec = spec.with_param("width", 7);
            }
            let Ok(coder) = registry.build(&spec, t) else {
                continue;
            };
            for sample in samples(t) {
                let block = match encode(&coder, &sample) {
                    Some(ColumnData::Bytes(block)) => block,
                    Some(_) => continue,
                    None => vec![1; 100],
                };
                tested += 1;
                for _ in 0..150 {
                    let mut damaged = block.clone();
                    for _ in 0..1 + random.below(3) {
                        random.damage(&mut damaged);
                    }
                    decode(&coder, &ColumnData::Bytes(damaged));
                }
            }
        }
        let to_bytes = !["delta", "delta_of_delta", "deltamin", "rle"].contains(&id);
        assert_eq!(tested > 0, to_bytes, "{id}");
    }
}

#[test]
fn damaged_pages() {
    let registry = CoderRegistry::default();
    let mut random = Random(2);
    let mut with_shared_parts = Vec::new();
    for id in ["pcodec", "decimal_float", "datetime_text", "uuid", "zstd"] {
        for t in TYPES {
            let Ok(StageCoder::Block(coder)) = registry.build(&CoderSpec::new(id), t) else {
                continue;
            };
            for sample in samples(t) {
                let pages = vec![sample.clone(); 3];
                let Ok(EncodedPages { shared, pages }) = coder.encode_pages(&pages) else {
                    continue;
                };
                if shared.is_empty() {
                    continue;
                }
                with_shared_parts.push(id);
                for _ in 0..150 {
                    let mut shared = shared.clone();
                    let mut pages = pages.clone();
                    if random.below(2) == 0 {
                        random.damage(&mut shared);
                    }
                    let page = random.below(3);
                    if let ColumnData::Bytes(page) = &mut pages[page] {
                        random.damage(page);
                    }
                    if shared.is_empty() {
                        continue;
                    }
                    for page in coder.decode_pages(&shared, &pages).into_iter().flatten() {
                        assert!(page.len() <= MOST_VALUES, "{id}: {} values", page.len());
                    }
                }
            }
        }
    }
    with_shared_parts.dedup();
    assert_eq!(
        with_shared_parts,
        ["pcodec", "decimal_float", "datetime_text", "uuid", "zstd"]
    );
}
