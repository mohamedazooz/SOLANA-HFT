//! Independent Account Integrity Auditor, HTTP Batch Audit Log, and
//! Pre-Quote `AccountSnapshotCertification` gate.
//!
//! Design invariants:
//! - Completely decoupled from Quote Engine success/profitability.
//! - `Unknown` is NEVER treated as `Valid`.
//! - Slot-aware HTTP vs WS comparison: differing hashes at DIFFERENT slots are
//!   classified as `SlotIncompatible`, never falsely labeled `ProviderDisagreement`.
//! - Static/unchanged accounts whose WS session has an active slot heartbeat
//!   are classified `ValidUnchanged`, not falsely `Stale`.
//! - Zero credentials or query strings are ever stored in audit records.

use arb_ingestion::AccountFeedState;
use arb_types::{now_unix_ns, AccountSnapshot, SnapshotView};
use serde::Serialize;
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use solana_sdk::sysvar::clock::ID as CLOCK_SYSVAR_ID;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const MAX_HTTP_AUDIT_RECORDS: usize = 512;
const MAX_CERTIFICATION_RECORDS: usize = 256;
const MAX_MISSING_KEYS_LISTED: usize = 16;

const SPL_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const SYSVAR_OWNER_ID: Pubkey =
    Pubkey::from_str_const("Sysvar1111111111111111111111111111111111111");
const SPL_MINT_MIN_LEN: usize = 82;
const SPL_TOKEN_ACCOUNT_MIN_LEN: usize = 165;
const CLOCK_SYSVAR_MIN_LEN: usize = 40;

/// Per-account integrity classification maintained independently of quoting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub(super) enum AccountIntegrityStatus {
    Valid,
    ValidUnchanged,
    Stale,
    Missing,
    OwnerMismatch,
    DecodeFailure,
    RevisionMismatch,
    SlotIncompatible,
    ProviderDisagreement,
    SubscriptionFailed,
    Unknown,
}

impl AccountIntegrityStatus {
    /// Only `Valid` and `ValidUnchanged` qualify as valid. `Unknown` is NEVER valid.
    #[allow(dead_code)]
    pub(super) const fn is_valid(self) -> bool {
        matches!(self, Self::Valid | Self::ValidUnchanged)
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::ValidUnchanged => "valid_unchanged",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::OwnerMismatch => "owner_mismatch",
            Self::DecodeFailure => "decode_failure",
            Self::RevisionMismatch => "revision_mismatch",
            Self::SlotIncompatible => "slot_incompatible",
            Self::ProviderDisagreement => "provider_disagreement",
            Self::SubscriptionFailed => "subscription_failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Sanitize a provider URL/label down to host-or-label only (never secrets/paths/queries).
pub(super) fn redact_provider_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown-provider".to_string();
    }
    let without_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let host_only = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host_only.is_empty() {
        "unknown-provider".to_string()
    } else {
        host_only.to_string()
    }
}

/// Per-batch HTTP RPC audit record (bounded ring buffer).
#[derive(Debug, Clone, Serialize)]
pub(super) struct HttpBatchAuditRecord {
    pub request_id: u64,
    pub provider: String,
    pub start_time_ns: u64,
    pub completion_time_ns: u64,
    pub requested_keys_count: usize,
    pub returned_keys_count: usize,
    pub context_slot: u64,
    pub missing_keys: Vec<String>,
    pub missing_keys_count: usize,
    pub duplicate_keys: usize,
    pub failed_keys: usize,
    pub latency_ms: u64,
    pub validation_result: &'static str,
    pub error_class: Option<&'static str>,
}

/// Tracked per-source observation stored by [`AccountIntegrityAuditor`].
#[derive(Debug, Clone)]
pub(super) struct SourceObservation {
    pub slot: u64,
    pub data_hash: u64,
    pub owner: Pubkey,
    #[allow(dead_code)]
    pub data_len: usize,
    #[allow(dead_code)]
    pub provider: String,
    #[allow(dead_code)]
    pub timestamp_ns: u64,
}

/// Live integrity record for one on-chain account pubkey.
#[derive(Debug, Clone)]
pub(super) struct TrackedAccountIntegrity {
    pub latest_http: Option<SourceObservation>,
    pub latest_ws: Option<SourceObservation>,
    pub latest_observed_slot: Option<u64>,
    pub latest_data_hash: Option<u64>,
    pub latest_revision: u64,
    pub owner_valid: Option<bool>,
    pub decode_valid: Option<bool>,
    pub last_update_ts_ns: Option<u64>,
    pub feed_state: AccountFeedState,
    pub http_ws_agreement: &'static str,
    pub integrity_status: AccountIntegrityStatus,
    pub last_error: Option<String>,
}

impl Default for TrackedAccountIntegrity {
    fn default() -> Self {
        Self {
            latest_http: None,
            latest_ws: None,
            latest_observed_slot: None,
            latest_data_hash: None,
            latest_revision: 0,
            owner_valid: None,
            decode_valid: None,
            last_update_ts_ns: None,
            feed_state: AccountFeedState::Pending,
            http_ws_agreement: "none",
            integrity_status: AccountIntegrityStatus::Unknown,
            last_error: None,
        }
    }
}

/// Structured report emitted by the pre-quote `AccountSnapshotCertification` gate.
#[derive(Debug, Clone, Serialize)]
pub(super) struct SnapshotCertificationReport {
    pub snapshot_id: u64,
    pub pool_id: String,
    pub required_accounts: usize,
    pub received_accounts: usize,
    pub validated_accounts: usize,
    pub missing_accounts: Vec<String>,
    pub invalid_accounts: Vec<String>,
    pub provider: String,
    pub context_slots: Vec<u64>,
    pub max_slot_skew: u64,
    pub revision_status: &'static str,
    pub freshness_status: &'static str,
    pub certification_status: &'static str,
    pub rejection_reason: Option<String>,
}

#[derive(Default)]
struct AuditorInner {
    accounts: HashMap<Pubkey, TrackedAccountIntegrity>,
    http_batches: VecDeque<HttpBatchAuditRecord>,
    http_batches_total: u64,
    http_batches_with_missing: u64,
    http_batches_failed: u64,
    http_batches_rate_limited: u64,
    http_batches_timed_out: u64,
    http_observations_total: u64,
    ws_observations_total: u64,
    ws_out_of_order_ignored: u64,
    ws_duplicate_ignored: u64,
    last_ws_slot_heartbeat_ns: Option<u64>,
    last_ws_slot: u64,
    certified_snapshots: u64,
    rejected_snapshots: u64,
    incoherent_snapshots_consumed: u64,
    recent_certifications: VecDeque<SnapshotCertificationReport>,
}

/// Independent live auditor service monitoring HTTP & WS account truth.
pub(super) struct AccountIntegrityAuditor {
    next_request_id: AtomicU64,
    next_snapshot_id: AtomicU64,
    inner: Mutex<AuditorInner>,
}

impl Default for AccountIntegrityAuditor {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountIntegrityAuditor {
    pub(super) fn new() -> Self {
        Self {
            next_request_id: AtomicU64::new(1),
            next_snapshot_id: AtomicU64::new(1),
            inner: Mutex::new(AuditorInner::default()),
        }
    }

    pub(super) fn next_http_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn next_snapshot_id(&self) -> u64 {
        self.next_snapshot_id.fetch_add(1, Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AuditorInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Recompute slot-aware HTTP/WS agreement and current [`AccountIntegrityStatus`].
    fn recompute_status(
        entry: &mut TrackedAccountIntegrity,
        slot_heartbeat_alive: bool,
        now_ns: u64,
        stale_after_ns: u64,
    ) {
        // Explicit validation failures always win.
        if entry.owner_valid == Some(false) {
            entry.integrity_status = AccountIntegrityStatus::OwnerMismatch;
            return;
        }
        if entry.decode_valid == Some(false) {
            entry.integrity_status = AccountIntegrityStatus::DecodeFailure;
            return;
        }
        if entry.feed_state == AccountFeedState::Failed && entry.latest_http.is_none() {
            entry.integrity_status = AccountIntegrityStatus::SubscriptionFailed;
            return;
        }

        // Slot-aware HTTP vs WS comparison.
        match (&entry.latest_http, &entry.latest_ws) {
            (Some(h), Some(w)) => {
                if h.slot == w.slot {
                    if h.data_hash == w.data_hash && h.owner == w.owner {
                        entry.http_ws_agreement = "agree";
                    } else {
                        entry.http_ws_agreement = "disagree_same_slot";
                        entry.integrity_status = AccountIntegrityStatus::ProviderDisagreement;
                        entry.last_error = Some(format!(
                            "same-slot disagreement at slot {}: http_hash={:016x} ws_hash={:016x}",
                            h.slot, h.data_hash, w.data_hash
                        ));
                        return;
                    }
                } else {
                    // Never claim a bug when slots differ.
                    entry.http_ws_agreement = "slot_incompatible";
                }
            }
            (Some(_), None) => entry.http_ws_agreement = "http_only",
            (None, Some(_)) => entry.http_ws_agreement = "ws_only",
            (None, None) => {
                entry.http_ws_agreement = "none";
                if matches!(entry.integrity_status, AccountIntegrityStatus::Missing) {
                    return;
                }
                entry.integrity_status = AccountIntegrityStatus::Unknown;
                return;
            }
        }

        // Freshness check respecting static/unchanged accounts on a live stream.
        let age_ns = entry
            .last_update_ts_ns
            .map(|ts| now_ns.saturating_sub(ts))
            .unwrap_or(u64::MAX);
        if age_ns > stale_after_ns {
            if slot_heartbeat_alive
                && matches!(
                    entry.feed_state,
                    AccountFeedState::Healthy | AccountFeedState::Confirmed
                )
            {
                entry.integrity_status = AccountIntegrityStatus::ValidUnchanged;
            } else {
                entry.integrity_status = AccountIntegrityStatus::Stale;
            }
            return;
        }

        // Only mark Valid when we actually have at least one observation and no error.
        if entry.latest_observed_slot.is_some() {
            entry.integrity_status = AccountIntegrityStatus::Valid;
        } else {
            entry.integrity_status = AccountIntegrityStatus::Unknown;
        }
    }

    pub(super) fn record_slot_heartbeat(&self, slot: u64) {
        let now_ns = now_unix_ns().0;
        let mut inner = self.lock();
        inner.last_ws_slot_heartbeat_ns = Some(now_ns);
        inner.last_ws_slot = inner.last_ws_slot.max(slot);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_http_observation(
        &self,
        pubkey: Pubkey,
        slot: u64,
        owner: Pubkey,
        data_len: usize,
        data_hash: u64,
        provider_raw: &str,
        owner_valid: Option<bool>,
        decode_valid: Option<bool>,
        error: Option<String>,
    ) {
        let now_ns = now_unix_ns().0;
        let provider = redact_provider_label(provider_raw);
        let mut inner = self.lock();
        inner.http_observations_total = inner.http_observations_total.saturating_add(1);
        let slot_alive = inner
            .last_ws_slot_heartbeat_ns
            .is_some_and(|ts| now_ns.saturating_sub(ts) <= 30_000_000_000);
        let entry = inner.accounts.entry(pubkey).or_default();
        let should_update_http = entry
            .latest_http
            .as_ref()
            .is_none_or(|prev| slot >= prev.slot);
        if should_update_http {
            let changed = entry
                .latest_data_hash
                .is_none_or(|prev_hash| prev_hash != data_hash);
            if changed && entry.latest_observed_slot.is_none_or(|prev| slot >= prev) {
                entry.latest_revision = entry.latest_revision.saturating_add(1);
                entry.latest_data_hash = Some(data_hash);
            }
            if entry.latest_observed_slot.is_none_or(|prev| slot >= prev) {
                entry.latest_observed_slot = Some(slot);
            }
            entry.latest_http = Some(SourceObservation {
                slot,
                data_hash,
                owner,
                data_len,
                provider,
                timestamp_ns: now_ns,
            });
            entry.last_update_ts_ns = Some(now_ns);
        }
        if let Some(ov) = owner_valid {
            entry.owner_valid = Some(ov);
        }
        if let Some(dv) = decode_valid {
            entry.decode_valid = Some(dv);
        }
        if error.is_some() {
            entry.last_error = error;
        }
        Self::recompute_status(entry, slot_alive, now_ns, 30_000_000_000);
    }

    pub(super) fn record_missing_account(&self, pubkey: Pubkey, error: impl Into<String>) {
        let mut inner = self.lock();
        let entry = inner.accounts.entry(pubkey).or_default();
        entry.integrity_status = AccountIntegrityStatus::Missing;
        entry.last_error = Some(error.into());
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_ws_observation(
        &self,
        pubkey: Pubkey,
        slot: u64,
        owner: Pubkey,
        data_len: usize,
        data_hash: u64,
        provider_raw: &str,
        accepted: bool,
    ) {
        let now_ns = now_unix_ns().0;
        let provider = redact_provider_label(provider_raw);
        let mut inner = self.lock();
        inner.ws_observations_total = inner.ws_observations_total.saturating_add(1);
        let slot_alive = inner
            .last_ws_slot_heartbeat_ns
            .is_some_and(|ts| now_ns.saturating_sub(ts) <= 30_000_000_000);
        let entry = inner.accounts.entry(pubkey).or_default();
        if !accepted {
            entry.last_error = Some(format!("ws update rejected by AccountStore at slot {slot}"));
            entry.integrity_status = AccountIntegrityStatus::RevisionMismatch;
            return;
        }
        if let Some(prev) = &entry.latest_ws {
            if slot < prev.slot {
                // Out-of-order: never overwrite newer state!
                inner.ws_out_of_order_ignored = inner.ws_out_of_order_ignored.saturating_add(1);
                return;
            }
            if slot == prev.slot && data_hash == prev.data_hash && owner == prev.owner {
                // Duplicate payload at same slot.
                entry.feed_state = AccountFeedState::Healthy;
                entry.last_update_ts_ns = Some(now_ns);
                Self::recompute_status(entry, slot_alive, now_ns, 30_000_000_000);
                inner.ws_duplicate_ignored = inner.ws_duplicate_ignored.saturating_add(1);
                return;
            }
        }
        let changed = entry
            .latest_data_hash
            .is_none_or(|prev_hash| prev_hash != data_hash);
        if changed && entry.latest_observed_slot.is_none_or(|prev| slot >= prev) {
            entry.latest_revision = entry.latest_revision.saturating_add(1);
            entry.latest_data_hash = Some(data_hash);
        }
        if entry.latest_observed_slot.is_none_or(|prev| slot >= prev) {
            entry.latest_observed_slot = Some(slot);
        }
        entry.latest_ws = Some(SourceObservation {
            slot,
            data_hash,
            owner,
            data_len,
            provider,
            timestamp_ns: now_ns,
        });
        entry.feed_state = AccountFeedState::Healthy;
        entry.last_update_ts_ns = Some(now_ns);
        Self::recompute_status(entry, slot_alive, now_ns, 30_000_000_000);
    }

    #[allow(dead_code)]
    pub(super) fn record_feed_state(&self, pubkey: Pubkey, state: AccountFeedState) {
        let now_ns = now_unix_ns().0;
        let mut inner = self.lock();
        let slot_alive = inner
            .last_ws_slot_heartbeat_ns
            .is_some_and(|ts| now_ns.saturating_sub(ts) <= 30_000_000_000);
        let entry = inner.accounts.entry(pubkey).or_default();
        entry.feed_state = state;
        Self::recompute_status(entry, slot_alive, now_ns, 30_000_000_000);
    }

    pub(super) fn record_http_batch(&self, mut record: HttpBatchAuditRecord) {
        record.provider = redact_provider_label(&record.provider);
        let mut inner = self.lock();
        inner.http_batches_total = inner.http_batches_total.saturating_add(1);
        if record.missing_keys_count > 0 {
            inner.http_batches_with_missing = inner.http_batches_with_missing.saturating_add(1);
        }
        if record.failed_keys > 0 || record.validation_result != "ok" {
            inner.http_batches_failed = inner.http_batches_failed.saturating_add(1);
        }
        if record.error_class == Some("rate_limited") {
            inner.http_batches_rate_limited = inner.http_batches_rate_limited.saturating_add(1);
        } else if record.error_class == Some("timeout") {
            inner.http_batches_timed_out = inner.http_batches_timed_out.saturating_add(1);
        }
        if inner.http_batches.len() >= MAX_HTTP_AUDIT_RECORDS {
            inner.http_batches.pop_front();
        }
        inner.http_batches.push_back(record);
    }

    pub(super) fn record_certification(&self, report: SnapshotCertificationReport) {
        let mut inner = self.lock();
        if report.certification_status == "certified" {
            inner.certified_snapshots = inner.certified_snapshots.saturating_add(1);
        } else {
            inner.rejected_snapshots = inner.rejected_snapshots.saturating_add(1);
        }
        if inner.recent_certifications.len() >= MAX_CERTIFICATION_RECORDS {
            inner.recent_certifications.pop_front();
        }
        inner.recent_certifications.push_back(report);
    }

    /// Check whether any key in `keys` currently has an unresolved same-slot
    /// provider disagreement in the auditor.
    pub(super) fn has_unresolved_provider_disagreement(&self, keys: &[Pubkey]) -> Option<Pubkey> {
        let inner = self.lock();
        for key in keys {
            if let Some(entry) = inner.accounts.get(key) {
                if entry.integrity_status == AccountIntegrityStatus::ProviderDisagreement {
                    return Some(*key);
                }
            }
        }
        None
    }

    pub(super) fn account_status(&self, pubkey: &Pubkey) -> AccountIntegrityStatus {
        self.lock()
            .accounts
            .get(pubkey)
            .map_or(AccountIntegrityStatus::Unknown, |e| e.integrity_status)
    }

    #[cfg(test)]
    pub(super) fn account_entry(&self, pubkey: &Pubkey) -> Option<TrackedAccountIntegrity> {
        self.lock().accounts.get(pubkey).cloned()
    }

    pub(super) fn summary_json(&self) -> Value {
        let inner = self.lock();
        let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut agree = 0usize;
        let mut disagree_same_slot = 0usize;
        let mut slot_incompatible = 0usize;
        let mut http_only = 0usize;
        let mut ws_only = 0usize;
        let mut feed_counts: BTreeMap<&'static str, usize> = BTreeMap::new();

        for entry in inner.accounts.values() {
            *counts.entry(entry.integrity_status.as_str()).or_insert(0) += 1;
            *feed_counts.entry(entry.feed_state.as_str()).or_insert(0) += 1;
            match entry.http_ws_agreement {
                "agree" => agree += 1,
                "disagree_same_slot" => disagree_same_slot += 1,
                "slot_incompatible" => slot_incompatible += 1,
                "http_only" => http_only += 1,
                "ws_only" => ws_only += 1,
                _ => {}
            }
        }

        let valid = counts.get("valid").copied().unwrap_or(0);
        let valid_unchanged = counts.get("valid_unchanged").copied().unwrap_or(0);
        let unknown = counts.get("unknown").copied().unwrap_or(0);
        let total = inner.accounts.len();
        let invalid = total
            .saturating_sub(valid)
            .saturating_sub(valid_unchanged)
            .saturating_sub(unknown);

        let batch_sample: Vec<&HttpBatchAuditRecord> = inner.http_batches.iter().take(20).collect();
        let cert_sample: Vec<&SnapshotCertificationReport> =
            inner.recent_certifications.iter().rev().take(20).collect();

        json!({
            "total_accounts": total,
            "validated_accounts": valid + valid_unchanged,
            "valid_accounts": valid,
            "valid_unchanged_accounts": valid_unchanged,
            "invalid_accounts": invalid,
            "unknown_accounts": unknown,
            "status_counts": counts,
            "feed_state_counts": feed_counts,
            "http_ws_agreement": {
                "agree": agree,
                "disagree_same_slot": disagree_same_slot,
                "slot_incompatible": slot_incompatible,
                "http_only": http_only,
                "ws_only": ws_only,
            },
            "http_audit": {
                "batches_total": inner.http_batches_total,
                "batches_with_missing_keys": inner.http_batches_with_missing,
                "batches_failed": inner.http_batches_failed,
                "batches_rate_limited": inner.http_batches_rate_limited,
                "batches_timed_out": inner.http_batches_timed_out,
                "observations_total": inner.http_observations_total,
                "recent_sample": batch_sample,
            },
            "ws_audit": {
                "observations_total": inner.ws_observations_total,
                "out_of_order_ignored": inner.ws_out_of_order_ignored,
                "duplicate_ignored": inner.ws_duplicate_ignored,
                "last_slot_heartbeat": inner.last_ws_slot,
            },
            "snapshot_certification": {
                "certified_snapshots": inner.certified_snapshots,
                "rejected_snapshots": inner.rejected_snapshots,
                "incoherent_snapshots_consumed": inner.incoherent_snapshots_consumed,
                "recent_sample": cert_sample,
            }
        })
    }
}

static GLOBAL_AUDITOR: OnceLock<AccountIntegrityAuditor> = OnceLock::new();

pub(super) fn global_auditor() -> &'static AccountIntegrityAuditor {
    GLOBAL_AUDITOR.get_or_init(AccountIntegrityAuditor::new)
}

/// Basic owner/layout sanity validation for known account families before quoting.
fn basic_account_layout_error(key: &Pubkey, snap: &AccountSnapshot) -> Option<&'static str> {
    if *key == CLOCK_SYSVAR_ID {
        if snap.owner != SYSVAR_OWNER_ID {
            return Some("clock_owner_mismatch");
        }
        if snap.data.len() < CLOCK_SYSVAR_MIN_LEN {
            return Some("clock_layout_too_short");
        }
        return None;
    }
    if snap.owner == Pubkey::default() {
        return Some("zero_owner_program");
    }
    if snap.data.is_empty() {
        return Some("empty_account_data");
    }
    if snap.owner == SPL_TOKEN_PROGRAM_ID || snap.owner == TOKEN_2022_PROGRAM_ID {
        if snap.data.len() < SPL_MINT_MIN_LEN {
            return Some("token_or_mint_layout_too_short");
        }
        // Reject lengths strictly between Mint (82) and Token Account (165)
        // when not matching classic mint/account layout.
        if snap.data.len() > SPL_MINT_MIN_LEN && snap.data.len() < SPL_TOKEN_ACCOUNT_MIN_LEN {
            return Some("token_or_mint_layout_invalid_length");
        }
    }
    None
}

/// Pre-quote `AccountSnapshotCertification` gate.
///
/// MUST run before `marginal_spread_filter` / Exact Quote.
/// Fails closed if ANY required account is missing, has invalid owner/layout,
/// violates slot coherence, exceeds freshness limits, or has an unresolved
/// same-slot provider disagreement.
#[allow(clippy::too_many_arguments)]
pub(super) fn certify_snapshot_before_quote(
    auditor: &AccountIntegrityAuditor,
    pool_id: &str,
    required_keys: &[Pubkey],
    view: &SnapshotView,
    head_slot: u64,
    max_slot_skew: u64,
    max_staleness_slots: u64,
    revision_consistent: bool,
) -> Result<SnapshotCertificationReport, Box<(SnapshotCertificationReport, String)>> {
    let snapshot_id = auditor.next_snapshot_id();
    let mut missing_accounts = Vec::new();
    let mut invalid_accounts = Vec::new();
    let mut context_slots = Vec::new();
    let mut validated_accounts = 0usize;
    let mut received_accounts = 0usize;
    let mut provider = String::from("unknown");
    let mut min_slot = u64::MAX;
    let mut max_slot = 0u64;

    for key in required_keys {
        let Some(snap) = view.get(key) else {
            missing_accounts.push(key.to_string());
            auditor.record_missing_account(*key, "missing from snapshot at certification gate");
            continue;
        };
        received_accounts += 1;
        if provider == "unknown" {
            provider = redact_provider_label(&snap.provider.0);
        }
        min_slot = min_slot.min(snap.slot.0);
        max_slot = max_slot.max(snap.slot.0);
        if !context_slots.contains(&snap.slot.0) {
            context_slots.push(snap.slot.0);
        }
        if let Some(err) = basic_account_layout_error(key, snap) {
            invalid_accounts.push(format!("{key}:{err}"));
            auditor.record_http_observation(
                *key,
                snap.slot.0,
                snap.owner,
                snap.data.len(),
                snap.data_digest(),
                &snap.provider.0,
                Some(!err.contains("owner")),
                Some(!err.contains("layout") && !err.contains("empty")),
                Some(err.to_string()),
            );
        } else {
            validated_accounts += 1;
        }
    }
    context_slots.sort_unstable();
    let max_slot_skew_observed = if min_slot == u64::MAX {
        0
    } else {
        max_slot.saturating_sub(min_slot)
    };

    let revision_status = if revision_consistent {
        "consistent"
    } else {
        "revision_mismatch"
    };
    let freshness_status = if view.clock.slot.0 == 0 {
        "missing_clock_slot"
    } else if head_slot > 0 && view.clock.slot.0.saturating_add(max_staleness_slots) < head_slot {
        "stale"
    } else {
        "fresh"
    };

    let rejection_reason = if !missing_accounts.is_empty() {
        Some(format!(
            "missing_required_accounts: {}",
            missing_accounts
                .iter()
                .take(MAX_MISSING_KEYS_LISTED)
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        ))
    } else if !invalid_accounts.is_empty() {
        Some(format!(
            "invalid_accounts: {}",
            invalid_accounts
                .iter()
                .take(MAX_MISSING_KEYS_LISTED)
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        ))
    } else if !revision_consistent {
        Some("revision_mismatch_between_discovery_and_quote".to_string())
    } else if max_slot_skew_observed > max_slot_skew {
        Some(format!(
            "slot_skew_exceeded: observed={max_slot_skew_observed} max={max_slot_skew}"
        ))
    } else if freshness_status != "fresh" {
        Some(format!(
            "snapshot_freshness_{freshness_status}: clock_slot={} head_slot={head_slot} max_lag={max_staleness_slots}",
            view.clock.slot.0
        ))
    } else {
        auditor
            .has_unresolved_provider_disagreement(required_keys)
            .map(|conflict_key| format!("unresolved_provider_disagreement: {conflict_key}"))
    };

    let certification_status = if rejection_reason.is_none() {
        "certified"
    } else {
        "rejected"
    };
    let report = SnapshotCertificationReport {
        snapshot_id,
        pool_id: pool_id.to_string(),
        required_accounts: required_keys.len(),
        received_accounts,
        validated_accounts,
        missing_accounts,
        invalid_accounts,
        provider,
        context_slots,
        max_slot_skew: max_slot_skew_observed,
        revision_status,
        freshness_status,
        certification_status,
        rejection_reason: rejection_reason.clone(),
    };
    auditor.record_certification(report.clone());
    match rejection_reason {
        None => Ok(report),
        Some(reason) => Err(Box::new((report, reason))),
    }
}

/// Helper to classify an RPC error string into a compact audit error class.
pub(super) fn classify_http_audit_error(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("too many requests") || lower.contains("rate limit")
    {
        "rate_limited"
    } else if lower.contains("403") || lower.contains("forbidden") || lower.contains("unauthorized")
    {
        "forbidden"
    } else if lower.contains("timeout") || lower.contains("timed out") || lower.contains("deadline")
    {
        "timeout"
    } else {
        "transport_or_rpc_error"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::sync::Arc;

    fn make_snap(
        pubkey: Pubkey,
        owner: Pubkey,
        data: Vec<u8>,
        slot: u64,
        provider: &str,
    ) -> AccountSnapshot {
        AccountSnapshot {
            pubkey,
            owner,
            data: Arc::from(data),
            slot: Slot(slot),
            write_version: WriteVersion(1),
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
    fn fault_injection_unknown_is_never_valid() {
        let auditor = AccountIntegrityAuditor::new();
        let key = Pubkey::new_unique();
        assert_eq!(
            auditor.account_status(&key),
            AccountIntegrityStatus::Unknown
        );
        assert!(!auditor.account_status(&key).is_valid());
    }

    #[test]
    fn fault_injection_duplicate_and_out_of_order_ws_updates() {
        let auditor = AccountIntegrityAuditor::new();
        let key = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        auditor.record_ws_observation(key, 100, owner, 82, 0xAAAA, "ws-shard-0", true);
        let rev_after_first = auditor.account_entry(&key).unwrap().latest_revision;
        assert_eq!(rev_after_first, 1);

        // Out-of-order lower slot must NOT overwrite slot 100 / hash 0xAAAA.
        auditor.record_ws_observation(key, 99, owner, 82, 0xBBBB, "ws-shard-0", true);
        let after_ooo = auditor.account_entry(&key).unwrap();
        assert_eq!(after_ooo.latest_observed_slot, Some(100));
        assert_eq!(after_ooo.latest_data_hash, Some(0xAAAA));
        assert_eq!(after_ooo.latest_revision, 1);

        // Duplicate same slot + same hash must NOT bump revision.
        auditor.record_ws_observation(key, 100, owner, 82, 0xAAAA, "ws-shard-0", true);
        let after_dup = auditor.account_entry(&key).unwrap();
        assert_eq!(after_dup.latest_revision, 1);

        let summary = auditor.summary_json();
        assert_eq!(summary["ws_audit"]["out_of_order_ignored"], 1);
        assert_eq!(summary["ws_audit"]["duplicate_ignored"], 1);
    }

    #[test]
    fn fault_injection_slot_aware_http_ws_agreement() {
        let auditor = AccountIntegrityAuditor::new();
        let key = Pubkey::new_unique();
        let owner = Pubkey::new_unique();

        // Different slots + different hashes => SlotIncompatible (NOT ProviderDisagreement!)
        auditor.record_http_observation(
            key,
            100,
            owner,
            82,
            0x1111,
            "https://rpc-a.example/secret?api-key=xyz",
            Some(true),
            Some(true),
            None,
        );
        auditor.record_ws_observation(key, 101, owner, 82, 0x2222, "ws-shard-0", true);
        let entry = auditor.account_entry(&key).unwrap();
        assert_eq!(entry.http_ws_agreement, "slot_incompatible");
        assert_ne!(
            entry.integrity_status,
            AccountIntegrityStatus::ProviderDisagreement
        );
        assert_eq!(entry.latest_http.unwrap().provider, "rpc-a.example");

        // Same slot + different hashes => ProviderDisagreement!
        auditor.record_http_observation(
            key,
            101,
            owner,
            82,
            0x3333,
            "https://rpc-a.example/secret?api-key=xyz",
            Some(true),
            Some(true),
            None,
        );
        assert_eq!(
            auditor.account_status(&key),
            AccountIntegrityStatus::ProviderDisagreement
        );
    }

    #[test]
    fn fault_injection_certification_rejects_missing_invalid_slot_and_conflict() {
        let auditor = AccountIntegrityAuditor::new();
        let pool = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let owner = Pubkey::new_unique();

        // 1. Missing account
        let view_missing = make_view(
            200,
            vec![make_snap(pool, owner, vec![1u8; 200], 200, "rpc-a")],
        );
        let err = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_missing,
            200,
            0,
            16,
            true,
        )
        .unwrap_err();
        assert_eq!(err.0.certification_status, "rejected");
        assert!(err.1.contains("missing_required_accounts"));

        // 2. Invalid owner (zero owner)
        let view_bad_owner = make_view(
            200,
            vec![
                make_snap(pool, Pubkey::default(), vec![1u8; 200], 200, "rpc-a"),
                make_snap(mint, SPL_TOKEN_PROGRAM_ID, vec![1u8; 82], 200, "rpc-a"),
            ],
        );
        let err = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_bad_owner,
            200,
            0,
            16,
            true,
        )
        .unwrap_err();
        assert!(err.1.contains("zero_owner_program"));

        // 3. Invalid layout (SPL mint too short)
        let view_bad_layout = make_view(
            200,
            vec![
                make_snap(pool, owner, vec![1u8; 200], 200, "rpc-a"),
                make_snap(mint, SPL_TOKEN_PROGRAM_ID, vec![1u8; 40], 200, "rpc-a"),
            ],
        );
        let err = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_bad_layout,
            200,
            0,
            16,
            true,
        )
        .unwrap_err();
        assert!(err.1.contains("token_or_mint_layout_too_short"));

        // 4. Slot skew exceeded
        let view_skew = make_view(
            201,
            vec![
                make_snap(pool, owner, vec![1u8; 200], 200, "rpc-a"),
                make_snap(mint, SPL_TOKEN_PROGRAM_ID, vec![1u8; 82], 201, "rpc-a"),
            ],
        );
        let err = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_skew,
            201,
            0,
            16,
            true,
        )
        .unwrap_err();
        assert!(err.1.contains("slot_skew_exceeded"));

        // 5. Revision mismatch
        let view_ok = make_view(
            200,
            vec![
                make_snap(pool, owner, vec![1u8; 200], 200, "rpc-a"),
                make_snap(mint, SPL_TOKEN_PROGRAM_ID, vec![1u8; 82], 200, "rpc-a"),
            ],
        );
        let err = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_ok,
            200,
            0,
            16,
            false,
        )
        .unwrap_err();
        assert!(err.1.contains("revision_mismatch"));

        // 6. Clean certified snapshot passes!
        let ok = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_ok,
            200,
            0,
            16,
            true,
        )
        .unwrap();
        assert_eq!(ok.certification_status, "certified");
        assert_eq!(ok.validated_accounts, 2);

        // 7. Unresolved provider disagreement blocks certification!
        auditor.record_http_observation(
            pool,
            200,
            owner,
            200,
            0xAAAA,
            "rpc-a",
            Some(true),
            Some(true),
            None,
        );
        auditor.record_ws_observation(pool, 200, owner, 200, 0xBBBB, "ws-0", true);
        let err = certify_snapshot_before_quote(
            &auditor,
            &pool.to_string(),
            &[pool, mint],
            &view_ok,
            200,
            0,
            16,
            true,
        )
        .unwrap_err();
        assert!(err.1.contains("unresolved_provider_disagreement"));
    }

    #[test]
    fn fault_injection_http_batch_timeout_and_429_recorded() {
        let auditor = AccountIntegrityAuditor::new();
        assert_eq!(
            classify_http_audit_error("HTTP status client error (429 Too Many Requests)"),
            "rate_limited"
        );
        assert_eq!(
            classify_http_audit_error("operation timed out after 5000ms"),
            "timeout"
        );
        assert_eq!(classify_http_audit_error("403 Forbidden"), "forbidden");

        auditor.record_http_batch(HttpBatchAuditRecord {
            request_id: auditor.next_http_request_id(),
            provider: "https://rpc.example/key123".to_string(),
            start_time_ns: 10,
            completion_time_ns: 20,
            requested_keys_count: 5,
            returned_keys_count: 0,
            context_slot: 0,
            missing_keys: vec![],
            missing_keys_count: 0,
            duplicate_keys: 0,
            failed_keys: 5,
            latency_ms: 5000,
            validation_result: "timeout",
            error_class: Some("timeout"),
        });
        auditor.record_http_batch(HttpBatchAuditRecord {
            request_id: auditor.next_http_request_id(),
            provider: "https://rpc.example/key123".to_string(),
            start_time_ns: 30,
            completion_time_ns: 40,
            requested_keys_count: 5,
            returned_keys_count: 0,
            context_slot: 0,
            missing_keys: vec![],
            missing_keys_count: 0,
            duplicate_keys: 0,
            failed_keys: 5,
            latency_ms: 120,
            validation_result: "rate_limited",
            error_class: Some("rate_limited"),
        });
        let summary = auditor.summary_json();
        assert_eq!(summary["http_audit"]["batches_total"], 2);
        assert_eq!(summary["http_audit"]["batches_timed_out"], 1);
        assert_eq!(summary["http_audit"]["batches_rate_limited"], 1);
        assert_eq!(
            summary["http_audit"]["recent_sample"][0]["provider"],
            "rpc.example"
        );
    }

    #[test]
    fn fault_injection_static_unchanged_with_live_heartbeat_is_valid_unchanged() {
        let mut entry = TrackedAccountIntegrity::default();
        let owner = Pubkey::new_unique();
        entry.latest_ws = Some(SourceObservation {
            slot: 500,
            data_hash: 0xDEAD,
            owner,
            data_len: 82,
            provider: "ws-0".to_string(),
            timestamp_ns: 1_000,
        });
        entry.latest_observed_slot = Some(500);
        entry.latest_data_hash = Some(0xDEAD);
        entry.last_update_ts_ns = Some(1_000);
        entry.feed_state = AccountFeedState::Healthy;

        // 60 seconds later WITH live slot heartbeat -> ValidUnchanged (NOT Stale!)
        AccountIntegrityAuditor::recompute_status(&mut entry, true, 61_000_000_000, 30_000_000_000);
        assert_eq!(
            entry.integrity_status,
            AccountIntegrityStatus::ValidUnchanged
        );
        assert!(entry.integrity_status.is_valid());

        // 60 seconds later WITHOUT live slot heartbeat -> Stale!
        AccountIntegrityAuditor::recompute_status(
            &mut entry,
            false,
            61_000_000_000,
            30_000_000_000,
        );
        assert_eq!(entry.integrity_status, AccountIntegrityStatus::Stale);
        assert!(!entry.integrity_status.is_valid());
    }
}
