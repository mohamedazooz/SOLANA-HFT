//! Multi-DEX pool discovery and live WebSocket monitor.
//!
//! Bootstrap discovery uses official Meteora, Raydium, and Kamino inventory
//! APIs, followed by on-chain account decoding/owner validation. WebSocket
//! account updates dirty only affected routes; exact quotes are refreshed from
//! a coherent single-context HTTP snapshot. This tool never submits transactions.

use arb_damm_v2::DammV2Adapter;
use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::{DexAdapter, DiscoveredKeys, FlashLoanSource, MultiDexRouter};
use arb_raydium::{
    RaydiumClmmAdapter, RaydiumCpmmAdapter, CLMM_POOL_DISC, CLMM_POOL_STATE_LEN, CPMM_POOL_DISC,
    CPMM_POOL_STATE_LEN,
};
use arb_strategy::{
    derive_leg_direction,
    optimizer::{optimize_loan_amount, SizingBounds},
    ArbLoop, ExternalCosts,
};
use arb_tx::{
    compose_flash_arb, seal_message_v1, FlashArbAccounts, TipTransfer, TxConstraints, V1Budget,
};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY,
    WriteVersion,
};
use commons::dlmm::accounts::LbPair;
use klend_interface::state::Reserve;
use serde_json::Value;
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_pubkey::Pubkey;
use solana_sdk::{
    commitment_config::CommitmentConfig, hash::Hash, sysvar::clock::ID as CLOCK_SYSVAR_ID,
};
use spl_discriminator::SplDiscriminate;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_REPORT_ROUTES: usize = 200;
const DEFAULT_WS_SHARD_SIZE: usize = 100;
const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];

#[derive(Debug, Clone)]
struct Pool {
    key: Pubkey,
    mint_x: Pubkey,
    mint_y: Pubkey,
    dex: &'static str,
    /// Reserve/vault token accounts; `Pubkey::default()` when unknown
    /// (inventory-file entries), which marks the pool as unverifiable.
    vault_x: Pubkey,
    vault_y: Pubkey,
    /// Measured executable-liquidity proxy used to prioritize monitoring:
    /// CLMM = on-chain in-range liquidity, DLMM/CPMM = sum of both vault
    /// balances (raw units; cross-mint comparison is a heuristic).
    /// `0` = unknown (inventory-file entries sort last).
    rank: u128,
}

#[derive(Debug, Clone)]
struct LoanReserve {
    key: Pubkey,
    mint: Pubkey,
}

#[derive(Debug, Clone)]
struct Candidate {
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    pool_a: Pubkey,
    pool_a_dex: &'static str,
    pool_b: Pubkey,
    pool_b_dex: &'static str,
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
                    "HELIUS_WS_URL_1",
                    "HELIUS_WS_URL_2",
                    "ALCHEMY_WS_URL",
                ],
            )?,
            env_urls(
                "RPC_HTTP_URL",
                &[
                    "RPC_HTTP_FALLBACK_URLS",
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

    let dlmm = MeteoraDlmmAdapter::new(MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID, 4, 16, 0)?;
    let (clmm, cpmm, flash_source) = if cluster == "devnet" {
        (
            RaydiumClmmAdapter::devnet(0)?,
            RaydiumCpmmAdapter::devnet(0)?,
            KaminoKlendAdapter::devnet(0),
        )
    } else {
        (
            RaydiumClmmAdapter::mainnet(0)?,
            RaydiumCpmmAdapter::mainnet(0)?,
            KaminoKlendAdapter::mainnet(0),
        )
    };

    // DAMM v2 has no wired devnet deployment; bind it on mainnet only,
    // mirroring the bot's production DEX registry.
    let damm = if cluster == "devnet" {
        None
    } else {
        Some(DammV2Adapter::new(
            arb_config::pins::damm_program_id(),
            0,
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
    let per_dex_limit = monitored_pools_per_dex();
    let (pools, monitor_dropped) = keep_most_liquid_per_dex(pools, per_dex_limit);
    eprintln!(
        "monitoring the most liquid pools per DEX (limit {per_dex_limit}): kept {}, dropped {monitor_dropped}",
        pools.len()
    );

    let dlmm_count = pools.iter().filter(|p| p.dex == "Meteora-DLMM").count();
    let damm_count = pools.iter().filter(|p| p.dex == "DAMM-V2").count();
    let clmm_count = pools.iter().filter(|p| p.dex == "Raydium-CLMM").count();
    let cpmm_count = pools.iter().filter(|p| p.dex == "Raydium-CPMM").count();
    eprintln!(
        "Inventory file: DLMM={dlmm_count}, DAMM={damm_count}, CLMM={clmm_count}, CPMM={cpmm_count}"
    );

    let best_reserve = select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    eprintln!(
        "{} flash-loanable Kamino reserve mints discovered",
        best_reserve.len()
    );

    let mut candidates = build_candidates(&pools, &best_reserve);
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
        let mut monitored = HashSet::from([
            candidate.pool_a,
            candidate.pool_b,
            candidate.flash_reserve,
            candidate.loan_mint,
            candidate.mid_mint,
            CLOCK_SYSVAR_ID,
        ]);
        if let Some(keys) = evaluation
            .get("monitored_account_keys")
            .and_then(Value::as_array)
        {
            for raw in keys.iter().filter_map(Value::as_str) {
                if let Ok(key) = Pubkey::from_str(raw) {
                    monitored.insert(key);
                }
            }
        }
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

    let mut feeds: Vec<SolanaWebSocketProvider> = Vec::new();
    let mut feed_shard_sizes: Vec<usize> = Vec::new();
    for chunk in ws_account_keys.chunks(ws_shard_size) {
        let mut feed = SolanaWebSocketProvider::connect(ws_urls.clone()).map_err(|_| {
            std::io::Error::other("could not connect to configured WebSocket endpoints")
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

    let mut pool_keys: HashSet<Pubkey> = candidates
        .iter()
        .flat_map(|candidate| [candidate.pool_a, candidate.pool_b])
        .collect();
    let mut pool_slots: HashMap<Pubkey, u64> = HashMap::new();
    let mut ws_notifications = 0usize;
    let mut ws_head_slot = 0u64;
    let mut ws_route_reevaluations = 0usize;
    let mut ws_route_trigger_events = 0usize;
    let mut ws_routes_marked_dirty = 0usize;
    let mut ws_coalesced_dirty_marks = 0usize;
    let mut ws_max_event_batch = 0usize;
    let mut ws_loop_iterations = 0usize;
    let mut reevaluation_latency_samples_us = Vec::new();
    let mut feed_healthy = feeds.iter().all(SolanaWebSocketProvider::is_healthy);
    let mut dirty_routes: HashSet<usize> = (0..exact_evaluations.len()).collect();
    let startup_dirty_at = Instant::now();
    let mut dirty_since: HashMap<usize, Instant> = dirty_routes
        .iter()
        .map(|route| (*route, startup_dirty_at))
        .collect();
    let mut last_health_log = Instant::now();
    for (route_index, evaluation) in exact_evaluations.iter().enumerate() {
        log_route_event("initial_route_evaluated", route_index, 0, evaluation);
    }
    println!(
        "{}",
        serde_json::json!({
            "event": "scanner_started",
            "timestamp_unix_ns": now_unix_ns(),
            "cluster": cluster,
            "candidate_routes": candidates.len(),
            "evaluated_routes": exact_evaluations.len(),
            "ws_accounts": ws_account_keys.len(),
            "ws_shards": feeds.len(),
            "ws_shard_size": ws_shard_size,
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
            let (fresh_pools, _) = keep_most_liquid_per_dex(fresh_pools, monitored_pools_per_dex());
            let fresh_best =
                select_active_kamino_reserves(&rpc_urls, &fresh_reserves, &flash_source)?;
            let fresh_candidates = build_candidates(&fresh_pools, &fresh_best);
            let mut added = 0usize;
            for candidate in fresh_candidates {
                if candidates.iter().any(|existing| {
                    existing.flash_reserve == candidate.flash_reserve
                        && existing.loan_mint == candidate.loan_mint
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
                let mut monitored = HashSet::from([
                    candidate.pool_a,
                    candidate.pool_b,
                    candidate.flash_reserve,
                    candidate.loan_mint,
                    candidate.mid_mint,
                    CLOCK_SYSVAR_ID,
                ]);
                if let Some(keys) = evaluation
                    .get("monitored_account_keys")
                    .and_then(Value::as_array)
                {
                    for raw in keys.iter().filter_map(Value::as_str) {
                        if let Ok(key) = Pubkey::from_str(raw) {
                            monitored.insert(key);
                        }
                    }
                }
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
                            let mut feed = SolanaWebSocketProvider::connect(ws_urls.clone())
                                .map_err(|_| {
                                    std::io::Error::other(
                                        "could not connect an inventory-rescan WebSocket shard",
                                    )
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
                    ws_head_slot = ws_head_slot.max(update.slot);
                    if pool_keys.contains(&update.pubkey) {
                        pool_slots.insert(update.pubkey, update.slot);
                    }
                    if let Some(routes) = account_routes.get(&update.pubkey) {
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
                        ws_head_slot = ws_head_slot.max(update.slot);
                        if pool_keys.contains(&update.pubkey) {
                            pool_slots.insert(update.pubkey, update.slot);
                        }
                        if let Some(routes) = account_routes.get(&update.pubkey) {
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
                FeedEvent::Slot { slot } => ws_head_slot = ws_head_slot.max(slot),
                FeedEvent::Disconnected { provider, reason } => {
                    eprintln!(
                        "WebSocket shard disconnected ({provider}): {reason}; pausing route refresh"
                    );
                }

                FeedEvent::Connected { provider } => {
                    let (marked, coalesced) = mark_routes_dirty(
                        0..exact_evaluations.len(),
                        &mut dirty_routes,
                        &mut dirty_since,
                        Instant::now(),
                    );
                    ws_routes_marked_dirty += marked;
                    ws_coalesced_dirty_marks += coalesced;
                    eprintln!("WebSocket shard connected: {provider}; scheduling reconciliation");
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
                    "ws_route_trigger_events": ws_route_trigger_events,
                    "routes_marked_dirty": ws_routes_marked_dirty,
                    "coalesced_dirty_marks": ws_coalesced_dirty_marks,
                    "dirty_routes": dirty_routes.len(),
                    "route_reevaluations": ws_route_reevaluations,
                    "max_event_batch": ws_max_event_batch,
                    "loop_iterations": ws_loop_iterations,
                    "reevaluation_latency_sample_count": reevaluation_latency_samples_us.len(),
                    "reevaluation_latency_sample_window": "last_up_to_4096_route_evaluations",
                    "reevaluation_latency_p50_us": latency_percentile_us(&reevaluation_latency_samples_us, 50),
                    "reevaluation_latency_p95_us": latency_percentile_us(&reevaluation_latency_samples_us, 95),
                    "reevaluation_latency_p99_us": latency_percentile_us(&reevaluation_latency_samples_us, 99),
                    "head_slot": ws_head_slot
                })
            );
            last_health_log = Instant::now();
        }
        if !feed_healthy || dirty_routes.is_empty() {
            continue;
        }

        let dirty: Vec<usize> = dirty_routes.drain().collect();
        for route_index in dirty {
            let Some(candidate) = candidates.get(route_index) else {
                continue;
            };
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
            if let Some(started) = dirty_since.remove(&route_index) {
                let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                if reevaluation_latency_samples_us.len() >= 4_096 {
                    reevaluation_latency_samples_us.drain(..2_048);
                }
                reevaluation_latency_samples_us.push(elapsed_us);
            }

            // Keep old keys (safe, sometimes noisy) and add newly selected
            // bins/tick arrays. Open another WS shard only when the last fills.
            let mut newly_discovered = Vec::new();
            if let Some(keys) = evaluation
                .get("monitored_account_keys")
                .and_then(Value::as_array)
            {
                for raw in keys.iter().filter_map(Value::as_str) {
                    let Ok(key) = Pubkey::from_str(raw) else {
                        continue;
                    };
                    if subscribed_keys.insert(key) {
                        ws_account_keys.push(key);
                        newly_discovered.push(key);
                    }
                    let routes = account_routes.entry(key).or_default();
                    if !routes.contains(&route_index) {
                        routes.push(route_index);
                    }
                }
            }
            for key in newly_discovered {
                if feed_shard_sizes.last().copied().unwrap_or(ws_shard_size) >= ws_shard_size {
                    let mut feed =
                        SolanaWebSocketProvider::connect(ws_urls.clone()).map_err(|_| {
                            std::io::Error::other("could not connect an additional WebSocket shard")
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
            let slot_a = pool_slots.get(&candidate.pool_a).copied();
            let slot_b = pool_slots.get(&candidate.pool_b).copied();
            let pool_accounts_same_slot = matches!((slot_a, slot_b), (Some(a), Some(b)) if a == b);
            serde_json::json!({
                "flash_reserve": candidate.flash_reserve,
                "loan_mint": candidate.loan_mint,
                "intermediate_mint": candidate.mid_mint,
                "pool_a": candidate.pool_a,
                "pool_a_dex": candidate.pool_a_dex,
                "pool_b": candidate.pool_b,
                "pool_b_dex": candidate.pool_b_dex,
                "pool_a_ws_slot": slot_a,
                "pool_b_ws_slot": slot_b,
                "pool_accounts_same_slot": pool_accounts_same_slot,
                "ws_monitor_coverage_complete": route_monitor_complete.get(route_index).copied().unwrap_or(false),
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
        "pool_counts": {
            "meteora_dlmm": dlmm_count,
            "raydium_clmm": clmm_count,
            "raydium_cpmm": cpmm_count
        },
        "unique_pool_count": pools.len(),
        "mint_pairs_with_multiple_pools": count_multi_pool_pairs(&pools),
        "kamino_loanable_mints": best_reserve.len(),
        "candidate_route_count": candidates.len(),
        "ws_subscribed_account_count": ws_account_keys.len(),
        "ws_account_notifications": ws_notifications,
        "ws_route_trigger_events": ws_route_trigger_events,
        "ws_routes_marked_dirty": ws_routes_marked_dirty,
        "ws_coalesced_dirty_marks": ws_coalesced_dirty_marks,
        "ws_route_reevaluations": ws_route_reevaluations,
        "ws_max_event_batch": ws_max_event_batch,
        "ws_loop_iterations": ws_loop_iterations,
        "ws_reevaluation_latency_p50_us": latency_percentile_us(&reevaluation_latency_samples_us, 50),
        "ws_reevaluation_latency_p95_us": latency_percentile_us(&reevaluation_latency_samples_us, 95),
        "ws_reevaluation_latency_p99_us": latency_percentile_us(&reevaluation_latency_samples_us, 99),
        "ws_subscription_shard_count": feeds.len(),
        "ws_shard_size": ws_shard_size,
        "ws_head_slot": ws_head_slot,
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
        "Pools: DLMM={dlmm_count}, CLMM={clmm_count}, CPMM={cpmm_count}; routes={}; WS notifications={ws_notifications}; route triggers={ws_route_trigger_events}; marked dirty={ws_routes_marked_dirty}; coalesced={ws_coalesced_dirty_marks}; route refreshes={ws_route_reevaluations}; max batch={ws_max_event_batch}; p95 refresh latency={}us; head_slot={ws_head_slot}",
        candidates.len(),
        latency_percentile_us(&reevaluation_latency_samples_us, 95).unwrap_or_default()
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

fn evaluate_candidate(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let base_keys = [
        candidate.pool_a,
        candidate.pool_b,
        candidate.flash_reserve,
        candidate.loan_mint,
        candidate.mid_mint,
        CLOCK_SYSVAR_ID,
    ];
    let bootstrap = fetch_snapshot_view(urls, &base_keys)?;
    bootstrap.coherent(0)?;

    let pair_a = dex.pool_mints(&candidate.pool_a, &bootstrap)?;
    let pair_b = dex.pool_mints(&candidate.pool_b, &bootstrap)?;
    if pair_a.other(&candidate.loan_mint) != Some(candidate.mid_mint)
        || pair_b.other(&candidate.mid_mint) != Some(candidate.loan_mint)
    {
        return Err("candidate pool mints do not form a closed two-pool cycle".into());
    }
    let direction_a = swap_for_input(pair_a, candidate.loan_mint)?;
    let direction_b = swap_for_input(pair_b, candidate.mid_mint)?;

    let initial_a = dex.discover_account_keys(&candidate.pool_a, &bootstrap, direction_a)?;
    let initial_b = dex.discover_account_keys(&candidate.pool_b, &bootstrap, direction_b)?;
    let initial_flash = flash.required_accounts(&candidate.flash_reserve, &bootstrap)?;
    let first_keys = merge_discovered_keys(&base_keys, &initial_a, &initial_b, &initial_flash);
    let discovery_view = fetch_snapshot_view(urls, &first_keys)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_b)?;

    // Re-discover after loading optional bitmap extensions. CLMM/DLMM can
    // select a different auxiliary-account working set when the extension
    // exists, so the final account set is closed over this second pass.
    let refined_a = dex.discover_account_keys(&candidate.pool_a, &discovery_view, direction_a)?;
    let refined_b = dex.discover_account_keys(&candidate.pool_b, &discovery_view, direction_b)?;
    let refined_flash = flash.required_accounts(&candidate.flash_reserve, &discovery_view)?;
    let final_keys = merge_discovered_keys(&first_keys, &refined_a, &refined_b, &refined_flash);
    let view = fetch_snapshot_view(urls, &final_keys)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_b)?;
    view.coherent(0)?;

    for key in refined_a
        .required
        .iter()
        .chain(refined_b.required.iter())
        .chain(refined_flash.iter())
    {
        if view.get(key).is_none() {
            return Err(
                format!("required quote account missing from coherent snapshot: {key}").into(),
            );
        }
    }

    let loop_def = ArbLoop {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        pool_a: candidate.pool_a,
        pool_b: candidate.pool_b,
    };
    let reserve_snapshot = view
        .get(&candidate.flash_reserve)
        .ok_or("Kamino reserve missing from coherent snapshot")?;
    let reserve_state = flash.decode_reserve(reserve_snapshot)?;
    let reserve_available = reserve_state.available_liquidity();
    if reserve_state.status() != 0
        || reserve_state.is_emergency_mode()
        || reserve_state.config.fees.flash_loan_fee_sf == u64::MAX
    {
        return Err(
            "Kamino reserve is inactive, in emergency mode, or has flash loans disabled".into(),
        );
    }
    if reserve_available == 0 {
        return Err("Kamino reserve has no available liquidity".into());
    }
    let (costs, costs_complete) = external_costs(dex, &view, &loop_def, candidate.mid_mint)?;
    let sizing = optimize_loan_amount(
        &loop_def,
        flash,
        dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: reserve_available,
        },
        128,
        &costs,
    )?;
    let plan = sizing.plan;
    let mut status = classify_profit(plan.net_profit_raw, costs_complete);
    let net_profit = if costs_complete {
        serde_json::Value::String(plan.net_profit_raw.to_string())
    } else {
        serde_json::Value::Null
    };
    let simulation = if costs_complete && plan.net_profit_raw > 0 {
        match std::env::var("SCAN_SIMULATE").as_deref() {
            Ok("1") | Ok("true") | Ok("yes") => match std::env::var("SCAN_SIMULATION_PAYER") {
                Ok(payer) if !payer.trim().is_empty() => {
                    ensure_simulation_prerequisites(urls, &payer, &plan, &view)?;
                    match simulate_flash_plan(urls, &payer, flash, dex, &view, &plan, &costs) {
                        Ok(result) => {
                            if result["status"].as_str() == Some("passed") {
                                status = "positive_candidate_simulation_passed";
                            } else {
                                status = "positive_candidate_simulation_failed";
                            }
                            result
                        }
                        Err(error) => {
                            status = "positive_candidate_simulation_failed";
                            serde_json::json!({"status":"failed","reason":error.to_string()})
                        }
                    }
                }
                _ => serde_json::json!({
                    "status":"not_configured",
                    "reason":"SCAN_SIMULATION_PAYER is required; use a funded Devnet test wallet with both token ATAs"
                }),
            },
            _ => serde_json::json!({"status":"not_requested"}),
        }
    } else {
        serde_json::json!({"status":"skipped","reason":"candidate is not positive after complete modeled costs"})
    };

    Ok(serde_json::json!({
        "status": status,
        "simulation": simulation,
        "loan_mint": candidate.loan_mint,
        "intermediate_mint": candidate.mid_mint,
        "flash_reserve": candidate.flash_reserve,
        "pool_a": candidate.pool_a,
        "pool_a_dex": candidate.pool_a_dex,
        "pool_b": candidate.pool_b,
        "pool_b_dex": candidate.pool_b_dex,
        "quote_slot": view.clock.slot.0,
        "all_quote_accounts_same_slot": true,
        "snapshot_account_count": view.len(),
        "flash_reserve_available_raw": reserve_available,
        "flash_loan_fee_sf": reserve_state.config.fees.flash_loan_fee_sf,
        "optimal_loan_amount_raw": plan.loan_amount,
        "leg_a_amount_out_raw": plan.leg_a.amount_out,
        "leg_b_amount_out_raw": plan.leg_b.amount_out,
        "total_repayment_raw": plan.total_repayment,
        "flash_loan_fee_raw": plan.flash_terms.origination_fee,
        "gross_profit_raw": plan.gross_profit_raw.to_string(),
        "profit_after_modeled_costs_raw": plan.net_profit_raw.to_string(),
        "net_profit_raw": net_profit,
        "costs_complete": costs_complete,
        "profit_semantics": if costs_complete {
            "after_dex_fees_flash_fee_base_priority_and_jito_costs; still requires transaction simulation"
        } else {
            "after_dex_fees_flash_fee_and_only_configured_lamport_costs; incomplete and not net profit"
        },
        "network_fee_lamports": costs.network_fee_lamports,
        "priority_fee_lamports": costs.priority_fee_lamports,
        "jito_tip_lamports": costs.tip_lamports,
        "leg_a_fee_raw": plan.leg_a.fee,
        "leg_a_protocol_fee_raw": plan.leg_a.protocol_fee,
        "leg_a_creator_fee_raw": plan.leg_a.creator_fee,
        "leg_a_input_transfer_fee_raw": plan.leg_a.input_transfer_fee,
        "leg_a_output_transfer_fee_raw": plan.leg_a.output_transfer_fee,
        "leg_b_fee_raw": plan.leg_b.fee,
        "leg_b_protocol_fee_raw": plan.leg_b.protocol_fee,
        "leg_b_creator_fee_raw": plan.leg_b.creator_fee,
        "leg_b_input_transfer_fee_raw": plan.leg_b.input_transfer_fee,
        "leg_b_output_transfer_fee_raw": plan.leg_b.output_transfer_fee,
        "optimizer_evaluated": sizing.evaluated,
        "optimizer_infeasible": sizing.infeasible,
        "optimizer_skipped_by_budget": sizing.skipped_by_budget,
        "optimizer_total_candidates": sizing.total_candidates,
        "depth_capped_max_raw": sizing.depth_capped_max,
        "analytic_estimate_raw": sizing.analytic_estimate,
        "monitored_account_keys": final_keys.iter().map(ToString::to_string).collect::<Vec<_>>()
    }))
}

fn log_route_event(event: &str, route_index: usize, slot: u64, evaluation: &Value) {
    println!(
        "{}",
        serde_json::json!({
            "event": event,
            "timestamp_unix_ns": now_unix_ns(),
            "route_index": route_index,
            "slot": slot,
            "status": evaluation.get("status").cloned().unwrap_or(Value::Null),
            "net_profit_raw": evaluation.get("net_profit_raw").cloned().unwrap_or(Value::Null),
            "profit_after_modeled_costs_raw": evaluation
                .get("profit_after_modeled_costs_raw")
                .cloned()
                .unwrap_or(Value::Null),
            "simulation": evaluation.get("simulation").cloned().unwrap_or(Value::Null)
        })
    );
}

fn run_devnet_smoke(
    rpc_urls: &[String],
    ws_urls: &[String],
    seconds: u64,
) -> Result<(), Box<dyn Error>> {
    let snapshot = fetch_snapshot_view(rpc_urls, &[CLOCK_SYSVAR_ID])?;
    let clock_account = snapshot
        .get(&CLOCK_SYSVAR_ID)
        .ok_or("Devnet getMultipleAccounts did not return the Clock sysvar")?;
    let snapshot_slot = clock_account.slot.0;

    let mut feed = SolanaWebSocketProvider::connect(ws_urls.to_vec())
        .map_err(|_| std::io::Error::other("could not connect to Devnet WebSocket"))?;
    feed.subscribe(&[CLOCK_SYSVAR_ID])?;

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let min_notifications = std::env::var("SCAN_DEVNET_SMOKE_MIN_NOTIFICATIONS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(5)
        .clamp(2, 60);
    let mut notification_count = 0usize;
    let mut observed_slots = HashSet::new();
    while Instant::now() < deadline {
        if let Some(event) = feed.next_event(Duration::from_millis(500))? {
            match event {
                FeedEvent::Account(update) if update.pubkey == CLOCK_SYSVAR_ID => {
                    notification_count += 1;
                    observed_slots.insert(update.slot);
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "devnet_clock_account_notification",
                            "timestamp_unix_ns": now_unix_ns(),
                            "slot": update.slot,
                            "notification_count": notification_count
                        })
                    );
                }

                FeedEvent::Connected { provider } => {
                    eprintln!("Devnet WebSocket connected: {provider}");
                }
                FeedEvent::Disconnected { provider, reason } => {
                    return Err(
                        format!("Devnet WebSocket disconnected ({provider}): {reason}").into(),
                    );
                }
                _ => {}
            }
        }
    }

    if !feed.is_healthy()
        || notification_count < min_notifications
        || observed_slots.len() < min_notifications
    {
        return Err(format!(
            "Devnet WebSocket smoke failed: healthy={}, notifications={} (minimum={}), distinct_slots={} (minimum={})",
            feed.is_healthy(),
            notification_count,
            min_notifications,
            observed_slots.len(),
            min_notifications
        )
        .into());
    }
    println!(
        "{}",
        serde_json::json!({
            "event": "devnet_rpc_ws_smoke_passed",
            "rpc_snapshot": "passed",
            "snapshot_slot": snapshot_slot,
            "ws_account_notifications": notification_count,
            "distinct_notification_slots": observed_slots.len(),
            "minimum_notifications_required": min_notifications,
            "transaction_submitted": false
        })
    );
    Ok(())
}

fn associated_token_address(
    owner: &Pubkey,
    mint: &Pubkey,
    view: &SnapshotView,
) -> Result<Pubkey, Box<dyn Error>> {
    const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
    let mint_snapshot = view
        .get(mint)
        .ok_or_else(|| format!("mint {mint} missing from quote snapshot"))?;
    Ok(Pubkey::find_program_address(
        &[owner.as_ref(), mint_snapshot.owner.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0)
}

/// Fetch and verify the payer + loan/mid ATAs that a flash-arb simulation
/// needs on-chain. The CU probe skips this gate on purpose: the RPC-side
/// failure (missing account load) and its `unitsConsumed` are the thing
/// being measured, and nothing is signed either way.
fn ensure_simulation_prerequisites(
    rpc_urls: &[String],
    payer_raw: &str,
    plan: &arb_strategy::ArbPlan,
    view: &SnapshotView,
) -> Result<(), Box<dyn Error>> {
    let payer = Pubkey::from_str(payer_raw)?;
    let loan_ata = associated_token_address(&payer, &plan.loop_def.loan_mint, view)?;
    let mid_ata = associated_token_address(&payer, &plan.leg_a_direction.output_mint, view)?;
    let user_accounts = fetch_snapshot_view(rpc_urls, &[payer, loan_ata, mid_ata])?;
    for key in [payer, loan_ata, mid_ata] {
        if user_accounts.get(&key).is_none() {
            return Err(
                format!("simulation prerequisite account is not initialized: {key}").into(),
            );
        }
    }
    Ok(())
}

fn simulate_flash_plan(
    rpc_urls: &[String],
    payer_raw: &str,
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &arb_strategy::ArbPlan,
    costs: &ExternalCosts,
) -> Result<Value, Box<dyn Error>> {
    let payer = Pubkey::from_str(payer_raw)?;
    let loan_ata = associated_token_address(&payer, &plan.loop_def.loan_mint, view)?;
    let mid_ata = associated_token_address(&payer, &plan.leg_a_direction.output_mint, view)?;

    // Mirror the live engine's constraints exactly: same slippage floor
    // default, same on-chain net-profit floor, same budgets. A scanner
    // simulation must exercise the transaction the engine would submit.
    let mut limits = arb_strategy::tx_limits::TxExecutionLimits::scanner_defaults();
    if let Some(value) = std::env::var("SCAN_SIMULATION_SLIPPAGE_BPS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        limits.max_slippage_bps = value.clamp(0, 5_000);
    }
    if let Some(value) = std::env::var("SCAN_MIN_NET_PROFIT_RAW")
        .ok()
        .and_then(|value| value.parse::<i128>().ok())
    {
        limits.min_net_profit_raw = value;
    }
    let (min_out_a, min_out_b) = limits.closing_min_outputs(plan)?;

    let tip = if costs.tip_lamports == 0 {
        None
    } else {
        Some(TipTransfer {
            tip_account: Pubkey::from_str(&std::env::var("SCAN_JITO_TIP_ACCOUNT")?)?,
            lamports: costs.tip_lamports,
        })
    };
    let constraints = TxConstraints {
        max_priority_fee_lamports: costs.priority_fee_lamports,
        max_tip_lamports: costs.tip_lamports,
        max_message_size: 4_096,
    };
    let accounts = FlashArbAccounts {
        user: payer,
        user_loan_ata: loan_ata,
        user_mid_ata: mid_ata,
    };
    let composed = compose_flash_arb(
        flash,
        dex,
        view,
        plan,
        &accounts,
        &constraints,
        costs.priority_fee_lamports,
        tip,
        min_out_a,
        min_out_b,
    )?;
    let budget = V1Budget {
        compute_unit_limit: limits.compute_unit_limit,
        loaded_accounts_data_size_limit: limits.loaded_accounts_data_size_limit,
        priority_fee_lamports: costs.priority_fee_lamports,
        heap_size: None,
    };
    let sealed = seal_message_v1(
        &payer,
        &composed.instructions,
        &budget,
        Hash::default(),
        &constraints,
    )?;

    let mut failures = Vec::new();
    for (provider_index, url) in rpc_urls.iter().enumerate() {
        let request = serde_json::json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"simulateTransaction",
            "params":[
                sealed.unsigned_wire_base64(),
                {
                    "encoding":"base64",
                    "sigVerify":false,
                    "replaceRecentBlockhash":true,
                    "commitment":"confirmed",
                    "innerInstructions":true
                }
            ]
        });
        let response = match ureq::post(url)
            .header("content-type", "application/json")
            .send_json(&request)
        {
            Ok(response) => match response.into_body().read_json::<Value>() {
                Ok(value) => value,
                Err(error) => {
                    failures.push(format!(
                        "provider #{} invalid JSON: {error}",
                        provider_index + 1
                    ));
                    continue;
                }
            },
            Err(error) => {
                failures.push(format!(
                    "provider #{} simulation RPC error: {}",
                    provider_index + 1,
                    error.to_string().replace(url, "<redacted-rpc-endpoint>")
                ));
                continue;
            }
        };
        if let Some(error) = response.get("error") {
            failures.push(format!("provider #{}: {error}", provider_index + 1));
            continue;
        }
        let Some(value) = response.pointer("/result/value") else {
            failures.push(format!(
                "provider #{} omitted result.value",
                provider_index + 1
            ));
            continue;
        };
        let error = value.get("err").cloned().unwrap_or(Value::Null);
        let status = if error.is_null() { "passed" } else { "failed" };
        let logs = value["logs"]
            .as_array()
            .map(|items| items.iter().take(80).cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        return Ok(serde_json::json!({
            "status": status,
            "err": error,
            "units_consumed": value.get("unitsConsumed").cloned().unwrap_or(Value::Null),
            "logs": logs,
            "transaction_submitted": false,
            "message_version": 1,
            "message_size_bytes": sealed.size_bytes
        }));
    }
    Err(format!(
        "simulateTransaction failed across providers: {}",
        failures.join(" | ")
    )
    .into())
}

/// Phase 3 measurement probe: re-quotes live candidates through the exact
/// scan path, then builds the full flash-arb v1 transaction for the best plan
/// (positive or not) and simulates it via `simulateTransaction` with
/// `sigVerify:false, replaceRecentBlockhash:true`. Read-only by construction:
/// only a public payer key is consumed, nothing is ever signed or submitted,
/// and `units_consumed` plus the raw simulation failure are reported as-is.
pub fn run_cu_probe() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let cluster = std::env::var("SOLANA_CLUSTER").unwrap_or_else(|_| "devnet".into());
    if cluster != "mainnet-beta" && cluster != "devnet" {
        return Err(
            format!("unsupported SOLANA_CLUSTER={cluster}; use mainnet-beta or devnet").into(),
        );
    }
    let rpc_urls = if cluster == "devnet" {
        env_urls_or_default(
            "DEVNET_RPC_HTTP_URL",
            &["DEVNET_RPC_HTTP_FALLBACK_URLS"],
            "https://api.devnet.solana.com",
        )
    } else {
        env_urls(
            "RPC_HTTP_URL",
            &[
                "RPC_HTTP_FALLBACK_URLS",
                "SOLANA_RPC_FALLBACK_URLS",
                "ONFINALITY_RPC_URL",
            ],
        )?
    };

    let dlmm = MeteoraDlmmAdapter::new(MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID, 4, 16, 0)?;
    let (clmm, cpmm, flash_source) = if cluster == "devnet" {
        (
            RaydiumClmmAdapter::devnet(0)?,
            RaydiumCpmmAdapter::devnet(0)?,
            KaminoKlendAdapter::devnet(0),
        )
    } else {
        (
            RaydiumClmmAdapter::mainnet(0)?,
            RaydiumCpmmAdapter::mainnet(0)?,
            KaminoKlendAdapter::mainnet(0),
        )
    };
    let damm = if cluster == "devnet" {
        None
    } else {
        Some(DammV2Adapter::new(
            arb_config::pins::damm_program_id(),
            0,
            25,
        )?)
    };

    let (pools, reserves) = if cluster == "devnet" {
        discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?
    } else {
        load_inventory()?
    };
    let best_reserve = select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    let candidates = build_candidates(&pools, &best_reserve);
    eprintln!(
        "cu_probe: {} two-pool candidates available",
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

    // Devnet DLMM pools are mostly empty, so probe Raydium-legged routes
    // first: pairs are ordered by how many DLMM legs they contain, then by
    // keys, keeping the walk deterministic.
    let mut probe_order: Vec<&Candidate> = candidates.iter().collect();
    probe_order.sort_by_key(|candidate| {
        let dlmm_legs = usize::from(candidate.pool_a_dex == "Meteora-DLMM")
            + usize::from(candidate.pool_b_dex == "Meteora-DLMM");
        (dlmm_legs, candidate.pool_a_dex, candidate.pool_b_dex)
    });
    let probe_limit = std::env::var("CUPROBE_MAX_CANDIDATES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(probe_order.len().min(64));
    let payer_raw =
        std::env::var("CUPROBE_PAYER").or_else(|_| std::env::var("SCAN_SIMULATION_PAYER"))?;
    if payer_raw.trim().is_empty() {
        return Err("CUPROBE_PAYER (public key only) is required".into());
    }

    let mut results = Vec::new();
    for (index, candidate) in probe_order.into_iter().take(probe_limit).enumerate() {
        eprintln!(
            "cu_probe: candidate {}/{} pool_a={} pool_b={}",
            index + 1,
            probe_limit,
            candidate.pool_a,
            candidate.pool_b
        );
        let outcome = probe_candidate_cu(
            &rpc_urls,
            candidate,
            &dex_router,
            &flash_source,
            payer_raw.trim(),
        );
        match outcome {
            Ok(report) => {
                eprintln!("cu_probe: candidate {} done", index + 1);
                results.push(report)
            }
            Err(error) => {
                eprintln!("cu_probe: candidate {} failed: {error}", index + 1);
                results.push(serde_json::json!({
                    "event": "cu_probe_candidate_error",
                    "pool_a": candidate.pool_a.to_string(),
                    "pool_b": candidate.pool_b.to_string(),
                    "loan_mint": candidate.loan_mint.to_string(),
                    "error": error.to_string(),
                }));
            }
        }
    }

    let best = results
        .iter()
        .filter_map(|report| {
            let profit = report["net_profit_raw"].as_i64()? as i128;
            Some((profit, report))
        })
        .max_by_key(|(profit, _)| *profit);
    let summary = serde_json::json!({
        "event": "cu_probe_summary",
        "cluster": cluster,
        "candidates_probed": results.len(),
        "results": results,
        "best": best.map(|(_, report)| report.clone()).unwrap_or(Value::Null),
        "transaction_submitted": false,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

/// Quote one live candidate, size its loan, build the flash-arb v1 message
/// from a public payer key, and simulate it. The simulation result is
/// reported verbatim: `units_consumed` even when the run fails (missing ATAs
/// and liquidity failures are expected and must not be hidden).
fn probe_candidate_cu(
    urls: &[String],
    candidate: &Candidate,
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    payer_raw: &str,
) -> Result<Value, Box<dyn Error>> {
    let base_keys = [
        candidate.pool_a,
        candidate.pool_b,
        candidate.flash_reserve,
        candidate.loan_mint,
        candidate.mid_mint,
        CLOCK_SYSVAR_ID,
    ];
    let bootstrap = fetch_snapshot_view(urls, &base_keys)?;
    bootstrap.coherent(0)?;

    let pair_a = dex.pool_mints(&candidate.pool_a, &bootstrap)?;
    let pair_b = dex.pool_mints(&candidate.pool_b, &bootstrap)?;
    if pair_a.other(&candidate.loan_mint) != Some(candidate.mid_mint)
        || pair_b.other(&candidate.mid_mint) != Some(candidate.loan_mint)
    {
        return Err("candidate pool mints do not form a closed two-pool cycle".into());
    }
    let direction_a = swap_for_input(pair_a, candidate.loan_mint)?;
    let direction_b = swap_for_input(pair_b, candidate.mid_mint)?;

    let initial_a = dex.discover_account_keys(&candidate.pool_a, &bootstrap, direction_a)?;
    let initial_b = dex.discover_account_keys(&candidate.pool_b, &bootstrap, direction_b)?;
    let initial_flash = flash.required_accounts(&candidate.flash_reserve, &bootstrap)?;
    let first_keys = merge_discovered_keys(&base_keys, &initial_a, &initial_b, &initial_flash);
    let discovery_view = fetch_snapshot_view(urls, &first_keys)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &discovery_view, &candidate.pool_b)?;

    let refined_a = dex.discover_account_keys(&candidate.pool_a, &discovery_view, direction_a)?;
    let refined_b = dex.discover_account_keys(&candidate.pool_b, &discovery_view, direction_b)?;
    let refined_flash = flash.required_accounts(&candidate.flash_reserve, &discovery_view)?;
    let final_keys = merge_discovered_keys(&first_keys, &refined_a, &refined_b, &refined_flash);
    let view = fetch_snapshot_view(urls, &final_keys)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_a)?;
    ensure_pool_unchanged(&bootstrap, &view, &candidate.pool_b)?;
    view.coherent(0)?;

    let loop_def = ArbLoop {
        flash_reserve: candidate.flash_reserve,
        loan_mint: candidate.loan_mint,
        pool_a: candidate.pool_a,
        pool_b: candidate.pool_b,
    };
    let reserve_snapshot = view
        .get(&candidate.flash_reserve)
        .ok_or("Kamino reserve missing from coherent snapshot")?;
    let reserve_state = flash.decode_reserve(reserve_snapshot)?;
    let reserve_available = reserve_state.available_liquidity();
    if reserve_state.status() != 0
        || reserve_state.is_emergency_mode()
        || reserve_state.config.fees.flash_loan_fee_sf == u64::MAX
    {
        return Err(
            "Kamino reserve is inactive, in emergency mode, or has flash loans disabled".into(),
        );
    }
    if reserve_available == 0 {
        return Err("Kamino reserve has no available liquidity".into());
    }
    let (costs, costs_complete) = external_costs(dex, &view, &loop_def, candidate.mid_mint)?;
    let sizing = optimize_loan_amount(
        &loop_def,
        flash,
        dex,
        &view,
        SizingBounds {
            min_loan_amount: 1,
            max_loan_amount: reserve_available,
        },
        128,
        &costs,
    )?;
    let plan = sizing.plan;

    let simulation = match simulate_flash_plan(urls, payer_raw, flash, dex, &view, &plan, &costs) {
        Ok(result) => result,
        Err(error) => serde_json::json!({
            "status": "failed",
            "reason": error.to_string(),
            "transaction_submitted": false,
        }),
    };

    Ok(serde_json::json!({
        "event": "cu_probe_candidate",
        "pool_a": candidate.pool_a.to_string(),
        "pool_a_dex": candidate.pool_a_dex,
        "pool_b": candidate.pool_b.to_string(),
        "pool_b_dex": candidate.pool_b_dex,
        "loan_mint": candidate.loan_mint.to_string(),
        "mid_mint": candidate.mid_mint.to_string(),
        "reserve_available": reserve_available.to_string(),
        "loan_amount": plan.loan_amount.to_string(),
        "total_repayment": plan.total_repayment.to_string(),
        "net_profit_raw": plan.net_profit_raw,
        "costs_complete": costs_complete,
        "status": classify_profit(plan.net_profit_raw, costs_complete),
        "simulation": simulation,
    }))
}

fn select_active_kamino_reserves(
    rpc_urls: &[String],
    reserves: &[LoanReserve],
    flash: &KaminoKlendAdapter,
) -> Result<HashMap<Pubkey, LoanReserve>, Box<dyn Error>> {
    let mut best: HashMap<Pubkey, (LoanReserve, u64)> = HashMap::new();
    let mut inactive = 0usize;
    let mut decode_failed = 0usize;
    let mut missing = 0usize;
    let mut batch_failed = 0usize;

    for chunk in reserves.chunks(80) {
        let keys = chunk.iter().map(|reserve| reserve.key).collect::<Vec<_>>();
        let view = match fetch_snapshot_view(rpc_urls, &keys) {
            Ok(view) => view,
            Err(error) => {
                batch_failed += chunk.len();
                eprintln!("Kamino reserve snapshot batch skipped: {error}");
                continue;
            }
        };

        for reserve in chunk {
            let Some(snapshot) = view.get(&reserve.key) else {
                missing += 1;
                continue;
            };
            let state = match flash.decode_reserve(snapshot) {
                Ok(state) => state,
                Err(_) => {
                    decode_failed += 1;
                    continue;
                }
            };
            let available = state.available_liquidity();
            let fee_sf = state.config.fees.flash_loan_fee_sf;
            if state.status() != 0
                || state.is_emergency_mode()
                || fee_sf == u64::MAX
                || available == 0
            {
                inactive += 1;
                continue;
            }

            let replace = best
                .get(&reserve.mint)
                .map(|(_, current_available)| available > *current_available)
                .unwrap_or(true);
            if replace {
                best.insert(reserve.mint, (reserve.clone(), available));
            }
        }
    }

    eprintln!(
        "Kamino on-chain filter: active_mints={}, inactive_or_disabled={}, decode_failed={}, missing={}, rpc_batch_failed={}",
        best.len(), inactive, decode_failed, missing, batch_failed
    );
    if best.is_empty() {
        return Err(format!(
            "no flash-loanable Kamino reserves found across {} inventory entries",
            reserves.len()
        )
        .into());
    }

    Ok(best
        .into_iter()
        .map(|(mint, (reserve, _))| (mint, reserve))
        .collect())
}
fn snapshot_batches(requested_keys: &[Pubkey]) -> Vec<Vec<Pubkey>> {
    let mut keys = requested_keys
        .iter()
        .copied()
        .filter(|key| *key != CLOCK_SYSVAR_ID)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return vec![vec![CLOCK_SYSVAR_ID]];
    }
    keys.chunks(99)
        .map(|chunk| {
            let mut batch = chunk.to_vec();
            batch.push(CLOCK_SYSVAR_ID);
            batch.sort_unstable();
            batch
        })
        .collect()
}

fn fetch_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
) -> Result<SnapshotView, Box<dyn Error>> {
    // Each getMultipleAccounts request is <=100 accounts (including Clock).
    // Requests are issued concurrently and accepted only if every response
    // reports the exact same context.slot. Different slots are retried, never
    // merged into a synthetic "coherent" view.
    let batches = snapshot_batches(requested_keys);
    let mut failures = Vec::new();
    for (provider_index, url) in urls.iter().enumerate() {
        for attempt in 0..3u32 {
            let responses = std::thread::scope(|scope| {
                let handles = batches
                    .iter()
                    .map(|batch| {
                        let batch = batch.clone();
                        let url = url.clone();
                        scope.spawn(move || {
                            let rpc = RpcClient::new_with_timeout_and_commitment(
                                url,
                                Duration::from_secs(12),
                                CommitmentConfig::confirmed(),
                            );
                            rpc.get_multiple_accounts_with_commitment(
                                &batch,
                                CommitmentConfig::confirmed(),
                            )
                            .map(|response| (batch, response))
                            .map_err(|error| error.to_string())
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .map_err(|_| "snapshot batch worker panicked".to_string())?
                    })
                    .collect::<Result<Vec<_>, String>>()
            });

            let responses = match responses {
                Ok(responses) => responses,
                Err(error) => {
                    failures.push(format!(
                        "provider #{} attempt {}: {error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    continue;
                }
            };
            let Some((_, first_response)) = responses.first() else {
                failures.push(format!(
                    "provider #{} returned no snapshot batches",
                    provider_index + 1
                ));
                continue;
            };
            let context_slot = first_response.context.slot;
            if responses
                .iter()
                .any(|(_, response)| response.context.slot != context_slot)
            {
                failures.push(format!(
                    "provider #{} attempt {} returned mixed context slots across {} account batches",
                    provider_index + 1,
                    attempt + 1,
                    responses.len()
                ));
                continue;
            }

            let mut clock_context: Option<ClockContext> = None;
            let mut entries = HashMap::new();
            let received_at_ns = now_unix_ns();
            let provider = ProviderId::new("scanner-http-snapshot");
            let mut invalid_batch = None;
            for (batch, response) in responses {
                if response.value.len() != batch.len() {
                    invalid_batch = Some("RPC returned an unexpected account count".to_string());
                    break;
                }
                let Some(clock_index) = batch.iter().position(|key| *key == CLOCK_SYSVAR_ID) else {
                    invalid_batch = Some("snapshot batch omitted the Clock sysvar key".to_string());
                    break;
                };
                let Some(clock_account) = response.value[clock_index].as_ref() else {
                    invalid_batch = Some("RPC omitted the Clock sysvar account".to_string());
                    break;
                };
                if clock_account.data.len() < 40 {
                    invalid_batch = Some("RPC returned a truncated Clock sysvar".to_string());
                    break;
                }
                let epoch = u64::from_le_bytes(clock_account.data[16..24].try_into()?);
                let unix_timestamp = i64::from_le_bytes(clock_account.data[32..40].try_into()?);
                let current_clock = ClockContext {
                    slot: Slot(context_slot),
                    epoch,
                    unix_timestamp,
                };
                if clock_context.is_some_and(|clock| clock != current_clock) {
                    invalid_batch =
                        Some("Clock sysvar differed between same-slot account batches".to_string());
                    break;
                }
                clock_context = Some(current_clock);

                for (key, account) in batch.into_iter().zip(response.value) {
                    if let Some(account) = account {
                        entries.insert(
                            key,
                            AccountSnapshot {
                                pubkey: key,
                                owner: account.owner,
                                data: account.data.into(),
                                slot: Slot(context_slot),
                                write_version: WriteVersion(0),
                                provider: provider.clone(),
                                received_at_ns,
                            },
                        );
                    }
                }
            }
            if let Some(error) = invalid_batch {
                failures.push(format!(
                    "provider #{} attempt {}: {error}",
                    provider_index + 1,
                    attempt + 1
                ));
                continue;
            }
            let Some(clock) = clock_context else {
                failures.push(format!(
                    "provider #{} did not yield a Clock context",
                    provider_index + 1
                ));
                continue;
            };
            return Ok(SnapshotView::new(clock, entries));
        }
    }
    Err(format!(
        "coherent same-slot route snapshot failed: {}",
        failures.join(" | ")
    )
    .into())
}

fn merge_discovered_keys(
    base: &[Pubkey],
    a: &DiscoveredKeys,
    b: &DiscoveredKeys,
    flash: &[Pubkey],
) -> Vec<Pubkey> {
    let mut keys = base.to_vec();
    keys.extend(a.required.iter().chain(a.optional.iter()).copied());
    keys.extend(b.required.iter().chain(b.optional.iter()).copied());
    keys.extend(flash.iter().copied());
    keys.push(CLOCK_SYSVAR_ID);
    keys.sort_unstable();
    keys.dedup();
    keys
}

fn ensure_pool_unchanged(
    before: &SnapshotView,
    after: &SnapshotView,
    pool: &Pubkey,
) -> Result<(), Box<dyn Error>> {
    let before_digest = before.get(pool).map(AccountSnapshot::data_digest);
    let after_digest = after.get(pool).map(AccountSnapshot::data_digest);
    if before_digest.is_none() || before_digest != after_digest {
        return Err(format!("pool {pool} changed while discovering its quote account set; retry on the next WebSocket update").into());
    }
    Ok(())
}

fn swap_for_input(
    pair: arb_types::TokenPair,
    input_mint: Pubkey,
) -> Result<SwapForY, Box<dyn Error>> {
    if pair.x == input_mint {
        Ok(SwapForY::X_TO_Y)
    } else if pair.y == input_mint {
        Ok(SwapForY::Y_TO_X)
    } else {
        Err(format!(
            "input mint {input_mint} is not in pool ({}, {})",
            pair.x, pair.y
        )
        .into())
    }
}

fn external_costs(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    mid_mint: Pubkey,
) -> Result<(ExternalCosts, bool), Box<dyn Error>> {
    const WSOL: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");
    let (base_fee_lamports, base_configured) =
        configured_lamports("SCAN_BASE_FEE_LAMPORTS", 5_000)?;
    let (priority_fee_lamports, priority_configured) =
        configured_lamports("SCAN_PRIORITY_FEE_LAMPORTS", 0)?;
    let (tip_lamports, tip_configured) = configured_lamports("SCAN_JITO_TIP_LAMPORTS", 0)?;

    let raw_per_lamport = if loop_def.loan_mint == WSOL {
        Some((1, 1))
    } else if mid_mint == WSOL {
        let dir_a =
            derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None).ok();
        let dir_b = derive_leg_direction(
            dex,
            &loop_def.pool_b,
            view,
            &mid_mint,
            Some(&loop_def.loan_mint),
        )
        .ok();
        match (dir_a, dir_b) {
            (Some(a), Some(b)) => {
                let rate_a = dex
                    .depth_profile(&loop_def.pool_a, view, a.swap_for_y)
                    .and_then(|d| d.rate());
                let rate_b = dex
                    .depth_profile(&loop_def.pool_b, view, b.swap_for_y)
                    .and_then(|d| d.rate());
                match (rate_a, rate_b) {
                    (Some((a_num, a_den)), Some(b_rate)) if a_num > 0 && a_den > 0 => {
                        let inverse_a = (a_den, a_num);
                        let conservative = if fraction_greater(inverse_a, b_rate) {
                            inverse_a
                        } else {
                            b_rate
                        };
                        reduce_fraction(conservative.0, conservative.1)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    } else {
        None
    };

    let costs = ExternalCosts {
        network_fee_lamports: base_fee_lamports,
        priority_fee_lamports,
        tip_lamports,
        raw_per_lamport,
    };
    let conversion_complete = costs.total_lamports()? == 0 || costs.raw_per_lamport.is_some();
    let costs_complete =
        base_configured && priority_configured && tip_configured && conversion_complete;
    Ok((costs, costs_complete))
}

fn configured_lamports(name: &str, default: u64) -> Result<(u64, bool), Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) => Ok((value.parse::<u64>()?, true)),
        Err(std::env::VarError::NotPresent) => Ok((default, false)),
        Err(error) => Err(error.into()),
    }
}

fn classify_profit(profit_raw: i128, costs_complete: bool) -> &'static str {
    if profit_raw <= 0 {
        "no_positive_size_after_modeled_costs"
    } else if costs_complete {
        "positive_candidate_requires_simulation"
    } else {
        "positive_estimate_costs_incomplete"
    }
}

fn fraction_greater(a: (u128, u128), b: (u128, u128)) -> bool {
    if a.1 == 0 || b.1 == 0 {
        return false;
    }
    match (a.0.checked_mul(b.1), b.0.checked_mul(a.1)) {
        (Some(left), Some(right)) => left > right,
        _ => false,
    }
}

fn reduce_fraction(num: u128, den: u128) -> Option<(u64, u64)> {
    if num == 0 || den == 0 {
        return None;
    }
    let divisor = gcd_u128(num, den);
    Some((
        u64::try_from(num / divisor).ok()?,
        u64::try_from(den / divisor).ok()?,
    ))
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}
fn build_candidates(pools: &[Pool], reserves: &HashMap<Pubkey, LoanReserve>) -> Vec<Candidate> {
    let mut groups: HashMap<(Pubkey, Pubkey), Vec<&Pool>> = HashMap::new();
    let mut seen_pool_keys = HashSet::new();
    for pool in pools {
        if !seen_pool_keys.insert(pool.key) || pool.mint_x == pool.mint_y {
            continue;
        }
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        groups.entry(pair).or_default().push(pool);
    }

    let mut ordered_groups: Vec<_> = groups.into_iter().collect();
    ordered_groups.sort_by_key(|(pair, _)| *pair);

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for ((mint_x, mint_y), mut group) in ordered_groups {
        if group.len() < 2 {
            continue;
        }
        group.sort_by_key(|pool| (pool.dex, pool.key));

        for cross_dex_only in [true, false] {
            for i in 0..group.len() {
                for j in (i + 1)..group.len() {
                    let a = group[i];
                    let b = group[j];
                    if (a.dex != b.dex) != cross_dex_only {
                        continue;
                    }

                    if let Some(reserve) = reserves.get(&mint_x) {
                        push_candidate(&mut out, &mut seen, reserve, mint_x, mint_y, a, b);
                        push_candidate(&mut out, &mut seen, reserve, mint_x, mint_y, b, a);
                    }
                    if let Some(reserve) = reserves.get(&mint_y) {
                        push_candidate(&mut out, &mut seen, reserve, mint_y, mint_x, a, b);
                        push_candidate(&mut out, &mut seen, reserve, mint_y, mint_x, b, a);
                    }
                }
            }
        }
    }
    out
}

fn push_candidate(
    out: &mut Vec<Candidate>,
    seen: &mut HashSet<(Pubkey, Pubkey, Pubkey)>,
    reserve: &LoanReserve,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    pool_a: &Pool,
    pool_b: &Pool,
) {
    if !seen.insert((loan_mint, pool_a.key, pool_b.key)) {
        return;
    }
    out.push(Candidate {
        flash_reserve: reserve.key,
        loan_mint,
        mid_mint,
        pool_a: pool_a.key,
        pool_a_dex: pool_a.dex,
        pool_b: pool_b.key,
        pool_b_dex: pool_b.dex,
    });
}

fn count_multi_pool_pairs(pools: &[Pool]) -> usize {
    let mut counts: HashMap<(Pubkey, Pubkey), usize> = HashMap::new();
    for pool in pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        *counts.entry(pair).or_default() += 1;
    }
    counts.values().filter(|count| **count > 1).count()
}

fn discover_devnet_inventory(
    rpc_urls: &[String],
    dlmm: &MeteoraDlmmAdapter,
    clmm: &RaydiumClmmAdapter,
    cpmm: &RaydiumCpmmAdapter,
    flash: &KaminoKlendAdapter,
) -> Result<(Vec<Pool>, Vec<LoanReserve>), Box<dyn Error>> {
    // Devnet Meteora's indexed Data API can contain stale mainnet rows. Use
    // filtered on-chain program scans and validate owner + discriminator.
    let dlmm_rows = fetch_program_accounts(
        rpc_urls,
        MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
        &LB_PAIR_DISC,
        8 + std::mem::size_of::<LbPair>(),
        "Meteora DLMM LbPair",
    )?;
    let clmm_rows = fetch_program_accounts(
        rpc_urls,
        RaydiumClmmAdapter::DEVNET_PROGRAM_ID,
        &CLMM_POOL_DISC,
        CLMM_POOL_STATE_LEN,
        "Raydium devnet CLMM PoolState",
    )?;
    let cpmm_rows = fetch_program_accounts(
        rpc_urls,
        RaydiumCpmmAdapter::DEVNET_PROGRAM_ID,
        &CPMM_POOL_DISC,
        CPMM_POOL_STATE_LEN,
        "Raydium devnet CPMM PoolState",
    )?;
    let reserve_rows = fetch_program_accounts(
        rpc_urls,
        KaminoKlendAdapter::devnet_program_id(),
        Reserve::SPL_DISCRIMINATOR_SLICE,
        8 + std::mem::size_of::<Reserve>(),
        "Kamino devnet Reserve",
    )?;

    let provider = ProviderId::new("devnet-program-account-discovery");
    let mut pools = Vec::new();
    let mut empty_clmm = 0usize;
    for (key, account) in dlmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = dlmm.decode_lb_pair(&snapshot) {
            if state.token_x_mint != state.token_y_mint {
                pools.push(Pool {
                    key,
                    mint_x: state.token_x_mint,
                    mint_y: state.token_y_mint,
                    dex: "Meteora-DLMM",
                    vault_x: state.reserve_x,
                    vault_y: state.reserve_y,
                    rank: 0,
                });
            }
        }
    }
    for (key, account) in clmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = clmm.decode_pool(&snapshot) {
            if state.token_mint_0 != state.token_mint_1 {
                if state.liquidity == 0 {
                    empty_clmm += 1;
                    continue;
                }
                pools.push(Pool {
                    key,
                    mint_x: state.token_mint_0,
                    mint_y: state.token_mint_1,
                    dex: "Raydium-CLMM",
                    vault_x: state.token_vault_0,
                    vault_y: state.token_vault_1,
                    rank: state.liquidity,
                });
            }
        }
    }
    for (key, account) in cpmm_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = cpmm.decode_pool(&snapshot) {
            if state.token_0_mint != state.token_1_mint {
                pools.push(Pool {
                    key,
                    mint_x: state.token_0_mint,
                    mint_y: state.token_1_mint,
                    dex: "Raydium-CPMM",
                    vault_x: state.token_0_vault,
                    vault_y: state.token_1_vault,
                    rank: 0,
                });
            }
        }
    }

    let mut reserves = Vec::new();
    for (key, account) in reserve_rows {
        let snapshot = discovery_snapshot(key, account, &provider);
        if let Ok(state) = flash.decode_reserve(&snapshot) {
            reserves.push(LoanReserve {
                key,
                mint: state.liquidity.mint_pubkey,
            });
        }
    }
    // Empty vaults poison route candidates: every exact-quote evaluation
    // spent on a dead pool is budget lost for a live one. Only pools that
    // share a mint pair with another pool can form a route, so vault
    // balances are fetched just for those (CLMM pools were already filtered
    // by on-chain `liquidity`, which implies funded vaults).
    let before = pools.len();
    let (pools, dropped_dead) = filter_pools_without_vault_liquidity(pools, rpc_urls)?;
    eprintln!(
        "Devnet on-chain inventory: DLMM={}, CLMM={}, CPMM={}, Kamino reserves={} | liquidity filter: empty CLMM={}, dead DLMM/CPMM dropped={} of {}",
        pools.iter().filter(|p| p.dex == "Meteora-DLMM").count(),
        pools.iter().filter(|p| p.dex == "Raydium-CLMM").count(),
        pools.iter().filter(|p| p.dex == "Raydium-CPMM").count(),
        reserves.len(),
        empty_clmm,
        dropped_dead,
        before
    );
    if pools.is_empty() {
        return Err("Devnet on-chain discovery found no supported Meteora/Raydium pools".into());
    }
    if reserves.is_empty() {
        return Err("Devnet on-chain discovery found no Kamino reserve accounts".into());
    }
    Ok((pools, reserves))
}

fn fetch_program_accounts(
    rpc_urls: &[String],
    program_id: Pubkey,
    discriminator: &[u8],
    data_size: usize,
    label: &str,
) -> Result<Vec<(Pubkey, solana_sdk::account::Account)>, Box<dyn Error>> {
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, discriminator)),
            RpcFilterType::DataSize(data_size as u64),
        ]),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            data_slice: None,
            commitment: Some(CommitmentConfig::confirmed()),
            min_context_slot: None,
        },
        with_context: Some(false),
        sort_results: None,
    };
    let mut failures = Vec::new();
    for (provider_index, url) in rpc_urls.iter().enumerate() {
        let rpc = RpcClient::new_with_timeout_and_commitment(
            url.clone(),
            Duration::from_secs(30),
            CommitmentConfig::confirmed(),
        );
        for attempt in 0..4u32 {
            match rpc.get_program_accounts_with_config(&program_id, config.clone()) {
                Ok(accounts) => {
                    eprintln!(
                        "{label}: provider #{} returned {} filtered accounts",
                        provider_index + 1,
                        accounts.len()
                    );
                    return Ok(accounts);
                }
                Err(error) => {
                    let safe_error = error.to_string().replace(url, "<redacted-rpc-endpoint>");
                    failures.push(format!(
                        "provider #{} attempt {}: {safe_error}",
                        provider_index + 1,
                        attempt + 1
                    ));
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_millis(750 * u64::from(attempt + 1)));
                    }
                }
            }
        }
    }
    Err(format!(
        "{label} failed across configured RPC providers: {}",
        failures.join(" | ")
    )
    .into())
}

/// Fetch SPL token account amounts (8 bytes at offset 64) in batches of 100.
/// A missing or unparsable account is treated as a zero balance.
fn fetch_token_account_amounts(
    rpc_urls: &[String],
    keys: &[Pubkey],
) -> Result<HashMap<Pubkey, u64>, Box<dyn Error>> {
    const BATCH: usize = 100;
    let mut amounts = HashMap::with_capacity(keys.len());
    for batch in keys.chunks(BATCH) {
        let mut failures = Vec::new();
        for url in rpc_urls {
            let rpc = RpcClient::new_with_timeout_and_commitment(
                url.clone(),
                Duration::from_secs(30),
                CommitmentConfig::confirmed(),
            );
            let mut attempt = 0;
            loop {
                match rpc
                    .get_multiple_accounts_with_commitment(batch, CommitmentConfig::confirmed())
                {
                    Ok(response) => {
                        for (key, account) in batch.iter().zip(response.value.iter()) {
                            let amount = account
                                .as_ref()
                                .and_then(|acc| {
                                    let data = &acc.data;
                                    if data.len() >= 72 {
                                        Some(u64::from_le_bytes(data[64..72].try_into().unwrap()))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            amounts.insert(*key, amount);
                        }
                        break;
                    }
                    Err(err) => {
                        attempt += 1;
                        if attempt >= 3 {
                            failures.push(format!("{url}: {err}"));
                            break;
                        }
                    }
                }
            }
            if failures.is_empty() {
                break;
            }
        }
        if !failures.is_empty() {
            return Err(format!(
                "token account amount fetch failed across providers: {}",
                failures.join(" | ")
            )
            .into());
        }
    }
    Ok(amounts)
}

/// Drop pools whose reserve/vault token accounts are empty. Only pools that
/// share a normalized mint pair with at least one other pool can form a
/// candidate route, so vault balances are fetched only for those. Pools with
/// unknown vaults (`Pubkey::default()`, inventory-file entries) are kept but
/// counted. Returns the surviving pools and the number dropped.
fn filter_pools_without_vault_liquidity(
    pools: Vec<Pool>,
    rpc_urls: &[String],
) -> Result<(Vec<Pool>, usize), Box<dyn Error>> {
    let mut pair_counts: HashMap<(Pubkey, Pubkey), usize> = HashMap::new();
    for pool in &pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        *pair_counts.entry(pair).or_default() += 1;
    }

    let mut vault_keys: Vec<Pubkey> = Vec::new();
    let mut checked = Vec::with_capacity(pools.len());
    for pool in &pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        let routable = pair_counts.get(&pair).copied().unwrap_or(0) > 1;
        let known = pool.vault_x != Pubkey::default() && pool.vault_y != Pubkey::default();
        if routable && known {
            vault_keys.push(pool.vault_x);
            vault_keys.push(pool.vault_y);
            checked.push(true);
        } else {
            checked.push(false);
        }
    }

    let amounts = fetch_token_account_amounts(rpc_urls, &vault_keys)?;
    let mut kept = Vec::with_capacity(pools.len());
    let mut dropped = 0usize;
    for (mut pool, needs_check) in pools.into_iter().zip(checked) {
        if needs_check {
            let amount = |vault: Pubkey| amounts.get(&vault).copied().unwrap_or(0u64);
            let (x, y) = (amount(pool.vault_x), amount(pool.vault_y));
            if x > 0 && y > 0 {
                pool.rank = u128::from(x) + u128::from(y);
                kept.push(pool);
            } else {
                dropped += 1;
            }
        } else {
            kept.push(pool);
        }
    }
    Ok((kept, dropped))
}

/// Keep at most `limit` pools per DEX family, prioritized by measured
/// liquidity rank (unknown ranks sort last, tie-broken by pool key for a
/// deterministic walk). Returns the number of pools dropped.
fn keep_most_liquid_per_dex(pools: Vec<Pool>, limit: usize) -> (Vec<Pool>, usize) {
    let mut ordered = pools;
    ordered.sort_by(|a, b| {
        a.dex
            .cmp(b.dex)
            .then(b.rank.cmp(&a.rank))
            .then(a.key.cmp(&b.key))
    });
    let mut kept = Vec::with_capacity(ordered.len());
    let mut per_dex: HashMap<&'static str, usize> = HashMap::new();
    let mut dropped = 0usize;
    for pool in ordered {
        let count = per_dex.entry(pool.dex).or_default();
        if *count < limit {
            *count += 1;
            kept.push(pool);
        } else {
            dropped += 1;
        }
    }
    kept.sort_by_key(|pool| (pool.dex, pool.key));
    (kept, dropped)
}

fn monitored_pools_per_dex() -> usize {
    std::env::var("SCAN_MAX_POOLS_PER_DEX")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 500)
}

fn discovery_snapshot(
    pubkey: Pubkey,
    account: solana_sdk::account::Account,
    provider: &ProviderId,
) -> AccountSnapshot {
    AccountSnapshot {
        pubkey,
        owner: account.owner,
        data: Arc::from(account.data.into_boxed_slice()),
        slot: Slot(0),
        write_version: WriteVersion(0),
        provider: provider.clone(),
        received_at_ns: now_unix_ns(),
    }
}

fn load_inventory() -> Result<(Vec<Pool>, Vec<LoanReserve>), Box<dyn Error>> {
    let path = std::env::var("SCAN_INVENTORY_FILE")
        .map_err(|_| "run apps/bot/scripts/scan_multi.ps1 to generate the inventory file")?;
    let raw = std::fs::read_to_string(path)?;
    let root: Value = serde_json::from_str(&raw)?;
    let pool_rows = root["pools"]
        .as_array()
        .ok_or("inventory file has no pools array")?;
    let mut pools = Vec::new();

    for row in pool_rows {
        let (Some(key), Some(mint_x), Some(mint_y)) = (
            row["key"].as_str(),
            row["mint_x"].as_str(),
            row["mint_y"].as_str(),
        ) else {
            continue;
        };
        let dex_hint = row["dex"].as_str().unwrap_or_default();
        let dex = if dex_hint == "Meteora-DLMM" {
            "Meteora-DLMM"
        } else {
            let program_id = parse_pubkey(&row["program_id"])?;
            if program_id == RaydiumClmmAdapter::DEFAULT_PROGRAM_ID {
                "Raydium-CLMM"
            } else if program_id == RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID {
                "Raydium-CPMM"
            } else if program_id == DammV2Adapter::DEFAULT_PROGRAM_ID {
                "DAMM-V2"
            } else {
                continue;
            }
        };
        let mint_x = Pubkey::from_str(mint_x)?;
        let mint_y = Pubkey::from_str(mint_y)?;
        if mint_x == mint_y {
            continue;
        }
        pools.push(Pool {
            key: Pubkey::from_str(key)?,
            mint_x,
            mint_y,
            dex,
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank: 0,
        });
    }

    let reserve_rows = root["reserves"]
        .as_array()
        .ok_or("inventory file has no reserves array")?;
    let mut reserves = Vec::new();
    for row in reserve_rows {
        let (Some(key), Some(mint)) = (row["key"].as_str(), row["mint"].as_str()) else {
            continue;
        };
        reserves.push(LoanReserve {
            key: Pubkey::from_str(key)?,
            mint: Pubkey::from_str(mint)?,
        });
    }

    if pools.is_empty() {
        return Err("inventory file contained no supported DLMM/DAMM/CLMM/CPMM pools".into());
    }
    if reserves.is_empty() {
        return Err("inventory file contained no Kamino reserve entries".into());
    }
    Ok((pools, reserves))
}

fn parse_pubkey(value: &Value) -> Result<Pubkey, Box<dyn Error>> {
    let raw = value
        .as_str()
        .ok_or("missing public key in inventory file")?;
    Ok(Pubkey::from_str(raw)?)
}
fn mark_routes_dirty<I>(
    routes: I,
    dirty_routes: &mut HashSet<usize>,
    dirty_since: &mut HashMap<usize, Instant>,
    now: Instant,
) -> (usize, usize)
where
    I: IntoIterator<Item = usize>,
{
    let mut newly_dirty = 0;
    let mut coalesced = 0;
    for route in routes {
        if dirty_routes.insert(route) {
            dirty_since.insert(route, now);
            newly_dirty += 1;
        } else {
            coalesced += 1;
        }
    }
    (newly_dirty, coalesced)
}

fn latency_percentile_us(samples: &[u64], percentile: usize) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let index = (sorted.len() - 1) * percentile.min(100) / 100;
    sorted.get(index).copied()
}

fn websocket_to_http(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("wss://") {
        Some(format!("https://{rest}"))
    } else {
        url.strip_prefix("ws://")
            .map(|rest| format!("http://{rest}"))
    }
}
fn env_urls_or_default(primary: &str, fallbacks: &[&str], default: &str) -> Vec<String> {
    let mut urls = env_urls(primary, fallbacks).unwrap_or_default();
    if urls.is_empty() {
        urls.push(default.to_string());
    }
    urls
}

fn env_urls(primary: &str, fallbacks: &[&str]) -> Result<Vec<String>, Box<dyn Error>> {
    let mut urls = Vec::new();
    if let Ok(value) = std::env::var(primary) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            urls.push(value);
        }
    }
    for key in fallbacks {
        if let Ok(value) = std::env::var(key) {
            for url in value.split([',', ';']) {
                let url = url.trim();
                if !url.is_empty() && !urls.iter().any(|existing| existing == url) {
                    urls.push(url.to_string());
                }
            }
        }
    }
    if urls.is_empty() {
        return Err(format!("no endpoint configured in {primary} or fallback variables").into());
    }
    Ok(urls)
}

fn load_dotenv() -> Result<(), Box<dyn Error>> {
    let raw = match std::fs::read_to_string(".env") {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || std::env::var_os(key).is_some() {
            continue;
        }
        let value = raw_value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value[1..value.len() - 1].to_string()
        } else {
            value
                .split_once(" #")
                .map(|(value, _)| value.trim_end().to_string())
                .unwrap_or_else(|| value.to_string())
        };
        std::env::set_var(key, value);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(key: Pubkey, mint_x: Pubkey, mint_y: Pubkey, dex: &'static str) -> Pool {
        Pool {
            key,
            mint_x,
            mint_y,
            dex,
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank: 0,
        }
    }

    #[test]
    fn websocket_burst_coalesces_updates_and_re_evaluates_every_affected_route() {
        const ROUTES: usize = 128;
        const UPDATES_PER_ROUTE: usize = 500;
        const WAVES: usize = 20;

        let mut dirty_routes = HashSet::new();
        let mut dirty_since = HashMap::new();
        let mut newly_dirty = 0usize;
        let mut coalesced = 0usize;
        let mut reevaluations = 0usize;

        for _ in 0..WAVES {
            for _ in 0..UPDATES_PER_ROUTE {
                let (marked, merged) = mark_routes_dirty(
                    0..ROUTES,
                    &mut dirty_routes,
                    &mut dirty_since,
                    Instant::now(),
                );
                newly_dirty += marked;
                coalesced += merged;
            }

            let batch: Vec<usize> = dirty_routes.drain().collect();
            reevaluations += batch.len();
            for route in batch {
                assert!(dirty_since.remove(&route).is_some());
            }
        }

        assert_eq!(newly_dirty, ROUTES * WAVES);
        assert_eq!(coalesced, ROUTES * WAVES * (UPDATES_PER_ROUTE - 1));
        assert_eq!(reevaluations, ROUTES * WAVES);
        assert!(dirty_routes.is_empty());
        assert!(dirty_since.is_empty());
    }

    #[test]
    fn positive_profit_requires_complete_cost_inputs_and_simulation() {
        assert_eq!(
            classify_profit(1, false),
            "positive_estimate_costs_incomplete"
        );
        assert_eq!(
            classify_profit(1, true),
            "positive_candidate_requires_simulation"
        );
        assert_eq!(
            classify_profit(0, true),
            "no_positive_size_after_modeled_costs"
        );
        assert_eq!(
            classify_profit(-1, false),
            "no_positive_size_after_modeled_costs"
        );
    }

    #[test]
    fn snapshot_batches_support_more_than_100_accounts_without_mixing_slots() {
        let keys = (0..199).map(|_| Pubkey::new_unique()).collect::<Vec<_>>();
        let batches = snapshot_batches(&keys);
        assert_eq!(batches.len(), 3);
        assert!(batches.iter().all(|batch| batch.len() <= 100));
        assert!(batches.iter().all(|batch| batch.contains(&CLOCK_SYSVAR_ID)));
        let quoted = batches
            .iter()
            .flat_map(|batch| batch.iter().copied())
            .filter(|key| *key != CLOCK_SYSVAR_ID)
            .collect::<HashSet<_>>();
        assert_eq!(quoted.len(), keys.len());
    }

    #[test]
    fn websocket_urls_derive_the_http_rpc_transport() {
        assert_eq!(
            websocket_to_http("wss://rpc.example/path?key=secret"),
            Some("https://rpc.example/path?key=secret".to_string())
        );
        assert_eq!(
            websocket_to_http("ws://localhost:8899"),
            Some("http://localhost:8899".to_string())
        );
        assert_eq!(websocket_to_http("https://rpc.example"), None);
    }

    #[test]
    fn cross_dex_routes_are_prioritized_but_same_dex_routes_remain() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let dlmm_a = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
        let dlmm_b = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
        let clmm = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM");
        let reserve = LoanReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let reserves = HashMap::from([(mint_x, reserve)]);
        let routes = build_candidates(&[dlmm_a, dlmm_b, clmm], &reserves);

        assert!(!routes.is_empty());
        assert_ne!(routes[0].pool_a_dex, routes[0].pool_b_dex);
        assert!(routes
            .iter()
            .any(|route| route.pool_a_dex == route.pool_b_dex));
    }

    #[test]
    fn builds_both_directions_for_cross_dex_pair() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let dlmm = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
        let clmm = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM");
        let reserve_x = LoanReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let reserve_y = LoanReserve {
            key: Pubkey::new_unique(),
            mint: mint_y,
        };
        let reserves = HashMap::from([(mint_x, reserve_x), (mint_y, reserve_y)]);
        let routes = build_candidates(&[dlmm.clone(), clmm.clone()], &reserves);

        assert_eq!(routes.len(), 4);
        assert!(routes
            .iter()
            .any(|r| r.loan_mint == mint_x && r.pool_a == dlmm.key && r.pool_b == clmm.key));
        assert!(routes
            .iter()
            .any(|r| r.loan_mint == mint_x && r.pool_a == clmm.key && r.pool_b == dlmm.key));
        assert!(routes
            .iter()
            .any(|r| r.loan_mint == mint_y && r.pool_a == dlmm.key && r.pool_b == clmm.key));
        assert!(routes
            .iter()
            .any(|r| r.loan_mint == mint_y && r.pool_a == clmm.key && r.pool_b == dlmm.key));
    }

    #[test]
    fn ignores_duplicate_rows_for_the_same_pool() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let only = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CPMM");
        let reserve = LoanReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let reserves = HashMap::from([(mint_x, reserve)]);
        assert!(build_candidates(&[only.clone(), only], &reserves).is_empty());
    }

    #[test]
    fn ignores_single_pool_pairs_and_same_pool_routes() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let only = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CPMM");
        let reserve = LoanReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let reserves = HashMap::from([(mint_x, reserve)]);
        assert!(build_candidates(&[only], &reserves).is_empty());
    }

    #[test]
    fn websocket_bursts_coalesce_repeated_route_marks_without_losing_routes() {
        let now = Instant::now();
        let mut dirty_routes = HashSet::new();
        let mut dirty_since = HashMap::new();
        let route_count = 1_000usize;
        let event_count = 100_000usize;
        let mut marked = 0usize;
        let mut coalesced = 0usize;

        for event in 0..event_count {
            let route = event % route_count;
            let (newly_marked, coalesced_marks) =
                mark_routes_dirty([route], &mut dirty_routes, &mut dirty_since, now);
            marked += newly_marked;
            coalesced += coalesced_marks;
        }

        assert_eq!(marked, route_count);
        assert_eq!(coalesced, event_count - route_count);
        assert_eq!(dirty_routes.len(), route_count);
        assert_eq!(dirty_since.len(), route_count);
        assert!((0..route_count).all(|route| dirty_routes.contains(&route)));
    }

    #[test]
    fn reevaluation_latency_percentiles_are_reportable() {
        let samples = [900, 100, 500, 300, 700];
        assert_eq!(latency_percentile_us(&samples, 0), Some(100));
        assert_eq!(latency_percentile_us(&samples, 50), Some(500));
        assert_eq!(latency_percentile_us(&samples, 95), Some(700));
        assert_eq!(latency_percentile_us(&samples, 100), Some(900));
        assert_eq!(latency_percentile_us(&[], 50), None);
    }
}
