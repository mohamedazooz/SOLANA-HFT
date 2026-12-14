//! HTTP RPC transports: account fetching with provider failover, raw
//! JSON-RPC calls, priority-fee and landing-status sources, keypair loading,
//! and the startup endpoint probes.

use arb_errors::{ArbError, ArbResult, ConfigError, DecodeError, ProviderError};
use arb_executor::landing::{LandingStatus, LandingStatusSource, SubmissionRef};
use arb_executor::priority_fee::PriorityFeeSource;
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
    let message = error.to_string().replace(url, &redacted_url(url));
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

impl RpcFetcher {
    /// Returns the raw per-key results plus the latest RPC context slot,
    /// chunked at Solana's 100-account `getMultipleAccounts` limit.
    fn get_multiple(&self, keys: &[Pubkey]) -> ArbResult<(Slot, Vec<Option<AccountSnapshot>>)> {
        const MAX_ACCOUNTS_PER_BATCH: usize = 100;
        if keys.is_empty() {
            return Ok((Slot(0), Vec::new()));
        }
        let mut latest_slot = Slot(0);
        let mut all_snapshots = Vec::with_capacity(keys.len());
        let received_at_ns = arb_types::now_unix_ns();
        for chunk in keys.chunks(MAX_ACCOUNTS_PER_BATCH) {
            let response = self
                .rpc
                .get_multiple_accounts_with_commitment(chunk, self.commitment)
                .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;

            let slot = Slot(response.context.slot);
            latest_slot = Slot(latest_slot.0.max(slot.0));
            if response.value.len() != chunk.len() {
                return Err(ArbError::Provider(ProviderError::Transport(format!(
                    "getMultipleAccounts returned {} values for {} requested keys",
                    response.value.len(),
                    chunk.len()
                ))));
            }
            for (account, key) in response.value.into_iter().zip(chunk.iter()) {
                all_snapshots.push(account.map(|account| AccountSnapshot {
                    pubkey: *key,
                    owner: account.owner,
                    data: Arc::from(account.data.as_slice()),
                    slot,
                    write_version: WriteVersion(0),
                    provider: self.provider.clone(),
                    received_at_ns,
                }));
            }
        }
        Ok((latest_slot, all_snapshots))
    }
}

/// Live priority-fee source: `getRecentPrioritizationFees` returns
/// micro-lamports per compute unit. The engine converts the percentile to a
/// v1 total and caps it. Samples are cached for `refresh_ms` so a busy
/// WebSocket loop does not issue one RPC per account update.
pub(crate) struct RpcPriorityFeeSource {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) refresh_ms: u64,
    pub(crate) cache: std::sync::Mutex<Option<PriorityFeeCache>>,
}

/// Cached samples plus the exact account set they were sampled for. Fee
/// markets are per-account, so a cache entry is only valid for the same
/// writable set; otherwise a hot pool pair would silently reuse another
/// pair's fee distribution.
pub(crate) struct PriorityFeeCache {
    accounts: Vec<Pubkey>,
    fetched_at_ms: u64,
    samples: Vec<u64>,
}

impl PriorityFeeSource for RpcPriorityFeeSource {
    fn recent_priority_fees(&self, writable_accounts: &[Pubkey]) -> ArbResult<Vec<u64>> {
        let now = now_ms();
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.as_ref() {
                if cached.accounts == writable_accounts
                    && now.saturating_sub(cached.fetched_at_ms) < self.refresh_ms
                {
                    return Ok(cached.samples.clone());
                }
            }
        }

        let accounts: Vec<String> = writable_accounts.iter().map(ToString::to_string).collect();
        let result = self
            .transport
            .call_with_failover("getRecentPrioritizationFees", json!([accounts]))?;
        let samples = result.as_array().ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "getRecentPrioritizationFees: result is not an array".to_string(),
            ))
        })?;
        let samples: Vec<u64> = samples
            .iter()
            .filter_map(|entry| entry.get("prioritizationFee").and_then(|fee| fee.as_u64()))
            .collect();
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(PriorityFeeCache {
                accounts: writable_accounts.to_vec(),
                fetched_at_ms: now,
                samples: samples.clone(),
            });
        }
        Ok(samples)
    }
}

/// Landing status over direct RPC signatures and Jito bundle ids.
pub(crate) struct RpcLandingStatusSource {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) bundle_engine_url: Option<String>,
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
        // Check inflight bundle status first for recent (<5m) dispatches (Plan §2.1 / §10.1),
        // then finalized bundle status.
        if let Ok(inflight) =
            self.transport
                .call_url(url, "getInflightBundleStatuses", json!([[bundle_id]]))
        {
            if let Some(entry) = inflight
                .get("value")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
            {
                if entry.get("status").and_then(Value::as_str) == Some("Failed") {
                    return Ok(LandingStatus::Failed);
                }
            }
        }
        let result = self
            .transport
            .call_url(url, "getBundleStatuses", json!([[bundle_id]]))?;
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

    pub(crate) fn bundle_signatures(&self, bundle_id: &str) -> ArbResult<Option<Vec<String>>> {
        let url = self.bundle_engine_url.as_deref().ok_or_else(|| {
            ArbError::Executor("Jito bundle status endpoint is not configured".into())
        })?;
        let result = self
            .transport
            .call_url(url, "getBundleStatuses", json!([[bundle_id]]))?;
        let Some(entry) = result
            .get("value")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
        else {
            return Ok(None);
        };
        if entry.is_null() || entry.get("err").is_some_and(|err| !err.is_null()) {
            return Ok(None);
        }
        let Some(items) = entry.get("transactions").and_then(Value::as_array) else {
            return Ok(None);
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
            return Ok(None);
        }
        Ok(Some(signatures))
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
    Ok(Arc::new(PooledRpcTransport::new(
        urls,
        RpcTransportPolicy {
            request_timeout: Duration::from_millis(config.rpc_request_timeout_ms),
            max_failures_before_cooldown: config.rpc_max_failures_before_cooldown,
            cooldown: Duration::from_millis(config.rpc_cooldown_ms),
        },
    )?))
}

pub(crate) fn new_rpc(url: &str, timeout: Duration) -> RpcClient {
    RpcClient::new_with_timeout_and_commitment(
        url.to_string(),
        timeout,
        CommitmentConfig::confirmed(),
    )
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
