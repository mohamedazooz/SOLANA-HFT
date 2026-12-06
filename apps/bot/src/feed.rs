//! WebSocket feed fan-in: explicit `FeedState` machine (`Live` / `Degraded` /
//! `Rebuilding` / `Halted`), self-healing HTTP snapshot rebuild on backpressure
//! or uncertainty (C1–C5), ordered account-batch application, and cycle outcome
//! accounting.

use arb_errors::ArbResult;
use arb_executor::metrics::Metrics;
use arb_executor::BlockhashSource;
use arb_ingestion::{AccountUpdate, FeedEvent};
use arb_provider::AccountFetcher;
use arb_state::AccountStore;
use arb_types::AccountSnapshot;
use solana_pubkey::Pubkey;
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
            let msg = format!(
                "data loss exceeded {}s while degraded ({reason})",
                bot.max_data_loss_secs
            );
            *feed_state = FeedState::Halted {
                reason: msg.clone(),
            };
            bot.kill_switch.engage(&msg);
            error!("{msg}");
            return true;
        }
    }
    *feed_state = FeedState::Rebuilding;
    Metrics::inc(&bot.metrics.backpressure_rebuilds_total);
    match bot.rebuild_snapshot() {
        Ok(()) => {
            bot.store.set_live_feed_active(true);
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
                bot.kill_switch
                    .engage("repeated degraded snapshot rebuild failures");
                *feed_state = FeedState::Halted {
                    reason: "repeated degraded snapshot rebuild failures".into(),
                };
                return true;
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
    for update in updates {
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

        if let Some(existing) = bot.store.get(&update.pubkey) {
            if update.slot < existing.slot.0 {
                let reason = format!(
                    "account {} regressed from slot {} to {}",
                    update.pubkey, existing.slot.0, update.slot
                );
                bot.store.mark_uncertain_external(reason.clone());
                feed_state.degrade(reason.clone());
                warn!(reason = %reason, "account slot regression; rebuilding tracked state");

                if try_recover_degraded(bot, feed_state, consecutive_failures) {
                    return true;
                }
                if feed_state.is_live() {
                    changed = true;
                    continue;
                }
                return false;
            }
        }

        if let Err(err) = bot.store.apply(update) {
            if is_fatal_state_error(&err) {
                bot.kill_switch
                    .engage("account feed state integrity failure");
                *feed_state = FeedState::Halted {
                    reason: format!("account feed state integrity failure: {err}"),
                };
                error!(error = %err, "account feed state became unsafe");
                return true;
            }
            warn!(error = %err, "account update rejected");
            continue;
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

    let refresh_accounts = bot.account_refresh_due();
    *cycles = (*cycles).saturating_add(1);
    match bot.run_cycle(blockhash_source, wallet, refresh_accounts) {
        Ok(had_error) => record_cycle_outcome(
            bot,
            *cycles,
            had_error,
            consecutive_failures,
            bot.max_consecutive_failures,
        ),
        Err(err) => {
            bot.kill_switch
                .engage("WebSocket-batch engine cycle failed");
            *feed_state = FeedState::Halted {
                reason: format!("cycle failed: {err}"),
            };
            error!(cycle = *cycles, error = %err, "WebSocket-batch engine cycle failed");
            true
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
    if had_error {
        *consecutive_failures += 1;
        warn!(
            cycle,
            consecutive = *consecutive_failures,
            "cycle completed with errors"
        );
        if *consecutive_failures >= max_consecutive_failures {
            bot.kill_switch
                .engage("repeated consecutive cycle failures");
            error!("failure threshold reached; kill switch engaged");
            return true;
        }
    } else {
        *consecutive_failures = 0;
        debug!(cycle, "cycle clean");
    }
    false
}

/// Applies one fetch round into the store with a monotonic write version.
/// Returns the set of requested keys the provider did not return.
pub(crate) fn apply_fetch_round(
    fetcher: &dyn AccountFetcher,
    store: &AccountStore,
    keys: &[Pubkey],
    write_version: u64,
) -> ArbResult<Vec<Pubkey>> {
    let snapshots = fetcher.fetch_accounts(keys)?;
    apply_snapshots_round(snapshots, store, keys, write_version)
}

pub(crate) fn apply_snapshots_round(
    snapshots: Vec<AccountSnapshot>,
    store: &AccountStore,
    keys: &[Pubkey],
    write_version: u64,
) -> ArbResult<Vec<Pubkey>> {
    let returned: Vec<Pubkey> = snapshots.iter().map(|s| s.pubkey).collect();
    for snapshot in snapshots {
        store.apply(AccountUpdate {
            pubkey: snapshot.pubkey,
            owner: snapshot.owner,
            data: snapshot.data,
            slot: snapshot.slot.0,
            write_version,
            provider: snapshot.provider,
            received_at_ns: snapshot.received_at_ns,
        })?;
    }
    Ok(keys
        .iter()
        .filter(|key| !returned.contains(key))
        .copied()
        .collect())
}

#[cfg(test)]
mod feed_batch_barrier_tests {
    use super::*;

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
}
