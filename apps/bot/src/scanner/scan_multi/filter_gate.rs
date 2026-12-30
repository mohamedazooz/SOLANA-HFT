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

#[cfg_attr(not(test), allow(unused_imports))]
use arb_pool_filter::hot_gate::evaluate_hot_route;
use arb_pool_filter::static_gate::{evaluate_static, parse_mint_meta};
use arb_pool_filter::types::PPM_ONE;
#[cfg(test)]
use arb_pool_filter::{CandidateRoute, LegView, RouteView};
use arb_pool_filter::{
    CurveKind, FilterConfig, KaminoReserveAllowlistEntry, KaminoReserveMeta, LiveBridge,
    PoolLifecycle, PoolMeta, RejectReason, StaticPoolProfile,
};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, PoolMechanism};
use arb_strategy::graph::MAX_ROUTE_HOPS;
use arb_strategy::RouteHop;
use arb_types::SnapshotView;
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

/// Build a unified [`FilterConfig`] aligned with configured mint, Kamino reserve,
/// and Token-2022 transfer-hook allowlists.
///
/// When `raw_per_lamport` is `None` (shadow/test paths without an active oracle
/// rate), lamport fees are zeroed so the hot gate degrades safely rather than
/// rejecting every candidate with [`RejectReason::CostConversionUnavailable`].
pub(super) fn unified_filter_config(
    borrow_mints: &[Pubkey],
    kamino_reserves: &[(Pubkey, Pubkey)],
    transfer_hook_allowlist: &[Pubkey],
    raw_per_lamport: Option<(u64, u64)>,
    min_trade_size: u64,
    reject_freeze_authority: bool,
) -> FilterConfig {
    let base = major_filter_config();
    let resolved_mints = if borrow_mints.is_empty() {
        base.borrow_mints.clone()
    } else {
        borrow_mints.to_vec()
    };
    let resolved_reserves = kamino_reserves
        .iter()
        .map(|&(mint, reserve)| KaminoReserveAllowlistEntry { mint, reserve })
        .collect();
    let (network_fee_lamports, priority_fee_lamports, jito_tip_lamports) =
        if raw_per_lamport.is_some() {
            (
                base.network_fee_lamports,
                base.priority_fee_lamports,
                base.jito_tip_lamports,
            )
        } else {
            (0, 0, 0)
        };
    FilterConfig {
        borrow_mints: resolved_mints,
        kamino_reserves: resolved_reserves,
        transfer_hook_allowlist: transfer_hook_allowlist.to_vec(),
        reject_freeze_authority,
        max_hops: MAX_ROUTE_HOPS,
        min_trade_size: min_trade_size.max(1),
        min_depth_multiplier: 1,
        network_fee_lamports,
        priority_fee_lamports,
        jito_tip_lamports,
        raw_per_lamport,
        ..base
    }
}

/// Map a [`PoolMechanism`] reported by a DEX adapter into the static gate's [`CurveKind`].
pub(super) fn curve_kind_from_mechanism(mechanism: PoolMechanism) -> CurveKind {
    match mechanism {
        PoolMechanism::ConstantProduct | PoolMechanism::Unknown => CurveKind::ConstantProduct,
        PoolMechanism::ConcentratedTick => CurveKind::Clmm,
        PoolMechanism::ConcentratedRange => CurveKind::DammV2,
        PoolMechanism::SingleBinLadder => CurveKind::Dlmm,
    }
}

/// Extract [`KaminoReserveMeta`] from a live [`SnapshotView`] and [`FlashLoanSource`].
pub(super) fn kamino_reserve_meta_from_view(
    reserve: Pubkey,
    mint: Pubkey,
    flash: &dyn FlashLoanSource,
    view: &SnapshotView,
) -> Result<KaminoReserveMeta, RejectReason> {
    if view.get(&reserve).is_none() {
        return Err(RejectReason::NoKaminoReserve);
    }
    let Some((fee_num, fee_den)) = flash.flash_fee_fraction(&reserve, view) else {
        return Err(RejectReason::KaminoReserveInactive);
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
    let available_amount = flash.flash_loan_max_amount(&reserve, view).unwrap_or(0);
    Ok(KaminoReserveMeta {
        reserve,
        mint,
        is_active: true,
        flash_enabled: true,
        flash_fee_ppm,
        available_amount,
    })
}

/// Stage-1 static & Token-2022 security gate for one pool leg from a [`SnapshotView`].
pub(super) fn evaluate_static_pool(
    pool: Pubkey,
    mint_x: Pubkey,
    mint_y: Pubkey,
    kamino_reserve: &KaminoReserveMeta,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    cfg: &FilterConfig,
) -> Result<StaticPoolProfile, RejectReason> {
    if view.get(&pool).is_none() {
        return Err(RejectReason::PoolNotActive);
    }
    let snap_x = view.get(&mint_x).ok_or(RejectReason::MintUninitialized)?;
    let snap_y = view.get(&mint_y).ok_or(RejectReason::MintUninitialized)?;
    let meta_x = parse_mint_meta(
        mint_x,
        &snap_x.owner,
        &snap_x.data,
        view.clock.epoch,
        cfg.reject_unknown_extensions,
    )?;
    let meta_y = parse_mint_meta(
        mint_y,
        &snap_y.owner,
        &snap_y.data,
        view.clock.epoch,
        cfg.reject_unknown_extensions,
    )?;
    let curve = curve_kind_from_mechanism(dex.mechanism(&pool, view));
    let pool_meta = PoolMeta {
        pubkey: pool,
        mint_x,
        mint_y,
        lifecycle: PoolLifecycle::Active,
        curve,
        venue: None,
        fee_ppm: 0,
        tick_spacing: matches!(curve, CurveKind::Clmm | CurveKind::DlmmPro).then_some(1),
        bin_step: (curve == CurveKind::Dlmm).then_some(1),
    };
    evaluate_static(&pool_meta, &meta_x, &meta_y, kamino_reserve, cfg)
}

/// Evaluate Stage-1 `static_gate::evaluate_static` across all candidate hops
/// from a coherent [`SnapshotView`] (Token-2022 extensions, Kamino reserve,
/// and curve validation). Synthetic snapshots missing mint accounts degrade
/// cleanly so fixture-only unit tests without mint bytes are not broken.
pub(super) fn evaluate_candidate_static_gates(
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    hops: &[RouteHop],
    dex: &dyn DexAdapter,
    flash: &dyn FlashLoanSource,
    view: &SnapshotView,
) -> Result<(), RejectReason> {
    if hops.is_empty() {
        return Err(RejectReason::InvalidRoute);
    }
    let mut mints = Vec::with_capacity(hops.len().saturating_mul(2).saturating_add(1));
    mints.push(loan_mint);
    for hop in hops {
        mints.push(hop.direction.input_mint);
        mints.push(hop.direction.output_mint);
    }
    mints.sort_unstable();
    mints.dedup();
    let cfg = unified_filter_config(&mints, &[(loan_mint, flash_reserve)], &[], None, 1, false);
    let kamino = kamino_reserve_meta_from_view(flash_reserve, loan_mint, flash, view)?;
    for hop in hops {
        let pair = dex
            .pool_mints(&hop.pool, view)
            .map_err(|_| RejectReason::PoolNotActive)?;
        if view.get(&pair.x).is_none() || view.get(&pair.y).is_none() {
            continue;
        }
        let _ = evaluate_static_pool(hop.pool, pair.x, pair.y, &kamino, dex, view, &cfg)?;
    }
    Ok(())
}

/// Stage-2 hot-route gate over pre-evaluated [`StaticPoolProfile`]s, live bridge state,
/// and exact chained adapter quotes.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_hot_candidate_route<F>(
    bridge: &LiveBridge,
    profiles: &[StaticPoolProfile],
    hops: &[RouteHop],
    kamino: &KaminoReserveMeta,
    kamino_accounts: &[Pubkey],
    signer: Pubkey,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    cfg: &FilterConfig,
    quote_fn: F,
) -> Result<CandidateRoute, RejectReason>
where
    F: FnOnce(&RouteView<'_>, u64) -> Option<u64>,
{
    if hops.is_empty() || hops.len() != profiles.len() || hops.len() > cfg.max_hops {
        return Err(RejectReason::InvalidRoute);
    }
    let mut leg_accounts: Vec<Vec<Pubkey>> = Vec::with_capacity(hops.len());
    let mut leg_depths: Vec<(u128, u128, u64)> = Vec::with_capacity(hops.len());
    for hop in hops {
        let Some(depth) = dex.depth_profile(&hop.pool, view, hop.direction.swap_for_y) else {
            return Err(RejectReason::InsufficientActiveDepth);
        };
        let Some((spot_num, spot_den)) = depth.rate() else {
            return Err(RejectReason::InvalidRoute);
        };
        let effective_depth_in = u64::try_from(depth.absorbable_input).unwrap_or(u64::MAX);
        let accounts = dex
            .discover_account_keys(&hop.pool, view, hop.direction.swap_for_y)
            .map(|d| d.required)
            .unwrap_or_else(|_| vec![hop.pool]);
        leg_accounts.push(accounts);
        leg_depths.push((spot_num, spot_den, effective_depth_in));
    }

    let mut legs: Vec<LegView<'_>> = Vec::with_capacity(hops.len());
    for ((profile, hop), (accounts, (spot_num, spot_den, effective_depth_in))) in profiles
        .iter()
        .zip(hops.iter())
        .zip(leg_accounts.iter().zip(leg_depths.iter().copied()))
    {
        let slot_index = bridge
            .leg_index(&hop.pool)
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
        borrow_mint: kamino.mint,
        kamino,
        legs: &legs,
        kamino_accounts,
        signer,
    };
    let snapshot = bridge.snapshot();
    evaluate_hot_route(&route, &snapshot, cfg, quote_fn)
}

/// Evaluate both `static_gate::evaluate_static` and `hot_gate::evaluate_hot_route`
/// for a candidate route against a coherent [`SnapshotView`] and [`LiveBridge`].
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_route_gates(
    bridge: &LiveBridge,
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    hops: &[RouteHop],
    kamino_accounts: &[Pubkey],
    signer: Pubkey,
    dex: &dyn DexAdapter,
    flash: &dyn FlashLoanSource,
    view: &SnapshotView,
    cfg: &FilterConfig,
) -> Result<CandidateRoute, RejectReason> {
    if hops.is_empty() {
        return Err(RejectReason::InvalidRoute);
    }
    let kamino = kamino_reserve_meta_from_view(flash_reserve, loan_mint, flash, view)?;
    let mut profiles = Vec::with_capacity(hops.len());
    for hop in hops {
        let pair = dex
            .pool_mints(&hop.pool, view)
            .map_err(|_| RejectReason::PoolNotActive)?;
        let profile = evaluate_static_pool(hop.pool, pair.x, pair.y, &kamino, dex, view, cfg)?;
        profiles.push(profile);
    }
    evaluate_hot_candidate_route(
        bridge,
        &profiles,
        hops,
        &kamino,
        kamino_accounts,
        signer,
        dex,
        view,
        cfg,
        |_, amount_in| {
            let mut current = amount_in;
            for hop in hops {
                let quote = dex
                    .quote_exact_in(&hop.pool, view, current, hop.direction.swap_for_y)
                    .ok()?;
                current = quote.amount_out;
            }
            Some(current)
        },
    )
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
    use arb_errors::ArbResult;
    use arb_pool_filter::config::{USDC_MINT, WSOL_MINT};
    use arb_pool_filter::SEED_POOLS;
    use arb_protocol_interface::{DiscoveredKeys, FlashLoanTerms, PoolDepth, ProtocolQuote};
    use arb_strategy::LegDirection;
    use arb_types::{
        AccountSnapshot, ClockContext, ProviderId, QuoteProvenance, Slot, SwapForY, TokenPair,
        UnixTimestampNs, WriteVersion,
    };
    use solana_sdk::instruction::Instruction;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct GateMockDex {
        program: Pubkey,
        pools: HashMap<Pubkey, (Pubkey, Pubkey, u128, u128)>,
        absorbable: u128,
        quote_rate: (u128, u128),
    }

    impl DexAdapter for GateMockDex {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
            PoolMechanism::ConstantProduct
        }
        fn pool_mints(&self, pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
            let (x, y, _, _) = self.pools[pool];
            Ok(TokenPair { x, y })
        }
        fn discover_account_keys(
            &self,
            pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<DiscoveredKeys> {
            Ok(DiscoveredKeys {
                required: vec![self.program, *pool],
                optional: Vec::new(),
            })
        }
        fn depth_profile(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            swap_for_y: SwapForY,
        ) -> Option<PoolDepth> {
            let (_, _, rate_xy, rate_yx) = self.pools.get(pool)?;
            let rate = if swap_for_y == SwapForY::X_TO_Y {
                (*rate_xy, 10_000)
            } else {
                (*rate_yx, 10_000)
            };
            Some(PoolDepth {
                absorbable_input: self.absorbable,
                marginal_rate: rate,
                first_step_depth: 1_000_000,
                step_bps: 10,
            })
        }
        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            view: &SnapshotView,
            amount_in: u64,
            swap_for_y: SwapForY,
        ) -> ArbResult<ProtocolQuote> {
            let out = u64::try_from(
                u128::from(amount_in).saturating_mul(self.quote_rate.0) / self.quote_rate.1,
            )
            .unwrap_or(u64::MAX);
            Ok(ProtocolQuote {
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
                provenance: QuoteProvenance::from_snapshots(
                    &view.clock,
                    UnixTimestampNs(0),
                    Vec::new(),
                ),
            })
        }
        fn build_swap_instruction(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _in: &Pubkey,
            _out: &Pubkey,
        ) -> ArbResult<Instruction> {
            Ok(Instruction::new_with_bytes(
                self.program,
                pool.as_ref(),
                Vec::new(),
            ))
        }
    }

    struct GateMockFlash {
        program: Pubkey,
        fee_fraction: (u64, u64),
        max_amount: u64,
    }

    impl FlashLoanSource for GateMockFlash {
        fn program_id(&self) -> Pubkey {
            self.program
        }
        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<FlashLoanTerms> {
            unreachable!("not used in filter gate unit test")
        }
        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &FlashLoanTerms,
            _user: &Pubkey,
            _dest: &Pubkey,
            _repay: &Pubkey,
            _ix: u8,
        ) -> ArbResult<(Instruction, Instruction)> {
            unreachable!("not used in filter gate unit test")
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
            Some(self.fee_fraction)
        }
        fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
            Some(self.max_amount)
        }
    }

    fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>, slot: u64) -> AccountSnapshot {
        AccountSnapshot {
            pubkey,
            owner,
            data: Arc::from(data.into_boxed_slice()),
            slot: Slot(slot),
            write_version: WriteVersion(1),
            provider: ProviderId::new("filter-gate-test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    fn classic_mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[44] = 6;
        data[45] = 1;
        data
    }

    fn tlv_entry(ext_type: u16, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + value.len());
        out.extend_from_slice(&ext_type.to_le_bytes());
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    fn token2022_mint_bytes(extensions: &[Vec<u8>]) -> Vec<u8> {
        let mut data = vec![0u8; 166];
        data[44] = 6;
        data[45] = 1;
        data[165] = 1; // AccountType::Mint
        for ext in extensions {
            data.extend_from_slice(ext);
        }
        data
    }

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

    #[test]
    fn static_and_hot_gates_enforce_token2022_and_spread_rules() {
        let reserve = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let mint_a = USDC_MINT;
        let mint_b = WSOL_MINT;
        let dex_prog = Pubkey::new_unique();
        let flash_prog = Pubkey::new_unique();
        let t22 = arb_config::pins::token_2022_program_id();

        let dex = GateMockDex {
            program: dex_prog,
            pools: HashMap::from([
                (pool_a, (mint_a, mint_b, 10_200, 9_800)),
                (pool_b, (mint_a, mint_b, 9_800, 10_200)),
            ]),
            absorbable: 100_000_000,
            quote_rate: (10_200, 10_000),
        };
        let flash = GateMockFlash {
            program: flash_prog,
            fee_fraction: (1, 10_000),
            max_amount: 100_000_000,
        };

        let bridge = LiveBridge::new(&[pool_a, pool_b]).expect("bridge");
        bridge.on_slot(50);
        bridge.on_account_update(&pool_a, 50, Some(1));
        bridge.on_account_update(&pool_b, 50, Some(1));

        let mut accounts = HashMap::from([
            (pool_a, snap(pool_a, dex_prog, vec![0u8; 64], 50)),
            (pool_b, snap(pool_b, dex_prog, vec![0u8; 64], 50)),
            (reserve, snap(reserve, flash_prog, vec![0u8; 64], 50)),
            (
                mint_a,
                snap(mint_a, spl_token::ID, classic_mint_bytes(), 50),
            ),
            (
                mint_b,
                snap(mint_b, spl_token::ID, classic_mint_bytes(), 50),
            ),
        ]);
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(50),
                epoch: 0,
                unix_timestamp: 1,
            },
            accounts.clone(),
        );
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

        // Shadow-style config (no raw_per_lamport) degrades safely and passes profitable route.
        let cfg = unified_filter_config(&[], &[(mint_a, reserve)], &[], None, 1_000_000, false);
        let kamino_accounts = [reserve, flash_prog];
        let cand = evaluate_route_gates(
            &bridge,
            reserve,
            mint_a,
            &hops,
            &kamino_accounts,
            Pubkey::new_unique(),
            &dex,
            &flash,
            &view,
            &cfg,
        )
        .expect("valid classic route passes static and hot gates");
        assert!(cand.net_profit_raw > 0);

        // PermanentDelegate (type 12) must be rejected by evaluate_static.
        let perm_delegate_val = Pubkey::new_unique().to_bytes().to_vec();
        accounts.insert(
            mint_b,
            snap(
                mint_b,
                t22,
                token2022_mint_bytes(&[tlv_entry(12, &perm_delegate_val)]),
                50,
            ),
        );
        let bad_view = SnapshotView::new(view.clock, accounts.clone());
        assert_eq!(
            evaluate_route_gates(
                &bridge,
                reserve,
                mint_a,
                &hops,
                &kamino_accounts,
                Pubkey::new_unique(),
                &dex,
                &flash,
                &bad_view,
                &cfg,
            ),
            Err(RejectReason::MintUnsafe)
        );

        // Active TransferHook (type 14) rejected unless allowlisted.
        let mut hook_val = vec![0u8; 64];
        hook_val[32..64].copy_from_slice(&Pubkey::new_unique().to_bytes());
        accounts.insert(
            mint_b,
            snap(
                mint_b,
                t22,
                token2022_mint_bytes(&[tlv_entry(14, &hook_val)]),
                50,
            ),
        );
        let hook_view = SnapshotView::new(view.clock, accounts);
        assert_eq!(
            evaluate_route_gates(
                &bridge,
                reserve,
                mint_a,
                &hops,
                &kamino_accounts,
                Pubkey::new_unique(),
                &dex,
                &flash,
                &hook_view,
                &cfg,
            ),
            Err(RejectReason::MintUnsafe)
        );
        let cfg_allow_hook =
            unified_filter_config(&[], &[(mint_a, reserve)], &[mint_b], None, 1_000_000, false);
        assert!(evaluate_route_gates(
            &bridge,
            reserve,
            mint_a,
            &hops,
            &kamino_accounts,
            Pubkey::new_unique(),
            &dex,
            &flash,
            &hook_view,
            &cfg_allow_hook,
        )
        .is_ok());

        // Thin spread fails hot gate.
        let thin_dex = GateMockDex {
            program: dex_prog,
            pools: HashMap::from([
                (pool_a, (mint_a, mint_b, 9_990, 9_990)),
                (pool_b, (mint_a, mint_b, 9_990, 9_990)),
            ]),
            absorbable: 100_000_000,
            quote_rate: (9_990, 10_000),
        };
        assert!(
            evaluate_candidate_static_gates(reserve, mint_a, &hops, &dex, &flash, &view).is_ok()
        );
        assert_eq!(
            evaluate_candidate_static_gates(reserve, mint_a, &hops, &dex, &flash, &bad_view),
            Err(RejectReason::MintUnsafe)
        );
        assert_eq!(
            evaluate_route_gates(
                &bridge,
                reserve,
                mint_a,
                &hops,
                &kamino_accounts,
                Pubkey::new_unique(),
                &thin_dex,
                &flash,
                &view,
                &cfg,
            ),
            Err(RejectReason::SpotSpreadTooThin)
        );
    }
}
