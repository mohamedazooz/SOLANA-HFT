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
    let inventory_reserves = reserves
        .values()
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
        if candidates.len() >= max_candidates {
            break;
        }
    }
    let limit_reached = loop_limit_reached || candidates.len() >= max_candidates;
    (candidates, limit_reached)
}

/// Construct globally connected WSOL cycles from every retained pool. Pools
/// without a direct WSOL pair are deliberately included: they can be
/// intermediate edges in a 3..=6 hop cycle.
pub(super) fn build_global_candidates(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
    max_hops: usize,
    max_routes: usize,
) -> Vec<Candidate> {
    if max_routes == 0 {
        return Vec::new();
    }
    let mut graph = RouteGraph::new();
    let mut pool_by_key = HashMap::with_capacity(pools.len());
    for pool in pools {
        pool_by_key.insert(pool.key, pool);
        let mechanism = match pool.dex {
            "Meteora-DLMM" => PoolMechanism::SingleBinLadder,
            "Raydium-CLMM" => PoolMechanism::ConcentratedTick,
            "Raydium-CPMM" => PoolMechanism::ConstantProduct,
            // DAMM v2 has mode-dependent curve shapes. The hydrated adapter
            // supplies the authoritative mechanism during exact evaluation.
            "DAMM-V2" => PoolMechanism::Unknown,
            _ => continue,
        };
        graph.add_bidirectional_pool(pool.key, pool.mint_x, pool.mint_y, mechanism, None, None);
    }

    let mut loan_reserves = reserves
        .values()
        .filter(|reserve| reserve.mint == WSOL_MINT)
        .cloned()
        .collect::<Vec<_>>();
    loan_reserves.sort_by_key(|reserve| reserve.key);

    let mut candidates = Vec::new();
    for reserve in loan_reserves {
        let remaining = max_routes.saturating_sub(candidates.len());
        if remaining == 0 {
            break;
        }
        for route in graph.discover_cycles(reserve.key, WSOL_MINT, max_hops, remaining) {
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
            candidates.push(Candidate {
                flash_reserve: reserve.key,
                wsol_reserve: None,
                loan_mint: WSOL_MINT,
                mid_mint: first.direction.output_mint,
                pool_a: first.pool,
                pool_a_dex: first_pool.dex,
                pool_a_rank: first_pool.rank,
                pool_b: last.pool,
                pool_b_dex: last_pool.dex,
                pool_b_rank: last_pool.rank,
                route_dexes: route
                    .hops
                    .iter()
                    .filter_map(|hop| pool_by_key.get(&hop.pool).map(|pool| pool.dex))
                    .collect(),
                route_ranks: route
                    .hops
                    .iter()
                    .filter_map(|hop| pool_by_key.get(&hop.pool).map(|pool| pool.rank))
                    .collect(),
                route_hops: route.hops,
            });
        }
    }
    candidates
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
pub(super) fn prioritize_candidates(candidates: &mut Vec<Candidate>) {
    let mut buckets: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for candidate in candidates.drain(..) {
        // Group the complete venue path, not only the first and last hops, so
        // a capped exact-quote batch fairly samples distinct multi-DEX paths.
        let route_family = candidate.route_dexes.join("->");
        buckets.entry(route_family).or_default().push(candidate);
    }
    let mut iterators = buckets
        .into_values()
        .map(|mut bucket| {
            bucket.sort_by(|a, b| {
                candidate_liquidity_score(b)
                    .cmp(&candidate_liquidity_score(a))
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
        "DAMM-V2" => "DAMM-V2",
        "Raydium-CLMM" => "Raydium-CLMM",
        "Raydium-CPMM" => "Raydium-CPMM",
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
