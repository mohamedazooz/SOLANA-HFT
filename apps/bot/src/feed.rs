//! WebSocket feed fan-in: explicit `FeedState` machine (`Live` / `Degraded` /
//! `Rebuilding` / `Halted`), self-healing HTTP snapshot rebuild on backpressure
//! or uncertainty (C1–C5), ordered account-batch application, and cycle outcome
//! accounting.

use arb_errors::{ArbError, ArbResult};
use arb_executor::metrics::Metrics;
use arb_executor::BlockhashSource;
use arb_ingestion::{AccountUpdate, DataFeedProvider, FeedEvent, SubscriptionLifecycleSnapshot};
use solana_pubkey::Pubkey;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;
use tracing::{debug, error, info, warn};

use crate::bot::Bot;
use crate::util::{is_fatal_state_error, now_ms};

/// Explicit continuity state machine replacing the brittle `has_current_snapshot` boolean (C2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FeedState {
    Live,
    Degraded { since_ms: u64, reason: String },
    Rebuilding,
    Halted { reason: String },
}

impl FeedState {
    pub(crate) fn is_live(&self) -> bool {
        matches!(self, Self::Live)
    }

    pub(crate) fn degrade(&mut self, reason: impl Into<String>) {
        if !matches!(self, Self::Halted { .. }) {
            let since_ms = match self {
                Self::Degraded { since_ms, .. } => *since_ms,
                _ => now_ms(),
            };
            *self = Self::Degraded {
                since_ms,
                reason: reason.into(),
            };
        }
    }

    pub(crate) fn halt(&mut self, reason: impl Into<String>) {
        *self = Self::Halted {
            reason: reason.into(),
        };
    }
}

/// Returns whether a disconnect barrier appears later in this already-drained
/// event sequence. Pre-barrier account data must be discarded because the
/// reconnect handler will rebuild a coherent snapshot.
pub(crate) fn has_disconnect_after(events: &[FeedEvent], index: usize) -> bool {
    events
        .iter()
        .skip(index.saturating_add(1))
        .any(|event| matches!(event, FeedEvent::Disconnected { .. }))
}

/// Attempts an internal HTTP snapshot rebuild when the local state is
/// degraded/uncertain (C1/C2/C3/C5), clearing `is_uncertain()` atomically
/// on success.
///
/// Recovery gate (partial recovery): the Clock sysvar's shard must be live
/// with the Clock subscription ACK-confirmed. Other shards may still be
/// restoring — the rebuild itself is a same-provider HTTP bundle installed
/// atomically after an epoch clear, and routes re-validate coherence at
/// quote time, so waiting for every shard merely freezes recovery behind
/// the slowest reconnect. `Live` is only re-entered when the Clock-shard
/// condition still holds after the rebuild.
pub(crate) fn try_recover_degraded(
    bot: &mut Bot,
    feed_state: &mut FeedState,
    consecutive_failures: &mut u32,
) -> bool {
    if !bot.feed.clock_shard_live() {
        return false;
    }
    if let FeedState::Degraded { since_ms, reason } = feed_state {
        if bot.max_data_loss_secs > 0
            && now_ms().saturating_sub(*since_ms) >= bot.max_data_loss_secs.saturating_mul(1_000)
        {
            error!(
                "data loss exceeded {}s while degraded ({reason}); rebuilding anyway",
                bot.max_data_loss_secs
            );
        }
    }
    *feed_state = FeedState::Rebuilding;
    // New epoch: pre-fault WS observations must not make the rebuilt
    // HTTP snapshot `bundle_live`-eligible. Keys re-enter the observed
    // set only via payloads applied after recovery.
    bot.sync_confirmed_live_keys();
    Metrics::inc(&bot.metrics.backpressure_rebuilds_total);
    match bot.rebuild_snapshot() {
        Ok(()) => {
            if bot.feed.clock_shard_live() {
                bot.store.set_live_feed_active(true);
                bot.mark_all_loops_dirty();
                *feed_state = FeedState::Live;
                *consecutive_failures = 0;
                info!("internal HTTP snapshot rebuild succeeded; feed state restored to Live");
            } else {
                // Coherent HTTP store installed, but the live watermark
                // cannot be re-established yet: stay degraded (quotes use
                // the slot-spread-checked bundle path, not bundle_live).
                bot.store.set_live_feed_active(false);
                feed_state
                    .degrade("rebuild succeeded but clock shard is not live; staying degraded");
                info!(
                    "internal HTTP snapshot rebuild succeeded; clock shard not live, staying degraded"
                );
            }
            false
        }
        Err(err) => {
            *consecutive_failures = (*consecutive_failures).saturating_add(1);
            feed_state.degrade(format!("internal rebuild failed: {err}"));
            warn!(
                error = %err,
                consecutive = *consecutive_failures,
                "degraded snapshot rebuild failed"
            );
            if *consecutive_failures >= bot.max_consecutive_failures {
                warn!("repeated degraded snapshot rebuild failures; cycle continues");
                return false;
            }
            false
        }
    }
}

/// Apply every account update in an ordered feed batch, then execute at most
/// one expensive engine cycle for the batch. Self-heals from backpressure and
/// uncertainty via internal HTTP rebuild rather than wedging until reconnect.
pub(crate) fn process_account_updates(
    bot: &mut Bot,
    updates: Vec<AccountUpdate>,
    blockhash_source: &dyn BlockhashSource,
    wallet: &Pubkey,
    feed_state: &mut FeedState,
    cycles: &mut u64,
    consecutive_failures: &mut u32,
) -> bool {
    if updates.is_empty() {
        return false;
    }
    if !bot.feed.is_healthy() {
        bot.store
            .mark_uncertain_external("WebSocket health flag is down during account batch");
        feed_state.degrade("WebSocket health flag down");
        return false;
    }
    if !feed_state.is_live() || bot.store.is_uncertain() {
        Metrics::inc(&bot.metrics.state_uncertain);
        feed_state.degrade("store uncertain before batch");
        if try_recover_degraded(bot, feed_state, consecutive_failures) {
            return true;
        }
        if !feed_state.is_live() {
            return false;
        }
    }

    let ingest_started = Instant::now();
    let now_ns = arb_types::now_unix_ns().0;
    for update in updates {
        let ws_lag = now_ns.saturating_sub(update.received_at_ns.0);
        Metrics::observe(
            &bot.metrics.ws_receive_latency,
            std::time::Duration::from_nanos(ws_lag),
        );
        if !bot.feed.is_healthy() {
            bot.store
                .mark_uncertain_external("WebSocket disconnected while applying account batch");
            feed_state.degrade("WebSocket disconnected mid-batch");
            return false;
        }

        if let Err(err) = bot.pipeline.publish(update) {
            // C1: Drain backlog, mark uncertain, trigger immediate internal HTTP rebuild
            // rather than leaving trading wedged until a WS reconnect!
            let drained = bot.pipeline.drain();
            debug!(
                dropped = drained.len(),
                "drained ingestion pipeline after backpressure"
            );
            bot.store
                .mark_uncertain_external(format!("ingestion pipeline backpressure: {err}"));
            Metrics::inc(&bot.metrics.state_uncertain);
            feed_state.degrade(format!("pipeline backpressure: {err}"));
            error!(
                error = %err,
                "ingestion pipeline backpressure triggered; rebuilding snapshot internally"
            );
            return try_recover_degraded(bot, feed_state, consecutive_failures);
        }
    }

    let mut changed = false;
    for update in bot.pipeline.drain() {
        if !bot.feed.is_healthy() {
            bot.store
                .mark_uncertain_external("WebSocket disconnected while applying account batch");
            feed_state.degrade("WebSocket disconnected during drain");
            return false;
        }

        if !bot.dedup.accept_identical(&update) {
            continue;
        }
        let update_pubkey = update.pubkey;
        let update_slot = update.slot;
        let update_owner = update.owner;
        let update_data = std::sync::Arc::clone(&update.data);
        let prev_slot = if let Some(existing) = bot.store.get(&update_pubkey) {
            if update_slot < existing.slot.0 && existing.provider.0.starts_with("http:") {
                // HTTP rebuild snapshot is newer than a lagging WS node notification;
                // drop the older WS packet instead of triggering an infinite rebuild loop.
                debug!(
                    pubkey = %update_pubkey,
                    http_slot = existing.slot.0,
                    ws_slot = update_slot,
                    "ignoring lagging WebSocket notification behind HTTP snapshot"
                );
                continue;
            }
            Some(existing.slot.0)
        } else {
            None
        };

        let state_started = Instant::now();
        if let Err(err) = bot.store.apply(update) {
            if matches!(
                err,
                ArbError::State(arb_errors::StateError::ForkDetected { .. })
            ) {
                let reason = format!("account fork detected: {err}");
                bot.store.mark_uncertain_external(reason.clone());
                feed_state.degrade(reason);
                warn!(error = %err, "deep slot regression; rebuilding tracked state");
                if try_recover_degraded(bot, feed_state, consecutive_failures) {
                    return true;
                }
                if feed_state.is_live() {
                    changed = true;
                    continue;
                }
                return false;
            }
            if is_fatal_state_error(&err) {
                let reason = format!("account feed state integrity failure: {err}");
                bot.store.mark_uncertain_external(reason.clone());
                feed_state.halt(reason);
                error!(error = %err, "account feed state became unsafe; cycle continues");
                return false;
            }
            warn!(
                pubkey = %update_pubkey,
                slot = update_slot,
                owner = %update_owner,
                source = "rpc_websocket",
                error = %err,
                "account update rejected"
            );
            continue;
        }
        Metrics::observe(&bot.metrics.state_update_latency, state_started.elapsed());
        bot.record_ws_account_update(update_pubkey, update_owner, &update_data);
        if prev_slot.is_none_or(|s| update_slot >= s) {
            bot.dirty_keys.insert(update_pubkey);
        }
        changed = true;
    }
    Metrics::observe(
        &bot.metrics.ingest_normalize_latency,
        ingest_started.elapsed(),
    );

    if !changed {
        return false;
    }

    // Account notifications from a multiplexed WS stream can precede the Clock
    // sysvar notification for that same slot by a few milliseconds. Wait briefly
    // so the route bundle can align to the Clock watermark within the configured
    // staleness bound without mixing account slots.
    let apply_catchup_update = |bot: &mut Bot, update: AccountUpdate| {
        if !bot.dedup.accept_identical(&update) {
            return;
        }
        let key = update.pubkey;
        let slot = update.slot;
        let owner = update.owner;
        let data = std::sync::Arc::clone(&update.data);
        if bot.store.apply(update).is_ok() {
            bot.record_ws_account_update(key, owner, &data);
            if bot.store.get(&key).is_none_or(|s| slot >= s.slot.0) {
                bot.dirty_keys.insert(key);
            }
        }
    };
    let catchup_deadline = Instant::now() + std::time::Duration::from_millis(80);
    while bot.feed.is_healthy()
        && !bot.store.is_uncertain()
        && bot
            .store
            .get(&solana_sdk::sysvar::clock::ID)
            .is_some_and(|clock_snap| clock_snap.slot.0 < bot.store.head_slot())
        && Instant::now() < catchup_deadline
    {
        match bot
            .feed
            .next_events(std::time::Duration::from_millis(15), 64)
        {
            Ok(extra_events) if !extra_events.is_empty() => {
                for extra in extra_events {
                    match extra {
                        FeedEvent::Slot { .. }
                        | FeedEvent::Connected { .. }
                        | FeedEvent::ProgramLogs { .. } => {}
                        FeedEvent::Disconnected { provider, reason } => {
                            let msg = format!("{provider} disconnected: {reason}");
                            bot.store.mark_uncertain_external(msg.clone());
                            feed_state.degrade(msg);
                            return try_recover_degraded(bot, feed_state, consecutive_failures);
                        }
                        FeedEvent::AccountBatch(batch) => {
                            for update in batch {
                                apply_catchup_update(bot, update);
                            }
                        }
                        FeedEvent::Account(update) => apply_catchup_update(bot, update),
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }

    *cycles = (*cycles).saturating_add(1);
    match bot.run_cycle(blockhash_source, wallet) {
        Ok(had_error) => record_cycle_outcome(
            bot,
            *cycles,
            had_error,
            consecutive_failures,
            bot.max_consecutive_failures,
        ),
        Err(err) => {
            error!(cycle = *cycles, error = %err, "WebSocket-batch engine cycle failed");
            false
        }
    }
}

pub(crate) fn record_cycle_outcome(
    bot: &Bot,
    cycle: u64,
    had_error: bool,
    consecutive_failures: &mut u32,
    max_consecutive_failures: u32,
) -> bool {
    let snapshot = bot.dashboard_snapshot(cycle);
    if let Ok(mut tg) = bot.telegram.lock() {
        tg.update_dashboard_snapshot(snapshot);
        tg.maybe_flush();
    }
    if had_error {
        *consecutive_failures += 1;
        warn!(
            cycle,
            consecutive = *consecutive_failures,
            "cycle completed with errors"
        );
        if *consecutive_failures >= max_consecutive_failures {
            error!("failure threshold reached; cycle continues");
        }
    } else {
        *consecutive_failures = 0;
        debug!(cycle, "cycle clean");
    }
    false
}

pub(crate) const WS_SHARD_SIZE: usize = 400;
const HARD_MAX_WS_SHARD_SIZE: usize = 2_000;
const DEFAULT_MAX_ACCOUNT_SUBS: usize = 1_024;
const HARD_MAX_ACCOUNT_SUBS: usize = 10_000;

fn clamp_ws_shard_size(value: Option<&str>) -> usize {
    value
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|size| *size > 0)
        .unwrap_or(WS_SHARD_SIZE)
        .clamp(1, HARD_MAX_WS_SHARD_SIZE)
}

fn clamp_account_subscription_limit(value: Option<&str>) -> usize {
    value
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_MAX_ACCOUNT_SUBS)
        .clamp(1, HARD_MAX_ACCOUNT_SUBS)
}

/// accountSubscribe burst size between pacing sleeps. Default 3 keeps the
/// burst at or below the provider's documented 10 requests/second budget
/// once ACK latency is included.
const DEFAULT_WS_SUBSCRIBE_BURST: usize = 3;
const HARD_MAX_WS_SUBSCRIBE_BURST: usize = 10;
const DEFAULT_WS_SUBSCRIBE_PACING_MS: u64 = 300;
const HARD_MAX_WS_SUBSCRIBE_PACING_MS: u64 = 5_000;

fn clamp_ws_subscribe_burst(value: Option<&str>) -> usize {
    value
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|burst| *burst > 0)
        .unwrap_or(DEFAULT_WS_SUBSCRIBE_BURST)
        .clamp(1, HARD_MAX_WS_SUBSCRIBE_BURST)
}

fn clamp_ws_subscribe_pacing_ms(value: Option<&str>) -> u64 {
    value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|pacing| *pacing > 0)
        .unwrap_or(DEFAULT_WS_SUBSCRIBE_PACING_MS)
        .clamp(1, HARD_MAX_WS_SUBSCRIBE_PACING_MS)
}

pub(crate) trait EventShard {
    fn next_events(
        &mut self,
        timeout: std::time::Duration,
        max_events: usize,
    ) -> ArbResult<Vec<FeedEvent>>;
}

impl EventShard for arb_ingestion::SolanaWebSocketProvider {
    fn next_events(
        &mut self,
        timeout: std::time::Duration,
        max_events: usize,
    ) -> ArbResult<Vec<FeedEvent>> {
        arb_ingestion::SolanaWebSocketProvider::next_events(self, timeout, max_events)
    }
}

const MAX_SHARD_WAIT_SLICE: std::time::Duration = std::time::Duration::from_millis(2);

fn drain_websocket_shards_round_robin<S: EventShard>(
    shards: &mut [S],
    cursor: &mut usize,
    timeout: std::time::Duration,
    out: &mut Vec<FeedEvent>,
    max_events: usize,
) -> ArbResult<()> {
    if shards.is_empty() || max_events <= out.len() {
        return Ok(());
    }
    let len = shards.len();
    let start = *cursor % len;

    // Pass 1: zero-wait sweep across all shards in round-robin order so ready
    // events on Shards 1..N are never delayed behind a quiet or busy Shard 0.
    for offset in 0..len {
        let remaining = max_events.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let idx = (start + offset) % len;
        match shards[idx].next_events(std::time::Duration::ZERO, remaining) {
            Ok(events) if !events.is_empty() => {
                out.extend(events);
                *cursor = (idx + 1) % len;
            }
            Ok(_) => {}
            Err(err) if out.is_empty() => return Err(err),
            Err(err) => {
                warn!(error = %err, shard = idx, "websocket shard read failed");
            }
        }
    }

    if !out.is_empty() || timeout.is_zero() {
        return Ok(());
    }

    // Pass 2: all shards were empty; poll in short bounded round-robin slices
    // until an event arrives or `timeout` elapses so Shards 1..N never stall
    // for up to `poll_ms` behind Shard 0.
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining_wait = deadline.saturating_duration_since(now);
        let slice = if len == 1 {
            remaining_wait
        } else {
            remaining_wait.min(MAX_SHARD_WAIT_SLICE)
        };
        let idx = *cursor % len;
        *cursor = (idx + 1) % len;
        let remaining_events = max_events.saturating_sub(out.len());
        if remaining_events == 0 {
            break;
        }
        match shards[idx].next_events(slice, remaining_events) {
            Ok(events) if !events.is_empty() => {
                out.extend(events);
                for offset in 0..len {
                    let rem = max_events.saturating_sub(out.len());
                    if rem == 0 {
                        break;
                    }
                    let other_idx = (idx + 1 + offset) % len;
                    if other_idx == idx {
                        continue;
                    }
                    match shards[other_idx].next_events(std::time::Duration::ZERO, rem) {
                        Ok(more) => out.extend(more),
                        Err(err) => {
                            warn!(error = %err, shard = other_idx, "websocket shard read failed");
                        }
                    }
                }
                break;
            }
            Ok(_) => {}
            Err(err) if out.is_empty() => return Err(err),
            Err(err) => {
                warn!(error = %err, shard = idx, "websocket shard read failed");
            }
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn drain_websocket_shards(
    shards: &mut [arb_ingestion::SolanaWebSocketProvider],
    timeout: std::time::Duration,
    out: &mut Vec<FeedEvent>,
    max_events: usize,
) -> ArbResult<()> {
    let mut cursor = 0usize;
    drain_websocket_shards_round_robin(shards, &mut cursor, timeout, out, max_events)
}

/// Pure fold of per-shard subscription lifecycle snapshots: saturating sums
/// for counters/gauges, minimum for last-notification age. Kept free of
/// provider types so aggregation semantics are unit-testable without live
/// sockets (shards have no test double).
pub(crate) fn aggregate_subscription_lifecycle(
    snapshots: &[SubscriptionLifecycleSnapshot],
) -> SubscriptionLifecycleSnapshot {
    let mut out = SubscriptionLifecycleSnapshot::default();
    for snapshot in snapshots {
        out.pending = out.pending.saturating_add(snapshot.pending);
        out.confirmed = out.confirmed.saturating_add(snapshot.confirmed);
        out.healthy_first_notification = out
            .healthy_first_notification
            .saturating_add(snapshot.healthy_first_notification);
        out.failed_cumulative = out
            .failed_cumulative
            .saturating_add(snapshot.failed_cumulative);
        out.timed_out_cumulative = out
            .timed_out_cumulative
            .saturating_add(snapshot.timed_out_cumulative);
        out.duplicate_requests_suppressed = out
            .duplicate_requests_suppressed
            .saturating_add(snapshot.duplicate_requests_suppressed);
        out.last_notification_age_ms = match (
            out.last_notification_age_ms,
            snapshot.last_notification_age_ms,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    out
}

fn last_available_shard(counts: &[usize], per_shard_limit: usize) -> Option<usize> {
    counts.iter().rposition(|count| *count < per_shard_limit)
}

/// WebSocket subscriptions split across connections so more than 50 pools
/// per venue do not share one `accountSubscribe` socket. This is the live
/// cycle transport. HTTP account reads stay on bootstrap and reconnect.
pub(crate) struct ShardedAccountFeed {
    shards: Vec<arb_ingestion::SolanaWebSocketProvider>,
    counts: Vec<usize>,
    endpoints: Vec<String>,
    capacity: usize,
    shard_size: usize,
    subscribed: BTreeSet<Pubkey>,
    shard_by_key: HashMap<Pubkey, usize>,
    max_account_subscriptions: usize,
    /// Optional wall-clock bound for subscription bursts (set from the
    /// process `--max-runtime-secs` budget). Checked between chunks so a
    /// long hydration burst cannot park the engine past its budget; the
    /// ingestion layer additionally bounds each acknowledgement wait.
    subscribe_deadline: Option<Instant>,
    commitment: solana_sdk::commitment_config::CommitmentConfig,
    next_shard_cursor: usize,
}

impl ShardedAccountFeed {
    pub(crate) fn connect_with_commitment(
        endpoints: Vec<String>,
        capacity: usize,
        commitment: solana_sdk::commitment_config::CommitmentConfig,
    ) -> ArbResult<Self> {
        let first = arb_ingestion::SolanaWebSocketProvider::connect_with_capacity_and_commitment(
            endpoints.clone(),
            capacity,
            commitment,
        )?;
        let shard_size = clamp_ws_shard_size(
            std::env::var("WS_SHARD_SIZE")
                .ok()
                .or_else(|| std::env::var("SCAN_WS_SHARD_SIZE").ok())
                .as_deref(),
        );
        Ok(Self {
            shards: vec![first],
            counts: vec![0],
            endpoints,
            capacity,
            shard_size,
            subscribed: BTreeSet::new(),
            shard_by_key: HashMap::new(),
            max_account_subscriptions: clamp_account_subscription_limit(
                std::env::var("WS_MAX_ACCOUNT_SUBS").ok().as_deref(),
            ),
            subscribe_deadline: None,
            commitment,
            next_shard_cursor: 0,
        })
    }

    pub(crate) fn with_subscribe_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.subscribe_deadline = deadline;
        self
    }

    pub(crate) fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        let mut batch_seen = BTreeSet::new();
        let fresh: Vec<Pubkey> = keys
            .iter()
            .copied()
            .filter(|key| !self.subscribed.contains(key) && batch_seen.insert(*key))
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        let projected = self.subscribed.len().saturating_add(fresh.len());
        if projected > self.max_account_subscriptions {
            warn!(
                currently_subscribed = self.subscribed.len(),
                requested = fresh.len(),
                maximum = self.max_account_subscriptions,
                "WebSocket account subscription limit reached; rejecting additional keys"
            );
            return Err(ArbError::Ingestion(
                arb_errors::IngestionError::Backpressure,
            ));
        }

        let subscribe_burst =
            clamp_ws_subscribe_burst(std::env::var("WS_SUBSCRIBE_BURST").ok().as_deref());
        let subscribe_pacing_ms =
            clamp_ws_subscribe_pacing_ms(std::env::var("WS_SUBSCRIBE_PACING_MS").ok().as_deref());
        let mut rest = fresh.as_slice();
        while !rest.is_empty() {
            if self
                .subscribe_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                // Routine budget deferral, not a fault: the caller
                // retries the remaining keys next cycle.
                info!(
                    remaining = rest.len(),
                    subscribed = self.subscribed.len(),
                    "WebSocket subscribe deadline reached; deferring remaining keys to a later cycle"
                );
                return Err(ArbError::Ingestion(
                    arb_errors::IngestionError::Backpressure,
                ));
            }
            let index = match last_available_shard(&self.counts, self.shard_size) {
                Some(index) => index,
                None => {
                    let shard = arb_ingestion::SolanaWebSocketProvider::connect_with_capacity_and_commitment(
                        self.endpoints.clone(),
                        self.capacity,
                        self.commitment,
                    )?;
                    self.shards.push(shard);
                    self.counts.push(0);
                    self.shards.len() - 1
                }
            };
            let room = self.shard_size.saturating_sub(self.counts[index]);
            // Keep accountSubscribe bursts at or below the provider's
            // documented 10 requests/second budget. The default burst of
            // 3 keys per 300ms (WS_SUBSCRIBE_BURST / WS_SUBSCRIBE_PACING_MS)
            // leaves room for ACK latency and avoids turning one delayed
            // acknowledgement into a failed 40-account shard.
            let take = rest.len().min(room.max(1)).min(subscribe_burst);
            let (chunk, tail) = rest.split_at(take);
            self.shards[index].subscribe(chunk)?;
            self.counts[index] += chunk.len();
            for key in chunk {
                self.subscribed.insert(*key);
                self.shard_by_key.insert(*key, index);
            }
            if !tail.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(subscribe_pacing_ms));
            }
            rest = tail;
        }
        Ok(())
    }

    pub(crate) fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        let mut by_shard = BTreeMap::<usize, Vec<Pubkey>>::new();
        for key in keys {
            if let Some(index) = self.shard_by_key.get(key).copied() {
                by_shard.entry(index).or_default().push(*key);
            }
        }

        for (index, shard_keys) in by_shard {
            self.shards[index].unsubscribe(&shard_keys)?;
            for key in &shard_keys {
                self.shard_by_key.remove(key);
                self.subscribed.remove(key);
            }
            self.counts[index] = self.counts[index].saturating_sub(shard_keys.len());
        }

        // Drop empty secondary sockets so released capacity also releases
        // idle slot-subscription connections. Keep shard zero for slot/log feed.
        let mut index = 1usize;
        while index < self.shards.len() {
            if self.counts[index] == 0 {
                self.shards.remove(index);
                self.counts.remove(index);
                for assigned_shard in self.shard_by_key.values_mut() {
                    if *assigned_shard > index {
                        *assigned_shard -= 1;
                    }
                }
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn account_subscription_count(&self) -> usize {
        self.subscribed.len()
    }

    pub(crate) fn is_subscribed(&self, key: &Pubkey) -> bool {
        self.subscribed.contains(key)
    }

    pub(crate) fn max_account_subscriptions(&self) -> usize {
        self.max_account_subscriptions
    }

    pub(crate) fn subscribe_logs(&mut self, programs: &[Pubkey]) -> ArbResult<()> {
        self.shards[0].subscribe_logs(programs)
    }

    pub(crate) fn is_healthy(&self) -> bool {
        self.shards.iter().all(|shard| shard.is_healthy())
    }

    /// Aggregated per-subscription lifecycle across shards (Pending /
    /// Confirmed / healthy-first-notification gauges plus cumulative
    /// Failed/TimedOut transitions). Companion to the scanner heartbeat's
    /// per-feed sums; bot consumers use it for recovery gating and logs.
    pub(crate) fn subscription_lifecycle_snapshot(&self) -> SubscriptionLifecycleSnapshot {
        let snapshots: Vec<SubscriptionLifecycleSnapshot> = self
            .shards
            .iter()
            .map(|shard| shard.subscription_lifecycle_snapshot())
            .collect();
        aggregate_subscription_lifecycle(&snapshots)
    }

    /// Total ACK-confirmed subscriptions across shards (gauge; zeroed on a
    /// shard's session teardown). Compare with `account_subscription_count`
    /// (intent) and the lifecycle snapshot's cumulative counters before
    /// diagnosing a zero.
    pub(crate) fn confirmed_subscription_count(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.confirmed_subscription_count())
            .sum()
    }

    /// Partial-recovery watermark condition: the shard owning the Clock
    /// sysvar subscription is healthy and the Clock subscription is
    /// ACK-confirmed on its current session. Other shards may still be
    /// restoring; HTTP recovery does not wait for them.
    pub(crate) fn clock_shard_live(&self) -> bool {
        let Some(&shard_index) = self.shard_by_key.get(&solana_sdk::sysvar::clock::ID) else {
            return false;
        };
        let Some(shard) = self.shards.get(shard_index) else {
            return false;
        };
        shard.is_healthy()
            && shard
                .confirmed_subscription_keys()
                .contains(&solana_sdk::sysvar::clock::ID)
    }

    pub(crate) fn describe(&self) -> String {
        format!(
            "sharded-websocket(shards={}, size={}, accounts={}/{})",
            self.shards.len(),
            self.shard_size,
            self.subscribed.len(),
            self.max_account_subscriptions
        )
    }

    pub(crate) fn next_events(
        &mut self,
        timeout: std::time::Duration,
        max_events: usize,
    ) -> ArbResult<Vec<FeedEvent>> {
        let mut out = Vec::new();
        drain_websocket_shards_round_robin(
            &mut self.shards,
            &mut self.next_shard_cursor,
            timeout,
            &mut out,
            max_events,
        )?;
        if !out.is_empty() && out.len() < max_events {
            drain_websocket_shards_round_robin(
                &mut self.shards,
                &mut self.next_shard_cursor,
                std::time::Duration::ZERO,
                &mut out,
                max_events,
            )?;
        }
        Ok(out)
    }

    #[cfg(test)]
    pub(crate) fn test_empty() -> Self {
        Self {
            shards: Vec::new(),
            counts: Vec::new(),
            endpoints: Vec::new(),
            capacity: 0,
            shard_size: WS_SHARD_SIZE,
            subscribed: BTreeSet::new(),
            shard_by_key: HashMap::new(),
            max_account_subscriptions: DEFAULT_MAX_ACCOUNT_SUBS,
            subscribe_deadline: None,
            commitment: solana_sdk::commitment_config::CommitmentConfig::confirmed(),
            next_shard_cursor: 0,
        }
    }
}

#[cfg(test)]
mod feed_batch_barrier_tests {
    use super::*;
    use arb_state::AccountStore;

    #[test]
    fn shard_selection_reuses_freed_capacity_before_allocating_another_socket() {
        assert_eq!(last_available_shard(&[100, 100, 17, 100], 100), Some(2));
        assert_eq!(last_available_shard(&[100, 100, 100], 100), None);
        assert_eq!(last_available_shard(&[], 100), None);
    }

    #[test]
    fn account_subscription_limit_uses_safe_default_and_hard_ceiling() {
        assert_eq!(clamp_account_subscription_limit(None), 1_024);
        assert_eq!(clamp_account_subscription_limit(Some("")), 1_024);
        assert_eq!(clamp_account_subscription_limit(Some("0")), 1_024);
        assert_eq!(clamp_account_subscription_limit(Some("512")), 512);
        assert_eq!(clamp_account_subscription_limit(Some("20000")), 10_000);
        assert_eq!(clamp_account_subscription_limit(Some("invalid")), 1_024);
    }

    #[test]
    fn subscription_lifecycle_aggregation_sums_and_takes_freshest_age() {
        let snapshots = [
            SubscriptionLifecycleSnapshot {
                pending: 3,
                confirmed: 10,
                healthy_first_notification: 90,
                failed_cumulative: 1,
                timed_out_cumulative: 2,
                duplicate_requests_suppressed: 4,
                last_notification_age_ms: Some(500),
                ..SubscriptionLifecycleSnapshot::default()
            },
            SubscriptionLifecycleSnapshot {
                pending: 0,
                confirmed: 5,
                healthy_first_notification: 95,
                failed_cumulative: 0,
                timed_out_cumulative: 7,
                duplicate_requests_suppressed: 1,
                last_notification_age_ms: Some(120),
                ..SubscriptionLifecycleSnapshot::default()
            },
            SubscriptionLifecycleSnapshot::default(),
        ];
        let aggregate = aggregate_subscription_lifecycle(&snapshots);
        assert_eq!(aggregate.pending, 3);
        assert_eq!(aggregate.confirmed, 15);
        assert_eq!(aggregate.healthy_first_notification, 185);
        assert_eq!(aggregate.failed_cumulative, 1);
        assert_eq!(aggregate.timed_out_cumulative, 9);
        assert_eq!(aggregate.duplicate_requests_suppressed, 5);
        assert_eq!(aggregate.last_notification_age_ms, Some(120));
        assert_eq!(
            aggregate_subscription_lifecycle(&[]),
            SubscriptionLifecycleSnapshot::default()
        );
    }

    #[test]
    fn ws_shard_size_defaults_to_400_and_clamps_within_safe_bounds() {
        assert_eq!(clamp_ws_shard_size(None), 400);
        assert_eq!(clamp_ws_shard_size(Some("0")), 400);
        assert_eq!(clamp_ws_shard_size(Some("320")), 320);
        assert_eq!(clamp_ws_shard_size(Some("9999")), 2_000);
        assert_eq!(clamp_ws_shard_size(Some("bad")), 400);
    }

    #[test]
    fn ws_subscribe_burst_and_pacing_default_and_clamp() {
        // Regression: pacing was hardcoded (3 per 300ms) and the documented
        // WS_SUBSCRIBE_PACING_MS setting had no effect on this feed.
        assert_eq!(clamp_ws_subscribe_burst(None), 3);
        assert_eq!(clamp_ws_subscribe_burst(Some("0")), 3);
        assert_eq!(clamp_ws_subscribe_burst(Some("5")), 5);
        assert_eq!(clamp_ws_subscribe_burst(Some("999")), 10);
        assert_eq!(clamp_ws_subscribe_burst(Some("bad")), 3);

        assert_eq!(clamp_ws_subscribe_pacing_ms(None), 300);
        assert_eq!(clamp_ws_subscribe_pacing_ms(Some("0")), 300);
        assert_eq!(clamp_ws_subscribe_pacing_ms(Some("450")), 450);
        assert_eq!(clamp_ws_subscribe_pacing_ms(Some("999999")), 5_000);
        assert_eq!(clamp_ws_subscribe_pacing_ms(Some("bad")), 300);
    }

    #[test]
    fn subscribe_deadline_in_the_past_defers_without_touching_shards() {
        let mut feed = ShardedAccountFeed::test_empty()
            .with_subscribe_deadline(Some(Instant::now() - std::time::Duration::from_secs(1)));
        let result = feed.subscribe(&[Pubkey::new_unique()]);
        assert!(
            matches!(
                result,
                Err(ArbError::Ingestion(
                    arb_errors::IngestionError::Backpressure
                ))
            ),
            "expected deadline backpressure, got {result:?}"
        );
        assert_eq!(feed.account_subscription_count(), 0);
    }

    #[test]
    fn queued_disconnect_invalidates_earlier_account_batches_only() {
        let events = vec![
            FeedEvent::AccountBatch(Vec::new()),
            FeedEvent::Disconnected {
                provider: "ws".into(),
                reason: "drop".into(),
            },
            FeedEvent::Connected {
                provider: "ws".into(),
            },
        ];
        assert!(has_disconnect_after(&events, 0));
        assert!(!has_disconnect_after(&events, 1));
        assert!(!has_disconnect_after(&events, 2));
    }

    #[test]
    fn feed_state_degrade_and_store_uncertain_recovery_transition() {
        let mut state = FeedState::Live;
        state.degrade("backpressure");
        assert!(!state.is_live());
        assert!(matches!(state, FeedState::Degraded { .. }));

        let store = AccountStore::new();
        store.mark_uncertain_external("backpressure");
        assert!(store.is_uncertain());
        store
            .replace_all(vec![AccountUpdate {
                pubkey: Pubkey::new_unique(),
                owner: Pubkey::new_unique(),
                data: std::sync::Arc::from([1u8; 4]),
                slot: 1,
                write_version: 1,
                provider: arb_types::ProviderId::new("test-http"),
                received_at_ns: arb_types::UnixTimestampNs(1),
            }])
            .unwrap();
        store.set_live_feed_active(true);
        assert!(!store.is_uncertain());
    }

    struct ChannelTestShard {
        rx: crossbeam_channel::Receiver<ArbResult<Vec<FeedEvent>>>,
    }

    impl EventShard for ChannelTestShard {
        fn next_events(
            &mut self,
            timeout: std::time::Duration,
            _max_events: usize,
        ) -> ArbResult<Vec<FeedEvent>> {
            let first = if timeout.is_zero() {
                match self.rx.try_recv() {
                    Ok(res) => res?,
                    Err(crossbeam_channel::TryRecvError::Empty) => return Ok(Vec::new()),
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        return Err(ArbError::Ingestion(
                            arb_errors::IngestionError::ChannelClosed,
                        ));
                    }
                }
            } else {
                match self.rx.recv_timeout(timeout) {
                    Ok(res) => res?,
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => return Ok(Vec::new()),
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        return Err(ArbError::Ingestion(
                            arb_errors::IngestionError::ChannelClosed,
                        ));
                    }
                }
            };
            Ok(first)
        }
    }

    #[test]
    fn drain_websocket_shards_does_not_stall_ready_shard_behind_quiet_shard_zero() {
        let (_tx0, rx0) = crossbeam_channel::bounded(8);
        let (tx1, rx1) = crossbeam_channel::bounded(8);
        tx1.send(Ok(vec![FeedEvent::Slot { slot: 77 }])).unwrap();

        let mut shards = vec![ChannelTestShard { rx: rx0 }, ChannelTestShard { rx: rx1 }];
        let mut out = Vec::new();
        let mut cursor = 0usize;
        let started = Instant::now();
        drain_websocket_shards_round_robin(
            &mut shards,
            &mut cursor,
            std::time::Duration::from_millis(500),
            &mut out,
            64,
        )
        .expect("drain succeeds");
        let elapsed = started.elapsed();

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], FeedEvent::Slot { slot: 77 }));
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "ready shard 1 stalled behind quiet shard 0 for {elapsed:?}"
        );
    }

    #[test]
    fn drain_websocket_shards_wakes_promptly_when_shard_two_emits_mid_wait() {
        let (_tx0, rx0) = crossbeam_channel::bounded(8);
        let (_tx1, rx1) = crossbeam_channel::bounded(8);
        let (tx2, rx2) = crossbeam_channel::bounded(8);

        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(12));
            tx2.send(Ok(vec![FeedEvent::Slot { slot: 88 }])).unwrap();
        });

        let mut shards = vec![
            ChannelTestShard { rx: rx0 },
            ChannelTestShard { rx: rx1 },
            ChannelTestShard { rx: rx2 },
        ];
        let mut out = Vec::new();
        let mut cursor = 0usize;
        let started = Instant::now();
        drain_websocket_shards_round_robin(
            &mut shards,
            &mut cursor,
            std::time::Duration::from_millis(500),
            &mut out,
            64,
        )
        .expect("drain succeeds");
        let elapsed = started.elapsed();
        sender.join().unwrap();

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], FeedEvent::Slot { slot: 88 }));
        assert!(
            elapsed < std::time::Duration::from_millis(150),
            "shard 2 wakeup stalled for {elapsed:?}"
        );
    }

    #[test]
    fn drain_websocket_shards_round_robin_prevents_shard_zero_starvation() {
        let (tx0, rx0) = crossbeam_channel::bounded(8);
        let (tx1, rx1) = crossbeam_channel::bounded(8);
        tx0.send(Ok(vec![FeedEvent::Slot { slot: 1 }])).unwrap();
        tx0.send(Ok(vec![FeedEvent::Slot { slot: 2 }])).unwrap();
        tx1.send(Ok(vec![FeedEvent::Slot { slot: 10 }])).unwrap();

        let mut shards = vec![ChannelTestShard { rx: rx0 }, ChannelTestShard { rx: rx1 }];
        let mut cursor = 0usize;

        let mut out1 = Vec::new();
        drain_websocket_shards_round_robin(
            &mut shards,
            &mut cursor,
            std::time::Duration::ZERO,
            &mut out1,
            1,
        )
        .unwrap();
        assert!(matches!(out1[0], FeedEvent::Slot { slot: 1 }));

        let mut out2 = Vec::new();
        drain_websocket_shards_round_robin(
            &mut shards,
            &mut cursor,
            std::time::Duration::ZERO,
            &mut out2,
            1,
        )
        .unwrap();
        assert!(
            matches!(out2[0], FeedEvent::Slot { slot: 10 }),
            "expected shard 1 on second round-robin drain, got {:?}",
            out2
        );
    }
}
