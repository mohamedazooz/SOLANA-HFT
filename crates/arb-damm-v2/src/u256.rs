//! Minimal 256-bit unsigned integer for DAMM v2 concentrated-liquidity math.
//!
//! The on-chain program computes sqrt-price updates and delta amounts in
//! 256-bit intermediates (`u128x128_math::mul_div_u256` over `U256`). This
//! module provides exactly the operations those computations need: widening
//! `u128 * u128`, checked add/sub, exact bit-by-bit division with either
//! rounding direction, and integer square root. No floats, no approximate
//! reciprocals.
//!
//! Overflow policy: every operation that can overflow returns `None` and the
//! callers surface a typed rejection; nothing wraps silently. Operations that
//! are mathematically incapable of overflowing (widening multiply) are total.

use std::cmp::Ordering;

/// Little-endian 256-bit unsigned integer: `lo` holds bits `[0, 128)`,
/// `hi` bits `[128, 256)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U256 {
    pub lo: u128,
    pub hi: u128,
}

const LO_MASK: u128 = u128::MAX >> 64;

impl U256 {
    pub const ZERO: U256 = U256 { lo: 0, hi: 0 };

    pub const fn from_u128(v: u128) -> Self {
        U256 { lo: v, hi: 0 }
    }

    /// `v << 128` for a 64-bit `v` (never overflows).
    pub const fn shifted_up(v: u64) -> Self {
        U256 {
            lo: 0,
            hi: v as u128,
        }
    }

    pub const fn is_zero(self) -> bool {
        self.lo == 0 && self.hi == 0
    }

    pub fn bit(self, index: usize) -> bool {
        if index < 128 {
            self.lo >> index & 1 == 1
        } else {
            self.hi >> (index - 128) & 1 == 1
        }
    }

    fn set_bit(&mut self, index: usize) {
        if index < 128 {
            self.lo |= 1u128 << index;
        } else {
            self.hi |= 1u128 << (index - 128);
        }
    }

    pub fn checked_add(self, other: U256) -> Option<U256> {
        let (lo, carry) = self.lo.overflowing_add(other.lo);
        let hi = self
            .hi
            .checked_add(other.hi)?
            .checked_add(u128::from(carry))?;
        Some(U256 { lo, hi })
    }

    pub fn checked_sub(self, other: U256) -> Option<U256> {
        if self < other {
            return None;
        }
        let (lo, borrow) = self.lo.overflowing_sub(other.lo);
        let hi = self
            .hi
            .checked_sub(other.hi)?
            .checked_sub(u128::from(borrow))?;
        Some(U256 { lo, hi })
    }

    /// Value >> 128, i.e. the high half (exact floor shift by 128 bits).
    pub const fn high_half(self) -> u128 {
        self.hi
    }

    /// Value >> 64 narrowed to u128; `None` when any bit >= 192 is set.
    pub fn shr64_to_u128(self) -> Option<u128> {
        if self.hi >= 1u128 << 64 {
            return None;
        }
        Some((self.hi << 64) | (self.lo >> 64))
    }

    pub fn to_u128_checked(self) -> Option<u128> {
        if self.hi != 0 {
            return None;
        }
        Some(self.lo)
    }

    pub fn to_u64_checked(self) -> Option<u64> {
        if self.hi != 0 || self.lo > u128::from(u64::MAX) {
            return None;
        }
        Some(self.lo as u64)
    }

    /// Exact floor division with remainder. `None` on zero divisor.
    pub fn div_rem(self, divisor: U256) -> Option<(U256, U256)> {
        if divisor.is_zero() {
            return None;
        }
        let mut quotient = U256::ZERO;
        let mut remainder = U256::ZERO;
        for index in (0..256).rev() {
            // remainder < divisor <= 2^256 - 1, so the shift cannot overflow.
            remainder = U256 {
                lo: remainder.lo << 1,
                hi: (remainder.hi << 1) | (remainder.lo >> 127),
            };
            if self.bit(index) {
                remainder.lo |= 1;
            }
            if remainder >= divisor {
                remainder = remainder.checked_sub(divisor)?;
                quotient.set_bit(index);
            }
        }
        Some((quotient, remainder))
    }

    /// Exact division rounded up (ceil); `None` on zero divisor or quotient
    /// overflow when bumping the floor quotient.
    pub fn div_ceil(self, divisor: U256) -> Option<(U256, U256)> {
        let (q, r) = self.div_rem(divisor)?;
        if r != U256::ZERO {
            let q = q.checked_add(U256::from_u128(1))?;
            return Some((q, U256::ZERO));
        }
        Some((q, r))
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.hi.cmp(&other.hi).then_with(|| self.lo.cmp(&other.lo))
    }
}

/// Exact widening product of two 128-bit integers (cannot overflow).
pub fn mul_u128(a: u128, b: u128) -> U256 {
    let a_lo = a & LO_MASK;
    let a_hi = a >> 64;
    let b_lo = b & LO_MASK;
    let b_hi = b >> 64;

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let mid = (ll >> 64) + (lh & LO_MASK) + (hl & LO_MASK);
    U256 {
        lo: (ll & LO_MASK) | ((mid & LO_MASK) << 64),
        hi: hh + (lh >> 64) + (hl >> 64) + (mid >> 64),
    }
}

/// Floor integer square root of a 256-bit integer (binary search on the
/// 128-bit result domain, exact widening-multiply comparisons; the result
/// always fits `u128` because `n < 2^256`).
pub fn isqrt_u256(n: U256) -> u128 {
    if n.is_zero() {
        return 0;
    }
    let mut lo: u128 = 1;
    let mut hi: u128 = u128::MAX;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let sq = mul_u128(mid, mid);
        if sq.hi < n.hi || (sq.hi == n.hi && sq.lo <= n.lo) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening_multiply_matches_naive_small() {
        assert_eq!(mul_u128(0, 12345), U256::ZERO);
        assert_eq!(mul_u128(3, 7), U256::from_u128(21));
        assert_eq!(mul_u128(1 << 64, 1 << 64), U256 { lo: 0, hi: 1 });
    }

    #[test]
    fn widening_multiply_max_operand() {
        let p = mul_u128(u128::MAX, u128::MAX);
        assert_eq!(p.hi, u128::MAX - 1);
        assert_eq!(p.lo, 1);
        // Cross-check against u128::overflowing_mul low half.
        let (low, _overflowed) = u128::MAX.overflowing_mul(u128::MAX);
        assert_eq!(p.lo, low);
    }

    #[test]
    fn widening_multiply_scatters_64_bit_limbs() {
        let a = 0x0123_4567_89AB_CDEF_1122_3344_5566_7788u128;
        let b = 0xFEDC_BA98_7654_3210_0FF1_2233_4455_6677u128;
        let p = mul_u128(a, b);
        let (low, _hi_overflow) = a.overflowing_mul(b);
        assert_eq!(p.lo, low);
        // Verify via base-2^64 schoolbook.
        let a0 = a & LO_MASK;
        let a1 = a >> 64;
        let b0 = b & LO_MASK;
        let b1 = b >> 64;
        let ll = a0 * b0;
        let mid = a0 * b1 + a1 * b0 + (ll >> 64);
        assert_eq!(p.lo, (ll & LO_MASK) | (mid << 64));
        assert_eq!(p.hi, a1 * b1 + (mid >> 64));
    }

    #[test]
    fn div_rem_exact_and_with_remainder() {
        let d = 0x5678u128;
        let q_expected = 0xDEAD_BEEF_1234_5678u128;
        let r_expected = 0x4321u128;
        let x = mul_u128(q_expected, d)
            .checked_add(U256::from_u128(r_expected))
            .expect("fits");
        let (q, r) = x.div_rem(U256::from_u128(d)).expect("ok");
        assert_eq!(q.to_u128_checked(), Some(q_expected));
        assert_eq!(r.to_u128_checked(), Some(r_expected));
    }

    #[test]
    fn div_rem_handles_256_bit_quotient() {
        let x = U256 {
            lo: 0x1234_5678_9ABC_DEF0,
            hi: 1u128 << 127,
        };
        let (q, r) = x.div_rem(U256::from_u128(3)).expect("ok");
        let three_hi = mul_u128(q.hi, 3);
        assert_eq!(three_hi.hi, 0, "3 * q.hi fits u128 for this case");
        let back = mul_u128(q.lo, 3)
            .checked_add(U256 {
                lo: 0,
                hi: three_hi.lo,
            })
            .expect("fits")
            .checked_add(U256::from_u128(r.to_u128_checked().expect("r fits")))
            .expect("fits");
        assert_eq!(back, x);
        assert!(q.hi > 0);
    }

    #[test]
    fn div_ceil_rounds_up_only_on_remainder() {
        assert_eq!(
            U256::from_u128(10)
                .div_ceil(U256::from_u128(3))
                .expect("ok")
                .0
                .to_u128_checked(),
            Some(4)
        );
        assert_eq!(
            U256::from_u128(9)
                .div_ceil(U256::from_u128(3))
                .expect("ok")
                .0
                .to_u128_checked(),
            Some(3)
        );
    }

    #[test]
    fn div_rem_rejects_zero_divisor() {
        assert!(U256::from_u128(1).div_rem(U256::ZERO).is_none());
    }

    #[test]
    fn ordering_is_high_then_low() {
        assert!(
            U256 {
                lo: u128::MAX,
                hi: 0
            } < U256 { lo: 0, hi: 1 }
        );
        assert!(
            U256 { lo: 1, hi: 1 }
                > U256 {
                    lo: u128::MAX,
                    hi: 0
                }
        );
    }

    #[test]
    fn isqrt_matches_known_values() {
        assert_eq!(isqrt_u256(U256::ZERO), 0);
        assert_eq!(isqrt_u256(U256::from_u128(15)), 3);
        assert_eq!(isqrt_u256(U256::from_u128(16)), 4);
        assert_eq!(isqrt_u256(mul_u128(3037000499, 3037000499)), 3037000499);
        // (2^128 - 1)^2 has sqrt floor 2^128 - 1 which fits u128 exactly.
        let n = mul_u128(u128::MAX, u128::MAX);
        assert_eq!(isqrt_u256(n), u128::MAX);
        // 2^254: sqrt = 2^127
        assert_eq!(
            isqrt_u256(U256 {
                lo: 0,
                hi: 1 << 126
            }),
            1u128 << 127
        );
    }

    #[test]
    fn isqrt_is_floor_of_true_sqrt() {
        for n in [1u128, 2, 3, 4, 99, 100, 101, 1 << 40, (1 << 40) - 1] {
            let r = isqrt_u256(U256::from_u128(n));
            assert!(r * r <= n);
            assert!((r + 1) * (r + 1) > n);
        }
    }

    #[test]
    fn shifted_up_places_value_in_high_half() {
        let v = U256::shifted_up(5);
        assert_eq!(v.hi, 5);
        assert_eq!(v.lo, 0);
    }

    #[test]
    fn high_half_is_exact_floor_shift_128() {
        let p = mul_u128(1u128 << 100, 1u128 << 100);
        assert_eq!(p.high_half(), 1u128 << 72);
    }

    #[test]
    fn shr64_rejects_values_with_bits_above_192() {
        let v = U256 {
            lo: 0,
            hi: 1u128 << 64,
        };
        assert!(v.shr64_to_u128().is_none());
        let ok = U256 {
            lo: 0,
            hi: (1u128 << 64) - 1,
        };
        assert_eq!(ok.shr64_to_u128(), Some(((1u128 << 64) - 1) << 64));
    }
}
