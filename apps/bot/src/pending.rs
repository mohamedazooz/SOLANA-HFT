//! Pending-submission lifecycle: pre-dispatch journal enrichment, finalized
//! transaction reconciliation, and landing-status polling with realized-PnL
//! booking.

use crate::submission_journal::{JournalOutcome, PendingRef, PendingSubmission};
use arb_errors::{ArbError, ArbResult, StateError};
use arb_executor::engine::CycleReport;
use arb_executor::landing::LandingStatus;
use arb_executor::landing::{LandingStatusSource, SubmissionRef};
use arb_executor::metrics::Metrics;
use arb_executor::ExecutionOutcome;
use arb_provider::AccountFetcher;
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use tracing::{error, info, warn};

use arb_state::reconcile::reconcile;

use crate::bot::Bot;
use crate::realized_pnl_ledger::RealizedPnlRecord;
use crate::rpc::rpc_call;
use crate::transaction_reconciliation::reconcile_finalized_transaction;
use crate::transports::derive_ata;
use crate::util::{now_ms, raw_to_lamports};

/// Minimum spacing between landing-status polls. Jito documents a default
/// block-engine rate limit of one request per second per IP per region, so
/// polling faster than this risks 429s that would stall the landing EWMA.
const LANDING_POLL_INTERVAL_MS: u64 = 1_000;

/// Maximum direct-RPC signature polls per tick. Jito bundle correlation is
/// separately limited to one request per tick to respect its default IP rate limit.
const MAX_LANDING_POLLS_PER_TICK: usize = 4;

impl Bot {
    /// Enriches the signature intent that the executor persisted before dispatch.
    /// The expected quote PnL is diagnostic only and is never booked as realized.
    pub(crate) fn queue_pending(&mut self, report: &CycleReport) -> ArbResult<()> {
        let signature = match &report.outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                Metrics::inc(&self.metrics.submissions);
                signature.clone()
            }
            ExecutionOutcome::BundleSubmitted { signature, .. } => {
                Metrics::inc(&self.metrics.bundles);
                signature.clone()
            }
            ExecutionOutcome::SimulatedOnly { .. } => return Ok(()),
        };
        let reference = PendingRef::Signature(signature.clone());
        let expected_net_profit_lamports = raw_to_lamports(
            report.net_profit_raw,
            self.engine.strategy.loan_mint_raw_per_lamport,
        )
        .unwrap_or(0);
        let loan_program = self
            .store
            .get(&report.loop_def.loan_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| {
                ArbError::State(StateError::MissingSnapshot(
                    report.loop_def.loan_mint.to_string(),
                ))
            })?;
        let loan_ata = derive_ata(&self.wallet, &report.loop_def.loan_mint, &loan_program);
        let key = reference.key();
        let mut journal = self
            .submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        journal
            .update_context(
                &key,
                report
                    .priority_fee_lamports
                    .saturating_add(report.tip_lamports),
                report.cost_lamports,
                expected_net_profit_lamports,
                &self.wallet.to_string(),
                &loan_ata.to_string(),
                &report.loop_def.loan_mint.to_string(),
                self.engine.strategy.loan_mint_raw_per_lamport,
                &self.jito_tip_accounts,
            )
            .map_err(ArbError::Executor)?;
        let pending = journal
            .pending()
            .into_iter()
            .find(|item| item.reference.key() == key)
            .ok_or_else(|| {
                ArbError::Executor("pre-dispatch submission intent disappeared from journal".into())
            })?;
        drop(journal);
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|item| item.reference.key() == key)
        {
            *existing = pending;
        } else {
            self.pending.push(pending);
        }
        Ok(())
    }

    fn reconcile_pending_transaction(
        &mut self,
        pending: &PendingSubmission,
    ) -> Result<bool, String> {
        let Some(signature) = pending.transaction_signature.as_deref() else {
            return Ok(false);
        };
        let response = rpc_call(&self.landing_source.rpc_url, "getTransaction", json!([
            signature,
            {"commitment":"finalized", "encoding":"jsonParsed", "maxSupportedTransactionVersion":arb_tx::MAX_SUPPORTED_TRANSACTION_VERSION}
        ])).map_err(|e| e.to_string())?;
        if response.is_null() {
            return Ok(false);
        }

        // If the process died after the pre-dispatch intent was synced but
        // before the cycle report enriched it, recover the wallet/loan ATA by
        // matching configured loop ATAs against the finalized message keys.
        let wallet = if pending.wallet.is_empty() {
            self.wallet.to_string()
        } else {
            pending.wallet.clone()
        };
        let mut loan_mint = pending.loan_mint.clone();
        let mut loan_ata = pending.loan_ata.clone();
        let raw_per_lamport = pending
            .raw_per_lamport
            .or(self.engine.strategy.loan_mint_raw_per_lamport)
            .ok_or_else(|| {
                "missing configured loan-mint-to-lamports valuation; cannot book realized PnL"
                    .to_string()
            })?;
        if loan_ata.is_empty() || loan_mint.is_empty() {
            let keys = response
                .get("transaction")
                .and_then(|t| t.get("message"))
                .and_then(|m| m.get("accountKeys"))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    "finalized transaction accountKeys missing during context recovery".to_string()
                })?;
            let key_strings: Vec<&str> = keys
                .iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("pubkey").and_then(Value::as_str))
                })
                .collect();
            let wallet_pubkey = wallet
                .parse::<Pubkey>()
                .map_err(|e| format!("invalid journaled wallet pubkey: {e}"))?;
            let mut candidates = std::collections::BTreeMap::<String, String>::new();
            for loop_def in &self.loops {
                if let Some(snapshot) = self.store.get(&loop_def.loan_mint) {
                    let ata = derive_ata(&wallet_pubkey, &loop_def.loan_mint, &snapshot.owner)
                        .to_string();
                    if key_strings.contains(&ata.as_str()) {
                        candidates.insert(loop_def.loan_mint.to_string(), ata);
                    }
                }
            }
            if candidates.len() != 1 {
                return Err(format!("cannot uniquely infer loan mint/ATA from finalized transaction: {} candidate mints", candidates.len()));
            }
            let (mint, ata) = candidates
                .into_iter()
                .next()
                .expect("one candidate checked");
            loan_mint = mint;
            loan_ata = ata;
        }
        let (num, den) = raw_per_lamport;
        if num == 0 || den == 0 {
            return Err("invalid configured raw_per_lamport valuation".into());
        }
        if pending.wallet.is_empty()
            || pending.loan_ata.is_empty()
            || pending.loan_mint.is_empty()
            || pending.raw_per_lamport.is_none()
            || !pending.tip_accounts_captured
        {
            self.submission_journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .update_context(
                    &pending.reference.key(),
                    pending.fee_lamports,
                    pending.cost_lamports,
                    pending.expected_net_profit_lamports,
                    &wallet,
                    &loan_ata,
                    &loan_mint,
                    Some((num, den)),
                    if pending.tip_accounts_captured {
                        &pending.tip_accounts
                    } else {
                        &self.jito_tip_accounts
                    },
                )
                .map_err(|e| format!("persist recovered transaction context: {e}"))?;
        }
        let reconciled = reconcile_finalized_transaction(
            &response,
            signature,
            &wallet,
            &loan_ata,
            &loan_mint,
            (num, den),
            if pending.tip_accounts_captured {
                &pending.tip_accounts
            } else {
                &self.jito_tip_accounts
            },
        )?;
        if reconciled.block_time_ms > now_ms().saturating_add(60_000) {
            return Err("finalized transaction blockTime is unexpectedly in the future".into());
        }
        let record = RealizedPnlRecord {
            signature: reconciled.signature.clone(),
            slot: reconciled.slot,
            block_time_ms: reconciled.block_time_ms,
            realized_pnl_lamports: reconciled.realized_pnl_lamports,
            loan_token_delta_raw: reconciled.loan_token_delta_raw,
            fee_lamports: reconciled.meta_fee_lamports,
            tip_lamports: reconciled.tip_lamports,
        };
        let inserted = self.realized_pnl_ledger.insert(record.clone())?;
        if inserted {
            self.risk_ledger
                .record_realized_pnl(record.block_time_ms, record.realized_pnl_lamports);
        }
        self.submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_reconciled(&pending.reference.key(), record.realized_pnl_lamports)
            .map_err(|e| format!("persist journal reconciliation: {e}"))?;
        info!(signature = %signature, slot = reconciled.slot,
            loan_token_delta_raw = %reconciled.loan_token_delta_raw,
            fee_lamports = reconciled.meta_fee_lamports,
            tip_lamports = reconciled.tip_lamports,
            realized_pnl_lamports = reconciled.realized_pnl_lamports,
            execution_succeeded = reconciled.execution_succeeded,
            "finalized transaction reconciled and realized PnL durably recorded");
        Ok(true)
    }

    /// Polls landing state. Only finalized transaction status is terminal.
    /// A quote is not realized PnL; balance/fee reconciliation is a separate gate.
    pub(crate) fn poll_pending(&mut self) {
        // Pick up pre-dispatch intents even when a send/response error caused
        // the engine cycle to return before queue_pending could run.
        let durable = self
            .submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending();
        for item in durable.into_iter().filter(|item| !item.reconciled) {
            if let Some(current) = self
                .pending
                .iter_mut()
                .find(|current| current.reference.key() == item.reference.key())
            {
                *current = item;
            } else {
                self.pending.push(item);
            }
        }
        if self.pending.is_empty() {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(self.last_pending_poll_ms) < LANDING_POLL_INTERVAL_MS {
            return;
        }
        self.last_pending_poll_ms = now;
        let mut remaining = Vec::with_capacity(self.pending.len());
        let mut polls = 0usize;
        let mut jito_bundle_polls = 0usize;
        for mut pending in std::mem::take(&mut self.pending) {
            if pending.reconciled {
                continue;
            }
            if pending.outcome != JournalOutcome::AwaitingFinality {
                match self.reconcile_pending_transaction(&pending) {
                    Ok(true) => continue,
                    Ok(false) => remaining.push(pending),
                    Err(err) => {
                        warn!(error = %err, "finalized transaction reconciliation deferred; record retained");
                        remaining.push(pending);
                    }
                }
                continue;
            }
            if polls >= MAX_LANDING_POLLS_PER_TICK {
                remaining.push(pending);
                continue;
            }
            polls += 1;
            if pending.transaction_signature.is_none() {
                if let PendingRef::Signature(signature) = &pending.reference {
                    pending.transaction_signature = Some(signature.clone());
                    if let Err(err) = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .set_transaction_signature(&pending.reference.key(), signature)
                    {
                        error!(error = %err, "legacy signature journal migration failed");
                        remaining.push(pending);
                        continue;
                    }
                }
            }
            let bundle_id_for_poll =
                pending
                    .bundle_id
                    .clone()
                    .or_else(|| match &pending.reference {
                        PendingRef::Bundle(id) => Some(id.clone()),
                        _ => None,
                    });
            if let Some(bundle_id) =
                bundle_id_for_poll.filter(|_| !pending.bundle_correlation_checked)
            {
                if jito_bundle_polls < 1 {
                    jito_bundle_polls += 1;
                    match self.landing_source.bundle_signatures(&bundle_id) {
                        Ok(Some(signatures)) => {
                            if signatures.len() != 1 {
                                error!(count = signatures.len(), bundle_id = %bundle_id,
                                "bundle contains unexpected transaction count; refusing ambiguous PnL attribution");
                                remaining.push(pending);
                                continue;
                            }
                            let signature = signatures[0].clone();
                            if pending
                                .transaction_signature
                                .as_deref()
                                .is_some_and(|expected| expected != signature)
                            {
                                error!(bundle_id = %bundle_id, "Jito bundle signature does not match locally signed V1 payload");
                                remaining.push(pending);
                                continue;
                            }
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .set_transaction_signature(&pending.reference.key(), &signature)
                            {
                                error!(error = %err, "bundle signature correlation persistence failed");
                                remaining.push(pending);
                                continue;
                            }
                            pending.transaction_signature = Some(signature);
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %err, "could not persist bundle-correlation completion");
                                remaining.push(pending);
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                        }
                        Ok(None) => {
                            // The local signature was extracted from the exact signed wire before dispatch;
                            // a missing/aged-out Jito status does not block direct finalized-signature polling.
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %err, "could not persist unavailable bundle-status observation");
                                remaining.push(pending);
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                        }
                        Err(err) => {
                            warn!(error = %err, "Jito bundle correlation lookup failed; direct signature finality remains authoritative");
                            if let Err(persist_err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %persist_err, "could not persist bundle-correlation attempt");
                                remaining.push(pending);
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                        }
                    }
                }
            }
            let Some(signature) = pending.transaction_signature.as_deref() else {
                remaining.push(pending);
                continue;
            };
            match self
                .landing_source
                .status(SubmissionRef::Signature(signature))
            {
                Ok(LandingStatus::Landed) => {
                    let key = pending.reference.key();
                    let mark_res = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .mark_outcome(&key, JournalOutcome::FinalizedSuccessAwaitingReconciliation);
                    match mark_res {
                        Ok(_) => {
                            pending.outcome =
                                JournalOutcome::FinalizedSuccessAwaitingReconciliation;
                            self.landing_tracker.record(pending.fee_lamports, true);
                            Metrics::inc(&self.metrics.landed);
                            match self.reconcile_pending_transaction(&pending) {
                                Ok(true) => {}
                                Ok(false) => remaining.push(pending),
                                Err(err) => {
                                    warn!(error = %err, "landed transaction awaits exact balance reconciliation");
                                    remaining.push(pending);
                                }
                            }
                        }
                        Err(err) => {
                            error!(error = %err, "could not persist finalized success");
                            remaining.push(pending);
                        }
                    }
                }
                Ok(LandingStatus::Failed) => {
                    let key = pending.reference.key();
                    let mark_res = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .mark_outcome(&key, JournalOutcome::FinalizedFailureAwaitingReconciliation);
                    match mark_res {
                        Ok(_) => {
                            pending.outcome =
                                JournalOutcome::FinalizedFailureAwaitingReconciliation;
                            self.landing_tracker.record(pending.fee_lamports, false);
                            Metrics::inc(&self.metrics.failed);
                            match self.reconcile_pending_transaction(&pending) {
                                Ok(true) => {}
                                Ok(false) => remaining.push(pending),
                                Err(err) => {
                                    warn!(error = %err, "failed transaction awaits exact fee reconciliation");
                                    remaining.push(pending);
                                }
                            }
                        }
                        Err(err) => {
                            error!(error = %err, "could not persist finalized failure");
                            remaining.push(pending);
                        }
                    }
                }
                Ok(LandingStatus::Pending) | Ok(LandingStatus::NotFound) => {
                    if now.saturating_sub(pending.submitted_at_ms) >= 90_000 {
                        warn!(age_ms = now.saturating_sub(pending.submitted_at_ms),
                            "submission unresolved; retaining durable record (not classifying as loss)");
                    }
                    remaining.push(pending);
                }
                Err(err) => {
                    warn!(error = %err, "signature finality poll failed");
                    remaining.push(pending);
                }
            }
        }
        self.pending = remaining;
    }

    /// Compares the local store against finalized RPC state. A divergence
    /// invalidates the local view and rebuilds it from confirmed HTTP; the
    /// caller counts the event and may engage the kill switch on repetition.
    pub(crate) fn reconcile_once(&mut self) -> ArbResult<bool> {
        let remote = self.finalized_fetcher.fetch_accounts(&self.tracked_keys)?;
        let report = reconcile(
            &self.store,
            &remote,
            self.engine.strategy.max_reconcile_slot_delta,
        );
        if report.is_clean() {
            return Ok(true);
        }
        Metrics::inc(&self.metrics.reconcile_mismatches);
        let reason = format!("finalized reconciliation: {}", report.summary());
        self.store.mark_uncertain_external(reason.clone());
        warn!(reason = %reason, "finalized state divergence detected; rebuilding");
        self.rebuild_snapshot()?;
        self.store.set_live_feed_active(true);
        Ok(false)
    }
}
