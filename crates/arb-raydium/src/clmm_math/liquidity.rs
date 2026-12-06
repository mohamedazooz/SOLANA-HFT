//! CLMM liquidity/amount math (liquidity_math.rs exact port): the typed
//! `MaxTokenOverflow`, `add_delta`, and `get_delta_amounts_for_swap`.

use arb_errors::{ArbError, ArbResult};

use super::sqrt_price::u256_to_u128;
use super::Q64;
use crate::u256::{mul_div_ceil_256, mul_div_floor_256, U256};
// ---------------------------------------------------------------------------
// liquidity_math
// ---------------------------------------------------------------------------

/// Typed counterpart of `ErrorCode::MaxTokenOverflow`: the target price is
/// unreachable because the required amount exceeds u64. Callers treat it as
/// "partial step", never as a hard failure.
#[derive(Debug)]
pub enum ClmmAmountError {
    MaxTokenOverflow,
    Math(ArbError),
}

impl From<ArbError> for ClmmAmountError {
    fn from(e: ArbError) -> Self {
        ClmmAmountError::Math(e)
    }
}

impl From<ClmmAmountError> for ArbError {
    fn from(e: ClmmAmountError) -> Self {
        match e {
            ClmmAmountError::MaxTokenOverflow => {
                ArbError::Protocol("amount math: target not reachable at u64".into())
            }
            ClmmAmountError::Math(e) => e,
        }
    }
}

/// `add_delta` (liquidity_math.rs): signed liquidity delta with exact
/// overflow/underflow semantics (i128::MIN handled via `unsigned_abs`).
pub fn add_delta(x: u128, y: i128) -> ArbResult<u128> {
    if y < 0 {
        let z = x.wrapping_sub(y.unsigned_abs());
        if x <= z {
            return Err(ArbError::Protocol("liquidity sub overflow".into()));
        }
        Ok(z)
    } else {
        let z = x
            .checked_add(y.unsigned_abs())
            .ok_or_else(|| ArbError::Protocol("liquidity add overflow".into()))?;
        if z < x {
            return Err(ArbError::Protocol("liquidity add overflow".into()));
        }
        Ok(z)
    }
}

/// `get_delta_amounts_for_swap` (liquidity_math.rs, shared-intermediate form).
/// Returns `(amount_in, amount_out)`; input rounds up (input side), output
/// rounds down, per the on-chain convention.
pub(crate) fn get_delta_amounts_for_swap(
    sqrt_ratio_a_x64: u128,
    sqrt_ratio_b_x64: u128,
    liquidity: u128,
    zero_for_one: bool,
) -> Result<(u64, u64), ClmmAmountError> {
    let (lo, hi) = if sqrt_ratio_a_x64 > sqrt_ratio_b_x64 {
        (sqrt_ratio_b_x64, sqrt_ratio_a_x64)
    } else {
        (sqrt_ratio_a_x64, sqrt_ratio_b_x64)
    };
    if lo == 0 {
        return Err(ClmmAmountError::Math(ArbError::Protocol(
            "amount math: zero sqrt price".into(),
        )));
    }

    let sqrt_price_diff = hi - lo;
    let amount_1_x64 = U256::from_u128(liquidity)
        .checked_mul_u128(sqrt_price_diff)
        .ok_or(ClmmAmountError::Math(ArbError::Protocol(
            "amount math overflow".into(),
        )))?;
    let sqrt_price_product =
        U256::from_u128(lo)
            .checked_mul_u128(hi)
            .ok_or(ClmmAmountError::Math(ArbError::Protocol(
                "amount math overflow".into(),
            )))?;

    // amount_1_x64 * Q64 can reach 2^320, so the division runs on the
    // 512-bit intermediate (mul_div_*_256), never a checked_shl that could
    // overflow.
    let overflow = || ClmmAmountError::Math(ArbError::Protocol("amount math overflow".into()));
    // The 256-bit div helpers return Option<u128>; here None can only mean
    // the quotient exceeds u128 (the divisor is nonzero and, for CLMM sqrt
    // prices, < 2^192), which is the same "unreachable" condition.
    let to_u256 = |v: Option<u128>| -> Result<U256, ClmmAmountError> {
        v.map(U256::from_u128)
            .ok_or(ClmmAmountError::MaxTokenOverflow)
    };
    let (amount_in, amount_out) = if zero_for_one {
        let amount_in = to_u256(mul_div_ceil_256(amount_1_x64, Q64, sqrt_price_product))?;
        let amount_out = amount_1_x64.checked_shr(64).ok_or_else(overflow)?;
        (amount_in, amount_out)
    } else {
        let amount_in = amount_1_x64
            .checked_add(U256::from_u128(u128::from(u64::MAX)))
            .and_then(|v| v.checked_shr(64))
            .ok_or_else(overflow)?;
        let amount_out = to_u256(mul_div_floor_256(amount_1_x64, Q64, sqrt_price_product))?;
        (amount_in, amount_out)
    };

    // Narrow U256 -> u128 -> u64; any width above u64::MAX is exactly the
    // on-chain `MaxTokenOverflow` (target unreachable at u64 precision).
    let narrow = |v: U256| -> Result<u64, ClmmAmountError> {
        let wide = u256_to_u128(v).ok_or(ClmmAmountError::MaxTokenOverflow)?;
        u64::try_from(wide).map_err(|_| ClmmAmountError::MaxTokenOverflow)
    };
    let amount_in = narrow(amount_in)?;
    let amount_out = narrow(amount_out)?;
    Ok((amount_in, amount_out))
}
