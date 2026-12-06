//! CLMM next-sqrt-price helpers (sqrt_price_math.rs exact port).

use arb_errors::{ArbError, ArbResult};

use super::{MAX_SQRT_PRICE_X64, MIN_SQRT_PRICE_X64, Q64};
use crate::u256::{mul_div_ceil_256, U256};
// ---------------------------------------------------------------------------
// sqrt_price_math
// ---------------------------------------------------------------------------

/// Narrow a checked `U256` to `u128` (the on-chain `as_u128` conversions).
pub(super) fn u256_to_u128(v: U256) -> Option<u128> {
    if v.hi == 0 {
        Some(v.lo)
    } else {
        None
    }
}

/// `get_next_sqrt_price_from_amount_0_rounding_up` (sqrt_price_math.rs).
pub(super) fn get_next_sqrt_price_from_amount_0_rounding_up(
    sqrt_price_x64: u128,
    liquidity: u128,
    amount: u64,
    add: bool,
) -> ArbResult<u128> {
    if amount == 0 {
        return Ok(sqrt_price_x64);
    }
    let numerator_1 = U256::from_u128(liquidity)
        .checked_shl(64)
        .ok_or_else(|| ArbError::Protocol("sqrt math: liquidity << 64 overflow".into()))?;
    let amount_u = U256::from_u128(u128::from(amount));
    if add {
        // `amount` is u64 and `sqrt_price_x64` < 2^128, so the product is
        // < 2^192 and never overflows U256.
        let product = amount_u
            .checked_mul_u128(sqrt_price_x64)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        if let Some(denominator) = numerator_1.checked_add(product) {
            if denominator >= numerator_1 {
                return mul_div_ceil_256(numerator_1, sqrt_price_x64, denominator)
                    .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()));
            }
        }
        // Fallback form: sqrt_p' = div_rounding_up(numerator_1,
        //                  numerator_1 / sqrt_p + amount).
        let div = numerator_1
            .checked_div(U256::from_u128(sqrt_price_x64))
            .ok_or_else(|| ArbError::Protocol("sqrt math: zero price".into()))?;
        let denom = div
            .checked_add(amount_u)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        let q = numerator_1
            .checked_div_ceil(denom)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        u256_to_u128(q).ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))
    } else {
        let product = amount_u
            .checked_mul_u128(sqrt_price_x64)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        let denominator = numerator_1
            .checked_sub(product)
            .ok_or_else(|| ArbError::Protocol("sqrt math: amount exceeds reserves".into()))?;
        mul_div_ceil_256(numerator_1, sqrt_price_x64, denominator)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))
    }
}

/// `get_next_sqrt_price_from_amount_1_rounding_down` (sqrt_price_math.rs).
pub(super) fn get_next_sqrt_price_from_amount_1_rounding_down(
    sqrt_price_x64: u128,
    liquidity: u128,
    amount: u64,
    add: bool,
) -> ArbResult<u128> {
    if amount == 0 {
        return Ok(sqrt_price_x64);
    }
    if add {
        let quotient = mul_div_floor_u128(u128::from(amount), Q64, liquidity)
            .ok_or_else(|| ArbError::Protocol("sqrt math: zero liquidity".into()))?;
        sqrt_price_x64
            .checked_add(quotient)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))
    } else {
        let quotient = mul_div_ceil_u128(u128::from(amount), Q64, liquidity)
            .ok_or_else(|| ArbError::Protocol("sqrt math: zero liquidity".into()))?;
        sqrt_price_x64
            .checked_sub(quotient)
            .ok_or_else(|| ArbError::Protocol("sqrt math underflow".into()))
    }
}

/// `get_next_sqrt_price_from_input` (bounds-checked, exact).
pub(super) fn get_next_sqrt_price_from_input(
    sqrt_price_x64: u128,
    liquidity: u128,
    amount_in: u64,
    zero_for_one: bool,
) -> ArbResult<u128> {
    if !(MIN_SQRT_PRICE_X64..MAX_SQRT_PRICE_X64).contains(&sqrt_price_x64) {
        return Err(ArbError::Protocol("sqrt price outside valid range".into()));
    }
    if liquidity == 0 {
        return Err(ArbError::Protocol("sqrt math: zero liquidity".into()));
    }
    if zero_for_one {
        get_next_sqrt_price_from_amount_0_rounding_up(sqrt_price_x64, liquidity, amount_in, true)
    } else {
        get_next_sqrt_price_from_amount_1_rounding_down(sqrt_price_x64, liquidity, amount_in, true)
    }
}

pub(super) fn mul_div_floor_u128(a: u128, b: u128, d: u128) -> Option<u128> {
    let wide = U256::from_u128(a).checked_mul_u128(b)?;
    wide.checked_div(U256::from_u128(d)).and_then(u256_to_u128)
}

pub(super) fn mul_div_ceil_u128(a: u128, b: u128, d: u128) -> Option<u128> {
    let wide = U256::from_u128(a).checked_mul_u128(b)?;
    wide.checked_div_ceil(U256::from_u128(d))
        .and_then(u256_to_u128)
}
