//! Bounded loan-size search (docs/04): `A* = argmax_A net_X(A)`.
//!
//! DLMM profit as a function of loan size is NOT assumed unimodal or smooth
//! (bin boundaries and dynamic fees create discontinuities). The search is a
//! bounded candidate evaluation: a geometric doubling ladder plus a linear
//! grid covers the domain globally, then a shrinking-step local refinement
//! probes the neighborhood of the best feasible candidate. Every evaluation
//! budget unit is spent on a full `evaluate_loop`; infeasible candidates are
//! counted and recorded, never silently dropped. The total number of
//! evaluations is capped by the caller's budget.

use crate::single_bin::{
    optimal_single_bin_borrow, AmmLeg, Fraction, SingleBinLeg, SingleBinModel,
};
use crate::{derive_leg_direction, evaluate_loop, ArbLoop, ArbPlan, ExternalCosts};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, PoolDepth, PoolMechanism};
use arb_types::SnapshotView;
use std::collections::HashMap;

/// BPS granularity of a discrete price step (`step multiplier = 1 + bps/10_000`).
const STEP_BPS_SCALE: u128 = 10_000;
/// Q64.64 fixed-point one.
const Q64_ONE: u128 = 1u128 << 64;

/// Loan-size domain constraints for one optimization run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizingBounds {
    /// Smallest borrowable principal (must be >= 1).
    pub min_loan_amount: u64,
    /// Largest principal to probe (risk caps and reserve liquidity caps are
    /// the caller's responsibility to encode here).
    pub max_loan_amount: u64,
}

/// Result of a successful bounded sizing search.
#[derive(Debug, Clone)]
pub struct SizingReport {
    /// Best feasible plan found (highest conservative net profit).
    pub plan: ArbPlan,
    /// Candidates actually evaluated through `evaluate_loop`.
    pub evaluated: usize,
    /// Candidates whose evaluation returned an error (infeasible at that size).
    pub infeasible: usize,
    /// Candidates dropped because the evaluation budget was exhausted.
    pub skipped_by_budget: usize,
    /// Total distinct candidates generated.
    pub total_candidates: usize,
    /// Depth-derived upper bound applied when narrower than the caller's
    /// `max_loan_amount`: loan sizes above this cannot be absorbed by the
    /// pools' bin ladders within the view's working set.
    pub depth_capped_max: Option<u64>,
    /// Linearized price-equalization estimate probed as a warm-start
    /// candidate (exact-integer Q64.64 computation; advisory only).
    pub analytic_estimate: Option<u64>,
}

/// Liquidity-aware sizing hints derived from both legs' depth profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SizingHint {
    /// Loan amounts above this are rejected outright by the pool depth
    /// within the view (absorbable input of the binding leg).
    depth_cap: u128,
    /// Linearized equalization estimate of the optimal size.
    analytic_estimate: Option<u64>,
}

/// Search the loan-size domain and return the best feasible plan.
///
/// The evaluation is memoized per loan amount: the same view is reused for the
/// whole search, so a candidate's net profit is a pure function of its size.
pub fn optimize_loan_amount(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
) -> ArbResult<SizingReport> {
    if bounds.min_loan_amount == 0 {
        return Err(ArbError::Optimizer(
            "sizing bounds: min_loan_amount must be >= 1".into(),
        ));
    }
    if bounds.max_loan_amount < bounds.min_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "sizing bounds: max {} < min {}",
            bounds.max_loan_amount, bounds.min_loan_amount
        )));
    }
    if max_candidates == 0 {
        return Err(ArbError::Optimizer(
            "sizing bounds: candidate budget must be >= 1".into(),
        ));
    }

    let hint = depth_sizing_hint(loop_def, dex, flash_source, view);
    let lo = bounds.min_loan_amount;
    let hi = bounds.max_loan_amount;
    let depth_capped_max = match hint.as_ref() {
        Some(h) => {
            let capped = u64::try_from(h.depth_cap.max(u128::from(lo))).unwrap_or(hi);
            (capped.min(hi) < hi).then_some(capped.min(hi))
        }
        None => None,
    };
    let head_hi = depth_capped_max.unwrap_or(hi);

    let mut candidates = if head_hi < hi {
        // Concentrate ~3/4 of the budget on the depth-sustainable region;
        // keep a tail probing the caller's original domain so a wrong or
        // stale depth profile can never remove sizes from the search.
        let head_budget = (max_candidates * 3 / 4).max(2);
        let mut set = generate_candidates(lo, head_hi, head_budget);
        let tail_budget = max_candidates
            .saturating_sub(set.len())
            .max(2)
            .min(max_candidates / 4 + 2);
        set.extend(generate_candidates(head_hi, hi, tail_budget));
        set
    } else {
        generate_candidates(lo, hi, max_candidates)
    };
    if let Some(estimate) = hint.and_then(|h| h.analytic_estimate) {
        for scaled in [estimate / 2, estimate, estimate.saturating_mul(2)] {
            if scaled >= lo && scaled <= hi {
                candidates.push(scaled);
            }
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    let total_candidates = candidates.len();

    let mut memo: HashMap<u64, Option<i128>> = HashMap::new();
    let mut best_amount: Option<u64> = None;
    let mut best_net: i128 = i128::MIN;
    let mut infeasible = 0usize;
    let mut evaluated = 0usize;
    let mut budget = max_candidates;

    let probe = |amount: u64,
                 memo: &mut HashMap<u64, Option<i128>>,
                 best_amount: &mut Option<u64>,
                 best_net: &mut i128,
                 infeasible: &mut usize,
                 evaluated: &mut usize,
                 budget: &mut usize|
     -> ArbResult<()> {
        if *budget == 0 {
            return Ok(());
        }
        if memo.contains_key(&amount) {
            return Ok(());
        }
        *budget -= 1;
        match evaluate_loop(loop_def, flash_source, dex, view, amount, costs) {
            Ok(plan) => {
                *evaluated += 1;
                let net = plan.net_profit_raw;
                memo.insert(amount, Some(net));
                if net > *best_net {
                    *best_net = net;
                    *best_amount = Some(amount);
                }
            }
            Err(_) => {
                *infeasible += 1;
                memo.insert(amount, None);
            }
        }
        Ok(())
    };

    for &amount in &candidates {
        probe(
            amount,
            &mut memo,
            &mut best_amount,
            &mut best_net,
            &mut infeasible,
            &mut evaluated,
            &mut budget,
        )?;
    }

    if budget > 0 {
        if let Some(current) = best_amount {
            let mut step = ((bounds.max_loan_amount - bounds.min_loan_amount) / 4).max(1);
            let mut improved_locally = true;
            while budget > 0 && step >= 1 && improved_locally {
                improved_locally = false;
                let upsides = [
                    current.saturating_sub(step).max(bounds.min_loan_amount),
                    current.saturating_add(step).min(bounds.max_loan_amount),
                ];
                for candidate in upsides {
                    if budget == 0 {
                        break;
                    }
                    let before = best_net;
                    probe(
                        candidate,
                        &mut memo,
                        &mut best_amount,
                        &mut best_net,
                        &mut infeasible,
                        &mut evaluated,
                        &mut budget,
                    )?;
                    if best_net > before {
                        improved_locally = true;
                        break;
                    }
                }
                if !improved_locally {
                    step /= 2;
                }
            }
        }
    }

    let skipped_by_budget = total_candidates.saturating_sub(evaluated + infeasible);
    let chosen = best_amount.ok_or_else(|| {
        ArbError::Optimizer(format!(
            "no feasible loan amount in [{}, {}]: evaluated {evaluated}, infeasible {infeasible}",
            bounds.min_loan_amount, bounds.max_loan_amount
        ))
    })?;

    let plan = evaluate_loop(loop_def, flash_source, dex, view, chosen, costs)?;
    Ok(SizingReport {
        plan,
        evaluated,
        infeasible,
        skipped_by_budget,
        total_candidates,
        depth_capped_max,
        analytic_estimate: hint.and_then(|h| h.analytic_estimate),
    })
}

/// Derive liquidity-aware sizing hints from the two legs' depth profiles.
///
/// - `depth_cap`: the binding leg's absorbable input. Leg A absorbs directly
///   in loan-mint units; leg B absorbs in mid-mint units, converted to loan
///   units with leg A's marginal rate, which upper-bounds leg A's realized
///   conversion (the marginal rate degrades as the swap walks the ladder).
/// - `analytic_estimate`: the loan amount the analytic model puts at the
///   optimum. Preferred form: the closed-form AMM-times-single-bin optimum
///   `Delta*_final` of docs/11, applicable when leg A is a constant-product
///   pool and leg B is a single-bin ladder. Fallback: the linearized
///   price-equalization estimate. Both forms exclude leg trading fees and
///   discrete-bin effects by design - they only seed the numeric search,
///   they are never trusted.
///
/// All math is exact integer in Q64.64 fixed point; any overflow or unknown
/// input yields `None` and the optimizer falls back to the plain domain.
fn depth_sizing_hint(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_source: &dyn FlashLoanSource,
    view: &SnapshotView,
) -> Option<SizingHint> {
    let dir_a =
        derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None).ok()?;
    if dir_a.output_mint == loop_def.loan_mint {
        return None;
    }
    let dir_b = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &dir_a.output_mint,
        Some(&loop_def.loan_mint),
    )
    .ok()?;

    let depth_a = dex.depth_profile(&loop_def.pool_a, view, dir_a.swap_for_y)?;
    let depth_b = dex.depth_profile(&loop_def.pool_b, view, dir_b.swap_for_y)?;
    if depth_a.absorbable_input == 0 || depth_b.absorbable_input == 0 {
        return None;
    }

    let mut depth_cap = depth_a.absorbable_input;
    if let Some((rate_num, rate_den)) = depth_a.rate() {
        // loan \u00d7 rate \u2264 depth_b  \u21d2  loan \u2264 depth_b \u00d7 rate_den / rate_num.
        let cap_b = arb_math::mul_div_floor(depth_b.absorbable_input, rate_den, rate_num).ok()?;
        depth_cap = depth_cap.min(cap_b);
    }

    let analytic_estimate =
        closed_form_single_bin_estimate(loop_def, dex, flash_source, view, &depth_a, &depth_b)
            .or_else(|| equalization_estimate(&depth_a, &depth_b));
    Some(SizingHint {
        depth_cap,
        analytic_estimate,
    })
}

/// Closed-form `Delta*_final` (docs/11) from the two depth profiles.
///
/// Applicable only when leg A declares `ConstantProduct` (its depth profile
/// then carries the input-side reserve in `absorbable_input` and the exact
/// spot output-per-input in `marginal_rate`) and leg B declares
/// `SingleBinLadder` (its first non-empty bin's rate in `marginal_rate` and
/// the bin's fee-free drain input in `first_step_depth`). Leg trading fees
/// are not part of the depth profiles and stay zero in this estimate; the
/// flash origination-fee fraction is read live from the reserve when the
/// source exposes it. Overflow, missing state, or an unprofitable model
/// yields `None` - advisory only.
fn closed_form_single_bin_estimate(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_source: &dyn FlashLoanSource,
    view: &SnapshotView,
    depth_a: &PoolDepth,
    depth_b: &PoolDepth,
) -> Option<u64> {
    if dex.mechanism(&loop_def.pool_a, view) != PoolMechanism::ConstantProduct
        || dex.mechanism(&loop_def.pool_b, view) != PoolMechanism::SingleBinLadder
    {
        return None;
    }
    let (rate_a_num, rate_a_den) = depth_a.rate()?;
    let (rate_b_num, rate_b_den) = depth_b.rate()?;
    let reserve_in = depth_a.absorbable_input;
    let reserve_out = arb_math::mul_div_floor(reserve_in, rate_a_num, rate_a_den).ok()?;
    if reserve_out == 0 || depth_b.first_step_depth == 0 {
        return None;
    }
    let bin_out =
        arb_math::mul_div_floor(u128::from(depth_b.first_step_depth), rate_b_num, rate_b_den)
            .ok()?;
    if bin_out == 0 {
        return None;
    }
    let flash_fee = flash_source
        .flash_fee_fraction(&loop_def.flash_reserve, view)
        .and_then(|(num, den)| Fraction::new(u128::from(num), u128::from(den)))
        .unwrap_or(Fraction::ZERO);

    let model = SingleBinModel {
        amm: AmmLeg {
            reserve_in,
            reserve_out,
            fee: Fraction::ZERO,
        },
        bin: SingleBinLeg {
            rate: Fraction {
                num: rate_b_num,
                den: rate_b_den,
            },
            bin_out,
            fee: Fraction::ZERO,
        },
        flash_fee,
    };
    let sizing = optimal_single_bin_borrow(&model)?;
    u64::try_from(sizing.optimal_final).ok()
}

/// Linearized price-equalization estimate (Q64.64 fixed point, exact).
fn equalization_estimate(depth_a: &PoolDepth, depth_b: &PoolDepth) -> Option<u64> {
    let (a_num, a_den) = depth_a.rate()?;
    let (b_num, b_den) = depth_b.rate()?;
    if depth_a.first_step_depth == 0 || depth_b.first_step_depth == 0 {
        return None;
    }

    // Marginal mid-per-loan price at each pool's active step, Q64.64.
    // The loop sells loan on pool A (p_a must exceed p_b: sell dear, buy
    // back cheap) and buys loan back on pool B.
    let p_a = arb_math::mul_div_floor(a_num, Q64_ONE, a_den).ok()?;
    let p_b = arb_math::mul_div_floor(b_den, Q64_ONE, b_num).ok()?;
    if p_a <= p_b {
        return None;
    }
    let gap = p_a.checked_sub(p_b)?;

    // Price slope per loan unit: selling loan into A pushes p_a down, and
    // buying loan back from B pushes p_b up (mid flow \u2248 p_a \u00d7 loan).
    let slope_a = arb_math::mul_div_floor(
        p_a,
        u128::from(depth_a.step_bps),
        STEP_BPS_SCALE.checked_mul(u128::from(depth_a.first_step_depth))?,
    )
    .ok()?;
    let slope_b_per_mid = arb_math::mul_div_floor(
        p_b,
        u128::from(depth_b.step_bps),
        STEP_BPS_SCALE.checked_mul(u128::from(depth_b.first_step_depth))?,
    )
    .ok()?;
    let slope_b = arb_math::mul_div_floor(slope_b_per_mid, p_a, Q64_ONE).ok()?;
    let slope_sum = slope_a.checked_add(slope_b)?;
    if slope_sum == 0 {
        return None;
    }

    // Both gap and slope are Q64.64, so the fixed-point scales cancel.
    let estimate = gap.checked_div(slope_sum)?;
    let estimate = u64::try_from(estimate).ok()?;
    (estimate > 0).then_some(estimate)
}

/// Global candidate set: endpoints, a geometric doubling ladder from `lo`,
/// then a linear grid filling the remaining budget. Sorted, deduplicated,
/// and never exceeding the evaluation budget (endpoints always kept).
fn generate_candidates(lo: u64, hi: u64, budget: usize) -> Vec<u64> {
    if lo == hi {
        return vec![lo];
    }

    let budget = budget.max(2);
    let span = u128::from(hi - lo);
    let lo_u = u128::from(lo);

    let mut set: Vec<u64> = vec![lo, hi];
    let mut ladder = lo;
    while ladder <= hi / 2 && set.len() < budget {
        ladder = ladder.saturating_mul(2);
        set.push(ladder.min(hi));
    }

    set.sort_unstable();
    set.dedup();

    if set.len() < budget {
        let remaining = budget - set.len();
        for i in 1..remaining {
            let offset =
                arb_math::mul_div_floor(span, u128::from(i as u64), u128::from(remaining as u64))
                    .unwrap_or(span)
                    .min(span);
            set.push(u64::try_from(lo_u + offset).unwrap_or(hi));
        }
        set.sort_unstable();
        set.dedup();
    }

    if set.len() <= budget {
        return set;
    }

    let stride = set.len().div_ceil(budget);
    let mut thinned: Vec<u64> = Vec::with_capacity(budget);
    for (idx, amount) in set.iter().enumerate() {
        if idx % stride == 0 || idx + 1 == set.len() {
            thinned.push(*amount);
        }
    }
    thinned.sort_unstable();
    thinned.dedup();
    thinned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_cover_endpoints_and_dedup() {
        let c = generate_candidates(1_000, 1_000, 16);
        assert_eq!(c, vec![1_000]);

        let c = generate_candidates(1_000, 64_000, 32);
        assert_eq!(c.first(), Some(&1_000));
        assert_eq!(c.last(), Some(&64_000));
        assert!(c.windows(2).all(|w| w[0] < w[1]));
        assert!(c.contains(&2_000));
        assert!(c.contains(&32_000));
    }

    #[test]
    fn candidates_thin_to_budget_keeping_endpoints() {
        let c = generate_candidates(1, 1_000_000, 8);
        assert!(c.len() <= 8, "len {}", c.len());
        assert_eq!(c.first(), Some(&1));
        assert_eq!(c.last(), Some(&1_000_000));
        assert!(c.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn candidates_single_point_domain() {
        assert_eq!(generate_candidates(7, 7, 1), vec![7]);
    }

    fn depth(rate: (u128, u128), absorbable: u128, first: u64, bps: u16) -> PoolDepth {
        PoolDepth {
            absorbable_input: absorbable,
            marginal_rate: rate,
            first_step_depth: first,
            step_bps: bps,
        }
    }

    #[test]
    fn equalization_estimate_matches_linearized_hand_computation() {
        // p_a = 1/2 (mid per loan), p_b = 2/5; step 100 bps; D_a = 1000,
        // D_b = 2000. Slopes: 5e-6 and 1e-6 per loan unit; gap 1/10.
        // x* = 0.1 / 6e-6 = 16666.67 -> 16666.
        let a = depth((1, 2), 5000, 1000, 100);
        let b = depth((5, 2), 8000, 2000, 100);
        assert_eq!(equalization_estimate(&a, &b), Some(16666));
    }

    #[test]
    fn equalization_estimate_rejects_inverted_or_flat_spread() {
        // p_a = 1/2, p_b = 2/3 -> sell-side price below buy-side: no loop.
        let a = depth((1, 2), 5000, 1000, 100);
        let b = depth((3, 2), 8000, 2000, 100);
        assert_eq!(equalization_estimate(&a, &b), None);

        // Identical prices: gap zero.
        let b = depth((2, 4), 8000, 2000, 100);
        assert_eq!(equalization_estimate(&a, &b), None);
    }

    #[test]
    fn equalization_estimate_rejects_unknown_rate() {
        let a = depth((0, 0), 5000, 1000, 100);
        let b = depth((5, 2), 8000, 2000, 100);
        assert_eq!(equalization_estimate(&a, &b), None);
    }

    #[test]
    fn equalization_estimate_decimals_do_not_distort() {
        // Loan mint 9 decimals, mid mint 6 decimals: raw rates carry the
        // 10^3 factor on both sides and must cancel in the gap.
        // p_a = 73_000/1e9 = 7.3e-5 mid-raw per loan-raw, p_b = 7.2e-5;
        // gap = 1e-6 mid-raw. D_a = 1e9 loan-raw, D_b = 1e12 mid-raw:
        // slope_a = 7.3e-5*10/(1e4*1e9) = 7.3e-17, slope_b = 7.2e-5*10/
        // (1e4*1e12)*7.3e-5 = 5.26e-24; x* = 1e-6/7.3e-17 ~ 1.37e10 raw.
        let a = depth((73_000, 1_000_000_000), 10_u128.pow(12), 10_u64.pow(9), 10);
        let b = depth((1_000_000_000, 72_000), 10_u128.pow(12), 10_u64.pow(12), 10);
        let est = equalization_estimate(&a, &b).expect("estimate");
        assert!(
            est > 10_u64.pow(10) && est < 2 * 10_u64.pow(10),
            "est {est}"
        );
    }
}
