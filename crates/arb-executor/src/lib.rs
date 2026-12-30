#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Simulation-first executor (docs/05, docs/07, docs/09).
//!
//! Every plan passes, in order: landing-window safety, the deterministic risk
//! gate, off-chain simulation (CU accounting), and only then — when the
//! execution policy explicitly allows it — live submission. Everything else
//! ends in a typed, observable outcome; nothing is silently dropped or
//! re-sent.

use arb_config::AppMode;
use arb_errors::{ArbError, ArbResult, SimulationError};
pub use arb_strategy::risk::AdmittedExecution;
use arb_strategy::risk::{KillSwitch, RiskGate};
use arb_strategy::ArbPlan;
use arb_tx::{ComposedFlashArb, SealedV1, TX_V1_VERSION_BYTE};
use arb_types::SnapshotView;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::json;
use solana_sdk::signature::Signature;

/// One simulation result as reported by the transport layer.
#[derive(Debug, Clone)]
pub struct SimulationReport {
    /// Compute units consumed by the simulated transaction, when reported by the transport.
    pub units_consumed: u64,
    /// Program logs emitted by the simulated transaction.
    pub logs: Vec<String>,
}

/// Transport-level simulation (RPC `simulateTransaction` on the unsigned v1
/// wire envelope with `sigVerify: false`, or a replay harness).
pub trait Simulator: Send + Sync {
    /// Simulates the sealed v1 transaction and returns its [`SimulationReport`].
    fn simulate(&self, sealed: &SealedV1) -> ArbResult<SimulationReport>;
}

/// Transport-level signed submission. Implementations own the signing
/// material; this trait receives only the sealed v1 message and returns the
/// signature of the submitted transaction.
pub trait Submitter: Send + Sync {
    /// Serializes and signs the sealed v1 envelope, returning the base64
    /// wire form used by both RPC submission and bundle dispatch. The
    /// required `AdmittedExecution` proves the risk gate admitted this exact
    /// message; only [`RiskGate`] can construct one.
    fn signed_wire(&self, _admitted: &AdmittedExecution, sealed: &SealedV1) -> ArbResult<String>;
    /// Submits the sealed v1 transaction and returns its signature.
    fn submit(&self, admitted: &AdmittedExecution, sealed: &SealedV1) -> ArbResult<Signature>;
    /// Sends the exact already-signed wire bytes that were journaled. The
    /// default preserves compatibility for deterministic test submitters.
    fn submit_signed_wire(
        &self,
        admitted: &AdmittedExecution,
        sealed: &SealedV1,
        wire_b64: &str,
    ) -> ArbResult<Signature> {
        let _ = (admitted, sealed, wire_b64);
        self.submit(admitted, sealed)
    }
    /// Extracts the first transaction signature from the exact signed V1 wire
    /// bytes. This allows durable bundle correlation before dispatch returns.
    fn signature_from_wire(&self, sealed: &SealedV1, wire_b64: &str) -> ArbResult<Signature> {
        let wire = BASE64
            .decode(wire_b64)
            .map_err(|e| ArbError::Executor(format!("signed V1 wire base64 decode failed: {e}")))?;
        if wire.len() != sealed.size_bytes {
            return Err(ArbError::Executor(format!(
                "signed V1 wire size mismatch: expected {}, received {}",
                sealed.size_bytes,
                wire.len()
            )));
        }
        let signature_bytes = usize::from(sealed.num_signatures)
            .checked_mul(64)
            .ok_or_else(|| ArbError::Executor("V1 signature byte count overflow".into()))?;
        if sealed.num_signatures == 0 || wire.len() < signature_bytes {
            return Err(ArbError::Executor(
                "signed V1 wire is missing signature tail".into(),
            ));
        }
        let start = wire.len() - signature_bytes;
        let first: [u8; 64] = wire
            .get(start..start + 64)
            .ok_or_else(|| ArbError::Executor("signed V1 first signature missing".into()))?
            .try_into()
            .map_err(|_| ArbError::Executor("signed V1 signature has invalid length".into()))?;
        Ok(Signature::from(first))
    }
}

/// Durable intent hook invoked after signing but before any network dispatch.
/// Implementations must synchronously persist the signature or reject submission.
pub trait SubmissionIntentSink: Send + Sync {
    /// Persistently records the intent for `signature` after signing and before any network dispatch; returning an error rejects the submission.
    fn before_dispatch(&self, signature: &str) -> ArbResult<()>;
    /// Records that the bundle carrying `signature` was dispatched as `bundle_id`, after dispatch returns that bundle id.
    fn after_bundle_dispatch(&self, signature: &str, bundle_id: &str) -> ArbResult<()>;
}

/// Maximum number of transactions Jito accepts atomically inside one bundle.
pub const MAX_JITO_BUNDLE_TXS: usize = 5;

/// Decoded bundle status entry from Jito `getBundleStatuses` / `getInflightBundleStatuses`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitoBundleStatus {
    /// Jito bundle id reported by the status source.
    pub bundle_id: String,
    /// Confirmation status reported for the bundle (for example `processed`, `confirmed`, or `finalized`), when present.
    pub confirmation_status: Option<String>,
    /// Slot reported for the bundle (`slot` or `landed_slot`), when present.
    pub slot: Option<u64>,
    /// Bundle error reported by Jito, when the status entry carries a non-null `err`.
    pub err: Option<serde_json::Value>,
    /// Transaction signatures included in the bundle, as reported by the status source.
    pub transactions: Vec<String>,
}

/// Classification of a Jito bundle dispatch failure used to decide whether
/// a distinct tip-free RPC fallback signature may be submitted safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitoDispatchFailureKind {
    /// Rejected deterministically before bundle acceptance (local rate
    /// limiter, missing/invalid BAM DBI config, invalid wire/bundle shape,
    /// HTTP 4xx/429, or explicit JSON-RPC error response). Safe to submit
    /// the tip-free fallback envelope.
    DeterministicPreAccept,
    /// Ambiguous transport, timeout, 5xx, or decode failure after dispatch may
    /// have reached the Block Engine. Must fail closed without submitting a
    /// second signature.
    AmbiguousInflight,
}

/// Classifies a Jito bundle dispatch error as a deterministic pre-acceptance
/// rejection or an ambiguous inflight failure. Unrecognized errors fail closed
/// as [`JitoDispatchFailureKind::AmbiguousInflight`].
pub fn classify_jito_dispatch_error(err: &ArbError) -> JitoDispatchFailureKind {
    let ArbError::Executor(msg) = err else {
        return JitoDispatchFailureKind::AmbiguousInflight;
    };
    if msg.starts_with("Jito rate limit active")
        || msg.contains("requires BAM DBI")
        || msg.contains("Jito dispatch accepts Solana Transaction v1 envelopes only")
        || msg.contains("exceeds the 4096-byte limit")
        || msg.contains("Jito bundle must contain at least 1 transaction")
        || msg.contains("exceeding max ")
        || msg.contains("signed transaction is not valid base64")
        || msg.contains("Jito sendBundle RPC error:")
        || msg.contains("Jito sendBundle HTTP status 4")
    {
        JitoDispatchFailureKind::DeterministicPreAccept
    } else {
        JitoDispatchFailureKind::AmbiguousInflight
    }
}

/// Transport-level Jito bundle dispatch. Receives the already-signed base64
/// v1 envelope and submits it as a single-transaction bundle; the returned
/// string is the bundle id (`received` does not imply `landed`; status must
/// be polled via `getBundleStatuses`).
pub trait BundleDispatcher: Send + Sync {
    /// Dispatches the already-signed base64 v1 transaction as a Jito bundle and returns its bundle id.
    fn dispatch(&self, tx_b64: &str) -> ArbResult<String>;

    /// Classifies a failure returned by [`Self::dispatch`] as either a
    /// deterministic pre-acceptance rejection or an ambiguous inflight failure.
    fn classify_error(&self, err: &ArbError) -> JitoDispatchFailureKind {
        classify_jito_dispatch_error(err)
    }
}

/// Maximum bundle IDs accepted by Jito `getBundleStatuses` / `getInflightBundleStatuses`.
pub const MAX_JITO_STATUS_BUNDLE_IDS: usize = 5;

/// Default minimum interval between Jito Block Engine requests per region/URL
/// (Jito's default limit is 1 request/second/IP/region).
const DEFAULT_JITO_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Cooldown applied to a Jito endpoint after an HTTP 429 response.
const DEFAULT_JITO_429_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(2);

/// Shared per-endpoint rate limiter and 429 cooldown tracker for Jito
/// Block Engine requests (`sendBundle`, `getBundleStatuses`, `getInflightBundleStatuses`).
#[derive(Debug)]
pub struct JitoRateLimiter {
    min_interval: std::time::Duration,
    cooldown_on_429: std::time::Duration,
    skip_loopback: bool,
    next_allowed_at: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl JitoRateLimiter {
    /// Creates a rate limiter with the given minimum request interval and 429 cooldown; loopback endpoints are not skipped.
    pub fn new(min_interval: std::time::Duration, cooldown_on_429: std::time::Duration) -> Self {
        Self {
            min_interval,
            cooldown_on_429,
            skip_loopback: false,
            next_allowed_at: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Creates a rate limiter with the Jito Block Engine defaults: 1s minimum interval, 2s cooldown on HTTP 429, and loopback endpoints skipped.
    pub fn block_engine_default() -> Self {
        Self {
            min_interval: DEFAULT_JITO_MIN_INTERVAL,
            cooldown_on_429: DEFAULT_JITO_429_COOLDOWN,
            skip_loopback: true,
            next_allowed_at: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn endpoint_key(url: &str) -> String {
        redacted_endpoint(url)
    }

    fn is_loopback(url: &str) -> bool {
        let endpoint = Self::endpoint_key(url);
        endpoint.contains("127.0.0.1") || endpoint.contains("localhost")
    }

    /// Checks whether a request to `url` is allowed right now and reserves the
    /// next `min_interval` slot if so. Fails closed with a rate-limit error if
    /// called before the window expires.
    pub fn acquire(&self, url: &str) -> ArbResult<()> {
        if self.skip_loopback && Self::is_loopback(url) {
            return Ok(());
        }
        let key = Self::endpoint_key(url);
        let now = std::time::Instant::now();
        let mut guard = self
            .next_allowed_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(&allowed_at) = guard.get(&key) {
            if now < allowed_at {
                let remaining_ms = allowed_at.saturating_duration_since(now).as_millis();
                return Err(ArbError::Executor(format!(
                    "Jito rate limit active for {key}: retry after {remaining_ms}ms"
                )));
            }
        }
        guard.insert(key, now + self.min_interval);
        Ok(())
    }

    /// Applies a 429 cooldown to `url` so subsequent calls back off cleanly.
    pub fn record_rate_limited(&self, url: &str) {
        if self.skip_loopback && Self::is_loopback(url) {
            return;
        }
        let key = Self::endpoint_key(url);
        let until = std::time::Instant::now() + self.cooldown_on_429;
        let mut guard = self
            .next_allowed_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(key).or_insert(until);
        if *entry < until {
            *entry = until;
        }
    }
}

/// Jito bundle dispatcher with V1-only routing:
/// - V1 <= 1,232 bytes: established Block Engine path.
/// - V1 > 1,232 and <= 4,096 bytes: allowlisted BAM DBI JSON-RPC path.
/// - Any non-V1 envelope or V1 transaction > 4,096 bytes: reject before network I/O.
#[derive(Clone)]
pub struct JitoBundleDispatcher {
    block_engine_url: String,
    fallback_block_engine_urls: Vec<String>,
    block_engine_auth_uuid: Option<String>,
    dbi: Option<JitoDbiEndpoint>,
    agent: ureq::Agent,
    rate_limiter: std::sync::Arc<JitoRateLimiter>,
    status_endpoint_cursor: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
struct JitoDbiEndpoint {
    url: String,
    auth_uuid: String,
}

fn redacted_endpoint(url: &str) -> String {
    let without_query = url
        .split('?')
        .next()
        .unwrap_or(url)
        .split('#')
        .next()
        .unwrap_or(url);
    let (scheme, rest) = without_query
        .split_once("://")
        .unwrap_or(("https", without_query));
    let authority = rest.split('/').next().unwrap_or("unknown");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}")
}

fn redacted_transport_error(url: &str, error: impl std::fmt::Display) -> String {
    error.to_string().replace(url, &redacted_endpoint(url))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JitoBundleRoute {
    BlockEngine,
    BamDbi,
}

fn classify_bundle_wire(wire: &[u8]) -> ArbResult<JitoBundleRoute> {
    if wire.first() != Some(&TX_V1_VERSION_BYTE) {
        return Err(ArbError::Executor(
            "Jito dispatch accepts Solana Transaction v1 envelopes only".into(),
        ));
    }
    if wire.len() > 4_096 {
        return Err(ArbError::Executor(format!(
            "Jito v1 transaction size {} exceeds the 4096-byte limit",
            wire.len()
        )));
    }
    Ok(if wire.len() > 1_232 {
        JitoBundleRoute::BamDbi
    } else {
        JitoBundleRoute::BlockEngine
    })
}

impl JitoBundleDispatcher {
    /// Creates a dispatcher for `block_engine_url` with no fallback URLs, Block Engine auth, or DBI endpoint, and default Jito rate limiting.
    pub fn new(block_engine_url: String) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(5)))
            .build()
            .into();
        Self {
            block_engine_url,
            fallback_block_engine_urls: Vec::new(),
            block_engine_auth_uuid: None,
            dbi: None,
            agent,
            rate_limiter: std::sync::Arc::new(JitoRateLimiter::block_engine_default()),
            status_endpoint_cursor: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// Configures an optional `x-jito-auth` UUID header for Block Engine requests.
    pub fn with_block_engine_auth(mut self, auth_uuid: impl Into<String>) -> Self {
        let uuid = auth_uuid.into();
        if !uuid.trim().is_empty() {
            self.block_engine_auth_uuid = Some(uuid);
        }
        self
    }

    /// Configures ordered regional fallback Jito Block Engine URLs (Phase 5 §10.1).
    pub fn with_fallback_urls(mut self, urls: Vec<String>) -> Self {
        self.fallback_block_engine_urls = urls
            .into_iter()
            .filter(|u| !u.trim().is_empty() && u != &self.block_engine_url)
            .collect();
        self
    }

    /// Enables the separate DBI credential/endpoint for large v1 bundles.
    /// A Block Engine UUID is not interchangeable with a DBI UUID.
    pub fn with_dbi(mut self, url: String, auth_uuid: String) -> Self {
        self.dbi = Some(JitoDbiEndpoint { url, auth_uuid });
        self
    }

    fn send_bundle(
        &self,
        url: &str,
        txs_b64: &[&str],
        auth_uuid: Option<&str>,
    ) -> ArbResult<String> {
        self.rate_limiter.acquire(url)?;
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendBundle",
            "params": [txs_b64, {"encoding": "base64"}],
        });
        let mut request = self
            .agent
            .post(url)
            .header("content-type", "application/json");
        if let Some(uuid) = auth_uuid {
            request = request.header("x-jito-auth", uuid);
        }
        let response = request.send_json(&body).map_err(|e| match e {
            ureq::Error::StatusCode(code) => {
                if code == 429 {
                    self.rate_limiter.record_rate_limited(url);
                    ArbError::Executor("Jito sendBundle HTTP status 429 (rate limited)".into())
                } else {
                    ArbError::Executor(format!("Jito sendBundle HTTP status {code}"))
                }
            }
            other => {
                let msg = redacted_transport_error(url, other);
                if msg.contains("429") {
                    self.rate_limiter.record_rate_limited(url);
                }
                ArbError::Executor(format!("Jito sendBundle transport error: {msg}"))
            }
        })?;
        if response.status().as_u16() == 429 {
            self.rate_limiter.record_rate_limited(url);
            return Err(ArbError::Executor(
                "Jito sendBundle HTTP status 429 (rate limited)".into(),
            ));
        }
        if !response.status().is_success() {
            return Err(ArbError::Executor(format!(
                "Jito sendBundle HTTP status {}",
                response.status()
            )));
        }
        let response: serde_json::Value = response.into_body().read_json().map_err(|e| {
            ArbError::Executor(format!("Jito sendBundle response decode error: {e}"))
        })?;
        if let Some(err) = response.get("error") {
            return Err(ArbError::Executor(format!(
                "Jito sendBundle RPC error: {err}"
            )));
        }
        response
            .get("result")
            .and_then(|r| r.as_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                ArbError::Executor("Jito sendBundle response missing bundle ID".to_string())
            })
    }

    fn post_jito_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        auth_uuid: Option<&str>,
        method: &str,
    ) -> ArbResult<serde_json::Value> {
        self.rate_limiter.acquire(url)?;
        let mut request = self
            .agent
            .post(url)
            .header("content-type", "application/json");
        if let Some(uuid) = auth_uuid {
            request = request.header("x-jito-auth", uuid);
        }
        let response = request.send_json(body).map_err(|e| match e {
            ureq::Error::StatusCode(code) => {
                if code == 429 {
                    self.rate_limiter.record_rate_limited(url);
                    ArbError::Executor(format!("Jito {method} HTTP status 429 (rate limited)"))
                } else {
                    ArbError::Executor(format!("Jito {method} HTTP status {code}"))
                }
            }
            other => {
                let msg = redacted_transport_error(url, other);
                if msg.contains("429") {
                    self.rate_limiter.record_rate_limited(url);
                }
                ArbError::Executor(format!("Jito {method} transport error: {msg}"))
            }
        })?;
        if response.status().as_u16() == 429 {
            self.rate_limiter.record_rate_limited(url);
            return Err(ArbError::Executor(format!(
                "Jito {method} HTTP status 429 (rate limited)"
            )));
        }
        if !response.status().is_success() {
            return Err(ArbError::Executor(format!(
                "Jito {method} HTTP status {}",
                response.status()
            )));
        }
        let parsed: serde_json::Value = response
            .into_body()
            .read_json()
            .map_err(|e| ArbError::Executor(format!("Jito {method} response decode error: {e}")))?;
        if let Some(err) = parsed.get("error") {
            return Err(ArbError::Executor(format!(
                "Jito {method} RPC error: {err}"
            )));
        }
        Ok(parsed)
    }

    /// Dispatch a multi-transaction bundle (`1..=5` transactions), enforcing
    /// Jito's 5-tx atomicity limit and version/size packet caps before I/O.
    pub fn dispatch_bundle(&self, txs_b64: &[&str]) -> ArbResult<String> {
        if txs_b64.is_empty() {
            return Err(ArbError::Executor(
                "Jito bundle must contain at least 1 transaction".into(),
            ));
        }
        if txs_b64.len() > MAX_JITO_BUNDLE_TXS {
            return Err(ArbError::Executor(format!(
                "Jito bundle has {} transactions exceeding max {MAX_JITO_BUNDLE_TXS}",
                txs_b64.len()
            )));
        }
        let mut route = JitoBundleRoute::BlockEngine;
        let mut max_len = 0usize;
        for tx_b64 in txs_b64 {
            let wire = BASE64.decode(tx_b64).map_err(|e| {
                ArbError::Executor(format!("signed transaction is not valid base64: {e}"))
            })?;
            max_len = max_len.max(wire.len());
            if classify_bundle_wire(&wire)? == JitoBundleRoute::BamDbi {
                route = JitoBundleRoute::BamDbi;
            }
        }
        match route {
            JitoBundleRoute::BlockEngine => {
                // Regional race: the identical signed transactions yield
                // the identical bundle id (sha256 of signatures) in every
                // region, and Jito dedupes across regions, so submitting
                // to the primary and all fallbacks in parallel is safe
                // and cuts tail latency versus sequential failover (a
                // dead primary otherwise burns a full request timeout
                // before the first fallback is attempted). Per-endpoint
                // rate limiting still applies inside send_bundle.
                let auth = self.block_engine_auth_uuid.clone();
                let mut endpoints = vec![self.block_engine_url.clone()];
                endpoints.extend(self.fallback_block_engine_urls.iter().cloned());
                if endpoints.len() == 1 {
                    return self.send_bundle(&endpoints[0], txs_b64, auth.as_deref());
                }
                let shared_txs: std::sync::Arc<Vec<String>> =
                    std::sync::Arc::new(txs_b64.iter().map(|tx| (*tx).to_string()).collect());
                let total = endpoints.len();
                let (tx, rx) = std::sync::mpsc::channel::<ArbResult<String>>();
                for url in endpoints {
                    let dispatcher = self.clone();
                    let txs = std::sync::Arc::clone(&shared_txs);
                    let auth = auth.clone();
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let refs: Vec<&str> = txs.iter().map(String::as_str).collect();
                        let _ = tx.send(dispatcher.send_bundle(&url, &refs, auth.as_deref()));
                    });
                }
                let mut last_err: Option<ArbError> = None;
                let mut failures = 0usize;
                while failures < total {
                    match rx.recv() {
                        Ok(Ok(bundle_id)) => return Ok(bundle_id),
                        Ok(Err(err)) => {
                            failures += 1;
                            let replace = match &last_err {
                                None => true,
                                Some(prev) => {
                                    classify_jito_dispatch_error(prev)
                                        == JitoDispatchFailureKind::DeterministicPreAccept
                                        && classify_jito_dispatch_error(&err)
                                            == JitoDispatchFailureKind::AmbiguousInflight
                                }
                            };
                            if replace {
                                last_err = Some(err);
                            }
                        }
                        Err(_) => break,
                    }
                }
                Err(last_err.unwrap_or_else(|| {
                    ArbError::Executor("Jito dispatch failed on all endpoints".into())
                }))
            }
            JitoBundleRoute::BamDbi => {
                let dbi = self.dbi.as_ref().ok_or_else(|| ArbError::Executor(format!(
                    "{max_len}-byte v1 transaction requires BAM DBI; configure JITO_DBI_URL and JITO_DBI_UUID. The Block Engine small-packet route remains limited to 1232 bytes. This DBI route is operator-confirmed only (not documented on public Jito docs)."
                )))?;
                self.send_bundle(&dbi.url, txs_b64, Some(&dbi.auth_uuid))
            }
        }
    }

    /// Query `getTipAccounts` from the configured Block Engine URL (with fallbacks).
    pub fn get_tip_accounts(&self) -> ArbResult<Vec<solana_pubkey::Pubkey>> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getTipAccounts",
            "params": []
        });
        let mut urls = vec![self.block_engine_url.as_str()];
        urls.extend(self.fallback_block_engine_urls.iter().map(String::as_str));
        let mut last_err = None;
        for url in urls {
            match self.post_jito_json(
                url,
                &body,
                self.block_engine_auth_uuid.as_deref(),
                "getTipAccounts",
            ) {
                Ok(val) => {
                    let arr = val
                        .get("result")
                        .and_then(|r| r.as_array())
                        .ok_or_else(|| {
                            ArbError::Executor("Jito getTipAccounts missing result array".into())
                        })?;
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            ArbError::Executor("Jito getTipAccounts non-string entry".into())
                        })?;
                        let pk: solana_pubkey::Pubkey = s.parse().map_err(|e| {
                            ArbError::Executor(format!(
                                "Jito getTipAccounts invalid pubkey {s}: {e}"
                            ))
                        })?;
                        out.push(pk);
                    }
                    return Ok(out);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| ArbError::Executor("no Jito endpoints configured".into())))
    }

    /// Query `getBundleStatuses` for landed/finalized status tracking.
    pub fn get_bundle_statuses(&self, bundle_ids: &[&str]) -> ArbResult<Vec<JitoBundleStatus>> {
        self.query_bundle_statuses("getBundleStatuses", bundle_ids)
    }

    /// Query `getInflightBundleStatuses` for recent/in-flight bundle tracking.
    pub fn get_inflight_bundle_statuses(
        &self,
        bundle_ids: &[&str],
    ) -> ArbResult<Vec<JitoBundleStatus>> {
        self.query_bundle_statuses("getInflightBundleStatuses", bundle_ids)
    }

    fn query_bundle_statuses(
        &self,
        method: &str,
        bundle_ids: &[&str],
    ) -> ArbResult<Vec<JitoBundleStatus>> {
        if bundle_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut endpoints = Vec::with_capacity(1 + self.fallback_block_engine_urls.len());
        endpoints.push(self.block_engine_url.as_str());
        endpoints.extend(self.fallback_block_engine_urls.iter().map(String::as_str));

        let mut out = Vec::with_capacity(bundle_ids.len());
        for chunk in bundle_ids.chunks(MAX_JITO_STATUS_BUNDLE_IDS) {
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": [chunk]
            });
            let start = self
                .status_endpoint_cursor
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                % endpoints.len();
            let mut last_err: Option<ArbError> = None;
            let mut chunk_entries: Option<Vec<JitoBundleStatus>> = None;
            for offset in 0..endpoints.len() {
                let url = endpoints[(start + offset) % endpoints.len()];
                let val = match self.post_jito_json(
                    url,
                    &body,
                    self.block_engine_auth_uuid.as_deref(),
                    method,
                ) {
                    Ok(val) => val,
                    Err(err) => {
                        last_err = Some(err);
                        continue;
                    }
                };
                let Some(entries) = val
                    .get("result")
                    .and_then(|r| r.get("value"))
                    .and_then(|v| v.as_array())
                else {
                    last_err = Some(ArbError::Executor(format!(
                        "Jito {method} missing result.value array"
                    )));
                    continue;
                };
                let mut decoded = Vec::with_capacity(entries.len());
                for entry in entries {
                    let bundle_id = entry
                        .get("bundle_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned();
                    let confirmation_status = entry
                        .get("confirmation_status")
                        .or_else(|| entry.get("status"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    let slot = entry
                        .get("slot")
                        .or_else(|| entry.get("landed_slot"))
                        .and_then(|v| v.as_u64());
                    let err = entry.get("err").filter(|v| !v.is_null()).cloned();
                    let transactions = entry
                        .get("transactions")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    decoded.push(JitoBundleStatus {
                        bundle_id,
                        confirmation_status,
                        slot,
                        err,
                        transactions,
                    });
                }
                chunk_entries = Some(decoded);
                break;
            }
            let Some(decoded) = chunk_entries else {
                return Err(last_err.unwrap_or_else(|| {
                    ArbError::Executor(format!("Jito {method} failed on all endpoints"))
                }));
            };
            out.extend(decoded);
        }
        Ok(out)
    }
}

impl BundleDispatcher for JitoBundleDispatcher {
    fn dispatch(&self, tx_b64: &str) -> ArbResult<String> {
        self.dispatch_bundle(&[tx_b64])
    }
}

/// Transport-level blockhash context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockhashContext {
    /// Latest blockhash available for signing a new transaction version.
    pub hash: solana_sdk::hash::Hash,
    /// Last block height at which `hash` remains valid.
    pub last_valid_block_height: u64,
}

/// Transport interface for fetching the latest blockhash context and the current block height.
pub trait BlockhashSource: Send + Sync {
    /// Returns the latest blockhash and its last valid block height.
    fn latest_blockhash(&self) -> ArbResult<BlockhashContext>;
    /// Returns the current block height.
    fn block_height(&self) -> ArbResult<u64>;
}

/// What the current configuration permits for one candidate transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingDecision {
    /// Configuration permits live submission of this candidate.
    LiveSubmit,
    /// Only simulation is permitted; live submission is refused for the reason carried by this variant.
    SimulateOnly {
        /// Static explanation of why live submission is refused.
        reason: &'static str,
    },
}

/// Mode-based submission policy (docs/09 mode ladder).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionPolicy {
    /// Application mode on the mode ladder consulted by [`ExecutionPolicy::decide`].
    pub app_mode: AppMode,
    /// Explicit configuration opt-in required (together with a live-allowing app mode) for live submission.
    pub enable_live_submit: bool,
    /// True when the configured cluster is mainnet-beta. Hard guard: mainnet
    /// live submission is always refused at the executor boundary
    /// (`MAINNET_LIVE_EXECUTION_DISABLED`), independent of config/env.
    pub cluster_is_mainnet_beta: bool,
}

impl ExecutionPolicy {
    /// Decides whether this candidate may be live-submitted: mainnet-beta live submission is always refused, live submission also requires `enable_live_submit` and an app mode that allows it, and every other case is simulation-only with a reason.
    pub fn decide(&self) -> LandingDecision {
        if self.cluster_is_mainnet_beta && self.enable_live_submit {
            return LandingDecision::SimulateOnly {
                reason: "MAINNET_LIVE_EXECUTION_DISABLED",
            };
        }
        // Fail closed: live submission requires BOTH an app mode on the live
        // rung of the ladder AND an explicit configuration opt-in. ReadOnly,
        // Shadow, and any disabled config stay simulation-only. The kill
        // switch, risk admission, signer policy, and blockhash margin still
        // reject a live attempt downstream.
        if !self.enable_live_submit {
            return LandingDecision::SimulateOnly {
                reason: "live submission disabled by configuration",
            };
        }
        if !self.app_mode.allows_live_submission() {
            return LandingDecision::SimulateOnly {
                reason: "app mode does not allow live submission",
            };
        }
        LandingDecision::LiveSubmit
    }
}

pub mod engine;
pub mod funnel;
pub mod landing;
pub mod loop_eval;
pub mod metrics;
pub mod tip_floor;
pub mod tx_budget;
pub mod v1_priority;

pub use engine::RunOnceResult;
pub use funnel::{DiscoveryFunnel, DiscoveryFunnelSnapshot};
pub use loop_eval::{LoopEvaluationOutcome, PreparedLoop};

/// Tip-free fallback transaction envelope used for direct RPC submission
/// only when Jito bundle dispatch fails with a deterministic pre-acceptance
/// rejection.
#[derive(Debug, Clone, Copy)]
pub struct FallbackEnvelope<'a> {
    /// Composed tip-free instructions and fee summary.
    pub composed: &'a ComposedFlashArb,
    /// Sealed V1 transaction built from `composed` without a Jito tip.
    pub sealed: &'a SealedV1,
}

/// Terminal result of one execution attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOutcome {
    /// The transaction was submitted directly by RPC and accepted with `signature`.
    Submitted {
        /// Signature of the submitted transaction.
        signature: String,
        /// Compute units consumed by the submitted transaction, from simulation.
        units_consumed: u64,
    },
    /// The transaction was dispatched as a Jito bundle and accepted with `bundle_id`.
    BundleSubmitted {
        /// Jito bundle id returned for the dispatched bundle.
        bundle_id: String,
        /// Signature of the transaction carried in the bundle.
        signature: String,
        /// Compute units consumed by the bundled transaction, from simulation.
        units_consumed: u64,
    },
    /// The transaction was only simulated and was not submitted.
    SimulatedOnly {
        /// Compute units consumed by the simulated transaction.
        units_consumed: u64,
        /// Why no live submission was attempted for this candidate.
        reason: String,
    },
}

/// Minimum block height margin required between the current height and the
/// blockhash expiry before a submission is considered safe.
pub const MIN_BLOCKHASH_MARGIN: u64 = 2;

/// Simulation-first executor.
pub struct Executor {
    /// Submission policy deciding whether live submission is permitted.
    pub policy: ExecutionPolicy,
    /// Transport that simulates sealed v1 transactions before any submission.
    pub simulator: Box<dyn Simulator>,
    /// Optional transport that signs and submits transactions directly, when live submission is permitted.
    pub submitter: Option<Box<dyn Submitter>>,
    /// Optional Jito bundle dispatcher used instead of direct RPC submission when configured.
    pub bundle_dispatcher: Option<Box<dyn BundleDispatcher>>,
    /// Optional durable intent sink invoked around network dispatch.
    pub submission_intent_sink: Option<std::sync::Arc<dyn SubmissionIntentSink>>,
    /// Optional signer policy enforced before any signing material touches the transaction.
    pub signer_policy: Option<arb_tx::SignerPolicy>,
    /// Minimum margin, in blocks, between the current block height and the blockhash expiry required before submission.
    pub min_blockhash_margin: u64,
    /// Kill switch consulted before live submission is attempted.
    pub kill_switch: KillSwitch,
}

impl Executor {
    /// Creates an executor from `policy`, `simulator`, `submitter`, and `kill_switch`, with no bundle dispatcher, intent sink, or signer policy and the default minimum blockhash margin.
    pub fn new(
        policy: ExecutionPolicy,
        simulator: Box<dyn Simulator>,
        submitter: Option<Box<dyn Submitter>>,
        kill_switch: KillSwitch,
    ) -> Self {
        Self {
            policy,
            simulator,
            submitter,
            bundle_dispatcher: None,
            submission_intent_sink: None,
            signer_policy: None,
            min_blockhash_margin: MIN_BLOCKHASH_MARGIN,
            kill_switch,
        }
    }

    /// Configures the minimum blockhash validity margin (C10).
    pub fn with_min_blockhash_margin(mut self, margin: u64) -> Self {
        self.min_blockhash_margin = margin.max(1);
        self
    }

    /// Installs the pre-signing allowlist policy enforced before any key touches the tx.
    pub fn with_signer_policy(mut self, policy: arb_tx::SignerPolicy) -> Self {
        self.signer_policy = Some(policy);
        self
    }

    /// Attaches a Jito bundle dispatcher; when set, live submissions are
    /// routed as bundles instead of plain RPC sends.
    pub fn with_bundle_dispatcher(mut self, dispatcher: Box<dyn BundleDispatcher>) -> Self {
        self.bundle_dispatcher = Some(dispatcher);
        self
    }

    /// Installs the durable pre-dispatch journal hook. Live submission is
    /// rejected if the hook cannot synchronously persist the signed tx id.
    pub fn with_submission_intent_sink(
        mut self,
        sink: std::sync::Arc<dyn SubmissionIntentSink>,
    ) -> Self {
        self.submission_intent_sink = Some(sink);
        self
    }

    /// Run the full pre-submission pipeline for one composed transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        composed: &ComposedFlashArb,
        sealed: &SealedV1,
        fallback_envelope: Option<FallbackEnvelope<'_>>,
        pool_verification_statuses: &[(
            solana_pubkey::Pubkey,
            arb_protocol_interface::AdapterVerificationStatus,
        )],
        blockhash: &BlockhashContext,
        block_height: u64,
        risk: &arb_config::RiskConfig,
        pre_simulation: Option<SimulationReport>,
    ) -> ArbResult<ExecutionOutcome> {
        let message_hash = solana_sdk::hash::hash(&sealed.unsigned_wire()).to_bytes();
        let admitted = RiskGate::new(risk, &self.kill_switch).admit_for_execution(
            plan,
            view,
            head_slot,
            message_hash,
        )?;
        let verify_intact = |admitted: &AdmittedExecution, envelope: &SealedV1| -> ArbResult<()> {
            let current = solana_sdk::hash::hash(&envelope.unsigned_wire()).to_bytes();
            admitted.verify_message_hash(&current)
        };

        let remaining_valid_height = blockhash
            .last_valid_block_height
            .saturating_sub(block_height);
        if remaining_valid_height < self.min_blockhash_margin {
            return Err(ArbError::Executor(format!(
                "blockhash margin unsafe: {} valid heights remaining below required margin {}",
                remaining_valid_height, self.min_blockhash_margin
            )));
        }

        let report = match pre_simulation {
            Some(report) => report,
            None => self
                .simulator
                .simulate(sealed)
                .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?,
        };
        if report.units_consumed > u64::from(risk.compute_unit_limit) {
            return Err(ArbError::Simulation(SimulationError::Failed(format!(
                "measured compute units {} exceed the execution compute-unit limit {}",
                report.units_consumed, risk.compute_unit_limit
            ))));
        }

        match self.policy.decide() {
            LandingDecision::LiveSubmit => {
                if pool_verification_statuses.is_empty() {
                    return Err(ArbError::Risk(arb_errors::RiskRejection::PoolState(
                        "live submission requires participating pool adapter verification statuses"
                            .into(),
                    )));
                }
                for (pool, status) in pool_verification_statuses {
                    if !status.is_live_eligible() {
                        return Err(ArbError::Risk(arb_errors::RiskRejection::PoolState(
                            format!(
                                "pool {pool} adapter verification status {} is not live-eligible",
                                status.as_str()
                            ),
                        )));
                    }
                }
                let submitter = self.submitter.as_ref().ok_or_else(|| {
                    ArbError::Executor(
                        "live submission enabled but no submitter is configured".into(),
                    )
                })?;
                let policy = self.signer_policy.as_ref().ok_or_else(|| {
                    ArbError::Risk(arb_errors::RiskRejection::SignerPolicyViolation(
                        "live submission attempted with no signer policy installed".into(),
                    ))
                })?;
                policy.validate(sealed, &composed.instructions)?;
                if let Some(dispatcher) = &self.bundle_dispatcher {
                    verify_intact(&admitted, sealed)?;
                    let tx_b64 = submitter.signed_wire(&admitted, sealed)?;
                    let signature = submitter.signature_from_wire(sealed, &tx_b64)?.to_string();
                    if let Some(sink) = &self.submission_intent_sink {
                        sink.before_dispatch(&signature)?;
                    }
                    match dispatcher.dispatch(&tx_b64) {
                        Ok(bundle_id) => {
                            if let Some(sink) = &self.submission_intent_sink {
                                sink.after_bundle_dispatch(&signature, &bundle_id)?;
                            }
                            return Ok(ExecutionOutcome::BundleSubmitted {
                                bundle_id,
                                signature,
                                units_consumed: report.units_consumed,
                            });
                        }
                        Err(bundle_err) => {
                            if let Some(fallback) = fallback_envelope {
                                match dispatcher.classify_error(&bundle_err) {
                                    JitoDispatchFailureKind::DeterministicPreAccept => {
                                        if fallback.composed.tip_lamports != 0 {
                                            return Err(ArbError::Executor(
                                                "tip-free fallback envelope must carry zero tip"
                                                    .into(),
                                            ));
                                        }
                                        policy.validate(
                                            fallback.sealed,
                                            &fallback.composed.instructions,
                                        )?;
                                        let fallback_hash = solana_sdk::hash::hash(
                                            &fallback.sealed.unsigned_wire(),
                                        )
                                        .to_bytes();
                                        let fallback_admitted =
                                            RiskGate::new(risk, &self.kill_switch)
                                                .admit_for_execution(
                                                    plan,
                                                    view,
                                                    head_slot,
                                                    fallback_hash,
                                                )?;
                                        verify_intact(&fallback_admitted, fallback.sealed)?;
                                        let fallback_wire = submitter
                                            .signed_wire(&fallback_admitted, fallback.sealed)?;
                                        let fallback_sig = submitter
                                            .signature_from_wire(fallback.sealed, &fallback_wire)?
                                            .to_string();
                                        if let Some(sink) = &self.submission_intent_sink {
                                            sink.before_dispatch(&fallback_sig)?;
                                        }
                                        let rpc_signature = submitter.submit_signed_wire(
                                            &fallback_admitted,
                                            fallback.sealed,
                                            &fallback_wire,
                                        )?;
                                        if rpc_signature.to_string() != fallback_sig {
                                            return Err(ArbError::Executor(
                                                "fallback RPC signature differs from durably journaled signed V1 payload"
                                                    .into(),
                                            ));
                                        }
                                        tracing::warn!(
                                            primary_signature = %signature,
                                            fallback_signature = %fallback_sig,
                                            error = %bundle_err,
                                            "Jito bundle dispatch deterministically rejected pre-accept; submitted tip-free fallback via direct RPC"
                                        );
                                        return Ok(ExecutionOutcome::Submitted {
                                            signature: fallback_sig,
                                            units_consumed: report.units_consumed,
                                        });
                                    }
                                    JitoDispatchFailureKind::AmbiguousInflight => {
                                        return Err(ArbError::Executor(format!(
                                            "Jito bundle dispatch failed with ambiguous inflight error; refusing fallback submission to prevent double-execution: {bundle_err}"
                                        )));
                                    }
                                }
                            }
                            // Legacy single-envelope fallback when caller supplied no
                            // separate tip-free envelope: reuse the *identical* signed
                            // wire so the network deduplicates by signature.
                            let rpc_signature =
                                submitter.submit_signed_wire(&admitted, sealed, &tx_b64)?;
                            if rpc_signature.to_string() != signature {
                                return Err(ArbError::Executor(
                                    "bundle fallback signature differs from the durably journaled signed V1 payload"
                                        .into(),
                                ));
                            }
                            tracing::warn!(
                                signature = %signature,
                                error = %bundle_err,
                                "Jito bundle dispatch failed; fell back to direct RPC with identical signed wire"
                            );
                            return Ok(ExecutionOutcome::Submitted {
                                signature,
                                units_consumed: report.units_consumed,
                            });
                        }
                    }
                }
                verify_intact(&admitted, sealed)?;
                let wire = submitter.signed_wire(&admitted, sealed)?;
                let expected_signature = submitter.signature_from_wire(sealed, &wire)?;
                if let Some(sink) = &self.submission_intent_sink {
                    sink.before_dispatch(&expected_signature.to_string())?;
                }
                let signature = submitter.submit_signed_wire(&admitted, sealed, &wire)?;
                if signature != expected_signature {
                    return Err(ArbError::Executor("submitted transaction signature differs from the durably journaled signed V1 payload".into()));
                }
                Ok(ExecutionOutcome::Submitted {
                    signature: signature.to_string(),
                    units_consumed: report.units_consumed,
                })
            }
            LandingDecision::SimulateOnly { reason } => Ok(ExecutionOutcome::SimulatedOnly {
                units_consumed: report.units_consumed,
                reason: reason.to_string(),
            }),
        }
    }

    /// Re-usable guard for callers that only want risk admission.
    pub fn admit_only(
        &self,
        plan: &ArbPlan,
        view: &SnapshotView,
        head_slot: u64,
        risk: &arb_config::RiskConfig,
        max_staleness_slots: u64,
    ) -> ArbResult<()> {
        let _ = max_staleness_slots;
        RiskGate::new(risk, &self.kill_switch).admit_with_staleness_limit(
            plan,
            view,
            head_slot,
            max_staleness_slots,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::UnixTimestampNs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    struct MockSimulator {
        units: u64,
        fail: bool,
        calls: Arc<AtomicUsize>,
    }

    impl Simulator for MockSimulator {
        fn simulate(&self, _sealed: &SealedV1) -> ArbResult<SimulationReport> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(ArbError::Simulation(SimulationError::Failed(
                    "insufficient funds".into(),
                )));
            }
            Ok(SimulationReport {
                units_consumed: self.units,
                logs: vec!["Program LBUZ... success".into()],
            })
        }
    }

    struct MockSubmitter {
        calls: Arc<AtomicUsize>,
    }

    impl Submitter for MockSubmitter {
        fn signed_wire(
            &self,
            _admitted: &AdmittedExecution,
            sealed: &SealedV1,
        ) -> ArbResult<String> {
            let mut wire = sealed.unsigned_wire();
            let count = usize::from(sealed.num_signatures);
            let start = wire.len().saturating_sub(count * 64);
            let (sig_chunks, _) = wire[start..].as_chunks_mut::<64>();
            for chunk in sig_chunks {
                chunk.copy_from_slice(&[7u8; 64]);
            }
            Ok(BASE64.encode(wire))
        }
        fn submit(
            &self,
            _admitted: &AdmittedExecution,
            _sealed: &SealedV1,
        ) -> ArbResult<Signature> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Signature::from([7u8; 64]))
        }
    }

    fn policy(app_mode: AppMode, live: bool) -> ExecutionPolicy {
        ExecutionPolicy {
            app_mode,
            enable_live_submit: live,
            cluster_is_mainnet_beta: false,
        }
    }

    fn sealed() -> SealedV1 {
        sealed_with_instruction_data(0)
    }

    fn sealed_with_instruction_data(data_len: usize) -> SealedV1 {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};
        use solana_instruction::Instruction;

        let payer = solana_pubkey::Pubkey::new_unique();
        let instructions = vec![Instruction {
            program_id: solana_sdk::sysvar::clock::ID,
            accounts: vec![solana_instruction::AccountMeta::new_readonly(payer, false)],
            data: vec![7; data_len],
        }];
        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 0,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        seal_message_v1(
            &payer,
            &instructions,
            &budget,
            solana_sdk::hash::Hash::new_unique(),
            &constraints,
        )
        .expect("sealed v1 fixture")
    }

    /// A coherent live fixture: one SystemProgram tip transfer, a matching
    /// composed instruction list, and a signer policy that accepts exactly
    /// this tip. Used by every test that exercises the live-submit path.
    fn live_fixture() -> (ComposedFlashArb, SealedV1, arb_tx::SignerPolicy) {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};

        let payer = solana_pubkey::Pubkey::new_unique();
        let tip = solana_pubkey::Pubkey::new_unique();
        let instructions = vec![solana_sdk::system_instruction::transfer(
            &payer, &tip, 1_000,
        )];
        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 10_000,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        let sealed_tx = seal_message_v1(
            &payer,
            &instructions,
            &budget,
            solana_sdk::hash::Hash::new_unique(),
            &constraints,
        )
        .expect("live fixture seals");
        let composed = ComposedFlashArb {
            instructions: instructions.clone(),
            borrow_index: 1,
            priority_fee_lamports: 10_000,
            tip_lamports: 1_000,
            network_fee_lamports: 5_000,
        };
        let signer_policy = arb_tx::SignerPolicy {
            allowed_programs: vec![],
            allowed_tip_accounts: vec![tip],
            max_tx_value_lamports: 1_000_000,
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
        };
        (composed, sealed_tx, signer_policy)
    }

    /// Large-v1 variant of [`live_fixture`]: the tip transfer plus one large
    /// padded instruction from a single allowlisted program, so the sealed
    /// envelope crosses the 1232-byte DBI threshold.
    fn live_fixture_large() -> (ComposedFlashArb, SealedV1, arb_tx::SignerPolicy) {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};
        use solana_instruction::Instruction;

        let payer = solana_pubkey::Pubkey::new_unique();
        let tip = solana_pubkey::Pubkey::new_unique();
        let large_prog = solana_pubkey::Pubkey::new_unique();
        let instructions = vec![
            solana_sdk::system_instruction::transfer(&payer, &tip, 1_000),
            Instruction::new_with_bytes(large_prog, &vec![7u8; 1_360], vec![]),
        ];
        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 10_000,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        let sealed_tx = seal_message_v1(
            &payer,
            &instructions,
            &budget,
            solana_sdk::hash::Hash::new_unique(),
            &constraints,
        )
        .expect("large live fixture seals");
        let composed = ComposedFlashArb {
            instructions: instructions.clone(),
            borrow_index: 1,
            priority_fee_lamports: 10_000,
            tip_lamports: 1_000,
            network_fee_lamports: 10_000,
        };
        let signer_policy = arb_tx::SignerPolicy {
            allowed_programs: vec![large_prog],
            allowed_tip_accounts: vec![tip],
            max_tx_value_lamports: 1_000_000,
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
        };
        (composed, sealed_tx, signer_policy)
    }

    fn blockhash_ctx() -> BlockhashContext {
        BlockhashContext {
            hash: solana_sdk::hash::Hash::new_unique(),
            last_valid_block_height: 1_000,
        }
    }

    fn live_pool_statuses(
        plan: &ArbPlan,
    ) -> [(
        solana_pubkey::Pubkey,
        arb_protocol_interface::AdapterVerificationStatus,
    ); 2] {
        [
            (
                plan.loop_def.pool_a,
                arb_protocol_interface::AdapterVerificationStatus::LiveApproved,
            ),
            (
                plan.loop_def.pool_b,
                arb_protocol_interface::AdapterVerificationStatus::LiveApproved,
            ),
        ]
    }

    fn risk() -> arb_config::RiskConfig {
        arb_config::RiskConfig::default()
    }

    #[test]
    fn mode_ladder_gates_live_submission() {
        for mode in [AppMode::ReadOnly, AppMode::Shadow] {
            for live in [false, true] {
                assert!(
                    matches!(
                        policy(mode, live).decide(),
                        LandingDecision::SimulateOnly { .. }
                    ),
                    "{mode:?} with live={live} must never decide live submit"
                );
            }
        }
        for mode in [AppMode::Canary, AppMode::Production] {
            assert!(matches!(
                policy(mode, false).decide(),
                LandingDecision::SimulateOnly { .. }
            ));
            assert_eq!(policy(mode, true).decide(), LandingDecision::LiveSubmit);
        }
    }

    #[test]
    fn mainnet_live_is_always_refused_at_executor_boundary() {
        for mode in [AppMode::Canary, AppMode::Production] {
            let p = ExecutionPolicy {
                app_mode: mode,
                enable_live_submit: true,
                cluster_is_mainnet_beta: true,
            };
            assert_eq!(
                p.decide(),
                LandingDecision::SimulateOnly {
                    reason: "MAINNET_LIVE_EXECUTION_DISABLED",
                },
                "mainnet live must be refused even with production mode + live flag"
            );
        }
    }

    #[test]
    fn unsafe_landing_window_blocks_before_simulation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            KillSwitch::new(),
        );
        let plan = test_plan();
        let result = exec.execute(
            &plan,
            &empty_view(),
            1,
            &test_composed(),
            &sealed(),
            None,
            &live_pool_statuses(&plan),
            &blockhash_ctx(),
            999,
            &risk(),
            None,
        );
        let err =
            result.expect_err("blockhash within the safety margin must block before simulation");
        assert!(
            err.to_string().contains("blockhash margin unsafe"),
            "unexpected error: {err}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no simulator call");
    }

    #[test]
    fn kill_switch_blocks_before_any_transport_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let ks = KillSwitch::new();
        ks.engage("test");
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            ks,
        );
        let plan = test_plan();
        let result = exec.execute(
            &plan,
            &empty_view(),
            1,
            &test_composed(),
            &sealed(),
            None,
            &live_pool_statuses(&plan),
            &blockhash_ctx(),
            1,
            &risk(),
            None,
        );
        let err = result.expect_err("kill switch must block before simulator/submitter");
        assert!(
            err.to_string().contains("kill switch"),
            "unexpected error: {err}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn simulation_failure_is_typed_and_blocks_submission() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: true,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            KillSwitch::new(),
        );
        let plan = test_plan();
        let err = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .unwrap_err();
        assert!(err.to_string().contains("simulation failed"), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "simulated once");
    }

    #[test]
    fn compute_unit_overrun_is_rejected_fail_closed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 2_000_000,
                fail: false,
                calls: Arc::clone(&calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy);
        let plan = test_plan();
        let error = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect_err(
                "measured compute units above the execution limit must reject before submission",
            );
        assert!(matches!(error, ArbError::Simulation(_)), "got {error:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "simulation ran exactly once and no submission followed"
        );
    }

    #[test]
    fn shadow_mode_stays_simulation_only() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let sim_calls = Arc::new(AtomicUsize::new(0));
        let exec = Executor::new(
            policy(AppMode::Shadow, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&sim_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        );
        let plan = test_plan();
        let outcome = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("simulation completes");
        match outcome {
            ExecutionOutcome::SimulatedOnly {
                units_consumed,
                reason,
            } => {
                assert_eq!(units_consumed, 100);
                assert_eq!(reason, "app mode does not allow live submission");
            }
            ExecutionOutcome::Submitted { .. } => panic!("shadow mode must never submit"),
            ExecutionOutcome::BundleSubmitted { .. } => panic!("shadow mode must never dispatch"),
        }
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "no submit in shadow"
        );
        assert_eq!(sim_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn live_submit_without_signer_policy_fails_closed() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, _policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        );
        let plan = test_plan();
        let err = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("no signer policy"),
            "unexpected error: {err}"
        );
        assert_eq!(submit_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn canary_mode_submits_after_simulation() {
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy);
        let plan = test_plan();
        let outcome = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("submitted");
        match outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                assert_eq!(signature, Signature::from([7u8; 64]).to_string());
            }
            ExecutionOutcome::BundleSubmitted { .. } => panic!("canary must submit via RPC"),
            ExecutionOutcome::SimulatedOnly { .. } => panic!("canary must submit"),
        }
        assert_eq!(submit_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn live_submit_without_submitter_is_a_typed_error() {
        let exec = Executor::new(
            policy(AppMode::Production, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            None,
            KillSwitch::new(),
        );
        let plan = test_plan();
        let err = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &test_composed(),
                &sealed(),
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .unwrap_err();
        assert!(err.to_string().contains("no submitter"), "{err}");
    }

    struct MockDispatcher {
        calls: Arc<AtomicUsize>,
    }

    impl BundleDispatcher for MockDispatcher {
        fn dispatch(&self, tx_b64: &str) -> ArbResult<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let wire = BASE64
                .decode(tx_b64)
                .expect("dispatcher receives valid base64 signed wire");
            assert!(
                wire.starts_with(&[0x81]),
                "dispatcher receives a v1 wire payload"
            );
            assert!(
                wire.ends_with(&[7u8; 64]),
                "dispatcher receives the signed signature tail"
            );
            Ok("bundle-abc".to_string())
        }
    }

    #[test]
    fn jito_transport_errors_redact_path_query_and_userinfo() {
        let url = "https://user:password@dbi.example/api/secret?auth=query-secret";
        let error = format!("connection failed for {url}");
        let redacted = redacted_transport_error(url, error);
        assert!(redacted.contains("https://dbi.example"));
        assert!(!redacted.contains("password"));
        assert!(!redacted.contains("/api/secret"));
        assert!(!redacted.contains("query-secret"));
    }

    #[test]
    fn jito_transaction_size_limits_follow_wire_version() {
        assert_eq!(
            classify_bundle_wire(&vec![0x81; 1_232]).unwrap(),
            JitoBundleRoute::BlockEngine
        );
        assert_eq!(
            classify_bundle_wire(&vec![0x81; 1_233]).unwrap(),
            JitoBundleRoute::BamDbi
        );
        assert_eq!(
            classify_bundle_wire(&vec![0x81; 4_096]).unwrap(),
            JitoBundleRoute::BamDbi
        );
        assert!(classify_bundle_wire(&vec![1; 1_232]).is_err());
        assert!(classify_bundle_wire(&vec![0x80; 1_232]).is_err());
        assert!(classify_bundle_wire(&vec![0x81; 4_097]).is_err());
        assert!(classify_bundle_wire(&[]).is_err());
    }

    #[test]
    fn large_v1_uses_authenticated_dbi_json_rpc() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let wire = vec![0x81; 1_400];
        let expected_wire = wire.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1_024];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if let Some(index) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index;
                }
            };
            let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
            assert!(
                headers.lines().any(|line| {
                    line.split_once(':').is_some_and(|(name, value)| {
                        name.trim().eq_ignore_ascii_case("x-jito-auth")
                            && value.trim() == "dbi-test-secret"
                    })
                }),
                "DBI auth header missing from request: {headers:?}"
            );
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            let body_start = header_end + 4;
            while request.len() < body_start + content_length {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&request[body_start..body_start + content_length]).unwrap();
            assert_eq!(body["method"], "sendBundle");
            assert_eq!(body["params"][1]["encoding"], "base64");
            assert_eq!(
                BASE64
                    .decode(body["params"][0][0].as_str().unwrap())
                    .unwrap(),
                expected_wire
            );
            let response = r#"{"jsonrpc":"2.0","id":1,"result":"dbi-bundle-id"}"#;
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).unwrap();
        });
        let dispatcher = JitoBundleDispatcher::new("http://127.0.0.1:1/api/v1/bundles".into())
            .with_dbi(
                format!("http://{address}/api/v1/bundles"),
                "dbi-test-secret".into(),
            );
        let result = dispatcher.dispatch(&BASE64.encode(wire)).unwrap();
        assert_eq!(result, "dbi-bundle-id");
        server.join().unwrap();
    }

    #[test]
    fn small_v1_stays_on_block_engine_without_dbi_credential() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let wire = vec![0x81; 1_000];
        let expected_wire = wire.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1_024];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if let Some(index) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index;
                }
            };
            let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
            assert!(!headers.to_ascii_lowercase().contains("x-jito-auth:"));
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            let body_start = header_end + 4;
            while request.len() < body_start + content_length {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&request[body_start..body_start + content_length]).unwrap();
            assert_eq!(body["method"], "sendBundle");
            assert_eq!(
                BASE64
                    .decode(body["params"][0][0].as_str().unwrap())
                    .unwrap(),
                expected_wire
            );
            let response = r#"{"jsonrpc":"2.0","id":1,"result":"block-engine-id"}"#;
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}", response.len()).unwrap();
        });
        let dispatcher = JitoBundleDispatcher::new(format!("http://{address}/api/v1/bundles"));
        assert_eq!(
            dispatcher.dispatch(&BASE64.encode(wire)).unwrap(),
            "block-engine-id"
        );
        server.join().unwrap();
    }

    #[test]
    fn large_v1_without_dbi_fails_fast_with_actionable_error() {
        let dispatcher = JitoBundleDispatcher::new("http://127.0.0.1:1/api/v1/bundles".into());
        let wire = vec![0x81u8; 1_233];
        let err = dispatcher.dispatch(&BASE64.encode(wire)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("1233-byte v1 transaction requires BAM DBI"));
        assert!(msg.contains("configure JITO_DBI_URL and JITO_DBI_UUID"));
        assert!(msg.contains("operator-confirmed only"));
    }

    #[test]
    fn jito_bundle_dispatcher_routes_supported_signed_wire_and_reports_bundle() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&simulation_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        assert!(sealed_tx.size_bytes <= 1_232);
        let plan = test_plan();
        let outcome = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("supported bundle");
        match outcome {
            ExecutionOutcome::BundleSubmitted {
                bundle_id,
                signature,
                units_consumed,
            } => {
                assert_eq!(bundle_id, "bundle-abc");
                assert_eq!(signature, Signature::from([7u8; 64]).to_string());
                assert_eq!(units_consumed, 100);
            }
            _ => panic!("supported transaction must route through Jito bundle dispatcher"),
        }
        assert_eq!(simulation_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "no direct RPC fallback"
        );
    }

    struct FailingDispatcher {
        calls: Arc<AtomicUsize>,
    }

    impl BundleDispatcher for FailingDispatcher {
        fn dispatch(&self, _tx_b64: &str) -> ArbResult<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ArbError::Executor("all regions unreachable".into()))
        }
    }

    #[test]
    fn bundle_dispatch_failure_falls_back_to_rpc_same_signature() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
        let (composed, sealed_tx, signer_policy) = live_fixture();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&simulation_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_bundle_dispatcher(Box::new(FailingDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));
        let plan = test_plan();
        let outcome = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("bundle failure falls back to RPC with identical wire");
        match outcome {
            ExecutionOutcome::Submitted {
                signature,
                units_consumed,
            } => {
                assert_eq!(signature, Signature::from([7u8; 64]).to_string());
                assert_eq!(units_consumed, 100);
            }
            other => panic!("expected RPC fallback outcome, got {other:?}"),
        }
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(submit_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn executor_delegates_large_v1_to_size_aware_dispatcher() {
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let simulation_calls = Arc::new(AtomicUsize::new(0));
        let (composed, large_v1, signer_policy) = live_fixture_large();
        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::clone(&simulation_calls),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        assert!(large_v1.size_bytes > 1_232);
        assert!(large_v1.size_bytes <= arb_tx::TX_V1_MAX_SIZE);
        let plan = test_plan();
        let outcome = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &large_v1,
                None,
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("transport dispatcher decides whether DBI supports the full v1 wire");
        assert!(matches!(outcome, ExecutionOutcome::BundleSubmitted { .. }));
        assert_eq!(simulation_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "no silent RPC fallback"
        );
    }

    fn test_plan() -> ArbPlan {
        use arb_protocol_interface::{FlashLoanTerms, ProtocolQuote};
        use arb_types::{FeeLedger, QuoteProvenance, SwapForY};
        use solana_pubkey::Pubkey;

        let provenance = QuoteProvenance {
            slot: arb_types::Slot(1),
            provider: arb_types::ProviderId::new("test"),
            account_digests: vec![],
            computed_at_ns: UnixTimestampNs(0),
        };
        let quote = ProtocolQuote {
            amount_out: 1,
            consumed_input: 1,
            fee: 0,
            fee_mint: Pubkey::default(),
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: Pubkey::default(),
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: None,
            spot_price_x64: None,
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY::X_TO_Y,
            end_bin: None,
            traversed_aux_accounts: vec![],
            required_accounts: vec![],
            provenance: provenance.clone(),
        };
        let terms = FlashLoanTerms {
            principal: 1,
            repay_amount: 1,
            origination_fee: 0,
            mint: Pubkey::new_unique(),
            required_accounts: vec![],
            provenance,
        };
        ArbPlan {
            loop_def: arb_strategy::ArbLoop {
                flash_reserve: Pubkey::new_unique(),
                loan_mint: Pubkey::new_unique(),
                pool_a: Pubkey::new_unique(),
                pool_b: Pubkey::new_unique(),
            },
            loan_amount: 1,
            flash_terms: terms,
            leg_a: quote.clone(),
            leg_b: quote,
            leg_a_direction: arb_strategy::LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
            leg_b_direction: arb_strategy::LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
            total_repayment: 1,
            cost_lamports: 5_000,
            gross_profit_raw: 10,
            net_profit_raw: 9,
            fee_ledger: FeeLedger::new(),
            provenance: QuoteProvenance {
                slot: arb_types::Slot(1),
                provider: arb_types::ProviderId::new("test"),
                account_digests: vec![],
                computed_at_ns: UnixTimestampNs(0),
            },
        }
    }

    fn test_composed() -> ComposedFlashArb {
        ComposedFlashArb {
            instructions: vec![],
            borrow_index: 0,
            priority_fee_lamports: 0,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        }
    }

    fn empty_view() -> SnapshotView {
        let key = solana_pubkey::Pubkey::new_unique();
        SnapshotView::new(
            arb_types::ClockContext {
                slot: arb_types::Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            std::collections::HashMap::from([(
                key,
                arb_types::AccountSnapshot {
                    pubkey: key,
                    owner: solana_pubkey::Pubkey::new_unique(),
                    data: Arc::from(&[0u8; 8][..]),
                    slot: arb_types::Slot(1),
                    write_version: arb_types::WriteVersion(1),
                    provider: arb_types::ProviderId::new("test"),
                    received_at_ns: UnixTimestampNs(0),
                },
            )]),
        )
    }

    #[test]
    fn jito_dispatch_races_regions_and_first_success_wins() {
        use std::io::{Read, Write};
        fn serve_once(
            listener: TcpListener,
            delay_ms: u64,
            bundle_id: &'static str,
        ) -> thread::JoinHandle<()> {
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while request.len() < body_start + content_length {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                if delay_ms > 0 {
                    thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                let body = json!({"jsonrpc":"2.0","id":1,"result":bundle_id}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            })
        }

        let slow_listener = TcpListener::bind("127.0.0.1:0").expect("bind slow");
        let slow_url = format!("http://{}", slow_listener.local_addr().unwrap());
        let fast_listener = TcpListener::bind("127.0.0.1:0").expect("bind fast");
        let fast_url = format!("http://{}", fast_listener.local_addr().unwrap());
        let slow_handle = serve_once(slow_listener, 1_500, "bundle-slow");
        let fast_handle = serve_once(fast_listener, 0, "bundle-fast");

        let dispatcher = JitoBundleDispatcher::new(slow_url).with_fallback_urls(vec![fast_url]);
        let tx_b64 = BASE64.encode(vec![0x81u8; 200]);
        let started = std::time::Instant::now();
        let bundle_id = dispatcher
            .dispatch_bundle(std::slice::from_ref(&tx_b64.as_str()))
            .expect("fast fallback region wins the race");
        let elapsed = started.elapsed();
        assert_eq!(bundle_id, "bundle-fast");
        assert!(
            elapsed < std::time::Duration::from_millis(1_200),
            "parallel dispatch must not wait for the slow primary: {elapsed:?}"
        );
        fast_handle.join().unwrap();
        slow_handle.join().unwrap();
    }

    #[test]
    fn jito_bundle_rejects_empty_and_over_five_txs_and_parses_tip_and_statuses() {
        let dispatcher = JitoBundleDispatcher::new("http://127.0.0.1:9".into());
        assert!(dispatcher.dispatch_bundle(&[]).is_err());
        let tx_b64 = BASE64.encode(vec![0x81u8; 200]);
        let six = vec![tx_b64.as_str(); 6];
        let err = dispatcher.dispatch_bundle(&six).unwrap_err();
        assert!(err.to_string().contains("exceeding max 5"), "{err}");

        let tip_key = solana_pubkey::Pubkey::new_unique();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while request.len() < body_start + content_length {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                let body = match idx {
                    0 => json!({"jsonrpc":"2.0","id":1,"result":[tip_key.to_string()]}).to_string(),
                    1 => json!({"jsonrpc":"2.0","id":1,"result":"bundle-5-ok"}).to_string(),
                    _ => json!({"jsonrpc":"2.0","id":1,"result":{"value":[{"bundle_id":"bundle-5-ok","confirmation_status":"finalized","slot":42,"err":null,"transactions":["sig1"]}]}}).to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let live = JitoBundleDispatcher::new(format!("http://{addr}"));
        let tips = live.get_tip_accounts().expect("tip accounts");
        assert_eq!(tips, vec![tip_key]);

        let two = vec![tx_b64.as_str(); 2];
        let id = live.dispatch_bundle(&two).expect("2-tx bundle");
        assert_eq!(id, "bundle-5-ok");

        let statuses = live
            .get_bundle_statuses(&["bundle-5-ok"])
            .expect("statuses");
        assert_eq!(statuses.len(), 1);
        assert_eq!(
            statuses[0].confirmation_status.as_deref(),
            Some("finalized")
        );
        assert_eq!(statuses[0].slot, Some(42));
        handle.join().unwrap();
    }

    #[test]
    fn jito_rate_limiter_enforces_min_interval_and_429_cooldown() {
        let limiter = JitoRateLimiter::new(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(2),
        );
        let ny = "https://ny.mainnet.block-engine.jito.wtf/api/v1/bundles";
        let ams = "https://amsterdam.mainnet.block-engine.jito.wtf/api/v1/bundles";

        limiter.acquire(ny).expect("first NY call succeeds");
        let err = limiter
            .acquire(ny)
            .expect_err("immediate second NY call must be rate-limited");
        assert!(err.to_string().contains("rate limit"), "{err}");

        limiter
            .acquire(ams)
            .expect("different region has independent 1 req/s budget");
        limiter.record_rate_limited(ams);
        assert!(limiter.acquire(ams).is_err());
    }

    #[test]
    fn jito_query_bundle_statuses_chunks_more_than_five_ids() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock jito");
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for expected_len in [5usize, 2usize] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                let body_start = loop {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = std::str::from_utf8(&request[..body_start]).unwrap();
                let content_length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap();
                while request.len() < body_start + content_length {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                let parsed: serde_json::Value =
                    serde_json::from_slice(&request[body_start..]).unwrap();
                let ids = parsed["params"][0].as_array().unwrap();
                assert_eq!(ids.len(), expected_len);
                let values: Vec<serde_json::Value> = ids
                    .iter()
                    .map(|id| {
                        json!({
                            "bundle_id": id.as_str().unwrap(),
                            "confirmation_status": "confirmed",
                            "slot": 100,
                            "err": null,
                            "transactions": ["sig"]
                        })
                    })
                    .collect();
                let body = json!({"jsonrpc":"2.0","id":1,"result":{"value":values}}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let live = JitoBundleDispatcher::new(format!("http://{addr}"));
        let ids = ["b1", "b2", "b3", "b4", "b5", "b6", "b7"];
        let statuses = live.get_bundle_statuses(&ids).expect("chunked statuses");
        assert_eq!(statuses.len(), 7);
        assert_eq!(statuses[6].bundle_id, "b7");
        handle.join().unwrap();
    }

    #[test]
    fn block_engine_dispatch_sends_optional_x_jito_auth_header() {
        let tx_b64 = BASE64.encode([0x81u8; 100]);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock jito");
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            let body_start = loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = std::str::from_utf8(&request[..body_start])
                .unwrap()
                .to_ascii_lowercase();
            let content_length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    (name.trim() == "content-length")
                        .then(|| value.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while request.len() < body_start + content_length {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            assert!(
                headers.contains("x-jito-auth: be-secret-uuid"),
                "missing x-jito-auth header: {headers}"
            );
            let body = json!({"jsonrpc":"2.0","id":1,"result":"bundle-auth-ok"}).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let live = JitoBundleDispatcher::new(format!("http://{addr}"))
            .with_block_engine_auth("be-secret-uuid");
        let id = live.dispatch(&tx_b64).expect("authenticated dispatch");
        assert_eq!(id, "bundle-auth-ok");
        handle.join().unwrap();
    }

    fn dual_envelope_fixtures() -> (
        ComposedFlashArb,
        SealedV1,
        ComposedFlashArb,
        SealedV1,
        arb_tx::SignerPolicy,
    ) {
        use arb_tx::{seal_message_v1, TxConstraints, V1Budget, TX_V1_MAX_SIZE};
        use solana_instruction::{AccountMeta, Instruction};

        let payer = solana_pubkey::Pubkey::new_unique();
        let tip = solana_pubkey::Pubkey::new_unique();
        let prog = solana_pubkey::Pubkey::new_unique();
        let swap_ix = Instruction::new_with_bytes(
            prog,
            &[1, 2, 3],
            vec![AccountMeta::new_readonly(payer, true)],
        );
        let tip_ix = solana_sdk::system_instruction::transfer(&payer, &tip, 1_000);
        let primary_ixs = vec![swap_ix.clone(), tip_ix];
        let fallback_ixs = vec![swap_ix];

        let budget = V1Budget {
            compute_unit_limit: 100_000,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
            priority_fee_lamports: 10_000,
            heap_size: None,
        };
        let constraints = TxConstraints {
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            max_message_size: TX_V1_MAX_SIZE,
        };
        let bh = solana_sdk::hash::Hash::new_unique();
        let primary_sealed =
            seal_message_v1(&payer, &primary_ixs, &budget, bh, &constraints).expect("primary seal");
        let fallback_sealed = seal_message_v1(&payer, &fallback_ixs, &budget, bh, &constraints)
            .expect("fallback seal");

        let primary_composed = ComposedFlashArb {
            instructions: primary_ixs,
            borrow_index: 0,
            priority_fee_lamports: 10_000,
            tip_lamports: 1_000,
            network_fee_lamports: 5_000,
        };
        let fallback_composed = ComposedFlashArb {
            instructions: fallback_ixs,
            borrow_index: 0,
            priority_fee_lamports: 10_000,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        };
        let signer_policy = arb_tx::SignerPolicy {
            allowed_programs: vec![prog],
            allowed_tip_accounts: vec![tip],
            max_tx_value_lamports: 1_000_000,
            max_priority_fee_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
        };
        (
            primary_composed,
            primary_sealed,
            fallback_composed,
            fallback_sealed,
            signer_policy,
        )
    }

    struct HashDerivedSubmitter {
        submit_calls: Arc<AtomicUsize>,
        submitted_wires: std::sync::Mutex<Vec<String>>,
    }

    impl HashDerivedSubmitter {
        fn new() -> Self {
            Self {
                submit_calls: Arc::new(AtomicUsize::new(0)),
                submitted_wires: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Submitter for HashDerivedSubmitter {
        fn signed_wire(
            &self,
            _admitted: &AdmittedExecution,
            sealed: &SealedV1,
        ) -> ArbResult<String> {
            let mut wire = sealed.unsigned_wire();
            let hash = solana_sdk::hash::hash(&wire).to_bytes();
            let mut sig = [0u8; 64];
            sig[..32].copy_from_slice(&hash);
            sig[32..].copy_from_slice(&hash);
            let count = usize::from(sealed.num_signatures);
            let start = wire.len().saturating_sub(count * 64);
            let (sig_chunks, _) = wire[start..].as_chunks_mut::<64>();
            for chunk in sig_chunks {
                chunk.copy_from_slice(&sig);
            }
            Ok(BASE64.encode(wire))
        }

        fn submit(&self, _admitted: &AdmittedExecution, sealed: &SealedV1) -> ArbResult<Signature> {
            self.submit_calls.fetch_add(1, Ordering::SeqCst);
            let hash = solana_sdk::hash::hash(&sealed.unsigned_wire()).to_bytes();
            let mut sig = [0u8; 64];
            sig[..32].copy_from_slice(&hash);
            sig[32..].copy_from_slice(&hash);
            Ok(Signature::from(sig))
        }

        fn submit_signed_wire(
            &self,
            admitted: &AdmittedExecution,
            sealed: &SealedV1,
            wire_b64: &str,
        ) -> ArbResult<Signature> {
            self.submitted_wires
                .lock()
                .unwrap()
                .push(wire_b64.to_string());
            self.submit(admitted, sealed)
        }
    }

    struct RecordingIntentSink {
        before_sigs: std::sync::Mutex<Vec<String>>,
        bundle_calls: Arc<AtomicUsize>,
    }

    impl RecordingIntentSink {
        fn new() -> Self {
            Self {
                before_sigs: std::sync::Mutex::new(Vec::new()),
                bundle_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl SubmissionIntentSink for RecordingIntentSink {
        fn before_dispatch(&self, signature: &str) -> ArbResult<()> {
            self.before_sigs.lock().unwrap().push(signature.to_string());
            Ok(())
        }

        fn after_bundle_dispatch(&self, _signature: &str, _bundle_id: &str) -> ArbResult<()> {
            self.bundle_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) {
        let mut request = Vec::new();
        let mut buffer = [0u8; 2048];
        let body_start = loop {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0);
            request.extend_from_slice(&buffer[..read]);
            if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = std::str::from_utf8(&request[..body_start])
            .unwrap()
            .to_ascii_lowercase();
        let content_length: usize = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                (name.trim() == "content-length")
                    .then(|| value.trim().parse().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while request.len() < body_start + content_length {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0);
            request.extend_from_slice(&buffer[..read]);
        }
    }

    #[test]
    fn deterministic_pre_accept_jito_error_submits_and_journals_tip_free_fallback() {
        let (primary_composed, primary_sealed, fallback_composed, fallback_sealed, signer_policy) =
            dual_envelope_fixtures();

        // Local mock Jito server returning HTTP 429 (deterministic pre-accept rejection).
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock jito");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let body = r#"{"error":"rate limited"}"#;
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let sink = Arc::new(RecordingIntentSink::new());
        let submitter = HashDerivedSubmitter::new();
        let submit_calls = Arc::clone(&submitter.submit_calls);
        let plan = test_plan();

        let primary_hash = solana_sdk::hash::hash(&primary_sealed.unsigned_wire()).to_bytes();
        let mut expected_primary_sig_bytes = [0u8; 64];
        expected_primary_sig_bytes[..32].copy_from_slice(&primary_hash);
        expected_primary_sig_bytes[32..].copy_from_slice(&primary_hash);
        let expected_primary_sig = Signature::from(expected_primary_sig_bytes).to_string();

        let fallback_hash = solana_sdk::hash::hash(&fallback_sealed.unsigned_wire()).to_bytes();
        let mut expected_fallback_sig_bytes = [0u8; 64];
        expected_fallback_sig_bytes[..32].copy_from_slice(&fallback_hash);
        expected_fallback_sig_bytes[32..].copy_from_slice(&fallback_hash);
        let expected_fallback_sig = Signature::from(expected_fallback_sig_bytes).to_string();
        assert_ne!(expected_primary_sig, expected_fallback_sig);

        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(submitter)),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_submission_intent_sink(Arc::clone(&sink) as Arc<dyn SubmissionIntentSink>)
        .with_bundle_dispatcher(Box::new(JitoBundleDispatcher::new(format!(
            "http://{addr}/api/v1/bundles"
        ))));

        let outcome = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &primary_composed,
                &primary_sealed,
                Some(FallbackEnvelope {
                    composed: &fallback_composed,
                    sealed: &fallback_sealed,
                }),
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("deterministic pre-accept Jito 429 must submit tip-free fallback");
        handle.join().unwrap();

        match outcome {
            ExecutionOutcome::Submitted {
                signature,
                units_consumed,
            } => {
                assert_eq!(signature, expected_fallback_sig);
                assert_eq!(units_consumed, 100);
            }
            other => panic!("expected tip-free Submitted outcome, got {other:?}"),
        }
        assert_eq!(submit_calls.load(Ordering::SeqCst), 1);
        assert_eq!(sink.bundle_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            *sink.before_sigs.lock().unwrap(),
            vec![expected_primary_sig, expected_fallback_sig]
        );
    }

    #[test]
    fn ambiguous_jito_timeout_fails_closed_without_submitting_second_signature() {
        let (primary_composed, primary_sealed, fallback_composed, fallback_sealed, signer_policy) =
            dual_envelope_fixtures();

        // Region 1 returns deterministic HTTP 400; Region 2 accepts and closes
        // without an HTTP response (ambiguous connection reset after write).
        // Racing both must classify as AmbiguousInflight and fail closed.
        let det_listener = TcpListener::bind("127.0.0.1:0").expect("bind det");
        let det_addr = det_listener.local_addr().unwrap();
        let det_handle = thread::spawn(move || {
            let (mut stream, _) = det_listener.accept().unwrap();
            read_http_request(&mut stream);
            let body = r#"{"error":"bad request"}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let amb_listener = TcpListener::bind("127.0.0.1:0").expect("bind amb");
        let amb_addr = amb_listener.local_addr().unwrap();
        let amb_handle = thread::spawn(move || {
            let (mut stream, _) = amb_listener.accept().unwrap();
            read_http_request(&mut stream);
            drop(stream);
        });

        let sink = Arc::new(RecordingIntentSink::new());
        let submitter = HashDerivedSubmitter::new();
        let submit_calls = Arc::clone(&submitter.submit_calls);
        let plan = test_plan();

        let primary_hash = solana_sdk::hash::hash(&primary_sealed.unsigned_wire()).to_bytes();
        let mut expected_primary_sig_bytes = [0u8; 64];
        expected_primary_sig_bytes[..32].copy_from_slice(&primary_hash);
        expected_primary_sig_bytes[32..].copy_from_slice(&primary_hash);
        let expected_primary_sig = Signature::from(expected_primary_sig_bytes).to_string();

        let dispatcher = JitoBundleDispatcher::new(format!("http://{det_addr}/api/v1/bundles"))
            .with_fallback_urls(vec![format!("http://{amb_addr}/api/v1/bundles")]);

        let exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(submitter)),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy)
        .with_submission_intent_sink(Arc::clone(&sink) as Arc<dyn SubmissionIntentSink>)
        .with_bundle_dispatcher(Box::new(dispatcher));

        let err = exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &primary_composed,
                &primary_sealed,
                Some(FallbackEnvelope {
                    composed: &fallback_composed,
                    sealed: &fallback_sealed,
                }),
                &live_pool_statuses(&plan),
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect_err("ambiguous inflight Jito failure must fail closed");
        det_handle.join().unwrap();
        amb_handle.join().unwrap();

        assert!(
            err.to_string().contains("ambiguous inflight"),
            "unexpected error: {err}"
        );
        assert_eq!(
            submit_calls.load(Ordering::SeqCst),
            0,
            "fail-closed must not submit a second signature"
        );
        assert_eq!(
            *sink.before_sigs.lock().unwrap(),
            vec![expected_primary_sig],
            "fallback signature must never be journaled on ambiguous timeout"
        );
    }

    #[test]
    fn live_submit_rejected_when_any_pool_adapter_is_not_live_approved_while_simulate_only_succeeds(
    ) {
        use arb_protocol_interface::AdapterVerificationStatus;

        let (composed, sealed_tx, signer_policy) = live_fixture();
        let plan = test_plan();
        let mixed_statuses = [
            (
                plan.loop_def.pool_a,
                AdapterVerificationStatus::LiveApproved,
            ),
            (
                plan.loop_def.pool_b,
                AdapterVerificationStatus::ReferenceTested,
            ),
        ];

        // LiveSubmit must reject ReferenceTested (and Unverified) adapters before signing/dispatch.
        let submit_calls = Arc::new(AtomicUsize::new(0));
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let live_exec = Executor::new(
            policy(AppMode::Canary, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy.clone())
        .with_bundle_dispatcher(Box::new(MockDispatcher {
            calls: Arc::clone(&dispatch_calls),
        }));

        let err = live_exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &mixed_statuses,
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect_err("non-LiveApproved adapter must be blocked on LiveSubmit");
        assert!(err.to_string().contains("not live-eligible"), "{err}");
        assert_eq!(submit_calls.load(Ordering::SeqCst), 0);
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);

        // SimulateOnly (Shadow) must succeed for Unverified and ReferenceTested adapters.
        let unverified_statuses = [
            (plan.loop_def.pool_a, AdapterVerificationStatus::Unverified),
            (
                plan.loop_def.pool_b,
                AdapterVerificationStatus::ReferenceTested,
            ),
        ];
        let shadow_exec = Executor::new(
            policy(AppMode::Shadow, true),
            Box::new(MockSimulator {
                units: 100,
                fail: false,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Some(Box::new(MockSubmitter {
                calls: Arc::clone(&submit_calls),
            })),
            KillSwitch::new(),
        )
        .with_signer_policy(signer_policy);

        let outcome = shadow_exec
            .execute(
                &plan,
                &empty_view(),
                1,
                &composed,
                &sealed_tx,
                None,
                &unverified_statuses,
                &blockhash_ctx(),
                1,
                &risk(),
                None,
            )
            .expect("SimulateOnly must allow Unverified and ReferenceTested adapters");
        assert!(matches!(outcome, ExecutionOutcome::SimulatedOnly { .. }));
        assert_eq!(submit_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn jito_query_bundle_statuses_rotates_across_fallback_urls() {
        let primary_listener = TcpListener::bind("127.0.0.1:0").expect("bind primary");
        let primary_addr = primary_listener.local_addr().unwrap();
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let primary_hits_srv = Arc::clone(&primary_hits);
        let primary_handle = thread::spawn(move || {
            // Primary returns 429 on the first call, then succeeds on a later rotated call.
            for idx in 0..2 {
                let (mut stream, _) = primary_listener.accept().unwrap();
                read_http_request(&mut stream);
                primary_hits_srv.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    let body = r#"{"error":"rate limited"}"#;
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {"value": [{
                            "bundle_id": "b-inflight",
                            "status": "Landed",
                            "landed_slot": 77,
                            "err": null,
                            "transactions": ["sig-b"]
                        }]}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        });

        let fallback_listener = TcpListener::bind("127.0.0.1:0").expect("bind fallback");
        let fallback_addr = fallback_listener.local_addr().unwrap();
        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let fallback_hits_srv = Arc::clone(&fallback_hits);
        let fallback_handle = thread::spawn(move || {
            let (mut stream, _) = fallback_listener.accept().unwrap();
            read_http_request(&mut stream);
            fallback_hits_srv.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"value": [{
                    "bundle_id": "b-primary-429",
                    "confirmation_status": "confirmed",
                    "slot": 55,
                    "err": null,
                    "transactions": ["sig-a"]
                }]}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let dispatcher = JitoBundleDispatcher::new(format!("http://{primary_addr}/api/v1/bundles"))
            .with_fallback_urls(vec![format!("http://{fallback_addr}/api/v1/bundles")]);

        // First query starts on primary (429) and rotates to fallback (200).
        let first = dispatcher
            .get_bundle_statuses(&["b-primary-429"])
            .expect("fallback URL must satisfy status query when primary returns 429");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].bundle_id, "b-primary-429");
        assert_eq!(first[0].slot, Some(55));

        // Second query cursor rotates cleanly back across endpoints.
        let second = dispatcher
            .get_inflight_bundle_statuses(&["b-inflight"])
            .expect("rotated inflight status query succeeds");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].bundle_id, "b-inflight");
        assert_eq!(second[0].slot, Some(77));

        primary_handle.join().unwrap();
        fallback_handle.join().unwrap();
        assert_eq!(primary_hits.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);
    }
}
