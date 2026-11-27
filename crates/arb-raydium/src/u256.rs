//! Fixed-width 256-bit unsigned integer for CLMM amount math.
//!
//! The on-chain `liquidity_math`/`sqrt_price_math` libraries compute
//! `L * (sqrt_b - sqrt_a)` and `sqrt_a * sqrt_b` in U256 before dividing.
//! This module provides exactly the operations those computations need:
//! checked add/sub, multiplication by a u128, shifts by 64, comparison,
//! and an exact bit-by-bit long division. No floats, no approximate
//! reciprocal: division is an exact `O(bits)` schoolbook loop.
//!
//! Overflow policy: every operation that can overflow returns `None` and the
//! callers surface a typed rejection; nothing wraps silently.

use std::cmp::Ordering;

/// Little-endian 256-bit unsigned integer: `lo` holds bits `[0, 128)`,
/// `hi` bits `[128, 256)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U256 {
    pub lo: u128,
    pub hi: u128,
}

impl U256 {
    pub const ZERO: U256 = U256 { lo: 0, hi: 0 };

    pub fn from_u128(v: u128) -> Self {
        U256 { lo: v, hi: 0 }
    }

    pub fn is_zero(&self) -> bool {
        self.lo == 0 && self.hi == 0
    }

    pub fn bit(&self, index: usize) -> bool {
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
        let lo = self.lo.wrapping_sub(other.lo);
        let borrow = u128::from(self.lo < other.lo);
        let hi = self.hi.checked_sub(other.hi)?.checked_sub(borrow)?;
        Some(U256 { lo, hi })
    }

    pub fn checked_mul_u128(self, other: u128) -> Option<U256> {
        // self = hi*2^128 + lo; hi*other*2^128 always overflows for other > 0.
        if self.hi != 0 && other != 0 {
            return None;
        }
        let (hi, lo) = umul_wide(self.lo, other);
        Some(U256 { lo, hi })
    }

    pub fn checked_shl(self, shift: u32) -> Option<U256> {
        if shift >= 256 {
            return None;
        }
        if shift == 0 {
            return Some(self);
        }
        if shift < 128 {
            let top = self.hi >> (128 - shift);
            if top != 0 {
                return None;
            }
            let lo = self.lo << shift;
            let hi = (self.hi << shift) | (self.lo >> (128 - shift));
            Some(U256 { lo, hi })
        } else {
            if self.hi != 0 {
                return None;
            }
            let hi = self.lo.checked_shl(shift - 128)?;
            Some(U256 { lo: 0, hi })
        }
    }

    pub fn checked_shr(self, shift: u32) -> Option<U256> {
        if shift >= 256 {
            return None;
        }
        if shift == 0 {
            return Some(self);
        }
        if shift < 128 {
            let lo = (self.lo >> shift) | (self.hi << (128 - shift));
            let hi = self.hi >> shift;
            Some(U256 { lo, hi })
        } else {
            Some(U256 {
                lo: self.hi >> (shift - 128),
                hi: 0,
            })
        }
    }

    /// Exact long division: `(quotient, remainder)`. `None` on zero divisor.
    /// Requires `divisor > 0`; the running remainder always stays `< divisor`
    /// so the in-loop shift is safe unless `divisor > 2^255`, in which case
    /// `None` is returned instead of wrapping.
    pub fn checked_div_rem(self, divisor: U256) -> Option<(U256, U256)> {
        if divisor.is_zero() {
            return None;
        }
        let mut quotient = U256::ZERO;
        let mut remainder = U256::ZERO;
        for index in (0..256).rev() {
            remainder = remainder.checked_shl(1)?;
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

    pub fn checked_div(self, divisor: U256) -> Option<U256> {
        self.checked_div_rem(divisor).map(|(q, _)| q)
    }

    /// `(self * other + (other - 1)) / other`, exact ceiling division.
    pub fn checked_div_ceil(self, divisor: U256) -> Option<U256> {
        let one = U256::from_u128(1);
        let bump = divisor.checked_sub(one)?;
        self.checked_add(bump)?.checked_div(divisor)
    }

    pub fn to_u64_checked(self) -> Option<u64> {
        if self.hi != 0 {
            return None;
        }
        u64::try_from(self.lo).ok()
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.hi.cmp(&other.hi) {
            Ordering::Equal => self.lo.cmp(&other.lo),
            ord => ord,
        }
    }
}

/// 128x128 -> 256 wide multiply as `(hi, lo)`; cannot overflow for u128 inputs.
fn umul_wide(a: u128, b: u128) -> (u128, u128) {
    let a_lo = a & 0xFFFF_FFFF_FFFF_FFFF;
    let a_hi = a >> 64;
    let b_lo = b & 0xFFFF_FFFF_FFFF_FFFF;
    let b_hi = b >> 64;

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let mid = (ll >> 64) + (lh & 0xFFFF_FFFF_FFFF_FFFF) + (hl & 0xFFFF_FFFF_FFFF_FFFF);
    let lo = (ll & 0xFFFF_FFFF_FFFF_FFFF) | (mid << 64);
    let hi = hh + (lh >> 64) + (hl >> 64) + (mid >> 64);
    (hi, lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mul_u128_basic_and_overflow() {
        let x = U256::from_u128(u128::MAX);
        let prod = x.checked_mul_u128(u128::MAX).expect("fits");
        assert_eq!(prod.hi, u128::MAX - 1);
        assert_eq!(prod.lo, 1);

        let big = U256 { lo: 0, hi: 1 };
        assert!(big.checked_mul_u128(u128::MAX).is_none());
    }

    #[test]
    fn shifts_round_trip() {
        let x = U256::from_u128(0xDEAD_BEEF);
        let shifted = x.checked_shl(64).expect("fits");
        assert_eq!(shifted.lo, 0xDEAD_BEEF << 64);
        assert_eq!(shifted.hi, 0);
        assert_eq!(shifted.checked_shr(64).expect("fits"), x);
        assert!(U256::from_u128(1).checked_shl(256).is_none());
    }

    #[test]
    fn div_rem_exact() {
        let num = U256 { lo: 0, hi: 1 };
        let (q, r) = num.checked_div_rem(U256::from_u128(2)).expect("ok");
        assert_eq!(q.hi, 0);
        assert_eq!(q.lo, 1u128 << 127);
        assert_eq!(r, U256::ZERO);

        let (q, r) = U256::from_u128(10)
            .checked_div_rem(U256::from_u128(3))
            .expect("ok");
        assert_eq!(q.lo, 3);
        assert_eq!(r.lo, 1);
    }

    #[test]
    fn div_ceil_matches() {
        let q = U256::from_u128(10)
            .checked_div_ceil(U256::from_u128(3))
            .expect("ok");
        assert_eq!(q.lo, 4);
    }
}

/// 512-bit unsigned integer as two 256-bit halves (little-endian). Exists
/// only to hold the wide product of `mul_div` before an exact division.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct U512 {
    pub lo: U256,
    pub hi: U256,
}

impl U512 {
    pub const ZERO: U512 = U512 {
        lo: U256::ZERO,
        hi: U256::ZERO,
    };

    fn bit(&self, index: usize) -> bool {
        if index < 256 {
            self.lo.bit(index)
        } else {
            self.hi.bit(index - 256)
        }
    }

    fn set_bit(&mut self, index: usize) {
        if index < 256 {
            self.lo.set_bit(index);
        } else {
            self.hi.set_bit(index - 256);
        }
    }
}

/// Full 256x256 -> 512 wide multiply (cannot overflow).
pub fn wide_mul(a: U256, b: U256) -> U512 {
    // Decompose into 64-bit limbs (little-endian): a = sum a[i] * 2^(64 i).
    let limbs = |v: U256| -> [u64; 4] {
        [
            (v.lo & 0xFFFF_FFFF_FFFF_FFFF) as u64,
            (v.lo >> 64) as u64,
            (v.hi & 0xFFFF_FFFF_FFFF_FFFF) as u64,
            (v.hi >> 64) as u64,
        ]
    };
    let a_limbs = limbs(a);
    let b_limbs = limbs(b);
    let mut out = [0u64; 8];
    for (i, &a_limb) in a_limbs.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &b_limb) in b_limbs.iter().enumerate() {
            let t = u128::from(a_limb) * u128::from(b_limb) + u128::from(out[i + j]) + carry;
            out[i + j] = (t & 0xFFFF_FFFF_FFFF_FFFF) as u64;
            carry = t >> 64;
        }
        let mut k = i + 4;
        while carry > 0 && k < 8 {
            let t = u128::from(out[k]) + carry;
            out[k] = (t & 0xFFFF_FFFF_FFFF_FFFF) as u64;
            carry = t >> 64;
            k += 1;
        }
    }
    U512 {
        lo: U256 {
            lo: (u128::from(out[1]) << 64) | u128::from(out[0]),
            hi: (u128::from(out[3]) << 64) | u128::from(out[2]),
        },
        hi: U256 {
            lo: (u128::from(out[5]) << 64) | u128::from(out[4]),
            hi: (u128::from(out[7]) << 64) | u128::from(out[6]),
        },
    }
}

/// Exact division of a 512-bit value by a 256-bit divisor:
/// `(quotient, remainder)`. `None` on zero divisor or when the running
/// remainder could overflow (divisor > 2^255, i.e. `d.hi >= 2^127`).
pub fn wide_div_rem(x: U512, d: U256) -> Option<(U512, U256)> {
    if d.is_zero() {
        return None;
    }
    // Remainder invariant r < d requires r << 1 < 2^256, i.e. d <= 2^255.
    if d.hi >= (1u128 << 127) {
        return None;
    }
    let mut quotient = U512::ZERO;
    let mut remainder = U256::ZERO;
    for index in (0..512).rev() {
        let top = remainder.hi >> 127;
        remainder = remainder.checked_shl(1)?;
        if top != 0 {
            return None;
        }
        if x.bit(index) {
            remainder.lo |= 1;
        }
        if remainder >= d {
            remainder = remainder.checked_sub(d)?;
            quotient.set_bit(index);
        }
    }
    Some((quotient, remainder))
}

/// Exact `(a * b) / d` with a 512-bit intermediate, floored, result must fit
/// u128.
pub fn mul_div_floor_256(a: U256, b: u128, d: U256) -> Option<u128> {
    let prod = wide_mul(a, U256::from_u128(b));
    let (q, _) = wide_div_rem(prod, d)?;
    narrow_u512_quotient(q)
}

/// Exact `(a * b + d - 1) / d` with a 512-bit intermediate, result must fit
/// u128.
pub fn mul_div_ceil_256(a: U256, b: u128, d: U256) -> Option<u128> {
    let prod = wide_mul(a, U256::from_u128(b));
    let (q, r) = wide_div_rem(prod, d)?;
    let out = narrow_u512_quotient(q)?;
    if r != U256::ZERO {
        return out.checked_add(1);
    }
    Some(out)
}

/// Narrows a 512-bit quotient to u128, rejecting any quotient that does not
/// fit exactly.
fn narrow_u512_quotient(q: U512) -> Option<u128> {
    if q.hi != U256::ZERO || q.lo.hi != 0 {
        return None;
    }
    Some(q.lo.lo)
}

#[cfg(test)]
mod wide_tests {
    use super::*;

    #[test]
    fn wide_mul_matches_naive() {
        let a = U256::from_u128(u128::MAX);
        let p = wide_mul(a, U256::from_u128(u128::MAX));
        assert_eq!(p.lo.lo, 1);
        assert_eq!(p.lo.hi, u128::MAX - 1);
        assert_eq!(p.hi, U256::ZERO);
    }

    #[test]
    fn wide_div_exact() {
        // 2^384 / 2^128 = 2^256
        let x = U512 {
            lo: U256::ZERO,
            hi: U256 { lo: 0, hi: 1 },
        };
        let (q, r) = wide_div_rem(x, U256 { lo: 0, hi: 1 }).expect("ok");
        assert_eq!(q.lo, U256::ZERO);
        assert_eq!(q.hi, U256 { lo: 1, hi: 0 });
        assert_eq!(r, U256::ZERO);
    }

    #[test]
    fn mul_div_256_rounds() {
        let a = U256::from_u128(u128::MAX);
        // (2^128-1)^2 / (2^128-1) = 2^128-1 exactly
        assert_eq!(
            mul_div_floor_256(a, u128::MAX, U256::from_u128(u128::MAX)),
            Some(u128::MAX)
        );
        // ceil(10/3) = 4
        assert_eq!(
            mul_div_ceil_256(U256::from_u128(10), 1, U256::from_u128(3)),
            Some(4)
        );
    }
}
