//! Crash-safe, idempotent WAL-backed journal for submitted V1 transactions and bundles.
//!
//! Tracks the full institutional lifecycle (`created -> simulated -> signed ->
//! journaled -> dispatched -> inflight -> landed | expired | failed -> settled`),
//! freezes oracle provenance at dispatch time (A3), stores expected metrics for
//! post-settlement deviation analysis (A5), and prevents duplicate (signature,
//! blockhash) dispatch (Phase 5 §10.1 / B5).

use arb_types::FeeEntry;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const JOURNAL_VERSION: u32 = 4;
const MAX_JOURNAL_ENTRIES: usize = 100_000;
const MAX_TERMINAL_KEYS: usize = 100_000;
const COMPACT_EVERY_WAL_OPS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PendingRef {
    Signature(String),
    Bundle(String),
}

impl PendingRef {
    pub fn key(&self) -> String {
        match self {
            Self::Signature(value) => format!("sig:{value}"),
            Self::Bundle(value) => format!("bundle:{value}"),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JournalOutcome {
    AwaitingFinality,
    FinalizedSuccessAwaitingReconciliation,
    FinalizedFailureAwaitingReconciliation,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleStage {
    Created,
    Simulated,
    Signed,
    #[default]
    Journaled,
    Dispatched,
    Inflight,
    Landed,
    Expired,
    Failed,
    Settled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingSubmission {
    pub reference: PendingRef,
    pub fee_lamports: u64,
    pub cost_lamports: u64,
    /// Expected quote PnL in lamports; unavailable when token valuation is missing.
    #[serde(default)]
    pub expected_net_profit_lamports: Option<i64>,
    pub submitted_at_ms: u64,
    pub outcome: JournalOutcome,
    #[serde(default)]
    pub lifecycle_stage: LifecycleStage,
    #[serde(default)]
    pub blockhash: Option<String>,
    #[serde(default)]
    pub transaction_signature: Option<String>,
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub bundle_correlation_checked: bool,
    #[serde(default)]
    pub wallet: String,
    #[serde(default)]
    pub loan_ata: String,
    #[serde(default)]
    pub loan_mint: String,
    #[serde(default)]
    pub raw_per_lamport: Option<(u64, u64)>,
    #[serde(default)]
    pub oracle_id: Option<String>,
    #[serde(default)]
    pub oracle_slot: Option<u64>,
    #[serde(default)]
    pub oracle_timestamp_ms: Option<u64>,
    #[serde(default)]
    pub oracle_source: Option<String>,
    #[serde(default)]
    pub expected_gross_raw: i128,
    #[serde(default)]
    pub expected_p_land_bps: u16,
    #[serde(default)]
    pub tip_accounts: Vec<String>,
    #[serde(default)]
    pub tip_accounts_captured: bool,
    #[serde(default)]
    pub expected_tip_lamports: u64,
    #[serde(default)]
    pub expected_fee_entries: Vec<FeeEntry>,
    #[serde(default)]
    pub expected_compute_unit_limit: Option<u32>,
    #[serde(default)]
    pub expected_compute_units_consumed: Option<u64>,
    #[serde(default)]
    pub reconciled: bool,
    #[serde(default)]
    pub realized_pnl_lamports: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalState {
    version: u32,
    pending: Vec<PendingSubmission>,
    terminal_keys: HashSet<String>,
    terminal_order: VecDeque<String>,
}

impl Default for JournalState {
    fn default() -> Self {
        Self {
            version: JOURNAL_VERSION,
            pending: Vec::new(),
            terminal_keys: HashSet::new(),
            terminal_order: VecDeque::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WalEvent {
    Insert {
        submission: Box<PendingSubmission>,
    },
    MarkOutcome {
        key: String,
        outcome: JournalOutcome,
    },
    SetBundleId {
        key: String,
        bundle_id: String,
    },
    MarkBundleChecked {
        key: String,
    },
    UpdateContext {
        key: String,
        fee_lamports: u64,
        cost_lamports: u64,
        #[serde(default)]
        expected_net_profit_lamports: Option<i64>,
        #[serde(default)]
        expected_tip_lamports: u64,
        wallet: String,
        loan_ata: String,
        loan_mint: String,
        raw_per_lamport: Option<(u64, u64)>,
        tip_accounts: Vec<String>,
    },
    SetExpectedAudit {
        key: String,
        expected_gross_raw: i128,
        expected_p_land_bps: u16,
        oracle_id: Option<String>,
        oracle_slot: Option<u64>,
        oracle_timestamp_ms: Option<u64>,
        oracle_source: Option<String>,
    },
    SetExpectedCosts {
        key: String,
        fee_entries: Vec<FeeEntry>,
        compute_unit_limit: Option<u32>,
        compute_units_consumed: Option<u64>,
    },
    SetSignature {
        key: String,
        signature: String,
    },
    SetLifecycle {
        key: String,
        stage: LifecycleStage,
    },
    MarkReconciled {
        key: String,
        realized_pnl_lamports: i64,
    },
}

/// Single-process WAL-backed crash-safe journal. Corrupt/unknown journals fail closed.
pub struct SubmissionJournal {
    path: PathBuf,
    wal_path: PathBuf,
    state: JournalState,
    wal_ops_since_compact: usize,
}

impl SubmissionJournal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let wal_path = PathBuf::from(format!("{}.wal.jsonl", path.display()));
        let mut migrated_from_old = false;
        let mut state = if path.exists() {
            let mut bytes = Vec::new();
            File::open(&path)
                .and_then(|mut f| f.read_to_end(&mut bytes))
                .map_err(|e| format!("read submission journal {}: {e}", path.display()))?;
            let parsed: JournalState = serde_json::from_slice(&bytes)
                .map_err(|e| format!("decode submission journal {}: {e}", path.display()))?;
            if parsed.version != 2 && parsed.version != 3 && parsed.version != JOURNAL_VERSION {
                return Err(format!(
                    "unsupported submission journal version {}",
                    parsed.version
                ));
            }
            if parsed.pending.len() > MAX_JOURNAL_ENTRIES
                || parsed.terminal_order.len() > MAX_TERMINAL_KEYS
            {
                return Err("submission journal exceeds configured safety bounds".into());
            }
            let ordered: HashSet<String> = parsed.terminal_order.iter().cloned().collect();
            if ordered.len() != parsed.terminal_order.len() || ordered != parsed.terminal_keys {
                return Err("submission journal terminal-key index is inconsistent".into());
            }
            let mut seen = HashSet::new();
            if parsed
                .pending
                .iter()
                .any(|item| !seen.insert(item.reference.key()))
            {
                return Err("submission journal contains duplicate pending references".into());
            }
            migrated_from_old = parsed.version != JOURNAL_VERSION;
            let mut migrated = parsed;
            migrated.version = JOURNAL_VERSION;
            migrated
        } else {
            JournalState::default()
        };

        let mut wal_ops = 0usize;
        if wal_path.exists() {
            let file = File::open(&wal_path)
                .map_err(|e| format!("open submission journal WAL {}: {e}", wal_path.display()))?;
            for line in BufReader::new(file).lines() {
                let line = line.map_err(|e| format!("read journal WAL line: {e}"))?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let event: WalEvent = serde_json::from_str(trimmed)
                    .map_err(|e| format!("decode journal WAL event: {e}"))?;
                Self::apply_event_in_memory(&mut state, event)?;
                wal_ops += 1;
            }
        }

        let journal = Self {
            path,
            wal_path,
            state,
            wal_ops_since_compact: wal_ops,
        };
        if migrated_from_old {
            journal.persist_state(&journal.state)?;
        }
        Ok(journal)
    }

    pub fn pending(&self) -> Vec<PendingSubmission> {
        self.state.pending.clone()
    }

    /// Idempotency check across signature and `(signature, blockhash)` (Phase 5 §10.1).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn contains_idempotency_key(&self, signature: &str, blockhash: Option<&str>) -> bool {
        Self::state_contains_idempotency_key(&self.state, signature, blockhash)
    }

    fn state_contains_idempotency_key(
        state: &JournalState,
        signature: &str,
        blockhash: Option<&str>,
    ) -> bool {
        let sig_key = format!("sig:{signature}");
        if state.terminal_keys.contains(&sig_key) {
            return true;
        }
        state.pending.iter().any(|item| {
            item.reference.key() == sig_key
                || item.transaction_signature.as_deref() == Some(signature)
                    && (blockhash.is_none() || item.blockhash.as_deref() == blockhash)
        })
    }

    fn apply_event_in_memory(state: &mut JournalState, event: WalEvent) -> Result<bool, String> {
        match event {
            WalEvent::Insert { submission } => {
                let key = submission.reference.key();
                let sig_duplicate =
                    submission
                        .transaction_signature
                        .as_deref()
                        .is_some_and(|sig| {
                            Self::state_contains_idempotency_key(
                                state,
                                sig,
                                submission.blockhash.as_deref(),
                            )
                        });
                if state.terminal_keys.contains(&key)
                    || state.pending.iter().any(|item| item.reference.key() == key)
                    || sig_duplicate
                {
                    return Ok(false);
                }
                if state.pending.len() >= MAX_JOURNAL_ENTRIES {
                    return Err(format!(
                        "submission journal reached its {MAX_JOURNAL_ENTRIES} entry safety limit"
                    ));
                }
                state.pending.push(*submission);
                Ok(true)
            }
            WalEvent::MarkOutcome { key, outcome } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                if item.outcome != JournalOutcome::AwaitingFinality {
                    return Ok(false);
                }
                item.outcome = outcome;
                item.lifecycle_stage = match outcome {
                    JournalOutcome::FinalizedSuccessAwaitingReconciliation => {
                        LifecycleStage::Landed
                    }
                    JournalOutcome::FinalizedFailureAwaitingReconciliation => {
                        LifecycleStage::Failed
                    }
                    JournalOutcome::AwaitingFinality => LifecycleStage::Inflight,
                };
                state.terminal_keys.insert(key.clone());
                state.terminal_order.push_back(key);
                while state.terminal_order.len() > MAX_TERMINAL_KEYS {
                    if let Some(expired) = state.terminal_order.pop_front() {
                        state.terminal_keys.remove(&expired);
                    }
                }
                Ok(true)
            }
            WalEvent::SetBundleId { key, bundle_id } => {
                if bundle_id.trim().is_empty() {
                    return Err("empty Jito bundle id".into());
                }
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                match &item.bundle_id {
                    Some(value) if value != &bundle_id => {
                        return Err(
                            "submission already associated with a different bundle id".into()
                        )
                    }
                    Some(_) => return Ok(false),
                    None => {}
                }
                item.bundle_id = Some(bundle_id);
                item.lifecycle_stage = LifecycleStage::Inflight;
                Ok(true)
            }
            WalEvent::MarkBundleChecked { key } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                if item.bundle_correlation_checked {
                    return Ok(false);
                }
                item.bundle_correlation_checked = true;
                Ok(true)
            }
            WalEvent::UpdateContext {
                key,
                fee_lamports,
                cost_lamports,
                expected_net_profit_lamports,
                expected_tip_lamports,
                wallet,
                loan_ata,
                loan_mint,
                raw_per_lamport,
                tip_accounts,
            } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                if (!item.wallet.is_empty() && item.wallet != wallet)
                    || (!item.loan_ata.is_empty() && item.loan_ata != loan_ata)
                    || (!item.loan_mint.is_empty() && item.loan_mint != loan_mint)
                {
                    return Err(
                        "submission reconciliation context conflicts with pre-dispatch intent"
                            .into(),
                    );
                }
                if item.raw_per_lamport.is_some() && item.raw_per_lamport != raw_per_lamport {
                    return Err(
                        "loan-mint valuation ratio conflicts with pre-dispatch intent".into(),
                    );
                }
                if item.tip_accounts_captured && item.tip_accounts != tip_accounts {
                    return Err(
                        "Jito tip-account allowlist conflicts with pre-dispatch intent".into(),
                    );
                }
                item.fee_lamports = fee_lamports;
                item.cost_lamports = cost_lamports;
                item.expected_net_profit_lamports = expected_net_profit_lamports;
                item.expected_tip_lamports = expected_tip_lamports;
                item.wallet = wallet;
                item.loan_ata = loan_ata;
                item.loan_mint = loan_mint;
                item.raw_per_lamport = raw_per_lamport;
                item.tip_accounts = tip_accounts;
                item.tip_accounts_captured = true;
                Ok(true)
            }
            WalEvent::SetExpectedAudit {
                key,
                expected_gross_raw,
                expected_p_land_bps,
                oracle_id,
                oracle_slot,
                oracle_timestamp_ms,
                oracle_source,
            } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                item.expected_gross_raw = expected_gross_raw;
                item.expected_p_land_bps = expected_p_land_bps;
                item.oracle_id = oracle_id;
                item.oracle_slot = oracle_slot;
                item.oracle_timestamp_ms = oracle_timestamp_ms;
                item.oracle_source = oracle_source;
                Ok(true)
            }
            WalEvent::SetExpectedCosts {
                key,
                fee_entries,
                compute_unit_limit,
                compute_units_consumed,
            } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                if !item.expected_fee_entries.is_empty() && item.expected_fee_entries != fee_entries
                {
                    return Err("expected fee ledger conflicts with pre-dispatch audit".into());
                }
                if item.expected_compute_unit_limit.is_some()
                    && item.expected_compute_unit_limit != compute_unit_limit
                {
                    return Err(
                        "expected compute-unit limit conflicts with pre-dispatch audit".into(),
                    );
                }
                if item.expected_compute_units_consumed.is_some()
                    && item.expected_compute_units_consumed != compute_units_consumed
                {
                    return Err(
                        "expected simulated CU usage conflicts with pre-dispatch audit".into(),
                    );
                }
                item.expected_fee_entries = fee_entries;
                item.expected_compute_unit_limit = compute_unit_limit;
                item.expected_compute_units_consumed = compute_units_consumed;
                Ok(true)
            }
            WalEvent::SetSignature { key, signature } => {
                if signature.trim().is_empty() {
                    return Err("empty transaction signature".into());
                }
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                match &item.transaction_signature {
                    Some(value) if value != &signature => {
                        return Err(
                            "submission already correlated to a different transaction signature"
                                .into(),
                        )
                    }
                    Some(_) => return Ok(false),
                    None => {}
                }
                item.transaction_signature = Some(signature);
                Ok(true)
            }
            WalEvent::SetLifecycle { key, stage } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                item.lifecycle_stage = stage;
                Ok(true)
            }
            WalEvent::MarkReconciled {
                key,
                realized_pnl_lamports,
            } => {
                let Some(item) = state
                    .pending
                    .iter_mut()
                    .find(|item| item.reference.key() == key)
                else {
                    return Ok(false);
                };
                if item.reconciled {
                    if item.realized_pnl_lamports != Some(realized_pnl_lamports) {
                        return Err("reconciled PnL conflicts with durable journal value".into());
                    }
                    return Ok(false);
                }
                if item.outcome == JournalOutcome::AwaitingFinality {
                    return Err("cannot reconcile before finalized outcome".into());
                }
                item.reconciled = true;
                item.realized_pnl_lamports = Some(realized_pnl_lamports);
                item.lifecycle_stage = LifecycleStage::Settled;
                Ok(true)
            }
        }
    }

    fn record_wal(&mut self, event: WalEvent) -> Result<bool, String> {
        let mut staged = self.state.clone();
        let changed = Self::apply_event_in_memory(&mut staged, event.clone())?;
        if !changed {
            return Ok(false);
        }
        self.append_wal(&event)?;
        self.state = staged;
        self.wal_ops_since_compact += 1;
        if self.wal_ops_since_compact >= COMPACT_EVERY_WAL_OPS {
            self.compact()?;
        }
        Ok(true)
    }

    /// Adds a submission once. Returns false for an existing or terminal key.
    pub fn insert(&mut self, submission: PendingSubmission) -> Result<bool, String> {
        self.record_wal(WalEvent::Insert {
            submission: Box::new(submission),
        })
    }

    pub fn mark_outcome(&mut self, key: &str, outcome: JournalOutcome) -> Result<bool, String> {
        self.record_wal(WalEvent::MarkOutcome {
            key: key.to_owned(),
            outcome,
        })
    }

    pub fn set_bundle_id(&mut self, key: &str, bundle_id: &str) -> Result<bool, String> {
        self.record_wal(WalEvent::SetBundleId {
            key: key.to_owned(),
            bundle_id: bundle_id.to_owned(),
        })
    }

    pub fn mark_bundle_correlation_checked(&mut self, key: &str) -> Result<bool, String> {
        self.record_wal(WalEvent::MarkBundleChecked {
            key: key.to_owned(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_context(
        &mut self,
        key: &str,
        fee_lamports: u64,
        cost_lamports: u64,
        expected_net_profit_lamports: Option<i64>,
        expected_tip_lamports: u64,
        wallet: &str,
        loan_ata: &str,
        loan_mint: &str,
        raw_per_lamport: Option<(u64, u64)>,
        tip_accounts: &[String],
    ) -> Result<bool, String> {
        self.record_wal(WalEvent::UpdateContext {
            key: key.to_owned(),
            fee_lamports,
            cost_lamports,
            expected_net_profit_lamports,
            expected_tip_lamports,
            wallet: wallet.to_owned(),
            loan_ata: loan_ata.to_owned(),
            loan_mint: loan_mint.to_owned(),
            raw_per_lamport,
            tip_accounts: tip_accounts.to_vec(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_expected_audit(
        &mut self,
        key: &str,
        expected_gross_raw: i128,
        expected_p_land_bps: u16,
        oracle_id: Option<&str>,
        oracle_slot: Option<u64>,
        oracle_timestamp_ms: Option<u64>,
        oracle_source: Option<&str>,
    ) -> Result<bool, String> {
        self.record_wal(WalEvent::SetExpectedAudit {
            key: key.to_owned(),
            expected_gross_raw,
            expected_p_land_bps,
            oracle_id: oracle_id.map(str::to_owned),
            oracle_slot,
            oracle_timestamp_ms,
            oracle_source: oracle_source.map(str::to_owned),
        })
    }

    pub fn set_expected_cost_audit(
        &mut self,
        key: &str,
        fee_entries: Vec<FeeEntry>,
        compute_unit_limit: Option<u32>,
        compute_units_consumed: Option<u64>,
    ) -> Result<bool, String> {
        self.record_wal(WalEvent::SetExpectedCosts {
            key: key.to_owned(),
            fee_entries,
            compute_unit_limit,
            compute_units_consumed,
        })
    }

    pub fn set_transaction_signature(
        &mut self,
        key: &str,
        signature: &str,
    ) -> Result<bool, String> {
        self.record_wal(WalEvent::SetSignature {
            key: key.to_owned(),
            signature: signature.to_owned(),
        })
    }

    pub fn set_lifecycle_stage(
        &mut self,
        key: &str,
        stage: LifecycleStage,
    ) -> Result<bool, String> {
        self.record_wal(WalEvent::SetLifecycle {
            key: key.to_owned(),
            stage,
        })
    }

    pub fn mark_reconciled(
        &mut self,
        key: &str,
        realized_pnl_lamports: i64,
    ) -> Result<bool, String> {
        self.record_wal(WalEvent::MarkReconciled {
            key: key.to_owned(),
            realized_pnl_lamports,
        })
    }

    pub fn compact(&mut self) -> Result<(), String> {
        self.persist_state(&self.state)?;
        if self.wal_path.exists() {
            fs::remove_file(&self.wal_path)
                .map_err(|e| format!("remove compacted journal WAL: {e}"))?;
        }
        self.wal_ops_since_compact = 0;
        Ok(())
    }

    fn append_wal(&self, event: &WalEvent) -> Result<(), String> {
        if let Some(parent) = self.wal_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create journal WAL directory {}: {e}", parent.display()))?;
        }
        let mut bytes =
            serde_json::to_vec(event).map_err(|e| format!("serialize journal WAL event: {e}"))?;
        bytes.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.wal_path)
            .map_err(|e| format!("open journal WAL {}: {e}", self.wal_path.display()))?;
        file.write_all(&bytes)
            .and_then(|_| file.flush())
            .map_err(|e| format!("write journal WAL {}: {e}", self.wal_path.display()))?;
        Ok(())
    }

    fn persist_state(&self, state: &JournalState) -> Result<(), String> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create journal directory {}: {e}", parent.display()))?;
        }
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| format!("serialize submission journal: {e}"))?;
        let temp = self.path.with_extension("json.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp)
            .map_err(|e| format!("open journal temp {}: {e}", temp.display()))?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("write/sync journal temp {}: {e}", temp.display()))?;
        fs::rename(&temp, &self.path)
            .map_err(|e| format!("replace journal {}: {e}", self.path.display()))?;
        #[cfg(unix)]
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let dir = File::open(parent)
                .map_err(|e| format!("open journal parent directory for sync: {e}"))?;
            dir.sync_all()
                .map_err(|e| format!("sync journal parent directory: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("solana-hft-journal-{nonce}.json"))
    }

    fn wal_of(p: &Path) -> PathBuf {
        PathBuf::from(format!("{}.wal.jsonl", p.display()))
    }

    fn item() -> PendingSubmission {
        PendingSubmission {
            reference: PendingRef::Signature("sig-1".into()),
            fee_lamports: 7,
            cost_lamports: 11,
            expected_net_profit_lamports: Some(99),
            submitted_at_ms: 13,
            outcome: JournalOutcome::AwaitingFinality,
            lifecycle_stage: LifecycleStage::Journaled,
            blockhash: Some("bh-1".into()),
            transaction_signature: Some("sig-1".into()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: "wallet".into(),
            loan_ata: "ata".into(),
            loan_mint: "mint".into(),
            raw_per_lamport: Some((1, 1)),
            oracle_id: Some("oracle:1".into()),
            oracle_slot: Some(5),
            oracle_timestamp_ms: Some(13),
            oracle_source: Some("static-config".into()),
            expected_gross_raw: 120,
            expected_p_land_bps: 2500,
            tip_accounts: vec!["tip".into()],
            tip_accounts_captured: true,
            expected_tip_lamports: 2,
            expected_fee_entries: Vec::new(),
            expected_compute_unit_limit: None,
            expected_compute_units_consumed: None,
            reconciled: false,
            realized_pnl_lamports: None,
        }
    }

    #[test]
    fn expected_profit_option_reads_legacy_numbers_and_preserves_missing_values() {
        let mut legacy = serde_json::to_value(item()).unwrap();
        legacy["expected_net_profit_lamports"] = serde_json::json!(99);
        let legacy: PendingSubmission = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy.expected_net_profit_lamports, Some(99));

        let mut missing = serde_json::to_value(item()).unwrap();
        missing
            .as_object_mut()
            .unwrap()
            .remove("expected_net_profit_lamports");
        let missing: PendingSubmission = serde_json::from_value(missing).unwrap();
        assert_eq!(missing.expected_net_profit_lamports, None);
    }

    #[test]
    fn pending_submission_survives_restart() {
        let path = path();
        let expected_fees = vec![FeeEntry::new(
            arb_types::FeeComponent::NetworkFeeLamports,
            5_000,
            solana_pubkey::Pubkey::default(),
        )];
        {
            let mut journal = SubmissionJournal::open(&path).unwrap();
            assert!(journal.insert(item()).unwrap());
            assert!(journal.contains_idempotency_key("sig-1", Some("bh-1")));
            assert!(journal
                .set_lifecycle_stage("sig:sig-1", LifecycleStage::Inflight)
                .unwrap());
            assert!(journal
                .set_expected_cost_audit(
                    "sig:sig-1",
                    expected_fees.clone(),
                    Some(400_000),
                    Some(123_456),
                )
                .unwrap());
        }
        let mut journal = SubmissionJournal::open(&path).unwrap();
        let restored = journal.pending();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].lifecycle_stage, LifecycleStage::Inflight);
        assert_eq!(restored[0].expected_fee_entries, expected_fees);
        assert_eq!(restored[0].expected_compute_unit_limit, Some(400_000));
        assert_eq!(restored[0].expected_compute_units_consumed, Some(123_456));
        journal.compact().unwrap();
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(wal_of(&path));
    }

    #[test]
    fn insert_and_terminal_transition_are_idempotent() {
        let path = path();
        let mut journal = SubmissionJournal::open(&path).unwrap();
        assert!(journal.insert(item()).unwrap());
        assert!(!journal.insert(item()).unwrap());
        assert!(journal
            .mark_outcome(
                "sig:sig-1",
                JournalOutcome::FinalizedSuccessAwaitingReconciliation
            )
            .unwrap());
        assert!(!journal
            .mark_outcome(
                "sig:sig-1",
                JournalOutcome::FinalizedFailureAwaitingReconciliation
            )
            .unwrap());
        assert!(!journal.insert(item()).unwrap());
        let retained = journal.pending();
        assert_eq!(retained.len(), 1);
        assert_eq!(
            retained[0].outcome,
            JournalOutcome::FinalizedSuccessAwaitingReconciliation
        );
        assert_eq!(retained[0].lifecycle_stage, LifecycleStage::Landed);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(wal_of(&path));
    }

    #[test]
    fn finalized_outcome_and_metadata_survive_restart() {
        let path = path();
        {
            let mut journal = SubmissionJournal::open(&path).unwrap();
            assert!(journal.insert(item()).unwrap());
            assert!(journal
                .mark_outcome(
                    "sig:sig-1",
                    JournalOutcome::FinalizedSuccessAwaitingReconciliation,
                )
                .unwrap());
        }
        let journal = SubmissionJournal::open(&path).unwrap();
        let restored = journal.pending();
        assert_eq!(restored.len(), 1);
        assert_eq!(
            restored[0].outcome,
            JournalOutcome::FinalizedSuccessAwaitingReconciliation
        );
        assert_eq!(restored[0].expected_net_profit_lamports, Some(99));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(wal_of(&path));
    }

    #[test]
    fn bundle_correlation_and_context_survive_restart() {
        let path = path();
        {
            let mut journal = SubmissionJournal::open(&path).unwrap();
            assert!(journal.insert(item()).unwrap());
            assert!(journal.set_bundle_id("sig:sig-1", "bundle-1").unwrap());
            assert!(journal
                .mark_bundle_correlation_checked("sig:sig-1")
                .unwrap());
            assert!(journal
                .update_context(
                    "sig:sig-1",
                    10,
                    12,
                    Some(13),
                    0, // expected_tip_lamports
                    "wallet",
                    "ata",
                    "mint",
                    Some((1, 1)),
                    &["tip".into()]
                )
                .unwrap());
        }
        let journal = SubmissionJournal::open(&path).unwrap();
        let restored = journal.pending();
        assert_eq!(restored[0].bundle_id.as_deref(), Some("bundle-1"));
        assert!(restored[0].bundle_correlation_checked);
        assert_eq!(restored[0].tip_accounts, vec!["tip"]);
        assert!(restored[0].tip_accounts_captured);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(wal_of(&path));
    }

    #[test]
    fn corrupt_journal_fails_closed() {
        let path = path();
        fs::write(&path, b"not-json").unwrap();
        assert!(SubmissionJournal::open(&path).is_err());
        let _ = fs::remove_file(&path);
    }
}
