use super::*;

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
            pool_b: loop_def.pool_b,
            pool_b_dex: intern_dex(&loop_def.pool_b_dex),
        })
        .collect()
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
