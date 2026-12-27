//! Engine orchestration: account store -> coherent view -> analytical sizing ->
//! risk gate -> composition -> sealing -> simulation-first execution.
//!
//! The engine is pure orchestration: every protocol decision lives in the
//! adapters, every math decision in `arb-strategy`, every safety decision in
//! the risk gate and executor. Each cycle is driven by injected transports, so
//! the whole pipeline is testable offline against fixtures.

use crate::funnel::DiscoveryFunnel;
use crate::landing::LandingTracker;
use crate::loop_eval::{breakdown_from_plan, landing_ev_score_parts, PreparedLoop};
use crate::tip_floor::{
    clamp_tip_to_floor, select_jito_tip, JitoTipDecision, JitoTipStrategy, TipFloorSource,
};
use crate::{BlockhashContext, ExecutionOutcome, Executor};
use arb_config::{ComputeUnitLimitMode, RiskConfig, StrategyConfig, MIN_LOAN_AMOUNT};
use arb_errors::{ArbError, ArbResult, SimulationError};
use arb_protocol_interface::{DexAdapter, DiscoveredKeys, FlashLoanSource, ProtocolQuote};
use arb_state::AccountStore;
use arb_strategy::costs::{
    validate_oracle_quote, OracleQuote, PriceOracle, StaticConfigOracle, WSOL_MINT,
};
use arb_strategy::evaluation::dynamic_tip_lamports;
use arb_strategy::graph::{
    converge_multi_hop_tip_with_sizing_scored_and_impact_limit, MultiHopRoute, MAX_ROUTE_HOPS,
};
use arb_strategy::optimizer::SizingBounds;
use arb_strategy::risk::{PoolExposureLedger, RiskGate, RiskLedger, RiskLimits};
use arb_strategy::tx_limits::TxExecutionLimits;
use arb_strategy::{ArbLoop, ExternalCosts};
use arb_tx::{
    compose_flash_arb_with_options, compose_multi_hop_flash_arb, seal_message_v1, ComposeOptions,
    ComposedFlashArb, FlashArbAccounts, MultiHopFlashArbAccounts, SealedV1, TipTransfer,
    TxConstraints, V1Budget, BASE_FEE_LAMPORTS_PER_SIGNATURE, MAX_COMPUTE_UNIT_LIMIT,
    MIN_BUNDLE_TIP_LAMPORTS, TX_V1_MAX_ADDRESSES, TX_V1_MAX_SIZE,
};
use arb_types::{ClockContext, FeeEntry, OpportunityStage, SnapshotView, SwapForY};
use std::sync::Arc;
use std::time::Instant;

/// Upper bound on discovery->fetch rounds before a view is rejected. Discovery
/// can reveal new accounts (bitmap extensions, additional bin/tick arrays) only
/// after the previous round's accounts are present, so the key set must reach a
/// fixpoint; a non-converging set means the working set cannot be made coherent
/// and the loop must not be quoted on partial state.
const MAX_DISCOVERY_ROUNDS: usize = 8;

/// Exact-quote budget for ranking every ready multi-hop route before selecting
/// one for the full execution sizing pass.
const MULTI_HOP_PRESELECT_CANDIDATES: usize = 12;
/// Anti-spam priority-fee ceiling (lamports) when Jito bundle dispatch +
/// tipping is active, because bundle inclusion is decided by the Jito tip.
const BUNDLE_PRIORITY_FEE_ANTI_SPAM_LAMPORTS: u64 = 1_000;
/// Dynamic-tip convergence is deterministic and normally settles in 1-2
/// passes; bound pathological integer-rounding oscillations.
const MAX_DYNAMIC_TIP_SIZING_PASSES: usize = 4;

/// Derive a legal loan-size domain from the live reserve liquidity and the
/// operator's risk notional. Unknown reserve capacity is never treated as an
/// unbounded or zero-fee loan.
pub(crate) fn reserve_capped_sizing_bounds(
    min_loan_amount: u64,
    _max_notional_raw: u64,
    reserve_available: Option<u64>,
) -> ArbResult<SizingBounds> {
    let reserve_available = reserve_available.ok_or_else(|| {
        ArbError::Optimizer(
            "flash reserve available liquidity is unknown; refusing loan sizing".into(),
        )
    })?;
    // No arbitrary strategic borrow cap: the sizing domain tops out at the
    // reserve's real available liquidity. Pool depth, CU, loaded-accounts,
    // and transaction-size limits are enforced by the quote optimizer and
    // V1 builder downstream. `_max_notional_raw` is retained (ignored) for
    // call-site compatibility; a finite configured value must never shrink
    // the domain below real liquidity.
    let max_loan_amount = reserve_available;
    if min_loan_amount == 0 || min_loan_amount > max_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "no legal loan-size range: minimum {min_loan_amount}, reserve available {reserve_available}"
        )));
    }
    Ok(SizingBounds {
        min_loan_amount,
        max_loan_amount,
    })
}

/// Route selection must explore more than the minimum loan size, but stay
/// cheaper than the full execution sizing pass across all ready routes.
/// Keep multi-hop preselection bounded even when the execution optimizer uses
/// its adaptive/default budget. Zero means the default preselection budget.
/// Clamp operator-configured discovery convergence work to the documented
/// safety budget. Zero is treated as one round for legacy/deserialized configs;
/// config validation rejects zero on normal startup.
fn bounded_discovery_rounds(configured: usize) -> usize {
    configured.clamp(1, MAX_DISCOVERY_ROUNDS)
}

#[cfg(test)]
mod reserve_sizing_bounds_tests {
    use super::reserve_capped_sizing_bounds;

    #[test]
    fn loan_size_is_bounded_only_by_live_reserve_liquidity() {
        let by_reserve = reserve_capped_sizing_bounds(100, 1_000, Some(600)).expect("bounds");
        assert_eq!(by_reserve.min_loan_amount, 100);
        assert_eq!(by_reserve.max_loan_amount, 600);

        // A finite legacy configured notional must not shrink the domain
        // below real reserve liquidity (no arbitrary borrow cap).
        let by_reserve_only = reserve_capped_sizing_bounds(100, 500, Some(900)).expect("bounds");
        assert_eq!(by_reserve_only.max_loan_amount, 900);
    }

    #[test]
    fn unknown_or_insufficient_reserve_liquidity_fails_closed() {
        assert!(reserve_capped_sizing_bounds(100, 1_000, None).is_err());
        assert!(reserve_capped_sizing_bounds(100, 1_000, Some(99)).is_err());
        assert!(reserve_capped_sizing_bounds(100, 1_000, Some(0)).is_err());
    }
}

/// Fully wired engine over one flash-loan source and one DEX adapter.
pub struct Engine {
    pub dex: Arc<dyn DexAdapter>,
    pub flash: Arc<dyn FlashLoanSource>,
    pub store: Arc<AccountStore>,
    pub risk: RiskConfig,
    pub strategy: StrategyConfig,
    pub executor: Executor,
    /// Jito tip accounts; when the dynamic tip is positive, one of these is
    /// chosen pseudorandomly per cycle (by slot) for the trailing transfer.
    pub tip_accounts: Vec<solana_pubkey::Pubkey>,
    /// Landed-observation V1 priority-fee estimator: the single
    /// authoritative source of the V1 total priority fee. When absent
    /// (library/test engines), the configured flat V1 fallback applies.
    /// Per-CU sample conversion is never used.
    pub v1_priority_estimator: Option<Arc<crate::v1_priority::V1PriorityEstimator>>,
    /// Optional cached Jito market tip-floor source (lamports).
    pub tip_floor_source: Option<Arc<dyn TipFloorSource>>,
    /// Optional mutable risk ledger (daily loss + trade rate). When absent,
    /// only the stateless risk gate runs.
    pub risk_ledger: Option<Arc<RiskLedger>>,
    /// Measured fee-bucketed landing probability used only for candidate
    /// ranking. Admission remains exclusively controlled by the risk gate.
    pub landing_tracker: Option<Arc<LandingTracker>>,
    /// Observed slot cadence; widens the staleness floor dynamically on slow
    /// clusters while every other risk check stays at its configured value.
    pub slot_cadence: arb_strategy::slot_cadence::SlotCadenceEstimator,
    /// Optional freshness-bounded oracle for lamports -> loan_mint valuation.
    pub price_oracle: Option<Arc<dyn PriceOracle>>,
    /// Optional per-pool notional exposure ledger.
    pub pool_exposure: Option<Arc<PoolExposureLedger>>,
    /// Network base fee per signature and ceiling guard (A1 / F11).
    pub lamports_per_signature: u64,
    pub max_lamports_per_signature: u64,
    /// Optional Jito `jitodontfront` sandwich-protection account.
    pub dont_front_account: Option<solana_pubkey::Pubkey>,
    /// Optional set of WebSocket-confirmed account subscriptions shared with the
    /// runner so live unchanged accounts can be re-stamped at Clock slot.
    pub confirmed_live_keys:
        Option<Arc<std::sync::RwLock<std::collections::HashSet<solana_pubkey::Pubkey>>>>,
    /// Per-cycle discovery funnel counters (reset at cycle start).
    pub funnel: DiscoveryFunnel,
}

/// Exact token flow and fee components for one quoted DEX hop.
#[derive(Debug, Clone)]
pub struct HopQuoteReport {
    pub pool: solana_pubkey::Pubkey,
    pub input_mint: solana_pubkey::Pubkey,
    pub output_mint: solana_pubkey::Pubkey,
    pub amount_in_raw: u64,
    pub amount_out_raw: u64,
    pub fee_raw: u64,
    pub fee_mint: solana_pubkey::Pubkey,
    pub protocol_fee_raw: u64,
    pub creator_fee_raw: u64,
    pub creator_fee_mint: solana_pubkey::Pubkey,
    pub creator_fee_on_output: bool,
    pub input_transfer_fee_raw: u64,
    pub output_transfer_fee_raw: u64,
}

fn hop_quote_report(
    pool: solana_pubkey::Pubkey,
    input_mint: solana_pubkey::Pubkey,
    output_mint: solana_pubkey::Pubkey,
    quote: &ProtocolQuote,
) -> HopQuoteReport {
    HopQuoteReport {
        pool,
        input_mint,
        output_mint,
        amount_in_raw: quote.consumed_input,
        amount_out_raw: quote.amount_out,
        fee_raw: quote.fee,
        fee_mint: quote.fee_mint,
        protocol_fee_raw: quote.protocol_fee,
        creator_fee_raw: quote.creator_fee,
        creator_fee_mint: quote.creator_fee_mint,
        creator_fee_on_output: quote.creator_fee_on_output,
        input_transfer_fee_raw: quote.input_transfer_fee,
        output_transfer_fee_raw: quote.output_transfer_fee,
    }
}

/// One engine cycle result, with everything needed for observability.
#[derive(Debug, Clone)]
pub struct CycleReport {
    pub loop_def: ArbLoop,
    pub outcome: ExecutionOutcome,
    pub loan_amount: u64,
    pub flash_fee_raw: u64,
    pub total_repayment_raw: u64,
    pub hop_quotes: Vec<HopQuoteReport>,
    pub net_profit_raw: i128,
    pub gross_profit_raw: i128,
    /// Effective profit floor in raw loan-mint units after WSOL-equivalent conversion.
    pub min_required_profit_raw: i128,
    pub cost_lamports: u64,
    pub priority_fee_lamports: u64,
    pub tip_lamports: u64,
    pub candidates_evaluated: usize,
    pub candidates_infeasible: usize,
    pub optimization_elapsed_ns: u64,
    pub compose_simulate_elapsed_ns: u64,
    pub sign_send_elapsed_ns: u64,
    pub expected_p_land_bps: u16,
    pub measured_cu_limit: u32,
    pub expected_fee_entries: Vec<FeeEntry>,
    pub oracle_quote: Option<OracleQuote>,
    pub hop_count: usize,
}

/// Discovery evaluation plus optional execution report for one loop.
#[derive(Debug)]
pub struct RunOnceResult {
    pub discovery: crate::loop_eval::LoopEvaluationOutcome,
    pub report: Option<CycleReport>,
}

/// Oracle quote plus its derived lamport conversion price.
pub(crate) struct ResolvedOracleQuote {
    pub(crate) quote: Option<OracleQuote>,
    pub(crate) raw_per_lamport: Option<(u64, u64)>,
}

/// SplitMix64 finalizer: a cheap, well-distributed integer mix used to pick a
/// Jito tip account per cycle without an RNG dependency or any float math.
fn mix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Engine {
    pub fn new(
        dex: Arc<dyn DexAdapter>,
        flash: Arc<dyn FlashLoanSource>,
        store: Arc<AccountStore>,
        risk: RiskConfig,
        strategy: StrategyConfig,
        executor: Executor,
        tip_accounts: Vec<solana_pubkey::Pubkey>,
    ) -> Self {
        Self {
            dex,
            flash,
            store,
            risk,
            strategy,
            executor,
            tip_accounts,
            v1_priority_estimator: None,
            tip_floor_source: None,
            risk_ledger: None,
            landing_tracker: None,
            slot_cadence: arb_strategy::slot_cadence::SlotCadenceEstimator::default(),
            price_oracle: None,
            pool_exposure: None,
            lamports_per_signature: BASE_FEE_LAMPORTS_PER_SIGNATURE,
            max_lamports_per_signature: BASE_FEE_LAMPORTS_PER_SIGNATURE.saturating_mul(2),
            dont_front_account: None,
            confirmed_live_keys: None,
            funnel: DiscoveryFunnel::default(),
        }
    }

    /// Counts for the latest cycle: marginal-filter passes, exact sizes, and
    /// plans whose net profit clears `min_net_profit_raw`.
    pub fn discovery_funnel(&self) -> (u64, u64, u64) {
        self.funnel.legacy_triple()
    }

    pub fn funnel_snapshot(&self) -> crate::funnel::DiscoveryFunnelSnapshot {
        self.funnel.snapshot()
    }

    pub fn reset_discovery_funnel(&self) {
        self.funnel.reset();
    }

    pub fn with_price_oracle(mut self, oracle: Arc<dyn PriceOracle>) -> Self {
        self.price_oracle = Some(oracle);
        self
    }

    pub fn with_pool_exposure(mut self, ledger: Arc<PoolExposureLedger>) -> Self {
        self.pool_exposure = Some(ledger);
        self
    }

    pub fn with_signature_fee_policy(
        mut self,
        lamports_per_signature: u64,
        max_lamports_per_signature: u64,
    ) -> Self {
        self.lamports_per_signature = lamports_per_signature;
        self.max_lamports_per_signature = max_lamports_per_signature;
        self
    }

    pub fn with_dont_front_account(mut self, account: Option<solana_pubkey::Pubkey>) -> Self {
        self.dont_front_account = account;
        self
    }

    pub fn with_confirmed_live_keys(
        mut self,
        keys: Arc<std::sync::RwLock<std::collections::HashSet<solana_pubkey::Pubkey>>>,
    ) -> Self {
        self.confirmed_live_keys = Some(keys);
        self
    }

    /// Build a coherent [`SnapshotView`] over `keys` (plus optional keys),
    /// preferring [`AccountStore::bundle_live`] when WebSocket subscriptions
    /// are confirmed so unchanged accounts do not trip zero-skew rejection.
    pub fn bundle_keys(
        &self,
        keys: &[solana_pubkey::Pubkey],
        optional_keys: &[solana_pubkey::Pubkey],
        clock: ClockContext,
    ) -> ArbResult<SnapshotView> {
        if let Some(confirmed) = &self.confirmed_live_keys {
            let clock_id = solana_sdk::sysvar::clock::ID;
            let mut with_clock = Vec::with_capacity(keys.len() + 1);
            with_clock.push(clock_id);
            for key in keys {
                if *key != clock_id {
                    with_clock.push(*key);
                }
            }
            let guard = confirmed
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self
                .store
                .bundle_live(&with_clock, optional_keys, &clock_id, &guard, 0)
            {
                Ok(view) => return Ok(view),
                Err(ArbError::State(arb_errors::StateError::Uncertain))
                    if !self.store.is_uncertain() => {}
                Err(err) => return Err(err),
            }
        }
        // Optional accounts must never poison a coherent required bundle:
        // a stale optional snapshot hydrated by an earlier batch (minutes
        // and hundreds of slots old) previously made every same-slot
        // bundle reject as incoherent even though the required set was
        // fetched atomically this round. Include an optional key only
        // when its stored slot lies inside the required keys' slot range,
        // so inclusion can never widen the spread. Excluded optionals are
        // simply absent from the view; adapters that truly need them
        // reject at quote time with a classified missing-account reason.
        let mut fallback_keys = keys.to_vec();
        let required_slot_range = keys
            .iter()
            .filter_map(|key| self.store.get(key).map(|snap| snap.slot.0))
            .fold(None::<(u64, u64)>, |acc, slot| {
                Some(match acc {
                    None => (slot, slot),
                    Some((min, max)) => (min.min(slot), max.max(slot)),
                })
            });
        for key in optional_keys {
            if let Some(snap) = self.store.get(key) {
                let slot_consistent = match required_slot_range {
                    Some((min, max)) => (min..=max).contains(&snap.slot.0),
                    None => false,
                };
                if slot_consistent && !fallback_keys.contains(key) {
                    fallback_keys.push(*key);
                }
            }
        }
        self.store.bundle(
            &fallback_keys,
            clock,
            self.risk.max_slot_skew,
            self.effective_max_staleness_slots(),
        )
    }

    /// Current observed slot cadence EWMA in microseconds (M3 / Plan D2).
    pub fn cadence_us(&self) -> u64 {
        self.slot_cadence.cadence_us()
    }

    /// Installs the landed-observation V1 priority-fee estimator as the
    /// authoritative V1 fee source (see `crate::v1_priority`).
    pub fn with_v1_priority_estimator(
        mut self,
        estimator: Arc<crate::v1_priority::V1PriorityEstimator>,
    ) -> Self {
        self.v1_priority_estimator = Some(estimator);
        self
    }

    /// Enables live Jito market tip-floor clamping for bundle tips.
    pub fn with_tip_floor_source(mut self, source: Arc<dyn TipFloorSource>) -> Self {
        self.tip_floor_source = Some(source);
        self
    }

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
    fn gate_jito_tip(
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

    /// Enables the mutable daily-loss and trade-rate ledger.
    pub fn with_risk_ledger(mut self, ledger: Arc<RiskLedger>) -> Self {
        self.risk_ledger = Some(ledger);
        self
    }

    /// Enables measured fee-bucketed landing probability for EV ranking.
    /// This never changes the independent risk-admission decision.
    pub fn with_landing_tracker(mut self, tracker: Arc<LandingTracker>) -> Self {
        self.landing_tracker = Some(tracker);
        self
    }

    /// Build a coherent view for one loop via a bounded discovery/fetch
    /// convergence loop: discover the working set, fetch it, re-discover from
    /// the new view, and repeat until the key set reaches a fixpoint (no new
    /// accounts) or `MAX_DISCOVERY_ROUNDS` is hit. A set that never converges
    /// is rejected so the loop is never quoted on partial pool state.
    /// Feed one clock observation into the cadence estimator. Call once per
    /// engine cycle with the freshly fetched consensus clock.
    pub fn observe_clock(&self, clock: ClockContext) {
        self.slot_cadence.observe(&clock);
    }

    /// Configured staleness floor widened by the measured slot cadence.
    /// Never below the configured value, capped at 4x on degraded clusters.
    pub fn effective_max_staleness_slots(&self) -> u64 {
        self.slot_cadence
            .effective_max_staleness_slots(self.risk.max_staleness_slots)
    }

    pub fn build_view(&self, loop_def: &ArbLoop, clock: ClockContext) -> ArbResult<SnapshotView> {
        let bootstrap_keys = [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ];
        let bootstrap = self.bundle_keys(&bootstrap_keys, &[], clock)?;

        let mut keys = self.discover_keys(loop_def, &bootstrap)?;
        let mut view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;

        let max_rounds = bounded_discovery_rounds(self.strategy.max_discovery_rounds);
        for _ in 0..max_rounds {
            let next_keys = self.discover_keys(loop_def, &view)?;
            if next_keys == keys {
                // Fixpoint: `view` was built from exactly this key set.
                return Ok(view);
            }
            keys = next_keys;
            view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;
        }

        Err(ArbError::Protocol(format!(
            "account discovery did not converge within {max_rounds} rounds for loop \
             (pools {}, {}); refusing to build a view from partial pool state",
            loop_def.pool_a, loop_def.pool_b
        )))
    }

    /// Discover the full working set (required + optional accounts) for one
    /// loop from a bootstrapped view. Public so transport layers can grow
    /// their subscription/fetch key set before running a cycle.
    pub fn discover_keys(
        &self,
        loop_def: &ArbLoop,
        bootstrap: &SnapshotView,
    ) -> ArbResult<DiscoveredKeys> {
        let mut keys = self.discover_keys_once(loop_def, bootstrap)?;
        let max_rounds = bounded_discovery_rounds(self.strategy.max_discovery_rounds);

        // Expand the bootstrap view with every dependency already present in
        // AccountStore, then re-run protocol discovery. This is essential for
        // adapters whose first pass returns a bitmap/extension account as
        // optional: once hydrated, that account reveals the directional
        // TickArrays required by the exact quote.
        for _ in 0..max_rounds {
            let mut available_required = vec![
                loop_def.flash_reserve,
                loop_def.loan_mint,
                loop_def.pool_a,
                loop_def.pool_b,
            ];
            available_required.extend(
                keys.required
                    .iter()
                    .filter(|key| self.store.get(key).is_some())
                    .copied(),
            );
            available_required.sort_unstable();
            available_required.dedup();
            // Present optional accounts are offered as optional (slot-
            // consistency filtered inside `bundle_keys`), so a stale
            // optional snapshot from an earlier hydration batch cannot
            // make the required bundle incoherent; fresh optionals still
            // expand discovery exactly as before.
            let available_optional: Vec<solana_pubkey::Pubkey> = keys
                .optional
                .iter()
                .filter(|key| self.store.get(key).is_some())
                .copied()
                .collect();
            let view = match self.bundle_keys(
                &available_required,
                &available_optional,
                bootstrap.clock,
            ) {
                Ok(view) => view,
                // Enrichment is best-effort: present-in-store keys may span
                // hydration batches at very different slots (initial
                // snapshot vs per-loop rebuild waves), which is incoherent
                // as a bundle but says nothing about the bootstrap-derived
                // key set. Return that set; HTTP fetch rounds unify the
                // slots and a later discovery call can enrich then.
                // Genuine missing/uncertain errors still propagate.
                Err(err @ ArbError::Snapshot(arb_types::SnapshotRejection::Incoherent { .. })) => {
                    tracing::debug!(
                        error = %err,
                        "discovery enrichment bundle incoherent; continuing with bootstrap-derived keys"
                    );
                    return Ok(keys);
                }
                Err(err) => return Err(err),
            };
            let next_keys = self.discover_keys_once(loop_def, &view)?;
            if next_keys == keys {
                return Ok(keys);
            }
            keys = next_keys;
        }

        Err(ArbError::Protocol(format!(
            "account discovery did not converge within {max_rounds} rounds for loop (pools {}, {}); refusing to quote partial dependencies",
            loop_def.pool_a, loop_def.pool_b
        )))
    }

    fn discover_keys_once(
        &self,
        loop_def: &ArbLoop,
        bootstrap: &SnapshotView,
    ) -> ArbResult<DiscoveredKeys> {
        let mut merged = DiscoveredKeys {
            required: self
                .flash
                .required_accounts(&loop_def.flash_reserve, bootstrap)?,
            optional: Vec::new(),
        };

        let pair_a = self.dex.pool_mints(&loop_def.pool_a, bootstrap)?;
        let swap_for_y_a = if pair_a.x == loop_def.loan_mint {
            SwapForY::X_TO_Y
        } else if pair_a.y == loop_def.loan_mint {
            SwapForY::Y_TO_X
        } else {
            return Err(ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            )));
        };
        let mid_mint = pair_a.other(&loop_def.loan_mint).ok_or_else(|| {
            ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            ))
        })?;

        for (pool, _input_mint, swap_for_y) in [
            (&loop_def.pool_a, &loop_def.loan_mint, swap_for_y_a),
            (&loop_def.pool_b, &mid_mint, {
                let pair_b = self.dex.pool_mints(&loop_def.pool_b, bootstrap)?;
                if pair_b.x == mid_mint {
                    SwapForY::X_TO_Y
                } else if pair_b.y == mid_mint {
                    SwapForY::Y_TO_X
                } else {
                    return Err(ArbError::Routing(format!(
                        "pool {}: mid mint {} is not a pool side",
                        loop_def.pool_b, mid_mint
                    )));
                }
            }),
        ] {
            let discovered = self
                .dex
                .discover_account_keys(pool, bootstrap, swap_for_y)?;
            merged.required.extend(discovered.required);
            merged.optional.extend(discovered.optional);
        }
        merged.required.sort_unstable();
        merged.required.dedup();
        merged.optional.sort_unstable();
        merged.optional.dedup();
        Ok(merged)
    }
    fn bundle_with_optionals(
        &self,
        keys: &DiscoveredKeys,
        bootstrap: &SnapshotView,
        clock: ClockContext,
    ) -> ArbResult<SnapshotView> {
        let _ = bootstrap;
        self.bundle_keys(&keys.required, &keys.optional, clock)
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

    /// Run one full cycle for `loop_def` and return the outcome, or `Ok(None)`
    /// when no profitable size exists (a normal, non-error condition).
    #[allow(clippy::too_many_arguments)]
    pub fn run_once(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        accounts: &FlashArbAccounts,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> ArbResult<RunOnceResult> {
        if self.executor.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before cycle".into(),
            )));
        }
        let mut evaluation = self.evaluate_loop_opportunity(loop_def, clock)?;
        let Some(prepared) = evaluation.prepared.take() else {
            return Ok(RunOnceResult {
                discovery: evaluation,
                report: None,
            });
        };

        let PreparedLoop {
            view,
            mut plan,
            mut priority_fee_lamports,
            tip_lamports,
            raw_per_lamport,
            min_required_profit_raw,
            oracle_quote,
            sizing: report,
            mut min_out_a,
            mut min_out_b,
            ..
        } = prepared;

        let constraints = TxConstraints {
            max_priority_fee_lamports: self.risk.max_priority_fee_lamports,
            max_tip_lamports: self.risk.max_tip_lamports,
            max_message_size: self.risk.max_message_size.min(TX_V1_MAX_SIZE),
        };
        let mut effective_risk = self.risk.clone();
        effective_risk.min_net_profit_raw = min_required_profit_raw;
        let limits = TxExecutionLimits::from(&effective_risk);
        let effective_staleness = self.effective_max_staleness_slots();

        let gated_tip_lamports = self.gate_jito_tip(
            tip_lamports,
            plan.gross_profit_raw,
            raw_per_lamport,
            limits.compute_unit_limit,
            arb_types::now_unix_ns().0 / 1_000_000,
        )?;
        // `gate_jito_tip` may raise the tip to the market floor after
        // `evaluate_loop_opportunity` already repriced and counted the
        // plan. Reprice immediately (all CU modes, not only Measured)
        // and revoke the funnel verdict if the gated tip breaks the
        // floor — otherwise execution proceeds on a stale net profit.
        if gated_tip_lamports != tip_lamports {
            let gated_costs = ExternalCosts {
                network_fee_lamports: self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports: gated_tip_lamports,
                raw_per_lamport,
            };
            plan.reprice_external_costs(&gated_costs)?;
            if plan.net_profit_raw <= 0 || plan.net_profit_raw < min_required_profit_raw {
                self.funnel.revoke_execution_eligible();
                evaluation.stage = OpportunityStage::ProfitCalculated;
                evaluation.breakdown = breakdown_from_plan(
                    &plan,
                    self.lamports_per_signature,
                    priority_fee_lamports,
                    gated_tip_lamports,
                    min_required_profit_raw,
                    plan.provenance.slot.0,
                    "below_min_profit_after_gated_tip_reprice",
                    Some(format!(
                        "gated-tip net profit {} below threshold {}",
                        plan.net_profit_raw, min_required_profit_raw
                    )),
                );
                return Ok(RunOnceResult {
                    discovery: evaluation,
                    report: None,
                });
            }
            (min_out_a, min_out_b) = limits.closing_min_outputs(&plan)?;
        }
        let tip_lamports = gated_tip_lamports;

        let tip = if tip_lamports > 0 {
            let len = u64::try_from(self.tip_accounts.len()).unwrap_or(1);
            let index =
                usize::try_from(mix64(clock.slot.0 ^ arb_types::now_unix_ns().0) % len.max(1))
                    .unwrap_or(0);
            let tip_account = self.tip_accounts[index];
            Some(TipTransfer {
                tip_account,
                lamports: tip_lamports,
            })
        } else {
            None
        };

        let compose_sim_started = std::time::Instant::now();
        let mut composed = compose_flash_arb_with_options(
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            &plan,
            accounts,
            &constraints,
            priority_fee_lamports,
            tip,
            min_out_a,
            min_out_b,
            ComposeOptions {
                lamports_per_signature: self.lamports_per_signature,
                max_lamports_per_signature: self.max_lamports_per_signature,
                dont_front_account: self.dont_front_account,
            },
        )?;

        let mut budget = V1Budget {
            compute_unit_limit: limits.compute_unit_limit,
            loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
            priority_fee_lamports,
            heap_size: None,
        };
        let (mut sealed, mut execution_risk, mut measured_simulation) = self.seal_for_execution(
            &accounts.user,
            &composed,
            &mut budget,
            blockhash.hash,
            &constraints,
            effective_staleness,
        )?;
        execution_risk.min_net_profit_raw = min_required_profit_raw;

        if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured
            && measured_simulation.is_some()
        {
            let route_writable = [plan.loop_def.pool_a, plan.loop_def.pool_b];
            let measured_priority_fee = self.priority_fee_for_compute_unit_limit(
                budget.compute_unit_limit,
                &route_writable,
                clock.slot.0,
            )?;
            let priority_fee_changed = measured_priority_fee != priority_fee_lamports;
            priority_fee_lamports = measured_priority_fee;
            let measured_costs = ExternalCosts {
                network_fee_lamports: self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports,
                raw_per_lamport,
            };
            plan.reprice_external_costs(&measured_costs)?;

            if plan.net_profit_raw < min_required_profit_raw {
                // `evaluate_loop_opportunity` already counted this plan
                // as above-min-profit / risk-passed / execution-eligible.
                // The measured-CU reprice is authoritative: revoke those
                // counts so the funnel cannot report eligible routes
                // while every calculated net profit is negative.
                self.funnel.revoke_execution_eligible();
                evaluation.stage = OpportunityStage::ProfitCalculated;
                evaluation.breakdown = breakdown_from_plan(
                    &plan,
                    self.lamports_per_signature,
                    priority_fee_lamports,
                    tip_lamports,
                    min_required_profit_raw,
                    plan.provenance.slot.0,
                    "below_min_profit_after_measured_cu_reprice",
                    Some(format!(
                        "measured-CU net profit {} below threshold {}",
                        plan.net_profit_raw, min_required_profit_raw
                    )),
                );
                return Ok(RunOnceResult {
                    discovery: evaluation,
                    report: None,
                });
            }

            if priority_fee_changed {
                (min_out_a, min_out_b) = limits.closing_min_outputs(&plan)?;
                budget.priority_fee_lamports = priority_fee_lamports;
                composed = compose_flash_arb_with_options(
                    self.flash.as_ref(),
                    self.dex.as_ref(),
                    &view,
                    &plan,
                    accounts,
                    &constraints,
                    priority_fee_lamports,
                    tip,
                    min_out_a,
                    min_out_b,
                    ComposeOptions {
                        lamports_per_signature: self.lamports_per_signature,
                        max_lamports_per_signature: self.max_lamports_per_signature,
                        dont_front_account: self.dont_front_account,
                    },
                )?;
                sealed = seal_message_v1(
                    &accounts.user,
                    &composed.instructions,
                    &budget,
                    blockhash.hash,
                    &constraints,
                )?;
                let final_simulation = self.executor.simulator.simulate(&sealed)?;
                if final_simulation.units_consumed > u64::from(budget.compute_unit_limit) {
                    return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                        units: final_simulation.units_consumed,
                        max: u64::from(budget.compute_unit_limit),
                    }));
                }
                measured_simulation = Some(final_simulation);
            }

            evaluation.stage = OpportunityStage::ExecutionEligible;
            evaluation.breakdown = breakdown_from_plan(
                &plan,
                self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports,
                min_required_profit_raw,
                plan.provenance.slot.0,
                if priority_fee_changed {
                    "execution_ready_after_measured_cu_reprice"
                } else {
                    "execution_ready_after_measured_cu"
                },
                None,
            );
        }

        let compose_simulate_elapsed_ns =
            u64::try_from(compose_sim_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let sign_send_started = std::time::Instant::now();
        let outcome = self.executor.execute(
            &plan,
            &view,
            clock.slot.0,
            &composed,
            &sealed,
            blockhash,
            block_height,
            &execution_risk,
            measured_simulation,
        )?;
        let sign_send_elapsed_ns =
            u64::try_from(sign_send_started.elapsed().as_nanos()).unwrap_or(u64::MAX);

        if matches!(
            &outcome,
            ExecutionOutcome::Submitted { .. } | ExecutionOutcome::BundleSubmitted { .. }
        ) {
            if let Some(exposure) = &self.pool_exposure {
                exposure.record(loop_def.pool_a, plan.loan_amount);
                exposure.record(loop_def.pool_b, plan.loan_amount);
            }
            if self.executor.submission_intent_sink.is_none() {
                if let Some(ledger) = &self.risk_ledger {
                    ledger.record_trade(arb_types::now_unix_ns().0 / 1_000_000);
                }
            }
        }

        let expected_p_land_bps = self
            .landing_tracker
            .as_deref()
            .and_then(|t| t.probability(priority_fee_lamports.saturating_add(tip_lamports)))
            .map(|(n, d)| u16::try_from((n * 10_000) / d.max(1)).unwrap_or(10_000))
            .unwrap_or(self.strategy.landing_prior_bps);

        Ok(RunOnceResult {
            discovery: evaluation,
            report: Some(CycleReport {
                loop_def: loop_def.clone(),
                outcome,
                loan_amount: plan.loan_amount,
                flash_fee_raw: plan.flash_terms.origination_fee,
                total_repayment_raw: plan.total_repayment,
                hop_quotes: vec![
                    hop_quote_report(
                        loop_def.pool_a,
                        plan.leg_a_direction.input_mint,
                        plan.leg_a_direction.output_mint,
                        &plan.leg_a,
                    ),
                    hop_quote_report(
                        loop_def.pool_b,
                        plan.leg_b_direction.input_mint,
                        plan.leg_b_direction.output_mint,
                        &plan.leg_b,
                    ),
                ],
                net_profit_raw: plan.net_profit_raw,
                gross_profit_raw: plan.gross_profit_raw,
                min_required_profit_raw,
                cost_lamports: plan.cost_lamports,
                priority_fee_lamports,
                tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
                candidates_evaluated: report.evaluated,
                candidates_infeasible: report.infeasible,
                optimization_elapsed_ns: report.elapsed_ns,
                compose_simulate_elapsed_ns,
                sign_send_elapsed_ns,
                expected_p_land_bps,
                measured_cu_limit: budget.compute_unit_limit,
                expected_fee_entries: plan.fee_ledger.entries().to_vec(),
                oracle_quote,
                hop_count: 2,
            }),
        })
    }

    pub(crate) fn resolve_sizing_bounds(
        &self,
        reserve: &solana_pubkey::Pubkey,
        view: &SnapshotView,
        min_loan_amount: u64,
        raw_per_lamport: Option<(u64, u64)>,
    ) -> ArbResult<SizingBounds> {
        let available = match self.flash.flash_loan_max_amount(reserve, view) {
            Some(amount) => Some(amount),
            None => {
                // Surface the underlying decode, slot-skew, or reserve-disabled
                // error instead of collapsing it to "available liquidity is unknown".
                let terms = self.flash.flash_loan_terms(reserve, view, 1)?;
                terms.validate()?;
                if terms.principal != 1 {
                    return Err(ArbError::Protocol(format!(
                        "flash-loan principal {} does not match sizing probe amount 1",
                        terms.principal
                    )));
                }
                None
            }
        };
        let max_notional_raw = arb_config::cap_notional_raw(
            self.risk.max_notional_raw,
            self.risk.max_notional_lamports,
            raw_per_lamport,
        )
        .ok_or_else(|| {
            ArbError::Optimizer(
                "normalized MAX_NOTIONAL_LAMPORTS requires a fresh loan-mint valuation".into(),
            )
        })?;
        reserve_capped_sizing_bounds(min_loan_amount, max_notional_raw, available)
    }

    /// Resolve and validate the freshness-bounded oracle quote (A2) for one
    /// loan mint: a live oracle is authoritative, WSOL falls back to identity,
    /// and a configured static price is the last resort.
    pub(crate) fn resolve_oracle_quote(
        &self,
        loan_mint: &solana_pubkey::Pubkey,
        loan_reserve: &solana_pubkey::Pubkey,
        slot: u64,
        now_ms: u64,
        cluster_unix_timestamp: i64,
    ) -> ArbResult<ResolvedOracleQuote> {
        let oracle_quote = if let Some(oracle) = &self.price_oracle {
            let quote = oracle.quote_lamports_to_loan(
                loan_mint,
                loan_reserve,
                slot,
                now_ms,
                cluster_unix_timestamp,
            )?;
            validate_oracle_quote(
                &quote,
                now_ms,
                self.strategy.max_price_age_ms,
                self.strategy.max_price_confidence_bps,
            )?;
            Some(quote)
        } else if *loan_mint == WSOL_MINT {
            Some(OracleQuote::wsol_identity(slot, now_ms))
        } else if self.strategy.loan_mint_raw_per_lamport.is_some() {
            let static_oracle =
                StaticConfigOracle::new(self.strategy.loan_mint_raw_per_lamport, slot, now_ms);
            let quote = static_oracle.quote_lamports_to_loan(
                loan_mint,
                loan_reserve,
                slot,
                now_ms,
                cluster_unix_timestamp,
            )?;
            validate_oracle_quote(
                &quote,
                now_ms,
                self.strategy.max_price_age_ms,
                self.strategy.max_price_confidence_bps,
            )?;
            Some(quote)
        } else {
            None
        };
        let raw_per_lamport = oracle_quote
            .as_ref()
            .map(|q| (q.price_num, q.price_den))
            .or(self.strategy.loan_mint_raw_per_lamport);
        Ok(ResolvedOracleQuote {
            quote: oracle_quote,
            raw_per_lamport,
        })
    }

    /// Seal the composed transaction and, in `Measured` CU mode, probe the
    /// simulator at the ceiling and re-seal at the tuned limit (A4).
    fn seal_for_execution(
        &self,
        user: &solana_pubkey::Pubkey,
        composed: &ComposedFlashArb,
        budget: &mut V1Budget,
        blockhash_hash: solana_sdk::hash::Hash,
        constraints: &TxConstraints,
        effective_staleness: u64,
    ) -> ArbResult<(SealedV1, RiskConfig, Option<crate::SimulationReport>)> {
        let mut execution_risk = self.risk.clone();
        execution_risk.max_staleness_slots = effective_staleness;
        let mut sealed = seal_message_v1(
            user,
            &composed.instructions,
            budget,
            blockhash_hash,
            constraints,
        )?;
        let mut measured_probe: Option<crate::SimulationReport> = None;
        if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
            let probe_report = self
                .executor
                .simulator
                .simulate(&sealed)
                .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?;
            if probe_report.units_consumed > u64::from(MAX_COMPUTE_UNIT_LIMIT) {
                return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                    units: probe_report.units_consumed,
                    max: u64::from(MAX_COMPUTE_UNIT_LIMIT),
                }));
            }
            let scaled = arb_math::mul_div_ceil(
                u128::from(probe_report.units_consumed),
                u128::from(10_000u64.saturating_add(self.risk.cu_safety_margin_bps)),
                10_000,
            )?;
            let tuned_u64 = scaled.saturating_add(u128::from(self.risk.cu_fixed_overhead));
            let tuned_cu = u32::try_from(tuned_u64).unwrap_or(MAX_COMPUTE_UNIT_LIMIT);
            let clamped = tuned_cu.clamp(1, MAX_COMPUTE_UNIT_LIMIT);
            if clamped != budget.compute_unit_limit {
                budget.compute_unit_limit = clamped;
                execution_risk.compute_unit_limit = clamped;
                sealed = seal_message_v1(
                    user,
                    &composed.instructions,
                    budget,
                    blockhash_hash,
                    constraints,
                )?;
                measured_probe =
                    Some(self.executor.simulator.simulate(&sealed).map_err(|e| {
                        ArbError::Simulation(SimulationError::Failed(e.to_string()))
                    })?);
            } else {
                measured_probe = Some(probe_report);
            }
        }
        Ok((sealed, execution_risk, measured_probe))
    }

    /// Discover the full working set (required + optional accounts) for one
    /// multi-hop route from a bootstrapped view.
    pub fn discover_route_keys(
        &self,
        route: &MultiHopRoute,
        bootstrap: &SnapshotView,
    ) -> ArbResult<DiscoveredKeys> {
        let mut merged = DiscoveredKeys {
            required: self
                .flash
                .required_accounts(&route.flash_reserve, bootstrap)?,
            optional: Vec::new(),
        };
        for hop in &route.hops {
            let discovered =
                self.dex
                    .discover_account_keys(&hop.pool, bootstrap, hop.direction.swap_for_y)?;
            merged.required.extend(discovered.required);
            merged.optional.extend(discovered.optional);
        }
        merged.required.sort_unstable();
        merged.required.dedup();
        merged.optional.sort_unstable();
        merged.optional.dedup();
        Ok(merged)
    }

    /// Build a coherent view covering every account of one multi-hop route,
    /// converging discovery to a fixpoint exactly like [`Engine::build_view`].
    pub fn build_route_view(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
    ) -> ArbResult<SnapshotView> {
        let mut bootstrap_keys = vec![route.flash_reserve, route.loan_mint];
        for hop in &route.hops {
            bootstrap_keys.push(hop.pool);
            bootstrap_keys.push(hop.direction.input_mint);
            bootstrap_keys.push(hop.direction.output_mint);
        }
        bootstrap_keys.sort_unstable();
        bootstrap_keys.dedup();
        let bootstrap = self.bundle_keys(&bootstrap_keys, &[], clock)?;

        let mut keys = self.discover_route_keys(route, &bootstrap)?;
        let mut view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;

        let max_rounds = bounded_discovery_rounds(self.strategy.max_discovery_rounds);
        for _ in 0..max_rounds {
            let next_keys = self.discover_route_keys(route, &view)?;
            if next_keys == keys {
                return Ok(view);
            }
            keys = next_keys;
            view = self.bundle_with_optionals(&keys, &bootstrap, clock)?;
        }

        Err(ArbError::Protocol(format!(
            "account discovery did not converge within {max_rounds} rounds for a multi-hop \
             route of {} hops; refusing to build a view from partial pool state",
            route.hops.len()
        )))
    }

    /// Rank ready multi-hop routes using a bounded exact-quote principal
    /// search per route, including candidate-specific dynamic tips and the
    /// landing-EV score. The preselection budget is deliberately smaller than
    /// the full execution budget. The winning route is re-sized from the same
    /// coherent snapshot before transaction simulation and final risk gates.
    pub fn select_best_multi_hop_route(
        &self,
        routes: &[MultiHopRoute],
        clock: ClockContext,
    ) -> ArbResult<Option<MultiHopRoute>> {
        let selection_started = Instant::now();
        self.funnel.multi_hop_routes_seen.fetch_add(
            u64::try_from(routes.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );

        let mut best: Option<((i128, i128), &MultiHopRoute)> = None;
        // Measured-CU sizing happens after route selection. Until that CU limit is
        // measured, price selection with the maximum configured v1 fee at the
        // protocol CU ceiling. This avoids treating priority fees as free while
        // remaining conservative without adding one fee RPC request per route.
        let priority_fee_preselection_bound_lamports =
            if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
                // Route-independent preselection bound: global-pool estimate.
                self.priority_fee_for_compute_unit_limit(MAX_COMPUTE_UNIT_LIMIT, &[], 0)?
            } else {
                0
            };
        self.funnel
            .multi_hop_priority_fee_preselection_bound_lamports
            .store(
                priority_fee_preselection_bound_lamports,
                std::sync::atomic::Ordering::Relaxed,
            );
        let min_loan_amount = self.strategy.min_loan_amount.max(MIN_LOAN_AMOUNT);
        if min_loan_amount > self.risk.max_notional_raw {
            self.funnel.multi_hop_sizing_reject.fetch_add(
                u64::try_from(routes.len()).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.funnel.multi_hop_selection_elapsed_us.store(
                u64::try_from(selection_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            return Ok(None);
        }

        for route in routes {
            if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS {
                self.funnel
                    .multi_hop_invalid_route
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            let view = match self.build_route_view(route, clock) {
                Ok(view) => view,
                Err(_) => {
                    self.funnel
                        .multi_hop_view_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };
            // Use the same freshness-validated reserve oracle and priority-fee
            // source as the execution path; normalized notional caps require it.
            let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
            let oracle_result = self.resolve_oracle_quote(
                &route.loan_mint,
                &route.flash_reserve,
                clock.slot.0,
                now_ms,
                view.clock.unix_timestamp,
            );
            let raw_per_lamport = match &oracle_result {
                Ok(resolved) => resolved.raw_per_lamport,
                Err(err) => {
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        slot = clock.slot.0,
                        error = %err,
                        "multi-hop route rejected during oracle valuation"
                    );
                    None
                }
            };
            let Some(raw_per_lamport) = raw_per_lamport else {
                if oracle_result.is_ok() {
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        slot = clock.slot.0,
                        "multi-hop route rejected during oracle valuation: no raw-per-lamport quote resolved"
                    );
                }
                self.funnel
                    .multi_hop_oracle_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            };
            let bounds = match self.resolve_sizing_bounds(
                &route.flash_reserve,
                &view,
                min_loan_amount,
                Some(raw_per_lamport),
            ) {
                Ok(bounds) => bounds,
                Err(err) => {
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop route rejected during sizing-bounds resolution"
                    );
                    self.funnel
                        .multi_hop_sizing_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };
            let min_required_profit_raw = match arb_strategy::effective_min_net_profit_raw(
                self.risk.min_net_profit_raw,
                self.risk.min_net_profit_lamports,
                &route.loan_mint,
                Some(raw_per_lamport),
            ) {
                Ok(value) => value,
                Err(err) => {
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop route rejected during min-profit conversion"
                    );
                    self.funnel
                        .multi_hop_oracle_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };

            let mut unique_pools = Vec::with_capacity(route.hops.len());
            for hop in &route.hops {
                if !unique_pools.contains(&hop.pool) {
                    unique_pools.push(hop.pool);
                }
            }
            let priority_fee_lamports =
                if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
                    priority_fee_preselection_bound_lamports
                } else {
                    match self.resolve_priority_fee_lamports(&unique_pools, 0) {
                        Ok(fee) => fee,
                        Err(err) => {
                            let classified = arb_errors::classify_rejection_text(&err.to_string());
                            tracing::debug!(
                                loan_mint = %route.loan_mint,
                                flash_reserve = %route.flash_reserve,
                                hops = route.hops.len(),
                                stage = classified.stage.as_str(),
                                code = classified.code,
                                error = %err,
                                "multi-hop route rejected during priority-fee resolution"
                            );
                            self.funnel
                                .multi_hop_priority_fee_reject
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                    }
                };

            let mut costs = ExternalCosts {
                network_fee_lamports: self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports: 0,
                raw_per_lamport: Some(raw_per_lamport),
            };
            let tip_cap = self.risk.max_tip_lamports;
            let tip_profit_bps = self.strategy.jito_tip_profit_bps.unwrap_or(0);
            let compute_tip = |gross_profit_raw: i128| -> ArbResult<u64> {
                let mut tip = dynamic_tip_lamports(
                    gross_profit_raw,
                    tip_profit_bps,
                    Some(raw_per_lamport),
                    tip_cap,
                )?;
                if tip > 0 {
                    if MIN_BUNDLE_TIP_LAMPORTS > tip_cap {
                        tip = 0;
                    } else {
                        tip = tip.max(MIN_BUNDLE_TIP_LAMPORTS);
                    }
                }
                Ok(tip)
            };

            let convergence = match converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
                route,
                self.flash.as_ref(),
                self.dex.as_ref(),
                &view,
                bounds,
                MULTI_HOP_PRESELECT_CANDIDATES,
                &mut costs,
                compute_tip,
                MAX_DYNAMIC_TIP_SIZING_PASSES,
                Some(self.risk.max_price_impact_bps),
                |candidate, modeled_tip_lamports| {
                    landing_ev_score_parts(
                        candidate.gross_profit_raw,
                        candidate.net_profit_raw,
                        &route.loan_mint,
                        priority_fee_lamports,
                        tip_profit_bps,
                        Some(raw_per_lamport),
                        tip_cap,
                        self.strategy.landing_prior_bps,
                        self.landing_tracker.as_deref(),
                        modeled_tip_lamports,
                    )
                },
            ) {
                Ok(convergence) => convergence,
                Err(err) => {
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    tracing::debug!(
                        loan_mint = %route.loan_mint,
                        flash_reserve = %route.flash_reserve,
                        hops = route.hops.len(),
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop route rejected during tip-convergence sizing"
                    );
                    self.funnel
                        .multi_hop_sizing_reject
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
            };

            self.funnel.multi_hop_sizing_candidates_evaluated.fetch_add(
                u64::try_from(convergence.candidates_evaluated).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.funnel
                .multi_hop_sizing_candidates_infeasible
                .fetch_add(
                    u64::try_from(convergence.candidates_infeasible).unwrap_or(u64::MAX),
                    std::sync::atomic::Ordering::Relaxed,
                );
            self.funnel.multi_hop_tip_convergence_passes.fetch_add(
                u64::try_from(convergence.passes).unwrap_or(u64::MAX),
                std::sync::atomic::Ordering::Relaxed,
            );
            let plan = convergence.plan;
            let landing_tracker = self.landing_tracker.as_deref();
            let score = landing_ev_score_parts(
                plan.gross_profit_raw,
                plan.net_profit_raw,
                &route.loan_mint,
                priority_fee_lamports,
                tip_profit_bps,
                Some(raw_per_lamport),
                tip_cap,
                self.strategy.landing_prior_bps,
                landing_tracker,
                convergence.tip_lamports,
            );

            // Route selection is only a ranking stage. The full execution
            // sizing pass and independent RiskGate remain authoritative.
            if plan.net_profit_raw > 0 && score.1 > 0 && score.1 >= min_required_profit_raw {
                if best.as_ref().is_none_or(|(current, _)| score > *current) {
                    best = Some((score, route));
                }
            } else {
                self.funnel
                    .multi_hop_profit_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let selected = best.map(|(_, route)| route.clone());
        if selected.is_some() {
            self.funnel
                .multi_hop_selected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.funnel.multi_hop_selection_elapsed_us.store(
            u64::try_from(selection_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(selected)
    }

    /// Run one full cycle for a multi-hop route: coherent route view ->
    /// bounded exact-quote sizing -> dynamic tip repricing -> per-hop min-out floors ->
    /// exposure and multi-hop risk admission -> composition -> V1 sealing ->
    /// execution through the 2-pool shim. Returns `Ok(None)` when no
    /// profitable size exists.
    pub fn run_once_multi_hop(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
        accounts: &MultiHopFlashArbAccounts,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> ArbResult<Option<CycleReport>> {
        if self.executor.kill_switch.is_engaged() {
            return Err(ArbError::Risk(arb_errors::RiskRejection::KillSwitch(
                "kill switch engaged before cycle".into(),
            )));
        }
        if route.hops.len() < 2 || route.hops.len() > MAX_ROUTE_HOPS {
            return Err(ArbError::Routing(format!(
                "live multi-hop route requires 2..={MAX_ROUTE_HOPS} hops, got {}",
                route.hops.len()
            )));
        }

        let view = self.build_route_view(route, clock)?;
        let now_ms = arb_types::now_unix_ns().0 / 1_000_000;
        let resolved = self.resolve_oracle_quote(
            &route.loan_mint,
            &route.flash_reserve,
            clock.slot.0,
            now_ms,
            view.clock.unix_timestamp,
        )?;
        let oracle_quote = resolved.quote;
        let raw_per_lamport = resolved.raw_per_lamport;
        let min_required_profit_raw = arb_strategy::effective_min_net_profit_raw(
            self.risk.min_net_profit_raw,
            self.risk.min_net_profit_lamports,
            &route.loan_mint,
            raw_per_lamport,
        )?;
        let mut effective_risk = self.risk.clone();
        effective_risk.min_net_profit_raw = min_required_profit_raw;

        let constraints = TxConstraints {
            max_priority_fee_lamports: self.risk.max_priority_fee_lamports,
            max_tip_lamports: self.risk.max_tip_lamports,
            max_message_size: self.risk.max_message_size.min(TX_V1_MAX_SIZE),
        };
        if self.lamports_per_signature == 0
            || self.lamports_per_signature > self.max_lamports_per_signature
        {
            return Err(ArbError::Risk(arb_errors::RiskRejection::UnknownFeeInput(
                format!(
                    "lamports_per_signature {} outside 1..={}",
                    self.lamports_per_signature, self.max_lamports_per_signature
                ),
            )));
        }

        let mut unique_pools = Vec::with_capacity(route.hops.len());
        for hop in &route.hops {
            if !unique_pools.contains(&hop.pool) {
                unique_pools.push(hop.pool);
            }
        }
        let quoted_priority_fee_lamports = self.resolve_priority_fee_quote(
            &unique_pools,
            self.risk.compute_unit_limit,
            clock.slot.0,
        )?;
        // V1 fee is CU-independent: the quoted fee is final in both modes
        // (no provisional zero during measured-mode sizing).
        let mut priority_fee_lamports = quoted_priority_fee_lamports;
        let mut costs = ExternalCosts {
            network_fee_lamports: self.lamports_per_signature,
            priority_fee_lamports,
            tip_lamports: 0,
            raw_per_lamport,
        };

        let sizing_started = std::time::Instant::now();
        let bounds = self.resolve_sizing_bounds(
            &route.flash_reserve,
            &view,
            self.strategy.min_loan_amount.max(MIN_LOAN_AMOUNT),
            raw_per_lamport,
        )?;
        let tip_cap = self.risk.max_tip_lamports;
        let tip_bps = self.strategy.jito_tip_profit_bps.unwrap_or(0);
        let tip_floor = self.resolve_fresh_tip_floor_lamports(now_ms);
        let compute_tip = |gross_profit_raw: i128| -> ArbResult<u64> {
            let tip = dynamic_tip_lamports(
                gross_profit_raw,
                self.strategy.jito_tip_profit_bps.unwrap_or(0),
                raw_per_lamport,
                tip_cap,
            )?;
            Ok(clamp_tip_to_floor(tip, tip_floor, tip_cap))
        };
        let convergence = converge_multi_hop_tip_with_sizing_scored_and_impact_limit(
            route,
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            bounds,
            self.strategy.optimizer_candidates,
            &mut costs,
            compute_tip,
            MAX_DYNAMIC_TIP_SIZING_PASSES,
            Some(self.risk.max_price_impact_bps),
            |candidate, modeled_tip_lamports| {
                landing_ev_score_parts(
                    candidate.gross_profit_raw,
                    candidate.net_profit_raw,
                    &route.loan_mint,
                    priority_fee_lamports,
                    tip_bps,
                    raw_per_lamport,
                    tip_cap,
                    self.strategy.landing_prior_bps,
                    self.landing_tracker.as_deref(),
                    modeled_tip_lamports,
                )
            },
        )?;
        let mut plan = convergence.plan;
        let tip_lamports = convergence.tip_lamports;
        let optimization_elapsed_ns =
            u64::try_from(sizing_started.elapsed().as_nanos()).unwrap_or(u64::MAX);

        let limits = TxExecutionLimits::from(&effective_risk);

        for pool in &unique_pools {
            if let Some(exposure) = &self.pool_exposure {
                exposure.check(pool, plan.loan_amount, self.risk.max_pool_exposure_raw)?;
            }
        }
        RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
            &plan,
            &view,
            clock.slot.0,
        )?;
        if let Some(ledger) = &self.risk_ledger {
            ledger.check(now_ms, RiskLimits::from(&self.risk))?;
        }

        let gated_tip_lamports = self.gate_jito_tip(
            tip_lamports,
            plan.gross_profit_raw,
            raw_per_lamport,
            limits.compute_unit_limit,
            now_ms,
        )?;
        // `gate_jito_tip` may raise the tip to the market floor after
        // convergence sizing; always reprice net profit, re-run risk
        // admission, and recompute min outputs before composing.
        if gated_tip_lamports != tip_lamports {
            let gated_costs = ExternalCosts {
                network_fee_lamports: self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports: gated_tip_lamports,
                raw_per_lamport,
            };
            plan.reprice_external_costs(&gated_costs)?;
            if plan.net_profit_raw <= 0 || plan.net_profit_raw < min_required_profit_raw {
                self.funnel
                    .multi_hop_post_measured_profit_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    route_hops = route.hops.len(),
                    loan_amount = plan.loan_amount,
                    gross_profit_raw = plan.gross_profit_raw,
                    net_profit_after_gated_tip_raw = plan.net_profit_raw,
                    priority_fee_lamports,
                    previous_tip_lamports = tip_lamports,
                    gated_tip_lamports,
                    min_net_profit_raw = min_required_profit_raw,
                    "multi-hop route rejected after gated Jito tip repricing; no transaction submitted"
                );
                return Ok(None);
            }
            RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
                &plan,
                &view,
                clock.slot.0,
            )?;
            min_amounts_out = limits.multi_hop_min_outputs(&plan)?;
        }
        let tip_lamports = gated_tip_lamports;

        // The final auction gate may replace the sizing-time tip with a
        // fresher market-floor quote. Reprice before composing the transaction
        // so the admission decision and on-chain closing min-out use the exact
        // tip that will actually be transferred.
        costs.tip_lamports = tip_lamports;
        plan.reprice_external_costs(&costs)?;
        RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
            &plan,
            &view,
            clock.slot.0,
        )?;
        let mut min_amounts_out = limits.multi_hop_min_outputs(&plan)?;

        let tip = if tip_lamports > 0 {
            if self.tip_accounts.is_empty() {
                return Err(ArbError::Risk(
                    arb_errors::RiskRejection::TransactionConstraints(
                        "dynamic tip configured but no jito tip accounts are set".into(),
                    ),
                ));
            }
            let len = u64::try_from(self.tip_accounts.len()).unwrap_or(1);
            let index =
                usize::try_from(mix64(clock.slot.0 ^ arb_types::now_unix_ns().0) % len.max(1))
                    .unwrap_or(0);
            let tip_account = self.tip_accounts[index];
            Some(TipTransfer {
                tip_account,
                lamports: tip_lamports,
            })
        } else {
            None
        };

        let compose_sim_started = std::time::Instant::now();
        let mut composed = compose_multi_hop_flash_arb(
            self.flash.as_ref(),
            self.dex.as_ref(),
            &view,
            &plan,
            accounts,
            &constraints,
            priority_fee_lamports,
            tip,
            &min_amounts_out,
            ComposeOptions {
                lamports_per_signature: self.lamports_per_signature,
                max_lamports_per_signature: self.max_lamports_per_signature,
                dont_front_account: self.dont_front_account,
            },
        )?;
        if plan.total_required_accounts > TX_V1_MAX_ADDRESSES {
            return Err(ArbError::Transaction(
                arb_errors::TransactionError::TooManyAccounts {
                    max: TX_V1_MAX_ADDRESSES,
                },
            ));
        }

        let mut budget = V1Budget {
            compute_unit_limit: limits.compute_unit_limit,
            loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
            priority_fee_lamports,
            heap_size: None,
        };
        let (mut sealed, mut execution_risk, mut measured_simulation) = self.seal_for_execution(
            &accounts.user,
            &composed,
            &mut budget,
            blockhash.hash,
            &constraints,
            self.effective_max_staleness_slots(),
        )?;
        execution_risk.min_net_profit_raw = min_required_profit_raw;

        if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured
            && measured_simulation.is_some()
        {
            let route_writable: Vec<solana_pubkey::Pubkey> =
                plan.route.hops.iter().map(|hop| hop.pool).collect();
            let measured_priority_fee = self.priority_fee_for_compute_unit_limit(
                budget.compute_unit_limit,
                &route_writable,
                clock.slot.0,
            )?;
            let priority_fee_changed = measured_priority_fee != priority_fee_lamports;
            priority_fee_lamports = measured_priority_fee;
            let measured_costs = ExternalCosts {
                network_fee_lamports: self.lamports_per_signature,
                priority_fee_lamports,
                tip_lamports,
                raw_per_lamport,
            };
            plan.reprice_external_costs(&measured_costs)?;

            if plan.net_profit_raw < min_required_profit_raw {
                self.funnel
                    .multi_hop_post_measured_profit_reject
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    route_hops = route.hops.len(),
                    loan_amount = plan.loan_amount,
                    gross_profit_raw = plan.gross_profit_raw,
                    net_profit_after_measured_fee_raw = plan.net_profit_raw,
                    measured_priority_fee_lamports = priority_fee_lamports,
                    tip_lamports,
                    min_net_profit_raw = min_required_profit_raw,
                    "multi-hop route rejected after measured-CU priority-fee repricing; no transaction submitted"
                );
                return Ok(None);
            }

            RiskGate::new(&effective_risk, &self.executor.kill_switch).admit_multi_hop(
                &plan,
                &view,
                clock.slot.0,
            )?;
            min_amounts_out = limits.multi_hop_min_outputs(&plan)?;

            if priority_fee_changed {
                budget.priority_fee_lamports = priority_fee_lamports;
                composed = compose_multi_hop_flash_arb(
                    self.flash.as_ref(),
                    self.dex.as_ref(),
                    &view,
                    &plan,
                    accounts,
                    &constraints,
                    priority_fee_lamports,
                    tip,
                    &min_amounts_out,
                    ComposeOptions {
                        lamports_per_signature: self.lamports_per_signature,
                        max_lamports_per_signature: self.max_lamports_per_signature,
                        dont_front_account: self.dont_front_account,
                    },
                )?;
                sealed = seal_message_v1(
                    &accounts.user,
                    &composed.instructions,
                    &budget,
                    blockhash.hash,
                    &constraints,
                )?;
                let final_simulation = self.executor.simulator.simulate(&sealed)?;
                if final_simulation.units_consumed > u64::from(budget.compute_unit_limit) {
                    return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                        units: final_simulation.units_consumed,
                        max: u64::from(budget.compute_unit_limit),
                    }));
                }
                measured_simulation = Some(final_simulation);
            }
        }

        let compose_simulate_elapsed_ns =
            u64::try_from(compose_sim_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let sign_send_started = std::time::Instant::now();
        let shim = plan.execution_shim();
        let outcome = self.executor.execute(
            &shim,
            &view,
            clock.slot.0,
            &composed,
            &sealed,
            blockhash,
            block_height,
            &execution_risk,
            measured_simulation,
        )?;
        let sign_send_elapsed_ns =
            u64::try_from(sign_send_started.elapsed().as_nanos()).unwrap_or(u64::MAX);

        if matches!(
            &outcome,
            ExecutionOutcome::Submitted { .. } | ExecutionOutcome::BundleSubmitted { .. }
        ) {
            if let Some(exposure) = &self.pool_exposure {
                for pool in &unique_pools {
                    exposure.record(*pool, plan.loan_amount);
                }
            }
            if self.executor.submission_intent_sink.is_none() {
                if let Some(ledger) = &self.risk_ledger {
                    ledger.record_trade(arb_types::now_unix_ns().0 / 1_000_000);
                }
            }
        }

        let expected_p_land_bps = self
            .landing_tracker
            .as_deref()
            .and_then(|t| t.probability(priority_fee_lamports.saturating_add(tip_lamports)))
            .map(|(n, d)| u16::try_from((n * 10_000) / d.max(1)).unwrap_or(10_000))
            .unwrap_or(self.strategy.landing_prior_bps);

        Ok(Some(CycleReport {
            loop_def: shim.loop_def,
            outcome,
            loan_amount: plan.loan_amount,
            flash_fee_raw: plan.flash_terms.origination_fee,
            total_repayment_raw: plan.total_repayment,
            hop_quotes: plan
                .route
                .hops
                .iter()
                .zip(&plan.legs)
                .map(|(hop, quote)| {
                    hop_quote_report(
                        hop.pool,
                        hop.direction.input_mint,
                        hop.direction.output_mint,
                        quote,
                    )
                })
                .collect(),
            net_profit_raw: plan.net_profit_raw,
            gross_profit_raw: plan.gross_profit_raw,
            min_required_profit_raw,
            cost_lamports: plan.cost_lamports,
            priority_fee_lamports,
            tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
            candidates_evaluated: convergence.candidates_evaluated,
            candidates_infeasible: convergence.candidates_infeasible,
            optimization_elapsed_ns,
            compose_simulate_elapsed_ns,
            sign_send_elapsed_ns,
            expected_p_land_bps,
            measured_cu_limit: budget.compute_unit_limit,
            expected_fee_entries: plan.fee_ledger.entries().to_vec(),
            oracle_quote,
            hop_count: plan.route.hops.len(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockhashSource, SimulationReport, Simulator, Submitter};
    use arb_strategy::risk::KillSwitch;
    use arb_types::Slot;
    use base64::Engine as _;
    use commons::dlmm::accounts::{BinArray, LbPair};
    use commons::BinArrayExtension;
    use klend_interface::state::{Reserve, SplDiscriminate};
    use solana_pubkey::Pubkey;
    use solana_sdk::signature::Signature;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
    const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
    const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];
    const Q64_64_ONE: u128 = 1u128 << 64;
    const SLOT: u64 = 200;

    #[test]
    fn discovery_round_budget_enforces_minimum_and_upper_bound() {
        assert_eq!(bounded_discovery_rounds(0), 1);
        assert_eq!(bounded_discovery_rounds(1), 1);
        assert_eq!(
            bounded_discovery_rounds(MAX_DISCOVERY_ROUNDS),
            MAX_DISCOVERY_ROUNDS
        );
        assert_eq!(
            bounded_discovery_rounds(MAX_DISCOVERY_ROUNDS + 1),
            MAX_DISCOVERY_ROUNDS
        );
        assert_eq!(bounded_discovery_rounds(usize::MAX), MAX_DISCOVERY_ROUNDS);
    }

    fn zeroed<T>() -> T
    where
        T: bytemuck::AnyBitPattern,
    {
        bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<T>()])
    }

    fn classic_mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[36..44].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        data[44] = 6;
        data[45] = 1;
        data
    }

    fn token_account_bytes(owner: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        data[0..32].copy_from_slice(&mint.to_bytes());
        data[32..64].copy_from_slice(&owner.to_bytes());
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data
    }

    fn oracle_bytes() -> Vec<u8> {
        let mut data = ORACLE_DISC.to_vec();
        data.extend_from_slice(&[0u8; 128]);
        data
    }

    struct MockBlockhashSource;
    impl BlockhashSource for MockBlockhashSource {
        fn latest_blockhash(&self) -> ArbResult<BlockhashContext> {
            Ok(BlockhashContext {
                hash: solana_sdk::hash::Hash::new_unique(),
                last_valid_block_height: 1_000,
            })
        }
        fn block_height(&self) -> ArbResult<u64> {
            Ok(1)
        }
    }

    struct CountingSimulator {
        units: u64,
        calls: Arc<AtomicUsize>,
    }
    impl Simulator for CountingSimulator {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(SimulationReport {
                units_consumed: self.units,
                logs: vec![],
            })
        }
    }

    struct CountingSubmitter {
        calls: Arc<AtomicUsize>,
    }
    impl Submitter for CountingSubmitter {
        fn signed_wire(
            &self,
            _admitted: &arb_strategy::risk::AdmittedExecution,
            sealed: &arb_tx::SealedV1,
        ) -> ArbResult<String> {
            let mut wire = sealed.unsigned_wire();
            let count = usize::from(sealed.num_signatures);
            let start = wire.len().saturating_sub(count * 64);
            let (sig_chunks, _) = wire[start..].as_chunks_mut::<64>();
            for chunk in sig_chunks {
                chunk.copy_from_slice(&[9u8; 64]);
            }
            Ok(base64::engine::general_purpose::STANDARD.encode(wire))
        }
        fn submit(
            &self,
            _admitted: &arb_strategy::risk::AdmittedExecution,
            _sealed: &arb_tx::SealedV1,
        ) -> ArbResult<Signature> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Signature::from([9u8; 64]))
        }
    }

    struct Harness {
        engine: Engine,
        loop_def: ArbLoop,
        clock: ClockContext,
        accounts: FlashArbAccounts,
        sim_calls: Arc<AtomicUsize>,
        submit_calls: Arc<AtomicUsize>,
    }

    fn test_clock() -> ClockContext {
        ClockContext {
            slot: Slot(SLOT),
            epoch: 42,
            unix_timestamp: 1_800_000_000,
        }
    }

    fn build_engine(shadow: bool) -> Harness {
        let dex: Arc<dyn DexAdapter> =
            Arc::new(arb_meteora_dlmm::MeteoraDlmmAdapter::mainnet(0).expect("adapter"));
        let flash: Arc<dyn FlashLoanSource> =
            Arc::new(arb_kamino_klend::KaminoKlendAdapter::mainnet(0));

        let loan_mint = Pubkey::new_unique();
        let mid_mint = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let reserve_key = Pubkey::new_unique();
        let lending_market = Pubkey::new_unique();

        let store = AccountStore::new();

        for (pool, price) in [(&pool_a, Q64_64_ONE), (&pool_b, 1u128 << 63)] {
            let mut lb_pair: LbPair = zeroed();
            lb_pair.pair_type = 0;
            lb_pair.active_id = 0;
            lb_pair.bin_step = 10;
            lb_pair.status = 0;
            lb_pair.activation_type = 0;
            lb_pair.token_x_mint = loan_mint;
            lb_pair.token_y_mint = mid_mint;
            lb_pair.reserve_x = commons::derive_reserve_pda(loan_mint, *pool).0;
            lb_pair.reserve_y = commons::derive_reserve_pda(mid_mint, *pool).0;
            lb_pair.oracle = commons::derive_oracle_pda(*pool).0;
            lb_pair.base_key = Pubkey::new_unique();
            lb_pair.bin_array_bitmap[8] |= 1;

            let mut data = LB_PAIR_DISC.to_vec();
            data.extend_from_slice(bytemuck::bytes_of(&lb_pair));
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: *pool,
                    owner: dex.program_id(),
                    data: std::sync::Arc::from(data),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply pool");

            let bin_array: Pubkey = commons::derive_bin_array_pda(*pool, 0).0;
            let mut bin_array_struct: BinArray = zeroed();
            bin_array_struct.index = 0;
            bin_array_struct.lb_pair = *pool;
            let bin = bin_array_struct.get_bin_mut(0).expect("bin 0");
            bin.amount_x = 1_000_000_000_000;
            bin.amount_y = 1_000_000_000_000;
            bin.price = price;
            let mut bin_data = BIN_ARRAY_DISC.to_vec();
            bin_data.extend_from_slice(bytemuck::bytes_of(&bin_array_struct));
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: bin_array,
                    owner: dex.program_id(),
                    data: std::sync::Arc::from(bin_data),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply bin array");

            for (reserve, mint) in [
                (lb_pair.reserve_x, loan_mint),
                (lb_pair.reserve_y, mid_mint),
            ] {
                store
                    .apply(arb_ingestion::AccountUpdate {
                        pubkey: reserve,
                        owner: spl_token::ID,
                        data: std::sync::Arc::from(token_account_bytes(
                            pool,
                            &mint,
                            10_000_000_000_000,
                        )),
                        slot: SLOT,
                        write_version: 1,
                        provider: arb_types::ProviderId::new("fixture"),
                        received_at_ns: arb_types::UnixTimestampNs(0),
                    })
                    .expect("apply pool reserve");
            }

            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: lb_pair.oracle,
                    owner: dex.program_id(),
                    data: std::sync::Arc::from(oracle_bytes()),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply oracle");
        }

        for mint in [loan_mint, mid_mint] {
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: mint,
                    owner: spl_token::ID,
                    data: std::sync::Arc::from(classic_mint_bytes()),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply mint");
        }

        let mut reserve: Reserve = zeroed();
        reserve.last_update.slot = SLOT - 1;
        reserve.last_update.stale = 0;
        reserve.lending_market = lending_market;
        reserve.liquidity.mint_pubkey = loan_mint;
        let vault_pdas =
            klend_interface::pda::ReservePdas::derive(&flash.program_id(), &reserve_key);
        reserve.liquidity.supply_vault = vault_pdas.liquidity_supply_vault;
        reserve.liquidity.fee_vault = vault_pdas.fee_vault;
        reserve.collateral.mint_pubkey = vault_pdas.collateral_mint;
        reserve.collateral.supply_vault = vault_pdas.collateral_supply_vault;
        reserve.liquidity.total_available_amount = 1_000_000_000;
        reserve.liquidity.token_program = spl_token::ID;
        reserve.config.status = 0;
        reserve.config.fees.flash_loan_fee_sf = 0;

        let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
        reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));
        store
            .apply(arb_ingestion::AccountUpdate {
                pubkey: reserve_key,
                owner: flash.program_id(),
                data: std::sync::Arc::from(reserve_data),
                slot: SLOT,
                write_version: 1,
                provider: arb_types::ProviderId::new("fixture"),
                received_at_ns: arb_types::UnixTimestampNs(0),
            })
            .expect("apply reserve");
        // Kamino's required working set includes both reserve vault accounts.
        // Give the fixture valid SPL token-account headers owned by the lending
        // market authority so the executor tests exercise the current adapter
        // contract rather than failing at snapshot assembly.
        let (market_authority, _) =
            klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market);
        for vault in [reserve.liquidity.supply_vault, reserve.liquidity.fee_vault] {
            let mut vault_data = token_account_bytes(&market_authority, &loan_mint, 1_000_000_000);
            vault_data[108] = 1; // SPL Token AccountState::Initialized
            store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: vault,
                    owner: spl_token::ID,
                    data: std::sync::Arc::from(vault_data),
                    slot: SLOT,
                    write_version: 1,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply Kamino liquidity vault");
        }

        store
            .apply(arb_ingestion::AccountUpdate {
                pubkey: lending_market,
                owner: flash.program_id(),
                data: std::sync::Arc::from(vec![0u8; 8 + 256]),
                slot: SLOT,
                write_version: 1,
                provider: arb_types::ProviderId::new("fixture"),
                received_at_ns: arb_types::UnixTimestampNs(0),
            })
            .expect("apply market");

        let store = Arc::new(store);

        let risk = RiskConfig {
            max_notional_raw: 10_000_000,
            max_compute_unit_price: 0,
            ..RiskConfig::default()
        };
        let strategy = StrategyConfig {
            loan_mint_raw_per_lamport: Some((1, 1)),
            ..StrategyConfig::default()
        };

        let sim_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let policy = crate::ExecutionPolicy {
            app_mode: if shadow {
                arb_config::AppMode::Shadow
            } else {
                arb_config::AppMode::Canary
            },
            enable_live_submit: true,
            cluster_is_mainnet_beta: false,
        };
        let executor = Executor::new(
            policy,
            Box::new(CountingSimulator {
                units: 350_000,
                calls: Arc::clone(&sim_calls),
            }),
            Some(Box::new(CountingSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        );
        let executor = if shadow {
            executor
        } else {
            executor.with_signer_policy(arb_tx::SignerPolicy {
                allowed_programs: vec![dex.program_id(), flash.program_id()],
                allowed_tip_accounts: vec![],
                max_tx_value_lamports: 1_000_000_000,
                max_priority_fee_lamports: 1_000_000,
                max_tip_lamports: 1_000_000,
            })
        };

        let engine = Engine::new(dex, flash, store, risk, strategy, executor, Vec::new());

        let accounts = FlashArbAccounts {
            user: Pubkey::new_unique(),
            user_loan_ata: Pubkey::new_unique(),
            user_mid_ata: Pubkey::new_unique(),
            ata_setup_instructions: Vec::new(),
            temporary_token_accounts: Vec::new(),
        };

        Harness {
            engine,
            loop_def: ArbLoop {
                flash_reserve: reserve_key,
                loan_mint,
                pool_a,
                pool_b,
            },
            clock: test_clock(),
            accounts,
            sim_calls,
            submit_calls,
        }
    }

    #[test]
    fn shadow_cycle_stays_simulation_only() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("cycle")
            .report
            .expect("profitable fixture");

        assert!(report.net_profit_raw > 0, "net {}", report.net_profit_raw);
        assert!(report.loan_amount >= 2);
        match report.outcome {
            ExecutionOutcome::SimulatedOnly { reason, .. } => {
                assert_eq!(reason, "app mode does not allow live submission");
            }
            ExecutionOutcome::Submitted { .. } => panic!("shadow mode must never submit"),
            ExecutionOutcome::BundleSubmitted { .. } => panic!("shadow mode must never dispatch"),
        }
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 0);
        // Measured mode: ceiling probe (350k -> tuned 395k). The V1 fee is
        // CU-independent, so the quoted flat fallback (25_000) is already
        // final during search — no fee-change re-simulation is needed.
        assert_eq!(h.sim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(report.priority_fee_lamports, 25_000);
        assert_eq!(report.measured_cu_limit, 395_000);
    }

    #[test]
    fn measured_cu_preflight_uses_final_fee_instead_of_ceiling_fee() {
        // V1: fee is an absolute total from landed observations. The
        // per-CU market signal (2_000_000 micro/CU) is NOT multiplied by
        // any CU limit; the estimator's observed total (790_000) applies
        // unchanged at both the ceiling and the measured CU limit.
        let mut h = build_engine(true);
        h.engine.risk.compute_unit_limit = 1_400_000;
        h.engine.risk.max_compute_unit_price = 2_000_000;
        h.engine.risk.max_priority_fee_lamports = 3_000_000;
        let estimator = Arc::new(
            crate::v1_priority::V1PriorityEstimator::with_configured_caps(
                9_000, 25_000, 0, 1, 3_000_000,
            ),
        );
        estimator.observe(crate::v1_priority::V1PriorityObservation {
            priority_fee_lamports: 790_000,
            compute_units: 395_000,
            slot: 1,
            writable_fingerprint: crate::v1_priority::writable_fingerprint(&[]),
        });
        assert_eq!(
            estimator.estimate(&[], 0).applied_fee_lamports,
            790_000,
            "V1 total must not scale with the CU limit"
        );
        assert_eq!(estimator.estimate(&[], 0).applied_fee_lamports, 790_000);
        h.engine.v1_priority_estimator = Some(estimator);

        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("measured-CU preflight")
            .report
            .expect("profitable candidate must reach CU measurement before priority admission");

        assert_eq!(report.measured_cu_limit, 395_000);
        assert_eq!(report.priority_fee_lamports, 790_000);
        assert!(
            report.net_profit_raw >= h.engine.risk.min_net_profit_raw,
            "final measured fee must pass the configured profit floor"
        );
        // Ceiling probe + tuned-limit probe only: the CU-independent V1
        // fee (790_000) was already final during search, so no fee-change
        // re-simulation runs.
        assert_eq!(h.sim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 0);
    }

    /// Simulator that injects a landed priority-fee observation on its
    /// first call. In production a concurrent cycle's landed observation
    /// can arrive between the sizing search and the measured-CU reprice;
    /// injecting it from `simulate` (which runs during sealing, before
    /// the measured branch) reproduces that ordering deterministically.
    struct ObservingSimulator {
        estimator: Arc<crate::v1_priority::V1PriorityEstimator>,
        fee_lamports: u64,
        slot: u64,
        calls: Arc<AtomicUsize>,
    }
    impl Simulator for ObservingSimulator {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.estimator
                    .observe(crate::v1_priority::V1PriorityObservation {
                        priority_fee_lamports: self.fee_lamports,
                        compute_units: 395_000,
                        slot: self.slot,
                        writable_fingerprint: crate::v1_priority::writable_fingerprint(&[]),
                    });
            }
            Ok(SimulationReport {
                units_consumed: 350_000,
                logs: vec![],
            })
        }
    }

    #[test]
    fn measured_cu_reprice_revokes_funnel_verdict_when_net_drops_below_floor() {
        // RUN14 funnel regression, end to end through `run_once`: the plan
        // is profitable + risk-passed + execution-eligible at search time
        // (fallback fee), then a landed V1 fee observation arrives before
        // the measured-CU reprice and pushes net below the floor. The
        // outcome must downgrade to ProfitCalculated with a negative net
        // and the funnel must not retain the stale eligible counts.
        let mut h = build_engine(true);
        h.engine.risk.compute_unit_limit = 1_400_000;
        h.engine.risk.max_priority_fee_lamports = 200_000_000_000;
        let estimator = Arc::new(
            crate::v1_priority::V1PriorityEstimator::with_configured_caps(
                9_000,
                25_000,
                0,
                1,
                1_000_000_000_000,
            ),
        );
        h.engine.v1_priority_estimator = Some(Arc::clone(&estimator));
        let sim_calls = Arc::new(AtomicUsize::new(0));
        h.engine.executor.simulator = Box::new(ObservingSimulator {
            estimator,
            fee_lamports: 100_000_000_000,
            slot: SLOT,
            calls: Arc::clone(&sim_calls),
        });

        let bh = MockBlockhashSource;
        let result = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("measured reprice downgrade is a normal outcome, not an error");

        assert!(result.report.is_none(), "downgraded plan must not execute");
        assert_eq!(
            result.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
        );
        let bd = &result.discovery.breakdown;
        assert!(
            bd.net_profit_raw < bd.min_required_profit_raw,
            "final net {} must be below floor {}: {bd:?}",
            bd.net_profit_raw,
            bd.min_required_profit_raw
        );
        assert_eq!(bd.decision, "below_min_profit_after_measured_cu_reprice");
        let funnel = h.engine.funnel_snapshot();
        assert_eq!(
            funnel.exact_priced, 1,
            "search did price the plan: {funnel:?}"
        );
        assert_eq!(
            funnel.above_min_profit, 0,
            "stale verdict revoked: {funnel:?}"
        );
        assert_eq!(funnel.risk_pass, 0, "stale verdict revoked: {funnel:?}");
        assert_eq!(
            funnel.execution_eligible, 0,
            "negative-net route must never remain execution eligible: {funnel:?}"
        );
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 0);
        assert!(sim_calls.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn bundle_keys_excludes_slot_inconsistent_optional_keys() {
        // Optional accounts hydrated by an earlier batch carry old slots;
        // including them made same-slot required bundles reject as
        // incoherent (RUN14 shadow: ready=0 under MAX_SLOT_SKEW=0 despite
        // atomic required fetches). Stale optionals are now excluded;
        // slot-consistent optionals are still included.
        let mut h = build_engine(true);
        h.engine.risk.max_slot_skew = 0;
        let required = Pubkey::new_unique();
        let stale_optional = Pubkey::new_unique();
        let fresh_optional = Pubkey::new_unique();
        let apply = |key: Pubkey, slot: u64| {
            h.engine
                .store
                .apply(arb_ingestion::AccountUpdate {
                    pubkey: key,
                    owner: Pubkey::default(),
                    data: std::sync::Arc::from(vec![7u8; 8].into_boxed_slice()),
                    slot,
                    write_version: slot,
                    provider: arb_types::ProviderId::new("fixture"),
                    received_at_ns: arb_types::UnixTimestampNs(0),
                })
                .expect("apply fixture account");
        };
        apply(stale_optional, SLOT - 100);
        apply(required, SLOT);
        apply(fresh_optional, SLOT);

        let view = h
            .engine
            .bundle_keys(&[required], &[stale_optional, fresh_optional], h.clock)
            .expect("required bundle must not be poisoned by stale optional");
        assert!(view.get(&required).is_some());
        assert!(
            view.get(&fresh_optional).is_some(),
            "consistent optional included"
        );
        assert!(
            view.get(&stale_optional).is_none(),
            "slot-inconsistent optional must be excluded, not poison the bundle"
        );
        assert!(view.coherent(0).is_ok());
    }

    #[test]
    fn fixed_cu_mode_simulates_once_and_stale_oracle_rejects() {
        let mut h = build_engine(true);
        h.engine.risk.compute_unit_limit_mode = ComputeUnitLimitMode::Fixed;
        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .unwrap()
            .report
            .unwrap();
        assert_eq!(h.sim_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.measured_cu_limit, h.engine.risk.compute_unit_limit);

        struct StaleOracle;
        impl PriceOracle for StaleOracle {
            fn quote_lamports_to_loan(
                &self,
                _loan_mint: &solana_pubkey::Pubkey,
                _loan_reserve: &solana_pubkey::Pubkey,
                slot: u64,
                _now_ms: u64,
                _cluster_unix_timestamp: i64,
            ) -> ArbResult<OracleQuote> {
                Ok(OracleQuote {
                    price_num: 1,
                    price_den: 1,
                    confidence_bps: 0,
                    slot,
                    timestamp_ms: 1,
                    source: "stale-test".into(),
                    oracle_id: "stale:1".into(),
                })
            }
        }
        h.engine = h.engine.with_price_oracle(Arc::new(StaleOracle));
        h.engine.strategy.max_price_age_ms = 1_000;
        let err = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            ArbError::Risk(arb_errors::RiskRejection::OracleStale { .. })
        ));
    }

    #[test]
    fn canary_cycle_submits_after_simulation() {
        let h = build_engine(false);
        let bh = MockBlockhashSource;
        let report = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect("cycle")
            .report
            .expect("profitable fixture");

        match report.outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                assert_eq!(signature, Signature::from([9u8; 64]).to_string());
            }
            ExecutionOutcome::BundleSubmitted { .. } => panic!("canary must submit via RPC"),
            ExecutionOutcome::SimulatedOnly { .. } => panic!("canary must submit"),
        }
        assert_eq!(h.submit_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn kill_switch_blocks_the_two_pool_cycle() {
        let h = build_engine(true);
        h.engine.executor.kill_switch.engage("test");
        let bh = MockBlockhashSource;
        let err = h
            .engine
            .run_once(
                &h.loop_def,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .expect_err("kill switch must stop the cycle before dispatch");
        assert!(err.to_string().contains("kill switch"), "{err}");
    }

    #[test]
    fn missing_pool_state_rejects_before_sizing() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;
        let ghost = ArbLoop {
            flash_reserve: h.loop_def.flash_reserve,
            loan_mint: h.loop_def.loan_mint,
            pool_a: Pubkey::new_unique(),
            pool_b: h.loop_def.pool_b,
        };
        let err = h
            .engine
            .run_once(
                &ghost,
                h.clock,
                &h.accounts,
                &bh.latest_blockhash().unwrap(),
                1,
            )
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }
    /// Hot-path latency benchmark (run explicitly):
    /// `cargo test -p arb-executor bench_shadow_run_once --release -- --ignored --nocapture`
    /// Measures the full opportunity-to-simulation pipeline (view build,
    /// sizing, pricing, admission, seal, simulation) on the deterministic
    /// shadow fixture. Safety checks are never skipped, so this is the true
    /// per-cycle lower bound for the executor hot path.
    #[test]
    #[ignore = "benchmark: run with --ignored; measures hot-path latency percentiles"]
    fn bench_shadow_run_once() {
        let h = build_engine(true);
        let bh = MockBlockhashSource;
        // Warm-up (caches, allocator, branch predictors).
        for _ in 0..50 {
            let _ = h
                .engine
                .run_once(
                    &h.loop_def,
                    h.clock,
                    &h.accounts,
                    &bh.latest_blockhash().unwrap(),
                    1,
                )
                .expect("cycle")
                .report
                .expect("profitable fixture");
        }
        let iterations = 2_000usize;
        let mut samples: Vec<u128> = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = std::time::Instant::now();
            let _ = h
                .engine
                .run_once(
                    &h.loop_def,
                    h.clock,
                    &h.accounts,
                    &bh.latest_blockhash().unwrap(),
                    1,
                )
                .expect("cycle")
                .report
                .expect("profitable fixture");
            samples.push(start.elapsed().as_micros());
        }
        samples.sort_unstable();
        let pct = |p: f64| -> u128 {
            let idx = ((p / 100.0) * (samples.len() as f64 - 1.0)).round() as usize;
            samples[idx.min(samples.len() - 1)]
        };
        let total_us: u128 = samples.iter().sum();
        println!(
            "shadow run_once hot path over {} iterations: p50={}us p95={}us p99={}us max={}us mean={}us throughput={:.0}/s",
            iterations,
            pct(50.0),
            pct(95.0),
            pct(99.0),
            samples[samples.len() - 1],
            total_us / iterations as u128,
            1_000_000.0 / (total_us as f64 / iterations as f64),
        );
    }
}

#[cfg(test)]
mod final_output_floor_tests {
    use arb_strategy::tx_limits::required_final_leg_output;

    #[test]
    fn final_swap_floor_covers_repayment_costs_and_minimum_net_profit() {
        // Gross = 100, net = 70 means 30 raw units of external costs.
        assert_eq!(
            required_final_leg_output(1_000, 100, 70, 20).unwrap(),
            1_050
        );
    }

    #[test]
    fn final_swap_floor_rejects_inconsistent_profit_ledger() {
        assert!(required_final_leg_output(1_000, 70, 100, 20).is_err());
    }

    #[test]
    fn final_swap_floor_checks_negative_threshold_and_overflow() {
        assert!(required_final_leg_output(1_000, 100, 70, -1).is_err());
        assert!(required_final_leg_output(u64::MAX, 100, 70, 20).is_err());
        assert!(required_final_leg_output(1_000, i128::MAX, i128::MIN, 1).is_err());
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use crate::{SimulationReport, Simulator};
    use arb_config::AppMode;
    use arb_ingestion::AccountUpdate;
    use arb_protocol_interface::{FlashLoanTerms, ProtocolQuote};
    use arb_strategy::risk::KillSwitch;
    use arb_types::{ProviderId, Slot, TokenPair, UnixTimestampNs};
    use solana_instruction::Instruction;
    use solana_pubkey::Pubkey;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SLOT: u64 = 200;

    /// A DEX whose discovered key set depends on what the current view already
    /// holds, so successive discovery rounds grow the set deterministically.
    /// `diverge` makes every call surface a brand-new (already-fetched) key so
    /// the set never reaches a fixpoint.
    struct ScriptedDex {
        program: Pubkey,
        loan: Pubkey,
        mid: Pubkey,
        trigger: Pubkey,
        extra: Pubkey,
        diverge: bool,
        filler: Vec<Pubkey>,
        calls: Arc<AtomicUsize>,
    }

    impl DexAdapter for ScriptedDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            Ok(TokenPair {
                x: self.loan,
                y: self.mid,
            })
        }

        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> ArbResult<arb_protocol_interface::MintIdentity> {
            Ok(arb_protocol_interface::MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }

        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.diverge {
                let n = self.calls.load(Ordering::SeqCst);
                let mut required = vec![self.trigger];
                required.extend(self.filler.iter().take(n).copied());
                return Ok(DiscoveredKeys {
                    required,
                    optional: Vec::new(),
                });
            }
            let mut required = vec![self.trigger];
            if bootstrap.get(&self.trigger).is_some() {
                required.push(self.extra);
            }
            Ok(DiscoveredKeys {
                required,
                optional: Vec::new(),
            })
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            unimplemented!("discovery tests never quote")
        }

        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<Instruction> {
            unimplemented!("discovery tests never build")
        }
    }

    struct MockFlash {
        program: Pubkey,
        reserve: Pubkey,
    }

    impl FlashLoanSource for MockFlash {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            unimplemented!("discovery tests never price")
        }

        #[allow(clippy::too_many_arguments)]
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            _user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            unimplemented!("discovery tests never build")
        }

        fn required_accounts(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![self.reserve])
        }
    }

    struct NoopSim;
    impl Simulator for NoopSim {
        fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
            unimplemented!("discovery tests never simulate")
        }
    }

    fn put(store: &AccountStore, key: Pubkey, slot: u64) {
        store
            .apply(AccountUpdate {
                pubkey: key,
                owner: Pubkey::new_unique(),
                data: std::sync::Arc::from(&[0u8; 8][..]),
                slot,
                write_version: 1,
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            })
            .expect("apply");
    }

    fn engine(
        dex: Arc<dyn DexAdapter>,
        flash: Arc<dyn FlashLoanSource>,
        store: Arc<AccountStore>,
        max_slot_skew: u64,
        max_staleness_slots: u64,
    ) -> Engine {
        let risk = RiskConfig {
            max_slot_skew,
            max_staleness_slots,
            ..RiskConfig::default()
        };
        let executor = Executor::new(
            crate::ExecutionPolicy {
                app_mode: AppMode::Shadow,
                enable_live_submit: false,
                cluster_is_mainnet_beta: false,
            },
            Box::new(NoopSim),
            None,
            KillSwitch::new(),
        );
        Engine::new(
            dex,
            flash,
            store,
            risk,
            StrategyConfig::default(),
            executor,
            Vec::new(),
        )
    }

    fn loop_def(reserve: Pubkey, loan: Pubkey, a: Pubkey, b: Pubkey) -> ArbLoop {
        ArbLoop {
            flash_reserve: reserve,
            loan_mint: loan,
            pool_a: a,
            pool_b: b,
        }
    }

    fn clock() -> ClockContext {
        ClockContext {
            slot: Slot(SLOT),
            epoch: 42,
            unix_timestamp: 1_800_000_000,
        }
    }

    #[test]
    fn multiple_discovery_rounds_converge_and_include_revealed_account() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();
        let extra = Pubkey::new_unique();
        let calls = Arc::new(AtomicUsize::new(0));

        let store = AccountStore::new();
        for k in [reserve, loan, a, b, trigger, extra] {
            put(&store, k, SLOT);
        }
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra,
            diverge: false,
            filler: Vec::new(),
            calls: Arc::clone(&calls),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let view = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .expect("converges");
        // `extra` only becomes discoverable after `trigger` is in the view, so
        // its presence proves more than one discovery round ran.
        assert!(view.get(&trigger).is_some());
        assert!(
            view.get(&extra).is_some(),
            "second-round account must be present"
        );
        // 2 pools * (initial + 2 loop rounds + 1 fixpoint check) = 8 calls.
        assert!(calls.load(Ordering::SeqCst) >= 6, "multiple rounds ran");
    }

    #[test]
    fn missing_required_account_rejects() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let missing = Pubkey::new_unique(); // never put in the store

        let store = AccountStore::new();
        for k in [reserve, loan, a, b] {
            put(&store, k, SLOT);
        }
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger: missing, // required key absent from the store
            extra: Pubkey::new_unique(),
            diverge: false,
            filler: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn missing_optional_account_is_tolerated() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();
        let optional = Pubkey::new_unique(); // optional, absent from the store

        let store = AccountStore::new();
        for k in [reserve, loan, a, b, trigger] {
            put(&store, k, SLOT);
        }
        // A dex that reports `optional` as an optional key.
        struct OptDex {
            program: Pubkey,
            loan: Pubkey,
            mid: Pubkey,
            trigger: Pubkey,
            optional: Pubkey,
        }
        impl DexAdapter for OptDex {
            fn program_id(&self) -> Pubkey {
                self.program
            }
            fn pool_mints(&self, _p: &Pubkey, _v: &SnapshotView) -> ArbResult<TokenPair> {
                Ok(TokenPair {
                    x: self.loan,
                    y: self.mid,
                })
            }
            fn mint_identity(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _mint: &Pubkey,
            ) -> ArbResult<arb_protocol_interface::MintIdentity> {
                Ok(arb_protocol_interface::MintIdentity {
                    token_program: Pubkey::default(),
                    decimals: 9,
                })
            }
            fn discover_account_keys(
                &self,
                _p: &Pubkey,
                _b: &SnapshotView,
                _s: SwapForY,
            ) -> ArbResult<DiscoveredKeys> {
                Ok(DiscoveredKeys {
                    required: vec![self.trigger],
                    optional: vec![self.optional],
                })
            }
            fn quote_exact_in(
                &self,
                _p: &Pubkey,
                _v: &SnapshotView,
                _a: u64,
                _s: SwapForY,
            ) -> ArbResult<ProtocolQuote> {
                unimplemented!()
            }
            fn build_swap_instruction(
                &self,
                _p: &Pubkey,
                _v: &SnapshotView,
                _q: &ProtocolQuote,
                _m: u64,
                _u: &Pubkey,
                _i: &Pubkey,
                _o: &Pubkey,
            ) -> ArbResult<Instruction> {
                unimplemented!()
            }
        }
        let dex = Arc::new(OptDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            optional,
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let view = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .expect("optional absence is tolerated");
        assert!(view.get(&trigger).is_some());
        assert!(view.get(&optional).is_none());
    }

    #[test]
    fn non_converging_discovery_is_rejected() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();
        let filler: Vec<Pubkey> = (0..64).map(|_| Pubkey::new_unique()).collect();

        let store = AccountStore::new();
        for k in [reserve, loan, a, b, trigger] {
            put(&store, k, SLOT);
        }
        for k in &filler {
            put(&store, *k, SLOT);
        }
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra: Pubkey::new_unique(),
            diverge: true,
            filler,
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        let eng = engine(dex, flash, Arc::new(store), 100, 100);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(
            err.to_string().contains("did not converge"),
            "expected non-convergence rejection, got {err}"
        );
    }

    #[test]
    fn stale_snapshot_is_rejected() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();

        let store = AccountStore::new();
        // One bootstrap account is far older than the head slot.
        put(&store, reserve, SLOT);
        put(&store, loan, SLOT);
        put(&store, a, SLOT - 100);
        put(&store, b, SLOT);
        put(&store, trigger, SLOT);
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra: Pubkey::new_unique(),
            diverge: false,
            filler: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        // max_staleness_slots = 10, age = 100 -> stale.
        let eng = engine(dex, flash, Arc::new(store), 100, 10);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(err.to_string().contains("stale"), "{err}");
    }

    #[test]
    fn slot_inconsistency_is_rejected() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let reserve = Pubkey::new_unique();
        let trigger = Pubkey::new_unique();

        let store = AccountStore::new();
        // Slots spread across the bundle exceed max_slot_skew.
        put(&store, reserve, SLOT);
        put(&store, loan, SLOT);
        put(&store, a, SLOT - 50);
        put(&store, b, SLOT);
        put(&store, trigger, SLOT);
        let dex = Arc::new(ScriptedDex {
            program: Pubkey::new_unique(),
            loan,
            mid,
            trigger,
            extra: Pubkey::new_unique(),
            diverge: false,
            filler: Vec::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let flash = Arc::new(MockFlash {
            program: Pubkey::new_unique(),
            reserve,
        });
        // Staleness large enough not to trip, skew = 2 < spread 50 -> incoherent.
        let eng = engine(dex, flash, Arc::new(store), 2, 1_000);

        let err = eng
            .build_view(&loop_def(reserve, loan, a, b), clock())
            .unwrap_err();
        assert!(err.to_string().contains("incoherent"), "{err}");
    }
}
