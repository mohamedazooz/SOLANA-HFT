//! CLMM exact-input swap walk (instructions/swap.rs `swap_internal`, base
//! input, including the dynamic-fee reference decay and fee-rate cap).

use arb_errors::{ArbError, ArbResult};
use solana_pubkey::Pubkey;

use super::bitmap::ClmmBitmapExtension;
use super::liquidity::{add_delta, ClmmAmountError};
use super::pool_state::{tick_spacing_index_from_tick, ClmmAmmConfig, ClmmPoolState};
use super::swap_step::compute_swap_step;
use super::tick_array::ClmmTickArrayState;
use super::tick_math::{get_sqrt_price_at_tick, get_tick_at_sqrt_price};
use super::traversal::{
    first_initialized_tick_array_start_with_ext, next_initialized_tick_array_start_with_ext_cap,
};
#[cfg(test)]
use super::{EXTENSION_NAV_CAP, MAX_WALK_STEPS};
use super::{FEE_DENOM, MAX_SQRT_PRICE_X64, MAX_TICK, MIN_SQRT_PRICE_X64, MIN_TICK};
// ---------------------------------------------------------------------------
// Swap walk (instructions/swap.rs `swap_internal`, base-input, no dynamic fee)
// ---------------------------------------------------------------------------

/// Typed walk-level failures the adapter maps to `AdapterRejection`s.
#[derive(Debug)]
pub enum ClmmWalkError {
    /// No initialized tick array exists in the swap direction
    /// (on-chain `LiquidityInsufficient`).
    Exhausted,
    /// The walk needs more tick arrays than `max_tick_arrays`.
    ArrayBudgetExceeded,
    /// The walk crosses the default-bitmap boundary but no
    /// `TickArrayBitmapExtension` was supplied.
    MissingExtension,
    /// Any other, non-recoverable error.
    Fatal(ArbError),
}

impl From<ClmmAmountError> for ClmmWalkError {
    fn from(e: ClmmAmountError) -> Self {
        match e {
            ClmmAmountError::MaxTokenOverflow => ClmmWalkError::Fatal(ArbError::Protocol(
                "amount math: target not reachable at u64".into(),
            )),
            ClmmAmountError::Math(e) => ClmmWalkError::Fatal(e),
        }
    }
}

impl From<ClmmWalkError> for ArbError {
    fn from(e: ClmmWalkError) -> Self {
        match e {
            ClmmWalkError::Exhausted => {
                ArbError::Protocol("clmm: no initialized tick array in the swap direction".into())
            }
            ClmmWalkError::ArrayBudgetExceeded => {
                ArbError::Protocol("clmm: tick-array budget exceeded during swap walk".into())
            }
            ClmmWalkError::MissingExtension => ArbError::Protocol(
                "clmm: swap walk requires the tick-array bitmap extension".into(),
            ),
            ClmmWalkError::Fatal(e) => e,
        }
    }
}

/// Cumulative pool-input consumed to reach the next initialized ticks.
///
/// The quote walk fills this only when the caller asks for breakpoints.
/// Amounts are the walk's own consumed input (after the adapter has removed
/// an input transfer fee). They are not a second fee model.
#[derive(Debug, PartialEq, Eq)]
pub struct BoundaryRecord<'a> {
    pub out: &'a mut [u128],
    pub len: usize,
    pub truncated: bool,
}

impl<'a> BoundaryRecord<'a> {
    pub fn into_slice(out: &'a mut [u128]) -> Self {
        out.fill(0);
        Self {
            out,
            len: 0,
            truncated: false,
        }
    }
}

/// Aggregated result of a full base-input walk, per `SwapInternalResult` +
/// `settle_amounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClmmSwapOutcome {
    /// Net token-0 delta of the pool (absorbed when positive).
    pub amount_0: u64,
    /// Net token-1 delta of the pool.
    pub amount_1: u64,
    /// Total AMM trade fee (lp + protocol + fund) on the fee-side token.
    pub trade_fee: u64,
    pub protocol_fee: u64,
    pub fund_fee: u64,
    /// Pool sqrt price (Q64.64) after the walk.
    pub sqrt_price_end_x64: u128,
    /// Tick-array start indices consumed by the walk, in order.
    pub tick_array_starts: Vec<i32>,
    /// First initialized tick selected by the swap walk.
    pub next_initialized_tick: Option<i32>,
}

/// Everything the walk needs beyond the decoded pool state. `load_tick_array`
/// is supplied by the adapter (it reads from the snapshot view, never RPC).
pub struct ClmmSwapContext<'a> {
    pub pool: &'a ClmmPoolState,
    pub pool_key: &'a Pubkey,
    pub config: ClmmAmmConfig,
    pub extension: Option<&'a ClmmBitmapExtension>,
    pub load_tick_array: &'a mut dyn FnMut(i32) -> ArbResult<ClmmTickArrayState>,
    pub max_tick_arrays: usize,
    /// Snapshot Clock unix_timestamp; dynamic-fee reference updates are time-dependent.
    pub unix_timestamp: i64,
    /// Depth-profiling mode: direction exhaustion and tick-array budget
    /// exhaustion end the walk and return the partial result instead of
    /// failing (the walk then measures absorbable depth with the accounts
    /// actually available).
    pub depth_mode: bool,
    /// When set, record the cumulative input that reaches each initialized tick
    /// into the caller buffer, stopping if the buffer overflows. Quote callers
    /// leave this `None`. A limit-order tick ends the recording without failing
    /// the walk, so ticks already crossed remain usable breakpoints.
    pub boundaries: Option<BoundaryRecord<'a>>,
}

/// Load a tick array through the context and verify pool ownership and the
/// requested start index.
fn load_tick_array_checked(
    ctx: &mut ClmmSwapContext,
    start: i32,
) -> Result<ClmmTickArrayState, ClmmWalkError> {
    let array = (ctx.load_tick_array)(start).map_err(ClmmWalkError::Fatal)?;
    if array.pool_id != *ctx.pool_key {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: tick array not owned by the pool".into(),
        )));
    }
    if array.start_tick_index != start {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: tick array start index mismatch".into(),
        )));
    }
    Ok(array)
}

/// One fee-split round (`SwapState::spilt_fees`): protocol and fund take
/// floor shares; the remainder goes to lp while `liquidity > 0`, else folds
/// into the protocol fee.
pub(super) fn split_fees(
    fee: u64,
    protocol_rate: u32,
    fund_rate: u32,
    liquidity: u128,
    protocol_fee: &mut u64,
    fund_fee: &mut u64,
    lp_fee: &mut u64,
) -> ArbResult<()> {
    let denom = u128::from(FEE_DENOM);
    let fee_u = u128::from(fee);
    let protocol_delta = if protocol_rate > 0 {
        u64::try_from(fee_u * u128::from(protocol_rate) / denom)
            .map_err(|_| ArbError::Protocol("fee split overflow".into()))?
    } else {
        0
    };
    let fund_delta = if fund_rate > 0 {
        u64::try_from(fee_u * u128::from(fund_rate) / denom)
            .map_err(|_| ArbError::Protocol("fee split overflow".into()))?
    } else {
        0
    };
    *protocol_fee = protocol_fee
        .checked_add(protocol_delta)
        .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    *fund_fee = fund_fee
        .checked_add(fund_delta)
        .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    let remaining = fee
        .checked_sub(protocol_delta)
        .and_then(|v| v.checked_sub(fund_delta))
        .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    if liquidity > 0 {
        *lp_fee = lp_fee
            .checked_add(remaining)
            .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    } else {
        *protocol_fee = protocol_fee
            .checked_add(remaining)
            .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    }
    Ok(())
}

/// `pool_state.next_initialized_tick_array_start_index`: default bitmap
/// first, then extension bitmaps for `tick_spacing < 15`. `Ok(None)` means
/// the direction is exhausted within the bitmap range.
fn next_tick_array_start(
    ctx: &ClmmSwapContext,
    last_tick_array_start_index: i32,
    zero_for_one: bool,
    extension_nav_cap: usize,
) -> Result<Option<i32>, ClmmWalkError> {
    next_initialized_tick_array_start_with_ext_cap(
        ctx.pool.tick_array_bitmap,
        ctx.pool.tick_spacing,
        ctx.extension,
        last_tick_array_start_index,
        zero_for_one,
        extension_nav_cap,
    )
    .map_err(|error| match error {
        ArbError::Protocol(message) if message.contains("bitmap extension") => {
            ClmmWalkError::MissingExtension
        }
        other => ClmmWalkError::Fatal(other),
    })
}

fn first_tick_array(
    ctx: &ClmmSwapContext,
    zero_for_one: bool,
    extension_nav_cap: usize,
) -> Result<(bool, i32), ClmmWalkError> {
    let (initialized, start_index) =
        first_initialized_tick_array_start_with_ext(ctx.pool, ctx.extension)
            .map_err(ClmmWalkError::Fatal)?;
    if initialized {
        return Ok((true, start_index));
    }
    let next_start = next_tick_array_start(
        ctx,
        ClmmTickArrayState::get_array_start_index(ctx.pool.tick_current, ctx.pool.tick_spacing),
        zero_for_one,
        extension_nav_cap,
    )?
    .ok_or(ClmmWalkError::Exhausted)?;
    Ok((false, next_start))
}

#[cfg(test)]
pub fn clmm_swap_exact_base_input(
    ctx: &mut ClmmSwapContext,
    amount_specified: u64,
    sqrt_price_limit_x64: u128,
    zero_for_one: bool,
) -> Result<ClmmSwapOutcome, ClmmWalkError> {
    clmm_swap_exact_base_input_with_limits(
        ctx,
        amount_specified,
        sqrt_price_limit_x64,
        zero_for_one,
        MAX_WALK_STEPS,
        EXTENSION_NAV_CAP,
    )
}

pub fn clmm_swap_exact_base_input_with_limits(
    ctx: &mut ClmmSwapContext,
    amount_specified: u64,
    sqrt_price_limit_x64: u128,
    zero_for_one: bool,
    max_walk_steps: usize,
    extension_nav_cap: usize,
) -> Result<ClmmSwapOutcome, ClmmWalkError> {
    let pool = ctx.pool;
    if amount_specified == 0 {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: zero amount specified".into(),
        )));
    }
    if !pool.swap_enabled() {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: pool swap disabled".into(),
        )));
    }
    if zero_for_one {
        if sqrt_price_limit_x64 >= pool.sqrt_price_x64 || sqrt_price_limit_x64 <= MIN_SQRT_PRICE_X64
        {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: sqrt price limit overflow".into(),
            )));
        }
    } else if sqrt_price_limit_x64 <= pool.sqrt_price_x64
        || sqrt_price_limit_x64 >= MAX_SQRT_PRICE_X64
    {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: sqrt price limit overflow".into(),
        )));
    }

    let spacing = pool.tick_spacing;
    let fee_on_input = pool
        .is_fee_on_input(zero_for_one)
        .map_err(ClmmWalkError::Fatal)?;
    let trade_fee_rate = ctx.config.trade_fee_rate;
    let protocol_rate = ctx.config.protocol_fee_rate;
    let fund_rate = ctx.config.fund_fee_rate;

    let (mut first_contains_pool_tick, first_start) =
        first_tick_array(ctx, zero_for_one, extension_nav_cap)?;
    let mut current_start = first_start;
    let mut tick_array = load_tick_array_checked(ctx, first_start)?;
    let mut tick_array_starts = vec![first_start];
    let mut first_next_initialized_tick = None;

    let mut remaining: u64 = amount_specified;
    let mut calculated: u64 = 0;
    let mut sqrt: u128 = pool.sqrt_price_x64;
    let mut tick: i32 = pool.tick_current;
    let mut liquidity: u128 = pool.liquidity;
    let mut lp_fee: u64 = 0;
    let mut protocol_fee: u64 = 0;
    let mut fund_fee: u64 = 0;
    let mut steps: usize = 0;

    // Raydium constructs SwapState once before the main swap loop. Keep both
    // dynamic-fee state and its spacing index for the entire swap; resetting
    // them at each initialized tick incorrectly re-applies the time-window
    // reference update and loses volatility accumulated while crossing ticks.
    let mut dynamic_fee = pool.dynamic_fee_info;
    let mut tick_spacing_index = tick_spacing_index_from_tick(pool.tick_current, spacing);
    if let Some(info) = dynamic_fee.as_mut() {
        info.update_reference(tick_spacing_index, ctx.unix_timestamp)
            .map_err(ClmmWalkError::Fatal)?;
    }

    'walk: loop {
        steps += 1;
        if steps > max_walk_steps {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: swap walk step bound exceeded".into(),
            )));
        }
        if remaining == 0 || sqrt == sqrt_price_limit_x64 {
            break 'walk;
        }

        let next_initialized_tick = if let Some(t) =
            tick_array.next_initialized_tick(tick, spacing, zero_for_one)
        {
            t
        } else if !first_contains_pool_tick {
            first_contains_pool_tick = true;
            tick_array
                .first_initialized_tick(zero_for_one)
                .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: first tick array has no initialized tick".into(),
                )))?
        } else {
            let next_start =
                match next_tick_array_start(ctx, current_start, zero_for_one, extension_nav_cap) {
                    Ok(Some(start)) => start,
                    Ok(None) => {
                        if ctx.depth_mode {
                            break 'walk;
                        }
                        return Err(ClmmWalkError::Exhausted);
                    }
                    Err(ClmmWalkError::MissingExtension) if ctx.depth_mode => break 'walk,
                    Err(ClmmWalkError::Fatal(ArbError::Protocol(message)))
                        if ctx.depth_mode && message.contains("bitmap extension") =>
                    {
                        break 'walk
                    }
                    Err(e) => return Err(e),
                };
            if tick_array_starts.len() >= ctx.max_tick_arrays {
                if ctx.depth_mode {
                    break 'walk;
                }
                return Err(ClmmWalkError::ArrayBudgetExceeded);
            }
            tick_array = match load_tick_array_checked(ctx, next_start) {
                Ok(array) => array,
                Err(ClmmWalkError::Fatal(ArbError::Snapshot(
                    arb_types::SnapshotRejection::Missing { .. },
                ))) if ctx.depth_mode => break 'walk,
                Err(error) => return Err(error),
            };
            tick_array_starts.push(next_start);
            current_start = next_start;
            tick_array
                .first_initialized_tick(zero_for_one)
                .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: advanced tick array has no initialized tick".into(),
                )))?
        };
        if first_next_initialized_tick.is_none() {
            first_next_initialized_tick = Some(next_initialized_tick.tick);
        }

        if !next_initialized_tick.is_initialized() {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: next tick not initialized".into(),
            )));
        }

        let tick_next = next_initialized_tick.tick.clamp(MIN_TICK, MAX_TICK);
        let sqrt_price_next_tick =
            get_sqrt_price_at_tick(tick_next).map_err(ClmmWalkError::Fatal)?;
        let target = if (zero_for_one && sqrt_price_next_tick < sqrt_price_limit_x64)
            || (!zero_for_one && sqrt_price_next_tick > sqrt_price_limit_x64)
        {
            sqrt_price_limit_x64
        } else {
            sqrt_price_next_tick
        };

        if zero_for_one {
            if tick < tick_next || sqrt < sqrt_price_next_tick || sqrt < target {
                return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: swap direction invariant violated (zero_for_one)".into(),
                )));
            }
        } else if tick_next <= tick || sqrt_price_next_tick < sqrt || target < sqrt {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: swap direction invariant violated (one_for_zero)".into(),
            )));
        }

        // Raydium's dynamic-fee path may split one initialized-tick interval
        // into multiple tick-spacing-bounded steps, recalculating fee each time.
        loop {
            let (fee_rate, bounded_price, bounded_tick, skipped_spacing) = if let Some(info) =
                dynamic_fee.as_mut()
            {
                info.update_accumulator(tick_spacing_index)
                    .map_err(ClmmWalkError::Fatal)?;
                let fee_rate = info
                    .fee_rate(spacing, trade_fee_rate)
                    .map_err(ClmmWalkError::Fatal)?;
                if liquidity == 0 || info.volatility_accumulator == info.max_volatility_accumulator
                {
                    (fee_rate, target, None, true)
                } else {
                    let spacing_i32 = i32::from(spacing);
                    let raw_boundary = if zero_for_one {
                        tick_spacing_index.saturating_mul(spacing_i32)
                    } else {
                        tick_spacing_index
                            .saturating_add(1)
                            .saturating_mul(spacing_i32)
                    };
                    let boundary_tick = raw_boundary.clamp(MIN_TICK, MAX_TICK);
                    let boundary_sqrt =
                        get_sqrt_price_at_tick(boundary_tick).map_err(ClmmWalkError::Fatal)?;
                    if (zero_for_one && target > boundary_sqrt)
                        || (!zero_for_one && target < boundary_sqrt)
                    {
                        (fee_rate, target, None, false)
                    } else {
                        (fee_rate, boundary_sqrt, Some(boundary_tick), false)
                    }
                }
            } else {
                (trade_fee_rate, target, None, true)
            };

            let previous_sqrt = sqrt;
            let step = compute_swap_step(
                sqrt,
                bounded_price,
                liquidity,
                remaining,
                fee_rate,
                zero_for_one,
                fee_on_input,
            )?;

            let consumed = if fee_on_input {
                step.amount_in
                    .checked_add(step.fee_amount)
                    .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: step consumption overflow".into(),
                    )))?
            } else {
                step.amount_in
            };
            remaining =
                remaining
                    .checked_sub(consumed)
                    .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: step consumed more than remaining".into(),
                    )))?;
            calculated = calculated
                .checked_add(step.amount_out)
                .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: output accumulation overflow".into(),
                )))?;
            split_fees(
                step.fee_amount,
                protocol_rate,
                fund_rate,
                liquidity,
                &mut protocol_fee,
                &mut fund_fee,
                &mut lp_fee,
            )
            .map_err(ClmmWalkError::Fatal)?;

            if step.sqrt_price_next_x64 == sqrt_price_next_tick {
                // The amount consumed so far is the gross pool input that
                // reaches this initialized tick, including every dynamic-fee
                // substep inside the same tick interval.
                let mut stop_for_boundaries = false;
                if ctx.boundaries.is_some() {
                    let consumed = amount_specified.checked_sub(remaining);
                    if let (Some(consumed), Some(boundaries)) = (consumed, ctx.boundaries.as_mut())
                    {
                        if consumed > 0 {
                            let cumulative = u128::from(consumed);
                            let grows = boundaries.len == 0
                                || cumulative > boundaries.out[boundaries.len - 1];
                            if grows {
                                if boundaries.len < boundaries.out.len() {
                                    boundaries.out[boundaries.len] = cumulative;
                                    boundaries.len += 1;
                                } else {
                                    boundaries.truncated = true;
                                    stop_for_boundaries = true;
                                }
                            }
                        }
                        if next_initialized_tick.has_limit_orders() {
                            stop_for_boundaries = true;
                        }
                    }
                }
                if stop_for_boundaries {
                    break 'walk;
                }
                // Crossed the initialized tick. Limit-order ticks remain
                // unsupported and are rejected conservatively.
                if next_initialized_tick.has_limit_orders() {
                    return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: tick with limit orders crossed".into(),
                    )));
                }
                if next_initialized_tick.has_liquidity() {
                    let mut net = next_initialized_tick.liquidity_net;
                    if zero_for_one {
                        net = net
                            .checked_neg()
                            .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                                "clmm: liquidity_net negation overflow".into(),
                            )))?;
                    }
                    liquidity = add_delta(liquidity, net).map_err(ClmmWalkError::Fatal)?;
                }
                tick = if zero_for_one {
                    tick_next - 1
                } else {
                    tick_next
                };
            } else if previous_sqrt != step.sqrt_price_next_x64 {
                tick = if let Some(boundary) = bounded_tick {
                    if step.sqrt_price_next_x64 == bounded_price {
                        boundary
                    } else {
                        get_tick_at_sqrt_price(step.sqrt_price_next_x64)
                            .map_err(ClmmWalkError::Fatal)?
                    }
                } else {
                    get_tick_at_sqrt_price(step.sqrt_price_next_x64)
                        .map_err(ClmmWalkError::Fatal)?
                };
            }
            sqrt = step.sqrt_price_next_x64;

            if let Some(info) = dynamic_fee.as_mut() {
                if skipped_spacing {
                    let tick_index = if sqrt == sqrt_price_next_tick {
                        tick_next
                    } else {
                        tick
                    };
                    tick_spacing_index = tick_spacing_index_from_tick(tick_index, spacing);
                    if !zero_for_one && tick_index % i32::from(spacing) == 0 {
                        tick_spacing_index = tick_spacing_index.saturating_sub(1);
                    }
                    if info.volatility_accumulator != info.max_volatility_accumulator {
                        info.update_accumulator(tick_spacing_index)
                            .map_err(ClmmWalkError::Fatal)?;
                    }
                }
                tick_spacing_index =
                    tick_spacing_index.saturating_add(if zero_for_one { -1 } else { 1 });
            }

            if remaining == 0 || sqrt == target {
                break;
            }
            if previous_sqrt == sqrt && bounded_tick.is_none() {
                return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: dynamic-fee walk made no price progress".into(),
                )));
            }
            steps += 1;
            if steps > max_walk_steps {
                return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: dynamic-fee inner walk step bound exceeded".into(),
                )));
            }
        }
    }

    let consumed = amount_specified
        .checked_sub(remaining)
        .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: settle underflow".into(),
        )))?;
    let (amount_0, amount_1) = if zero_for_one {
        (consumed, calculated)
    } else {
        (calculated, consumed)
    };
    let trade_fee = lp_fee
        .checked_add(protocol_fee)
        .and_then(|v| v.checked_add(fund_fee))
        .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: trade fee accumulation overflow".into(),
        )))?;
    Ok(ClmmSwapOutcome {
        amount_0,
        amount_1,
        trade_fee,
        protocol_fee,
        fund_fee,
        sqrt_price_end_x64: sqrt,
        tick_array_starts,
        next_initialized_tick: first_next_initialized_tick,
    })
}

// ---------------------------------------------------------------------------
// Tests (vectors taken from the on-chain test suites of raydium-clmm @ 6d7a0f82d2f293c553c69aaf943377367c6c4cc6)
// ---------------------------------------------------------------------------
