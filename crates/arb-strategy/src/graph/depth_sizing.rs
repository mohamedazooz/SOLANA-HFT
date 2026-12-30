use super::discovery::{bellman_best_cycle, BellmanSearchOptions};
use super::topology::{MultiHopArbPlan, PoolEdge, RouteGraph};
use crate::{
    derive_leg_direction,
    optimizer::{generate_candidates, SizingBounds},
    require_same_mint_identity,
    segments::{interval_interior_samples, INTERVAL_SAMPLES_PER_INTERVAL, MAX_INTERVAL_SAMPLES},
    ExternalCosts,
};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{
    AnalyticCurveProfile, AnalyticCurveSegment, DexAdapter, FlashLoanSource,
};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

#[derive(Debug, Default)]
pub(super) struct DepthCandidateCollection {
    /// One independent group per directed edge reached from the loan mint.
    /// Grouping prevents DLMM's many bins from starving boundaries from other pools.
    pub(super) groups: Vec<Vec<u64>>,
    pub(super) boundaries_seen: usize,
    pub(super) boundaries_sampled: usize,
    pub(super) boundaries_mapped: usize,
    pub(super) mapping_rejections: usize,
    pub(super) path_states_visited: usize,
    pub(super) truncated: bool,
}

pub(super) fn sample_evenly(values: &[u64], max_items: usize) -> Vec<u64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() <= max_items {
        return sorted;
    }
    if max_items == 0 {
        return Vec::new();
    }
    if max_items == 1 {
        return vec![sorted[sorted.len() / 2]];
    }
    (0..max_items)
        .map(|index| {
            let source = index * (sorted.len() - 1) / (max_items - 1);
            sorted[source]
        })
        .collect()
}

/// Exact output of a fixed prefix of a route for an initial loan amount.
/// The cache is per prefix and snapshot, so multiple downstream bin/tick/range
/// thresholds reuse the same intermediate exact quotes.
pub(super) fn cached_prefix_output(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    prefix: &[PoolEdge],
    amount_in: u64,
    cache: &mut HashMap<u64, Option<u64>>,
) -> Option<u64> {
    if let Some(cached) = cache.get(&amount_in) {
        return *cached;
    }

    let mut amount = amount_in;
    let mut current_mint = loan_mint;
    let mut previous_pool = None;
    for edge in prefix {
        if edge.input_mint != current_mint {
            cache.insert(amount_in, None);
            return None;
        }
        let direction = match derive_leg_direction(
            dex,
            &edge.pool,
            view,
            &current_mint,
            Some(&edge.output_mint),
        ) {
            Ok(direction) if direction.swap_for_y == edge.swap_for_y => direction,
            _ => {
                cache.insert(amount_in, None);
                return None;
            }
        };
        if let Some(previous) = previous_pool {
            if require_same_mint_identity(dex, view, &current_mint, &previous, &edge.pool).is_err()
            {
                cache.insert(amount_in, None);
                return None;
            }
        }
        let quote = match dex.quote_exact_in(&edge.pool, view, amount, direction.swap_for_y) {
            Ok(quote)
                if quote
                    .validate_exact_in(
                        amount,
                        &direction.input_mint,
                        &direction.output_mint,
                        direction.swap_for_y,
                    )
                    .is_ok() =>
            {
                quote
            }
            _ => {
                cache.insert(amount_in, None);
                return None;
            }
        };
        amount = quote.amount_out;
        current_mint = edge.output_mint;
        previous_pool = Some(edge.pool);
    }
    cache.insert(amount_in, Some(amount));
    Some(amount)
}

fn checked_ceil_div(numerator: u128, denominator: u128) -> Option<u128> {
    if denominator == 0 {
        return None;
    }
    let quotient = numerator / denominator;
    if numerator.is_multiple_of(denominator) {
        Some(quotient)
    } else {
        quotient.checked_add(1)
    }
}

fn analytic_segment_output_delta(
    segment: &AnalyticCurveSegment,
    input_delta: u128,
) -> Option<u128> {
    if input_delta > segment.input_capacity
        || segment.marginal_rate_num == 0
        || segment.marginal_rate_den == 0
    {
        return None;
    }
    let rate_input = input_delta.checked_mul(segment.marginal_rate_num)?;
    if segment.virtual_input_reserve_num == 0 {
        return Some(rate_input / segment.marginal_rate_den);
    }
    let reserve_delta = input_delta.checked_mul(segment.virtual_input_reserve_den)?;
    let reserve = segment
        .virtual_input_reserve_num
        .checked_add(reserve_delta)?;
    let numerator = rate_input.checked_mul(segment.virtual_input_reserve_num)?;
    let denominator = segment.marginal_rate_den.checked_mul(reserve)?;
    Some(numerator / denominator)
}

fn analytic_segment_input_delta(
    segment: &AnalyticCurveSegment,
    output_delta: u128,
) -> Option<u128> {
    if output_delta == 0 {
        return Some(0);
    }
    if segment.marginal_rate_num == 0 || segment.marginal_rate_den == 0 {
        return None;
    }
    if segment.virtual_input_reserve_num == 0 {
        return checked_ceil_div(
            output_delta.checked_mul(segment.marginal_rate_den)?,
            segment.marginal_rate_num,
        );
    }
    if segment.virtual_input_reserve_den == 0 {
        return None;
    }
    let numerator = output_delta
        .checked_mul(segment.marginal_rate_den)?
        .checked_mul(segment.virtual_input_reserve_num)?;
    let gross_rate = segment
        .marginal_rate_num
        .checked_mul(segment.virtual_input_reserve_num)?;
    let output_reserve = output_delta
        .checked_mul(segment.virtual_input_reserve_den)?
        .checked_mul(segment.marginal_rate_den)?;
    let denominator = gross_rate.checked_sub(output_reserve)?;
    checked_ceil_div(numerator, denominator)
}

/// Invert exact piecewise curve segments into candidate input amounts. Every
/// candidate is still checked with the adapter's exact quote before it can be
/// used by the optimizer. No global monotonic-feasibility assumption is made.
fn analytic_inverse_candidates(
    profile: &AnalyticCurveProfile,
    target_output: u128,
    bounds: SizingBounds,
) -> Vec<u64> {
    let mut candidates = Vec::new();
    for segment in &profile.segments {
        if segment.input_capacity == 0 {
            continue;
        }
        let Some(output_capacity) = analytic_segment_output_delta(segment, segment.input_capacity)
        else {
            continue;
        };
        let Some(segment_output_end) = segment.output_start.checked_add(output_capacity) else {
            continue;
        };
        if target_output < segment.output_start || target_output > segment_output_end {
            continue;
        }
        let output_delta = target_output - segment.output_start;
        let Some(input_delta) = analytic_segment_input_delta(segment, output_delta) else {
            continue;
        };
        if input_delta > segment.input_capacity {
            continue;
        }
        let Some(input_raw) = segment.input_start.checked_add(input_delta) else {
            continue;
        };
        let Ok(input) = u64::try_from(input_raw) else {
            continue;
        };
        for candidate in [input.saturating_sub(1), input, input.saturating_add(1)] {
            if candidate >= bounds.min_loan_amount && candidate <= bounds.max_loan_amount {
                candidates.push(candidate);
            }
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

/// Map a downstream depth boundary to a bounded loan-size candidate.
///
/// Exact analytical segment inversion is the fast path for one-edge prefixes.
/// Its candidate is checked against exact prefix quotes. When the adapter
/// cannot represent the curve faithfully, the bounded non-monotone sampling
/// fallback remains in place. Feasibility and profitability are always
/// re-evaluated by the complete-route optimizer.
pub(super) fn map_depth_boundary_to_loan(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    prefix: &[PoolEdge],
    target_input: u128,
    bounds: SizingBounds,
    cache: &mut HashMap<u64, Option<u64>>,
) -> Option<u64> {
    let analytic_profile = if prefix.len() == 1 {
        let edge = &prefix[0];
        dex.analytic_curve_profile(&edge.pool, view, edge.swap_for_y)
    } else {
        None
    };
    map_depth_boundary_to_loan_with_profile(
        dex,
        view,
        loan_mint,
        prefix,
        target_input,
        bounds,
        analytic_profile.as_ref(),
        cache,
    )
}

#[allow(clippy::too_many_arguments)]
fn map_depth_boundary_to_loan_with_profile(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    prefix: &[PoolEdge],
    target_input: u128,
    bounds: SizingBounds,
    analytic_profile: Option<&AnalyticCurveProfile>,
    cache: &mut HashMap<u64, Option<u64>>,
) -> Option<u64> {
    const SCAN_POINTS: u128 = 33;
    const SCAN_RADIUS_BPS: u128 = 100;

    let target = u64::try_from(target_input).ok()?;
    if bounds.min_loan_amount > bounds.max_loan_amount {
        return None;
    }
    if prefix.is_empty() {
        return (target >= bounds.min_loan_amount && target <= bounds.max_loan_amount)
            .then_some(target);
    }

    if let Some(profile) = analytic_profile {
        let mut best: Option<(u64, u64)> = None;
        for amount in analytic_inverse_candidates(profile, target_input, bounds) {
            let Some(output) = cached_prefix_output(dex, view, loan_mint, prefix, amount, cache)
            else {
                continue;
            };
            let candidate = (output.abs_diff(target), amount);
            if best.is_none_or(|current| candidate < current) {
                best = Some(candidate);
            }
        }
        if let Some((_, amount)) = best {
            return Some(amount);
        }
    }

    // Find a coarse exact-quote seed across the bounded loan domain. This
    // deliberately samples feasibility instead of binary-searching it.
    let mut coarse = generate_candidates(bounds.min_loan_amount, bounds.max_loan_amount, 24);
    let mut estimate = u128::from(target);
    let mut valid_rate = true;
    for edge in prefix.iter().rev() {
        match edge.marginal_rate {
            Some((rate_num, rate_den)) if rate_num > 0 && rate_den > 0 => {
                let Some(next) = estimate
                    .checked_mul(rate_den)
                    .and_then(|value| value.checked_add(rate_num - 1))
                else {
                    valid_rate = false;
                    break;
                };
                estimate = next / rate_num;
            }
            _ => {
                valid_rate = false;
                break;
            }
        }
    }
    if valid_rate {
        if let Ok(amount) = u64::try_from(estimate) {
            coarse.push(amount.clamp(bounds.min_loan_amount, bounds.max_loan_amount));
        }
    }
    coarse.sort_unstable();
    coarse.dedup();

    let seed = coarse
        .into_iter()
        .filter_map(|amount| {
            cached_prefix_output(dex, view, loan_mint, prefix, amount, cache)
                .map(|output| (output.abs_diff(target), amount))
        })
        .min()
        .map(|(_, amount)| amount)?;

    // Refine locally with exact quotes. The closest quote is a candidate hint,
    // not a hard feasibility boundary; the optimizer re-quotes every selected
    // amount through the complete route.
    let radius = u64::try_from((u128::from(seed) * SCAN_RADIUS_BPS / 10_000).max(32)).ok()?;
    let low = seed.saturating_sub(radius).max(bounds.min_loan_amount);
    let high = seed.saturating_add(radius).min(bounds.max_loan_amount);
    let span = u128::from(high - low);

    let mut best: Option<(u64, u64)> = None;
    for index in 0..SCAN_POINTS {
        let offset = span.checked_mul(index)? / (SCAN_POINTS - 1);
        let amount = low.checked_add(u64::try_from(offset).ok()?)?;
        let Some(output) = cached_prefix_output(dex, view, loan_mint, prefix, amount, cache) else {
            continue;
        };
        let distance = output.abs_diff(target);
        if best.is_none_or(|(best_distance, best_amount)| {
            (distance, amount) < (best_distance, best_amount)
        }) {
            best = Some((distance, amount));
        }
    }

    best.map(|(_, amount)| amount)
}

#[allow(clippy::too_many_arguments)]
fn collect_depth_candidates_recursive(
    graph: &RouteGraph,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    current_mint: Pubkey,
    bounds: SizingBounds,
    max_hops: usize,
    max_path_states: usize,
    prefix: &mut Vec<PoolEdge>,
    visited_pools: &mut HashSet<Pubkey>,
    visited_mints: &mut HashSet<Pubkey>,
    collection: &mut DepthCandidateCollection,
) {
    let mut prefix_cache = HashMap::new();
    let prefix_analytic_profile = if prefix.len() == 1 {
        let prefix_edge = &prefix[0];
        dex.analytic_curve_profile(&prefix_edge.pool, view, prefix_edge.swap_for_y)
    } else {
        None
    };
    for edge in graph.edges_from(&current_mint) {
        if collection.path_states_visited >= max_path_states {
            collection.truncated = true;
            return;
        }
        if prefix.len() >= max_hops
            || visited_pools.contains(&edge.pool)
            || (edge.output_mint != loan_mint && visited_mints.contains(&edge.output_mint))
            || edge.input_mint != current_mint
        {
            continue;
        }
        collection.path_states_visited += 1;

        let mut targets = Vec::new();
        if let Some(depth) = dex.depth_profile(&edge.pool, view, edge.swap_for_y) {
            if depth.first_step_depth > 0 {
                targets.push(u128::from(depth.first_step_depth));
            }
            // For CPMM this is a reserve-scale hint, not a hard cap. It is
            // sampled as a candidate only; Bellman enforces caps by mechanism.
            if depth.absorbable_input > 0 {
                targets.push(depth.absorbable_input);
            }
        }
        if let Some(boundaries) = dex.depth_boundaries(&edge.pool, view, edge.swap_for_y) {
            targets.extend(
                boundaries
                    .into_iter()
                    .map(|boundary| boundary.cumulative_input),
            );
        }
        let mut capacities = [0u128; 64];
        let fill =
            dex.swap_boundary_capacities_into(&edge.pool, view, edge.swap_for_y, &mut capacities);
        targets.extend(capacities.into_iter().take(fill.written.min(64)));
        targets.sort_unstable();
        targets.dedup();
        collection.boundaries_seen += targets.len();
        let convertible_targets = targets
            .into_iter()
            .filter_map(|target| u64::try_from(target).ok())
            .collect::<Vec<_>>();
        let sampled_targets = sample_evenly(&convertible_targets, 16);
        collection.boundaries_sampled += sampled_targets.len();
        collection.mapping_rejections += convertible_targets
            .len()
            .saturating_sub(sampled_targets.len());

        let mut mapped = Vec::with_capacity(sampled_targets.len());
        for target in sampled_targets {
            match map_depth_boundary_to_loan_with_profile(
                dex,
                view,
                loan_mint,
                prefix,
                u128::from(target),
                bounds,
                prefix_analytic_profile.as_ref(),
                &mut prefix_cache,
            ) {
                Some(amount) => mapped.push(amount),
                None => collection.mapping_rejections += 1,
            }
        }
        mapped.sort_unstable();
        mapped.dedup();
        collection.boundaries_mapped += mapped.len();
        if !mapped.is_empty() {
            // Keep every directed edge represented before the outer amount
            // budget is applied; threshold inversion is capped per edge above.
            collection.groups.push(mapped);
        }

        if prefix.len() + 1 < max_hops && edge.output_mint != loan_mint {
            prefix.push(edge.clone());
            visited_pools.insert(edge.pool);
            visited_mints.insert(edge.output_mint);
            collect_depth_candidates_recursive(
                graph,
                dex,
                view,
                loan_mint,
                edge.output_mint,
                bounds,
                max_hops,
                max_path_states,
                prefix,
                visited_pools,
                visited_mints,
                collection,
            );
            visited_mints.remove(&edge.output_mint);
            visited_pools.remove(&edge.pool);
            prefix.pop();
        }
    }
}

pub(super) fn collect_depth_candidates(
    graph: &RouteGraph,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
    bounds: SizingBounds,
    max_hops: usize,
    max_path_states: usize,
) -> DepthCandidateCollection {
    let mut collection = DepthCandidateCollection::default();
    let mut prefix = Vec::with_capacity(max_hops);
    let mut visited_pools = HashSet::with_capacity(max_hops);
    let mut visited_mints = HashSet::with_capacity(max_hops);
    visited_mints.insert(loan_mint);
    collect_depth_candidates_recursive(
        graph,
        dex,
        view,
        loan_mint,
        loan_mint,
        bounds,
        max_hops,
        max_path_states.max(1),
        &mut prefix,
        &mut visited_pools,
        &mut visited_mints,
        &mut collection,
    );
    collection
}

pub(super) fn select_stratified_boundary_centers(
    groups: &[Vec<u64>],
    max_centers: usize,
) -> Vec<u64> {
    if groups.is_empty() || max_centers == 0 {
        return Vec::new();
    }

    // Round-robin across path/edge groups so a dense DLMM boundary set cannot
    // consume every slot before a smaller CLMM tick or DAMM range group appears.
    let mut cursors = vec![0usize; groups.len()];
    let mut selected = Vec::with_capacity(max_centers);
    let mut selected_set = HashSet::with_capacity(max_centers);
    loop {
        let mut progressed = false;
        for (group_index, group) in groups.iter().enumerate() {
            while cursors[group_index] < group.len() {
                let candidate = group[cursors[group_index]];
                cursors[group_index] += 1;
                progressed = true;
                if selected_set.insert(candidate) {
                    selected.push(candidate);
                    break;
                }
            }
            if selected.len() >= max_centers {
                break;
            }
        }
        if selected.len() >= max_centers || !progressed {
            break;
        }
    }
    selected.sort_unstable();
    selected
}

/// Depth-aware Bellman sizing result over the generated exact-quote candidate set.
/// It is not a global integer optimum unless every candidate and graph state complete.
#[derive(Debug, Clone)]
pub struct BellmanSizingReport {
    /// Best exact-quoted plan found across the evaluated candidate inputs.
    pub plan: MultiHopArbPlan,
    /// Smallest evaluated input whose exact plan had positive net profit, if any.
    pub min_profitable_input: Option<u64>,
    /// Largest evaluated input that produced a feasible plan (`0` when none did).
    pub max_safe_input: u64,
    /// Candidate inputs actually evaluated, including infeasible and errored ones.
    pub candidates_evaluated: usize,
    /// All candidate inputs generated before evaluation-budget selection.
    pub total_candidate_inputs: usize,
    /// Generated candidates dropped to fit the evaluation budget (`total_candidate_inputs` minus the budgeted set).
    pub skipped_by_budget: usize,
    /// Sum of Bellman states visited across all candidate searches.
    pub states_visited: usize,
    /// Sum of exact-in quotes attempted across all candidate searches.
    pub quotes_attempted: usize,
    /// Sum of quotes rejected by adapters during the searches.
    pub quote_rejections: usize,
    /// Sum of transitions rejected by depth/liquidity limits during the searches.
    pub depth_rejections: usize,
    /// Sum of memoized state-reuse hits across the searches.
    pub memoized_hits: usize,
    /// Candidate searches that hit a hops/states/accounts bound and are therefore incomplete.
    pub truncated_searches: usize,
    /// Depth boundaries successfully mapped to loan inputs (same count as `depth_boundaries_mapped`).
    pub depth_boundary_candidates: usize,
    /// Depth boundaries encountered while collecting per-edge depth profiles.
    pub depth_boundaries_seen: usize,
    /// Boundaries retained after per-group stratification caps during collection.
    pub depth_boundaries_sampled: usize,
    /// Boundaries successfully mapped to loan-input amounts via exact prefix quotes.
    pub depth_boundaries_mapped: usize,
    /// Boundaries that could not be mapped to a loan input (unquotable prefix or out of bounds).
    pub depth_boundary_mapping_rejections: usize,
    /// Prefix-path states visited while mapping depth boundaries to loan inputs.
    pub depth_path_states_visited: usize,
    /// Whether depth-boundary collection itself was truncated by its search bounds.
    pub depth_search_truncated: bool,
    /// Stratified depth-boundary loan inputs actually included in the candidate set.
    pub depth_boundary_inputs: Vec<u64>,
    /// Evaluated inputs with no feasible cycle (empty search plan or search error).
    pub infeasible_inputs: usize,
    /// Wall-clock duration of the whole sizing pass in nanoseconds (saturates to `u64::MAX`).
    pub elapsed_ns: u64,
}

impl BellmanSizingReport {
    /// True only when nothing was skipped by budget and no search (outer or depth) was truncated.
    pub fn candidate_set_fully_evaluated(&self) -> bool {
        self.skipped_by_budget == 0 && self.truncated_searches == 0 && !self.depth_search_truncated
    }

    /// `Some(plan.loan_amount)` only when the best plan's net profit is positive.
    pub fn profitable_loan_amount(&self) -> Option<u64> {
        (self.plan.net_profit_raw > 0).then_some(self.plan.loan_amount)
    }
}

/// Outer Bellman sizing loop:
/// A* = argmax_A V_0(loan_mint, A, empty_path).
/// Amount candidates combine a bounded grid with per-pool first-step depth and
/// protocol-exposed bin/tick/range boundaries.
#[allow(clippy::too_many_arguments)]
pub(super) fn select_budgeted_candidate_inputs(
    all_candidates: &[u64],
    boundary_centers: &[u64],
    interval_samples: &[u64],
    budget: usize,
) -> Vec<u64> {
    if all_candidates.len() <= budget {
        return all_candidates.to_vec();
    }
    let mut selected = HashSet::new();
    if let Some(&lo) = all_candidates.first() {
        selected.insert(lo);
    }
    if let Some(&hi) = all_candidates.last() {
        selected.insert(hi);
    }

    // Interval interiors keep a reserved share so a dense breakpoint ladder
    // cannot starve segment interiors, matching the two-pool optimizer.
    let interval_budget = if interval_samples.is_empty() {
        0
    } else {
        interval_samples
            .len()
            .min(MAX_INTERVAL_SAMPLES)
            .min((budget / 2).max(1))
            .min(budget.saturating_sub(selected.len()))
    };
    let mut intervals = interval_samples
        .iter()
        .copied()
        .filter(|amount| all_candidates.binary_search(amount).is_ok())
        .collect::<Vec<_>>();
    intervals.sort_unstable();
    intervals.dedup();
    for amount in sample_evenly(&intervals, interval_budget) {
        selected.insert(amount);
    }

    let mut boundary = HashSet::new();
    for center in boundary_centers {
        for amount in [center.saturating_sub(1), *center, center.saturating_add(1)] {
            if all_candidates.binary_search(&amount).is_ok() {
                boundary.insert(amount);
            }
        }
    }
    let mut boundary = boundary.into_iter().collect::<Vec<_>>();
    boundary.sort_unstable();
    let remaining_budget = budget.saturating_sub(selected.len());
    if remaining_budget == 0 {
        let mut selected = selected.into_iter().collect::<Vec<_>>();
        selected.sort_unstable();
        selected.truncate(budget);
        return selected;
    }
    let unused_boundaries = boundary
        .iter()
        .copied()
        .filter(|amount| !selected.contains(amount))
        .collect::<Vec<_>>();
    if unused_boundaries.len() >= remaining_budget {
        for amount in sample_evenly(&unused_boundaries, remaining_budget) {
            selected.insert(amount);
        }
    } else {
        for amount in unused_boundaries {
            selected.insert(amount);
        }
        let fill_budget = budget.saturating_sub(selected.len());
        let remaining = all_candidates
            .iter()
            .copied()
            .filter(|amount| !selected.contains(amount))
            .collect::<Vec<_>>();
        for amount in sample_evenly(&remaining, fill_budget) {
            selected.insert(amount);
        }
    }
    let mut selected = selected.into_iter().collect::<Vec<_>>();
    selected.sort_unstable();
    selected.dedup();
    selected.truncate(budget);
    selected
}

pub(super) fn build_depth_aware_candidate_inputs(
    min_loan_amount: u64,
    max_loan_amount: u64,
    boundary_centers: &[u64],
    budget: usize,
) -> Vec<u64> {
    let mut boundary_neighborhood = HashSet::new();
    for center in boundary_centers {
        for amount in [center.saturating_sub(1), *center, center.saturating_add(1)] {
            if amount >= min_loan_amount && amount <= max_loan_amount {
                boundary_neighborhood.insert(amount);
            }
        }
    }

    let mut boundary_neighborhood = boundary_neighborhood.into_iter().collect::<Vec<_>>();
    boundary_neighborhood.sort_unstable();

    // Reserve budget for exact depth transitions before generating the coarse
    // grid. Otherwise the full grid consumes the budget and boundary inputs
    // are added only to be discarded by the outer selector.
    let grid_budget = budget.saturating_sub(boundary_neighborhood.len()).max(2);
    let mut candidates = generate_candidates(min_loan_amount, max_loan_amount, grid_budget);
    candidates.extend(boundary_neighborhood);
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

// This public orchestration boundary intentionally keeps execution context,
// sizing bounds, and bounded-search policy explicit for callers.
#[allow(clippy::too_many_arguments)]
/// Depth-aware Bellman loan sizing: exact-quote a budgeted candidate set (grid plus interval samples plus depth-boundary inputs) and return the best-net feasible plan with full search accounting; errors when no candidate yields a feasible cycle.
pub fn optimize_bellman_loan_amount(
    graph: &RouteGraph,
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_hops: usize,
    max_candidates: usize,
    max_states_per_candidate: usize,
    max_accounts: usize,
    costs: &ExternalCosts,
) -> ArbResult<BellmanSizingReport> {
    if bounds.min_loan_amount == 0 || bounds.min_loan_amount > bounds.max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "invalid Bellman sizing bounds [{}, {}]",
            bounds.min_loan_amount, bounds.max_loan_amount
        )));
    }
    let started = Instant::now();
    let budget = if max_candidates == 0 {
        128
    } else {
        max_candidates.clamp(2, 512)
    };
    let depth_candidates = collect_depth_candidates(
        graph,
        dex,
        view,
        loan_mint,
        bounds,
        max_hops,
        max_states_per_candidate,
    );

    // Reserve a fixed portion of the evaluation budget for depth boundaries,
    // selected round-robin by directed edge/path. Their immediate integer
    // neighbours are retained to preserve rounding transitions; the coarse
    // grid uses only the remaining budget.
    let boundary_center_budget = if budget >= 6 { budget / 4 } else { 0 };
    let depth_boundary_inputs =
        select_stratified_boundary_centers(&depth_candidates.groups, boundary_center_budget);
    let interval_samples = interval_interior_samples(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &depth_boundary_inputs,
        INTERVAL_SAMPLES_PER_INTERVAL,
        MAX_INTERVAL_SAMPLES,
    );
    // Interval-interior probes are part of the same exact-quote budget as
    // the global grid and boundary neighborhoods. Reserve their capacity
    // before building the coarse grid so a lower-overlap multiplicative grid
    // cannot silently create an over-budget proposal set.
    let grid_budget = budget.saturating_sub(interval_samples.len()).max(2);
    let mut all_candidates = build_depth_aware_candidate_inputs(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        &depth_boundary_inputs,
        grid_budget,
    );
    all_candidates.extend(interval_samples.iter().copied());
    all_candidates.sort_unstable();
    all_candidates.dedup();
    let total_candidate_inputs = all_candidates.len();
    let candidates = select_budgeted_candidate_inputs(
        &all_candidates,
        &depth_boundary_inputs,
        &interval_samples,
        budget,
    );
    let skipped_by_budget = total_candidate_inputs.saturating_sub(candidates.len());
    let mut best: Option<MultiHopArbPlan> = None;
    let mut min_profitable_input: Option<u64> = None;
    let mut max_safe_input = 0u64;
    let mut candidates_evaluated = 0usize;
    let mut states_visited = 0usize;
    let mut quotes_attempted = 0usize;
    let mut quote_rejections = 0usize;
    let mut depth_rejections = 0usize;
    let mut memoized_hits = 0usize;
    let mut truncated_searches = 0usize;
    let mut infeasible_inputs = 0usize;
    let mut first_error: Option<(u64, String)> = None;
    let mut error_counts: HashMap<String, usize> = HashMap::new();

    for amount in candidates {
        match bellman_best_cycle(
            graph,
            flash_reserve,
            loan_mint,
            flash_source,
            dex,
            view,
            amount,
            costs,
            BellmanSearchOptions {
                max_hops,
                max_states: max_states_per_candidate,
                max_accounts,
            },
        ) {
            Ok(report) => {
                candidates_evaluated += 1;
                states_visited += report.states_visited;
                quotes_attempted += report.quotes_attempted;
                quote_rejections += report.quote_rejections;
                depth_rejections += report.depth_rejections;
                memoized_hits += report.memoized_hits;
                truncated_searches += usize::from(report.truncated);

                if let Some(plan) = report.plan {
                    max_safe_input = max_safe_input.max(amount);
                    if plan.net_profit_raw > 0 {
                        min_profitable_input = Some(
                            min_profitable_input.map_or(amount, |current| current.min(amount)),
                        );
                    }
                    let is_better = best.as_ref().is_none_or(|current| {
                        plan.net_profit_raw > current.net_profit_raw
                            || (plan.net_profit_raw == current.net_profit_raw
                                && plan.ranking_score().hop_count
                                    < current.ranking_score().hop_count)
                    });
                    if is_better {
                        best = Some(plan);
                    }
                } else {
                    infeasible_inputs += 1;
                }
            }
            Err(error) => {
                candidates_evaluated += 1;
                infeasible_inputs += 1;
                let bounded = error.to_string().chars().take(512).collect::<String>();
                if first_error.is_none() {
                    first_error = Some((amount, bounded.clone()));
                }
                *error_counts.entry(bounded).or_default() += 1;
            }
        }
    }

    let plan = best.ok_or_else(|| {
        let first_detail = first_error
            .as_ref()
            .map(|(amount, reason)| format!("amount {amount}: {reason}"))
            .unwrap_or_else(|| "no quote error captured".into());
        let mut sorted = error_counts.into_iter().collect::<Vec<_>>();
        sorted.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let summary = sorted
            .into_iter()
            .take(5)
            .map(|(reason, count)| format!("{count}x {reason}"))
            .collect::<Vec<_>>()
            .join(" | ");
        ArbError::Optimizer(format!(
            "Bellman sizing found no feasible cycle across {candidates_evaluated} evaluated inputs (infeasible={infeasible_inputs}); first failure: {first_detail}; failure histogram: {summary}"
        ))
    })?;

    Ok(BellmanSizingReport {
        plan,
        min_profitable_input,
        max_safe_input,
        candidates_evaluated,
        total_candidate_inputs,
        skipped_by_budget,
        states_visited,
        quotes_attempted,
        quote_rejections,
        depth_rejections,
        memoized_hits,
        truncated_searches,
        depth_boundary_candidates: depth_candidates.boundaries_mapped,
        depth_boundaries_seen: depth_candidates.boundaries_seen,
        depth_boundaries_sampled: depth_candidates.boundaries_sampled,
        depth_boundaries_mapped: depth_candidates.boundaries_mapped,
        depth_boundary_mapping_rejections: depth_candidates.mapping_rejections,
        depth_path_states_visited: depth_candidates.path_states_visited,
        depth_search_truncated: depth_candidates.truncated,
        depth_boundary_inputs,
        infeasible_inputs,
        elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
    })
}

#[cfg(test)]
mod analytic_inverse_tests {
    use super::*;

    fn segment(
        input_start: u128,
        output_start: u128,
        input_capacity: u128,
        marginal_rate_num: u128,
        marginal_rate_den: u128,
        virtual_input_reserve_num: u128,
        virtual_input_reserve_den: u128,
    ) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            input_start,
            output_start,
            input_capacity,
            marginal_rate_num,
            marginal_rate_den,
            virtual_input_reserve_num,
            virtual_input_reserve_den,
            fee_rate: None,
            volatility_fee_state: None,
        }
    }

    fn bounds() -> SizingBounds {
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: 1_000,
        }
    }

    #[test]
    fn analytic_inverse_maps_linear_segment_and_exact_neighbors() {
        let profile = AnalyticCurveProfile {
            segments: vec![segment(0, 0, 100, 2, 1, 0, 1)],
            monotone_concave: true,
            complete: true,
        };

        let candidates = analytic_inverse_candidates(&profile, 50, bounds());
        assert_eq!(candidates, vec![24, 25, 26]);
    }

    #[test]
    fn analytic_inverse_maps_constant_product_segment() {
        // y = 2*x / (1 + x/100); x=25 produces y=40.
        let profile = AnalyticCurveProfile {
            segments: vec![segment(0, 0, 100, 2, 1, 100, 1)],
            monotone_concave: true,
            complete: true,
        };

        let candidates = analytic_inverse_candidates(&profile, 40, bounds());
        assert_eq!(candidates, vec![24, 25, 26]);
    }

    #[test]
    fn analytic_inverse_checks_each_segment_without_global_monotonicity() {
        let profile = AnalyticCurveProfile {
            segments: vec![
                segment(0, 0, 10, 1, 1, 0, 1),
                // A later feasible segment whose output range overlaps the first.
                segment(20, 5, 10, 1, 1, 0, 1),
            ],
            monotone_concave: false,
            complete: false,
        };

        let candidates = analytic_inverse_candidates(&profile, 7, bounds());
        assert_eq!(candidates, vec![6, 7, 8, 21, 22, 23]);
    }

    #[test]
    fn analytic_inverse_returns_no_candidate_outside_profile_coverage() {
        let profile = AnalyticCurveProfile {
            segments: vec![segment(0, 0, 10, 1, 1, 0, 1)],
            monotone_concave: true,
            complete: false,
        };

        assert!(analytic_inverse_candidates(&profile, 50, bounds()).is_empty());
    }
}
