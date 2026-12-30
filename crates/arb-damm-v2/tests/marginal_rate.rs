//! Regression tests for the DAMM v2 corrections:
//! - B->A (and A->B) marginal price scaling in `depth_from_state`
//! - `mechanism()` classification from decoded pool state
//! - flat-cliff quoting of deprecated RateLimiter pools (cp-amm 0.2.6)
//!
//! The pool builder mirrors the on-chain `Pool` wire layout (see
//! `src/state.rs`); offsets are the documented absolute byte offsets.

use arb_damm_v2::{DammV2Adapter, DAMM_V2_PROGRAM_ID, POOL_ACCOUNT_LEN, POOL_DISCRIMINATOR};
use arb_protocol_interface::{DexAdapter, PoolDepth, PoolMechanism};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const Q64: u128 = 1u128 << 64;

// Absolute `Pool` field offsets (discriminator included).
const OFF_BASE_FEE_MODE: usize = 16;
const OFF_PROTOCOL_FEE_PERCENT: usize = 48;
const OFF_INIT_SQRT_PRICE: usize = 152;
const OFF_TOKEN_A_MINT: usize = 168;
const OFF_TOKEN_B_MINT: usize = 200;
const OFF_TOKEN_A_VAULT: usize = 232;
const OFF_TOKEN_B_VAULT: usize = 264;
const OFF_LIQUIDITY: usize = 360;
const OFF_SQRT_MIN_PRICE: usize = 424;
const OFF_SQRT_MAX_PRICE: usize = 440;
const OFF_SQRT_PRICE: usize = 456;
const OFF_ACTIVATION_POINT: usize = 472;
const OFF_ACTIVATION_TYPE: usize = 480;
const OFF_POOL_STATUS: usize = 481;
const OFF_COLLECT_FEE_MODE: usize = 484;
const OFF_TOKEN_A_AMOUNT: usize = 680;
const OFF_TOKEN_B_AMOUNT: usize = 688;
const OFF_LAYOUT_VERSION: usize = 696;

const COLLECT_FEE_MODE_BOTH_TOKEN: u8 = 0;
const COLLECT_FEE_MODE_COMPOUNDING: u8 = 2;

fn w64(d: &mut [u8], at: usize, v: u64) {
    d[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
fn w128(d: &mut [u8], at: usize, v: u128) {
    d[at..at + 16].copy_from_slice(&v.to_le_bytes());
}
fn wkey(d: &mut [u8], at: usize, v: &Pubkey) {
    d[at..at + 32].copy_from_slice(&v.to_bytes());
}

#[allow(clippy::too_many_arguments)]
fn pool_bytes(
    sqrt_price: u128,
    sqrt_min: u128,
    sqrt_max: u128,
    collect_fee_mode: u8,
    base_fee_mode: u8,
    mint_a: &Pubkey,
    mint_b: &Pubkey,
    vault_a: &Pubkey,
    vault_b: &Pubkey,
) -> Vec<u8> {
    let mut d = vec![0u8; POOL_ACCOUNT_LEN];
    d[..8].copy_from_slice(&POOL_DISCRIMINATOR);
    w64(&mut d, 8, 400_000); // cliff fee numerator
    d[OFF_BASE_FEE_MODE] = base_fee_mode;
    d[OFF_PROTOCOL_FEE_PERCENT] = 20;
    w128(&mut d, OFF_INIT_SQRT_PRICE, Q64);
    wkey(&mut d, OFF_TOKEN_A_MINT, mint_a);
    wkey(&mut d, OFF_TOKEN_B_MINT, mint_b);
    wkey(&mut d, OFF_TOKEN_A_VAULT, vault_a);
    wkey(&mut d, OFF_TOKEN_B_VAULT, vault_b);
    w128(&mut d, OFF_LIQUIDITY, 1_000_000u128 * Q64);
    w128(&mut d, OFF_SQRT_MIN_PRICE, sqrt_min);
    w128(&mut d, OFF_SQRT_MAX_PRICE, sqrt_max);
    w128(&mut d, OFF_SQRT_PRICE, sqrt_price);
    w64(&mut d, OFF_ACTIVATION_POINT, 1);
    d[OFF_ACTIVATION_TYPE] = 1; // timestamp
    d[OFF_POOL_STATUS] = 0; // enable
    d[OFF_COLLECT_FEE_MODE] = collect_fee_mode;
    w64(&mut d, OFF_TOKEN_A_AMOUNT, 1_000_000);
    w64(&mut d, OFF_TOKEN_B_AMOUNT, 1_000_000);
    d[OFF_LAYOUT_VERSION] = 1;
    d
}

fn classic_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data
}

fn pool_vault_bytes(mint: &Pubkey, amount: u64) -> Vec<u8> {
    let (authority, _) = Pubkey::find_program_address(&[b"pool_authority"], &DAMM_V2_PROGRAM_ID);
    let mut data = vec![0u8; 165];
    data[..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(authority.as_ref());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = 1;
    data
}

fn snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *pubkey,
        owner: *owner,
        data: Arc::from(data),
        slot: Slot(100),
        write_version: WriteVersion(1),
        provider: ProviderId::new("fixture"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn build(
    sqrt_price: u128,
    collect_fee_mode: u8,
    base_fee_mode: u8,
) -> (DammV2Adapter, Pubkey, SnapshotView) {
    build_bounds(sqrt_price, 1, 1u128 << 100, collect_fee_mode, base_fee_mode)
}

fn build_bounds(
    sqrt_price: u128,
    sqrt_min: u128,
    sqrt_max: u128,
    collect_fee_mode: u8,
    base_fee_mode: u8,
) -> (DammV2Adapter, Pubkey, SnapshotView) {
    let adapter = DammV2Adapter::mainnet(0).expect("adapter");
    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let pool = Pubkey::new_unique();
    let vault_a = Pubkey::find_program_address(
        &[b"token_vault", mint_a.as_ref(), pool.as_ref()],
        &DAMM_V2_PROGRAM_ID,
    )
    .0;
    let vault_b = Pubkey::find_program_address(
        &[b"token_vault", mint_b.as_ref(), pool.as_ref()],
        &DAMM_V2_PROGRAM_ID,
    )
    .0;
    let bytes = pool_bytes(
        sqrt_price,
        sqrt_min,
        sqrt_max,
        collect_fee_mode,
        base_fee_mode,
        &mint_a,
        &mint_b,
        &vault_a,
        &vault_b,
    );
    let entries = vec![
        snap(&pool, &DAMM_V2_PROGRAM_ID, bytes),
        snap(&mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(
            &vault_a,
            &spl_token::ID,
            pool_vault_bytes(&mint_a, 1_000_000),
        ),
        snap(
            &vault_b,
            &spl_token::ID,
            pool_vault_bytes(&mint_b, 1_000_000),
        ),
    ]
    .into_iter()
    .map(|s| (s.pubkey, s))
    .collect::<HashMap<_, _>>();
    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(100),
            epoch: 0,
            unix_timestamp: 1_800_000_000,
        },
        entries,
    );
    (adapter, pool, view)
}

fn rate(depth: &PoolDepth) -> (u128, u128) {
    depth.marginal_rate
}

#[test]
fn marginal_rate_at_price_one_is_one_both_directions() {
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    // P = 1 -> both rates equal 1.
    assert_eq!(rate(&a), (Q64, Q64));
    assert_eq!(rate(&b), (Q64, Q64));
}

#[test]
fn marginal_rate_scales_correctly_above_and_below_one() {
    // P = 4 (sqrt = 2*Q64): A->B rate 4, B->A rate 1/4.
    let (adapter, pool, view) = build(2 * Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    assert_eq!(rate(&a), (1u128 << 66, Q64)); // 2^66 / 2^64 = 4
    assert_eq!(rate(&b), (1u128 << 62, Q64)); // 2^62 / 2^64 = 1/4

    // P = 2.25 (sqrt = 3*Q64/2): A->B rate 9/4, B->A rate 4/9 (floored).
    let (adapter, pool, view) = build(3 * Q64 / 2, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    assert_eq!(rate(&a), (9u128 << 62, Q64)); // 9*2^62 / 2^64 = 9/4
    assert_eq!(rate(&b), (8_198_552_921_648_689_607u128, Q64)); // floor(2^66/9) / 2^64 = 4/9

    // P = 1/4 (sqrt = Q64/2): A->B rate 1/4, B->A rate 4.
    let (adapter, pool, view) = build(Q64 / 2, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    assert_eq!(rate(&a), (1u128 << 62, Q64)); // 1/4
    assert_eq!(rate(&b), (4, 1)); // 4
}

#[test]
fn marginal_rate_reverse_consistency() {
    for &sqrt in &[Q64, 2 * Q64, Q64 / 2, 1u128 << 90, 1u128 << 60] {
        let (adapter, pool, view) = build(sqrt, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
        let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
        let b = adapter
            .depth_profile(&pool, &view, SwapForY(false))
            .unwrap();
        let (an, ad) = rate(&a);
        let (bn, bd) = rate(&b);
        assert!(an > 0 && ad > 0 && bn > 0 && bd > 0, "sqrt {sqrt}");
        // rate_a * rate_b == 1  <=>  an*bn == ad*bd (exact 256-bit products).
        assert_eq!(
            arb_math::mul_u256(an, bn),
            arb_math::mul_u256(ad, bd),
            "reverse consistency at sqrt {sqrt}"
        );
    }
}

#[test]
fn mechanism_classifies_from_pool_state() {
    // Compounding pool -> ConstantProduct.
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_COMPOUNDING, 0);
    assert_eq!(
        adapter.mechanism(&pool, &view),
        PoolMechanism::ConstantProduct
    );

    // Concentrated (both-token) pool -> ConcentratedRange (never ConstantProduct,
    // so the optimizer cannot apply the CPMM closed form to it).
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    assert_eq!(
        adapter.mechanism(&pool, &view),
        PoolMechanism::ConcentratedRange
    );
}

#[test]
fn rate_limiter_pool_quotes_flat_cliff_fee() {
    // base_fee_mode == 2 (RateLimiter, deprecated and removed in cp-amm
    // 0.2.6): existing pools charge cliff_fee_numerator flat. The quote
    // must match an otherwise-identical time-linear pool whose scheduler
    // is inactive (period_frequency == 0 in this fixture), which also
    // charges the same flat cliff.
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 2);
    let quote = adapter
        .quote_exact_in(&pool, &view, 100_000, SwapForY(true))
        .expect("rate limiter pool must quote flat cliff post-0.2.6");
    assert!(quote.amount_out > 0 && quote.amount_out < 100_000);
    let (flat_adapter, flat_pool, flat_view) = build(Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let flat_quote = flat_adapter
        .quote_exact_in(&flat_pool, &flat_view, 100_000, SwapForY(true))
        .expect("flat time-linear pool must quote");
    assert_eq!(
        quote.amount_out, flat_quote.amount_out,
        "RateLimiter flat-cliff quote must equal the flat time-linear quote"
    );
}

const COLLECT_FEE_MODE_ONLY_B: u8 = 1;

#[test]
fn mechanism_only_b_and_malformed() {
    // OnlyB is a concentrated (non-compounding) mode -> ConcentratedRange.
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_ONLY_B, 0);
    assert_eq!(
        adapter.mechanism(&pool, &view),
        PoolMechanism::ConcentratedRange
    );

    // Wrong owner -> decode fails -> Unknown (never ConstantProduct).
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_COMPOUNDING, 0);
    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let entries = vec![
        snap(&pool, &Pubkey::new_unique(), vec![0u8; POOL_ACCOUNT_LEN]),
        snap(&mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&mint_b, &spl_token::ID, classic_mint_bytes()),
    ]
    .into_iter()
    .map(|s| (s.pubkey, s))
    .collect::<HashMap<_, _>>();
    let bad_view = SnapshotView::new(view.clock, entries);

    assert_eq!(adapter.mechanism(&pool, &bad_view), PoolMechanism::Unknown);
}

#[test]
fn marginal_rate_extreme_prices_and_zero_liquidity() {
    // Largest price with both directions representable: P = 2^64 (sqrt = 2^96).
    // A->B rate = 2^64 (num/1); B->A rate = 2^-64 (1/2^64).
    let (adapter, pool, view) = build(1u128 << 96, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    assert_eq!(rate(&a), (1u128 << 64, 1));
    assert_eq!(rate(&b), (1, Q64));

    // Smallest price with both directions representable: P = 2^-64 (sqrt = 2^32).
    let (adapter, pool, view) = build(1u128 << 32, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    assert_eq!(rate(&a), (1, Q64));
    assert_eq!(rate(&b), (1u128 << 64, 1));

    // Beyond P = 2^64 the B->A rate underflows below 2^-64 and is reported as
    // unknown (0, 0) rather than a wrong value (P = 2^72, sqrt = 2^100).
    let (adapter, pool, view) = build(1u128 << 100, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let a = adapter.depth_profile(&pool, &view, SwapForY(true)).unwrap();
    let b = adapter
        .depth_profile(&pool, &view, SwapForY(false))
        .unwrap();
    assert_eq!(rate(&a), (1u128 << 72, 1));
    assert_eq!(rate(&b), (0, 0));
}

#[test]
fn concentrated_range_has_one_finite_boundary_and_compounding_has_none() {
    let (adapter, pool, view) = build_bounds(Q64, Q64 / 2, Q64 * 2, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let depth = adapter
        .depth_profile(&pool, &view, SwapForY(true))
        .expect("concentrated depth");
    let mut capacities = [0u128; 4];
    let count = adapter.swap_boundary_capacities(&pool, &view, SwapForY(true), &mut capacities);
    assert_eq!(count, 1);
    assert_eq!(capacities[0], depth.absorbable_input);
    assert!(capacities[0] > 0 && capacities[0] < u128::from(u64::MAX));
    assert_eq!(capacities[1], 0);

    // A range whose absorbable input does not fit in u64 is reported as
    // u64::MAX by the depth helper. That sentinel is not a measured edge.
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let mut saturated = [4u128; 4];
    assert_eq!(
        adapter.swap_boundary_capacities(&pool, &view, SwapForY(true), &mut saturated),
        0
    );
    assert_eq!(saturated, [0; 4]);

    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_COMPOUNDING, 0);
    let mut capacities = [7u128; 4];
    let count = adapter.swap_boundary_capacities(&pool, &view, SwapForY(true), &mut capacities);
    assert_eq!(
        adapter.mechanism(&pool, &view),
        PoolMechanism::ConstantProduct
    );
    assert_eq!(count, 0);
    assert_eq!(capacities, [0; 4]);
}

#[test]
fn depth_profile_none_on_invalid_bounds() {
    // sqrt_price outside [min, max] -> decode rejects -> depth_profile None.
    let (adapter, pool, view) = build(Q64, COLLECT_FEE_MODE_BOTH_TOKEN, 0);
    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let vault_a = Pubkey::new_unique();
    let vault_b = Pubkey::new_unique();
    let bytes2 = pool_bytes(
        1u128 << 101,
        1,
        1u128 << 100,
        COLLECT_FEE_MODE_BOTH_TOKEN,
        0,
        &mint_a,
        &mint_b,
        &vault_a,
        &vault_b,
    );
    let entries = vec![
        snap(&pool, &DAMM_V2_PROGRAM_ID, bytes2),
        snap(&mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(&vault_a, &spl_token::ID, vec![0u8; 165]),
        snap(&vault_b, &spl_token::ID, vec![0u8; 165]),
    ]
    .into_iter()
    .map(|s| (s.pubkey, s))
    .collect::<HashMap<_, _>>();
    let bad_view = SnapshotView::new(view.clock, entries);
    assert!(adapter
        .depth_profile(&pool, &bad_view, SwapForY(true))
        .is_none());
}
