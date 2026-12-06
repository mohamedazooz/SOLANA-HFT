//! Fixture tests: synthetic Reserve account bytes (pod-encoded as the kLend
//! program stores them) verify decode, fee-parity math, rejections, and the
//! borrow/repay instruction pair.

use arb_kamino_klend::KaminoKlendAdapter;
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use klend_interface::state::{Reserve, SplDiscriminate};
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const SF_ONE: u128 = 1 << 60;

fn snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *pubkey,
        owner: *owner,
        data: Arc::from(data),
        slot: Slot(200),
        write_version: WriteVersion(1),
        provider: ProviderId::new("fixture"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn reserve_bytes(reserve: &Reserve) -> Vec<u8> {
    let mut data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    data.extend_from_slice(bytemuck::bytes_of(reserve));
    data
}

fn zeroed_reserve() -> Reserve {
    bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<Reserve>()])
}

struct Fixture {
    adapter: KaminoKlendAdapter,
    reserve_key: Pubkey,
    reserve: Reserve,
    view: SnapshotView,
}

/// `flash_loan_fee_sf`: 0 = free, `Some(bits)` = explicit rate, `None` = u64::MAX (disabled).
fn build_fixture(flash_loan_fee: Option<Option<u128>>, available: u64) -> Fixture {
    let adapter = KaminoKlendAdapter::mainnet(0);
    let reserve_key = Pubkey::new_unique();
    let lending_market = Pubkey::new_unique();
    let mint = Pubkey::new_unique();

    let mut reserve: Reserve = zeroed_reserve();
    reserve.last_update.slot = 199;
    reserve.last_update.stale = 0;
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = mint;
    reserve.liquidity.supply_vault = Pubkey::new_unique();
    reserve.liquidity.fee_vault = Pubkey::new_unique();
    reserve.liquidity.total_available_amount = available;
    reserve.liquidity.token_program = spl_token::ID;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = match flash_loan_fee {
        None => u64::MAX,
        Some(None) => 0,
        Some(Some(bits)) => bits as u64,
    };

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(200),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        HashMap::from([
            (
                reserve_key,
                snap(&reserve_key, &adapter.program_id(), reserve_bytes(&reserve)),
            ),
            (
                lending_market,
                snap(&lending_market, &adapter.program_id(), vec![0u8; 8 + 256]),
            ),
            (mint, snap(&mint, &spl_token::ID, vec![0u8; 82])),
        ]),
    );

    Fixture {
        adapter,
        reserve_key,
        reserve,
        view,
    }
}

#[test]
fn terms_with_zero_fee_repay_exactly_principal() {
    let f = build_fixture(Some(None), 10_000_000);
    let terms = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000_000)
        .expect("terms");
    assert_eq!(terms.principal, 1_000_000);
    assert_eq!(terms.repay_amount, 1_000_000);
    assert_eq!(terms.origination_fee, 0);
    assert_eq!(terms.mint, f.reserve.liquidity.mint_pubkey);
    assert_eq!(terms.total_repayment().unwrap(), 1_000_000);
}

#[test]
fn fee_math_is_exclusive_and_round_half_away() {
    // rate = 0.5 (sf bits 2^59), amount 1_000_001 -> 500_000.5 -> rounds to 500_001.
    let f = build_fixture(Some(Some(1u128 << 59)), 10_000_000);
    let terms = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000_001)
        .expect("terms");
    assert_eq!(terms.origination_fee, 500_001);
    assert_eq!(terms.repay_amount, 1_000_001);
    assert_eq!(terms.total_repayment().unwrap(), 1_500_002);

    // minimum fee of 1 raw unit for tiny amounts.
    let terms_small = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 2)
        .expect("terms");
    assert_eq!(terms_small.origination_fee, 1);

    // amount = 1: fee (1) >= amount -> BorrowTooSmall.
    let err = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1)
        .unwrap_err();
    assert!(err.to_string().contains("too small"), "{err}");

    // 0.05% rate, exact product: 1_000_000 * 0.0005 = 500.
    let f2 = build_fixture(Some(Some(SF_ONE / 2_000)), 10_000_000);
    let terms2 = f2
        .adapter
        .flash_loan_terms(&f2.reserve_key, &f2.view, 1_000_000)
        .expect("terms");
    assert_eq!(terms2.origination_fee, 500);
}

#[test]
fn sizing_estimate_stays_within_one_unit_of_exact_origination_fee() {
    for sf_bits in [SF_ONE / 2_000, SF_ONE / 200, SF_ONE / 20, SF_ONE / 2] {
        let f = build_fixture(Some(Some(sf_bits)), u64::MAX / 2);
        for amount in [
            2u64,
            10,
            1_000,
            65_535,
            1_000_000,
            1_000_001,
            12_345_678,
            999_999_999,
        ] {
            let terms = f
                .adapter
                .flash_loan_terms(&f.reserve_key, &f.view, amount)
                .unwrap_or_else(|e| panic!("sf={sf_bits} amount={amount}: {e}"));
            let estimate = u128::from(amount) * sf_bits / SF_ONE;
            let exact = u128::from(terms.origination_fee);
            assert!(
                exact >= estimate,
                "exact {exact} < estimate {estimate} (sf={sf_bits} amount={amount})"
            );
            assert!(
                exact - estimate <= 1,
                "exact {exact} - estimate {estimate} > 1 (sf={sf_bits} amount={amount})"
            );
            assert!(exact < u128::from(amount), "fee must stay below principal");
        }
    }
}

#[test]
fn disabled_sentinel_rejects() {
    let f = build_fixture(None, 10_000_000);
    let err = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000)
        .unwrap_err();
    assert!(err.to_string().contains("disabled"), "{err}");
}

#[test]
fn insufficient_liquidity_rejects() {
    let f = build_fixture(Some(None), 100);
    let err = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000)
        .unwrap_err();
    assert!(
        err.to_string().contains("insufficient reserve liquidity"),
        "{err}"
    );
}

#[test]
fn emergency_mode_rejects() {
    let f = build_fixture(Some(None), 10_000_000);
    let mut emergency_reserve = f.reserve;
    emergency_reserve.config.emergency_mode = 1;
    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(200),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        HashMap::from([(
            f.reserve_key,
            snap(
                &f.reserve_key,
                &f.adapter.program_id(),
                reserve_bytes(&emergency_reserve),
            ),
        )]),
    );
    let err = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &view, 1_000)
        .unwrap_err();
    assert!(err.to_string().contains("emergency"), "{err}");
}

#[test]
fn instructions_borrow_then_repay_with_index() {
    let f = build_fixture(Some(None), 10_000_000);
    let terms = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000_000)
        .expect("terms");

    let user = Pubkey::new_unique();
    let destination = Pubkey::new_unique();
    let repay_source = Pubkey::new_unique();

    let (borrow_ix, repay_ix) = f
        .adapter
        .build_flash_instructions(
            &f.reserve_key,
            &f.view,
            &terms,
            &user,
            &destination,
            &repay_source,
            1,
        )
        .expect("ixs");

    assert_eq!(borrow_ix.program_id, f.adapter.program_id());
    assert_eq!(repay_ix.program_id, f.adapter.program_id());

    assert_eq!(
        borrow_ix.data[..8],
        klend_interface::discriminators::FLASH_BORROW_RESERVE_LIQUIDITY
    );
    assert_eq!(
        repay_ix.data[..8],
        klend_interface::discriminators::FLASH_REPAY_RESERVE_LIQUIDITY
    );
    assert_eq!(&borrow_ix.data[8..16], &1_000_000u64.to_le_bytes());
    assert_eq!(&repay_ix.data[8..16], &1_000_000u64.to_le_bytes());
    assert_eq!(repay_ix.data[16], 1u8, "borrow instruction index");

    assert_eq!(borrow_ix.accounts.len(), 12);
    assert_eq!(borrow_ix.accounts[0].pubkey, user);
    assert!(borrow_ix.accounts[0].is_signer);
    assert_eq!(
        borrow_ix.accounts[3].pubkey, f.reserve_key,
        "reserve is 4th account, writable"
    );
    assert!(borrow_ix.accounts[3].is_writable);
    assert_eq!(
        borrow_ix.accounts[6].pubkey, destination,
        "user destination liquidity"
    );
    assert_eq!(
        repay_ix.accounts[6].pubkey, repay_source,
        "repay pulls from user source"
    );

    let pdas = klend_interface::pda::ReservePdas::derive(&f.adapter.program_id(), &f.reserve_key);
    assert_eq!(borrow_ix.accounts[5].pubkey, pdas.liquidity_supply_vault);
    assert_eq!(borrow_ix.accounts[7].pubkey, pdas.fee_vault);
}

#[test]
fn instructions_reject_drifted_state() {
    let f = build_fixture(Some(None), 10_000_000);
    let terms = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000_000)
        .expect("terms");

    let drifted = {
        let mut reserve = f.reserve;
        reserve.liquidity.total_available_amount += 1;
        let snaps: Vec<AccountSnapshot> = f
            .view
            .keys()
            .map(|k| {
                if *k == f.reserve_key {
                    snap(k, &f.adapter.program_id(), reserve_bytes(&reserve))
                } else {
                    f.view.get(k).unwrap().clone()
                }
            })
            .collect();
        let entries = snaps.into_iter().map(|s| (s.pubkey, s)).collect();
        SnapshotView::new(
            ClockContext {
                slot: Slot(200),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            entries,
        )
    };

    let err = f
        .adapter
        .build_flash_instructions(
            &f.reserve_key,
            &drifted,
            &terms,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            0,
        )
        .unwrap_err();
    assert!(err.to_string().contains("drifted"), "{err}");
}

#[test]
fn wrong_owner_and_swap_methods_reject() {
    let f = build_fixture(Some(None), 10_000_000);

    let mut snaps: Vec<AccountSnapshot> = f
        .view
        .keys()
        .map(|k| f.view.get(k).cloned().unwrap())
        .collect();
    for s in snaps.iter_mut() {
        if s.pubkey == f.reserve_key {
            s.owner = Pubkey::new_unique();
        }
    }
    let entries = snaps.into_iter().map(|s| (s.pubkey, s)).collect();
    let poisoned = SnapshotView::new(
        ClockContext {
            slot: Slot(200),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        entries,
    );
    let err = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &poisoned, 1_000)
        .unwrap_err();
    assert!(err.to_string().contains("owner"), "{err}");

    let swap_err = f
        .adapter
        .quote_exact_in(&f.reserve_key, &f.view, 1, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(
        swap_err.to_string().contains("not a swap venue"),
        "{swap_err}"
    );
}

#[test]
fn dex_trait_rejects_for_klend() {
    let f = build_fixture(Some(None), 10_000_000);
    let quote_err = f
        .adapter
        .quote_exact_in(&f.reserve_key, &f.view, 1, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(quote_err.to_string().contains("not a swap venue"));
    assert!(f.adapter.pool_mints(&f.reserve_key, &f.view).is_err());
}
