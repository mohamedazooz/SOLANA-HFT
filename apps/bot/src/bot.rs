//! Engine-loop coordinator state: the `Bot` struct and its small helper
//! methods shared by the cycle, feed, and pending-submission modules.

use crate::submission_journal::{PendingSubmission, SubmissionJournal};
use arb_errors::{ArbError, ArbResult, StateError};
use arb_executor::engine::Engine;
use arb_executor::landing::LandingTracker;
use arb_executor::metrics::Metrics;
use arb_ingestion::{DedupTracker, IngestionPipeline};
use arb_provider::PooledRpcTransport;
use arb_state::AccountStore;
use arb_strategy::risk::{KillSwitch, RiskLedger};
use arb_strategy::ArbLoop;
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WsTickRoleCounters {
    pub(crate) total: u64,
    pub(crate) clock: u64,
    pub(crate) pool: u64,
    pub(crate) tick_array: u64,
    pub(crate) bin_array: u64,
    pub(crate) vault: u64,
    pub(crate) reserve: u64,
    pub(crate) other: u64,
}

pub(crate) struct Bot {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) fetcher: FailoverRpcFetcher,
    pub(crate) finalized_fetcher: RpcFetcher,

    pub(crate) feed: ShardedAccountFeed,
    pub(crate) store: Arc<AccountStore>,
    pub(crate) engine: Engine,
    pub(crate) dedup: DedupTracker,
    pub(crate) pipeline: IngestionPipeline,
    pub(crate) risk: arb_config::RiskConfig,
    pub(crate) loops: Arc<[ArbLoop]>,
    /// Full ranked pool metadata used to discover routes beyond configured pairs.
    pub(crate) pool_universe: Vec<InventoryPool>,
    /// Kamino reserve starts whose mints occur in the selected pool universe.
    pub(crate) flash_reserves: Vec<InventoryReserve>,
    /// Round-robin cursor over bounded multi-hop route hydration work.
    pub(crate) multi_hop_route_cursor: usize,
    /// Cached multi-hop topology discovered from the loaded `pool_universe`.
    pub(crate) cached_multi_hop_routes: Option<Vec<arb_strategy::graph::MultiHopRoute>>,
    /// Keys that must never be evicted from the live WebSocket feed.
    pub(crate) protected_subscription_keys: HashSet<Pubkey>,
    /// Last hydration cycle that used each temporary account subscription.
    pub(crate) subscription_last_used_cycle: HashMap<Pubkey, u64>,
    /// Monotonic cycle counter used by subscription leases.
    pub(crate) multi_hop_cycle_count: u64,
    pub(crate) ws_pool_key_set: HashSet<Pubkey>,
    pub(crate) ws_reserve_key_set: HashSet<Pubkey>,
    pub(crate) ws_tick_stats: WsTickRoleCounters,
    pub(crate) tracked_keys: Vec<Pubkey>,
    pub(crate) tracked_key_set: HashSet<Pubkey>,
    /// Shared read-only view of subscribed accounts so `Engine::bundle_keys`
    /// can safely re-stamp unchanged live keys via `AccountStore::bundle_live`.
    pub(crate) confirmed_live_keys: Arc<std::sync::RwLock<HashSet<Pubkey>>>,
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
    pub(crate) v1_priority_estimator: Option<Arc<arb_executor::v1_priority::V1PriorityEstimator>>,
    pub(crate) landing_poll_interval_ms: u64,
    pub(crate) max_landing_polls_per_tick: usize,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) pending: Vec<PendingSubmission>,
    pub(crate) submission_journal: Arc<Mutex<SubmissionJournal>>,
    pub(crate) realized_pnl_ledger: RealizedPnlLedger,
    pub(crate) risk_ledger: Arc<RiskLedger>,
    pub(crate) wallet: Pubkey,
    /// Wallet ATA inventory (startup fetch + cycle/pending refreshes).
    /// Rent state only; never consulted for route profitability.
    pub(crate) ata_inventory: Arc<crate::ata_inventory::AtaInventoryManager>,
    pub(crate) jito_bundle_enabled: bool,
    pub(crate) jito_block_engine_url: String,
    pub(crate) jito_tip_accounts: Vec<String>,
    pub(crate) jito_tip_allowlist: HashSet<String>,
    pub(crate) telegram: std::sync::Mutex<crate::telegram::TelegramReporter>,
    pub(crate) live_prices: std::sync::Mutex<Vec<crate::telegram_format::LiveLoopPrice>>,
    pub(crate) last_live_prices_slot: Option<u64>,
    pub(crate) jito_tip_refresh_secs: u64,
    pub(crate) last_jito_tip_refresh: Instant,
    pub(crate) last_pending_poll_ms: u64,
    pub(crate) cycles_since_reconcile: u64,
    pub(crate) audit: Arc<crate::audit::AuditLogger>,
    pub(crate) pool_bundle_cache: PoolBundleCache,
    pub(crate) eval_parallelism: usize,
    pub(crate) pending_exposures: HashMap<String, (Pubkey, Pubkey, u64)>,
    pub(crate) consecutive_reconcile_divergences: u32,
    pub(crate) started_at: Instant,
    pub(crate) app_mode: String,
    pub(crate) cluster: String,
    pub(crate) live_submit_enabled: bool,
    pub(crate) pool_dex_map: HashMap<Pubkey, String>,
    /// `None` max means unbounded live submits, the historical default.
    pub(crate) live_submit_budget: crate::live_submit::LiveSubmitBudget,
    /// Wall-clock search limit. Does not cut short a submit already awaiting confirmation.
    pub(crate) max_runtime: Option<Duration>,
    /// Process start used by the search-window cap.
    pub(crate) search_started_at: Instant,
    /// When the live-submit budget first became exhausted. Starts the confirmation wait.
    pub(crate) budget_exhausted_at: Option<Instant>,
    pub(crate) max_slot_skew: u64,
    pub(crate) slot_skew_recovery_enabled: bool,
    pub(crate) slot_skew_micro_batch_max: usize,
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

    /// Returns `true` if `key` is currently in the tracked WebSocket set.
    #[inline]
    pub(crate) fn is_tracked_key(&self, key: &Pubkey) -> bool {
        self.tracked_key_set.contains(key)
    }

    /// Start a new live-observation epoch. `confirmed_live_keys` must
    /// contain only keys with an *actual applied payload* in the current
    /// epoch (see `record_ws_account_update`); subscription ACKs alone
    /// are not observations. Previously this seeded the set from the
    /// whole tracked/subscription set, so `bundle_live` restamped
    /// HTTP/subscription-only snapshots to clock slot with fake 0-skew
    /// coherence (RUN14 snapshot incoherence root cause). Epoch reset is
    /// therefore a clear, and keys enter only via applied notifications.
    pub(crate) fn sync_confirmed_live_keys(&self) {
        if let Ok(mut guard) = self.confirmed_live_keys.write() {
            guard.clear();
        }
    }

    /// Appends newly tracked keys to the ordered `tracked_keys` list and `tracked_key_set`.
    pub(crate) fn track_keys(&mut self, keys: &[Pubkey]) {
        let mut added = false;
        for &key in keys {
            if self.tracked_key_set.insert(key) {
                self.tracked_keys.push(key);
                added = true;
            }
        }
        if added {
            // NOTE: tracked != observed. Do not add to
            // `confirmed_live_keys` here (subscription or HTTP hydration
            // is not a live notification); applied WS payloads enter via
            // `record_ws_account_update`.
        }
    }

    /// Classifies and increments live WebSocket account update counters by role
    /// so logs directly verify incoming Clock, Pool, TickArray, BinArray, and
    /// Vault updates on every tick.
    pub(crate) fn record_ws_account_update(&mut self, pubkey: Pubkey, owner: Pubkey, data: &[u8]) {
        // This is called only after a WS payload was successfully applied
        // to the store, so the key is genuinely observed in this epoch
        // and becomes eligible for `bundle_live` restamping.
        if let Ok(mut guard) = self.confirmed_live_keys.write() {
            guard.insert(pubkey);
        }
        const METEORA_BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
        self.ws_tick_stats.total = self.ws_tick_stats.total.saturating_add(1);
        if pubkey == solana_sdk::sysvar::clock::ID {
            self.ws_tick_stats.clock = self.ws_tick_stats.clock.saturating_add(1);
            return;
        }
        if self.ws_pool_key_set.contains(&pubkey) {
            self.ws_tick_stats.pool = self.ws_tick_stats.pool.saturating_add(1);
            return;
        }
        if self.ws_reserve_key_set.contains(&pubkey) || owner == klend_interface::KLEND_PROGRAM_ID {
            self.ws_tick_stats.reserve = self.ws_tick_stats.reserve.saturating_add(1);
            return;
        }
        if owner == arb_config::pins::raydium_clmm_program_id()
            && data.starts_with(&arb_raydium::CLMM_TICK_ARRAY_DISC)
        {
            self.ws_tick_stats.tick_array = self.ws_tick_stats.tick_array.saturating_add(1);
            return;
        }
        if owner == arb_config::pins::dlmm_program_id() && data.starts_with(&METEORA_BIN_ARRAY_DISC)
        {
            self.ws_tick_stats.bin_array = self.ws_tick_stats.bin_array.saturating_add(1);
            return;
        }
        if (owner == arb_config::pins::token_program_id()
            || owner == arb_config::pins::token_2022_program_id())
            && data.len() >= 165
            && matches!(data.get(108), Some(1 | 2))
        {
            self.ws_tick_stats.vault = self.ws_tick_stats.vault.saturating_add(1);
            return;
        }
        self.ws_tick_stats.other = self.ws_tick_stats.other.saturating_add(1);
    }

    pub(crate) fn log_ws_tick_summary(&self) {
        let lifecycle = self.feed.subscription_lifecycle_snapshot();
        tracing::info!(
            subscribed_accounts = self.feed.account_subscription_count(),
            ws_confirmed_gauge = self.feed.confirmed_subscription_count(),
            ws_subscriptions_pending = lifecycle.pending,
            ws_subscriptions_confirmed = lifecycle.confirmed,
            ws_subscriptions_healthy = lifecycle.healthy_first_notification,
            ws_subscriptions_failed_cumulative = lifecycle.failed_cumulative,
            ws_subscriptions_timed_out_cumulative = lifecycle.timed_out_cumulative,
            ws_clock_shard_live = self.feed.clock_shard_live(),
            total = self.ws_tick_stats.total,
            clock = self.ws_tick_stats.clock,
            pool = self.ws_tick_stats.pool,
            tick_array = self.ws_tick_stats.tick_array,
            bin_array = self.ws_tick_stats.bin_array,
            vault = self.ws_tick_stats.vault,
            reserve = self.ws_tick_stats.reserve,
            other = self.ws_tick_stats.other,
            "websocket tick update summary"
        );
    }

    /// Removes evicted keys from `tracked_keys`, `tracked_key_set`, and live-observation state.
    pub(crate) fn untrack_keys(&mut self, evicted: &HashSet<Pubkey>) {
        if evicted.is_empty() {
            return;
        }
        self.tracked_keys.retain(|key| !evicted.contains(key));
        for key in evicted {
            self.tracked_key_set.remove(key);
        }
        if let Ok(mut guard) = self.confirmed_live_keys.write() {
            for key in evicted {
                guard.remove(key);
            }
        }
    }

    /// Marks every configured loop dirty so the next cycle evaluates the full set.
    pub(crate) fn mark_all_loops_dirty(&mut self) {
        self.all_loops_dirty = true;
        self.dirty_keys.clear();
    }

    /// Resolves the human-readable DEX venue name for a pool from the loaded
    /// inventory map or the live account owner program ID.
    pub(crate) fn pool_dex_name(&self, pool: &Pubkey) -> String {
        if let Some(dex) = self.pool_dex_map.get(pool) {
            return dex.clone();
        }
        if let Some(snap) = self.store.get(pool) {
            let owner_bytes = snap.owner.to_bytes();
            if owner_bytes == arb_config::pins::DLMM_PROGRAM_ID_BYTES {
                return "Meteora DLMM".to_string();
            }
            if owner_bytes == arb_config::pins::DAMM_PROGRAM_ID_BYTES {
                return "Meteora DAMM v2".to_string();
            }
            if owner_bytes == arb_config::pins::RAYDIUM_CPMM_PROGRAM_ID_BYTES {
                return "Raydium CPMM".to_string();
            }
            if owner_bytes == arb_config::pins::RAYDIUM_CLMM_PROGRAM_ID_BYTES {
                return "Raydium CLMM".to_string();
            }
        }
        "DEX".to_string()
    }

    /// Captures a lock-free snapshot of live bot metrics, funnel, and risk caps
    /// for the interactive Telegram dashboard.
    pub(crate) fn dashboard_snapshot(&self, cycles: u64) -> crate::telegram::DashboardSnapshot {
        use std::sync::atomic::Ordering;
        let realized = self.realized_pnl_ledger.records();
        let realized_pnl_lamports_total: i128 = realized
            .iter()
            .map(|r| i128::from(r.realized_pnl_lamports))
            .sum();
        let live_prices = self
            .live_prices
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        crate::telegram::DashboardSnapshot {
            app_mode: self.app_mode.clone(),
            cluster: self.cluster.clone(),
            live_submit_enabled: self.live_submit_enabled,
            wallet: self.wallet.to_string(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            cycles,
            feed_healthy: self.feed.is_healthy(),
            ws_description: self.feed.describe(),
            tracked_accounts: self.tracked_keys.len(),
            loops_count: self.loops.len(),
            pools_universe_count: self.pool_universe.len(),
            pending_count: self.pending.len(),
            jito_enabled: self.jito_bundle_enabled,
            kill_switch_engaged: self.kill_switch.is_engaged(),
            kill_switch_reason: self.kill_switch.reason(),
            funnel: self.engine.funnel_snapshot(),
            total_opportunities: self.metrics.opportunities.load(Ordering::Relaxed),
            total_simulations_ok: self.metrics.simulations_ok.load(Ordering::Relaxed),
            total_simulations_failed: self.metrics.simulations_failed.load(Ordering::Relaxed),
            total_risk_rejections: self.metrics.risk_rejections.load(Ordering::Relaxed),
            total_plans_rejected: self.metrics.plans_rejected.load(Ordering::Relaxed),
            total_submissions: self.metrics.submissions.load(Ordering::Relaxed),
            total_bundles: self.metrics.bundles.load(Ordering::Relaxed),
            total_landed: self.metrics.landed.load(Ordering::Relaxed),
            total_failed: self.metrics.failed.load(Ordering::Relaxed),
            last_priority_fee_lamports: self.metrics.priority_fee_lamports.load(Ordering::Relaxed),
            last_net_profit_raw: self.metrics.net_profit_raw.load(Ordering::Relaxed),
            realized_trades_count: realized.len(),
            realized_pnl_lamports_total,
            min_net_profit_raw: self.risk.min_net_profit_raw,
            max_notional_lamports: self.risk.max_notional_lamports,
            max_daily_loss_lamports: self.risk.max_daily_loss_lamports,
            max_hourly_loss_lamports: self.risk.max_hourly_loss_lamports,
            max_trades_per_minute: self.risk.max_trades_per_minute,
            max_priority_fee_lamports: self.risk.max_priority_fee_lamports,
            max_tip_lamports: self.risk.max_tip_lamports,
            live_prices,
        }
    }
}
