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

#[cfg(test)]
mod tests {
    use super::clamp_tip_to_floor;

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
}
