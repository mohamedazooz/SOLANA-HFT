use super::*;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotRpcFailureClass {
    RateLimited,
    Forbidden,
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
    let pending: Vec<&String> = {
        let cache = SNAPSHOT_PROVIDER_LATENCY.get_or_init(Default::default);
        let entries = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        urls.iter()
            .filter(|url| !entries.contains_key(*url))
            .collect()
    };
    if pending.is_empty() {
        return;
    }
    std::thread::scope(|scope| {
        for url in pending {
            scope.spawn(move || {
                let started = Instant::now();
                let result = shared_rpc_client(url, Duration::from_secs(4))
                    .get_multiple_accounts_with_commitment(
                        &[CLOCK_SYSVAR_ID],
                        CommitmentConfig::processed(),
                    );
                let ok = match result {
                    Ok(response) => !response.value.is_empty(),
                    Err(error) => {
                        match classify_snapshot_rpc_failure(&error.to_string()) {
                            SnapshotRpcFailureClass::RateLimited => {
                                cool_down_snapshot_provider(url, Duration::from_secs(30));
                            }
                            SnapshotRpcFailureClass::Forbidden => {
                                cool_down_snapshot_provider(url, Duration::from_secs(300));
                            }
                            SnapshotRpcFailureClass::Transient => {}
                        }
                        false
                    }
                };
                record_snapshot_provider_latency(url, started.elapsed(), ok);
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
) -> Result<(usize, u64), Box<dyn Error>> {
    // A global snapshot of hundreds of accounts cannot reliably share one
    // RPC context slot across multiple requests. Re-establish only the Clock
    // watermark with one same-provider request; every route is then fetched
    // and validated as its own complete same-provider, same-slot view.
    let anchor_keys = recovery_anchor_keys(requested_keys).map_err(str::to_string)?;
    let providers = ordered_snapshot_providers(urls)
        .into_iter()
        .filter(|(_, url)| snapshot_provider_cooldown_remaining(url).is_none())
        .collect::<Vec<_>>();
    let mut failures = Vec::new();
    for (provider_index, url) in providers {
        let view = match fetch_snapshot_view(std::slice::from_ref(url), &anchor_keys) {
            Ok(view) => view,
            Err(error) => {
                failures.push(format!(
                    "provider #{} Clock fetch failed: {error}",
                    provider_index + 1
                ));
                continue;
            }
        };
        let recovered_accounts = view.len();
        if recovered_accounts != 1 {
            failures.push(format!(
                "provider #{} returned {recovered_accounts} Clock watermark accounts instead of one",
                provider_index + 1
            ));
            cool_down_snapshot_provider(url, Duration::from_secs(2));
            continue;
        }
        let recovered_slot = view.clock.slot.0;
        match store.replace_from_snapshot_view_with_max_head_lag(&view, max_staleness_slots) {
            Ok(()) => return Ok((recovered_accounts, recovered_slot)),
            Err(error) => {
                cool_down_snapshot_provider(url, Duration::from_secs(2));
                failures.push(format!(
                    "provider #{} Clock watermark rejected at slot {recovered_slot}: {error}",
                    provider_index + 1
                ));
            }
        }
    }
    Err(format!(
        "no HTTP provider produced a current Clock watermark: {}",
        failures.join("; ")
    )
    .into())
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
    let providers = ordered_snapshot_providers(urls)
        .into_iter()
        .filter(|(_, url)| snapshot_provider_cooldown_remaining(url).is_none())
        .collect::<Vec<_>>();
    if providers.is_empty() {
        return Err("all HTTP snapshot providers are cooling down".into());
    }
    let mut failures = Vec::new();
    for (provider_index, url) in providers {
        match fetch_snapshot_view(std::slice::from_ref(url), requested_keys) {
            Ok(view) => match store.validate_rpc_snapshot_view_for_route(
                &view,
                max_staleness_slots,
                route_dependencies_fully_observed,
            ) {
                Ok(()) => return Ok(view),
                Err(error) => {
                    // A successful RPC response can still be behind a WS
                    // account update. Demote it briefly and try another
                    // provider rather than rejecting the route immediately.
                    cool_down_snapshot_provider(url, Duration::from_secs(2));
                    failures.push(format!(
                        "provider #{} route snapshot rejected: {error}",
                        provider_index + 1
                    ));
                }
            },
            Err(error) => failures.push(format!(
                "provider #{} route snapshot fetch failed: {error}",
                provider_index + 1
            )),
        }
    }
    Err(format!(
        "no HTTP provider produced a fresh coherent route snapshot: {}",
        failures.join("; ")
    )
    .into())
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
        if let Ok(view) = store.bundle_live(
            requested_keys,
            optional_keys,
            &CLOCK_SYSVAR_ID,
            &observed,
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

    let view = fetch_validated_snapshot_view(
        urls,
        requested_keys,
        max_staleness_slots,
        route_dependencies_fully_observed,
        store,
    )?;
    store.cache_snapshot_view(&view)?;
    // The WS head can advance while the RPC batches are in flight. Recheck
    // after cache application so a racing fork/disconnect or stale response
    // cannot escape into exact quote evaluation.
    store.validate_rpc_snapshot_view_for_route(
        &view,
        max_staleness_slots,
        route_dependencies_fully_observed,
    )?;
    Ok(view)
}

pub(super) fn fetch_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
) -> Result<SnapshotView, Box<dyn Error>> {
    // Each getMultipleAccounts request is <=100 accounts (including Clock).
    // Requests are issued concurrently and accepted only if every response
    // reports the exact same context.slot. Different slots are retried, never
    // merged into a synthetic "coherent" view.
    let batches = snapshot_batches(requested_keys);
    let mut failures = Vec::new();
    let providers = ordered_snapshot_providers(urls)
        .into_iter()
        .filter(|(_, url)| snapshot_provider_cooldown_remaining(url).is_none())
        .collect::<Vec<_>>();
    if providers.is_empty() {
        return Err("all configured HTTP snapshot providers are cooling down after rate-limit or access-denied responses".into());
    }
    for (provider_index, url) in providers {
        let provider_started_at = Instant::now();
        let max_attempts = configured_snapshot_attempts_per_provider();
        for attempt in 0..max_attempts {
            let responses = std::thread::scope(|scope| {
                let mut all_responses = Vec::with_capacity(batches.len());
                for wave in batches.chunks(configured_snapshot_parallelism()) {
                    let handles = wave
                        .iter()
                        .map(|batch| {
                            let batch = batch.clone();
                            let url = url.clone();
                            scope.spawn(move || {
                                let rpc = shared_rpc_client(&url, configured_snapshot_timeout());
                                rpc.get_multiple_accounts_with_commitment(
                                    &batch,
                                    CommitmentConfig::processed(),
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
            });

            let responses = match responses {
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
                            // Do not retry the same throttled endpoint three times
                            // in one quote wave. Rotate immediately and cool it down.
                            cool_down_snapshot_provider(url, Duration::from_secs(30));
                            break;
                        }
                        SnapshotRpcFailureClass::Forbidden => {
                            // 403 is an auth/permission/configuration failure, not
                            // a transient network error. Stop retrying this endpoint.
                            cool_down_snapshot_provider(url, Duration::from_secs(300));
                            break;
                        }
                        SnapshotRpcFailureClass::Transient => {
                            if attempt + 1 < max_attempts {
                                let backoff_ms = 150u64.saturating_mul(1u64 << attempt);
                                std::thread::sleep(Duration::from_millis(backoff_ms));
                            } else {
                                cool_down_snapshot_provider(url, Duration::from_secs(5));
                            }
                            continue;
                        }
                    }
                }
            };
            let Some((_, first_response)) = responses.first() else {
                failures.push(format!(
                    "provider #{} returned no snapshot batches",
                    provider_index + 1
                ));
                continue;
            };
            let context_slot = first_response.context.slot;
            if responses
                .iter()
                .any(|(_, response)| response.context.slot != context_slot)
            {
                failures.push(format!(
                    "provider #{} attempt {} returned mixed context slots across {} account batches",
                    provider_index + 1,
                    attempt + 1,
                    responses.len()
                ));
                continue;
            }

            let mut clock_context: Option<ClockContext> = None;
            let mut entries = HashMap::new();
            let received_at_ns = now_unix_ns();
            let provider = ProviderId::new("scanner-http-snapshot");
            let mut invalid_batch = None;
            for (batch, response) in responses {
                if response.value.len() != batch.len() {
                    invalid_batch = Some("RPC returned an unexpected account count".to_string());
                    break;
                }
                let Some(clock_index) = batch.iter().position(|key| *key == CLOCK_SYSVAR_ID) else {
                    invalid_batch = Some("snapshot batch omitted the Clock sysvar key".to_string());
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
                if clock_context.is_some_and(|clock| clock != current_clock) {
                    invalid_batch =
                        Some("Clock sysvar differed between same-slot account batches".to_string());
                    break;
                }
                clock_context = Some(current_clock);

                for (key, account) in batch.into_iter().zip(response.value) {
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
            record_snapshot_provider_latency(url, provider_started_at.elapsed(), true);
            return Ok(SnapshotView::new(clock, entries));
        }
        record_snapshot_provider_latency(url, provider_started_at.elapsed(), false);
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
        return Err(format!("pool {pool} changed while discovering its quote account set; retry on the next WebSocket update").into());
    }
    Ok(())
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
    fn snapshot_errors_redact_rewritten_rpc_urls_and_query_keys() {
        let configured = "https://rpc.example?api_key=super-secret";
        let error = "error sending request for url (https://rpc.example/?api_key=super-secret)";
        let redacted = super::redact_snapshot_error(error, configured);
        assert!(redacted.contains("<redacted-rpc-endpoint>"));
        assert!(!redacted.contains("super-secret"));
        assert!(!redacted.contains("rpc.example"));
    }

    #[test]
    fn snapshot_rpc_failures_distinguish_rate_limit_access_denial_and_transient_errors() {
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
    use super::recovery_anchor_keys;
    use solana_sdk::{pubkey::Pubkey, sysvar::clock::ID as CLOCK_SYSVAR_ID};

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
}
