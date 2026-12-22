//! WebSocket feed fan-in: explicit `FeedState` machine (`Live` / `Degraded` /
//! `Rebuilding` / `Halted`), self-healing HTTP snapshot rebuild on backpressure
//! or uncertainty (C1–C5), ordered account-batch application, and cycle outcome
//! accounting.

use arb_errors::{ArbError, ArbResult};
use arb_executor::metrics::Metrics;
use arb_executor::BlockhashSource;
use arb_ingestion::{
    normalize_yellowstone_update, AccountUpdate, DataFeedProvider, FeedEvent, StreamSourceKind,
    YellowstoneAccountNotice,
};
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

/// Attempts an internal HTTP snapshot rebuild when the feed is healthy and the
/// local state is degraded/uncertain (C1/C2/C3/C5), clearing `is_uncertain()`
/// atomically on success.
pub(crate) fn try_recover_degraded(
    bot: &mut Bot,
    feed_state: &mut FeedState,
    consecutive_failures: &mut u32,
) -> bool {
    if !bot.feed.is_healthy() {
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
    Metrics::inc(&bot.metrics.backpressure_rebuilds_total);
    match bot.rebuild_snapshot() {
        Ok(()) => {
            bot.store.set_live_feed_active(true);
            bot.mark_all_loops_dirty();
            *feed_state = FeedState::Live;
            *consecutive_failures = 0;
            info!("internal HTTP snapshot rebuild succeeded; feed state restored to Live");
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
            let _ = bot.pipeline.drain();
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
        let source = if update.provider.0.as_ref() == "yellowstone-grpc" {
            StreamSourceKind::YellowstoneGrpc
        } else {
            StreamSourceKind::RpcWebSocket
        };
        if bot.normalizer.ingest(source, update.clone()).is_none() {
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
                source = ?source,
                error = %err,
                "account update rejected"
            );
            continue;
        }
        Metrics::observe(&bot.metrics.state_update_latency, state_started.elapsed());
        if source == StreamSourceKind::RpcWebSocket {
            bot.record_ws_account_update(update_pubkey, update_owner, &update_data);
        }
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
    // so `AccountStore::bundle_live` sees `clock_slot == head_slot`.
    let apply_catchup_update = |bot: &mut Bot, update: AccountUpdate| {
        if !bot.dedup.accept_identical(&update) {
            return;
        }
        let source = if update.provider.0.as_ref() == "yellowstone-grpc" {
            StreamSourceKind::YellowstoneGrpc
        } else {
            StreamSourceKind::RpcWebSocket
        };
        if bot.normalizer.ingest(source, update.clone()).is_some() {
            let key = update.pubkey;
            let slot = update.slot;
            let owner = update.owner;
            let data = std::sync::Arc::clone(&update.data);
            if bot.store.apply(update).is_ok() {
                if source == StreamSourceKind::RpcWebSocket {
                    bot.record_ws_account_update(key, owner, &data);
                }
                if bot.store.get(&key).is_none_or(|s| slot >= s.slot.0) {
                    bot.dirty_keys.insert(key);
                }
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

/// gRPC account-event budget before WebSocket drain (ADR 0004 §3).
pub(crate) fn grpc_event_cap(max_events: usize, reserve_min: usize, reserve_bps: u32) -> usize {
    let from_bps = max_events
        .saturating_mul(reserve_bps as usize)
        .saturating_div(10_000);
    reserve_min.max(from_bps).min(max_events).max(1)
}

fn drain_grpc_nonblocking(
    grpc_rx: &crossbeam_channel::Receiver<AccountUpdate>,
    out: &mut Vec<FeedEvent>,
    max_events: usize,
    cap: usize,
) {
    while out.len() < max_events && out.len() < cap {
        match grpc_rx.try_recv() {
            Ok(update) => out.push(FeedEvent::Account(update)),
            Err(crossbeam_channel::TryRecvError::Empty) => break,
            Err(crossbeam_channel::TryRecvError::Disconnected) => break,
        }
    }
}

fn drain_websocket_shards(
    shards: &mut [arb_ingestion::SolanaWebSocketProvider],
    timeout: std::time::Duration,
    out: &mut Vec<FeedEvent>,
    max_events: usize,
) -> ArbResult<()> {
    for (index, shard) in shards.iter_mut().enumerate() {
        let remaining = max_events.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let wait = if index == 0 && out.is_empty() {
            timeout
        } else {
            std::time::Duration::ZERO
        };
        match shard.next_events(wait, remaining) {
            Ok(events) => out.extend(events),
            Err(err) if out.is_empty() => return Err(err),
            Err(err) => {
                warn!(error = %err, shard = index, "websocket shard read failed");
            }
        }
    }
    Ok(())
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
    grpc_updates: Option<crossbeam_channel::Receiver<AccountUpdate>>,
    grpc_event_reserve_min: usize,
    grpc_event_reserve_bps: u32,
}

#[allow(dead_code)]
pub(crate) fn ingest_grpc_notice(
    tx: &crossbeam_channel::Sender<AccountUpdate>,
    notice: YellowstoneAccountNotice,
) -> ArbResult<()> {
    tx.try_send(normalize_yellowstone_update(notice))
        .map_err(|_| ArbError::Ingestion(arb_errors::IngestionError::Backpressure))
}

impl ShardedAccountFeed {
    pub(crate) fn connect(endpoints: Vec<String>, capacity: usize) -> ArbResult<Self> {
        let first = arb_ingestion::SolanaWebSocketProvider::connect_with_capacity(
            endpoints.clone(),
            capacity,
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
            grpc_updates: None,
            grpc_event_reserve_min: 4,
            grpc_event_reserve_bps: 3_000,
        })
    }

    pub(crate) fn with_grpc_feed_budget(mut self, reserve_min: usize, reserve_bps: u32) -> Self {
        self.grpc_event_reserve_min = reserve_min;
        self.grpc_event_reserve_bps = reserve_bps;
        self
    }

    pub(crate) fn with_grpc_updates(
        mut self,
        receiver: crossbeam_channel::Receiver<AccountUpdate>,
    ) -> Self {
        self.grpc_updates = Some(receiver);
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

        let mut rest = fresh.as_slice();
        while !rest.is_empty() {
            let index = match last_available_shard(&self.counts, self.shard_size) {
                Some(index) => index,
                None => {
                    let shard = arb_ingestion::SolanaWebSocketProvider::connect_with_capacity(
                        self.endpoints.clone(),
                        self.capacity,
                    )?;
                    self.shards.push(shard);
                    self.counts.push(0);
                    self.shards.len() - 1
                }
            };
            let room = self.shard_size.saturating_sub(self.counts[index]);
            // Keep accountSubscribe burst rate under 10 req/s (Helius free/basic tier)
            // without forcing undersized 100-key shards that blow connection limits.
            let take = rest.len().min(room.max(1)).min(4);
            let (chunk, tail) = rest.split_at(take);
            self.shards[index].subscribe(chunk)?;
            self.counts[index] += chunk.len();
            for key in chunk {
                self.subscribed.insert(*key);
                self.shard_by_key.insert(*key, index);
            }
            if !tail.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(450));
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
        if let Some(grpc_rx) = &self.grpc_updates {
            let reserved = grpc_event_cap(
                max_events,
                self.grpc_event_reserve_min,
                self.grpc_event_reserve_bps,
            );
            drain_grpc_nonblocking(grpc_rx, &mut out, max_events, reserved);
        }
        drain_websocket_shards(&mut self.shards, timeout, &mut out, max_events)?;
        if let Some(grpc_rx) = &self.grpc_updates {
            drain_grpc_nonblocking(grpc_rx, &mut out, max_events, max_events);
        }
        if out.len() < max_events {
            drain_websocket_shards(
                &mut self.shards,
                std::time::Duration::ZERO,
                &mut out,
                max_events,
            )?;
        }
        Ok(out)
    }

    #[cfg(test)]
    pub(crate) fn test_with_grpc_only(
        receiver: crossbeam_channel::Receiver<AccountUpdate>,
    ) -> Self {
        Self {
            shards: Vec::new(),
            counts: Vec::new(),
            endpoints: Vec::new(),
            capacity: 0,
            shard_size: WS_SHARD_SIZE,
            subscribed: BTreeSet::new(),
            shard_by_key: HashMap::new(),
            max_account_subscriptions: DEFAULT_MAX_ACCOUNT_SUBS,
            grpc_updates: Some(receiver),
            grpc_event_reserve_min: 4,
            grpc_event_reserve_bps: 3_000,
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
    fn ws_shard_size_defaults_to_400_and_clamps_within_safe_bounds() {
        assert_eq!(clamp_ws_shard_size(None), 400);
        assert_eq!(clamp_ws_shard_size(Some("0")), 400);
        assert_eq!(clamp_ws_shard_size(Some("320")), 320);
        assert_eq!(clamp_ws_shard_size(Some("9999")), 2_000);
        assert_eq!(clamp_ws_shard_size(Some("bad")), 400);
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
    fn grpc_event_cap_matches_adr_defaults() {
        assert_eq!(super::grpc_event_cap(8, 4, 3_000), 4);
        assert_eq!(super::grpc_event_cap(1, 4, 3_000), 1);
        assert_eq!(super::grpc_event_cap(100, 4, 3_000), 30);
        assert_eq!(super::grpc_event_cap(16, 4, 3_000), 4);
    }

    #[test]
    fn next_events_drains_grpc_before_starving_reserved_budget() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut feed = ShardedAccountFeed::test_with_grpc_only(rx);
        let key = Pubkey::new_unique();
        for wv in 0..6u64 {
            tx.send(AccountUpdate {
                pubkey: key,
                owner: Pubkey::default(),
                data: std::sync::Arc::from([wv as u8; 4]),
                slot: 10,
                write_version: wv,
                provider: arb_types::ProviderId::new("yellowstone-grpc"),
                received_at_ns: arb_types::UnixTimestampNs(wv),
            })
            .unwrap();
        }
        let events = feed
            .next_events(std::time::Duration::ZERO, 4)
            .expect("grpc drain");
        assert_eq!(events.len(), 4);
        assert!(
            events
                .iter()
                .all(|event| matches!(event, FeedEvent::Account(_))),
            "reserved slice must come from gRPC channel"
        );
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
}
