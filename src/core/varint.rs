//! Integers in as few bytes as they need: seven bits per byte, the lowest first, and
//! the highest bit of a byte says that more follow (LEB128).

pub(crate) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Take an integer from the start of `src`. `None` if `src` ends too early or the
/// integer has more than 64 bits.
pub(crate) fn read_varint(src: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = src.split_first()?;
        *src = rest;
        let bits = u64::from(byte & 0x7f);
        if bits << shift >> shift != bits {
            return None;
        }
        value |= bits << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_come_back() {
        let values = [
            0,
            1,
            127,
            128,
            300,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ];
        let mut bytes = Vec::new();
        for value in values {
            write_varint(&mut bytes, value);
        }
        let mut src = &bytes[..];
        for value in values {
            assert_eq!(read_varint(&mut src), Some(value));
        }
        assert!(src.is_empty());
    }

    #[test]
    fn damaged_integers_are_refused() {
        assert_eq!(read_varint(&mut &[][..]), None);
        assert_eq!(read_varint(&mut &[0x80][..]), None);
        // 65 bits, and more bytes than 64 bits need.
        assert_eq!(
            read_varint(&mut &[0xff; 9].iter().chain(&[2]).copied().collect::<Vec<_>>()[..]),
            None
        );
        assert_eq!(read_varint(&mut &[0x80; 11][..]), None);
    }
}
