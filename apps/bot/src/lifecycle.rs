//! Event-loop lifecycle: feed event draining, disconnect barriers, cycle
//! accounting, and explicit shutdown behavior.

use arb_errors::ArbResult;
use arb_executor::metrics::Metrics;
use arb_ingestion::{DataFeedProvider, FeedEvent};
use tracing::{debug, error, info, warn};

use crate::feed::{has_disconnect_after, process_account_updates, record_cycle_outcome};

/// Maximum number of WebSocket notifications processed before one engine cycle.
const MAX_FEED_EVENTS_PER_TICK: usize = 256;

pub(crate) fn run(runtime: crate::bootstrap::Runtime) -> ArbResult<i32> {
    let crate::bootstrap::Runtime {
        mut bot,
        blockhash_source,
        wallet,
        feed_programs,
        cycle_limit,
    } = runtime;

    if cycle_limit == Some(0) {
        return Ok(0);
    }

    // Subscribe before the initial snapshot. accountSubscribe emits an initial
    // account value, while the HTTP snapshot closes the bootstrap race.
    bot.feed.subscribe(&bot.tracked_keys)?;
    info!(
        accounts = bot.tracked_keys.len(),
        websocket = %bot.feed.describe(),
        "live account subscriptions installed"
    );
    bot.feed.subscribe_logs(&feed_programs)?;
    info!(
        programs = feed_programs.len(),
        "live program log telemetry subscriptions installed"
    );

    // The feed is already connected and the base accounts are subscribed;
    // unchanged accounts remain valid as long as this health flag stays up.
    bot.store.set_live_feed_active(true);
    let mut consecutive_failures: u32 = 0;
    let mut cycles: u64 = 1;
    let initial_had_error = match bot.run_cycle(&blockhash_source, &wallet, true) {
        Ok(had_error) => had_error,
        Err(err) => {
            crate::util::engage_kill_switch(
                &bot.kill_switch,
                &bot.audit,
                "initial bootstrap cycle failed",
            );
            error!(error = %err, "initial bootstrap failed");
            return Ok(1);
        }
    };
    if record_cycle_outcome(
        &bot,
        cycles,
        initial_had_error,
        &mut consecutive_failures,
        bot.max_consecutive_failures,
    ) {
        return Ok(1);
    }
    if cycle_limit.is_some_and(|limit| cycles >= limit) {
        info!(cycles, "cycle limit reached; exiting");
        return Ok(0);
    }

    let mut has_current_snapshot = true;
    loop {
        if let Some(limit) = cycle_limit {
            if cycles >= limit {
                info!(cycles, "cycle limit reached; exiting");
                return Ok(0);
            }
        }
        if bot.kill_switch.is_engaged() {
            error!("kill switch engaged; exiting");
            return Ok(1);
        }

        bot.poll_pending();

        let events = match bot.feed.next_events(bot.poll, MAX_FEED_EVENTS_PER_TICK) {
            Ok(events) => events,
            Err(err) => {
                bot.store
                    .mark_uncertain_external(format!("feed event channel failed: {err}"));
                crate::util::engage_kill_switch(
                    &bot.kill_switch,
                    &bot.audit,
                    "WebSocket event channel failed",
                );
                error!(error = %err, "cannot safely continue without feed events");
                return Ok(1);
            }
        };

        if events.is_empty() {
            if !bot.feed.is_healthy() && has_current_snapshot {
                bot.store.mark_uncertain_external(
                    "WebSocket disconnected without a queued notification",
                );
                has_current_snapshot = false;
            }
            continue;
        }

        // A reconnect may already have happened by the time this queue is drained.
        // Never evaluate a pre-disconnect account batch just because the feed's
        // current health flag has returned to healthy; the following Connected
        // event will rebuild a coherent snapshot before quoting resumes.
        let disconnect_after: Vec<bool> = (0..events.len())
            .map(|index| has_disconnect_after(&events, index))
            .collect();

        for (index, event) in events.into_iter().enumerate() {
            match event {
                FeedEvent::Disconnected { provider, reason } => {
                    bot.store.mark_uncertain_external(format!(
                        "WebSocket disconnected from {provider}: {reason}"
                    ));
                    has_current_snapshot = false;
                    warn!(
                        provider = %provider,
                        reason = %reason,
                        "feed disconnected; trading paused until HTTP state rebuild completes"
                    );
                }
                FeedEvent::Connected { provider } => {
                    if disconnect_after[index] || !bot.feed.is_healthy() {
                        bot.store.mark_uncertain_external(
                            "ignoring reconnect event superseded by a later disconnect",
                        );
                        has_current_snapshot = false;
                        continue;
                    }
                    if has_current_snapshot {
                        debug!(provider = %provider, "WebSocket connection healthy");
                        continue;
                    }

                    info!(provider = %provider, "WebSocket reconnected; rebuilding tracked state");
                    match bot.rebuild_snapshot() {
                        Ok(()) => {
                            bot.store.set_live_feed_active(true);
                            has_current_snapshot = true;
                        }
                        Err(err) => {
                            bot.store.mark_uncertain_external(format!(
                                "HTTP state rebuild failed after WebSocket reconnect: {err}"
                            ));
                            consecutive_failures += 1;
                            error!(
                                provider = %provider,
                                error = %err,
                                consecutive = consecutive_failures,
                                "state rebuild failed; no quotes will be evaluated"
                            );
                            if consecutive_failures >= bot.max_consecutive_failures {
                                bot.kill_switch
                                    .engage("repeated WebSocket recovery failures");
                                return Ok(1);
                            }
                            continue;
                        }
                    }

                    if !bot.feed.is_healthy() {
                        bot.store.mark_uncertain_external(
                            "WebSocket disconnected during reconnect snapshot recovery",
                        );
                        has_current_snapshot = false;
                        continue;
                    }

                    cycles += 1;
                    match bot.run_cycle(&blockhash_source, &wallet, false) {
                        Ok(had_error) => {
                            if record_cycle_outcome(
                                &bot,
                                cycles,
                                had_error,
                                &mut consecutive_failures,
                                bot.max_consecutive_failures,
                            ) {
                                return Ok(1);
                            }
                        }
                        Err(err) => {
                            crate::util::engage_kill_switch(
                                &bot.kill_switch,
                                &bot.audit,
                                "post-reconnect engine cycle failed",
                            );
                            error!(cycle = cycles, error = %err, "post-reconnect cycle failed");
                            return Ok(1);
                        }
                    }
                }
                FeedEvent::Account(update) => {
                    if disconnect_after[index] {
                        bot.store.mark_uncertain_external(
                            "discarding account update queued before WebSocket disconnect",
                        );
                        has_current_snapshot = false;
                        continue;
                    }
                    if process_account_updates(
                        &mut bot,
                        vec![update],
                        &blockhash_source,
                        &wallet,
                        &mut has_current_snapshot,
                        &mut cycles,
                        &mut consecutive_failures,
                    ) {
                        return Ok(1);
                    }
                }
                FeedEvent::AccountBatch(updates) => {
                    if disconnect_after[index] {
                        bot.store.mark_uncertain_external(
                            "discarding account batch queued before WebSocket disconnect",
                        );
                        has_current_snapshot = false;
                        continue;
                    }
                    if process_account_updates(
                        &mut bot,
                        updates,
                        &blockhash_source,
                        &wallet,
                        &mut has_current_snapshot,
                        &mut cycles,
                        &mut consecutive_failures,
                    ) {
                        return Ok(1);
                    }
                }
                FeedEvent::Slot { slot } => {
                    debug!(slot, "WebSocket slot heartbeat");
                }
                FeedEvent::ProgramLogs {
                    program,
                    slot,
                    signature,
                    failed,
                } => {
                    Metrics::inc(&bot.metrics.program_log_events);
                    debug!(
                        program = %program,
                        slot,
                        signature = %signature,
                        failed,
                        "program log activity"
                    );
                }
            }
        }
    }
}
