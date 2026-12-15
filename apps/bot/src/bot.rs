//! Engine-loop coordinator state: the `Bot` struct and its small helper
//! methods shared by the cycle, feed, and pending-submission modules.

use crate::submission_journal::{PendingSubmission, SubmissionJournal};
use arb_errors::{ArbError, ArbResult, StateError};
use arb_executor::engine::Engine;
use arb_executor::landing::LandingTracker;
use arb_executor::metrics::Metrics;
use arb_ingestion::{DedupTracker, IngestionPipeline, MultiSourceNormalizer};
use arb_provider::PooledRpcTransport;
use arb_state::AccountStore;
use arb_strategy::risk::{KillSwitch, RiskLedger};
use arb_strategy::ArbLoop;
use solana_pubkey::Pubkey;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::clock::parse_clock_payload;
use crate::feed::ShardedAccountFeed;
use crate::pool_bundle::PoolBundleCache;
use crate::realized_pnl_ledger::RealizedPnlLedger;
use crate::rpc::RpcLandingStatusSource;
use crate::rpc::{FailoverRpcFetcher, RpcFetcher};
use crate::universe::{InventoryPool, InventoryReserve};

pub(crate) struct Bot {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) fetcher: FailoverRpcFetcher,
    pub(crate) finalized_fetcher: RpcFetcher,

    pub(crate) feed: ShardedAccountFeed,
    pub(crate) normalizer: MultiSourceNormalizer,
    pub(crate) store: Arc<AccountStore>,
    pub(crate) engine: Engine,
    pub(crate) dedup: DedupTracker,
    pub(crate) pipeline: IngestionPipeline,
    pub(crate) risk: arb_config::RiskConfig,
    pub(crate) loops: Vec<ArbLoop>,
    /// Full ranked pool metadata used to discover routes beyond configured pairs.
    pub(crate) pool_universe: Vec<InventoryPool>,
    /// Kamino reserve starts whose mints occur in the selected pool universe.
    pub(crate) flash_reserves: Vec<InventoryReserve>,
    /// Round-robin cursor over bounded multi-hop route hydration work.
    pub(crate) multi_hop_route_cursor: usize,
    /// Keys that must never be evicted from the live WebSocket feed.
    pub(crate) protected_subscription_keys: HashSet<Pubkey>,
    /// Last hydration cycle that used each temporary account subscription.
    pub(crate) subscription_last_used_cycle: HashMap<Pubkey, u64>,
    /// Monotonic cycle counter used by subscription leases.
    pub(crate) multi_hop_cycle_count: u64,
    pub(crate) tracked_keys: Vec<Pubkey>,
    /// Optional PDAs (e.g. uninitialized DLMM bitmap extensions / distant bin arrays)
    /// that may legitimately return `None` from `getMultipleAccounts` during rebuilds.
    pub(crate) optional_keys: HashSet<Pubkey>,
    /// Accounts modified since the last engine cycle (dirty-queue filtering).
    pub(crate) dirty_keys: HashSet<Pubkey>,
    /// Forces full-loop re-evaluation (startup, rebuild, or periodic sweep).
    pub(crate) all_loops_dirty: bool,
    /// Inverted index mapping each tracked account to dependent two-leg loop indices.
    pub(crate) loop_account_index: HashMap<Pubkey, Vec<usize>>,
    /// Counter used to run a periodic full-loop sweep even without pool writes.
    pub(crate) cycle_sweep_counter: u64,
    /// Shared with the optional Yellowstone worker; refreshed on a 5s poll in `yellowstone_grpc`.
    pub(crate) grpc_tracked_keys: Option<Arc<std::sync::RwLock<BTreeSet<Pubkey>>>>,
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
    pub(crate) audit: Arc<crate::audit::AuditLogger>,
    pub(crate) pool_bundle_cache: PoolBundleCache,
    pub(crate) eval_parallelism: usize,
    pub(crate) pending_exposures: HashMap<String, (Pubkey, Pubkey, u64)>,
    pub(crate) consecutive_reconcile_divergences: u32,
    /// `None` max means unbounded live submits, the historical default.
    pub(crate) live_submit_budget: crate::live_submit::LiveSubmitBudget,
    /// Wall-clock search limit. Does not cut short a submit already awaiting confirmation.
    pub(crate) max_runtime: Option<Duration>,
    /// Process start used by the search-window cap.
    pub(crate) search_started_at: Instant,
    /// When the live-submit budget first became exhausted. Starts the confirmation wait.
    pub(crate) budget_exhausted_at: Option<Instant>,
}

impl Bot {
    /// Clock for a WebSocket cycle. The slot is the notification slot stored
    /// with the clock sysvar account, not a fresh HTTP read.
    pub(crate) fn clock_from_store(&self) -> ArbResult<arb_types::ClockContext> {
        let key = solana_sdk::sysvar::clock::ID;
        let snap = self.store.get(&key).ok_or_else(|| {
            ArbError::State(StateError::MissingSnapshot(
                "clock sysvar is not in the WebSocket store".into(),
            ))
        })?;
        parse_clock_payload(&snap.data, snap.slot)
    }

    /// Associates tracked account keys with a two-leg loop index for dirty filtering.
    pub(crate) fn register_loop_keys(&mut self, loop_index: usize, keys: &[Pubkey]) {
        for key in keys {
            let entry = self.loop_account_index.entry(*key).or_default();
            if !entry.contains(&loop_index) {
                entry.push(loop_index);
            }
        }
    }

    /// Marks every configured loop dirty so the next cycle evaluates the full set.
    pub(crate) fn mark_all_loops_dirty(&mut self) {
        self.all_loops_dirty = true;
        self.dirty_keys.clear();
    }
}
