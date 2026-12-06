//! CLMM per-step swap math (swap_math.rs, base-input branch of `compute_swap`).

use arb_errors::ArbError;

use super::liquidity::{get_delta_amounts_for_swap, ClmmAmountError};
use super::sqrt_price::{get_next_sqrt_price_from_input, mul_div_ceil_u128, mul_div_floor_u128};
use super::FEE_DENOM;
// ---------------------------------------------------------------------------
// swap_math (base-input branch of compute_swap)
// ---------------------------------------------------------------------------

/// Result of one swap step (base-input `compute_swap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapStep {
    pub sqrt_price_next_x64: u128,
    pub amount_in: u64,
    pub amount_out: u64,
    pub fee_amount: u64,
}

/// `compute_swap` (swap_math.rs), exact-input branch, exact port. `fee_rate`
/// is the total fee rate in 1e6 denomination.
pub fn compute_swap_step(
    sqrt_price_current_x64: u128,
    sqrt_price_target_x64: u128,
    liquidity: u128,
    amount_remaining: u64,
    fee_rate: u32,
    zero_for_one: bool,
    is_fee_on_input: bool,
) -> Result<SwapStep, ClmmAmountError> {
    let amount_for_price_calc: u64 = if is_fee_on_input {
        mul_div_floor_u128(
            u128::from(amount_remaining),
            u128::from(FEE_DENOM - fee_rate),
            u128::from(FEE_DENOM),
        )
        .and_then(|v| u64::try_from(v).ok())
        .ok_or_else(|| ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into())))?
    } else {
        amount_remaining
    };

    let max_reachable = match get_delta_amounts_for_swap(
        sqrt_price_target_x64,
        sqrt_price_current_x64,
        liquidity,
        zero_for_one,
    ) {
        Ok((amount_in_at_target, amount_out_at_target)) => {
            if u128::from(amount_for_price_calc) >= u128::from(amount_in_at_target) {
                Some((amount_in_at_target, amount_out_at_target))
            } else {
                None
            }
        }
        Err(ClmmAmountError::MaxTokenOverflow) => None,
        Err(e) => return Err(e),
    };

    let (sqrt_price_next, amount_in, amount_out) = if let Some((in_at_target, out_at_target)) =
        max_reachable
    {
        (sqrt_price_target_x64, in_at_target, out_at_target)
    } else {
        let sqrt_next = get_next_sqrt_price_from_input(
            sqrt_price_current_x64,
            liquidity,
            amount_for_price_calc,
            zero_for_one,
        )
        .map_err(ClmmAmountError::Math)?;
        let (amount_in, amount_out) =
            get_delta_amounts_for_swap(sqrt_next, sqrt_price_current_x64, liquidity, zero_for_one)?;
        (sqrt_next, amount_in, amount_out)
    };

    if zero_for_one && sqrt_price_next < sqrt_price_target_x64 {
        return Err(ClmmAmountError::Math(ArbError::Protocol(
            "swap math: price crossed target".into(),
        )));
    }
    if !zero_for_one && sqrt_price_next > sqrt_price_target_x64 {
        return Err(ClmmAmountError::Math(ArbError::Protocol(
            "swap math: price crossed target".into(),
        )));
    }

    if is_fee_on_input {
        let fee_amount = if sqrt_price_next != sqrt_price_target_x64 {
            amount_remaining.checked_sub(amount_in).ok_or_else(|| {
                ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into()))
            })?
        } else {
            mul_div_ceil_u128(
                u128::from(amount_in),
                u128::from(fee_rate),
                u128::from(FEE_DENOM - fee_rate),
            )
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into())))?
        };
        Ok(SwapStep {
            sqrt_price_next_x64: sqrt_price_next,
            amount_in,
            amount_out,
            fee_amount,
        })
    } else {
        // Fee from output: amount_out is gross output; fee = ceil(gross * r / 1e6)
        // and the user receives the net remainder. Partial steps (price moved
        // less than the input warrants) charge the full input; the sub-unit
        // excess goes to the pool (on-chain dust fix).
        let fee = mul_div_ceil_u128(
            u128::from(amount_out),
            u128::from(fee_rate),
            u128::from(FEE_DENOM),
        )
        .and_then(|v| u64::try_from(v).ok())
        .ok_or_else(|| ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into())))?;
        let net_out = amount_out.checked_sub(fee).ok_or_else(|| {
            ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into()))
        })?;
        let amount_in = if sqrt_price_next != sqrt_price_target_x64 {
            amount_remaining
        } else {
            amount_in
        };
        Ok(SwapStep {
            sqrt_price_next_x64: sqrt_price_next,
            amount_in,
            amount_out: net_out,
            fee_amount: fee,
        })
    }
}
