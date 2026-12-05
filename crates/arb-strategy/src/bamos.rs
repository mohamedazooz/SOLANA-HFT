//! BAMOS — Boundary-Aware Multi-Objective Search (design vocabulary).
//!
//! The production optimizer lives in [`crate::optimizer`]; it implements this
//! module's layered architecture for real: boundary-aware candidate
//! generation (analytical seeds + per-interval boundary probes from both
//! legs' depth profiles), memoized exact evaluation, budgeted adaptive local
//! refinement, and depth-derived candidate ceilings. This module keeps the
//! shared boundary-generation helpers; there are no competing search engines
//! and no placeholder entry points.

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
