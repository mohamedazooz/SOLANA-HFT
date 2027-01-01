//! Solana JSON-RPC WebSocket account feed.
//!
//! One PubSubClient multiplexes accountSubscribe and slotSubscribe requests.
//! The worker owns its Tokio runtime; callers use a synchronous bounded API.
//! A stream disconnect invalidates local state. The feed reconnects to the
//! next configured endpoint and restores all subscriptions, but consumers
//! must rebuild their account snapshot after every Connected event.

use crate::AccountUpdate;
use arb_errors::{ArbError, ArbResult, ProviderError};
use arb_provider::capabilities::{capabilities_for_url, QuotaValue};
use arb_provider::quota::{backoff_delay, QuotaPolicy, TokenBucket};
use arb_types::ProviderId;
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use futures_util::StreamExt;
use solana_account_decoder_client_types::UiAccount;
use solana_client::{
    nonblocking::pubsub_client::PubsubClient,
    rpc_config::{RpcAccountInfoConfig, RpcTransactionLogsConfig, RpcTransactionLogsFilter},
};
use solana_sdk::{commitment_config::CommitmentConfig, pubkey::Pubkey};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

const DEFAULT_ACCOUNT_SUBSCRIBE_CONCURRENCY: usize = 4;
const MAX_ACCOUNT_SUBSCRIBE_CONCURRENCY: usize = 32;
const DEFAULT_WS_ACK_DEADLINE_MS: u64 = 15_000;
const MIN_WS_ACK_DEADLINE_MS: u64 = 2_000;
const MAX_WS_ACK_DEADLINE_MS: u64 = 30_000;
const DEFAULT_WS_RETRY_BUDGET: u32 = 5;

fn configured_account_subscribe_concurrency(configured: Option<&str>) -> usize {
    configured
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_ACCOUNT_SUBSCRIBE_CONCURRENCY)
        .clamp(1, MAX_ACCOUNT_SUBSCRIBE_CONCURRENCY)
}

fn configured_account_subscribe_pacing_ms(configured: Option<&str>) -> u64 {
    configured
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(25)
        .min(5_000)
}

static WS_SUBSCRIBE_CONCURRENCY: OnceLock<usize> = OnceLock::new();
static WS_SUBSCRIBE_PACING_MS: OnceLock<u64> = OnceLock::new();

fn account_subscribe_concurrency() -> usize {
    *WS_SUBSCRIBE_CONCURRENCY.get_or_init(|| {
        configured_account_subscribe_concurrency(
            std::env::var("WS_SUBSCRIBE_CONCURRENCY").ok().as_deref(),
        )
    })
}

fn account_subscribe_pacing_ms() -> u64 {
    *WS_SUBSCRIBE_PACING_MS.get_or_init(|| {
        configured_account_subscribe_pacing_ms(
            std::env::var("WS_SUBSCRIBE_PACING_MS").ok().as_deref(),
        )
    })
}

fn configured_ws_ack_deadline(configured: Option<&str>) -> Duration {
    let ms = configured
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_WS_ACK_DEADLINE_MS)
        .clamp(MIN_WS_ACK_DEADLINE_MS, MAX_WS_ACK_DEADLINE_MS);
    Duration::from_millis(ms)
}

fn ws_ack_deadline() -> Duration {
    configured_ws_ack_deadline(std::env::var("WS_ACK_DEADLINE_MS").ok().as_deref())
}

/// Caller-side wait budget for one `Subscribe` command covering `n_keys`.
///
/// The worker fans out in batches of `concurrency`, sleeping `pacing_ms`
/// between batches, and every subscribe attempt draws from the endpoint's
/// token bucket (`bucket_rps` sustained). A 1,000-key shard against an
/// 8 rps bucket therefore needs ≥125 s of bucket time alone — far beyond
/// the old fixed 30 s caller wait, which timed out deterministically and
/// (in the scanner) caused the feed to be dropped permanently. The budget
/// is `bucket_time + pacing_time + one full per-batch ACK deadline + 5 s`
/// slack, clamped to [30 s, 900 s] so small batches keep prior behavior.
pub(crate) fn scaled_subscribe_ack_timeout_ms(
    n_keys: usize,
    concurrency: usize,
    pacing_ms: u64,
    ack_deadline_ms: u64,
    bucket_rps: u64,
) -> u64 {
    const MIN_TIMEOUT_MS: u64 = 30_000;
    const MAX_TIMEOUT_MS: u64 = 900_000;
    let n = u64::try_from(n_keys).unwrap_or(u64::MAX);
    let concurrency = u64::try_from(concurrency.max(1)).unwrap_or(1);
    let batches = n.div_ceil(concurrency).max(1);
    let bucket_ms = n.saturating_mul(1_000).div_ceil(bucket_rps.max(1));
    let pacing_total_ms = batches.saturating_mul(pacing_ms);
    let total_ms = bucket_ms
        .saturating_add(pacing_total_ms)
        .saturating_add(ack_deadline_ms)
        .saturating_add(5_000);
    total_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

/// Caller-side wait budget for a batch subscribe on this provider, scaled
/// to the fresh key count (see [`scaled_subscribe_ack_timeout_ms`]).
impl SolanaWebSocketProvider {
    fn subscribe_call_timeout(&self, n_keys: usize) -> Duration {
        let endpoint = self
            .active_endpoint
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        let rps = ws_provider_subscribe_rps(&endpoint);
        Duration::from_millis(scaled_subscribe_ack_timeout_ms(
            n_keys,
            account_subscribe_concurrency(),
            account_subscribe_pacing_ms(),
            ws_ack_deadline().as_millis().min(u128::from(u64::MAX)) as u64,
            rps,
        ))
    }
}

fn ws_monotonic_ms(origin: std::time::Instant) -> u64 {
    origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn ws_provider_subscribe_rps(endpoint: &str) -> u64 {
    match capabilities_for_url(endpoint) {
        Some(caps) => match caps.limits.requests_per_sec {
            QuotaValue::Known(rps) => QuotaPolicy::documented(rps)
                .effective_requests_per_sec()
                .clamp(1, 16),
            _ => QuotaPolicy::unknown().effective_requests_per_sec().max(2),
        },
        None => QuotaPolicy::unknown().effective_requests_per_sec().max(2),
    }
}

/// Runtime WebSocket telemetry counters exposed by [`SolanaWebSocketProvider`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WsFeedMetrics {
    /// Account/slot notifications dropped because the consumer queue was full.
    pub dropped_notifications: u64,
    /// Queue backpressure events triggered by consumer saturation.
    pub backpressure_events: u64,
    /// `accountSubscribe` requests that exceeded the ACK deadline.
    pub ack_timeouts: u64,
    /// Total session reconnect attempts after the initial connection.
    pub reconnects: u64,
    /// Successful server `accountSubscribe` acknowledgements.
    pub subscription_acks: u64,
    /// Failed `accountSubscribe` attempts (timeout or RPC error).
    pub subscription_failures: u64,
}

#[derive(Default)]
struct WsMetricsCounters {
    dropped_notifications: AtomicU64,
    backpressure_events: AtomicU64,
    ack_timeouts: AtomicU64,
    reconnects: AtomicU64,
    subscription_acks: AtomicU64,
    subscription_failures: AtomicU64,
}

impl WsMetricsCounters {
    fn snapshot(&self) -> WsFeedMetrics {
        WsFeedMetrics {
            dropped_notifications: self.dropped_notifications.load(Ordering::Acquire),
            backpressure_events: self.backpressure_events.load(Ordering::Acquire),
            ack_timeouts: self.ack_timeouts.load(Ordering::Acquire),
            reconnects: self.reconnects.load(Ordering::Acquire),
            subscription_acks: self.subscription_acks.load(Ordering::Acquire),
            subscription_failures: self.subscription_failures.load(Ordering::Acquire),
        }
    }
}

/// Full live feed health state for a subscribed account.
/// Distinguishes server acknowledgement (`Confirmed`) from verified live
/// delivery (`Healthy`), unchanged static accounts on an active slot stream,
/// stalled connections (`Stalled`), reconnect cycles (`Reconnecting`), and
/// hard subscription failures (`Failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccountFeedState {
    /// Request transmitted; awaiting server acknowledgement.
    Pending,
    /// Server acknowledged the subscription; no notification received yet
    /// (may be a healthy static account if slot heartbeat is alive).
    Confirmed,
    /// Acknowledged and delivering real account notifications.
    Healthy,
    /// Last notification exceeded the freshness threshold while feed was active.
    Stale,
    /// Neither account notifications nor slot heartbeats arrived within the stall deadline.
    Stalled,
    /// Session teardown/reconnect in progress; subscriptions awaiting re-ACK.
    Reconnecting,
    /// Subscribe attempt failed or timed out.
    Failed,
}

impl AccountFeedState {
    /// Stable lowercase label used in telemetry and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Healthy => "healthy",
            Self::Stale => "stale",
            Self::Stalled => "stalled",
            Self::Reconnecting => "reconnecting",
            Self::Failed => "failed",
        }
    }
}

/// Per-account subscription registry record.
///
/// NOTE: `solana_client::nonblocking::pubsub_client::PubsubClient` does not
/// expose the raw JSON-RPC wire subscription integer; `wire_subscription_id`
/// stays `None` honestly instead of inventing a fake wire ID, while
/// `session_binding_id` records the unique local binding assigned when the
/// ACK arrived in `session_epoch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionRegistryEntry {
    /// Subscribed account pubkey.
    pub pubkey: Pubkey,
    /// Raw JSON-RPC wire subscription id when exposed by the transport (`None` if hidden by SDK).
    pub wire_subscription_id: Option<u64>,
    /// Local monotonic binding identifier assigned on ACK within this provider instance.
    pub session_binding_id: Option<u64>,
    /// Session epoch in which this binding was established.
    pub session_epoch: u64,
    /// Current derived [`AccountFeedState`].
    pub feed_state: AccountFeedState,
    /// Most recent slot observed via account notification.
    pub last_observed_slot: Option<u64>,
    /// Total notifications received in the current session.
    pub notification_count: u64,
}

/// Per-account `accountSubscribe` lifecycle state. The four stages are
/// deliberately distinct: a request can be transmitted (Pending), explicitly
/// acknowledged by the server (Confirmed), failed (Failed/TimedOut), and
/// only proven healthy once its first notification arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionState {
    /// Request transmitted (or retained intent awaiting (re)transmission);
    /// no server acknowledgement observed for the current session.
    Pending,
    /// Server acknowledgement received for the current session.
    Confirmed,
    /// Subscribe attempt failed for a non-timeout reason.
    Failed,
    /// Subscribe attempt exceeded the acknowledgement deadline.
    TimedOut,
}

/// Point-in-time subscription lifecycle counts. `pending`/`confirmed`/
/// `healthy_first_notification` are instantaneous gauges for the current
/// session; `failed_cumulative`/`timed_out_cumulative` never decrease, so a
/// gauge sampled at zero during a reconnect remains diagnosable afterwards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubscriptionLifecycleSnapshot {
    /// Transmitted (or retained) subscriptions with no acknowledgement yet
    /// on the current session.
    pub pending: usize,
    /// Server-acknowledged subscriptions that have not notified yet.
    pub confirmed: usize,
    /// Acknowledged subscriptions whose first notification has arrived.
    pub healthy_first_notification: usize,
    /// Cumulative non-timeout subscribe failures (all sessions).
    pub failed_cumulative: u64,
    /// Cumulative ACK-deadline timeouts (all sessions).
    pub timed_out_cumulative: u64,
    /// Subscribe requests suppressed as duplicates (already Pending or
    /// Confirmed for the session).
    pub duplicate_requests_suppressed: u64,
    /// Age of the most recent account notification, when one has arrived.
    pub last_notification_age_ms: Option<u64>,
    /// Age of the most recent slot heartbeat, when one has arrived.
    pub last_slot_heartbeat_age_ms: Option<u64>,
    /// Current session epoch (increments on every reconnect/reset).
    pub session_epoch: u64,
    /// True when the feed is currently in a reconnect/reset cycle.
    pub reconnecting: bool,
    /// Count of subscriptions currently classified as `Stalled`.
    pub stalled: usize,
    /// Count of subscriptions currently classified as `Failed` (including timed out).
    pub failed_current: usize,
}

#[derive(Default)]
struct SubscriptionLifecycleInner {
    states: HashMap<Pubkey, (SubscriptionState, std::time::Instant)>,
    notified: HashSet<Pubkey>,
    binding_ids: HashMap<Pubkey, u64>,
    last_slots: HashMap<Pubkey, u64>,
    notification_counts: HashMap<Pubkey, u64>,
    next_binding_id: u64,
    session_epoch: u64,
    reconnecting: bool,
    last_slot_heartbeat_at: Option<std::time::Instant>,
    failed_cumulative: u64,
    timed_out_cumulative: u64,
    duplicates_suppressed: u64,
    first_pending_at: Option<std::time::Instant>,
    last_notification_at: Option<std::time::Instant>,
}

type SharedSubscriptionLifecycle = Arc<Mutex<SubscriptionLifecycleInner>>;

fn lifecycle_lock(
    lifecycle: &SharedSubscriptionLifecycle,
) -> std::sync::MutexGuard<'_, SubscriptionLifecycleInner> {
    lifecycle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SubscriptionLifecycleInner {
    /// Record a transmitted subscribe request. Returns false (and counts a
    /// suppressed duplicate) when the key is already Pending or Confirmed
    /// for this session.
    fn record_pending(&mut self, key: Pubkey, now: std::time::Instant) -> bool {
        if self.first_pending_at.is_none() {
            self.first_pending_at = Some(now);
        }
        match self.states.get(&key) {
            Some((SubscriptionState::Pending, _)) | Some((SubscriptionState::Confirmed, _)) => {
                self.duplicates_suppressed = self.duplicates_suppressed.saturating_add(1);
                false
            }
            _ => {
                self.states.insert(key, (SubscriptionState::Pending, now));
                true
            }
        }
    }

    fn record_confirmed(&mut self, key: Pubkey, now: std::time::Instant) {
        self.reconnecting = false;
        self.next_binding_id = self.next_binding_id.saturating_add(1);
        self.binding_ids.insert(key, self.next_binding_id);
        self.states.insert(key, (SubscriptionState::Confirmed, now));
    }

    fn record_failure(&mut self, key: Pubkey, timed_out: bool, now: std::time::Instant) {
        let state = if timed_out {
            self.timed_out_cumulative = self.timed_out_cumulative.saturating_add(1);
            SubscriptionState::TimedOut
        } else {
            self.failed_cumulative = self.failed_cumulative.saturating_add(1);
            SubscriptionState::Failed
        };
        self.binding_ids.remove(&key);
        self.states.insert(key, (state, now));
    }

    fn note_notification(&mut self, key: Pubkey, now: std::time::Instant) {
        self.reconnecting = false;
        self.notified.insert(key);
        *self.notification_counts.entry(key).or_insert(0) += 1;
        self.last_notification_at = Some(now);
    }

    fn note_notification_with_slot(&mut self, key: Pubkey, slot: u64, now: std::time::Instant) {
        self.note_notification(key, now);
        self.last_slots
            .entry(key)
            .and_modify(|s| *s = (*s).max(slot))
            .or_insert(slot);
    }

    fn note_slot_heartbeat(&mut self, now: std::time::Instant) {
        self.reconnecting = false;
        self.last_slot_heartbeat_at = Some(now);
    }

    /// Session teardown: every retained key returns to Pending (it must be
    /// re-acknowledged on the next session) and notification health resets,
    /// while cumulative failure counters survive for diagnosis.
    fn reset_to_pending(&mut self, keys: impl Iterator<Item = Pubkey>, now: std::time::Instant) {
        self.session_epoch = self.session_epoch.saturating_add(1);
        self.reconnecting = true;
        self.notified.clear();
        self.binding_ids.clear();
        self.notification_counts.clear();
        self.last_slot_heartbeat_at = None;
        for key in keys {
            self.states.insert(key, (SubscriptionState::Pending, now));
        }
    }

    /// Derive the effective [`AccountFeedState`] for `key`.
    /// Static/unchanged accounts whose session has a live slot heartbeat stay
    /// `Confirmed` (or `Healthy` once notified), NOT `Stalled`.
    fn derive_feed_state(
        &self,
        key: &Pubkey,
        now: std::time::Instant,
        stall_after: Duration,
    ) -> AccountFeedState {
        let Some((state, since)) = self.states.get(key) else {
            return if self.reconnecting {
                AccountFeedState::Reconnecting
            } else {
                AccountFeedState::Pending
            };
        };
        let slot_alive = self
            .last_slot_heartbeat_at
            .is_some_and(|at| now.duration_since(at) <= stall_after);
        let notif_alive = self
            .last_notification_at
            .is_some_and(|at| now.duration_since(at) <= stall_after);
        let stream_alive = slot_alive || notif_alive;
        match state {
            SubscriptionState::Failed | SubscriptionState::TimedOut => AccountFeedState::Failed,
            SubscriptionState::Pending => {
                if self.reconnecting {
                    AccountFeedState::Reconnecting
                } else {
                    AccountFeedState::Pending
                }
            }
            SubscriptionState::Confirmed => {
                if self.reconnecting {
                    AccountFeedState::Reconnecting
                } else if !stream_alive && now.duration_since(*since) > stall_after {
                    AccountFeedState::Stalled
                } else if self.notified.contains(key) {
                    AccountFeedState::Healthy
                } else {
                    AccountFeedState::Confirmed
                }
            }
        }
    }

    fn registry_entries(
        &self,
        now: std::time::Instant,
        stall_after: Duration,
    ) -> Vec<SubscriptionRegistryEntry> {
        self.states
            .keys()
            .copied()
            .map(|pubkey| SubscriptionRegistryEntry {
                pubkey,
                wire_subscription_id: None,
                session_binding_id: self.binding_ids.get(&pubkey).copied(),
                session_epoch: self.session_epoch,
                feed_state: self.derive_feed_state(&pubkey, now, stall_after),
                last_observed_slot: self.last_slots.get(&pubkey).copied(),
                notification_count: self.notification_counts.get(&pubkey).copied().unwrap_or(0),
            })
            .collect()
    }

    /// Transition Pending entries older than `ttl` to TimedOut. Returns the
    /// number transitioned. Only ever moves Pending -> TimedOut, so a late
    /// worker-side outcome for the same key still wins afterwards.
    fn expire_pending(&mut self, now: std::time::Instant, ttl: Duration) -> usize {
        let mut expired = 0usize;
        for (state, since) in self.states.values_mut() {
            if *state == SubscriptionState::Pending && now.duration_since(*since) > ttl {
                *state = SubscriptionState::TimedOut;
                self.timed_out_cumulative = self.timed_out_cumulative.saturating_add(1);
                expired = expired.saturating_add(1);
            }
        }
        expired
    }

    fn snapshot(&self, now: std::time::Instant) -> SubscriptionLifecycleSnapshot {
        const DEFAULT_STALL_AFTER: Duration = Duration::from_secs(15);
        let mut pending = 0usize;
        let mut confirmed = 0usize;
        let mut healthy = 0usize;
        let mut stalled = 0usize;
        let mut failed_current = 0usize;
        for (key, (state, _)) in &self.states {
            match state {
                SubscriptionState::Pending => pending = pending.saturating_add(1),
                SubscriptionState::Confirmed => {
                    if self.derive_feed_state(key, now, DEFAULT_STALL_AFTER)
                        == AccountFeedState::Stalled
                    {
                        stalled = stalled.saturating_add(1);
                    } else if self.notified.contains(key) {
                        healthy = healthy.saturating_add(1);
                    } else {
                        confirmed = confirmed.saturating_add(1);
                    }
                }
                SubscriptionState::Failed | SubscriptionState::TimedOut => {
                    failed_current = failed_current.saturating_add(1);
                }
            }
        }
        SubscriptionLifecycleSnapshot {
            pending,
            confirmed,
            healthy_first_notification: healthy,
            failed_cumulative: self.failed_cumulative,
            timed_out_cumulative: self.timed_out_cumulative,
            duplicate_requests_suppressed: self.duplicates_suppressed,
            last_notification_age_ms: self
                .last_notification_at
                .map(|at| u64::try_from(now.duration_since(at).as_millis()).unwrap_or(u64::MAX)),
            last_slot_heartbeat_age_ms: self
                .last_slot_heartbeat_at
                .map(|at| u64::try_from(now.duration_since(at).as_millis()).unwrap_or(u64::MAX)),
            session_epoch: self.session_epoch,
            reconnecting: self.reconnecting,
            stalled,
            failed_current,
        }
    }

    fn is_stalled(&self, now: std::time::Instant, max_age: Duration) -> bool {
        match self.last_notification_at {
            Some(last) => now.duration_since(last) > max_age,
            None => self
                .first_pending_at
                .is_some_and(|first| now.duration_since(first) > max_age),
        }
    }
}

fn subscribe_failure_is_timeout(reason: &str) -> bool {
    reason.contains("acknowledgement timed out")
}

#[derive(Debug, Clone)]
struct WsEndpointHealth {
    consecutive_failures: u32,
    retry_budget_remaining: u32,
    cooldown_until: Option<std::time::Instant>,
}

impl Default for WsEndpointHealth {
    fn default() -> Self {
        Self {
            consecutive_failures: 0,
            retry_budget_remaining: DEFAULT_WS_RETRY_BUDGET,
            cooldown_until: None,
        }
    }
}

impl WsEndpointHealth {
    fn is_cooling_down(&self, now: std::time::Instant) -> bool {
        self.cooldown_until.is_some_and(|until| until > now)
    }

    fn remaining_cooldown(&self, now: std::time::Instant) -> Duration {
        self.cooldown_until
            .map(|until| until.saturating_duration_since(now))
            .unwrap_or(Duration::ZERO)
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.retry_budget_remaining = DEFAULT_WS_RETRY_BUDGET;
        self.cooldown_until = None;
    }

    fn record_failure(&mut self, now: std::time::Instant, salt: u64) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let delay = if self.retry_budget_remaining > 0 {
            self.retry_budget_remaining -= 1;
            backoff_delay(
                self.consecutive_failures.saturating_sub(1),
                Duration::from_millis(500),
                Duration::from_secs(15),
                salt,
            )
        } else {
            // Retry budget exhausted: hold endpoint in an extended 30s
            // cooldown with jitter so healthy backups handle traffic cleanly.
            backoff_delay(
                self.consecutive_failures,
                Duration::from_secs(15),
                Duration::from_secs(30),
                salt,
            )
        };
        self.cooldown_until = Some(now + delay);
        delay
    }
}

fn endpoint_salt(endpoint: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in endpoint.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
// The caller-side subscribe wait is scaled per batch by
// `scaled_subscribe_ack_timeout_ms` (bucket-bound); there is no fixed
// synchronous bound anymore. On timeout the worker retains subscription
// intent internally and keeps fanning out in the background.
const ACCOUNT_UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
// A timed-out accountSubscribe future must not be retried on the same
// PubSubClient session: Solana's multiplexer retains the request ID, and
// cancelling its response receiver can make a late ACK terminate the socket.
// Treat the timeout as a session-level failure and reconnect/resubscribe all
// retained keys on a fresh client instead.

/// Normalized events from the live feed.
#[derive(Debug, Clone)]
pub enum FeedEvent {
    /// An account changed at the supplied bank slot.
    Account(AccountUpdate),
    /// A bounded, ordered batch of account notifications drained together.
    /// No account updates are dropped or reordered when forming this batch.
    AccountBatch(Vec<AccountUpdate>),
    /// The WebSocket is connected and all retained subscriptions are restored.
    Connected {
        /// Provider identity of the WebSocket connection that was established.
        provider: String,
    },
    /// The previous WebSocket session ended; account state must be rebuilt.
    Disconnected {
        /// Provider identity of the session that ended.
        provider: String,
        /// Why the session ended (transport failure or a reconnect that
        /// replaced the session, after which subscriptions were restored).
        reason: String,
    },
    /// Slot heartbeat. It is not an account update and must not change account state.
    Slot {
        /// Slot reported by the heartbeat. Not account state.
        slot: u64,
    },
    /// DEX program log notification. Telemetry only: it must never change
    /// account state or invalidate a snapshot.
    ProgramLogs {
        /// Program whose logs were emitted.
        program: Pubkey,
        /// Bank slot at which the logged instruction executed.
        slot: u64,
        /// Signature of the transaction that emitted the logs.
        signature: String,
        /// True when the logged transaction failed on-chain.
        failed: bool,
    },
}

/// Push-capable account feed. Subscription intent is retained across reconnects.
pub trait DataFeedProvider: Send {
    /// Add account subscriptions for `keys`. Subscription intent is retained
    /// across reconnects where the implementation supports them.
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()>;
    /// Drop account subscriptions for `keys`.
    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()>;
    /// Wait up to `timeout` for the next feed event; returns `None` when the
    /// timeout elapses with no event.
    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>>;
    /// Short human-readable identity of this feed, for logs and diagnostics.
    fn describe(&self) -> String;
}

enum FeedCommand {
    Subscribe(Vec<Pubkey>, SyncSender<Result<(), String>>),
    Unsubscribe(Vec<Pubkey>, SyncSender<Result<(), String>>),
    SubscribeLogs(Vec<Pubkey>, SyncSender<Result<(), String>>),
    Shutdown,
}

/// A single WebSocket PubSub connection with ordered endpoint failover.
pub struct SolanaWebSocketProvider {
    command_tx: tokio_mpsc::Sender<FeedCommand>,
    events: Receiver<ArbResult<FeedEvent>>,
    subscribed: BTreeSet<Pubkey>,
    log_programs: BTreeSet<Pubkey>,
    active_endpoint: Arc<Mutex<String>>,
    healthy: Arc<std::sync::atomic::AtomicBool>,
    confirmed_subscriptions: Arc<AtomicUsize>,
    confirmed_keys: Arc<Mutex<BTreeSet<Pubkey>>>,
    metrics: Arc<WsMetricsCounters>,
    subscription_lifecycle: SharedSubscriptionLifecycle,
}

impl SolanaWebSocketProvider {
    /// Connects to the first healthy endpoint. Later disconnects rotate through
    /// the remaining endpoints and re-subscribe the retained account set.
    pub fn connect(endpoints: Vec<String>) -> ArbResult<Self> {
        Self::connect_with_capacity(endpoints, 16_384)
    }

    /// Connect like `connect`, but size the internal event channel to
    /// `capacity` buffered events instead of the default.
    pub fn connect_with_capacity(endpoints: Vec<String>, capacity: usize) -> ArbResult<Self> {
        Self::connect_with_capacity_and_commitment(
            endpoints,
            capacity,
            CommitmentConfig::confirmed(),
        )
    }

    /// Connect with an explicit internal channel `capacity` and WebSocket
    /// subscription `commitment` (`confirmed` or `processed`).
    ///
    /// Policy boundary: this transport crate is mode-agnostic, so the
    /// commitment must come from the caller's validated configuration.
    /// `arb_config::validate` rejects `processed` for production/canary
    /// (live) modes; `processed` here is reserved for shadow/read-only
    /// ingestion whose quotes are still gated by same-slot coherence and
    /// strict slot-coverage checks. Never pass `processed` from raw env.
    pub fn connect_with_capacity_and_commitment(
        endpoints: Vec<String>,
        capacity: usize,
        commitment: CommitmentConfig,
    ) -> ArbResult<Self> {
        let endpoints: Vec<String> = endpoints
            .into_iter()
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())
            .collect();
        if endpoints.is_empty() {
            return Err(transport_error("no WebSocket endpoints configured"));
        }

        for endpoint in &endpoints {
            if !(endpoint.starts_with("wss://") || endpoint.starts_with("ws://")) {
                return Err(transport_error(format!(
                    "invalid WebSocket endpoint scheme: {}",
                    redact_url(endpoint)
                )));
            }
        }

        let (command_tx, command_rx) = tokio_mpsc::channel(1_024);
        let (event_tx, event_rx) = bounded(capacity.max(64));
        let (first_ready_tx, first_ready_rx) = mpsc::sync_channel(1);
        let active_endpoint = Arc::new(Mutex::new(String::new()));
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirmed_subscriptions = Arc::new(AtomicUsize::new(0));
        let confirmed_keys = Arc::new(Mutex::new(BTreeSet::new()));
        let metrics = Arc::new(WsMetricsCounters::default());
        let write_version = Arc::new(AtomicU64::new(1));
        let worker_endpoint = Arc::clone(&active_endpoint);
        let worker_version = Arc::clone(&write_version);
        let worker_health = Arc::clone(&healthy);
        let worker_confirmed_subscriptions = Arc::clone(&confirmed_subscriptions);
        let worker_confirmed_keys = Arc::clone(&confirmed_keys);
        let worker_metrics = Arc::clone(&metrics);
        let subscription_lifecycle: SharedSubscriptionLifecycle =
            Arc::new(Mutex::new(SubscriptionLifecycleInner::default()));
        let worker_subscription_lifecycle = Arc::clone(&subscription_lifecycle);

        std::thread::Builder::new()
            .name("solana-websocket-feed".to_string())
            .spawn(move || {
                run_worker(
                    endpoints,
                    command_rx,
                    event_tx,
                    first_ready_tx,
                    FeedWorkerState {
                        active_endpoint: worker_endpoint,
                        write_version: worker_version,
                        healthy: worker_health,
                        confirmed_subscriptions: worker_confirmed_subscriptions,
                        confirmed_keys: worker_confirmed_keys,
                        metrics: worker_metrics,
                        subscription_lifecycle: worker_subscription_lifecycle,
                    },
                    commitment,
                );
            })
            .map_err(|err| transport_error(format!("failed to spawn WebSocket worker: {err}")))?;

        match first_ready_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(())) => Ok(Self {
                command_tx,
                events: event_rx,
                subscribed: BTreeSet::new(),
                log_programs: BTreeSet::new(),
                active_endpoint,
                healthy,
                confirmed_subscriptions,
                confirmed_keys,
                metrics,
                subscription_lifecycle,
            }),
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = command_tx.try_send(FeedCommand::Shutdown);
                Err(transport_error(
                    "timed out waiting for an initial Solana WebSocket connection",
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket worker exited before connecting"))
            }
        }
    }

    /// Returns false as soon as the worker detects a socket or subscription gap.
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    /// Number of account subscriptions whose server ACK tasks are currently
    /// active on this WebSocket session. Retained intent while disconnected
    /// is deliberately excluded.
    pub fn confirmed_subscription_count(&self) -> usize {
        self.confirmed_subscriptions.load(Ordering::Acquire)
    }

    /// Exact set of account pubkeys whose server `accountSubscribe` ACK is
    /// currently active on this WebSocket session.
    pub fn confirmed_subscription_keys(&self) -> BTreeSet<Pubkey> {
        self.confirmed_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Snapshot of WebSocket delivery, ACK timeout, reconnect, and drop counters.
    pub fn metrics_snapshot(&self) -> WsFeedMetrics {
        self.metrics.snapshot()
    }

    /// Per-account subscription lifecycle snapshot: Pending (transmitted,
    /// unacked), Confirmed (server-acked this session), healthy
    /// first-notification count, and cumulative Failed/TimedOut transitions.
    /// Unlike [`Self::confirmed_subscription_count`] (an instantaneous gauge
    /// zeroed on teardown), the cumulative fields survive reconnects so a
    /// zero gauge at sample time stays diagnosable.
    pub fn subscription_lifecycle_snapshot(&self) -> SubscriptionLifecycleSnapshot {
        lifecycle_lock(&self.subscription_lifecycle).snapshot(std::time::Instant::now())
    }

    /// Per-account subscription registry entries with derived [`AccountFeedState`]
    /// and local session binding IDs (`wire_subscription_id` is `None` when the
    /// underlying PubsubClient does not expose raw wire JSON-RPC ids).
    pub fn subscription_registry_entries(&self) -> Vec<SubscriptionRegistryEntry> {
        const DEFAULT_STALL_AFTER: Duration = Duration::from_secs(15);
        lifecycle_lock(&self.subscription_lifecycle)
            .registry_entries(std::time::Instant::now(), DEFAULT_STALL_AFTER)
    }

    /// Transition Pending subscriptions older than the configured ACK
    /// deadline to TimedOut. Returns how many transitioned. Safe to call
    /// periodically from the consumer loop; a late worker-side outcome for
    /// the same key still overwrites the state afterwards.
    pub fn expire_overdue_pending_subscriptions(&self) -> usize {
        lifecycle_lock(&self.subscription_lifecycle)
            .expire_pending(std::time::Instant::now(), ws_ack_deadline())
    }

    /// True when no account notification has arrived within `max_age`
    /// (or none ever arrived despite pending/confirmed intent older than
    /// `max_age`) — the socket may be open but silent.
    pub fn subscription_notifications_stalled(&self, max_age: Duration) -> bool {
        lifecycle_lock(&self.subscription_lifecycle).is_stalled(std::time::Instant::now(), max_age)
    }

    fn endpoint_label(&self) -> String {
        self.active_endpoint
            .lock()
            .map(|value| redact_url(&value))
            .unwrap_or_else(|_| "<endpoint unavailable>".to_string())
    }

    /// Wait for one feed event, then drain a bounded number of immediately
    /// available events. Consecutive account notifications are returned as
    /// one ordered batch so consumers can update state before one expensive
    /// evaluation cycle. Connection transitions remain hard batch barriers.
    pub fn next_events(
        &mut self,
        timeout: Duration,
        max_events: usize,
    ) -> ArbResult<Vec<FeedEvent>> {
        if max_events == 0 {
            return Err(transport_error(
                "feed batch limit must be greater than zero",
            ));
        }

        let Some(first) = self.next_event(timeout)? else {
            return Ok(Vec::new());
        };
        let mut drained = Vec::with_capacity(max_events.min(1024));
        drained.push(first);

        while drained.len() < max_events {
            match self.events.try_recv() {
                Ok(Ok(event)) => drained.push(event),
                Ok(Err(err)) => return Err(err),
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    return Err(transport_error("WebSocket event channel closed"));
                }
            }
        }

        if drained.len() == 1 && !matches!(drained[0], FeedEvent::Account(_)) {
            return Ok(drained);
        }

        Ok(coalesce_events(drained))
    }
}

impl SolanaWebSocketProvider {
    /// Client-side shutdown of THIS provider's own connection only
    /// (additive, Phase-3 fault injection): sends the same `Shutdown`
    /// command `Drop` uses, so the worker ends its session, marks itself
    /// unhealthy, and clears confirmed-key state. No reconnect is
    /// attempted for a shut-down provider instance; callers restore by
    /// constructing a fresh provider. Never affects other providers or
    /// any external infrastructure beyond this client's own socket.
    pub fn close(&self) {
        let _ = self.command_tx.try_send(FeedCommand::Shutdown);
    }
}

impl Drop for SolanaWebSocketProvider {
    fn drop(&mut self) {
        let _ = self.command_tx.try_send(FeedCommand::Shutdown);
    }
}

fn fresh_unique_subscription_keys(existing: &BTreeSet<Pubkey>, keys: &[Pubkey]) -> Vec<Pubkey> {
    let mut seen = BTreeSet::new();
    keys.iter()
        .copied()
        .filter(|key| !existing.contains(key) && seen.insert(*key))
        .collect()
}

impl DataFeedProvider for SolanaWebSocketProvider {
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        let fresh = fresh_unique_subscription_keys(&self.subscribed, keys);
        if fresh.is_empty() {
            return Ok(());
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.command_tx
            .try_send(FeedCommand::Subscribe(fresh.clone(), ack_tx))
            .map_err(|_| transport_error("WebSocket worker command channel closed"))?;

        let call_timeout = self.subscribe_call_timeout(fresh.len());
        match ack_rx.recv_timeout(call_timeout) {
            Ok(Ok(())) => {
                self.subscribed.extend(fresh);
                Ok(())
            }
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(transport_error(format!(
                "timed out waiting for accountSubscribe acknowledgements \
                 ({} keys, {} seconds budget)",
                fresh.len(),
                call_timeout.as_secs()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket subscription worker stopped"))
            }
        }
    }

    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        let removable: Vec<Pubkey> = keys
            .iter()
            .copied()
            .filter(|key| self.subscribed.contains(key))
            .collect();
        if removable.is_empty() {
            return Ok(());
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.command_tx
            .try_send(FeedCommand::Unsubscribe(removable.clone(), ack_tx))
            .map_err(|_| transport_error("WebSocket worker command channel closed"))?;
        match ack_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(())) => {
                for key in removable {
                    self.subscribed.remove(&key);
                }
                Ok(())
            }
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(transport_error(
                "timed out waiting for accountUnsubscribe acknowledgements",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket unsubscription worker stopped"))
            }
        }
    }

    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>> {
        match self.events.recv_timeout(timeout) {
            Ok(event) => event.map(Some),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket event channel closed"))
            }
        }
    }

    fn describe(&self) -> String {
        format!("solana-websocket({})", self.endpoint_label())
    }
}

impl SolanaWebSocketProvider {
    /// Subscribe to DEX program log notifications (telemetry only). The intent
    /// is retained across reconnects like account subscriptions.
    pub fn subscribe_logs(&mut self, programs: &[Pubkey]) -> ArbResult<()> {
        let fresh: Vec<Pubkey> = programs
            .iter()
            .filter(|key| !self.log_programs.contains(key))
            .copied()
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.command_tx
            .try_send(FeedCommand::SubscribeLogs(fresh.clone(), ack_tx))
            .map_err(|_| transport_error("WebSocket worker command channel closed"))?;

        let call_timeout = self.subscribe_call_timeout(fresh.len());
        match ack_rx.recv_timeout(call_timeout) {
            Ok(Ok(())) => {
                self.log_programs.extend(fresh);
                Ok(())
            }
            Ok(Err(reason)) => Err(transport_error(reason)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(transport_error(format!(
                "timed out waiting for logsSubscribe acknowledgements ({} seconds budget)",
                call_timeout.as_secs()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(transport_error("WebSocket subscription worker stopped"))
            }
        }
    }
}

struct FeedWorkerState {
    active_endpoint: Arc<Mutex<String>>,
    write_version: Arc<AtomicU64>,
    healthy: Arc<std::sync::atomic::AtomicBool>,
    confirmed_subscriptions: Arc<AtomicUsize>,
    confirmed_keys: Arc<Mutex<BTreeSet<Pubkey>>>,
    metrics: Arc<WsMetricsCounters>,
    subscription_lifecycle: SharedSubscriptionLifecycle,
}

fn sync_confirmed_keys(
    confirmed_subscriptions: &AtomicUsize,
    confirmed_keys: &Mutex<BTreeSet<Pubkey>>,
    tasks: &HashMap<Pubkey, AccountSubscriptionTask>,
) {
    confirmed_subscriptions.store(tasks.len(), Ordering::Release);
    let mut guard = confirmed_keys
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = tasks.keys().copied().collect();
}

fn clear_confirmed_keys(
    confirmed_subscriptions: &AtomicUsize,
    confirmed_keys: &Mutex<BTreeSet<Pubkey>>,
) {
    confirmed_subscriptions.store(0, Ordering::Release);
    confirmed_keys
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn run_worker(
    endpoints: Vec<String>,
    mut command_rx: tokio_mpsc::Receiver<FeedCommand>,
    event_tx: Sender<ArbResult<FeedEvent>>,
    first_ready_tx: SyncSender<Result<(), String>>,
    state: FeedWorkerState,
    commitment: CommitmentConfig,
) {
    // Distinguish independent feed workers even when they connect to the same
    // provider host. Their processed streams can be at different slots.
    static NEXT_FEED_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
    let feed_instance_id = NEXT_FEED_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);

    let FeedWorkerState {
        active_endpoint,
        write_version,
        healthy,
        confirmed_subscriptions,
        confirmed_keys,
        metrics,
        subscription_lifecycle,
    } = state;
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            healthy.store(false, Ordering::Release);
            clear_confirmed_keys(&confirmed_subscriptions, &confirmed_keys);
            let _ = first_ready_tx.send(Err(format!("Tokio runtime initialization failed: {err}")));
            return;
        }
    };
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async move {
        let origin = std::time::Instant::now();
        let mut subscribed = BTreeSet::<Pubkey>::new();
        let mut log_programs = BTreeSet::<Pubkey>::new();
        let mut endpoint_index = 0usize;
        let mut endpoint_health = vec![WsEndpointHealth::default(); endpoints.len()];
        let mut endpoint_buckets: Vec<TokenBucket> = endpoints
            .iter()
            .map(|endpoint| {
                let rps = ws_provider_subscribe_rps(endpoint);
                TokenBucket::new(rps, rps, ws_monotonic_ms(origin))
            })
            .collect();
        let mut has_connected_once = false;
        let mut first_ready_tx = Some(first_ready_tx);

        loop {
            let mut connected: Option<(Arc<PubsubClient>, String, usize)> = None;
            let mut connection_failures = Vec::with_capacity(endpoints.len());
            let mut all_cooling_down = true;
            let mut min_cooldown = Duration::from_secs(15);
            let now = std::time::Instant::now();
            for offset in 0..endpoints.len() {
                let index = (endpoint_index + offset) % endpoints.len();
                let endpoint = endpoints[index].clone();
                if endpoint_health[index].is_cooling_down(now) {
                    min_cooldown = min_cooldown.min(endpoint_health[index].remaining_cooldown(now));
                    connection_failures.push(format!(
                        "{}: cooling down ({}ms)",
                        redact_url(&endpoint),
                        endpoint_health[index].remaining_cooldown(now).as_millis()
                    ));
                    continue;
                }
                all_cooling_down = false;
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    PubsubClient::new(&endpoint),
                )
                .await
                {
                    Ok(Ok(client)) => {
                        endpoint_index = index;
                        connected = Some((Arc::new(client), endpoint, index));
                        break;
                    }
                    Ok(Err(err)) => {
                        // Client errors can contain the original URL. Replace it
                        // before surfacing diagnostics so API-key query values do
                        // not enter logs or the caller-visible startup error.
                        let reason = err.to_string().replace(&endpoint, &redact_url(&endpoint));
                        let delay = endpoint_health[index]
                            .record_failure(std::time::Instant::now(), endpoint_salt(&endpoint));
                        min_cooldown = min_cooldown.min(delay);
                        connection_failures.push(format!("{}: {reason}", redact_url(&endpoint)));
                        tracing::warn!(
                            endpoint = %redact_url(&endpoint),
                            error = %reason,
                            cooldown_ms = delay.as_millis() as u64,
                            "WebSocket connection failed; trying next endpoint"
                        );
                    }
                    Err(_) => {
                        let delay = endpoint_health[index]
                            .record_failure(std::time::Instant::now(), endpoint_salt(&endpoint));
                        min_cooldown = min_cooldown.min(delay);
                        connection_failures.push(format!(
                            "{}: connection timed out after 10s",
                            redact_url(&endpoint)
                        ));
                        tracing::warn!(
                            endpoint = %redact_url(&endpoint),
                            timeout_secs = 10,
                            cooldown_ms = delay.as_millis() as u64,
                            cause = "PubsubClient::new exceeded the 10s connect timeout",
                            "WebSocket connection timed out after 10s; trying next endpoint"
                        );
                    }
                }
            }

            let Some((client, endpoint, active_idx)) = connected else {
                healthy.store(false, Ordering::Release);
                clear_confirmed_keys(&confirmed_subscriptions, &confirmed_keys);
                if let Some(ready) = first_ready_tx.take() {
                    let summary = if connection_failures.is_empty() {
                        "no endpoint attempt produced a result".to_string()
                    } else {
                        connection_failures.join(" | ")
                    };
                    let _ = ready.send(Err(format!(
                        "all configured WebSocket endpoints failed: {summary}"
                    )));
                    return;
                }
                let wait = if all_cooling_down {
                    min_cooldown.clamp(Duration::from_millis(200), Duration::from_secs(15))
                } else {
                    Duration::from_millis(500)
                };
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {},
                    command = command_rx.recv() => {
                        match command {
                            None | Some(FeedCommand::Shutdown) => return,
                            Some(FeedCommand::Subscribe(keys, ack)) => {
                                // Retain subscription intent while disconnected.
                                // The caller must still check is_healthy() before quoting.
                                subscribed.extend(keys);
                                let _ = ack.send(Ok(()));
                            }
                            Some(FeedCommand::Unsubscribe(keys, ack)) => {
                                for key in keys {
                                    subscribed.remove(&key);
                                }
                                let _ = ack.send(Ok(()));
                            }
                            Some(FeedCommand::SubscribeLogs(programs, ack)) => {
                                // Retain log subscription intent while disconnected.
                                log_programs.extend(programs);
                                let _ = ack.send(Ok(()));
                            }
                        }
                    }
                }
                continue;
            };

            let provider_name = provider_name(&endpoint, feed_instance_id, active_idx);
            let provider_id = ProviderId::new(&provider_name);
            if let Ok(mut active) = active_endpoint.lock() {
                *active = endpoint.clone();
            }
            if has_connected_once {
                metrics.reconnects.fetch_add(1, Ordering::AcqRel);
            }

            let (failure_tx, mut failure_rx) = tokio_mpsc::channel::<String>(128);
            // Keep every local subscription task so a failed session cannot
            // leave streams alive while the worker connects to a new endpoint.
            let mut subscription_tasks = Vec::new();
            let mut account_tasks = HashMap::<Pubkey, AccountSubscriptionTask>::new();
            let session_alive = Arc::new(AtomicBool::new(true));
            let account_subscription_context = AccountSubscriptionContext {
                client: Arc::clone(&client),
                provider: provider_id,
                event_tx: event_tx.clone(),
                failure_tx: failure_tx.clone(),
                write_version: Arc::clone(&write_version),
                ack_deadline: ws_ack_deadline(),
                metrics: Arc::clone(&metrics),
                commitment,
                subscription_lifecycle: Arc::clone(&subscription_lifecycle),
                session_alive: Arc::clone(&session_alive),
            };
            let startup_result = async {
                start_slot_subscription(
                    Arc::clone(&client),
                    event_tx.clone(),
                    failure_tx.clone(),
                    Arc::clone(&metrics),
                    Arc::clone(&subscription_lifecycle),
                    &mut subscription_tasks,
                )
                .await?;
                start_account_subscriptions(
                    account_subscription_context.clone(),
                    subscribed.iter().copied().collect(),
                    &mut account_tasks,
                    &mut subscribed,
                    &mut endpoint_buckets[active_idx],
                    origin,
                )
                .await?;
                // Log notifications are telemetry: a failed logsSubscribe must
                // not tear down the account feed, so its errors stay non-fatal.
                for program in log_programs.iter().copied() {
                    if let Err(err) = start_logs_subscription(
                        Arc::clone(&client),
                        program,
                        event_tx.clone(),
                        &mut subscription_tasks,
                        commitment,
                    )
                    .await
                    {
                        tracing::warn!(
                            provider = %provider_name,
                            program = %program,
                            error = %err,
                            "logsSubscribe failed; continuing without program log telemetry"
                        );
                    }
                }
                Ok::<(), String>(())
            }
            .await;

            if let Err(reason) = startup_result {
                session_alive.store(false, Ordering::Release);
                abort_account_tasks_bounded(&mut account_tasks).await;
                abort_join_handles_bounded(&mut subscription_tasks).await;
                healthy.store(false, Ordering::Release);
                clear_confirmed_keys(&confirmed_subscriptions, &confirmed_keys);
                lifecycle_lock(&subscription_lifecycle).reset_to_pending(
                    subscribed.iter().copied(),
                    std::time::Instant::now(),
                );
                let _ = endpoint_health[active_idx]
                    .record_failure(std::time::Instant::now(), endpoint_salt(&endpoint));

                // Before the first healthy connection, fail over across the
                // configured providers for session-level failures (including
                // accountSubscribe ACK timeouts). Non-session account errors
                // remain visible as an immediate startup failure.
                let initial_startup = first_ready_tx.is_some();
                if initial_startup && !is_session_level_failure(&reason) {
                    if let Some(ready) = first_ready_tx.take() {
                        let _ = ready.send(Err(reason));
                    }
                    return;
                }
                if !initial_startup {
                    let _ = send_control_event(
                        &event_tx,
                        FeedEvent::Disconnected {
                            provider: provider_name,
                            reason: reason.clone(),
                        },
                    );
                }

                drop(client);
                endpoint_index = (active_idx + 1) % endpoints.len();
                let all_cooling = endpoint_health
                    .iter()
                    .all(|h| h.is_cooling_down(std::time::Instant::now()));
                if all_cooling {
                    if let Some(ready) = first_ready_tx.take() {
                        let _ = ready.send(Err(format!(
                            "all configured WebSocket endpoints failed during initial subscription restore; last_error={reason}"
                        )));
                        return;
                    }
                    let wait = endpoint_health
                        .iter()
                        .map(|h| h.remaining_cooldown(std::time::Instant::now()))
                        .min()
                        .unwrap_or(Duration::from_millis(500))
                        .clamp(Duration::from_millis(200), Duration::from_secs(15));
                    tokio::time::sleep(wait).await;
                }
                continue;
            }

            has_connected_once = true;
            endpoint_health[active_idx].record_success();
            sync_confirmed_keys(&confirmed_subscriptions, &confirmed_keys, &account_tasks);
            healthy.store(true, Ordering::Release);
            if let Some(ready) = first_ready_tx.take() {
                let _ = ready.send(Ok(()));
            }
            let _ = send_control_event(
                &event_tx,
                FeedEvent::Connected {
                    provider: provider_name.clone(),
                },
            );

            let disconnect_reason = loop {
                tokio::select! {
                    command = command_rx.recv() => {
                        match command {
                            None | Some(FeedCommand::Shutdown) => {
                                healthy.store(false, Ordering::Release);
                                session_alive.store(false, Ordering::Release);
                                clear_confirmed_keys(&confirmed_subscriptions, &confirmed_keys);
                                abort_account_tasks_bounded(&mut account_tasks).await;
                                abort_join_handles_bounded(&mut subscription_tasks).await;
                                return;
                            },
                            Some(FeedCommand::Subscribe(keys, ack)) => {
                                let fresh = keys
                                    .into_iter()
                                    .filter(|key| !subscribed.contains(key))
                                    .collect::<Vec<_>>();
                                match start_account_subscriptions(
                                    account_subscription_context.clone(),
                                    fresh.clone(),
                                    &mut account_tasks,
                                    &mut subscribed,
                                    &mut endpoint_buckets[active_idx],
                                    origin,
                                ).await {
                                    Ok(()) => {
                                        sync_confirmed_keys(&confirmed_subscriptions, &confirmed_keys, &account_tasks);
                                        let _ = ack.send(Ok(()));
                                    }
                                    Err(reason) if is_session_level_failure(&reason) => {
                                        // The socket died mid-burst, so every
                                        // in-flight key failed at once. Retain the
                                        // subscription intent for the whole batch;
                                        // the reconnect path below resubscribes all
                                        // retained keys after the session is rebuilt.
                                        tracing::warn!(
                                            provider = %provider_name,
                                            requested = fresh.len(),
                                            reason = %reason,
                                            "accountSubscribe burst failed at session level; retaining intent and rebuilding the WebSocket session"
                                        );
                                        retain_subscription_intent(&fresh, &mut subscribed);
                                        let _ = ack.send(Ok(()));
                                        break reason;
                                    }
                                    Err(reason) => {
                                        let _ = ack.send(Err(reason.clone()));
                                        break reason;
                                    }
                                }
                            }
                            Some(FeedCommand::Unsubscribe(keys, ack)) => {
                                for key in keys {
                                    if let Some(mut task) = account_tasks.remove(&key) {
                                        let _ = task.cancel.send(());
                                        // A task still awaiting its ACK cannot observe
                                        // cancel (it is only polled after subscribe
                                        // resolves); bound the graceful wait, then abort.
                                        if tokio::time::timeout(
                                            ACCOUNT_UNSUBSCRIBE_TIMEOUT,
                                            &mut task.join,
                                        )
                                        .await
                                        .is_err()
                                        {
                                            task.join.abort();
                                            let _ = tokio::time::timeout(
                                                ACCOUNT_UNSUBSCRIBE_TIMEOUT,
                                                &mut task.join,
                                            )
                                            .await;
                                        }
                                    }
                                    subscribed.remove(&key);
                                    {
                                        let mut lifecycle =
                                            lifecycle_lock(&subscription_lifecycle);
                                        lifecycle.states.remove(&key);
                                        lifecycle.notified.remove(&key);
                                    }
                                }
                                sync_confirmed_keys(&confirmed_subscriptions, &confirmed_keys, &account_tasks);
                                let _ = ack.send(Ok(()));
                            }
                            Some(FeedCommand::SubscribeLogs(programs, ack)) => {
                                let mut failed = Vec::new();
                                for program in programs {
                                    if log_programs.contains(&program) {
                                        continue;
                                    }
                                    if let Err(err) = start_logs_subscription(
                                        Arc::clone(&client),
                                        program,
                                        event_tx.clone(),
                                        &mut subscription_tasks,
                                        commitment,
                                    )
                                    .await
                                    {
                                        // Telemetry failures never tear down the feed,
                                        // but leave failed programs unsubscribed so retries work.
                                        tracing::warn!(
                                            provider = %provider_name,
                                            program = %program,
                                            error = %err,
                                            "logsSubscribe failed; continuing without program log telemetry"
                                        );
                                        failed.push(program);
                                        continue;
                                    }
                                    log_programs.insert(program);
                                }
                                if failed.is_empty() {
                                    let _ = ack.send(Ok(()));
                                } else {
                                    let _ = ack.send(Err(format!(
                                        "logsSubscribe failed for {} program(s)",
                                        failed.len()
                                    )));
                                }
                            }
                        }
                    }
                    failure = failure_rx.recv() => {
                        break failure.unwrap_or_else(|| "WebSocket subscription task stopped".into());
                    }
                }
            };

            healthy.store(false, Ordering::Release);
            clear_confirmed_keys(&confirmed_subscriptions, &confirmed_keys);
            lifecycle_lock(&subscription_lifecycle).reset_to_pending(
                subscribed.iter().copied(),
                std::time::Instant::now(),
            );
            let cooldown = endpoint_health[active_idx]
                .record_failure(std::time::Instant::now(), endpoint_salt(&endpoint));
            tracing::warn!(
                provider = %provider_name,
                reason = %disconnect_reason,
                cooldown_ms = cooldown.as_millis() as u64,
                "WebSocket feed disconnected; account state requires a fresh HTTP snapshot"
            );
            let _ = send_control_event(
                &event_tx,
                FeedEvent::Disconnected {
                    provider: provider_name,
                    reason: disconnect_reason,
                },
            );

            // Abort all old streams before reconnecting; otherwise their Arc client
            // handles can keep the previous socket alive and emit stale updates.
            // Awaited (bounded) so pending subscribe futures are dropped only
            // as part of this deliberate teardown, never on a live socket.
            session_alive.store(false, Ordering::Release);
            abort_account_tasks_bounded(&mut account_tasks).await;
            abort_join_handles_bounded(&mut subscription_tasks).await;
            drop(client);
            endpoint_index = (active_idx + 1) % endpoints.len();
        }
    });
}

#[derive(Clone)]
struct AccountSubscriptionContext {
    client: Arc<PubsubClient>,
    provider: ProviderId,
    event_tx: Sender<ArbResult<FeedEvent>>,
    failure_tx: tokio_mpsc::Sender<String>,
    write_version: Arc<AtomicU64>,
    ack_deadline: Duration,
    metrics: Arc<WsMetricsCounters>,
    commitment: CommitmentConfig,
    subscription_lifecycle: SharedSubscriptionLifecycle,
    /// Per-session liveness flag: cleared at deliberate teardown so a task
    /// whose ACK lands late unsubscribes and exits instead of forwarding
    /// notifications into a dead epoch.
    session_alive: Arc<AtomicBool>,
}

struct AccountSubscriptionTask {
    cancel: oneshot::Sender<()>,
    join: tokio::task::JoinHandle<()>,
}

fn retain_subscription_intent(keys: &[Pubkey], subscribed: &mut BTreeSet<Pubkey>) {
    subscribed.extend(keys.iter().copied());
}

/// Abort every registered account task and await each (bounded) so pending
/// subscribe futures are dropped only during deliberate session teardown —
/// while the client is being dropped — never as a side effect of a waiter
/// timeout on a socket that stays alive (the SDK ACK-poison path).
async fn abort_account_tasks_bounded(tasks: &mut HashMap<Pubkey, AccountSubscriptionTask>) {
    for task in tasks.values() {
        task.join.abort();
    }
    for task in tasks.values_mut() {
        let _ = tokio::time::timeout(ACCOUNT_UNSUBSCRIBE_TIMEOUT, &mut task.join).await;
    }
    tasks.clear();
}

async fn abort_join_handles_bounded(handles: &mut Vec<tokio::task::JoinHandle<()>>) {
    for handle in handles.iter() {
        handle.abort();
    }
    for handle in handles.iter_mut() {
        let _ = tokio::time::timeout(ACCOUNT_UNSUBSCRIBE_TIMEOUT, handle).await;
    }
    handles.clear();
}

async fn start_account_subscriptions(
    context: AccountSubscriptionContext,
    keys: Vec<Pubkey>,
    tasks: &mut HashMap<Pubkey, AccountSubscriptionTask>,
    subscribed: &mut BTreeSet<Pubkey>,
    bucket: &mut TokenBucket,
    origin: std::time::Instant,
) -> Result<(), String> {
    // Bound fan-out via per-provider token bucket + configured pacing. A
    // session-level failure stops this batch immediately; retrying individual
    // requests on the same multiplexed PubSubClient can leave cancelled IDs.
    let provider_name = context.provider.clone();
    let mut seen = BTreeSet::new();
    let pending_keys: Vec<Pubkey> = keys.into_iter().filter(|key| seen.insert(*key)).collect();
    // Lifecycle: every key in this batch is now transmitted-but-unacked
    // (Pending) until its per-key outcome below proves otherwise.
    {
        let mut lifecycle = lifecycle_lock(&context.subscription_lifecycle);
        for key in &pending_keys {
            lifecycle.record_pending(*key, std::time::Instant::now());
        }
    }
    let mut terminal_failures = Vec::new();
    let configured_concurrency = account_subscribe_concurrency();
    let pacing_ms = account_subscribe_pacing_ms();

    let mut offset = 0usize;
    while offset < pending_keys.len() {
        let now_ms = ws_monotonic_ms(origin);
        let available = usize::try_from(bucket.available(now_ms)).unwrap_or(1);
        if available == 0 {
            if let Err(wait_ms) = bucket.try_reserve(1, now_ms) {
                tokio::time::sleep(Duration::from_millis(wait_ms.clamp(10, 2_000))).await;
                continue;
            }
            // Reserved 1 token cleanly: execute a 1-key batch immediately.
            // Spawn and REGISTER the handle before awaiting ACK; the waiter
            // owns the deadline so this future is never dropped live.
            let key = pending_keys[offset];
            offset += 1;
            let spawned = spawn_account_subscription(context.clone(), key);
            tasks.insert(key, spawned.task);
            match tokio::time::timeout(context.ack_deadline, spawned.ready).await {
                Ok(Ok(Ok(()))) => {
                    context
                        .metrics
                        .subscription_acks
                        .fetch_add(1, Ordering::AcqRel);
                    lifecycle_lock(&context.subscription_lifecycle)
                        .record_confirmed(key, std::time::Instant::now());
                    subscribed.insert(key);
                }
                Ok(Ok(Err(reason))) => {
                    if let Some(task) = tasks.remove(&key) {
                        task.join.abort();
                    }
                    context
                        .metrics
                        .subscription_failures
                        .fetch_add(1, Ordering::AcqRel);
                    if is_session_level_failure(&reason) {
                        tracing::warn!(
                            provider = %provider_name,
                            account = %key,
                            reason = %reason,
                            "accountSubscribe failure requires rebuilding the WebSocket session"
                        );
                        retain_subscription_intent(&pending_keys, subscribed);
                        return Err(format!("{key}: {reason}"));
                    }
                    lifecycle_lock(&context.subscription_lifecycle).record_failure(
                        key,
                        subscribe_failure_is_timeout(&reason),
                        std::time::Instant::now(),
                    );
                    terminal_failures.push(format!("{key}: {reason}"));
                }
                Ok(Err(_closed)) => {
                    if let Some(task) = tasks.remove(&key) {
                        task.join.abort();
                    }
                    context
                        .metrics
                        .subscription_failures
                        .fetch_add(1, Ordering::AcqRel);
                    terminal_failures.push(format!(
                        "{key}: account subscription task exited before acknowledgement"
                    ));
                }
                Err(_elapsed) => {
                    // Deliberate rebuild: record TimedOut, retain intent, and
                    // let session teardown abort the still-registered task
                    // while the client is dropped. The subscribe future was
                    // never dropped on a live socket.
                    context.metrics.ack_timeouts.fetch_add(1, Ordering::AcqRel);
                    context
                        .metrics
                        .subscription_failures
                        .fetch_add(1, Ordering::AcqRel);
                    lifecycle_lock(&context.subscription_lifecycle).record_failure(
                        key,
                        true,
                        std::time::Instant::now(),
                    );
                    tracing::warn!(
                        provider = %provider_name,
                        account = %key,
                        "accountSubscribe acknowledgement timed out; rebuilding WebSocket session"
                    );
                    retain_subscription_intent(&pending_keys, subscribed);
                    return Err(format!(
                        "{key}: accountSubscribe acknowledgement timed out for {key} after {} seconds",
                        context.ack_deadline.as_secs()
                    ));
                }
            }
            if offset < pending_keys.len() && pacing_ms > 0 {
                tokio::time::sleep(Duration::from_millis(pacing_ms)).await;
            }
            continue;
        }

        let batch_len = (pending_keys.len() - offset)
            .min(configured_concurrency)
            .min(available);
        let mut reserved = 0usize;
        for _ in 0..batch_len {
            if bucket.try_reserve(1, ws_monotonic_ms(origin)).is_ok() {
                reserved += 1;
            } else {
                break;
            }
        }
        let batch_len = reserved.max(1);
        let window: Vec<Pubkey> = pending_keys[offset..offset + batch_len].to_vec();
        offset += batch_len;

        // Spawn every key in the window and register handles BEFORE awaiting
        // ACKs. The batch waiter owns the deadline; dropping the join_all
        // future on timeout drops only waiters, never SDK subscribe futures.
        let mut ready_futures = Vec::with_capacity(window.len());
        for key in &window {
            let spawned = spawn_account_subscription(context.clone(), *key);
            tasks.insert(*key, spawned.task);
            let ready = spawned.ready;
            let key = *key;
            ready_futures.push(async move {
                let outcome = ready.await;
                (key, outcome)
            });
        }

        match tokio::time::timeout(
            context.ack_deadline,
            futures_util::future::join_all(ready_futures),
        )
        .await
        {
            Ok(results) => {
                for (key, outcome) in results {
                    match outcome {
                        Ok(Ok(())) => {
                            // Subscription intent becomes durable only after the
                            // server acknowledges accountSubscribe. (The task
                            // handle was registered at spawn; nothing to insert.)
                            context
                                .metrics
                                .subscription_acks
                                .fetch_add(1, Ordering::AcqRel);
                            lifecycle_lock(&context.subscription_lifecycle)
                                .record_confirmed(key, std::time::Instant::now());
                            subscribed.insert(key);
                        }
                        Ok(Err(reason)) if is_session_level_failure(&reason) => {
                            if let Some(task) = tasks.remove(&key) {
                                task.join.abort();
                            }
                            context
                                .metrics
                                .subscription_failures
                                .fetch_add(1, Ordering::AcqRel);
                            tracing::warn!(
                                provider = %provider_name,
                                account = %key,
                                reason = %reason,
                                "accountSubscribe failure requires rebuilding the WebSocket session"
                            );
                            // Preserve the complete requested set, including accounts
                            // whose ACK was pending when the session failed. The next
                            // endpoint must restore all keys, not only earlier ACKs.
                            retain_subscription_intent(&pending_keys, subscribed);
                            return Err(format!("{key}: {reason}"));
                        }
                        Ok(Err(reason)) => {
                            if let Some(task) = tasks.remove(&key) {
                                task.join.abort();
                            }
                            context
                                .metrics
                                .subscription_failures
                                .fetch_add(1, Ordering::AcqRel);
                            lifecycle_lock(&context.subscription_lifecycle).record_failure(
                                key,
                                subscribe_failure_is_timeout(&reason),
                                std::time::Instant::now(),
                            );
                            terminal_failures.push(format!("{key}: {reason}"));
                        }
                        Err(_closed) => {
                            if let Some(task) = tasks.remove(&key) {
                                task.join.abort();
                            }
                            context
                                .metrics
                                .subscription_failures
                                .fetch_add(1, Ordering::AcqRel);
                            terminal_failures.push(format!(
                                "{key}: account subscription task exited before acknowledgement"
                            ));
                        }
                    }
                }
            }
            Err(_elapsed) => {
                // Batch deadline exceeded with the window still unacked.
                // Deliberate rebuild: TimedOut recorded per key, intent
                // retained, registered tasks aborted during teardown while
                // the client is dropped. No future was dropped live.
                context.metrics.ack_timeouts.fetch_add(
                    u64::try_from(window.len()).unwrap_or(u64::MAX),
                    Ordering::AcqRel,
                );
                context
                    .metrics
                    .subscription_failures
                    .fetch_add(1, Ordering::AcqRel);
                {
                    let mut lifecycle = lifecycle_lock(&context.subscription_lifecycle);
                    let now = std::time::Instant::now();
                    for key in &window {
                        lifecycle.record_failure(*key, true, now);
                    }
                }
                tracing::warn!(
                    provider = %provider_name,
                    keys = window.len(),
                    "accountSubscribe batch acknowledgement timed out; rebuilding WebSocket session"
                );
                retain_subscription_intent(&pending_keys, subscribed);
                return Err(format!(
                    "accountSubscribe acknowledgement timed out for {} keys after {} seconds; WebSocket session must be rebuilt",
                    window.len(),
                    context.ack_deadline.as_secs()
                ));
            }
        }

        if offset < pending_keys.len() && pacing_ms > 0 {
            tokio::time::sleep(Duration::from_millis(pacing_ms)).await;
        }
    }

    if terminal_failures.is_empty() {
        Ok(())
    } else {
        Err(terminal_failures.join(" | "))
    }
}

/// True when the reported failures indicate the WebSocket session itself died
/// (for example "connection closed" from the provider), rather than a
/// per-account rejection. In that case the reconnect path must resubscribe
/// every retained key instead of reporting each account as permanently failed.
fn is_session_level_failure(reason: &str) -> bool {
    reason.contains("connection closed")
        || reason.contains("channel closed")
        || reason.contains("acknowledgement timed out")
        || reason.contains("accountSubscribe stream ended")
        || reason.contains("slotSubscribe failed")
        || reason.contains("WebSocket session must be rebuilt")
}

struct SpawnedAccountSubscription {
    task: AccountSubscriptionTask,
    ready: oneshot::Receiver<Result<(), String>>,
}

/// Spawn the per-key subscribe task without awaiting its ACK. The task
/// awaits the SDK subscribe future unbounded — it is never dropped while
/// the socket lives (a dropped future makes the late ACK break the SDK
/// socket loop and poison every sibling subscription). Callers register
/// `task` for teardown BEFORE waiting and enforce `ack_deadline` on
/// `ready`; a waiter timeout becomes a deliberate session rebuild.
fn spawn_account_subscription(
    context: AccountSubscriptionContext,
    key: Pubkey,
) -> SpawnedAccountSubscription {
    let AccountSubscriptionContext {
        client,
        provider,
        event_tx,
        failure_tx,
        write_version,
        // The ACK deadline is enforced by the waiter, not inside the task.
        ack_deadline: _,
        metrics,
        commitment,
        subscription_lifecycle,
        session_alive,
    } = context;
    let (ready_tx, ready_rx) = oneshot::channel();
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        let config = RpcAccountInfoConfig {
            encoding: Some(solana_account_decoder_client_types::UiAccountEncoding::Base64),
            commitment: Some(commitment),
            ..RpcAccountInfoConfig::default()
        };
        // Never time out internally: dropping this future while the socket
        // lives poisons the SDK connection (see spawn_account_subscription).
        match client.account_subscribe(&key, Some(config)).await {
            Ok((mut notifications, unsubscribe)) => {
                if !session_alive.load(Ordering::Acquire) {
                    // Session was deliberately torn down while this ACK was
                    // in flight: unsubscribe and exit without forwarding
                    // notifications into a dead epoch.
                    let _ = tokio::time::timeout(ACCOUNT_UNSUBSCRIBE_TIMEOUT, unsubscribe()).await;
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                loop {
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            if tokio::time::timeout(ACCOUNT_UNSUBSCRIBE_TIMEOUT, unsubscribe())
                                .await
                                .is_err()
                            {
                                let _ = failure_tx.try_send(format!(
                                    "accountUnsubscribe timed out for {key}; WebSocket session must be rebuilt"
                                ));
                            }
                            return;
                        }
                        notification = notifications.next() => {
                            let Some(notification) = notification else {
                                break;
                            };
                            // First notification proves the subscription is
                            // healthy end-to-end (acked AND delivering).
                            lifecycle_lock(&subscription_lifecycle).note_notification_with_slot(
                                key,
                                notification.context.slot,
                                std::time::Instant::now(),
                            );
                            let version = write_version.fetch_add(1, Ordering::Relaxed);
                            let update = map_account_update(
                                key,
                                notification.context.slot,
                                notification.value,
                                &provider,
                                version,
                            );
                            let event = update.map(FeedEvent::Account);
                            match event_tx.try_send(event) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => {
                                    metrics.dropped_notifications.fetch_add(1, Ordering::AcqRel);
                                    metrics.backpressure_events.fetch_add(1, Ordering::AcqRel);
                                    let _ = failure_tx
                                        .send("WebSocket consumer queue overflowed; state is unsafe".into())
                                        .await;
                                    return;
                                }
                                Err(TrySendError::Disconnected(_)) => return,
                            }
                        }
                    }
                }
                let _ = failure_tx
                    .send(format!("accountSubscribe stream ended for account {key}"))
                    .await;
            }
            Err(err) => {
                let reason = format!("accountSubscribe failed for {key}: {err}");
                let _ = ready_tx.send(Err(reason));
            }
        }
    });

    SpawnedAccountSubscription {
        task: AccountSubscriptionTask {
            cancel: cancel_tx,
            join: task,
        },
        ready: ready_rx,
    }
}

/// Starts a program-log subscription. Returns the startup error to the caller
/// but never feeds `failure_tx`: log telemetry must not tear down the account
/// feed, and a full consumer queue silently drops log events.
async fn start_logs_subscription(
    client: Arc<PubsubClient>,
    program: Pubkey,
    event_tx: Sender<ArbResult<FeedEvent>>,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
    commitment: CommitmentConfig,
) -> Result<(), String> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        let config = RpcTransactionLogsConfig {
            commitment: Some(commitment),
        };
        let filter = RpcTransactionLogsFilter::Mentions(vec![program.to_string()]);
        match client.logs_subscribe(filter, config).await {
            Ok((mut notifications, _unsubscribe)) => {
                let _ = ready_tx.send(Ok(()));
                while let Some(notification) = notifications.next().await {
                    let event = Ok(FeedEvent::ProgramLogs {
                        program,
                        slot: notification.context.slot,
                        signature: notification.value.signature,
                        failed: notification.value.err.is_some(),
                    });
                    if event_tx.try_send(event).is_err() {
                        break;
                    }
                }
            }
            Err(err) => {
                let _ = ready_tx.send(Err(format!("logsSubscribe failed for {program}: {err}")));
            }
        }
    });
    tasks.push(task);

    ready_rx
        .await
        .map_err(|_| "logs subscription task exited before acknowledgement".to_string())?
}

async fn start_slot_subscription(
    client: Arc<PubsubClient>,
    event_tx: Sender<ArbResult<FeedEvent>>,
    failure_tx: tokio_mpsc::Sender<String>,
    metrics: Arc<WsMetricsCounters>,
    subscription_lifecycle: SharedSubscriptionLifecycle,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let task = tokio::task::spawn_local(async move {
        match client.slot_subscribe().await {
            Ok((mut notifications, _unsubscribe)) => {
                let _ = ready_tx.send(Ok(()));
                while let Some(notification) = notifications.next().await {
                    lifecycle_lock(&subscription_lifecycle)
                        .note_slot_heartbeat(std::time::Instant::now());
                    if event_tx
                        .try_send(Ok(FeedEvent::Slot {
                            slot: notification.slot,
                        }))
                        .is_err()
                    {
                        metrics.dropped_notifications.fetch_add(1, Ordering::AcqRel);
                        metrics.backpressure_events.fetch_add(1, Ordering::AcqRel);
                        let _ = failure_tx
                            .send("WebSocket consumer queue overflowed on slot heartbeat".into())
                            .await;
                        return;
                    }
                }
                let _ = failure_tx.send("slotSubscribe stream ended".into()).await;
            }
            Err(err) => {
                let reason = format!("slotSubscribe failed: {err}");
                let _ = ready_tx.send(Err(reason.clone()));
                let _ = failure_tx.send(reason).await;
            }
        }
    });
    tasks.push(task);

    ready_rx
        .await
        .map_err(|_| "slot subscription task exited before acknowledgement".to_string())?
}

fn map_account_update(
    pubkey: Pubkey,
    slot: u64,
    account: UiAccount,
    provider: &ProviderId,
    write_version: u64,
) -> ArbResult<AccountUpdate> {
    let owner = Pubkey::from_str(&account.owner)
        .map_err(|err| transport_error(format!("invalid owner for account {pubkey}: {err}")))?;
    let data = account.data.decode().ok_or_else(|| {
        transport_error(format!(
            "accountSubscribe returned non-binary data for {pubkey}"
        ))
    })?;
    Ok(AccountUpdate {
        pubkey,
        owner,
        data: Arc::from(data),
        slot,
        write_version,
        provider: provider.clone(),
        received_at_ns: arb_types::now_unix_ns(),
    })
}

fn provider_name(endpoint: &str, feed_instance_id: u64, endpoint_index: usize) -> String {
    let without_query = endpoint
        .split('?')
        .next()
        .unwrap_or(endpoint)
        .split('#')
        .next()
        .unwrap_or(endpoint);
    let authority = without_query
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(without_query)
        .split('/')
        .next()
        .unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    // Keep credentials and paths out of the identity/logs, but distinguish
    // separate feed workers and fallback endpoints on the same host.
    format!("ws:{host}:feed-{feed_instance_id}:endpoint-{endpoint_index}")
}

fn redact_url(url: &str) -> String {
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let (scheme, rest) = without_query
        .split_once("://")
        .unwrap_or(("wss", without_query));
    let authority = rest.split('/').next().unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}")
}

fn send_control_event(event_tx: &Sender<ArbResult<FeedEvent>>, event: FeedEvent) -> bool {
    // Connection state transitions must never be silently dropped when the
    // bounded account-update queue is busy. Backpressure here is intentional:
    // the consumer must observe Disconnected/Connected before quoting resumes.
    let mut message = Ok(event);
    loop {
        match event_tx.send_timeout(message, Duration::from_secs(1)) {
            Ok(()) => return true,
            Err(crossbeam_channel::SendTimeoutError::Timeout(returned)) => {
                message = returned;
            }
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

/// Coalesce account events without crossing a connection-state transition.
/// Slot heartbeats are liveness-only, so only the newest heartbeat in each
/// segment is retained; every account update remains present and ordered.
fn coalesce_events(events: Vec<FeedEvent>) -> Vec<FeedEvent> {
    fn flush_segment(
        accounts: &mut Vec<AccountUpdate>,
        latest_slot: &mut Option<u64>,
        output: &mut Vec<FeedEvent>,
    ) {
        if !accounts.is_empty() {
            output.push(FeedEvent::AccountBatch(std::mem::take(accounts)));
        }
        if let Some(slot) = latest_slot.take() {
            output.push(FeedEvent::Slot { slot });
        }
    }

    let mut output = Vec::with_capacity(events.len());
    let mut accounts = Vec::new();
    let mut latest_slot = None;

    for event in events {
        match event {
            FeedEvent::Account(update) => accounts.push(update),
            FeedEvent::AccountBatch(mut updates) => accounts.append(&mut updates),
            FeedEvent::Slot { slot } => latest_slot = Some(slot),
            control @ FeedEvent::Connected { .. } | control @ FeedEvent::Disconnected { .. } => {
                flush_segment(&mut accounts, &mut latest_slot, &mut output);
                output.push(control);
            }
            telemetry @ FeedEvent::ProgramLogs { .. } => {
                flush_segment(&mut accounts, &mut latest_slot, &mut output);
                output.push(telemetry);
            }
        }
    }

    flush_segment(&mut accounts, &mut latest_slot, &mut output);
    output
}

fn transport_error(message: impl Into<String>) -> ArbError {
    ArbError::Provider(ProviderError::Transport(message.into()))
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn provider_session_closes_are_session_level_failures() {
        assert!(is_session_level_failure(
            "accountSubscribe failed for 9nNqcRJENNxY4cNCVdkB6KnQhbNfjbK59soHstX73ooR: \
             connection closed ((channel closed)"
        ));
        assert!(is_session_level_failure(
            "9nNqcRJENNxY4cNCVdkB6KnQhbNfjbK59soHstX73ooR: accountSubscribe stream ended \
             (channel closed)"
        ));
        assert!(is_session_level_failure(
            "accountSubscribe acknowledgement timed out for 9nNqcRJENNxY4cNCVdkB6KnQhbNfjbK59soHstX73ooR after 15 seconds"
        ));
        assert!(is_session_level_failure(
            "slotSubscribe failed: connection closed"
        ));
    }

    #[test]
    fn session_reconnect_retains_every_requested_subscription_intent() {
        let first_acknowledged = Pubkey::new_unique();
        let timed_out = Pubkey::new_unique();
        let not_yet_sent = Pubkey::new_unique();
        let requested = [first_acknowledged, timed_out, not_yet_sent];
        let mut subscribed = BTreeSet::from([Pubkey::new_unique()]);

        retain_subscription_intent(&requested, &mut subscribed);

        assert!(requested.iter().all(|key| subscribed.contains(key)));
        assert_eq!(subscribed.len(), 4);
    }

    #[test]
    fn subscription_concurrency_and_pacing_are_bounded_and_configurable() {
        assert_eq!(configured_account_subscribe_concurrency(None), 4);
        assert_eq!(configured_account_subscribe_concurrency(Some("1")), 1);
        assert_eq!(configured_account_subscribe_concurrency(Some("99")), 32);
        assert_eq!(configured_account_subscribe_concurrency(Some("invalid")), 4);
        assert_eq!(configured_account_subscribe_concurrency(Some("0")), 1);

        assert_eq!(configured_account_subscribe_pacing_ms(None), 25);
        assert_eq!(configured_account_subscribe_pacing_ms(Some("250")), 250);
        assert_eq!(configured_account_subscribe_pacing_ms(Some("9000")), 5_000);
        assert_eq!(configured_account_subscribe_pacing_ms(Some("invalid")), 25);
        assert!((1..=MAX_ACCOUNT_SUBSCRIBE_CONCURRENCY).contains(&account_subscribe_concurrency()));
        assert!(account_subscribe_pacing_ms() <= 5_000);
    }

    #[test]
    fn per_account_rejections_are_not_session_level() {
        assert!(!is_session_level_failure(
            "acct: invalid pubkey base58 length"
        ));
        assert!(!is_session_level_failure(
            "timed out waiting for accountSubscribe acknowledgements"
        ));
    }

    fn update(slot: u64, write_version: u64, key: u8) -> AccountUpdate {
        AccountUpdate {
            pubkey: Pubkey::new_from_array([key; 32]),
            owner: Pubkey::default(),
            data: Arc::from(vec![key].into_boxed_slice()),
            slot,
            write_version,
            provider: ProviderId::new("batch-test"),
            received_at_ns: arb_types::UnixTimestampNs(write_version),
        }
    }

    #[test]
    fn subscription_request_deduplicates_keys_and_excludes_existing_subscriptions() {
        let existing = [Pubkey::new_from_array([1; 32])].into_iter().collect();
        let duplicate = Pubkey::new_from_array([2; 32]);
        let requested = [
            Pubkey::new_from_array([1; 32]),
            duplicate,
            duplicate,
            Pubkey::new_from_array([3; 32]),
            duplicate,
        ];

        assert_eq!(
            fresh_unique_subscription_keys(&existing, &requested),
            vec![duplicate, Pubkey::new_from_array([3; 32])]
        );
    }

    #[test]
    fn coalescing_preserves_every_account_update_and_order() {
        let first = update(10, 1, 1);
        let second = update(11, 2, 2);
        let third = update(12, 3, 1);

        let events = coalesce_events(vec![
            FeedEvent::Account(first.clone()),
            FeedEvent::Slot { slot: 12 },
            FeedEvent::Account(second.clone()),
            FeedEvent::Account(third.clone()),
            FeedEvent::Slot { slot: 14 },
        ]);

        assert_eq!(events.len(), 2);
        match &events[0] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 3);
                assert_eq!(batch[0].pubkey, first.pubkey);
                assert_eq!(batch[1].pubkey, second.pubkey);
                assert_eq!(batch[2].pubkey, third.pubkey);
            }
            other => panic!("expected account batch, got {other:?}"),
        }
        assert!(matches!(events[1], FeedEvent::Slot { slot: 14 }));
    }

    #[test]
    fn connection_transitions_are_hard_batch_barriers() {
        let before = update(10, 1, 1);
        let after_disconnect = update(12, 2, 2);
        let after_reconnect = update(13, 3, 3);

        let events = coalesce_events(vec![
            FeedEvent::Account(before.clone()),
            FeedEvent::Disconnected {
                provider: "ws:one".into(),
                reason: "socket lost".into(),
            },
            FeedEvent::Account(after_disconnect.clone()),
            FeedEvent::Connected {
                provider: "ws:two".into(),
            },
            FeedEvent::Account(after_reconnect.clone()),
        ]);

        assert_eq!(events.len(), 5);
        match &events[0] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].pubkey, before.pubkey);
            }
            other => panic!("expected pre-disconnect batch, got {other:?}"),
        }
        assert!(matches!(events[1], FeedEvent::Disconnected { .. }));
        match &events[2] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].pubkey, after_disconnect.pubkey);
            }
            other => panic!("expected disconnected-session batch, got {other:?}"),
        }
        assert!(matches!(events[3], FeedEvent::Connected { .. }));
        match &events[4] {
            FeedEvent::AccountBatch(batch) => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].pubkey, after_reconnect.pubkey);
            }
            other => panic!("expected post-reconnect batch, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod ws_resilience_tests {
    use super::*;

    #[test]
    fn provider_subscribe_rps_uses_documented_rates_with_safety_margin() {
        assert_eq!(
            ws_provider_subscribe_rps("wss://mainnet.helius-rpc.com/?api-key=x"),
            8
        );
        assert_eq!(
            ws_provider_subscribe_rps("wss://solana-mainnet-fra.streaming.alchemy.com/v2/x"),
            12
        );
        assert_eq!(
            ws_provider_subscribe_rps("wss://api.mainnet-beta.solana.com"),
            8
        );
        assert_eq!(ws_provider_subscribe_rps("wss://unknown-ws.example.io"), 2);
    }

    #[test]
    fn scaled_subscribe_timeout_covers_bucket_bound_shard() {
        // The live failure shape: 1,000 keys, concurrency 32, pacing 450ms,
        // per-batch ACK deadline 15s, Helius bucket 8 rps. Bucket time
        // alone is 125s; the old fixed 30s caller wait could never succeed.
        let ms = scaled_subscribe_ack_timeout_ms(1_000, 32, 450, 15_000, 8);
        // batches=32 -> pacing 14_400; bucket 125_000; +15_000 +5_000 slack.
        assert_eq!(ms, 125_000 + 14_400 + 15_000 + 5_000);
        assert!(ms > 30_000);
        // Small batches keep the historical 30s floor.
        assert_eq!(
            scaled_subscribe_ack_timeout_ms(1, 32, 450, 15_000, 8),
            30_000
        );
        assert_eq!(
            scaled_subscribe_ack_timeout_ms(32, 32, 450, 15_000, 8),
            30_000
        );
        // Unknown-provider conservative bucket (2 rps) scales up, capped.
        let big = scaled_subscribe_ack_timeout_ms(10_000, 4, 25, 30_000, 2);
        assert_eq!(big, 900_000);
        // Zero inputs never underflow or divide by zero.
        assert_eq!(scaled_subscribe_ack_timeout_ms(0, 0, 0, 0, 0), 30_000);
    }

    #[test]
    fn batch_ack_deadline_expiry_classifies_as_session_level_rebuild() {
        // The waiter-side batch deadline (spawn/wait split) must produce the
        // session-level rebuild classification, exactly like the old
        // per-key internal timeout did — without dropping any subscribe
        // future on a live socket.
        let batch_msg = "accountSubscribe acknowledgement timed out for 4 keys after 15 seconds; WebSocket session must be rebuilt";
        assert!(is_session_level_failure(batch_msg));
        let single_msg = "accountSubscribe acknowledgement timed out for X after 15 seconds";
        assert!(is_session_level_failure(single_msg));
        assert!(subscribe_failure_is_timeout(batch_msg));
    }

    #[test]
    fn ws_ack_deadline_clamps_within_bounds() {
        assert_eq!(configured_ws_ack_deadline(None), Duration::from_secs(15));
        assert_eq!(
            configured_ws_ack_deadline(Some("500")),
            Duration::from_secs(2)
        );
        assert_eq!(
            configured_ws_ack_deadline(Some("99999")),
            Duration::from_secs(30)
        );
        assert_eq!(
            configured_ws_ack_deadline(Some("7500")),
            Duration::from_millis(7_500)
        );
    }

    #[test]
    fn ws_endpoint_health_tracks_retry_budget_backoff_and_recovery() {
        let mut health = WsEndpointHealth::default();
        let mut now = std::time::Instant::now();
        assert!(!health.is_cooling_down(now));
        for _ in 0..DEFAULT_WS_RETRY_BUDGET {
            let delay = health.record_failure(now, 42);
            assert!(delay >= Duration::from_millis(500));
            assert!(health.is_cooling_down(now));
            now += delay + Duration::from_millis(1);
        }
        // Once retry budget is exhausted, extended cooldown (>= 15s) applies.
        let exhausted_delay = health.record_failure(now, 42);
        assert!(exhausted_delay >= Duration::from_secs(15));
        health.record_success();
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.retry_budget_remaining, DEFAULT_WS_RETRY_BUDGET);
        assert!(!health.is_cooling_down(now));
    }

    #[test]
    fn subscription_lifecycle_distinguishes_pending_confirmed_healthy() {
        let mut lifecycle = SubscriptionLifecycleInner::default();
        let now = std::time::Instant::now();
        let (a, b, c) = (
            Pubkey::new_from_array([1; 32]),
            Pubkey::new_from_array([2; 32]),
            Pubkey::new_from_array([3; 32]),
        );
        assert!(lifecycle.record_pending(a, now));
        assert!(lifecycle.record_pending(b, now));
        assert!(lifecycle.record_pending(c, now));
        // Duplicate transmission while Pending is suppressed and counted.
        assert!(!lifecycle.record_pending(a, now));
        lifecycle.record_confirmed(a, now);
        lifecycle.record_confirmed(b, now);
        lifecycle.note_notification(a, now);
        let snapshot = lifecycle.snapshot(now);
        assert_eq!(snapshot.pending, 1);
        assert_eq!(snapshot.confirmed, 1);
        assert_eq!(snapshot.healthy_first_notification, 1);
        assert_eq!(snapshot.duplicate_requests_suppressed, 1);
        assert_eq!(snapshot.failed_cumulative, 0);
        assert_eq!(snapshot.timed_out_cumulative, 0);
    }

    #[test]
    fn subscription_lifecycle_failures_timeouts_and_expiry() {
        let mut lifecycle = SubscriptionLifecycleInner::default();
        let start = std::time::Instant::now();
        let (a, b, c) = (
            Pubkey::new_from_array([1; 32]),
            Pubkey::new_from_array([2; 32]),
            Pubkey::new_from_array([3; 32]),
        );
        for key in [a, b, c] {
            assert!(lifecycle.record_pending(key, start));
        }
        lifecycle.record_failure(a, false, start);
        lifecycle.record_failure(b, true, start);
        // c stays Pending past the TTL and expires to TimedOut.
        let later = start + Duration::from_secs(20);
        assert_eq!(lifecycle.expire_pending(later, Duration::from_secs(15)), 1);
        // Second sweep is a no-op: nothing left Pending.
        assert_eq!(lifecycle.expire_pending(later, Duration::from_secs(15)), 0);
        let snapshot = lifecycle.snapshot(later);
        assert_eq!(snapshot.pending, 0);
        assert_eq!(snapshot.failed_cumulative, 1);
        assert_eq!(snapshot.timed_out_cumulative, 2);
        assert!(subscribe_failure_is_timeout(
            "accountSubscribe acknowledgement timed out for X after 15 seconds"
        ));
        assert!(!subscribe_failure_is_timeout(
            "accountSubscribe failed for X: -32000"
        ));
    }

    #[test]
    fn subscription_lifecycle_reset_returns_retained_keys_to_pending() {
        // Regression shape for the 1050-accepted/0-confirmed report: after a
        // teardown every retained key is Pending again (gauge zero), while
        // cumulative failure counters from the dead session survive.
        let mut lifecycle = SubscriptionLifecycleInner::default();
        let start = std::time::Instant::now();
        let keys: Vec<Pubkey> = (0..4u8)
            .map(|byte| Pubkey::new_from_array([byte + 1; 32]))
            .collect();
        for key in &keys {
            assert!(lifecycle.record_pending(*key, start));
            lifecycle.record_confirmed(*key, start);
            lifecycle.note_notification(*key, start);
        }
        lifecycle.record_failure(keys[0], true, start);
        lifecycle.reset_to_pending(keys.iter().copied(), start + Duration::from_secs(1));
        let snapshot = lifecycle.snapshot(start + Duration::from_secs(2));
        assert_eq!(snapshot.pending, 4);
        assert_eq!(snapshot.confirmed, 0);
        assert_eq!(snapshot.healthy_first_notification, 0);
        assert_eq!(snapshot.timed_out_cumulative, 1);
        assert!(lifecycle.is_stalled(start + Duration::from_secs(120), Duration::from_secs(60)));
        assert_eq!(snapshot.session_epoch, 1);
        assert!(snapshot.reconnecting);
    }

    #[test]
    fn fault_injection_feed_state_distinguishes_static_vs_stalled_and_ack_not_healthy() {
        let mut lifecycle = SubscriptionLifecycleInner::default();
        let static_key = Pubkey::new_unique();
        let active_key = Pubkey::new_unique();
        let start = std::time::Instant::now();
        let stall_after = Duration::from_secs(15);

        // ACK alone must NOT promote Confirmed -> Healthy.
        assert!(lifecycle.record_pending(static_key, start));
        lifecycle.record_confirmed(static_key, start);
        assert_eq!(
            lifecycle.derive_feed_state(&static_key, start + Duration::from_secs(1), stall_after),
            AccountFeedState::Confirmed
        );

        // First notification promotes Confirmed -> Healthy.
        assert!(lifecycle.record_pending(active_key, start));
        lifecycle.record_confirmed(active_key, start);
        lifecycle.note_notification_with_slot(active_key, 100, start + Duration::from_secs(1));
        assert_eq!(
            lifecycle.derive_feed_state(&active_key, start + Duration::from_secs(2), stall_after),
            AccountFeedState::Healthy
        );

        // 20s later WITH live slot heartbeat: static account stays Confirmed (NOT Stalled!).
        lifecycle.note_slot_heartbeat(start + Duration::from_secs(19));
        assert_eq!(
            lifecycle.derive_feed_state(&static_key, start + Duration::from_secs(20), stall_after),
            AccountFeedState::Confirmed
        );
        assert_eq!(
            lifecycle.derive_feed_state(&active_key, start + Duration::from_secs(20), stall_after),
            AccountFeedState::Healthy
        );

        // 50s later with NO slot heartbeat and NO notification: BOTH become Stalled!
        assert_eq!(
            lifecycle.derive_feed_state(&static_key, start + Duration::from_secs(50), stall_after),
            AccountFeedState::Stalled
        );
        assert_eq!(
            lifecycle.derive_feed_state(&active_key, start + Duration::from_secs(50), stall_after),
            AccountFeedState::Stalled
        );
        let snap = lifecycle.snapshot(start + Duration::from_secs(50));
        assert_eq!(snap.stalled, 2);

        // Disconnect/reconnect transitions to Reconnecting and bumps session_epoch.
        lifecycle.reset_to_pending(
            [static_key, active_key].into_iter(),
            start + Duration::from_secs(51),
        );
        assert_eq!(
            lifecycle.derive_feed_state(&static_key, start + Duration::from_secs(51), stall_after),
            AccountFeedState::Reconnecting
        );
        assert_eq!(lifecycle.session_epoch, 1);
    }
}

#[cfg(test)]
mod url_redaction_tests {
    use super::{provider_name, redact_url};

    #[test]
    fn websocket_logs_keep_only_the_host() {
        let url = "wss://user:password@stream.example/v2/path-secret?api-key=query-secret#fragment-secret";
        let redacted = redact_url(url);
        assert_eq!(redacted, "wss://stream.example");
        assert!(!redacted.contains("password"));
        assert!(!redacted.contains("path-secret"));
        assert!(!redacted.contains("query-secret"));
        let primary = provider_name(url, 1, 0);
        assert_eq!(primary, "ws:stream.example:feed-1:endpoint-0");
        assert_ne!(primary, provider_name(url, 2, 0));
        assert_ne!(primary, provider_name(url, 1, 1));
    }
}
