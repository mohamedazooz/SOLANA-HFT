//! Scanner orchestration entry point: bootstrap, live WebSocket monitoring,
//! exact-quote evaluation loop, and report output.

use super::super::providers::{documented_quota, endpoint_weights, WeightedRotation};
use super::super::*;
use super::config::*;
use super::dead_pool::*;
use super::lifecycle::*;
use super::quote_workers::*;
use super::report::*;
use super::route_support::*;
use super::scheduler::*;
use super::ws::*;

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
                    "SOLANA_MAINNET_RPC_FALLBACK",
                    "ALCHEMY_RPC_URL",
                    "HELIUS_RPC_URL",
                    "SOLANA_RPC_FALLBACK_URLS",
                    "ONFINALITY_RPC_URL",
                ],
            )?,
        )
    };
    if ws_http_fallback_enabled() {
        for ws_url in &ws_urls {
            if let Some(http_url) = websocket_to_http(ws_url) {
                if !is_ws_only_http_url(&http_url) && !rpc_urls.contains(&http_url) {
                    rpc_urls.push(http_url);
                }
            }
        }
    }
    eprintln!(
        "Market-data provider plan: http_rpc_providers={}, ws_feeds={}, ws_as_http_fallbacks={}",
        rpc_urls.len(),
        ws_urls.len(),
        ws_http_fallback_enabled()
    );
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
    let scan_config = arb_config::Config::load_or_default(None)?;
    let ws_commitment_config = commitment_config_for(scan_config.runtime.ws_commitment);
    let clmm_program_id = scan_config.raydium.clmm_program_id;
    let clmm_tick_arrays = scan_config.raydium.clmm_tick_arrays_per_quote;
    let clmm_max_walk_steps = scan_config.raydium.clmm_max_walk_steps;
    let clmm_extension_nav_cap = scan_config.raydium.clmm_extension_nav_cap;
    let risk_config = scan_config.risk;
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
            RaydiumClmmAdapter::devnet(slot_skew)?
                .with_walk_limits(clmm_max_walk_steps, clmm_extension_nav_cap)?,
            RaydiumCpmmAdapter::devnet(slot_skew)?,
            KaminoKlendAdapter::devnet(slot_skew)
                .with_minimum_flash_loan_fee_sf(minimum_kamino_flash_fee_sf)?,
        )
    } else {
        (
            RaydiumClmmAdapter::new(clmm_program_id, clmm_tick_arrays, slot_skew)?
                .with_walk_limits(clmm_max_walk_steps, clmm_extension_nav_cap)?,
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

    // Expansion venues have no wired devnet deployment; bind them on
    // mainnet only, mirroring `router.rs` production registry construction.
    let damm_v1 = if cluster == "devnet" {
        None
    } else {
        Some(DammV1Adapter::mainnet(slot_skew))
    };
    let dlmm_pro = if cluster == "devnet" {
        None
    } else {
        Some(DlmmProAdapter::new(
            DlmmProAdapter::DEFAULT_PROGRAM_ID,
            // Tick arrays hold 128 ticks each; floor at 16 so a small
            // classic-DLMM bin-array take cannot truncate Pro walks.
            usize::from(bin_take).max(16),
            slot_skew,
        ))
    };
    let amm_v4 = if cluster == "devnet" {
        None
    } else {
        Some(AmmV4Adapter::mainnet(slot_skew))
    };
    let stable = if cluster == "devnet" {
        None
    } else {
        Some(StableAdapter::mainnet(slot_skew))
    };

    // Registry order mirrors `router.rs` production construction.
    let mut adapters: Vec<Arc<dyn DexAdapter>> = vec![Arc::new(dlmm.clone())];
    if let Some(damm) = &damm {
        adapters.push(Arc::new(damm.clone()));
    }
    adapters.push(Arc::new(cpmm.clone()));
    adapters.push(Arc::new(clmm.clone()));
    adapters.push(Arc::new(PumpFunAdapter::new(slot_skew)));
    if let Some(damm_v1) = damm_v1 {
        adapters.push(Arc::new(damm_v1));
    }
    if let Some(dlmm_pro) = dlmm_pro {
        adapters.push(Arc::new(dlmm_pro));
    }
    if let Some(amm_v4) = amm_v4 {
        adapters.push(Arc::new(amm_v4));
    }
    if let Some(stable) = stable {
        adapters.push(Arc::new(stable));
    }
    let dex_router = Arc::new(MultiDexRouter::new(adapters)?);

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
    let (mut pools, reserves, mut discovery_funnel) = if targeted_mainnet_inventory {
        let (pools, reserves) = load_targeted_inventory()?;
        (pools, reserves, DiscoveryFunnel::default())
    } else if let Some((age_seconds, max_age_seconds)) = cached_devnet_inventory {
        eprintln!(
            "Devnet inventory cache accepted: age_seconds={age_seconds}, max_age_seconds={max_age_seconds}; full program-account discovery skipped, exact quotes will reload and validate current on-chain state"
        );
        let (pools, reserves) = load_inventory()?;
        (pools, reserves, DiscoveryFunnel::default())
    } else if cluster == "devnet" {
        discover_devnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, &flash_source)?
    } else {
        let damm_adapter = damm
            .as_ref()
            .ok_or("Mainnet DAMM v2 adapter is not configured")?;
        discover_mainnet_inventory(&rpc_urls, &dlmm, &clmm, &cpmm, damm_adapter, &flash_source)?
    };
    // Explicit Phase-4 curated discovery + 10-point on-chain verification
    // (`SCAN_CURATED_REFRESH=1`, default OFF). Normal runs read local
    // inventory without waiting on Data APIs.
    let curated_refresh_provenance = refresh_curated_inventory_if_requested(
        &rpc_urls,
        dex_router.as_ref(),
        &mut pools,
        &reserves,
    )?;
    if curated_refresh_only_enabled() {
        return Ok(());
    }
    let pools_before_entry_dedupe = pools.len();
    pools.sort_by_key(|pool| (pool.dex, pool.key));
    pools.dedup_by_key(|pool| pool.key);
    discovery_funnel.entry_dedupe_dropped = pools_before_entry_dedupe.saturating_sub(pools.len());
    let discovered_pool_count = pools.len();
    let mut discovered_pool_counts = HashMap::<String, usize>::new();
    for pool in &pools {
        *discovered_pool_counts
            .entry(pool.dex.to_string())
            .or_default() += 1;
    }
    let dex_coverage: &[&str] = if cluster == "devnet" {
        &DEX_COVERAGE_DEVNET
    } else {
        &DEX_COVERAGE_MAINNET
    };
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
            "dex_coverage": dex_coverage,
            "exact_quote_live_state_revalidation": true
        })
    };
    let (mut best_reserve, mut kamino_flash_fee_sf) =
        select_active_kamino_reserves(&rpc_urls, &reserves, &flash_source)?;
    // Stage 0 hygiene (batched Mint Token-2022 checks + TVL/volume/fee and
    // allow/denylist filtering; Agent 1 seam in `discovery.rs`) runs before
    // graph construction and may also prune reserves from `best_reserve`.
    let pre_hygiene_pools = if curated_markets_enabled() {
        pools.clone()
    } else {
        Vec::new()
    };
    let pre_hygiene_pool_count = pools.len();
    let (hygiene_filtered_pools, mint_hygiene_summary) =
        discovery::filter_pools_by_hygiene(pools, &mut best_reserve, &rpc_urls, &risk_config)?;
    let curated_hygiene_dropped = if curated_markets_enabled() {
        mint_hygiene_summary.dropped_pool_keys.clone()
    } else {
        Vec::new()
    };
    pools = hygiene_filtered_pools;
    // Second hygiene pass (entry-side): merge its drops into the funnel and
    // dormant retention. Counts ADD to the discovery-internal pass — the
    // denominators differ, so venue hygiene fields are cumulative drops.
    for (dex, count) in &mint_hygiene_summary.dropped_allowlist_by_dex {
        let venue = discovery_funnel.venue_mut(dex);
        venue.hygiene_allowlist_dropped = venue.hygiene_allowlist_dropped.saturating_add(*count);
    }
    for (dex, count) in &mint_hygiene_summary.dropped_mint_rejected_by_dex {
        let venue = discovery_funnel.venue_mut(dex);
        venue.hygiene_mint_rejected = venue.hygiene_mint_rejected.saturating_add(*count);
    }
    for (dex, count) in &mint_hygiene_summary.dropped_classic_token2022_by_dex {
        let venue = discovery_funnel.venue_mut(dex);
        venue.hygiene_classic_token2022 = venue.hygiene_classic_token2022.saturating_add(*count);
    }
    discovery_funnel
        .dormant_pools
        .extend(mint_hygiene_summary.dropped_pool_keys.iter().copied());
    eprintln!(
        "Mint hygiene filter: pools_before={}, pools_after={}, active_reserves_after={}",
        pre_hygiene_pool_count,
        pools.len(),
        best_reserve.len()
    );
    if let Some(coverage) = inventory_coverage.as_object_mut() {
        if coverage.contains_key("pool_count") {
            coverage.insert("pool_count".to_string(), serde_json::json!(pools.len()));
        }
    }
    let active_reserve_accounts = best_reserve.values().cloned().collect::<Vec<_>>();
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
    // F-03 explicit curated inventory mode: restrict the monitored
    // universe to pools of the eight tasked mint pairs (verified majors
    // catalog). Off by default; funnel emission in the final report is
    // gated by the same flag.
    let strategy_pools = if curated_markets_enabled() {
        let filtered = curated_pair_pools(&strategy_pools);
        eprintln!(
            "SCAN_CURATED_MARKETS=1: curated inventory restriction pools={} (from {})",
            filtered.len(),
            strategy_pools.len()
        );
        filtered
    } else {
        strategy_pools
    };
    let pre_selection_keys: Vec<(Pubkey, &'static str)> = strategy_pools
        .iter()
        .map(|pool| (pool.key, pool.dex))
        .collect();
    let (pools, monitor_dropped, selection_dedupe_dropped) = if sol_base_only {
        select_route_universe(strategy_pools, per_dex_limit)
    } else {
        select_monitored_pools(strategy_pools, &strategy_reserves, per_dex_limit)
    };
    discovery_funnel.entry_selection_dedupe_dropped = discovery_funnel
        .entry_selection_dedupe_dropped
        .saturating_add(selection_dedupe_dropped);
    discovery_funnel.entry_selection_cap_dropped = discovery_funnel
        .entry_selection_cap_dropped
        .saturating_add(monitor_dropped);
    // Selection drops (dedupe + cap combined per DEX; globals split above)
    // go to dormant retention with exact keys.
    let mut selection_dropped_keys: Vec<(Pubkey, &'static str, &'static str)> = Vec::new();
    {
        let kept_keys: HashSet<Pubkey> = pools.iter().map(|pool| pool.key).collect();
        let mut dropped_by_dex: HashMap<&'static str, usize> = HashMap::new();
        for (key, dex) in &pre_selection_keys {
            if !kept_keys.contains(key) {
                *dropped_by_dex.entry(dex).or_default() += 1;
                selection_dropped_keys.push((
                    *key,
                    *dex,
                    if monitor_dropped > 0 {
                        "selection_cap"
                    } else {
                        "selection_dedupe"
                    },
                ));
            }
        }
        for venue in discovery_funnel.venues.values_mut() {
            venue.final_pools = 0;
        }
        for pool in &pools {
            discovery_funnel.venue_mut(pool.dex).final_pools += 1;
        }
        for (dex, count) in &dropped_by_dex {
            let venue = discovery_funnel.venue_mut(dex);
            venue.selection_dedupe_dropped = venue.selection_dedupe_dropped.saturating_add(*count);
        }
    }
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
    let pump_count = pools.iter().filter(|p| p.dex == "Pump").count();
    let damm_v1_count = pools.iter().filter(|p| p.dex == "DAMM-V1").count();
    let dlmm_pro_count = pools.iter().filter(|p| p.dex == "DLMM-Pro").count();
    let amm_v4_count = pools.iter().filter(|p| p.dex == "Raydium-AMMv4").count();
    let stable_count = pools.iter().filter(|p| p.dex == "Raydium-Stable").count();
    eprintln!(
        "Inventory file: DLMM={dlmm_count}, DAMM-V2={damm_count}, CLMM={clmm_count}, CPMM={cpmm_count}, Pump={pump_count}, DAMM-V1={damm_v1_count}, DLMM-Pro={dlmm_pro_count}, AMMv4={amm_v4_count}, Stable={stable_count}"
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
    let (mut candidates, route_candidate_limit_reached, route_discovery_accounting) =
        build_global_candidates_with_accounting(
            &pools,
            &strategy_reserves,
            wsol_reserve,
            max_route_hops,
            max_route_candidates,
            max_cycles_per_reserve,
        );

    let discovered_route_candidate_count = candidates.len();
    // Every discovered candidate is eligible for exact evaluation. There is
    // no route-level exact-quote quota: the candidate-universe cap above is
    // the only total bound. Startup quotes and subsequent refreshes use the
    // same evaluate_candidate implementation.
    prioritize_candidates_with_reserves(&mut candidates, &strategy_reserves);
    candidates.truncate(max_route_candidates);
    let pre_spot_candidates = if curated_markets_enabled() {
        candidates.clone()
    } else {
        Vec::new()
    };
    // Integer U256 spot pre-screener: batch-hydrate candidate pools and prune
    // negative-spread cycles before WS subscriptions and exact-quote
    // queueing. `Pass` routes are ordered first, `Unknown` routes fail open
    // to exact quoting (preserving their relative priority), and only
    // `RejectNegativeSpread` routes are dropped here.
    let (mut spot_table, spot_summary, spot_rejected_candidates) =
        spot_filter::PoolSpotTable::hydrate_and_screen_with_rejected(
            &rpc_urls,
            &pools,
            &mut candidates,
            &strategy_reserves,
            &dex_router,
            &dlmm,
            &clmm,
            &cpmm,
            slot_skew,
            spot_filter::configured_prefilter_max_pools(),
            spot_filter::configured_prefilter_tolerance_bps(),
        );
    eprintln!(
        "Spot pre-screener: unique_pools_considered={}, hydrated_pools={}, routes_total={}, pass={}, reject={}, unknown={}, elapsed_us={}",
        spot_summary.unique_pools_considered,
        spot_summary.hydrated_pools,
        spot_summary.routes_total,
        spot_summary.prefilter_passed,
        spot_summary.prefilter_rejected,
        spot_summary.prefilter_unknown,
        spot_summary.elapsed_us
    );
    let mut spot_summary_state = spot_summary;
    // Phase 21 P0-4: pre-register the exact canonical Fee Oracle writable
    // sets for this candidate universe BEFORE first dispatch, closing the
    // Phase 19/20 cold-miss gap (25/44 first quotes missed because keys
    // were registered lazily inside evaluation). One bounded snapshot of
    // the few flash reserves yields the identical flash-account derivation
    // evaluation uses (`FlashLoanSource::required_accounts`); registration
    // runs lowest-priority-first so the bounded registry retains the
    // highest-priority sets.
    {
        let reserve_keys: Vec<Pubkey> = strategy_reserves.keys().copied().collect();
        if !reserve_keys.is_empty() && !candidates.is_empty() {
            if let Ok(reserve_view) =
                super::super::snapshot::fetch_snapshot_view(&rpc_urls, &reserve_keys)
            {
                let mut registered = 0usize;
                for candidate in candidates.iter().rev() {
                    if let Ok(flash_keys) =
                        flash_source.required_accounts(&candidate.flash_reserve, &reserve_view)
                    {
                        let pool_keys: Vec<Pubkey> =
                            candidate.route_hops.iter().map(|hop| hop.pool).collect();
                        let keys = super::super::pricing::canonical_fee_writable_keys(
                            &pool_keys,
                            &flash_keys,
                            candidate.loan_mint,
                        );
                        super::super::pricing::register_active_route_fee_keys(&keys);
                        registered += 1;
                    }
                }
                eprintln!(
                    "Phase21 fee preregistration: candidates={}, registered_sets={}",
                    candidates.len(),
                    registered
                );
            }
        }
    }
    // Phase 19: Do NOT pre-warm incomplete `[pool_a, pool_b, flash_reserve]`
    // key sets that exact quoting never queries (Phase 18 proved 1,249 refreshes
    // warmed unqueryable keys while 0/105 exact quotes hit cache). Proactive
    // refresh now pulls ONLY the canonical `route_pool_keys` registered by
    // `evaluation.rs` via `active_registered_fee_key_sets()`.
    let mut last_proactive_fee_refresh = Instant::now();
    let opportunity_recorder = super::super::opportunity_recorder::OpportunityRecorder::from_env();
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
    // Initial per-connection chunk is capped at 200 keys regardless of
    // configuration: providers enforce per-connection subscription caps
    // (-32006) far below the old 1,000-key chunks, and bucket-bound
    // subscribe fan-out for oversized chunks could not complete within
    // any sane caller wait. Starting at <=200 and letting the -32006
    // split-retry adapt downward per provider is strictly more robust;
    // total coverage is unchanged (more shards, same key set).
    const MAX_INITIAL_WS_SHARD_KEYS: usize = 200;
    let configured_ws_shard_size = std::env::var("SCAN_WS_SHARD_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_WS_SHARD_SIZE)
        .clamp(1, 1_000);
    let ws_shard_size = configured_ws_shard_size.min(MAX_INITIAL_WS_SHARD_KEYS);
    if ws_shard_size < configured_ws_shard_size {
        eprintln!(
            "SCAN_WS_SHARD_SIZE={} capped to {} initial keys/shard (per-connection provider subscription caps; split-retry adapts further down on -32006)",
            configured_ws_shard_size, ws_shard_size
        );
    }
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
    let requested_max_reevals_per_tick =
        max_reevals_per_tick_from_value(std::env::var("SCAN_MAX_REEVALS_PER_TICK").ok().as_deref());
    // Admission into the bounded priority scheduler, independent of worker
    // count (dispatch concurrency stays worker/scheduler-window bounded).
    // Memory remains bounded by the scheduler capacity and candidate cap.
    let max_reevals_per_tick = requested_max_reevals_per_tick;
    eprintln!(
        "route quote workers: parallel={}, per_event_loop_batch={}, requested_batch={}",
        parallel_reeval_workers, max_reevals_per_tick, requested_max_reevals_per_tick
    );
    let account_store = Arc::new(AccountStore::new());
    let observed_ws_account_keys = Arc::new(RwLock::new(HashSet::<Pubkey>::new()));
    // Phase C: shared route-revision snapshot for worker-side obsolete
    // cancellation. The event loop republishes it before each dispatch
    // turn; workers consult it before spending any RPC snapshot fetch.
    let shared_route_revisions = Arc::new(RwLock::new(Vec::<u64>::new()));
    let quote_workers = start_quote_workers(
        parallel_reeval_workers,
        rpc_urls.clone(),
        Arc::clone(&dex_router),
        Arc::new(flash_source.clone()),
        max_price_impact_limit_bps,
        max_staleness_slots,
        Arc::clone(&account_store),
        Arc::clone(&observed_ws_account_keys),
        Arc::clone(&shared_route_revisions),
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
        speculative_background_watch_limit(effective_ws_subscription_limit, ws_account_keys.len());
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
    // Worklist of shard chunks: a per-connection subscription cap error
    // (-32006) splits the chunk in half and retries both halves on fresh
    // connections (depth-first), bounded by the connection budget and a
    // minimum split size. This adapts to any provider cap >= the minimum
    // without hardcoding a provider-specific limit.
    const MIN_SPLIT_SHARD_KEYS: usize = 100;
    let mut chunk_queue: std::collections::VecDeque<Vec<Pubkey>> = ws_account_keys
        .chunks(ws_shard_size)
        .take(ws_max_connections)
        .map(|chunk| chunk.to_vec())
        .collect();
    let mut shard_counter = 0usize;
    while let Some(chunk) = chunk_queue.pop_front() {
        shard_counter += 1;
        let shard_index = shard_counter - 1;
        if feeds.len() >= ws_max_connections {
            eprintln!(
                "WebSocket shard {} skipped (accounts={}): connection budget {} exhausted by split retries",
                shard_index + 1,
                chunk.len(),
                ws_max_connections
            );
            continue;
        }
        let mut feed = match connect_ws_shard(
            &ws_urls,
            weighted_sharding,
            &mut ws_rotation,
            ws_commitment_config,
        ) {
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
        if let Err(error) = feed.subscribe(&chunk) {
            let mut safe_error = error.to_string();
            for endpoint in &ws_urls {
                safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
            }
            if is_too_many_subscriptions_error(&safe_error) && chunk.len() > MIN_SPLIT_SHARD_KEYS {
                // This connection is full; its confirmed subset stays
                // subscribed on it, but we close it and place both halves
                // on fresh connections. Keys are not lost: both halves
                // re-enter the worklist (the first half may re-subscribe
                // keys the capped connection already ACKed — data_feed
                // dedups by key per feed, and duplicates across feeds are
                // harmless store overwrites with identical payloads).
                eprintln!(
                    "WebSocket shard {} hit per-connection subscription cap (accounts={}): splitting {} + {} across fresh connections",
                    shard_index + 1,
                    chunk.len(),
                    chunk.len() / 2,
                    chunk.len() - chunk.len() / 2,
                );
                let (first, second) = chunk.split_at(chunk.len() / 2);
                chunk_queue.push_front(second.to_vec());
                chunk_queue.push_front(first.to_vec());
                continue;
            }
            // Retain the feed: the worker command was already accepted and
            // data_feed retains subscription intent across ACK timeouts,
            // session rebuilds, and endpoint rotation, continuing the
            // paced fan-out in the background. Dropping the provider here
            // sends Shutdown and permanently zeroes subscription intent
            // (the `no_subscription_intent` failure). Its keys stay in the
            // intent set; until ACKs land, those routes quote via HTTP
            // snapshots exactly as before.
            eprintln!(
                "WebSocket shard {}/{} subscription pending (accounts={}): {}; feed retained, worker continues subscribing in background",
                shard_index + 1,
                expected_ws_shards,
                chunk.len(),
                safe_error
            );
            feeds.push(feed);
            feed_shard_indices.push(shard_index);
            feed_shard_keys.push(chunk);
            continue;
        }
        feeds.push(feed);
        feed_shard_indices.push(shard_index);
        feed_shard_keys.push(chunk);
    }
    // data_feed.rs retains subscription intent and rotates endpoints on
    // session-level failures while returning Ok(()). Wait briefly for any
    // in-progress reconnect + resubscribe before dropping unconfirmed shards.
    let ws_confirm_wait_ms = parse_ws_initial_confirm_wait_ms(
        std::env::var("WS_INITIAL_CONFIRM_WAIT_MS").ok().as_deref(),
    );
    // Paced fan-out for a full shard can far outlast the flat configured
    // floor (e.g. 400 keys at a slow provider bucket); scale the wait with
    // total intents so slow-but-healthy shards are not dropped at setup.
    let ws_confirm_wait_ms =
        initial_confirm_wait_ms_for_keys(ws_confirm_wait_ms, ws_account_keys.len());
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
        // Retain every connected shard, confirmed or not: data_feed keeps
        // the subscription intent alive in the worker (paced fan-out,
        // endpoint rotation on session failure), so an initially-slow ACK
        // sequence completes in the background instead of being cancelled
        // by Drop/Shutdown. Confirmed keys (below) still gate which routes
        // count as WS-complete; unconfirmed shards' routes fall back to
        // HTTP snapshots until their ACKs land.
        healthy_shard_sizes.push(shard_keys.len());
        healthy_account_keys.extend(shard_keys.iter().copied());
        if !is_confirmed {
            eprintln!(
                "WebSocket shard {}/{} not yet confirmed after {}ms (healthy={}, confirmed={}/{}); retaining shard, subscriptions continue in background",
                shard_index + 1,
                expected_ws_shards,
                ws_confirm_wait_ms,
                feed.is_healthy(),
                feed.confirmed_subscription_count(),
                shard_keys.len()
            );
        }
        healthy_feeds.push(feed);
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
    if feeds.is_empty() || subscribed_keys.len() < ws_account_keys.len() {
        eprintln!(
            "WebSocket coverage degraded: shards={}/{}, intent_accounts={}, confirmed_accounts={}; RPC exact quotes remain enabled for {} queued routes",
            feeds.len(),
            expected_ws_shards,
            ws_account_keys.len(),
            subscribed_keys.len(),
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
    // P0 hot-gate prefilter (arb-pool-filter): WS-fed freshness gate run
    // at quote dispatch, before any HTTP snapshot fetch is spent.
    let filter_bridge = super::super::filter_gate::build_major_bridge(
        &pool_keys.iter().copied().collect::<Vec<_>>(),
    );
    if filter_bridge.is_none() {
        eprintln!(
            "pool-filter bridge unavailable (duplicate registration); continuing without prefilter"
        );
    }
    let filter_config = super::super::filter_gate::major_filter_config();
    let mut filter_precheck_skipped = 0usize;
    let mut filter_precheck_passed = 0usize;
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
    // Per-shard slot heads (F-01): each WS shard tracks its own head so one
    // dead slotSubscribe stream cannot freeze the healthy shards' head.
    let mut shard_slot_heads: Vec<u64> = vec![0u64; feeds.len()];
    // Phase D priority markets (JUP/WBTC/ZEC/PUMP): routes touching these
    // pools are admitted at WS-triggered tier in curated mode.
    let curated_priority_pool_keys: HashSet<Pubkey> = if curated_markets_enabled() {
        priority_market_pool_keys(&pools)
    } else {
        HashSet::new()
    };
    // Phase A controlled fault injection (default OFF): shuts down this
    // scanner's OWN target-shard connection after a delay, then restores
    // it on a fresh provider with the same key set. Records heads +
    // quote counters at each transition for the final report.
    let fault_config = fault_injection_config_from(
        std::env::var("SCAN_FAULT_INJECT_SHARD").ok().as_deref(),
        std::env::var("SCAN_FAULT_INJECT_AFTER_SECS")
            .ok()
            .as_deref(),
        std::env::var("SCAN_FAULT_INJECT_RESTORE_AFTER_SECS")
            .ok()
            .as_deref(),
    );
    // NOTE: no shard-count filter here — feeds can grow after this point
    // when dependency subscriptions open new shards. The count/target
    // guard is evaluated at injection time instead.
    let mut fault_injected = false;
    let mut fault_restored = false;
    let mut fault_injected_at: Option<Instant> = None;
    let mut fault_heads_at_inject: Vec<u64> = Vec::new();
    let mut fault_heads_at_restore: Vec<u64> = Vec::new();
    let mut fault_jobs_at_inject = 0usize;
    let mut fault_jobs_at_restore = 0usize;
    let mut fault_reevals_at_inject = 0usize;
    let mut fault_reevals_at_restore = 0usize;
    let mut fault_uncertain_at_restore = false;
    let mut fault_next_restore_at: Option<Instant> = None;
    let mut fault_restore_attempts = 0u64;
    // Watermark-recovery backoff + typed failure counters (F-01).
    let mut account_store_recovery_attempt: u32 = 0;
    let mut next_account_store_recovery_at: Option<Instant> = None;
    let mut recovery_failure_class_counts = [0u64; 8];
    let mut recovery_attempts_total = 0u64;
    let mut recovery_successes_total = 0u64;
    let mut recovery_last_latency_ms = 0u64;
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
    let mut quote_results_accepted_by_certified_snapshot = 0usize;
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
    // Priority scheduler + auditable candidate lifecycle. The scheduler is
    // owned by this event loop (no extra threads): dirty-route selection
    // admits tasks into it, and the dispatch loop below submits bounded
    // windows of work to the worker pool in priority/fairness order.
    let quote_queue_capacity = configured_quote_queue_capacity();
    let mut quote_scheduler = QuoteScheduler::new(
        quote_queue_capacity,
        configured_quote_task_ttl(),
        quote_max_inflight_per_dex_from_value(
            std::env::var("SCAN_QUOTE_MAX_INFLIGHT_PER_DEX")
                .ok()
                .as_deref(),
            parallel_reeval_workers,
        ),
        parallel_reeval_workers,
    );
    let quote_inflight_stall_budget = Duration::from_millis(quote_inflight_stall_ms_from_value(
        std::env::var("SCAN_QUOTE_INFLIGHT_STALL_MS")
            .ok()
            .as_deref(),
    ));
    let mut candidate_lifecycle = CandidateLifecycle::new();
    let mut harvest_accounting = HarvestLifecycleAccounting::default();
    for route_index in 0..candidates.len() {
        candidate_lifecycle.note_discovered(route_index);
    }
    // Dynamic retention universes (in-memory): dormant = valid-but-dropped
    // pools with exact reasons; previously-profitable grows at harvest.
    let mut pool_retention = PoolRetention::new();
    pool_retention.seed_dormant(discovery_funnel.dormant_pools.iter().copied());
    pool_retention.seed_dormant(selection_dropped_keys.iter().copied());
    let mut rescan_new_routes_total = 0usize;
    let mut rescan_duplicate_candidates_skipped = 0usize;
    // Routes skipped by the dead-pool / filter gates wait here with an
    // explicit retry instant instead of vanishing from the dirty set.
    let mut deferred_route_retries: HashMap<usize, Instant> = HashMap::new();
    let mut in_flight_since: HashMap<usize, Instant> = HashMap::new();
    let mut quote_queue_wait_samples_us: Vec<u64> = Vec::new();
    let mut quote_scheduler_wait_samples_us: Vec<u64> = Vec::new();
    let mut quote_queue_full_events = 0usize;
    let mut quote_inflight_stalled_recovered = 0usize;
    let mut scheduler_dedup_inflight_skips = 0usize;
    let mut curated_queued_routes: HashSet<usize> = HashSet::new();
    let mut curated_dispatched_routes: HashSet<usize> = HashSet::new();
    let mut curated_snapshots_completed_routes: HashSet<usize> = HashSet::new();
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
            "route_quote_path": "bounded_priority_scheduler",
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
                || !post_deadline_retry_routes.is_empty()
                || !deferred_route_retries.is_empty()
                || quote_scheduler.pending_count() > 0))
    {
        ws_loop_iterations += 1;
        // Promote deferred routes whose retry instant arrived back into the
        // dirty set (dead-pool/filter-gate skips are deferrals, not drops).
        {
            let now_loop = Instant::now();
            let due: Vec<usize> = deferred_route_retries
                .iter()
                .filter(|(_, retry_at)| **retry_at <= now_loop)
                .map(|(route, _)| *route)
                .collect();
            for route_index in due {
                deferred_route_retries.remove(&route_index);
                if candidates.get(route_index).is_some() {
                    // Timer expiry only makes the route eligible for another
                    // precheck; it is not validated until that precheck passes.
                    dirty_routes.insert(route_index);
                    dirty_since.entry(route_index).or_insert(now_loop);
                }
            }
        }
        // In-flight watchdog: a dispatched quote with no result inside the
        // stall budget is recovered (slot freed, route re-dirtied, counted)
        // instead of stranding the route in `in_flight_routes` forever.
        {
            let stalled: Vec<usize> = in_flight_since
                .iter()
                .filter(|(_, since)| since.elapsed() >= quote_inflight_stall_budget)
                .map(|(route, _)| *route)
                .collect();
            for route_index in stalled {
                in_flight_since.remove(&route_index);
                in_flight_routes.remove(&route_index);
                if let Some(candidate) = candidates.get(route_index) {
                    quote_scheduler.note_dispatch_abandoned(
                        DexFamily::of(candidate),
                        MarketPairKey::of(candidate),
                    );
                }
                dirty_routes.insert(route_index);
                dirty_since.entry(route_index).or_insert_with(Instant::now);
                candidate_lifecycle.note_validated(route_index);
                quote_inflight_stalled_recovered =
                    quote_inflight_stalled_recovered.saturating_add(1);
                eprintln!(
                    "quote in-flight stall recovered: route={} stall_budget_ms={}",
                    route_index,
                    quote_inflight_stall_budget.as_millis()
                );
            }
        }
        // Phase A controlled fault injection transitions (client-side only:
        // closes THIS scanner's target-shard provider connection, then
        // reconnects the same key set on a fresh provider). No-op unless
        // SCAN_FAULT_INJECT_SHARD was set at startup with >=2 shards.
        if let Some(cfg) = fault_config {
            if !fault_injected
                && feeds.len() > 1
                && cfg.shard < feeds.len()
                && scanner_started_at.elapsed() >= Duration::from_secs(cfg.after_secs)
            {
                fault_heads_at_inject = shard_slot_heads.clone();
                fault_jobs_at_inject = quote_jobs_submitted;
                fault_reevals_at_inject = exact_route_reevaluations;
                if let Some(feed) = feeds.get(cfg.shard) {
                    feed.close();
                }
                fault_injected = true;
                fault_injected_at = Some(Instant::now());
                eprintln!(
                    "FAULT_INJECT shard={} action=shutdown heads_at_inject={:?} jobs_submitted={} exact_reevals={} store_uncertain={}",
                    cfg.shard,
                    fault_heads_at_inject,
                    fault_jobs_at_inject,
                    fault_reevals_at_inject,
                    account_store.is_uncertain()
                );
            } else if fault_injected
                && !fault_restored
                && fault_injected_at
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(cfg.restore_after_secs))
                && fault_next_restore_at.is_none_or(|next| Instant::now() >= next)
            {
                fault_heads_at_restore = shard_slot_heads.clone();
                fault_jobs_at_restore = quote_jobs_submitted;
                fault_reevals_at_restore = exact_route_reevaluations;
                fault_uncertain_at_restore = account_store.is_uncertain();
                let shard_keys: Vec<Pubkey> = ws_shard_by_key
                    .iter()
                    .filter(|(_, owner)| **owner == cfg.shard)
                    .map(|(key, _)| *key)
                    .collect();
                fault_restore_attempts = fault_restore_attempts.saturating_add(1);
                match connect_ws_shard(
                    &ws_urls,
                    weighted_sharding,
                    &mut ws_rotation,
                    ws_commitment_config,
                ) {
                    Ok(mut new_feed) => match new_feed.subscribe(&shard_keys) {
                        Ok(()) => {
                            if let Some(slot) = feeds.get_mut(cfg.shard) {
                                *slot = new_feed;
                            }
                            eprintln!(
                                    "FAULT_INJECT shard={} action=restored keys_restored={} heads_at_restore={:?} jobs_submitted={} exact_reevals={} store_uncertain={}",
                                    cfg.shard,
                                    shard_keys.len(),
                                    fault_heads_at_restore,
                                    fault_jobs_at_restore,
                                    fault_reevals_at_restore,
                                    fault_uncertain_at_restore
                                );
                            fault_restored = true;
                        }
                        Err(error) => {
                            fault_next_restore_at = Some(Instant::now() + Duration::from_secs(5));
                            eprintln!(
                                "FAULT_INJECT shard={} action=restore_subscribe_failed attempt={} error={}",
                                cfg.shard,
                                fault_restore_attempts,
                                sanitize_recovery_error(&error.to_string())
                            );
                        }
                    },
                    Err(error) => {
                        fault_next_restore_at = Some(Instant::now() + Duration::from_secs(5));
                        eprintln!(
                            "FAULT_INJECT shard={} action=restore_connect_failed attempt={} error={}",
                            cfg.shard,
                            fault_restore_attempts,
                            sanitize_recovery_error(&error.to_string())
                        );
                    }
                }
            }
        }
        // Subscription pending-expiry sweep: keys still unacked past the ACK
        // deadline become TimedOut in the lifecycle registry (the worker's
        // own timeout outcome, when it lands, overwrites this consistently).
        for feed in &feeds {
            feed.expire_overdue_pending_subscriptions();
        }
        if !targeted_mainnet_inventory
            && (watch_seconds == 0 || Instant::now() < deadline)
            && Instant::now() >= next_rescan
        {
            let (mut fresh_pools, fresh_reserves, fresh_funnel) = if cluster == "devnet" {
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
            let fresh_before_dedupe = fresh_pools.len();
            fresh_pools.sort_by_key(|pool| (pool.dex, pool.key));
            fresh_pools.dedup_by_key(|pool| pool.key);
            discovery_funnel = fresh_funnel;
            discovery_funnel.entry_dedupe_dropped =
                fresh_before_dedupe.saturating_sub(fresh_pools.len());
            let (mut fresh_best, fresh_kamino_flash_fee_sf) =
                select_active_kamino_reserves(&rpc_urls, &fresh_reserves, &flash_source)?;
            kamino_flash_fee_sf = fresh_kamino_flash_fee_sf;
            let pre_hygiene_fresh_pool_count = fresh_pools.len();
            let (hygiene_filtered_fresh_pools, fresh_mint_hygiene_summary) =
                discovery::filter_pools_by_hygiene(
                    fresh_pools,
                    &mut fresh_best,
                    &rpc_urls,
                    &risk_config,
                )?;
            fresh_pools = hygiene_filtered_fresh_pools;
            for (dex, count) in &fresh_mint_hygiene_summary.dropped_allowlist_by_dex {
                let venue = discovery_funnel.venue_mut(dex);
                venue.hygiene_allowlist_dropped =
                    venue.hygiene_allowlist_dropped.saturating_add(*count);
            }
            for (dex, count) in &fresh_mint_hygiene_summary.dropped_mint_rejected_by_dex {
                let venue = discovery_funnel.venue_mut(dex);
                venue.hygiene_mint_rejected = venue.hygiene_mint_rejected.saturating_add(*count);
            }
            for (dex, count) in &fresh_mint_hygiene_summary.dropped_classic_token2022_by_dex {
                let venue = discovery_funnel.venue_mut(dex);
                venue.hygiene_classic_token2022 =
                    venue.hygiene_classic_token2022.saturating_add(*count);
            }
            pool_retention
                .seed_dormant(fresh_mint_hygiene_summary.dropped_pool_keys.iter().copied());
            eprintln!(
                "Mint hygiene filter (rescan): pools_before={}, pools_after={}, active_reserves_after={}",
                pre_hygiene_fresh_pool_count,
                fresh_pools.len(),
                fresh_best.len()
            );
            inventory_coverage = serde_json::json!({
                "complete": true,
                "source": format!("{cluster}-onchain-program-account-discovery"),
                "full_live_program_discovery_performed": true,
                "pool_count": fresh_pools.len(),
                "reserve_count": fresh_reserves.len(),
                "active_reserve_accounts": fresh_best.len(),
                "active_loan_mints": unique_loanable_mint_count(&fresh_best),
                "dex_coverage": dex_coverage,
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
            let rescan_pre_selection_keys: Vec<(Pubkey, &'static str)> = fresh_strategy_pools
                .iter()
                .map(|pool| (pool.key, pool.dex))
                .collect();
            let (fresh_pools, rescan_cap_dropped, rescan_dedupe_dropped) = if sol_base_only {
                select_route_universe(fresh_strategy_pools, per_dex_limit)
            } else {
                select_monitored_pools(
                    fresh_strategy_pools,
                    &fresh_strategy_reserves,
                    per_dex_limit,
                )
            };
            discovery_funnel.entry_selection_dedupe_dropped = discovery_funnel
                .entry_selection_dedupe_dropped
                .saturating_add(rescan_dedupe_dropped);
            discovery_funnel.entry_selection_cap_dropped = discovery_funnel
                .entry_selection_cap_dropped
                .saturating_add(rescan_cap_dropped);
            {
                let kept_keys: HashSet<Pubkey> = fresh_pools.iter().map(|pool| pool.key).collect();
                let mut dropped_by_dex: HashMap<&'static str, usize> = HashMap::new();
                for (key, dex) in &rescan_pre_selection_keys {
                    if !kept_keys.contains(key) {
                        *dropped_by_dex.entry(dex).or_default() += 1;
                        pool_retention.note_dormant(
                            *key,
                            dex,
                            if rescan_cap_dropped > 0 {
                                "selection_cap"
                            } else {
                                "selection_dedupe"
                            },
                        );
                    }
                }
                for venue in discovery_funnel.venues.values_mut() {
                    venue.final_pools = 0;
                }
                for pool in &fresh_pools {
                    discovery_funnel.venue_mut(pool.dex).final_pools += 1;
                }
                for (dex, count) in &dropped_by_dex {
                    let venue = discovery_funnel.venue_mut(dex);
                    venue.selection_dedupe_dropped =
                        venue.selection_dedupe_dropped.saturating_add(*count);
                }
            }
            let (mut fresh_candidates, _) = build_global_candidates(
                &fresh_pools,
                &fresh_strategy_reserves,
                fresh_wsol_reserve,
                max_route_hops,
                max_route_candidates,
                max_cycles_per_reserve,
            );
            prioritize_candidates_with_reserves(&mut fresh_candidates, &fresh_strategy_reserves);
            // Incrementally hydrate newly discovered pools and prune
            // negative-spread routes before they join the exact-quote queue
            // (`Unknown` routes fail open, as at startup).
            let fresh_spot_summary = spot_table.hydrate_missing_and_filter(
                &rpc_urls,
                &fresh_pools,
                &mut fresh_candidates,
                &fresh_strategy_reserves,
                &dex_router,
                &dlmm,
                &clmm,
                &cpmm,
                slot_skew,
                spot_filter::configured_prefilter_max_pools(),
                spot_filter::configured_prefilter_tolerance_bps(),
            );
            eprintln!(
                "Spot pre-screener (rescan): unique_pools_considered={}, hydrated_pools={}, routes_total={}, pass={}, reject={}, unknown={}, elapsed_us={}",
                fresh_spot_summary.unique_pools_considered,
                fresh_spot_summary.hydrated_pools,
                fresh_spot_summary.routes_total,
                fresh_spot_summary.prefilter_passed,
                fresh_spot_summary.prefilter_rejected,
                fresh_spot_summary.prefilter_unknown,
                fresh_spot_summary.elapsed_us
            );
            spot_summary_state = fresh_spot_summary;

            // Expand the live pool-state watch set on every successful
            // inventory refresh, while preserving half the WS budget for
            // dynamic TickArray/BinArray route dependencies.
            let rescan_pool_watch_limit = speculative_background_watch_limit(
                effective_ws_subscription_limit,
                ws_account_keys.len(),
            );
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
                        ws_commitment_config,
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
                    rescan_duplicate_candidates_skipped =
                        rescan_duplicate_candidates_skipped.saturating_add(1);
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
                            ws_commitment_config,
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
                candidate_lifecycle.note_discovered(route_index);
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
                rescan_new_routes_total = rescan_new_routes_total.saturating_add(1);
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
        // Events carry their source shard index (F-01): slot heads and
        // disconnect handling are per-shard, never global.
        if shard_slot_heads.len() < feeds.len() {
            shard_slot_heads.resize(feeds.len(), 0);
        }
        let feed_healthy_snapshot: Vec<bool> = feeds
            .iter()
            .map(SolanaWebSocketProvider::is_healthy)
            .collect();
        let mut events: Vec<(usize, FeedEvent)> = Vec::with_capacity(512);
        for (shard_index, feed) in feeds.iter_mut().enumerate() {
            // Fault-injected shard: do not poll its closed channel (would
            // spin channel-closed errors); its head stays frozen as proof.
            if fault_injected
                && !fault_restored
                && fault_config.is_some_and(|cfg| cfg.shard == shard_index)
            {
                continue;
            }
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
                    clear_shard_observations(
                        shard_index,
                        &ws_shard_by_key,
                        &observed_ws_account_keys,
                        &mut pool_slots,
                    );
                    let mut safe_error = error.to_string();
                    for endpoint in &ws_urls {
                        safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                    }
                    // Phase A: read failures use the same scoped-disconnect
                    // policy as Disconnected events (degrade vs uncertain).
                    let healthy_others = feed_healthy_snapshot
                        .iter()
                        .enumerate()
                        .filter(|(index, healthy)| *index != shard_index && **healthy)
                        .count();
                    match disconnect_scope(feed_healthy_snapshot.len(), healthy_others) {
                        DisconnectScope::DegradeToHttp => {
                            account_store.set_live_feed_active(false);
                        }
                        DisconnectScope::MarkUncertain => {
                            account_store.mark_uncertain_external(format!(
                                "WebSocket shard {shard_index} read failed: {safe_error}"
                            ));
                        }
                    }
                    eprintln!(
                        "WebSocket shard {shard_index} read failed: {safe_error}; RPC route queue continues"
                    );
                    continue;
                }
            };
            if let Some(event) = first_event {
                events.push((shard_index, event));
                for _ in 1..256 {
                    match feed.next_event(Duration::ZERO) {
                        Ok(Some(event)) => events.push((shard_index, event)),
                        Ok(None) => break,
                        Err(error) => {
                            ws_disconnect_events += 1;
                            ws_reconnect_pending = true;
                            clear_shard_observations(
                                shard_index,
                                &ws_shard_by_key,
                                &observed_ws_account_keys,
                                &mut pool_slots,
                            );
                            let mut safe_error = error.to_string();
                            for endpoint in &ws_urls {
                                safe_error = safe_error.replace(endpoint, "<redacted-ws-endpoint>");
                            }
                            let healthy_others = feed_healthy_snapshot
                                .iter()
                                .enumerate()
                                .filter(|(index, healthy)| *index != shard_index && **healthy)
                                .count();
                            match disconnect_scope(feed_healthy_snapshot.len(), healthy_others) {
                                DisconnectScope::DegradeToHttp => {
                                    account_store.set_live_feed_active(false);
                                }
                                DisconnectScope::MarkUncertain => {
                                    account_store.mark_uncertain_external(format!(
                                        "WebSocket shard {shard_index} event drain failed: {safe_error}"
                                    ));
                                }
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
                    // Preserve already-fresh coherent quotes and avoid bumping
                    // revisions of routes already in flight when no further WS
                    // updates will be applied. Only stale/unquoted idle routes
                    // are queued for the final HTTP-only reconciliation pass.
                    let stale_routes: Vec<usize> = (0..route_count)
                        .filter(|&route_index| {
                            let latest_dep_slot = route_latest_update_slots
                                .get(route_index)
                                .copied()
                                .unwrap_or(0);
                            let covers =
                                exact_evaluations
                                    .get(route_index)
                                    .is_some_and(|evaluation| {
                                        route_quote_covers_update(evaluation, latest_dep_slot)
                                    });
                            !covers && !in_flight_routes.contains(&route_index)
                        })
                        .collect();
                    let preserved = route_count.saturating_sub(stale_routes.len());
                    if !stale_routes.is_empty() {
                        invalidate_route_evaluations(
                            &mut exact_evaluations,
                            stale_routes.iter().copied(),
                            "watch_cutoff_http_final_pass",
                        );
                        record_route_update_slots(
                            stale_routes.iter().copied(),
                            cutoff_slot,
                            &mut route_latest_update_slots,
                        );
                        bump_route_revisions(stale_routes.iter().copied(), &mut route_revisions);
                    }
                    let (marked, coalesced) = mark_routes_dirty(
                        stale_routes.iter().copied(),
                        &mut dirty_routes,
                        &mut dirty_since,
                        Instant::now(),
                    );
                    final_http_routes_marked_dirty += marked;
                    final_http_routes_coalesced_dirty_marks += coalesced;
                    eprintln!(
                        "watch cutoff: queued final HTTP-only route pass: routes={route_count}, stale_queued={}, preserved={preserved}, marked={marked}, coalesced={coalesced}, watermark_slot={cutoff_slot}",
                        stale_routes.len()
                    );
                }
            }
        }
        if last_proactive_fee_refresh.elapsed() >= Duration::from_millis(1_000) {
            let active_fee_sets = crate::scanner::pricing::active_registered_fee_key_sets(32);
            if !active_fee_sets.is_empty() {
                let _ = crate::scanner::pricing::schedule_proactive_fee_refreshes(
                    &rpc_urls,
                    &active_fee_sets,
                );
            }
            last_proactive_fee_refresh = Instant::now();
        }
        for (shard_index, event) in events {
            match event {
                FeedEvent::Account(update) => {
                    let applied_ok = match account_store.apply(update.clone()) {
                        Ok(()) => {
                            // A subscription ACK is not an account snapshot. Mark a
                            // key as WS-observed only after its actual payload was
                            // accepted by AccountStore.
                            super::super::recovery::global_negative_cache()
                                .invalidate_by_ws(&update.pubkey, update.slot);
                            observed_ws_account_keys
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(update.pubkey);
                            true
                        }
                        Err(error) => {
                            account_store.mark_uncertain_external(format!(
                                "WebSocket account update rejected: {error}"
                            ));
                            false
                        }
                    };
                    super::super::integrity::global_auditor().record_ws_observation(
                        update.pubkey,
                        update.slot,
                        update.owner,
                        update.data.len(),
                        super::super::evaluation::raw_account_digest(&update.owner, &update.data),
                        &update.provider.0,
                        applied_ok,
                    );
                    ws_notifications += 1;
                    *ws_account_update_counts.entry(update.pubkey).or_default() += 1;
                    if let Some(head) = shard_slot_heads.get_mut(shard_index) {
                        *head = (*head).max(update.slot);
                    }
                    if let Some(bridge) = &filter_bridge {
                        bridge.on_account_update(
                            &update.pubkey,
                            update.slot,
                            Some(update.write_version),
                        );
                    }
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
                            false
                        }
                    };
                    if batch_applied {
                        // Only actual, successfully applied account payloads
                        // qualify a dependency for the live snapshot path.
                        let neg_cache = super::super::recovery::global_negative_cache();
                        for update in &updates {
                            neg_cache.invalidate_by_ws(&update.pubkey, update.slot);
                        }
                        let mut observed = observed_ws_account_keys
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        observed.extend(updates.iter().map(|update| update.pubkey));
                    }
                    for update in updates {
                        super::super::integrity::global_auditor().record_ws_observation(
                            update.pubkey,
                            update.slot,
                            update.owner,
                            update.data.len(),
                            super::super::evaluation::raw_account_digest(
                                &update.owner,
                                &update.data,
                            ),
                            &update.provider.0,
                            batch_applied,
                        );
                        ws_notifications += 1;
                        *ws_account_update_counts.entry(update.pubkey).or_default() += 1;
                        if let Some(head) = shard_slot_heads.get_mut(shard_index) {
                            *head = (*head).max(update.slot);
                        }
                        if let Some(bridge) = &filter_bridge {
                            bridge.on_account_update(
                                &update.pubkey,
                                update.slot,
                                Some(update.write_version),
                            );
                        }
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
                    // Per-shard head (F-01): advance only this shard's head;
                    // the global head is the max over healthy shards, so a
                    // dead shard's slotSubscribe stream cannot freeze it.
                    ws_slot_notifications += 1;
                    super::super::integrity::global_auditor().record_slot_heartbeat(slot);
                    if let Some(bridge) = &filter_bridge {
                        bridge.on_slot(slot);
                    }
                    if let Some(head) = shard_slot_heads.get_mut(shard_index) {
                        *head = (*head).max(slot);
                    }
                    let healthy_flags: Vec<bool> = feeds
                        .iter()
                        .map(SolanaWebSocketProvider::is_healthy)
                        .collect();
                    let effective = effective_head_slot(&shard_slot_heads, &healthy_flags);
                    if effective > ws_head_slot {
                        ws_head_slot = effective;
                        last_slot_advance_at = Instant::now();
                        slot_stall_warned = false;
                    }
                }
                FeedEvent::Disconnected { provider, reason } => {
                    ws_disconnect_events += 1;
                    ws_reconnect_pending = true;
                    // F-01 scoped disconnect: one dead shard degrades the
                    // store to per-route HTTP snapshots (live WS bundle
                    // path disabled) WITHOUT marking the global store
                    // uncertain, so routes on healthy shards keep quoting.
                    // Only when no healthy shard remains do we fail closed
                    // with the previous global uncertainty. Either way,
                    // only the dead shard's observation evidence is cleared
                    // when another shard survives; a total outage clears all.
                    let healthy_after = feeds
                        .iter()
                        .enumerate()
                        .filter(|(index, feed)| *index != shard_index && feed.is_healthy())
                        .count();
                    match disconnect_scope(feeds.len(), healthy_after) {
                        DisconnectScope::DegradeToHttp => {
                            account_store.set_live_feed_active(false);
                            clear_shard_observations(
                                shard_index,
                                &ws_shard_by_key,
                                &observed_ws_account_keys,
                                &mut pool_slots,
                            );
                            eprintln!(
                                "WebSocket shard {shard_index} disconnected ({provider}): {reason}; degrading to HTTP snapshots, healthy_shards={healthy_after}"
                            );
                        }
                        DisconnectScope::MarkUncertain => {
                            account_store.mark_uncertain_external(format!(
                                "WebSocket provider {provider} disconnected: {reason}"
                            ));
                            observed_ws_account_keys
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clear();
                            pool_slots.clear();
                            eprintln!(
                                "WebSocket shard disconnected ({provider}): {reason}; pausing route refresh"
                            );
                        }
                    }
                    if let Some(bridge) = &filter_bridge {
                        bridge.on_disconnect();
                    }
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

        // Account payloads also carry slots; fold per-shard heads into the
        // global head (max over healthy shards) once per turn.
        {
            let healthy_flags: Vec<bool> = feeds
                .iter()
                .map(SolanaWebSocketProvider::is_healthy)
                .collect();
            let effective = effective_head_slot(&shard_slot_heads, &healthy_flags);
            if effective > ws_head_slot {
                ws_head_slot = effective;
                last_slot_advance_at = Instant::now();
                slot_stall_warned = false;
            }
        }
        // Check slot stall AFTER draining queued WS events so a healthy
        // stream with pending slot updates is not falsely reported stalled.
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

        // Partial recovery: an uncertain store attempts HTTP watermark
        // recovery immediately (throttled), without waiting for every WS
        // shard/subscription to restore. The watermark fetch enforces
        // Clock slot consistency + head-lag bounds and atomically replaces
        // the store; the success arm below clears the WS-observed epoch,
        // and each route re-validates its own same-provider/same-slot HTTP
        // snapshot before exact quoting. WS-fed live views stay gated on
        // all-shards-confirmed via `live_feed_active` below.
        // F-01: bounded exponential backoff + jitter replaces the fixed 2s
        // synchronized retry. Attempt N waits recovery_backoff(N, jitter)
        // (2s, 4s, 8s, … capped 30s + ≤25% jitter); success resets the
        // schedule. Jitter derives from attempt + a monotonic-ish mix so
        // concurrent processes/shards do not retry in lockstep.
        let recovery_due = should_recover_account_store(account_store.is_uncertain())
            && next_account_store_recovery_at.is_none_or(|next| Instant::now() >= next);
        if recovery_due {
            let recovery_started = Instant::now();
            recovery_attempts_total = recovery_attempts_total.saturating_add(1);
            let mut recovered_slot = None;
            match recover_account_store_watermark(
                &rpc_urls,
                &ws_account_keys,
                &account_store,
                max_staleness_slots,
            ) {
                Ok((anchor_accounts, slot)) => {
                    recovery_last_latency_ms =
                        u64::try_from(recovery_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    recovery_successes_total = recovery_successes_total.saturating_add(1);
                    account_store_recovery_attempt = 0;
                    next_account_store_recovery_at = None;
                    // New epoch: pre-recovery WS payload observations must
                    // not qualify the rebuilt HTTP store as live-observed.
                    // (Disconnect paths clear these too; recovery does it
                    // explicitly so partial recovery cannot resurrect them.)
                    observed_ws_account_keys
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    pool_slots.clear();
                    account_store.set_live_feed_active(all_feeds_healthy && !watch_expired);
                    recovered_slot = Some(slot);
                    eprintln!(
                        "AccountStore watermark recovered from coherent HTTP anchor snapshot: anchor_accounts={anchor_accounts}, slot={slot}, live_ws_active={}",
                        all_feeds_healthy && !watch_expired
                    );
                }
                Err(error) => {
                    // Typed, counted, single-line (F-01): the snapshot layer
                    // classifies each probe; here we only tally + schedule.
                    for class in &error.classes {
                        recovery_failure_class_counts[class.index()] =
                            recovery_failure_class_counts[class.index()].saturating_add(1);
                    }
                    recovery_last_latency_ms =
                        u64::try_from(recovery_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let jitter_per_mille = (account_store_recovery_attempt as u64)
                        .wrapping_mul(2_654_435_761)
                        .wrapping_add(
                            u64::try_from(recovery_started.elapsed().as_nanos())
                                .unwrap_or_default(),
                        )
                        % 1_000;
                    let delay = recovery_backoff(account_store_recovery_attempt, jitter_per_mille);
                    account_store_recovery_attempt =
                        account_store_recovery_attempt.saturating_add(1);
                    next_account_store_recovery_at = Some(Instant::now() + delay);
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
            // Cumulative WS counters (survive reconnects) + lifecycle gauges.
            // The confirmed gauge alone is zeroed on every teardown, which is
            // what made accepted/confirmed reports undiagnosable; emit both.
            let ws_acks_cumulative: u64 = feeds
                .iter()
                .map(|feed| feed.metrics_snapshot().subscription_acks)
                .sum();
            let ws_ack_timeouts_cumulative: u64 = feeds
                .iter()
                .map(|feed| feed.metrics_snapshot().ack_timeouts)
                .sum();
            let ws_sub_failures_cumulative: u64 = feeds
                .iter()
                .map(|feed| feed.metrics_snapshot().subscription_failures)
                .sum();
            let ws_reconnects_cumulative: u64 = feeds
                .iter()
                .map(|feed| feed.metrics_snapshot().reconnects)
                .sum();
            let ws_lifecycle_pending: usize = feeds
                .iter()
                .map(|feed| feed.subscription_lifecycle_snapshot().pending)
                .sum();
            let ws_lifecycle_confirmed: usize = feeds
                .iter()
                .map(|feed| feed.subscription_lifecycle_snapshot().confirmed)
                .sum();
            let ws_lifecycle_healthy: usize = feeds
                .iter()
                .map(|feed| {
                    feed.subscription_lifecycle_snapshot()
                        .healthy_first_notification
                })
                .sum();
            let ws_confirmed_gauge: usize = feeds
                .iter()
                .map(SolanaWebSocketProvider::confirmed_subscription_count)
                .sum();
            let ws_subscription_diagnosis = subscription_health_diagnosis(
                ws_account_keys.len(),
                ws_confirmed_gauge,
                ws_acks_cumulative,
                ws_ack_timeouts_cumulative,
                ws_lifecycle_healthy,
            );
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
                    "filter_precheck_skipped": filter_precheck_skipped,
                    "filter_precheck_passed": filter_precheck_passed,
                    "ws_account_subscription_requests_accepted": ws_account_keys.len(),
                    "ws_account_subscriptions_confirmed": feeds
                        .iter()
                        .map(SolanaWebSocketProvider::confirmed_subscription_count)
                        .sum::<usize>(),
                    "ws_account_subscription_acks": ws_acks_cumulative,
                    "ws_route_trigger_events": ws_route_trigger_events,
                    "routes_marked_dirty": ws_routes_marked_dirty,
                    "coalesced_dirty_marks": ws_coalesced_dirty_marks,
                    "dirty_routes": dirty_routes.len(),
                    "in_flight_routes": in_flight_routes.len(),
                    "quote_worker_queued_jobs": quote_workers.queued_jobs(),
                    "quote_worker_queued_results": quote_workers.queued_results(),
                    "quote_jobs_submitted": quote_jobs_submitted,
                    "quote_queue_full_events": quote_queue_full_events,
                    "quote_inflight_stalled_recovered": quote_inflight_stalled_recovered,
                    "scheduler_dedup_inflight_skips": scheduler_dedup_inflight_skips,
                    "quote_queue_wait_sample_count": quote_queue_wait_samples_us.len(),
                    "quote_queue_wait_p50_us": latency_percentile_us(&quote_queue_wait_samples_us, 50),
                    "quote_queue_wait_p95_us": latency_percentile_us(&quote_queue_wait_samples_us, 95),
                    "quote_queue_wait_p99_us": latency_percentile_us(&quote_queue_wait_samples_us, 99),
                    "quote_scheduler_wait_p50_us": latency_percentile_us(&quote_scheduler_wait_samples_us, 50),
                    "quote_scheduler_wait_p95_us": latency_percentile_us(&quote_scheduler_wait_samples_us, 95),
                    "quote_scheduler_wait_p99_us": latency_percentile_us(&quote_scheduler_wait_samples_us, 99),
                    "quote_scheduler": quote_scheduler.summary(),
                    "candidate_lifecycle": candidate_lifecycle.summary(),
                    "discovery_funnel_pools": discovery_funnel.to_json(),
                    "pool_retention": pool_retention.summary(
                        pools.len(),
                        ws_pool_accounts_with_update.len(),
                        discovery_funnel.unknown_vault_pools.len()
                            + exact_evaluations
                                .iter()
                                .filter(|evaluation| {
                                    evaluation.get("status").and_then(Value::as_str)
                                        == Some("awaiting_exact_quote")
                                })
                                .count(),
                    ),
                    "ws_subscription_acks_cumulative": ws_acks_cumulative,
                    "ws_subscription_ack_timeouts_cumulative": ws_ack_timeouts_cumulative,
                    "ws_subscription_failures_cumulative": ws_sub_failures_cumulative,
                    "ws_reconnects_cumulative": ws_reconnects_cumulative,
                    "ws_subscriptions_pending": ws_lifecycle_pending,
                    "ws_subscriptions_confirmed_acked": ws_lifecycle_confirmed,
                    "ws_subscriptions_healthy_first_notification": ws_lifecycle_healthy,
                    "ws_subscription_health": ws_subscription_diagnosis,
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
        let harvest_started_at = Instant::now();
        let mut harvested_any = false;
        let mut evaluated_batch = Vec::new();
        while let Ok(result) = quote_workers.try_result() {
            harvested_any = true;
            in_flight_routes.remove(&result.route_index);
            in_flight_since.remove(&result.route_index);
            if quote_queue_wait_samples_us.len() >= 4_096 {
                quote_queue_wait_samples_us.drain(..2_048);
            }
            quote_queue_wait_samples_us.push(result.queue_wait_us);
            if quote_scheduler_wait_samples_us.len() >= 4_096 {
                quote_scheduler_wait_samples_us.drain(..2_048);
            }
            quote_scheduler_wait_samples_us.push(result.scheduler_wait_us);
            if result
                .evaluation
                .get("quote_slot")
                .and_then(Value::as_u64)
                .is_some()
                && result
                    .evaluation
                    .get("all_quote_accounts_same_slot")
                    .and_then(Value::as_bool)
                    == Some(true)
            {
                curated_snapshots_completed_routes.insert(result.route_index);
            }
            if let Some(candidate) = candidates.get(result.route_index) {
                quote_scheduler.record_completion_classified(
                    DexFamily::of(candidate),
                    MarketPairKey::of(candidate),
                    result.duration_us,
                    result.queue_wait_us,
                    result.fast_reject,
                );
            }
            let result_quote_slot = result.evaluation.get("quote_slot").and_then(Value::as_u64);
            let result_accounts_same_slot = result
                .evaluation
                .get("all_quote_accounts_same_slot")
                .and_then(Value::as_bool);
            let result_snapshot_certified = result
                .evaluation
                .get("snapshot_certified")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result_freshness = quote_result_freshness_with_certification(
                &route_revisions,
                &route_latest_update_slots,
                result.route_index,
                result.revision,
                result_quote_slot,
                result_accounts_same_slot,
                result_snapshot_certified,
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
                    QuoteResultFreshness::CertifiedImmutableSnapshot => {
                        quote_results_accepted_by_certified_snapshot =
                            quote_results_accepted_by_certified_snapshot.saturating_add(1);
                        super::super::immutable_snapshot::global_phase8_metrics()
                            .record_revision_advanced_after_capture();
                    }
                }
                // A changed revision is accepted only after a strictly newer
                // coherent HTTP snapshot includes the latest WS dependency state.
                dirty_routes.remove(&result.route_index);
                stale_quote_routes.remove(&result.route_index);
                if result_snapshot_certified {
                    candidate_lifecycle.note_snapshot_captured(result.route_index);
                    candidate_lifecycle.note_snapshot_certified(result.route_index);
                }
                candidate_lifecycle.note_phase(
                    result.route_index,
                    lifecycle_phase_for_evaluation(&result.evaluation),
                );
                harvest_accounting.note_harvested_accepted(
                    result.route_index,
                    result.revision,
                    &result.evaluation,
                );
                // Phase 19 route outcome feedback: gently deprioritize routes
                // hitting structural/data blockers so healthy candidates quote
                // first; clear penalty once an exact quote succeeds.
                match result
                    .evaluation
                    .get("rejection_code")
                    .and_then(Value::as_str)
                {
                    Some(
                        "snapshot_missing_account"
                        | "insufficient_liquidity"
                        | "no_initialized_tick_in_range"
                        | "insufficient_bin_array_coverage",
                    ) => {
                        quote_scheduler.note_route_failure_penalty(result.route_index);
                    }
                    _ if result
                        .evaluation
                        .get("gross_profit_raw")
                        .is_some_and(|v| !v.is_null()) =>
                    {
                        quote_scheduler.clear_route_failure_penalty(result.route_index);
                    }
                    _ => {}
                }
                if opportunity_recorder.is_enabled() {
                    if let Some(candidate) = candidates.get(result.route_index) {
                        let dex_seq: Vec<String> = candidate
                            .route_dexes
                            .iter()
                            .map(|d| (*d).to_string())
                            .collect();
                        let pool_seq: Vec<Pubkey> =
                            candidate.route_hops.iter().map(|h| h.pool).collect();
                        let route_id = super::super::opportunity_recorder::compute_route_id(
                            &dex_seq,
                            &pool_seq,
                            &candidate.flash_reserve,
                            candidate.route_hops.len(),
                        );
                        let snap_slot = result
                            .evaluation
                            .get("snapshot_slot")
                            .and_then(Value::as_u64);
                        let opp_id = super::super::opportunity_recorder::compute_opportunity_id(
                            &route_id,
                            Some(result.revision),
                            snap_slot,
                        );
                        let status = result
                            .evaluation
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let gross = result.evaluation.get("gross_profit_raw").and_then(|v| {
                            v.as_str()
                                .and_then(|s| s.parse::<i128>().ok())
                                .or_else(|| v.as_i64().map(i128::from))
                        });
                        let net = result.evaluation.get("net_profit_raw").and_then(|v| {
                            v.as_str()
                                .and_then(|s| s.parse::<i128>().ok())
                                .or_else(|| v.as_i64().map(i128::from))
                        });
                        let costs_complete = result
                            .evaluation
                            .get("costs_complete")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let incomplete_reasons: Vec<String> = result
                            .evaluation
                            .get("typed_costs_incomplete_reasons")
                            .or_else(|| result.evaluation.get("costs_incomplete_reasons"))
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToOwned::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let kind = if net.is_some_and(|n| n > 0) && costs_complete {
                            super::super::opportunity_recorder::OpportunityEventKind::OpportunityQualified
                        } else if status == "quoted" || gross.is_some() {
                            super::super::opportunity_recorder::OpportunityEventKind::ExactQuoteCompleted
                        } else {
                            super::super::opportunity_recorder::OpportunityEventKind::ExactQuoteRejected
                        };
                        let rejection_reason = result
                            .evaluation
                            .get("rejection_code")
                            .and_then(Value::as_str)
                            .or_else(|| result.evaluation.get("reason").and_then(Value::as_str))
                            .map(ToOwned::to_owned);
                        opportunity_recorder.record(
                            super::super::opportunity_recorder::OpportunityEvent {
                                schema_version: String::new(),
                                seq: 0,
                                unix_ns: 0,
                                kind,
                                route_id,
                                opportunity_id: opp_id,
                                hop_count: candidate.route_hops.len(),
                                dex_sequence: dex_seq,
                                pool_sequence: pool_seq.iter().map(ToString::to_string).collect(),
                                // Phase 21 P1-7: populate the token path from
                                // the route hops (was always empty).
                                token_path: {
                                    let mut path =
                                        Vec::with_capacity(candidate.route_hops.len() + 1);
                                    if let Some(first) = candidate.route_hops.first() {
                                        path.push(first.direction.input_mint.to_string());
                                    }
                                    for hop in &candidate.route_hops {
                                        path.push(hop.direction.output_mint.to_string());
                                    }
                                    path
                                },
                                snapshot_slot: snap_slot,
                                route_revision: Some(result.revision),
                                candidate_input_raw: result
                                    .evaluation
                                    .get("loan_amount_raw")
                                    .and_then(|v| {
                                        v.as_u64()
                                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                    }),
                                // Phase 21 P1-7: read the keys evaluation
                                // actually emits (`optimal_loan_amount_raw` /
                                // `selected_candidate_loan_amount_raw`,
                                // `output_raw`, `route_price_impact_bps`).
                                // The optimized amount must NOT silently fall
                                // back to `loan_amount_raw` (the evaluated
                                // plan amount) — the two fields stay distinct.
                                optimized_loan_raw: result
                                    .evaluation
                                    .get("optimal_loan_amount_raw")
                                    .or_else(|| {
                                        result.evaluation.get("selected_candidate_loan_amount_raw")
                                    })
                                    .and_then(|v| {
                                        v.as_u64()
                                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                    }),
                                exact_output_raw: result
                                    .evaluation
                                    .get("output_raw")
                                    .or_else(|| result.evaluation.get("amount_out_raw"))
                                    .and_then(|v| {
                                        v.as_u64()
                                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                    }),
                                gross_profit_raw: gross,
                                net_profit_raw: net,
                                price_impact_bps: result
                                    .evaluation
                                    .get("route_price_impact_bps")
                                    .or_else(|| result.evaluation.get("max_price_impact_bps"))
                                    .and_then(Value::as_u64)
                                    .and_then(|v| u32::try_from(v).ok()),
                                fee_breakdown: Some(
                                    super::super::opportunity_recorder::FeeBreakdownRecord {
                                        costs_complete,
                                        incomplete_reasons,
                                        base_fee_lamports: result
                                            .evaluation
                                            .get("base_fee_lamports")
                                            .and_then(Value::as_u64),
                                        priority_fee_lamports: result
                                            .evaluation
                                            .get("priority_fee_lamports")
                                            .and_then(Value::as_u64),
                                        jito_tip_lamports: result
                                            .evaluation
                                            .get("jito_tip_lamports")
                                            .and_then(Value::as_u64),
                                        kamino_fee_raw: result
                                            .evaluation
                                            .get("flash_loan_fee_raw")
                                            .and_then(Value::as_u64),
                                        // Phase 21 P1-7: evaluation emits the
                                        // total inside `fee_snapshot`.
                                        total_costs_lamports: result
                                            .evaluation
                                            .get("fee_snapshot")
                                            .and_then(|snapshot| snapshot.get("total_lamports"))
                                            .and_then(Value::as_u64)
                                            .or_else(|| {
                                                result
                                                    .evaluation
                                                    .get("total_costs_lamports")
                                                    .and_then(Value::as_u64)
                                            }),
                                    },
                                ),
                                stage_latency_us: Some(result.duration_us),
                                rejection_reason,
                                stale_classification: None,
                                source: Some("scan_multi".to_string()),
                            },
                        );
                    }
                }
                // Retention: pools in any positive-net accepted route are
                // previously-profitable (survives later invalidation).
                if result
                    .evaluation
                    .get("net_profit_raw")
                    .and_then(Value::as_str)
                    .and_then(|text| text.parse::<i128>().ok())
                    .is_some_and(|net| net > 0)
                {
                    if let Some(candidate) = candidates.get(result.route_index) {
                        pool_retention.note_previously_profitable_pools(
                            candidate.route_hops.iter().map(|hop| hop.pool),
                        );
                    }
                }
                evaluated_batch.push((result.route_index, result.evaluation, result.duration_us));
            } else {
                stale_quote_results = stale_quote_results.saturating_add(1);
                let stale_reason_code = result
                    .evaluation
                    .get("rejection_code")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        result
                            .evaluation
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(|r| arb_errors::classify_rejection_text(r).code)
                    })
                    .unwrap_or("revision_advanced");
                harvest_accounting.note_harvested_stale_with_reason(
                    result.route_index,
                    result.revision,
                    stale_reason_code,
                );
                if opportunity_recorder.is_enabled() {
                    if let Some(candidate) = candidates.get(result.route_index) {
                        let dex_seq: Vec<String> = candidate
                            .route_dexes
                            .iter()
                            .map(|d| (*d).to_string())
                            .collect();
                        let pool_seq: Vec<Pubkey> =
                            candidate.route_hops.iter().map(|h| h.pool).collect();
                        let route_id = super::super::opportunity_recorder::compute_route_id(
                            &dex_seq,
                            &pool_seq,
                            &candidate.flash_reserve,
                            candidate.route_hops.len(),
                        );
                        let opp_id = super::super::opportunity_recorder::compute_opportunity_id(
                            &route_id,
                            Some(result.revision),
                            result
                                .evaluation
                                .get("snapshot_slot")
                                .and_then(Value::as_u64),
                        );
                        opportunity_recorder.record(
                            super::super::opportunity_recorder::OpportunityEvent {
                                schema_version: String::new(),
                                seq: 0,
                                unix_ns: 0,
                                kind: super::super::opportunity_recorder::OpportunityEventKind::OpportunityExpired,
                                route_id,
                                opportunity_id: opp_id,
                                hop_count: candidate.route_hops.len(),
                                dex_sequence: dex_seq,
                                pool_sequence: pool_seq.iter().map(ToString::to_string).collect(),
                                token_path: Vec::new(),
                                snapshot_slot: result
                                    .evaluation
                                    .get("snapshot_slot")
                                    .and_then(Value::as_u64),
                                route_revision: Some(result.revision),
                                candidate_input_raw: None,
                                optimized_loan_raw: None,
                                exact_output_raw: None,
                                gross_profit_raw: None,
                                net_profit_raw: None,
                                price_impact_bps: None,
                                fee_breakdown: None,
                                stage_latency_us: Some(result.duration_us),
                                rejection_reason: Some(stale_reason_code.to_string()),
                                stale_classification: Some(stale_reason_code.to_string()),
                                source: Some("scan_multi".to_string()),
                            },
                        );
                    }
                }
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
                    candidate_lifecycle.note_phase(result.route_index, CandidatePhase::Stale);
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
                                candidate_lifecycle
                                    .note_phase(result.route_index, CandidatePhase::Rejected);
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
                    ws_commitment_config,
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
        if harvested_any {
            record_stage_sample("harvest_cpu", harvest_started_at.elapsed());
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

            // Admission: gates first, then scheduler enqueue. Gate skips
            // become explicit deferrals with retry instants (never silent
            // drops); scheduler Full keeps the route and the rest of the
            // batch pending for the next tick.
            let mut admission_full_at: Option<usize> = None;
            for (position, route_index) in dirty.iter().copied().enumerate() {
                let Some(candidate) = candidates.get(route_index).cloned() else {
                    continue;
                };
                if let Some(retry_at) =
                    candidate_dead_pool_retry_at(&candidate, &mut dead_pools, Instant::now())
                {
                    dead_pool_skipped_reevals = dead_pool_skipped_reevals.saturating_add(1);
                    deferred_route_retries.insert(route_index, retry_at);
                    candidate_lifecycle.note_deferred(route_index);
                    continue;
                }
                // P0 prefilter: skip quote dispatch (and its HTTP snapshot
                // fetch) while any hop pool is dirty/stale/skewed on the
                // WS-fed bridge. The route is deferred with a short retry
                // (and re-dirtied by WS updates in the meantime). Bootstrap
                // (bridge not live yet) falls through to the HTTP path.
                if let Some(bridge) = &filter_bridge {
                    if bridge.is_live() {
                        match super::super::filter_gate::precheck_candidate(
                            bridge,
                            &filter_config,
                            &candidate.route_hops,
                        ) {
                            Ok(()) => {
                                filter_precheck_passed = filter_precheck_passed.saturating_add(1);
                            }
                            Err(_reason) => {
                                filter_precheck_skipped = filter_precheck_skipped.saturating_add(1);
                                // WS updates re-dirty the route immediately. Keep a
                                // bounded fallback retry for missed notifications without
                                // cycling every second while the bridge is stale.
                                deferred_route_retries
                                    .insert(route_index, Instant::now() + Duration::from_secs(5));
                                candidate_lifecycle.note_deferred(route_index);
                                continue;
                            }
                        }
                    }
                }
                candidate_lifecycle.note_validated(route_index);
                if in_flight_routes.contains(&route_index) {
                    // A worker already holds this route; harvest freshness
                    // decides whether a re-quote is needed. Counted here,
                    // and the in-flight result still lands — not lost.
                    scheduler_dedup_inflight_skips =
                        scheduler_dedup_inflight_skips.saturating_add(1);
                    continue;
                }
                let revision = route_revisions.get(route_index).copied().unwrap_or(0);
                let evaluation = exact_evaluations.get(route_index);
                let was_awaiting_exact_quote = evaluation
                    .and_then(|value| value.get("status"))
                    .and_then(Value::as_str)
                    == Some("awaiting_exact_quote");
                // Near-profit refreshes (previous quote was non-negative
                // before invalidation) dispatch first; WS-triggered routes
                // next; then refreshes; then first quotes. Liquidity rank
                // and aging break ties inside the scheduler.
                let previous_net_profit_raw: Option<i128> = evaluation
                    .and_then(|value| value.get("stale_previous_quote"))
                    .and_then(|previous| previous.get("net_profit_raw"))
                    .and_then(|value| match value {
                        Value::Number(number) => number
                            .as_i64()
                            .map(i128::from)
                            .or_else(|| number.as_u64().map(i128::from)),
                        Value::String(text) => text.parse::<i128>().ok(),
                        _ => None,
                    });
                let tier = if previous_net_profit_raw.is_some_and(|net| net >= 0) {
                    TIER_NEAR_PROFIT_REFRESH
                } else if event_priority_routes.contains(&route_index) {
                    TIER_WS_TRIGGERED
                } else if evaluation.is_some() && !was_awaiting_exact_quote {
                    TIER_ROUTE_REFRESH
                } else {
                    TIER_FIRST_QUOTE
                };
                // Phase D: priority-market routes must not starve at
                // first-quote tier behind the full universe.
                let tier = if tier > TIER_WS_TRIGGERED
                    && (curated_priority_pool_keys.contains(&candidate.pool_a)
                        || curated_priority_pool_keys.contains(&candidate.pool_b)
                        || candidate
                            .route_hops
                            .iter()
                            .any(|hop| curated_priority_pool_keys.contains(&hop.pool)))
                {
                    TIER_WS_TRIGGERED
                } else {
                    tier
                };
                let bottleneck_rank = candidate.route_ranks.iter().min().copied().unwrap_or(0);
                let latest_update_slot = route_latest_update_slots
                    .get(route_index)
                    .copied()
                    .unwrap_or(0);
                let task_candidate_snapshot = if opportunity_recorder.is_enabled() {
                    Some(candidate.clone())
                } else {
                    None
                };
                let task = QuoteTask {
                    route_index,
                    revision,
                    candidate,
                    submitted_at: Instant::now(),
                    scheduler_wait_us: 0,
                };
                match quote_scheduler.enqueue(
                    task,
                    tier,
                    rank_bucket(bottleneck_rank),
                    latest_update_slot,
                    Instant::now(),
                ) {
                    EnqueueOutcome::Queued | EnqueueOutcome::Coalesced => {
                        curated_queued_routes.insert(route_index);
                        candidate_lifecycle.note_queued(route_index);
                        if let Some(cand_snap) = task_candidate_snapshot {
                            let dex_seq: Vec<String> = cand_snap
                                .route_dexes
                                .iter()
                                .map(|d| (*d).to_string())
                                .collect();
                            let pool_seq: Vec<Pubkey> =
                                cand_snap.route_hops.iter().map(|h| h.pool).collect();
                            let route_id = super::super::opportunity_recorder::compute_route_id(
                                &dex_seq,
                                &pool_seq,
                                &cand_snap.flash_reserve,
                                cand_snap.route_hops.len(),
                            );
                            let opp_id = super::super::opportunity_recorder::compute_opportunity_id(
                                &route_id,
                                Some(revision),
                                None,
                            );
                            opportunity_recorder.record(
                                super::super::opportunity_recorder::OpportunityEvent {
                                    schema_version: String::new(),
                                    seq: 0,
                                    unix_ns: 0,
                                    kind: super::super::opportunity_recorder::OpportunityEventKind::CandidateEnqueued,
                                    route_id,
                                    opportunity_id: opp_id,
                                    hop_count: cand_snap.route_hops.len(),
                                    dex_sequence: dex_seq,
                                    pool_sequence: pool_seq.iter().map(ToString::to_string).collect(),
                                    token_path: Vec::new(),
                                    snapshot_slot: None,
                                    route_revision: Some(revision),
                                    candidate_input_raw: None,
                                    optimized_loan_raw: None,
                                    exact_output_raw: None,
                                    gross_profit_raw: None,
                                    net_profit_raw: None,
                                    price_impact_bps: None,
                                    fee_breakdown: None,
                                    stage_latency_us: None,
                                    rejection_reason: None,
                                    stale_classification: None,
                                    source: Some("scheduler_enqueue".to_string()),
                                },
                            );
                        }
                    }
                    EnqueueOutcome::Full => {
                        quote_queue_full_events = quote_queue_full_events.saturating_add(1);
                        admission_full_at = Some(position);
                        break;
                    }
                }
            }
            if let Some(position) = admission_full_at {
                for pending_route in dirty.iter().skip(position) {
                    if accepting_live_work {
                        dirty_routes.insert(*pending_route);
                        dirty_since
                            .entry(*pending_route)
                            .or_insert_with(Instant::now);
                    } else {
                        post_deadline_retry_routes.insert(*pending_route);
                    }
                    candidate_lifecycle.note_validated(*pending_route);
                }
            }
            // Dispatch: submit scheduler winners to the worker pool while
            // the adaptive window has room. Expired/obsolete pops never
            // reach workers (no RPC spent); their routes are re-dirtied
            // for a fresh admission with current candidate state.
            // Publish current revisions for worker-side cancellation.
            *shared_route_revisions
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = route_revisions.clone();
            // Phase 19: proactively evict TTL-expired entries before dispatch so
            // dead candidates never occupy scheduler capacity or distort wait p95.
            for expired_route in quote_scheduler.sweep_expired(Instant::now()) {
                candidate_lifecycle.note_phase(expired_route, CandidatePhase::QueueExpired);
                harvest_accounting.note_queue_expired();
                if opportunity_recorder.is_enabled() {
                    if let Some(cand_snap) = candidates.get(expired_route) {
                        let dex_seq: Vec<String> = cand_snap
                            .route_dexes
                            .iter()
                            .map(|d| (*d).to_string())
                            .collect();
                        let pool_seq: Vec<Pubkey> =
                            cand_snap.route_hops.iter().map(|h| h.pool).collect();
                        let route_id = super::super::opportunity_recorder::compute_route_id(
                            &dex_seq,
                            &pool_seq,
                            &cand_snap.flash_reserve,
                            cand_snap.route_hops.len(),
                        );
                        let rev = route_revisions.get(expired_route).copied().unwrap_or(0);
                        let opp_id = super::super::opportunity_recorder::compute_opportunity_id(
                            &route_id,
                            Some(rev),
                            None,
                        );
                        opportunity_recorder.record(
                            super::super::opportunity_recorder::OpportunityEvent {
                                schema_version: String::new(),
                                seq: 0,
                                unix_ns: 0,
                                kind: super::super::opportunity_recorder::OpportunityEventKind::OpportunityExpired,
                                route_id,
                                opportunity_id: opp_id,
                                hop_count: cand_snap.route_hops.len(),
                                dex_sequence: dex_seq,
                                pool_sequence: pool_seq.iter().map(ToString::to_string).collect(),
                                token_path: Vec::new(),
                                snapshot_slot: None,
                                route_revision: Some(rev),
                                candidate_input_raw: None,
                                optimized_loan_raw: None,
                                exact_output_raw: None,
                                gross_profit_raw: None,
                                net_profit_raw: None,
                                price_impact_bps: None,
                                fee_breakdown: None,
                                stage_latency_us: None,
                                rejection_reason: Some("scheduler_ttl_expired".to_string()),
                                stale_classification: Some("queue_expired".to_string()),
                                source: Some("scheduler_sweep".to_string()),
                            },
                        );
                    }
                }
                if accepting_live_work {
                    dirty_routes.insert(expired_route);
                    dirty_since
                        .entry(expired_route)
                        .or_insert_with(Instant::now);
                } else {
                    post_deadline_retry_routes.insert(expired_route);
                }
            }
            while quote_scheduler.can_dispatch() {
                match quote_scheduler.pop_next(Instant::now(), &route_revisions, &in_flight_routes)
                {
                    PopOutcome::Empty => break,
                    PopOutcome::Expired { route_index } => {
                        candidate_lifecycle.note_phase(route_index, CandidatePhase::QueueExpired);
                        harvest_accounting.note_queue_expired();
                        if accepting_live_work {
                            dirty_routes.insert(route_index);
                            dirty_since.entry(route_index).or_insert_with(Instant::now);
                        } else {
                            post_deadline_retry_routes.insert(route_index);
                        }
                    }
                    PopOutcome::Obsolete { route_index } => {
                        candidate_lifecycle.note_phase(route_index, CandidatePhase::Stale);
                        if accepting_live_work {
                            dirty_routes.insert(route_index);
                            dirty_since.entry(route_index).or_insert_with(Instant::now);
                        } else {
                            post_deadline_retry_routes.insert(route_index);
                        }
                    }
                    PopOutcome::Dispatched(mut dispatch) => {
                        let route_index = dispatch.task.route_index;
                        let dispatch_revision = dispatch.task.revision;
                        dispatch.task.submitted_at = Instant::now();
                        // Clone for submission so a Full channel can return
                        // the original dispatch to the scheduler untouched.
                        let submission = dispatch.task.clone();
                        match quote_workers.try_submit(submission) {
                            Ok(()) => {
                                harvest_accounting.note_dispatched(route_index, dispatch_revision);
                                if opportunity_recorder.is_enabled() {
                                    let cand_snap = &dispatch.task.candidate;
                                    let dex_seq: Vec<String> = cand_snap
                                        .route_dexes
                                        .iter()
                                        .map(|d| (*d).to_string())
                                        .collect();
                                    let pool_seq: Vec<Pubkey> =
                                        cand_snap.route_hops.iter().map(|h| h.pool).collect();
                                    let route_id =
                                        super::super::opportunity_recorder::compute_route_id(
                                            &dex_seq,
                                            &pool_seq,
                                            &cand_snap.flash_reserve,
                                            cand_snap.route_hops.len(),
                                        );
                                    let opp_id =
                                        super::super::opportunity_recorder::compute_opportunity_id(
                                            &route_id,
                                            Some(dispatch_revision),
                                            None,
                                        );
                                    opportunity_recorder.record(
                                        super::super::opportunity_recorder::OpportunityEvent {
                                            schema_version: String::new(),
                                            seq: 0,
                                            unix_ns: 0,
                                            kind: super::super::opportunity_recorder::OpportunityEventKind::CandidateDispatched,
                                            route_id,
                                            opportunity_id: opp_id,
                                            hop_count: cand_snap.route_hops.len(),
                                            dex_sequence: dex_seq,
                                            pool_sequence: pool_seq
                                                .iter()
                                                .map(ToString::to_string)
                                                .collect(),
                                            token_path: Vec::new(),
                                            snapshot_slot: None,
                                            route_revision: Some(dispatch_revision),
                                            candidate_input_raw: None,
                                            optimized_loan_raw: None,
                                            exact_output_raw: None,
                                            gross_profit_raw: None,
                                            net_profit_raw: None,
                                            price_impact_bps: None,
                                            fee_breakdown: None,
                                            stage_latency_us: Some(dispatch.task.scheduler_wait_us),
                                            rejection_reason: None,
                                            stale_classification: None,
                                            source: Some("scheduler_dispatch".to_string()),
                                        },
                                    );
                                }
                                let was_awaiting_exact_quote = exact_evaluations
                                    .get(route_index)
                                    .and_then(|value| value.get("status"))
                                    .and_then(Value::as_str)
                                    == Some("awaiting_exact_quote");
                                in_flight_routes.insert(route_index);
                                in_flight_since.insert(route_index, Instant::now());
                                curated_dispatched_routes.insert(route_index);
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
                            Err(QuoteSubmitError::Full(full_route_index)) => {
                                debug_assert_eq!(full_route_index, route_index);
                                quote_queue_full_events = quote_queue_full_events.saturating_add(1);
                                quote_scheduler.requeue(*dispatch);
                                break;
                            }
                            Err(QuoteSubmitError::Disconnected(disconnected_route_index)) => {
                                debug_assert_eq!(disconnected_route_index, route_index);
                                quote_scheduler.requeue(*dispatch);
                                return Err("quote worker pool disconnected unexpectedly".into());
                            }
                        }
                    }
                }
            }
        }

        if dirty_routes.is_empty()
            && in_flight_routes.is_empty()
            && stale_quote_routes.is_empty()
            && post_deadline_retry_routes.is_empty()
            && deferred_route_retries.is_empty()
            && quote_scheduler.pending_count() == 0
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
    // Cumulative counters + lifecycle gauges for the final report. The
    // confirmed value above is an instantaneous gauge (zeroed on every
    // teardown); these fields keep a zero gauge diagnosable after the fact.
    let ws_subscription_acks_cumulative_final: u64 = feeds
        .iter()
        .map(|feed| feed.metrics_snapshot().subscription_acks)
        .sum();
    let ws_subscription_ack_timeouts_final: u64 = feeds
        .iter()
        .map(|feed| feed.metrics_snapshot().ack_timeouts)
        .sum();
    let ws_subscription_failures_final: u64 = feeds
        .iter()
        .map(|feed| feed.metrics_snapshot().subscription_failures)
        .sum();
    let ws_reconnects_final: u64 = feeds
        .iter()
        .map(|feed| feed.metrics_snapshot().reconnects)
        .sum();
    let ws_lifecycle_pending_final: usize = feeds
        .iter()
        .map(|feed| feed.subscription_lifecycle_snapshot().pending)
        .sum();
    let ws_lifecycle_confirmed_final: usize = feeds
        .iter()
        .map(|feed| feed.subscription_lifecycle_snapshot().confirmed)
        .sum();
    let ws_lifecycle_healthy_final: usize = feeds
        .iter()
        .map(|feed| {
            feed.subscription_lifecycle_snapshot()
                .healthy_first_notification
        })
        .sum();
    let ws_subscription_health_final = subscription_health_diagnosis(
        ws_account_subscription_requests_accepted,
        ws_account_subscriptions_confirmed,
        ws_subscription_acks_cumulative_final,
        ws_subscription_ack_timeouts_final,
        ws_lifecycle_healthy_final,
    );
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
    put!(
        "route_discovery_accounting",
        serde_json::json!({
            "pools_input": route_discovery_accounting.pools_input,
            "pools_in_graph": route_discovery_accounting.pools_in_graph,
            "pairs_in_graph": route_discovery_accounting.pairs_in_graph,
            "routes_2hop_raw": route_discovery_accounting.routes_2hop_raw,
            "routes_3hop_raw": route_discovery_accounting.routes_3hop_raw,
            "candidates_output": route_discovery_accounting.candidates_output,
            "limit_reached": route_discovery_accounting.limit_reached,
            "truncation_reasons": route_discovery_accounting.truncation_reasons,
            "distinct_first_pairs": route_discovery_accounting.routes_per_first_pair.len(),
            "top_first_pair_route_counts": route_discovery_accounting
                .routes_per_first_pair
                .values()
                .copied()
                .collect::<Vec<usize>>(),
            "hop_dex_appearances": route_discovery_accounting.hop_dex_appearances,
        })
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
    put!(
        "quote_stale_revision_cancellations",
        quote_workers.stale_cancellations()
    );
    // Phase B: per-stage snapshot latency (RPC vs CPU stages labelled).
    put!("stage_latency", stage_latency_summary());
    let rpc_summary_json = rpc_concurrency_and_dedup_summary();
    put!("rpc_singleflight_and_concurrency", rpc_summary_json.clone());
    let harvest_summary_json = harvest_accounting.summary(
        quote_workers.jobs_started(),
        quote_workers.jobs_completed(),
        quote_workers.stale_cancellations(),
        candidate_lifecycle.invariant_holds(),
    );
    put!("harvest_accounting", harvest_summary_json);
    let total_rpc_batches = rpc_summary_json
        .get("key_coalescing")
        .and_then(|kc| kc.get("batch_requests"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let unique_keys_requested = rpc_summary_json
        .get("key_coalescing")
        .and_then(|kc| kc.get("unique_account_keys_requested"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let account_level_requests = rpc_summary_json
        .get("key_coalescing")
        .and_then(|kc| kc.get("account_level_requests"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_provider_requests: u64 = rpc_summary_json
        .get("per_provider")
        .and_then(Value::as_object)
        .map(|map| {
            map.values()
                .filter_map(|v| v.get("requests_issued").and_then(Value::as_u64))
                .sum()
        })
        .unwrap_or(0);
    let accepted_evals = harvest_accounting.accepted.max(1);
    let completed_exact = harvest_accounting.exact_quote_completed.max(1);
    put!(
        "rpc_efficiency",
        serde_json::json!({
            "total_provider_requests": total_provider_requests,
            "coalescer_batch_requests": total_rpc_batches,
            "unique_account_keys_requested": unique_keys_requested,
            "account_level_requests": account_level_requests,
            "accepted_evaluations": harvest_accounting.accepted,
            "exact_quote_completed": harvest_accounting.exact_quote_completed,
            "rpc_requests_per_accepted_eval_x100": total_provider_requests.saturating_mul(100) / accepted_evals,
            "rpc_requests_per_exact_quote_x100": total_provider_requests.saturating_mul(100) / completed_exact,
            "unique_account_fetches_per_accepted_eval_x100": unique_keys_requested.saturating_mul(100) / accepted_evals,
            "unique_account_fetches_per_exact_quote_x100": unique_keys_requested.saturating_mul(100) / completed_exact,
        })
    );
    put!(
        "worker_utilization",
        serde_json::json!({
            "workers": parallel_reeval_workers,
            "busy_ms": quote_workers.worker_busy_ms(),
            "utilization_permille": quote_workers.worker_utilization_permille(),
        })
    );
    // Phase A: controlled fault-injection record (present only when armed).
    if let Some(cfg) = fault_config {
        put!(
            "fault_injection",
            serde_json::json!({
                "shard": cfg.shard,
                "injected": fault_injected,
                "restored": fault_restored,
                "heads_at_inject": fault_heads_at_inject,
                "heads_at_restore": fault_heads_at_restore,
                "jobs_submitted_at_inject": fault_jobs_at_inject,
                "jobs_submitted_at_restore": fault_jobs_at_restore,
                "exact_reevals_at_inject": fault_reevals_at_inject,
                "exact_reevals_at_restore": fault_reevals_at_restore,
                "store_uncertain_at_restore": fault_uncertain_at_restore,
                "restore_attempts": fault_restore_attempts,
                "store_uncertain_at_end": account_store.is_uncertain(),
                "recovery_attempts": recovery_attempts_total,
                "recovery_successes": recovery_successes_total,
                "shard_healthy_at_end": feeds.iter().map(SolanaWebSocketProvider::is_healthy).collect::<Vec<_>>()
            })
        );
    }
    put!("quote_queue_capacity", configured_quote_queue_capacity());
    put!(
        "quote_results_accepted_by_revision",
        quote_results_accepted_by_revision
    );
    put!(
        "quote_results_accepted_by_newer_snapshot_slot",
        quote_results_accepted_by_newer_snapshot_slot
    );
    put!(
        "quote_results_accepted_by_certified_snapshot",
        quote_results_accepted_by_certified_snapshot
    );
    put!(
        "phase8_immutable_snapshot_metrics",
        super::super::immutable_snapshot::global_phase8_metrics().summary()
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
    // F-01 recovery accounting: typed failure-class counters (transport,
    // 429, 403, cooldown, slot lag, clock decode, timeout, no provider),
    // attempts/successes, last probe latency, and per-shard slot heads.
    put!(
        "account_store_recovery",
        serde_json::json!({
            "attempts": recovery_attempts_total,
            "successes": recovery_successes_total,
            "last_latency_ms": recovery_last_latency_ms,
            "failure_class_counts": {
                "transport_error": recovery_failure_class_counts[RecoveryFailureClass::TransportError.index()],
                "http_429": recovery_failure_class_counts[RecoveryFailureClass::RateLimited429.index()],
                "http_403": recovery_failure_class_counts[RecoveryFailureClass::Forbidden403.index()],
                "provider_cooldown": recovery_failure_class_counts[RecoveryFailureClass::ProviderCooldown.index()],
                "slot_lag": recovery_failure_class_counts[RecoveryFailureClass::SlotLag.index()],
                "clock_decode_failure": recovery_failure_class_counts[RecoveryFailureClass::ClockDecodeFailure.index()],
                "timeout": recovery_failure_class_counts[RecoveryFailureClass::Timeout.index()],
                "no_available_provider": recovery_failure_class_counts[RecoveryFailureClass::NoAvailableProvider.index()]
            },
            "shard_slot_heads": shard_slot_heads,
            "shard_healthy": feeds.iter().map(SolanaWebSocketProvider::is_healthy).collect::<Vec<_>>(),
            "ws_head_slot": ws_head_slot
        })
    );
    // F-03 / Phase-4 12-metric per-market funnel (explicit state per curated
    // market; emitted only in curated mode so default reports are unchanged).
    if curated_markets_enabled() {
        let curated_ws_confirmed = !feeds.is_empty()
            && feeds
                .iter()
                .zip(feed_shard_sizes.iter())
                .all(|(feed, size)| {
                    feed.is_healthy() && feed.confirmed_subscription_count() == *size
                });
        let observed_snapshot: HashSet<Pubkey> = observed_ws_account_keys
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let funnels = build_market_funnels_v2(&CuratedFunnelInputs {
            pre_hygiene_pools: &pre_hygiene_pools,
            hygiene_dropped: &curated_hygiene_dropped,
            eligible_pools: &pools,
            pre_spot_candidates: &pre_spot_candidates,
            spot_rejected_candidates: &spot_rejected_candidates,
            candidates: &candidates,
            evaluations: &exact_evaluations,
            queued_routes: &curated_queued_routes,
            dispatched_routes: &curated_dispatched_routes,
            snapshots_completed_routes: &curated_snapshots_completed_routes,
            subscribed_keys: &subscribed_keys,
            observed_keys: &observed_snapshot,
            ws_confirmed: curated_ws_confirmed,
            provenance: curated_refresh_provenance.as_deref(),
        });
        put!("curated_market_funnel", funnels);
    }
    put!(
        "stage0_mint_hygiene",
        mint_hygiene_summary.as_json(schedulable_route_count)
    );
    put!(
        "route_quote_scheduling",
        serde_json::json!({
            "mode": "bounded_priority_scheduler_with_persistent_bounded_workers",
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
            "worker_completion_channel": "bounded_drained_each_event_loop_turn",
            "scheduler": quote_scheduler.summary(),
            "candidate_lifecycle": candidate_lifecycle.summary(),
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
    // D4: live-fee distribution over the reserve set used for filtering
    // (most recent `select_active_kamino_reserves` call); see
    // `KaminoFlashFeeDistribution` for population semantics.
    put!("kamino_flash_fee_sf", kamino_flash_fee_sf.as_json());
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
    // Cumulative server ACKs (all sessions). Previously this field aliased
    // the instantaneous confirmed gauge, which reads zero whenever the
    // sample lands mid-reconnect — indistinguishable from a real ACK
    // failure. The gauge remains `ws_account_subscriptions_confirmed`.
    put!(
        "ws_account_subscription_acks",
        ws_subscription_acks_cumulative_final
    );
    put!(
        "ws_subscription_ack_timeouts_cumulative",
        ws_subscription_ack_timeouts_final
    );
    put!(
        "ws_subscription_failures_cumulative",
        ws_subscription_failures_final
    );
    put!("ws_reconnects_cumulative", ws_reconnects_final);
    put!("ws_subscriptions_pending", ws_lifecycle_pending_final);
    put!(
        "ws_subscriptions_confirmed_acked",
        ws_lifecycle_confirmed_final
    );
    put!(
        "ws_subscriptions_healthy_first_notification",
        ws_lifecycle_healthy_final
    );
    put!("ws_subscription_health", ws_subscription_health_final);
    put!("quote_queue_full_events", quote_queue_full_events);
    put!(
        "quote_inflight_stalled_recovered",
        quote_inflight_stalled_recovered
    );
    put!(
        "scheduler_dedup_inflight_skips",
        scheduler_dedup_inflight_skips
    );
    put!(
        "deferred_route_retries_remaining",
        deferred_route_retries.len()
    );
    put!(
        "quote_queue_wait_p50_us",
        latency_percentile_us(&quote_queue_wait_samples_us, 50)
    );
    put!(
        "quote_queue_wait_p95_us",
        latency_percentile_us(&quote_queue_wait_samples_us, 95)
    );
    put!(
        "quote_queue_wait_p99_us",
        latency_percentile_us(&quote_queue_wait_samples_us, 99)
    );
    put!(
        "quote_scheduler_wait_p50_us",
        latency_percentile_us(&quote_scheduler_wait_samples_us, 50)
    );
    put!(
        "quote_scheduler_wait_p95_us",
        latency_percentile_us(&quote_scheduler_wait_samples_us, 95)
    );
    put!(
        "quote_scheduler_wait_p99_us",
        latency_percentile_us(&quote_scheduler_wait_samples_us, 99)
    );
    put!("quote_scheduler", quote_scheduler.summary());
    put!("candidate_lifecycle", candidate_lifecycle.summary());
    put!("discovery_funnel_pools", discovery_funnel.to_json());
    put!(
        "pool_retention",
        pool_retention.summary(
            pools.len(),
            ws_pool_accounts_with_update.len(),
            discovery_funnel.unknown_vault_pools.len()
                + exact_evaluations
                    .iter()
                    .filter(|evaluation| {
                        evaluation.get("status").and_then(Value::as_str)
                            == Some("awaiting_exact_quote")
                    })
                    .count(),
        )
    );
    put!(
        "spot_screen",
        serde_json::json!({
            "unique_pools_considered": spot_summary_state.unique_pools_considered,
            "hydrated_pools": spot_summary_state.hydrated_pools,
            "routes_total": spot_summary_state.routes_total,
            "pass": spot_summary_state.prefilter_passed,
            "reject_negative_spread": spot_summary_state.prefilter_rejected,
            "unknown": spot_summary_state.prefilter_unknown,
            "elapsed_us": spot_summary_state.elapsed_us,
        })
    );
    put!("rescan_new_routes_total", rescan_new_routes_total);
    put!(
        "rescan_duplicate_candidates_skipped",
        rescan_duplicate_candidates_skipped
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
    put!(
        "quote_stale_revision_cancellations",
        quote_workers.stale_cancellations()
    );
    // Phase B: per-stage snapshot latency (RPC vs CPU stages labelled).
    put!("stage_latency", stage_latency_summary());
    let rpc_summary_json = rpc_concurrency_and_dedup_summary();
    put!("rpc_singleflight_and_concurrency", rpc_summary_json.clone());
    let harvest_summary_json = harvest_accounting.summary(
        quote_workers.jobs_started(),
        quote_workers.jobs_completed(),
        quote_workers.stale_cancellations(),
        candidate_lifecycle.invariant_holds(),
    );
    put!("harvest_accounting", harvest_summary_json);
    let total_rpc_batches = rpc_summary_json
        .get("key_coalescing")
        .and_then(|kc| kc.get("batch_requests"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let unique_keys_requested = rpc_summary_json
        .get("key_coalescing")
        .and_then(|kc| kc.get("unique_account_keys_requested"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let account_level_requests = rpc_summary_json
        .get("key_coalescing")
        .and_then(|kc| kc.get("account_level_requests"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_provider_requests: u64 = rpc_summary_json
        .get("per_provider")
        .and_then(Value::as_object)
        .map(|map| {
            map.values()
                .filter_map(|v| v.get("requests_issued").and_then(Value::as_u64))
                .sum()
        })
        .unwrap_or(0);
    let accepted_evals = harvest_accounting.accepted.max(1);
    let completed_exact = harvest_accounting.exact_quote_completed.max(1);
    put!(
        "rpc_efficiency",
        serde_json::json!({
            "total_provider_requests": total_provider_requests,
            "coalescer_batch_requests": total_rpc_batches,
            "unique_account_keys_requested": unique_keys_requested,
            "account_level_requests": account_level_requests,
            "accepted_evaluations": harvest_accounting.accepted,
            "exact_quote_completed": harvest_accounting.exact_quote_completed,
            "rpc_requests_per_accepted_eval_x100": total_provider_requests.saturating_mul(100) / accepted_evals,
            "rpc_requests_per_exact_quote_x100": total_provider_requests.saturating_mul(100) / completed_exact,
            "unique_account_fetches_per_accepted_eval_x100": unique_keys_requested.saturating_mul(100) / accepted_evals,
            "unique_account_fetches_per_exact_quote_x100": unique_keys_requested.saturating_mul(100) / completed_exact,
        })
    );
    put!(
        "worker_utilization",
        serde_json::json!({
            "workers": parallel_reeval_workers,
            "busy_ms": quote_workers.worker_busy_ms(),
            "utilization_permille": quote_workers.worker_utilization_permille(),
        })
    );
    // Phase A: controlled fault-injection record (present only when armed).
    if let Some(cfg) = fault_config {
        put!(
            "fault_injection",
            serde_json::json!({
                "shard": cfg.shard,
                "injected": fault_injected,
                "restored": fault_restored,
                "heads_at_inject": fault_heads_at_inject,
                "heads_at_restore": fault_heads_at_restore,
                "jobs_submitted_at_inject": fault_jobs_at_inject,
                "jobs_submitted_at_restore": fault_jobs_at_restore,
                "exact_reevals_at_inject": fault_reevals_at_inject,
                "exact_reevals_at_restore": fault_reevals_at_restore,
                "store_uncertain_at_restore": fault_uncertain_at_restore,
                "restore_attempts": fault_restore_attempts,
                "store_uncertain_at_end": account_store.is_uncertain(),
                "recovery_attempts": recovery_attempts_total,
                "recovery_successes": recovery_successes_total,
                "shard_healthy_at_end": feeds.iter().map(SolanaWebSocketProvider::is_healthy).collect::<Vec<_>>()
            })
        );
    }
    put!("quote_queue_capacity", configured_quote_queue_capacity());
    put!(
        "quote_results_accepted_by_revision",
        quote_results_accepted_by_revision
    );
    put!(
        "quote_results_accepted_by_newer_snapshot_slot",
        quote_results_accepted_by_newer_snapshot_slot
    );
    put!(
        "quote_results_accepted_by_certified_snapshot",
        quote_results_accepted_by_certified_snapshot
    );
    put!(
        "phase8_immutable_snapshot_metrics",
        super::super::immutable_snapshot::global_phase8_metrics().summary()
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
                    serde_json::json!(super::super::snapshot::redact_snapshot_error(reason, ""));
            }
            redacted
        })
        .collect::<Vec<_>>();
    put!("exact_quote_evaluations", redacted_evaluations);
    if std::env::var("SCAN_FEE_DIAGNOSTIC_PROBE").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    }) {
        let mut probe_sets: Vec<Vec<Pubkey>> = Vec::new();
        let mut seen_sets: HashSet<Vec<Pubkey>> = HashSet::new();
        for cand in &candidates {
            let mut keys = Vec::new();
            for hop in &cand.route_hops {
                keys.push(hop.pool);
                if let Some((vx, vy)) = pool_vaults_by_key.get(&hop.pool) {
                    if *vx != Pubkey::default() {
                        keys.push(*vx);
                    }
                    if *vy != Pubkey::default() {
                        keys.push(*vy);
                    }
                }
            }
            keys.push(cand.flash_reserve);
            keys.push(cand.loan_mint);
            keys.sort_unstable();
            keys.dedup();
            if seen_sets.insert(keys.clone()) {
                probe_sets.push(keys);
                if probe_sets.len() >= 5 {
                    break;
                }
            }
        }
        put!(
            "fee_diagnostic_probe",
            crate::scanner::pricing::run_fee_diagnostic_probe(&rpc_urls, &probe_sets)
        );
    }
    // Phase 6: independent fee telemetry is always observable in the report,
    // even when the diagnostic probe itself is disabled.
    put!(
        "priority_fee_telemetry",
        crate::scanner::pricing::priority_fee_telemetry_summary()
    );
    put!(
        "targeted_account_recovery",
        super::super::recovery::global_recovery_telemetry().summary()
    );
    put!(
        "negative_account_cache",
        super::super::recovery::global_negative_cache().summary()
    );
    let recorder_path = opportunity_recorder
        .output_path()
        .map(std::path::PathBuf::from);
    let recorder_summary = opportunity_recorder.flush_and_shutdown();
    put!("opportunity_recorder", recorder_summary);
    if let Some(ref rec_path) = recorder_path {
        if let Ok(events) = super::super::opportunity_recorder::read_events_jsonl(rec_path) {
            let replay = super::super::opportunity_recorder::replay_events(&events);
            put!("opportunity_replay", serde_json::json!(replay));
        }
    }
    {
        let discovered_2hop = candidates
            .iter()
            .filter(|c| c.route_hops.len() == 2)
            .count();
        let discovered_3hop = candidates
            .iter()
            .filter(|c| c.route_hops.len() >= 3)
            .count();
        put!(
            "route_funnel_by_hop_count",
            serde_json::json!({
                "2_hop": {
                    "discovered": discovered_2hop,
                },
                "3_hop": {
                    "discovered": discovered_3hop,
                }
            })
        );
    }
    // Final Phase: independent Account Integrity Auditor, Snapshot Certification,
    // AccountStore ordering stats, and WS subscription registry summary.
    let ordering_stats = account_store.ordering_stats();
    put!(
        "account_store_ordering",
        serde_json::json!({
            "applied_updates": ordering_stats.applied_updates,
            "duplicate_updates_ignored": ordering_stats.duplicate_updates_ignored,
            "out_of_order_updates_ignored": ordering_stats.out_of_order_updates_ignored,
            "fork_rejections": ordering_stats.fork_rejections,
            "cross_provider_conflicts": ordering_stats.cross_provider_conflicts,
        })
    );
    {
        let mut reg_total = 0usize;
        let mut reg_with_binding_id = 0usize;
        let mut reg_with_wire_id = 0usize;
        let mut reg_by_state = std::collections::BTreeMap::<&'static str, usize>::new();
        for feed in &feeds {
            for entry in feed.subscription_registry_entries() {
                reg_total += 1;
                if entry.session_binding_id.is_some() {
                    reg_with_binding_id += 1;
                }
                if entry.wire_subscription_id.is_some() {
                    reg_with_wire_id += 1;
                }
                *reg_by_state.entry(entry.feed_state.as_str()).or_insert(0) += 1;
            }
        }
        put!(
            "ws_subscription_registry_summary",
            serde_json::json!({
                "total_registered": reg_total,
                "with_session_binding_id": reg_with_binding_id,
                "with_wire_subscription_id": reg_with_wire_id,
                "wire_subscription_id_note": "solana_client::nonblocking::pubsub_client hides raw JSON-RPC wire subscription ids; local monotonic session_binding_id tracks each ACKed subscription per session epoch",
                "feed_state_counts": reg_by_state,
            })
        );
    }
    put!(
        "account_integrity_audit",
        super::super::integrity::global_auditor().summary_json()
    );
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
            "quote_queue_full_events": quote_queue_full_events,
            "quote_inflight_stalled_recovered": quote_inflight_stalled_recovered,
            "quote_queue_wait_p95_us": latency_percentile_us(&quote_queue_wait_samples_us, 95),
            "quote_scheduler_wait_p95_us": latency_percentile_us(&quote_scheduler_wait_samples_us, 95),
            "quote_scheduler": quote_scheduler.summary(),
            "candidate_lifecycle": candidate_lifecycle.summary(),
            "ws_subscription_acks_cumulative": ws_subscription_acks_cumulative_final,
            "ws_subscription_ack_timeouts_cumulative": ws_subscription_ack_timeouts_final,
            "ws_subscription_health": ws_subscription_health_final,
            "quote_results_accepted_by_revision": quote_results_accepted_by_revision,
            "quote_results_accepted_by_newer_snapshot_slot": quote_results_accepted_by_newer_snapshot_slot,
            "stale_quote_results_discarded": stale_quote_results,
            "stale_quote_routes_remaining": stale_quote_routes.len(),
            "post_deadline_retry_routes_remaining": post_deadline_retry_routes.len(),
            "post_deadline_retry_attempted_count": post_deadline_retry_attempted.len(),
            "quote_worker_in_flight_routes_at_shutdown": in_flight_routes.len(),
            "websocket_triggered_route_refreshes": websocket_triggered_route_refreshes,
            "dead_pool_skipped_reevals": dead_pool_skipped_reevals,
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
