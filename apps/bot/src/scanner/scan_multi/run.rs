fn route_rejection_reason(evaluation: &Value) -> Option<String> {
    let status = evaluation.get("status").and_then(Value::as_str)?;
    if status == "awaiting_exact_quote" || status.starts_with("positive_") {
        return None;
    }
    evaluation
        .get("rejection_reason")
        .or_else(|| evaluation.get("reason"))
        .or_else(|| {
            evaluation
                .get("simulation")
                .and_then(|simulation| simulation.get("reason"))
        })
        .and_then(Value::as_str)
        .map(super::evaluation::safe_route_reason)
        .filter(|reason| !reason.trim().is_empty())
}

fn targeted_mainnet_inventory_mode(
    cluster: &str,
    configured: Option<&str>,
) -> Result<bool, String> {
    match configured
        .unwrap_or("full")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "full" | "onchain" => Ok(false),
        "targeted" if cluster == "mainnet-beta" => Ok(true),
        "targeted" => Err("SCAN_INVENTORY_MODE=targeted is supported only on mainnet-beta".into()),
        other => Err(format!(
            "unsupported SCAN_INVENTORY_MODE={other}; use full or targeted"
        )),
    }
}

fn positive_cost_coverage_counts(evaluations: &[Value]) -> (usize, usize) {
    let mut fully_costed = 0usize;
    let mut incomplete_costs = 0usize;
    for evaluation in evaluations {
        let status = evaluation
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("missing_status");
        if !status.starts_with("positive_") {
            continue;
        }
        if evaluation.get("costs_complete").and_then(Value::as_bool) == Some(true) {
            fully_costed = fully_costed.saturating_add(1);
        } else {
            incomplete_costs = incomplete_costs.saturating_add(1);
        }
    }
    (fully_costed, incomplete_costs)
}

use super::*;
use arb_errors::ArbResult;
use providers::{documented_quota, endpoint_weights, WeightedRotation};
use std::sync::atomic::{AtomicU64, Ordering};

/// One WebSocket shard connects to its quota-assigned primary endpoint and
/// keeps the remaining configured endpoints as failovers. Without weights,
/// every shard connects to the first URL and one provider absorbs the whole
/// subscription set (breaking concurrent-connection caps, e.g. Helius free
/// tier = 5 connections).
pub(super) fn discovery_funnel_counts(
    status_counts: &std::collections::BTreeMap<String, usize>,
    discovered_candidates: usize,
    schedulable_routes: usize,
    in_flight_routes: usize,
    fully_costed_candidates: usize,
    positive_candidate_evaluations: usize,
) -> Value {
    let count = |status: &str| status_counts.get(status).copied().unwrap_or(0);
    let below_floor = count("positive_candidate_below_minimum_net_profit_floor");
    let requires_simulation = count("positive_candidate_requires_simulation")
        + count("positive_candidate_bounded_exact_search_not_global_proof");
    let simulation_passed = count("positive_candidate_simulation_passed");
    let simulation_failed = count("positive_candidate_simulation_failed");
    let quote_rejected = count("quote_rejected");
    let awaiting_quote = count("awaiting_exact_quote");
    let status_total = status_counts.values().copied().sum::<usize>();
    let evaluated = status_total.saturating_sub(awaiting_quote);
    let quote_completed = evaluated.saturating_sub(quote_rejected);
    let rejected = quote_rejected
        + count("no_positive_size_after_modeled_costs")
        + count("price_impact_rejected")
        + count("price_impact_unknown");
    // Routes still awaiting an exact quote are queued. Routes held by live
    // workers are reported through the in_flight count instead.
    let queued = awaiting_quote.saturating_sub(in_flight_routes);
    let accounted = evaluated
        .saturating_add(queued)
        .saturating_add(in_flight_routes);
    let deferred = schedulable_routes.saturating_sub(accounted);

    serde_json::json!({
        "awaiting_exact_quote": awaiting_quote,
        "quote_rejected": quote_rejected,
        "no_positive_size_after_modeled_costs": count("no_positive_size_after_modeled_costs"),
        "positive_below_minimum_net_profit_floor": below_floor,
        "positive_requires_simulation": requires_simulation,
        "positive_simulation_passed": simulation_passed,
        "positive_simulation_failed": simulation_failed,
        "positive_estimate_costs_incomplete": count("positive_estimate_costs_incomplete"),
        "price_impact_rejected": count("price_impact_rejected"),
        "price_impact_unknown": count("price_impact_unknown"),
        "discovered": discovered_candidates,
        "schedulable": schedulable_routes,
        // Hydration has no dedicated counter in this report.
        "hydrated": null,
        "queued": queued,
        "in_flight": in_flight_routes,
        "evaluated": evaluated,
        "quoted": quote_completed,
        "cost_complete": fully_costed_candidates,
        "positive": positive_candidate_evaluations,
        "rejected": rejected,
        "deferred": deferred,
    })
}

/// Temporary quarantine duration for pools whose active bin/tick window has
/// no initialized liquidity, preventing repeated wasted discovery and quote
/// cycles while still allowing automatic re-evaluation once liquidity returns.
const DEAD_POOL_TTL: Duration = Duration::from_secs(600);

pub(super) fn is_dead_pool_rejection_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_bin_array_coverage" | "no_initialized_tick_in_range"
    )
}

pub(super) fn dead_pool_pubkey_from_reason(reason: &str, candidate: &Candidate) -> Option<Pubkey> {
    let lower = reason.to_ascii_lowercase();
    if !(lower.contains("no bin array with liquidity") || lower.contains("no initialized tick")) {
        return None;
    }
    for hop in &candidate.route_hops {
        if reason.contains(&hop.pool.to_string()) {
            return Some(hop.pool);
        }
    }
    if reason.contains(&candidate.pool_a.to_string()) {
        return Some(candidate.pool_a);
    }
    if reason.contains(&candidate.pool_b.to_string()) {
        return Some(candidate.pool_b);
    }
    None
}

pub(super) fn candidate_has_active_dead_pool(
    candidate: &Candidate,
    dead_pools: &mut HashMap<Pubkey, Instant>,
    now: Instant,
) -> bool {
    dead_pools.retain(|_, expires_at| *expires_at > now);
    candidate
        .route_hops
        .iter()
        .any(|hop| dead_pools.contains_key(&hop.pool))
        || dead_pools.contains_key(&candidate.pool_a)
        || dead_pools.contains_key(&candidate.pool_b)
}

/// Prefer the stable rejection code emitted with quote-rejected evaluations.
/// Fall back to a short label extracted from the verbose reason.
fn quote_rejection_reason_label(evaluation: &Value) -> String {
    evaluation
        .get("rejection_code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty() && *code != "unclassified")
        .map(str::to_owned)
        .or_else(|| {
            evaluation
                .get("reason")
                .and_then(Value::as_str)
                .and_then(stable_rejection_label)
        })
        .unwrap_or_else(|| "unclassified".to_string())
}

/// Reduce a verbose reason to a short stable label: the segment before the
/// first ':' is kept, restricted to alphanumerics, '_', '-' and spaces, and
/// capped at 48 characters.
fn stable_rejection_label(reason: &str) -> Option<String> {
    let label = reason
        .split(':')
        .next()
        .unwrap_or("unknown")
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric()
                || *character == '_'
                || *character == '-'
                || *character == ' '
        })
        .take(48)
        .collect::<String>()
        .trim()
        .to_string();
    if label.is_empty() {
        None
    } else {
        Some(label)
    }
}
fn connect_ws_shard(
    ws_urls: &[String],
    weighted: bool,
    rotation: &mut WeightedRotation,
) -> ArbResult<SolanaWebSocketProvider> {
    let endpoints = if !weighted || ws_urls.len() <= 1 {
        ws_urls.to_vec()
    } else {
        let primary = rotation.next();
        let mut endpoints = Vec::with_capacity(ws_urls.len());
        endpoints.push(ws_urls[primary].clone());
        for (index, url) in ws_urls.iter().enumerate() {
            if index != primary {
                endpoints.push(url.clone());
            }
        }
        endpoints
    };
    SolanaWebSocketProvider::connect(endpoints)
}

const DEFAULT_WS_INITIAL_CONFIRM_WAIT_MS: u64 = 15_000;
const MAX_WS_INITIAL_CONFIRM_WAIT_MS: u64 = 60_000;
const WS_INITIAL_CONFIRM_POLL_INTERVAL: Duration = Duration::from_millis(200);

fn parse_ws_initial_confirm_wait_ms(raw: Option<&str>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .map(|ms| ms.min(MAX_WS_INITIAL_CONFIRM_WAIT_MS))
        .unwrap_or(DEFAULT_WS_INITIAL_CONFIRM_WAIT_MS)
}

pub(super) fn wait_for_ws_shard_confirmations<F>(
    expected_shards: usize,
    timeout: Duration,
    poll_interval: Duration,
    mut all_confirmed: F,
) -> bool
where
    F: FnMut() -> bool,
{
    if expected_shards == 0 || all_confirmed() {
        return true;
    }
    if timeout.is_zero() {
        return false;
    }
    let deadline = Instant::now() + timeout;
    let step = if poll_interval.is_zero() {
        Duration::from_millis(1)
    } else {
        poll_interval
    };
    loop {
        let now = Instant::now();
        if now >= deadline {
            return all_confirmed();
        }
        std::thread::sleep(step.min(deadline.saturating_duration_since(now)));
        if all_confirmed() {
            return true;
        }
    }
}

pub(super) fn confirmed_ws_keys_for_shards(
    shard_keys: &[Vec<Pubkey>],
    shard_confirmed: &[bool],
) -> HashSet<Pubkey> {
    let mut confirmed = HashSet::new();
    for (keys, is_confirmed) in shard_keys.iter().zip(shard_confirmed.iter().copied()) {
        if is_confirmed {
            confirmed.extend(keys.iter().copied());
        }
    }
    confirmed
}

fn confirmed_ws_subscription_keys(
    account_keys: &[Pubkey],
    shard_confirmation: &[(bool, usize)],
) -> HashSet<Pubkey> {
    let mut confirmed = HashSet::new();
    let mut offset = 0usize;
    for (is_confirmed, shard_size) in shard_confirmation {
        if *is_confirmed {
            confirmed.extend(account_keys.iter().skip(offset).take(*shard_size).copied());
        }
        offset = offset.saturating_add(*shard_size);
    }
    debug_assert_eq!(offset, account_keys.len());
    confirmed
}

fn confirmed_pool_universe_watch_key_count(
    pool_universe_watch_keys: &HashSet<Pubkey>,
    healthy_subscribed_keys: &HashSet<Pubkey>,
) -> usize {
    pool_universe_watch_keys
        .intersection(healthy_subscribed_keys)
        .count()
}

fn route_monitor_dependencies_accepted(
    required_keys: &HashSet<Pubkey>,
    accepted_keys: &HashSet<Pubkey>,
) -> bool {
    !required_keys.is_empty() && required_keys.iter().all(|key| accepted_keys.contains(key))
}

fn configured_ws_subscription_limit(
    configured: Option<&str>,
) -> Result<usize, std::num::ParseIntError> {
    configured
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().parse::<usize>())
        .transpose()
        .map(|value| value.unwrap_or(0))
}

const DEFAULT_SCAN_WS_MAX_CONNECTIONS: usize = 32;
const MAX_SCAN_WS_MAX_CONNECTIONS: usize = 128;

fn configured_ws_connection_limit(configured: Option<&str>) -> Result<usize, String> {
    let parsed = match configured.filter(|value| !value.trim().is_empty()) {
        Some(value) => value
            .trim()
            .parse::<usize>()
            .map_err(|_| "SCAN_WS_MAX_CONNECTIONS must be an integer".to_string())?,
        None => DEFAULT_SCAN_WS_MAX_CONNECTIONS,
    };
    if !(1..=MAX_SCAN_WS_MAX_CONNECTIONS).contains(&parsed) {
        return Err(format!(
            "SCAN_WS_MAX_CONNECTIONS must be in 1..={MAX_SCAN_WS_MAX_CONNECTIONS}"
        ));
    }
    Ok(parsed)
}

fn ws_connection_capacity_available(current_connections: usize, max_connections: usize) -> bool {
    current_connections < max_connections
}

fn configured_ws_account_budget(
    configured: Option<&str>,
    shard_size: usize,
    max_connections: usize,
) -> usize {
    let requested = configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(320);
    requested.min(max_connections.saturating_mul(shard_size))
}

fn ws_feed_set_is_healthy(feed_count: usize, all_feeds_healthy: bool) -> bool {
    // Iterator::all returns true for an empty iterator. An empty feed set is
    // degraded, never healthy; otherwise a failed WS setup can be mistaken for
    // a live feed and route refreshes silently stop.
    feed_count > 0 && all_feeds_healthy
}

fn feed_set_ready_for_quote_drain(
    feed_count: usize,
    all_feeds_healthy: bool,
    all_subscriptions_confirmed: bool,
) -> bool {
    ws_feed_set_is_healthy(feed_count, all_feeds_healthy) && all_subscriptions_confirmed
}

fn should_recover_account_store(
    watch_expired: bool,
    all_feeds_healthy: bool,
    feed_healthy: bool,
    store_uncertain: bool,
) -> bool {
    (all_feeds_healthy && (!feed_healthy || store_uncertain)) || (watch_expired && store_uncertain)
}

fn final_drain_timeout_seconds_from_value(configured: Option<&str>) -> u64 {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(300)
        .clamp(30, 1_800)
}

fn configured_final_drain_timeout_seconds() -> u64 {
    final_drain_timeout_seconds_from_value(
        std::env::var("SCAN_FINAL_DRAIN_TIMEOUT_SECONDS")
            .ok()
            .as_deref(),
    )
}

fn configured_parallel_reeval_workers(configured: Option<&str>) -> usize {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8)
}

/// Bounded quote-job queue capacity. The previous `workers * 2` cap (4 jobs
/// at 2 workers) starved the pool: each exact quote takes seconds of RPC
/// I/O, so a 4-deep queue kept routes dirty again and capped the
/// whole scanner at a handful of jobs per watch window. The queue is
/// deliberately much deeper than the worker count so submission never
/// blocks on RPC latency; backpressure still applies at this bound.
fn quote_queue_capacity_from_value(configured: Option<&str>) -> usize {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(128)
        .clamp(8, 4096)
}

fn configured_quote_queue_capacity() -> usize {
    quote_queue_capacity_from_value(std::env::var("SCAN_QUOTE_QUEUE_CAPACITY").ok().as_deref())
}

#[cfg(test)]
fn order_candidate_batch_results(
    mut results: Vec<(usize, usize, Value, u64)>,
) -> Vec<(usize, Value, u64)> {
    results.sort_unstable_by_key(|(position, _, _, _)| *position);
    results
        .into_iter()
        .map(|(_, route_index, evaluation, duration_us)| (route_index, evaluation, duration_us))
        .collect()
}

#[derive(Clone)]
struct QuoteTask {
    route_index: usize,
    revision: u64,
    candidate: Candidate,
}

struct QuoteResult {
    route_index: usize,
    revision: u64,
    evaluation: Value,
    duration_us: u64,
}

enum QuoteSubmitError {
    Full(usize),
    Disconnected(usize),
}

struct QuoteWorkerPool {
    jobs: crossbeam_channel::Sender<QuoteTask>,
    results: crossbeam_channel::Receiver<QuoteResult>,
    jobs_started: Arc<AtomicU64>,
    jobs_completed: Arc<AtomicU64>,
    _workers: Vec<std::thread::JoinHandle<()>>,
}

impl QuoteWorkerPool {
    fn try_submit(&self, task: QuoteTask) -> Result<(), QuoteSubmitError> {
        let route_index = task.route_index;
        self.jobs.try_send(task).map_err(|error| match error {
            crossbeam_channel::TrySendError::Full(_) => QuoteSubmitError::Full(route_index),
            crossbeam_channel::TrySendError::Disconnected(_) => {
                QuoteSubmitError::Disconnected(route_index)
            }
        })
    }

    fn try_result(&self) -> Result<QuoteResult, crossbeam_channel::TryRecvError> {
        self.results.try_recv()
    }

    fn queued_jobs(&self) -> usize {
        self.jobs.len()
    }

    fn queued_results(&self) -> usize {
        self.results.len()
    }

    fn jobs_started(&self) -> u64 {
        self.jobs_started.load(Ordering::Relaxed)
    }

    fn jobs_completed(&self) -> u64 {
        self.jobs_completed.load(Ordering::Relaxed)
    }
}

/// Long-lived bounded workers keep HTTP and optimizer work off the WS event
/// loop. Workers receive owned candidates and never mutate scanner state.
#[allow(clippy::too_many_arguments)] // pre-existing worker bootstrap; context-object refactor tracked separately
fn start_quote_workers(
    worker_count: usize,
    rpc_urls: Vec<String>,
    dex_router: Arc<MultiDexRouter>,
    flash_source: Arc<KaminoKlendAdapter>,
    max_price_impact_limit_bps: u32,
    max_staleness_slots: u64,
    account_store: Arc<AccountStore>,
    observed_ws_account_keys: Arc<RwLock<HashSet<Pubkey>>>,
) -> Result<QuoteWorkerPool, Box<dyn Error>> {
    let worker_count = worker_count.clamp(1, 8);
    let (job_sender, job_receiver) =
        crossbeam_channel::bounded::<QuoteTask>(configured_quote_queue_capacity());
    let (result_sender, result_receiver) = crossbeam_channel::unbounded::<QuoteResult>();
    let jobs_started = Arc::new(AtomicU64::new(0));
    let jobs_completed = Arc::new(AtomicU64::new(0));
    let mut workers = Vec::with_capacity(worker_count);

    for worker_index in 0..worker_count {
        let jobs = job_receiver.clone();
        let results = result_sender.clone();
        let rpc_urls = rpc_urls.clone();
        let dex_router = Arc::clone(&dex_router);
        let flash_source = Arc::clone(&flash_source);
        let account_store = Arc::clone(&account_store);
        let observed_ws_account_keys = Arc::clone(&observed_ws_account_keys);
        let jobs_started = Arc::clone(&jobs_started);
        let jobs_completed = Arc::clone(&jobs_completed);
        let worker = std::thread::Builder::new()
            .name(format!("solana-hft-quote-{worker_index}"))
            .spawn(move || {
                while let Ok(task) = jobs.recv() {
                    jobs_started.fetch_add(1, Ordering::Relaxed);
                    let started_at = Instant::now();
                    let evaluation = evaluate_candidate(
                        &rpc_urls,
                        &task.candidate,
                        dex_router.as_ref(),
                        flash_source.as_ref(),
                        max_price_impact_limit_bps,
                        max_staleness_slots,
                        account_store.as_ref(),
                        observed_ws_account_keys.as_ref(),
                    )
                    .unwrap_or_else(|error| {
                        serde_json::json!({
                            "status": "quote_rejected",
                            "loan_mint": task.candidate.loan_mint,
                            "pool_a": task.candidate.pool_a,
                            "pool_b": task.candidate.pool_b,
                            "reason": error.to_string()
                        })
                    });
                    let duration_us =
                        u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
                    jobs_completed.fetch_add(1, Ordering::Relaxed);
                    if results
                        .send(QuoteResult {
                            route_index: task.route_index,
                            revision: task.revision,
                            evaluation,
                            duration_us,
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
        _workers: workers,
    })
}

fn bump_route_revisions<I>(routes: I, revisions: &mut [u64])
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
fn invalidate_route_evaluations<I>(evaluations: &mut [Value], routes: I, reason: &'static str)
where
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
            "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
            "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
            "quote_slot": evaluation.get("quote_slot").cloned().unwrap_or(Value::Null),
            "timestamp_unix_ns": evaluation.get("timestamp_unix_ns").cloned().unwrap_or(Value::Null)
        });
        *evaluation = serde_json::json!({
            "status": "awaiting_exact_quote",
            "reason": reason,
            "stale_previous_quote": previous
        });
    }
}

fn has_atomic_snapshot_check(evaluation: &Value) -> bool {
    evaluation
        .get("all_quote_accounts_same_slot")
        .and_then(Value::as_bool)
        == Some(true)
}

fn has_atomic_exact_quote(evaluation: &Value) -> bool {
    has_atomic_snapshot_check(evaluation)
        && evaluation
            .get("exact_quote_attempted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn route_quote_covers_update(evaluation: &Value, update_slot: u64) -> bool {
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
fn invalidate_route_evaluations_for_update<I>(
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
                "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
                "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
                "quote_slot": evaluation.get("quote_slot").cloned().unwrap_or(Value::Null),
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

fn quote_result_is_current(
    route_revisions: &[u64],
    route_index: usize,
    result_revision: u64,
) -> bool {
    route_revisions.get(route_index).copied() == Some(result_revision)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteResultFreshness {
    CurrentRevision,
    NewerCoherentSnapshot,
}

/// Accept a changed-revision quote only if it uses one coherent HTTP snapshot
/// strictly newer than every WebSocket update observed for that route.
fn quote_result_freshness(
    route_revisions: &[u64],
    latest_update_slots: &[u64],
    route_index: usize,
    result_revision: u64,
    result_quote_slot: Option<u64>,
    all_quote_accounts_same_slot: Option<bool>,
) -> Option<QuoteResultFreshness> {
    if quote_result_is_current(route_revisions, route_index, result_revision) {
        return Some(QuoteResultFreshness::CurrentRevision);
    }

    let latest_update_slot = latest_update_slots.get(route_index).copied()?;
    let quote_slot = result_quote_slot?;
    if all_quote_accounts_same_slot == Some(true) && quote_slot > latest_update_slot {
        Some(QuoteResultFreshness::NewerCoherentSnapshot)
    } else {
        None
    }
}

fn record_route_update_slots<I>(routes: I, update_slot: u64, latest_update_slots: &mut [u64])
where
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

fn queue_post_deadline_retry(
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
mod quote_revision_tests {
    use super::{
        bump_route_revisions, has_atomic_exact_quote, has_atomic_snapshot_check,
        invalidate_route_evaluations, invalidate_route_evaluations_for_update,
        queue_post_deadline_retry, quote_queue_capacity_from_value, quote_result_freshness,
        quote_result_is_current, record_route_update_slots, route_quote_covers_update,
        QuoteResultFreshness,
    };
    use serde_json::json;
    use std::collections::{BTreeSet, HashSet};

    #[test]
    fn quote_queue_capacity_defaults_well_above_worker_count_and_clamps() {
        // Regression: capacity was workers*2 = 4, which starved 2 workers
        // behind multi-second RPC quotes and capped runs at a handful of
        // submitted jobs. The default must be far deeper than the worker
        // count, with configured values clamped to a sane bound.
        assert_eq!(quote_queue_capacity_from_value(None), 128);
        assert_eq!(quote_queue_capacity_from_value(Some("")), 128);
        assert_eq!(quote_queue_capacity_from_value(Some("32")), 32);
        assert_eq!(quote_queue_capacity_from_value(Some("1")), 8);
        assert_eq!(quote_queue_capacity_from_value(Some("999999")), 4096);
        assert_eq!(quote_queue_capacity_from_value(Some("bogus")), 128);
    }

    #[test]
    fn atomic_route_check_metrics_count_only_coherent_latest_snapshots() {
        let coherent_quote = json!({
            "all_quote_accounts_same_slot": true,
            "exact_quote_attempted": true
        });
        let coherent_early_reject = json!({
            "all_quote_accounts_same_slot": true,
            "exact_quote_attempted": false
        });
        let incoherent = json!({
            "all_quote_accounts_same_slot": false,
            "exact_quote_attempted": true
        });
        let rejected_before_snapshot = json!({"status": "quote_rejected"});

        assert!(has_atomic_snapshot_check(&coherent_quote));
        assert!(has_atomic_snapshot_check(&coherent_early_reject));
        assert!(!has_atomic_snapshot_check(&incoherent));
        assert!(!has_atomic_snapshot_check(&rejected_before_snapshot));
        assert!(has_atomic_exact_quote(&coherent_quote));
        assert!(!has_atomic_exact_quote(&coherent_early_reject));
        assert!(!has_atomic_exact_quote(&incoherent));
    }

    #[test]
    fn quote_results_are_accepted_only_for_the_current_route_revision() {
        let revisions = [4u64, 9, 12];
        assert!(quote_result_is_current(&revisions, 1, 9));
        assert!(!quote_result_is_current(&revisions, 1, 8));
        assert!(!quote_result_is_current(&revisions, 3, 0));
    }

    #[test]
    fn updates_invalidate_only_affected_route_revisions() {
        let mut revisions = vec![0u64; 4];
        bump_route_revisions([1usize, 3, 3], &mut revisions);
        assert_eq!(revisions, vec![0, 1, 0, 2]);
    }

    #[test]
    fn changed_revision_accepts_only_a_newer_coherent_snapshot() {
        let revisions = [4u64];
        let latest_slots = [482_500_020u64];

        assert_eq!(
            quote_result_freshness(
                &revisions,
                &latest_slots,
                0,
                3,
                Some(482_500_021),
                Some(true)
            ),
            Some(QuoteResultFreshness::NewerCoherentSnapshot)
        );
        for (slot, coherent) in [
            (Some(482_500_020), Some(true)),
            (Some(482_500_019), Some(true)),
            (Some(482_500_021), Some(false)),
            (None, Some(true)),
            (Some(482_500_021), None),
        ] {
            assert_eq!(
                quote_result_freshness(&revisions, &latest_slots, 0, 3, slot, coherent),
                None
            );
        }
    }

    #[test]
    fn unchanged_revision_accepts_non_slot_quote_rejections() {
        let revisions = [4u64];
        let latest_slots = [482_500_020u64];
        assert_eq!(
            quote_result_freshness(&revisions, &latest_slots, 0, 4, None, None),
            Some(QuoteResultFreshness::CurrentRevision)
        );
    }

    #[test]
    fn route_dependency_slots_are_monotonic_and_route_scoped() {
        let mut slots = vec![0u64; 4];
        record_route_update_slots([1usize, 3, 3], 482_500_020, &mut slots);
        record_route_update_slots([1usize, 2], 482_500_018, &mut slots);
        record_route_update_slots([3usize], 482_500_025, &mut slots);
        assert_eq!(slots, vec![0, 482_500_020, 482_500_018, 482_500_025]);
    }

    #[test]
    fn delayed_ws_update_preserves_a_strictly_newer_coherent_quote() {
        let mut evaluations = vec![json!({
            "status": "no_positive_size_after_modeled_costs",
            "net_profit_raw": "-5125",
            "quote_slot": 482_500_960,
            "all_quote_accounts_same_slot": true
        })];

        let refresh = invalidate_route_evaluations_for_update(
            &mut evaluations,
            [0usize],
            482_500_950,
            "websocket_account_update",
        );

        assert!(refresh.is_empty());
        assert!(route_quote_covers_update(&evaluations[0], 482_500_950));
        assert_eq!(
            evaluations[0]["status"],
            "no_positive_size_after_modeled_costs"
        );
        assert_eq!(evaluations[0]["net_profit_raw"], "-5125");
    }

    #[test]
    fn same_or_newer_ws_update_invalidates_the_saved_quote() {
        for update_slot in [482_500_960u64, 482_500_961] {
            let mut evaluations = vec![json!({
                "status": "no_positive_size_after_modeled_costs",
                "net_profit_raw": "-5125",
                "quote_slot": 482_500_960,
                "all_quote_accounts_same_slot": true
            })];

            let refresh = invalidate_route_evaluations_for_update(
                &mut evaluations,
                [0usize],
                update_slot,
                "websocket_account_update",
            );

            assert_eq!(refresh, vec![0]);
            assert_eq!(evaluations[0]["status"], "awaiting_exact_quote");
            assert!(evaluations[0].get("net_profit_raw").is_none());
        }
    }

    #[test]
    fn incoherent_or_slotless_quotes_are_invalidated_even_by_delayed_updates() {
        for evaluation in [
            json!({
                "status": "no_positive_size_after_modeled_costs",
                "quote_slot": 482_500_999,
                "all_quote_accounts_same_slot": false
            }),
            json!({
                "status": "no_positive_size_after_modeled_costs",
                "quote_slot": null,
                "all_quote_accounts_same_slot": true
            }),
        ] {
            let mut evaluations = vec![evaluation];
            let refresh = invalidate_route_evaluations_for_update(
                &mut evaluations,
                [0usize],
                482_500_950,
                "websocket_account_update",
            );
            assert_eq!(refresh, vec![0]);
            assert_eq!(evaluations[0]["status"], "awaiting_exact_quote");
        }
    }

    #[test]
    fn route_revision_saturates_without_wrapping_to_an_old_quote() {
        let mut revisions = vec![u64::MAX];
        bump_route_revisions([0usize], &mut revisions);
        assert_eq!(revisions, vec![u64::MAX]);
    }

    #[test]
    fn out_of_range_route_updates_do_not_mutate_other_revisions() {
        let mut revisions = vec![4u64, 8];
        bump_route_revisions([usize::MAX, 1], &mut revisions);
        assert_eq!(revisions, vec![4, 9]);
    }

    #[test]
    fn post_deadline_retry_is_scheduled_at_most_once_per_route() {
        let mut attempted = HashSet::new();
        let mut retries = BTreeSet::new();

        assert!(queue_post_deadline_retry(7, &mut attempted, &mut retries));
        assert!(!queue_post_deadline_retry(7, &mut attempted, &mut retries));
        assert_eq!(retries, BTreeSet::from([7usize]));
        assert_eq!(attempted, HashSet::from([7usize]));
    }

    #[test]
    fn websocket_invalidation_removes_stale_profit_from_current_status() {
        let mut evaluations = vec![json!({
            "status": "positive_after_all_costs",
            "net_profit_raw": "12000",
            "best_evaluated_loan_amount_raw": "5000000",
            "quote_slot": 482554000,
            "timestamp_unix_ns": 123456
        })];

        invalidate_route_evaluations(&mut evaluations, [0usize], "websocket_account_update");
        let current = &evaluations[0];
        assert_eq!(current["status"], "awaiting_exact_quote");
        assert_eq!(current["reason"], "websocket_account_update");
        assert_eq!(
            current["stale_previous_quote"]["status"],
            "positive_after_all_costs"
        );
        assert_eq!(current["stale_previous_quote"]["net_profit_raw"], "12000");
        assert!(current.get("net_profit_raw").is_none());

        invalidate_route_evaluations(
            &mut evaluations,
            [0usize],
            "second_update_must_not_overwrite_first_stale_quote",
        );
        assert_eq!(
            evaluations[0]["stale_previous_quote"]["net_profit_raw"],
            "12000"
        );
    }

    #[test]
    fn invalidating_awaiting_or_missing_routes_is_idempotent_and_safe() {
        let mut evaluations = vec![json!({"status":"awaiting_exact_quote"})];
        invalidate_route_evaluations(&mut evaluations, [0usize, 1], "test_update");
        assert_eq!(evaluations[0]["status"], "awaiting_exact_quote");
        assert_eq!(evaluations.len(), 1);
    }
}

fn try_queue_ws_account_key(
    key: Pubkey,
    ws_account_keys: &mut Vec<Pubkey>,
    subscribed_keys: &mut HashSet<Pubkey>,
    max_accounts: usize,
) -> bool {
    if subscribed_keys.contains(&key) {
        return true;
    }
    if max_accounts > 0 && ws_account_keys.len() >= max_accounts {
        return false;
    }
    subscribed_keys.insert(key);
    ws_account_keys.push(key);
    true
}

/// Cap speculative background pool/vault prefill to half of the effective
/// WebSocket subscription budget so dynamically discovered `TickArray` and
/// `BinArray` dependencies retain dedicated headroom after exact quoting.
pub(super) fn speculative_pool_watch_subscription_limit(
    effective_ws_subscription_limit: usize,
) -> usize {
    if effective_ws_subscription_limit == 0 {
        0
    } else {
        (effective_ws_subscription_limit / 2).max(1)
    }
}

/// Best-effort live monitoring for an already-schedulable route dependency.
/// A WS failure must never abort the RPC-based exact-quote queue.
/// Dynamic keys are always appended to the final shard so the account-key
/// vector remains partitioned by the parallel shard-size vector.
#[allow(clippy::too_many_arguments)] // pre-existing subscription helper; context-object refactor tracked separately
fn try_subscribe_ws_account_key(
    key: Pubkey,
    ws_urls: &[String],
    weighted: bool,
    rotation: &mut WeightedRotation,
    shard_size: usize,
    max_connections: usize,
    feeds: &mut Vec<SolanaWebSocketProvider>,
    feed_shard_sizes: &mut Vec<usize>,
) -> Option<usize> {
    if feeds.is_empty() {
        return None;
    }

    let safe_error = |error: String| {
        let mut safe = error;
        for endpoint in ws_urls {
            safe = safe.replace(endpoint, "<redacted-ws-endpoint>");
        }
        safe
    };

    let last_shard = feeds.len().checked_sub(1)?;
    if feed_shard_sizes
        .get(last_shard)
        .copied()
        .unwrap_or(shard_size)
        < shard_size
        && feeds[last_shard].is_healthy()
    {
        if let Err(error) = feeds[last_shard].subscribe(&[key]) {
            eprintln!(
                "WebSocket dependency subscription skipped (account={key}): {}",
                safe_error(error.to_string())
            );
            return None;
        }
        feed_shard_sizes[last_shard] += 1;
        return Some(last_shard);
    }

    if !ws_connection_capacity_available(feeds.len(), max_connections) {
        return None;
    }

    let mut feed = match connect_ws_shard(ws_urls, weighted, rotation) {
        Ok(feed) => feed,
        Err(error) => {
            eprintln!(
                "WebSocket dependency connection skipped (account={key}): {}",
                safe_error(error.to_string())
            );
            return None;
        }
    };
    if let Err(error) = feed.subscribe(&[key]) {
        eprintln!(
            "WebSocket dependency subscription skipped (account={key}): {}",
            safe_error(error.to_string())
        );
        return None;
    }
    let shard = feeds.len();
    feeds.push(feed);
    feed_shard_sizes.push(1);
    Some(shard)
}

/// Remove one account subscription after its final route reference disappears.
/// Empty secondary shards are dropped; shard zero is retained for the Clock
/// account and its independent slot heartbeat.
fn try_unsubscribe_ws_account_key(
    key: Pubkey,
    feeds: &mut Vec<SolanaWebSocketProvider>,
    feed_shard_sizes: &mut Vec<usize>,
    ws_account_keys: &mut Vec<Pubkey>,
    subscribed_keys: &mut HashSet<Pubkey>,
    ws_shard_by_key: &mut HashMap<Pubkey, usize>,
) -> bool {
    if key == CLOCK_SYSVAR_ID {
        return false;
    }
    let Some(shard) = ws_shard_by_key.get(&key).copied() else {
        return false;
    };
    let Some(feed) = feeds.get_mut(shard) else {
        return false;
    };
    if feed.unsubscribe(&[key]).is_err() {
        return false;
    }

    ws_shard_by_key.remove(&key);
    subscribed_keys.remove(&key);
    ws_account_keys.retain(|queued| *queued != key);
    let Some(shard_size) = feed_shard_sizes.get_mut(shard) else {
        return false;
    };
    *shard_size = shard_size.saturating_sub(1);

    // Remove empty secondary sockets. Their zero-length shard range does not
    // occupy entries in ws_account_keys, so removing it preserves range order.
    if shard > 0 && *shard_size == 0 {
        feeds.remove(shard);
        feed_shard_sizes.remove(shard);
        shift_ws_shard_indices_after_removal(shard, ws_shard_by_key);
    }
    true
}

/// Drop a route's references to dependencies it no longer needs. A key stays
/// live while another route references it or while the pool-universe monitor
/// owns it. Only unshared, non-global dependencies are candidates for WS
/// unsubscribe and reuse of the bounded account budget.
fn release_unused_route_dependencies(
    route_index: usize,
    previous_keys: &HashSet<Pubkey>,
    next_keys: &HashSet<Pubkey>,
    account_routes: &mut HashMap<Pubkey, Vec<usize>>,
    pool_universe_watch_keys: &HashSet<Pubkey>,
) -> Vec<Pubkey> {
    let mut releasable = Vec::new();
    for key in previous_keys.difference(next_keys).copied() {
        let Some(routes) = account_routes.get_mut(&key) else {
            continue;
        };
        routes.retain(|route| *route != route_index);
        if routes.is_empty() {
            account_routes.remove(&key);
            if key != CLOCK_SYSVAR_ID && !pool_universe_watch_keys.contains(&key) {
                releasable.push(key);
            }
        }
    }
    releasable.sort_unstable();
    releasable
}

fn shift_ws_shard_indices_after_removal(
    removed_shard: usize,
    ws_shard_by_key: &mut HashMap<Pubkey, usize>,
) {
    for shard in ws_shard_by_key.values_mut() {
        if *shard > removed_shard {
            *shard -= 1;
        }
    }
}

type RescanCandidateIdentity = (
    Pubkey,
    Pubkey,
    Option<Pubkey>,
    u8,
    Vec<(Pubkey, Pubkey, Pubkey)>,
);

fn rescan_candidate_identity(candidate: &Candidate) -> RescanCandidateIdentity {
    if candidate.route_hops.len() == 2 {
        let (_, _, _, first_pool, second_pool) = two_leg_candidate_identity(
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.wsol_reserve,
            candidate.route_hops[0].pool,
            candidate.route_hops[1].pool,
        );
        (
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.wsol_reserve,
            0,
            vec![
                (first_pool, Pubkey::default(), Pubkey::default()),
                (second_pool, Pubkey::default(), Pubkey::default()),
            ],
        )
    } else {
        (
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.wsol_reserve,
            1,
            candidate
                .route_hops
                .iter()
                .map(|hop| {
                    (
                        hop.pool,
                        hop.direction.input_mint,
                        hop.direction.output_mint,
                    )
                })
                .collect(),
        )
    }
}

fn is_ws_only_http_url(http_url: &str) -> bool {
    let without_scheme = http_url
        .strip_prefix("https://")
        .or_else(|| http_url.strip_prefix("http://"))
        .unwrap_or(http_url);
    let host_port = without_scheme.split(['/', '?']).next().unwrap_or("");
    let host = host_port
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host.starts_with("ws.") || host.starts_with("wss.")
}

fn scanner_simulation_enabled() -> bool {
    std::env::var("SCAN_SIMULATE").ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn strategy_pools_for_base_currency(pools: Vec<Pool>, _sol_base_only: bool) -> (Vec<Pool>, usize) {
    // The base currency constrains the flash-loan mint and route closure, not
    // the intermediate token universe. Keep non-WSOL pools for multi-hop paths.
    (pools, 0)
}

fn strategy_reserves_for_base_currency(
    reserves: &HashMap<Pubkey, LoanReserve>,
    sol_base_only: bool,
) -> Result<HashMap<Pubkey, LoanReserve>, Box<dyn Error>> {
    if !sol_base_only {
        return Ok(reserves.clone());
    }
    let wsol_reserves = reserves
        .values()
        .filter(|reserve| reserve.mint == WSOL_MINT)
        .cloned()
        .map(|reserve| (reserve.key, reserve))
        .collect::<HashMap<_, _>>();
    if wsol_reserves.is_empty() {
        return Err(
            "SCAN_BASE_CURRENCY=SOL requires an active, flash-loanable Kamino WSOL reserve".into(),
        );
    }
    Ok(wsol_reserves)
}

pub fn run() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let scanner_started_at = Instant::now();
    let cluster = std::env::var("SOLANA_CLUSTER").unwrap_or_else(|_| "mainnet-beta".into());
    if cluster != "mainnet-beta" && cluster != "devnet" {
        return Err(
            format!("unsupported SOLANA_CLUSTER={cluster}; use mainnet-beta or devnet").into(),
        );
    }
    let configured_base_currency =
        std::env::var("SCAN_BASE_CURRENCY").unwrap_or_else(|_| "ANY".to_string());
    let sol_base_only = match configured_base_currency
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "SOL" | "WSOL" => true,
        "ANY" | "ALL" | "" => false,
        other => {
            return Err(format!("unsupported SCAN_BASE_CURRENCY={other}; use SOL or ANY").into())
        }
    };
    let report_base_currency = if sol_base_only { "SOL" } else { "loan_mint" };
    let (ws_urls, mut rpc_urls) = if cluster == "devnet" {
        (
            env_urls_or_default(
                "DEVNET_WS_URL",
                &["DEVNET_WS_FALLBACK_URLS"],
                "wss://api.devnet.solana.com",
            ),
            env_urls_or_default(
                "DEVNET_RPC_HTTP_URL",
                &["DEVNET_RPC_HTTP_FALLBACK_URLS"],
                "https://api.devnet.solana.com",
            ),
        )
    } else {
        (
            env_urls(
                "WS_URL",
                &[
                    "WS_FALLBACK_URLS",
                    "SOLANA_WS_PRIMARY",
                    "HELIUS_WS_URL",
                    "HELIUS_WSS_URL",
                    "HELIUS_WS_URL_1",
                    "HELIUS_WS_URL_2",
                    "SOLAMI_WS_URL",
                    "SOLANA_WS_URL",
                    "SOLANA_WS_1_URL",
                    "SOLANA_WS_2_URL",
                    "SOLANA_MAINNET_PUBLIC_WS",
                    "SOLANA_PUBLICNODE_WS",
                    "ALCHEMY_WS_URL",
                ],
            )?,
            env_urls(
                "RPC_HTTP_URL",
                &[
                    "RPC_HTTP_FALLBACK_URLS",
                    "SOLANA_RPC_PRIMARY",
                    "SOLANA_RPC_URL",
                    "ALCHEMY_RPC_URL",
                    "HELIUS_RPC_URL",
                    "SOLANA_RPC_FALLBACK_URLS",
                    "ONFINALITY_RPC_URL",
                ],
            )?,
        )
    };
    for ws_url in &ws_urls {
        if let Some(http_url) = websocket_to_http(ws_url) {
            if !is_ws_only_http_url(&http_url) && !rpc_urls.contains(&http_url) {
                rpc_urls.push(http_url);
            }
        }
    }
    warm_snapshot_providers(&rpc_urls);

    if cluster == "devnet"
        && matches!(
            std::env::var("SCAN_DEVNET_SMOKE_ONLY").as_deref(),
            Ok("1") | Ok("true") | Ok("yes")
        )
    {
        let smoke_seconds = std::env::var("SCAN_DEVNET_SMOKE_SECONDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(20)
            .clamp(5, 60);
        run_devnet_smoke(&rpc_urls, &ws_urls, smoke_seconds)?;
        return Ok(());
    }

    // Risk configuration is process-static for this scan. Load it once rather
    // than performing filesystem/config work inside every route quote.
    let risk_config = arb_config::Config::load_or_default(None)?.risk;
    let max_price_impact_limit_bps = risk_config.max_price_impact_bps;
    let max_staleness_slots = risk_config.max_staleness_slots;
    let (bin_take, max_bins, slot_skew) = execution_quote_depth();
    let dlmm = MeteoraDlmmAdapter::new(
        MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
        bin_take,
        max_bins,
        slot_skew,
    )?;
    let minimum_kamino_flash_fee_sf = configured_minimum_kamino_flash_fee_sf()?;
    let (clmm, cpmm, flash_source) = if cluster == "devnet" {
        (
            RaydiumClmmAdapter::devnet(slot_skew)?,
            RaydiumCpmmAdapter::devnet(slot_skew)?,
            KaminoKlendAdapter::devnet(slot_skew)
                .with_minimum_flash_loan_fee_sf(minimum_kamino_flash_fee_sf)?,
        )
    } else {
        (
            RaydiumClmmAdapter::mainnet(slot_skew)?,
            RaydiumCpmmAdapter::mainnet(slot_skew)?,
            KaminoKlendAdapter::mainnet(slot_skew)
                .with_minimum_flash_loan_fee_sf(minimum_kamino_flash_fee_sf)?,
        )
    };

    // DAMM v2 has no wired devnet deployment; bind it on mainnet only,
    // mirroring the bot's production DEX registry.
    let damm = if cluster == "devnet" {
        None
    } else {
        Some(DammV2Adapter::new(
            arb_config::pins::damm_program_id(),
            slot_skew,
            25,
        )?)
    };

    let targeted_mainnet_inventory = targeted_mainnet_inventory_mode(
        &cluster,
        std::env::var("SCAN_INVENTORY_MODE").ok().as_deref(),
    )
    .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
    let inventory_discovery_started_at = Instant::now();
    let cached_devnet_inventory = if cluster == "devnet" {
        validate_cached_devnet_inventory()?
    } else {
        None
    };
    let (mut pools, reserves) = if targeted_mainnet_inventory {
        load_targeted_inventory()?
    } else if let Some((age_seconds, max_age_seconds)) = cached_devnet_inventory {
        eprintln!(
            "Devnet inventory cache accepted: age_seconds={age_seconds}, max_age_seconds={max_age_seconds}; full program-account discovery skipped, exact quotes will reload and validate current on-chain state"
        );
        load_inventory()?
    } else if cluster == "devnet" {
        discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?
    } else {
        let damm_adapter = damm
            .as_ref()
            .ok_or("Mainnet DAMM v2 adapter is not configured")?;
        discover_mainnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, damm_adapter, &flash_source)?
    };
    pools.sort_by_key(|pool| (pool.dex, pool.key));
    pools.dedup_by_key(|pool| pool.key);
    let discovered_pool_count = pools.len();
    let mut discovered_pool_counts = HashMap::<String, usize>::new();
    for pool in &pools {
        *discovered_pool_counts
            .entry(pool.dex.to_string())
            .or_default() += 1;
    }
    let mut inventory_coverage = if targeted_mainnet_inventory {
        serde_json::json!({
            "complete": false,
            "source": "targeted-local-inventory",
            "full_live_program_discovery_performed": false,
            "candidate_universe_scope": "explicitly_selected_pools_and_reserves_only",
            "inventory_refresh_enabled": false,
            "exact_quote_live_state_revalidation": true,
            "pool_count": pools.len(),
            "reserve_count": reserves.len()
        })
    } else if let Some((age_seconds, max_age_seconds)) = cached_devnet_inventory {
        serde_json::json!({
            "complete": false,
            "source": "cached-devnet-onchain-inventory",
            "age_seconds": age_seconds,
            "max_age_seconds": max_age_seconds,
            "full_live_program_discovery_performed": false,
            "exact_quote_live_state_revalidation": true
        })
    } else {
        serde_json::json!({
            "complete": true,
            "source": format!("{cluster}-onchain-program-account-discovery"),
            "full_live_program_discovery_performed": true,
            "pool_count": pools.len(),
            "reserve_count": reserves.len(),
            "dex_coverage": ["Meteora-DLMM", "DAMM-V2", "Raydium-CLMM", "Raydium-CPMM"],
            "exact_quote_live_state_revalidation": true
        })
    };
    let (best_reserve, active_reserve_accounts) = {
        let active = select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
        let list = active.values().cloned().collect::<Vec<_>>();
        (active, list)
    };
    if let Some(coverage) = inventory_coverage.as_object_mut() {
        coverage.insert(
            "active_reserve_accounts".to_string(),
            serde_json::json!(active_reserve_accounts.len()),
        );
        coverage.insert(
            "active_loan_mints".to_string(),
            serde_json::json!(best_reserve.len()),
        );
    }
    let inventory_discovery_elapsed_us =
        u64::try_from(inventory_discovery_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);

    let inventory_export_path = if cached_devnet_inventory.is_none() && !targeted_mainnet_inventory
    {
        std::env::var("SCAN_EXPORT_INVENTORY_FILE")
            .ok()
            .filter(|path| !path.trim().is_empty())
    } else {
        None
    };
    if let Some(path) = inventory_export_path {
        let export_pools = pools
            .iter()
            .map(|pool| crate::universe::InventoryPool {
                key: pool.key,
                mint_x: pool.mint_x,
                mint_y: pool.mint_y,
                dex: pool.dex.to_string(),
                rank: pool.rank,
            })
            .collect::<Vec<_>>();
        let mut export_reserves = active_reserve_accounts
            .iter()
            .map(|reserve| crate::universe::InventoryReserve {
                key: reserve.key,
                mint: reserve.mint,
            })
            .collect::<Vec<_>>();
        export_reserves.sort_by_key(|reserve| (reserve.mint, reserve.key));
        crate::universe::write_inventory_snapshot(
            path.trim(),
            &format!("{cluster}-onchain-program-account-discovery"),
            &cluster,
            &export_pools,
            &export_reserves,
        )?;
        eprintln!(
            "{cluster} inventory export complete: pools={}, active_reserves={}, path={}",
            export_pools.len(),
            export_reserves.len(),
            path.trim()
        );
    }

    let strategy_reserves = strategy_reserves_for_base_currency(&best_reserve, sol_base_only)?;
    // A SOL-denominated route borrows WSOL. Its cost conversion is exact 1:1
    // with lamports, so it must not depend on a stale external WSOL oracle.
    let wsol_reserve = if sol_base_only {
        eprintln!("SOL base mode: using WSOL identity valuation; Kamino WSOL price oracle is not required");
        None
    } else {
        select_wsol_price_reserve(&rpc_urls, &reserves, &flash_source)?
    };
    eprintln!(
        "Kamino flash-loanable reserves discovered: reserves={}, unique_mints={}",
        best_reserve.len(),
        unique_loanable_mint_count(&best_reserve)
    );
    let route_build_started_at = Instant::now();
    let per_dex_limit = monitored_pools_per_dex();
    let (strategy_pools, base_currency_pool_dropped) =
        strategy_pools_for_base_currency(pools, sol_base_only);
    let (pools, monitor_dropped) = if sol_base_only {
        select_route_universe(strategy_pools, per_dex_limit)
    } else {
        select_monitored_pools(strategy_pools, &strategy_reserves, per_dex_limit)
    };
    eprintln!(
        "route pool universe: kept {}, dropped {}; base-currency filter dropped {}; per-DEX limit {} (0=unlimited)",
        pools.len(),
        monitor_dropped,
        base_currency_pool_dropped,
        per_dex_limit
    );

    let dlmm_count = pools.iter().filter(|p| p.dex == "Meteora-DLMM").count();
    let damm_count = pools.iter().filter(|p| p.dex == "DAMM-V2").count();
    let clmm_count = pools.iter().filter(|p| p.dex == "Raydium-CLMM").count();
    let cpmm_count = pools.iter().filter(|p| p.dex == "Raydium-CPMM").count();
    eprintln!(
        "Inventory file: DLMM={dlmm_count}, DAMM={damm_count}, CLMM={clmm_count}, CPMM={cpmm_count}"
    );

    let max_route_hops = std::env::var("SCAN_MAX_ROUTE_HOPS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(2, arb_strategy::graph::MAX_ROUTE_HOPS);
    let max_route_candidates = std::env::var("SCAN_MAX_ROUTE_CANDIDATES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10_000)
        .clamp(1, 250_000);
    // Per-reserve cycle discovery must not silently cap each loan reserve at
    // four routes while the global budget advertises thousands of candidates.
    let max_cycles_per_reserve = std::env::var("SCAN_MAX_CYCLES_PER_RESERVE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(32)
        .clamp(1, 4_096);
    // Route discovery is graph-based for every loan mint. The same path
    // handles WSOL and non-WSOL reserves; non-WSOL candidates are admitted only
    // when both their Kamino price and the WSOL cost anchor are fresh.
    let (mut candidates, route_candidate_limit_reached) = build_global_candidates(
        &pools,
        &strategy_reserves,
        wsol_reserve,
        max_route_hops,
        max_route_candidates,
        max_cycles_per_reserve,
    );

    let discovered_route_candidate_count = candidates.len();

    let mut adapters: Vec<Arc<dyn DexAdapter>> = vec![
        Arc::new(dlmm.clone()),
        Arc::new(clmm.clone()),
        Arc::new(cpmm.clone()),
    ];
    if let Some(damm) = &damm {
        adapters.push(Arc::new(damm.clone()));
    }
    adapters.push(Arc::new(PumpFunAdapter::new(slot_skew)));
    let dex_router = Arc::new(MultiDexRouter::new(adapters)?);
    // Every discovered candidate is eligible for exact evaluation. There is
    // no route-level exact-quote quota: the candidate-universe cap above is
    // the only total bound. Startup quotes and subsequent refreshes use the
    // same evaluate_candidate implementation.
    prioritize_candidates_with_reserves(&mut candidates, &strategy_reserves);
    candidates.truncate(max_route_candidates);
    let mut schedulable_route_count = candidates.len();
    let route_build_elapsed_us =
        u64::try_from(route_build_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    // Every route starts unquoted and enters the same dirty-route queue.
    // There is no separate initial exact batch or route-level exact quota.
    eprintln!(
        "Route candidates: discovered={}, scheduled={}, base_currency={}, pools={}, max_hops={}, route_budget={}, per_reserve_cycle_budget={}, limit_reached={}",
        discovered_route_candidate_count,
        candidates.len(),
        report_base_currency,
        pools.len(),
        max_route_hops,
        max_route_candidates,
        max_cycles_per_reserve,
        route_candidate_limit_reached
    );

    if let Some(path) = std::env::var("SCAN_EXPORT_LOOPS_FILE")
        .ok()
        .filter(|path| !path.trim().is_empty())
    {
        let loop_limit = std::env::var("SCAN_EXPORT_LOOP_LIMIT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|limit| *limit > 0)
            .unwrap_or(64)
            .min(256);
        let mut seen = std::collections::HashSet::new();
        let loop_rows = candidates
            .iter()
            .filter(|candidate| candidate.route_hops.len() == 2)
            .filter(|candidate| {
                seen.insert((
                    candidate.flash_reserve,
                    candidate.loan_mint,
                    candidate.pool_a,
                    candidate.pool_b,
                ))
            })
            .take(loop_limit)
            .map(|candidate| {
                serde_json::json!({
                    "flash_reserve": candidate.flash_reserve.to_string(),
                    "loan_mint": candidate.loan_mint.to_string(),
                    "pool_a": candidate.pool_a.to_string(),
                    "pool_b": candidate.pool_b.to_string(),
                })
            })
            .collect::<Vec<_>>();
        if loop_rows.is_empty() {
            return Err(
                "no two-leg Devnet candidate routes available for bot Shadow bootstrap".into(),
            );
        }
        if let Some(parent) = std::path::Path::new(path.trim())
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path.trim(), serde_json::to_vec_pretty(&loop_rows)?)?;
        eprintln!(
            "Bot Shadow loop export complete: loops={}, path={}",
            loop_rows.len(),
            path.trim()
        );
    }

    let watch_seconds = std::env::var("SCAN_WATCH_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let ws_shard_size = std::env::var("SCAN_WS_SHARD_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_WS_SHARD_SIZE)
        .clamp(1, 1_000);
    let ws_max_connections =
        configured_ws_connection_limit(std::env::var("SCAN_WS_MAX_CONNECTIONS").ok().as_deref())?;
    // Bound both dimensions independently: account count and number of WSS
    // connections. The effective account capacity cannot exceed their product.
    let ws_account_budget = configured_ws_account_budget(
        std::env::var("SCAN_WS_MAX_ACCOUNTS").ok().as_deref(),
        ws_shard_size,
        ws_max_connections,
    );
    let rescan_seconds = std::env::var("SCAN_RESCAN_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(300)
        .clamp(30, 3_600);
    let parallel_reeval_workers = configured_parallel_reeval_workers(
        std::env::var("SCAN_PARALLEL_REEVAL_WORKERS")
            .ok()
            .as_deref(),
    );
    let requested_max_reevals_per_tick = std::env::var("SCAN_MAX_REEVALS_PER_TICK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(parallel_reeval_workers)
        .clamp(1, 8);
    // One bounded quote wave per event-loop turn. The smaller of the
    // configured queue budget and worker count keeps WS draining responsive.
    let max_reevals_per_tick = requested_max_reevals_per_tick.min(parallel_reeval_workers);
    eprintln!(
        "route quote workers: parallel={}, per_event_loop_batch={}, requested_batch={}",
        parallel_reeval_workers, max_reevals_per_tick, requested_max_reevals_per_tick
    );
    let account_store = Arc::new(AccountStore::new());
    let observed_ws_account_keys = Arc::new(RwLock::new(HashSet::<Pubkey>::new()));
    let quote_workers = start_quote_workers(
        parallel_reeval_workers,
        rpc_urls.clone(),
        Arc::clone(&dex_router),
        Arc::new(flash_source.clone()),
        max_price_impact_limit_bps,
        max_staleness_slots,
        Arc::clone(&account_store),
        Arc::clone(&observed_ws_account_keys),
    )?;
    // Materialize the route status vector and initial pool/vault watch keys.
    // Exact quotes are evaluated only after every route enters the shared queue.
    let initial_candidate_materialization_started_at = Instant::now();
    let mut pool_vaults_by_key = pools
        .iter()
        .map(|pool| (pool.key, (pool.vault_x, pool.vault_y)))
        .collect::<HashMap<_, _>>();
    let mut exact_evaluations = Vec::with_capacity(candidates.len());
    let mut route_monitor_accounts: Vec<HashSet<Pubkey>> = Vec::with_capacity(candidates.len());
    for candidate in &candidates {
        let evaluation = serde_json::json!({
            "status": "awaiting_exact_quote",
            "reason": "candidate_is_queued_for_the_unified_route_evaluation_queue",
            "loan_mint": candidate.loan_mint,
            "pool_a": candidate.pool_a,
            "pool_b": candidate.pool_b
        });
        let mut monitored = route_monitor_keys(candidate, &evaluation);
        for hop in &candidate.route_hops {
            if let Some((vault_x, vault_y)) = pool_vaults_by_key.get(&hop.pool) {
                for vault in [*vault_x, *vault_y] {
                    if vault != Pubkey::default() {
                        monitored.insert(vault);
                    }
                }
            }
        }
        route_monitor_accounts.push(monitored);
        exact_evaluations.push(evaluation);
    }
    let initial_candidate_materialization_elapsed_us = u64::try_from(
        initial_candidate_materialization_started_at
            .elapsed()
            .as_micros(),
    )
    .unwrap_or(u64::MAX);

    // Public RPC services impose per-IP/method request limits, so an opt-in
    // subscription budget keeps Devnet smoke runs within provider capacity.
    // Apply the stricter of SCAN_MAX_WS_ACCOUNT_SUBSCRIPTIONS (if non-zero) and
    // SCAN_WS_MAX_ACCOUNTS.
    let max_ws_subscription_accounts = configured_ws_subscription_limit(
        std::env::var("SCAN_MAX_WS_ACCOUNT_SUBSCRIPTIONS")
            .ok()
            .as_deref(),
    )?;
    let effective_ws_subscription_limit = if max_ws_subscription_accounts == 0 {
        ws_account_budget
    } else {
        max_ws_subscription_accounts.min(ws_account_budget)
    };
    let mut ws_subscription_keys_skipped = HashSet::new();
    // Admit complete quote-dependency sets in candidate priority order.
    // Every route remains quoteable; the WS cap only controls live monitoring.
    // A route is either fully watched or explicitly marked partial.
    let mut account_routes: HashMap<Pubkey, Vec<usize>> = HashMap::new();
    let mut ws_account_keys = Vec::new();
    let mut subscribed_keys = HashSet::new();
    // Reserve one place for the Clock sysvar so slot heartbeats remain available.
    subscribed_keys.insert(CLOCK_SYSVAR_ID);
    ws_account_keys.push(CLOCK_SYSVAR_ID);
    let mut route_monitor_complete = vec![false; route_monitor_accounts.len()];
    for (route_index, keys) in route_monitor_accounts
        .iter()
        .enumerate()
        .take(schedulable_route_count)
    {
        let mut ordered_route_keys = keys.iter().copied().collect::<Vec<_>>();
        ordered_route_keys.sort_unstable();
        let additional = ordered_route_keys
            .iter()
            .filter(|key| !subscribed_keys.contains(*key))
            .count();
        if ws_account_keys.len().saturating_add(additional) > effective_ws_subscription_limit {
            for key in &ordered_route_keys {
                if !subscribed_keys.contains(key) {
                    ws_subscription_keys_skipped.insert(*key);
                }
            }
            continue;
        }
        for key in &ordered_route_keys {
            if try_queue_ws_account_key(
                *key,
                &mut ws_account_keys,
                &mut subscribed_keys,
                effective_ws_subscription_limit,
            ) {
                let routes = account_routes.entry(*key).or_default();
                if !routes.contains(&route_index) {
                    routes.push(route_index);
                }
            } else {
                ws_subscription_keys_skipped.insert(*key);
            }
        }
        route_monitor_complete[route_index] = ordered_route_keys
            .iter()
            .all(|key| subscribed_keys.contains(key));
    }

    // Preserve complete discovery, but use remaining subscription capacity on
    // highest-liquidity pool/vault groups. Pool accounts not admitted here remain
    // discoverable through inventory refresh and are reported as not WS-watched.
    let mut pool_universe_watch_keys = HashSet::new();
    for pool in &pools {
        pool_universe_watch_keys.insert(pool.key);
        if pool.vault_x != Pubkey::default() {
            pool_universe_watch_keys.insert(pool.vault_x);
        }
        if pool.vault_y != Pubkey::default() {
            pool_universe_watch_keys.insert(pool.vault_y);
        }
    }
    let mut route_indices_by_pool: HashMap<Pubkey, Vec<usize>> = HashMap::new();
    for (route_index, candidate) in candidates.iter().enumerate().take(schedulable_route_count) {
        for hop in &candidate.route_hops {
            let routes = route_indices_by_pool.entry(hop.pool).or_default();
            if !routes.contains(&route_index) {
                routes.push(route_index);
            }
        }
    }
    let mut ranked_pools = pools.iter().collect::<Vec<_>>();
    ranked_pools.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then_with(|| a.dex.cmp(b.dex))
            .then_with(|| a.key.cmp(&b.key))
    });
    let background_pool_watch_limit =
        speculative_pool_watch_subscription_limit(effective_ws_subscription_limit);
    for pool in ranked_pools {
        let mut group = vec![pool.key];
        if pool.vault_x != Pubkey::default() {
            group.push(pool.vault_x);
        }
        if pool.vault_y != Pubkey::default() {
            group.push(pool.vault_y);
        }
        group.sort_unstable();
        group.dedup();
        let additional = group
            .iter()
            .filter(|key| !subscribed_keys.contains(*key))
            .count();
        if ws_account_keys.len().saturating_add(additional) > background_pool_watch_limit {
            for key in group {
                if !subscribed_keys.contains(&key) {
                    ws_subscription_keys_skipped.insert(key);
                }
            }
            continue;
        }
        for key in group {
            if !subscribed_keys.contains(&key)
                && !try_queue_ws_account_key(
                    key,
                    &mut ws_account_keys,
                    &mut subscribed_keys,
                    effective_ws_subscription_limit,
                )
            {
                ws_subscription_keys_skipped.insert(key);
                continue;
            }
            if let Some(routes) = route_indices_by_pool.get(&pool.key) {
                for route_index in routes {
                    let indexed = account_routes.entry(key).or_default();
                    if !indexed.contains(route_index) {
                        indexed.push(*route_index);
                    }
                }
            }
        }
    }
    for route_index in 0..route_monitor_complete.len().min(schedulable_route_count) {
        route_monitor_complete[route_index] = route_monitor_accounts[route_index]
            .iter()
            .all(|key| subscribed_keys.contains(key));
    }

    let weighted_sharding = std::env::var("WEIGHTED_WS_SHARDING").as_deref() != Ok("0");
    let mut ws_rotation = WeightedRotation::new(endpoint_weights(&ws_urls));
    let expected_ws_shards = ws_account_keys
        .len()
        .div_ceil(ws_shard_size)
        .min(ws_max_connections);
    eprintln!(
        "WebSocket subscription plan: accounts={}, budget={}, shards={}, shard_size={}, max_connections={}, configured_endpoints={}",
        ws_account_keys.len(),
        ws_account_budget,
        expected_ws_shards,
        ws_shard_size,
        ws_max_connections,
        ws_urls.len()
    );
    let mut feeds: Vec<SolanaWebSocketProvider> = Vec::new();
    let mut feed_shard_indices: Vec<usize> = Vec::new();
    let mut feed_shard_keys: Vec<Vec<Pubkey>> = Vec::new();
    eprintln!(
        "Opening WebSocket account feeds: accounts={}, budget={}, shards={}, shard_size={}, max_connections={}, endpoints={}, cluster={}",
        ws_account_keys.len(),
        ws_account_budget,
        expected_ws_shards,
        ws_shard_size,
        ws_max_connections,
        ws_urls.len(),
        cluster
    );
    for (shard_index, chunk) in ws_account_keys
        .chunks(ws_shard_size)
        .enumerate()
        .take(ws_max_connections)
    {
        let mut feed = match connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation) {
            Ok(feed) => feed,
            Err(error) => {
                let mut safe_error = error.to_string();
                for endpoint in &ws_urls {
                    safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                }
                eprintln!(
                    "WebSocket shard {}/{} unavailable (accounts={}, endpoints={}): {}; continuing with remaining shards / RPC quote queue",
                    shard_index + 1,
                    expected_ws_shards,
                    chunk.len(),
                    ws_urls.len(),
                    safe_error
                );
                continue;
            }
        };
        if let Err(error) = feed.subscribe(chunk) {
            let mut safe_error = error.to_string();
            for endpoint in &ws_urls {
                safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
            }
            eprintln!(
                "WebSocket shard {}/{} subscription failed (accounts={}): {}; continuing with remaining shards / RPC quote queue",
                shard_index + 1,
                expected_ws_shards,
                chunk.len(),
                safe_error
            );
            continue;
        }
        feeds.push(feed);
        feed_shard_indices.push(shard_index);
        feed_shard_keys.push(chunk.to_vec());
    }
    // data_feed.rs retains subscription intent and rotates endpoints on
    // session-level failures while returning Ok(()). Wait briefly for any
    // in-progress reconnect + resubscribe before dropping unconfirmed shards.
    let ws_confirm_wait_ms = parse_ws_initial_confirm_wait_ms(
        std::env::var("WS_INITIAL_CONFIRM_WAIT_MS").ok().as_deref(),
    );
    let _ = wait_for_ws_shard_confirmations(
        feeds.len(),
        Duration::from_millis(ws_confirm_wait_ms),
        WS_INITIAL_CONFIRM_POLL_INTERVAL,
        || {
            feeds
                .iter()
                .zip(feed_shard_keys.iter())
                .all(|(feed, keys)| {
                    feed.is_healthy() && feed.confirmed_subscription_count() == keys.len()
                })
        },
    );
    let shard_confirmed = feeds
        .iter()
        .zip(feed_shard_keys.iter())
        .map(|(feed, keys)| feed.is_healthy() && feed.confirmed_subscription_count() == keys.len())
        .collect::<Vec<_>>();
    let confirmed_keys = confirmed_ws_keys_for_shards(&feed_shard_keys, &shard_confirmed);
    let mut healthy_feeds = Vec::with_capacity(feeds.len());
    let mut healthy_shard_sizes = Vec::with_capacity(feed_shard_keys.len());
    let mut healthy_account_keys = Vec::with_capacity(confirmed_keys.len());
    for ((feed, (shard_index, shard_keys)), is_confirmed) in std::mem::take(&mut feeds)
        .into_iter()
        .zip(feed_shard_indices.into_iter().zip(feed_shard_keys))
        .zip(shard_confirmed)
    {
        if is_confirmed {
            healthy_shard_sizes.push(shard_keys.len());
            healthy_account_keys.extend(shard_keys);
            healthy_feeds.push(feed);
        } else {
            eprintln!(
                "WebSocket shard {}/{} not confirmed after {}ms (healthy={}, confirmed={}/{}); dropping unconfirmed shard",
                shard_index + 1,
                expected_ws_shards,
                ws_confirm_wait_ms,
                feed.is_healthy(),
                feed.confirmed_subscription_count(),
                shard_keys.len()
            );
            // Dropping an unconfirmed provider sends Shutdown through Drop. Its
            // account subscriptions are not considered live and RPC remains the
            // exact-quote fallback for those routes.
        }
    }
    feeds = healthy_feeds;
    let mut feed_shard_sizes = healthy_shard_sizes;

    // Rebuild ws_account_keys directly from confirmed healthy shards so the
    // contiguous shard_offset partition stays valid even if an earlier shard
    // failed connect/subscribe while a later shard succeeded.
    ws_account_keys = healthy_account_keys;
    subscribed_keys = confirmed_keys;

    // Rebuild shard ownership against the compacted feed/key vectors. Healthy
    // shards remain in their original order, so their contiguous ranges now
    // exactly partition ws_account_keys again.
    let mut ws_shard_by_key = HashMap::<Pubkey, usize>::with_capacity(ws_account_keys.len());
    let mut shard_offset = 0usize;
    for (shard_index, shard_size) in feed_shard_sizes.iter().copied().enumerate() {
        for key in ws_account_keys.iter().skip(shard_offset).take(shard_size) {
            ws_shard_by_key.insert(*key, shard_index);
        }
        shard_offset = shard_offset.saturating_add(shard_size);
    }
    debug_assert_eq!(shard_offset, ws_account_keys.len());
    for (complete, required_keys) in route_monitor_complete
        .iter_mut()
        .zip(route_monitor_accounts.iter())
    {
        *complete = required_keys
            .iter()
            .all(|key| subscribed_keys.contains(key));
    }
    if feeds.len() != expected_ws_shards || feeds.is_empty() {
        eprintln!(
            "WebSocket coverage degraded: confirmed_shards={}/{}, confirmed_accounts={}; RPC exact quotes remain enabled for {} queued routes",
            feeds.len(),
            expected_ws_shards,
            ws_account_keys.len(),
            candidates.len()
        );
    } else {
        eprintln!(
            "WebSocket service ready: confirmed_accounts={}, connected_shards={}, shard_size={}, cluster={}",
            ws_account_keys.len(),
            feeds.len(),
            ws_shard_size,
            cluster
        );
    }

    let mut pool_keys: HashSet<Pubkey> = pools.iter().map(|pool| pool.key).collect();
    let mut pool_slots: HashMap<Pubkey, u64> = HashMap::new();
    let mut ws_notifications = 0usize;
    let mut ws_clock_account_notifications = 0usize;
    let mut ws_pool_account_notifications = 0usize;
    let mut ws_vault_account_notifications = 0usize;
    let mut ws_bin_array_account_notifications = 0usize;
    let mut ws_tick_array_account_notifications = 0usize;
    let mut ws_other_dependency_account_notifications = 0usize;
    let mut ws_pool_accounts_with_update = HashSet::new();
    let mut ws_vault_accounts_with_update = HashSet::new();
    let mut ws_bin_array_accounts_with_update = HashSet::new();
    let mut ws_tick_array_accounts_with_update = HashSet::new();
    let mut ws_dependency_account_notifications = 0usize;
    let mut ws_account_update_counts: HashMap<Pubkey, usize> = HashMap::new();
    let mut ws_slot_notifications = 0usize;
    let mut ws_connected_events = 0usize;
    let mut ws_disconnect_events = 0usize;
    let mut ws_reconnect_pending = false;
    let mut ws_head_slot = 0u64;
    let mut last_slot_advance_at = Instant::now();
    let mut slot_stall_warned = false;
    const SLOT_STALL_WARN_SECS: u64 = 30;
    let mut exact_route_reevaluations = 0usize;
    let mut queued_exact_quotes = 0usize;
    let mut websocket_triggered_route_refreshes = 0usize;
    let mut ws_route_trigger_events = 0usize;
    let mut ws_routes_marked_dirty = 0usize;
    let mut ws_coalesced_dirty_marks = 0usize;
    let mut final_http_routes_marked_dirty = 0usize;
    let mut final_http_routes_coalesced_dirty_marks = 0usize;
    let mut deferred_route_queue_depth_accumulator = 0usize;
    let mut ws_max_event_batch = 0usize;
    let mut ws_loop_iterations = 0usize;
    // Queue wait and actual quote duration are separate metrics. The old
    // latency metric measured dirty-queue age, not the quote's execution time.
    let mut reevaluation_latency_samples_us = Vec::new();
    let mut reevaluation_duration_samples_us = Vec::new();
    let mut feed_healthy = ws_feed_set_is_healthy(
        feeds.len(),
        feeds.iter().all(SolanaWebSocketProvider::is_healthy),
    );
    let mut last_account_store_recovery: Option<Instant> = None;
    let mut watch_cutoff_reconciled = false;
    let mut dirty_routes: BTreeSet<usize> = (0..candidates.len()).collect();
    let mut dead_pools: HashMap<Pubkey, Instant> = HashMap::new();
    let mut dead_pool_skipped_reevals = 0usize;
    let mut next_dirty_route_cursor = 0usize;
    let mut route_revisions = vec![0u64; candidates.len()];
    let mut route_latest_update_slots = vec![0u64; candidates.len()];
    let mut in_flight_routes = HashSet::<usize>::new();
    let mut stale_quote_results = 0usize;
    let mut quote_results_accepted_by_revision = 0usize;
    let mut quote_results_accepted_by_newer_snapshot_slot = 0usize;
    let mut quote_jobs_submitted = 0usize;
    let mut stale_quote_routes = BTreeSet::<usize>::new();
    let mut post_deadline_retry_routes = BTreeSet::<usize>::new();
    let mut post_deadline_retry_attempted = HashSet::<usize>::new();
    let startup_dirty_at = Instant::now();
    let mut dirty_since: HashMap<usize, Instant> = dirty_routes
        .iter()
        .map(|route| (*route, startup_dirty_at))
        .collect();
    let mut event_priority_routes = HashSet::<usize>::new();
    let mut last_health_log = Instant::now();
    let provider_quotas: Vec<Value> = ws_urls
        .iter()
        .map(|url| match documented_quota(url) {
            Some(quota) => serde_json::json!({
                "endpoint": arb_provider::probe::redact_url(url),
                "documented_req_per_sec": quota.req_per_sec,
                "monthly_units": quota.monthly_units,
                "documented_ws_connections": quota.ws_connections,
                "source": quota.source,
            }),
            None => serde_json::json!({
                "endpoint": arb_provider::probe::redact_url(url),
                "documented_req_per_sec": Value::Null,
                "monthly_units": "unverified",
                "documented_ws_connections": Value::Null,
                "source": Value::Null,
            }),
        })
        .collect();
    println!(
        "{}",
        serde_json::json!({
            "event": "scanner_started",
            "timestamp_unix_ns": now_unix_ns(),
            "cluster": cluster,
        "base_currency": report_base_currency,
        "base_currency_mode": if sol_base_only { "WSOL loan mint, exact 1:1 SOL" } else { "multi-mint loan currency" },
            "candidate_routes": candidates.len(),
            "evaluated_routes": 0,
            "pending_exact_quote_routes": dirty_routes.len(),
            "schedulable_route_count": schedulable_route_count,
            "route_quote_path": "single_dirty_route_queue",
            "inventory_coverage": inventory_coverage,
            "ws_accounts": ws_account_keys.len(),
            "ws_account_budget": ws_account_budget,
            "ws_shards": feeds.len(),
            "ws_shard_size": ws_shard_size,
            "weighted_ws_sharding": weighted_sharding,
            "provider_quotas": provider_quotas,
            "inventory_rescan_seconds": rescan_seconds
        })
    );
    let deadline = Instant::now() + Duration::from_secs(watch_seconds);
    // Hard cap for the drain phase. A frozen WS slot is expected after a
    // finite watch cutoff because no further WS revisions are applied; the
    // HTTP-only queue drain therefore terminates on this independent deadline.
    let final_drain_timeout_seconds = configured_final_drain_timeout_seconds();
    let hard_deadline = deadline + Duration::from_secs(final_drain_timeout_seconds);
    let mut next_rescan = Instant::now() + Duration::from_secs(rescan_seconds);
    let websocket_watch_started_at = Instant::now();

    // The finite watch cutoff stops new inventory scans and WS invalidations.
    // Drain every pre-cutoff dirty candidate, then allow at most one stale-result
    // retry per route so the final report does not silently omit queued routes.
    while watch_seconds == 0
        || Instant::now() < deadline
        || (Instant::now() < hard_deadline
            && (!dirty_routes.is_empty()
                || !in_flight_routes.is_empty()
                || !stale_quote_routes.is_empty()
                || !post_deadline_retry_routes.is_empty()))
    {
        ws_loop_iterations += 1;
        let slot_stall_elapsed = last_slot_advance_at.elapsed();
        if (watch_seconds == 0 || Instant::now() < deadline)
            && !slot_stall_warned
            && slot_stall_elapsed >= Duration::from_secs(SLOT_STALL_WARN_SECS)
        {
            slot_stall_warned = true;
            eprintln!(
                "WebSocket slot stall detected during active watch: head_slot={ws_head_slot} stalled_secs={} feed_healthy={feed_healthy}",
                slot_stall_elapsed.as_secs()
            );
        }
        if !targeted_mainnet_inventory
            && (watch_seconds == 0 || Instant::now() < deadline)
            && Instant::now() >= next_rescan
        {
            let (mut fresh_pools, fresh_reserves) = if cluster == "devnet" {
                discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?
            } else {
                let damm_adapter = damm
                    .as_ref()
                    .ok_or("Mainnet DAMM v2 adapter is not configured")?;
                discover_mainnet_inventory(
                    &rpc_urls,
                    &dlmm,
                    &clmm,
                    &cpmm,
                    damm_adapter,
                    &flash_source,
                )?
            };
            fresh_pools.sort_by_key(|pool| (pool.dex, pool.key));
            fresh_pools.dedup_by_key(|pool| pool.key);
            let fresh_best =
                select_active_kamino_reserves(&rpc_urls, &fresh_reserves, &flash_source)?;
            inventory_coverage = serde_json::json!({
                "complete": true,
                "source": format!("{cluster}-onchain-program-account-discovery"),
                "full_live_program_discovery_performed": true,
                "pool_count": fresh_pools.len(),
                "reserve_count": fresh_reserves.len(),
                "active_reserve_accounts": fresh_best.len(),
                "active_loan_mints": unique_loanable_mint_count(&fresh_best),
                "dex_coverage": ["Meteora-DLMM", "DAMM-V2", "Raydium-CLMM", "Raydium-CPMM"],
                "exact_quote_live_state_revalidation": true
            });
            if let Some(path) = std::env::var("SCAN_EXPORT_INVENTORY_FILE")
                .ok()
                .filter(|path| !path.trim().is_empty())
            {
                let export_pools = fresh_pools
                    .iter()
                    .map(|pool| crate::universe::InventoryPool {
                        key: pool.key,
                        mint_x: pool.mint_x,
                        mint_y: pool.mint_y,
                        dex: pool.dex.to_string(),
                        rank: pool.rank,
                    })
                    .collect::<Vec<_>>();
                let mut export_reserves = fresh_best
                    .values()
                    .map(|reserve| crate::universe::InventoryReserve {
                        key: reserve.key,
                        mint: reserve.mint,
                    })
                    .collect::<Vec<_>>();
                export_reserves.sort_by_key(|reserve| (reserve.mint, reserve.key));
                crate::universe::write_inventory_snapshot(
                    path.trim(),
                    &format!("{cluster}-onchain-program-account-discovery"),
                    &cluster,
                    &export_pools,
                    &export_reserves,
                )?;
                eprintln!(
                    "{cluster} inventory refresh export complete: pools={}, active_reserves={}, path={}",
                    export_pools.len(),
                    export_reserves.len(),
                    path.trim()
                );
            }
            let fresh_strategy_reserves =
                strategy_reserves_for_base_currency(&fresh_best, sol_base_only)?;
            let fresh_wsol_reserve = if sol_base_only {
                None
            } else {
                select_wsol_price_reserve(&rpc_urls, &fresh_reserves, &flash_source)?
            };
            let (fresh_strategy_pools, _) =
                strategy_pools_for_base_currency(fresh_pools, sol_base_only);
            let (fresh_pools, _) = if sol_base_only {
                select_route_universe(fresh_strategy_pools, per_dex_limit)
            } else {
                select_monitored_pools(
                    fresh_strategy_pools,
                    &fresh_strategy_reserves,
                    per_dex_limit,
                )
            };
            let (mut fresh_candidates, _) = build_global_candidates(
                &fresh_pools,
                &fresh_strategy_reserves,
                fresh_wsol_reserve,
                max_route_hops,
                max_route_candidates,
                max_cycles_per_reserve,
            );
            prioritize_candidates_with_reserves(&mut fresh_candidates, &fresh_strategy_reserves);

            // Expand the live pool-state watch set on every successful
            // inventory refresh, while preserving half the WS budget for
            // dynamic TickArray/BinArray route dependencies.
            let rescan_pool_watch_limit =
                speculative_pool_watch_subscription_limit(effective_ws_subscription_limit);
            for pool in &fresh_pools {
                pool_keys.insert(pool.key);
                pool_vaults_by_key.insert(pool.key, (pool.vault_x, pool.vault_y));
                for key in [pool.key, pool.vault_x, pool.vault_y] {
                    if key == Pubkey::default() {
                        continue;
                    }
                    pool_universe_watch_keys.insert(key);
                    if subscribed_keys.contains(&key) {
                        continue;
                    }
                    if !feed_healthy {
                        ws_subscription_keys_skipped.insert(key);
                        continue;
                    }
                    if !try_queue_ws_account_key(
                        key,
                        &mut ws_account_keys,
                        &mut subscribed_keys,
                        rescan_pool_watch_limit,
                    ) {
                        ws_subscription_keys_skipped.insert(key);
                        continue;
                    }
                    if let Some(shard_index) = try_subscribe_ws_account_key(
                        key,
                        &ws_urls,
                        weighted_sharding,
                        &mut ws_rotation,
                        ws_shard_size,
                        ws_max_connections,
                        &mut feeds,
                        &mut feed_shard_sizes,
                    ) {
                        ws_shard_by_key.insert(key, shard_index);
                    } else {
                        subscribed_keys.remove(&key);
                        ws_account_keys.retain(|queued| *queued != key);
                        ws_subscription_keys_skipped.insert(key);
                    }
                }
            }

            let mut known_candidate_identities = candidates
                .iter()
                .map(rescan_candidate_identity)
                .collect::<HashSet<_>>();
            let mut added = 0usize;
            for candidate in fresh_candidates {
                if candidates.len() >= max_route_candidates {
                    break;
                }
                if !known_candidate_identities.insert(rescan_candidate_identity(&candidate)) {
                    continue;
                }
                let route_index = candidates.len();
                let evaluation = serde_json::json!({
                    "status": "awaiting_exact_quote",
                    "reason": "new_inventory_route_queued_for_the_unified_route_evaluation_queue",
                    "loan_mint": candidate.loan_mint,
                    "pool_a": candidate.pool_a,
                    "pool_b": candidate.pool_b
                });
                let mut monitored = route_monitor_keys(&candidate, &evaluation);
                for hop in &candidate.route_hops {
                    if let Some((vault_x, vault_y)) = pool_vaults_by_key.get(&hop.pool) {
                        for vault in [*vault_x, *vault_y] {
                            if vault != Pubkey::default() {
                                monitored.insert(vault);
                            }
                        }
                    }
                }
                let mut candidate_monitor_complete = true;
                let mut ordered_monitored_keys = monitored.iter().copied().collect::<Vec<_>>();
                ordered_monitored_keys.sort_unstable();
                let additional = ordered_monitored_keys
                    .iter()
                    .filter(|key| !subscribed_keys.contains(*key))
                    .count();
                let can_subscribe_route = feed_healthy
                    && ws_account_keys.len().saturating_add(additional)
                        <= effective_ws_subscription_limit;
                if can_subscribe_route {
                    for key in &ordered_monitored_keys {
                        if subscribed_keys.contains(key) {
                            continue;
                        }
                        if !try_queue_ws_account_key(
                            *key,
                            &mut ws_account_keys,
                            &mut subscribed_keys,
                            effective_ws_subscription_limit,
                        ) {
                            candidate_monitor_complete = false;
                            ws_subscription_keys_skipped.insert(*key);
                            continue;
                        }
                        if let Some(shard_index) = try_subscribe_ws_account_key(
                            *key,
                            &ws_urls,
                            weighted_sharding,
                            &mut ws_rotation,
                            ws_shard_size,
                            ws_max_connections,
                            &mut feeds,
                            &mut feed_shard_sizes,
                        ) {
                            ws_shard_by_key.insert(*key, shard_index);
                        } else {
                            subscribed_keys.remove(key);
                            ws_account_keys.retain(|queued| queued != key);
                            candidate_monitor_complete = false;
                            ws_subscription_keys_skipped.insert(*key);
                        }
                    }
                } else {
                    candidate_monitor_complete = false;
                    for key in &ordered_monitored_keys {
                        if !subscribed_keys.contains(key) {
                            ws_subscription_keys_skipped.insert(*key);
                        }
                    }
                }
                for key in monitored
                    .iter()
                    .filter(|key| subscribed_keys.contains(*key))
                {
                    let routes = account_routes.entry(*key).or_default();
                    if !routes.contains(&route_index) {
                        routes.push(route_index);
                    }
                }
                pool_keys.extend(candidate.route_hops.iter().map(|hop| hop.pool));
                let monitor_complete = candidate_monitor_complete
                    && monitored.iter().all(|key| subscribed_keys.contains(key));
                route_monitor_accounts.push(monitored);
                route_monitor_complete.push(monitor_complete);
                log_route_event(
                    "inventory_route_queued",
                    route_index,
                    ws_head_slot,
                    &evaluation,
                );
                candidates.push(candidate);
                route_revisions.push(0);
                route_latest_update_slots.push(0);
                exact_evaluations.push(evaluation);
                schedulable_route_count = candidates.len();
                let (marked, _) = mark_routes_dirty(
                    std::iter::once(route_index),
                    &mut dirty_routes,
                    &mut dirty_since,
                    Instant::now(),
                );
                ws_routes_marked_dirty += marked;
                added += 1;
            }
            println!(
                "{}",
                serde_json::json!({
                    "event": "inventory_rescan_complete",
                    "timestamp_unix_ns": now_unix_ns(),
                    "pool_count": fresh_pools.len(),
                    "new_routes": added,
                    "total_routes": candidates.len(),
                    "ws_accounts": ws_account_keys.len(),
                    "ws_shards": feeds.len()
                })
            );
            next_rescan = Instant::now() + Duration::from_secs(rescan_seconds);
        }
        // Drain a bounded burst from every shard. Repeated updates coalesce
        // into one refresh per affected route without starving other shards.
        let mut events = Vec::with_capacity(512);
        for (shard_index, feed) in feeds.iter_mut().enumerate() {
            let timeout = if shard_index == 0 {
                // Poll worker completions frequently while quotes are running;
                // otherwise retain the lower-CPU idle wait.
                Duration::from_millis(if in_flight_routes.is_empty() { 50 } else { 3 })
            } else {
                Duration::ZERO
            };
            let first_event = match feed.next_event(timeout) {
                Ok(event) => event,
                Err(error) => {
                    ws_disconnect_events += 1;
                    ws_reconnect_pending = true;
                    observed_ws_account_keys
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    pool_slots.clear();
                    let mut safe_error = error.to_string();
                    for endpoint in &ws_urls {
                        safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                    }
                    eprintln!(
                        "WebSocket shard {shard_index} read failed: {safe_error}; RPC route queue continues"
                    );
                    continue;
                }
            };
            if let Some(event) = first_event {
                events.push(event);
                for _ in 1..256 {
                    match feed.next_event(Duration::ZERO) {
                        Ok(Some(event)) => events.push(event),
                        Ok(None) => break,
                        Err(error) => {
                            ws_disconnect_events += 1;
                            ws_reconnect_pending = true;
                            observed_ws_account_keys
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clear();
                            pool_slots.clear();
                            let mut safe_error = error.to_string();
                            for endpoint in &ws_urls {
                                safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                            }
                            eprintln!(
                                "WebSocket shard {shard_index} event drain failed: {safe_error}; RPC route queue continues"
                            );
                            break;
                        }
                    }
                }
            }
        }
        ws_max_event_batch = ws_max_event_batch.max(events.len());
        // The finite watch window is the state-ingestion boundary. Once it
        // closes, drain buffered notifications without applying new revisions;
        // the final HTTP quote snapshots must reconcile against the last
        // observed dependency slot instead of chasing a moving WS head forever.
        let watch_expired = watch_seconds > 0 && Instant::now() >= deadline;
        if watch_expired {
            // No more WS events are applied after the finite watch window.
            // Disable the live snapshot path before final RPC reconciliation.
            account_store.set_live_feed_active(false);
            events.clear();
            if !watch_cutoff_reconciled {
                watch_cutoff_reconciled = true;
                if !account_store.is_uncertain() {
                    let route_count = exact_evaluations.len();
                    let cutoff_slot = account_store.head_slot();
                    invalidate_route_evaluations(
                        &mut exact_evaluations,
                        0..route_count,
                        "watch_cutoff_http_final_pass",
                    );
                    record_route_update_slots(
                        0..route_count,
                        cutoff_slot,
                        &mut route_latest_update_slots,
                    );
                    bump_route_revisions(0..route_count, &mut route_revisions);
                    let (marked, coalesced) = mark_routes_dirty(
                        0..route_count,
                        &mut dirty_routes,
                        &mut dirty_since,
                        Instant::now(),
                    );
                    final_http_routes_marked_dirty += marked;
                    final_http_routes_coalesced_dirty_marks += coalesced;
                    eprintln!(
                        "watch cutoff: queued final HTTP-only route pass: routes={route_count}, marked={marked}, coalesced={coalesced}, watermark_slot={cutoff_slot}"
                    );
                }
            }
        }
        for event in events {
            match event {
                FeedEvent::Account(update) => {
                    if let Err(error) = account_store.apply(update.clone()) {
                        account_store.mark_uncertain_external(format!(
                            "WebSocket account update rejected: {error}"
                        ));
                        feed_healthy = false;
                    } else {
                        // A subscription ACK is not an account snapshot. Mark a
                        // key as WS-observed only after its actual payload was
                        // accepted by AccountStore.
                        observed_ws_account_keys
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(update.pubkey);
                    }
                    ws_notifications += 1;
                    *ws_account_update_counts.entry(update.pubkey).or_default() += 1;
                    ws_head_slot = ws_head_slot.max(update.slot);
                    match classify_ws_account_update_role(
                        update.pubkey,
                        update.owner,
                        &update.data,
                        &pool_keys,
                    ) {
                        WsAccountUpdateRole::ClockSysvar => {
                            ws_clock_account_notifications += 1;
                        }
                        WsAccountUpdateRole::PoolState => {
                            ws_pool_account_notifications += 1;
                            ws_pool_accounts_with_update.insert(update.pubkey);
                            pool_slots.insert(update.pubkey, update.slot);
                        }
                        WsAccountUpdateRole::Vault => {
                            ws_vault_account_notifications += 1;
                            ws_vault_accounts_with_update.insert(update.pubkey);
                        }
                        WsAccountUpdateRole::BinArray => {
                            ws_bin_array_account_notifications += 1;
                            ws_bin_array_accounts_with_update.insert(update.pubkey);
                        }
                        WsAccountUpdateRole::TickArray => {
                            ws_tick_array_account_notifications += 1;
                            ws_tick_array_accounts_with_update.insert(update.pubkey);
                        }
                        WsAccountUpdateRole::OtherDependency => {
                            ws_other_dependency_account_notifications += 1;
                        }
                    }
                    if let Some(routes) = account_routes.get(&update.pubkey) {
                        ws_dependency_account_notifications += 1;
                        ws_route_trigger_events += routes.len();
                        let routes_to_refresh = invalidate_route_evaluations_for_update(
                            &mut exact_evaluations,
                            routes.iter().copied(),
                            update.slot,
                            "websocket_account_update",
                        );
                        record_route_update_slots(
                            routes.iter().copied(),
                            update.slot,
                            &mut route_latest_update_slots,
                        );
                        bump_route_revisions(routes.iter().copied(), &mut route_revisions);
                        let (marked, coalesced) = mark_routes_dirty(
                            routes_to_refresh.iter().copied(),
                            &mut dirty_routes,
                            &mut dirty_since,
                            Instant::now(),
                        );
                        event_priority_routes.extend(routes_to_refresh);
                        ws_routes_marked_dirty += marked;
                        ws_coalesced_dirty_marks += coalesced;
                    }
                }
                FeedEvent::AccountBatch(updates) => {
                    let batch_applied = match account_store.apply_batch(updates.iter().cloned()) {
                        Ok(()) => true,
                        Err(error) => {
                            account_store.mark_uncertain_external(format!(
                                "WebSocket account batch rejected: {error}"
                            ));
                            feed_healthy = false;
                            false
                        }
                    };
                    if batch_applied {
                        // Only actual, successfully applied account payloads
                        // qualify a dependency for the live snapshot path.
                        let mut observed = observed_ws_account_keys
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        observed.extend(updates.iter().map(|update| update.pubkey));
                    }
                    for update in updates {
                        ws_notifications += 1;
                        *ws_account_update_counts.entry(update.pubkey).or_default() += 1;
                        ws_head_slot = ws_head_slot.max(update.slot);
                        match classify_ws_account_update_role(
                            update.pubkey,
                            update.owner,
                            &update.data,
                            &pool_keys,
                        ) {
                            WsAccountUpdateRole::ClockSysvar => {
                                ws_clock_account_notifications += 1;
                            }
                            WsAccountUpdateRole::PoolState => {
                                ws_pool_account_notifications += 1;
                                ws_pool_accounts_with_update.insert(update.pubkey);
                                pool_slots.insert(update.pubkey, update.slot);
                            }
                            WsAccountUpdateRole::Vault => {
                                ws_vault_account_notifications += 1;
                                ws_vault_accounts_with_update.insert(update.pubkey);
                            }
                            WsAccountUpdateRole::BinArray => {
                                ws_bin_array_account_notifications += 1;
                                ws_bin_array_accounts_with_update.insert(update.pubkey);
                            }
                            WsAccountUpdateRole::TickArray => {
                                ws_tick_array_account_notifications += 1;
                                ws_tick_array_accounts_with_update.insert(update.pubkey);
                            }
                            WsAccountUpdateRole::OtherDependency => {
                                ws_other_dependency_account_notifications += 1;
                            }
                        }
                        if let Some(routes) = account_routes.get(&update.pubkey) {
                            ws_dependency_account_notifications += 1;
                            ws_route_trigger_events += routes.len();
                            let routes_to_refresh = invalidate_route_evaluations_for_update(
                                &mut exact_evaluations,
                                routes.iter().copied(),
                                update.slot,
                                "websocket_account_batch_update",
                            );
                            record_route_update_slots(
                                routes.iter().copied(),
                                update.slot,
                                &mut route_latest_update_slots,
                            );
                            bump_route_revisions(routes.iter().copied(), &mut route_revisions);
                            let (marked, coalesced) = mark_routes_dirty(
                                routes_to_refresh.iter().copied(),
                                &mut dirty_routes,
                                &mut dirty_since,
                                Instant::now(),
                            );
                            event_priority_routes.extend(routes_to_refresh);
                            ws_routes_marked_dirty += marked;
                            ws_coalesced_dirty_marks += coalesced;
                        }
                    }
                }
                FeedEvent::Slot { slot } => {
                    // slotSubscribe reports the processed head, while account
                    // subscriptions are confirmed. Do not mix these commitment
                    // levels in AccountStore's confirmed snapshot watermark.
                    ws_slot_notifications += 1;
                    if slot > ws_head_slot {
                        ws_head_slot = slot;
                        last_slot_advance_at = Instant::now();
                        slot_stall_warned = false;
                    }
                }
                FeedEvent::Disconnected { provider, reason } => {
                    account_store.mark_uncertain_external(format!(
                        "WebSocket provider {provider} disconnected: {reason}"
                    ));
                    feed_healthy = false;
                    ws_disconnect_events += 1;
                    ws_reconnect_pending = true;
                    // A disconnect breaks continuity. Do not use pre-gap WS
                    // payloads as evidence for the new live snapshot epoch.
                    observed_ws_account_keys
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    // Do not compare pre-gap WS account slots with updates
                    // received after reconnect.
                    pool_slots.clear();
                    eprintln!(
                        "WebSocket shard disconnected ({provider}): {reason}; pausing route refresh"
                    );
                }

                FeedEvent::Connected { provider } => {
                    ws_connected_events += 1;
                    // Initial route quotes were taken immediately before the
                    // subscriptions were established. Re-quote everything
                    // only after a real disconnect/reconnect gap.
                    if ws_reconnect_pending {
                        let quoteable_route_count = exact_evaluations.len();
                        invalidate_route_evaluations(
                            &mut exact_evaluations,
                            0..quoteable_route_count,
                            "websocket_reconnect_gap",
                        );
                        record_route_update_slots(
                            0..quoteable_route_count,
                            ws_head_slot,
                            &mut route_latest_update_slots,
                        );
                        bump_route_revisions(0..quoteable_route_count, &mut route_revisions);
                        let (marked, coalesced) = mark_routes_dirty(
                            0..quoteable_route_count,
                            &mut dirty_routes,
                            &mut dirty_since,
                            Instant::now(),
                        );
                        ws_routes_marked_dirty += marked;
                        ws_coalesced_dirty_marks += coalesced;
                        ws_reconnect_pending = false;
                    }
                    eprintln!("WebSocket shard connected: {provider}");
                }
                FeedEvent::ProgramLogs { .. } => {
                    // Telemetry only; scanner state is driven by account updates
                    // and slot heartbeats.
                }
            }
        }

        let shard_confirmation = feeds
            .iter()
            .zip(feed_shard_sizes.iter())
            .map(|(feed, shard_size)| {
                (
                    feed.is_healthy() && feed.confirmed_subscription_count() == *shard_size,
                    *shard_size,
                )
            })
            .collect::<Vec<_>>();
        let confirmed_subscription_keys =
            confirmed_ws_subscription_keys(&ws_account_keys, &shard_confirmation);
        let all_subscriptions_confirmed =
            confirmed_subscription_keys.len() == ws_account_keys.len();
        // Subscription ACK coverage is kept separate from actual account
        // payload observation. observed_ws_account_keys is populated only by
        // FeedEvent::Account/AccountBatch above.
        // The watch deadline stops admitting new live work; it must not
        // mark a still-connected feed unhealthy while the final quote queue
        // drains. Keep the last coherent account view usable until the hard
        // drain deadline, and recover it after reconnects during that period.
        let all_feeds_healthy = feed_set_ready_for_quote_drain(
            feeds.len(),
            feeds.iter().all(SolanaWebSocketProvider::is_healthy),
            all_subscriptions_confirmed,
        );

        // During the active watch window, an uncertain account store may
        // recover only after every WS shard and subscription is healthy.
        // After the watch cutoff no new WS revisions are applied, so a small
        // coherent HTTP watermark snapshot is sufficient to re-establish the
        // store. Each route then gets its own complete same-provider/same-slot
        // HTTP snapshot before exact quoting, even if a WS socket stays down.
        if should_recover_account_store(
            watch_expired,
            all_feeds_healthy,
            feed_healthy,
            account_store.is_uncertain(),
        ) && last_account_store_recovery
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
        {
            last_account_store_recovery = Some(Instant::now());
            let mut recovered_slot = None;
            match recover_account_store_watermark(
                &rpc_urls,
                &ws_account_keys,
                &account_store,
                max_staleness_slots,
            ) {
                Ok((anchor_accounts, slot)) => {
                    last_account_store_recovery = None;
                    account_store.set_live_feed_active(all_feeds_healthy && !watch_expired);
                    recovered_slot = Some(slot);
                    eprintln!(
                        "AccountStore watermark recovered from coherent HTTP anchor snapshot: anchor_accounts={anchor_accounts}, slot={slot}, live_ws_active={}",
                        all_feeds_healthy && !watch_expired
                    );
                }
                Err(error) => {
                    account_store.set_live_feed_active(false);
                    account_store.mark_uncertain_external(format!(
                        "AccountStore HTTP watermark recovery failed: {error}"
                    ));
                    eprintln!("AccountStore HTTP watermark recovery failed: {error}");
                }
            }
            if let Some(recovered_slot) = recovered_slot {
                let quoteable_route_count = exact_evaluations.len();
                invalidate_route_evaluations(
                    &mut exact_evaluations,
                    0..quoteable_route_count,
                    "account_store_recovered",
                );
                record_route_update_slots(
                    0..quoteable_route_count,
                    recovered_slot,
                    &mut route_latest_update_slots,
                );
                bump_route_revisions(0..quoteable_route_count, &mut route_revisions);
                let (marked, coalesced) = mark_routes_dirty(
                    0..quoteable_route_count,
                    &mut dirty_routes,
                    &mut dirty_since,
                    Instant::now(),
                );
                final_http_routes_marked_dirty += marked;
                final_http_routes_coalesced_dirty_marks += coalesced;
                eprintln!(
                    "AccountStore reconciled; queued final HTTP route pass (watch_expired={watch_expired}, all_ws_healthy={all_feeds_healthy}, watermark_slot={recovered_slot}, marked={marked}, coalesced={coalesced})"
                );
            }
        }
        let live_feed_active = all_feeds_healthy && !watch_expired && !account_store.is_uncertain();
        account_store.set_live_feed_active(live_feed_active);
        feed_healthy = all_feeds_healthy && !account_store.is_uncertain();
        if last_health_log.elapsed() >= Duration::from_secs(30) {
            println!(
                "{}",
                serde_json::json!({
                    "event": "scanner_heartbeat",
                    "timestamp_unix_ns": now_unix_ns(),
                    "healthy_ws_shards": feeds.iter().filter(|feed| feed.is_healthy()).count(),
                    "ws_shards": feeds.len(),
                    "ws_accounts": ws_account_keys.len(),
                    "ws_notifications": ws_notifications,
                    "ws_clock_account_notifications": ws_clock_account_notifications,
                    "ws_pool_account_notifications": ws_pool_account_notifications,
                    "ws_pool_accounts_with_update": ws_pool_accounts_with_update.len(),
                    "ws_vault_account_notifications": ws_vault_account_notifications,
                    "ws_vault_accounts_with_update": ws_vault_accounts_with_update.len(),
                    "ws_bin_array_account_notifications": ws_bin_array_account_notifications,
                    "ws_bin_array_accounts_with_update": ws_bin_array_accounts_with_update.len(),
                    "ws_tick_array_account_notifications": ws_tick_array_account_notifications,
                    "ws_tick_array_accounts_with_update": ws_tick_array_accounts_with_update.len(),
                    "ws_other_dependency_account_notifications": ws_other_dependency_account_notifications,
                    "ws_dependency_account_notifications": ws_dependency_account_notifications,
                    "ws_slot_notifications": ws_slot_notifications,
                    "ws_connected_events": ws_connected_events,
                    "ws_disconnect_events": ws_disconnect_events,
                    "ws_account_subscription_requests_accepted": ws_account_keys.len(),
                    "ws_account_subscriptions_confirmed": feeds
                        .iter()
                        .map(SolanaWebSocketProvider::confirmed_subscription_count)
                        .sum::<usize>(),
                    "ws_account_subscription_acks": feeds
                        .iter()
                        .map(SolanaWebSocketProvider::confirmed_subscription_count)
                        .sum::<usize>(),
                    "ws_route_trigger_events": ws_route_trigger_events,
                    "routes_marked_dirty": ws_routes_marked_dirty,
                    "coalesced_dirty_marks": ws_coalesced_dirty_marks,
                    "dirty_routes": dirty_routes.len(),
                    "in_flight_routes": in_flight_routes.len(),
                    "quote_worker_queued_jobs": quote_workers.queued_jobs(),
                    "quote_worker_queued_results": quote_workers.queued_results(),
                    "quote_jobs_submitted": quote_jobs_submitted,
                    "quote_results_accepted_by_revision": quote_results_accepted_by_revision,
                    "quote_results_accepted_by_newer_snapshot_slot": quote_results_accepted_by_newer_snapshot_slot,
                    "stale_quote_results_discarded": stale_quote_results,
                    "stale_quote_routes_pending_retry": stale_quote_routes.len(),
                    "post_deadline_retry_queue": post_deadline_retry_routes.len(),
                    "deferred_route_queue_depth_accumulator": deferred_route_queue_depth_accumulator,
                    "exact_route_reevaluations": exact_route_reevaluations,
                    "queued_exact_quotes": queued_exact_quotes,
                    "websocket_triggered_route_refreshes": websocket_triggered_route_refreshes,
                    "incomplete_route_monitor_count": route_monitor_complete.iter().filter(|complete| !**complete).count(),
                    "max_event_batch": ws_max_event_batch,
                    "loop_iterations": ws_loop_iterations,
                    "reevaluation_latency_sample_count": reevaluation_latency_samples_us.len(),
                    "reevaluation_latency_sample_window": "last_up_to_4096_route_evaluations",
                    "reevaluation_latency_p50_us": latency_percentile_us(&reevaluation_latency_samples_us, 50),
                    "reevaluation_latency_p95_us": latency_percentile_us(&reevaluation_latency_samples_us, 95),
                    "reevaluation_latency_p99_us": latency_percentile_us(&reevaluation_latency_samples_us, 99),
                    "reevaluation_duration_p50_us": latency_percentile_us(&reevaluation_duration_samples_us, 50),
                    "reevaluation_duration_p95_us": latency_percentile_us(&reevaluation_duration_samples_us, 95),
                    "head_slot": ws_head_slot
                })
            );
            last_health_log = Instant::now();
        }
        // Harvest completed quotes without blocking the event loop. Account
        // updates may invalidate an in-flight result; such results are dropped
        // and the route remains dirty for a fresh coherent snapshot.
        let mut evaluated_batch = Vec::new();
        while let Ok(result) = quote_workers.try_result() {
            in_flight_routes.remove(&result.route_index);
            let result_quote_slot = result.evaluation.get("quote_slot").and_then(Value::as_u64);
            let result_accounts_same_slot = result
                .evaluation
                .get("all_quote_accounts_same_slot")
                .and_then(Value::as_bool);
            let result_freshness = quote_result_freshness(
                &route_revisions,
                &route_latest_update_slots,
                result.route_index,
                result.revision,
                result_quote_slot,
                result_accounts_same_slot,
            );
            if let Some(freshness) = result_freshness {
                match freshness {
                    QuoteResultFreshness::CurrentRevision => {
                        quote_results_accepted_by_revision =
                            quote_results_accepted_by_revision.saturating_add(1);
                    }
                    QuoteResultFreshness::NewerCoherentSnapshot => {
                        quote_results_accepted_by_newer_snapshot_slot =
                            quote_results_accepted_by_newer_snapshot_slot.saturating_add(1);
                    }
                }
                // A changed revision is accepted only after a strictly newer
                // coherent HTTP snapshot includes the latest WS dependency state.
                dirty_routes.remove(&result.route_index);
                stale_quote_routes.remove(&result.route_index);
                evaluated_batch.push((result.route_index, result.evaluation, result.duration_us));
            } else {
                stale_quote_results = stale_quote_results.saturating_add(1);
                let latest_update_slot = route_latest_update_slots
                    .get(result.route_index)
                    .copied()
                    .unwrap_or(0);
                let existing_quote_is_fresh = exact_evaluations
                    .get(result.route_index)
                    .is_some_and(|evaluation| {
                        route_quote_covers_update(evaluation, latest_update_slot)
                    });
                if !existing_quote_is_fresh {
                    invalidate_route_evaluations(
                        &mut exact_evaluations,
                        std::iter::once(result.route_index),
                        "quote_result_invalidated_by_newer_account_state",
                    );
                    let (marked, _) = mark_routes_dirty(
                        std::iter::once(result.route_index),
                        &mut dirty_routes,
                        &mut dirty_since,
                        Instant::now(),
                    );
                    ws_routes_marked_dirty = ws_routes_marked_dirty.saturating_add(marked);
                    if watch_seconds > 0 && Instant::now() >= deadline {
                        let retry_queued = queue_post_deadline_retry(
                            result.route_index,
                            &mut post_deadline_retry_attempted,
                            &mut post_deadline_retry_routes,
                        );
                        if !retry_queued {
                            // The single post-deadline retry was already used.
                            // Do not leave this route dirty or resubmit it again.
                            dirty_routes.remove(&result.route_index);
                            dirty_since.remove(&result.route_index);
                            if let Some(evaluation) = exact_evaluations.get_mut(result.route_index)
                            {
                                evaluation["status"] =
                                    serde_json::json!("quote_stale_retry_exhausted");
                                evaluation["reason"] = serde_json::json!(
                                    "quote snapshot did not advance beyond the latest dependency slot after one bounded retry"
                                );
                            }
                        }
                    } else {
                        stale_quote_routes.insert(result.route_index);
                    }
                }
            }
        }
        for (route_index, evaluation, evaluation_duration_us) in evaluated_batch {
            let Some(candidate) = candidates.get(route_index) else {
                continue;
            };
            if reevaluation_duration_samples_us.len() >= 4_096 {
                reevaluation_duration_samples_us.drain(..2_048);
            }
            reevaluation_duration_samples_us.push(evaluation_duration_us);
            if let Some(started) = dirty_since.remove(&route_index) {
                let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                if reevaluation_latency_samples_us.len() >= 4_096 {
                    reevaluation_latency_samples_us.drain(..2_048);
                }
                reevaluation_latency_samples_us.push(elapsed_us);
            }

            // Reconcile this route's live dependency set. Shared accounts and
            // pool-universe accounts stay subscribed; obsolete route-only keys
            // are released to keep the bounded WS subscription budget reusable.
            let mut monitored = route_monitor_keys(candidate, &evaluation);
            for hop in &candidate.route_hops {
                if let Some((vault_x, vault_y)) = pool_vaults_by_key.get(&hop.pool) {
                    for vault in [*vault_x, *vault_y] {
                        if vault != Pubkey::default() {
                            monitored.insert(vault);
                        }
                    }
                }
            }
            let previous_monitored = route_monitor_accounts
                .get(route_index)
                .cloned()
                .unwrap_or_default();
            let releasable_dependencies = release_unused_route_dependencies(
                route_index,
                &previous_monitored,
                &monitored,
                &mut account_routes,
                &pool_universe_watch_keys,
            );
            for key in releasable_dependencies {
                if subscribed_keys.contains(&key)
                    && !try_unsubscribe_ws_account_key(
                        key,
                        &mut feeds,
                        &mut feed_shard_sizes,
                        &mut ws_account_keys,
                        &mut subscribed_keys,
                        &mut ws_shard_by_key,
                    )
                {
                    // Failed unsubscriptions remain monitored: retaining the
                    // old route reference is safer than silently losing updates.
                    monitored.insert(key);
                    let routes = account_routes.entry(key).or_default();
                    if !routes.contains(&route_index) {
                        routes.push(route_index);
                    }
                }
            }
            let additional = monitored
                .iter()
                .filter(|key| !subscribed_keys.contains(*key))
                .count();
            let can_extend_route_monitor = feed_healthy
                && ws_account_keys.len().saturating_add(additional)
                    <= effective_ws_subscription_limit;
            let mut newly_discovered = Vec::new();
            let mut ordered_monitored_keys = monitored.iter().copied().collect::<Vec<_>>();
            ordered_monitored_keys.sort_unstable();
            if can_extend_route_monitor {
                for key in &ordered_monitored_keys {
                    if !subscribed_keys.contains(key) {
                        newly_discovered.push(*key);
                    }
                }
            } else {
                for key in &ordered_monitored_keys {
                    if !subscribed_keys.contains(key) {
                        ws_subscription_keys_skipped.insert(*key);
                    }
                }
            }
            for key in monitored
                .iter()
                .filter(|key| subscribed_keys.contains(*key))
            {
                let routes = account_routes.entry(*key).or_default();
                if !routes.contains(&route_index) {
                    routes.push(route_index);
                }
            }
            if let Some(complete) = route_monitor_complete.get_mut(route_index) {
                *complete = monitored.iter().all(|key| subscribed_keys.contains(key));
            }
            // Keep the per-route dependency closure in sync with newly selected
            // DLMM bins / CLMM tick arrays discovered by the latest exact quote.
            if let Some(route_keys) = route_monitor_accounts.get_mut(route_index) {
                *route_keys = monitored;
            }
            for key in newly_discovered {
                if subscribed_keys.contains(&key) {
                    continue;
                }
                if !feed_healthy
                    || !try_queue_ws_account_key(
                        key,
                        &mut ws_account_keys,
                        &mut subscribed_keys,
                        effective_ws_subscription_limit,
                    )
                {
                    route_monitor_complete[route_index] = false;
                    ws_subscription_keys_skipped.insert(key);
                    continue;
                }
                let Some(shard_index) = try_subscribe_ws_account_key(
                    key,
                    &ws_urls,
                    weighted_sharding,
                    &mut ws_rotation,
                    ws_shard_size,
                    ws_max_connections,
                    &mut feeds,
                    &mut feed_shard_sizes,
                ) else {
                    subscribed_keys.remove(&key);
                    ws_account_keys.retain(|queued| *queued != key);
                    route_monitor_complete[route_index] = false;
                    ws_subscription_keys_skipped.insert(key);
                    continue;
                };
                ws_shard_by_key.insert(key, shard_index);
                let routes = account_routes.entry(key).or_default();
                if !routes.contains(&route_index) {
                    routes.push(route_index);
                }
            }
            // Recompute after all quote-discovered bin/tick accounts have been
            // admitted. Computing this before the loop leaves the flag false
            // forever even when every dependency is successfully subscribed.
            if let (Some(complete), Some(required_keys)) = (
                route_monitor_complete.get_mut(route_index),
                route_monitor_accounts.get(route_index),
            ) {
                *complete = route_monitor_dependencies_accepted(required_keys, &subscribed_keys);
            }
            if evaluation.get("status").and_then(Value::as_str) == Some("quote_rejected") {
                let code = quote_rejection_reason_label(&evaluation);
                if is_dead_pool_rejection_code(&code) {
                    if let Some(reason) = route_rejection_reason(&evaluation) {
                        if let Some(pool) = dead_pool_pubkey_from_reason(&reason, candidate) {
                            let now = Instant::now();
                            let was_absent = dead_pools
                                .get(&pool)
                                .is_none_or(|expires_at| *expires_at <= now);
                            dead_pools.insert(pool, now + DEAD_POOL_TTL);
                            if was_absent {
                                eprintln!(
                                    "quarantined dead pool for {}s: pool={pool} code={code}",
                                    DEAD_POOL_TTL.as_secs()
                                );
                            }
                        }
                    }
                }
            }
            log_route_event("route_reevaluated", route_index, ws_head_slot, &evaluation);
            exact_evaluations[route_index] = evaluation;
            exact_route_reevaluations += 1;
        }

        // Submit new quotes without waiting. The queue and worker count are
        // bounded; in-flight routes cannot be submitted twice.
        let accepting_live_work = watch_seconds == 0 || Instant::now() < deadline;
        let dirty = if accepting_live_work {
            take_dirty_budget_preferring_events(
                &mut dirty_routes,
                &mut event_priority_routes,
                &in_flight_routes,
                max_reevals_per_tick,
                &mut next_dirty_route_cursor,
            )
        } else {
            for route_index in std::mem::take(&mut stale_quote_routes) {
                queue_post_deadline_retry(
                    route_index,
                    &mut post_deadline_retry_attempted,
                    &mut post_deadline_retry_routes,
                );
            }
            let mut retry_batch = take_dirty_budget_excluding(
                &mut post_deadline_retry_routes,
                &in_flight_routes,
                max_reevals_per_tick,
                &mut next_dirty_route_cursor,
            );
            for route_index in &retry_batch {
                dirty_routes.remove(route_index);
            }
            // Do not abandon initial candidates at the watch deadline. Drain
            // the existing dirty queue after higher-priority stale-result
            // retries, using the same bounded worker budget and fair cursor.
            let remaining_budget = max_reevals_per_tick.saturating_sub(retry_batch.len());
            if remaining_budget > 0 {
                retry_batch.extend(take_dirty_budget_excluding(
                    &mut dirty_routes,
                    &in_flight_routes,
                    remaining_budget,
                    &mut next_dirty_route_cursor,
                ));
            }
            retry_batch
        };
        if !dirty.is_empty() {
            deferred_route_queue_depth_accumulator =
                deferred_route_queue_depth_accumulator.saturating_add(dirty_routes.len());

            for (position, route_index) in dirty.iter().copied().enumerate() {
                let Some(candidate) = candidates.get(route_index).cloned() else {
                    continue;
                };
                if candidate_has_active_dead_pool(&candidate, &mut dead_pools, Instant::now()) {
                    dead_pool_skipped_reevals = dead_pool_skipped_reevals.saturating_add(1);
                    let _ = dead_pool_skipped_reevals;
                    continue;
                }
                let revision = route_revisions.get(route_index).copied().unwrap_or(0);
                let was_awaiting_exact_quote = exact_evaluations
                    .get(route_index)
                    .and_then(|evaluation| evaluation.get("status"))
                    .and_then(Value::as_str)
                    == Some("awaiting_exact_quote");
                let task = QuoteTask {
                    route_index,
                    revision,
                    candidate,
                };

                match quote_workers.try_submit(task) {
                    Ok(()) => {
                        in_flight_routes.insert(route_index);
                        if accepting_live_work {
                            stale_quote_routes.remove(&route_index);
                        }
                        quote_jobs_submitted = quote_jobs_submitted.saturating_add(1);
                        if was_awaiting_exact_quote {
                            queued_exact_quotes = queued_exact_quotes.saturating_add(1);
                        } else {
                            websocket_triggered_route_refreshes =
                                websocket_triggered_route_refreshes.saturating_add(1);
                        }
                    }
                    Err(QuoteSubmitError::Full(route_index)) => {
                        if accepting_live_work {
                            dirty_routes.insert(route_index);
                            for pending_route in dirty.iter().skip(position + 1) {
                                dirty_routes.insert(*pending_route);
                            }
                        } else {
                            post_deadline_retry_routes.insert(route_index);
                            for pending_route in dirty.iter().skip(position + 1) {
                                post_deadline_retry_routes.insert(*pending_route);
                            }
                        }
                        break;
                    }
                    Err(QuoteSubmitError::Disconnected(route_index)) => {
                        if accepting_live_work {
                            dirty_routes.insert(route_index);
                            for pending_route in dirty.iter().skip(position + 1) {
                                dirty_routes.insert(*pending_route);
                            }
                        } else {
                            post_deadline_retry_routes.insert(route_index);
                            for pending_route in dirty.iter().skip(position + 1) {
                                post_deadline_retry_routes.insert(*pending_route);
                            }
                        }
                        return Err("quote worker pool disconnected unexpectedly".into());
                    }
                }
            }
        }

        if dirty_routes.is_empty()
            && in_flight_routes.is_empty()
            && stale_quote_routes.is_empty()
            && post_deadline_retry_routes.is_empty()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let websocket_watch_elapsed_us =
        u64::try_from(websocket_watch_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let scanner_elapsed_us =
        u64::try_from(scanner_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);

    let positive_candidate_count = exact_evaluations
        .iter()
        .filter(|item| {
            item.get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status.starts_with("positive_"))
        })
        .count();
    let (fully_costed_candidate_count, positive_estimate_count) =
        positive_cost_coverage_counts(&exact_evaluations);
    let unquoted_candidate_route_count = exact_evaluations
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("awaiting_exact_quote"))
        .count();
    // All discovered candidates are schedulable. Routes still awaiting a
    // quote are not classified as profitable or unprofitable; they simply
    // remain in the unified queue until evaluated.
    let evaluated_exact_route_count = exact_evaluations
        .iter()
        .filter(|evaluation| {
            evaluation
                .get("exact_quote_attempted")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    evaluation.get("status").and_then(Value::as_str) != Some("awaiting_exact_quote")
                })
        })
        .count();
    let marginal_spread_rejected_route_count = exact_evaluations
        .iter()
        .filter(|evaluation| {
            evaluation.get("status").and_then(Value::as_str) == Some("marginal_spread_rejected")
        })
        .count();
    // Count final unique routes whose latest evaluation passed the strict
    // same-slot snapshot gate. This is a route-state consistency check, not
    // evidence of an on-chain execution.
    let route_checks_atomic = exact_evaluations
        .iter()
        .filter(|evaluation| has_atomic_snapshot_check(evaluation))
        .count();
    let route_checks_atomic_exact_quote = exact_evaluations
        .iter()
        .filter(|evaluation| has_atomic_exact_quote(evaluation))
        .count();
    let route_checks_atomic_unchecked =
        evaluated_exact_route_count.saturating_sub(route_checks_atomic);

    // These are final per-route states, not event counts: a route re-evaluated
    // many times contributes only its latest state to the opportunity totals.
    let mut final_route_status_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut final_rejection_reason_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut final_route_rejection_details = Vec::<Value>::new();
    let mut positive_candidate_measurements = Vec::<Value>::new();
    let mut positive_selected_route_groups = std::collections::BTreeMap::<String, Value>::new();
    for (route_index, evaluation) in exact_evaluations.iter().enumerate() {
        let status = evaluation
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("missing_status");
        *final_route_status_counts
            .entry(status.to_string())
            .or_default() += 1;

        if let Some(rejection_reason) = route_rejection_reason(evaluation) {
            let rejection_code = if status == "quote_rejected" {
                quote_rejection_reason_label(evaluation)
            } else {
                stable_rejection_label(&rejection_reason)
                    .unwrap_or_else(|| "unclassified".to_string())
            };
            *final_rejection_reason_counts
                .entry(rejection_reason.clone())
                .or_default() += 1;

            let route = candidates.get(route_index);
            final_route_rejection_details.push(serde_json::json!({
                "route_index": route_index,
                "status": status,
                "rejection_code": rejection_code,
                "loan_mint": route
                    .map(|candidate| candidate.loan_mint.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                "profit_currency": evaluation.get("profit_currency").cloned().unwrap_or(Value::Null),
                "profit_currency_decimals": evaluation.get("profit_currency_decimals").cloned().unwrap_or(Value::Null),
                "profit_lamports": evaluation.get("profit_lamports").cloned().unwrap_or(Value::Null),
                "gross_profit_lamports": evaluation.get("gross_profit_lamports").cloned().unwrap_or(Value::Null),
                "accounting_currency": evaluation.get("accounting_currency").cloned().unwrap_or(Value::Null),
                "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
                "profit_after_modeled_costs_raw": evaluation.get("profit_after_modeled_costs_raw").cloned().unwrap_or(Value::Null),
                "gross_profit_raw": evaluation.get("gross_profit_raw").cloned().unwrap_or(Value::Null),
                "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
                "flash_loan_fee_in_loan_mint_raw": evaluation.get("flash_loan_fee_in_loan_mint_raw").cloned().unwrap_or(Value::Null),
                "network_fee_lamports": evaluation.get("network_fee_lamports").cloned().unwrap_or(Value::Null),
                "priority_fee_lamports": evaluation.get("priority_fee_lamports").cloned().unwrap_or(Value::Null),
                "jito_tip_lamports": evaluation.get("jito_tip_lamports").cloned().unwrap_or(Value::Null),
                "costs_complete": evaluation.get("costs_complete").cloned().unwrap_or(Value::Null),
                "optimizer_exact_amount_evaluations": evaluation.get("optimizer_exact_amount_evaluations").cloned().unwrap_or(Value::Null),
                "optimizer_infeasible_amount_count": evaluation.pointer("/exact_candidate_search/candidates_infeasible").cloned().unwrap_or(Value::Null),
                "max_price_impact_bps": evaluation.get("max_price_impact_bps").cloned().unwrap_or(Value::Null),
                "max_price_impact_limit_bps": evaluation.get("max_price_impact_limit_bps").cloned().unwrap_or(Value::Null),
                "price_impact_guard_error": evaluation.get("price_impact_guard_error").cloned().unwrap_or(Value::Null),
                "marginal_spread_reject_reason": evaluation.get("marginal_spread_reject_reason").cloned().unwrap_or(Value::Null),
                "rejection_reasons": evaluation.get("rejection_reasons").cloned().unwrap_or(Value::Null),
                "rejection_diagnostics": evaluation.get("rejection_diagnostics").cloned().unwrap_or(Value::Null),
                "simulation": evaluation.get("simulation").cloned().unwrap_or(Value::Null),
                "pool_a": route.map(|candidate| candidate.pool_a.to_string()),
                "pool_b": route.map(|candidate| candidate.pool_b.to_string()),
                "route_dexes": route.map(|candidate| candidate.route_dexes.clone()),
                "route_pools": route.map(|candidate| candidate.route_hops
                    .iter()
                    .map(|hop| hop.pool.to_string())
                    .collect::<Vec<_>>()),
                "rejection_reason": rejection_reason
            }));
        }
        if !status.starts_with("positive_") {
            continue;
        }

        let route = candidates.get(route_index);
        let selected_hops = evaluation
            .get("route_hops")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let selected_route_dexes = evaluation
            .get("route_dexes")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let selected_route_pools = selected_hops
            .iter()
            .filter_map(|hop| hop.get("pool").cloned())
            .collect::<Vec<_>>();

        // The candidate is the two-pool search set. Bellman is allowed to
        // choose either direction/order inside that set; opportunity identity
        // must follow the exact optimizer-selected route, not the input order.
        let selected_route_identity = serde_json::json!({
            "flash_reserve": evaluation.get("flash_reserve").cloned().unwrap_or(Value::Null),
            "loan_mint": evaluation.get("loan_mint").cloned().unwrap_or(Value::Null),
            "route_hops": selected_hops.iter().map(|hop| {
                serde_json::json!({
                    "pool": hop.get("pool").cloned().unwrap_or(Value::Null),
                    "input_mint": hop.get("input_mint").cloned().unwrap_or(Value::Null),
                    "output_mint": hop.get("output_mint").cloned().unwrap_or(Value::Null),
                    "swap_for_y": hop.get("swap_for_y").cloned().unwrap_or(Value::Null)
                })
            }).collect::<Vec<_>>()
        });
        let selected_route_identity_key = serde_json::to_string(&selected_route_identity)?;
        let candidate_route_reference = serde_json::json!({
            "route_index": route_index,
            "route_dexes": route.map(|candidate| candidate.route_dexes.clone()).unwrap_or_default(),
            "route_pools": route.map(|candidate| {
                candidate.route_hops.iter().map(|hop| hop.pool.to_string()).collect::<Vec<_>>()
            }).unwrap_or_default()
        });

        let measurement = serde_json::json!({
            "route_index": route_index,
            "status": status,
            "loan_mint": evaluation.get("loan_mint").cloned().unwrap_or(Value::Null),
            "profit_currency": evaluation.get("profit_currency").cloned().unwrap_or(Value::Null),
            "profit_lamports": evaluation.get("profit_lamports").cloned().unwrap_or(Value::Null),
            "gross_profit_lamports": evaluation.get("gross_profit_lamports").cloned().unwrap_or(Value::Null),
            "accounting_currency": evaluation.get("accounting_currency").cloned().unwrap_or(Value::Null),
            "loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
            "loan_amount_sol": evaluation.get("best_evaluated_loan_amount_sol").cloned().unwrap_or(Value::Null),
            "selected_candidate_loan_amount_raw": evaluation.get("selected_candidate_loan_amount_raw").cloned().unwrap_or(Value::Null),
            "selected_candidate_loan_amount_sol": evaluation.get("selected_candidate_loan_amount_sol").cloned().unwrap_or(Value::Null),
            "best_evaluated_loan_amount_raw": evaluation.get("best_evaluated_loan_amount_raw").cloned().unwrap_or(Value::Null),
            "best_evaluated_loan_amount_sol": evaluation.get("best_evaluated_loan_amount_sol").cloned().unwrap_or(Value::Null),
            "gross_profit_raw": evaluation.get("gross_profit_raw").cloned().unwrap_or(Value::Null),
            "total_repayment_raw": evaluation.get("total_repayment_raw").cloned().unwrap_or(Value::Null),
            "flash_loan_fee_raw": evaluation.get("flash_loan_fee_raw").cloned().unwrap_or(Value::Null),
            "flash_loan_fee_in_loan_mint_raw": evaluation.get("flash_loan_fee_in_loan_mint_raw").cloned().unwrap_or(Value::Null),
            "flash_loan_fee_sf": evaluation.get("flash_loan_fee_sf").cloned().unwrap_or(Value::Null),
            "flash_loan_fee_sf_semantics": evaluation.get("flash_loan_fee_sf_semantics").cloned().unwrap_or(Value::Null),
            "reserve_flash_loan_fee_sf": evaluation.get("reserve_flash_loan_fee_sf").cloned().unwrap_or(Value::Null),
            "minimum_flash_loan_fee_sf": evaluation.get("minimum_flash_loan_fee_sf").cloned().unwrap_or(Value::Null),
            "effective_flash_loan_fee_sf": evaluation.get("effective_flash_loan_fee_sf").cloned().unwrap_or(Value::Null),
            "flash_loan_fee_source": evaluation.get("flash_loan_fee_source").cloned().unwrap_or(Value::Null),
            "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
            "net_profit_sol": evaluation.get("net_profit_sol").cloned().unwrap_or(Value::Null),
            "max_price_impact_bps": evaluation.get("max_price_impact_bps").cloned().unwrap_or(Value::Null),
            "max_price_impact_limit_bps": evaluation.get("max_price_impact_limit_bps").cloned().unwrap_or(Value::Null),
            "price_impact_guard_status": evaluation.get("price_impact_guard_status").cloned().unwrap_or(Value::Null),
            "price_impact_guard_error": evaluation.get("price_impact_guard_error").cloned().unwrap_or(Value::Null),
            "profit_semantics": evaluation.get("profit_semantics").cloned().unwrap_or(Value::Null),
            "profit_after_modeled_costs_raw": evaluation.get("profit_after_modeled_costs_raw").cloned().unwrap_or(Value::Null),
            "profit_after_modeled_costs_sol": evaluation.get("profit_after_modeled_costs_sol").cloned().unwrap_or(Value::Null),
            "costs_complete": evaluation.get("costs_complete").cloned().unwrap_or(Value::Null),
            "costs_incomplete_reasons": evaluation.get("costs_incomplete_reasons").cloned().unwrap_or(Value::Null),
            "network_fee_lamports": evaluation.get("network_fee_lamports").cloned().unwrap_or(Value::Null),
            "priority_fee_lamports": evaluation.get("priority_fee_lamports").cloned().unwrap_or(Value::Null),
            "jito_tip_lamports": evaluation.get("jito_tip_lamports").cloned().unwrap_or(Value::Null),
            "network_cost_valuation_source": evaluation.get("network_cost_valuation_source").cloned().unwrap_or(Value::Null),
            "cost_inputs": evaluation.get("cost_inputs").cloned().unwrap_or(Value::Null),
            "fee_and_optimizer_diagnostics": evaluation.get("fee_and_optimizer_diagnostics").cloned().unwrap_or(Value::Null),
            "quote_slot": evaluation.get("quote_slot").cloned().unwrap_or(Value::Null),
            "simulation": evaluation.get("simulation").cloned().unwrap_or(Value::Null),
            "candidate_route": candidate_route_reference,
            "optimizer_selected_route_identity": selected_route_identity,
            "optimizer_selected_route_hop_count": selected_hops.len(),
            "optimizer_selected_route_dexes": selected_route_dexes,
            "optimizer_selected_route_pools": selected_route_pools,
            "optimizer_selected_route_hops": selected_hops
        });
        positive_candidate_measurements.push(measurement.clone());

        if let Some(existing) = positive_selected_route_groups.get_mut(&selected_route_identity_key)
        {
            let duplicate_count = existing
                .get("duplicate_candidate_route_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_add(1);
            existing["duplicate_candidate_route_count"] = serde_json::json!(duplicate_count);
            if let Some(indices) = existing
                .get_mut("candidate_route_indices")
                .and_then(Value::as_array_mut)
            {
                indices.push(serde_json::json!(route_index));
            }
            if let Some(references) = existing
                .get_mut("candidate_route_references")
                .and_then(Value::as_array_mut)
            {
                references.push(candidate_route_reference);
            }
        } else {
            let mut selected_measurement = measurement;
            selected_measurement["candidate_route_indices"] = serde_json::json!([route_index]);
            selected_measurement["candidate_route_references"] =
                serde_json::json!([candidate_route_reference]);
            selected_measurement["duplicate_candidate_route_count"] = serde_json::json!(0);
            positive_selected_route_groups
                .insert(selected_route_identity_key, selected_measurement);
        }
    }
    // One row per actual route direction selected by the optimizer. The full
    // candidate-level array is retained separately for provenance/auditing.
    let positive_route_measurements = positive_selected_route_groups
        .into_values()
        .collect::<Vec<_>>();
    let positive_selected_route_identity_count = positive_route_measurements.len();
    let positive_selected_route_duplicate_candidate_count = positive_candidate_measurements
        .len()
        .saturating_sub(positive_selected_route_identity_count);
    let fully_costed_selected_route_identity_count = positive_route_measurements
        .iter()
        .filter(|measurement| {
            measurement.get("costs_complete").and_then(Value::as_bool) == Some(true)
        })
        .count();

    for (index, item) in exact_evaluations.iter().enumerate() {
        if item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.starts_with("positive_"))
        {
            println!(
                "POSITIVE CANDIDATE #{index}: currency={} loan={} best_evaluated_amount_raw={} selected_amount_raw={} modeled_profit_raw={} net_profit_raw={} slot={}",
                item.get("profit_currency").unwrap_or(&Value::Null),
                item.get("loan_mint").unwrap_or(&Value::Null),
                item.get("best_evaluated_loan_amount_raw").unwrap_or(&Value::Null),
                item.get("selected_candidate_loan_amount_raw").unwrap_or(&Value::Null),
                item.get("profit_after_modeled_costs_raw").unwrap_or(&Value::Null),
                item.get("net_profit_raw").unwrap_or(&Value::Null),
                item.get("quote_slot").unwrap_or(&Value::Null)
            );
        }
    }

    // The feed worker marks a shard healthy only after restoring every retained
    // account subscription. Map that confirmed shard state back to the exact
    // contiguous account ranges used when the shards were built.
    let shard_confirmation = feeds
        .iter()
        .zip(feed_shard_sizes.iter())
        .map(|(feed, shard_size)| {
            (
                feed.is_healthy() && feed.confirmed_subscription_count() == *shard_size,
                *shard_size,
            )
        })
        .collect::<Vec<_>>();
    let healthy_subscribed_keys =
        confirmed_ws_subscription_keys(&ws_account_keys, &shard_confirmation);

    let report_routes: Vec<serde_json::Value> = candidates
        .iter()
        .take(MAX_REPORT_ROUTES)
        .enumerate()
        .map(|(route_index, candidate)| {
            // WebSocket update slots and HTTP quote snapshot slots are distinct
            // provenance. A pool with no account notification remains WS-unknown,
            // even though its exact quote may have a coherent HTTP context slot.
            let slot_a = pool_slots.get(&candidate.pool_a).copied();
            let slot_b = pool_slots.get(&candidate.pool_b).copied();
            let route_pool_ws_slots = candidate.route_hops.iter()
                .map(|hop| pool_slots.get(&hop.pool).copied())
                .collect::<Vec<_>>();
            let route_pool_slots_complete = route_pool_ws_slots.iter().all(Option::is_some);
            let route_pool_slots_match = route_pool_ws_slots
                .first()
                .and_then(|first| *first)
                .is_some_and(|first| {
                    route_pool_ws_slots.iter().all(|slot| *slot == Some(first))
                });
            let pool_ws_slots_same = optional_slots_match(slot_a, slot_b)
                .map(|pair_match| {
                    pair_match && route_pool_slots_complete && route_pool_slots_match
                });
            let evaluation = exact_evaluations.get(route_index);
            let quote_accounts_same_slot = evaluation
                .and_then(|item| item.get("all_quote_accounts_same_slot"))
                .and_then(Value::as_bool);
            let quote_snapshot_slot = coherent_quote_snapshot_slot(evaluation);
            let route_dexes = candidate.route_dexes.clone();
            let evaluation_status = evaluation
                .and_then(|item| item.get("status"))
                .cloned()
                .unwrap_or_else(|| Value::String("candidate_requires_exact_quote".to_string()));

            let route_keys = route_monitor_accounts.get(route_index);
            let required_account_count = route_keys.map_or(0, HashSet::len);
            let accepted_account_count = route_keys.map_or(0, |keys| {
                keys.iter()
                    .filter(|key| subscribed_keys.contains(key))
                    .count()
            });
            let confirmed_account_count = route_keys.map_or(0, |keys| {
                keys.iter()
                    .filter(|key| healthy_subscribed_keys.contains(key))
                    .count()
            });
            let subscription_coverage_complete = route_monitor_complete
                .get(route_index)
                .copied()
                .unwrap_or(false)
                && required_account_count > 0
                && confirmed_account_count == required_account_count;

            serde_json::json!({
                "flash_reserve": candidate.flash_reserve,
                "loan_mint": candidate.loan_mint,
                "intermediate_mint": candidate.mid_mint,
                "pool_a": candidate.pool_a,
                "pool_a_dex": candidate.pool_a_dex,
                "pool_b": candidate.pool_b,
                "pool_b_dex": candidate.pool_b_dex,
                "pool_a_liquidity_rank_raw": candidate.pool_a_rank.to_string(),
                "pool_b_liquidity_rank_raw": candidate.pool_b_rank.to_string(),
                "route_bottleneck_liquidity_rank_raw": route_bottleneck_liquidity_rank(candidate).to_string(),
                "route_kind": route_kind_for_dexes(&route_dexes),
                "route_hop_count": candidate.route_hops.len(),
                "route_dexes": route_dexes,
                "route_hops": candidate.route_hops.iter().enumerate().map(|(index, hop)| {
                    serde_json::json!({
                        "hop_index": index,
                        "pool": hop.pool,
                        "input_mint": hop.direction.input_mint,
                        "output_mint": hop.direction.output_mint
                    })
                }).collect::<Vec<_>>(),
                "route_pools_ws_slots": route_pool_ws_slots,
                "route_candidate_exact_evaluation_status": evaluation_status,

                // Last actual accountNotification slots; null means no WS update
                // has been observed for that pool in the current connection epoch.
                "pool_a_ws_slot": slot_a,
                "pool_b_ws_slot": slot_b,
                "pool_a_ws_update_observed": slot_a.is_some(),
                "pool_b_ws_update_observed": slot_b.is_some(),
                "pool_accounts_same_slot": pool_ws_slots_same,
                "pool_ws_slot_comparison": slot_comparison_label(pool_ws_slots_same),

                // The exact quote reads both pools from one coherent HTTP snapshot.
                "quote_snapshot_slot": quote_snapshot_slot,
                "pool_a_quote_snapshot_slot": quote_snapshot_slot,
                "pool_b_quote_snapshot_slot": quote_snapshot_slot,
                "quote_snapshot_accounts_same_slot": quote_accounts_same_slot,

                // Accepted local subscription intents and healthy-server-confirmed
                // subscriptions are separate; neither is an account notification.
                "ws_required_account_count": required_account_count,
                "ws_subscription_requests_accepted_account_count": accepted_account_count,
                "ws_subscribed_account_count": confirmed_account_count,
                "ws_subscription_coverage_complete": subscription_coverage_complete,
                // Backward-compatible alias; prefer ws_subscription_coverage_complete.
                "ws_monitor_coverage_complete": subscription_coverage_complete,
                "status": evaluation_status
            })
        })
        .collect();

    // Build the JSON object incrementally so macro expansion stays O(1) depth
    // regardless of field count and never trips crate recursion_limit.
    let mut report = serde_json::Map::with_capacity(80);
    macro_rules! put {
        ($key:literal, $val:expr) => {
            report.insert($key.to_string(), serde_json::json!($val));
        };
    }

    put!("scanner", "multi-dex-hft-service-v2");
    put!("cluster", cluster);
    put!("base_currency", report_base_currency);
    put!(
        "base_currency_mode",
        if sol_base_only {
            "WSOL loan mint, exact 1:1 SOL"
        } else {
            "multi-mint loan currency"
        }
    );
    put!("service_mode", watch_seconds == 0);
    put!(
        "discovery_transport",
        "official-meteora-raydium-kamino-rest-inventory"
    );
    put!(
        "live_monitor_transport",
        "solana-websocket-accountSubscribe"
    );
    put!("inventory_coverage", inventory_coverage);
    put!(
        "pool_universe_coverage_semantics",
        "all pools present in the loaded inventory within the four wired adapters; source inventory completeness is separately reported"
    );
    put!(
        "discovery_source_completeness",
        if inventory_coverage.is_null() {
            "unknown_inventory_file_coverage"
        } else {
            "inventory_coverage_metadata_available"
        }
    );
    put!("discovered_pool_count", discovered_pool_count);
    put!(
        "discovered_pool_counts_by_dex",
        discovered_pool_counts.clone()
    );
    put!(
        "supported_pool_count",
        pools.iter().filter(|pool| pool.dex != "Unknown").count()
    );
    put!(
        "unsupported_pool_count",
        pools.iter().filter(|pool| pool.dex == "Unknown").count()
    );
    put!("monitored_pool_count", pools.len());
    put!(
        "pool_universe_watch_key_count",
        pool_universe_watch_keys.len()
    );
    let ws_account_subscription_requests_accepted = ws_account_keys.len();
    let ws_account_subscriptions_confirmed = feeds
        .iter()
        .map(SolanaWebSocketProvider::confirmed_subscription_count)
        .sum::<usize>();
    let pool_universe_watch_keys_accepted = pool_universe_watch_keys
        .intersection(&subscribed_keys)
        .count();
    let pool_universe_watch_keys_confirmed = confirmed_pool_universe_watch_key_count(
        &pool_universe_watch_keys,
        &healthy_subscribed_keys,
    );
    put!(
        "pool_universe_watch_keys_acknowledged",
        pool_universe_watch_keys_confirmed
    );
    put!(
        "pool_universe_watch_coverage_complete",
        pool_universe_watch_keys_confirmed == pool_universe_watch_keys.len()
    );
    put!(
        "pool_universe_watch_keys_accepted_for_subscription",
        pool_universe_watch_keys_accepted
    );
    put!(
        "pool_universe_watch_keys_skipped_by_limit",
        pool_universe_watch_keys
            .intersection(&ws_subscription_keys_skipped)
            .count()
    );
    put!(
        "ws_subscription_account_limit",
        max_ws_subscription_accounts
    );
    put!(
        "ws_effective_account_budget",
        effective_ws_subscription_limit
    );
    put!("ws_connection_limit", ws_max_connections);
    put!("ws_connection_count", feeds.len());
    put!(
        "ws_subscription_keys_skipped_by_limit",
        ws_subscription_keys_skipped.len()
    );
    put!("monitor_dropped_pool_count", monitor_dropped);
    put!("configured_per_dex_pool_cap", per_dex_limit);
    put!("max_route_hops", max_route_hops);
    put!("max_route_candidates", max_route_candidates);
    put!("max_cycles_per_reserve", max_cycles_per_reserve);
    put!(
        "route_candidate_limit_reached",
        route_candidate_limit_reached
    );
    put!("exact_evaluated_route_count", evaluated_exact_route_count);
    put!("route_checks_atomic", route_checks_atomic);
    put!(
        "route_checks_atomic_exact_quote",
        route_checks_atomic_exact_quote
    );
    put!(
        "route_checks_atomic_unchecked",
        route_checks_atomic_unchecked
    );
    put!(
        "route_checks_atomic_definition",
        "final unique routes whose latest evaluation passed SnapshotView::coherent(0); not on-chain execution count"
    );
    put!(
        "marginal_spread_rejected_route_count",
        marginal_spread_rejected_route_count
    );
    put!(
        "unquoted_candidate_route_count",
        unquoted_candidate_route_count
    );
    put!("schedulable_route_count", schedulable_route_count);
    put!("unified_route_queue_initial_depth", candidates.len());
    // Pending status is authoritative; internal sets can overlap while a
    // dirty route is also in flight or waiting for its one final retry.
    let pending_route_count = unquoted_candidate_route_count;
    put!("unified_route_queue_remaining", pending_route_count);
    put!("exact_routes_pending_queue", pending_route_count);
    put!("dirty_routes_remaining", dirty_routes.len());
    put!(
        "quote_worker_in_flight_routes_at_shutdown",
        in_flight_routes.len()
    );
    put!(
        "quote_worker_queue_depth_at_shutdown",
        quote_workers.queued_jobs()
    );
    put!(
        "quote_worker_result_queue_depth_at_shutdown",
        quote_workers.queued_results()
    );
    put!("quote_jobs_submitted", quote_jobs_submitted);
    put!("quote_jobs_started", quote_workers.jobs_started());
    put!("quote_jobs_completed", quote_workers.jobs_completed());
    put!("quote_queue_capacity", configured_quote_queue_capacity());
    put!(
        "quote_results_accepted_by_revision",
        quote_results_accepted_by_revision
    );
    put!(
        "quote_results_accepted_by_newer_snapshot_slot",
        quote_results_accepted_by_newer_snapshot_slot
    );
    put!("stale_quote_results_discarded", stale_quote_results);
    put!("stale_quote_routes_remaining", stale_quote_routes.len());
    put!(
        "post_deadline_retry_routes_remaining",
        post_deadline_retry_routes.len()
    );
    put!(
        "post_deadline_retry_attempted_count",
        post_deadline_retry_attempted.len()
    );
    put!(
        "inventory_discovery_elapsed_us",
        inventory_discovery_elapsed_us
    );
    put!("route_build_elapsed_us", route_build_elapsed_us);
    put!(
        "initial_candidate_materialization_elapsed_us",
        initial_candidate_materialization_elapsed_us
    );
    put!("websocket_watch_elapsed_us", websocket_watch_elapsed_us);
    put!("scanner_elapsed_us", scanner_elapsed_us);
    put!("simulation_enabled", scanner_simulation_enabled());
    put!(
        "account_store_uncertainty_reason",
        account_store.uncertainty_reason()
    );
    put!(
        "route_quote_scheduling",
        serde_json::json!({
            "mode": "single_fair_dirty_route_queue_with_persistent_bounded_workers",
            "event_loop_blocks_on_quote": false,
            "worker_queue_capacity": configured_quote_queue_capacity(),
            "in_flight_routes_at_shutdown": in_flight_routes.len(),
            "quote_results_accepted_by_revision": quote_results_accepted_by_revision,
            "quote_results_accepted_by_newer_snapshot_slot": quote_results_accepted_by_newer_snapshot_slot,
            "stale_quote_results_discarded": stale_quote_results,
            "total_exact_quote_quota": null,
            "candidate_universe_limit": max_route_candidates,
            "per_reserve_cycle_budget": max_cycles_per_reserve,
            "per_tick_evaluation_limit": max_reevals_per_tick,
            "requested_per_tick_evaluation_limit": requested_max_reevals_per_tick,
            "parallel_reeval_workers": parallel_reeval_workers,
            "max_parallel_reeval_workers": 8,
            "worker_completion_channel": "unbounded_drained_each_event_loop_turn",
            "stale_result_policy": "discard_on_route_revision_mismatch_and_requeue",
            "ordering": "round_robin_by_complete_directional_dex_path_then_bottleneck_liquidity",
            "uses_marginal_price_spread": false,
            "liquidity_rank_is_profitability_evidence": false
        })
    );
    put!(
        "pool_counts",
        serde_json::json!({
            "meteora_dlmm": dlmm_count,
            "meteora_damm_v2": damm_count,
            "raydium_clmm": clmm_count,
            "raydium_cpmm": cpmm_count
        })
    );
    put!("unique_pool_count", pools.len());
    put!(
        "mint_pairs_with_multiple_pools",
        count_multi_pool_pairs(&pools)
    );
    put!("kamino_loanable_reserves", best_reserve.len());
    put!(
        "kamino_loanable_mints",
        unique_loanable_mint_count(&best_reserve)
    );
    put!("candidate_route_count", candidates.len());
    put!(
        "final_unique_route_status_counts",
        final_route_status_counts.clone()
    );
    put!(
        "discovery_funnel",
        discovery_funnel_counts(
            &final_route_status_counts,
            discovered_route_candidate_count,
            schedulable_route_count,
            in_flight_routes.len(),
            fully_costed_candidate_count,
            positive_candidate_count,
        )
    );
    put!(
        "final_unique_route_rejection_reason_counts",
        final_rejection_reason_counts
    );
    put!(
        "final_route_rejection_details",
        final_route_rejection_details
    );
    put!("positive_route_measurements", positive_route_measurements);
    put!(
        "positive_candidate_measurements",
        positive_candidate_measurements
    );
    put!(
        "positive_selected_route_identity_count",
        positive_selected_route_identity_count
    );
    put!(
        "positive_selected_route_duplicate_candidate_count",
        positive_selected_route_duplicate_candidate_count
    );
    put!(
        "fully_costed_selected_route_identity_count",
        fully_costed_selected_route_identity_count
    );
    put!("ws_subscribed_account_count", ws_account_keys.len());
    put!("ws_account_subscription_budget", ws_account_budget);
    put!(
        "ws_route_monitor_complete_count",
        route_monitor_complete
            .iter()
            .filter(|complete| **complete)
            .count()
    );
    put!(
        "ws_route_monitor_incomplete_count",
        route_monitor_complete
            .iter()
            .filter(|complete| !**complete)
            .count()
    );
    put!("ws_account_notifications", ws_notifications);
    put!(
        "ws_clock_account_notifications",
        ws_clock_account_notifications
    );
    put!(
        "ws_pool_account_notifications",
        ws_pool_account_notifications
    );
    put!(
        "ws_pool_accounts_with_update",
        ws_pool_accounts_with_update.len()
    );
    put!(
        "ws_vault_account_notifications",
        ws_vault_account_notifications
    );
    put!(
        "ws_vault_accounts_with_update",
        ws_vault_accounts_with_update.len()
    );
    put!(
        "ws_bin_array_account_notifications",
        ws_bin_array_account_notifications
    );
    put!(
        "ws_bin_array_accounts_with_update",
        ws_bin_array_accounts_with_update.len()
    );
    put!(
        "ws_tick_array_account_notifications",
        ws_tick_array_account_notifications
    );
    put!(
        "ws_tick_array_accounts_with_update",
        ws_tick_array_accounts_with_update.len()
    );
    put!(
        "ws_other_dependency_account_notifications",
        ws_other_dependency_account_notifications
    );
    put!(
        "ws_latest_pool_account_update_slot",
        pool_slots.values().copied().max()
    );
    put!(
        "ws_dependency_account_notifications",
        ws_dependency_account_notifications
    );
    put!("ws_slot_notifications", ws_slot_notifications);
    put!("ws_connected_events", ws_connected_events);
    put!("ws_disconnect_events", ws_disconnect_events);
    put!(
        "ws_account_subscription_requests_accepted",
        ws_account_subscription_requests_accepted
    );
    put!(
        "ws_account_subscriptions_confirmed",
        ws_account_subscriptions_confirmed
    );
    put!(
        "ws_account_subscriptions_server_confirmed",
        healthy_subscribed_keys.len()
    );
    // This count is backed by active per-account tasks created only after a
    // successful server ACK; retained reconnect intent is excluded.
    put!(
        "ws_account_subscription_acks",
        ws_account_subscriptions_confirmed
    );
    put!(
        "ws_account_update_counts",
        ws_account_update_counts
            .iter()
            .map(|(key, count)| serde_json::json!({"account": key, "notifications": count}))
            .collect::<Vec<_>>()
    );
    put!("ws_route_trigger_events", ws_route_trigger_events);
    put!("ws_routes_marked_dirty", ws_routes_marked_dirty);
    put!("ws_coalesced_dirty_marks", ws_coalesced_dirty_marks);
    put!(
        "final_http_routes_marked_dirty",
        final_http_routes_marked_dirty
    );
    put!(
        "final_http_routes_coalesced_dirty_marks",
        final_http_routes_coalesced_dirty_marks
    );
    put!(
        "quote_worker_queued_jobs_at_shutdown",
        quote_workers.queued_jobs()
    );
    put!("exact_route_reevaluations", exact_route_reevaluations);
    put!("queued_exact_quotes", queued_exact_quotes);
    put!("quote_jobs_submitted", quote_jobs_submitted);
    put!("quote_jobs_started", quote_workers.jobs_started());
    put!("quote_jobs_completed", quote_workers.jobs_completed());
    put!("quote_queue_capacity", configured_quote_queue_capacity());
    put!(
        "quote_results_accepted_by_revision",
        quote_results_accepted_by_revision
    );
    put!(
        "quote_results_accepted_by_newer_snapshot_slot",
        quote_results_accepted_by_newer_snapshot_slot
    );
    put!("stale_quote_results_discarded", stale_quote_results);
    put!(
        "quote_worker_in_flight_routes_at_shutdown",
        in_flight_routes.len()
    );
    put!(
        "websocket_triggered_route_refreshes",
        websocket_triggered_route_refreshes
    );
    put!("ws_max_event_batch", ws_max_event_batch);
    put!("ws_loop_iterations", ws_loop_iterations);
    put!(
        "ws_reevaluation_latency_p50_us",
        latency_percentile_us(&reevaluation_latency_samples_us, 50)
    );
    put!(
        "ws_reevaluation_latency_p95_us",
        latency_percentile_us(&reevaluation_latency_samples_us, 95)
    );
    put!(
        "ws_reevaluation_latency_p99_us",
        latency_percentile_us(&reevaluation_latency_samples_us, 99)
    );
    put!(
        "ws_reevaluation_duration_p50_us",
        latency_percentile_us(&reevaluation_duration_samples_us, 50)
    );
    put!(
        "ws_reevaluation_duration_p95_us",
        latency_percentile_us(&reevaluation_duration_samples_us, 95)
    );
    put!("ws_subscription_shard_count", feeds.len());
    put!("ws_shard_size", ws_shard_size);
    put!("ws_head_slot", ws_head_slot);
    put!(
        "ws_last_observed_slot",
        (ws_head_slot > 0).then_some(ws_head_slot)
    );
    put!("ws_watch_seconds", watch_seconds);
    put!("inventory_rescan_seconds", rescan_seconds);
    put!("candidate_routes", report_routes);
    let redacted_evaluations = exact_evaluations
        .iter()
        .map(|evaluation| {
            let mut redacted = evaluation.clone();
            if let Some(reason) = redacted.get("reason").and_then(Value::as_str) {
                redacted["reason"] =
                    serde_json::json!(super::snapshot::redact_snapshot_error(reason, ""));
            }
            redacted
        })
        .collect::<Vec<_>>();
    put!("exact_quote_evaluations", redacted_evaluations);
    put!("positive_candidate_count", positive_candidate_count);
    put!(
        "positive_selected_route_identity_count",
        positive_selected_route_identity_count
    );
    put!(
        "positive_selected_route_duplicate_candidate_count",
        positive_selected_route_duplicate_candidate_count
    );
    put!("fully_costed_candidate_count", fully_costed_candidate_count);
    put!(
        "fully_costed_selected_route_identity_count",
        fully_costed_selected_route_identity_count
    );
    put!(
        "positive_estimate_costs_incomplete_count",
        positive_estimate_count
    );
    put!(
        "measurement_semantics",
        serde_json::json!({
            "route_counts": "final candidate route identities, each represented by its latest exact evaluation; reversed two-pool search candidates are deduplicated because Bellman evaluates both orders",
            "positive_candidate_count": "candidate evaluations with a positive_* status; may include multiple candidate paths that Bellman maps to the same selected route",
            "positive_selected_route_identity_count": "unique ordered optimizer-selected routes after grouping by flash reserve, loan mint, ordered pools, and directions",
            "positive_selected_route_duplicate_candidate_count": "extra positive candidate evaluations that map to an already-counted optimizer-selected route",
            "positive_route_measurements": "one row per unique optimizer-selected route; candidate provenance is retained in candidate_route_indices and candidate_route_references",
            "fully_costed_positive": "all positive_* evaluations with costs_complete=true, regardless of the positive status label; still requires transaction simulation",
            "positive_estimate_costs_incomplete_count": "all positive_* evaluations whose costs_complete is not true, including future positive status labels",
            "rejection_reasons": "full sanitized reason strings are retained per route; grouped counts use the same full reason rather than a truncated prefix",
            "unquoted": "every discovered candidate is scheduled in one fair route queue; routes awaiting a quote are not counted as profitable or unprofitable",
            "no_live_execution": true
        })
    );
    put!(
        "important",
        serde_json::json!([
            "WebSocket account updates trigger re-evaluation of affected routes; the quote itself is refreshed from one coherent HTTP getMultipleAccounts context",
            "WebSocket account subscriptions are capped by SCAN_WS_MAX_ACCOUNTS; complete route dependency sets are admitted by priority and incomplete coverage is reported",
            "a positive estimate is not a confirmed net opportunity unless base, priority, and Jito costs are all configured and priced",
            "no transaction is signed or submitted; read-only simulation runs only when SCAN_SIMULATE=1"
        ])
    );
    let report = Value::Object(report);

    let report_path = std::env::var("SCAN_REPORT_FILE")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("solana-hft-multi-dex-scan.json"));
    if let Some(parent) = report_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("Multi-DEX scan report: {}", report_path.display());
    println!(
        "{}",
        serde_json::json!({
            "event": "scanner_measurement_summary",
            "timestamp_unix_ns": now_unix_ns(),
            "cluster": cluster,
            "discovered_pools": discovered_pool_count,
            "monitored_pools": pools.len(),
            "pools_by_dex": discovered_pool_counts.clone(),
            "active_kamino_loan_reserves": best_reserve.len(),
            "active_kamino_loan_mints": unique_loanable_mint_count(&best_reserve),
            "candidate_routes": candidates.len(),
            "exact_evaluated_unique_routes": evaluated_exact_route_count,
            "unquoted_routes": unquoted_candidate_route_count,
            "final_route_status_counts": final_route_status_counts.clone(),
            "discovery_funnel": discovery_funnel_counts(
                &final_route_status_counts,
                discovered_route_candidate_count,
                schedulable_route_count,
                in_flight_routes.len(),
                fully_costed_candidate_count,
                positive_candidate_count,
            ),
            "gross_positive_route_count": exact_evaluations
                .iter()
                .filter(|evaluation| {
                    evaluation
                        .get("gross_profit_raw")
                        .and_then(Value::as_str)
                        .and_then(|value| value.parse::<i128>().ok())
                        .is_some_and(|gross| gross > 0)
                })
                .count(),
            "positive_candidate_evaluations": positive_candidate_count,
            "positive_routes": positive_selected_route_identity_count,
            "positive_selected_route_duplicates": positive_selected_route_duplicate_candidate_count,
            "fully_costed_positive_routes_requiring_simulation": fully_costed_selected_route_identity_count,
            "positive_estimates_with_incomplete_costs": positive_estimate_count,
            "simulation_enabled": scanner_simulation_enabled(),
            "inventory_discovery_elapsed_us": inventory_discovery_elapsed_us,
            "route_build_elapsed_us": route_build_elapsed_us,
            "initial_candidate_materialization_elapsed_us": initial_candidate_materialization_elapsed_us,
            "unified_route_queue_initial_depth": candidates.len(),
            "unified_route_queue_remaining": pending_route_count,
            "dirty_routes_remaining": dirty_routes.len(),
            "stale_quote_routes_remaining": stale_quote_routes.len(),
            "post_deadline_retry_routes_remaining": post_deadline_retry_routes.len(),
            "ws_account_subscription_requests_accepted": ws_account_subscription_requests_accepted,
            "ws_account_subscriptions_confirmed": ws_account_subscriptions_confirmed,
            "ws_subscription_account_limit": max_ws_subscription_accounts,
            "ws_effective_account_budget": effective_ws_subscription_limit,
            "ws_connection_limit": ws_max_connections,
            "ws_connection_count": feeds.len(),
            "ws_subscription_keys_skipped_by_limit": ws_subscription_keys_skipped.len(),
            "websocket_watch_elapsed_us": websocket_watch_elapsed_us,
            "final_drain_timeout_seconds": final_drain_timeout_seconds,
            "scanner_elapsed_us": scanner_elapsed_us,
            "exact_route_reevaluations": exact_route_reevaluations,
            "queued_exact_quotes": queued_exact_quotes,
            "quote_jobs_submitted": quote_jobs_submitted,
            "quote_results_accepted_by_revision": quote_results_accepted_by_revision,
            "quote_results_accepted_by_newer_snapshot_slot": quote_results_accepted_by_newer_snapshot_slot,
            "stale_quote_results_discarded": stale_quote_results,
            "stale_quote_routes_remaining": stale_quote_routes.len(),
            "post_deadline_retry_routes_remaining": post_deadline_retry_routes.len(),
            "post_deadline_retry_attempted_count": post_deadline_retry_attempted.len(),
            "quote_worker_in_flight_routes_at_shutdown": in_flight_routes.len(),
            "websocket_triggered_route_refreshes": websocket_triggered_route_refreshes,
            "dirty_to_refresh_p95_us": latency_percentile_us(&reevaluation_latency_samples_us, 95),
            "quote_duration_p95_us": latency_percentile_us(&reevaluation_duration_samples_us, 95),
            "report_path": report_path
        })
    );
    println!(
        "Pools: DLMM={dlmm_count}, CLMM={clmm_count}, CPMM={cpmm_count}; routes={}; WS notifications={ws_notifications}; subscriptions accepted/confirmed={ws_account_subscription_requests_accepted}/{ws_account_subscriptions_confirmed}; route triggers={ws_route_trigger_events}; marked dirty={ws_routes_marked_dirty}; coalesced={ws_coalesced_dirty_marks}; exact reevaluations={exact_route_reevaluations}; max batch={ws_max_event_batch}; p95 dirty-to-refresh={}us; p95 quote duration={}us; head_slot={ws_head_slot}",
        candidates.len(),
        latency_percentile_us(&reevaluation_latency_samples_us, 95).unwrap_or_default(),
        latency_percentile_us(&reevaluation_duration_samples_us, 95).unwrap_or_default()
    );
    for (index, candidate) in candidates.iter().take(20).enumerate() {
        println!(
            "#{index} {} -> {} | reserve {} | {} ({}) -> {} ({})",
            candidate.loan_mint,
            candidate.mid_mint,
            candidate.flash_reserve,
            candidate.pool_a,
            candidate.pool_a_dex,
            candidate.pool_b,
            candidate.pool_b_dex,
        );
    }
    Ok(())
}

#[cfg(test)]
mod route_queue_tests {
    use super::{
        configured_parallel_reeval_workers, configured_ws_account_budget,
        configured_ws_connection_limit, configured_ws_subscription_limit,
        confirmed_pool_universe_watch_key_count, confirmed_ws_subscription_keys,
        feed_set_ready_for_quote_drain, final_drain_timeout_seconds_from_value,
        order_candidate_batch_results, positive_cost_coverage_counts,
        release_unused_route_dependencies, route_monitor_dependencies_accepted,
        route_rejection_reason, shift_ws_shard_indices_after_removal, should_recover_account_store,
        targeted_mainnet_inventory_mode, try_queue_ws_account_key,
        ws_connection_capacity_available, ws_feed_set_is_healthy, DEFAULT_SCAN_WS_MAX_CONNECTIONS,
        MAX_SCAN_WS_MAX_CONNECTIONS,
    };
    use solana_sdk::pubkey::Pubkey;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn positive_cost_coverage_counts_status_family_and_explicit_cost_completeness() {
        let evaluations = vec![
            serde_json::json!({
                "status": "positive_candidate_requires_simulation",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_route_requires_simulation",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_estimate_costs_incomplete",
                "costs_complete": false
            }),
            serde_json::json!({"status": "positive_new_status_without_cost_metadata"}),
            serde_json::json!({
                "status": "no_positive_size_after_modeled_costs",
                "costs_complete": true
            }),
            serde_json::json!({"status": "quote_rejected", "costs_complete": false}),
        ];

        assert_eq!(positive_cost_coverage_counts(&evaluations), (2, 2));
    }

    #[test]
    fn stale_route_dependencies_release_only_when_unshared_and_not_pool_watched() {
        let obsolete = Pubkey::new_unique();
        let shared = Pubkey::new_unique();
        let pool_watched = Pubkey::new_unique();
        let previous = [obsolete, shared, pool_watched].into_iter().collect();
        let next = HashSet::new();
        let mut account_routes = HashMap::from([
            (obsolete, vec![1]),
            (shared, vec![0, 1]),
            (pool_watched, vec![1]),
        ]);
        let pool_universe_watch_keys = [pool_watched].into_iter().collect();

        let releasable = release_unused_route_dependencies(
            1,
            &previous,
            &next,
            &mut account_routes,
            &pool_universe_watch_keys,
        );

        assert_eq!(releasable, vec![obsolete]);
        assert!(!account_routes.contains_key(&obsolete));
        assert_eq!(account_routes.get(&shared), Some(&vec![0]));
        assert!(!account_routes.contains_key(&pool_watched));
    }

    #[test]
    fn websocket_connection_limit_defaults_and_rejects_invalid_values() {
        assert_eq!(
            configured_ws_connection_limit(None),
            Ok(DEFAULT_SCAN_WS_MAX_CONNECTIONS)
        );
        assert_eq!(configured_ws_connection_limit(Some("1")), Ok(1));
        assert_eq!(
            configured_ws_connection_limit(Some("128")),
            Ok(MAX_SCAN_WS_MAX_CONNECTIONS)
        );
        assert!(configured_ws_connection_limit(Some("0")).is_err());
        assert!(configured_ws_connection_limit(Some("129")).is_err());
        assert!(configured_ws_connection_limit(Some("unlimited")).is_err());
    }

    #[test]
    fn websocket_connection_capacity_is_enforced_for_new_shards() {
        assert!(ws_connection_capacity_available(0, 1));
        assert!(ws_connection_capacity_available(2, 3));
        assert!(!ws_connection_capacity_available(3, 3));
        assert!(!ws_connection_capacity_available(4, 3));
        assert!(!ws_connection_capacity_available(0, 0));
    }

    #[test]
    fn websocket_account_budget_is_capped_by_connection_and_shard_capacity() {
        assert_eq!(configured_ws_account_budget(Some("1200"), 120, 4), 480);
        assert_eq!(configured_ws_account_budget(Some("300"), 120, 4), 300);
        assert_eq!(configured_ws_account_budget(Some("1200"), 120, 0), 0);
        assert_eq!(configured_ws_account_budget(None, 120, 4), 320);
        assert_eq!(configured_ws_account_budget(Some("invalid"), 120, 4), 320);
    }

    #[test]
    fn route_monitor_completion_is_recomputed_after_dynamic_dependencies_are_admitted() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let required = HashSet::from([first, second]);
        let mut accepted = HashSet::from([first]);

        assert!(!route_monitor_dependencies_accepted(&required, &accepted));
        // A quote discovers a new tick/bin account and the WS subscription is
        // accepted. Completion must be recomputed after this admission step.
        accepted.insert(second);
        assert!(route_monitor_dependencies_accepted(&required, &accepted));
        assert!(!route_monitor_dependencies_accepted(
            &HashSet::new(),
            &accepted
        ));
    }

    #[test]
    fn removing_an_empty_websocket_shard_reindexes_later_shards() {
        let first = Pubkey::new_unique();
        let later_a = Pubkey::new_unique();
        let later_b = Pubkey::new_unique();
        let mut shard_by_key = HashMap::from([(first, 0), (later_a, 2), (later_b, 4)]);

        shift_ws_shard_indices_after_removal(1, &mut shard_by_key);

        assert_eq!(shard_by_key.get(&first), Some(&0));
        assert_eq!(shard_by_key.get(&later_a), Some(&1));
        assert_eq!(shard_by_key.get(&later_b), Some(&3));
    }

    #[test]
    fn targeted_mainnet_inventory_mode_is_explicit_and_fails_closed() {
        assert!(targeted_mainnet_inventory_mode("mainnet-beta", Some("targeted")).unwrap());
        assert!(!targeted_mainnet_inventory_mode("mainnet-beta", None).unwrap());
        assert!(!targeted_mainnet_inventory_mode("mainnet-beta", Some("full")).unwrap());
        assert!(!targeted_mainnet_inventory_mode("mainnet-beta", Some("onchain")).unwrap());
        assert!(targeted_mainnet_inventory_mode("devnet", Some("targeted")).is_err());
        assert!(targeted_mainnet_inventory_mode("mainnet-beta", Some("unknown")).is_err());
    }

    #[test]
    fn final_route_rejection_reason_uses_explicit_and_simulation_reasons() {
        let no_positive = serde_json::json!({
            "status": "no_positive_size_after_modeled_costs",
            "rejection_reason": "no_evaluated_loan_size_has_positive_profit_after_modeled_costs"
        });
        assert_eq!(
            route_rejection_reason(&no_positive).as_deref(),
            Some("no_evaluated_loan_size_has_positive_profit_after_modeled_costs")
        );

        let quote_rejected = serde_json::json!({
            "status": "quote_rejected",
            "simulation": {"reason": "rpc account unavailable"}
        });
        assert_eq!(
            route_rejection_reason(&quote_rejected).as_deref(),
            Some("rpc account unavailable")
        );

        let positive = serde_json::json!({"status": "positive_candidate_requires_simulation"});
        let awaiting = serde_json::json!({"status": "awaiting_exact_quote"});
        assert_eq!(route_rejection_reason(&positive), None);
        assert_eq!(route_rejection_reason(&awaiting), None);
    }

    #[test]
    fn positive_cost_coverage_is_derived_from_costs_complete_not_status_names() {
        let evaluations = vec![
            serde_json::json!({
                "status": "positive_candidate_requires_simulation",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_estimate_costs_incomplete",
                "costs_complete": false
            }),
            serde_json::json!({
                "status": "positive_future_status",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_missing_cost_metadata"
            }),
            serde_json::json!({
                "status": "quote_rejected",
                "costs_complete": true
            }),
        ];
        assert_eq!(positive_cost_coverage_counts(&evaluations), (2, 2));
    }

    #[test]
    fn parallel_reevaluation_workers_are_bounded_and_default_to_two() {
        assert_eq!(configured_parallel_reeval_workers(None), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("")), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("invalid")), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("0")), 1);
        assert_eq!(configured_parallel_reeval_workers(Some("3")), 3);
        assert_eq!(configured_parallel_reeval_workers(Some("99")), 8);
    }

    #[test]
    fn parallel_quote_results_restore_original_queue_order() {
        let results = order_candidate_batch_results(vec![
            (2, 30, serde_json::json!({ "route": 30 }), 300),
            (0, 10, serde_json::json!({ "route": 10 }), 100),
            (1, 20, serde_json::json!({ "route": 20 }), 200),
        ]);

        assert_eq!(
            results
                .iter()
                .map(|(route, _, _)| *route)
                .collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        assert_eq!(
            results
                .iter()
                .map(|(_, _, duration)| *duration)
                .collect::<Vec<_>>(),
            vec![100, 200, 300]
        );
    }

    #[test]
    fn final_http_drain_timeout_is_configurable_and_bounded() {
        assert_eq!(final_drain_timeout_seconds_from_value(None), 300);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("600")), 600);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("1")), 30);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("99999")), 1_800);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("invalid")), 300);
    }

    #[test]
    fn account_store_recovery_uses_http_after_watch_cutoff_even_if_ws_is_down() {
        assert!(should_recover_account_store(true, false, false, true));
        assert!(!should_recover_account_store(true, false, false, false));
        assert!(should_recover_account_store(true, true, false, true));
        assert!(!should_recover_account_store(false, false, false, true));
        assert!(!should_recover_account_store(false, true, true, false));
    }

    #[test]
    fn quote_drain_readiness_requires_every_live_subscription() {
        assert!(feed_set_ready_for_quote_drain(4, true, true));
        assert!(!feed_set_ready_for_quote_drain(4, true, false));
        assert!(!feed_set_ready_for_quote_drain(4, false, true));
        assert!(!feed_set_ready_for_quote_drain(0, true, true));
    }

    #[test]
    fn websocket_feed_set_requires_a_real_healthy_shard() {
        assert!(!ws_feed_set_is_healthy(0, true));
        assert!(!ws_feed_set_is_healthy(0, false));
        assert!(ws_feed_set_is_healthy(1, true));
        assert!(!ws_feed_set_is_healthy(1, false));
    }

    #[test]
    fn websocket_subscription_limit_is_opt_in_and_validated() {
        assert_eq!(configured_ws_subscription_limit(None).unwrap(), 0);
        assert_eq!(configured_ws_subscription_limit(Some("")).unwrap(), 0);
        assert_eq!(configured_ws_subscription_limit(Some("100")).unwrap(), 100);
        assert!(configured_ws_subscription_limit(Some("invalid")).is_err());
    }

    #[test]
    fn websocket_subscription_queue_deduplicates_and_enforces_cap() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let mut queue = Vec::new();
        let mut seen = HashSet::new();

        assert!(try_queue_ws_account_key(first, &mut queue, &mut seen, 1));
        assert!(try_queue_ws_account_key(first, &mut queue, &mut seen, 1));
        assert!(!try_queue_ws_account_key(second, &mut queue, &mut seen, 1));
        assert_eq!(queue, vec![first]);
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn pool_watch_coverage_counts_healthy_shards_independently() {
        let keys = (0..5).map(|_| Pubkey::new_unique()).collect::<Vec<_>>();
        let healthy = confirmed_ws_subscription_keys(&keys, &[(true, 2), (false, 2), (true, 1)]);
        let pool_watch_keys = [keys[0], keys[2], keys[4]]
            .into_iter()
            .collect::<HashSet<_>>();

        assert_eq!(
            confirmed_pool_universe_watch_key_count(&pool_watch_keys, &healthy),
            2
        );
    }

    #[test]
    fn websocket_confirmed_keys_only_include_healthy_confirmed_shard_ranges() {
        let keys = (0..5).map(|_| Pubkey::new_unique()).collect::<Vec<_>>();
        let confirmed = confirmed_ws_subscription_keys(&keys, &[(true, 2), (false, 2), (true, 1)]);

        assert_eq!(confirmed.len(), 3);
        assert!(confirmed.contains(&keys[0]));
        assert!(confirmed.contains(&keys[1]));
        assert!(!confirmed.contains(&keys[2]));
        assert!(!confirmed.contains(&keys[3]));
        assert!(confirmed.contains(&keys[4]));
    }
}
