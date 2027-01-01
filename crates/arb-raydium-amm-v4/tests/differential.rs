//! Reference differential tests for `arb-raydium-amm-v4`.
//!
//! Reference source:
//! - `raydium-io/raydium-amm` (`master`, retrieved 2026-12-22):
//!   `program/src/processor.rs::process_swap_base_in_v2` & `program/src/math.rs`.
//! - Independent integer reimplementation (ceil gross fee on input, floor
//!   constant-product output, floor PnL split, accrued `need_take_pnl_*` netted
//!   from vault balances).
//!
//! IMPORTANT: Upstream `raydium-amm` is unpinned (`master`), and no same-slot
//! on-chain execution/simulation ran here, so status stays `REFERENCE_TESTED`.

use arb_protocol_interface::{AdapterVerificationStatus, DexAdapter};
use arb_raydium_amm_v4::{AmmV4Adapter, AMM_INFO_LEN, AMM_V4_PROGRAM_ID, VERIFICATION_STATUS};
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

/// Independent Raydium AMM v4 SwapBaseInV2 reference.
#[allow(clippy::too_many_arguments)]
fn ref_amm_v4_quote(
    coin_vault: u64,
    pc_vault: u64,
    need_coin: u64,
    need_pc: u64,
    swap_num: u64,
    swap_den: u64,
    pnl_num: u64,
    pnl_den: u64,
    amount_in: u64,
    coin_to_pc: bool,
) -> Option<(u64, u64, u64)> {
    let coin_r = coin_vault.checked_sub(need_coin)?;
    let pc_r = pc_vault.checked_sub(need_pc)?;
    let (in_r, out_r) = if coin_to_pc {
        (coin_r, pc_r)
    } else {
        (pc_r, coin_r)
    };
    if in_r == 0 || out_r == 0 || amount_in == 0 {
        return None;
    }
    let fee_prod = u128::from(amount_in) * u128::from(swap_num);
    let den = u128::from(swap_den);
    let fee_gross = fee_prod.div_ceil(den);
    let fee_gross = u64::try_from(fee_gross).ok()?;
    let after_fee = amount_in.checked_sub(fee_gross)?;
    let out = u64::try_from(
        (u128::from(out_r) * u128::from(after_fee)) / (u128::from(in_r) + u128::from(after_fee)),
    )
    .ok()?;
    if out == 0 || out >= out_r {
        return None;
    }
    let proto_fee =
        u64::try_from((u128::from(fee_gross) * u128::from(pnl_num)) / u128::from(pnl_den)).ok()?;
    let lp_fee = fee_gross.checked_sub(proto_fee)?;
    Some((out, lp_fee, proto_fee))
}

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
    // Phase 21 P1-8: vault fixtures carry the canonical AMM authority PDA
    // (offset 32) and Initialized state (byte 108 == 1).
    let (authority, _) = Pubkey::find_program_address(&[AUTHORITY_SEED], &AMM_V4_PROGRAM_ID);
    put_pk(&mut d, 32, &authority);
    put_u64(&mut d, 64, amount);
    d[108] = 1;
    d
}
fn mint_acct() -> Vec<u8> {
    let mut d = vec![0u8; 82];
    put_u64(&mut d, 36, 1_000_000_000_000);
    d[44] = 6;
    d[45] = 1;
    d
}

#[allow(clippy::too_many_arguments)]
fn build_view(
    coin_vault_amt: u64,
    pc_vault_amt: u64,
    need_coin: u64,
    need_pc: u64,
    swap_num: u64,
    swap_den: u64,
    pnl_num: u64,
    pnl_den: u64,
    status: u64,
    open_time: u64,
    coin_mint_owner: Pubkey,
    now: i64,
) -> (Pubkey, SnapshotView) {
    let (_, bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &AMM_V4_PROGRAM_ID);
    let pool = Pubkey::new_unique();
    let coin = Pubkey::new_unique();
    let pc = Pubkey::new_unique();
    let coin_vault = Pubkey::new_unique();
    let pc_vault = Pubkey::new_unique();
    let mut d = vec![0u8; AMM_INFO_LEN];
    put_u64(&mut d, 0, status);
    put_u64(&mut d, 8, u64::from(bump));
    put_u64(&mut d, 128, 5);
    put_u64(&mut d, 136, 10_000);
    put_u64(&mut d, 144, swap_num);
    put_u64(&mut d, 152, swap_den);
    put_u64(&mut d, 160, pnl_num);
    put_u64(&mut d, 168, pnl_den);
    put_u64(&mut d, 176, swap_num);
    put_u64(&mut d, 184, swap_den);
    put_u64(&mut d, 192, need_coin);
    put_u64(&mut d, 200, need_pc);
    put_u64(&mut d, 224, open_time);
    put_pk(&mut d, 336, &coin_vault);
    put_pk(&mut d, 368, &pc_vault);
    put_pk(&mut d, 400, &coin);
    put_pk(&mut d, 432, &pc);

    let map: HashMap<Pubkey, AccountSnapshot> = [
        snap(pool, AMM_V4_PROGRAM_ID, d, 420_000_000),
        snap(coin, coin_mint_owner, mint_acct(), 420_000_000),
        snap(pc, SPL_TOKEN_ID, mint_acct(), 420_000_000),
        snap(
            coin_vault,
            SPL_TOKEN_ID,
            token_acct(&coin, coin_vault_amt),
            420_000_000,
        ),
        snap(
            pc_vault,
            SPL_TOKEN_ID,
            token_acct(&pc, pc_vault_amt),
            420_000_000,
        ),
    ]
    .into_iter()
    .collect();
    (
        pool,
        SnapshotView::new(
            ClockContext {
                slot: Slot(420_000_000),
                epoch: 0,
                unix_timestamp: now,
            },
            map,
        ),
    )
}

#[test]
fn verification_status_is_reference_tested_and_not_live_eligible() {
    let adapter = AmmV4Adapter::mainnet(0);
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
fn differential_vectors_match_raw_units_exact_zero_delta() {
    let adapter = AmmV4Adapter::mainnet(0);
    let fee_configs = [
        (25u64, 10_000u64, 12u64, 100u64),
        (30, 10_000, 15, 100),
        (1, 10_000, 0, 100),
    ];
    let amounts = [
        1u64,
        2,
        399,
        400,
        401,
        10_000,
        987_654,
        50_000_000,
        500_000_000,
    ];

    for (sn, sd, pn, pd) in fee_configs {
        let (pool, view) = build_view(
            100_500_000,
            250_750_000,
            500_000,
            750_000,
            sn,
            sd,
            pn,
            pd,
            6, // SwapOnly
            0,
            SPL_TOKEN_ID,
            1_766_000_000,
        );
        for dir in [SwapForY::X_TO_Y, SwapForY::Y_TO_X] {
            for amount_in in amounts {
                let expected = ref_amm_v4_quote(
                    100_500_000,
                    250_750_000,
                    500_000,
                    750_000,
                    sn,
                    sd,
                    pn,
                    pd,
                    amount_in,
                    dir.0,
                );
                let actual = adapter.quote_exact_in(&pool, &view, amount_in, dir);
                match expected {
                    Some((exp_out, exp_lp, exp_proto)) => {
                        let q = actual.unwrap();
                        assert_eq!(q.amount_out, exp_out, "raw output delta != 0");
                        assert_eq!(q.consumed_input, amount_in);
                        assert_eq!(q.fee, exp_lp);
                        assert_eq!(q.protocol_fee, exp_proto);
                    }
                    None => {
                        assert!(actual.is_err());
                    }
                }
            }
        }
    }
}

#[test]
fn fail_closed_gates_reject_token2022_pnl_exceeding_vault_and_inactive_pool() {
    let adapter = AmmV4Adapter::mainnet(0);
    // Token-2022 mint rejected.
    let (p_t22, v_t22) = build_view(
        1_000_000,
        1_000_000,
        0,
        0,
        25,
        10_000,
        12,
        100,
        1,
        0,
        TOKEN_2022_ID,
        100,
    );
    assert!(adapter
        .quote_exact_in(&p_t22, &v_t22, 10_000, SwapForY::X_TO_Y)
        .is_err());

    // Accrued PnL > vault balance rejected.
    let (p_pnl, v_pnl) = build_view(
        1_000,
        1_000_000,
        2_000,
        0,
        25,
        10_000,
        12,
        100,
        1,
        0,
        SPL_TOKEN_ID,
        100,
    );
    assert!(adapter
        .quote_exact_in(&p_pnl, &v_pnl, 10, SwapForY::X_TO_Y)
        .is_err());

    // WaitingTrade before open_time rejected.
    let (p_wait, v_wait) = build_view(
        1_000_000,
        1_000_000,
        0,
        0,
        25,
        10_000,
        12,
        100,
        7,
        500,
        SPL_TOKEN_ID,
        100,
    );
    assert!(adapter
        .quote_exact_in(&p_wait, &v_wait, 10_000, SwapForY::X_TO_Y)
        .is_err());

    // Exact 1-unit input where fee rounds up to 1 leaves after_fee = 0 -> zero output rejected.
    let (p_tiny, v_tiny) = build_view(
        1_000_000,
        1_000_000,
        0,
        0,
        25,
        10_000,
        12,
        100,
        1,
        0,
        SPL_TOKEN_ID,
        100,
    );
    assert!(adapter
        .quote_exact_in(&p_tiny, &v_tiny, 1, SwapForY::X_TO_Y)
        .is_err());
}
