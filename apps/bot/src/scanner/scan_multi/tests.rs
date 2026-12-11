use super::snapshot::snapshot_batches;
use super::*;

#[test]
fn keeps_more_than_fifty_pools_on_every_dex() {
    let loan = Pubkey::new_from_array([9u8; 32]);
    let mid = Pubkey::new_from_array([8u8; 32]);
    let reserves = HashMap::from([(
        loan,
        LoanReserve {
            key: Pubkey::new_from_array([7u8; 32]),
            mint: loan,
        },
    )]);
    let mut pools = Vec::new();
    for i in 0..51u8 {
        let mut key = [1u8; 32];
        key[0] = i;
        let mut built = pool(Pubkey::new_from_array(key), loan, mid, "Meteora-DLMM");
        built.rank = u128::from(i);
        pools.push(built);
    }
    for i in 0..3u8 {
        let mut key = [2u8; 32];
        key[0] = i;
        let mut built = pool(Pubkey::new_from_array(key), loan, mid, "Raydium-CPMM");
        built.rank = u128::from(100 + i);
        pools.push(built);
    }
    let (kept, _dropped) = select_monitored_pools(pools, &reserves, 200);
    let dlmm = kept
        .iter()
        .filter(|pool| pool.dex == "Meteora-DLMM")
        .count();
    let cpmm = kept
        .iter()
        .filter(|pool| pool.dex == "Raydium-CPMM")
        .count();
    assert_eq!(dlmm, 51);
    assert_eq!(cpmm, 3);
}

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
    let routes = build_candidates(&[dlmm_a, dlmm_b, clmm], &reserves, None);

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
    let routes = build_candidates(&[dlmm.clone(), clmm.clone()], &reserves, None);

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
    assert!(build_candidates(&[only.clone(), only], &reserves, None).is_empty());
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
    assert!(build_candidates(&[only], &reserves, None).is_empty());
}

#[test]
fn routable_pool_selection_prioritizes_multi_pool_pairs_across_all_tokens() {
    let sol = Pubkey::new_unique();
    let token_a = Pubkey::new_unique();
    let token_b = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: Pubkey::new_unique(),
        mint: sol,
    };
    let reserves = HashMap::from([(sol, reserve)]);

    let mut singleton = pool(Pubkey::new_unique(), token_a, token_b, "Meteora-DLMM");
    singleton.rank = 9_999_999;
    let mut pair_leg_1 = pool(Pubkey::new_unique(), sol, token_a, "Meteora-DLMM");
    pair_leg_1.rank = 500;
    let mut pair_leg_2 = pool(Pubkey::new_unique(), sol, token_a, "Raydium-CLMM");
    pair_leg_2.rank = 500;

    let (selected, dropped) = select_monitored_pools(
        vec![singleton, pair_leg_1.clone(), pair_leg_2.clone()],
        &reserves,
        1,
    );
    assert_eq!(dropped, 1);
    assert_eq!(selected.len(), 2);
    assert!(selected.iter().any(|p| p.key == pair_leg_1.key));
    assert!(selected.iter().any(|p| p.key == pair_leg_2.key));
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
fn route_monitor_keys_exclude_the_clock_sysvar() {
    let candidate = Candidate {
        flash_reserve: Pubkey::new_unique(),
        wsol_reserve: Some(Pubkey::new_unique()),
        loan_mint: Pubkey::new_unique(),
        mid_mint: Pubkey::new_unique(),
        pool_a: Pubkey::new_unique(),
        pool_a_dex: "Meteora-DLMM",
        pool_b: Pubkey::new_unique(),
        pool_b_dex: "Raydium-CLMM",
    };
    let discovered_bin_array = Pubkey::new_unique();
    let evaluation = serde_json::json!({
        "status": "quote_rejected",
        "reason": "flash-loan quote failed after DLMM account discovery",
        "monitored_account_keys": [
            discovered_bin_array.to_string(),
            Pubkey::new_unique().to_string(),
            CLOCK_SYSVAR_ID.to_string(),
            "not-a-pubkey"
        ]
    });
    let monitored = route_monitor_keys(&candidate, &evaluation);
    assert!(!monitored.contains(&CLOCK_SYSVAR_ID));
    assert!(monitored.contains(&candidate.wsol_reserve.unwrap()));
    assert!(monitored.contains(&candidate.pool_a));
    assert!(monitored.contains(&candidate.pool_b));
    assert!(monitored.contains(&candidate.flash_reserve));
    assert!(monitored.contains(&candidate.loan_mint));
    assert!(monitored.contains(&candidate.mid_mint));
    assert!(monitored.contains(&discovered_bin_array));
    assert_eq!(monitored.len(), 8);
}

#[test]
fn dirty_budget_keeps_overflowing_routes_dirty_for_the_next_tick() {
    let mut dirty_routes: HashSet<usize> = (0..10).collect();
    let batch = take_dirty_budget(&mut dirty_routes, 3);
    assert_eq!(batch.len(), 3);
    assert_eq!(dirty_routes.len(), 7);
    let mut evaluated = batch.clone();
    evaluated.extend(dirty_routes.iter().copied());
    evaluated.sort_unstable();
    assert_eq!(evaluated, (0..10).collect::<Vec<usize>>());

    let mut small: HashSet<usize> = [1usize, 2].into_iter().collect();
    let mut batch = take_dirty_budget(&mut small, 8);
    batch.sort_unstable();
    assert_eq!(batch, vec![1, 2]);
    assert!(small.is_empty());
}

#[test]
fn route_kind_separates_same_dex_from_cross_dex_two_pool_routes() {
    assert_eq!(
        route_kind("Meteora-DLMM", "Meteora-DLMM"),
        "same-dex-two-pool"
    );
    assert_eq!(
        route_kind("Meteora-DLMM", "Raydium-CLMM"),
        "cross-dex-two-pool"
    );
}

#[test]
fn documented_quotas_match_official_free_tier_limits() {
    let helius = providers::documented_quota("https://mainnet.helius-rpc.com/?api-key=x")
        .expect("helius quota");
    assert_eq!(helius.req_per_sec, 10);
    assert_eq!(helius.ws_connections, Some(5));

    let alchemy = providers::documented_quota("https://solana-mainnet.g.alchemy.com/v2/key")
        .expect("alchemy quota");
    assert_eq!(alchemy.req_per_sec, 15);

    let public =
        providers::documented_quota("https://api.mainnet-beta.solana.com").expect("public quota");
    assert_eq!(public.req_per_sec, 10);

    assert!(providers::documented_quota("https://rpc.example-node.io").is_none());
}

#[test]
fn endpoint_weights_honor_overrides_and_default_unknowns() {
    std::env::set_var(
        "PROVIDER_WEIGHT_OVERRIDES",
        "example-node=7,unknown-provider=0",
    );
    let weights = providers::endpoint_weights(&[
        "https://rpc.example-node.io".to_string(),
        "https://mainnet.helius-rpc.com".to_string(),
        "https://api.mainnet-beta.solana.com".to_string(),
        "https://unknown-provider.io".to_string(),
    ]);
    std::env::remove_var("PROVIDER_WEIGHT_OVERRIDES");
    assert_eq!(weights, vec![7, 10, 10, 0]);
}

#[test]
fn weighted_rotation_visits_endpoints_proportionally_with_integer_math() {
    let mut rotation = providers::WeightedRotation::new(vec![10, 15]);
    let mut counts = [0usize; 2];
    for _ in 0..50 {
        counts[rotation.next()] += 1;
    }
    assert_eq!(counts, [20, 30]);

    let mut rotation = providers::WeightedRotation::new(vec![0, 10]);
    assert_eq!(rotation.next(), 1);
    assert_eq!(rotation.next(), 1);

    let mut rotation = providers::WeightedRotation::new(vec![0, 0]);
    assert_eq!(rotation.next(), 0);
    assert_eq!(rotation.next(), 1);
    assert_eq!(rotation.next(), 0);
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

#[test]
fn bot_and_scanner_paths_achieve_100_case_randomized_parity() {
    use arb_config::RiskConfig;
    use arb_protocol_interface::{FlashLoanTerms, ProtocolQuote};
    use arb_strategy::tx_limits::TxExecutionLimits;
    use arb_strategy::{ArbLoop, ArbPlan, LegDirection};
    use arb_types::{FeeLedger, ProviderId, QuoteProvenance, Slot, SwapForY, UnixTimestampNs};

    let mut state: u64 = 0x5EED_CAFE_BABE_1234;
    let mut next_u64 = || -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state
    };

    let loan_mint = Pubkey::new_unique();
    let mid_mint = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let prov = QuoteProvenance {
        slot: Slot(100),
        provider: ProviderId::new("parity"),
        account_digests: Vec::new(),
        computed_at_ns: UnixTimestampNs(1),
    };

    for _ in 0..100 {
        let slippage = next_u64() % 500;
        let min_profit = i128::from(next_u64() % 10_000);
        let principal = 1_000 + (next_u64() % 1_000_000);
        let fee = 1 + (principal / 1_000);
        let total_repayment = principal + fee;
        let external_cost = next_u64() % 50_000;
        let gross_profit = i128::from(external_cost) + min_profit + i128::from(next_u64() % 50_000);
        let net_profit = gross_profit - i128::from(external_cost);
        let leg_a_out = 1_000 + (next_u64() % 1_000_000);
        let leg_b_out = total_repayment + u64::try_from(gross_profit).unwrap();

        let plan = ArbPlan {
            loop_def: ArbLoop {
                flash_reserve: reserve,
                loan_mint,
                pool_a,
                pool_b,
            },
            loan_amount: principal,
            flash_terms: FlashLoanTerms {
                principal,
                repay_amount: total_repayment,
                origination_fee: fee,
                mint: loan_mint,
                required_accounts: Vec::new(),
                provenance: prov.clone(),
            },
            leg_a: ProtocolQuote {
                amount_out: leg_a_out,
                consumed_input: principal,
                fee: 0,
                protocol_fee: 0,
                creator_fee: 0,
                fee_mint: loan_mint,
                creator_fee_mint: loan_mint,
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                price_impact_bps: None,
                next_initialized_tick: None,
                swap_for_y: SwapForY::X_TO_Y,
                end_bin: None,
                traversed_aux_accounts: Vec::new(),
                required_accounts: Vec::new(),
                provenance: prov.clone(),
            },
            leg_b: ProtocolQuote {
                amount_out: leg_b_out,
                consumed_input: leg_a_out,
                fee: 0,
                protocol_fee: 0,
                creator_fee: 0,
                fee_mint: mid_mint,
                creator_fee_mint: mid_mint,
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                price_impact_bps: None,
                next_initialized_tick: None,
                swap_for_y: SwapForY::Y_TO_X,
                end_bin: None,
                traversed_aux_accounts: Vec::new(),
                required_accounts: Vec::new(),
                provenance: prov.clone(),
            },
            leg_a_direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: loan_mint,
                output_mint: mid_mint,
            },
            leg_b_direction: LegDirection {
                swap_for_y: SwapForY::Y_TO_X,
                input_mint: mid_mint,
                output_mint: loan_mint,
            },
            total_repayment,
            cost_lamports: external_cost,
            gross_profit_raw: gross_profit,
            net_profit_raw: net_profit,
            fee_ledger: FeeLedger::new(),
            provenance: prov.clone(),
        };

        let risk = RiskConfig {
            max_slippage_bps: slippage,
            min_net_profit_raw: min_profit,
            ..RiskConfig::default()
        };
        let bot_limits = TxExecutionLimits::from(&risk);
        let mut scanner_limits = TxExecutionLimits::scanner_defaults();
        scanner_limits.max_slippage_bps = slippage;
        scanner_limits.min_net_profit_raw = min_profit;
        assert_eq!(bot_limits, scanner_limits);
        assert_eq!(
            bot_limits.closing_min_outputs(&plan).unwrap(),
            scanner_limits.closing_min_outputs(&plan).unwrap()
        );
    }
}
