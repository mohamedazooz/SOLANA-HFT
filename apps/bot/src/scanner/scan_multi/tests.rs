use super::snapshot::snapshot_batches;
use super::*;

#[test]
fn two_leg_candidates_deduplicate_reversed_pool_order_for_bellman_search() {
    let loan_mint = Pubkey::new_unique();
    let intermediate_mint = Pubkey::new_unique();
    let reserve_key = Pubkey::new_unique();
    let pools = vec![
        pool(
            Pubkey::new_unique(),
            loan_mint,
            intermediate_mint,
            "Meteora-DLMM",
        ),
        pool(
            Pubkey::new_unique(),
            loan_mint,
            intermediate_mint,
            "Raydium-CLMM",
        ),
    ];
    let reserves = HashMap::from([(
        loan_mint,
        LoanReserve {
            key: reserve_key,
            mint: loan_mint,
            ..LoanReserve::default()
        },
    )]);

    let candidates = build_candidates(&pools, &reserves, None);

    assert_eq!(
        candidates.len(),
        1,
        "Bellman searches both pool orders, so reverse two-pool candidates must not be quoted twice"
    );
    assert_eq!(candidates[0].route_hops.len(), 2);
    assert_eq!(candidates[0].flash_reserve, reserve_key);
    assert_eq!(candidates[0].loan_mint, loan_mint);
}

#[test]
fn two_leg_dedup_keeps_distinct_loan_mints_and_flash_reserves() {
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();
    let pools = vec![
        pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM"),
        pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM"),
    ];
    let reserve_x = Pubkey::new_unique();
    let reserve_y = Pubkey::new_unique();
    let reserves = HashMap::from([
        (
            mint_x,
            LoanReserve {
                key: reserve_x,
                mint: mint_x,
                ..LoanReserve::default()
            },
        ),
        (
            mint_y,
            LoanReserve {
                key: reserve_y,
                mint: mint_y,
                ..LoanReserve::default()
            },
        ),
    ]);

    let candidates = build_candidates(&pools, &reserves, None);

    assert_eq!(
        candidates.len(),
        2,
        "reverse pool ordering is redundant, but each loan mint/reserve is a distinct economic candidate"
    );
    assert!(candidates.iter().any(|candidate| {
        candidate.loan_mint == mint_x && candidate.flash_reserve == reserve_x
    }));
    assert!(candidates.iter().any(|candidate| {
        candidate.loan_mint == mint_y && candidate.flash_reserve == reserve_y
    }));
}

#[test]
fn keeps_more_than_fifty_pools_on_every_dex() {
    let loan = Pubkey::new_from_array([9u8; 32]);
    let mid = Pubkey::new_from_array([8u8; 32]);
    let reserves = HashMap::from([(
        loan,
        LoanReserve {
            key: Pubkey::new_from_array([7u8; 32]),
            mint: loan,
            ..LoanReserve::default()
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
    let (kept, _dropped, _dedupe_dropped) = select_monitored_pools(pools, &reserves, 200);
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

#[test]
fn zero_per_dex_limit_keeps_full_fallback_pool_universe() {
    let pools = vec![
        pool(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            "Meteora-DLMM",
        ),
        pool(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            "Raydium-CPMM",
        ),
    ];

    let (kept, dropped, _dedupe_dropped) = select_monitored_pools(pools, &HashMap::new(), 0);

    assert_eq!(kept.len(), 2, "zero means unlimited, not zero pools");
    assert_eq!(dropped, 0, "fallback pools remain in the graph");
}

#[test]
fn zero_per_dex_limit_keeps_singleton_intermediate_edges_in_the_route_graph() {
    let loan_mint = Pubkey::new_unique();
    let intermediate_a = Pubkey::new_unique();
    let intermediate_b = Pubkey::new_unique();
    let reserves = HashMap::from([(
        loan_mint,
        LoanReserve {
            key: Pubkey::new_unique(),
            mint: loan_mint,
            ..LoanReserve::default()
        },
    )]);
    let pools = vec![
        pool(
            Pubkey::new_unique(),
            loan_mint,
            intermediate_a,
            "Meteora-DLMM",
        ),
        pool(
            Pubkey::new_unique(),
            intermediate_a,
            intermediate_b,
            "Raydium-CLMM",
        ),
        pool(
            Pubkey::new_unique(),
            intermediate_b,
            loan_mint,
            "Raydium-CPMM",
        ),
    ];

    let (kept, dropped, _dedupe_dropped) = select_monitored_pools(pools, &reserves, 0);

    assert_eq!(kept.len(), 3, "all graph edges must remain available");
    assert_eq!(dropped, 0, "zero is the unlimited universe setting");
    assert_eq!(
        kept.iter()
            .map(|entry| entry.key)
            .collect::<HashSet<_>>()
            .len(),
        3
    );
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

    let mut dirty_routes = BTreeSet::new();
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

        let batch: Vec<usize> = std::mem::take(&mut dirty_routes).into_iter().collect();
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
fn websocket_http_fallback_requires_explicit_opt_in() {
    assert!(!ws_http_fallback_enabled_from_value(None));
    assert!(!ws_http_fallback_enabled_from_value(Some("false")));
    assert!(!ws_http_fallback_enabled_from_value(Some("0")));
    assert!(!ws_http_fallback_enabled_from_value(Some("")));
    assert!(ws_http_fallback_enabled_from_value(Some("true")));
    assert!(ws_http_fallback_enabled_from_value(Some("1")));
    assert!(ws_http_fallback_enabled_from_value(Some("YES")));
}

#[test]
fn configured_min_loan_amount_uses_default_and_enforces_kamino_floor() {
    assert_eq!(resolve_min_loan_amount(None, 2).unwrap(), 2);
    assert_eq!(resolve_min_loan_amount(Some("15000"), 2).unwrap(), 15_000);
    assert!(resolve_min_loan_amount(Some("1"), 2).is_err());
    assert!(resolve_min_loan_amount(Some("bad"), 2).is_err());
}

#[test]
fn exact_quote_selection_round_robins_dex_pairs_and_ranks_weaker_leg() {
    let mint = Pubkey::new_unique();
    let mid = Pubkey::new_unique();
    let reserve = Pubkey::new_unique();
    let make =
        |id: u8, dex_a: &'static str, dex_b: &'static str, rank_a: u128, rank_b: u128| Candidate {
            flash_reserve: reserve,
            wsol_reserve: None,
            loan_mint: mint,
            mid_mint: mid,
            pool_a: Pubkey::new_from_array([id; 32]),
            pool_a_dex: dex_a,
            pool_a_rank: rank_a,
            pool_b: Pubkey::new_from_array([id.wrapping_add(1); 32]),
            pool_b_dex: dex_b,
            pool_b_rank: rank_b,
            route_hops: vec![
                RouteHop {
                    pool: Pubkey::new_from_array([id; 32]),
                    direction: LegDirection {
                        swap_for_y: SwapForY::X_TO_Y,
                        input_mint: mint,
                        output_mint: mid,
                    },
                },
                RouteHop {
                    pool: Pubkey::new_from_array([id.wrapping_add(1); 32]),
                    direction: LegDirection {
                        swap_for_y: SwapForY::Y_TO_X,
                        input_mint: mid,
                        output_mint: mint,
                    },
                },
            ],
            route_dexes: vec![dex_a, dex_b],
            route_ranks: vec![rank_a, rank_b],
        };
    let mut candidates = vec![
        make(1, "Meteora-DLMM", "Meteora-DLMM", 100, 200),
        make(3, "Meteora-DLMM", "Meteora-DLMM", 70, 300),
        make(5, "Meteora-DLMM", "Raydium-CLMM", 60, 400),
        make(7, "Raydium-CLMM", "Meteora-DLMM", 50, 500),
    ];
    prioritize_candidates(&mut candidates);
    assert_eq!(route_bottleneck_liquidity_rank(&candidates[0]), 100);
    let first_three_pairs = candidates
        .iter()
        .take(3)
        .map(|item| (item.pool_a_dex, item.pool_b_dex))
        .collect::<HashSet<_>>();
    assert_eq!(first_three_pairs.len(), 3);
    assert_eq!(route_bottleneck_liquidity_rank(&candidates[3]), 70);
}

#[test]
fn same_mint_kamino_reserve_alternatives_are_kept_and_cheapest_fresh_reserve_is_scheduled_first() {
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();
    let pools = vec![
        pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM"),
        pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM"),
    ];
    let cheap_key = Pubkey::new_unique();
    let expensive_key = Pubkey::new_unique();
    let stale_free_key = Pubkey::new_unique();
    let cheap = LoanReserve {
        key: cheap_key,
        mint: mint_x,
        flash_fee_sf: 10,
        available_liquidity: 5_000_000,
        price_fresh: true,
    };
    let expensive = LoanReserve {
        key: expensive_key,
        mint: mint_x,
        flash_fee_sf: 1_000,
        available_liquidity: 50_000_000,
        price_fresh: true,
    };
    let stale_free = LoanReserve {
        key: stale_free_key,
        mint: mint_x,
        flash_fee_sf: 0,
        available_liquidity: 100_000_000,
        price_fresh: false,
    };
    let reserves = HashMap::from([
        (cheap_key, cheap),
        (expensive_key, expensive),
        (stale_free_key, stale_free),
    ]);

    let mut all_candidates = build_candidates(&pools, &reserves, None);
    assert_eq!(
        all_candidates.len(),
        3,
        "the route graph must retain every Reserve variant for the same loan mint"
    );
    prioritize_candidates_with_reserves(&mut all_candidates, &reserves);
    assert_eq!(all_candidates[0].flash_reserve, cheap_key);

    let (bounded, _) = build_candidates_bounded(&pools, &reserves, None, 1);
    assert_eq!(
        bounded.len(),
        1,
        "one-candidate budget still retains the lower-fee Reserve first"
    );
    assert_eq!(bounded[0].flash_reserve, cheap_key);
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
        ..LoanReserve::default()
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
fn cross_dex_pool_pair_is_scheduled_once_per_distinct_loan_mint() {
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();
    let dlmm = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
    let clmm = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM");
    let reserve_x = LoanReserve {
        key: Pubkey::new_unique(),
        mint: mint_x,
        ..LoanReserve::default()
    };
    let reserve_y = LoanReserve {
        key: Pubkey::new_unique(),
        mint: mint_y,
        ..LoanReserve::default()
    };
    let reserves = HashMap::from([(mint_x, reserve_x), (mint_y, reserve_y)]);
    let routes = build_candidates(&[dlmm.clone(), clmm.clone()], &reserves, None);

    assert_eq!(routes.len(), 2);
    for loan_mint in [mint_x, mint_y] {
        let matching = routes
            .iter()
            .filter(|route| route.loan_mint == loan_mint)
            .collect::<Vec<_>>();
        assert_eq!(
            matching.len(),
            1,
            "a reversed pool order must not create a second exact quote for the same loan mint"
        );
        let route = matching[0];
        assert!(
            (route.pool_a == dlmm.key && route.pool_b == clmm.key)
                || (route.pool_a == clmm.key && route.pool_b == dlmm.key)
        );
        assert_eq!(route.route_hops.len(), 2);
    }
}

#[test]
fn ignores_duplicate_rows_for_the_same_pool() {
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();
    let only = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CPMM");
    let reserve = LoanReserve {
        key: Pubkey::new_unique(),
        mint: mint_x,
        ..LoanReserve::default()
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
        ..LoanReserve::default()
    };
    let reserves = HashMap::from([(mint_x, reserve)]);
    assert!(build_candidates(&[only], &reserves, None).is_empty());
}

#[test]
fn explicit_per_dex_cap_uses_liquidity_rank_without_requiring_duplicate_pairs() {
    let sol = Pubkey::new_unique();
    let token_a = Pubkey::new_unique();
    let token_b = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: Pubkey::new_unique(),
        mint: sol,
        ..LoanReserve::default()
    };
    let reserves = HashMap::from([(sol, reserve)]);

    let mut singleton = pool(Pubkey::new_unique(), token_a, token_b, "Meteora-DLMM");
    singleton.rank = 9_999_999;
    let mut pair_leg_1 = pool(Pubkey::new_unique(), sol, token_a, "Meteora-DLMM");
    pair_leg_1.rank = 500;
    let mut pair_leg_2 = pool(Pubkey::new_unique(), sol, token_a, "Raydium-CLMM");
    pair_leg_2.rank = 500;

    let (selected, dropped, _dedupe_dropped) = select_monitored_pools(
        vec![singleton.clone(), pair_leg_1.clone(), pair_leg_2.clone()],
        &reserves,
        1,
    );
    assert_eq!(dropped, 1);
    assert_eq!(selected.len(), 2);
    assert!(selected.iter().any(|p| p.key == singleton.key));
    assert!(selected.iter().any(|p| p.key == pair_leg_2.key));
    assert!(!selected.iter().any(|p| p.key == pair_leg_1.key));
}

#[test]
fn build_global_candidates_keeps_pareto_kamino_reserves_per_mint() {
    let mid = Pubkey::new_unique();
    let mut pool_a = pool(Pubkey::new_unique(), WSOL_MINT, mid, "Raydium-CLMM");
    pool_a.rank = 1_000;
    let mut pool_b = pool(Pubkey::new_unique(), WSOL_MINT, mid, "Meteora-DLMM");
    pool_b.rank = 900;
    let expensive_key = Pubkey::new_unique();
    let low_liq_key = Pubkey::new_unique();
    let best_key = Pubkey::new_unique();
    let reserves = HashMap::from([
        (
            expensive_key,
            LoanReserve {
                key: expensive_key,
                mint: WSOL_MINT,
                flash_fee_sf: 50_000,
                available_liquidity: 10_000_000,
                price_fresh: true,
            },
        ),
        (
            low_liq_key,
            LoanReserve {
                key: low_liq_key,
                mint: WSOL_MINT,
                flash_fee_sf: 10_000,
                available_liquidity: 1_000,
                price_fresh: true,
            },
        ),
        (
            best_key,
            LoanReserve {
                key: best_key,
                mint: WSOL_MINT,
                flash_fee_sf: 10_000,
                available_liquidity: 5_000_000,
                price_fresh: true,
            },
        ),
    ]);
    let (candidates, _) = build_global_candidates(&[pool_a, pool_b], &reserves, None, 2, 16, 16);
    assert!(!candidates.is_empty());
    let seen_reserves = candidates
        .iter()
        .map(|c| c.flash_reserve)
        .collect::<HashSet<_>>();
    // The Pareto frontier reaches cycle discovery: the best-fee reserve
    // and the higher-liquidity, higher-fee reserve both survive. The lower-
    // liquidity reserve is dominated and must not consume route budget.
    assert!(seen_reserves.contains(&best_key));
    assert!(seen_reserves.contains(&expensive_key));
    assert!(!seen_reserves.contains(&low_liq_key));
    assert_eq!(seen_reserves.len(), 2);
    // Every (reserve, pool-cycle) pair must still be unique.
    let unique_cycles = candidates
        .iter()
        .map(|c| {
            (
                c.flash_reserve,
                c.route_hops
                    .iter()
                    .map(|h| (h.pool, h.direction.swap_for_y.0))
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<HashSet<_>>();
    assert_eq!(unique_cycles.len(), candidates.len());
}

#[test]
fn pareto_kamino_filter_preserves_higher_fee_deeper_reserve_and_drops_dominated() {
    let usdc = Pubkey::new_unique();
    let cheap_shallow = LoanReserve {
        key: Pubkey::new_unique(),
        mint: WSOL_MINT,
        flash_fee_sf: 10_000,
        available_liquidity: 5_000,
        price_fresh: true,
    };
    let expensive_shallow = LoanReserve {
        key: Pubkey::new_unique(),
        mint: WSOL_MINT,
        flash_fee_sf: 50_000,
        available_liquidity: 4_000, // dominated by cheap_shallow
        price_fresh: true,
    };
    let same_fee_smaller = LoanReserve {
        key: Pubkey::new_unique(),
        mint: WSOL_MINT,
        flash_fee_sf: 10_000,
        available_liquidity: 2_000, // dominated by cheap_shallow
        price_fresh: true,
    };
    let expensive_deep = LoanReserve {
        key: Pubkey::new_unique(),
        mint: WSOL_MINT,
        flash_fee_sf: 50_000,
        available_liquidity: 500_000, // NON-DOMINATED: strictly higher borrow capacity!
        price_fresh: true,
    };
    let fresh_usdc = LoanReserve {
        key: Pubkey::new_unique(),
        mint: usdc,
        flash_fee_sf: 20_000,
        available_liquidity: 100_000,
        price_fresh: true,
    };
    let stale_usdc_deep = LoanReserve {
        key: Pubkey::new_unique(),
        mint: usdc,
        flash_fee_sf: 5_000,
        available_liquidity: 999_999, // stale non-WSOL must be rejected when fresh exists
        price_fresh: false,
    };
    let kept = candidates::filter_pareto_reserves_per_mint(vec![
        cheap_shallow.clone(),
        expensive_shallow,
        same_fee_smaller,
        expensive_deep.clone(),
        fresh_usdc.clone(),
        stale_usdc_deep,
    ]);
    let kept_keys = kept.iter().map(|r| r.key).collect::<HashSet<_>>();
    assert_eq!(
        kept.len(),
        3,
        "expected cheap_shallow + expensive_deep + fresh_usdc, got {kept_keys:?}"
    );
    assert!(kept_keys.contains(&cheap_shallow.key));
    assert!(kept_keys.contains(&expensive_deep.key));
    assert!(kept_keys.contains(&fresh_usdc.key));
}

#[test]
fn global_route_builder_follows_singleton_intermediate_pools_for_non_wsol_loans() {
    let loan_mint = Pubkey::new_unique();
    let middle_a = Pubkey::new_unique();
    let middle_b = Pubkey::new_unique();
    let flash_reserve = Pubkey::new_unique();
    let wsol_price_reserve = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: flash_reserve,
        mint: loan_mint,
        flash_fee_sf: 1,
        available_liquidity: 10_000_000,
        price_fresh: true,
    };
    let pools = vec![
        pool(Pubkey::new_unique(), loan_mint, middle_a, "Meteora-DLMM"),
        pool(Pubkey::new_unique(), middle_a, middle_b, "Raydium-CLMM"),
        pool(Pubkey::new_unique(), middle_b, loan_mint, "Raydium-CPMM"),
    ];

    let (candidates, limit_reached) = build_global_candidates(
        &pools,
        &HashMap::from([(flash_reserve, reserve)]),
        Some(wsol_price_reserve),
        4,
        16,
        16,
    );

    assert!(!limit_reached);
    assert!(!candidates.is_empty());
    assert!(candidates.iter().all(|candidate| {
        candidate.loan_mint == loan_mint
            && candidate.flash_reserve == flash_reserve
            && candidate.wsol_reserve == Some(wsol_price_reserve)
            && candidate.route_hops.len() == 3
            && candidate.route_dexes.len() == 3
    }));
}

#[test]
fn phase21_global_builder_covers_all_pairs_before_budget_saturates() {
    // Phase 21 regression (RC-01): with three intermediate mints and a
    // two-hop budget of 4, the fair builder must cover every pair instead
    // of spending the budget on the first pair's pools.
    let loan_mint = Pubkey::new_unique();
    let mids = [
        Pubkey::new_unique(),
        Pubkey::new_unique(),
        Pubkey::new_unique(),
    ];
    let flash_reserve = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: flash_reserve,
        mint: loan_mint,
        flash_fee_sf: 1,
        available_liquidity: 10_000_000,
        price_fresh: true,
    };
    let mut pools = Vec::new();
    for mid in &mids {
        for _ in 0..3 {
            pools.push(pool(Pubkey::new_unique(), loan_mint, *mid, "Meteora-DLMM"));
        }
    }
    let (candidates, _limit_reached, accounting) = build_global_candidates_with_accounting(
        &pools,
        &HashMap::from([(flash_reserve, reserve)]),
        Some(Pubkey::new_unique()),
        2,
        4,
        4,
    );
    assert_eq!(accounting.pools_input, 9);
    assert_eq!(accounting.pools_in_graph, 9);
    assert_eq!(accounting.pairs_in_graph, 3);
    assert_eq!(accounting.routes_2hop_raw, 4);
    let distinct_mids: std::collections::HashSet<Pubkey> =
        candidates.iter().map(|c| c.mid_mint).collect();
    assert_eq!(distinct_mids.len(), 3, "candidates: {candidates:?}");
    assert_eq!(accounting.routes_per_first_pair.len(), 3);
}

#[test]
fn global_route_builder_rejects_single_dex_three_hop_cycles() {
    // Hop-tier selectivity: a 3-hop cycle entirely on one DEX is not
    // admitted at generation (dominated by the direct two-hop cycle on
    // the same pair), while two-hop same-DEX cycles still are.
    let loan_mint = Pubkey::new_unique();
    let middle_a = Pubkey::new_unique();
    let middle_b = Pubkey::new_unique();
    let middle_c = Pubkey::new_unique();
    let flash_reserve = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: flash_reserve,
        mint: loan_mint,
        flash_fee_sf: 1,
        available_liquidity: 10_000_000,
        price_fresh: true,
    };
    let pools = vec![
        // Same-DEX triangle: loan -> A -> B -> loan (all Meteora-DLMM).
        pool(Pubkey::new_unique(), loan_mint, middle_a, "Meteora-DLMM"),
        pool(Pubkey::new_unique(), middle_a, middle_b, "Meteora-DLMM"),
        pool(Pubkey::new_unique(), middle_b, loan_mint, "Meteora-DLMM"),
        // Same-DEX two-hop pair: loan <-> C.
        pool(Pubkey::new_unique(), loan_mint, middle_c, "Meteora-DLMM"),
        pool(Pubkey::new_unique(), middle_c, loan_mint, "Meteora-DLMM"),
    ];

    let (candidates, _limit_reached) = build_global_candidates(
        &pools,
        &HashMap::from([(flash_reserve, reserve)]),
        Some(Pubkey::new_unique()),
        4,
        16,
        16,
    );

    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.route_hops.len() == 2),
        "single-DEX 3-hop cycle must be filtered at generation: {candidates:?}"
    );
    assert!(
        !candidates.is_empty(),
        "two-hop same-DEX cycle must still be admitted"
    );
}

#[test]
fn global_route_builder_can_discover_more_than_four_cycles_per_wsol_reserve() {
    let reserve_key = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: reserve_key,
        mint: WSOL_MINT,
        flash_fee_sf: 1,
        available_liquidity: 100_000_000,
        price_fresh: false,
    };
    let mut pools = Vec::new();
    for _ in 0..6 {
        let middle = Pubkey::new_unique();
        pools.push(pool(
            Pubkey::new_unique(),
            WSOL_MINT,
            middle,
            "Raydium-CLMM",
        ));
        pools.push(pool(
            Pubkey::new_unique(),
            middle,
            WSOL_MINT,
            "Meteora-DLMM",
        ));
    }

    let (candidates, limit_reached) = build_global_candidates(
        &pools,
        &HashMap::from([(reserve_key, reserve)]),
        None,
        4,
        64,
        32,
    );

    assert!(!limit_reached);
    assert!(candidates.len() >= 6);
    assert!(candidates
        .iter()
        .all(|candidate| candidate.flash_reserve == reserve_key));
}

#[test]
fn capped_route_search_reports_truncation_without_rank_assumptions() {
    let reserve_key = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: reserve_key,
        mint: WSOL_MINT,
        flash_fee_sf: 1,
        available_liquidity: 100_000_000,
        price_fresh: false,
    };

    let high_mid = Pubkey::new_unique();
    let low_mid = Pubkey::new_unique();
    let high_a = pool(Pubkey::new_unique(), WSOL_MINT, high_mid, "Raydium-CLMM");
    let high_b = pool(Pubkey::new_unique(), high_mid, WSOL_MINT, "Meteora-DLMM");
    let low_a = pool(Pubkey::new_unique(), WSOL_MINT, low_mid, "Raydium-CLMM");
    let low_b = pool(Pubkey::new_unique(), low_mid, WSOL_MINT, "Meteora-DLMM");
    let (candidates, limit_reached) = build_global_candidates(
        &[low_a, low_b, high_a, high_b],
        &HashMap::from([(reserve_key, reserve)]),
        None,
        4,
        16,
        1,
    );

    assert!(limit_reached, "one route per reserve bounds the DFS");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].route_hops.len(), 2);
}

#[test]
fn global_route_builder_includes_orca_whirlpool_and_pump_pools() {
    let reserve_key = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: reserve_key,
        mint: WSOL_MINT,
        flash_fee_sf: 1,
        available_liquidity: 100_000_000,
        price_fresh: false,
    };
    let mut pools = Vec::new();
    for _ in 0..2 {
        let middle = Pubkey::new_unique();
        pools.push(pool(
            Pubkey::new_unique(),
            WSOL_MINT,
            middle,
            "Orca-Whirlpool",
        ));
        pools.push(pool(Pubkey::new_unique(), middle, WSOL_MINT, "Pump"));
    }

    let (candidates, limit_reached) = build_global_candidates(
        &pools,
        &HashMap::from([(reserve_key, reserve)]),
        None,
        4,
        64,
        32,
    );

    assert!(!limit_reached);
    assert!(!candidates.is_empty());
    assert!(candidates.iter().all(|candidate| {
        let mut dexes = [candidate.pool_a_dex, candidate.pool_b_dex];
        dexes.sort_unstable();
        dexes == ["Orca-Whirlpool", "Pump"]
    }));
}

#[test]
fn global_route_builder_rejects_non_wsol_reserves_without_fresh_cost_valuation() {
    let loan_mint = Pubkey::new_unique();
    let middle = Pubkey::new_unique();
    let flash_reserve = Pubkey::new_unique();
    let reserve = LoanReserve {
        key: flash_reserve,
        mint: loan_mint,
        available_liquidity: 10_000_000,
        price_fresh: false,
        ..LoanReserve::default()
    };
    let pools = vec![
        pool(Pubkey::new_unique(), loan_mint, middle, "Raydium-CLMM"),
        pool(Pubkey::new_unique(), middle, loan_mint, "Meteora-DLMM"),
    ];

    let (candidates, limit_reached) = build_global_candidates(
        &pools,
        &HashMap::from([(flash_reserve, reserve)]),
        None,
        4,
        16,
        16,
    );

    assert!(candidates.is_empty());
    assert!(!limit_reached);
}

#[test]
fn websocket_bursts_coalesce_repeated_route_marks_without_losing_routes() {
    let now = Instant::now();
    let mut dirty_routes = BTreeSet::new();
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
    let flash_reserve = Pubkey::new_unique();
    let wsol_reserve = Pubkey::new_unique();
    let loan_mint = Pubkey::new_unique();
    let mid_mint = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let candidate = Candidate {
        flash_reserve,
        wsol_reserve: Some(wsol_reserve),
        loan_mint,
        mid_mint,
        pool_a,
        pool_a_dex: "Meteora-DLMM",
        pool_a_rank: 0,
        pool_b,
        pool_b_dex: "Raydium-CLMM",
        pool_b_rank: 0,
        route_hops: vec![
            RouteHop {
                pool: pool_a,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: loan_mint,
                    output_mint: mid_mint,
                },
            },
            RouteHop {
                pool: pool_b,
                direction: LegDirection {
                    swap_for_y: SwapForY::Y_TO_X,
                    input_mint: mid_mint,
                    output_mint: loan_mint,
                },
            },
        ],
        route_dexes: vec!["Meteora-DLMM", "Raydium-CLMM"],
        route_ranks: vec![0, 0],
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
    let mut dirty_routes: BTreeSet<usize> = (0..10).collect();
    let mut cursor = 0usize;
    let batch = take_dirty_budget(&mut dirty_routes, 3, &mut cursor);
    assert_eq!(batch.len(), 3);
    assert_eq!(dirty_routes.len(), 7);
    let mut evaluated = batch.clone();
    evaluated.extend(dirty_routes.iter().copied());
    evaluated.sort_unstable();
    assert_eq!(evaluated, (0..10).collect::<Vec<usize>>());

    let mut small: BTreeSet<usize> = [1usize, 2].into_iter().collect();
    let mut cursor = 0usize;
    let mut batch = take_dirty_budget(&mut small, 8, &mut cursor);
    batch.sort_unstable();
    assert_eq!(batch, vec![1, 2]);
    assert!(small.is_empty());
}

#[test]
fn dirty_budget_wraps_cursor_without_reordering_or_losing_routes() {
    let mut dirty_routes: BTreeSet<usize> = (0..10).collect();
    let mut cursor = 7usize;

    assert_eq!(
        take_dirty_budget(&mut dirty_routes, 3, &mut cursor),
        vec![7, 8, 9]
    );
    assert_eq!(
        take_dirty_budget(&mut dirty_routes, 3, &mut cursor),
        vec![0, 1, 2]
    );
    assert_eq!(
        take_dirty_budget(&mut dirty_routes, 8, &mut cursor),
        vec![3, 4, 5, 6]
    );
    assert!(dirty_routes.is_empty());
}

#[test]
fn in_flight_dirty_routes_are_not_submitted_twice() {
    let mut dirty_routes: BTreeSet<usize> = (0..6).collect();
    let in_flight = HashSet::from([1usize, 4]);
    let mut cursor = 0usize;

    assert_eq!(
        take_dirty_budget_excluding(&mut dirty_routes, &in_flight, 2, &mut cursor),
        vec![0, 2]
    );
    assert_eq!(dirty_routes, BTreeSet::from([1, 3, 4, 5]));
    assert_eq!(
        take_dirty_budget_excluding(&mut dirty_routes, &in_flight, 3, &mut cursor),
        vec![3, 5]
    );
    assert_eq!(dirty_routes, BTreeSet::from([1, 4]));
}

#[test]
fn quote_snapshot_slot_requires_a_coherent_exact_quote() {
    let coherent = serde_json::json!({
        "quote_slot": 480_570_839,
        "all_quote_accounts_same_slot": true
    });
    let mixed = serde_json::json!({
        "quote_slot": 480_570_839,
        "all_quote_accounts_same_slot": false
    });
    let missing_slot = serde_json::json!({
        "all_quote_accounts_same_slot": true
    });

    assert_eq!(
        coherent_quote_snapshot_slot(Some(&coherent)),
        Some(480_570_839)
    );
    assert_eq!(coherent_quote_snapshot_slot(Some(&mixed)), None);
    assert_eq!(coherent_quote_snapshot_slot(Some(&missing_slot)), None);
    assert_eq!(coherent_quote_snapshot_slot(None), None);
}

#[test]
fn websocket_pool_slot_comparison_preserves_unknown_state() {
    assert_eq!(optional_slots_match(None, None), None);
    assert_eq!(optional_slots_match(Some(480_000_001), None), None);
    assert_eq!(optional_slots_match(None, Some(480_000_001)), None);
    assert_eq!(
        optional_slots_match(Some(480_000_001), Some(480_000_001)),
        Some(true)
    );
    assert_eq!(
        optional_slots_match(Some(480_000_001), Some(480_000_002)),
        Some(false)
    );

    assert_eq!(slot_comparison_label(None), "unknown");
    assert_eq!(slot_comparison_label(Some(true)), "same");
    assert_eq!(slot_comparison_label(Some(false)), "different");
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
                spot_price_x64: None,
                price_impact_bps: Some(0),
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
                spot_price_x64: None,
                price_impact_bps: Some(0),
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

#[test]
fn websocket_account_updates_are_classified_by_owner_and_layout() {
    let pool_key = Pubkey::new_unique();
    let pool_keys = HashSet::from([pool_key]);
    assert_eq!(
        classify_ws_account_update_role(CLOCK_SYSVAR_ID, Pubkey::new_unique(), &[], &pool_keys),
        WsAccountUpdateRole::ClockSysvar
    );
    assert_eq!(
        classify_ws_account_update_role(pool_key, Pubkey::new_unique(), &[], &pool_keys),
        WsAccountUpdateRole::PoolState
    );

    let mut bin_array_data = vec![0u8; 64];
    bin_array_data[..8].copy_from_slice(&[92, 142, 92, 220, 5, 148, 70, 181]);
    assert_eq!(
        classify_ws_account_update_role(
            Pubkey::new_unique(),
            arb_config::pins::dlmm_program_id(),
            &bin_array_data,
            &pool_keys
        ),
        WsAccountUpdateRole::BinArray
    );

    let mut tick_array_data = vec![0u8; arb_raydium::CLMM_TICK_ARRAY_LEN];
    tick_array_data[..8].copy_from_slice(&arb_raydium::CLMM_TICK_ARRAY_DISC);
    assert_eq!(
        classify_ws_account_update_role(
            Pubkey::new_unique(),
            arb_config::pins::raydium_clmm_program_id(),
            &tick_array_data,
            &pool_keys
        ),
        WsAccountUpdateRole::TickArray
    );

    let mut vault_data = vec![0u8; 165];
    vault_data[108] = 1;
    assert_eq!(
        classify_ws_account_update_role(
            Pubkey::new_unique(),
            arb_config::pins::token_program_id(),
            &vault_data,
            &pool_keys
        ),
        WsAccountUpdateRole::Vault
    );
    assert_eq!(
        classify_ws_account_update_role(
            Pubkey::new_unique(),
            arb_config::pins::token_2022_program_id(),
            &vault_data,
            &pool_keys
        ),
        WsAccountUpdateRole::Vault
    );

    vault_data[108] = 0;
    assert_eq!(
        classify_ws_account_update_role(
            Pubkey::new_unique(),
            arb_config::pins::token_program_id(),
            &vault_data,
            &pool_keys
        ),
        WsAccountUpdateRole::OtherDependency
    );
}

#[test]
fn event_priority_quotes_updated_routes_before_stale_dirty_routes() {
    let mut dirty_routes: BTreeSet<usize> = (0..6).collect();
    let mut event_priority_routes = HashSet::from([4usize, 5]);
    let in_flight = HashSet::new();
    let mut cursor = 0usize;

    assert_eq!(
        take_dirty_budget_preferring_events(
            &mut dirty_routes,
            &mut event_priority_routes,
            &in_flight,
            3,
            &mut cursor,
        ),
        vec![4, 5, 0]
    );
    assert_eq!(dirty_routes, BTreeSet::from([1, 2, 3]));
    assert!(event_priority_routes.is_empty());
}

#[test]
fn event_priority_keeps_one_fairness_slot_for_stale_dirty_routes() {
    let mut dirty_routes: BTreeSet<usize> = (0..5).collect();
    let mut event_priority_routes = HashSet::from([3usize, 4]);
    let in_flight = HashSet::new();
    let mut cursor = 0usize;

    let batch = take_dirty_budget_preferring_events(
        &mut dirty_routes,
        &mut event_priority_routes,
        &in_flight,
        2,
        &mut cursor,
    );
    assert_eq!(batch, vec![3, 0]);
    assert!(dirty_routes.contains(&4));
    assert!(event_priority_routes.contains(&4));
}

#[test]
fn discovery_funnel_counts_near_miss_and_simulation_statuses() {
    let mut status_counts = std::collections::BTreeMap::new();
    status_counts.insert(
        "positive_candidate_below_minimum_net_profit_floor".to_string(),
        2,
    );
    status_counts.insert("positive_candidate_simulation_passed".to_string(), 1);
    status_counts.insert("no_positive_size_after_modeled_costs".to_string(), 7);
    status_counts.insert("awaiting_exact_quote".to_string(), 662);

    let funnel = super::run::discovery_funnel_counts(&status_counts, 672, 672, 0, 2, 3);
    assert_eq!(funnel["positive_below_minimum_net_profit_floor"], 2);
    assert_eq!(funnel["positive_simulation_passed"], 1);
    assert_eq!(funnel["no_positive_size_after_modeled_costs"], 7);
    assert_eq!(funnel["quote_rejected"], 0);
    assert_eq!(funnel["discovered"], 672);
    assert_eq!(funnel["schedulable"], 672);
    assert_eq!(funnel["queued"], 662);
    assert_eq!(funnel["evaluated"], 10);
    assert_eq!(funnel["quoted"], 10);
    assert_eq!(funnel["cost_complete"], 2);
    assert_eq!(funnel["positive"], 3);
    assert_eq!(funnel["rejected"], 7);
    assert!(
        funnel["hydrated"].is_null(),
        "hydration is not inferred from queue admission"
    );
    assert_eq!(funnel["deferred"], 0);
}

#[test]
fn dirty_budget_round_robins_without_starving_high_route_indexes() {
    let mut dirty: BTreeSet<usize> = (0..10).collect();
    let mut cursor = 0usize;
    let mut visited = Vec::new();

    for _ in 0..10 {
        visited.extend(take_dirty_budget(&mut dirty, 1, &mut cursor));
    }

    assert_eq!(visited, (0..10).collect::<Vec<_>>());
    assert!(dirty.is_empty());
    assert_eq!(cursor, 10);
}

#[test]
fn multi_hop_simulation_accounts_match_engine_derivation_and_hop_order() {
    use arb_strategy::MultiHopRoute;
    use arb_types::{AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, WriteVersion};
    use std::{collections::HashMap, sync::Arc};

    // Canonical ATA PDA (same seeds and program id as the live engine's
    // `transports::derive_ata`), used here to pin the scanner's derivation.
    let associated_token_program =
        Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
    let derive_ata = |wallet: &Pubkey, mint: &Pubkey, token_program: &Pubkey| {
        Pubkey::find_program_address(
            &[wallet.as_ref(), token_program.as_ref(), mint.as_ref()],
            &associated_token_program,
        )
        .0
    };

    let token_program = spl_token::ID;
    let payer = Pubkey::new_unique();
    let loan_mint = Pubkey::new_unique();
    let mid_a = Pubkey::new_unique();
    let mid_b = Pubkey::new_unique();
    let pool_1 = Pubkey::new_unique();
    let pool_2 = Pubkey::new_unique();
    let pool_3 = Pubkey::new_unique();

    let mut entries = HashMap::new();
    for mint in [loan_mint, mid_a, mid_b] {
        entries.insert(
            mint,
            AccountSnapshot {
                pubkey: mint,
                owner: token_program,
                data: Arc::from(&[0u8; 82][..]),
                slot: Slot(100),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: arb_types::UnixTimestampNs(0),
            },
        );
    }
    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(100),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        entries,
    );

    let route = MultiHopRoute {
        flash_reserve: Pubkey::new_unique(),
        loan_mint,
        hops: vec![
            RouteHop {
                pool: pool_1,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: loan_mint,
                    output_mint: mid_a,
                },
            },
            RouteHop {
                pool: pool_2,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: mid_a,
                    output_mint: mid_b,
                },
            },
            RouteHop {
                pool: pool_3,
                direction: LegDirection {
                    swap_for_y: SwapForY::Y_TO_X,
                    input_mint: mid_b,
                    output_mint: loan_mint,
                },
            },
        ],
    };

    let accounts =
        simulation::multi_hop_token_accounts(&payer, &route, &view).expect("ATA derivation");
    assert_eq!(accounts.user, payer);
    assert_eq!(
        accounts.user_loan_ata,
        derive_ata(&payer, &loan_mint, &token_program)
    );
    assert_eq!(
        accounts.intermediate_atas,
        vec![
            derive_ata(&payer, &mid_a, &token_program),
            derive_ata(&payer, &mid_b, &token_program)
        ]
    );
    assert_eq!(accounts.intermediate_atas.len(), route.hops.len() - 1);
}

#[test]
fn multi_hop_token_accounts_reject_mint_missing_from_snapshot() {
    use arb_strategy::MultiHopRoute;
    use arb_types::{ClockContext, Slot};

    let payer = Pubkey::new_unique();
    let loan_mint = Pubkey::new_unique();
    let missing_mid = Pubkey::new_unique();
    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(1),
            epoch: 0,
            unix_timestamp: 0,
        },
        std::collections::HashMap::new(),
    );
    let route = MultiHopRoute {
        flash_reserve: Pubkey::new_unique(),
        loan_mint,
        hops: vec![RouteHop {
            pool: Pubkey::new_unique(),
            direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: loan_mint,
                output_mint: missing_mid,
            },
        }],
    };
    let error = simulation::multi_hop_token_accounts(&payer, &route, &view)
        .expect_err("mint missing from snapshot must fail closed");
    assert!(error.to_string().contains("missing from quote snapshot"));
}

#[test]
fn simulation_limits_follow_engine_slippage_unless_scan_override_is_set() {
    let _guard = EnvRestore::capture(&["MAX_SLIPPAGE_BPS", "SCAN_SIMULATION_SLIPPAGE_BPS"]);
    std::env::set_var("MAX_SLIPPAGE_BPS", "50");
    std::env::remove_var("SCAN_SIMULATION_SLIPPAGE_BPS");
    let loan_mint = Pubkey::new_unique();
    let limits = simulation_limits(&loan_mint, Some((1, 1))).expect("engine slippage");
    assert_eq!(limits.max_slippage_bps, 50);

    std::env::set_var("SCAN_SIMULATION_SLIPPAGE_BPS", "15");
    let overridden = simulation_limits(&loan_mint, Some((1, 1))).expect("scan override");
    assert_eq!(overridden.max_slippage_bps, 15);

    std::env::set_var("SCAN_SIMULATION_SLIPPAGE_BPS", "10000");
    let error = simulation_limits(&loan_mint, Some((1, 1))).expect_err("invalid slippage");
    assert!(error.to_string().contains("SCAN_SIMULATION_SLIPPAGE_BPS"));
}

#[test]
fn pool_drift_error_asks_for_a_fresh_snapshot_retry() {
    let pool = Pubkey::new_unique();
    let before = SnapshotView::new(
        ClockContext {
            slot: Slot(1),
            epoch: 1,
            unix_timestamp: 1,
        },
        HashMap::from([(
            pool,
            AccountSnapshot {
                pubkey: pool,
                owner: Pubkey::new_unique(),
                data: std::sync::Arc::from(vec![1u8, 2, 3]),
                slot: Slot(1),
                write_version: WriteVersion(0),
                provider: ProviderId::new("test"),
                received_at_ns: arb_types::UnixTimestampNs(1),
            },
        )]),
    );
    let after = SnapshotView::new(
        ClockContext {
            slot: Slot(2),
            epoch: 1,
            unix_timestamp: 2,
        },
        HashMap::from([(
            pool,
            AccountSnapshot {
                pubkey: pool,
                owner: Pubkey::new_unique(),
                data: std::sync::Arc::from(vec![9u8, 9, 9]),
                slot: Slot(2),
                write_version: WriteVersion(0),
                provider: ProviderId::new("test"),
                received_at_ns: arb_types::UnixTimestampNs(2),
            },
        )]),
    );
    let error = ensure_pool_unchanged(&before, &after, &pool).expect_err("drift");
    assert!(error
        .to_string()
        .contains("changed while discovering its quote account set"));
}

#[test]
fn speculative_pool_watch_limit_reserves_dynamic_tick_and_bin_headroom() {
    assert_eq!(run::speculative_pool_watch_subscription_limit(0), 0);
    assert_eq!(run::speculative_pool_watch_subscription_limit(1), 1);
    assert_eq!(run::speculative_pool_watch_subscription_limit(320), 160);
    assert_eq!(run::speculative_pool_watch_subscription_limit(1_200), 600);
}

struct EnvRestore {
    previous: Vec<(&'static str, Option<String>)>,
}

impl EnvRestore {
    fn capture(keys: &[&'static str]) -> Self {
        Self {
            previous: keys
                .iter()
                .map(|key| (*key, std::env::var(key).ok()))
                .collect(),
        }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, value) in &self.previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn dead_pool_blacklist_quarantines_only_offending_pool_and_expires() {
    let dead_pool = Pubkey::new_unique();
    let healthy_pool = Pubkey::new_unique();
    let loan_mint = Pubkey::new_unique();
    let mid_mint = Pubkey::new_unique();
    let candidate = Candidate {
        flash_reserve: Pubkey::new_unique(),
        wsol_reserve: None,
        loan_mint,
        mid_mint,
        pool_a: dead_pool,
        pool_a_dex: "Meteora-DLMM",
        pool_a_rank: 100,
        pool_b: healthy_pool,
        pool_b_dex: "Raydium-CLMM",
        pool_b_rank: 100,
        route_hops: vec![
            RouteHop {
                pool: dead_pool,
                direction: arb_strategy::LegDirection {
                    swap_for_y: arb_types::SwapForY::X_TO_Y,
                    input_mint: loan_mint,
                    output_mint: mid_mint,
                },
            },
            RouteHop {
                pool: healthy_pool,
                direction: arb_strategy::LegDirection {
                    swap_for_y: arb_types::SwapForY::Y_TO_X,
                    input_mint: mid_mint,
                    output_mint: loan_mint,
                },
            },
        ],
        route_dexes: vec!["Meteora-DLMM", "Raydium-CLMM"],
        route_ranks: vec![100, 100],
    };

    assert!(super::run::is_dead_pool_rejection_code(
        "insufficient_bin_array_coverage"
    ));
    assert!(super::run::is_dead_pool_rejection_code(
        "no_initialized_tick_in_range"
    ));
    assert!(!super::run::is_dead_pool_rejection_code(
        "stale_or_incoherent_state"
    ));
    assert!(!super::run::is_dead_pool_rejection_code("marginal_spread"));

    let bin_reason = format!(
        "risk rejection: pool inactive or incompatible: pool {dead_pool}: no bin array with liquidity within take range 16"
    );
    assert_eq!(
        super::run::dead_pool_pubkey_from_reason(&bin_reason, &candidate),
        Some(dead_pool)
    );
    assert_eq!(
        super::run::dead_pool_pubkey_from_reason("snapshot stale: age 3 slots", &candidate),
        None
    );

    let now = Instant::now();
    let mut blacklist = HashMap::new();
    blacklist.insert(dead_pool, now + Duration::from_secs(60));
    assert_eq!(
        super::run::candidate_dead_pool_retry_at(&candidate, &mut blacklist, now),
        Some(now + Duration::from_secs(60))
    );
    assert!(blacklist.contains_key(&dead_pool));
    assert!(!blacklist.contains_key(&healthy_pool));

    // After TTL expiry, the pool is evicted and eligible again.
    assert!(super::run::candidate_dead_pool_retry_at(
        &candidate,
        &mut blacklist,
        now + Duration::from_secs(61)
    )
    .is_none());
    assert!(blacklist.is_empty());
}

#[test]
fn ws_initial_confirmation_waits_for_async_reconnect_and_isolates_failed_shards() {
    let mut polls = 0usize;
    let ready = super::run::wait_for_ws_shard_confirmations(
        2,
        Duration::from_millis(250),
        Duration::from_millis(5),
        || {
            polls = polls.saturating_add(1);
            polls >= 3
        },
    );
    assert!(ready);
    assert_eq!(polls, 3);

    // Zero shards returns immediately without polling.
    let mut zero_polls = 0usize;
    assert!(super::run::wait_for_ws_shard_confirmations(
        0,
        Duration::from_millis(50),
        Duration::from_millis(5),
        || {
            zero_polls = zero_polls.saturating_add(1);
            false
        }
    ));
    assert_eq!(zero_polls, 0);

    // Timeout returns false when shards never confirm.
    assert!(!super::run::wait_for_ws_shard_confirmations(
        1,
        Duration::from_millis(20),
        Duration::from_millis(5),
        || false
    ));

    // Partial shard confirmation preserves healthy shard keys only.
    let k1 = Pubkey::new_unique();
    let k2 = Pubkey::new_unique();
    let k3 = Pubkey::new_unique();
    let confirmed =
        super::run::confirmed_ws_keys_for_shards(&[vec![k1], vec![k2, k3]], &[false, true]);
    assert!(!confirmed.contains(&k1));
    assert!(confirmed.contains(&k2));
    assert!(confirmed.contains(&k3));
    assert_eq!(confirmed.len(), 2);
}

#[test]
fn helius_gpa_v2_builds_cursor_request_and_parses_base64_page() {
    use base64::Engine as _;

    let program = Pubkey::new_unique();
    let owner = Pubkey::new_unique();
    let account_key = Pubkey::new_unique();
    let disc = [33u8, 11, 49, 98, 181, 101, 177, 13];

    let req = super::discovery::build_gpa_v2_request(&program, &disc, 904, 2_500, Some("cursor-1"));
    assert_eq!(req["method"], "getProgramAccountsV2");
    assert_eq!(req["params"][0], program.to_string());
    assert_eq!(req["params"][1]["limit"], 2_500);
    assert_eq!(req["params"][1]["paginationKey"], "cursor-1");
    assert_eq!(req["params"][1]["filters"][1]["dataSize"], 904);
    assert!(super::discovery::is_helius_rpc_url(
        "https://mainnet.helius-rpc.com/?api-key=redacted"
    ));
    assert!(!super::discovery::is_helius_rpc_url(
        "https://api.mainnet-beta.solana.com"
    ));

    let payload = vec![1u8, 2, 3, 4, 5];
    let page = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "accounts": [{
                "pubkey": account_key.to_string(),
                "account": {
                    "lamports": 123456,
                    "owner": owner.to_string(),
                    "executable": false,
                    "rentEpoch": 0,
                    "data": [base64::engine::general_purpose::STANDARD.encode(&payload), "base64"]
                }
            }],
            "paginationKey": "cursor-2"
        }
    });
    let (accounts, next) = super::discovery::parse_gpa_v2_page(&page).expect("parse gpaV2 page");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].0, account_key);
    assert_eq!(accounts[0].1.owner, owner);
    assert_eq!(accounts[0].1.lamports, 123456);
    assert_eq!(accounts[0].1.data, payload);
    assert_eq!(next.as_deref(), Some("cursor-2"));

    let rpc_err = serde_json::json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}});
    assert!(super::discovery::parse_gpa_v2_page(&rpc_err).is_err());
}

#[test]
fn helius_priority_fee_level_parser_uses_integer_ceil_without_floats() {
    assert_eq!(
        super::pricing::parse_priority_fee_level_ceil_u64(&serde_json::json!(2554)),
        Some(2554)
    );
    assert_eq!(
        super::pricing::parse_priority_fee_level_ceil_u64(&serde_json::json!(2554.0)),
        Some(2554)
    );
    assert_eq!(
        super::pricing::parse_priority_fee_level_ceil_u64(&serde_json::json!(2554.01)),
        Some(2555)
    );
    assert_eq!(
        super::pricing::parse_priority_fee_level_ceil_u64(&serde_json::json!(-1)),
        None
    );
    assert_eq!(
        super::pricing::parse_priority_fee_level_ceil_u64(&serde_json::json!("1e5")),
        None
    );

    let levels = serde_json::json!({
        "low": 0.0,
        "medium": 2554.0,
        "high": 5943.2,
        "veryHigh": 1000000.0
    });
    assert_eq!(
        super::pricing::select_helius_priority_fee_level(&levels, 2_000),
        Some(("low", 0))
    );
    assert_eq!(
        super::pricing::select_helius_priority_fee_level(&levels, 5_000),
        Some(("medium", 2554))
    );
    assert_eq!(
        super::pricing::select_helius_priority_fee_level(&levels, 7_500),
        Some(("high", 5944))
    );
    assert_eq!(
        super::pricing::select_helius_priority_fee_level(&levels, 9_000),
        Some(("veryHigh", 1_000_000))
    );
    assert_eq!(
        super::pricing::select_helius_priority_fee_level(&levels, 9_500),
        Some(("veryHigh", 1_000_000))
    );
}
