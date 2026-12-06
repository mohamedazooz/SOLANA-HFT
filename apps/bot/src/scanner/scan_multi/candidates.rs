use super::*;

pub(super) fn build_candidates(
    pools: &[Pool],
    reserves: &HashMap<Pubkey, LoanReserve>,
) -> Vec<Candidate> {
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

pub(super) fn push_candidate(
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
