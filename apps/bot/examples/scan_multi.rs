#![recursion_limit = "256"]
//! Multi-DEX pool discovery and live WebSocket monitor.
//!
//! Bootstrap discovery uses official Meteora, Raydium, and Kamino inventory
//! APIs, followed by on-chain account decoding/owner validation. WebSocket
//! account updates dirty only affected routes; exact quotes are refreshed from
//! a coherent single-context HTTP snapshot. This tool never submits transactions.

use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::{DexAdapter, DiscoveredKeys, FlashLoanSource, MultiDexRouter};
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_strategy::{
    derive_leg_direction,
    optimizer::{optimize_loan_amount, SizingBounds},
    ArbLoop, ExternalCosts,
};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY,
    WriteVersion,
};
use serde_json::Value;
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::{commitment_config::CommitmentConfig, sysvar::clock::ID as CLOCK_SYSVAR_ID};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_POOLS_PER_PAIR: usize = 16;
const MAX_CANDIDATE_ROUTES: usize = 512;
const MAX_WS_ACCOUNT_SUBSCRIPTIONS: usize = 400;
const MAX_REPORT_ROUTES: usize = 200;

#[derive(Debug, Clone)]
struct Pool {
    key: Pubkey,
    mint_x: Pubkey,
    mint_y: Pubkey,
    dex: &'static str,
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

fn main() {
    if let Err(err) = run() {
        eprintln!("multi-DEX scanner failed: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let ws_urls = env_urls(
        "WS_URL",
        &[
            "WS_FALLBACK_URLS",
            "HELIUS_WS_URL_1",
            "HELIUS_WS_URL_2",
            "ALCHEMY_WS_URL",
        ],
    )?;
    let mut rpc_urls = env_urls(
        "RPC_HTTP_URL",
        &["RPC_HTTP_FALLBACK_URLS", "SOLANA_RPC_FALLBACK_URLS"],
    )?;
    for ws_url in &ws_urls {
        if let Some(http_url) = websocket_to_http(ws_url) {
            if !rpc_urls.contains(&http_url) {
                rpc_urls.push(http_url);
            }
        }
    }

    let dlmm = MeteoraDlmmAdapter::mainnet(0)?;
    let clmm = RaydiumClmmAdapter::mainnet(0)?;
    let cpmm = RaydiumCpmmAdapter::mainnet(0)?;

    let (mut pools, reserves) = load_inventory()?;
    pools.sort_by_key(|pool| (pool.dex, pool.key));
    pools.dedup_by_key(|pool| pool.key);

    let dlmm_count = pools.iter().filter(|p| p.dex == "Meteora-DLMM").count();
    let clmm_count = pools.iter().filter(|p| p.dex == "Raydium-CLMM").count();
    let cpmm_count = pools.iter().filter(|p| p.dex == "Raydium-CPMM").count();
    eprintln!("Inventory file: DLMM={dlmm_count}, CLMM={clmm_count}, CPMM={cpmm_count}");

    let flash_source = KaminoKlendAdapter::mainnet(0);
    let best_reserve = select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    eprintln!(
        "{} flash-loanable Kamino reserve mints discovered",
        best_reserve.len()
    );

    let candidates = build_candidates(&pools, &best_reserve);
    eprintln!(
        "built {} two-pool routes across all three DEX families",
        candidates.len()
    );

    let adapters: Vec<Arc<dyn DexAdapter>> = vec![
        Arc::new(dlmm.clone()),
        Arc::new(clmm.clone()),
        Arc::new(cpmm.clone()),
    ];
    let dex_router = MultiDexRouter::new(adapters)?;
    let exact_limit = std::env::var("SCAN_MAX_EXACT_ROUTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(24)
        .clamp(1, 100);

    // Quote each selected route once to discover its complete account closure.
    // The same closure is subscribed below; WebSocket events are triggers only.
    let mut exact_evaluations = Vec::new();
    let mut route_monitor_accounts: Vec<HashSet<Pubkey>> = Vec::new();
    for candidate in candidates.iter().take(exact_limit) {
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

    // Index every subscribed quote dependency back to the routes it can dirty.
    let mut account_routes: HashMap<Pubkey, Vec<usize>> = HashMap::new();
    let mut ws_account_keys = Vec::new();
    let mut subscribed_keys = HashSet::new();
    let mut route_monitor_complete = vec![true; route_monitor_accounts.len()];
    for (route_index, keys) in route_monitor_accounts.iter().enumerate() {
        for key in keys {
            if !subscribed_keys.contains(key) {
                if ws_account_keys.len() >= MAX_WS_ACCOUNT_SUBSCRIPTIONS {
                    route_monitor_complete[route_index] = false;
                    continue;
                }
                subscribed_keys.insert(*key);
                ws_account_keys.push(*key);
            }
            let routes = account_routes.entry(*key).or_default();
            if !routes.contains(&route_index) {
                routes.push(route_index);
            }
        }
    }

    let mut feed = SolanaWebSocketProvider::connect(ws_urls).map_err(|_| {
        std::io::Error::other("could not connect to configured WebSocket endpoints")
    })?;
    feed.subscribe(&ws_account_keys)?;
    eprintln!(
        "WebSocket subscriptions ready for {} quote dependency accounts (cap={MAX_WS_ACCOUNT_SUBSCRIPTIONS})",
        ws_account_keys.len()
    );

    let watch_seconds = std::env::var("SCAN_WATCH_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5)
        .clamp(1, 60);
    let deadline = Instant::now() + Duration::from_secs(watch_seconds);
    let pool_keys: HashSet<Pubkey> = candidates
        .iter()
        .flat_map(|candidate| [candidate.pool_a, candidate.pool_b])
        .collect();
    let mut pool_slots: HashMap<Pubkey, u64> = HashMap::new();
    let mut ws_notifications = 0usize;
    let mut ws_head_slot = 0u64;
    let mut ws_route_reevaluations = 0usize;
    let mut feed_healthy = feed.is_healthy();
    // Reconcile every selected route once after subscription setup to close
    // the race between the initial quote and the WebSocket subscription.
    let mut dirty_routes: HashSet<usize> = (0..exact_evaluations.len()).collect();

    while Instant::now() < deadline {
        // Drain a bounded burst before quoting. This coalesces repeated account
        // changes into one refresh per affected route without dropping updates.
        let mut events = Vec::with_capacity(256);
        if let Some(event) = feed.next_event(Duration::from_millis(50))? {
            events.push(event);
            for _ in 1..256 {
                match feed.next_event(Duration::ZERO)? {
                    Some(event) => events.push(event),
                    None => break,
                }
            }
        }
        for event in events {
            match event {
                FeedEvent::Account(update) => {
                    ws_notifications += 1;
                    ws_head_slot = ws_head_slot.max(update.slot);
                    if pool_keys.contains(&update.pubkey) {
                        pool_slots.insert(update.pubkey, update.slot);
                    }
                    if let Some(routes) = account_routes.get(&update.pubkey) {
                        dirty_routes.extend(routes.iter().copied());
                    }
                }
                FeedEvent::Slot { slot } => ws_head_slot = ws_head_slot.max(slot),
                FeedEvent::Disconnected { provider, reason } => {
                    feed_healthy = false;
                    eprintln!(
                        "WebSocket disconnected ({provider}): {reason}; pausing route refresh"
                    );
                }
                FeedEvent::Connected { provider } => {
                    feed_healthy = true;
                    // A reconnect cannot replay missed account updates. Reconcile
                    // every tracked route from a fresh coherent HTTP snapshot.
                    dirty_routes.extend(0..exact_evaluations.len());
                    eprintln!("WebSocket connected: {provider}; scheduling route reconciliation");
                }
            }
        }

        if !feed.is_healthy() {
            feed_healthy = false;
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

            // The active DLMM bins / CLMM tick arrays may have shifted. Keep
            // old subscriptions (safe but possibly noisy) and add new deps.
            let mut newly_discovered = Vec::new();
            if let Some(keys) = evaluation
                .get("monitored_account_keys")
                .and_then(Value::as_array)
            {
                for raw in keys.iter().filter_map(Value::as_str) {
                    let Ok(key) = Pubkey::from_str(raw) else {
                        continue;
                    };
                    if subscribed_keys.contains(&key) {
                        let routes = account_routes.entry(key).or_default();
                        if !routes.contains(&route_index) {
                            routes.push(route_index);
                        }
                    } else if ws_account_keys.len() < MAX_WS_ACCOUNT_SUBSCRIPTIONS {
                        subscribed_keys.insert(key);
                        ws_account_keys.push(key);
                        newly_discovered.push(key);
                        let routes = account_routes.entry(key).or_default();
                        if !routes.contains(&route_index) {
                            routes.push(route_index);
                        }
                    } else {
                        route_monitor_complete[route_index] = false;
                    }
                }
            }
            if !newly_discovered.is_empty() {
                feed.subscribe(&newly_discovered)?;
            }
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
        "scanner": "multi-dex-ws-v1",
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
        "ws_route_reevaluations": ws_route_reevaluations,
        "ws_subscription_cap_reached": ws_account_keys.len() >= MAX_WS_ACCOUNT_SUBSCRIPTIONS,
        "ws_head_slot": ws_head_slot,
        "ws_watch_seconds": watch_seconds,
        "candidate_routes": report_routes,
        "exact_quote_evaluations": exact_evaluations,
        "positive_candidate_count": positive_candidate_count,
        "fully_costed_candidate_count": fully_costed_candidate_count,
        "positive_estimate_costs_incomplete_count": positive_estimate_count,
        "important": [
            "WebSocket account updates trigger re-evaluation of affected routes; the quote itself is refreshed from one coherent HTTP getMultipleAccounts context",
            "route monitor coverage is incomplete when the WebSocket account subscription cap is reached",
            "a positive estimate is not a confirmed net opportunity unless base, priority, and Jito costs are all configured and priced",
            "no transaction is signed, simulated, or submitted by this scanner"
        ]
    });

    let report_path = std::env::temp_dir().join("solana-hft-multi-dex-scan.json");
    std::fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("Multi-DEX scan report: {}", report_path.display());
    println!(
        "Pools: DLMM={dlmm_count}, CLMM={clmm_count}, CPMM={cpmm_count}; routes={}; WS notifications={ws_notifications}; route refreshes={ws_route_reevaluations}; head_slot={ws_head_slot}",
        candidates.len()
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
    let status = classify_profit(plan.net_profit_raw, costs_complete);
    let net_profit = if costs_complete {
        serde_json::Value::String(plan.net_profit_raw.to_string())
    } else {
        serde_json::Value::Null
    };

    Ok(serde_json::json!({
        "status": status,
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
fn fetch_snapshot_view(
    urls: &[String],
    requested_keys: &[Pubkey],
) -> Result<SnapshotView, Box<dyn Error>> {
    let mut keys = requested_keys.to_vec();
    if !keys.contains(&CLOCK_SYSVAR_ID) {
        keys.push(CLOCK_SYSVAR_ID);
    }
    keys.sort_unstable();
    keys.dedup();
    if keys.len() > 100 {
        return Err(format!(
            "route needs {} accounts; getMultipleAccounts limit is 100, refusing a mixed-slot multi-batch snapshot",
            keys.len()
        ).into());
    }

    let clock_index = keys
        .iter()
        .position(|key| *key == CLOCK_SYSVAR_ID)
        .ok_or("clock sysvar key missing from snapshot request")?;
    let mut failures = Vec::new();
    for (provider_index, url) in urls.iter().enumerate() {
        let rpc = RpcClient::new_with_timeout_and_commitment(
            url.clone(),
            Duration::from_secs(12),
            CommitmentConfig::confirmed(),
        );
        match rpc.get_multiple_accounts_with_commitment(&keys, CommitmentConfig::confirmed()) {
            Ok(response) => {
                if response.value.len() != keys.len() {
                    failures.push(format!(
                        "provider #{} returned an unexpected account count",
                        provider_index + 1
                    ));
                    continue;
                }
                let Some(clock_account) = response.value[clock_index].as_ref() else {
                    failures.push(format!(
                        "provider #{} omitted the Clock sysvar",
                        provider_index + 1
                    ));
                    continue;
                };
                if clock_account.data.len() < 40 {
                    failures.push(format!(
                        "provider #{} returned a truncated Clock sysvar",
                        provider_index + 1
                    ));
                    continue;
                }
                let epoch = u64::from_le_bytes(clock_account.data[16..24].try_into()?);
                let unix_timestamp = i64::from_le_bytes(clock_account.data[32..40].try_into()?);
                let slot = Slot(response.context.slot);
                let clock = ClockContext {
                    slot,
                    epoch,
                    unix_timestamp,
                };
                let received_at_ns = now_unix_ns();
                let provider = ProviderId::new("scanner-http-snapshot");
                let mut entries = HashMap::new();
                for (key, account) in keys.iter().zip(response.value) {
                    if let Some(account) = account {
                        entries.insert(
                            *key,
                            AccountSnapshot {
                                pubkey: *key,
                                owner: account.owner,
                                data: account.data.into(),
                                slot,
                                write_version: WriteVersion(0),
                                provider: provider.clone(),
                                received_at_ns,
                            },
                        );
                    }
                }
                return Ok(SnapshotView::new(clock, entries));
            }
            Err(err) => {
                let safe_error = err.to_string().replace(url, "<redacted-rpc-endpoint>");
                failures.push(format!("provider #{}: {safe_error}", provider_index + 1));
            }
        }
    }
    Err(format!("coherent route snapshot failed: {}", failures.join(" | ")).into())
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
    for pool in pools {
        if pool.mint_x == pool.mint_y {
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
        group.truncate(MAX_POOLS_PER_PAIR);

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
                    if out.len() >= MAX_CANDIDATE_ROUTES {
                        return out;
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
                if row["has_dynamic_fee"].as_bool().unwrap_or(false) {
                    continue;
                }
                "Raydium-CLMM"
            } else if program_id == RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID {
                "Raydium-CPMM"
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
        return Err("inventory file contained no supported DLMM/CLMM/CPMM pools".into());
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
fn websocket_to_http(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("wss://") {
        Some(format!("https://{rest}"))
    } else {
        url.strip_prefix("ws://")
            .map(|rest| format!("http://{rest}"))
    }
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
        }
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
}
