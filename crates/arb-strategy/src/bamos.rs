//! BAMOS — Boundary-Aware Multi-Objective Search (design vocabulary).
//!
//! The production optimizer lives in [`crate::optimizer`]; it implements this
//! module's layered architecture for real: boundary-aware candidate
//! generation (analytical seeds + per-interval boundary probes from both
//! legs' depth profiles), memoized exact evaluation, budgeted adaptive local
//! refinement, and depth-derived candidate ceilings. This module keeps the
//! shared boundary-generation helpers; there are no competing search engines
//! and no placeholder entry points.
//!
//! Real swap-direction capacities replace the geometric ladder. The ladder
//! remains only as a discrete-bin fallback when the caller passes an empty
//! capacity slice.

use arb_protocol_interface::PoolDepth;

/// Keep real cumulative capacities that fit the loan window.
///
/// An empty `real_capacities` slice means the adapter reported no interior
/// breakpoint. A non-empty slice suppresses the geometric ladder even when
/// every value falls outside `[lo, hi]`.
fn real_capacity_candidates(
    real_capacities: &[u128],
    lo: u64,
    hi: u64,
    max_boundaries: usize,
) -> Vec<u64> {
    let mut out = Vec::new();
    if max_boundaries == 0 {
        return out;
    }
    for capacity in real_capacities {
        let Ok(amount) = u64::try_from(*capacity) else {
            continue;
        };
        if amount > 0 && amount >= lo && amount <= hi {
            out.push(amount);
        }
    }
    out.sort_unstable();
    out.dedup();
    if out.len() > max_boundaries {
        out.truncate(max_boundaries);
    }
    out
}

/// Phase 2.3 — DLMM boundary generation.
///
/// When `real_capacities` is non-empty, those cumulative inputs are the
/// candidate set. The geometric doubling of `first_step_depth` runs only for
/// a PoolDepth-only discrete ladder whose adapter reported no real boundary.
pub fn dlmm_boundary_candidates(
    depth: &PoolDepth,
    real_capacities: &[u128],
    lo: u64,
    hi: u64,
    max_boundaries: usize,
) -> Vec<u64> {
    if !real_capacities.is_empty() {
        return real_capacity_candidates(real_capacities, lo, hi, max_boundaries);
    }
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
    // total absorbable input, capped at `max_boundaries`. This is a discrete
    // ladder fallback, not a tick model.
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
/// Initialized-tick capacities come from the Raydium walk. This helper does
/// not invent a geometric tick ladder when that walk returns no capacities.
pub fn clmm_boundary_candidates(
    _depth: &PoolDepth,
    real_capacities: &[u128],
    lo: u64,
    hi: u64,
    max_boundaries: usize,
) -> Vec<u64> {
    if real_capacities.is_empty() {
        return Vec::new();
    }
    real_capacity_candidates(real_capacities, lo, hi, max_boundaries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(absorbable: u128, first_step: u64) -> PoolDepth {
        PoolDepth {
            absorbable_input: absorbable,
            marginal_rate: (1, 1),
            first_step_depth: first_step,
            step_bps: 100,
        }
    }

    #[test]
    fn dlmm_boundaries_empty_when_no_absorbable_input() {
        assert!(dlmm_boundary_candidates(&depth(0, 100), &[], 0, u64::MAX, 4).is_empty());
    }

    #[test]
    fn dlmm_boundaries_empty_when_first_step_is_zero() {
        assert!(dlmm_boundary_candidates(&depth(1_000, 0), &[], 0, u64::MAX, 4).is_empty());
    }

    #[test]
    fn dlmm_boundaries_empty_when_first_step_exceeds_total() {
        assert!(dlmm_boundary_candidates(&depth(1_000, 2_000), &[], 0, u64::MAX, 4).is_empty());
    }

    #[test]
    fn dlmm_boundaries_geometric_ladder_only_without_real_capacities() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), &[], 0, 10_000, 3);
        assert_eq!(out, vec![100, 200, 400]);
    }

    #[test]
    fn real_capacities_replace_the_geometric_ladder() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), &[30, 90, 140], 0, 10_000, 4);
        assert_eq!(out, vec![30, 90, 140]);
        let outside = dlmm_boundary_candidates(&depth(1_000, 100), &[5_000], 0, 100, 4);
        assert!(outside.is_empty());
    }

    #[test]
    fn dlmm_boundaries_filter_to_lo_hi() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), &[], 250, 500, 16);
        assert_eq!(out, vec![400]);
        let out = dlmm_boundary_candidates(&depth(1_000, 100), &[], 1_500, 2_000, 16);
        assert!(out.is_empty());
    }

    #[test]
    fn dlmm_boundaries_cap_at_max_boundaries() {
        let out = dlmm_boundary_candidates(&depth(1_000, 100), &[], 0, 10_000, 1);
        assert_eq!(out, vec![100]);
    }

    #[test]
    fn clmm_does_not_invent_geometric_ticks() {
        let d = depth(64_000, 800);
        assert!(clmm_boundary_candidates(&d, &[], 0, u64::MAX, 8).is_empty());
        assert_eq!(
            clmm_boundary_candidates(&d, &[800, 1_600, 3_200], 0, u64::MAX, 8),
            vec![800, 1_600, 3_200]
        );
    }
}
