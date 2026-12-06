//! Engine-loop coordinator state: the `Bot` struct and its small helper
//! methods shared by the cycle, feed, and pending-submission modules.

use crate::submission_journal::{PendingSubmission, SubmissionJournal};
use arb_errors::ArbResult;
use arb_executor::engine::Engine;
use arb_executor::landing::LandingTracker;
use arb_executor::metrics::Metrics;
use arb_ingestion::{DedupTracker, IngestionPipeline, SolanaWebSocketProvider};
use arb_provider::PooledRpcTransport;
use arb_state::AccountStore;
use arb_strategy::risk::{KillSwitch, RiskLedger};
use arb_strategy::ArbLoop;
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::feed::apply_fetch_round;
use crate::realized_pnl_ledger::RealizedPnlLedger;
use crate::rpc::RpcLandingStatusSource;
use crate::rpc::{FailoverRpcFetcher, RpcFetcher};

pub(crate) struct Bot {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) fetcher: FailoverRpcFetcher,
    pub(crate) finalized_fetcher: RpcFetcher,

    pub(crate) feed: SolanaWebSocketProvider,
    pub(crate) store: Arc<AccountStore>,
    pub(crate) engine: Engine,
    pub(crate) dedup: DedupTracker,
    pub(crate) pipeline: IngestionPipeline,
    pub(crate) risk: arb_config::RiskConfig,
    pub(crate) loops: Vec<ArbLoop>,
    pub(crate) tracked_keys: Vec<Pubkey>,
    pub(crate) write_version_counter: AtomicU64,
    pub(crate) kill_switch: KillSwitch,
    pub(crate) kill_switch_file: Option<PathBuf>,
    pub(crate) kill_switch_auto_reset_after_secs: u64,
    pub(crate) max_data_loss_secs: u64,
    pub(crate) poll: Duration,
    pub(crate) max_feed_events_per_tick: usize,
    pub(crate) max_consecutive_failures: u32,
    pub(crate) landing_source: RpcLandingStatusSource,
    pub(crate) landing_tracker: Arc<LandingTracker>,
    pub(crate) landing_poll_interval_ms: u64,
    pub(crate) max_landing_polls_per_tick: usize,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) pending: Vec<PendingSubmission>,
    pub(crate) submission_journal: Arc<Mutex<SubmissionJournal>>,
    pub(crate) realized_pnl_ledger: RealizedPnlLedger,
    pub(crate) risk_ledger: Arc<RiskLedger>,
    pub(crate) wallet: Pubkey,
    pub(crate) jito_bundle_enabled: bool,
    pub(crate) jito_block_engine_url: String,
    pub(crate) jito_tip_accounts: Vec<String>,
    pub(crate) jito_tip_allowlist: HashSet<String>,
    pub(crate) telegram: std::sync::Mutex<crate::telegram::TelegramReporter>,
    pub(crate) jito_tip_refresh_secs: u64,
    pub(crate) last_jito_tip_refresh: Instant,
    pub(crate) last_pending_poll_ms: u64,
    pub(crate) cycles_since_reconcile: u64,
    pub(crate) account_refresh_period: Option<Duration>,
    pub(crate) last_account_refresh: Instant,
    pub(crate) audit: Arc<crate::audit::AuditLogger>,
    pub(crate) discovery_cache: HashMap<(Pubkey, Pubkey, Pubkey), Vec<Pubkey>>,
    pub(crate) eval_parallelism: usize,
    pub(crate) pending_exposures: HashMap<String, (Pubkey, Pubkey, u64)>,
    pub(crate) consecutive_reconcile_divergences: u32,
}

impl Bot {
    /// Whether this WebSocket-driven cycle should also refetch every tracked
    /// account over HTTP. Keeps idle accounts from drifting behind
    /// WebSocket-updated ones when a period is configured.
    pub(crate) fn account_refresh_due(&mut self) -> bool {
        match self.account_refresh_period {
            Some(period) if self.last_account_refresh.elapsed() >= period => {
                self.last_account_refresh = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Refetch accounts in one same-context HTTP round so their slots
    /// realign, then the caller can retry a bundle that failed only because
    /// WebSocket-updated accounts ran ahead of HTTP-fetched ones.
    pub(crate) fn refresh_loop_keys(&self, keys: &[Pubkey]) -> ArbResult<()> {
        let fresh_version = self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let started = Instant::now();
        let result = apply_fetch_round(&self.fetcher, &self.store, keys, fresh_version);
        Metrics::observe(&self.metrics.account_fetch_latency, started.elapsed());
        result.map(|_| ())
    }
}
