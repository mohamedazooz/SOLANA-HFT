use crate::capabilities::{capabilities_for_url, Support};
use crate::probe::redact_url;
use crate::quota::{QuotaManager, QuotaReservation};
use arb_errors::{ArbError, ArbResult, ProviderError};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tracing::warn;

#[derive(Debug, Clone)]
/// Timeout and endpoint-cooldown policy for [`PooledRpcTransport`].
pub struct RpcTransportPolicy {
    /// Global per-request timeout applied to the pooled HTTP agent.
    pub request_timeout: Duration,
    /// Consecutive failures after which an endpoint enters cooldown. A
    /// rate-limit response always cools down immediately, regardless.
    pub max_failures_before_cooldown: u32,
    /// Duration an endpoint stays out of rotation once it cools down.
    /// Rate-limit cooldowns last at least this long (and at least 5 seconds,
    /// or an explicit `Retry-After` delay when longer).
    pub cooldown: Duration,
}

impl Default for RpcTransportPolicy {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            max_failures_before_cooldown: 3,
            cooldown: Duration::from_millis(1_000),
        }
    }
}

#[derive(Debug, Default)]
struct EndpointHealth {
    consecutive_failures: u32,
    unavailable_until_ms: u64,
    rate_limited: bool,
}

/// Connection-pooled JSON-RPC client with ordered endpoint failover, health
/// cooldown tracking, and optional proactive quota management (unifies
/// `arb-provider`, bot `rpc_call`, and scanner).
///
/// Failover correctness (ADR 0007):
/// - HTTP 429 is a typed error carrying the parsed `Retry-After` delay.
/// - An endpoint in active cooldown is never retried, in any failover path.
/// - When quota management is enabled, quota is reserved atomically before
///   each attempt and consumed conservatively on ambiguous outcomes.
pub struct PooledRpcTransport {
    agent: ureq::Agent,
    endpoints: Vec<String>,
    health: Mutex<Vec<EndpointHealth>>,
    policy: RpcTransportPolicy,
    quota: Option<QuotaManager>,
}

impl PooledRpcTransport {
    /// Create a transport over `endpoints` without quota management.
    /// Rejects an empty endpoint list.
    pub fn new(endpoints: Vec<String>, policy: RpcTransportPolicy) -> ArbResult<Self> {
        Self::build(endpoints, policy, None)
    }

    /// Builds a transport with proactive per-provider/per-method quota
    /// management. Providers without verified quota data use the conservative
    /// assumption policy from [`QuotaManager`].
    pub fn new_quota_managed(
        endpoints: Vec<String>,
        policy: RpcTransportPolicy,
        quota: QuotaManager,
    ) -> ArbResult<Self> {
        Self::build(endpoints, policy, Some(quota))
    }

    fn build(
        endpoints: Vec<String>,
        policy: RpcTransportPolicy,
        quota: Option<QuotaManager>,
    ) -> ArbResult<Self> {
        let cleaned: Vec<String> = endpoints
            .into_iter()
            .filter(|u| !u.trim().is_empty())
            .collect();
        if cleaned.is_empty() {
            return Err(ArbError::Provider(ProviderError::NoProvider));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(policy.request_timeout))
            // Handle HTTP error statuses structurally so 429 and Retry-After
            // are typed instead of string-matched.
            .http_status_as_error(false)
            .build()
            .into();
        let health = (0..cleaned.len())
            .map(|_| EndpointHealth::default())
            .collect();
        Ok(Self {
            agent,
            endpoints: cleaned,
            health: Mutex::new(health),
            policy,
            quota,
        })
    }

    /// Configured endpoint URLs in failover order, with blank entries
    /// removed at construction.
    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Remaining cooldown in milliseconds for an endpoint, if cooling down.
    fn cooldown_retry_after(&self, idx: usize, now_ms: u64) -> Option<u64> {
        let guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let health = guard.get(idx)?;
        if health.unavailable_until_ms > now_ms {
            Some(health.unavailable_until_ms - now_ms)
        } else {
            None
        }
    }

    fn is_rate_limited_cooldown(&self, idx: usize) -> bool {
        let guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(idx).is_some_and(|h| h.rate_limited)
    }

    fn cooldown_error(&self, idx: usize, retry_after_ms: u64) -> ArbError {
        if self.is_rate_limited_cooldown(idx) {
            ArbError::Provider(ProviderError::RateLimited {
                retry_after_ms: Some(retry_after_ms),
            })
        } else {
            ArbError::Provider(ProviderError::Unhealthy(redact_url(&self.endpoints[idx])))
        }
    }

    fn mark_success(&self, idx: usize) {
        let mut guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(h) = guard.get_mut(idx) {
            h.consecutive_failures = 0;
            h.unavailable_until_ms = 0;
            h.rate_limited = false;
        }
    }

    fn mark_failure(&self, idx: usize, err: &ArbError) {
        let (rate_limited, retry_after_ms) = match err {
            ArbError::Provider(ProviderError::RateLimited { retry_after_ms }) => {
                (true, *retry_after_ms)
            }
            _ => (false, None),
        };
        let mut guard = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(h) = guard.get_mut(idx) {
            h.consecutive_failures = h.consecutive_failures.saturating_add(1);
            if rate_limited
                || h.consecutive_failures >= self.policy.max_failures_before_cooldown.max(1)
            {
                let cooldown = if rate_limited {
                    // A 429 always cools down immediately; an explicit
                    // Retry-After header extends it when longer.
                    let header = retry_after_ms
                        .map(Duration::from_millis)
                        .unwrap_or_default();
                    self.policy.cooldown.max(Duration::from_secs(5)).max(header)
                } else {
                    self.policy.cooldown
                };
                h.unavailable_until_ms = Self::now_ms().saturating_add(cooldown.as_millis() as u64);
                h.rate_limited = rate_limited;
                warn!(
                    endpoint = %redact_url(&self.endpoints[idx]),
                    failures = h.consecutive_failures,
                    rate_limited,
                    "pooled rpc endpoint entered cooldown; failing over immediately"
                );
            }
        }
    }

    /// Explicitly does the provider rule out this method? Only an documented
    /// `Unsupported` blocks; `Unknown` passes to the conservative quota path.
    fn method_unsupported(&self, url: &str, method: &str) -> bool {
        capabilities_for_url(url)
            .is_some_and(|caps| caps.supports_method(method) == Support::Unsupported)
    }

    /// Calls a single explicit URL using the shared connection pool.
    pub fn call_url(&self, url: &str, method: &str, params: Value) -> ArbResult<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": with_v1_read_support(method, params),
        });
        self.call_url_body(url, method, &body)
    }

    fn call_url_body(&self, url: &str, method: &str, body: &Value) -> ArbResult<Value> {
        let response = self
            .agent
            .post(url)
            .header("content-type", "application/json")
            .send_json(body)
            .map_err(|e| {
                let msg = e.to_string().replace(url, &redact_url(url));
                ArbError::Provider(ProviderError::Transport(format!("{method}: {msg}")))
            })?;
        let status = response.status();
        if status == 429 {
            let retry_after_ms = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(parse_retry_after_seconds)
                .map(|secs| secs.saturating_mul(1_000));
            return Err(ArbError::Provider(ProviderError::RateLimited {
                retry_after_ms,
            }));
        }
        if !status.is_success() {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "{method}: http status {}",
                status
            ))));
        }
        let value: Value = response.into_body().read_json().map_err(|e| {
            let msg = e.to_string().replace(url, &redact_url(url));
            ArbError::Provider(ProviderError::Transport(format!("{method}: {msg}")))
        })?;
        if let Some(err) = value.get("error") {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "{method}: rpc error {err}"
            ))));
        }
        value.get("result").cloned().ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(format!(
                "{method}: response missing result"
            )))
        })
    }

    /// Calls `method` across healthy endpoints with automatic failover.
    ///
    /// Hard gates applied before every attempt, in order: endpoint cooldown,
    /// documented method support, and atomic quota reservation. An endpoint
    /// in cooldown is never retried — there is no last-resort pass that
    /// bypasses cooldowns (ADR 0007).
    ///
    /// Non-idempotent methods (`sendTransaction`) are single-attempt: once a
    /// network attempt has been made, its outcome — success or ambiguous
    /// failure (timeout after the request reached the wire) — is final and
    /// is never blind-retried on the next endpoint (O-001). A resubmitted
    /// signed transaction risks duplicate execution. Callers reconcile by
    /// signature instead (the submission journal is persisted before
    /// dispatch). Endpoint *selection* failures before any byte is sent
    /// (cooldown, quota exhaustion, unsupported method) still advance to
    /// the next healthy endpoint.
    pub fn call_with_failover(&self, method: &str, params: Value) -> ArbResult<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": with_v1_read_support(method, params),
        });
        let now = Self::now_ms();
        let mut last_err = None;
        for (idx, url) in self.endpoints.iter().enumerate() {
            if let Some(retry_after_ms) = self.cooldown_retry_after(idx, now) {
                last_err = Some(self.cooldown_error(idx, retry_after_ms));
                continue;
            }
            if self.method_unsupported(url, method) {
                continue;
            }
            let reservation: Option<QuotaReservation<'_>> = match &self.quota {
                Some(quota) => {
                    let provider = redact_url(url);
                    match quota.reserve(&provider, method, 1, now) {
                        Ok(reservation) => Some(reservation),
                        Err(err) => {
                            last_err = Some(err);
                            continue;
                        }
                    }
                }
                None => None,
            };
            match self.call_url_body(url, method, &body) {
                Ok(val) => {
                    if let Some(reservation) = reservation {
                        reservation.commit();
                    }
                    self.mark_success(idx);
                    return Ok(val);
                }
                Err(err) => {
                    // Ambiguous outcome (e.g. timeout after send): the quota is
                    // kept consumed — the conservative choice.
                    if let Some(reservation) = reservation {
                        reservation.commit();
                    }
                    self.mark_failure(idx, &err);
                    if method == "sendTransaction" {
                        // Single-attempt policy (O-001): the signed bytes may
                        // already have reached the cluster. Never dispatch
                        // them again to another endpoint; the caller
                        // reconciles the pre-dispatch journal entry by
                        // signature.
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or(ArbError::Provider(ProviderError::NoProvider)))
    }

    /// Unified Transaction v1 simulation across the pooled endpoints (P1).
    pub fn simulate_v1_wire(
        &self,
        unsigned_wire_b64: &str,
        commitment: &str,
        inner_instructions: bool,
    ) -> ArbResult<Value> {
        self.simulate_v1_wire_with_accounts(unsigned_wire_b64, commitment, inner_instructions, &[])
    }

    /// Simulate a Transaction v1 message and optionally return selected
    /// post-simulation accounts for balance reconciliation. Account return is
    /// diagnostic only and never changes the transaction or submission path.
    pub fn simulate_v1_wire_with_accounts(
        &self,
        unsigned_wire_b64: &str,
        commitment: &str,
        inner_instructions: bool,
        account_addresses: &[String],
    ) -> ArbResult<Value> {
        let mut config = json!({
            "sigVerify": false,
            "replaceRecentBlockhash": true,
            "encoding": "base64",
            "commitment": commitment,
            "innerInstructions": inner_instructions
        });
        if !account_addresses.is_empty() {
            config["accounts"] = json!({
                "encoding": "base64",
                "addresses": account_addresses
            });
        }
        let result =
            self.call_with_failover("simulateTransaction", json!([unsigned_wire_b64, config]))?;
        result.get("value").cloned().ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "simulateTransaction: response missing value".to_string(),
            ))
        })
    }
}

/// Highest transaction version this workspace reads (SIMD-0385 Transaction
/// V1). Mirrors `arb_tx::MAX_SUPPORTED_TRANSACTION_VERSION` (kept as a
/// literal here to avoid an `arb-provider -> arb-tx` dependency edge for a
/// read-side RPC option).
pub const MAX_SUPPORTED_TRANSACTION_VERSION: u8 = 1;

/// Ensure transaction-reading RPC methods request V1 support.
///
/// `getTransaction` and `getBlock` reject V1 transactions with `-32015`
/// unless `maxSupportedTransactionVersion` covers them. This transport is
/// otherwise method-agnostic (callers pass params verbatim), so the option
/// is injected here when absent:
///
/// - `[id]` -> `[id, {"maxSupportedTransactionVersion": 1}]`
/// - `[id, {...}]` -> the option is added to the config object
/// - an explicit caller value (including `0`) is always respected
/// - non-array params, or a non-object second element, are left untouched
///   (malformed caller input stays the caller's error, never rewritten)
/// - all other methods (including `simulateTransaction`/`sendTransaction`,
///   where the option is not valid) pass through unchanged
pub fn with_v1_read_support(method: &str, params: Value) -> Value {
    if !matches!(method, "getTransaction" | "getBlock") {
        return params;
    }
    let mut params = params;
    let Some(arr) = params.as_array_mut() else {
        return params;
    };
    match arr.len() {
        0 => params,
        1 => {
            arr.push(json!({
                "maxSupportedTransactionVersion": MAX_SUPPORTED_TRANSACTION_VERSION
            }));
            params
        }
        _ => {
            if let Some(config) = arr[1].as_object_mut() {
                config
                    .entry("maxSupportedTransactionVersion")
                    .or_insert_with(|| json!(MAX_SUPPORTED_TRANSACTION_VERSION));
            }
            params
        }
    }
}

/// Parses an HTTP `Retry-After` header in delta-seconds form. HTTP-date forms
/// are intentionally not parsed: without a date library they would be
/// guessed. Unparseable values yield `None` and the caller falls back to its
/// default cooldown.
fn parse_retry_after_seconds(header: &str) -> Option<u64> {
    header.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::{parse_retry_after_seconds, with_v1_read_support};
    use serde_json::json;

    #[test]
    fn v1_read_support_injected_for_get_transaction_and_get_block() {
        // Config object without the option gets it added; other keys kept.
        let out = with_v1_read_support(
            "getTransaction",
            json!(["sig", {"commitment": "finalized", "encoding": "jsonParsed"}]),
        );
        assert_eq!(out[1]["maxSupportedTransactionVersion"], 1);
        assert_eq!(out[1]["commitment"], "finalized");
        assert_eq!(out[1]["encoding"], "jsonParsed");
        // Bare [id] form gains a config object.
        let out = with_v1_read_support("getBlock", json!([42]));
        assert_eq!(out[1]["maxSupportedTransactionVersion"], 1);
    }

    #[test]
    fn v1_read_support_respects_explicit_caller_value() {
        let out = with_v1_read_support(
            "getTransaction",
            json!(["sig", {"maxSupportedTransactionVersion": 0}]),
        );
        assert_eq!(out[1]["maxSupportedTransactionVersion"], 0);
        let out = with_v1_read_support(
            "getTransaction",
            json!(["sig", {"maxSupportedTransactionVersion": 1}]),
        );
        assert_eq!(out[1]["maxSupportedTransactionVersion"], 1);
    }

    #[test]
    fn v1_read_support_leaves_other_methods_and_malformed_params_untouched() {
        for method in ["simulateTransaction", "sendTransaction", "getAccountInfo"] {
            let params = json!(["x", {"commitment": "finalized"}]);
            assert_eq!(with_v1_read_support(method, params.clone()), params);
        }
        // Non-object second element / non-array params are not rewritten.
        let params = json!(["sig", "not-an-object"]);
        assert_eq!(
            with_v1_read_support("getTransaction", params.clone()),
            params
        );
        let params = json!({"sig": "x"});
        assert_eq!(
            with_v1_read_support("getTransaction", params.clone()),
            params
        );
        let params = json!([]);
        assert_eq!(with_v1_read_support("getBlock", params.clone()), params);
    }

    #[test]
    fn retry_after_parses_delta_seconds_only() {
        assert_eq!(parse_retry_after_seconds("30"), Some(30));
        assert_eq!(parse_retry_after_seconds(" 12 "), Some(12));
        assert_eq!(
            parse_retry_after_seconds("Wed, 21 Oct 2015 07:28:00 GMT"),
            None
        );
        assert_eq!(parse_retry_after_seconds(""), None);
        assert_eq!(parse_retry_after_seconds("-5"), None);
    }
}
