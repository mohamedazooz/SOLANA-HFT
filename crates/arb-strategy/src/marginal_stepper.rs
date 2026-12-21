//! Allocation-free marginal stepper for one linear leg followed by one
//! hyperbolic leg.
//!
//! Segment rates already include each venue's fee. DLMM keeps its
//! `1_000_000_000` precision and CLMM keeps `1_000_000`; this walk does not
//! invent a shared fee denominator, and it does not read bin or sqrt-price
//! fields. The crossing inside the active pair is
//! `Y* = Y_tick + R * (sqrt(p_bin * p_tick / slope) - 1)`.
//! Admission of the resulting loan stays with `quote_exact_in`.

use arb_math::{sqrt_ratio_q256, U1024, U512};
use arb_protocol_interface::{AnalyticCurveSegment, DexAdapter};
use arb_types::{SnapshotView, SwapForY};
use core::cmp::Ordering;
use solana_pubkey::Pubkey;

#[cfg(test)]
use std::cell::Cell;

/// Successful stack solve. The amount is a continuous-model candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarginalSolved {
    pub loan_amount: u64,
    pub modeled_gross_profit_raw: i128,
    pub modeled_net_profit_raw: i128,
    pub curve_segments: usize,
    pub continuous_model_maximum_proven: bool,
}

#[cfg(test)]
thread_local! {
    static FAST_PATH_HITS: Cell<u32> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn fast_path_hits() -> u32 {
    FAST_PATH_HITS.with(Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_fast_path_hits() {
    FAST_PATH_HITS.with(|hits| hits.set(0));
}

#[derive(Clone, Copy)]
struct XValue {
    floor: u128,
    exact: bool,
}

enum YStar {
    /// `sqrt(p_bin * p_tick / slope) < 1`, so the target is before the tick.
    BeforeTick,
    At {
        num: U1024,
        reserve_den: u128,
    },
}

enum Walk {
    Cross(XValue),
    /// Coverage ends while the marginal product is still above the slope.
    HotTail,
    Miss,
}

#[derive(Clone, Copy)]
struct SlopeCtx<'a> {
    linear: &'a [AnalyticCurveSegment],
    hyperbolic: &'a [AnalyticCurveSegment],
    slope_num: u128,
    slope_den: u128,
    min_loan: u64,
    max_loan: u64,
    fixed_cost: u128,
    fee_num: u128,
    fee_den: u128,
    fee_min: u128,
    profiles_complete: bool,
}

/// Inputs for one advisory marginal hint. The amount is not an admission quote.
pub(crate) struct MarginalHintHops<'a> {
    pub dex: &'a dyn DexAdapter,
    pub view: &'a SnapshotView,
    pub pool_a: &'a Pubkey,
    pub swap_a: SwapForY,
    pub pool_b: &'a Pubkey,
    pub swap_b: SwapForY,
    pub min_loan: u64,
    pub max_loan: u64,
    pub flash_fee: (u64, u64),
    pub flash_fee_minimum: u64,
    pub margin_bps: u16,
}

/// Loan hint for two hops. `None` when the shape, fees, or coverage cannot
/// certify a crossing. The amount is still only a candidate for `quote_exact_in`.
pub(crate) fn hint_loan_for_hops(request: MarginalHintHops<'_>) -> Option<u64> {
    if request.margin_bps != 0 {
        return None;
    }
    let first = request
        .dex
        .analytic_curve_profile(request.pool_a, request.view, request.swap_a)?;
    let second =
        request
            .dex
            .analytic_curve_profile(request.pool_b, request.view, request.swap_b)?;
    if !first.monotone_concave
        || !second.monotone_concave
        || !first.segments.iter().all(is_linear)
        || !second.segments.iter().all(is_hyperbolic)
    {
        return None;
    }
    let solved = solve_dlmm_clmm_route(RouteSolve {
        linear: &first.segments,
        hyperbolic: &second.segments,
        min_loan: request.min_loan,
        max_loan: request.max_loan,
        fixed_external_cost_raw: 0,
        flash_fee_num: request.flash_fee.0,
        flash_fee_den: request.flash_fee.1,
        flash_fee_minimum: request.flash_fee_minimum,
        profiles_complete: first.complete && second.complete,
    })?;
    Some(solved.loan_amount)
}

/// Segment slices and fee inputs for one linear-then-hyperbolic solve.
pub(crate) struct RouteSolve<'a> {
    pub linear: &'a [AnalyticCurveSegment],
    pub hyperbolic: &'a [AnalyticCurveSegment],
    pub min_loan: u64,
    pub max_loan: u64,
    pub fixed_external_cost_raw: u128,
    pub flash_fee_num: u64,
    pub flash_fee_den: u64,
    pub flash_fee_minimum: u64,
    pub profiles_complete: bool,
}

/// Solve a DLMM-linear then CLMM-hyperbolic route.
///
/// `None` means the caller must use the rational solver: the shape does not
/// match, arithmetic overflowed, profit is not positive, or an incomplete
/// ladder is still marginally profitable past its coverage.
pub(crate) fn solve_dlmm_clmm_route(request: RouteSolve<'_>) -> Option<MarginalSolved> {
    let RouteSolve {
        linear,
        hyperbolic,
        min_loan,
        max_loan,
        fixed_external_cost_raw,
        flash_fee_num,
        flash_fee_den,
        flash_fee_minimum,
        profiles_complete,
    } = request;
    if min_loan == 0 || min_loan > max_loan || flash_fee_den == 0 {
        return None;
    }
    if !linear.iter().all(is_linear) || !hyperbolic.iter().all(is_hyperbolic) {
        return None;
    }
    let fee_num = u128::from(flash_fee_num);
    let fee_den = u128::from(flash_fee_den);
    let fee_min = u128::from(flash_fee_minimum);
    let curve_segments = linear.len().saturating_add(hyperbolic.len());
    let base = SlopeCtx {
        linear,
        hyperbolic,
        slope_num: 1,
        slope_den: 1,
        min_loan,
        max_loan,
        fixed_cost: fixed_external_cost_raw,
        fee_num,
        fee_den,
        fee_min,
        profiles_complete,
    };
    let solved = if fee_num == 0 || fee_min == 0 {
        let (slope_num, slope_den) = if fee_num == 0 {
            (1, 1)
        } else {
            (fee_den.checked_add(fee_num)?, fee_den)
        };
        match solve_slope(&SlopeCtx {
            slope_num,
            slope_den,
            ..base
        }) {
            Walk::Cross(value) => select_amount(
                &SlopeCtx {
                    slope_num,
                    slope_den,
                    ..base
                },
                value,
            )?,
            Walk::HotTail | Walk::Miss => return None,
        }
    } else {
        let slope_num = fee_den.checked_add(fee_num)?;
        let (fixed_window, prop_window) =
            fee_windows(min_loan, max_loan, fee_min, fee_num, fee_den)?;
        let fixed = solve_window(&base, fixed_window, 1, 1);
        let prop = solve_window(&base, prop_window, slope_num, fee_den);
        match (fixed, prop) {
            (Walk::HotTail, _) | (_, Walk::HotTail) => return None,
            (Walk::Cross(left), Walk::Cross(right)) => {
                let left = select_amount(
                    &SlopeCtx {
                        slope_num: 1,
                        slope_den: 1,
                        min_loan: fixed_window.map(|window| window.0).unwrap_or(base.min_loan),
                        max_loan: fixed_window.map(|window| window.1).unwrap_or(base.max_loan),
                        ..base
                    },
                    left,
                );
                let right = select_amount(
                    &SlopeCtx {
                        slope_num,
                        slope_den: fee_den,
                        min_loan: prop_window.map(|window| window.0).unwrap_or(base.min_loan),
                        max_loan: prop_window.map(|window| window.1).unwrap_or(base.max_loan),
                        ..base
                    },
                    right,
                );
                match (left, right) {
                    (Some(left), Some(right)) => better(left, right),
                    (Some(solved), None) | (None, Some(solved)) => solved,
                    (None, None) => return None,
                }
            }
            (Walk::Cross(value), _) => select_amount(
                &SlopeCtx {
                    slope_num: 1,
                    slope_den: 1,
                    min_loan: fixed_window.map(|window| window.0).unwrap_or(base.min_loan),
                    max_loan: fixed_window.map(|window| window.1).unwrap_or(base.max_loan),
                    ..base
                },
                value,
            )?,
            (_, Walk::Cross(value)) => select_amount(
                &SlopeCtx {
                    slope_num,
                    slope_den: fee_den,
                    min_loan: prop_window.map(|window| window.0).unwrap_or(base.min_loan),
                    max_loan: prop_window.map(|window| window.1).unwrap_or(base.max_loan),
                    ..base
                },
                value,
            )?,
            _ => return None,
        }
    };
    if solved.curve_segments != curve_segments {
        return None;
    }
    #[cfg(test)]
    FAST_PATH_HITS.with(|hits| hits.set(hits.get().saturating_add(1)));
    Some(solved)
}

fn solve_window(
    base: &SlopeCtx<'_>,
    window: Option<(u64, u64)>,
    slope_num: u128,
    slope_den: u128,
) -> Walk {
    let Some((min_loan, max_loan)) = window else {
        return Walk::Miss;
    };
    solve_slope(&SlopeCtx {
        slope_num,
        slope_den,
        min_loan,
        max_loan,
        ..*base
    })
}

fn better(left: MarginalSolved, right: MarginalSolved) -> MarginalSolved {
    let right_wins = right.modeled_net_profit_raw > left.modeled_net_profit_raw
        || (right.modeled_net_profit_raw == left.modeled_net_profit_raw
            && right.loan_amount < left.loan_amount);
    if right_wins {
        right
    } else {
        left
    }
}

type LoanWindow = Option<(u64, u64)>;
type FeeWindows = (LoanWindow, LoanWindow);

/// Fixed-fee loans are strictly below `minimum / rate`. Proportional loans are
/// at and above that threshold.
fn fee_windows(
    min_loan: u64,
    max_loan: u64,
    fee_min: u128,
    fee_num: u128,
    fee_den: u128,
) -> Option<FeeWindows> {
    let threshold_num = fee_min.checked_mul(fee_den)?;
    let threshold_den = fee_num;
    if threshold_den == 0 || threshold_num == 0 {
        return None;
    }
    let fixed_max = (threshold_num - 1) / threshold_den;
    let prop_min = threshold_num.checked_add(threshold_den - 1)? / threshold_den;
    let fixed = window_intersect(min_loan, max_loan, 0, fixed_max)?;
    let prop = window_intersect(min_loan, max_loan, prop_min, u128::from(u64::MAX))?;
    Some((fixed, prop))
}

fn window_intersect(
    min_loan: u64,
    max_loan: u64,
    low: u128,
    high: u128,
) -> Option<Option<(u64, u64)>> {
    let low = low.max(u128::from(min_loan));
    let high = high.min(u128::from(max_loan));
    if low > high {
        return Some(None);
    }
    let low = u64::try_from(low).ok()?;
    let high = u64::try_from(high).ok()?;
    if low == 0 {
        return None;
    }
    Some(Some((low, high)))
}

fn solve_slope(ctx: &SlopeCtx<'_>) -> Walk {
    if ctx.slope_num == 0 || ctx.slope_den == 0 || ctx.fee_den == 0 {
        return Walk::Miss;
    }
    if ctx.linear.is_empty() || ctx.hyperbolic.is_empty() {
        return Walk::Miss;
    }
    let mut bin_idx = 0usize;
    let mut tick_idx = 0usize;
    let mut marginal_open = false;
    let mut covered = XValue {
        floor: 0,
        exact: true,
    };

    while bin_idx < ctx.linear.len() && tick_idx < ctx.hyperbolic.len() {
        let bin = &ctx.linear[bin_idx];
        let tick = &ctx.hyperbolic[tick_idx];
        if !pair_coeffs_ok(bin, tick) {
            return Walk::Miss;
        }
        let Some(tick_end) = tick.input_start.checked_add(tick.input_capacity) else {
            return Walk::Miss;
        };
        let Some(bin_vs_tick_start) = cmp_bin_end_to_u128(bin, tick.input_start) else {
            return Walk::Miss;
        };
        if bin_vs_tick_start != Ordering::Greater {
            bin_idx += 1;
            continue;
        }
        if tick_end <= bin.output_start {
            tick_idx += 1;
            continue;
        }

        let Some(sqrt_q) = pair_sqrt(bin, tick, ctx.slope_num, ctx.slope_den) else {
            return Walk::Miss;
        };
        let Some(y_star) = target_y(tick, sqrt_q) else {
            return Walk::Miss;
        };
        let overlap_lo = bin.output_start.max(tick.input_start);
        if y_star_le_u128(&y_star, overlap_lo) {
            let x = if tick.input_start <= bin.output_start {
                XValue {
                    floor: bin.input_start,
                    exact: true,
                }
            } else {
                let Some(x) = x_at_output(bin, tick.input_start) else {
                    return Walk::Miss;
                };
                x
            };
            return Walk::Cross(x);
        }

        let Some(star_vs_bin_end) = cmp_y_star_to_bin_end(&y_star, bin) else {
            return Walk::Miss;
        };
        let Some(star_vs_tick_end) = cmp_y_star_to_u128(&y_star, tick_end) else {
            return Walk::Miss;
        };
        let bin_ends_first = match cmp_bin_end_to_u128(bin, tick_end) {
            Some(Ordering::Greater) => false,
            Some(_) => true,
            None => return Walk::Miss,
        };
        let past_overlap = if bin_ends_first {
            star_vs_bin_end == Ordering::Greater
        } else {
            star_vs_tick_end == Ordering::Greater
        };
        if past_overlap {
            if bin_ends_first {
                let Some(end) = bin.input_start.checked_add(bin.input_capacity) else {
                    return Walk::Miss;
                };
                covered = XValue {
                    floor: end,
                    exact: true,
                };
                bin_idx += 1;
            } else {
                let Some(x) = x_at_output(bin, tick_end) else {
                    return Walk::Miss;
                };
                covered = x;
                tick_idx += 1;
            }
            marginal_open = true;
            continue;
        }

        let Some(x) = x_star(bin, tick, sqrt_q) else {
            return Walk::Miss;
        };
        return Walk::Cross(x);
    }

    if !marginal_open {
        return Walk::Miss;
    }
    if covered.floor >= u128::from(ctx.max_loan) {
        return Walk::Cross(XValue {
            floor: u128::from(ctx.max_loan),
            exact: true,
        });
    }
    if ctx.profiles_complete {
        return Walk::Cross(covered);
    }
    Walk::HotTail
}

fn select_amount(ctx: &SlopeCtx<'_>, value: XValue) -> Option<MarginalSolved> {
    let ceil = if value.exact {
        value.floor
    } else {
        value.floor.checked_add(1)?
    };
    let mut best: Option<MarginalSolved> = None;
    consider(ctx, value.floor, &mut best);
    if ceil != value.floor {
        consider(ctx, ceil, &mut best);
    }
    if best.is_none() {
        let clipped = if value.floor < u128::from(ctx.min_loan) {
            u128::from(ctx.min_loan)
        } else {
            u128::from(ctx.max_loan)
        };
        consider(ctx, clipped, &mut best);
    }
    best
}

fn consider(ctx: &SlopeCtx<'_>, amount: u128, best: &mut Option<MarginalSolved>) {
    let Ok(amount) = u64::try_from(amount) else {
        return;
    };
    if amount < ctx.min_loan || amount > ctx.max_loan {
        return;
    }
    let Some(solved) = quote_model(ctx, amount) else {
        return;
    };
    if solved.modeled_net_profit_raw <= 0 {
        return;
    }
    let replace = best.as_ref().is_none_or(|old| {
        solved.modeled_net_profit_raw > old.modeled_net_profit_raw
            || (solved.modeled_net_profit_raw == old.modeled_net_profit_raw
                && solved.loan_amount < old.loan_amount)
    });
    if replace {
        *best = Some(solved);
    }
}

fn quote_model(ctx: &SlopeCtx<'_>, amount: u64) -> Option<MarginalSolved> {
    let (gross, net) = modeled_profit(ctx, amount)?;
    Some(MarginalSolved {
        loan_amount: amount,
        modeled_gross_profit_raw: gross,
        modeled_net_profit_raw: net,
        curve_segments: ctx.linear.len().saturating_add(ctx.hyperbolic.len()),
        continuous_model_maximum_proven: true,
    })
}

fn modeled_profit(ctx: &SlopeCtx<'_>, amount: u64) -> Option<(i128, i128)> {
    let bin = find_linear(ctx.linear, amount)?;
    let dx = u128::from(amount).checked_sub(bin.input_start)?;
    let y_num = U1024::from_u128(bin.output_start)
        .checked_mul_u128(bin.marginal_rate_den)?
        .checked_add(U1024::from_u128(bin.marginal_rate_num).checked_mul_u128(dx)?)?;
    let y_den = bin.marginal_rate_den;
    let tick = find_hyperbolic(ctx.hyperbolic, &y_num, y_den)?;
    let consumed = U1024::from_u128(tick.input_start).checked_mul_u128(y_den)?;
    if y_num < consumed {
        return None;
    }
    let u_num = y_num.checked_sub(consumed)?;
    let u_den = y_den;
    let reserve_num = tick.virtual_input_reserve_num;
    let reserve_den = tick.virtual_input_reserve_den;
    let inner = U1024::from_u128(reserve_num)
        .checked_mul_u128(u_den)?
        .checked_add(u_num.checked_mul_u128(reserve_den)?)?;
    let frac_den = inner.checked_mul_u128(tick.marginal_rate_den)?;
    let frac_num = u_num
        .checked_mul_u128(tick.marginal_rate_num)?
        .checked_mul_u128(reserve_num)?;
    let z_num = frac_den
        .checked_mul_u128(tick.output_start)?
        .checked_add(frac_num)?;
    let gross = floor_gross(ctx, amount, &z_num, &frac_den)?;
    let fixed = i128::try_from(ctx.fixed_cost).ok()?;
    let net = gross.checked_sub(fixed)?;
    Some((gross, net))
}

fn floor_gross(ctx: &SlopeCtx<'_>, amount: u64, z_num: &U1024, z_den: &U1024) -> Option<i128> {
    let amount = u128::from(amount);
    if ctx.fee_num == 0 && ctx.fee_min == 0 {
        return floor_sub(z_num, z_den, amount, 1);
    }
    let proportional = amount.checked_mul(ctx.fee_num)? >= ctx.fee_min.checked_mul(ctx.fee_den)?;
    if proportional {
        let slope = ctx.fee_den.checked_add(ctx.fee_num)?;
        floor_proportional(z_num, z_den, amount, ctx.fee_den, slope)
    } else {
        floor_fixed_fee(z_num, z_den, amount, ctx.fee_min)
    }
}

fn floor_proportional(
    z_num: &U1024,
    z_den: &U1024,
    amount: u128,
    fee_den: u128,
    slope: u128,
) -> Option<i128> {
    let left = z_num.checked_mul_u128(fee_den)?;
    let right = z_den.checked_mul_u128(amount)?.checked_mul_u128(slope)?;
    let den = z_den.checked_mul_u128(fee_den)?;
    floor_diff(&left, &right, &den)
}

fn floor_fixed_fee(z_num: &U1024, z_den: &U1024, amount: u128, minimum: u128) -> Option<i128> {
    let consumed = amount.checked_add(minimum)?;
    floor_sub(z_num, z_den, consumed, 1)
}

fn floor_sub(z_num: &U1024, z_den: &U1024, amount: u128, scale: u128) -> Option<i128> {
    let right = z_den.checked_mul_u128(amount)?.checked_mul_u128(scale)?;
    let left = z_num.checked_mul_u128(scale)?;
    let den = z_den.checked_mul_u128(scale)?;
    floor_diff(&left, &right, &den)
}

fn floor_diff(left: &U1024, right: &U1024, den: &U1024) -> Option<i128> {
    let den = den.try_to_u512()?;
    if den.is_zero() {
        return None;
    }
    if left >= right {
        let numer = left.checked_sub(*right)?;
        let quotient = numer.div_floor_u512(den)?.try_to_u128()?;
        i128::try_from(quotient).ok()
    } else {
        let numer = right.checked_sub(*left)?;
        let quotient = numer.div_floor_u512(den)?.try_to_u128()?;
        let product = U1024::from_u512(den).checked_mul_u128(quotient)?;
        if numer == product {
            i128::try_from(quotient).ok()?.checked_neg()
        } else {
            let ceil = quotient.checked_add(1)?;
            i128::try_from(ceil).ok()?.checked_neg()
        }
    }
}

fn pair_sqrt(
    bin: &AnalyticCurveSegment,
    tick: &AnalyticCurveSegment,
    slope_num: u128,
    slope_den: u128,
) -> Option<U512> {
    let numer = U512::from_u128(bin.marginal_rate_num)
        .checked_mul_u128(tick.marginal_rate_num)?
        .checked_mul_u128(slope_den)?;
    let denom = U512::from_u128(bin.marginal_rate_den)
        .checked_mul_u128(tick.marginal_rate_den)?
        .checked_mul_u128(slope_num)?;
    sqrt_ratio_q256(numer, denom)
}

fn target_y(tick: &AnalyticCurveSegment, sqrt_q: U512) -> Option<YStar> {
    let Some(excess) = sqrt_q.checked_sub(U512::Q256_ONE) else {
        return Some(YStar::BeforeTick);
    };
    let base = U1024::from_u128(tick.input_start)
        .checked_mul_u128(tick.virtual_input_reserve_den)?
        .checked_shl256()?;
    let extra = U1024::from_u512(excess).checked_mul_u128(tick.virtual_input_reserve_num)?;
    Some(YStar::At {
        num: base.checked_add(extra)?,
        reserve_den: tick.virtual_input_reserve_den,
    })
}

fn x_star(bin: &AnalyticCurveSegment, tick: &AnalyticCurveSegment, sqrt_q: U512) -> Option<XValue> {
    let excess = sqrt_q.checked_sub(U512::Q256_ONE)?;
    let rate_num = bin.marginal_rate_num;
    let rate_den = bin.marginal_rate_den;
    let reserve_num = tick.virtual_input_reserve_num;
    let reserve_den = tick.virtual_input_reserve_den;
    let den = U1024::from_u128(rate_num)
        .checked_mul_u128(reserve_den)?
        .checked_shl256()?
        .try_to_u512()?;
    let term_x = U1024::from_u128(bin.input_start)
        .checked_mul_u128(rate_num)?
        .checked_mul_u128(reserve_den)?
        .checked_shl256()?;
    let term_sqrt = U1024::from_u512(excess)
        .checked_mul_u128(reserve_num)?
        .checked_mul_u128(rate_den)?;
    let (positive_gap, negative_gap) = output_gap(bin, tick, rate_den, reserve_den)?;
    let mut numer = term_x.checked_add(term_sqrt)?.checked_add(positive_gap)?;
    if numer < negative_gap {
        return Some(XValue {
            floor: 0,
            exact: true,
        });
    }
    numer = numer.checked_sub(negative_gap)?;
    floor_ratio(numer, den)
}

fn output_gap(
    bin: &AnalyticCurveSegment,
    tick: &AnalyticCurveSegment,
    rate_den: u128,
    reserve_den: u128,
) -> Option<(U1024, U1024)> {
    if tick.input_start >= bin.output_start {
        let diff = tick.input_start - bin.output_start;
        let positive = U1024::from_u128(diff)
            .checked_mul_u128(rate_den)?
            .checked_mul_u128(reserve_den)?
            .checked_shl256()?;
        Some((positive, U1024::ZERO))
    } else {
        let diff = bin.output_start - tick.input_start;
        let negative = U1024::from_u128(diff)
            .checked_mul_u128(rate_den)?
            .checked_mul_u128(reserve_den)?
            .checked_shl256()?;
        Some((U1024::ZERO, negative))
    }
}

fn x_at_output(bin: &AnalyticCurveSegment, output: u128) -> Option<XValue> {
    if output <= bin.output_start {
        return Some(XValue {
            floor: bin.input_start,
            exact: output == bin.output_start,
        });
    }
    let dy = output - bin.output_start;
    let numer = U1024::from_u128(dy).checked_mul_u128(bin.marginal_rate_den)?;
    let den = U512::from_u128(bin.marginal_rate_num);
    let x = floor_ratio(numer, den)?;
    let floor = bin.input_start.checked_add(x.floor)?;
    Some(XValue {
        floor,
        exact: x.exact,
    })
}

fn floor_ratio(numer: U1024, den: U512) -> Option<XValue> {
    if den.is_zero() {
        return None;
    }
    let quotient = numer.div_floor_u512(den)?;
    let floor = quotient.try_to_u128()?;
    let product = U1024::from_u512(den).checked_mul_u128(floor)?;
    Some(XValue {
        floor,
        exact: product == numer,
    })
}

fn y_star_le_u128(y_star: &YStar, rhs: u128) -> bool {
    match y_star {
        YStar::BeforeTick => true,
        YStar::At { num, reserve_den } => cmp_y_num_to_u128(num, *reserve_den, rhs)
            .is_some_and(|order| order != Ordering::Greater),
    }
}

fn cmp_y_star_to_u128(y_star: &YStar, rhs: u128) -> Option<Ordering> {
    match y_star {
        YStar::BeforeTick => Some(Ordering::Less),
        YStar::At { num, reserve_den } => cmp_y_num_to_u128(num, *reserve_den, rhs),
    }
}

fn cmp_y_star_to_bin_end(y_star: &YStar, bin: &AnalyticCurveSegment) -> Option<Ordering> {
    let YStar::At { num, reserve_den } = y_star else {
        return Some(Ordering::Less);
    };
    let end_num = bin_end_num(bin)?;
    let left = num.checked_mul_u128(bin.marginal_rate_den)?;
    let right = end_num.checked_mul_u128(*reserve_den)?.checked_shl256()?;
    Some(left.cmp(&right))
}

fn cmp_y_num_to_u128(num: &U1024, reserve_den: u128, rhs: u128) -> Option<Ordering> {
    let scaled = U1024::from_u128(rhs)
        .checked_mul_u128(reserve_den)?
        .checked_shl256()?;
    Some(num.cmp(&scaled))
}

fn cmp_bin_end_to_u128(bin: &AnalyticCurveSegment, rhs: u128) -> Option<Ordering> {
    let end_num = bin_end_num(bin)?;
    let scaled = U1024::from_u128(rhs).checked_mul_u128(bin.marginal_rate_den)?;
    Some(end_num.cmp(&scaled))
}

fn bin_end_num(bin: &AnalyticCurveSegment) -> Option<U1024> {
    U1024::from_u128(bin.output_start)
        .checked_mul_u128(bin.marginal_rate_den)?
        .checked_add(U1024::from_u128(bin.marginal_rate_num).checked_mul_u128(bin.input_capacity)?)
}

fn find_linear(segments: &[AnalyticCurveSegment], amount: u64) -> Option<&AnalyticCurveSegment> {
    let amount = u128::from(amount);
    for (index, segment) in segments.iter().enumerate() {
        let end = segment.input_start.checked_add(segment.input_capacity)?;
        let contains = if index + 1 == segments.len() {
            segment.input_start <= amount && amount <= end
        } else {
            segment.input_start <= amount && amount < end
        };
        if contains {
            return Some(segment);
        }
    }
    None
}

fn find_hyperbolic<'a>(
    segments: &'a [AnalyticCurveSegment],
    y_num: &U1024,
    y_den: u128,
) -> Option<&'a AnalyticCurveSegment> {
    for (index, segment) in segments.iter().enumerate() {
        let end = segment.input_start.checked_add(segment.input_capacity)?;
        let at_or_after_start = cmp_plain_y(y_num, y_den, segment.input_start)? != Ordering::Less;
        let before_end = cmp_plain_y(y_num, y_den, end)? == Ordering::Less;
        let at_end = cmp_plain_y(y_num, y_den, end)? == Ordering::Equal;
        let contains = if index + 1 == segments.len() {
            at_or_after_start && (before_end || at_end)
        } else {
            at_or_after_start && before_end
        };
        if contains {
            return Some(segment);
        }
    }
    None
}

fn cmp_plain_y(y_num: &U1024, y_den: u128, rhs: u128) -> Option<Ordering> {
    let scaled = U1024::from_u128(rhs).checked_mul_u128(y_den)?;
    Some(y_num.cmp(&scaled))
}

fn pair_coeffs_ok(bin: &AnalyticCurveSegment, tick: &AnalyticCurveSegment) -> bool {
    bin.marginal_rate_num != 0
        && bin.marginal_rate_den != 0
        && tick.marginal_rate_num != 0
        && tick.marginal_rate_den != 0
        && tick.virtual_input_reserve_num != 0
        && tick.virtual_input_reserve_den != 0
}

fn is_linear(segment: &AnalyticCurveSegment) -> bool {
    segment.virtual_input_reserve_num == 0 && segment.virtual_input_reserve_den != 0
}

fn is_hyperbolic(segment: &AnalyticCurveSegment) -> bool {
    segment.virtual_input_reserve_num != 0 && segment.virtual_input_reserve_den != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(
        input_start: u128,
        output_start: u128,
        cap: u128,
        num: u128,
        den: u128,
    ) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start,
            output_start,
            input_capacity: cap,
            marginal_rate_num: num,
            marginal_rate_den: den,
            virtual_input_reserve_num: 0,
            virtual_input_reserve_den: 1,
        }
    }

    fn hyperbolic(
        input_start: u128,
        output_start: u128,
        cap: u128,
        rate_num: u128,
        rate_den: u128,
        reserve_num: u128,
        reserve_den: u128,
    ) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start,
            output_start,
            input_capacity: cap,
            marginal_rate_num: rate_num,
            marginal_rate_den: rate_den,
            virtual_input_reserve_num: reserve_num,
            virtual_input_reserve_den: reserve_den,
        }
    }

    fn solve(
        linear: &[AnalyticCurveSegment],
        hyperbolic: &[AnalyticCurveSegment],
    ) -> Option<MarginalSolved> {
        solve_dlmm_clmm_route(RouteSolve {
            linear,
            hyperbolic,
            min_loan: 1,
            max_loan: 10_000,
            fixed_external_cost_raw: 0,
            flash_fee_num: 0,
            flash_fee_den: 1,
            flash_fee_minimum: 0,
            profiles_complete: false,
        })
    }

    #[test]
    fn interior_cross_stops_inside_the_bin() {
        let bins = [
            linear(0, 0, 10_000, 2, 1),
            linear(10_000, 20_000, 10_000, 1_000, 1),
        ];
        let ticks = [
            hyperbolic(0, 0, 100_000, 2, 1, 100, 1),
            hyperbolic(100_000, 0, 100_000, 50, 1, 1, 1),
        ];
        let solved = solve(&bins, &ticks).unwrap();
        assert_eq!(solved.loan_amount, 50);
        assert_eq!(solved.modeled_gross_profit_raw, 50);
        assert!(solved.continuous_model_maximum_proven);
    }

    #[test]
    fn bin_edge_does_not_enter_the_next_bin() {
        let bins = [
            linear(0, 0, 10, 3, 1),
            linear(10, 30, 1_000, 1, 2),
            linear(1_010, 530, 1_000, 9, 1),
        ];
        let ticks = [hyperbolic(0, 0, 1_000_000, 2, 1, 1_000, 1)];
        let solved = solve(&bins, &ticks).unwrap();
        assert_eq!(solved.loan_amount, 10);
    }

    #[test]
    fn tick_boundary_crosses_inside_the_next_tick() {
        let bins = [linear(0, 0, 10_000, 2, 1)];
        let ticks = [
            hyperbolic(0, 0, 10, 4, 1, 50, 1),
            hyperbolic(10, 0, 100_000, 2, 1, 100, 1),
        ];
        let solved = solve(&bins, &ticks).unwrap();
        assert_eq!(solved.loan_amount, 55);
    }

    #[test]
    fn zero_price_liquidity_or_fee_denominator_is_rejected() {
        let tick = hyperbolic(0, 0, 100, 2, 1, 100, 1);
        assert!(solve(&[linear(0, 0, 100, 2, 0)], &[tick]).is_none());
        assert!(solve(&[linear(0, 0, 100, 0, 1)], &[tick]).is_none());
        assert!(solve(
            &[linear(0, 0, 100, 2, 1)],
            &[hyperbolic(0, 0, 100, 2, 1, 100, 0)]
        )
        .is_none());
        assert!(solve(
            &[linear(0, 0, 100, 2, 1)],
            &[hyperbolic(0, 0, 100, 2, 0, 100, 1)]
        )
        .is_none());
        assert!(solve_dlmm_clmm_route(RouteSolve {
            linear: &[linear(0, 0, 100, 2, 1)],
            hyperbolic: &[tick],
            min_loan: 1,
            max_loan: 100,
            fixed_external_cost_raw: 0,
            flash_fee_num: 0,
            flash_fee_den: 0,
            flash_fee_minimum: 0,
            profiles_complete: false,
        })
        .is_none());
    }

    #[test]
    fn incomplete_positive_tail_falls_back() {
        let bins = [linear(0, 0, 10, 3, 1)];
        let ticks = [hyperbolic(0, 0, 1_000, 2, 1, 1_000, 1)];
        assert!(solve(&bins, &ticks).is_none());
        let solved = solve_dlmm_clmm_route(RouteSolve {
            linear: &bins,
            hyperbolic: &ticks,
            min_loan: 1,
            max_loan: 1_000,
            fixed_external_cost_raw: 0,
            flash_fee_num: 0,
            flash_fee_den: 1,
            flash_fee_minimum: 0,
            profiles_complete: true,
        })
        .unwrap();
        assert_eq!(solved.loan_amount, 10);
    }
}
