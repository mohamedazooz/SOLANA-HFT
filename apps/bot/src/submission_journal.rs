//! Crash-safe, idempotent journal for submitted V1 transactions and bundles.
//!
//! The journal deliberately stores *expected* PnL only as diagnostic metadata.
//! It never treats a quote or a bundle receipt as realized PnL.

use arb_executor::landing::SubmissionRef;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const JOURNAL_VERSION: u32 = 2;
const MAX_JOURNAL_ENTRIES: usize = 100_000;
const MAX_TERMINAL_KEYS: usize = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PendingRef {
    Signature(String),
    Bundle(String),
}

impl PendingRef {
    pub fn as_submission_ref(&self) -> SubmissionRef<'_> {
        match self {
            Self::Signature(signature) => SubmissionRef::Signature(signature),
            Self::Bundle(bundle_id) => SubmissionRef::Bundle(bundle_id),
        }
    }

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
}

#[derive(Debug, Serialize, Deserialize)]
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
            if parsed.version != JOURNAL_VERSION {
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
            if ordered != parsed.terminal_keys {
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
            parsed
        } else {
            JournalState::default()
        };
        Ok(Self { path, state })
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
        self.state.pending.push(submission);
        self.persist()?;
        Ok(true)
    }

    /// Persists finality while retaining the full submission record for later
    /// transaction/balance reconciliation. Terminal records are not re-polled.
    pub fn mark_outcome(&mut self, key: &str, outcome: JournalOutcome) -> Result<bool, String> {
        let Some(item) = self
            .state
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
        self.state.terminal_keys.insert(key.to_owned());
        self.state.terminal_order.push_back(key.to_owned());
        while self.state.terminal_order.len() > MAX_TERMINAL_KEYS {
            if let Some(expired) = self.state.terminal_order.pop_front() {
                self.state.terminal_keys.remove(&expired);
            }
        }
        self.persist()?;
        Ok(true)
    }

    fn persist(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create journal directory {}: {e}", parent.display()))?;
        }
        let bytes = serde_json::to_vec_pretty(&self.state)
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
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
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
    fn corrupt_journal_fails_closed() {
        let path = path();
        fs::write(&path, b"not-json").unwrap();
        assert!(SubmissionJournal::open(&path).is_err());
        let _ = fs::remove_file(path);
    }
}
