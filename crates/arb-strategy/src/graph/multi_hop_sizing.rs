use super::depth_sizing::{
    build_depth_aware_candidate_inputs, map_depth_boundary_to_loan, sample_evenly,
    select_budgeted_candidate_inputs, select_stratified_boundary_centers,
};
use super::evaluation::{evaluate_multi_hop_route_validated, validate_multi_hop_route_topology};
use super::topology::{MultiHopArbPlan, MultiHopRoute, PoolEdge, MAX_ROUTE_HOPS};
use crate::{
    convert_costs_conservative,
    optimizer::{adaptive_candidate_budget, SizingBounds},
    segments::{interval_interior_samples, INTERVAL_SAMPLES_PER_INTERVAL, MAX_INTERVAL_SAMPLES},
    ExternalCosts,
};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_types::{SnapshotView, SwapForY};
use solana_pubkey::Pubkey;
use std::collections::HashMap;

/// Collect liquidity transition inputs only along the fixed route being
/// sized. This avoids exploring permutations of the route's pools and keeps
/// preselection bounded by hop count rather than the full graph search budget.
pub(super) fn collect_fixed_route_depth_candidate_groups(
    route: &MultiHopRoute,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
) -> Vec<Vec<u64>> {
    const MAX_BOUNDARIES_PER_HOP: usize = 8;

    let mut groups = Vec::with_capacity(route.hops.len());
    let mut prefix = Vec::with_capacity(route.hops.len());

    for hop in &route.hops {
        let depth = dex.depth_profile(&hop.pool, view, hop.direction.swap_for_y);
        let mut raw_targets = Vec::new();

        if let Some(depth) = depth {
            if depth.first_step_depth > 0 {
                raw_targets.push(u128::from(depth.first_step_depth));
            }
            // For constant-product pools this is a reserve reference scale,
            // not a hard input cap. It remains only an advisory sample point.
            if depth.absorbable_input > 0 {
                raw_targets.push(depth.absorbable_input);
            }
        }
        if let Some(boundaries) = dex.depth_boundaries(&hop.pool, view, hop.direction.swap_for_y) {
            raw_targets.extend(
                boundaries
                    .into_iter()
                    .map(|boundary| boundary.cumulative_input),
            );
        }
        let mut capacities = [0u128; 64];
        let fill = dex.swap_boundary_capacities_into(
            &hop.pool,
            view,
            hop.direction.swap_for_y,
            &mut capacities,
        );
        raw_targets.extend(capacities.into_iter().take(fill.written.min(64)));

        let targets = raw_targets
            .into_iter()
            .filter_map(|target| u64::try_from(target).ok())
            .collect::<Vec<_>>();
        let sampled = sample_evenly(&targets, MAX_BOUNDARIES_PER_HOP);

        // The prefix changes at every hop. Its cache must not be shared with
        // another prefix, otherwise the same loan amount could reuse an
        // intermediate output computed from a different set of swaps.
        let mut prefix_cache = HashMap::new();
        let mut mapped = sampled
            .into_iter()
            .filter_map(|target| {
                map_depth_boundary_to_loan(
                    dex,
                    view,
                    route.loan_mint,
                    &prefix,
                    u128::from(target),
                    bounds,
                    &mut prefix_cache,
                )
            })
            .collect::<Vec<_>>();
        mapped.sort_unstable();
        mapped.dedup();
        if !mapped.is_empty() {
            groups.push(mapped);
        }

        prefix.push(PoolEdge {
            pool: hop.pool,
            input_mint: hop.direction.input_mint,
            output_mint: hop.direction.output_mint,
            swap_for_y: hop.direction.swap_for_y,
            mechanism: dex.mechanism(&hop.pool, view),
            marginal_rate: depth.and_then(|profile| profile.rate()),
        });
    }

    groups
}

/// Reject a fee-adjusted marginal rate at or below par, then return inverted
/// swap-boundary loan amounts as sizing candidates. The selected principal is
/// still the later exact-quote maximum of net profit after fees.
fn multi_hop_segment_candidates(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
) -> ArbResult<(Vec<u64>, bool)> {
    if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS {
        return Ok((Vec::new(), false));
    }
    let mut hops = [crate::segments::SegmentHop {
        pool: Pubkey::default(),
        swap_for_y: SwapForY::X_TO_Y,
    }; MAX_ROUTE_HOPS];
    for (index, hop) in route.hops.iter().enumerate() {
        hops[index] = crate::segments::SegmentHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        };
    }
    let hop_count = route.hops.len();
    let available = flash_source
        .flash_loan_max_amount(&route.flash_reserve, view)
        .unwrap_or(bounds.max_loan_amount)
        .min(bounds.max_loan_amount);
    let flash_fee = flash_source.flash_fee_fraction(&route.flash_reserve, view);
    if available < bounds.min_loan_amount || bounds.min_loan_amount == 0 {
        return Ok((Vec::new(), false));
    }
    if crate::segments::route_marginal_verdict(dex, view, &hops[..hop_count], flash_fee, 0)
        == crate::evaluation::SpreadVerdict::Reject
    {
        return Err(ArbError::Optimizer(format!(
            "no feasible loan amount in [{}, {}]: evaluated 0, infeasible 0; marginal spread rejects the route before sizing",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let mut collected = Vec::with_capacity(64);
    let collection = crate::segments::collect_breakpoints_into(
        dex,
        view,
        &hops[..hop_count],
        bounds.min_loan_amount,
        available,
        &mut collected,
    );
    crate::segments::augment_marginal_hint_vec(
        &mut collected,
        crate::segments::MarginalHintRequest {
            dex,
            view,
            hops: &hops[..hop_count],
            flash_fee,
            flash_fee_minimum: flash_source.flash_fee_minimum_raw(&route.flash_reserve, view),
            min_loan: bounds.min_loan_amount,
            max_loan: available,
            margin_bps: 0,
        },
    );
    Ok((collected, collection.is_complete()))
}

/// Generate a continuous-model maximizer as an extra exact-quote seed.
/// The seed is advisory only: the bounded optimizer still ranks actual protocol
/// quotes after the caller's complete cost scorer and price-impact constraints.
/// Uses the best-effort solver so a partial-coverage edge (curve ends while
/// marginal profit is still positive) still yields an advisory seed; that
/// seed carries `continuous_model_maximum_proven = false`, which this
/// helper propagates to the caller instead of filtering the seed out.
/// Note: this seed uses `tip_policy: None` with fixed external costs, so it
/// does not model piecewise dynamic-tip floor/cap kinks; exact quote scoring
/// remains authoritative for integer rounding and dynamic tip regimes.
fn analytical_multi_hop_seed(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    costs: &ExternalCosts,
) -> (Option<u64>, bool) {
    let hops = route
        .hops
        .iter()
        .map(|hop| crate::analytical::AnalyticalHop {
            pool: hop.pool,
            swap_for_y: hop.direction.swap_for_y,
        })
        .collect::<Vec<_>>();
    let Some(fixed_external_cost_raw) = costs.total_lamports().ok().and_then(|total| {
        convert_costs_conservative(total, &route.loan_mint, costs.raw_per_lamport).ok()
    }) else {
        return (None, false);
    };
    let Ok(sizing) = crate::analytical::optimize_analytical_route_best_effort(
        crate::analytical::AnalyticalRouteRequest {
            hops: &hops,
            flash_reserve: &route.flash_reserve,
            flash_source,
            dex,
            view,
            min_loan_amount: bounds.min_loan_amount,
            max_loan_amount: bounds.max_loan_amount,
            fixed_external_cost_raw,
            tip_policy: None,
        },
    ) else {
        return (None, false);
    };
    // Partial-coverage advisory seeds keep `continuous_model_maximum_proven
    // = false`; only a fully proven continuous maximum propagates `true`.
    (
        Some(sizing.loan_amount),
        sizing.continuous_model_maximum_proven,
    )
}

/// Sizing result for a multi-hop route.
#[derive(Debug, Clone)]
pub struct MultiHopSizingReport {
    /// Best exact-quoted feasible plan found by this sizing pass.
    pub plan: MultiHopArbPlan,
    /// Smallest evaluated input with positive net profit, if any.
    pub min_profitable_input: Option<u64>,
    /// Largest evaluated input with positive net profit, if any.
    pub max_profitable_input: Option<u64>,
    /// Net profit of the best plan after flash fee and lamport costs, in raw loan-mint units.
    pub best_net_after_fees: i128,
    /// Largest evaluated input that produced a feasible plan.
    pub max_safe_input: u64,
    /// Exact-quoted candidate inputs evaluated in this pass.
    pub evaluated: usize,
    /// Evaluated candidates with no feasible quote or plan.
    pub infeasible: usize,
    /// Exact-quoted candidates rejected because one or more hops exceeded the configured impact cap.
    pub price_impact_rejected: usize,
    /// Exact-quoted candidates rejected because one or more hops had no impact measurement.
    pub price_impact_unknown: usize,
    /// Exact-quote seed from the continuous segmented-curve optimizer. May
    /// be a proven continuous maximum, or an unproven partial-coverage
    /// advisory seed (then `continuous_model_maximum_proven` is false).
    pub analytical_seed: Option<u64>,
    /// Whether the analytical seed is a proven continuous-model maximum (`false` for partial-coverage advisory seeds).
    pub continuous_model_maximum_proven: bool,
    /// Full exact-quote evaluation budget for this sizing pass.
    pub evaluation_budget: usize,
    /// True when the bounded exact-quote evaluation budget was consumed.
    pub evaluation_budget_exhausted: bool,
    /// True when every hop supported boundary enumeration without truncation.
    pub boundaries_complete: bool,
    /// Number of exact adapter curve segments composed by the analytical
    /// solver on the fast path; 0 when the legacy bounded search produced
    /// the plan (it does not compose analytical curve segments).
    pub analytical_curve_segments: usize,
    /// Why the returned plan was selected: `analytical_neighbor`,
    /// `boundary_min`, `boundary_max`, or `bounded_search`.
    pub selection_reason: &'static str,
}

const GOLDEN_LEFT_NUMERATOR: u128 = 381_966_011;
const GOLDEN_RIGHT_NUMERATOR: u128 = 618_033_989;
const GOLDEN_DENOMINATOR: u128 = 1_000_000_000;

/// Integer-only golden-section points. Returns None when the interval is too
/// narrow to represent two distinct interior u64 samples.
pub(super) fn golden_section_integer_points(low: u64, high: u64) -> Option<(u64, u64)> {
    let width = u128::from(high.checked_sub(low)?);
    if width < 3 {
        return None;
    }
    let left_offset = width.checked_mul(GOLDEN_LEFT_NUMERATOR)? / GOLDEN_DENOMINATOR;
    let right_offset = width.checked_mul(GOLDEN_RIGHT_NUMERATOR)? / GOLDEN_DENOMINATOR;
    let x1 = low.checked_add(u64::try_from(left_offset).ok()?)?;
    let x2 = low.checked_add(u64::try_from(right_offset).ok()?)?;
    (low < x1 && x1 < x2 && x2 < high).then_some((x1, x2))
}

fn golden_section_left_point(low: u64, high: u64) -> Option<u64> {
    golden_section_integer_points(low, high).map(|points| points.0)
}

fn golden_section_right_point(low: u64, high: u64) -> Option<u64> {
    golden_section_integer_points(low, high).map(|points| points.1)
}

/// Quote traversal identity used only to constrain local refinement. It
/// captures the per-hop tick/bin landing and the auxiliary arrays actually
/// traversed. A change means the objective crossed a protocol segment boundary
/// and Golden Section Search must stop; exact boundary samples remain in the
/// global candidate set regardless.
fn multi_hop_quote_segment_signature(plan: &MultiHopArbPlan) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |value: u64| {
        hash ^= value;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };

    for (index, quote) in plan.legs.iter().enumerate() {
        mix(index as u64);
        mix(quote
            .next_initialized_tick
            .map(|tick| tick as u32 as u64)
            .unwrap_or(u64::MAX));
        mix(quote
            .end_bin
            .map(|bin| bin as u32 as u64)
            .unwrap_or(u64::MAX - 1));
        mix(u64::from(quote.swap_for_y.0));
        mix(quote.traversed_aux_accounts.len() as u64);
        for key in &quote.traversed_aux_accounts {
            let bytes = key.to_bytes();
            let (chunks, _) = bytes.as_chunks::<8>();
            for chunk in chunks {
                mix(u64::from_le_bytes(*chunk));
            }
        }
    }
    hash
}

/// Bounded integer sizing search (global coarse grid + discrete-boundary
/// sampling + segment-guarded Golden Section refinement) for a
/// [`MultiHopRoute`].
pub fn optimize_multi_hop_loan_amount(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
) -> ArbResult<MultiHopSizingReport> {
    optimize_multi_hop_loan_amount_scored(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        |plan| (plan.net_profit_raw, plan.net_profit_raw),
    )
}

/// Bounded multi-hop sizing with a caller-supplied tie-breaker and net score.
/// The callback returns (secondary_ev_score, net_profit_after_all_modeled_costs);
/// net profit is always the primary objective, while EV only breaks exact net ties.
#[allow(clippy::too_many_arguments)]
pub fn optimize_multi_hop_loan_amount_scored<F>(
    route: &MultiHopRoute,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
    score: F,
) -> ArbResult<MultiHopSizingReport>
where
    F: Fn(&MultiHopArbPlan) -> (i128, i128),
{
    optimize_multi_hop_loan_amount_scored_with_impact_limit(
        route,
        flash_source,
        dex,
        view,
        bounds,
        max_candidates,
        costs,
        None,
        score,
    )
}

/// Bounded multi-hop sizing that applies a per-hop impact cap to every exact
/// candidate before scoring it. The quote remains authoritative: this is a
/// candidate admissibility constraint, not a continuous-curve extrapolation.
#[allow(clippy::too_many_arguments)]
pub fn optimize_multi_hop_loan_amount_scored_with_impact_limit<F>(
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
    let (segment_candidates, boundaries_complete) =
        multi_hop_segment_candidates(route, flash_source, dex, view, bounds)?;
    // Analytical curve composition provides a proven continuous maximizer
    // when the hydrated protocol profiles cover the whole feasible domain,
    // or an unproven partial-coverage advisory seed when they do not.
    // Always keep it as an additional exact-quote seed, never as the final
    // plan; `continuous_model_maximum_proven` stays false for partial seeds.
    let (analytical_seed, analytical_proven) =
        analytical_multi_hop_seed(route, flash_source, dex, view, bounds, costs);
    let analytical_seed = analytical_seed
        .filter(|amount| (bounds.min_loan_amount..=bounds.max_loan_amount).contains(amount));
    let analytical_proven = analytical_proven && analytical_seed.is_some();
    // `0` means the same adaptive exact-quote budget as two-pool sizing.
    // A fixed 64-point search can miss the loan whose full-cycle net profit
    // is highest, especially when the first hop's output keeps rising after
    // the cycle peak.
    let budget_total = if max_candidates == 0 {
        adaptive_candidate_budget(bounds.max_loan_amount - bounds.min_loan_amount)
    } else {
        max_candidates
    };
    // Reserve a bounded portion for refinement around the best globally
    // sampled amount and one exact quote at the analytical maximum seed.
    // Small budgets remain valid and never exceed the caller's total budget.
    let refinement_budget = if budget_total >= 8 {
        (budget_total / 4).max(1)
    } else {
        0
    };
    let seed_budget = if analytical_seed.is_some() && budget_total > refinement_budget + 1 {
        1
    } else {
        0
    };
    let coarse_budget = budget_total
        .saturating_sub(refinement_budget)
        .saturating_sub(seed_budget)
        .max(1);

    // Map only this route's hydrated pool/bin/tick/range boundaries back
    // into loan-mint inputs before sampling the coarse grid. The helper follows
    // the ordered route prefixes directly; exact quotes remain authoritative.
    let mut depth_groups = collect_fixed_route_depth_candidate_groups(route, dex, view, bounds);
    if !segment_candidates.is_empty() {
        depth_groups.push(segment_candidates.clone());
    }
    let boundary_center_budget = if coarse_budget >= 6 {
        coarse_budget / 4
    } else {
        0
    };
    let boundary_centers =
        select_stratified_boundary_centers(&depth_groups, boundary_center_budget);
    let mut all_candidate_inputs = build_depth_aware_candidate_inputs(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &boundary_centers,
        coarse_budget,
    );
    let mut interval_knots = boundary_centers.clone();
    interval_knots.extend(segment_candidates.iter().copied());
    let interval_samples = interval_interior_samples(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &interval_knots,
        INTERVAL_SAMPLES_PER_INTERVAL,
        MAX_INTERVAL_SAMPLES,
    );
    all_candidate_inputs.extend(interval_samples.iter().copied());
    all_candidate_inputs.sort_unstable();
    all_candidate_inputs.dedup();
    let mut grid = select_budgeted_candidate_inputs(
        &all_candidate_inputs,
        &boundary_centers,
        &interval_samples,
        coarse_budget,
    );
    if seed_budget > 0 {
        if let Some(seed) = analytical_seed {
            grid.push(seed);
            grid.sort_unstable();
            grid.dedup();
        }
    }

    struct SearchState {
        memo: HashMap<u64, Option<MultiHopArbPlan>>,
        best_amount: Option<u64>,
        best_score: Option<(bool, i128, i128)>,
        min_profitable_input: Option<u64>,
        max_profitable_input: Option<u64>,
        max_safe_input: u64,
        evaluated: usize,
        infeasible: usize,
        price_impact_rejected: usize,
        price_impact_unknown: usize,
        budget: usize,
    }
    let mut state = SearchState {
        memo: HashMap::with_capacity(budget_total),
        best_amount: None,
        best_score: None,
        min_profitable_input: None,
        max_profitable_input: None,
        max_safe_input: 0,
        evaluated: 0,
        infeasible: 0,
        price_impact_rejected: 0,
        price_impact_unknown: 0,
        // The coarse grid is capped at coarse_budget, leaving the remainder
        // of the total evaluation budget available for local refinement.
        budget: budget_total,
    };

    let topology_error = validate_multi_hop_route_topology(route, dex, view)
        .err()
        .map(|error| error.to_string());
    let mut first_infeasible_reason: Option<(u64, String)> = None;
    let mut infeasible_reason_counts: HashMap<String, usize> = HashMap::new();
    let mut probe = |amount: u64, st: &mut SearchState| {
        if st.budget == 0 || st.memo.contains_key(&amount) {
            return;
        }
        st.budget -= 1;
        if let Some(reason) = topology_error.as_ref() {
            st.budget = 0;
            st.infeasible += 1;
            if first_infeasible_reason.is_none() {
                first_infeasible_reason = Some((amount, reason.clone()));
            }
            *infeasible_reason_counts.entry(reason.clone()).or_default() += 1;
            st.memo.insert(amount, None);
            return;
        }
        match evaluate_multi_hop_route_validated(route, flash_source, dex, view, amount, costs) {
            Ok(plan) => {
                st.evaluated += 1;
                if let Some(limit_bps) = price_impact_limit_bps {
                    let impacts = plan
                        .legs
                        .iter()
                        .map(|leg| leg.price_impact_bps)
                        .collect::<Vec<_>>();
                    if let Err(rejection) = crate::risk::check_price_impact_bps(
                        &impacts,
                        plan.route.hops.len(),
                        limit_bps,
                    ) {
                        // Record the classified reason (RUN14): previously
                        // impact rejections were counted but never entered
                        // the histogram, so an all-impact-rejected search
                        // reported an empty `first failure` and classified
                        // as generic `no_feasible_loan_amount`.
                        let reason = match &rejection {
                            arb_errors::RiskRejection::PriceImpactLimit { .. } => {
                                st.price_impact_rejected += 1;
                                format!(
                                    "price impact limit exceeded at loan {amount}: impacts_bps={impacts:?} limit_bps={limit_bps}"
                                )
                            }
                            arb_errors::RiskRejection::PriceImpactUnavailable { .. } => {
                                st.price_impact_unknown += 1;
                                format!(
                                    "price impact unavailable at loan {amount}: impacts_bps={impacts:?}"
                                )
                            }
                            _ => rejection.to_string(),
                        };
                        if first_infeasible_reason.is_none() {
                            first_infeasible_reason = Some((amount, reason.clone()));
                        }
                        *infeasible_reason_counts.entry(reason).or_default() += 1;
                        st.infeasible += 1;
                        st.memo.insert(amount, None);
                        return;
                    }
                }
                st.max_safe_input = st.max_safe_input.max(amount);
                let (expected_value, scored_net_profit) = score(&plan);
                // The scorer's net value already reflects the candidate's own
                // modeled costs (for example, replacing a stale pass-1 Jito
                // tip with the candidate-specific dynamic tip). Requiring
                // `plan.net_profit_raw > 0` here would falsely reject a smaller
                // profitable candidate whenever `costs.tip_lamports` holds a
                // larger previous-pass tip.
                let is_profitable = scored_net_profit > 0;
                if is_profitable {
                    st.min_profitable_input =
                        Some(st.min_profitable_input.map_or(amount, |m| m.min(amount)));
                    st.max_profitable_input =
                        Some(st.max_profitable_input.map_or(amount, |m| m.max(amount)));
                }
                // Exact net profit after every modeled cost is the primary
                // sizing objective. Landing-adjusted EV is only a tie-breaker;
                // it must never select a smaller-profit principal over a
                // higher-profit exact quote. When the whole range loses,
                // retain the least-bad net result.
                let candidate_score = if is_profitable {
                    (true, scored_net_profit, expected_value)
                } else {
                    (false, i128::MIN, scored_net_profit)
                };
                if st.best_score.is_none_or(|best| candidate_score > best) {
                    st.best_score = Some(candidate_score);
                    st.best_amount = Some(amount);
                }
                st.memo.insert(amount, Some(plan));
            }
            Err(error) => {
                if crate::optimizer::is_size_invariant_quote_error(
                    &error,
                    amount,
                    bounds.min_loan_amount,
                ) {
                    st.budget = 0;
                }
                st.infeasible += 1;
                let reason = error.to_string();
                let bounded_reason = reason.chars().take(512).collect::<String>();
                if first_infeasible_reason.is_none() {
                    first_infeasible_reason = Some((amount, bounded_reason.clone()));
                }
                *infeasible_reason_counts.entry(bounded_reason).or_default() += 1;
                st.memo.insert(amount, None);
            }
        }
    };

    let score_key = |plan: &MultiHopArbPlan| {
        let (expected_value, scored_net_profit) = score(plan);
        let is_profitable = scored_net_profit > 0;
        if is_profitable {
            (true, scored_net_profit, expected_value)
        } else {
            (false, i128::MIN, scored_net_profit)
        }
    };

    // Stage 1: evaluate the complete bounded coarse/boundary candidate set.
    // The grid includes the immediate integer neighbours of mapped Bin/Tick
    // boundaries, so the coarse search does not rely on unimodality.
    for &amount in &grid {
        probe(amount, &mut state);
    }

    // Stage 2: multi-peak local Golden Section refinement. Collect every local
    // maximum bracket in the evaluated Stage-1 grid (highest-scoring first),
    // rather than assuming global unimodality and refining only one bracket.
    // Refinement on any bracket still stops immediately if the exact quote
    // traversal signature changes across a pool tick/bin boundary.
    if state.budget >= 2 && grid.len() >= 3 {
        let grid_scores: Vec<Option<(bool, i128, i128)>> = grid
            .iter()
            .map(|amount| {
                state
                    .memo
                    .get(amount)
                    .and_then(Option::as_ref)
                    .map(score_key)
            })
            .collect();
        let mut peak_indices: Vec<(usize, (bool, i128, i128))> = Vec::new();
        for idx in 0..grid.len() {
            let Some(center_score) = grid_scores[idx] else {
                continue;
            };
            let left_ok = idx == 0 || grid_scores[idx - 1].is_none_or(|left| center_score >= left);
            let right_ok = idx + 1 == grid.len()
                || grid_scores[idx + 1].is_none_or(|right| center_score >= right);
            if left_ok && right_ok {
                peak_indices.push((idx, center_score));
            }
        }
        // Always include the overall best grid index first even on a flat tie,
        // then refine secondary local maxima in descending score order.
        peak_indices.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        for (peak_index, _) in peak_indices {
            if state.budget < 2 {
                break;
            }
            let peak_amount = grid[peak_index];
            let (mut low, mut high) = if peak_index == 0 {
                (grid[0], grid[2])
            } else if peak_index + 1 == grid.len() {
                (grid[grid.len() - 3], grid[grid.len() - 1])
            } else {
                (grid[peak_index - 1], grid[peak_index + 1])
            };

            let base_signature = state
                .memo
                .get(&peak_amount)
                .and_then(Option::as_ref)
                .map(multi_hop_quote_segment_signature);
            let endpoint_signatures_match = base_signature.is_some_and(|signature| {
                [low, high].into_iter().all(|amount| {
                    state
                        .memo
                        .get(&amount)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature)
                })
            });

            if !endpoint_signatures_match {
                continue;
            }
            let (Some((mut x1, mut x2)), Some(signature)) =
                (golden_section_integer_points(low, high), base_signature)
            else {
                continue;
            };
            probe(x1, &mut state);
            probe(x2, &mut state);

            let mut samples_match = [x1, x2].into_iter().all(|amount| {
                state
                    .memo
                    .get(&amount)
                    .and_then(Option::as_ref)
                    .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature)
            });

            if !samples_match {
                continue;
            }
            let mut f1 = state.memo.get(&x1).and_then(Option::as_ref).map(score_key);
            let mut f2 = state.memo.get(&x2).and_then(Option::as_ref).map(score_key);

            // Spend the reserved refinement budget until the integer interval
            // is exhausted or a protocol segment transition invalidates the
            // current unimodal bracket.
            while state.budget > 0 && high.saturating_sub(low) > 3 {
                let (Some(left_score), Some(right_score)) = (f1, f2) else {
                    break;
                };

                if left_score < right_score {
                    let next_low = x1;
                    let next_x1 = x2;
                    let Some(next_x2) = golden_section_right_point(next_low, high) else {
                        break;
                    };
                    low = next_low;
                    x1 = next_x1;
                    f1 = f2;
                    x2 = next_x2;
                    probe(x2, &mut state);
                    samples_match = state
                        .memo
                        .get(&x2)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature);
                    if !samples_match {
                        break;
                    }
                    f2 = state.memo.get(&x2).and_then(Option::as_ref).map(score_key);
                } else {
                    let next_high = x2;
                    let next_x2 = x1;
                    let Some(next_x1) = golden_section_left_point(low, next_high) else {
                        break;
                    };
                    high = next_high;
                    x2 = next_x2;
                    f2 = f1;
                    x1 = next_x1;
                    probe(x1, &mut state);
                    samples_match = state
                        .memo
                        .get(&x1)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| multi_hop_quote_segment_signature(plan) == signature);
                    if !samples_match {
                        break;
                    }
                    f1 = state.memo.get(&x1).and_then(Option::as_ref).map(score_key);
                }
            }
        }
    }

    // Golden-section refinement can stop one raw unit beside the integer
    // maximum. Walk the immediate neighbors by full-cycle scored net so the
    // selected loan is the cycle peak, not the size with the largest first hop.
    while state.budget > 0 {
        let Some(current) = state.best_amount else {
            break;
        };
        let before = state.best_score;
        for candidate in [
            current.saturating_sub(1).max(bounds.min_loan_amount),
            current.saturating_add(1).min(bounds.max_loan_amount),
        ] {
            probe(candidate, &mut state);
        }
        if state.best_score == before {
            break;
        }
    }

    let chosen = match state.best_amount {
        Some(amount) => amount,
        None => {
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
            return Err(ArbError::Optimizer(format!(
                "no feasible multi-hop loan amount in [{}, {}]: evaluated {}, infeasible {}, impact_rejected {}, impact_unknown {}; first failure: {}; failure histogram: {}",
                bounds.min_loan_amount,
                bounds.max_loan_amount,
                state.evaluated,
                state.infeasible,
                state.price_impact_rejected,
                state.price_impact_unknown,
                first_failure,
                reason_summary
            )));
        }
    };
    let plan = evaluate_multi_hop_route_validated(route, flash_source, dex, view, chosen, costs)?;
    let (_, scored_net_profit) = score(&plan);
    if scored_net_profit > 0 {
        state.min_profitable_input =
            Some(state.min_profitable_input.map_or(chosen, |m| m.min(chosen)));
        state.max_profitable_input =
            Some(state.max_profitable_input.map_or(chosen, |m| m.max(chosen)));
    }

    Ok(MultiHopSizingReport {
        plan,
        min_profitable_input: state.min_profitable_input,
        max_profitable_input: state.max_profitable_input,
        best_net_after_fees: scored_net_profit,
        max_safe_input: state.max_safe_input.max(chosen),
        evaluated: state.evaluated,
        infeasible: state.infeasible,
        price_impact_rejected: state.price_impact_rejected,
        price_impact_unknown: state.price_impact_unknown,
        analytical_seed,
        continuous_model_maximum_proven: analytical_proven,
        evaluation_budget: budget_total,
        evaluation_budget_exhausted: state.budget == 0,
        boundaries_complete,
        analytical_curve_segments: 0,
        selection_reason: "bounded_search",
    })
}
