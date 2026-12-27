//! Proactive, integer-only quota management for provider endpoints.
//!
//! Weighted rotation alone is not a quota manager: this module provides
//! per-provider and per-method token buckets with atomic reservation before
//! a request is sent, refund when a request is not sent, rate-limit cooldowns
//! with `Retry-After` support, and exponential backoff with bounded jitter.
//!
//! Unknown quota is never treated as unlimited: undocumented providers get a
//! conservative configurable policy and are reported as assumptions.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use arb_errors::{ArbError, ArbResult, ProviderError};

/// Conservative requests-per-second policy for providers without verified
/// quota data. Unknown is NOT unlimited.
pub const UNKNOWN_QUOTA_REQUESTS_PER_SEC: u64 = 1;
/// Default headroom applied to documented rates (20%).
pub const DEFAULT_SAFETY_MARGIN_BPS: u64 = 2_000;
const MILLI: u64 = 1_000;
const BPS_DENOM: u64 = 10_000;

/// A token bucket using integer milli-tokens (1/1000 of a request) so refill
/// arithmetic is exact without floating point.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    capacity_milli: u64,
    refill_milli_per_sec: u64,
    tokens_milli: u64,
    last_refill_ms: u64,
}

impl TokenBucket {
    /// `capacity` is the burst size in requests; `refill_per_sec` the
    /// sustained refill rate in requests/second.
    pub fn new(capacity: u64, refill_per_sec: u64, now_ms: u64) -> Self {
        let capacity_milli = capacity.saturating_mul(MILLI);
        Self {
            capacity_milli,
            refill_milli_per_sec: refill_per_sec.saturating_mul(MILLI),
            tokens_milli: capacity_milli,
            last_refill_ms: now_ms,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_refill_ms);
        if elapsed == 0 {
            return;
        }
        self.last_refill_ms = now_ms;
        let added = (u128::from(self.refill_milli_per_sec) * u128::from(elapsed) / 1_000)
            .min(u128::from(u64::MAX)) as u64;
        self.tokens_milli = self
            .tokens_milli
            .saturating_add(added)
            .min(self.capacity_milli);
    }

    /// Atomically takes `cost` requests. On failure returns the milliseconds
    /// to wait until the reservation would succeed.
    pub fn try_reserve(&mut self, cost: u64, now_ms: u64) -> Result<(), u64> {
        self.refill(now_ms);
        let cost_milli = cost.saturating_mul(MILLI);
        if self.tokens_milli >= cost_milli {
            self.tokens_milli -= cost_milli;
            return Ok(());
        }
        Err(self.retry_after_ms(cost_milli))
    }

    /// Returns reserved tokens when a request was not sent.
    pub fn refund(&mut self, cost: u64, now_ms: u64) {
        self.refill(now_ms);
        let cost_milli = cost.saturating_mul(MILLI);
        self.tokens_milli = self
            .tokens_milli
            .saturating_add(cost_milli)
            .min(self.capacity_milli);
    }

    /// Whole requests currently available.
    pub fn available(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        self.tokens_milli / MILLI
    }

    fn retry_after_ms(&self, cost_milli: u64) -> u64 {
        let deficit = cost_milli.saturating_sub(self.tokens_milli);
        if self.refill_milli_per_sec == 0 {
            return u64::MAX;
        }
        // ceil(deficit_milli * 1000 / refill_milli_per_sec) milliseconds.
        let ms = (u128::from(deficit) * 1_000 + u128::from(self.refill_milli_per_sec) - 1)
            / u128::from(self.refill_milli_per_sec);
        ms.min(u128::from(u64::MAX)) as u64
    }
}

/// Quota policy for one provider (or one provider+method pair).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaPolicy {
    /// `None` means no verified documented rate: the conservative default is
    /// used and `assumption` is reported.
    pub requests_per_sec: Option<u64>,
    /// Fraction of the documented rate held back, in basis points
    /// subtracted from the base rate before use.
    pub safety_margin_bps: u64,
    /// True when the policy is an assumption, not a verified document value.
    pub assumption: bool,
}

impl QuotaPolicy {
    /// Policy transcribed from official provider documentation.
    pub fn documented(requests_per_sec: u64) -> Self {
        Self {
            requests_per_sec: Some(requests_per_sec),
            safety_margin_bps: DEFAULT_SAFETY_MARGIN_BPS,
            assumption: false,
        }
    }

    /// Conservative policy for unknown or undocumented quota.
    pub fn unknown() -> Self {
        Self {
            requests_per_sec: None,
            safety_margin_bps: DEFAULT_SAFETY_MARGIN_BPS,
            assumption: true,
        }
    }

    /// Effective request rate after the safety margin; always at least 1.
    pub fn effective_requests_per_sec(&self) -> u64 {
        let base = self
            .requests_per_sec
            .unwrap_or(UNKNOWN_QUOTA_REQUESTS_PER_SEC);
        let margin = self.safety_margin_bps.min(BPS_DENOM - 1);
        let effective = u128::from(base) * u128::from(BPS_DENOM - margin) / u128::from(BPS_DENOM);
        (effective as u64).max(1)
    }
}

/// RAII quota reservation. Dropping without [`QuotaReservation::commit`]
/// refunds the tokens because the request was never sent. Once committed the
/// quota is kept even when the outcome is ambiguous (e.g. a timeout after the
/// request was sent) — the conservative choice.
#[derive(Debug)]
pub struct QuotaReservation<'a> {
    manager: &'a QuotaManager,
    provider: String,
    method: String,
    cost: u64,
    now_ms: u64,
    committed: bool,
}

impl QuotaReservation<'_> {
    /// Marks the request as sent: the quota is consumed permanently.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for QuotaReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.manager
                .refund(&self.provider, &self.method, self.cost, self.now_ms);
        }
    }
}

/// Proactive quota manager: per-provider and per-method token buckets plus
/// per-provider rate-limit cooldowns. All state is behind mutexes so
/// reservation is atomic across threads.
#[derive(Debug)]
pub struct QuotaManager {
    policies: HashMap<String, QuotaPolicy>,
    method_overrides: HashMap<(String, String), QuotaPolicy>,
    default_policy: QuotaPolicy,
    buckets: Mutex<HashMap<(String, String), TokenBucket>>,
    cooldowns: Mutex<HashMap<String, u64>>,
}

impl QuotaManager {
    /// Builds a manager whose per-provider policies come from the verified
    /// capability registry. Unknown hosts receive the conservative
    /// assumption policy.
    pub fn from_policies(policies: Vec<(String, QuotaPolicy)>) -> Self {
        Self {
            policies: policies.into_iter().collect(),
            method_overrides: HashMap::new(),
            default_policy: QuotaPolicy::unknown(),
            buckets: Mutex::new(HashMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    /// Registers a documented method-specific rate override (e.g. Helius
    /// `getProgramAccounts` at 5 req/s).
    pub fn with_method_override(
        mut self,
        provider: &str,
        method: &str,
        policy: QuotaPolicy,
    ) -> Self {
        self.method_overrides
            .insert((provider.to_string(), method.to_string()), policy);
        self
    }

    /// Builds a manager for a set of endpoint URLs using the verified
    /// capability registry. Verified providers get their documented rates
    /// (including per-method overrides and `"*"` wildcards); unknown hosts
    /// get the conservative assumption policy keyed by redacted host.
    pub fn for_endpoints(endpoints: &[String]) -> Self {
        use crate::capabilities::{capabilities_for_url, QuotaValue};
        use crate::probe::redact_url;

        let mut manager = Self::from_policies(Vec::new());
        for url in endpoints {
            let key = redact_url(url);
            match capabilities_for_url(url) {
                Some(caps) => {
                    if let QuotaValue::Known(rps) = caps.limits.requests_per_sec {
                        manager
                            .policies
                            .insert(key.clone(), QuotaPolicy::documented(rps));
                    }
                    for (method, rate) in caps.method_requests_per_sec {
                        manager.method_overrides.insert(
                            (key.clone(), (*method).to_string()),
                            QuotaPolicy::documented(*rate),
                        );
                    }
                }
                None => {
                    manager
                        .policies
                        .entry(key)
                        .or_insert_with(QuotaPolicy::unknown);
                }
            }
        }
        manager
    }

    fn policy_for(&self, provider: &str, method: &str) -> QuotaPolicy {
        self.method_overrides
            .get(&(provider.to_string(), method.to_string()))
            .or_else(|| {
                self.method_overrides
                    .get(&(provider.to_string(), "*".to_string()))
            })
            .cloned()
            .or_else(|| self.policies.get(provider).cloned())
            .unwrap_or_else(|| self.default_policy.clone())
    }

    /// Atomically reserves `cost` requests of `method` on `provider`.
    /// Fails with a typed rate-limit error carrying the wait time when the
    /// bucket or the provider cooldown does not allow it.
    pub fn reserve(
        &self,
        provider: &str,
        method: &str,
        cost: u64,
        now_ms: u64,
    ) -> ArbResult<QuotaReservation<'_>> {
        if let Some(retry_after_ms) = self.cooldown_retry_after(provider, now_ms) {
            return Err(rate_limited(Some(retry_after_ms)));
        }
        let policy = self.policy_for(provider, method);
        let rate = policy.effective_requests_per_sec();
        let key = (provider.to_string(), method.to_string());
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bucket = buckets
            .entry(key.clone())
            .or_insert_with(|| TokenBucket::new(rate, rate, now_ms));
        if let Err(retry_after_ms) = bucket.try_reserve(cost, now_ms) {
            return Err(rate_limited(Some(retry_after_ms)));
        }
        drop(buckets);
        Ok(QuotaReservation {
            manager: self,
            provider: provider.to_string(),
            method: method.to_string(),
            cost,
            now_ms,
            committed: false,
        })
    }

    /// Refunds a reservation whose request was not sent.
    pub fn refund(&self, provider: &str, method: &str, cost: u64, now_ms: u64) {
        let key = (provider.to_string(), method.to_string());
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(bucket) = buckets.get_mut(&key) {
            bucket.refund(cost, now_ms);
        }
    }

    /// Whole requests currently available for a provider+method pair.
    pub fn available(&self, provider: &str, method: &str, now_ms: u64) -> u64 {
        let key = (provider.to_string(), method.to_string());
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match buckets.get_mut(&key) {
            Some(bucket) => bucket.available(now_ms),
            None => self
                .policy_for(provider, method)
                .effective_requests_per_sec(),
        }
    }

    /// Applies a rate-limit cooldown for a provider. `retry_after` from the
    /// provider's `Retry-After` header extends the cooldown when longer than
    /// the default.
    pub fn record_rate_limited(&self, provider: &str, retry_after: Option<Duration>, now_ms: u64) {
        let default = Duration::from_secs(5);
        let cooldown = retry_after.unwrap_or(default).max(default);
        let until = now_ms.saturating_add(cooldown.as_millis() as u64);
        let mut guard = self
            .cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(provider.to_string()).or_insert(until);
        if *entry < until {
            *entry = until;
        }
    }

    /// Remaining cooldown in milliseconds, if the provider is cooling down.
    pub fn cooldown_retry_after(&self, provider: &str, now_ms: u64) -> Option<u64> {
        let guard = self
            .cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.get(provider) {
            Some(&until) if until > now_ms => Some(until - now_ms),
            _ => None,
        }
    }
}

fn rate_limited(retry_after_ms: Option<u64>) -> ArbError {
    ArbError::Provider(ProviderError::RateLimited { retry_after_ms })
}

/// Exponential backoff with bounded, deterministic jitter (no RNG dependency
/// and no synchronized retry storms across processes with the same salt).
pub fn backoff_delay(attempt: u32, base: Duration, max: Duration, salt: u64) -> Duration {
    let base_ms = base.as_millis() as u64;
    let max_ms = max.as_millis() as u64;
    let shift = attempt.min(63);
    let exponential = base_ms.checked_shl(shift).unwrap_or(u64::MAX).min(max_ms);
    let jitter_window = (max_ms / 10).max(1);
    let jitter = mix64(salt ^ u64::from(attempt)) % (jitter_window + 1);
    Duration::from_millis(exponential.saturating_add(jitter).min(max_ms))
}

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_respects_capacity_and_refills() {
        let mut bucket = TokenBucket::new(10, 10, 0);
        assert_eq!(bucket.available(0), 10);
        assert!(bucket.try_reserve(10, 0).is_ok());
        assert_eq!(bucket.available(0), 0);
        // Full refill after one second.
        assert_eq!(bucket.available(1_000), 10);
        // Partial refill: 5 requests after 500ms.
        assert!(bucket.try_reserve(10, 1_000).is_ok());
        assert_eq!(bucket.available(1_500), 5);
    }

    #[test]
    fn bucket_reports_retry_after_and_never_oversubscribes() {
        let mut bucket = TokenBucket::new(2, 2, 0);
        assert!(bucket.try_reserve(2, 0).is_ok());
        let wait = bucket.try_reserve(1, 0).unwrap_err();
        assert_eq!(wait, 500);
        assert!(bucket.try_reserve(1, 499).is_err());
        assert!(bucket.try_reserve(1, 500).is_ok());
    }

    #[test]
    fn refund_restores_tokens_and_clamps_at_capacity() {
        let mut bucket = TokenBucket::new(5, 5, 0);
        assert!(bucket.try_reserve(5, 0).is_ok());
        bucket.refund(5, 0);
        assert_eq!(bucket.available(0), 5);
        bucket.refund(5, 0);
        assert_eq!(bucket.available(0), 5, "refund must clamp at capacity");
    }

    #[test]
    fn reservation_drop_refunds_unless_committed() {
        let manager =
            QuotaManager::from_policies(vec![("helius".to_string(), QuotaPolicy::documented(10))]);
        {
            let reservation = manager.reserve("helius", "getAccountInfo", 1, 0).unwrap();
            drop(reservation); // not sent -> refunded
        }
        assert_eq!(manager.available("helius", "getAccountInfo", 0), 8);
        {
            let reservation = manager.reserve("helius", "getAccountInfo", 1, 0).unwrap();
            reservation.commit(); // sent -> consumed
        }
        assert_eq!(manager.available("helius", "getAccountInfo", 0), 7);
    }

    #[test]
    fn per_method_buckets_are_isolated() {
        let manager =
            QuotaManager::from_policies(vec![("helius".to_string(), QuotaPolicy::documented(10))]);
        for _ in 0..8 {
            manager
                .reserve("helius", "getAccountInfo", 1, 0)
                .unwrap()
                .commit();
        }
        // getProgramAccounts has its own bucket and is unaffected.
        assert!(manager
            .reserve("helius", "getProgramAccounts", 1, 0)
            .is_ok());
        assert!(manager.reserve("helius", "getAccountInfo", 1, 0).is_err());
    }

    #[test]
    fn method_override_uses_its_own_documented_rate() {
        let manager =
            QuotaManager::from_policies(vec![("helius".to_string(), QuotaPolicy::documented(10))])
                .with_method_override("helius", "getProgramAccounts", QuotaPolicy::documented(5));
        // 5 req/s with a 20% safety margin -> effective 4 req/s.
        for _ in 0..4 {
            manager
                .reserve("helius", "getProgramAccounts", 1, 0)
                .unwrap()
                .commit();
        }
        assert!(manager
            .reserve("helius", "getProgramAccounts", 1, 0)
            .is_err());
    }

    #[test]
    fn unknown_quota_uses_conservative_assumption_policy() {
        let manager = QuotaManager::from_policies(vec![]);
        let policy = manager.policy_for("unknown-host", "getAccountInfo");
        assert!(policy.assumption);
        assert_eq!(policy.requests_per_sec, None);
        // Effective rate: 1 req/s with a 20% margin floors at 1.
        assert_eq!(policy.effective_requests_per_sec(), 1);
        manager
            .reserve("unknown-host", "getAccountInfo", 1, 0)
            .unwrap()
            .commit();
        assert!(manager
            .reserve("unknown-host", "getAccountInfo", 1, 0)
            .is_err());
    }

    #[test]
    fn safety_margin_reduces_documented_rate() {
        let policy = QuotaPolicy::documented(10);
        assert!(!policy.assumption);
        assert_eq!(policy.effective_requests_per_sec(), 8);
    }

    #[test]
    fn cooldown_blocks_reservation_and_accepts_retry_after() {
        let manager = QuotaManager::from_policies(vec![]);
        manager.record_rate_limited("helius", None, 0);
        assert_eq!(manager.cooldown_retry_after("helius", 0), Some(5_000));
        let err = manager
            .reserve("helius", "getAccountInfo", 1, 1_000)
            .unwrap_err();
        assert!(matches!(
            err,
            ArbError::Provider(ProviderError::RateLimited { .. })
        ));
        // Cooldown expired.
        assert_eq!(manager.cooldown_retry_after("helius", 5_000), None);
        assert!(manager
            .reserve("helius", "getAccountInfo", 1, 5_000)
            .is_ok());
    }

    #[test]
    fn retry_after_header_extends_cooldown() {
        let manager = QuotaManager::from_policies(vec![]);
        manager.record_rate_limited("helius", Some(Duration::from_secs(30)), 0);
        assert_eq!(manager.cooldown_retry_after("helius", 0), Some(30_000));
        // A shorter cooldown never shortens an existing one.
        manager.record_rate_limited("helius", Some(Duration::from_secs(2)), 1_000);
        assert_eq!(manager.cooldown_retry_after("helius", 1_000), Some(29_000));
    }

    #[test]
    fn concurrent_reservations_never_oversubscribe() {
        let manager = std::sync::Arc::new(QuotaManager::from_policies(vec![(
            "helius".to_string(),
            QuotaPolicy::documented(10),
        )]));
        // Effective rate is 8 req/s after the safety margin.
        let mut handles = Vec::new();
        for _ in 0..32 {
            let manager = std::sync::Arc::clone(&manager);
            handles.push(std::thread::spawn(move || {
                let mut acquired = 0;
                while let Ok(reservation) = manager.reserve("helius", "getAccountInfo", 1, 0) {
                    reservation.commit();
                    acquired += 1;
                }
                acquired
            }));
        }
        let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, 8, "total reservations must equal effective capacity");
    }

    #[test]
    fn for_endpoints_uses_verified_rates_and_conservative_unknowns() {
        let endpoints = vec![
            "https://mainnet.helius-rpc.com/?api-key=x".to_string(),
            "https://rpc.example-node.io".to_string(),
        ];
        let manager = QuotaManager::for_endpoints(&endpoints);
        // Helius: documented 10 req/s -> effective 8 after the safety margin.
        let helius = crate::probe::redact_url(&endpoints[0]);
        assert_eq!(manager.available(&helius, "getAccountInfo", 0), 8);
        // Documented per-method override: getProgramAccounts 5 req/s -> 4.
        assert_eq!(manager.available(&helius, "getProgramAccounts", 0), 4);
        // Unknown host: conservative assumption policy, 1 req/s effective.
        let unknown = crate::probe::redact_url(&endpoints[1]);
        assert_eq!(manager.available(&unknown, "getAccountInfo", 0), 1);
        assert!(manager.policy_for(&unknown, "getAccountInfo").assumption);
    }

    #[test]
    fn backoff_is_bounded_exponential_with_jitter() {
        let base = Duration::from_millis(100);
        let max = Duration::from_secs(2);
        let first = backoff_delay(0, base, max, 42);
        assert!(first >= base && first <= max);
        let second = backoff_delay(1, base, max, 42);
        assert!(second >= 2 * base);
        // Never exceeds the cap, however large the attempt.
        for attempt in [2, 5, 10, 63, 100, u32::MAX] {
            let delay = backoff_delay(attempt, base, max, 42);
            assert!(delay <= max, "attempt {attempt} exceeded cap: {delay:?}");
        }
        // Jitter is deterministic for the same salt and attempt.
        assert_eq!(
            backoff_delay(3, base, max, 7),
            backoff_delay(3, base, max, 7)
        );
    }
}
