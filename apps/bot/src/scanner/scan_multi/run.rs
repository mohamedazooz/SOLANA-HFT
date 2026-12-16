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

fn bounded_initial_quote_worker_count(configured: Option<&str>, route_count: usize) -> usize {
    if route_count == 0 {
        return 0;
    }
    configured
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 8)
        .min(route_count)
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

    let inventory_discovery_started_at = Instant::now();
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
    let inventory_discovery_elapsed_us =
        u64::try_from(inventory_discovery_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);

    if let Some(path) = std::env::var("SCAN_EXPORT_INVENTORY_FILE")
        .ok()
        .filter(|path| !path.trim().is_empty())
    {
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
    let dex_router = MultiDexRouter::new(adapters)?;
    let exact_limit = std::env::var("SCAN_MAX_EXACT_ROUTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0);
    // Zero/unset total budget means every discovered candidate remains
    // schedulable. Only the first small batch is quoted before WS monitoring;
    // all remaining candidates enter the dirty queue and are evaluated
    // progressively, with quote work interleaved with event draining.
    let max_exact_route_budget = exact_limit.unwrap_or(usize::MAX);
    let configured_initial_exact_routes = std::env::var("SCAN_INITIAL_EXACT_ROUTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(128);
    prioritize_candidates(&mut candidates);
    candidates.truncate(max_route_candidates);
    let route_build_elapsed_us =
        u64::try_from(route_build_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    // Compute the exact-quote batch only after applying the route cap so the
    // count can never exceed the scheduled candidate universe.
    let initial_exact_route_count = configured_initial_exact_routes
        .min(candidates.len())
        .min(max_exact_route_budget);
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
    let max_reevals_per_tick = std::env::var("SCAN_MAX_REEVALS_PER_TICK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        // Drain WebSocket events between route refreshes. A large batch here
        // can monopolize the loop for tens of seconds while synchronous RPC
        // quote discovery runs, making account notifications appear to be 0.
        .unwrap_or(1);
    let max_offline_exact_quotes_per_tick = std::env::var("SCAN_OFFLINE_EXACT_QUOTES_PER_TICK")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(2)
        .min(8);

    // Exact quotes are independent read-only evaluations. Bound concurrency to
    // avoid serial RPC latency without creating an unbounded burst against the
    // public Devnet provider. Every route still builds its own coherent snapshot.
    let quote_worker_count = bounded_initial_quote_worker_count(
        std::env::var("SCAN_INITIAL_QUOTE_CONCURRENCY")
            .ok()
            .as_deref(),
        initial_exact_route_count,
    );
    let initial_exact_quote_started_at = Instant::now();
    let mut initial_quote_results: Vec<Option<(Value, u64)>> = std::iter::repeat_with(|| None)
        .take(initial_exact_route_count)
        .collect();
    if quote_worker_count > 0 {
        let next_route = std::sync::atomic::AtomicUsize::new(0);
        let candidates_ref = candidates.as_slice();
        let rpc_urls_ref = rpc_urls.as_slice();
        let dex_router_ref = &dex_router;
        let flash_source_ref = &flash_source;
        std::thread::scope(|scope| {
            let (result_tx, result_rx) = std::sync::mpsc::channel();
            for _ in 0..quote_worker_count {
                let result_tx = result_tx.clone();
                let next_route = &next_route;
                let candidates = candidates_ref;
                let rpc_urls = rpc_urls_ref;
                let dex_router = dex_router_ref;
                let flash_source = flash_source_ref;
                scope.spawn(move || loop {
                    let route_index = next_route.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(candidate) = candidates.get(route_index) else {
                        break;
                    };
                    if route_index >= initial_exact_route_count {
                        break;
                    }
                    let evaluation_started_at = Instant::now();
                    let evaluation =
                        evaluate_candidate(rpc_urls, candidate, dex_router, flash_source)
                            .unwrap_or_else(|err| {
                                serde_json::json!({
                                    "status": "quote_rejected",
                                    "loan_mint": candidate.loan_mint,
                                    "pool_a": candidate.pool_a,
                                    "pool_b": candidate.pool_b,
                                    "reason": err.to_string()
                                })
                            });
                    let elapsed_us = u64::try_from(evaluation_started_at.elapsed().as_micros())
                        .unwrap_or(u64::MAX);
                    if result_tx
                        .send((route_index, evaluation, elapsed_us))
                        .is_err()
                    {
                        break;
                    }
                });
            }
            drop(result_tx);
            for (route_index, evaluation, elapsed_us) in result_rx {
                initial_quote_results[route_index] = Some((evaluation, elapsed_us));
            }
        });
    }
    let initial_exact_quote_wall_elapsed_us =
        u64::try_from(initial_exact_quote_started_at.elapsed().as_micros()).unwrap_or(u64::MAX);
    let initial_exact_quote_duration_samples_us = initial_quote_results
        .iter()
        .filter_map(|result| result.as_ref().map(|(_, elapsed_us)| *elapsed_us))
        .collect::<Vec<_>>();
    let initial_exact_quote_duration_total_us = initial_exact_quote_duration_samples_us
        .iter()
        .copied()
        .fold(0u64, u64::saturating_add);

    // Materialize the route status vector and watch-key indexes after exact
    // quote work, so this metric no longer includes RPC/optimizer latency.
    let initial_candidate_materialization_started_at = Instant::now();
    let mut pool_vaults_by_key = pools
        .iter()
        .map(|pool| (pool.key, (pool.vault_x, pool.vault_y)))
        .collect::<HashMap<_, _>>();
    let mut exact_evaluations = Vec::with_capacity(candidates.len());
    let mut route_monitor_accounts: Vec<HashSet<Pubkey>> = Vec::with_capacity(candidates.len());
    for (route_index, candidate) in candidates.iter().enumerate() {
        let evaluation = if route_index < initial_exact_route_count {
            initial_quote_results[route_index]
                .take()
                .map(|(evaluation, _)| evaluation)
                .ok_or_else(|| {
                    std::io::Error::other(format!(
                        "initial quote worker did not return route {route_index}"
                    ))
                })?
        } else if route_index < max_exact_route_budget {
            serde_json::json!({
                "status": "awaiting_exact_quote",
                "reason": "candidate_is_queued_for_progressive_exact_quote",
                "loan_mint": candidate.loan_mint,
                "pool_a": candidate.pool_a,
                "pool_b": candidate.pool_b
            })
        } else {
            serde_json::json!({
                "status": "exact_evaluation_budget_exhausted",
                "reason": "candidate_is_monitored_but_outside_explicit_exact_route_budget",
                "loan_mint": candidate.loan_mint,
                "pool_a": candidate.pool_a,
                "pool_b": candidate.pool_b
            })
        };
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

    // Persist the useful economic signal even when the subsequent WS connection
    // fails. Do not print raw RPC/provider error strings: endpoints can contain
    // credentials. Reason labels are reduced to a bounded safe prefix.
    let mut initial_status_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut rejection_reason_counts = std::collections::BTreeMap::<String, usize>::new();
    for evaluation in exact_evaluations.iter().take(initial_exact_route_count) {
        let status = evaluation
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("missing_status")
            .to_string();
        *initial_status_counts.entry(status.clone()).or_default() += 1;
        if status == "quote_rejected" {
            if let Some(reason) = evaluation.get("reason").and_then(Value::as_str) {
                let prefix = reason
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
                    .collect::<String>();
                let label = if prefix.trim().is_empty() {
                    "unclassified".to_string()
                } else {
                    prefix.trim().to_string()
                };
                *rejection_reason_counts.entry(label).or_default() += 1;
            } else {
                *rejection_reason_counts
                    .entry("missing_reason".to_string())
                    .or_default() += 1;
            }
        }
    }
    eprintln!(
        "Initial exact quote summary: routes={}, outcomes={:?}, rejection_reason_prefixes={:?}",
        initial_exact_route_count, initial_status_counts, rejection_reason_counts
    );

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
    // Admit complete quote-dependency sets in candidate priority order. Routes
    // beyond the exact-quote budget cannot be refreshed, so they do not consume
    // WebSocket subscriptions. A route is either fully watched or marked partial.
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
        .take(max_exact_route_budget)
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
    for (route_index, candidate) in candidates.iter().enumerate().take(max_exact_route_budget) {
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
    for route_index in 0..route_monitor_complete.len().min(max_exact_route_budget) {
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
    for (route_index, evaluation) in exact_evaluations
        .iter()
        .take(initial_exact_route_count)
        .enumerate()
    {
        // Emit initial quote results before opening the full subscription set.
        // A provider connection failure must not erase the already-computed
        // quote diagnostics from the startup phase.
        log_route_event("initial_route_evaluated", route_index, 0, evaluation);
    }

    // Persist the useful economic signal even when the subsequent WS connection
    // fails. Do not print raw RPC/provider error strings: endpoints can contain
    // credentials. Reason labels are reduced to a bounded safe prefix.
    let mut initial_status_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut rejection_reason_counts = std::collections::BTreeMap::<String, usize>::new();
    for evaluation in exact_evaluations.iter().take(initial_exact_route_count) {
        let status = evaluation
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("missing_status")
            .to_string();
        *initial_status_counts.entry(status.clone()).or_default() += 1;
        if status == "quote_rejected" {
            if let Some(reason) = evaluation.get("reason").and_then(Value::as_str) {
                let prefix = reason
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
                    .collect::<String>();
                let label = if prefix.trim().is_empty() {
                    "unclassified".to_string()
                } else {
                    prefix.trim().to_string()
                };
                *rejection_reason_counts.entry(label).or_default() += 1;
            } else {
                *rejection_reason_counts
                    .entry("missing_reason".to_string())
                    .or_default() += 1;
            }
        }
    }
    eprintln!(
        "Initial exact quote summary: routes={}, outcomes={:?}, rejection_reason_prefixes={:?}",
        initial_exact_route_count, initial_status_counts, rejection_reason_counts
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
        let mut feed =
            connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation).map_err(|error| {
                let mut safe_error = error.to_string();
                for endpoint in &ws_urls {
                    safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                }
                std::io::Error::other(format!(
                    "could not connect WebSocket shard {}/{} (accounts={}, configured_endpoints={}): {safe_error}",
                    shard_index + 1,
                    expected_ws_shards,
                    chunk.len(),
                    ws_urls.len()
                ))
            })?;
        feed.subscribe(chunk)?;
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
    let mut progressive_exact_quotes = 0usize;
    let mut offline_progressive_exact_quotes = 0usize;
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
    let mut feed_healthy = feeds.iter().all(SolanaWebSocketProvider::is_healthy);
    let mut dirty_routes: HashSet<usize> =
        (initial_exact_route_count..candidates.len().min(max_exact_route_budget)).collect();
    let mut next_dirty_route_cursor = initial_exact_route_count;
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
            "evaluated_routes": initial_exact_route_count,
            "pending_exact_quote_routes": dirty_routes.len(),
            "max_exact_route_budget": max_exact_route_budget,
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
            // inventory refresh, including pools that are not in the exact
            // quote batch yet.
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
                    if !try_queue_ws_account_key(
                        key,
                        &mut ws_account_keys,
                        &mut subscribed_keys,
                        effective_ws_subscription_limit,
                    ) {
                        ws_subscription_keys_skipped.insert(key);
                        continue;
                    }
                    if feed_shard_sizes.last().copied().unwrap_or(ws_shard_size) >= ws_shard_size {
                        let mut feed =
                            connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation)
                                .map_err(|error| {
                                    let mut safe_error = error.to_string();
                                    for endpoint in &ws_urls {
                                        safe_error =
                                            safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                                    }
                                    std::io::Error::other(format!(
                                        "could not connect pool-universe rescan WebSocket shard (account={key}): {safe_error}"
                                    ))
                                })?;
                        feed.subscribe(&[key])?;
                        feeds.push(feed);
                        feed_shard_sizes.push(1);
                    } else {
                        let shard = feeds.len() - 1;
                        feeds[shard].subscribe(&[key])?;
                        feed_shard_sizes[shard] += 1;
                    }
                }
            }

            let mut known_candidate_identities = candidates
                .iter()
                .map(rescan_candidate_identity)
                .collect::<HashSet<_>>();
            let mut added = 0usize;
            for candidate in fresh_candidates {
                if !known_candidate_identities.insert(rescan_candidate_identity(&candidate)) {
                    continue;
                }
                let route_index = candidates.len();
                let evaluation = if route_index < max_exact_route_budget {
                    serde_json::json!({
                        "status": "awaiting_exact_quote",
                        "reason": "new_inventory_route_queued_for_progressive_exact_quote",
                        "loan_mint": candidate.loan_mint,
                        "pool_a": candidate.pool_a,
                        "pool_b": candidate.pool_b
                    })
                } else {
                    serde_json::json!({
                        "status": "exact_evaluation_budget_exhausted",
                        "reason": "new_inventory_route_is_monitored_but_outside_explicit_exact_route_budget",
                        "loan_mint": candidate.loan_mint,
                        "pool_a": candidate.pool_a,
                        "pool_b": candidate.pool_b
                    })
                };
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
                let can_subscribe_route = route_index < max_exact_route_budget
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
                        if feed_shard_sizes.last().copied().unwrap_or(ws_shard_size)
                            >= ws_shard_size
                        {
                            let mut feed =
                                connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation)
                                    .map_err(|error| {
                                        let mut safe_error = error.to_string();
                                        for endpoint in &ws_urls {
                                            safe_error = safe_error
                                                .replace(endpoint, "<redacted-ws-endpoint>");
                                        }
                                        std::io::Error::other(format!(
                                            "could not connect inventory-rescan WebSocket shard (account={key}): {safe_error}"
                                        ))
                                    })?;
                            feed.subscribe(&[*key])?;
                            feeds.push(feed);
                            feed_shard_sizes.push(1);
                        } else {
                            let shard = feeds.len() - 1;
                            feeds[shard].subscribe(&[*key])?;
                            feed_shard_sizes[shard] += 1;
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
                if route_index < max_exact_route_budget {
                    for key in monitored
                        .iter()
                        .filter(|key| subscribed_keys.contains(*key))
                    {
                        let routes = account_routes.entry(*key).or_default();
                        if !routes.contains(&route_index) {
                            routes.push(route_index);
                        }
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
                exact_evaluations.push(evaluation);
                if route_index < max_exact_route_budget {
                    let (marked, _) = mark_routes_dirty(
                        std::iter::once(route_index),
                        &mut dirty_routes,
                        &mut dirty_since,
                        Instant::now(),
                    );
                    ws_routes_marked_dirty += marked;
                }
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
                        let quoteable_route_count =
                            exact_evaluations.len().min(max_exact_route_budget);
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

        let all_feeds_healthy = feeds.iter().all(SolanaWebSocketProvider::is_healthy);
        if all_feeds_healthy && !feed_healthy {
            let quoteable_route_count = exact_evaluations.len().min(max_exact_route_budget);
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
                    "deferred_route_queue_depth_accumulator": deferred_route_queue_depth_accumulator,
                    "exact_route_reevaluations": exact_route_reevaluations,
                    "progressive_exact_quotes": progressive_exact_quotes,
                    "offline_progressive_exact_quotes": offline_progressive_exact_quotes,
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
        if dirty_routes.is_empty() {
            continue;
        }

        // Exact quote evaluation is an HTTP snapshot operation and does not
        // depend on WebSocket health. Continue the initial exact-quote queue
        // during a WS outage, but defer already-quoted dirty routes until the
        // feed is healthy.
        let dirty = if feed_healthy {
            take_dirty_budget(
                &mut dirty_routes,
                max_reevals_per_tick,
                &mut next_dirty_route_cursor,
            )
        } else {
            take_pending_exact_quote_budget(
                &mut dirty_routes,
                &exact_evaluations,
                max_offline_exact_quotes_per_tick,
                &mut next_dirty_route_cursor,
            )
        };
        if dirty.is_empty() {
            continue;
        }
        deferred_route_queue_depth_accumulator =
            deferred_route_queue_depth_accumulator.saturating_add(dirty_routes.len());
        for route_index in dirty {
            let was_awaiting_exact_quote = exact_evaluations
                .get(route_index)
                .and_then(|evaluation| evaluation.get("status"))
                .and_then(Value::as_str)
                == Some("awaiting_exact_quote");
            if was_awaiting_exact_quote {
                progressive_exact_quotes += 1;
                if !feed_healthy {
                    offline_progressive_exact_quotes += 1;
                }
            } else {
                websocket_triggered_route_refreshes += 1;
            }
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
            for key in newly_discovered {
                if subscribed_keys.contains(&key) {
                    continue;
                }
                if !try_queue_ws_account_key(
                    key,
                    &mut ws_account_keys,
                    &mut subscribed_keys,
                    effective_ws_subscription_limit,
                ) {
                    route_monitor_complete[route_index] = false;
                    ws_subscription_keys_skipped.insert(key);
                    continue;
                }
                if feed_shard_sizes.last().copied().unwrap_or(ws_shard_size) >= ws_shard_size {
                    let mut feed = connect_ws_shard(&ws_urls, weighted_sharding, &mut ws_rotation)
                        .map_err(|error| {
                            let mut safe_error = error.to_string();
                            for endpoint in &ws_urls {
                                safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                            }
                            std::io::Error::other(format!(
                                "could not connect additional route WebSocket shard (account={key}): {safe_error}"
                            ))
                        })?;
                    feed.subscribe(&[key])?;
                    feeds.push(feed);
                    feed_shard_sizes.push(1);
                } else {
                    let shard = feeds.len() - 1;
                    feeds[shard].subscribe(&[key])?;
                    feed_shard_sizes[shard] += 1;
                }
                let routes = account_routes.entry(key).or_default();
                if !routes.contains(&route_index) {
                    routes.push(route_index);
                }
            }
            log_route_event("route_reevaluated", route_index, ws_head_slot, &evaluation);
            exact_evaluations[route_index] = evaluation;
            exact_route_reevaluations += 1;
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
    let unquoted_candidate_route_count = exact_evaluations
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("awaiting_exact_quote"))
        .count();
    let exact_budget_exhausted_route_count = exact_evaluations
        .iter()
        .filter(|item| {
            item.get("status").and_then(Value::as_str) == Some("exact_evaluation_budget_exhausted")
        })
        .count();
    let evaluated_exact_route_count = exact_evaluations
        .len()
        .saturating_sub(unquoted_candidate_route_count)
        .saturating_sub(exact_budget_exhausted_route_count);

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
            "loan_amount_raw": evaluation.get("optimal_loan_amount_raw").cloned().unwrap_or(Value::Null),
            "loan_amount_sol": evaluation.get("optimal_loan_amount_sol").cloned().unwrap_or(Value::Null),
            "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
            "net_profit_sol": evaluation.get("net_profit_sol").cloned().unwrap_or(Value::Null),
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
                "POSITIVE CANDIDATE #{index}: currency={} loan={} amount_sol={} modeled_profit_sol={} net_profit_sol={} slot={}",
                item.get("profit_currency").unwrap_or(&Value::Null),
                item.get("loan_mint").unwrap_or(&Value::Null),
                item.get("optimal_loan_amount_sol").unwrap_or(&Value::Null),
                item.get("profit_after_modeled_costs_sol").unwrap_or(&Value::Null),
                item.get("net_profit_sol").unwrap_or(&Value::Null),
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
    put!(
        "exact_evaluation_budget_exhausted_route_count",
        exact_budget_exhausted_route_count
    );
    put!("initial_exact_route_batch_size", initial_exact_route_count);
    put!("initial_exact_quote_worker_count", quote_worker_count);
    put!(
        "initial_exact_quote_wall_elapsed_us",
        initial_exact_quote_wall_elapsed_us
    );
    put!("max_exact_route_budget", max_exact_route_budget);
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
    put!(
        "initial_exact_quote_duration_total_us",
        initial_exact_quote_duration_total_us
    );
    put!(
        "initial_exact_quote_duration_sample_count",
        initial_exact_quote_duration_samples_us.len()
    );
    put!(
        "initial_exact_quote_duration_p50_us",
        latency_percentile_us(&initial_exact_quote_duration_samples_us, 50)
    );
    put!(
        "initial_exact_quote_duration_p95_us",
        latency_percentile_us(&initial_exact_quote_duration_samples_us, 95)
    );
    put!("websocket_watch_elapsed_us", websocket_watch_elapsed_us);
    put!("scanner_elapsed_us", scanner_elapsed_us);
    put!("simulation_enabled", scanner_simulation_enabled());
    put!(
        "exact_quote_selection",
        serde_json::json!({
            "total_limit": exact_limit,
            "initial_batch_limit": initial_exact_route_count,
            "scheduling": "initial_exact_batch_then_progressive_dirty_queue_round_robin",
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
    put!("exact_route_reevaluations", exact_route_reevaluations);
    put!("progressive_exact_quotes", progressive_exact_quotes);
    put!(
        "offline_progressive_exact_quotes",
        offline_progressive_exact_quotes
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
            "not_included": "routes outside an explicit exact quote budget are reported separately and are not counted as negative",
            "no_live_execution": true
        })
    );
    put!("initial_exact_quote_status_counts", initial_status_counts);
    put!(
        "initial_exact_quote_rejection_reason_prefix_counts",
        rejection_reason_counts
    );
    put!(
        "important",
        serde_json::json!([
            "WebSocket account updates trigger re-evaluation of affected routes; the quote itself is refreshed from one coherent HTTP getMultipleAccounts context",
            "WebSocket account subscriptions are capped by SCAN_WS_MAX_ACCOUNTS; complete route dependency sets are admitted by priority and incomplete coverage is reported",
            "a positive estimate is not a confirmed net opportunity unless base, priority, and Jito costs are all configured and priced",
            "no transaction is signed, simulated, or submitted by this scanner"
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
            "exact_budget_exhausted_routes": exact_budget_exhausted_route_count,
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
            "initial_exact_quote_wall_elapsed_us": initial_exact_quote_wall_elapsed_us,
            "initial_exact_quote_worker_count": quote_worker_count,
            "ws_account_subscription_requests_accepted": ws_account_subscription_requests_accepted,
            "ws_account_subscriptions_confirmed": ws_account_subscriptions_confirmed,
            "ws_subscription_account_limit": max_ws_subscription_accounts,
            "ws_subscription_keys_skipped_by_limit": ws_subscription_keys_skipped.len(),
            "initial_exact_quote_duration_total_us": initial_exact_quote_duration_total_us,
            "websocket_watch_elapsed_us": websocket_watch_elapsed_us,
            "scanner_elapsed_us": scanner_elapsed_us,
            "exact_route_reevaluations": exact_route_reevaluations,
            "progressive_exact_quotes": progressive_exact_quotes,
            "offline_progressive_exact_quotes": offline_progressive_exact_quotes,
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
mod initial_quote_concurrency_tests {
    use super::{
        bounded_initial_quote_worker_count, configured_ws_subscription_limit,
        confirmed_pool_universe_watch_key_count, confirmed_ws_subscription_keys,
        try_queue_ws_account_key,
    };
    use solana_sdk::pubkey::Pubkey;
    use std::collections::HashSet;

    #[test]
    fn quote_worker_count_defaults_to_four_and_respects_route_count() {
        assert_eq!(bounded_initial_quote_worker_count(None, 50), 4);
        assert_eq!(bounded_initial_quote_worker_count(None, 2), 2);
        assert_eq!(bounded_initial_quote_worker_count(None, 0), 0);
    }

    #[test]
    fn quote_worker_count_is_clamped_to_one_through_eight() {
        assert_eq!(bounded_initial_quote_worker_count(Some("0"), 50), 1);
        assert_eq!(bounded_initial_quote_worker_count(Some("99"), 50), 8);
        assert_eq!(bounded_initial_quote_worker_count(Some("2"), 50), 2);
        assert_eq!(bounded_initial_quote_worker_count(Some("invalid"), 50), 4);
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
