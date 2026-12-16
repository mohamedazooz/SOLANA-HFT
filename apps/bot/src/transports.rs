//! Execution transports: simulation, blockhash, local signing and
//! submission, and the durable pre-dispatch submission observer.

use crate::submission_journal::{
    JournalOutcome, LifecycleStage, PendingRef, PendingSubmission, SubmissionJournal,
};
use arb_errors::{ArbError, ArbResult};
use arb_executor::{
    BlockhashContext, BlockhashSource, SimulationReport, Simulator, SubmissionIntentSink, Submitter,
};
use arb_provider::PooledRpcTransport;
use arb_strategy::risk::RiskLedger;
use arb_tx::{KeypairV1, SealedV1};
use serde_json::json;
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
use solana_sdk::signature::Signature;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::util::now_ms;

/// Persists the transaction signature synchronously before the signed bytes
/// leave the process. A failed dispatch still leaves a recoverable intent.
pub(crate) struct DurableSubmissionObserver {
    pub(crate) journal: Arc<Mutex<SubmissionJournal>>,
    pub(crate) risk_ledger: Arc<RiskLedger>,
    pub(crate) wallet: String,
    pub(crate) raw_per_lamport: Option<(u64, u64)>,
    pub(crate) tip_accounts: Vec<String>,
}
impl SubmissionIntentSink for DurableSubmissionObserver {
    fn before_dispatch(&self, signature: &str) -> ArbResult<()> {
        let intent = PendingSubmission {
            reference: PendingRef::Signature(signature.to_owned()),
            fee_lamports: 0,
            cost_lamports: 0,
            expected_net_profit_lamports: None,
            submitted_at_ms: now_ms(),
            outcome: JournalOutcome::AwaitingFinality,
            lifecycle_stage: LifecycleStage::Dispatched,
            blockhash: None,
            transaction_signature: Some(signature.to_owned()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: self.wallet.clone(),
            loan_ata: String::new(),
            loan_mint: String::new(),
            raw_per_lamport: self.raw_per_lamport,
            oracle_id: None,
            oracle_slot: None,
            oracle_timestamp_ms: None,
            oracle_source: None,
            expected_gross_raw: 0,
            expected_p_land_bps: 0,
            tip_accounts: self.tip_accounts.clone(),
            tip_accounts_captured: true,
            expected_tip_lamports: 0,
            expected_fee_entries: Vec::new(),
            expected_compute_unit_limit: None,
            expected_compute_units_consumed: None,
            reconciled: false,
            realized_pnl_lamports: None,
        };
        let inserted = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(intent)
            .map_err(ArbError::Executor)?;
        if !inserted {
            return Err(ArbError::Executor("transaction signature already exists in durable journal; refusing duplicate dispatch".into()));
        }
        self.risk_ledger.record_trade(now_ms());
        Ok(())
    }

    fn after_bundle_dispatch(&self, signature: &str, bundle_id: &str) -> ArbResult<()> {
        let updated = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_bundle_id(&format!("sig:{signature}"), bundle_id)
            .map_err(ArbError::Executor)?;
        if !updated {
            return Err(ArbError::Executor(
                "pre-dispatch intent missing while persisting Jito bundle id".into(),
            ));
        }
        Ok(())
    }
}

/// Unified RPC `simulateTransaction` transport backed by `PooledRpcTransport` (P1/P2/B7).
pub(crate) struct RpcSimulator {
    pub(crate) transport: Arc<PooledRpcTransport>,
}

impl Simulator for RpcSimulator {
    fn simulate(&self, sealed: &SealedV1) -> ArbResult<SimulationReport> {
        let value =
            self.transport
                .simulate_v1_wire(&sealed.unsigned_wire_base64(), "confirmed", false)?;
        if let Some(err) = value.get("err") {
            if !err.is_null() {
                let logs = value
                    .get("logs")
                    .and_then(|l| l.as_array())
                    .map(|l| {
                        l.iter()
                            .filter_map(|entry| entry.as_str())
                            .collect::<Vec<_>>()
                            .join(" | ")
                    })
                    .unwrap_or_default();
                return Err(ArbError::Simulation(arb_errors::SimulationError::Failed(
                    if logs.is_empty() {
                        format!("{err}")
                    } else {
                        format!("{err}; logs=[{logs}]")
                    },
                )));
            }
        }
        let units_consumed = parse_simulation_units_consumed(&value)?;
        let logs = value
            .get("logs")
            .and_then(|l| l.as_array())
            .map(|l| {
                l.iter()
                    .filter_map(|entry| entry.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(SimulationReport {
            units_consumed,
            logs,
        })
    }
}

fn parse_simulation_units_consumed(value: &serde_json::Value) -> ArbResult<u64> {
    value
        .get("unitsConsumed")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            ArbError::Simulation(arb_errors::SimulationError::Failed(
                "simulateTransaction response is missing a valid unitsConsumed value".into(),
            ))
        })
}

/// RPC blockhash transport with short TTL caching (B1) and immediate
/// pooled failover across all configured RPC endpoints on 429 or transport error.
pub(crate) struct RpcBlockhashSource {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) cache: Mutex<Option<(Instant, BlockhashContext, u64)>>,
    pub(crate) ttl: Duration,
}

impl RpcBlockhashSource {
    pub(crate) fn new(transport: Arc<PooledRpcTransport>) -> Self {
        Self {
            transport,
            cache: Mutex::new(None),
            ttl: Duration::from_millis(400),
        }
    }
}

impl BlockhashSource for RpcBlockhashSource {
    fn latest_blockhash(&self) -> ArbResult<BlockhashContext> {
        if let Ok(guard) = self.cache.lock() {
            if let Some((fetched_at, ctx, _)) = guard.as_ref() {
                if fetched_at.elapsed() < self.ttl {
                    return Ok(*ctx);
                }
            }
        }
        let result = self
            .transport
            .call_with_failover("getLatestBlockhash", json!([{"commitment": "confirmed"}]))?;
        let value = result.get("value").ok_or_else(|| {
            ArbError::Provider(arb_errors::ProviderError::Transport(
                "getLatestBlockhash: response missing value".into(),
            ))
        })?;
        let hash_str = value
            .get("blockhash")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                ArbError::Provider(arb_errors::ProviderError::Transport(
                    "getLatestBlockhash: response missing blockhash".into(),
                ))
            })?;
        let hash = Hash::from_str(hash_str).map_err(|e| {
            ArbError::Provider(arb_errors::ProviderError::Transport(format!(
                "getLatestBlockhash: invalid blockhash {hash_str}: {e}"
            )))
        })?;
        let last_valid_block_height = value
            .get("lastValidBlockHeight")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                ArbError::Provider(arb_errors::ProviderError::Transport(
                    "getLatestBlockhash: response missing lastValidBlockHeight".into(),
                ))
            })?;
        let ctx = BlockhashContext {
            hash,
            last_valid_block_height,
        };
        if let Ok(height_val) = self
            .transport
            .call_with_failover("getBlockHeight", json!([{"commitment": "confirmed"}]))
        {
            if let Some(height) = height_val.as_u64() {
                if let Ok(mut guard) = self.cache.lock() {
                    *guard = Some((Instant::now(), ctx, height));
                }
            }
        }
        Ok(ctx)
    }

    fn block_height(&self) -> ArbResult<u64> {
        if let Ok(guard) = self.cache.lock() {
            if let Some((fetched_at, _, height)) = guard.as_ref() {
                if fetched_at.elapsed() < self.ttl {
                    return Ok(*height);
                }
            }
        }
        let val = self
            .transport
            .call_with_failover("getBlockHeight", json!([{"commitment": "confirmed"}]))?;
        val.as_u64().ok_or_else(|| {
            ArbError::Provider(arb_errors::ProviderError::Transport(
                "getBlockHeight: response is not u64".into(),
            ))
        })
    }
}

/// Signs the sealed v1 envelope locally and submits via pooled RPC transport.
pub(crate) struct KeypairSubmitter {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) rpc_url: String,
    pub(crate) keypair: KeypairV1,
    pub(crate) skip_preflight: bool,
}

impl Submitter for KeypairSubmitter {
    fn signed_wire(
        &self,
        _admitted: &arb_executor::AdmittedExecution,
        sealed: &SealedV1,
    ) -> ArbResult<String> {
        sealed.signed_wire_base64(&self.keypair)
    }

    fn submit(
        &self,
        admitted: &arb_executor::AdmittedExecution,
        sealed: &SealedV1,
    ) -> ArbResult<Signature> {
        let wire = self.signed_wire(admitted, sealed)?;
        self.submit_signed_wire(admitted, sealed, &wire)
    }

    fn submit_signed_wire(
        &self,
        _admitted: &arb_executor::AdmittedExecution,
        _sealed: &SealedV1,
        wire_b64: &str,
    ) -> ArbResult<Signature> {
        let result = self.transport.call_url(
            &self.rpc_url,
            "sendTransaction",
            json!([
                wire_b64,
                {
                    "encoding": "base64",
                    "skipPreflight": self.skip_preflight,
                    "preflightCommitment": "confirmed"
                }
            ]),
        )?;
        result
            .as_str()
            .ok_or_else(|| {
                ArbError::Executor("sendTransaction: result is not a signature string".to_string())
            })?
            .parse::<Signature>()
            .map_err(|e| ArbError::Executor(format!("sendTransaction: bad signature: {e}")))
    }
}

/// SPL Associated Token Account program (verified against the SPL
/// program-registry; same address on every cluster).
const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    solana_sdk::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

/// Derives the associated token account for `mint` under `token_program`
/// (canonical ATA derivation seeds: wallet, token program, mint).
pub(crate) fn derive_ata(wallet: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[wallet.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0
}

#[cfg(test)]
mod simulation_cu_tests {
    use super::parse_simulation_units_consumed;
    use serde_json::json;

    #[test]
    fn simulation_cu_is_required_and_never_defaults_to_zero() {
        assert_eq!(
            parse_simulation_units_consumed(&json!({"unitsConsumed": 123})).unwrap(),
            123
        );
        assert!(parse_simulation_units_consumed(&json!({"logs": []})).is_err());
        assert!(parse_simulation_units_consumed(&json!({"unitsConsumed": null})).is_err());
    }
}
