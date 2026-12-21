//! Durable idempotent double-entry ledger of transaction-reconciled realized PnL.
//! Uses an append-only WAL (`*.wal.jsonl`) on hot-path writes with periodic
//! atomic snapshot compaction so per-trade persistence stays O(1) (B6 / R1 / R2).

use crate::transaction_reconciliation::WalletTokenDelta;
use arb_types::FeeEntry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const VERSION: u32 = 2;
const MAX_RECORDS: usize = 100_000;
const COMPACT_EVERY_WAL_OPS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedDoubleEntryLine {
    pub account: String,
    pub unit: String,
    pub signed_amount: i128,
    pub oracle_id: String,
    pub oracle_price_num: u64,
    pub oracle_price_den: u64,
    pub slot: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransactionCostAudit {
    pub expected_fee_entries: Vec<FeeEntry>,
    pub expected_base_fee_lamports: Option<u64>,
    pub expected_priority_fee_lamports: Option<u64>,
    pub expected_tip_lamports: Option<u64>,
    pub expected_compute_unit_limit: Option<u32>,
    pub expected_compute_units_consumed: Option<u64>,
    pub actual_base_fee_lamports: Option<u64>,
    pub actual_priority_fee_lamports: Option<u64>,
    pub actual_compute_unit_limit: Option<u64>,
    pub actual_compute_units_consumed: Option<u64>,
    pub actual_cost_units: Option<u64>,
    pub actual_tip_lamports: u64,
    pub actual_ata_rent_delta_lamports: i128,
    /// Actual net wallet token movements grouped by mint/program. These are
    /// observed deltas; protocol-specific fee attribution remains separate.
    #[serde(default)]
    pub actual_wallet_token_deltas: Vec<WalletTokenDelta>,
    pub base_fee_deviation_lamports: Option<i64>,
    pub priority_fee_deviation_lamports: Option<i64>,
    pub tip_deviation_lamports: Option<i64>,
    pub compute_units_deviation: Option<i128>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RealizedPnlRecord {
    pub signature: String,
    pub slot: u64,
    pub block_time_ms: u64,
    pub realized_pnl_lamports: i64,
    pub loan_token_delta_raw: i128,
    pub fee_lamports: u64,
    pub tip_lamports: u64,
    #[serde(default)]
    pub oracle_id: String,
    #[serde(default = "default_one")]
    pub oracle_price_num: u64,
    #[serde(default = "default_one")]
    pub oracle_price_den: u64,
    #[serde(default)]
    pub expected_net_profit_lamports: Option<i64>,
    #[serde(default)]
    pub deviation_lamports: Option<i64>,
    #[serde(default)]
    pub double_entry_lines: Vec<PersistedDoubleEntryLine>,
    #[serde(default)]
    pub cost_audit: Option<TransactionCostAudit>,
}

fn default_one() -> u64 {
    1
}

impl RealizedPnlRecord {
    /// Deterministic replay of realized PnL from preserved raw delta + frozen oracle (A3 / R2).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn recompute_from_raw(&self) -> Result<i64, String> {
        if self.oracle_price_num == 0 || self.oracle_price_den == 0 {
            return Err("invalid frozen oracle ratio in record".into());
        }
        let token_pnl = arb_math::signed_mul_div_conservative(
            self.loan_token_delta_raw,
            self.oracle_price_den,
            self.oracle_price_num,
        )
        .map_err(|error| format!("recomputation valuation failed: {error}"))?;
        let token_pnl = i64::try_from(token_pnl).map_err(|_| "recomputed token PnL exceeds i64")?;
        let net = i128::from(token_pnl)
            .checked_sub(i128::from(self.fee_lamports))
            .and_then(|v| v.checked_sub(i128::from(self.tip_lamports)))
            .ok_or("recomputed net overflows i128")?;
        i64::try_from(net).map_err(|_| "recomputed net exceeds i64".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    records: BTreeMap<String, RealizedPnlRecord>,
}

pub struct RealizedPnlLedger {
    path: PathBuf,
    wal_path: PathBuf,
    state: State,
    wal_ops_since_compact: usize,
}

fn verify_lines_zero_sum(lines: &[PersistedDoubleEntryLine]) -> Result<(), String> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut sums: BTreeMap<&str, i128> = BTreeMap::new();
    for line in lines {
        let entry = sums.entry(line.unit.as_str()).or_insert(0);
        *entry = entry
            .checked_add(line.signed_amount)
            .ok_or("double-entry sum overflow")?;
    }
    for (unit, sum) in sums {
        if sum != 0 {
            return Err(format!(
                "double-entry ledger imbalance for unit {unit}: {sum}"
            ));
        }
    }
    Ok(())
}

impl RealizedPnlLedger {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let wal_path = PathBuf::from(format!("{}.wal.jsonl", path.display()));
        let mut state = if path.exists() {
            let mut bytes = Vec::new();
            File::open(&path)
                .and_then(|mut f| f.read_to_end(&mut bytes))
                .map_err(|e| format!("read realized PnL ledger: {e}"))?;
            let mut parsed: State = serde_json::from_slice(&bytes)
                .map_err(|e| format!("decode realized PnL ledger: {e}"))?;
            if parsed.version != 1 && parsed.version != VERSION {
                return Err(format!(
                    "unsupported realized PnL ledger version {}",
                    parsed.version
                ));
            }
            if parsed.records.len() > MAX_RECORDS {
                return Err("realized PnL ledger exceeds safety bound".into());
            }
            for (key, value) in &parsed.records {
                if key != &value.signature {
                    return Err("realized PnL ledger key/signature mismatch".into());
                }
                verify_lines_zero_sum(&value.double_entry_lines)?;
            }
            parsed.version = VERSION;
            parsed
        } else {
            State {
                version: VERSION,
                records: BTreeMap::new(),
            }
        };

        let mut wal_ops = 0usize;
        if wal_path.exists() {
            let file = File::open(&wal_path).map_err(|e| format!("open PnL ledger WAL: {e}"))?;
            for line in BufReader::new(file).lines() {
                let line = line.map_err(|e| format!("read PnL ledger WAL line: {e}"))?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let record: RealizedPnlRecord = serde_json::from_str(trimmed)
                    .map_err(|e| format!("decode PnL ledger WAL record: {e}"))?;
                verify_lines_zero_sum(&record.double_entry_lines)?;
                if let Some(existing) = state.records.get(&record.signature) {
                    if existing != &record {
                        return Err(
                            "conflicting realized PnL record in WAL for transaction signature"
                                .into(),
                        );
                    }
                } else {
                    state.records.insert(record.signature.clone(), record);
                }
                wal_ops += 1;
            }
        }

        Ok(Self {
            path,
            wal_path,
            state,
            wal_ops_since_compact: wal_ops,
        })
    }

    /// Returns true only for a newly inserted signature. Conflicting duplicate data fails closed.
    pub fn insert(&mut self, record: RealizedPnlRecord) -> Result<bool, String> {
        if record.signature.trim().is_empty() {
            return Err("empty transaction signature in realized PnL record".into());
        }
        verify_lines_zero_sum(&record.double_entry_lines)?;
        if let Some(existing) = self.state.records.get(&record.signature) {
            if existing != &record {
                return Err("conflicting realized PnL record for transaction signature".into());
            }
            return Ok(false);
        }
        if self.state.records.len() >= MAX_RECORDS {
            return Err("realized PnL ledger reached safety capacity".into());
        }
        self.append_wal(&record)?;
        self.state.records.insert(record.signature.clone(), record);
        self.wal_ops_since_compact += 1;
        if self.wal_ops_since_compact >= COMPACT_EVERY_WAL_OPS {
            self.compact()?;
        }
        Ok(true)
    }

    pub fn records(&self) -> Vec<RealizedPnlRecord> {
        self.state.records.values().cloned().collect()
    }

    pub fn compact(&mut self) -> Result<(), String> {
        self.persist_state(&self.state)?;
        if self.wal_path.exists() {
            fs::remove_file(&self.wal_path).map_err(|e| format!("clear compacted PnL WAL: {e}"))?;
        }
        self.wal_ops_since_compact = 0;
        Ok(())
    }

    fn append_wal(&self, record: &RealizedPnlRecord) -> Result<(), String> {
        if let Some(parent) = self.wal_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| format!("create PnL WAL directory: {e}"))?;
        }
        let mut line =
            serde_json::to_vec(record).map_err(|e| format!("serialize PnL WAL record: {e}"))?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.wal_path)
            .map_err(|e| format!("open PnL WAL {}: {e}", self.wal_path.display()))?;
        file.write_all(&line)
            .and_then(|_| file.flush())
            .map_err(|e| format!("write PnL WAL: {e}"))?;
        Ok(())
    }

    fn persist_state(&self, state: &State) -> Result<(), String> {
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
    use std::sync::atomic::{AtomicU64, Ordering};

    fn path() -> PathBuf {
        static NEXT_TEST_PATH_ID: AtomicU64 = AtomicU64::new(0);
        let unique_id = NEXT_TEST_PATH_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "realized-pnl-{}-{unique_id}.json",
            std::process::id()
        ))
    }

    fn record() -> RealizedPnlRecord {
        RealizedPnlRecord {
            signature: "sig".into(),
            slot: 1,
            block_time_ms: 2,
            realized_pnl_lamports: -3,
            loan_token_delta_raw: 8,
            fee_lamports: 5,
            tip_lamports: 6,
            oracle_id: "test:1/1".into(),
            oracle_price_num: 1,
            oracle_price_den: 1,
            expected_net_profit_lamports: Some(10),
            deviation_lamports: Some(-13),
            double_entry_lines: vec![
                PersistedDoubleEntryLine {
                    account: "asset:loan_token".into(),
                    unit: "LoanTokenRaw".into(),
                    signed_amount: 8,
                    oracle_id: "test:1/1".into(),
                    oracle_price_num: 1,
                    oracle_price_den: 1,
                    slot: 1,
                },
                PersistedDoubleEntryLine {
                    account: "clearing:onchain_settlement".into(),
                    unit: "LoanTokenRaw".into(),
                    signed_amount: -8,
                    oracle_id: "test:1/1".into(),
                    oracle_price_num: 1,
                    oracle_price_den: 1,
                    slot: 1,
                },
            ],
            cost_audit: None,
        }
    }

    #[test]
    fn insert_is_idempotent_across_restart() {
        let p = path();
        let wal = PathBuf::from(format!("{}.wal.jsonl", p.display()));
        {
            let mut l = RealizedPnlLedger::open(&p).unwrap();
            assert!(l.insert(record()).unwrap());
            assert!(!l.insert(record()).unwrap());
        }
        let mut l = RealizedPnlLedger::open(&p).unwrap();
        assert!(!l.insert(record()).unwrap());
        assert_eq!(l.records(), vec![record()]);
        assert_eq!(l.records()[0].recompute_from_raw().unwrap(), -3);
        l.compact().unwrap();
        let _ = fs::remove_file(p);
        let _ = fs::remove_file(wal);
    }

    #[test]
    fn raw_replay_uses_conservative_signed_rounding_for_fractional_values() {
        let mut loss = record();
        loss.loan_token_delta_raw = -1;
        loss.oracle_price_num = 3;
        loss.oracle_price_den = 2;
        assert_eq!(loss.recompute_from_raw().unwrap(), -12);

        let mut profit = record();
        profit.loan_token_delta_raw = 1;
        profit.oracle_price_num = 3;
        profit.oracle_price_den = 2;
        assert_eq!(profit.recompute_from_raw().unwrap(), -11);
    }

    #[test]
    fn actual_wallet_token_deltas_survive_realized_ledger_restart() {
        let p = path();
        let wal = PathBuf::from(format!("{}.wal.jsonl", p.display()));
        let expected = vec![
            WalletTokenDelta {
                mint: "mint-a".into(),
                token_program: "token-2022".into(),
                delta_raw: -7,
            },
            WalletTokenDelta {
                mint: "mint-b".into(),
                token_program: "spl-token".into(),
                delta_raw: 11,
            },
        ];
        let mut value = record();
        value.cost_audit = Some(TransactionCostAudit {
            expected_fee_entries: Vec::new(),
            expected_base_fee_lamports: None,
            expected_priority_fee_lamports: None,
            expected_tip_lamports: None,
            expected_compute_unit_limit: None,
            expected_compute_units_consumed: None,
            actual_base_fee_lamports: None,
            actual_priority_fee_lamports: None,
            actual_compute_unit_limit: None,
            actual_compute_units_consumed: None,
            actual_cost_units: None,
            actual_tip_lamports: 0,
            actual_ata_rent_delta_lamports: 0,
            actual_wallet_token_deltas: expected.clone(),
            base_fee_deviation_lamports: None,
            priority_fee_deviation_lamports: None,
            tip_deviation_lamports: None,
            compute_units_deviation: None,
        });

        {
            let mut ledger = RealizedPnlLedger::open(&p).unwrap();
            assert!(ledger.insert(value).unwrap());
        }
        let reopened = RealizedPnlLedger::open(&p).unwrap();
        assert_eq!(
            reopened.records()[0]
                .cost_audit
                .as_ref()
                .unwrap()
                .actual_wallet_token_deltas,
            expected
        );
        let _ = fs::remove_file(p);
        let _ = fs::remove_file(wal);
    }

    #[test]
    fn conflicting_duplicate_and_imbalanced_double_entry_fail_closed() {
        let p = path();
        let wal = PathBuf::from(format!("{}.wal.jsonl", p.display()));
        let mut l = RealizedPnlLedger::open(&p).unwrap();
        l.insert(record()).unwrap();
        let mut bad = record();
        bad.realized_pnl_lamports = 9;
        assert!(l.insert(bad).is_err());

        let mut imbalanced = record();
        imbalanced.signature = "sig-bad".into();
        imbalanced.double_entry_lines[1].signed_amount = -7;
        assert!(l.insert(imbalanced).is_err());
        let _ = fs::remove_file(p);
        let _ = fs::remove_file(wal);
    }
}
