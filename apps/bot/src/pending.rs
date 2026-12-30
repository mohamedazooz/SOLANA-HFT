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
use arb_strategy::costs::{build_double_entry_journal, OracleQuote, WSOL_MINT};
use arb_types::{FeeComponent, FeeEntry};
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tracing::{error, info, warn};

use arb_state::reconcile::{reconcile, Divergence};

use crate::bot::Bot;

/// Remote tip accounts must be a non-empty subset of the configured allowlist.
pub(crate) fn jito_tip_accounts_match(remote: &[String], allowlist: &HashSet<String>) -> bool {
    !remote.is_empty() && remote.iter().all(|account| allowlist.contains(account))
}
use crate::realized_pnl_ledger::{
    PersistedDoubleEntryLine, RealizedPnlRecord, TransactionCostAudit,
};
use crate::rpc::fetch_jito_tip_accounts;
use crate::transaction_reconciliation::reconcile_finalized_transaction;
use crate::transports::derive_ata;
use crate::util::{now_ms, raw_to_lamports};

impl Bot {
    /// Enriches the signature intent that the executor persisted before dispatch.
    /// The expected quote PnL is diagnostic only and is never booked as realized.
    pub(crate) fn queue_pending(&mut self, report: &CycleReport) -> ArbResult<()> {
        let signature = match &report.outcome {
            ExecutionOutcome::Submitted { signature, .. } => {
                Metrics::inc(&self.metrics.submissions);
                self.pending_exposures.insert(
                    signature.clone(),
                    (
                        report.loop_def.pool_a,
                        report.loop_def.pool_b,
                        report.loan_amount,
                    ),
                );
                signature.clone()
            }
            ExecutionOutcome::BundleSubmitted { signature, .. } => {
                Metrics::inc(&self.metrics.bundles);
                self.pending_exposures.insert(
                    signature.clone(),
                    (
                        report.loop_def.pool_a,
                        report.loop_def.pool_b,
                        report.loan_amount,
                    ),
                );
                signature.clone()
            }
            ExecutionOutcome::SimulatedOnly { .. } => return Ok(()),
        };
        let reference = PendingRef::Signature(signature.clone());
        let raw_per_lamport = report
            .oracle_quote
            .as_ref()
            .map(|q| (q.price_num, q.price_den))
            .or(self.engine.strategy.loan_mint_raw_per_lamport);
        // Missing/invalid valuation is not a zero-profit trade. Preserve the
        // distinction through the journal and realized-PnL comparison.
        let expected_net_profit_lamports = raw_to_lamports(report.net_profit_raw, raw_per_lamport);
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
                report.tip_lamports,
                &self.wallet.to_string(),
                &loan_ata.to_string(),
                &report.loop_def.loan_mint.to_string(),
                raw_per_lamport,
                &self.jito_tip_accounts,
            )
            .map_err(ArbError::Executor)?;
        journal
            .set_expected_audit(
                &key,
                report.gross_profit_raw,
                report.expected_p_land_bps,
                report.oracle_quote.as_ref().map(|q| q.oracle_id.as_str()),
                report.oracle_quote.as_ref().map(|q| q.slot),
                report.oracle_quote.as_ref().map(|q| q.timestamp_ms),
                report.oracle_quote.as_ref().map(|q| q.source.as_str()),
            )
            .map_err(ArbError::Executor)?;
        let expected_compute_units_consumed = match &report.outcome {
            ExecutionOutcome::Submitted { units_consumed, .. }
            | ExecutionOutcome::BundleSubmitted { units_consumed, .. }
            | ExecutionOutcome::SimulatedOnly { units_consumed, .. } => Some(*units_consumed),
        };
        journal
            .set_expected_cost_audit(
                &key,
                report.expected_fee_entries.clone(),
                Some(report.measured_cu_limit),
                expected_compute_units_consumed,
            )
            .map_err(ArbError::Executor)?;
        journal
            .set_lifecycle_stage(&key, crate::submission_journal::LifecycleStage::Inflight)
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
        // Capture the route fingerprint before the exposure entry is
        // released later in this function, so the landed observation is
        // grouped by the same pool pair the estimator is queried with.
        let estimator_fingerprint = match self.pending_exposures.get(signature) {
            Some((pool_a, pool_b, _)) => {
                arb_executor::v1_priority::writable_fingerprint(&[*pool_a, *pool_b])
            }
            None => arb_executor::v1_priority::writable_fingerprint(&[]),
        };
        let response = self
            .transport
            .call_with_failover(
                "getTransaction",
                json!([
                    signature,
                    {"commitment":"finalized", "encoding":"jsonParsed", "maxSupportedTransactionVersion":arb_tx::MAX_SUPPORTED_TRANSACTION_VERSION}
                ]),
            )
            .map_err(|e| e.to_string())?;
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
        // A3: Never fall back to current config at reconciliation time. Use the
        // frozen submission-time valuation (or exact WSOL 1:1 identity).
        let wsol_str = WSOL_MINT.to_string();
        let raw_per_lamport = if loan_mint == wsol_str {
            pending.raw_per_lamport.unwrap_or((1, 1))
        } else {
            pending.raw_per_lamport.ok_or_else(|| {
                "missing frozen submission-time oracle valuation; refusing current-config fallback"
                    .to_string()
            })?
        };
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
            for loop_def in self.loops.iter() {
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
            let Some((mint, ata)) = candidates.into_iter().next() else {
                return Err("journaled candidate map emptied after uniqueness check".into());
            };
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
                    pending.expected_tip_lamports,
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
        let reconciled = match reconcile_finalized_transaction(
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
        ) {
            Ok(reconciled) => reconciled,
            Err(err) => {
                if err.contains("residual") || err.contains("unexplained") {
                    Metrics::inc(&self.metrics.reconcile_mismatches);
                    error!(error = %err, "settlement residual mismatch; cycle continues");
                }
                return Err(err);
            }
        };

        // Calculate per-component deviations for metrics in i128, then
        // saturate into the i64 metric gauges. Plain `as i64` casts wrap
        // (u64 fee > i64::MAX becomes negative; i128 rent delta truncates),
        // which would flip deviation signs and poison cumulative metrics.
        // Expected components (from pending submission: cost_lamports includes
        // base signature fee + priority fee + tip, whereas meta.fee is base signature fee + priority fee).
        let expected_meta_fee = pending
            .cost_lamports
            .saturating_sub(pending.expected_tip_lamports);
        let fee_deviation = saturating_i64_from_i128(
            i128::from(reconciled.meta_fee_lamports) - i128::from(expected_meta_fee),
        );
        let tip_deviation = saturating_i64_from_i128(
            i128::from(reconciled.tip_lamports) - i128::from(pending.expected_tip_lamports),
        );
        // Existing ATAs have no rent; new ATA rent is tracked via ata_rent delta.
        let rent_deviation = saturating_i64_from_i128(reconciled.ata_rent_delta_lamports);

        if reconciled.block_time_ms > now_ms().saturating_add(60_000) {
            return Err("finalized transaction blockTime is unexpectedly in the future".into());
        }

        let oracle_id = pending
            .oracle_id
            .clone()
            .unwrap_or_else(|| format!("frozen:{loan_mint}:{num}/{den}"));
        let oracle_quote = OracleQuote {
            price_num: num,
            price_den: den,
            confidence_bps: 0,
            slot: pending.oracle_slot.unwrap_or(reconciled.slot),
            timestamp_ms: pending
                .oracle_timestamp_ms
                .unwrap_or(reconciled.block_time_ms),
            source: pending
                .oracle_source
                .clone()
                .unwrap_or_else(|| "frozen-journal".to_string()),
            oracle_id: oracle_id.clone(),
        };
        let double_entry = build_double_entry_journal(
            &reconciled.signature,
            reconciled.slot,
            &oracle_quote,
            reconciled.loan_token_delta_raw,
            0,
            reconciled.meta_fee_lamports,
            0,
            reconciled.tip_lamports,
            reconciled.ata_rent_delta_lamports,
            reconciled.realized_pnl_lamports,
        )
        .map_err(|e| format!("double-entry ledger verification failed: {e}"))?
        .into_iter()
        .map(|line| PersistedDoubleEntryLine {
            account: line.account.as_str().to_string(),
            unit: format!("{:?}", line.unit),
            signed_amount: line.signed_amount,
            oracle_id: line.oracle_id,
            oracle_price_num: line.oracle_price_num,
            oracle_price_den: line.oracle_price_den,
            slot: line.slot,
        })
        .collect();
        let deviation_lamports = pending
            .expected_net_profit_lamports
            .map(|expected| reconciled.realized_pnl_lamports.saturating_sub(expected));

        let expected_base_fee_lamports = sum_expected_fee_component(
            &pending.expected_fee_entries,
            FeeComponent::NetworkFeeLamports,
        )?;
        let expected_priority_fee_lamports = sum_expected_fee_component(
            &pending.expected_fee_entries,
            FeeComponent::PriorityFeeLamports,
        )?;
        let cost_audit = TransactionCostAudit {
            expected_fee_entries: pending.expected_fee_entries.clone(),
            expected_base_fee_lamports,
            expected_priority_fee_lamports,
            expected_tip_lamports: Some(pending.expected_tip_lamports),
            expected_compute_unit_limit: pending.expected_compute_unit_limit,
            expected_compute_units_consumed: pending.expected_compute_units_consumed,
            actual_base_fee_lamports: reconciled.base_fee_lamports,
            actual_priority_fee_lamports: reconciled.priority_fee_lamports,
            actual_compute_unit_limit: reconciled.compute_unit_limit,
            actual_compute_units_consumed: reconciled.compute_units_consumed,
            actual_cost_units: reconciled.cost_units,
            actual_tip_lamports: reconciled.tip_lamports,
            actual_ata_rent_delta_lamports: reconciled.ata_rent_delta_lamports,
            actual_wallet_token_deltas: reconciled.wallet_token_deltas.clone(),
            base_fee_deviation_lamports: signed_deviation(
                reconciled.base_fee_lamports,
                expected_base_fee_lamports,
            ),
            priority_fee_deviation_lamports: signed_deviation(
                reconciled.priority_fee_lamports,
                expected_priority_fee_lamports,
            ),
            tip_deviation_lamports: signed_deviation(
                Some(reconciled.tip_lamports),
                Some(pending.expected_tip_lamports),
            ),
            compute_units_deviation: signed_unit_deviation(
                reconciled.compute_units_consumed,
                pending.expected_compute_units_consumed,
            ),
        };
        let base_fee_deviation_lamports = cost_audit.base_fee_deviation_lamports;
        let priority_fee_deviation_lamports = cost_audit.priority_fee_deviation_lamports;
        let tip_deviation_lamports = cost_audit.tip_deviation_lamports;
        let compute_units_deviation = cost_audit.compute_units_deviation;
        let record = RealizedPnlRecord {
            signature: reconciled.signature.clone(),
            slot: reconciled.slot,
            block_time_ms: reconciled.block_time_ms,
            realized_pnl_lamports: reconciled.realized_pnl_lamports,
            loan_token_delta_raw: reconciled.loan_token_delta_raw,
            fee_lamports: reconciled.meta_fee_lamports,
            tip_lamports: reconciled.tip_lamports,
            oracle_id,
            oracle_price_num: num,
            oracle_price_den: den,
            expected_net_profit_lamports: pending.expected_net_profit_lamports,
            deviation_lamports,
            double_entry_lines: double_entry,
            cost_audit: Some(cost_audit),
        };
        let inserted = self.realized_pnl_ledger.insert(record.clone())?;
        if inserted {
            self.risk_ledger
                .record_realized_pnl(record.block_time_ms, record.realized_pnl_lamports);
            Metrics::set_i64(&self.metrics.deviation_fee_lamports, fee_deviation);
            Metrics::set_i64(&self.metrics.deviation_tip_lamports, tip_deviation);
            Metrics::set_i64(&self.metrics.deviation_rent_lamports, rent_deviation);
            self.metrics
                .deviation_fee_cumulative_lamports
                .fetch_add(fee_deviation, Ordering::Relaxed);
            self.metrics
                .deviation_tip_cumulative_lamports
                .fetch_add(tip_deviation, Ordering::Relaxed);
            self.metrics
                .deviation_rent_cumulative_lamports
                .fetch_add(rent_deviation, Ordering::Relaxed);
            if let Some(deviation) = deviation_lamports {
                Metrics::inc(&self.metrics.deviation_count);
                Metrics::set_i64(&self.metrics.deviation_last_lamports, deviation);
                self.metrics
                    .deviation_cumulative_lamports
                    .fetch_add(deviation, Ordering::Relaxed);
            }
            if let Ok(tg) = self.telegram.lock() {
                tg.record_settlement(&crate::telegram::SettlementSummary {
                    signature: reconciled.signature.clone(),
                    slot: reconciled.slot,
                    execution_succeeded: reconciled.execution_succeeded,
                    realized_pnl_lamports: reconciled.realized_pnl_lamports,
                    expected_net_profit_lamports: pending.expected_net_profit_lamports,
                    fee_lamports: reconciled.meta_fee_lamports,
                    tip_lamports: reconciled.tip_lamports,
                    ata_rent_delta_lamports: reconciled.ata_rent_delta_lamports,
                    compute_units_consumed: reconciled.compute_units_consumed,
                    loan_token_delta_raw: reconciled.loan_token_delta_raw,
                });
            }
        }
        if let Some((pool_a, pool_b, loan_amount)) = self.pending_exposures.remove(signature) {
            if let Some(exposure) = &self.engine.pool_exposure {
                exposure.release(&pool_a, loan_amount);
                exposure.release(&pool_b, loan_amount);
            }
        }
        self.submission_journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_reconciled(&pending.reference.key(), record.realized_pnl_lamports)
            .map_err(|e| format!("persist journal reconciliation: {e}"))?;
        // Feed the landed-observation V1 priority estimator with this
        // transaction's actual applied priority fee, grouped by the
        // route pool-pair fingerprint captured above (the same writable
        // set the engine queries with). The V1 total is absolute; it is
        // never normalized by CU.
        if let Some(estimator) = &self.v1_priority_estimator {
            if let (Some(priority_fee), Some(cu_limit)) = (
                reconciled.priority_fee_lamports,
                reconciled.compute_unit_limit,
            ) {
                if let Ok(cu_limit) = u32::try_from(cu_limit) {
                    estimator.observe(arb_executor::v1_priority::V1PriorityObservation {
                        priority_fee_lamports: priority_fee,
                        compute_units: cu_limit,
                        slot: reconciled.slot,
                        writable_fingerprint: estimator_fingerprint,
                    });
                }
            }
        }
        info!(signature = %signature, slot = reconciled.slot,
            loan_token_delta_raw = %reconciled.loan_token_delta_raw,
            fee_lamports = reconciled.meta_fee_lamports,
            base_fee_lamports = ?reconciled.base_fee_lamports,
            priority_fee_lamports = ?reconciled.priority_fee_lamports,
            compute_unit_limit = ?reconciled.compute_unit_limit,
            compute_units_consumed = ?reconciled.compute_units_consumed,
            cost_units = ?reconciled.cost_units,
            tip_lamports = reconciled.tip_lamports,
            ata_rent_delta_lamports = reconciled.ata_rent_delta_lamports,
            base_fee_deviation_lamports = ?base_fee_deviation_lamports,
            priority_fee_deviation_lamports = ?priority_fee_deviation_lamports,
            tip_deviation_lamports = ?tip_deviation_lamports,
            compute_units_deviation = ?compute_units_deviation,
            realized_pnl_lamports = reconciled.realized_pnl_lamports,
            expected_net_profit_lamports = pending.expected_net_profit_lamports,
            deviation_lamports,
            execution_succeeded = reconciled.execution_succeeded,
            "finalized transaction reconciled and recorded in double-entry ledger");
        if reconciled.execution_succeeded {
            // Refresh ATA inventory after a successful transaction so newly
            // created ATAs are known-existing next cycle. Rent movements
            // stay in their own fields above, never in realized PnL.
            self.ata_inventory.refresh_after_success();
        }
        Ok(true)
    }

    /// Polls Jito `getTipAccounts` on the configured cadence and validates
    /// against the configured allowlist (Plan §7.2 / F9). Any mismatch engages
    /// the kill switch so no tip can go to an unapproved account. A transport
    /// failure keeps the last verified allowlist.
    pub(crate) fn refresh_and_verify_jito_tip_accounts(&mut self) {
        if !self.jito_bundle_enabled || self.jito_tip_refresh_secs == 0 {
            return;
        }
        if self.last_jito_tip_refresh.elapsed().as_secs() < self.jito_tip_refresh_secs {
            return;
        }
        self.last_jito_tip_refresh = Instant::now();
        match fetch_jito_tip_accounts(&self.transport, &self.jito_block_engine_url) {
            Ok(remote) => {
                if !jito_tip_accounts_match(&remote, &self.jito_tip_allowlist) {
                    error!(
                        "Jito getTipAccounts diverged from configured allowlist; kill switch engaged"
                    );
                    self.kill_switch
                        .engage("Jito getTipAccounts diverged from configured allowlist");
                }
            }
            Err(err) => {
                warn!(error = %err, "Jito getTipAccounts refresh failed; retaining verified allowlist");
            }
        }
    }

    /// Polls landing state. Only finalized transaction status is terminal.
    /// A quote is not realized PnL; balance/fee reconciliation is a separate gate.
    pub(crate) fn poll_pending(&mut self) {
        self.refresh_and_verify_jito_tip_accounts();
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
        if now.saturating_sub(self.last_pending_poll_ms) < self.landing_poll_interval_ms {
            return;
        }
        self.last_pending_poll_ms = now;
        let mut remaining = Vec::with_capacity(self.pending.len());
        let mut polls = 0usize;
        let bundle_ids_to_poll: Vec<String> = self
            .pending
            .iter()
            .filter(|pending| {
                !pending.reconciled
                    && pending.outcome == JournalOutcome::AwaitingFinality
                    && !pending.bundle_correlation_checked
            })
            .filter_map(|pending| {
                pending
                    .bundle_id
                    .as_ref()
                    .or(match &pending.reference {
                        PendingRef::Bundle(id) => Some(id),
                        _ => None,
                    })
                    .cloned()
            })
            .take(5)
            .collect();
        let mut bundle_batch_results: std::collections::HashMap<
            String,
            ArbResult<Option<Vec<String>>>,
        > = std::collections::HashMap::new();
        if !bundle_ids_to_poll.is_empty() {
            let id_refs: Vec<&str> = bundle_ids_to_poll.iter().map(String::as_str).collect();
            match self.landing_source.bundle_signatures_batch(&id_refs) {
                Ok(entries) => {
                    for (bundle_id, entry) in bundle_ids_to_poll.into_iter().zip(entries) {
                        bundle_batch_results.insert(bundle_id, Ok(entry));
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    for bundle_id in bundle_ids_to_poll {
                        bundle_batch_results
                            .insert(bundle_id, Err(ArbError::Executor(msg.clone())));
                    }
                }
            }
        }
        for mut pending in std::mem::take(&mut self.pending) {
            if pending.reconciled {
                continue;
            }
            if pending.outcome != JournalOutcome::AwaitingFinality {
                match self.reconcile_pending_transaction(&pending) {
                    Ok(true) => continue,
                    Ok(false) => remaining.push(pending),
                    Err(err) => {
                        warn!(
                            reference = %pending.reference.key(),
                            signature = ?pending.transaction_signature,
                            bundle_id = ?pending.bundle_id,
                            error = %err,
                            "finalized transaction reconciliation deferred; record retained"
                        );
                        remaining.push(pending);
                    }
                }
                continue;
            }
            if polls >= self.max_landing_polls_per_tick {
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
                        error!(
                            reference = %pending.reference.key(),
                            signature = %signature,
                            error = %err,
                            "legacy signature journal migration failed"
                        );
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
                if let Some(batch_res) = bundle_batch_results.remove(&bundle_id) {
                    match batch_res {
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
        if self.tracked_keys.is_empty() {
            return Ok(true);
        }
        let remote = self.finalized_fetcher.fetch_accounts(&self.tracked_keys)?;
        let mut report = reconcile(
            &self.store,
            &remote,
            self.engine.strategy.max_reconcile_slot_delta,
        );
        // RPC providers rarely stream `accountSubscribe` ticks for the Clock sysvar;
        // a SlotLag on Clock alone reflects missed sysvar ticks, not stale pool data.
        strip_clock_slot_lag(&mut report);
        if report.is_clean() {
            return Ok(true);
        }
        Metrics::inc(&self.metrics.reconcile_mismatches);
        let reason = format!("finalized reconciliation: {}", report.summary());
        self.store.mark_uncertain_external(reason.clone());
        warn!(reason = %reason, "finalized state divergence detected; rebuilding");
        self.rebuild_snapshot()?;
        if self.feed.is_healthy() {
            self.store.set_live_feed_active(true);
        } else {
            self.store.mark_uncertain_external(
                "WebSocket feed became unhealthy during reconciliation rebuild",
            );
        }
        self.mark_all_loops_dirty();
        Ok(false)
    }
}

fn sum_expected_fee_component(
    entries: &[FeeEntry],
    component: FeeComponent,
) -> Result<Option<u64>, String> {
    let mut found = false;
    let mut total = 0u128;
    for entry in entries.iter().filter(|entry| entry.component == component) {
        found = true;
        total = total
            .checked_add(entry.raw)
            .ok_or_else(|| "expected fee-component sum overflow".to_string())?;
    }
    if !found {
        return Ok(None);
    }
    u64::try_from(total)
        .map(Some)
        .map_err(|_| "expected fee-component sum exceeds u64".to_string())
}

fn signed_deviation(actual: Option<u64>, expected: Option<u64>) -> Option<i64> {
    let delta = i128::from(actual?) - i128::from(expected?);
    i64::try_from(delta).ok()
}

/// Clamp an i128 amount into the i64 metric-gauge range instead of letting
/// an `as i64` cast wrap/truncate. Saturation preserves the sign, so a
/// pathological fee/rent magnitude saturates the gauge rather than
/// flipping the deviation sign.
fn saturating_i64_from_i128(value: i128) -> i64 {
    i64::try_from(value).unwrap_or(if value < 0 { i64::MIN } else { i64::MAX })
}

fn signed_unit_deviation(actual: Option<u64>, expected: Option<u64>) -> Option<i128> {
    Some(i128::from(actual?) - i128::from(expected?))
}

fn strip_clock_slot_lag(report: &mut arb_state::reconcile::ReconciliationReport) {
    report.divergences.retain(|div| {
        !matches!(
            div,
            Divergence::SlotLag { pubkey, .. } if *pubkey == solana_sdk::sysvar::clock::ID
        )
    });
}

#[cfg(test)]
mod tests {
    use crate::realized_pnl_ledger::RealizedPnlLedger;
    use crate::submission_journal::{
        JournalOutcome, LifecycleStage, PendingRef, PendingSubmission,
    };
    use crate::transaction_reconciliation::reconcile_finalized_transaction;
    use arb_types::{FeeComponent, FeeEntry};
    use serde_json::json;

    #[test]
    fn missing_expected_fee_component_remains_unknown_not_zero() {
        let entries = vec![FeeEntry::new(
            FeeComponent::DexFee,
            17,
            solana_pubkey::Pubkey::default(),
        )];
        assert_eq!(
            super::sum_expected_fee_component(&entries, FeeComponent::NetworkFeeLamports).unwrap(),
            None
        );
        assert_eq!(
            super::sum_expected_fee_component(&entries, FeeComponent::DexFee).unwrap(),
            Some(17)
        );
    }

    #[test]
    fn saturating_deviation_clamps_instead_of_wrapping() {
        // `u64::MAX as i64` wraps to -1; the saturating conversion must
        // instead clamp to i64::MAX and preserve the deviation sign.
        assert_eq!(
            super::saturating_i64_from_i128(i128::from(u64::MAX)),
            i64::MAX
        );
        assert_eq!(
            super::saturating_i64_from_i128(-i128::from(u64::MAX)),
            i64::MIN
        );
        assert_eq!(super::saturating_i64_from_i128(-42), -42);
        assert_eq!(super::saturating_i64_from_i128(0), 0);
    }

    #[test]
    fn explicitly_recorded_zero_fee_component_remains_zero() {
        let entries = vec![FeeEntry::new(
            FeeComponent::NetworkFeeLamports,
            0,
            solana_pubkey::Pubkey::default(),
        )];
        assert_eq!(
            super::sum_expected_fee_component(&entries, FeeComponent::NetworkFeeLamports).unwrap(),
            Some(0)
        );
    }

    #[test]
    fn historical_record_is_immutable_when_config_valuation_changes() {
        let p = std::env::temp_dir().join(format!(
            "frozen-oracle-test-{}.json",
            arb_types::now_unix_ns().0
        ));
        let wal = std::path::PathBuf::from(format!("{}.wal.jsonl", p.display()));
        let sig = "sig-frozen-1";
        let pending = PendingSubmission {
            reference: PendingRef::Signature(sig.into()),
            fee_lamports: 5_000,
            cost_lamports: 5_000,
            expected_net_profit_lamports: Some(10_000),
            submitted_at_ms: 100,
            outcome: JournalOutcome::FinalizedSuccessAwaitingReconciliation,
            lifecycle_stage: LifecycleStage::Landed,
            blockhash: None,
            transaction_signature: Some(sig.into()),
            bundle_id: None,
            bundle_correlation_checked: false,
            wallet: "wallet".into(),
            loan_ata: "loan-ata".into(),
            loan_mint: "usdc-mint".into(),
            // Frozen submission-time rate: 150 raw per lamport.
            raw_per_lamport: Some((150, 1)),
            oracle_id: Some("oracle:usdc:150/1".into()),
            oracle_slot: Some(50),
            oracle_timestamp_ms: Some(100),
            oracle_source: Some("static-config".into()),
            expected_gross_raw: 2_250_000,
            expected_p_land_bps: 5_000,
            tip_accounts: vec![],
            tip_accounts_captured: true,
            expected_tip_lamports: 0,
            expected_fee_entries: Vec::new(),
            expected_compute_unit_limit: None,
            expected_compute_units_consumed: None,
            reconciled: false,
            realized_pnl_lamports: None,
        };
        let tx = json!({
            "slot": 50,
            "blockTime": 100,
            "meta": {
                "err": null,
                "fee": 5000,
                "preBalances": [100000, 2039280],
                "postBalances": [95000, 2039280],
                "preTokenBalances": [{"accountIndex": 1, "mint": "usdc-mint", "owner": "wallet", "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", "uiTokenAmount": {"amount": "1000000"}}],
                "postTokenBalances": [{"accountIndex": 1, "mint": "usdc-mint", "owner": "wallet", "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", "uiTokenAmount": {"amount": "3250000"}}]
            },
            "transaction": {
                "signatures": [sig],
                "message": {
                    "accountKeys": ["wallet", "loan-ata"],
                    "transactionConfig": {
                        "priorityFee": 0,
                        "computeUnitLimit": 200_000
                    },
                    "instructions": []
                }
            }
        });
        let frozen_rate = pending.raw_per_lamport.unwrap();
        let rec = reconcile_finalized_transaction(
            &tx,
            sig,
            &pending.wallet,
            &pending.loan_ata,
            &pending.loan_mint,
            frozen_rate,
            &pending.tip_accounts,
        )
        .unwrap();
        let mut ledger = RealizedPnlLedger::open(&p).unwrap();
        let record = crate::realized_pnl_ledger::RealizedPnlRecord {
            signature: rec.signature,
            slot: rec.slot,
            block_time_ms: rec.block_time_ms,
            realized_pnl_lamports: rec.realized_pnl_lamports,
            loan_token_delta_raw: rec.loan_token_delta_raw,
            fee_lamports: rec.meta_fee_lamports,
            tip_lamports: rec.tip_lamports,
            oracle_id: pending.oracle_id.unwrap(),
            oracle_price_num: frozen_rate.0,
            oracle_price_den: frozen_rate.1,
            expected_net_profit_lamports: pending.expected_net_profit_lamports,
            deviation_lamports: pending
                .expected_net_profit_lamports
                .map(|expected| rec.realized_pnl_lamports.saturating_sub(expected)),
            double_entry_lines: vec![],
            cost_audit: None,
        };
        ledger.insert(record.clone()).unwrap();

        // Even if current config changes to e.g. (300, 1), reopening and recomputing
        // from the stored record produces the exact same historical PnL (A3).
        let reopened = RealizedPnlLedger::open(&p).unwrap();
        let stored = &reopened.records()[0];
        assert_eq!(stored.realized_pnl_lamports, 10_000);
        assert_eq!(stored.recompute_from_raw().unwrap(), 10_000);
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(wal);
    }

    #[test]
    fn tip_allowlist_rejects_empty_and_unknown_accounts() {
        use std::collections::HashSet;

        let allowlist: HashSet<String> = ["allowed".to_string()].into_iter().collect();
        assert!(super::jito_tip_accounts_match(
            &["allowed".to_string()],
            &allowlist
        ));
        assert!(!super::jito_tip_accounts_match(&[], &allowlist));
        assert!(!super::jito_tip_accounts_match(
            &["other".to_string()],
            &allowlist
        ));
    }

    #[test]
    fn strip_clock_slot_lag_ignores_only_clock_slot_lag() {
        use arb_state::reconcile::{Divergence, ReconciliationReport};
        use solana_pubkey::Pubkey;

        let pool = Pubkey::new_unique();
        let mut report = ReconciliationReport {
            checked: 2,
            divergences: vec![
                Divergence::SlotLag {
                    pubkey: solana_sdk::sysvar::clock::ID,
                    local_slot: 100,
                    remote_slot: 160,
                    delta: 60,
                },
                Divergence::DataMismatch {
                    pubkey: pool,
                    slot: 160,
                },
            ],
        };
        super::strip_clock_slot_lag(&mut report);
        assert_eq!(report.divergences.len(), 1);
        assert!(matches!(
            report.divergences[0],
            Divergence::DataMismatch { pubkey, .. } if pubkey == pool
        ));
    }
}
