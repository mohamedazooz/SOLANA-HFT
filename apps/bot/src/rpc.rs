//! HTTP RPC transports: account fetching with provider failover, raw
//! JSON-RPC calls, priority-fee and landing-status sources, keypair loading,
//! and the startup endpoint probes.

use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, ProviderError};
use arb_executor::landing::{LandingStatus, LandingStatusSource, SubmissionRef};
use arb_executor::tip_floor::{TipFloorSnapshot, TipFloorSource};
use arb_executor::{JitoRateLimiter, MAX_JITO_STATUS_BUNDLE_IDS};
use arb_provider::{AccountFetcher, PooledRpcTransport, ProviderRegistry, RpcTransportPolicy};
use arb_tx::{keypair_v1_from_bytes, KeypairV1};
use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, WriteVersion};
use serde_json::{json, Value};
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::clock::parse_clock_payload;
use crate::util::now_ms;

/// bootstrap/recovery/new-account HTTP reads; WebSocket capture remains
/// independent and is never blocked behind an HTTP provider health probe.
pub(crate) struct FailoverRpcFetcher {
    pub(crate) registry: Mutex<ProviderRegistry>,
    pub(crate) provider: ProviderId,
}

impl FailoverRpcFetcher {
    pub(crate) fn new(
        fetchers: Vec<Box<dyn AccountFetcher>>,
        max_failures_before_cooldown: u32,
        cooldown_ms: u64,
    ) -> ArbResult<Self> {
        Ok(Self {
            registry: Mutex::new(ProviderRegistry::with_policy(
                fetchers,
                max_failures_before_cooldown,
                cooldown_ms,
            )?),
            provider: ProviderId::new("http-rpc-failover"),
        })
    }

    fn lock_registry(&self) -> ArbResult<std::sync::MutexGuard<'_, ProviderRegistry>> {
        self.registry.lock().map_err(|_| {
            ArbError::Provider(ProviderError::Transport(
                "HTTP RPC provider registry lock poisoned".into(),
            ))
        })
    }
}

impl AccountFetcher for FailoverRpcFetcher {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }

    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        self.lock_registry()?.fetch_accounts(keys)
    }

    fn fetch_clock(&self) -> ArbResult<ClockContext> {
        self.lock_registry()?.fetch_clock()
    }

    fn fetch_clock_and_accounts(
        &self,
        keys: &[Pubkey],
    ) -> ArbResult<(ClockContext, Vec<AccountSnapshot>)> {
        self.lock_registry()?.fetch_clock_and_accounts(keys)
    }
}

pub(crate) fn provider_transport_error(url: &str, error: impl std::fmt::Display) -> ArbError {
    let raw = error.to_string();
    let redacted = redacted_url(url);
    let mut message = raw.replace(url, &redacted);
    let mut out = String::with_capacity(message.len());
    let mut rest = message.as_str();
    while let Some(start) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after
            .char_indices()
            .find(|(_, c)| c.is_whitespace() || matches!(*c, ',' | ';' | ')' | ']' | '}' | '|'))
            .map(|(i, _)| i)
            .unwrap_or(after.len());
        out.push_str(&redacted_url(&after[..end]));
        rest = &after[end..];
    }
    out.push_str(rest);
    message = out;
    ArbError::Provider(ProviderError::Transport(message))
}

pub(crate) fn rpc_provider_id(url: &str) -> ProviderId {
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let authority = without_query
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(without_query)
        .split('/')
        .next()
        .unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    ProviderId::new(&format!("http:{host}"))
}

pub(crate) struct RpcFetcher {
    pub(crate) rpc: RpcClient,
    pub(crate) provider: ProviderId,
    pub(crate) commitment: CommitmentConfig,
}

impl AccountFetcher for RpcFetcher {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }

    /// Fetches accounts at the configured commitment. Snapshots share the RPC
    /// context slot; write versions are supplied by the caller per fetch
    /// round, because the JSON-RPC account payload carries none.
    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        let (_, snapshots) = self.get_multiple(keys)?;
        Ok(snapshots.into_iter().flatten().collect())
    }

    /// Reads the clock sysvar in its own context call. Callers must fetch the
    /// clock BEFORE accounts so the account context slot is never older than
    /// the head slot used for staleness accounting.
    fn fetch_clock(&self) -> ArbResult<ClockContext> {
        let response = self
            .rpc
            .get_account_with_commitment(&solana_sdk::sysvar::clock::ID, self.commitment)
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;

        let slot = Slot(response.context.slot);
        let account = response.value.ok_or_else(|| {
            ArbError::Decode(DecodeError::Malformed {
                field: "clock sysvar",
                reason: "missing on this cluster".into(),
            })
        })?;
        parse_clock_payload(&account.data, slot)
    }
}

/// Smallest chunk that is still worth splitting on failure: below this a
/// `getMultipleAccounts` error is a provider/transport failure, not a
/// size/compute-limit failure, and shrinking further only wastes retries.
const MIN_ACCOUNTS_PER_BATCH_SPLIT: usize = 10;

/// Merge chunk results into one ordered result list.
///
/// Partial success is representable (`None` per failed key) and far better
/// than the previous all-or-nothing behaviour, where one failing chunk in a
/// 932-key hydration discarded every successful chunk and forced the
/// registry to restart the whole request on the next provider (RUN14 shadow
/// blocker). Only a total failure (no chunk succeeded) propagates an error
/// so the registry failover still engages.
fn merge_chunk_results(
    results: Vec<ArbResult<(Slot, Vec<Option<AccountSnapshot>>)>>,
    chunk_lens: &[usize],
) -> ArbResult<(Slot, Vec<Option<AccountSnapshot>>, usize)> {
    debug_assert_eq!(results.len(), chunk_lens.len());
    let total: usize = chunk_lens.iter().sum();
    let mut latest_slot = Slot(0);
    let mut merged: Vec<Option<AccountSnapshot>> = Vec::with_capacity(total);
    let mut failures = 0usize;
    let mut last_err: Option<ArbError> = None;
    for (result, len) in results.into_iter().zip(chunk_lens.iter()) {
        match result {
            Ok((slot, mut snapshots)) => {
                latest_slot = Slot(latest_slot.0.max(slot.0));
                debug_assert_eq!(snapshots.len(), *len);
                merged.append(&mut snapshots);
            }
            Err(err) => {
                failures += 1;
                warn!(
                    error = %err,
                    keys = len,
                    "getMultipleAccounts chunk failed after adaptive splitting; \
                     marking its keys missing for this round (retried next cycle)"
                );
                merged.extend(std::iter::repeat_with(|| None).take(*len));
                last_err = Some(err);
            }
        }
    }
    if failures > 0 && merged.iter().all(Option::is_none) {
        // Nothing at all succeeded: hand the error back so ProviderRegistry
        // fails over to the next endpoint instead of caching an empty round.
        return Err(last_err.unwrap_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "getMultipleAccounts failed on every chunk".into(),
            ))
        }));
    }
    Ok((latest_slot, merged, failures))
}

impl RpcFetcher {
    fn fetch_chunk_once(
        &self,
        chunk: &[Pubkey],
        received_at_ns: arb_types::UnixTimestampNs,
    ) -> ArbResult<(Slot, Vec<Option<AccountSnapshot>>)> {
        let response = self
            .rpc
            .get_multiple_accounts_with_commitment(chunk, self.commitment)
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;

        let slot = Slot(response.context.slot);
        if response.value.len() != chunk.len() {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "getMultipleAccounts returned {} values for {} requested keys",
                response.value.len(),
                chunk.len()
            ))));
        }
        let snapshots = response
            .value
            .into_iter()
            .zip(chunk.iter())
            .map(|(account, key)| {
                account.map(|account| AccountSnapshot {
                    pubkey: *key,
                    owner: account.owner,
                    data: Arc::from(account.data.as_slice()),
                    slot,
                    write_version: WriteVersion(0),
                    provider: self.provider.clone(),
                    received_at_ns,
                })
            })
            .collect();
        Ok((slot, snapshots))
    }

    /// Fetch one chunk, adaptively halving it on failure. Large-account
    /// responses (bin/tick arrays) routinely exceed provider compute or
    /// decode budgets at 100 keys; a halved retry frequently succeeds where
    /// the registry-level failover previously restarted the entire request.
    fn fetch_chunk_adaptive(
        &self,
        chunk: &[Pubkey],
        received_at_ns: arb_types::UnixTimestampNs,
    ) -> ArbResult<(Slot, Vec<Option<AccountSnapshot>>)> {
        match self.fetch_chunk_once(chunk, received_at_ns) {
            Ok(result) => Ok(result),
            Err(err) => {
                if chunk.len() <= MIN_ACCOUNTS_PER_BATCH_SPLIT {
                    return Err(err);
                }
                warn!(
                    error = %err,
                    keys = chunk.len(),
                    "getMultipleAccounts chunk failed; adaptively halving and retrying"
                );
                let mid = chunk.len() / 2;
                let (left_keys, right_keys) = chunk.split_at(mid);
                // Halves in parallel: sequential halves land seconds (and
                // many slots) apart, defeating same-slot coherence for the
                // whole hydration batch.
                let (left, right) = std::thread::scope(|scope| {
                    let left_handle =
                        scope.spawn(|| self.fetch_chunk_adaptive(left_keys, received_at_ns));
                    let right_handle =
                        scope.spawn(|| self.fetch_chunk_adaptive(right_keys, received_at_ns));
                    let left = left_handle.join().unwrap_or_else(|_| {
                        Err(ArbError::Provider(ProviderError::Transport(
                            "getMultipleAccounts split worker panicked".into(),
                        )))
                    })?;
                    let right = right_handle.join().unwrap_or_else(|_| {
                        Err(ArbError::Provider(ProviderError::Transport(
                            "getMultipleAccounts split worker panicked".into(),
                        )))
                    })?;
                    Ok::<_, ArbError>((left, right))
                })?;
                let (left_slot, left) = left;
                let (right_slot, right) = right;
                let mut merged = left;
                merged.extend(right);
                Ok((Slot(left_slot.0.max(right_slot.0)), merged))
            }
        }
    }

    /// Returns the raw per-key results plus the latest RPC context slot,
    /// chunked at Solana's 100-account `getMultipleAccounts` limit with bounded
    /// parallel batches on large cold-start hydrations. A chunk that still
    /// fails after adaptive splitting yields `None` for its keys (partial
    /// progress) unless every chunk failed, in which case the error
    /// propagates for registry failover.
    fn get_multiple(&self, keys: &[Pubkey]) -> ArbResult<(Slot, Vec<Option<AccountSnapshot>>)> {
        // 50 (not Solana's 100 max): 100-key responses of large bin/tick
        // arrays intermittently exceed provider decode/compute budgets and
        // fall into adaptive splitting; 50-key chunks succeed outright far
        // more often and still parallelize across the wave below.
        const MAX_ACCOUNTS_PER_BATCH: usize = 50;
        // Issue up to 16 chunks in one parallel wave. Sequential waves of
        // 4 guaranteed different RPC context slots per wave (seconds
        // apart), which made same-slot (`MAX_SLOT_SKEW=0`) bundles
        // impossible for >100-key hydrations; one concurrent wave lands
        // every chunk inside (usually) the same slot window, and is also
        // strictly faster. The provider registry still failovers whole
        // requests on total failure.
        const MAX_PARALLEL_BATCHES: usize = 16;
        if keys.is_empty() {
            return Ok((Slot(0), Vec::new()));
        }
        let received_at_ns = arb_types::now_unix_ns();

        if keys.len() <= MAX_ACCOUNTS_PER_BATCH {
            return self.fetch_chunk_adaptive(keys, received_at_ns);
        }

        let chunks: Vec<&[Pubkey]> = keys.chunks(MAX_ACCOUNTS_PER_BATCH).collect();
        let chunk_lens: Vec<usize> = chunks.iter().map(|chunk| chunk.len()).collect();
        let mut results: Vec<ArbResult<(Slot, Vec<Option<AccountSnapshot>>)>> =
            Vec::with_capacity(chunks.len());
        for wave in chunks.chunks(MAX_PARALLEL_BATCHES) {
            let wave_results: Vec<ArbResult<(Slot, Vec<Option<AccountSnapshot>>)>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = wave
                        .iter()
                        .map(|chunk| {
                            scope.spawn(|| self.fetch_chunk_adaptive(chunk, received_at_ns))
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle.join().unwrap_or_else(|_| {
                                Err(ArbError::Provider(ProviderError::Transport(
                                    "getMultipleAccounts worker panicked".into(),
                                )))
                            })
                        })
                        .collect()
                });
            results.extend(wave_results);
        }
        let (latest_slot, snapshots, failures) = merge_chunk_results(results, &chunk_lens)?;
        if failures > 0 {
            warn!(
                failed_chunks = failures,
                total_chunks = chunk_lens.len(),
                requested = keys.len(),
                present = snapshots.iter().filter(|s| s.is_some()).count(),
                "partial getMultipleAccounts hydration: failed chunks left missing for next round"
            );
        }
        Ok((latest_slot, snapshots))
    }
}

/// Landing status over direct RPC signatures and Jito bundle ids.
pub(crate) struct RpcLandingStatusSource {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) bundle_engine_url: Option<String>,
    pub(crate) rate_limiter: JitoRateLimiter,
}

impl RpcLandingStatusSource {
    pub(crate) fn new(
        transport: Arc<PooledRpcTransport>,
        bundle_engine_url: Option<String>,
    ) -> Self {
        Self {
            transport,
            bundle_engine_url,
            rate_limiter: JitoRateLimiter::block_engine_default(),
        }
    }
}

impl LandingStatusSource for RpcLandingStatusSource {
    fn status(&self, submission: SubmissionRef<'_>) -> ArbResult<LandingStatus> {
        match submission {
            SubmissionRef::Signature(signature) => signature_status(&self.transport, signature),
            SubmissionRef::Bundle(bundle_id) => self.bundle_status(bundle_id),
        }
    }
}

impl RpcLandingStatusSource {
    /// Maps a Jito bundle status to a landing state. Finality for PnL is
    /// always tracked through the bundle's transaction signature; this
    /// mapping only reports what the block-engine endpoint actually asserts.
    fn bundle_status(&self, bundle_id: &str) -> ArbResult<LandingStatus> {
        let url = self.bundle_engine_url.as_deref().ok_or_else(|| {
            ArbError::Executor("Jito bundle status endpoint is not configured".into())
        })?;
        self.rate_limiter.acquire(url)?;
        // Query `getInflightBundleStatuses` first (covers recent <5m bundles in
        // a single request); only fall back to `getBundleStatuses` when the
        // bundle has aged out ("Invalid") or inflight lookup fails.
        match self
            .transport
            .call_url(url, "getInflightBundleStatuses", json!([[bundle_id]]))
        {
            Ok(inflight) => {
                if let Some(entry) = inflight
                    .get("value")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first())
                {
                    match entry.get("status").and_then(Value::as_str) {
                        Some("Failed") => return Ok(LandingStatus::Failed),
                        Some("Pending") | Some("Landed") => return Ok(LandingStatus::Pending),
                        _ => {}
                    }
                }
            }
            Err(err) => {
                if err.is_rate_limited() {
                    self.rate_limiter.record_rate_limited(url);
                    return Err(err);
                }
            }
        }
        self.rate_limiter.acquire(url)?;
        let result = self
            .transport
            .call_url(url, "getBundleStatuses", json!([[bundle_id]]))
            .inspect_err(|err| {
                if err.is_rate_limited() {
                    self.rate_limiter.record_rate_limited(url);
                }
            })?;
        let Some(entry) = result
            .get("value")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
        else {
            return Ok(LandingStatus::NotFound);
        };
        if entry.is_null() {
            return Ok(LandingStatus::NotFound);
        }
        if entry.get("err").is_some_and(|err| !err.is_null()) {
            return Ok(LandingStatus::Failed);
        }
        Ok(LandingStatus::Pending)
    }

    pub(crate) fn bundle_signatures_batch(
        &self,
        bundle_ids: &[&str],
    ) -> ArbResult<Vec<Option<Vec<String>>>> {
        if bundle_ids.is_empty() {
            return Ok(Vec::new());
        }
        let url = self.bundle_engine_url.as_deref().ok_or_else(|| {
            ArbError::Executor("Jito bundle status endpoint is not configured".into())
        })?;
        let mut all_signatures = Vec::with_capacity(bundle_ids.len());
        for chunk in bundle_ids.chunks(MAX_JITO_STATUS_BUNDLE_IDS) {
            self.rate_limiter.acquire(url)?;
            let result = self
                .transport
                .call_url(url, "getBundleStatuses", json!([chunk]))
                .inspect_err(|err| {
                    if err.is_rate_limited() {
                        self.rate_limiter.record_rate_limited(url);
                    }
                })?;
            let entries = result.get("value").and_then(Value::as_array);
            for idx in 0..chunk.len() {
                let Some(entry) = entries.and_then(|items| items.get(idx)) else {
                    all_signatures.push(None);
                    continue;
                };
                if entry.is_null() || entry.get("err").is_some_and(|err| !err.is_null()) {
                    all_signatures.push(None);
                    continue;
                }
                let Some(items) = entry.get("transactions").and_then(Value::as_array) else {
                    all_signatures.push(None);
                    continue;
                };
                let signatures = items
                    .iter()
                    .map(|item| {
                        item.as_str().map(str::to_owned).ok_or_else(|| {
                            ArbError::Executor(
                                "Jito returned a non-string bundle transaction signature".into(),
                            )
                        })
                    })
                    .collect::<ArbResult<Vec<_>>>()?;
                if signatures.is_empty() {
                    all_signatures.push(None);
                } else {
                    all_signatures.push(Some(signatures));
                }
            }
        }
        Ok(all_signatures)
    }

    #[allow(dead_code)]
    pub(crate) fn bundle_signatures(&self, bundle_id: &str) -> ArbResult<Option<Vec<String>>> {
        Ok(self
            .bundle_signatures_batch(&[bundle_id])?
            .into_iter()
            .next()
            .flatten())
    }
}

fn signature_status(transport: &PooledRpcTransport, signature: &str) -> ArbResult<LandingStatus> {
    let result = transport.call_with_failover(
        "getSignatureStatuses",
        json!([[signature], {"searchTransactionHistory": true, "commitment": "finalized"}]),
    )?;
    let Some(entry) = result
        .get("value")
        .and_then(|value| value.as_array())
        .and_then(|entries| entries.first())
    else {
        return Ok(LandingStatus::NotFound);
    };
    if entry.is_null() {
        return Ok(LandingStatus::NotFound);
    }
    let confirmation = entry.get("confirmationStatus").and_then(|s| s.as_str());
    let has_error = entry.get("err").is_some_and(|err| !err.is_null());
    if confirmation == Some("finalized") && has_error {
        return Ok(LandingStatus::Failed);
    }
    match confirmation {
        Some("finalized") => Ok(LandingStatus::Landed),
        // Confirmed is not final: wait for finalized before closing the journal.
        Some("confirmed") | Some("processed") => Ok(LandingStatus::Pending),
        _ => Ok(LandingStatus::Pending),
    }
}

pub(crate) fn fetch_jito_tip_accounts(
    transport: &PooledRpcTransport,
    block_engine_url: &str,
) -> ArbResult<Vec<String>> {
    let result = transport.call_url(block_engine_url, "getTipAccounts", json!([]))?;
    let arr = result.as_array().ok_or_else(|| {
        ArbError::Executor("Jito getTipAccounts result is not an array".to_string())
    })?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| ArbError::Executor("Jito tip account is not a string".into()))
        })
        .collect()
}

pub(crate) fn new_rpc_with_commitment(
    url: &str,
    commitment: CommitmentConfig,
    timeout: Duration,
) -> RpcClient {
    RpcClient::new_with_timeout_and_commitment(url.to_string(), timeout, commitment)
}

/// Loads a signing keypair from a JSON file (solana-keygen format: a JSON
/// array of 64 bytes) as a v1-line `KeypairV1`.
pub(crate) fn load_keypair(path: &str) -> ArbResult<KeypairV1> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "keypair_path",
            reason: format!("failed to read keypair file: {e}"),
        })
    })?;
    parse_keypair_material(&raw, "keypair_path")
}

/// Loads a signing keypair directly from an environment variable without disk storage (S4).
pub(crate) fn load_keypair_from_env(env_var: &str) -> ArbResult<KeypairV1> {
    let raw = std::env::var(env_var).map_err(|_| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "signer_keypair_env",
            reason: format!("environment variable {env_var} is not set"),
        })
    })?;
    parse_keypair_material(&raw, "signer_keypair_env")
}

fn parse_keypair_material(raw: &str, field: &'static str) -> ArbResult<KeypairV1> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        let bytes: Vec<u8> = serde_json::from_str(trimmed).map_err(|e| {
            ArbError::Config(ConfigError::InvalidValue {
                field,
                reason: format!("keypair material is not a JSON byte array: {e}"),
            })
        })?;
        return keypair_v1_from_bytes(&bytes);
    }
    let decoded = solana_sdk::bs58::decode(trimmed).into_vec().map_err(|e| {
        ArbError::Config(ConfigError::InvalidValue {
            field,
            reason: format!("keypair material is neither JSON bytes nor base58: {e}"),
        })
    })?;
    keypair_v1_from_bytes(&decoded)
}

/// Strips any query string (which may carry provider API keys) before logging.
pub(crate) fn redacted_url(url: &str) -> String {
    arb_provider::probe::redact_url(url)
}

/// Primary HTTP endpoint plus ordered, de-duplicated failovers from config.
pub(crate) fn rpc_pool(config: &arb_config::Config) -> ArbResult<Vec<String>> {
    let primary = config.rpc_http_url.clone().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "rpc_http_url",
            reason: "required: the engine needs an RPC endpoint".into(),
        })
    })?;
    let mut urls = vec![primary];
    for url in &config.rpc_http_fallback_urls {
        if !urls.contains(url) {
            urls.push(url.clone());
        }
    }
    Ok(urls)
}

/// `RPC_PROBE_TIMEOUT_MS` (default 10s, clamped to 0.5-30s) bounds each
/// `--probe-rpc` request; slow links need more than the startup budget.
pub(crate) fn probe_timeout_from_env() -> Duration {
    let ms = std::env::var("RPC_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(10_000)
        .clamp(500, 30_000);
    Duration::from_millis(ms)
}

/// Read-only check over the configured HTTP pool: confirms each endpoint
/// answers `getEpochInfo` and reports the cluster clock it observed, so a
/// stalled or stale node is visible before it is trusted for quotes. Failures
/// are warnings, not fatal errors: the provider registry already fails over per
/// fetch, and offline/simulate-only mode must remain usable.
pub(crate) fn probe_rpc_endpoints(urls: &[String], timeout: Duration) {
    for (index, url) in urls.iter().enumerate() {
        let started = Instant::now();
        match arb_provider::probe::RpcProbe::new(url.clone())
            .with_timeout(timeout)
            .epoch_info()
        {
            Ok(info) => info!(
                provider = index + 1,
                endpoint = %redacted_url(url),
                slot = info.absolute_slot,
                block_height = info.block_height,
                epoch = info.epoch,
                slot_index = info.slot_index,
                slots_in_epoch = info.slots_in_epoch,
                slots_remaining = info.slots_remaining(),
                epoch_progress_bps = info.epoch_progress_bps(),
                latency_ms = started.elapsed().as_millis() as u64,
                "RPC endpoint healthy (getEpochInfo)"
            ),
            Err(error) => warn!(
                provider = index + 1,
                endpoint = %redacted_url(url),
                latency_ms = started.elapsed().as_millis() as u64,
                error = %error,
                "RPC endpoint probe failed; continuing with the failover pool"
            ),
        }
    }
}

pub(crate) fn build_pooled_transport(
    urls: Vec<String>,
    config: &arb_config::RuntimeConfig,
) -> ArbResult<Arc<PooledRpcTransport>> {
    // Proactive per-provider/per-method quota management: verified providers
    // use their documented rates; unknown hosts use the conservative
    // assumption policy (unknown is never unlimited).
    let quota = arb_provider::quota::QuotaManager::for_endpoints(&urls);
    Ok(Arc::new(PooledRpcTransport::new_quota_managed(
        urls,
        RpcTransportPolicy {
            request_timeout: Duration::from_millis(config.rpc_request_timeout_ms),
            max_failures_before_cooldown: config.rpc_max_failures_before_cooldown,
            cooldown: Duration::from_millis(config.rpc_cooldown_ms),
        },
        quota,
    )?))
}

pub(crate) fn new_rpc(url: &str, timeout: Duration) -> RpcClient {
    RpcClient::new_with_timeout_and_commitment(
        url.to_string(),
        timeout,
        CommitmentConfig::processed(),
    )
}

const JITO_TIP_FLOOR_URL: &str = "https://bundles.jito.wtf/api/v1/bundles/tip_floor";
const JITO_TIP_FLOOR_REFRESH_MS: u64 = 10_000;

/// Cached HTTP poller for Jito's live tip-floor API.
///
/// The API publishes landed-tip percentiles (p50/p75/p95) plus an EMA of the
/// p50. Every value is retained in a [`TipFloorSnapshot`] so the executor can
/// use p75 as its competitive baseline, p95 only when configured, and never
/// mistake the quiet-window p50 (= the 1,000-lamport protocol minimum) for a
/// clearing price. Failures cache `None` for the refresh window so
/// offline/shadow runs never block.
pub(crate) struct JitoTipFloorSource {
    agent: ureq::Agent,
    url: String,
    refresh_ms: u64,
    cache: Mutex<Option<(u64, Option<TipFloorSnapshot>)>>,
}

impl JitoTipFloorSource {
    pub(crate) fn new() -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(1_500)))
            .build()
            .into();
        Self {
            agent,
            url: JITO_TIP_FLOOR_URL.to_string(),
            refresh_ms: JITO_TIP_FLOOR_REFRESH_MS,
            cache: Mutex::new(None),
        }
    }
}

impl TipFloorSource for JitoTipFloorSource {
    fn tip_floor_lamports(&self) -> ArbResult<Option<u64>> {
        Ok(self
            .tip_floor_snapshot()?
            .map(|snapshot| snapshot.p75_lamports.max(snapshot.p50_lamports)))
    }

    fn tip_floor_snapshot(&self) -> ArbResult<Option<TipFloorSnapshot>> {
        let now = now_ms();
        if let Ok(guard) = self.cache.lock() {
            if let Some((fetched_at_ms, cached)) = *guard {
                if now.saturating_sub(fetched_at_ms) < self.refresh_ms {
                    return Ok(cached);
                }
            }
        }
        let fetched = match self.agent.get(&self.url).call() {
            Ok(resp) => match resp.into_body().read_json::<Value>() {
                Ok(body) => body
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|entry| {
                        let read = |key: &str| entry.get(key).and_then(parse_sol_value_to_lamports);
                        let p50 = read("landed_tips_50th_percentile");
                        let p75 = read("landed_tips_75th_percentile");
                        // Jito does not currently publish a 90th percentile;
                        // read it if present, else selection falls back to p75.
                        let p90 = read("landed_tips_90th_percentile");
                        let p95 = read("landed_tips_95th_percentile");
                        // Any one published percentile keeps the snapshot usable.
                        if p50.is_none() && p75.is_none() && p95.is_none() {
                            return None;
                        }
                        Some(TipFloorSnapshot {
                            p50_lamports: p50.unwrap_or(0),
                            p75_lamports: p75.or(p50).unwrap_or(0),
                            p90_lamports: p90.unwrap_or(0),
                            p95_lamports: p95.or(p75).or(p50).unwrap_or(0),
                            ema_p50_lamports: read("ema_landed_tips_50th_percentile")
                                .or(p50)
                                .unwrap_or(0),
                            fetched_at_ms: now,
                            ttl_ms: self.refresh_ms,
                            leader_available: None,
                        })
                    }),
                Err(err) => {
                    warn!(error = %err, "failed to parse Jito tip_floor JSON");
                    None
                }
            },
            Err(err) => {
                warn!(error = %err, "Jito tip_floor poll failed; using profit-share tip only");
                None
            }
        };
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some((now, fetched));
        }
        Ok(fetched)
    }
}

/// Converts a JSON SOL decimal/scientific number (e.g. `1.73e-6` or `0.0001`)
/// to integer lamports (`SOL * 10^9`) using pure integer arithmetic.
fn parse_sol_value_to_lamports(value: &Value) -> Option<u64> {
    let raw = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => return None,
    };
    if raw.is_empty() || raw.starts_with('-') {
        return None;
    }
    let (mantissa_str, exp_part) = match raw.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (raw.as_str(), 0),
    };
    let (int_part, frac_part) = match mantissa_str.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa_str, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    let digits_str = format!("{int_part}{frac_part}");
    if !digits_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mantissa: u128 = digits_str.parse().ok()?;
    let scale_exp = 9i32 + exp_part - i32::try_from(frac_part.len()).ok()?;
    let lamports = if scale_exp >= 0 {
        let pow = 10u128.checked_pow(u32::try_from(scale_exp).ok()?)?;
        mantissa.checked_mul(pow)?
    } else {
        let pow = 10u128.checked_pow(u32::try_from(-scale_exp).ok()?)?;
        mantissa / pow
    };
    u64::try_from(lamports).ok()
}

#[cfg(test)]
mod rpc_provider_tests {
    use super::*;

    #[test]
    fn provider_ids_never_include_query_or_userinfo_credentials() {
        for url in [
            "https://rpc.example/path?api-key=secret",
            "https://rpc.example?api-key=secret",
            "https://user:password@rpc.example/path",
        ] {
            let id = rpc_provider_id(url);
            assert_eq!(id.to_string(), "http:rpc.example");
            assert!(!id.to_string().contains("secret"));
            assert!(!id.to_string().contains("password"));
        }
    }

    #[test]
    fn merge_chunk_results_keeps_partial_progress_and_fails_only_on_total_failure() {
        // RUN14 shadow blocker regression: one failing chunk in a large
        // hydration must not discard successful chunks.
        let key = Pubkey::new_unique();
        let snap = arb_provider::snapshot_from_parts(
            key,
            Pubkey::default(),
            vec![1u8],
            42,
            1,
            ProviderId::new("http:test"),
        );
        let results = vec![
            Ok((Slot(42), vec![Some(snap.clone()), None])),
            Err(ArbError::Provider(ProviderError::Transport(
                "chunk down".into(),
            ))),
            Ok((Slot(43), vec![Some(snap.clone())])),
        ];
        let (slot, merged, failures) = merge_chunk_results(results, &[2, 3, 1]).expect("partial");
        assert_eq!(slot, Slot(43));
        assert_eq!(failures, 1);
        assert_eq!(merged.len(), 6);
        assert!(merged[0].is_some());
        assert!(merged[1].is_none());
        assert!(
            merged[2..5].iter().all(Option::is_none),
            "failed chunk keys missing"
        );
        assert!(merged[5].is_some());

        // Total failure propagates so registry failover engages.
        let err = merge_chunk_results(
            vec![
                Err(ArbError::Provider(ProviderError::Transport("a".into()))),
                Err(ArbError::Provider(ProviderError::Transport("b".into()))),
            ],
            &[2, 2],
        )
        .expect_err("total failure must propagate");
        assert!(err.to_string().contains("b"), "last error wins: {err}");

        // All-success path is unchanged.
        let (slot, merged, failures) =
            merge_chunk_results(vec![Ok((Slot(7), vec![Some(snap)]))], &[1]).expect("ok");
        assert_eq!((slot, failures), (Slot(7), 0));
        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn live_configuration_without_an_rpc_endpoint_fails_closed() {
        // A live-armed configuration (production + live submit + env signer)
        // that somehow lost its RPC endpoint must never bootstrap: the pool
        // constructor is the last fail-closed barrier before any submission
        // path can exist.
        let cfg = arb_config::Config {
            app_mode: arb_config::AppMode::Production,
            enable_live_submit: true,
            signer_backend: arb_config::SignerBackend::EnvKeypair,
            rpc_http_url: None,
            ..arb_config::Config::default()
        };
        let err = rpc_pool(&cfg).expect_err("missing RPC must fail closed");
        assert!(format!("{err}").contains("rpc_http_url"));

        let with_primary = arb_config::Config {
            rpc_http_url: Some("https://rpc.primary.example".into()),
            ..cfg
        };
        let pool = rpc_pool(&with_primary).expect("primary endpoint builds the pool");
        assert_eq!(pool, vec!["https://rpc.primary.example".to_string()]);
    }
}
