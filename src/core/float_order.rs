//! Floats as integers that sort like the floats do.

use half::f16;

/// Maps a float to an integer key with the order of `total_cmp`, and back.
///
/// Comparing the keys is one integer comparison, which the compiler can do for many
/// values at once. Every bit pattern has its own key, so both zeros and every NaN stay
/// apart.
pub(crate) trait TotalOrder: Copy {
    type Key: Copy + Ord + std::hash::Hash;
    const LEAST: Self::Key;
    const GREATEST: Self::Key;

    fn to_key(self) -> Self::Key;
    fn from_key(key: Self::Key) -> Self;
    fn finite(self) -> bool;
}

macro_rules! total_order {
    ($float:ty, $signed:ty, $unsigned:ty) => {
        impl TotalOrder for $float {
            type Key = $signed;
            const LEAST: $signed = <$signed>::MIN;
            const GREATEST: $signed = <$signed>::MAX;

            #[inline]
            fn to_key(self) -> $signed {
                let bits = self.to_bits() as $signed;
                // A negative float is smaller the larger its other bits are, so
                // invert them.
                bits ^ (((bits >> (<$signed>::BITS - 1)) as $unsigned) >> 1) as $signed
            }
            #[inline]
            fn from_key(key: $signed) -> Self {
                // Inverting twice changes nothing.
                Self::from_bits(Self::from_bits(key as $unsigned).to_key() as $unsigned)
            }
            #[inline]
            fn finite(self) -> bool {
                self.is_finite()
            }
        }
    };
}

total_order!(f16, i16, u16);
total_order!(f32, i32, u32);
total_order!(f64, i64, u64);

/// The smallest and the largest finite value in the order of `total_cmp`, which puts
/// -0.0 before 0.0. `None` if no value is finite.
pub(crate) fn finite_bounds<F: TotalOrder>(values: &[F]) -> Option<(F, F)> {
    let (mut least, mut greatest) = (F::GREATEST, F::LEAST);
    for &x in values {
        let (key, finite) = (x.to_key(), x.finite());
        least = least.min(if finite { key } else { F::GREATEST });
        greatest = greatest.max(if finite { key } else { F::LEAST });
    }
    (least <= greatest).then(|| (F::from_key(least), F::from_key(greatest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPECIAL: [f64; 13] = [
        f64::NEG_INFINITY,
        f64::MIN,
        -1.5,
        -f64::MIN_POSITIVE,
        -5e-324,
        -0.0,
        0.0,
        5e-324,
        f64::MIN_POSITIVE,
        1.5,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ];

    #[test]
    fn keys_sort_like_total_cmp_and_come_back() {
        for a in SPECIAL {
            assert_eq!(f64::from_key(a.to_key()).to_bits(), a.to_bits());
            for b in SPECIAL {
                assert_eq!(a.to_key().cmp(&b.to_key()), a.total_cmp(&b), "{a} {b}");
                let (a, b) = (a as f32, b as f32);
                assert_eq!(a.to_key().cmp(&b.to_key()), a.total_cmp(&b), "{a} {b}");
                let (a, b) = (f16::from_f32(a), f16::from_f32(b));
                assert_eq!(a.to_key().cmp(&b.to_key()), a.total_cmp(&b), "{a} {b}");
            }
        }
        for bits in 0..=u16::MAX {
            let x = f16::from_bits(bits);
            assert_eq!(f16::from_key(x.to_key()).to_bits(), bits);
        }
    }

    #[test]
    fn bounds_leave_out_what_is_not_finite() {
        let bits = |v: &[f64]| finite_bounds(v).map(|(a, b)| (a.to_bits(), b.to_bits()));
        assert_eq!(
            bits(&SPECIAL),
            Some((f64::MIN.to_bits(), f64::MAX.to_bits()))
        );
        assert_eq!(bits(&[0.0, f64::NAN, -0.0]), Some(((-0.0f64).to_bits(), 0)));
        assert_eq!(bits(&[7.0]), Some((7f64.to_bits(), 7f64.to_bits())));
        assert_eq!(bits(&[f64::NAN, f64::INFINITY]), None);
        assert_eq!(bits(&[]), None);
    }
}
