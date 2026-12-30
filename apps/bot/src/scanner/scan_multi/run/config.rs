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

/// Effective slot head across WS shards: the max head among shards whose
/// feed is currently healthy. A dead shard's frozen head never drags the
/// global head down, and a healthy shard keeps advancing it on its own.
/// Shards with no healthy feed contribute nothing (head 0 = unknown).
pub(crate) fn effective_head_slot(shard_heads: &[u64], shard_healthy: &[bool]) -> u64 {
    shard_heads
        .iter()
        .zip(shard_healthy.iter())
        .filter(|(_, healthy)| **healthy)
        .map(|(head, _)| *head)
        .max()
        .unwrap_or(0)
}

/// What one shard's disconnect must do to the shared account store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisconnectScope {
    /// At least one other shard is healthy: degrade only. The live
    /// WS-fed bundle path is disabled (quotes fall back to fresh
    /// same-provider/same-slot HTTP snapshots per route), but the store
    /// is NOT marked uncertain, so healthy routes keep quoting.
    DegradeToHttp,
    /// No healthy shard remains: fail closed exactly as before.
    MarkUncertain,
}

pub(crate) fn disconnect_scope(total_feeds: usize, healthy_feeds_after: usize) -> DisconnectScope {
    if total_feeds > 1 && healthy_feeds_after > 0 {
        DisconnectScope::DegradeToHttp
    } else {
        DisconnectScope::MarkUncertain
    }
}

/// Typed HTTP-watermark recovery failure classes (F-01). Counted, never
/// string soup: every recovery attempt lands in exactly one class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryFailureClass {
    TransportError,
    RateLimited429,
    Forbidden403,
    ProviderCooldown,
    SlotLag,
    ClockDecodeFailure,
    Timeout,
    NoAvailableProvider,
}

impl RecoveryFailureClass {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::TransportError => "transport_error",
            Self::RateLimited429 => "http_429",
            Self::Forbidden403 => "http_403",
            Self::ProviderCooldown => "provider_cooldown",
            Self::SlotLag => "slot_lag",
            Self::ClockDecodeFailure => "clock_decode_failure",
            Self::Timeout => "timeout",
            Self::NoAvailableProvider => "no_available_provider",
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Self::TransportError => 0,
            Self::RateLimited429 => 1,
            Self::Forbidden403 => 2,
            Self::ProviderCooldown => 3,
            Self::SlotLag => 4,
            Self::ClockDecodeFailure => 5,
            Self::Timeout => 6,
            Self::NoAvailableProvider => 7,
        }
    }
}

/// Classify one recovery-probe failure. `elapsed` beyond `timeout` is a
/// Timeout regardless of payload text; slot-lag and clock-decode markers
/// outrank generic transport text so counters stay meaningful.
pub(crate) fn classify_recovery_failure(
    error: &str,
    elapsed: Duration,
    timeout: Duration,
) -> RecoveryFailureClass {
    if elapsed >= timeout {
        return RecoveryFailureClass::Timeout;
    }
    let lower = error.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("too many requests") {
        RecoveryFailureClass::RateLimited429
    } else if lower.contains("403") || lower.contains("forbidden") {
        RecoveryFailureClass::Forbidden403
    } else if lower.contains("stale") || lower.contains("head lag") || lower.contains("lag") {
        RecoveryFailureClass::SlotLag
    } else if lower.contains("clock")
        || lower.contains("uncertain")
        || lower.contains("decode")
        || lower.contains("malformed")
    {
        RecoveryFailureClass::ClockDecodeFailure
    } else {
        RecoveryFailureClass::TransportError
    }
}

/// Collapse RPC error text to a single log-safe line (bounded length).
/// RPC `Display` embeds newlines, which previously split recovery log
/// lines mid-sentence and hid the failure class.
pub(crate) fn sanitize_recovery_error(error: &str) -> String {
    let single_line: String = error
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let collapsed = single_line.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(240).collect()
}

/// Env-gated client-side WS fault injection (Phase 3, default OFF):
/// `SCAN_FAULT_INJECT_SHARD` selects the shard index whose OWN provider
/// connection this scanner shuts down after `SCAN_FAULT_INJECT_AFTER_SECS`
/// (default 30s), restoring it after `SCAN_FAULT_INJECT_RESTORE_AFTER_SECS`
/// (default 30s) by reconnecting the same key set on a fresh provider.
/// Affects only this process's connection; no pathway exists when the
/// shard variable is unset/invalid or fewer than 2 shards exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FaultInjectionConfig {
    pub shard: usize,
    pub after_secs: u64,
    pub restore_after_secs: u64,
}

pub(crate) fn fault_injection_config_from(
    shard: Option<&str>,
    after_secs: Option<&str>,
    restore_after_secs: Option<&str>,
) -> Option<FaultInjectionConfig> {
    let shard = shard?.trim().parse::<usize>().ok()?;
    let parse_secs = |raw: Option<&str>, default: u64| -> u64 {
        raw.and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
            .clamp(1, 86_400)
    };
    Some(FaultInjectionConfig {
        shard,
        after_secs: parse_secs(after_secs, 30),
        restore_after_secs: parse_secs(restore_after_secs, 30),
    })
}

pub(crate) const RECOVERY_BACKOFF_BASE: Duration = Duration::from_secs(2);
pub(crate) const RECOVERY_BACKOFF_CAP: Duration = Duration::from_secs(30);

/// Bounded exponential backoff with jitter for watermark recovery:
/// `base * 2^attempt` capped at 30s, plus up to +25% jitter derived from
/// the caller-supplied per-mille value (0..=1000). Deterministic for a
/// given input so fault-injection tests can pin exact delays; distinct
/// attempts across shards/processes decorrelate via the jitter term.
pub(crate) fn recovery_backoff(attempt: u32, jitter_per_mille: u64) -> Duration {
    let shift = attempt.min(4);
    let scaled = RECOVERY_BACKOFF_BASE
        .as_millis()
        .saturating_mul(1u128 << shift);
    let capped = scaled.min(RECOVERY_BACKOFF_CAP.as_millis());
    let jitter = capped.saturating_mul(25) / 100;
    let jitter_part = jitter.saturating_mul(jitter_per_mille.min(1_000) as u128) / 1_000;
    Duration::from_millis(u64::try_from(capped.saturating_add(jitter_part)).unwrap_or(u64::MAX))
}

/// Recovery probe plan over providers flagged by ordinary quote-path
/// cooldown. Non-cooled providers are all probed (in order); cooled
/// providers get at most ONE bounded probe per recovery round (the
/// first, i.e. the configured primary) so a 1-account Clock read can
/// reopen the store even when every ordinary quote provider is cooled,
/// without turning recovery into a request storm. Returns
/// `(probe_indices, cooled_skipped_count)`.
pub(crate) fn recovery_probe_plan(cooled: &[bool]) -> (Vec<usize>, usize) {
    let mut probes = Vec::new();
    let mut first_cooled: Option<usize> = None;
    let mut cooled_skipped = 0usize;
    for (index, is_cooled) in cooled.iter().enumerate() {
        if *is_cooled {
            if first_cooled.is_none() {
                first_cooled = Some(index);
            } else {
                cooled_skipped = cooled_skipped.saturating_add(1);
            }
        } else {
            probes.push(index);
        }
    }
    if probes.is_empty() {
        if let Some(index) = first_cooled {
            probes.push(index);
        }
    }
    (probes, cooled_skipped)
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

    #[test]
    fn per_shard_heads_one_dead_shard_does_not_freeze_healthy_head() {
        // Fault injection: shard 0 dies at slot 100 while shard 1 advances.
        let heads = [100u64, 140];
        assert_eq!(effective_head_slot(&heads, &[false, true]), 140);
        assert_eq!(effective_head_slot(&heads, &[true, false]), 100);
        assert_eq!(effective_head_slot(&heads, &[false, false]), 0);
        assert_eq!(effective_head_slot(&[], &[]), 0);
        // Healthy shard keeps advancing the effective head on its own.
        let advanced = [100u64, 200];
        assert_eq!(effective_head_slot(&advanced, &[false, true]), 200);
    }

    #[test]
    fn disconnect_scope_degrades_only_when_a_healthy_shard_remains() {
        assert_eq!(disconnect_scope(2, 1), DisconnectScope::DegradeToHttp);
        assert_eq!(disconnect_scope(4, 3), DisconnectScope::DegradeToHttp);
        assert_eq!(disconnect_scope(2, 0), DisconnectScope::MarkUncertain);
        assert_eq!(disconnect_scope(1, 0), DisconnectScope::MarkUncertain);
        assert_eq!(disconnect_scope(1, 1), DisconnectScope::MarkUncertain);
        assert_eq!(disconnect_scope(0, 0), DisconnectScope::MarkUncertain);
    }

    #[test]
    fn recovery_failure_classes_are_typed_and_countable() {
        let fast = Duration::from_millis(10);
        let timeout = Duration::from_secs(4);
        assert_eq!(
            classify_recovery_failure("rpc error 429 too many requests", fast, timeout),
            RecoveryFailureClass::RateLimited429
        );
        assert_eq!(
            classify_recovery_failure("403 forbidden", fast, timeout),
            RecoveryFailureClass::Forbidden403
        );
        assert_eq!(
            classify_recovery_failure("error sending request", fast, timeout),
            RecoveryFailureClass::TransportError
        );
        assert_eq!(
            classify_recovery_failure("snapshot stale at slot lag", fast, timeout),
            RecoveryFailureClass::SlotLag
        );
        assert_eq!(
            classify_recovery_failure("clock watermark rejected: uncertain", fast, timeout),
            RecoveryFailureClass::ClockDecodeFailure
        );
        // Elapsed beyond the probe timeout wins over payload text.
        assert_eq!(
            classify_recovery_failure("429", Duration::from_secs(5), timeout),
            RecoveryFailureClass::Timeout
        );
        // All eight classes have distinct counter slots and labels.
        let classes = [
            RecoveryFailureClass::TransportError,
            RecoveryFailureClass::RateLimited429,
            RecoveryFailureClass::Forbidden403,
            RecoveryFailureClass::ProviderCooldown,
            RecoveryFailureClass::SlotLag,
            RecoveryFailureClass::ClockDecodeFailure,
            RecoveryFailureClass::Timeout,
            RecoveryFailureClass::NoAvailableProvider,
        ];
        let indices: std::collections::HashSet<usize> = classes.iter().map(|c| c.index()).collect();
        assert_eq!(indices.len(), 8);
        let labels: std::collections::HashSet<&str> = classes.iter().map(|c| c.as_str()).collect();
        assert_eq!(labels.len(), 8);
    }

    #[test]
    fn recovery_backoff_is_bounded_exponential_with_jitter() {
        assert_eq!(recovery_backoff(0, 0), Duration::from_secs(2));
        assert_eq!(recovery_backoff(1, 0), Duration::from_secs(4));
        assert_eq!(recovery_backoff(2, 0), Duration::from_secs(8));
        // Cap: never beyond 30s base + 25% jitter.
        let capped = recovery_backoff(31, 1_000);
        assert!(capped <= Duration::from_millis(37_500));
        assert!(capped >= Duration::from_secs(30));
        // Jitter is additive and bounded, and differs by seed.
        let no_jitter = recovery_backoff(2, 0);
        let full_jitter = recovery_backoff(2, 1_000);
        assert!(full_jitter > no_jitter);
        assert!(full_jitter <= no_jitter * 2);
        // Out-of-range jitter clamps instead of overflowing.
        assert_eq!(recovery_backoff(2, 999_999), full_jitter);
    }

    #[test]
    fn recovery_probe_plan_bypasses_cooldown_with_one_bounded_probe() {
        // All ordinary providers cooled: exactly one recovery probe.
        let (probes, skipped) = recovery_probe_plan(&[true, true, true]);
        assert_eq!(probes, vec![0]);
        assert_eq!(skipped, 2);
        // Healthy providers probed in order; cooled ones untouched.
        let (probes, skipped) = recovery_probe_plan(&[true, false, false]);
        assert_eq!(probes, vec![1, 2]);
        assert_eq!(skipped, 0);
        let (probes, skipped) = recovery_probe_plan(&[false, true, false]);
        assert_eq!(probes, vec![0, 2]);
        assert_eq!(skipped, 0);
        let (probes, skipped) = recovery_probe_plan(&[]);
        assert!(probes.is_empty());
        assert_eq!(skipped, 0);
    }

    #[test]
    fn fault_injection_scenario_dead_shard_cooldown_timeout_then_restore() {
        // Deterministic F-01 acceptance scenario over the pure helpers:
        // (1) shard 0's slotSubscribe dies; (2) shard 1 stays healthy and
        // its head keeps advancing; (3) every ordinary quote provider is
        // in cooldown; (4) the single bounded recovery probe times out;
        // (5) a healthy provider returns and recovery succeeds — while no
        // step ever qualifies an incomplete watermark (probe plan and
        // backoff stay bounded throughout).
        let mut heads = [500u64, 500];
        let healthy = [false, true]; // shard 0 dead after step 1
        assert_eq!(
            disconnect_scope(2, 1),
            DisconnectScope::DegradeToHttp,
            "one dead shard must not mark the global store uncertain"
        );
        heads[1] = 640; // healthy shard advances alone
        assert_eq!(effective_head_slot(&heads, &healthy), 640);

        // All providers cooled: recovery still gets exactly one probe.
        let (probes, skipped) = recovery_probe_plan(&[true, true, true]);
        assert_eq!(probes, vec![0]);
        assert_eq!(skipped, 2);

        // That probe times out: typed Timeout, bounded backoff scheduled.
        let class = classify_recovery_failure(
            "error sending request",
            Duration::from_secs(5),
            Duration::from_secs(4),
        );
        assert_eq!(class, RecoveryFailureClass::Timeout);
        let delay = recovery_backoff(0, 500);
        assert!(delay >= Duration::from_secs(2) && delay <= Duration::from_secs(3));

        // Provider restored: probe succeeds, backoff schedule resets, and
        // exact quoting resumes on the healthy shard's advancing head.
        heads[1] = 900;
        assert_eq!(effective_head_slot(&heads, &healthy), 900);
        assert_eq!(recovery_backoff(0, 0), Duration::from_secs(2));
    }

    #[test]
    fn fault_injection_config_defaults_off_and_clamps() {
        assert!(fault_injection_config_from(None, None, None).is_none());
        assert!(fault_injection_config_from(Some("bogus"), None, None).is_none());
        assert!(fault_injection_config_from(Some(""), None, None).is_none());
        let cfg = fault_injection_config_from(Some("1"), None, None).expect("shard 1 parses");
        assert_eq!(cfg.shard, 1);
        assert_eq!(cfg.after_secs, 30);
        assert_eq!(cfg.restore_after_secs, 30);
        let clamped =
            fault_injection_config_from(Some("0"), Some("0"), Some("99999999")).expect("parses");
        assert_eq!(clamped.after_secs, 1);
        assert_eq!(clamped.restore_after_secs, 86_400);
    }

    #[test]
    fn sanitize_recovery_error_is_single_line_and_bounded() {
        let dirty = "line one\nline two\r\n  provider #1  Clock fetch failed: x\ny";
        let clean = sanitize_recovery_error(dirty);
        assert!(!clean.contains('\n') && !clean.contains('\r'));
        assert!(clean.contains("line one line two"));
        let huge = "x".repeat(5_000);
        assert!(sanitize_recovery_error(&huge).len() <= 240);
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
