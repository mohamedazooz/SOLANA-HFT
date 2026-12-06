//! Execution transports: simulation, blockhash, local signing and
//! submission, and the durable pre-dispatch submission observer.

use crate::submission_journal::{JournalOutcome, PendingRef, PendingSubmission, SubmissionJournal};
use arb_errors::{ArbError, ArbResult, ProviderError};
use arb_executor::{
    BlockhashContext, BlockhashSource, SimulationReport, Simulator, SubmissionIntentSink, Submitter,
};
use arb_strategy::risk::RiskLedger;
use arb_tx::{KeypairV1, SealedV1};
use serde_json::json;
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::signature::Signature;
use std::sync::{Arc, Mutex};

use crate::rpc::{provider_transport_error, rpc_call};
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
            expected_net_profit_lamports: 0,
            submitted_at_ms: now_ms(),
            outcome: JournalOutcome::AwaitingFinality,
            transaction_signature: Some(signature.to_owned()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: self.wallet.clone(),
            loan_ata: String::new(),
            loan_mint: String::new(),
            raw_per_lamport: self.raw_per_lamport,
            tip_accounts: self.tip_accounts.clone(),
            tip_accounts_captured: true,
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

/// RPC `simulateTransaction` transport for the unsigned v1 wire envelope:
/// stub signature slots, `sigVerify: false` and `replaceRecentBlockhash: true`,
/// so the sealed message is never modified and no signing material is needed
/// for simulation.
pub(crate) struct RpcSimulator {
    pub(crate) rpc_url: String,
}

impl Simulator for RpcSimulator {
    fn simulate(&self, sealed: &SealedV1) -> ArbResult<SimulationReport> {
        let result = rpc_call(
            &self.rpc_url,
            "simulateTransaction",
            json!([
                sealed.unsigned_wire_base64(),
                {
                    "sigVerify": false,
                    "replaceRecentBlockhash": true,
                    "encoding": "base64",
                    "commitment": "confirmed",
                }
            ]),
        )?;
        let value = result.get("value").ok_or_else(|| {
            ArbError::Provider(ProviderError::Transport(
                "simulateTransaction: response missing value".to_string(),
            ))
        })?;
        if let Some(err) = value.get("err") {
            if !err.is_null() {
                return Err(ArbError::Simulation(arb_errors::SimulationError::Failed(
                    format!("{err}"),
                )));
            }
        }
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
            units_consumed: value
                .get("unitsConsumed")
                .and_then(|u| u.as_u64())
                .unwrap_or(0),
            logs,
        })
    }
}

/// RPC blockhash transport.
pub(crate) struct RpcBlockhashSource {
    pub(crate) rpc: RpcClient,
}

impl BlockhashSource for RpcBlockhashSource {
    fn latest_blockhash(&self) -> ArbResult<BlockhashContext> {
        let (hash, last_valid_block_height) = self
            .rpc
            .get_latest_blockhash_with_commitment(CommitmentConfig::confirmed())
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))?;
        Ok(BlockhashContext {
            hash,
            last_valid_block_height,
        })
    }

    fn block_height(&self) -> ArbResult<u64> {
        self.rpc
            .get_block_height()
            .map_err(|e| provider_transport_error(&self.rpc.url(), e))
    }
}

/// Signs the sealed v1 envelope locally and submits the base64 wire form with
/// preflight skipped; the executor has already simulated and risk-gated the
/// transaction.
pub(crate) struct KeypairSubmitter {
    pub(crate) rpc_url: String,
    pub(crate) keypair: KeypairV1,
}

impl Submitter for KeypairSubmitter {
    fn signed_wire(&self, sealed: &SealedV1) -> ArbResult<String> {
        sealed.signed_wire_base64(&self.keypair)
    }

    fn submit(&self, sealed: &SealedV1) -> ArbResult<Signature> {
        let wire = self.signed_wire(sealed)?;
        self.submit_signed_wire(sealed, &wire)
    }

    fn submit_signed_wire(&self, _sealed: &SealedV1, wire_b64: &str) -> ArbResult<Signature> {
        let result = rpc_call(
            &self.rpc_url,
            "sendTransaction",
            json!([
                wire_b64,
                { "encoding": "base64", "skipPreflight": true }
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
