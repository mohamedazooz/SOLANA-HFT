use super::evaluation::{evaluate_multi_hop_route, evaluate_multi_hop_route_validated};
use super::multi_hop_sizing::{
    optimize_multi_hop_loan_amount_scored_with_impact_limit, MultiHopSizingReport,
};
use super::topology::{MultiHopArbPlan, MultiHopRoute};
use crate::{convert_costs_conservative, optimizer::SizingBounds, ExternalCosts};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_types::SnapshotView;

/// Result of [`converge_multi_hop_tip_with_sizing`].
#[derive(Debug, Clone)]
pub struct MultiHopTipConvergence {
    /// Converged best plan, priced at `tip_lamports`.
    pub plan: MultiHopArbPlan,
    /// Converged Jito tip (lamports) the returned plan was priced with.
    pub tip_lamports: u64,
    /// Candidates evaluated by the last sizing pass.
    pub candidates_evaluated: usize,
    /// Infeasible candidates in the last sizing pass.
    pub candidates_infeasible: usize,
    /// Exact candidates rejected by the configured per-hop price-impact cap.
    pub price_impact_rejected: usize,
    /// Exact candidates rejected because one or more hop impact values were unknown.
    pub price_impact_unknown: usize,
    /// Re-sizing passes executed (0 when the initial sizing already converged).
    pub passes: usize,
    /// Number of exact adapter curve segments composed by the analytical solver.
    pub analytical_curve_segments: usize,
    /// Exact-quote seed from the segmented analytical maximizer, when proven.
    pub analytical_seed: Option<u64>,
    /// True only when the analytical solver proved the continuous-model maximum.
    /// Does not assert exhaustive optimality across integer quote-rounding plateaus.
    pub continuous_model_maximum_proven: bool,
    /// Full exact-quote evaluation budget for the last sizing pass.
    pub evaluation_budget: usize,
    /// True when the exact-quote evaluation budget was consumed.
    pub evaluation_budget_exhausted: bool,
}

/// State and policy inputs for one bounded exact-quote multi-hop sizing pass.
pub struct MultiHopAnalyticalRequest<'a> {
    /// Route to size.
    pub route: &'a MultiHopRoute,
    /// Flash-loan source consulted for fee terms at each candidate size.
    pub flash_source: &'a dyn FlashLoanSource,
    /// DEX adapter providing exact quotes for every hop.
    pub dex: &'a dyn DexAdapter,
    /// Consistent snapshot all quotes in this pass are read from.
    pub view: &'a SnapshotView,
    /// Loan-size domain for the sizing passes.
    pub bounds: SizingBounds,
    /// Mutable external costs, repriced in place as the tip converges (`tip_lamports` is written back).
    pub costs: &'a mut ExternalCosts,
    /// Optional profit-share tip policy driving the convergence.
    pub tip_policy: Option<crate::analytical::ProfitSharePolicy>,
}

/// Fast multi-hop sizing: proven analytical maximizer plus at most 9 exact
/// route quotes at its raw-unit neighbors, ranked by the caller's score and
/// per-hop price-impact cap with exactly the legacy search's semantics.
/// Falls back to the bounded legacy search capped at
/// `FAST_SIZING_FALLBACK_BUDGET` evaluations when the analytical solver
/// cannot prove a maximum or every neighbor quote is infeasible/rejected.
#[allow(clippy::too_many_arguments)]
pub fn optimize_multi_hop_loan_amount_fast_scored_with_impact_limit<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
    price_impact_limit_bps: Option<u32>,
    score: F,
) -> ArbResult<MultiHopSizingReport>
where
    F: Fn(&MultiHopArbPlan) -> (i128, i128),
{
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid multi-hop sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let lo = bounds.min_loan_amount;
    let hi = match flash_source.flash_loan_max_amount(&route.flash_reserve, view) {
        Some(avail) => avail.min(bounds.max_loan_amount),
        None => bounds.max_loan_amount,
    };
    if hi >= lo {
        let hops = route
            .hops
            .iter()
            .map(|hop| crate::analytical::AnalyticalHop {
                pool: hop.pool,
                swap_for_y: hop.direction.swap_for_y,
            })
            .collect::<Vec<_>>();
        let analytic = costs
            .total_lamports()
            .ok()
            .and_then(|total| {
                convert_costs_conservative(total, &route.loan_mint, costs.raw_per_lamport).ok()
            })
            .and_then(|fixed_external_cost_raw| {
                crate::analytical::optimize_analytical_route_best_effort(
                    crate::analytical::AnalyticalRouteRequest {
                        hops: &hops,
                        flash_reserve: &route.flash_reserve,
                        flash_source,
                        dex,
                        view,
                        min_loan_amount: lo,
                        max_loan_amount: hi,
                        fixed_external_cost_raw,
                        tip_policy: None,
                    },
                )
                .ok()
            });
        if let Some(sizing) = analytic {
            let root = sizing.loan_amount;
            if (lo..=hi).contains(&root) {
                let mut best_plan: Option<MultiHopArbPlan> = None;
                let mut best_key: Option<(bool, i128, i128)> = None;
                let mut evaluated = 0usize;
                let mut infeasible = 0usize;
                let mut price_impact_rejected = 0usize;
                let mut price_impact_unknown = 0usize;
                let mut min_profitable: Option<u64> = None;
                let mut max_profitable: Option<u64> = None;
                let mut max_safe = 0u64;
                let mut best_origin: &'static str = "analytical_neighbor";
                // Phase 21: always probe the domain boundaries alongside the
                // analytical neighbors. Interior optima are not guaranteed
                // (tick/bin/fee-tier discontinuities), and the boundary
                // candidates cost at most two extra exact quotes.
                let mut probe_amounts: Vec<(u64, &'static str)> =
                    crate::optimizer::neighbor_amounts(root, lo, hi)
                        .into_iter()
                        .map(|amount| (amount, "analytical_neighbor"))
                        .collect();
                if !probe_amounts.iter().any(|(amount, _)| *amount == lo) {
                    probe_amounts.push((lo, "boundary_min"));
                }
                if !probe_amounts.iter().any(|(amount, _)| *amount == hi) {
                    probe_amounts.push((hi, "boundary_max"));
                }
                for (amount, origin) in probe_amounts {
                    let plan = match evaluate_multi_hop_route_validated(
                        route,
                        flash_source,
                        dex,
                        view,
                        amount,
                        costs,
                    ) {
                        Ok(plan) => plan,
                        Err(_) => {
                            infeasible += 1;
                            continue;
                        }
                    };
                    evaluated += 1;
                    if let Some(limit_bps) = price_impact_limit_bps {
                        let impacts = plan
                            .legs
                            .iter()
                            .map(|leg| leg.price_impact_bps)
                            .collect::<Vec<_>>();
                        match crate::risk::check_price_impact_bps(
                            &impacts,
                            plan.route.hops.len(),
                            limit_bps,
                        ) {
                            Err(arb_errors::RiskRejection::PriceImpactLimit { .. }) => {
                                price_impact_rejected += 1;
                                infeasible += 1;
                                continue;
                            }
                            Err(arb_errors::RiskRejection::PriceImpactUnavailable { .. }) => {
                                price_impact_unknown += 1;
                                infeasible += 1;
                                continue;
                            }
                            Err(_) => {
                                infeasible += 1;
                                continue;
                            }
                            Ok(_) => {}
                        }
                    }
                    max_safe = max_safe.max(amount);
                    let (expected_value, scored_net) = score(&plan);
                    if scored_net > 0 {
                        min_profitable = Some(min_profitable.map_or(amount, |m| m.min(amount)));
                        max_profitable = Some(max_profitable.map_or(amount, |m| m.max(amount)));
                    }
                    let key = if scored_net > 0 {
                        (true, scored_net, expected_value)
                    } else {
                        (false, i128::MIN, scored_net)
                    };
                    let better = match (best_key, best_plan.as_ref()) {
                        (Some(best), Some(plan_best)) => {
                            key > best || (key == best && amount < plan_best.loan_amount)
                        }
                        _ => true,
                    };
                    if better {
                        best_key = Some(key);
                        best_origin = origin;
                        best_plan = Some(plan);
                    }
                }
                // RC-02: only a proven analytical maximum may terminate the
                // search after the 9 neighbor probes. An unproven (partial
                // coverage) root must fall through to the bounded fallback
                // search below instead of accepting its edge as the peak.
                if let Some(plan) = best_plan.filter(|_| sizing.continuous_model_maximum_proven) {
                    let (_, scored_net_profit) = score(&plan);
                    return Ok(MultiHopSizingReport {
                        plan,
                        min_profitable_input: min_profitable,
                        max_profitable_input: max_profitable,
                        best_net_after_fees: scored_net_profit,
                        max_safe_input: max_safe,
                        evaluated,
                        infeasible,
                        price_impact_rejected,
                        price_impact_unknown,
                        analytical_seed: Some(root),
                        continuous_model_maximum_proven: sizing.continuous_model_maximum_proven,
                        evaluation_budget: evaluated.saturating_add(infeasible),
                        evaluation_budget_exhausted: false,
                        boundaries_complete: false,
                        analytical_curve_segments: sizing.curve_segments,
                        selection_reason: best_origin,
                    });
                }
            }
        }
    }
    let fallback_budget = if max_candidates == 0 {
        crate::optimizer::FAST_SIZING_FALLBACK_BUDGET
    } else {
        max_candidates.clamp(1, crate::optimizer::FAST_SIZING_FALLBACK_MAX_BUDGET)
    };
    optimize_multi_hop_loan_amount_scored_with_impact_limit(
        route,
        flash_source,
        dex,
        view,
        bounds,
        fallback_budget,
        costs,
        price_impact_limit_bps,
        score,
    )
}

/// Analytical multi-hop sizing followed by exactly one authoritative route
/// quote. The tip is computed from analytical gross profit; it is a monotone
/// function of profit (bounded bps with a floor/cap), so it cannot change the
/// maximizing principal. Network and priority fees are fixed for this built
/// transaction and likewise do not move the derivative root.
pub fn converge_multi_hop_tip_analytical(
    request: MultiHopAnalyticalRequest<'_>,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
) -> ArbResult<MultiHopTipConvergence> {
    let MultiHopAnalyticalRequest {
        route,
        flash_source,
        dex,
        view,
        bounds,
        costs,
        tip_policy,
    } = request;
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid analytical multi-hop bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let hops = route
        .hops
        .iter()
        .map(|hop| crate::analytical::AnalyticalHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        })
        .collect::<Vec<_>>();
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
        &route.loan_mint,
        costs.raw_per_lamport,
    )?;
    let sizing =
        crate::analytical::optimize_analytical_route(crate::analytical::AnalyticalRouteRequest {
            hops: &hops,
            flash_reserve: &route.flash_reserve,
            flash_source,
            dex,
            view,
            min_loan_amount: bounds.min_loan_amount,
            max_loan_amount: bounds.max_loan_amount,
            fixed_external_cost_raw,
            tip_policy,
        })?;
    let modeled_tip_lamports = compute_tip(sizing.modeled_gross_profit_raw)?;
    costs.tip_lamports = modeled_tip_lamports;
    let mut plan =
        evaluate_multi_hop_route(route, flash_source, dex, view, sizing.loan_amount, costs)?;
    // Correct an integer-rounding difference using the exact selected-size
    // quote. This reprices a fixed cost; it never re-sizes or re-quotes.
    let tip_lamports = compute_tip(plan.gross_profit_raw)?;
    if tip_lamports != costs.tip_lamports {
        costs.tip_lamports = tip_lamports;
        plan.reprice_external_costs(costs)?;
    }
    Ok(MultiHopTipConvergence {
        plan,
        tip_lamports,
        candidates_evaluated: 1,
        candidates_infeasible: 0,
        price_impact_rejected: 0,
        price_impact_unknown: 0,
        passes: 0,
        analytical_curve_segments: sizing.curve_segments,
        analytical_seed: Some(sizing.loan_amount),
        continuous_model_maximum_proven: sizing.continuous_model_maximum_proven,
        evaluation_budget: 1,
        evaluation_budget_exhausted: false,
    })
}

/// Re-size a multi-hop plan under tip-inclusive costs until the tip implied by
/// the plan's gross profit equals the modeled tip in `costs.tip_lamports`.
///
/// The caller sizes initially with its current `costs.tip_lamports` (usually 0),
/// then each pass derives the tip from the re-sized plan's gross profit, stores
/// it in `costs`, and re-sizes. The tip depends only on gross profit, so the
/// ordinary case converges in one or two passes; `max_passes` bounds the loop
/// and non-convergence fails closed instead of returning a plan whose cost
/// model disagrees with the charged tip. The returned plan is re-evaluated at
/// the winning amount under the final costs.
#[allow(clippy::too_many_arguments)]
pub fn converge_multi_hop_tip_with_sizing(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &mut ExternalCosts,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
    max_passes: usize,
) -> ArbResult<MultiHopTipConvergence> {
    converge_multi_hop_tip_with_sizing_scored(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        compute_tip,
        max_passes,
        |plan, _modeled_tip| (plan.net_profit_raw, plan.net_profit_raw),
    )
}

/// Dynamic-tip convergence with a caller-supplied score. The current modeled
/// tip is passed to the scorer so it can compare a candidate tip without
/// double-subtracting the tip already included in the quote's net profit.
#[allow(clippy::too_many_arguments)]
pub fn converge_multi_hop_tip_with_sizing_scored<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &mut ExternalCosts,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
    max_passes: usize,
    score: F,
) -> ArbResult<MultiHopTipConvergence>
where
    F: Fn(&MultiHopArbPlan, u64) -> (i128, i128),
{
    converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        compute_tip,
        max_passes,
        None,
        score,
    )
}

/// Dynamic-tip convergence with an exact-quote per-hop price-impact constraint.
/// Each sizing pass re-applies the same cap after repricing tip-inclusive costs.
#[allow(clippy::too_many_arguments)]
pub fn converge_multi_hop_tip_with_sizing_scored_and_impact_limit<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &mut ExternalCosts,
    compute_tip: impl Fn(i128) -> ArbResult<u64>,
    max_passes: usize,
    price_impact_limit_bps: Option<u32>,
    score: F,
) -> ArbResult<MultiHopTipConvergence>
where
    F: Fn(&MultiHopArbPlan, u64) -> (i128, i128),
{
    let size = |costs: &ExternalCosts| {
        let modeled_tip_lamports = costs.tip_lamports;
        optimize_multi_hop_loan_amount_fast_scored_with_impact_limit(
            route,
            flash_source,
            dex,
            view,
            bounds,
            max_candidates,
            costs,
            price_impact_limit_bps,
            |plan| score(plan, modeled_tip_lamports),
        )
    };
    let mut sizing = size(costs)?;
    let mut plan = sizing.plan;
    let mut tip = compute_tip(plan.gross_profit_raw)?;
    let mut passes = 0usize;
    while tip != costs.tip_lamports {
        if passes >= max_passes {
            return Err(ArbError::Optimizer(format!(
                "dynamic tip did not converge with multi-hop sizing after {passes} passes (tip {} -> {tip})",
                costs.tip_lamports
            )));
        }
        passes += 1;
        costs.tip_lamports = tip;
        sizing = size(costs)?;
        plan = sizing.plan;
        tip = compute_tip(plan.gross_profit_raw)?;
    }
    // Reuse `plan` directly: `optimize_multi_hop_loan_amount_scored_with_impact_limit`
    // already re-quoted the winning loan amount against the converged `costs`,
    // and `tip == costs.tip_lamports` holds upon loop exit. Avoiding a third
    // full-route quote removes redundant latency with identical semantics.
    Ok(MultiHopTipConvergence {
        plan,
        tip_lamports: tip,
        candidates_evaluated: sizing.evaluated,
        candidates_infeasible: sizing.infeasible,
        price_impact_rejected: sizing.price_impact_rejected,
        price_impact_unknown: sizing.price_impact_unknown,
        passes,
        analytical_curve_segments: sizing.analytical_curve_segments,
        analytical_seed: sizing.analytical_seed,
        continuous_model_maximum_proven: sizing.continuous_model_maximum_proven,
        evaluation_budget: sizing.evaluation_budget,
        evaluation_budget_exhausted: sizing.evaluation_budget_exhausted,
    })
}
