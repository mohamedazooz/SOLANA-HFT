//! P0 wiring: `arb-pool-filter` live bridge over the major-pair pool
//! universe (seed pools + caller-discovered majors).
//!
//! The scanner's `run/entry.rs` loop feeds this bridge from the same
//! WebSocket events that drive `AccountStore`
//! (`FeedEvent::Account/AccountBatch/Slot/Disconnected`) and calls
//! [`precheck_candidate`] at quote dispatch — **before** a quote job
//! (and its HTTP snapshot fetch) is spent on the route. Dirty, stale,
//! or slot-skewed routes are skipped on cached WS state alone; when
//! the next WS update for their pools lands they are re-dirtied by the
//! existing scanner machinery and re-evaluated. This is what removes
//! the 429/cooldown quote-rejection storm: HTTP is spent only on
//! routes whose pools are provably fresh.

use arb_pool_filter::{FilterConfig, LiveBridge, RejectReason};
use arb_strategy::RouteHop;
use solana_pubkey::Pubkey;

/// Verified famous-pool seed addresses (bootstrap universe).
#[cfg(test)]
pub(super) fn seed_pool_keys() -> Vec<Pubkey> {
    arb_pool_filter::SEED_POOLS.iter().map(|s| s.pool).collect()
}

/// Build the major-pool live bridge: seed pools plus any additional
/// discovered major pools `extra_pools`. Returns `None` only on a
/// duplicate-key programming error (seeds are deduplicated internally).
pub(super) fn build_major_bridge(extra_pools: &[Pubkey]) -> Option<LiveBridge> {
    LiveBridge::for_major_seeds(extra_pools)
}

/// Filter configuration for scanner prechecks.
///
/// Deliberately looser than the HFT hot-gate defaults
/// (`max_slot_lag=1`, `max_leg_slot_skew=1`, `max_ws_silence_ms=1000`):
/// the scanner precheck exists to stop *provably* bad dispatches —
/// dirty-after-reconnect pools and dead WS feeds — not to enforce
/// same-slot coherence, which the HTTP snapshot fetch already
/// guarantees before quoting. Tight lag/skew here starved the scanner
/// (measured: 1729 skips vs 4 passes, 1 exact reevaluation) because
/// subscribed pools update asynchronously across slots.
pub(super) fn major_filter_config() -> FilterConfig {
    FilterConfig {
        max_slot_lag: 10,
        max_leg_slot_skew: 10,
        max_ws_silence_ms: 5_000,
        ..FilterConfig::default()
    }
}

/// Freshness precheck for one candidate route's hop pools.
/// Callers must gate on [`LiveBridge::is_live`] first: during bootstrap
/// (no WS heartbeat yet) routes proceed down the existing HTTP path.
pub(super) fn precheck_candidate(
    bridge: &LiveBridge,
    cfg: &FilterConfig,
    hops: &[RouteHop],
) -> Result<(), RejectReason> {
    // RouteHop pools are few (<= max hops); a tiny stack buffer keeps
    // this allocation-free on the dispatch path.
    let mut pools = [Pubkey::default(); 8];
    let mut count = 0usize;
    for hop in hops {
        if count < pools.len() {
            pools[count] = hop.pool;
            count += 1;
        }
    }
    if count == 0 {
        return Err(RejectReason::InvalidRoute);
    }
    bridge.precheck_pools(&pools[..count], cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_pool_filter::SEED_POOLS;
    use arb_strategy::LegDirection;
    use arb_types::SwapForY;

    #[test]
    fn bridge_registers_every_seed_pool() {
        let bridge = build_major_bridge(&[]).expect("bridge builds");
        assert_eq!(bridge.registered_pools(), SEED_POOLS.len());
        for key in seed_pool_keys() {
            assert!(bridge.leg_index(&key).is_some());
        }
        // Extra discovered pools register alongside seeds.
        let extra = Pubkey::new_unique();
        let bridge = build_major_bridge(&[extra]).expect("bridge with extra");
        assert_eq!(bridge.registered_pools(), SEED_POOLS.len() + 1);
        assert!(bridge.leg_index(&extra).is_some());
    }

    #[test]
    fn precheck_candidate_uses_hop_pools() {
        let seed = SEED_POOLS[0].pool;
        let bridge = build_major_bridge(&[]).expect("bridge");
        let cfg = major_filter_config();
        let hop = RouteHop {
            pool: seed,
            direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: Pubkey::new_unique(),
                output_mint: Pubkey::new_unique(),
            },
        };
        assert!(!bridge.is_live());
        bridge.on_slot(10);
        bridge.on_account_update(&seed, 10, Some(1));
        let hops = [hop];
        assert_eq!(precheck_candidate(&bridge, &cfg, &hops), Ok(()));
        bridge.on_disconnect();
        assert_eq!(
            precheck_candidate(&bridge, &cfg, &hops),
            Err(RejectReason::DirtyAfterReconnect)
        );
        assert_eq!(
            precheck_candidate(&bridge, &cfg, &[]),
            Err(RejectReason::InvalidRoute)
        );
    }
}
