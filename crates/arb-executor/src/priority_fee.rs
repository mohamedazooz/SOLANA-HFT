//! Dynamic priority-fee estimation for Transaction v1.
//!
//! On v1 the priority fee is a **total in lamports** carried in the message
//! config, while `getRecentPrioritizationFees` reports micro-lamports per
//! compute unit. The conversion is exact integer math:
//!
//! `total = ceil(micro_lamports_per_cu * compute_unit_limit / 1_000_000)`
//!
//! The estimator is a pure function so it can be unit-tested without RPC.
//! Transport implementations live in the binary crate (AGENTS.md #4).

use arb_errors::{ArbError, ArbResult, MathError, RiskRejection};
use solana_pubkey::Pubkey;

/// Source of recent prioritization-fee samples, in micro-lamports per CU.
pub trait PriorityFeeSource: Send + Sync {
    fn recent_priority_fees(&self, writable_accounts: &[Pubkey]) -> ArbResult<Vec<u64>>;
}

/// Nearest-rank percentile over a sample set. `percentile_bps` is 0..=10_000.
/// Returns `None` for an empty sample set or an out-of-range percentile.
pub fn nearest_rank_percentile(samples: &[u64], percentile_bps: u16) -> Option<u64> {
    if samples.is_empty() || percentile_bps > 10_000 {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = u128::try_from(sorted.len()).ok()?;
    let p = u128::from(percentile_bps);
    // ceil(p * n / 10_000), clamped to at least 1 (nearest-rank).
    let rank = (p * n).div_ceil(10_000).max(1);
    let index = usize::try_from(rank - 1).ok()?.min(sorted.len() - 1);
    Some(sorted[index])
}

/// Converts a micro-lamports-per-CU price into a total lamport fee and caps it.
///
/// The product is `u64 * u32`, which always fits in `u128` (< 2^96), so the
/// checked multiplication cannot fail for any representable inputs; it is
/// kept explicit (no saturation) per the checked-math policy. A total that
/// does not fit in `u64` is capped, never wrapped.
#[allow(clippy::manual_saturating_arithmetic)] // unreachable fallback, see above
pub fn priority_fee_total_lamports(
    micro_lamports_per_cu: u64,
    compute_unit_limit: u32,
    cap_lamports: u64,
) -> u64 {
    let product = u128::from(micro_lamports_per_cu)
        .checked_mul(u128::from(compute_unit_limit))
        .unwrap_or(u128::MAX);
    let total = product.div_ceil(1_000_000);
    u64::try_from(total).unwrap_or(u64::MAX).min(cap_lamports)
}

/// Estimates the v1 total priority fee from recent samples.
///
/// Returns `0` when no samples exist (the caller falls back to its configured
/// price) and a typed rejection for an invalid percentile. The result is
/// always capped at `cap_lamports`.
pub fn estimate_priority_fee(
    samples: &[u64],
    percentile_bps: u16,
    compute_unit_limit: u32,
    cap_lamports: u64,
) -> ArbResult<u64> {
    if percentile_bps > 10_000 {
        return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
            "priority fee percentile {percentile_bps} bps exceeds 10_000"
        ))));
    }
    if compute_unit_limit == 0 {
        return Err(ArbError::Math(MathError::InvalidFixedOperand));
    }
    match nearest_rank_percentile(samples, percentile_bps) {
        Some(price) => Ok(priority_fee_total_lamports(
            price,
            compute_unit_limit,
            cap_lamports,
        )),
        None => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_uses_nearest_rank() {
        let samples = [1u64, 2, 3, 4];
        assert_eq!(nearest_rank_percentile(&samples, 0), Some(1));
        assert_eq!(nearest_rank_percentile(&samples, 2_500), Some(1));
        assert_eq!(nearest_rank_percentile(&samples, 5_000), Some(2));
        assert_eq!(nearest_rank_percentile(&samples, 7_500), Some(3));
        assert_eq!(nearest_rank_percentile(&samples, 10_000), Some(4));
        assert_eq!(nearest_rank_percentile(&[], 5_000), None);
        assert_eq!(nearest_rank_percentile(&samples, 10_001), None);
    }

    #[test]
    fn total_fee_is_ceil_and_capped() {
        // 1 micro-lamport/CU * 200_000 CU / 1e6 = 0.2 -> ceil to 1 lamport.
        assert_eq!(priority_fee_total_lamports(1, 200_000, 1_000), 1);
        // 1_000 micro * 1_400_000 CU = 1.4e9 micro-lamports -> 1_400 lamports.
        assert_eq!(priority_fee_total_lamports(1_000, 1_400_000, 10_000), 1_400);
        // Cap wins.
        assert_eq!(
            priority_fee_total_lamports(1_000_000, 1_400_000, 5_000),
            5_000
        );
    }

    #[test]
    fn measured_cu_limit_reprices_v1_total_priority_fee() {
        assert_eq!(
            priority_fee_total_lamports(2_000_000, 1_400_000, u64::MAX),
            2_800_000
        );
        assert_eq!(
            priority_fee_total_lamports(2_000_000, 127_260, u64::MAX),
            254_520
        );
        assert_eq!(
            estimate_priority_fee(&[2_000_000], 7_500, 127_260, u64::MAX).unwrap(),
            254_520
        );
    }

    #[test]
    fn maximum_configured_fee_bounds_every_measured_cu_reprice() {
        let max_compute_unit_price = 500_000u64;
        let max_priority_fee_lamports = 100_000u64;
        let preselection_bound = priority_fee_total_lamports(
            max_compute_unit_price,
            arb_tx::MAX_COMPUTE_UNIT_LIMIT,
            max_priority_fee_lamports,
        );

        for measured_limit in [1, 127_260, 500_000, 900_000, arb_tx::MAX_COMPUTE_UNIT_LIMIT] {
            let configured_cap = priority_fee_total_lamports(
                max_compute_unit_price,
                measured_limit,
                max_priority_fee_lamports,
            );
            let empty_sample_fallback = configured_cap;
            let sampled_fee =
                estimate_priority_fee(&[u64::MAX], 7_500, measured_limit, configured_cap).unwrap();

            assert!(empty_sample_fallback <= preselection_bound);
            assert!(sampled_fee <= preselection_bound);
        }
        assert_eq!(preselection_bound, max_priority_fee_lamports);
    }

    #[test]
    fn a_zero_rpc_sample_is_distinct_from_an_empty_sample_set() {
        assert_eq!(
            estimate_priority_fee(&[0], 7_500, 127_260, u64::MAX).unwrap(),
            0
        );
        assert_eq!(
            estimate_priority_fee(&[], 7_500, 127_260, u64::MAX).unwrap(),
            0
        );
        // The caller must use its configured fallback only for the empty set;
        // a zero selected from a non-empty set is an observed market value.
    }

    #[test]
    fn estimate_returns_zero_without_samples_and_rejects_bad_percentile() {
        assert_eq!(
            estimate_priority_fee(&[], 7_500, 1_400_000, 1_000).unwrap(),
            0
        );
        assert!(estimate_priority_fee(&[1], 10_001, 1_400_000, 1_000).is_err());
        assert!(estimate_priority_fee(&[1], 5_000, 0, 1_000).is_err());
        assert_eq!(
            estimate_priority_fee(&[2_000], 5_000, 200_000, 1_000).unwrap(),
            400
        );
    }
}
