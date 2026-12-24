//! Random damage, for tests.

/// A small random number generator, so that every run tests the same.
pub struct Random(pub u64);

impl Random {
    /// A number below `end`.
    pub fn below(&mut self, end: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        ((self.0 >> 33) as usize) % end.max(1)
    }

    /// Change `bytes` in one of the ways in which data gets damaged.
    pub fn damage(&mut self, bytes: &mut Vec<u8>) {
        let len = bytes.len();
        let at = self.below(len);
        match self.below(10) {
            0..=2 if len > 0 => bytes[at] ^= 1 << self.below(8),
            3 if len > 0 => bytes[at] = [0, 0x7f, 0x80, 0xff][self.below(4)],
            4 => bytes.truncate(at),
            5 => bytes.extend((0..1 + self.below(12)).map(|i| (at * i) as u8)),
            6 if len > 0 => {
                bytes.remove(at);
            }
            // A large number, as a varint or not.
            7 | 8 if len > 0 => {
                let mut number = vec![0xff; self.below(10)];
                number.push([0x01, 0x7f][self.below(2)]);
                let end = (at + [1, number.len()][self.below(2)]).min(len);
                bytes.splice(at..end, number);
            }
            // Often the first bytes have the lengths.
            _ if len > 0 => bytes[at % 12 % len] = self.below(256) as u8,
            _ => bytes.push(at as u8),
        }
    }
}
