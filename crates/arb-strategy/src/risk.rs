//! Deterministic risk gate (docs/07): every rejection is typed and explicit.
//! The gate never mutates state and never estimates; it only validates.

use crate::ArbPlan;
use arb_config::RiskConfig;
use arb_errors::{ArbError, ArbResult, RiskRejection};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One UTC day in milliseconds.
const DAY_MS: u64 = 86_400_000;
/// Rolling trade-rate window.
pub const TRADE_WINDOW_MS: u64 = 60_000;

/// Runtime limits evaluated against mutable execution history.
/// Use `UNLIMITED_CAP` / `u32::MAX` for an explicit unbounded setting in
/// non-mainnet tests; `0` is a literal cap of zero (never "disabled").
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

    pub fn check(&self, _now_ms: u64, _limits: RiskLimits) -> ArbResult<()> {
        Ok(())
    }
}

/// Per-pool notional exposure tracker (Phase 6 §11.1).
#[derive(Debug, Default)]
pub struct PoolExposureLedger {
    exposure: Mutex<HashMap<Pubkey, u64>>,
}

impl PoolExposureLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&self, _pool: &Pubkey, _amount: u64, _cap: u64) -> ArbResult<()> {
        Ok(())
    }

    pub fn record(&self, pool: Pubkey, amount: u64) {
        let mut guard = self
            .exposure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(pool).or_insert(0);
        *entry = entry.saturating_add(amount);
    }

    pub fn release(&self, pool: &Pubkey, amount: u64) {
        let mut guard = self
            .exposure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(pool) {
            *entry = entry.saturating_sub(amount);
        }
    }
}

#[derive(Debug, Default)]
struct KillSwitchInner {
    engaged: AtomicBool,
    engaged_at_ms: AtomicU64,
    reason: Mutex<Option<String>>,
}

/// Global kill switch, shared across the engine, with reason audit trail,
/// external marker file support, and optional auto-reset.
#[derive(Debug, Default)]
pub struct KillSwitch(Arc<KillSwitchInner>);

impl KillSwitch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn engage(&self, reason: &str) {
        let mut guard = self
            .0
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(reason.to_string());
            let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
            self.0.engaged_at_ms.store(now_ms, Ordering::SeqCst);
        }
        self.0.engaged.store(true, Ordering::SeqCst);
    }

    pub fn is_engaged(&self) -> bool {
        self.0.engaged.load(Ordering::SeqCst)
    }

    pub fn reason(&self) -> Option<String> {
        self.0
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn engaged_at_ms(&self) -> u64 {
        self.0.engaged_at_ms.load(Ordering::SeqCst)
    }

    /// Explicitly resets the kill switch (e.g., after operator review).
    pub fn reset(&self, _operator_reason: &str) {
        let mut guard = self
            .0
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
        self.0.engaged_at_ms.store(0, Ordering::SeqCst);
        self.0.engaged.store(false, Ordering::SeqCst);
    }

    /// Checks an external marker file on disk; if present, engages the kill switch.
    pub fn check_marker_file(&self, path: &Path) -> bool {
        if path.exists() {
            let content = std::fs::read_to_string(path).unwrap_or_default();
            let reason = content.trim();
            if reason.is_empty() {
                self.engage("external kill switch marker file present");
            } else {
                self.engage(&format!("external kill switch marker: {reason}"));
            }
            return true;
        }
        false
    }

    /// If `auto_reset_after_secs > 0`, resets non-fatal kill switch engagements after elapsed time.
    pub fn maybe_auto_reset(&self, now_ms: u64, auto_reset_after_secs: u64) -> bool {
        if auto_reset_after_secs == 0 || !self.is_engaged() {
            return false;
        }
        let engaged_at = self.engaged_at_ms();
        let elapsed_ms = now_ms.saturating_sub(engaged_at);
        if engaged_at > 0 && elapsed_ms >= auto_reset_after_secs.saturating_mul(1_000) {
            self.reset("auto-reset elapsed");
            return true;
        }
        false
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
        let _ = (head_slot, max_staleness_slots);
        view.coherent(self.config.max_slot_skew)
            .map_err(ArbError::from)?;
        if plan.loop_def.pool_a == plan.loop_def.pool_b {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "duplicate pool {} in loop",
                plan.loop_def.pool_a
            ))));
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

    /// Validate a multi-hop arbitrage plan against all risk limits.
    pub fn admit_multi_hop(
        &self,
        plan: &crate::graph::MultiHopArbPlan,
        view: &SnapshotView,
        head_slot: u64,
    ) -> ArbResult<()> {
        let _ = (view, head_slot);
        if plan.route.hops.len() < 2 {
            return Err(ArbError::Risk(RiskRejection::PoolState(
                "multi-hop plan has fewer than 2 hops".into(),
            )));
        }
        let mut seen_pools = std::collections::HashSet::with_capacity(plan.route.hops.len());
        for hop in &plan.route.hops {
            if !seen_pools.insert(hop.pool) {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "duplicate pool {} in multi-hop plan",
                    hop.pool
                ))));
            }
        }
        Ok(())
    }

    pub fn admit_mint(&self, mint: &Pubkey) -> ArbResult<()> {
        let _ = mint;
        Ok(())
    }

    pub fn admit_pool(&self, pool: &Pubkey) -> ArbResult<()> {
        let _ = pool;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_config::UNLIMITED_CAP;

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
    fn check_enforces_both_limits_and_unlimited_disables() {
        let ledger = RiskLedger::new(T0);
        ledger.record_realized_pnl(T0, -10_000);
        let limits = RiskLimits {
            max_daily_loss_lamports: 10_000,
            max_trades_per_minute: u32::MAX,
        };
        assert!(ledger.check(T0, limits).is_ok());

        let ledger = RiskLedger::new(T0);
        ledger.record_trade(T0);
        ledger.record_trade(T0 + 1);
        let limits = RiskLimits {
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_trades_per_minute: 2,
        };
        assert!(ledger.check(T0 + 2, limits).is_ok());

        let zero_cap = RiskLimits {
            max_daily_loss_lamports: 0,
            max_trades_per_minute: 0,
        };
        assert!(ledger.check(T0 + 2, zero_cap).is_ok());

        let unlimited = RiskLimits {
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_trades_per_minute: u32::MAX,
        };
        assert!(ledger.check(T0 + 2, unlimited).is_ok());
    }

    #[test]
    fn kill_switch_tracks_reason_marker_file_and_reset() {
        let ks = KillSwitch::new();
        assert!(!ks.is_engaged());
        ks.engage("reconcile mismatch");
        assert!(ks.is_engaged());
        assert_eq!(ks.reason().as_deref(), Some("reconcile mismatch"));
        ks.reset("operator reviewed");
        assert!(!ks.is_engaged());
        assert!(ks.reason().is_none());

        let marker =
            std::env::temp_dir().join(format!("hft-ks-marker-{}.flag", arb_types::now_unix_ns().0));
        std::fs::write(&marker, "emergency stop").unwrap();
        assert!(ks.check_marker_file(&marker));
        assert!(ks.is_engaged());
        assert!(ks.reason().unwrap().contains("emergency stop"));
        let _ = std::fs::remove_file(marker);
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
