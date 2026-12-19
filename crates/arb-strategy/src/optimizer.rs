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

use crate::evaluation::{marginal_spread_filter, SpreadVerdict};
use crate::segments::{collect_stack_breakpoints, search_breakpoints, Objective, SegmentHop};
use crate::single_bin::{
    optimal_single_bin_borrow, AmmLeg, Fraction, SingleBinLeg, SingleBinModel,
};
use crate::{
    convert_costs_conservative, derive_leg_direction, evaluate_loop, evaluate_loop_with_directions,
    resolve_loop_directions, ArbLoop, ArbPlan, ExternalCosts,
};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, PoolDepth, PoolMechanism};
use arb_types::SnapshotView;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

fn is_size_invariant_token_extension_error(error: &ArbError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("transfer-hook extension")
        || message.contains("unsupported token-2022 extension")
}

/// BPS granularity of a discrete price step (`step multiplier = 1 + bps/10_000`).
const STEP_BPS_SCALE: u128 = 10_000;
/// Q64.64 fixed-point one.
const Q64_ONE: u128 = 1u128 << 64;

/// Convert only a known flash-fee fraction into the analytic hint model.
/// `None` means unavailable state, never an implicit free loan.
fn known_flash_fee_fraction(fee: Option<(u64, u64)>) -> Option<Fraction> {
    let (num, den) = fee?;
    Fraction::new(u128::from(num), u128::from(den))
}

/// Loan-size domain constraints for one optimization run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizingBounds {
    /// Smallest borrowable principal (must be >= 1).
    pub min_loan_amount: u64,
    /// Largest principal to probe (risk caps and reserve liquidity caps are
    /// the caller's responsibility to encode here).
    pub max_loan_amount: u64,
}
/// Inputs for scored sizing. Keeping the scoring policy with the search limits
/// avoids an oversized positional API and makes candidate objectives explicit.
pub struct ScoredSizingOptions<'a, F> {
    pub bounds: SizingBounds,
    /// Exact evaluation budget. `0` selects the adaptive policy: the budget
    /// is derived from the domain width and the search still terminates on
    /// convergence, so an unbounded setting can never loop or grow memory.
    pub max_candidates: usize,
    /// Fraction (bps of 10_000) of the executable leg-A depth the depth-cap
    /// hint may target. 10_000 = the full absorbable depth.
    pub depth_utilization_bps: u64,
    /// Additional safety discount (bps of 10_000) applied on top of the
    /// utilization fraction. 10_000 = no extra discount.
    pub depth_safety_bps: u64,
    pub costs: &'a ExternalCosts,
    pub score: F,
}

/// A deterministic lexicographic candidate comparison. Expected value is
/// the primary objective; conservative net profit breaks exact EV ties.
fn is_better_score(candidate: (i128, i128), current: Option<(i128, i128)>) -> bool {
    current.is_none_or(|best| candidate > best)
}

/// Result of a successful bounded sizing search.
#[derive(Debug, Clone)]
pub struct SizingReport {
    /// Best feasible plan under the caller's objective (legacy API uses net profit).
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
    /// `max_loan_amount`: a finite input-side boundary on leg A, denominated
    /// in loan-mint units. Leg-B depth is not converted using a marginal rate.
    pub depth_capped_max: Option<u64>,
    /// Linearized price-equalization estimate probed as a warm-start
    /// candidate (exact-integer Q64.64 computation; advisory only).
    pub analytic_estimate: Option<u64>,
    /// Smallest evaluated feasible loan amount with a positive primary score after any dynamic tip.
    pub min_profitable_input: Option<u64>,
    /// Largest safe evaluated loan amount (bounded by `max_loan_amount` and
    /// depth cap when narrower).
    pub max_safe_input: u64,
    /// End-to-end optimizer wall time, including depth hints and exact quotes.
    pub elapsed_ns: u64,
    /// True when the winning amount came from an interior exact-quote probe
    /// between two neighboring real breakpoints.
    pub refined: bool,
}

impl SizingReport {
    /// Return a borrow amount only when the best evaluated plan is strictly
    /// profitable after every cost supplied to the optimizer. Callers must
    /// separately verify that their external cost inputs are complete. A
    /// zero/negative best plan is diagnostic data, never a sizing recommendation.
    pub fn profitable_loan_amount(&self) -> Option<u64> {
        (self.plan.net_profit_raw > 0).then_some(self.plan.loan_amount)
    }

    /// Whether every point in the generated candidate set received an exact
    /// quote evaluation. This does not imply every integer in the full
    /// u64-sized domain was exhaustively searched.
    pub fn candidate_set_fully_evaluated(&self) -> bool {
        self.skipped_by_budget == 0
    }
}

/// Solve the route's optimal principal analytically, then request exactly one
/// protocol quote for that selected size. No candidate ladder, binary search,
/// grid, local refinement, or quote-at-many-sizes fallback is permitted.
pub fn optimize_loan_amount_analytical(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    costs: &ExternalCosts,
    tip_policy: Option<crate::analytical::ProfitSharePolicy>,
) -> ArbResult<SizingReport> {
    let started = Instant::now();
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid analytical sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let direction_a = derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None)?;
    let direction_b = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &direction_a.output_mint,
        Some(&loop_def.loan_mint),
    )?;
    let modeled_dynamic_tip = if tip_policy.is_some() {
        costs.tip_lamports
    } else {
        0
    };
    let fixed_external_lamports = costs
        .total_lamports()?
        .checked_sub(modeled_dynamic_tip)
        .ok_or_else(|| ArbError::Optimizer("dynamic tip exceeds modeled external costs".into()))?;
    let fixed_external_cost_raw = convert_costs_conservative(
        fixed_external_lamports,
        &loop_def.loan_mint,
        costs.raw_per_lamport,
    )?;
    let analytic_hops = [
        crate::analytical::AnalyticalHop {
            pool: loop_def.pool_a,
            swap_for_y: direction_a.swap_for_y,
        },
        crate::analytical::AnalyticalHop {
            pool: loop_def.pool_b,
            swap_for_y: direction_b.swap_for_y,
        },
    ];
    let analytic =
        crate::analytical::optimize_analytical_route(crate::analytical::AnalyticalRouteRequest {
            hops: &analytic_hops,
            flash_reserve: &loop_def.flash_reserve,
            flash_source,
            dex,
            view,
            min_loan_amount: bounds.min_loan_amount,
            max_loan_amount: bounds.max_loan_amount,
            fixed_external_cost_raw,
            tip_policy,
        })?;
    let plan = evaluate_loop(
        loop_def,
        flash_source,
        dex,
        view,
        analytic.loan_amount,
        costs,
    )?;
    let net_positive = plan.net_profit_raw > 0;
    Ok(SizingReport {
        plan,
        evaluated: 1,
        infeasible: 0,
        skipped_by_budget: 0,
        total_candidates: 1,
        depth_capped_max: None,
        analytic_estimate: Some(analytic.loan_amount),
        min_profitable_input: net_positive.then_some(analytic.loan_amount),
        max_safe_input: analytic.loan_amount,
        elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        refined: false,
    })
}

/// Liquidity-aware sizing hints derived from both legs' depth profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SizingHint {
    /// Finite input-side cap from leg A only. CPMM reserve scale and the
    /// opposite leg's depth are not treated as safe hard caps.
    depth_cap: u128,
    /// Linearized equalization estimate of the optimal size.
    analytic_estimate: Option<u64>,
    /// Loan-size candidates at discrete boundaries of either pool leg.
    boundary_candidates: Vec<u64>,
    segment_analytic_candidates: Vec<u64>,
}

/// Public max-net-profit wrapper over the exact-quote sizing pipeline.
///
/// Prefer hydrated discrete liquidity breakpoints and bounded in-segment
/// refinement when the adapters expose a usable breakpoint ladder. Fall back
/// to the global bounded candidate search when the ladder is unavailable or
/// every breakpoint is infeasible. Every admitted amount is still re-quoted
/// with the protocol adapters and ranked by conservative net profit.
pub fn optimize_loan_amount(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
) -> ArbResult<SizingReport> {
    let score = |plan: &ArbPlan| Ok((plan.net_profit_raw, plan.net_profit_raw));
    if let Some(report) =
        segment_breakpoint_report(loop_def, flash_source, dex, view, bounds, costs, &score)?
    {
        return Ok(report);
    }
    optimize_loan_amount_scored(
        loop_def,
        flash_source,
        dex,
        view,
        ScoredSizingOptions {
            bounds,
            max_candidates,
            depth_utilization_bps: 10_000,
            depth_safety_bps: 10_000,
            costs,
            score,
        },
    )
}

/// Production sizing: exact protocol quotes over a bounded, depth-aware
/// candidate set, ranked by net profit after the same dynamic Jito-tip floor
/// and cap that are applied to the selected plan before admission.
///
/// The analytical model remains a candidate generator/warm start; it no
/// longer decides the executable principal with a single quote.
#[allow(clippy::too_many_arguments)]
pub fn optimize_loan_amount_with_tip(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    depth_utilization_bps: u64,
    depth_safety_bps: u64,
    costs: &ExternalCosts,
    tip_policy: Option<crate::analytical::ProfitSharePolicy>,
) -> ArbResult<SizingReport> {
    let score = |plan: &ArbPlan| -> ArbResult<(i128, i128)> {
        let Some(policy) = tip_policy else {
            return Ok((plan.net_profit_raw, plan.net_profit_raw));
        };
        if policy.max_tip_lamports < policy.min_tip_lamports {
            return Err(ArbError::Optimizer(
                "dynamic tip cap is below the configured minimum".into(),
            ));
        }
        let tip = crate::evaluation::dynamic_tip_lamports(
            plan.gross_profit_raw,
            policy.profit_bps,
            Some(policy.raw_per_lamport),
            policy.max_tip_lamports,
        )?;
        let tip = if tip == 0 {
            0
        } else {
            tip.max(policy.min_tip_lamports)
                .min(policy.max_tip_lamports)
        };
        let tip_raw = convert_costs_conservative(
            tip,
            &plan.loop_def.loan_mint,
            Some(policy.raw_per_lamport),
        )?;
        let tip_raw = i128::try_from(tip_raw).map_err(|_| {
            ArbError::Optimizer("dynamic tip cost exceeds the signed profit domain".into())
        })?;
        let net_after_tip = plan.net_profit_raw.checked_sub(tip_raw).ok_or_else(|| {
            ArbError::Optimizer("net profit underflow while scoring dynamic tip".into())
        })?;
        Ok((net_after_tip, net_after_tip))
    };
    if let Some(report) =
        segment_breakpoint_report(loop_def, flash_source, dex, view, bounds, costs, &score)?
    {
        return Ok(report);
    }
    optimize_loan_amount_scored(
        loop_def,
        flash_source,
        dex,
        view,
        ScoredSizingOptions {
            bounds,
            max_candidates,
            depth_utilization_bps,
            depth_safety_bps,
            costs,
            score,
        },
    )
}

/// Real liquidity breakpoints, then at most eight integer steps, then one
/// confirming exact quote. No breakpoints (or none that quote) leaves the
/// existing candidate search in place. A marginal `Reject` aborts before any
/// profit quote. `Unknown` is not treated as a profitable pass.
fn segment_breakpoint_report<F>(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    costs: &ExternalCosts,
    score: &F,
) -> ArbResult<Option<SizingReport>>
where
    F: Fn(&ArbPlan) -> ArbResult<(i128, i128)>,
{
    let started = Instant::now();
    if marginal_spread_filter(
        loop_def,
        dex,
        flash_source.flash_fee_fraction(&loop_def.flash_reserve, view),
        0,
        view,
    ) == SpreadVerdict::Reject
    {
        return Err(ArbError::Optimizer(format!(
            "no feasible loan amount in [{}, {}]: evaluated 0, infeasible 0; marginal spread rejects the route before sizing",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let Ok(direction_a) =
        derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None)
    else {
        return Ok(None);
    };
    if direction_a.output_mint == loop_def.loan_mint {
        return Ok(None);
    }
    let Ok(direction_b) = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &direction_a.output_mint,
        Some(&loop_def.loan_mint),
    ) else {
        return Ok(None);
    };
    let hops = [
        SegmentHop {
            pool: loop_def.pool_a,
            swap_for_y: direction_a.swap_for_y,
        },
        SegmentHop {
            pool: loop_def.pool_b,
            swap_for_y: direction_b.swap_for_y,
        },
    ];
    let available = flash_source
        .flash_loan_max_amount(&loop_def.flash_reserve, view)
        .unwrap_or(bounds.max_loan_amount)
        .min(bounds.max_loan_amount);
    let stack = collect_stack_breakpoints(dex, view, &hops, bounds.min_loan_amount, available);
    if stack.len == 0 {
        return Ok(None);
    }
    let searched = search_breakpoints(
        stack.as_slice(),
        |amount| evaluate_loop(loop_def, flash_source, dex, view, amount, costs),
        |plan| {
            let (primary, tie) = score(plan)?;
            Ok(Objective {
                key: (primary, tie, 0),
                profitable: primary > 0,
            })
        },
    );
    let search = match searched {
        Ok(search) => search,
        Err(ArbError::Optimizer(message)) if message.contains("segment breakpoints") => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    Ok(Some(SizingReport {
        plan: search.value,
        evaluated: search.evaluated,
        infeasible: search.infeasible,
        skipped_by_budget: 0,
        total_candidates: stack.len.saturating_add(search.evaluated),
        depth_capped_max: None,
        analytic_estimate: None,
        min_profitable_input: search.min_profitable_input,
        max_safe_input: search.max_safe_input,
        elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        refined: search.refined,
    }))
}

/// Scored candidate search over the same bounded, depth-aware candidate set.
/// The callback returns a checked primary objective and tie-breaker. Production
/// sizing uses this path so integer quotes, fee rounding and dynamic tips decide
/// the winner rather than one continuous-model point.
pub fn optimize_loan_amount_scored<F>(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    options: ScoredSizingOptions<'_, F>,
) -> ArbResult<SizingReport>
where
    F: Fn(&ArbPlan) -> ArbResult<(i128, i128)>,
{
    let ScoredSizingOptions {
        bounds,
        max_candidates,
        depth_utilization_bps,
        depth_safety_bps,
        costs,
        score,
    } = options;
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
    if max_candidates == 0 && (bounds.max_loan_amount == bounds.min_loan_amount) {
        return Err(ArbError::Optimizer(
            "sizing bounds: adaptive budget requires a non-degenerate domain".into(),
        ));
    }
    // Adaptive policy (max_candidates == 0): scale the exact-evaluation
    // budget with the domain width (log2), clamped to a finite range so the
    // search always terminates with bounded CPU and memory.
    let budget = if max_candidates == 0 {
        adaptive_candidate_budget(bounds.max_loan_amount - bounds.min_loan_amount)
    } else {
        max_candidates
    };
    let max_candidates = budget;

    let started_at = Instant::now();
    let hint = depth_sizing_hint(
        loop_def,
        dex,
        flash_source,
        view,
        depth_utilization_bps,
        depth_safety_bps,
    );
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

    let global_candidates = if head_hi < hi {
        // Concentrate ~3/4 of the budget on the depth-sustainable region;
        // retain a tail over the caller's original domain as a stale-depth guard.
        let head_budget = (max_candidates.saturating_mul(3) / 4).max(2);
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

    let (candidates, total_candidates) = prioritize_candidates(
        lo,
        hi,
        max_candidates,
        hint.as_ref().and_then(|h| h.analytic_estimate),
        hint.as_ref()
            .map(|h| h.segment_analytic_candidates.as_slice())
            .unwrap_or(&[]),
        hint.as_ref()
            .map(|h| h.boundary_candidates.as_slice())
            .unwrap_or(&[]),
        &global_candidates,
    );

    // Retain only the winning quote plan: rebuilding it after the search would
    // repeat both protocol quotes for the selected amount, while storing all
    // non-winning plans in a HashMap retains dozens of unused FeeLedgers/Vecs.
    let mut seen_amounts: HashSet<u64> = HashSet::with_capacity(max_candidates);
    let mut best_plan: Option<ArbPlan> = None;
    let mut best_amount: Option<u64> = None;
    let mut best_score: Option<(i128, i128)> = None;
    let mut infeasible = 0usize;
    let mut evaluated = 0usize;
    let mut budget = max_candidates;

    let mut min_profitable_input: Option<u64> = None;
    let mut max_safe_input: u64 = 0;
    // Preserve the first quote failure. Previously all protocol/adapter errors
    // were collapsed into an opaque `infeasible` count, hiding systemic bugs.
    let mut first_infeasible_reason: Option<(u64, String)> = None;
    let mut infeasible_reason_counts: HashMap<String, usize> = HashMap::new();

    let resolved_directions = resolve_loop_directions(loop_def, dex, view);
    let mut probe = |amount: u64,
                     seen_amounts: &mut HashSet<u64>,
                     best_plan: &mut Option<ArbPlan>,
                     best_amount: &mut Option<u64>,
                     best_score: &mut Option<(i128, i128)>,
                     min_profitable_input: &mut Option<u64>,
                     max_safe_input: &mut u64,
                     infeasible: &mut usize,
                     evaluated: &mut usize,
                     budget: &mut usize|
     -> ArbResult<()> {
        if *budget == 0 {
            return Ok(());
        }
        if !seen_amounts.insert(amount) {
            return Ok(());
        }
        *budget -= 1;
        let eval_result = match &resolved_directions {
            Ok(resolved) => evaluate_loop_with_directions(
                loop_def,
                resolved,
                flash_source,
                dex,
                view,
                amount,
                costs,
            ),
            Err(error) => {
                // Loop topology / mint-identity errors are size-invariant;
                // stop probing further candidates immediately.
                *budget = 0;
                Err(ArbError::Routing(error.to_string()))
            }
        };
        match eval_result {
            Ok(plan) => {
                *evaluated += 1;
                *max_safe_input = (*max_safe_input).max(amount);
                let candidate_score = score(&plan)?;
                // Profitability metadata follows the same primary objective
                // as ranking (including the size-dependent Jito share).
                if candidate_score.0 > 0 {
                    *min_profitable_input =
                        Some(min_profitable_input.map_or(amount, |m| m.min(amount)));
                }
                if is_better_score(candidate_score, *best_score) {
                    *best_score = Some(candidate_score);
                    *best_amount = Some(amount);
                    *best_plan = Some(plan);
                }
            }
            Err(error) => {
                let reason = error.to_string();
                // Token-extension capability is independent of principal
                // size. Re-quoting hundreds of amounts cannot make an
                // unsupported hook or extension executable.
                if is_size_invariant_token_extension_error(&error) {
                    *budget = 0;
                }
                if first_infeasible_reason.is_none() {
                    first_infeasible_reason = Some((amount, reason.clone()));
                }
                *infeasible_reason_counts.entry(reason).or_default() += 1;
                *infeasible += 1;
            }
        }
        Ok(())
    };

    for &amount in &candidates {
        probe(
            amount,
            &mut seen_amounts,
            &mut best_plan,
            &mut best_amount,
            &mut best_score,
            &mut min_profitable_input,
            &mut max_safe_input,
            &mut infeasible,
            &mut evaluated,
            &mut budget,
        )?;
    }

    if budget > 0 && best_amount.is_some() {
        let mut step = ((bounds.max_loan_amount - bounds.min_loan_amount) / 4).max(1);
        let mut improved_locally = true;
        while budget > 0 && step >= 1 && improved_locally {
            improved_locally = false;
            // Re-read the best point each iteration. The previous version
            // captured the initial best amount and kept probing around it
            // even after a better point had been found.
            let Some(current) = best_amount else {
                break;
            };
            let upsides = [
                current.saturating_sub(step).max(bounds.min_loan_amount),
                current.saturating_add(step).min(bounds.max_loan_amount),
            ];
            for candidate in upsides {
                if budget == 0 {
                    break;
                }
                let before = best_score;
                probe(
                    candidate,
                    &mut seen_amounts,
                    &mut best_plan,
                    &mut best_amount,
                    &mut best_score,
                    &mut min_profitable_input,
                    &mut max_safe_input,
                    &mut infeasible,
                    &mut evaluated,
                    &mut budget,
                )?;
                if best_score != before {
                    improved_locally = true;
                    break;
                }
            }
            if !improved_locally {
                step /= 2;
            }
        }
    }

    let skipped_by_budget = total_candidates.saturating_sub(evaluated + infeasible);
    let _chosen = best_amount.ok_or_else(|| {
        let first_failure = first_infeasible_reason
            .as_ref()
            .map(|(amount, reason)| format!("amount {amount}: {reason}"))
            .unwrap_or_else(|| "no quote failure detail captured".into());
        let mut reasons = infeasible_reason_counts.into_iter().collect::<Vec<_>>();
        reasons.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let reason_summary = reasons
            .into_iter()
            .take(5)
            .map(|(reason, count)| format!("{count}x {reason}"))
            .collect::<Vec<_>>()
            .join(" | ");
        ArbError::Optimizer(format!(
            "no feasible loan amount in [{}, {}]: evaluated {evaluated}, infeasible {infeasible}; first failure: {first_failure}; failure histogram: {reason_summary}",
            bounds.min_loan_amount, bounds.max_loan_amount
        ))
    })?;

    let plan = best_plan.ok_or_else(|| {
        ArbError::Optimizer("winning candidate missing from evaluation cache".into())
    })?;
    Ok(SizingReport {
        plan,
        evaluated,
        infeasible,
        skipped_by_budget,
        total_candidates,
        depth_capped_max,
        analytic_estimate: hint.and_then(|h| h.analytic_estimate),
        min_profitable_input,
        max_safe_input: max_safe_input.min(head_hi),
        elapsed_ns: u64::try_from(started_at.elapsed().as_nanos()).unwrap_or(u64::MAX),
        refined: false,
    })
}

/// Append a value once, preserving insertion priority.
fn push_unique(values: &mut Vec<u64>, seen: &mut HashSet<u64>, value: u64) {
    if seen.insert(value) {
        values.push(value);
    }
}

/// Add the exact discrete boundary and its immediate integer neighbors.
fn push_boundary_neighborhood(values: &mut Vec<u64>, seen: &mut HashSet<u64>, boundary: u64) {
    if boundary > 0 {
        push_unique(values, seen, boundary - 1);
    }
    push_unique(values, seen, boundary);
    if boundary < u64::MAX {
        push_unique(values, seen, boundary + 1);
    }
}

/// Order candidates so endpoints and analytical/boundary hints receive a
/// deterministic share of the evaluation budget before the global grid.
fn prioritize_candidates(
    lo: u64,
    hi: u64,
    budget: usize,
    analytic: Option<u64>,
    segment_analytic: &[u64],
    boundaries: &[u64],
    global: &[u64],
) -> (Vec<u64>, usize) {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    push_unique(&mut ordered, &mut seen, lo);
    push_unique(&mut ordered, &mut seen, hi);

    if let Some(estimate) = analytic {
        for amount in [
            estimate,
            estimate.saturating_sub(1),
            estimate.saturating_add(1),
            estimate / 2,
            estimate.saturating_mul(2),
        ] {
            if amount >= lo && amount <= hi {
                push_unique(&mut ordered, &mut seen, amount);
            }
        }
    }

    let valid_segment_analytic: Vec<u64> = segment_analytic
        .iter()
        .copied()
        .filter(|amount| *amount >= lo && *amount <= hi)
        .collect();
    let segment_budget = (budget / 3).max(1);
    if valid_segment_analytic.len() <= segment_budget {
        for amount in valid_segment_analytic {
            push_unique(&mut ordered, &mut seen, amount);
        }
    } else {
        for i in 0..segment_budget {
            let index = i * valid_segment_analytic.len() / segment_budget;
            push_unique(&mut ordered, &mut seen, valid_segment_analytic[index]);
        }
    }

    let valid_boundaries: Vec<u64> = boundaries
        .iter()
        .copied()
        .filter(|amount| *amount >= lo && *amount <= hi)
        .collect();
    let boundary_budget = (budget / 3).max(1);
    if valid_boundaries.len() <= boundary_budget {
        for amount in valid_boundaries {
            push_unique(&mut ordered, &mut seen, amount);
        }
    } else {
        for i in 0..boundary_budget {
            let index = i * valid_boundaries.len() / boundary_budget;
            push_unique(&mut ordered, &mut seen, valid_boundaries[index]);
        }
    }
    for &amount in global {
        push_unique(&mut ordered, &mut seen, amount);
    }

    let total = ordered.len();
    ordered.truncate(budget);
    (ordered, total)
}

/// Add an interior probe between adjacent cumulative segment boundaries.
fn push_segment_midpoint(values: &mut Vec<u64>, lower: u64, upper: u64) {
    if upper > lower.saturating_add(1) {
        values.push(lower + (upper - lower) / 2);
    }
}

/// Map a cumulative output amount on leg A back to an input amount.
/// For CPMM this inverts `out = reserve_out * input / (reserve_in + input)`.
/// The fee-free curve is an advisory sizing model; exact quotes validate it.
fn estimate_input_for_output(
    mechanism: PoolMechanism,
    depth: &PoolDepth,
    output_amount: u128,
) -> Option<u128> {
    let (rate_num, rate_den) = depth.rate()?;
    if mechanism == PoolMechanism::ConstantProduct {
        let reserve_in = depth.absorbable_input;
        let reserve_out = arb_math::mul_div_floor(reserve_in, rate_num, rate_den).ok()?;
        if output_amount == 0 || output_amount >= reserve_out {
            return None;
        }
        let remaining = reserve_out.checked_sub(output_amount)?;
        return arb_math::mul_div_ceil(reserve_in, output_amount, remaining).ok();
    }
    arb_math::mul_div_ceil(output_amount, rate_den, rate_num).ok()
}

/// Compute a closed-form optimum inside each hydrated DLMM bin segment when
/// leg A is CPMM. The CPMM state is advanced to the preceding cumulative
/// boundary, then the existing single-bin model is applied to the residual
/// reserves and this segment's own rate/capacity. This is an advisory seed:
/// protocol fees, Token-2022 fees and integer quote rounding are rechecked by
/// `evaluate_loop` for every resulting loan size.
fn build_segment_analytic_candidates(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_source: &dyn FlashLoanSource,
    view: &SnapshotView,
    depth_a: &PoolDepth,
    boundaries: &[arb_protocol_interface::DepthBoundary],
) -> Vec<u64> {
    if dex.mechanism(&loop_def.pool_a, view) != PoolMechanism::ConstantProduct
        || dex.mechanism(&loop_def.pool_b, view) != PoolMechanism::SingleBinLadder
    {
        return Vec::new();
    }
    let Some(flash_fee) =
        known_flash_fee_fraction(flash_source.flash_fee_fraction(&loop_def.flash_reserve, view))
    else {
        return Vec::new();
    };
    let Some((rate_a_num, rate_a_den)) = depth_a.rate() else {
        return Vec::new();
    };
    let reserve_in = depth_a.absorbable_input;
    let Some(reserve_out) = arb_math::mul_div_floor(reserve_in, rate_a_num, rate_a_den).ok() else {
        return Vec::new();
    };
    if reserve_in == 0 || reserve_out == 0 {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    let mut previous_mid_input = 0u128;
    for boundary in boundaries {
        // Refuse malformed/non-cumulative profiles instead of applying a
        // segment model to inconsistent liquidity topology.
        if previous_mid_input.checked_add(boundary.segment_input) != Some(boundary.cumulative_input)
        {
            previous_mid_input = boundary.cumulative_input;
            continue;
        }
        let lower_input = if previous_mid_input == 0 {
            Some(0)
        } else {
            // Floor keeps the starting point on or just before the prior
            // output boundary; the exact quote resolves the integer edge.
            let remaining = reserve_out.checked_sub(previous_mid_input);
            remaining.and_then(|remaining| {
                arb_math::mul_div_floor(reserve_in, previous_mid_input, remaining).ok()
            })
        };
        let Some(lower_input) = lower_input else {
            previous_mid_input = boundary.cumulative_input;
            continue;
        };
        let Some(current_input_reserve) = reserve_in.checked_add(lower_input) else {
            previous_mid_input = boundary.cumulative_input;
            continue;
        };
        let Some(output_before) =
            arb_math::mul_div_floor(reserve_out, lower_input, current_input_reserve).ok()
        else {
            previous_mid_input = boundary.cumulative_input;
            continue;
        };
        let Some(current_output_reserve) = reserve_out.checked_sub(output_before) else {
            previous_mid_input = boundary.cumulative_input;
            continue;
        };
        if boundary.marginal_rate.0 == 0 || boundary.marginal_rate.1 == 0 {
            previous_mid_input = boundary.cumulative_input;
            continue;
        }
        // A raw-token exchange rate may legitimately exceed one when mint
        // decimals differ; do not use Fraction::new's fee-fraction bound here.
        let bin_rate = Fraction {
            num: boundary.marginal_rate.0,
            den: boundary.marginal_rate.1,
        };
        if boundary.segment_output == 0 {
            previous_mid_input = boundary.cumulative_input;
            continue;
        }

        let model = SingleBinModel {
            amm: AmmLeg {
                reserve_in: current_input_reserve,
                reserve_out: current_output_reserve,
                fee: Fraction::ZERO,
            },
            bin: SingleBinLeg {
                rate: bin_rate,
                bin_out: boundary.segment_output,
                fee: Fraction::ZERO,
            },
            flash_fee,
        };
        if let Some(sizing) = optimal_single_bin_borrow(&model) {
            if let Some(total_input) = lower_input.checked_add(sizing.optimal_final) {
                if let Ok(amount) = u64::try_from(total_input) {
                    candidates.push(amount);
                    if amount > 0 {
                        candidates.push(amount - 1);
                    }
                    if amount < u64::MAX {
                        candidates.push(amount + 1);
                    }
                }
            }
        }
        previous_mid_input = boundary.cumulative_input;
    }
    candidates
}

/// Compute a finite sizing cap only from mechanisms with finite hydrated
/// liquidity. CPMM `absorbable_input` is a reserve scale, not a hard cap.
fn depth_cap_for_mechanisms(
    mechanism_a: PoolMechanism,
    depth_a: &PoolDepth,
    utilization_bps: u64,
    safety_bps: u64,
) -> u128 {
    let raw_cap = match mechanism_a {
        PoolMechanism::SingleBinLadder
        | PoolMechanism::ConcentratedTick
        | PoolMechanism::ConcentratedRange => depth_a.absorbable_input,
        // CPMM is asymptotic; the reserve-in reference amount is not a cap.
        // Unknown mechanisms also do not provide a proven finite upper bound.
        PoolMechanism::Unknown | PoolMechanism::ConstantProduct => u128::MAX,
    };
    // Scale the raw executable depth by the operator's utilization fraction
    // and the safety discount. Checked: on any overflow the tighter floor of
    // the two denominators wins via successive scaling; u128::MAX scaled
    // down stays far above any representable u64 loan amount.
    let utilization = arb_math::mul_div_ceil(
        raw_cap,
        u128::from(utilization_bps.clamp(1, 10_000)),
        10_000,
    )
    .unwrap_or(raw_cap);
    arb_math::mul_div_ceil(utilization, u128::from(safety_bps.clamp(1, 10_000)), 10_000)
        .unwrap_or(utilization)
}

/// Adaptive exact-evaluation budget for `max_candidates == 0`: grows with the
/// log2 of the domain width and is hard-clamped to `[64, 512]` so an
/// "unlimited" configuration can never cause uncontrolled CPU or memory use.
fn adaptive_candidate_budget(span: u64) -> usize {
    let span_bits = u64::BITS - span.max(1).leading_zeros();
    (64 + 16 * usize::try_from(span_bits).unwrap_or(28)).min(512)
}

/// Derive liquidity-aware sizing hints from the two legs' depth profiles.
///
/// - `depth_cap`: only a finite discrete depth bound on leg A. CPMM reserves
///   are asymptotic reference scales, and leg-B depth is not converted into a
///   hard loan cap using a marginal rate because that can understate required
///   input after price impact.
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
    utilization_bps: u64,
    safety_bps: u64,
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

    // `absorbable_input` is a finite working-set cap for discrete ladders.
    // For CPMM it is the reserve-in reference scale (the amount that extracts
    // half the output reserve), NOT a maximum executable input: the curve is
    // asymptotic. Never use a CPMM reference reserve as a hard loan-size cap.
    let depth_cap = depth_cap_for_mechanisms(
        dex.mechanism(&loop_def.pool_a, view),
        &depth_a,
        utilization_bps,
        safety_bps,
    );

    let mut boundary_candidates = Vec::new();
    let mut boundary_seen = HashSet::new();
    // Leg A boundaries are already denominated in loan-mint raw units.
    if let Some(boundaries) = dex.depth_boundaries(&loop_def.pool_a, view, dir_a.swap_for_y) {
        let mut previous = 0u64;
        for boundary in boundaries {
            if let Ok(amount) = u64::try_from(boundary.cumulative_input) {
                push_boundary_neighborhood(&mut boundary_candidates, &mut boundary_seen, amount);
                push_segment_midpoint(&mut boundary_candidates, previous, amount);
                previous = amount;
            }
        }
    }
    // Leg B boundaries are in mid-mint raw units. For a CPMM first leg,
    // invert its constant-product curve to map each mid-token boundary back
    // into loan-token input. Other mechanisms use a conservative linearized
    // mapping. Every mapped point is only a candidate; evaluate_loop re-quotes.
    let leg_b_boundaries = dex.depth_boundaries(&loop_def.pool_b, view, dir_b.swap_for_y);
    if let Some(boundaries) = leg_b_boundaries.as_ref() {
        let mut previous = 0u64;
        for boundary in boundaries {
            if let Some(amount) = estimate_input_for_output(
                dex.mechanism(&loop_def.pool_a, view),
                &depth_a,
                boundary.cumulative_input,
            ) {
                if let Ok(amount) = u64::try_from(amount) {
                    push_boundary_neighborhood(
                        &mut boundary_candidates,
                        &mut boundary_seen,
                        amount,
                    );
                    push_segment_midpoint(&mut boundary_candidates, previous, amount);
                    previous = amount;
                }
            }
        }
    }
    boundary_candidates.sort_unstable();
    boundary_candidates.dedup();

    let analytic_estimate =
        closed_form_single_bin_estimate(loop_def, dex, flash_source, view, &depth_a, &depth_b)
            .or_else(|| equalization_estimate(&depth_a, &depth_b));
    let segment_analytic_candidates =
        leg_b_boundaries
            .as_ref()
            .map_or_else(Vec::new, |boundaries| {
                build_segment_analytic_candidates(
                    loop_def,
                    dex,
                    flash_source,
                    view,
                    &depth_a,
                    boundaries,
                )
            });
    Some(SizingHint {
        depth_cap,
        analytic_estimate,
        boundary_candidates,
        segment_analytic_candidates,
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
    let flash_fee =
        known_flash_fee_fraction(flash_source.flash_fee_fraction(&loop_def.flash_reserve, view))?;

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
pub(crate) fn generate_candidates(lo: u64, hi: u64, budget: usize) -> Vec<u64> {
    if lo == hi {
        return vec![lo];
    }

    let budget = budget.max(2);
    let span = u128::from(hi - lo);
    let cardinality = span + 1;

    // Exhaustively inspect small integer domains whenever the evaluation
    // budget covers every raw-unit amount; wider domains remain bounded.
    if cardinality <= budget as u128 {
        return (lo..=hi).collect();
    }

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
    use std::collections::HashSet;

    #[test]
    fn scored_objective_prefers_expected_value_then_net_profit() {
        assert!(is_better_score((60, 10), Some((50, 100_000))));
        assert!(is_better_score((60, 11), Some((60, 10))));
        assert!(!is_better_score((60, 10), Some((60, 10))));
        assert!(!is_better_score((59, i128::MAX), Some((60, i128::MIN))));
        assert!(is_better_score((i128::MIN, i128::MIN), None));
    }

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
    fn candidates_are_exhaustive_when_budget_covers_small_integer_domain() {
        for (lo, hi) in [(1, 2), (10, 25), (u64::MAX - 7, u64::MAX)] {
            let expected: Vec<u64> = (lo..=hi).collect();
            assert_eq!(generate_candidates(lo, hi, expected.len()), expected);
        }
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

    #[test]
    fn boundary_candidates_include_both_sides_and_deduplicate() {
        let mut values = Vec::new();
        let mut seen = HashSet::new();
        push_boundary_neighborhood(&mut values, &mut seen, 100);
        push_boundary_neighborhood(&mut values, &mut seen, 100);
        assert_eq!(values, vec![99, 100, 101]);
    }

    #[test]
    fn cpmm_boundary_mapping_inverts_constant_product_curve() {
        // Reserves 1,000 input / 2,000 output: output=500 requires input=333.34,
        // conservatively rounded up to 334 raw units.
        let d = depth((2, 1), 1_000, 1_000, 25);
        assert_eq!(
            estimate_input_for_output(PoolMechanism::ConstantProduct, &d, 500),
            Some(334)
        );
    }

    #[test]
    fn cpmm_boundary_mapping_rejects_asymptote() {
        let d = depth((2, 1), 1_000, 1_000, 25);
        assert_eq!(
            estimate_input_for_output(PoolMechanism::ConstantProduct, &d, 2_000),
            None
        );
    }

    #[test]
    fn candidate_priority_keeps_analytic_before_grid_fill() {
        let global = generate_candidates(1, 1_000, 16);
        let (values, total) =
            prioritize_candidates(1, 1_000, 3, Some(777), &[], &[300, 600], &global);
        assert_eq!(values, vec![1, 1_000, 777]);
        assert!(total > values.len());
    }

    #[test]
    fn segment_analytic_candidates_are_sampled_before_global_grid() {
        let global = generate_candidates(1, 10_000, 32);
        let segment = [400, 500, 600, 700, 800, 900];
        let (values, _) = prioritize_candidates(1, 10_000, 8, None, &segment, &[], &global);
        assert_eq!(values.first(), Some(&1));
        assert_eq!(values.get(1), Some(&10_000));
        assert!(values.contains(&400));
        assert!(values.contains(&700));
    }

    #[test]
    fn candidate_priority_samples_boundaries_without_losing_endpoints() {
        let global = generate_candidates(1, 10_000, 32);
        let boundaries: Vec<u64> = (100..=9_900).step_by(100).collect();
        let (values, _) = prioritize_candidates(1, 10_000, 12, None, &[], &boundaries, &global);
        assert_eq!(values.first(), Some(&1));
        assert_eq!(values.get(1), Some(&10_000));
        assert!(values.len() <= 12);
        assert!(values.iter().any(|v| *v >= 100 && *v <= 9_900));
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
    fn cpmm_reference_reserve_is_not_a_hard_depth_cap() {
        let a = depth((2, 1), 1_000, 100, 25);
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::ConstantProduct, &a, 10_000, 10_000),
            u128::MAX
        );
    }

    #[test]
    fn depth_cap_scales_with_utilization_and_safety_bps() {
        let a = depth((2, 1), 1_000, 100, 25);
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::SingleBinLadder, &a, 10_000, 10_000),
            1_000
        );
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::SingleBinLadder, &a, 5_000, 10_000),
            500
        );
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::SingleBinLadder, &a, 5_000, 8_000),
            400
        );
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::SingleBinLadder, &a, 2_500, 8_000),
            200
        );
    }

    #[test]
    fn adaptive_budget_is_bounded_and_grows_with_domain_width() {
        assert!(adaptive_candidate_budget(0) <= 512);
        assert_eq!(adaptive_candidate_budget(u64::MAX), 512);
        let small = adaptive_candidate_budget(1_000);
        let large = adaptive_candidate_budget(1_000_000_000_000);
        assert!(small < large);
        assert!(small >= 64);
        assert!(large <= 512);
    }

    #[test]
    fn hydrated_discrete_leg_a_provides_a_finite_depth_cap() {
        let a = depth((2, 1), 1_000, 100, 25);
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::SingleBinLadder, &a, 10_000, 10_000),
            1_000
        );
    }

    #[test]
    fn concentrated_range_has_a_finite_range_endpoint_cap() {
        let a = depth((2, 1), 1_000, 100, 25);
        assert_eq!(
            depth_cap_for_mechanisms(PoolMechanism::ConcentratedRange, &a, 10_000, 10_000),
            1_000
        );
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

    #[test]
    fn unavailable_flash_fee_is_not_treated_as_zero_for_analytic_hints() {
        assert!(known_flash_fee_fraction(None).is_none());
        assert!(known_flash_fee_fraction(Some((0, 1))).is_some());
        assert!(known_flash_fee_fraction(Some((1, 0))).is_none());
    }
}

#[cfg(test)]
mod token_extension_rejection_tests {
    use super::is_size_invariant_token_extension_error;
    use arb_errors::{ArbError, RiskRejection};

    #[test]
    fn token_extension_errors_are_not_retried_for_more_loan_sizes() {
        let active_hook = ArbError::Risk(RiskRejection::PoolState(
            "mint has a transfer-hook extension; hooks are not supported".into(),
        ));
        let unknown_extension = ArbError::Risk(RiskRejection::PoolState(
            "mint has unsupported Token-2022 extension ConfidentialTransferMint".into(),
        ));
        let amount_failure = ArbError::Protocol("amount exceeds available liquidity".into());
        assert!(is_size_invariant_token_extension_error(&active_hook));
        assert!(is_size_invariant_token_extension_error(&unknown_extension));
        assert!(!is_size_invariant_token_extension_error(&amount_failure));
    }
}
