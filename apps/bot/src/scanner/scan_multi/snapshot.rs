use super::run::{
    classify_recovery_failure, recovery_probe_plan, sanitize_recovery_error, RecoveryFailureClass,
};
use super::*;

/// Typed, counted watermark-recovery failure (F-01). `summary` is a
/// single sanitized line; `classes` carries one entry per failed probe
/// (plus cooldown/no-provider aggregates) for the caller's counters.
#[derive(Debug)]
pub(super) struct RecoveryFailure {
    pub(super) classes: Vec<RecoveryFailureClass>,
    pub(super) summary: String,
}

impl std::fmt::Display for RecoveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary)
    }
}

impl Error for RecoveryFailure {}

/// Phase-3 per-stage latency samples (microseconds), process-local like
/// the provider-latency cache. Stages separate RPC time (batch fetch,
/// provider attempts) from CPU time (assembly, validation) so stale
/// results can be attributed instead of guessed from aggregate latency.
/// Bounded: each stage keeps a draining-half ring (see `push_sample`
/// semantics in the scheduler; here capped at 2,048 samples/stage).
static STAGE_SAMPLES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<&'static str, Vec<u64>>>,
> = std::sync::OnceLock::new();

const STAGE_SAMPLE_CAP: usize = 2_048;

pub(super) fn record_stage_sample(stage: &'static str, elapsed: Duration) {
    let map = STAGE_SAMPLES.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let samples = guard.entry(stage).or_default();
    if samples.len() >= STAGE_SAMPLE_CAP {
        samples.drain(..STAGE_SAMPLE_CAP / 2);
    }
    samples.push(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
}

/// Per-stage p50/p95/p99 + sample counts for the final report.
/// Keys are stage names; `*_rpc` stages are provider/network time,
/// `*_cpu` stages are local CPU work.
pub(super) fn stage_latency_summary() -> serde_json::Value {
    let map = STAGE_SAMPLES.get_or_init(Default::default);
    let guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = serde_json::Map::new();
    let mut stages: Vec<&'static str> = guard.keys().copied().collect();
    stages.sort_unstable();
    for stage in stages {
        let samples = &guard[stage];
        out.insert(
            stage.to_string(),
            serde_json::json!({
                "count": samples.len(),
                "p50_us": latency_percentile_us(samples, 50),
                "p95_us": latency_percentile_us(samples, 95),
                "p99_us": latency_percentile_us(samples, 99),
            }),
        );
    }
    serde_json::Value::Object(out)
}

/// Structured tag carried by every pool-drift error from
/// [`ensure_pool_unchanged`]. The evaluation retry classifier matches on
/// this prefix (in addition to the typed `ArbError::State` variant) so a
/// drift stays retryable even if the error is re-boxed as text upstream.
pub(crate) const DRIFT_ERROR_PREFIX: &str = "pool_snapshot_drift:";

/// Maximum local-quota `retry_after` this process will honor inline before
/// failing the route for this pass. A bucket needing longer must not block
/// a quote worker; the route is retried on a later pass instead.
pub(crate) const QUOTA_WAIT_CAP_MS: u64 = 5_000;

fn quota_wait_within_cap(wait_ms: u64) -> bool {
    wait_ms <= QUOTA_WAIT_CAP_MS
}

fn quota_wait_capped_ms(wait_ms: u64) -> u64 {
    wait_ms.min(QUOTA_WAIT_CAP_MS)
}

fn snapshot_rpc_account_info_config(
    min_context_slot: Option<u64>,
) -> solana_client::rpc_config::RpcAccountInfoConfig {
    solana_client::rpc_config::RpcAccountInfoConfig {
        encoding: Some(solana_account_decoder_client_types::UiAccountEncoding::Base64),
        commitment: Some(CommitmentConfig::processed()),
        min_context_slot,
        ..Default::default()
    }
}

fn should_retry_snapshot_after_head_advance(
    attempt: usize,
    snapshot_slot: u64,
    latest_head_slot: u64,
) -> bool {
    attempt == 0 && latest_head_slot > snapshot_slot
}

type RpcClientCacheKey = (String, u64);

#[derive(Default)]
struct SharedRpcClientCache {
    entries: HashMap<RpcClientCacheKey, Arc<RpcClient>>,
    insertion_order: std::collections::VecDeque<RpcClientCacheKey>,
}

impl SharedRpcClientCache {
    fn get(&self, key: &RpcClientCacheKey) -> Option<Arc<RpcClient>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: RpcClientCacheKey, client: Arc<RpcClient>, capacity: usize) {
        if capacity == 0 {
            return;
        }
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= capacity {
                let Some(oldest_key) = self.insertion_order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest_key);
            }
            self.insertion_order.push_back(key.clone());
        }
        self.entries.insert(key, client);
    }
}

static SHARED_RPC_CLIENT_CACHE: std::sync::OnceLock<std::sync::Mutex<SharedRpcClientCache>> =
    std::sync::OnceLock::new();

// Per-endpoint successful snapshot latency. This is deliberately process-local:
// no provider is assumed fastest forever, and no extra probe traffic is generated.
type SnapshotProviderLatencyCache = std::sync::Mutex<HashMap<String, (u128, u64)>>;
static SNAPSHOT_PROVIDER_LATENCY: std::sync::OnceLock<SnapshotProviderLatencyCache> =
    std::sync::OnceLock::new();

type SnapshotProviderCooldownCache = std::sync::Mutex<HashMap<String, Instant>>;
static SNAPSHOT_PROVIDER_COOLDOWNS: std::sync::OnceLock<SnapshotProviderCooldownCache> =
    std::sync::OnceLock::new();

#[derive(Default)]
struct SnapshotProviderFailureCounts {
    counts: HashMap<String, u32>,
}

static SNAPSHOT_PROVIDER_FAILURES: std::sync::OnceLock<
    std::sync::Mutex<SnapshotProviderFailureCounts>,
> = std::sync::OnceLock::new();

static SNAPSHOT_QUOTA_MANAGER: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, arb_provider::quota::TokenBucket>>,
> = std::sync::OnceLock::new();

fn snapshot_endpoint_salt(url: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn snapshot_now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let origin = START.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn snapshot_provider_effective_rps(url: &str, method: &str) -> u64 {
    use arb_provider::capabilities::{capabilities_for_url, QuotaValue};
    use arb_provider::quota::QuotaPolicy;

    match capabilities_for_url(url) {
        Some(caps) => {
            if let Some(method_rps) = caps.method_rate(method) {
                QuotaPolicy::documented(method_rps).effective_requests_per_sec()
            } else if let QuotaValue::Known(rps) = caps.limits.requests_per_sec {
                QuotaPolicy::documented(rps).effective_requests_per_sec()
            } else {
                QuotaPolicy::unknown().effective_requests_per_sec()
            }
        }
        None => QuotaPolicy::unknown().effective_requests_per_sec(),
    }
}

fn try_reserve_snapshot_quota(url: &str, method: &str, cost: u64) -> Result<(), u64> {
    let now_ms = snapshot_now_ms();
    let provider_key = arb_provider::probe::redact_url(url);
    let rps = snapshot_provider_effective_rps(url, method);
    let cost = cost.min(rps.max(1));
    let map = SNAPSHOT_QUOTA_MANAGER.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bucket = guard
        .entry(format!("{provider_key}:{method}"))
        .or_insert_with(|| arb_provider::quota::TokenBucket::new(rps.max(1), rps.max(1), now_ms));
    bucket.try_reserve(cost, now_ms)
}

fn record_snapshot_transient_failure(url: &str) -> u32 {
    let map = SNAPSHOT_PROVIDER_FAILURES.get_or_init(Default::default);
    let mut guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = guard.counts.entry(url.to_owned()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

fn reset_snapshot_failures(url: &str) {
    if let Some(map) = SNAPSHOT_PROVIDER_FAILURES.get() {
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.counts.remove(url);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotRpcFailureClass {
    RateLimited,
    Forbidden,
    UnsupportedRequest,
    Transient,
}

fn classify_snapshot_rpc_failure(error: &str) -> SnapshotRpcFailureClass {
    let lower = error.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("too many requests") || lower.contains("rate limit")
    {
        SnapshotRpcFailureClass::RateLimited
    } else if lower.contains("403")
        || lower.contains("forbidden")
        || lower.contains("unauthorized")
        || lower.contains("access denied")
    {
        SnapshotRpcFailureClass::Forbidden
    } else if lower.contains("-32602")
        || lower.contains("unsupported encoding")
        || lower.contains("invalid params")
        || lower.contains("invalid parameter")
    {
        SnapshotRpcFailureClass::UnsupportedRequest
    } else {
        SnapshotRpcFailureClass::Transient
    }
}

fn snapshot_provider_cooldown_remaining(url: &str) -> Option<Duration> {
    let now = Instant::now();
    let cache = SNAPSHOT_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|_, until| *until > now);
    entries
        .get(url)
        .map(|until| until.saturating_duration_since(now))
}

/// Shortest remaining cooldown across the non-WS-only HTTP providers in
/// `urls`, if at least one is cooling down. Used for the bounded
/// wait-and-retry-once path in [`fetch_snapshot_view`].
fn min_snapshot_cooldown_remaining(urls: &[String]) -> Option<Duration> {
    urls.iter()
        .filter(|url| !arb_provider::capabilities::is_ws_only_endpoint(url))
        .filter_map(|url| snapshot_provider_cooldown_remaining(url))
        .min()
}

fn cool_down_snapshot_provider(url: &str, duration: Duration) {
    let cache = SNAPSHOT_PROVIDER_COOLDOWNS.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.insert(url.to_owned(), Instant::now() + duration);
    if entries.len() > 64 {
        let now = Instant::now();
        entries.retain(|_, until| *until > now);
    }
}

fn snapshot_parallelism_from_value(value: Option<&str>) -> usize {
    value
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 8)
}

fn configured_snapshot_parallelism() -> usize {
    snapshot_parallelism_from_value(
        std::env::var("SCAN_HTTP_SNAPSHOT_MAX_PARALLEL")
            .ok()
            .as_deref(),
    )
}

fn snapshot_timeout_ms_from_value(value: Option<&str>) -> u64 {
    value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(4_000)
        .clamp(1_000, 15_000)
}

fn configured_snapshot_timeout() -> Duration {
    Duration::from_millis(snapshot_timeout_ms_from_value(
        std::env::var("SCAN_HTTP_SNAPSHOT_TIMEOUT_MS")
            .ok()
            .as_deref(),
    ))
}

fn snapshot_attempts_from_value(value: Option<&str>) -> u32 {
    value
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(2)
        .clamp(1, 3)
}

fn configured_snapshot_attempts_per_provider() -> u32 {
    snapshot_attempts_from_value(
        std::env::var("SCAN_HTTP_SNAPSHOT_MAX_ATTEMPTS_PER_PROVIDER")
            .ok()
            .as_deref(),
    )
}

pub(super) fn warm_snapshot_providers(urls: &[String]) {
    if urls.len() <= 1 {
        return;
    }
    let pending: Vec<(usize, &String)> = {
        let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
        let entries = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        urls.iter()
            .enumerate()
            .filter(|(_, url)| {
                !entries.contains_key(*url) && !arb_provider::capabilities::is_ws_only_endpoint(url)
            })
            .collect()
    };
    if pending.is_empty() {
        return;
    }
    std::thread::scope(|scope| {
        for (provider_index, url) in pending {
            scope.spawn(move || {
                let started = Instant::now();
                let result = shared_rpc_client(url, Duration::from_secs(4))
                    .get_multiple_accounts_with_config(
                        &[CLOCK_SYSVAR_ID],
                        snapshot_rpc_account_info_config(None),
                    );
                let (ok, failure_class) = match result {
                    Ok(response) if !response.value.is_empty() => (true, "none"),
                    Ok(_) => (false, "empty_clock_response"),
                    Err(error) => match classify_snapshot_rpc_failure(&error.to_string()) {
                        SnapshotRpcFailureClass::RateLimited => {
                            cool_down_snapshot_provider(url, Duration::from_secs(30));
                            (false, "rate_limited")
                        }
                        SnapshotRpcFailureClass::Forbidden => {
                            cool_down_snapshot_provider(url, Duration::from_secs(300));
                            (false, "forbidden")
                        }
                        SnapshotRpcFailureClass::UnsupportedRequest => {
                            (false, "unsupported_request")
                        }
                        SnapshotRpcFailureClass::Transient => (false, "transient"),
                    },
                };
                let elapsed = started.elapsed();
                record_snapshot_provider_latency(url, elapsed, ok);
                eprintln!(
                    "HTTP snapshot provider warmup: provider #{} status={} failure_class={} latency_ms={}",
                    provider_index + 1,
                    if ok { "ready" } else { "unavailable" },
                    failure_class,
                    elapsed.as_millis()
                );
            });
        }
    });
}

fn recovery_anchor_keys(requested_keys: &[Pubkey]) -> Result<Vec<Pubkey>, &'static str> {
    if requested_keys.is_empty() {
        Err("cannot establish an AccountStore watermark without tracked route accounts")
    } else {
        // Clock is the only global watermark needed to reopen the store. Route
        // dependencies are fetched separately in one coherent snapshot each.
        Ok(vec![CLOCK_SYSVAR_ID])
    }
}

pub(super) fn recover_account_store_watermark(
    urls: &[String],
    requested_keys: &[Pubkey],
    store: &AccountStore,
    max_staleness_slots: u64,
) -> Result<(usize, u64), RecoveryFailure> {
    // A global snapshot of hundreds of accounts cannot reliably share one
    // RPC context slot across multiple requests. Re-establish only the Clock
    // watermark with one same-provider request; every route is then fetched
    // and validated as its own complete same-provider, same-slot view.
    //
    // F-01: recovery probes are independent of the ordinary quote-provider
    // cooldown. The bounded probe plan tries every non-cooled provider,
    // plus at most ONE cooled provider (the first) when none are healthy,
    // so a total quote-provider cooldown no longer makes recovery fail
    // with an empty reason — while keeping recovery traffic at one cheap
    // single-account Clock read per round at most.
    let anchor_error =
        |summary: String, classes: Vec<RecoveryFailureClass>| RecoveryFailure { classes, summary };
    let anchor_keys = recovery_anchor_keys(requested_keys).map_err(|error| {
        anchor_error(
            format!("clock_decode_failure: {error}"),
            vec![RecoveryFailureClass::ClockDecodeFailure],
        )
    })?;
    let ordered = ordered_snapshot_providers(urls);
    let cooled_flags: Vec<bool> = ordered
        .iter()
        .map(|(_, url)| snapshot_provider_cooldown_remaining(url).is_some())
        .collect();
    let (probe_indices, cooled_skipped) = recovery_probe_plan(&cooled_flags);
    if probe_indices.is_empty() {
        return Err(anchor_error(
            format!(
                "no_available_provider: {} configured providers, cooled skipped={cooled_skipped}",
                ordered.len()
            ),
            vec![RecoveryFailureClass::NoAvailableProvider],
        ));
    }
    let probe_timeout = configured_snapshot_timeout();
    let mut failures: Vec<String> = Vec::new();
    let mut classes: Vec<RecoveryFailureClass> = Vec::new();
    if cooled_skipped > 0 {
        classes.push(RecoveryFailureClass::ProviderCooldown);
        failures.push(format!(
            "provider_cooldown: {cooled_skipped} cooled providers skipped this round"
        ));
    }
    for probe_position in probe_indices {
        let (provider_index, url) = ordered[probe_position];
        let started = Instant::now();
        let view = match fetch_snapshot_view(std::slice::from_ref(url), &anchor_keys) {
            Ok(view) => view,
            Err(error) => {
                let elapsed = started.elapsed();
                let class = classify_recovery_failure(&error.to_string(), elapsed, probe_timeout);
                classes.push(class);
                failures.push(format!(
                    "provider #{} {}: {}",
                    provider_index + 1,
                    class.as_str(),
                    sanitize_recovery_error(&error.to_string())
                ));
                continue;
            }
        };
        let recovered_accounts = view.len();
        if recovered_accounts != 1 {
            classes.push(RecoveryFailureClass::ClockDecodeFailure);
            failures.push(format!(
                "provider #{} clock_decode_failure: returned {recovered_accounts} Clock watermark accounts instead of one",
                provider_index + 1
            ));
            cool_down_snapshot_provider(url, Duration::from_secs(2));
            continue;
        }
        let recovered_slot = view.clock.slot.0;
        match store.replace_from_snapshot_view_with_max_head_lag(&view, max_staleness_slots) {
            Ok(()) => return Ok((recovered_accounts, recovered_slot)),
            Err(error) => {
                let elapsed = started.elapsed();
                let class = classify_recovery_failure(&error.to_string(), elapsed, probe_timeout);
                classes.push(class);
                cool_down_snapshot_provider(url, Duration::from_secs(2));
                failures.push(format!(
                    "provider #{} {}: Clock watermark rejected at slot {recovered_slot}: {}",
                    provider_index + 1,
                    class.as_str(),
                    sanitize_recovery_error(&error.to_string())
                ));
            }
        }
    }
    if classes.is_empty() {
        classes.push(RecoveryFailureClass::NoAvailableProvider);
    }
    Err(anchor_error(
        format!(
            "no HTTP provider produced a current Clock watermark: {}",
            failures.join("; ")
        ),
        classes,
    ))
}

fn ordered_snapshot_providers(urls: &[String]) -> Vec<(usize, &String)> {
    let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
    let entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut providers = urls.iter().enumerate().collect::<Vec<_>>();
    // Keep the configured primary aligned with the primary WS feed so its
    // HTTP context slot does not lag a different provider's account updates.
    // Once the primary is cooled down, the caller filters it out and the
    // measured-latency order among independent fallbacks takes over.
    if providers.len() > 1 {
        let primary = providers.remove(0);
        providers.sort_by_key(|(_, url)| {
            entries
                .get(*url)
                .map(|(latency_ns, _samples)| *latency_ns)
                .unwrap_or(u128::MAX)
        });
        providers.insert(0, primary);
    }
    providers
}

fn record_snapshot_provider_latency(url: &str, elapsed: Duration, success: bool) {
    let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
    let mut entries = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sample = if success {
        elapsed.as_nanos()
    } else {
        // A failed endpoint receives a bounded penalty so healthy alternatives
        // are tried first next time; no background probes or paid services needed.
        Duration::from_secs(12).as_nanos()
    };
    let entry = entries.entry(url.to_owned()).or_insert((sample, 0));
    if !success || entry.1 == 0 {
        // A current failure must demote an endpoint immediately; smoothing a
        // 429/403 behind historical low latency would keep hammering it.
        entry.0 = sample;
    } else {
        // EWMA (7/8 previous, 1/8 latest) avoids route-order oscillation.
        entry.0 = entry.0.saturating_mul(7).saturating_add(sample) / 8;
    }
    entry.1 = entry.1.saturating_add(1);
    if entries.len() > 64 {
        // Endpoint lists are configuration-bounded; clearing prevents unbounded
        // growth if configuration rotates during a long-running process.
        entries.clear();
    }
}

/// Reuse one HTTP client per endpoint/timeout so sequential snapshot and fee
/// requests retain the underlying connection pool. Only clients are cached;
/// account bytes and quote snapshots are always fetched fresh.
pub(super) fn shared_rpc_client(url: &str, timeout: Duration) -> Arc<RpcClient> {
    let timeout_ns = timeout.as_nanos().min(u128::from(u64::MAX)) as u64;
    let key = (url.to_owned(), timeout_ns);
    let cache = SHARED_RPC_CLIENT_CACHE.get_or_init(Default::default);

    {
        let entries = match cache.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(client) = entries.get(&key) {
            return client;
        }
    }

    let client = Arc::new(RpcClient::new_with_timeout_and_commitment(
        url.to_owned(),
        timeout,
        CommitmentConfig::processed(),
    ));
    let mut entries = match cache.lock() {
        Ok(entries) => entries,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(existing) = entries.get(&key) {
        return existing;
    }
    // Keep the cache bounded while preserving the actual FIFO insertion order.
    entries.insert(key, Arc::clone(&client), 32);
    client
}

pub(super) fn snapshot_batches(requested_keys: &[Pubkey]) -> Vec<Vec<Pubkey>> {
    let mut keys = requested_keys
        .iter()
        .copied()
        .filter(|key| *key != CLOCK_SYSVAR_ID)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return vec![vec![CLOCK_SYSVAR_ID]];
    }
    keys.chunks(99)
        .map(|chunk| {
            let mut batch = chunk.to_vec();
            batch.push(CLOCK_SYSVAR_ID);
            batch.sort_unstable();
            batch
        })
        .collect()
}

/// Prefer a live AccountStore bundle only when every route dependency has
/// delivered an actual accountNotification payload in the current WS epoch.
/// Subscription acknowledgements alone are not state observations. Use HTTP
/// for bootstrap, missing dependencies or recovery, without overwriting any
/// state already ahead of the RPC head.
fn fetch_validated_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
    max_staleness_slots: u64,
    route_dependencies_fully_observed: bool,
    store: &AccountStore,
) -> Result<SnapshotView, Box<dyn Error>> {
    let selection_started = Instant::now();
    let providers = ordered_snapshot_providers(urls)
        .into_iter()
        .filter(|(_, url)| snapshot_provider_cooldown_remaining(url).is_none())
        .collect::<Vec<_>>();
    record_stage_sample("provider_selection_cpu", selection_started.elapsed());
    if providers.is_empty() {
        return Err("all HTTP snapshot providers are cooling down".into());
    }
    let mut failures = Vec::new();
    for (provider_index, url) in providers {
        // A WS update can land while an HTTP snapshot is in flight. If that
        // advances the account-store head, retry once against the new
        // minContextSlot instead of repeatedly accepting an immediately stale
        // processed snapshot from the same provider.
        for attempt in 0..2 {
            let observed_head = store.head_slot();
            // Ask RPC for a point-in-time view inside the same lag window
            // that validation permits; pinning to the live head itself can
            // starve quotes whenever WS advances during an HTTP round trip.
            let minimum_acceptable_slot = observed_head.saturating_sub(max_staleness_slots);
            let min_context_slot = (minimum_acceptable_slot > 0).then_some(minimum_acceptable_slot);
            match fetch_snapshot_view_with_min_context_slot(
                std::slice::from_ref(url),
                requested_keys,
                min_context_slot,
            ) {
                Ok(view) => {
                    let validation_started = Instant::now();
                    let validation = store.validate_rpc_snapshot_view_for_route(
                        &view,
                        max_staleness_slots,
                        route_dependencies_fully_observed,
                    );
                    record_stage_sample("snapshot_validation_cpu", validation_started.elapsed());
                    match validation {
                        Ok(()) => return Ok(view),
                        Err(error) => {
                            let latest_head = store.head_slot();
                            if attempt == 0 && latest_head > observed_head {
                                continue;
                            }
                            cool_down_snapshot_provider(url, Duration::from_secs(2));
                            failures.push(format!(
                                "provider #{} route snapshot rejected at min_context_slot={}: {error}",
                                provider_index + 1,
                                min_context_slot.unwrap_or_default()
                            ));
                            break;
                        }
                    }
                }
                Err(error) => {
                    failures.push(format!(
                        "provider #{} route snapshot fetch failed at min_context_slot={}: {error}",
                        provider_index + 1,
                        min_context_slot.unwrap_or_default()
                    ));
                    break;
                }
            }
        }
    }
    Err(format!(
        "no HTTP provider produced a fresh coherent route snapshot: {}",
        failures.join("; ")
    )
    .into())
}

/// Conservative static-key derivation for
/// [`AccountStore::bundle_live_with_static`] from data already present in
/// the store: an account is static only when its snapshot proves it is an
/// SPL Token / Token-2022 **mint** (token-program owner and the exact
/// 82-byte mint layout) and it is not the Clock sysvar.
///
/// Supervisor seam: the remaining immutable categories named in the locked
/// scope (`AmmConfig`, Kamino `LendingMarket`, venue `Global` config
/// accounts) are owned by the same programs as their dynamic pool/reserve
/// state, so they cannot be derived soundly from owner+length alone in this
/// generic snapshot layer. Classifying them here by guessing discriminators
/// would risk treating a mutable account as static. Until a venue-owned
/// discriminator registry supplies those classifications (owned by the
/// supervisor/caller, not this file), such accounts stay dynamic and keep
/// the strict live-notification requirement — safe, only slower.
fn static_keys_for_live_bundle(
    store: &AccountStore,
    requested_keys: &[Pubkey],
    clock_sysvar: &Pubkey,
) -> HashSet<Pubkey> {
    const SPL_TOKEN_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
    const TOKEN_2022_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
    const SPL_MINT_LEN: usize = 82;
    requested_keys
        .iter()
        .copied()
        .filter(|key| *key != *clock_sysvar)
        .filter(|key| {
            store.get(key).is_some_and(|snapshot| {
                (snapshot.owner == SPL_TOKEN_PROGRAM_ID || snapshot.owner == TOKEN_2022_PROGRAM_ID)
                    && snapshot.data.len() == SPL_MINT_LEN
            })
        })
        .collect()
}

pub(super) fn live_or_rpc_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
    optional_keys: &[Pubkey],
    max_staleness_slots: u64,
    store: &AccountStore,
    observed_ws_account_keys: &RwLock<HashSet<Pubkey>>,
) -> Result<SnapshotView, Box<dyn Error>> {
    let route_dependencies_fully_observed = {
        let observed = observed_ws_account_keys
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fully_observed = !requested_keys.is_empty()
            && requested_keys.iter().all(|key| observed.contains(key))
            && store.contains_all_snapshots(requested_keys);
        let static_keys = static_keys_for_live_bundle(store, requested_keys, &CLOCK_SYSVAR_ID);
        if let Ok(view) = store.bundle_live_with_static(
            requested_keys,
            optional_keys,
            &CLOCK_SYSVAR_ID,
            &observed,
            &static_keys,
            max_staleness_slots,
        ) {
            return Ok(view);
        }
        fully_observed
    };

    // A live-feed fault is not a reason to quote from an unrelated HTTP
    // snapshot. The scanner control loop first restores a coherent Clock
    // watermark; quote workers then fetch a complete same-provider/same-slot
    // snapshot for each route and fail closed until watermark recovery succeeds.
    if store.is_uncertain() {
        let reason = store
            .uncertainty_reason()
            .unwrap_or_else(|| "unspecified live-feed fault".to_string());
        return Err(format!(
            "live account state is uncertain ({reason}); RPC recovery is required before quoting"
        )
        .into());
    }

    for attempt in 0..2 {
        let view = fetch_validated_snapshot_view(
            urls,
            requested_keys,
            max_staleness_slots,
            route_dependencies_fully_observed,
            store,
        )?;
        store.cache_snapshot_view(&view)?;
        // The WS head can advance after the provider-side validation but
        // before cache application completes. Re-read the watermark and make
        // one bounded retry pinned to that newer minContextSlot; never relax
        // per-account freshness to force a quote through.
        let validation_started = Instant::now();
        let validation_result = store.validate_rpc_snapshot_view_for_route(
            &view,
            max_staleness_slots,
            route_dependencies_fully_observed,
        );
        record_stage_sample("snapshot_validation_cpu", validation_started.elapsed());
        match validation_result {
            Ok(()) => return Ok(view),
            Err(_error)
                if should_retry_snapshot_after_head_advance(
                    attempt,
                    view.clock.slot.0,
                    store.head_slot(),
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err("route snapshot remained stale after one minContextSlot retry".into())
}

/// Decide whether fetched batches form one coherent view. The view slot is
/// the maximum batch slot. A batch below the view slot is coherent only when
/// it was re-fetched at or after the view slot and every non-Clock account
/// was byte-identical, which proves its state did not change across the view
/// slot. `proven_until` is 0 when no such proof exists.
fn coherent_view_slot(batches: &[(u64, u64)]) -> Option<u64> {
    let view_slot = batches.iter().map(|(slot, _)| *slot).max()?;
    batches
        .iter()
        .all(|(slot, proven_until)| *slot == view_slot || *proven_until >= view_slot)
        .then_some(view_slot)
}

/// Byte-equality of two fetches of the same batch, ignoring the Clock sysvar
/// (its slot/timestamp legitimately differs between fetches). Presence,
/// owner, lamports, data and executable flag must all match.
fn snapshot_batch_accounts_equal(
    keys: &[Pubkey],
    before: &[Option<solana_sdk::account::Account>],
    after: &[Option<solana_sdk::account::Account>],
) -> bool {
    if keys.len() != before.len() || keys.len() != after.len() {
        return false;
    }
    keys.iter().zip(before).zip(after).all(|((key, old), new)| {
        if *key == CLOCK_SYSVAR_ID {
            return true;
        }
        match (old, new) {
            (None, None) => true,
            (Some(old), Some(new)) => {
                old.owner == new.owner
                    && old.lamports == new.lamports
                    && old.data == new.data
                    && old.executable == new.executable
            }
            _ => false,
        }
    })
}

static SNAPSHOT_PROVIDER_CURSOR: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Rotate healthy *fallback* providers by an atomic cursor so concurrent
/// quote workers spread load across fallback HTTP RPCs while keeping each
/// individual snapshot strictly same-provider. The head provider is never
/// rotated away: `ordered_snapshot_providers` pins the configured primary
/// (aligned with the primary WS feed) first, and rotating it out would let
/// HTTP snapshots lag/appoint a different provider's slot context than the
/// WS updates they must cover. Only the tail (latency-ordered fallbacks)
/// rotates.
fn rotate_providers(providers: Vec<(usize, &String)>) -> Vec<(usize, &String)> {
    let len = providers.len();
    if len <= 2 {
        return providers;
    }
    let tail_len = len - 1;
    let start =
        SNAPSHOT_PROVIDER_CURSOR.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % tail_len;
    let mut rotated = providers;
    rotated[1..].rotate_left(start);
    rotated
}

pub(super) fn fetch_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
) -> Result<SnapshotView, Box<dyn Error>> {
    fetch_snapshot_view_with_min_context_slot(urls, requested_keys, None)
}

fn fetch_snapshot_view_with_min_context_slot(
    urls: &[String],
    requested_keys: &[Pubkey],
    min_context_slot: Option<u64>,
) -> Result<SnapshotView, Box<dyn Error>> {
    // Each getMultipleAccounts request is <=100 accounts (including Clock).
    // Requests are issued concurrently. Waves can straddle a slot boundary,
    // so batches below the anchor slot are re-fetched and join the view
    // only when byte-identical at or after the anchor (see
    // `coherent_view_slot`); otherwise the attempt is retried, never merged
    // on trust.
    let batches = snapshot_batches(requested_keys);
    let mut failures = Vec::new();
    let mut providers = rotate_providers(
        ordered_snapshot_providers(urls)
            .into_iter()
            .filter(|(_, url)| {
                !arb_provider::capabilities::is_ws_only_endpoint(url)
                    && snapshot_provider_cooldown_remaining(url).is_none()
            })
            .collect::<Vec<_>>(),
    );
    if providers.is_empty() {
        // Bounded single wait: when every provider is cooling down but the
        // shortest cooldown expires within the inline quota-wait cap, sleep
        // until it lapses (plus a small settle) and retry discovery once,
        // instead of failing the route outright. Longer cooldowns keep the
        // fail-fast rejection (route is retried on a later pass).
        let shortest = min_snapshot_cooldown_remaining(urls)
            .filter(|wait| *wait <= Duration::from_millis(QUOTA_WAIT_CAP_MS));
        if let Some(wait) = shortest {
            std::thread::sleep(wait + Duration::from_millis(10));
            providers = rotate_providers(
                ordered_snapshot_providers(urls)
                    .into_iter()
                    .filter(|(_, url)| {
                        !arb_provider::capabilities::is_ws_only_endpoint(url)
                            && snapshot_provider_cooldown_remaining(url).is_none()
                    })
                    .collect::<Vec<_>>(),
            );
        }
    }
    if providers.is_empty() {
        return Err("all configured HTTP snapshot providers are cooling down after rate-limit or access-denied responses".into());
    }
    let max_failures_before_cooldown = std::env::var("RPC_MAX_FAILURES_BEFORE_COOLDOWN")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(3)
        .clamp(1, 10);
    let mut quota_waits = Vec::<(usize, &String, u64)>::new();
    for pass in 0..2 {
        let round_providers: Vec<(usize, &String)> = if pass == 0 {
            providers.clone()
        } else {
            if quota_waits.is_empty() {
                break;
            }
            let min_wait_ms = quota_waits
                .iter()
                .map(|(_, _, w)| quota_wait_capped_ms(*w))
                .min()
                .unwrap_or(0);
            if min_wait_ms > 0 {
                std::thread::sleep(Duration::from_millis(min_wait_ms));
            }
            quota_waits
                .drain(..)
                .map(|(idx, url, _)| (idx, url))
                .collect()
        };
        for (provider_index, url) in round_providers {
            let provider_started_at = Instant::now();
            let max_attempts = configured_snapshot_attempts_per_provider();
            let mut provider_succeeded = false;
            for attempt in 0..max_attempts {
                if let Err(wait_ms) =
                    try_reserve_snapshot_quota(url, "getMultipleAccounts", batches.len() as u64)
                {
                    if pass == 0 && quota_wait_within_cap(wait_ms) {
                        quota_waits.push((provider_index, url, wait_ms));
                        break;
                    }
                    if quota_wait_within_cap(wait_ms) {
                        std::thread::sleep(Duration::from_millis(wait_ms));
                        if try_reserve_snapshot_quota(
                            url,
                            "getMultipleAccounts",
                            batches.len() as u64,
                        )
                        .is_err()
                        {
                            failures.push(format!(
                                "provider #{} local quota bucket busy (retry_after={}ms)",
                                provider_index + 1,
                                wait_ms
                            ));
                            break;
                        }
                    } else {
                        failures.push(format!(
                            "provider #{} local quota exhausted (retry_after={}ms)",
                            provider_index + 1,
                            wait_ms
                        ));
                        break;
                    }
                }
                let batch_fetch_started = Instant::now();
                let responses = if batches.len() == 1 {
                    let batch = batches[0].clone();
                    let rpc = shared_rpc_client(url, configured_snapshot_timeout());
                    rpc.get_multiple_accounts_with_config(
                        &batch,
                        snapshot_rpc_account_info_config(min_context_slot),
                    )
                    .map(|response| vec![(batch, response)])
                    .map_err(|error| error.to_string())
                } else {
                    std::thread::scope(|scope| {
                        let mut all_responses = Vec::with_capacity(batches.len());
                        for wave in batches.chunks(configured_snapshot_parallelism()) {
                            let handles = wave
                                .iter()
                                .map(|batch| {
                                    let batch = batch.clone();
                                    let url = url.clone();
                                    scope.spawn(move || {
                                        let rpc =
                                            shared_rpc_client(&url, configured_snapshot_timeout());
                                        rpc.get_multiple_accounts_with_config(
                                            &batch,
                                            snapshot_rpc_account_info_config(min_context_slot),
                                        )
                                        .map(|response| (batch, response))
                                        .map_err(|error| error.to_string())
                                    })
                                })
                                .collect::<Vec<_>>();
                            let wave_responses = handles
                                .into_iter()
                                .map(|handle| {
                                    handle
                                        .join()
                                        .map_err(|_| "snapshot batch worker panicked".to_string())?
                                })
                                .collect::<Result<Vec<_>, String>>()?;
                            all_responses.extend(wave_responses);
                        }
                        Ok::<_, String>(all_responses)
                    })
                };

                let mut responses = match responses {
                    Ok(responses) => responses,
                    Err(error) => {
                        let failure_class = classify_snapshot_rpc_failure(&error);
                        let safe_error = redact_snapshot_error(&error, url);
                        failures.push(format!(
                            "provider #{} attempt {} class={failure_class:?}: {safe_error}",
                            provider_index + 1,
                            attempt + 1
                        ));
                        match failure_class {
                            SnapshotRpcFailureClass::RateLimited => {
                                // Do not retry the same throttled endpoint in one quote wave.
                                cool_down_snapshot_provider(url, Duration::from_secs(30));
                                break;
                            }
                            SnapshotRpcFailureClass::Forbidden => {
                                // 403 is an auth/permission/configuration failure.
                                cool_down_snapshot_provider(url, Duration::from_secs(300));
                                break;
                            }
                            SnapshotRpcFailureClass::UnsupportedRequest => {
                                // Invalid params / unsupported encoding is deterministic for
                                // this request shape; retrying the same provider cannot help.
                                break;
                            }
                            SnapshotRpcFailureClass::Transient => {
                                let consecutive = record_snapshot_transient_failure(url);
                                if attempt + 1 < max_attempts {
                                    let delay = arb_provider::quota::backoff_delay(
                                        attempt,
                                        Duration::from_millis(150),
                                        Duration::from_millis(1_500),
                                        snapshot_endpoint_salt(url),
                                    );
                                    std::thread::sleep(delay);
                                } else if consecutive >= max_failures_before_cooldown {
                                    cool_down_snapshot_provider(url, Duration::from_secs(5));
                                }
                                continue;
                            }
                        }
                    }
                };
                record_stage_sample("account_batch_fetch_rpc", batch_fetch_started.elapsed());
                if responses.is_empty() {
                    failures.push(format!(
                        "provider #{} returned no snapshot batches",
                        provider_index + 1
                    ));
                    continue;
                }
                // Batches issued in waves can straddle a slot boundary even
                // when concurrent: the RPC context slot is where each
                // request executed. Re-fetch every batch below the anchor
                // (maximum) slot; a batch joins the view at the anchor slot
                // only if the re-fetch happened at or after the anchor and
                // all non-Clock accounts were byte-identical, proving they
                // did not change across the anchor slot. Anything else is
                // rejected and retried, never merged on trust.
                let mut proven_until = vec![0u64; responses.len()];
                let mut context_slot: Option<u64> = None;
                let mut refetch_failed = false;
                for _round in 0..=2 {
                    let pairs: Vec<(u64, u64)> = responses
                        .iter()
                        .enumerate()
                        .map(|(index, (_, response))| (response.context.slot, proven_until[index]))
                        .collect();
                    if let Some(slot) = coherent_view_slot(&pairs) {
                        context_slot = Some(slot);
                        break;
                    }
                    let anchor_slot = pairs.iter().map(|(slot, _)| *slot).max().unwrap_or(0);
                    let stale_indices: Vec<usize> = responses
                        .iter()
                        .enumerate()
                        .filter(|(index, (_, response))| {
                            response.context.slot < anchor_slot
                                && proven_until[*index] < anchor_slot
                        })
                        .map(|(index, _)| index)
                        .collect();
                    if stale_indices.is_empty() {
                        break;
                    }
                    let stale_batches: Vec<Vec<Pubkey>> = stale_indices
                        .iter()
                        .map(|&index| responses[index].0.clone())
                        .collect();
                    let refetch_min_context_slot = Some(anchor_slot);
                    let refetched = std::thread::scope(|scope| {
                        let mut all_refetched = Vec::with_capacity(stale_batches.len());
                        for wave in stale_batches.chunks(configured_snapshot_parallelism()) {
                            let handles = wave
                                .iter()
                                .map(|batch| {
                                    let batch = batch.clone();
                                    let url = url.clone();
                                    scope.spawn(move || {
                                        let rpc =
                                            shared_rpc_client(&url, configured_snapshot_timeout());
                                        rpc.get_multiple_accounts_with_config(
                                            &batch,
                                            snapshot_rpc_account_info_config(
                                                refetch_min_context_slot,
                                            ),
                                        )
                                        .map(|response| (batch, response))
                                        .map_err(|error| error.to_string())
                                    })
                                })
                                .collect::<Vec<_>>();
                            let wave_refetched = handles
                                .into_iter()
                                .map(|handle| {
                                    handle
                                        .join()
                                        .map_err(|_| "snapshot batch worker panicked".to_string())?
                                })
                                .collect::<Result<Vec<_>, String>>()?;
                            all_refetched.extend(wave_refetched);
                        }
                        Ok::<_, String>(all_refetched)
                    });
                    match refetched {
                        Err(error) => {
                            failures.push(format!(
                                "provider #{} attempt {} mixed-slot re-fetch failed: {}",
                                provider_index + 1,
                                attempt + 1,
                                redact_snapshot_error(&error, url)
                            ));
                            refetch_failed = true;
                            break;
                        }
                        Ok(refetched) => {
                            for (position, &index) in stale_indices.iter().enumerate() {
                                let Some((_, new_response)) = refetched.get(position) else {
                                    refetch_failed = true;
                                    break;
                                };
                                let equal = snapshot_batch_accounts_equal(
                                    &responses[index].0,
                                    &responses[index].1.value,
                                    &new_response.value,
                                );
                                let new_slot = new_response.context.slot;
                                proven_until[index] = if equal && new_slot >= anchor_slot {
                                    new_slot
                                } else {
                                    0
                                };
                                responses[index].1 = new_response.clone();
                            }
                            if refetch_failed {
                                break;
                            }
                        }
                    }
                }
                if refetch_failed {
                    continue;
                }
                let Some(context_slot) = context_slot else {
                    failures.push(format!(
                        "provider #{} attempt {} returned mixed context slots across {} account batches after bounded re-fetch",
                        provider_index + 1,
                        attempt + 1,
                        responses.len()
                    ));
                    continue;
                };

                let assembly_started = Instant::now();
                let mut clock_context: Option<ClockContext> = None;
                let mut entries = HashMap::new();
                let received_at_ns = now_unix_ns();
                let provider = ProviderId::new("scanner-http-snapshot");
                let mut invalid_batch = None;
                for (batch, response) in responses {
                    let batch_slot = response.context.slot;
                    if response.value.len() != batch.len() {
                        invalid_batch =
                            Some("RPC returned an unexpected account count".to_string());
                        break;
                    }
                    let Some(clock_index) = batch.iter().position(|key| *key == CLOCK_SYSVAR_ID)
                    else {
                        invalid_batch =
                            Some("snapshot batch omitted the Clock sysvar key".to_string());
                        break;
                    };
                    let Some(clock_account) = response.value[clock_index].as_ref() else {
                        invalid_batch = Some("RPC omitted the Clock sysvar account".to_string());
                        break;
                    };
                    if clock_account.data.len() < 40 {
                        invalid_batch = Some("RPC returned a truncated Clock sysvar".to_string());
                        break;
                    }
                    let epoch = u64::from_le_bytes(clock_account.data[16..24].try_into()?);
                    let unix_timestamp = i64::from_le_bytes(clock_account.data[32..40].try_into()?);
                    let current_clock = ClockContext {
                        slot: Slot(context_slot),
                        epoch,
                        unix_timestamp,
                    };
                    // Only batches executed at the view slot vote on the
                    // Clock; a proven batch below the view slot legitimately
                    // carries an older Clock.
                    if batch_slot == context_slot {
                        if clock_context.is_some_and(|clock| clock != current_clock) {
                            invalid_batch = Some(
                                "Clock sysvar differed between same-slot account batches"
                                    .to_string(),
                            );
                            break;
                        }
                        clock_context = Some(current_clock);
                    }

                    for (key, account) in batch.into_iter().zip(response.value) {
                        if key == CLOCK_SYSVAR_ID && batch_slot != context_slot {
                            continue;
                        }
                        if let Some(account) = account {
                            entries.insert(
                                key,
                                AccountSnapshot {
                                    pubkey: key,
                                    owner: account.owner,
                                    data: account.data.into(),
                                    slot: Slot(context_slot),
                                    write_version: WriteVersion(0),
                                    provider: provider.clone(),
                                    received_at_ns,
                                },
                            );
                        }
                    }
                }
                if let Some(error) = invalid_batch {
                    failures.push(format!(
                        "provider #{} attempt {}: {error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    continue;
                }
                let Some(clock) = clock_context else {
                    failures.push(format!(
                        "provider #{} did not yield a Clock context",
                        provider_index + 1
                    ));
                    continue;
                };
                record_stage_sample("snapshot_assembly_cpu", assembly_started.elapsed());
                record_stage_sample("provider_attempt_total_rpc", provider_started_at.elapsed());
                reset_snapshot_failures(url);
                record_snapshot_provider_latency(url, provider_started_at.elapsed(), true);
                provider_succeeded = true;
                let _ = provider_succeeded;
                return Ok(SnapshotView::new(clock, entries));
            }
            if !provider_succeeded && !quota_waits.iter().any(|(_, u, _)| *u == url) {
                record_snapshot_provider_latency(url, provider_started_at.elapsed(), false);
            }
        }
    }
    Err(format!(
        "coherent same-slot route snapshot failed: {}",
        failures.join(" | ")
    )
    .into())
}

/// RPC clients can rewrite a configured URL before it appears in the error
/// text, for example by inserting `/` before `?`. Exact replacement is not
/// enough: strip every URL so query-string API keys cannot reach logs.
pub(super) fn redact_snapshot_error(error: &str, configured_url: &str) -> String {
    let safe = if configured_url.is_empty() {
        error.to_string()
    } else {
        error.replace(configured_url, "<redacted-rpc-endpoint>")
    };
    redact_urls_in_text(&safe)
}

fn redact_urls_in_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        output.push_str(&rest[..start]);
        output.push_str("<redacted-rpc-endpoint>");
        let after = &rest[start..];
        let end = after
            .char_indices()
            .find(|(_, character)| {
                character.is_whitespace() || matches!(character, ',' | ';' | ')' | ']' | '}' | '|')
            })
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    output.push_str(rest);
    output
}

pub(super) fn merge_discovered_keys(
    base: &[Pubkey],
    a: &DiscoveredKeys,
    b: &DiscoveredKeys,
    flash: &[Pubkey],
) -> Vec<Pubkey> {
    let mut keys = base.to_vec();
    keys.extend(a.required.iter().chain(a.optional.iter()).copied());
    keys.extend(b.required.iter().chain(b.optional.iter()).copied());
    keys.extend(flash.iter().copied());
    keys.push(CLOCK_SYSVAR_ID);
    keys.sort_unstable();
    keys.dedup();
    keys
}

pub(super) fn ensure_pool_unchanged(
    before: &SnapshotView,
    after: &SnapshotView,
    pool: &Pubkey,
) -> Result<(), Box<dyn Error>> {
    let before_digest = before.get(pool).map(AccountSnapshot::data_digest);
    let after_digest = after.get(pool).map(AccountSnapshot::data_digest);
    if before_digest.is_none() || before_digest != after_digest {
        // Typed retryable state error (matched by `is_retryable_route_error`
        // via `ArbError::State`) carrying the `DRIFT_ERROR_PREFIX` tag so
        // the classifier also recognizes it after any string re-boxing.
        return Err(Box::new(arb_errors::ArbError::State(
            arb_errors::StateError::Incoherent(format!(
                "{DRIFT_ERROR_PREFIX} pool {pool} changed while discovering its quote account set; retry on the next WebSocket update"
            )),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod snapshot_coherence_tests {
    use super::{coherent_view_slot, snapshot_batch_accounts_equal};
    use solana_pubkey::Pubkey;
    use solana_sdk::account::Account;

    fn account(lamports: u64, data: &[u8]) -> Account {
        Account {
            lamports,
            data: data.to_vec(),
            owner: Pubkey::new_unique(),
            executable: false,
            rent_epoch: 0,
        }
    }

    #[test]
    fn same_slot_batches_are_coherent_at_that_slot() {
        assert_eq!(coherent_view_slot(&[(100, 0), (100, 0)]), Some(100));
        assert_eq!(coherent_view_slot(&[(100, 0)]), Some(100));
        assert_eq!(coherent_view_slot(&[]), None);
    }

    #[test]
    fn mixed_slots_without_proof_are_incoherent() {
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 0)]), None);
        // Proof older than the anchor slot does not cover the view slot.
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 99)]), None);
    }

    #[test]
    fn byte_identical_refetch_at_or_after_anchor_proves_coherence() {
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 100)]), Some(100));
        assert_eq!(coherent_view_slot(&[(100, 0), (99, 105)]), Some(100));
    }

    #[test]
    fn batch_equality_ignores_clock_but_detects_any_account_change() {
        let clock = solana_sdk::sysvar::clock::ID;
        let pool = Pubkey::new_unique();
        let keys = vec![clock, pool];
        let before = vec![Some(account(1, &[9, 9])), Some(account(50, &[1, 2]))];
        // Clock bytes changed across slots; pool is identical.
        let after = vec![Some(account(1, &[8, 8, 8])), Some(account(50, &[1, 2]))];
        // Owner differs per account() call, so rebuild with a fixed owner.
        let owner = before[1].as_ref().expect("present").owner;
        let mut after = after;
        after[1].as_mut().expect("present").owner = owner;
        assert!(snapshot_batch_accounts_equal(&keys, &before, &after));

        let changed_data = vec![
            after[0].clone(),
            Some(Account {
                data: vec![1, 3],
                ..after[1].as_ref().expect("present").clone()
            }),
        ];
        assert!(!snapshot_batch_accounts_equal(
            &keys,
            &before,
            &changed_data
        ));

        let changed_lamports = vec![
            after[0].clone(),
            Some(Account {
                lamports: 51,
                ..after[1].as_ref().expect("present").clone()
            }),
        ];
        assert!(!snapshot_batch_accounts_equal(
            &keys,
            &before,
            &changed_lamports
        ));

        let missing = vec![after[0].clone(), None];
        assert!(!snapshot_batch_accounts_equal(&keys, &before, &missing));
        assert!(!snapshot_batch_accounts_equal(&keys, &before, &after[..1]));
    }
}

#[cfg(test)]
mod rpc_client_cache_tests {
    use super::shared_rpc_client;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn http_clients_are_reused_per_endpoint_and_timeout_policy() {
        let endpoint = "http://127.0.0.1:18899";
        let first = shared_rpc_client(endpoint, Duration::from_secs(12));
        let second = shared_rpc_client(endpoint, Duration::from_secs(12));
        let priority_fee = shared_rpc_client(endpoint, Duration::from_secs(4));

        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &priority_fee));
    }

    #[test]
    fn snapshot_provider_order_keeps_primary_then_sorts_measured_fallbacks() {
        let primary = "http://snapshot-primary.invalid".to_string();
        let slow = "http://snapshot-slow-fallback.invalid".to_string();
        let fast = "http://snapshot-fast-fallback.invalid".to_string();
        let unknown = "http://snapshot-unknown-fallback.invalid".to_string();
        super::record_snapshot_provider_latency(&primary, Duration::from_millis(900), true);
        super::record_snapshot_provider_latency(&slow, Duration::from_millis(800), true);
        super::record_snapshot_provider_latency(&fast, Duration::from_millis(40), true);
        let urls = [primary.clone(), slow.clone(), unknown.clone(), fast.clone()];
        let ordered = super::ordered_snapshot_providers(&urls);
        assert_eq!(ordered[0].1, &primary);
        assert_eq!(ordered[1].1, &fast);
        assert_eq!(ordered[2].1, &slow);
        assert_eq!(ordered[3].1, &unknown);
    }

    #[test]
    fn min_snapshot_cooldown_reports_shortest_cooling_provider() {
        let cooling = "http://cooling-provider.invalid".to_string();
        let healthy = "http://healthy-provider.invalid".to_string();
        let healthy_only = vec![healthy.clone()];
        assert_eq!(super::min_snapshot_cooldown_remaining(&healthy_only), None);
        super::cool_down_snapshot_provider(&cooling, std::time::Duration::from_secs(30));
        let both = vec![healthy, cooling];
        let shortest = super::min_snapshot_cooldown_remaining(&both);
        let remaining = shortest.expect("cooling provider must report a remaining cooldown");
        assert!(
            remaining > std::time::Duration::ZERO
                && remaining <= std::time::Duration::from_secs(30),
            "remaining={remaining:?}"
        );
    }

    #[test]
    fn rotate_providers_spreads_load_while_keeping_every_endpoint() {
        let a = "http://provider-a.invalid".to_string();
        let b = "http://provider-b.invalid".to_string();
        let c = "http://provider-c.invalid".to_string();
        // Regression: the ordered head (configured primary, WS-aligned) must
        // stay first across rotations; only fallbacks may rotate.
        for _ in 0..8 {
            let rotated = super::rotate_providers(vec![(0, &a), (1, &b), (2, &c)]);
            assert_eq!(rotated.len(), 3);
            assert_eq!(rotated[0].1, &a, "primary must remain first");
            assert_ne!(rotated[1].1, rotated[2].1);
        }
        // Two providers: head pinned, single fallback has nothing to rotate.
        let pair = super::rotate_providers(vec![(0, &a), (1, &b)]);
        assert_eq!(pair[0].1, &a);
        assert_eq!(pair[1].1, &b);
    }

    #[test]
    fn snapshot_errors_redact_rewritten_rpc_urls_and_query_keys() {
        let configured = "https://rpc.example?api_key=super-secret";
        let error = "error sending request for url (https://rpc.example/?api_key=super-secret)";
        let redacted = super::redact_snapshot_error(error, configured);
        assert!(redacted.contains("<redacted-rpc-endpoint>"));
        assert!(!redacted.contains("super-secret"));
        assert!(!redacted.contains("rpc.example"));
    }

    #[test]
    fn snapshot_rpc_failures_distinguish_rate_limit_access_denial_unsupported_and_transient_errors()
    {
        use super::{classify_snapshot_rpc_failure, SnapshotRpcFailureClass};

        assert_eq!(
            classify_snapshot_rpc_failure("HTTP 429 Too Many Requests"),
            SnapshotRpcFailureClass::RateLimited
        );
        assert_eq!(
            classify_snapshot_rpc_failure("HTTP 403 Forbidden"),
            SnapshotRpcFailureClass::Forbidden
        );
        assert_eq!(
            classify_snapshot_rpc_failure("RPC response error -32602: unsupported encoding"),
            SnapshotRpcFailureClass::UnsupportedRequest
        );
        assert_eq!(
            classify_snapshot_rpc_failure("connection timed out"),
            SnapshotRpcFailureClass::Transient
        );
    }

    #[test]
    fn rate_limited_snapshot_provider_is_temporarily_cooled_down() {
        let endpoint = "https://snapshot-rate-limited.invalid";
        super::cool_down_snapshot_provider(endpoint, Duration::from_secs(30));
        assert!(super::snapshot_provider_cooldown_remaining(endpoint)
            .is_some_and(|remaining| remaining >= Duration::from_secs(29)));
    }

    #[test]
    fn snapshot_batch_parallelism_is_bounded_and_configurable() {
        assert_eq!(super::snapshot_parallelism_from_value(None), 4);
        assert_eq!(super::snapshot_parallelism_from_value(Some("1")), 1);
        assert_eq!(super::snapshot_parallelism_from_value(Some("99")), 8);
        assert_eq!(super::snapshot_parallelism_from_value(Some("0")), 1);
        assert_eq!(super::snapshot_parallelism_from_value(Some("invalid")), 4);
    }

    #[test]
    fn snapshot_timeout_and_provider_attempts_are_bounded() {
        assert_eq!(super::snapshot_timeout_ms_from_value(None), 4_000);
        assert_eq!(super::snapshot_timeout_ms_from_value(Some("500")), 1_000);
        assert_eq!(super::snapshot_timeout_ms_from_value(Some("99999")), 15_000);
        assert_eq!(
            super::snapshot_timeout_ms_from_value(Some("invalid")),
            4_000
        );
        assert_eq!(super::snapshot_attempts_from_value(None), 2);
        assert_eq!(super::snapshot_attempts_from_value(Some("1")), 1);
        assert_eq!(super::snapshot_attempts_from_value(Some("99")), 3);
        assert_eq!(super::snapshot_attempts_from_value(Some("0")), 1);
        assert_eq!(super::snapshot_attempts_from_value(Some("invalid")), 2);
    }
}

#[cfg(test)]
mod shared_rpc_client_cache_eviction_tests {
    use super::{shared_rpc_client, RpcClientCacheKey, SharedRpcClientCache};
    use solana_client::rpc_client::RpcClient;
    use std::time::Duration;

    fn key(url: &str) -> RpcClientCacheKey {
        (url.to_owned(), 1_000_000_000u64)
    }

    fn client(url: &str) -> std::sync::Arc<RpcClient> {
        shared_rpc_client(url, Duration::from_secs(12))
    }

    #[test]
    fn cache_capacity_evicts_only_the_oldest_entry() {
        let mut cache = SharedRpcClientCache::default();
        let capacity = 2usize;
        let first = key("http://127.0.0.1:1");
        let second = key("http://127.0.0.1:2");
        let third = key("http://127.0.0.1:3");

        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        cache.insert(second.clone(), client("http://127.0.0.1:2"), capacity);
        cache.insert(third.clone(), client("http://127.0.0.1:3"), capacity);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
    }

    #[test]
    fn updating_an_existing_key_does_not_duplicate_fifo_nodes() {
        let mut cache = SharedRpcClientCache::default();
        let capacity = 2usize;
        let first = key("http://127.0.0.1:1");
        let second = key("http://127.0.0.1:2");
        let third = key("http://127.0.0.1:3");

        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        cache.insert(second.clone(), client("http://127.0.0.1:2"), capacity);
        // Updating an existing key refreshes its entry without moving it
        // to the back of the FIFO order.
        cache.insert(first.clone(), client("http://127.0.0.1:1"), capacity);
        // The next insert evicts the oldest node (first), not the refreshed one.
        cache.insert(third.clone(), client("http://127.0.0.1:3"), capacity);

        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
        assert_eq!(cache.insertion_order.len(), 2);
    }
}

#[cfg(test)]
mod recovery_anchor_tests {
    use super::{recovery_anchor_keys, static_keys_for_live_bundle};
    use arb_ingestion::AccountUpdate;
    use arb_state::AccountStore;
    use arb_types::{ProviderId, UnixTimestampNs};
    use solana_pubkey::Pubkey;
    use solana_sdk::sysvar::clock::ID as CLOCK_SYSVAR_ID;
    use std::sync::Arc;

    #[test]
    fn recovery_anchor_uses_only_the_clock_sysvar() {
        let requested = [Pubkey::new_unique(), Pubkey::new_unique()];
        assert_eq!(
            recovery_anchor_keys(&requested).expect("tracked route accounts"),
            vec![CLOCK_SYSVAR_ID]
        );
    }

    #[test]
    fn recovery_anchor_rejects_an_empty_tracked_account_set() {
        assert!(recovery_anchor_keys(&[]).is_err());
    }

    #[test]
    fn static_key_derivation_accepts_only_82byte_token_mints() {
        const SPL_TOKEN_PROGRAM_ID: Pubkey =
            Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
        let store = AccountStore::new();
        let mint = Pubkey::new_unique();
        let token_account = Pubkey::new_unique();
        let clock_like = Pubkey::new_unique();
        let apply = |key: Pubkey, owner: Pubkey, len: usize| {
            store
                .apply(AccountUpdate {
                    pubkey: key,
                    owner,
                    data: Arc::from(vec![0u8; len].into_boxed_slice()),
                    slot: 10,
                    write_version: 1,
                    provider: ProviderId::new("ws-test"),
                    received_at_ns: UnixTimestampNs(0),
                })
                .unwrap();
        };
        apply(mint, SPL_TOKEN_PROGRAM_ID, 82);
        // A 165-byte token *account* (vault-like) is dynamic, not a mint.
        apply(token_account, SPL_TOKEN_PROGRAM_ID, 165);
        // Even a mint-shaped Clock key is never classified static.
        apply(clock_like, SPL_TOKEN_PROGRAM_ID, 82);

        let requested = [mint, token_account, clock_like];
        assert_eq!(
            static_keys_for_live_bundle(&store, &requested, &clock_like),
            std::collections::HashSet::from([mint])
        );
    }
}

#[cfg(test)]
mod drift_and_quota_cap_tests {
    use super::*;

    fn view_with_pool(pool: Pubkey, data: Vec<u8>, slot: u64) -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(slot),
                epoch: 1,
                unix_timestamp: 2,
            },
            HashMap::from([(
                pool,
                AccountSnapshot {
                    pubkey: pool,
                    owner: Pubkey::new_unique(),
                    data: Arc::from(data),
                    slot: Slot(slot),
                    write_version: WriteVersion(0),
                    provider: ProviderId::new("test"),
                    received_at_ns: arb_types::UnixTimestampNs(1),
                },
            )]),
        )
    }

    #[test]
    fn pool_drift_error_is_typed_state_error_with_drift_prefix() {
        let pool = Pubkey::new_unique();
        let before = view_with_pool(pool, vec![1, 2, 3], 1);
        let after = view_with_pool(pool, vec![9, 9, 9], 2);
        let error = ensure_pool_unchanged(&before, &after, &pool).expect_err("drift");
        let text = error.to_string();
        assert!(
            text.contains(DRIFT_ERROR_PREFIX),
            "drift prefix missing from: {text}"
        );
        assert!(text.contains("changed while discovering its quote account set"));
        assert!(
            matches!(
                error.downcast_ref::<arb_errors::ArbError>(),
                Some(arb_errors::ArbError::State(
                    arb_errors::StateError::Incoherent(_)
                ))
            ),
            "drift error must be a typed ArbError::State, got: {text}"
        );
    }

    #[test]
    fn unchanged_pool_passes_drift_check() {
        let pool = Pubkey::new_unique();
        let before = view_with_pool(pool, vec![1, 2, 3], 1);
        let after = view_with_pool(pool, vec![1, 2, 3], 2);
        assert!(ensure_pool_unchanged(&before, &after, &pool).is_ok());
    }

    #[test]
    fn snapshot_rpc_config_pins_the_requested_minimum_context_slot() {
        let config = snapshot_rpc_account_info_config(Some(42));
        assert_eq!(config.min_context_slot, Some(42));
        assert_eq!(
            config.encoding,
            Some(solana_account_decoder_client_types::UiAccountEncoding::Base64)
        );
        assert_eq!(config.commitment, Some(CommitmentConfig::processed()));

        let unpinned = snapshot_rpc_account_info_config(None);
        assert_eq!(unpinned.min_context_slot, None);
        assert_eq!(
            unpinned.encoding,
            Some(solana_account_decoder_client_types::UiAccountEncoding::Base64)
        );
        assert_eq!(unpinned.commitment, Some(CommitmentConfig::processed()));
    }

    #[test]
    fn route_snapshot_retries_only_when_the_live_head_advanced() {
        assert!(should_retry_snapshot_after_head_advance(0, 100, 101));
        assert!(!should_retry_snapshot_after_head_advance(1, 100, 101));
        assert!(!should_retry_snapshot_after_head_advance(0, 100, 100));
        assert!(!should_retry_snapshot_after_head_advance(0, 101, 100));
    }

    #[test]
    fn quota_wait_cap_honors_retry_after_up_to_5000ms_only() {
        assert_eq!(QUOTA_WAIT_CAP_MS, 5_000);
        assert!(quota_wait_within_cap(0));
        assert!(quota_wait_within_cap(1_500));
        assert!(quota_wait_within_cap(5_000));
        assert!(!quota_wait_within_cap(5_001));
        assert_eq!(quota_wait_capped_ms(1_500), 1_500);
        assert_eq!(quota_wait_capped_ms(9_999), 5_000);
    }
}
