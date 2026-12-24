use foldhash::HashMap;
use pco::data_types::Number;

use crate::core::coder::{BlockCoder, Coder, CoderKind, ColumnData, DataType, EncodedPages};
use crate::core::error::{ProtiumError, Result};
use crate::core::sections::{
    Paged, push_last_paged, push_paged, push_section, take_paged, take_section,
};

use super::pco_chunks::{self, decompress_pages};
use super::pcodec::Pcodec;

const ID: &str = "uuid";
const BYTES: usize = 16;

/// More distinct UUIDs than this are not worth a dictionary.
const MAX_DISTINCT: usize = 1 << 16;

/// First byte of a block: what follows.
const HALVES: u8 = 0;
const DICTIONARY: u8 = 1;

/// UUIDs of 16 bytes each, which either are nearly random, start with a time, or
/// repeat, such as the id of a device.
///
/// Layouts, of which a block has the smaller one:
/// - `[0][halves]`
/// - `[1][length of the indices: u32 LE][indices][halves]`, with each UUID once and an
///   index per row.
///
/// Pages have the same layout. They share its number and, before what the indices or the
/// halves share, the length of the dictionary and the dictionary as halves:
///
/// ```text
/// shared: [0] [upper halves, with length] [lower halves]
/// page:       [upper halves, with length] [lower halves]
/// shared: [1] [dictionary, with length] [indices]
/// page:                                 [indices]
/// ```
///
/// Lengths in pages are varints. The halves are `[length of the upper halves: u32 LE][upper halves][lower halves]`.
/// All parts are encoded with [`Pcodec`]. The version of a UUID, which is the same in
/// most columns, is moved to the top of its upper half. Between the other bits it would
/// cost 4 bits per UUID.
pub struct UuidCoder {
    halves: Pcodec,
    indices: Pcodec,
}

impl UuidCoder {
    /// Create the coder.
    pub fn new() -> Result<Self> {
        Ok(Self {
            halves: Pcodec::new(DataType::U64, None)?,
            indices: Pcodec::new(DataType::U32, None)?,
        })
    }

    fn encode_halves(&self, uuids: &[u128]) -> Result<Vec<u8>> {
        let (high, low) = split(uuids);
        let high = bytes(self.halves.encode_block(&ColumnData::U64(high))?)?;
        let low = bytes(self.halves.encode_block(&ColumnData::U64(low))?)?;
        with_length(high, &low)
    }

    fn decode_halves(&self, src: &[u8]) -> Result<Vec<u128>> {
        let (high, low) = split_at_length(src)?;
        let half = |part| match self.halves.decode_block(&part)? {
            ColumnData::U64(v) => Ok(v),
            _ => Err(corrupted("unexpected type")),
        };
        let (high, low) = (half(high)?, half(low)?);
        if high.len() != low.len() {
            return Err(corrupted("the halves differ in length"));
        }
        Ok(join(&high, &low))
    }
}

fn from_bytes(src: &[u8]) -> Result<Vec<u128>> {
    let (chunks, rest) = src.as_chunks::<BYTES>();
    if !rest.is_empty() {
        return Err(ProtiumError::CoderFailed {
            coder: ID.into(),
            reason: format!("{} bytes are not a whole number of UUIDs", src.len()),
        });
    }
    Ok(chunks.iter().map(|&b| u128::from_be_bytes(b)).collect())
}

fn to_bytes(uuids: &[u128]) -> ColumnData {
    ColumnData::Bytes(uuids.iter().flat_map(|v| v.to_be_bytes()).collect())
}

/// The values of a dictionary for some rows.
fn look_up(values: &[u128], indices: &[u32]) -> Result<Vec<u128>> {
    let uuids = indices.iter().map(|&i| values.get(i as usize).copied());
    uuids
        .collect::<Option<_>>()
        .ok_or_else(|| corrupted("index outside of the dictionary"))
}

fn paged<T: Number>(pages: &[impl AsRef<[T]>]) -> Result<Paged> {
    let pages: Vec<&[T]> = pages.iter().map(AsRef::as_ref).collect();
    pco_chunks::compress_pages(ID, &pages, &pco_chunks::config(None))
}

/// The distinct values in ascending order and the index of each row, or `None` if
/// there are too many of them.
fn dictionary(xs: &[u128]) -> Option<(Vec<u128>, Vec<u32>)> {
    let limit = (xs.len() / 2).min(MAX_DISTINCT);
    let mut slots: HashMap<u128, u32> = HashMap::default();
    for &x in xs {
        slots.insert(x, 0);
        if slots.len() > limit {
            return None;
        }
    }
    let mut values: Vec<u128> = slots.keys().copied().collect();
    values.sort_unstable();
    for (slot, value) in (0..).zip(&values) {
        slots.insert(*value, slot);
    }
    let indices = xs.iter().map(|x| slots[x]).collect();
    Some((values, indices))
}

fn split(uuids: &[u128]) -> (Vec<u64>, Vec<u64>) {
    uuids
        .iter()
        .map(|&v| {
            let high = (v >> 64) as u64;
            let version = high >> 12 & 0xf;
            (version << 60 | high >> 16 << 12 | high & 0xfff, v as u64)
        })
        .unzip()
}

/// The inverse of [`split`].
fn join(high: &[u64], low: &[u64]) -> Vec<u128> {
    high.iter()
        .zip(low)
        .map(|(&high, &low)| {
            let version = high >> 60;
            let high = high << 4 >> 16 << 16 | version << 12 | high & 0xfff;
            u128::from(high) << 64 | u128::from(low)
        })
        .collect()
}

/// `[length of a: u32 LE][a][b]`
fn with_length(a: Vec<u8>, b: &[u8]) -> Result<Vec<u8>> {
    let len = u32::try_from(a.len()).map_err(|_| ProtiumError::CoderFailed {
        coder: ID.into(),
        reason: "more than 4 GB in one block".into(),
    })?;
    let mut out = len.to_le_bytes().to_vec();
    out.extend_from_slice(&a);
    out.extend_from_slice(b);
    Ok(out)
}

/// The inverse of [`with_length`].
fn split_at_length(src: &[u8]) -> Result<(ColumnData, ColumnData)> {
    src.split_first_chunk::<4>()
        .and_then(|(len, rest)| rest.split_at_checked(u32::from_le_bytes(*len) as usize))
        .map(|(a, b)| (ColumnData::Bytes(a.to_vec()), ColumnData::Bytes(b.to_vec())))
        .ok_or_else(|| corrupted("truncated block"))
}

fn bytes(data: ColumnData) -> Result<Vec<u8>> {
    match data {
        ColumnData::Bytes(b) => Ok(b),
        _ => Err(not_bytes()),
    }
}

fn not_bytes() -> ProtiumError {
    ProtiumError::RuntimeType {
        coder: ID.into(),
        expected: DataType::Bytes,
    }
}

fn corrupted(reason: &str) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: ID.into(),
        reason: reason.into(),
    }
}

impl Coder for UuidCoder {
    fn id(&self) -> &'static str {
        ID
    }
    fn kind(&self) -> CoderKind {
        CoderKind::Block
    }
    fn accepted_input_type(&self) -> DataType {
        DataType::Bytes
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
}

impl BlockCoder for UuidCoder {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let uuids = from_bytes(input.as_bytes(ID)?)?;
        let mut out = vec![HALVES];
        out.extend(self.encode_halves(&uuids)?);
        if let Some((values, indices)) = dictionary(&uuids) {
            let indices = bytes(self.indices.encode_block(&ColumnData::U32(indices))?)?;
            let block = with_length(indices, &self.encode_halves(&values)?)?;
            if block.len() + 1 < out.len() {
                out = vec![DICTIONARY];
                out.extend(block);
            }
        }
        Ok(ColumnData::Bytes(out))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let ColumnData::Bytes(src) = input else {
            return Err(not_bytes());
        };
        let uuids = match src.split_first() {
            Some((&HALVES, body)) => self.decode_halves(body)?,
            Some((&DICTIONARY, body)) => {
                let (indices, values) = split_at_length(body)?;
                let values = self.decode_halves(&bytes(values)?)?;
                let ColumnData::U32(indices) = self.indices.decode_block(&indices)? else {
                    return Err(corrupted("unexpected type"));
                };
                look_up(&values, &indices)?
            }
            _ => return Err(corrupted("unknown layout")),
        };
        Ok(to_bytes(&uuids))
    }

    fn encode_pages(&self, pages: &[ColumnData]) -> Result<EncodedPages> {
        let pages = pages.iter().map(|page| from_bytes(page.as_bytes(ID)?));
        let pages = pages.collect::<Result<Vec<_>>>()?;
        let (high, low): (Vec<_>, Vec<_>) = pages.iter().map(|page| split(page)).unzip();
        let mut best = (vec![HALVES], vec![Vec::new(); pages.len()]);
        push_paged(&mut best, &paged(&high)?);
        push_last_paged(&mut best, &paged(&low)?);

        if let Some((values, indices)) = dictionary(&pages.concat()) {
            let mut indices = &indices[..];
            let of_pages = pages.iter().map(|page| {
                let (of_page, rest) = indices.split_at(page.len());
                indices = rest;
                of_page
            });
            let of_pages: Vec<_> = of_pages.collect();
            let mut other = (vec![DICTIONARY], vec![Vec::new(); pages.len()]);
            push_section(&mut other.0, &self.encode_halves(&values)?);
            push_last_paged(&mut other, &paged(&of_pages)?);
            let size =
                |(shared, pages): &Paged| shared.len() + pages.iter().map(Vec::len).sum::<usize>();
            if size(&other) < size(&best) {
                best = other;
            }
        }
        Ok(EncodedPages::new(best.0, best.1))
    }

    fn decode_pages(&self, shared: &[u8], pages: &[ColumnData]) -> Result<Vec<ColumnData>> {
        let pages = pages.iter().map(|page| page.as_bytes(ID));
        let mut pages = pages.collect::<Result<Vec<_>>>()?;
        let uuids: Vec<Vec<u128>> = match shared.split_first() {
            Some((&HALVES, mut shared)) => {
                let (high_shared, high) = take_paged(ID, &mut shared, &mut pages)?;
                let high = decompress_pages::<u64>(ID, high_shared, &high)?;
                let low = decompress_pages::<u64>(ID, shared, &pages)?;
                let halves = high.iter().zip(&low);
                halves
                    .map(|(high, low)| {
                        let same = high.len() == low.len();
                        same.then(|| join(high, low))
                            .ok_or_else(|| corrupted("the halves differ in length"))
                    })
                    .collect::<Result<_>>()?
            }
            Some((&DICTIONARY, mut shared)) => {
                let values = self.decode_halves(take_section(ID, &mut shared)?)?;
                let indices = decompress_pages::<u32>(ID, shared, &pages)?;
                let uuids = indices.iter().map(|indices| look_up(&values, indices));
                uuids.collect::<Result<_>>()?
            }
            _ => return Err(corrupted("unknown layout")),
        };
        Ok(uuids.iter().map(|uuids| to_bytes(uuids)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values without any pattern.
    fn scrambled(i: u64) -> u128 {
        let x = u128::from(i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835);
        (x ^ x >> 67).wrapping_mul(0xbf58_476d_1ce4_e5b9_94d0_49bb_1331_11eb)
    }

    fn encoded(xs: &[u128]) -> Vec<u8> {
        let coder = UuidCoder::new().unwrap();
        let input = ColumnData::Bytes(xs.iter().flat_map(|x| x.to_be_bytes()).collect());
        let out = coder.encode_block(&input).unwrap();
        assert_eq!(coder.decode_block(&out).unwrap(), input);
        bytes(out).unwrap()
    }

    #[test]
    fn every_bit_survives_the_split() {
        let mut values = vec![0, u128::MAX, 0x0198_c3a4_5e6f_7abc_8def_0123_4567_89ab];
        values.extend((0..128).map(|bit| 1u128 << bit));
        let (high, low) = split(&values);
        assert_eq!(join(&high, &low), values);
        // The version comes first.
        assert_eq!(high[2], 0x7019_8c3a_45e6_fabc);
    }

    #[test]
    fn picks_the_smaller_layout() {
        assert_eq!(encoded(&[])[0], HALVES);
        assert_eq!(encoded(&[7])[0], HALVES);
        let distinct: Vec<u128> = (0..20_000).map(scrambled).collect();
        assert_eq!(encoded(&distinct)[0], HALVES);
        let repeated: Vec<u128> = (0..20_000)
            .map(|i| scrambled(scrambled(i) as u64 % 2_000))
            .collect();
        let out = encoded(&repeated);
        assert_eq!(out[0], DICTIONARY);
        // 11 bits per row, and 16 bytes for each of the 2,000 values.
        assert!(
            out.len() < 20_000 * 12 / 8 + 2_000 * 16 + 500,
            "{}",
            out.len()
        );
    }

    #[test]
    fn damaged_blocks_are_errors() {
        let coder = UuidCoder::new().unwrap();
        let repeated: Vec<u128> = (0..20_000).map(|i| scrambled(i % 2_000)).collect();
        let good = encoded(&repeated);
        let mut long_indices = good.clone();
        long_indices[1..5].fill(0xff);
        for bad in [
            &[][..],
            &[9],
            &[DICTIONARY, 1],
            &long_indices,
            &good[..good.len() / 2],
        ] {
            assert!(
                coder
                    .decode_block(&ColumnData::Bytes(bad.to_vec()))
                    .is_err()
            );
        }
        // Not a whole number of UUIDs.
        assert!(coder.encode_block(&ColumnData::Bytes(vec![0; 17])).is_err());
    }
}
