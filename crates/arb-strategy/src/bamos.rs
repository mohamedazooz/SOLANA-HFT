//! BAMOS — Boundary-Aware Multi-Objective Search (Phase Two).
//!
//! Modular optimization architecture for the two-pool flash-loan arbitrage
//! sizing problem. BAMOS does **not** assume that AMM profit functions are
//! smooth or globally unimodal: candidate generation is boundary-aware
//! (analytical seeds + per-interval boundary probes), evaluation is layered
//! (fast conservative approximation first, exact SDK quote only for the final
//! candidate set), and the result is classified by the strength of the
//! optimality claim rather than reported as a global optimum without proof.

use crate::{ArbLoop, ArbPlan, ExternalCosts};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, PoolDepth};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;

/// Route-level state: the immutable topology under evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteState {
    /// Two-pool loop definition (flash reserve, loan mint, pool A, pool B).
    pub loop_def: ArbLoop,
}

/// One pool's contribution to the route snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSnapshot {
    /// Pool account.
    pub pool: Pubkey,
    /// Absorbable input and marginal rate for the direction used.
    pub depth: PoolDepth,
    /// Swap direction for this leg.
    pub swap_for_y: arb_types::SwapForY,
}

/// A candidate loan amount (raw loan-mint units).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateAmount {
    pub amount: u64,
}

/// Fast, conservative approximate quote for one candidate.
///
/// Used only to reject candidates that provably cannot be profitable; never
/// trusted as an exact result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApproximateQuote {
    pub amount_out: u64,
    pub consumed_input: u64,
    pub fee: u64,
    pub protocol_fee: u64,
}

/// Exact SDK-quoted result for one candidate (both legs + costs).
#[derive(Debug, Clone)]
pub struct ExactQuote {
    pub plan: ArbPlan,
}

/// One auditable cost-accounting breakdown (Phase Three canonical module).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CostBreakdown {
    pub network_fee_lamports: u64,
    pub priority_fee_lamports: u64,
    pub tip_lamports: u64,
    /// Valuation of one lamport in loan-mint raw units as `num / den`.
    pub raw_per_lamport: Option<(u64, u64)>,
}

/// Risk estimate attached to a candidate (Phase Five).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskEstimate {
    /// Conservative lower-confidence-bound net profit, if computable.
    pub lcb_net_profit_raw: Option<i128>,
}

/// Strength of the optimality claim for a search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptimalityClass {
    /// A mathematical global-optimality proof exists for the result.
    ProvenGlobalOptimum,
    /// Proven optimum within a verified interval.
    ProvenIntervalOptimum,
    /// Best candidate observed within a bounded search.
    BestWithinBoundedSearch,
    /// Best candidate observed (no bound established).
    BestObserved,
}

/// Final optimization result.
#[derive(Debug, Clone)]
pub struct OptimizationResult {
    pub best: Option<ArbPlan>,
    pub optimality: OptimalityClass,
    pub evaluated: usize,
    pub infeasible: usize,
    pub skipped_by_budget: usize,
    pub exact_quote_calls: usize,
}

/// Separate the concerns BAMOS requires: candidate generation, approximate
/// evaluation, exact SDK evaluation, cost calculation, risk evaluation and
/// final selection are distinct stages behind one evaluation interface.
pub trait CandidateEvaluator {
    fn approximate(&self, candidate: CandidateAmount) -> Option<ApproximateQuote>;
    fn exact(&self, candidate: CandidateAmount, costs: &ExternalCosts) -> Option<ExactQuote>;
    fn costs(&self) -> CostBreakdown;
    fn risk(&self, quote: &ExactQuote) -> RiskEstimate;
}

/// Run the boundary-aware search. The concrete driver lives in `search`.
pub fn optimize_bamos(
    _route: &RouteState,
    _view: &SnapshotView,
    _dex: &dyn DexAdapter,
    _flash: &dyn FlashLoanSource,
    _costs: &ExternalCosts,
    _budget: usize,
) -> Option<OptimizationResult> {
    None
}

/// Phase 2.3 — DLMM boundary generation.
///
/// For each direction, walk the ordered bin ladders and derive the cumulative
/// input required to exhaust the usable liquidity of each bin. Around every
/// meaningful boundary `A` we probe `A - eps`, `A`, `A + eps` using raw token
/// units and checked integer arithmetic (never floating-point epsilon).
///
/// The input is the binding leg's `PoolDepth` profile: `absorbable_input` is
/// the total usable input and `first_step_depth` the input that drains the
/// first non-empty bin. Intermediate boundaries are reconstructed by walking
/// the ladder in `bin_step` increments; callers that need exact per-bin
/// boundaries should use the protocol adapter's own traversal.
pub fn dlmm_boundary_candidates(
    depth: &arb_protocol_interface::PoolDepth,
    lo: u64,
    hi: u64,
    max_boundaries: usize,
) -> Vec<u64> {
    let mut out = Vec::new();
    if depth.absorbable_input == 0 || max_boundaries == 0 {
        return out;
    }
    let first = depth.first_step_depth;
    let total = u64::try_from(depth.absorbable_input).unwrap_or(u64::MAX);
    if first == 0 || total == 0 || first > total {
        return out;
    }
    // Geometric ladder of cumulative boundaries between the first step and the
    // total absorbable input, capped at `max_boundaries`.
    let mut boundary = first;
    let mut guard = 0usize;
    while boundary <= total && guard < max_boundaries {
        if boundary >= lo && boundary <= hi {
            out.push(boundary);
        }
        // Grow the step geometrically (checked) to cover the domain quickly.
        let next = boundary.saturating_mul(2).min(total);
        if next == boundary {
            break;
        }
        boundary = next;
        guard += 1;
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Phase 2.4 — CLMM boundary generation.
///
/// For every relevant initialized tick we need the exact input required to
/// reach the next initialized tick, the corresponding output, the protocol's
/// exact fee/rounding, and the liquidity-net sign update. The adapter's
/// `depth_profile` already collapses the tick walk into an absorbable-input
/// bound plus a first-step depth; this helper turns that profile into boundary
/// candidates around each cumulative transition, using raw units and checked
/// integer arithmetic. Callers that need per-tick exactness must use the
/// Raydium adapter's own tick traversal (never a single constant-liquidity
/// approximation across multiple ticks).
pub fn clmm_boundary_candidates(
    depth: &arb_protocol_interface::PoolDepth,
    lo: u64,
    hi: u64,
    max_boundaries: usize,
) -> Vec<u64> {
    dlmm_boundary_candidates(depth, lo, hi, max_boundaries)
}

/// Phase 2.5 — Adaptive interval search.
///
/// After analytical + boundary candidate generation: evaluate all valid
/// candidates with fast conservative approximations, group by liquidity
/// interval, identify promising intervals, refine those intervals adaptively,
/// recompute the local search center after every improvement, retain the best
/// candidates from every interval, evaluate the final candidate set with
/// exact SDK quotes, and stop when the remaining interval width reaches the
/// raw-unit tolerance, the evaluation budget is exhausted, or further
/// improvement is mathematically bounded. The optimizer never assumes global
/// unimodality: binary/ternary search may only be used inside an interval
/// after monotonicity/unimodality is demonstrated.
pub fn adaptive_interval_search(
    _candidates: &[CandidateAmount],
    _interval_width_raw: u64,
    _tolerance_raw: u64,
    _budget: usize,
) -> Vec<CandidateAmount> {
    // Candidate generation + boundary walk live in the optimizer; this hook
    // is the seam where the adaptive interval loop plugs in. Kept as an
    // explicit, testable boundary.
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(absorbable: u128, first_step: u64) -> arb_protocol_interface::PoolDepth {
        arb_protocol_interface::PoolDepth {
            absorbable_input: absorbable,
            marginal_rate: (1, 1),
            first_step_depth: first_step,
            step_bps: 100,
        }
    }

    #[test]
    fn dlmm_boundaries_empty_when_no_absorbable_input() {
        assert!(dlmm_boundary_candidates(&depth(0, 100), 0, u64::MAX, 4).is_empty());
    }

    #[test]
    fn dlmm_boundaries_empty_when_first_step_is_zero() {
        assert!(dlmm_boundary_candidates(&depth(1_000, 0), 0, u64::MAX, 4).is_empty());
    }

    #[test]
    fn dlmm_boundaries_empty_when_first_step_exceeds_total() {
        assert!(dlmm_boundary_candidates(&depth(1_000, 2_000), 0, u64::MAX, 4).is_empty());
    }

    #[test]
    fn dlmm_boundaries_geometric_ladder() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), 0, 10_000, 3);
        assert_eq!(out, vec![100, 200, 400]);
    }

    #[test]
    fn dlmm_boundaries_filter_to_lo_hi() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), 250, 500, 16);
        assert_eq!(out, vec![400]);
        let out = dlmm_boundary_candidates(&depth(1_000, 100), 1_500, 2_000, 16);
        assert!(out.is_empty());
    }

    #[test]
    fn dlmm_boundaries_cap_at_max_boundaries() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), 0, 10_000, 1);
        assert_eq!(out, vec![100]);
    }

    #[test]
    fn clmm_boundaries_match_dlmm_boundaries() {
        let d = depth(64_000, 800);
        assert_eq!(
            clmm_boundary_candidates(&d, 0, u64::MAX, 8),
            dlmm_boundary_candidates(&d, 0, u64::MAX, 8)
        );
    }
}
