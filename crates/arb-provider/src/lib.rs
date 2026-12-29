#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Provider abstraction: account fetching with health tracking and failover.
//!
//! Only ingestion/provider layers own external connections (AGENTS.md #4).

use arb_errors::{ArbError, ArbResult, ProviderError};
use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
use solana_pubkey::Pubkey;
use tracing::warn;

pub mod capabilities;
pub mod quota;
/// Connection-pooled JSON-RPC transport with endpoint failover, health cooldowns, and optional quota management.
pub mod rpc_transport;
pub use rpc_transport::{
    with_v1_read_support, PooledRpcTransport, RpcTransportPolicy, MAX_SUPPORTED_TRANSACTION_VERSION,
};

/// Fetches account snapshots and cluster clock context.
pub trait AccountFetcher: Send + Sync {
    /// Identity of this provider, stamped on every snapshot it returns and used in health/failover reporting.
    fn provider_id(&self) -> &ProviderId;

    /// Fetch current snapshots for `keys` from this provider alone.
    fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>>;

    /// Fetch this provider's current cluster clock context alone. Pair it with
    /// `fetch_accounts` from the same provider when slot coherence matters
    /// (see `fetch_clock_and_accounts`).
    fn fetch_clock(&self) -> ArbResult<ClockContext>;

    /// Fetch clock and account snapshots through the same provider instance.
    /// Providers with context-aware batch APIs should override this method.
    fn fetch_clock_and_accounts(
        &self,
        keys: &[Pubkey],
    ) -> ArbResult<(ClockContext, Vec<AccountSnapshot>)> {
        let clock = self.fetch_clock()?;
        let accounts = self.fetch_accounts(keys)?;
        Ok((clock, accounts))
    }
}

#[derive(Debug)]
struct HealthState {
    consecutive_failures: u32,
    unavailable_until_ms: u64,
}

impl HealthState {
    fn new() -> Self {
        Self {
            consecutive_failures: 0,
            unavailable_until_ms: 0,
        }
    }
}

const MAX_FAILURES_BEFORE_COOLDOWN: u32 = 3;
const COOLDOWN_MS: u64 = 1_000;

/// Ordered provider registry with health-based failover.
pub struct ProviderRegistry {
    providers: Vec<Box<dyn AccountFetcher>>,
    health: Vec<HealthState>,
    max_failures_before_cooldown: u32,
    cooldown_ms: u64,
}

impl ProviderRegistry {
    /// Create a registry with the default failure threshold and cooldown.
    /// Rejects an empty provider list.
    pub fn new(providers: Vec<Box<dyn AccountFetcher>>) -> ArbResult<Self> {
        Self::with_policy(providers, MAX_FAILURES_BEFORE_COOLDOWN, COOLDOWN_MS)
    }

    /// Create a registry with an explicit consecutive-failure threshold and
    /// cooldown in milliseconds. Rejects an empty provider list and clamps
    /// the failure threshold to at least 1.
    pub fn with_policy(
        providers: Vec<Box<dyn AccountFetcher>>,
        max_failures_before_cooldown: u32,
        cooldown_ms: u64,
    ) -> ArbResult<Self> {
        if providers.is_empty() {
            return Err(ArbError::Provider(ProviderError::NoProvider));
        }
        let health = providers.iter().map(|_| HealthState::new()).collect();
        Ok(Self {
            providers,
            health,
            max_failures_before_cooldown: max_failures_before_cooldown.max(1),
            cooldown_ms,
        })
    }

    /// Number of registered providers, including any currently cooling down.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// True when no providers are registered. Construction rejects empty
    /// lists, so a successfully built registry normally returns false here.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn mark_success(&mut self, idx: usize) {
        self.health[idx] = HealthState::new();
    }

    fn mark_failure(&mut self, idx: usize, err: &ArbError) {
        let rate_limited = err.is_rate_limited();
        let state = &mut self.health[idx];
        state.consecutive_failures += 1;
        if rate_limited || state.consecutive_failures >= self.max_failures_before_cooldown {
            let cooldown = if rate_limited {
                self.cooldown_ms.max(5_000)
            } else {
                self.cooldown_ms
            };
            state.unavailable_until_ms = Self::now_ms() + cooldown;
            warn!(
                provider = %self.providers[idx].provider_id(),
                failures = state.consecutive_failures,
                rate_limited,
                "provider cooled down immediately"
            );
        }
    }

    fn available(&self, idx: usize) -> bool {
        self.health[idx].unavailable_until_ms <= Self::now_ms()
    }

    /// Fetch accounts with failover; returns snapshots from the first healthy
    /// provider that answers.
    pub fn fetch_accounts(&mut self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
        for idx in 0..self.providers.len() {
            if !self.available(idx) {
                continue;
            }
            match self.providers[idx].fetch_accounts(keys) {
                Ok(snaps) => {
                    self.mark_success(idx);
                    return Ok(snaps);
                }
                Err(e) => {
                    warn!(
                        provider = %self.providers[idx].provider_id(),
                        error = %e,
                        "provider fetch failed; failing over"
                    );
                    self.mark_failure(idx, &e);
                }
            }
        }
        Err(ArbError::Provider(ProviderError::NoProvider))
    }

    /// Select one provider for both parts of a bootstrap/recovery snapshot.
    /// A provider is accepted only when its clock and account fetch both succeed;
    /// the registry never combines data from different providers.
    pub fn fetch_clock_and_accounts(
        &mut self,
        keys: &[Pubkey],
    ) -> ArbResult<(ClockContext, Vec<AccountSnapshot>)> {
        for idx in 0..self.providers.len() {
            if !self.available(idx) {
                continue;
            }
            match self.providers[idx].fetch_clock_and_accounts(keys) {
                Ok(bundle) => {
                    self.mark_success(idx);
                    return Ok(bundle);
                }
                Err(e) => {
                    warn!(
                        provider = %self.providers[idx].provider_id(),
                        error = %e,
                        "provider snapshot bundle failed; failing over without mixing providers"
                    );
                    self.mark_failure(idx, &e);
                }
            }
        }
        Err(ArbError::Provider(ProviderError::NoProvider))
    }

    /// Fetch the cluster clock from the first available provider that
    /// answers, failing over to the next provider on error.
    pub fn fetch_clock(&mut self) -> ArbResult<ClockContext> {
        for idx in 0..self.providers.len() {
            if !self.available(idx) {
                continue;
            }
            match self.providers[idx].fetch_clock() {
                Ok(clock) => {
                    self.mark_success(idx);
                    return Ok(clock);
                }
                Err(e) => {
                    warn!(
                        provider = %self.providers[idx].provider_id(),
                        error = %e,
                        "provider clock fetch failed; failing over"
                    );
                    self.mark_failure(idx, &e);
                }
            }
        }
        Err(ArbError::Provider(ProviderError::NoProvider))
    }
}

/// Build an [`AccountSnapshot`] from raw RPC-style parts.
pub fn snapshot_from_parts(
    pubkey: Pubkey,
    owner: Pubkey,
    data: Vec<u8>,
    slot: u64,
    write_version: u64,
    provider: ProviderId,
) -> AccountSnapshot {
    AccountSnapshot {
        pubkey,
        owner,
        data: data.into(),
        slot: Slot(slot),
        write_version: WriteVersion(write_version),
        provider,
        received_at_ns: UnixTimestampNs(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0),
        ),
    }
}

/// Read-only JSON-RPC endpoint health probe.
///
/// The probe only issues read methods (`getEpochInfo`, `getSlot`), so it needs
/// no signing material and cannot mutate cluster state. Provider API keys live
/// in query strings on most paid endpoints, so every message produced here is
/// passed through [`redact_url`] before it can reach a log or an error.
pub mod probe {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;

    /// Per-request ceiling for startup probes. A healthy endpoint answers in
    /// tens of milliseconds; anything slower is not usable as a quote source.
    pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

    /// Strips query string, fragment and any userinfo (which may carry provider
    /// API keys) so an endpoint can be logged safely.
    pub fn redact_url(url: &str) -> String {
        let without_query = url.split('?').next().unwrap_or(url);
        let without_fragment = without_query.split('#').next().unwrap_or(without_query);
        let (scheme, rest) = without_fragment
            .split_once("://")
            .unwrap_or(("https", without_fragment));
        let authority = rest.split('/').next().unwrap_or("unknown");
        let host = authority.rsplit('@').next().unwrap_or(authority);
        format!("{scheme}://{host}")
    }

    /// Typed `getEpochInfo` result.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct EpochInfo {
        /// Absolute slot reported by `getEpochInfo`.
        pub absolute_slot: u64,
        /// Block height reported by `getEpochInfo`.
        pub block_height: u64,
        /// Current epoch number.
        pub epoch: u64,
        /// Number of slots already elapsed within the current epoch.
        pub slot_index: u64,
        /// Total number of slots in the current epoch.
        pub slots_in_epoch: u64,
        /// Absent on nodes that do not report a cumulative transaction count.
        pub transaction_count: Option<u64>,
    }

    impl EpochInfo {
        /// Slots left before the epoch boundary.
        pub fn slots_remaining(&self) -> u64 {
            self.slots_in_epoch.saturating_sub(self.slot_index)
        }

        /// Epoch progress in basis points, saturating at 10_000.
        pub fn epoch_progress_bps(&self) -> u16 {
            if self.slots_in_epoch == 0 {
                return 0;
            }
            let scaled = u128::from(self.slot_index).saturating_mul(10_000);
            let bps = scaled / u128::from(self.slots_in_epoch);
            u16::try_from(bps).unwrap_or(10_000)
        }
    }

    fn u64_field(value: &Value, field: &str) -> ArbResult<u64> {
        value.get(field).and_then(Value::as_u64).ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(format!(
                "getEpochInfo response missing or non-numeric field `{field}`"
            )))
        })
    }

    /// Parses a `getEpochInfo` `result` object. Unknown extra fields are
    /// ignored, but a missing or zero-width epoch is rejected rather than
    /// silently producing a nonsensical progress value.
    pub fn parse_epoch_info(result: &Value) -> ArbResult<EpochInfo> {
        let slots_in_epoch = u64_field(result, "slotsInEpoch")?;
        if slots_in_epoch == 0 {
            return Err(ArbError::Provider(ProviderError::Transport(
                "getEpochInfo response reports slotsInEpoch = 0".to_string(),
            )));
        }
        let epoch = EpochInfo {
            absolute_slot: u64_field(result, "absoluteSlot")?,
            block_height: u64_field(result, "blockHeight")?,
            epoch: u64_field(result, "epoch")?,
            slot_index: u64_field(result, "slotIndex")?,
            slots_in_epoch,
            transaction_count: result.get("transactionCount").and_then(Value::as_u64),
        };
        if epoch.slot_index > epoch.slots_in_epoch {
            return Err(ArbError::Provider(ProviderError::Transport(format!(
                "getEpochInfo response has slotIndex {} beyond slotsInEpoch {}",
                epoch.slot_index, epoch.slots_in_epoch
            ))));
        }
        Ok(epoch)
    }

    /// Blocking read-only probe for one HTTP JSON-RPC endpoint.
    pub struct RpcProbe {
        url: String,
        timeout: Duration,
        agent: ureq::Agent,
    }

    impl RpcProbe {
        /// Create a probe for `url` using `DEFAULT_PROBE_TIMEOUT`.
        pub fn new(url: impl Into<String>) -> Self {
            let timeout = DEFAULT_PROBE_TIMEOUT;
            let agent = ureq::Agent::config_builder()
                .timeout_global(Some(timeout))
                .build()
                .into();
            Self {
                url: url.into(),
                timeout,
                agent,
            }
        }

        /// Replace the per-request timeout (rebuilding the HTTP agent with
        /// it) and return this probe for chaining.
        pub fn with_timeout(mut self, timeout: Duration) -> Self {
            self.timeout = timeout;
            self.agent = ureq::Agent::config_builder()
                .timeout_global(Some(timeout))
                .build()
                .into();
            self
        }

        /// Endpoint URL this probe calls. It may carry a provider API key
        /// in its query string; redact it before logging.
        pub fn endpoint(&self) -> &str {
            &self.url
        }

        /// Fetch and parse `getEpochInfo` from this probe's endpoint.
        pub fn epoch_info(&self) -> ArbResult<EpochInfo> {
            parse_epoch_info(&self.call("getEpochInfo")?)
        }

        /// Fetch the current cluster slot (`getSlot`) from this probe's endpoint.
        pub fn slot(&self) -> ArbResult<u64> {
            self.call("getSlot")?.as_u64().ok_or_else(|| {
                ArbError::Provider(ProviderError::Transport(format!(
                    "getSlot on {}: response is not an integer",
                    redact_url(&self.url)
                )))
            })
        }

        fn call(&self, method: &str) -> ArbResult<Value> {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": [],
            });
            let response = self
                .agent
                .post(&self.url)
                .header("content-type", "application/json")
                .send_json(&body)
                .map_err(|error| self.transport(method, error))?;
            if !response.status().is_success() {
                return Err(self.transport(method, format!("http status {}", response.status())));
            }
            let value: Value = response
                .into_body()
                .read_json()
                .map_err(|error| self.transport(method, error))?;
            if let Some(error) = value.get("error") {
                return Err(ArbError::Provider(ProviderError::Transport(format!(
                    "{method} on {}: rpc error {error}",
                    redact_url(&self.url)
                ))));
            }
            value.get("result").cloned().ok_or_else(|| {
                ArbError::Provider(ProviderError::Transport(format!(
                    "{method} on {}: response missing `result`",
                    redact_url(&self.url)
                )))
            })
        }

        fn transport(&self, method: &str, error: impl std::fmt::Display) -> ArbError {
            let message = error.to_string().replace(&self.url, &redact_url(&self.url));
            ArbError::Provider(ProviderError::Transport(format!(
                "{method} on {}: {message}",
                redact_url(&self.url)
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticFetcher {
        id: ProviderId,
        fail: bool,
        slot: u64,
    }

    impl AccountFetcher for StaticFetcher {
        fn provider_id(&self) -> &ProviderId {
            &self.id
        }

        fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
            if self.fail {
                return Err(ArbError::Provider(ProviderError::Transport("down".into())));
            }
            Ok(keys
                .iter()
                .map(|k| {
                    snapshot_from_parts(
                        *k,
                        Pubkey::default(),
                        vec![0u8; 8],
                        self.slot,
                        1,
                        self.id.clone(),
                    )
                })
                .collect())
        }

        fn fetch_clock(&self) -> ArbResult<ClockContext> {
            if self.fail {
                return Err(ArbError::Provider(ProviderError::Transport("down".into())));
            }
            Ok(ClockContext {
                slot: Slot(self.slot),
                epoch: 0,
                unix_timestamp: 0,
            })
        }
    }

    #[test]
    fn empty_registry_is_rejected() {
        assert!(ProviderRegistry::new(Vec::new()).is_err());
    }

    #[test]
    fn failover_to_healthy_provider() {
        let mut reg = ProviderRegistry::new(vec![
            Box::new(StaticFetcher {
                id: ProviderId::new("a"),
                fail: true,
                slot: 1,
            }),
            Box::new(StaticFetcher {
                id: ProviderId::new("b"),
                fail: false,
                slot: 5,
            }),
        ])
        .unwrap();
        let keys = vec![Pubkey::new_unique()];
        let snaps = reg.fetch_accounts(&keys).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].slot, Slot(5));
        assert_eq!(snaps[0].provider, ProviderId::new("b"));
        let clock = reg.fetch_clock().unwrap();
        assert_eq!(clock.slot, Slot(5));
    }

    #[test]
    fn all_unhealthy_is_typed_error() {
        let mut reg = ProviderRegistry::new(vec![Box::new(StaticFetcher {
            id: ProviderId::new("a"),
            fail: true,
            slot: 1,
        })])
        .unwrap();
        let keys = vec![Pubkey::new_unique()];
        for _ in 0..(MAX_FAILURES_BEFORE_COOLDOWN + 1) {
            let _ = reg.fetch_accounts(&keys);
        }
        assert!(matches!(
            reg.fetch_accounts(&keys),
            Err(ArbError::Provider(ProviderError::NoProvider))
        ));
    }
    struct SplitFailureFetcher {
        id: ProviderId,
        fail_accounts: bool,
        slot: u64,
    }

    impl AccountFetcher for SplitFailureFetcher {
        fn provider_id(&self) -> &ProviderId {
            &self.id
        }

        fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
            if self.fail_accounts {
                return Err(ArbError::Provider(ProviderError::Transport(
                    "accounts down".into(),
                )));
            }
            Ok(keys
                .iter()
                .map(|key| {
                    snapshot_from_parts(
                        *key,
                        Pubkey::default(),
                        vec![1],
                        self.slot,
                        1,
                        self.id.clone(),
                    )
                })
                .collect())
        }

        fn fetch_clock(&self) -> ArbResult<ClockContext> {
            Ok(ClockContext {
                slot: Slot(self.slot),
                epoch: 0,
                unix_timestamp: 0,
            })
        }
    }

    /// Fault-injection fetcher: fails its first `fail_first` calls with the
    /// given error, then serves snapshots. Call count is shared so tests can
    /// assert exactly how often a cooled-down provider was (not) retried.
    struct ScriptedFetcher {
        id: ProviderId,
        fail_first: usize,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        make_err: fn() -> ArbError,
    }

    impl AccountFetcher for ScriptedFetcher {
        fn provider_id(&self) -> &ProviderId {
            &self.id
        }

        fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<AccountSnapshot>> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if call <= self.fail_first {
                return Err((self.make_err)());
            }
            Ok(keys
                .iter()
                .map(|k| {
                    snapshot_from_parts(*k, Pubkey::default(), vec![3u8], 9, 1, self.id.clone())
                })
                .collect())
        }

        fn fetch_clock(&self) -> ArbResult<ClockContext> {
            Ok(ClockContext {
                slot: Slot(9),
                epoch: 0,
                unix_timestamp: 0,
            })
        }
    }

    fn scripted(
        name: &str,
        fail_first: usize,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        make_err: fn() -> ArbError,
    ) -> Box<dyn AccountFetcher> {
        Box::new(ScriptedFetcher {
            id: ProviderId::new(name),
            fail_first,
            calls,
            make_err,
        })
    }

    fn transport_err() -> ArbError {
        ArbError::Provider(ProviderError::Transport(
            "rpc transport: error sending request".into(),
        ))
    }

    fn decode_err() -> ArbError {
        ArbError::Provider(ProviderError::Transport(
            "rpc transport: error decoding response body".into(),
        ))
    }

    fn rate_limited_err() -> ArbError {
        ArbError::Provider(ProviderError::RateLimited {
            retry_after_ms: None,
        })
    }

    #[test]
    fn transient_failures_below_cooldown_threshold_recover_and_reset_health() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut reg =
            ProviderRegistry::new(vec![scripted("flaky", 2, calls.clone(), transport_err)])
                .unwrap();
        let keys = vec![Pubkey::new_unique()];
        // Two transient failures stay below the default threshold of 3: no
        // cooldown, the provider is retried on the very next call...
        assert!(reg.fetch_accounts(&keys).is_err());
        assert!(reg.fetch_accounts(&keys).is_err());
        // ...and recovers; success resets the consecutive-failure counter so
        // later isolated failures do not accumulate toward a cooldown.
        assert!(reg.fetch_accounts(&keys).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(reg.fetch_accounts(&keys).is_ok());
    }

    #[test]
    fn rate_limited_provider_cools_down_immediately_below_failure_threshold() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let a_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let b_calls = std::sync::Arc::new(AtomicUsize::new(0));
        // High failure threshold + long cooldown: only the typed 429 may
        // put provider "a" into cooldown after a single failure.
        let mut reg = ProviderRegistry::with_policy(
            vec![
                scripted("a", usize::MAX, a_calls.clone(), rate_limited_err),
                scripted("b", 0, b_calls.clone(), transport_err),
            ],
            5,
            60_000,
        )
        .unwrap();
        let keys = vec![Pubkey::new_unique()];
        let snaps = reg.fetch_accounts(&keys).expect("backup serves");
        assert_eq!(snaps[0].provider, ProviderId::new("b"));
        let snaps = reg.fetch_accounts(&keys).expect("backup serves again");
        assert_eq!(snaps[0].provider, ProviderId::new("b"));
        assert_eq!(
            a_calls.load(Ordering::SeqCst),
            1,
            "cooled-down provider must not be retried during cooldown"
        );
        assert_eq!(b_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn malformed_response_fails_over_to_next_provider() {
        use std::sync::atomic::AtomicUsize;
        let a_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let b_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let mut reg = ProviderRegistry::new(vec![
            scripted("garbled", usize::MAX, a_calls, decode_err),
            scripted("healthy", 0, b_calls, transport_err),
        ])
        .unwrap();
        let keys = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let snaps = reg.fetch_accounts(&keys).expect("healthy provider serves");
        assert_eq!(snaps.len(), 2);
        assert!(snaps
            .iter()
            .all(|s| s.provider == ProviderId::new("healthy")));
    }

    #[test]
    fn provider_recovers_after_cooldown_expires() {
        use std::sync::atomic::AtomicUsize;
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        // Cooldown of 0ms with threshold 1: the first failure excludes the
        // provider only until the (already reached) expiry instant, so the
        // next call must reach it again instead of blacklisting forever.
        let mut reg =
            ProviderRegistry::with_policy(vec![scripted("once", 1, calls, transport_err)], 1, 0)
                .unwrap();
        let keys = vec![Pubkey::new_unique()];
        assert!(matches!(
            reg.fetch_accounts(&keys),
            Err(ArbError::Provider(ProviderError::NoProvider))
        ));
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(
            reg.fetch_accounts(&keys).is_ok(),
            "provider must be retried after cooldown expiry"
        );
    }

    #[test]
    fn clock_and_accounts_fail_over_as_one_provider_bundle() {
        let key = Pubkey::new_unique();
        let mut registry = ProviderRegistry::new(vec![
            Box::new(SplitFailureFetcher {
                id: ProviderId::new("primary"),
                fail_accounts: true,
                slot: 10,
            }),
            Box::new(SplitFailureFetcher {
                id: ProviderId::new("backup"),
                fail_accounts: false,
                slot: 20,
            }),
        ])
        .unwrap();
        let (clock, accounts) = registry.fetch_clock_and_accounts(&[key]).unwrap();
        assert_eq!(clock.slot, Slot(20));
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].provider, ProviderId::new("backup"));
        assert_eq!(accounts[0].slot, clock.slot);
    }

    #[test]
    fn epoch_info_parses_mainnet_payload() {
        let payload = serde_json::json!({
            "absoluteSlot": 477_386_922u64,
            "blockHeight": 455_397_532u64,
            "epoch": 1_105u64,
            "slotIndex": 26_922u64,
            "slotsInEpoch": 432_000u64,
            "transactionCount": 569_652_020_947u64
        });
        let info = probe::parse_epoch_info(&payload).unwrap();
        assert_eq!(info.epoch, 1_105);
        assert_eq!(info.slot_index, 26_922);
        assert_eq!(info.slots_in_epoch, 432_000);
        assert_eq!(info.slots_remaining(), 405_078);
        assert_eq!(info.epoch_progress_bps(), 623);
        assert_eq!(info.transaction_count, Some(569_652_020_947));
    }

    #[test]
    fn epoch_info_rejects_malformed_or_impossible_payloads() {
        let missing = serde_json::json!({"absoluteSlot": 1, "slotsInEpoch": 432_000});
        assert!(probe::parse_epoch_info(&missing).is_err());

        let zero_epoch = serde_json::json!({
            "absoluteSlot": 1,
            "blockHeight": 1,
            "epoch": 1,
            "slotIndex": 0,
            "slotsInEpoch": 0
        });
        assert!(probe::parse_epoch_info(&zero_epoch).is_err());

        let out_of_range = serde_json::json!({
            "absoluteSlot": 1,
            "blockHeight": 1,
            "epoch": 1,
            "slotIndex": 432_001,
            "slotsInEpoch": 432_000
        });
        assert!(probe::parse_epoch_info(&out_of_range).is_err());
    }

    #[test]
    fn epoch_info_tolerates_absent_transaction_count() {
        let payload = serde_json::json!({
            "absoluteSlot": 10,
            "blockHeight": 10,
            "epoch": 0,
            "slotIndex": 10,
            "slotsInEpoch": 432_000
        });
        let info = probe::parse_epoch_info(&payload).unwrap();
        assert_eq!(info.transaction_count, None);
    }

    #[test]
    fn redact_url_strips_provider_credentials() {
        assert_eq!(
            probe::redact_url("https://solana.api.onfinality.io/rpc?apikey=secret"),
            "https://solana.api.onfinality.io"
        );
        assert_eq!(
            probe::redact_url("https://mainnet.helius-rpc.com/?api-key=secret"),
            "https://mainnet.helius-rpc.com"
        );
        assert_eq!(
            probe::redact_url("https://user:pass@rpc.example/path#frag"),
            "https://rpc.example"
        );
    }
}
