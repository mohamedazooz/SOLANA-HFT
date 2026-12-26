//! Reference differential tests for `arb-meteora-dlmm-pro`.
//!
//! Reference source:
//! - `MeteoraAg/dlmm-pro-sdk` @ `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`
//!   (`dlmm-pro-commons`).
//! - Independent constant-liquidity Q64.64 single-range reference calculation
//!   (using `ruint::U256` directly — zero shared code with the adapter's internal
//!   math helpers).
//! - Also records the pinned SDK Devnet smoke quote metadata from `solana-info`
//!   @ `d4d620b` (`DEVNET-DLMM-PRO-SMOKE-RESULT.json`, slot `531681263`,
//!   pool `14dugAq7TcLCLpbbcPUQGHbfMtKFXAxL8aDRSnQqKs3J`, in=`1_000_000`,
//!   out=`849_179_579`, mmFee=`8_000`, protocolFee=`2_000`, amountLeft=`0`).
//!   Because raw account bytes at slot `531681263` are NOT archived in the repo,
//!   that record cannot be replayed offline and this adapter stays
//!   `REFERENCE_TESTED` (NOT `ONCHAIN_DIFFERENTIAL_VERIFIED` or `LIVE_APPROVED`).

use arb_meteora_dlmm_pro::{
    derive_tick_array, get_sqrt_price_from_tick_id, DlmmProAdapter, DLMM_PRO_PROGRAM_ID,
    POOL_DISCRIMINATOR, POOL_INIT_SPACE, TICK_ARRAY_DISCRIMINATOR, TICK_ARRAY_INIT_SPACE,
    VERIFICATION_STATUS,
};
use arb_protocol_interface::{AdapterVerificationStatus, DexAdapter};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use ruint::aliases::U256;
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const SPL_TOKEN_ID: Pubkey = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const FEE_DEN: u128 = 1_000_000_000;
const TICK_INIT_SPACE: usize = 160;
const BITMAP_SIZE: i32 = 512;

fn put_u64(d: &mut [u8], off: usize, v: u64) {
    d[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
fn put_u128(d: &mut [u8], off: usize, v: u128) {
    d[off..off + 16].copy_from_slice(&v.to_le_bytes());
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

/// Independent constant-liquidity exact-in swap reference (Q64.64, fee-on-output).
///
/// - X -> Y: `sqrt_next = ceil(L * 2^64 * sqrt_p / (L * 2^64 + dx * sqrt_p))`,
///   `dy_gross = floor(L * (sqrt_p - sqrt_next) / 2^64)`
/// - Y -> X: `sqrt_next = sqrt_p + floor(dy * 2^64 / L)`,
///   `dx_gross = floor(L * 2^64 * (sqrt_next - sqrt_p) / (sqrt_p * sqrt_next))`
fn ref_single_range_fee_on_output(
    liquidity: u128,
    sqrt_p: u128,
    amount_in: u64,
    fee_num: u64,
    x_to_y: bool,
) -> (u64, u64, u64) {
    let l = U256::from(liquidity);
    let sp = U256::from(sqrt_p);
    let q64 = U256::from(1u128 << 64);
    let dy_or_dx_gross = if x_to_y {
        let num = l * q64 * sp;
        let den = l * q64 + U256::from(amount_in) * sp;
        let next_sp = num.div_ceil(den);
        let out = (l * (sp - next_sp)) / q64;
        u64::try_from(out).unwrap()
    } else {
        let delta_sp = (U256::from(amount_in) * q64) / l;
        let next_sp = sp + delta_sp;
        let out = (l * q64 * (next_sp - sp)) / (sp * next_sp);
        u64::try_from(out).unwrap()
    };
    let gross_fee =
        (U256::from(dy_or_dx_gross) * U256::from(fee_num)).div_ceil(U256::from(FEE_DEN));
    let gross_fee_u64 = u64::try_from(gross_fee).unwrap();
    // Standard MM protocol fee = 10% (1,000 bps) of gross fee (floor).
    let protocol_fee =
        u64::try_from((U256::from(gross_fee_u64) * U256::from(1_000u64)) / U256::from(10_000u64))
            .unwrap();
    let mm_fee = gross_fee_u64 - protocol_fee;
    let net_out = dy_or_dx_gross - gross_fee_u64;
    (net_out, mm_fee, protocol_fee)
}

fn build_pool_view(
    liquidity: u128,
    fee_num: u64,
    tick_lo: i32,
    tick_hi: i32,
    slot: u64,
) -> (Pubkey, SnapshotView) {
    let pool = Pubkey::new_unique();
    let token_x = Pubkey::new_unique();
    let token_y = Pubkey::new_unique();

    let mut pd = vec![0u8; 8 + POOL_INIT_SPACE];
    pd[..8].copy_from_slice(&POOL_DISCRIMINATOR);
    put_pk(&mut pd, 8, &token_x);
    put_pk(&mut pd, 40, &token_y);
    pd[168] = 0; // fixed base fee mode
    put_u64(&mut pd, 169, fee_num);
    put_u128(&mut pd, 328, liquidity);
    put_u128(&mut pd, 344, 1u128 << 64);
    put_u128(&mut pd, 360, 1u128 << 64); // sqrt_price = 1.0 (tick 0)
    let bit_off = BITMAP_SIZE as usize;
    put_u64(&mut pd, 408 + (bit_off / 64) * 8, 1u64 << (bit_off % 64));
    pd[560..564].copy_from_slice(&0i32.to_le_bytes());
    pd[564..566].copy_from_slice(&1u16.to_le_bytes());
    pd[566..568].copy_from_slice(&0u16.to_le_bytes());
    pd[573] = 1; // timestamp activation
    pd[574] = 0; // collect_fee_mode = OutputToken

    let ticks = [
        (tick_lo, liquidity as i128, liquidity),
        (tick_hi, -(liquidity as i128), liquidity),
    ];
    let mut tad = vec![0u8; 8 + TICK_ARRAY_INIT_SPACE + ticks.len() * TICK_INIT_SPACE];
    tad[..8].copy_from_slice(&TICK_ARRAY_DISCRIMINATOR);
    put_pk(&mut tad, 8, &pool);
    tad[40..44].copy_from_slice(&0i32.to_le_bytes());
    for (i, (tid, net, gross)) in ticks.iter().enumerate() {
        let s = 8 + TICK_ARRAY_INIT_SPACE + i * TICK_INIT_SPACE;
        put_u128(&mut tad, s, get_sqrt_price_from_tick_id(*tid));
        put_u128(&mut tad, s + 16, *net as u128);
        put_u128(&mut tad, s + 32, *gross);
        tad[s + 88..s + 92].copy_from_slice(&tid.to_le_bytes());
    }
    let mut mx = vec![0u8; 82];
    put_u64(&mut mx, 36, 1_000_000_000_000);
    mx[44] = 9;
    mx[45] = 1;

    let array_pda = derive_tick_array(&pool, 0);
    let map: HashMap<Pubkey, AccountSnapshot> = [
        snap(pool, DLMM_PRO_PROGRAM_ID, pd, slot),
        snap(token_x, SPL_TOKEN_ID, mx.clone(), slot),
        snap(token_y, SPL_TOKEN_ID, mx, slot),
        snap(array_pda, DLMM_PRO_PROGRAM_ID, tad, slot),
    ]
    .into_iter()
    .collect();
    (
        pool,
        SnapshotView::new(
            ClockContext {
                slot: Slot(slot),
                epoch: 0,
                unix_timestamp: 1_766_000_000,
            },
            map,
        ),
    )
}

#[test]
fn verification_status_is_reference_tested_and_not_live_eligible() {
    let adapter = DlmmProAdapter::mainnet(0);
    assert_eq!(
        VERIFICATION_STATUS,
        AdapterVerificationStatus::ReferenceTested
    );
    assert_eq!(
        adapter.verification_status(),
        AdapterVerificationStatus::ReferenceTested
    );
    assert!(!adapter.verification_status().is_live_eligible());
}

#[test]
fn differential_vectors_match_independent_q64_reference_within_1_raw_unit() {
    let adapter = DlmmProAdapter::mainnet(0);
    let liquidity = 1_000_000_000_000u128;
    let fee_configs = [1_000_000u64, 2_500_000, 10_000_000]; // 0.1%, 0.25%, 1.0%
                                                             // Stay inside [-10, +10] tick range for single-range differential check.
    let amounts = [100u64, 1_000, 10_000, 100_000, 250_000, 400_000];

    for fee_num in fee_configs {
        let (pool, view) = build_pool_view(liquidity, fee_num, -10, 10, 531_681_263);
        for dir in [SwapForY::X_TO_Y, SwapForY::Y_TO_X] {
            for amount_in in amounts {
                let q = adapter
                    .quote_exact_in(&pool, &view, amount_in, dir)
                    .unwrap_or_else(|e| {
                        panic!(
                            "quote failed fee={fee_num} dir={} in={amount_in}: {e}",
                            dir.0
                        )
                    });
                let (exp_out, exp_mm_fee, exp_proto_fee) = ref_single_range_fee_on_output(
                    liquidity,
                    1u128 << 64,
                    amount_in,
                    fee_num,
                    dir.0,
                );
                let out_delta = q.amount_out.abs_diff(exp_out);
                let fee_delta = (q.fee + q.protocol_fee).abs_diff(exp_mm_fee + exp_proto_fee);
                assert!(
                    out_delta <= 1,
                    "raw output delta {out_delta} > 1 (got {}, ref {exp_out}, fee={fee_num}, dir={}, in={amount_in})",
                    q.amount_out,
                    dir.0
                );
                assert!(
                    fee_delta <= 1,
                    "raw fee delta {fee_delta} > 1 (got {}, ref {})",
                    q.fee + q.protocol_fee,
                    exp_mm_fee + exp_proto_fee
                );
                assert_eq!(q.consumed_input, amount_in);
                assert!(q.protocol_fee.abs_diff(exp_proto_fee) <= 1);
            }
        }
    }
}

#[test]
fn partial_consumption_past_tick_arrays_rejects_fail_closed() {
    let adapter = DlmmProAdapter::mainnet(0);
    let (pool, view) = build_pool_view(1_000_000_000_000, 2_500_000, -10, 10, 531_681_263);
    // Input far larger than liquidity in ticks [-10, 10] must reject (NotConsumingFullAmountIn).
    assert!(adapter
        .quote_exact_in(&pool, &view, 1_000_000_000, SwapForY::X_TO_Y)
        .is_err());
    assert!(adapter
        .quote_exact_in(&pool, &view, 1_000_000_000, SwapForY::Y_TO_X)
        .is_err());
}

#[test]
fn zero_input_rejects_fail_closed() {
    let adapter = DlmmProAdapter::mainnet(0);
    let (pool, view) = build_pool_view(1_000_000_000_000, 2_500_000, -10, 10, 531_681_263);
    assert!(adapter
        .quote_exact_in(&pool, &view, 0, SwapForY::X_TO_Y)
        .is_err());
}
