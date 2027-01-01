//! Phase 16 targeted missing-account recovery & typed telemetry.
//!
//! When a coherent snapshot is missing one or more required quote accounts
//! (e.g. a tick array, bin array, oracle, or observation account), this module
//! classifies the missing accounts, deduplicates pubkeys across concurrent
//! quote workers, enforces a bounded concurrency gate, and tracks the full
//! recovery lifecycle through recapture and recertification.
//!
//! Critical invariant: NEVER mutates an existing `CertifiedSnapshot` or
//! relaxes `max_slot_skew = 0`. Recovery always fetches a brand-new coherent
//! snapshot view that must pass `capture_route_snapshot` + `certify_snapshot`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use solana_pubkey::Pubkey;

/// Hard concurrency ceiling for concurrent targeted recovery RPC batches.
pub(super) const MAX_CONCURRENT_RECOVERY_FETCHES: usize = 2;
/// Maximum bounded in-flight deduplicated pubkeys tracked at once.
pub(super) const MAX_RECOVERY_DEDUP_KEYS: usize = 256;
/// Maximum bounded retry attempts for transient recovery RPC failures.
pub(super) const MAX_RECOVERY_TRANSIENT_RETRIES: usize = 1;
/// Maximum latency samples retained in the bounded ring buffer.
const MAX_LATENCY_SAMPLES: usize = 256;

/// Typed missing-account classification (Phase 16 Workstream A1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(super) enum MissingAccountClass {
    MissingPoolAccount,
    MissingVaultAccount,
    MissingMintAccount,
    MissingTickArray,
    MissingBinArray,
    MissingOracleAccount,
    MissingObservationAccount,
    MissingStaticAccount,
    MissingUnknownAccount,
    AccountStoreLookupFailure,
}

impl MissingAccountClass {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::MissingPoolAccount => "missing_pool_account",
            Self::MissingVaultAccount => "missing_vault_account",
            Self::MissingMintAccount => "missing_mint_account",
            Self::MissingTickArray => "missing_tick_array",
            Self::MissingBinArray => "missing_bin_array",
            Self::MissingOracleAccount => "missing_oracle_account",
            Self::MissingObservationAccount => "missing_observation_account",
            Self::MissingStaticAccount => "missing_static_account",
            Self::MissingUnknownAccount => "missing_unknown_account",
            Self::AccountStoreLookupFailure => "account_store_lookup_failure",
        }
    }
}

/// Phase 21 P0-2: classify one missing required account against the
/// route's labeled account sets. `tick_array_pdas` / `bin_array_pdas` are
/// derived by the caller from the actual pool states in the snapshot
/// (traversal-adjacent arrays only), so a missing array that the trade
/// never traverses is never mislabeled — and never required. Classification
/// is telemetry/quarantine attribution only; it never gates a quote.
pub(super) fn classify_missing_account(
    key: &Pubkey,
    pool_keys: &[Pubkey],
    tick_array_pdas: &[Pubkey],
    bin_array_pdas: &[Pubkey],
) -> MissingAccountClass {
    if pool_keys.contains(key) {
        MissingAccountClass::MissingPoolAccount
    } else if tick_array_pdas.contains(key) {
        MissingAccountClass::MissingTickArray
    } else if bin_array_pdas.contains(key) {
        MissingAccountClass::MissingBinArray
    } else {
        MissingAccountClass::MissingUnknownAccount
    }
}

/// Classify a missing account error message into a typed Phase 16 recovery failure.
pub(super) fn classify_recovery_failure(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") || lower.contains("deadline") {
        "recovery_provider_timeout"
    } else if lower.contains("429") || lower.contains("rate limit") || lower.contains("too many") {
        "recovery_provider_rate_limited"
    } else if lower.contains("403") || lower.contains("forbidden") {
        "recovery_provider_forbidden"
    } else if lower.contains("owner") {
        "recovery_invalid_owner"
    } else if lower.contains("layout")
        || lower.contains("discriminator")
        || lower.contains("decode")
    {
        "recovery_invalid_layout"
    } else if lower.contains("slot") || lower.contains("skew") || lower.contains("coheren") {
        "recovery_slot_incompatible"
    } else if lower.contains("ws") || lower.contains("supersede") {
        "recovery_ws_superseded"
    } else if lower.contains("missing") {
        "missing_after_recovery"
    } else {
        "recovery_provider_error"
    }
}

/// Whether a classified recovery error is transient and eligible for a bounded retry.
pub(super) fn is_transient_recovery_error(code: &str) -> bool {
    matches!(
        code,
        "recovery_provider_timeout"
            | "recovery_provider_rate_limited"
            | "recovery_slot_incompatible"
            | "recovery_provider_error"
    )
}

/// Atomic + bounded-ring telemetry for Phase 16 targeted missing-account recovery.
#[derive(Default)]
pub(super) struct RecoveryTelemetry {
    pub missing_accounts_detected: AtomicU64,
    pub recovery_queue_enqueued: AtomicU64,
    pub recovery_queue_deduplicated: AtomicU64,
    pub recovery_queue_full: AtomicU64,
    pub recovery_started: AtomicU64,
    pub recovery_completed: AtomicU64,
    pub recovery_failed: AtomicU64,
    pub recovery_retry_count: AtomicU64,
    pub recovery_provider_timeout: AtomicU64,
    pub recovery_provider_rate_limited: AtomicU64,
    pub recovery_invalid_owner: AtomicU64,
    pub recovery_invalid_layout: AtomicU64,
    pub recovery_slot_incompatible: AtomicU64,
    pub recovery_ws_superseded: AtomicU64,
    pub recovery_account_store_updated: AtomicU64,
    pub recovery_snapshot_recaptured: AtomicU64,
    pub recovery_snapshot_certified: AtomicU64,
    pub recovery_candidate_rescued: AtomicU64,
    by_reason: Mutex<BTreeMap<String, u64>>,
    by_class: Mutex<BTreeMap<String, u64>>,
    latency_us: Mutex<VecDeque<u64>>,
}

impl RecoveryTelemetry {
    pub(super) fn record_missing(&self, count: u64, class: MissingAccountClass) {
        self.missing_accounts_detected
            .fetch_add(count, Ordering::Relaxed);
        let mut map = self
            .by_class
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *map.entry(class.as_str().to_string()).or_default() += count;
    }

    pub(super) fn record_failure_reason(&self, code: &str) {
        self.recovery_failed.fetch_add(1, Ordering::Relaxed);
        match code {
            "recovery_provider_timeout" => {
                self.recovery_provider_timeout
                    .fetch_add(1, Ordering::Relaxed);
            }
            "recovery_provider_rate_limited" => {
                self.recovery_provider_rate_limited
                    .fetch_add(1, Ordering::Relaxed);
            }
            "recovery_invalid_owner" => {
                self.recovery_invalid_owner.fetch_add(1, Ordering::Relaxed);
            }
            "recovery_invalid_layout" => {
                self.recovery_invalid_layout.fetch_add(1, Ordering::Relaxed);
            }
            "recovery_slot_incompatible" => {
                self.recovery_slot_incompatible
                    .fetch_add(1, Ordering::Relaxed);
            }
            "recovery_ws_superseded" => {
                self.recovery_ws_superseded.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        let mut map = self
            .by_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *map.entry(code.to_string()).or_default() += 1;
    }

    pub(super) fn record_latency(&self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        let mut ring = self
            .latency_us
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ring.len() >= MAX_LATENCY_SAMPLES {
            ring.pop_front();
        }
        ring.push_back(us);
    }

    pub(super) fn summary(&self) -> Value {
        let mut samples: Vec<u64> = self
            .latency_us
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        samples.sort_unstable();
        let pct = |p: usize| -> Option<u64> {
            if samples.is_empty() {
                None
            } else {
                let idx = (samples.len() - 1).saturating_mul(p) / 100;
                samples.get(idx).copied()
            }
        };
        let by_reason = self
            .by_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let by_class = self
            .by_class
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        serde_json::json!({
            "missing_accounts_detected": self.missing_accounts_detected.load(Ordering::Relaxed),
            "recovery_queue_enqueued": self.recovery_queue_enqueued.load(Ordering::Relaxed),
            "recovery_queue_deduplicated": self.recovery_queue_deduplicated.load(Ordering::Relaxed),
            "recovery_queue_full": self.recovery_queue_full.load(Ordering::Relaxed),
            "recovery_started": self.recovery_started.load(Ordering::Relaxed),
            "recovery_completed": self.recovery_completed.load(Ordering::Relaxed),
            "recovery_failed": self.recovery_failed.load(Ordering::Relaxed),
            "recovery_retry_count": self.recovery_retry_count.load(Ordering::Relaxed),
            "recovery_provider_timeout": self.recovery_provider_timeout.load(Ordering::Relaxed),
            "recovery_provider_rate_limited": self.recovery_provider_rate_limited.load(Ordering::Relaxed),
            "recovery_invalid_owner": self.recovery_invalid_owner.load(Ordering::Relaxed),
            "recovery_invalid_layout": self.recovery_invalid_layout.load(Ordering::Relaxed),
            "recovery_slot_incompatible": self.recovery_slot_incompatible.load(Ordering::Relaxed),
            "recovery_ws_superseded": self.recovery_ws_superseded.load(Ordering::Relaxed),
            "recovery_account_store_updated": self.recovery_account_store_updated.load(Ordering::Relaxed),
            "recovery_snapshot_recaptured": self.recovery_snapshot_recaptured.load(Ordering::Relaxed),
            "recovery_snapshot_certified": self.recovery_snapshot_certified.load(Ordering::Relaxed),
            "recovery_candidate_rescued": self.recovery_candidate_rescued.load(Ordering::Relaxed),
            "recovery_latency_p50_us": pct(50),
            "recovery_latency_p95_us": pct(95),
            "recovery_latency_sample_count": samples.len(),
            "max_concurrent_recovery_fetches": MAX_CONCURRENT_RECOVERY_FETCHES,
            "by_reason": by_reason,
            "by_class": by_class,
        })
    }
}

pub(super) fn global_recovery_telemetry() -> &'static RecoveryTelemetry {
    static TELEMETRY: OnceLock<RecoveryTelemetry> = OnceLock::new();
    TELEMETRY.get_or_init(RecoveryTelemetry::default)
}

#[derive(Default)]
struct RecoveryGateState {
    active_batches: usize,
    in_flight_keys: HashSet<Pubkey>,
}

pub(super) struct RecoveryPermit {
    state: &'static Mutex<RecoveryGateState>,
    acquired_keys: Vec<Pubkey>,
}

impl Drop for RecoveryPermit {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active_batches = guard.active_batches.saturating_sub(1);
        for key in &self.acquired_keys {
            guard.in_flight_keys.remove(key);
        }
    }
}

fn recovery_gate() -> &'static Mutex<RecoveryGateState> {
    static GATE: OnceLock<Mutex<RecoveryGateState>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(RecoveryGateState::default()))
}

/// Try to acquire a bounded targeted recovery permit for `missing_keys`.
/// Deduplicates already in-flight keys and enforces `MAX_CONCURRENT_RECOVERY_FETCHES`.
pub(super) fn try_acquire_recovery_permit(
    missing_keys: &[Pubkey],
    telemetry: &RecoveryTelemetry,
) -> Result<(RecoveryPermit, Vec<Pubkey>), &'static str> {
    if missing_keys.is_empty() {
        return Err("missing_after_recovery");
    }
    let gate = recovery_gate();
    let mut guard = gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.active_batches >= MAX_CONCURRENT_RECOVERY_FETCHES {
        telemetry
            .recovery_queue_full
            .fetch_add(1, Ordering::Relaxed);
        return Err("recovery_queue_full");
    }
    let mut unique_new: Vec<Pubkey> = Vec::with_capacity(missing_keys.len());
    let mut deduped = 0u64;
    for key in missing_keys {
        if guard.in_flight_keys.contains(key) || unique_new.contains(key) {
            deduped = deduped.saturating_add(1);
        } else if guard.in_flight_keys.len() + unique_new.len() < MAX_RECOVERY_DEDUP_KEYS {
            unique_new.push(*key);
        } else {
            telemetry
                .recovery_queue_full
                .fetch_add(1, Ordering::Relaxed);
            return Err("recovery_queue_full");
        }
    }
    if deduped > 0 {
        telemetry
            .recovery_queue_deduplicated
            .fetch_add(deduped, Ordering::Relaxed);
    }
    if unique_new.is_empty() {
        return Err("recovery_deduplicated_in_flight");
    }
    for key in &unique_new {
        guard.in_flight_keys.insert(*key);
    }
    guard.active_batches = guard.active_batches.saturating_add(1);
    telemetry
        .recovery_queue_enqueued
        .fetch_add(1, Ordering::Relaxed);
    Ok((
        RecoveryPermit {
            state: gate,
            acquired_keys: unique_new.clone(),
        },
        unique_new,
    ))
}

/// Deterministic helper to run a bounded retry loop around a targeted recovery fetch closure.
/// Never retries permanent errors (`recovery_invalid_owner`, `recovery_invalid_layout`, etc.).
pub(super) fn run_bounded_recovery<T, F>(
    telemetry: &RecoveryTelemetry,
    mut fetch_fn: F,
) -> Result<T, &'static str>
where
    F: FnMut(usize) -> Result<T, String>,
{
    let started = Instant::now();
    telemetry.recovery_started.fetch_add(1, Ordering::Relaxed);
    let mut attempt = 0usize;
    loop {
        match fetch_fn(attempt) {
            Ok(value) => {
                telemetry.record_latency(started.elapsed());
                telemetry.recovery_completed.fetch_add(1, Ordering::Relaxed);
                return Ok(value);
            }
            Err(err) => {
                let code = classify_recovery_failure(&err);
                if attempt < MAX_RECOVERY_TRANSIENT_RETRIES && is_transient_recovery_error(code) {
                    telemetry
                        .recovery_retry_count
                        .fetch_add(1, Ordering::Relaxed);
                    attempt += 1;
                    continue;
                }
                telemetry.record_latency(started.elapsed());
                telemetry.record_failure_reason(code);
                return Err(code);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase16_classify_recovery_failures_typed() {
        assert_eq!(
            classify_recovery_failure("HTTP timeout after 1500ms"),
            "recovery_provider_timeout"
        );
        assert_eq!(
            classify_recovery_failure("429 Too Many Requests"),
            "recovery_provider_rate_limited"
        );
        assert_eq!(
            classify_recovery_failure("403 Forbidden"),
            "recovery_provider_forbidden"
        );
        assert_eq!(
            classify_recovery_failure("unexpected owner mismatch"),
            "recovery_invalid_owner"
        );
        assert_eq!(
            classify_recovery_failure("invalid discriminator layout"),
            "recovery_invalid_layout"
        );
        assert_eq!(
            classify_recovery_failure("snapshot slot skew exceeded"),
            "recovery_slot_incompatible"
        );
        assert_eq!(
            classify_recovery_failure("required quote account missing"),
            "missing_after_recovery"
        );
        assert!(is_transient_recovery_error("recovery_provider_timeout"));
        assert!(!is_transient_recovery_error("recovery_invalid_owner"));
        assert!(!is_transient_recovery_error("recovery_invalid_layout"));
    }

    #[test]
    fn phase16_recovery_bounded_retries_and_permanent_fail_fast() {
        let tel = RecoveryTelemetry::default();
        let mut calls = 0usize;
        let ok: Result<u64, _> = run_bounded_recovery(&tel, |_| {
            calls += 1;
            if calls == 1 {
                Err("HTTP timeout".to_string())
            } else {
                Ok(42)
            }
        });
        assert_eq!(ok, Ok(42));
        assert_eq!(calls, 2);
        assert_eq!(tel.recovery_retry_count.load(Ordering::Relaxed), 1);
        assert_eq!(tel.recovery_completed.load(Ordering::Relaxed), 1);

        // Permanent error fails immediately with zero retry.
        let mut perm_calls = 0usize;
        let err: Result<u64, _> = run_bounded_recovery(&tel, |_| {
            perm_calls += 1;
            Err("invalid owner mismatch".to_string())
        });
        assert_eq!(err, Err("recovery_invalid_owner"));
        assert_eq!(perm_calls, 1);
        assert_eq!(tel.recovery_invalid_owner.load(Ordering::Relaxed), 1);
        assert_eq!(tel.recovery_failed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn phase16_recovery_permit_deduplicates_and_caps_concurrency() {
        let tel = RecoveryTelemetry::default();
        let k1 = Pubkey::new_unique();
        let k2 = Pubkey::new_unique();
        let (p1, acq1) = try_acquire_recovery_permit(&[k1, k1], &tel).expect("first permit");
        assert_eq!(acq1, vec![k1]);
        assert_eq!(tel.recovery_queue_deduplicated.load(Ordering::Relaxed), 1);

        // Same key while in-flight is deduplicated.
        assert_eq!(
            try_acquire_recovery_permit(&[k1], &tel).err(),
            Some("recovery_deduplicated_in_flight")
        );

        let (p2, acq2) = try_acquire_recovery_permit(&[k2], &tel).expect("second permit");
        assert_eq!(acq2, vec![k2]);

        // Third concurrent batch hits MAX_CONCURRENT_RECOVERY_FETCHES=2.
        let k3 = Pubkey::new_unique();
        assert_eq!(
            try_acquire_recovery_permit(&[k3], &tel).err(),
            Some("recovery_queue_full")
        );
        drop(p1);
        drop(p2);

        // Released keys can be acquired again cleanly.
        let (_p3, acq3) = try_acquire_recovery_permit(&[k3], &tel).expect("released permit");
        assert_eq!(acq3, vec![k3]);
    }
}

// ---------------------------------------------------------------------------
// Phase 17 Workstream A: Bounded Negative Account Quarantine Cache
// ---------------------------------------------------------------------------

pub(super) const DEFAULT_NEGATIVE_ACCOUNT_TTL_MS: u64 = 30_000;
pub(super) const DEFAULT_NEGATIVE_ACCOUNT_MAX_ENTRIES: usize = 10_000;

/// Phase 17 typed classification for negative-account decisions.
/// Only confirmed absences may enter the quarantine cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(super) enum NegativeAccountReason {
    ConfirmedUninitialized,
    ConfirmedClosed,
    MissingAfterRecovery,
    TransientProviderFailure,
    ProviderRateLimited,
    ProviderTimeout,
    OwnerMismatch,
    InvalidAccountLayout,
    PdaDerivationMismatch,
    WsSuperseded,
    Unknown,
}

impl NegativeAccountReason {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedUninitialized => "confirmed_uninitialized",
            Self::ConfirmedClosed => "confirmed_closed",
            Self::MissingAfterRecovery => "missing_after_recovery",
            Self::TransientProviderFailure => "transient_provider_failure",
            Self::ProviderRateLimited => "provider_rate_limited",
            Self::ProviderTimeout => "provider_timeout",
            Self::OwnerMismatch => "owner_mismatch",
            Self::InvalidAccountLayout => "invalid_account_layout",
            Self::PdaDerivationMismatch => "pda_derivation_mismatch",
            Self::WsSuperseded => "ws_superseded",
            Self::Unknown => "unknown",
        }
    }

    /// Only confirmed absence may enter the negative quarantine cache.
    pub(super) const fn is_cacheable(self) -> bool {
        matches!(
            self,
            Self::ConfirmedUninitialized | Self::ConfirmedClosed | Self::MissingAfterRecovery
        )
    }

    pub(super) fn from_recovery_code(code: &str) -> Self {
        match code {
            "missing_after_recovery" => Self::MissingAfterRecovery,
            "recovery_provider_timeout" => Self::ProviderTimeout,
            "recovery_provider_rate_limited" => Self::ProviderRateLimited,
            "recovery_ws_superseded" => Self::WsSuperseded,
            "recovery_invalid_owner" => Self::OwnerMismatch,
            "recovery_invalid_layout" => Self::InvalidAccountLayout,
            "recovery_provider_error" | "recovery_provider_forbidden" => {
                Self::TransientProviderFailure
            }
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(super) struct NegativeAccountEntry {
    pub owner: Option<Pubkey>,
    pub account_class: MissingAccountClass,
    pub reason: NegativeAccountReason,
    pub observed_slot: Option<u64>,
    pub first_seen_at: Instant,
    pub last_confirmed_at: Instant,
    pub expires_at: Instant,
    pub absence_count: u32,
}

#[derive(Default)]
struct NegativeCacheInner {
    entries: std::collections::HashMap<Pubkey, NegativeAccountEntry>,
    /// Tracks the latest valid WS/RPC slot seen for an account so an older
    /// HTTP absence response can never re-quarantine newer live account data.
    latest_valid_slots: std::collections::HashMap<Pubkey, u64>,
}

pub(super) struct NegativeAccountCache {
    ttl: Duration,
    max_entries: usize,
    inner: Mutex<NegativeCacheInner>,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub inserted: AtomicU64,
    pub expired: AtomicU64,
    pub invalidated_by_ws: AtomicU64,
    pub invalidated_by_rpc: AtomicU64,
    pub capacity_evictions: AtomicU64,
    pub deferred_routes: AtomicU64,
    pub recovery_suppressed: AtomicU64,
    pub false_invalidation_prevented: AtomicU64,
    pub recovery_attempts_saved: AtomicU64,
    by_reason: Mutex<BTreeMap<String, u64>>,
    by_class: Mutex<BTreeMap<String, u64>>,
}

impl NegativeAccountCache {
    pub(super) fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries: max_entries.max(1),
            inner: Mutex::new(NegativeCacheInner::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            inserted: AtomicU64::new(0),
            expired: AtomicU64::new(0),
            invalidated_by_ws: AtomicU64::new(0),
            invalidated_by_rpc: AtomicU64::new(0),
            capacity_evictions: AtomicU64::new(0),
            deferred_routes: AtomicU64::new(0),
            recovery_suppressed: AtomicU64::new(0),
            false_invalidation_prevented: AtomicU64::new(0),
            recovery_attempts_saved: AtomicU64::new(0),
            by_reason: Mutex::new(BTreeMap::new()),
            by_class: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn from_env() -> Self {
        let ttl_ms = std::env::var("SCAN_NEGATIVE_ACCOUNT_TTL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0 && *v <= 300_000)
            .unwrap_or(DEFAULT_NEGATIVE_ACCOUNT_TTL_MS);
        let max_entries = std::env::var("SCAN_NEGATIVE_ACCOUNT_MAX_ENTRIES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|v| *v > 0 && *v <= 100_000)
            .unwrap_or(DEFAULT_NEGATIVE_ACCOUNT_MAX_ENTRIES);
        Self::new(Duration::from_millis(ttl_ms), max_entries)
    }

    /// Check whether `pubkey` is currently quarantined.
    pub(super) fn check_quarantined(
        &self,
        pubkey: &Pubkey,
        now: Instant,
    ) -> Option<NegativeAccountReason> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = inner.entries.get(pubkey) {
            if now < entry.expires_at {
                let reason = entry.reason;
                drop(inner);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(reason);
            }
            inner.entries.remove(pubkey);
            drop(inner);
            self.expired.fetch_add(1, Ordering::Relaxed);
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        drop(inner);
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Insert a confirmed absence into the negative cache.
    /// Rejects non-cacheable reasons and rejects stale HTTP absences older than
    /// a known valid WS/RPC slot for the same account.
    pub(super) fn record_absence(
        &self,
        pubkey: Pubkey,
        owner: Option<Pubkey>,
        account_class: MissingAccountClass,
        reason: NegativeAccountReason,
        observed_slot: Option<u64>,
        now: Instant,
    ) -> bool {
        if !reason.is_cacheable() {
            return false;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let (Some(seen_slot), Some(&valid_slot)) =
            (observed_slot, inner.latest_valid_slots.get(&pubkey))
        {
            if seen_slot <= valid_slot {
                drop(inner);
                self.false_invalidation_prevented
                    .fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
        if let Some(existing) = inner.entries.get_mut(&pubkey) {
            existing.last_confirmed_at = now;
            existing.expires_at = now + self.ttl;
            existing.observed_slot = observed_slot.or(existing.observed_slot);
            existing.absence_count = existing.absence_count.saturating_add(1);
            existing.reason = reason;
            return true;
        }
        if inner.entries.len() >= self.max_entries {
            // First purge expired entries.
            let before = inner.entries.len();
            inner.entries.retain(|_, v| now < v.expires_at);
            let purged = before.saturating_sub(inner.entries.len());
            if purged > 0 {
                self.expired.fetch_add(purged as u64, Ordering::Relaxed);
            }
            if inner.entries.len() >= self.max_entries {
                if let Some(evict_key) = inner
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_confirmed_at)
                    .map(|(k, _)| *k)
                {
                    inner.entries.remove(&evict_key);
                    self.capacity_evictions.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        inner.entries.insert(
            pubkey,
            NegativeAccountEntry {
                owner,
                account_class,
                reason,
                observed_slot,
                first_seen_at: now,
                last_confirmed_at: now,
                expires_at: now + self.ttl,
                absence_count: 1,
            },
        );
        drop(inner);
        self.inserted.fetch_add(1, Ordering::Relaxed);
        {
            let mut m = self
                .by_reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *m.entry(reason.as_str().to_string()).or_default() += 1;
        }
        {
            let mut m = self
                .by_class
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *m.entry(account_class.as_str().to_string()).or_default() += 1;
        }
        true
    }

    /// Bound `latest_valid_slots` (Phase 21 P0-2): the map tracks every
    /// WS/RPC-validated account and previously grew without limit for the
    /// life of the process. When a new key would exceed the cap
    /// (`8 * max_entries`, floored at 8192), the epoch is pruned wholesale;
    /// losing stale slot memory can only allow a later absence record to
    /// re-quarantine for one TTL, never the reverse.
    fn note_latest_valid_slot(
        inner: &mut NegativeCacheInner,
        pubkey: &Pubkey,
        slot: u64,
        cap: usize,
    ) {
        if !inner.latest_valid_slots.contains_key(pubkey) && inner.latest_valid_slots.len() >= cap {
            inner.latest_valid_slots.clear();
        }
        let entry = inner.latest_valid_slots.entry(*pubkey).or_insert(0);
        if slot > *entry {
            *entry = slot;
        }
    }

    pub(super) fn invalidate_by_ws(&self, pubkey: &Pubkey, slot: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::note_latest_valid_slot(
            &mut inner,
            pubkey,
            slot,
            self.max_entries.saturating_mul(8).max(8192),
        );
        if inner.entries.remove(pubkey).is_some() {
            drop(inner);
            self.invalidated_by_ws.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn invalidate_by_rpc(&self, pubkey: &Pubkey, slot: Option<u64>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(s) = slot {
            Self::note_latest_valid_slot(
                &mut inner,
                pubkey,
                s,
                self.max_entries.saturating_mul(8).max(8192),
            );
        }
        if inner.entries.remove(pubkey).is_some() {
            drop(inner);
            self.invalidated_by_rpc.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn summary(&self) -> Value {
        let size = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len();
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits.saturating_add(misses);
        let hit_rate_bps = hits.saturating_mul(10_000).checked_div(total).unwrap_or(0);
        let by_reason = self
            .by_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let by_class = self
            .by_class
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        serde_json::json!({
            "size": size,
            "ttl_ms": self.ttl.as_millis(),
            "max_entries": self.max_entries,
            "hit_rate_bps": hit_rate_bps,
            "negative_cache_hits": hits,
            "negative_cache_misses": misses,
            "negative_cache_inserted": self.inserted.load(Ordering::Relaxed),
            "negative_cache_expired": self.expired.load(Ordering::Relaxed),
            "negative_cache_invalidated_by_ws": self.invalidated_by_ws.load(Ordering::Relaxed),
            "negative_cache_invalidated_by_rpc": self.invalidated_by_rpc.load(Ordering::Relaxed),
            "negative_cache_capacity_evictions": self.capacity_evictions.load(Ordering::Relaxed),
            "negative_cache_deferred_routes": self.deferred_routes.load(Ordering::Relaxed),
            "negative_cache_recovery_suppressed": self.recovery_suppressed.load(Ordering::Relaxed),
            "negative_cache_false_invalidation_prevented": self.false_invalidation_prevented.load(Ordering::Relaxed),
            "missing_account_recovery_attempts_saved": self.recovery_attempts_saved.load(Ordering::Relaxed),
            "by_reason": by_reason,
            "by_class": by_class,
        })
    }
}

pub(super) fn global_negative_cache() -> &'static NegativeAccountCache {
    static CACHE: OnceLock<NegativeAccountCache> = OnceLock::new();
    CACHE.get_or_init(NegativeAccountCache::from_env)
}

#[cfg(test)]
mod negative_cache_tests {
    use super::*;

    #[test]
    fn phase17_negative_cache_only_caches_confirmed_absence() {
        let cache = NegativeAccountCache::new(Duration::from_secs(30), 16);
        let now = Instant::now();
        let k = Pubkey::new_unique();
        assert!(!cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingUnknownAccount,
            NegativeAccountReason::ProviderTimeout,
            Some(10),
            now
        ));
        assert!(!cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingUnknownAccount,
            NegativeAccountReason::ProviderRateLimited,
            Some(10),
            now
        ));
        assert!(!cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingUnknownAccount,
            NegativeAccountReason::WsSuperseded,
            Some(10),
            now
        ));
        assert!(cache.check_quarantined(&k, now).is_none());

        assert!(cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingTickArray,
            NegativeAccountReason::MissingAfterRecovery,
            Some(10),
            now
        ));
        assert_eq!(
            cache.check_quarantined(&k, now),
            Some(NegativeAccountReason::MissingAfterRecovery)
        );
    }

    #[test]
    fn phase17_negative_cache_ws_and_rpc_invalidation_and_race_guard() {
        let cache = NegativeAccountCache::new(Duration::from_secs(30), 16);
        let now = Instant::now();
        let k = Pubkey::new_unique();
        cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingBinArray,
            NegativeAccountReason::ConfirmedUninitialized,
            Some(100),
            now,
        );
        // Valid WS update at slot 105 immediately invalidates.
        cache.invalidate_by_ws(&k, 105);
        assert!(cache.check_quarantined(&k, now).is_none());
        assert_eq!(cache.invalidated_by_ws.load(Ordering::Relaxed), 1);

        // Older HTTP absence at slot 102 cannot override WS slot 105.
        assert!(!cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingBinArray,
            NegativeAccountReason::MissingAfterRecovery,
            Some(102),
            now
        ));
        assert_eq!(
            cache.false_invalidation_prevented.load(Ordering::Relaxed),
            1
        );

        // Newer confirmed absence at slot 110 can quarantine, then RPC data invalidates.
        assert!(cache.record_absence(
            k,
            None,
            MissingAccountClass::MissingBinArray,
            NegativeAccountReason::MissingAfterRecovery,
            Some(110),
            now
        ));
        cache.invalidate_by_rpc(&k, Some(111));
        assert!(cache.check_quarantined(&k, now).is_none());
        assert_eq!(cache.invalidated_by_rpc.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn phase17_negative_cache_ttl_expiry_and_capacity_eviction() {
        let cache = NegativeAccountCache::new(Duration::from_millis(50), 2);
        let now = Instant::now();
        let k1 = Pubkey::new_unique();
        let k2 = Pubkey::new_unique();
        let k3 = Pubkey::new_unique();
        cache.record_absence(
            k1,
            None,
            MissingAccountClass::MissingUnknownAccount,
            NegativeAccountReason::MissingAfterRecovery,
            Some(1),
            now,
        );
        cache.record_absence(
            k2,
            None,
            MissingAccountClass::MissingUnknownAccount,
            NegativeAccountReason::MissingAfterRecovery,
            Some(2),
            now + Duration::from_millis(5),
        );
        // Inserting k3 at capacity evicts oldest (k1).
        cache.record_absence(
            k3,
            None,
            MissingAccountClass::MissingUnknownAccount,
            NegativeAccountReason::MissingAfterRecovery,
            Some(3),
            now + Duration::from_millis(10),
        );
        assert_eq!(cache.capacity_evictions.load(Ordering::Relaxed), 1);
        assert!(cache
            .check_quarantined(&k1, now + Duration::from_millis(15))
            .is_none());
        // After TTL expiry, k3 is no longer quarantined.
        assert!(cache
            .check_quarantined(&k3, now + Duration::from_millis(100))
            .is_none());
    }
}
