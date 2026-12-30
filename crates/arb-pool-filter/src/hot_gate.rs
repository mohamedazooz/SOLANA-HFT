//! Stage 2 — hot-path slot gate (zero heap allocations).
//!
//! Cheap fail-fast order: route shape -> WebSocket health/freshness/
//! skew -> Kamino cap -> raw spot spread (Q64 checked math) -> effective
//! depth / stable imbalance -> Transaction v1 byte + CU budgets (no
//! ALTs, fixed stack dedup) -> injected `quote_fn` post-cost buffer.
//!
//! This module never allocates: slices in, scalars out, one fixed
//! `[Pubkey; 64]` stack array for static-key deduplication.

use crate::config::FilterConfig;
use crate::metrics::FilterMetrics;
use crate::types::{
    flash_fee_raw, CandidateRoute, CurveKind, RejectReason, RouteView, TransferFeeInfo, BPS_ONE,
    PPM_ONE, Q64_ONE,
};
use crate::ws_adapter::MarketSnapshot;
use solana_pubkey::Pubkey;

/// Hard v1 inline-address ceiling (mirrors `arb_tx::TX_V1_MAX_ADDRESSES`).
pub const MAX_V1_STATIC_ACCOUNTS: usize = 64;

/// Evaluate the hot gate with an injected quote function.
/// `quote_fn(route, amount_in) -> Option<expected_out_raw>` must be the
/// caller's exact quote path; returning `None` rejects the route.
pub fn evaluate_hot_route<F>(
    route: &RouteView<'_>,
    state: &MarketSnapshot,
    cfg: &FilterConfig,
    quote_fn: F,
) -> Result<CandidateRoute, RejectReason>
where
    F: FnOnce(&RouteView<'_>, u64) -> Option<u64>,
{
    evaluate_inner(route, state, cfg, quote_fn)
}

/// Metered variant: records pass/rejection (sampling debug logs,
/// pubkey-free) into `metrics`.
pub fn evaluate_hot_route_metered<F>(
    route: &RouteView<'_>,
    state: &MarketSnapshot,
    cfg: &FilterConfig,
    metrics: &FilterMetrics,
    quote_fn: F,
) -> Result<CandidateRoute, RejectReason>
where
    F: FnOnce(&RouteView<'_>, u64) -> Option<u64>,
{
    match evaluate_inner(route, state, cfg, quote_fn) {
        Ok(candidate) => {
            metrics.record_hot_pass();
            Ok(candidate)
        }
        Err(reason) => {
            metrics.record_reject(reason);
            if metrics.should_sample_log() {
                // Sanitized: reason codes only, never keys/URLs/secrets.
                tracing::debug!(
                    reason = reason.as_str(),
                    "pool_filter hot gate reject (sampled)"
                );
            }
            Err(reason)
        }
    }
}

fn evaluate_inner<F>(
    route: &RouteView<'_>,
    state: &MarketSnapshot,
    cfg: &FilterConfig,
    quote_fn: F,
) -> Result<CandidateRoute, RejectReason>
where
    F: FnOnce(&RouteView<'_>, u64) -> Option<u64>,
{
    // ---- Route shape (cycle, continuity, no repeated pools) ----
    let legs = route.legs;
    if legs.is_empty() || legs.len() > cfg.max_hops {
        return Err(RejectReason::InvalidRoute);
    }
    if legs[0].input_mint != route.borrow_mint
        || legs[legs.len() - 1].output_mint != route.borrow_mint
    {
        return Err(RejectReason::InvalidRoute);
    }
    for (i, leg) in legs.iter().enumerate() {
        if leg.spot_den == 0 || leg.spot_num == 0 {
            return Err(RejectReason::InvalidRoute);
        }
        if leg.profile.transfer_fee_info_for(&leg.input_mint).is_none()
            || leg
                .profile
                .transfer_fee_info_for(&leg.output_mint)
                .is_none()
        {
            return Err(RejectReason::InvalidRoute);
        }
        if i > 0 {
            if legs[i - 1].output_mint != leg.input_mint {
                return Err(RejectReason::InvalidRoute);
            }
            if legs[..i]
                .iter()
                .any(|prev| prev.profile.pool == leg.profile.pool)
            {
                return Err(RejectReason::InvalidRoute);
            }
        }
    }
    if route.kamino.mint != route.borrow_mint {
        return Err(RejectReason::InvalidRoute);
    }

    // ---- 1. WebSocket health, freshness & skew ----
    match state.heartbeat_age_ms() {
        None => return Err(RejectReason::WsStale),
        Some(age) if age > cfg.max_ws_silence_ms => return Err(RejectReason::WsStale),
        _ => {}
    }
    let head_slot = state.current_slot();
    if head_slot == 0 {
        return Err(RejectReason::WsStale);
    }
    let mut min_leg_slot: u64 = u64::MAX;
    let mut max_leg_slot: u64 = 0;
    for leg in legs.iter() {
        let slot_state = state
            .slot_state(leg.slot_index)
            .ok_or(RejectReason::LegNotRegistered)?;
        if slot_state.dirty || !slot_state.present {
            return Err(if slot_state.dirty {
                RejectReason::DirtyAfterReconnect
            } else {
                RejectReason::StaleLeg
            });
        }
        let leg_slot = slot_state.last_update_slot;
        if leg_slot > head_slot || head_slot - leg_slot > cfg.max_slot_lag {
            return Err(RejectReason::StaleLeg);
        }
        min_leg_slot = min_leg_slot.min(leg_slot);
        max_leg_slot = max_leg_slot.max(leg_slot);
    }
    if max_leg_slot - min_leg_slot > cfg.max_leg_slot_skew {
        return Err(RejectReason::LegSlotSkew);
    }

    // ---- Kamino reserve re-check + candidate amount cap ----
    if !route.kamino.is_active || !route.kamino.flash_enabled {
        return Err(RejectReason::KaminoReserveInactive);
    }
    if route.kamino.flash_fee_ppm > PPM_ONE {
        return Err(RejectReason::KaminoFeeInvalid);
    }
    match cfg.kamino_reserve_for(&route.borrow_mint) {
        Some(allowlisted) if allowlisted == route.kamino.reserve => {}
        _ => return Err(RejectReason::NoKaminoReserve),
    }
    let usable_bps = BPS_ONE
        .checked_sub(cfg.reserve_utilization_buffer_bps)
        .ok_or(RejectReason::InvalidRoute)?;
    let kamino_cap = arb_math::mul_div_floor(
        u128::from(route.kamino.available_amount),
        u128::from(usable_bps),
        u128::from(BPS_ONE),
    )
    .map_err(|_| RejectReason::ArithmeticOverflow)?;
    let kamino_cap = u64::try_from(kamino_cap).map_err(|_| RejectReason::ArithmeticOverflow)?;
    if kamino_cap < cfg.min_trade_size {
        return Err(RejectReason::KaminoLiquidityCap);
    }
    let desired = if cfg.candidate_loan_amount > 0 {
        cfg.candidate_loan_amount
    } else {
        cfg.min_trade_size
    };
    let amount_in = desired.min(kamino_cap);
    if amount_in < cfg.min_trade_size {
        return Err(RejectReason::KaminoLiquidityCap);
    }

    // ---- 2. Raw spot spread gate (fast fail, Q64 checked math) ----
    // Spot prices are fee-exclusive marginals; proportional factors are
    // applied for: Kamino flash fee, each leg's venue fee, each leg's
    // input-mint AND output-mint Token-2022 transfer fee (respecting
    // `TransferFeeInfo.maximum_fee` at the current raw size), and the
    // borrow mint's transfer fee on both borrow and repay transfers.
    let mut ratio_q64: u128 = Q64_ONE;
    let apply_ppm = |ratio: u128, fee_ppm: u32| -> Result<u128, RejectReason> {
        let keep = u128::from(PPM_ONE - fee_ppm.min(PPM_ONE));
        arb_math::mul_div_floor(ratio, keep, u128::from(PPM_ONE))
            .map_err(|_| RejectReason::ArithmeticOverflow)
    };
    let apply_bps = |ratio: u128, bps: u16| -> Result<u128, RejectReason> {
        if bps == 0 {
            return Ok(ratio);
        }
        let keep = u128::from(BPS_ONE - u32::from(bps).min(BPS_ONE));
        arb_math::mul_div_floor(ratio, keep, u128::from(BPS_ONE))
            .map_err(|_| RejectReason::ArithmeticOverflow)
    };
    let apply_transfer_fee = |ratio: u128, fee: TransferFeeInfo| -> Result<u128, RejectReason> {
        if fee.current_bps == 0 || fee.maximum_fee == 0 {
            return Ok(ratio);
        }
        let amt_raw = arb_math::mul_div_floor(u128::from(amount_in), ratio, Q64_ONE)
            .map_err(|_| RejectReason::ArithmeticOverflow)?;
        if amt_raw == 0 {
            return apply_bps(ratio, fee.current_bps);
        }
        let bps = u128::from(u32::from(fee.current_bps).min(BPS_ONE));
        let uncapped_fee = arb_math::mul_div_ceil(amt_raw, bps, u128::from(BPS_ONE))
            .map_err(|_| RejectReason::ArithmeticOverflow)?;
        let max_fee = u128::from(fee.maximum_fee);
        if uncapped_fee <= max_fee {
            apply_bps(ratio, fee.current_bps)
        } else if max_fee >= amt_raw {
            Ok(0)
        } else {
            let keep = amt_raw - max_fee;
            arb_math::mul_div_floor(ratio, keep, amt_raw)
                .map_err(|_| RejectReason::ArithmeticOverflow)
        }
    };
    ratio_q64 = apply_ppm(ratio_q64, route.kamino.flash_fee_ppm)?;
    // Borrow-mint transfer fee paid on borrow receive (and repay send at cycle end).
    let borrow_fee = legs[0]
        .profile
        .transfer_fee_info_for(&route.borrow_mint)
        .ok_or(RejectReason::InvalidRoute)?;
    ratio_q64 = apply_transfer_fee(ratio_q64, borrow_fee)?;
    for leg in legs.iter() {
        let input_fee = leg
            .profile
            .transfer_fee_info_for(&leg.input_mint)
            .ok_or(RejectReason::InvalidRoute)?;
        ratio_q64 = apply_transfer_fee(ratio_q64, input_fee)?;
        ratio_q64 = arb_math::mul_div_floor(ratio_q64, leg.spot_num, leg.spot_den)
            .map_err(|_| RejectReason::ArithmeticOverflow)?;
        ratio_q64 = apply_ppm(ratio_q64, leg.profile.fee_ppm)?;
        let output_fee = leg
            .profile
            .transfer_fee_info_for(&leg.output_mint)
            .ok_or(RejectReason::InvalidRoute)?;
        ratio_q64 = apply_transfer_fee(ratio_q64, output_fee)?;
    }
    ratio_q64 = apply_transfer_fee(ratio_q64, borrow_fee)?;
    if ratio_q64 <= Q64_ONE {
        return Err(RejectReason::SpotSpreadTooThin);
    }

    // ---- 3. Effective depth & stable imbalance ----
    let required_depth = amount_in
        .checked_mul(cfg.min_depth_multiplier)
        .ok_or(RejectReason::ArithmeticOverflow)?;
    for leg in legs.iter() {
        if leg.profile.curve == CurveKind::StableSwap {
            // Input-side vault is effective_depth_in; vault_out is the other side.
            let vault_in = leg.effective_depth_in;
            let vault_out = leg.vault_out;
            if vault_in == 0 || vault_out == 0 {
                return Err(RejectReason::InsufficientActiveDepth);
            }
            let diff = vault_in.abs_diff(vault_out);
            let denom = vault_in.max(vault_out);
            let imbalance_bps =
                arb_math::mul_div_floor(u128::from(diff), u128::from(BPS_ONE), u128::from(denom))
                    .map_err(|_| RejectReason::ArithmeticOverflow)?;
            if imbalance_bps > u128::from(cfg.max_imbalance_bps) {
                return Err(RejectReason::StableImbalance);
            }
        }
        if leg.effective_depth_in < required_depth {
            return Err(RejectReason::InsufficientActiveDepth);
        }
    }

    // ---- 4. Transaction v1 byte & CU budgets (no ALTs) ----
    let (tx_v1_bytes, static_account_count) = estimate_tx_v1_bytes(route, cfg)?;
    if tx_v1_bytes > cfg.max_tx_bytes {
        return Err(RejectReason::TxV1BytesExceeded);
    }
    let mut estimated_cu: u32 = cfg.kamino_cu_overhead;
    for leg in legs.iter() {
        estimated_cu = estimated_cu
            .checked_add(leg.cu_cost)
            .ok_or(RejectReason::CuBudgetExceeded)?;
    }
    if estimated_cu > cfg.max_cu {
        return Err(RejectReason::CuBudgetExceeded);
    }

    // ---- 5. Post-cost safety buffer via injected quote ----
    let expected_out = quote_fn(route, amount_in).ok_or(RejectReason::QuoteUnavailable)?;
    let kamino_flash_fee = flash_fee_raw(amount_in, route.kamino.flash_fee_ppm)
        .ok_or(RejectReason::ArithmeticOverflow)?;
    let lamport_costs_raw = cfg
        .lamport_costs_raw()
        .ok_or(RejectReason::CostConversionUnavailable)?;
    let buffer_bps_raw = arb_math::mul_div_ceil(
        u128::from(amount_in),
        u128::from(cfg.min_profit_buffer_bps),
        u128::from(BPS_ONE),
    )
    .map_err(|_| RejectReason::ArithmeticOverflow)?;
    let buffer_bps_raw =
        u64::try_from(buffer_bps_raw).map_err(|_| RejectReason::ArithmeticOverflow)?;
    let required_buffer = cfg.min_profit_buffer_raw.max(buffer_bps_raw);
    let threshold = amount_in
        .checked_add(kamino_flash_fee)
        .and_then(|v| v.checked_add(lamport_costs_raw))
        .and_then(|v| v.checked_add(required_buffer))
        .ok_or(RejectReason::ArithmeticOverflow)?;
    if expected_out <= threshold {
        return Err(RejectReason::ProfitBufferNotMet);
    }
    let net_profit_raw = expected_out
        .checked_sub(amount_in)
        .and_then(|v| v.checked_sub(kamino_flash_fee))
        .and_then(|v| v.checked_sub(lamport_costs_raw))
        .ok_or(RejectReason::ArithmeticOverflow)?;

    Ok(CandidateRoute {
        borrow_mint: route.borrow_mint,
        hop_count: legs.len(),
        amount_in,
        expected_out,
        kamino_flash_fee,
        lamport_costs_raw,
        net_profit_raw,
        tx_v1_bytes,
        estimated_cu,
        static_account_count,
    })
}

/// Serialized length of a compact-u16 (Solana shortvec) value.
pub const fn compact_len(value: u32) -> u32 {
    if value < 128 {
        1
    } else if value < 16_384 {
        2
    } else {
        3
    }
}

/// Conservative Transaction v1 serialized-size estimate (no ALTs).
///
/// Components: version byte, signature count + 64 B/signature, 3-byte
/// header + 32 B recent blockhash + [`FilterConfig::v1_config_allowance_bytes`]
/// for the v1 `TransactionConfig`, shortvec + 32 B per deduplicated
/// static key, instruction count, and per compiled instruction
/// (program index, account-index shortvec + indices, data shortvec +
/// data). Kamino borrow/repay are two instructions over
/// `route.kamino_accounts`. This is a pre-seal upper bound: exact
/// sizing/validation remains `arb-tx` at seal time. Returns
/// `(bytes, deduplicated_static_account_count)`.
///
/// `leg.accounts` must include the leg's program id. Deduplication uses
/// a fixed stack array — zero allocation.
pub fn estimate_tx_v1_bytes(
    route: &RouteView<'_>,
    cfg: &FilterConfig,
) -> Result<(u32, usize), RejectReason> {
    let limit = cfg.max_static_accounts.min(MAX_V1_STATIC_ACCOUNTS);
    let mut keys = [Pubkey::default(); MAX_V1_STATIC_ACCOUNTS];
    let mut count: usize = 0;
    let add = |keys: &mut [Pubkey; MAX_V1_STATIC_ACCOUNTS],
               count: &mut usize,
               key: &Pubkey|
     -> Result<(), RejectReason> {
        if keys[..*count].contains(key) {
            return Ok(());
        }
        if *count >= limit {
            return Err(RejectReason::TooManyStaticAccounts);
        }
        keys[*count] = *key;
        *count += 1;
        Ok(())
    };

    add(&mut keys, &mut count, &route.signer)?;
    add(&mut keys, &mut count, &route.borrow_mint)?;
    for key in route.kamino_accounts.iter() {
        add(&mut keys, &mut count, key)?;
    }
    // Kamino borrow/repay program + Instructions sysvar are expected in
    // kamino_accounts by the caller; the reserve itself is added too.
    add(&mut keys, &mut count, &route.kamino.reserve)?;
    for leg in route.legs.iter() {
        add(&mut keys, &mut count, &leg.profile.pool)?;
        add(&mut keys, &mut count, &leg.input_mint)?;
        add(&mut keys, &mut count, &leg.output_mint)?;
        for key in leg.accounts.iter() {
            add(&mut keys, &mut count, key)?;
        }
    }

    let ix_count = 2u32
        .checked_add(route.legs.len() as u32)
        .ok_or(RejectReason::ArithmeticOverflow)?;
    let mut size: u64 = 1; // version byte 0x81
    size = size
        .checked_add(u64::from(compact_len(cfg.num_signatures)))
        .and_then(|s| s.checked_add(64u64.checked_mul(u64::from(cfg.num_signatures))?))
        .and_then(|s| s.checked_add(3)) // header
        .and_then(|s| s.checked_add(32)) // recent blockhash
        .and_then(|s| s.checked_add(u64::from(cfg.v1_config_allowance_bytes)))
        .and_then(|s| s.checked_add(u64::from(compact_len(count as u32))))
        .and_then(|s| s.checked_add(32u64.checked_mul(count as u64)?))
        .and_then(|s| s.checked_add(u64::from(compact_len(ix_count))))
        .ok_or(RejectReason::ArithmeticOverflow)?;

    let kamino_ix_accounts = route.kamino_accounts.len() as u32;
    for (accounts_len, data_len) in [
        (kamino_ix_accounts, u32::from(cfg.kamino_borrow_ix_data_len)),
        (kamino_ix_accounts, u32::from(cfg.kamino_repay_ix_data_len)),
    ] {
        size = size
            .checked_add(1) // program index
            .and_then(|s| s.checked_add(u64::from(compact_len(accounts_len))))
            .and_then(|s| s.checked_add(u64::from(accounts_len)))
            .and_then(|s| s.checked_add(u64::from(compact_len(data_len))))
            .and_then(|s| s.checked_add(u64::from(data_len)))
            .ok_or(RejectReason::ArithmeticOverflow)?;
    }
    for leg in route.legs.iter() {
        let accounts_len = leg.accounts.len() as u32;
        let data_len = u32::from(leg.ix_data_len);
        size = size
            .checked_add(1)
            .and_then(|s| s.checked_add(u64::from(compact_len(accounts_len))))
            .and_then(|s| s.checked_add(u64::from(accounts_len)))
            .and_then(|s| s.checked_add(u64::from(compact_len(data_len))))
            .and_then(|s| s.checked_add(u64::from(data_len)))
            .ok_or(RejectReason::ArithmeticOverflow)?;
    }

    let tx_bytes = u32::try_from(size).map_err(|_| RejectReason::TxV1BytesExceeded)?;
    Ok((tx_bytes, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        KaminoReserveAllowlistEntry, INSTRUCTIONS_SYSVAR, USDC_MINT, USDT_MINT, WSOL_MINT,
    };
    use crate::types::{KaminoReserveMeta, LegView, StaticPoolProfile};
    use proptest::prelude::*;

    struct Fixture {
        kamino: KaminoReserveMeta,
        pool_a: Pubkey,
        pool_b: Pubkey,
        keys_a: Vec<Pubkey>,
        keys_b: Vec<Pubkey>,
        kamino_accounts: Vec<Pubkey>,
        profile_a: StaticPoolProfile,
        profile_b: StaticPoolProfile,
        cfg: FilterConfig,
        state: MarketSnapshot,
    }

    fn profile(
        pool: Pubkey,
        mx: Pubkey,
        my: Pubkey,
        curve: CurveKind,
        fee_ppm: u32,
    ) -> StaticPoolProfile {
        StaticPoolProfile {
            pool,
            mint_x: mx,
            mint_y: my,
            curve,
            venue: None,
            fee_ppm,
            transfer_fee_x_bps: 0,
            transfer_fee_y_bps: 0,
            transfer_fee_x_max: u64::MAX,
            transfer_fee_y_max: u64::MAX,
            tick_spacing: None,
            bin_step: None,
        }
    }

    fn fixture() -> Fixture {
        let reserve = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let program_a = Pubkey::new_unique();
        let program_b = Pubkey::new_unique();
        let keys_a = vec![program_a, Pubkey::new_unique(), Pubkey::new_unique()];
        let keys_b = vec![program_b, Pubkey::new_unique()];
        let kamino_accounts = vec![
            reserve,
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            INSTRUCTIONS_SYSVAR,
            Pubkey::new_unique(),
        ];
        let kamino = KaminoReserveMeta {
            reserve,
            mint: USDC_MINT,
            is_active: true,
            flash_enabled: true,
            flash_fee_ppm: 10,
            available_amount: 1_000_000_000,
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
        let state_keys = vec![pool_a, pool_b];
        let state = MarketSnapshot::new(&state_keys).expect("state");
        state.on_slot(100);
        state.on_account_update_at(0, 100, None);
        state.on_account_update_at(1, 100, None);
        Fixture {
            kamino,
            pool_a,
            pool_b,
            keys_a,
            keys_b,
            kamino_accounts,
            profile_a: profile(
                pool_a,
                USDC_MINT,
                WSOL_MINT,
                CurveKind::ConstantProduct,
                2_500,
            ),
            profile_b: profile(
                pool_b,
                WSOL_MINT,
                USDC_MINT,
                CurveKind::ConstantProduct,
                2_500,
            ),
            cfg,
            state,
        }
    }

    fn route<'a>(f: &'a Fixture, legs: &'a [LegView<'a>]) -> RouteView<'a> {
        RouteView {
            borrow_mint: USDC_MINT,
            kamino: &f.kamino,
            legs,
            kamino_accounts: &f.kamino_accounts,
            signer: Pubkey::new_unique(),
        }
    }

    fn legs_cp<'a>(f: &'a Fixture) -> [LegView<'a>; 2] {
        [
            LegView {
                profile: &f.profile_a,
                input_mint: USDC_MINT,
                output_mint: WSOL_MINT,
                slot_index: 0,
                spot_num: 2,
                spot_den: 1,
                effective_depth_in: 100_000_000,
                vault_out: 0,
                cu_cost: 50_000,
                ix_data_len: 24,
                accounts: &f.keys_a,
            },
            LegView {
                profile: &f.profile_b,
                input_mint: WSOL_MINT,
                output_mint: USDC_MINT,
                slot_index: 1,
                spot_num: 51,
                spot_den: 100,
                effective_depth_in: 100_000_000,
                vault_out: 0,
                cu_cost: 50_000,
                ix_data_len: 24,
                accounts: &f.keys_b,
            },
        ]
    }

    fn quote_103(_route: &RouteView<'_>, amount: u64) -> Option<u64> {
        amount.checked_mul(103).map(|v| v / 100)
    }

    #[test]
    fn two_hop_cp_route_passes_with_v1_budget() {
        let f = fixture();
        let legs = legs_cp(&f);
        let cand =
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103).expect("pass");
        assert_eq!(cand.amount_in, 1_000_000);
        assert_eq!(cand.expected_out, 1_030_000);
        assert_eq!(cand.kamino_flash_fee, 10);
        assert_eq!(cand.lamport_costs_raw, 5);
        assert_eq!(cand.net_profit_raw, 1_030_000 - 1_000_000 - 10 - 5);
        assert!(cand.tx_v1_bytes <= 4096, "bytes {}", cand.tx_v1_bytes);
        assert!(cand.static_account_count <= 64);
    }

    #[test]
    fn high_tvl_clmm_with_zero_active_liquidity_rejected() {
        let mut f = fixture();
        f.profile_a.curve = CurveKind::Clmm;
        f.profile_a.tick_spacing = Some(64);
        let mut legs = legs_cp(&f);
        legs[0].effective_depth_in = 0; // active tick ±2 = 0 despite huge total TVL elsewhere
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::InsufficientActiveDepth)
        );
        // Below 15x required depth also rejects; at/above passes.
        legs[0].effective_depth_in = 14_999_999;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::InsufficientActiveDepth)
        );
        legs[0].effective_depth_in = 15_000_000;
        assert!(evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103).is_ok());
    }

    #[test]
    fn dlmm_zero_active_bin_rejected() {
        let mut f = fixture();
        f.profile_b.curve = CurveKind::Dlmm;
        f.profile_b.bin_step = Some(25);
        let mut legs = legs_cp(&f);
        legs[1].effective_depth_in = 0;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::InsufficientActiveDepth)
        );
    }

    #[test]
    fn transfer_fee_turns_positive_spread_unprofitable() {
        let mut f = fixture();
        // 1% Token-2022 fee on USDC: paid on borrow, repay, and leg-1 input.
        f.profile_a.transfer_fee_x_bps = 100;
        let legs = legs_cp(&f);
        // Spot product 1.02 gross; after ~3% transfer drag + venue/flash fees < 1.
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::SpotSpreadTooThin)
        );
        // Without the transfer fee the same route passes (control).
        let f2 = fixture();
        let legs2 = legs_cp(&f2);
        assert!(evaluate_hot_route(&route(&f2, &legs2), &f2.state, &f2.cfg, quote_103).is_ok());
    }

    #[test]
    fn intermediate_output_transfer_fee_deducted() {
        // Gross spot product is 2 * (51/100) = 1.02 (2% spread), minus 0.5% venue
        // fees -> ~1.49% net. Adding a 1.6% Token-2022 transfer fee ONLY on the
        // intermediate mint (WSOL) output of leg 0 (profile_a.transfer_fee_y_bps)
        // must be deducted and turn the route negative (SpotSpreadTooThin).
        let mut f = fixture();
        f.profile_a.transfer_fee_y_bps = 160;
        let legs = legs_cp(&f);
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::SpotSpreadTooThin)
        );

        // Even when both legs agree on a smaller 0.8% WSOL transfer fee, leg 0
        // output + leg 1 input pay 0.8% twice (~1.6% total), erasing the ~1.49%
        // net spread (missing output_fee_bps would have passed at +0.68%).
        let mut f2 = fixture();
        f2.profile_a.transfer_fee_y_bps = 80;
        f2.profile_b.transfer_fee_x_bps = 80;
        let legs2 = legs_cp(&f2);
        assert_eq!(
            evaluate_hot_route(&route(&f2, &legs2), &f2.state, &f2.cfg, quote_103),
            Err(RejectReason::SpotSpreadTooThin)
        );
    }

    #[test]
    fn transfer_fee_maximum_fee_cap_respected() {
        // 500 bps (5%) on USDC would make the 1.49% net spread deeply negative if
        // uncapped, but with maximum_fee = 1_000 raw units at amount_in = 1_000_000,
        // each USDC transfer costs only 0.1% (~0.4% across borrow + leg0 in +
        // leg1 out + repay), so the route stays profitable and passes.
        let mut f = fixture();
        f.profile_a.transfer_fee_x_bps = 500;
        f.profile_a.transfer_fee_x_max = 1_000;
        f.profile_b.transfer_fee_y_bps = 500;
        f.profile_b.transfer_fee_y_max = 1_000;
        let legs = legs_cp(&f);
        assert!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103).is_ok(),
            "capped transfer fee should leave spread positive"
        );

        // At a smaller loan size (10_000 raw units, 5% = 500 < maximum_fee = 1_000),
        // the cap no longer binds, so the full 5% applies and rejects.
        let mut f_small = fixture();
        f_small.cfg.min_trade_size = 10_000;
        f_small.cfg.candidate_loan_amount = 10_000;
        f_small.profile_a.transfer_fee_x_bps = 500;
        f_small.profile_a.transfer_fee_x_max = 1_000;
        f_small.profile_b.transfer_fee_y_bps = 500;
        f_small.profile_b.transfer_fee_y_max = 1_000;
        let legs_small = legs_cp(&f_small);
        assert_eq!(
            evaluate_hot_route(
                &route(&f_small, &legs_small),
                &f_small.state,
                &f_small.cfg,
                quote_103
            ),
            Err(RejectReason::SpotSpreadTooThin)
        );

        // maximum_fee == 0 caps the transfer fee to 0 regardless of current_bps.
        let mut f_zero = fixture();
        f_zero.profile_a.transfer_fee_x_bps = 5_000;
        f_zero.profile_a.transfer_fee_x_max = 0;
        f_zero.profile_b.transfer_fee_y_bps = 5_000;
        f_zero.profile_b.transfer_fee_y_max = 0;
        let legs_zero = legs_cp(&f_zero);
        assert!(evaluate_hot_route(
            &route(&f_zero, &legs_zero),
            &f_zero.state,
            &f_zero.cfg,
            quote_103
        )
        .is_ok());
    }

    #[test]
    fn ws_dirty_after_reconnect_and_skew_rejected() {
        // Dirty: disconnect, refresh only leg 1.
        let f = fixture();
        let legs = legs_cp(&f);
        f.state.on_disconnect();
        f.state.on_account_update_at(0, 100, None);
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::DirtyAfterReconnect)
        );
        // Skew: refresh leg 2 at slot 98, relax lag but not skew.
        let f2 = fixture();
        let legs2 = legs_cp(&f2);
        f2.state.on_slot(100);
        f2.state.on_account_update_at(1, 98, None); // older: ignored (monotonic)
                                                    // Force skew via a fresh snapshot instead.
        let keys = vec![f2.pool_a, f2.pool_b];
        let state = MarketSnapshot::new(&keys).expect("state2");
        state.on_slot(100);
        state.on_account_update_at(0, 100, None);
        state.on_account_update_at(1, 98, None);
        let mut cfg2 = f2.cfg.clone();
        cfg2.max_slot_lag = 5;
        assert_eq!(
            evaluate_hot_route(&route(&f2, &legs2), &state, &cfg2, quote_103),
            Err(RejectReason::LegSlotSkew)
        );
        // Stale leg under default lag=1.
        assert_eq!(
            evaluate_hot_route(&route(&f2, &legs2), &state, &f2.cfg, quote_103),
            Err(RejectReason::StaleLeg)
        );
    }

    #[test]
    fn ws_silence_circuit_breaker_rejects() {
        let f = fixture();
        let legs = legs_cp(&f);
        let mut cfg = f.cfg.clone();
        cfg.max_ws_silence_ms = 0;
        std::thread::sleep(std::time::Duration::from_millis(3));
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &cfg, quote_103),
            Err(RejectReason::WsStale)
        );
    }

    #[test]
    fn kamino_liquidity_cap_enforced() {
        let mut f = fixture();
        f.kamino.available_amount = 500_000; // below min_trade_size 1_000_000
        let legs = legs_cp(&f);
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::KaminoLiquidityCap)
        );
        // Utilization buffer: 2M available, keep 60% back -> 800k usable < min.
        let mut f2 = fixture();
        f2.kamino.available_amount = 2_000_000;
        f2.cfg.reserve_utilization_buffer_bps = 6_000;
        let legs2 = legs_cp(&f2);
        assert_eq!(
            evaluate_hot_route(&route(&f2, &legs2), &f2.state, &f2.cfg, quote_103),
            Err(RejectReason::KaminoLiquidityCap)
        );
    }

    #[test]
    fn v1_bytes_exceeded_by_large_ix_payloads_and_cu_exceeded() {
        let f = fixture();
        let mut legs = legs_cp(&f);
        legs[0].ix_data_len = 3_000;
        legs[1].ix_data_len = 3_000;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::TxV1BytesExceeded)
        );
        let mut legs2 = legs_cp(&f);
        legs2[0].cu_cost = 1_400_000;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs2), &f.state, &f.cfg, quote_103),
            Err(RejectReason::CuBudgetExceeded)
        );
    }

    #[test]
    fn too_many_static_accounts_without_alts_rejected() {
        let f = fixture();
        let many: Vec<Pubkey> = (0..70).map(|_| Pubkey::new_unique()).collect();
        let mut legs = legs_cp(&f);
        legs[0].accounts = &many;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::TooManyStaticAccounts)
        );
    }

    #[test]
    fn tight_usdt_usdc_stable_passes_after_fees_and_buffer() {
        let reserve = Pubkey::new_unique();
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let kamino = KaminoReserveMeta {
            reserve,
            mint: USDT_MINT,
            is_active: true,
            flash_enabled: true,
            flash_fee_ppm: 10,
            available_amount: 1_000_000_000,
        };
        let pa = profile(pool_a, USDT_MINT, USDC_MINT, CurveKind::StableSwap, 100);
        let pb = profile(pool_b, USDC_MINT, USDT_MINT, CurveKind::StableSwap, 100);
        let kamino_accounts: [Pubkey; 3] = [reserve, INSTRUCTIONS_SYSVAR, Pubkey::new_unique()];
        let signer = Pubkey::new_unique();
        let empty: [Pubkey; 0] = [];
        let legs = [
            LegView {
                profile: &pa,
                input_mint: USDT_MINT,
                output_mint: USDC_MINT,
                slot_index: 0,
                spot_num: 1,
                spot_den: 1,
                effective_depth_in: 1_000_000_000,
                vault_out: 1_000_000_000,
                cu_cost: 30_000,
                ix_data_len: 24,
                accounts: &empty,
            },
            LegView {
                profile: &pb,
                input_mint: USDC_MINT,
                output_mint: USDT_MINT,
                slot_index: 1,
                spot_num: 1001,
                spot_den: 1000,
                effective_depth_in: 1_000_000_000,
                vault_out: 1_000_000_000,
                cu_cost: 30_000,
                ix_data_len: 24,
                accounts: &empty,
            },
        ];
        let route = RouteView {
            borrow_mint: USDT_MINT,
            kamino: &kamino,
            legs: &legs,
            kamino_accounts: &kamino_accounts,
            signer,
        };
        let state = MarketSnapshot::new(&[pool_a, pool_b]).expect("state");
        state.on_slot(7);
        state.on_account_update_at(0, 7, None);
        state.on_account_update_at(1, 7, None);
        let cfg = FilterConfig {
            kamino_reserves: vec![KaminoReserveAllowlistEntry {
                mint: USDT_MINT,
                reserve,
            }],
            raw_per_lamport: Some((1, 1000)),
            min_profit_buffer_raw: 1_000,
            ..FilterConfig::default()
        };
        let cand = evaluate_hot_route(&route, &state, &cfg, |_, a| {
            a.checked_mul(1002).map(|v| v / 1000)
        })
        .expect("tight stable passes");
        assert_eq!(cand.net_profit_raw, 2_000 - 10 - 5);
    }

    #[test]
    fn stable_imbalance_depeg_rejected() {
        let mut f = fixture();
        f.profile_a.curve = CurveKind::StableSwap;
        let mut legs = legs_cp(&f);
        legs[0].effective_depth_in = 100_000_000;
        legs[0].vault_out = 10_000_000; // 90% imbalance >> 5% cap
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::StableImbalance)
        );
    }

    #[test]
    fn quote_unavailable_and_profit_buffer_enforced() {
        let f = fixture();
        let legs = legs_cp(&f);
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, |_, _| None),
            Err(RejectReason::QuoteUnavailable)
        );
        // Barely above principal: does not cover fee+lamports+buffer.
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, |_, a| Some(a + 500)),
            Err(RejectReason::ProfitBufferNotMet)
        );
        // Missing lamport conversion rate with nonzero lamport costs.
        let mut cfg = f.cfg.clone();
        cfg.raw_per_lamport = None;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &cfg, quote_103),
            Err(RejectReason::CostConversionUnavailable)
        );
    }

    #[test]
    fn invalid_routes_rejected() {
        let f = fixture();
        // Repeated pool.
        let mut legs = legs_cp(&f);
        legs[1].profile = &f.profile_a;
        legs[1].input_mint = USDC_MINT;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs), &f.state, &f.cfg, quote_103),
            Err(RejectReason::InvalidRoute)
        );
        // Empty legs.
        assert_eq!(
            evaluate_hot_route(&route(&f, &[]), &f.state, &f.cfg, quote_103),
            Err(RejectReason::InvalidRoute)
        );
        // Unregistered slot index.
        let mut legs2 = legs_cp(&f);
        legs2[0].slot_index = 99;
        assert_eq!(
            evaluate_hot_route(&route(&f, &legs2), &f.state, &f.cfg, quote_103),
            Err(RejectReason::LegNotRegistered)
        );
    }

    #[test]
    fn compact_len_boundaries() {
        assert_eq!(compact_len(0), 1);
        assert_eq!(compact_len(127), 1);
        assert_eq!(compact_len(128), 2);
        assert_eq!(compact_len(16_383), 2);
        assert_eq!(compact_len(16_384), 3);
    }

    proptest::proptest! {
        #[test]
        fn flash_fee_never_understates_ppm_pro_rata(amount in 0u64..1_000_000_000_000u64, ppm in 0u32..1_000_001u32) {
            if let Some(fee) = crate::types::flash_fee_raw(amount, ppm) {
                let exact_floor = (u128::from(amount) * u128::from(ppm)) / 1_000_000;
                prop_assert!(u128::from(fee) >= exact_floor);
                prop_assert!(fee <= amount || amount == 0);
            }
        }

        #[test]
        fn spot_product_overflow_is_typed_not_panic(num in 0u128..u128::MAX, den in 1u128..u128::MAX) {
            // mul_div_floor either yields a value or a typed Err; never panics.
            let _ = arb_math::mul_div_floor(num, den, 1_000_000u128);
        }
    }
}
