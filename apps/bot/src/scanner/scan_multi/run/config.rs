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

pub(super) fn should_recover_account_store(
    watch_expired: bool,
    all_feeds_healthy: bool,
    feed_healthy: bool,
    store_uncertain: bool,
) -> bool {
    (all_feeds_healthy && (!feed_healthy || store_uncertain)) || (watch_expired && store_uncertain)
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
