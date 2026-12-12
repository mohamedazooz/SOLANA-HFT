use super::*;
use std::collections::BTreeMap;

pub(super) fn build_candidates(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
    wsol_reserve: Option<Pubkey>,
) -> Vec<Candidate> {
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
    let inventory_reserves = reserves
        .values()
        .map(|reserve| crate::universe::InventoryReserve {
            key: reserve.key,
            mint: reserve.mint,
        })
        .collect::<Vec<_>>();
    crate::universe::two_leg_loops(&inventory_pools, &inventory_reserves)
        .into_iter()
        .map(|loop_def| Candidate {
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
        })
        .collect()
}

/// Spread exact-quote work fairly across directional DEX pairs. Within each
/// pair, prefer routes whose weaker pool has the highest inventory liquidity
/// proxy. This is a discovery priority, not a price-spread/profit estimate.
pub(super) fn prioritize_candidates(candidates: &mut Vec<Candidate>) {
    let mut buckets: BTreeMap<(String, String), Vec<Candidate>> = BTreeMap::new();
    for candidate in candidates.drain(..) {
        buckets
            .entry((
                candidate.pool_a_dex.to_string(),
                candidate.pool_b_dex.to_string(),
            ))
            .or_default()
            .push(candidate);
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
    if candidate.pool_a_rank == 0 || candidate.pool_b_rank == 0 {
        return (0, 0);
    }
    (
        candidate.pool_a_rank.min(candidate.pool_b_rank),
        candidate.pool_a_rank.max(candidate.pool_b_rank),
    )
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
