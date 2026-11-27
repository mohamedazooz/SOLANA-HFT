//! Checked integer and fixed-point math primitives.
//!
//! Hard rules (AGENTS.md #8, docs/04):
//! - Checked integer math only; no `f32`/`f64` in execution decisions.
//! - 256-bit intermediates for u64/u128 cross products.
//! - Fixed-point scale factor SF60 = 2^60, matching Kamino KLend `Fraction` (U68F60).

use arb_errors::{ArbError, MathError};

pub type MathResult<T> = Result<T, MathError>;

/// 1.0 in SF60 fixed point.
pub const SF60_ONE: u128 = 1u128 << 60;

pub fn checked_add(a: u64, b: u64) -> MathResult<u64> {
    a.checked_add(b).ok_or(MathError::AddOverflow)
}

pub fn checked_sub(a: u64, b: u64) -> MathResult<u64> {
    a.checked_sub(b).ok_or(MathError::SubUnderflow)
}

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
    let mut rem: u128 = hi;
    let mut quotient: u128 = 0;
    let mut result: u128 = 0;
    for i in (0..128).rev() {
        rem = (rem << 1) | ((lo >> i) & 1);
        if rem >= d {
            rem -= d;
            result |= 1 << i;
        }
        let _ = quotient;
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

/// Round `n / 2^shift` to nearest, ties to even (matches the `fixed` crate
/// semantics used by KLend's `Fraction::round`).
fn round_div_pow2_ties_even(n: u128, shift: u32) -> u128 {
    let q = n >> shift;
    let r = n & ((u128::from(1u32) << shift) - 1);
    let half = u128::from(1u32) << (shift - 1);
    if r > half || (r == half && (q & 1) == 1) {
        q + 1
    } else {
        q
    }
}

/// Round `n / 2^60` to nearest, ties to even.
pub fn round_sf60(n: u128) -> u128 {
    round_div_pow2_ties_even(n, 60)
}

/// KLend flash-fee pipeline replicated bit-exactly in two fixed stages:
/// 1. `Fraction::mul`: `amount_f * rate` where `amount_f = from_num(amount)`
///    has bits `amount << 60`; the exact product `amount * fee_sf` fits in
///    u128 (both operands < 2^64), so stage 1 involves no rounding.
/// 2. `to_round::<u64>()`: `/ 2^60` rounded to nearest, ties to even.
///
/// The ties-to-even semantics are cross-verified against the real `fixed`
/// crate in `tests/fixed_semantics.rs`.
pub fn mul_sf60_round(amount: u128, sf: u128) -> MathResult<u128> {
    let product = amount.checked_mul(sf).ok_or(MathError::MulOverflow)?;
    Ok(round_sf60(product))
}

/// Kamino KLend flash-loan origination fee, replicating
/// `ReserveFees::calculate_fees(FeeCalculation::Exclusive)` with no referrer:
/// - disabled when `flash_loan_fee_sf == u64::MAX` (caller checks; error if passed here),
/// - zero when `fee_sf == 0` or `amount == 0` (no minimum applied in that branch),
/// - otherwise `round(amount * fee_sf / 2^60)` (ties to even), floored at 1,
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
    fn ties_even_rounding() {
        // 0.5 -> 0 (ties to even)
        assert_eq!(round_sf60(SF60_ONE / 2), 0);
        // 1.5 -> 2 (ties to even)
        assert_eq!(round_sf60(SF60_ONE + SF60_ONE / 2), 2);
        // 2.5 -> 2 (ties to even)
        assert_eq!(round_sf60(2 * SF60_ONE + SF60_ONE / 2), 2);
        // 2.5+eps -> 3
        assert_eq!(round_sf60(2 * SF60_ONE + SF60_ONE / 2 + 1), 3);
    }

    #[test]
    fn kamino_fee_matches_reference_examples() {
        // fee_sf for 0.001% (1e-5): bits = 1e-5 * 2^60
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
    use proptest::proptest;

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
