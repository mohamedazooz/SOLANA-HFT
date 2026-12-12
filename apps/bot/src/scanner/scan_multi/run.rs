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

pub fn run() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let cluster = std::env::var("SOLANA_CLUSTER").unwrap_or_else(|_| "mainnet-beta".into());
    if cluster != "mainnet-beta" && cluster != "devnet" {
        return Err(
            format!("unsupported SOLANA_CLUSTER={cluster}; use mainnet-beta or devnet").into(),
        );
    }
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
    let (clmm, cpmm, flash_source) = if cluster == "devnet" {
        (
            RaydiumClmmAdapter::devnet(slot_skew)?,
            RaydiumCpmmAdapter::devnet(slot_skew)?,
            KaminoKlendAdapter::devnet(slot_skew),
        )
    } else {
        (
            RaydiumClmmAdapter::mainnet(slot_skew)?,
            RaydiumCpmmAdapter::mainnet(slot_skew)?,
            KaminoKlendAdapter::mainnet(slot_skew),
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

    let (mut pools, reserves) = if cluster == "devnet" {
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
    let inventory_coverage = if cluster == "devnet" {
        Value::Null
    } else {
        discovery::inventory_coverage()
    };
    let best_reserve = select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    let wsol_reserve = select_wsol_price_reserve(&rpc_urls, &reserves, &flash_source)?;
    eprintln!(
        "{} flash-loanable Kamino reserve mints discovered",
        best_reserve.len()
    );
    let per_dex_limit = monitored_pools_per_dex();
    let (pools, monitor_dropped) = select_monitored_pools(pools, &best_reserve, per_dex_limit);
    eprintln!(
        "monitoring the most liquid routable pools per DEX (limit {per_dex_limit}): kept {}, dropped {monitor_dropped}",
        pools.len()
    );

    let dlmm_count = pools.iter().filter(|p| p.dex == "Meteora-DLMM").count();
    let damm_count = pools.iter().filter(|p| p.dex == "DAMM-V2").count();
    let clmm_count = pools.iter().filter(|p| p.dex == "Raydium-CLMM").count();
    let cpmm_count = pools.iter().filter(|p| p.dex == "Raydium-CPMM").count();
    eprintln!(
        "Inventory file: DLMM={dlmm_count}, DAMM={damm_count}, CLMM={clmm_count}, CPMM={cpmm_count}"
    );

    let mut candidates = build_candidates(&pools, &best_reserve, wsol_reserve);
    eprintln!(
        "built {} two-pool routes across all DEX families",
        candidates.len()
    );

    let mut adapters: Vec<Arc<dyn DexAdapter>> = vec![
        Arc::new(dlmm.clone()),
        Arc::new(clmm.clone()),
        Arc::new(cpmm.clone()),
    ];
    if let Some(damm) = &damm {
        adapters.push(Arc::new(damm.clone()));
    }
    let dex_router = MultiDexRouter::new(adapters)?;
    let exact_limit = std::env::var("SCAN_MAX_EXACT_ROUTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0);
    prioritize_candidates(&mut candidates);

    let watch_seconds = std::env::var("SCAN_WATCH_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let ws_shard_size = std::env::var("SCAN_WS_SHARD_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_WS_SHARD_SIZE)
        .clamp(1, 1_000);
    let rescan_seconds = std::env::var("SCAN_RESCAN_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(300)
        .clamp(30, 3_600);
    let max_reevals_per_tick = std::env::var("SCAN_MAX_REEVALS_PER_TICK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        // Drain WebSocket events between route refreshes. A large batch here
        // can monopolize the loop for tens of seconds while synchronous RPC
        // quote discovery runs, making account notifications appear to be 0.
        .unwrap_or(1);

    // Quote each selected route once to discover its complete account closure.
    // The same closure is subscribed below; WebSocket events are triggers only.
    let mut exact_evaluations = Vec::new();
    let mut route_monitor_accounts: Vec<HashSet<Pubkey>> = Vec::new();
    for candidate in candidates
        .iter()
        .take(exact_limit.unwrap_or(candidates.len()))
    {
        let evaluation = evaluate_candidate(&rpc_urls, candidate, &dex_router, &flash_source)
            .unwrap_or_else(|err| {
                serde_json::json!({
                    "status": "quote_rejected",
                    "loan_mint": candidate.loan_mint,
                    "pool_a": candidate.pool_a,
                    "pool_b": candidate.pool_b,
                    "reason": err.to_string()
                })
            });
        let monitored = route_monitor_keys(candidate, &evaluation);
        route_monitor_accounts.push(monitored);
        exact_evaluations.push(evaluation);
    }

    // Index every quote dependency back to the routes it can dirty. There is
    // no global account cap: subscriptions are sharded across independent WS
    // connections to respect provider per-connection limits.
    let mut account_routes: HashMap<Pubkey, Vec<usize>> = HashMap::new();
    let mut ws_account_keys = Vec::new();
    let mut subscribed_keys = HashSet::new();
    let mut route_monitor_complete = vec![true; route_monitor_accounts.len()];
    for (route_index, keys) in route_monitor_accounts.iter().enumerate() {
        for key in keys {
            if subscribed_keys.insert(*key) {
                ws_account_keys.push(*key);
            }
            let routes = account_routes.entry(*key).or_default();
            if !routes.contains(&route_index) {
                routes.push(route_index);
            }
        }
    }
    if subscribed_keys.insert(CLOCK_SYSVAR_ID) {
        ws_account_keys.push(CLOCK_SYSVAR_ID);
    }

    let weighted_sharding = std::env::var("WEIGHTED_WS_SHARDING").as_deref() != Ok("0");
    let mut ws_rotation = WeightedRotation::new(endpoint_weights(&ws_urls));
    let mut feeds: Vec<SolanaWebSocketProvider> = Vec::new();
    let mut feed_shard_sizes: Vec<usize> = Vec::new();
    let mut ws_account_subscription_acks = 0usize;
    for chunk in ws_account_keys.chunks(ws_shard_size) {
        let mut feed =
            connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation).map_err(|_| {
                std::io::Error::other("could not connect to configured WebSocket endpoints")
            })?;
        feed.subscribe(chunk)?;
        ws_account_subscription_acks += chunk.len();
        feeds.push(feed);
        feed_shard_sizes.push(chunk.len());
    }
    if feeds.is_empty() {
        return Err("scanner has no WebSocket account dependencies to monitor".into());
    }
    eprintln!(
        "WebSocket service ready: accounts={}, shards={}, shard_size={}, cluster={}",
        ws_account_keys.len(),
        feeds.len(),
        ws_shard_size,
        cluster
    );

    let mut pool_keys: HashSet<Pubkey> = candidates
        .iter()
        .flat_map(|candidate| [candidate.pool_a, candidate.pool_b])
        .collect();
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
    let mut ws_route_reevaluations = 0usize;
    let mut ws_route_trigger_events = 0usize;
    let mut ws_routes_marked_dirty = 0usize;
    let mut ws_coalesced_dirty_marks = 0usize;
    let mut ws_reevals_deferred = 0usize;
    let mut ws_max_event_batch = 0usize;
    let mut ws_loop_iterations = 0usize;
    // Queue wait and actual quote duration are separate metrics. The old
    // latency metric measured dirty-queue age, not the quote's execution time.
    let mut reevaluation_latency_samples_us = Vec::new();
    let mut reevaluation_duration_samples_us = Vec::new();
    let mut feed_healthy = feeds.iter().all(SolanaWebSocketProvider::is_healthy);
    let mut dirty_routes: HashSet<usize> = (0..exact_evaluations.len()).collect();
    let mut next_dirty_route_cursor = 0usize;
    let startup_dirty_at = Instant::now();
    let mut dirty_since: HashMap<usize, Instant> = dirty_routes
        .iter()
        .map(|route| (*route, startup_dirty_at))
        .collect();
    let mut last_health_log = Instant::now();
    for (route_index, evaluation) in exact_evaluations.iter().enumerate() {
        log_route_event("initial_route_evaluated", route_index, 0, evaluation);
    }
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
            "candidate_routes": candidates.len(),
            "evaluated_routes": exact_evaluations.len(),
            "inventory_coverage": inventory_coverage,
            "ws_accounts": ws_account_keys.len(),
            "ws_shards": feeds.len(),
            "ws_shard_size": ws_shard_size,
            "weighted_ws_sharding": weighted_sharding,
            "provider_quotas": provider_quotas,
            "inventory_rescan_seconds": rescan_seconds
        })
    );
    let deadline = Instant::now() + Duration::from_secs(watch_seconds);
    let mut next_rescan = Instant::now() + Duration::from_secs(rescan_seconds);

    while watch_seconds == 0 || Instant::now() < deadline {
        ws_loop_iterations += 1;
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
            let fresh_wsol_reserve =
                select_wsol_price_reserve(&rpc_urls, &fresh_reserves, &flash_source)?;
            let (fresh_pools, _) =
                select_monitored_pools(fresh_pools, &fresh_best, monitored_pools_per_dex());
            let mut fresh_candidates =
                build_candidates(&fresh_pools, &fresh_best, fresh_wsol_reserve);
            prioritize_candidates(&mut fresh_candidates);
            let mut added = 0usize;
            for candidate in fresh_candidates {
                if candidates.iter().any(|existing| {
                    existing.flash_reserve == candidate.flash_reserve
                        && existing.loan_mint == candidate.loan_mint
                        && existing.wsol_reserve == candidate.wsol_reserve
                        && existing.pool_a == candidate.pool_a
                        && existing.pool_b == candidate.pool_b
                }) {
                    continue;
                }
                if exact_limit.is_some_and(|limit| exact_evaluations.len() >= limit) {
                    break;
                }
                let evaluation =
                    evaluate_candidate(&rpc_urls, &candidate, &dex_router, &flash_source)
                        .unwrap_or_else(|error| {
                            serde_json::json!({
                                "status":"quote_rejected",
                                "loan_mint":candidate.loan_mint,
                                "pool_a":candidate.pool_a,
                                "pool_b":candidate.pool_b,
                                "reason":error.to_string()
                            })
                        });
                let route_index = candidates.len();
                let monitored = route_monitor_keys(&candidate, &evaluation);
                for key in &monitored {
                    let routes = account_routes.entry(*key).or_default();
                    if !routes.contains(&route_index) {
                        routes.push(route_index);
                    }
                    if subscribed_keys.insert(*key) {
                        ws_account_keys.push(*key);
                        if feed_shard_sizes.last().copied().unwrap_or(ws_shard_size)
                            >= ws_shard_size
                        {
                            let mut feed =
                                connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation)
                                    .map_err(|_| {
                                        std::io::Error::other(
                                            "could not connect an inventory-rescan WebSocket shard",
                                        )
                                    })?;
                            feed.subscribe(&[*key])?;
                            ws_account_subscription_acks += 1;
                            feeds.push(feed);
                            feed_shard_sizes.push(1);
                        } else {
                            let shard = feeds.len() - 1;
                            feeds[shard].subscribe(&[*key])?;
                            ws_account_subscription_acks += 1;
                            feed_shard_sizes[shard] += 1;
                        }
                    }
                }
                pool_keys.insert(candidate.pool_a);
                pool_keys.insert(candidate.pool_b);
                route_monitor_accounts.push(monitored);
                route_monitor_complete.push(true);
                log_route_event(
                    "inventory_route_added",
                    route_index,
                    ws_head_slot,
                    &evaluation,
                );
                candidates.push(candidate);
                exact_evaluations.push(evaluation);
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
            if let Some(event) = feed.next_event(timeout)? {
                events.push(event);
                for _ in 1..256 {
                    match feed.next_event(Duration::ZERO)? {
                        Some(event) => events.push(event),
                        None => break,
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
                        let (marked, coalesced) = mark_routes_dirty(
                            0..exact_evaluations.len(),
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

        let all_feeds_healthy = feeds.iter().all(SolanaWebSocketProvider::is_healthy);
        if all_feeds_healthy && !feed_healthy {
            let (marked, coalesced) = mark_routes_dirty(
                0..exact_evaluations.len(),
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
                    "ws_account_subscription_acks": ws_account_subscription_acks,
                    "ws_route_trigger_events": ws_route_trigger_events,
                    "routes_marked_dirty": ws_routes_marked_dirty,
                    "coalesced_dirty_marks": ws_coalesced_dirty_marks,
                    "dirty_routes": dirty_routes.len(),
                    "reevals_deferred": ws_reevals_deferred,
                    "route_reevaluations": ws_route_reevaluations,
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
        if !feed_healthy || dirty_routes.is_empty() {
            continue;
        }

        let dirty = take_dirty_budget(
            &mut dirty_routes,
            max_reevals_per_tick,
            &mut next_dirty_route_cursor,
        );
        ws_reevals_deferred += dirty_routes.len();
        for route_index in dirty {
            let Some(candidate) = candidates.get(route_index) else {
                continue;
            };
            let evaluation_started = Instant::now();
            let evaluation = evaluate_candidate(&rpc_urls, candidate, &dex_router, &flash_source)
                .unwrap_or_else(|err| {
                    serde_json::json!({
                        "status": "quote_rejected",
                        "loan_mint": candidate.loan_mint,
                        "pool_a": candidate.pool_a,
                        "pool_b": candidate.pool_b,
                        "reason": err.to_string()
                    })
                });
            let evaluation_duration_us = evaluation_started
                .elapsed()
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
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

            // Keep old keys (safe, sometimes noisy) and add newly selected
            // bins/tick arrays. Open another WS shard only when the last fills.
            let monitored = route_monitor_keys(candidate, &evaluation);
            let mut newly_discovered = Vec::new();
            for key in &monitored {
                if subscribed_keys.insert(*key) {
                    ws_account_keys.push(*key);
                    newly_discovered.push(*key);
                }
                let routes = account_routes.entry(*key).or_default();
                if !routes.contains(&route_index) {
                    routes.push(route_index);
                }
            }
            // Keep the per-route dependency closure in sync with newly selected
            // DLMM bins / CLMM tick arrays discovered by the latest exact quote.
            if let Some(route_keys) = route_monitor_accounts.get_mut(route_index) {
                *route_keys = monitored;
            }
            for key in newly_discovered {
                if feed_shard_sizes.last().copied().unwrap_or(ws_shard_size) >= ws_shard_size {
                    let mut feed = connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation)
                        .map_err(|_| {
                            std::io::Error::other("could not connect an additional WebSocket shard")
                        })?;
                    feed.subscribe(&[key])?;
                    ws_account_subscription_acks += 1;
                    feeds.push(feed);
                    feed_shard_sizes.push(1);
                } else {
                    let shard = feeds.len() - 1;
                    feeds[shard].subscribe(&[key])?;
                    ws_account_subscription_acks += 1;
                    feed_shard_sizes[shard] += 1;
                }
            }
            log_route_event("route_reevaluated", route_index, ws_head_slot, &evaluation);
            exact_evaluations[route_index] = evaluation;
            ws_route_reevaluations += 1;
        }
    }

    let positive_candidate_count = exact_evaluations
        .iter()
        .filter(|item| {
            item.get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status.starts_with("positive_"))
        })
        .count();
    let fully_costed_candidate_count = exact_evaluations
        .iter()
        .filter(|item| {
            item.get("status").and_then(Value::as_str)
                == Some("positive_candidate_requires_simulation")
        })
        .count();
    let positive_estimate_count = exact_evaluations
        .iter()
        .filter(|item| {
            item.get("status").and_then(Value::as_str) == Some("positive_estimate_costs_incomplete")
        })
        .count();
    for (index, item) in exact_evaluations.iter().enumerate() {
        if item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.starts_with("positive_"))
        {
            println!(
                "POSITIVE CANDIDATE #{index}: loan={} amount_raw={} modeled_profit_raw={} net_profit_raw={} slot={}",
                item.get("loan_mint").unwrap_or(&Value::Null),
                item.get("optimal_loan_amount_raw").unwrap_or(&Value::Null),
                item.get("profit_after_modeled_costs_raw").unwrap_or(&Value::Null),
                item.get("net_profit_raw").unwrap_or(&Value::Null),
                item.get("quote_slot").unwrap_or(&Value::Null)
            );
        }
    }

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
            let pool_ws_slots_same = optional_slots_match(slot_a, slot_b);
            let evaluation = exact_evaluations.get(route_index);
            let quote_accounts_same_slot = evaluation
                .and_then(|item| item.get("all_quote_accounts_same_slot"))
                .and_then(Value::as_bool);
            let quote_snapshot_slot = coherent_quote_snapshot_slot(evaluation);

            let route_keys = route_monitor_accounts.get(route_index);
            let required_account_count = route_keys.map_or(0, HashSet::len);
            let subscribed_account_count = route_keys.map_or(0, |keys| {
                keys.iter()
                    .filter(|key| subscribed_keys.contains(key))
                    .count()
            });
            let subscription_coverage_complete = route_monitor_complete
                .get(route_index)
                .copied()
                .unwrap_or(false)
                && required_account_count > 0
                && subscribed_account_count == required_account_count;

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
                "route_kind": route_kind(candidate.pool_a_dex, candidate.pool_b_dex),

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

                // This measures acknowledged dependency subscriptions, not updates.
                "ws_required_account_count": required_account_count,
                "ws_subscribed_account_count": subscribed_account_count,
                "ws_subscription_coverage_complete": subscription_coverage_complete,
                // Backward-compatible alias; prefer ws_subscription_coverage_complete.
                "ws_monitor_coverage_complete": subscription_coverage_complete,
                "status": "candidate_requires_exact_quote"
            })
        })
        .collect();

    let report = serde_json::json!({
        "scanner": "multi-dex-hft-service-v2",
        "cluster": cluster,
        "service_mode": watch_seconds == 0,
        "discovery_transport": "official-meteora-raydium-kamino-rest-inventory",
        "live_monitor_transport": "solana-websocket-accountSubscribe",
        "inventory_coverage": inventory_coverage,
        "discovered_pool_count": discovered_pool_count,
        "discovered_pool_counts_by_dex": discovered_pool_counts,
        "monitored_pool_count": pools.len(),
        "monitor_dropped_pool_count": monitor_dropped,
        "exact_quote_selection": {
            "limit": exact_limit,
            "ordering": "round_robin_by_directional_dex_pair_then_bottleneck_liquidity",
            "uses_marginal_price_spread": false,
            "liquidity_rank_is_profitability_evidence": false
        },
        "pool_counts": {
            "meteora_dlmm": dlmm_count,
            "meteora_damm_v2": damm_count,
            "raydium_clmm": clmm_count,
            "raydium_cpmm": cpmm_count
        },
        "unique_pool_count": pools.len(),
        "mint_pairs_with_multiple_pools": count_multi_pool_pairs(&pools),
        "kamino_loanable_mints": best_reserve.len(),
        "candidate_route_count": candidates.len(),
        "ws_subscribed_account_count": ws_account_keys.len(),
        "ws_account_notifications": ws_notifications,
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
        "ws_latest_pool_account_update_slot": pool_slots.values().copied().max(),
        "ws_dependency_account_notifications": ws_dependency_account_notifications,
        "ws_slot_notifications": ws_slot_notifications,
        "ws_connected_events": ws_connected_events,
        "ws_disconnect_events": ws_disconnect_events,
        "ws_account_subscription_acks": ws_account_subscription_acks,
        "ws_account_update_counts": ws_account_update_counts.iter().map(|(key, count)| serde_json::json!({"account": key, "notifications": count})).collect::<Vec<_>>(),
        "ws_route_trigger_events": ws_route_trigger_events,
        "ws_routes_marked_dirty": ws_routes_marked_dirty,
        "ws_coalesced_dirty_marks": ws_coalesced_dirty_marks,
        "ws_route_reevaluations": ws_route_reevaluations,
        "ws_max_event_batch": ws_max_event_batch,
        "ws_loop_iterations": ws_loop_iterations,
        "ws_reevaluation_latency_p50_us": latency_percentile_us(&reevaluation_latency_samples_us, 50),
        "ws_reevaluation_latency_p95_us": latency_percentile_us(&reevaluation_latency_samples_us, 95),
        "ws_reevaluation_latency_p99_us": latency_percentile_us(&reevaluation_latency_samples_us, 99),
        "ws_reevaluation_duration_p50_us": latency_percentile_us(&reevaluation_duration_samples_us, 50),
        "ws_reevaluation_duration_p95_us": latency_percentile_us(&reevaluation_duration_samples_us, 95),
        "ws_subscription_shard_count": feeds.len(),
        "ws_shard_size": ws_shard_size,
        "ws_head_slot": ws_head_slot,
        "ws_last_observed_slot": (ws_head_slot > 0).then_some(ws_head_slot),
        "ws_watch_seconds": watch_seconds,
        "inventory_rescan_seconds": rescan_seconds,
        "candidate_routes": report_routes,
        "exact_quote_evaluations": exact_evaluations,
        "positive_candidate_count": positive_candidate_count,
        "fully_costed_candidate_count": fully_costed_candidate_count,
        "positive_estimate_costs_incomplete_count": positive_estimate_count,
        "important": [
            "WebSocket account updates trigger re-evaluation of affected routes; the quote itself is refreshed from one coherent HTTP getMultipleAccounts context",
            "WebSocket subscriptions are sharded; no application-level global account cap is applied",
            "a positive estimate is not a confirmed net opportunity unless base, priority, and Jito costs are all configured and priced",
            "no transaction is signed, simulated, or submitted by this scanner"
        ]
    });

    let report_path = std::env::temp_dir().join("solana-hft-multi-dex-scan.json");
    std::fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("Multi-DEX scan report: {}", report_path.display());
    println!(
        "Pools: DLMM={dlmm_count}, CLMM={clmm_count}, CPMM={cpmm_count}; routes={}; WS notifications={ws_notifications}; route triggers={ws_route_trigger_events}; marked dirty={ws_routes_marked_dirty}; coalesced={ws_coalesced_dirty_marks}; route refreshes={ws_route_reevaluations}; max batch={ws_max_event_batch}; p95 dirty-to-refresh={}us; p95 quote duration={}us; head_slot={ws_head_slot}",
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
