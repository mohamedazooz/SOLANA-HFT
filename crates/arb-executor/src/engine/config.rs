use super::Engine;
use crate::funnel::DiscoveryFunnel;
use crate::landing::LandingTracker;
use crate::tip_floor::TipFloorSource;
use crate::Executor;
use arb_config::RiskConfig;
use arb_config::StrategyConfig;
use arb_protocol_interface::DexAdapter;
use arb_protocol_interface::FlashLoanSource;
use arb_state::AccountStore;
use arb_strategy::costs::PriceOracle;
use arb_strategy::risk::PoolExposureLedger;
use arb_strategy::risk::RiskLedger;
use arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE;
use arb_types::ClockContext;
use std::sync::Arc;

impl Engine {
    /// Creates an engine from its DEX adapter, flash-loan source, account store, risk and strategy configuration, executor, and Jito tip accounts.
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
            dex_router: None,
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
            cu_estimate_cache: super::seal::CuEstimateCache::default(),
        }
    }

    /// Installs `router` so per-pool adapter verification status is resolved
    /// via [`arb_protocol_interface::MultiDexRouter::pool_verification_status`].
    pub fn with_dex_router(mut self, router: Arc<arb_protocol_interface::MultiDexRouter>) -> Self {
        self.dex_router = Some(router);
        self
    }

    /// Resolve the [`arb_protocol_interface::AdapterVerificationStatus`] of
    /// each participating pool for `LiveSubmit` eligibility checks.
    pub(crate) fn pool_verification_statuses(
        &self,
        pools: &[solana_pubkey::Pubkey],
        view: &arb_types::SnapshotView,
    ) -> Vec<(
        solana_pubkey::Pubkey,
        arb_protocol_interface::AdapterVerificationStatus,
    )> {
        pools
            .iter()
            .map(|pool| {
                let status = if let Some(router) = &self.dex_router {
                    view.get(pool)
                        .and_then(|snap| router.pool_verification_status(&snap.owner))
                        .unwrap_or(arb_protocol_interface::AdapterVerificationStatus::Unverified)
                } else {
                    self.dex.verification_status()
                };
                (*pool, status)
            })
            .collect()
    }

    /// Counts for the latest cycle: marginal-filter passes, exact sizes, and
    /// plans whose net profit clears `min_net_profit_raw`.
    pub fn discovery_funnel(&self) -> (u64, u64, u64) {
        self.funnel.legacy_triple()
    }

    /// Returns a plain-value snapshot of the current discovery funnel counters.
    pub fn funnel_snapshot(&self) -> crate::funnel::DiscoveryFunnelSnapshot {
        self.funnel.snapshot()
    }

    /// Resets the discovery funnel counters for a new cycle.
    pub fn reset_discovery_funnel(&self) {
        self.funnel.reset();
    }

    /// Installs `oracle` as the freshness-bounded price oracle used to value lamports in the loan mint.
    pub fn with_price_oracle(mut self, oracle: Arc<dyn PriceOracle>) -> Self {
        self.price_oracle = Some(oracle);
        self
    }

    /// Installs `ledger` as the per-pool notional exposure ledger.
    pub fn with_pool_exposure(mut self, ledger: Arc<PoolExposureLedger>) -> Self {
        self.pool_exposure = Some(ledger);
        self
    }

    /// Sets the per-signature lamport fee and its ceiling guard used in cost accounting.
    pub fn with_signature_fee_policy(
        mut self,
        lamports_per_signature: u64,
        max_lamports_per_signature: u64,
    ) -> Self {
        self.lamports_per_signature = lamports_per_signature;
        self.max_lamports_per_signature = max_lamports_per_signature;
        self
    }

    /// Sets the optional Jito `jitodontfront` sandwich-protection account.
    pub fn with_dont_front_account(mut self, account: Option<solana_pubkey::Pubkey>) -> Self {
        self.dont_front_account = account;
        self
    }

    /// Installs the shared set of WebSocket-confirmed account subscriptions.
    pub fn with_confirmed_live_keys(
        mut self,
        keys: Arc<std::sync::RwLock<std::collections::HashSet<solana_pubkey::Pubkey>>>,
    ) -> Self {
        self.confirmed_live_keys = Some(keys);
        self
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
}
