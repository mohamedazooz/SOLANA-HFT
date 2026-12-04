//! Durable idempotent ledger of transaction-reconciled realized PnL.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;
const MAX_RECORDS: usize = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RealizedPnlRecord {
    pub signature: String,
    pub slot: u64,
    pub block_time_ms: u64,
    pub realized_pnl_lamports: i64,
    pub loan_token_delta_raw: i128,
    pub fee_lamports: u64,
    pub tip_lamports: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    records: BTreeMap<String, RealizedPnlRecord>,
}
pub struct RealizedPnlLedger {
    path: PathBuf,
    state: State,
}
impl RealizedPnlLedger {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let state = if path.exists() {
            let mut bytes = Vec::new();
            File::open(&path)
                .and_then(|mut f| f.read_to_end(&mut bytes))
                .map_err(|e| format!("read realized PnL ledger: {e}"))?;
            let state: State = serde_json::from_slice(&bytes)
                .map_err(|e| format!("decode realized PnL ledger: {e}"))?;
            if state.version != VERSION {
                return Err(format!(
                    "unsupported realized PnL ledger version {}",
                    state.version
                ));
            }
            if state.records.len() > MAX_RECORDS {
                return Err("realized PnL ledger exceeds safety bound".into());
            }
            for (key, value) in &state.records {
                if key != &value.signature {
                    return Err("realized PnL ledger key/signature mismatch".into());
                }
            }
            state
        } else {
            State {
                version: VERSION,
                records: BTreeMap::new(),
            }
        };
        Ok(Self { path, state })
    }
    /// Returns true only for a newly inserted signature. Conflicting duplicate data fails closed.
    pub fn insert(&mut self, record: RealizedPnlRecord) -> Result<bool, String> {
        if record.signature.trim().is_empty() {
            return Err("empty transaction signature in realized PnL record".into());
        }
        if let Some(existing) = self.state.records.get(&record.signature) {
            if existing != &record {
                return Err("conflicting realized PnL record for transaction signature".into());
            }
            return Ok(false);
        }
        if self.state.records.len() >= MAX_RECORDS {
            return Err("realized PnL ledger reached safety capacity".into());
        }
        let mut staged = self.state.clone();
        staged.records.insert(record.signature.clone(), record);
        self.persist_state(&staged)?;
        self.state = staged;
        Ok(true)
    }
    pub fn records(&self) -> Vec<RealizedPnlRecord> {
        self.state.records.values().cloned().collect()
    }
    fn persist_state(&self, state: &State) -> Result<(), String> {
        // Directory fsync is supported through std::fs on POSIX. Windows still flushes the temp file before rename.
        #[cfg(unix)]
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| format!("create PnL ledger directory: {e}"))?;
        }
        let bytes =
            serde_json::to_vec_pretty(state).map_err(|e| format!("serialize PnL ledger: {e}"))?;
        let temp = self.path.with_extension("json.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp)
            .map_err(|e| format!("open PnL ledger temp: {e}"))?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("sync PnL ledger: {e}"))?;
        fs::rename(&temp, &self.path).map_err(|e| format!("replace PnL ledger: {e}"))?;
        // Directory fsync is supported through std::fs on POSIX. Windows still flushes the temp file before rename.
        #[cfg(unix)]
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let dir = File::open(parent)
                .map_err(|e| format!("open PnL ledger parent directory for sync: {e}"))?;
            dir.sync_all()
                .map_err(|e| format!("sync PnL ledger parent directory: {e}"))?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "realized-pnl-{}.json",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }
    fn record() -> RealizedPnlRecord {
        RealizedPnlRecord {
            signature: "sig".into(),
            slot: 1,
            block_time_ms: 2,
            realized_pnl_lamports: -3,
            loan_token_delta_raw: 4,
            fee_lamports: 5,
            tip_lamports: 6,
        }
    }
    #[test]
    fn insert_is_idempotent_across_restart() {
        let p = path();
        {
            let mut l = RealizedPnlLedger::open(&p).unwrap();
            assert!(l.insert(record()).unwrap());
            assert!(!l.insert(record()).unwrap());
        }
        let mut l = RealizedPnlLedger::open(&p).unwrap();
        assert!(!l.insert(record()).unwrap());
        assert_eq!(l.records(), vec![record()]);
        let _ = fs::remove_file(p);
    }
    #[test]
    fn conflicting_duplicate_fails_closed() {
        let p = path();
        let mut l = RealizedPnlLedger::open(&p).unwrap();
        l.insert(record()).unwrap();
        let mut bad = record();
        bad.realized_pnl_lamports = 9;
        assert!(l.insert(bad).is_err());
        let _ = fs::remove_file(p);
    }
}
