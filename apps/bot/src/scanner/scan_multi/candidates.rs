use super::*;
use arb_strategy::graph::RouteGraph;
use std::collections::{BTreeMap, HashSet};

/// Identity for a two-pool cycle. The Bellman quote optimizer hydrates
/// both directions of each pool and searches the two-pool graph itself, so
/// reversing the candidate's pool order must not schedule a duplicate exact
/// quote. Loan mint and flash reserve remain part of identity because they
/// have different repayment/fee/liquidity semantics.
pub(super) fn two_leg_candidate_identity(
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    wsol_reserve: Option<Pubkey>,
    pool_a: Pubkey,
    pool_b: Pubkey,
) -> (Pubkey, Pubkey, Option<Pubkey>, Pubkey, Pubkey) {
    let (first_pool, second_pool) = if pool_a <= pool_b {
        (pool_a, pool_b)
    } else {
        (pool_b, pool_a)
    };
    (
        flash_reserve,
        loan_mint,
        wsol_reserve,
        first_pool,
        second_pool,
    )
}

pub(super) fn build_candidates(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
    wsol_reserve: Option<Pubkey>,
) -> Vec<Candidate> {
    build_candidates_bounded(pools, reserves, wsol_reserve, usize::MAX).0
}

/// Scanner-only bounded two-leg materialization. Each economic candidate has
/// two pool-order variants, so at most twice the requested route budget is
/// generated before duplicate directions are collapsed.
pub(super) fn build_candidates_bounded(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
    wsol_reserve: Option<Pubkey>,
    max_candidates: usize,
) -> (Vec<Candidate>, bool) {
    if max_candidates == 0 {
        return (Vec::new(), false);
    }
    let inventory_pools = pools
        .iter()
        .map(|pool| crate::universe::InventoryPool {
            key: pool.key,
            mint_x: pool.mint_x,
            mint_y: pool.mint_y,
            dex: pool.dex.to_string(),
            rank: pool.rank,
        })
        .collect::<Vec<_>>();
    let pool_ranks = pools
        .iter()
        .map(|pool| (pool.key, pool.rank))
        .collect::<HashMap<_, _>>();
    let pool_by_key = pools
        .iter()
        .map(|pool| (pool.key, pool))
        .collect::<HashMap<_, _>>();
    let mut ordered_reserves = reserves.values().cloned().collect::<Vec<_>>();
    // Apply the fee/liquidity preference before bounded loop materialization;
    // sorting after the route cap would already have discarded alternatives.
    ordered_reserves.sort_by(|a, b| {
        a.mint
            .cmp(&b.mint)
            .then(b.price_fresh.cmp(&a.price_fresh))
            .then(a.flash_fee_sf.cmp(&b.flash_fee_sf))
            .then(b.available_liquidity.cmp(&a.available_liquidity))
            .then(a.key.cmp(&b.key))
    });
    let inventory_reserves = ordered_reserves
        .iter()
        .map(|reserve| crate::universe::InventoryReserve {
            key: reserve.key,
            mint: reserve.mint,
        })
        .collect::<Vec<_>>();

    let loop_budget = max_candidates.saturating_mul(2).max(1);
    let bounded_loops =
        crate::universe::two_leg_loops_bounded(&inventory_pools, &inventory_reserves, loop_budget);
    let loop_limit_reached = bounded_loops.len() >= loop_budget;
    let mut seen_cycle_identities = HashSet::new();
    let mut candidates = Vec::with_capacity(max_candidates.min(pools.len().saturating_mul(2)));
    for loop_def in bounded_loops {
        let identity = two_leg_candidate_identity(
            loop_def.flash_reserve,
            loop_def.loan_mint,
            wsol_reserve,
            loop_def.pool_a,
            loop_def.pool_b,
        );
        if !seen_cycle_identities.insert(identity) {
            continue;
        }
        let Some(pool_a) = pool_by_key.get(&loop_def.pool_a).copied() else {
            continue;
        };
        let Some(pool_b) = pool_by_key.get(&loop_def.pool_b).copied() else {
            continue;
        };
        let Some(direction_a) = direction_for_pool(pool_a, loop_def.loan_mint, loop_def.mid_mint)
        else {
            continue;
        };
        let Some(direction_b) = direction_for_pool(pool_b, loop_def.mid_mint, loop_def.loan_mint)
        else {
            continue;
        };
        candidates.push(Candidate {
            flash_reserve: loop_def.flash_reserve,
            wsol_reserve,
            loan_mint: loop_def.loan_mint,
            mid_mint: loop_def.mid_mint,
            pool_a: loop_def.pool_a,
            pool_a_dex: intern_dex(&loop_def.pool_a_dex),
            pool_a_rank: pool_ranks
                .get(&loop_def.pool_a)
                .copied()
                .unwrap_or_default(),
            pool_b: loop_def.pool_b,
            pool_b_dex: intern_dex(&loop_def.pool_b_dex),
            pool_b_rank: pool_ranks
                .get(&loop_def.pool_b)
                .copied()
                .unwrap_or_default(),
            route_hops: vec![
                RouteHop {
                    pool: loop_def.pool_a,
                    direction: direction_a,
                },
                RouteHop {
                    pool: loop_def.pool_b,
                    direction: direction_b,
                },
            ],
            route_dexes: vec![pool_a.dex, pool_b.dex],
            route_ranks: vec![pool_a.rank, pool_b.rank],
        });
    }
    // Rank by bottleneck depth BEFORE applying the candidate cap, so under
    // budget pressure the deepest routes survive. The loop budget above is
    // only 2x the candidate budget and (after universe depth-first pair
    // emission) already front-loads deep pairs; this stable sort is the
    // second guard and preserves emission order — including cheapest-first
    // reserve order — whenever depths tie (e.g. all-zero unknown ranks).
    candidates.sort_by_key(|a| std::cmp::Reverse(candidate_liquidity_score(a)));
    candidates.truncate(max_candidates);
    let limit_reached = loop_limit_reached || candidates.len() >= max_candidates;
    (candidates, limit_reached)
}

/// Phase 21 P0-1 discovery accounting: explicit funnel counts so budget
/// truncation and pair/DEX distribution are measurable instead of inferred
/// from a single boolean. Heuristic ordering (depth rank) only prioritizes;
/// no pool is pruned by an unproven liquidity/price bound here — the only
/// reductions are the configured per-pair pools/routes caps and the route
/// budgets, each recorded in `truncation_reasons` when binding.
#[derive(Debug, Clone, Default)]
pub(super) struct GlobalCandidateBuildAccounting {
    pub pools_input: usize,
    pub pools_in_graph: usize,
    pub pairs_in_graph: usize,
    pub routes_2hop_raw: usize,
    pub routes_3hop_raw: usize,
    pub candidates_output: usize,
    pub limit_reached: bool,
    pub truncation_reasons: Vec<String>,
    pub routes_per_first_pair: std::collections::BTreeMap<(Pubkey, Pubkey), usize>,
    pub hop_dex_appearances: std::collections::BTreeMap<String, usize>,
}

/// Build bounded arbitrage cycles for every loan mint whose lamport-cost
/// conversion is available. WSOL uses an exact 1:1 lamport identity and does
/// not require a Kamino USD oracle; other loan mints require both a fresh
/// reserve price and a fresh WSOL price anchor.
pub(super) fn build_global_candidates(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
    wsol_reserve: Option<Pubkey>,
    max_hops: usize,
    max_routes: usize,
    max_cycles_per_reserve: usize,
) -> (Vec<Candidate>, bool) {
    let (candidates, limit_reached, _accounting) = build_global_candidates_with_accounting(
        pools,
        reserves,
        wsol_reserve,
        max_hops,
        max_routes,
        max_cycles_per_reserve,
    );
    (candidates, limit_reached)
}

/// Accounting-returning form of [`build_global_candidates`].
#[allow(clippy::too_many_arguments)]
pub(super) fn build_global_candidates_with_accounting(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
    wsol_reserve: Option<Pubkey>,
    max_hops: usize,
    max_routes: usize,
    max_cycles_per_reserve: usize,
) -> (Vec<Candidate>, bool, GlobalCandidateBuildAccounting) {
    let mut accounting = GlobalCandidateBuildAccounting {
        pools_input: pools.len(),
        ..Default::default()
    };
    if max_routes == 0 || max_cycles_per_reserve == 0 {
        accounting
            .truncation_reasons
            .push("zero_route_budget".to_string());
        return (Vec::new(), false, accounting);
    }

    let mut graph = RouteGraph::new();
    let mut pool_by_key = HashMap::with_capacity(pools.len());
    // Insert pools in descending executable-liquidity rank so DFS cycle
    // discovery (insertion-ordered adjacency) explores the deepest pools
    // first regardless of inventory file grouping by venue. Exact quotes
    // remain the profitability authority; this only orders discovery.
    let mut ordered_pools: Vec<&Pool> = pools.iter().collect();
    ordered_pools.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then_with(|| a.dex.cmp(b.dex))
            .then_with(|| a.key.cmp(&b.key))
    });
    // Per-pair pool cap (`SCAN_MAX_POOLS_PER_PAIR`, default 8): rank order
    // above keeps the deepest pools of each mint pair, so a saturated
    // SOL/USDC pair cannot occupy every graph edge while mid-cap pairs are
    // starved of adjacency. Zero disables the cap.
    let max_pools_per_pair = configured_max_pools_per_pair();
    let mut pools_per_pair: HashMap<(Pubkey, Pubkey), usize> = HashMap::new();
    for pool in ordered_pools {
        let pair = if pool.mint_x < pool.mint_y {
            (pool.mint_x, pool.mint_y)
        } else {
            (pool.mint_y, pool.mint_x)
        };
        let pair_count = pools_per_pair.entry(pair).or_default();
        if *pair_count >= max_pools_per_pair {
            continue;
        }
        *pair_count = pair_count.saturating_add(1);
        pool_by_key.insert(pool.key, pool);
        let mechanism = match pool.dex {
            "Meteora-DLMM" => PoolMechanism::SingleBinLadder,
            "Raydium-CLMM" => PoolMechanism::ConcentratedTick,
            "Raydium-CPMM" => PoolMechanism::ConstantProduct,
            "Raydium-AMMv4" => PoolMechanism::ConstantProduct,
            // Stable lookup-table curve: no rational segment model; the
            // hydrated adapter is authoritative at exact-quote time.
            "Raydium-Stable" => PoolMechanism::Unknown,
            // DAMM v2 has mode-dependent curve shapes. The hydrated adapter
            // supplies the authoritative mechanism during exact evaluation.
            "DAMM-V2" => PoolMechanism::Unknown,
            // DAMM v1 constant-product pools only: the adapter rejects
            // Stable-curve pools at exact-quote time (fail-closed), so the
            // graph may draft them but evaluation is authoritative.
            "DAMM-V1" => PoolMechanism::ConstantProduct,
            "DLMM-Pro" => PoolMechanism::ConcentratedTick,
            "Orca-Whirlpool" => PoolMechanism::ConcentratedTick,
            "Pump" => PoolMechanism::ConstantProduct,
            _ => continue,
        };
        graph.add_bidirectional_pool(pool.key, pool.mint_x, pool.mint_y, mechanism, None, None);
    }

    accounting.pools_in_graph = graph.pool_count();
    {
        let mut pairs: std::collections::HashSet<(Pubkey, Pubkey)> = HashSet::new();
        for pool in pool_by_key.values() {
            pairs.insert(if pool.mint_x < pool.mint_y {
                (pool.mint_x, pool.mint_y)
            } else {
                (pool.mint_y, pool.mint_x)
            });
        }
        accounting.pairs_in_graph = pairs.len();
    }
    let mut loan_reserves = reserves
        .values()
        .filter(|reserve| {
            reserve.mint == WSOL_MINT || (wsol_reserve.is_some() && reserve.price_fresh)
        })
        .cloned()
        .collect::<Vec<_>>();
    loan_reserves.sort_by(|a, b| {
        let a_cost_ready = a.mint == WSOL_MINT || a.price_fresh;
        let b_cost_ready = b.mint == WSOL_MINT || b.price_fresh;
        b_cost_ready
            .cmp(&a_cost_ready)
            .then(a.mint.cmp(&b.mint))
            .then(b.price_fresh.cmp(&a.price_fresh))
            .then(a.flash_fee_sf.cmp(&b.flash_fee_sf))
            .then(b.available_liquidity.cmp(&a.available_liquidity))
            .then(a.key.cmp(&b.key))
    });
    // Pareto-frontier reserve filtering per loan mint: retain a reserve iff
    // no already-kept reserve of the same mint dominates it in freshness, fee,
    // AND available borrow liquidity. Dominated reserves (same/higher fee and
    // same/lower liquidity) can never yield a strictly better realizable net
    // profit, whereas a higher-fee reserve with strictly higher liquidity IS
    // preserved so large-borrow opportunities are never dropped.
    loan_reserves = filter_pareto_reserves_per_mint(loan_reserves);
    // Preserve every non-dominated reserve for a mint. Each reserve has
    // distinct borrow liquidity and flash-fee terms; collapsing the Pareto
    // frontier to one reserve hides larger-borrow opportunities. Per-reserve
    // graph budgets plus the global round-robin route cap bound the work.

    // Generate a small, deterministic route set for each non-dominated reserve
    // first, then merge round-robin. This prevents the first reserve with many
    // graph cycles from consuming the entire global route budget.
    let per_reserve_budget = max_routes.min(max_cycles_per_reserve);
    let max_routes_per_pair = configured_max_routes_per_pair();
    let mut reserve_candidates = Vec::with_capacity(loan_reserves.len());
    let mut seen_routes = HashSet::new();
    let mut seen_two_leg_identities = HashSet::new();
    let mut routes_per_pair: HashMap<(Pubkey, Pubkey, (Pubkey, Pubkey), usize), usize> =
        HashMap::new();
    let mut reserve_search_truncated = false;
    // Tier-4 generation opt-in (see tiered generation below).
    let allow_4hop = std::env::var("SCAN_ENABLE_4HOP")
        .map(|value| value.trim() == "1" || value.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    for reserve in loan_reserves {
        // Explicit two-hop vs 3+ hop budget split. Two-hop cycles first:
        // same-pair two-pool loops are where cross-venue dislocations most
        // often survive to exact quotes (and they pay only two swap fees).
        // The unbounded DFS otherwise spends the per-reserve budget on deep
        // paths through early pools before enumerating direct return edges.
        // When `max_hops >= 3`, ~40% of the per-reserve budget is reserved
        // for 3+ hop triangular routes (floor division, so tiny budgets of
        // 1-2 stay entirely two-hop); unused two-hop budget backfills the
        // multi-hop share. The multi-hop fetch over-requests by the two-hop
        // budget because `discover_cycles` has no minimum-hop parameter and
        // its head can be saturated with the already-discovered two-hop
        // routes, which are then filtered out by hop count.
        let multi_hop_reserve = if max_hops >= 3 {
            per_reserve_budget.saturating_mul(40) / 100
        } else {
            0
        };
        let two_hop_budget = per_reserve_budget.saturating_sub(multi_hop_reserve);
        // Phase 21 P0-1: pair-fair round-robin enumeration replaces the
        // depth-first scan that exhausted the budget on the first few
        // intermediate mints (Phase 20 RC-01).
        let two_hop_routes =
            graph.discover_two_hop_cycles_fair(reserve.key, reserve.mint, two_hop_budget);
        accounting.routes_2hop_raw = accounting
            .routes_2hop_raw
            .saturating_add(two_hop_routes.len());
        let mut routes = two_hop_routes.clone();
        let mut multi_fetch_truncated = false;
        // Hop-tiered generation (throughput): depth-3 DFS is orders of
        // magnitude cheaper than depth->=4 exploration, which did not
        // complete in >14 min (debug) / >8 min (release) over the full
        // 9,305-pool universe. Tier 3 runs whenever the configured hop
        // limit allows it; tier 4 runs only under the explicit
        // SCAN_ENABLE_4HOP=1 opt-in. Admission selectivity for hops>=3
        // (multi-venue routes only) is applied in the candidate loop
        // below; exact quotes remain the profitability authority for
        // every admitted route.
        if max_hops >= 3 {
            let unused_two_hop = two_hop_budget.saturating_sub(two_hop_routes.len());
            let multi_hop_budget = multi_hop_reserve.saturating_add(unused_two_hop);
            // Phase 21 P0-1: exact three-hop pair-fair enumeration replaces
            // the over-fetch-and-filter DFS whose head was saturated with
            // already-discovered two-hop routes.
            let tier3_routes =
                graph.discover_three_hop_cycles_fair(reserve.key, reserve.mint, multi_hop_budget);
            accounting.routes_3hop_raw = accounting
                .routes_3hop_raw
                .saturating_add(tier3_routes.len());
            multi_fetch_truncated |= tier3_routes.len() >= multi_hop_budget;
            routes.extend(tier3_routes);
            if allow_4hop && max_hops >= 4 {
                let tier4_budget = multi_hop_budget / 2;
                if tier4_budget > 0 {
                    let tier4_fetch_budget = tier4_budget
                        .saturating_add(two_hop_budget)
                        .saturating_add(multi_hop_budget);
                    let tier4_fetch =
                        graph.discover_cycles(reserve.key, reserve.mint, 4, tier4_fetch_budget);
                    multi_fetch_truncated |= tier4_fetch.len() >= tier4_fetch_budget;
                    routes.extend(
                        tier4_fetch
                            .into_iter()
                            .filter(|route| route.hops.len() == 4)
                            .take(tier4_budget),
                    );
                }
            }
        }
        if routes.len() >= per_reserve_budget || multi_fetch_truncated {
            reserve_search_truncated = true;
        }
        // Rank routes by DEPTH before the per-pair route cap below is
        // applied: bottleneck (weakest-pool) rank desc, then aggregate rank
        // desc, then distinct-DEX count desc as the tiebreak. Depth-first
        // ordering means the cap retains the deepest routes per pair; routes
        // across several venues survive whenever their pools are deep enough
        // to rank inside the cap, so venue diversity is preserved among
        // deep routes rather than by admitting shallow cross-venue routes
        // ahead of deep same-venue ones (the previous cross-DEX-first key).
        // Unknown depth (rank 0 / pool missing from the map) sorts last.
        // Stable sort keeps graph discovery order on full ties.
        routes.sort_by(|a, b| {
            let distinct_dexes = |route: &arb_strategy::graph::MultiHopRoute| {
                route
                    .hops
                    .iter()
                    .filter_map(|hop| pool_by_key.get(&hop.pool).map(|pool| pool.dex))
                    .collect::<HashSet<&str>>()
                    .len()
            };
            route_depth_key(&b.hops, &pool_by_key)
                .cmp(&route_depth_key(&a.hops, &pool_by_key))
                .then_with(|| distinct_dexes(b).cmp(&distinct_dexes(a)))
        });

        let mut candidates_for_reserve = Vec::with_capacity(routes.len());
        for route in routes {
            let Some(first) = route.hops.first() else {
                continue;
            };
            let Some(last) = route.hops.last() else {
                continue;
            };
            let Some(first_pool) = pool_by_key.get(&first.pool) else {
                continue;
            };
            let Some(last_pool) = pool_by_key.get(&last.pool) else {
                continue;
            };
            // Generation selectivity for multi-hop routes: hops>=3 must
            // span at least two DEXs. Single-venue triangular paths are
            // overwhelmingly dominated by the direct two-hop cycle on the
            // same pools, so generation budget is spent where
            // cross-venue dislocation is actually possible. This gates
            // discovery only; exact quotes remain authoritative.
            if route.hops.len() >= 3 {
                let distinct_dexes: HashSet<&str> = route
                    .hops
                    .iter()
                    .filter_map(|hop| pool_by_key.get(&hop.pool).map(|pool| pool.dex))
                    .collect();
                if distinct_dexes.len() < 2 {
                    continue;
                }
            }
            let route_identity = route
                .hops
                .iter()
                .map(|hop| (hop.pool, hop.direction.swap_for_y.0))
                .collect::<Vec<_>>();
            if !seen_routes.insert((reserve.key, reserve.mint, route_identity)) {
                continue;
            }
            // Two-hop cycles are also direction-symmetric: the reversed
            // loan->mid->loan traversal over the same two pools is the same
            // economic candidate (the exact optimizer explores both pool
            // directions itself), so collapse it via the shared two-leg
            // identity instead of spending a second exact quote on it.
            if route.hops.len() == 2 {
                let identity = two_leg_candidate_identity(
                    reserve.key,
                    reserve.mint,
                    wsol_reserve,
                    first.pool,
                    last.pool,
                );
                if !seen_two_leg_identities.insert(identity) {
                    continue;
                }
            }
            // Per-pair route cap (`SCAN_MAX_ROUTES_PER_PAIR`, default 16),
            // scoped to this exact reserve, loan mint, first-hop pair, AND
            // hop-count bucket (2 vs 3+). Otherwise deep 2-hop cycles fill
            // the pair cap and starve cross-venue 3-hop triangular routes.
            let hop_bucket = route.hops.len().min(3);
            let pair_key = (
                reserve.key,
                reserve.mint,
                if first.direction.input_mint < first.direction.output_mint {
                    (first.direction.input_mint, first.direction.output_mint)
                } else {
                    (first.direction.output_mint, first.direction.input_mint)
                },
                hop_bucket,
            );
            let bucket_cap = if hop_bucket >= 3 {
                (max_routes_per_pair / 2).max(4).min(max_routes_per_pair)
            } else {
                max_routes_per_pair
            };
            let pair_route_count = routes_per_pair.entry(pair_key).or_default();
            if *pair_route_count >= bucket_cap {
                continue;
            }
            *pair_route_count = pair_route_count.saturating_add(1);
            let route_dexes = route
                .hops
                .iter()
                .filter_map(|hop| pool_by_key.get(&hop.pool).map(|pool| pool.dex))
                .collect::<Vec<_>>();
            let route_ranks = route
                .hops
                .iter()
                .filter_map(|hop| pool_by_key.get(&hop.pool).map(|pool| pool.rank))
                .collect::<Vec<_>>();
            if route_dexes.len() != route.hops.len() || route_ranks.len() != route.hops.len() {
                continue;
            }
            {
                let first_pair = if first.direction.input_mint < first.direction.output_mint {
                    (first.direction.input_mint, first.direction.output_mint)
                } else {
                    (first.direction.output_mint, first.direction.input_mint)
                };
                *accounting
                    .routes_per_first_pair
                    .entry(first_pair)
                    .or_default() += 1;
                for dex in &route_dexes {
                    *accounting
                        .hop_dex_appearances
                        .entry((*dex).to_string())
                        .or_default() += 1;
                }
            }
            candidates_for_reserve.push(Candidate {
                flash_reserve: reserve.key,
                wsol_reserve,
                loan_mint: reserve.mint,
                mid_mint: first.direction.output_mint,
                pool_a: first.pool,
                pool_a_dex: first_pool.dex,
                pool_a_rank: first_pool.rank,
                pool_b: last.pool,
                pool_b_dex: last_pool.dex,
                pool_b_rank: last_pool.rank,
                route_dexes,
                route_ranks,
                route_hops: route.hops,
            });
        }
        reserve_candidates.push(candidates_for_reserve);
    }

    // Tiered merge: cycles whose pools all carry a positive liquidity
    // rank are picked first (round-robin across reserves); dormant
    // rank-0 cycles only fill leftover budget. Dead-inventory pools
    // (majority of DLMM entries by count in targeted inventories)
    // otherwise consume quote evaluations on pools whose active bin
    // arrays sit outside any sane take range.
    let mut active_tiers: Vec<Vec<Candidate>> = Vec::with_capacity(reserve_candidates.len());
    let mut dormant_tiers: Vec<Vec<Candidate>> = Vec::with_capacity(reserve_candidates.len());
    for routes in &reserve_candidates {
        let (active, dormant): (Vec<Candidate>, Vec<Candidate>) = routes
            .iter()
            .cloned()
            .partition(|c| c.route_ranks.iter().all(|rank| *rank > 0));
        active_tiers.push(active);
        dormant_tiers.push(dormant);
    }
    let unpicked = |tiers: &[Vec<Candidate>], cursors: &[usize]| -> bool {
        tiers
            .iter()
            .zip(cursors.iter())
            .any(|(routes, cursor)| *cursor < routes.len())
    };
    let mut candidates = Vec::with_capacity(max_routes.min(reserve_candidates.len() * 2));
    let mut candidates_skipped_by_global_budget = false;
    for tiers in [active_tiers, dormant_tiers] {
        let mut cursors = vec![0usize; tiers.len()];
        loop {
            let mut appended = false;
            for (index, reserve_routes) in tiers.iter().enumerate() {
                if candidates.len() >= max_routes {
                    break;
                }
                if let Some(candidate) = reserve_routes.get(cursors[index]) {
                    candidates.push(candidate.clone());
                    cursors[index] = cursors[index].saturating_add(1);
                    appended = true;
                }
            }
            if !appended || candidates.len() >= max_routes {
                break;
            }
        }
        if unpicked(&tiers, &cursors) {
            candidates_skipped_by_global_budget = true;
        }
        if candidates.len() >= max_routes {
            // Remaining tiers are entirely unpicked once the budget is
            // exhausted; the flag above already reflects this tier, and
            // later tiers only reinforce the same conclusion.
            candidates_skipped_by_global_budget = true;
            break;
        }
    }
    let limit_reached = reserve_search_truncated
        || candidates_skipped_by_global_budget
        || candidates.len() >= max_routes;
    accounting.candidates_output = candidates.len();
    accounting.limit_reached = limit_reached;
    if reserve_search_truncated {
        accounting
            .truncation_reasons
            .push("per_reserve_route_budget".to_string());
    }
    if candidates_skipped_by_global_budget {
        accounting
            .truncation_reasons
            .push("global_route_budget".to_string());
    }
    (candidates, limit_reached, accounting)
}

/// `SCAN_MAX_POOLS_PER_PAIR` (default 8): maximum graph pools kept per
/// unordered mint pair. Zero disables the cap.
pub(super) fn configured_max_pools_per_pair() -> usize {
    configured_pair_cap("SCAN_MAX_POOLS_PER_PAIR", 8)
}

/// `SCAN_MAX_ROUTES_PER_PAIR` (default 16): maximum materialized routes per
/// (loan mint, first-leg mint pair). Zero disables the cap.
pub(super) fn configured_max_routes_per_pair() -> usize {
    configured_pair_cap("SCAN_MAX_ROUTES_PER_PAIR", 16)
}

fn configured_pair_cap(env_name: &str, default: usize) -> usize {
    match std::env::var(env_name) {
        Ok(raw) => match raw.trim().parse::<usize>() {
            Ok(0) => usize::MAX,
            Ok(value) => value,
            Err(_) => default,
        },
        Err(_) => default,
    }
}

/// Filter Kamino reserves per loan mint to the non-dominated Pareto frontier
/// over `(price_fresh, flash_fee_sf, available_liquidity)`.
///
/// Reserve `k` dominates `r` when they share the same mint and:
/// - `k.price_fresh >= r.price_fresh` (for WSOL both satisfy identity pricing,
///   so freshness dominance only rejects stale non-WSOL reserves when a fresh
///   one exists),
/// - `k.flash_fee_sf <= r.flash_fee_sf`, and
/// - `k.available_liquidity >= r.available_liquidity`.
///
/// Preserves every reserve with strictly greater liquidity even at a higher
/// fee so no large-borrow opportunity is lost.
pub(super) fn filter_pareto_reserves_per_mint(mut reserves: Vec<LoanReserve>) -> Vec<LoanReserve> {
    reserves.sort_by(|a, b| {
        a.mint
            .cmp(&b.mint)
            .then(b.price_fresh.cmp(&a.price_fresh))
            .then(a.flash_fee_sf.cmp(&b.flash_fee_sf))
            .then(b.available_liquidity.cmp(&a.available_liquidity))
            .then(a.key.cmp(&b.key))
    });
    let mut kept: Vec<LoanReserve> = Vec::with_capacity(reserves.len());
    let mut current_mint: Option<Pubkey> = None;
    let mut best_liq_same_or_lower_fee: u64 = 0;
    let mut saw_fresh_for_mint = false;

    for reserve in reserves {
        if current_mint != Some(reserve.mint) {
            current_mint = Some(reserve.mint);
            best_liq_same_or_lower_fee = 0;
            saw_fresh_for_mint = false;
        }
        // If a fresh reserve already exists for this mint, a stale reserve of
        // the same mint with equal or lower liquidity is strictly dominated.
        // For WSOL, both are valid for 1:1 pricing so only fee/liquidity apply.
        let is_wsol = reserve.mint == WSOL_MINT;
        if !is_wsol && saw_fresh_for_mint && !reserve.price_fresh {
            continue;
        }
        if kept.last().is_some_and(|prev| prev.mint == reserve.mint)
            && reserve.available_liquidity <= best_liq_same_or_lower_fee
        {
            // Dominated: an already-kept reserve of the same mint has
            // fee <= this reserve's fee AND liquidity >= this reserve's
            // liquidity (with compatible freshness).
            continue;
        }
        if reserve.price_fresh {
            saw_fresh_for_mint = true;
        }
        best_liq_same_or_lower_fee = best_liq_same_or_lower_fee.max(reserve.available_liquidity);
        kept.push(reserve);
    }
    kept
}

fn direction_for_pool(pool: &Pool, input: Pubkey, output: Pubkey) -> Option<LegDirection> {
    let swap_for_y = if pool.mint_x == input && pool.mint_y == output {
        SwapForY::X_TO_Y
    } else if pool.mint_y == input && pool.mint_x == output {
        SwapForY::Y_TO_X
    } else {
        return None;
    };
    Some(LegDirection {
        swap_for_y,
        input_mint: input,
        output_mint: output,
    })
}

/// Spread exact-quote work fairly across directional DEX pairs. Within each
/// pair, prefer routes whose weaker pool has the highest inventory liquidity
/// proxy. This is a discovery priority, not a price-spread/profit estimate.
#[cfg(test)]
pub(super) fn prioritize_candidates(candidates: &mut Vec<Candidate>) {
    prioritize_candidates_with_reserves(candidates, &HashMap::new());
}

/// Within each DEX path, evaluate fresh-priced, deepest routes first, then
/// the lowest-fee Reserve alternatives. Exact sizing still decides the
/// winner; this only prevents the candidate cap from discarding deep routes
/// (or, at equal depth, cheaper Reserve variants) before they reach the
/// optimizer.
pub(super) fn prioritize_candidates_with_reserves(
    candidates: &mut Vec<Candidate>,
    reserves: &HashMap<Pubkey, LoanReserve>,
) {
    let mut buckets: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for candidate in candidates.drain(..) {
        let route_family = candidate.route_dexes.join("->");
        buckets.entry(route_family).or_default().push(candidate);
    }
    let mut iterators = buckets
        .into_values()
        .map(|mut bucket| {
            bucket.sort_by(|a, b| {
                let a_reserve = reserves.get(&a.flash_reserve);
                let b_reserve = reserves.get(&b.flash_reserve);
                let a_fee = a_reserve
                    .map(|reserve| reserve.flash_fee_sf)
                    .unwrap_or(u64::MAX);
                let b_fee = b_reserve
                    .map(|reserve| reserve.flash_fee_sf)
                    .unwrap_or(u64::MAX);
                let a_available = a_reserve
                    .map(|reserve| reserve.available_liquidity)
                    .unwrap_or(0);
                let b_available = b_reserve
                    .map(|reserve| reserve.available_liquidity)
                    .unwrap_or(0);
                let a_price_fresh = a_reserve
                    .map(|reserve| reserve.price_fresh)
                    .unwrap_or(false);
                let b_price_fresh = b_reserve
                    .map(|reserve| reserve.price_fresh)
                    .unwrap_or(false);
                // Absent reserve = unknown fee/freshness/liquidity inputs,
                // never a known zero fee. The fee fallback above is already
                // `u64::MAX` (unknown sorts last on the ascending fee key,
                // so a present zero fee still wins an equal-depth tie), and
                // absent freshness/liquidity fall back to `false`/`0`, the
                // last-sort sentinels on their descending keys. The explicit
                // known-reserve tier below closes the remaining gap: depth
                // precedes fee, so without it a deep absent-reserve route
                // could outrank a shallow present-reserve route and consume
                // downstream truncate/exact-quote budget on a candidate the
                // exact evaluator must reject for its missing reserve. This
                // mirrors `spot_filter`'s `Unknown` verdict tier (retained
                // for fail-closed exact evaluation, after every known-input
                // route) and this file's dormant-tier retention — absent
                // routes are sorted last within their freshness tier, not
                // excluded. A present reserve with fee 0 is known (`is_some`)
                // and keeps its exact prior behaviour: it joins the known
                // tier and still wins the fee tiebreak at equal depth.
                let a_reserve_known = a_reserve.is_some();
                let b_reserve_known = b_reserve.is_some();
                // Depth before fee: under the downstream exact-quote cap a
                // deep route must survive even when its reserve is pricier
                // than a shallow route's. Price freshness stays first (a
                // stale-priced route cannot be costed correctly at any
                // depth), then known-reserve, and fee still decides whenever
                // depths tie — including same-pool reserve alternatives.
                b_price_fresh
                    .cmp(&a_price_fresh)
                    .then_with(|| b_reserve_known.cmp(&a_reserve_known))
                    .then_with(|| candidate_liquidity_score(b).cmp(&candidate_liquidity_score(a)))
                    .then(a_fee.cmp(&b_fee))
                    .then_with(|| b_available.cmp(&a_available))
                    .then_with(|| a.loan_mint.cmp(&b.loan_mint))
                    .then_with(|| a.flash_reserve.cmp(&b.flash_reserve))
                    .then_with(|| a.pool_a.cmp(&b.pool_a))
                    .then_with(|| a.pool_b.cmp(&b.pool_b))
            });
            bucket.into_iter()
        })
        .collect::<Vec<_>>();
    let mut ordered = Vec::new();
    loop {
        let mut added = false;
        for bucket in &mut iterators {
            if let Some(candidate) = bucket.next() {
                ordered.push(candidate);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    *candidates = ordered;
}

/// `(bottleneck_rank, aggregate_rank)` for a discovered route: the weaker
/// pool's depth rank first (a route is only as executable as its shallowest
/// hop), then the sum of hop ranks. `(0, 0)` when any hop pool is missing
/// from the ranked map or carries unknown (zero) depth, so unknown-depth
/// routes always sort behind known-deep routes.
fn route_depth_key(hops: &[RouteHop], pool_by_key: &HashMap<Pubkey, &Pool>) -> (u128, u128) {
    if hops.is_empty() {
        return (0, 0);
    }
    let mut bottleneck = u128::MAX;
    let mut aggregate = 0u128;
    for hop in hops {
        let Some(pool) = pool_by_key.get(&hop.pool) else {
            return (0, 0);
        };
        if pool.rank == 0 {
            return (0, 0);
        }
        bottleneck = bottleneck.min(pool.rank);
        aggregate = aggregate.saturating_add(pool.rank);
    }
    (bottleneck, aggregate)
}

fn candidate_liquidity_score(candidate: &Candidate) -> (u128, u128) {
    let mut ranks = candidate.route_ranks.to_vec();
    if ranks.is_empty() {
        ranks.extend([candidate.pool_a_rank, candidate.pool_b_rank]);
    }
    if ranks.is_empty() || ranks.contains(&0) {
        return (0, 0);
    }
    let minimum = ranks.iter().copied().min().unwrap_or_default();
    let maximum = ranks.iter().copied().max().unwrap_or_default();
    (minimum, maximum)
}

pub(super) fn route_bottleneck_liquidity_rank(candidate: &Candidate) -> u128 {
    candidate_liquidity_score(candidate).0
}

/// Route taxonomy: two pools on one DEX share one program, one fee model,
/// and one adapter (and one swap can dirty both pools), while a cross-DEX
/// route prices two independent programs through two adapters. The kind is
/// reported with every evaluation so accounting is never ambiguous.
pub(super) fn route_kind(pool_a_dex: &str, pool_b_dex: &str) -> &'static str {
    if pool_a_dex == pool_b_dex {
        "same-dex-two-pool"
    } else {
        "cross-dex-two-pool"
    }
}

pub(super) fn route_kind_for_dexes(dexes: &[&str]) -> &'static str {
    if dexes.len() <= 2 {
        return route_kind(
            dexes.first().copied().unwrap_or("Unknown"),
            dexes.last().copied().unwrap_or("Unknown"),
        );
    }
    let unique = dexes.iter().copied().collect::<HashSet<_>>();
    match unique.len() {
        0 | 1 => "same-dex-multi-hop",
        2 => "cross-dex-multi-hop",
        _ => "multi-dex-multi-hop",
    }
}

fn intern_dex(dex: &str) -> &'static str {
    match dex {
        "Meteora-DLMM" => "Meteora-DLMM",
        "DAMM-V1" => "DAMM-V1",
        "DLMM-Pro" => "DLMM-Pro",
        "DAMM-V2" => "DAMM-V2",
        "Raydium-CLMM" => "Raydium-CLMM",
        "Raydium-CPMM" => "Raydium-CPMM",
        "Raydium-AMMv4" => "Raydium-AMMv4",
        "Raydium-Stable" => "Raydium-Stable",
        "Orca-Whirlpool" => "Orca-Whirlpool",
        "Pump" => "Pump",
        "Raydium" => "Raydium",
        _ => "Unknown",
    }
}

pub(super) fn count_multi_pool_pairs(pools: &[Pool]) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ranked_pool(mint_x: Pubkey, mint_y: Pubkey, dex: &'static str, rank: u128) -> Pool {
        Pool {
            key: Pubkey::new_unique(),
            mint_x,
            mint_y,
            dex,
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank,
        }
    }

    fn reserve(key: Pubkey, mint: Pubkey, fee: u64, fresh: bool) -> LoanReserve {
        LoanReserve {
            key,
            mint,
            flash_fee_sf: fee,
            available_liquidity: 10_000_000,
            price_fresh: fresh,
        }
    }

    #[test]
    fn bounded_candidates_keep_deepest_pair_under_cap_pressure() {
        // (ii) With a one-candidate budget, the deep CLMM/CLMM pair
        // (300k/200k) must survive instead of a shallow cross-venue pair
        // involving the 100k DLMM pool.
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let deep_a = ranked_pool(mint_x, mint_y, "Raydium-CLMM", 300_000);
        let deep_b = ranked_pool(mint_x, mint_y, "Raydium-CLMM", 200_000);
        let shallow = ranked_pool(mint_x, mint_y, "Meteora-DLMM", 100_000);
        let reserve_key = Pubkey::new_unique();
        let reserves = HashMap::from([(reserve_key, reserve(reserve_key, mint_x, 10, true))]);
        let (candidates, _) = build_candidates_bounded(
            &[shallow, deep_a.clone(), deep_b.clone()],
            &reserves,
            None,
            1,
        );
        assert_eq!(candidates.len(), 1);
        let mut kept = vec![candidates[0].pool_a, candidates[0].pool_b];
        kept.sort();
        let mut expected = vec![deep_a.key, deep_b.key];
        expected.sort();
        assert_eq!(kept, expected, "deepest pair retained under the cap");
        assert_eq!(route_bottleneck_liquidity_rank(&candidates[0]), 200_000);
    }

    #[test]
    fn global_candidates_preserve_pareto_reserves_for_same_loan_mint() {
        let mint = WSOL_MINT;
        let mid = Pubkey::new_unique();
        let pools = [
            ranked_pool(mint, mid, "Meteora-DLMM", 300_000),
            ranked_pool(mint, mid, "Raydium-CLMM", 200_000),
        ];
        let cheap_key = Pubkey::new_unique();
        let deep_key = Pubkey::new_unique();
        let mut cheap = reserve(cheap_key, mint, 10, true);
        cheap.available_liquidity = 1_000_000;
        let mut deep = reserve(deep_key, mint, 20, true);
        deep.available_liquidity = 2_000_000;
        let reserves = HashMap::from([(cheap_key, cheap), (deep_key, deep)]);

        let (candidates, _) = build_global_candidates(&pools, &reserves, None, 2, 10, 10);
        let selected_reserves = candidates
            .iter()
            .map(|candidate| candidate.flash_reserve)
            .collect::<HashSet<_>>();

        assert_eq!(candidates.len(), 2);
        assert_eq!(selected_reserves, HashSet::from([cheap_key, deep_key]));
    }

    #[test]
    fn prioritize_orders_deeper_route_before_cheaper_shallow_route() {
        // (ii) Depth outranks flash fee in exact-quote scheduling: the deep
        // route on the pricier reserve is evaluated before the shallow route
        // on the cheap reserve.
        let mint = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let deep_reserve_key = Pubkey::new_unique();
        let cheap_reserve_key = Pubkey::new_unique();
        let make = |id: u8, flash_reserve: Pubkey, rank: u128| Candidate {
            flash_reserve,
            wsol_reserve: None,
            loan_mint: mint,
            mid_mint: mid,
            pool_a: Pubkey::new_from_array([id; 32]),
            pool_a_dex: "Meteora-DLMM",
            pool_a_rank: rank,
            pool_b: Pubkey::new_from_array([id.wrapping_add(1); 32]),
            pool_b_dex: "Raydium-CLMM",
            pool_b_rank: rank,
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
            route_dexes: vec!["Meteora-DLMM", "Raydium-CLMM"],
            route_ranks: vec![rank, rank],
        };
        let reserves = HashMap::from([
            (
                deep_reserve_key,
                reserve(deep_reserve_key, mint, 1_000, true),
            ),
            (
                cheap_reserve_key,
                reserve(cheap_reserve_key, mint, 10, true),
            ),
        ]);
        let mut candidates = vec![
            make(1, cheap_reserve_key, 100_000),
            make(3, deep_reserve_key, 500_000),
        ];
        prioritize_candidates_with_reserves(&mut candidates, &reserves);
        assert_eq!(candidates[0].flash_reserve, deep_reserve_key);
        assert_eq!(route_bottleneck_liquidity_rank(&candidates[0]), 500_000);
    }

    #[test]
    fn absent_reserve_never_outranks_present_zero_fee_but_present_zero_unchanged() {
        // Absent reserve = unknown fee, not a known zero fee: the candidate
        // must land in the unknown tier after every present-reserve
        // candidate in its bucket (mirroring `spot_filter`'s `Unknown`
        // verdict), even when it is deeper. A present zero fee is a known
        // zero and keeps the prior behaviour exactly.
        let mint = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let make = |id: u8, flash_reserve: Pubkey, rank: u128| Candidate {
            flash_reserve,
            wsol_reserve: None,
            loan_mint: mint,
            mid_mint: mid,
            pool_a: Pubkey::new_from_array([id; 32]),
            pool_a_dex: "Meteora-DLMM",
            pool_a_rank: rank,
            pool_b: Pubkey::new_from_array([id.wrapping_add(1); 32]),
            pool_b_dex: "Raydium-CLMM",
            pool_b_rank: rank,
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
            route_dexes: vec!["Meteora-DLMM", "Raydium-CLMM"],
            route_ranks: vec![rank, rank],
        };

        // Deep absent-reserve route vs shallow present reserve with a known
        // zero fee (stale-priced, so both share the freshness tier and only
        // the known-reserve tier separates them). Before the known-reserve
        // tier, depth decided first and the absent route sorted ahead.
        let absent_key = Pubkey::new_unique();
        let present_zero_key = Pubkey::new_unique();
        let reserves =
            HashMap::from([(present_zero_key, reserve(present_zero_key, mint, 0, false))]);
        let mut candidates = vec![
            make(1, absent_key, 500_000),
            make(3, present_zero_key, 100_000),
        ];
        prioritize_candidates_with_reserves(&mut candidates, &reserves);
        assert_eq!(
            candidates[0].flash_reserve, present_zero_key,
            "present zero-fee reserve must outrank a deeper absent-reserve route"
        );
        assert_eq!(candidates[1].flash_reserve, absent_key);

        // At equal depth and freshness, a present zero fee still wins the
        // fee tiebreak over a present nonzero fee — unchanged behaviour.
        let nonzero_key = Pubkey::new_unique();
        let fresh_reserves = HashMap::from([
            (present_zero_key, reserve(present_zero_key, mint, 0, true)),
            (nonzero_key, reserve(nonzero_key, mint, 10, true)),
        ]);
        let mut candidates = vec![
            make(5, nonzero_key, 100_000),
            make(7, absent_key, 100_000),
            make(9, present_zero_key, 100_000),
        ];
        prioritize_candidates_with_reserves(&mut candidates, &fresh_reserves);
        assert_eq!(
            candidates[0].flash_reserve, present_zero_key,
            "present zero fee keeps the prior equal-depth fee win"
        );
        assert_eq!(
            candidates[2].flash_reserve, absent_key,
            "absent reserve sorts last, never as a zero-fee tie winner"
        );
    }

    #[test]
    fn route_depth_key_treats_unknown_depth_as_last() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let deep = ranked_pool(mint_x, mint_y, "Raydium-CLMM", 700_000);
        let shallow = ranked_pool(mint_x, mint_y, "Raydium-CLMM", 5_000);
        let unknown = ranked_pool(mint_x, mint_y, "Raydium-CLMM", 0);
        let by_key: HashMap<Pubkey, &Pool> = [
            (deep.key, &deep),
            (shallow.key, &shallow),
            (unknown.key, &unknown),
        ]
        .into_iter()
        .collect();
        let hop = |pool: Pubkey| RouteHop {
            pool,
            direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: mint_x,
                output_mint: mint_y,
            },
        };
        assert_eq!(
            route_depth_key(&[hop(deep.key), hop(shallow.key)], &by_key),
            (5_000, 705_000),
            "bottleneck is the weaker (shallower) hop"
        );
        assert_eq!(
            route_depth_key(&[hop(deep.key), hop(unknown.key)], &by_key),
            (0, 0),
            "unknown depth is never treated as deep"
        );
        assert_eq!(
            route_depth_key(&[hop(deep.key), hop(Pubkey::new_unique())], &by_key),
            (0, 0),
            "a hop missing from the ranked map sorts last"
        );
    }
}
