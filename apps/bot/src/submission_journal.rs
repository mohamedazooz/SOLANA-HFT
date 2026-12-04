//! Crash-safe, idempotent journal for submitted V1 transactions and bundles.
//!
//! The journal deliberately stores *expected* PnL only as diagnostic metadata.
//! It never treats a quote or a bundle receipt as realized PnL.

use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const JOURNAL_VERSION: u32 = 3;
const MAX_JOURNAL_ENTRIES: usize = 100_000;
const MAX_TERMINAL_KEYS: usize = 100_000;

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingSubmission {
    pub reference: PendingRef,
    pub fee_lamports: u64,
    pub cost_lamports: u64,
    /// Expected quote PnL in lamports; informational only, never realized.
    pub expected_net_profit_lamports: i64,
    pub submitted_at_ms: u64,
    pub outcome: JournalOutcome,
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
    pub tip_accounts: Vec<String>,
    #[serde(default)]
    pub tip_accounts_captured: bool,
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

/// Single-process atomic snapshot journal. Corrupt/unknown journals fail closed;
/// silently resetting one could cause duplicate submissions or lost outcomes.
pub struct SubmissionJournal {
    path: PathBuf,
    state: JournalState,
}

impl SubmissionJournal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let state = if path.exists() {
            let mut bytes = Vec::new();
            File::open(&path)
                .and_then(|mut f| f.read_to_end(&mut bytes))
                .map_err(|e| format!("read submission journal {}: {e}", path.display()))?;
            let parsed: JournalState = serde_json::from_slice(&bytes)
                .map_err(|e| format!("decode submission journal {}: {e}", path.display()))?;
            if parsed.version != 2 && parsed.version != JOURNAL_VERSION {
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
            let mut migrated = parsed;
            migrated.version = JOURNAL_VERSION;
            migrated
        } else {
            JournalState::default()
        };
        let journal = Self { path, state };
        // Persist schema migration before accepting any new submission.
        if journal.path.exists() {
            let bytes = fs::read(&journal.path)
                .map_err(|e| format!("read journal for migration check: {e}"))?;
            let on_disk: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("decode journal version: {e}"))?;
            if on_disk.get("version").and_then(serde_json::Value::as_u64)
                != Some(u64::from(JOURNAL_VERSION))
            {
                journal.persist()?;
            }
        }
        Ok(journal)
    }

    pub fn pending(&self) -> Vec<PendingSubmission> {
        self.state.pending.clone()
    }

    /// Adds a submission once. Returns false for an existing or terminal key.
    pub fn insert(&mut self, submission: PendingSubmission) -> Result<bool, String> {
        let key = submission.reference.key();
        if self.state.terminal_keys.contains(&key)
            || self
                .state
                .pending
                .iter()
                .any(|item| item.reference.key() == key)
        {
            return Ok(false);
        }
        if self.state.pending.len() >= MAX_JOURNAL_ENTRIES {
            return Err(format!(
                "submission journal reached its {MAX_JOURNAL_ENTRIES} entry safety limit"
            ));
        }
        let mut staged = self.state.clone();
        staged.pending.push(submission);
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    /// Persists finality while retaining the full submission record for later
    /// transaction/balance reconciliation. Terminal records are not re-polled.
    pub fn mark_outcome(&mut self, key: &str, outcome: JournalOutcome) -> Result<bool, String> {
        let Some(existing) = self
            .state
            .pending
            .iter()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        if existing.outcome != JournalOutcome::AwaitingFinality {
            return Ok(false);
        }
        let mut staged = self.state.clone();
        let Some(item) = staged
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        item.outcome = outcome;
        staged.terminal_keys.insert(key.to_owned());
        staged.terminal_order.push_back(key.to_owned());
        while staged.terminal_order.len() > MAX_TERMINAL_KEYS {
            if let Some(expired) = staged.terminal_order.pop_front() {
                staged.terminal_keys.remove(&expired);
            }
        }
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    pub fn set_bundle_id(&mut self, key: &str, bundle_id: &str) -> Result<bool, String> {
        if bundle_id.trim().is_empty() {
            return Err("empty Jito bundle id".into());
        }
        let Some(existing) = self
            .state
            .pending
            .iter()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        match &existing.bundle_id {
            Some(value) if value != bundle_id => {
                return Err("submission already associated with a different bundle id".into())
            }
            Some(_) => return Ok(false),
            None => {}
        }
        let mut staged = self.state.clone();
        let Some(item) = staged
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        item.bundle_id = Some(bundle_id.to_owned());
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    pub fn mark_bundle_correlation_checked(&mut self, key: &str) -> Result<bool, String> {
        let Some(existing) = self
            .state
            .pending
            .iter()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        if existing.bundle_correlation_checked {
            return Ok(false);
        }
        let mut staged = self.state.clone();
        let Some(item) = staged
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        item.bundle_correlation_checked = true;
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_context(
        &mut self,
        key: &str,
        fee_lamports: u64,
        cost_lamports: u64,
        expected_net_profit_lamports: i64,
        wallet: &str,
        loan_ata: &str,
        loan_mint: &str,
        raw_per_lamport: Option<(u64, u64)>,
        tip_accounts: &[String],
    ) -> Result<bool, String> {
        let Some(existing) = self
            .state
            .pending
            .iter()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        if (!existing.wallet.is_empty() && existing.wallet != wallet)
            || (!existing.loan_ata.is_empty() && existing.loan_ata != loan_ata)
            || (!existing.loan_mint.is_empty() && existing.loan_mint != loan_mint)
        {
            return Err(
                "submission reconciliation context conflicts with pre-dispatch intent".into(),
            );
        }
        if existing.raw_per_lamport.is_some() && existing.raw_per_lamport != raw_per_lamport {
            return Err("loan-mint valuation ratio conflicts with pre-dispatch intent".into());
        }
        if existing.tip_accounts_captured && existing.tip_accounts != tip_accounts {
            return Err("Jito tip-account allowlist conflicts with pre-dispatch intent".into());
        }
        let mut staged = self.state.clone();
        let Some(item) = staged
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        item.fee_lamports = fee_lamports;
        item.cost_lamports = cost_lamports;
        item.expected_net_profit_lamports = expected_net_profit_lamports;
        item.wallet = wallet.to_owned();
        item.loan_ata = loan_ata.to_owned();
        item.loan_mint = loan_mint.to_owned();
        item.raw_per_lamport = raw_per_lamport;
        item.tip_accounts = tip_accounts.to_vec();
        item.tip_accounts_captured = true;
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    pub fn set_transaction_signature(
        &mut self,
        key: &str,
        signature: &str,
    ) -> Result<bool, String> {
        if signature.trim().is_empty() {
            return Err("empty transaction signature".into());
        }
        let Some(existing) = self
            .state
            .pending
            .iter()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        match &existing.transaction_signature {
            Some(value) if value != signature => {
                return Err(
                    "submission already correlated to a different transaction signature".into(),
                )
            }
            Some(_) => return Ok(false),
            None => {}
        }
        let mut staged = self.state.clone();
        let Some(item) = staged
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        item.transaction_signature = Some(signature.to_owned());
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    pub fn mark_reconciled(
        &mut self,
        key: &str,
        realized_pnl_lamports: i64,
    ) -> Result<bool, String> {
        let Some(existing) = self
            .state
            .pending
            .iter()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        if existing.reconciled {
            if existing.realized_pnl_lamports != Some(realized_pnl_lamports) {
                return Err("reconciled PnL conflicts with durable journal value".into());
            }
            return Ok(false);
        }
        if existing.outcome == JournalOutcome::AwaitingFinality {
            return Err("cannot reconcile before finalized outcome".into());
        }
        let mut staged = self.state.clone();
        let Some(item) = staged
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        else {
            return Ok(false);
        };
        item.reconciled = true;
        item.realized_pnl_lamports = Some(realized_pnl_lamports);
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }

    fn persist(&self) -> Result<(), String> {
        self.persist_state(&self.state)
    }

    fn persist_state(&self, state: &JournalState) -> Result<(), String> {
        // Directory fsync is supported through std::fs on POSIX. Windows still flushes the temp file before rename.
        #[cfg(unix)]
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
        // Directory fsync is supported through std::fs on POSIX. Windows still flushes the temp file before rename.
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
    fn item() -> PendingSubmission {
        PendingSubmission {
            reference: PendingRef::Signature("sig-1".into()),
            fee_lamports: 7,
            cost_lamports: 11,
            expected_net_profit_lamports: 99,
            submitted_at_ms: 13,
            outcome: JournalOutcome::AwaitingFinality,
            transaction_signature: Some("sig-1".into()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: "wallet".into(),
            loan_ata: "ata".into(),
            loan_mint: "mint".into(),
            raw_per_lamport: Some((1, 1)),
            tip_accounts: vec!["tip".into()],
            tip_accounts_captured: true,
            reconciled: false,
            realized_pnl_lamports: None,
        }
    }

    #[test]
    fn pending_submission_survives_restart() {
        let path = path();
        {
            let mut journal = SubmissionJournal::open(&path).unwrap();
            assert!(journal.insert(item()).unwrap());
        }
        let journal = SubmissionJournal::open(&path).unwrap();
        assert_eq!(journal.pending(), vec![item()]);
        let _ = fs::remove_file(path);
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
        // Terminal records are retained for later reconciliation (see
        // `finalized_outcome_and_metadata_survive_restart`); they are not
        // re-polled because their outcome is no longer `AwaitingFinality`.
        let retained = journal.pending();
        assert_eq!(retained.len(), 1);
        assert_eq!(
            retained[0].outcome,
            JournalOutcome::FinalizedSuccessAwaitingReconciliation
        );
        let _ = fs::remove_file(path);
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
        assert_eq!(restored[0].expected_net_profit_lamports, 99);
        let _ = fs::remove_file(path);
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
                    13,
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
        let _ = fs::remove_file(path);
    }

    #[test]
    fn corrupt_journal_fails_closed() {
        let path = path();
        fs::write(&path, b"not-json").unwrap();
        assert!(SubmissionJournal::open(&path).is_err());
        let _ = fs::remove_file(path);
    }
}
