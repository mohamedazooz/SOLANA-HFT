//! Scanner configuration parsing: WebSocket shard/subscription limits,
//! quote-queue capacity, drain timeouts, and related env toggles.

use super::super::*;

pub(super) fn targeted_mainnet_inventory_mode(
    cluster: &str,
    configured: Option<&str>,
) -> Result<bool, String> {
    match configured
        .unwrap_or("full")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "full" | "onchain" => Ok(false),
        "targeted" if cluster == "mainnet-beta" => Ok(true),
        "targeted" => Err("SCAN_INVENTORY_MODE=targeted is supported only on mainnet-beta".into()),
        other => Err(format!(
            "unsupported SCAN_INVENTORY_MODE={other}; use full or targeted"
        )),
    }
}

pub(super) const DEFAULT_WS_INITIAL_CONFIRM_WAIT_MS: u64 = 15_000;

pub(super) const MAX_WS_INITIAL_CONFIRM_WAIT_MS: u64 = 60_000;

pub(super) const WS_INITIAL_CONFIRM_POLL_INTERVAL: Duration = Duration::from_millis(200);

pub(super) fn parse_ws_initial_confirm_wait_ms(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .map(|ms| ms.min(MAX_WS_INITIAL_CONFIRM_WAIT_MS))
        .unwrap_or(DEFAULT_WS_INITIAL_CONFIRM_WAIT_MS)
}

pub(super) fn configured_ws_subscription_limit(
    configured: Option<&str>,
) -> Result<usize, std::num::ParseIntError> {
    configured
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().parse::<usize>())
        .transpose()
        .map(|value| value.unwrap_or(0))
}

pub(super) const DEFAULT_SCAN_WS_MAX_CONNECTIONS: usize = 32;

pub(super) const MAX_SCAN_WS_MAX_CONNECTIONS: usize = 128;

pub(super) fn configured_ws_connection_limit(configured: Option<&str>) -> Result<usize, String> {
    let parsed = match configured.filter(|value| !value.trim().is_empty()) {
        Some(value) => value
            .trim()
            .parse::<usize>()
            .map_err(|_| "SCAN_WS_MAX_CONNECTIONS must be an integer".to_string())?,
        None => DEFAULT_SCAN_WS_MAX_CONNECTIONS,
    };
    if !(1..=MAX_SCAN_WS_MAX_CONNECTIONS).contains(&parsed) {
        return Err(format!(
            "SCAN_WS_MAX_CONNECTIONS must be in 1..={MAX_SCAN_WS_MAX_CONNECTIONS}"
        ));
    }
    Ok(parsed)
}

pub(super) fn ws_connection_capacity_available(
    current_connections: usize,
    max_connections: usize,
) -> bool {
    current_connections < max_connections
}

pub(super) fn configured_ws_account_budget(
    configured: Option<&str>,
    shard_size: usize,
    max_connections: usize,
) -> usize {
    let requested = configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(320);
    requested.min(max_connections.saturating_mul(shard_size))
}

pub(super) fn ws_feed_set_is_healthy(feed_count: usize, all_feeds_healthy: bool) -> bool {
    // Iterator::all returns true for an empty iterator. An empty feed set is
    // degraded, never healthy; otherwise a failed WS setup can be mistaken for
    // a live feed and route refreshes silently stop.
    feed_count > 0 && all_feeds_healthy
}

pub(super) fn feed_set_ready_for_quote_drain(
    feed_count: usize,
    all_feeds_healthy: bool,
    all_subscriptions_confirmed: bool,
) -> bool {
    ws_feed_set_is_healthy(feed_count, all_feeds_healthy) && all_subscriptions_confirmed
}

/// HTTP watermark recovery is gated on actual need (store uncertainty)
/// alone. The recovery itself carries coherence: a same-provider Clock
/// snapshot with sysvar/context/snapshot slot consistency and a bounded
/// head lag, atomically replacing the whole store, after which the caller
/// clears the WS-observed epoch and each route re-validates its own
/// same-slot HTTP snapshot before quoting. Requiring every WS shard and
/// subscription to be healthy+confirmed first (the previous in-watch rule)
/// only froze recovery behind the slowest reconnect — ACKs are not
/// observations, so they never belonged in this gate. `live_feed_active`
/// (WS-fed views at quote time) stays all-shards-gated separately.
pub(super) fn should_recover_account_store(store_uncertain: bool) -> bool {
    store_uncertain
}

pub(super) fn final_drain_timeout_seconds_from_value(configured: Option<&str>) -> u64 {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(300)
        .clamp(30, 1_800)
}

pub(super) fn configured_final_drain_timeout_seconds() -> u64 {
    final_drain_timeout_seconds_from_value(
        std::env::var("SCAN_FINAL_DRAIN_TIMEOUT_SECONDS")
            .ok()
            .as_deref(),
    )
}

pub(super) fn configured_parallel_reeval_workers(configured: Option<&str>) -> usize {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8)
}

/// Bounded quote-job queue capacity. The previous `workers * 2` cap (4 jobs
/// at 2 workers) starved the pool: each exact quote takes seconds of RPC
/// I/O, so a 4-deep queue kept routes dirty again and capped the
/// whole scanner at a handful of jobs per watch window. The queue is
/// deliberately much deeper than the worker count so submission never
/// blocks on RPC latency; backpressure still applies at this bound.
pub(super) fn quote_queue_capacity_from_value(configured: Option<&str>) -> usize {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(128)
        .clamp(8, 4096)
}

pub(super) fn configured_quote_queue_capacity() -> usize {
    quote_queue_capacity_from_value(std::env::var("SCAN_QUOTE_QUEUE_CAPACITY").ok().as_deref())
}

/// Wall-clock TTL for a task waiting in the priority scheduler. A task that
/// waits longer than this is expired at dispatch (and re-dirtied) instead of
/// spending RPC quote cost on certainly-stale route state.
pub(super) fn quote_task_ttl_ms_from_value(configured: Option<&str>) -> u64 {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(30_000)
        .clamp(1_000, 600_000)
}

pub(super) fn configured_quote_task_ttl() -> Duration {
    Duration::from_millis(quote_task_ttl_ms_from_value(
        std::env::var("SCAN_QUOTE_TASK_TTL_MS").ok().as_deref(),
    ))
}

/// Per-DEX-family in-flight concurrency cap inside the scheduler. Default
/// equals the worker count so one venue cannot occupy every worker; `0`
/// also selects the worker-count default. Clamped to 1..=64.
pub(super) fn quote_max_inflight_per_dex_from_value(
    configured: Option<&str>,
    worker_count: usize,
) -> usize {
    let default = worker_count.clamp(1, 64);
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
        .clamp(1, 64)
}

/// Per-tick admission budget into the quote scheduler. Admission is bounded
/// by the scheduler capacity (memory) and dispatch fairness, not by the
/// worker count: the event loop ticks many times per second while exact
/// quotes take seconds, so capping admission at the worker count made
/// admission itself the bottleneck and starved the scheduler. Default 64,
/// clamped to 1..=64; SCAN_MAX_REEVALS_PER_TICK overrides.
pub(super) fn max_reevals_per_tick_from_value(configured: Option<&str>) -> usize {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(64)
        .clamp(1, 64)
}

/// In-flight watchdog: a dispatched quote with no result after this budget
/// is treated as stuck (worker panic cannot strand a route anymore, but a
/// wedged RPC call can); the route is re-dirtied and counted.
pub(super) fn quote_inflight_stall_ms_from_value(configured: Option<&str>) -> u64 {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(120_000)
        .clamp(10_000, 3_600_000)
}

/// Initial WS confirm wait must cover paced fan-out: one shard of N keys at
/// a conservative 4 subscribes/sec (slowest documented provider buckets are
/// clamped to >=1 rps in the feed; 4 rps is a middle estimate) plus the
/// configured floor, capped at the existing 60 s maximum.
pub(super) fn initial_confirm_wait_ms_for_keys(configured_ms: u64, shard_keys: usize) -> u64 {
    let fanout_ms = (shard_keys as u64).saturating_mul(250);
    configured_ms
        .max(fanout_ms)
        .min(MAX_WS_INITIAL_CONFIRM_WAIT_MS)
}

/// Diagnose the subscription state from intent, the instantaneous confirmed
/// gauge, cumulative acks/timeouts, and lifecycle first-notification health.
/// This is what distinguishes "ACKs are flowing but sampled mid-reconnect"
/// from a real ack-timeout loop; the raw gauge alone cannot.
pub(super) fn subscription_health_diagnosis(
    intent_keys: usize,
    confirmed_gauge: usize,
    cumulative_acks: u64,
    cumulative_timeouts: u64,
    healthy_first_notification: usize,
) -> &'static str {
    if intent_keys == 0 {
        return "no_subscription_intent";
    }
    if healthy_first_notification > 0 && confirmed_gauge == healthy_first_notification {
        return "healthy";
    }
    if confirmed_gauge == 0 && cumulative_acks > 0 {
        return "disconnected_or_reconnecting_at_sample";
    }
    if cumulative_acks == 0 && cumulative_timeouts > 0 {
        return "ack_timeout_loop_no_acks_observed";
    }
    if confirmed_gauge < intent_keys {
        return "awaiting_subscription_acks";
    }
    "healthy"
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)] // parser tests sit next to their parsers above
mod tests {
    use super::*;

    #[test]
    fn scheduler_config_parsers_clamp_and_default() {
        assert_eq!(quote_task_ttl_ms_from_value(None), 30_000);
        assert_eq!(quote_task_ttl_ms_from_value(Some("5")), 1_000);
        assert_eq!(quote_task_ttl_ms_from_value(Some("99999999")), 600_000);
        assert_eq!(quote_max_inflight_per_dex_from_value(None, 2), 2);
        assert_eq!(quote_max_inflight_per_dex_from_value(Some("0"), 4), 4);
        assert_eq!(quote_max_inflight_per_dex_from_value(Some("99"), 2), 64);
        assert_eq!(quote_inflight_stall_ms_from_value(None), 120_000);
        assert_eq!(quote_inflight_stall_ms_from_value(Some("1")), 10_000);
    }

    #[test]
    fn max_reevals_per_tick_defaults_to_scheduler_bound_not_workers() {
        // Admission must not collapse to the worker count (previously
        // min(env, workers) with a 1..=8 clamp starved the scheduler).
        assert_eq!(max_reevals_per_tick_from_value(None), 64);
        assert_eq!(max_reevals_per_tick_from_value(Some("")), 64);
        assert_eq!(max_reevals_per_tick_from_value(Some("bogus")), 64);
        assert_eq!(max_reevals_per_tick_from_value(Some("0")), 64);
        assert_eq!(max_reevals_per_tick_from_value(Some("4")), 4);
        assert_eq!(max_reevals_per_tick_from_value(Some("9999")), 64);
    }

    #[test]
    fn initial_confirm_wait_scales_with_shard_size() {
        // 400 keys at 250ms/key = 100s of fan-out budget, capped at 60s.
        assert_eq!(initial_confirm_wait_ms_for_keys(15_000, 400), 60_000);
        assert_eq!(initial_confirm_wait_ms_for_keys(15_000, 40), 15_000);
        assert_eq!(initial_confirm_wait_ms_for_keys(15_000, 0), 15_000);
    }

    #[test]
    fn subscription_diagnosis_distinguishes_gauge_zero_causes() {
        // ACKs happened earlier but the gauge is zero at sample time:
        // disconnect/reconnect, not an ack failure.
        assert_eq!(
            subscription_health_diagnosis(1050, 0, 1050, 0, 900),
            "disconnected_or_reconnecting_at_sample"
        );
        // No ack ever arrived and timeouts accumulated: real ack loop.
        assert_eq!(
            subscription_health_diagnosis(1050, 0, 0, 300, 0),
            "ack_timeout_loop_no_acks_observed"
        );
        assert_eq!(
            subscription_health_diagnosis(100, 100, 100, 0, 100),
            "healthy"
        );
        assert_eq!(
            subscription_health_diagnosis(0, 0, 0, 0, 0),
            "no_subscription_intent"
        );
    }
}

pub(super) fn is_ws_only_http_url(http_url: &str) -> bool {
    let without_scheme = http_url
        .strip_prefix("https://")
        .or_else(|| http_url.strip_prefix("http://"))
        .unwrap_or(http_url);
    let host_port = without_scheme.split(['/', '?']).next().unwrap_or("");
    let host = host_port
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host.starts_with("ws.") || host.starts_with("wss.")
}

pub(super) fn scanner_simulation_enabled() -> bool {
    std::env::var("SCAN_SIMULATE").ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}
