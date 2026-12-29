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
//!
//! Canonical home / dedup notes: the overlapping primitives (`checked_add`,
//! `checked_sub`, widening `u128 * u128`, `* u128` / `* u64`) delegate to
//! `arb_math` (`U256`, `mul_u256`, `u256_mul_u128` in
//! `crates/arb-math/src/lib.rs`). `arb-math`'s `wide.rs` is a distinct
//! `[u128; 4]`-limb `U512`/`U1024` for `sqrt_ratio_q256`, not this `U256`,
//! and offers no 512-bit wide-divide equivalent.
//! `arb-math::U256` is not re-exported here: it has no inherent
//! `checked_shl`/`checked_shr`/`bit`/`checked_div_rem`/`ZERO`/`from_u128`,
//! and inherent impls cannot be added from another crate (orphan rule), so
//! re-exporting it would break every caller in this crate.
//! DIVERGENCE kept local: `checked_mul_u128` rejects any `hi != 0`
//! (`hi == 1, other == 1` -> `None`) whereas `arb_math::u256_mul_u128`
//! returns `Some(2^128)`; the guard in that method preserves the observed
//! semantics. `checked_div_rem`/`checked_div_ceil` (Knuth Algorithm D) and
//! the `U512` wide ops stay local: `arb-math` has no `U256 / U256` division.

use std::cmp::Ordering;

/// Little-endian 256-bit unsigned integer: `lo` holds bits `[0, 128)`,
/// `hi` bits `[128, 256)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct U256 {
    /// Low limb: bits `[0, 128)`.
    pub lo: u128,
    /// High limb: bits `[128, 256)`.
    pub hi: u128,
}

/// Field-for-field conversion to the canonical `arb_math::U256` (same
/// `hi`/`lo` limbs, no arithmetic) so overlapping ops can delegate to it.
fn to_math(v: U256) -> arb_math::U256 {
    arb_math::U256 { hi: v.hi, lo: v.lo }
}

fn from_math(v: arb_math::U256) -> U256 {
    U256 { lo: v.lo, hi: v.hi }
}

impl U256 {
    /// The value zero.
    pub const ZERO: U256 = U256 { lo: 0, hi: 0 };

    /// Widens a `u128` into a `U256` with a zero high limb.
    pub fn from_u128(v: u128) -> Self {
        U256 { lo: v, hi: 0 }
    }

    /// Returns whether both limbs are zero.
    pub fn is_zero(&self) -> bool {
        self.lo == 0 && self.hi == 0
    }

    /// Returns bit `index` (0-based from the least-significant bit).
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

    /// Checked addition; `None` on overflow past 256 bits.
    pub fn checked_add(self, other: U256) -> Option<U256> {
        to_math(self).checked_add(to_math(other)).map(from_math)
    }

    /// Checked subtraction; `None` when `other` exceeds `self`.
    pub fn checked_sub(self, other: U256) -> Option<U256> {
        to_math(self).checked_sub(to_math(other)).map(from_math)
    }

    /// Checked multiplication by a `u128`; `None` on overflow, and also when
    /// `self.hi != 0` and `other != 0` (this crate's observed guard, unlike
    /// `arb_math::u256_mul_u128`).
    pub fn checked_mul_u128(self, other: u128) -> Option<U256> {
        // DIVERGENCE from `arb_math::u256_mul_u128` (see module doc):
        // self = hi*2^128 + lo; any hi != 0 with other != 0 is rejected
        // here even when the product would fit in 256 bits.
        if self.hi != 0 && other != 0 {
            return None;
        }
        arb_math::u256_mul_u128(to_math(self), other)
            .ok()
            .map(from_math)
    }

    /// Checked multiplication by a `u64`; `None` on overflow past 256 bits.
    pub fn checked_mul_u64(self, other: u64) -> Option<U256> {
        arb_math::u256_mul_u128(to_math(self), u128::from(other))
            .ok()
            .map(from_math)
    }

    /// Checked left shift; `None` for shifts >= 256 or bits shifted out.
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

    /// Checked logical right shift; `None` for shifts >= 256.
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
        if divisor.hi < (1u128 << 127) {
            // divisor <= 2^255 keeps every running remainder below 2^256, so
            // the exact division is total and matches the reference loop.
            let u = [
                self.lo as u64,
                (self.lo >> 64) as u64,
                self.hi as u64,
                (self.hi >> 64) as u64,
            ];
            let v = [
                divisor.lo as u64,
                (divisor.lo >> 64) as u64,
                divisor.hi as u64,
                (divisor.hi >> 64) as u64,
            ];
            let un = trim_len(&u);
            let vn = trim_len(&v);
            if un < vn {
                return Some((U256::ZERO, self));
            }
            let (q, qn, r, rn) = knuth_div_rem_limbwise(&u[..un], &v[..vn]);
            return Some((u256_from_limbs(&q[..qn]), u256_from_limbs(&r[..rn])));
        }
        self.checked_div_rem_reference(divisor)
    }

    /// Original bit-by-bit loop, kept for the pathological `divisor > 2^255`
    /// regime whose `None`-on-overflow pattern is part of the observed API.
    fn checked_div_rem_reference(self, divisor: U256) -> Option<(U256, U256)> {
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

    /// Checked exact division, discarding the remainder; `None` on a zero
    /// divisor or the overflow regime documented on [`Self::checked_div_rem`].
    pub fn checked_div(self, divisor: U256) -> Option<U256> {
        self.checked_div_rem(divisor).map(|(q, _)| q)
    }

    /// `(self * other + (other - 1)) / other`, exact ceiling division.
    pub fn checked_div_ceil(self, divisor: U256) -> Option<U256> {
        let one = U256::from_u128(1);
        let bump = divisor.checked_sub(one)?;
        self.checked_add(bump)?.checked_div(divisor)
    }

    /// Converts to `u64`; `None` when the value exceeds `u64::MAX`.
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
    /// Low 256 bits.
    pub lo: U256,
    /// High 256 bits.
    pub hi: U256,
}

impl U512 {
    /// The value zero.
    pub const ZERO: U512 = U512 {
        lo: U256::ZERO,
        hi: U256::ZERO,
    };

    #[cfg(test)]
    fn bit(&self, index: usize) -> bool {
        if index < 256 {
            self.lo.bit(index)
        } else {
            self.hi.bit(index - 256)
        }
    }

    #[cfg(test)]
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
    let x_l = x_limbs(x);
    let d_l = d_limbs(d);
    let un = trim_len(&x_l);
    let vn = trim_len(&d_l);
    if un == 0 {
        return Some((U512::ZERO, U256::ZERO));
    }
    if un < vn {
        return Some((U512::ZERO, u256_from_limbs(&x_l[..un])));
    }
    let (q, qn, r, rn) = knuth_div_rem_limbwise(&x_l[..un], &d_l[..vn]);
    Some((u512_from_limbs(&q[..qn]), u256_from_limbs(&r[..rn])))
}

fn x_limbs(x: U512) -> [u64; 8] {
    [
        x.lo.lo as u64,
        (x.lo.lo >> 64) as u64,
        x.lo.hi as u64,
        (x.lo.hi >> 64) as u64,
        x.hi.lo as u64,
        (x.hi.lo >> 64) as u64,
        x.hi.hi as u64,
        (x.hi.hi >> 64) as u64,
    ]
}

fn d_limbs(d: U256) -> [u64; 4] {
    [
        d.lo as u64,
        (d.lo >> 64) as u64,
        d.hi as u64,
        (d.hi >> 64) as u64,
    ]
}

/// Length of the significant (most-significant nonzero) prefix of the limbs.
fn trim_len(limbs: &[u64]) -> usize {
    let mut end = limbs.len();
    while end > 0 && limbs[end - 1] == 0 {
        end -= 1;
    }
    end
}

fn u256_from_limbs(limbs: &[u64]) -> U256 {
    let mut lo = 0u128;
    let mut hi = 0u128;
    for (i, &l) in limbs.iter().enumerate().take(2) {
        lo |= u128::from(l) << (64 * i);
    }
    for (i, &l) in limbs.iter().enumerate().skip(2).take(2) {
        hi |= u128::from(l) << (64 * (i - 2));
    }
    U256 { lo, hi }
}

fn u512_from_limbs(limbs: &[u64]) -> U512 {
    let part = |from: usize| -> U256 {
        let mut lo = 0u128;
        let mut hi = 0u128;
        for (i, &l) in limbs.iter().enumerate().skip(from).take(2) {
            lo |= u128::from(l) << (64 * (i - from));
        }
        for (i, &l) in limbs.iter().enumerate().skip(from + 2).take(2) {
            hi |= u128::from(l) << (64 * (i - from - 2));
        }
        U256 { lo, hi }
    };
    U512 {
        lo: part(0),
        hi: part(4),
    }
}

/// Knuth Algorithm D (TAOCP 4.3.1) on 64-bit little-endian limbs: normalized
/// two-limb quotient estimates with add-back correction, as used by GMP and
/// ruint-style big integers. Exact for arbitrary inputs; both slices must be
/// trimmed, `v` nonzero, and `u.len() >= v.len()`. Returns trimmed
/// `(quotient, quotient_len, remainder, remainder_len)`.
fn knuth_div_rem_limbwise(u: &[u64], v: &[u64]) -> ([u64; 8], usize, [u64; 4], usize) {
    const BASE: u128 = 1u128 << 64;
    let n = v.len();
    let m = u.len();
    debug_assert!((1..=4).contains(&n) && m >= n && m <= 8);
    if n == 1 {
        let d = u128::from(v[0]);
        let mut q = [0u64; 8];
        let mut rem: u128 = 0;
        for i in (0..m).rev() {
            let cur = (rem << 64) | u128::from(u[i]);
            q[i] = (cur / d) as u64;
            rem = cur % d;
        }
        let qn = trim_len(&q);
        let mut r = [0u64; 4];
        r[0] = rem as u64;
        let rn = usize::from(rem != 0);
        return (q, qn, r, rn);
    }
    let s = v[n - 1].leading_zeros();
    let mut vn = [0u64; 4];
    if s == 0 {
        vn[..n].copy_from_slice(v);
    } else {
        for i in (1..n).rev() {
            vn[i] = (v[i] << s) | (v[i - 1] >> (64 - s));
        }
        vn[0] = v[0] << s;
    }
    let mut un = [0u64; 9];
    if s == 0 {
        un[..m].copy_from_slice(u);
    } else {
        un[m] = u[m - 1] >> (64 - s);
        for i in (1..m).rev() {
            un[i] = (u[i] << s) | (u[i - 1] >> (64 - s));
        }
        un[0] = u[0] << s;
    }
    let mut q = [0u64; 8];
    for j in (0..=m - n).rev() {
        let num = ((u128::from(un[j + n])) << 64) | u128::from(un[j + n - 1]);
        let d1 = u128::from(vn[n - 1]);
        let mut qhat = num / d1;
        let mut rhat = num % d1;
        while qhat >= BASE
            || qhat * u128::from(vn[n - 2]) > ((rhat << 64) | u128::from(un[j + n - 2]))
        {
            qhat -= 1;
            rhat += d1;
            if rhat >= BASE {
                break;
            }
        }
        let mut borrow: i128 = 0;
        let mut carry: u128 = 0;
        for i in 0..n {
            let p = qhat * u128::from(vn[i]) + carry;
            carry = p >> 64;
            let t = i128::from(un[i + j]) - i128::from(p as u64) - borrow;
            un[i + j] = t as u64;
            borrow = i128::from(t < 0);
        }
        let t = i128::from(un[j + n]) - i128::from(carry as u64) - borrow;
        un[j + n] = t as u64;
        if t < 0 {
            qhat -= 1;
            let mut carry2: u128 = 0;
            for i in 0..n {
                let sum = u128::from(un[i + j]) + u128::from(vn[i]) + carry2;
                un[i + j] = sum as u64;
                carry2 = sum >> 64;
            }
            un[j + n] = un[j + n].wrapping_add(carry2 as u64);
        }
        q[j] = qhat as u64;
    }
    let mut r = [0u64; 4];
    if s == 0 {
        r[..n].copy_from_slice(&un[..n]);
    } else {
        for i in 0..n - 1 {
            r[i] = (un[i] >> s) | (un[i + 1] << (64 - s));
        }
        r[n - 1] = un[n - 1] >> s;
    }
    let qn = trim_len(&q);
    let rn = trim_len(&r);
    (q, qn, r, rn)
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

#[cfg(test)]
mod equivalence_tests {
    use super::*;

    struct XorShift(u64);
    impl XorShift {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn next_u128(&mut self) -> u128 {
            (u128::from(self.next_u64()) << 64) | u128::from(self.next_u64())
        }
        fn next_u256(&mut self) -> U256 {
            U256 {
                lo: self.next_u128(),
                hi: self.next_u128(),
            }
        }
    }

    fn wide_div_rem_reference(x: U512, d: U256) -> Option<(U512, U256)> {
        if d.is_zero() {
            return None;
        }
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

    #[test]
    fn u256_div_matches_bit_loop() {
        let mut rng = XorShift(0x243F_6A88_85A3_08D3);
        for _ in 0..20_000 {
            let x = rng.next_u256();
            let d = rng.next_u256();
            if d.hi >= (1u128 << 127) {
                continue;
            }
            let fast = x.checked_div_rem(d);
            let reference = x.checked_div_rem_reference(d);
            assert_eq!(fast, reference, "x={x:?} d={d:?}");
            if let Some((q, r)) = fast {
                assert!(r < d);
                assert!(q <= x, "quotient out of range: x={x:?} d={d:?} q={q:?}");
            }
        }
    }

    #[test]
    fn u256_div_edge_cases() {
        let cases: &[(U256, U256)] = &[
            (U256::ZERO, U256::from_u128(1)),
            (U256::from_u128(1), U256::from_u128(1)),
            (U256::from_u128(7), U256::from_u128(1)),
            (U256::from_u128(5), U256::from_u128(9)),
            (U256 { lo: 0, hi: 1 }, U256::from_u128(2)),
            (
                U256 {
                    lo: u128::MAX,
                    hi: u128::MAX,
                },
                U256 { lo: 0, hi: 1 },
            ),
            (
                U256 {
                    lo: u128::MAX,
                    hi: u128::MAX,
                },
                U256 {
                    lo: u128::MAX,
                    hi: u128::MAX,
                },
            ),
            (U256 { lo: 0, hi: 1 }, U256 { lo: 1, hi: 0 }),
        ];
        for &(x, d) in cases {
            assert_eq!(
                x.checked_div_rem(d),
                x.checked_div_rem_reference(d),
                "x={x:?} d={d:?}"
            );
        }
        assert!(U256::from_u128(1).checked_div_rem(U256::ZERO).is_none());
    }

    #[test]
    fn wide_div_matches_bit_loop() {
        let mut rng = XorShift(0x1319_8A2E_0370_7344);
        for _ in 0..20_000 {
            let a = rng.next_u256();
            let b = rng.next_u256();
            let x = U512 { lo: a, hi: b };
            let d = rng.next_u256();
            if d.hi >= (1u128 << 127) {
                continue;
            }
            let fast = wide_div_rem(x, d);
            let reference = wide_div_rem_reference(x, d);
            assert_eq!(fast, reference, "x={x:?} d={d:?}");
            if let Some((_q, r)) = fast {
                assert!(r < d);
            }
        }
    }

    #[test]
    fn wide_div_edge_cases() {
        let one = U256::from_u128(1);
        let max = U256 {
            lo: u128::MAX,
            hi: u128::MAX,
        };
        let big_x = U512 {
            lo: U256::ZERO,
            hi: U256 { lo: 0, hi: 1 },
        };
        let cases: &[(U512, U256)] = &[
            (U512::ZERO, one),
            (
                U512 {
                    lo: max,
                    hi: U256::ZERO,
                },
                one,
            ),
            (
                U512 {
                    lo: max,
                    hi: U256::ZERO,
                },
                max,
            ),
            (big_x, U256 { lo: 0, hi: 1 }),
            (big_x, U256 { lo: 0, hi: 1 << 63 }),
            (
                U512 {
                    lo: U256 { lo: 3, hi: 0 },
                    hi: U256::ZERO,
                },
                U256::from_u128(2),
            ),
        ];
        for &(x, d) in cases {
            assert_eq!(
                wide_div_rem(x, d),
                wide_div_rem_reference(x, d),
                "x={x:?} d={d:?}"
            );
        }
        assert!(wide_div_rem(U512::ZERO, U256::ZERO).is_none());
    }

    #[test]
    fn pathological_divisor_regime_parity() {
        let mut rng = XorShift(0xA409_3822_299F_31D0);
        for _ in 0..2_000 {
            let x = rng.next_u256();
            let mut d = rng.next_u256();
            d.hi = (1u128 << 127) | (d.hi >> 1);
            assert!(d.hi >= (1u128 << 127));
            assert_eq!(
                x.checked_div_rem(d),
                x.checked_div_rem_reference(d),
                "x={x:?} d={d:?}"
            );
        }
    }
}
