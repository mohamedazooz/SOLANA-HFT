//! Bounded loan-size search (docs/04): `A* = argmax_A net_X(A)`.
//!
//! DLMM profit as a function of loan size is NOT assumed unimodal or smooth
//! (bin boundaries and dynamic fees create discontinuities). The search is a
//! bounded candidate evaluation over the full caller domain: inverted
//! breakpoints, both integer neighbors, interior interval samples, a
//! multiplicatively spaced global grid, then a shrinking-step local refinement
//! around the best feasible candidate. Depth is a reported hint, not a search
//! ceiling. Every evaluation budget unit is spent on a full `evaluate_loop`;
//! infeasible candidates are counted and recorded, never silently dropped.
//! The total number of evaluations is capped by the caller's budget.
//!
//! After the max-net search, a caller that knows a landing probability may
//! re-rank the best `K` evaluated sizes by `EV = P(land) × scored_net`. EV
//! never admits a size whose scored net is `<= 0` or below the profit floor.

use crate::evaluation::{expected_value, marginal_spread_filter, SpreadVerdict};
use crate::segments::{
    collect_breakpoints_into, interval_interior_samples_into, BreakpointCollection, SegmentHop,
    INTERVAL_SAMPLES_PER_INTERVAL, MAX_INTERVAL_SAMPLES,
};
use crate::single_bin::{
    optimal_single_bin_borrow, AmmLeg, Fraction, SingleBinLeg, SingleBinModel,
};
use crate::{
    convert_costs_conservative, derive_leg_direction, evaluate_loop, evaluate_loop_with_directions,
    probe_loop_economics, resolve_loop_directions, ArbLoop, ArbPlan, ExternalCosts,
};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{
    AnalyticCurveSegment, DexAdapter, FlashLoanSource, PoolDepth, PoolMechanism,
};
use arb_types::SnapshotView;
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use solana_pubkey::Pubkey;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// DAMM v2 compounding pools report `ConstantProduct`, but this seed is
/// CPMM-only. Skip when the pool account owner is the DAMM v2 program.
const DAMM_V2_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG");

fn is_size_invariant_token_extension_error(error: &ArbError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("transfer-hook extension")
        || message.contains("unsupported token-2022 extension")
}

/// Errors that cannot be cured by probing another loan size.
///
/// Token-extension rejections hold for every input size. Empty-liquidity /
/// missing-bin-array / missing-tick errors are only treated as terminal across
/// the whole search once the smallest allowed loan size fails, so a large
/// candidate exceeding pool depth can still fall back to smaller amounts.
pub(crate) fn is_size_invariant_quote_error(
    error: &ArbError,
    amount: u64,
    min_loan_amount: u64,
) -> bool {
    if is_size_invariant_token_extension_error(error) {
        return true;
    }
    if amount > min_loan_amount {
        return false;
    }
    let message = error.to_string().to_ascii_lowercase();
    message.contains("pool out of liquidity")
        || message.contains("no bin array with liquidity")
        || message.contains("no initialized tick in range")
        || message.contains("insufficient bin array")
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
    /// Loan-size domain searched by this sizing run.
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
    /// External lamport costs converted and deducted in every candidate objective.
    pub costs: &'a ExternalCosts,
    /// Caller scoring function applied to each feasible candidate value to rank it.
    pub score: F,
}

/// A deterministic lexicographic candidate comparison. Expected value is
/// the primary objective; conservative net profit breaks exact EV ties.
/// Exercised by unit tests; the production winner check below uses the
/// principal-tie-breaking variant, so this helper is test-only in practice.
#[allow(dead_code)]
fn is_better_score(candidate: (i128, i128), current: Option<(i128, i128)>) -> bool {
    current.is_none_or(|best| candidate > best)
}

/// Canonical candidate winner check: higher `(ev, conservative_net)` wins,
/// breaking exact score ties by preferring the **smaller** borrow principal.
fn is_better_candidate(
    candidate_score: (i128, i128),
    candidate_amount: u64,
    current_score: Option<(i128, i128)>,
    current_amount: Option<u64>,
) -> bool {
    match (current_score, current_amount) {
        (Some(best_score), Some(best_amount)) => {
            candidate_score > best_score
                || (candidate_score == best_score && candidate_amount < best_amount)
        }
        _ => true,
    }
}

/// Reusable scratch buffers for allocation-free steady-state borrow sizing.
/// Safe across threads (pass per-thread or per-worker `&mut SizingScratch`).
#[derive(Debug, Default, Clone)]
pub struct SizingScratch {
    breakpoints: Vec<u64>,
    inverted_breakpoints: Vec<u64>,
    boundary_candidates: Vec<u64>,
    interval_knots: Vec<u64>,
    knots_tmp: Vec<u64>,
    interval_samples: Vec<u64>,
    segment_analytic: Vec<u64>,
    global_candidates: Vec<u64>,
    candidates: Vec<u64>,
    geo_intervals: Vec<(u64, u64)>,
    seen_amounts: HashSet<u64>,
    seen_tmp: HashSet<u64>,
    boundary_seen: HashSet<u64>,
    evaluated_sizes: Vec<(u64, i128)>,
    sorted_evals: Vec<(u64, (i128, i128))>,
    secondary_peaks: Vec<(u64, i128)>,
    infeasible_reason_counts: HashMap<String, usize>,
}

impl SizingScratch {
    /// Empty scratch buffers (equivalent to `Default::default()`).
    pub fn new() -> Self {
        Self::default()
    }

    fn reset(&mut self) {
        self.breakpoints.clear();
        self.inverted_breakpoints.clear();
        self.boundary_candidates.clear();
        self.interval_knots.clear();
        self.knots_tmp.clear();
        self.interval_samples.clear();
        self.segment_analytic.clear();
        self.global_candidates.clear();
        self.candidates.clear();
        self.geo_intervals.clear();
        self.seen_amounts.clear();
        self.seen_tmp.clear();
        self.boundary_seen.clear();
        self.evaluated_sizes.clear();
        self.sorted_evals.clear();
        self.secondary_peaks.clear();
        self.infeasible_reason_counts.clear();
    }
}

thread_local! {
    static THREAD_SIZING_SCRATCH: RefCell<SizingScratch> = RefCell::new(SizingScratch::new());
}

fn with_sizing_scratch<R>(f: impl FnOnce(&mut SizingScratch) -> R) -> R {
    THREAD_SIZING_SCRATCH.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            f(&mut guard)
        } else {
            let mut local = SizingScratch::new();
            f(&mut local)
        }
    })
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
    /// Depth-derived hint, reported when narrower than the caller's
    /// `max_loan_amount`: a finite input-side boundary on leg A, denominated
    /// in loan-mint units. This is not a search ceiling. Leg-B depth is not
    /// converted using a marginal rate.
    pub depth_capped_max: Option<u64>,
    /// Linearized price-equalization estimate probed as a warm-start
    /// candidate (exact-integer Q64.64 computation; advisory only).
    pub analytic_estimate: Option<u64>,
    /// Smallest evaluated feasible loan amount with a positive primary score after any dynamic tip.
    pub min_profitable_input: Option<u64>,
    /// Largest evaluated size whose scored net after tip is strictly positive.
    pub max_profitable_input: Option<u64>,
    /// Winning scored net after pool fees, flash fee, network costs, and tip.
    pub best_net_after_fees: i128,
    /// Largest successfully evaluated loan amount inside the caller bounds.
    pub max_safe_input: u64,
    /// End-to-end optimizer wall time, including depth hints and exact quotes.
    pub elapsed_ns: u64,
    /// True when the winning amount came from an interior exact-quote probe
    /// between two neighboring real breakpoints.
    pub refined: bool,
    /// True when segment boundary collection was truncated by an adapter buffer
    /// or route breakpoint cap, so global optimality over all segments cannot
    /// be claimed from boundaries alone.
    pub boundaries_truncated: bool,
    /// True when at least one hop reported unsupported boundary enumeration,
    /// so `boundaries_complete` is `false` even if `0` boundaries were returned.
    pub boundaries_unsupported: bool,
    /// True when all hops supported boundary enumeration without truncation.
    pub boundaries_complete: bool,
    /// True ONLY when global optimality over the domain is justified
    /// (exhaustive evaluation of the feasible domain, or complete boundaries
    /// with verified-unimodal single-segment convergence and zero skipped
    /// candidates). Always false when boundary coverage is incomplete.
    pub globally_optimal: bool,
    /// Compact feasible search results: `(loan_amount, scored_net)`. Bounded
    /// by the evaluation budget. Used to re-rank the best K sizes by EV.
    pub evaluated_sizes: Vec<(u64, i128)>,
}

/// Maximum number of max-net feasible sizes re-ranked by landing-adjusted EV.
pub const LANDING_EV_RERANK_K: usize = 8;

/// Resolve landing probability for one candidate bid (`priority + tip`).
///
/// Tracker probability wins when present. Otherwise `landing_prior_bps / 10_000`.
/// `None` means neither source is available.
pub fn resolve_landing_probability<P>(
    bid_lamports: u64,
    tracker_probability: Option<&P>,
    landing_prior_bps: Option<u16>,
) -> Option<(u128, u128)>
where
    P: Fn(u64) -> Option<(u128, u128)>,
{
    if let Some(tracker) = tracker_probability {
        if let Some(probability) = tracker(bid_lamports) {
            return Some(probability);
        }
    }
    landing_prior_bps
        .filter(|bps| *bps <= 10_000)
        .map(|bps| (u128::from(bps), 10_000))
}

/// Best `K` feasible sizes by scored net, with `K = min(8, evaluated)`.
pub fn top_k_evaluated_sizes(
    evaluated_sizes: &[(u64, i128)],
    evaluated: usize,
) -> Vec<(u64, i128)> {
    let k = LANDING_EV_RERANK_K
        .min(evaluated)
        .min(evaluated_sizes.len());
    if k == 0 {
        return Vec::new();
    }
    let mut ranked = evaluated_sizes.to_vec();
    ranked.sort_unstable_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    ranked.truncate(k);
    ranked
}

/// Among candidates with `scored_net > 0`, pick highest EV and break ties by
/// scored net. Returns `None` when no candidate is strictly profitable.
pub fn select_landing_ev_winner(candidates: &[(u64, i128, i128)]) -> Option<(u64, i128, i128)> {
    candidates
        .iter()
        .copied()
        .filter(|(_, scored_net, _)| *scored_net > 0)
        .max_by(|left, right| {
            left.2
                .cmp(&right.2)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| right.0.cmp(&left.0))
        })
}

impl SizingReport {
    /// Return a borrow amount only when the best evaluated plan is strictly
    /// profitable after every cost supplied to the optimizer, including the
    /// scored dynamic tip. Callers must separately verify that their external
    /// cost inputs are complete. A zero/negative best plan is diagnostic data,
    /// never a sizing recommendation.
    pub fn profitable_loan_amount(&self) -> Option<u64> {
        (self.best_net_after_fees > 0).then_some(self.plan.loan_amount)
    }

    /// Whether every point in the generated candidate set received an exact
    /// quote evaluation. This does not imply every integer in the full
    /// u64-sized domain was exhaustively searched.
    pub fn candidate_set_fully_evaluated(&self) -> bool {
        self.skipped_by_budget == 0
    }
}

/// Shared analytical solve for the two-leg loop: derives leg directions,
/// converts fixed external costs (excluding any modeled dynamic tip) into
/// loan-mint raw units, and runs the segmented-curve solver. `best_effort`
/// returns the proven maximizer even when modeled profit is not positive.
#[allow(clippy::too_many_arguments)]
fn solve_analytical_loop(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    costs: &ExternalCosts,
    tip_policy: Option<crate::analytical::ProfitSharePolicy>,
    best_effort: bool,
) -> ArbResult<crate::analytical::AnalyticalSizing> {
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
    let request = crate::analytical::AnalyticalRouteRequest {
        hops: &analytic_hops,
        flash_reserve: &loop_def.flash_reserve,
        flash_source,
        dex,
        view,
        min_loan_amount: bounds.min_loan_amount,
        max_loan_amount: bounds.max_loan_amount,
        fixed_external_cost_raw,
        tip_policy,
    };
    if best_effort {
        crate::analytical::optimize_analytical_route_best_effort(request)
    } else {
        crate::analytical::optimize_analytical_route(request)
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
    let analytic = solve_analytical_loop(
        loop_def,
        flash_source,
        dex,
        view,
        bounds,
        costs,
        tip_policy,
        false,
    )?;
    let plan = evaluate_loop(
        loop_def,
        flash_source,
        dex,
        view,
        analytic.loan_amount,
        costs,
    )?;
    let net_positive = plan.net_profit_raw > 0;
    let best_net_after_fees = plan.net_profit_raw;
    Ok(SizingReport {
        plan,
        evaluated: 1,
        infeasible: 0,
        skipped_by_budget: 0,
        total_candidates: 1,
        depth_capped_max: None,
        analytic_estimate: Some(analytic.loan_amount),
        min_profitable_input: net_positive.then_some(analytic.loan_amount),
        max_profitable_input: net_positive.then_some(analytic.loan_amount),
        best_net_after_fees,
        max_safe_input: analytic.loan_amount,
        elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        refined: false,
        boundaries_truncated: false,
        boundaries_unsupported: false,
        boundaries_complete: true,
        globally_optimal: false,
        evaluated_sizes: vec![(analytic.loan_amount, best_net_after_fees)],
    })
}

/// Exact-quote budget of the legacy bounded search used only as the fast
/// path's fallback when no proven analytical maximizer exists.
pub const FAST_SIZING_FALLBACK_BUDGET: usize = 48;
/// Upper bound honored for a caller-supplied fallback budget (RC-02): the
/// scanner configures up to 2,048 evaluations (`SCAN_MAX_LOAN_SIZE_EVALUATIONS`);
/// the fast path must honor that request (capped here for safety) instead of
/// silently clamping every caller to [`FAST_SIZING_FALLBACK_BUDGET`]. A
/// `max_candidates` of 0 still selects the 48-evaluation default.
pub const FAST_SIZING_FALLBACK_MAX_BUDGET: usize = 2_048;
/// Exact quotes probed on the analytical fast path: the continuous root and
/// its ±1..±4 raw-unit neighbors (integer rounding can shift the exact
/// argmax by a few raw units; `evaluated + infeasible` never exceeds 9).
pub const FAST_SIZING_MAX_QUOTES: usize = 9;

/// Fast production sizing: proven analytical maximizer plus at most 9 exact
/// quotes at the root's raw-unit neighbors, scored identically to
/// [`optimize_loan_amount_with_tip`] (pool fees inside the quotes, Kamino
/// flash fee and minimum, fixed external costs, dynamic Jito tip). When the
/// analytical solver cannot prove a maximum (missing/incomplete curve
/// profile, uncovered domain, or every neighbor quote infeasible), falls
/// back to the bounded exact-quote engine honoring the caller's
/// `max_candidates` budget capped at [`FAST_SIZING_FALLBACK_MAX_BUDGET`]
/// (0 selects the [`FAST_SIZING_FALLBACK_BUDGET`] default). The exact quote remains the
/// admission authority; the continuous root is never executable by itself.
#[allow(clippy::too_many_arguments)]
pub fn optimize_loan_amount_fast(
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
    with_sizing_scratch(|scratch| {
        optimize_loan_amount_fast_scratch(
            loop_def,
            flash_source,
            dex,
            view,
            bounds,
            max_candidates,
            depth_utilization_bps,
            depth_safety_bps,
            costs,
            tip_policy,
            scratch,
        )
    })
}

/// Scratch-reusing form of [`optimize_loan_amount_fast`].
#[allow(clippy::too_many_arguments)]
pub fn optimize_loan_amount_fast_scratch(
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
    scratch: &mut SizingScratch,
) -> ArbResult<SizingReport> {
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid fast sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    if let Some(policy) = tip_policy {
        if policy.max_tip_lamports < policy.min_tip_lamports {
            return Err(ArbError::Optimizer(
                "dynamic tip cap is below the configured minimum".into(),
            ));
        }
    }
    let started = Instant::now();
    let lo = bounds.min_loan_amount;
    let hi = match flash_source.flash_loan_max_amount(&loop_def.flash_reserve, view) {
        Some(avail) => avail.min(bounds.max_loan_amount),
        None => bounds.max_loan_amount,
    };
    let depth_capped_max = if hi >= lo {
        match analytical_depth_cap(loop_def, dex, view, depth_utilization_bps, depth_safety_bps) {
            Some(cap) if cap < lo => {
                return Err(ArbError::Optimizer(format!(
                    "configured depth utilization cap {cap} is below minimum loan amount {lo}"
                )));
            }
            Some(cap) if cap < hi => Some(cap),
            _ => None,
        }
    } else {
        None
    };
    let effective_hi = depth_capped_max.unwrap_or(hi);
    let effective_bounds = if hi >= lo {
        SizingBounds {
            min_loan_amount: lo,
            max_loan_amount: effective_hi,
        }
    } else {
        bounds
    };
    if hi >= lo {
        if let Ok(analytic) = solve_analytical_loop(
            loop_def,
            flash_source,
            dex,
            view,
            effective_bounds,
            costs,
            tip_policy,
            true,
        ) {
            let root = analytic.loan_amount;
            if (lo..=effective_hi).contains(&root) {
                if let Ok(resolved) = resolve_loop_directions(loop_def, dex, view) {
                    let mut best_plan: Option<ArbPlan> = None;
                    let mut best_score: Option<(i128, i128)> = None;
                    let mut evaluated = 0usize;
                    let mut infeasible = 0usize;
                    let mut evaluated_sizes: Vec<(u64, i128)> = Vec::new();
                    let mut min_profitable: Option<u64> = None;
                    let mut max_profitable: Option<u64> = None;
                    let mut max_safe: u64 = 0;
                    // Phase 21: probe domain boundaries alongside the
                    // analytical neighbors; interior optima are not
                    // guaranteed under tick/bin/fee discontinuities.
                    let mut amounts = neighbor_amounts(root, lo, effective_hi);
                    if !amounts.contains(&lo) {
                        amounts.push(lo);
                    }
                    if !amounts.contains(&effective_hi) {
                        amounts.push(effective_hi);
                    }
                    for amount in amounts {
                        match evaluate_loop_with_directions(
                            loop_def,
                            &resolved,
                            flash_source,
                            dex,
                            view,
                            amount,
                            costs,
                        ) {
                            Ok(plan) => {
                                evaluated += 1;
                                let score = match tip_policy {
                                    Some(policy) => score_economics_with_tip(
                                        &loop_def.loan_mint,
                                        plan.gross_profit_raw,
                                        plan.net_profit_raw,
                                        policy,
                                    )?,
                                    None => (plan.net_profit_raw, plan.net_profit_raw),
                                };
                                max_safe = max_safe.max(amount);
                                if score.0 > 0 {
                                    min_profitable =
                                        Some(min_profitable.map_or(amount, |m| m.min(amount)));
                                    max_profitable =
                                        Some(max_profitable.map_or(amount, |m| m.max(amount)));
                                }
                                evaluated_sizes.push((amount, score.0));
                                if is_better_candidate(
                                    score,
                                    amount,
                                    best_score,
                                    best_plan.as_ref().map(|p| p.loan_amount),
                                ) {
                                    best_score = Some(score);
                                    best_plan = Some(plan);
                                }
                            }
                            Err(_) => infeasible += 1,
                        }
                    }
                    // Phase 21: an unproven analytical maximum must not
                    // terminate the search on its neighbor probes alone;
                    // fall through to the bounded fallback below.
                    if analytic.continuous_model_maximum_proven {
                        if let (Some(plan), Some(score)) = (best_plan, best_score) {
                            return Ok(SizingReport {
                                evaluated,
                                infeasible,
                                skipped_by_budget: 0,
                                total_candidates: evaluated + infeasible,
                                depth_capped_max,
                                analytic_estimate: Some(root),
                                min_profitable_input: min_profitable,
                                max_profitable_input: max_profitable,
                                best_net_after_fees: score.0,
                                max_safe_input: max_safe,
                                elapsed_ns: u64::try_from(started.elapsed().as_nanos())
                                    .unwrap_or(u64::MAX),
                                refined: true,
                                boundaries_truncated: false,
                                boundaries_unsupported: false,
                                boundaries_complete: true,
                                globally_optimal: false,
                                evaluated_sizes,
                                plan,
                            });
                        }
                    }
                }
            }
        }
    }
    let fallback_budget = if max_candidates == 0 {
        FAST_SIZING_FALLBACK_BUDGET
    } else {
        max_candidates.clamp(1, FAST_SIZING_FALLBACK_MAX_BUDGET)
    };
    let mut report = optimize_loan_amount_with_tip_scratch(
        loop_def,
        flash_source,
        dex,
        view,
        effective_bounds,
        fallback_budget,
        depth_utilization_bps,
        depth_safety_bps,
        costs,
        tip_policy,
        scratch,
    )?;
    report.depth_capped_max = depth_capped_max.or(report.depth_capped_max);
    Ok(report)
}

/// Root plus raw-unit neighbors ±1..±4 clipped to `[lo, hi]`, root first,
/// deduplicated. At most [`FAST_SIZING_MAX_QUOTES`] amounts.
pub(crate) fn neighbor_amounts(root: u64, lo: u64, hi: u64) -> Vec<u64> {
    let mut amounts = Vec::with_capacity(FAST_SIZING_MAX_QUOTES);
    let push = |amount: u64, amounts: &mut Vec<u64>| {
        if amount >= lo && amount <= hi && !amounts.contains(&amount) {
            amounts.push(amount);
        }
    };
    push(root, &mut amounts);
    for delta in 1..=4u64 {
        if let Some(lower) = root.checked_sub(delta) {
            push(lower, &mut amounts);
        }
        if let Some(upper) = root.checked_add(delta) {
            push(upper, &mut amounts);
        }
    }
    amounts
}

/// Liquidity-aware sizing hints derived from both legs' depth profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SizingHint {
    /// Finite input-side cap from leg A only. CPMM reserve scale and the
    /// opposite leg's depth are not treated as safe hard caps.
    depth_cap: u128,
    /// Linearized equalization estimate of the optimal size.
    analytic_estimate: Option<u64>,
}

fn is_monotonic_liquidity_error(error: &ArbError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("pool out of liquidity")
        || message.contains("no bin array with liquidity")
        || message.contains("no initialized tick in range")
        || message.contains("insufficient bin array")
        || message.contains("insufficient tick liquidity")
        || message.contains("exceeds bin depth")
        || message.contains("insufficient reserve liquidity")
}

/// Public max-net-profit wrapper over the bounded exact-quote candidate search.
/// Production callers that enable dynamic Jito tips use
/// optimize_loan_amount_with_tip so tip cost participates in candidate ranking.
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
    with_sizing_scratch(|scratch| {
        let eval = ProbeEvaluator::<fn(&ArbPlan) -> ArbResult<(i128, i128)>>::NetOnly;
        optimize_loan_amount_engine(
            loop_def,
            flash_source,
            dex,
            view,
            bounds,
            max_candidates,
            10_000,
            10_000,
            costs,
            None,
            eval,
            scratch,
        )
    })
}

/// Production sizing: exact protocol quotes over a bounded candidate set,
/// ranked by net profit after pool fees, flash fee, network costs, and the
/// same dynamic Jito-tip floor and cap applied before admission.
///
/// Liquidity breakpoints and depth hints only seed the search. The selected
/// principal is the quoted amount with the highest net profit after those fees.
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
    with_sizing_scratch(|scratch| {
        optimize_loan_amount_with_tip_scratch(
            loop_def,
            flash_source,
            dex,
            view,
            bounds,
            max_candidates,
            depth_utilization_bps,
            depth_safety_bps,
            costs,
            tip_policy,
            scratch,
        )
    })
}

/// Same as [`optimize_loan_amount_with_tip`], reusing caller-owned [`SizingScratch`]
/// buffers to avoid repeated setup/candidate allocations across routes.
#[allow(clippy::too_many_arguments)]
pub fn optimize_loan_amount_with_tip_scratch(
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
    scratch: &mut SizingScratch,
) -> ArbResult<SizingReport> {
    if let Some(policy) = tip_policy {
        if policy.max_tip_lamports < policy.min_tip_lamports {
            return Err(ArbError::Optimizer(
                "dynamic tip cap is below the configured minimum".into(),
            ));
        }
    }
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
    let eval = match tip_policy {
        Some(policy) => ProbeEvaluator::<fn(&ArbPlan) -> ArbResult<(i128, i128)>>::WithTip(policy),
        None => ProbeEvaluator::NetOnly,
    };
    optimize_loan_amount_engine(
        loop_def,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        depth_utilization_bps,
        depth_safety_bps,
        costs,
        tip_policy,
        eval,
        scratch,
    )
}

/// Scored candidate search over the full caller domain. Depth remains a report
/// hint and a candidate source; it does not clip the evaluated sizes.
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
    with_sizing_scratch(|scratch| {
        optimize_loan_amount_scored_scratch(loop_def, flash_source, dex, view, options, scratch)
    })
}

/// Same as [`optimize_loan_amount_scored`], reusing caller-owned [`SizingScratch`].
pub fn optimize_loan_amount_scored_scratch<F>(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    options: ScoredSizingOptions<'_, F>,
    scratch: &mut SizingScratch,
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
    optimize_loan_amount_engine(
        loop_def,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        depth_utilization_bps,
        depth_safety_bps,
        costs,
        None,
        ProbeEvaluator::Custom(&score),
        scratch,
    )
}

enum ProbeEvaluator<'a, F> {
    NetOnly,
    WithTip(crate::analytical::ProfitSharePolicy),
    Custom(&'a F),
}

fn score_economics_with_tip(
    loan_mint: &Pubkey,
    gross_profit_raw: i128,
    net_profit_raw: i128,
    policy: crate::analytical::ProfitSharePolicy,
) -> ArbResult<(i128, i128)> {
    if policy.max_tip_lamports < policy.min_tip_lamports {
        return Err(ArbError::Optimizer(
            "dynamic tip cap is below the configured minimum".into(),
        ));
    }
    let tip = crate::evaluation::dynamic_tip_lamports(
        gross_profit_raw,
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
    let tip_raw = convert_costs_conservative(tip, loan_mint, Some(policy.raw_per_lamport))?;
    let tip_raw = i128::try_from(tip_raw).map_err(|_| {
        ArbError::Optimizer("dynamic tip cost exceeds the signed profit domain".into())
    })?;
    let net_after_tip = net_profit_raw.checked_sub(tip_raw).ok_or_else(|| {
        ArbError::Optimizer("net profit underflow while scoring dynamic tip".into())
    })?;
    Ok((net_after_tip, net_after_tip))
}

fn insert_sorted_eval(sorted: &mut Vec<(u64, (i128, i128))>, amount: u64, score: (i128, i128)) {
    let idx = sorted.partition_point(|(a, _)| *a < amount);
    if idx < sorted.len() && sorted[idx].0 == amount {
        sorted[idx].1 = score;
    } else {
        sorted.insert(idx, (amount, score));
    }
}

fn has_interior_knot(knots: &[u64], left: u64, right: u64) -> bool {
    let idx = knots.partition_point(|&k| k <= left);
    idx < knots.len() && knots[idx] < right
}

fn integer_golden_cut(low: u64, high: u64, use_hi: bool) -> Option<u64> {
    if high <= low.saturating_add(1) {
        return None;
    }
    let span = u128::from(high - low);
    let num = if use_hi { 2_584u128 } else { 1_597u128 };
    let offset = arb_math::mul_div_floor(span, num, 4_181).ok()?;
    let mut point = low.checked_add(u64::try_from(offset).ok()?)?;
    if point <= low {
        point = low.checked_add(1)?;
    }
    if point >= high {
        point = high.checked_sub(1)?;
    }
    (point > low && point < high).then_some(point)
}

/// Top-plateau gap candidate: `((score-class, score, amount), lo, hi, evals)`.
type BestGap = ((u8, i128, u64), u64, u64, usize);

#[allow(clippy::too_many_arguments)]
fn optimize_loan_amount_engine<'a, F>(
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
    evaluator: ProbeEvaluator<'a, F>,
    scratch: &mut SizingScratch,
) -> ArbResult<SizingReport>
where
    F: Fn(&ArbPlan) -> ArbResult<(i128, i128)>,
{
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

    scratch.reset();
    let max_candidates = if max_candidates == 0 {
        adaptive_candidate_budget(bounds.max_loan_amount - bounds.min_loan_amount)
    } else {
        max_candidates
    };

    let started_at = Instant::now();
    let lo = bounds.min_loan_amount;
    let hi = bounds.max_loan_amount;
    let flash_avail = flash_source.flash_loan_max_amount(&loop_def.flash_reserve, view);
    let mut effective_hi = match flash_avail {
        Some(avail) if avail >= lo => hi.min(avail),
        Some(_) => lo,
        None => hi,
    };

    let resolved_directions = resolve_loop_directions(loop_def, dex, view);
    let mut best_amount: Option<u64> = None;
    let mut best_score: Option<(i128, i128)> = None;
    let mut infeasible = 0usize;
    let mut evaluated = 0usize;
    let mut budget = max_candidates;
    let mut min_profitable_input: Option<u64> = None;
    let mut max_profitable_input: Option<u64> = None;
    let mut max_safe_input: u64 = 0;
    let mut first_infeasible_reason: Option<(u64, String)> = None;
    let mut highest_monotonic_fail: Option<u64> = None;

    macro_rules! probe_one {
        ($amt:expr) => {{
            let amount: u64 = $amt;
            let res: ArbResult<Option<(i128, i128)>> = if budget == 0
                || !scratch.seen_amounts.insert(amount)
            {
                Ok(None)
            } else {
                budget -= 1;
                let outcome = match &resolved_directions {
                    Ok(resolved) => match &evaluator {
                        ProbeEvaluator::NetOnly => probe_loop_economics(
                            loop_def,
                            resolved,
                            flash_source,
                            dex,
                            view,
                            amount,
                            costs,
                        )
                        .map(|(_, net)| (net, net)),
                        ProbeEvaluator::WithTip(policy) => probe_loop_economics(
                            loop_def,
                            resolved,
                            flash_source,
                            dex,
                            view,
                            amount,
                            costs,
                        )
                        .and_then(|(gross, net)| {
                            score_economics_with_tip(&loop_def.loan_mint, gross, net, *policy)
                        }),
                        ProbeEvaluator::Custom(score_fn) => evaluate_loop_with_directions(
                            loop_def,
                            resolved,
                            flash_source,
                            dex,
                            view,
                            amount,
                            costs,
                        )
                        .and_then(|plan| score_fn(&plan)),
                    },
                    Err(error) => {
                        budget = 0;
                        Err(ArbError::Routing(error.to_string()))
                    }
                };
                match outcome {
                    Ok(candidate_score) => {
                        evaluated += 1;
                        max_safe_input = max_safe_input.max(amount);
                        if candidate_score.0 > 0 {
                            min_profitable_input =
                                Some(min_profitable_input.map_or(amount, |m| m.min(amount)));
                            max_profitable_input =
                                Some(max_profitable_input.map_or(amount, |m| m.max(amount)));
                        }
                        if is_better_candidate(candidate_score, amount, best_score, best_amount) {
                            best_score = Some(candidate_score);
                            best_amount = Some(amount);
                        }
                        scratch.evaluated_sizes.push((amount, candidate_score.0));
                        insert_sorted_eval(&mut scratch.sorted_evals, amount, candidate_score);
                        Ok(Some(candidate_score))
                    }
                    Err(error) => {
                        if is_size_invariant_quote_error(&error, amount, lo) {
                            budget = 0;
                        }
                        if is_monotonic_liquidity_error(&error) {
                            highest_monotonic_fail =
                                Some(highest_monotonic_fail.map_or(amount, |h| h.min(amount)));
                        }
                        // Only allocate reason strings when needed (first failure or
                        // when no feasible solution has been found yet).
                        if first_infeasible_reason.is_none() || best_amount.is_none() {
                            let reason = error.to_string();
                            if first_infeasible_reason.is_none() {
                                first_infeasible_reason = Some((amount, reason.clone()));
                            }
                            if best_amount.is_none() && scratch.infeasible_reason_counts.len() < 16
                            {
                                *scratch.infeasible_reason_counts.entry(reason).or_default() += 1;
                            }
                        }
                        infeasible += 1;
                        Ok(None)
                    }
                }
            };
            res
        }};
    }

    // Early endpoint probe & monotonic liquidity ceiling discovery: when `effective_hi`
    // exceeds pool liquidity (e.g., partial tick coverage), find the exact feasible
    // ceiling via binary search instead of burning Stage-1 budget on infeasible amounts.
    if budget >= 4 && lo < effective_hi && u128::from(effective_hi - lo) + 1 > budget as u128 {
        let _ = probe_one!(lo)?;
        if budget > 2 {
            let prev_mono_fail = highest_monotonic_fail;
            let hi_res = probe_one!(effective_hi)?;
            if hi_res.is_none() && highest_monotonic_fail != prev_mono_fail {
                let mut low_ok = max_safe_input.max(lo);
                let mut high_fail = effective_hi;
                let max_ceil_probes = (budget / 8).clamp(4, 14);
                let mut steps = 0usize;
                while steps < max_ceil_probes && budget > 2 && low_ok.saturating_add(1) < high_fail
                {
                    let mid = low_ok + (high_fail - low_ok) / 2;
                    steps += 1;
                    if probe_one!(mid)?.is_some() {
                        low_ok = mid;
                    } else {
                        high_fail = mid;
                    }
                }
                effective_hi = high_fail.saturating_sub(1).max(lo);
            }
        }
    }

    let effective_bounds = SizingBounds {
        min_loan_amount: lo,
        max_loan_amount: effective_hi,
    };

    let hint = depth_sizing_hint_into(
        loop_def,
        dex,
        flash_source,
        view,
        depth_utilization_bps,
        depth_safety_bps,
        scratch,
    );
    let depth_capped_max = match hint.as_ref() {
        Some(h) => {
            let capped = u64::try_from(h.depth_cap.max(u128::from(lo))).unwrap_or(hi);
            (capped.min(hi) < hi).then_some(capped.min(hi))
        }
        None => None,
    };

    let boundary_collection = append_segment_boundary_candidates_into(
        loop_def,
        dex,
        flash_source,
        view,
        effective_bounds,
        scratch,
    );

    // Check single-segment analytic unimodality once per route.
    let route_profile_info = match &resolved_directions {
        Ok(resolved) => {
            let mech_a = dex.mechanism(&loop_def.pool_a, view);
            let mech_b = dex.mechanism(&loop_def.pool_b, view);
            let ca = dex.analytic_curve_profile(&loop_def.pool_a, view, resolved.dir_a.swap_for_y);
            let cb = dex.analytic_curve_profile(&loop_def.pool_b, view, resolved.dir_b.swap_for_y);
            let seed_opt = if mech_a == PoolMechanism::ConstantProduct
                && mech_b == PoolMechanism::ConstantProduct
                && !pool_is_damm_v2(&loop_def.pool_a, view)
                && !pool_is_damm_v2(&loop_def.pool_b, view)
            {
                match (
                    ca.as_ref(),
                    cb.as_ref(),
                    known_flash_fee_fraction(
                        flash_source.flash_fee_fraction(&loop_def.flash_reserve, view),
                    ),
                ) {
                    (Some(a), Some(b), Some(ff))
                        if a.complete
                            && b.complete
                            && a.segments.len() == 1
                            && b.segments.len() == 1 =>
                    {
                        closed_form_two_cpmm_amount(&a.segments[0], &b.segments[0], ff)
                            .filter(|&amt| amt >= lo && amt <= effective_hi)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let mut continuous_seed: Option<u64> = None;
            if let Some(seed) = seed_opt {
                continuous_seed = Some(seed);
                for delta in 0..=4u64 {
                    let s_dn = seed.saturating_sub(delta);
                    let s_up = seed.saturating_add(delta);
                    if s_dn >= lo && s_dn <= effective_hi {
                        scratch.segment_analytic.push(s_dn);
                    }
                    if delta > 0 && s_up >= lo && s_up <= effective_hi {
                        scratch.segment_analytic.push(s_up);
                    }
                }
            }
            let single_concave = boundary_collection.is_complete()
                && scratch.inverted_breakpoints.is_empty()
                && ca
                    .as_ref()
                    .is_some_and(|c| c.complete && c.monotone_concave && c.segments.len() == 1)
                && cb
                    .as_ref()
                    .is_some_and(|c| c.complete && c.monotone_concave && c.segments.len() == 1);
            (
                mech_a == PoolMechanism::Unknown,
                mech_b == PoolMechanism::Unknown,
                single_concave,
                continuous_seed,
            )
        }
        Err(_) => (true, true, false, None),
    };
    let (leg_a_unknown, leg_b_unknown, curves_single_concave, continuous_seed) = route_profile_info;
    let single_segment_verified_unimodal = curves_single_concave && tip_policy.is_none();

    // Build sorted interval knots in scratch for segment coverage and unimodality checks.
    scratch.interval_knots.clear();
    scratch.interval_knots.push(lo);
    scratch.interval_knots.push(effective_hi);
    for &b in &scratch.inverted_breakpoints {
        if b >= lo && b <= effective_hi {
            scratch.interval_knots.push(b);
        }
    }
    for &b in &scratch.boundary_candidates {
        if b >= lo && b <= effective_hi {
            scratch.interval_knots.push(b);
        }
    }
    if let Some(depth_hint) = depth_capped_max {
        if depth_hint >= lo && depth_hint <= effective_hi {
            scratch.interval_knots.push(depth_hint);
            scratch.boundary_candidates.push(depth_hint);
        }
    }
    scratch.interval_knots.sort_unstable();
    scratch.interval_knots.dedup();
    scratch.boundary_candidates.sort_unstable();
    scratch.boundary_candidates.dedup();

    // Exhaustive domain shortcut: if every remaining unprobed integer in [lo, effective_hi]
    // fits within the remaining budget, evaluate the entire feasible domain directly!
    let domain_cardinality = u128::from(effective_hi - lo) + 1;
    let remaining_unprobed_in_domain = domain_cardinality.saturating_sub(
        u128::try_from(
            scratch
                .seen_amounts
                .iter()
                .filter(|&&a| a >= lo && a <= effective_hi)
                .count(),
        )
        .unwrap_or(0),
    );
    let mut exhaustive_domain = false;
    let total_candidates: usize;

    if remaining_unprobed_in_domain <= budget as u128 {
        exhaustive_domain = true;
        total_candidates = usize::try_from(domain_cardinality).unwrap_or(usize::MAX);
        for amount in lo..=effective_hi {
            if budget == 0 {
                break;
            }
            let _ = probe_one!(amount)?;
        }
    } else {
        // Hybrid Stage 1 + Stage 2 + Stage 3 budget split
        let refinement_budget = if budget >= 16 {
            if single_segment_verified_unimodal {
                (budget * 3 / 5).max(16)
            } else {
                (budget * 2 / 5).max(16)
            }
        } else {
            0
        };
        let stage1_budget = budget.saturating_sub(refinement_budget).max(2).min(budget);

        let interior_cap = if single_segment_verified_unimodal {
            MAX_INTERVAL_SAMPLES.min(stage1_budget)
        } else {
            stage1_budget.saturating_sub(4).max(MAX_INTERVAL_SAMPLES)
        };
        interval_interior_samples_into(
            lo,
            effective_hi,
            &scratch.interval_knots,
            INTERVAL_SAMPLES_PER_INTERVAL,
            interior_cap,
            &mut scratch.knots_tmp,
            &mut scratch.interval_samples,
        );
        generate_candidates_into(
            lo,
            effective_hi,
            stage1_budget,
            &mut scratch.global_candidates,
            &mut scratch.seen_tmp,
            &mut scratch.geo_intervals,
        );
        total_candidates = prioritize_candidates_into(
            CandidatePriorityInputs {
                lo,
                hi: effective_hi,
                budget: stage1_budget,
                analytic: hint.as_ref().and_then(|h| h.analytic_estimate),
                segment_analytic: &scratch.segment_analytic,
                boundaries: &scratch.boundary_candidates,
                interval_samples: &scratch.interval_samples,
                global: &scratch.global_candidates,
            },
            &mut scratch.candidates,
            &mut scratch.seen_tmp,
        );

        let mut stage1_remaining = stage1_budget;
        for idx in 0..scratch.candidates.len() {
            if stage1_remaining == 0 || budget == 0 {
                break;
            }
            let amount = scratch.candidates[idx];
            if !scratch.seen_amounts.contains(&amount) {
                stage1_remaining -= 1;
                let _ = probe_one!(amount)?;
            }
        }
    }

    let stage1_best_amount = best_amount;

    // Stage 3: Interior Peak Detection, Certified-Unimodal Golden Section,
    // Plateau Gap Bisection, and Multi-Peak Adaptive Refinement.
    if !exhaustive_domain && budget > 0 && best_amount.is_some() {
        let mut converged_verified_unimodal = false;

        if single_segment_verified_unimodal && scratch.sorted_evals.len() >= 2 {
            // Certified single-segment unimodal mode:
            // 1) Bracket the peak in sorted_evals and run integer-safe Golden Section.
            let win = best_amount.unwrap_or(lo);
            let pos = scratch
                .sorted_evals
                .partition_point(|(a, _)| *a < win)
                .min(scratch.sorted_evals.len().saturating_sub(1));
            let mut g_low = if pos > 0 {
                scratch.sorted_evals[pos - 1].0
            } else {
                scratch.sorted_evals[0].0
            };
            let mut g_high = if pos + 1 < scratch.sorted_evals.len() {
                scratch.sorted_evals[pos + 1].0
            } else {
                scratch.sorted_evals[scratch.sorted_evals.len() - 1].0
            };
            if g_high > g_low.saturating_add(4) {
                let mut left_probe = integer_golden_cut(g_low, g_high, false);
                let mut right_probe = integer_golden_cut(g_low, g_high, true);
                let mut left_val: Option<(i128, i128)> = None;
                let mut right_val: Option<(i128, i128)> = None;
                while budget > 0 && g_high.saturating_sub(g_low) > 4 {
                    let (Some(lp), Some(rp)) = (left_probe, right_probe) else {
                        break;
                    };
                    if lp <= g_low || lp >= g_high || rp <= g_low || rp >= g_high {
                        break;
                    }
                    if left_val.is_none() {
                        left_val = if let Some(&(_, s)) =
                            scratch.sorted_evals.iter().find(|(a, _)| *a == lp)
                        {
                            Some(s)
                        } else {
                            probe_one!(lp)?
                        };
                    }
                    if lp == rp || budget == 0 {
                        break;
                    }
                    if right_val.is_none() {
                        right_val = if let Some(&(_, s)) =
                            scratch.sorted_evals.iter().find(|(a, _)| *a == rp)
                        {
                            Some(s)
                        } else {
                            probe_one!(rp)?
                        };
                    }
                    let (Some(ls), Some(rs)) = (left_val, right_val) else {
                        break;
                    };
                    if ls >= rs {
                        g_high = rp;
                        right_probe = Some(lp);
                        right_val = Some(ls);
                        left_probe = integer_golden_cut(g_low, g_high, false);
                        if left_probe.is_none_or(|n| n <= g_low || n >= g_high || n >= rp) {
                            break;
                        }
                        left_val = None;
                    } else {
                        g_low = lp;
                        left_probe = Some(rp);
                        left_val = Some(rs);
                        right_probe = integer_golden_cut(g_low, g_high, true);
                        if right_probe.is_none_or(|n| n <= g_low || n >= g_high || n <= lp) {
                            break;
                        }
                        right_val = None;
                    }
                }
            }
            // Exhaust remaining tiny Golden bracket [g_low, g_high] if small.
            if g_high.saturating_sub(g_low) <= 16 {
                for a in g_low..=g_high {
                    if budget == 0 {
                        break;
                    }
                    let _ = probe_one!(a)?;
                }
                converged_verified_unimodal = true;
            }
            // Bisect any top-plateau gaps (width > 1 where endpoint >= best - 1)
            // to resolve integer floor/ceil rounding peaks along flat continuous tops.
            while budget > 0 {
                let b_score = best_score.map_or(i128::MIN, |s| s.0);
                let b_amt = best_amount.unwrap_or(lo);
                let mut best_gap: Option<(u64, u64, u64)> = None; // (tier_dist, width, mid)
                for w in scratch.sorted_evals.windows(2) {
                    let (a0, s0) = w[0];
                    let (a1, s1) = w[1];
                    if a1 <= a0.saturating_add(1) {
                        continue;
                    }
                    let top = s0.0.max(s1.0);
                    if top < b_score.saturating_sub(1) {
                        continue;
                    }
                    let mid = a0 + (a1 - a0) / 2;
                    let tier = if top == b_score { 2u64 } else { 1u64 };
                    let dist = mid.abs_diff(b_amt);
                    let cand_key = (tier, u64::MAX - dist.min(u64::MAX - 1), a1 - a0);
                    let replace = best_gap.is_none_or(|(_, _, _)| true);
                    if replace {
                        let better = match best_gap {
                            None => true,
                            Some((prev_k1, prev_k2, _)) => {
                                (cand_key.0, cand_key.1) > (prev_k1, prev_k2)
                            }
                        };
                        if better {
                            best_gap = Some((cand_key.0, cand_key.1, mid));
                        }
                    }
                }
                let Some((_, _, mid)) = best_gap else {
                    break;
                };
                if probe_one!(mid)?.is_none() && budget == 0 {
                    break;
                }
            }
            // Sweep integer rounding neighbors outward around both best_amount and
            // continuous_seed (so flat plateaus cannot keep the sweep away from
            // integer rounding spikes near the continuous optimum).
            let center = best_amount.unwrap_or(lo);
            let b_score = best_score.map_or(i128::MIN, |s| s.0);
            if let Some(seed) = continuous_seed {
                if seed.abs_diff(center) > 4 {
                    for offset in 1..=24u64 {
                        if budget == 0 {
                            break;
                        }
                        if let Some(a) = seed.checked_sub(offset).filter(|&x| x >= lo) {
                            let _ = probe_one!(a)?;
                        }
                        if budget > 0 {
                            if let Some(a) = seed.checked_add(offset).filter(|&x| x <= effective_hi)
                            {
                                let _ = probe_one!(a)?;
                            }
                        }
                    }
                }
            }
            let mut left_active = center > lo;
            let mut right_active = center < effective_hi;
            let mut offset = 1u64;
            while budget > 0 && (left_active || right_active) && offset <= 64 {
                if left_active {
                    if let Some(a) = center.checked_sub(offset).filter(|&x| x >= lo) {
                        if let Some(s) = probe_one!(a)? {
                            if s.0 < b_score.saturating_sub(2) {
                                left_active = false;
                            }
                        } else if !scratch.seen_amounts.contains(&a) {
                            left_active = false;
                        }
                    } else {
                        left_active = false;
                    }
                }
                if budget > 0 && right_active {
                    if let Some(a) = center.checked_add(offset).filter(|&x| x <= effective_hi) {
                        if let Some(s) = probe_one!(a)? {
                            if s.0 < b_score.saturating_sub(2) {
                                right_active = false;
                            }
                        } else if !scratch.seen_amounts.contains(&a) {
                            right_active = false;
                        }
                    } else {
                        right_active = false;
                    }
                }
                offset += 1;
            }
        } else {
            // Multi-segment / Non-unimodal Hybrid Refinement:
            // Reserve a slice for secondary local peaks so multi-peak routes
            // cannot starve a slightly lower Stage-1 shoulder that hides a higher peak.
            let secondary_reserve = if budget >= 24 { budget / 4 } else { 0 };

            // Collect distinct secondary local peaks from Stage 1 before Pass A mutates sorted_evals.
            scratch.secondary_peaks.clear();
            let b_amt0 = best_amount.unwrap_or(lo);
            let evals_len = scratch.sorted_evals.len();
            for i in 0..evals_len {
                let (amt, sc) = scratch.sorted_evals[i];
                if amt.abs_diff(b_amt0) <= 4 {
                    continue;
                }
                let left_ok = i == 0 || sc.0 >= scratch.sorted_evals[i - 1].1 .0;
                let right_ok = i + 1 == evals_len || sc.0 >= scratch.sorted_evals[i + 1].1 .0;
                let strict = (i > 0 && sc.0 > scratch.sorted_evals[i - 1].1 .0)
                    || (i + 1 < evals_len && sc.0 > scratch.sorted_evals[i + 1].1 .0);
                let has_gap = (i > 0 && amt > scratch.sorted_evals[i - 1].0 + 1)
                    || (i + 1 < evals_len && scratch.sorted_evals[i + 1].0 > amt + 1);
                if left_ok && right_ok && strict && has_gap {
                    scratch.secondary_peaks.push((amt, sc.0));
                }
            }
            scratch
                .secondary_peaks
                .sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            // Keep up to 4 well-separated secondary peaks.
            let mut kept_peaks = 0usize;
            for i in 0..scratch.secondary_peaks.len() {
                let (amt, sc) = scratch.secondary_peaks[i];
                let too_close = scratch.secondary_peaks[..kept_peaks]
                    .iter()
                    .any(|&(k, _)| k.abs_diff(amt) <= 8);
                if !too_close {
                    scratch.secondary_peaks[kept_peaks] = (amt, sc);
                    kept_peaks += 1;
                    if kept_peaks == 4 {
                        break;
                    }
                }
            }
            scratch.secondary_peaks.truncate(kept_peaks);
            let actual_secondary_reserve = if kept_peaks == 0 {
                0
            } else {
                secondary_reserve
            };

            // Pass A: Top-plateau gap bisection & verified-segment Golden Section.
            while budget > actual_secondary_reserve {
                let b_score = best_score.map_or(i128::MIN, |s| s.0);
                let b_amt = best_amount.unwrap_or(lo);
                let len = scratch.sorted_evals.len();
                let mut best_gap: Option<BestGap> = None;
                // If best_amount sits at the rightmost feasible point and there is an
                // unprobed gap up to effective_hi (or highest_monotonic_fail - 1),
                // include that right-tail interval so rising curves never walk +1 by +1.
                if let Some(&(last_x, last_s)) = scratch.sorted_evals.last() {
                    let right_cap = highest_monotonic_fail
                        .map_or(effective_hi, |hf| effective_hi.min(hf.saturating_sub(1)));
                    if last_x == b_amt && right_cap > last_x.saturating_add(1) {
                        best_gap = Some((
                            (3u8, last_s.0, right_cap - last_x),
                            last_x,
                            right_cap,
                            len.saturating_sub(1),
                        ));
                    }
                }
                for i in 0..len.saturating_sub(1) {
                    let (a0, s0) = scratch.sorted_evals[i];
                    let (a1, s1) = scratch.sorted_evals[i + 1];
                    if a1 <= a0.saturating_add(1) {
                        continue;
                    }
                    let top = s0.0.max(s1.0);
                    let touches_best = a0 == b_amt || a1 == b_amt;
                    let on_top_plateau = top == b_score;
                    let is_peak_bracket =
                        (i > 0 && s0.0 >= scratch.sorted_evals[i - 1].1 .0 && s0.0 >= s1.0)
                            || (i + 2 < len
                                && s1.0 >= s0.0
                                && s1.0 >= scratch.sorted_evals[i + 2].1 .0);
                    let tier = if touches_best || on_top_plateau {
                        3u8
                    } else if is_peak_bracket {
                        2u8
                    } else if top >= b_score.saturating_sub(2) {
                        1u8
                    } else {
                        continue;
                    };
                    let width = a1 - a0;
                    let key = (tier, top, width);
                    if best_gap.is_none_or(|(pk, _, _, _)| key > pk) {
                        best_gap = Some((key, a0, a1, i));
                    }
                }
                let Some((_, g_lo, g_hi, idx)) = best_gap else {
                    break;
                };
                // Only use Golden Section inside a single breakpoint-free AMM segment
                // with a verified strict interior peak; never on flat plateaus or Unknown/Custom.
                let segment_free = !leg_a_unknown
                    && !leg_b_unknown
                    && boundary_collection.is_complete()
                    && !has_interior_knot(&scratch.inverted_breakpoints, g_lo, g_hi);
                let verified_strict_bracket = segment_free
                    && g_hi - g_lo > 4
                    && scratch.sorted_evals[idx].1 .0 != scratch.sorted_evals[idx + 1].1 .0
                    && ((idx > 0
                        && scratch.sorted_evals[idx].1 .0 > scratch.sorted_evals[idx - 1].1 .0
                        && scratch.sorted_evals[idx].1 .0 > scratch.sorted_evals[idx + 1].1 .0)
                        || (idx + 2 < len
                            && scratch.sorted_evals[idx + 1].1 .0
                                > scratch.sorted_evals[idx].1 .0
                            && scratch.sorted_evals[idx + 1].1 .0
                                > scratch.sorted_evals[idx + 2].1 .0));
                let probe_x = if verified_strict_bracket {
                    integer_golden_cut(
                        g_lo,
                        g_hi,
                        scratch.sorted_evals[idx + 1].1 .0 > scratch.sorted_evals[idx].1 .0,
                    )
                    .unwrap_or_else(|| g_lo + (g_hi - g_lo) / 2)
                } else {
                    g_lo + (g_hi - g_lo) / 2
                };
                let prev_best_score = best_score;
                let _ = probe_one!(probe_x)?;
                // If bisecting discovered a strictly higher score (e.g. an interior spike),
                // immediately probe its +-1 integer neighbors.
                if best_score > prev_best_score && budget > actual_secondary_reserve {
                    if probe_x > lo {
                        let _ = probe_one!(probe_x - 1)?;
                    }
                    if budget > actual_secondary_reserve && probe_x < effective_hi {
                        let _ = probe_one!(probe_x + 1)?;
                    }
                }
            }

            // Pass B: Secondary local peaks exploration (multi-peak support).
            if actual_secondary_reserve > 0 && budget > 0 {
                let per_peak = (budget / kept_peaks.max(1)).max(2);
                for p_idx in 0..kept_peaks {
                    if budget == 0 {
                        break;
                    }
                    let seed = scratch.secondary_peaks[p_idx].0;
                    let floor_budget = budget.saturating_sub(per_peak);
                    let mut center = seed;
                    while budget > floor_budget {
                        let pos = scratch.sorted_evals.partition_point(|(a, _)| *a < center);
                        let left_gap = if pos > 0 {
                            let l = scratch.sorted_evals[pos - 1].0;
                            (center > l + 1).then_some((l, center))
                        } else {
                            None
                        };
                        let right_gap = if pos + 1 < scratch.sorted_evals.len() {
                            let r = scratch.sorted_evals[pos + 1].0;
                            (r > center + 1).then_some((center, r))
                        } else {
                            None
                        };
                        let chosen_gap = match (left_gap, right_gap) {
                            (Some(lg), Some(rg)) => {
                                if (lg.1 - lg.0) >= (rg.1 - rg.0) {
                                    Some(lg)
                                } else {
                                    Some(rg)
                                }
                            }
                            (Some(g), None) | (None, Some(g)) => Some(g),
                            (None, None) => None,
                        };
                        let Some((gl, gr)) = chosen_gap else {
                            break;
                        };
                        let mid = gl + (gr - gl) / 2;
                        let center_score = scratch.sorted_evals.get(pos).map(|(_, s)| *s);
                        if let Some(ms) = probe_one!(mid)? {
                            if center_score.is_none_or(|cs| ms > cs) {
                                center = mid;
                            }
                        } else if !scratch.seen_amounts.contains(&mid) {
                            break;
                        }
                    }
                }
            }

            // Pass C: Final integer neighborhood sweep around the winner.
            if budget > 0 {
                let center = best_amount.unwrap_or(lo);
                let b_score = best_score.map_or(i128::MIN, |s| s.0);
                let mut offset = 1u64;
                let mut left_ok = center > lo;
                let mut right_ok = center < effective_hi;
                while budget > 0 && (left_ok || right_ok) && offset <= 16 {
                    if left_ok {
                        let a = center - offset;
                        if a >= lo {
                            if let Some(s) = probe_one!(a)? {
                                if s.0 < b_score.saturating_sub(1) {
                                    left_ok = false;
                                }
                            }
                        } else {
                            left_ok = false;
                        }
                    }
                    if budget > 0 && right_ok {
                        let a = center + offset;
                        if a <= effective_hi {
                            if let Some(s) = probe_one!(a)? {
                                if s.0 < b_score.saturating_sub(1) {
                                    right_ok = false;
                                }
                            }
                        } else {
                            right_ok = false;
                        }
                    }
                    offset += 1;
                }
            }
        }
        let _ = converged_verified_unimodal;
    }
    let refined = best_amount != stage1_best_amount;

    let skipped_by_budget = total_candidates.saturating_sub(evaluated + infeasible);
    let chosen = best_amount.ok_or_else(|| {
        let first_failure = first_infeasible_reason
            .as_ref()
            .map(|(amount, reason)| format!("amount {amount}: {reason}"))
            .unwrap_or_else(|| "no quote failure detail captured".into());
        let mut reasons = scratch
            .infeasible_reason_counts
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect::<Vec<_>>();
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

    // Check if global optimality is justified:
    // - Exhaustive evaluation of the feasible domain [lo, effective_hi] (or unit-width domain), OR
    // - Complete boundary coverage + verified single-segment unimodal curve + zero skipped candidates
    //   + unit resolution around winner (no unprobed top-plateau gaps).
    let winner_pos = scratch.sorted_evals.partition_point(|(a, _)| *a < chosen);
    let no_top_gap = (winner_pos == 0 || scratch.sorted_evals[winner_pos - 1].0 + 1 == chosen)
        && (winner_pos + 1 >= scratch.sorted_evals.len()
            || chosen + 1 == scratch.sorted_evals[winner_pos + 1].0);
    let all_domain_seen = u128::from(effective_hi - lo) < max_candidates as u128
        && (lo..=effective_hi).all(|a| scratch.seen_amounts.contains(&a));
    let globally_optimal = all_domain_seen
        || (boundary_collection.is_complete()
            && skipped_by_budget == 0
            && single_segment_verified_unimodal
            && no_top_gap);

    // Re-quote the winner. Admission uses this exact quote, not a cached
    // search-time plan that could have been scored under a different tip.
    let plan = match &resolved_directions {
        Ok(resolved) => evaluate_loop_with_directions(
            loop_def,
            resolved,
            flash_source,
            dex,
            view,
            chosen,
            costs,
        )?,
        Err(error) => return Err(ArbError::Routing(error.to_string())),
    };
    let winner_score = match &evaluator {
        ProbeEvaluator::NetOnly => (plan.net_profit_raw, plan.net_profit_raw),
        ProbeEvaluator::WithTip(policy) => score_economics_with_tip(
            &plan.loop_def.loan_mint,
            plan.gross_profit_raw,
            plan.net_profit_raw,
            *policy,
        )?,
        ProbeEvaluator::Custom(score_fn) => score_fn(&plan)?,
    };
    if winner_score.0 > 0 {
        min_profitable_input = Some(min_profitable_input.map_or(chosen, |m| m.min(chosen)));
        max_profitable_input = Some(max_profitable_input.map_or(chosen, |m| m.max(chosen)));
    }
    max_safe_input = max_safe_input.max(chosen);
    if let Some(existing) = scratch
        .evaluated_sizes
        .iter_mut()
        .find(|(amount, _)| *amount == chosen)
    {
        existing.1 = winner_score.0;
    } else {
        scratch.evaluated_sizes.push((chosen, winner_score.0));
    }
    let evaluated_sizes = scratch.evaluated_sizes.clone();
    Ok(SizingReport {
        plan,
        evaluated,
        infeasible,
        skipped_by_budget,
        total_candidates,
        depth_capped_max,
        analytic_estimate: hint.and_then(|h| h.analytic_estimate),
        min_profitable_input,
        max_profitable_input,
        best_net_after_fees: winner_score.0,
        max_safe_input,
        elapsed_ns: u64::try_from(started_at.elapsed().as_nanos()).unwrap_or(u64::MAX),
        refined,
        boundaries_truncated: boundary_collection.truncated,
        boundaries_unsupported: boundary_collection.unsupported,
        boundaries_complete: boundary_collection.is_complete(),
        globally_optimal,
        evaluated_sizes,
    })
}

/// Re-rank the best K max-net sizes by landing-adjusted EV when a probability
/// is available. Re-quotes those sizes and the EV winner. Search `costs` must
/// be the same costs used during max-net sizing; the candidate tip is applied
/// once on top of any tip already modeled in `costs`.
#[allow(clippy::too_many_arguments)]
pub fn rerank_sizing_report_by_landing_ev<Tip, Prob>(
    mut report: SizingReport,
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    costs: &ExternalCosts,
    tip_and_priority_for_gross: Tip,
    tracker_probability: Option<Prob>,
    landing_prior_bps: Option<u16>,
) -> ArbResult<SizingReport>
where
    Tip: Fn(i128) -> ArbResult<(u64, u64)>,
    Prob: Fn(u64) -> Option<(u128, u128)>,
{
    if tracker_probability.is_none() && landing_prior_bps.is_none() {
        return Ok(report);
    }

    let top = top_k_evaluated_sizes(&report.evaluated_sizes, report.evaluated);
    if top.is_empty() {
        return Ok(report);
    }

    let modeled_tip_raw = if costs.tip_lamports == 0 {
        0
    } else {
        i128::try_from(convert_costs_conservative(
            costs.tip_lamports,
            &loop_def.loan_mint,
            costs.raw_per_lamport,
        )?)
        .map_err(|_| ArbError::Optimizer("modeled tip exceeds the signed profit domain".into()))?
    };

    let mut scored: Vec<(u64, i128, i128)> = Vec::with_capacity(top.len());
    let mut any_probability = false;
    for (amount, _) in top {
        let Ok(plan) = evaluate_loop(loop_def, flash_source, dex, view, amount, costs) else {
            report.infeasible = report.infeasible.saturating_add(1);
            continue;
        };
        report.evaluated = report.evaluated.saturating_add(1);
        let (priority_fee_lamports, tip_lamports) =
            tip_and_priority_for_gross(plan.gross_profit_raw)?;
        let candidate_tip_raw = if tip_lamports == 0 {
            0
        } else {
            i128::try_from(convert_costs_conservative(
                tip_lamports,
                &loop_def.loan_mint,
                costs.raw_per_lamport,
            )?)
            .map_err(|_| {
                ArbError::Optimizer("candidate tip exceeds the signed profit domain".into())
            })?
        };
        let Some(net_before_candidate_tip) = plan.net_profit_raw.checked_add(modeled_tip_raw)
        else {
            continue;
        };
        let Some(scored_net) = net_before_candidate_tip.checked_sub(candidate_tip_raw) else {
            continue;
        };
        let bid_lamports = priority_fee_lamports.saturating_add(tip_lamports);
        let Some(probability) = resolve_landing_probability(
            bid_lamports,
            tracker_probability.as_ref(),
            landing_prior_bps,
        ) else {
            continue;
        };
        any_probability = true;
        let ev = expected_value(scored_net, probability).unwrap_or(i128::MIN);
        scored.push((amount, scored_net, ev));
    }

    if !any_probability {
        return Ok(report);
    }

    let Some((winner_amount, winner_net, _)) = select_landing_ev_winner(&scored) else {
        // No profitable candidate: keep the least-bad max-net diagnostic.
        return Ok(report);
    };

    if winner_amount == report.plan.loan_amount {
        report.best_net_after_fees = winner_net;
        return Ok(report);
    }

    let plan = evaluate_loop(loop_def, flash_source, dex, view, winner_amount, costs)?;
    report.evaluated = report.evaluated.saturating_add(1);
    report.plan = plan;
    report.best_net_after_fees = winner_net;
    report.max_safe_input = report.max_safe_input.max(winner_amount);
    if winner_net > 0 {
        report.min_profitable_input = Some(
            report
                .min_profitable_input
                .map_or(winner_amount, |current| current.min(winner_amount)),
        );
        report.max_profitable_input = Some(
            report
                .max_profitable_input
                .map_or(winner_amount, |current| current.max(winner_amount)),
        );
    }
    Ok(report)
}

/// Append a value once, preserving insertion priority.
fn push_unique(values: &mut Vec<u64>, seen: &mut HashSet<u64>, value: u64) {
    if seen.insert(value) {
        values.push(value);
    }
}

/// Invert real swap-direction capacities into loan-size candidates.
///
/// These points mark liquidity discontinuities. They do not decide the
/// principal: every inserted amount is still ranked by exact net profit.
fn append_segment_boundary_candidates_into(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_source: &dyn FlashLoanSource,
    view: &SnapshotView,
    bounds: SizingBounds,
    scratch: &mut SizingScratch,
) -> BreakpointCollection {
    let unsupported = BreakpointCollection {
        unsupported: true,
        ..BreakpointCollection::default()
    };
    let Ok(direction_a) =
        derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None)
    else {
        return unsupported;
    };
    if direction_a.output_mint == loop_def.loan_mint {
        return unsupported;
    }
    let Ok(direction_b) = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &direction_a.output_mint,
        Some(&loop_def.loan_mint),
    ) else {
        return unsupported;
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
    if available < bounds.min_loan_amount {
        return unsupported;
    }
    let collection = collect_breakpoints_into(
        dex,
        view,
        &hops,
        bounds.min_loan_amount,
        available,
        &mut scratch.breakpoints,
    );
    crate::segments::augment_marginal_hint_vec(
        &mut scratch.breakpoints,
        crate::segments::MarginalHintRequest {
            dex,
            view,
            hops: &hops,
            flash_fee: flash_source.flash_fee_fraction(&loop_def.flash_reserve, view),
            flash_fee_minimum: flash_source.flash_fee_minimum_raw(&loop_def.flash_reserve, view),
            min_loan: bounds.min_loan_amount,
            max_loan: available,
            margin_bps: 0,
        },
    );
    scratch.boundary_seen.clear();
    scratch
        .boundary_seen
        .extend(scratch.boundary_candidates.iter().copied());
    scratch.inverted_breakpoints.clear();
    for idx in 0..scratch.breakpoints.len() {
        let amount = scratch.breakpoints[idx];
        if amount < bounds.min_loan_amount || amount > bounds.max_loan_amount {
            continue;
        }
        scratch.inverted_breakpoints.push(amount);
        push_boundary_neighborhood(
            &mut scratch.boundary_candidates,
            &mut scratch.boundary_seen,
            amount,
            bounds.min_loan_amount,
            bounds.max_loan_amount,
        );
    }
    scratch.boundary_candidates.sort_unstable();
    scratch.boundary_candidates.dedup();
    collection
}

/// Add the exact discrete boundary and its immediate integer neighbors.
fn push_boundary_neighborhood(
    values: &mut Vec<u64>,
    seen: &mut HashSet<u64>,
    boundary: u64,
    lo: u64,
    hi: u64,
) {
    if boundary >= lo && boundary <= hi {
        push_unique(values, seen, boundary);
    }
    for neighbor in crate::segments::breakpoint_neighbor_amounts(boundary, lo, hi)
        .into_iter()
        .flatten()
    {
        push_unique(values, seen, neighbor);
    }
}

/// Insert `values` up to `share`, sampling evenly when the set is larger.
/// Zero allocations when `values` is sorted; falls back to linear scan otherwise.
fn push_reserved_share(
    ordered: &mut Vec<u64>,
    seen: &mut HashSet<u64>,
    values: &[u64],
    lo: u64,
    hi: u64,
    share: usize,
) {
    if share == 0 || values.is_empty() {
        return;
    }
    // Check if sorted ascending (most callers pass sorted slices).
    let is_sorted = values.windows(2).all(|w| w[0] <= w[1]);
    if is_sorted {
        let start = values.partition_point(|&v| v < lo);
        let end = values.partition_point(|&v| v <= hi);
        let valid = &values[start..end];
        if valid.len() <= share {
            for &amount in valid {
                push_unique(ordered, seen, amount);
            }
        } else {
            for i in 0..share {
                let index = i * valid.len() / share;
                push_unique(ordered, seen, valid[index]);
            }
        }
        return;
    }
    let valid_count = values.iter().filter(|&&v| v >= lo && v <= hi).count();
    if valid_count == 0 {
        return;
    }
    if valid_count <= share {
        for &amount in values {
            if amount >= lo && amount <= hi {
                push_unique(ordered, seen, amount);
            }
        }
        return;
    }
    let mut target_i = 0usize;
    let mut valid_idx = 0usize;
    for &amount in values {
        if amount < lo || amount > hi {
            continue;
        }
        while target_i < share && (target_i * valid_count / share) == valid_idx {
            push_unique(ordered, seen, amount);
            target_i += 1;
        }
        if target_i >= share {
            break;
        }
        valid_idx += 1;
    }
}

struct CandidatePriorityInputs<'a> {
    lo: u64,
    hi: u64,
    budget: usize,
    analytic: Option<u64>,
    segment_analytic: &'a [u64],
    boundaries: &'a [u64],
    interval_samples: &'a [u64],
    global: &'a [u64],
}

#[cfg(test)]
fn prioritize_candidates(inputs: CandidatePriorityInputs<'_>) -> (Vec<u64>, usize) {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let total = prioritize_candidates_into(inputs, &mut ordered, &mut seen);
    (ordered, total)
}

/// Order candidates so endpoints, interval interiors, and analytical/boundary
/// hints receive a deterministic share of the evaluation budget before the
/// global grid. Interval interiors are reserved separately from breakpoints
/// so a dense boundary ladder cannot starve segment interiors.
fn prioritize_candidates_into(
    inputs: CandidatePriorityInputs<'_>,
    ordered: &mut Vec<u64>,
    seen: &mut HashSet<u64>,
) -> usize {
    let CandidatePriorityInputs {
        lo,
        hi,
        budget,
        analytic,
        segment_analytic,
        boundaries,
        interval_samples,
        global,
    } = inputs;
    ordered.clear();
    seen.clear();
    push_unique(ordered, seen, lo);
    push_unique(ordered, seen, hi);

    if let Some(estimate) = analytic {
        for amount in [
            estimate,
            estimate.saturating_sub(1),
            estimate.saturating_add(1),
            estimate / 2,
            estimate.saturating_mul(2),
        ] {
            if amount >= lo && amount <= hi {
                push_unique(ordered, seen, amount);
            }
        }
    }

    // Interval interiors are inserted before breakpoint thinning and the
    // global grid so they keep a reserved share of a tight budget.
    let interval_budget = if interval_samples.is_empty() {
        0
    } else {
        interval_samples.len().min((budget / 2).max(1))
    };
    push_reserved_share(ordered, seen, interval_samples, lo, hi, interval_budget);

    // Partition remaining budget disjointly across segment-analytic hints,
    // liquidity boundaries, and global domain coverage so dense breakpoints
    // or segments can never starve global coverage to zero.
    let remaining_after_intervals = budget.saturating_sub(ordered.len());
    let has_segments = !segment_analytic.is_empty();
    let has_boundaries = !boundaries.is_empty();
    let has_global = !global.is_empty();
    let active_pools =
        usize::from(has_segments) + usize::from(has_boundaries) + usize::from(has_global);
    let fair_share = remaining_after_intervals
        .checked_div(active_pools)
        .map_or(0, |share| share.max(1));
    let segment_budget = if has_segments {
        segment_analytic.len().min((budget / 3).max(1))
    } else {
        0
    };
    let segment_cap = if has_boundaries && has_global {
        segment_budget.min(remaining_after_intervals.saturating_sub(fair_share))
    } else {
        segment_budget
    };
    push_reserved_share(ordered, seen, segment_analytic, lo, hi, segment_cap);

    let remaining_after_segments = budget.saturating_sub(ordered.len());
    let boundary_budget = if has_boundaries {
        if has_global {
            boundaries.len().min((remaining_after_segments / 2).max(1))
        } else {
            boundaries.len().min(remaining_after_segments)
        }
    } else {
        0
    };
    push_reserved_share(ordered, seen, boundaries, lo, hi, boundary_budget);

    // Global grid gets an evenly-distributed share of whatever budget remains
    // so dense points near `lo` never cause `truncate(budget)` to chop off
    // the upper domain tail, then backfill any remaining slack.
    let remaining_for_global = budget.saturating_sub(ordered.len());
    push_reserved_share(ordered, seen, global, lo, hi, remaining_for_global);
    for &amount in global {
        if ordered.len() >= budget {
            break;
        }
        push_unique(ordered, seen, amount);
    }
    for &amount in segment_analytic {
        if amount >= lo && amount <= hi {
            push_unique(ordered, seen, amount);
        }
    }
    for &amount in boundaries {
        if amount >= lo && amount <= hi {
            push_unique(ordered, seen, amount);
        }
    }

    // Report the complete distinct proposal set, not only the candidates
    // retained by the budget-aware ordering. This keeps
    // `skipped_by_budget` and `candidate_set_fully_evaluated` honest when a
    // dense bin/tick boundary set competes with the global grid.
    let mut total_candidates = HashSet::new();
    total_candidates.insert(lo);
    total_candidates.insert(hi);
    if let Some(estimate) = analytic {
        for amount in [
            estimate,
            estimate.saturating_sub(1),
            estimate.saturating_add(1),
            estimate / 2,
            estimate.saturating_mul(2),
        ] {
            if amount >= lo && amount <= hi {
                total_candidates.insert(amount);
            }
        }
    }
    for amount in segment_analytic
        .iter()
        .chain(boundaries)
        .chain(interval_samples)
        .chain(global)
    {
        if *amount >= lo && *amount <= hi {
            total_candidates.insert(*amount);
        }
    }

    let total = total_candidates.len();
    ordered.truncate(budget);
    total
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

/// Finite input-side depth limit for the analytical fast path. Unlike the
/// fallback's depth hint, this is applied to the analytical domain so the
/// fast path cannot bypass operator-configured utilization and safety bounds.
/// CPMM/unknown mechanisms deliberately return `None`: their reported reserve
/// scale is not a proven maximum executable input.
fn analytical_depth_cap(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    utilization_bps: u64,
    safety_bps: u64,
) -> Option<u64> {
    let direction =
        derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None).ok()?;
    let depth = dex.depth_profile(&loop_def.pool_a, view, direction.swap_for_y)?;
    if depth.absorbable_input == 0 {
        return None;
    }
    let cap = depth_cap_for_mechanisms(
        dex.mechanism(&loop_def.pool_a, view),
        &depth,
        utilization_bps,
        safety_bps,
    );
    u64::try_from(cap).ok()
}

/// Adaptive exact-evaluation budget for `max_candidates == 0`: grows with the
/// log2 of the domain width and is hard-clamped to `[64, 512]` so an
/// "unlimited" configuration can never cause uncontrolled CPU or memory use.
pub(crate) fn adaptive_candidate_budget(span: u64) -> usize {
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
fn depth_sizing_hint_into(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_source: &dyn FlashLoanSource,
    view: &SnapshotView,
    utilization_bps: u64,
    safety_bps: u64,
    scratch: &mut SizingScratch,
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

    scratch.boundary_candidates.clear();
    scratch.boundary_seen.clear();
    // Leg A boundaries are already denominated in loan-mint raw units.
    if let Some(boundaries) = dex.depth_boundaries(&loop_def.pool_a, view, dir_a.swap_for_y) {
        let mut previous = 0u64;
        for boundary in boundaries {
            if let Ok(amount) = u64::try_from(boundary.cumulative_input) {
                push_boundary_neighborhood(
                    &mut scratch.boundary_candidates,
                    &mut scratch.boundary_seen,
                    amount,
                    1,
                    u64::MAX,
                );
                push_segment_midpoint(&mut scratch.boundary_candidates, previous, amount);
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
                        &mut scratch.boundary_candidates,
                        &mut scratch.boundary_seen,
                        amount,
                        1,
                        u64::MAX,
                    );
                    push_segment_midpoint(&mut scratch.boundary_candidates, previous, amount);
                    previous = amount;
                }
            }
        }
    }
    scratch.boundary_candidates.sort_unstable();
    scratch.boundary_candidates.dedup();

    let analytic_estimate =
        closed_form_single_bin_estimate(loop_def, dex, flash_source, view, &depth_a, &depth_b)
            .or_else(|| equalization_estimate(&depth_a, &depth_b));
    scratch.segment_analytic.clear();
    if let Some(boundaries) = leg_b_boundaries.as_ref() {
        let mut built = build_segment_analytic_candidates(
            loop_def,
            dex,
            flash_source,
            view,
            &depth_a,
            boundaries,
        );
        scratch.segment_analytic.append(&mut built);
    }
    if let (Some(fee), Some(fee_minimum)) = (
        flash_source.flash_fee_fraction(&loop_def.flash_reserve, view),
        flash_source.flash_fee_minimum_raw(&loop_def.flash_reserve, view),
    ) {
        if let Some(amount) =
            crate::marginal_stepper::hint_loan_for_hops(crate::marginal_stepper::MarginalHintHops {
                dex,
                view,
                pool_a: &loop_def.pool_a,
                swap_a: dir_a.swap_for_y,
                pool_b: &loop_def.pool_b,
                swap_b: dir_b.swap_for_y,
                min_loan: 1,
                max_loan: u64::MAX,
                flash_fee: fee,
                flash_fee_minimum: fee_minimum,
                margin_bps: 0,
            })
        {
            scratch.segment_analytic.push(amount);
        }
    }
    Some(SizingHint {
        depth_cap,
        analytic_estimate,
    })
}

/// One constant-product analytic segment as `y = A x / (B + C x)`.
fn cp_segment_abc(segment: &AnalyticCurveSegment) -> Option<(BigInt, BigInt, BigInt)> {
    if segment.input_start != 0
        || segment.output_start != 0
        || segment.virtual_input_reserve_num == 0
        || segment.virtual_input_reserve_den == 0
        || segment.marginal_rate_num == 0
        || segment.marginal_rate_den == 0
    {
        return None;
    }
    let n = BigInt::from(segment.marginal_rate_num);
    let d = BigInt::from(segment.marginal_rate_den);
    let rn = BigInt::from(segment.virtual_input_reserve_num);
    let rd = BigInt::from(segment.virtual_input_reserve_den);
    Some((&n * &rn, &d * &rn, d * rd))
}

fn pool_is_damm_v2(pool: &Pubkey, view: &SnapshotView) -> bool {
    view.get(pool)
        .is_some_and(|snapshot| snapshot.owner == DAMM_V2_PROGRAM_ID)
}

/// Fee-aware two-pool CPMM optimum. Candidate only: exact quotes still rank
/// the winner. Fees must already be folded into each adapter curve. The
/// proportional flash fee moves `x*`; a fixed network fee does not.
fn closed_form_two_cpmm_amount(
    first: &AnalyticCurveSegment,
    second: &AnalyticCurveSegment,
    flash_fee: Fraction,
) -> Option<u64> {
    let (a1, b1, c1) = cp_segment_abc(first)?;
    let (a2, b2, c2) = cp_segment_abc(second)?;
    let k = &a2 * &a1;
    let m = &b2 * &b1;
    let n = &b2 * &c1 + &c2 * &a1;
    if k.is_zero() || m.is_zero() || n.is_zero() {
        return None;
    }
    let fee_num = flash_fee.num;
    let fee_den = flash_fee.den;
    let repay_num = fee_den.checked_add(fee_num)?;
    // (M + N x)^2 = K M / gamma, gamma = 1 + f_fl = repay_num / fee_den.
    let radicand_num = &k * &m * BigInt::from(fee_den);
    let radicand_den = BigInt::from(repay_num);
    if radicand_den.is_zero() {
        return None;
    }
    let scaled = (radicand_num << 128) / radicand_den;
    if scaled.is_zero() {
        return None;
    }
    let root_q64 = scaled.sqrt();
    let m_q64 = &m << 64;
    if root_q64 <= m_q64 {
        return None;
    }
    let numerator = root_q64 - m_q64;
    let denominator = n << 64;
    if denominator.is_zero() {
        return None;
    }
    let amount = numerator / denominator;
    amount.to_u64().filter(|value| *value > 0)
}

/// Advisory two-CPMM seed. Skipped unless both legs are constant-product,
/// neither pool is DAMM v2, both adapters publish a single fee-folded CP
/// curve, and the live flash-fee fraction is known. Overflow or missing
/// state returns `None` and leaves the exact-quote search unchanged.
/// Reserved advisory seed: not yet wired into the search, retained pending
/// its integration milestone rather than deleted.
#[allow(dead_code)]
fn closed_form_two_cpmm_seed(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_source: &dyn FlashLoanSource,
    view: &SnapshotView,
    bounds: SizingBounds,
) -> Option<u64> {
    if dex.mechanism(&loop_def.pool_a, view) != PoolMechanism::ConstantProduct
        || dex.mechanism(&loop_def.pool_b, view) != PoolMechanism::ConstantProduct
    {
        return None;
    }
    if pool_is_damm_v2(&loop_def.pool_a, view) || pool_is_damm_v2(&loop_def.pool_b, view) {
        return None;
    }
    let flash_fee =
        known_flash_fee_fraction(flash_source.flash_fee_fraction(&loop_def.flash_reserve, view))?;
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
    let curve_a = dex.analytic_curve_profile(&loop_def.pool_a, view, dir_a.swap_for_y)?;
    let curve_b = dex.analytic_curve_profile(&loop_def.pool_b, view, dir_b.swap_for_y)?;
    if !curve_a.complete
        || !curve_b.complete
        || curve_a.segments.len() != 1
        || curve_b.segments.len() != 1
    {
        return None;
    }
    let amount =
        closed_form_two_cpmm_amount(&curve_a.segments[0], &curve_b.segments[0], flash_fee)?;
    (amount >= bounds.min_loan_amount && amount <= bounds.max_loan_amount).then_some(amount)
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

/// Pure-integer floor of `sqrt(n)` on `u128` (zero heap allocation, zero float).
fn isqrt_u128(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let shift = (128 - n.leading_zeros()).div_ceil(2);
    let mut x = if shift >= 64 {
        1u128 << 64
    } else {
        1u128 << shift
    };
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return x;
        }
        x = next;
    }
}

/// Pure-integer geometric midpoint `floor(sqrt(a * b))` using stack `u128`
/// arithmetic (zero heap allocations, zero floating point). Returns `None`
/// when no strictly interior integer exists between `a` and `b`.
fn integer_geo_mid(a: u64, b: u64) -> Option<u64> {
    if b <= a.saturating_add(1) {
        return None;
    }
    if a == 0 {
        return Some(a + (b - a) / 2);
    }
    let prod = u128::from(a) * u128::from(b);
    let mid = u64::try_from(isqrt_u128(prod)).unwrap_or(a);
    let clamped = mid.clamp(a + 1, b - 1);
    Some(clamped)
}

/// Global candidate set: endpoints, a scale-invariant pure-integer geometric
/// subdivision spanning the ENTIRE `[lo, hi]` domain (eliminating the blind
/// gap produced by fixed-multiplier ladders on wide reserve domains), plus a
/// linear fill for any remaining budget. Sorted, deduplicated, and never
/// exceeding `budget` (endpoints always kept).
pub(crate) fn generate_candidates(lo: u64, hi: u64, budget: usize) -> Vec<u64> {
    let mut set = Vec::with_capacity(budget.max(2));
    let mut seen = HashSet::with_capacity(budget.max(2));
    let mut intervals = Vec::with_capacity(budget.max(2));
    generate_candidates_into(lo, hi, budget, &mut set, &mut seen, &mut intervals);
    set
}

fn generate_candidates_into(
    lo: u64,
    hi: u64,
    budget: usize,
    set: &mut Vec<u64>,
    seen: &mut HashSet<u64>,
    intervals: &mut Vec<(u64, u64)>,
) {
    set.clear();
    seen.clear();
    intervals.clear();
    if lo == hi {
        set.push(lo);
        return;
    }

    let budget = budget.max(2);
    let span = u128::from(hi - lo);
    let cardinality = span + 1;

    // Exhaustively inspect small integer domains whenever the evaluation
    // budget covers every raw-unit amount; wider domains remain bounded.
    if cardinality <= budget as u128 {
        set.extend(lo..=hi);
        return;
    }

    let lo_u = u128::from(lo);
    set.push(lo);
    set.push(hi);
    seen.insert(lo);
    seen.insert(hi);

    // Pure-integer log-space BFS subdivision: split the interval with the
    // largest relative ratio `upper / lower` (tie-break by wider absolute
    // span). Unlike a fixed 1.1x ladder, this spans `[lo, hi]` evenly across
    // every order of magnitude even when `hi` is 10^13 or `u64::MAX`.
    let ladder_budget = budget.saturating_mul(2) / 3;
    intervals.push((lo, hi));
    while set.len() < ladder_budget && !intervals.is_empty() {
        let mut best_idx = 0usize;
        let mut best_key = (0u128, 0u128);
        for (idx, &(a, b)) in intervals.iter().enumerate() {
            // Exact pure-integer relative-ratio metric: scaled ratio
            // `floor(b * 1_000_000 / max(a, 1))`, capped at u128::MAX.
            // Splits intervals uniformly in log-space across the entire domain
            // without falling back to absolute width prematurely.
            let denom = u128::from(a.max(1));
            let scaled_ratio = u128::from(b).saturating_mul(1_000_000) / denom;
            let width = u128::from(b - a);
            let key = (scaled_ratio, width);
            if key > best_key {
                best_key = key;
                best_idx = idx;
            }
        }
        let (a, b) = intervals.swap_remove(best_idx);
        let Some(mid) = integer_geo_mid(a, b) else {
            continue;
        };
        if seen.insert(mid) {
            set.push(mid);
        }
        if mid > a + 1 {
            intervals.push((a, mid));
        }
        if b > mid + 1 {
            intervals.push((mid, b));
        }
    }

    set.sort_unstable();
    set.dedup();

    if set.len() < budget {
        let remaining = budget - set.len();
        for i in 1..=remaining {
            if set.len() >= budget {
                break;
            }
            let offset = arb_math::mul_div_floor(
                span,
                u128::from(i as u64),
                u128::from((remaining + 1) as u64),
            )
            .unwrap_or(span)
            .min(span);
            let point = u64::try_from(lo_u + offset).unwrap_or(hi);
            if seen.insert(point) {
                set.push(point);
            }
        }
        set.sort_unstable();
        set.dedup();
    }

    if set.len() <= budget {
        return;
    }

    let stride = set.len().div_ceil(budget);
    let mut write_idx = 0usize;
    let total_len = set.len();
    for idx in 0..total_len {
        if idx % stride == 0 || idx + 1 == total_len {
            set[write_idx] = set[idx];
            write_idx += 1;
        }
    }
    set.truncate(write_idx);
    set.sort_unstable();
    set.dedup();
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
    fn landing_probability_prefers_tracker_then_prior_then_none() {
        let tracker = |bid: u64| (bid >= 20_000).then_some((1, 4));
        assert_eq!(
            resolve_landing_probability(25_000, Some(&tracker), Some(2_500)),
            Some((1, 4))
        );
        assert_eq!(
            resolve_landing_probability(1_000, Some(&tracker), Some(2_500)),
            Some((2_500, 10_000))
        );
        assert_eq!(
            resolve_landing_probability(1_000, None::<&fn(u64) -> Option<(u128, u128)>>, None),
            None
        );
    }

    #[test]
    fn ev_winner_requires_positive_scored_net() {
        let winner =
            select_landing_ev_winner(&[(2_000, -10, 1_000_000), (1_000, 50, 40), (1_500, 40, 80)]);
        assert_eq!(winner, Some((1_500, 40, 80)));
        assert_eq!(
            select_landing_ev_winner(&[(2_000, 0, 99), (3_000, -1, 50)]),
            None
        );
    }

    #[test]
    fn top_k_evaluated_sizes_is_bounded_by_eight() {
        let evaluated: Vec<(u64, i128)> = (1..=20).map(|i| (i, i128::from(i))).collect();
        let top = top_k_evaluated_sizes(&evaluated, evaluated.len());
        assert_eq!(top.len(), LANDING_EV_RERANK_K);
        assert_eq!(top[0], (20, 20));
        assert_eq!(top[7], (13, 13));
    }

    #[test]
    fn integer_square_root_is_exact_at_boundaries() {
        for value in [0, 1, 2, 3, 4, 15, 16, 17, u128::MAX] {
            let root = isqrt_u128(value);
            assert!(root * root <= value);
            let next_square = root.checked_add(1).and_then(|next| next.checked_mul(next));
            assert!(
                next_square.is_none_or(|square| square > value),
                "root {root} is not the floor square root of {value}"
            );
        }
    }

    #[test]
    fn global_grid_covers_a_wide_domain_multiplicatively() {
        // A 514k-SOL upper bound with a 128-quote budget must still inspect
        // trade-sized principals instead of jumping from raw-unit dust to
        // the reserve ceiling through a linear grid.
        let hi = 514_000u64 * 1_000_000_000;
        let candidates = generate_candidates(2, hi, 128);
        assert_eq!(candidates.len(), 128);
        assert_eq!(candidates.first(), Some(&2));
        assert_eq!(candidates.last(), Some(&hi));
        assert!(candidates
            .windows(2)
            .all(|pair| { pair[0] < pair[1] && u128::from(pair[1]) <= u128::from(pair[0]) * 2 }));
        assert!(
            candidates
                .iter()
                .any(|amount| (700_000_000..=1_300_000_000).contains(amount)),
            "grid omitted the 1-SOL neighborhood"
        );
    }

    #[test]
    fn candidates_cover_endpoints_and_dedup() {
        let c = generate_candidates(1_000, 1_000, 16);
        assert_eq!(c, vec![1_000]);

        let c = generate_candidates(1_000, 64_000, 32);
        assert_eq!(c.first(), Some(&1_000));
        assert_eq!(c.last(), Some(&64_000));
        assert!(c.windows(2).all(|w| w[0] < w[1]));
        assert!(c.len() <= 32, "len {}", c.len());
        // Geometric ladder: dense sampling near the low end (scale-invariant).
        assert!(c.iter().filter(|&&v| v < 4_000).count() >= 4);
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
    fn candidates_cover_wide_domains_without_blind_gap() {
        // On [1, 1e13] with budget 256, the old 1.1x ladder stopped near ~1e7
        // and jumped linearly to ~1.16e11 (a 10,000x blind gap). The new
        // pure-integer geometric subdivision must cover every decade.
        let c = generate_candidates(1, 10_000_000_000_000, 256);
        assert_eq!(c.first(), Some(&1));
        assert_eq!(c.last(), Some(&10_000_000_000_000));
        assert!(c.len() <= 256);
        assert!(c.windows(2).all(|w| w[0] < w[1]));
        for decade in 0u32..13 {
            let lo = 10u64.pow(decade);
            let hi = 10u64.pow(decade + 1);
            assert!(
                c.iter().any(|&v| v >= lo && v < hi),
                "missing candidate in decade [{lo}, {hi})"
            );
        }

        // Also verify u64::MAX does not overflow and stays sorted/bounded.
        let wide = generate_candidates(1, u64::MAX, 256);
        assert_eq!(wide.first(), Some(&1));
        assert_eq!(wide.last(), Some(&u64::MAX));
        assert!(wide.len() <= 256);
        assert!(wide.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn prioritize_candidates_does_not_starve_global_grid_when_dense() {
        let global: Vec<u64> = (1..=100).map(|i| i * 1_000_000).collect();
        let segment: Vec<u64> = (1..=80).map(|i| i * 10 + 5).collect();
        let boundaries: Vec<u64> = (1..=80).map(|i| i * 100 + 3).collect();
        let interval_samples: Vec<u64> = (1..=20).map(|i| i * 5_000).collect();
        let (values, _) = prioritize_candidates(CandidatePriorityInputs {
            lo: 1,
            hi: 100_000_000,
            budget: 96,
            analytic: None,
            segment_analytic: &segment,
            boundaries: &boundaries,
            interval_samples: &interval_samples,
            global: &global,
        });
        assert!(values.len() <= 96);
        let global_kept = global.iter().filter(|v| values.contains(v)).count();
        assert!(
            global_kept >= 8,
            "global grid starved: only {global_kept} kept out of {}",
            values.len()
        );
    }

    #[test]
    fn boundary_candidates_include_both_sides_and_deduplicate() {
        let mut values = Vec::new();
        let mut seen = HashSet::new();
        push_boundary_neighborhood(&mut values, &mut seen, 100, 1, 1_000);
        push_boundary_neighborhood(&mut values, &mut seen, 100, 1, 1_000);
        assert_eq!(values, vec![100, 99, 101]);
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
        let (values, total) = prioritize_candidates(CandidatePriorityInputs {
            lo: 1,
            hi: 1_000,
            budget: 3,
            analytic: Some(777),
            segment_analytic: &[],
            boundaries: &[300, 600],
            interval_samples: &[],
            global: &global,
        });
        assert_eq!(values, vec![1, 1_000, 777]);
        assert!(total > values.len());
    }

    #[test]
    fn segment_analytic_candidates_are_sampled_before_global_grid() {
        let global = generate_candidates(1, 10_000, 32);
        let segment = [400, 500, 600, 700, 800, 900];
        let (values, _) = prioritize_candidates(CandidatePriorityInputs {
            lo: 1,
            hi: 10_000,
            budget: 8,
            analytic: None,
            segment_analytic: &segment,
            boundaries: &[],
            interval_samples: &[],
            global: &global,
        });
        assert_eq!(values.first(), Some(&1));
        assert_eq!(values.get(1), Some(&10_000));
        assert!(values.contains(&400));
        assert!(values.contains(&700));
    }

    #[test]
    fn candidate_priority_samples_boundaries_without_losing_endpoints() {
        let global = generate_candidates(1, 10_000, 32);
        let boundaries: Vec<u64> = (100..=9_900).step_by(100).collect();
        let (values, _) = prioritize_candidates(CandidatePriorityInputs {
            lo: 1,
            hi: 10_000,
            budget: 12,
            analytic: None,
            segment_analytic: &[],
            boundaries: &boundaries,
            interval_samples: &[],
            global: &global,
        });
        assert_eq!(values.first(), Some(&1));
        assert_eq!(values.get(1), Some(&10_000));
        assert!(values.len() <= 12);
        assert!(values.iter().any(|v| *v >= 100 && *v <= 9_900));
    }

    #[test]
    fn interval_samples_keep_a_reserved_share_apart_from_breakpoints() {
        let global = generate_candidates(1, 10_000, 128);
        let boundaries: Vec<u64> = (100..=9_900).step_by(50).collect();
        let interval_samples = [1_250, 2_500, 3_750, 5_000, 6_250, 7_500, 8_750];
        let (values, _) = prioritize_candidates(CandidatePriorityInputs {
            lo: 1,
            hi: 10_000,
            budget: 16,
            analytic: None,
            segment_analytic: &[],
            boundaries: &boundaries,
            interval_samples: &interval_samples,
            global: &global,
        });
        assert_eq!(values.first(), Some(&1));
        assert_eq!(values.get(1), Some(&10_000));
        assert!(values.len() <= 16);
        for sample in interval_samples {
            assert!(
                values.contains(&sample),
                "interval interior {sample} was starved by breakpoints or the global grid: {values:?}"
            );
        }
    }

    #[test]
    fn production_budget_keeps_interval_interiors_when_breakpoints_are_dense() {
        let global = generate_candidates(1, 1_000_000, 128);
        let boundaries: Vec<u64> = (1_000..=999_000).step_by(1_000).collect();
        let interval_samples: Vec<u64> = (0..MAX_INTERVAL_SAMPLES)
            .map(|i| 2_000 + (i as u64) * 3_000)
            .collect();
        let (values, _) = prioritize_candidates(CandidatePriorityInputs {
            lo: 1,
            hi: 1_000_000,
            budget: 128,
            analytic: None,
            segment_analytic: &[],
            boundaries: &boundaries,
            interval_samples: &interval_samples,
            global: &global,
        });
        assert_eq!(values.first(), Some(&1));
        assert_eq!(values.get(1), Some(&1_000_000));
        assert!(values.len() <= 128);
        let kept_global = global
            .iter()
            .filter(|candidate| values.contains(candidate))
            .count();
        assert!(
            kept_global >= 26,
            "dense breakpoints starved the global multiplicative grid: kept {kept_global} of 128"
        );
        let kept = interval_samples
            .iter()
            .filter(|sample| values.contains(sample))
            .count();
        assert_eq!(
            kept,
            interval_samples.len(),
            "production budget must quote every generated interval interior, kept {kept} of {}",
            interval_samples.len()
        );
    }

    fn cp_segment(reserve_in: u128, reserve_out: u128) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start: 0,
            output_start: 0,
            input_capacity: u128::MAX,
            marginal_rate_num: reserve_out,
            marginal_rate_den: reserve_in,
            virtual_input_reserve_num: reserve_in,
            virtual_input_reserve_den: 1,
        }
    }

    #[test]
    fn two_cpmm_closed_form_matches_zero_fee_hand_window() {
        let first = cp_segment(1_000, 2_000);
        let second = cp_segment(2_000, 1_200);
        let amount = closed_form_two_cpmm_amount(&first, &second, Fraction::ZERO).expect("seed");
        assert!(
            (47..=48).contains(&amount),
            "zero-fee two-CPMM seed {amount} should sit next to the continuous root near 47.72"
        );
    }

    #[test]
    fn two_cpmm_closed_form_moves_with_the_flash_fee() {
        let first = cp_segment(1_000, 2_000);
        let second = cp_segment(2_000, 1_200);
        let zero = closed_form_two_cpmm_amount(&first, &second, Fraction::ZERO).expect("zero fee");
        let taxed = closed_form_two_cpmm_amount(
            &first,
            &second,
            Fraction::new(1, 10).expect("10% flash fee"),
        )
        .expect("taxed seed");
        assert!(
            taxed < zero,
            "a proportional flash fee must shrink the continuous seed: taxed={taxed} zero={zero}"
        );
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
    use super::{is_size_invariant_quote_error, is_size_invariant_token_extension_error};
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

    #[test]
    fn empty_pool_liquidity_at_min_loan_aborts_but_larger_amount_continues() {
        let empty = ArbError::Protocol("dlmm quote_exact_in: Pool out of liquidity".into());
        let missing_bins =
            ArbError::Protocol("pool X: no bin array with liquidity within take range 16".into());
        assert!(is_size_invariant_quote_error(&empty, 2, 2));
        assert!(is_size_invariant_quote_error(&missing_bins, 2, 2));
        // At a larger size, smaller candidates may still succeed.
        assert!(!is_size_invariant_quote_error(&empty, 10_000, 2));
        assert!(!is_size_invariant_quote_error(&missing_bins, 10_000, 2));
    }
}
