//! Reference differential tests for `arb-raydium-stable`.
//!
//! Reference source:
//! - `raydium-sdk-V2` @ `50aba7c43ae9136e1dda3e71281c15f1a6d62555`
//!   (`src/raydium/liquidity/stable.ts` lookup-table binary search + linear interpolation).
//! - IMPORTANT: The on-chain Stable program (`5quBtoiQ...`) source is NOT
//!   public, and the official TS SDK computes in JS floating-point numbers.
//!   Therefore this adapter MUST remain `UNVERIFIED` until same-slot on-chain
//!   simulation proves integer rounding parity. The floating-point SDK comparison
//!   below lives ONLY in test code (never in production paths) to measure the
//!   raw-unit rounding gap between the conservative floor integer port and the
//!   JS SDK formula.

use arb_protocol_interface::{AdapterVerificationStatus, DexAdapter};
use arb_raydium_stable::{StableAdapter, AMM_INFO_LEN, STABLE_PROGRAM_ID, VERIFICATION_STATUS};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const SPL_TOKEN_ID: Pubkey = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022_ID: Pubkey = Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const AUTHORITY_SEED: &[u8] = b"amm authority";
const MODEL_HEADER_LEN: usize = 32;
const DATA_ELEMENT_LEN: usize = 24;

fn put_u64(d: &mut [u8], off: usize, v: u64) {
    d[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
fn put_pk(d: &mut [u8], off: usize, k: &Pubkey) {
    d[off..off + 32].copy_from_slice(k.as_ref());
}
fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>, slot: u64) -> (Pubkey, AccountSnapshot) {
    (
        pubkey,
        AccountSnapshot {
            pubkey,
            owner,
            data: Arc::from(data),
            slot: Slot(slot),
            write_version: WriteVersion(1),
            provider: ProviderId::new("diff-test"),
            received_at_ns: UnixTimestampNs(1),
        },
    )
}
fn token_acct(mint: &Pubkey, amount: u64) -> Vec<u8> {
    let mut d = vec![0u8; 165];
    put_pk(&mut d, 0, mint);
    put_u64(&mut d, 64, amount);
    d
}
fn mint_acct() -> Vec<u8> {
    let mut d = vec![0u8; 82];
    put_u64(&mut d, 36, 1_000_000_000_000);
    d[44] = 6;
    d[45] = 1;
    d
}

fn stable_table() -> [(u64, u64, u64); 5] {
    [
        (400_000, 1_600_000, 250_000),
        (600_000, 1_400_000, 428_571),
        (800_000, 1_200_000, 666_667),
        (1_000_000, 1_000_000, 1_000_000),
        (1_200_000, 800_000, 1_500_000),
    ]
}

fn build_view(
    coin_vault_amt: u64,
    pc_vault_amt: u64,
    need_coin: u64,
    need_pc: u64,
    elements: &[(u64, u64, u64)],
    coin_mint_owner: Pubkey,
) -> (Pubkey, SnapshotView) {
    let (_, bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &STABLE_PROGRAM_ID);
    let pool = Pubkey::new_unique();
    let coin = Pubkey::new_unique();
    let pc = Pubkey::new_unique();
    let coin_vault = Pubkey::new_unique();
    let pc_vault = Pubkey::new_unique();
    let model_key = Pubkey::new_unique();

    let mut pd = vec![0u8; AMM_INFO_LEN];
    put_u64(&mut pd, 0, 0);
    put_u64(&mut pd, 8, 3);
    put_u64(&mut pd, 16, u64::from(bump));
    put_u64(&mut pd, 160, 4);
    put_u64(&mut pd, 168, 10_000);
    put_u64(&mut pd, 176, 0);
    put_u64(&mut pd, 184, 10_000);
    put_u64(&mut pd, 192, 12);
    put_u64(&mut pd, 200, 100);
    put_u64(&mut pd, 208, 2); // swap fee 2/10,000
    put_u64(&mut pd, 216, 10_000);
    put_u64(&mut pd, 224, need_coin);
    put_u64(&mut pd, 232, need_pc);
    put_pk(&mut pd, 368, &coin_vault);
    put_pk(&mut pd, 400, &pc_vault);
    put_pk(&mut pd, 432, &coin);
    put_pk(&mut pd, 464, &pc);
    put_pk(&mut pd, 528, &model_key);

    let mut md = vec![0u8; MODEL_HEADER_LEN + elements.len() * DATA_ELEMENT_LEN];
    put_u64(&mut md, 0, 2);
    put_u64(&mut md, 8, 1);
    put_u64(&mut md, 16, 1_000_000); // multiplier
    put_u64(&mut md, 24, elements.len() as u64);
    for (i, (x, y, p)) in elements.iter().enumerate() {
        let off = MODEL_HEADER_LEN + i * DATA_ELEMENT_LEN;
        put_u64(&mut md, off, *x);
        put_u64(&mut md, off + 8, *y);
        put_u64(&mut md, off + 16, *p);
    }

    let map: HashMap<Pubkey, AccountSnapshot> = [
        snap(pool, STABLE_PROGRAM_ID, pd, 430_000_000),
        snap(coin, coin_mint_owner, mint_acct(), 430_000_000),
        snap(pc, SPL_TOKEN_ID, mint_acct(), 430_000_000),
        snap(
            coin_vault,
            SPL_TOKEN_ID,
            token_acct(&coin, coin_vault_amt),
            430_000_000,
        ),
        snap(
            pc_vault,
            SPL_TOKEN_ID,
            token_acct(&pc, pc_vault_amt),
            430_000_000,
        ),
        snap(model_key, STABLE_PROGRAM_ID, md, 430_000_000),
    ]
    .into_iter()
    .collect();
    (
        pool,
        SnapshotView::new(
            ClockContext {
                slot: Slot(430_000_000),
                epoch: 0,
                unix_timestamp: 1_766_000_000,
            },
            map,
        ),
    )
}

/// Test-only mirror of `raydium-sdk-V2` `stable.ts` `getDataByX` + `getDyByDxBaseIn`
/// floating-point calculation (including the conservative `less_trade` far-endpoint
/// price when `x` and `x + dx` stay within the same bracket).
fn test_only_sdk_float_dy(
    table: &[(u64, u64, u64)],
    x_real: f64,
    _y_real: f64,
    dx_after_fee: f64,
) -> f64 {
    let mult = 1_000_000.0_f64;
    let target_x = x_real + dx_after_fee;
    for w in table.windows(2) {
        let (x0, y0, _p0) = (w[0].0 as f64, w[0].1 as f64, w[0].2 as f64);
        let (x1, _y1, p1) = (w[1].0 as f64, w[1].1 as f64, w[1].2 as f64);
        if target_x >= x0 && target_x <= x1 {
            if x_real >= x0 && x_real <= x1 {
                // `less_trade == true`: SDK prices the trade at the far endpoint `p1`.
                return dx_after_fee * mult / p1;
            }
            let y2 = y0 - (target_x - x0) * mult / p1;
            return _y_real - y2;
        }
    }
    panic!("outside table");
}

/// Test-only mirror of `raydium-sdk-V2` `stable.ts` `getDataByY` + `getDxByDyBaseIn`
/// (price_up=false for Y->X; `less_trade` returns near endpoint `p0`).
fn test_only_sdk_float_dx(
    table: &[(u64, u64, u64)],
    _x_real: f64,
    y_real: f64,
    dy_after_fee: f64,
) -> f64 {
    let mult = 1_000_000.0_f64;
    let target_y = y_real + dy_after_fee;
    // y is descending in table.
    for w in table.windows(2) {
        let (_x0, y0, p0) = (w[0].0 as f64, w[0].1 as f64, w[0].2 as f64);
        let (x1, y1, _p1) = (w[1].0 as f64, w[1].1 as f64, w[1].2 as f64);
        if target_y <= y0 && target_y >= y1 {
            if y_real <= y0 && y_real >= y1 {
                // `less_trade == true`: SDK prices at `p0`.
                return dy_after_fee * p0 / mult;
            }
            let x2 = x1 - p0 * (target_y - y1) / mult;
            return _x_real - x2;
        }
    }
    panic!("outside table");
}

#[test]
fn verification_status_must_stay_unverified_until_onchain_simulation() {
    let adapter = StableAdapter::mainnet(0);
    assert_eq!(VERIFICATION_STATUS, AdapterVerificationStatus::Unverified);
    assert_eq!(
        adapter.verification_status(),
        AdapterVerificationStatus::Unverified
    );
    assert!(!adapter.verification_status().is_live_eligible());
}

#[test]
fn conservative_integer_port_matches_sdk_reference_within_floor_rounding_tolerance() {
    let adapter = StableAdapter::mainnet(0);
    let table = stable_table();
    let (pool, view) = build_view(1_000_000, 1_000_000, 0, 0, &table, SPL_TOKEN_ID);

    for amount_in in [5_000u64, 10_000, 50_000, 100_000, 150_000] {
        let q_xy = adapter
            .quote_exact_in(&pool, &view, amount_in, SwapForY::X_TO_Y)
            .expect("x->y");
        let q_yx = adapter
            .quote_exact_in(&pool, &view, amount_in, SwapForY::Y_TO_X)
            .expect("y->x");

        let fee_gross = (u128::from(amount_in) * 2).div_ceil(10_000) as u64;
        let after_fee = amount_in - fee_gross;
        let sdk_dy = test_only_sdk_float_dy(&table, 1_000_000.0, 1_000_000.0, after_fee as f64);
        let sdk_dy_floor = sdk_dy.floor() as u64;
        let sdk_dx = test_only_sdk_float_dx(&table, 1_000_000.0, 1_000_000.0, after_fee as f64);
        let sdk_dx_floor = sdk_dx.floor() as u64;
        let raw_delta_xy = q_xy.amount_out.abs_diff(sdk_dy_floor);
        let raw_delta_yx = q_yx.amount_out.abs_diff(sdk_dx_floor);

        // On balanced reserves `less_trade` conservatively uses the far endpoint
        // price (`p1=1.5` for X->Y, `p0=0.666667` for Y->X); exact raw match
        // against the SDK's `stable.ts` branch within <= 1 raw unit floor drift.
        assert!(
            raw_delta_xy <= 1,
            "x->y raw delta {raw_delta_xy} (got {}, sdk_dy_floor {sdk_dy_floor})",
            q_xy.amount_out
        );
        assert!(
            raw_delta_yx <= 1,
            "y->x raw delta {raw_delta_yx} (got {}, sdk_dx_floor {sdk_dx_floor})",
            q_yx.amount_out
        );
        assert_eq!(q_xy.fee + q_xy.protocol_fee, fee_gross);
        assert_eq!(q_xy.consumed_input, amount_in);
    }
}

#[test]
fn fail_closed_gates_reject_token2022_outside_table_pnl_and_unsorted_model() {
    let adapter = StableAdapter::mainnet(0);
    let table = stable_table();

    // Token-2022 mint rejected.
    let (p_t22, v_t22) = build_view(1_000_000, 1_000_000, 0, 0, &table, TOKEN_2022_ID);
    assert!(adapter
        .quote_exact_in(&p_t22, &v_t22, 10_000, SwapForY::X_TO_Y)
        .is_err());

    // Input outside lookup table bounds rejected (x max = 1.2M, y max = 1.6M).
    let (p_oob, v_oob) = build_view(1_000_000, 1_000_000, 0, 0, &table, SPL_TOKEN_ID);
    assert!(adapter
        .quote_exact_in(&p_oob, &v_oob, 300_000, SwapForY::X_TO_Y)
        .is_err());
    assert!(adapter
        .quote_exact_in(&p_oob, &v_oob, 700_000, SwapForY::Y_TO_X)
        .is_err());

    // Accrued PnL > vault balance rejected.
    let (p_pnl, v_pnl) = build_view(1_000, 1_000_000, 2_000, 0, &table, SPL_TOKEN_ID);
    assert!(adapter
        .quote_exact_in(&p_pnl, &v_pnl, 100, SwapForY::X_TO_Y)
        .is_err());

    // Unsorted lookup table rejected.
    let mut bad = table;
    bad.swap(1, 2);
    let (p_bad, v_bad) = build_view(1_000_000, 1_000_000, 0, 0, &bad, SPL_TOKEN_ID);
    assert!(adapter
        .quote_exact_in(&p_bad, &v_bad, 10_000, SwapForY::X_TO_Y)
        .is_err());

    // Input fully consumed by fee (1 lamport at 2/10,000 ceil -> fee = 1) rejected.
    assert!(adapter
        .quote_exact_in(&p_oob, &v_oob, 1, SwapForY::X_TO_Y)
        .is_err());
}
