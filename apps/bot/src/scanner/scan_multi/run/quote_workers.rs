//! Exact-quote worker pool and route-revision freshness tracking.

use std::sync::atomic::{AtomicU64, Ordering};

use super::super::*;
use super::config::configured_quote_queue_capacity;

#[cfg(test)]
pub(super) fn order_candidate_batch_results(
    mut results: Vec<(usize, usize, Value, u64)>,
) -> Vec<(usize, Value, u64)> {
    results.sort_unstable_by_key(|(position, _, _, _)| *position);
    results
        .into_iter()
        .map(|(_, route_index, evaluation, duration_us)| (route_index, evaluation, duration_us))
        .collect()
}

#[derive(Clone)]
pub(super) struct QuoteTask {
    pub(super) route_index: usize,
    pub(super) revision: u64,
    pub(super) candidate: Candidate,
    /// When the task was actually submitted to the worker channel. Set by
    /// the dispatcher immediately before `try_submit`; the worker measures
    /// channel queue-wait as `started_at - submitted_at`, separately from
    /// execution time.
    pub(super) submitted_at: Instant,
    /// Time spent in the priority scheduler before dispatch (route-dirty to
    /// worker-submission latency attributable to scheduling, not execution).
    pub(super) scheduler_wait_us: u64,
}

pub(super) struct QuoteResult {
    pub(super) route_index: usize,
    pub(super) revision: u64,
    pub(super) evaluation: Value,
    pub(super) duration_us: u64,
    /// Worker-measured channel wait: dequeue time minus submission time.
    pub(super) queue_wait_us: u64,
    /// Scheduler wait carried from dispatch (see `QuoteTask`).
    pub(super) scheduler_wait_us: u64,
    /// True when evaluation was rejected before any RPC snapshot fetch
    /// (e.g. store WS-uncertain): excluded from genuine quote-latency
    /// samples and from scheduler AIMD adaptation.
    pub(super) fast_reject: bool,
}

pub(super) enum QuoteSubmitError {
    Full(usize),
    Disconnected(usize),
}

pub(super) struct QuoteWorkerPool {
    pub(super) jobs: crossbeam_channel::Sender<QuoteTask>,
    pub(super) results: crossbeam_channel::Receiver<QuoteResult>,
    pub(super) jobs_started: Arc<AtomicU64>,
    pub(super) jobs_completed: Arc<AtomicU64>,
    /// Tasks cancelled before any RPC work because their route revision
    /// had already moved on when a worker picked them up (Phase C:
    /// obsolete-work cancellation; harvest would have discarded their
    /// results as stale anyway, now without spending snapshot fetches).
    pub(super) stale_cancellations: Arc<AtomicU64>,
    pub(super) active_busy_ns: Arc<AtomicU64>,
    pub(super) worker_count: usize,
    pub(super) started_at: Instant,
    pub(super) _workers: Vec<std::thread::JoinHandle<()>>,
}

/// Pre-execution revision check against the shared revision snapshot the
/// event loop publishes before dispatch. `None` (no snapshot published
/// yet, or route out of range) is treated as current — fail-open here is
/// safe because harvest freshness still discards stale results; this
/// check only saves wasted RPC work.
pub(super) fn task_revision_is_current(
    shared_revisions: &[u64],
    route_index: usize,
    task_revision: u64,
) -> bool {
    shared_revisions
        .get(route_index)
        .is_none_or(|current| *current == task_revision)
}

impl QuoteWorkerPool {
    pub(super) fn try_submit(&self, task: QuoteTask) -> Result<(), QuoteSubmitError> {
        let route_index = task.route_index;
        self.jobs.try_send(task).map_err(|error| match error {
            crossbeam_channel::TrySendError::Full(_) => QuoteSubmitError::Full(route_index),
            crossbeam_channel::TrySendError::Disconnected(_) => {
                QuoteSubmitError::Disconnected(route_index)
            }
        })
    }

    pub(super) fn try_result(&self) -> Result<QuoteResult, crossbeam_channel::TryRecvError> {
        self.results.try_recv()
    }

    pub(super) fn queued_jobs(&self) -> usize {
        self.jobs.len()
    }

    pub(super) fn queued_results(&self) -> usize {
        self.results.len()
    }

    pub(super) fn jobs_started(&self) -> u64 {
        self.jobs_started.load(Ordering::Relaxed)
    }

    pub(super) fn jobs_completed(&self) -> u64 {
        self.jobs_completed.load(Ordering::Relaxed)
    }

    pub(super) fn stale_cancellations(&self) -> u64 {
        self.stale_cancellations.load(Ordering::Relaxed)
    }

    /// Integer worker utilization in permille (`0..=1000`, e.g. `425` = 42.5%)
    /// computed as `busy_ns * 1000 / (worker_count * wall_ns)` using u128
    /// checked integer math (zero f32/f64).
    pub(super) fn worker_utilization_permille(&self) -> u64 {
        let wall_ns = self.started_at.elapsed().as_nanos();
        let capacity_ns =
            wall_ns.saturating_mul(u128::try_from(self.worker_count.max(1)).unwrap_or(1));
        if capacity_ns == 0 {
            return 0;
        }
        let busy_ns = u128::from(self.active_busy_ns.load(Ordering::Relaxed));
        u64::try_from(busy_ns.saturating_mul(1_000) / capacity_ns)
            .unwrap_or(1_000)
            .min(1_000)
    }

    pub(super) fn worker_busy_ms(&self) -> u64 {
        self.active_busy_ns.load(Ordering::Relaxed) / 1_000_000
    }
}

/// Long-lived bounded workers keep HTTP and optimizer work off the WS event
/// loop. Workers receive owned candidates and never mutate scanner state.
#[allow(clippy::too_many_arguments)] // pre-existing worker bootstrap; context-object refactor tracked separately
pub(super) fn start_quote_workers(
    worker_count: usize,
    rpc_urls: Vec<String>,
    dex_router: Arc<MultiDexRouter>,
    flash_source: Arc<KaminoKlendAdapter>,
    max_price_impact_limit_bps: u32,
    max_staleness_slots: u64,
    account_store: Arc<AccountStore>,
    observed_ws_account_keys: Arc<RwLock<HashSet<Pubkey>>>,
    shared_route_revisions: Arc<RwLock<Vec<u64>>>,
) -> Result<QuoteWorkerPool, Box<dyn Error>> {
    let worker_count = worker_count.clamp(1, 8);
    let (job_sender, job_receiver) =
        crossbeam_channel::bounded::<QuoteTask>(configured_quote_queue_capacity());
    // Bounded results: a backed-up event loop must exert backpressure on
    // workers instead of accumulating unbounded completed evaluations.
    // Workers block on send; the event loop drains results every turn, and
    // a dropped receiver (shutdown) makes send fail so workers exit.
    let (result_sender, result_receiver) =
        crossbeam_channel::bounded::<QuoteResult>(configured_quote_queue_capacity());
    let jobs_started = Arc::new(AtomicU64::new(0));
    let jobs_completed = Arc::new(AtomicU64::new(0));
    let stale_cancellations = Arc::new(AtomicU64::new(0));
    let active_busy_ns = Arc::new(AtomicU64::new(0));
    let pool_started_at = Instant::now();
    let mut workers = Vec::with_capacity(worker_count);

    for worker_index in 0..worker_count {
        let jobs = job_receiver.clone();
        let results = result_sender.clone();
        let rpc_urls = rpc_urls.clone();
        let dex_router = Arc::clone(&dex_router);
        let flash_source = Arc::clone(&flash_source);
        let account_store = Arc::clone(&account_store);
        let observed_ws_account_keys = Arc::clone(&observed_ws_account_keys);
        let shared_route_revisions = Arc::clone(&shared_route_revisions);
        let jobs_started = Arc::clone(&jobs_started);
        let jobs_completed = Arc::clone(&jobs_completed);
        let _stale_cancellations = Arc::clone(&stale_cancellations);
        let active_busy_ns = Arc::clone(&active_busy_ns);
        let worker = std::thread::Builder::new()
            .name(format!("solana-hft-quote-{worker_index}"))
            .spawn(move || {
                while let Ok(task) = jobs.recv() {
                    jobs_started.fetch_add(1, Ordering::Relaxed);
                    let started_at = Instant::now();
                    let queue_wait_us = u64::try_from(
                        started_at
                            .saturating_duration_since(task.submitted_at)
                            .as_micros(),
                    )
                    .unwrap_or(u64::MAX);
                    let scheduler_wait_us = task.scheduler_wait_us;
                    // Phase C obsolete-work cancellation: if the route
                    // revision moved on while this task waited in channel
                    // queues, skip the snapshot fetch entirely. Harvest
                    // freshness would discard the result as stale anyway;
                    // cancelling here saves the RPC seconds. Synthesized
                    // as a fast-reject so it never pollutes genuine
                    // latency samples or AIMD.
                    // Phase 8: Do NOT cancel queued tasks purely because the live
                    // mutable route revision advanced before capture. The worker
                    // will capture a fresh immutable snapshot and certify it.
                    let _revision_advanced_before_capture = {
                        let shared = shared_route_revisions
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        !task_revision_is_current(&shared, task.route_index, task.revision)
                    };
                    if _revision_advanced_before_capture {
                        super::super::immutable_snapshot::global_phase8_metrics()
                            .record_revision_advanced_after_capture();
                    }
                    let evaluation = {
                    // A panic inside one evaluation must not kill the worker
                    // thread and strand its route in-flight forever: recover
                    // and synthesize a rejection the harvest loop classifies.
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || {
                            evaluate_candidate(
                                &rpc_urls,
                                &task.candidate,
                                dex_router.as_ref(),
                                flash_source.as_ref(),
                                max_price_impact_limit_bps,
                                max_staleness_slots,
                                account_store.as_ref(),
                                observed_ws_account_keys.as_ref(),
                            )
                        },
                    )) {
                        Ok(Ok(value)) => value,
                        Ok(Err(error)) => {
                            let reason = error.to_string();
                            // The WS-uncertain gate in the snapshot layer
                            // rejects before any provider RPC call; flag it
                            // so latency accounting never mixes these
                            // microsecond fast-rejects with genuine quotes.
                            let fast_reject = reason.contains("live account state is uncertain");
                            let rejection_code = arb_errors::classify_rejection_text(&reason).code;
                            serde_json::json!({
                                "status": "quote_rejected",
                                "rejection_code": rejection_code,
                                "fast_reject": fast_reject,
                                "loan_mint": task.candidate.loan_mint,
                                "pool_a": task.candidate.pool_a,
                                "pool_b": task.candidate.pool_b,
                                "reason": reason
                            })
                        }
                        Err(_) => serde_json::json!({
                            "status": "quote_rejected",
                            "rejection_code": "worker_panic",
                            "loan_mint": task.candidate.loan_mint,
                            "pool_a": task.candidate.pool_a,
                            "pool_b": task.candidate.pool_b,
                            "reason": "quote worker panicked; recovered without losing the route"
                        }),
                    }
                    };
                    let elapsed = started_at.elapsed();
                    let duration_us =
                        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                    let elapsed_ns =
                        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
                    active_busy_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
                    jobs_completed.fetch_add(1, Ordering::Relaxed);
                    let fast_reject = evaluation
                        .get("fast_reject")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if results
                        .send(QuoteResult {
                            route_index: task.route_index,
                            revision: task.revision,
                            evaluation,
                            duration_us,
                            queue_wait_us,
                            scheduler_wait_us,
                            fast_reject,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        workers.push(worker);
    }
    drop(job_receiver);
    drop(result_sender);

    Ok(QuoteWorkerPool {
        jobs: job_sender,
        results: result_receiver,
        jobs_started,
        jobs_completed,
        stale_cancellations,
        active_busy_ns,
        worker_count,
        started_at: pool_started_at,
        _workers: workers,
    })
}

pub(super) fn bump_route_revisions<I>(routes: I, revisions: &mut [u64])
where
    I: IntoIterator<Item = usize>,
{
    for route in routes {
        if let Some(revision) = revisions.get_mut(route) {
            *revision = revision.saturating_add(1);
        }
    }
}

/// A WebSocket update invalidates the prior exact quote immediately. Retain
/// only a compact summary for diagnostics; the old net PnL must never remain
/// eligible for positive-route counts or downstream decisions.
pub(super) fn invalidate_route_evaluations<I>(
    evaluations: &mut [Value],
    routes: I,
    reason: &'static str,
) where
    I: IntoIterator<Item = usize>,
{
    for route_index in routes {
        let Some(evaluation) = evaluations.get_mut(route_index) else {
            continue;
        };
        if evaluation.get("status").and_then(Value::as_str) == Some("awaiting_exact_quote") {
            continue;
        }

        let previous = serde_json::json!({
            "status": evaluation.get("status").cloned().unwrap_or(Value::Null),
            "profitability_classification": evaluation.get("profitability_classification").cloned().unwrap_or(Value::Null),
            "rejection_code": evaluation.get("rejection_code").cloned().unwrap_or(Value::Null),
            "reason": evaluation.get("reason").cloned().unwrap_or(Value::Null),
            "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
            "gross_profit_in_loan_mint_raw": evaluation.get("gross_profit_in_loan_mint_raw").cloned().unwrap_or(Value::Null),
            "costs_complete": evaluation.get("costs_complete").cloned().unwrap_or(Value::Null),
            "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
            "quote_slot": evaluation.get("quote_slot").cloned().unwrap_or(Value::Null),
            "all_quote_accounts_same_slot": evaluation.get("all_quote_accounts_same_slot").cloned().unwrap_or(Value::Null),
            "route_dexes": evaluation.get("route_dexes").cloned().unwrap_or(Value::Null),
            "timestamp_unix_ns": evaluation.get("timestamp_unix_ns").cloned().unwrap_or(Value::Null)
        });
        *evaluation = serde_json::json!({
            "status": "awaiting_exact_quote",
            "reason": reason,
            "stale_previous_quote": previous
        });
    }
}

pub(super) fn has_atomic_snapshot_check(evaluation: &Value) -> bool {
    evaluation
        .get("all_quote_accounts_same_slot")
        .and_then(Value::as_bool)
        == Some(true)
}

pub(super) fn has_atomic_exact_quote(evaluation: &Value) -> bool {
    has_atomic_snapshot_check(evaluation)
        && evaluation
            .get("exact_quote_attempted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

pub(super) fn route_quote_covers_update(evaluation: &Value, update_slot: u64) -> bool {
    // An update slot of 0 means "no dependency update was ever observed for
    // this route" (unknown), not "covered at the genesis slot". Treating
    // unknown as covered would preserve a possibly stale coherent quote at
    // watch cutoff instead of queueing the fail-closed HTTP final pass.
    if update_slot == 0 {
        return false;
    }
    evaluation
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status != "awaiting_exact_quote")
        && evaluation
            .get("all_quote_accounts_same_slot")
            .and_then(Value::as_bool)
            == Some(true)
        && evaluation
            .get("quote_slot")
            .and_then(Value::as_u64)
            .is_some_and(|quote_slot| quote_slot > update_slot)
}

/// Invalidate only routes whose saved quote is not already newer than this
/// update. A newer coherent quote already contains the account state and must
/// not be thrown away merely because a delayed WS notification arrived.
pub(super) fn invalidate_route_evaluations_for_update<I>(
    evaluations: &mut [Value],
    routes: I,
    update_slot: u64,
    reason: &'static str,
) -> Vec<usize>
where
    I: IntoIterator<Item = usize>,
{
    let mut needs_refresh = Vec::new();
    for route_index in routes {
        let Some(evaluation) = evaluations.get_mut(route_index) else {
            continue;
        };
        if route_quote_covers_update(evaluation, update_slot) {
            continue;
        }

        if evaluation.get("status").and_then(Value::as_str) != Some("awaiting_exact_quote") {
            let previous = serde_json::json!({
                "status": evaluation.get("status").cloned().unwrap_or(Value::Null),
                "profitability_classification": evaluation.get("profitability_classification").cloned().unwrap_or(Value::Null),
                "rejection_code": evaluation.get("rejection_code").cloned().unwrap_or(Value::Null),
                "reason": evaluation.get("reason").cloned().unwrap_or(Value::Null),
                "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
                "gross_profit_in_loan_mint_raw": evaluation.get("gross_profit_in_loan_mint_raw").cloned().unwrap_or(Value::Null),
                "costs_complete": evaluation.get("costs_complete").cloned().unwrap_or(Value::Null),
                "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
                "quote_slot": evaluation.get("quote_slot").cloned().unwrap_or(Value::Null),
                "all_quote_accounts_same_slot": evaluation.get("all_quote_accounts_same_slot").cloned().unwrap_or(Value::Null),
                "route_dexes": evaluation.get("route_dexes").cloned().unwrap_or(Value::Null),
                "timestamp_unix_ns": evaluation.get("timestamp_unix_ns").cloned().unwrap_or(Value::Null)
            });
            *evaluation = serde_json::json!({
                "status": "awaiting_exact_quote",
                "reason": reason,
                "stale_previous_quote": previous
            });
        }
        needs_refresh.push(route_index);
    }
    needs_refresh
}

pub(super) fn quote_result_is_current(
    route_revisions: &[u64],
    route_index: usize,
    result_revision: u64,
) -> bool {
    route_revisions.get(route_index).copied() == Some(result_revision)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuoteResultFreshness {
    CurrentRevision,
    NewerCoherentSnapshot,
    /// Phase 8: a certified immutable snapshot remains valid for Exact Quote
    /// even if the live mutable WS store revision advanced after capture.
    CertifiedImmutableSnapshot,
}

/// Accept a changed-revision quote if it is a certified immutable snapshot
/// (Phase 8: live revision advancement after capture does NOT invalidate it)
/// or if it uses one coherent HTTP snapshot strictly newer than every
/// WebSocket update observed for that route.
pub(super) fn quote_result_freshness_with_certification(
    route_revisions: &[u64],
    latest_update_slots: &[u64],
    route_index: usize,
    result_revision: u64,
    result_quote_slot: Option<u64>,
    all_quote_accounts_same_slot: Option<bool>,
    snapshot_certified: bool,
) -> Option<QuoteResultFreshness> {
    if quote_result_is_current(route_revisions, route_index, result_revision) {
        return Some(QuoteResultFreshness::CurrentRevision);
    }

    // RC-04: a certified snapshot is coherent at its own slot, but must not
    // be accepted once a strictly newer live update for this route is known.
    // Require a known quote slot >= the latest observed update slot; a
    // missing slot or an older quote falls through to the rejection below.
    if snapshot_certified && all_quote_accounts_same_slot == Some(true) {
        if let (Some(quote_slot), Some(latest)) = (
            result_quote_slot,
            latest_update_slots.get(route_index).copied(),
        ) {
            if quote_slot >= latest {
                return Some(QuoteResultFreshness::CertifiedImmutableSnapshot);
            }
        }
    }

    let latest_update_slot = latest_update_slots.get(route_index).copied()?;
    let quote_slot = result_quote_slot?;
    if all_quote_accounts_same_slot == Some(true) && quote_slot > latest_update_slot {
        Some(QuoteResultFreshness::NewerCoherentSnapshot)
    } else {
        None
    }
}

/// Legacy wrapper preserving existing test call sites.
#[allow(dead_code)]
pub(super) fn quote_result_freshness(
    route_revisions: &[u64],
    latest_update_slots: &[u64],
    route_index: usize,
    result_revision: u64,
    result_quote_slot: Option<u64>,
    all_quote_accounts_same_slot: Option<bool>,
) -> Option<QuoteResultFreshness> {
    quote_result_freshness_with_certification(
        route_revisions,
        latest_update_slots,
        route_index,
        result_revision,
        result_quote_slot,
        all_quote_accounts_same_slot,
        false,
    )
}

pub(super) fn record_route_update_slots<I>(
    routes: I,
    update_slot: u64,
    latest_update_slots: &mut [u64],
) where
    I: IntoIterator<Item = usize>,
{
    if update_slot == 0 {
        return;
    }
    for route in routes {
        if let Some(slot) = latest_update_slots.get_mut(route) {
            *slot = (*slot).max(update_slot);
        }
    }
}

pub(super) fn queue_post_deadline_retry(
    route_index: usize,
    attempted: &mut HashSet<usize>,
    retry_queue: &mut BTreeSet<usize>,
) -> bool {
    if attempted.insert(route_index) {
        retry_queue.insert(route_index);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_precheck_cancels_only_moved_on_tasks() {
        let shared = vec![3u64, 7, 0];
        assert!(task_revision_is_current(&shared, 0, 3));
        assert!(!task_revision_is_current(&shared, 0, 2));
        assert!(!task_revision_is_current(&shared, 1, 6));
        // Out-of-range / unpublished snapshot: treated current (harvest
        // freshness remains the correctness gate).
        assert!(task_revision_is_current(&shared, 99, 1));
        assert!(task_revision_is_current(&[], 0, 0));
    }

    #[test]
    fn phase8_certified_immutable_snapshot_survives_live_revision_advance() {
        let revisions = vec![5u64, 10u64];
        let latest_update_slots = vec![100u64, 100u64];

        // Uncertified result with stale revision and same-or-lower slot is rejected.
        assert_eq!(
            quote_result_freshness_with_certification(
                &revisions,
                &latest_update_slots,
                0,
                3, // revision advanced from 3 -> 5
                Some(100),
                Some(true),
                false,
            ),
            None
        );

        // Certified immutable snapshot with coherent accounts IS ACCEPTED even when
        // live revision advanced after capture (3 -> 5) and slot == latest_update_slot!
        assert_eq!(
            quote_result_freshness_with_certification(
                &revisions,
                &latest_update_slots,
                0,
                3,
                Some(100),
                Some(true),
                true,
            ),
            Some(QuoteResultFreshness::CertifiedImmutableSnapshot)
        );

        // RC-04 regression: certified snapshot strictly older than the latest
        // live update (99 < 100) must NOT be accepted as current.
        assert_eq!(
            quote_result_freshness_with_certification(
                &revisions,
                &latest_update_slots,
                0,
                3,
                Some(99),
                Some(true),
                true,
            ),
            None
        );
        // RC-04 regression: certified snapshot with no known quote slot fails closed.
        assert_eq!(
            quote_result_freshness_with_certification(
                &revisions,
                &latest_update_slots,
                0,
                3,
                None,
                Some(true),
                true,
            ),
            None
        );

        // Certified snapshot with incoherent accounts (all_same_slot=false) is STILL rejected!
        assert_eq!(
            quote_result_freshness_with_certification(
                &revisions,
                &latest_update_slots,
                0,
                3,
                Some(100),
                Some(false),
                true,
            ),
            None
        );
    }
}
