//! Event-loop lifecycle: feed event draining, `FeedState` continuity recovery,
//! external kill-switch marker polling (manual stops latch until an operator
//! clears the marker file), disconnect barriers, and shutdown.

use arb_errors::ArbResult;
use arb_executor::metrics::Metrics;
use arb_ingestion::FeedEvent;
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
        _grpc_worker: _,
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

    // Hydrate initial confirmed state over HTTP RPC so quiet reserves and pools
    // are quote-ready from cycle 1 rather than waiting for on-chain writes.
    match bot.rebuild_snapshot() {
        Ok(()) => {
            bot.store.set_live_feed_active(true);
            bot.mark_all_loops_dirty();
            info!(
                accounts = bot.store.len(),
                "initial HTTP snapshot hydrated before cycle 1"
            );
        }
        Err(err) => {
            warn!(
                error = %err,
                "initial HTTP snapshot hydration failed; marking uncertain for recovery"
            );
            bot.store
                .mark_uncertain_external("initial HTTP snapshot hydration failed");
        }
    }
    let mut consecutive_failures: u32 = 0;
    let mut cycles: u64 = 1;
    // Verify the Jito tip-account allowlist before the first execution cycle.
    // bootstrap backdates the refresh timer so this performs an immediate getTipAccounts call;
    // the normal poll_pending path continues the configured periodic refresh afterward.
    bot.refresh_and_verify_jito_tip_accounts();
    let initial_had_error = match bot.run_cycle(&blockhash_source, &wallet) {
        Ok(had_error) => had_error,
        Err(err) => {
            error!(error = %err, "initial bootstrap failed; continuing on the websocket cycle");
            true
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
            let was_engaged = bot.kill_switch.is_engaged();
            if bot.kill_switch.check_marker_file(marker_path) {
                if !was_engaged {
                    if let Ok(tg) = bot.telegram.lock() {
                        tg.notify_system_event(
                            "تفعيل Kill Switch",
                            &format!(
                                "تم رصد ملف الإيقاف: {} ({:?})",
                                marker_path.display(),
                                bot.kill_switch.reason()
                            ),
                        );
                    }
                }
                error!(path = %marker_path.display(), reason = ?bot.kill_switch.reason(), "external kill switch marker detected; manual stop latched until the marker file is cleared");
            }
        }
        if bot
            .kill_switch
            .maybe_auto_reset(now_ms(), bot.kill_switch_auto_reset_after_secs)
        {
            warn!("kill switch auto-reset elapsed; resuming operations");
        }

        bot.poll_pending();

        if (!feed_state.is_live() || bot.store.is_uncertain()) && bot.feed.is_healthy() {
            if feed_state.is_live() {
                feed_state.degrade("account store became uncertain during engine cycle");
            }
            if try_recover_degraded(&mut bot, &mut feed_state, &mut consecutive_failures) {
                return Ok(1);
            }
        }

        let events = match bot.feed.next_events(bot.poll, max_events_per_tick) {
            Ok(events) => events,
            Err(err) => {
                bot.store
                    .mark_uncertain_external(format!("feed event channel failed: {err}"));
                error!(error = %err, "feed event channel failed; continuing");
                continue;
            }
        };

        if events.is_empty() {
            let snapshot = bot.dashboard_snapshot(cycles);
            if let Ok(mut tg) = bot.telegram.lock() {
                tg.update_dashboard_snapshot(snapshot);
                tg.maybe_flush();
            }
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
                    if let Ok(tg) = bot.telegram.lock() {
                        tg.notify_system_event(
                            "انقطاع البث الحي (WebSocket)",
                            &format!("Provider: {provider} | Reason: {reason}"),
                        );
                    }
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
                    match bot.run_cycle(&blockhash_source, &wallet) {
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
                            error!(cycle = cycles, error = %err, "post-reconnect cycle failed; continuing");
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
