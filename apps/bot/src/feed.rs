//! WebSocket feed fan-in: ordered account-batch application with snapshot
//! recovery barriers, plus the shared fetch-round helpers and cycle-outcome
//! accounting.

use arb_errors::ArbResult;
use arb_executor::BlockhashSource;
use arb_ingestion::{AccountUpdate, FeedEvent};
use arb_provider::AccountFetcher;
use arb_state::AccountStore;
use arb_types::AccountSnapshot;
use solana_pubkey::Pubkey;
use tracing::{debug, error, warn};

use crate::bot::Bot;
use crate::util::is_fatal_state_error;

/// Returns whether a disconnect barrier appears later in this already-drained
/// event sequence. Pre-barrier account data must be discarded because the
/// reconnect handler will rebuild a coherent snapshot.
pub(crate) fn has_disconnect_after(events: &[FeedEvent], index: usize) -> bool {
    events
        .iter()
        .skip(index.saturating_add(1))
        .any(|event| matches!(event, FeedEvent::Disconnected { .. }))
}

/// Apply every account update in an ordered feed batch, then execute at most
/// one expensive engine cycle for the batch. Snapshot recovery remains a hard
/// barrier: a failed rebuild leaves the state uncertain and prevents quoting.
pub(crate) fn process_account_updates(
    bot: &mut Bot,
    updates: Vec<AccountUpdate>,
    blockhash_source: &dyn BlockhashSource,
    wallet: &Pubkey,
    has_current_snapshot: &mut bool,
    cycles: &mut u64,
    consecutive_failures: &mut u32,
) -> bool {
    if updates.is_empty() {
        return false;
    }
    if !bot.feed.is_healthy() {
        bot.store
            .mark_uncertain_external("WebSocket health flag is down during account batch");
        *has_current_snapshot = false;
        return false;
    }
    if !*has_current_snapshot || bot.store.is_uncertain() {
        return false;
    }

    for update in updates {
        if !bot.feed.is_healthy() {
            bot.store
                .mark_uncertain_external("WebSocket disconnected while applying account batch");
            *has_current_snapshot = false;
            return false;
        }

        if let Err(err) = bot.pipeline.publish(update) {
            bot.store
                .mark_uncertain_external(format!("ingestion pipeline backpressure: {err}"));
            *has_current_snapshot = false;
            error!(
                error = %err,
                "ingestion pipeline rejected an account update; state is uncertain"
            );
            return false;
        }
    }

    let mut changed = false;
    for update in bot.pipeline.drain() {
        if !bot.feed.is_healthy() {
            bot.store
                .mark_uncertain_external("WebSocket disconnected while applying account batch");
            *has_current_snapshot = false;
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
                *has_current_snapshot = false;
                warn!(reason = %reason, "account slot regression; rebuilding tracked state");

                match bot.rebuild_snapshot() {
                    Ok(()) => {
                        bot.store.set_live_feed_active(true);
                        *has_current_snapshot = true;
                        changed = true;
                        // The HTTP snapshot supersedes this regressed update.
                        continue;
                    }
                    Err(err) => {
                        *consecutive_failures = (*consecutive_failures).saturating_add(1);
                        error!(
                            error = %err,
                            consecutive = *consecutive_failures,
                            "account regression recovery failed; state remains uncertain"
                        );
                        if *consecutive_failures >= bot.max_consecutive_failures {
                            bot.kill_switch
                                .engage("repeated account regression recovery failures");
                            return true;
                        }
                        return false;
                    }
                }
            }
        }

        if let Err(err) = bot.store.apply(update) {
            if is_fatal_state_error(&err) {
                bot.kill_switch
                    .engage("account feed state integrity failure");
                error!(error = %err, "account feed state became unsafe");
                return true;
            }
            warn!(error = %err, "account update rejected");
            continue;
        }
        changed = true;
    }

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
                reason: "reconnect".into(),
            },
            FeedEvent::Connected {
                provider: "ws".into(),
            },
            FeedEvent::AccountBatch(Vec::new()),
        ];

        assert!(has_disconnect_after(&events, 0));
        assert!(!has_disconnect_after(&events, 1));
        assert!(!has_disconnect_after(&events, 2));
        assert!(!has_disconnect_after(&events, 3));
    }
}
