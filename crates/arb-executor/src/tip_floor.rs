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

    /// Full percentile snapshot. The default projects the single floor onto
    /// every percentile so existing sources keep working unchanged.
    fn tip_floor_snapshot(&self) -> ArbResult<Option<TipFloorSnapshot>> {
        Ok(self.tip_floor_lamports()?.map(|floor| TipFloorSnapshot {
            p50_lamports: floor,
            p75_lamports: floor,
            p90_lamports: floor,
            p95_lamports: floor,
            ..TipFloorSnapshot::default()
        }))
    }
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

/// Cached Jito tip-floor observation set (all values in lamports).
///
/// Jito publishes landed-tip percentiles and an EMA. Keeping every percentile
/// lets the strategy choose p75 as the competitive baseline and reserve p95 for
/// explicitly configured aggressive windows instead of collapsing to one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TipFloorSnapshot {
    /// Jito landed-tip p50 percentile, in lamports.
    pub p50_lamports: u64,
    /// Jito landed-tip p75 percentile, in lamports.
    pub p75_lamports: u64,
    /// Jito landed-tip p90 percentile, in lamports (0 when the provider
    /// does not publish it; selection then falls back to p75).
    pub p90_lamports: u64,
    /// Jito landed-tip p95 percentile, in lamports.
    pub p95_lamports: u64,
    /// Jito's published EMA of the landed p50 tip.
    pub ema_p50_lamports: u64,
    /// Wall-clock time at which the snapshot was fetched.
    pub fetched_at_ms: u64,
    /// Maximum accepted age in milliseconds (`0` disables staleness).
    pub ttl_ms: u64,
    /// Whether a Jito leader is expected in the target window.
    /// `None` means unknown and never rejects on its own.
    pub leader_available: Option<bool>,
}

impl TipFloorSnapshot {
    /// Conservative step-function percentile over the published points:
    /// p50 below 7500 bps, p75 from 7500, p90 from 9000 (falling back to
    /// p75 when unpublished), p95 from 9500. Values are never interpolated
    /// upward past the published data.
    pub fn percentile_lamports(&self, percentile_bps: u16) -> u64 {
        match percentile_bps.min(10_000) {
            0..=7_499 => self.p50_lamports,
            7_500..=8_999 => self.p75_lamports.max(self.p50_lamports),
            9_000..=9_499 => {
                if self.p90_lamports > 0 {
                    self.p90_lamports.max(self.p75_lamports)
                } else {
                    self.p75_lamports.max(self.p50_lamports)
                }
            }
            _ => self.p95_lamports.max(self.p75_lamports),
        }
    }

    /// A snapshot with `ttl_ms == 0` never expires; otherwise it is stale once
    /// `now_ms` is more than one TTL past `fetched_at_ms`.
    pub fn is_stale(&self, now_ms: u64) -> bool {
        self.ttl_ms > 0 && now_ms.saturating_sub(self.fetched_at_ms) > self.ttl_ms
    }
}

/// Policy for turning market observations into one bundle tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitoTipStrategy {
    /// Percentile of the published tip floor to target (7500 = p75 baseline,
    /// 9500+ = p95 for an explicitly aggressive strategy).
    pub target_percentile_bps: u16,
    /// Protocol minimum (Jito ignores smaller tips).
    pub min_tip_lamports: u64,
    /// Hard cap regardless of profit.
    pub max_tip_lamports: u64,
    /// Maximum share of gross profit that may be tipped (bps).
    pub max_profit_share_bps: u16,
    /// Optional minimum tip per requested CU in micro-lamports. `0` disables
    /// the auction-efficiency floor.
    pub min_tip_per_cu_micro_lamports: u64,
    /// Weight (bps) of Jito's published p50 EMA when smoothing the selected
    /// market percentile. `0` uses the raw percentile.
    pub ema_weight_bps: u16,
}

impl Default for JitoTipStrategy {
    fn default() -> Self {
        Self {
            target_percentile_bps: 7_500,
            min_tip_lamports: MIN_BUNDLE_TIP_LAMPORTS,
            max_tip_lamports: u64::MAX,
            max_profit_share_bps: 3_000,
            min_tip_per_cu_micro_lamports: 0,
            ema_weight_bps: 2_000,
        }
    }
}

/// Why a bundle tip could not be formed competitively. A rejection means the
/// bundle must not be dispatched: a knowingly under-funded auction bid wastes
/// the leader slot and the tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitoTipRejection {
    /// The requested compute-unit limit was zero, so auction efficiency cannot be computed.
    InvalidComputeLimit,
    /// Gross profit was not positive, so no tip can be funded from profit.
    NoPositiveProfit,
    /// The profit-share tip budget was below the configured protocol minimum tip.
    BudgetBelowProtocolMinimum {
        /// Profit-share tip budget available, in lamports.
        budget: u64,
    },
    /// The profit-share tip budget was below the required market/efficiency floor.
    BudgetBelowMarketFloor {
        /// Profit-share tip budget available, in lamports.
        budget: u64,
        /// Minimum tip required to clear the market floor and auction-efficiency floor, in lamports.
        required: u64,
    },
    /// No Jito leader was expected in the target window.
    NoJitoLeader,
}

/// One competitive tip decision with its auction provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitoTipQuote {
    /// Selected bundle tip, in lamports.
    pub tip_lamports: u64,
    /// Market percentile the tip was compared against (0 when data is stale).
    pub market_floor_lamports: u64,
    /// Tip budget from the profit share before the market floor is applied.
    pub profit_share_budget_lamports: u64,
    /// Realized tip per requested CU, in micro-lamports (auction efficiency).
    pub tip_per_cu_micro_lamports: u64,
    /// Target market percentile, in basis points, used for this quote.
    pub target_percentile_bps: u16,
    /// True only when fresh market data exists and the tip clears it.
    pub competitive: bool,
    /// Whether the market data behind this quote was stale or unavailable.
    pub data_stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Decision returned by [`select_jito_tip`]: either a funded tip quote or a rejection reason.
pub enum JitoTipDecision {
    /// A competitive tip was formed; carries the [`JitoTipQuote`].
    Tip(JitoTipQuote),
    /// No tip could be formed competitively; carries the [`JitoTipRejection`] reason.
    Rejected(JitoTipRejection),
}

/// Selects a bundle tip from the market snapshot and the opportunity's profit
/// budget. Pure integer math; no network access.
pub fn select_jito_tip(
    snapshot: Option<&TipFloorSnapshot>,
    strategy: &JitoTipStrategy,
    gross_profit_lamports: i128,
    cu_limit: u32,
    now_ms: u64,
) -> JitoTipDecision {
    if cu_limit == 0 {
        return JitoTipDecision::Rejected(JitoTipRejection::InvalidComputeLimit);
    }
    if gross_profit_lamports <= 0 {
        return JitoTipDecision::Rejected(JitoTipRejection::NoPositiveProfit);
    }
    let profit = u128::try_from(gross_profit_lamports).unwrap_or(u128::MAX);
    let share_bps = u128::from(strategy.max_profit_share_bps.min(10_000));
    let profit_share_budget = u64::try_from((profit * share_bps) / 10_000).unwrap_or(u64::MAX);
    let budget = profit_share_budget.min(strategy.max_tip_lamports);
    if budget < strategy.min_tip_lamports {
        return JitoTipDecision::Rejected(JitoTipRejection::BudgetBelowProtocolMinimum { budget });
    }

    let (market_floor, data_stale) = match snapshot {
        Some(snapshot) => (
            if snapshot.is_stale(now_ms) {
                0
            } else {
                snapshot.percentile_lamports(strategy.target_percentile_bps)
            },
            snapshot.is_stale(now_ms),
        ),
        None => (0, true),
    };
    if snapshot.and_then(|s| s.leader_available) == Some(false) {
        return JitoTipDecision::Rejected(JitoTipRejection::NoJitoLeader);
    }

    let required = strategy.min_tip_lamports.max(market_floor);
    let efficiency_required = if strategy.min_tip_per_cu_micro_lamports == 0 {
        0
    } else {
        let product = u128::from(strategy.min_tip_per_cu_micro_lamports) * u128::from(cu_limit);
        u64::try_from(product.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    };
    let required = required.max(efficiency_required);
    if budget < required {
        return JitoTipDecision::Rejected(JitoTipRejection::BudgetBelowMarketFloor {
            budget,
            required,
        });
    }

    let smoothed = if data_stale {
        0
    } else {
        let ema = snapshot.map(|s| s.ema_p50_lamports).unwrap_or(0);
        let weight = u128::from(strategy.ema_weight_bps.min(10_000));
        let blended =
            (u128::from(market_floor) * (10_000 - weight) + u128::from(ema) * weight) / 10_000;
        u64::try_from(blended).unwrap_or(u64::MAX)
    };
    let tip = required.max(smoothed).min(budget);
    let efficiency = u64::try_from((u128::from(tip) * 1_000_000).div_ceil(u128::from(cu_limit)))
        .unwrap_or(u64::MAX);

    JitoTipDecision::Tip(JitoTipQuote {
        tip_lamports: tip,
        market_floor_lamports: market_floor,
        profit_share_budget_lamports: profit_share_budget,
        tip_per_cu_micro_lamports: efficiency,
        target_percentile_bps: strategy.target_percentile_bps,
        competitive: !data_stale && market_floor > 0 && tip >= market_floor,
        data_stale,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_tip_to_floor, select_jito_tip, split_send_transaction_fee_tip, JitoTipDecision,
        JitoTipRejection, JitoTipStrategy, TipFloorSnapshot,
    };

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

    fn snapshot() -> TipFloorSnapshot {
        TipFloorSnapshot {
            p50_lamports: 1_000,
            p75_lamports: 1_444,
            p90_lamports: 9_000,
            p95_lamports: 141_736,
            ema_p50_lamports: 1_632,
            fetched_at_ms: 1_000,
            ttl_ms: 10_000,
            leader_available: Some(true),
        }
    }

    #[test]
    fn percentile_selection_uses_p75_by_default_and_p95_only_when_asked() {
        let snap = snapshot();
        assert_eq!(snap.percentile_lamports(7_000), 1_000);
        assert_eq!(snap.percentile_lamports(7_500), 1_444);
        assert_eq!(snap.percentile_lamports(9_000), 9_000);
        assert_eq!(snap.percentile_lamports(9_500), 141_736);
        assert_eq!(snap.percentile_lamports(20_000), 141_736);
    }

    #[test]
    fn tip_clears_p75_baseline_and_reports_auction_efficiency() {
        let strategy = JitoTipStrategy {
            max_tip_lamports: 100_000,
            max_profit_share_bps: 3_000,
            ..JitoTipStrategy::default()
        };
        let JitoTipDecision::Tip(quote) =
            select_jito_tip(Some(&snapshot()), &strategy, 1_000_000, 200_000, 2_000)
        else {
            panic!("expected a competitive tip");
        };
        // 30% of 1M = 300k budget; p75 floor is 1,444 and the EMA (1,632) is
        // blended at the configured 20% weight: 1,481 lamports.
        assert_eq!(quote.profit_share_budget_lamports, 300_000);
        assert_eq!(quote.market_floor_lamports, 1_444);
        assert_eq!(quote.tip_lamports, 1_481);
        assert!(quote.competitive);
        assert!(!quote.data_stale);
        // 1,481 lamports over 200k CU = 7.405 micro-lamports/CU (ceil).
        assert_eq!(quote.tip_per_cu_micro_lamports, 7_405);
    }

    #[test]
    fn aggressive_strategy_targets_p95() {
        let strategy = JitoTipStrategy {
            target_percentile_bps: 9_500,
            max_tip_lamports: 1_000_000,
            max_profit_share_bps: 10_000,
            ..JitoTipStrategy::default()
        };
        let JitoTipDecision::Tip(quote) =
            select_jito_tip(Some(&snapshot()), &strategy, 1_000_000, 200_000, 2_000)
        else {
            panic!("expected a p95 tip");
        };
        assert_eq!(quote.market_floor_lamports, 141_736);
        assert_eq!(quote.tip_lamports, 141_736);
        assert!(quote.competitive);
    }

    #[test]
    fn stale_snapshot_falls_back_to_protocol_minimum_and_is_not_competitive() {
        let strategy = JitoTipStrategy {
            max_tip_lamports: 100_000,
            ..JitoTipStrategy::default()
        };
        let JitoTipDecision::Tip(quote) = select_jito_tip(
            Some(&snapshot()),
            &strategy,
            1_000_000,
            200_000,
            999_999_999,
        ) else {
            panic!("stale data must not reject a fundable bid outright");
        };
        assert!(quote.data_stale);
        assert!(!quote.competitive);
        assert_eq!(quote.market_floor_lamports, 0);
        assert_eq!(quote.tip_lamports, 1_000);
    }

    #[test]
    fn missing_snapshot_is_stale_but_keeps_the_protocol_minimum() {
        let strategy = JitoTipStrategy::default();
        let JitoTipDecision::Tip(quote) = select_jito_tip(None, &strategy, 1_000_000, 200_000, 1)
        else {
            panic!("missing observations must not silently zero the tip");
        };
        assert!(quote.data_stale);
        assert!(!quote.competitive);
        assert_eq!(quote.tip_lamports, 1_000);
    }

    #[test]
    fn budget_below_market_floor_is_rejected_instead_of_underbidding() {
        let strategy = JitoTipStrategy {
            target_percentile_bps: 9_500,
            max_profit_share_bps: 3_000,
            ..JitoTipStrategy::default()
        };
        // 30% of 1,000 lamports = 300 lamports < protocol minimum.
        assert_eq!(
            select_jito_tip(Some(&snapshot()), &strategy, 1_000, 200_000, 2_000),
            JitoTipDecision::Rejected(JitoTipRejection::BudgetBelowProtocolMinimum { budget: 300 })
        );
        // 30% of 100,000 = 30,000 lamports: above the protocol minimum but
        // below the p95 market floor, so the bundle is rejected rather than
        // dispatched with a knowingly uncompetitive bid.
        assert_eq!(
            select_jito_tip(Some(&snapshot()), &strategy, 100_000, 200_000, 2_000),
            JitoTipDecision::Rejected(JitoTipRejection::BudgetBelowMarketFloor {
                budget: 30_000,
                required: 141_736
            })
        );
    }

    #[test]
    fn unavailable_leader_rejects_the_bundle() {
        let mut snap = snapshot();
        snap.leader_available = Some(false);
        assert_eq!(
            select_jito_tip(
                Some(&snap),
                &JitoTipStrategy::default(),
                1_000_000,
                200_000,
                2_000
            ),
            JitoTipDecision::Rejected(JitoTipRejection::NoJitoLeader)
        );
    }

    #[test]
    fn zero_cu_and_non_positive_profit_are_rejected() {
        assert_eq!(
            select_jito_tip(
                Some(&snapshot()),
                &JitoTipStrategy::default(),
                1_000_000,
                0,
                2_000
            ),
            JitoTipDecision::Rejected(JitoTipRejection::InvalidComputeLimit)
        );
        assert_eq!(
            select_jito_tip(
                Some(&snapshot()),
                &JitoTipStrategy::default(),
                0,
                200_000,
                2_000
            ),
            JitoTipDecision::Rejected(JitoTipRejection::NoPositiveProfit)
        );
    }

    #[test]
    fn efficiency_floor_can_force_a_higher_required_tip() {
        let strategy = JitoTipStrategy {
            min_tip_per_cu_micro_lamports: 10_000,
            max_tip_lamports: 100_000,
            max_profit_share_bps: 10_000,
            ..JitoTipStrategy::default()
        };
        // 10,000 micro-lamports/CU * 200k CU = 2,000 lamports required.
        let JitoTipDecision::Tip(quote) =
            select_jito_tip(Some(&snapshot()), &strategy, 1_000_000, 200_000, 2_000)
        else {
            panic!("expected an efficiency-floored tip");
        };
        assert_eq!(quote.tip_lamports, 2_000);
        assert_eq!(quote.tip_per_cu_micro_lamports, 10_000);
    }
}
