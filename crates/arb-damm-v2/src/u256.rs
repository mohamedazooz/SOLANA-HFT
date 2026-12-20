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

    pub fn checked_mul_u64(self, other: u64) -> Option<U256> {
        let rhs = u128::from(other);
        if self.hi != 0 && rhs != 0 {
            let product = mul_u128(self.hi, rhs);
            if product.hi != 0 {
                return None;
            }
        }
        let lo_prod = mul_u128(self.lo, rhs);
        let hi = self.hi.checked_mul(rhs)?.checked_add(lo_prod.hi)?;
        Some(U256 { lo: lo_prod.lo, hi })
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
        self.div_rem_reference(divisor)
    }

    /// Original bit-by-bit loop, kept for the pathological `divisor > 2^255`
    /// regime whose wrapping behavior is part of the observed API.
    fn div_rem_reference(self, divisor: U256) -> Option<(U256, U256)> {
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

/// Floor integer square root of a 256-bit integer via Newton iteration on the
/// 128-bit result domain: `x <- (x + n / x) / 2` from a power-of-two seed
/// above the root descends monotonically to the exact floor root in a handful
/// of steps (vs 128 narrowing steps for binary search). The result always
/// fits `u128` because `n < 2^256`.
pub fn isqrt_u256(n: U256) -> u128 {
    if n.is_zero() {
        return 0;
    }
    let mut x: u128 = isqrt_seed(n);
    loop {
        // The seed is a power of two above the root, so the divisor is never
        // zero for non-zero n; if it ever were, fall back to the reference.
        let Some(div_rem) = n.div_rem(U256::from_u128(x)) else {
            return isqrt_reference(n);
        };
        let Some(q) = div_rem.0.to_u128_checked() else {
            return isqrt_reference(n);
        };
        // floor((x + q) / 2) without any intermediate overflow.
        let y = x / 2 + q / 2 + (x & 1 & q);
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// Original 128-bit binary search, kept as the unreachable-invariant fallback.
fn isqrt_reference(n: U256) -> u128 {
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

/// Smallest power of two at or above `sqrt(n)`; for `n` below `2^256` this
/// never exceeds the u128 domain, with the top of the domain as the clip.
fn isqrt_seed(n: U256) -> u128 {
    let bits = if n.hi != 0 {
        128 + (128 - n.hi.leading_zeros() as usize)
    } else if n.lo != 0 {
        128 - n.lo.leading_zeros() as usize
    } else {
        0
    };
    let half = bits.div_ceil(2) as u32;
    if half >= 128 {
        u128::MAX
    } else {
        1u128 << half
    }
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

    #[test]
    fn div_rem_matches_reference_bit_loop() {
        let mut rng = XorShift(0x243F_6A88_85A3_08D3);
        for _ in 0..20_000 {
            let x = rng.next_u256();
            let d = rng.next_u256();
            if d.is_zero() || d.hi >= (1u128 << 127) {
                continue;
            }
            let fast = x.div_rem(d);
            let reference = x.div_rem_reference(d);
            assert_eq!(fast, reference, "x={x:?} d={d:?}");
            if let Some((q, r)) = fast {
                assert!(r < d);
                assert!(q <= x, "quotient out of range: x={x:?} d={d:?} q={q:?}");
            }
        }
    }

    #[test]
    fn div_rem_edge_cases_match_reference() {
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
            (
                U256 { lo: 0, hi: 1 },
                U256 {
                    lo: 0,
                    hi: 1 << 127,
                },
            ),
        ];
        for &(x, d) in cases {
            assert_eq!(x.div_rem(d), x.div_rem_reference(d), "x={x:?} d={d:?}");
        }
        assert!(U256::from_u128(1).div_rem(U256::ZERO).is_none());
    }

    #[test]
    fn div_rem_pathological_regime_stays_on_reference() {
        let mut rng = XorShift(0xA409_3822_299F_31D0);
        for _ in 0..2_000 {
            let x = rng.next_u256();
            let mut d = rng.next_u256();
            d.hi = (1u128 << 127) | (d.hi >> 1);
            assert!(d.hi >= (1u128 << 127));
            assert_eq!(x.div_rem(d), x.div_rem_reference(d), "x={x:?} d={d:?}");
        }
    }

    #[test]
    fn isqrt_matches_reference_binary_search() {
        let mut rng = XorShift(0x1319_8A2E_0370_7344);
        for _ in 0..5_000 {
            let n = rng.next_u256();
            assert_eq!(isqrt_u256(n), isqrt_reference(n), "n={n:?}");
        }
    }

    #[test]
    fn isqrt_perfect_square_boundaries() {
        let small_ks = [0u128, 1, 2, 3, 10, 1 << 32, u128::from(u64::MAX)];
        for &k in &small_ks {
            let sq = mul_u128(k, k);
            assert_eq!(isqrt_u256(sq), k, "k^2 k={k}");
            if k > 0 {
                let below = sq.checked_sub(U256::from_u128(1)).unwrap();
                assert_eq!(isqrt_u256(below), k - 1, "k^2-1 k={k}");
                let above = sq.checked_add(U256::from_u128(1)).unwrap();
                assert_eq!(isqrt_u256(above), k, "k^2+1 k={k}");
            }
        }
        for &k in &[u128::MAX, u128::MAX - 1, (1u128 << 127) + 12345] {
            let sq = mul_u128(k, k);
            assert_eq!(isqrt_u256(sq), k, "k^2 k={k}");
            let above = sq.checked_add(U256::from_u128(1)).unwrap();
            assert_eq!(isqrt_u256(above), k, "k^2+1 k={k}");
        }
    }

    #[test]
    fn isqrt_zero_one_and_domain_top() {
        assert_eq!(isqrt_u256(U256::ZERO), 0);
        assert_eq!(isqrt_u256(U256::from_u128(1)), 1);
        assert_eq!(isqrt_u256(U256::from_u128(2)), 1);
        assert_eq!(isqrt_u256(U256::from_u128(3)), 1);
        assert_eq!(isqrt_u256(U256::from_u128(4)), 2);
        let max = U256 {
            lo: u128::MAX,
            hi: u128::MAX,
        };
        assert_eq!(isqrt_u256(max), isqrt_reference(max));
    }
}
