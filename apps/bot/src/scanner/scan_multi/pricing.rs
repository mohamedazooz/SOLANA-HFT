use std::cmp::Ordering;

use arb_kamino_klend::raw_units_per_lamport;

use super::*;

pub(super) fn swap_for_input(
    pair: arb_types::TokenPair,
    input_mint: Pubkey,
) -> Result<SwapForY, Box<dyn Error>> {
    if pair.x == input_mint {
        Ok(SwapForY::X_TO_Y)
    } else if pair.y == input_mint {
        Ok(SwapForY::Y_TO_X)
    } else {
        Err(format!(
            "input mint {input_mint} is not in pool ({}, {})",
            pair.x, pair.y
        )
        .into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PriorityFeeStatus {
    LiveObserved,
    FreshCachedObservation,
    StaleObservation,
    FallbackEstimate,
    ProviderUnavailable,
    InvalidSample,
    BudgetCapped,
    MissingWritableAccounts,
}

impl PriorityFeeStatus {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::LiveObserved => "live_observed",
            Self::FreshCachedObservation => "fresh_cached_observation",
            Self::StaleObservation => "stale_observation",
            Self::FallbackEstimate => "fallback_estimate",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::InvalidSample => "invalid_sample",
            Self::BudgetCapped => "budget_capped",
            Self::MissingWritableAccounts => "missing_writable_accounts",
        }
    }

    pub(super) const fn is_fresh_market_observation(self) -> bool {
        matches!(
            self,
            Self::LiveObserved | Self::FreshCachedObservation | Self::BudgetCapped
        )
    }

    pub(super) const fn eligible_for_conditional_sync(self) -> bool {
        matches!(
            self,
            Self::StaleObservation | Self::FallbackEstimate | Self::ProviderUnavailable
        )
    }
}

#[derive(Debug, Clone)]
pub(super) struct ExternalCostQuote {
    pub costs: ExternalCosts,
    pub costs_complete: bool,
    pub valuation_source: &'static str,
    pub base_fee_configured: bool,
    pub priority_fee_configured: bool,
    pub tip_configured: bool,
    pub conversion_complete: bool,
    pub priority_fee_source: String,
    pub priority_fee_status: PriorityFeeStatus,
    pub priority_fee_provider: Option<String>,
    pub priority_fee_observation_timestamp_ms: Option<u64>,
    pub priority_fee_observation_slot: Option<u64>,
    pub priority_fee_sample_age_ms: Option<u64>,
    pub priority_fee_raw_cu_price_micro_lamports: Option<u64>,
    pub priority_fee_budget_capped: bool,
    pub priority_fee_sample_count: usize,
    pub priority_fee_percentile_bps: u16,
    /// Which quantity the charged priority fee represents: the configured
    /// flat V1 fallback, a market sample converted to a V1 lamport total,
    /// or an explicit fixed override. Estimated (sample) and fallback
    /// charges are never conflated in reports.
    pub priority_fee_basis: &'static str,
    /// Immutable per-evaluation fee snapshot backing `costs` (same object
    /// family the optimizer reprices from and composition validates).
    pub fee_snapshot: arb_strategy::FeeSnapshot,
    // ATA rent is deliberately absent: account creation is wallet inventory
    // state (`arb_tx::AtaInventory`, bot `AtaInventoryManager`), never a
    // per-route trading cost. Missing ATAs are created at execution from
    // the inventory, funded from wallet SOL, and tracked as locked rent —
    // route profitability deducts none of it.
    pub jito_tip_source: &'static str,
    pub jito_tip_status: &'static str,
    pub jito_tip_applicable: bool,
    pub jito_tip_profit_bps: Option<u16>,
    pub max_tip_lamports: u64,
    pub min_jito_tip_lamports: u64,
    pub valuation_fallback_reason: Option<&'static str>,
}

/// Test-only snapshot builder for `ExternalCostQuote` literals.
#[cfg(test)]
pub(super) fn test_fee_snapshot(
    priority_fee_lamports: u64,
    jito_tip_lamports: u64,
) -> arb_strategy::FeeSnapshot {
    arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
        lamports_per_signature: 5_000,
        billed_signature_count: 1,
        priority_fee_lamports,
        jito_tip_lamports,
        bundle_enabled: true,
        compute_unit_limit: Some(1_400_000),
        priority_fee_source: "test".to_string(),
        jito_tip_source: "test".to_string(),
        observation_timestamp_ms: 0,
        fallback_flags: arb_strategy::FeeFallbackFlags::default(),
        base_fee_defaulted: false,
    })
    .expect("test fee snapshot must build")
}

impl ExternalCostQuote {
    pub fn incomplete_reasons(&self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if !self.base_fee_configured {
            reasons.push("base_fee_uses_code_default_not_explicit_config");
        }
        if !self.priority_fee_configured {
            reasons.push("priority_fee_not_explicitly_configured");
        }
        if !self.priority_fee_status.is_fresh_market_observation()
            || !priority_fee_sample_source_is_fresh(
                self.priority_fee_sample_count,
                &self.priority_fee_source,
            )
        {
            reasons.push("priority_fee_market_sample_missing_or_stale");
        }
        if !self.tip_configured {
            reasons.push("jito_tip_not_explicitly_configured");
        }
        if !self.conversion_complete {
            reasons.push("lamport_to_loan_mint_valuation_unavailable");
        }
        reasons
    }

    /// Phase 15 typed, attributable incomplete-cost reasons. Only flags a
    /// component as unavailable when the execution path actually uses it
    /// (e.g. Jito tip is never flagged when `jito_tip_applicable == false`).
    pub fn typed_incomplete_reasons(&self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if !self.base_fee_configured {
            reasons.push("base_fee_unavailable");
        }
        let fresh = self.priority_fee_status.is_fresh_market_observation()
            && priority_fee_sample_source_is_fresh(
                self.priority_fee_sample_count,
                &self.priority_fee_source,
            );
        if !fresh {
            let src = self.priority_fee_source.as_str();
            let reason = match self.priority_fee_status {
                PriorityFeeStatus::MissingWritableAccounts => "priority_fee_account_set_mismatch",
                PriorityFeeStatus::InvalidSample => {
                    if src.contains("over-128") {
                        "priority_fee_account_set_mismatch"
                    } else {
                        "priority_fee_invalid_response"
                    }
                }
                PriorityFeeStatus::StaleObservation => "priority_fee_cache_expired",
                PriorityFeeStatus::ProviderUnavailable => {
                    if src.contains("timeout") {
                        "priority_fee_provider_timeout"
                    } else {
                        "priority_fee_provider_error"
                    }
                }
                PriorityFeeStatus::FallbackEstimate => {
                    if src.contains("no-cache") {
                        "priority_fee_cache_miss"
                    } else if src.contains("stale") {
                        "priority_fee_cache_expired"
                    } else {
                        "priority_fee_cache_miss"
                    }
                }
                PriorityFeeStatus::LiveObserved
                | PriorityFeeStatus::FreshCachedObservation
                | PriorityFeeStatus::BudgetCapped => {
                    if src.contains("stale") {
                        "fee_snapshot_expired"
                    } else {
                        "priority_fee_cache_miss"
                    }
                }
            };
            reasons.push(reason);
        } else if !self.priority_fee_configured {
            reasons.push("priority_fee_cache_miss");
        }
        if self.jito_tip_applicable && !self.tip_configured {
            reasons.push("jito_tip_unavailable");
        }
        if !self.conversion_complete {
            reasons.push("valuation_unavailable");
        }
        reasons
    }
}

/// A fallback amount is useful for conservative ranking, but it is not a
/// fresh market observation. Only a non-empty, non-stale provider sample
/// makes priority-fee inputs complete enough to qualify a route for execution.
fn priority_fee_sample_source_is_fresh(sample_count: usize, source: &str) -> bool {
    sample_count > 0
        && !source.contains("stale")
        && !source.starts_with("configured-cap")
        && !source.contains("fallback")
        && !source.contains("no-cache")
}

/// Return the same effective profit floor used by the live engine. The
/// scanner-specific raw floor may tighten, but never weaken, the global floor.
pub(super) fn configured_minimum_profit_raw(
    loan_mint: Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<i128, Box<dyn Error>> {
    let read_raw_floor = |name: &str| -> Result<i128, Box<dyn Error>> {
        match std::env::var(name) {
            Ok(value) => {
                let parsed = value.parse::<i128>().map_err(|error| {
                    format!("{name} must be a non-negative integer raw amount: {error}")
                })?;
                if parsed < 0 || parsed > i128::from(u64::MAX) {
                    return Err(format!("{name} must be within 0..=u64::MAX").into());
                }
                Ok(parsed)
            }
            Err(std::env::VarError::NotPresent) => Ok(0),
            Err(error) => Err(error.into()),
        }
    };
    let read_lamport_floor = || -> Result<u64, Box<dyn Error>> {
        match std::env::var("MIN_NET_PROFIT_LAMPORTS") {
            Ok(value) => value.parse::<u64>().map_err(|error| {
                format!("MIN_NET_PROFIT_LAMPORTS must be a non-negative integer: {error}").into()
            }),
            Err(std::env::VarError::NotPresent) => Ok(0),
            Err(error) => Err(error.into()),
        }
    };

    let raw_floor =
        read_raw_floor("MIN_NET_PROFIT_RAW")?.max(read_raw_floor("SCAN_MIN_NET_PROFIT_RAW")?);
    let lamport_floor = read_lamport_floor()?;
    arb_strategy::effective_min_net_profit_raw(
        raw_floor,
        lamport_floor,
        &loan_mint,
        raw_per_lamport,
    )
    .map_err(Into::into)
}
/// Apply the two notional ceilings to one loan mint. Returns no cap when
/// a finite WSOL-equivalent ceiling cannot be valued conservatively.
/// Retained for tests of the (now unused in production) conversion helper.
#[cfg(test)]
fn effective_max_notional_raw(
    raw_cap: u64,
    lamports_cap: u64,
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<u64, Box<dyn Error>> {
    arb_config::cap_notional_raw(raw_cap, lamports_cap, raw_per_lamport).ok_or_else(|| {
        "normalized MAX_NOTIONAL_LAMPORTS requires a fresh, non-zero loan-mint valuation".into()
    })
}

/// Optional first-trade/shadow ceiling. The general strategy remains
/// unlimited by default (the operator previously removed strategic caps),
/// but an explicit SCAN_MAX_NOTIONAL_* value lets Mainnet shadow sizing match
/// the live engine's separately configured MAX_NOTIONAL_* risk ceiling.
fn parse_scan_notional_cap(value: Option<&str>, name: &str) -> Result<u64, Box<dyn Error>> {
    match value.map(str::trim) {
        None | Some("") => Ok(arb_config::UNLIMITED_CAP),
        Some(value) if value.eq_ignore_ascii_case("UNLIMITED") => Ok(arb_config::UNLIMITED_CAP),
        Some(value) => {
            let parsed = value.parse::<u64>().map_err(|error| {
                format!("{name} must be a positive integer or UNLIMITED: {error}")
            })?;
            if parsed == 0 {
                return Err(format!("{name} must be > 0 or UNLIMITED").into());
            }
            Ok(parsed)
        }
    }
}

fn scan_notional_cap_raw(
    raw_cap: Option<&str>,
    lamports_cap: Option<&str>,
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<u64, Box<dyn Error>> {
    let raw_cap = parse_scan_notional_cap(raw_cap, "SCAN_MAX_NOTIONAL_RAW")?;
    let lamports_cap = parse_scan_notional_cap(lamports_cap, "SCAN_MAX_NOTIONAL_LAMPORTS")?;
    if raw_cap == arb_config::UNLIMITED_CAP && lamports_cap == arb_config::UNLIMITED_CAP {
        return Ok(arb_config::UNLIMITED_CAP);
    }
    arb_config::cap_notional_raw(raw_cap, lamports_cap, raw_per_lamport).ok_or_else(|| {
        "finite SCAN_MAX_NOTIONAL_LAMPORTS requires a fresh, non-zero loan-mint valuation".into()
    })
}

/// Scanner borrow ceiling: unlimited unless the operator explicitly enables
/// the scanner-only first-trade cap. A finite WSOL-equivalent ceiling fails
/// closed when the current loan-mint valuation is unavailable.
pub(super) fn configured_max_notional_raw(
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<u64, Box<dyn Error>> {
    scan_notional_cap_raw(
        std::env::var("SCAN_MAX_NOTIONAL_RAW").ok().as_deref(),
        std::env::var("SCAN_MAX_NOTIONAL_LAMPORTS").ok().as_deref(),
        raw_per_lamport,
    )
}
fn env_bool(name: &str, default: bool) -> Result<bool, Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!("{name} must be true/false or 1/0").into()),
        },
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

fn optional_u16_env(name: &str) -> Result<Option<u16>, Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().parse::<u16>()?)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

const MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS: usize = 128;
const PRIORITY_FEE_SAMPLE_CACHE_CAPACITY: usize = 512;
const DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS: u64 = 5_000;
const DEFAULT_SCAN_PRIORITY_FEE_PERCENTILE_BPS: u64 = 9_000;
const PRIORITY_FEE_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const BOUNDED_SYNC_PRIORITY_FEE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(400);
const DEFAULT_PRIORITY_FEE_MAX_RPS: u64 = 4;
const MAX_CONCURRENT_PRIORITY_FEE_FETCHES: usize = 2;
/// Phase 6: the synchronous (gross-positive / probe) fee fetch gets its OWN
/// in-flight pool, separate from background warmer threads. Background
/// fetches may occupy their 2s budget holding the shared pool, which in
/// Phase 5 saturated every cold sync probe (`...-concurrency-saturated`,
/// 15/15 failed) before it could issue a single request. Sync fetches are
/// rare (only `gross_profit > 0` or explicit probes), so a dedicated pool
/// capped at 2 bounds total fee concurrency at 4 without starving either
/// path. This does not raise any timeout by default.
const MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES: usize = 2;
const STALE_CACHE_MAX_FACTOR: u32 = 12;

/// Bounded synchronous fee-fetch budget. Default unchanged from Phase 5
/// (400ms); `SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS` (clamped 100..=2000ms)
/// exists so operators can measure cold-probe behavior under a known
/// degraded provider RTT instead of hard-coding a larger value.
fn sync_priority_fee_timeout_from_value(configured: Option<&str>) -> std::time::Duration {
    let parsed = configured
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or_else(|| BOUNDED_SYNC_PRIORITY_FEE_TIMEOUT.as_millis() as u64);
    std::time::Duration::from_millis(parsed.clamp(100, 2_000))
}

fn configured_sync_priority_fee_timeout() -> std::time::Duration {
    sync_priority_fee_timeout_from_value(
        std::env::var("SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS")
            .ok()
            .as_deref(),
    )
}

/// Phase 6 provider-failure classes for fee endpoints. The Phase 5 code
/// collapsed every failure into one branch that cooled the provider down
/// for the full freshness `refresh` window (5-10s), whether the cause was
/// a transient timeout, an HTTP 429, or an HTTP 403 auth failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeeProviderFailure {
    RateLimited,
    Forbidden,
    InvalidSample,
    Transient,
}

fn classify_fee_provider_error_text(error: &str) -> FeeProviderFailure {
    let lower = error.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("too many requests") || lower.contains("rate limit")
    {
        FeeProviderFailure::RateLimited
    } else if lower.contains("403")
        || lower.contains("forbidden")
        || lower.contains("unauthorized")
        || lower.contains("access denied")
    {
        FeeProviderFailure::Forbidden
    } else if lower.contains("invalid prioritization") || lower.contains("invalid sample") {
        FeeProviderFailure::InvalidSample
    } else {
        FeeProviderFailure::Transient
    }
}

fn fee_provider_failure_from_http_status(status: u16) -> FeeProviderFailure {
    match status {
        429 => FeeProviderFailure::RateLimited,
        403 => FeeProviderFailure::Forbidden,
        _ => FeeProviderFailure::Transient,
    }
}

/// Bounded, class-differentiated provider cooldown (pure, unit-tested):
/// - `RateLimited`: at least `max(refresh, 5s)`, doubling per consecutive
///   failure (shift capped at 3), hard cap 60s;
/// - `Forbidden`: at least `max(refresh, 30s)`, hard cap 300s (auth/config
///   failures do not heal by retrying quickly);
/// - `Transient`: base `clamp(refresh, 100ms, 1s)` doubling per consecutive
///   failure, hard cap `clamp(refresh, 5s, 30s)` — one slow response no
///   longer cools a provider for the whole freshness window, while the
///   per-provider token bucket (4 rps) still bounds retry pressure;
/// - `InvalidSample`: zero (caller must not cool down on bad payloads).
fn fee_provider_cooldown_duration(
    class: FeeProviderFailure,
    consecutive_failures: u32,
    refresh: std::time::Duration,
) -> std::time::Duration {
    let streak_shift = consecutive_failures.saturating_sub(1).min(3);
    match class {
        FeeProviderFailure::RateLimited => {
            let base = refresh.max(Duration::from_secs(5));
            base.saturating_mul(1u32 << streak_shift)
                .min(Duration::from_secs(60))
        }
        FeeProviderFailure::Forbidden => refresh
            .max(Duration::from_secs(30))
            .min(Duration::from_secs(300)),
        FeeProviderFailure::Transient => {
            let base = refresh
                .max(Duration::from_millis(100))
                .min(Duration::from_secs(1));
            let cap = refresh
                .max(Duration::from_secs(5))
                .min(Duration::from_secs(30));
            base.saturating_mul(1u32 << streak_shift).min(cap)
        }
        FeeProviderFailure::InvalidSample => Duration::ZERO,
    }
}

/// One bounded retry is allowed only when the remaining budget comfortably
/// covers another attempt plus backoff (pure, unit-tested).
fn fee_should_retry_transient(remaining: std::time::Duration, already_retried: bool) -> bool {
    !already_retried && remaining > Duration::from_millis(150)
}

// Phase 6 independent fee telemetry (process-local counters, integer only).
static FEE_TELEMETRY_SYNC_ATTEMPTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_SYNC_LIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_SYNC_SATURATED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_BACKGROUND_SPAWNED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_BACKGROUND_NOT_STARTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_PROVIDER_RATE_LIMITED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_PROVIDER_FORBIDDEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_PROVIDER_TRANSIENT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_PROVIDER_COOLDOWN_SKIPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_TELEMETRY_HELIUS_RETRIES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_CACHE_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_CACHE_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_CACHE_EXPIRED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_PREWARM_ENQUEUED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_PREWARM_DEDUPLICATED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_PREWARM_SKIPPED_FRESH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_PREWARM_SKIPPED_INVALID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_PREWARM_COMPLETED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ORACLE_PREWARM_FAILED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_CREATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_QUEUED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_QUEUE_FULL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_EXPIRED_BEFORE_START: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_CANCELLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_COOLDOWN_DEFERRED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_PREWARM_CACHE_UPDATED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_DUE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_ENQUEUED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_COALESCED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_SKIPPED_FRESH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_EXPIRED_BEFORE_REFRESH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_COOLDOWN_SKIPPED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_BACKOFF_SKIPPED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_CONSECUTIVE_COOLDOWNS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_REFRESH_NEXT_ALLOWED_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_CACHE_FRESH_AT_EQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_CACHE_EXPIRED_AT_EQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_CACHE_MISS_AT_EQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FEE_ACTIVE_KEY_REGISTRATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static FEE_ACTIVE_ROUTE_KEYS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<Vec<Pubkey>>>,
> = std::sync::OnceLock::new();
const MAX_ACTIVE_REGISTERED_FEE_KEY_SETS: usize = 64;

/// Canonical sorted, deduplicated writable-account key builder used by both
/// Fee Oracle pre-warming/proactive refresh and exact-quote lookups so cache
/// keys always match identically.
pub(super) fn canonical_fee_writable_keys(
    pool_keys: &[Pubkey],
    flash_required_keys: &[Pubkey],
    loan_mint: Pubkey,
) -> Vec<Pubkey> {
    let mut keys = Vec::with_capacity(pool_keys.len() + flash_required_keys.len() + 1);
    keys.extend_from_slice(pool_keys);
    keys.extend_from_slice(flash_required_keys);
    keys.push(loan_mint);
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Register the exact writable-account key set queried by an exact quote so
/// proactive background refresh keeps *real* active route keys warm rather
/// than mismatched startup approximations. Non-blocking, bounded LRU-ish ring.
pub(super) fn register_active_route_fee_keys(keys: &[Pubkey]) {
    if keys.is_empty() || keys.len() > MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS {
        return;
    }
    let mut canonical = keys.to_vec();
    canonical.sort_unstable();
    canonical.dedup();
    let reg = FEE_ACTIVE_ROUTE_KEYS.get_or_init(Default::default);
    let mut guard = reg
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pos) = guard.iter().position(|existing| existing == &canonical) {
        if pos + 1 != guard.len() {
            if let Some(existing) = guard.remove(pos) {
                guard.push_back(existing);
            }
        }
        return;
    }
    if guard.len() >= MAX_ACTIVE_REGISTERED_FEE_KEY_SETS {
        guard.pop_front();
    }
    guard.push_back(canonical);
    fee_telemetry_add(&FEE_ACTIVE_KEY_REGISTRATIONS);
}

/// Return the most recently active canonical writable-account key sets (newest
/// first), bounded to `limit`.
pub(super) fn active_registered_fee_key_sets(limit: usize) -> Vec<Vec<Pubkey>> {
    let Some(reg) = FEE_ACTIVE_ROUTE_KEYS.get() else {
        return Vec::new();
    };
    let guard = reg
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.iter().rev().take(limit).cloned().collect()
}

fn active_registered_fee_key_set_count() -> usize {
    FEE_ACTIVE_ROUTE_KEYS
        .get()
        .map(|reg| {
            reg.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len()
        })
        .unwrap_or(0)
}

const DEFAULT_FEE_REFRESH_BEFORE_EXPIRY_MS: u64 = 1_500;
const DEFAULT_FEE_REFRESH_JITTER_MS: u64 = 250;
const DEFAULT_FEE_REFRESH_COOLDOWN_BACKOFF_BASE_MS: u64 = 3_000;
const DEFAULT_FEE_REFRESH_COOLDOWN_BACKOFF_MAX_MS: u64 = 30_000;
static FEE_PREWARM_QUEUE_WAIT_MS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<u64>>,
> = std::sync::OnceLock::new();
static FEE_PREWARM_PROVIDER_LATENCY_MS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<u64>>,
> = std::sync::OnceLock::new();

#[allow(dead_code)]
const DEFAULT_PRIORITY_FEE_PREWARM_MAX_ROUTES: usize = 16;
#[allow(dead_code)]
const HARD_CAP_PRIORITY_FEE_PREWARM_MAX_ROUTES: usize = 64;
const DEFAULT_FEE_PREWARM_QUEUE_CAP: usize = 32;
const HARD_CAP_FEE_PREWARM_QUEUE_CAP: usize = 128;
const DEFAULT_FEE_PREWARM_MAX_QUEUE_AGE: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_FEE_PREWARM_LATENCY_SAMPLES: usize = 256;

fn record_fee_prewarm_latency(
    slot: &'static std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<u64>>>,
    duration: std::time::Duration,
) {
    let ring = slot.get_or_init(Default::default);
    let mut guard = ring
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= MAX_FEE_PREWARM_LATENCY_SAMPLES {
        guard.pop_front();
    }
    guard.push_back(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
}

fn fee_prewarm_latency_pct(
    slot: &'static std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<u64>>>,
    pct: usize,
) -> Option<u64> {
    let mut samples: Vec<u64> = slot
        .get()?
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .copied()
        .collect();
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let idx = (samples.len() - 1).saturating_mul(pct) / 100;
    samples.get(idx).copied()
}

fn fee_prewarm_queue_depth() -> usize {
    global_fee_prewarm_scheduler()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queue
        .len()
}

fn fee_telemetry_add(counter: &std::sync::atomic::AtomicU64) {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Observable Phase 6 + Phase 15 fee-pipeline counters for probe/report JSON.
pub(super) fn priority_fee_telemetry_summary() -> Value {
    use std::sync::atomic::Ordering;
    let load = |counter: &std::sync::atomic::AtomicU64| counter.load(Ordering::Relaxed);
    serde_json::json!({
        "sync_attempts": load(&FEE_TELEMETRY_SYNC_ATTEMPTS),
        "sync_live_observed": load(&FEE_TELEMETRY_SYNC_LIVE),
        "sync_concurrency_saturated": load(&FEE_TELEMETRY_SYNC_SATURATED),
        "background_spawned": load(&FEE_TELEMETRY_BACKGROUND_SPAWNED),
        "background_not_started": load(&FEE_TELEMETRY_BACKGROUND_NOT_STARTED),
        "provider_rate_limited_failures": load(&FEE_TELEMETRY_PROVIDER_RATE_LIMITED),
        "provider_forbidden_failures": load(&FEE_TELEMETRY_PROVIDER_FORBIDDEN),
        "provider_transient_failures": load(&FEE_TELEMETRY_PROVIDER_TRANSIENT),
        "provider_cooldown_skips": load(&FEE_TELEMETRY_PROVIDER_COOLDOWN_SKIPS),
        "helius_bounded_retries": load(&FEE_TELEMETRY_HELIUS_RETRIES),
        "fee_oracle_cache_hits": load(&FEE_ORACLE_CACHE_HITS),
        "fee_oracle_cache_misses": load(&FEE_ORACLE_CACHE_MISSES),
        "fee_oracle_cache_expired": load(&FEE_ORACLE_CACHE_EXPIRED),
        "prewarm_enqueued": load(&FEE_ORACLE_PREWARM_ENQUEUED),
        "prewarm_deduplicated": load(&FEE_ORACLE_PREWARM_DEDUPLICATED),
        "prewarm_skipped_fresh": load(&FEE_ORACLE_PREWARM_SKIPPED_FRESH),
        "prewarm_skipped_invalid": load(&FEE_ORACLE_PREWARM_SKIPPED_INVALID),
        "prewarm_completed": load(&FEE_ORACLE_PREWARM_COMPLETED),
        "prewarm_failed": load(&FEE_ORACLE_PREWARM_FAILED),
        "fee_prewarm_created": load(&FEE_PREWARM_CREATED),
        "fee_prewarm_queued": load(&FEE_PREWARM_QUEUED),
        "fee_prewarm_deduplicated": load(&FEE_ORACLE_PREWARM_DEDUPLICATED),
        "fee_prewarm_started": load(&FEE_PREWARM_STARTED),
        "fee_prewarm_completed": load(&FEE_ORACLE_PREWARM_COMPLETED),
        "fee_prewarm_failed": load(&FEE_ORACLE_PREWARM_FAILED),
        "fee_prewarm_queue_full": load(&FEE_PREWARM_QUEUE_FULL),
        "fee_prewarm_expired_before_start": load(&FEE_PREWARM_EXPIRED_BEFORE_START),
        "fee_prewarm_cancelled": load(&FEE_PREWARM_CANCELLED),
        "fee_prewarm_cooldown_deferred": load(&FEE_PREWARM_COOLDOWN_DEFERRED),
        "fee_prewarm_cache_updated": load(&FEE_PREWARM_CACHE_UPDATED),
        "fee_prewarm_queue_depth": fee_prewarm_queue_depth(),
        "fee_prewarm_queue_wait_p50_ms": fee_prewarm_latency_pct(&FEE_PREWARM_QUEUE_WAIT_MS, 50),
        "fee_prewarm_queue_wait_p95_ms": fee_prewarm_latency_pct(&FEE_PREWARM_QUEUE_WAIT_MS, 95),
        "fee_prewarm_provider_latency_p50_ms": fee_prewarm_latency_pct(&FEE_PREWARM_PROVIDER_LATENCY_MS, 50),
        "fee_prewarm_provider_latency_p95_ms": fee_prewarm_latency_pct(&FEE_PREWARM_PROVIDER_LATENCY_MS, 95),
        "fee_refresh_due": load(&FEE_REFRESH_DUE),
        "fee_refresh_enqueued": load(&FEE_REFRESH_ENQUEUED),
        "fee_refresh_coalesced": load(&FEE_REFRESH_COALESCED),
        "fee_refresh_skipped_fresh": load(&FEE_REFRESH_SKIPPED_FRESH),
        "fee_refresh_expired_before_refresh": load(&FEE_REFRESH_EXPIRED_BEFORE_REFRESH),
        "fee_refresh_cooldown_skipped": load(&FEE_REFRESH_COOLDOWN_SKIPPED),
        "fee_refresh_backoff_skipped": load(&FEE_REFRESH_BACKOFF_SKIPPED),
        "fee_refresh_consecutive_cooldowns": load(&FEE_REFRESH_CONSECUTIVE_COOLDOWNS),
        "fee_cache_fresh_at_exact_quote": load(&FEE_CACHE_FRESH_AT_EQ),
        "fee_cache_expired_at_exact_quote": load(&FEE_CACHE_EXPIRED_AT_EQ),
        "fee_cache_miss_at_exact_quote": load(&FEE_CACHE_MISS_AT_EQ),
        "fee_active_key_registrations": load(&FEE_ACTIVE_KEY_REGISTRATIONS),
        "fee_active_registered_key_sets": active_registered_fee_key_set_count(),
        "sync_pool_max_concurrent": MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES,
        "background_pool_max_concurrent": MAX_CONCURRENT_PRIORITY_FEE_FETCHES,
        "sync_timeout_ms_default": BOUNDED_SYNC_PRIORITY_FEE_TIMEOUT.as_millis(),
        "sync_timeout_ms_configured": configured_sync_priority_fee_timeout().as_millis(),
    })
}

static SCAN_PRIORITY_FEE_PROVIDER_FAILURES: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, u32>>,
> = std::sync::OnceLock::new();

fn record_fee_provider_failure(provider: &str) -> u32 {
    let map = SCAN_PRIORITY_FEE_PROVIDER_FAILURES.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = guard.entry(provider.to_string()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

fn reset_fee_provider_failures(provider: &str) {
    if let Some(map) = SCAN_PRIORITY_FEE_PROVIDER_FAILURES.get() {
        if let Ok(mut guard) = map.lock() {
            guard.remove(provider);
        }
    }
}

/// Record a fee-provider failure, apply the class-differentiated bounded
/// cooldown, and count it in telemetry. `InvalidSample` never cools down.
fn apply_fee_provider_cooldown(
    provider: &str,
    class: FeeProviderFailure,
    refresh: std::time::Duration,
) {
    match class {
        FeeProviderFailure::RateLimited => fee_telemetry_add(&FEE_TELEMETRY_PROVIDER_RATE_LIMITED),
        FeeProviderFailure::Forbidden => fee_telemetry_add(&FEE_TELEMETRY_PROVIDER_FORBIDDEN),
        FeeProviderFailure::Transient => fee_telemetry_add(&FEE_TELEMETRY_PROVIDER_TRANSIENT),
        FeeProviderFailure::InvalidSample => {}
    }
    let consecutive = record_fee_provider_failure(provider);
    let cooldown = fee_provider_cooldown_duration(class, consecutive, refresh);
    if !cooldown.is_zero() {
        set_provider_cooldown(provider, std::time::Instant::now(), cooldown);
    }
}

#[derive(Clone)]
struct CachedPriorityFeeSamples {
    fetched_at: std::time::Instant,
    observation_timestamp_ms: u64,
    observation_slot: Option<u64>,
    provider_identity: Option<String>,
    samples: Vec<u64>,
    source: String,
}

#[derive(Debug, Clone)]
struct PriorityFeeSampleObservation {
    samples: Vec<u64>,
    source: String,
    status: PriorityFeeStatus,
    provider_identity: Option<String>,
    observation_timestamp_ms: Option<u64>,
    observation_slot: Option<u64>,
    sample_age_ms: Option<u64>,
}

type PriorityFeeSyncWaitSlot = std::sync::Arc<(
    std::sync::Mutex<Option<PriorityFeeSampleObservation>>,
    std::sync::Condvar,
)>;
type PriorityFeeSyncWaitMap = HashMap<Vec<Pubkey>, PriorityFeeSyncWaitSlot>;

static SCAN_PRIORITY_FEE_SYNC_WAITERS: std::sync::OnceLock<
    std::sync::Mutex<PriorityFeeSyncWaitMap>,
> = std::sync::OnceLock::new();

static SCAN_PRIORITY_FEE_SAMPLE_CACHE: std::sync::OnceLock<
    std::sync::Mutex<HashMap<Vec<Pubkey>, CachedPriorityFeeSamples>>,
> = std::sync::OnceLock::new();

static SCAN_PRIORITY_FEE_PROVIDER_COOLDOWNS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

struct PriorityFeeInFlightState {
    keys: HashSet<Vec<Pubkey>>,
}

static SCAN_PRIORITY_FEE_IN_FLIGHT: std::sync::OnceLock<
    std::sync::Arc<std::sync::Mutex<PriorityFeeInFlightState>>,
> = std::sync::OnceLock::new();

/// Phase 6 separate synchronous fee-fetch pool (see
/// `MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES`).
static SCAN_PRIORITY_FEE_SYNC_IN_FLIGHT: std::sync::OnceLock<
    std::sync::Arc<std::sync::Mutex<PriorityFeeInFlightState>>,
> = std::sync::OnceLock::new();

fn sync_priority_fee_in_flight(
) -> &'static std::sync::Arc<std::sync::Mutex<PriorityFeeInFlightState>> {
    SCAN_PRIORITY_FEE_SYNC_IN_FLIGHT.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        }))
    })
}

struct PriorityFeeTokenBucket {
    tokens_milli: u64,
    capacity_milli: u64,
    refill_per_sec_milli: u64,
    last_refill: std::time::Instant,
}

impl PriorityFeeTokenBucket {
    fn new(max_rps: u64, now: std::time::Instant) -> Self {
        let cap = max_rps.max(1).saturating_mul(1_000);
        Self {
            tokens_milli: cap,
            capacity_milli: cap,
            refill_per_sec_milli: cap,
            last_refill: now,
        }
    }

    fn try_acquire(&mut self, now: std::time::Instant) -> bool {
        let elapsed_ms = now.saturating_duration_since(self.last_refill).as_millis();
        if elapsed_ms > 0 {
            let added = u128::from(self.refill_per_sec_milli)
                .saturating_mul(elapsed_ms)
                .checked_div(1_000)
                .unwrap_or(0);
            let added_u64 = u64::try_from(added).unwrap_or(u64::MAX);
            self.tokens_milli = self
                .tokens_milli
                .saturating_add(added_u64)
                .min(self.capacity_milli);
            self.last_refill = now;
        }
        if self.tokens_milli >= 1_000 {
            self.tokens_milli -= 1_000;
            true
        } else {
            false
        }
    }
}

static SCAN_PRIORITY_FEE_RATE_LIMITERS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, PriorityFeeTokenBucket>>,
> = std::sync::OnceLock::new();

static SCAN_PRIORITY_FEE_HTTP_AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();

fn shared_priority_fee_agent() -> &'static ureq::Agent {
    SCAN_PRIORITY_FEE_HTTP_AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(PRIORITY_FEE_HTTP_TIMEOUT))
            .build()
            .into()
    })
}

fn provider_key(url: &str) -> String {
    let trimmed = url.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let host = rest.split('/').next().unwrap_or(rest);
        format!("{scheme}://{host}")
    } else {
        trimmed.split('/').next().unwrap_or(trimmed).to_string()
    }
}

fn provider_cooldown_active(provider: &str, now: std::time::Instant) -> bool {
    let map = SCAN_PRIORITY_FEE_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.get(provider).is_some_and(|until| now < *until)
}

/// Phase 18 cooldown-storm guard: returns `true` only when every configured
/// RPC provider is currently in active cooldown. Returns `false` if at least
/// one provider is ready to accept requests.
fn all_fee_providers_in_cooldown(rpc_urls: &[String], now: std::time::Instant) -> bool {
    if rpc_urls.is_empty() {
        return true;
    }
    let map = SCAN_PRIORITY_FEE_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    rpc_urls
        .iter()
        .map(|u| provider_key(u))
        .all(|pkey| guard.get(&pkey).is_some_and(|until| now < *until))
}

/// Phase 18 exponential backoff for proactive fee refreshes during provider
/// cooldown storms (3s -> 6s -> 12s -> 24s -> 30s cap).
fn proactive_refresh_backoff_ms(consecutive_cooldowns: u64) -> u64 {
    let shift = consecutive_cooldowns.saturating_sub(1).min(4) as u32;
    DEFAULT_FEE_REFRESH_COOLDOWN_BACKOFF_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(DEFAULT_FEE_REFRESH_COOLDOWN_BACKOFF_MAX_MS)
}

fn current_unix_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
    )
    .unwrap_or(u64::MAX)
}

fn set_provider_cooldown(provider: &str, now: std::time::Instant, duration: std::time::Duration) {
    let map = SCAN_PRIORITY_FEE_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if duration.is_zero() {
        guard.remove(provider);
    } else if let Some(until) = now.checked_add(duration) {
        guard.insert(provider.to_string(), until);
    }
}

fn try_acquire_provider_rate_token(provider: &str, now: std::time::Instant) -> bool {
    let limiters = SCAN_PRIORITY_FEE_RATE_LIMITERS.get_or_init(Default::default);
    let mut guard = limiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .entry(provider.to_string())
        .or_insert_with(|| PriorityFeeTokenBucket::new(DEFAULT_PRIORITY_FEE_MAX_RPS, now))
        .try_acquire(now)
}

enum InFlightPermit {
    Acquired,
    Deduplicated,
    ConcurrencySaturated,
}

fn try_begin_in_flight(
    state: &mut PriorityFeeInFlightState,
    accounts: &[Pubkey],
    max_concurrent: usize,
) -> InFlightPermit {
    if state.keys.contains(accounts) {
        return InFlightPermit::Deduplicated;
    }
    if state.keys.len() >= max_concurrent {
        return InFlightPermit::ConcurrencySaturated;
    }
    state.keys.insert(accounts.to_vec());
    InFlightPermit::Acquired
}

fn try_begin_priority_fee_fetch_in(
    slot: &std::sync::Mutex<PriorityFeeInFlightState>,
    accounts: &[Pubkey],
) -> InFlightPermit {
    try_begin_priority_fee_fetch_in_with_cap(slot, accounts, MAX_CONCURRENT_PRIORITY_FEE_FETCHES)
}

fn try_begin_priority_fee_fetch_in_with_cap(
    slot: &std::sync::Mutex<PriorityFeeInFlightState>,
    accounts: &[Pubkey],
    max_concurrent: usize,
) -> InFlightPermit {
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    try_begin_in_flight(&mut guard, accounts, max_concurrent)
}

#[cfg(test)]
fn try_begin_priority_fee_fetch(accounts: &[Pubkey]) -> InFlightPermit {
    let slot = SCAN_PRIORITY_FEE_IN_FLIGHT.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        }))
    });
    try_begin_priority_fee_fetch_in(slot, accounts)
}

struct PriorityFeeFetchGuard<'a> {
    lock: &'a std::sync::Mutex<PriorityFeeInFlightState>,
    accounts: &'a [Pubkey],
}

impl Drop for PriorityFeeFetchGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.keys.remove(self.accounts);
    }
}

/// Owned single-flight permit for a background priority-fee refresh thread.
/// Unlike `PriorityFeeFetchGuard` (which borrows the lock and the account
/// slice and therefore cannot move into a `'static` spawned thread), this
/// guard owns an `Arc` clone of the in-flight lock plus the sorted account
/// set, and clears its key on drop — including when the owning closure is
/// dropped without running because the spawn failed.
struct BackgroundPriorityFeeRefreshGuard {
    lock: std::sync::Arc<std::sync::Mutex<PriorityFeeInFlightState>>,
    accounts: Vec<Pubkey>,
}

impl Drop for BackgroundPriorityFeeRefreshGuard {
    fn drop(&mut self) {
        let mut guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.keys.remove(&self.accounts);
    }
}

/// Atomically check-and-mark the background-refresh permit under the same
/// lock and concurrency cap as the synchronous fetch, at the call site,
/// before any thread is spawned. `None` means deduplicated or saturated.
fn try_begin_background_priority_fee_refresh_in(
    slot: &std::sync::Arc<std::sync::Mutex<PriorityFeeInFlightState>>,
    accounts: &[Pubkey],
) -> Option<BackgroundPriorityFeeRefreshGuard> {
    match try_begin_priority_fee_fetch_in(slot, accounts) {
        InFlightPermit::Acquired => Some(BackgroundPriorityFeeRefreshGuard {
            lock: std::sync::Arc::clone(slot),
            accounts: accounts.to_vec(),
        }),
        InFlightPermit::Deduplicated | InFlightPermit::ConcurrencySaturated => None,
    }
}

fn try_begin_background_priority_fee_refresh(
    accounts: &[Pubkey],
) -> Option<BackgroundPriorityFeeRefreshGuard> {
    let slot = SCAN_PRIORITY_FEE_IN_FLIGHT.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        }))
    });
    try_begin_background_priority_fee_refresh_in(slot, accounts)
}

struct PriorityFeeQuote {
    lamports: u64,
    source: String,
    status: PriorityFeeStatus,
    provider_identity: Option<String>,
    observation_timestamp_ms: Option<u64>,
    observation_slot: Option<u64>,
    sample_age_ms: Option<u64>,
    raw_cu_price_micro_lamports: Option<u64>,
    budget_capped: bool,
    sample_count: usize,
    percentile_bps: u16,
    configured: bool,
    basis: &'static str,
    cu_limit: u32,
}

fn convert_cu_price_micro_lamports_with_cap(
    samples: &[u64],
    percentile_bps: u16,
    cu_limit: u64,
    flat_cap: u64,
    max_cap: u64,
) -> (u64, &'static str, Option<u64>, bool) {
    let flat = flat_cap.min(max_cap);
    let Some(rate) = arb_strategy::percentile_nearest_rank(samples, percentile_bps) else {
        return (flat, "flat_fallback", None, false);
    };
    if cu_limit == 0 {
        return (flat, "sample_floored_to_fallback", Some(rate), false);
    }
    let unbounded_lamports = match u128::from(rate).checked_mul(u128::from(cu_limit)) {
        Some(prod) => u64::try_from(prod.div_ceil(1_000_000)).unwrap_or(u64::MAX),
        None => u64::MAX,
    };
    let budget_capped = unbounded_lamports > max_cap;
    // Phase 21 P0-4: keep the policy floor amount, but label a live sample
    // raised to the floor distinctly from a missing-sample fallback
    // (mirrors arb_strategy::v1_total_from_cu_price_samples).
    let (lamports, basis) = if unbounded_lamports > flat {
        (unbounded_lamports.min(max_cap), "sample_converted")
    } else {
        (flat, "sample_floored_to_fallback")
    };
    (lamports, basis, Some(rate), budget_capped)
}

/// Conservative V1 priority-fee charge from per-CU market samples.
#[cfg(test)]
fn sample_converted_priority_fee(
    samples: &[u64],
    percentile_bps: u16,
    cu_limit: u64,
    flat_cap: u64,
    max_cap: u64,
) -> (u64, &'static str) {
    // Single shared implementation in arb-strategy: the scanner and any
    // other estimator must convert per-CU samples to V1 totals identically.
    arb_strategy::v1_total_from_cu_price_samples(
        samples,
        percentile_bps,
        cu_limit,
        flat_cap,
        max_cap,
    )
}

fn cache_priority_fee_samples_with_meta(
    accounts: &[Pubkey],
    samples: Vec<u64>,
    source: &str,
    provider_identity: Option<String>,
    observation_slot: Option<u64>,
    refresh: std::time::Duration,
) -> u64 {
    let observation_timestamp_ms = arb_types::now_unix_ns().0 / 1_000_000;
    let cache = SCAN_PRIORITY_FEE_SAMPLE_CACHE.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if entries.len() >= PRIORITY_FEE_SAMPLE_CACHE_CAPACITY {
        let stale_ttl = refresh.saturating_mul(STALE_CACHE_MAX_FACTOR);
        entries.retain(|_, entry| entry.fetched_at.elapsed() < stale_ttl);
        if entries.len() >= PRIORITY_FEE_SAMPLE_CACHE_CAPACITY {
            entries.clear();
        }
    }
    entries.insert(
        accounts.to_vec(),
        CachedPriorityFeeSamples {
            fetched_at: std::time::Instant::now(),
            observation_timestamp_ms,
            observation_slot,
            provider_identity,
            samples,
            source: source.to_string(),
        },
    );
    observation_timestamp_ms
}

#[cfg(test)]
fn cache_priority_fee_samples(
    accounts: &[Pubkey],
    samples: Vec<u64>,
    source: &str,
    refresh: std::time::Duration,
) {
    let _ = cache_priority_fee_samples_with_meta(accounts, samples, source, None, None, refresh);
}

fn cached_priority_fee_observation(
    accounts: &[Pubkey],
    refresh: std::time::Duration,
) -> Option<(CachedPriorityFeeSamples, bool, u64)> {
    let cache = SCAN_PRIORITY_FEE_SAMPLE_CACHE.get_or_init(Default::default);
    let entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = entries.get(accounts)?.clone();
    let age = entry.fetched_at.elapsed();
    let age_ms = u64::try_from(age.as_millis()).unwrap_or(u64::MAX);
    if age < refresh {
        Some((entry, true, age_ms))
    } else if age < refresh.saturating_mul(STALE_CACHE_MAX_FACTOR) {
        Some((entry, false, age_ms))
    } else {
        None
    }
}

#[cfg(test)]
fn cached_priority_fee_samples(
    accounts: &[Pubkey],
    refresh: std::time::Duration,
) -> Option<(Vec<u64>, bool, String)> {
    let (entry, fresh, _) = cached_priority_fee_observation(accounts, refresh)?;
    Some((entry.samples, fresh, entry.source))
}

/// Parse a JSON priority-fee number into a conservative integer (ceil)
/// using pure string/integer arithmetic — no `f32`/`f64` math in fee paths.
pub(super) fn parse_priority_fee_level_ceil_u64(raw: &Value) -> Option<u64> {
    if let Some(n) = raw.as_u64() {
        return Some(n);
    }
    let text = raw.to_string();
    let text = text.trim().trim_matches('"');
    if text.is_empty() || text.starts_with('-') || text.contains(['e', 'E']) {
        return None;
    }
    let (int_part, frac_part) = match text.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (text, None),
    };
    let base = int_part.parse::<u64>().ok()?;
    let has_nonzero_frac = frac_part
        .map(|f| f.bytes().any(|b| matches!(b, b'1'..=b'9')))
        .unwrap_or(false);
    if has_nonzero_frac {
        base.checked_add(1)
    } else {
        Some(base)
    }
}

pub(super) fn select_helius_priority_fee_level(
    levels: &Value,
    percentile_bps: u16,
) -> Option<(&'static str, u64)> {
    // Helius exposes discrete levels (low=25th, medium=50th, high=75th,
    // veryHigh=95th). Round upward to the next supported percentile so a
    // requested P90 never silently receives the P75 `high` quote. Never
    // select `unsafeMax` for automated trading.
    let key = if percentile_bps == 0 {
        "min"
    } else if percentile_bps <= 2_500 {
        "low"
    } else if percentile_bps <= 5_000 {
        "medium"
    } else if percentile_bps <= 7_500 {
        "high"
    } else {
        "veryHigh"
    };
    let raw = levels.get(key)?;
    parse_priority_fee_level_ceil_u64(raw).map(|value| (key, value))
}

fn rpc_url_host(url: &str) -> Option<&str> {
    let authority = url.split_once("://")?.1;
    let host = authority.split(['/', '?', '#']).next()?.trim();
    (!host.is_empty()).then_some(host)
}

fn resolve_helius_priority_fee_url_from(
    explicit: Option<&str>,
    rpc_urls: &[String],
) -> Option<String> {
    if let Some(explicit) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
        // A full URL is authoritative. If the operator supplied only a host
        // (common in .env files), reuse the matching authenticated Helius RPC
        // URL so its query-string API key is preserved instead of POSTing to
        // a bare hostname or silently falling back to generic RPC sampling.
        if explicit.contains("://") {
            return Some(explicit.to_string());
        }
        let explicit_host = explicit.split(['/', '?', '#']).next()?.trim();
        if let Some(matching_rpc) = rpc_urls.iter().find(|candidate| {
            rpc_url_host(candidate).is_some_and(|host| host.eq_ignore_ascii_case(explicit_host))
        }) {
            return Some(matching_rpc.clone());
        }
        return Some(format!("https://{explicit}"));
    }
    rpc_urls
        .iter()
        .find(|url| {
            rpc_url_host(url)
                .is_some_and(|host| host.to_ascii_lowercase().contains("helius-rpc.com"))
        })
        .cloned()
}

fn resolve_helius_priority_fee_url(rpc_urls: &[String]) -> Option<String> {
    let explicit = std::env::var("HELIUS_PRIORITY_FEE_API_URL").ok();
    resolve_helius_priority_fee_url_from(explicit.as_deref(), rpc_urls)
}

fn helius_priority_fee_estimate_with_timeout(
    url: &str,
    accounts: &[Pubkey],
    percentile_bps: u16,
    timeout: std::time::Duration,
) -> Result<(&'static str, u64), FeeProviderFailure> {
    let account_keys = accounts.iter().map(Pubkey::to_string).collect::<Vec<_>>();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getPriorityFeeEstimate",
        "params": [{
            "accountKeys": account_keys,
            "options": { "includeAllPriorityFeeLevels": true },
        }],
    });
    let agent_owned;
    let agent = if timeout == PRIORITY_FEE_HTTP_TIMEOUT {
        shared_priority_fee_agent()
    } else {
        agent_owned = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build()
            .into();
        &agent_owned
    };
    let resp = agent
        .post(url)
        .send_json(&body)
        .map_err(|error| match error {
            ureq::Error::StatusCode(status) => fee_provider_failure_from_http_status(status),
            other => classify_fee_provider_error_text(&other.to_string()),
        })?;
    let json: Value = resp
        .into_body()
        .read_json()
        .map_err(|_| FeeProviderFailure::InvalidSample)?;
    if let Some(error) = json.get("error") {
        return Err(classify_fee_provider_error_text(&error.to_string()));
    }
    let Some(levels) = json.get("result").and_then(|r| r.get("priorityFeeLevels")) else {
        return Err(FeeProviderFailure::InvalidSample);
    };
    select_helius_priority_fee_level(levels, percentile_bps)
        .ok_or(FeeProviderFailure::InvalidSample)
}

#[cfg(test)]
fn recent_priority_fee_samples(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
) -> (Vec<u64>, String) {
    let obs = recent_priority_fee_observation(
        rpc_urls,
        writable_accounts,
        percentile_bps,
        refresh,
        PRIORITY_FEE_HTTP_TIMEOUT,
    );
    (obs.samples, obs.source)
}

#[cfg(test)]
fn recent_priority_fee_observation(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    timeout: std::time::Duration,
) -> PriorityFeeSampleObservation {
    let slot = SCAN_PRIORITY_FEE_IN_FLIGHT.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        }))
    });
    recent_priority_fee_observation_with_inflight_inner(
        rpc_urls,
        writable_accounts,
        percentile_bps,
        refresh,
        timeout,
        slot,
        false,
        MAX_CONCURRENT_PRIORITY_FEE_FETCHES,
    )
}

/// Phase 6 synchronous-pool entry: identical fetch logic, dedicated
/// in-flight pool so background warmers cannot saturate sync leaders.
fn recent_priority_fee_observation_sync_pool(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    timeout: std::time::Duration,
) -> PriorityFeeSampleObservation {
    recent_priority_fee_observation_with_inflight_inner(
        rpc_urls,
        writable_accounts,
        percentile_bps,
        refresh,
        timeout,
        sync_priority_fee_in_flight(),
        false,
        MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES,
    )
}

#[cfg(test)]
fn recent_priority_fee_samples_with_inflight(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    inflight_lock: &std::sync::Mutex<PriorityFeeInFlightState>,
) -> (Vec<u64>, String) {
    let obs = recent_priority_fee_observation_with_inflight_inner(
        rpc_urls,
        writable_accounts,
        percentile_bps,
        refresh,
        PRIORITY_FEE_HTTP_TIMEOUT,
        inflight_lock,
        false,
        MAX_CONCURRENT_PRIORITY_FEE_FETCHES,
    );
    (obs.samples, obs.source)
}

fn recent_priority_fee_observation_with_permit_held(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    inflight_lock: &std::sync::Mutex<PriorityFeeInFlightState>,
) -> PriorityFeeSampleObservation {
    recent_priority_fee_observation_with_inflight_inner(
        rpc_urls,
        writable_accounts,
        percentile_bps,
        refresh,
        PRIORITY_FEE_HTTP_TIMEOUT,
        inflight_lock,
        true,
        MAX_CONCURRENT_PRIORITY_FEE_FETCHES,
    )
}

#[allow(clippy::too_many_arguments)] // one extra pool-cap argument (Phase 6); context-object refactor tracked separately
fn recent_priority_fee_observation_with_inflight_inner(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    timeout: std::time::Duration,
    inflight_lock: &std::sync::Mutex<PriorityFeeInFlightState>,
    permit_held: bool,
    max_concurrent: usize,
) -> PriorityFeeSampleObservation {
    let mut accounts = writable_accounts.to_vec();
    accounts.sort_unstable();
    accounts.dedup();

    if accounts.is_empty() {
        return PriorityFeeSampleObservation {
            samples: Vec::new(),
            source: "configured-cap-no-writable-route-accounts".to_string(),
            status: PriorityFeeStatus::MissingWritableAccounts,
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
        };
    }
    if accounts.len() > MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS {
        return PriorityFeeSampleObservation {
            samples: Vec::new(),
            source: "configured-cap-over-128-writable-accounts".to_string(),
            status: PriorityFeeStatus::InvalidSample,
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
        };
    }
    let stale_fallback = match cached_priority_fee_observation(&accounts, refresh) {
        Some((entry, true, age_ms)) if !entry.samples.is_empty() => {
            return PriorityFeeSampleObservation {
                samples: entry.samples,
                source: format!("{}-cached-fresh", entry.source),
                status: PriorityFeeStatus::FreshCachedObservation,
                provider_identity: entry.provider_identity,
                observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                observation_slot: entry.observation_slot,
                sample_age_ms: Some(age_ms),
            };
        }
        Some((entry, false, age_ms)) if !entry.samples.is_empty() => Some((entry, age_ms)),
        _ => None,
    };

    let _fetch_guard = if permit_held {
        None
    } else {
        match try_begin_priority_fee_fetch_in_with_cap(inflight_lock, &accounts, max_concurrent) {
            InFlightPermit::Acquired => Some(PriorityFeeFetchGuard {
                lock: inflight_lock,
                accounts: &accounts,
            }),
            InFlightPermit::Deduplicated => {
                return match stale_fallback {
                    Some((entry, age_ms)) => PriorityFeeSampleObservation {
                        samples: entry.samples,
                        source: "rpc-route-writable-stale-inflight".to_string(),
                        status: PriorityFeeStatus::StaleObservation,
                        provider_identity: entry.provider_identity,
                        observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                        observation_slot: entry.observation_slot,
                        sample_age_ms: Some(age_ms),
                    },
                    None => PriorityFeeSampleObservation {
                        samples: Vec::new(),
                        source: "configured-cap-rpc-deduplicated-inflight".to_string(),
                        status: PriorityFeeStatus::FallbackEstimate,
                        provider_identity: None,
                        observation_timestamp_ms: None,
                        observation_slot: None,
                        sample_age_ms: None,
                    },
                };
            }
            InFlightPermit::ConcurrencySaturated => {
                return match stale_fallback {
                    Some((entry, age_ms)) => PriorityFeeSampleObservation {
                        samples: entry.samples,
                        source: "rpc-route-writable-stale-saturated".to_string(),
                        status: PriorityFeeStatus::StaleObservation,
                        provider_identity: entry.provider_identity,
                        observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                        observation_slot: entry.observation_slot,
                        sample_age_ms: Some(age_ms),
                    },
                    None => PriorityFeeSampleObservation {
                        samples: Vec::new(),
                        source: "configured-cap-rpc-concurrency-saturated".to_string(),
                        status: PriorityFeeStatus::ProviderUnavailable,
                        provider_identity: None,
                        observation_timestamp_ms: None,
                        observation_slot: None,
                        sample_age_ms: None,
                    },
                };
            }
        }
    };

    let deadline = std::time::Instant::now() + timeout;
    let now = std::time::Instant::now();
    let mut rate_limited_any = false;
    let mut invalid_sample_seen = false;
    if let Some(helius_url) = resolve_helius_priority_fee_url(rpc_urls) {
        let pkey = provider_key(&helius_url);
        if provider_cooldown_active(&pkey, now) {
            fee_telemetry_add(&FEE_TELEMETRY_PROVIDER_COOLDOWN_SKIPS);
        } else if try_acquire_provider_rate_token(&pkey, now) {
            // Phase 6 bounded retry: one retry on a transient failure only
            // when the remaining budget covers it comfortably; 429/403 go
            // straight to their class-differentiated cooldowns.
            let mut helius_retried = false;
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match helius_priority_fee_estimate_with_timeout(
                    &helius_url,
                    &accounts,
                    percentile_bps,
                    remaining,
                ) {
                    Ok((level, estimate)) => {
                        reset_fee_provider_failures(&pkey);
                        let samples = vec![estimate];
                        let source = format!("helius-priority-fee-api-{level}");
                        let provider_id = Some(arb_provider::probe::redact_url(&helius_url));
                        let ts = cache_priority_fee_samples_with_meta(
                            &accounts,
                            samples.clone(),
                            &source,
                            provider_id.clone(),
                            None,
                            refresh,
                        );
                        return PriorityFeeSampleObservation {
                            samples,
                            source,
                            status: PriorityFeeStatus::LiveObserved,
                            provider_identity: provider_id,
                            observation_timestamp_ms: Some(ts),
                            observation_slot: None,
                            sample_age_ms: Some(0),
                        };
                    }
                    Err(FeeProviderFailure::InvalidSample) => {
                        invalid_sample_seen = true;
                        break;
                    }
                    Err(FeeProviderFailure::Transient)
                        if fee_should_retry_transient(
                            deadline.saturating_duration_since(std::time::Instant::now()),
                            helius_retried,
                        ) =>
                    {
                        helius_retried = true;
                        fee_telemetry_add(&FEE_TELEMETRY_HELIUS_RETRIES);
                        let remaining_now =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        let backoff = Duration::from_millis(50).min(remaining_now / 4);
                        if !backoff.is_zero() {
                            std::thread::sleep(backoff);
                        }
                        continue;
                    }
                    Err(class) => {
                        apply_fee_provider_cooldown(&pkey, class, refresh);
                        break;
                    }
                }
            }
        } else {
            rate_limited_any = true;
        }
    }

    let mut observed_empty_response = false;
    let mut attempted_any_provider = false;
    for url in rpc_urls {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if arb_provider::capabilities::is_ws_only_endpoint(url) {
            continue;
        }
        let pkey = provider_key(url);
        let check_now = std::time::Instant::now();
        if provider_cooldown_active(&pkey, check_now) {
            fee_telemetry_add(&FEE_TELEMETRY_PROVIDER_COOLDOWN_SKIPS);
            continue;
        }
        if !try_acquire_provider_rate_token(&pkey, check_now) {
            rate_limited_any = true;
            continue;
        }
        attempted_any_provider = true;
        let rpc = super::snapshot::shared_rpc_client(url, remaining);
        // Phase 6: classify by error text and apply the class-differentiated
        // bounded cooldown; success resets the provider failure streak.
        match rpc.get_recent_prioritization_fees(&accounts) {
            Ok(fees) => {
                let max_slot = fees.iter().map(|sample| sample.slot).max();
                let samples = fees
                    .into_iter()
                    .map(|sample| sample.prioritization_fee)
                    .collect::<Vec<_>>();
                if samples.is_empty() {
                    observed_empty_response = true;
                    continue;
                }
                reset_fee_provider_failures(&pkey);
                let source = "rpc-route-writable-fresh".to_string();
                let provider_id = Some(arb_provider::probe::redact_url(url));
                let ts = cache_priority_fee_samples_with_meta(
                    &accounts,
                    samples.clone(),
                    &source,
                    provider_id.clone(),
                    max_slot,
                    refresh,
                );
                return PriorityFeeSampleObservation {
                    samples,
                    source,
                    status: PriorityFeeStatus::LiveObserved,
                    provider_identity: provider_id,
                    observation_timestamp_ms: Some(ts),
                    observation_slot: max_slot,
                    sample_age_ms: Some(0),
                };
            }
            Err(error) => {
                let class = classify_fee_provider_error_text(&error.to_string());
                apply_fee_provider_cooldown(&pkey, class, refresh);
            }
        }
    }

    if !attempted_any_provider && rate_limited_any {
        return match stale_fallback {
            Some((entry, age_ms)) => PriorityFeeSampleObservation {
                samples: entry.samples,
                source: "rpc-route-writable-stale-rate-limited".to_string(),
                status: PriorityFeeStatus::StaleObservation,
                provider_identity: entry.provider_identity,
                observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                observation_slot: entry.observation_slot,
                sample_age_ms: Some(age_ms),
            },
            None => PriorityFeeSampleObservation {
                samples: Vec::new(),
                source: "configured-cap-rpc-rate-limited".to_string(),
                status: PriorityFeeStatus::ProviderUnavailable,
                provider_identity: None,
                observation_timestamp_ms: None,
                observation_slot: None,
                sample_age_ms: None,
            },
        };
    }
    if !attempted_any_provider && !invalid_sample_seen {
        return match stale_fallback {
            Some((entry, age_ms)) => PriorityFeeSampleObservation {
                samples: entry.samples,
                source: "rpc-route-writable-stale-cooldown".to_string(),
                status: PriorityFeeStatus::StaleObservation,
                provider_identity: entry.provider_identity,
                observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                observation_slot: entry.observation_slot,
                sample_age_ms: Some(age_ms),
            },
            None => PriorityFeeSampleObservation {
                samples: Vec::new(),
                source: "configured-cap-rpc-unavailable-cooldown".to_string(),
                status: PriorityFeeStatus::ProviderUnavailable,
                provider_identity: None,
                observation_timestamp_ms: None,
                observation_slot: None,
                sample_age_ms: None,
            },
        };
    }
    let (source, status) = if invalid_sample_seen || observed_empty_response {
        (
            if observed_empty_response {
                "configured-cap-rpc-empty-samples"
            } else {
                "configured-cap-rpc-invalid-sample"
            },
            PriorityFeeStatus::InvalidSample,
        )
    } else {
        (
            "configured-cap-rpc-unavailable",
            PriorityFeeStatus::ProviderUnavailable,
        )
    };
    PriorityFeeSampleObservation {
        samples: Vec::new(),
        source: source.to_string(),
        status,
        provider_identity: None,
        observation_timestamp_ms: None,
        observation_slot: None,
        sample_age_ms: None,
    }
}

/// Bounded synchronous priority-fee fetch (<= 400ms) with singleflight
/// coalescing on the sorted writable account set. Invoked only on conditional
/// gross-positive candidates or explicit read-only fee diagnostic probes.
fn sync_priority_fee_observation_bounded(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    max_wait: std::time::Duration,
) -> PriorityFeeSampleObservation {
    let mut accounts = writable_accounts.to_vec();
    accounts.sort_unstable();
    accounts.dedup();
    if accounts.is_empty() {
        return PriorityFeeSampleObservation {
            samples: Vec::new(),
            source: "configured-cap-no-writable-route-accounts".to_string(),
            status: PriorityFeeStatus::MissingWritableAccounts,
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
        };
    }
    if let Some((entry, true, age_ms)) = cached_priority_fee_observation(&accounts, refresh) {
        if !entry.samples.is_empty() {
            return PriorityFeeSampleObservation {
                samples: entry.samples,
                source: format!("{}-cached-fresh", entry.source),
                status: PriorityFeeStatus::FreshCachedObservation,
                provider_identity: entry.provider_identity,
                observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                observation_slot: entry.observation_slot,
                sample_age_ms: Some(age_ms),
            };
        }
    }

    let waiters = SCAN_PRIORITY_FEE_SYNC_WAITERS.get_or_init(Default::default);
    let (slot, is_leader) = {
        let mut map = waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = map.get(&accounts) {
            (std::sync::Arc::clone(existing), false)
        } else {
            let slot = std::sync::Arc::new((
                std::sync::Mutex::new(None::<PriorityFeeSampleObservation>),
                std::sync::Condvar::new(),
            ));
            map.insert(accounts.clone(), std::sync::Arc::clone(&slot));
            (slot, true)
        }
    };

    if is_leader {
        fee_telemetry_add(&FEE_TELEMETRY_SYNC_ATTEMPTS);
        // Phase 6: dedicated sync pool — background warmers can no longer
        // saturate this leader before it issues a request.
        let obs = recent_priority_fee_observation_sync_pool(
            rpc_urls,
            &accounts,
            percentile_bps,
            refresh,
            max_wait,
        );
        if obs.status.is_fresh_market_observation() {
            fee_telemetry_add(&FEE_TELEMETRY_SYNC_LIVE);
        }
        if obs.source == "configured-cap-rpc-concurrency-saturated" {
            fee_telemetry_add(&FEE_TELEMETRY_SYNC_SATURATED);
        }
        {
            let mut map = waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(&accounts);
        }
        let (lock, cvar) = &*slot;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(obs.clone());
        cvar.notify_all();
        obs
    } else {
        let (lock, cvar) = &*slot;
        let deadline = std::time::Instant::now() + max_wait;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.is_none() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next_guard, timeout_res) = cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
            if timeout_res.timed_out() {
                break;
            }
        }
        guard
            .clone()
            .unwrap_or_else(|| PriorityFeeSampleObservation {
                samples: Vec::new(),
                source: "configured-cap-sync-timeout".to_string(),
                status: PriorityFeeStatus::ProviderUnavailable,
                provider_identity: None,
                observation_timestamp_ms: None,
                observation_slot: None,
                sample_age_ms: None,
            })
    }
}

/// Non-blocking, route-scoped priority-fee sample source (cold routes trigger background warmup).
fn cached_or_background_priority_fee_observation(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
) -> PriorityFeeSampleObservation {
    let mut accounts = writable_accounts.to_vec();
    accounts.sort_unstable();
    accounts.dedup();
    if accounts.is_empty() {
        return PriorityFeeSampleObservation {
            samples: Vec::new(),
            source: "configured-cap-no-writable-route-accounts".to_string(),
            status: PriorityFeeStatus::MissingWritableAccounts,
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
        };
    }
    if accounts.len() > MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS {
        return PriorityFeeSampleObservation {
            samples: Vec::new(),
            source: "configured-cap-over-128-writable-accounts".to_string(),
            status: PriorityFeeStatus::InvalidSample,
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
        };
    }
    let stale = match cached_priority_fee_observation(&accounts, refresh) {
        Some((entry, true, age_ms)) if !entry.samples.is_empty() => {
            fee_telemetry_add(&FEE_ORACLE_CACHE_HITS);
            fee_telemetry_add(&FEE_CACHE_FRESH_AT_EQ);
            return PriorityFeeSampleObservation {
                samples: entry.samples,
                source: format!("{}-cached-fresh", entry.source),
                status: PriorityFeeStatus::FreshCachedObservation,
                provider_identity: entry.provider_identity,
                observation_timestamp_ms: Some(entry.observation_timestamp_ms),
                observation_slot: entry.observation_slot,
                sample_age_ms: Some(age_ms),
            };
        }
        Some((entry, false, age_ms)) if !entry.samples.is_empty() => {
            fee_telemetry_add(&FEE_ORACLE_CACHE_EXPIRED);
            fee_telemetry_add(&FEE_CACHE_EXPIRED_AT_EQ);
            Some((entry, age_ms))
        }
        _ => {
            fee_telemetry_add(&FEE_ORACLE_CACHE_MISSES);
            fee_telemetry_add(&FEE_CACHE_MISS_AT_EQ);
            None
        }
    };
    if let Some(permit) = try_begin_background_priority_fee_refresh(&accounts) {
        fee_telemetry_add(&FEE_TELEMETRY_BACKGROUND_SPAWNED);
        let urls = rpc_urls.to_vec();
        let refresh_accounts = accounts.clone();
        let spawn_result = std::thread::Builder::new()
            .name("scan-priority-fee-refresh".to_string())
            .spawn(move || {
                let _permit = permit;
                let obs = recent_priority_fee_observation_with_permit_held(
                    &urls,
                    &refresh_accounts,
                    percentile_bps,
                    refresh,
                    &_permit.lock,
                );
                eprintln!(
                    "priority fee refresh completed: writable_accounts={} sample_count={} status={} source={}",
                    refresh_accounts.len(),
                    obs.samples.len(),
                    obs.status.as_str(),
                    obs.source
                );
            });
        if let Err(error) = spawn_result {
            eprintln!(
                "failed to spawn scan-priority-fee-refresh thread for {} writable accounts: {error}",
                accounts.len()
            );
        }
    } else {
        // Deduplicated against an identical in-flight refresh, or the
        // background pool is saturated; either way no thread was started.
        fee_telemetry_add(&FEE_TELEMETRY_BACKGROUND_NOT_STARTED);
    }
    match stale {
        Some((entry, age_ms)) => PriorityFeeSampleObservation {
            samples: entry.samples,
            source: "rpc-route-writable-stale-cache-background-refresh".to_string(),
            status: PriorityFeeStatus::StaleObservation,
            provider_identity: entry.provider_identity,
            observation_timestamp_ms: Some(entry.observation_timestamp_ms),
            observation_slot: entry.observation_slot,
            sample_age_ms: Some(age_ms),
        },
        None => PriorityFeeSampleObservation {
            samples: Vec::new(),
            source: "rpc-route-writable-no-cache-background-refresh".to_string(),
            status: PriorityFeeStatus::FallbackEstimate,
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
        },
    }
}

fn build_priority_fee_quote_with_mode(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    sync_timeout: Option<std::time::Duration>,
) -> Result<PriorityFeeQuote, Box<dyn Error>> {
    let (cap_lamports, cap_configured) = configured_lamports("MAX_PRIORITY_FEE_LAMPORTS", 100_000)?;
    let (cu_limit_raw, cu_limit_configured) = configured_lamports("COMPUTE_UNIT_LIMIT", 1_400_000)?;
    let cu_limit = u32::try_from(cu_limit_raw).map_err(|_| "COMPUTE_UNIT_LIMIT exceeds u32")?;
    if cu_limit == 0 {
        return Err("COMPUTE_UNIT_LIMIT must be greater than zero".into());
    }
    let (v1_fallback, v1_fallback_configured) =
        configured_lamports("V1_PRIORITY_FALLBACK_LAMPORTS", 25_000)?;
    let conservative_cap = v1_fallback.min(cap_lamports);

    let (fixed_scan_fee, fixed_scan_configured) =
        configured_lamports("SCAN_PRIORITY_FEE_LAMPORTS", 0)?;
    if fixed_scan_fee > 0 {
        let budget_capped = fixed_scan_fee > cap_lamports;
        return Ok(PriorityFeeQuote {
            lamports: fixed_scan_fee.min(cap_lamports),
            source: "scan-fixed-override".to_string(),
            status: if budget_capped {
                PriorityFeeStatus::BudgetCapped
            } else {
                PriorityFeeStatus::FallbackEstimate
            },
            provider_identity: None,
            observation_timestamp_ms: None,
            observation_slot: None,
            sample_age_ms: None,
            raw_cu_price_micro_lamports: None,
            budget_capped,
            sample_count: 0,
            percentile_bps: 0,
            configured: fixed_scan_configured && cap_configured,
            basis: "fixed_override",
            cu_limit,
        });
    }

    let (refresh_ms, _) = configured_lamports(
        "SCAN_PRIORITY_FEE_REFRESH_MS",
        DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS,
    )?;
    if refresh_ms == 0 || refresh_ms > 60_000 {
        return Err("SCAN_PRIORITY_FEE_REFRESH_MS must be in 1..=60000".into());
    }
    let (percentile_raw, _) = configured_lamports(
        "SCAN_PRIORITY_FEE_PERCENTILE_BPS",
        DEFAULT_SCAN_PRIORITY_FEE_PERCENTILE_BPS,
    )?;
    let percentile_bps = u16::try_from(percentile_raw)
        .ok()
        .filter(|value| *value <= 10_000)
        .ok_or("SCAN_PRIORITY_FEE_PERCENTILE_BPS must be in 0..=10000")?;

    let refresh = std::time::Duration::from_millis(refresh_ms);
    let obs = match sync_timeout {
        Some(max_wait) => sync_priority_fee_observation_bounded(
            rpc_urls,
            writable_accounts,
            percentile_bps,
            refresh,
            max_wait,
        ),
        None => cached_or_background_priority_fee_observation(
            rpc_urls,
            writable_accounts,
            percentile_bps,
            refresh,
        ),
    };
    let sample_count = obs.samples.len();
    let configured = cap_configured && v1_fallback_configured;
    let _ = cu_limit_configured;
    let (lamports, basis, raw_cu_price, budget_capped) = convert_cu_price_micro_lamports_with_cap(
        &obs.samples,
        percentile_bps,
        u64::from(cu_limit),
        conservative_cap,
        cap_lamports,
    );
    let source = match basis {
        "sample_converted" => format!("v1-sample-converted-{}", obs.source),
        _ => obs.source,
    };
    let status = if obs.status.is_fresh_market_observation() && budget_capped {
        PriorityFeeStatus::BudgetCapped
    } else {
        obs.status
    };

    Ok(PriorityFeeQuote {
        lamports,
        source,
        status,
        provider_identity: obs.provider_identity,
        observation_timestamp_ms: obs.observation_timestamp_ms,
        observation_slot: obs.observation_slot,
        sample_age_ms: obs.sample_age_ms,
        raw_cu_price_micro_lamports: raw_cu_price,
        budget_capped,
        sample_count,
        percentile_bps,
        configured,
        basis,
        cu_limit,
    })
}

#[allow(dead_code)]
fn configured_prewarm_max_routes() -> usize {
    std::env::var("SCAN_PRIORITY_FEE_PREWARM_MAX_ROUTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or(DEFAULT_PRIORITY_FEE_PREWARM_MAX_ROUTES, |v| {
            v.min(HARD_CAP_PRIORITY_FEE_PREWARM_MAX_ROUTES)
        })
}

fn configured_prewarm_queue_cap() -> usize {
    std::env::var("SCAN_FEE_PREWARM_QUEUE_CAP")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .map_or(DEFAULT_FEE_PREWARM_QUEUE_CAP, |v| {
            v.min(HARD_CAP_FEE_PREWARM_QUEUE_CAP)
        })
}

struct FeePrewarmJob {
    rpc_urls: Vec<String>,
    accounts: Vec<Pubkey>,
    percentile_bps: u16,
    refresh: std::time::Duration,
    enqueued_at: std::time::Instant,
    max_queue_age: std::time::Duration,
}

#[derive(Default)]
struct FeePrewarmQueueState {
    queue: std::collections::VecDeque<FeePrewarmJob>,
    pending_keys: HashSet<Vec<Pubkey>>,
    active_workers: usize,
    shutdown: bool,
}

impl FeePrewarmQueueState {
    fn enqueue_bounded(&mut self, job: FeePrewarmJob, cap: usize) -> Result<(), &'static str> {
        if self.shutdown {
            return Err("cancelled");
        }
        if self.pending_keys.contains(&job.accounts) {
            return Err("deduplicated");
        }
        if self.queue.len() >= cap {
            return Err("queue_full");
        }
        self.pending_keys.insert(job.accounts.clone());
        self.queue.push_back(job);
        Ok(())
    }

    fn pop_next_fresh(&mut self, now: std::time::Instant) -> (Option<FeePrewarmJob>, usize) {
        let mut expired = 0usize;
        while let Some(job) = self.queue.pop_front() {
            self.pending_keys.remove(&job.accounts);
            if now.saturating_duration_since(job.enqueued_at) > job.max_queue_age {
                expired = expired.saturating_add(1);
                continue;
            }
            return (Some(job), expired);
        }
        (None, expired)
    }

    #[cfg(test)]
    fn cancel_all(&mut self) -> usize {
        self.shutdown = true;
        let dropped = self.queue.len();
        self.queue.clear();
        self.pending_keys.clear();
        dropped
    }
}

fn global_fee_prewarm_scheduler() -> &'static std::sync::Mutex<FeePrewarmQueueState> {
    static SCHED: std::sync::OnceLock<std::sync::Mutex<FeePrewarmQueueState>> =
        std::sync::OnceLock::new();
    SCHED.get_or_init(|| std::sync::Mutex::new(FeePrewarmQueueState::default()))
}

fn spawn_fee_prewarm_workers_if_needed() {
    let mut to_spawn = 0usize;
    {
        let mut guard = global_fee_prewarm_scheduler()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.active_workers < MAX_CONCURRENT_PRIORITY_FEE_FETCHES && !guard.queue.is_empty()
        {
            guard.active_workers = guard.active_workers.saturating_add(1);
            to_spawn = to_spawn.saturating_add(1);
        }
    }
    for worker_idx in 0..to_spawn {
        let spawn_result = std::thread::Builder::new()
            .name(format!("scan-fee-prewarm-{worker_idx}"))
            .spawn(move || loop {
                let job = {
                    let mut guard = global_fee_prewarm_scheduler()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.shutdown {
                        let dropped = guard.queue.len();
                        guard.queue.clear();
                        guard.pending_keys.clear();
                        if dropped > 0 {
                            FEE_PREWARM_CANCELLED
                                .fetch_add(dropped as u64, std::sync::atomic::Ordering::Relaxed);
                        }
                        guard.active_workers = guard.active_workers.saturating_sub(1);
                        break;
                    }
                    let (next, expired) = guard.pop_next_fresh(std::time::Instant::now());
                    if expired > 0 {
                        FEE_PREWARM_EXPIRED_BEFORE_START
                            .fetch_add(expired as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    match next {
                        Some(job) => job,
                        None => {
                            guard.active_workers = guard.active_workers.saturating_sub(1);
                            break;
                        }
                    }
                };
                let wait = job.enqueued_at.elapsed();
                record_fee_prewarm_latency(&FEE_PREWARM_QUEUE_WAIT_MS, wait);
                fee_telemetry_add(&FEE_PREWARM_STARTED);

                // Phase 18: do not consume a permit or spam provider retries when
                // every configured provider is already in active cooldown.
                if all_fee_providers_in_cooldown(&job.rpc_urls, std::time::Instant::now()) {
                    fee_telemetry_add(&FEE_PREWARM_COOLDOWN_DEFERRED);
                    fee_telemetry_add(&FEE_REFRESH_COOLDOWN_SKIPPED);
                    continue;
                }

                // Respect existing single-flight / provider permit pool without blocking exact quotes.
                let Some(permit) = try_begin_background_priority_fee_refresh(&job.accounts) else {
                    fee_telemetry_add(&FEE_PREWARM_COOLDOWN_DEFERRED);
                    fee_telemetry_add(&FEE_TELEMETRY_BACKGROUND_NOT_STARTED);
                    continue;
                };
                let fetch_started = std::time::Instant::now();
                let obs = recent_priority_fee_observation_with_permit_held(
                    &job.rpc_urls,
                    &job.accounts,
                    job.percentile_bps,
                    job.refresh,
                    &permit.lock,
                );
                drop(permit);
                record_fee_prewarm_latency(
                    &FEE_PREWARM_PROVIDER_LATENCY_MS,
                    fetch_started.elapsed(),
                );
                if obs.status.is_fresh_market_observation() && !obs.samples.is_empty() {
                    fee_telemetry_add(&FEE_ORACLE_PREWARM_COMPLETED);
                    fee_telemetry_add(&FEE_PREWARM_CACHE_UPDATED);
                } else {
                    fee_telemetry_add(&FEE_ORACLE_PREWARM_FAILED);
                }
            });
        if spawn_result.is_err() {
            let mut guard = global_fee_prewarm_scheduler()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.active_workers = guard.active_workers.saturating_sub(1);
            fee_telemetry_add(&FEE_ORACLE_PREWARM_FAILED);
        }
    }
}

/// Phase 16 bounded FIFO Fee Oracle pre-warming scheduler.
/// Deduplicates exact writable-account sets, skips fresh cache entries and
/// invalid/oversize sets, enqueues into a bounded FIFO queue drained by at
/// most `MAX_CONCURRENT_PRIORITY_FEE_FETCHES` (2) background workers, never
/// blocks exact quoting, and never substitutes zero fees.
#[allow(dead_code)]
pub(super) fn prewarm_priority_fee_cache_for_routes(
    rpc_urls: &[String],
    candidate_writable_sets: &[Vec<Pubkey>],
) -> usize {
    if rpc_urls.is_empty() || candidate_writable_sets.is_empty() {
        return 0;
    }
    let max_routes = configured_prewarm_max_routes();
    if max_routes == 0 {
        return 0;
    }
    let queue_cap = configured_prewarm_queue_cap();
    let refresh_ms = configured_lamports(
        "SCAN_PRIORITY_FEE_REFRESH_MS",
        DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS,
    )
    .map(|(v, _)| v.clamp(1, 60_000))
    .unwrap_or(DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS);
    let percentile_bps = configured_lamports(
        "SCAN_PRIORITY_FEE_PERCENTILE_BPS",
        DEFAULT_SCAN_PRIORITY_FEE_PERCENTILE_BPS,
    )
    .ok()
    .and_then(|(v, _)| u16::try_from(v).ok())
    .filter(|v| *v <= 10_000)
    .unwrap_or(DEFAULT_SCAN_PRIORITY_FEE_PERCENTILE_BPS as u16);
    let refresh = std::time::Duration::from_millis(refresh_ms);

    let mut queued = 0usize;
    let now = std::time::Instant::now();
    for raw_accounts in candidate_writable_sets {
        if queued >= max_routes {
            break;
        }
        fee_telemetry_add(&FEE_PREWARM_CREATED);
        let mut accounts = raw_accounts.clone();
        accounts.sort_unstable();
        accounts.dedup();
        if accounts.is_empty() || accounts.len() > MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS {
            fee_telemetry_add(&FEE_ORACLE_PREWARM_SKIPPED_INVALID);
            continue;
        }
        if matches!(
            cached_priority_fee_observation(&accounts, refresh),
            Some((ref entry, true, _)) if !entry.samples.is_empty()
        ) {
            fee_telemetry_add(&FEE_ORACLE_PREWARM_SKIPPED_FRESH);
            continue;
        }
        let job = FeePrewarmJob {
            rpc_urls: rpc_urls.to_vec(),
            accounts,
            percentile_bps,
            refresh,
            enqueued_at: now,
            max_queue_age: DEFAULT_FEE_PREWARM_MAX_QUEUE_AGE,
        };
        let enqueue_res = global_fee_prewarm_scheduler()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue_bounded(job, queue_cap);
        match enqueue_res {
            Ok(()) => {
                fee_telemetry_add(&FEE_ORACLE_PREWARM_ENQUEUED);
                fee_telemetry_add(&FEE_PREWARM_QUEUED);
                queued = queued.saturating_add(1);
            }
            Err("deduplicated") => fee_telemetry_add(&FEE_ORACLE_PREWARM_DEDUPLICATED),
            Err("queue_full") => fee_telemetry_add(&FEE_PREWARM_QUEUE_FULL),
            Err(_) => fee_telemetry_add(&FEE_PREWARM_CANCELLED),
        }
    }
    if queued > 0 {
        spawn_fee_prewarm_workers_if_needed();
    }
    queued
}

/// Phase 17 proactive TTL refresh helper: returns `true` when an entry
/// is approaching expiry (`remaining <= lead_ms`) and should be re-enqueued
/// into the bounded FIFO scheduler without extending its TTL artificially.
pub(super) fn should_proactively_refresh_fee_entry(
    age_ms: u64,
    ttl_ms: u64,
    refresh_before_expiry_ms: u64,
) -> bool {
    if ttl_ms == 0 {
        return true;
    }
    let remaining = ttl_ms.saturating_sub(age_ms);
    remaining <= refresh_before_expiry_ms
}

/// Phase 17 proactive Fee Oracle refresh for active routes.
/// Enqueues entries approaching expiry (or already expired) into the existing
/// bounded FIFO scheduler (`MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2`), never
/// extends TTL artificially, never blocks exact quotes, and coalesces duplicates.
pub(super) fn schedule_proactive_fee_refreshes(
    rpc_urls: &[String],
    active_writable_sets: &[Vec<Pubkey>],
) -> usize {
    if rpc_urls.is_empty() || active_writable_sets.is_empty() {
        return 0;
    }
    let now_wall_ms = current_unix_ms();
    let next_allowed_ms = FEE_REFRESH_NEXT_ALLOWED_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_wall_ms < next_allowed_ms {
        fee_telemetry_add(&FEE_REFRESH_BACKOFF_SKIPPED);
        return 0;
    }
    let now = std::time::Instant::now();
    // Phase 18 cooldown-storm guard: if every RPC provider is currently in
    // active cooldown, apply bounded exponential backoff (3s..30s) instead of
    // re-enqueueing proactive refresh jobs every second.
    if all_fee_providers_in_cooldown(rpc_urls, now) {
        let streak = FEE_REFRESH_CONSECUTIVE_COOLDOWNS
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        let backoff = proactive_refresh_backoff_ms(streak);
        FEE_REFRESH_NEXT_ALLOWED_MS.store(
            now_wall_ms.saturating_add(backoff),
            std::sync::atomic::Ordering::Relaxed,
        );
        fee_telemetry_add(&FEE_REFRESH_COOLDOWN_SKIPPED);
        return 0;
    }
    // At least one provider is healthy — reset cooldown backoff streak.
    FEE_REFRESH_CONSECUTIVE_COOLDOWNS.store(0, std::sync::atomic::Ordering::Relaxed);
    FEE_REFRESH_NEXT_ALLOWED_MS.store(0, std::sync::atomic::Ordering::Relaxed);
    let queue_cap = configured_prewarm_queue_cap();
    let ttl_ms = configured_lamports(
        "SCAN_FEE_CACHE_TTL_MS",
        DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS,
    )
    .ok()
    .map(|(v, _)| v)
    .unwrap_or_else(|| {
        configured_lamports(
            "SCAN_PRIORITY_FEE_REFRESH_MS",
            DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS,
        )
        .map(|(v, _)| v)
        .unwrap_or(DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS)
    })
    .clamp(1, 60_000);
    let before_expiry_ms = configured_lamports(
        "SCAN_FEE_REFRESH_BEFORE_EXPIRY_MS",
        DEFAULT_FEE_REFRESH_BEFORE_EXPIRY_MS,
    )
    .map(|(v, _)| v.min(ttl_ms))
    .unwrap_or(DEFAULT_FEE_REFRESH_BEFORE_EXPIRY_MS.min(ttl_ms));
    let jitter_ms =
        configured_lamports("SCAN_FEE_REFRESH_JITTER_MS", DEFAULT_FEE_REFRESH_JITTER_MS)
            .map(|(v, _)| v.min(before_expiry_ms))
            .unwrap_or(DEFAULT_FEE_REFRESH_JITTER_MS.min(before_expiry_ms));
    let percentile_bps = configured_lamports(
        "SCAN_PRIORITY_FEE_PERCENTILE_BPS",
        DEFAULT_SCAN_PRIORITY_FEE_PERCENTILE_BPS,
    )
    .ok()
    .and_then(|(v, _)| u16::try_from(v).ok())
    .filter(|v| *v <= 10_000)
    .unwrap_or(DEFAULT_SCAN_PRIORITY_FEE_PERCENTILE_BPS as u16);
    let refresh = std::time::Duration::from_millis(ttl_ms);

    let mut enqueued = 0usize;
    for (idx, raw_accounts) in active_writable_sets.iter().enumerate() {
        let mut accounts = raw_accounts.clone();
        accounts.sort_unstable();
        accounts.dedup();
        if accounts.is_empty() || accounts.len() > MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS {
            continue;
        }
        // Deterministic small jitter per route slot to avoid thundering herds.
        let jitter = if jitter_ms > 0 {
            (idx as u64).wrapping_mul(37) % jitter_ms
        } else {
            0
        };
        let lead_ms = before_expiry_ms.saturating_add(jitter).min(ttl_ms);
        match cached_priority_fee_observation(&accounts, refresh) {
            Some((ref entry, true, age_ms)) if !entry.samples.is_empty() => {
                if !should_proactively_refresh_fee_entry(age_ms, ttl_ms, lead_ms) {
                    fee_telemetry_add(&FEE_REFRESH_SKIPPED_FRESH);
                    continue;
                }
                fee_telemetry_add(&FEE_REFRESH_DUE);
            }
            Some((_, false, _)) => {
                fee_telemetry_add(&FEE_REFRESH_EXPIRED_BEFORE_REFRESH);
                fee_telemetry_add(&FEE_REFRESH_DUE);
            }
            _ => {
                fee_telemetry_add(&FEE_REFRESH_DUE);
            }
        }
        let job = FeePrewarmJob {
            rpc_urls: rpc_urls.to_vec(),
            accounts,
            percentile_bps,
            refresh,
            enqueued_at: now,
            max_queue_age: DEFAULT_FEE_PREWARM_MAX_QUEUE_AGE,
        };
        let res = global_fee_prewarm_scheduler()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue_bounded(job, queue_cap);
        match res {
            Ok(()) => {
                fee_telemetry_add(&FEE_REFRESH_ENQUEUED);
                fee_telemetry_add(&FEE_PREWARM_QUEUED);
                enqueued = enqueued.saturating_add(1);
            }
            Err("deduplicated") => fee_telemetry_add(&FEE_REFRESH_COALESCED),
            Err("queue_full") => fee_telemetry_add(&FEE_PREWARM_QUEUE_FULL),
            Err(_) => fee_telemetry_add(&FEE_PREWARM_CANCELLED),
        }
    }
    if enqueued > 0 {
        spawn_fee_prewarm_workers_if_needed();
    }
    enqueued
}

fn priority_fee_quote(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
) -> Result<PriorityFeeQuote, Box<dyn Error>> {
    build_priority_fee_quote_with_mode(rpc_urls, writable_accounts, None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JitoTipPolicy {
    tip_lamports: u64,
    configured: bool,
    source: &'static str,
    dynamic_profit_bps: Option<u16>,
}

/// Pure shadow guard for Jito bundle fee modeling. A raw
/// `JITO_BUNDLE_ENABLED=true` env value is necessary but not sufficient:
/// bundles are only modeled when the process is actually authorized to
/// submit (production/canary app mode + `ENABLE_LIVE_SUBMIT=true`) and no
/// shadow config profile is active. Missing/unrecognized mode values fail
/// closed to disabled, matching `Config::default` (Shadow, no live submit).
fn jito_bundle_effective(
    bundle_env_enabled: bool,
    app_mode: Option<&str>,
    config_profile: Option<&str>,
    live_submit_enabled: bool,
) -> bool {
    if !bundle_env_enabled || !live_submit_enabled {
        return false;
    }
    if config_profile
        .map(str::trim)
        .is_some_and(|profile| profile.eq_ignore_ascii_case("shadow"))
    {
        return false;
    }
    matches!(
        app_mode.map(str::trim),
        Some(mode)
            if mode.eq_ignore_ascii_case("production") || mode.eq_ignore_ascii_case("canary")
    )
}

/// Env-reading wrapper for [`jito_bundle_effective`]; unset values keep the
/// fail-closed defaults (shadow mode, live submit off).
fn jito_bundle_enabled_for_scanner() -> Result<bool, Box<dyn Error>> {
    let bundle_env_enabled = env_bool("JITO_BUNDLE_ENABLED", false)?;
    let live_submit_enabled = env_bool("ENABLE_LIVE_SUBMIT", false)?;
    let app_mode = std::env::var("APP_MODE").ok();
    let config_profile = std::env::var("CONFIG_PROFILE").ok();
    Ok(jito_bundle_effective(
        bundle_env_enabled,
        app_mode.as_deref(),
        config_profile.as_deref(),
        live_submit_enabled,
    ))
}

fn resolve_jito_tip_policy(
    bundle_enabled: bool,
    profit_bps: Option<u16>,
    fixed_tip_lamports: u64,
    max_tip_lamports: u64,
    min_tip_lamports: u64,
) -> Result<JitoTipPolicy, Box<dyn Error>> {
    if profit_bps.is_some_and(|bps| bps > 10_000) {
        return Err("JITO_TIP_PROFIT_BPS must be in 0..=10000".into());
    }
    if !bundle_enabled {
        if fixed_tip_lamports > 0 {
            return Err(
                "SCAN_JITO_TIP_LAMPORTS is non-zero while JITO_BUNDLE_ENABLED=false; \
                 enable bundles or remove the fixed tip override to match execution policy"
                    .into(),
            );
        }
        return Ok(JitoTipPolicy {
            tip_lamports: 0,
            configured: true,
            source: "jito-bundle-disabled",
            dynamic_profit_bps: None,
        });
    }

    if let Some(bps) = profit_bps {
        return Ok(JitoTipPolicy {
            tip_lamports: 0,
            configured: true,
            source: "jito-dynamic-profit-share",
            dynamic_profit_bps: (bps > 0).then_some(bps),
        });
    }

    if fixed_tip_lamports > 0 {
        if max_tip_lamports < min_tip_lamports {
            return Err(format!(
                "MAX_TIP_LAMPORTS {max_tip_lamports} is below Jito minimum {min_tip_lamports}"
            )
            .into());
        }
        return Ok(JitoTipPolicy {
            tip_lamports: fixed_tip_lamports
                .min(max_tip_lamports)
                .max(min_tip_lamports),
            configured: true,
            source: "scan-fixed-tip-override",
            dynamic_profit_bps: None,
        });
    }

    Ok(JitoTipPolicy {
        tip_lamports: 0,
        configured: false,
        source: "jito-tip-policy-missing",
        dynamic_profit_bps: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn external_costs(
    rpc_urls: &[String],
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    mid_mint: Pubkey,
    wsol_reserve: Option<Pubkey>,
    writable_pool_accounts: &[Pubkey],
) -> Result<ExternalCostQuote, Box<dyn Error>> {
    let (base_fee_lamports, base_fee_configured) = configured_lamports(
        "SCAN_BASE_FEE_LAMPORTS",
        arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
    )?;
    let PriorityFeeQuote {
        lamports: priority_fee_lamports,
        source: priority_fee_source,
        status: priority_fee_status,
        provider_identity: priority_fee_provider,
        observation_timestamp_ms: priority_fee_observation_timestamp_ms,
        observation_slot: priority_fee_observation_slot,
        sample_age_ms: priority_fee_sample_age_ms,
        raw_cu_price_micro_lamports: priority_fee_raw_cu_price_micro_lamports,
        budget_capped: priority_fee_budget_capped,
        sample_count: priority_fee_sample_count,
        percentile_bps: priority_fee_percentile_bps,
        configured: priority_fee_configured,
        basis: priority_fee_basis,
        cu_limit: priority_fee_cu_limit,
    } = priority_fee_quote(rpc_urls, writable_pool_accounts)?;

    // No ATA rent is assessed here (see `ExternalCostQuote`): `mid_mint` is
    // still used below only for WSOL valuation routing.

    // Match the engine's Jito policy: no Jito tip is modeled when bundle mode
    // is disabled; when enabled, use its profit-share bps and hard cap.
    // Shadow guard: `JITO_BUNDLE_ENABLED=true` in `.env` alone must never
    // make a shadow/read-only evaluation model a tip (or fail every route
    // as "tip not configured"). A bundle is only modeled when submission
    // is actually authorized: production/canary mode, live submit on, and
    // no shadow config profile. All other combinations fail closed to
    // bundle-disabled with a zero tip.
    let bundle_enabled = jito_bundle_enabled_for_scanner()?;
    let jito_tip_profit_bps = optional_u16_env("JITO_TIP_PROFIT_BPS")?;
    let (max_tip_lamports, _) = configured_lamports("MAX_TIP_LAMPORTS", 500_000)?;
    let min_jito_tip_lamports = arb_tx::MIN_BUNDLE_TIP_LAMPORTS;
    let (scan_fixed_tip, _) = configured_lamports("SCAN_JITO_TIP_LAMPORTS", 0)?;
    let jito_tip_policy = resolve_jito_tip_policy(
        bundle_enabled,
        jito_tip_profit_bps,
        scan_fixed_tip,
        max_tip_lamports,
        min_jito_tip_lamports,
    )?;
    let tip_lamports = jito_tip_policy.tip_lamports;
    let tip_configured = jito_tip_policy.configured;
    let jito_tip_source = jito_tip_policy.source;
    let dynamic_tip_bps = jito_tip_policy.dynamic_profit_bps;

    // WSOL is the exact identity even if an unrelated ENV ratio is present.
    let configured_ratio = if loop_def.loan_mint == WSOL_MINT {
        None
    } else {
        configured_loan_mint_ratio(loop_def.loan_mint)?
    };
    let identity_or_configured = wsol_identity_ratio(loop_def.loan_mint, configured_ratio);
    let mut valuation_fallback_reason = None;
    let (raw_per_lamport, valuation_source) = if loop_def.loan_mint == WSOL_MINT {
        (identity_or_configured, "wsol-identity")
    } else if let Some(ratio) = identity_or_configured {
        (Some(ratio), "configured-env")
    } else if let Some(wsol_reserve) = wsol_reserve {
        let kamino_valuation =
            kamino_snapshot_ratio(flash, view, wsol_reserve, loop_def.flash_reserve);
        let kamino_reference = kamino_valuation.pre_uplift_reference;
        match kamino_valuation.result {
            Ok(ratio) => (Some(ratio), "kamino-reserve"),
            Err(kamino_err) => {
                let selection = select_bridge_fallback_ratio(
                    infer_non_wsol_ratio(dex, view, loop_def, WSOL_MINT),
                    || quote_wsol_bridge_ratio(dex, view, loop_def, writable_pool_accounts),
                    kamino_reference,
                    || cross_pool_wsol_anchor_ratio(dex, view, loop_def.loan_mint),
                    "route-wsol-bridge-infer-fallback",
                    "route-wsol-bridge-probe-fallback",
                    "cross-pool-wsol-anchor-fallback",
                );
                match selection {
                    Some(selection) if selection.verified => {
                        eprintln!(
                            "Kamino WSOL valuation failed for loan mint {}; falling back via {}: {kamino_err}",
                            loop_def.loan_mint, selection.source
                        );
                        valuation_fallback_reason = Some(if selection.from_anchor {
                            "kamino-price-stale-or-unavailable-cross-pool-wsol-anchor-used"
                        } else {
                            "kamino-price-stale-or-unavailable-route-wsol-bridge-used"
                        });
                        (Some(selection.ratio), selection.source)
                    }
                    Some(selection) => {
                        // No independent reference exists to band this
                        // pool-derived ratio against. Adopting it would make
                        // unknown fee inputs look cost-complete; fail closed.
                        return Err(format!(
                            "Kamino WSOL valuation failed for loan mint {} ({kamino_err}) and the {} bridge ratio could not be verified against any reference (no Kamino ratio and no cross-pool anchor)",
                            loop_def.loan_mint, selection.source
                        ).into());
                    }
                    None => {
                        return Err(format!(
                            "Kamino WSOL valuation failed for loan mint {} ({kamino_err}) and neither the route WSOL bridge nor any cross-pool WSOL anchor in the snapshot could produce a conservative rate",
                            loop_def.loan_mint
                        ).into());
                    }
                }
            }
        }
    } else if mid_mint == WSOL_MINT || loop_def.loan_mint != WSOL_MINT {
        match select_bridge_fallback_ratio(
            infer_non_wsol_ratio(dex, view, loop_def, WSOL_MINT),
            || quote_wsol_bridge_ratio(dex, view, loop_def, writable_pool_accounts),
            None,
            || cross_pool_wsol_anchor_ratio(dex, view, loop_def.loan_mint),
            "route-wsol-bridge-infer",
            "route-wsol-bridge-probe",
            "cross-pool-wsol-anchor",
        ) {
            Some(selection) if selection.verified => (Some(selection.ratio), selection.source),
            // Unverified bridge ratios leave the conversion incomplete so
            // the route fails closed instead of quoting with unknown costs.
            Some(_) => (None, "route-wsol-bridge-unverified"),
            None => (None, "route-wsol-bridge-unavailable"),
        }
    } else {
        (None, "wsol-price-reserve-unavailable")
    };

    // Unified immutable fee snapshot for this evaluation: base fee from
    // the billed signature count (the scanner's payer is the single
    // required signer; precompile verifications are counted and enforced
    // at composition time by `arb_tx::validate_fee_snapshot`), the V1
    // absolute priority total, and the policy tip (zero with bundles
    // disabled). The same snapshot backs `costs` below.
    let fee_snapshot = arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
        lamports_per_signature: base_fee_lamports,
        billed_signature_count: 1,
        priority_fee_lamports,
        jito_tip_lamports: tip_lamports,
        bundle_enabled,
        compute_unit_limit: Some(priority_fee_cu_limit),
        priority_fee_source: priority_fee_source.clone(),
        jito_tip_source: jito_tip_source.to_string(),
        observation_timestamp_ms: priority_fee_observation_timestamp_ms
            .unwrap_or_else(|| arb_types::now_unix_ns().0 / 1_000_000),
        fallback_flags: arb_strategy::FeeFallbackFlags {
            priority_fallback: priority_fee_basis == "flat_fallback"
                || priority_fee_basis == "sample_floored_to_fallback",
            priority_stale: !priority_fee_status.is_fresh_market_observation(),
            tip_stale_or_unavailable: false,
            base_fee_defaulted: !base_fee_configured,
        },
        base_fee_defaulted: !base_fee_configured,
    })
    .map_err(|error| -> Box<dyn Error> { error.to_string().into() })?;

    let costs = fee_snapshot.to_external_costs(raw_per_lamport);
    let conversion_complete = costs.total_lamports()? == 0 || costs.raw_per_lamport.is_some();
    let priority_fee_sample_fresh = priority_fee_status.is_fresh_market_observation()
        && priority_fee_sample_source_is_fresh(priority_fee_sample_count, &priority_fee_source);
    let jito_tip_applicable = bundle_enabled;
    let jito_tip_status = if !bundle_enabled {
        "not_applicable"
    } else if !tip_configured {
        "missing"
    } else if dynamic_tip_bps.is_some() {
        "configured_dynamic"
    } else {
        "configured_fixed"
    };
    let costs_complete = base_fee_configured
        && priority_fee_configured
        && priority_fee_sample_fresh
        && tip_configured
        && conversion_complete;
    Ok(ExternalCostQuote {
        costs,
        costs_complete,
        valuation_source,
        base_fee_configured,
        priority_fee_configured,
        tip_configured,
        conversion_complete,
        priority_fee_source,
        priority_fee_status,
        priority_fee_provider,
        priority_fee_observation_timestamp_ms,
        priority_fee_observation_slot,
        priority_fee_sample_age_ms,
        priority_fee_raw_cu_price_micro_lamports,
        priority_fee_budget_capped,
        priority_fee_sample_count,
        priority_fee_percentile_bps,
        priority_fee_basis,
        fee_snapshot,
        jito_tip_source,
        jito_tip_status,
        jito_tip_applicable,
        jito_tip_profit_bps: dynamic_tip_bps,
        max_tip_lamports,
        min_jito_tip_lamports,
        valuation_fallback_reason,
    })
}

/// Conditional <=400ms bounded synchronous priority-fee refresh invoked ONLY when
/// an exact quote produces `gross_profit_raw > 0` while `costs_complete == false`.
/// Returns an updated immutable `ExternalCostQuote` backed by a fresh `FeeSnapshot`.
pub(super) fn sync_refresh_external_costs_on_gross_positive(
    rpc_urls: &[String],
    writable_pool_accounts: &[Pubkey],
    previous: &ExternalCostQuote,
) -> Result<ExternalCostQuote, Box<dyn Error>> {
    let pf = build_priority_fee_quote_with_mode(
        rpc_urls,
        writable_pool_accounts,
        Some(configured_sync_priority_fee_timeout()),
    )?;
    let (base_fee_lamports, _) = configured_lamports(
        "SCAN_BASE_FEE_LAMPORTS",
        arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
    )?;
    let fee_snapshot = arb_strategy::FeeSnapshot::v1(arb_strategy::V1FeeSnapshotParams {
        lamports_per_signature: base_fee_lamports,
        billed_signature_count: 1,
        priority_fee_lamports: pf.lamports,
        jito_tip_lamports: previous.fee_snapshot.jito_tip_lamports,
        bundle_enabled: previous.fee_snapshot.bundle_enabled,
        compute_unit_limit: Some(pf.cu_limit),
        priority_fee_source: pf.source.clone(),
        jito_tip_source: previous.jito_tip_source.to_string(),
        observation_timestamp_ms: pf
            .observation_timestamp_ms
            .unwrap_or_else(|| arb_types::now_unix_ns().0 / 1_000_000),
        fallback_flags: arb_strategy::FeeFallbackFlags {
            priority_fallback: pf.basis == "flat_fallback"
                || pf.basis == "sample_floored_to_fallback",
            priority_stale: !pf.status.is_fresh_market_observation(),
            tip_stale_or_unavailable: previous
                .fee_snapshot
                .fallback_flags
                .tip_stale_or_unavailable,
            base_fee_defaulted: !previous.base_fee_configured,
        },
        base_fee_defaulted: !previous.base_fee_configured,
    })
    .map_err(|error| -> Box<dyn Error> { error.to_string().into() })?;

    let costs = fee_snapshot.to_external_costs(previous.costs.raw_per_lamport);
    let conversion_complete = costs.total_lamports()? == 0 || costs.raw_per_lamport.is_some();
    let priority_fee_sample_fresh = pf.status.is_fresh_market_observation()
        && priority_fee_sample_source_is_fresh(pf.sample_count, &pf.source);
    let costs_complete = previous.base_fee_configured
        && pf.configured
        && priority_fee_sample_fresh
        && previous.tip_configured
        && conversion_complete;

    Ok(ExternalCostQuote {
        costs,
        costs_complete,
        valuation_source: previous.valuation_source,
        base_fee_configured: previous.base_fee_configured,
        priority_fee_configured: pf.configured,
        tip_configured: previous.tip_configured,
        conversion_complete,
        priority_fee_source: pf.source,
        priority_fee_status: pf.status,
        priority_fee_provider: pf.provider_identity,
        priority_fee_observation_timestamp_ms: pf.observation_timestamp_ms,
        priority_fee_observation_slot: pf.observation_slot,
        priority_fee_sample_age_ms: pf.sample_age_ms,
        priority_fee_raw_cu_price_micro_lamports: pf.raw_cu_price_micro_lamports,
        priority_fee_budget_capped: pf.budget_capped,
        priority_fee_sample_count: pf.sample_count,
        priority_fee_percentile_bps: pf.percentile_bps,
        priority_fee_basis: pf.basis,
        fee_snapshot,
        jito_tip_source: previous.jito_tip_source,
        jito_tip_status: previous.jito_tip_status,
        jito_tip_applicable: previous.jito_tip_applicable,
        jito_tip_profit_bps: previous.jito_tip_profit_bps,
        max_tip_lamports: previous.max_tip_lamports,
        min_jito_tip_lamports: previous.min_jito_tip_lamports,
        valuation_fallback_reason: previous.valuation_fallback_reason,
    })
}

/// Read-only Fee Diagnostic Probe using real writable account sets from candidate
/// routes (without fabricating trades or modifying route profitability).
pub(super) fn run_fee_diagnostic_probe(
    rpc_urls: &[String],
    writable_sets: &[Vec<Pubkey>],
) -> Value {
    let probe_started = std::time::Instant::now();
    let (base_fee_lamports, base_fee_configured) = configured_lamports(
        "SCAN_BASE_FEE_LAMPORTS",
        arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
    )
    .unwrap_or((arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE, false));
    let bundle_enabled = jito_bundle_enabled_for_scanner().unwrap_or(false);
    let jito_tip_status = if bundle_enabled {
        "configured"
    } else {
        "not_applicable"
    };
    let mut results = Vec::with_capacity(writable_sets.len());

    for accounts in writable_sets {
        let live_res = build_priority_fee_quote_with_mode(
            rpc_urls,
            accounts,
            Some(configured_sync_priority_fee_timeout()),
        );
        let cached_res = build_priority_fee_quote_with_mode(rpc_urls, accounts, None);
        match (live_res, cached_res) {
            (Ok(live), cached_opt) => {
                let sample_fresh = live.status.is_fresh_market_observation()
                    && priority_fee_sample_source_is_fresh(live.sample_count, &live.source);
                let costs_complete = base_fee_configured && live.configured && sample_fresh;
                let cached_status = cached_opt
                    .as_ref()
                    .map(|c| c.status.as_str())
                    .unwrap_or("unavailable");
                let cached_age_ms = cached_opt.as_ref().ok().and_then(|c| c.sample_age_ms);
                results.push(serde_json::json!({
                    "writable_account_count": accounts.len(),
                    "priority_fee_status": live.status.as_str(),
                    "priority_fee_source": live.source,
                    "priority_fee_provider": live.provider_identity,
                    "observation_timestamp_ms": live.observation_timestamp_ms,
                    "observation_slot": live.observation_slot,
                    "sample_age_ms": live.sample_age_ms,
                    "sample_count": live.sample_count,
                    "percentile_bps": live.percentile_bps,
                    "raw_cu_price_micro_lamports": live.raw_cu_price_micro_lamports,
                    "cu_limit": live.cu_limit,
                    "priority_fee_lamports": live.lamports,
                    "priority_fee_basis": live.basis,
                    "budget_capped": live.budget_capped,
                    "base_fee_lamports": base_fee_lamports,
                    "base_fee_configured": base_fee_configured,
                    "jito_tip_applicable": bundle_enabled,
                    "jito_tip_status": jito_tip_status,
                    "costs_complete": costs_complete,
                    "followup_cached_status": cached_status,
                    "followup_cached_age_ms": cached_age_ms,
                }));
            }
            (Err(err), _) => {
                results.push(serde_json::json!({
                    "writable_account_count": accounts.len(),
                    "error": err.to_string(),
                    "costs_complete": false,
                }));
            }
        }
    }

    serde_json::json!({
        "probe_enabled": true,
        "probed_routes": results.len(),
        "elapsed_ms": probe_started.elapsed().as_millis(),
        "freshness_threshold_ms": configured_lamports("SCAN_PRIORITY_FEE_REFRESH_MS", DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS)
            .map(|(v, _)| v)
            .unwrap_or(DEFAULT_SCAN_PRIORITY_FEE_REFRESH_MS),
        "sync_timeout_ms": configured_sync_priority_fee_timeout().as_millis(),
        "sync_timeout_ms_default": BOUNDED_SYNC_PRIORITY_FEE_TIMEOUT.as_millis(),
        "fee_telemetry": priority_fee_telemetry_summary(),
        "results": results,
    })
}

struct KaminoSnapshotValuation {
    pre_uplift_reference: Option<(u64, u64)>,
    result: Result<(u64, u64), Box<dyn Error>>,
}

/// Also returns the pre-uplift Kamino ratio (when one was computed) so a
/// failed valuation can still sanity-band any bridge fallback against the
/// oracle ratio instead of adopting it blind.
fn kamino_snapshot_ratio(
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    wsol_reserve: Pubkey,
    loan_reserve: Pubkey,
) -> KaminoSnapshotValuation {
    let mut pre_uplift_ratio: Option<(u64, u64)> = None;
    let result = (|| {
        let wsol_snapshot = view
            .get(&wsol_reserve)
            .ok_or_else(|| format!("missing WSOL price-reserve snapshot {wsol_reserve}"))?;
        let loan_snapshot = view
            .get(&loan_reserve)
            .ok_or_else(|| format!("missing loan-mint price-reserve snapshot {loan_reserve}"))?;
        let wsol_state = flash
            .decode_reserve(wsol_snapshot)
            .map_err(|error| format!("cannot decode WSOL price reserve {wsol_reserve}: {error}"))?;
        let loan_state = flash.decode_reserve(loan_snapshot).map_err(|error| {
            format!("cannot decode loan-mint price reserve {loan_reserve}: {error}")
        })?;
        let (max_price_age_ms, _) =
            configured_lamports("MAX_PRICE_AGE_MS", DEFAULT_MAX_PRICE_AGE_MS)?;
        let max_price_age_secs = max_price_age_seconds(max_price_age_ms).ok_or_else(|| {
        format!(
            "MAX_PRICE_AGE_MS={max_price_age_ms} is below 1000ms; Kamino timestamps have second precision"
        )
    })?;
        // Use the Clock timestamp captured with these reserve account bytes.
        // The reserve's price timestamp is network-time state, not VPS wall time.
        let snapshot_unix_secs = view.clock.unix_timestamp;
        match raw_units_per_lamport(
            &wsol_state,
            &loan_state,
            snapshot_unix_secs,
            max_price_age_secs,
        ) {
            Ok(ratio) => {
                pre_uplift_ratio = Some(ratio);
                uplift_ratio_for_stale_kamino_prices(
                ratio,
                &wsol_state,
                &loan_state,
                snapshot_unix_secs,
            )
            .ok_or_else(|| {
                format!(
                    "Kamino lamport valuation failed (WSOL reserve {wsol_reserve}, loan reserve {loan_reserve}): stale-price uplift overflowed u64 ratio"
                )
                .into()
            })
            }
            Err(primary_error) => {
                // Sibling-fresh-reserve fallback: another reserve for the same
                // mint already present in this snapshot may carry a fresh price
                // when the route's own reserve is stale. Only same-mint,
                // locally-fresh siblings qualify; the freshest wins.
                let loan_sibling = freshest_sibling_reserve_state(
                    flash,
                    view,
                    loan_state.liquidity.mint_pubkey,
                    loan_reserve,
                    snapshot_unix_secs,
                    max_price_age_secs,
                );
                let wsol_sibling = freshest_sibling_reserve_state(
                    flash,
                    view,
                    WSOL_MINT,
                    wsol_reserve,
                    snapshot_unix_secs,
                    max_price_age_secs,
                );
                let wsol_effective = wsol_sibling
                    .as_ref()
                    .map(|(_, state)| state)
                    .unwrap_or(&wsol_state);
                let loan_effective = loan_sibling
                    .as_ref()
                    .map(|(_, state)| state)
                    .unwrap_or(&loan_state);
                let sibling_note = match (&wsol_sibling, &loan_sibling) {
                    (Some((key, _)), Some((loan_key, _))) => {
                        format!("; sibling fallback wsol_reserve={key} loan_reserve={loan_key}")
                    }
                    (Some((key, _)), None) => format!("; sibling fallback wsol_reserve={key}"),
                    (None, Some((loan_key, _))) => {
                        format!("; sibling fallback loan_reserve={loan_key}")
                    }
                    (None, None) => "; no fresh sibling reserve in snapshot".to_string(),
                };
                let sibling_ratio: Result<(u64, u64), String> = match raw_units_per_lamport(
                    wsol_effective,
                    loan_effective,
                    snapshot_unix_secs,
                    max_price_age_secs,
                ) {
                    Ok(ratio) => {
                        pre_uplift_ratio = Some(ratio);
                        uplift_ratio_for_stale_kamino_prices(
                            ratio,
                            wsol_effective,
                            loan_effective,
                            snapshot_unix_secs,
                        )
                        .ok_or_else(|| "stale-price uplift overflowed u64 ratio".to_string())
                    }
                    Err(error) => Err(error.to_string()),
                };
                sibling_ratio.map_err(|error| {
                format!(
                    "Kamino lamport valuation failed (WSOL reserve {wsol_reserve}, loan reserve {loan_reserve}, max age {max_price_age_secs}s): {primary_error}; sibling fallback failed: {error}{sibling_note}"
                )
                .into()
            })
            }
        }
    })();
    KaminoSnapshotValuation {
        pre_uplift_reference: pre_uplift_ratio,
        result,
    }
}

/// Freshest same-mint Kamino reserve already present in `view` (excluding
/// `exclude_key`) whose oracle price is locally fresh under the same
/// protocol+local caps as the primary valuation. This pricing-local
/// `freshest_sibling_reserve_state` selects among reserves already decoded
/// in the current `SnapshotView`; no `arb-state` sibling-snapshot helper is
/// used. Returns `None` when no sibling qualifies (fail closed
/// to the caller's next fallback).
fn freshest_sibling_reserve_state(
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    mint: Pubkey,
    exclude_key: Pubkey,
    now_unix: i64,
    local_max_age_secs: u64,
) -> Option<(Pubkey, Reserve)> {
    let mut keys = view
        .keys()
        .copied()
        .filter(|key| *key != exclude_key)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    let mut best: Option<(Pubkey, Reserve, u64)> = None;
    for key in keys {
        let Some(snapshot) = view.get(&key) else {
            continue;
        };
        let Ok(state) = flash.decode_reserve(snapshot) else {
            continue;
        };
        if state.liquidity.mint_pubkey != mint {
            continue;
        }
        let updated_at = state.liquidity.market_price_last_updated_ts;
        if !arb_kamino_klend::reserve_market_price_is_locally_fresh(
            state.market_price(),
            updated_at,
            now_unix,
            state.config.token_info.max_age_price_seconds,
            local_max_age_secs,
        ) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, _, current_updated)| updated_at > *current_updated)
        {
            best = Some((key, state, updated_at));
        }
    }
    best.map(|(key, state, _)| (key, state))
}

/// Age threshold above which a still-admissible Kamino price earns the
/// conservative +500 bps valuation uplift in `kamino_snapshot_ratio`:
/// ages `> 60s` and `<= 120s` (the shared hard ceiling
/// `MAX_KAMINO_PRICE_AGE_SECS` in `scan_multi/mod.rs`) get the uplift,
/// while ages `> 120s` are rejected by that hard ceiling upstream of
/// this uplift (via `raw_units_per_lamport` freshness), so they never
/// reach it. A 120s threshold here would be dead code, since freshness
/// already rejects/clamps ages above the 120s ceiling first.
const STALE_UPLIFT_THRESHOLD_SECS: u64 = 60;
const STALE_PRICE_UPLIFT_BPS: u64 = 500;

fn kamino_price_age_secs(state: &Reserve, now_unix: i64) -> Option<u64> {
    let now = u64::try_from(now_unix).ok()?;
    let updated_at = state.liquidity.market_price_last_updated_ts;
    if updated_at == 0 || updated_at > now {
        return None;
    }
    Some(now - updated_at)
}

fn stale_uplift_applies(age_secs: Option<u64>) -> bool {
    age_secs.is_some_and(|age| age > STALE_UPLIFT_THRESHOLD_SECS)
}

/// Conservative stale-price uplift: multiply a raw-units-per-lamport ratio
/// by `(10_000 + STALE_PRICE_UPLIFT_BPS) / 10_000`, so the modeled network
/// cost can only grow. The exact uplifted value is formed in u128 (a u64
/// numerator times 10500 always fits), reduced by gcd, and — when the
/// reduced terms still exceed u64 — compressed by `reduce_fraction_ceiling`
/// instead of failing. Invariant: whenever this returns `Some`, the result
/// is `>=` the exact uplifted ratio, so the uplift never becomes
/// anti-conservative through rounding. `None` only when no u64 pair can
/// represent a value `>=` the exact uplifted ratio (its integer part is
/// `>= u64::MAX`), or a term is zero.
fn apply_stale_price_uplift(ratio: (u64, u64), stale: bool) -> Option<(u64, u64)> {
    if !stale {
        return Some(ratio);
    }
    if ratio.0 == 0 || ratio.1 == 0 {
        return None;
    }
    let numerator = u128::from(ratio.0)
        .checked_mul(10_000u128.checked_add(u128::from(STALE_PRICE_UPLIFT_BPS))?)?;
    let denominator = u128::from(ratio.1).checked_mul(10_000)?;
    reduce_fraction_ceiling(numerator, denominator)
}

/// Reduce a positive fraction to a u64 pair that is `>=` the exact value,
/// mirroring `fit_ratio` in `arb-kamino-klend`: reduce by gcd first, then
/// if a term still exceeds u64 keep the integer part exact and round the
/// fractional part UP at the largest scale whose scaled numerator fits.
/// Returns `None` when the integer part itself exceeds u64, or equals
/// `u64::MAX` with a nonzero remainder (no u64 pair is `>=` such a value).
fn reduce_fraction_ceiling(num: u128, den: u128) -> Option<(u64, u64)> {
    if num == 0 || den == 0 {
        return None;
    }
    let divisor = gcd_u128(num, den);
    let reduced_num = num / divisor;
    let reduced_den = den / divisor;
    if let (Ok(num), Ok(den)) = (u64::try_from(reduced_num), u64::try_from(reduced_den)) {
        return Some((num, den));
    }
    let integer = u64::try_from(reduced_num / reduced_den).ok()?;
    let remainder = reduced_num % reduced_den;
    if remainder == 0 {
        return Some((integer, 1));
    }
    if integer == u64::MAX {
        return None;
    }
    let scale = u64::try_from(u128::from(u64::MAX) / (u128::from(integer) + 1)).ok()?;
    if scale == 0 {
        return None;
    }
    let fractional_num = ceil_fraction_scaled(remainder, reduced_den, scale);
    let scaled_num = u128::from(integer)
        .checked_mul(u128::from(scale))?
        .checked_add(u128::from(fractional_num))?;
    let divisor = gcd_u128(scaled_num, u128::from(scale));
    Some((
        u64::try_from(scaled_num / divisor).ok()?,
        u64::try_from(u128::from(scale) / divisor).ok()?,
    ))
}

/// Smallest `n` in `0..=scale` with `n / scale >= remainder / denominator`
/// (requires `0 < remainder < denominator`), via exact continued-fraction
/// comparison — no floating point, no overflowing cross-multiplication.
fn ceil_fraction_scaled(remainder: u128, denominator: u128, scale: u64) -> u64 {
    debug_assert!(remainder > 0 && remainder < denominator && scale > 0);
    let mut low = 0u64;
    let mut high = scale;
    while low < high {
        let middle = low + (high - low) / 2;
        match compare_positive_fractions(
            (u128::from(middle), u128::from(scale)),
            (remainder, denominator),
        ) {
            Ordering::Less => low = middle + 1,
            Ordering::Equal | Ordering::Greater => high = middle,
        }
    }
    low
}

fn uplift_ratio_for_stale_kamino_prices(
    ratio: (u64, u64),
    wsol_state: &Reserve,
    loan_state: &Reserve,
    now_unix: i64,
) -> Option<(u64, u64)> {
    let stale = stale_uplift_applies(kamino_price_age_secs(wsol_state, now_unix))
        || stale_uplift_applies(kamino_price_age_secs(loan_state, now_unix));
    apply_stale_price_uplift(ratio, stale)
}

/// The configured ratio belongs to one mint. Require an explicit mint selector
/// because the scanner evaluates multiple loan mints.
fn max_price_age_seconds(max_age_ms: u64) -> Option<u64> {
    max_price_age_seconds_with_cap(max_age_ms, configured_scan_max_kamino_price_age_secs()?)
}

fn max_price_age_seconds_with_cap(max_age_ms: u64, scan_cap_secs: Option<u64>) -> Option<u64> {
    if max_age_ms < 1_000 {
        return None;
    }
    let default_ceiling = (max_age_ms / 1_000).min(MAX_KAMINO_PRICE_AGE_SECS);
    let ceiling = scan_cap_secs
        .map(|cap| cap.clamp(1, MAX_KAMINO_PRICE_AGE_SECS))
        .unwrap_or(MAX_KAMINO_PRICE_AGE_SECS);
    Some(default_ceiling.min(ceiling))
}

/// `SCAN_MAX_KAMINO_PRICE_AGE_SECS`: optional operator ceiling (clamped
/// 1..=120) on the Kamino price age honored by this scanner. Absent means
/// the default `(max_age_ms/1000).min(120)`. A malformed value fails closed
/// (`None` propagates to a valuation error at the caller).
fn configured_scan_max_kamino_price_age_secs() -> Option<Option<u64>> {
    match std::env::var("SCAN_MAX_KAMINO_PRICE_AGE_SECS") {
        Ok(value) => value
            .trim()
            .parse::<u64>()
            .ok()
            .map(|cap| Some(cap.clamp(1, MAX_KAMINO_PRICE_AGE_SECS))),
        Err(std::env::VarError::NotPresent) => Some(None),
        Err(_) => None,
    }
}

fn configured_loan_mint_ratio(loan_mint: Pubkey) -> Result<Option<(u64, u64)>, Box<dyn Error>> {
    let raw_ratio = match std::env::var("LOAN_MINT_RAW_PER_LAMPORT") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => return Ok(None),
    };
    let raw_mint = std::env::var("LOAN_MINT_RAW_PER_LAMPORT_MINT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(
            "LOAN_MINT_RAW_PER_LAMPORT_MINT is required when LOAN_MINT_RAW_PER_LAMPORT is set",
        )?;
    let configured_mint = Pubkey::from_str(raw_mint.trim())
        .map_err(|error| format!("invalid LOAN_MINT_RAW_PER_LAMPORT_MINT: {error}"))?;
    if configured_mint != loan_mint {
        return Ok(None);
    }
    parse_positive_ratio(&raw_ratio).map(Some)
}

fn wsol_identity_ratio(
    loan_mint: Pubkey,
    configured_ratio: Option<(u64, u64)>,
) -> Option<(u64, u64)> {
    if loan_mint == WSOL_MINT {
        Some((1, 1))
    } else {
        configured_ratio
    }
}

fn parse_positive_ratio(raw: &str) -> Result<(u64, u64), Box<dyn Error>> {
    let separator = if raw.contains('/') { '/' } else { ',' };
    let (numerator, denominator) = raw
        .trim()
        .split_once(separator)
        .ok_or("LOAN_MINT_RAW_PER_LAMPORT must be num/den or num,den")?;
    let numerator = numerator.trim().parse::<u64>()?;
    let denominator = denominator.trim().parse::<u64>()?;
    if numerator == 0 || denominator == 0 {
        return Err("LOAN_MINT_RAW_PER_LAMPORT numerator and denominator must be > 0".into());
    }
    let divisor = gcd_u128(u128::from(numerator), u128::from(denominator));
    Ok((
        u64::try_from(u128::from(numerator) / divisor)?,
        u64::try_from(u128::from(denominator) / divisor)?,
    ))
}

/// Sanity band for pool-derived bridge valuations, in bps (300 bps = 3%).
/// A route WSOL pool and the Kamino oracle price for the same loan mint
/// describe the same market, so for a liquid pair they should agree within
/// pool fee + spread + oracle staleness (at most ~1% even for wide-fee
/// pools), whereas skewed/dead pools were observed 16x-8240x off-market.
/// 3% sits far above legitimate disagreement yet far below that skew, so a
/// bridge ratio outside the band is treated as a broken pool and rejected
/// (falling through to the next fallback, ultimately failing closed).
/// Inclusive: a deviation of exactly this many bps is adopted.
const BRIDGE_SANITY_BAND_BPS: u64 = 300;

/// True when `candidate` deviates from `reference` by at most
/// `BRIDGE_SANITY_BAND_BPS`. Compares against the exact band edges
/// `reference * (10000 -+ bps) / 10000` with continued-fraction ordering,
/// so no cross-multiplication can overflow and no float is involved.
/// Zero terms never pass.
fn bridge_ratio_within_sanity_band(candidate: (u64, u64), reference: (u64, u64)) -> bool {
    if candidate.0 == 0 || candidate.1 == 0 || reference.0 == 0 || reference.1 == 0 {
        return false;
    }
    let denominator = match u128::from(reference.1).checked_mul(10_000) {
        Some(denominator) => denominator,
        None => return false,
    };
    let lower_num =
        match u128::from(reference.0).checked_mul(u128::from(10_000u64 - BRIDGE_SANITY_BAND_BPS)) {
            Some(lower_num) => lower_num,
            None => return false,
        };
    let upper_num =
        match u128::from(reference.0).checked_mul(u128::from(10_000u64 + BRIDGE_SANITY_BAND_BPS)) {
            Some(upper_num) => upper_num,
            None => return false,
        };
    let candidate = (u128::from(candidate.0), u128::from(candidate.1));
    compare_positive_fractions(candidate, (lower_num, denominator)) != Ordering::Less
        && compare_positive_fractions(candidate, (upper_num, denominator)) != Ordering::Greater
}

/// Infer loan-mint raw units per lamport only for a closed route that passes
/// through WSOL. Use the more expensive of the two pool-derived valuations.
fn infer_non_wsol_ratio(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    wsol_mint: Pubkey,
) -> Option<(u64, u64)> {
    let dir_a =
        derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None).ok()?;
    let dir_b = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &wsol_mint,
        Some(&loop_def.loan_mint),
    )
    .ok()?;
    let rate_a = dex
        .depth_profile(&loop_def.pool_a, view, dir_a.swap_for_y)
        .and_then(|depth| depth.rate())?;
    let rate_b = dex
        .depth_profile(&loop_def.pool_b, view, dir_b.swap_for_y)
        .and_then(|depth| depth.rate())?;
    let (a_num, a_den) = rate_a;
    if a_num == 0 || a_den == 0 || rate_b.0 == 0 || rate_b.1 == 0 {
        return None;
    }

    // Pool A is loan -> WSOL; invert WSOL-per-loan into loan-per-lamport.
    let inverse_a = (a_den, a_num);
    let conservative = if fraction_greater(inverse_a, rate_b) {
        inverse_a
    } else {
        rate_b
    };
    reduce_fraction(conservative.0, conservative.1)
}

/// Conservative loan-mint raw units per lamport from exact WSOL quotes on
/// route pools that trade the loan mint against WSOL. Every quotable pool
/// and direction contributes a candidate; the most conservative (largest
/// loan-raw per lamport, hence the highest modeled lamport costs) wins, so
/// a single skewed-but-quotable pool can only overstate costs, never
/// understate them. (Previously the first working pool won.)
fn quote_wsol_bridge_ratio(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    route_pools: &[Pubkey],
) -> Option<(u64, u64)> {
    const PROBE_LAMPORTS: u64 = 1_000_000_000;
    let mut pools = Vec::with_capacity(route_pools.len().saturating_add(2));
    pools.extend(route_pools.iter().copied());
    pools.push(loop_def.pool_a);
    pools.push(loop_def.pool_b);
    pools.sort_unstable();
    pools.dedup();
    let mut best: Option<(u128, u128)> = None;
    let mut consider = |candidate: (u128, u128)| {
        if candidate.0 == 0 || candidate.1 == 0 {
            return;
        }
        if best.is_none_or(|current| fraction_greater(candidate, current)) {
            best = Some(candidate);
        }
    };
    for pool in pools {
        let Ok(pair) = dex.pool_mints(&pool, view) else {
            continue;
        };
        if pair.other(&WSOL_MINT) != Some(loop_def.loan_mint) {
            continue;
        }
        if let Ok(direction) = swap_for_input(pair, WSOL_MINT) {
            if let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) {
                if quote.amount_out > 0 {
                    consider((u128::from(quote.amount_out), u128::from(PROBE_LAMPORTS)));
                }
            }
        }
        // The probe snapshot is discovered in the loan-input direction, so the
        // reverse WSOL quote can miss tick arrays. Invert a loan->WSOL quote.
        if let Ok(direction) = swap_for_input(pair, loop_def.loan_mint) {
            if let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) {
                if quote.amount_out > 0 {
                    consider((u128::from(PROBE_LAMPORTS), u128::from(quote.amount_out)));
                }
            }
        }
    }
    best.and_then(|(num, den)| reduce_fraction(num, den))
}

/// Cross-pool conservative WSOL-anchor valuation for non-WSOL loan mints:
/// scan every pool-like key already present in the snapshot (not just the
/// route's own pools) for a loan-mint/WSOL pair, probe exact quotes in both
/// directions, and keep the most conservative (largest loan-raw per
/// lamport) rate. This is the fallback for routes lacking a WSOL leg when
/// Kamino reserve valuation is unavailable. Only snapshot-present pools are
/// used — no extra RPC — and any quote failure simply skips that pool.
fn cross_pool_wsol_anchor_ratio(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loan_mint: Pubkey,
) -> Option<(u64, u64)> {
    const PROBE_LAMPORTS: u64 = 1_000_000_000;
    let mut candidate_pools = view.keys().copied().collect::<Vec<_>>();
    candidate_pools.sort_unstable();
    candidate_pools.dedup();
    let mut best: Option<(u128, u128)> = None;
    let mut consider = |candidate: (u128, u128)| {
        if candidate.0 == 0 || candidate.1 == 0 {
            return;
        }
        if best.is_none_or(|current| fraction_greater(candidate, current)) {
            best = Some(candidate);
        }
    };
    for pool in candidate_pools {
        let Ok(pair) = dex.pool_mints(&pool, view) else {
            continue;
        };
        if pair.other(&WSOL_MINT) != Some(loan_mint) {
            continue;
        }
        if let Ok(direction) = swap_for_input(pair, WSOL_MINT) {
            if let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) {
                if quote.amount_out > 0 {
                    consider((u128::from(quote.amount_out), u128::from(PROBE_LAMPORTS)));
                }
            }
        }
        if let Ok(direction) = swap_for_input(pair, loan_mint) {
            if let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) {
                if quote.amount_out > 0 {
                    consider((u128::from(PROBE_LAMPORTS), u128::from(quote.amount_out)));
                }
            }
        }
    }
    best.and_then(|(num, den)| reduce_fraction(num, den))
}

struct BridgeSelection {
    ratio: (u64, u64),
    source: &'static str,
    from_anchor: bool,
    /// True only when the candidate was band-checked against an independent
    /// reference (Kamino pre-uplift ratio, or the cross-pool anchor banding
    /// an infer/probe candidate). Unverified ratios must fail closed at the
    /// caller: an unbanded pool-derived valuation is an unknown fee input.
    verified: bool,
}

/// Pick the first acceptable bridge valuation (infer, then probe, then
/// cross-pool anchor), holding each candidate to
/// `BRIDGE_SANITY_BAND_BPS` against the best available reference: the
/// pre-uplift Kamino ratio when one was computed, otherwise the anchor
/// (loaded lazily, only when a bridge candidate needs banding or as the
/// final fallback). The anchor itself is banded against the Kamino
/// reference when present. A candidate adopted with no reference at all is
/// returned with `verified=false`; callers must fail closed on it (the
/// previous behavior adopted it as fully costed). `None` means every
/// candidate was rejected or unavailable — callers fail closed.
/// `probe`/`anchor` are thunks so the expensive quotes run only when an
/// earlier candidate was absent or rejected.
fn select_bridge_fallback_ratio<FProbe, FAnchor>(
    infer_ratio: Option<(u64, u64)>,
    probe_ratio: FProbe,
    kamino_reference: Option<(u64, u64)>,
    anchor_ratio: FAnchor,
    infer_source: &'static str,
    probe_source: &'static str,
    anchor_source: &'static str,
) -> Option<BridgeSelection>
where
    FProbe: FnOnce() -> Option<(u64, u64)>,
    FAnchor: FnOnce() -> Option<(u64, u64)>,
{
    let mut probe_fn = Some(probe_ratio);
    let mut anchor_fn = Some(anchor_ratio);
    let mut anchor_cached: Option<(u64, u64)> = None;
    let mut reference = kamino_reference;
    if reference.is_none() && infer_ratio.is_some() && anchor_fn.is_some() {
        anchor_cached = anchor_fn.take().map(|load| load()).unwrap_or(None);
        reference = anchor_cached;
    }
    if let Some(candidate) = infer_ratio.filter(|candidate| {
        reference.is_none_or(|reference| bridge_ratio_within_sanity_band(*candidate, reference))
    }) {
        return Some(BridgeSelection {
            ratio: candidate,
            source: infer_source,
            from_anchor: false,
            verified: reference.is_some(),
        });
    }
    let probe = probe_fn.take().map(|load| load()).unwrap_or(None);
    if reference.is_none() && probe.is_some() && anchor_fn.is_some() {
        anchor_cached = anchor_fn.take().map(|load| load()).unwrap_or(None);
        reference = anchor_cached;
    }
    if let Some(candidate) = probe.filter(|candidate| {
        reference.is_none_or(|reference| bridge_ratio_within_sanity_band(*candidate, reference))
    }) {
        return Some(BridgeSelection {
            ratio: candidate,
            source: probe_source,
            from_anchor: false,
            verified: reference.is_some(),
        });
    }
    if anchor_fn.is_some() {
        anchor_cached = anchor_fn.take().map(|load| load()).unwrap_or(None);
    }
    let anchor = anchor_cached?;
    if let Some(kamino_reference) = kamino_reference {
        if !bridge_ratio_within_sanity_band(anchor, kamino_reference) {
            return None;
        }
    }
    Some(BridgeSelection {
        ratio: anchor,
        source: anchor_source,
        from_anchor: true,
        // The anchor is only verified when banded against Kamino; adopted
        // without any reference it stays unverified for the caller to reject.
        verified: kamino_reference.is_some(),
    })
}

pub(super) fn configured_lamports(name: &str, default: u64) -> Result<(u64, bool), Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) => Ok((value.parse::<u64>()?, true)),
        Err(std::env::VarError::NotPresent) => Ok((default, false)),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn classify_profit(profit_raw: i128, costs_complete: bool) -> &'static str {
    if profit_raw <= 0 {
        "no_positive_size_after_modeled_costs"
    } else if costs_complete {
        "positive_candidate_requires_simulation"
    } else {
        "positive_estimate_costs_incomplete"
    }
}

fn fraction_greater(a: (u128, u128), b: (u128, u128)) -> bool {
    compare_positive_fractions(a, b) == Ordering::Greater
}

/// Compare positive rational values without cross multiplication, which can
/// overflow u128 for valid pool rates. Continued-fraction comparison is exact.
fn compare_positive_fractions(
    (mut a_num, mut a_den): (u128, u128),
    (mut b_num, mut b_den): (u128, u128),
) -> Ordering {
    debug_assert!(a_den > 0 && b_den > 0);
    let mut reverse = false;
    loop {
        let a_whole = a_num / a_den;
        let b_whole = b_num / b_den;
        if a_whole != b_whole {
            let ordering = a_whole.cmp(&b_whole);
            return if reverse {
                ordering.reverse()
            } else {
                ordering
            };
        }

        let a_remainder = a_num % a_den;
        let b_remainder = b_num % b_den;
        let ordering = match (a_remainder == 0, b_remainder == 0) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => {
                a_num = a_den;
                a_den = a_remainder;
                b_num = b_den;
                b_den = b_remainder;
                reverse = !reverse;
                continue;
            }
        };
        return if reverse {
            ordering.reverse()
        } else {
            ordering
        };
    }
}

fn reduce_fraction(num: u128, den: u128) -> Option<(u64, u64)> {
    if num == 0 || den == 0 {
        return None;
    }
    let divisor = gcd_u128(num, den);
    Some((
        u64::try_from(num / divisor).ok()?,
        u64::try_from(den / divisor).ok()?,
    ))
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    use super::*;

    /// Process-unique suffix for per-test provider URLs. Cooldown and
    /// rate-limiter state are process-global maps keyed by
    /// `provider_key(url)` (`scheme://host`), so a fixed host shared by
    /// parallel tests lets one test's cooldown/bucket state leak into
    /// another's. A unique host per test isolates that state; uniqueness
    /// within this test process is sufficient because the maps are too.
    fn unique_provider_suffix() -> u64 {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
    }

    fn unique_provider_url(tag: &str) -> String {
        format!("https://{tag}-{}.example/v2/key", unique_provider_suffix())
    }

    #[test]
    fn helius_priority_fee_level_rounds_up_to_supported_percentile() {
        let levels = serde_json::json!({
            "min": 1,
            "low": 25,
            "medium": 50,
            "high": 75,
            "veryHigh": 95,
            "unsafeMax": 100,
        });
        assert_eq!(
            select_helius_priority_fee_level(&levels, 0),
            Some(("min", 1))
        );
        assert_eq!(
            select_helius_priority_fee_level(&levels, 2_500),
            Some(("low", 25))
        );
        assert_eq!(
            select_helius_priority_fee_level(&levels, 5_000),
            Some(("medium", 50))
        );
        assert_eq!(
            select_helius_priority_fee_level(&levels, 7_500),
            Some(("high", 75))
        );
        assert_eq!(
            select_helius_priority_fee_level(&levels, 9_000),
            Some(("veryHigh", 95))
        );
        assert_eq!(
            select_helius_priority_fee_level(&levels, 10_000),
            Some(("veryHigh", 95))
        );
    }
    #[test]
    fn helius_priority_fee_host_reuses_authenticated_rpc_endpoint() {
        let rpc_urls = vec![
            "https://mainnet.helius-rpc.com/?api-key=redacted-test-key".to_string(),
            "https://rpc.solami.dev".to_string(),
        ];
        assert_eq!(
            resolve_helius_priority_fee_url_from(Some("mainnet.helius-rpc.com"), &rpc_urls),
            Some(rpc_urls[0].clone())
        );
        assert_eq!(
            resolve_helius_priority_fee_url_from(Some("https://fees.example/v1"), &rpc_urls),
            Some("https://fees.example/v1".to_string())
        );
        assert_eq!(
            resolve_helius_priority_fee_url_from(None, &rpc_urls),
            Some(rpc_urls[0].clone())
        );
    }
    #[test]
    fn parses_and_reduces_configured_loan_mint_ratio() {
        assert_eq!(parse_positive_ratio("150/10").unwrap(), (15, 1));
        assert_eq!(parse_positive_ratio(" 3, 7 ").unwrap(), (3, 7));
    }

    #[test]
    fn wsol_cost_conversion_is_exact_identity() {
        assert_eq!(
            WSOL_MINT,
            Pubkey::from_str_const("So11111111111111111111111111111111111111112")
        );
        assert_eq!(wsol_identity_ratio(WSOL_MINT, Some((999, 2))), Some((1, 1)));
        assert_eq!(
            wsol_identity_ratio(Pubkey::new_unique(), Some((999, 2))),
            Some((999, 2))
        );
    }

    #[test]
    fn rejects_unenforceable_price_age_bounds() {
        assert_eq!(max_price_age_seconds(0), None);
        assert_eq!(max_price_age_seconds(999), None);
        assert_eq!(max_price_age_seconds(1_000), Some(1));
        assert_eq!(max_price_age_seconds(5_999), Some(5));
        // Hard ceiling restored to the committed 120s (300s loosening
        // reverted 2026-12-27); larger values clamp to Some(120).
        assert_eq!(max_price_age_seconds(120_000), Some(120));
        assert_eq!(max_price_age_seconds(300_000), Some(120));
        assert_eq!(max_price_age_seconds(u64::MAX), Some(120));
        // SCAN_MAX_KAMINO_PRICE_AGE_SECS (pure form) only lowers the ceiling
        // and never overrides a tighter MAX_PRICE_AGE_MS.
        assert_eq!(max_price_age_seconds_with_cap(300_000, Some(45)), Some(45));
        assert_eq!(max_price_age_seconds_with_cap(300_000, Some(0)), Some(1));
        assert_eq!(max_price_age_seconds_with_cap(30_000, Some(300)), Some(30));
    }

    #[test]
    fn stale_kamino_price_uplift_applies_above_60_seconds_within_120s_ceiling() {
        assert!(!stale_uplift_applies(None));
        assert!(!stale_uplift_applies(Some(0)));
        assert!(!stale_uplift_applies(Some(30)));
        assert!(!stale_uplift_applies(Some(60)));
        assert!(stale_uplift_applies(Some(61)));
        assert!(stale_uplift_applies(Some(90)));
        // At the 120s hard ceiling the pure predicate is still
        // uplift-eligible; ages > 120s are rejected upstream by the
        // freshness gate in `kamino_snapshot_ratio` (via
        // `raw_units_per_lamport`) and never reach the uplift, so no
        // >120s reachability is asserted here.
        assert!(stale_uplift_applies(Some(120)));
        // +500 bps multiplies raw-per-lamport by 10500/10000, reduced.
        assert_eq!(apply_stale_price_uplift((100, 3), true), Some((35, 1)));
        assert_eq!(apply_stale_price_uplift((1, 1), true), Some((21, 20)));
        assert_eq!(apply_stale_price_uplift((100, 3), false), Some((100, 3)));
    }

    #[test]
    fn stale_uplift_compresses_u64_max_scale_ratios_without_going_below_exact() {
        // The exact uplifted value of (u64::MAX, 2) is
        // (u64::MAX * 10500) / (2 * 10000); its reduced terms exceed u64,
        // which used to fail the whole Kamino valuation. Ceiling
        // compression must return a fitting pair that is still >= exact.
        let (num, den) = apply_stale_price_uplift((u64::MAX, 2), true)
            .expect("u64::MAX-scale ratio must compress, not overflow");
        assert!(den > 0);
        let exact = (u128::from(u64::MAX) * 10_500, 2u128 * 10_000);
        assert_ne!(
            compare_positive_fractions((u128::from(num), u128::from(den)), exact),
            Ordering::Less,
            "compressed uplift must never be below the exact uplifted ratio"
        );
        // A fresh (<60s, non-stale) price is returned unchanged, even at
        // u64::MAX scale.
        assert_eq!(
            apply_stale_price_uplift((u64::MAX, 2), false),
            Some((u64::MAX, 2))
        );
        // No u64 pair is >= (u64::MAX * 10500) / 10000, so that input
        // still fails closed instead of silently rounding down.
        assert_eq!(apply_stale_price_uplift((u64::MAX, 1), true), None);
        assert_eq!(apply_stale_price_uplift((0, 1), true), None);
        assert_eq!(apply_stale_price_uplift((1, 0), true), None);
    }

    #[test]
    fn bridge_sanity_band_accepts_in_band_and_rejects_off_market_ratios() {
        let reference = (100, 1);
        assert!(bridge_ratio_within_sanity_band((100, 1), reference));
        assert!(bridge_ratio_within_sanity_band((102, 1), reference));
        assert!(bridge_ratio_within_sanity_band((103, 1), reference));
        assert!(bridge_ratio_within_sanity_band((97, 1), reference));
        assert!(!bridge_ratio_within_sanity_band((104, 1), reference));
        assert!(!bridge_ratio_within_sanity_band((96, 1), reference));
        // 100x off-market (the observed skewed-pool failure) is rejected.
        assert!(!bridge_ratio_within_sanity_band((10_000, 1), reference));
        assert!(!bridge_ratio_within_sanity_band((1, 1), reference));
        assert!(!bridge_ratio_within_sanity_band((0, 1), reference));
        assert!(!bridge_ratio_within_sanity_band((100, 1), (0, 1)));
    }

    #[test]
    fn bridge_selection_bands_against_kamino_and_fails_closed() {
        let kamino = Some((100, 1));
        // Infer (100x), probe (100x low) and anchor (200x) all deviate
        // from the Kamino reference: nothing is adopted.
        let rejected = select_bridge_fallback_ratio(
            Some((10_000, 1)),
            || Some((1, 1)),
            kamino,
            || Some((20_000, 1)),
            "route-wsol-bridge-infer-fallback",
            "route-wsol-bridge-probe-fallback",
            "cross-pool-wsol-anchor-fallback",
        );
        assert!(rejected.is_none(), "off-market bridge must fail closed");
        // Both bridge candidates rejected, but an in-band anchor is
        // adopted as the fall-through.
        let anchored = select_bridge_fallback_ratio(
            Some((10_000, 1)),
            || Some((1, 1)),
            kamino,
            || Some((101, 1)),
            "route-wsol-bridge-infer-fallback",
            "route-wsol-bridge-probe-fallback",
            "cross-pool-wsol-anchor-fallback",
        )
        .expect("in-band anchor must be adopted");
        assert_eq!(anchored.ratio, (101, 1));
        assert!(anchored.from_anchor);
        assert!(
            anchored.verified,
            "anchor banded against Kamino is verified"
        );
        assert_eq!(anchored.source, "cross-pool-wsol-anchor-fallback");
    }

    #[test]
    fn bridge_selection_adopts_in_band_candidates_with_distinct_sources() {
        let kamino = Some((100, 1));
        // In-band infer wins without ever probing.
        let inferred = select_bridge_fallback_ratio(
            Some((102, 1)),
            || panic!("probe must not run when infer is adopted"),
            kamino,
            || panic!("anchor must not run when infer is adopted"),
            "route-wsol-bridge-infer-fallback",
            "route-wsol-bridge-probe-fallback",
            "cross-pool-wsol-anchor-fallback",
        )
        .expect("in-band infer must be adopted");
        assert_eq!(inferred.ratio, (102, 1));
        assert!(!inferred.from_anchor);
        assert!(inferred.verified);
        assert_eq!(inferred.source, "route-wsol-bridge-infer-fallback");
        // Off-band infer falls through to an in-band probe, distinctly
        // labeled.
        let probed = select_bridge_fallback_ratio(
            Some((10_000, 1)),
            || Some((99, 1)),
            kamino,
            || panic!("anchor must not run when probe is adopted"),
            "route-wsol-bridge-infer-fallback",
            "route-wsol-bridge-probe-fallback",
            "cross-pool-wsol-anchor-fallback",
        )
        .expect("in-band probe must be adopted");
        assert_eq!(probed.ratio, (99, 1));
        assert!(!probed.from_anchor);
        assert!(probed.verified);
        assert_eq!(probed.source, "route-wsol-bridge-probe-fallback");
        assert_ne!(inferred.source, probed.source);
        // With no Kamino reference, the anchor bands the bridge: an infer
        // 100x off the anchor is rejected in favor of the anchor itself.
        let anchored = select_bridge_fallback_ratio(
            Some((10_000, 1)),
            || Some((10_000, 1)),
            None,
            || Some((100, 1)),
            "route-wsol-bridge-infer",
            "route-wsol-bridge-probe",
            "cross-pool-wsol-anchor",
        )
        .expect("anchor must be adopted when bridge is off-band vs anchor");
        assert_eq!(anchored.ratio, (100, 1));
        assert!(anchored.from_anchor);
        assert!(
            !anchored.verified,
            "anchor adopted without any Kamino reference stays unverified for the caller to reject"
        );
        assert_eq!(anchored.source, "cross-pool-wsol-anchor");
        // With no reference and no anchor, the candidate is still returned
        // but marked unverified; callers fail closed on it instead of
        // treating unknown fee inputs as cost-complete.
        let unverified = select_bridge_fallback_ratio(
            Some((10_000, 1)),
            || Some((1, 1)),
            None,
            || None,
            "route-wsol-bridge-infer",
            "route-wsol-bridge-probe",
            "cross-pool-wsol-anchor",
        )
        .expect("no reference available keeps the candidate but unverified");
        assert_eq!(unverified.ratio, (10_000, 1));
        assert_eq!(unverified.source, "route-wsol-bridge-infer");
        assert!(!unverified.verified);
        // Infer banded against the anchor alone (no Kamino) IS verified:
        // two independent derivations agreeing within the sanity band.
        let anchor_banded = select_bridge_fallback_ratio(
            Some((101, 1)),
            || panic!("probe must not run when infer bands against anchor"),
            None,
            || Some((100, 1)),
            "route-wsol-bridge-infer",
            "route-wsol-bridge-probe",
            "cross-pool-wsol-anchor",
        )
        .expect("infer within band of anchor must be adopted");
        assert_eq!(anchor_banded.ratio, (101, 1));
        assert!(anchor_banded.verified);
    }

    #[test]
    fn normalized_notional_cap_is_consistent_for_wsol_and_non_wsol_mints() {
        assert_eq!(
            effective_max_notional_raw(1_000_000_000_000, 8_000_000_000, Some((1, 1)))
                .expect("WSOL identity valuation"),
            8_000_000_000
        );
        assert_eq!(
            effective_max_notional_raw(1_000_000_000_000, 8_000_000_000, Some((59, 1_000)))
                .expect("non-WSOL valuation"),
            472_000_000
        );
        assert_eq!(
            effective_max_notional_raw(50_000_000, 8_000_000_000, Some((1, 1)))
                .expect("stricter mint cap"),
            50_000_000
        );
        assert!(
            effective_max_notional_raw(1_000_000, 8_000_000_000, None).is_err(),
            "a finite normalized cap fails closed without a trusted valuation"
        );
        assert!(effective_max_notional_raw(1_000_000, 8_000_000_000, Some((1, 0))).is_err());
    }

    #[test]
    fn scanner_notional_cap_is_opt_in_and_matches_the_live_mint_valuation() {
        assert_eq!(
            scan_notional_cap_raw(None, None, None).expect("default scanner cap"),
            arb_config::UNLIMITED_CAP
        );
        assert_eq!(
            scan_notional_cap_raw(Some("50000000"), None, None).expect("raw-unit canary cap"),
            50_000_000
        );
        assert_eq!(
            scan_notional_cap_raw(Some("UNLIMITED"), Some("100000000"), Some((1, 1)))
                .expect("WSOL lamport cap"),
            100_000_000
        );
        assert_eq!(
            scan_notional_cap_raw(Some("50000000"), Some("100000000"), Some((1, 1)))
                .expect("stricter of both caps"),
            50_000_000
        );
        assert!(
            scan_notional_cap_raw(None, Some("100000000"), None).is_err(),
            "finite lamport cap must fail closed without a fresh valuation"
        );
        assert!(scan_notional_cap_raw(Some("0"), None, None).is_err());
        assert!(scan_notional_cap_raw(Some("not-a-cap"), None, None).is_err());
    }

    #[test]
    fn rejects_zero_or_malformed_configured_ratio() {
        assert!(parse_positive_ratio("0/1").is_err());
        assert!(parse_positive_ratio("1/0").is_err());
        assert!(parse_positive_ratio("not-a-ratio").is_err());
    }

    #[test]
    fn conservative_wsol_bridge_valuation_uses_higher_cost_rate() {
        let a_inverse = (150u128, 1u128);
        let b_rate = (140u128, 1u128);
        assert!(fraction_greater(a_inverse, b_rate));
        assert_eq!(reduce_fraction(a_inverse.0, a_inverse.1), Some((150, 1)));
        assert!(!fraction_greater(b_rate, a_inverse));
    }

    #[test]
    fn compares_large_pool_rates_without_u128_cross_product_overflow() {
        let larger = (u128::MAX, 2);
        let smaller = (u128::MAX, 3);
        assert!(fraction_greater(larger, smaller));
        assert!(!fraction_greater(smaller, larger));
        assert_eq!(compare_positive_fractions((1, 3), (2, 6)), Ordering::Equal);
    }

    #[test]
    fn priority_fee_costs_require_fresh_market_samples() {
        assert!(!priority_fee_sample_source_is_fresh(
            0,
            "rpc-route-writable-no-cache-background-refresh"
        ));
        assert!(!priority_fee_sample_source_is_fresh(
            150,
            "rpc-route-writable-stale-cache-background-refresh"
        ));
        assert!(!priority_fee_sample_source_is_fresh(
            0,
            "configured-cap-rpc-rate-limited"
        ));
        assert!(priority_fee_sample_source_is_fresh(
            150,
            "rpc-route-writable-fresh"
        ));
        assert!(priority_fee_sample_source_is_fresh(
            150,
            "rpc-route-writable-fresh-cached-fresh"
        ));
        assert!(priority_fee_sample_source_is_fresh(
            1,
            "helius-priority-fee-api-veryHigh"
        ));
    }

    #[test]
    fn sample_converted_priority_fee_never_understates_flat_fallback() {
        // No samples -> flat fallback.
        assert_eq!(
            sample_converted_priority_fee(&[], 9_000, 400_000, 25_000, 100_000),
            (25_000, "flat_fallback")
        );
        // Cold market: rate 10 µlamports/CU × 400k CU = 4 lamports -> the
        // policy floor wins, but a present sample floored to it is labeled
        // distinctly from the missing-sample fallback above (Phase 21 P0-4).
        assert_eq!(
            sample_converted_priority_fee(&[10, 12, 11], 9_000, 400_000, 25_000, 100_000),
            (25_000, "sample_floored_to_fallback")
        );
        // Hot market: p90 rate 500 × 400k / 1e6 = 200 lamports... still below
        // flat; use rate 100_000 -> 40_000 lamports > flat, under cap.
        assert_eq!(
            sample_converted_priority_fee(
                &[100_000, 90_000, 80_000],
                9_000,
                400_000,
                25_000,
                100_000
            ),
            (40_000, "sample_converted")
        );
        // Extreme rate caps at the operator maximum.
        let (lamports, basis) =
            sample_converted_priority_fee(&[10_000_000], 9_000, 1_400_000, 25_000, 100_000);
        assert_eq!((lamports, basis), (100_000, "sample_converted"));
        // Ceiling conversion: rate 1 × 1 CU -> ceil(1/1e6) = 1 lamport > 0 flat.
        let (lamports, _) = sample_converted_priority_fee(&[1], 10_000, 1, 0, 100_000);
        assert_eq!(lamports, 1);
    }

    #[test]
    fn incomplete_cost_quote_explains_each_unconfigured_input() {
        let quote = ExternalCostQuote {
            costs: ExternalCosts {
                network_fee_lamports: 5_000,
                priority_fee_lamports: 0,
                tip_lamports: 0,
                raw_per_lamport: Some((2, 1)),
            },
            costs_complete: false,
            valuation_source: "kamino-reserve",
            base_fee_configured: false,
            priority_fee_configured: false,
            tip_configured: false,
            conversion_complete: true,
            priority_fee_source: "test-fallback".to_string(),
            priority_fee_status: PriorityFeeStatus::FallbackEstimate,
            priority_fee_provider: None,
            priority_fee_observation_timestamp_ms: None,
            priority_fee_observation_slot: None,
            priority_fee_sample_age_ms: None,
            priority_fee_raw_cu_price_micro_lamports: None,
            priority_fee_budget_capped: false,
            priority_fee_sample_count: 0,
            priority_fee_percentile_bps: 7_500,
            priority_fee_basis: "flat_fallback",
            fee_snapshot: test_fee_snapshot(0, 0),
            jito_tip_source: "jito-tip-policy-missing",
            jito_tip_status: "missing",
            jito_tip_applicable: true,
            jito_tip_profit_bps: None,
            max_tip_lamports: 500_000,
            min_jito_tip_lamports: 1_000,
            valuation_fallback_reason: None,
        };

        assert_eq!(
            quote.incomplete_reasons(),
            vec![
                "base_fee_uses_code_default_not_explicit_config",
                "priority_fee_not_explicitly_configured",
                "priority_fee_market_sample_missing_or_stale",
                "jito_tip_not_explicitly_configured",
            ]
        );
    }

    #[test]
    fn priority_fee_samples_are_cached_per_exact_writable_account_set() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let accounts = vec![first, second];
        let refresh = std::time::Duration::from_secs(60);
        let samples = vec![0, 10, 20, 30];

        cache_priority_fee_samples(
            &accounts,
            samples.clone(),
            "rpc-route-writable-fresh",
            refresh,
        );

        assert_eq!(
            cached_priority_fee_samples(&accounts, refresh),
            Some((samples, true, "rpc-route-writable-fresh".to_string()))
        );
        assert_eq!(
            cached_priority_fee_samples(&[first], refresh),
            None,
            "a different writable set must not reuse another route's fee market"
        );
    }

    #[test]
    fn priority_fee_lookup_falls_back_when_writable_account_set_is_invalid() {
        let refresh = std::time::Duration::from_secs(1);
        let (empty_samples, empty_source) = recent_priority_fee_samples(&[], &[], 9_000, refresh);
        assert!(empty_samples.is_empty());
        assert_eq!(empty_source, "configured-cap-no-writable-route-accounts");

        let too_many_accounts = (0..=MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS)
            .map(|_| Pubkey::new_unique())
            .collect::<Vec<_>>();
        let (samples, source) =
            recent_priority_fee_samples(&[], &too_many_accounts, 9_000, refresh);
        assert!(samples.is_empty());
        assert_eq!(source, "configured-cap-over-128-writable-accounts");
    }

    #[test]
    fn priority_fee_provider_circuit_breaker_rate_limiter_and_single_flight() {
        let now = std::time::Instant::now();
        // Per-test unique hosts: the global cooldown/rate-limiter maps are
        // keyed by `provider_key(url)`, so fixed hosts could be perturbed
        // by a parallel test reusing them.
        let suffix = unique_provider_suffix();
        let bad_url = format!("https://bad-provider-{suffix}.example/v2/secret");
        let good_url = format!("https://good-provider-{suffix}.example/v2/secret");
        let bad = provider_key(&bad_url);
        let good = provider_key(&good_url);
        // Verify provider_key strips secrets/paths cleanly.
        assert_eq!(bad, format!("https://bad-provider-{suffix}.example"));
        assert_eq!(good, format!("https://good-provider-{suffix}.example"));

        // Per-provider isolation: cooling down bad never blocks good.
        set_provider_cooldown(&bad, now, std::time::Duration::from_secs(5));
        assert!(provider_cooldown_active(&bad, now));
        assert!(!provider_cooldown_active(&good, now));

        let isolated_inflight = std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        });
        let unique_accounts = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let (samples, source) = recent_priority_fee_samples_with_inflight(
            &[bad_url],
            &unique_accounts,
            9_000,
            std::time::Duration::from_secs(5),
            &isolated_inflight,
        );
        assert!(samples.is_empty());
        assert_eq!(source, "configured-cap-rpc-unavailable-cooldown");

        // Clear cooldown so sibling tests stay isolated.
        set_provider_cooldown(&bad, now, std::time::Duration::ZERO);
        assert!(!provider_cooldown_active(&bad, now));

        // Token bucket enforces integer RPS cap and refills cleanly.
        let mut bucket = PriorityFeeTokenBucket::new(2, now);
        assert!(bucket.try_acquire(now));
        assert!(bucket.try_acquire(now));
        assert!(!bucket.try_acquire(now));
        assert!(bucket.try_acquire(now + std::time::Duration::from_millis(500)));

        // Single-flight deduplication and bounded concurrency cap (2) tested
        // against an isolated state instance so parallel tests never contend.
        let mut inflight = PriorityFeeInFlightState {
            keys: HashSet::new(),
        };
        let k1 = vec![Pubkey::new_unique()];
        let k2 = vec![Pubkey::new_unique()];
        let k3 = vec![Pubkey::new_unique()];
        assert!(matches!(
            try_begin_in_flight(&mut inflight, &k1, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
        assert!(matches!(
            try_begin_in_flight(&mut inflight, &k1, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::Deduplicated
        ));
        assert!(matches!(
            try_begin_in_flight(&mut inflight, &k2, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
        assert!(matches!(
            try_begin_in_flight(&mut inflight, &k3, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::ConcurrencySaturated
        ));
        inflight.keys.remove(&k1);
        assert!(matches!(
            try_begin_in_flight(&mut inflight, &k3, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
    }

    #[test]
    fn priority_fee_concurrency_guard_never_exceeds_bound_under_parallel_load() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let acquired = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let active = Arc::clone(&active);
            let max_seen = Arc::clone(&max_seen);
            let acquired = Arc::clone(&acquired);
            handles.push(std::thread::spawn(move || {
                for _ in 0..25 {
                    let key = vec![Pubkey::new_unique()];
                    if matches!(try_begin_priority_fee_fetch(&key), InFlightPermit::Acquired) {
                        let _guard = PriorityFeeFetchGuard {
                            lock: SCAN_PRIORITY_FEE_IN_FLIGHT.get().expect("initialized"),
                            accounts: &key,
                        };
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_seen.fetch_max(cur, Ordering::SeqCst);
                        acquired.fetch_add(1, Ordering::SeqCst);
                        std::thread::yield_now();
                        active.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("stress thread");
        }
        assert!(acquired.load(Ordering::SeqCst) > 0);
        assert!(
            max_seen.load(Ordering::SeqCst) <= MAX_CONCURRENT_PRIORITY_FEE_FETCHES,
            "observed concurrent fetches {} > bound {}",
            max_seen.load(Ordering::SeqCst),
            MAX_CONCURRENT_PRIORITY_FEE_FETCHES
        );
    }

    #[test]
    fn phase6_fee_cooldown_classes_backoff_retry_and_pool_separation() {
        use std::time::Duration;
        let refresh = Duration::from_secs(10);

        // Error classification: 429 / 403 / invalid / transient stay distinct.
        assert_eq!(
            classify_fee_provider_error_text("HTTP 429 Too Many Requests"),
            FeeProviderFailure::RateLimited
        );
        assert_eq!(
            classify_fee_provider_error_text("403 Forbidden"),
            FeeProviderFailure::Forbidden
        );
        assert_eq!(
            classify_fee_provider_error_text("request timed out after 400ms"),
            FeeProviderFailure::Transient
        );
        assert_eq!(
            fee_provider_failure_from_http_status(429),
            FeeProviderFailure::RateLimited
        );
        assert_eq!(
            fee_provider_failure_from_http_status(403),
            FeeProviderFailure::Forbidden
        );
        assert_eq!(
            fee_provider_failure_from_http_status(500),
            FeeProviderFailure::Transient
        );

        // Transient: short bounded exponential backoff, NOT the full refresh.
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::Transient, 1, refresh),
            Duration::from_secs(1)
        );
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::Transient, 2, refresh),
            Duration::from_secs(2)
        );
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::Transient, 3, refresh),
            Duration::from_secs(4)
        );
        // Shift is capped at 3, so streak 9 stays at 1s * 8 = 8s (below the
        // refresh-derived 10s cap).
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::Transient, 9, refresh),
            Duration::from_secs(8)
        );
        // RateLimited: at least refresh, doubling, capped at 60s.
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::RateLimited, 1, refresh),
            Duration::from_secs(10)
        );
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::RateLimited, 4, refresh),
            Duration::from_secs(60)
        );
        // Forbidden: long flat cooldown; InvalidSample: never cools down.
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::Forbidden, 1, refresh),
            Duration::from_secs(30)
        );
        assert_eq!(
            fee_provider_cooldown_duration(FeeProviderFailure::InvalidSample, 5, refresh),
            Duration::ZERO
        );

        // Bounded retry predicate: only with comfortable remaining budget,
        // and only once.
        assert!(fee_should_retry_transient(
            Duration::from_millis(400),
            false
        ));
        assert!(!fee_should_retry_transient(
            Duration::from_millis(100),
            false
        ));
        assert!(!fee_should_retry_transient(
            Duration::from_millis(2_000),
            true
        ));

        // Sync timeout config: default 400ms preserved, clamped 100..=2000.
        assert_eq!(
            sync_priority_fee_timeout_from_value(None),
            Duration::from_millis(400)
        );
        assert_eq!(
            sync_priority_fee_timeout_from_value(Some("1500")),
            Duration::from_millis(1_500)
        );
        assert_eq!(
            sync_priority_fee_timeout_from_value(Some("10")),
            Duration::from_millis(100)
        );
        assert_eq!(
            sync_priority_fee_timeout_from_value(Some("999999")),
            Duration::from_millis(2_000)
        );
        assert_eq!(
            sync_priority_fee_timeout_from_value(Some("not-a-number")),
            Duration::from_millis(400)
        );

        // Phase 6 pool separation: a saturated background pool must not
        // saturate the dedicated sync pool (isolated states, no globals).
        let mut background = PriorityFeeInFlightState {
            keys: HashSet::new(),
        };
        let mut sync = PriorityFeeInFlightState {
            keys: HashSet::new(),
        };
        let ka = vec![Pubkey::new_unique()];
        let kb = vec![Pubkey::new_unique()];
        let kc = vec![Pubkey::new_unique()];
        assert!(matches!(
            try_begin_in_flight(&mut background, &ka, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
        assert!(matches!(
            try_begin_in_flight(&mut background, &kb, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
        assert!(matches!(
            try_begin_in_flight(&mut background, &kc, MAX_CONCURRENT_PRIORITY_FEE_FETCHES),
            InFlightPermit::ConcurrencySaturated
        ));
        // The same account set that the saturated background pool rejected
        // is still acquirable in the independent sync pool.
        assert!(matches!(
            try_begin_in_flight(&mut sync, &kc, MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
        // Sync pool bound itself is enforced independently.
        let kd = vec![Pubkey::new_unique()];
        let ke = vec![Pubkey::new_unique()];
        assert!(matches!(
            try_begin_in_flight(&mut sync, &kd, MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES),
            InFlightPermit::Acquired
        ));
        assert!(matches!(
            try_begin_in_flight(&mut sync, &ke, MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES),
            InFlightPermit::ConcurrencySaturated
        ));
    }

    #[test]
    fn background_priority_fee_refresh_permit_is_single_flight_until_dropped() {
        // Isolated lock, mirroring the existing single-flight test above, so
        // parallel tests contending on the global in-flight set cannot flake
        // this (the global cap is only 2 concurrent fetches).
        let isolated = std::sync::Arc::new(std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        }));
        let k1 = vec![Pubkey::new_unique()];
        let k2 = vec![Pubkey::new_unique()];
        let k3 = vec![Pubkey::new_unique()];
        let permit = try_begin_background_priority_fee_refresh_in(&isolated, &k1)
            .expect("first background refresh must acquire the permit");
        assert!(
            try_begin_background_priority_fee_refresh_in(&isolated, &k1).is_none(),
            "a concurrent refresh for the same account set must be deduplicated before spawn"
        );
        let permit2 = try_begin_background_priority_fee_refresh_in(&isolated, &k2)
            .expect("a distinct account set must acquire while under the cap");
        assert!(
            try_begin_background_priority_fee_refresh_in(&isolated, &k3).is_none(),
            "background permits must respect the same concurrency cap as synchronous fetches"
        );
        drop(permit);
        let permit3 = try_begin_background_priority_fee_refresh_in(&isolated, &k3)
            .expect("the permit must be re-acquirable after the holder drops it");
        drop(permit2);
        drop(permit3);
    }

    #[test]
    fn per_provider_rate_limiter_isolates_saturated_provider_from_healthy_backup() {
        let now = std::time::Instant::now();
        let p_a = format!("https://rate-test-a-{}.example", Pubkey::new_unique());
        let p_b = format!("https://rate-test-b-{}.example", Pubkey::new_unique());
        for _ in 0..DEFAULT_PRIORITY_FEE_MAX_RPS {
            assert!(try_acquire_provider_rate_token(&p_a, now));
        }
        assert!(
            !try_acquire_provider_rate_token(&p_a, now),
            "provider A must be exhausted after hitting its token budget"
        );
        assert!(
            try_acquire_provider_rate_token(&p_b, now),
            "independent healthy provider B must remain unblocked"
        );
    }

    #[test]
    fn stale_cache_is_distinguished_from_fresh_and_returned_on_cooldown() {
        let accounts = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let tiny_ttl = std::time::Duration::from_millis(5);
        cache_priority_fee_samples(
            &accounts,
            vec![42_000],
            "rpc-route-writable-fresh",
            tiny_ttl,
        );
        std::thread::sleep(std::time::Duration::from_millis(15));
        let cached = cached_priority_fee_samples(&accounts, tiny_ttl)
            .expect("stale entry must remain within stale window");
        assert!(!cached.1, "expired TTL must be flagged is_fresh=false");
        assert_eq!(cached.0, vec![42_000]);

        let now = std::time::Instant::now();
        // Per-test unique host so this test's cooldown/rate-limiter entries
        // in the process-global maps cannot be perturbed by (or perturb) a
        // parallel test. `provider_key` reduces the URL to `scheme://host`,
        // so uniqueness must be in the host, not the path/key suffix.
        let p_url = unique_provider_url("stale-cd-test");
        let p_key = provider_key(&p_url);
        set_provider_cooldown(&p_key, now, std::time::Duration::from_secs(5));
        // Isolated in-flight state (existing seam, as in the circuit-breaker
        // test above): the global in-flight cap (2) is checked before the
        // provider cooldown loop, so parallel fetches saturating it would
        // otherwise return `rpc-route-writable-stale-saturated` instead of
        // the cooldown label asserted below.
        let isolated_inflight = std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        });
        let (samples, source) = recent_priority_fee_samples_with_inflight(
            &[p_url],
            &accounts,
            9_000,
            tiny_ttl,
            &isolated_inflight,
        );
        assert_eq!(samples, vec![42_000]);
        assert_eq!(source, "rpc-route-writable-stale-cooldown");
        set_provider_cooldown(&p_key, now, std::time::Duration::ZERO);
    }

    #[test]
    fn jito_tip_policy_matches_bundle_execution_configuration() {
        assert_eq!(
            resolve_jito_tip_policy(false, Some(500), 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-bundle-disabled",
                dynamic_profit_bps: None
            }
        );
        assert!(resolve_jito_tip_policy(false, None, 2_000, 500_000, 1_000).is_err());
        assert_eq!(
            resolve_jito_tip_policy(true, Some(250), 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-dynamic-profit-share",
                dynamic_profit_bps: Some(250)
            }
        );
        assert_eq!(
            resolve_jito_tip_policy(true, Some(0), 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-dynamic-profit-share",
                dynamic_profit_bps: None
            }
        );
        assert_eq!(
            resolve_jito_tip_policy(true, None, 500, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 1_000,
                configured: true,
                source: "scan-fixed-tip-override",
                dynamic_profit_bps: None
            }
        );
        assert!(resolve_jito_tip_policy(true, Some(10_001), 0, 500_000, 1_000).is_err());
        assert!(resolve_jito_tip_policy(true, None, 500, 500, 1_000).is_err());
        assert_eq!(
            resolve_jito_tip_policy(true, None, 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: false,
                source: "jito-tip-policy-missing",
                dynamic_profit_bps: None
            }
        );
    }

    #[test]
    fn jito_bundle_effective_requires_submission_authorization() {
        // Shadow scanner with the raw env flag set (the deployed .env
        // combination) must never model a bundle tip.
        assert!(!jito_bundle_effective(
            true,
            Some("shadow"),
            Some("shadow"),
            false
        ));
        assert!(!jito_bundle_effective(true, Some("shadow"), None, true));
        assert!(!jito_bundle_effective(true, Some("read-only"), None, true));
        // Production-shaped authorization is required in full.
        assert!(!jito_bundle_effective(
            true,
            Some("production"),
            None,
            false
        ));
        assert!(!jito_bundle_effective(
            true,
            Some("production"),
            Some("shadow"),
            true
        ));
        assert!(!jito_bundle_effective(
            false,
            Some("production"),
            None,
            true
        ));
        assert!(!jito_bundle_effective(true, None, None, true));
        assert!(!jito_bundle_effective(true, Some("live"), None, true));
        assert!(jito_bundle_effective(true, Some("production"), None, true));
        assert!(jito_bundle_effective(
            true,
            Some("Canary"),
            Some("production"),
            true
        ));
        // The guarded-disabled policy is configured-complete with tip 0, so
        // shadow evaluations are not rejected as "tip not configured".
        assert_eq!(
            resolve_jito_tip_policy(
                jito_bundle_effective(true, Some("shadow"), Some("shadow"), false),
                None,
                0,
                100_000,
                1_000,
            )
            .unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-bundle-disabled",
                dynamic_profit_bps: None
            }
        );
    }

    #[test]
    fn kamino_valuation_without_live_reserve_snapshots_fails_closed() {
        // Pricing models no assumed Kamino flash fee and no assumed
        // lamport valuation: without the live reserve snapshots in the
        // view, `kamino_snapshot_ratio` must error (callers then fail
        // closed or use an explicit non-Kamino fallback), never invent a
        // rate such as the historical 0.001% flash-fee example.
        let flash = KaminoKlendAdapter::mainnet(0);
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(200),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            HashMap::new(),
        );
        let valuation =
            kamino_snapshot_ratio(&flash, &view, Pubkey::new_unique(), Pubkey::new_unique());
        assert_eq!(
            valuation.pre_uplift_reference, None,
            "no reserve snapshots means no pre-uplift Kamino reference either"
        );
        let err = valuation
            .result
            .expect_err("missing live Kamino reserves must not yield an assumed valuation");
        assert!(
            err.to_string()
                .contains("missing WSOL price-reserve snapshot"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn phase5_fee_completeness_live_stale_invalid_cap_overflow_and_jito_na() {
        // 1. Fresh live-observed status qualifies as fresh market observation; fallback/stale do not.
        assert!(PriorityFeeStatus::LiveObserved.is_fresh_market_observation());
        assert!(PriorityFeeStatus::FreshCachedObservation.is_fresh_market_observation());
        assert!(PriorityFeeStatus::BudgetCapped.is_fresh_market_observation());
        assert!(!PriorityFeeStatus::StaleObservation.is_fresh_market_observation());
        assert!(!PriorityFeeStatus::FallbackEstimate.is_fresh_market_observation());
        assert!(!PriorityFeeStatus::ProviderUnavailable.is_fresh_market_observation());
        assert!(!PriorityFeeStatus::InvalidSample.is_fresh_market_observation());
        assert!(!PriorityFeeStatus::MissingWritableAccounts.is_fresh_market_observation());

        // 2. Empty writable accounts fail closed with MissingWritableAccounts.
        let empty_obs = recent_priority_fee_observation(
            &[],
            &[],
            9_000,
            std::time::Duration::from_millis(5_000),
            std::time::Duration::from_millis(400),
        );
        assert_eq!(empty_obs.status, PriorityFeeStatus::MissingWritableAccounts);
        assert!(empty_obs.samples.is_empty());

        // 3. Stale cached sample (>= 5,000 ms) is rejected for completeness and triggers StaleObservation.
        let key = Pubkey::new_unique();
        let tiny_refresh = std::time::Duration::from_millis(1);
        cache_priority_fee_samples_with_meta(
            &[key],
            vec![50_000],
            "rpc-route-writable-fresh",
            Some("https://test-provider.invalid".to_string()),
            Some(999),
            tiny_refresh,
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        let stale_obs =
            cached_or_background_priority_fee_observation(&[], &[key], 9_000, tiny_refresh);
        assert_eq!(stale_obs.status, PriorityFeeStatus::StaleObservation);
        assert!(!stale_obs.status.is_fresh_market_observation());

        // 4. Invalid samples (negative, scientific notation, empty levels) fail closed.
        assert_eq!(
            parse_priority_fee_level_ceil_u64(&serde_json::json!(-5)),
            None
        );
        assert_eq!(
            parse_priority_fee_level_ceil_u64(&serde_json::json!("1e5")),
            None
        );
        assert_eq!(
            parse_priority_fee_level_ceil_u64(&serde_json::json!("100.001")),
            Some(101)
        );

        // 5. Compute-unit conversion, ceil rounding, budget cap, and u64::MAX overflow protection.
        let (lamports, basis, rate, capped) =
            convert_cu_price_micro_lamports_with_cap(&[100_000], 9_000, 400_000, 25_000, 100_000);
        assert_eq!(
            (lamports, basis, rate, capped),
            (40_000, "sample_converted", Some(100_000), false)
        );

        let (ceil_lamports, ceil_basis, _, _) =
            convert_cu_price_micro_lamports_with_cap(&[1], 10_000, 1, 0, 100_000);
        assert_eq!((ceil_lamports, ceil_basis), (1, "sample_converted"));

        let (overflow_lamports, overflow_basis, overflow_rate, overflow_capped) =
            convert_cu_price_micro_lamports_with_cap(
                &[u64::MAX],
                10_000,
                1_400_000,
                25_000,
                100_000,
            );
        assert_eq!(
            (
                overflow_lamports,
                overflow_basis,
                overflow_rate,
                overflow_capped
            ),
            (100_000, "sample_converted", Some(u64::MAX), true)
        );

        // 6. Immutable snapshot rebuild via FeeSnapshot preserves base/tip without mutating prior snapshot.
        let initial_snap = test_fee_snapshot(25_000, 0);
        let updated_snap =
            initial_snap.with_priority_fee(40_000, "helius-priority-fee-api-veryHigh");
        assert_eq!(initial_snap.priority_fee_lamports, 25_000);
        assert_eq!(updated_snap.priority_fee_lamports, 40_000);

        // 7. Disabled Jito is explicitly not_applicable & configured=true so it doesn't falsely fail costs_complete.
        let jito_na = resolve_jito_tip_policy(false, None, 0, 500_000, 1_000).unwrap();
        assert!(jito_na.configured);
        assert_eq!(jito_na.tip_lamports, 0);
    }

    #[test]
    fn phase5_provider_unavailable_never_satisfies_completeness() {
        let missing_url = vec![unique_provider_url("unavailable-test")];
        let key = Pubkey::new_unique();
        let obs = sync_priority_fee_observation_bounded(
            &missing_url,
            &[key],
            9_000,
            std::time::Duration::from_millis(5_000),
            std::time::Duration::from_millis(50),
        );
        assert!(!obs.status.is_fresh_market_observation());
        assert_eq!(obs.samples, Vec::<u64>::new());
    }

    #[test]
    fn phase15_typed_incomplete_reasons_classify_every_status() {
        let make = |status: PriorityFeeStatus,
                    source: &str,
                    sample_count: usize,
                    base_cfg: bool,
                    jito_app: bool,
                    tip_cfg: bool,
                    conv: bool| ExternalCostQuote {
            costs: ExternalCosts {
                network_fee_lamports: 5_000,
                priority_fee_lamports: 1_000,
                tip_lamports: 0,
                raw_per_lamport: Some((1, 1)),
            },
            costs_complete: false,
            valuation_source: "wsol-identity",
            base_fee_configured: base_cfg,
            priority_fee_configured: true,
            tip_configured: tip_cfg,
            conversion_complete: conv,
            priority_fee_source: source.to_string(),
            priority_fee_status: status,
            priority_fee_provider: None,
            priority_fee_observation_timestamp_ms: None,
            priority_fee_observation_slot: None,
            priority_fee_sample_age_ms: None,
            priority_fee_raw_cu_price_micro_lamports: None,
            priority_fee_budget_capped: false,
            priority_fee_sample_count: sample_count,
            priority_fee_percentile_bps: 9_000,
            priority_fee_basis: "sample_converted",
            fee_snapshot: test_fee_snapshot(1_000, 0),
            jito_tip_source: "disabled",
            jito_tip_status: if jito_app {
                "missing"
            } else {
                "not_applicable"
            },
            jito_tip_applicable: jito_app,
            jito_tip_profit_bps: None,
            max_tip_lamports: 500_000,
            min_jito_tip_lamports: 1_000,
            valuation_fallback_reason: None,
        };

        // Warm fresh hit with Jito disabled -> empty reasons.
        assert!(make(
            PriorityFeeStatus::FreshCachedObservation,
            "rpc-route-writable-fresh-cached-fresh",
            4,
            true,
            false,
            false,
            true
        )
        .typed_incomplete_reasons()
        .is_empty());

        // Cold cache miss.
        assert_eq!(
            make(
                PriorityFeeStatus::FallbackEstimate,
                "rpc-route-writable-no-cache-background-refresh",
                0,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_cache_miss"]
        );

        // Expired cache.
        assert_eq!(
            make(
                PriorityFeeStatus::StaleObservation,
                "rpc-route-writable-stale-cache-background-refresh",
                4,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_cache_expired"]
        );

        // Provider timeout vs generic error.
        assert_eq!(
            make(
                PriorityFeeStatus::ProviderUnavailable,
                "configured-cap-sync-timeout",
                0,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_provider_timeout"]
        );
        assert_eq!(
            make(
                PriorityFeeStatus::ProviderUnavailable,
                "configured-cap-rpc-unavailable",
                0,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_provider_error"]
        );

        // Invalid response vs account set mismatch.
        assert_eq!(
            make(
                PriorityFeeStatus::InvalidSample,
                "invalid-sample",
                0,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_invalid_response"]
        );
        assert_eq!(
            make(
                PriorityFeeStatus::MissingWritableAccounts,
                "configured-cap-no-writable-route-accounts",
                0,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_account_set_mismatch"]
        );
        assert_eq!(
            make(
                PriorityFeeStatus::InvalidSample,
                "configured-cap-over-128-writable-accounts",
                0,
                true,
                false,
                true,
                true
            )
            .typed_incomplete_reasons(),
            vec!["priority_fee_account_set_mismatch"]
        );

        // Jito tip only flagged when applicable; base fee and valuation flagged cleanly.
        assert_eq!(
            make(
                PriorityFeeStatus::LiveObserved,
                "rpc-route-writable-fresh",
                2,
                false,
                true,
                false,
                false
            )
            .typed_incomplete_reasons(),
            vec![
                "base_fee_unavailable",
                "jito_tip_unavailable",
                "valuation_unavailable"
            ]
        );
    }

    #[test]
    fn phase15_prewarm_skips_invalid_and_empty_inputs() {
        assert_eq!(prewarm_priority_fee_cache_for_routes(&[], &[]), 0);
        let urls = vec![unique_provider_url("prewarm-skip-test")];
        let before = FEE_ORACLE_PREWARM_SKIPPED_INVALID.load(std::sync::atomic::Ordering::Relaxed);
        let empty: Vec<Pubkey> = Vec::new();
        let oversize: Vec<Pubkey> = (0..=MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS)
            .map(|_| Pubkey::new_unique())
            .collect();
        let spawned = prewarm_priority_fee_cache_for_routes(&urls, &[empty, oversize]);
        assert_eq!(spawned, 0);
        let after = FEE_ORACLE_PREWARM_SKIPPED_INVALID.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after >= before + 2);
    }

    #[test]
    fn phase16_fee_prewarm_fifo_order_dedup_capacity_expiry_and_cancel() {
        let mut q = FeePrewarmQueueState::default();
        let now = std::time::Instant::now();
        let k1 = vec![Pubkey::new_unique()];
        let k2 = vec![Pubkey::new_unique()];
        let k3 = vec![Pubkey::new_unique()];
        let mk = |accounts: Vec<Pubkey>, enqueued_at: std::time::Instant| FeePrewarmJob {
            rpc_urls: vec!["http://invalid".to_string()],
            accounts,
            percentile_bps: 9_000,
            refresh: std::time::Duration::from_secs(5),
            enqueued_at,
            max_queue_age: std::time::Duration::from_secs(5),
        };

        // FIFO enqueue with cap=2.
        assert_eq!(q.enqueue_bounded(mk(k1.clone(), now), 2), Ok(()));
        // Duplicate rejected.
        assert_eq!(
            q.enqueue_bounded(mk(k1.clone(), now), 2),
            Err("deduplicated")
        );
        assert_eq!(q.enqueue_bounded(mk(k2.clone(), now), 2), Ok(()));
        // Third unique hits queue_full.
        assert_eq!(q.enqueue_bounded(mk(k3.clone(), now), 2), Err("queue_full"));

        // Pops in strict FIFO order.
        let (first, exp1) = q.pop_next_fresh(now);
        assert_eq!(exp1, 0);
        assert_eq!(first.unwrap().accounts, k1);
        let (second, exp2) = q.pop_next_fresh(now);
        assert_eq!(exp2, 0);
        assert_eq!(second.unwrap().accounts, k2);

        // Expired job skipped before start.
        let stale_ts = now - std::time::Duration::from_secs(20);
        assert_eq!(q.enqueue_bounded(mk(k3.clone(), stale_ts), 2), Ok(()));
        let (none, exp3) = q.pop_next_fresh(now);
        assert!(none.is_none());
        assert_eq!(exp3, 1);

        // Cancellation drains queue and blocks further enqueue.
        assert_eq!(q.enqueue_bounded(mk(k1.clone(), now), 2), Ok(()));
        assert_eq!(q.cancel_all(), 1);
        assert_eq!(q.enqueue_bounded(mk(k2, now), 2), Err("cancelled"));
    }

    #[test]
    fn phase17_proactive_fee_refresh_triggers_before_expiry_without_extending_ttl() {
        // Fresh entry (1000ms old, 5000ms TTL, 1500ms lead) -> do not refresh.
        assert!(!should_proactively_refresh_fee_entry(1_000, 5_000, 1_500));
        // Approaching expiry (3600ms old -> 1400ms left <= 1500ms lead) -> refresh due!
        assert!(should_proactively_refresh_fee_entry(3_600, 5_000, 1_500));
        // Exact boundary (3500ms old -> 1500ms left == 1500ms lead) -> refresh due!
        assert!(should_proactively_refresh_fee_entry(3_500, 5_000, 1_500));
        // Already expired -> refresh due.
        assert!(should_proactively_refresh_fee_entry(6_000, 5_000, 1_500));
        // Zero TTL -> always refresh due.
        assert!(should_proactively_refresh_fee_entry(0, 0, 1_500));
    }

    #[test]
    fn phase18_proactive_fee_refresh_cooldown_backoff_and_all_provider_guard() {
        assert_eq!(proactive_refresh_backoff_ms(0), 3_000);
        assert_eq!(proactive_refresh_backoff_ms(1), 3_000);
        assert_eq!(proactive_refresh_backoff_ms(2), 6_000);
        assert_eq!(proactive_refresh_backoff_ms(3), 12_000);
        assert_eq!(proactive_refresh_backoff_ms(4), 24_000);
        assert_eq!(proactive_refresh_backoff_ms(5), 30_000);
        assert_eq!(proactive_refresh_backoff_ms(99), 30_000);

        let now = std::time::Instant::now();
        let u1 = format!("https://phase18-test-a-{}.example", current_unix_ms());
        let u2 = format!("https://phase18-test-b-{}.example", current_unix_ms());
        let urls = vec![u1.clone(), u2.clone()];
        assert!(all_fee_providers_in_cooldown(&[], now));
        assert!(!all_fee_providers_in_cooldown(&urls, now));

        set_provider_cooldown(&provider_key(&u1), now, std::time::Duration::from_secs(10));
        // One provider healthy -> do not block refresh.
        assert!(!all_fee_providers_in_cooldown(&urls, now));

        set_provider_cooldown(&provider_key(&u2), now, std::time::Duration::from_secs(10));
        // All providers in cooldown -> guard triggers!
        assert!(all_fee_providers_in_cooldown(&urls, now));

        // After cooldown expires -> guard releases cleanly.
        assert!(!all_fee_providers_in_cooldown(
            &urls,
            now + std::time::Duration::from_secs(11)
        ));
    }

    #[test]
    fn phase19_canonical_fee_keys_match_and_register_active_routes() {
        let p1 = Pubkey::new_unique();
        let p2 = Pubkey::new_unique();
        let flash1 = Pubkey::new_unique();
        let flash2 = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let k1 = canonical_fee_writable_keys(&[p2, p1, p1], &[flash2, flash1], mint);
        let k2 = canonical_fee_writable_keys(&[p1, p2], &[flash1, flash2, p1], mint);
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 5);
        // Registration deduplicates and returns newest-first.
        register_active_route_fee_keys(&k1);
        register_active_route_fee_keys(&k2);
        let active = active_registered_fee_key_sets(64);
        assert!(active.iter().any(|entry| entry == &k1));
        assert_eq!(active.iter().filter(|entry| *entry == &k1).count(), 1);
    }
}
