//! Pending-submission lifecycle: pre-dispatch journal enrichment, finalized
//! transaction reconciliation, and landing-status polling with realized-PnL
//! booking.

use crate::submission_journal::{JournalOutcome, PendingRef, PendingSubmission, SubmissionJournal};
use arb_errors::{ArbError, ArbResult, StateError};
use arb_executor::engine::CycleReport;
use arb_executor::landing::LandingStatus;
use arb_executor::landing::{LandingStatusSource, SubmissionRef};
use arb_executor::metrics::Metrics;
use arb_executor::ExecutionOutcome;
use arb_provider::{AccountFetcher, PooledRpcTransport};
use arb_state::AccountStore;
use arb_strategy::costs::{build_double_entry_journal, OracleQuote, WSOL_MINT};
use arb_strategy::ArbLoop;
use arb_types::{FeeComponent, FeeEntry};
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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
        self.reconciliation.trigger_poll();
        Ok(())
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

    /// Non-blocking drain of completed reconciliations from the background
    /// `ReconciliationWorker`, updating `pending_exposures`, `RiskLedger`,
    /// `LandingTracker`, `RealizedPnlLedger`, `SubmissionJournal`, and
    /// `V1PriorityEstimator` without stalling WebSocket event draining.
    pub(crate) fn sync_reconciliations(&mut self) {
        while let Ok(completion) = self.reconciliation.completion_rx.try_recv() {
            match completion {
                ReconcileCompletion::TipAccountsDiverged { reason } => {
                    self.kill_switch.engage(&reason);
                }
                ReconcileCompletion::BundleCorrelated {
                    reference_key,
                    transaction_signature,
                } => {
                    if let Some(item) = self
                        .pending
                        .iter_mut()
                        .find(|item| item.reference.key() == reference_key)
                    {
                        if let Some(sig) = transaction_signature {
                            item.transaction_signature = Some(sig);
                        }
                        item.bundle_correlation_checked = true;
                    }
                }
                ReconcileCompletion::FinalizedOutcome {
                    reference_key,
                    outcome,
                    fee_lamports,
                    landed,
                } => {
                    if let Some(item) = self
                        .pending
                        .iter_mut()
                        .find(|item| item.reference.key() == reference_key)
                    {
                        item.outcome = outcome;
                    }
                    self.landing_tracker.record(fee_lamports, landed);
                    if landed {
                        Metrics::inc(&self.metrics.landed);
                    } else {
                        Metrics::inc(&self.metrics.failed);
                    }
                }
                ReconcileCompletion::Reconciled(payload) => {
                    let ReconciledCompletionPayload {
                        reference_key,
                        signature,
                        record,
                        settlement_summary,
                        priority_fee_lamports,
                        compute_unit_limit,
                        execution_succeeded,
                        fee_deviation,
                        tip_deviation,
                        rent_deviation,
                        base_fee_deviation_lamports,
                        priority_fee_deviation_lamports,
                        tip_deviation_lamports,
                        compute_units_deviation,
                        actual_base_fee_lamports,
                        actual_compute_units_consumed,
                        actual_cost_units,
                    } = *payload;
                    // Capture the route fingerprint before releasing `pending_exposures`.
                    let estimator_fingerprint = match self.pending_exposures.get(&signature) {
                        Some((pool_a, pool_b, _)) => {
                            arb_executor::v1_priority::writable_fingerprint(&[*pool_a, *pool_b])
                        }
                        None => arb_executor::v1_priority::writable_fingerprint(&[]),
                    };
                    let inserted = match self.realized_pnl_ledger.insert(record.clone()) {
                        Ok(inserted) => inserted,
                        Err(err) => {
                            warn!(
                                reference = %reference_key,
                                signature = %signature,
                                error = %err,
                                "realized PnL ledger persistence deferred; retaining pending submission"
                            );
                            continue;
                        }
                    };
                    if inserted {
                        self.risk_ledger.record_realized_pnl(
                            record.block_time_ms,
                            record.realized_pnl_lamports,
                        );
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
                        if let Some(deviation) = record.deviation_lamports {
                            Metrics::inc(&self.metrics.deviation_count);
                            Metrics::set_i64(&self.metrics.deviation_last_lamports, deviation);
                            self.metrics
                                .deviation_cumulative_lamports
                                .fetch_add(deviation, Ordering::Relaxed);
                        }
                        if let Ok(tg) = self.telegram.lock() {
                            tg.record_settlement(&settlement_summary);
                        }
                    }
                    if let Some((pool_a, pool_b, loan_amount)) =
                        self.pending_exposures.remove(&signature)
                    {
                        if let Some(exposure) = &self.engine.pool_exposure {
                            exposure.release(&pool_a, loan_amount);
                            exposure.release(&pool_b, loan_amount);
                        }
                    }
                    if let Err(err) = self
                        .submission_journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .mark_reconciled(&reference_key, record.realized_pnl_lamports)
                    {
                        warn!(
                            reference = %reference_key,
                            signature = %signature,
                            error = %err,
                            "persist journal reconciliation deferred; retaining pending submission"
                        );
                        continue;
                    }
                    if let Some(estimator) = &self.v1_priority_estimator {
                        if let (Some(priority_fee), Some(cu_limit)) =
                            (priority_fee_lamports, compute_unit_limit)
                        {
                            if let Ok(cu_limit) = u32::try_from(cu_limit) {
                                estimator.observe(
                                    arb_executor::v1_priority::V1PriorityObservation {
                                        priority_fee_lamports: priority_fee,
                                        compute_units: cu_limit,
                                        slot: record.slot,
                                        writable_fingerprint: estimator_fingerprint,
                                    },
                                );
                            }
                        }
                    }
                    self.pending
                        .retain(|item| item.reference.key() != reference_key);
                    info!(
                        signature = %signature,
                        slot = record.slot,
                        loan_token_delta_raw = %record.loan_token_delta_raw,
                        fee_lamports = record.fee_lamports,
                        base_fee_lamports = ?actual_base_fee_lamports,
                        priority_fee_lamports = ?priority_fee_lamports,
                        compute_unit_limit = ?compute_unit_limit,
                        compute_units_consumed = ?actual_compute_units_consumed,
                        cost_units = ?actual_cost_units,
                        tip_lamports = record.tip_lamports,
                        ata_rent_delta_lamports = settlement_summary.ata_rent_delta_lamports,
                        base_fee_deviation_lamports = ?base_fee_deviation_lamports,
                        priority_fee_deviation_lamports = ?priority_fee_deviation_lamports,
                        tip_deviation_lamports = ?tip_deviation_lamports,
                        compute_units_deviation = ?compute_units_deviation,
                        realized_pnl_lamports = record.realized_pnl_lamports,
                        expected_net_profit_lamports = record.expected_net_profit_lamports,
                        deviation_lamports = record.deviation_lamports,
                        execution_succeeded,
                        "finalized transaction reconciled and recorded in double-entry ledger"
                    );
                }
            }
        }
    }

    /// Non-blocking pending-submission coordinator tick: drains completed
    /// reconciliations from the background worker, syncs durable intents into
    /// `self.pending`, and nudges the background `ReconciliationWorker` via
    /// bounded `crossbeam_channel` without performing HTTP RPCs on the WS loop.
    pub(crate) fn poll_pending(&mut self) {
        self.sync_reconciliations();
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
        if !self.pending.is_empty() || (self.jito_bundle_enabled && self.jito_tip_refresh_secs > 0)
        {
            self.reconciliation.trigger_poll();
        }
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

pub(crate) trait ReconciliationStatusClient: Send + Sync {
    fn status(&self, submission: SubmissionRef<'_>) -> ArbResult<LandingStatus>;
    fn bundle_signatures_batch(&self, bundle_ids: &[&str]) -> ArbResult<Vec<Option<Vec<String>>>>;
}

impl ReconciliationStatusClient for crate::rpc::RpcLandingStatusSource {
    fn status(&self, submission: SubmissionRef<'_>) -> ArbResult<LandingStatus> {
        LandingStatusSource::status(self, submission)
    }

    fn bundle_signatures_batch(&self, bundle_ids: &[&str]) -> ArbResult<Vec<Option<Vec<String>>>> {
        crate::rpc::RpcLandingStatusSource::bundle_signatures_batch(self, bundle_ids)
    }
}

pub(crate) enum ReconcileCommand {
    PollPending,
    Shutdown,
}

pub(crate) struct ReconciledCompletionPayload {
    pub(crate) reference_key: String,
    pub(crate) signature: String,
    pub(crate) record: RealizedPnlRecord,
    pub(crate) settlement_summary: crate::telegram::SettlementSummary,
    pub(crate) priority_fee_lamports: Option<u64>,
    pub(crate) compute_unit_limit: Option<u64>,
    pub(crate) execution_succeeded: bool,
    pub(crate) fee_deviation: i64,
    pub(crate) tip_deviation: i64,
    pub(crate) rent_deviation: i64,
    pub(crate) base_fee_deviation_lamports: Option<i64>,
    pub(crate) priority_fee_deviation_lamports: Option<i64>,
    pub(crate) tip_deviation_lamports: Option<i64>,
    pub(crate) compute_units_deviation: Option<i128>,
    pub(crate) actual_base_fee_lamports: Option<u64>,
    pub(crate) actual_compute_units_consumed: Option<u64>,
    pub(crate) actual_cost_units: Option<u64>,
}

pub(crate) enum ReconcileCompletion {
    TipAccountsDiverged {
        reason: String,
    },
    BundleCorrelated {
        reference_key: String,
        transaction_signature: Option<String>,
    },
    FinalizedOutcome {
        reference_key: String,
        outcome: JournalOutcome,
        fee_lamports: u64,
        landed: bool,
    },
    Reconciled(Box<ReconciledCompletionPayload>),
}

const RECONCILE_CMD_CHANNEL_CAPACITY: usize = 64;
const RECONCILE_COMPLETION_CHANNEL_CAPACITY: usize = 256;
const IN_FLIGHT_RECONCILE_TTL: Duration = Duration::from_secs(5);

pub(crate) struct ReconciliationHandle {
    pub(crate) cmd_tx: crossbeam_channel::Sender<ReconcileCommand>,
    pub(crate) completion_rx: crossbeam_channel::Receiver<ReconcileCompletion>,
    shutdown: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ReconciliationHandle {
    pub(crate) fn trigger_poll(&self) {
        let _ = self.cmd_tx.try_send(ReconcileCommand::PollPending);
    }
}

impl Drop for ReconciliationHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(ReconcileCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) struct ReconciliationWorkerConfig {
    pub(crate) transport: Arc<PooledRpcTransport>,
    pub(crate) status_client: Arc<dyn ReconciliationStatusClient>,
    pub(crate) submission_journal: Arc<Mutex<SubmissionJournal>>,
    pub(crate) store: Arc<AccountStore>,
    pub(crate) loops: Arc<[ArbLoop]>,
    pub(crate) ata_inventory: Arc<crate::ata_inventory::AtaInventoryManager>,
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) wallet: Pubkey,
    pub(crate) jito_bundle_enabled: bool,
    pub(crate) jito_block_engine_url: String,
    pub(crate) jito_tip_accounts: Vec<String>,
    pub(crate) jito_tip_allowlist: HashSet<String>,
    pub(crate) jito_tip_refresh_secs: u64,
    pub(crate) landing_poll_interval_ms: u64,
    pub(crate) max_landing_polls_per_tick: usize,
}

pub(crate) struct ReconciliationWorker {
    transport: Arc<PooledRpcTransport>,
    status_client: Arc<dyn ReconciliationStatusClient>,
    submission_journal: Arc<Mutex<SubmissionJournal>>,
    store: Arc<AccountStore>,
    loops: Arc<[ArbLoop]>,
    ata_inventory: Arc<crate::ata_inventory::AtaInventoryManager>,
    metrics: Arc<Metrics>,
    wallet: Pubkey,
    jito_bundle_enabled: bool,
    jito_block_engine_url: String,
    jito_tip_accounts: Vec<String>,
    jito_tip_allowlist: HashSet<String>,
    jito_tip_refresh_secs: u64,
    last_jito_tip_refresh: Instant,
    landing_poll_interval_ms: u64,
    max_landing_polls_per_tick: usize,
    last_pending_poll_ms: u64,
    in_flight_reconciled: HashMap<String, Instant>,
    cmd_rx: crossbeam_channel::Receiver<ReconcileCommand>,
    completion_tx: crossbeam_channel::Sender<ReconcileCompletion>,
    shutdown: Arc<AtomicBool>,
}

impl ReconciliationWorker {
    pub(crate) fn spawn(config: ReconciliationWorkerConfig) -> ArbResult<ReconciliationHandle> {
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(RECONCILE_CMD_CHANNEL_CAPACITY);
        let (completion_tx, completion_rx) =
            crossbeam_channel::bounded(RECONCILE_COMPLETION_CHANNEL_CAPACITY);
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown);
        let mut worker = Self {
            transport: config.transport,
            status_client: config.status_client,
            submission_journal: config.submission_journal,
            store: config.store,
            loops: config.loops,
            ata_inventory: config.ata_inventory,
            metrics: config.metrics,
            wallet: config.wallet,
            jito_bundle_enabled: config.jito_bundle_enabled,
            jito_block_engine_url: config.jito_block_engine_url,
            jito_tip_accounts: config.jito_tip_accounts,
            jito_tip_allowlist: config.jito_tip_allowlist,
            jito_tip_refresh_secs: config.jito_tip_refresh_secs,
            last_jito_tip_refresh: Instant::now(),
            landing_poll_interval_ms: config.landing_poll_interval_ms,
            max_landing_polls_per_tick: config.max_landing_polls_per_tick,
            last_pending_poll_ms: 0,
            in_flight_reconciled: HashMap::new(),
            cmd_rx,
            completion_tx,
            shutdown: worker_shutdown,
        };
        let handle = std::thread::Builder::new()
            .name("bot-reconciliation-worker".into())
            .spawn(move || worker.run_loop())
            .map_err(|err| {
                ArbError::Executor(format!("failed to spawn reconciliation worker: {err}"))
            })?;
        Ok(ReconciliationHandle {
            cmd_tx,
            completion_rx,
            shutdown,
            worker: Some(handle),
        })
    }

    fn run_loop(&mut self) {
        let idle_wait = Duration::from_millis(self.landing_poll_interval_ms.clamp(25, 500));
        while !self.shutdown.load(Ordering::Acquire) {
            match self.cmd_rx.recv_timeout(idle_wait) {
                Ok(ReconcileCommand::PollPending) => {
                    // Coalesce burst poll triggers queued while previous cycle ran.
                    while let Ok(cmd) = self.cmd_rx.try_recv() {
                        if matches!(cmd, ReconcileCommand::Shutdown) {
                            return;
                        }
                    }
                    self.process_tick();
                }
                Ok(ReconcileCommand::Shutdown) => return,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    self.process_tick();
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn send_completion(&self, completion: ReconcileCompletion) -> bool {
        let mut item = Some(completion);
        while !self.shutdown.load(Ordering::Acquire) {
            let Some(msg) = item.take() else {
                return true;
            };
            match self
                .completion_tx
                .send_timeout(msg, Duration::from_millis(50))
            {
                Ok(()) => return true,
                Err(crossbeam_channel::SendTimeoutError::Timeout(returned)) => {
                    item = Some(returned);
                }
                Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
            }
        }
        false
    }

    fn refresh_and_verify_jito_tip_accounts(&mut self) {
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
                    let _ = self.send_completion(ReconcileCompletion::TipAccountsDiverged {
                        reason: "Jito getTipAccounts diverged from configured allowlist".into(),
                    });
                }
            }
            Err(err) => {
                warn!(error = %err, "Jito getTipAccounts refresh failed; retaining verified allowlist");
            }
        }
    }

    fn process_tick(&mut self) {
        self.refresh_and_verify_jito_tip_accounts();
        self.in_flight_reconciled
            .retain(|_, sent_at| sent_at.elapsed() < IN_FLIGHT_RECONCILE_TTL);

        let pending_items: Vec<PendingSubmission> = {
            let journal = self
                .submission_journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            journal
                .pending()
                .into_iter()
                .filter(|item| {
                    !item.reconciled
                        && !self
                            .in_flight_reconciled
                            .contains_key(&item.reference.key())
                })
                .collect()
        };
        if pending_items.is_empty() {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(self.last_pending_poll_ms) < self.landing_poll_interval_ms {
            return;
        }
        self.last_pending_poll_ms = now;

        let mut polls = 0usize;
        let bundle_ids_to_poll: Vec<String> = pending_items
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
        let mut bundle_batch_results: HashMap<String, ArbResult<Option<Vec<String>>>> =
            HashMap::new();
        if !bundle_ids_to_poll.is_empty() {
            let id_refs: Vec<&str> = bundle_ids_to_poll.iter().map(String::as_str).collect();
            match self.status_client.bundle_signatures_batch(&id_refs) {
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

        for mut pending in pending_items {
            if self.shutdown.load(Ordering::Acquire) {
                return;
            }
            if pending.outcome != JournalOutcome::AwaitingFinality {
                self.reconcile_and_emit(&pending);
                continue;
            }
            if polls >= self.max_landing_polls_per_tick {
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
                                continue;
                            }
                            let signature = signatures[0].clone();
                            if pending
                                .transaction_signature
                                .as_deref()
                                .is_some_and(|expected| expected != signature)
                            {
                                error!(bundle_id = %bundle_id, "Jito bundle signature does not match locally signed V1 payload");
                                continue;
                            }
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .set_transaction_signature(&pending.reference.key(), &signature)
                            {
                                error!(error = %err, "bundle signature correlation persistence failed");
                                continue;
                            }
                            pending.transaction_signature = Some(signature.clone());
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %err, "could not persist bundle-correlation completion");
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                            let _ = self.send_completion(ReconcileCompletion::BundleCorrelated {
                                reference_key: pending.reference.key(),
                                transaction_signature: Some(signature),
                            });
                        }
                        Ok(None) => {
                            if let Err(err) = self
                                .submission_journal
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .mark_bundle_correlation_checked(&pending.reference.key())
                            {
                                error!(error = %err, "could not persist unavailable bundle-status observation");
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                            let _ = self.send_completion(ReconcileCompletion::BundleCorrelated {
                                reference_key: pending.reference.key(),
                                transaction_signature: None,
                            });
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
                                continue;
                            }
                            pending.bundle_correlation_checked = true;
                            let _ = self.send_completion(ReconcileCompletion::BundleCorrelated {
                                reference_key: pending.reference.key(),
                                transaction_signature: None,
                            });
                        }
                    }
                }
            }
            let Some(signature) = pending.transaction_signature.as_deref() else {
                continue;
            };
            match self
                .status_client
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
                            let _ = self.send_completion(ReconcileCompletion::FinalizedOutcome {
                                reference_key: key,
                                outcome: JournalOutcome::FinalizedSuccessAwaitingReconciliation,
                                fee_lamports: pending.fee_lamports,
                                landed: true,
                            });
                            self.reconcile_and_emit(&pending);
                        }
                        Err(err) => {
                            error!(error = %err, "could not persist finalized success");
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
                            let _ = self.send_completion(ReconcileCompletion::FinalizedOutcome {
                                reference_key: key,
                                outcome: JournalOutcome::FinalizedFailureAwaitingReconciliation,
                                fee_lamports: pending.fee_lamports,
                                landed: false,
                            });
                            self.reconcile_and_emit(&pending);
                        }
                        Err(err) => {
                            error!(error = %err, "could not persist finalized failure");
                        }
                    }
                }
                Ok(LandingStatus::Pending) | Ok(LandingStatus::NotFound) => {
                    if now.saturating_sub(pending.submitted_at_ms) >= 90_000 {
                        warn!(age_ms = now.saturating_sub(pending.submitted_at_ms),
                            "submission unresolved; retaining durable record (not classifying as loss)");
                    }
                }
                Err(err) => {
                    warn!(error = %err, "signature finality poll failed");
                }
            }
        }
    }

    fn reconcile_and_emit(&mut self, pending: &PendingSubmission) {
        match self.reconcile_pending_transaction(pending) {
            Ok(Some(completion)) => {
                let key = pending.reference.key();
                if self.send_completion(completion) {
                    self.in_flight_reconciled.insert(key, Instant::now());
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    reference = %pending.reference.key(),
                    signature = ?pending.transaction_signature,
                    bundle_id = ?pending.bundle_id,
                    error = %err,
                    "finalized transaction reconciliation deferred; record retained"
                );
            }
        }
    }

    fn reconcile_pending_transaction(
        &self,
        pending: &PendingSubmission,
    ) -> Result<Option<ReconcileCompletion>, String> {
        let Some(signature) = pending.transaction_signature.as_deref() else {
            return Ok(None);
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
            return Ok(None);
        }

        let wallet = if pending.wallet.is_empty() {
            self.wallet.to_string()
        } else {
            pending.wallet.clone()
        };
        let mut loan_mint = pending.loan_mint.clone();
        let mut loan_ata = pending.loan_ata.clone();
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
                return Err(format!(
                    "cannot uniquely infer loan mint/ATA from finalized transaction: {} candidate mints",
                    candidates.len()
                ));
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

        let expected_meta_fee = pending
            .cost_lamports
            .saturating_sub(pending.expected_tip_lamports);
        let fee_deviation = saturating_i64_from_i128(
            i128::from(reconciled.meta_fee_lamports) - i128::from(expected_meta_fee),
        );
        let tip_deviation = saturating_i64_from_i128(
            i128::from(reconciled.tip_lamports) - i128::from(pending.expected_tip_lamports),
        );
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
        let settlement_summary = crate::telegram::SettlementSummary {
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
        };
        if reconciled.execution_succeeded {
            // Offloaded off the WS event loop: refresh ATA inventory on the
            // dedicated background worker thread after a successful settlement.
            self.ata_inventory.refresh_after_success();
        }
        Ok(Some(ReconcileCompletion::Reconciled(Box::new(
            ReconciledCompletionPayload {
                reference_key: pending.reference.key(),
                signature: signature.to_string(),
                record,
                settlement_summary,
                priority_fee_lamports: reconciled.priority_fee_lamports,
                compute_unit_limit: reconciled.compute_unit_limit,
                execution_succeeded: reconciled.execution_succeeded,
                fee_deviation,
                tip_deviation,
                rent_deviation,
                base_fee_deviation_lamports,
                priority_fee_deviation_lamports,
                tip_deviation_lamports,
                compute_units_deviation,
                actual_base_fee_lamports: reconciled.base_fee_lamports,
                actual_compute_units_consumed: reconciled.compute_units_consumed,
                actual_cost_units: reconciled.cost_units,
            },
        ))))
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
    use crate::transports::derive_ata;
    use arb_errors::ArbResult;
    use arb_executor::landing::{LandingStatus, SubmissionRef};
    use arb_executor::metrics::Metrics;
    use arb_strategy::costs::WSOL_MINT;
    use arb_types::{FeeComponent, FeeEntry};
    use serde_json::{json, Value};
    use solana_pubkey::Pubkey;
    use std::collections::{HashMap, HashSet};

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

    struct MockReconcileStatusClient {
        status: LandingStatus,
    }

    impl super::ReconciliationStatusClient for MockReconcileStatusClient {
        fn status(&self, _submission: SubmissionRef<'_>) -> ArbResult<LandingStatus> {
            Ok(self.status)
        }

        fn bundle_signatures_batch(
            &self,
            bundle_ids: &[&str],
        ) -> ArbResult<Vec<Option<Vec<String>>>> {
            Ok(vec![None; bundle_ids.len()])
        }
    }

    fn drain_http_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if let Some(headers_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..headers_end]);
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("content-length") {
                            val.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if request.len() >= headers_end + 4 + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    #[test]
    fn background_reconciliation_worker_offloads_finalized_tx_and_syncs_state() {
        use arb_executor::landing::LandingTracker;
        use arb_provider::{PooledRpcTransport, RpcTransportPolicy};
        use arb_state::AccountStore;
        use arb_strategy::risk::{PoolExposureLedger, RiskLedger};
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let ts = arb_types::now_unix_ns().0;
        let journal_path = std::env::temp_dir().join(format!("reconcile-worker-journal-{ts}.json"));
        let journal_wal = std::path::PathBuf::from(format!("{}.wal.jsonl", journal_path.display()));
        let pnl_path = std::env::temp_dir().join(format!("reconcile-worker-pnl-{ts}.json"));
        let pnl_wal = std::path::PathBuf::from(format!("{}.wal.jsonl", pnl_path.display()));

        let wallet = Pubkey::new_unique();
        let loan_mint = WSOL_MINT;
        let loan_ata = derive_ata(&wallet, &loan_mint, &arb_tx::CLASSIC_TOKEN_PROGRAM_ID);
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let sig = "sig-bg-reconcile-1";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock rpc");
        let addr = listener.local_addr().unwrap();
        let rpc_url = format!("http://{addr}");
        let wallet_str = wallet.to_string();
        let loan_ata_str = loan_ata.to_string();
        let loan_mint_str = loan_mint.to_string();

        // Background mock RPC handles getTransaction + 2x getTokenAccountsByOwner (ATA refresh).
        let server_handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = drain_http_request(&mut stream);
                let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: Value = serde_json::from_str(body_str).unwrap();
                let method = parsed["method"].as_str().unwrap_or("");
                let body = if method == "getTransaction" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "slot": 777,
                            "blockTime": 1_700_000_000i64,
                            "meta": {
                                "err": null,
                                "fee": 5_000u64,
                                "preBalances": [100_000u64, 2_039_280u64],
                                "postBalances": [95_000u64, 2_064_280u64],
                                "preTokenBalances": [{
                                    "accountIndex": 1,
                                    "mint": loan_mint_str,
                                    "owner": wallet_str,
                                    "programId": arb_tx::CLASSIC_TOKEN_PROGRAM_ID.to_string(),
                                    "uiTokenAmount": { "amount": "1000000" }
                                }],
                                "postTokenBalances": [{
                                    "accountIndex": 1,
                                    "mint": loan_mint_str,
                                    "owner": wallet_str,
                                    "programId": arb_tx::CLASSIC_TOKEN_PROGRAM_ID.to_string(),
                                    "uiTokenAmount": { "amount": "1025000" }
                                }]
                            },
                            "transaction": {
                                "signatures": [sig],
                                "message": {
                                    "accountKeys": [wallet_str, loan_ata_str],
                                    "transactionConfig": {
                                        "priorityFee": 0,
                                        "computeUnitLimit": 200_000
                                    },
                                    "instructions": []
                                }
                            }
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "context": { "slot": 778 },
                            "value": []
                        }
                    })
                }
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let mut journal =
            crate::submission_journal::SubmissionJournal::open(&journal_path).unwrap();
        let reference = PendingRef::Signature(sig.to_string());
        journal
            .insert(PendingSubmission {
                reference: reference.clone(),
                fee_lamports: 5_000,
                cost_lamports: 5_000,
                expected_net_profit_lamports: Some(20_000),
                submitted_at_ms: 1_000,
                outcome: JournalOutcome::AwaitingFinality,
                lifecycle_stage: LifecycleStage::Inflight,
                blockhash: None,
                transaction_signature: Some(sig.to_string()),
                bundle_id: None,
                bundle_correlation_checked: false,
                wallet: wallet.to_string(),
                loan_ata: loan_ata.to_string(),
                loan_mint: loan_mint.to_string(),
                raw_per_lamport: Some((1, 1)),
                oracle_id: Some("oracle:wsol:1/1".into()),
                oracle_slot: Some(777),
                oracle_timestamp_ms: Some(1_700_000_000_000),
                oracle_source: Some("identity".into()),
                expected_gross_raw: 25_000,
                expected_p_land_bps: 5_000,
                tip_accounts: Vec::new(),
                tip_accounts_captured: true,
                expected_tip_lamports: 0,
                expected_fee_entries: Vec::new(),
                expected_compute_unit_limit: None,
                expected_compute_units_consumed: None,
                reconciled: false,
                realized_pnl_lamports: None,
            })
            .unwrap();
        let journal = Arc::new(Mutex::new(journal));

        let transport = Arc::new(
            PooledRpcTransport::new(vec![rpc_url.clone()], RpcTransportPolicy::default()).unwrap(),
        );
        let ata_inventory = Arc::new(crate::ata_inventory::AtaInventoryManager::new(
            wallet,
            vec![rpc_url],
            Vec::new(),
        ));
        let metrics = Arc::new(Metrics::default());
        let store = Arc::new(AccountStore::new());
        let status_client = Arc::new(MockReconcileStatusClient {
            status: LandingStatus::Landed,
        });

        let handle = super::ReconciliationWorker::spawn(super::ReconciliationWorkerConfig {
            transport,
            status_client,
            submission_journal: Arc::clone(&journal),
            store,
            loops: Arc::from(Vec::new()),
            ata_inventory,
            metrics: Arc::clone(&metrics),
            wallet,
            jito_bundle_enabled: false,
            jito_block_engine_url: String::new(),
            jito_tip_accounts: Vec::new(),
            jito_tip_allowlist: HashSet::new(),
            jito_tip_refresh_secs: 0,
            landing_poll_interval_ms: 0,
            max_landing_polls_per_tick: 8,
        })
        .expect("spawn reconciliation worker");

        let mut pending_exposures = HashMap::new();
        pending_exposures.insert(sig.to_string(), (pool_a, pool_b, 50_000u64));
        let pool_exposure = PoolExposureLedger::new();
        pool_exposure.record(pool_a, 50_000);
        pool_exposure.record(pool_b, 50_000);
        let landing_tracker = LandingTracker::new(2_000, 1);
        let risk_ledger = RiskLedger::new(1_700_000_000_000);
        let mut pnl_ledger = RealizedPnlLedger::open(&pnl_path).unwrap();

        handle.trigger_poll();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_outcome = false;
        let mut saw_reconciled = false;
        while !(saw_outcome && saw_reconciled) && Instant::now() < deadline {
            match handle.completion_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(super::ReconcileCompletion::FinalizedOutcome {
                    fee_lamports,
                    landed,
                    ..
                }) => {
                    landing_tracker.record(fee_lamports, landed);
                    saw_outcome = true;
                }
                Ok(super::ReconcileCompletion::Reconciled(payload)) => {
                    let super::ReconciledCompletionPayload {
                        reference_key,
                        signature,
                        record,
                        ..
                    } = *payload;
                    let inserted = pnl_ledger.insert(record.clone()).unwrap();
                    assert!(inserted);
                    risk_ledger
                        .record_realized_pnl(record.block_time_ms, record.realized_pnl_lamports);
                    if let Some((pa, pb, amt)) = pending_exposures.remove(&signature) {
                        pool_exposure.release(&pa, amt);
                        pool_exposure.release(&pb, amt);
                    }
                    journal
                        .lock()
                        .unwrap()
                        .mark_reconciled(&reference_key, record.realized_pnl_lamports)
                        .unwrap();
                    saw_reconciled = true;
                }
                Ok(_) => {}
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }

        drop(handle);
        server_handle.join().unwrap();

        assert!(saw_outcome, "expected FinalizedOutcome completion");
        assert!(saw_reconciled, "expected Reconciled completion");
        assert_eq!(landing_tracker.stats().samples, 1);
        assert_eq!(landing_tracker.stats().landed, 1);
        assert!(pending_exposures.is_empty());
        assert_eq!(pool_exposure.exposure_raw(&pool_a), 0);
        assert_eq!(pool_exposure.exposure_raw(&pool_b), 0);
        assert_eq!(pnl_ledger.records().len(), 1);
        assert_eq!(pnl_ledger.records()[0].realized_pnl_lamports, 20_000);
        let journal_items = journal.lock().unwrap().pending();
        assert_eq!(journal_items.len(), 1);
        assert!(journal_items[0].reconciled);
        assert_eq!(journal_items[0].realized_pnl_lamports, Some(20_000));

        let _ = std::fs::remove_file(journal_path);
        let _ = std::fs::remove_file(journal_wal);
        let _ = std::fs::remove_file(pnl_path);
        let _ = std::fs::remove_file(pnl_wal);
    }
}
