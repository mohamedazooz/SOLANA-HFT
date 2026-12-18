//! Market tip-floor clamping for Jito bundle tips.
//!
//! Pure and transport-free. The binary polls `bundles.jito.wtf/api/v1/bundles/tip_floor`
//! (cached) and exposes the selected percentile in lamports via [`TipFloorSource`].

use arb_errors::ArbResult;
use arb_tx::MIN_BUNDLE_TIP_LAMPORTS;

/// Transport interface for reading the live Jito market tip floor in lamports.
pub trait TipFloorSource: Send + Sync {
    /// Returns the cached market tip floor in lamports, or `None` when
    /// unavailable (e.g. offline/shadow or initial fetch failure).
    fn tip_floor_lamports(&self) -> ArbResult<Option<u64>>;
}

/// Clamps a profit-share tip to `clamp(market_floor, 1_000, min(max_tip, profit_share))`.
///
/// A zero `profit_share_tip` or a `max_tip_lamports` below the 1,000-lamport
/// Jito protocol minimum returns `0` (tipping disabled). When `market_floor`
/// is `Some(floor)`, the tip is raised to `floor` only up to the smaller of
/// `max_tip_lamports` and `profit_share_tip` so an opportunity never over-tips
/// past its own profit-share budget.
pub fn clamp_tip_to_floor(
    profit_share_tip: u64,
    market_floor_lamports: Option<u64>,
    max_tip_lamports: u64,
) -> u64 {
    if profit_share_tip == 0 || max_tip_lamports < MIN_BUNDLE_TIP_LAMPORTS {
        return 0;
    }
    let ceiling = max_tip_lamports.min(profit_share_tip);
    if ceiling < MIN_BUNDLE_TIP_LAMPORTS {
        return 0;
    }
    let floored = match market_floor_lamports {
        Some(floor) => profit_share_tip.max(floor),
        None => profit_share_tip,
    };
    floored.clamp(MIN_BUNDLE_TIP_LAMPORTS, ceiling)
}

/// Splits a direct `sendTransaction` fee budget 70/30 between priority fee and
/// Jito tip using pure integer arithmetic (`docs/15-execution-best-practices.md` §3).
///
/// When `tip_lamports == 0` or `max_tip_lamports < MIN_BUNDLE_TIP_LAMPORTS`,
/// tipping is disabled and the priority fee is returned unchanged (capped).
pub fn split_send_transaction_fee_tip(
    priority_fee_lamports: u64,
    tip_lamports: u64,
    max_priority_fee_lamports: u64,
    max_tip_lamports: u64,
) -> (u64, u64) {
    if tip_lamports == 0 || max_tip_lamports < MIN_BUNDLE_TIP_LAMPORTS {
        return (priority_fee_lamports.min(max_priority_fee_lamports), 0);
    }
    let total = u128::from(priority_fee_lamports).saturating_add(u128::from(tip_lamports));
    let priority_fee = u64::try_from((total * 70) / 100)
        .unwrap_or(u64::MAX)
        .min(max_priority_fee_lamports);
    let mut tip = u64::try_from(total.saturating_sub(u128::from(priority_fee)))
        .unwrap_or(u64::MAX)
        .min(max_tip_lamports);
    if tip > 0 {
        tip = tip.max(MIN_BUNDLE_TIP_LAMPORTS).min(max_tip_lamports);
    }
    (priority_fee, tip)
}

#[cfg(test)]
mod tests {
    use super::{clamp_tip_to_floor, split_send_transaction_fee_tip};

    #[test]
    fn clamp_respects_protocol_minimum_and_profit_ceiling() {
        assert_eq!(clamp_tip_to_floor(0, Some(5_000), 100_000), 0);
        assert_eq!(clamp_tip_to_floor(5_000, Some(10_000), 999), 0);
        assert_eq!(clamp_tip_to_floor(500, None, 100_000), 0);
        assert_eq!(clamp_tip_to_floor(2_000, None, 100_000), 2_000);
        assert_eq!(clamp_tip_to_floor(2_000, Some(10_000), 100_000), 2_000);
        assert_eq!(clamp_tip_to_floor(20_000, Some(10_000), 100_000), 20_000);
        assert_eq!(clamp_tip_to_floor(20_000, Some(10_000), 15_000), 15_000);
    }

    #[test]
    fn send_transaction_split_allocates_70_30_with_integer_caps() {
        assert_eq!(
            split_send_transaction_fee_tip(7_000, 3_000, 100_000, 100_000),
            (7_000, 3_000)
        );
        assert_eq!(
            split_send_transaction_fee_tip(9_000, 1_000, 100_000, 100_000),
            (7_000, 3_000)
        );
        // Zero tip leaves priority fee intact (capped).
        assert_eq!(
            split_send_transaction_fee_tip(15_000, 0, 10_000, 100_000),
            (10_000, 0)
        );
        // Tip respects MIN_BUNDLE_TIP_LAMPORTS floor when total is small.
        assert_eq!(
            split_send_transaction_fee_tip(1_000, 1_000, 100_000, 100_000),
            (1_400, 1_000)
        );
    }
}
