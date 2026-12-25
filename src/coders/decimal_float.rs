use pco::data_types::Number;

use super::pco_chunks::{self, Output, PageReader};
use super::pcodec::Pcodec;
use crate::core::coder::{
    BlockCoder, Coder, CoderKind, ColumnData, DataType, EncodedPages, NumbersMut,
};
use crate::core::error::{ProtiumError, Result};
use crate::core::sections::{
    Paged, push_last_paged, push_paged, push_section, take_paged, take_section,
};

const ID: &str = "decimal_float";

/// Block compressor for floats that started out as decimal text, such as the output
/// of a logger.
///
/// It stores the decimal digits as an integer `m` and the position of the decimal
/// point as an exponent `e`, and compresses both with pco. The value is `m / 10^e`.
/// That division is correctly rounded, so any decimal of up to 15 digits comes back
/// as the float its text was parsed to. (ALP, which this is modelled on, multiplies by
/// `10^-e` instead; that is faster but misses some values.)
///
/// The encoder picks the smallest of three layouts, by the first byte:
///
/// | Byte | Layout |
/// |---|---|
/// | 0 | pco on the floats: they are not decimals |
/// | 1 | one exponent for all values: a fixed number of decimal places (`%.3f`) |
/// | 2 | one exponent per value: a fixed number of significant digits (`%g`, and `<<` in C++) |
///
/// Layouts 1 and 2 keep the values that do not fit, such as NaN and -0.0, in a list of
/// exceptions with their exact bits.
///
/// ```text
/// layout 1: [1] [e: u8]   [exceptions] [m: pco i64]
/// layout 2: [2] [e: pco u8, with length] [exceptions] [m: pco i64]
/// exceptions: [positions: pco u32, with length] [bits: pco u64, with length]
/// ```
///
/// Lengths are varints. An empty list of exceptions is one zero length.
/// The exponents of layout 2 are stored plus `EXPONENT_BIAS`.
///
/// Pages have the same layout. They share the first byte, `e` of layout 1, and for
/// every list what its pco pages share, with length except for the last:
///
/// ```text
/// shared: [0] [floats] or [1] [e: u8] [positions] [bits] [m] or [2] [e] [positions] [bits] [m]
/// page:       [floats] or             [positions] [bits] [m] or     [e] [positions] [bits] [m]
/// ```
pub struct DecimalFloat {
    data_type: DataType,
    plain: Pcodec,
}

const PLAIN: u8 = 0;
const FIXED_PLACES: u8 = 1;
const FIXED_DIGITS: u8 = 2;

/// 10^22 is the largest power of ten that a double holds exactly.
const MAX_EXPONENT: i32 = 22;
const EXPONENT_BIAS: i32 = MAX_EXPONENT;

/// `m / 10^e` for `e` in `0..=22`, and `m * 10^-e` for negative `e`: with
/// `i = e + 22` that is `m * MULTIPLIER[i] / DIVISOR[i]`. One of the two is 1, so
/// the result is rounded only once.
const DIVISOR: [f64; 45] = powers(false);
const MULTIPLIER: [f64; 45] = powers(true);

const fn powers(negative: bool) -> [f64; 45] {
    // Exact: every product up to 10^22 fits in a double.
    let mut table = [1.0; 45];
    let mut power = 1.0;
    let mut e = 1;
    while e <= 22 {
        power *= 10.0;
        table[if negative { 22 - e } else { 22 + e }] = power;
        e += 1;
    }
    table
}

/// Integers up to here are exact as doubles.
const MAX_INTEGER: f64 = (1u64 << 53) as f64;

/// Columns longer than `SAMPLE` choose their layout on `SAMPLE_RUNS` runs of
/// neighbouring values.
const SAMPLE: usize = 8192;
const SAMPLE_RUNS: usize = 4;

/// Rough cost of one exception, and of one more decimal digit in every value, in bits.
/// Used to find the most promising exponents.
const EXCEPTION_BITS: f64 = 80.0;
const DIGIT_BITS: f64 = 3.32;

/// How to turn a value into an integer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Layout {
    Plain,
    /// This many decimal places.
    Places(i32),
    /// This many significant digits.
    Digits(i32),
}

impl Layout {
    /// The exponent for a value with this many digits [`before_point`], or that of the
    /// value before it.
    #[inline]
    fn exponent(self, before_point: Option<i32>, previous: i32) -> i32 {
        match (self, before_point) {
            (Layout::Places(places), _) => places,
            (Layout::Digits(digits), Some(before_point)) => {
                (digits - before_point).clamp(-MAX_EXPONENT, MAX_EXPONENT)
            }
            _ => previous,
        }
    }
}

/// The number of digits before the decimal point: 3 for 123.4, and -1 for 0.01234.
/// `None` for zero, NaN and infinity.
#[inline]
fn before_point(x: f64) -> Option<i32> {
    (x != 0.0 && x.is_finite()).then(|| x.abs().log10().floor() as i32 + 1)
}

#[inline]
fn decode_one(m: i64, index: usize) -> f64 {
    m as f64 * MULTIPLIER[index] / DIVISOR[index]
}

/// The integer for `x` at `exponent`, if it gives back the same bits.
#[inline]
fn integer_for<F: Float>(x: F, exponent: i32) -> Option<i64> {
    let index = (exponent + EXPONENT_BIAS) as usize;
    let scaled = (x.to_f64() * DIVISOR[index] / MULTIPLIER[index]).round_ties_even();
    // Also false for NaN.
    if scaled.abs() <= MAX_INTEGER {
        let m = scaled as i64;
        (F::from_f64(decode_one(m, index)).to_bits64() == x.to_bits64()).then_some(m)
    } else {
        None
    }
}

/// `f32` or `f64`. Arithmetic is always done in double precision.
trait Float: Copy + Default {
    fn to_f64(self) -> f64;
    fn from_f64(x: f64) -> Self;
    fn to_bits64(self) -> u64;
    /// `None` if `bits` do not fit the type.
    fn from_bits64(bits: u64) -> Option<Self>;
}

impl Float for f32 {
    fn to_f64(self) -> f64 {
        self.into()
    }
    fn from_f64(x: f64) -> Self {
        x as f32
    }
    fn to_bits64(self) -> u64 {
        self.to_bits().into()
    }
    fn from_bits64(bits: u64) -> Option<Self> {
        u32::try_from(bits).ok().map(f32::from_bits)
    }
}

impl Float for f64 {
    fn to_f64(self) -> f64 {
        self
    }
    fn from_f64(x: f64) -> Self {
        x
    }
    fn to_bits64(self) -> u64 {
        self.to_bits()
    }
    fn from_bits64(bits: u64) -> Option<Self> {
        Some(f64::from_bits(bits))
    }
}

impl DecimalFloat {
    /// Create a decimal float compressor. `data_type` must be `F32` or `F64`.
    pub fn new(data_type: DataType) -> Result<Self> {
        if !matches!(data_type, DataType::F32 | DataType::F64) {
            return Err(ProtiumError::InvalidParam {
                coder: ID.into(),
                param: "<input_type>".into(),
                reason: format!("expected F32 or F64, got {data_type:?}"),
            });
        }
        Ok(Self {
            data_type,
            plain: Pcodec::new(data_type, None)?,
        })
    }

    fn encode_floats<F: Float>(
        &self,
        xs: &[F],
        wrap: impl Fn(Vec<F>) -> ColumnData,
    ) -> Result<Vec<u8>> {
        let encode = |layout| match layout {
            Layout::Plain => self.encode_plain(&wrap(xs.to_vec())),
            _ => encode_decimals(xs, layout).map(|(bytes, _)| bytes),
        };
        if xs.len() <= SAMPLE {
            let mut best = encode(Layout::Plain)?;
            for layout in shortlist(xs) {
                let bytes = encode(layout)?;
                if bytes.len() < best.len() {
                    best = bytes;
                }
            }
            return Ok(best);
        }

        let layout = self.choose_layout(xs, &wrap)?;
        if layout == Layout::Plain {
            return encode(Layout::Plain);
        }
        let (bytes, exceptions) = encode_decimals(xs, layout)?;
        if too_many(exceptions, xs.len()) {
            let plain = encode(Layout::Plain)?;
            if plain.len() < bytes.len() {
                return Ok(plain);
            }
        }
        Ok(bytes)
    }

    /// The smallest layout for a sample of the values.
    fn choose_layout<F: Float>(
        &self,
        xs: &[F],
        wrap: impl Fn(Vec<F>) -> ColumnData,
    ) -> Result<Layout> {
        let sample = if xs.len() <= SAMPLE {
            xs.to_vec()
        } else {
            let run = SAMPLE / SAMPLE_RUNS;
            let gap = (xs.len() - run) / (SAMPLE_RUNS - 1);
            let runs = (0..SAMPLE_RUNS).flat_map(|r| &xs[r * gap..r * gap + run]);
            runs.copied().collect()
        };
        let layouts = shortlist(&sample);
        let mut best = (0, Layout::Plain);
        if !layouts.is_empty() {
            best.0 = self.encode_plain(&wrap(sample.clone()))?.len();
        }
        for layout in layouts {
            let size = encode_decimals(&sample, layout)?.0.len();
            if size < best.0 {
                best = (size, layout);
            }
        }
        Ok(best.1)
    }

    fn encode_float_pages<F: Float>(
        &self,
        pages: &[&[F]],
        wrap: impl Fn(Vec<F>) -> ColumnData,
    ) -> Result<EncodedPages> {
        let plain = || -> Result<EncodedPages> {
            let pages: Vec<_> = pages.iter().map(|page| wrap(page.to_vec())).collect();
            let mut encoded = self.plain.encode_pages(&pages)?;
            encoded.shared.insert(0, PLAIN);
            Ok(encoded)
        };
        let layout = self.choose_layout(&pages.concat(), &wrap)?;
        if layout == Layout::Plain {
            return plain();
        }
        let pages: Result<Vec<Decimals>> = pages.iter().map(|page| split(page, layout)).collect();
        let pages = pages?;
        let (shared, bytes) = encode_decimal_pages(&pages, layout)?;
        let encoded = EncodedPages::new(shared, bytes);
        let exceptions = pages.iter().map(|page| page.positions.len()).sum();
        if too_many(
            exceptions,
            pages.iter().map(|page| page.integers.len()).sum(),
        ) {
            let plain = plain()?;
            let size = |e: &EncodedPages| {
                e.shared.len() + e.pages.iter().map(ColumnData::len).sum::<usize>()
            };
            if size(&plain) < size(&encoded) {
                return Ok(plain);
            }
        }
        Ok(encoded)
    }

    fn encode_plain(&self, column: &ColumnData) -> Result<Vec<u8>> {
        let ColumnData::Bytes(body) = self.plain.encode_block(column)? else {
            return Err(self.wrong_type());
        };
        let mut out = Vec::with_capacity(body.len() + 1);
        out.push(PLAIN);
        out.extend(body);
        Ok(out)
    }

    fn wrong_type(&self) -> ProtiumError {
        ProtiumError::RuntimeType {
            coder: ID.into(),
            expected: self.data_type,
        }
    }
}

/// Whether the sample that chose a layout was not typical of the column.
fn too_many(exceptions: usize, values: usize) -> bool {
    exceptions > values / 8
}

/// The most promising number of decimal places, and of significant digits, by a rough
/// estimate. Leaves out a kind that does not fit at least half of the values.
fn shortlist<F: Float>(sample: &[F]) -> Vec<Layout> {
    let sample: Vec<(F, Option<i32>)> = sample
        .iter()
        .map(|&x| (x, before_point(x.to_f64())))
        .collect();
    let limit = sample.len() / 2 + 1;
    let cheapest = |layouts: &mut dyn Iterator<Item = Layout>| {
        let mut best: Option<(f64, Layout)> = None;
        for (extra_digits, layout) in layouts.enumerate() {
            let misses = sample
                .iter()
                .filter(|&&(x, point)| integer_for(x, layout.exponent(point, 0)).is_none())
                .take(limit)
                .count();
            if misses < limit {
                let missed = misses as f64 / sample.len().max(1) as f64;
                let cost = extra_digits as f64 * DIGIT_BITS + missed * EXCEPTION_BITS;
                if best.is_none_or(|(lowest, _)| cost < lowest) {
                    best = Some((cost, layout));
                }
            }
            // More digits cannot fit more values.
            if misses == 0 {
                break;
            }
        }
        best.map(|(_, layout)| layout)
    };
    let places = cheapest(&mut (0..=17).map(Layout::Places));
    let digits = cheapest(&mut (1..=15).map(Layout::Digits));
    places.into_iter().chain(digits).collect()
}

/// Decimals, split into columns of integers.
#[derive(Default)]
struct Decimals {
    integers: Vec<i64>,
    /// One per value for [`Layout::Digits`], and none for other layouts.
    exponents: Vec<u8>,
    /// Where the exceptions are.
    positions: Vec<u32>,
    /// The exceptions.
    bits: Vec<u64>,
}

impl Decimals {
    /// Leave out what belongs to values after the last integer.
    fn cut(&mut self) {
        let count = self.integers.len();
        self.exponents.truncate(count);
        if self.positions.len() == self.bits.len() {
            let there = |&position: &u32| (position as usize) < count;
            let mut keep = self.positions.iter().map(there);
            self.bits.retain(|_| keep.next().unwrap_or(false));
            self.positions.retain(there);
        }
    }
}

fn split<F: Float>(xs: &[F], layout: Layout) -> Result<Decimals> {
    let mut integers = Vec::with_capacity(xs.len());
    let mut exponents = Vec::new();
    let mut positions: Vec<u32> = Vec::new();
    let mut bits: Vec<u64> = Vec::new();
    // Zeros and exceptions repeat what came before, which costs next to nothing.
    let per_value = matches!(layout, Layout::Digits(_));
    let (mut exponent, mut previous) = (layout.exponent(None, 0), 0i64);
    for (i, &x) in xs.iter().enumerate() {
        if per_value {
            exponent = layout.exponent(before_point(x.to_f64()), exponent);
        }
        match integer_for(x, exponent) {
            Some(m) => previous = m,
            None => {
                let position = u32::try_from(i).map_err(|_| ProtiumError::CoderFailed {
                    coder: ID.into(),
                    reason: "more than 2^32 values in a stripe".into(),
                })?;
                positions.push(position);
                bits.push(x.to_bits64());
            }
        }
        integers.push(previous);
        if per_value {
            exponents.push((exponent + EXPONENT_BIAS) as u8);
        }
    }
    Ok(Decimals {
        integers,
        exponents,
        positions,
        bits,
    })
}

/// The inverse of [`split`]. `places` is the biased exponent of all values if they do not have
/// their own.
fn join<F: Float>(decimals: &Decimals, places: Option<u8>, out: &mut impl Output<F>) -> Result<()> {
    let Decimals {
        integers,
        exponents,
        positions,
        bits,
    } = decimals;
    let out = out
        .places(integers.len())
        .ok_or_else(|| corrupt("too many values"))?;
    match places {
        Some(places) => {
            let divisor = *DIVISOR
                .get(usize::from(places))
                .ok_or_else(|| corrupt("exponent out of range"))?;
            for (out, &m) in out.iter_mut().zip(integers) {
                *out = F::from_f64(m as f64 / divisor);
            }
        }
        None => {
            if exponents.len() != integers.len()
                || exponents.iter().any(|&e| e as usize >= DIVISOR.len())
            {
                return Err(corrupt("exponents do not match the values"));
            }
            for ((out, &m), &e) in out.iter_mut().zip(integers).zip(exponents) {
                *out = F::from_f64(decode_one(m, e as usize));
            }
        }
    }
    if bits.len() != positions.len() {
        return Err(corrupt("exceptions do not match their positions"));
    }
    for (&position, &bits) in positions.iter().zip(bits) {
        let slot = out
            .get_mut(position as usize)
            .ok_or_else(|| corrupt("exception out of range"))?;
        *slot = F::from_bits64(bits).ok_or_else(|| corrupt("exception is not an f32"))?;
    }
    Ok(())
}

/// Returns the encoded column and its number of exceptions.
fn encode_decimals<F: Float>(xs: &[F], layout: Layout) -> Result<(Vec<u8>, usize)> {
    let decimals = split(xs, layout)?;
    let mut out = Vec::new();
    if let Layout::Places(places) = layout {
        out.extend([FIXED_PLACES, places as u8]);
    } else {
        out.push(FIXED_DIGITS);
        push_section(&mut out, &compress(&decimals.exponents)?);
    }
    if decimals.positions.is_empty() {
        push_section(&mut out, &[]);
    } else {
        push_section(&mut out, &compress(&decimals.positions)?);
        push_section(&mut out, &compress(&decimals.bits)?);
    }
    out.extend(compress(&decimals.integers)?);
    Ok((out, decimals.positions.len()))
}

fn decode_decimals<F: Float>(layout: u8, mut src: &[u8], out: &mut impl Output<F>) -> Result<()> {
    // Either one exponent for all values, or one for each.
    let places = take_places(layout, &mut src)?;
    let exponents = match places {
        Some(_) => Vec::new(),
        None => decompress(take_section(ID, &mut src)?)?,
    };
    let positions = decompress(take_section(ID, &mut src)?)?;
    let bits = match positions[..] {
        [] => Vec::new(),
        _ => decompress(take_section(ID, &mut src)?)?,
    };
    let decimals = Decimals {
        integers: decompress(src)?,
        exponents,
        positions,
        bits,
    };
    join(&decimals, places, out)
}

/// The biased exponent of all values, or `None` for a layout where each has its own.
fn take_places(layout: u8, src: &mut &[u8]) -> Result<Option<u8>> {
    match layout {
        FIXED_PLACES => {
            let (&places, rest) = src.split_first().ok_or_else(|| corrupt("truncated"))?;
            *src = rest;
            let places = places.checked_add(EXPONENT_BIAS as u8);
            places
                .map(Some)
                .ok_or_else(|| corrupt("exponent out of range"))
        }
        FIXED_DIGITS => Ok(None),
        other => Err(corrupt(&format!("unknown layout {other}"))),
    }
}

fn encode_decimal_pages(pages: &[Decimals], layout: Layout) -> Result<Paged> {
    fn paged<T: Number>(pages: &[Decimals], list: impl Fn(&Decimals) -> &[T]) -> Result<Paged> {
        let pages: Vec<&[T]> = pages.iter().map(list).collect();
        pco_chunks::compress_pages(ID, &pages, &pco_chunks::config(None))
    }
    let mut out = (Vec::new(), vec![Vec::new(); pages.len()]);
    if let Layout::Places(places) = layout {
        out.0.extend([FIXED_PLACES, places as u8]);
    } else {
        out.0.push(FIXED_DIGITS);
        push_paged(&mut out, &paged(pages, |page| &page.exponents)?);
    }
    push_paged(&mut out, &paged(pages, |page| &page.positions)?);
    push_paged(&mut out, &paged(pages, |page| &page.bits)?);
    push_last_paged(&mut out, &paged(pages, |page| &page.integers)?);
    Ok(out)
}

/// Decode some pages, and pass each to `join` with the biased exponent of all values if they
/// do not have their own. Only the first `limit` values are needed.
fn decode_decimal_pages<'a>(
    layout: u8,
    mut shared: &'a [u8],
    pages: &'a [ColumnData],
    mut limit: usize,
    mut join: impl FnMut(&Decimals, Option<u8>) -> Result<()>,
) -> Result<()> {
    fn paged<'a, T: Number>(
        shared: &mut &'a [u8],
        pages: &mut [&'a [u8]],
    ) -> Result<std::vec::IntoIter<Vec<T>>> {
        let (shared, pages) = take_paged(ID, shared, pages)?;
        Ok(pco_chunks::decompress_pages(ID, shared, &pages)?.into_iter())
    }
    let pages = pages.iter().map(|page| page.as_bytes(ID));
    let mut pages: Vec<&[u8]> = pages.collect::<Result<_>>()?;
    let places = take_places(layout, &mut shared)?;
    let mut exponents = match places {
        Some(_) => None,
        None => Some(paged(&mut shared, &mut pages)?),
    };
    let mut positions = paged(&mut shared, &mut pages)?;
    let mut bits = paged(&mut shared, &mut pages)?;
    let mut integers = PageReader::new(ID, shared)?;

    let mut decimals = Decimals::default();
    for page in &pages {
        decimals.integers.clear();
        let all = integers.read_start(page, limit, &mut decimals.integers)?;
        decimals.exponents = exponents
            .as_mut()
            .and_then(Iterator::next)
            .unwrap_or_default();
        decimals.positions = positions.next().unwrap_or_default();
        decimals.bits = bits.next().unwrap_or_default();
        if !all {
            decimals.cut();
        }
        join(&decimals, places)?;
        limit = limit.saturating_sub(decimals.integers.len());
    }
    Ok(())
}

/// The values of every page.
fn decode_each<F: Float>(layout: u8, shared: &[u8], pages: &[ColumnData]) -> Result<Vec<Vec<F>>> {
    let mut out = Vec::with_capacity(pages.len());
    decode_decimal_pages(layout, shared, pages, usize::MAX, |decimals, places| {
        let mut page = Vec::new();
        join(decimals, places, &mut page)?;
        out.push(page);
        Ok(())
    })?;
    Ok(out)
}

/// The values of all pages, one after the other. Only the first `limit` are needed.
fn decode_all<F: Float>(
    layout: u8,
    shared: &[u8],
    pages: &[ColumnData],
    limit: usize,
) -> Result<Vec<F>> {
    let mut out = Vec::new();
    decode_decimal_pages(layout, shared, pages, limit, |decimals, places| {
        if out.is_empty() {
            // The other pages have as many values, or fewer.
            out.reserve_exact(decimals.integers.len() * pages.len());
        }
        join(decimals, places, &mut out)
    })?;
    Ok(out)
}

/// Fill `out` with the values of all pages. If they share nothing, every page is a block.
fn decode_into<F: Float>(shared: &[u8], pages: &[ColumnData], mut out: &mut [F]) -> Result<()> {
    if let Some((&layout, shared)) = shared.split_first() {
        decode_decimal_pages(layout, shared, pages, usize::MAX, |decimals, places| {
            join(decimals, places, &mut out)
        })?;
    } else {
        for page in pages {
            let (&layout, body) = split_layout(page.as_bytes(ID)?)?;
            decode_decimals(layout, body, &mut out)?;
        }
    }
    match out {
        [] => Ok(()),
        _ => Err(corrupt("too few values")),
    }
}

fn split_layout(src: &[u8]) -> Result<(&u8, &[u8])> {
    src.split_first().ok_or_else(|| corrupt("empty input"))
}

fn compress<T: Number>(values: &[T]) -> Result<Vec<u8>> {
    pco_chunks::compress(ID, values, &pco_chunks::config(None))
}

fn decompress<T: Number>(bytes: &[u8]) -> Result<Vec<T>> {
    pco_chunks::decompress(ID, bytes)
}

fn corrupt(reason: &str) -> ProtiumError {
    ProtiumError::Corrupted {
        coder: ID.into(),
        reason: reason.into(),
    }
}

impl Coder for DecimalFloat {
    fn id(&self) -> &'static str {
        ID
    }
    fn kind(&self) -> CoderKind {
        CoderKind::Block
    }
    fn accepted_input_type(&self) -> DataType {
        self.data_type
    }
    fn produced_output_type(&self) -> DataType {
        DataType::Bytes
    }
}

impl BlockCoder for DecimalFloat {
    fn encode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let bytes = match (self.data_type, input) {
            (DataType::F32, ColumnData::F32(xs)) => self.encode_floats(xs, ColumnData::F32)?,
            (DataType::F64, ColumnData::F64(xs)) => self.encode_floats(xs, ColumnData::F64)?,
            _ => return Err(self.wrong_type()),
        };
        Ok(ColumnData::Bytes(bytes))
    }

    fn decode_block(&self, input: &ColumnData) -> Result<ColumnData> {
        let src = input.as_bytes(ID)?;
        let (&layout, body) = split_layout(src)?;
        if layout == PLAIN {
            return self.plain.decode_block(&ColumnData::Bytes(body.to_vec()));
        }
        fn decoded<F: Float>(layout: u8, body: &[u8]) -> Result<Vec<F>> {
            let mut out = Vec::new();
            decode_decimals(layout, body, &mut out)?;
            Ok(out)
        }
        Ok(match self.data_type {
            DataType::F32 => ColumnData::F32(decoded(layout, body)?),
            _ => ColumnData::F64(decoded(layout, body)?),
        })
    }

    fn encode_pages(&self, pages: &[ColumnData]) -> Result<EncodedPages> {
        let (mut singles, mut doubles) = (Vec::new(), Vec::new());
        for page in pages {
            match (self.data_type, page) {
                (DataType::F32, ColumnData::F32(xs)) => singles.push(&xs[..]),
                (DataType::F64, ColumnData::F64(xs)) => doubles.push(&xs[..]),
                _ => return Err(self.wrong_type()),
            }
        }
        match self.data_type {
            DataType::F32 => self.encode_float_pages(&singles, ColumnData::F32),
            _ => self.encode_float_pages(&doubles, ColumnData::F64),
        }
    }

    fn decode_pages(&self, shared: &[u8], pages: &[ColumnData]) -> Result<Vec<ColumnData>> {
        let (&layout, body) = shared.split_first().ok_or_else(|| corrupt("truncated"))?;
        if layout == PLAIN {
            return self.plain.decode_pages(body, pages);
        }
        Ok(match self.data_type {
            DataType::F32 => {
                let pages = decode_each(layout, body, pages)?;
                pages.into_iter().map(ColumnData::F32).collect()
            }
            _ => {
                let pages = decode_each(layout, body, pages)?;
                pages.into_iter().map(ColumnData::F64).collect()
            }
        })
    }

    fn decode_joined(&self, shared: &[u8], pages: &[ColumnData]) -> Result<ColumnData> {
        let (&layout, body) = match (shared.split_first(), pages) {
            (Some(shared), _) => shared,
            (None, [page]) => return self.decode_block(page),
            (None, _) => return Err(corrupt("truncated")),
        };
        if layout == PLAIN {
            return self.plain.decode_joined(body, pages);
        }
        Ok(match self.data_type {
            DataType::F32 => ColumnData::F32(decode_all(layout, body, pages, usize::MAX)?),
            _ => ColumnData::F64(decode_all(layout, body, pages, usize::MAX)?),
        })
    }

    fn decode_start(
        &self,
        shared: &[u8],
        pages: &[ColumnData],
        count: usize,
    ) -> Result<ColumnData> {
        let Some((&layout, body)) = shared.split_first() else {
            return self.decode_joined(shared, pages);
        };
        if layout == PLAIN {
            return self.plain.decode_start(body, pages, count);
        }
        Ok(match self.data_type {
            DataType::F32 => ColumnData::F32(decode_all(layout, body, pages, count)?),
            _ => ColumnData::F64(decode_all(layout, body, pages, count)?),
        })
    }

    fn decode_into(&self, shared: &[u8], pages: &[ColumnData], out: NumbersMut<'_>) -> Result<()> {
        if shared.first() == Some(&PLAIN) {
            return self.plain.decode_into(&shared[1..], pages, out);
        }
        // Without anything shared, a page can be plain.
        let mut plain = false;
        for page in pages.iter().filter(|_| shared.is_empty()) {
            plain |= page.as_bytes(ID)?.first() == Some(&PLAIN);
        }
        match out {
            _ if plain => out.copy_from(&self.decode_joined(shared, pages)?),
            NumbersMut::F32(out) => decode_into(shared, pages, out),
            NumbersMut::F64(out) => decode_into(shared, pages, out),
            _ => Err(self.wrong_type()),
        }
    }
}
