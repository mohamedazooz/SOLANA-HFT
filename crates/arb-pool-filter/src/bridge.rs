//! Live bridge (P0): decoded WebSocket updates -> [`MarketSnapshot`]
//! -> hot gate, with metrics. This is the wiring layer the scanner
//! calls on every `accountSubscribe`/`slotSubscribe` event so routes
//! are pre-filtered (stale/skewed/dirty/thin) *before* any HTTP
//! snapshot fetch or exact quote is spent on them.
//!
//! Registration is allocation-bound (one fixed slot per pool); every
//! update/evaluate call afterwards is allocation-free.

use crate::config::FilterConfig;
use crate::hot_gate::evaluate_hot_route_metered;
use crate::metrics::FilterMetrics;
use crate::types::{CandidateRoute, RejectReason, RouteView};
use crate::ws_adapter::MarketSnapshot;
use solana_pubkey::Pubkey;
use std::sync::Arc;

/// Live market bridge over a fixed pool universe.
pub struct LiveBridge {
    snapshot: Arc<MarketSnapshot>,
    metrics: Arc<FilterMetrics>,
}

impl LiveBridge {
    /// Register `pool_keys` (fixed slots). `None` on duplicate keys.
    pub fn new(pool_keys: &[Pubkey]) -> Option<Self> {
        Some(Self {
            snapshot: Arc::new(MarketSnapshot::new(pool_keys)?),
            metrics: Arc::new(FilterMetrics::new()),
        })
    }

    /// Bridge pre-registered with every major seed pool, plus any extra
    /// discovered major-pool keys supplied by the caller.
    pub fn for_major_seeds(extra_pools: &[Pubkey]) -> Option<Self> {
        let mut keys: Vec<Pubkey> = crate::majors::SEED_POOLS.iter().map(|s| s.pool).collect();
        keys.extend(extra_pools.iter().copied());
        keys.sort();
        keys.dedup();
        Self::new(&keys)
    }

    /// Shared snapshot handle (e.g. to hand to a WS reader thread).
    pub fn snapshot(&self) -> Arc<MarketSnapshot> {
        Arc::clone(&self.snapshot)
    }

    /// Shared metrics handle.
    pub fn metrics(&self) -> Arc<FilterMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Slot index for a pool (`LegView::slot_index`), if registered.
    pub fn leg_index(&self, pool: &Pubkey) -> Option<usize> {
        self.snapshot.index_of(pool)
    }

    /// Apply a `slotSubscribe` notification.
    pub fn on_slot(&self, slot: u64) {
        self.snapshot.on_slot(slot);
    }

    /// Apply a decoded `accountSubscribe` update by pubkey.
    /// Returns `false` for unregistered pools (caller should log once).
    pub fn on_account_update(&self, pool: &Pubkey, slot: u64, write_version: Option<u64>) -> bool {
        self.snapshot.on_account_update(pool, slot, write_version)
    }

    /// WebSocket disconnect: every slot goes Dirty until refreshed.
    pub fn on_disconnect(&self) {
        self.snapshot.on_disconnect();
    }

    /// Sequence gap detected: same hygiene as disconnect.
    pub fn on_sequence_gap(&self) {
        self.snapshot.on_sequence_gap();
    }

    /// Hot-gate evaluation with metrics (see `hot_gate` for check order).
    /// `quote_fn` is only invoked after every cheap gate passes.
    pub fn evaluate<F>(
        &self,
        route: &RouteView<'_>,
        cfg: &FilterConfig,
        quote_fn: F,
    ) -> Result<CandidateRoute, RejectReason>
    where
        F: FnOnce(&RouteView<'_>, u64) -> Option<u64>,
    {
        evaluate_hot_route_metered(route, &self.snapshot, cfg, &self.metrics, quote_fn)
    }

    /// Registered pool count.
    pub fn registered_pools(&self) -> usize {
        self.snapshot.len()
    }

    /// `true` once the bridge has seen a slot head and a heartbeat —
    /// i.e. the WS feed is live enough for prechecks to be meaningful.
    /// Before that (bootstrap) callers must not block work on precheck.
    pub fn is_live(&self) -> bool {
        self.snapshot.current_slot() > 0 && self.snapshot.heartbeat_age_ms().is_some()
    }

    /// Freshness-only precheck for a candidate's pools: heartbeat
    /// silence, per-pool Dirty/stale, head lag, and cross-pool skew.
    /// Unregistered pools — and registered pools never yet observed
    /// on the WS feed — are skipped (precheck is an optimization
    /// gate — it must never block a route it cannot see). Records the
    /// outcome into metrics. Zero allocation.
    pub fn precheck_pools(&self, pools: &[Pubkey], cfg: &FilterConfig) -> Result<(), RejectReason> {
        match self.precheck_inner(pools, cfg) {
            Ok(()) => {
                self.metrics.record_precheck_pass();
                Ok(())
            }
            Err(reason) => {
                self.metrics.record_reject(reason);
                Err(reason)
            }
        }
    }

    fn precheck_inner(&self, pools: &[Pubkey], cfg: &FilterConfig) -> Result<(), RejectReason> {
        match self.snapshot.heartbeat_age_ms() {
            None => return Err(RejectReason::WsStale),
            Some(age) if age > cfg.max_ws_silence_ms => return Err(RejectReason::WsStale),
            _ => {}
        }
        let head_slot = self.snapshot.current_slot();
        if head_slot == 0 {
            return Err(RejectReason::WsStale);
        }
        let mut min_slot: u64 = u64::MAX;
        let mut max_slot: u64 = 0;
        let mut any_registered = false;
        for pool in pools {
            let Some(idx) = self.snapshot.index_of(pool) else {
                continue;
            };
            let state = self
                .snapshot
                .slot_state(idx)
                .ok_or(RejectReason::LegNotRegistered)?;
            if !state.present && state.last_update_slot == 0 {
                // Never observed on the WS feed (e.g. registered beyond
                // the subscription plan): precheck cannot judge it —
                // skip exactly like an unregistered pool.
                continue;
            }
            any_registered = true;
            if state.dirty {
                return Err(RejectReason::DirtyAfterReconnect);
            }
            if !state.present {
                return Err(RejectReason::StaleLeg);
            }
            let leg_slot = state.last_update_slot;
            if leg_slot > head_slot || head_slot - leg_slot > cfg.max_slot_lag {
                return Err(RejectReason::StaleLeg);
            }
            min_slot = min_slot.min(leg_slot);
            max_slot = max_slot.max(leg_slot);
        }
        if any_registered && max_slot - min_slot > cfg.max_leg_slot_skew {
            return Err(RejectReason::LegSlotSkew);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{KaminoReserveAllowlistEntry, USDC_MINT, WSOL_MINT};
    use crate::types::{CurveKind, KaminoReserveMeta, LegView, StaticPoolProfile};

    #[test]
    fn major_seed_bridge_registers_all_seeds() {
        let bridge = LiveBridge::for_major_seeds(&[]).expect("bridge");
        assert_eq!(bridge.registered_pools(), crate::majors::SEED_POOLS.len());
        for seed in crate::majors::SEED_POOLS {
            assert!(
                bridge.leg_index(&seed.pool).is_some(),
                "seed pool registered"
            );
        }
    }

    #[test]
    fn duplicate_registration_rejected() {
        let k = Pubkey::new_unique();
        assert!(LiveBridge::new(&[k, k]).is_none());
    }

    #[test]
    fn bridge_evaluates_route_and_dirty_blocks_after_disconnect() {
        let reserve = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let bridge = LiveBridge::new(&[pool_a, pool_b]).expect("bridge");
        let kamino = KaminoReserveMeta {
            reserve,
            mint: USDC_MINT,
            is_active: true,
            flash_enabled: true,
            flash_fee_ppm: 10,
            available_amount: 1_000_000_000,
        };
        let mk = |pool: Pubkey, mx: Pubkey, my: Pubkey| StaticPoolProfile {
            pool,
            mint_x: mx,
            mint_y: my,
            curve: CurveKind::ConstantProduct,
            venue: None,
            fee_ppm: 2_500,
            transfer_fee_x_bps: 0,
            transfer_fee_y_bps: 0,
            transfer_fee_x_max: u64::MAX,
            transfer_fee_y_max: u64::MAX,
            tick_spacing: None,
            bin_step: None,
        };
        let pa = mk(pool_a, USDC_MINT, WSOL_MINT);
        let pb = mk(pool_b, WSOL_MINT, USDC_MINT);
        let empty: [Pubkey; 0] = [];
        let kamino_accounts = [reserve];
        let legs = [
            LegView {
                profile: &pa,
                input_mint: USDC_MINT,
                output_mint: WSOL_MINT,
                slot_index: bridge.leg_index(&pool_a).expect("idx a"),
                spot_num: 2,
                spot_den: 1,
                effective_depth_in: 100_000_000,
                vault_out: 0,
                cu_cost: 10_000,
                ix_data_len: 16,
                accounts: &empty,
            },
            LegView {
                profile: &pb,
                input_mint: WSOL_MINT,
                output_mint: USDC_MINT,
                slot_index: bridge.leg_index(&pool_b).expect("idx b"),
                spot_num: 51,
                spot_den: 100,
                effective_depth_in: 100_000_000,
                vault_out: 0,
                cu_cost: 10_000,
                ix_data_len: 16,
                accounts: &empty,
            },
        ];
        let route = RouteView {
            borrow_mint: USDC_MINT,
            kamino: &kamino,
            legs: &legs,
            kamino_accounts: &kamino_accounts,
            signer: Pubkey::new_unique(),
        };
        let cfg = FilterConfig {
            kamino_reserves: vec![KaminoReserveAllowlistEntry {
                mint: USDC_MINT,
                reserve,
            }],
            raw_per_lamport: Some((1, 1000)),
            min_profit_buffer_raw: 1_000,
            ..FilterConfig::default()
        };
        bridge.on_slot(100);
        bridge.on_account_update(&pool_a, 100, None);
        bridge.on_account_update(&pool_b, 100, None);
        let cand = bridge
            .evaluate(&route, &cfg, |_, a| a.checked_mul(103).map(|v| v / 100))
            .expect("route passes");
        assert_eq!(cand.hop_count, 2);
        assert_eq!(bridge.metrics().count(RejectReason::WsStale), 0);

        // Disconnect -> both legs dirty -> hot gate rejects before quote.
        bridge.on_disconnect();
        let mut quoted = false;
        let res = bridge.evaluate(&route, &cfg, |_, a| {
            quoted = true;
            Some(a)
        });
        assert_eq!(res, Err(RejectReason::DirtyAfterReconnect));
        assert!(!quoted, "quote_fn must not run for dirty routes");
        assert_eq!(bridge.metrics().count(RejectReason::DirtyAfterReconnect), 1);
    }

    #[test]
    fn precheck_pools_freshness_skew_and_unregistered_skip() {
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let bridge = LiveBridge::new(&[pool_a, pool_b]).expect("bridge");
        let cfg = FilterConfig::default();
        assert!(!bridge.is_live());
        assert_eq!(
            bridge.precheck_pools(&[pool_a], &cfg),
            Err(RejectReason::WsStale),
            "no heartbeat yet"
        );
        bridge.on_slot(100);
        assert!(bridge.is_live());
        // Registered but never observed on WS -> skipped like unregistered.
        assert_eq!(bridge.precheck_pools(&[pool_a, pool_b], &cfg), Ok(()));
        bridge.on_account_update(&pool_a, 100, None);
        bridge.on_account_update(&pool_b, 100, None);
        assert_eq!(bridge.precheck_pools(&[pool_a, pool_b], &cfg), Ok(()));
        // Unregistered pools are skipped, never blocking.
        assert_eq!(bridge.precheck_pools(&[Pubkey::new_unique()], &cfg), Ok(()));
        // Disconnect dirties previously-observed pools -> blocked.
        bridge.on_disconnect();
        assert_eq!(
            bridge.precheck_pools(&[pool_a, pool_b], &cfg),
            Err(RejectReason::DirtyAfterReconnect)
        );
        // Skew: fresh snapshot is monotonic, so a second bridge shows skew.
        let bridge2 = LiveBridge::new(&[pool_a, pool_b]).expect("bridge2");
        bridge2.on_slot(100);
        bridge2.on_account_update(&pool_a, 100, None);
        bridge2.on_account_update(&pool_b, 98, None);
        let lax = FilterConfig {
            max_slot_lag: 5,
            ..FilterConfig::default()
        };
        assert_eq!(
            bridge2.precheck_pools(&[pool_a, pool_b], &lax),
            Err(RejectReason::LegSlotSkew)
        );
        assert_eq!(bridge2.metrics().count(RejectReason::LegSlotSkew), 1);
        assert!(
            bridge
                .metrics()
                .precheck_pass
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 2,
            "both Ok prechecks on the first bridge are counted"
        );
    }
}
