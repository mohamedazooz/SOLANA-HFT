use super::{Engine, BUNDLE_PRIORITY_FEE_ANTI_SPAM_LAMPORTS};
use crate::tip_floor::select_jito_tip;
use crate::tip_floor::JitoTipDecision;
use crate::tip_floor::JitoTipStrategy;
use arb_errors::ArbError;
use arb_errors::ArbResult;
use arb_tx::MAX_COMPUTE_UNIT_LIMIT;
use arb_tx::MIN_BUNDLE_TIP_LAMPORTS;

impl Engine {
    pub(crate) fn resolve_tip_floor_snapshot(&self) -> Option<crate::tip_floor::TipFloorSnapshot> {
        let source = self.tip_floor_source.as_ref()?;
        match source.tip_floor_snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::warn!(error = %err, "tip floor source failed while reading snapshot");
                None
            }
        }
    }

    /// Returns the configured market percentile floor only when the snapshot
    /// is fresh at `now_ms`. Stale or unavailable snapshots yield `None` so
    /// sizing never mistakes old auction data for a competitive bid.
    pub(crate) fn resolve_fresh_tip_floor_lamports(&self, now_ms: u64) -> Option<u64> {
        let snapshot = self.resolve_tip_floor_snapshot()?;
        if snapshot.is_stale(now_ms) {
            return None;
        }
        Some(snapshot.percentile_lamports(self.strategy.jito_target_percentile_bps))
    }

    /// Shared Jito tip policy used consistently across loop evaluation,
    /// multi-hop selection, and pre-dispatch `gate_jito_tip`.
    pub(crate) fn jito_tip_strategy(&self) -> JitoTipStrategy {
        JitoTipStrategy {
            target_percentile_bps: self.strategy.jito_target_percentile_bps,
            min_tip_lamports: MIN_BUNDLE_TIP_LAMPORTS,
            max_tip_lamports: self.risk.max_tip_lamports,
            max_profit_share_bps: self
                .strategy
                .jito_tip_profit_bps
                .unwrap_or(0)
                .min(self.strategy.jito_max_tip_share_bps),
            min_tip_per_cu_micro_lamports: 0,
            ema_weight_bps: self.strategy.jito_tip_ema_weight_bps,
        }
    }

    /// Final Jito auction gate shared by the two-pool and multi-hop paths.
    ///
    /// Re-prices the tip against the freshest market snapshot under the
    /// configured percentile and profit-share policy. A budget that cannot
    /// clear the required floor is rejected instead of dispatching a
    /// knowingly uncompetitive bundle.
    pub(super) fn gate_jito_tip(
        &self,
        tip_lamports: u64,
        gross_profit_raw: i128,
        raw_per_lamport: Option<(u64, u64)>,
        cu_limit: u32,
        now_ms: u64,
    ) -> ArbResult<u64> {
        if tip_lamports == 0 || self.executor.bundle_dispatcher.is_none() {
            return Ok(tip_lamports);
        }
        let gross_lamports =
            arb_strategy::costs::convert_loan_raw_to_lamports(gross_profit_raw, raw_per_lamport)
                .ok_or_else(|| {
                    ArbError::Risk(arb_errors::RiskRejection::UnknownFeeInput(format!(
                        "failed to convert gross profit {gross_profit_raw} raw to lamports with ratio {raw_per_lamport:?}"
                    )))
                })?;
        let tip_strategy = self.jito_tip_strategy();
        let snapshot = self.resolve_tip_floor_snapshot();
        match select_jito_tip(
            snapshot.as_ref(),
            &tip_strategy,
            gross_lamports,
            cu_limit,
            now_ms,
        ) {
            JitoTipDecision::Tip(quote) => Ok(quote.tip_lamports),
            JitoTipDecision::Rejected(reason) => {
                self.funnel
                    .jito_tip_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Err(ArbError::Risk(
                    arb_errors::RiskRejection::TransactionConstraints(format!(
                        "Jito tip rejected before dispatch: {reason:?}"
                    )),
                ))
            }
        }
    }

    /// Resolves the V1 total priority fee for a route. The amount is
    /// CU-independent (absolute lamports in the V1 message config), so
    /// measured-CU repricing reuses this same resolution with the final
    /// writable set — no per-CU RPC samples are fetched on any path.
    pub(crate) fn resolve_priority_fee_quote(
        &self,
        writable: &[solana_pubkey::Pubkey],
        compute_unit_limit: u32,
        head_slot: u64,
    ) -> ArbResult<u64> {
        self.priority_fee_for_compute_unit_limit(compute_unit_limit, writable, head_slot)
    }

    /// Like [`Self::resolve_priority_fee_quote`] but also returns the
    /// estimate's provenance (source label + fallback/stale flags) for the
    /// unified `FeeSnapshot`. The landed-observation estimator is read
    /// directly so `observed_v1` / `stale` / `fallback` is never relabeled.
    pub(crate) fn resolve_priority_fee_quote_detailed(
        &self,
        writable: &[solana_pubkey::Pubkey],
        compute_unit_limit: u32,
        head_slot: u64,
    ) -> ArbResult<(u64, String, arb_strategy::FeeFallbackFlags)> {
        let fee =
            self.priority_fee_for_compute_unit_limit(compute_unit_limit, writable, head_slot)?;
        let (source, flags) = if let Some(estimator) = &self.v1_priority_estimator {
            match estimator.estimate(writable, head_slot).source {
                "observed_v1" => (
                    "observed_v1_landed_totals".to_string(),
                    arb_strategy::FeeFallbackFlags::default(),
                ),
                "stale" => (
                    "stale_landed_totals_fallback".to_string(),
                    arb_strategy::FeeFallbackFlags {
                        priority_stale: true,
                        priority_fallback: true,
                        ..arb_strategy::FeeFallbackFlags::default()
                    },
                ),
                _ => (
                    "landed_totals_fallback".to_string(),
                    arb_strategy::FeeFallbackFlags {
                        priority_fallback: true,
                        ..arb_strategy::FeeFallbackFlags::default()
                    },
                ),
            }
        } else {
            (
                "configured_flat_fallback".to_string(),
                arb_strategy::FeeFallbackFlags {
                    priority_fallback: true,
                    ..arb_strategy::FeeFallbackFlags::default()
                },
            )
        };
        Ok((fee, source, flags))
    }

    /// Resolve the V1 total priority fee. Pure with respect to RPC.
    pub(crate) fn priority_fee_for_compute_unit_limit(
        &self,
        compute_unit_limit: u32,
        writable: &[solana_pubkey::Pubkey],
        head_slot: u64,
    ) -> ArbResult<u64> {
        if compute_unit_limit == 0 || compute_unit_limit > MAX_COMPUTE_UNIT_LIMIT {
            return Err(ArbError::Math(arb_errors::MathError::InvalidFixedOperand));
        }

        // V1-ONLY: the priority fee is an absolute lamport total in the
        // message config. It is NEVER derived as
        // `micro_lamports_per_CU * CU_limit / 1_000_000` (Legacy/V0).
        let fee = if let Some(estimator) = &self.v1_priority_estimator {
            // Authoritative V1 path: landed-observation estimator (raw
            // totals, configured percentile, explicit bounds, flat
            // fallback when observations are insufficient).
            estimator
                .estimate(writable, head_slot)
                .applied_fee_lamports
                .min(self.risk.max_priority_fee_lamports)
        } else {
            // No estimator installed (unit-test / library-only engines):
            // flat configured V1 fallback, clamped by the risk cap and
            // the configured minimum. Still no per-CU arithmetic.
            self.strategy
                .v1_priority_fallback_lamports
                .clamp(
                    self.strategy.v1_priority_min_lamports,
                    self.risk
                        .max_priority_fee_lamports
                        .max(self.strategy.v1_priority_min_lamports),
                )
                .min(self.risk.max_priority_fee_lamports)
        };
        let bundle_tip_active = self.executor.bundle_dispatcher.is_some()
            && self.strategy.jito_tip_profit_bps.unwrap_or(0) > 0
            && self.risk.max_tip_lamports >= MIN_BUNDLE_TIP_LAMPORTS;
        if bundle_tip_active {
            Ok(fee.min(BUNDLE_PRIORITY_FEE_ANTI_SPAM_LAMPORTS))
        } else {
            Ok(fee)
        }
    }

    /// Compatibility path for consumers that have no measured CU value.
    pub(crate) fn resolve_priority_fee_lamports(
        &self,
        writable: &[solana_pubkey::Pubkey],
        head_slot: u64,
    ) -> ArbResult<u64> {
        self.resolve_priority_fee_quote(writable, self.risk.compute_unit_limit, head_slot)
    }
}
