use super::snapshot::snapshot_batches;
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
