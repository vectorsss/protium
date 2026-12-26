//! Damaged data gives errors, or other values where nothing can tell. It never panics and
//! never asks for much more memory than the data can need.

#[path = "common/random.rs"]
mod random;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use protium::{
    BlockCoder, CoderRegistry, CoderSpec, ColumnData, DataType, EncodedPages, NumbersMut,
    StageCoder, f16,
};
use random::Random;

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

/// The largest piece of memory that anything asked for.
static LARGEST: AtomicUsize = AtomicUsize::new(0);

struct Watched;

// SAFETY: all the work is left to the allocator of the system.
unsafe impl GlobalAlloc for Watched {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, old: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        LARGEST.fetch_max(size, Ordering::Relaxed);
        unsafe { System.realloc(old, layout, size) }
    }
    unsafe fn dealloc(&self, old: *mut u8, layout: Layout) {
        unsafe { System.dealloc(old, layout) }
    }
}

#[global_allocator]
static WATCHED: Watched = Watched;

/// A few hundred damaged bytes can stand for a run of 2^24 values, but not for more.
fn check_memory(id: &str) {
    let largest = LARGEST.swap(0, Ordering::Relaxed);
    assert!(largest <= 1 << 28, "{id} asked for {largest} bytes");
}

fn decode(coder: &StageCoder, data: &ColumnData) {
    let _ = match coder {
        StageCoder::NonBlock(coder) => coder.decode(data),
        StageCoder::Block(coder) => coder.decode_block(data),
    };
    check_memory(coder.id());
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

/// Joining the pages and filling memory with them must give the same values, or both fail.
fn join_and_fill(coder: &dyn BlockCoder, shared: &[u8], pages: &[ColumnData], count: usize) {
    let joined = coder.decode_joined(shared, pages);
    // The first values are the same when the others are left out.
    for part in [0, 1, count / 7, count / 2 + 1, count, count + 1] {
        let start = coder.decode_start(shared, pages, part);
        if let Ok(joined) = &joined {
            let start = start.unwrap();
            assert!(start.len() >= part.min(joined.len()), "{}", coder.id());
            let joined = joined.slice(0, start.len()).unwrap();
            assert_eq!(
                format!("{start:?}"),
                format!("{joined:?}"),
                "{}",
                coder.id()
            );
        }
    }
    macro_rules! fill {
        ($($name:ident($ty:ty)),*) => {
            match coder.accepted_input_type() {
                $(DataType::$name => {
                    let mut out = vec![<$ty>::default(); count];
                    let filled = coder.decode_into(shared, pages, NumbersMut::$name(&mut out));
                    filled.map(|()| ColumnData::$name(out))
                })*
                DataType::Bytes => return,
            }
        };
    }
    let filled = fill!(
        I8(i8),
        I16(i16),
        I32(i32),
        I64(i64),
        U8(u8),
        U16(u16),
        U32(u32),
        U64(u64),
        F16(f16),
        F32(f32),
        F64(f64)
    );
    // Debug output treats all NaN as equal.
    match (joined, filled) {
        (Ok(joined), Ok(filled)) => assert_eq!(format!("{joined:?}"), format!("{filled:?}")),
        (Ok(joined), Err(_)) => assert_ne!(joined.len(), count, "{}", coder.id()),
        (Err(_), filled) => assert!(filled.is_err(), "{}", coder.id()),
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
                join_and_fill(&*coder, &shared, &pages, 3 * sample.len());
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
                    let _ = coder.decode_pages(&shared, &pages);
                    join_and_fill(&*coder, &shared, &pages, 3 * sample.len());
                    check_memory(id);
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
