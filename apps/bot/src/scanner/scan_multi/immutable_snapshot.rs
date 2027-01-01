//! Phase 8: Immutable live-WS snapshot capture, certification, and stale-discard classification.
//!
//! Pipeline:
//! `Live WS Store -> Capture Immutable Snapshot -> Certify Snapshot -> Exact Quote`
//!
//! Key guarantees:
//! - After capture, subsequent WS updates NEVER mutate the captured snapshot bytes
//!   (each captured account holds its own `Arc<[u8]>` handle copied out of `AccountStore`
//!   under a single read lock; WS writes replace entries with new `Arc<[u8]>` allocations).
//! - Only `certify_snapshot` can construct a `CertifiedSnapshot`, ensuring uncertified
//!   data cannot enter Exact Quote.
//! - Advancing the live mutable `route_revision` after snapshot capture is recorded as
//!   an observation metric (`snapshot_revision_advanced_after_capture`) and MUST NOT
//!   automatically invalidate a coherent, certified, within-age immutable snapshot.
//! - All existing data-integrity checks (missing account, owner/layout validation,
//!   slot skew, clock freshness, subscription health, unresolved same-slot provider
//!   conflict) remain strictly enforced and fail closed.
//! - Zero `unsafe` code; zero global lock held across certification or Exact Quote.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use arb_state::AccountStore;
use arb_types::{now_unix_ns, ProviderId, SnapshotView};
use serde_json::Value;
use solana_pubkey::Pubkey;

use super::integrity::{
    certify_snapshot_before_quote, redact_provider_label, AccountIntegrityAuditor,
    AccountIntegrityStatus, SnapshotCertificationReport,
};

/// Maximum latency samples retained per percentile histogram.
const MAX_LATENCY_SAMPLES: usize = 4_096;

/// Explicit classification for stale/snapshot/quote rejections.
/// Every reason has its own independent counter — never collapsed into one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum StaleDiscardReason {
    SnapshotTooOld,
    SlotIncoherent,
    AccountMissing,
    AccountIntegrityUnknown,
    AccountIntegrityInvalid,
    SubscriptionUnhealthy,
    ProviderConflict,
    SnapshotCaptureRace,
    CandidateQueueExpired,
    QuoteDeadlineExceeded,
    SnapshotCertificationFailed,
}

impl StaleDiscardReason {
    pub(super) const ALL: [Self; 11] = [
        Self::SnapshotTooOld,
        Self::SlotIncoherent,
        Self::AccountMissing,
        Self::AccountIntegrityUnknown,
        Self::AccountIntegrityInvalid,
        Self::SubscriptionUnhealthy,
        Self::ProviderConflict,
        Self::SnapshotCaptureRace,
        Self::CandidateQueueExpired,
        Self::QuoteDeadlineExceeded,
        Self::SnapshotCertificationFailed,
    ];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::SnapshotTooOld => "snapshot_too_old",
            Self::SlotIncoherent => "slot_incoherent",
            Self::AccountMissing => "account_missing",
            Self::AccountIntegrityUnknown => "account_integrity_unknown",
            Self::AccountIntegrityInvalid => "account_integrity_invalid",
            Self::SubscriptionUnhealthy => "subscription_unhealthy",
            Self::ProviderConflict => "provider_conflict",
            Self::SnapshotCaptureRace => "snapshot_capture_race",
            Self::CandidateQueueExpired => "candidate_queue_expired",
            Self::QuoteDeadlineExceeded => "quote_deadline_exceeded",
            Self::SnapshotCertificationFailed => "snapshot_certification_failed",
        }
    }

    pub(super) fn from_certification_reason(reason: &str) -> Self {
        let lower = reason.to_ascii_lowercase();
        if lower.contains("missing_required_accounts") || lower.contains("missing from snapshot") {
            Self::AccountMissing
        } else if lower.contains("invalid_accounts")
            || lower.contains("owner_mismatch")
            || lower.contains("layout")
        {
            Self::AccountIntegrityInvalid
        } else if lower.contains("slot_skew") {
            Self::SlotIncoherent
        } else if lower.contains("freshness_stale") || lower.contains("missing_clock_slot") {
            Self::SnapshotTooOld
        } else if lower.contains("unresolved_provider_disagreement")
            || lower.contains("provider_conflict")
        {
            Self::ProviderConflict
        } else if lower.contains("subscription") {
            Self::SubscriptionUnhealthy
        } else if lower.contains("unknown") {
            Self::AccountIntegrityUnknown
        } else {
            Self::SnapshotCertificationFailed
        }
    }
}

/// Captured immutable representation of a single on-chain account.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(super) struct CapturedAccount {
    pub(super) pubkey: Pubkey,
    /// Arc-backed immutable bytes; never mutated by subsequent WS updates.
    pub(super) data: std::sync::Arc<[u8]>,
    pub(super) data_len: usize,
    pub(super) owner: Pubkey,
    /// Explicit `None` when the underlying store snapshot does not record lamports.
    #[allow(dead_code)]
    pub(super) lamports: Option<u64>,
    pub(super) account_revision: u64,
    pub(super) provider: ProviderId,
    pub(super) observed_slot: u64,
    #[allow(dead_code)]
    pub(super) captured_at_ns: u64,
    pub(super) integrity_status: AccountIntegrityStatus,
    pub(super) data_digest: u64,
}

/// Context passed into `capture_route_snapshot` and `certify_snapshot`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(super) struct CaptureContext {
    pub(super) pool_id: String,
    pub(super) route_revision_at_capture: u64,
    pub(super) head_slot: u64,
    pub(super) max_slot_skew: u64,
    pub(super) max_staleness_slots: u64,
    pub(super) subscription_healthy: bool,
    pub(super) require_healthy_subscription: bool,
    pub(super) require_known_integrity: bool,
}

impl CaptureContext {
    pub(super) fn from_live(pool_id: String, head_slot: u64, max_staleness_slots: u64) -> Self {
        Self {
            pool_id,
            route_revision_at_capture: 0,
            head_slot,
            max_slot_skew: 0,
            max_staleness_slots,
            subscription_healthy: true,
            require_healthy_subscription: false,
            require_known_integrity: false,
        }
    }
}

/// Explicit freshness policy separating age at capture, quote start, and quote end,
/// slot coherence, and slot staleness. Does NOT compare against live mutable revisions.
#[derive(Debug, Clone, Copy)]
pub(super) struct FreshnessPolicy {
    pub(super) max_age_at_capture_ms: u64,
    pub(super) max_age_at_quote_start_ms: u64,
    pub(super) max_age_at_quote_end_ms: u64,
    pub(super) max_slot_skew: u64,
    pub(super) max_staleness_slots: u64,
}

impl FreshnessPolicy {
    pub(super) fn strict_default(max_staleness_slots: u64) -> Self {
        Self {
            max_age_at_capture_ms: 5_000,
            max_age_at_quote_start_ms: 10_000,
            max_age_at_quote_end_ms: 30_000,
            max_slot_skew: 0,
            max_staleness_slots,
        }
    }
}

/// Immutable snapshot of all accounts required for a route quote.
/// Subsequent WS updates arriving in `AccountStore` cannot mutate this value.
#[derive(Debug, Clone)]
pub(super) struct ImmutableRouteSnapshot {
    pub(super) snapshot_id: u64,
    pub(super) snapshot_digest: u64,
    #[allow(dead_code)]
    pub(super) captured_at_ns: u64,
    pub(super) captured_at: Instant,
    #[allow(dead_code)]
    pub(super) min_account_slot: u64,
    #[allow(dead_code)]
    pub(super) max_account_slot: u64,
    pub(super) slot_skew: u64,
    pub(super) account_count: usize,
    pub(super) required_accounts: Vec<Pubkey>,
    pub(super) missing_accounts: Vec<Pubkey>,
    pub(super) provider_provenance: Vec<String>,
    pub(super) data_revision_digest: u64,
    pub(super) head_slot_at_capture: u64,
    #[allow(dead_code)]
    pub(super) route_revision_at_capture: u64,
    pub(super) accounts: HashMap<Pubkey, CapturedAccount>,
    pub(super) memory_bytes: usize,
    view: SnapshotView,
}

impl ImmutableRouteSnapshot {
    pub(super) fn view(&self) -> &SnapshotView {
        &self.view
    }

    pub(super) fn age_ms(&self) -> u64 {
        u64::try_from(self.captured_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    #[allow(dead_code)]
    pub(super) fn get_account(&self, key: &Pubkey) -> Option<&CapturedAccount> {
        self.accounts.get(key)
    }
}

/// Certified immutable snapshot authorized to enter Exact Quote.
/// Its constructor is private to this module so only `certify_snapshot` can produce one.
#[derive(Debug, Clone)]
pub(super) struct CertifiedSnapshot {
    snapshot: ImmutableRouteSnapshot,
    #[allow(dead_code)]
    certification_report: SnapshotCertificationReport,
    #[allow(dead_code)]
    certified_at: Instant,
    #[allow(dead_code)]
    certification_latency_us: u64,
}

impl CertifiedSnapshot {
    pub(super) fn view(&self) -> &SnapshotView {
        self.snapshot.view()
    }

    pub(super) fn snapshot(&self) -> &ImmutableRouteSnapshot {
        &self.snapshot
    }

    #[allow(dead_code)]
    pub(super) fn report(&self) -> &SnapshotCertificationReport {
        &self.certification_report
    }

    pub(super) fn age_ms(&self) -> u64 {
        self.snapshot.age_ms()
    }

    pub(super) fn is_within_quote_start_budget(&self, policy: &FreshnessPolicy) -> bool {
        self.age_ms() <= policy.max_age_at_quote_start_ms
    }

    pub(super) fn is_within_quote_end_budget(&self, policy: &FreshnessPolicy) -> bool {
        self.age_ms() <= policy.max_age_at_quote_end_ms
    }
}

/// Error returned when capturing an immutable route snapshot fails.
#[derive(Debug, Clone)]
pub(super) struct SnapshotCaptureError {
    pub(super) reason: StaleDiscardReason,
    pub(super) detail: String,
    #[allow(dead_code)]
    pub(super) missing_accounts: Vec<Pubkey>,
}

impl std::fmt::Display for SnapshotCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason.as_str(), self.detail)
    }
}

impl std::error::Error for SnapshotCaptureError {}

/// Error returned when certifying a captured snapshot fails.
#[derive(Debug, Clone)]
pub(super) struct SnapshotCertificationError {
    pub(super) reason: StaleDiscardReason,
    pub(super) detail: String,
    #[allow(dead_code)]
    pub(super) report: Option<Box<SnapshotCertificationReport>>,
}

impl std::fmt::Display for SnapshotCertificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason.as_str(), self.detail)
    }
}

impl std::error::Error for SnapshotCertificationError {}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn next_immutable_snapshot_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn build_immutable_snapshot_from_view(
    auditor: &AccountIntegrityAuditor,
    required_keys: &[Pubkey],
    view: SnapshotView,
    ctx: &CaptureContext,
    capture_started: Instant,
) -> ImmutableRouteSnapshot {
    let snapshot_id = next_immutable_snapshot_id();
    let captured_at_ns = now_unix_ns().0;
    let mut required_accounts: Vec<Pubkey> = required_keys.to_vec();
    required_accounts.sort_unstable();
    required_accounts.dedup();

    let mut missing_accounts = Vec::new();
    let mut accounts = HashMap::with_capacity(view.len());
    let mut provider_set: Vec<String> = Vec::new();
    let mut min_slot = u64::MAX;
    let mut max_slot = 0u64;
    let mut memory_bytes = 0usize;

    let mut sorted_keys: Vec<Pubkey> = view.keys().copied().collect();
    sorted_keys.sort_unstable();

    let mut snapshot_digest = 0xcbf2_9ce4_8422_2325u64;
    let mut data_revision_digest = 0xcbf2_9ce4_8422_2325u64;

    for key in &sorted_keys {
        if let Some(snap) = view.get(key) {
            let data_digest = snap.data_digest();
            let provider_label = redact_provider_label(&snap.provider.0);
            if !provider_set.contains(&provider_label) {
                provider_set.push(provider_label);
            }
            min_slot = min_slot.min(snap.slot.0);
            max_slot = max_slot.max(snap.slot.0);
            let data_len = snap.data.len();
            memory_bytes = memory_bytes
                .saturating_add(data_len)
                .saturating_add(std::mem::size_of::<CapturedAccount>());

            snapshot_digest = fnv1a_update(snapshot_digest, key.as_ref());
            snapshot_digest = fnv1a_update(snapshot_digest, &snap.slot.0.to_le_bytes());
            snapshot_digest = fnv1a_update(snapshot_digest, &snap.write_version.0.to_le_bytes());
            snapshot_digest = fnv1a_update(snapshot_digest, &data_digest.to_le_bytes());

            data_revision_digest = fnv1a_update(data_revision_digest, key.as_ref());
            data_revision_digest =
                fnv1a_update(data_revision_digest, &snap.write_version.0.to_le_bytes());

            let integrity_status = auditor.account_status(key);
            accounts.insert(
                *key,
                CapturedAccount {
                    pubkey: *key,
                    data: std::sync::Arc::clone(&snap.data),
                    data_len,
                    owner: snap.owner,
                    lamports: None,
                    account_revision: snap.write_version.0,
                    provider: snap.provider.clone(),
                    observed_slot: snap.slot.0,
                    captured_at_ns,
                    integrity_status,
                    data_digest,
                },
            );
        }
    }

    for key in &required_accounts {
        if !accounts.contains_key(key) {
            missing_accounts.push(*key);
        }
    }

    provider_set.sort_unstable();
    let slot_skew = if min_slot == u64::MAX {
        0
    } else {
        max_slot.saturating_sub(min_slot)
    };
    let capture_latency_us =
        u64::try_from(capture_started.elapsed().as_micros()).unwrap_or(u64::MAX);

    let snapshot = ImmutableRouteSnapshot {
        snapshot_id,
        snapshot_digest,
        captured_at_ns,
        captured_at: Instant::now(),
        min_account_slot: if min_slot == u64::MAX { 0 } else { min_slot },
        max_account_slot: max_slot,
        slot_skew,
        account_count: accounts.len(),
        required_accounts,
        missing_accounts,
        provider_provenance: provider_set,
        data_revision_digest,
        head_slot_at_capture: ctx.head_slot,
        route_revision_at_capture: ctx.route_revision_at_capture,
        accounts,
        memory_bytes,
        view,
    };

    let metrics = global_phase8_metrics();
    metrics.record_snapshot_captured(
        capture_latency_us,
        snapshot.slot_skew,
        snapshot.account_count,
        snapshot.missing_accounts.len(),
        snapshot.memory_bytes,
    );
    snapshot
}

/// Capture an immutable route snapshot from an already-coherent `SnapshotView`.
/// The `view` accounts are `Arc<[u8]>`-backed, so subsequent WS updates in
/// `AccountStore` can never mutate this snapshot.
pub(super) fn capture_route_snapshot(
    auditor: &AccountIntegrityAuditor,
    required_keys: &[Pubkey],
    view: &SnapshotView,
    ctx: &CaptureContext,
) -> Result<ImmutableRouteSnapshot, SnapshotCaptureError> {
    let started = Instant::now();
    if required_keys.is_empty() {
        global_phase8_metrics().record_rejection(StaleDiscardReason::AccountMissing);
        return Err(SnapshotCaptureError {
            reason: StaleDiscardReason::AccountMissing,
            detail: "required_keys is empty".to_string(),
            missing_accounts: Vec::new(),
        });
    }
    let cloned_view = view.clone();
    Ok(build_immutable_snapshot_from_view(
        auditor,
        required_keys,
        cloned_view,
        ctx,
        started,
    ))
}

/// Capture an immutable route snapshot directly from the live `AccountStore`.
///
/// Linearization point: `AccountStore::bundle_live_with_static` acquires a single
/// `RwLock::read()` on `AccountStore::snapshots` and clones `Arc<[u8]>` handles for
/// every requested account. No global lock is held after this function returns.
#[allow(dead_code, clippy::too_many_arguments)]
pub(super) fn capture_route_snapshot_from_store(
    store: &AccountStore,
    auditor: &AccountIntegrityAuditor,
    required_keys: &[Pubkey],
    optional_keys: &[Pubkey],
    clock_sysvar: &Pubkey,
    observed_ws_keys: &HashSet<Pubkey>,
    static_keys: &HashSet<Pubkey>,
    ctx: &CaptureContext,
) -> Result<ImmutableRouteSnapshot, SnapshotCaptureError> {
    let started = Instant::now();
    if required_keys.is_empty() {
        global_phase8_metrics().record_rejection(StaleDiscardReason::AccountMissing);
        return Err(SnapshotCaptureError {
            reason: StaleDiscardReason::AccountMissing,
            detail: "required_keys is empty".to_string(),
            missing_accounts: Vec::new(),
        });
    }
    if store.is_uncertain() {
        global_phase8_metrics().record_rejection(StaleDiscardReason::SnapshotCaptureRace);
        return Err(SnapshotCaptureError {
            reason: StaleDiscardReason::SnapshotCaptureRace,
            detail: store
                .uncertainty_reason()
                .unwrap_or_else(|| "account store is uncertain".to_string()),
            missing_accounts: Vec::new(),
        });
    }
    let view = store
        .bundle_live_with_static(
            required_keys,
            optional_keys,
            clock_sysvar,
            observed_ws_keys,
            static_keys,
            ctx.max_staleness_slots,
        )
        .map_err(|err| {
            let msg = err.to_string();
            let reason = if msg.to_ascii_lowercase().contains("stale") {
                StaleDiscardReason::SnapshotTooOld
            } else if msg.to_ascii_lowercase().contains("missing") {
                StaleDiscardReason::AccountMissing
            } else if msg.to_ascii_lowercase().contains("skew")
                || msg.to_ascii_lowercase().contains("incoherent")
            {
                StaleDiscardReason::SlotIncoherent
            } else {
                StaleDiscardReason::SnapshotCaptureRace
            };
            global_phase8_metrics().record_rejection(reason);
            SnapshotCaptureError {
                reason,
                detail: msg,
                missing_accounts: Vec::new(),
            }
        })?;
    Ok(build_immutable_snapshot_from_view(
        auditor,
        required_keys,
        view,
        ctx,
        started,
    ))
}

/// Distinct certification step turning an `ImmutableRouteSnapshot` into a
/// `CertifiedSnapshot`. Only a `CertifiedSnapshot` may enter Exact Quote.
///
/// NOTE: Does NOT compare against the live mutable `route_revision`; a newer WS
/// update arriving after capture does NOT invalidate this snapshot.
pub(super) fn certify_snapshot(
    snapshot: ImmutableRouteSnapshot,
    auditor: &AccountIntegrityAuditor,
    policy: &FreshnessPolicy,
    ctx: &CaptureContext,
) -> Result<CertifiedSnapshot, SnapshotCertificationError> {
    let cert_started = Instant::now();
    let age_at_capture_ms = snapshot.age_ms();
    global_phase8_metrics().record_snapshot_age_at_capture(age_at_capture_ms);

    // 1. Required account presence check.
    if !snapshot.missing_accounts.is_empty() {
        global_phase8_metrics().record_rejection(StaleDiscardReason::AccountMissing);
        return Err(SnapshotCertificationError {
            reason: StaleDiscardReason::AccountMissing,
            detail: format!(
                "missing {} required accounts (first: {})",
                snapshot.missing_accounts.len(),
                snapshot.missing_accounts[0]
            ),
            report: None,
        });
    }

    // 2. Snapshot age budget check at capture/certification.
    if age_at_capture_ms > policy.max_age_at_capture_ms {
        global_phase8_metrics().record_rejection(StaleDiscardReason::SnapshotTooOld);
        return Err(SnapshotCertificationError {
            reason: StaleDiscardReason::SnapshotTooOld,
            detail: format!(
                "snapshot age {age_at_capture_ms}ms exceeded capture budget {}ms",
                policy.max_age_at_capture_ms
            ),
            report: None,
        });
    }

    // 3. Subscription health policy check (Confirmed != Healthy when policy requires Healthy).
    if ctx.require_healthy_subscription && !ctx.subscription_healthy {
        global_phase8_metrics().record_rejection(StaleDiscardReason::SubscriptionUnhealthy);
        return Err(SnapshotCertificationError {
            reason: StaleDiscardReason::SubscriptionUnhealthy,
            detail: "subscription health policy not satisfied".to_string(),
            report: None,
        });
    }

    // 4. Optional strict check: no required account may have Unknown integrity.
    if ctx.require_known_integrity {
        for key in &snapshot.required_accounts {
            if let Some(acct) = snapshot.accounts.get(key) {
                if acct.integrity_status == AccountIntegrityStatus::Unknown {
                    global_phase8_metrics()
                        .record_rejection(StaleDiscardReason::AccountIntegrityUnknown);
                    return Err(SnapshotCertificationError {
                        reason: StaleDiscardReason::AccountIntegrityUnknown,
                        detail: format!("required account {key} has unknown integrity status"),
                        report: None,
                    });
                }
            }
        }
    }

    // 5. Slot skew check against explicit policy.
    if snapshot.slot_skew > policy.max_slot_skew {
        global_phase8_metrics().record_rejection(StaleDiscardReason::SlotIncoherent);
        return Err(SnapshotCertificationError {
            reason: StaleDiscardReason::SlotIncoherent,
            detail: format!(
                "slot skew {} exceeded policy max {}",
                snapshot.slot_skew, policy.max_slot_skew
            ),
            report: None,
        });
    }

    // 6. Delegate owner, layout, clock staleness, and same-slot provider conflict
    // checks to the existing AccountIntegrity certification gate.
    // Note: `revision_consistent = true` here because post-capture live revision
    // advancement MUST NOT invalidate a captured immutable snapshot; internal
    // pool-unchanged checks happen before capture.
    let report = certify_snapshot_before_quote(
        auditor,
        &ctx.pool_id,
        &snapshot.required_accounts,
        snapshot.view(),
        snapshot.head_slot_at_capture,
        policy.max_slot_skew,
        policy.max_staleness_slots,
        true,
    )
    .map_err(|boxed| {
        let (cert_report, cert_reason) = *boxed;
        let reason = StaleDiscardReason::from_certification_reason(&cert_reason);
        global_phase8_metrics().record_rejection(reason);
        SnapshotCertificationError {
            reason,
            detail: cert_reason,
            report: Some(Box::new(cert_report)),
        }
    })?;

    let certification_latency_us =
        u64::try_from(cert_started.elapsed().as_micros()).unwrap_or(u64::MAX);
    global_phase8_metrics().record_snapshot_certified(certification_latency_us);

    Ok(CertifiedSnapshot {
        snapshot,
        certification_report: report,
        certified_at: Instant::now(),
        certification_latency_us,
    })
}

/// Bounded ring-style sample buffer for integer latency/age percentile reporting.
#[derive(Debug, Default)]
struct SampleBuffer {
    samples: Vec<u64>,
}

impl SampleBuffer {
    fn push(&mut self, value: u64) {
        if self.samples.len() >= MAX_LATENCY_SAMPLES {
            self.samples.drain(..MAX_LATENCY_SAMPLES / 2);
        }
        self.samples.push(value);
    }

    fn percentiles_json(&self) -> Value {
        if self.samples.is_empty() {
            return serde_json::json!({
                "count": 0,
                "p50": 0,
                "p90": 0,
                "p95": 0,
                "p99": 0,
                "max": 0,
            });
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let at = |pct: usize| -> u64 {
            let idx = (sorted.len().saturating_sub(1)).saturating_mul(pct) / 100;
            sorted[idx]
        };
        serde_json::json!({
            "count": sorted.len(),
            "p50": at(50),
            "p90": at(90),
            "p95": at(95),
            "p99": at(99),
            "max": *sorted.last().unwrap_or(&0),
        })
    }
}

#[derive(Debug, Default)]
struct Phase8MetricsInner {
    capture_latency_us: SampleBuffer,
    certification_latency_us: SampleBuffer,
    age_at_capture_ms: SampleBuffer,
    age_at_quote_start_ms: SampleBuffer,
    age_at_quote_end_ms: SampleBuffer,
    slot_skew: SampleBuffer,
    account_count: SampleBuffer,
    memory_bytes: SampleBuffer,
    exact_quote_latency_us: SampleBuffer,
    rejection_counts: HashMap<StaleDiscardReason, u64>,
    best_gross_profit_lamports: Option<i128>,
    best_net_profit_lamports: Option<i128>,
}

/// Global thread-safe observability collector for Phase 8 immutable snapshot metrics.
pub(super) struct Phase8SnapshotMetrics {
    pub(super) candidates_snapshot_captured: AtomicU64,
    pub(super) candidates_snapshot_certified: AtomicU64,
    pub(super) candidates_exact_quote_started: AtomicU64,
    pub(super) candidates_exact_quote_completed: AtomicU64,
    pub(super) candidates_gross_positive: AtomicU64,
    pub(super) candidates_net_positive: AtomicU64,
    pub(super) snapshot_missing_accounts_total: AtomicU64,
    pub(super) snapshot_memory_bytes_total: AtomicU64,
    pub(super) snapshot_revision_advanced_after_capture: AtomicU64,
    pub(super) exact_quote_success: AtomicU64,
    pub(super) exact_quote_failure: AtomicU64,
    pub(super) two_hop_quote_count: AtomicU64,
    pub(super) three_hop_quote_count: AtomicU64,
    inner: Mutex<Phase8MetricsInner>,
}

impl Phase8SnapshotMetrics {
    pub(super) fn new() -> Self {
        Self {
            candidates_snapshot_captured: AtomicU64::new(0),
            candidates_snapshot_certified: AtomicU64::new(0),
            candidates_exact_quote_started: AtomicU64::new(0),
            candidates_exact_quote_completed: AtomicU64::new(0),
            candidates_gross_positive: AtomicU64::new(0),
            candidates_net_positive: AtomicU64::new(0),
            snapshot_missing_accounts_total: AtomicU64::new(0),
            snapshot_memory_bytes_total: AtomicU64::new(0),
            snapshot_revision_advanced_after_capture: AtomicU64::new(0),
            exact_quote_success: AtomicU64::new(0),
            exact_quote_failure: AtomicU64::new(0),
            two_hop_quote_count: AtomicU64::new(0),
            three_hop_quote_count: AtomicU64::new(0),
            inner: Mutex::new(Phase8MetricsInner::default()),
        }
    }

    pub(super) fn record_snapshot_captured(
        &self,
        latency_us: u64,
        slot_skew: u64,
        account_count: usize,
        missing_count: usize,
        memory_bytes: usize,
    ) {
        self.candidates_snapshot_captured
            .fetch_add(1, Ordering::Relaxed);
        self.snapshot_missing_accounts_total
            .fetch_add(missing_count as u64, Ordering::Relaxed);
        self.snapshot_memory_bytes_total
            .fetch_add(memory_bytes as u64, Ordering::Relaxed);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.capture_latency_us.push(latency_us);
        inner.slot_skew.push(slot_skew);
        inner.account_count.push(account_count as u64);
        inner.memory_bytes.push(memory_bytes as u64);
    }

    pub(super) fn record_snapshot_age_at_capture(&self, age_ms: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.age_at_capture_ms.push(age_ms);
    }

    pub(super) fn record_snapshot_certified(&self, latency_us: u64) {
        self.candidates_snapshot_certified
            .fetch_add(1, Ordering::Relaxed);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.certification_latency_us.push(latency_us);
    }

    pub(super) fn record_exact_quote_started(&self, age_ms: u64, hop_count: usize) {
        self.candidates_exact_quote_started
            .fetch_add(1, Ordering::Relaxed);
        if hop_count == 2 {
            self.two_hop_quote_count.fetch_add(1, Ordering::Relaxed);
        } else if hop_count == 3 {
            self.three_hop_quote_count.fetch_add(1, Ordering::Relaxed);
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.age_at_quote_start_ms.push(age_ms);
    }

    pub(super) fn record_exact_quote_completed(
        &self,
        age_ms: u64,
        latency_us: u64,
        success: bool,
        gross_lamports: Option<i128>,
        net_lamports: Option<i128>,
    ) {
        self.candidates_exact_quote_completed
            .fetch_add(1, Ordering::Relaxed);
        if success {
            self.exact_quote_success.fetch_add(1, Ordering::Relaxed);
        } else {
            self.exact_quote_failure.fetch_add(1, Ordering::Relaxed);
        }
        if gross_lamports.is_some_and(|g| g > 0) {
            self.candidates_gross_positive
                .fetch_add(1, Ordering::Relaxed);
        }
        if net_lamports.is_some_and(|n| n > 0) {
            self.candidates_net_positive.fetch_add(1, Ordering::Relaxed);
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.age_at_quote_end_ms.push(age_ms);
        inner.exact_quote_latency_us.push(latency_us);
        if let Some(g) = gross_lamports {
            inner.best_gross_profit_lamports =
                Some(inner.best_gross_profit_lamports.map_or(g, |cur| cur.max(g)));
        }
        if let Some(n) = net_lamports {
            inner.best_net_profit_lamports =
                Some(inner.best_net_profit_lamports.map_or(n, |cur| cur.max(n)));
        }
    }

    pub(super) fn record_revision_advanced_after_capture(&self) {
        self.snapshot_revision_advanced_after_capture
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_rejection(&self, reason: StaleDiscardReason) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *inner.rejection_counts.entry(reason).or_insert(0) += 1;
    }

    pub(super) fn summary(&self) -> Value {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rejections = serde_json::Map::new();
        for reason in StaleDiscardReason::ALL {
            rejections.insert(
                reason.as_str().to_string(),
                serde_json::json!(inner.rejection_counts.get(&reason).copied().unwrap_or(0)),
            );
        }
        serde_json::json!({
            "funnel": {
                "candidates_snapshot_captured": self.candidates_snapshot_captured.load(Ordering::Relaxed),
                "candidates_snapshot_certified": self.candidates_snapshot_certified.load(Ordering::Relaxed),
                "candidates_exact_quote_started": self.candidates_exact_quote_started.load(Ordering::Relaxed),
                "candidates_exact_quote_completed": self.candidates_exact_quote_completed.load(Ordering::Relaxed),
                "candidates_gross_positive": self.candidates_gross_positive.load(Ordering::Relaxed),
                "candidates_net_positive": self.candidates_net_positive.load(Ordering::Relaxed),
            },
            "snapshot": {
                "snapshot_capture_latency_us": inner.capture_latency_us.percentiles_json(),
                "snapshot_certification_latency_us": inner.certification_latency_us.percentiles_json(),
                "snapshot_age_at_capture_ms": inner.age_at_capture_ms.percentiles_json(),
                "snapshot_age_at_quote_start_ms": inner.age_at_quote_start_ms.percentiles_json(),
                "snapshot_age_at_quote_end_ms": inner.age_at_quote_end_ms.percentiles_json(),
                "snapshot_slot_skew": inner.slot_skew.percentiles_json(),
                "snapshot_account_count": inner.account_count.percentiles_json(),
                "snapshot_missing_accounts_total": self.snapshot_missing_accounts_total.load(Ordering::Relaxed),
                "snapshot_memory_bytes": inner.memory_bytes.percentiles_json(),
                "snapshot_memory_bytes_total": self.snapshot_memory_bytes_total.load(Ordering::Relaxed),
                "snapshot_revision_advanced_after_capture": self.snapshot_revision_advanced_after_capture.load(Ordering::Relaxed),
            },
            "rejections": Value::Object(rejections),
            "quote": {
                "exact_quote_latency_us": inner.exact_quote_latency_us.percentiles_json(),
                "exact_quote_success": self.exact_quote_success.load(Ordering::Relaxed),
                "exact_quote_failure": self.exact_quote_failure.load(Ordering::Relaxed),
                "two_hop_quote_count": self.two_hop_quote_count.load(Ordering::Relaxed),
                "three_hop_quote_count": self.three_hop_quote_count.load(Ordering::Relaxed),
                "best_gross_profit_lamports": inner.best_gross_profit_lamports.map(|v| v.to_string()),
                "best_net_profit_lamports": inner.best_net_profit_lamports.map(|v| v.to_string()),
            },
        })
    }
}

static GLOBAL_PHASE8_METRICS: OnceLock<Phase8SnapshotMetrics> = OnceLock::new();

pub(super) fn global_phase8_metrics() -> &'static Phase8SnapshotMetrics {
    GLOBAL_PHASE8_METRICS.get_or_init(Phase8SnapshotMetrics::new)
}

#[allow(dead_code)]
pub(super) fn check_quote_deadline(
    started_at: Instant,
    deadline: Duration,
) -> Result<(), StaleDiscardReason> {
    if started_at.elapsed() > deadline {
        global_phase8_metrics().record_rejection(StaleDiscardReason::QuoteDeadlineExceeded);
        Err(StaleDiscardReason::QuoteDeadlineExceeded)
    } else {
        Ok(())
    }
}

/// RAII guard guaranteeing `candidates_exact_quote_started == candidates_exact_quote_completed`
/// even when post-certification evaluation returns early via `?` or unwinds.
pub(super) struct ExactQuoteSpanGuard<'a> {
    snapshot: &'a CertifiedSnapshot,
    started_at: Instant,
    completed: bool,
}

impl<'a> ExactQuoteSpanGuard<'a> {
    pub(super) fn start(snapshot: &'a CertifiedSnapshot, hop_count: usize) -> Self {
        let started_at = Instant::now();
        global_phase8_metrics().record_exact_quote_started(snapshot.age_ms(), hop_count);
        Self {
            snapshot,
            started_at,
            completed: false,
        }
    }

    pub(super) fn elapsed_us(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    pub(super) fn finish_success(
        mut self,
        gross_lamports: Option<i128>,
        net_lamports: Option<i128>,
    ) {
        self.completed = true;
        global_phase8_metrics().record_exact_quote_completed(
            self.snapshot.age_ms(),
            self.elapsed_us(),
            true,
            gross_lamports,
            net_lamports,
        );
    }

    pub(super) fn finish_failure(mut self) {
        self.completed = true;
        global_phase8_metrics().record_exact_quote_completed(
            self.snapshot.age_ms(),
            self.elapsed_us(),
            false,
            None,
            None,
        );
    }
}

impl Drop for ExactQuoteSpanGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            global_phase8_metrics().record_exact_quote_completed(
                self.snapshot.age_ms(),
                self.elapsed_us(),
                false,
                None,
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_ingestion::AccountUpdate;
    use arb_types::{AccountSnapshot, ClockContext, Slot, UnixTimestampNs, WriteVersion};
    use std::sync::Arc;
    use std::thread;

    const CLOCK_ID: Pubkey = Pubkey::from_str_const("SysvarC1ock11111111111111111111111111111111");
    const SYSVAR_OWNER: Pubkey =
        Pubkey::from_str_const("Sysvar1111111111111111111111111111111111111");
    const SPL_TOKEN: Pubkey = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

    fn make_clock_bytes(slot: u64) -> Vec<u8> {
        let mut bytes = vec![0u8; 40];
        bytes[0..8].copy_from_slice(&slot.to_le_bytes());
        bytes[16..24].copy_from_slice(&700u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&1_767_000_000i64.to_le_bytes());
        bytes
    }

    fn make_update(
        pubkey: Pubkey,
        owner: Pubkey,
        data: Vec<u8>,
        slot: u64,
        ver: u64,
        provider: &str,
    ) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner,
            data: data.into(),
            slot,
            write_version: ver,
            provider: ProviderId::new(provider),
            received_at_ns: now_unix_ns(),
        }
    }

    fn make_snap(
        pubkey: Pubkey,
        owner: Pubkey,
        data: Vec<u8>,
        slot: u64,
        ver: u64,
        provider: &str,
    ) -> AccountSnapshot {
        AccountSnapshot {
            pubkey,
            owner,
            data: Arc::from(data),
            slot: Slot(slot),
            write_version: WriteVersion(ver),
            provider: ProviderId::new(provider),
            received_at_ns: UnixTimestampNs(now_unix_ns().0),
        }
    }

    fn make_view(slot: u64, snaps: Vec<AccountSnapshot>) -> SnapshotView {
        let mut map = HashMap::new();
        for s in snaps {
            map.insert(s.pubkey, s);
        }
        SnapshotView::new(
            ClockContext {
                slot: Slot(slot),
                epoch: 700,
                unix_timestamp: 1_767_000_000,
            },
            map,
        )
    }

    #[test]
    fn immutable_snapshot_bytes_survive_ws_updates_and_revision_advance() {
        let store = AccountStore::new();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mut observed = HashSet::new();
        observed.insert(CLOCK_ID);
        observed.insert(pool_a);
        observed.insert(pool_b);

        let initial_a = vec![11u8; 64];
        let initial_b = vec![22u8; 64];
        store
            .replace_all(vec![
                make_update(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(100),
                    100,
                    1,
                    "ws:primary",
                ),
                make_update(pool_a, owner, initial_a.clone(), 100, 1, "ws:primary"),
                make_update(pool_b, owner, initial_b.clone(), 100, 1, "ws:primary"),
            ])
            .unwrap();
        store.set_live_feed_active(true);

        let auditor = AccountIntegrityAuditor::new();
        let required = vec![pool_a, pool_b, CLOCK_ID];
        let ctx = CaptureContext::from_live("pool_a".into(), 100, 10);
        let captured = capture_route_snapshot_from_store(
            &store,
            &auditor,
            &required,
            &[],
            &CLOCK_ID,
            &observed,
            &HashSet::new(),
            &ctx,
        )
        .unwrap();
        let before_digest = captured.snapshot_digest;

        // Concurrent/subsequent WS updates arrive for BOTH accounts and clock.
        store
            .apply_batch(vec![
                make_update(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(101),
                    101,
                    2,
                    "ws:primary",
                ),
                make_update(pool_a, owner, vec![99u8; 64], 101, 2, "ws:primary"),
                make_update(pool_b, owner, vec![88u8; 64], 101, 2, "ws:primary"),
            ])
            .unwrap();

        // Certify AFTER live store revision has advanced! Must still succeed!
        let policy = FreshnessPolicy::strict_default(10);
        let certified = certify_snapshot(captured, &auditor, &policy, &ctx).unwrap();

        // Verify bytes inside CertifiedSnapshot are 100% unchanged.
        assert_eq!(
            certified.view().get(&pool_a).unwrap().data.as_ref(),
            initial_a.as_slice()
        );
        assert_eq!(
            certified.view().get(&pool_b).unwrap().data.as_ref(),
            initial_b.as_slice()
        );
        assert_eq!(certified.snapshot().snapshot_digest, before_digest);
        // Verify live store DID advance.
        assert_eq!(store.get(&pool_a).unwrap().data.as_ref(), &[99u8; 64]);
        assert_eq!(store.get(&pool_b).unwrap().data.as_ref(), &[88u8; 64]);
    }

    #[test]
    fn certify_rejects_expired_age_slot_skew_missing_unknown_owner_sub_and_conflict() {
        let auditor = AccountIntegrityAuditor::new();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let policy = FreshnessPolicy::strict_default(10);

        // 1. Missing required account
        let view = make_view(
            100,
            vec![make_snap(
                CLOCK_ID,
                SYSVAR_OWNER,
                make_clock_bytes(100),
                100,
                1,
                "ws:p",
            )],
        );
        let ctx = CaptureContext::from_live("p".into(), 100, 10);
        let snap = capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view, &ctx).unwrap();
        assert_eq!(
            certify_snapshot(snap, &auditor, &policy, &ctx)
                .unwrap_err()
                .reason,
            StaleDiscardReason::AccountMissing
        );

        // 2. Slot skew > max_slot_skew
        let view_skew = make_view(
            100,
            vec![
                make_snap(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(100),
                    100,
                    1,
                    "ws:p",
                ),
                make_snap(a, owner, vec![1u8; 64], 98, 1, "ws:p"),
            ],
        );
        let snap_skew = capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view_skew, &ctx).unwrap();
        assert_eq!(
            certify_snapshot(snap_skew, &auditor, &policy, &ctx)
                .unwrap_err()
                .reason,
            StaleDiscardReason::SlotIncoherent
        );

        // 3. Invalid owner (zero owner)
        let view_bad_owner = make_view(
            100,
            vec![
                make_snap(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(100),
                    100,
                    1,
                    "ws:p",
                ),
                make_snap(a, Pubkey::default(), vec![1u8; 64], 100, 1, "ws:p"),
            ],
        );
        let snap_bad_owner =
            capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view_bad_owner, &ctx).unwrap();
        assert_eq!(
            certify_snapshot(snap_bad_owner, &auditor, &policy, &ctx)
                .unwrap_err()
                .reason,
            StaleDiscardReason::AccountIntegrityInvalid
        );

        // 4. Snapshot too old (age budget exceeded)
        let view_ok = make_view(
            100,
            vec![
                make_snap(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(100),
                    100,
                    1,
                    "ws:p",
                ),
                make_snap(a, SPL_TOKEN, vec![1u8; 82], 100, 1, "ws:p"),
            ],
        );
        let mut snap_old =
            capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view_ok, &ctx).unwrap();
        snap_old.captured_at = Instant::now() - Duration::from_secs(10);
        assert_eq!(
            certify_snapshot(snap_old, &auditor, &policy, &ctx)
                .unwrap_err()
                .reason,
            StaleDiscardReason::SnapshotTooOld
        );

        // 5. Unhealthy subscription rejected
        let mut ctx_unhealthy = ctx.clone();
        ctx_unhealthy.require_healthy_subscription = true;
        ctx_unhealthy.subscription_healthy = false;
        let snap_sub =
            capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view_ok, &ctx_unhealthy).unwrap();
        assert_eq!(
            certify_snapshot(snap_sub, &auditor, &policy, &ctx_unhealthy)
                .unwrap_err()
                .reason,
            StaleDiscardReason::SubscriptionUnhealthy
        );

        // 6. Unknown integrity rejected when require_known_integrity=true
        let mut ctx_strict = ctx.clone();
        ctx_strict.require_known_integrity = true;
        let snap_unk =
            capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view_ok, &ctx_strict).unwrap();
        assert_eq!(
            certify_snapshot(snap_unk, &auditor, &policy, &ctx_strict)
                .unwrap_err()
                .reason,
            StaleDiscardReason::AccountIntegrityUnknown
        );

        // 7. Provider conflict (same slot, different digest)
        auditor.record_http_observation(
            b,
            100,
            owner,
            64,
            111,
            "https://helius",
            Some(true),
            Some(true),
            None,
        );
        auditor.record_ws_observation(b, 100, owner, 64, 222, "wss://alchemy", true);
        let view_conflict = make_view(
            100,
            vec![
                make_snap(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(100),
                    100,
                    1,
                    "ws:p",
                ),
                make_snap(b, owner, vec![1u8; 64], 100, 1, "ws:p"),
            ],
        );
        let snap_conflict =
            capture_route_snapshot(&auditor, &[b, CLOCK_ID], &view_conflict, &ctx).unwrap();
        assert_eq!(
            certify_snapshot(snap_conflict, &auditor, &policy, &ctx)
                .unwrap_err()
                .reason,
            StaleDiscardReason::ProviderConflict
        );
    }

    #[test]
    fn concurrent_ws_updates_never_mix_account_versions_in_snapshot() {
        let store = Arc::new(AccountStore::new());
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mut observed = HashSet::new();
        observed.insert(CLOCK_ID);
        observed.insert(a);
        observed.insert(b);

        store
            .replace_all(vec![
                make_update(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(1000),
                    1000,
                    1,
                    "ws:primary",
                ),
                make_update(a, owner, vec![0u8; 32], 1000, 1, "ws:primary"),
                make_update(b, owner, vec![0u8; 32], 1000, 1, "ws:primary"),
            ])
            .unwrap();
        store.set_live_feed_active(true);

        let writer_store = Arc::clone(&store);
        let writer = thread::spawn(move || {
            for step in 1u64..=100 {
                let slot = 1000 + step;
                let tag = (step & 0xFF) as u8;
                let _ = writer_store.apply_batch(vec![
                    make_update(
                        CLOCK_ID,
                        SYSVAR_OWNER,
                        make_clock_bytes(slot),
                        slot,
                        step + 1,
                        "ws:primary",
                    ),
                    make_update(a, owner, vec![tag; 32], slot, step + 1, "ws:primary"),
                    make_update(b, owner, vec![tag; 32], slot, step + 1, "ws:primary"),
                ]);
            }
        });

        let auditor = AccountIntegrityAuditor::new();
        let policy = FreshnessPolicy::strict_default(200);
        let required = vec![a, b, CLOCK_ID];
        let mut consistent_captures = 0usize;
        for _ in 0..50 {
            let ctx = CaptureContext::from_live("race".into(), store.head_slot(), 200);
            if let Ok(snap) = capture_route_snapshot_from_store(
                &store,
                &auditor,
                &required,
                &[],
                &CLOCK_ID,
                &observed,
                &HashSet::new(),
                &ctx,
            ) {
                let cert = certify_snapshot(snap, &auditor, &policy, &ctx).unwrap();
                let bytes_a = cert.view().get(&a).unwrap().data.as_ref();
                let bytes_b = cert.view().get(&b).unwrap().data.as_ref();
                // Single-lock apply_batch + single-read-lock bundle guarantees A and B match!
                assert_eq!(
                    bytes_a, bytes_b,
                    "snapshot mixed two different WS versions!"
                );
                consistent_captures += 1;
            }
        }
        writer.join().unwrap();
        assert!(
            consistent_captures > 0,
            "expected at least one consistent capture"
        );
    }

    #[test]
    fn quote_deadline_exceeded_is_classified_explicitly() {
        let past = Instant::now() - Duration::from_secs(2);
        let err = check_quote_deadline(past, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err, StaleDiscardReason::QuoteDeadlineExceeded);
        assert_eq!(err.as_str(), "quote_deadline_exceeded");
    }

    #[test]
    fn exact_quote_span_guard_closes_started_on_early_drop() {
        let auditor = AccountIntegrityAuditor::new();
        let a = Pubkey::new_unique();
        let ctx = CaptureContext::from_live("guard_test".into(), 100, 10);
        let policy = FreshnessPolicy::strict_default(10);
        let view = make_view(
            100,
            vec![
                make_snap(
                    CLOCK_ID,
                    SYSVAR_OWNER,
                    make_clock_bytes(100),
                    100,
                    1,
                    "ws:p",
                ),
                make_snap(a, SPL_TOKEN, vec![1u8; 82], 100, 1, "ws:p"),
            ],
        );
        let snap = capture_route_snapshot(&auditor, &[a, CLOCK_ID], &view, &ctx).unwrap();
        let cert = certify_snapshot(snap, &auditor, &policy, &ctx).unwrap();

        let metrics = global_phase8_metrics();
        let before_started = metrics
            .candidates_exact_quote_started
            .load(Ordering::Relaxed);
        let before_completed = metrics
            .candidates_exact_quote_completed
            .load(Ordering::Relaxed);
        let before_failed = metrics.exact_quote_failure.load(Ordering::Relaxed);

        {
            let _guard = ExactQuoteSpanGuard::start(&cert, 2);
            // Simulate early `?` return without calling finish_success().
        }

        assert_eq!(
            metrics
                .candidates_exact_quote_started
                .load(Ordering::Relaxed),
            before_started + 1
        );
        assert_eq!(
            metrics
                .candidates_exact_quote_completed
                .load(Ordering::Relaxed),
            before_completed + 1
        );
        assert_eq!(
            metrics.exact_quote_failure.load(Ordering::Relaxed),
            before_failed + 1
        );
    }
}
