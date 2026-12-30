//! One engine cycle: WebSocket clock and accounts, blockhash fetch, key
//! discovery, account derivation, and one `run_once` per configured loop.

use arb_errors::{ArbError, ArbResult, ProviderError, StateError};
use arb_executor::metrics::Metrics;
use arb_executor::{BlockhashContext, BlockhashSource, RunOnceResult};
use arb_ingestion::{AccountUpdate, DedupTracker, FeedEvent};
use arb_pool_filter::hot_gate::evaluate_hot_route;
use arb_pool_filter::static_gate::{evaluate_static, parse_mint_meta};
use arb_pool_filter::types::PPM_ONE;
use arb_pool_filter::{
    CurveKind, FilterConfig, KaminoReserveAllowlistEntry, KaminoReserveMeta, LegView,
    MarketSnapshot, PoolLifecycle, PoolMeta, RejectReason, RouteView,
};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, PoolMechanism};
use arb_provider::AccountFetcher;
use arb_state::AccountStore;
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::graph::{MultiHopRoute, RouteGraph, RouteHop, MAX_ROUTE_HOPS};
use arb_strategy::{ArbLoop, LegDirection};
use arb_tx::{
    assumed_token_account_space, create_associated_token_account,
    create_associated_token_account_idempotent, rent_exempt_lamports, AtaKey, FlashArbAccounts,
    MultiHopFlashArbAccounts, TemporaryTokenAccount,
};
use arb_types::{ClockContext, OpportunityStage, SnapshotRejection, SnapshotView, SwapForY};
use solana_pubkey::Pubkey;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::bot::Bot;
use crate::pool_bundle::{loop_discovery_fingerprint, pool_bundle_cache_key};
use crate::route_identity::RouteIdentity;
use crate::telegram_format::short_key;
use crate::transports::derive_ata;
use crate::universe::InventoryPool;
use crate::util::{
    is_fatal_state_error, is_incoherent_snapshot_error, is_routine_rejection, log_cycle_report,
};

const MAX_MULTI_HOP_ROUTES_PER_LOOP: usize = 8;
const MAX_MULTI_HOP_CANDIDATES: usize = 2_048;
const MAX_MULTI_HOP_SCAN_PER_CYCLE: usize = 128;

/// Per-cycle multi-hop route scan budget: `MULTI_HOP_SCAN_PER_CYCLE` env
/// override (clamped 1..=4096, parsed once), defaulting to the historical
/// rotating-cursor budget of 128. Routes beyond the budget are deferred
/// to later cycles via the cursor, never dropped.
fn multi_hop_scan_per_cycle() -> usize {
    static SCAN_PER_CYCLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SCAN_PER_CYCLE.get_or_init(|| {
        std::env::var("MULTI_HOP_SCAN_PER_CYCLE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|v| v.clamp(1, 4096))
            .unwrap_or(MAX_MULTI_HOP_SCAN_PER_CYCLE)
    })
}
const MAX_MULTI_HOP_READY_PER_CYCLE: usize = 24;
const MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE: usize = 128;
const MAX_MULTI_HOP_DEPENDENCY_ROUNDS: usize = 8;
const MAX_MULTI_HOP_HTTP_HYDRATE_KEYS_PER_CYCLE: usize = 100;
const MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES: u64 = 32;
const DEFAULT_FEED_COALESCER_MAX_KEYS: usize = 4_096;
const DEFAULT_FEED_COALESCER_MAX_BARRIERS: usize = 64;
const MAX_RELIEF_DRAIN_BATCHES: usize = 128;
const MULTI_HOP_FULL_SWEEP_INTERVAL: u64 = 16;
type ExpectedWalletTokenAccount = (Pubkey, Pubkey, Pubkey);
type LoopAccountBuild = (FlashArbAccounts, Vec<ExpectedWalletTokenAccount>);

/// Bounded per-pubkey feed event coalescer used by [`Bot::relieve_feed_pressure`]
/// so live pool/vault updates drained mid-cycle are never silently dropped while
/// `Disconnected`/`Connected` barriers remain ordered.
#[derive(Debug, Clone)]
enum CoalescedSegment {
    Updates(HashMap<Pubkey, AccountUpdate>),
    Disconnected { provider: String, reason: String },
    Connected { provider: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CoalescerOverflow;

#[derive(Debug, Clone)]
pub(crate) struct BoundedFeedCoalescer {
    max_keys: usize,
    max_barriers: usize,
    segments: VecDeque<CoalescedSegment>,
    buffered_keys: usize,
    barrier_count: usize,
    overflowed: bool,
}

impl BoundedFeedCoalescer {
    pub(crate) fn new(max_keys: usize) -> Self {
        Self {
            max_keys: max_keys.max(1),
            max_barriers: DEFAULT_FEED_COALESCER_MAX_BARRIERS,
            segments: VecDeque::new(),
            buffered_keys: 0,
            barrier_count: 0,
            overflowed: false,
        }
    }

    pub(crate) fn with_default_capacity() -> Self {
        Self::new(DEFAULT_FEED_COALESCER_MAX_KEYS)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.segments.is_empty() && !self.overflowed
    }

    #[cfg(test)]
    pub(crate) fn buffered_key_count(&self) -> usize {
        self.buffered_keys
    }

    pub(crate) fn clear(&mut self) {
        self.segments.clear();
        self.buffered_keys = 0;
        self.barrier_count = 0;
        self.overflowed = false;
    }

    fn push_account_update(&mut self, update: AccountUpdate) -> Result<(), CoalescerOverflow> {
        if self.overflowed {
            return Err(CoalescerOverflow);
        }
        if !matches!(self.segments.back(), Some(CoalescedSegment::Updates(_))) {
            self.segments
                .push_back(CoalescedSegment::Updates(HashMap::new()));
        }
        let Some(CoalescedSegment::Updates(map)) = self.segments.back_mut() else {
            return Ok(());
        };
        if let Some(existing) = map.get_mut(&update.pubkey) {
            if (update.slot, update.write_version) >= (existing.slot, existing.write_version) {
                *existing = update;
            }
            return Ok(());
        }
        if self.buffered_keys >= self.max_keys {
            self.overflowed = true;
            self.segments.clear();
            self.buffered_keys = 0;
            self.barrier_count = 0;
            return Err(CoalescerOverflow);
        }
        map.insert(update.pubkey, update);
        self.buffered_keys = self.buffered_keys.saturating_add(1);
        Ok(())
    }

    pub(crate) fn push_event(&mut self, event: FeedEvent) -> Result<(), CoalescerOverflow> {
        if self.overflowed {
            return Err(CoalescerOverflow);
        }
        match event {
            FeedEvent::Account(update) => self.push_account_update(update),
            FeedEvent::AccountBatch(batch) => {
                for update in batch {
                    self.push_account_update(update)?;
                }
                Ok(())
            }
            FeedEvent::Disconnected { provider, reason } => {
                // Pre-disconnect updates cannot be trusted across a session gap;
                // drop prior buffered segments while keeping the barrier order.
                self.segments.clear();
                self.buffered_keys = 0;
                self.barrier_count = 1;
                self.segments
                    .push_back(CoalescedSegment::Disconnected { provider, reason });
                Ok(())
            }
            FeedEvent::Connected { provider } => {
                if self.barrier_count >= self.max_barriers {
                    self.overflowed = true;
                    self.segments.clear();
                    self.buffered_keys = 0;
                    self.barrier_count = 0;
                    return Err(CoalescerOverflow);
                }
                self.barrier_count = self.barrier_count.saturating_add(1);
                self.segments
                    .push_back(CoalescedSegment::Connected { provider });
                Ok(())
            }
            FeedEvent::Slot { .. } | FeedEvent::ProgramLogs { .. } => Ok(()),
        }
    }

    fn take_segments(&mut self) -> (VecDeque<CoalescedSegment>, bool) {
        let overflowed = self.overflowed;
        let segments = std::mem::take(&mut self.segments);
        self.buffered_keys = 0;
        self.barrier_count = 0;
        self.overflowed = false;
        (segments, overflowed)
    }
}

fn feed_coalescer_registry() -> &'static Mutex<HashMap<usize, BoundedFeedCoalescer>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, BoundedFeedCoalescer>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

type RouteDepsMap = HashMap<RouteIdentity, HashSet<Pubkey>>;

fn multi_hop_route_deps_registry() -> &'static Mutex<HashMap<usize, RouteDepsMap>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, RouteDepsMap>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn drain_feed_into_coalescer<F>(
    mut next_events: F,
    coalescer: &mut BoundedFeedCoalescer,
    store: &AccountStore,
    max_events_per_tick: usize,
) where
    F: FnMut(Duration, usize) -> ArbResult<Vec<FeedEvent>>,
{
    let batch_size = max_events_per_tick.max(1);
    for batch_idx in 0..MAX_RELIEF_DRAIN_BATCHES {
        match next_events(Duration::ZERO, batch_size) {
            Ok(events) if events.is_empty() => break,
            Ok(events) => {
                for event in events {
                    if coalescer.push_event(event).is_err() {
                        store.mark_uncertain_external(
                            "feed pressure coalescer capacity exceeded during cycle",
                        );
                        coalescer.clear();
                        return;
                    }
                }
                if batch_idx + 1 == MAX_RELIEF_DRAIN_BATCHES {
                    store.mark_uncertain_external(
                        "feed pressure drain batch budget exceeded during cycle",
                    );
                    coalescer.clear();
                    return;
                }
            }
            Err(err) => {
                debug!(error = %err, "feed pressure drain stopped");
                break;
            }
        }
    }
}

fn replay_coalesced_events_into_store<F>(
    coalescer: &mut BoundedFeedCoalescer,
    store: &AccountStore,
    dedup: &mut DedupTracker,
    dirty_keys: &mut HashSet<Pubkey>,
    all_loops_dirty: &mut bool,
    mut on_applied: F,
) where
    F: FnMut(Pubkey, Pubkey, &[u8]),
{
    let (segments, overflowed) = coalescer.take_segments();
    if overflowed {
        store.mark_uncertain_external("feed pressure coalescer capacity exceeded");
        *all_loops_dirty = true;
        return;
    }
    if segments.is_empty() {
        return;
    }
    for segment in segments {
        match segment {
            CoalescedSegment::Disconnected { provider, reason } => {
                store.mark_uncertain_external(format!(
                    "WebSocket disconnected from {provider} during cycle: {reason}"
                ));
                *all_loops_dirty = true;
                return;
            }
            CoalescedSegment::Connected { provider } => {
                debug!(
                    provider = %provider,
                    "replayed WebSocket Connected barrier from feed coalescer"
                );
                *all_loops_dirty = true;
            }
            CoalescedSegment::Updates(updates) => {
                let mut sorted: Vec<AccountUpdate> = updates.into_values().collect();
                sorted.sort_unstable_by_key(|u| (u.slot, u.write_version, u.pubkey));
                for update in sorted {
                    if !dedup.accept_identical(&update) {
                        continue;
                    }
                    let pubkey = update.pubkey;
                    let slot = update.slot;
                    let owner = update.owner;
                    let data = Arc::clone(&update.data);
                    let prev_slot = store.get(&pubkey).map(|existing| existing.slot.0);
                    if let Err(err) = store.apply(update) {
                        if is_fatal_state_error(&err) {
                            store.mark_uncertain_external(format!(
                                "coalesced feed replay state failure: {err}"
                            ));
                            *all_loops_dirty = true;
                            return;
                        }
                        debug!(pubkey = %pubkey, error = %err, "coalesced account update rejected on replay");
                        continue;
                    }
                    on_applied(pubkey, owner, &data);
                    if prev_slot.is_none_or(|s| slot >= s) {
                        dirty_keys.insert(pubkey);
                    }
                }
            }
        }
    }
}

/// WS-update → route invalidation (incremental evaluation): map the keys
/// changed by applied WebSocket payloads to exactly the loop indices that
/// depend on them via `loop_account_index`. The Clock sysvar is skipped
/// (it changes every slot and would dirty every loop); unknown keys affect
/// nothing. Unaffected loops are not re-evaluated this cycle.
#[tracing::instrument(skip_all)]
pub(crate) fn affected_loop_indices(
    dirty_keys: &HashSet<Pubkey>,
    loop_account_index: &std::collections::HashMap<Pubkey, Vec<usize>>,
) -> std::collections::HashSet<usize> {
    let mut affected = std::collections::HashSet::new();
    for key in dirty_keys {
        if *key == solana_sdk::sysvar::clock::ID {
            continue;
        }
        if let Some(indices) = loop_account_index.get(key) {
            affected.extend(indices.iter().copied());
        }
    }
    affected
}

fn bounded_multi_hop_http_batch(
    required: &std::collections::BTreeSet<Pubkey>,
    optional: &std::collections::BTreeSet<Pubkey>,
    attempted: &HashSet<Pubkey>,
    limit: usize,
) -> Vec<Pubkey> {
    let mut batch = Vec::with_capacity(limit);
    let mut selected = HashSet::with_capacity(limit);
    for key in required.iter().chain(optional.iter()) {
        if batch.len() >= limit {
            break;
        }
        if !attempted.contains(key) && selected.insert(*key) {
            batch.push(*key);
        }
    }
    batch
}

fn mechanism_from_inventory_dex(dex: &str) -> PoolMechanism {
    match dex {
        "Meteora-DLMM" => PoolMechanism::SingleBinLadder,
        "Raydium-CLMM" | "DLMM-Pro" => PoolMechanism::ConcentratedTick,
        "DAMM-V2" => PoolMechanism::ConcentratedRange,
        "Raydium-CPMM" | "Raydium-AMMv4" | "Raydium-Stable" | "DAMM-V1" | "Pump" => {
            PoolMechanism::ConstantProduct
        }
        _ => PoolMechanism::Unknown,
    }
}

#[cfg(test)]
fn route_graph_from_inventory(pools: &[InventoryPool]) -> RouteGraph {
    let mut graph = RouteGraph::new();
    for pool in pools {
        graph.add_bidirectional_pool(
            pool.key,
            pool.mint_x,
            pool.mint_y,
            mechanism_from_inventory_dex(&pool.dex),
            None,
            None,
        );
    }
    graph
}

fn route_graph_from_inventory_with_view(
    pools: &[InventoryPool],
    dex: &dyn DexAdapter,
    view: &SnapshotView,
) -> RouteGraph {
    let mut graph = RouteGraph::new();
    for pool in pools {
        let (mechanism, rate_xy, rate_yx) = if view.get(&pool.key).is_some() {
            let detected = dex.mechanism(&pool.key, view);
            let mechanism = if detected == PoolMechanism::Unknown {
                mechanism_from_inventory_dex(&pool.dex)
            } else {
                detected
            };
            let rate_xy = dex
                .depth_profile(&pool.key, view, SwapForY::X_TO_Y)
                .and_then(|d| d.rate());
            let rate_yx = dex
                .depth_profile(&pool.key, view, SwapForY::Y_TO_X)
                .and_then(|d| d.rate());
            (mechanism, rate_xy, rate_yx)
        } else {
            (mechanism_from_inventory_dex(&pool.dex), None, None)
        };
        graph.add_bidirectional_pool(
            pool.key,
            pool.mint_x,
            pool.mint_y,
            mechanism,
            rate_xy,
            rate_yx,
        );
    }
    graph
}

fn filter_multi_hop_routes_by_dirty_keys(
    routes: &[MultiHopRoute],
    dirty_keys: &HashSet<Pubkey>,
    route_deps: &HashMap<RouteIdentity, HashSet<Pubkey>>,
) -> Vec<MultiHopRoute> {
    let effective_dirty: HashSet<Pubkey> = dirty_keys
        .iter()
        .copied()
        .filter(|key| *key != solana_sdk::sysvar::clock::ID)
        .collect();
    if effective_dirty.is_empty() {
        return Vec::new();
    }
    routes
        .iter()
        .filter(|route| {
            let identity = RouteIdentity::from_route(route);
            if let Some(deps) = route_deps.get(&identity) {
                if deps.iter().any(|key| effective_dirty.contains(key)) {
                    return true;
                }
            }
            effective_dirty.contains(&route.flash_reserve)
                || effective_dirty.contains(&route.loan_mint)
                || route.hops.iter().any(|hop| {
                    effective_dirty.contains(&hop.pool)
                        || effective_dirty.contains(&hop.direction.input_mint)
                        || effective_dirty.contains(&hop.direction.output_mint)
                })
        })
        .cloned()
        .collect()
}

fn cached_ata_snapshot(
    ata: Pubkey,
    wallet: Pubkey,
    mint: Pubkey,
    token_program: Pubkey,
    balance_raw: u64,
    state: u8,
) -> arb_types::AccountSnapshot {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(wallet.as_ref());
    data[64..72].copy_from_slice(&balance_raw.to_le_bytes());
    data[108] = state;
    let _ = rent_exempt_lamports(assumed_token_account_space(&token_program));
    arb_types::AccountSnapshot {
        pubkey: ata,
        owner: token_program,
        data: Arc::from(data.into_boxed_slice()),
        slot: arb_types::Slot(0),
        write_version: arb_types::WriteVersion(0),
        provider: arb_types::ProviderId::new("ata-inventory-cache"),
        received_at_ns: arb_types::UnixTimestampNs(0),
    }
}

fn resolve_wallet_token_accounts_with_cache(
    wallet: &Pubkey,
    expected_sets: &[&[ExpectedWalletTokenAccount]],
    store: &AccountStore,
    ata_inventory: &crate::ata_inventory::AtaInventoryManager,
    fetcher: &dyn AccountFetcher,
) -> ArbResult<HashMap<Pubkey, arb_types::AccountSnapshot>> {
    let store_uncertain = store.is_uncertain();
    let inventory = if store_uncertain {
        None
    } else {
        Some(ata_inventory.snapshot())
    };
    let mut by_key: HashMap<Pubkey, arb_types::AccountSnapshot> = HashMap::new();
    let mut to_fetch_keys: Vec<Pubkey> = Vec::new();
    let mut to_fetch_seen: HashSet<Pubkey> = HashSet::new();
    let mut fetched_expected: Vec<ExpectedWalletTokenAccount> = Vec::new();

    for expected in expected_sets {
        for &(ata, mint, token_program) in *expected {
            if by_key.contains_key(&ata) || to_fetch_seen.contains(&ata) {
                continue;
            }
            if !store_uncertain {
                if let Some(snapshot) = store.get(&ata) {
                    by_key.insert(ata, snapshot);
                    continue;
                }
                if let Some(inv) = inventory.as_ref() {
                    let key = AtaKey::new(*wallet, mint, token_program);
                    if let Some(entry) = inv.get(&key) {
                        if !entry.exists {
                            continue;
                        }
                        if entry.address == ata && entry.state == Some(1) {
                            by_key.insert(
                                ata,
                                cached_ata_snapshot(
                                    ata,
                                    *wallet,
                                    mint,
                                    token_program,
                                    entry.balance_raw.unwrap_or(0),
                                    1,
                                ),
                            );
                            continue;
                        }
                    }
                }
            }
            if to_fetch_seen.insert(ata) {
                to_fetch_keys.push(ata);
                fetched_expected.push((ata, mint, token_program));
            }
        }
    }

    if !to_fetch_keys.is_empty() {
        to_fetch_keys.sort_unstable();
        let snapshots = fetcher.fetch_accounts(&to_fetch_keys)?;
        let mut fetched_by_key = HashMap::with_capacity(snapshots.len());
        for snapshot in snapshots {
            fetched_by_key.insert(snapshot.pubkey, snapshot.clone());
            by_key.insert(snapshot.pubkey, snapshot);
        }
        ata_inventory.observe_snapshots(&fetched_expected, &fetched_by_key);
    }

    Ok(by_key)
}

fn curve_kind_from_mechanism(mechanism: PoolMechanism) -> CurveKind {
    match mechanism {
        PoolMechanism::ConstantProduct | PoolMechanism::Unknown => CurveKind::ConstantProduct,
        PoolMechanism::ConcentratedTick => CurveKind::Clmm,
        PoolMechanism::ConcentratedRange => CurveKind::DammV2,
        PoolMechanism::SingleBinLadder => CurveKind::Dlmm,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_bot_route_gates(
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    hops: &[RouteHop],
    kamino_accounts: &[Pubkey],
    signer: Pubkey,
    dex: &dyn DexAdapter,
    flash: &dyn FlashLoanSource,
    view: &SnapshotView,
    cfg: &FilterConfig,
    feed_healthy: bool,
    store_uncertain: bool,
    enforce_strict_missing: bool,
) -> Result<(), RejectReason> {
    if hops.is_empty() || hops.len() > cfg.max_hops {
        return Err(RejectReason::InvalidRoute);
    }
    if view.get(&flash_reserve).is_none() {
        return if enforce_strict_missing {
            Err(RejectReason::NoKaminoReserve)
        } else {
            Ok(())
        };
    }
    let Some((fee_num, fee_den)) = flash.flash_fee_fraction(&flash_reserve, view) else {
        return if enforce_strict_missing {
            Err(RejectReason::KaminoReserveInactive)
        } else {
            Ok(())
        };
    };
    if fee_den == 0 {
        return Err(RejectReason::KaminoFeeInvalid);
    }
    let fee_ppm = arb_math::mul_div_ceil(
        u128::from(fee_num),
        u128::from(PPM_ONE),
        u128::from(fee_den),
    )
    .map_err(|_| RejectReason::KaminoFeeInvalid)?;
    let flash_fee_ppm = u32::try_from(fee_ppm).map_err(|_| RejectReason::KaminoFeeInvalid)?;
    let available_amount = flash
        .flash_loan_max_amount(&flash_reserve, view)
        .unwrap_or(0);
    let kamino = KaminoReserveMeta {
        reserve: flash_reserve,
        mint: loan_mint,
        is_active: true,
        flash_enabled: true,
        flash_fee_ppm,
        available_amount,
    };

    let mut profiles = Vec::with_capacity(hops.len());
    for hop in hops {
        let Some(_) = view.get(&hop.pool) else {
            return if enforce_strict_missing {
                Err(RejectReason::PoolNotActive)
            } else {
                Ok(())
            };
        };
        let pair = dex
            .pool_mints(&hop.pool, view)
            .map_err(|_| RejectReason::PoolNotActive)?;
        let (Some(snap_x), Some(snap_y)) = (view.get(&pair.x), view.get(&pair.y)) else {
            return if enforce_strict_missing {
                Err(RejectReason::MintUninitialized)
            } else {
                Ok(())
            };
        };
        let meta_x = parse_mint_meta(
            pair.x,
            &snap_x.owner,
            &snap_x.data,
            view.clock.epoch,
            cfg.reject_unknown_extensions,
        )?;
        let meta_y = parse_mint_meta(
            pair.y,
            &snap_y.owner,
            &snap_y.data,
            view.clock.epoch,
            cfg.reject_unknown_extensions,
        )?;
        let curve = curve_kind_from_mechanism(dex.mechanism(&hop.pool, view));
        let pool_meta = PoolMeta {
            pubkey: hop.pool,
            mint_x: pair.x,
            mint_y: pair.y,
            lifecycle: PoolLifecycle::Active,
            curve,
            venue: None,
            fee_ppm: 0,
            tick_spacing: matches!(curve, CurveKind::Clmm | CurveKind::DlmmPro).then_some(1),
            bin_step: (curve == CurveKind::Dlmm).then_some(1),
        };
        let profile = evaluate_static(&pool_meta, &meta_x, &meta_y, &kamino, cfg)?;
        profiles.push(profile);
    }

    let mut pool_keys: Vec<Pubkey> = Vec::with_capacity(hops.len());
    let mut leg_depths: Vec<(u128, u128, u64)> = Vec::with_capacity(hops.len());
    let mut leg_accounts: Vec<Vec<Pubkey>> = Vec::with_capacity(hops.len());
    for hop in hops {
        if !pool_keys.contains(&hop.pool) {
            pool_keys.push(hop.pool);
        }
        let Some(depth) = dex.depth_profile(&hop.pool, view, hop.direction.swap_for_y) else {
            return Ok(());
        };
        let Some((spot_num, spot_den)) = depth.rate() else {
            return Ok(());
        };
        let effective_depth_in = u64::try_from(depth.absorbable_input).unwrap_or(u64::MAX);
        let accounts = dex
            .discover_account_keys(&hop.pool, view, hop.direction.swap_for_y)
            .map(|d| d.required)
            .unwrap_or_else(|_| vec![hop.pool]);
        leg_depths.push((spot_num, spot_den, effective_depth_in));
        leg_accounts.push(accounts);
    }

    let snapshot = MarketSnapshot::new(&pool_keys).ok_or(RejectReason::InvalidRoute)?;
    snapshot.on_slot(view.clock.slot.0);
    for (idx, pool_key) in pool_keys.iter().enumerate() {
        let slot = view
            .get(pool_key)
            .map(|snap| snap.slot.0)
            .unwrap_or(view.clock.slot.0);
        snapshot.on_account_update_at(idx, slot, None);
    }
    if !feed_healthy || store_uncertain {
        snapshot.on_disconnect();
    }

    let mut legs: Vec<LegView<'_>> = Vec::with_capacity(hops.len());
    for ((profile, hop), (accounts, (spot_num, spot_den, effective_depth_in))) in profiles
        .iter()
        .zip(hops.iter())
        .zip(leg_accounts.iter().zip(leg_depths.iter().copied()))
    {
        let slot_index = pool_keys
            .iter()
            .position(|key| *key == hop.pool)
            .ok_or(RejectReason::LegNotRegistered)?;
        legs.push(LegView {
            profile,
            input_mint: hop.direction.input_mint,
            output_mint: hop.direction.output_mint,
            slot_index,
            spot_num,
            spot_den,
            effective_depth_in,
            vault_out: 0,
            cu_cost: 50_000,
            ix_data_len: 16,
            accounts: accounts.as_slice(),
        });
    }

    let route = RouteView {
        borrow_mint: loan_mint,
        kamino: &kamino,
        legs: &legs,
        kamino_accounts,
        signer,
    };
    let _ = evaluate_hot_route(&route, &snapshot, cfg, |_, amount_in| {
        let mut current = amount_in;
        for hop in hops {
            let quote = dex
                .quote_exact_in(&hop.pool, view, current, hop.direction.swap_for_y)
                .ok()?;
            current = quote.amount_out;
        }
        Some(current)
    })?;
    Ok(())
}

#[cfg(test)]
fn advance_route_cursor(start: usize, scanned_routes: usize, route_count: usize) -> usize {
    if route_count == 0 {
        0
    } else {
        start.saturating_add(scanned_routes) % route_count
    }
}

fn expired_multi_hop_subscription_candidates(
    protected: &std::collections::HashSet<Pubkey>,
    active: &std::collections::HashSet<Pubkey>,
    subscribed: &std::collections::HashSet<Pubkey>,
    last_used_cycle: &std::collections::HashMap<Pubkey, u64>,
    current_cycle: u64,
    lease_cycles: u64,
) -> Vec<(u64, Pubkey)> {
    let mut candidates: Vec<(u64, Pubkey)> = last_used_cycle
        .iter()
        .filter_map(|(key, last_used)| {
            (!protected.contains(key)
                && !active.contains(key)
                && subscribed.contains(key)
                && current_cycle.saturating_sub(*last_used) >= lease_cycles)
                .then_some((*last_used, *key))
        })
        .collect();
    candidates.sort_unstable();
    candidates
}

fn outcome_execution_details(
    outcome: &arb_executor::ExecutionOutcome,
) -> (
    Option<String>,
    Option<String>,
    Option<u64>,
    Option<String>,
    String,
) {
    match outcome {
        arb_executor::ExecutionOutcome::Submitted {
            signature,
            units_consumed,
        } => (
            Some(signature.clone()),
            None,
            Some(*units_consumed),
            None,
            "Submitted".to_string(),
        ),
        arb_executor::ExecutionOutcome::BundleSubmitted {
            bundle_id,
            signature,
            units_consumed,
        } => (
            Some(signature.clone()),
            Some(bundle_id.clone()),
            Some(*units_consumed),
            None,
            "BundleSubmitted".to_string(),
        ),
        arb_executor::ExecutionOutcome::SimulatedOnly {
            units_consumed,
            reason,
        } => (
            None,
            None,
            Some(*units_consumed),
            Some(reason.clone()),
            "SimulatedOnly".to_string(),
        ),
    }
}

fn saturating_i128_to_i64(value: i128) -> i64 {
    i64::try_from(value).unwrap_or(if value < 0 { i64::MIN } else { i64::MAX })
}

fn compute_loop_prices(
    rate_a: Option<(u128, u128)>,
    rate_b: Option<(u128, u128)>,
    loan_decimals: Option<u8>,
    other_decimals: Option<u8>,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let (Some((na, da)), Some((nb, db))) = (rate_a, rate_b) else {
        return (None, None, None);
    };
    if na == 0 || da == 0 || nb == 0 || db == 0 {
        return (None, None, None);
    }
    let ra = (na as f64) / (da as f64);
    let rb = (nb as f64) / (db as f64);
    let inv_rb = (db as f64) / (nb as f64);
    let spread = ((ra * rb) - 1.0) * 10_000.0;
    if !ra.is_finite() || !inv_rb.is_finite() || !spread.is_finite() {
        return (None, None, None);
    }
    let scale = match (loan_decimals, other_decimals) {
        (Some(ld), Some(od)) => 10f64.powi(i32::from(ld) - i32::from(od)),
        _ => 1.0,
    };
    let price_a = ra * scale;
    let price_b = inv_rb * scale;
    if !scale.is_finite() || !price_a.is_finite() || !price_b.is_finite() {
        return (None, None, None);
    }
    (Some(price_a), Some(price_b), Some(spread))
}

#[derive(Debug, Clone, Default)]
struct LiveLoopMarketContext {
    other_mint: Option<String>,
    loan_decimals: Option<u8>,
    other_decimals: Option<u8>,
    pool_a_price: Option<f64>,
    pool_b_price: Option<f64>,
    price_unit: Option<String>,
    spread_bps: Option<f64>,
}

fn known_mint_decimals_fallback(mint: &Pubkey) -> Option<u8> {
    match mint.to_string().as_str() {
        "So11111111111111111111111111111111111111112" => Some(9),
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        | "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB" => Some(6),
        _ => None,
    }
}

/// Validate existing SPL/Token-2022 accounts and build ATA setup instructions.
/// Persistent loan ATAs use idempotent creation; missing classic SPL intermediate
/// ATAs use strict Create because they are closed after repayment. Invalid accounts
/// are rejected before quoting.
fn validate_wallet_token_account(
    snapshot: &arb_types::AccountSnapshot,
    wallet: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> ArbResult<()> {
    if snapshot.owner != *token_program {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} has token-program owner {}, expected {}",
            snapshot.pubkey, snapshot.owner, token_program
        )));
    }
    let data = snapshot.data.as_ref();
    if data.len() < 165 {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} is truncated: {} bytes",
            snapshot.pubkey,
            data.len()
        )));
    }
    let actual_mint = Pubkey::new_from_array(
        data[0..32]
            .try_into()
            .map_err(|_| ArbError::Protocol("invalid token-account mint bytes".into()))?,
    );
    let actual_authority = Pubkey::new_from_array(
        data[32..64]
            .try_into()
            .map_err(|_| ArbError::Protocol("invalid token-account authority bytes".into()))?,
    );
    if actual_mint != *mint || actual_authority != *wallet {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} identity mismatch: mint {} (expected {}), authority {} (expected {})",
            snapshot.pubkey, actual_mint, mint, actual_authority, wallet
        )));
    }
    if data[108] != 1 {
        return Err(ArbError::Protocol(format!(
            "wallet token account {} is not initialized and unfrozen (state={})",
            snapshot.pubkey, data[108]
        )));
    }
    Ok(())
}

fn validate_wallet_token_account_set(
    wallet: &Pubkey,
    expected: &[(Pubkey, Pubkey, Pubkey)],
    by_key: &std::collections::HashMap<Pubkey, arb_types::AccountSnapshot>,
) -> ArbResult<(
    Vec<solana_sdk::instruction::Instruction>,
    Vec<TemporaryTokenAccount>,
)> {
    let mut setup = Vec::new();
    let mut setup_keys = std::collections::HashSet::new();
    let mut temporary = Vec::new();
    let loan_ata = expected.first().map(|(ata, _, _)| *ata);
    for (ata, mint, token_program) in expected {
        let derived = derive_ata(wallet, mint, token_program);
        if derived != *ata {
            return Err(ArbError::Protocol(format!(
                "derived ATA mismatch for mint {mint}: expected {derived}, got {ata}"
            )));
        }
        const TOKEN_2022_PROGRAM_ID: Pubkey =
            Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
        if *token_program != spl_token::ID && *token_program != TOKEN_2022_PROGRAM_ID {
            return Err(ArbError::Protocol(format!(
                "mint {mint} uses unsupported token program {token_program}; refusing ATA creation"
            )));
        }
        match by_key.get(ata) {
            Some(snapshot) => validate_wallet_token_account(snapshot, wallet, mint, token_program)?,
            None if setup_keys.insert(*ata) => {
                let is_temporary_classic_ata =
                    Some(*ata) != loan_ata && *token_program == spl_token::ID;
                let create_instruction = if is_temporary_classic_ata {
                    // Non-idempotent Create fails if another transaction wins
                    // the preflight race, preventing us from closing its ATA.
                    create_associated_token_account(wallet, wallet, mint, token_program)
                } else {
                    create_associated_token_account_idempotent(wallet, wallet, mint, token_program)
                };
                setup.push(create_instruction);
                // Never close the loan ATA; the final balance can include
                // arbitrage profit. Only classic SPL intermediate accounts
                // created by this strict Create instruction are eligible.
                if is_temporary_classic_ata {
                    temporary.push(TemporaryTokenAccount {
                        address: *ata,
                        token_program: *token_program,
                    });
                }
            }
            None => {}
        }
    }
    Ok((setup, temporary))
}

impl Bot {
    fn mint_decimals_with_fallback(
        &self,
        loop_def: &ArbLoop,
        view: &arb_types::SnapshotView,
        mint: &Pubkey,
    ) -> Option<u8> {
        self.engine
            .dex
            .mint_identity(&loop_def.pool_a, view, mint)
            .ok()
            .or_else(|| {
                self.engine
                    .dex
                    .mint_identity(&loop_def.pool_b, view, mint)
                    .ok()
            })
            .map(|id| id.decimals)
            .or_else(|| known_mint_decimals_fallback(mint))
    }

    /// Reads cheap depth/rate context for display & Telegram rejection alerts
    /// without running extra `quote_exact_in` simulations on the hot path.
    fn live_loop_market_context(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
    ) -> LiveLoopMarketContext {
        let Ok(view) = self.engine.build_view(loop_def, clock) else {
            return LiveLoopMarketContext::default();
        };
        let (Ok(pair_a), Ok(pair_b)) = (
            self.engine.dex.pool_mints(&loop_def.pool_a, &view),
            self.engine.dex.pool_mints(&loop_def.pool_b, &view),
        ) else {
            return LiveLoopMarketContext::default();
        };
        let Some(other_mint_pk) = pair_a.other(&loop_def.loan_mint) else {
            return LiveLoopMarketContext::default();
        };
        let loan_decimals = self.mint_decimals_with_fallback(loop_def, &view, &loop_def.loan_mint);
        let other_decimals = self.mint_decimals_with_fallback(loop_def, &view, &other_mint_pk);
        let price_unit = Some(format!(
            "{}/{}",
            crate::telegram_format::mint_label(&other_mint_pk.to_string()),
            crate::telegram_format::mint_label(&loop_def.loan_mint.to_string()),
        ));

        if pair_b.other(&loop_def.loan_mint) != Some(other_mint_pk) {
            return LiveLoopMarketContext {
                other_mint: Some(other_mint_pk.to_string()),
                loan_decimals,
                other_decimals,
                price_unit,
                ..LiveLoopMarketContext::default()
            };
        }

        let swap_for_y_a = arb_types::SwapForY(pair_a.x == loop_def.loan_mint);
        let swap_for_y_b = arb_types::SwapForY(pair_b.y == loop_def.loan_mint);
        let depth_a = self
            .engine
            .dex
            .depth_profile(&loop_def.pool_a, &view, swap_for_y_a);
        let depth_b = self
            .engine
            .dex
            .depth_profile(&loop_def.pool_b, &view, swap_for_y_b);
        let (pool_a_price, pool_b_price, spread_bps) = compute_loop_prices(
            depth_a.and_then(|d| d.rate()),
            depth_b.and_then(|d| d.rate()),
            loan_decimals,
            other_decimals,
        );

        LiveLoopMarketContext {
            other_mint: Some(other_mint_pk.to_string()),
            loan_decimals,
            other_decimals,
            pool_a_price,
            pool_b_price,
            price_unit,
            spread_bps,
        }
    }

    /// Refreshes cached `/prices` dashboard snapshots at most once per advancing slot.
    fn refresh_live_prices(&mut self, loops: &[ArbLoop], clock: ClockContext) {
        if self.last_live_prices_slot == Some(clock.slot.0) {
            return;
        }
        let mut updated = Vec::with_capacity(loops.len().min(12));
        for loop_def in loops.iter().take(12) {
            let ctx = self.live_loop_market_context(loop_def, clock);
            if let (Some(pa), Some(pb), Some(spread)) =
                (ctx.pool_a_price, ctx.pool_b_price, ctx.spread_bps)
            {
                let loan_label =
                    crate::telegram_format::mint_label(&loop_def.loan_mint.to_string());
                let other_label = ctx
                    .other_mint
                    .as_deref()
                    .map(crate::telegram_format::mint_label)
                    .unwrap_or_else(|| "TOKEN".to_string());
                updated.push(crate::telegram_format::LiveLoopPrice {
                    dex_a: self.pool_dex_name(&loop_def.pool_a),
                    dex_b: self.pool_dex_name(&loop_def.pool_b),
                    pool_a: loop_def.pool_a.to_string(),
                    pool_b: loop_def.pool_b.to_string(),
                    pair_label: format!("{loan_label}/{other_label}"),
                    price_unit: ctx
                        .price_unit
                        .unwrap_or_else(|| format!("{other_label}/{loan_label}")),
                    price_a: pa,
                    price_b: pb,
                    spread_bps: spread,
                    slot: clock.slot.0,
                });
            }
        }
        if !updated.is_empty() {
            self.last_live_prices_slot = Some(clock.slot.0);
            if let Ok(mut guard) = self.live_prices.lock() {
                *guard = updated;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_cycle_error_alert(
        &self,
        route_kind: &str,
        dex_a: String,
        dex_b: String,
        pool_a: String,
        pool_b: String,
        loan_mint: String,
        market: LiveLoopMarketContext,
        stage: &str,
        quote_slot: u64,
        failure_reason: String,
    ) {
        if let Ok(mut tg) = self.telegram.lock() {
            tg.record(crate::telegram::OpportunitySummary {
                route_kind: route_kind.to_string(),
                dex_a,
                dex_b,
                pool_a,
                pool_b,
                hops_summary: None,
                hop_quote_summary: None,
                loan_mint,
                other_mint: market.other_mint,
                loan_decimals: market.loan_decimals,
                other_decimals: market.other_decimals,
                pool_a_price: market.pool_a_price,
                pool_b_price: market.pool_b_price,
                price_unit: market.price_unit,
                spread_bps: market.spread_bps,
                probe_amount_in: None,
                probe_swap1_out: None,
                probe_swap2_out: None,
                borrow_amount: 0,
                flash_fee: None,
                total_repayment_raw: None,
                swap1_output: None,
                swap1_fee: None,
                swap2_output: None,
                swap2_fee: None,
                gross_profit_raw: None,
                net_profit_raw: None,
                min_required_profit_raw: self.risk.min_net_profit_raw,
                network_fee_lamports: 0,
                priority_fee_lamports: 0,
                tip_lamports: 0,
                expected_p_land_bps: None,
                measured_cu_limit: None,
                units_consumed: None,
                quote_slot: Some(quote_slot),
                signature: None,
                bundle_id: None,
                stage: stage.to_string(),
                decision: "error".to_string(),
                outcome: "Rejected".to_string(),
                failure_reason: Some(failure_reason),
            });
        }
    }
}

fn discovery_telegram_summary(
    loop_def: &ArbLoop,
    run: &RunOnceResult,
    dex_a: &str,
    dex_b: &str,
    market: LiveLoopMarketContext,
) -> crate::telegram::OpportunitySummary {
    let breakdown = &run.discovery.breakdown;
    let failure_reason = breakdown
        .rejection_reason
        .clone()
        .or_else(|| {
            if run.discovery.stage == OpportunityStage::MarginalRejected {
                Some(format!("marginal filter: {}", breakdown.decision))
            } else {
                None
            }
        })
        .or_else(|| {
            if run.discovery.prepared.is_none() {
                Some(format!(
                    "no execution: stage={:?} decision={}",
                    run.discovery.stage, breakdown.decision
                ))
            } else {
                None
            }
        });
    crate::telegram::OpportunitySummary {
        route_kind: "2-Leg".to_string(),
        dex_a: dex_a.to_string(),
        dex_b: dex_b.to_string(),
        pool_a: loop_def.pool_a.to_string(),
        pool_b: loop_def.pool_b.to_string(),
        hops_summary: None,
        hop_quote_summary: None,
        loan_mint: loop_def.loan_mint.to_string(),
        other_mint: market.other_mint,
        loan_decimals: market.loan_decimals,
        other_decimals: market.other_decimals,
        pool_a_price: market.pool_a_price,
        pool_b_price: market.pool_b_price,
        price_unit: market.price_unit,
        spread_bps: market.spread_bps,
        probe_amount_in: None,
        probe_swap1_out: None,
        probe_swap2_out: None,
        borrow_amount: breakdown.flash_principal.max(breakdown.input_amount),
        flash_fee: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.flash_fee),
        total_repayment_raw: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then(|| {
            breakdown
                .flash_principal
                .saturating_add(breakdown.flash_fee)
        }),
        swap1_output: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap1_output),
        swap1_fee: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap1_fee),
        swap2_output: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap2_output),
        swap2_fee: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.swap2_fee),
        gross_profit_raw: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.gross_profit_raw),
        net_profit_raw: matches!(
            run.discovery.stage,
            arb_types::OpportunityStage::ProfitCalculated
                | arb_types::OpportunityStage::Profitable
                | arb_types::OpportunityStage::RiskApproved
                | arb_types::OpportunityStage::ExecutionEligible
                | arb_types::OpportunityStage::SimulationValidated
                | arb_types::OpportunityStage::SubmissionAuthorized
        )
        .then_some(breakdown.net_profit_raw),
        min_required_profit_raw: breakdown.min_required_profit_raw,
        network_fee_lamports: breakdown.network_fee_lamports,
        priority_fee_lamports: breakdown.priority_fee_lamports,
        tip_lamports: breakdown.tip_lamports,
        expected_p_land_bps: None,
        measured_cu_limit: None,
        units_consumed: None,
        quote_slot: Some(breakdown.quote_slot),
        signature: None,
        bundle_id: None,
        stage: format!("{:?}", run.discovery.stage),
        decision: breakdown.decision.clone(),
        outcome: format!("{:?}", run.discovery.stage),
        failure_reason,
    }
}

impl Bot {
    /// derivation, blockhash, and one `run_once` per configured loop.
    /// Returns whether any loop errored. Transport failures are soft (counted
    /// by the caller against the failure threshold); state uncertainty and
    /// fork regressions are fatal and propagate as `Err`.
    ///
    /// Pool and clock bytes come from the confirmed WebSocket store. This
    /// function does not read accounts over HTTP.
    pub(crate) fn run_cycle(
        &mut self,
        blockhash_source: &dyn BlockhashSource,
        wallet: &Pubkey,
    ) -> ArbResult<bool> {
        self.replay_coalesced_feed_events();
        let result = self.run_cycle_inner(blockhash_source, wallet);
        self.replay_coalesced_feed_events();
        result
    }

    fn run_cycle_inner(
        &mut self,
        blockhash_source: &dyn BlockhashSource,
        wallet: &Pubkey,
    ) -> ArbResult<bool> {
        if !self.live_submit_budget.allows_execution() {
            info!("live submit budget exhausted; engine cycle skipped");
            return Ok(false);
        }
        if let Some(limit) = self.max_runtime {
            if self.search_started_at.elapsed() >= limit {
                info!(
                    limit_secs = limit.as_secs(),
                    "max runtime reached; engine cycle skipped"
                );
                return Ok(false);
            }
        }
        Metrics::inc(&self.metrics.cycles);
        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed unhealthy before engine cycle");
            return Ok(true);
        }

        // Account state on this path comes from the WebSocket store. The
        // blockhash is still an RPC read because a transaction cannot be
        // sealed from account notifications alone.
        let (clock_result, clock_elapsed, blockhash_result) = std::thread::scope(|scope| {
            let clock_task = scope.spawn(|| {
                let started = Instant::now();
                let result = self.clock_from_store();
                (result, started.elapsed())
            });
            let blockhash_task = scope.spawn(|| {
                let started = Instant::now();
                let blockhash = blockhash_source.latest_blockhash()?;
                let block_height = blockhash_source.block_height()?;
                Ok::<_, ArbError>((blockhash, block_height, started.elapsed()))
            });

            let (clock_result, clock_elapsed) = clock_task.join().unwrap_or_else(|_| {
                (
                    Err(ArbError::Provider(ProviderError::Transport(
                        "clock/account fetch worker panicked".into(),
                    ))),
                    Duration::ZERO,
                )
            });
            let blockhash_result = blockhash_task.join().unwrap_or_else(|_| {
                Err(ArbError::Provider(ProviderError::Transport(
                    "blockhash fetch worker panicked".into(),
                )))
            });
            (clock_result, clock_elapsed, blockhash_result)
        });

        let mut clock = match clock_result {
            Ok(clock) => clock,
            Err(err) => return self.classify_cycle_error(err),
        };
        self.engine.observe_clock(clock);
        Metrics::set(&self.metrics.slot_cadence_us, self.engine.cadence_us());
        Metrics::observe(&self.metrics.rpc_bootstrap_latency, clock_elapsed);
        let (blockhash, block_height, blockhash_elapsed) = match blockhash_result {
            Ok(result) => result,
            Err(err) => return self.classify_cycle_error(err),
        };
        Metrics::observe(&self.metrics.blockhash_latency, blockhash_elapsed);

        self.cycle_sweep_counter = self.cycle_sweep_counter.saturating_add(1);
        let cycle_all_dirty = self.all_loops_dirty;
        let cycle_dirty_keys = self.dirty_keys.clone();
        let full_sweep =
            cycle_all_dirty || self.loops.len() <= 8 || self.cycle_sweep_counter % 16 == 1;
        let dirty_loop_set: Option<std::collections::HashSet<usize>> = if full_sweep {
            None
        } else {
            Some(affected_loop_indices(
                &cycle_dirty_keys,
                &self.loop_account_index,
            ))
        };
        self.all_loops_dirty = false;
        self.dirty_keys.clear();

        let mut cycle_had_error = false;
        let mut best_calculated_profit: Option<(i128, i128, Pubkey)> = None;
        let loops = Arc::clone(&self.loops);
        let mut ready_loops: Vec<(ArbLoop, FlashArbAccounts)> = Vec::with_capacity(loops.len());
        // Parallel to ready_loops; batch-validated once before any route is evaluated.
        let mut ready_receive_accounts: Vec<Vec<(Pubkey, Pubkey, Pubkey)>> =
            Vec::with_capacity(loops.len());
        let mut pending_hydrate: Vec<Pubkey> = Vec::new();
        let mut pending_hydrate_set: HashSet<Pubkey> = HashSet::new();
        let mut pending_subscribe: Vec<Pubkey> = Vec::new();
        let mut pending_subscribe_set: HashSet<Pubkey> = HashSet::new();
        let mut deferred_loop_indices: Vec<usize> = Vec::new();
        let mut slot_skew_micro_batch_remaining = if self.slot_skew_recovery_enabled {
            self.slot_skew_micro_batch_max
        } else {
            0
        };
        // Per-cycle cap for repetitive per-loop warnings: routine
        // state churn across hundreds of loops must not flood the log.
        let mut loop_warn_budget: u32 = 0;
        self.relieve_feed_pressure();
        for (loop_idx, loop_def) in loops.iter().enumerate() {
            if let Some(ref dirty_set) = dirty_loop_set {
                if !dirty_set.contains(&loop_idx) {
                    continue;
                }
            }
            if loop_idx & 0xff == 0 {
                self.relieve_feed_pressure();
            }
            if !self.feed.is_healthy() {
                self.store
                    .mark_uncertain_external("WebSocket feed disconnected during engine cycle");
                return Ok(true);
            }
            let bootstrap_keys = [
                loop_def.flash_reserve,
                loop_def.loan_mint,
                loop_def.pool_a,
                loop_def.pool_b,
            ];
            let bootstrap = match self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    for key in &bootstrap_keys {
                        if pending_hydrate_set.insert(*key) {
                            pending_hydrate.push(*key);
                        }
                    }
                    let cache_key = pool_bundle_cache_key(loop_def);
                    let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
                    if let Some(cached_keys) = self
                        .pool_bundle_cache
                        .keys_if_fresh(&cache_key, fingerprint)
                    {
                        for key in &cached_keys {
                            if pending_hydrate_set.insert(*key) {
                                pending_hydrate.push(*key);
                            }
                        }
                    }
                    deferred_loop_indices.push(loop_idx);
                    continue;
                }
                result => result,
            };
            let bootstrap = match bootstrap {
                Ok(bootstrap) => bootstrap,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during discovery; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during discovery bootstrap: {err}"
                        ));
                        return Ok(true);
                    }
                    if matches!(err, ArbError::Snapshot(SnapshotRejection::Missing { .. })) {
                        for key in &bootstrap_keys {
                            if pending_hydrate_set.insert(*key) {
                                pending_hydrate.push(*key);
                            }
                        }
                        deferred_loop_indices.push(loop_idx);
                        continue;
                    }
                    if loop_warn_budget < 5 {
                        loop_warn_budget += 1;
                        warn!(error = %err, "loop bootstrap incomplete");
                    }
                    cycle_had_error = true;
                    continue;
                }
            };

            let cache_key = pool_bundle_cache_key(loop_def);
            let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
            let discovered_keys_all: Vec<Pubkey> = match self
                .pool_bundle_cache
                .keys_if_fresh(&cache_key, fingerprint)
            {
                Some(keys) => keys,
                None => {
                    let discovery_started = Instant::now();
                    let discovered = match self.engine.discover_keys(loop_def, &bootstrap) {
                        Ok(discovered) => discovered,
                        Err(err) => {
                            if is_fatal_state_error(&err) {
                                warn!(error = %err, "state gap during key discovery; aborting cycle for full snapshot recovery");
                                self.store.mark_uncertain_external(format!(
                                    "state gap during account-key discovery: {err}"
                                ));
                                return Ok(true);
                            }
                            if is_incoherent_snapshot_error(&err) {
                                // Same deferral as the bootstrap stage:
                                // re-fetch this loop's bundle over HTTP
                                // in the deferred pass instead of
                                // skipping it with a warning flood.
                                Metrics::inc(&self.metrics.incoherent_refreshes_total);
                                for key in &bootstrap_keys {
                                    if pending_hydrate_set.insert(*key) {
                                        pending_hydrate.push(*key);
                                    }
                                }
                                let cache_key = pool_bundle_cache_key(loop_def);
                                let fingerprint = loop_discovery_fingerprint(&self.store, loop_def);
                                if let Some(cached_keys) = self
                                    .pool_bundle_cache
                                    .keys_if_fresh(&cache_key, fingerprint)
                                {
                                    for key in &cached_keys {
                                        if pending_hydrate_set.insert(*key) {
                                            pending_hydrate.push(*key);
                                        }
                                    }
                                }
                                deferred_loop_indices.push(loop_idx);
                                continue;
                            }
                            if loop_warn_budget < 5 {
                                loop_warn_budget += 1;
                                warn!(error = %err, "loop key discovery failed");
                            }
                            cycle_had_error = true;
                            continue;
                        }
                    };
                    Metrics::observe(&self.metrics.discovery_latency, discovery_started.elapsed());
                    for key in &discovered.required {
                        self.optional_keys.remove(key);
                    }
                    for key in &discovered.optional {
                        if !discovered.required.contains(key) {
                            self.optional_keys.insert(*key);
                        }
                    }
                    let mut all_keys = discovered.required;
                    all_keys.extend(discovered.optional);
                    self.pool_bundle_cache
                        .store(cache_key, all_keys.clone(), fingerprint);
                    self.register_loop_keys(loop_idx, &all_keys);
                    all_keys
                }
            };
            let mut has_fresh_keys = false;
            let mut has_missing_required_snapshots = false;
            for key in &discovered_keys_all {
                let is_tracked = self.is_tracked_key(key);
                let missing_from_store = self.store.get(key).is_none();
                let is_optional = self.optional_keys.contains(key);

                // A WebSocket subscription is only a future update stream; it
                // does not prove that the first account value reached the
                // AccountStore. Re-hydrate every missing required dependency
                // even when the key is already tracked/subscribed. Newly
                // discovered optional PDAs are also fetched once on admission.
                if missing_from_store && (!is_tracked || !is_optional) {
                    has_missing_required_snapshots |= !is_optional;
                    if pending_hydrate_set.insert(*key) {
                        pending_hydrate.push(*key);
                    }
                }
                if !is_tracked {
                    has_fresh_keys = true;
                    if pending_subscribe_set.insert(*key) {
                        pending_subscribe.push(*key);
                    }
                }
            }
            if has_fresh_keys || has_missing_required_snapshots {
                deferred_loop_indices.push(loop_idx);
                continue;
            }

            let account_derivation_started = Instant::now();
            let account_derivation_result = self.build_loop_accounts(loop_def, clock, wallet);
            Metrics::observe(
                &self.metrics.account_derivation_latency,
                account_derivation_started.elapsed(),
            );
            let accounts = match account_derivation_result {
                Ok(accounts) => Ok(accounts),
                Err(err) if is_incoherent_snapshot_error(&err) => {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    if slot_skew_micro_batch_remaining > 0 {
                        let mut dep_keys: Vec<Pubkey> = bootstrap_keys
                            .iter()
                            .chain(discovered_keys_all.iter())
                            .copied()
                            .collect();
                        dep_keys.sort_unstable();
                        dep_keys.dedup();
                        let mut lagging =
                            self.store
                                .lagging_keys(&dep_keys, clock.slot, self.max_slot_skew);
                        if !lagging.is_empty() && lagging.len() <= slot_skew_micro_batch_remaining {
                            slot_skew_micro_batch_remaining -= lagging.len();
                            lagging.push(solana_sdk::sysvar::clock::ID);
                            let micro_started = Instant::now();
                            if self.apply_fetched_accounts(&lagging).is_ok() {
                                let fresh_clock = self.clock_from_store().unwrap_or(clock);
                                let micro_ms = micro_started.elapsed().as_millis() as u64;
                                if let Ok(recovered) =
                                    self.build_loop_accounts(loop_def, fresh_clock, wallet)
                                {
                                    info!(
                                        pool_a = %loop_def.pool_a,
                                        pool_b = %loop_def.pool_b,
                                        slot_skew_recovered_keys = lagging.len().saturating_sub(1),
                                        slot_skew_micro_batch_ms = micro_ms,
                                        "0ms slot-skew micro-batch recovered loop in current cycle"
                                    );
                                    clock = fresh_clock;
                                    ready_loops.push((loop_def.clone(), recovered.0));
                                    ready_receive_accounts.push(recovered.1);
                                    continue;
                                }
                            }
                        }
                    }
                    for key in bootstrap_keys.iter().chain(discovered_keys_all.iter()) {
                        if pending_hydrate_set.insert(*key) {
                            pending_hydrate.push(*key);
                        }
                    }
                    deferred_loop_indices.push(loop_idx);
                    continue;
                }
                Err(err) => Err(err),
            };
            match accounts {
                Ok((accounts, receive_accounts)) => {
                    ready_loops.push((loop_def.clone(), accounts));
                    ready_receive_accounts.push(receive_accounts);
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during account derivation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during account derivation: {err}"
                        ));
                        return Ok(true);
                    }
                    if loop_warn_budget < 5 {
                        loop_warn_budget += 1;
                        warn!(error = %err, "loop account derivation failed");
                    }
                    cycle_had_error = true;
                }
            }
        }

        if !pending_subscribe.is_empty() {
            // Bound one cycle's subscription burst: a 512-loop cold
            // discovery otherwise queues ~900 keys into a single call
            // that takes minutes of paced ACKs and destabilizes the
            // provider session before any quoting happens. Unadmitted
            // keys stay untracked and are retried next cycle through
            // the discovery cache.
            const DEFAULT_DISCOVERY_SUBSCRIBE_PER_CYCLE: usize = 256;
            let max_discovery_subscribe = std::env::var("BOT_DISCOVERY_SUBSCRIBE_BATCH")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .map(|v| v.clamp(1, 1024))
                .unwrap_or(DEFAULT_DISCOVERY_SUBSCRIBE_PER_CYCLE);
            let subscribe_batch: Vec<Pubkey> = pending_subscribe
                .iter()
                .take(max_discovery_subscribe)
                .copied()
                .collect();
            if subscribe_batch.len() < pending_subscribe.len() {
                info!(
                    admitted = subscribe_batch.len(),
                    deferred = pending_subscribe.len() - subscribe_batch.len(),
                    "discovery subscription batch capped for this cycle; remainder deferred"
                );
            }
            let subscribe_started = Instant::now();
            match self.feed.subscribe(&subscribe_batch) {
                Ok(()) => {
                    info!(
                        count = subscribe_batch.len(),
                        subscribe_ms = subscribe_started.elapsed().as_millis() as u64,
                        "discovery WebSocket batch subscribed"
                    );
                    self.track_keys(&subscribe_batch);
                }
                Err(err)
                    if matches!(
                        err,
                        ArbError::Ingestion(arb_errors::IngestionError::Backpressure)
                    ) =>
                {
                    // Budget/limit deferral (deadline or shard capacity):
                    // keys subscribed before the cutoff stay subscribed
                    // inside the feed (retries filter them out); the
                    // remainder stays untracked and retries next cycle.
                    // Not an error.
                    info!(
                        error = %err,
                        count = subscribe_batch.len(),
                        "discovery subscription batch deferred by feed backpressure"
                    );
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        count = subscribe_batch.len(),
                        "failed to batch-subscribe to newly discovered accounts"
                    );
                    cycle_had_error = true;
                }
            }
        }

        if !pending_hydrate.is_empty() {
            if pending_hydrate_set.insert(solana_sdk::sysvar::clock::ID) {
                pending_hydrate.push(solana_sdk::sysvar::clock::ID);
            }
            for reserve in &self.flash_reserves {
                if reserve.mint == arb_strategy::costs::WSOL_MINT
                    && pending_hydrate_set.insert(reserve.key)
                {
                    pending_hydrate.push(reserve.key);
                }
            }
            let hydrate_started = Instant::now();
            match self.fetcher.fetch_accounts(&pending_hydrate) {
                Ok(snapshots) => {
                    let hydrate_ms = hydrate_started.elapsed().as_millis() as u64;
                    let mut hydrated_count = 0usize;
                    for snapshot in snapshots {
                        let update = AccountUpdate {
                            pubkey: snapshot.pubkey,
                            owner: snapshot.owner,
                            data: snapshot.data,
                            slot: snapshot.slot.0,
                            write_version: self
                                .write_version_counter
                                .fetch_add(1, Ordering::SeqCst)
                                + 1,
                            provider: snapshot.provider,
                            received_at_ns: snapshot.received_at_ns,
                        };
                        let pubkey = update.pubkey;
                        match self.store.apply(update) {
                            Ok(()) => hydrated_count += 1,
                            Err(err) => warn!(
                                pubkey = %pubkey,
                                error = %err,
                                "batch-hydrated account rejected by store; keeping existing snapshot"
                            ),
                        }
                    }
                    debug!(
                        requested = pending_hydrate.len(),
                        hydrated = hydrated_count,
                        hydrate_ms,
                        "batch-hydrated newly discovered loop dependencies"
                    );
                    if hydrated_count > 0 {
                        for loop_idx in &deferred_loop_indices {
                            if let Some(loop_def) = loops.get(*loop_idx) {
                                let cache_key = pool_bundle_cache_key(loop_def);
                                self.pool_bundle_cache.invalidate(&cache_key);
                            }
                        }
                        // Multi-wave hydration leaves the Clock sysvar
                        // behind the store head slot (each wave carries
                        // its own RPC context slot), which makes
                        // `bundle_live` reject every bundle and drops
                        // quoting onto the zero-skew fallback, where the
                        // wave spread rejects all deferred loops.
                        // Re-fetch the Clock alone, last, so its slot
                        // equals the head, and adopt it as cycle clock.
                        if let Err(err) =
                            self.apply_fetched_accounts(&[solana_sdk::sysvar::clock::ID])
                        {
                            warn!(
                                error = %err,
                                "clock refetch after hydration failed; keeping previous cycle clock"
                            );
                        }
                        if let Ok(fresh_clock) = self.clock_from_store() {
                            info!(
                                slot = fresh_clock.slot.0,
                                previous_slot = clock.slot.0,
                                "refreshed cycle clock after batch hydration"
                            );
                            clock = fresh_clock;
                        }
                    }
                    const MAX_DEFERRED_HTTP_REBUILDS_PER_CYCLE: usize = 16;
                    let mut http_rebuilds_used = 0usize;
                    for (deferred_pos, loop_idx) in deferred_loop_indices.into_iter().enumerate() {
                        if deferred_pos & 0x0f == 0 {
                            self.relieve_feed_pressure();
                        }
                        if !self.feed.is_healthy() {
                            self.store.mark_uncertain_external(
                                "WebSocket feed disconnected during deferred discovery",
                            );
                            return Ok(true);
                        }
                        let loop_def = &loops[loop_idx];
                        match self.build_loop_accounts(loop_def, clock, wallet) {
                            Ok((accounts, receive_accounts)) => {
                                ready_loops.push((loop_def.clone(), accounts));
                                ready_receive_accounts.push(receive_accounts);
                            }
                            Err(err) if is_incoherent_snapshot_error(&err) => {
                                if http_rebuilds_used >= MAX_DEFERRED_HTTP_REBUILDS_PER_CYCLE {
                                    // Per-cycle rebuild capacity bound:
                                    // remaining loops retry next cycle by
                                    // design. This is routine deferral,
                                    // not an engine fault — it must not
                                    // count toward consecutive failures.
                                    if loop_warn_budget < 5 {
                                        loop_warn_budget += 1;
                                        info!(
                                            used = http_rebuilds_used,
                                            "deferred HTTP rebuild budget exhausted; remaining loops retry next cycle"
                                        );
                                    }
                                    continue;
                                }
                                http_rebuilds_used += 1;
                                match self.rebuild_loop_accounts_from_http(loop_def, clock, wallet)
                                {
                                    Ok((accounts, receive_accounts)) => {
                                        ready_loops.push((loop_def.clone(), accounts));
                                        ready_receive_accounts.push(receive_accounts);
                                    }
                                    Err(retry_err) if is_incoherent_snapshot_error(&retry_err) => {
                                        // Still incoherent after one HTTP
                                        // rebuild: routine state churn at
                                        // 512-loop scale. Skip this cycle
                                        // (retried next cycle), count it,
                                        // and log capped at INFO — it must
                                        // not trip consecutive-failure
                                        // accounting.
                                        Metrics::inc(&self.metrics.incoherent_refreshes_total);
                                        if loop_warn_budget < 5 {
                                            loop_warn_budget += 1;
                                            info!(
                                                error = %retry_err,
                                                pool_a = %loop_def.pool_a,
                                                pool_b = %loop_def.pool_b,
                                                "skipping loop; snapshot remained incoherent after HTTP rebuild (retry next cycle)"
                                            );
                                        }
                                    }
                                    Err(retry_err) => {
                                        if loop_warn_budget < 5 {
                                            loop_warn_budget += 1;
                                            warn!(
                                                error = %retry_err,
                                                "deferred loop HTTP rebuild failed"
                                            );
                                        }
                                        cycle_had_error = true;
                                    }
                                }
                            }
                            Err(err) => {
                                if loop_warn_budget < 5 {
                                    loop_warn_budget += 1;
                                    warn!(error = %err, "deferred loop hydration incomplete");
                                }
                                cycle_had_error = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        requested = pending_hydrate.len(),
                        "batch HTTP hydration of newly discovered accounts failed"
                    );
                    cycle_had_error = true;
                }
            }
        }

        // Deferred hydration/rebuilds may have advanced the store head;
        // evaluate against the freshest store clock, not the cycle-start
        // snapshot, so quote slots and staleness checks use live state.
        if let Ok(fresh_clock) = self.clock_from_store() {
            clock = fresh_clock;
        }

        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed disconnected before evaluation");
            return Ok(true);
        }

        // Validate all two-leg wallet ATAs using cached AtaInventoryManager / WS
        // store snapshots first, falling back to a single bounded batch RPC
        // only for cache misses or when the store is uncertain.
        if !ready_receive_accounts.is_empty() {
            let expected_slices: Vec<&[ExpectedWalletTokenAccount]> =
                ready_receive_accounts.iter().map(Vec::as_slice).collect();
            match resolve_wallet_token_accounts_with_cache(
                wallet,
                &expected_slices,
                &self.store,
                &self.ata_inventory,
                &self.fetcher,
            ) {
                Ok(by_key) => {
                    let mut verified_loops = Vec::with_capacity(ready_loops.len());
                    for ((loop_def, mut accounts), expected) in
                        ready_loops.drain(..).zip(ready_receive_accounts.drain(..))
                    {
                        match validate_wallet_token_account_set(wallet, &expected, &by_key) {
                            Ok((ata_setup_instructions, temporary_token_accounts)) => {
                                // Wallet must fund any genuinely missing ATA
                                // creations (rent-exempt lamports). This is
                                // an execution-readiness gate, not a profit
                                // deduction: route selection already happened
                                // rent-free upstream.
                                if let Err(error) = self
                                    .ata_inventory
                                    .ensure_setup_funded(&ata_setup_instructions)
                                {
                                    warn!(
                                        pool_a = %loop_def.pool_a,
                                        pool_b = %loop_def.pool_b,
                                        error = %error,
                                        "loop rejected before execution: wallet cannot fund missing ATA creation"
                                    );
                                    cycle_had_error = true;
                                    continue;
                                }
                                if let Err(reason) =
                                    self.filter_gate_check_two_leg(&loop_def, clock, wallet)
                                {
                                    debug!(
                                        pool_a = %loop_def.pool_a,
                                        pool_b = %loop_def.pool_b,
                                        reason = reason.as_str(),
                                        "loop rejected by pool-filter gate before evaluation"
                                    );
                                    Metrics::inc(&self.metrics.plans_rejected);
                                    continue;
                                }
                                accounts.ata_setup_instructions = ata_setup_instructions;
                                accounts.temporary_token_accounts = temporary_token_accounts;
                                verified_loops.push((loop_def, accounts));
                            }
                            Err(err) => {
                                warn!(
                                    pool_a = %loop_def.pool_a,
                                    pool_b = %loop_def.pool_b,
                                    error = %err,
                                    "loop rejected before quote: required receiving ATA is unavailable or invalid"
                                );
                                cycle_had_error = true;
                            }
                        }
                    }
                    ready_loops = verified_loops;
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to batch-check loop receiving token accounts; cycle skipped"
                    );
                    self.mark_all_loops_dirty();
                    return Ok(true);
                }
            }
        }

        let ready_count = ready_loops.len();
        self.engine.reset_discovery_funnel();
        self.engine.funnel.loops_ready.store(
            u64::try_from(ready_count).unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );
        let eval_results: Vec<(ArbLoop, ArbResult<RunOnceResult>, Duration)> = if self
            .live_submit_budget
            .is_bounded()
        {
            // A finite budget must not evaluate loops in parallel: each
            // worker could sign before the first result is observed.
            self.execute_loops_until_budget(ready_loops, clock, &blockhash, block_height)
        } else if self.eval_parallelism > 1 && ready_loops.len() > 1 {
            let mut collected = Vec::with_capacity(ready_loops.len());
            for chunk in ready_loops.chunks(self.eval_parallelism) {
                let chunk_out = std::thread::scope(|scope| {
                    let handles: Vec<_> = chunk
                        .iter()
                        .map(|(loop_def, accounts)| {
                            scope.spawn(|| {
                                let started = Instant::now();
                                let res = self.engine.run_once(
                                    loop_def,
                                    clock,
                                    accounts,
                                    &blockhash,
                                    block_height,
                                );
                                (loop_def.clone(), res, started.elapsed())
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                (
                                    chunk[0].0.clone(),
                                    Err(ArbError::Executor("parallel eval worker panicked".into())),
                                    Duration::ZERO,
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                });
                collected.extend(chunk_out);
            }
            collected
        } else {
            ready_loops
                .into_iter()
                .map(|(loop_def, accounts)| {
                    let started = Instant::now();
                    let res =
                        self.engine
                            .run_once(&loop_def, clock, &accounts, &blockhash, block_height);
                    (loop_def, res, started.elapsed())
                })
                .collect()
        };

        for (loop_def, evaluation_result, elapsed) in eval_results {
            Metrics::observe(&self.metrics.evaluation_execution_latency, elapsed);
            Metrics::observe(&self.metrics.quote_size_latency, elapsed);
            if let Err(err) = &evaluation_result {
                if is_incoherent_snapshot_error(err) {
                    Metrics::inc(&self.metrics.incoherent_refreshes_total);
                    warn!(
                        error = %err,
                        pool_a = %loop_def.pool_a,
                        pool_b = %loop_def.pool_b,
                        "skipping loop; incoherent snapshot during evaluation"
                    );
                    cycle_had_error = true;
                    continue;
                }
            }
            match evaluation_result {
                Ok(run) => {
                    let dex_a = self.pool_dex_name(&loop_def.pool_a);
                    let dex_b = self.pool_dex_name(&loop_def.pool_b);
                    let bd = &run.discovery.breakdown;
                    if bd.priority_fee_lamports > 0 {
                        Metrics::set(
                            &self.metrics.priority_fee_lamports,
                            bd.priority_fee_lamports.saturating_add(bd.tip_lamports),
                        );
                    }
                    if matches!(
                        run.discovery.stage,
                        arb_types::OpportunityStage::ProfitCalculated
                            | arb_types::OpportunityStage::Profitable
                            | arb_types::OpportunityStage::RiskApproved
                            | arb_types::OpportunityStage::ExecutionEligible
                            | arb_types::OpportunityStage::SimulationValidated
                            | arb_types::OpportunityStage::SubmissionAuthorized
                    ) {
                        // A calculated zero is real data and must overwrite the
                        // previous sample. Stages before profit calculation are
                        // not reported as a fabricated zero.
                        Metrics::set_i64(
                            &self.metrics.net_profit_raw,
                            saturating_i128_to_i64(bd.net_profit_raw),
                        );
                        let is_better = best_calculated_profit
                            .is_none_or(|(best_net, _, _)| bd.net_profit_raw > best_net);
                        if is_better {
                            best_calculated_profit =
                                Some((bd.net_profit_raw, bd.gross_profit_raw, loop_def.loan_mint));
                        }
                    }
                    let market = self.live_loop_market_context(&loop_def, clock);
                    if let Ok(mut tg) = self.telegram.lock() {
                        if let Some(report) = &run.report {
                            let (signature, bundle_id, units_consumed, failure_reason, outcome_str) =
                                outcome_execution_details(&report.outcome);
                            tg.record(crate::telegram::OpportunitySummary {
                                route_kind: "2-Leg".to_string(),
                                dex_a,
                                dex_b,
                                pool_a: loop_def.pool_a.to_string(),
                                pool_b: loop_def.pool_b.to_string(),
                                hops_summary: None,
                                hop_quote_summary: None,
                                loan_mint: loop_def.loan_mint.to_string(),
                                other_mint: market.other_mint,
                                loan_decimals: market.loan_decimals,
                                other_decimals: market.other_decimals,
                                pool_a_price: market.pool_a_price,
                                pool_b_price: market.pool_b_price,
                                price_unit: market.price_unit,
                                spread_bps: market.spread_bps,
                                probe_amount_in: None,
                                probe_swap1_out: None,
                                probe_swap2_out: None,
                                borrow_amount: report.loan_amount,
                                flash_fee: Some(report.flash_fee_raw),
                                total_repayment_raw: Some(report.total_repayment_raw),
                                swap1_output: Some(bd.swap1_output),
                                swap1_fee: Some(bd.swap1_fee),
                                swap2_output: Some(bd.swap2_output),
                                swap2_fee: Some(bd.swap2_fee),
                                gross_profit_raw: Some(report.gross_profit_raw),
                                net_profit_raw: Some(report.net_profit_raw),
                                min_required_profit_raw: report.min_required_profit_raw,
                                network_fee_lamports: bd.network_fee_lamports,
                                priority_fee_lamports: report.priority_fee_lamports,
                                tip_lamports: report.tip_lamports,
                                expected_p_land_bps: Some(report.expected_p_land_bps),
                                measured_cu_limit: Some(report.measured_cu_limit),
                                units_consumed,
                                quote_slot: Some(bd.quote_slot),
                                signature,
                                bundle_id,
                                stage: format!("{:?}", run.discovery.stage),
                                decision: bd.decision.clone(),
                                outcome: outcome_str,
                                failure_reason,
                            });
                        } else {
                            tg.record(discovery_telegram_summary(
                                &loop_def, &run, &dex_a, &dex_b, market,
                            ));
                        }
                    }
                    let Some(report) = run.report else {
                        debug!(
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            loan_mint = %loop_def.loan_mint,
                            gross_profit_raw = bd.gross_profit_raw,
                            net_profit_raw = bd.net_profit_raw,
                            stage = ?run.discovery.stage,
                            decision = %run.discovery.breakdown.decision,
                            rejection_reason = ?run.discovery.breakdown.rejection_reason,
                            "loop evaluated without execution"
                        );
                        continue;
                    };
                    log_cycle_report(&report, &self.audit);
                    Metrics::inc(&self.metrics.opportunities);
                    Metrics::inc(&self.metrics.simulations_ok);
                    Metrics::set(
                        &self.metrics.priority_fee_lamports,
                        report
                            .priority_fee_lamports
                            .saturating_add(report.tip_lamports),
                    );
                    Metrics::set_i64(
                        &self.metrics.net_profit_raw,
                        saturating_i128_to_i64(report.net_profit_raw),
                    );
                    Metrics::observe(
                        &self.metrics.compose_simulate_latency,
                        std::time::Duration::from_nanos(report.compose_simulate_elapsed_ns),
                    );
                    if matches!(
                        &report.outcome,
                        arb_executor::ExecutionOutcome::Submitted { .. }
                            | arb_executor::ExecutionOutcome::BundleSubmitted { .. }
                    ) {
                        Metrics::observe(
                            &self.metrics.sign_send_latency,
                            std::time::Duration::from_nanos(report.sign_send_elapsed_ns),
                        );
                    }
                    self.queue_pending(&report)?;
                }
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during evaluation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during opportunity evaluation: {err}"
                        ));
                        return Ok(true);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    let dex_a = self.pool_dex_name(&loop_def.pool_a);
                    let dex_b = self.pool_dex_name(&loop_def.pool_b);
                    let market = self.live_loop_market_context(&loop_def, clock);
                    self.record_cycle_error_alert(
                        "2-Leg",
                        dex_a.clone(),
                        dex_b.clone(),
                        loop_def.pool_a.to_string(),
                        loop_def.pool_b.to_string(),
                        loop_def.loan_mint.to_string(),
                        market,
                        "ExecutionRejected",
                        clock.slot.0,
                        err.to_string(),
                    );
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    if is_routine_rejection(&err, &classified) {
                        info!(
                            dex_a,
                            dex_b,
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            loan_mint = %loop_def.loan_mint,
                            slot = clock.slot.0,
                            stage = classified.stage.as_str(),
                            code = classified.code,
                            error = %err,
                            "loop cycle rejected (routine)"
                        );
                    } else {
                        warn!(
                            dex_a,
                            dex_b,
                            pool_a = %loop_def.pool_a,
                            pool_b = %loop_def.pool_b,
                            loan_mint = %loop_def.loan_mint,
                            slot = clock.slot.0,
                            stage = classified.stage.as_str(),
                            code = classified.code,
                            error = %err,
                            "loop cycle rejected"
                        );
                        cycle_had_error = true;
                    }
                }
            }
        }

        let funnel = self.engine.funnel_snapshot();
        let (marginal_pass, exact_priced, above_min_profit) = self.engine.discovery_funnel();
        info!(
            loops = self.loops.len(),
            ready = funnel.loops_ready,
            state_valid = funnel.state_valid,
            marginal_pass,
            marginal_reject = funnel.marginal_reject,
            exact_priced,
            candidate_quotes_evaluated = funnel.candidate_quotes_evaluated,
            candidate_quotes_failed = funnel.candidate_quotes_failed,
            sizing_infeasible = funnel.sizing_infeasible,
            quote_failed = funnel.quote_failed,
            profit_calculated = funnel.profit_calculated,
            above_min_profit,
            risk_pass = funnel.risk_pass,
            risk_reject = funnel.risk_reject,
            execution_eligible = funnel.execution_eligible,
            execution_unavailable = funnel.execution_unavailable,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            best_net_profit_raw = best_calculated_profit.map(|(net, _, _)| net),
            best_gross_profit_raw = best_calculated_profit.map(|(_, gross, _)| gross),
            best_loan_mint = ?best_calculated_profit.map(|(_, _, mint)| mint.to_string()),
            "discovery funnel"
        );
        self.log_ws_tick_summary();

        if !self.feed.is_healthy() {
            self.store
                .mark_uncertain_external("WebSocket feed disconnected before multi-hop evaluation");
            return Ok(true);
        }

        if !self.live_submit_budget.allows_execution() {
            info!("skipping multi-hop execution because the live submit budget is exhausted");
        } else {
            match self.run_multi_hop_stage(
                &loops,
                clock,
                wallet,
                &blockhash,
                block_height,
                &cycle_dirty_keys,
                cycle_all_dirty,
            ) {
                Ok(false) => {}
                Ok(true) => cycle_had_error = true,
                Err(err) => {
                    if is_fatal_state_error(&err) {
                        warn!(error = %err, "state gap during multi-hop evaluation; aborting cycle for full snapshot recovery");
                        self.store.mark_uncertain_external(format!(
                            "state gap during multi-hop evaluation: {err}"
                        ));
                        return Ok(true);
                    }
                    match &err {
                        ArbError::Risk(_) => Metrics::inc(&self.metrics.risk_rejections),
                        ArbError::Simulation(_) => Metrics::inc(&self.metrics.simulations_failed),
                        _ => Metrics::inc(&self.metrics.plans_rejected),
                    }
                    self.record_cycle_error_alert(
                        "Multi-Hop",
                        "Multi-Hop".to_string(),
                        "Route".to_string(),
                        "multi-hop".to_string(),
                        "multi-hop".to_string(),
                        String::new(),
                        LiveLoopMarketContext::default(),
                        "MultiHopRejected",
                        clock.slot.0,
                        err.to_string(),
                    );
                    let classified = arb_errors::classify_rejection_text(&err.to_string());
                    warn!(
                        slot = clock.slot.0,
                        stage = classified.stage.as_str(),
                        code = classified.code,
                        error = %err,
                        "multi-hop cycle rejected"
                    );
                    cycle_had_error = true;
                }
            }
        }

        if self.engine.strategy.reconcile_every_n_cycles > 0 {
            self.cycles_since_reconcile = self.cycles_since_reconcile.saturating_add(1);
            if self.cycles_since_reconcile >= self.engine.strategy.reconcile_every_n_cycles {
                self.cycles_since_reconcile = 0;
                let reconciliation_started = Instant::now();
                let reconciliation_result = self.reconcile_once();
                Metrics::observe(
                    &self.metrics.reconciliation_latency,
                    reconciliation_started.elapsed(),
                );
                match reconciliation_result {
                    Ok(true) => {
                        self.consecutive_reconcile_divergences = 0;
                    }
                    Ok(false) => {
                        self.consecutive_reconcile_divergences =
                            self.consecutive_reconcile_divergences.saturating_add(1);
                        if self.consecutive_reconcile_divergences >= 3 {
                            warn!(
                                consecutive = self.consecutive_reconcile_divergences,
                                "repeated finalized state reconciliation divergence; cycle continues"
                            );
                        }
                        cycle_had_error = true;
                    }
                    Err(err) => {
                        warn!(error = %err, "finalized reconciliation failed; cycle continues");
                        cycle_had_error = true;
                    }
                }
            }
        }

        self.refresh_live_prices(&loops, clock);
        if let Ok(mut tg) = self.telegram.lock() {
            tg.maybe_flush();
        }

        Ok(cycle_had_error)
    }

    fn feed_coalescer_key(&self) -> usize {
        Arc::as_ptr(&self.store) as usize
    }

    /// Coalesce queued feed events by pubkey while a cycle is quoting so live
    /// pool/vault updates are replayed on the next cycle instead of silently
    /// discarded, preserving `Disconnected`/`Connected` barriers and marking
    /// the store uncertain if bounded coalescer capacity is exceeded.
    fn relieve_feed_pressure(&mut self) {
        let key = self.feed_coalescer_key();
        let mut coalescer = feed_coalescer_registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key)
            .unwrap_or_else(BoundedFeedCoalescer::with_default_capacity);
        let max_events = self.max_feed_events_per_tick;
        let feed = &mut self.feed;
        let store = &self.store;
        drain_feed_into_coalescer(
            |timeout, limit| feed.next_events(timeout, limit),
            &mut coalescer,
            store,
            max_events,
        );
        if !coalescer.is_empty() {
            feed_coalescer_registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, coalescer);
        }
    }

    /// Replay any feed updates coalesced during [`Self::relieve_feed_pressure`]
    /// into the canonical `AccountStore` and `dirty_keys`.
    fn replay_coalesced_feed_events(&mut self) {
        let key = self.feed_coalescer_key();
        let Some(mut coalescer) = feed_coalescer_registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key)
        else {
            return;
        };
        let mut applied_records: Vec<(Pubkey, Pubkey, Vec<u8>)> = Vec::new();
        replay_coalesced_events_into_store(
            &mut coalescer,
            &self.store,
            &mut self.dedup,
            &mut self.dirty_keys,
            &mut self.all_loops_dirty,
            |pubkey, owner, data| {
                applied_records.push((pubkey, owner, data.to_vec()));
            },
        );
        for (pubkey, owner, data) in applied_records {
            self.record_ws_account_update(pubkey, owner, &data);
        }
    }

    fn bot_filter_config(&self, loan_mint: Pubkey, flash_reserve: Pubkey) -> FilterConfig {
        let mut borrow_mints = if !self.risk.mint_allowlist.is_empty() {
            self.risk.mint_allowlist.clone()
        } else {
            let mut mints = FilterConfig::default().borrow_mints;
            let mut seen: HashSet<Pubkey> = mints.iter().copied().collect();
            for loop_def in self.loops.iter() {
                if seen.insert(loop_def.loan_mint) {
                    mints.push(loop_def.loan_mint);
                }
            }
            for reserve in &self.flash_reserves {
                if seen.insert(reserve.mint) {
                    mints.push(reserve.mint);
                }
            }
            for pool in &self.pool_universe {
                if seen.insert(pool.mint_x) {
                    mints.push(pool.mint_x);
                }
                if seen.insert(pool.mint_y) {
                    mints.push(pool.mint_y);
                }
            }
            if seen.insert(loan_mint) {
                mints.push(loan_mint);
            }
            mints
        };
        if self.risk.mint_allowlist.is_empty() {
            borrow_mints.sort_unstable();
            borrow_mints.dedup();
        }

        let mut kamino_reserves: Vec<KaminoReserveAllowlistEntry> = Vec::new();
        let active_reserve_known = self.flash_reserves.is_empty()
            || self
                .flash_reserves
                .iter()
                .any(|r| r.key == flash_reserve && r.mint == loan_mint)
            || self
                .loops
                .iter()
                .any(|l| l.flash_reserve == flash_reserve && l.loan_mint == loan_mint);
        if active_reserve_known || !self.live_submit_enabled {
            kamino_reserves.push(KaminoReserveAllowlistEntry {
                mint: loan_mint,
                reserve: flash_reserve,
            });
        }
        for reserve in &self.flash_reserves {
            if reserve.mint != loan_mint {
                kamino_reserves.push(KaminoReserveAllowlistEntry {
                    mint: reserve.mint,
                    reserve: reserve.key,
                });
            }
        }
        let reject_freeze_authority = std::env::var("POOL_FILTER_REJECT_FREEZE_AUTHORITY")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"));
        let raw_per_lamport = self.engine.strategy.loan_mint_raw_per_lamport;
        FilterConfig {
            borrow_mints,
            kamino_reserves,
            transfer_hook_allowlist: Vec::new(),
            reject_freeze_authority,
            max_hops: MAX_ROUTE_HOPS,
            min_trade_size: self.engine.strategy.min_loan_amount.max(1),
            min_depth_multiplier: 1,
            max_slot_lag: self.max_slot_skew.max(1),
            max_leg_slot_skew: self.max_slot_skew.max(1),
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            jito_tip_lamports: 0,
            raw_per_lamport,
            ..FilterConfig::default()
        }
    }

    fn filter_gate_check_two_leg(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> Result<(), RejectReason> {
        let view = match self.engine.build_view(loop_def, clock) {
            Ok(view) => view,
            Err(_) => {
                return if self.live_submit_enabled {
                    Err(RejectReason::StaleLeg)
                } else {
                    Ok(())
                };
            }
        };
        let pair_a = self
            .engine
            .dex
            .pool_mints(&loop_def.pool_a, &view)
            .map_err(|_| RejectReason::PoolNotActive)?;
        let mid_mint = pair_a
            .other(&loop_def.loan_mint)
            .ok_or(RejectReason::InvalidRoute)?;
        let hops = [
            RouteHop {
                pool: loop_def.pool_a,
                direction: LegDirection {
                    swap_for_y: if pair_a.x == loop_def.loan_mint {
                        SwapForY::X_TO_Y
                    } else {
                        SwapForY::Y_TO_X
                    },
                    input_mint: loop_def.loan_mint,
                    output_mint: mid_mint,
                },
            },
            RouteHop {
                pool: loop_def.pool_b,
                direction: {
                    let pair_b = self
                        .engine
                        .dex
                        .pool_mints(&loop_def.pool_b, &view)
                        .map_err(|_| RejectReason::PoolNotActive)?;
                    LegDirection {
                        swap_for_y: if pair_b.x == mid_mint {
                            SwapForY::X_TO_Y
                        } else {
                            SwapForY::Y_TO_X
                        },
                        input_mint: mid_mint,
                        output_mint: loop_def.loan_mint,
                    }
                },
            },
        ];
        let kamino_accounts = self
            .engine
            .flash
            .required_accounts(&loop_def.flash_reserve, &view)
            .unwrap_or_else(|_| vec![loop_def.flash_reserve]);
        let cfg = self.bot_filter_config(loop_def.loan_mint, loop_def.flash_reserve);
        evaluate_bot_route_gates(
            loop_def.flash_reserve,
            loop_def.loan_mint,
            &hops,
            &kamino_accounts,
            *wallet,
            self.engine.dex.as_ref(),
            self.engine.flash.as_ref(),
            &view,
            &cfg,
            self.feed.is_healthy(),
            self.store.is_uncertain(),
            self.live_submit_enabled,
        )
    }

    fn filter_gate_check_multi_hop(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> Result<(), RejectReason> {
        let view = match self.engine.build_route_view(route, clock) {
            Ok(view) => view,
            Err(_) => {
                return if self.live_submit_enabled {
                    Err(RejectReason::StaleLeg)
                } else {
                    Ok(())
                };
            }
        };
        let kamino_accounts = self
            .engine
            .flash
            .required_accounts(&route.flash_reserve, &view)
            .unwrap_or_else(|_| vec![route.flash_reserve]);
        let cfg = self.bot_filter_config(route.loan_mint, route.flash_reserve);
        evaluate_bot_route_gates(
            route.flash_reserve,
            route.loan_mint,
            &route.hops,
            &kamino_accounts,
            *wallet,
            self.engine.dex.as_ref(),
            self.engine.flash.as_ref(),
            &view,
            &cfg,
            self.feed.is_healthy(),
            self.store.is_uncertain(),
            self.live_submit_enabled,
        )
    }

    /// Fetches every retained subscription through confirmed HTTP RPC and
    /// atomically replaces the store before live quoting resumes.
    pub(crate) fn rebuild_snapshot(&mut self) -> ArbResult<()> {
        // Keep clock and all recovery accounts on one selected HTTP provider;
        // the registry fails over the whole bundle rather than mixing providers.
        let (_clock, snapshots) = self.fetcher.fetch_clock_and_accounts(&self.tracked_keys)?;
        let returned: std::collections::HashSet<Pubkey> =
            snapshots.iter().map(|snapshot| snapshot.pubkey).collect();
        let missing: Vec<Pubkey> = self
            .tracked_keys
            .iter()
            .filter(|key| !returned.contains(key) && !self.optional_keys.contains(key))
            .copied()
            .collect();
        if !missing.is_empty() {
            // The selected provider returned no account for these
            // tracked keys. Derived PDAs that were never initialized
            // (bitmap extensions, support mints, tick/bin arrays
            // outside the initialized range) can enter the tracked
            // set via hydration batches and would otherwise make
            // every rebuild fail forever. Untrack RPC-confirmed
            // nonexistent keys (rediscovery re-adds real accounts
            // next cycle) and let the rebuild proceed.
            let missing_set: std::collections::HashSet<Pubkey> = missing.iter().copied().collect();
            warn!(
                missing = missing.len(),
                accounts = %missing
                    .iter()
                    .take(8)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                "tracked accounts do not exist on-chain (RPC returned none); untracking them so snapshot rebuild can proceed"
            );
            self.tracked_keys.retain(|key| !missing_set.contains(key));
            self.tracked_key_set
                .retain(|key| !missing_set.contains(key));
            self.optional_keys.retain(|key| !missing_set.contains(key));
            if let Err(err) = self.feed.unsubscribe(&missing) {
                warn!(
                    error = %err,
                    "failed to unsubscribe nonexistent tracked accounts; worker will drop them on reconnect"
                );
            }
        }

        let updates = snapshots
            .into_iter()
            .map(|snapshot| AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })
            .collect();
        self.store.replace_all(updates)?;
        Ok(())
    }

    /// Every cycle-step failure is reported and the process keeps running.
    fn classify_cycle_error(&self, err: ArbError) -> ArbResult<bool> {
        warn!(error = %err, "cycle step failed; continuing");
        Ok(true)
    }

    /// Build candidate topology from the full ranked inventory when available.
    /// Populates real [`PoolMechanism`] and marginal spot rates from stored pool
    /// snapshots when hydrated, falling back to inventory venue classification.
    fn build_route_graph(&self, loops: &[ArbLoop], clock: ClockContext) -> ArbResult<RouteGraph> {
        if !self.pool_universe.is_empty() {
            let mut accounts = HashMap::with_capacity(self.store.len());
            for key in self.store.keys() {
                if let Some(snapshot) = self.store.get(&key) {
                    accounts.insert(key, snapshot);
                }
            }
            let view = SnapshotView::new(clock, accounts);
            return Ok(route_graph_from_inventory_with_view(
                &self.pool_universe,
                self.engine.dex.as_ref(),
                &view,
            ));
        }

        let mut graph = RouteGraph::new();
        // Backward-compatible path for hand-written loop configurations that
        // do not provide a discovery inventory.
        let mut pools: Vec<Pubkey> = Vec::new();
        for loop_def in loops {
            pools.push(loop_def.pool_a);
            pools.push(loop_def.pool_b);
        }
        pools.sort_unstable();
        pools.dedup();
        for pool in pools {
            let view = self.engine.bundle_keys(&[pool], &[], clock)?;
            if let Err(err) = graph.add_pool_from_view(pool, self.engine.dex.as_ref(), &view) {
                warn!(error = %err, pool = %pool, "pool excluded from multi-hop graph");
            }
        }
        Ok(graph)
    }

    fn multi_hop_bootstrap_keys(route: &MultiHopRoute) -> Vec<Pubkey> {
        let mut keys = vec![route.flash_reserve, route.loan_mint];
        for hop in &route.hops {
            keys.push(hop.pool);
            keys.push(hop.direction.input_mint);
            keys.push(hop.direction.output_mint);
        }
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// Resolve one metadata route against the actual pool state. The inventory
    /// cannot override the adapter's decoded mint pair or swap direction.
    fn route_matches_snapshot(
        &self,
        route: &MultiHopRoute,
        view: &arb_types::SnapshotView,
    ) -> bool {
        route.hops.iter().all(|hop| {
            let pair = match self.engine.dex.pool_mints(&hop.pool, view) {
                Ok(pair) => pair,
                Err(_) => return false,
            };
            let (input, output) = match hop.direction.swap_for_y {
                arb_types::SwapForY::X_TO_Y => (pair.x, pair.y),
                arb_types::SwapForY::Y_TO_X => (pair.y, pair.x),
            };
            input == hop.direction.input_mint && output == hop.direction.output_mint
        })
    }

    /// Evict only temporary subscriptions that have not been used for a full
    /// route-scan window. Configured loops, Clock, and primary oracle reserves
    /// are protected from eviction.
    fn admit_multi_hop_subscriptions(
        &mut self,
        requested: Vec<Pubkey>,
        active_route_keys: &std::collections::HashSet<Pubkey>,
        cycle: u64,
    ) -> Vec<Pubkey> {
        let maximum = self.feed.max_account_subscriptions();
        let current = self.feed.account_subscription_count();
        let new_requested = requested
            .iter()
            .filter(|key| !self.feed.is_subscribed(key))
            .count();
        let projected = current.saturating_add(new_requested);
        let needed = projected.saturating_sub(maximum);

        if needed > 0 {
            let subscribed_keys: std::collections::HashSet<Pubkey> = self
                .subscription_last_used_cycle
                .keys()
                .filter(|key| self.feed.is_subscribed(key))
                .copied()
                .collect();
            let candidates = expired_multi_hop_subscription_candidates(
                &self.protected_subscription_keys,
                active_route_keys,
                &subscribed_keys,
                &self.subscription_last_used_cycle,
                cycle,
                MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES,
            );

            let evictions: Vec<Pubkey> = candidates
                .into_iter()
                .take(needed)
                .map(|(_, key)| key)
                .collect();
            if !evictions.is_empty() {
                let requested_evictions = evictions.len();
                let unsubscribe_result = self.feed.unsubscribe(&evictions);
                let actually_evicted: Vec<Pubkey> = evictions
                    .into_iter()
                    .filter(|key| !self.feed.is_subscribed(key))
                    .collect();
                if !actually_evicted.is_empty() {
                    let evicted_set: std::collections::HashSet<Pubkey> =
                        actually_evicted.iter().copied().collect();
                    self.untrack_keys(&evicted_set);
                    self.subscription_last_used_cycle
                        .retain(|key, _| !evicted_set.contains(key));
                    self.store.remove_many(&actually_evicted);
                    debug!(
                        evicted = actually_evicted.len(),
                        active_route_keys = active_route_keys.len(),
                        tracked_accounts = self.tracked_keys.len(),
                        "expired multi-hop account subscriptions recycled"
                    );
                }
                if let Err(err) = unsubscribe_result {
                    warn!(
                        error = %err,
                        requested_evictions,
                        "some expired WebSocket subscriptions could not be released"
                    );
                }
            }
        }

        let available = maximum.saturating_sub(self.feed.account_subscription_count());
        let mut accepted = Vec::with_capacity(requested.len().min(available));
        let mut new_count = 0usize;
        let mut deferred = 0usize;
        for key in requested {
            if self.feed.is_subscribed(&key) {
                accepted.push(key);
            } else if new_count < available {
                accepted.push(key);
                new_count += 1;
            } else {
                deferred += 1;
            }
        }
        if deferred > 0 {
            warn!(
                deferred,
                available,
                tracked_accounts = self.feed.account_subscription_count(),
                maximum,
                "multi-hop hydration deferred keys until a temporary subscription lease expires"
            );
        }
        accepted
    }

    /// Hydrate route dependencies with bounded HTTP batches before falling
    /// back to WebSocket subscriptions. Each batch is capped at Solana's
    /// getMultipleAccounts limit and is applied atomically; a route is ready
    /// only after a fresh coherent bundle and dependency fixpoint.
    fn hydrate_multi_hop_routes(
        &mut self,
        routes: &[MultiHopRoute],
        mut clock: ClockContext,
    ) -> Vec<MultiHopRoute> {
        if routes.is_empty() {
            return Vec::new();
        }

        self.multi_hop_cycle_count = self.multi_hop_cycle_count.saturating_add(1);
        let cycle = self.multi_hop_cycle_count;
        // The stage clock was captured before two-leg evaluation; adopt
        // the freshest store clock so downstream freshness checks and
        // bundle views use live state.
        if let Ok(fresh_clock) = self.clock_from_store() {
            clock = fresh_clock;
        }
        let mut active_route_keys = std::collections::HashSet::new();
        let scan_count = routes.len().min(multi_hop_scan_per_cycle());
        let start = self.multi_hop_route_cursor % routes.len();
        let route_indices: Vec<usize> = (0..scan_count)
            .map(|offset| (start + offset) % routes.len())
            .collect();
        let scanned_routes = route_indices.len();

        let mut required_subscriptions = std::collections::BTreeSet::new();
        let mut optional_subscriptions = std::collections::BTreeSet::new();
        let mut attempted_http_keys = std::collections::HashSet::new();
        let mut ready = Vec::with_capacity(MAX_MULTI_HOP_READY_PER_CYCLE);
        let max_rounds = self
            .engine
            .strategy
            .max_discovery_rounds
            .clamp(1, MAX_MULTI_HOP_DEPENDENCY_ROUNDS);

        let mut dependency_rounds = 0usize;
        let mut http_batches = 0usize;
        let mut http_keys_requested = 0usize;
        let mut http_accounts_returned = 0usize;
        let mut http_accounts_missing = 0usize;
        let mut http_fetch_errors = 0usize;
        let mut http_apply_errors = 0usize;
        let mut bootstrap_missing_routes = 0usize;
        let mut snapshot_rejects = 0usize;
        let mut route_mismatches = 0usize;
        let mut discovery_errors = 0usize;
        let mut dependency_non_convergence = 0usize;

        for hydration_round in 0..=max_rounds {
            dependency_rounds = dependency_rounds.saturating_add(1);
            let mut missing_required_this_round = std::collections::BTreeSet::new();
            let mut missing_optional_this_round = std::collections::BTreeSet::new();
            let mut round_ready = Vec::with_capacity(MAX_MULTI_HOP_READY_PER_CYCLE);

            for route_index in &route_indices {
                let Some(route) = routes.get(*route_index) else {
                    continue;
                };
                let bootstrap_keys = Self::multi_hop_bootstrap_keys(route);
                for key in &bootstrap_keys {
                    if self.feed.is_subscribed(key) {
                        active_route_keys.insert(*key);
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }
                let missing_bootstrap: Vec<Pubkey> = bootstrap_keys
                    .iter()
                    .filter(|key| self.store.get(key).is_none())
                    .copied()
                    .collect();
                if !missing_bootstrap.is_empty() {
                    bootstrap_missing_routes = bootstrap_missing_routes.saturating_add(1);
                    missing_required_this_round.extend(missing_bootstrap);
                    required_subscriptions.extend(
                        bootstrap_keys
                            .iter()
                            .copied()
                            .filter(|key| !self.is_tracked_key(key)),
                    );
                    continue;
                }

                let bootstrap_view = match self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
                    Ok(view) => view,
                    Err(err) => {
                        snapshot_rejects = snapshot_rejects.saturating_add(1);
                        let err_text = err.to_string();
                        let classified = arb_errors::classify_rejection_text(&err_text);
                        if snapshot_rejects <= 5 {
                            // Stale/incoherent bootstrap state is an
                            // expected transient while rotating route
                            // slices: the branch below re-fetches the
                            // whole bootstrap set this same hydrate call.
                            if classified.code == "stale_or_incoherent_state" {
                                info!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop bootstrap snapshot deferred for HTTP refetch"
                                );
                            } else {
                                warn!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop bootstrap snapshot rejected"
                                );
                            }
                        }
                        if classified.code == "stale_or_incoherent_state" {
                            // Existing cached keys are separated across slots; re-fetch the
                            // entire bootstrap set together in one HTTP batch so it can
                            // converge to a coherent snapshot instead of staying stuck.
                            missing_required_this_round.extend(bootstrap_keys.iter().copied());
                        }
                        required_subscriptions.extend(
                            bootstrap_keys
                                .iter()
                                .copied()
                                .filter(|key| !self.is_tracked_key(key)),
                        );
                        continue;
                    }
                };
                if !self.route_matches_snapshot(route, &bootstrap_view) {
                    route_mismatches = route_mismatches.saturating_add(1);
                    continue;
                }

                let mut discovered = match self.engine.discover_route_keys(route, &bootstrap_view) {
                    Ok(keys) => keys,
                    Err(err) => {
                        discovery_errors = discovery_errors.saturating_add(1);
                        if discovery_errors <= 5 {
                            let classified = arb_errors::classify_rejection_text(&err.to_string());
                            if classified.code == "insufficient_bin_array_coverage" {
                                info!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop route key discovery skipped (pool has no bin-array liquidity in range)"
                                );
                            } else {
                                warn!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop route key discovery failed"
                                );
                            }
                        }
                        continue;
                    }
                };
                for key in discovered.required.iter().chain(discovered.optional.iter()) {
                    if self.feed.is_subscribed(key) {
                        active_route_keys.insert(*key);
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }

                let mut converged = false;
                let mut waiting_on_required_accounts = false;
                for _ in 0..max_rounds {
                    let missing_required: Vec<Pubkey> = discovered
                        .required
                        .iter()
                        .filter(|key| self.store.get(key).is_none())
                        .copied()
                        .collect();
                    missing_required_this_round.extend(missing_required.iter().copied());

                    let missing_optional: Vec<Pubkey> = discovered
                        .optional
                        .iter()
                        .filter(|key| self.store.get(key).is_none())
                        .copied()
                        .collect();
                    missing_optional_this_round.extend(missing_optional.iter().copied());

                    if !missing_required.is_empty() {
                        waiting_on_required_accounts = true;
                        break;
                    }

                    // Optional accounts the quote walk may require (e.g.
                    // CLMM tick arrays) must be fetched before the route
                    // can converge; ones already attempted this cycle and
                    // absent on-chain stay genuinely optional. Without
                    // this gate routes converged with missing tick arrays
                    // and every sizing quote failed on a missing snapshot.
                    if missing_optional
                        .iter()
                        .any(|key| !attempted_http_keys.contains(key))
                    {
                        waiting_on_required_accounts = true;
                        break;
                    }

                    for key in discovered.required.iter().chain(discovered.optional.iter()) {
                        if self.feed.is_subscribed(key) {
                            active_route_keys.insert(*key);
                            self.subscription_last_used_cycle.insert(*key, cycle);
                        }
                    }

                    let mut view_keys = bootstrap_keys.clone();
                    view_keys.extend(discovered.required.iter().copied());
                    view_keys.extend(
                        discovered
                            .optional
                            .iter()
                            .filter(|key| self.store.get(key).is_some())
                            .copied(),
                    );
                    view_keys.sort_unstable();
                    view_keys.dedup();

                    let next_view = match self.engine.bundle_keys(&view_keys, &[], clock) {
                        Ok(view) => view,
                        Err(err) => {
                            snapshot_rejects = snapshot_rejects.saturating_add(1);
                            if snapshot_rejects <= 5 {
                                let classified =
                                    arb_errors::classify_rejection_text(&err.to_string());
                                if classified.code == "stale_or_incoherent_state" {
                                    info!(
                                        loan_mint = %route.loan_mint,
                                        flash_reserve = %route.flash_reserve,
                                        hops = route.hops.len(),
                                        stage = classified.stage.as_str(),
                                        code = classified.code,
                                        error = %err,
                                        "multi-hop converged snapshot deferred for refetch"
                                    );
                                } else {
                                    warn!(
                                        loan_mint = %route.loan_mint,
                                        flash_reserve = %route.flash_reserve,
                                        hops = route.hops.len(),
                                        stage = classified.stage.as_str(),
                                        code = classified.code,
                                        error = %err,
                                        "multi-hop converged snapshot rejected"
                                    );
                                }
                            }
                            break;
                        }
                    };
                    let next_discovered = match self.engine.discover_route_keys(route, &next_view) {
                        Ok(keys) => keys,
                        Err(err) => {
                            discovery_errors = discovery_errors.saturating_add(1);
                            if discovery_errors <= 5 {
                                let classified =
                                    arb_errors::classify_rejection_text(&err.to_string());
                                warn!(
                                    loan_mint = %route.loan_mint,
                                    flash_reserve = %route.flash_reserve,
                                    hops = route.hops.len(),
                                    stage = classified.stage.as_str(),
                                    code = classified.code,
                                    error = %err,
                                    "multi-hop converged key discovery failed"
                                );
                            }
                            break;
                        }
                    };
                    if next_discovered == discovered {
                        converged = true;
                        break;
                    }
                    discovered = next_discovered;
                }

                if converged {
                    let mut deps: HashSet<Pubkey> =
                        Self::multi_hop_bootstrap_keys(route).into_iter().collect();
                    deps.extend(discovered.required.iter().copied());
                    deps.extend(discovered.optional.iter().copied());
                    multi_hop_route_deps_registry()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .entry(self.feed_coalescer_key())
                        .or_default()
                        .insert(RouteIdentity::from_route(route), deps);
                    if round_ready.len() < MAX_MULTI_HOP_READY_PER_CYCLE {
                        round_ready.push(route.clone());
                    }
                } else if !waiting_on_required_accounts {
                    dependency_non_convergence = dependency_non_convergence.saturating_add(1);
                }
            }

            required_subscriptions.extend(missing_required_this_round.iter().copied());
            optional_subscriptions.extend(missing_optional_this_round.iter().copied());

            ready = round_ready;

            // The final pass re-evaluates the last HTTP batch but does not
            // start another request wave. Required keys are always prioritized.
            if hydration_round == max_rounds {
                break;
            }
            let missing_required: std::collections::BTreeSet<Pubkey> = missing_required_this_round
                .into_iter()
                .filter(|key| self.store.get(key).is_none())
                .collect();
            let missing_optional: std::collections::BTreeSet<Pubkey> = missing_optional_this_round
                .into_iter()
                .filter(|key| self.store.get(key).is_none())
                .collect();
            let http_batch = bounded_multi_hop_http_batch(
                &missing_required,
                &missing_optional,
                &attempted_http_keys,
                MAX_MULTI_HOP_HTTP_HYDRATE_KEYS_PER_CYCLE,
            );
            if http_batch.is_empty() {
                break;
            }

            http_batches = http_batches.saturating_add(1);
            http_keys_requested = http_keys_requested.saturating_add(http_batch.len());
            match self.fetcher.fetch_accounts(&http_batch) {
                Ok(snapshots) => {
                    // Only successful fetches count as attempted: a
                    // transport failure must not mark keys as fetched-
                    // but-absent for the convergence gate above.
                    for key in &http_batch {
                        attempted_http_keys.insert(*key);
                    }
                    let updates: Vec<AccountUpdate> = snapshots
                        .into_iter()
                        .map(|snapshot| AccountUpdate {
                            pubkey: snapshot.pubkey,
                            owner: snapshot.owner,
                            data: snapshot.data,
                            slot: snapshot.slot.0,
                            write_version: self
                                .write_version_counter
                                .fetch_add(1, Ordering::SeqCst)
                                .saturating_add(1),
                            provider: snapshot.provider,
                            received_at_ns: snapshot.received_at_ns,
                        })
                        .collect();
                    let returned = updates.len();
                    http_accounts_returned = http_accounts_returned.saturating_add(returned);
                    http_accounts_missing = http_accounts_missing
                        .saturating_add(http_batch.len().saturating_sub(returned));

                    if !updates.is_empty() {
                        if let Err(err) = self.store.apply_batch(updates) {
                            http_apply_errors = http_apply_errors.saturating_add(1);
                            warn!(
                                error = %err,
                                requested = http_batch.len(),
                                returned,
                                "multi-hop HTTP hydration rejected by the coherent account store"
                            );
                            ready.clear();
                            break;
                        }
                        // Hydrated keys must become tracked/confirmed
                        // immediately: otherwise `bundle_live` rejects
                        // every bootstrap/converged view (keys absent
                        // from the observed set) and quoting falls back
                        // to the zero-skew bundle over mixed-age slots.
                        // Optional-origin keys (tick/bin arrays, bitmap
                        // extensions that may not exist on-chain) are
                        // registered optional so snapshot rebuilds do
                        // not treat never-initialized PDAs as required.
                        self.track_keys(&http_batch);
                        for key in &http_batch {
                            if missing_optional.contains(key) && !missing_required.contains(key) {
                                self.optional_keys.insert(*key);
                            }
                        }
                        // The batch advanced the store head past the
                        // Clock sysvar; re-fetch it alone, last, so
                        // clock_slot == head_slot for `bundle_live`.
                        if let Err(err) =
                            self.apply_fetched_accounts(&[solana_sdk::sysvar::clock::ID])
                        {
                            warn!(
                                error = %err,
                                "clock refetch after hydration failed; keeping previous cycle clock"
                            );
                        }
                        if let Ok(fresh_clock) = self.clock_from_store() {
                            clock = fresh_clock;
                        }
                    }

                    // A zero-return batch usually means the requested
                    // optional accounts do not exist on-chain (e.g.
                    // uninitialized bitmap extensions/support PDAs).
                    // They are now marked attempted, so the next round
                    // can converge past them; required accounts that
                    // stay missing keep the route unresolved for the
                    // WebSocket fallback below. Rounds are bounded and
                    // an empty follow-up batch still terminates the loop.
                    let _ = returned;
                }
                Err(err) => {
                    http_fetch_errors = http_fetch_errors.saturating_add(1);
                    warn!(
                        error = %err,
                        requested = http_batch.len(),
                        "multi-hop HTTP dependency hydration failed; falling back to WebSocket"
                    );
                    break;
                }
            }
        }

        // The next cycle continues from the first route not fully scanned.
        self.multi_hop_route_cursor = (start + scanned_routes) % routes.len();

        let unresolved_required: Vec<Pubkey> = required_subscriptions
            .iter()
            .filter(|key| !self.is_tracked_key(key) || self.store.get(key).is_none())
            .copied()
            .collect();
        let unresolved_optional: Vec<Pubkey> = optional_subscriptions
            .iter()
            .filter(|key| !self.is_tracked_key(key) || self.store.get(key).is_none())
            .copied()
            .collect();

        let mut requested = Vec::with_capacity(MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE);
        for key in &unresolved_required {
            if requested.len() >= MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE {
                break;
            }
            if !self.is_tracked_key(key) {
                requested.push(*key);
            }
        }
        for key in &unresolved_optional {
            if requested.len() >= MAX_MULTI_HOP_NEW_SUBSCRIPTIONS_PER_CYCLE {
                break;
            }
            if !self.is_tracked_key(key) && !requested.contains(key) {
                requested.push(*key);
            }
        }

        let fresh = self.admit_multi_hop_subscriptions(requested, &active_route_keys, cycle);
        if !fresh.is_empty() {
            match self.feed.subscribe(&fresh) {
                Ok(()) => {
                    self.track_keys(&fresh);
                    for key in &fresh {
                        self.subscription_last_used_cycle.insert(*key, cycle);
                    }
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        requested = fresh.len(),
                        "failed to subscribe to unresolved multi-hop dependencies after HTTP hydration"
                    );
                }
            }
        }

        info!(
            routes_available = routes.len(),
            routes_scanned = scanned_routes,
            routes_ready = ready.len(),
            dependency_rounds,
            max_dependency_rounds = max_rounds,
            max_http_hydration_batches = max_rounds,
            http_batch_limit = MAX_MULTI_HOP_HTTP_HYDRATE_KEYS_PER_CYCLE,
            http_batches,
            http_keys_requested,
            http_accounts_returned,
            http_accounts_missing,
            http_fetch_errors,
            http_apply_errors,
            bootstrap_missing_routes,
            unresolved_required_accounts = unresolved_required.len(),
            unresolved_optional_accounts = unresolved_optional.len(),
            ws_subscriptions_added = fresh.len(),
            snapshot_rejects,
            route_mismatches,
            discovery_errors,
            dependency_non_convergence,
            "multi-hop dependency hydration funnel"
        );

        ready
    }

    /// Batch-check every loan/intermediate ATA needed by a multi-hop route.
    /// Existing accounts are verified; missing accounts are initialized
    /// idempotently in the composed transaction. Invalid accounts fail closed.
    fn validate_multi_hop_token_accounts(
        &self,
        wallet: &Pubkey,
        expected: &[(Pubkey, Pubkey, Pubkey)],
    ) -> ArbResult<(
        Vec<solana_sdk::instruction::Instruction>,
        Vec<TemporaryTokenAccount>,
    )> {
        let by_key = resolve_wallet_token_accounts_with_cache(
            wallet,
            &[expected],
            &self.store,
            &self.ata_inventory,
            &self.fetcher,
        )?;
        let (setup, temporary) = validate_wallet_token_account_set(wallet, expected, &by_key)?;
        self.ata_inventory
            .ensure_setup_funded(&setup)
            .map_err(ArbError::Protocol)?;
        Ok((setup, temporary))
    }

    fn build_multi_hop_accounts(
        &self,
        route: &MultiHopRoute,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<MultiHopFlashArbAccounts> {
        let view = self.engine.build_route_view(route, clock)?;
        let owner_of = |mint: &Pubkey| -> ArbResult<Pubkey> {
            view.get(mint)
                .map(|snapshot| snapshot.owner)
                .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mint.to_string())))
        };
        let loan_program = owner_of(&route.loan_mint)?;
        let user_loan_ata = derive_ata(wallet, &route.loan_mint, &loan_program);
        let mut intermediate_atas = Vec::with_capacity(route.hops.len().saturating_sub(1));
        let mut expected = vec![(user_loan_ata, route.loan_mint, loan_program)];
        for hop in &route.hops[..route.hops.len().saturating_sub(1)] {
            let mint = hop.direction.output_mint;
            let program = owner_of(&mint)?;
            let ata = derive_ata(wallet, &mint, &program);
            intermediate_atas.push(ata);
            expected.push((ata, mint, program));
        }
        let (ata_setup_instructions, temporary_token_accounts) =
            self.validate_multi_hop_token_accounts(wallet, &expected)?;
        Ok(MultiHopFlashArbAccounts {
            user: *wallet,
            user_loan_ata,
            intermediate_atas,
            ata_setup_instructions,
            temporary_token_accounts,
        })
    }

    /// Discovers and evaluates live multi-hop routes across all configured
    /// loop pools. Returns whether the stage produced a soft error. Routes of
    /// 2 hops are skipped: they duplicate the configured 2-pool loops.
    /// Routes of 3 to 6 hops are evaluated and may be submitted on this cycle.
    #[allow(clippy::too_many_arguments)]
    fn run_multi_hop_stage(
        &mut self,
        loops: &[ArbLoop],
        clock: ClockContext,
        wallet: &Pubkey,
        blockhash: &BlockhashContext,
        block_height: u64,
        dirty_keys: &HashSet<Pubkey>,
        all_dirty: bool,
    ) -> ArbResult<bool> {
        let mut graph_pools = 0usize;
        let mut reserve_start_count = 0usize;
        let routes_from_cache = self.cached_multi_hop_routes.is_some();
        let routes = if let Some(cached) = &self.cached_multi_hop_routes {
            cached.clone()
        } else {
            let graph = match self.build_route_graph(loops, clock) {
                Ok(graph) => graph,
                Err(err) => {
                    warn!(error = %err, "multi-hop graph build failed");
                    return Ok(true);
                }
            };
            graph_pools = graph.pool_count();
            if graph_pools < 3 {
                return Ok(false);
            }
            let effective_max_hops = std::env::var("BOT_MULTI_HOP_MAX_HOPS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(if self.pool_universe.len() > 256 {
                    3
                } else {
                    MAX_ROUTE_HOPS
                })
                .clamp(2, MAX_ROUTE_HOPS);
            let mut mint_rank: std::collections::HashMap<Pubkey, u128> =
                std::collections::HashMap::new();
            for pool in &self.pool_universe {
                *mint_rank.entry(pool.mint_x).or_insert(0) = mint_rank
                    .get(&pool.mint_x)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(pool.rank);
                *mint_rank.entry(pool.mint_y).or_insert(0) = mint_rank
                    .get(&pool.mint_y)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(pool.rank);
            }
            let mut starts: Vec<(Pubkey, Pubkey)> = if !self.flash_reserves.is_empty() {
                self.flash_reserves
                    .iter()
                    .map(|reserve| (reserve.key, reserve.mint))
                    .collect()
            } else {
                loops
                    .iter()
                    .map(|loop_def| (loop_def.flash_reserve, loop_def.loan_mint))
                    .collect()
            };
            starts.sort_unstable();
            starts.dedup();
            // Search highest-liquidity loan mints first (and WSOL first on ties) so
            // long-tail mints cannot monopolize the discovery budget.
            starts.sort_by(|a, b| {
                let ra = mint_rank.get(&a.1).copied().unwrap_or(0);
                let rb = mint_rank.get(&b.1).copied().unwrap_or(0);
                rb.cmp(&ra)
                    .then_with(|| (b.1 == WSOL_MINT).cmp(&(a.1 == WSOL_MINT)))
                    .then_with(|| a.cmp(b))
            });
            reserve_start_count = starts.len();
            let discovery_started = Instant::now();
            let mut discovered_routes: Vec<MultiHopRoute> = Vec::new();
            let mut seen_routes: std::collections::HashSet<RouteIdentity> =
                std::collections::HashSet::new();
            for (start_idx, (flash_reserve, loan_mint)) in starts.into_iter().enumerate() {
                if start_idx & 0x07 == 0 {
                    self.relieve_feed_pressure();
                }
                if start_idx > 0 && discovery_started.elapsed() >= Duration::from_secs(2) {
                    debug!(
                        starts_scanned = start_idx,
                        candidate_routes = discovered_routes.len(),
                        "multi-hop cycle discovery budget reached; using discovered routes"
                    );
                    break;
                }
                for route in graph.discover_cycles(
                    flash_reserve,
                    loan_mint,
                    effective_max_hops,
                    MAX_MULTI_HOP_ROUTES_PER_LOOP,
                ) {
                    if route.hops.len() < 3 {
                        continue;
                    }
                    // Route identity is directional and ordered. The reserve is
                    // part of identity because two Kamino reserves for the same
                    // mint may have different fees or available liquidity.
                    if seen_routes.insert(RouteIdentity::from_route(&route)) {
                        discovered_routes.push(route);
                        if discovered_routes.len() >= MAX_MULTI_HOP_CANDIDATES {
                            break;
                        }
                    }
                }
                if discovered_routes.len() >= MAX_MULTI_HOP_CANDIDATES {
                    break;
                }
            }
            if !self.pool_universe.is_empty() {
                self.cached_multi_hop_routes = Some(discovered_routes.clone());
            }
            discovered_routes
        };
        if routes.is_empty() {
            debug!(
                graph_pools,
                reserve_starts = reserve_start_count,
                "route graph contained no supported 3..=6 hop cycles"
            );
            return Ok(false);
        }

        let multi_hop_full_sweep = all_dirty
            || !routes_from_cache
            || routes.len() <= 8
            || self.cycle_sweep_counter % MULTI_HOP_FULL_SWEEP_INTERVAL == 1;
        let active_routes = if multi_hop_full_sweep {
            routes
        } else {
            let route_deps = multi_hop_route_deps_registry()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&self.feed_coalescer_key())
                .cloned()
                .unwrap_or_default();
            let filtered = filter_multi_hop_routes_by_dirty_keys(&routes, dirty_keys, &route_deps);
            if filtered.is_empty() {
                debug!(
                    cached_routes = routes.len(),
                    dirty_keys = dirty_keys.len(),
                    "skipping multi-hop stage: no cached multi-hop routes affected by WS dirty keys"
                );
                return Ok(false);
            }
            filtered
        };

        debug!(
            inventory_pools = self.pool_universe.len(),
            routes_from_cache,
            multi_hop_full_sweep,
            graph_pools,
            reserve_starts = reserve_start_count,
            candidate_routes = active_routes.len(),
            candidate_cap = MAX_MULTI_HOP_CANDIDATES,
            "route universe projected into multi-hop graph"
        );
        let ready_routes = self.hydrate_multi_hop_routes(&active_routes, clock);
        if ready_routes.is_empty() {
            return Ok(false);
        }

        // Hydration may have taken seconds; select against the freshest
        // store clock (oracle freshness and bundle views), not the
        // stage-start snapshot.
        let selection_clock = self.clock_from_store().unwrap_or(clock);
        let gated_routes: Vec<MultiHopRoute> = ready_routes
            .into_iter()
            .filter(|route| {
                match self.filter_gate_check_multi_hop(route, selection_clock, wallet) {
                    Ok(()) => true,
                    Err(reason) => {
                        debug!(
                            loan_mint = %route.loan_mint,
                            flash_reserve = %route.flash_reserve,
                            hops = route.hops.len(),
                            reason = reason.as_str(),
                            "multi-hop route rejected by pool-filter gate"
                        );
                        false
                    }
                }
            })
            .collect();
        if gated_routes.is_empty() {
            return Ok(false);
        }
        let selection_result = self
            .engine
            .select_best_multi_hop_route(&gated_routes, selection_clock);
        let selection_funnel = self.engine.funnel_snapshot();
        info!(
            ready_routes = gated_routes.len(),
            selection_routes_seen = selection_funnel.multi_hop_routes_seen,
            invalid_routes = selection_funnel.multi_hop_invalid_route,
            snapshot_rejects = selection_funnel.multi_hop_view_reject,
            valuation_rejects = selection_funnel.multi_hop_oracle_reject,
            priority_fee_rejects = selection_funnel.multi_hop_priority_fee_reject,
            priority_fee_preselection_bound_lamports =
                selection_funnel.multi_hop_priority_fee_preselection_bound_lamports,
            sizing_rejects = selection_funnel.multi_hop_sizing_reject,
            sizing_candidates_evaluated = selection_funnel.multi_hop_sizing_candidates_evaluated,
            sizing_candidates_infeasible = selection_funnel.multi_hop_sizing_candidates_infeasible,
            tip_convergence_passes = selection_funnel.multi_hop_tip_convergence_passes,
            profit_rejects = selection_funnel.multi_hop_profit_reject,
            selected = selection_funnel.multi_hop_selected,
            selection_elapsed_us = selection_funnel.multi_hop_selection_elapsed_us,
            min_net_profit_raw = self.risk.min_net_profit_raw,
            "multi-hop route selection funnel"
        );
        let selected = match selection_result {
            Ok(Some(route)) => route,
            Ok(None) => return Ok(false),
            Err(err) => return Err(err),
        };

        let mut route_keys: Vec<Pubkey> = vec![selected.flash_reserve, selected.loan_mint];
        for hop in &selected.hops {
            route_keys.push(hop.pool);
            route_keys.push(hop.direction.input_mint);
            route_keys.push(hop.direction.output_mint);
        }
        route_keys.sort_unstable();
        route_keys.dedup();

        let active_route_keys: std::collections::HashSet<Pubkey> =
            route_keys.iter().copied().collect();
        let cycle = self.multi_hop_cycle_count;
        let mut newly_tracked = Vec::new();
        for key in &route_keys {
            if self.feed.is_subscribed(key) {
                self.subscription_last_used_cycle.insert(*key, cycle);
                if !self.is_tracked_key(key) {
                    newly_tracked.push(*key);
                }
            }
        }
        if !newly_tracked.is_empty() {
            self.track_keys(&newly_tracked);
        }

        let requested: Vec<Pubkey> = route_keys
            .iter()
            .filter(|key| !self.feed.is_subscribed(key))
            .copied()
            .collect();
        let fresh =
            self.admit_multi_hop_subscriptions(requested.clone(), &active_route_keys, cycle);
        if fresh.len() != requested.len() {
            warn!(
                requested = requested.len(),
                admitted = fresh.len(),
                "selected multi-hop route deferred because required account subscriptions are at capacity"
            );
            return Ok(false);
        }
        if !fresh.is_empty() {
            if let Err(err) = self.feed.subscribe(&fresh) {
                warn!(error = %err, "failed to subscribe to multi-hop accounts");
                return Ok(true);
            }
            self.track_keys(&fresh);
            for key in &fresh {
                self.subscription_last_used_cycle.insert(*key, cycle);
            }
            debug!(
                count = fresh.len(),
                "subscribed multi-hop accounts; waiting for WebSocket notifications before quoting"
            );
            // Waiting for first notifications is routine progress,
            // not a soft error: Ok(false) keeps it out of
            // consecutive-failure accounting.
            return Ok(false);
        }

        let accounts_clock = self.clock_from_store().unwrap_or(selection_clock);
        let accounts = match self.build_multi_hop_accounts(&selected, accounts_clock, wallet) {
            Ok(accounts) => accounts,
            Err(err) => {
                if is_fatal_state_error(&err) {
                    warn!(error = %err, "state gap during multi-hop account derivation; aborting cycle for full snapshot recovery");
                    self.store.mark_uncertain_external(format!(
                        "state gap during multi-hop account derivation: {err}"
                    ));
                    return Ok(true);
                }
                warn!(error = %err, "multi-hop account derivation failed");
                return Ok(true);
            }
        };

        let started = Instant::now();
        let result =
            self.engine
                .run_once_multi_hop(&selected, clock, &accounts, blockhash, block_height);
        Metrics::observe(
            &self.metrics.evaluation_execution_latency,
            started.elapsed(),
        );
        match result {
            Ok(Some(report)) => {
                let dex_a = self.pool_dex_name(&report.loop_def.pool_a);
                let dex_b = self.pool_dex_name(&report.loop_def.pool_b);
                let hops_summary = selected
                    .hops
                    .iter()
                    .map(|h| {
                        let d = self.pool_dex_name(&h.pool);
                        let p = h.pool.to_string();
                        let short_p = if p.len() > 8 {
                            format!("{}..{}", &p[..4], &p[p.len() - 4..])
                        } else {
                            p
                        };
                        format!("{d}({short_p})")
                    })
                    .collect::<Vec<_>>()
                    .join(" → ");
                let (signature, bundle_id, units_consumed, failure_reason, outcome_str) =
                    outcome_execution_details(&report.outcome);
                if let Ok(mut tg) = self.telegram.lock() {
                    tg.record(crate::telegram::OpportunitySummary {
                        route_kind: format!("Multi-Hop ({} hops)", report.hop_count),
                        dex_a,
                        dex_b,
                        pool_a: report.loop_def.pool_a.to_string(),
                        pool_b: report.loop_def.pool_b.to_string(),
                        hops_summary: Some(hops_summary),
                        hop_quote_summary: Some(
                            report
                                .hop_quotes
                                .iter()
                                .enumerate()
                                .map(|(index, quote)| {
                                    format!(
                                        "Hop {} pool {}: {} -> {} | in={} | out={} | LP/market fee={} {} | protocol fee={} {} | creator fee={} {} ({}) | Token-2022 input fee={} {} | output fee={} {}",
                                        index + 1,
                                        short_key(&quote.pool.to_string()),
                                        short_key(&quote.input_mint.to_string()),
                                        short_key(&quote.output_mint.to_string()),
                                        quote.amount_in_raw,
                                        quote.amount_out_raw,
                                        quote.fee_raw,
                                        short_key(&quote.fee_mint.to_string()),
                                        quote.protocol_fee_raw,
                                        short_key(&quote.fee_mint.to_string()),
                                        quote.creator_fee_raw,
                                        short_key(&quote.creator_fee_mint.to_string()),
                                        if quote.creator_fee_on_output { "output" } else { "input" },
                                        quote.input_transfer_fee_raw,
                                        short_key(&quote.input_mint.to_string()),
                                        quote.output_transfer_fee_raw,
                                        short_key(&quote.output_mint.to_string()),
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                        loan_mint: report.loop_def.loan_mint.to_string(),
                        other_mint: report
                            .hop_quotes
                            .first()
                            .map(|quote| quote.output_mint.to_string()),
                        loan_decimals: known_mint_decimals_fallback(&report.loop_def.loan_mint),
                        other_decimals: report
                            .hop_quotes
                            .first()
                            .and_then(|quote| known_mint_decimals_fallback(&quote.output_mint)),
                        pool_a_price: None,
                        pool_b_price: None,
                        price_unit: None,
                        spread_bps: None,
                        probe_amount_in: None,
                        probe_swap1_out: None,
                        probe_swap2_out: None,
                        borrow_amount: report.loan_amount,
                        flash_fee: Some(report.flash_fee_raw),
                        total_repayment_raw: Some(report.total_repayment_raw),
                        swap1_output: report.hop_quotes.first().map(|quote| quote.amount_out_raw),
                        swap1_fee: report.hop_quotes.first().map(|quote| {
                            quote.fee_raw.saturating_add(quote.protocol_fee_raw)
                        }),
                        swap2_output: report.hop_quotes.last().map(|quote| quote.amount_out_raw),
                        swap2_fee: report.hop_quotes.last().map(|quote| {
                            quote.fee_raw.saturating_add(quote.protocol_fee_raw)
                        }),
                        gross_profit_raw: Some(report.gross_profit_raw),
                        net_profit_raw: Some(report.net_profit_raw),
                        min_required_profit_raw: report.min_required_profit_raw,
                        network_fee_lamports: report
                            .cost_lamports
                            .saturating_sub(report.priority_fee_lamports)
                            .saturating_sub(report.tip_lamports),
                        priority_fee_lamports: report.priority_fee_lamports,
                        tip_lamports: report.tip_lamports,
                        expected_p_land_bps: Some(report.expected_p_land_bps),
                        measured_cu_limit: Some(report.measured_cu_limit),
                        units_consumed,
                        quote_slot: Some(clock.slot.0),
                        signature,
                        bundle_id,
                        stage: "MultiHop".to_string(),
                        decision: "executed".to_string(),
                        outcome: outcome_str,
                        failure_reason,
                    });
                }
                log_cycle_report(&report, &self.audit);
                Metrics::inc(&self.metrics.opportunities);
                Metrics::inc(&self.metrics.simulations_ok);
                Metrics::set(
                    &self.metrics.priority_fee_lamports,
                    report
                        .priority_fee_lamports
                        .saturating_add(report.tip_lamports),
                );
                Metrics::set_i64(
                    &self.metrics.net_profit_raw,
                    saturating_i128_to_i64(report.net_profit_raw),
                );
                Metrics::observe(
                    &self.metrics.compose_simulate_latency,
                    std::time::Duration::from_nanos(report.compose_simulate_elapsed_ns),
                );
                if matches!(
                    &report.outcome,
                    arb_executor::ExecutionOutcome::Submitted { .. }
                        | arb_executor::ExecutionOutcome::BundleSubmitted { .. }
                ) {
                    Metrics::observe(
                        &self.metrics.sign_send_latency,
                        std::time::Duration::from_nanos(report.sign_send_elapsed_ns),
                    );
                }
                self.queue_pending(&report)?;
                self.note_live_submit(&report.outcome);
            }
            Ok(None) => {
                let execution_funnel = self.engine.funnel_snapshot();
                if execution_funnel.multi_hop_post_measured_profit_reject > 0 {
                    warn!(
                        measured_profit_floor_rejects =
                            execution_funnel.multi_hop_post_measured_profit_reject,
                        "multi-hop route failed final measured-CU profitability admission"
                    );
                } else {
                    debug!("no profitable multi-hop route this cycle");
                }
            }
            Err(err) => return Err(err),
        }
        Ok(false)
    }

    /// Builds the transaction-level account set for one loop from the stored
    /// view: the wallet plus its associated token accounts for the loan and
    /// mid mints, each derived under the mint's owning token program.
    /// Runs ready loops one at a time and stops after the live-submit budget is spent.
    fn execute_loops_until_budget(
        &mut self,
        ready_loops: Vec<(ArbLoop, FlashArbAccounts)>,
        clock: ClockContext,
        blockhash: &BlockhashContext,
        block_height: u64,
    ) -> Vec<(ArbLoop, ArbResult<RunOnceResult>, Duration)> {
        let mut collected = Vec::with_capacity(ready_loops.len());
        for (loop_def, accounts) in ready_loops {
            if !self.live_submit_budget.allows_execution() {
                info!("live submit budget exhausted; remaining loops will not execute");
                break;
            }
            let started = Instant::now();
            let res = self
                .engine
                .run_once(&loop_def, clock, &accounts, blockhash, block_height);
            let outcome = match res.as_ref() {
                Ok(run) => run.report.as_ref().map(|report| report.outcome.clone()),
                Err(_) => None,
            };
            let exhausted = outcome.is_some_and(|outcome| self.note_live_submit(&outcome));
            collected.push((loop_def, res, started.elapsed()));
            if exhausted {
                break;
            }
        }
        collected
    }

    /// Counts a live signature and engages the kill switch when the budget is spent.
    /// Returns true only for the submission that exhausts a finite budget.
    fn note_live_submit(&mut self, outcome: &arb_executor::ExecutionOutcome) -> bool {
        let exhausted = self.live_submit_budget.observe(outcome);
        if exhausted {
            if let Some(signature) = crate::live_submit::live_submit_signature(outcome) {
                info!(
                    signature,
                    used = self.live_submit_budget.used(),
                    "live submit budget exhausted; kill switch engaged"
                );
            }
            self.kill_switch.engage("max live submits reached");
            self.budget_exhausted_at.get_or_insert_with(Instant::now);
        }
        exhausted
    }

    /// Diagnostic for incoherent-bundle failures: dump each key's stored
    /// slot/provider so stale keys (not refreshed by the latest fetch
    /// round) are identifiable from logs alone.
    fn log_snapshot_slots(&self, keys: &[Pubkey], context: &str) {
        let mut present: Vec<(u64, String)> = Vec::new();
        let mut missing = 0usize;
        for key in keys {
            match self.store.get(key) {
                Some(snap) => present.push((snap.slot.0, format!("{key}:{}", snap.provider.0))),
                None => missing += 1,
            }
        }
        present.sort();
        let (min_slot, max_slot) = present
            .first()
            .map(|(lo, _)| (*lo, present.last().map(|(hi, _)| *hi).unwrap_or(*lo)))
            .unwrap_or((0, 0));
        let oldest: Vec<String> = present
            .iter()
            .take(5)
            .map(|(slot, label)| format!("{label}@{slot}"))
            .collect();
        warn!(
            context,
            keys = keys.len(),
            present = present.len(),
            missing,
            min_slot,
            max_slot,
            spread = max_slot.saturating_sub(min_slot),
            oldest = %oldest.join(" "),
            "snapshot slots at bundle failure"
        );
    }

    fn apply_fetched_accounts(&self, keys: &[Pubkey]) -> ArbResult<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let snapshots = self.fetcher.fetch_accounts(keys)?;
        let mut hydrated = 0usize;
        for snapshot in snapshots {
            let update = AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: self.write_version_counter.fetch_add(1, Ordering::SeqCst) + 1,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            };
            let pubkey = update.pubkey;
            match self.store.apply(update) {
                Ok(()) => hydrated += 1,
                Err(err) => warn!(
                    pubkey = %pubkey,
                    error = %err,
                    "fetched account rejected by store; keeping existing snapshot"
                ),
            }
        }
        Ok(hydrated)
    }

    /// Rebuild one loop from a single HTTP snapshot after the WebSocket store
    /// mixed slots. Quoting still requires the rebuilt bundle to be coherent.
    fn rebuild_loop_accounts_from_http(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<LoopAccountBuild> {
        let bootstrap_keys = [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ];
        let mut initial_keys = bootstrap_keys.to_vec();
        initial_keys.push(solana_sdk::sysvar::clock::ID);
        initial_keys.sort_unstable();
        initial_keys.dedup();
        self.apply_fetched_accounts(&initial_keys)?;
        // The fetch above included the Clock sysvar at a fresh RPC slot;
        // quote against that slot, not the (by now stale) cycle clock.
        let clock = self.clock_from_store().unwrap_or(clock);
        let bootstrap = match self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
            Ok(view) => view,
            Err(err) => {
                self.log_snapshot_slots(&bootstrap_keys, "bootstrap bundle incoherent");
                return Err(err);
            }
        };
        let mut discovered = self.engine.discover_keys(loop_def, &bootstrap)?;
        for _ in 0..4 {
            let mut keys = bootstrap_keys.to_vec();
            keys.push(solana_sdk::sysvar::clock::ID);
            keys.extend(discovered.required.iter().copied());
            keys.extend(discovered.optional.iter().copied());
            keys.sort_unstable();
            keys.dedup();
            self.apply_fetched_accounts(&keys)?;
            let clock = self.clock_from_store().unwrap_or(clock);
            let mut required_with_bootstrap = bootstrap_keys.to_vec();
            required_with_bootstrap.extend(discovered.required.iter().copied());
            required_with_bootstrap.sort_unstable();
            required_with_bootstrap.dedup();
            let view = match self
                .engine
                .bundle_keys(&required_with_bootstrap, &[], clock)
            {
                Ok(view) => view,
                Err(err) => {
                    self.log_snapshot_slots(&required_with_bootstrap, "loop bundle incoherent");
                    return Err(err);
                }
            };
            let next = self.engine.discover_keys(loop_def, &view)?;
            if next == discovered {
                // Atomic final fetch: one getMultipleAccounts chunk
                // (<=100 keys) carries a single RPC context slot for
                // every account, so the zero-skew fallback bundle is
                // coherent even though `bundle_live` now rejects
                // HTTP-provider snapshots. Clearing the keys first
                // prevents lagging confirmed fetches from mixing
                // with newer WebSocket snapshots in the store.
                let clock = self.atomic_refresh_accounts(&keys, clock)?;
                return self.build_loop_accounts(loop_def, clock, wallet);
            }
            discovered = next;
        }
        let mut keys = bootstrap_keys.to_vec();
        keys.push(solana_sdk::sysvar::clock::ID);
        keys.extend(discovered.required.iter().copied());
        keys.extend(discovered.optional.iter().copied());
        keys.sort_unstable();
        keys.dedup();
        let clock = self.atomic_refresh_accounts(&keys, clock)?;
        self.build_loop_accounts(loop_def, clock, wallet)
    }

    /// Re-fetch `keys` atomically: when the set fits one
    /// `getMultipleAccounts` chunk (<=100), clear stored snapshots
    /// first so every returned account shares the single RPC context
    /// slot, then apply. Returns the freshest store clock.
    fn atomic_refresh_accounts(
        &self,
        keys: &[Pubkey],
        fallback_clock: ClockContext,
    ) -> ArbResult<ClockContext> {
        if keys.len() <= 100 {
            self.store.remove_many(keys);
        }
        self.apply_fetched_accounts(keys)?;
        Ok(self.clock_from_store().unwrap_or(fallback_clock))
    }

    fn build_loop_accounts(
        &self,
        loop_def: &ArbLoop,
        clock: ClockContext,
        wallet: &Pubkey,
    ) -> ArbResult<LoopAccountBuild> {
        let view = match self.engine.build_view(loop_def, clock) {
            Ok(view) => view,
            Err(err) => {
                // Identify the stale keys poisoning this loop's bundle:
                // dump stored slots for the loop's discovered key set.
                let bootstrap_keys = [
                    loop_def.flash_reserve,
                    loop_def.loan_mint,
                    loop_def.pool_a,
                    loop_def.pool_b,
                ];
                if let Ok(bootstrap) = self.engine.bundle_keys(&bootstrap_keys, &[], clock) {
                    if let Ok(discovered) = self.engine.discover_keys(loop_def, &bootstrap) {
                        let mut keys = discovered.required.clone();
                        keys.extend(discovered.optional.iter().copied());
                        self.log_snapshot_slots(&keys, "build_view bundle incoherent");
                    }
                }
                return Err(err);
            }
        };
        let pair_a = self.engine.dex.pool_mints(&loop_def.pool_a, &view)?;
        let mid_mint = pair_a.other(&loop_def.loan_mint).ok_or_else(|| {
            ArbError::Routing(format!(
                "pool {}: loan mint {} is not a pool side",
                loop_def.pool_a, loop_def.loan_mint
            ))
        })?;
        let loan_program = view
            .get(&loop_def.loan_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| {
                ArbError::State(StateError::MissingSnapshot(loop_def.loan_mint.to_string()))
            })?;
        let mid_program = view
            .get(&mid_mint)
            .map(|snapshot| snapshot.owner)
            .ok_or_else(|| ArbError::State(StateError::MissingSnapshot(mid_mint.to_string())))?;
        let user_loan_ata = derive_ata(wallet, &loop_def.loan_mint, &loan_program);
        let user_mid_ata = derive_ata(wallet, &mid_mint, &mid_program);
        Ok((
            FlashArbAccounts {
                user: *wallet,
                user_loan_ata,
                user_mid_ata,
                ata_setup_instructions: Vec::new(),
                temporary_token_accounts: Vec::new(),
            },
            vec![
                (user_loan_ata, loop_def.loan_mint, loan_program),
                (user_mid_ata, mid_mint, mid_program),
            ],
        ))
    }
}

#[cfg(test)]
mod route_universe_graph_tests {
    use super::*;

    #[test]
    fn multi_hop_http_hydration_prioritizes_required_and_deduplicates_keys() {
        let required_a = Pubkey::new_unique();
        let required_b = Pubkey::new_unique();
        let optional_a = Pubkey::new_unique();
        let required = [required_a, required_b].into_iter().collect();
        let optional = [required_a, optional_a].into_iter().collect();
        let attempted = [required_b].into_iter().collect();

        let batch = bounded_multi_hop_http_batch(&required, &optional, &attempted, 2);
        assert_eq!(batch.len(), 2);
        assert!(batch.contains(&required_a));
        assert!(batch.contains(&optional_a));
        assert!(!batch.contains(&required_b));
        assert_eq!(
            batch.iter().copied().collect::<HashSet<_>>().len(),
            batch.len()
        );

        let required_only = bounded_multi_hop_http_batch(&required, &optional, &attempted, 1);
        assert_eq!(required_only, vec![required_a]);
    }

    fn wallet_token_snapshot(
        ata: Pubkey,
        token_program: Pubkey,
        mint: Pubkey,
        wallet: Pubkey,
        state: u8,
    ) -> arb_types::AccountSnapshot {
        let mut data = vec![0u8; 165];
        data[..32].copy_from_slice(mint.as_ref());
        data[32..64].copy_from_slice(wallet.as_ref());
        data[108] = state;
        arb_types::AccountSnapshot {
            pubkey: ata,
            owner: token_program,
            data: std::sync::Arc::from(data.into_boxed_slice()),
            slot: arb_types::Slot(1),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("ata-preflight-test"),
            received_at_ns: arb_types::UnixTimestampNs(0),
        }
    }

    #[test]
    fn wallet_receiving_ata_preflight_checks_owner_mint_and_initialized_state() {
        let wallet = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program = spl_token::ID;
        let ata = derive_ata(&wallet, &mint, &token_program);
        let expected = [(ata, mint, token_program)];
        let valid = wallet_token_snapshot(ata, token_program, mint, wallet, 1);
        let valid_map = [(ata, valid)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &valid_map).is_ok());

        let wrong_mint = wallet_token_snapshot(ata, token_program, Pubkey::new_unique(), wallet, 1);
        let wrong_mint_map = [(ata, wrong_mint)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &wrong_mint_map).is_err());

        let frozen = wallet_token_snapshot(ata, token_program, mint, wallet, 2);
        let frozen_map = [(ata, frozen)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &frozen_map).is_err());

        let missing = std::collections::HashMap::new();
        let (setup, temporary) = validate_wallet_token_account_set(&wallet, &expected, &missing)
            .expect("missing loan ATA should receive an idempotent create instruction");
        assert_eq!(setup.len(), 1);
        assert_eq!(setup[0].data.as_slice(), &[1]);
        assert!(temporary.is_empty(), "loan ATA must remain persistent");

        let mid_mint = Pubkey::new_unique();
        let mid_ata = derive_ata(&wallet, &mid_mint, &token_program);
        let missing_pair = std::collections::HashMap::new();
        let (setup, temporary) = validate_wallet_token_account_set(
            &wallet,
            &[
                (ata, mint, token_program),
                (mid_ata, mid_mint, token_program),
            ],
            &missing_pair,
        )
        .expect("missing loan and intermediate ATAs should be prepared");
        assert_eq!(setup.len(), 2);
        assert_eq!(
            setup[0].data.as_slice(),
            &[1],
            "loan ATA remains idempotent"
        );
        assert_eq!(
            setup[1].data.as_slice(),
            &[0],
            "temporary ATA uses strict create"
        );
        assert_eq!(temporary.len(), 1);
        assert_eq!(temporary[0].address, mid_ata);
        assert_eq!(temporary[0].token_program, spl_token::ID);

        let wrong_program = wallet_token_snapshot(ata, Pubkey::new_unique(), mint, wallet, 1);
        let wrong_program_map = [(ata, wrong_program)].into_iter().collect();
        assert!(validate_wallet_token_account_set(&wallet, &expected, &wrong_program_map).is_err());
    }

    #[test]
    fn every_selected_pool_is_registered_once_in_the_route_graph() {
        let mut inventory = Vec::new();
        for dex_index in 0..4 {
            for rank in 0..600u128 {
                inventory.push(InventoryPool {
                    key: Pubkey::new_unique(),
                    mint_x: Pubkey::new_unique(),
                    mint_y: Pubkey::new_unique(),
                    dex: format!("dex-{dex_index}"),
                    rank,
                });
            }
        }
        // Inventory files can contain duplicate pool rows; selection must
        // eliminate them before graph construction.
        inventory.push(inventory[0].clone());

        let selected = crate::universe::select_route_universe(inventory, 500);
        assert_eq!(selected.len(), 2_000);
        for dex_index in 0..4 {
            assert_eq!(
                selected
                    .iter()
                    .filter(|pool| pool.dex == format!("dex-{dex_index}"))
                    .count(),
                500
            );
        }

        let graph = route_graph_from_inventory(&selected);
        assert_eq!(
            graph.pool_count(),
            selected.len(),
            "every selected inventory pool must contribute exactly one graph pool"
        );
        for pool in &selected {
            assert!(
                graph.edges_from(&pool.mint_x).iter().any(|edge| {
                    edge.pool == pool.key
                        && edge.input_mint == pool.mint_x
                        && edge.output_mint == pool.mint_y
                }),
                "missing X-to-Y graph edge for {}",
                pool.key
            );
            assert!(
                graph.edges_from(&pool.mint_y).iter().any(|edge| {
                    edge.pool == pool.key
                        && edge.input_mint == pool.mint_y
                        && edge.output_mint == pool.mint_x
                }),
                "missing Y-to-X graph edge for {}",
                pool.key
            );
        }
    }

    #[test]
    fn hydration_cursor_advances_only_by_routes_actually_scanned() {
        let route_count = 2_048;
        let mut cursor = 0usize;
        let mut visited = vec![false; route_count];

        for _ in 0..(route_count / 32) {
            let start = cursor;
            let processed = 32; // Simulates the required-subscription budget stopping early.
            for offset in 0..processed {
                visited[(start + offset) % route_count] = true;
            }
            cursor = advance_route_cursor(start, processed, route_count);
        }

        assert!(visited.into_iter().all(|was_visited| was_visited));
        assert_eq!(cursor, 0);
        assert_eq!(advance_route_cursor(17, 0, route_count), 17);
        assert_eq!(advance_route_cursor(17, 32, route_count), 49);
        assert_eq!(advance_route_cursor(17, 128, 64), 17);
        assert_eq!(advance_route_cursor(17, 128, 0), 0);
    }

    #[test]
    fn expired_subscription_lease_candidates_are_lru_and_never_include_protected_or_active_keys() {
        let old_a = Pubkey::new_unique();
        let old_b = Pubkey::new_unique();
        let protected = Pubkey::new_unique();
        let active = Pubkey::new_unique();
        let recently_used = Pubkey::new_unique();
        let already_unsubscribed = Pubkey::new_unique();

        let protected_keys = [protected].into_iter().collect();
        let active_keys = [active].into_iter().collect();
        let subscribed_keys = [old_a, old_b, protected, active, recently_used]
            .into_iter()
            .collect();
        let last_used = [
            (old_a, 2),
            (old_b, 10),
            (protected, 1),
            (active, 3),
            (recently_used, 90),
            (already_unsubscribed, 1),
        ]
        .into_iter()
        .collect();

        let candidates = expired_multi_hop_subscription_candidates(
            &protected_keys,
            &active_keys,
            &subscribed_keys,
            &last_used,
            100,
            MULTI_HOP_SUBSCRIPTION_LEASE_CYCLES,
        );

        assert_eq!(candidates, vec![(2, old_a), (10, old_b)]);
    }

    #[test]
    fn loop_prices_reject_zero_and_scale_decimals_accurately() {
        assert_eq!(
            compute_loop_prices(Some((0, 10)), Some((10, 10)), Some(9), Some(6)),
            (None, None, None)
        );
        assert_eq!(
            compute_loop_prices(Some((10, 0)), Some((10, 10)), Some(9), Some(6)),
            (None, None, None)
        );
        assert_eq!(
            compute_loop_prices(Some((10, 10)), Some((0, 10)), Some(9), Some(6)),
            (None, None, None)
        );

        let (pa, pb, spread) = compute_loop_prices(
            Some((150_000_000, 1_000_000_000)),
            Some((1_002_000_000, 150_000_000)),
            Some(9),
            Some(6),
        );
        let pa = pa.expect("pool a price");
        let pb = pb.expect("pool b price");
        let spread = spread.expect("spread");
        assert!((pa - 150.0).abs() < 1e-9);
        assert!((pb - (150.0 / 1.002)).abs() < 1e-6);
        assert!((spread - 20.0).abs() < 1e-6);
    }

    #[test]
    fn ws_dirty_key_invalidates_only_dependent_loops() {
        // WS -> RouteGraph propagation: a pool/vault/bin-array update must
        // invalidate exactly the loops registered against that key.
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let bin_array = Pubkey::new_unique();
        let index: std::collections::HashMap<Pubkey, Vec<usize>> = [
            (pool_a, vec![0usize, 3]),
            (pool_b, vec![1usize]),
            (bin_array, vec![3usize, 7]),
        ]
        .into_iter()
        .collect();

        let one = affected_loop_indices(&HashSet::from([pool_a]), &index);
        assert_eq!(one, HashSet::from([0usize, 3]));

        let many = affected_loop_indices(&HashSet::from([bin_array, pool_b]), &index);
        assert_eq!(many, HashSet::from([1usize, 3, 7]));

        // Clock-only churn dirties no loop (it fires every slot).
        let clock_only =
            affected_loop_indices(&HashSet::from([solana_sdk::sysvar::clock::ID]), &index);
        assert!(clock_only.is_empty());

        // Unknown keys (not registered to any loop) affect nothing, and an
        // empty dirty set re-evaluates nothing.
        assert!(affected_loop_indices(&HashSet::from([Pubkey::new_unique()]), &index).is_empty());
        assert!(affected_loop_indices(&HashSet::new(), &index).is_empty());
    }

    #[test]
    fn saturating_i128_to_i64_clamps_extremes() {
        assert_eq!(saturating_i128_to_i64(i128::MAX), i64::MAX);
        assert_eq!(saturating_i128_to_i64(i128::MIN), i64::MIN);
        assert_eq!(saturating_i128_to_i64(-42), -42);
    }

    fn feed_update(pubkey: Pubkey, slot: u64, write_version: u64, marker: u8) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner: Pubkey::new_unique(),
            data: Arc::from(vec![marker; 32].into_boxed_slice()),
            slot,
            write_version,
            provider: arb_types::ProviderId::new("ws-test"),
            received_at_ns: arb_types::UnixTimestampNs(slot),
        }
    }

    #[test]
    fn relieve_feed_pressure_coalesces_per_pubkey_and_replays_into_store_and_dirty_keys() {
        let store = AccountStore::new();
        let mut coalescer = BoundedFeedCoalescer::new(8);
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();

        let mut batches = std::collections::VecDeque::from(vec![
            vec![
                FeedEvent::Account(feed_update(pool_a, 10, 1, 1)),
                FeedEvent::Account(feed_update(pool_a, 12, 1, 2)), // newer slot wins
                FeedEvent::Slot { slot: 12 },
            ],
            vec![
                FeedEvent::AccountBatch(vec![
                    feed_update(pool_a, 11, 9, 99), // older slot must NOT overwrite 12
                    feed_update(pool_b, 12, 1, 3),
                ]),
                FeedEvent::Connected {
                    provider: "shard-0".into(),
                },
            ],
        ]);
        drain_feed_into_coalescer(
            |_, _| Ok(batches.pop_front().unwrap_or_default()),
            &mut coalescer,
            &store,
            64,
        );
        assert!(!store.is_uncertain());
        assert_eq!(coalescer.buffered_key_count(), 2);

        let mut dedup = DedupTracker::new();
        let mut dirty_keys = HashSet::new();
        let mut all_loops_dirty = false;
        let mut applied = Vec::new();
        replay_coalesced_events_into_store(
            &mut coalescer,
            &store,
            &mut dedup,
            &mut dirty_keys,
            &mut all_loops_dirty,
            |pk, _, _| applied.push(pk),
        );

        assert!(all_loops_dirty, "Connected barrier marks loops dirty");
        assert_eq!(dirty_keys, HashSet::from([pool_a, pool_b]));
        assert_eq!(applied.len(), 2);
        assert_eq!(store.get(&pool_a).unwrap().data[0], 2);
        assert_eq!(store.get(&pool_b).unwrap().data[0], 3);
    }

    #[test]
    fn relieve_feed_pressure_preserves_disconnect_barrier_and_marks_uncertain_on_overflow() {
        // 1. Disconnected barrier drops pre-gap updates and marks store uncertain on replay.
        let store = AccountStore::new();
        let mut coalescer = BoundedFeedCoalescer::new(8);
        let stale_pool = Pubkey::new_unique();
        let mut batches = std::collections::VecDeque::from(vec![vec![
            FeedEvent::Account(feed_update(stale_pool, 20, 1, 7)),
            FeedEvent::Disconnected {
                provider: "shard-0".into(),
                reason: "eof".into(),
            },
        ]]);
        drain_feed_into_coalescer(
            |_, _| Ok(batches.pop_front().unwrap_or_default()),
            &mut coalescer,
            &store,
            64,
        );
        let mut dedup = DedupTracker::new();
        let mut dirty_keys = HashSet::new();
        let mut all_loops_dirty = false;
        replay_coalesced_events_into_store(
            &mut coalescer,
            &store,
            &mut dedup,
            &mut dirty_keys,
            &mut all_loops_dirty,
            |_, _, _| {},
        );
        assert!(store.is_uncertain());
        assert!(all_loops_dirty);
        assert!(store.get(&stale_pool).is_none());

        // 2. Exceeding bounded capacity marks store uncertain immediately.
        let overflow_store = AccountStore::new();
        let mut small_coalescer = BoundedFeedCoalescer::new(2);
        let mut overflow_batches = std::collections::VecDeque::from(vec![vec![
            FeedEvent::Account(feed_update(Pubkey::new_unique(), 1, 1, 1)),
            FeedEvent::Account(feed_update(Pubkey::new_unique(), 1, 2, 2)),
            FeedEvent::Account(feed_update(Pubkey::new_unique(), 1, 3, 3)),
        ]]);
        drain_feed_into_coalescer(
            |_, _| Ok(overflow_batches.pop_front().unwrap_or_default()),
            &mut small_coalescer,
            &overflow_store,
            64,
        );
        assert!(overflow_store.is_uncertain());
        assert!(small_coalescer.is_empty());
    }

    struct CountingAtaFetcher {
        provider: arb_types::ProviderId,
        calls: std::sync::atomic::AtomicUsize,
        snapshots: HashMap<Pubkey, arb_types::AccountSnapshot>,
    }

    impl AccountFetcher for CountingAtaFetcher {
        fn provider_id(&self) -> &arb_types::ProviderId {
            &self.provider
        }
        fn fetch_clock(&self) -> ArbResult<ClockContext> {
            unreachable!()
        }
        fn fetch_accounts(&self, keys: &[Pubkey]) -> ArbResult<Vec<arb_types::AccountSnapshot>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(keys
                .iter()
                .filter_map(|k| self.snapshots.get(k).cloned())
                .collect())
        }
        fn fetch_clock_and_accounts(
            &self,
            _keys: &[Pubkey],
        ) -> ArbResult<(ClockContext, Vec<arb_types::AccountSnapshot>)> {
            unreachable!()
        }
    }

    #[test]
    fn cached_ata_inventory_skips_http_fetch_until_cache_miss_or_uncertain() {
        let wallet = Pubkey::new_unique();
        let cached_mint = Pubkey::new_unique();
        let missing_mint = Pubkey::new_unique();
        let uncached_mint = Pubkey::new_unique();
        let token_program = spl_token::ID;

        let cached_ata = derive_ata(&wallet, &cached_mint, &token_program);
        let missing_ata = derive_ata(&wallet, &missing_mint, &token_program);
        let uncached_ata = derive_ata(&wallet, &uncached_mint, &token_program);

        let manager =
            crate::ata_inventory::AtaInventoryManager::new(wallet, Vec::new(), Vec::new());
        let cached_snap = wallet_token_snapshot(cached_ata, token_program, cached_mint, wallet, 1);
        manager.observe_snapshots(
            &[
                (cached_ata, cached_mint, token_program),
                (missing_ata, missing_mint, token_program),
            ],
            &HashMap::from([(cached_ata, cached_snap)]),
        );

        let uncached_snap =
            wallet_token_snapshot(uncached_ata, token_program, uncached_mint, wallet, 1);
        let fetcher = CountingAtaFetcher {
            provider: arb_types::ProviderId::new("ata-test"),
            calls: std::sync::atomic::AtomicUsize::new(0),
            snapshots: HashMap::from([(uncached_ata, uncached_snap)]),
        };
        let store = AccountStore::new();

        // Cache hit (existing + known-missing): zero HTTP fetches.
        let cached_only = [
            (cached_ata, cached_mint, token_program),
            (missing_ata, missing_mint, token_program),
        ];
        let resolved = resolve_wallet_token_accounts_with_cache(
            &wallet,
            &[&cached_only],
            &store,
            &manager,
            &fetcher,
        )
        .expect("cached resolve");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 0);
        let (setup, _) =
            validate_wallet_token_account_set(&wallet, &cached_only, &resolved).unwrap();
        assert_eq!(setup.len(), 1, "missing_ata creates idempotent setup");

        // Cache miss on uncached_ata: triggers 1 HTTP fetch and caches it without clobbering cached_ata.
        let with_miss = [
            (cached_ata, cached_mint, token_program),
            (uncached_ata, uncached_mint, token_program),
        ];
        let resolved2 = resolve_wallet_token_accounts_with_cache(
            &wallet,
            &[&with_miss],
            &store,
            &manager,
            &fetcher,
        )
        .expect("miss resolve");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        assert!(resolved2.contains_key(&cached_ata));
        assert!(resolved2.contains_key(&uncached_ata));

        // Second call now hits cache for uncached_ata too (still 1 HTTP call total).
        let _ = resolve_wallet_token_accounts_with_cache(
            &wallet,
            &[&with_miss],
            &store,
            &manager,
            &fetcher,
        )
        .expect("second hit");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);

        // Store uncertain forces HTTP fallback.
        store.mark_uncertain_external("ws gap");
        let _ = resolve_wallet_token_accounts_with_cache(
            &wallet,
            &[&cached_only],
            &store,
            &manager,
            &fetcher,
        )
        .expect("uncertain fallback");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
    }

    type TestPoolEntry = (Pubkey, Pubkey, PoolMechanism, (u128, u128), (u128, u128));

    struct CycleTestDex {
        program: Pubkey,
        pools: HashMap<Pubkey, TestPoolEntry>,
    }

    impl DexAdapter for CycleTestDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn mechanism(&self, pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
            self.pools
                .get(pool)
                .map(|p| p.2)
                .unwrap_or(PoolMechanism::Unknown)
        }
        fn pool_mints(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<arb_types::TokenPair> {
            let (x, y, _, _, _) = self.pools[pool];
            Ok(arb_types::TokenPair { x, y })
        }
        fn discover_account_keys(
            &self,
            pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<arb_protocol_interface::DiscoveredKeys> {
            Ok(arb_protocol_interface::DiscoveredKeys {
                required: vec![self.program, *pool],
                optional: Vec::new(),
            })
        }
        fn depth_profile(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            swap_for_y: SwapForY,
        ) -> Option<arb_protocol_interface::PoolDepth> {
            let (_, _, _, rxy, ryx) = self.pools.get(pool)?;
            let rate = if swap_for_y == SwapForY::X_TO_Y {
                *rxy
            } else {
                *ryx
            };
            Some(arb_protocol_interface::PoolDepth {
                absorbable_input: 100_000_000,
                marginal_rate: rate,
                first_step_depth: 1_000_000,
                step_bps: 10,
            })
        }
        fn quote_exact_in(
            &self,
            pool: &Pubkey,
            view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<arb_protocol_interface::ProtocolQuote> {
            let (_, _, _, rxy, ryx) = self.pools[pool];
            let (rn, rd) = if swap_for_y == SwapForY::X_TO_Y {
                rxy
            } else {
                ryx
            };
            let out =
                u64::try_from(u128::from(amount_in).saturating_mul(rn) / rd).unwrap_or(u64::MAX);
            Ok(arb_protocol_interface::ProtocolQuote {
                amount_out: out,
                consumed_input: amount_in,
                fee: 0,
                fee_mint: Pubkey::default(),
                protocol_fee: 0,
                creator_fee: 0,
                creator_fee_mint: Pubkey::default(),
                creator_fee_on_output: false,
                input_transfer_fee: 0,
                output_transfer_fee: 0,
                execution_price_x64: None,
                spot_price_x64: None,
                price_impact_bps: Some(0),
                next_initialized_tick: None,
                swap_for_y,
                end_bin: None,
                traversed_aux_accounts: Vec::new(),
                required_accounts: Vec::new(),
                provenance: arb_types::QuoteProvenance::from_snapshots(
                    &view.clock,
                    arb_types::UnixTimestampNs(0),
                    Vec::new(),
                ),
            })
        }
        fn build_swap_instruction(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &arb_protocol_interface::ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _in: &Pubkey,
            _out: &Pubkey,
        ) -> ArbResult<solana_sdk::instruction::Instruction> {
            Ok(solana_sdk::instruction::Instruction::new_with_bytes(
                self.program,
                pool.as_ref(),
                Vec::new(),
            ))
        }
    }

    struct CycleTestFlash {
        program: Pubkey,
    }

    impl FlashLoanSource for CycleTestFlash {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<arb_protocol_interface::FlashLoanTerms> {
            unreachable!()
        }
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &arb_protocol_interface::FlashLoanTerms,
            _user: &Pubkey,
            _dest: &Pubkey,
            _repay: &Pubkey,
            _ix: u8,
        ) -> ArbResult<(
            solana_sdk::instruction::Instruction,
            solana_sdk::instruction::Instruction,
        )> {
            unreachable!()
        }
        fn required_accounts(
            &self,
            reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Ok(vec![self.program, *reserve])
        }
        fn flash_fee_fraction(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> Option<(u64, u64)> {
            Some((1, 10_000))
        }
        fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
            Some(100_000_000)
        }
    }

    #[test]
    fn route_graph_from_inventory_populates_real_mechanism_and_rates() {
        let dlmm_pool = Pubkey::new_unique();
        let clmm_pool = Pubkey::new_unique();
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();

        let inventory = vec![
            InventoryPool {
                key: dlmm_pool,
                mint_x: mint_a,
                mint_y: mint_b,
                dex: "Meteora-DLMM".to_string(),
                rank: 100,
            },
            InventoryPool {
                key: clmm_pool,
                mint_x: mint_b,
                mint_y: mint_c,
                dex: "Raydium-CLMM".to_string(),
                rank: 90,
            },
        ];

        // Inventory-only path still resolves real PoolMechanism from DEX names.
        let basic_graph = route_graph_from_inventory(&inventory);
        assert_eq!(
            basic_graph.edges_from(&mint_a)[0].mechanism,
            PoolMechanism::SingleBinLadder
        );
        assert_eq!(
            basic_graph.edges_from(&mint_b)[1].mechanism,
            PoolMechanism::ConcentratedTick
        );

        // View-backed path populates both PoolMechanism and marginal rates.
        let dex_prog = Pubkey::new_unique();
        let dex = CycleTestDex {
            program: dex_prog,
            pools: HashMap::from([
                (
                    dlmm_pool,
                    (
                        mint_a,
                        mint_b,
                        PoolMechanism::SingleBinLadder,
                        (2, 1),
                        (1, 2),
                    ),
                ),
                (
                    clmm_pool,
                    (
                        mint_b,
                        mint_c,
                        PoolMechanism::ConcentratedTick,
                        (3, 2),
                        (2, 3),
                    ),
                ),
            ]),
        };
        let snap = |k: Pubkey| arb_types::AccountSnapshot {
            pubkey: k,
            owner: dex_prog,
            data: Arc::from(&[0u8; 32][..]),
            slot: arb_types::Slot(10),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("test"),
            received_at_ns: arb_types::UnixTimestampNs(0),
        };
        let view = SnapshotView::new(
            ClockContext {
                slot: arb_types::Slot(10),
                epoch: 0,
                unix_timestamp: 1,
            },
            HashMap::from([(dlmm_pool, snap(dlmm_pool)), (clmm_pool, snap(clmm_pool))]),
        );
        let graph = route_graph_from_inventory_with_view(&inventory, &dex, &view);
        let edge_ab = &graph.edges_from(&mint_a)[0];
        assert_eq!(edge_ab.mechanism, PoolMechanism::SingleBinLadder);
        assert_eq!(edge_ab.marginal_rate, Some((2, 1)));
        let edge_ba = graph
            .edges_from(&mint_b)
            .iter()
            .find(|e| e.pool == dlmm_pool)
            .unwrap();
        assert_eq!(edge_ba.marginal_rate, Some((1, 2)));
        let edge_bc = graph
            .edges_from(&mint_b)
            .iter()
            .find(|e| e.pool == clmm_pool)
            .unwrap();
        assert_eq!(edge_bc.mechanism, PoolMechanism::ConcentratedTick);
        assert_eq!(edge_bc.marginal_rate, Some((3, 2)));
    }

    #[test]
    fn multi_hop_dirty_keys_filter_keeps_only_affected_routes_and_ignores_clock() {
        let reserve_1 = Pubkey::new_unique();
        let reserve_2 = Pubkey::new_unique();
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let mint_c = Pubkey::new_unique();
        let pool_1 = Pubkey::new_unique();
        let pool_2 = Pubkey::new_unique();
        let pool_3 = Pubkey::new_unique();
        let pool_4 = Pubkey::new_unique();
        let vault_dep = Pubkey::new_unique();

        let mk_hop = |pool: Pubkey, input: Pubkey, output: Pubkey| RouteHop {
            pool,
            direction: LegDirection {
                swap_for_y: SwapForY::X_TO_Y,
                input_mint: input,
                output_mint: output,
            },
        };
        let route_1 = MultiHopRoute {
            flash_reserve: reserve_1,
            loan_mint: mint_a,
            hops: vec![
                mk_hop(pool_1, mint_a, mint_b),
                mk_hop(pool_2, mint_b, mint_c),
                mk_hop(pool_3, mint_c, mint_a),
            ],
        };
        let route_2 = MultiHopRoute {
            flash_reserve: reserve_2,
            loan_mint: mint_b,
            hops: vec![
                mk_hop(pool_4, mint_b, mint_c),
                mk_hop(pool_2, mint_c, mint_a),
                mk_hop(pool_1, mint_a, mint_b),
            ],
        };
        let route_3 = MultiHopRoute {
            flash_reserve: reserve_2,
            loan_mint: mint_c,
            hops: vec![
                mk_hop(Pubkey::new_unique(), mint_c, mint_b),
                mk_hop(Pubkey::new_unique(), mint_b, mint_a),
                mk_hop(Pubkey::new_unique(), mint_a, mint_c),
            ],
        };
        let routes = vec![route_1.clone(), route_2.clone(), route_3.clone()];
        let deps = HashMap::from([(
            RouteIdentity::from_route(&route_3),
            HashSet::from([vault_dep]),
        )]);

        // Clock-only dirty set selects nothing.
        let clock_only = filter_multi_hop_routes_by_dirty_keys(
            &routes,
            &HashSet::from([solana_sdk::sysvar::clock::ID]),
            &deps,
        );
        assert!(clock_only.is_empty());

        // Pool update selects only routes containing that pool.
        let by_pool =
            filter_multi_hop_routes_by_dirty_keys(&routes, &HashSet::from([pool_3]), &deps);
        assert_eq!(by_pool, vec![route_1]);

        // Discovered dependency (vault/bin array) selects route_3.
        let by_dep =
            filter_multi_hop_routes_by_dirty_keys(&routes, &HashSet::from([vault_dep]), &deps);
        assert_eq!(by_dep, vec![route_3]);
    }

    #[test]
    fn bot_static_and_hot_gate_integration_enforces_token2022_and_degrades_safely_in_shadow() {
        let reserve = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mint_a = arb_pool_filter::config::USDC_MINT;
        let mint_b = arb_pool_filter::config::WSOL_MINT;
        let dex_prog = Pubkey::new_unique();
        let flash_prog = Pubkey::new_unique();
        let t22 = arb_config::pins::token_2022_program_id();

        let dex = CycleTestDex {
            program: dex_prog,
            pools: HashMap::from([
                (
                    pool_a,
                    (
                        mint_a,
                        mint_b,
                        PoolMechanism::ConstantProduct,
                        (10_200, 10_000),
                        (9_800, 10_000),
                    ),
                ),
                (
                    pool_b,
                    (
                        mint_a,
                        mint_b,
                        PoolMechanism::ConstantProduct,
                        (9_800, 10_000),
                        (10_200, 10_000),
                    ),
                ),
            ]),
        };
        let flash = CycleTestFlash {
            program: flash_prog,
        };
        let hops = vec![
            RouteHop {
                pool: pool_a,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: mint_a,
                    output_mint: mint_b,
                },
            },
            RouteHop {
                pool: pool_b,
                direction: LegDirection {
                    swap_for_y: SwapForY::Y_TO_X,
                    input_mint: mint_b,
                    output_mint: mint_a,
                },
            },
        ];

        let mut mint_bytes = vec![0u8; 82];
        mint_bytes[44] = 6;
        mint_bytes[45] = 1;
        let mk_snap = |pk: Pubkey, owner: Pubkey, data: Vec<u8>| arb_types::AccountSnapshot {
            pubkey: pk,
            owner,
            data: Arc::from(data.into_boxed_slice()),
            slot: arb_types::Slot(50),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("test"),
            received_at_ns: arb_types::UnixTimestampNs(0),
        };

        let cfg = FilterConfig {
            kamino_reserves: vec![KaminoReserveAllowlistEntry {
                mint: mint_a,
                reserve,
            }],
            reject_freeze_authority: false,
            min_depth_multiplier: 1,
            network_fee_lamports: 0,
            priority_fee_lamports: 0,
            jito_tip_lamports: 0,
            ..FilterConfig::default()
        };

        // Shadow mode degrades safely when mint/reserve snapshots are missing.
        let empty_view = SnapshotView::new(
            ClockContext {
                slot: arb_types::Slot(50),
                epoch: 0,
                unix_timestamp: 1,
            },
            HashMap::new(),
        );
        assert!(evaluate_bot_route_gates(
            reserve,
            mint_a,
            &hops,
            &[reserve],
            Pubkey::new_unique(),
            &dex,
            &flash,
            &empty_view,
            &cfg,
            true,
            false,
            false,
        )
        .is_ok());
        // LiveSubmit mode fails closed when snapshots are missing.
        assert_eq!(
            evaluate_bot_route_gates(
                reserve,
                mint_a,
                &hops,
                &[reserve],
                Pubkey::new_unique(),
                &dex,
                &flash,
                &empty_view,
                &cfg,
                true,
                false,
                true,
            ),
            Err(RejectReason::NoKaminoReserve)
        );

        // Full view passes when healthy, and rejects PermanentDelegate Token-2022 mint.
        let mut accounts = HashMap::from([
            (pool_a, mk_snap(pool_a, dex_prog, vec![0u8; 32])),
            (pool_b, mk_snap(pool_b, dex_prog, vec![0u8; 32])),
            (reserve, mk_snap(reserve, flash_prog, vec![0u8; 32])),
            (mint_a, mk_snap(mint_a, spl_token::ID, mint_bytes.clone())),
            (mint_b, mk_snap(mint_b, spl_token::ID, mint_bytes)),
        ]);
        let full_view = SnapshotView::new(empty_view.clock, accounts.clone());
        assert!(evaluate_bot_route_gates(
            reserve,
            mint_a,
            &hops,
            &[reserve],
            Pubkey::new_unique(),
            &dex,
            &flash,
            &full_view,
            &cfg,
            true,
            false,
            true,
        )
        .is_ok());

        let mut pd_mint = vec![0u8; 166 + 4 + 32];
        pd_mint[44] = 6;
        pd_mint[45] = 1;
        pd_mint[165] = 1;
        pd_mint[166..168].copy_from_slice(&12u16.to_le_bytes()); // PermanentDelegate
        pd_mint[168..170].copy_from_slice(&32u16.to_le_bytes());
        pd_mint[170..202].copy_from_slice(&Pubkey::new_unique().to_bytes());
        accounts.insert(mint_b, mk_snap(mint_b, t22, pd_mint));
        let bad_view = SnapshotView::new(empty_view.clock, accounts);
        assert_eq!(
            evaluate_bot_route_gates(
                reserve,
                mint_a,
                &hops,
                &[reserve],
                Pubkey::new_unique(),
                &dex,
                &flash,
                &bad_view,
                &cfg,
                true,
                false,
                false,
            ),
            Err(RejectReason::MintUnsafe)
        );
    }
}
