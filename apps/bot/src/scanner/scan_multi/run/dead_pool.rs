//! Dead-pool quarantine helpers for pools whose active bin/tick window has
//! no initialized liquidity.

use super::super::*;

/// Temporary quarantine duration for pools whose active bin/tick window has
/// no initialized liquidity, preventing repeated wasted discovery and quote
/// cycles while still allowing automatic re-evaluation once liquidity returns.
pub(super) const DEAD_POOL_TTL: Duration = Duration::from_secs(600);

pub(crate) fn is_dead_pool_rejection_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_bin_array_coverage" | "no_initialized_tick_in_range"
    )
}

pub(crate) fn dead_pool_pubkey_from_reason(reason: &str, candidate: &Candidate) -> Option<Pubkey> {
    let lower = reason.to_ascii_lowercase();
    if !(lower.contains("no bin array with liquidity") || lower.contains("no initialized tick")) {
        return None;
    }
    for hop in &candidate.route_hops {
        if reason.contains(&hop.pool.to_string()) {
            return Some(hop.pool);
        }
    }
    if reason.contains(&candidate.pool_a.to_string()) {
        return Some(candidate.pool_a);
    }
    if reason.contains(&candidate.pool_b.to_string()) {
        return Some(candidate.pool_b);
    }
    None
}

pub(crate) fn candidate_dead_pool_retry_at(
    candidate: &Candidate,
    dead_pools: &mut HashMap<Pubkey, Instant>,
    now: Instant,
) -> Option<Instant> {
    dead_pools.retain(|_, expires_at| *expires_at > now);
    candidate
        .route_hops
        .iter()
        .map(|hop| dead_pools.get(&hop.pool).copied())
        .chain([
            dead_pools.get(&candidate.pool_a).copied(),
            dead_pools.get(&candidate.pool_b).copied(),
        ])
        .flatten()
        .min()
}
