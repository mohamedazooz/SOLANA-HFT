//! Reference differential tests for `arb-meteora-damm-v1`.
//!
//! Reference source:
//! - `MeteoraAg/damm-v1-sdk` @ `5386170f55d32deed0b4a128a36fd6a34d339610`
//! - Independent integer reimplementation of `dynamic-amm-quote::compute_quote`,
//!   `PoolFees::calculate_fee`, `LockedProfitTracker`, and `spl-token-swap`'s
//!   `CheckedCeilDiv` constant-product swap formula.
//!
//! IMPORTANT: These are **REFERENCE_TESTED** differential vectors in raw integer
//! units — NOT same-slot on-chain program execution proofs. The on-chain
//! processor source is not public and no LiteSVM/RPC execution ran here.

use arb_meteora_damm_v1::{
    DammV1Adapter, DAMM_V1_PROGRAM_ID, DYNAMIC_VAULT_PROGRAM_ID, POOL_DISCRIMINATOR,
    VAULT_DISCRIMINATOR, VERIFICATION_STATUS,
};
use arb_protocol_interface::{AdapterVerificationStatus, DexAdapter};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const SPL_TOKEN_ID: Pubkey = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const TOKEN_2022_ID: Pubkey = Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
const LOCKED_PROFIT_DEN: u128 = 1_000_000_000_000;
const BASE_NOW: i64 = 1_766_000_000;

/// Independent reference: `PoolFees::calculate_fee` (floor with min 1 when nonzero).
fn ref_calc_fee(amount: u128, num: u128, den: u128) -> u128 {
    if num == 0 || amount == 0 {
        return 0;
    }
    let f = (amount * num) / den;
    if f == 0 {
        1
    } else {
        f
    }
}

/// Independent reference: `spl-math` `CheckedCeilDiv`.
fn ref_ceil_div(a: u128, b: u128) -> Option<u128> {
    let mut q = a / b;
    if q == 0 {
        return None;
    }
    if !a.is_multiple_of(b) {
        q += 1;
    }
    Some(q)
}

#[derive(Clone, Copy)]
struct RefVault {
    total: u64,
    lp_supply: u64,
    pool_lp: u64,
    last_locked: u64,
    last_report: u64,
    degradation: u64,
    token_vault_balance: u64,
}

impl RefVault {
    fn unlocked(&self, now: u64, total: u64) -> u64 {
        let elapsed = u128::from(now.saturating_sub(self.last_report));
        let ratio = elapsed * u128::from(self.degradation);
        if ratio > LOCKED_PROFIT_DEN {
            return total;
        }
        let locked =
            (u128::from(self.last_locked) * (LOCKED_PROFIT_DEN - ratio)) / LOCKED_PROFIT_DEN;
        total - u64::try_from(locked).unwrap()
    }

    fn amount_by_share(&self, now: u64, total: u64, share: u64, supply: u64) -> u64 {
        let unlocked = u128::from(self.unlocked(now, total));
        u64::try_from((u128::from(share) * unlocked) / u128::from(supply)).unwrap()
    }

    fn unmint(&self, now: u64, out_token: u64, supply: u64) -> u64 {
        let unlocked = u128::from(self.unlocked(now, self.total));
        u64::try_from((u128::from(out_token) * u128::from(supply)) / unlocked).unwrap()
    }
}

/// Independent raw-unit reference quote matching `dynamic-amm-quote`.
#[allow(clippy::too_many_arguments)]
fn ref_damm_v1_quote(
    va: RefVault,
    vb: RefVault,
    trade_num: u64,
    trade_den: u64,
    proto_num: u64,
    proto_den: u64,
    amount_in: u64,
    now: u64,
    a_to_b: bool,
) -> Option<(u64, u64, u64)> {
    let ta = va.amount_by_share(now, va.total, va.pool_lp, va.lp_supply);
    let tb = vb.amount_by_share(now, vb.total, vb.pool_lp, vb.lp_supply);
    let (in_v, out_v, in_tot, out_tot) = if a_to_b {
        (va, vb, ta, tb)
    } else {
        (vb, va, tb, ta)
    };
    let trade_gross = ref_calc_fee(
        u128::from(amount_in),
        u128::from(trade_num),
        u128::from(trade_den),
    );
    let proto_fee = ref_calc_fee(trade_gross, u128::from(proto_num), u128::from(proto_den));
    let lp_fee = trade_gross.checked_sub(proto_fee)?;
    let in_after_proto = amount_in.checked_sub(u64::try_from(proto_fee).ok()?)?;
    let in_lp = in_v.unmint(now, in_after_proto, in_v.lp_supply);
    let mutated_total = in_v.total.checked_add(in_after_proto)?;
    let after_in = in_v.amount_by_share(
        now,
        mutated_total,
        in_v.pool_lp + in_lp,
        in_v.lp_supply + in_lp,
    );
    let actual_in = after_in.checked_sub(in_tot)?;
    let actual_after_fee = actual_in.checked_sub(u64::try_from(lp_fee).ok()?)?;
    let k = u128::from(in_tot) * u128::from(out_tot);
    let new_out = ref_ceil_div(k, u128::from(in_tot) + u128::from(actual_after_fee))?;
    let swapped = u128::from(out_tot).checked_sub(new_out)?;
    if swapped == 0 {
        return None;
    }
    let out_lp = out_v.unmint(now, u64::try_from(swapped).ok()?, out_v.lp_supply);
    let out_amt = out_v.amount_by_share(now, out_v.total, out_lp, out_v.lp_supply);
    if out_amt == 0 || out_amt >= out_v.token_vault_balance {
        return None;
    }
    Some((
        out_amt,
        u64::try_from(lp_fee).ok()?,
        u64::try_from(proto_fee).ok()?,
    ))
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
    put_u64(&mut d, 64, amount);
    d
}
fn mint_acct(supply: u64, decimals: u8) -> Vec<u8> {
    let mut d = vec![0u8; 82];
    put_u64(&mut d, 36, supply);
    d[44] = decimals;
    d[45] = 1;
    d
}

#[allow(clippy::too_many_arguments)]
fn build_view(
    va: RefVault,
    vb: RefVault,
    trade_num: u64,
    trade_den: u64,
    proto_num: u64,
    proto_den: u64,
    stable: bool,
    partner_fee: u64,
    mint_a_owner: Pubkey,
    slot: u64,
    now: i64,
) -> (Pubkey, SnapshotView) {
    let pool = Pubkey::new_unique();
    let token_a = Pubkey::new_unique();
    let token_b = Pubkey::new_unique();
    let a_vault = Pubkey::new_unique();
    let b_vault = Pubkey::new_unique();
    let a_vault_lp = Pubkey::new_unique();
    let b_vault_lp = Pubkey::new_unique();
    let proto_a = Pubkey::new_unique();
    let proto_b = Pubkey::new_unique();
    let a_tok_vault = Pubkey::new_unique();
    let b_tok_vault = Pubkey::new_unique();
    let a_lp_mint = Pubkey::new_unique();
    let b_lp_mint = Pubkey::new_unique();

    let mut pd = vec![0u8; if stable { 925 } else { 875 }];
    pd[..8].copy_from_slice(&POOL_DISCRIMINATOR);
    put_pk(&mut pd, 40, &token_a);
    put_pk(&mut pd, 72, &token_b);
    put_pk(&mut pd, 104, &a_vault);
    put_pk(&mut pd, 136, &b_vault);
    put_pk(&mut pd, 168, &a_vault_lp);
    put_pk(&mut pd, 200, &b_vault_lp);
    pd[233] = 1;
    put_pk(&mut pd, 234, &proto_a);
    put_pk(&mut pd, 266, &proto_b);
    put_u64(&mut pd, 330, trade_num);
    put_u64(&mut pd, 338, trade_den);
    put_u64(&mut pd, 346, proto_num);
    put_u64(&mut pd, 354, proto_den);
    put_u64(&mut pd, 403, 0);
    pd[475] = 1; // timestamp activation
    put_u64(&mut pd, 476, partner_fee);
    pd[874] = u8::from(stable);

    let make_vault = |v: RefVault, tok_vault: &Pubkey, mint: &Pubkey, lp_mint: &Pubkey| {
        let mut vd = vec![0u8; 1227];
        vd[..8].copy_from_slice(&VAULT_DISCRIMINATOR);
        vd[8] = 1;
        put_u64(&mut vd, 11, v.total);
        put_pk(&mut vd, 19, tok_vault);
        put_pk(&mut vd, 83, mint);
        put_pk(&mut vd, 115, lp_mint);
        vd[1075] = 1;
        put_u64(&mut vd, 1076, v.lp_supply);
        put_u64(&mut vd, 1203, v.last_locked);
        put_u64(&mut vd, 1211, v.last_report);
        put_u64(&mut vd, 1219, v.degradation);
        vd
    };

    let entries = vec![
        snap(pool, DAMM_V1_PROGRAM_ID, pd, slot),
        snap(token_a, mint_a_owner, mint_acct(1_000_000_000, 6), slot),
        snap(token_b, SPL_TOKEN_ID, mint_acct(1_000_000_000, 6), slot),
        snap(
            a_vault,
            DYNAMIC_VAULT_PROGRAM_ID,
            make_vault(va, &a_tok_vault, &token_a, &a_lp_mint),
            slot,
        ),
        snap(
            b_vault,
            DYNAMIC_VAULT_PROGRAM_ID,
            make_vault(vb, &b_tok_vault, &token_b, &b_lp_mint),
            slot,
        ),
        snap(
            a_vault_lp,
            SPL_TOKEN_ID,
            token_acct(&a_lp_mint, va.pool_lp),
            slot,
        ),
        snap(
            b_vault_lp,
            SPL_TOKEN_ID,
            token_acct(&b_lp_mint, vb.pool_lp),
            slot,
        ),
        snap(
            a_tok_vault,
            SPL_TOKEN_ID,
            token_acct(&token_a, va.token_vault_balance),
            slot,
        ),
        snap(
            b_tok_vault,
            SPL_TOKEN_ID,
            token_acct(&token_b, vb.token_vault_balance),
            slot,
        ),
        snap(a_lp_mint, SPL_TOKEN_ID, mint_acct(va.lp_supply, 6), slot),
        snap(b_lp_mint, SPL_TOKEN_ID, mint_acct(vb.lp_supply, 6), slot),
    ];
    let map: HashMap<Pubkey, AccountSnapshot> = entries.into_iter().collect();
    (
        pool,
        SnapshotView::new(
            ClockContext {
                slot: Slot(slot),
                epoch: 0,
                unix_timestamp: now,
            },
            map,
        ),
    )
}

#[test]
fn verification_status_is_reference_tested_and_not_live_eligible() {
    let adapter = DammV1Adapter::mainnet(0);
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
fn differential_vectors_match_raw_units_across_amounts_directions_fees_and_locked_profit() {
    let adapter = DammV1Adapter::mainnet(0);
    let slot = 410_000_001u64;
    let va = RefVault {
        total: 50_000_000,
        lp_supply: 25_000_000,
        pool_lp: 10_000_000,
        last_locked: 1_000_000,
        last_report: (BASE_NOW - 100) as u64,
        degradation: 5_000_000_000, // 50% degraded after 100s
        token_vault_balance: 50_000_000,
    };
    let vb = RefVault {
        total: 80_000_000,
        lp_supply: 40_000_000,
        pool_lp: 20_000_000,
        last_locked: 2_000_000,
        last_report: (BASE_NOW - 50) as u64,
        degradation: 10_000_000_000, // 50% degraded after 50s
        token_vault_balance: 80_000_000,
    };

    let fee_configs = [
        (25u64, 10_000u64, 20u64, 100u64),
        (100, 10_000, 25, 100),
        (3, 10_000, 0, 100),
    ];
    let amounts = [1u64, 10, 100, 1_000, 12_345, 500_000, 5_000_000, 15_000_000];

    for (tn, td, pn, pd) in fee_configs {
        let (pool, view) = build_view(
            va,
            vb,
            tn,
            td,
            pn,
            pd,
            false,
            0,
            SPL_TOKEN_ID,
            slot,
            BASE_NOW,
        );
        for dir in [SwapForY::X_TO_Y, SwapForY::Y_TO_X] {
            for amount_in in amounts {
                let expected =
                    ref_damm_v1_quote(va, vb, tn, td, pn, pd, amount_in, BASE_NOW as u64, dir.0);
                let actual = adapter.quote_exact_in(&pool, &view, amount_in, dir);
                match expected {
                    Some((exp_out, exp_lp_fee, exp_proto_fee)) => {
                        let q = actual.unwrap_or_else(|e| {
                            panic!(
                                "expected ok for fee={tn}/{td} dir={} in={amount_in}: {e}",
                                dir.0
                            )
                        });
                        assert_eq!(
                            q.amount_out, exp_out,
                            "raw output delta != 0 (in={amount_in}, dir={})",
                            dir.0
                        );
                        assert_eq!(q.consumed_input, amount_in);
                        assert_eq!(q.fee, exp_lp_fee);
                        assert_eq!(q.protocol_fee, exp_proto_fee);
                    }
                    None => {
                        assert!(
                            actual.is_err(),
                            "expected fail-closed reject for in={amount_in}, dir={}",
                            dir.0
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn fail_closed_gates_reject_stable_partner_fee_token2022_and_vault_exhaustion() {
    let adapter = DammV1Adapter::mainnet(0);
    let va = RefVault {
        total: 2_000_000,
        lp_supply: 1_000_000,
        pool_lp: 400_000,
        last_locked: 0,
        last_report: BASE_NOW as u64,
        degradation: 0,
        token_vault_balance: 2_000_000,
    };
    let vb = RefVault {
        total: 3_000_000,
        lp_supply: 1_000_000,
        pool_lp: 600_000,
        last_locked: 0,
        last_report: BASE_NOW as u64,
        degradation: 0,
        token_vault_balance: 500_000, // deliberately smaller than pool's nominal underlying share
    };

    // Stable curve rejects.
    let (p_stable, v_stable) = build_view(
        va,
        vb,
        25,
        10_000,
        20,
        100,
        true,
        0,
        SPL_TOKEN_ID,
        10,
        BASE_NOW,
    );
    assert!(adapter
        .quote_exact_in(&p_stable, &v_stable, 1_000, SwapForY::X_TO_Y)
        .is_err());

    // Non-zero partner fee rejects.
    let (p_partner, v_partner) = build_view(
        va,
        vb,
        25,
        10_000,
        20,
        100,
        false,
        10,
        SPL_TOKEN_ID,
        10,
        BASE_NOW,
    );
    assert!(adapter
        .quote_exact_in(&p_partner, &v_partner, 1_000, SwapForY::X_TO_Y)
        .is_err());

    // Token-2022 mint rejects.
    let (p_t22, v_t22) = build_view(
        va,
        vb,
        25,
        10_000,
        20,
        100,
        false,
        0,
        TOKEN_2022_ID,
        10,
        BASE_NOW,
    );
    assert!(adapter
        .quote_exact_in(&p_t22, &v_t22, 1_000, SwapForY::X_TO_Y)
        .is_err());

    // Output exceeding vault token reserve rejects.
    let (p_exhaust, v_exhaust) = build_view(
        va,
        vb,
        25,
        10_000,
        20,
        100,
        false,
        0,
        SPL_TOKEN_ID,
        10,
        BASE_NOW,
    );
    assert!(adapter
        .quote_exact_in(&p_exhaust, &v_exhaust, 500_000, SwapForY::X_TO_Y)
        .is_err());
}
