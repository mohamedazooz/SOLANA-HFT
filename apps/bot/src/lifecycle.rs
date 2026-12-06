//! Event-loop lifecycle: feed event draining, `FeedState` continuity recovery,
//! external kill-switch marker polling, disconnect barriers, and shutdown.

use arb_errors::ArbResult;
use arb_executor::metrics::Metrics;
use arb_ingestion::{DataFeedProvider, FeedEvent};
use tracing::{debug, error, info, warn};

use crate::feed::{
    has_disconnect_after, process_account_updates, record_cycle_outcome, try_recover_degraded,
    FeedState,
};
use crate::util::now_ms;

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

    let mut feed_state = FeedState::Live;
    let max_events_per_tick = bot.max_feed_events_per_tick;
    loop {
        if let Some(limit) = cycle_limit {
            if cycles >= limit {
                info!(cycles, "cycle limit reached; exiting");
                return Ok(0);
            }
        }
        if let Some(marker_path) = &bot.kill_switch_file {
            if bot.kill_switch.check_marker_file(marker_path) {
                error!(path = %marker_path.display(), reason = ?bot.kill_switch.reason(), "external kill switch marker detected; exiting");
                return Ok(1);
            }
        }
        if bot
            .kill_switch
            .maybe_auto_reset(now_ms(), bot.kill_switch_auto_reset_after_secs)
        {
            warn!("kill switch auto-reset elapsed; resuming operations");
        }
        if bot.kill_switch.is_engaged() {
            error!(reason = ?bot.kill_switch.reason(), "kill switch engaged; exiting");
            return Ok(1);
        }

        bot.poll_pending();

        if !feed_state.is_live()
            && bot.feed.is_healthy()
            && try_recover_degraded(&mut bot, &mut feed_state, &mut consecutive_failures)
        {
            return Ok(1);
        }

        let events = match bot.feed.next_events(bot.poll, max_events_per_tick) {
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
            if !bot.feed.is_healthy() && feed_state.is_live() {
                bot.store.mark_uncertain_external(
                    "WebSocket disconnected without a queued notification",
                );
                feed_state.degrade("WebSocket unhealthy during idle tick");
            }
            continue;
        }

        let disconnect_after: Vec<bool> = (0..events.len())
            .map(|index| has_disconnect_after(&events, index))
            .collect();

        for (index, event) in events.into_iter().enumerate() {
            match event {
                FeedEvent::Disconnected { provider, reason } => {
                    bot.store.mark_uncertain_external(format!(
                        "WebSocket disconnected from {provider}: {reason}"
                    ));
                    feed_state.degrade(format!("WebSocket disconnected from {provider}: {reason}"));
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
                        feed_state.degrade("reconnect superseded by disconnect");
                        continue;
                    }
                    if feed_state.is_live() {
                        debug!(provider = %provider, "WebSocket connection healthy");
                        continue;
                    }

                    info!(provider = %provider, "WebSocket reconnected; rebuilding tracked state");
                    if try_recover_degraded(&mut bot, &mut feed_state, &mut consecutive_failures) {
                        return Ok(1);
                    }
                    if !feed_state.is_live() {
                        continue;
                    }

                    if !bot.feed.is_healthy() {
                        bot.store.mark_uncertain_external(
                            "WebSocket disconnected during reconnect snapshot recovery",
                        );
                        feed_state.degrade("WebSocket dropped during rebuild");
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
                        feed_state.degrade("pre-disconnect update discarded");
                        continue;
                    }
                    if process_account_updates(
                        &mut bot,
                        vec![update],
                        &blockhash_source,
                        &wallet,
                        &mut feed_state,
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
                        feed_state.degrade("pre-disconnect batch discarded");
                        continue;
                    }
                    if process_account_updates(
                        &mut bot,
                        updates,
                        &blockhash_source,
                        &wallet,
                        &mut feed_state,
                        &mut cycles,
                        &mut consecutive_failures,
                    ) {
                        return Ok(1);
                    }
                }
                FeedEvent::Slot { slot } => {
                    bot.store.observe_slot(slot);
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
