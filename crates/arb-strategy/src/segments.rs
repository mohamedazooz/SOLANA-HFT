//! Unified liquidity-segment sizing.
//!
//! Breakpoints are cumulative inputs reported by `DexAdapter::swap_boundary_capacities`.
//! A boundary on hop `i > 0` is inverted by binary search over `quote_exact_in`
//! on hops `0..i`. Profit is the existing exact-quote evaluator. Production
//! sizing inserts those inverted breakpoints, both integer neighbors, and a
//! bounded set of interior interval samples, then ranks exact quotes by net
//! profit. Refinement is an integer golden-section search of at most twelve
//! exact-quote probes inside the open interval
//! between the best point's evaluated neighbors. A missing
//! or incomplete analytical curve does not block that bracket. The winning
//! amount is quoted again before admission.

use crate::evaluation::SpreadVerdict;
use crate::graph::MAX_ROUTE_HOPS;
use arb_errors::{ArbError, ArbResult};
use arb_math::{isqrt_u128, mul_u256, u256_mul_u128};
use arb_protocol_interface::{DexAdapter, PoolMechanism};
use arb_types::{SnapshotView, SwapForY};
use solana_pubkey::Pubkey;

/// Stack cap for inverted route breakpoints.
const STACK_CAP: usize = 16;
/// Stack buffer per hop when querying `DexAdapter::swap_boundary_capacities_into`.
const LOCAL_BUF: usize = 64;
/// Bounded capacity for reusable-buffer route breakpoint collection.
pub const MAX_ROUTE_BREAKPOINTS: usize = 128;
/// Exact-quote budget of one ternary refinement: six iterations, two probes
/// each. The interval shrinks by a factor 2/3 per iteration, i.e. to
/// `(2/3)^6 ~= 8.8%` of its original width.
const MAX_TERNARY_STEPS: usize = 12;
/// Ternary split points are at 1/3 and 2/3 of the integer width, computed
/// with integer `mul_div_floor` (no floating point).
const TERNARY_DEN: u128 = 3;
/// Interior probes per open interval: 1/4, 1/2, and 3/4 of the integer width.
pub const INTERVAL_SAMPLES_PER_INTERVAL: usize = 3;
/// Hard cap so a dense breakpoint ladder cannot explode the quote budget.
pub const MAX_INTERVAL_SAMPLES: usize = 48;

/// One hop in loan-flow order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentHop {
    /// Pool of this hop.
    pub pool: Pubkey,
    /// Direction swapped on `pool`.
    pub swap_for_y: SwapForY,
}

/// Inverted loan-input breakpoints. The array is the whole set; there is no heap
/// buffer for the candidate list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackBreakpoints {
    /// Fixed-capacity stack array of inverted breakpoints; only the first `len` entries are valid.
    pub points: [u64; STACK_CAP],
    /// Number of valid entries in `points`.
    pub len: usize,
    /// Hop boundaries that could not be inverted into loan-input amounts.
    pub inverse_rejections: usize,
    /// True when either an adapter or the fixed stack cap truncated boundaries.
    pub truncated: bool,
    /// True when at least one hop did not support boundary enumeration.
    pub unsupported: bool,
    /// Number of valid unique breakpoints dropped due to `STACK_CAP`.
    pub dropped_count: usize,
}

impl StackBreakpoints {
    fn empty() -> Self {
        Self {
            points: [0; STACK_CAP],
            len: 0,
            inverse_rejections: 0,
            truncated: false,
            unsupported: false,
            dropped_count: 0,
        }
    }

    /// Valid breakpoints as a slice (`points[..len]`), in stored order.
    pub fn as_slice(&self) -> &[u64] {
        &self.points[..self.len]
    }
}

/// Integer sides of a breakpoint that still sit inside `[lo, hi]`.
pub fn breakpoint_neighbor_amounts(boundary: u64, lo: u64, hi: u64) -> [Option<u64>; 2] {
    let left = boundary
        .checked_sub(1)
        .filter(|amount| *amount >= lo && *amount <= hi);
    let right = boundary
        .checked_add(1)
        .filter(|amount| *amount >= lo && *amount <= hi);
    [left, right]
}

/// Interior integer samples at 1/2, 1/4, and 3/4 of each interval between
/// consecutive sorted points. `points` need not include the domain endpoints;
/// `lo` and `hi` are always treated as interval knots. All arithmetic is
/// integer. Samples that land on a knot are dropped.
pub fn interval_interior_samples(
    lo: u64,
    hi: u64,
    points: &[u64],
    per_interval: usize,
    global_cap: usize,
) -> Vec<u64> {
    let mut knots = Vec::new();
    let mut samples = Vec::new();
    interval_interior_samples_into(
        lo,
        hi,
        points,
        per_interval,
        global_cap,
        &mut knots,
        &mut samples,
    );
    samples
}

/// Reusable-buffer version of [`interval_interior_samples`].
pub fn interval_interior_samples_into(
    lo: u64,
    hi: u64,
    points: &[u64],
    per_interval: usize,
    global_cap: usize,
    knots: &mut Vec<u64>,
    samples: &mut Vec<u64>,
) {
    knots.clear();
    samples.clear();
    if lo >= hi || per_interval == 0 || global_cap == 0 {
        return;
    }
    knots.extend(
        points
            .iter()
            .copied()
            .filter(|amount| *amount >= lo && *amount <= hi),
    );
    knots.push(lo);
    knots.push(hi);
    knots.sort_unstable();
    knots.dedup();

    for window in knots.windows(2) {
        if samples.len() >= global_cap {
            break;
        }
        let lower = window[0];
        let upper = window[1];
        let width = u128::from(upper - lower);
        if width <= 1 {
            continue;
        }
        let remaining = global_cap - samples.len();
        let take = per_interval
            .min(remaining)
            .min(INTERVAL_SAMPLES_PER_INTERVAL);
        for &step in [2usize, 1, 3].iter().take(take) {
            let offset = width.saturating_mul(step as u128) / 4;
            if offset == 0 || offset >= width {
                continue;
            }
            let Ok(delta) = u64::try_from(offset) else {
                continue;
            };
            let Some(sample) = lower.checked_add(delta) else {
                continue;
            };
            if sample > lower && sample < upper {
                samples.push(sample);
            }
        }
        // Log-spaced (geometric-mean) probe for wide intervals: the linear
        // quarters cluster near the top, so a peak hugging the small end of
        // a >=8x-wide interval can fall between knots. `sqrt(lower*upper)`
        // splits the interval evenly in log space; exact integer sqrt, no
        // floating point. Counts against the same global cap.
        if samples.len() < global_cap && lower > 0 && upper >= lower.saturating_mul(8) {
            let geo = isqrt_u128(u128::from(lower) * u128::from(upper));
            if let Ok(sample) = u64::try_from(geo) {
                if sample > lower && sample < upper && !samples.contains(&sample) {
                    samples.push(sample);
                }
            }
        }
    }
    samples.sort_unstable();
    samples.dedup();
}

/// What the production sizer should do before any profit quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentPrep {
    /// Fee-adjusted marginal rate is at or below par. Do not evaluate profit.
    MarginalReject,
    /// No certified interior breakpoint inside the loan window.
    NoBreakpoints,
    /// Certified breakpoints are available in the payload for evaluation and refinement.
    Ready(StackBreakpoints),
}

/// Lexicographic rank of one exact quote, plus whether that quote is profitable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Objective {
    /// Lexicographic rank of the evaluated quote; larger tuples win under the caller's objective ordering.
    pub key: (i128, i128, i128),
    /// Whether this quote is profitable under the caller's objective closure.
    pub profitable: bool,
}

/// Result of collecting inverted loan-input breakpoints into a reusable `Vec<u64>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BreakpointCollection {
    /// True when an adapter or `MAX_ROUTE_BREAKPOINTS` truncated boundaries.
    pub truncated: bool,
    /// True when at least one hop reported unsupported boundary enumeration.
    pub unsupported: bool,
    /// Number of unique breakpoints dropped due to `MAX_ROUTE_BREAKPOINTS`.
    pub dropped_count: usize,
    /// Number of hop boundaries that could not be inverted into `[min_loan, available]`.
    pub inverse_rejections: usize,
}

impl BreakpointCollection {
    /// True when every hop supported boundary enumeration and no boundaries were truncated.
    pub const fn is_complete(&self) -> bool {
        !self.truncated && !self.unsupported
    }
}

/// Result of evaluating the breakpoint set and, when certified, refining it.
#[derive(Debug)]
pub struct BreakpointSearch<T> {
    /// Winning evaluated value, re-quoted at `amount` so it is the admission number.
    pub value: T,
    /// Winning loan-input amount, in raw loan-mint units.
    pub amount: u64,
    /// Candidate amounts evaluated, including refinement probes and the winner re-quote.
    pub evaluated: usize,
    /// Candidate amounts whose evaluation was infeasible or rejected.
    pub infeasible: usize,
    /// Whether the winner lies strictly inside an interval between breakpoints (found by refinement) rather than on a breakpoint.
    pub refined: bool,
    /// True when the evaluated breakpoint slice represents all certified boundaries.
    pub boundaries_complete: bool,
    /// Smallest evaluated amount whose objective was profitable, if any.
    pub min_profitable_input: Option<u64>,
    /// Largest evaluated amount that produced a feasible value.
    pub max_safe_input: u64,
}

/// Marginal product of every hop's fee-free rate against the flash-loan fee.
///
/// `Reject` means the product is at or below `1 + f_kamino` (plus the optional
/// margin). `Unknown` is not a profitable verdict: a missing rate does not pass.
/// Two-hop `marginal_spread_filter` remains the loop-shaped check used by the
/// two-pool production path; this function is the same inequality for an
/// ordered hop list whose directions are already known.
pub fn route_marginal_verdict(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    hops: &[SegmentHop],
    flash_fee: Option<(u64, u64)>,
    margin_bps: u16,
) -> SpreadVerdict {
    if hops.is_empty() || hops.len() > MAX_ROUTE_HOPS || margin_bps > 10_000 {
        return SpreadVerdict::Unknown;
    }
    let (ffn, ffd) = match flash_fee {
        Some((numerator, denominator)) if denominator > 0 => {
            (u128::from(numerator), u128::from(denominator))
        }
        _ => return SpreadVerdict::Unknown,
    };
    if ffn >= ffd {
        return SpreadVerdict::Reject;
    }
    let Some(mut numerator) = checked_u256(1) else {
        return SpreadVerdict::Unknown;
    };
    let Some(mut denominator) = checked_u256(1) else {
        return SpreadVerdict::Unknown;
    };
    for hop in hops {
        let Some(depth) = dex.depth_profile(&hop.pool, view, hop.swap_for_y) else {
            return SpreadVerdict::Unknown;
        };
        let Some((rate_num, rate_den)) = depth.rate() else {
            return SpreadVerdict::Unknown;
        };
        numerator = match u256_mul_u128(numerator, rate_num) {
            Ok(value) => value,
            Err(_) => return SpreadVerdict::Unknown,
        };
        denominator = match u256_mul_u128(denominator, rate_den) {
            Ok(value) => value,
            Err(_) => return SpreadVerdict::Unknown,
        };
    }
    let Some(fee_sum) = ffd.checked_add(ffn) else {
        return SpreadVerdict::Unknown;
    };
    let Some(margin_scale) = 10_000u128.checked_add(u128::from(margin_bps)) else {
        return SpreadVerdict::Unknown;
    };
    let lhs = u256_mul_u128(numerator, ffd)
        .ok()
        .and_then(|value| u256_mul_u128(value, 10_000).ok());
    let rhs = u256_mul_u128(denominator, fee_sum)
        .ok()
        .and_then(|value| u256_mul_u128(value, margin_scale).ok());
    match (lhs, rhs) {
        (Some(left), Some(right)) if (left.hi, left.lo) > (right.hi, right.lo) => {
            SpreadVerdict::Pass
        }
        (Some(_), Some(_)) => SpreadVerdict::Reject,
        _ => SpreadVerdict::Unknown,
    }
}

fn checked_u256(value: u128) -> Option<arb_math::U256> {
    Some(mul_u256(value, 1))
}

/// Run the marginal filter, then invert real boundaries into the loan window.
///
/// `Reject` returns before any quote. `Unknown` does not count as profit and
/// does not abort; exact quotes remain the only admission number.
pub fn prepare_route(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    hops: &[SegmentHop],
    flash_fee: Option<(u64, u64)>,
    min_loan: u64,
    available_liquidity: u64,
    margin_bps: u16,
) -> SegmentPrep {
    if hops.is_empty()
        || hops.len() > MAX_ROUTE_HOPS
        || min_loan == 0
        || min_loan > available_liquidity
    {
        return SegmentPrep::NoBreakpoints;
    }
    if route_marginal_verdict(dex, view, hops, flash_fee, margin_bps) == SpreadVerdict::Reject {
        return SegmentPrep::MarginalReject;
    }
    let stack = collect_stack_breakpoints(dex, view, hops, min_loan, available_liquidity);
    if stack.len == 0 {
        SegmentPrep::NoBreakpoints
    } else {
        SegmentPrep::Ready(stack)
    }
}

/// Inputs for inserting one marginal-crossing hint into a breakpoint stack.
pub(crate) struct MarginalHintRequest<'a> {
    pub dex: &'a dyn DexAdapter,
    pub view: &'a SnapshotView,
    pub hops: &'a [SegmentHop],
    pub flash_fee: Option<(u64, u64)>,
    pub flash_fee_minimum: Option<u64>,
    pub min_loan: u64,
    pub max_loan: u64,
    pub margin_bps: u16,
}

/// Compute the marginal crossing loan hint for two certified curves.
fn marginal_hint_loan(request: &MarginalHintRequest<'_>) -> Option<u64> {
    if request.hops.len() != 2 {
        return None;
    }
    let (Some(flash_fee), Some(fee_minimum)) = (request.flash_fee, request.flash_fee_minimum)
    else {
        return None;
    };
    if flash_fee.1 == 0 || flash_fee.0 >= flash_fee.1 {
        return None;
    }
    let amount =
        crate::marginal_stepper::hint_loan_for_hops(crate::marginal_stepper::MarginalHintHops {
            dex: request.dex,
            view: request.view,
            pool_a: &request.hops[0].pool,
            swap_a: request.hops[0].swap_for_y,
            pool_b: &request.hops[1].pool,
            swap_b: request.hops[1].swap_for_y,
            min_loan: request.min_loan,
            max_loan: request.max_loan,
            flash_fee,
            flash_fee_minimum: fee_minimum,
            margin_bps: request.margin_bps,
        })?;
    (amount >= request.min_loan && amount <= request.max_loan).then_some(amount)
}

/// Add the marginal crossing of two certified curves to an existing breakpoint
/// vector. A route with no real boundary keeps the caller's fallback search.
pub(crate) fn augment_marginal_hint_vec(points: &mut Vec<u64>, request: MarginalHintRequest<'_>) {
    if points.is_empty() {
        return;
    }
    if let Some(amount) = marginal_hint_loan(&request) {
        if !points.contains(&amount) {
            points.push(amount);
            points.sort_unstable();
        }
    }
}

/// Add the marginal crossing of two certified curves to an existing breakpoint
/// stack. A route with no real boundary keeps the caller's fallback search:
/// the hint is not allowed to become the only quoted point on that path.
#[allow(dead_code)]
pub(crate) fn augment_marginal_hint(
    stack: &mut StackBreakpoints,
    request: MarginalHintRequest<'_>,
) {
    if stack.len == 0 {
        return;
    }
    if let Some(amount) = marginal_hint_loan(&request) {
        insert_breakpoint(stack, amount);
    }
}

/// Invert each hop's real capacities into loan-mint inputs.
///
/// Hop 0 capacities are already loan units. Later hops binary-search
/// `quote_exact_in` on the prefix. A point whose output does not cross the
/// boundary between `found - 1` and `found` is dropped and counted.
pub fn collect_stack_breakpoints(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    hops: &[SegmentHop],
    min_loan: u64,
    available_liquidity: u64,
) -> StackBreakpoints {
    let mut stack = StackBreakpoints::empty();
    if hops.is_empty()
        || hops.len() > MAX_ROUTE_HOPS
        || min_loan == 0
        || available_liquidity < min_loan
    {
        return stack;
    }
    let hop_count = hops.len();
    for hop_index in 0..hop_count {
        let mut local = [0u128; LOCAL_BUF];
        let fill = dex.swap_boundary_capacities_into(
            &hops[hop_index].pool,
            view,
            hops[hop_index].swap_for_y,
            &mut local,
        );
        if fill.truncated {
            stack.truncated = true;
        }
        if fill.unsupported {
            stack.unsupported = true;
        }
        let count = fill.written.min(LOCAL_BUF);
        for capacity in local.into_iter().take(count) {
            if capacity == 0 {
                continue;
            }
            let Some(target) = u64::try_from(capacity).ok() else {
                stack.inverse_rejections = stack.inverse_rejections.saturating_add(1);
                continue;
            };
            if hop_index == 0 {
                if (min_loan..=available_liquidity).contains(&target) {
                    insert_breakpoint(&mut stack, target);
                }
                continue;
            }
            match invert_prefix(
                dex,
                view,
                &hops[..hop_index],
                target,
                min_loan,
                available_liquidity,
            ) {
                Some(amount) => insert_breakpoint(&mut stack, amount),
                None => stack.inverse_rejections = stack.inverse_rejections.saturating_add(1),
            }
        }
    }
    stack
}

/// Invert each hop's real capacities into loan-mint inputs into a reusable buffer.
///
/// Clears `out`, writes ascending unique loan breakpoints up to `MAX_ROUTE_BREAKPOINTS`,
/// and reports adapter-side or capacity-cap truncation explicitly.
pub fn collect_breakpoints_into(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    hops: &[SegmentHop],
    min_loan: u64,
    available_liquidity: u64,
    out: &mut Vec<u64>,
) -> BreakpointCollection {
    out.clear();
    let mut report = BreakpointCollection::default();
    if hops.is_empty()
        || hops.len() > MAX_ROUTE_HOPS
        || min_loan == 0
        || available_liquidity < min_loan
    {
        return report;
    }
    for hop_index in 0..hops.len() {
        let mut local = [0u128; LOCAL_BUF];
        let fill = dex.swap_boundary_capacities_into(
            &hops[hop_index].pool,
            view,
            hops[hop_index].swap_for_y,
            &mut local,
        );
        if fill.truncated {
            report.truncated = true;
        }
        if fill.unsupported {
            report.unsupported = true;
        }
        let count = fill.written.min(LOCAL_BUF);
        for capacity in local.into_iter().take(count) {
            if capacity == 0 {
                continue;
            }
            let Some(target) = u64::try_from(capacity).ok() else {
                report.inverse_rejections = report.inverse_rejections.saturating_add(1);
                continue;
            };
            if hop_index == 0 {
                if (min_loan..=available_liquidity).contains(&target) {
                    out.push(target);
                }
                continue;
            }
            match invert_prefix(
                dex,
                view,
                &hops[..hop_index],
                target,
                min_loan,
                available_liquidity,
            ) {
                Some(amount) => out.push(amount),
                None => report.inverse_rejections = report.inverse_rejections.saturating_add(1),
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    if out.len() > MAX_ROUTE_BREAKPOINTS {
        report.truncated = true;
        report.dropped_count = out.len() - MAX_ROUTE_BREAKPOINTS;
        out.truncate(MAX_ROUTE_BREAKPOINTS);
    }
    report
}

fn insert_breakpoint(stack: &mut StackBreakpoints, amount: u64) {
    if amount == 0 || stack.points[..stack.len].contains(&amount) {
        return;
    }
    if stack.len < STACK_CAP {
        stack.points[stack.len] = amount;
        stack.len += 1;
        stack.points[..stack.len].sort_unstable();
        return;
    }
    stack.truncated = true;
    stack.dropped_count = stack.dropped_count.saturating_add(1);
    if amount < stack.points[STACK_CAP - 1] {
        stack.points[STACK_CAP - 1] = amount;
        stack.points.sort_unstable();
    }
}

fn prefix_output(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    hops: &[SegmentHop],
    amount_in: u64,
) -> Option<u64> {
    if amount_in == 0 {
        return None;
    }
    let mut amount = amount_in;
    for hop in hops {
        let quote = dex
            .quote_exact_in(&hop.pool, view, amount, hop.swap_for_y)
            .ok()?;
        let pair = dex.pool_mints(&hop.pool, view).ok()?;
        let (input_mint, output_mint) = if hop.swap_for_y.0 {
            (pair.x, pair.y)
        } else {
            (pair.y, pair.x)
        };
        if quote
            .validate_exact_in(amount, &input_mint, &output_mint, hop.swap_for_y)
            .is_err()
        {
            return None;
        }
        amount = quote.amount_out;
    }
    Some(amount)
}

/// Smallest loan input whose prefix output reaches `target`, certified to 1 raw unit.
fn invert_prefix(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    prefix: &[SegmentHop],
    target: u64,
    min_loan: u64,
    available: u64,
) -> Option<u64> {
    if target == 0 || prefix.is_empty() || min_loan == 0 || min_loan > available {
        return None;
    }
    let high_out = prefix_output(dex, view, prefix, available)?;
    if high_out < target {
        return None;
    }
    let low_out = prefix_output(dex, view, prefix, min_loan)?;
    if low_out >= target {
        return certify_crossing(dex, view, prefix, min_loan, target);
    }
    let mut low = min_loan;
    let mut high = available;
    while low.saturating_add(1) < high {
        let mid = low + (high - low) / 2;
        let mid_out = prefix_output(dex, view, prefix, mid)?;
        if mid_out >= target {
            high = mid;
        } else {
            low = mid;
        }
    }
    certify_crossing(dex, view, prefix, high, target)
}

fn certify_crossing(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    prefix: &[SegmentHop],
    found: u64,
    target: u64,
) -> Option<u64> {
    let found_out = prefix_output(dex, view, prefix, found)?;
    if found_out < target || found == 0 {
        return None;
    }
    let previous = prefix_output(dex, view, prefix, found - 1)?;
    if previous >= target {
        return None;
    }
    Some(found)
}

/// Evaluate every breakpoint, then an integer golden-section search (at most
/// twelve exact-quote probes) inside the open interval between the best
/// point's evaluated neighbors.
///
/// Real breakpoints are the discontinuities. A missing or incomplete analytical
/// curve does not block refinement. A probe that is not strictly better than
/// the best evaluated point is discarded. An endpoint with fewer than two
/// evaluated neighbors is not refined.
///
/// The returned value is a fresh `eval` of the winner.
/// Evaluate a collected `StackBreakpoints` set, propagating `!stack.truncated`
/// into `BreakpointSearch::boundaries_complete`.
pub fn search_stack_breakpoints<T, E, O>(
    stack: &StackBreakpoints,
    eval: E,
    objective: O,
) -> ArbResult<BreakpointSearch<T>>
where
    E: FnMut(u64) -> ArbResult<T>,
    O: FnMut(&T) -> ArbResult<Objective>,
{
    search_breakpoints_with_completeness(
        stack.as_slice(),
        !stack.truncated && !stack.unsupported,
        eval,
        objective,
    )
}

/// Evaluate every breakpoint in `points`, assuming the slice is complete.
pub fn search_breakpoints<T, E, O>(
    points: &[u64],
    eval: E,
    objective: O,
) -> ArbResult<BreakpointSearch<T>>
where
    E: FnMut(u64) -> ArbResult<T>,
    O: FnMut(&T) -> ArbResult<Objective>,
{
    search_breakpoints_with_completeness(points, true, eval, objective)
}

/// Evaluate every breakpoint in `points` with explicit `boundaries_complete`
/// provenance, then refine inside the winning open interval.
pub fn search_breakpoints_with_completeness<T, E, O>(
    points: &[u64],
    boundaries_complete: bool,
    mut eval: E,
    mut objective: O,
) -> ArbResult<BreakpointSearch<T>>
where
    E: FnMut(u64) -> ArbResult<T>,
    O: FnMut(&T) -> ArbResult<Objective>,
{
    if points.is_empty() || points.len() > MAX_ROUTE_BREAKPOINTS {
        return Err(ArbError::Optimizer(format!(
            "segment search requires 1..={MAX_ROUTE_BREAKPOINTS} breakpoints"
        )));
    }
    let mut scored = [(
        0u64,
        Objective {
            key: (0, 0, 0),
            profitable: false,
        },
    ); MAX_ROUTE_BREAKPOINTS];
    let mut scored_len = 0usize;
    let mut evaluated = 0usize;
    let mut infeasible = 0usize;
    let mut min_profitable_input = None;
    let mut max_safe_input = 0u64;
    for amount in points.iter().copied() {
        match eval_objective(amount, &mut eval, &mut objective) {
            Ok((objective, _)) => {
                evaluated += 1;
                max_safe_input = max_safe_input.max(amount);
                if objective.profitable {
                    min_profitable_input =
                        Some(min_profitable_input.map_or(amount, |min: u64| min.min(amount)));
                }
                scored[scored_len] = (amount, objective);
                scored_len += 1;
            }
            Err(EvalObjectiveError::Infeasible) => infeasible += 1,
            Err(EvalObjectiveError::Fatal(error)) => return Err(error),
        }
    }
    if scored_len == 0 {
        return Err(ArbError::Optimizer(format!(
            "no feasible loan amount from segment breakpoints: evaluated {evaluated}, infeasible {infeasible}"
        )));
    }
    let mut best_index = 0usize;
    for index in 1..scored_len {
        if scored[index].1.key > scored[best_index].1.key {
            best_index = index;
        }
    }
    let mut winner = scored[best_index].0;
    let mut refined = false;
    // Two neighboring evaluated breakpoints are enough. Do not consult
    // `analytic_curve_profile.complete` or `monotone_concave`.
    if best_index > 0 && best_index + 1 < scored_len {
        let left = scored[best_index - 1].0;
        let right = scored[best_index + 1].0;
        let breakpoint_amounts = points;
        let (interior, steps_used) =
            refine_open_interval_golden(left, right, MAX_TERNARY_STEPS, |amount| {
                let amount = clamp_off_breakpoints(amount, left, right, breakpoint_amounts)?;
                match eval_objective(amount, &mut eval, &mut objective) {
                    Ok((objective, _)) => Some(objective),
                    Err(_) => None,
                }
            });
        evaluated = evaluated.saturating_add(steps_used);
        if let Some((amount, objective)) = interior {
            if amount > left
                && amount < right
                && !breakpoint_amounts.contains(&amount)
                && objective.key > scored[best_index].1.key
            {
                winner = amount;
                refined = true;
            }
        }
    }
    // Re-quote the winner. This is the admission number.
    let value = eval(winner).inspect_err(|_| {
        infeasible += 1;
    })?;
    evaluated += 1;
    let winner_objective = objective(&value)?;
    max_safe_input = max_safe_input.max(winner);
    if winner_objective.profitable {
        min_profitable_input =
            Some(min_profitable_input.map_or(winner, |min: u64| min.min(winner)));
    }
    Ok(BreakpointSearch {
        value,
        amount: winner,
        evaluated,
        infeasible,
        refined,
        boundaries_complete,
        min_profitable_input,
        max_safe_input,
    })
}

enum EvalObjectiveError {
    Infeasible,
    Fatal(ArbError),
}

fn eval_objective<T, E, O>(
    amount: u64,
    eval: &mut E,
    objective: &mut O,
) -> Result<(Objective, ()), EvalObjectiveError>
where
    E: FnMut(u64) -> ArbResult<T>,
    O: FnMut(&T) -> ArbResult<Objective>,
{
    let value = eval(amount).map_err(|_| EvalObjectiveError::Infeasible)?;
    objective(&value)
        .map(|objective| (objective, ()))
        .map_err(EvalObjectiveError::Fatal)
}

/// Integer ternary search on the open interval `(left, right)`.
///
/// The caller guarantees the interval lies between two consecutive evaluated
/// breakpoints, so no fee-regime or liquidity discontinuity sits inside it:
/// inside one such interval the composed curve is a single concave Mobius
/// segment minus a linear repayment slope, hence the objective is unimodal
/// and ternary search is valid. (The same unimodality assumption the previous
/// golden-section refinement relied on; this function is never applied over
/// the whole domain, where bin/tick discontinuities make profit multimodal.)
///
/// Each iteration probes the integer thirds `m1 < m2` and discards the outer
/// third that cannot contain the peak. The best point actually probed is
/// always retained, so refinement can never return a point worse than what
/// was measured. Returns that best interior point and the number of objective
/// calls, which never exceeds [`MAX_TERNARY_STEPS`]. Points equal to `left`
/// or `right` are not probed.
pub fn refine_open_interval<F>(
    left: u64,
    right: u64,
    mut objective: F,
) -> (Option<(u64, Objective)>, usize)
where
    F: FnMut(u64) -> Option<Objective>,
{
    if right <= left.saturating_add(1) {
        return (None, 0);
    }
    let mut low = left;
    let mut high = right;
    let mut steps = 0usize;
    let mut best: Option<(u64, Objective)> = None;
    while steps < MAX_TERNARY_STEPS && high.saturating_sub(low) > 2 {
        let (Some(m1), Some(m2)) = (
            ternary_point(low, high, 1, TERNARY_DEN),
            ternary_point(low, high, 2, TERNARY_DEN),
        ) else {
            break;
        };
        if m1 <= low || m1 >= m2 || m2 >= high {
            break;
        }
        // An infeasible/rejected probe aborts refinement; `best` keeps
        // whatever was measured before it.
        steps += 1;
        let Some(left_value) = objective(m1) else {
            break;
        };
        best = prefer(best, m1, left_value);
        if steps >= MAX_TERNARY_STEPS {
            break;
        }
        steps += 1;
        let Some(right_value) = objective(m2) else {
            break;
        };
        best = prefer(best, m2, right_value);
        if left_value.key < right_value.key {
            // Peak is in (m1, high]: discard the left third.
            low = m1;
        } else {
            // Peak is in [low, m2): discard the right third.
            high = m2;
        }
    }
    // Width collapsed to at most two: probe the single remaining interior
    // point if budget remains, so a narrow peak is not missed by one unit.
    if steps < MAX_TERNARY_STEPS && high == low.saturating_add(2) {
        if let Some(value) = objective(low + 1) {
            steps += 1;
            best = prefer(best, low + 1, value);
        }
    }
    (best, steps)
}

/// Integer Golden Section search on the open interval `(left, right)`.
///
/// Uses the Fibonacci ratio `1597 / 4181` and `2584 / 4181` in integer
/// arithmetic (`mul_div_floor`) and reuses one interior probe per step,
/// requiring only one new objective evaluation per iteration after setup.
/// Returns the best probed interior point and the exact evaluation count.
pub fn refine_open_interval_golden<F>(
    left: u64,
    right: u64,
    max_steps: usize,
    mut objective: F,
) -> (Option<(u64, Objective)>, usize)
where
    F: FnMut(u64) -> Option<Objective>,
{
    #[derive(Clone, Copy)]
    enum Probe {
        Untried,
        Infeasible,
        Val(Objective),
    }
    if right <= left.saturating_add(1) || max_steps == 0 {
        return (None, 0);
    }
    let mut low = left;
    let mut high = right;
    let mut steps = 0usize;
    let mut best: Option<(u64, Objective)> = None;
    // Probe state per interior point. `Infeasible` (objective returned
    // `None`) must not abort the whole search: the other probe and, for
    // tiny spans, the remaining interior points are still evaluated.
    let mut lp = ternary_point(low, high, 1_597, 4_181);
    let mut rp = ternary_point(low, high, 2_584, 4_181);
    let mut lv = Probe::Untried;
    let mut rv = Probe::Untried;

    macro_rules! probe {
        ($point:expr) => {{
            steps += 1;
            match objective($point) {
                Some(value) => {
                    best = prefer(best, $point, value);
                    Probe::Val(value)
                }
                None => Probe::Infeasible,
            }
        }};
    }

    while steps < max_steps && high.saturating_sub(low) > 2 {
        let (Some(l), Some(r)) = (lp, rp) else {
            break;
        };
        if l <= low || l >= high || r <= low || r >= high {
            break;
        }
        if matches!(lv, Probe::Untried) {
            lv = probe!(l);
        }
        if l == r {
            // Coincident golden points (tiny spans): the single cut was
            // evaluated once above. Spend remaining budget on the other
            // interior point instead of exiting with the span unsearched.
            if steps < max_steps && high - low > 2 {
                let other = if l == low.saturating_add(1) {
                    l + 1
                } else {
                    l - 1
                };
                if other > low && other < high && other != l {
                    let _ = probe!(other);
                }
            }
            break;
        }
        if matches!(rv, Probe::Untried) {
            if steps >= max_steps {
                break;
            }
            rv = probe!(r);
        }
        let (Probe::Val(left_val), Probe::Val(right_val)) = (lv, rv) else {
            // At least one probe infeasible: shrinking is unsafe, but the
            // feasible side already probed must be kept and untried
            // interior points must not be skipped. Probe midpoint once.
            if steps < max_steps && high.saturating_sub(low) > 3 {
                let mid = low + (high - low) / 2;
                if mid > low && mid < high && mid != l && mid != r {
                    let _ = probe!(mid);
                }
            }
            break;
        };
        if left_val.key >= right_val.key {
            high = r;
            rp = Some(l);
            rv = Probe::Val(left_val);
            lp = ternary_point(low, high, 1_597, 4_181);
            lv = Probe::Untried;
            if lp.is_none_or(|n| n <= low || n >= high || n >= l) {
                break;
            }
        } else {
            low = l;
            lp = Some(r);
            lv = Probe::Val(right_val);
            rp = ternary_point(low, high, 2_584, 4_181);
            rv = Probe::Untried;
            if rp.is_none_or(|n| n <= low || n >= high || n <= r) {
                break;
            }
        }
    }
    if steps < max_steps && high.saturating_sub(low) == 2 {
        if let Some(value) = objective(low + 1) {
            steps += 1;
            best = prefer(best, low + 1, value);
        }
    }
    (best, steps)
}
fn prefer(
    current: Option<(u64, Objective)>,
    amount: u64,
    objective: Objective,
) -> Option<(u64, Objective)> {
    match current {
        Some((kept_amount, kept))
            if kept.key > objective.key || (kept.key == objective.key && kept_amount <= amount) =>
        {
            Some((kept_amount, kept))
        }
        _ => Some((amount, objective)),
    }
}

/// Keep a probe strictly inside `(left, right)` and off every breakpoint.
///
/// A cut that lands on a breakpoint moves one raw unit into the open interval
/// when that unit is free. Otherwise the probe is rejected.
fn clamp_off_breakpoints(amount: u64, left: u64, right: u64, breakpoints: &[u64]) -> Option<u64> {
    let mut candidate = amount;
    if candidate <= left || candidate >= right {
        return None;
    }
    if breakpoints.contains(&candidate) {
        let down = candidate.checked_sub(1)?;
        if down > left && !breakpoints.contains(&down) {
            candidate = down;
        } else {
            let up = candidate.checked_add(1)?;
            if up < right && !breakpoints.contains(&up) {
                candidate = up;
            } else {
                return None;
            }
        }
    }
    (candidate > left && candidate < right).then_some(candidate)
}

fn ternary_point(low: u64, high: u64, numer: u128, denom: u128) -> Option<u64> {
    if high <= low.saturating_add(1) || denom == 0 {
        return None;
    }
    let span = u128::from(high - low);
    let offset = arb_math::mul_div_floor(span, numer, denom).ok()?;
    let mut point = low.checked_add(u64::try_from(offset).ok()?)?;
    if point <= low {
        point = low.checked_add(1)?;
    }
    if point >= high {
        point = high.checked_sub(1)?;
    }
    (point > low && point < high).then_some(point)
}

/// Discrete-ladder fallback is allowed only when the adapter reported no real
/// boundary. CLMM and every other mechanism get no invented steps.
pub fn discrete_ladder_fallback(mechanism: PoolMechanism, real_count: usize) -> bool {
    real_count == 0 && mechanism == PoolMechanism::SingleBinLadder
}

/// True unless `verdict` is `SpreadVerdict::Pass`: a marginal reject or an unknown rate is never treated as profitable.
pub fn marginal_reject_is_not_profit(verdict: SpreadVerdict) -> bool {
    !matches!(verdict, SpreadVerdict::Pass)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluation::marginal_spread_filter;
    use crate::{evaluate_loop, ArbLoop, ExternalCosts};
    use arb_protocol_interface::{
        AnalyticCurveSegment, DepthBoundary, DiscoveredKeys, FlashLoanSource, FlashLoanTerms,
        MintIdentity, PoolDepth, ProtocolQuote,
    };
    use arb_types::{
        now_unix_ns, AccountSnapshot, ClockContext, ProviderId, QuoteProvenance, Slot, TokenPair,
        UnixTimestampNs, WriteVersion,
    };
    use solana_instruction::Instruction;
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    struct LadderDex {
        program: Pubkey,
        pool_a: Pubkey,
        pool_b: Pubkey,
        loan: Pubkey,
        mid: Pubkey,
        rate_a: (u128, u128),
        rate_b: (u128, u128),
        caps_a: [u128; 4],
        caps_a_len: usize,
        caps_b: [u128; 4],
        caps_b_len: usize,
        quotes: AtomicU64,
        /// `None` means the analytical curve is missing. `Some(false)` is an
        /// incomplete curve. `Some(true)` is complete.
        curve_complete: Option<bool>,
        leg_mechanism: PoolMechanism,
        /// When set, pool A is identity and pool B pays a bonus that peaks at
        /// this loan amount. Otherwise pool A doubles the input.
        peak_at: Option<u64>,
    }

    impl LadderDex {
        fn quote_out(&self, pool: &Pubkey, amount_in: u64) -> u64 {
            if let Some(peak) = self.peak_at {
                if *pool == self.pool_a {
                    return amount_in;
                }
                let bonus = 5_000u64.saturating_sub(amount_in.abs_diff(peak));
                return amount_in.saturating_add(bonus.max(1));
            }
            if *pool == self.pool_a {
                amount_in.saturating_mul(2)
            } else {
                amount_in
            }
        }
    }

    fn empty_quote(amount_in: u64, amount_out: u64, swap_for_y: SwapForY) -> ProtocolQuote {
        ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee: 0,
            fee_mint: Pubkey::default(),
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: QuoteProvenance::from_snapshots(
                &ClockContext {
                    slot: Slot(1),
                    epoch: 0,
                    unix_timestamp: 0,
                },
                UnixTimestampNs(0),
                &[],
            ),
        }
    }

    impl DexAdapter for LadderDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn mechanism(&self, pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
            if *pool == self.pool_b {
                PoolMechanism::ConstantProduct
            } else {
                self.leg_mechanism
            }
        }
        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Ok(TokenPair::new(self.loan, self.mid))
        }
        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<MintIdentity> {
            Ok(MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }
        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Ok(DiscoveredKeys {
                required: Vec::new(),
                optional: Vec::new(),
            })
        }
        fn quote_exact_in(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            self.quotes.fetch_add(1, Ordering::Relaxed);
            Ok(empty_quote(
                amount_in,
                self.quote_out(pool, amount_in),
                swap_for_y,
            ))
        }
        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Ok(Instruction {
                program_id: self.program,
                accounts: Vec::new(),
                data: Vec::new(),
            })
        }
        fn depth_profile(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> Option<PoolDepth> {
            let rate = if *pool == self.pool_a {
                self.rate_a
            } else {
                self.rate_b
            };
            Some(PoolDepth {
                absorbable_input: 1_000_000,
                marginal_rate: rate,
                first_step_depth: 1,
                step_bps: 1,
            })
        }
        fn depth_boundaries(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> Option<Vec<DepthBoundary>> {
            None
        }
        fn swap_boundary_capacities(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
            out: &mut [u128; 4],
        ) -> usize {
            out.fill(0);
            let (caps, len) = if *pool == self.pool_a {
                (self.caps_a, self.caps_a_len)
            } else {
                (self.caps_b, self.caps_b_len)
            };
            let count = len.min(4);
            out[..count].copy_from_slice(&caps[..count]);
            count
        }
        fn analytic_curve_profile(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> Option<arb_protocol_interface::AnalyticCurveProfile> {
            self.curve_complete
                .map(|complete| arb_protocol_interface::AnalyticCurveProfile {
                    segments: vec![AnalyticCurveSegment {
                        fee_rate: None,
                        volatility_fee_state: None,
                        input_start: 0,
                        output_start: 0,
                        input_capacity: u128::from(u64::MAX),
                        marginal_rate_num: 1,
                        marginal_rate_den: 1,
                        virtual_input_reserve_num: 1,
                        virtual_input_reserve_den: 1,
                    }],
                    monotone_concave: complete,
                    complete,
                })
        }
    }

    struct ZeroFeeFlash {
        mint: Pubkey,
    }

    impl FlashLoanSource for ZeroFeeFlash {
        fn program_id(&self) -> Pubkey {
            Pubkey::new_from_array([3; 32])
        }
        fn flash_loan_terms(
            &self,
            reserve: &Pubkey,
            view: &SnapshotView,
            amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            Ok(FlashLoanTerms {
                principal: amount,
                repay_amount: amount,
                origination_fee: 0,
                mint: self.mint,
                required_accounts: vec![*reserve],
                provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), &[]),
            })
        }
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            _user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            let ix = Instruction {
                program_id: self.program_id(),
                accounts: Vec::new(),
                data: Vec::new(),
            };
            Ok((ix.clone(), ix))
        }
        fn required_accounts(
            &self,
            reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![*reserve])
        }
        fn flash_fee_fraction(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> Option<(u64, u64)> {
            Some((0, 1))
        }
        fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
            Some(10_000)
        }
    }

    fn view() -> SnapshotView {
        let pubkey = Pubkey::new_unique();
        SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::from([(
                pubkey,
                AccountSnapshot {
                    pubkey,
                    owner: Pubkey::new_unique(),
                    data: Arc::from(Vec::<u8>::new()),
                    slot: Slot(1),
                    write_version: WriteVersion(0),
                    provider: ProviderId::new("test-provider"),
                    received_at_ns: UnixTimestampNs(0),
                },
            )]),
        )
    }

    fn hops(dex: &LadderDex) -> [SegmentHop; 2] {
        [
            SegmentHop {
                pool: dex.pool_a,
                swap_for_y: SwapForY::X_TO_Y,
            },
            SegmentHop {
                pool: dex.pool_b,
                swap_for_y: SwapForY::Y_TO_X,
            },
        ]
    }

    fn dex(rate_a: (u128, u128), rate_b: (u128, u128)) -> LadderDex {
        LadderDex {
            program: Pubkey::new_from_array([1; 32]),
            pool_a: Pubkey::new_from_array([4; 32]),
            pool_b: Pubkey::new_from_array([5; 32]),
            loan: Pubkey::new_from_array([9; 32]),
            mid: Pubkey::new_from_array([8; 32]),
            rate_a,
            rate_b,
            caps_a: [0; 4],
            caps_a_len: 0,
            caps_b: [0; 4],
            caps_b_len: 0,
            quotes: AtomicU64::new(0),
            curve_complete: None,
            leg_mechanism: PoolMechanism::ConcentratedTick,
            peak_at: None,
        }
    }

    #[test]
    fn binary_inverse_reaches_boundary_and_predecessor_does_not() {
        let mut dex = dex((2, 1), (1, 1));
        dex.caps_b = [1_000, 0, 0, 0];
        dex.caps_b_len = 1;
        dex.caps_a = [40, 0, 0, 0];
        dex.caps_a_len = 1;
        let hop = hops(&dex);
        let stack = collect_stack_breakpoints(&dex, &view(), &hop, 1, 10_000);
        assert_eq!(stack.as_slice(), &[40, 500]);
        assert_eq!(stack.inverse_rejections, 0);
        let reached = prefix_output(&dex, &view(), &hop[..1], 500).unwrap();
        let previous = prefix_output(&dex, &view(), &hop[..1], 499).unwrap();
        assert!(reached >= 1_000);
        assert!(previous < 1_000);

        dex.caps_b = [100_000, 0, 0, 0];
        dex.caps_b_len = 1;
        dex.caps_a_len = 0;
        let rejected = collect_stack_breakpoints(&dex, &view(), &hop, 1, 10);
        assert!(rejected.as_slice().is_empty());
        assert_eq!(rejected.inverse_rejections, 1);
    }

    #[test]
    fn marginal_reject_does_not_evaluate_profit() {
        let mut dex = dex((1, 2), (2, 1));
        // This mock supplies exact constant-product marginal rates, not a
        // one-tick CLMM secant; keep the test's rejection proof well-defined.
        dex.leg_mechanism = PoolMechanism::ConstantProduct;
        let hop = hops(&dex);
        let prep = prepare_route(&dex, &view(), &hop, Some((0, 1)), 1, 1_000, 0);
        assert_eq!(prep, SegmentPrep::MarginalReject);
        assert_eq!(dex.quotes.load(Ordering::Relaxed), 0);
        let verdict = route_marginal_verdict(&dex, &view(), &hop, Some((0, 1)), 0);
        assert_eq!(verdict, SpreadVerdict::Reject);
        assert!(marginal_reject_is_not_profit(verdict));
        assert!(marginal_reject_is_not_profit(SpreadVerdict::Unknown));
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: dex.loan,
            pool_a: dex.pool_a,
            pool_b: dex.pool_b,
        };
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((0, 1)), 0, &view()),
            SpreadVerdict::Reject
        );
    }

    #[test]
    fn refined_size_stays_inside_the_best_neighbors() {
        let points = [100u64, 300, 400, 500];
        let mut probed = Vec::new();
        let search = search_breakpoints(
            &points,
            |amount| {
                probed.push(amount);
                Ok(amount)
            },
            |amount| {
                let bonus = if (401..500).contains(amount) {
                    10_000i128
                } else {
                    500 - i128::from(amount.abs_diff(250))
                };
                Ok(Objective {
                    key: (bonus, bonus, 0),
                    profitable: bonus > 0,
                })
            },
        )
        .expect("search");
        assert!(search.refined);
        assert!(
            search.amount > 100 && search.amount < 400,
            "{}",
            search.amount
        );
        assert!(probed.iter().all(|amount| !(401..500).contains(amount)));
        assert_eq!(*probed.last().unwrap(), search.amount);
    }

    #[test]
    fn incomplete_curve_still_refines_between_neighboring_breakpoints() {
        // The old gate skipped this search because the curve was not a
        // complete monotone certificate. Neighboring evaluated breakpoints
        // are the refinement bracket by themselves.
        let points = [100u64, 300, 400];
        let mut probes = Vec::new();
        let search = search_breakpoints(
            &points,
            |amount| {
                probes.push(amount);
                Ok(amount)
            },
            |amount| {
                let score = i128::from(1_000 - amount.abs_diff(250));
                Ok(Objective {
                    key: (score, score, 0),
                    profitable: true,
                })
            },
        )
        .unwrap();
        assert!(search.refined);
        assert!(
            search.amount > 100 && search.amount < 400,
            "{}",
            search.amount
        );
        assert_ne!(search.amount, 300);
        let mut interior: Vec<u64> = probes
            .into_iter()
            .filter(|amount| !points.contains(amount))
            .collect();
        // The last call is the admission re-quote, not one of the ternary steps.
        let _admission = interior.pop();
        assert!(!interior.is_empty() && interior.len() <= MAX_TERNARY_STEPS);
        assert!(interior.iter().all(|amount| *amount > 100 && *amount < 400));
    }

    #[test]
    fn endpoint_breakpoint_is_not_refined() {
        let points = [100u64, 500];
        let mut probes = Vec::new();
        let search = search_breakpoints(
            &points,
            |amount| {
                probes.push(amount);
                Ok(amount)
            },
            |amount| {
                let score = i128::from(1_000 - amount.abs_diff(1));
                Ok(Objective {
                    key: (score, score, 0),
                    profitable: true,
                })
            },
        )
        .unwrap();
        assert!(!search.refined);
        assert_eq!(search.amount, 100);
        assert!(probes.iter().all(|amount| points.contains(amount)));
    }

    #[test]
    fn probe_that_lands_on_a_breakpoint_is_clamped_or_rejected() {
        assert_eq!(clamp_off_breakpoints(10, 10, 20, &[10, 20]), None);
        assert_eq!(clamp_off_breakpoints(20, 10, 20, &[10, 20]), None);
        assert_eq!(clamp_off_breakpoints(11, 10, 20, &[10, 11, 20]), Some(12));
        assert_eq!(clamp_off_breakpoints(11, 10, 12, &[10, 11, 12]), None);
        let point = ternary_point(10, 12, 1, TERNARY_DEN);
        assert_eq!(point, Some(11));
        assert_ne!(point, Some(10));
        assert_ne!(point, Some(12));
        // Thirds of a wide interval are strictly ordered and interior.
        let (m1, m2) = (
            ternary_point(0, 300, 1, TERNARY_DEN).unwrap(),
            ternary_point(0, 300, 2, TERNARY_DEN).unwrap(),
        );
        assert_eq!((m1, m2), (100, 200));
        let (best, steps) = refine_open_interval(100, 400, |amount| {
            assert!(amount > 100 && amount < 400);
            // Mimic the caller's clamp_off_breakpoints: a ternary third can
            // land exactly on 300, which is moved one unit down.
            let effective = if amount == 300 { 299 } else { amount };
            Some(Objective {
                key: (i128::from(effective), 0, 0),
                profitable: true,
            })
        });
        let (amount, _) = best.expect("interior probe");
        assert!(amount > 100 && amount < 400);
        assert_ne!(amount, 300);
        assert!(steps <= MAX_TERNARY_STEPS);
    }

    #[test]
    fn ternary_refinement_finds_interior_peak_of_unimodal_objective() {
        // Concave quadratic peaking at 250 inside (100, 400).
        let (best, steps) = refine_open_interval(100, 400, |amount| {
            let d = i128::from(amount) - 250;
            let score = 10_000 - d * d;
            Some(Objective {
                key: (score, score, 0),
                profitable: score > 0,
            })
        });
        let (amount, _) = best.expect("ternary probe");
        assert!(
            amount.abs_diff(250) <= 30,
            "ternary peak {amount} must be near 250"
        );
        assert!(amount > 100 && amount < 400);
        assert!(steps <= MAX_TERNARY_STEPS);
        // Monotone objective: peak sits at the right edge, search must walk
        // right without ever probing the endpoints.
        let (best, _) = refine_open_interval(0, 90, |amount| {
            assert!(amount > 0 && amount < 90);
            Some(Objective {
                key: (i128::from(amount), 0, 0),
                profitable: true,
            })
        });
        let (amount, _) = best.expect("monotone probe");
        assert!((60..90).contains(&amount), "amount={amount}");
    }

    #[test]
    fn golden_refinement_finds_interior_peak_of_unimodal_objective() {
        let (best, steps) = refine_open_interval_golden(100, 400, 16, |amount| {
            let d = i128::from(amount) - 250;
            let score = 10_000 - d * d;
            Some(Objective {
                key: (score, score, 0),
                profitable: score > 0,
            })
        });
        let (amount, _) = best.expect("golden probe");
        assert!(
            amount.abs_diff(250) <= 5,
            "golden peak {amount} must be near 250"
        );
        assert!(amount > 100 && amount < 400);
        assert!(steps <= 16);
    }

    #[test]
    fn golden_refinement_probes_remaining_interior_point_when_cuts_coincide() {
        // Span (0,3): both golden cuts land on 1; the peak at 2 must still
        // be probed instead of exiting after evaluating 1.
        let (best, steps) = refine_open_interval_golden(0, 3, 12, |amount| {
            let score = if amount == 2 { 100 } else { 1 };
            Some(Objective {
                key: (score, score, 0),
                profitable: true,
            })
        });
        let (amount, _) = best.expect("tiny-span probe");
        assert_eq!(amount, 2);
        assert_eq!(steps, 2);
    }

    #[test]
    fn golden_refinement_does_not_abort_on_infeasible_probe() {
        // Left cut infeasible (None); the right side / midpoint must still
        // be probed, and the feasible best must be returned.
        let (best, steps) = refine_open_interval_golden(100, 400, 16, |amount| {
            if amount < 250 {
                return None;
            }
            let d = i128::from(amount) - 300;
            let score = 10_000 - d * d;
            Some(Objective {
                key: (score, score, 0),
                profitable: score > 0,
            })
        });
        let (amount, _) = best.expect("feasible probe must survive a None cut");
        assert!(amount >= 250, "amount={amount}");
        assert!(steps <= 16);
    }

    fn route_refines_between_real_breakpoints(
        mechanism: PoolMechanism,
        curve_complete: Option<bool>,
    ) -> u64 {
        let mut dex = dex((3, 1), (1, 1));
        dex.leg_mechanism = mechanism;
        dex.curve_complete = curve_complete;
        dex.peak_at = Some(250);
        dex.caps_a = [100, 300, 400, 0];
        dex.caps_a_len = 3;
        let hop = hops(&dex);
        let snapshot = view();
        let mut reported = [0u128; 4];
        let count =
            dex.swap_boundary_capacities(&dex.pool_a, &snapshot, SwapForY::X_TO_Y, &mut reported);
        assert!(count >= 2, "the leg must expose real breakpoints");
        assert!(
            dex.analytic_curve_profile(&dex.pool_a, &snapshot, SwapForY::X_TO_Y)
                .is_none_or(|profile| !profile.complete),
            "this route must not depend on a complete analytical curve"
        );
        let prep = prepare_route(&dex, &snapshot, &hop, Some((0, 1)), 1, 10_000, 0);
        let SegmentPrep::Ready(stack) = prep else {
            panic!("real breakpoints must be ready, got {prep:?}");
        };
        assert!(stack.len >= 2);
        let flash = ZeroFeeFlash { mint: dex.loan };
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: dex.loan,
            pool_a: dex.pool_a,
            pool_b: dex.pool_b,
        };
        let costs = ExternalCosts {
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let mut probes = Vec::new();
        let search = search_breakpoints(
            stack.as_slice(),
            |amount| {
                probes.push(amount);
                evaluate_loop(&loop_def, &flash, &dex, &snapshot, amount, &costs)
            },
            |plan| {
                let tip = crate::evaluation::dynamic_tip_lamports(
                    plan.gross_profit_raw,
                    2_500,
                    Some((1, 1)),
                    1_000,
                )?;
                let net = plan.net_profit_raw.saturating_sub(i128::from(tip));
                Ok(Objective {
                    key: (net, net, 0),
                    profitable: net > 0,
                })
            },
        )
        .expect("exact-quote refinement");
        assert!(search.refined, "refinement must leave the best breakpoint");
        assert!(
            search.amount > 100 && search.amount < 400,
            "chosen {} must stay strictly between the neighboring breakpoints",
            search.amount
        );
        assert_ne!(search.amount, 300);
        let mut interior: Vec<u64> = probes
            .iter()
            .copied()
            .filter(|amount| !stack.as_slice().contains(amount))
            .collect();
        let _admission = interior.pop();
        assert!(!interior.is_empty() && interior.len() <= MAX_TERNARY_STEPS);
        assert!(interior
            .iter()
            .all(|amount| *amount > 100 && *amount < 400 && *amount != 300));
        search.amount
    }

    #[test]
    fn clmm_route_refines_between_real_breakpoints_without_a_complete_curve() {
        let amount = route_refines_between_real_breakpoints(PoolMechanism::ConcentratedTick, None);
        assert!(amount > 100 && amount < 400);
    }

    #[test]
    fn dlmm_route_refines_between_real_breakpoints_when_curve_is_incomplete() {
        let amount =
            route_refines_between_real_breakpoints(PoolMechanism::SingleBinLadder, Some(false));
        assert!(amount > 100 && amount < 400);
    }

    #[test]
    fn discrete_ladder_fallback_is_not_used_for_ticks() {
        assert!(discrete_ladder_fallback(PoolMechanism::SingleBinLadder, 0));
        assert!(!discrete_ladder_fallback(PoolMechanism::SingleBinLadder, 2));
        assert!(!discrete_ladder_fallback(
            PoolMechanism::ConcentratedTick,
            0
        ));
        assert!(!discrete_ladder_fallback(PoolMechanism::ConstantProduct, 0));
    }

    #[test]
    fn two_hop_segment_path_requotes_and_uses_existing_tip_score() {
        let mut dex = dex((3, 1), (1, 1));
        dex.curve_complete = Some(true);
        dex.caps_a = [100, 300, 400, 500];
        dex.caps_a_len = 4;
        let hop = hops(&dex);
        let view = view();
        let prep = prepare_route(&dex, &view, &hop, Some((0, 1)), 1, 10_000, 0);
        let SegmentPrep::Ready(stack) = prep else {
            panic!("expected breakpoints, got {prep:?}");
        };
        assert_eq!(stack.as_slice(), &[100, 300, 400, 500]);
        let flash = ZeroFeeFlash { mint: dex.loan };
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: dex.loan,
            pool_a: dex.pool_a,
            pool_b: dex.pool_b,
        };
        let costs = ExternalCosts {
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            raw_per_lamport: Some((1, 1)),
        };
        let search = search_breakpoints(
            stack.as_slice(),
            |amount| evaluate_loop(&loop_def, &flash, &dex, &view, amount, &costs),
            |plan| {
                let tip = crate::evaluation::dynamic_tip_lamports(
                    plan.gross_profit_raw,
                    2_500,
                    Some((1, 1)),
                    1_000,
                )?;
                let net = plan.net_profit_raw.saturating_sub(i128::from(tip));
                Ok(Objective {
                    key: (net, net, 0),
                    profitable: net > 0,
                })
            },
        )
        .expect("sized");
        let admission =
            evaluate_loop(&loop_def, &flash, &dex, &view, search.amount, &costs).unwrap();
        assert_eq!(admission.loan_amount, search.amount);
        assert_eq!(admission.leg_a.consumed_input, search.amount);
    }

    #[test]
    fn interval_samples_hit_quartiles_and_stay_inside_knots() {
        let samples = interval_interior_samples(100, 500, &[300], 3, 48);
        assert_eq!(samples, vec![150, 200, 250, 350, 400, 450]);
        assert!(samples.iter().all(|amount| *amount > 100 && *amount < 500));
        assert!(!samples.contains(&300));
    }

    #[test]
    fn interval_samples_respect_the_global_cap() {
        let samples = interval_interior_samples(1, 10_000, &[100, 200, 300, 400], 3, 4);
        assert_eq!(samples.len(), 4);
        assert!(samples.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn interval_samples_add_geometric_probe_on_wide_intervals_only() {
        // [1, 10_000] is >=8x wide: linear quarters are 2500/5000/7500-ish
        // (offsets from width 9999), and the log-spaced probe lands at
        // isqrt(1 * 10_000) = 100, near the small end linear probes miss.
        let samples = interval_interior_samples(1, 10_000, &[], 3, 48);
        assert!(
            samples.contains(&100),
            "geometric probe missing: {samples:?}"
        );
        assert!(samples.iter().all(|a| *a > 1 && *a < 10_000));
        // Narrow intervals keep the exact historical quartile set.
        assert_eq!(
            interval_interior_samples(100, 500, &[300], 3, 48),
            vec![150, 200, 250, 350, 400, 450]
        );
    }

    #[test]
    fn breakpoint_search_golden_refinement_respects_eval_budget() {
        // Production path (search_breakpoints_with_completeness) now refines
        // with golden section: total eval calls must stay within
        // breakpoints + MAX_TERNARY_STEPS refinement probes + 1 admission
        // re-quote, and the winner must beat every evaluated breakpoint.
        let points = [100u64, 400, 700, 1000];
        let mut calls = 0usize;
        let score = |amount: u64| -> i128 {
            let d = i128::from(amount) - 550;
            100_000 - d * d
        };
        let search = search_breakpoints_with_completeness(
            &points,
            true,
            |amount| {
                calls += 1;
                Ok::<u64, ArbError>(amount)
            },
            |amount| {
                let s = score(*amount);
                Ok(Objective {
                    key: (s, s, 0),
                    profitable: s > 0,
                })
            },
        )
        .expect("breakpoint search");
        assert!(
            calls <= points.len() + MAX_TERNARY_STEPS + 1,
            "golden refinement exceeded budget: calls={calls}"
        );
        assert!(
            search.amount > 400 && search.amount < 700,
            "winner must refine inside the winning interval, got {}",
            search.amount
        );
        assert!(search.refined, "interior peak must be found by refinement");
    }

    #[test]
    fn breakpoint_neighbors_stay_inside_bounds() {
        assert_eq!(
            breakpoint_neighbor_amounts(100, 100, 200),
            [None, Some(101)]
        );
        assert_eq!(
            breakpoint_neighbor_amounts(200, 100, 200),
            [Some(199), None]
        );
        assert_eq!(
            breakpoint_neighbor_amounts(150, 100, 200),
            [Some(149), Some(151)]
        );
    }
}
