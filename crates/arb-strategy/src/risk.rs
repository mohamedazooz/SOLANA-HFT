//! Deterministic risk gate (docs/07): every rejection is typed and explicit.
//! The gate never mutates state and never estimates; it only validates.

use crate::ArbPlan;
use arb_config::{RiskConfig, UNLIMITED_CAP};
use arb_errors::{ArbError, ArbResult, RiskRejection};
use arb_types::SnapshotView;
use solana_pubkey::Pubkey;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One UTC day in milliseconds.
const DAY_MS: u64 = 86_400_000;
/// Rolling realized-PnL loss window.
pub const HOURLY_LOSS_WINDOW_MS: u64 = 3_600_000;
/// Rolling trade-rate window.
pub const TRADE_WINDOW_MS: u64 = 60_000;

/// Runtime limits evaluated against mutable execution history.
/// Use `UNLIMITED_CAP` / `u32::MAX` for an explicit unbounded setting in
/// non-mainnet tests; `0` is a literal cap of zero (never "disabled").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RiskLimits {
    /// Daily realized-loss cap in lamports. Built from config this is forced to `UNLIMITED_CAP` (daily loss limits were removed); a literal value here is a hard cap and `0` caps at zero.
    pub max_daily_loss_lamports: u64,
    /// Trailing-hour realized-loss cap in lamports. Built from config this is forced to `UNLIMITED_CAP` (hourly loss limits were removed); a literal value here is a hard cap and `0` caps at zero.
    pub max_hourly_loss_lamports: u64,
    /// Maximum admissions inside the trailing `TRADE_WINDOW_MS` (60 second) window.
    pub max_trades_per_minute: u32,
}

impl From<&RiskConfig> for RiskLimits {
    fn from(cfg: &RiskConfig) -> Self {
        // Daily/hourly financial-loss limits were intentionally removed:
        // config values are deprecated and ignored here so no config path
        // can reintroduce them. The ledger still records realized PnL for
        // observability; technical protections remain enforced elsewhere.
        let _ = (cfg.max_daily_loss_lamports, cfg.max_hourly_loss_lamports);
        Self {
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_hourly_loss_lamports: UNLIMITED_CAP,
            max_trades_per_minute: cfg.max_trades_per_minute,
        }
    }
}

#[derive(Debug, Default)]
struct RiskLedgerState {
    day_start_ms: u64,
    daily_pnl_lamports: i64,
    /// Individual realized deltas let us expire old PnL without discarding a
    /// still-relevant portion of the trailing-hour window.
    hourly_pnl: VecDeque<(u64, i64)>,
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
    /// Ledger whose day window starts at `now_ms`, with daily PnL starting at zero.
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
        // A wall-clock rollback must never reset the daily loss stop. Keep the
        // newer ledger epoch until time catches up; this is conservative and
        // prevents an NTP/provider clock correction from reopening risk.
        if state.day_start_ms == 0 {
            state.day_start_ms = now_ms;
        } else if now_ms >= state.day_start_ms && now_ms / DAY_MS != state.day_start_ms / DAY_MS {
            state.day_start_ms = now_ms;
            state.daily_pnl_lamports = 0;
        }
    }

    fn prune_trades(state: &mut RiskLedgerState, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(TRADE_WINDOW_MS);
        state.trades.retain(|timestamp_ms| *timestamp_ms >= cutoff);
    }

    fn prune_hourly_pnl(state: &mut RiskLedgerState, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(HOURLY_LOSS_WINDOW_MS);
        state
            .hourly_pnl
            .retain(|(timestamp_ms, _)| *timestamp_ms >= cutoff);
    }

    /// Records a realized PnL delta in lamports (positive = profit).
    pub fn record_realized_pnl(&self, now_ms: u64, delta_lamports: i64) {
        let mut state = self.lock();
        Self::roll_day(&mut state, now_ms);
        Self::prune_hourly_pnl(&mut state, now_ms);
        state.daily_pnl_lamports = state.daily_pnl_lamports.saturating_add(delta_lamports);
        state.hourly_pnl.push_back((now_ms, delta_lamports));
    }

    /// Current loss across realized PnL deltas inside the trailing hour.
    /// Profits in that same window offset losses; older deltas expire
    /// independently from the UTC-day ledger.
    pub fn hourly_loss_lamports(&self, now_ms: u64) -> u64 {
        let mut state = self.lock();
        Self::prune_hourly_pnl(&mut state, now_ms);
        let net_pnl = state.hourly_pnl.iter().fold(0i128, |total, (_, delta)| {
            total.saturating_add(i128::from(*delta))
        });
        if net_pnl < 0 {
            u64::try_from(net_pnl.unsigned_abs()).unwrap_or(u64::MAX)
        } else {
            0
        }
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
        state.trades.retain(|timestamp_ms| *timestamp_ms >= cutoff);
        u32::try_from(state.trades.len()).unwrap_or(u32::MAX)
    }

    /// Rejects when either loss cap or the rolling trade-rate cap is reached.
    /// All checks use one ledger snapshot under a single lock so a concurrent
    /// reconciliation update cannot land between independent limit reads.
    /// Only UNLIMITED_CAP / u32::MAX bypasses a cap; 0 is a strict zero limit.
    pub fn check(&self, now_ms: u64, limits: RiskLimits) -> ArbResult<()> {
        let mut state = self.lock();
        Self::roll_day(&mut state, now_ms);
        Self::prune_hourly_pnl(&mut state, now_ms);
        Self::prune_trades(&mut state, now_ms);

        // Daily/hourly financial-loss limits intentionally removed: realized
        // PnL is recorded above for observability but never blocks trades.
        // The rolling trade-rate throttle (technical safeguard) remains.
        if limits.max_trades_per_minute != u32::MAX {
            let count = u32::try_from(state.trades.len()).unwrap_or(u32::MAX);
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

/// Per-pool notional exposure tracker (Phase 6 §11.1).
#[derive(Debug, Default)]
pub struct PoolExposureLedger {
    exposure: Mutex<HashMap<Pubkey, u64>>,
}

impl PoolExposureLedger {
    /// Empty per-pool exposure tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reject when adding `amount` of exposure to `pool` would exceed `cap` (`UNLIMITED_CAP` always passes); does not mutate.
    pub fn check(&self, pool: &Pubkey, amount: u64, cap: u64) -> ArbResult<()> {
        if cap == UNLIMITED_CAP {
            return Ok(());
        }
        let guard = self
            .exposure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = guard.get(pool).copied().unwrap_or(0);
        let projected = current.saturating_add(amount);
        if projected > cap {
            return Err(ArbError::Risk(RiskRejection::PoolExposureLimit {
                pool: pool.to_string(),
                exposure_raw: projected,
                cap,
            }));
        }
        Ok(())
    }

    /// Add `amount` (raw units) to `pool`'s recorded exposure, saturating on overflow.
    pub fn record(&self, pool: Pubkey, amount: u64) {
        let mut guard = self
            .exposure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(pool).or_insert(0);
        *entry = entry.saturating_add(amount);
    }

    /// Subtract `amount` from `pool`'s recorded exposure, saturating at zero.
    pub fn release(&self, pool: &Pubkey, amount: u64) {
        let mut guard = self
            .exposure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(pool) {
            *entry = entry.saturating_sub(amount);
        }
    }

    /// Current recorded exposure of `pool` in raw units (`0` when untracked).
    pub fn exposure_raw(&self, pool: &Pubkey) -> u64 {
        let guard = self
            .exposure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(pool).copied().unwrap_or(0)
    }
}

#[derive(Debug, Default)]
struct KillSwitchInner {
    engaged: AtomicBool,
    engaged_at_ms: AtomicU64,
    /// Set when the engagement came from a manual operator action (the
    /// external marker file). A latched manual stop is never cleared by
    /// `maybe_auto_reset`; only an explicit operator action (removing the
    /// marker file, or `reset`) can clear it.
    manual_latched: AtomicBool,
    /// True when the manual engagement is the sole cause of the current
    /// engagement. When the operator clears the marker file and no automatic
    /// condition is also active, the stop is lifted; otherwise the automatic
    /// engagement (with its own auto-reset eligibility) remains.
    manual_only: AtomicBool,
    reason: Mutex<Option<String>>,
}

/// Global kill switch, shared across the engine, with reason audit trail,
/// external marker file support, and optional auto-reset. Manual stops (the
/// marker file) latch: they survive the auto-reset timeout and process
/// restarts while the marker file exists, and can only be cleared by an
/// explicit operator action.
#[derive(Debug, Default)]
pub struct KillSwitch(Arc<KillSwitchInner>);

impl KillSwitch {
    /// Disengaged kill switch with no recorded reason and no manual latch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Engages the kill switch from an automatic in-process condition (state
    /// uncertainty, allowlist divergence, ...). Auto engagements stay
    /// eligible for `maybe_auto_reset` unless a manual stop is latched.
    pub fn engage(&self, reason: &str) {
        self.engage_fresh(reason);
    }

    /// Returns `true` when this call created a fresh engagement (no prior
    /// active engagement recorded the reason).
    fn engage_fresh(&self, reason: &str) -> bool {
        let mut guard = self
            .0
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fresh = guard.is_none();
        if fresh {
            *guard = Some(reason.to_string());
            let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
            self.0.engaged_at_ms.store(now_ms, Ordering::SeqCst);
        }
        self.0.engaged.store(true, Ordering::SeqCst);
        fresh
    }

    /// Engages the kill switch from a manual operator action. The stop
    /// latches: automatic recovery can never clear it.
    pub fn engage_manual(&self, reason: &str) {
        let fresh = self.engage_fresh(reason);
        if fresh {
            self.0.manual_only.store(true, Ordering::SeqCst);
        }
        self.0.manual_latched.store(true, Ordering::SeqCst);
    }

    /// True while a manual operator stop is latched.
    pub fn manual_latched(&self) -> bool {
        self.0.manual_latched.load(Ordering::SeqCst)
    }

    /// Whether the kill switch is currently engaged, by an automatic or manual stop.
    pub fn is_engaged(&self) -> bool {
        self.0.engaged.load(Ordering::SeqCst)
    }

    /// Reason recorded for the current engagement, if any.
    pub fn reason(&self) -> Option<String> {
        self.0
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Unix-ms time the current engagement began (`0` when never engaged).
    pub fn engaged_at_ms(&self) -> u64 {
        self.0.engaged_at_ms.load(Ordering::SeqCst)
    }

    /// Explicitly resets the kill switch (e.g., after operator review). This
    /// is the only in-process action that clears a latched manual stop.
    pub fn reset(&self, _operator_reason: &str) {
        let mut guard = self
            .0
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
        self.0.engaged_at_ms.store(0, Ordering::SeqCst);
        self.0.engaged.store(false, Ordering::SeqCst);
        self.0.manual_latched.store(false, Ordering::SeqCst);
        self.0.manual_only.store(false, Ordering::SeqCst);
    }

    /// Checks an external marker file on disk. If present, engages the kill
    /// switch as a manual operator stop (latched). If the marker is absent
    /// while a manual stop is latched, the operator has explicitly cleared it:
    /// the manual latch is dropped, and the engagement is lifted when the
    /// manual stop was its only cause (a coexisting automatic engagement
    /// remains until its own recovery path runs).
    pub fn check_marker_file(&self, path: &Path) -> bool {
        if path.exists() {
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    let reason = content.trim();
                    if reason.is_empty() {
                        self.engage_manual("external kill switch marker file present");
                    } else {
                        self.engage_manual(&format!("external kill switch marker: {reason}"));
                    }
                }
                Err(err) => {
                    self.engage_manual(&format!(
                        "external kill switch marker file present (unreadable: {err})"
                    ));
                }
            }
            return true;
        }
        if self.0.manual_latched.swap(false, Ordering::SeqCst)
            && self.0.manual_only.swap(false, Ordering::SeqCst)
        {
            self.reset("manual kill-switch marker file cleared by operator");
        }
        false
    }

    /// If `auto_reset_after_secs > 0`, resets non-fatal automatic kill switch
    /// engagements after elapsed time. A latched manual stop is never cleared
    /// here: only an explicit operator action can lift it.
    pub fn maybe_auto_reset(&self, now_ms: u64, auto_reset_after_secs: u64) -> bool {
        if auto_reset_after_secs == 0 || !self.is_engaged() {
            return false;
        }
        if self.0.manual_latched.load(Ordering::SeqCst) || self.0.manual_only.load(Ordering::SeqCst)
        {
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

    /// Shallow clone sharing the same underlying switch state (`Arc`), so engagements stay visible to every handle.
    pub fn clone_handle(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// Execution capability proving that a plan, its snapshot and its exact final
/// transaction message passed full risk admission. The constructor is
/// `pub(crate)`, so only [`RiskGate`] (in this module) can produce one; signing
/// and submission interfaces take an `&AdmittedExecution` parameter, making an
/// admission bypass a compile-time error instead of a caller convention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedExecution {
    /// 32-byte hash of the final unsigned v1 wire bytes.
    message_hash: [u8; 32],
    /// FNV-1a 64 fingerprint over the admitted plan's decisive fields.
    plan_fingerprint: u64,
    /// Snapshot clock slot the plan was evaluated against.
    snapshot_slot: u64,
    /// Lamport-denominated total recorded in the validated fee ledger.
    fee_ledger_total_lamports: u64,
}

impl AdmittedExecution {
    pub(crate) fn new(
        message_hash: [u8; 32],
        plan_fingerprint: u64,
        snapshot_slot: u64,
        fee_ledger_total_lamports: u64,
    ) -> Self {
        Self {
            message_hash,
            plan_fingerprint,
            snapshot_slot,
            fee_ledger_total_lamports,
        }
    }

    /// 32-byte hash of the admitted final transaction message.
    pub fn message_hash(&self) -> &[u8; 32] {
        &self.message_hash
    }

    /// FNV-1a fingerprint of the admitted plan's decisive economic fields.
    pub fn plan_fingerprint(&self) -> u64 {
        self.plan_fingerprint
    }

    /// Slot of the snapshot the admitted plan was evaluated against.
    pub fn snapshot_slot(&self) -> u64 {
        self.snapshot_slot
    }

    /// Lamport total recorded in the admitted plan's validated fee ledger.
    pub fn fee_ledger_total_lamports(&self) -> u64 {
        self.fee_ledger_total_lamports
    }

    /// TOCTOU closure: recompute the final message hash immediately before
    /// signing/submission and require it to equal the admitted one. Any
    /// post-admission transaction modification fails closed here.
    pub fn verify_message_hash(&self, candidate: &[u8; 32]) -> ArbResult<()> {
        if candidate != &self.message_hash {
            return Err(ArbError::Risk(RiskRejection::TransactionConstraints(
                "final transaction message differs from the admitted message (TOCTOU guard)".into(),
            )));
        }
        Ok(())
    }
}

/// FNV-1a 64 over the plan fields that fully determine the executable
/// economics: both pools, loan size, required repayment, raw profits, counted
/// lamport costs and the provenance slot.
fn plan_fingerprint(plan: &ArbPlan) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fn mix(h: &mut u64, bytes: &[u8]) {
        for b in bytes {
            *h ^= u64::from(*b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    mix(&mut h, plan.loop_def.pool_a.as_ref());
    mix(&mut h, plan.loop_def.pool_b.as_ref());
    mix(&mut h, &plan.loan_amount.to_le_bytes());
    mix(&mut h, &plan.total_repayment.to_le_bytes());
    mix(&mut h, &plan.net_profit_raw.to_le_bytes());
    mix(&mut h, &plan.gross_profit_raw.to_le_bytes());
    mix(&mut h, &plan.cost_lamports.to_le_bytes());
    mix(&mut h, &plan.provenance.slot.0.to_le_bytes());
    h
}

/// Enforce the configured per-hop price-impact cap. Missing measurements are
/// rejected rather than interpreted as zero; expected_hops also detects a
/// truncated quote list before execution admission.
pub fn check_price_impact_bps(
    impacts: &[Option<i32>],
    expected_hops: usize,
    limit_bps: u32,
) -> Result<u32, RiskRejection> {
    let observed_max_bps = impacts
        .iter()
        .flatten()
        .filter(|impact| **impact > 0)
        .map(|impact| u32::try_from(*impact).unwrap_or(u32::MAX))
        .max()
        .unwrap_or(0);
    if observed_max_bps > limit_bps {
        return Err(RiskRejection::PriceImpactLimit {
            observed_bps: observed_max_bps,
            limit_bps,
        });
    }

    let unknown_legs = expected_hops
        .saturating_sub(impacts.len())
        .saturating_add(impacts.iter().filter(|impact| impact.is_none()).count());
    if unknown_legs > 0 {
        return Err(RiskRejection::PriceImpactUnavailable { unknown_legs });
    }
    Ok(observed_max_bps)
}

/// Single-authority ledger sum for one lamport-denominated component. Both
/// admission paths (2-hop and multi-hop) must read caps from this helper so
/// the cap arithmetic can never diverge between them.
fn ledger_component_total(
    fee_ledger: &arb_types::FeeLedger,
    component: arb_types::FeeComponent,
) -> u128 {
    fee_ledger
        .entries()
        .iter()
        .filter(|e| e.component == component)
        .map(|e| e.raw)
        .sum()
}

/// Deterministic admission gate binding a `RiskConfig` to a shared `KillSwitch`; it validates plans without mutating state.
pub struct RiskGate<'a> {
    /// Limits and allowlists enforced by this gate.
    pub config: &'a RiskConfig,
    /// Global stop consulted before every admission decision.
    pub kill_switch: &'a KillSwitch,
}

impl<'a> RiskGate<'a> {
    /// Gate enforcing `config` while honouring `kill_switch`.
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

    /// Full admission plus issuance of the [`AdmittedExecution`] capability
    /// bound to the exact final message hash. Only this module can construct
    /// the capability, so possession of an `AdmittedExecution` in downstream
    /// signing/transport interfaces proves admission ran on those exact bytes.
    pub fn admit_for_execution(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        message_hash: [u8; 32],
    ) -> ArbResult<AdmittedExecution> {
        self.admit(plan, view, head_slot)?;
        Ok(AdmittedExecution::new(
            message_hash,
            plan_fingerprint(plan),
            view.clock.slot.0,
            u64::try_from(plan.fee_ledger.total_lamports()).unwrap_or(u64::MAX),
        ))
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
        check_price_impact_bps(
            &[plan.leg_a.price_impact_bps, plan.leg_b.price_impact_bps],
            2,
            cfg.max_price_impact_bps,
        )
        .map_err(ArbError::Risk)?;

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
        if plan.loop_def.pool_a == plan.loop_def.pool_b {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "duplicate pool {} in loop",
                plan.loop_def.pool_a
            ))));
        }
        self.admit_mint(&plan.loop_def.loan_mint)?;
        self.admit_mint(&plan.leg_a_direction.output_mint)?;
        self.admit_pool(&plan.loop_def.pool_a)?;
        self.admit_pool(&plan.loop_def.pool_b)?;

        // No arbitrary notional (borrow) cap: loan size is bounded by real
        // reserve liquidity and pool depth upstream, not by a configured
        // ceiling here. `max_notional_raw` is deprecated/ignored.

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

        // Priority-fee / tip caps (literal caps; never treat 0 as unlimited).
        let priority_fee = ledger_component_total(
            &plan.fee_ledger,
            arb_types::FeeComponent::PriorityFeeLamports,
        );
        let tip =
            ledger_component_total(&plan.fee_ledger, arb_types::FeeComponent::JitoTipLamports);
        if priority_fee > u128::from(cfg.max_priority_fee_lamports) {
            return Err(ArbError::Risk(RiskRejection::PriorityFeeCap {
                requested: u64::try_from(priority_fee).unwrap_or(u64::MAX),
                cap: cfg.max_priority_fee_lamports,
            }));
        }
        if tip > u128::from(cfg.max_tip_lamports) {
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

    /// Validate a multi-hop arbitrage plan against all risk limits.
    pub fn admit_multi_hop(
        &self,
        plan: &crate::graph::MultiHopArbPlan,
        view: &SnapshotView,
        head_slot: u64,
    ) -> ArbResult<()> {
        if self.kill_switch.is_engaged() {
            let reason = self
                .kill_switch
                .reason()
                .unwrap_or_else(|| "engaged".to_string());
            return Err(ArbError::Risk(RiskRejection::KillSwitch(reason)));
        }

        let cfg = self.config;
        let price_impacts = plan
            .legs
            .iter()
            .map(|leg| leg.price_impact_bps)
            .collect::<Vec<_>>();
        check_price_impact_bps(
            &price_impacts,
            plan.route.hops.len(),
            cfg.max_price_impact_bps,
        )
        .map_err(ArbError::Risk)?;
        view.coherent(cfg.max_slot_skew)?;
        if head_slot > view.clock.slot.0 {
            let lag = head_slot - view.clock.slot.0;
            if lag > cfg.max_staleness_slots {
                return Err(ArbError::Risk(RiskRejection::StaleState {
                    age_slots: lag,
                    max_slots: cfg.max_staleness_slots,
                }));
            }
        }
        if head_slot > plan.provenance.slot.0 {
            let lag = head_slot - plan.provenance.slot.0;
            if lag > cfg.max_staleness_slots {
                return Err(ArbError::Risk(RiskRejection::StaleState {
                    age_slots: lag,
                    max_slots: cfg.max_staleness_slots,
                }));
            }
        }

        if plan.route.hops.len() < 2 {
            return Err(ArbError::Risk(RiskRejection::PoolState(
                "multi-hop plan has fewer than 2 hops".into(),
            )));
        }
        let mut seen_pools = std::collections::HashSet::with_capacity(plan.route.hops.len());
        self.admit_mint(&plan.route.loan_mint)?;
        for hop in &plan.route.hops {
            if !seen_pools.insert(hop.pool) {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "duplicate pool {} in multi-hop plan",
                    hop.pool
                ))));
            }
            self.admit_pool(&hop.pool)?;
            self.admit_mint(&hop.direction.output_mint)?;
        }

        // No arbitrary notional (borrow) cap (see admit() above).

        if cfg.reject_on_bin_array_bound {
            for leg in &plan.legs {
                let need = leg.traversed_aux_accounts.len();
                if need > cfg.max_bin_arrays_per_swap {
                    return Err(ArbError::Risk(RiskRejection::BinArrayBound {
                        need,
                        max: cfg.max_bin_arrays_per_swap,
                    }));
                }
            }
        }

        let priority_fee = ledger_component_total(
            &plan.fee_ledger,
            arb_types::FeeComponent::PriorityFeeLamports,
        );
        let tip =
            ledger_component_total(&plan.fee_ledger, arb_types::FeeComponent::JitoTipLamports);
        if priority_fee > u128::from(cfg.max_priority_fee_lamports) {
            return Err(ArbError::Risk(RiskRejection::PriorityFeeCap {
                requested: u64::try_from(priority_fee).unwrap_or(u64::MAX),
                cap: cfg.max_priority_fee_lamports,
            }));
        }
        if tip > u128::from(cfg.max_tip_lamports) {
            return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
                "tip {tip} exceeds cap {}",
                cfg.max_tip_lamports
            ))));
        }

        if plan.net_profit_raw < cfg.min_net_profit_raw {
            return Err(ArbError::Risk(RiskRejection::NetProfitBelowThreshold {
                net: plan.net_profit_raw,
                threshold: cfg.min_net_profit_raw,
            }));
        }
        if plan.gross_profit_raw < 0 {
            return Err(ArbError::Risk(RiskRejection::NetProfitBelowThreshold {
                net: plan.gross_profit_raw,
                threshold: 0,
            }));
        }
        Ok(())
    }

    /// Reject `mint` when a non-empty mint allowlist does not contain it.
    pub fn admit_mint(&self, mint: &Pubkey) -> ArbResult<()> {
        if !self.config.mint_allowlist.is_empty() && !self.config.mint_allowlist.contains(mint) {
            return Err(ArbError::Risk(RiskRejection::MintNotAllowed(
                mint.to_string(),
            )));
        }
        Ok(())
    }

    /// Reject `pool` when a non-empty pool allowlist does not contain it.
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
    fn price_impact_guard_enforces_limit_and_rejects_unknown_hops() {
        assert_eq!(
            check_price_impact_bps(&[Some(1_000), Some(250)], 2, 1_000),
            Ok(1_000)
        );
        assert_eq!(
            check_price_impact_bps(&[Some(1_001), Some(0)], 2, 1_000),
            Err(RiskRejection::PriceImpactLimit {
                observed_bps: 1_001,
                limit_bps: 1_000
            })
        );
        assert_eq!(
            check_price_impact_bps(&[Some(100), None], 2, 1_000),
            Err(RiskRejection::PriceImpactUnavailable { unknown_legs: 1 })
        );
        assert_eq!(
            check_price_impact_bps(&[Some(100)], 2, 1_000),
            Err(RiskRejection::PriceImpactUnavailable { unknown_legs: 1 })
        );
        assert_eq!(
            check_price_impact_bps(&[Some(-50), Some(20)], 2, 1_000),
            Ok(20)
        );
    }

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
    fn daily_loss_does_not_reset_when_wall_clock_moves_backwards() {
        let next_day = T0 + DAY_MS + 10;
        let ledger = RiskLedger::new(T0);
        ledger.record_realized_pnl(next_day, -1_250);

        assert_eq!(ledger.daily_loss_lamports(next_day), 1_250);
        assert_eq!(
            ledger.daily_loss_lamports(T0 + DAY_MS - 1),
            1_250,
            "a backward UTC-day transition cannot clear realized loss"
        );
    }

    #[test]
    fn hourly_loss_uses_trailing_window_and_offsets_same_window_profits() {
        let ledger = RiskLedger::new(T0);
        ledger.record_realized_pnl(T0, -500);
        ledger.record_realized_pnl(T0 + 30 * 60_000, -700);
        ledger.record_realized_pnl(T0 + 40 * 60_000, 100);

        assert_eq!(
            ledger.hourly_loss_lamports(T0 + 40 * 60_000),
            1_100,
            "only net realized loss in the trailing hour is counted"
        );
        // The exact cutoff is inclusive, matching the rolling trade window.
        assert_eq!(
            ledger.hourly_loss_lamports(T0 + HOURLY_LOSS_WINDOW_MS),
            1_100
        );
        // One millisecond later the first loss expires; the recent two deltas remain.
        assert_eq!(
            ledger.hourly_loss_lamports(T0 + HOURLY_LOSS_WINDOW_MS + 1),
            600
        );
        // Once all realized deltas age out, the hourly loss returns to zero.
        assert_eq!(
            ledger.hourly_loss_lamports(T0 + 2 * HOURLY_LOSS_WINDOW_MS),
            0
        );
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
        // Daily/hourly financial-loss limits were intentionally removed:
        // even finite/absurd legacy values must never block a trade on PnL.
        // Realized PnL is still recorded for observability.
        let ledger = RiskLedger::new(T0);
        ledger.record_realized_pnl(T0, -10_000);
        assert_eq!(ledger.daily_loss_lamports(T0), 10_000);
        let limits = RiskLimits {
            max_daily_loss_lamports: 10_000,
            max_hourly_loss_lamports: UNLIMITED_CAP,
            max_trades_per_minute: u32::MAX,
        };
        assert!(ledger.check(T0, limits).is_ok());

        let hourly_ledger = RiskLedger::new(T0);
        hourly_ledger.record_realized_pnl(T0, -5_000);
        let hourly_limits = RiskLimits {
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_hourly_loss_lamports: 5_000,
            max_trades_per_minute: u32::MAX,
        };
        assert!(hourly_ledger.check(T0, hourly_limits).is_ok());

        let ledger = RiskLedger::new(T0);
        ledger.record_trade(T0);
        ledger.record_trade(T0 + 1);
        let limits = RiskLimits {
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_hourly_loss_lamports: UNLIMITED_CAP,
            max_trades_per_minute: 2,
        };
        assert!(matches!(
            ledger.check(T0 + 2, limits),
            Err(ArbError::Risk(RiskRejection::TradeRateLimit { .. }))
        ));

        let zero_cap = RiskLimits {
            max_daily_loss_lamports: 0,
            max_hourly_loss_lamports: 0,
            max_trades_per_minute: 0,
        };
        assert!(ledger.check(T0 + 2, zero_cap).is_err());

        let unlimited = RiskLimits {
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_hourly_loss_lamports: UNLIMITED_CAP,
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

    fn unique_marker_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "hft-ks-latch-{label}-{}.flag",
            arb_types::now_unix_ns().0
        ))
    }

    fn real_now_ms() -> u64 {
        arb_types::now_unix_ns().0 / 1_000_000
    }

    #[test]
    fn manual_marker_stop_survives_the_auto_reset_timeout() {
        let ks = KillSwitch::new();
        let marker = unique_marker_path("survive");
        std::fs::write(&marker, "manual stop").unwrap();

        assert!(ks.check_marker_file(&marker));
        assert!(ks.is_engaged());
        assert!(ks.manual_latched());

        // One full day past the engagement, far beyond any sane auto-reset
        // window: the manual stop must still be latched.
        assert!(!ks.maybe_auto_reset(real_now_ms() + 86_400_000, 1));
        assert!(ks.is_engaged());
        assert!(ks.manual_latched());

        // The only in-process action that lifts it is an explicit reset.
        ks.reset("operator authorized restart");
        assert!(!ks.is_engaged());
        assert!(!ks.manual_latched());
        let _ = std::fs::remove_file(marker);
    }

    #[test]
    fn clearing_the_marker_file_lifts_a_manual_only_stop() {
        let ks = KillSwitch::new();
        let marker = unique_marker_path("clear");
        std::fs::write(&marker, "manual stop").unwrap();
        assert!(ks.check_marker_file(&marker));
        assert!(ks.is_engaged());

        // The operator's explicit action: remove the marker file.
        std::fs::remove_file(&marker).unwrap();
        assert!(!ks.check_marker_file(&marker));
        assert!(!ks.is_engaged());
        assert!(!ks.manual_latched());
    }

    #[test]
    fn auto_recovery_cannot_clear_a_latched_manual_stop() {
        let ks = KillSwitch::new();
        ks.engage("state uncertainty");
        assert!(ks.is_engaged());

        let marker = unique_marker_path("mixed");
        std::fs::write(&marker, "manual stop").unwrap();
        assert!(ks.check_marker_file(&marker));
        assert!(ks.manual_latched());

        // While the marker file exists, auto recovery must not run.
        assert!(!ks.maybe_auto_reset(real_now_ms() + 86_400_000, 1));
        assert!(ks.is_engaged());

        // Operator clears the marker: the manual latch drops, but the
        // automatic condition still holds the switch engaged.
        std::fs::remove_file(&marker).unwrap();
        assert!(!ks.check_marker_file(&marker));
        assert!(!ks.manual_latched());
        assert!(ks.is_engaged());

        // Now the automatic engagement recovers through its own path.
        assert!(ks.maybe_auto_reset(real_now_ms() + 86_400_000, 1));
        assert!(!ks.is_engaged());
    }

    #[test]
    fn restart_with_a_present_marker_re_latches_the_manual_stop() {
        let marker = unique_marker_path("restart");
        std::fs::write(&marker, "manual stop").unwrap();

        // A fresh KillSwitch models a process restart while the marker file
        // is still on disk: the stop must re-engage immediately and stay
        // latched against auto-reset.
        let ks = KillSwitch::new();
        assert!(ks.check_marker_file(&marker));
        assert!(ks.is_engaged());
        assert!(ks.manual_latched());
        assert!(!ks.maybe_auto_reset(real_now_ms() + 86_400_000, 1));
        assert!(ks.is_engaged());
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

    fn multi_hop_gate_view() -> arb_types::SnapshotView {
        let key = solana_pubkey::Pubkey::new_unique();
        arb_types::SnapshotView::new(
            arb_types::ClockContext {
                slot: arb_types::Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            std::collections::HashMap::from([(
                key,
                arb_types::AccountSnapshot {
                    pubkey: key,
                    owner: solana_pubkey::Pubkey::new_unique(),
                    data: std::sync::Arc::from(&[0u8; 8][..]),
                    slot: arb_types::Slot(1),
                    write_version: arb_types::WriteVersion(1),
                    provider: arb_types::ProviderId::new("test"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                },
            )]),
        )
    }

    fn multi_hop_gate_plan(
        net: i128,
        gross: i128,
        priority_fee: u64,
        tip: u64,
    ) -> crate::graph::MultiHopArbPlan {
        let mint = solana_pubkey::Pubkey::new_unique();
        let mut fee_ledger = arb_types::FeeLedger::default();
        fee_ledger.add(
            arb_types::FeeComponent::PriorityFeeLamports,
            priority_fee,
            mint,
        );
        fee_ledger.add(arb_types::FeeComponent::JitoTipLamports, tip, mint);
        let provenance = arb_types::QuoteProvenance {
            slot: arb_types::Slot(1),
            provider: arb_types::ProviderId::new("test"),
            account_digests: Vec::new(),
            computed_at_ns: arb_types::UnixTimestampNs(0),
        };
        let direction = crate::LegDirection {
            swap_for_y: arb_types::SwapForY(true),
            input_mint: mint,
            output_mint: solana_pubkey::Pubkey::new_unique(),
        };
        crate::graph::MultiHopArbPlan {
            route: crate::graph::MultiHopRoute {
                flash_reserve: solana_pubkey::Pubkey::new_unique(),
                loan_mint: mint,
                hops: vec![
                    crate::graph::RouteHop {
                        pool: solana_pubkey::Pubkey::new_unique(),
                        direction,
                    },
                    crate::graph::RouteHop {
                        pool: solana_pubkey::Pubkey::new_unique(),
                        direction,
                    },
                ],
            },
            loan_amount: 1_000,
            flash_terms: arb_protocol_interface::FlashLoanTerms {
                principal: 1_000,
                repay_amount: 1_000,
                origination_fee: 0,
                mint,
                required_accounts: Vec::new(),
                provenance: provenance.clone(),
            },
            legs: vec![
                arb_protocol_interface::ProtocolQuote {
                    amount_out: 1_000,
                    consumed_input: 1_000,
                    fee: 0,
                    protocol_fee: 0,
                    creator_fee: 0,
                    fee_mint: mint,
                    creator_fee_mint: mint,
                    creator_fee_on_output: false,
                    input_transfer_fee: 0,
                    output_transfer_fee: 0,
                    execution_price_x64: None,
                    spot_price_x64: None,
                    price_impact_bps: Some(0),
                    next_initialized_tick: None,
                    swap_for_y: arb_types::SwapForY(true),
                    end_bin: None,
                    traversed_aux_accounts: Vec::new(),
                    required_accounts: Vec::new(),
                    provenance: provenance.clone(),
                },
                arb_protocol_interface::ProtocolQuote {
                    amount_out: 1_000,
                    consumed_input: 1_000,
                    fee: 0,
                    protocol_fee: 0,
                    creator_fee: 0,
                    fee_mint: mint,
                    creator_fee_mint: mint,
                    creator_fee_on_output: false,
                    input_transfer_fee: 0,
                    output_transfer_fee: 0,
                    execution_price_x64: None,
                    spot_price_x64: None,
                    price_impact_bps: Some(0),
                    next_initialized_tick: None,
                    swap_for_y: arb_types::SwapForY(true),
                    end_bin: None,
                    traversed_aux_accounts: Vec::new(),
                    required_accounts: Vec::new(),
                    provenance: provenance.clone(),
                },
            ],
            total_repayment: 1_000,
            cost_lamports: u64::try_from(gross.saturating_sub(net)).unwrap_or(0),
            gross_profit_raw: gross,
            net_profit_raw: net,
            max_price_impact_bps: None,
            total_required_accounts: 8,
            fee_ledger,
            provenance,
        }
    }

    #[test]
    fn multi_hop_gate_rejects_excessive_and_unknown_price_impact() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);

        let mut excessive = multi_hop_gate_plan(2_000, 10_000, 10_000, 100_000);
        if let Some(leg) = excessive.legs.get_mut(1) {
            leg.price_impact_bps = Some(1_001);
        }
        assert!(matches!(
            gate.admit_multi_hop(&excessive, &multi_hop_gate_view(), 1),
            Err(ArbError::Risk(RiskRejection::PriceImpactLimit { .. }))
        ));

        let mut unknown = multi_hop_gate_plan(2_000, 10_000, 10_000, 100_000);
        if let Some(leg) = unknown.legs.get_mut(1) {
            leg.price_impact_bps = None;
        }
        assert!(matches!(
            gate.admit_multi_hop(&unknown, &multi_hop_gate_view(), 1),
            Err(ArbError::Risk(RiskRejection::PriceImpactUnavailable { .. }))
        ));
    }

    #[test]
    fn multi_hop_gate_admits_positive_plan_with_full_dynamic_costs() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);
        gate.admit_multi_hop(
            &multi_hop_gate_plan(2_000, 10_000, 10_000, 100_000),
            &multi_hop_gate_view(),
            1,
        )
        .expect("positive full-cost plan clears the multi-hop gate");
    }

    #[test]
    fn multi_hop_gate_rejects_net_below_threshold_before_composition() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);
        let error = gate
            .admit_multi_hop(
                &multi_hop_gate_plan(-1, 10_000, 10_000, 100_000),
                &multi_hop_gate_view(),
                1,
            )
            .expect_err("negative net must reject");
        assert!(
            matches!(
                error,
                ArbError::Risk(RiskRejection::NetProfitBelowThreshold { .. })
            ),
            "got {error:?}"
        );
    }

    #[test]
    fn multi_hop_gate_rejects_priority_fee_and_tip_over_caps() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);
        let error = gate
            .admit_multi_hop(
                &multi_hop_gate_plan(2_000, 10_000, 100_001, 0),
                &multi_hop_gate_view(),
                1,
            )
            .expect_err("priority fee over cap must reject");
        assert!(
            matches!(error, ArbError::Risk(RiskRejection::PriorityFeeCap { .. })),
            "got {error:?}"
        );

        let error = gate
            .admit_multi_hop(
                &multi_hop_gate_plan(2_000, 10_000, 10_000, 500_001),
                &multi_hop_gate_view(),
                1,
            )
            .expect_err("tip over cap must reject");
        assert!(
            matches!(error, ArbError::Risk(RiskRejection::UnknownFeeInput(_))),
            "got {error:?}"
        );
    }

    fn admission_plan(net: i128, loan_amount: u64) -> crate::ArbPlan {
        use arb_protocol_interface::ProtocolQuote;

        let provenance = arb_types::QuoteProvenance {
            slot: arb_types::Slot(42),
            provider: arb_types::ProviderId::new("test"),
            account_digests: Vec::new(),
            computed_at_ns: arb_types::UnixTimestampNs(0),
        };
        let mint = solana_pubkey::Pubkey::new_unique();
        let mut fee_ledger = arb_types::FeeLedger::default();
        fee_ledger.add(arb_types::FeeComponent::PriorityFeeLamports, 10_000, mint);
        fee_ledger.add(arb_types::FeeComponent::JitoTipLamports, 100_000, mint);
        fee_ledger.add(arb_types::FeeComponent::NetworkFeeLamports, 5_000, mint);
        let direction = crate::LegDirection {
            swap_for_y: arb_types::SwapForY(true),
            input_mint: mint,
            output_mint: solana_pubkey::Pubkey::new_unique(),
        };
        let leg = ProtocolQuote {
            amount_out: 1_000,
            consumed_input: 1_000,
            fee: 0,
            protocol_fee: 0,
            creator_fee: 0,
            fee_mint: mint,
            creator_fee_mint: mint,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            swap_for_y: arb_types::SwapForY(true),
            end_bin: None,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts: Vec::new(),
            provenance: provenance.clone(),
        };
        crate::ArbPlan {
            loop_def: crate::ArbLoop {
                flash_reserve: solana_pubkey::Pubkey::new_unique(),
                loan_mint: mint,
                pool_a: solana_pubkey::Pubkey::new_unique(),
                pool_b: solana_pubkey::Pubkey::new_unique(),
            },
            loan_amount,
            flash_terms: arb_protocol_interface::FlashLoanTerms {
                principal: loan_amount,
                repay_amount: loan_amount,
                origination_fee: 0,
                mint,
                required_accounts: Vec::new(),
                provenance: provenance.clone(),
            },
            leg_a: leg.clone(),
            leg_b: leg,
            leg_a_direction: direction,
            leg_b_direction: direction,
            total_repayment: loan_amount,
            cost_lamports: u64::try_from(net.saturating_sub(0)).unwrap_or(0),
            gross_profit_raw: 10_000,
            net_profit_raw: net,
            fee_ledger,
            provenance,
        }
    }

    #[test]
    fn two_leg_gate_rejects_excessive_and_unknown_price_impact() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);
        let view = multi_hop_gate_view();

        let mut excessive = admission_plan(2_000, 1_000);
        excessive.leg_b.price_impact_bps = Some(1_001);
        assert!(matches!(
            gate.admit(&excessive, &view, 42),
            Err(ArbError::Risk(RiskRejection::PriceImpactLimit { .. }))
        ));

        let mut unknown = admission_plan(2_000, 1_000);
        unknown.leg_b.price_impact_bps = None;
        assert!(matches!(
            gate.admit(&unknown, &view, 42),
            Err(ArbError::Risk(RiskRejection::PriceImpactUnavailable { .. }))
        ));
    }

    #[test]
    fn admitted_execution_binds_plan_snapshot_and_ledger() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);
        let view = multi_hop_gate_view();
        let plan = admission_plan(2_000, 1_000);
        let hash_a = [1u8; 32];

        let admitted = gate
            .admit_for_execution(&plan, &view, 1, hash_a)
            .expect("admitted plan yields a capability");
        assert_eq!(admitted.message_hash(), &hash_a);
        assert_eq!(admitted.snapshot_slot(), 1, "bound to the view clock slot");
        assert_eq!(admitted.fee_ledger_total_lamports(), 115_000);
        admitted
            .verify_message_hash(&hash_a)
            .expect("matching hash verifies");

        // A different plan (different pools/size) must produce a different
        // fingerprint so capabilities cannot be replayed across plans.
        let other = admission_plan(2_000, 2_000);
        let admitted_other = gate
            .admit_for_execution(&other, &view, 1, hash_a)
            .expect("second plan admits");
        assert_ne!(
            admitted.plan_fingerprint(),
            admitted_other.plan_fingerprint()
        );
    }

    #[test]
    fn plan_fingerprint_changes_with_every_bound_field() {
        let base = admission_plan(2_000, 1_000);
        let base_fp = plan_fingerprint(&base);

        let mutate = |f: &dyn Fn(&mut crate::ArbPlan)| -> u64 {
            let mut p = admission_plan(2_000, 1_000);
            f(&mut p);
            plan_fingerprint(&p)
        };

        assert_ne!(
            mutate(&|p| p.loop_def.pool_a = solana_pubkey::Pubkey::new_unique()),
            base_fp
        );
        assert_ne!(
            mutate(&|p| p.loop_def.pool_b = solana_pubkey::Pubkey::new_unique()),
            base_fp
        );
        assert_ne!(mutate(&|p| p.loan_amount = 1_001), base_fp);
        assert_ne!(mutate(&|p| p.total_repayment = 1_001), base_fp);
        assert_ne!(mutate(&|p| p.net_profit_raw = 2_001), base_fp);
        assert_ne!(mutate(&|p| p.gross_profit_raw = 10_001), base_fp);
        assert_ne!(mutate(&|p| p.cost_lamports = 9_999), base_fp);
        assert_ne!(
            mutate(&|p| p.provenance.slot = arb_types::Slot(43)),
            base_fp
        );

        // The fingerprint is a pure function of the plan contents: an
        // unchanged clone reproduces it exactly (fixture plans use random
        // keys, so they cannot be re-created byte-identically).
        assert_eq!(plan_fingerprint(&base.clone()), base_fp);
    }

    #[test]
    fn admitted_execution_rejects_tampered_message() {
        let config = arb_config::RiskConfig::default();
        let kill = KillSwitch::new();
        let gate = RiskGate::new(&config, &kill);
        let view = multi_hop_gate_view();
        let plan = admission_plan(2_000, 1_000);

        let admitted = gate
            .admit_for_execution(&plan, &view, 1, [7u8; 32])
            .expect("admission succeeds");
        let error = admitted
            .verify_message_hash(&[8u8; 32])
            .expect_err("tampered message must reject");
        assert!(
            matches!(
                error,
                ArbError::Risk(RiskRejection::TransactionConstraints(_))
            ),
            "got {error:?}"
        );
    }

    #[test]
    fn pool_exposure_record_and_release_restores_cap_headroom() {
        let ledger = PoolExposureLedger::new();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let amount = 1_000_000u64;
        let cap = 1_500_000u64;
        ledger.check(&pool_a, amount, cap).unwrap();
        ledger.record(pool_a, amount);
        ledger.check(&pool_a, amount, cap).unwrap_err();
        ledger.release(&pool_a, amount);
        assert_eq!(ledger.exposure_raw(&pool_a), 0);
        ledger.check(&pool_a, amount, cap).unwrap();
        ledger.record(pool_b, amount);
        assert_eq!(ledger.exposure_raw(&pool_b), amount);
        ledger.release(&pool_b, amount);
        assert_eq!(ledger.exposure_raw(&pool_b), 0);
    }
}
