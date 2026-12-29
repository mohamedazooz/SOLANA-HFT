//! DAMM v2 swap curve math — exact port of the cp-amm liquidity handlers.
//!
//! Sources (MeteoraAg/damm-v2 `programs/cp-amm/src`):
//! - `liquidity_handler/concentrated_liquidity.rs`: one constant-liquidity
//!   range `[sqrt_min_price, sqrt_max_price]` (DAMM v2's "minimal
//!   concentrated liquidity" — no tick arrays):
//!   - A→B input: `√P' = ceil(√P·L / (L + Δa·√P))`, output
//!     `Δb = floor(L·(√P − √P') / 2^128)`, violation when `√P' < sqrt_min`.
//!   - B→A input: `√P' = √P + floor(Δb·2^128 / L)`, output
//!     `Δa = floor(L·(√P' − √P) / (√P·√P'))`, violation when `√P' > sqrt_max`.
//! - `liquidity_handler/compounding_liquidity.rs`: plain constant product on
//!   the pool's tracked token amounts, floor rounding:
//!   `out = floor(out_reserve · in / (in_reserve + in))`.
//! - Both handlers error on price-range violation / overflow exactly like the
//!   program (`PriceRangeViolation`, checked casts).

use arb_errors::{ArbError, ArbResult, MathError};

use crate::u256::{mul_u128, U256};

/// Result of one concentrated-range swap leg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcentratedSwapOutput {
    /// Net output amount after the concentrated-range swap, before fees
    /// already excluded from the input by the caller.
    pub amount_out: u64,
    /// Square-root price after the swap, still inside the pool's price range.
    pub next_sqrt_price: u128,
}

fn math_err(e: MathError) -> ArbError {
    ArbError::Math(e)
}

fn range_violation(a_to_b: bool, next: u128) -> ArbError {
    ArbError::Risk(arb_errors::RiskRejection::PoolState(format!(
        "damm v2 price range violation ({}): next sqrt price {next} leaves the configured band",
        if a_to_b { "A to B" } else { "B to A" }
    )))
}

/// One concentrated-range exact-input swap (fees already excluded from
/// `amount_in_net` by the caller, matching `get_swap_result_from_exact_input`).
pub fn swap_concentrated(
    sqrt_price: u128,
    liquidity: u128,
    sqrt_min_price: u128,
    sqrt_max_price: u128,
    amount_in_net: u64,
    a_to_b: bool,
) -> ArbResult<ConcentratedSwapOutput> {
    if sqrt_price == 0 || liquidity == 0 {
        return Err(ArbError::Risk(arb_errors::RiskRejection::PoolState(
            "damm v2 pool has zero price or zero liquidity".into(),
        )));
    }
    if amount_in_net == 0 {
        return Err(ArbError::Protocol("damm v2 net input is zero".into()));
    }

    let (next_sqrt_price, amount_out) = if a_to_b {
        // √P' = ceil(√P·L / (L + Δa·√P)); L + Δa·√P < 2^128 + 2^192 < 2^256.
        let numerator = mul_u128(sqrt_price, liquidity);
        let denominator = mul_u128(u128::from(amount_in_net), sqrt_price)
            .checked_add(U256::from_u128(liquidity))
            .ok_or(MathError::AddOverflow)
            .map_err(math_err)?;
        let next = numerator
            .div_ceil(denominator)
            .ok_or(MathError::DivByZero)
            .map_err(math_err)?
            .0;
        let next = next
            .to_u128_checked()
            .ok_or_else(|| protocol_overflow("next sqrt price"))?;
        if next < sqrt_min_price {
            return Err(range_violation(a_to_b, next));
        }
        // Δb = floor(L·(√P − √P') / 2^128) = the high half of the product.
        let delta = sqrt_price
            .checked_sub(next)
            .ok_or(MathError::SubUnderflow)
            .map_err(math_err)?;
        let out = mul_u128(liquidity, delta).high_half();
        let out = u64::try_from(out).map_err(|_| protocol_overflow("concentrated B output"))?;
        (next, out)
    } else {
        // √P' = √P + floor(Δb·2^128 / L).
        let quotient = U256::shifted_up(amount_in_net)
            .div_rem(U256::from_u128(liquidity))
            .ok_or(MathError::DivByZero)
            .map_err(math_err)?
            .0;
        let quotient = quotient
            .to_u128_checked()
            .ok_or_else(|| protocol_overflow("B-input sqrt price step"))?;
        let next = sqrt_price
            .checked_add(quotient)
            .ok_or(MathError::AddOverflow)
            .map_err(math_err)?;
        if next > sqrt_max_price {
            return Err(range_violation(a_to_b, next));
        }
        // Δa = floor(L·(√P' − √P) / (√P·√P')).
        let delta = next
            .checked_sub(sqrt_price)
            .ok_or(MathError::SubUnderflow)
            .map_err(math_err)?;
        let numerator = mul_u128(liquidity, delta);
        let denominator = mul_u128(sqrt_price, next);
        let out = numerator
            .div_rem(denominator)
            .ok_or(MathError::DivByZero)
            .map_err(math_err)?
            .0;
        let out = out
            .to_u64_checked()
            .ok_or_else(|| protocol_overflow("concentrated A output"))?;
        (next, out)
    };

    Ok(ConcentratedSwapOutput {
        amount_out,
        next_sqrt_price,
    })
}

/// One compounding (plain constant-product) exact-input swap on the pool's
/// tracked reserves, floor rounding exactly like
/// `CompoundingLiquidity::calculate_{a_to_b,b_to_a}_from_amount_in`.
pub fn swap_compounding(
    token_a_amount: u64,
    token_b_amount: u64,
    amount_in_net: u64,
    a_to_b: bool,
) -> ArbResult<u64> {
    if amount_in_net == 0 {
        return Err(ArbError::Protocol("damm v2 net input is zero".into()));
    }
    let (out_reserve, in_reserve) = if a_to_b {
        (token_b_amount, token_a_amount)
    } else {
        (token_a_amount, token_b_amount)
    };
    let denominator = in_reserve
        .checked_add(amount_in_net)
        .ok_or(MathError::AddOverflow)
        .map_err(math_err)?;
    let out = arb_math::mul_div_floor(
        u128::from(out_reserve),
        u128::from(amount_in_net),
        u128::from(denominator),
    )?;
    u64::try_from(out).map_err(|_| protocol_overflow("compounding output"))
}

/// Conservative maximum input absorbable by the concentrated range
/// without leaving it, capped at `u64::MAX`.
///
/// The two directions have different input-token units:
/// - A→B: `Δa = L·(√P−√Pmin)/(√P·√Pmin)`.
/// - B→A: `Δb = L·(√Pmax−√P)/2^128`.
///
/// Using the A→B denominator for B→A underestimates (or overestimates at
/// other prices) the available input depth and mis-sizes the loan.
pub fn max_absorbable_input_concentrated(
    sqrt_price: u128,
    liquidity: u128,
    sqrt_min_price: u128,
    sqrt_max_price: u128,
    a_to_b: bool,
) -> Option<u64> {
    if liquidity == 0 || sqrt_price == 0 {
        return None;
    }
    let (lower, upper) = if a_to_b {
        (sqrt_min_price, sqrt_price)
    } else {
        (sqrt_price, sqrt_max_price)
    };
    if lower >= upper {
        return None;
    }

    let delta = upper.checked_sub(lower)?;
    let numerator = mul_u128(liquidity, delta);
    let denominator = if a_to_b {
        if lower == 0 {
            return None;
        }
        mul_u128(lower, upper)
    } else {
        U256::shifted_up(1)
    };
    // Floor is deliberate: a depth hint must never exceed the input that the
    // exact quote math can absorb before crossing the configured range.
    let (q, _) = numerator.div_rem(denominator)?;
    match q.to_u64_checked() {
        Some(v) => Some(v),
        None => Some(u64::MAX),
    }
}

fn protocol_overflow(what: &str) -> ArbError {
    ArbError::Protocol(format!(
        "damm v2 {what} overflows the program's checked cast"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q64: u128 = 1u128 << 64;

    /// L such that at price 1.0 both sides hold 10^12 raw units:
    /// a = L/√P = 10^12 and b = L·√P/2^128 = 10^12.
    const L_AT_PRICE_ONE: u128 = 1_000_000_000_000u128 * Q64;

    #[test]
    fn concentrated_atob_matches_constant_product_within_rounding() {
        let out =
            swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, 1_000_000, true).expect("ok");
        // The ceil on √P' makes the effective consumed input up to one unit
        // larger, so the output is the constant-product value or one less.
        let expected = 1_000_000_000_000u128 * 1_000_000 / (1_000_000_000_000 + 1_000_000);
        assert!(
            (i128::from(out.amount_out) - i128::try_from(expected).expect("fits")).abs() <= 1,
            "out {} vs cp {expected}",
            out.amount_out
        );
        assert!(out.next_sqrt_price < Q64);
        assert!(out.next_sqrt_price > Q64 / 2);
        // Price moved down exactly as the consumed input dictates: re-deriving
        // the input from the price delta reproduces amount_in up to rounding.
        let delta = Q64 - out.next_sqrt_price;
        let in_back = mul_u128(L_AT_PRICE_ONE, delta)
            .div_ceil(mul_u128(Q64, out.next_sqrt_price))
            .expect("ok")
            .0;
        let in_back = in_back.to_u128_checked().expect("fits u128");
        assert!(in_back >= u128::from(1_000_000u64));
        assert!(in_back <= u128::from(1_000_000u64) + 2);
    }

    #[test]
    fn concentrated_btoa_matches_constant_product_within_rounding() {
        let out =
            swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, 1_000_000, false).expect("ok");
        // The floor on √P' makes the effective consumed input up to one unit
        // smaller, so the output is the constant-product value or one more.
        let expected = 1_000_000_000_000u128 * 1_000_000 / (1_000_000_000_000 + 1_000_000);
        assert!(
            (i128::from(out.amount_out) - i128::try_from(expected).expect("fits")).abs() <= 1,
            "out {} vs cp {expected}",
            out.amount_out
        );
        assert!(out.next_sqrt_price > Q64);
        assert!(out.next_sqrt_price < 2 * Q64);
        // Exact next price: √P + floor(Δb·2^128 / L).
        let step = U256::shifted_up(1_000_000)
            .div_rem(U256::from_u128(L_AT_PRICE_ONE))
            .expect("ok")
            .0;
        let expected_next = Q64 + step.to_u128_checked().expect("step fits u128");
        assert_eq!(out.next_sqrt_price, expected_next);
    }

    #[test]
    fn concentrated_range_violation_is_typed() {
        let err = swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, u64::MAX / 4, true)
            .unwrap_err();
        assert!(err.to_string().contains("price range violation"), "{err}");
        let err = swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, u64::MAX / 4, false)
            .unwrap_err();
        assert!(err.to_string().contains("price range violation"), "{err}");
    }

    #[test]
    fn concentrated_rejects_zero_liquidity_and_zero_input() {
        assert!(swap_concentrated(Q64, 0, 1, 2, 100, true).is_err());
        assert!(swap_concentrated(Q64, 100, 1, 2, 0, true).is_err());
    }

    #[test]
    fn compounding_matches_constant_product_floor() {
        // out = floor(b·in / (a + in))
        assert_eq!(
            swap_compounding(1_000_000, 3_000_000, 500_000, true).expect("ok"),
            3_000_000u64 * 500_000 / 1_500_000
        );
        assert_eq!(
            swap_compounding(1_000_000, 3_000_000, 500_000, false).expect("ok"),
            1_000_000u64 * 500_000 / 3_500_000
        );
    }

    #[test]
    fn compounding_rejects_overflow_and_zero() {
        assert!(swap_compounding(u64::MAX - 1, 1, 10, true).is_err());
        assert!(swap_compounding(100, 100, 0, true).is_err());
    }

    #[test]
    fn max_absorbable_is_direction_specific_and_matches_exact_quote_boundaries() {
        // At price 1.0 with both sides holding 10^12 raw units:
        // A→B to sqrt_min = Q64/2: Δa = L(√P−√min)/(√min·√P) = 10^12.
        let max_a = max_absorbable_input_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, true)
            .expect("A-to-B depth");
        assert_eq!(max_a, 1_000_000_000_000);
        let quote_a = swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, max_a, true)
            .expect("A-to-B maximum depth remains inside the band");
        assert_eq!(quote_a.next_sqrt_price, Q64 / 2);
        assert!(
            swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, max_a + 1, true,).is_err()
        );

        // B→A uses the B-input equation Δb = L(√max−√P)/2^128 = 10^12.
        let max_b = max_absorbable_input_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, false)
            .expect("B-to-A depth");
        assert_eq!(max_b, 1_000_000_000_000);
        let quote_b = swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, max_b, false)
            .expect("B-to-A maximum depth remains inside the band");
        assert_eq!(quote_b.next_sqrt_price, 2 * Q64);
        assert!(
            swap_concentrated(Q64, L_AT_PRICE_ONE, Q64 / 2, 2 * Q64, max_b + 1, false,).is_err()
        );
    }

    #[test]
    fn max_absorbable_caps_at_u64_max() {
        let l = u128::MAX / 4;
        let got = max_absorbable_input_concentrated(Q64, l, 1, u128::MAX / 2, true).expect("ok");
        assert_eq!(got, u64::MAX);
    }
}
