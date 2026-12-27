#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Checked integer and fixed-point math primitives.
//!
//! Hard rules (AGENTS.md #8, docs/04):
//! - Checked integer math only; no `f32`/`f64` in execution decisions.
//! - 256-bit intermediates for u64/u128 cross products.
//! - Fixed-point scale factor SF60 = 2^60, matching Kamino KLend `Fraction` (U68F60).

use arb_errors::MathError;

mod wide;

pub use wide::{sqrt_ratio_q256, U1024, U512};

/// Result alias for checked math operations; every failure is a typed [`MathError`], never wrapping or panic.
pub type MathResult<T> = Result<T, MathError>;

/// 1.0 in SF60 fixed point.
pub const SF60_ONE: u128 = 1u128 << 60;

/// Checked `u64` addition `a + b`; [`MathError::AddOverflow`] when the sum exceeds `u64::MAX`.
pub fn checked_add(a: u64, b: u64) -> MathResult<u64> {
    a.checked_add(b).ok_or(MathError::AddOverflow)
}

/// Checked `u64` subtraction `a - b`; [`MathError::SubUnderflow`] when `b > a`.
pub fn checked_sub(a: u64, b: u64) -> MathResult<u64> {
    a.checked_sub(b).ok_or(MathError::SubUnderflow)
}

/// Checked `u64` multiplication `a * b`; [`MathError::MulOverflow`] when the product exceeds `u64::MAX`.
pub fn checked_mul(a: u64, b: u64) -> MathResult<u64> {
    a.checked_mul(b).ok_or(MathError::MulOverflow)
}

/// 128x128 -> 256-bit product as (hi, lo) limbs of 128 bits.
fn mul_u128_to_256(a: u128, b: u128) -> (u128, u128) {
    let (a_hi, a_lo) = (a >> 64, a & u128::from(u64::MAX));
    let (b_hi, b_lo) = (b >> 64, b & u128::from(u64::MAX));
    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;
    let mid_carry = (ll >> 64) + (lh & u128::from(u64::MAX)) + (hl & u128::from(u64::MAX));
    let lo = (ll & u128::from(u64::MAX)) | (mid_carry << 64);
    let hi = hh + (lh >> 64) + (hl >> 64) + (mid_carry >> 64);
    (hi, lo)
}

fn div_256_by_128(hi: u128, lo: u128, d: u128) -> MathResult<(u128, u128)> {
    debug_assert!(d != 0);
    if hi >= d {
        return Err(MathError::MulOverflow);
    }
    // Bit-by-bit restoring division of the 256-bit value `hi*2^128 + lo` by the
    // 128-bit divisor `d`, with the invariant `rem < d` before every step.
    //
    // The shifted remainder `2*rem + bit` can need 129 bits when `d > 2^127`
    // (then `rem` can exceed `2^127`), so a plain `rem << 1` would silently drop
    // the top bit. We capture that bit as `carry` and subtract `d` whenever the
    // true (129-bit) value is `>= d`, i.e. when `carry == 1` (the value is
    // `>= 2^128 > d`) or the wrapped 128-bit value is `>= d`. `wrapping_sub`
    // then yields the correct remainder because the wrapped value is always
    // `< d` in the `carry == 1` branch.
    let mut rem: u128 = hi;
    let mut result: u128 = 0;
    for i in (0..128).rev() {
        let carry = rem >> 127;
        rem = (rem << 1) | ((lo >> i) & 1);
        if carry == 1 || rem >= d {
            rem = rem.wrapping_sub(d);
            result |= 1 << i;
        }
    }
    Ok((result, rem))
}

/// `a * b / d` with a 256-bit intermediate, rounded down.
pub fn mul_div_floor(a: u128, b: u128, d: u128) -> MathResult<u128> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    let (hi, lo) = mul_u128_to_256(a, b);
    let (q, _) = div_256_by_128(hi, lo, d)?;
    Ok(q)
}

/// `a * b / d` with a 256-bit intermediate, rounded up (ties not possible).
pub fn mul_div_ceil(a: u128, b: u128, d: u128) -> MathResult<u128> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    let (hi, lo) = mul_u128_to_256(a, b);
    let (q, r) = div_256_by_128(hi, lo, d)?;
    if r == 0 {
        Ok(q)
    } else {
        q.checked_add(1).ok_or(MathError::MulOverflow)
    }
}

/// Converts a signed raw amount through a positive rational price while
/// conservatively rounding the result:
/// - positive values (profit) round down;
/// - negative values (loss) round the magnitude up, away from zero.
///
/// The 256-bit intermediate is shared by all execution and reconciliation
/// paths so expected and realized PnL cannot drift at fractional boundaries.
pub fn signed_mul_div_conservative(value: i128, multiplier: u64, divisor: u64) -> MathResult<i128> {
    if divisor == 0 {
        return Err(MathError::DivByZero);
    }

    let magnitude = value.unsigned_abs();
    let scaled = if value < 0 {
        mul_div_ceil(magnitude, u128::from(multiplier), u128::from(divisor))?
    } else {
        mul_div_floor(magnitude, u128::from(multiplier), u128::from(divisor))?
    };

    if value < 0 {
        let min_magnitude = (i128::MAX as u128) + 1;
        if scaled > min_magnitude {
            return Err(MathError::MulOverflow);
        }
        if scaled == min_magnitude {
            Ok(i128::MIN)
        } else {
            let scaled = i128::try_from(scaled).map_err(|_| MathError::MulOverflow)?;
            Ok(-scaled)
        }
    } else {
        i128::try_from(scaled).map_err(|_| MathError::MulOverflow)
    }
}

/// Round `n / 2^shift` to nearest, ties away from zero (matches the `fixed`
/// crate `Fixed::round` / `to_round` semantics used by KLend's
/// `Fraction::round`, not ties-to-even).
fn round_div_pow2_ties_away(n: u128, shift: u32) -> u128 {
    let q = n >> shift;
    let r = n & ((u128::from(1u32) << shift) - 1);
    let half = u128::from(1u32) << (shift - 1);
    if r >= half {
        q + 1
    } else {
        q
    }
}

/// Round `n / 2^60` to nearest, ties away from zero (KLend `Fraction` parity).
pub fn round_sf60(n: u128) -> u128 {
    round_div_pow2_ties_away(n, 60)
}

/// KLend flash-fee pipeline replicated bit-exactly in two fixed stages:
/// 1. `Fraction::mul`: `amount_f * rate` where `amount_f = from_num(amount)`
///    has bits `amount << 60`; the exact product `amount * fee_sf` fits in
///    u128 (both operands < 2^64), so stage 1 involves no rounding.
/// 2. `to_round::<u64>()`: `/ 2^60` rounded to nearest, ties away from zero.
///
/// The ties-away-from-zero semantics are cross-verified against the real
/// `fixed` crate in `tests/fixed_semantics.rs`.
pub fn mul_sf60_round(amount: u128, sf: u128) -> MathResult<u128> {
    let product = amount.checked_mul(sf).ok_or(MathError::MulOverflow)?;
    Ok(round_sf60(product))
}

/// Kamino KLend flash-loan origination fee, replicating
/// `ReserveFees::calculate_fees(FeeCalculation::Exclusive)` with no referrer:
/// - disabled when `flash_loan_fee_sf == u64::MAX` (caller checks; error if passed here),
/// - zero when `fee_sf == 0` or `amount == 0` (no minimum applied in that branch),
/// - otherwise `round(amount * fee_sf / 2^60)` (ties away from zero), floored at 1,
/// - `BorrowTooSmall` when `fee >= amount`.
pub fn kamino_flash_loan_fee(amount: u64, flash_loan_fee_sf: u64) -> MathResult<u64> {
    if flash_loan_fee_sf == u64::MAX {
        return Err(MathError::InvalidFixedOperand);
    }
    if flash_loan_fee_sf == 0 || amount == 0 {
        return Ok(0);
    }
    let raw = mul_sf60_round(u128::from(amount), u128::from(flash_loan_fee_sf))?;
    let fee = raw.max(1);
    if fee >= u128::from(amount) {
        return Err(MathError::BorrowTooSmall);
    }
    u64::try_from(fee).map_err(|_| MathError::NotU64)
}

/// Referral share: floor of `fee * bps / 10_000` (KLend uses `to_floor`).
pub fn referral_share_floor(fee: u64, referral_fee_bps: u16) -> u64 {
    if referral_fee_bps >= 10_000 {
        fee
    } else {
        mul_div_floor(u128::from(fee), u128::from(referral_fee_bps), 10_000)
            .unwrap_or(0)
            .min(u128::from(u64::MAX)) as u64
    }
}

/// 256-bit unsigned integer as two 128-bit limbs (`hi * 2^128 + lo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct U256 {
    /// High 128 bits of the value `hi * 2^128 + lo`.
    pub hi: u128,
    /// Low 128 bits of the value.
    pub lo: u128,
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.hi.cmp(&other.hi).then_with(|| self.lo.cmp(&other.lo))
    }
}

impl U256 {
    /// Returns `true` iff both limbs are zero (the value is 0).
    pub const fn is_zero(&self) -> bool {
        self.hi == 0 && self.lo == 0
    }

    /// Checked 256-bit addition; None on overflow past 2^256 - 1.
    pub fn checked_add(self, other: U256) -> Option<U256> {
        let (lo, carry) = self.lo.overflowing_add(other.lo);
        let hi = self
            .hi
            .checked_add(other.hi)?
            .checked_add(u128::from(carry))?;
        Some(U256 { hi, lo })
    }

    /// Checked 256-bit subtraction; None when `other > self`.
    pub fn checked_sub(self, other: U256) -> Option<U256> {
        let (lo, borrow) = self.lo.overflowing_sub(other.lo);
        let hi = self
            .hi
            .checked_sub(other.hi)?
            .checked_sub(u128::from(borrow))?;
        Some(U256 { hi, lo })
    }

    /// Narrow to `u128` when the high limb is zero.
    pub const fn try_to_u128(self) -> Option<u128> {
        if self.hi == 0 {
            Some(self.lo)
        } else {
            None
        }
    }
}

/// Exact 256-bit product of two 128-bit integers.
pub fn mul_u256(a: u128, b: u128) -> U256 {
    let (hi, lo) = mul_u128_to_256(a, b);
    U256 { hi, lo }
}

/// Checked `(hi * 2^128 + lo) * m`; errors on 256-bit overflow.
pub fn u256_mul_u128(n: U256, m: u128) -> MathResult<U256> {
    let (p_hi, p_lo) = mul_u128_to_256(n.lo, m);
    let hi =
        n.hi.checked_mul(m)
            .ok_or(MathError::MulOverflow)?
            .checked_add(p_hi)
            .ok_or(MathError::MulOverflow)?;
    Ok(U256 { hi, lo: p_lo })
}

/// Floor quotient `(hi * 2^128 + lo) / d` and remainder as a full 256-bit
/// quotient with a 128-bit remainder.
pub fn u256_div_rem_u128(n: U256, d: u128) -> MathResult<(U256, u128)> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    let q_hi = n.hi / d;
    let rem = n.hi % d;
    let (q_lo, r) = div_256_by_128(rem, n.lo, d)?;
    Ok((U256 { hi: q_hi, lo: q_lo }, r))
}

/// Floor quotient of `(hi * 2^128 + lo) / d` kept as a 256-bit value.
pub fn u256_div_to_u256(n: U256, d: u128) -> MathResult<U256> {
    u256_div_rem_u128(n, d).map(|(q, _)| q)
}

/// Floor quotient of `(hi * 2^128 + lo) / d` when it fits in `u128`.
pub fn u256_div_u128(n: U256, d: u128) -> MathResult<u128> {
    if d == 0 {
        return Err(MathError::DivByZero);
    }
    let (q, _) = div_256_by_128(n.hi, n.lo, d)?;
    Ok(q)
}

/// Floor integer square root of a 128-bit integer (binary search on the
/// 64-bit result domain; exact, no convergence heuristics).
pub fn isqrt_u128(n: u128) -> u128 {
    let mut lo: u128 = 0;
    let mut hi: u128 = 1u128 << 64; // hi^2 = 2^128 > n for every u128 n
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if mid.checked_mul(mid).map(|sq| sq <= n).unwrap_or(false) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Floor integer square root of a 256-bit integer. The result always fits
/// in `u128` (`floor(sqrt(2^256 - 1)) = 2^128 - 1`).
pub fn isqrt_u256(n: U256) -> u128 {
    if n.hi == 0 {
        return isqrt_u128(n.lo);
    }
    let mut lo: u128 = 1;
    let mut hi: u128 = u128::MAX;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let sq = mul_u256(mid, mid);
        if sq.hi < n.hi || (sq.hi == n.hi && sq.lo <= n.lo) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Floor of `n * num / den` on u64 with 128-bit intermediate.
pub fn ratio_floor_u64(n: u64, num: u64, den: u64) -> MathResult<u64> {
    if den == 0 {
        return Err(MathError::DivByZero);
    }
    let v = mul_div_floor(u128::from(n), u128::from(num), u128::from(den))?;
    u64::try_from(v).map_err(|_| MathError::NotU64)
}

/// Saturating conservative conversion helper: `value * price_num / price_den`
/// rounded down. `price_num/price_den` is the conservative (worst-case) price.
pub fn convert_conservative(value: u64, price_num: u64, price_den: u64) -> MathResult<u64> {
    ratio_floor_u64(value, price_num, price_den)
}

/// Convert an exact raw-unit output/input ratio into Q64.64.
pub fn price_x64_from_ratio(numerator: u128, denominator: u128) -> Option<u128> {
    if denominator == 0 {
        return None;
    }
    mul_div_floor(numerator, 1u128 << 64, denominator).ok()
}

/// Exact execution price in Q64.64, using the amount actually received by the trader.
pub fn execution_price_x64(amount_out: u64, amount_in: u64) -> Option<u128> {
    price_x64_from_ratio(u128::from(amount_out), u128::from(amount_in))
}

/// Signed deviation of execution price from the pre-trade marginal spot price.
/// Positive = worse execution for the taker; negative = price improvement.
pub fn price_impact_bps_from_prices(
    execution_price_x64: u128,
    spot_price_x64: u128,
) -> Option<i32> {
    if spot_price_x64 == 0 {
        return None;
    }
    let difference = execution_price_x64.abs_diff(spot_price_x64);
    let magnitude = mul_div_floor(difference, 10_000, spot_price_x64).ok()?;
    let magnitude = i32::try_from(magnitude).ok()?;
    Some(if execution_price_x64 <= spot_price_x64 {
        magnitude
    } else {
        magnitude.checked_neg()?
    })
}

#[cfg(test)]
mod price_impact_fixed_point_tests {
    use super::{execution_price_x64, price_impact_bps_from_prices, price_x64_from_ratio};

    const Q64: u128 = 1u128 << 64;

    #[test]
    fn raw_ratio_and_execution_price_use_exact_q64_math() {
        assert_eq!(price_x64_from_ratio(3, 2), Some(3 * Q64 / 2));
        assert_eq!(execution_price_x64(900, 100), Some(9 * Q64));
        assert_eq!(price_x64_from_ratio(1, 0), None);
        assert_eq!(execution_price_x64(1, 0), None);
    }

    #[test]
    fn price_impact_is_signed_and_compares_execution_to_spot() {
        assert_eq!(price_impact_bps_from_prices(9 * Q64, 10 * Q64), Some(1_000));
        assert_eq!(
            price_impact_bps_from_prices(11 * Q64, 10 * Q64),
            Some(-1_000)
        );
        assert_eq!(price_impact_bps_from_prices(10 * Q64, 10 * Q64), Some(0));
        assert_eq!(price_impact_bps_from_prices(10, 0), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mul_div_matches_naive_for_small_values() {
        for a in [0u128, 1, 7, 1000, u64::MAX as u128] {
            for b in [1u128, 3, 999, u64::MAX as u128] {
                for d in [1u128, 2, 7, 1_000_003] {
                    let got = mul_div_floor(a, b, d).unwrap();
                    let naive = (a * b) / d;
                    assert_eq!(got, naive, "a={a} b={b} d={d}");
                }
            }
        }
    }

    #[test]
    fn mul_div_ceil_rounds_up() {
        assert_eq!(mul_div_ceil(7, 5, 7).unwrap(), 5);
        assert_eq!(mul_div_ceil(1, 1, 3).unwrap(), 1);
        assert_eq!(mul_div_floor(1, 1, 3).unwrap(), 0);
    }

    #[test]
    fn big_intermediate_does_not_overflow() {
        let a = u64::MAX as u128;
        let got = mul_div_floor(a, a, u64::MAX as u128).unwrap();
        assert_eq!(got, u64::MAX as u128);
    }

    #[test]
    fn div_by_zero_is_typed() {
        assert_eq!(mul_div_floor(1, 1, 0), Err(MathError::DivByZero));
        assert_eq!(mul_div_ceil(1, 1, 0), Err(MathError::DivByZero));
    }

    #[test]
    fn signed_conversion_rounds_profit_down_and_loss_away_from_zero() {
        assert_eq!(signed_mul_div_conservative(1, 2, 3).unwrap(), 0);
        assert_eq!(signed_mul_div_conservative(-1, 2, 3).unwrap(), -1);
        assert_eq!(signed_mul_div_conservative(5, 2, 3).unwrap(), 3);
        assert_eq!(signed_mul_div_conservative(-5, 2, 3).unwrap(), -4);
        assert_eq!(signed_mul_div_conservative(6, 2, 3).unwrap(), 4);
        assert_eq!(signed_mul_div_conservative(-6, 2, 3).unwrap(), -4);
    }

    #[test]
    fn signed_conversion_handles_i128_min_and_rejects_overflow() {
        assert_eq!(
            signed_mul_div_conservative(i128::MIN, 1, 1).unwrap(),
            i128::MIN
        );
        assert_eq!(
            signed_mul_div_conservative(i128::MAX, 2, 1),
            Err(MathError::MulOverflow)
        );
        assert_eq!(
            signed_mul_div_conservative(-1, 1, 0),
            Err(MathError::DivByZero)
        );
    }

    #[test]
    fn isqrt_u128_exact_at_boundaries() {
        assert_eq!(isqrt_u128(0), 0);
        assert_eq!(isqrt_u128(15), 3);
        assert_eq!(isqrt_u128(16), 4);
        assert_eq!(isqrt_u128(17), 4);
        let big = u128::from(u64::MAX);
        assert_eq!(isqrt_u128(big * big), big);
        assert_eq!(isqrt_u128(big * big - 1), big - 1);
        assert_eq!(isqrt_u128(u128::MAX), u64::MAX as u128);
        for x in [1u128, 2, 10, 1 << 32, (1 << 63) + 7, u64::MAX as u128] {
            assert_eq!(isqrt_u128(x * x), x, "x={x}");
            if let Some(sq_plus) = (x * x).checked_add(2 * x) {
                assert_eq!(isqrt_u128(sq_plus), x, "x={x}");
            }
            if let Some(next_sq) = (x + 1).checked_mul(x + 1) {
                assert_eq!(isqrt_u128(next_sq), x + 1, "x={x}");
                assert_eq!(isqrt_u128(next_sq - 1), x, "x={x}");
            }
        }
    }

    #[test]
    fn isqrt_u256_exact_at_boundaries() {
        assert_eq!(isqrt_u256(U256::default()), 0);
        assert_eq!(isqrt_u256(U256 { hi: 0, lo: 100 }), 10);
        let r = u128::MAX;
        assert_eq!(isqrt_u256(mul_u256(r, r)), r);
        let max_n = U256 {
            hi: u128::MAX,
            lo: u128::MAX,
        };
        assert_eq!(isqrt_u256(max_n), r);
        // Squares of assorted values and their upper neighbors.
        for x in [1u128, 2, 1 << 40, r / 3, r - 1, r] {
            let sq = mul_u256(x, x);
            assert_eq!(isqrt_u256(sq), x, "x={x}");
            let next_sq = mul_u256(x.checked_add(1).unwrap_or(x), x.checked_add(1).unwrap_or(x));
            if next_sq.lo != 0 || next_sq.hi != 0 {
                let minus_one = if sq.lo == 0 {
                    U256 {
                        hi: sq.hi - 1,
                        lo: u128::MAX,
                    }
                } else {
                    U256 {
                        hi: sq.hi,
                        lo: sq.lo - 1,
                    }
                };
                assert_eq!(isqrt_u256(minus_one), x - 1, "x={x}");
            }
        }
    }

    #[test]
    fn u256_mul_div_round_trips() {
        let n = mul_u256(12345, 6789);
        assert_eq!(u256_div_u128(n, 6789).unwrap(), 12345);
        assert_eq!(u256_div_u128(n, 12345).unwrap(), 6789);
        let scaled = u256_mul_u128(n, 1 << 64).unwrap();
        assert_eq!(u256_div_u128(scaled, 1 << 64).unwrap(), 12345 * 6789);
        assert_eq!(u256_div_u128(n, 0), Err(MathError::DivByZero));
        // (2^128 - 1) * 2 overflows 256-bit? No: it is 2^129 - 2, fits.
        let big = u256_mul_u128(
            U256 {
                hi: 0,
                lo: u128::MAX,
            },
            2,
        )
        .unwrap();
        assert_eq!(big.hi, 1);
        assert_eq!(big.lo, u128::MAX - 1);
        // hi limb * m >= 2^128 overflows.
        assert_eq!(
            u256_mul_u128(U256 { hi: 1 << 64, lo: 0 }, 1 << 64),
            Err(MathError::MulOverflow)
        );
    }

    #[test]
    fn ties_away_rounding() {
        // 0.5 -> 1 (ties away from zero, matches `fixed`::round)
        assert_eq!(round_sf60(SF60_ONE / 2), 1);
        // 1.5 -> 2
        assert_eq!(round_sf60(SF60_ONE + SF60_ONE / 2), 2);
        // 2.5 -> 3 (ties away from zero; ties-to-even would give 2)
        assert_eq!(round_sf60(2 * SF60_ONE + SF60_ONE / 2), 3);
        // 2.5-eps -> 2
        assert_eq!(round_sf60(2 * SF60_ONE + SF60_ONE / 2 - 1), 2);
        // 2.5+eps -> 3
        assert_eq!(round_sf60(2 * SF60_ONE + SF60_ONE / 2 + 1), 3);
    }

    #[test]
    fn u256_div_rem_large_divisor_does_not_overflow() {
        // Regression: doubling the remainder must not drop the top bit when the
        // divisor exceeds 2^127. With d = 2^127 + 1 the running remainder passes
        // 2^127, which a plain `rem << 1` would overflow.
        let d = (1u128 << 127) + 1;
        let n = U256 { hi: 1 << 70, lo: 0 };
        let (q, r) = u256_div_rem_u128(n, d).expect("divides");
        // Invariant: n = q*d + r and r < d, checked in 256-bit.
        let qd = u256_mul_u128(q, d).expect("product fits");
        let back = qd.checked_add(U256 { hi: 0, lo: r }).expect("sum fits");
        assert_eq!(back, n, "quotient/remainder reconstruct the numerator");
        assert!(r < d, "remainder below divisor");

        // A second case where the dividend's low limb forces the carry path.
        let n2 = U256 {
            hi: 3,
            lo: u128::MAX,
        };
        let (q2, r2) = u256_div_rem_u128(n2, d).expect("divides");
        let back2 = u256_mul_u128(q2, d)
            .expect("fits")
            .checked_add(U256 { hi: 0, lo: r2 })
            .expect("fits");
        assert_eq!(back2, n2);
        assert!(r2 < d);
    }

    #[test]
    fn u256_div_rem_invariants_near_u128_max() {
        // Divisor near 2^128 - 1, numerator near U256::MAX.
        let d = u128::MAX - 1;
        let n = U256 {
            hi: u128::MAX,
            lo: u128::MAX,
        };
        let (q, r) = u256_div_rem_u128(n, d).expect("divides");
        let back = u256_mul_u128(q, d)
            .expect("fits")
            .checked_add(U256 { hi: 0, lo: r })
            .expect("fits");
        assert_eq!(back, n);
        assert!(r < d);
        // Divisor = 1 and 2 exactness.
        assert_eq!(
            u256_div_rem_u128(U256 { hi: 5, lo: 7 }, 1).unwrap(),
            (U256 { hi: 5, lo: 7 }, 0)
        );
        assert_eq!(
            u256_div_rem_u128(U256 { hi: 0, lo: 9 }, 2).unwrap(),
            (U256 { hi: 0, lo: 4 }, 1)
        );
    }

    #[test]
    fn kamino_fee_matches_reference_examples() {
        // Fixture rate only: 0.001% (1e-5) is a USDC / SOL-BTC market example,
        // not a global Kamino fee. Live fee is reserve flash_loan_fee_sf.
        let sf = ((1e-5f64 * (1u128 << 60) as f64) as u128) as u64;
        // 10_000 USDC -> exactly 0.1? reference: fee = round(10000 * 1e-5) = 0.1 -> 0 -> min 1
        assert_eq!(kamino_flash_loan_fee(10_000, sf).unwrap(), 1);
        // big amount: 100_000_000_000 (100M, 6dp) -> 1_000_000 units
        assert_eq!(
            kamino_flash_loan_fee(100_000_000_000, sf).unwrap(),
            1_000_000
        );
        // zero rate -> zero fee, no minimum
        assert_eq!(kamino_flash_loan_fee(1_000, 0).unwrap(), 0);
        // amount 1 with any nonzero rate -> fee >= 1 => BorrowTooSmall
        assert_eq!(
            kamino_flash_loan_fee(1, u128::from(sf) as u64),
            Err(MathError::BorrowTooSmall)
        );
        // disabled sentinel
        assert_eq!(
            kamino_flash_loan_fee(1_000, u64::MAX),
            Err(MathError::InvalidFixedOperand)
        );
    }

    #[test]
    fn referral_share_floors() {
        assert_eq!(referral_share_floor(99, 5_000), 49);
        assert_eq!(referral_share_floor(100, 10_000), 100);
        assert_eq!(referral_share_floor(100, 0), 0);
    }
    use proptest::prelude::*;

    proptest::proptest! {
        #[test]
        fn isqrt_u128_is_floor_sqrt(x in 0u128..(1u128 << 96)) {
            let r = isqrt_u128(x);
            prop_assert!(r.checked_mul(r).map(|sq| sq <= x).unwrap_or(false));
            let next = r + 1;
            prop_assert!(next.checked_mul(next).map(|sq| sq > x).unwrap_or(true));
        }

        #[test]
        fn isqrt_u256_is_floor_sqrt(hi in 0u128..(1u128 << 96), lo in 0u128..(1u128 << 96)) {
            let n = U256 { hi, lo };
            let r = isqrt_u256(n);
            let sq = mul_u256(r, r);
            prop_assert!(sq.hi < n.hi || (sq.hi == n.hi && sq.lo <= n.lo));
            if let Some(next) = r.checked_add(1) {
                let nsq = mul_u256(next, next);
                prop_assert!(nsq.hi > n.hi || (nsq.hi == n.hi && nsq.lo > n.lo));
            }
        }
    }

    proptest::proptest! {
        #[test]
        fn floor_times_den_lte_product(a in 0u128..(1u128<<63), b in 0u128..(1u128<<63), d in 1u128..(1u128<<63)) {
            let q = mul_div_floor(a, b, d).unwrap();
            prop_assert!(q.checked_mul(d).map(|qd| qd <= a * b).unwrap_or(false));
        }

        #[test]
        fn ceil_gte_floor(a in 0u128..(1u128<<63), b in 0u128..(1u128<<63), d in 1u128..(1u128<<63)) {
            let f = mul_div_floor(a, b, d).unwrap();
            let c = mul_div_ceil(a, b, d).unwrap();
            prop_assert!(c >= f);
        }
    }
}

#[cfg(test)]
mod route_spot_composition_tests {
    use super::{execution_price_x64, mul_div_floor, price_impact_bps_from_prices};

    const Q64: u128 = 1u128 << 64;

    #[test]
    fn route_spot_rates_compose_multiplicatively_not_additively() {
        let first_hop_spot = 2 * Q64;
        let second_hop_spot = Q64 / 2;
        let route_spot =
            mul_div_floor(first_hop_spot, second_hop_spot, Q64).expect("composed Q64 rate");
        assert_eq!(route_spot, Q64);

        let first_hop_execution = execution_price_x64(198, 100).expect("first hop execution");
        let second_hop_execution = execution_price_x64(49, 100).expect("second hop execution");
        let route_execution = mul_div_floor(first_hop_execution, second_hop_execution, Q64)
            .expect("composed execution");
        assert_eq!(
            price_impact_bps_from_prices(route_execution, route_spot),
            Some(298)
        );
    }
}
