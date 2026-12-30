//! Event-loop lifecycle: feed event draining, `FeedState` continuity recovery,
//! external kill-switch marker polling (manual stops latch until an operator
//! clears the marker file), disconnect barriers, and shutdown.

use arb_errors::ArbResult;
use arb_executor::metrics::Metrics;
use arb_ingestion::FeedEvent;
use tracing::{debug, error, info, warn};

use crate::bot::Bot;
use crate::feed::{
    has_disconnect_after, process_account_updates, record_cycle_outcome, try_recover_degraded,
    FeedState,
};
use crate::live_submit::LIVE_SUBMIT_CONFIRM_WAIT;
use crate::util::now_ms;

/// Whether the configured `--max-cycles` budget has been consumed.
/// `cycles` counts completed cycles (the initial bootstrap cycle is 1).
/// This must be checked before *every* cycle, including cycles triggered
/// by individual events inside one feed tick: previously it was only
/// checked at the outer tick boundary, so a batch containing several
/// account events ran one cycle per event and overshot the limit
/// (RUN14: `--max-cycles 4` exited reporting `cycles=5`).
pub(crate) fn cycle_limit_reached(limit: Option<u64>, cycles: u64) -> bool {
    limit.is_some_and(|limit| cycles >= limit)
}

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

    // Bound subscription bursts by the same max-runtime budget the loop
    // checks between cycles, so hydration cannot park the engine for
    // minutes inside subscribe calls after the budget has elapsed.
    bot.feed = bot.feed.with_subscribe_deadline(
        bot.max_runtime
            .and_then(|limit| bot.search_started_at.checked_add(limit)),
    );
    // Initial subscriptions must survive transient provider connect/ACK
    // failures: the feed worker already reconnects internally, so retry
    // here with bounded backoff instead of exiting on the first failure.
    // Every failed attempt is logged at INFO with its cause (never
    // silent); exhausting the patience window or the runtime budget is
    // a fatal startup error carrying the last failure as its cause.
    let subscribe_started = std::time::Instant::now();
    let mut backoff = std::time::Duration::from_millis(500);
    let mut attempt = 0u32;
    loop {
        match bot.feed.subscribe(&bot.tracked_keys) {
            Ok(()) => break,
            Err(err) => {
                attempt += 1;
                let elapsed = subscribe_started.elapsed();
                let budget_exceeded = bot
                    .max_runtime
                    .is_some_and(|limit| bot.search_started_at.elapsed() >= limit);
                if budget_exceeded || elapsed >= std::time::Duration::from_secs(120) {
                    return Err(err);
                }
                info!(
                    attempt,
                    error = %err,
                    backoff_ms = backoff.as_millis() as u64,
                    elapsed_secs = elapsed.as_secs(),
                    "initial WebSocket subscription attempt failed; retrying"
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(std::time::Duration::from_secs(15));
            }
        }
    }
    bot.sync_confirmed_live_keys();
    info!(
        accounts = bot.tracked_keys.len(),
        websocket = %bot.feed.describe(),
        "live account subscriptions installed"
    );
    let enable_program_logs = std::env::var("WS_ENABLE_PROGRAM_LOGS")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
    if enable_program_logs {
        if let Err(err) = bot.feed.subscribe_logs(&feed_programs) {
            warn!(
                error = %err,
                programs = feed_programs.len(),
                "live program log telemetry unavailable; continuing with account subscriptions"
            );
        } else {
            info!(
                programs = feed_programs.len(),
                "live program log telemetry subscriptions installed"
            );
        }
    } else {
        info!(
            programs = feed_programs.len(),
            "program log telemetry disabled (set WS_ENABLE_PROGRAM_LOGS=1 to enable); keeping Shard 0 clear for account subscriptions"
        );
    }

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
    // the background ReconciliationWorker continues the configured periodic refresh afterward.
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
    if bot.bounded_run_should_exit() {
        bot.sync_reconciliations();
        bot.log_ws_tick_summary();
        return Ok(0);
    }
    if cycle_limit_reached(cycle_limit, cycles) {
        bot.sync_reconciliations();
        bot.log_ws_tick_summary();
        info!(cycles, "cycle limit reached; exiting");
        return Ok(0);
    }

    let mut feed_state = FeedState::Live;
    let max_events_per_tick = bot.max_feed_events_per_tick;
    loop {
        if cycle_limit_reached(cycle_limit, cycles) {
            bot.sync_reconciliations();
            bot.log_ws_tick_summary();
            info!(cycles, "cycle limit reached; exiting");
            return Ok(0);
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
        if bot.bounded_run_should_exit() {
            bot.log_ws_tick_summary();
            return Ok(0);
        }

        if (!feed_state.is_live() || bot.store.is_uncertain()) && bot.feed.clock_shard_live() {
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
            // Each Account/AccountBatch/Connected event below can run a
            // full engine cycle (incrementing `cycles`). Enforce the
            // budget before every such cycle, not just at tick start.
            if cycle_limit_reached(cycle_limit, cycles) {
                bot.log_ws_tick_summary();
                info!(cycles, "cycle limit reached; exiting");
                return Ok(0);
            }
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
                    if disconnect_after[index] || !bot.feed.clock_shard_live() {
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

                    if !bot.feed.clock_shard_live() {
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
                    // slotSubscribe reports the processed head. Account
                    // subscriptions use confirmed commitment, so this value
                    // must not advance the confirmed AccountStore watermark.
                    debug!(slot, "WebSocket processed-slot heartbeat");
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

impl Bot {
    /// Exit after the live-submit budget settles, or when the search window ends
    /// with no submission. Confirmation wait outranks the runtime cap so a
    /// signature already sent is polled before the process stops.
    pub(crate) fn bounded_run_should_exit(&mut self) -> bool {
        if self.live_submit_budget.is_exhausted() {
            self.poll_pending();
            if self.pending.is_empty() {
                info!(
                    used = self.live_submit_budget.used(),
                    "live submit budget exhausted and pending submissions settled; exiting"
                );
                return true;
            }
            let marked = *self
                .budget_exhausted_at
                .get_or_insert_with(std::time::Instant::now);
            if marked.elapsed() >= LIVE_SUBMIT_CONFIRM_WAIT {
                warn!(
                    pending = self.pending.len(),
                    wait_secs = LIVE_SUBMIT_CONFIRM_WAIT.as_secs(),
                    "live submit confirmation wait elapsed; exiting with status still pending"
                );
                return true;
            }
            return false;
        }
        if let Some(limit) = self.max_runtime {
            if self.search_started_at.elapsed() >= limit {
                info!(
                    limit_secs = limit.as_secs(),
                    "max runtime reached before a live submit; exiting"
                );
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod cycle_limit_tests {
    use super::cycle_limit_reached;

    #[test]
    fn max_cycles_budget_is_not_overshot() {
        // RUN14 regression: `--max-cycles 4` reported cycles=5 because the
        // check ran only at tick boundaries while one tick could run
        // several event-driven cycles. The predicate itself must be
        // exact at the boundary the in-loop check now uses.
        assert!(!cycle_limit_reached(None, u64::MAX));
        assert!(!cycle_limit_reached(Some(4), 0));
        assert!(!cycle_limit_reached(Some(4), 1));
        assert!(!cycle_limit_reached(Some(4), 3));
        assert!(cycle_limit_reached(Some(4), 4));
        assert!(cycle_limit_reached(Some(4), 5));
        assert!(cycle_limit_reached(Some(1), 1));
        assert!(!cycle_limit_reached(Some(1), 0));
    }
}
