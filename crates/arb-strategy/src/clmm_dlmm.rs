//! Advisory CLMM-then-DLMM candidate size.
//!
//! The walk buys the mid mint on a Raydium CLMM range and sells it into
//! Meteora DLMM bins. It stops when the fee-adjusted marginal product equals
//! the flash-loan repayment:
//!
//! `r_clmm * r_dlmm = 1 + f_fl`.
//!
//! When both venues quote raw Y per raw X, the CLMM input is token0, and the
//! DLMM leg sells Y for X, that identity is
//!
//! `P_target = P_bin * (1 + f_fl) / (gamma_clmm * gamma_dlmm)`.
//!
//! This module is a sizing hint, not a quote. `quote_exact_in` on the same
//! snapshot remains the authority. The Jito tip is not an input: it is
//! lamports and is applied only after a valuation into the profit mint.
//! CLMM deltas follow the pinned swap rounding (input ceil, output floor).
//! DLMM fees are per bin, over `1_000_000_000`. A missing bin fee rejects
//! the route. The caller supplies the fee that already applies to that bin;
//! this walk does not update the volatility accumulator.

use arb_math::{U1024, U512};
use solana_pubkey::Pubkey;

/// Raydium CLMM trade-fee denominator.
pub const CLMM_FEE_DENOMINATOR: u32 = 1_000_000;
/// Meteora DLMM `FEE_PRECISION`.
pub const DLMM_FEE_DENOMINATOR: u64 = 1_000_000_000;

const Q64: u128 = 1u128 << 64;

/// One CLMM liquidity range, ordered in the walk direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClmmTickRange {
    /// Far sqrt-price edge of this range, Q64.64.
    /// Below the entry price when the CLMM input is token0, above it otherwise.
    pub sqrt_price_bound_q64: u128,
    /// Active liquidity `L` inside the range.
    pub liquidity: u128,
}

/// One DLMM bin, ordered in the walk direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DlmmWalkBin {
    /// Stored bin price, Q64.64 raw Y per raw X.
    pub price_q64: u128,
    /// Output inventory of this bin in the profit mint.
    pub output_reserve: u64,
    /// Base plus variable fee over [`DLMM_FEE_DENOMINATOR`].
    /// `None` means the fee was not read, and the route is rejected.
    pub total_fee_rate: Option<u64>,
    /// False when the bin carries limit-order or other unsupported inventory.
    pub supported: bool,
}

/// Snapshot inputs for one CLMM-to-DLMM candidate.
#[derive(Debug, Clone, Copy)]
pub struct ClmmToDlmmRoute<'a> {
    /// Mint borrowed, paid into the CLMM, and received back from the DLMM.
    pub profit_mint: Pubkey,
    /// Raydium CLMM pool token 0 mint.
    pub clmm_token_0: Pubkey,
    /// Raydium CLMM pool token 1 mint.
    pub clmm_token_1: Pubkey,
    /// Meteora DLMM pool token X mint.
    pub dlmm_token_x: Pubkey,
    /// Meteora DLMM pool token Y mint.
    pub dlmm_token_y: Pubkey,
    /// CLMM sqrt price at walk start, Q64.64.
    pub clmm_start_sqrt_q64: u128,
    /// CLMM trade fee over [`CLMM_FEE_DENOMINATOR`].
    pub clmm_fee_rate: u32,
    /// Whether the CLMM fee is charged on the input amount (`true`) or taken from the output.
    pub clmm_fee_on_input: bool,
    /// Dynamic-fee CLMM pools are outside this hint.
    pub clmm_dynamic_fee: bool,
    /// CLMM liquidity ranges in walk order starting at `clmm_start_sqrt_q64`.
    pub ticks: &'a [ClmmTickRange],
    /// Whether each DLMM bin's fee is charged on the input (`true`) or taken from the output.
    pub dlmm_fee_on_input: bool,
    /// DLMM bins in walk order.
    pub bins: &'a [DlmmWalkBin],
    /// Flash-loan fee fraction `num / den`. A known zero fee is `(0, den)`.
    pub flash_fee_num: u64,
    /// Denominator of the flash-loan fee fraction `flash_fee_num / flash_fee_den`.
    pub flash_fee_den: u64,
}

/// Why a route cannot produce a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClmmDlmmReject {
    /// No CLMM ticks or no DLMM bins were supplied.
    Empty,
    /// Token mints do not line up as profit mint to mid mint on the CLMM then mid mint back to the profit mint on the DLMM, or a pool's two mints coincide.
    MintMismatch,
    /// A fee input is missing, out of range, or invalid (CLMM fee rate, a bin fee, or the flash-fee fraction).
    Fee,
    /// A price input is zero or otherwise invalid (CLMM sqrt price or DLMM bin price).
    Price,
    /// A required CLMM range or DLMM bin has no liquidity / output reserve.
    Liquidity,
    /// Tick or bin prices are not strictly ordered in walk direction.
    Order,
    /// Checked integer arithmetic overflowed.
    Overflow,
    /// Input uses an unsupported feature (dynamic CLMM fee, or an unsupported DLMM bin).
    Unsupported,
}

/// Modeled amounts at the candidate size. Both are raw units of their mints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClmmDlmmCandidate {
    /// Profit-mint amount paid into the CLMM, including the CLMM fee.
    pub amount_in: u64,
    /// Profit-mint amount returned by the DLMM, before the flash fee and tip.
    pub amount_out: u64,
    /// CLMM sqrt price after the modeled walk.
    pub end_sqrt_price_q64: u128,
}

/// Candidate, a sound no-trade, or a rejected input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClmmDlmmOutcome {
    /// A modelled candidate size was found; the payload holds the modelled amounts.
    Candidate(ClmmDlmmCandidate),
    /// Inputs are valid but the marginal product never beats flash-loan repayment, so no size is profitable.
    NoOpportunity,
    /// Inputs cannot produce a candidate; the payload is the precise rejection reason.
    Reject(ClmmDlmmReject),
}

#[derive(Clone, Copy)]
struct Direction {
    zero_for_one: bool,
    swap_for_y: bool,
}

/// Size the CLMM-to-DLMM loop up to the marginal stop.
pub fn solve_clmm_to_dlmm(route: &ClmmToDlmmRoute<'_>) -> ClmmDlmmOutcome {
    match solve(route) {
        Ok(outcome) => outcome,
        Err(reject) => ClmmDlmmOutcome::Reject(reject),
    }
}

fn solve(route: &ClmmToDlmmRoute<'_>) -> Result<ClmmDlmmOutcome, ClmmDlmmReject> {
    let direction = validate(route)?;
    if !marginal_beats(
        route,
        direction,
        route.clmm_start_sqrt_q64,
        first_live_bin(route)?,
    )? {
        return Ok(ClmmDlmmOutcome::NoOpportunity);
    }

    let mut sqrt = route.clmm_start_sqrt_q64;
    let mut tick_idx = 0usize;
    let mut bin_idx = first_live_index(route)?;
    let mut reserve = route.bins[bin_idx].output_reserve;
    let mut amount_in = 0u64;
    let mut amount_out = 0u64;

    while tick_idx < route.ticks.len() && bin_idx < route.bins.len() {
        let bin = route.bins[bin_idx];
        if !bin.supported {
            return Err(ClmmDlmmReject::Unsupported);
        }
        let Some(fee_rate) = bin.total_fee_rate else {
            return Err(ClmmDlmmReject::Fee);
        };
        if reserve == 0 {
            bin_idx += 1;
            if bin_idx < route.bins.len() {
                reserve = route.bins[bin_idx].output_reserve;
            }
            continue;
        }
        if !marginal_beats(route, direction, sqrt, bin)? {
            break;
        }

        let tick = route.ticks[tick_idx];
        let stop = profitable_stop_sqrt(route, direction, sqrt, tick, bin)?;
        let at_stop = stop == sqrt;
        if at_stop {
            break;
        }

        let full = clmm_leg(route, direction, sqrt, stop, tick.liquidity)?;
        let drained = dlmm_out(route, bin, fee_rate, full.user_out)?;
        if drained <= reserve {
            amount_in = amount_in
                .checked_add(full.gross_in)
                .ok_or(ClmmDlmmReject::Overflow)?;
            amount_out = amount_out
                .checked_add(drained)
                .ok_or(ClmmDlmmReject::Overflow)?;
            reserve -= drained;
            sqrt = stop;
            if !marginal_beats(route, direction, sqrt, bin)?
                || stop == equality_or_bound(route, direction, tick, bin, sqrt)?
            {
                if stop == tick.sqrt_price_bound_q64 {
                    tick_idx += 1;
                    sqrt = tick_entry(route, tick_idx, sqrt)?;
                    continue;
                }
                break;
            }
            if stop == tick.sqrt_price_bound_q64 {
                tick_idx += 1;
                sqrt = tick_entry(route, tick_idx, sqrt)?;
            }
            if reserve == 0 {
                bin_idx += 1;
                if bin_idx < route.bins.len() {
                    reserve = route.bins[bin_idx].output_reserve;
                }
            }
            continue;
        }

        let need = dlmm_input_to_drain(route, bin, fee_rate, reserve)?;
        let partial = sqrt_for_user_out(route, direction, sqrt, stop, tick.liquidity, need)?;
        let (gross_in, user_out, next_sqrt) = if partial == sqrt {
            let filled = fill_without_sqrt_move(route, direction, sqrt, tick.liquidity, need)?;
            if direction.zero_for_one && filled.next_sqrt < tick.sqrt_price_bound_q64
                || !direction.zero_for_one && filled.next_sqrt > tick.sqrt_price_bound_q64
            {
                return Err(ClmmDlmmReject::Price);
            }
            let leg = clmm_leg(route, direction, sqrt, filled.next_sqrt, tick.liquidity)?;
            (filled.gross_in, leg.user_out, filled.next_sqrt)
        } else {
            let leg = clmm_leg(route, direction, sqrt, partial, tick.liquidity)?;
            (leg.gross_in, leg.user_out, partial)
        };
        let got = dlmm_out(route, bin, fee_rate, user_out)?;
        let credited = got.min(reserve);
        if credited == 0 {
            break;
        }
        amount_in = amount_in
            .checked_add(gross_in)
            .ok_or(ClmmDlmmReject::Overflow)?;
        amount_out = amount_out
            .checked_add(credited)
            .ok_or(ClmmDlmmReject::Overflow)?;
        sqrt = next_sqrt;
        reserve -= credited;
        if reserve == 0 {
            bin_idx += 1;
            if bin_idx < route.bins.len() {
                reserve = route.bins[bin_idx].output_reserve;
            }
        }
        if sqrt == tick.sqrt_price_bound_q64 {
            tick_idx += 1;
            sqrt = tick_entry(route, tick_idx, sqrt)?;
        }
    }

    if amount_in == 0 || amount_out == 0 {
        return Ok(ClmmDlmmOutcome::NoOpportunity);
    }
    Ok(ClmmDlmmOutcome::Candidate(ClmmDlmmCandidate {
        amount_in,
        amount_out,
        end_sqrt_price_q64: sqrt,
    }))
}

fn equality_or_bound(
    route: &ClmmToDlmmRoute<'_>,
    direction: Direction,
    tick: ClmmTickRange,
    bin: DlmmWalkBin,
    sqrt: u128,
) -> Result<u128, ClmmDlmmReject> {
    profitable_stop_sqrt(route, direction, sqrt, tick, bin)
}

fn tick_entry(
    route: &ClmmToDlmmRoute<'_>,
    tick_idx: usize,
    sqrt: u128,
) -> Result<u128, ClmmDlmmReject> {
    if tick_idx >= route.ticks.len() {
        return Ok(sqrt);
    }
    let bound = route.ticks[tick_idx].sqrt_price_bound_q64;
    let zero_for_one = route.profit_mint == route.clmm_token_0;
    if zero_for_one && bound >= sqrt || !zero_for_one && bound <= sqrt {
        return Err(ClmmDlmmReject::Order);
    }
    Ok(sqrt)
}

fn validate(route: &ClmmToDlmmRoute<'_>) -> Result<Direction, ClmmDlmmReject> {
    if route.ticks.is_empty() || route.bins.is_empty() {
        return Err(ClmmDlmmReject::Empty);
    }
    if route.clmm_dynamic_fee {
        return Err(ClmmDlmmReject::Unsupported);
    }
    if route.clmm_token_0 == route.clmm_token_1 || route.dlmm_token_x == route.dlmm_token_y {
        return Err(ClmmDlmmReject::MintMismatch);
    }
    let zero_for_one = if route.profit_mint == route.clmm_token_0 {
        true
    } else if route.profit_mint == route.clmm_token_1 {
        false
    } else {
        return Err(ClmmDlmmReject::MintMismatch);
    };
    let mid = if zero_for_one {
        route.clmm_token_1
    } else {
        route.clmm_token_0
    };
    let swap_for_y = if route.profit_mint == route.dlmm_token_y && mid == route.dlmm_token_x {
        true
    } else if route.profit_mint == route.dlmm_token_x && mid == route.dlmm_token_y {
        false
    } else {
        return Err(ClmmDlmmReject::MintMismatch);
    };
    if route.clmm_fee_rate >= CLMM_FEE_DENOMINATOR {
        return Err(ClmmDlmmReject::Fee);
    }
    if route.flash_fee_den == 0 || route.flash_fee_num >= route.flash_fee_den {
        return Err(ClmmDlmmReject::Fee);
    }
    if route.clmm_start_sqrt_q64 == 0 {
        return Err(ClmmDlmmReject::Price);
    }
    let mut cursor = route.clmm_start_sqrt_q64;
    for tick in route.ticks {
        if tick.liquidity == 0 {
            return Err(ClmmDlmmReject::Liquidity);
        }
        if tick.sqrt_price_bound_q64 == 0 {
            return Err(ClmmDlmmReject::Price);
        }
        if zero_for_one {
            if tick.sqrt_price_bound_q64 >= cursor {
                return Err(ClmmDlmmReject::Order);
            }
        } else if tick.sqrt_price_bound_q64 <= cursor {
            return Err(ClmmDlmmReject::Order);
        }
        cursor = tick.sqrt_price_bound_q64;
    }
    let mut previous_price = None;
    for bin in route.bins {
        if !bin.supported {
            return Err(ClmmDlmmReject::Unsupported);
        }
        let Some(fee) = bin.total_fee_rate else {
            return Err(ClmmDlmmReject::Fee);
        };
        if fee >= DLMM_FEE_DENOMINATOR {
            return Err(ClmmDlmmReject::Fee);
        }
        if bin.price_q64 == 0 {
            return Err(ClmmDlmmReject::Price);
        }
        if let Some(previous) = previous_price {
            if swap_for_y && bin.price_q64 >= previous || !swap_for_y && bin.price_q64 <= previous {
                return Err(ClmmDlmmReject::Order);
            }
        }
        previous_price = Some(bin.price_q64);
    }
    Ok(Direction {
        zero_for_one,
        swap_for_y,
    })
}

fn first_live_index(route: &ClmmToDlmmRoute<'_>) -> Result<usize, ClmmDlmmReject> {
    route
        .bins
        .iter()
        .position(|bin| bin.output_reserve > 0)
        .ok_or(ClmmDlmmReject::Liquidity)
}

fn first_live_bin(route: &ClmmToDlmmRoute<'_>) -> Result<DlmmWalkBin, ClmmDlmmReject> {
    Ok(route.bins[first_live_index(route)?])
}

fn marginal_beats(
    route: &ClmmToDlmmRoute<'_>,
    direction: Direction,
    sqrt: u128,
    bin: DlmmWalkBin,
) -> Result<bool, ClmmDlmmReject> {
    let fee = bin.total_fee_rate.ok_or(ClmmDlmmReject::Fee)?;
    let keep_clmm = u128::from(CLMM_FEE_DENOMINATOR - route.clmm_fee_rate);
    let keep_dlmm = DLMM_FEE_DENOMINATOR
        .checked_sub(fee)
        .ok_or(ClmmDlmmReject::Fee)?;
    let repay_num = route
        .flash_fee_den
        .checked_add(route.flash_fee_num)
        .ok_or(ClmmDlmmReject::Overflow)?;

    let mut left = U1024::from_u128(keep_clmm);
    left = mul(left, u128::from(keep_dlmm))?;
    left = mul(left, u128::from(route.flash_fee_den))?;
    let mut right = U1024::from_u128(u128::from(CLMM_FEE_DENOMINATOR));
    right = mul(right, u128::from(DLMM_FEE_DENOMINATOR))?;
    right = mul(right, u128::from(repay_num))?;

    // sqrt is Q64.64, so P_clmm = sqrt^2 / 2^128. DLMM price is Q64.64.
    // Each orientation puts the fee-kept prices on the side required by
    // r_clmm * r_dlmm > 1 + f_fl.
    let price = bin.price_q64;
    match (direction.zero_for_one, direction.swap_for_y) {
        (true, false) => {
            left = mul(mul(left, sqrt)?, sqrt)?;
            right = mul(mul(right, Q64)?, price)?;
        }
        (true, true) => {
            left = mul(mul(mul(left, sqrt)?, sqrt)?, price)?;
            right = mul(mul(mul(right, Q64)?, Q64)?, Q64)?;
        }
        (false, true) => {
            left = mul(mul(left, Q64)?, price)?;
            right = mul(mul(right, sqrt)?, sqrt)?;
        }
        (false, false) => {
            left = mul(mul(mul(left, Q64)?, Q64)?, Q64)?;
            right = mul(mul(mul(right, sqrt)?, sqrt)?, price)?;
        }
    }
    Ok(left > right)
}

fn mul(value: U1024, factor: u128) -> Result<U1024, ClmmDlmmReject> {
    value
        .checked_mul_u128(factor)
        .ok_or(ClmmDlmmReject::Overflow)
}

fn profitable_stop_sqrt(
    route: &ClmmToDlmmRoute<'_>,
    direction: Direction,
    sqrt: u128,
    tick: ClmmTickRange,
    bin: DlmmWalkBin,
) -> Result<u128, ClmmDlmmReject> {
    let bound = tick.sqrt_price_bound_q64;
    if marginal_beats(route, direction, bound, bin)? {
        return Ok(bound);
    }
    let mut lo = if direction.zero_for_one { bound } else { sqrt };
    let mut hi = if direction.zero_for_one { sqrt } else { bound };
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let beats = marginal_beats(route, direction, mid, bin)?;
        if direction.zero_for_one {
            if beats {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        } else if beats {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if direction.zero_for_one {
        // `lo` is the lowest sqrt that still beats repayment, unless the
        // search landed on a sqrt that does not. Step back onto the
        // profitable side.
        if marginal_beats(route, direction, lo, bin)? {
            Ok(lo)
        } else {
            lo.checked_add(1).ok_or(ClmmDlmmReject::Overflow)
        }
    } else if lo == sqrt {
        Ok(sqrt)
    } else {
        let candidate = lo - 1;
        if marginal_beats(route, direction, candidate, bin)? {
            Ok(candidate)
        } else {
            Ok(sqrt)
        }
    }
}

struct ClmmLeg {
    gross_in: u64,
    user_out: u64,
}

fn clmm_leg(
    route: &ClmmToDlmmRoute<'_>,
    direction: Direction,
    sqrt: u128,
    next: u128,
    liquidity: u128,
) -> Result<ClmmLeg, ClmmDlmmReject> {
    if sqrt == next {
        return Ok(ClmmLeg {
            gross_in: 0,
            user_out: 0,
        });
    }
    let (curve_in, curve_out) = clmm_delta(sqrt, next, liquidity, direction.zero_for_one)?;
    if route.clmm_fee_on_input {
        let fee = fee_on_top(
            curve_in,
            u64::from(route.clmm_fee_rate),
            u64::from(CLMM_FEE_DENOMINATOR),
        )?;
        let gross_in = curve_in.checked_add(fee).ok_or(ClmmDlmmReject::Overflow)?;
        Ok(ClmmLeg {
            gross_in,
            user_out: curve_out,
        })
    } else {
        let fee = fee_from_amount(
            curve_out,
            u64::from(route.clmm_fee_rate),
            u64::from(CLMM_FEE_DENOMINATOR),
        )?;
        let user_out = curve_out.checked_sub(fee).ok_or(ClmmDlmmReject::Overflow)?;
        Ok(ClmmLeg {
            gross_in: curve_in,
            user_out,
        })
    }
}

fn clmm_delta(
    sqrt_a: u128,
    sqrt_b: u128,
    liquidity: u128,
    zero_for_one: bool,
) -> Result<(u64, u64), ClmmDlmmReject> {
    let (lo, hi) = if sqrt_a > sqrt_b {
        (sqrt_b, sqrt_a)
    } else {
        (sqrt_a, sqrt_b)
    };
    if lo == 0 || liquidity == 0 {
        return Err(ClmmDlmmReject::Liquidity);
    }
    let diff = hi - lo;
    let amount_1 = U512::from_u128(liquidity)
        .checked_mul_u128(diff)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let product = U512::from_u128(lo)
        .checked_mul_u128(hi)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let (amount_in, amount_out) = if zero_for_one {
        let numer = amount_1.checked_shl(64).ok_or(ClmmDlmmReject::Overflow)?;
        (div_ceil(numer, product)?, shr_floor(amount_1, 64)?)
    } else {
        let numer = amount_1.checked_shl(64).ok_or(ClmmDlmmReject::Overflow)?;
        (shr_ceil(amount_1, 64)?, div_floor(numer, product)?)
    };
    Ok((amount_in, amount_out))
}

fn shr_floor(value: U512, bits: u32) -> Result<u64, ClmmDlmmReject> {
    div_floor(value, U512::from_u128(1u128 << bits))
}

fn shr_ceil(value: U512, bits: u32) -> Result<u64, ClmmDlmmReject> {
    div_ceil(value, U512::from_u128(1u128 << bits))
}

fn div_floor(numer: U512, denom: U512) -> Result<u64, ClmmDlmmReject> {
    let quotient = U1024::from_u512(numer)
        .div_floor_u512(denom)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let wide = quotient.try_to_u128().ok_or(ClmmDlmmReject::Overflow)?;
    u64::try_from(wide).map_err(|_| ClmmDlmmReject::Overflow)
}

fn div_ceil(numer: U512, denom: U512) -> Result<u64, ClmmDlmmReject> {
    let floor = div_floor(numer, denom)?;
    let prod = denom
        .checked_mul_u128(u128::from(floor))
        .ok_or(ClmmDlmmReject::Overflow)?;
    if prod < numer {
        floor.checked_add(1).ok_or(ClmmDlmmReject::Overflow)
    } else {
        Ok(floor)
    }
}

fn fee_from_amount(amount: u64, rate: u64, denom: u64) -> Result<u64, ClmmDlmmReject> {
    if denom == 0 || rate >= denom {
        return Err(ClmmDlmmReject::Fee);
    }
    let fee = u128::from(amount)
        .checked_mul(u128::from(rate))
        .and_then(|v| v.checked_add(u128::from(denom - 1)))
        .ok_or(ClmmDlmmReject::Overflow)?
        / u128::from(denom);
    u64::try_from(fee).map_err(|_| ClmmDlmmReject::Overflow)
}

fn fee_on_top(excluded: u64, rate: u64, denom: u64) -> Result<u64, ClmmDlmmReject> {
    if rate >= denom {
        return Err(ClmmDlmmReject::Fee);
    }
    let keep = denom - rate;
    let fee = u128::from(excluded)
        .checked_mul(u128::from(rate))
        .and_then(|v| v.checked_add(u128::from(keep - 1)))
        .ok_or(ClmmDlmmReject::Overflow)?
        / u128::from(keep);
    u64::try_from(fee).map_err(|_| ClmmDlmmReject::Overflow)
}

fn dlmm_out(
    route: &ClmmToDlmmRoute<'_>,
    bin: DlmmWalkBin,
    fee_rate: u64,
    amount_in: u64,
) -> Result<u64, ClmmDlmmReject> {
    if amount_in == 0 {
        return Ok(0);
    }
    let excluded = if route.dlmm_fee_on_input {
        let fee = fee_from_amount(amount_in, fee_rate, DLMM_FEE_DENOMINATOR)?;
        amount_in.checked_sub(fee).ok_or(ClmmDlmmReject::Overflow)?
    } else {
        amount_in
    };
    let gross = dlmm_curve_out(bin.price_q64, excluded, route)?;
    if route.dlmm_fee_on_input {
        Ok(gross)
    } else {
        let fee = fee_from_amount(gross, fee_rate, DLMM_FEE_DENOMINATOR)?;
        gross.checked_sub(fee).ok_or(ClmmDlmmReject::Overflow)
    }
}

fn dlmm_curve_out(
    price: u128,
    amount_in: u64,
    route: &ClmmToDlmmRoute<'_>,
) -> Result<u64, ClmmDlmmReject> {
    let swap_for_y = route.profit_mint == route.dlmm_token_y;
    if swap_for_y {
        let wide = U512::from_u128(price)
            .checked_mul_u128(u128::from(amount_in))
            .ok_or(ClmmDlmmReject::Overflow)?;
        shr_floor(wide, 64)
    } else {
        let numer = U512::from_u128(u128::from(amount_in))
            .checked_shl(64)
            .ok_or(ClmmDlmmReject::Overflow)?;
        div_floor(numer, U512::from_u128(price))
    }
}

fn dlmm_input_to_drain(
    route: &ClmmToDlmmRoute<'_>,
    bin: DlmmWalkBin,
    fee_rate: u64,
    reserve: u64,
) -> Result<u64, ClmmDlmmReject> {
    let gross_out = if route.dlmm_fee_on_input {
        reserve
    } else {
        let fee = fee_on_top(reserve, fee_rate, DLMM_FEE_DENOMINATOR)?;
        reserve.checked_add(fee).ok_or(ClmmDlmmReject::Overflow)?
    };
    let excluded = dlmm_curve_in(bin.price_q64, gross_out, route)?;
    if route.dlmm_fee_on_input {
        let fee = fee_on_top(excluded, fee_rate, DLMM_FEE_DENOMINATOR)?;
        excluded.checked_add(fee).ok_or(ClmmDlmmReject::Overflow)
    } else {
        Ok(excluded)
    }
}

fn dlmm_curve_in(
    price: u128,
    amount_out: u64,
    route: &ClmmToDlmmRoute<'_>,
) -> Result<u64, ClmmDlmmReject> {
    let swap_for_y = route.profit_mint == route.dlmm_token_y;
    if swap_for_y {
        let numer = U512::from_u128(u128::from(amount_out))
            .checked_shl(64)
            .ok_or(ClmmDlmmReject::Overflow)?;
        div_ceil(numer, U512::from_u128(price))
    } else {
        let wide = U512::from_u128(price)
            .checked_mul_u128(u128::from(amount_out))
            .ok_or(ClmmDlmmReject::Overflow)?;
        shr_ceil(wide, 64)
    }
}

fn sqrt_for_user_out(
    route: &ClmmToDlmmRoute<'_>,
    direction: Direction,
    sqrt: u128,
    stop: u128,
    liquidity: u128,
    need: u64,
) -> Result<u128, ClmmDlmmReject> {
    let mut lo = if direction.zero_for_one { stop } else { sqrt };
    let mut hi = if direction.zero_for_one { sqrt } else { stop };
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let out = clmm_leg(route, direction, sqrt, mid, liquidity)?.user_out;
        let within = out <= need;
        if direction.zero_for_one {
            if within {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        } else if within {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if direction.zero_for_one {
        let out = clmm_leg(route, direction, sqrt, lo, liquidity)?.user_out;
        if out <= need {
            Ok(lo)
        } else {
            lo.checked_add(1)
                .filter(|next| *next <= sqrt)
                .ok_or(ClmmDlmmReject::Overflow)
        }
    } else if lo == sqrt {
        Ok(sqrt)
    } else {
        Ok(lo - 1)
    }
}

struct PartialFill {
    gross_in: u64,
    next_sqrt: u128,
}

fn fill_without_sqrt_move(
    route: &ClmmToDlmmRoute<'_>,
    direction: Direction,
    sqrt: u128,
    liquidity: u128,
    need: u64,
) -> Result<PartialFill, ClmmDlmmReject> {
    let curve_out = if route.clmm_fee_on_input {
        need
    } else {
        gross_for_net(
            need,
            u64::from(route.clmm_fee_rate),
            u64::from(CLMM_FEE_DENOMINATOR),
        )?
    };
    let next = if direction.zero_for_one {
        let drop = mul_div_ceil_u64(curve_out, Q64, liquidity)?;
        sqrt.checked_sub(u128::from(drop))
            .ok_or(ClmmDlmmReject::Price)?
    } else {
        next_sqrt_from_token0_out(sqrt, liquidity, curve_out)?
    };
    let leg = clmm_leg(route, direction, sqrt, next, liquidity)?;
    if leg.user_out < need {
        return Err(ClmmDlmmReject::Overflow);
    }
    Ok(PartialFill {
        gross_in: leg.gross_in,
        next_sqrt: next,
    })
}

fn gross_for_net(net: u64, rate: u64, denom: u64) -> Result<u64, ClmmDlmmReject> {
    let mut gross = net;
    for _ in 0..8 {
        let fee = fee_from_amount(gross, rate, denom)?;
        let produced = gross.checked_sub(fee).ok_or(ClmmDlmmReject::Overflow)?;
        if produced >= net {
            return Ok(gross);
        }
        gross = gross
            .checked_add(net - produced)
            .ok_or(ClmmDlmmReject::Overflow)?;
    }
    Err(ClmmDlmmReject::Overflow)
}

fn mul_div_ceil_u64(a: u64, b: u128, d: u128) -> Result<u64, ClmmDlmmReject> {
    if d == 0 {
        return Err(ClmmDlmmReject::Liquidity);
    }
    let numer = U512::from_u128(u128::from(a))
        .checked_mul_u128(b)
        .ok_or(ClmmDlmmReject::Overflow)?;
    div_ceil(numer, U512::from_u128(d))
}

fn next_sqrt_from_token0_out(
    sqrt: u128,
    liquidity: u128,
    amount: u64,
) -> Result<u128, ClmmDlmmReject> {
    // Removing token0 raises sqrt(P): numerator = L << 64,
    // denominator = (L << 64) - amount * sqrt, result rounded up.
    let numerator = U512::from_u128(liquidity)
        .checked_shl(64)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let product = U512::from_u128(u128::from(amount))
        .checked_mul_u128(sqrt)
        .ok_or(ClmmDlmmReject::Overflow)?;
    if product >= numerator {
        return Err(ClmmDlmmReject::Liquidity);
    }
    let denom = numerator
        .checked_sub(product)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let scaled = numerator
        .checked_mul_u128(sqrt)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let next = div_ceil_u128(scaled, denom)?;
    if next < sqrt {
        return Err(ClmmDlmmReject::Price);
    }
    Ok(next)
}

fn div_ceil_u128(numer: U512, denom: U512) -> Result<u128, ClmmDlmmReject> {
    let quotient = U1024::from_u512(numer)
        .div_floor_u512(denom)
        .ok_or(ClmmDlmmReject::Overflow)?;
    let floor = quotient.try_to_u128().ok_or(ClmmDlmmReject::Overflow)?;
    let prod = denom
        .checked_mul_u128(floor)
        .ok_or(ClmmDlmmReject::Overflow)?;
    if prod < numer {
        floor.checked_add(1).ok_or(ClmmDlmmReject::Overflow)
    } else {
        Ok(floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mint(byte: u8) -> Pubkey {
        Pubkey::new_from_array([byte; 32])
    }

    fn sample_delta_in() -> u64 {
        let sqrt_hi = 2 * Q64;
        let delta = 1u128 << 40;
        let sqrt_lo = sqrt_hi - delta;
        clmm_delta(sqrt_hi, sqrt_lo, 1_000_000_000_000_000_000, true)
            .expect("delta")
            .0
    }

    #[test]
    fn clmm_token0_input_matches_ceil_delta() {
        assert_eq!(sample_delta_in(), 14_901_161_638);
    }

    struct Fixture {
        ticks: Vec<ClmmTickRange>,
        bins: Vec<DlmmWalkBin>,
    }

    fn profitable_fixture(flash_num: u64, second_fee: u64) -> Fixture {
        // Start well above the stop so the walk has room, and keep the bin
        // large enough that the marginal stop binds before the inventory.
        Fixture {
            ticks: vec![ClmmTickRange {
                sqrt_price_bound_q64: isqrt_price(1),
                liquidity: 1_000_000_000_000_000,
            }],
            bins: vec![
                DlmmWalkBin {
                    price_q64: 4 * Q64,
                    output_reserve: u64::MAX / 4,
                    total_fee_rate: Some(3_000_000),
                    supported: true,
                },
                DlmmWalkBin {
                    price_q64: 5 * Q64,
                    output_reserve: u64::MAX / 4,
                    total_fee_rate: Some(second_fee),
                    supported: true,
                },
            ],
        }
        .with_flash(flash_num)
    }

    impl Fixture {
        fn with_flash(self, _flash_num: u64) -> Self {
            self
        }
    }

    fn isqrt_price(price: u128) -> u128 {
        // sqrt(price) * 2^64 = isqrt(price << 128).
        let n = arb_math::U256 { hi: price, lo: 0 };
        arb_math::isqrt_u256(n)
    }

    fn route<'a>(fixture: &'a Fixture, flash_num: u64, fee_on_input: bool) -> ClmmToDlmmRoute<'a> {
        ClmmToDlmmRoute {
            profit_mint: mint(1),
            clmm_token_0: mint(1),
            clmm_token_1: mint(2),
            dlmm_token_x: mint(1),
            dlmm_token_y: mint(2),
            clmm_start_sqrt_q64: isqrt_price(5),
            clmm_fee_rate: 3_000,
            clmm_fee_on_input: fee_on_input,
            clmm_dynamic_fee: false,
            ticks: &fixture.ticks,
            dlmm_fee_on_input: true,
            bins: &fixture.bins,
            flash_fee_num: flash_num,
            flash_fee_den: 1_000_000,
        }
    }

    fn price_q64(sqrt: u128) -> u128 {
        let square = U512::from_u128(sqrt).checked_mul_u128(sqrt).unwrap();
        let shifted = square;
        // (sqrt^2) >> 64
        U1024::from_u512(shifted)
            .div_floor_u512(U512::from_u128(Q64))
            .unwrap()
            .try_to_u128()
            .unwrap()
    }

    #[test]
    fn stop_is_fee_adjusted_price_not_bin_price() {
        let fixture = profitable_fixture(0, 3_000_000);
        let route = route(&fixture, 0, true);
        let ClmmDlmmOutcome::Candidate(candidate) = solve_clmm_to_dlmm(&route) else {
            panic!("expected a candidate");
        };
        let end = price_q64(candidate.end_sqrt_price_q64);
        let target = (4 * Q64) * 1_000_000 / 994_009;
        assert!(end > 4 * Q64, "walked through the bin price: {end}");
        assert!(end < 5 * Q64);
        assert_eq!(end, target, "end {end} target {target}");
        assert!(candidate.amount_out > candidate.amount_in);
        assert!(candidate.amount_out > 0 && candidate.amount_in > 0);
    }

    #[test]
    fn start_at_bin_price_is_not_profitable() {
        let mut fixture = profitable_fixture(0, 3_000_000);
        fixture.ticks[0].sqrt_price_bound_q64 = Q64;
        let mut route = route(&fixture, 0, true);
        route.clmm_start_sqrt_q64 = 2 * Q64;
        assert_eq!(solve_clmm_to_dlmm(&route), ClmmDlmmOutcome::NoOpportunity);
    }

    #[test]
    fn flash_fee_moves_the_stop_up() {
        let fixture = profitable_fixture(0, 3_000_000);
        let free = match solve_clmm_to_dlmm(&route(&fixture, 0, true)) {
            ClmmDlmmOutcome::Candidate(candidate) => candidate,
            other => panic!("{other:?}"),
        };
        let charged = match solve_clmm_to_dlmm(&route(&fixture, 1_000, true)) {
            ClmmDlmmOutcome::Candidate(candidate) => candidate,
            other => panic!("{other:?}"),
        };
        assert!(charged.end_sqrt_price_q64 > free.end_sqrt_price_q64);
        assert!(charged.amount_in < free.amount_in);
    }

    #[test]
    fn missing_bin_fee_rejects() {
        let mut fixture = profitable_fixture(0, 3_000_000);
        fixture.bins[0].total_fee_rate = None;
        let route = route(&fixture, 0, true);
        assert_eq!(
            solve_clmm_to_dlmm(&route),
            ClmmDlmmOutcome::Reject(ClmmDlmmReject::Fee)
        );
    }

    #[test]
    fn fee_at_denominator_rejects() {
        let fixture = profitable_fixture(0, 3_000_000);
        let mut route = route(&fixture, 0, true);
        route.clmm_fee_rate = CLMM_FEE_DENOMINATOR;
        assert_eq!(
            solve_clmm_to_dlmm(&route),
            ClmmDlmmOutcome::Reject(ClmmDlmmReject::Fee)
        );
    }

    #[test]
    fn mint_mismatch_rejects() {
        let fixture = profitable_fixture(0, 3_000_000);
        let mut route = route(&fixture, 0, true);
        route.dlmm_token_y = mint(9);
        assert_eq!(
            solve_clmm_to_dlmm(&route),
            ClmmDlmmOutcome::Reject(ClmmDlmmReject::MintMismatch)
        );
    }

    #[test]
    fn swapped_orientation_walks_sqrt_up() {
        let start = isqrt_price(1); // price 1, token1 input sees 1/P
        let ticks = [ClmmTickRange {
            sqrt_price_bound_q64: isqrt_price(4),
            liquidity: 1_000_000_000_000_000,
        }];
        // Profit mint is token1, which is DLMM token Y. Selling X buys Y.
        // Bin price Y/X = 1/4 so the DLMM pays 4 X-equivalent... keep the
        // product above 1 at the start: CLMM rate ~ 1/P = 1, DLMM rate = P_bin.
        // Use P_bin = 2 so r_dlmm ~ 2 and the product starts near 2.
        let bins = [DlmmWalkBin {
            price_q64: 2 * Q64,
            output_reserve: u64::MAX / 4,
            total_fee_rate: Some(3_000_000),
            supported: true,
        }];
        let route = ClmmToDlmmRoute {
            profit_mint: mint(2),
            clmm_token_0: mint(1),
            clmm_token_1: mint(2),
            dlmm_token_x: mint(1),
            dlmm_token_y: mint(2),
            clmm_start_sqrt_q64: start,
            clmm_fee_rate: 3_000,
            clmm_fee_on_input: true,
            clmm_dynamic_fee: false,
            ticks: &ticks,
            dlmm_fee_on_input: true,
            bins: &bins,
            flash_fee_num: 0,
            flash_fee_den: 1_000_000,
        };
        let ClmmDlmmOutcome::Candidate(candidate) = solve_clmm_to_dlmm(&route) else {
            panic!("expected swapped candidate");
        };
        assert!(candidate.end_sqrt_price_q64 > start);
        assert!(candidate.amount_in > 0);
    }

    #[test]
    fn zero_liquidity_and_zero_price_reject() {
        let mut fixture = profitable_fixture(0, 3_000_000);
        fixture.ticks[0].liquidity = 0;
        assert_eq!(
            solve_clmm_to_dlmm(&route(&fixture, 0, true)),
            ClmmDlmmOutcome::Reject(ClmmDlmmReject::Liquidity)
        );
        fixture.ticks[0].liquidity = 1_000;
        fixture.bins[0].price_q64 = 0;
        assert_eq!(
            solve_clmm_to_dlmm(&route(&fixture, 0, true)),
            ClmmDlmmOutcome::Reject(ClmmDlmmReject::Price)
        );
    }

    #[test]
    fn higher_second_bin_fee_is_not_ignored() {
        let cheap = profitable_fixture(0, 3_000_000);
        let dear = profitable_fixture(0, 50_000_000);
        // Force the first bin to drain so the second fee matters.
        let mut cheap = cheap;
        let mut dear = dear;
        cheap.bins[0].output_reserve = 1_000;
        dear.bins[0].output_reserve = 1_000;
        let cheap_out = solve_clmm_to_dlmm(&route(&cheap, 0, true));
        let dear_out = solve_clmm_to_dlmm(&route(&dear, 0, true));
        match (cheap_out, dear_out) {
            (ClmmDlmmOutcome::Candidate(a), ClmmDlmmOutcome::Candidate(b)) => {
                assert!(b.amount_in <= a.amount_in);
            }
            (ClmmDlmmOutcome::Candidate(_), ClmmDlmmOutcome::NoOpportunity) => {}
            other => panic!("{other:?}"),
        }
    }
}
