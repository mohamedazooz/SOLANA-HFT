use super::*;
use arb_errors::ArbResult;
use providers::{documented_quota, endpoint_weights, WeightedRotation};

/// One WebSocket shard connects to its quota-assigned primary endpoint and
/// keeps the remaining configured endpoints as failovers. Without weights,
/// every shard connects to the first URL and one provider absorbs the whole
/// subscription set (breaking concurrent-connection caps, e.g. Helius free
/// tier = 5 connections).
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

fn confirmed_keys_for_healthy_shards(
    shard_by_key: &HashMap<Pubkey, usize>,
    healthy_shards: &HashSet<usize>,
) -> HashSet<Pubkey> {
    shard_by_key
        .iter()
        .filter_map(|(key, shard)| healthy_shards.contains(shard).then_some(*key))
        .collect()
}

fn route_monitor_is_complete(
    route_keys: &HashSet<Pubkey>,
    subscribed_keys: &HashSet<Pubkey>,
) -> bool {
    !route_keys.is_empty() && route_keys.iter().all(|key| subscribed_keys.contains(key))
}

#[cfg(test)]
mod route_monitor_coverage_tests {
    use super::{confirmed_keys_for_healthy_shards, route_monitor_is_complete};
    use solana_sdk::pubkey::Pubkey;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn dynamic_subscriptions_on_healthy_shards_are_counted() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let third = Pubkey::new_unique();
        let shard_by_key = HashMap::from([(first, 0usize), (second, 1usize), (third, 2usize)]);
        let healthy_shards = HashSet::from([0usize, 2usize]);

        assert_eq!(
            confirmed_keys_for_healthy_shards(&shard_by_key, &healthy_shards),
            HashSet::from([first, third])
        );
    }

    #[test]
    fn route_monitor_becomes_complete_after_all_dependencies_are_subscribed() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let required = HashSet::from([first, second]);
        let mut subscribed = HashSet::from([first]);

        assert!(!route_monitor_is_complete(&required, &subscribed));
        subscribed.insert(second);
        assert!(route_monitor_is_complete(&required, &subscribed));
        assert!(!route_monitor_is_complete(&HashSet::new(), &subscribed));
    }
}

const MAX_QUOTE_REJECTION_RETRIES: u8 = 1;

fn take_quote_rejection_retry(attempts: &mut HashMap<usize, u8>, route_index: usize) -> bool {
    let attempt = attempts.entry(route_index).or_default();
    if *attempt >= MAX_QUOTE_REJECTION_RETRIES {
        false
    } else {
        *attempt += 1;
        true
    }
}

fn mark_ws_routes_dirty<I>(
    routes: I,
    dirty_routes: &mut BTreeSet<usize>,
    dirty_since: &mut HashMap<usize, Instant>,
    ws_dirty_since: &mut HashMap<usize, Instant>,
    quote_rejection_retry_attempts: &mut HashMap<usize, u8>,
    now: Instant,
) -> (usize, usize)
where
    I: IntoIterator<Item = usize>,
{
    let routes = routes.into_iter().collect::<Vec<_>>();
    for route in &routes {
        ws_dirty_since.entry(*route).or_insert(now);
        quote_rejection_retry_attempts.remove(route);
    }
    mark_routes_dirty(routes, dirty_routes, dirty_since, now)
}

#[cfg(test)]
mod ws_dirty_latency_tests {
    use super::{mark_ws_routes_dirty, take_quote_rejection_retry};
    use std::collections::{BTreeSet, HashMap};
    use std::time::Instant;

    #[test]
    fn websocket_update_timestamp_is_recorded_even_for_an_already_dirty_route() {
        let now = Instant::now();
        let mut dirty_routes = BTreeSet::from([3usize]);
        let mut dirty_since = HashMap::from([(3usize, now)]);
        let mut ws_dirty_since = HashMap::new();
        let mut retry_attempts = HashMap::new();

        let (newly_dirty, coalesced) = mark_ws_routes_dirty(
            [3usize],
            &mut dirty_routes,
            &mut dirty_since,
            &mut ws_dirty_since,
            &mut retry_attempts,
            now,
        );

        assert_eq!((newly_dirty, coalesced), (0, 1));
        assert_eq!(ws_dirty_since.get(&3), Some(&now));
    }

    #[test]
    fn transient_quote_rejection_gets_one_retry_and_ws_update_resets_budget() {
        let mut attempts = HashMap::new();
        assert!(take_quote_rejection_retry(&mut attempts, 7));
        assert!(!take_quote_rejection_retry(&mut attempts, 7));

        let now = Instant::now();
        let mut dirty_routes = BTreeSet::new();
        let mut dirty_since = HashMap::new();
        let mut ws_dirty_since = HashMap::new();
        mark_ws_routes_dirty(
            [7usize],
            &mut dirty_routes,
            &mut dirty_since,
            &mut ws_dirty_since,
            &mut attempts,
            now,
        );

        assert!(take_quote_rejection_retry(&mut attempts, 7));
    }
}

fn confirmed_pool_universe_watch_key_count(
    pool_universe_watch_keys: &HashSet<Pubkey>,
    healthy_subscribed_keys: &HashSet<Pubkey>,
) -> usize {
    pool_universe_watch_keys
        .intersection(healthy_subscribed_keys)
        .count()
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

fn ws_feed_set_is_healthy(feed_count: usize, all_feeds_healthy: bool) -> bool {
    // Iterator::all returns true for an empty iterator. An empty feed set is
    // degraded, never healthy; otherwise a failed WS setup can be mistaken for
    // a live feed and route refreshes silently stop.
    feed_count > 0 && all_feeds_healthy
}

fn configured_parallel_reeval_workers(configured: Option<&str>) -> usize {
    configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 4)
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
}

/// Long-lived bounded workers keep HTTP and optimizer work off the WS event
/// loop. Workers receive owned candidates and never mutate scanner state.
fn start_quote_workers(
    worker_count: usize,
    rpc_urls: Vec<String>,
    dex_router: Arc<MultiDexRouter>,
    flash_source: Arc<KaminoKlendAdapter>,
    max_price_impact_limit_bps: u32,
) -> Result<QuoteWorkerPool, Box<dyn Error>> {
    let worker_count = worker_count.clamp(1, 4);
    let (job_sender, job_receiver) =
        crossbeam_channel::bounded::<QuoteTask>(worker_count.saturating_mul(2).max(1));
    let (result_sender, result_receiver) = crossbeam_channel::unbounded::<QuoteResult>();
    let mut workers = Vec::with_capacity(worker_count);

    for worker_index in 0..worker_count {
        let jobs = job_receiver.clone();
        let results = result_sender.clone();
        let rpc_urls = rpc_urls.clone();
        let dex_router = Arc::clone(&dex_router);
        let flash_source = Arc::clone(&flash_source);
        let worker = std::thread::Builder::new()
            .name(format!("solana-hft-quote-{worker_index}"))
            .spawn(move || {
                while let Ok(task) = jobs.recv() {
                    let started_at = Instant::now();
                    let evaluation = evaluate_candidate(
                        &rpc_urls,
                        &task.candidate,
                        dex_router.as_ref(),
                        flash_source.as_ref(),
                        max_price_impact_limit_bps,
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

/// Accept a successful quote only if it uses one coherent HTTP snapshot
/// strictly newer than every WebSocket update observed for that route. A matching
/// route revision alone is not proof that the HTTP provider has caught up.
fn quote_result_freshness(
    route_revisions: &[u64],
    latest_update_slots: &[u64],
    route_index: usize,
    result_revision: u64,
    result_status: Option<&str>,
    result_quote_slot: Option<u64>,
    all_quote_accounts_same_slot: Option<bool>,
) -> Option<QuoteResultFreshness> {
    let current_revision = quote_result_is_current(route_revisions, route_index, result_revision);

    // A worker-level quote rejection has no executable quote to admit. Preserve
    // the current-revision diagnostic rather than retrying an identical failure
    // indefinitely; every successful/non-rejected quote must prove slot freshness.
    if current_revision && result_status == Some("quote_rejected") {
        return Some(QuoteResultFreshness::CurrentRevision);
    }

    let latest_update_slot = latest_update_slots.get(route_index).copied()?;
    let quote_slot = result_quote_slot?;
    let route_revision = route_revisions.get(route_index).copied()?;

    // A slotless WebSocket update cannot certify that an HTTP snapshot contains
    // the changed account state. Wait for a later update with a usable slot.
    if route_revision > 0 && latest_update_slot == 0 {
        return None;
    }
    if all_quote_accounts_same_slot != Some(true) || quote_slot <= latest_update_slot {
        return None;
    }

    if current_revision {
        Some(QuoteResultFreshness::CurrentRevision)
    } else {
        Some(QuoteResultFreshness::NewerCoherentSnapshot)
    }
}

fn record_route_update_slots<I>(routes: I, update_slot: u64, latest_update_slots: &mut [u64])
where
    I: IntoIterator<Item = usize>,
{
    for route in routes {
        if let Some(slot) = latest_update_slots.get_mut(route) {
            // A later slotless notification invalidates prior slot certainty.
            // The next usable notification establishes a new monotonic floor.
            *slot = if update_slot == 0 {
                0
            } else if *slot == 0 {
                update_slot
            } else {
                (*slot).max(update_slot)
            };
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
        bump_route_revisions, invalidate_route_evaluations,
        invalidate_route_evaluations_for_update, queue_post_deadline_retry, quote_result_freshness,
        quote_result_is_current, record_route_update_slots, route_quote_covers_update,
        QuoteResultFreshness,
    };
    use serde_json::json;
    use std::collections::{BTreeSet, HashSet};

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
                Some("positive_after_all_costs"),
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
                quote_result_freshness(
                    &revisions,
                    &latest_slots,
                    0,
                    3,
                    Some("positive_after_all_costs"),
                    slot,
                    coherent,
                ),
                None
            );
        }
    }

    #[test]
    fn unchanged_revision_accepts_non_slot_quote_rejections() {
        let revisions = [4u64];
        let latest_slots = [482_500_020u64];
        assert_eq!(
            quote_result_freshness(
                &revisions,
                &latest_slots,
                0,
                4,
                Some("quote_rejected"),
                None,
                None,
            ),
            Some(QuoteResultFreshness::CurrentRevision)
        );
    }

    #[test]
    fn current_revision_does_not_accept_a_snapshot_older_than_its_ws_update() {
        let revisions = [5u64];
        let latest_slots = [482_500_020u64];

        assert_eq!(
            quote_result_freshness(
                &revisions,
                &latest_slots,
                0,
                5,
                Some("positive_after_all_costs"),
                Some(482_500_021),
                Some(true),
            ),
            Some(QuoteResultFreshness::CurrentRevision)
        );

        for (slot, coherent) in [
            (Some(482_500_020), Some(true)),
            (Some(482_500_019), Some(true)),
            (Some(482_500_021), Some(false)),
            (None, Some(true)),
        ] {
            assert_eq!(
                quote_result_freshness(
                    &revisions,
                    &latest_slots,
                    0,
                    5,
                    Some("positive_after_all_costs"),
                    slot,
                    coherent,
                ),
                None
            );
        }
    }

    #[test]
    fn slotless_update_cannot_be_certified_by_an_unrelated_http_slot() {
        let revisions = [1u64];
        let latest_slots = [0u64];
        assert_eq!(
            quote_result_freshness(
                &revisions,
                &latest_slots,
                0,
                1,
                Some("positive_after_all_costs"),
                Some(482_500_021),
                Some(true),
            ),
            None
        );
    }

    #[test]
    fn route_dependency_slots_are_monotonic_and_route_scoped() {
        let mut slots = vec![0u64; 4];
        record_route_update_slots([1usize, 3, 3], 482_500_020, &mut slots);
        record_route_update_slots([1usize, 2], 482_500_018, &mut slots);
        record_route_update_slots([3usize], 482_500_025, &mut slots);
        record_route_update_slots([3usize], 0, &mut slots);
        assert_eq!(slots, vec![0, 482_500_020, 482_500_018, 0]);
        record_route_update_slots([3usize], 482_500_030, &mut slots);
        assert_eq!(slots, vec![0, 482_500_020, 482_500_018, 482_500_030]);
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

fn pool_universe_subscription_limit(effective_limit: usize) -> usize {
    if effective_limit == 0 {
        0
    } else {
        effective_limit.div_ceil(4)
    }
}

fn pool_universe_group_fits(
    pool_budget_used: usize,
    pool_budget_limit: usize,
    total_used: usize,
    additional: usize,
    total_limit: usize,
) -> bool {
    (pool_budget_limit == 0 || pool_budget_used.saturating_add(additional) <= pool_budget_limit)
        && (total_limit == 0 || total_used.saturating_add(additional) <= total_limit)
}

#[cfg(test)]
mod pool_universe_subscription_budget_tests {
    use super::{pool_universe_group_fits, pool_universe_subscription_limit};

    #[test]
    fn pool_universe_budget_is_independent_of_route_dependencies() {
        assert!(pool_universe_group_fits(0, 80, 240, 80, 320));
        assert!(!pool_universe_group_fits(80, 80, 320, 1, 320));
        assert!(!pool_universe_group_fits(70, 80, 319, 2, 320));
        assert!(pool_universe_group_fits(0, 0, 319, 1, 0));
    }

    #[test]
    fn reserves_three_quarters_of_bounded_ws_budget_for_route_dependencies() {
        assert_eq!(pool_universe_subscription_limit(0), 0);
        assert_eq!(pool_universe_subscription_limit(1), 1);
        assert_eq!(pool_universe_subscription_limit(100), 25);
        assert_eq!(pool_universe_subscription_limit(320), 80);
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

/// Best-effort live monitoring for an already-schedulable route dependency.
/// A WS failure must never abort the RPC-based exact-quote queue.
/// Dynamic keys are always appended to the final shard so the account-key
/// vector remains partitioned by the parallel shard-size vector.
fn try_subscribe_ws_account_key(
    key: Pubkey,
    ws_urls: &[String],
    weighted: bool,
    rotation: &mut WeightedRotation,
    shard_size: usize,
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
    // Risk configuration is immutable for this scanner session. Resolve it
    // once before the hot route-quote loop instead of parsing/validating it
    // concurrently for every exact quote.
    let max_price_impact_limit_bps = arb_config::Config::load_or_default(None)?
        .risk
        .max_price_impact_bps;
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
            if !rpc_urls.contains(&http_url) {
                rpc_urls.push(http_url);
            }
        }
    }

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

    let inventory_discovery_started_at = Instant::now();
    let cached_devnet_inventory = if cluster == "devnet" {
        validate_cached_devnet_inventory()?
    } else {
        None
    };
    let (mut pools, reserves) = if let Some((age_seconds, max_age_seconds)) =
        cached_devnet_inventory
    {
        eprintln!(
            "Devnet inventory cache accepted: age_seconds={age_seconds}, max_age_seconds={max_age_seconds}; full program-account discovery skipped, exact quotes will reload and validate current on-chain state"
        );
        load_inventory()?
    } else if cluster == "devnet" {
        discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?
    } else {
        load_inventory()?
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
    let inventory_coverage = if let Some((age_seconds, max_age_seconds)) = cached_devnet_inventory {
        serde_json::json!({
            "complete": false,
            "source": "cached-devnet-onchain-inventory",
            "age_seconds": age_seconds,
            "max_age_seconds": max_age_seconds,
            "full_live_program_discovery_performed": false,
            "exact_quote_live_state_revalidation": true
        })
    } else if cluster == "devnet" {
        serde_json::Value::Null
    } else {
        discovery::inventory_coverage()
    };
    let best_reserve = select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    let inventory_discovery_elapsed_us =
        u64::try_from(inventory_discovery_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);

    let inventory_export_path = if cached_devnet_inventory.is_none() {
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
        let mut export_reserves = best_reserve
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
            "Devnet inventory export complete: pools={}, active_reserves={}, path={}",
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
    // Keep public RPC WebSocket usage bounded. The budget includes the Clock
    // subscription and can be raised only after provider quotas are verified.
    let ws_account_budget = std::env::var("SCAN_WS_MAX_ACCOUNTS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(320);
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
        .clamp(1, 4);
    // One bounded quote wave per event-loop turn. The smaller of the
    // configured queue budget and worker count keeps WS draining responsive.
    let max_reevals_per_tick = requested_max_reevals_per_tick.min(parallel_reeval_workers);
    eprintln!(
        "route quote workers: parallel={}, per_event_loop_batch={}, requested_batch={}",
        parallel_reeval_workers, max_reevals_per_tick, requested_max_reevals_per_tick
    );
    let quote_workers = start_quote_workers(
        parallel_reeval_workers,
        rpc_urls.clone(),
        Arc::clone(&dex_router),
        Arc::new(flash_source.clone()),
        max_price_impact_limit_bps,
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
    let route_initial_subscription_limit =
        pool_universe_subscription_limit(effective_ws_subscription_limit);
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
        if route_initial_subscription_limit > 0
            && ws_account_keys.len().saturating_add(additional) > route_initial_subscription_limit
        {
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
                route_initial_subscription_limit,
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
    // Allocate a bounded WS budget in three stages: 25% for initial
    // pool/vault route keys, 25% for broad pool-universe discovery, and the
    // remaining 50% for post-quote DLMM bin / CLMM tick-array dependencies.
    let pool_universe_watch_limit =
        pool_universe_subscription_limit(effective_ws_subscription_limit);
    let mut pool_universe_budget_keys = HashSet::new();
    let mut ranked_pools = pools.iter().collect::<Vec<_>>();
    ranked_pools.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then_with(|| a.dex.cmp(b.dex))
            .then_with(|| a.key.cmp(&b.key))
    });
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
        if !pool_universe_group_fits(
            pool_universe_budget_keys.len(),
            pool_universe_watch_limit,
            ws_account_keys.len(),
            additional,
            effective_ws_subscription_limit,
        ) {
            for key in group {
                if !subscribed_keys.contains(&key) {
                    ws_subscription_keys_skipped.insert(key);
                }
            }
            continue;
        }
        for key in group {
            if !subscribed_keys.contains(&key) {
                if !try_queue_ws_account_key(
                    key,
                    &mut ws_account_keys,
                    &mut subscribed_keys,
                    effective_ws_subscription_limit,
                ) {
                    ws_subscription_keys_skipped.insert(key);
                    continue;
                }
                pool_universe_budget_keys.insert(key);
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
        route_monitor_complete[route_index] =
            route_monitor_is_complete(&route_monitor_accounts[route_index], &subscribed_keys);
    }

    let weighted_sharding = std::env::var("WEIGHTED_WS_SHARDING").as_deref() != Ok("0");
    let mut ws_rotation = WeightedRotation::new(endpoint_weights(&ws_urls));
    let expected_ws_shards = ws_account_keys.len().div_ceil(ws_shard_size);
    eprintln!(
        "WebSocket subscription plan: accounts={}, budget={}, shards={}, shard_size={}, configured_endpoints={}",
        ws_account_keys.len(),
        ws_account_budget,
        expected_ws_shards,
        ws_shard_size,
        ws_urls.len()
    );
    let mut feeds: Vec<SolanaWebSocketProvider> = Vec::new();
    let mut feed_shard_sizes: Vec<usize> = Vec::new();
    eprintln!(
        "Opening WebSocket account feeds: accounts={}, budget={}, shards={}, shard_size={}, endpoints={}, cluster={}",
        ws_account_keys.len(),
        ws_account_budget,
        expected_ws_shards,
        ws_shard_size,
        ws_urls.len(),
        cluster
    );
    for (shard_index, chunk) in ws_account_keys.chunks(ws_shard_size).enumerate() {
        let mut feed = match connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation) {
            Ok(feed) => feed,
            Err(error) => {
                let mut safe_error = error.to_string();
                for endpoint in &ws_urls {
                    safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                }
                eprintln!(
                    "WebSocket shard {}/{} unavailable (accounts={}, endpoints={}): {}; continuing with RPC quote queue",
                    shard_index + 1,
                    expected_ws_shards,
                    chunk.len(),
                    ws_urls.len(),
                    safe_error
                );
                break;
            }
        };
        if let Err(error) = feed.subscribe(chunk) {
            let mut safe_error = error.to_string();
            for endpoint in &ws_urls {
                safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
            }
            eprintln!(
                "WebSocket shard {}/{} subscription failed (accounts={}): {}; continuing with RPC quote queue",
                shard_index + 1,
                expected_ws_shards,
                chunk.len(),
                safe_error
            );
            break;
        }
        feeds.push(feed);
        feed_shard_sizes.push(chunk.len());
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
    let confirmed_account_count = feed_shard_sizes.iter().sum::<usize>();
    let confirmed_keys = confirmed_ws_subscription_keys(
        &ws_account_keys[..confirmed_account_count.min(ws_account_keys.len())],
        &shard_confirmation,
    );
    // Map every acknowledged account to its owning shard. Dynamic account
    // retirement must unsubscribe from the same socket that accepted it.
    let mut ws_shard_by_key = HashMap::<Pubkey, usize>::with_capacity(confirmed_keys.len());
    let mut shard_offset = 0usize;
    for (shard_index, (is_confirmed, shard_size)) in shard_confirmation.iter().enumerate() {
        if *is_confirmed {
            for key in ws_account_keys
                .iter()
                .skip(shard_offset)
                .take(*shard_size)
                .filter(|key| confirmed_keys.contains(*key))
            {
                ws_shard_by_key.insert(*key, shard_index);
            }
        }
        shard_offset = shard_offset.saturating_add(*shard_size);
    }
    // Keep only keys belonging to acknowledged healthy shards. This also lets
    // a later inventory refresh retry keys left behind by a failed WS shard.
    ws_account_keys.retain(|key| confirmed_keys.contains(key));
    subscribed_keys = confirmed_keys;
    for (complete, required_keys) in route_monitor_complete
        .iter_mut()
        .zip(route_monitor_accounts.iter())
    {
        *complete = route_monitor_is_complete(required_keys, &subscribed_keys);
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
    let mut exact_route_reevaluations = 0usize;
    let mut queued_exact_quotes = 0usize;
    let mut websocket_triggered_route_refreshes = 0usize;
    let mut ws_route_trigger_events = 0usize;
    let mut ws_routes_marked_dirty = 0usize;
    let mut ws_coalesced_dirty_marks = 0usize;
    let mut deferred_route_queue_depth_accumulator = 0usize;
    let mut ws_max_event_batch = 0usize;
    let mut ws_loop_iterations = 0usize;
    // Queue wait and actual quote duration are separate metrics. The old
    // latency metric measured dirty-queue age, not the quote's execution time.
    let mut reevaluation_latency_samples_us = Vec::new();
    let mut reevaluation_duration_samples_us = Vec::new();
    let mut ws_dirty_since = HashMap::<usize, Instant>::new();
    let mut quote_rejection_retry_attempts = HashMap::<usize, u8>::new();
    let mut ws_reevaluation_latency_samples_us = Vec::new();
    let mut ws_reevaluation_duration_samples_us = Vec::new();
    let mut feed_healthy = ws_feed_set_is_healthy(
        feeds.len(),
        feeds.iter().all(SolanaWebSocketProvider::is_healthy),
    );
    let mut dirty_routes: BTreeSet<usize> = (0..candidates.len()).collect();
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
    let mut next_rescan = Instant::now() + Duration::from_secs(rescan_seconds);
    let websocket_watch_started_at = Instant::now();

    // The finite watch cutoff stops new inventory scans and WS invalidations.
    // Drain every pre-cutoff dirty candidate, then allow at most one stale-result
    // retry per route so the final report does not silently omit queued routes.
    while watch_seconds == 0
        || Instant::now() < deadline
        || !dirty_routes.is_empty()
        || !in_flight_routes.is_empty()
        || !stale_quote_routes.is_empty()
        || !post_deadline_retry_routes.is_empty()
    {
        ws_loop_iterations += 1;
        if (watch_seconds == 0 || Instant::now() < deadline) && Instant::now() >= next_rescan {
            let (mut fresh_pools, fresh_reserves) = if cluster == "devnet" {
                discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?
            } else {
                load_inventory()?
            };
            fresh_pools.sort_by_key(|pool| (pool.dex, pool.key));
            fresh_pools.dedup_by_key(|pool| pool.key);
            let fresh_best =
                select_active_kamino_reserves(&rpc_urls, &fresh_reserves, &flash_source)?;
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
            // inventory refresh, independently from RPC route quote eligibility.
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
                    if !pool_universe_group_fits(
                        pool_universe_budget_keys.len(),
                        pool_universe_watch_limit,
                        ws_account_keys.len(),
                        1,
                        effective_ws_subscription_limit,
                    ) {
                        ws_subscription_keys_skipped.insert(key);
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
                        ws_subscription_keys_skipped.insert(key);
                        continue;
                    }
                    if let Some(shard_index) = try_subscribe_ws_account_key(
                        key,
                        &ws_urls,
                        weighted_sharding,
                        &mut ws_rotation,
                        ws_shard_size,
                        &mut feeds,
                        &mut feed_shard_sizes,
                    ) {
                        ws_shard_by_key.insert(key, shard_index);
                        pool_universe_budget_keys.insert(key);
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
                Duration::from_millis(50)
            } else {
                Duration::ZERO
            };
            let first_event = match feed.next_event(timeout) {
                Ok(event) => event,
                Err(error) => {
                    ws_disconnect_events += 1;
                    ws_reconnect_pending = true;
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
        if watch_seconds > 0 && Instant::now() >= deadline {
            events.clear();
        }
        for event in events {
            match event {
                FeedEvent::Account(update) => {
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
                        let (marked, coalesced) = mark_ws_routes_dirty(
                            routes_to_refresh,
                            &mut dirty_routes,
                            &mut dirty_since,
                            &mut ws_dirty_since,
                            &mut quote_rejection_retry_attempts,
                            Instant::now(),
                        );
                        ws_routes_marked_dirty += marked;
                        ws_coalesced_dirty_marks += coalesced;
                    }
                }
                FeedEvent::AccountBatch(updates) => {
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
                            let (marked, coalesced) = mark_ws_routes_dirty(
                                routes_to_refresh,
                                &mut dirty_routes,
                                &mut dirty_since,
                                &mut ws_dirty_since,
                                &mut quote_rejection_retry_attempts,
                                Instant::now(),
                            );
                            ws_routes_marked_dirty += marked;
                            ws_coalesced_dirty_marks += coalesced;
                        }
                    }
                }
                FeedEvent::Slot { slot } => {
                    ws_slot_notifications += 1;
                    ws_head_slot = ws_head_slot.max(slot);
                }
                FeedEvent::Disconnected { provider, reason } => {
                    ws_disconnect_events += 1;
                    ws_reconnect_pending = true;
                    // A disconnect breaks continuity. Do not compare pre-gap WS
                    // account slots with updates received after reconnect.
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

        let all_feeds_healthy = ws_feed_set_is_healthy(
            feeds.len(),
            feeds.iter().all(SolanaWebSocketProvider::is_healthy),
        );
        if (watch_seconds == 0 || Instant::now() < deadline) && all_feeds_healthy && !feed_healthy {
            let quoteable_route_count = exact_evaluations.len();
            invalidate_route_evaluations(
                &mut exact_evaluations,
                0..quoteable_route_count,
                "websocket_feed_recovered",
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
            eprintln!("all WebSocket shards recovered; reconciling every tracked route");
        }
        feed_healthy = all_feeds_healthy;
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
                    "dirty_queue_wait_sample_count": reevaluation_latency_samples_us.len(),
                    "dirty_queue_wait_p50_us": latency_percentile_us(&reevaluation_latency_samples_us, 50),
                    "dirty_queue_wait_p95_us": latency_percentile_us(&reevaluation_latency_samples_us, 95),
                    "ws_event_to_quote_sample_count": ws_reevaluation_latency_samples_us.len(),
                    "ws_event_to_quote_p50_us": latency_percentile_us(&ws_reevaluation_latency_samples_us, 50),
                    "ws_event_to_quote_p95_us": latency_percentile_us(&ws_reevaluation_latency_samples_us, 95),
                    "quote_execution_duration_p50_us": latency_percentile_us(&reevaluation_duration_samples_us, 50),
                    "quote_execution_duration_p95_us": latency_percentile_us(&reevaluation_duration_samples_us, 95),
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
                result.evaluation.get("status").and_then(Value::as_str),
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
        // Dependency expansion consumes the reserved route budget. Process
        // completed results in candidate-priority order so faster low-priority
        // routes cannot starve the best-ranked routes of live monitoring.
        evaluated_batch.sort_unstable_by_key(|(route_index, _, _)| *route_index);
        for (route_index, mut evaluation, evaluation_duration_us) in evaluated_batch {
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
            let is_retryable_quote_rejection = evaluation.get("status").and_then(Value::as_str)
                == Some("quote_rejected")
                && evaluation.get("retryable").and_then(Value::as_bool) == Some(true);
            if !is_retryable_quote_rejection {
                if let Some(started) = ws_dirty_since.remove(&route_index) {
                    let is_coherent_exact_quote = evaluation
                        .get("quote_slot")
                        .and_then(Value::as_u64)
                        .is_some()
                        && evaluation
                            .get("all_quote_accounts_same_slot")
                            .and_then(Value::as_bool)
                            == Some(true)
                        && evaluation.get("status").and_then(Value::as_str)
                            != Some("quote_rejected");
                    if is_coherent_exact_quote {
                        let elapsed_us =
                            started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                        if ws_reevaluation_latency_samples_us.len() >= 4_096 {
                            ws_reevaluation_latency_samples_us.drain(..2_048);
                            ws_reevaluation_duration_samples_us.drain(..2_048);
                        }
                        ws_reevaluation_latency_samples_us.push(elapsed_us);
                        ws_reevaluation_duration_samples_us.push(evaluation_duration_us);
                    }
                }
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
                    ws_subscription_keys_skipped.remove(&key);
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
                ws_subscription_keys_skipped.remove(&key);
                let routes = account_routes.entry(key).or_default();
                if !routes.contains(&route_index) {
                    routes.push(route_index);
                }
            }
            if let (Some(complete), Some(route_keys)) = (
                route_monitor_complete.get_mut(route_index),
                route_monitor_accounts.get(route_index),
            ) {
                *complete = route_monitor_is_complete(route_keys, &subscribed_keys);
            }
            if is_retryable_quote_rejection {
                if take_quote_rejection_retry(&mut quote_rejection_retry_attempts, route_index) {
                    dirty_routes.insert(route_index);
                    dirty_since.insert(route_index, Instant::now());
                } else {
                    evaluation["status"] = serde_json::json!("quote_rejected_retry_exhausted");
                    evaluation["reason"] = serde_json::json!(
                        "transient quote failure persisted after one bounded retry; route parked until the next account update or inventory refresh"
                    );
                    ws_dirty_since.remove(&route_index);
                    quote_rejection_retry_attempts.remove(&route_index);
                }
            } else {
                quote_rejection_retry_attempts.remove(&route_index);
            }
            log_route_event("route_reevaluated", route_index, ws_head_slot, &evaluation);
            exact_evaluations[route_index] = evaluation;
            exact_route_reevaluations += 1;
        }

        // Submit new quotes without waiting. The queue and worker count are
        // bounded; in-flight routes cannot be submitted twice.
        let accepting_live_work = watch_seconds == 0 || Instant::now() < deadline;
        let dirty = if accepting_live_work {
            take_dirty_budget_excluding(
                &mut dirty_routes,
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
        .len()
        .saturating_sub(unquoted_candidate_route_count);

    // These are final per-route states, not event counts: a route re-evaluated
    // many times contributes only its latest state to the opportunity totals.
    let mut final_route_status_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut final_rejection_reason_counts = std::collections::BTreeMap::<String, usize>::new();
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

        if status == "quote_rejected" {
            let reason_label = evaluation
                .get("reason")
                .and_then(Value::as_str)
                .map(|reason| {
                    reason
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
                        .to_string()
                })
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| "unclassified".to_string());
            *final_rejection_reason_counts
                .entry(reason_label)
                .or_default() += 1;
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
    let healthy_shards = feeds
        .iter()
        .enumerate()
        .filter_map(|(shard_index, feed)| {
            let expected_count = feed_shard_sizes.get(shard_index).copied().unwrap_or(0);
            (feed.is_healthy() && feed.confirmed_subscription_count() == expected_count)
                .then_some(shard_index)
        })
        .collect::<HashSet<_>>();
    let healthy_subscribed_keys =
        confirmed_keys_for_healthy_shards(&ws_shard_by_key, &healthy_shards);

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
            .filter(|key| !subscribed_keys.contains(*key))
            .count()
    );
    put!(
        "ws_subscription_account_limit",
        max_ws_subscription_accounts
    );
    put!(
        "ws_subscription_keys_skipped_by_limit",
        ws_subscription_keys_skipped
            .iter()
            .filter(|key| !subscribed_keys.contains(*key))
            .count()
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
        "route_quote_scheduling",
        serde_json::json!({
            "mode": "single_fair_dirty_route_queue_with_persistent_bounded_workers",
            "event_loop_blocks_on_quote": false,
            "worker_queue_capacity": parallel_reeval_workers.saturating_mul(2),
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
            "max_parallel_reeval_workers": 4,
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
        "final_unique_route_rejection_reason_counts",
        final_rejection_reason_counts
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
    put!("exact_route_reevaluations", exact_route_reevaluations);
    put!("queued_exact_quotes", queued_exact_quotes);
    put!("quote_jobs_submitted", quote_jobs_submitted);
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
        "ws_reevaluation_latency_sample_count",
        ws_reevaluation_latency_samples_us.len()
    );
    put!(
        "ws_reevaluation_latency_pending_routes",
        ws_dirty_since.len()
    );
    put!(
        "ws_reevaluation_latency_p50_us",
        latency_percentile_us(&ws_reevaluation_latency_samples_us, 50)
    );
    put!(
        "ws_reevaluation_latency_p95_us",
        latency_percentile_us(&ws_reevaluation_latency_samples_us, 95)
    );
    put!(
        "ws_reevaluation_latency_p99_us",
        latency_percentile_us(&ws_reevaluation_latency_samples_us, 99)
    );
    put!(
        "ws_reevaluation_duration_p50_us",
        latency_percentile_us(&ws_reevaluation_duration_samples_us, 50)
    );
    put!(
        "ws_reevaluation_duration_p95_us",
        latency_percentile_us(&ws_reevaluation_duration_samples_us, 95)
    );
    put!(
        "route_dirty_queue_wait_p50_us",
        latency_percentile_us(&reevaluation_latency_samples_us, 50)
    );
    put!(
        "route_dirty_queue_wait_p95_us",
        latency_percentile_us(&reevaluation_latency_samples_us, 95)
    );
    put!(
        "quote_execution_duration_p50_us",
        latency_percentile_us(&reevaluation_duration_samples_us, 50)
    );
    put!(
        "quote_execution_duration_p95_us",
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
    put!("exact_quote_evaluations", exact_evaluations);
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
            "fully_costed_positive": "positive after the scanner's configured base fee, sampled-or-conservative priority fee, tip policy, and loan-mint valuation; still requires transaction simulation",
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
            "ws_subscription_keys_skipped_by_limit": ws_subscription_keys_skipped.len(),
            "websocket_watch_elapsed_us": websocket_watch_elapsed_us,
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

/// Count positive exact evaluations by whether every modeled cost input is complete.
fn positive_cost_coverage_counts(exact_evaluations: &[Value]) -> (usize, usize) {
    let mut fully_costed = 0usize;
    let mut costs_incomplete = 0usize;

    for evaluation in exact_evaluations {
        let is_positive = evaluation
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.starts_with("positive_"));
        if !is_positive {
            continue;
        }

        if evaluation.get("costs_complete").and_then(Value::as_bool) == Some(true) {
            fully_costed = fully_costed.saturating_add(1);
        } else {
            costs_incomplete = costs_incomplete.saturating_add(1);
        }
    }

    (fully_costed, costs_incomplete)
}

#[cfg(test)]
mod route_queue_tests {
    use super::{
        configured_parallel_reeval_workers, configured_ws_subscription_limit,
        confirmed_pool_universe_watch_key_count, confirmed_ws_subscription_keys,
        order_candidate_batch_results, positive_cost_coverage_counts,
        release_unused_route_dependencies, shift_ws_shard_indices_after_removal,
        try_queue_ws_account_key, ws_feed_set_is_healthy,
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
    fn parallel_reevaluation_workers_are_bounded_and_default_to_two() {
        assert_eq!(configured_parallel_reeval_workers(None), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("")), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("invalid")), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("0")), 1);
        assert_eq!(configured_parallel_reeval_workers(Some("3")), 3);
        assert_eq!(configured_parallel_reeval_workers(Some("99")), 4);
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
