//! In-memory integer (`U256`/`U512`) spot marginal-rate table and multi-hop cycle
//! pre-screener (`PoolSpotTable`).
//!
//! Hydrates pool accounts (plus minimal vaults / configs for constant-product
//! and concentrated pools) in bounded `getMultipleAccounts` chunks BEFORE WS
//! subscription and exact-quote queue insertion, pruning mathematically dead
//! negative-spread cycles in pure checked integer arithmetic (zero `f32`/`f64`).

use super::*;
use arb_math::{mul_u256, u256_mul_u128, U256, U512};
use commons::dlmm::types::PairStatus as DlmmPairStatus;
use commons::{get_price_from_id, LbPairExtension, FEE_PRECISION as DLMM_FEE_PRECISION};

const DEFAULT_PREFILTER_MAX_POOLS: usize = 2_500;
const MAX_PREFILTER_MAX_POOLS: usize = 20_000;
const DEFAULT_PREFILTER_TOLERANCE_BPS: u64 = 10;
const MAX_PREFILTER_TOLERANCE_BPS: u64 = 5_000;
const DEFAULT_SPECULATIVE_POOL_WATCH_PCT: usize = 0;
const HYDRATE_CHUNK_SIZE: usize = 80;
const SF60_ONE: u128 = 1u128 << 60;
const FEE_DENOM_1E6: u128 = 1_000_000;
const FEE_DENOM_1E9: u128 = 1_000_000_000;
const Q64_ONE: u128 = 1u128 << 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreScreenVerdict {
    Pass,
    RejectNegativeSpread,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SpotPreScreenSummary {
    pub unique_pools_considered: usize,
    pub hydrated_pools: usize,
    pub routes_total: usize,
    pub prefilter_passed: usize,
    pub prefilter_rejected: usize,
    pub prefilter_unknown: usize,
    pub elapsed_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SpotRate {
    pub num: u128,
    pub den: u128,
}

impl SpotRate {
    pub(super) fn new(num: u128, den: u128) -> Option<Self> {
        if num == 0 || den == 0 {
            return None;
        }
        let g = gcd_u128(num, den);
        Some(Self {
            num: num / g,
            den: den / g,
        })
    }

    /// Multiply this spot upper-bound rate by `keep / precision` (for `keep <= precision`),
    /// preserving the upper-bound invariant when scaling down 256-bit intermediates.
    pub(super) fn apply_fee_keep(self, keep: u128, precision: u128) -> Option<Self> {
        if keep == 0 || precision == 0 || keep > precision {
            return None;
        }
        if keep == precision {
            return Some(self);
        }
        scale_ratio_upper_bound(self.num, self.den, keep, precision)
    }

    /// Widen this upper-bound rate upward by `(10_000 + extra_bps) / 10_000`.
    pub(super) fn widen_bps(self, extra_bps: u128) -> Option<Self> {
        if extra_bps == 0 {
            return Some(self);
        }
        let num_scale = 10_000u128.checked_add(extra_bps)?;
        scale_ratio_upper_bound(self.num, self.den, num_scale, 10_000)
    }
}

#[derive(Debug, Clone)]
pub(super) struct PoolSpotEntry {
    /// Venue label retained for diagnostics/future WS re-screening.
    #[allow(dead_code)]
    pub dex: &'static str,
    pub rate_xy: Option<SpotRate>,
    pub rate_yx: Option<SpotRate>,
    /// Hydrated directional depth (`PoolDepth::absorbable_input`, raw
    /// input-mint units) from the same `depth_profile` read that produced
    /// the rate. `None` = depth unknown for that direction (e.g. rate came
    /// from a sqrt-price fallback): unknown depth is never treated as deep
    /// and sorts behind every known-deep route. Raw units are only ever
    /// compared within a candidate's own bottleneck computation and for
    /// ordering, never converted to a USD value here.
    pub depth_xy: Option<u128>,
    pub depth_yx: Option<u128>,
    pub dependencies: Vec<Pubkey>,
}

pub(super) struct PoolSpotTable {
    entries: HashMap<Pubkey, PoolSpotEntry>,
    dep_to_pools: HashMap<Pubkey, Vec<Pubkey>>,
    snapshots: HashMap<Pubkey, AccountSnapshot>,
}

impl PoolSpotTable {
    pub(super) fn new() -> Self {
        Self {
            entries: HashMap::new(),
            dep_to_pools: HashMap::new(),
            snapshots: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn insert_test_entry(
        &mut self,
        pool: Pubkey,
        dex: &'static str,
        rate_xy: Option<SpotRate>,
        rate_yx: Option<SpotRate>,
    ) {
        self.set_entry(
            pool,
            PoolSpotEntry {
                dex,
                rate_xy,
                rate_yx,
                depth_xy: None,
                depth_yx: None,
                dependencies: vec![pool],
            },
        );
    }

    #[cfg(test)]
    pub(super) fn insert_test_entry_with_depth(
        &mut self,
        pool: Pubkey,
        dex: &'static str,
        rate_xy: Option<SpotRate>,
        rate_yx: Option<SpotRate>,
        depth_xy: Option<u128>,
        depth_yx: Option<u128>,
    ) {
        self.set_entry(
            pool,
            PoolSpotEntry {
                dex,
                rate_xy,
                rate_yx,
                depth_xy,
                depth_yx,
                dependencies: vec![pool],
            },
        );
    }

    /// Weakest-hop directional absorbable depth along the candidate's
    /// directed hops, or `None` when any hop's depth in its direction is
    /// unknown (no entry, or the rate came from a depth-less fallback).
    /// Ordering signal only — verdicts are unaffected.
    pub(super) fn bottleneck_depth(&self, candidate: &Candidate) -> Option<u128> {
        if candidate.route_hops.is_empty() {
            return None;
        }
        let mut bottleneck: Option<u128> = None;
        for hop in &candidate.route_hops {
            let entry = self.entries.get(&hop.pool)?;
            let depth = if hop.direction.swap_for_y.0 {
                entry.depth_xy
            } else {
                entry.depth_yx
            }?;
            bottleneck = Some(bottleneck.map_or(depth, |current| current.min(depth)));
        }
        bottleneck
    }

    /// Stable-sort routes by descending bottleneck hydrated depth: known-deep
    /// routes first, unknown-depth routes (`None`) last. Used for the
    /// `Unknown`-verdict tier, whose members were neither proven dead nor
    /// proven spread-positive, so depth is the only signal left to spend
    /// downstream exact-quote budget on.
    pub(super) fn sort_by_bottleneck_depth_desc(&self, candidates: &mut [Candidate]) {
        candidates.sort_by_key(|c| std::cmp::Reverse(self.bottleneck_depth(c)));
    }

    /// Marginal rate-product edge for one directed hop sequence, scaled by
    /// 1e6 (`1_000_000` = par), computed as an exact U512 rational product
    /// and saturated only at 4e6. This is an **ordering signal only**:
    /// verdicts always come from the exact
    /// `rate_product_beats_threshold` comparison, and saturation can only
    /// affect which `Pass` route is dispatched first, never whether a
    /// route is admitted. `None` when any hop lacks a spot rate or the
    /// exact product overflows U512 (sorts last), never a guessed value.
    fn hops_edge_scale_x1e6(&self, hops: &[(Pubkey, SwapForY)]) -> Option<u128> {
        const EDGE_CAP_X1E6: u128 = 4_000_000;
        // Exact rational product in U512 (rates are stored gcd-reduced);
        // overflow -> None (sorts last), never a saturated guess. The final
        // scale saturates only at 4x par, far above any Pass-route edge.
        let mut num = U512::ONE;
        let mut den = U512::ONE;
        for (pool, dir) in hops {
            let rate = self.rate_for(pool, *dir)?;
            num = num.checked_mul_u128(rate.num)?;
            den = den.checked_mul_u128(rate.den)?;
        }
        let scaled = arb_math::U1024::from_u512(num)
            .checked_mul_u128(1_000_000)?
            .div_floor_u512(den)?;
        if scaled > arb_math::U1024::from_u128(EDGE_CAP_X1E6) {
            Some(EDGE_CAP_X1E6)
        } else {
            scaled.try_to_u128()
        }
    }

    /// Best-direction marginal edge for a candidate, mirroring
    /// `screen_candidate` direction semantics (two-hop candidates are
    /// evaluated in both orders; longer routes use their declared hops).
    fn candidate_edge_scale_x1e6(&self, candidate: &Candidate) -> Option<u128> {
        if candidate.route_hops.len() < 2
            || candidate.route_hops.len() > arb_strategy::graph::MAX_ROUTE_HOPS
        {
            return None;
        }
        if candidate.route_hops.len() == 2 {
            let h0 = &candidate.route_hops[0];
            let h1 = &candidate.route_hops[1];
            let forward = self.hops_edge_scale_x1e6(&[
                (h0.pool, h0.direction.swap_for_y),
                (h1.pool, h1.direction.swap_for_y),
            ]);
            let reverse = self.hops_edge_scale_x1e6(&[
                (h1.pool, SwapForY(!h1.direction.swap_for_y.0)),
                (h0.pool, SwapForY(!h0.direction.swap_for_y.0)),
            ]);
            return match (forward, reverse) {
                (Some(f), Some(r)) => Some(f.max(r)),
                (Some(f), None) => Some(f),
                (None, Some(r)) => Some(r),
                (None, None) => None,
            };
        }
        let hops = candidate
            .route_hops
            .iter()
            .map(|hop| (hop.pool, hop.direction.swap_for_y))
            .collect::<Vec<_>>();
        self.hops_edge_scale_x1e6(&hops)
    }

    /// Phase 7: order `Pass` routes by descending marginal edge (best
    /// direction), tie-broken by bottleneck depth then pool identity for
    /// determinism. Previously `Pass` routes kept construction order, so
    /// the scarce exact-quote budget was spent in graph-discovery order
    /// rather than best-edge-first; combined with the scheduler's
    /// within-market FIFO tiebreak, edge order now decides dispatch order
    /// inside each market. Stable and admission-neutral.
    pub(super) fn sort_passed_by_edge_desc(&self, candidates: &mut [Candidate]) {
        candidates.sort_by(|a, b| {
            self.candidate_edge_scale_x1e6(b)
                .cmp(&self.candidate_edge_scale_x1e6(a))
                .then_with(|| self.bottleneck_depth(b).cmp(&self.bottleneck_depth(a)))
                .then_with(|| a.pool_a.cmp(&b.pool_a))
                .then_with(|| a.pool_b.cmp(&b.pool_b))
        });
    }

    pub(super) fn hydrated_pool_count(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.rate_xy.is_some() || entry.rate_yx.is_some())
            .count()
    }

    fn set_entry(&mut self, pool: Pubkey, entry: PoolSpotEntry) {
        for dep in &entry.dependencies {
            let list = self.dep_to_pools.entry(*dep).or_default();
            if !list.contains(&pool) {
                list.push(pool);
            }
        }
        self.entries.insert(pool, entry);
    }

    pub(super) fn rate_for(&self, pool: &Pubkey, swap_for_y: SwapForY) -> Option<SpotRate> {
        let entry = self.entries.get(pool)?;
        if swap_for_y.0 {
            entry.rate_xy
        } else {
            entry.rate_yx
        }
    }

    /// Screen a single candidate route against `1 + flash_fee - tolerance_bps`.
    /// Two-hop candidates represent both pool orders (`pool_a -> pool_b` and
    /// `pool_b -> pool_a`), matching `evaluation.rs` bidirectional logic.
    pub(super) fn screen_candidate(
        &self,
        candidate: &Candidate,
        best_reserve_fee_sf: u64,
        tolerance_bps: u64,
    ) -> PreScreenVerdict {
        if candidate.route_hops.len() < 2
            || candidate.route_hops.len() > arb_strategy::graph::MAX_ROUTE_HOPS
        {
            return PreScreenVerdict::Unknown;
        }
        if candidate.route_hops.len() == 2 {
            let h0 = &candidate.route_hops[0];
            let h1 = &candidate.route_hops[1];
            let forward = self.screen_hops(
                &[
                    (h0.pool, h0.direction.swap_for_y),
                    (h1.pool, h1.direction.swap_for_y),
                ],
                best_reserve_fee_sf,
                tolerance_bps,
            );
            let reverse = self.screen_hops(
                &[
                    (h1.pool, SwapForY(!h1.direction.swap_for_y.0)),
                    (h0.pool, SwapForY(!h0.direction.swap_for_y.0)),
                ],
                best_reserve_fee_sf,
                tolerance_bps,
            );
            return match (forward, reverse) {
                (PreScreenVerdict::Pass, _) | (_, PreScreenVerdict::Pass) => PreScreenVerdict::Pass,
                (
                    PreScreenVerdict::RejectNegativeSpread,
                    PreScreenVerdict::RejectNegativeSpread,
                ) => PreScreenVerdict::RejectNegativeSpread,
                _ => PreScreenVerdict::Unknown,
            };
        }
        let hops = candidate
            .route_hops
            .iter()
            .map(|hop| (hop.pool, hop.direction.swap_for_y))
            .collect::<Vec<_>>();
        self.screen_hops(&hops, best_reserve_fee_sf, tolerance_bps)
    }

    pub(super) fn screen_candidate_with_reserves(
        &self,
        candidate: &Candidate,
        reserves: &HashMap<Pubkey, LoanReserve>,
        tolerance_bps: u64,
    ) -> PreScreenVerdict {
        // Absent reserve = unknown flash-fee input, not a known zero fee.
        // Follow this screen's existing tier semantics for unverifiable
        // inputs (missing spot rate in `screen_hops`, threshold overflow in
        // `rate_product_beats_threshold`): return `Unknown`, deferring to
        // exact evaluation, which fails closed on the missing reserve.
        // `RejectNegativeSpread` is reserved for a proven
        // product <= threshold with a known fee (including a known
        // >= 100% fee), so it must not be used here. Modelling the absent
        // fee as 0 (`unwrap_or(0)`) would let a marginally profitable
        // route screen as `Pass` on an assumed-free loan, inconsistent
        // with the live-fee-only model (`live_flash_fee_sf`). A reserve
        // present with fee 0 is a legitimately known zero fee and keeps
        // the existing behaviour exactly.
        let Some(fee_sf) = reserves
            .get(&candidate.flash_reserve)
            .map(|reserve| reserve.flash_fee_sf)
        else {
            return PreScreenVerdict::Unknown;
        };
        self.screen_candidate(candidate, fee_sf, tolerance_bps)
    }

    fn screen_hops(
        &self,
        hops: &[(Pubkey, SwapForY)],
        best_reserve_fee_sf: u64,
        tolerance_bps: u64,
    ) -> PreScreenVerdict {
        let mut rates = Vec::with_capacity(hops.len());
        for (pool, dir) in hops {
            let Some(rate) = self.rate_for(pool, *dir) else {
                return PreScreenVerdict::Unknown;
            };
            rates.push(rate);
        }
        rate_product_beats_threshold(&rates, best_reserve_fee_sf, tolerance_bps)
    }

    /// Batch-hydrate candidate pool states and screen all `candidates`.
    /// Passing routes are placed first (preserving priority order), followed by
    /// `Unknown` routes; `RejectNegativeSpread` routes are pruned before WS
    /// subscription and exact-quote scheduling.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hydrate_and_screen_with_rejected(
        rpc_urls: &[String],
        pools: &[Pool],
        candidates: &mut Vec<Candidate>,
        reserves: &HashMap<Pubkey, LoanReserve>,
        dex_router: &MultiDexRouter,
        dlmm: &MeteoraDlmmAdapter,
        clmm: &RaydiumClmmAdapter,
        cpmm: &RaydiumCpmmAdapter,
        max_slot_skew: u64,
        max_pools: usize,
        tolerance_bps: u64,
    ) -> (Self, SpotPreScreenSummary, Vec<Candidate>) {
        let started_at = Instant::now();
        let mut table = Self::new();
        let total_routes = candidates.len();
        if max_pools == 0 || candidates.is_empty() || rpc_urls.is_empty() {
            return (
                table,
                SpotPreScreenSummary {
                    unique_pools_considered: 0,
                    hydrated_pools: 0,
                    routes_total: total_routes,
                    prefilter_passed: 0,
                    prefilter_rejected: 0,
                    prefilter_unknown: total_routes,
                    elapsed_us: u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
                },
                Vec::new(),
            );
        }

        let pool_dex_by_key = collect_candidate_pool_dex_map(pools, candidates, max_pools);
        let unique_pools_considered = pool_dex_by_key.len();
        let pool_keys = pool_dex_by_key
            .iter()
            .map(|(key, _)| *key)
            .collect::<Vec<_>>();
        table.hydrate_pool_keys(
            rpc_urls,
            &pool_keys,
            &pool_dex_by_key,
            dex_router,
            dlmm,
            clmm,
            cpmm,
            max_slot_skew,
        );

        let mut passed = Vec::new();
        let mut unknown = Vec::new();
        let mut rejected = Vec::new();
        for candidate in candidates.drain(..) {
            match table.screen_candidate_with_reserves(&candidate, reserves, tolerance_bps) {
                PreScreenVerdict::Pass => passed.push(candidate),
                PreScreenVerdict::Unknown => unknown.push(candidate),
                PreScreenVerdict::RejectNegativeSpread => {
                    rejected.push(candidate);
                }
            }
        }
        let passed_count = passed.len();
        let unknown_count = unknown.len();
        let rejected_count = rejected.len();
        // Phase 7: spend exact-quote budget best-edge-first among proven
        // `Pass` routes (ordering signal only; verdicts unchanged).
        table.sort_passed_by_edge_desc(&mut passed);
        // Unknown-verdict routes go to exact quotes anyway; spend that budget
        // deepest-first (unknown depth last) instead of in input order.
        table.sort_by_bottleneck_depth_desc(&mut unknown);
        candidates.extend(passed);
        candidates.extend(unknown);

        let summary = SpotPreScreenSummary {
            unique_pools_considered,
            hydrated_pools: table.hydrated_pool_count(),
            routes_total: total_routes,
            prefilter_passed: passed_count,
            prefilter_rejected: rejected_count,
            prefilter_unknown: unknown_count,
            elapsed_us: u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
        };
        (table, summary, rejected)
    }

    /// Hydrate any newly discovered candidate pools (e.g. during periodic
    /// rescan) and retain only `Pass` or `Unknown` routes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hydrate_missing_and_filter(
        &mut self,
        rpc_urls: &[String],
        pools: &[Pool],
        candidates: &mut Vec<Candidate>,
        reserves: &HashMap<Pubkey, LoanReserve>,
        dex_router: &MultiDexRouter,
        dlmm: &MeteoraDlmmAdapter,
        clmm: &RaydiumClmmAdapter,
        cpmm: &RaydiumCpmmAdapter,
        max_slot_skew: u64,
        max_total_pools: usize,
        tolerance_bps: u64,
    ) -> SpotPreScreenSummary {
        let started_at = Instant::now();
        let total_routes = candidates.len();
        if max_total_pools > self.entries.len() && !rpc_urls.is_empty() && !candidates.is_empty() {
            let budget = max_total_pools - self.entries.len();
            let all_candidate_pools = collect_candidate_pool_dex_map(
                pools,
                candidates,
                budget.saturating_add(self.entries.len()),
            );
            let missing = all_candidate_pools
                .into_iter()
                .filter(|(key, _)| !self.entries.contains_key(key))
                .take(budget)
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                let keys = missing.iter().map(|(key, _)| *key).collect::<Vec<_>>();
                self.hydrate_pool_keys(
                    rpc_urls,
                    &keys,
                    &missing,
                    dex_router,
                    dlmm,
                    clmm,
                    cpmm,
                    max_slot_skew,
                );
            }
        }
        let mut passed = Vec::new();
        let mut unknown = Vec::new();
        let mut rejected_count = 0usize;
        for candidate in candidates.drain(..) {
            match self.screen_candidate_with_reserves(&candidate, reserves, tolerance_bps) {
                PreScreenVerdict::Pass => passed.push(candidate),
                PreScreenVerdict::Unknown => unknown.push(candidate),
                PreScreenVerdict::RejectNegativeSpread => {
                    rejected_count = rejected_count.saturating_add(1);
                }
            }
        }
        let passed_count = passed.len();
        let unknown_count = unknown.len();
        // Phase 7: best-edge-first dispatch order (see
        // `sort_passed_by_edge_desc`); admission unchanged.
        self.sort_passed_by_edge_desc(&mut passed);
        self.sort_by_bottleneck_depth_desc(&mut unknown);
        candidates.extend(passed);
        candidates.extend(unknown);
        SpotPreScreenSummary {
            unique_pools_considered: self.entries.len(),
            hydrated_pools: self.hydrated_pool_count(),
            routes_total: total_routes,
            prefilter_passed: passed_count,
            prefilter_rejected: rejected_count,
            prefilter_unknown: unknown_count,
            elapsed_us: u64::try_from(started_at.elapsed().as_micros()).unwrap_or(u64::MAX),
        }
    }

    /// Incrementally refresh spot rates for pools affected by live WebSocket
    /// updates in `AccountStore`. Not yet wired into the WS loop (startup
    /// and rescan screening only); retained for that integration.
    #[allow(dead_code)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_from_store(
        &mut self,
        store: &AccountStore,
        updated_keys: &[Pubkey],
        dex_router: &MultiDexRouter,
        dlmm: &MeteoraDlmmAdapter,
        clmm: &RaydiumClmmAdapter,
        cpmm: &RaydiumCpmmAdapter,
        max_slot_skew: u64,
    ) -> usize {
        if updated_keys.is_empty() {
            return 0;
        }
        let mut affected_pools = HashSet::new();
        for key in updated_keys {
            if let Some(snap) = store.get(key) {
                self.snapshots.insert(*key, snap);
            }
            if let Some(pools) = self.dep_to_pools.get(key) {
                affected_pools.extend(pools.iter().copied());
            }
        }
        if affected_pools.is_empty() {
            return 0;
        }

        let mut updated_count = 0usize;
        for pool_key in affected_pools {
            let Some(existing) = self.entries.get(&pool_key).cloned() else {
                continue;
            };
            let mut entries = HashMap::with_capacity(existing.dependencies.len());
            let mut latest_slot = 0u64;
            let mut clock = ClockContext {
                slot: Slot(store.head_slot()),
                epoch: 0,
                unix_timestamp: 0,
            };
            let mut complete = true;
            for dep in &existing.dependencies {
                let snap = store.get(dep).or_else(|| self.snapshots.get(dep).cloned());
                let Some(snap) = snap else {
                    complete = false;
                    break;
                };
                latest_slot = latest_slot.max(snap.slot.0);
                entries.insert(*dep, snap);
            }
            if !complete || entries.is_empty() {
                continue;
            }
            if let Some(clock_snap) = store.get(&CLOCK_SYSVAR_ID) {
                if clock_snap.data.len() >= 40 {
                    if let (Ok(epoch_bytes), Ok(ts_bytes)) = (
                        <[u8; 8]>::try_from(&clock_snap.data[16..24]),
                        <[u8; 8]>::try_from(&clock_snap.data[32..40]),
                    ) {
                        clock.epoch = u64::from_le_bytes(epoch_bytes);
                        clock.unix_timestamp = i64::from_le_bytes(ts_bytes);
                    }
                }
            }
            if clock.slot.0 == 0 {
                clock.slot = Slot(latest_slot);
            }
            let view = SnapshotView::new(clock, entries);
            let mut refreshed = compute_entry_from_view(
                &pool_key,
                existing.dex,
                &view,
                dex_router,
                dlmm,
                clmm,
                cpmm,
                max_slot_skew,
            );
            // Preserve the dependency list so future WS updates continue to
            // refresh this pool even if a transient slot spread makes
            // depth_profile temporarily return None.
            refreshed.dependencies = existing.dependencies;
            self.entries.insert(pool_key, refreshed);
            updated_count = updated_count.saturating_add(1);
        }
        updated_count
    }

    #[allow(clippy::too_many_arguments)]
    fn hydrate_pool_keys(
        &mut self,
        rpc_urls: &[String],
        pool_keys: &[Pubkey],
        pool_dex_list: &[(Pubkey, &'static str)],
        dex_router: &MultiDexRouter,
        dlmm: &MeteoraDlmmAdapter,
        clmm: &RaydiumClmmAdapter,
        cpmm: &RaydiumCpmmAdapter,
        max_slot_skew: u64,
    ) {
        let dex_by_pool = pool_dex_list
            .iter()
            .copied()
            .collect::<HashMap<Pubkey, &'static str>>();
        let mut pending_clmm: Vec<(Pubkey, Pubkey)> = Vec::new();
        let mut pending_damm_v1: Vec<(Pubkey, Pubkey, Pubkey, Vec<Pubkey>)> = Vec::new();
        let mut multi_account_groups: Vec<(Pubkey, &'static str, Vec<Pubkey>)> = Vec::new();
        let mut aux_wave1b_keys = HashSet::<Pubkey>::new();

        // Wave 1: batch fetch pool state accounts (80/chunk).
        for chunk in pool_keys.chunks(HYDRATE_CHUNK_SIZE) {
            let view = match fetch_snapshot_view(rpc_urls, chunk) {
                Ok(view) => view,
                Err(error) => {
                    eprintln!("Spot pre-screener Wave 1 batch skipped: {error}");
                    continue;
                }
            };
            for pool_key in chunk {
                let Some(dex) = dex_by_pool.get(pool_key).copied() else {
                    continue;
                };
                let Some(pool_snap) = view.get(pool_key).cloned() else {
                    continue;
                };
                self.snapshots.insert(*pool_key, pool_snap.clone());
                match dex {
                    "DAMM-V2" | "DLMM-Pro" | "Pump" | "Meteora-DLMM" => {
                        let single_view =
                            SnapshotView::new(view.clock, HashMap::from([(*pool_key, pool_snap)]));
                        let entry = compute_entry_from_view(
                            pool_key,
                            dex,
                            &single_view,
                            dex_router,
                            dlmm,
                            clmm,
                            cpmm,
                            max_slot_skew,
                        );
                        self.set_entry(*pool_key, entry);
                    }
                    "Raydium-CLMM" => {
                        if let Ok(state) = clmm.decode_pool(&pool_snap) {
                            aux_wave1b_keys.insert(state.amm_config);
                            pending_clmm.push((*pool_key, state.amm_config));
                        }
                    }
                    "Raydium-AMMv4" => {
                        if let Ok(state) = arb_raydium_amm_v4::decode_amm_info(&pool_snap.data) {
                            multi_account_groups.push((
                                *pool_key,
                                dex,
                                vec![*pool_key, state.coin_vault, state.pc_vault],
                            ));
                        }
                    }
                    "Raydium-CPMM" => {
                        if let Ok(state) = cpmm.decode_pool(&pool_snap) {
                            let mut group = vec![
                                *pool_key,
                                state.amm_config,
                                state.token_0_mint,
                                state.token_1_mint,
                                state.token_0_vault,
                                state.token_1_vault,
                                state.observation_key,
                            ];
                            group.sort_unstable();
                            group.dedup();
                            multi_account_groups.push((*pool_key, dex, group));
                        }
                    }
                    "DAMM-V1" => {
                        if let Ok(state) = arb_meteora_damm_v1::decode_pool(&pool_snap.data) {
                            aux_wave1b_keys.insert(state.a_vault);
                            aux_wave1b_keys.insert(state.b_vault);
                            let base_keys = vec![
                                *pool_key,
                                state.token_a_mint,
                                state.token_b_mint,
                                state.a_vault,
                                state.b_vault,
                                state.a_vault_lp,
                                state.b_vault_lp,
                            ];
                            pending_damm_v1.push((
                                *pool_key,
                                state.a_vault,
                                state.b_vault,
                                base_keys,
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }

        // Wave 1b: shared CLMM AmmConfigs + DAMM-V1 Vaults (80/chunk).
        if !aux_wave1b_keys.is_empty() {
            let mut aux_list = aux_wave1b_keys.into_iter().collect::<Vec<_>>();
            aux_list.sort_unstable();
            for chunk in aux_list.chunks(HYDRATE_CHUNK_SIZE) {
                let view = match fetch_snapshot_view(rpc_urls, chunk) {
                    Ok(view) => view,
                    Err(error) => {
                        eprintln!("Spot pre-screener Wave 1b batch skipped: {error}");
                        continue;
                    }
                };
                for key in chunk {
                    if let Some(snap) = view.get(key) {
                        self.snapshots.insert(*key, snap.clone());
                    }
                }
            }
        }

        // Resolve CLMM entries using hydrated pool + cached AmmConfig.
        for (pool_key, amm_config_key) in pending_clmm {
            let Some(pool_snap) = self.snapshots.get(&pool_key).cloned() else {
                continue;
            };
            let mut entries = HashMap::from([(pool_key, pool_snap)]);
            if let Some(cfg_snap) = self.snapshots.get(&amm_config_key).cloned() {
                entries.insert(amm_config_key, cfg_snap);
            }
            let clmm_view = SnapshotView::new(
                ClockContext {
                    slot: Slot(1),
                    epoch: 0,
                    unix_timestamp: 0,
                },
                entries,
            );
            let mut entry = compute_entry_from_view(
                &pool_key,
                "Raydium-CLMM",
                &clmm_view,
                dex_router,
                dlmm,
                clmm,
                cpmm,
                max_slot_skew,
            );
            entry.dependencies = vec![pool_key, amm_config_key];
            self.set_entry(pool_key, entry);
        }

        // Discover DAMM-V1 lp_mint/token_vault keys from hydrated Vault accounts
        // and queue each DAMM-V1 pool into Wave 2 coherent chunks.
        for (pool_key, a_vault, b_vault, base_keys) in pending_damm_v1 {
            let Some(pool_snap) = self.snapshots.get(&pool_key).cloned() else {
                continue;
            };
            let mut bootstrap_entries = HashMap::from([(pool_key, pool_snap)]);
            for v_key in [a_vault, b_vault] {
                if let Some(v_snap) = self.snapshots.get(&v_key).cloned() {
                    bootstrap_entries.insert(v_key, v_snap);
                }
            }
            let bootstrap_view = SnapshotView::new(
                ClockContext {
                    slot: Slot(1),
                    epoch: 0,
                    unix_timestamp: 0,
                },
                bootstrap_entries,
            );
            let mut group = match dex_router.discover_account_keys(
                &pool_key,
                &bootstrap_view,
                SwapForY::X_TO_Y,
            ) {
                Ok(discovered) => discovered.required,
                Err(_) => base_keys,
            };
            group.sort_unstable();
            group.dedup();
            if group.len() <= HYDRATE_CHUNK_SIZE {
                multi_account_groups.push((pool_key, "DAMM-V1", group));
            }
        }

        // Wave 2: pack constant-product multi-account groups into <=80-key
        // coherent fetch_snapshot_view batches so pool + vaults share one slot.
        let batches = pack_coherent_pool_groups(multi_account_groups, HYDRATE_CHUNK_SIZE);
        for (chunk_keys, pools_in_chunk) in batches {
            let view = match fetch_snapshot_view(rpc_urls, &chunk_keys) {
                Ok(view) => view,
                Err(error) => {
                    eprintln!("Spot pre-screener Wave 2 batch skipped: {error}");
                    continue;
                }
            };
            for key in &chunk_keys {
                if let Some(snap) = view.get(key) {
                    self.snapshots.insert(*key, snap.clone());
                }
            }
            for (pool_key, dex, deps) in pools_in_chunk {
                let mut entry = compute_entry_from_view(
                    &pool_key,
                    dex,
                    &view,
                    dex_router,
                    dlmm,
                    clmm,
                    cpmm,
                    max_slot_skew,
                );
                entry.dependencies = deps;
                self.set_entry(pool_key, entry);
            }
        }
    }
}

fn collect_candidate_pool_dex_map(
    pools: &[Pool],
    candidates: &[Candidate],
    max_pools: usize,
) -> Vec<(Pubkey, &'static str)> {
    let pool_dex_lookup = pools
        .iter()
        .map(|pool| (pool.key, pool.dex))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for candidate in candidates {
        for (index, hop) in candidate.route_hops.iter().enumerate() {
            if ordered.len() >= max_pools {
                return ordered;
            }
            if seen.insert(hop.pool) {
                let dex = candidate
                    .route_dexes
                    .get(index)
                    .copied()
                    .or_else(|| pool_dex_lookup.get(&hop.pool).copied())
                    .unwrap_or("Unknown");
                ordered.push((hop.pool, dex));
            }
        }
    }
    ordered
}

#[allow(clippy::type_complexity)]
fn pack_coherent_pool_groups(
    groups: Vec<(Pubkey, &'static str, Vec<Pubkey>)>,
    max_keys_per_chunk: usize,
) -> Vec<(Vec<Pubkey>, Vec<(Pubkey, &'static str, Vec<Pubkey>)>)> {
    let mut batches = Vec::new();
    let mut current_keys = BTreeSet::<Pubkey>::new();
    let mut current_pools: Vec<(Pubkey, &'static str, Vec<Pubkey>)> = Vec::new();

    for (pool_key, dex, deps) in groups {
        if deps.len() > max_keys_per_chunk {
            continue;
        }
        let additional = deps.iter().filter(|k| !current_keys.contains(*k)).count();
        if !current_pools.is_empty()
            && current_keys.len().saturating_add(additional) > max_keys_per_chunk
        {
            batches.push((current_keys.into_iter().collect(), current_pools));
            current_keys = BTreeSet::new();
            current_pools = Vec::new();
        }
        current_keys.extend(deps.iter().copied());
        current_pools.push((pool_key, dex, deps));
    }
    if !current_pools.is_empty() {
        batches.push((current_keys.into_iter().collect(), current_pools));
    }
    batches
}

#[allow(clippy::too_many_arguments)]
fn compute_entry_from_view(
    pool_key: &Pubkey,
    dex: &'static str,
    view: &SnapshotView,
    dex_router: &MultiDexRouter,
    dlmm: &MeteoraDlmmAdapter,
    clmm: &RaydiumClmmAdapter,
    cpmm: &RaydiumCpmmAdapter,
    _max_slot_skew: u64,
) -> PoolSpotEntry {
    let (mut rate_xy, depth_xy) =
        spot_rate_from_depth_profile(pool_key, dex, view, dex_router, SwapForY::X_TO_Y);
    let (mut rate_yx, depth_yx) =
        spot_rate_from_depth_profile(pool_key, dex, view, dex_router, SwapForY::Y_TO_X);

    match dex {
        "Meteora-DLMM" => {
            if rate_xy.is_none() || rate_yx.is_none() {
                if let Some((xy, yx)) = dlmm_spot_rates(pool_key, view, dlmm) {
                    rate_xy = rate_xy.or(Some(xy));
                    rate_yx = rate_yx.or(Some(yx));
                }
            }
        }
        "Raydium-CLMM" => {
            if rate_xy.is_none() || rate_yx.is_none() {
                if let Some((xy, yx)) = clmm_spot_rates(pool_key, view, clmm) {
                    rate_xy = rate_xy.or(Some(xy));
                    rate_yx = rate_yx.or(Some(yx));
                }
            }
        }
        "DAMM-V2" => {
            if let Some(snap) = view.get(pool_key) {
                if let Ok(state) = arb_damm_v2::decode_pool(&snap.data) {
                    // Only apply DAMM v2's fee if it is a sound lower bound:
                    // no dynamic fee, and either no active fee decay
                    // scheduler or the deprecated RateLimiter mode (which
                    // charges the cliff flat since cp-amm 0.2.6).
                    if !state.fees.dynamic.initialized
                        && (state.fees.base_fee_mode == 2
                            || state.fees.number_of_period == 0
                            || state.fees.reduction_factor == 0)
                    {
                        let current_point = match state.activation_type {
                            0 => view.clock.slot.0,
                            1 => u64::try_from(view.clock.unix_timestamp).unwrap_or(0),
                            _ => 0,
                        };
                        if let Ok(fee_num) = state
                            .fees
                            .total_trading_fee_numerator(current_point, state.sqrt_price)
                        {
                            if let Some(keep) = FEE_DENOM_1E9.checked_sub(u128::from(fee_num)) {
                                rate_xy =
                                    rate_xy.and_then(|r| r.apply_fee_keep(keep, FEE_DENOM_1E9));
                                rate_yx =
                                    rate_yx.and_then(|r| r.apply_fee_keep(keep, FEE_DENOM_1E9));
                            }
                        }
                    }
                }
            }
        }
        "Raydium-AMMv4" => {
            if let Some(snap) = view.get(pool_key) {
                if let Ok(state) = arb_raydium_amm_v4::decode_amm_info(&snap.data) {
                    let den = u128::from(state.swap_fee_denominator);
                    if let Some(keep) = den.checked_sub(u128::from(state.swap_fee_numerator)) {
                        rate_xy = rate_xy.and_then(|r| r.apply_fee_keep(keep, den));
                        rate_yx = rate_yx.and_then(|r| r.apply_fee_keep(keep, den));
                    }
                }
            }
        }
        "Raydium-CPMM" => {
            if let Some(snap) = view.get(pool_key) {
                if let Ok(state) = cpmm.decode_pool(snap) {
                    if let Some(cfg_snap) = view.get(&state.amm_config) {
                        if let Ok(cfg) = cpmm.decode_config(cfg_snap) {
                            let trade_keep =
                                FEE_DENOM_1E6.checked_sub(u128::from(cfg.trade_fee_rate));
                            if let Some(keep) = trade_keep {
                                rate_xy =
                                    rate_xy.and_then(|r| r.apply_fee_keep(keep, FEE_DENOM_1E6));
                                rate_yx =
                                    rate_yx.and_then(|r| r.apply_fee_keep(keep, FEE_DENOM_1E6));
                            }
                            if state.enable_creator_fee && cfg.creator_fee_rate > 0 {
                                if let Some(c_keep) =
                                    FEE_DENOM_1E6.checked_sub(u128::from(cfg.creator_fee_rate))
                                {
                                    rate_xy = rate_xy
                                        .and_then(|r| r.apply_fee_keep(c_keep, FEE_DENOM_1E6));
                                    rate_yx = rate_yx
                                        .and_then(|r| r.apply_fee_keep(c_keep, FEE_DENOM_1E6));
                                }
                            }
                        }
                    }
                }
            }
        }
        "DAMM-V1" => {
            if let Some(snap) = view.get(pool_key) {
                if let Ok(state) = arb_meteora_damm_v1::decode_pool(&snap.data) {
                    if !state.enabled || state.is_stable_curve || state.partner_fee_numerator != 0 {
                        rate_xy = None;
                        rate_yx = None;
                    } else if let Some(keep) = u128::from(state.trade_fee_denominator)
                        .checked_sub(u128::from(state.trade_fee_numerator))
                    {
                        let den = u128::from(state.trade_fee_denominator);
                        rate_xy = rate_xy.and_then(|r| r.apply_fee_keep(keep, den));
                        rate_yx = rate_yx.and_then(|r| r.apply_fee_keep(keep, den));
                    }
                }
            }
        }
        _ => {}
    }

    PoolSpotEntry {
        dex,
        rate_xy,
        rate_yx,
        // Fallback rates (DLMM/CLMM sqrt-price paths above) have no measured
        // directional depth, so depth stays None = unknown for those pools
        // rather than being inferred from the rate.
        depth_xy,
        depth_yx,
        dependencies: vec![*pool_key],
    }
}

/// `(spot rate, directional absorbable depth)` from one `depth_profile`
/// read. The depth is returned even when the rate is degenerate, and is
/// `None` only when no profile could be read at all.
fn spot_rate_from_depth_profile(
    pool_key: &Pubkey,
    dex: &'static str,
    view: &SnapshotView,
    dex_router: &MultiDexRouter,
    swap_for_y: SwapForY,
) -> (Option<SpotRate>, Option<u128>) {
    let Some(depth) = dex_router.depth_profile(pool_key, view, swap_for_y) else {
        return (None, None);
    };
    let absorbable = Some(depth.absorbable_input);
    let Some((num, den)) = depth.rate() else {
        return (None, absorbable);
    };
    let Some(rate) = SpotRate::new(num, den) else {
        return (None, absorbable);
    };
    let mech = dex_router.mechanism(pool_key, view);
    // ConcentratedTick (Raydium-CLMM, DLMM-Pro) reports a 1-tick secant rather than
    // instantaneous spot; widen upward by (10_000 + step_bps + 1)/10_000 so
    // `RejectNegativeSpread` remains a sound upper bound.
    let rate = if matches!(mech, PoolMechanism::ConcentratedTick) || dex == "DLMM-Pro" {
        rate.widen_bps(u128::from(depth.step_bps).saturating_add(1))
    } else {
        Some(rate)
    };
    (rate, absorbable)
}

fn dlmm_spot_rates(
    pool_key: &Pubkey,
    view: &SnapshotView,
    dlmm: &MeteoraDlmmAdapter,
) -> Option<(SpotRate, SpotRate)> {
    let snap = view.get(pool_key)?;
    let lb_pair = dlmm.decode_lb_pair(snap).ok()?;
    if lb_pair.status().ok()? != DlmmPairStatus::Enabled {
        return None;
    }
    let price = get_price_from_id(lb_pair.active_id, lb_pair.bin_step).ok()?;
    if price == 0 {
        return None;
    }
    let base_fee = lb_pair.get_base_fee().ok()?;
    let precision = u128::from(DLMM_FEE_PRECISION);
    let keep = precision.checked_sub(base_fee)?;
    let xy = SpotRate::new(price, Q64_ONE)?.apply_fee_keep(keep, precision)?;
    let yx = SpotRate::new(Q64_ONE, price)?.apply_fee_keep(keep, precision)?;
    Some((xy, yx))
}

fn clmm_spot_rates(
    pool_key: &Pubkey,
    view: &SnapshotView,
    clmm: &RaydiumClmmAdapter,
) -> Option<(SpotRate, SpotRate)> {
    let snap = view.get(pool_key)?;
    let state = clmm.decode_pool(snap).ok()?;
    if !state.swap_enabled() || state.sqrt_price_x64 == 0 {
        return None;
    }
    let (mut xy, mut yx) = clmm_spot_rates_from_sqrt_price(state.sqrt_price_x64)?;
    if let Some(cfg_snap) = view.get(&state.amm_config) {
        if let Ok(cfg) = clmm.decode_amm_config(cfg_snap) {
            if let Some(keep) = FEE_DENOM_1E6.checked_sub(u128::from(cfg.trade_fee_rate)) {
                xy = xy.apply_fee_keep(keep, FEE_DENOM_1E6)?;
                yx = yx.apply_fee_keep(keep, FEE_DENOM_1E6)?;
            }
        }
    }
    Some((xy, yx))
}

/// Exact integer upper-bound rates `(rate_xy, rate_yx)` from Q64.64 `sqrt_price_x64`.
/// `P = sqrt_price^2 / 2^128` (Y raw per X raw).
pub(super) fn clmm_spot_rates_from_sqrt_price(
    sqrt_price_x64: u128,
) -> Option<(SpotRate, SpotRate)> {
    if sqrt_price_x64 == 0 {
        return None;
    }
    let price = mul_u256(sqrt_price_x64, sqrt_price_x64);
    if price.is_zero() {
        return None;
    }
    let q64_lo_mask = u128::from(u64::MAX);
    let q64 = if price.hi < Q64_ONE {
        Some((price.hi << 64) | (price.lo >> 64))
    } else {
        None
    };

    // X -> Y upper bound (>= P):
    let rate_xy = if let Some(q) = q64 {
        if q == 0 {
            // P < 2^-64 => price.hi == 0 and price.lo < 2^64.
            // P = price.lo / 2^128 <= 1 / floor(2^128 / price.lo).
            let inv_floor = arb_math::u256_div_u128(U256 { hi: 1, lo: 0 }, price.lo).ok()?;
            SpotRate::new(1, inv_floor.max(1))?
        } else {
            let rem = price.lo & q64_lo_mask;
            let ceil_q64 = if rem == 0 { q } else { q.checked_add(1)? };
            SpotRate::new(ceil_q64, Q64_ONE)?
        }
    } else {
        // P >= 2^64: P = price.hi + price.lo / 2^128 <= ceil_hi.
        let ceil_hi = if price.lo == 0 {
            price.hi
        } else {
            price.hi.checked_add(1)?
        };
        SpotRate::new(ceil_hi, 1)?
    };

    // Y -> X upper bound (>= 1 / P):
    let rate_yx = if price.hi == 0 {
        // P < 1: 1/P = 2^128 / price.lo <= ceil(2^128 / price.lo) / 1.
        let (q, rem) = arb_math::u256_div_rem_u128(U256 { hi: 1, lo: 0 }, price.lo).ok()?;
        let q128 = q.try_to_u128()?;
        let ceil_q = if rem == 0 { q128 } else { q128.checked_add(1)? };
        SpotRate::new(ceil_q, 1)?
    } else if let Some(q) = q64 {
        // q > 0 and price >= q * 2^64 => 2^128 / price <= 2^64 / q.
        SpotRate::new(Q64_ONE, q)?
    } else {
        // price >= price.hi * 2^128 => 1 / P <= 1 / price.hi.
        SpotRate::new(1, price.hi)?
    };

    Some((rate_xy, rate_yx))
}

fn scale_ratio_upper_bound(num: u128, den: u128, mul_num: u128, mul_den: u128) -> Option<SpotRate> {
    if num == 0 || den == 0 || mul_num == 0 || mul_den == 0 {
        return None;
    }
    let g1 = gcd_u128(num, mul_den);
    let g2 = gcd_u128(mul_num, den);
    let n1 = num / g1;
    let d2 = mul_den / g1;
    let n2 = mul_num / g2;
    let d1 = den / g2;

    if let (Some(n), Some(d)) = (n1.checked_mul(n2), d1.checked_mul(d2)) {
        return SpotRate::new(n, d);
    }
    let mut num_256 = mul_u256(n1, n2);
    let mut den_256 = mul_u256(d1, d2);
    while num_256.hi > 0 || den_256.hi > 0 {
        let num_odd = (num_256.lo & 1) == 1;
        num_256 = shr1_u256(num_256);
        if num_odd {
            num_256 = num_256.checked_add(U256 { hi: 0, lo: 1 })?;
        }
        den_256 = shr1_u256(den_256);
        if den_256.is_zero() {
            return None;
        }
    }
    SpotRate::new(num_256.lo, den_256.lo)
}

fn shr1_u256(val: U256) -> U256 {
    U256 {
        hi: val.hi >> 1,
        lo: (val.lo >> 1) | ((val.hi & 1) << 127),
    }
}

pub(super) fn rate_product_beats_threshold(
    rates: &[SpotRate],
    best_reserve_fee_sf: u64,
    tolerance_bps: u64,
) -> PreScreenVerdict {
    if rates.len() < 2 || rates.len() > arb_strategy::graph::MAX_ROUTE_HOPS {
        return PreScreenVerdict::Unknown;
    }
    let flash_sf = u128::from(best_reserve_fee_sf);
    if flash_sf >= SF60_ONE {
        return PreScreenVerdict::RejectNegativeSpread;
    }
    let Some(flash_num) = SF60_ONE.checked_add(flash_sf) else {
        return PreScreenVerdict::Unknown;
    };
    let tol = u128::from(tolerance_bps.min(10_000));
    let Some(lhs_thresh) = flash_num.checked_mul(10_000) else {
        return PreScreenVerdict::Unknown;
    };
    let Some(tol_scaled) = tol.checked_mul(SF60_ONE) else {
        return PreScreenVerdict::Unknown;
    };
    if lhs_thresh <= tol_scaled {
        return PreScreenVerdict::Pass;
    }
    let Some(thresh_rate) = SpotRate::new(lhs_thresh - tol_scaled, 10_000 * SF60_ONE) else {
        return PreScreenVerdict::Unknown;
    };

    if let Some(verdict) = compare_product_u256(rates, thresh_rate) {
        return verdict;
    }
    compare_product_u512(rates, thresh_rate).unwrap_or(PreScreenVerdict::Unknown)
}

fn compare_product_u256(rates: &[SpotRate], thresh: SpotRate) -> Option<PreScreenVerdict> {
    let mut num = U256 { hi: 0, lo: 1 };
    let mut den = U256 { hi: 0, lo: 1 };
    for rate in rates {
        num = u256_mul_u128(num, rate.num).ok()?;
        den = u256_mul_u128(den, rate.den).ok()?;
    }
    let lhs = u256_mul_u128(num, thresh.den).ok()?;
    let rhs = u256_mul_u128(den, thresh.num).ok()?;
    if lhs > rhs {
        Some(PreScreenVerdict::Pass)
    } else {
        Some(PreScreenVerdict::RejectNegativeSpread)
    }
}

fn compare_product_u512(rates: &[SpotRate], thresh: SpotRate) -> Option<PreScreenVerdict> {
    let mut num = U512::ONE;
    let mut den = U512::ONE;
    for rate in rates {
        num = num.checked_mul_u128(rate.num)?;
        den = den.checked_mul_u128(rate.den)?;
    }
    let lhs = num.checked_mul_u128(thresh.den)?;
    let rhs = den.checked_mul_u128(thresh.num)?;
    if lhs > rhs {
        Some(PreScreenVerdict::Pass)
    } else {
        Some(PreScreenVerdict::RejectNegativeSpread)
    }
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

pub(super) fn parse_prefilter_max_pools(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_PREFILTER_MAX_POOLS)
        .min(MAX_PREFILTER_MAX_POOLS)
}

pub(super) fn configured_prefilter_max_pools() -> usize {
    parse_prefilter_max_pools(std::env::var("SCAN_PREFILTER_MAX_POOLS").ok().as_deref())
}

pub(super) fn parse_prefilter_tolerance_bps(raw: Option<&str>) -> u64 {
    raw.map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_PREFILTER_TOLERANCE_BPS)
        .min(MAX_PREFILTER_TOLERANCE_BPS)
}

pub(super) fn configured_prefilter_tolerance_bps() -> u64 {
    parse_prefilter_tolerance_bps(
        std::env::var("SCAN_PREFILTER_TOLERANCE_BPS")
            .ok()
            .as_deref(),
    )
}

pub(super) fn parse_speculative_pool_watch_pct(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_SPECULATIVE_POOL_WATCH_PCT)
        .min(100)
}

pub(super) fn configured_speculative_pool_watch_pct() -> usize {
    parse_speculative_pool_watch_pct(
        std::env::var("SCAN_SPECULATIVE_POOL_WATCH_PCT")
            .ok()
            .as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_strategy::{LegDirection, RouteHop};

    fn make_candidate_hops(hops: Vec<(Pubkey, SwapForY, Pubkey, Pubkey)>) -> Candidate {
        let loan_mint = hops[0].2;
        let mid_mint = hops[0].3;
        let pool_a = hops[0].0;
        let pool_b = hops.last().unwrap().0;
        let route_hops = hops
            .into_iter()
            .map(|(pool, swap_for_y, input_mint, output_mint)| RouteHop {
                pool,
                direction: LegDirection {
                    swap_for_y,
                    input_mint,
                    output_mint,
                },
            })
            .collect::<Vec<_>>();
        let n = route_hops.len();
        Candidate {
            flash_reserve: Pubkey::new_unique(),
            wsol_reserve: None,
            loan_mint,
            mid_mint,
            pool_a,
            pool_a_dex: "Raydium-CPMM",
            pool_a_rank: 100,
            pool_b,
            pool_b_dex: "Raydium-AMMv4",
            pool_b_rank: 100,
            route_hops,
            route_dexes: vec!["Raydium-CPMM"; n],
            route_ranks: vec![100; n],
        }
    }

    #[test]
    fn screen_two_hop_checks_both_directions_before_rejecting() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();

        let mut table = PoolSpotTable::new();
        // Forward: 100 * (1/105) = 0.952 < 1 (negative).
        // Reverse: pool_b X->Y = 105, pool_a Y->X = 1/100 => 105/100 = 1.05 > 1 (Pass!).
        table.insert_test_entry(
            pool_a,
            "Raydium-CPMM",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );
        table.insert_test_entry(
            pool_b,
            "Raydium-AMMv4",
            SpotRate::new(105, 1),
            SpotRate::new(1, 105),
        );

        let candidate = make_candidate_hops(vec![
            (pool_a, SwapForY::X_TO_Y, loan, mid),
            (pool_b, SwapForY::Y_TO_X, mid, loan),
        ]);
        assert_eq!(
            table.screen_candidate(&candidate, 0, 10),
            PreScreenVerdict::Pass,
            "two-hop screening must pass when the reverse direction has positive spread"
        );

        // Both pools identical => 1.0 * 1.0 = 1.000; with tolerance_bps = 0 and flash_fee > 0 => Reject.
        let mut table_flat = PoolSpotTable::new();
        table_flat.insert_test_entry(
            pool_a,
            "Raydium-CPMM",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );
        table_flat.insert_test_entry(
            pool_b,
            "Raydium-AMMv4",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );
        assert_eq!(
            table_flat.screen_candidate(&candidate, 1_000_000_000_000_000, 0),
            PreScreenVerdict::RejectNegativeSpread
        );
    }

    #[test]
    fn phase7_pass_routes_are_ranked_by_marginal_edge_desc() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        // Low-edge pair: product exactly par in both directions.
        let low_a = Pubkey::new_unique();
        let low_b = Pubkey::new_unique();
        // High-edge pair: forward product 1.05.
        let high_a = Pubkey::new_unique();
        let high_b = Pubkey::new_unique();

        let mut table = PoolSpotTable::new();
        table.insert_test_entry(
            low_a,
            "Raydium-CPMM",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );
        table.insert_test_entry(
            low_b,
            "Raydium-AMMv4",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );
        table.insert_test_entry(
            high_a,
            "Raydium-CPMM",
            SpotRate::new(105, 1),
            SpotRate::new(1, 105),
        );
        table.insert_test_entry(
            high_b,
            "Raydium-AMMv4",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );

        let low = make_candidate_hops(vec![
            (low_a, SwapForY::X_TO_Y, loan, mid),
            (low_b, SwapForY::Y_TO_X, mid, loan),
        ]);
        let high = make_candidate_hops(vec![
            (high_a, SwapForY::X_TO_Y, loan, mid),
            (high_b, SwapForY::Y_TO_X, mid, loan),
        ]);

        // Edge scale: par = 1_000_000, +5% = 1_050_000.
        assert_eq!(table.candidate_edge_scale_x1e6(&low), Some(1_000_000));
        assert_eq!(table.candidate_edge_scale_x1e6(&high), Some(1_050_000));
        // Both still screen as Pass at zero flash fee with 10bps tolerance:
        // ranking must never change admission.
        assert_eq!(table.screen_candidate(&low, 0, 10), PreScreenVerdict::Pass);
        assert_eq!(table.screen_candidate(&high, 0, 10), PreScreenVerdict::Pass);

        // Input order is low-first; edge ranking must put high first.
        let mut passed = vec![low.clone(), high.clone()];
        table.sort_passed_by_edge_desc(&mut passed);
        assert_eq!(passed[0].pool_a, high.pool_a);
        assert_eq!(passed[1].pool_a, low.pool_a);

        // Reversed input order must produce the identical ranking.
        let mut reversed = vec![high, low];
        table.sort_passed_by_edge_desc(&mut reversed);
        assert_eq!(reversed[0].pool_a, high_a);
        assert_eq!(reversed[1].pool_a, low_a);
    }

    #[test]
    fn screen_multi_hop_three_to_six_hops_uses_exact_u256_and_u512_without_overflow() {
        let m0 = Pubkey::new_unique();
        let m1 = Pubkey::new_unique();
        let m2 = Pubkey::new_unique();
        let m3 = Pubkey::new_unique();
        let m4 = Pubkey::new_unique();
        let m5 = Pubkey::new_unique();

        let pools: Vec<Pubkey> = (0..6).map(|_| Pubkey::new_unique()).collect();
        let mut table = PoolSpotTable::new();
        // Create large coprime 64-bit rates across 6 hops whose product exceeds U256 (needs U512).
        let big = 1_000_000_000_000_000_003u128; // prime > 2^59
        for (idx, p) in pools.iter().enumerate() {
            let num = if idx == 0 {
                big + 10_000_000_000_000_000u128 // +1% on hop 0
            } else {
                big + (idx as u128) * 2
            };
            table.insert_test_entry(
                *p,
                "Raydium-CPMM",
                SpotRate::new(num, big),
                SpotRate::new(big, num),
            );
        }
        let six_hop = make_candidate_hops(vec![
            (pools[0], SwapForY::X_TO_Y, m0, m1),
            (pools[1], SwapForY::X_TO_Y, m1, m2),
            (pools[2], SwapForY::X_TO_Y, m2, m3),
            (pools[3], SwapForY::X_TO_Y, m3, m4),
            (pools[4], SwapForY::X_TO_Y, m4, m5),
            (pools[5], SwapForY::X_TO_Y, m5, m0),
        ]);
        assert_eq!(
            table.screen_candidate(&six_hop, 1_000_000_000_000_000, 10),
            PreScreenVerdict::Pass
        );

        // Invert hop 0 to make the 6-hop cycle lose ~1% => RejectNegativeSpread.
        table.insert_test_entry(
            pools[0],
            "Raydium-CPMM",
            SpotRate::new(big, big + 10_000_000_000_000_000u128),
            SpotRate::new(big + 10_000_000_000_000_000u128, big),
        );
        assert_eq!(
            table.screen_candidate(&six_hop, 1_000_000_000_000_000, 10),
            PreScreenVerdict::RejectNegativeSpread
        );
    }

    #[test]
    fn screen_returns_unknown_when_any_hop_lacks_spot_rate_such_as_stable_amm() {
        let loan = Pubkey::new_unique();
        let m1 = Pubkey::new_unique();
        let m2 = Pubkey::new_unique();
        let p0 = Pubkey::new_unique();
        let p1 = Pubkey::new_unique();
        let p2 = Pubkey::new_unique();

        let mut table = PoolSpotTable::new();
        table.insert_test_entry(p0, "Raydium-CPMM", SpotRate::new(100, 101), None);
        // p1 (e.g. Raydium-Stable) has no depth_profile rate -> Unknown.
        table.insert_test_entry(p1, "Raydium-Stable", None, None);
        table.insert_test_entry(p2, "DAMM-V2", SpotRate::new(100, 101), None);

        let three_hop = make_candidate_hops(vec![
            (p0, SwapForY::X_TO_Y, loan, m1),
            (p1, SwapForY::X_TO_Y, m1, m2),
            (p2, SwapForY::X_TO_Y, m2, loan),
        ]);
        assert_eq!(
            table.screen_candidate(&three_hop, 0, 10),
            PreScreenVerdict::Unknown
        );
    }

    #[test]
    fn absent_reserve_fee_is_unknown_not_zero_fee_pass_but_present_zero_passes() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();

        let mut table = PoolSpotTable::new();
        // Same profitable reverse direction as
        // `screen_two_hop_checks_both_directions_before_rejecting`:
        // 105 * (1/100) = 1.05 > 1, so with a known zero fee this passes.
        table.insert_test_entry(
            pool_a,
            "Raydium-CPMM",
            SpotRate::new(100, 1),
            SpotRate::new(1, 100),
        );
        table.insert_test_entry(
            pool_b,
            "Raydium-AMMv4",
            SpotRate::new(105, 1),
            SpotRate::new(1, 105),
        );
        let candidate = make_candidate_hops(vec![
            (pool_a, SwapForY::X_TO_Y, loan, mid),
            (pool_b, SwapForY::Y_TO_X, mid, loan),
        ]);

        // Absent from the reserve map: fee is unknown, so the verdict must
        // defer as `Unknown` (exact evaluation fails closed) rather than
        // `Pass` on an assumed 0 fee.
        assert_eq!(
            table.screen_candidate_with_reserves(&candidate, &HashMap::new(), 10),
            PreScreenVerdict::Unknown,
            "absent reserve fee must not screen as zero-fee Pass"
        );

        // Present with a legitimately known 0 live fee: unchanged Pass path.
        let known_zero = HashMap::from([(
            candidate.flash_reserve,
            LoanReserve {
                key: candidate.flash_reserve,
                mint: loan,
                flash_fee_sf: 0,
                available_liquidity: 1,
                price_fresh: true,
            },
        )]);
        assert_eq!(
            table.screen_candidate_with_reserves(&candidate, &known_zero, 10),
            PreScreenVerdict::Pass,
            "present zero fee keeps the existing Pass path"
        );
    }

    #[test]
    fn clmm_sqrt_price_upper_bounds_hold_across_full_price_range() {
        // Test P = 1 (sqrt = 2^64), P < 1 (sqrt = 2^60), P > 1 (sqrt = 2^70),
        // and extreme P < 2^-64 (sqrt = 2^20).
        for sqrt in [
            1u128 << 64,
            1u128 << 60,
            1u128 << 70,
            (1u128 << 64) + 123_456_789,
            1u128 << 20,
            1u128 << 95,
        ] {
            let (xy, yx) = clmm_spot_rates_from_sqrt_price(sqrt).expect("valid sqrt price");
            // Exact P = sqrt^2 / 2^128. Check xy >= P and yx >= 1/P => xy * yx >= 1.
            let prod = u256_mul_u128(mul_u256(xy.num, yx.num), 1).unwrap();
            let denom = u256_mul_u128(mul_u256(xy.den, yx.den), 1).unwrap();
            assert!(
                prod >= denom,
                "upper bounds must satisfy xy * yx >= 1 for sqrt={sqrt}"
            );
        }
        assert!(clmm_spot_rates_from_sqrt_price(0).is_none());
    }

    #[test]
    fn config_parsers_clamp_and_default_cleanly() {
        assert_eq!(parse_prefilter_max_pools(None), 2_500);
        assert_eq!(parse_prefilter_max_pools(Some("0")), 0);
        assert_eq!(parse_prefilter_max_pools(Some("999999")), 20_000);
        assert_eq!(parse_prefilter_tolerance_bps(None), 10);
        assert_eq!(parse_prefilter_tolerance_bps(Some("25")), 25);
        assert_eq!(parse_prefilter_tolerance_bps(Some("99999")), 5_000);
        assert_eq!(parse_speculative_pool_watch_pct(None), 0);
        assert_eq!(parse_speculative_pool_watch_pct(Some("50")), 50);
        assert_eq!(parse_speculative_pool_watch_pct(Some("200")), 100);
    }

    #[test]
    fn bottleneck_depth_orders_unknown_routes_deepest_first_unknown_last() {
        // (ii) Among routes the spot screen cannot verdict (no rates here),
        // hydrated depth orders exact-quote priority: deepest bottleneck
        // first, shallow next, unknown depth last — never treated as deep.
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let deep_a = Pubkey::new_unique();
        let deep_b = Pubkey::new_unique();
        let shallow_a = Pubkey::new_unique();
        let shallow_b = Pubkey::new_unique();
        let unknown_a = Pubkey::new_unique();
        let unknown_b = Pubkey::new_unique();

        let mut table = PoolSpotTable::new();
        table.insert_test_entry_with_depth(
            deep_a,
            "Raydium-CPMM",
            None,
            None,
            Some(900_000),
            Some(1_000),
        );
        table.insert_test_entry_with_depth(
            deep_b,
            "Raydium-CPMM",
            None,
            None,
            Some(1_000),
            Some(800_000),
        );
        table.insert_test_entry_with_depth(shallow_a, "Raydium-CPMM", None, None, Some(10), None);
        table.insert_test_entry_with_depth(shallow_b, "Raydium-CPMM", None, None, None, Some(20));
        table.insert_test_entry(unknown_a, "Raydium-Stable", None, None);
        table.insert_test_entry(unknown_b, "Raydium-Stable", None, None);

        let deep = make_candidate_hops(vec![
            (deep_a, SwapForY::X_TO_Y, loan, mid),
            (deep_b, SwapForY::Y_TO_X, mid, loan),
        ]);
        let shallow = make_candidate_hops(vec![
            (shallow_a, SwapForY::X_TO_Y, loan, mid),
            (shallow_b, SwapForY::Y_TO_X, mid, loan),
        ]);
        let unknown = make_candidate_hops(vec![
            (unknown_a, SwapForY::X_TO_Y, loan, mid),
            (unknown_b, SwapForY::Y_TO_X, mid, loan),
        ]);

        assert_eq!(table.bottleneck_depth(&deep), Some(800_000));
        assert_eq!(table.bottleneck_depth(&shallow), Some(10));
        assert_eq!(table.bottleneck_depth(&unknown), None);

        let mut routes = vec![unknown.clone(), shallow.clone(), deep.clone()];
        table.sort_by_bottleneck_depth_desc(&mut routes);
        assert_eq!(
            routes[0].pool_a, deep.pool_a,
            "deepest unknown-verdict route first"
        );
        assert_eq!(routes[1].pool_a, shallow.pool_a);
        assert_eq!(
            routes[2].pool_a, unknown.pool_a,
            "unknown depth sorts last, never as deep"
        );
    }

    #[test]
    fn pack_coherent_pool_groups_keeps_each_group_atomic_within_limit() {
        let k1 = Pubkey::new_unique();
        let k2 = Pubkey::new_unique();
        let k3 = Pubkey::new_unique();
        let k4 = Pubkey::new_unique();
        let groups = vec![
            (k1, "Raydium-AMMv4", vec![k1, k2, k3]),
            (k4, "Raydium-AMMv4", vec![k4, k2, k3]),
        ];
        // Limit 4: group 1 adds 3 keys (k1,k2,k3), group 2 shares k2,k3 so only adds 1 (k4) => total 4, fits in 1 batch!
        let packed = pack_coherent_pool_groups(groups.clone(), 4);
        assert_eq!(packed.len(), 1);
        assert_eq!(packed[0].0.len(), 4);

        // Limit 3: group 2 would push total to 4 > 3 => splits into 2 batches.
        let split = pack_coherent_pool_groups(groups, 3);
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].0.len(), 3);
        assert_eq!(split[1].0.len(), 3);
    }
}
