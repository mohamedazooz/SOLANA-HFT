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
    pub priority_fee_sample_count: usize,
    pub priority_fee_percentile_bps: u16,
    pub jito_tip_source: &'static str,
    pub jito_tip_profit_bps: Option<u16>,
    pub max_tip_lamports: u64,
    pub min_jito_tip_lamports: u64,
    pub valuation_fallback_reason: Option<&'static str>,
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
        if !self.tip_configured {
            reasons.push("jito_tip_not_explicitly_configured");
        }
        if !self.conversion_complete {
            reasons.push("lamport_to_loan_mint_valuation_unavailable");
        }
        reasons
    }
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

/// Scanner borrow ceiling: intentionally UNLIMITED. Arbitrary strategic
/// borrow caps (MAX_NOTIONAL_RAW / MAX_NOTIONAL_LAMPORTS env or config) were
/// removed at the operator's direction. The effective maximum loan is
/// bounded downstream only by real constraints: live reserve liquidity,
/// pool depth / bin & tick ranges, token-account limits, CU budget, and
/// loaded-accounts data in the Transaction V1 envelope. The dynamic borrow
/// optimizer still evaluates net profit at every candidate size and picks
/// the argmax; it never defaults to the largest available loan.
pub(super) fn configured_max_notional_raw(
    _raw_per_lamport: Option<(u64, u64)>,
) -> Result<u64, Box<dyn Error>> {
    Ok(arb_config::UNLIMITED_CAP)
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
const DEFAULT_PRIORITY_FEE_MAX_RPS: u64 = 4;
const MAX_CONCURRENT_PRIORITY_FEE_FETCHES: usize = 2;
const STALE_CACHE_MAX_FACTOR: u32 = 12;

#[derive(Clone)]
struct CachedPriorityFeeSamples {
    fetched_at: std::time::Instant,
    samples: Vec<u64>,
    source: String,
}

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
    std::sync::Mutex<PriorityFeeInFlightState>,
> = std::sync::OnceLock::new();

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
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    try_begin_in_flight(&mut guard, accounts, MAX_CONCURRENT_PRIORITY_FEE_FETCHES)
}

fn try_begin_priority_fee_fetch(accounts: &[Pubkey]) -> InFlightPermit {
    let slot = SCAN_PRIORITY_FEE_IN_FLIGHT.get_or_init(|| {
        std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        })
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

struct PriorityFeeQuote {
    lamports: u64,
    source: String,
    sample_count: usize,
    percentile_bps: u16,
    configured: bool,
}

fn cache_priority_fee_samples(
    accounts: &[Pubkey],
    samples: Vec<u64>,
    source: &str,
    refresh: std::time::Duration,
) {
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
            samples,
            source: source.to_string(),
        },
    );
}

fn cached_priority_fee_samples(
    accounts: &[Pubkey],
    refresh: std::time::Duration,
) -> Option<(Vec<u64>, bool, String)> {
    let cache = SCAN_PRIORITY_FEE_SAMPLE_CACHE.get_or_init(Default::default);
    let entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = entries.get(accounts)?;
    let age = entry.fetched_at.elapsed();
    if age < refresh {
        Some((entry.samples.clone(), true, entry.source.clone()))
    } else if age < refresh.saturating_mul(STALE_CACHE_MAX_FACTOR) {
        Some((entry.samples.clone(), false, entry.source.clone()))
    } else {
        None
    }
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
    let key = if percentile_bps <= 2_500 {
        "low"
    } else if percentile_bps <= 5_000 {
        "medium"
    } else if percentile_bps <= 9_000 {
        "high"
    } else {
        "veryHigh"
    };
    let raw = levels.get(key)?;
    parse_priority_fee_level_ceil_u64(raw).map(|value| (key, value))
}

fn resolve_helius_priority_fee_url(rpc_urls: &[String]) -> Option<String> {
    if let Ok(explicit) = std::env::var("HELIUS_PRIORITY_FEE_API_URL") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    rpc_urls
        .iter()
        .find(|u| u.to_ascii_lowercase().contains("helius-rpc.com"))
        .cloned()
}

fn helius_priority_fee_estimate(
    url: &str,
    accounts: &[Pubkey],
    percentile_bps: u16,
) -> Option<(&'static str, u64)> {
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
    let resp = shared_priority_fee_agent()
        .post(url)
        .send_json(&body)
        .ok()?;
    let json: Value = resp.into_body().read_json().ok()?;
    if json.get("error").is_some() {
        return None;
    }
    let levels = json.get("result")?.get("priorityFeeLevels")?;
    select_helius_priority_fee_level(levels, percentile_bps)
}

fn recent_priority_fee_samples(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
) -> (Vec<u64>, String) {
    let slot = SCAN_PRIORITY_FEE_IN_FLIGHT.get_or_init(|| {
        std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        })
    });
    recent_priority_fee_samples_with_inflight(
        rpc_urls,
        writable_accounts,
        percentile_bps,
        refresh,
        slot,
    )
}

fn recent_priority_fee_samples_with_inflight(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    percentile_bps: u16,
    refresh: std::time::Duration,
    inflight_lock: &std::sync::Mutex<PriorityFeeInFlightState>,
) -> (Vec<u64>, String) {
    let mut accounts = writable_accounts.to_vec();
    accounts.sort_unstable();
    accounts.dedup();

    if accounts.is_empty() {
        return (
            Vec::new(),
            "configured-cap-no-writable-route-accounts".to_string(),
        );
    }
    if accounts.len() > MAX_RECENT_PRIORITY_FEE_ACCOUNT_KEYS {
        return (
            Vec::new(),
            "configured-cap-over-128-writable-accounts".to_string(),
        );
    }
    let stale_fallback = match cached_priority_fee_samples(&accounts, refresh) {
        Some((samples, true, source)) => {
            return (samples, format!("{source}-cached-fresh"));
        }
        Some((samples, false, _)) => Some(samples),
        None => None,
    };

    // Single-flight deduplication and bounded concurrency prevent RPC
    // stampedes and keep route evaluation non-blocking under burst load.
    let _fetch_guard = match try_begin_priority_fee_fetch_in(inflight_lock, &accounts) {
        InFlightPermit::Acquired => PriorityFeeFetchGuard {
            lock: inflight_lock,
            accounts: &accounts,
        },
        InFlightPermit::Deduplicated => {
            return match stale_fallback {
                Some(samples) => (samples, "rpc-route-writable-stale-inflight".to_string()),
                None => (
                    Vec::new(),
                    "configured-cap-rpc-deduplicated-inflight".to_string(),
                ),
            };
        }
        InFlightPermit::ConcurrencySaturated => {
            return match stale_fallback {
                Some(samples) => (samples, "rpc-route-writable-stale-saturated".to_string()),
                None => (
                    Vec::new(),
                    "configured-cap-rpc-concurrency-saturated".to_string(),
                ),
            };
        }
    };

    let now = std::time::Instant::now();
    let mut rate_limited_any = false;
    if let Some(helius_url) = resolve_helius_priority_fee_url(rpc_urls) {
        let pkey = provider_key(&helius_url);
        if !provider_cooldown_active(&pkey, now) {
            if try_acquire_provider_rate_token(&pkey, now) {
                if let Some((level, estimate)) =
                    helius_priority_fee_estimate(&helius_url, &accounts, percentile_bps)
                {
                    let samples = vec![estimate];
                    let source = format!("helius-priority-fee-api-{level}");
                    cache_priority_fee_samples(&accounts, samples.clone(), &source, refresh);
                    return (samples, source);
                }
                set_provider_cooldown(&pkey, std::time::Instant::now(), refresh);
            } else {
                rate_limited_any = true;
            }
        }
    }

    let mut observed_empty_response = false;
    let mut attempted_any_provider = false;
    // Per-provider circuit breakers and per-provider token buckets isolate
    // failing or saturated endpoints so healthy backups remain immediately
    // eligible; cap synchronous probes to keep route evaluation bounded.
    for url in rpc_urls {
        if arb_provider::capabilities::is_ws_only_endpoint(url) {
            continue;
        }
        let pkey = provider_key(url);
        let check_now = std::time::Instant::now();
        if provider_cooldown_active(&pkey, check_now) {
            continue;
        }
        if !try_acquire_provider_rate_token(&pkey, check_now) {
            rate_limited_any = true;
            continue;
        }
        attempted_any_provider = true;
        let rpc = super::snapshot::shared_rpc_client(url, PRIORITY_FEE_HTTP_TIMEOUT);
        if let Ok(fees) = rpc.get_recent_prioritization_fees(&accounts) {
            let samples = fees
                .into_iter()
                .map(|sample| sample.prioritization_fee)
                .collect::<Vec<_>>();
            if samples.is_empty() {
                observed_empty_response = true;
                continue;
            }
            let source = "rpc-route-writable-fresh";
            cache_priority_fee_samples(&accounts, samples.clone(), source, refresh);
            return (samples, source.to_string());
        }
        set_provider_cooldown(&pkey, std::time::Instant::now(), refresh);
    }

    let source = if observed_empty_response {
        "configured-cap-rpc-empty-samples"
    } else if !attempted_any_provider && rate_limited_any {
        return match stale_fallback {
            Some(samples) => (samples, "rpc-route-writable-stale-rate-limited".to_string()),
            None => (Vec::new(), "configured-cap-rpc-rate-limited".to_string()),
        };
    } else if !attempted_any_provider {
        return match stale_fallback {
            Some(samples) => (samples, "rpc-route-writable-stale-cooldown".to_string()),
            None => (
                Vec::new(),
                "configured-cap-rpc-unavailable-cooldown".to_string(),
            ),
        };
    } else {
        "configured-cap-rpc-unavailable"
    };
    cache_priority_fee_samples(&accounts, Vec::new(), source, refresh);
    (Vec::new(), source.to_string())
}

fn priority_fee_quote(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
) -> Result<PriorityFeeQuote, Box<dyn Error>> {
    let (cap_lamports, cap_configured) = configured_lamports("MAX_PRIORITY_FEE_LAMPORTS", 100_000)?;
    let (cu_limit_raw, cu_limit_configured) = configured_lamports("COMPUTE_UNIT_LIMIT", 1_400_000)?;
    let cu_limit = u32::try_from(cu_limit_raw).map_err(|_| "COMPUTE_UNIT_LIMIT exceeds u32")?;
    if cu_limit == 0 {
        return Err("COMPUTE_UNIT_LIMIT must be greater than zero".into());
    }
    // V1-ONLY: getRecentPrioritizationFees samples are a per-CU market
    // signal only. They are never multiplied by a CU limit to form the
    // V1 fee (that formula is Legacy/V0). The scanner (no landed-V1
    // observation store) applies the flat configured V1 fallback,
    // capped by MAX_PRIORITY_FEE_LAMPORTS.
    let (v1_fallback, v1_fallback_configured) =
        configured_lamports("V1_PRIORITY_FALLBACK_LAMPORTS", 25_000)?;
    let conservative_cap = v1_fallback.min(cap_lamports);
    let _ = cu_limit;

    // Preserve an explicit fixed scan fee for controlled experiments. Normal
    // operation sets this to zero and uses route-scoped RPC samples below.
    let (fixed_scan_fee, fixed_scan_configured) =
        configured_lamports("SCAN_PRIORITY_FEE_LAMPORTS", 0)?;
    if fixed_scan_fee > 0 {
        return Ok(PriorityFeeQuote {
            lamports: fixed_scan_fee.min(cap_lamports),
            source: "scan-fixed-override".to_string(),
            sample_count: 0,
            percentile_bps: 0,
            configured: fixed_scan_configured && cap_configured,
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
    let (samples, sample_source) =
        recent_priority_fee_samples(rpc_urls, writable_accounts, percentile_bps, refresh);
    let sample_count = samples.len();
    let configured = cap_configured && v1_fallback_configured;
    let _ = cu_limit_configured;
    // Samples inform provenance only; amount is the flat V1 fallback.
    let (lamports, source) = (conservative_cap, sample_source);

    Ok(PriorityFeeQuote {
        lamports,
        source,
        sample_count,
        percentile_bps,
        configured,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JitoTipPolicy {
    tip_lamports: u64,
    configured: bool,
    source: &'static str,
    dynamic_profit_bps: Option<u16>,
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
        sample_count: priority_fee_sample_count,
        percentile_bps: priority_fee_percentile_bps,
        configured: priority_fee_configured,
    } = priority_fee_quote(rpc_urls, writable_pool_accounts)?;

    // Match the engine's Jito policy: no Jito tip is modeled when bundle mode
    // is disabled; when enabled, use its profit-share bps and hard cap.
    let bundle_enabled = env_bool("JITO_BUNDLE_ENABLED", false)?;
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
        match kamino_snapshot_ratio(flash, view, wsol_reserve, loop_def.flash_reserve) {
            Ok(ratio) => (Some(ratio), "kamino-reserve"),
            Err(kamino_err) => {
                if let Some(ratio) =
                    infer_non_wsol_ratio(dex, view, loop_def, WSOL_MINT).or_else(|| {
                        quote_wsol_bridge_ratio(dex, view, loop_def, writable_pool_accounts)
                    })
                {
                    eprintln!(
                        "Kamino WSOL valuation failed for loan mint {}; falling back to route WSOL bridge: {kamino_err}",
                        loop_def.loan_mint
                    );
                    valuation_fallback_reason =
                        Some("kamino-price-stale-or-unavailable-route-wsol-bridge-used");
                    (Some(ratio), "route-wsol-bridge-fallback")
                } else {
                    return Err(format!(
                        "Kamino WSOL valuation failed for loan mint {} ({kamino_err}) and the route WSOL bridge could not produce a conservative rate",
                        loop_def.loan_mint
                    ).into());
                }
            }
        }
    } else if mid_mint == WSOL_MINT || loop_def.loan_mint != WSOL_MINT {
        match infer_non_wsol_ratio(dex, view, loop_def, WSOL_MINT)
            .or_else(|| quote_wsol_bridge_ratio(dex, view, loop_def, writable_pool_accounts))
        {
            Some(ratio) => (Some(ratio), "route-wsol-bridge"),
            None => (None, "route-wsol-bridge-unavailable"),
        }
    } else {
        (None, "wsol-price-reserve-unavailable")
    };

    let costs = ExternalCosts {
        network_fee_lamports: base_fee_lamports,
        priority_fee_lamports,
        tip_lamports,
        raw_per_lamport,
    };
    let conversion_complete = costs.total_lamports()? == 0 || costs.raw_per_lamport.is_some();
    let costs_complete =
        base_fee_configured && priority_fee_configured && tip_configured && conversion_complete;
    Ok(ExternalCostQuote {
        costs,
        costs_complete,
        valuation_source,
        base_fee_configured,
        priority_fee_configured,
        tip_configured,
        conversion_complete,
        priority_fee_source,
        priority_fee_sample_count,
        priority_fee_percentile_bps,
        jito_tip_source,
        jito_tip_profit_bps: dynamic_tip_bps,
        max_tip_lamports,
        min_jito_tip_lamports,
        valuation_fallback_reason,
    })
}

fn kamino_snapshot_ratio(
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    wsol_reserve: Pubkey,
    loan_reserve: Pubkey,
) -> Result<(u64, u64), Box<dyn Error>> {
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
    let (max_price_age_ms, _) = configured_lamports("MAX_PRICE_AGE_MS", DEFAULT_MAX_PRICE_AGE_MS)?;
    let max_price_age_secs = max_price_age_seconds(max_price_age_ms).ok_or_else(|| {
        format!(
            "MAX_PRICE_AGE_MS={max_price_age_ms} is below 1000ms; Kamino timestamps have second precision"
        )
    })?;
    // Use the Clock timestamp captured with these reserve account bytes.
    // The reserve's price timestamp is network-time state, not VPS wall time.
    let snapshot_unix_secs = view.clock.unix_timestamp;
    raw_units_per_lamport(
        &wsol_state,
        &loan_state,
        snapshot_unix_secs,
        max_price_age_secs,
    )
    .map_err(|error| {
        format!(
            "Kamino lamport valuation failed (WSOL reserve {wsol_reserve}, loan reserve {loan_reserve}, max age {max_price_age_secs}s): {error}"
        )
        .into()
    })
}

/// The configured ratio belongs to one mint. Require an explicit mint selector
/// because the scanner evaluates multiple loan mints.
fn max_price_age_seconds(max_age_ms: u64) -> Option<u64> {
    (max_age_ms >= 1_000).then_some((max_age_ms / 1_000).min(MAX_KAMINO_PRICE_AGE_SECS))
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

/// Conservative loan-mint raw units per lamport from an exact WSOL quote on
/// whichever route pool actually trades the loan mint against WSOL.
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
                    return reduce_fraction(
                        u128::from(quote.amount_out),
                        u128::from(PROBE_LAMPORTS),
                    );
                }
            }
        }
        // The probe snapshot is discovered in the loan-input direction, so the
        // reverse WSOL quote can miss tick arrays. Invert a loan->WSOL quote.
        let Ok(direction) = swap_for_input(pair, loop_def.loan_mint) else {
            continue;
        };
        let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) else {
            continue;
        };
        if quote.amount_out == 0 {
            continue;
        }
        return reduce_fraction(u128::from(PROBE_LAMPORTS), u128::from(quote.amount_out));
    }
    None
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
    use super::*;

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
        // Regression: MAX_PRICE_AGE_MS=300000 in .env let Kamino prices up
        // to 300s old pass valuation. The scanner ceiling is 120s.
        assert_eq!(max_price_age_seconds(120_000), Some(120));
        assert_eq!(max_price_age_seconds(300_000), Some(120));
        assert_eq!(max_price_age_seconds(u64::MAX), Some(120));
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
            priority_fee_sample_count: 0,
            priority_fee_percentile_bps: 7_500,
            jito_tip_source: "jito-tip-policy-missing",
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
        let bad = provider_key("https://bad-provider.example/v2/secret");
        let good = provider_key("https://good-provider.example/v2/secret");
        // Verify provider_key strips secrets/paths cleanly.
        assert_eq!(bad, "https://bad-provider.example");
        assert_eq!(good, "https://good-provider.example");

        // Per-provider isolation: cooling down bad never blocks good.
        set_provider_cooldown(&bad, now, std::time::Duration::from_secs(5));
        assert!(provider_cooldown_active(&bad, now));
        assert!(!provider_cooldown_active(&good, now));

        let isolated_inflight = std::sync::Mutex::new(PriorityFeeInFlightState {
            keys: HashSet::new(),
        });
        let unique_accounts = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let (samples, source) = recent_priority_fee_samples_with_inflight(
            &["https://bad-provider.example/v2/secret".to_string()],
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
        let p_url = "https://stale-cd-test.example/v2/key";
        let p_key = provider_key(p_url);
        set_provider_cooldown(&p_key, now, std::time::Duration::from_secs(5));
        let (samples, source) =
            recent_priority_fee_samples(&[p_url.to_string()], &accounts, 9_000, tiny_ttl);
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
}
