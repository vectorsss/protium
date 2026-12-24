//! MSB-first bit reader / writer used by the Gorilla XOR and Elias-Fano coders.

pub(crate) struct BitWriter {
    buf: Vec<u8>,
    /// The bits that do not fill a byte yet, and above them bits that are written already.
    pending: u64,
    /// How many bits of `pending` are not written yet: at most 7 between calls.
    count: u32,
}

impl BitWriter {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            pending: 0,
            count: 0,
        }
    }

    pub fn write_bit(&mut self, bit: bool) {
        self.write_bits(bit.into(), 1);
    }

    /// Write the lowest `count` bits of `value`, MSB-first.
    pub fn write_bits(&mut self, value: u64, count: u32) {
        debug_assert!(count <= 64);
        if count > 32 {
            self.write_few_bits(value >> 32, count - 32);
            self.write_few_bits(value & 0xffff_ffff, 32);
        } else {
            self.write_few_bits(value, count);
        }
    }

    fn write_few_bits(&mut self, value: u64, count: u32) {
        self.pending = self.pending << count | value & ((1 << count) - 1);
        self.count += count;
        while self.count >= 8 {
            self.count -= 8;
            self.buf.push((self.pending >> self.count) as u8);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.write_few_bits(0, 8 - self.count);
        }
        self.buf
    }
}

pub(crate) struct BitReader<'a> {
    /// The bytes behind `pending`.
    rest: &'a [u8],
    /// The next bits, from the highest on.
    pending: u64,
    /// How many bits of `pending` are valid. The others are 0.
    count: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            rest: bytes,
            pending: 0,
            count: 0,
        }
    }

    pub fn read_bit(&mut self) -> Option<bool> {
        Some(self.read_bits(1)? != 0)
    }

    /// The next `count` bits, or `None` if there are not that many.
    pub fn read_bits(&mut self, count: u32) -> Option<u64> {
        debug_assert!(count <= 64);
        if count > 32 {
            let high = self.read_few_bits(count - 32)?;
            return Some(high << 32 | self.read_few_bits(32)?);
        }
        self.read_few_bits(count)
    }

    fn read_few_bits(&mut self, count: u32) -> Option<u64> {
        if self.count < count {
            self.refill();
            if self.count < count {
                return None;
            }
        }
        // In two steps, because `count` can be 0.
        let value = self.pending >> 1 >> (63 - count);
        self.pending <<= count;
        self.count -= count;
        Some(value)
    }

    /// Have more than 56 bits, or all that are left.
    fn refill(&mut self) {
        if let Some((next, _)) = self.rest.split_first_chunk() {
            let bytes = (64 - self.count) / 8;
            // Only whole bytes, so that the rest of `pending` stays 0.
            let kept = u64::from_be_bytes(*next) & (u64::MAX << (64 - 8 * bytes));
            self.pending |= kept >> self.count;
            self.count += 8 * bytes;
            self.rest = &self.rest[bytes as usize..];
            return;
        }
        while self.count <= 56 {
            let Some((&byte, rest)) = self.rest.split_first() else {
                return;
            };
            self.pending |= u64::from(byte) << (56 - self.count);
            self.count += 8;
            self.rest = rest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_come_back() {
        for start in 0..=64 {
            let parts: Vec<(u64, u32)> = (0..200u32)
                .map(|i| {
                    let count = (start + i * 7) % 65;
                    let value = u64::from(i + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    (value, count)
                })
                .collect();
            // The same, bit by bit.
            let bits: Vec<bool> = parts
                .iter()
                .flat_map(|&(value, count)| (0..count).rev().map(move |b| value >> b & 1 != 0))
                .collect();
            let bytes: Vec<u8> = bits
                .chunks(8)
                .map(|bits| {
                    (0..8).fold(0, |byte, i| {
                        byte << 1 | u8::from(bits.get(i) == Some(&true))
                    })
                })
                .collect();
            let mut writer = BitWriter::new();
            for &(value, count) in &parts {
                writer.write_bits(value, count);
            }
            assert_eq!(writer.finish(), bytes);

            let mut reader = BitReader::new(&bytes);
            for &(value, count) in &parts {
                let mask = u64::MAX.checked_shr(64 - count).unwrap_or(0);
                assert_eq!(reader.read_bits(count), Some(value & mask));
            }
            let mut reader = BitReader::new(&bytes);
            assert!(bits.iter().all(|&bit| reader.read_bit() == Some(bit)));
            let padding = 8 * bytes.len() - bits.len();
            assert_eq!(reader.read_bits(padding as u32), Some(0));
            assert_eq!(reader.read_bit(), None);
            assert_eq!(reader.read_bits(0), Some(0));
        }
    }
}
