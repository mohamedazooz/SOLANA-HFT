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
        .unwrap_or(4)
        .clamp(1, 8)
}

/// Count positive exact evaluations by whether every modeled cost input is complete.
fn positive_cost_coverage_counts(exact_evaluations: &[Value]) -> (usize, usize) {
    let mut fully_costed = 0usize;
    let mut costs_incomplete = 0usize;

    for item in exact_evaluations {
        let is_positive = item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.starts_with("positive_"));
        if !is_positive {
            continue;
        }

        if item.get("costs_complete").and_then(Value::as_bool) == Some(true) {
            fully_costed = fully_costed.saturating_add(1);
        } else {
            costs_incomplete = costs_incomplete.saturating_add(1);
        }
    }

    (fully_costed, costs_incomplete)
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

enum QuoteSubmitError {
    Full(Box<QuoteTask>),
    Disconnected(Box<QuoteTask>),
}

struct QuoteResult {
    route_index: usize,
    revision: u64,
    evaluation: Value,
    duration_us: u64,
}

struct QuoteWorkerPool {
    jobs: crossbeam_channel::Sender<QuoteTask>,
    results: crossbeam_channel::Receiver<QuoteResult>,
    _workers: Vec<std::thread::JoinHandle<()>>,
}

impl QuoteWorkerPool {
    fn try_submit(&self, task: QuoteTask) -> Result<(), QuoteSubmitError> {
        self.jobs.try_send(task).map_err(|error| match error {
            crossbeam_channel::TrySendError::Full(task) => QuoteSubmitError::Full(Box::new(task)),
            crossbeam_channel::TrySendError::Disconnected(task) => {
                QuoteSubmitError::Disconnected(Box::new(task))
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

/// Isolate a route evaluation panic so one malformed or unexpected pool
/// state cannot kill a persistent worker and strand the route in-flight.
fn evaluate_quote_safely<F>(evaluate: F) -> Result<Value, String>
where
    F: FnOnce() -> Result<Value, Box<dyn Error>>,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(evaluate)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("quote evaluator panicked; persistent worker recovered".to_string()),
    }
}

/// Long-lived bounded workers keep HTTP and optimizer work off the WS event
/// loop. Every job owns its candidate and revision; no mutable scanner state is
/// shared with the worker thread.
fn start_quote_workers(
    worker_count: usize,
    rpc_urls: Vec<String>,
    dex_router: Arc<MultiDexRouter>,
    flash_source: Arc<KaminoKlendAdapter>,
    max_price_impact_limit_bps: u32,
) -> Result<QuoteWorkerPool, Box<dyn Error>> {
    let worker_count = worker_count.clamp(1, 8);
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
                    let evaluation = match evaluate_quote_safely(|| {
                        evaluate_candidate(
                            &rpc_urls,
                            &task.candidate,
                            dex_router.as_ref(),
                            flash_source.as_ref(),
                            max_price_impact_limit_bps,
                        )
                    }) {
                        Ok(evaluation) => evaluation,
                        Err(reason) => serde_json::json!({
                            "status": "quote_rejected",
                            "loan_mint": task.candidate.loan_mint,
                            "pool_a": task.candidate.pool_a,
                            "pool_b": task.candidate.pool_b,
                            "reason": reason
                        }),
                    };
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

fn quote_result_is_current(
    route_revisions: &[u64],
    route_index: usize,
    result_revision: u64,
) -> bool {
    route_revisions.get(route_index).copied() == Some(result_revision)
}

#[cfg(test)]
mod quote_revision_tests {
    use super::{bump_route_revisions, evaluate_quote_safely, quote_result_is_current};

    #[test]
    fn quote_worker_converts_panics_to_rejections_without_unwinding() {
        let result = evaluate_quote_safely(
            || -> Result<serde_json::Value, Box<dyn std::error::Error>> {
                panic!("simulated adapter panic");
            },
        );
        assert_eq!(
            result,
            Err("quote evaluator panicked; persistent worker recovered".to_string())
        );
        let later =
            evaluate_quote_safely(|| Ok(serde_json::json!({"status": "positive_candidate"})));
        assert_eq!(
            later,
            Ok(serde_json::json!({"status": "positive_candidate"}))
        );
    }

    #[test]
    fn quote_worker_preserves_regular_evaluation_errors() {
        let result = evaluate_quote_safely(|| {
            Err(Box::new(std::io::Error::other("snapshot unavailable"))
                as Box<dyn std::error::Error>)
        });
        assert_eq!(result, Err("snapshot unavailable".to_string()));
    }

    #[test]
    fn quote_results_are_accepted_only_for_the_current_route_revision() {
        let revisions = [4u64, 9, 12];
        assert!(quote_result_is_current(&revisions, 1, 9));
        assert!(!quote_result_is_current(&revisions, 1, 8));
        assert!(!quote_result_is_current(&revisions, 3, 0));
    }

    #[test]
    fn updates_invalidate_only_the_affected_route_revisions() {
        let mut revisions = vec![0u64; 4];
        bump_route_revisions([1usize, 3, 3], &mut revisions);
        assert_eq!(revisions, vec![0, 1, 0, 2]);
    }

    #[test]
    fn route_revisions_saturate_without_wrapping_to_a_valid_old_revision() {
        let mut revisions = vec![u64::MAX];
        bump_route_revisions([0usize], &mut revisions);
        assert_eq!(revisions, vec![u64::MAX]);
    }

    #[test]
    fn out_of_range_routes_do_not_panic_or_mutate_other_revisions() {
        let mut revisions = vec![4u64, 8];
        bump_route_revisions([usize::MAX, 1], &mut revisions);
        assert_eq!(revisions, vec![4, 9]);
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

/// One asynchronous account-subscription request, owned by its shard until ACK.
struct PendingWsSubscription {
    shard_index: usize,
    request: arb_ingestion::PendingAccountSubscription,
}

/// Enqueue dependency subscriptions without waiting for server ACKs on the
/// scanner thread. Dynamic subscriptions use only the final pre-opened shard:
/// opening another socket is a connection operation and must not block the
/// latency-sensitive event loop.
fn try_subscribe_ws_account_keys(
    keys: &[Pubkey],
    shard_size: usize,
    feeds: &mut [SolanaWebSocketProvider],
    feed_shard_sizes: &[usize],
    feed_shard_pending_sizes: &mut [usize],
    pending_subscriptions: &mut Vec<PendingWsSubscription>,
    pending_ws_subscription_keys: &mut HashSet<Pubkey>,
) -> Vec<Pubkey> {
    if feeds.is_empty() || shard_size == 0 {
        return Vec::new();
    }

    let mut seen = HashSet::with_capacity(keys.len());
    let mut pending = keys
        .iter()
        .copied()
        .filter(|key| seen.insert(*key))
        .collect::<Vec<_>>();
    let mut accepted = Vec::with_capacity(pending.len());

    while !pending.is_empty() {
        let Some(shard_index) = feeds.len().checked_sub(1) else {
            break;
        };
        let confirmed = feed_shard_sizes.get(shard_index).copied().unwrap_or(0);
        let in_flight = feed_shard_pending_sizes
            .get(shard_index)
            .copied()
            .unwrap_or(0);
        let capacity = shard_size.saturating_sub(confirmed.saturating_add(in_flight));
        if capacity == 0 {
            // Do not open a new socket from the hot event loop. The startup
            // shard/account budget must be configured for the required universe.
            break;
        }

        let take = capacity.min(pending.len());
        let batch = pending.drain(..take).collect::<Vec<_>>();
        match feeds[shard_index].request_subscribe(&batch) {
            Ok(Some(request)) => {
                feed_shard_pending_sizes[shard_index] =
                    feed_shard_pending_sizes[shard_index].saturating_add(batch.len());
                pending_subscriptions.push(PendingWsSubscription {
                    shard_index,
                    request,
                });
                pending_ws_subscription_keys.extend(batch.iter().copied());
                accepted.extend(batch);
            }
            Ok(None) => {
                // The provider already owns an active or pending request but
                // this scanner has no matching local ACK record. Do not report
                // it as newly subscribed; a later reconciliation can retry.
                break;
            }
            Err(error) => {
                eprintln!("WebSocket async subscription enqueue failed: {error}");
                break;
            }
        }
    }

    accepted
}

/// Drain accountSubscribe ACKs without blocking WS event ingestion. Successful
/// ACKs invalidate affected route quotes once more so the first quote after
/// subscription closes the snapshot-to-subscription race.
/// A route is complete only when every required key is locally tracked and
/// the server has acknowledged it. Pending requests must never inflate coverage.
fn route_monitor_is_complete(
    required_keys: &HashSet<Pubkey>,
    subscribed_keys: &HashSet<Pubkey>,
    pending_ws_subscription_keys: &HashSet<Pubkey>,
) -> bool {
    required_keys
        .iter()
        .all(|key| subscribed_keys.contains(key) && !pending_ws_subscription_keys.contains(key))
}

/// Return only keys that have not already been accepted locally. A key awaiting
/// ACK is already in subscribed_keys; it must not block requesting other
/// missing dependencies for the same route.
fn missing_route_monitor_keys(
    required_keys: &HashSet<Pubkey>,
    subscribed_keys: &HashSet<Pubkey>,
) -> Vec<Pubkey> {
    let mut missing = required_keys
        .iter()
        .filter(|key| !subscribed_keys.contains(*key))
        .copied()
        .collect::<Vec<_>>();
    missing.sort_unstable();
    missing
}

struct WsSubscriptionAckState<'a> {
    feeds: &'a mut [SolanaWebSocketProvider],
    pending_subscriptions: &'a mut Vec<PendingWsSubscription>,
    feed_shard_pending_sizes: &'a mut [usize],
    feed_shard_sizes: &'a mut [usize],
    ws_account_keys: &'a mut Vec<Pubkey>,
    subscribed_keys: &'a mut HashSet<Pubkey>,
    ws_subscription_keys_skipped: &'a mut HashSet<Pubkey>,
    pending_ws_subscription_keys: &'a mut HashSet<Pubkey>,
    account_routes: &'a mut HashMap<Pubkey, Vec<usize>>,
    route_monitor_complete: &'a mut [bool],
    route_monitor_accounts: &'a [HashSet<Pubkey>],
    route_revisions: &'a mut [u64],
    dirty_routes: &'a mut BTreeSet<usize>,
    dirty_since: &'a mut HashMap<usize, Instant>,
}

impl WsSubscriptionAckState<'_> {
    fn poll(self) -> (usize, usize, usize) {
        let Self {
            feeds,
            pending_subscriptions,
            feed_shard_pending_sizes,
            feed_shard_sizes,
            ws_account_keys,
            subscribed_keys,
            ws_subscription_keys_skipped,
            pending_ws_subscription_keys,
            account_routes,
            route_monitor_complete,
            route_monitor_accounts,
            route_revisions,
            dirty_routes,
            dirty_since,
        } = self;

        let mut successful_keys = 0usize;
        let mut failed_keys = 0usize;
        let mut marked_dirty = 0usize;
        let mut index = 0usize;

        while index < pending_subscriptions.len() {
            let result = match pending_subscriptions[index].request.try_result() {
                Ok(Some(result)) => result,
                Ok(None) => {
                    index += 1;
                    continue;
                }
                Err(error) => Err(format!("subscription ACK channel closed: {error}")),
            };

            let pending = pending_subscriptions.swap_remove(index);
            let shard_index = pending.shard_index;
            let acknowledged = result.is_ok();
            let keys = match feeds.get_mut(shard_index) {
                Some(feed) => feed.finish_subscription_request(pending.request, acknowledged),
                None => Vec::new(),
            };
            if let Some(pending_count) = feed_shard_pending_sizes.get_mut(shard_index) {
                *pending_count = pending_count.saturating_sub(keys.len());
            }

            if acknowledged {
                if let Some(shard_count) = feed_shard_sizes.get_mut(shard_index) {
                    *shard_count = shard_count.saturating_add(keys.len());
                }
                let mut affected_routes = HashSet::new();
                for key in &keys {
                    pending_ws_subscription_keys.remove(key);
                    ws_subscription_keys_skipped.remove(key);
                    if let Some(routes) = account_routes.get(key) {
                        affected_routes.extend(routes.iter().copied());
                    }
                }
                bump_route_revisions(affected_routes.iter().copied(), route_revisions);
                let (marked, _) =
                    mark_routes_dirty(affected_routes, dirty_routes, dirty_since, Instant::now());
                marked_dirty = marked_dirty.saturating_add(marked);
                successful_keys = successful_keys.saturating_add(keys.len());
            } else {
                let failed = keys.iter().copied().collect::<HashSet<_>>();
                subscribed_keys.retain(|key| !failed.contains(key));
                ws_account_keys.retain(|key| !failed.contains(key));
                for key in &keys {
                    pending_ws_subscription_keys.remove(key);
                    ws_subscription_keys_skipped.insert(*key);
                    account_routes.remove(key);
                }
                failed_keys = failed_keys.saturating_add(keys.len());
                if let Err(reason) = result {
                    eprintln!("WebSocket account subscription ACK failed: {reason}");
                }
            }
        }

        for (complete, required_keys) in route_monitor_complete
            .iter_mut()
            .zip(route_monitor_accounts.iter())
        {
            *complete = route_monitor_is_complete(
                required_keys,
                subscribed_keys,
                pending_ws_subscription_keys,
            );
        }

        (successful_keys, failed_keys, marked_dirty)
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
    let wsol = reserves
        .get(&WSOL_MINT)
        .cloned()
        .ok_or("SCAN_BASE_CURRENCY=SOL requires an active, flash-loanable Kamino WSOL reserve")?;
    Ok(HashMap::from([(WSOL_MINT, wsol)]))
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

    // Risk configuration is process-static for this scan. Load it once rather
    // than performing filesystem/config work inside every route quote.
    let max_price_impact_limit_bps = arb_config::Config::load_or_default(None)?
        .risk
        .max_price_impact_bps;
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
        "{} flash-loanable Kamino reserve mints discovered",
        best_reserve.len()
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
    let (mut candidates, route_candidate_limit_reached) = if sol_base_only {
        let candidates = build_global_candidates(
            &pools,
            &strategy_reserves,
            max_route_hops,
            max_route_candidates,
        );
        let limit_reached = candidates.len() >= max_route_candidates;
        (candidates, limit_reached)
    } else {
        build_candidates_bounded(
            &pools,
            &strategy_reserves,
            wsol_reserve,
            max_route_candidates,
        )
    };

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
    prioritize_candidates(&mut candidates);
    candidates.truncate(max_route_candidates);
    let mut schedulable_route_count = candidates.len();
    let route_build_elapsed_us =
        u64::try_from(route_build_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    // Every route starts unquoted and enters the same dirty-route queue.
    // There is no separate initial exact batch or route-level exact quota.
    eprintln!(
        "Route candidates: discovered={}, scheduled={}, base_currency={}, pools={}, max_hops={}, route_budget={}, limit_reached={}",
        discovered_route_candidate_count,
        candidates.len(),
        report_base_currency,
        pools.len(),
        max_route_hops,
        max_route_candidates,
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
    // Retry incomplete account subscriptions independently of inventory rescans.
    // PubSub is best-effort; a transient subscribe failure must not permanently
    // leave an otherwise quoteable route without live dependency updates.
    let ws_subscription_retry_ms = std::env::var("SCAN_WS_SUBSCRIPTION_RETRY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(5_000)
        .clamp(1_000, 60_000);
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
        if ws_account_keys.len().saturating_add(additional) > effective_ws_subscription_limit {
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
    let mut feed_shard_keys: Vec<Vec<Pubkey>> = Vec::new();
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
        feed_shard_keys.push(chunk.to_vec());
    }
    // Keep account keys grouped by their original shard. Filtering unhealthy
    // shards in-place would shift offsets and misattribute keys from later,
    // healthy shards when computing server-confirmed coverage.
    ws_account_keys = feed_shard_keys.into_iter().flatten().collect();
    let shard_confirmation = feeds
        .iter()
        .zip(feed_shard_sizes.iter())
        .map(|(feed, shard_size)| (feed.is_healthy(), *shard_size))
        .collect::<Vec<_>>();
    let confirmed_account_count = feed_shard_sizes.iter().sum::<usize>();
    let confirmed_keys = confirmed_ws_subscription_keys(
        &ws_account_keys[..confirmed_account_count.min(ws_account_keys.len())],
        &shard_confirmation,
    );
    // Keep the local request-accepted set separate from the server-confirmed
    // keys used for coverage. Preserve the shard-contiguous key order above.
    subscribed_keys = ws_account_keys.iter().copied().collect();
    for (complete, required_keys) in route_monitor_complete
        .iter_mut()
        .zip(route_monitor_accounts.iter())
    {
        *complete = required_keys.iter().all(|key| confirmed_keys.contains(key));
    }
    if feeds.len() != expected_ws_shards || feeds.is_empty() {
        eprintln!(
            "WebSocket coverage degraded: confirmed_shards={}/{}, confirmed_accounts={}; RPC exact quotes remain enabled for {} queued routes",
            feeds.len(),
            expected_ws_shards,
            confirmed_keys.len(),
            candidates.len()
        );
    } else {
        eprintln!(
            "WebSocket service ready: confirmed_accounts={}, connected_shards={}, shard_size={}, cluster={}",
            confirmed_keys.len(),
            feeds.len(),
            ws_shard_size,
            cluster
        );
    }

    let mut feed_shard_pending_sizes = vec![0usize; feeds.len()];
    let mut pending_ws_subscriptions = Vec::<PendingWsSubscription>::new();
    let mut pending_ws_subscription_keys = HashSet::<Pubkey>::new();
    let mut ws_async_subscription_ack_successes = 0usize;
    let mut ws_async_subscription_ack_failures = 0usize;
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
    let mut reevaluation_latency_over_200ms_count = 0usize;
    let mut reevaluation_duration_samples_us = Vec::new();
    let mut feed_healthy = ws_feed_set_is_healthy(
        feeds.len(),
        feeds.iter().all(SolanaWebSocketProvider::is_healthy),
    );
    let mut dirty_routes: BTreeSet<usize> = (0..candidates.len()).collect();
    let mut next_dirty_route_cursor = 0usize;
    let mut route_revisions = vec![0u64; candidates.len()];
    let mut in_flight_routes = HashSet::<usize>::new();
    let mut stale_quote_results = 0usize;
    let mut quote_jobs_submitted = 0usize;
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
    let mut next_subscription_retry =
        Instant::now() + Duration::from_millis(ws_subscription_retry_ms);
    let mut ws_subscription_retry_attempts = 0usize;
    let mut ws_subscription_retry_requests_accepted = 0usize;
    let mut ws_subscription_retry_requests_not_queued = 0usize;
    let websocket_watch_started_at = Instant::now();

    while watch_seconds == 0 || Instant::now() < deadline {
        ws_loop_iterations += 1;

        let (ack_successes, ack_failures, ack_marked_dirty) = WsSubscriptionAckState {
            feeds: &mut feeds,
            pending_subscriptions: &mut pending_ws_subscriptions,
            feed_shard_pending_sizes: &mut feed_shard_pending_sizes,
            feed_shard_sizes: &mut feed_shard_sizes,
            ws_account_keys: &mut ws_account_keys,
            subscribed_keys: &mut subscribed_keys,
            ws_subscription_keys_skipped: &mut ws_subscription_keys_skipped,
            pending_ws_subscription_keys: &mut pending_ws_subscription_keys,
            account_routes: &mut account_routes,
            route_monitor_complete: &mut route_monitor_complete,
            route_monitor_accounts: &route_monitor_accounts,
            route_revisions: &mut route_revisions,
            dirty_routes: &mut dirty_routes,
            dirty_since: &mut dirty_since,
        }
        .poll();
        ws_async_subscription_ack_successes =
            ws_async_subscription_ack_successes.saturating_add(ack_successes);
        ws_async_subscription_ack_failures =
            ws_async_subscription_ack_failures.saturating_add(ack_failures);
        ws_routes_marked_dirty = ws_routes_marked_dirty.saturating_add(ack_marked_dirty);

        // Retry only incomplete route dependency sets, at a bounded cadence.
        // This repairs transient accountSubscribe failures without polling account
        // state and without exceeding the operator's explicit WS subscription cap.
        if Instant::now() >= next_subscription_retry {
            if feed_healthy {
                for route_index in 0..route_monitor_accounts.len() {
                    if route_monitor_complete
                        .get(route_index)
                        .copied()
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let Some(required_keys) = route_monitor_accounts.get(route_index) else {
                        continue;
                    };
                    let missing = missing_route_monitor_keys(required_keys, &subscribed_keys);
                    if missing.is_empty() {
                        if let Some(complete) = route_monitor_complete.get_mut(route_index) {
                            *complete = route_monitor_is_complete(
                                required_keys,
                                &subscribed_keys,
                                &pending_ws_subscription_keys,
                            );
                        }
                        continue;
                    }
                    // Admit a route's missing dependency set atomically. Partial
                    // admission would inflate apparent coverage without a usable feed.
                    if ws_account_keys.len().saturating_add(missing.len())
                        > effective_ws_subscription_limit
                    {
                        ws_subscription_keys_skipped.extend(missing);
                        continue;
                    }
                    ws_subscription_retry_attempts =
                        ws_subscription_retry_attempts.saturating_add(missing.len());
                    let accepted = try_subscribe_ws_account_keys(
                        &missing,
                        ws_shard_size,
                        &mut feeds,
                        &feed_shard_sizes,
                        &mut feed_shard_pending_sizes,
                        &mut pending_ws_subscriptions,
                        &mut pending_ws_subscription_keys,
                    )
                    .into_iter()
                    .collect::<HashSet<_>>();
                    for key in missing {
                        if accepted.contains(&key)
                            && try_queue_ws_account_key(
                                key,
                                &mut ws_account_keys,
                                &mut subscribed_keys,
                                effective_ws_subscription_limit,
                            )
                        {
                            ws_subscription_retry_requests_accepted =
                                ws_subscription_retry_requests_accepted.saturating_add(1);
                            ws_subscription_keys_skipped.remove(&key);
                            let routes = account_routes.entry(key).or_default();
                            if !routes.contains(&route_index) {
                                routes.push(route_index);
                            }
                        } else {
                            ws_subscription_retry_requests_not_queued =
                                ws_subscription_retry_requests_not_queued.saturating_add(1);
                            ws_subscription_keys_skipped.insert(key);
                        }
                    }
                    if let Some(complete) = route_monitor_complete.get_mut(route_index) {
                        *complete = route_monitor_is_complete(
                            required_keys,
                            &subscribed_keys,
                            &pending_ws_subscription_keys,
                        );
                    }
                }
            }
            next_subscription_retry =
                Instant::now() + Duration::from_millis(ws_subscription_retry_ms);
        }

        if Instant::now() >= next_rescan {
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
            let mut fresh_candidates = if sol_base_only {
                build_global_candidates(
                    &fresh_pools,
                    &fresh_strategy_reserves,
                    max_route_hops,
                    max_route_candidates,
                )
            } else {
                build_candidates_bounded(
                    &fresh_pools,
                    &fresh_strategy_reserves,
                    fresh_wsol_reserve,
                    max_route_candidates,
                )
                .0
            };
            prioritize_candidates(&mut fresh_candidates);

            // Expand the live pool-state watch set on every successful
            // inventory refresh, independently from RPC route quote eligibility.
            let mut fresh_pool_watch_keys = Vec::new();
            for pool in &fresh_pools {
                pool_keys.insert(pool.key);
                pool_vaults_by_key.insert(pool.key, (pool.vault_x, pool.vault_y));
                for key in [pool.key, pool.vault_x, pool.vault_y] {
                    if key != Pubkey::default() {
                        pool_universe_watch_keys.insert(key);
                        if !subscribed_keys.contains(&key) {
                            fresh_pool_watch_keys.push(key);
                        }
                    }
                }
            }
            fresh_pool_watch_keys.sort_unstable();
            fresh_pool_watch_keys.dedup();
            if feed_healthy {
                // Enforce the configured account budget before sending subscribe
                // requests; never create provider-side subscriptions that the
                // scanner cannot track in its reverse dependency index.
                let remaining_budget = if effective_ws_subscription_limit == 0 {
                    fresh_pool_watch_keys.len()
                } else {
                    effective_ws_subscription_limit.saturating_sub(ws_account_keys.len())
                };
                let admitted = fresh_pool_watch_keys
                    .iter()
                    .take(remaining_budget)
                    .copied()
                    .collect::<Vec<_>>();
                let admitted_set = admitted.iter().copied().collect::<HashSet<_>>();
                let accepted = try_subscribe_ws_account_keys(
                    &admitted,
                    ws_shard_size,
                    &mut feeds,
                    &feed_shard_sizes,
                    &mut feed_shard_pending_sizes,
                    &mut pending_ws_subscriptions,
                    &mut pending_ws_subscription_keys,
                )
                .into_iter()
                .collect::<HashSet<_>>();
                for key in fresh_pool_watch_keys {
                    if admitted_set.contains(&key)
                        && accepted.contains(&key)
                        && try_queue_ws_account_key(
                            key,
                            &mut ws_account_keys,
                            &mut subscribed_keys,
                            effective_ws_subscription_limit,
                        )
                    {
                        ws_subscription_keys_skipped.remove(&key);
                    } else {
                        ws_subscription_keys_skipped.insert(key);
                    }
                }
            } else {
                ws_subscription_keys_skipped.extend(fresh_pool_watch_keys);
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
                    let pending_keys = ordered_monitored_keys
                        .iter()
                        .filter(|key| !subscribed_keys.contains(*key))
                        .copied()
                        .collect::<Vec<_>>();
                    let accepted = try_subscribe_ws_account_keys(
                        &pending_keys,
                        ws_shard_size,
                        &mut feeds,
                        &feed_shard_sizes,
                        &mut feed_shard_pending_sizes,
                        &mut pending_ws_subscriptions,
                        &mut pending_ws_subscription_keys,
                    )
                    .into_iter()
                    .collect::<HashSet<_>>();
                    for key in pending_keys {
                        if accepted.contains(&key)
                            && try_queue_ws_account_key(
                                key,
                                &mut ws_account_keys,
                                &mut subscribed_keys,
                                effective_ws_subscription_limit,
                            )
                        {
                            ws_subscription_keys_skipped.remove(&key);
                        } else {
                            candidate_monitor_complete = false;
                            ws_subscription_keys_skipped.insert(key);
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
                        bump_route_revisions(routes.iter().copied(), &mut route_revisions);
                        let (marked, coalesced) = mark_routes_dirty(
                            routes.iter().copied(),
                            &mut dirty_routes,
                            &mut dirty_since,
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
                            // Every account mutation invalidates any quote
                            // already running against an older route revision.
                            bump_route_revisions(routes.iter().copied(), &mut route_revisions);
                            let (marked, coalesced) = mark_routes_dirty(
                                routes.iter().copied(),
                                &mut dirty_routes,
                                &mut dirty_since,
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
        if all_feeds_healthy && !feed_healthy {
            let quoteable_route_count = exact_evaluations.len();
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
                    "ws_subscription_retry_interval_ms": ws_subscription_retry_ms,
                    "ws_subscription_retry_attempts": ws_subscription_retry_attempts,
                    "ws_subscription_retry_requests_accepted": ws_subscription_retry_requests_accepted,
                    "ws_subscription_retry_requests_not_queued": ws_subscription_retry_requests_not_queued,
                    "ws_async_subscription_ack_successes": ws_async_subscription_ack_successes,
                    "ws_async_subscription_ack_failures": ws_async_subscription_ack_failures,
                    "ws_pending_subscription_ack_batches": pending_ws_subscriptions.len(),
                    "ws_pending_subscription_keys": pending_ws_subscription_keys.len(),
                    "ws_route_trigger_events": ws_route_trigger_events,
                    "routes_marked_dirty": ws_routes_marked_dirty,
                    "coalesced_dirty_marks": ws_coalesced_dirty_marks,
                    "dirty_routes": dirty_routes.len(),
                    "quote_worker_in_flight_routes": in_flight_routes.len(),
                    "quote_worker_queued_jobs": quote_workers.queued_jobs(),
                    "quote_worker_queued_results": quote_workers.queued_results(),
                    "stale_quote_results_discarded": stale_quote_results,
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
                    "reevaluation_latency_over_200ms_count": reevaluation_latency_over_200ms_count,
                    "reevaluation_latency_slo_target_us": 200_000,
                    "reevaluation_duration_p50_us": latency_percentile_us(&reevaluation_duration_samples_us, 50),
                    "reevaluation_duration_p95_us": latency_percentile_us(&reevaluation_duration_samples_us, 95),
                    "head_slot": ws_head_slot
                })
            );
            last_health_log = Instant::now();
        }
        if dirty_routes.is_empty() && in_flight_routes.is_empty() {
            // No queued or running work; avoid a busy loop while waiting for WS.
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }

        // Drain completed quotes without waiting. An account update increments
        // its route revision; results computed against an earlier revision are
        // discarded and the route remains queued for a fresh quote.
        let mut evaluated_batch = Vec::new();
        while let Ok(result) = quote_workers.try_result() {
            in_flight_routes.remove(&result.route_index);
            if quote_result_is_current(&route_revisions, result.route_index, result.revision) {
                evaluated_batch.push((result.route_index, result.evaluation, result.duration_us));
            } else {
                stale_quote_results = stale_quote_results.saturating_add(1);
                let (marked, _) = mark_routes_dirty(
                    std::iter::once(result.route_index),
                    &mut dirty_routes,
                    &mut dirty_since,
                    Instant::now(),
                );
                if marked > 0 {
                    ws_routes_marked_dirty = ws_routes_marked_dirty.saturating_add(marked);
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
                if elapsed_us > 200_000 {
                    reevaluation_latency_over_200ms_count =
                        reevaluation_latency_over_200ms_count.saturating_add(1);
                }
            }

            // Keep old keys (safe, sometimes noisy) and add newly selected
            // bins/tick arrays. Open another WS shard only when the last fills.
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
            if !newly_discovered.is_empty() && feed_healthy {
                let accepted = try_subscribe_ws_account_keys(
                    &newly_discovered,
                    ws_shard_size,
                    &mut feeds,
                    &feed_shard_sizes,
                    &mut feed_shard_pending_sizes,
                    &mut pending_ws_subscriptions,
                    &mut pending_ws_subscription_keys,
                )
                .into_iter()
                .collect::<HashSet<_>>();

                for key in newly_discovered {
                    if accepted.contains(&key)
                        && try_queue_ws_account_key(
                            key,
                            &mut ws_account_keys,
                            &mut subscribed_keys,
                            effective_ws_subscription_limit,
                        )
                    {
                        let routes = account_routes.entry(key).or_default();
                        if !routes.contains(&route_index) {
                            routes.push(route_index);
                        }
                        ws_subscription_keys_skipped.remove(&key);
                    } else {
                        route_monitor_complete[route_index] = false;
                        ws_subscription_keys_skipped.insert(key);
                    }
                }
            } else if !newly_discovered.is_empty() {
                route_monitor_complete[route_index] = false;
                ws_subscription_keys_skipped.extend(newly_discovered);
            }
            log_route_event("route_reevaluated", route_index, ws_head_slot, &evaluation);
            exact_evaluations[route_index] = evaluation;
            exact_route_reevaluations += 1;
        }

        // Submit only work that is not already queued or executing. Submission
        // is non-blocking; full queues put the route back into the fair dirty set.
        let dirty = take_dirty_budget_excluding(
            &mut dirty_routes,
            &in_flight_routes,
            max_reevals_per_tick,
            &mut next_dirty_route_cursor,
        );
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
                    quote_jobs_submitted = quote_jobs_submitted.saturating_add(1);
                    if was_awaiting_exact_quote {
                        queued_exact_quotes = queued_exact_quotes.saturating_add(1);
                    } else {
                        websocket_triggered_route_refreshes =
                            websocket_triggered_route_refreshes.saturating_add(1);
                    }
                }
                Err(QuoteSubmitError::Full(task)) => {
                    // Restore the failed task and every not-yet-submitted route;
                    // taking a bounded batch must never silently drop its tail.
                    dirty_routes.insert(task.route_index);
                    for pending_route in dirty.iter().skip(position + 1) {
                        dirty_routes.insert(*pending_route);
                    }
                    break;
                }
                Err(QuoteSubmitError::Disconnected(task)) => {
                    dirty_routes.insert(task.route_index);
                    for pending_route in dirty.iter().skip(position + 1) {
                        dirty_routes.insert(*pending_route);
                    }
                    return Err("quote worker pool disconnected unexpectedly".into());
                }
            }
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
        "ws_subscription_keys_skipped_by_limit",
        ws_subscription_keys_skipped.len()
    );
    put!("monitor_dropped_pool_count", monitor_dropped);
    put!("configured_per_dex_pool_cap", per_dex_limit);
    put!("max_route_hops", max_route_hops);
    put!("max_route_candidates", max_route_candidates);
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
    put!("unified_route_queue_remaining", dirty_routes.len());
    put!("exact_routes_pending_queue", dirty_routes.len());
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
            "mode": "persistent_bounded_workers_nonblocking_ws_event_loop",
            "total_exact_quote_quota": null,
            "candidate_universe_limit": max_route_candidates,
            "per_tick_evaluation_limit": max_reevals_per_tick,
            "requested_per_tick_evaluation_limit": requested_max_reevals_per_tick,
            "parallel_reeval_workers": parallel_reeval_workers,
            "max_parallel_reeval_workers": 8,
            "worker_queue_capacity": parallel_reeval_workers.saturating_mul(2),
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
    put!("kamino_loanable_mints", best_reserve.len());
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
    put!("quote_jobs_submitted", quote_jobs_submitted);
    put!("stale_quote_results_discarded", stale_quote_results);
    put!(
        "quote_worker_in_flight_routes_at_shutdown",
        in_flight_routes.len()
    );
    put!(
        "quote_worker_queued_jobs_at_shutdown",
        quote_workers.queued_jobs()
    );
    put!("exact_route_reevaluations", exact_route_reevaluations);
    put!("queued_exact_quotes", queued_exact_quotes);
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
    put!(
        "ws_async_subscription_ack_successes",
        ws_async_subscription_ack_successes
    );
    put!(
        "ws_async_subscription_ack_failures",
        ws_async_subscription_ack_failures
    );
    put!(
        "ws_pending_subscription_ack_batches_at_shutdown",
        pending_ws_subscriptions.len()
    );
    put!(
        "ws_pending_subscription_keys_at_shutdown",
        pending_ws_subscription_keys.len()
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
            "fully_costed_candidate_count": "positive exact candidate evaluations whose modeled cost inputs are complete",
            "positive_estimate_costs_incomplete_count": "positive exact candidate evaluations whose modeled cost inputs are incomplete or unavailable",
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
            "active_kamino_loan_mints": best_reserve.len(),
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
            "ws_account_subscription_requests_accepted": ws_account_subscription_requests_accepted,
            "ws_account_subscriptions_confirmed": ws_account_subscriptions_confirmed,
            "ws_subscription_account_limit": max_ws_subscription_accounts,
            "ws_subscription_keys_skipped_by_limit": ws_subscription_keys_skipped.len(),
            "websocket_watch_elapsed_us": websocket_watch_elapsed_us,
            "scanner_elapsed_us": scanner_elapsed_us,
            "exact_route_reevaluations": exact_route_reevaluations,
            "queued_exact_quotes": queued_exact_quotes,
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
        configured_parallel_reeval_workers, configured_ws_subscription_limit,
        confirmed_pool_universe_watch_key_count, confirmed_ws_subscription_keys,
        order_candidate_batch_results, positive_cost_coverage_counts, try_queue_ws_account_key,
        ws_feed_set_is_healthy,
    };
    use solana_sdk::pubkey::Pubkey;
    use std::collections::HashSet;

    #[test]
    fn positive_cost_metrics_use_current_status_and_cost_completeness() {
        let evaluations = vec![
            serde_json::json!({
                "status": "positive_candidate_bounded_exact_search_not_global_proof",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_candidate_bounded_exact_search_not_global_proof",
                "costs_complete": false
            }),
            serde_json::json!({
                "status": "positive_legacy_status",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "no_positive_size_after_modeled_costs",
                "costs_complete": true
            }),
            serde_json::json!({"status": "awaiting_exact_quote"}),
        ];

        assert_eq!(positive_cost_coverage_counts(&evaluations), (2, 1));
    }

    #[test]
    fn parallel_reevaluation_workers_are_bounded_and_default_to_four() {
        assert_eq!(configured_parallel_reeval_workers(None), 4);
        assert_eq!(configured_parallel_reeval_workers(Some("")), 4);
        assert_eq!(configured_parallel_reeval_workers(Some("invalid")), 4);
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

#[cfg(test)]
mod route_monitor_subscription_tests {
    use super::{missing_route_monitor_keys, route_monitor_is_complete, Pubkey};
    use std::collections::HashSet;

    #[test]
    fn pending_ack_does_not_block_retry_of_other_missing_route_dependencies() {
        let pending_key = Pubkey::new_unique();
        let missing_key = Pubkey::new_unique();
        let required = HashSet::from([pending_key, missing_key]);
        let subscribed = HashSet::from([pending_key]);

        assert_eq!(
            missing_route_monitor_keys(&required, &subscribed),
            vec![missing_key]
        );
    }

    #[test]
    fn pending_or_unrequested_keys_never_mark_a_route_complete() {
        let acknowledged_key = Pubkey::new_unique();
        let pending_key = Pubkey::new_unique();
        let required = HashSet::from([acknowledged_key, pending_key]);
        let subscribed = HashSet::from([acknowledged_key, pending_key]);
        let pending = HashSet::from([pending_key]);

        assert!(!route_monitor_is_complete(&required, &subscribed, &pending));
        assert!(route_monitor_is_complete(
            &required,
            &subscribed,
            &HashSet::new()
        ));
        assert!(!route_monitor_is_complete(
            &required,
            &HashSet::from([acknowledged_key]),
            &HashSet::new()
        ));
    }
}
