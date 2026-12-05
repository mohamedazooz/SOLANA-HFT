//! Deterministic risk gate (docs/07): every rejection is typed and explicit.
//! The gate never mutates state and never estimates; it only validates.

use crate::ArbPlan;
use arb_config::RiskConfig;
use arb_errors::{ArbError, ArbResult, RiskRejection};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// One UTC day in milliseconds.
const DAY_MS: u64 = 86_400_000;
/// Rolling trade-rate window.
pub const TRADE_WINDOW_MS: u64 = 60_000;

/// Runtime limits evaluated against mutable execution history. A zero value
/// disables the corresponding check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskLimits {
    pub max_daily_loss_lamports: u64,
    pub max_trades_per_minute: u32,
}

impl From<&RiskConfig> for RiskLimits {
    fn from(cfg: &RiskConfig) -> Self {
        Self {
            max_daily_loss_lamports: cfg.max_daily_loss_lamports,
            max_trades_per_minute: cfg.max_trades_per_minute,
        }
    }
}

#[derive(Debug, Default)]
struct RiskLedgerState {
    day_start_ms: u64,
    daily_pnl_lamports: i64,
    trades: VecDeque<u64>,
}

/// Mutable execution-history ledger shared by the engine and the transport
/// loop. Every method recovers from a poisoned lock instead of panicking:
/// a poisoned risk ledger must not be able to silently disable the limits.
#[derive(Debug)]
pub struct RiskLedger {
    state: Mutex<RiskLedgerState>,
}

impl Default for RiskLedger {
    fn default() -> Self {
        Self::new(0)
    }
}

impl RiskLedger {
    pub fn new(now_ms: u64) -> Self {
        Self {
            state: Mutex::new(RiskLedgerState {
                day_start_ms: now_ms,
                ..RiskLedgerState::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RiskLedgerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn roll_day(state: &mut RiskLedgerState, now_ms: u64) {
        if state.day_start_ms == 0 || now_ms / DAY_MS != state.day_start_ms / DAY_MS {
            state.day_start_ms = now_ms;
            state.daily_pnl_lamports = 0;
        }
    }

    fn prune_trades(state: &mut RiskLedgerState, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(TRADE_WINDOW_MS);
        while state.trades.front().is_some_and(|ts| *ts < cutoff) {
            state.trades.pop_front();
        }
    }

    /// Records a realized PnL delta in lamports (positive = profit).
    pub fn record_realized_pnl(&self, now_ms: u64, delta_lamports: i64) {
        let mut state = self.lock();
        Self::roll_day(&mut state, now_ms);
        state.daily_pnl_lamports = state.daily_pnl_lamports.saturating_add(delta_lamports);
    }

    /// Records one submitted transaction in the rolling rate window.
    pub fn record_trade(&self, now_ms: u64) {
        let mut state = self.lock();
        Self::prune_trades(&mut state, now_ms);
        state.trades.push_back(now_ms);
    }

    /// Current UTC-day loss in lamports (0 when the day is net positive).
    pub fn daily_loss_lamports(&self, now_ms: u64) -> u64 {
        let mut state = self.lock();
        Self::roll_day(&mut state, now_ms);
        if state.daily_pnl_lamports < 0 {
            state.daily_pnl_lamports.unsigned_abs()
        } else {
            0
        }
    }

    /// Number of trades inside the rolling window ending at `now_ms`.
    pub fn trades_in_window(&self, now_ms: u64, window_ms: u64) -> u32 {
        let mut state = self.lock();
        let cutoff = now_ms.saturating_sub(window_ms);
        while state.trades.front().is_some_and(|ts| *ts < cutoff) {
            state.trades.pop_front();
        }
        u32::try_from(state.trades.len()).unwrap_or(u32::MAX)
    }

    /// Rejects when either limit would be exceeded. A limit of zero disables
    /// that check, so callers must enforce positive limits in live mode.
    pub fn check(&self, now_ms: u64, limits: RiskLimits) -> ArbResult<()> {
        if limits.max_daily_loss_lamports > 0 {
            let loss = self.daily_loss_lamports(now_ms);
            if loss >= limits.max_daily_loss_lamports {
                return Err(ArbError::Risk(RiskRejection::DailyLossLimit {
                    loss,
                    limit: limits.max_daily_loss_lamports,
                }));
            }
        }
        if limits.max_trades_per_minute > 0 {
            let count = self.trades_in_window(now_ms, TRADE_WINDOW_MS);
            if count >= limits.max_trades_per_minute {
                return Err(ArbError::Risk(RiskRejection::TradeRateLimit {
                    count,
                    window_ms: TRADE_WINDOW_MS,
                    limit: limits.max_trades_per_minute,
                }));
            }
        }
        Ok(())
    }
}

/// Global kill switch, shared across the engine.
#[derive(Debug, Default)]
pub struct KillSwitch(Arc<AtomicBool>);

impl KillSwitch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn engage(&self, _reason: &str) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_engaged(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn clone_handle(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

pub struct RiskGate<'a> {
    pub config: &'a RiskConfig,
    pub kill_switch: &'a KillSwitch,
}

impl<'a> RiskGate<'a> {
    pub fn new(config: &'a RiskConfig, kill_switch: &'a KillSwitch) -> Self {
        Self {
            config,
            kill_switch,
        }
    }

    /// Validate a plan and the view it was computed from.
    pub fn admit(&self, plan: &ArbPlan, view: &SnapshotView, head_slot: u64) -> ArbResult<()> {
        self.admit_with_staleness_limit(plan, view, head_slot, self.config.max_staleness_slots)
    }

    /// Same admission with an explicitly supplied staleness limit, letting
    /// callers widen the configured floor dynamically (e.g. from the measured
    /// slot cadence) while every other check stays identical.
    pub fn admit_with_staleness_limit(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        max_staleness_slots: u64,
    ) -> ArbResult<()> {
        if self.kill_switch.is_engaged() {
            return Err(ArbError::Risk(RiskRejection::KillSwitch(
                "kill switch engaged before plan admission".into(),
            )));
        }

        let cfg = self.config;

        // Snapshot coherence and staleness.
        view.coherent(cfg.max_slot_skew).map_err(ArbError::from)?;
        for key in view.keys() {
            let snap = view.require(key).map_err(ArbError::from)?;
            let age = head_slot.saturating_sub(snap.slot.0);
            if age > max_staleness_slots {
                return Err(ArbError::Risk(RiskRejection::StaleState {
                    age_slots: age,
                    max_slots: max_staleness_slots,
                }));
            }
        }

        // Allowlists (loan asset, intermediate asset, both pools).
        self.admit_mint(&plan.loop_def.loan_mint)?;
        self.admit_mint(&plan.leg_a_direction.output_mint)?;
        self.admit_pool(&plan.loop_def.pool_a)?;
        self.admit_pool(&plan.loop_def.pool_b)?;

        // Notional cap (`0` = no additional application-level cap; depth
        // still bounds sizing).
        if cfg.max_notional_raw != 0 && plan.loan_amount > cfg.max_notional_raw {
            return Err(ArbError::Risk(RiskRejection::NotionalCap {
                input: plan.loan_amount,
                cap: cfg.max_notional_raw,
            }));
        }

        // Bin-array bound (per swap leg).
        if cfg.reject_on_bin_array_bound {
            for leg in [&plan.leg_a, &plan.leg_b] {
                let need = leg.traversed_aux_accounts.len();
                if need > cfg.max_bin_arrays_per_swap {
                    return Err(ArbError::Risk(RiskRejection::BinArrayBound {
                        need,
                        max: cfg.max_bin_arrays_per_swap,
                    }));
                }
            }
        }

        // Priority-fee / tip caps.
        let priority_fee = plan
            .fee_ledger
            .entries()
            .iter()
            .find(|e| e.component == arb_types::FeeComponent::PriorityFeeLamports)
            .map(|e| e.raw)
            .unwrap_or(0);
        let tip = plan
            .fee_ledger
            .entries()
            .iter()
            .find(|e| e.component == arb_types::FeeComponent::JitoTipLamports)
            .map(|e| e.raw)
            .unwrap_or(0);
        if cfg.max_priority_fee_lamports != 0
            && priority_fee > u128::from(cfg.max_priority_fee_lamports)
        {
            return Err(ArbError::Risk(RiskRejection::PriorityFeeCap {
                requested: u64::try_from(priority_fee).unwrap_or(u64::MAX),
                cap: cfg.max_priority_fee_lamports,
            }));
        }
        if cfg.max_tip_lamports != 0 && tip > u128::from(cfg.max_tip_lamports) {
            return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
                "tip {tip} exceeds cap {}",
                cfg.max_tip_lamports
            ))));
        }

        // Net profit threshold.
        if plan.net_profit_raw < cfg.min_net_profit_raw {
            return Err(ArbError::Risk(RiskRejection::NetProfitBelowThreshold {
                net: plan.net_profit_raw,
                threshold: cfg.min_net_profit_raw,
            }));
        }

        // Flash-loan repayment must not exceed the final output.
        if plan.gross_profit_raw < 0 {
            return Err(ArbError::Risk(RiskRejection::NetProfitBelowThreshold {
                net: plan.gross_profit_raw,
                threshold: 0,
            }));
        }

        Ok(())
    }

    /// Validate a plan plus the mutable daily-loss and trade-rate limits.
    /// This is the production admission path; [`RiskGate::admit`] remains the
    /// pure stateless subset.
    pub fn admit_with_ledger(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        now_ms: u64,
        ledger: &RiskLedger,
    ) -> ArbResult<()> {
        self.admit(plan, view, head_slot)?;
        ledger.check(now_ms, RiskLimits::from(self.config))
    }

    /// Production admission with both a mutable ledger and a dynamic
    /// staleness limit (see [`RiskGate::admit_with_staleness_limit`]).
    pub fn admit_with_ledger_and_staleness(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        now_ms: u64,
        ledger: &RiskLedger,
        max_staleness_slots: u64,
    ) -> ArbResult<()> {
        self.admit_with_staleness_limit(plan, view, head_slot, max_staleness_slots)?;
        ledger.check(now_ms, RiskLimits::from(self.config))
    }

    pub fn admit_mint(&self, mint: &Pubkey) -> ArbResult<()> {
        if !self.config.mint_allowlist.is_empty() && !self.config.mint_allowlist.contains(mint) {
            return Err(ArbError::Risk(RiskRejection::MintNotAllowed(
                mint.to_string(),
            )));
        }
        Ok(())
    }

    pub fn admit_pool(&self, pool: &Pubkey) -> ArbResult<()> {
        if !self.config.pool_allowlist.is_empty() && !self.config.pool_allowlist.contains(pool) {
            return Err(ArbError::Risk(RiskRejection::PoolNotAllowed(
                pool.to_string(),
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_700_000_000_000;

    #[test]
    fn daily_loss_accumulates_and_resets_next_day() {
        let ledger = RiskLedger::new(T0);
        ledger.record_realized_pnl(T0, -1_000);
        ledger.record_realized_pnl(T0 + 1, -500);
        assert_eq!(ledger.daily_loss_lamports(T0 + 2), 1_500);

        // A profit reduces the day's loss.
        ledger.record_realized_pnl(T0 + 3, 200);
        assert_eq!(ledger.daily_loss_lamports(T0 + 4), 1_300);

        // Next UTC day starts clean.
        assert_eq!(ledger.daily_loss_lamports(T0 + DAY_MS + 10), 0);
    }

    #[test]
    fn trade_rate_uses_a_rolling_minute() {
        let ledger = RiskLedger::new(T0);
        for offset in [0, 1_000, 2_000] {
            ledger.record_trade(T0 + offset);
        }
        assert_eq!(ledger.trades_in_window(T0 + 2_000, TRADE_WINDOW_MS), 3);
        // The window boundary is inclusive: a trade exactly one window old is
        // still counted, and only ages past the window are pruned.
        assert_eq!(ledger.trades_in_window(T0 + 60_000, TRADE_WINDOW_MS), 3);
        assert_eq!(ledger.trades_in_window(T0 + 62_001, TRADE_WINDOW_MS), 0);
    }

    #[test]
    fn check_enforces_both_limits_and_zero_disables() {
        let ledger = RiskLedger::new(T0);
        ledger.record_realized_pnl(T0, -10_000);
        let limits = RiskLimits {
            max_daily_loss_lamports: 10_000,
            max_trades_per_minute: 0,
        };
        assert!(matches!(
            ledger.check(T0, limits),
            Err(ArbError::Risk(RiskRejection::DailyLossLimit { .. }))
        ));

        let ledger = RiskLedger::new(T0);
        ledger.record_trade(T0);
        ledger.record_trade(T0 + 1);
        let limits = RiskLimits {
            max_daily_loss_lamports: 0,
            max_trades_per_minute: 2,
        };
        assert!(matches!(
            ledger.check(T0 + 2, limits),
            Err(ArbError::Risk(RiskRejection::TradeRateLimit { .. }))
        ));

        let disabled = RiskLimits {
            max_daily_loss_lamports: 0,
            max_trades_per_minute: 0,
        };
        assert!(ledger.check(T0 + 2, disabled).is_ok());
    }

    #[test]
    fn poisoned_lock_does_not_disable_limits() {
        let ledger = Arc::new(RiskLedger::new(T0));
        let clone = Arc::clone(&ledger);
        let _ = std::thread::spawn(move || {
            let _guard = clone.state.lock().unwrap();
            panic!("poison the risk ledger");
        })
        .join();

        ledger.record_realized_pnl(T0, -50);
        assert_eq!(ledger.daily_loss_lamports(T0), 50);
    }
}
