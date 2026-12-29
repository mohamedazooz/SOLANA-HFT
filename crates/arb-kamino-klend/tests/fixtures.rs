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
use solana_program_option::COption;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    transfer_fee::{TransferFee, TransferFeeConfig},
    BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
};
use spl_token_2022::state::{AccountState, Mint as MintState};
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

fn token_account_bytes(mint: Pubkey, owner: Pubkey, amount: u64) -> Vec<u8> {
    // SPL Token account base layout (165 bytes): mint, owner, amount,
    // delegate=None, initialized state, is_native=None, delegated_amount,
    // close_authority=None. StateWithExtensions accepts the base layout.
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(owner.as_ref());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[72..76].copy_from_slice(&0u32.to_le_bytes());
    data[108] = AccountState::Initialized as u8;
    data[109..113].copy_from_slice(&0u32.to_le_bytes());
    data[121..129].copy_from_slice(&0u64.to_le_bytes());
    data[129..133].copy_from_slice(&0u32.to_le_bytes());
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
fn token_2022_mint_bytes(transfer_fee_bps: u16) -> Vec<u8> {
    let mut buffer = vec![
        0u8;
        ExtensionType::try_calculate_account_len::<MintState>(&[
            ExtensionType::TransferFeeConfig,
        ])
        .expect("Token-2022 mint account length")
    ];
    let mut state =
        StateWithExtensionsMut::<MintState>::unpack_uninitialized(&mut buffer).expect("unpack");
    state.base.mint_authority = COption::Some(Pubkey::new_unique());
    state.base.supply = 1_000_000_000;
    state.base.decimals = 6;
    state.base.is_initialized = true;
    let extension = state
        .init_extension::<TransferFeeConfig>(true)
        .expect("init transfer fee config");
    let fee = TransferFee {
        epoch: 0u64.into(),
        maximum_fee: 0u64.into(),
        transfer_fee_basis_points: transfer_fee_bps.into(),
    };
    extension.older_transfer_fee = fee;
    extension.newer_transfer_fee = fee;
    state.pack_base();
    spl_token_2022::extension::set_account_type::<MintState>(&mut buffer)
        .expect("set Token-2022 mint account type");
    buffer
}

fn build_token_2022_fixture(transfer_fee_bps: u16, available: u64) -> Fixture {
    build_token_2022_fixture_with_stored_program(transfer_fee_bps, available, spl_token_2022::ID)
}

fn build_token_2022_fixture_with_stored_program(
    transfer_fee_bps: u16,
    available: u64,
    stored_token_program: Pubkey,
) -> Fixture {
    let adapter = KaminoKlendAdapter::mainnet(0);
    let reserve_key = Pubkey::new_unique();
    let lending_market = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let supply_vault = Pubkey::new_unique();
    let fee_vault = Pubkey::new_unique();

    let mut reserve: Reserve = zeroed_reserve();
    reserve.last_update.slot = 199;
    reserve.last_update.stale = 0;
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = mint;
    reserve.liquidity.supply_vault = supply_vault;
    reserve.liquidity.fee_vault = fee_vault;
    reserve.liquidity.total_available_amount = available;
    reserve.liquidity.token_program = stored_token_program;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = 0;

    let market_authority =
        klend_interface::pda::lending_market_authority(&adapter.program_id(), &lending_market).0;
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
            (
                mint,
                snap(
                    &mint,
                    &spl_token_2022::ID,
                    token_2022_mint_bytes(transfer_fee_bps),
                ),
            ),
            (
                supply_vault,
                snap(
                    &supply_vault,
                    &spl_token_2022::ID,
                    token_account_bytes(mint, market_authority, available),
                ),
            ),
            (
                fee_vault,
                snap(
                    &fee_vault,
                    &spl_token_2022::ID,
                    token_account_bytes(mint, market_authority, 0),
                ),
            ),
        ]),
    );

    Fixture {
        adapter,
        reserve_key,
        reserve,
        view,
    }
}

fn build_fixture(flash_loan_fee: Option<Option<u128>>, available: u64) -> Fixture {
    build_fixture_with_stored_token_program(flash_loan_fee, available, spl_token::ID)
}

fn build_fixture_with_stored_token_program(
    flash_loan_fee: Option<Option<u128>>,
    available: u64,
    stored_token_program: Pubkey,
) -> Fixture {
    let adapter = KaminoKlendAdapter::mainnet(0);
    let reserve_key = Pubkey::new_unique();
    let lending_market = Pubkey::new_unique();
    let mint = Pubkey::new_unique();

    let mut reserve: Reserve = zeroed_reserve();
    reserve.last_update.slot = 199;
    reserve.last_update.stale = 0;
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = mint;
    // Deliberately use arbitrary existing account keys, not the interface's
    // PDA helpers: deployed mainnet reserves store their actual vaults on-chain.
    let supply_vault = Pubkey::new_unique();
    let fee_vault = Pubkey::new_unique();
    reserve.liquidity.supply_vault = supply_vault;
    reserve.liquidity.fee_vault = fee_vault;
    reserve.collateral.mint_pubkey = Pubkey::new_unique();
    reserve.collateral.supply_vault = Pubkey::new_unique();
    reserve.liquidity.total_available_amount = available;
    reserve.liquidity.token_program = stored_token_program;
    let market_authority =
        klend_interface::pda::lending_market_authority(&adapter.program_id(), &lending_market).0;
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
            (
                supply_vault,
                snap(
                    &supply_vault,
                    &spl_token::ID,
                    token_account_bytes(mint, market_authority, available),
                ),
            ),
            (
                fee_vault,
                snap(
                    &fee_vault,
                    &spl_token::ID,
                    token_account_bytes(mint, market_authority, 0),
                ),
            ),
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
fn kamino_undecodable_token_2022_transfer_fee_config_fails_closed() {
    let fixture = build_token_2022_fixture(0, 10_000_000);
    let mint = fixture.reserve.liquidity.mint_pubkey;
    let mut snaps: Vec<AccountSnapshot> = fixture
        .view
        .keys()
        .map(|key| fixture.view.get(key).expect("snapshot").clone())
        .collect();
    for snap in snaps.iter_mut() {
        if snap.pubkey == mint {
            let mut data = vec![0u8; 82];
            data[44] = 6;
            data[45] = 1;
            data.resize(165, 0);
            data.push(1); // AccountType::Mint
            let ext_type = u16::from(ExtensionType::TransferFeeConfig);
            data.extend_from_slice(&ext_type.to_le_bytes());
            data.extend_from_slice(&4u16.to_le_bytes());
            data.extend_from_slice(&[0u8; 4]);
            snap.data = Arc::from(data);
        }
    }
    let view = SnapshotView::new(
        fixture.view.clock,
        snaps.into_iter().map(|s| (s.pubkey, s)).collect(),
    );
    let error = fixture
        .adapter
        .flash_loan_terms(&fixture.reserve_key, &view, 1_000_000)
        .expect_err("undecodable TransferFeeConfig must fail closed");
    let msg = error.to_string().to_lowercase();
    assert!(
        msg.contains("transfer")
            || msg.contains("mint")
            || msg.contains("extension")
            || msg.contains("decode"),
        "unexpected rejection: {error}"
    );
}

#[test]
fn kamino_token_2022_transfer_fee_must_be_zero_before_flash_loan_quote() {
    let supported = build_token_2022_fixture(0, 10_000_000);
    let terms = supported
        .adapter
        .flash_loan_terms(&supported.reserve_key, &supported.view, 1_000_000)
        .expect("zero transfer-fee Token-2022 liquidity mint is accepted");
    assert_eq!(terms.origination_fee, 0);

    let legacy = build_token_2022_fixture_with_stored_program(0, 10_000_000, Pubkey::default());
    let legacy_terms = legacy
        .adapter
        .flash_loan_terms(&legacy.reserve_key, &legacy.view, 1_000_000)
        .expect("legacy Token-2022 reserve resolves its token program from the mint owner");
    let (legacy_borrow, legacy_repay) = legacy
        .adapter
        .build_flash_instructions(
            &legacy.reserve_key,
            &legacy.view,
            &legacy_terms,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            0,
        )
        .expect("legacy Token-2022 borrow/repay instructions");
    assert!(legacy_borrow
        .accounts
        .iter()
        .any(|account| account.pubkey == spl_token_2022::ID));
    assert!(legacy_repay
        .accounts
        .iter()
        .any(|account| account.pubkey == spl_token_2022::ID));

    let unsupported = build_token_2022_fixture(25, 10_000_000);
    let error = unsupported
        .adapter
        .flash_loan_terms(&unsupported.reserve_key, &unsupported.view, 1_000_000)
        .expect_err("non-zero Token-2022 transfer fee must fail closed");
    assert!(
        error
            .to_string()
            .contains("non-zero Token-2022 transfer fees"),
        "unexpected Token-2022 rejection: {error}"
    );
}

#[test]
fn legacy_reserve_infers_classic_token_program_from_mint_and_vault_owners() {
    let fixture =
        build_fixture_with_stored_token_program(Some(None), 10_000_000, Pubkey::default());
    let terms = fixture
        .adapter
        .flash_loan_terms(&fixture.reserve_key, &fixture.view, 1_000_000)
        .expect("legacy reserve with zeroed token_program padding is resolved from mint owner");

    let (borrow, repay) = fixture
        .adapter
        .build_flash_instructions(
            &fixture.reserve_key,
            &fixture.view,
            &terms,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            0,
        )
        .expect("legacy reserve borrow/repay instructions");

    assert!(borrow
        .accounts
        .iter()
        .any(|account| account.pubkey == spl_token::ID));
    assert!(repay
        .accounts
        .iter()
        .any(|account| account.pubkey == spl_token::ID));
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

    assert_eq!(
        borrow_ix.accounts[5].pubkey, f.reserve.liquidity.supply_vault,
        "flash borrow uses the supply vault stored in the reserve"
    );
    assert_eq!(
        borrow_ix.accounts[7].pubkey, f.reserve.liquidity.fee_vault,
        "flash borrow uses the fee vault stored in the reserve"
    );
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

#[test]
fn golden_kamino_price_ratio_matches_hand_calculation_and_rejects_stale() {
    use arb_kamino_klend::raw_units_per_lamport;
    use klend_interface::state::PodU128;

    let mut wsol = zeroed_reserve();
    let mut usdc = zeroed_reserve();
    // Illustrative $2,000 SOL and $1 USDC oracle prices. USDC has 6 decimals,
    // so one lamport converts to exactly 2 raw USDC units.
    wsol.liquidity.market_price_sf = PodU128::from_primitive(2_000);
    wsol.liquidity.market_price_last_updated_ts = 1_700_000_000;
    wsol.liquidity.mint_decimals = 9;
    wsol.config.token_info.max_age_price_seconds = 60;
    usdc.liquidity.mint_pubkey = Pubkey::new_unique();
    usdc.liquidity.market_price_sf = PodU128::from_primitive(1);
    usdc.liquidity.market_price_last_updated_ts = 1_700_000_000;
    usdc.liquidity.mint_decimals = 6;
    usdc.config.token_info.max_age_price_seconds = 60;

    let (num, den) = raw_units_per_lamport(&wsol, &usdc, 1_700_000_010, 30).expect("ratio");
    assert_eq!((num, den), (2, 1));
    assert_eq!(5_000u128 * u128::from(num) / u128::from(den), 10_000);

    let stale = raw_units_per_lamport(&wsol, &usdc, 1_700_000_100, 30);
    assert!(stale.is_err(), "price older than 30s must be rejected");

    let mut zero_age = usdc;
    zero_age.config.token_info.max_age_price_seconds = 0;
    assert!(
        raw_units_per_lamport(&wsol, &zero_age, 1_700_000_010, 30).is_err(),
        "zero protocol max_age_price_seconds must be rejected"
    );
}

/// Independent transcription of klend `ReserveFees::calculate_flash_loan_fees`
/// at rev `c3258aa`: exclusive `amount * flash_loan_fee_sf`, minimum 1,
/// `to_round` (half away from zero), referral fee 0 when `has_referrer` is false.
fn official_exclusive_flash_fee(sf: u64, amount: u64) -> Option<u64> {
    use klend_interface::Fraction;
    if sf == 0 || amount == 0 {
        return Some(0);
    }
    let amount_f = Fraction::from_num(amount);
    let rate = Fraction::from_bits(u128::from(sf));
    let fee_f = amount_f.checked_mul(rate)?.max(Fraction::ONE);
    if fee_f >= amount_f {
        return None;
    }
    Some(fee_f.round().to_num::<u64>())
}

#[test]
fn golden_flash_fee_matches_klend_exclusive_path_without_referrer() {
    let cases = [
        (1u64 << 59, 1_000_001u64, 500_001u64),
        ((SF_ONE / 1_000) as u64, 1_000_000, 1_000),
        // Fixture rate only: 0.001% = 1e-5 is a market example, not a global
        // Kamino constant. Live fee is reserve flash_loan_fee_sf, rounded to
        // raw units, with the protocol minimum-one-unit rule.
        ((SF_ONE / 100_000) as u64, 1_000_000, 10),
        ((SF_ONE / 100_000) as u64, 10_000_000, 100),
        (1, 2, 1),
    ];
    for (sf, amount, expected) in cases {
        let independent = official_exclusive_flash_fee(sf, amount).expect("legal fee");
        assert_eq!(independent, expected, "sf={sf} amount={amount}");
        let f = build_fixture(Some(Some(u128::from(sf))), u64::MAX / 2);
        let terms = f
            .adapter
            .flash_loan_terms(&f.reserve_key, &f.view, amount)
            .unwrap_or_else(|err| panic!("sf={sf} amount={amount}: {err}"));
        assert_eq!(terms.origination_fee, independent);
        assert_eq!(terms.repay_amount, amount, "principal is repaid separately");
        assert_eq!(
            terms.total_repayment().unwrap(),
            amount + independent,
            "no referrer fee is added on top"
        );
        let delta = u128::from(terms.origination_fee)
            .abs_diff(u128::from(amount) * u128::from(sf) / SF_ONE);
        assert!(delta <= 1, "sizing hint stays within one raw unit");

        let user = Pubkey::new_unique();
        let (borrow_ix, repay_ix) = f
            .adapter
            .build_flash_instructions(
                &f.reserve_key,
                &f.view,
                &terms,
                &user,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                0,
            )
            .expect("instructions");
        let program = f.adapter.program_id();
        let encoded_liquidity_amount = |data: &[u8]| -> Option<u64> {
            let amount_bytes = data.get(8..16)?.try_into().ok()?;
            Some(u64::from_le_bytes(amount_bytes))
        };
        assert_eq!(
            encoded_liquidity_amount(&borrow_ix.data),
            Some(amount),
            "SDK flash-borrow instruction carries principal only"
        );
        assert_eq!(
            encoded_liquidity_amount(&repay_ix.data),
            Some(amount),
            "SDK flash-repay instruction carries principal only; fee is transferred separately"
        );
        assert_eq!(
            borrow_ix.accounts[8].pubkey, program,
            "no referrer token state"
        );
        assert_eq!(borrow_ix.accounts[9].pubkey, program, "no referrer account");
        assert_eq!(repay_ix.accounts[8].pubkey, program);
        assert_eq!(repay_ix.accounts[9].pubkey, program);
    }
}

#[test]
fn configured_local_fee_floor_is_applied_but_never_replaces_higher_reserve_fee() {
    let mut floor_fixture = build_fixture(Some(None), 1_000_000_000);
    floor_fixture.adapter = floor_fixture
        .adapter
        .with_minimum_flash_loan_fee_sf((SF_ONE / 100_000) as u64)
        .expect("valid conservative fee floor");

    let floor_terms = floor_fixture
        .adapter
        .flash_loan_terms(&floor_fixture.reserve_key, &floor_fixture.view, 10_000_000)
        .expect("zero-fee reserve with configured model floor");
    assert_eq!(floor_terms.origination_fee, 100);
    assert_eq!(
        floor_terms.total_repayment().expect("repayment sum"),
        10_000_100
    );

    let mut higher_reserve_fee = build_fixture(Some(Some(SF_ONE / 1_000)), 1_000_000_000);
    higher_reserve_fee.adapter = higher_reserve_fee
        .adapter
        .with_minimum_flash_loan_fee_sf((SF_ONE / 100_000) as u64)
        .expect("valid conservative fee floor");
    let live_terms = higher_reserve_fee
        .adapter
        .flash_loan_terms(
            &higher_reserve_fee.reserve_key,
            &higher_reserve_fee.view,
            1_000_000,
        )
        .expect("higher live Reserve fee remains authoritative");
    assert_eq!(live_terms.origination_fee, 1_000);
}

#[test]
fn configured_local_fee_floor_rejects_values_above_one() {
    let invalid_fee_sf = u64::try_from(SF_ONE + 1).expect("test value fits u64");
    assert!(
        KaminoKlendAdapter::mainnet(0)
            .with_minimum_flash_loan_fee_sf(invalid_fee_sf)
            .is_err(),
        "a fee rate above 100% must fail closed"
    );
}

/// Differential vs local IDL `klend.json` (instructions[39]/[40]) for the
/// borrow/repay pair the adapter emits: full 12-account order, signer and
/// writability flags, Sysvar1nstructions meta (Anchor `address =
/// sysvar::instructions::ID` on-chain), absent-referrer program placeholder,
/// and the on-chain couple rule (borrow/repay account pubkeys equal at every
/// index, `flash_borrow_check_matching_repay`). Also pins wire widths:
/// borrow data = 8 disc + u64 amount; repay data adds exactly one trailing
/// `u8` borrow_instruction_index (IDL type `u8`), no widening.
#[test]
fn differential_idl_layout_sysvar_placeholder_and_u8_index() {
    let f = build_fixture(Some(None), 10_000_000);
    let terms = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000_000)
        .expect("terms");

    let user = Pubkey::new_unique();
    // On-chain couple check requires the same user token account at index 6
    // of both instructions; production caller (arb-tx) passes one ATA twice.
    let user_liquidity = Pubkey::new_unique();
    let borrow_index: u8 = 200;

    let (borrow_ix, repay_ix) = f
        .adapter
        .build_flash_instructions(
            &f.reserve_key,
            &f.view,
            &terms,
            &user,
            &user_liquidity,
            &user_liquidity,
            borrow_index,
        )
        .expect("ixs");

    // Tuple order is (borrow, repay): top-level instructions, borrow first.
    assert_eq!(
        borrow_ix.data[..8],
        klend_interface::discriminators::FLASH_BORROW_RESERVE_LIQUIDITY
    );
    assert_eq!(
        repay_ix.data[..8],
        klend_interface::discriminators::FLASH_REPAY_RESERVE_LIQUIDITY
    );

    // Wire widths.
    assert_eq!(borrow_ix.data.len(), 16, "disc + u64 amount only");
    assert_eq!(&borrow_ix.data[8..16], &1_000_000u64.to_le_bytes());
    assert_eq!(repay_ix.data.len(), 17, "disc + u64 amount + u8 index");
    assert_eq!(&repay_ix.data[8..16], &1_000_000u64.to_le_bytes());
    assert_eq!(
        repay_ix.data[16], borrow_index,
        "u8 borrow_instruction_index"
    );

    let program = f.adapter.program_id();
    let (market_authority, _) =
        klend_interface::pda::lending_market_authority(&program, &f.reserve.lending_market);
    let sysvar_instructions = solana_sdk::sysvar::instructions::ID;
    // (pubkey, is_signer, is_writable) per IDL, with indices 5/6 supplied per-ix.
    let expected_common: [(Pubkey, bool, bool); 12] = [
        (user, true, false),
        (market_authority, false, false),
        (f.reserve.lending_market, false, false),
        (f.reserve_key, false, true),
        (f.reserve.liquidity.mint_pubkey, false, false),
        (f.reserve.liquidity.supply_vault, false, true),
        (user_liquidity, false, true),
        (f.reserve.liquidity.fee_vault, false, true),
        (program, false, false), // referrer_token_state absent -> program placeholder, readonly
        (program, false, false), // referrer_account absent -> program placeholder, readonly
        (sysvar_instructions, false, false),
        (spl_token::ID, false, false),
    ];
    for (label, ix) in [("borrow", &borrow_ix), ("repay", &repay_ix)] {
        assert_eq!(ix.program_id, program, "{label} program id");
        assert_eq!(ix.accounts.len(), 12, "{label} account count");
        for (idx, (expected, meta)) in expected_common.iter().zip(&ix.accounts).enumerate() {
            assert_eq!(
                (meta.pubkey, meta.is_signer, meta.is_writable),
                *expected,
                "{label} account[{idx}]"
            );
        }
    }

    // On-chain couple rule: identical pubkey sequence in borrow and repay.
    let borrow_keys: Vec<Pubkey> = borrow_ix.accounts.iter().map(|m| m.pubkey).collect();
    let repay_keys: Vec<Pubkey> = repay_ix.accounts.iter().map(|m| m.pubkey).collect();
    assert_eq!(borrow_keys, repay_keys, "flash couple account equality");
}

/// The on-chain fee path (`ReserveFees::calculate_fees`, exclusive) ends in
/// `Fraction::to_round()` (round half away from zero), NOT ceiling. This case
/// distinguishes them: rate = trunc(2^60/3)/2^60, amount 10 -> 3.33.. ->
/// round = 3 while ceil = 4. The adapter model must reproduce the on-chain
/// value exactly, so the modelled fee can never underpay the program.
#[test]
fn flash_fee_uses_onchain_round_not_ceiling() {
    let sf = (SF_ONE / 3) as u64;
    let independent = official_exclusive_flash_fee(sf, 10).expect("legal fee");
    assert_eq!(
        independent, 3,
        "transcription sanity: round(3.33..) = 3, ceil = 4"
    );

    let f = build_fixture(Some(Some(u128::from(sf))), 10_000_000);
    let terms = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 10)
        .expect("terms");
    assert_eq!(terms.origination_fee, 3);
    assert_eq!(terms.total_repayment().unwrap(), 13);
}

/// `flash_loan_fee_sf == u64::MAX` (disabled sentinel) must reject on every
/// public path, not only in `flash_loan_terms`.
#[test]
fn disabled_sentinel_rejects_on_all_public_paths() {
    let f = build_fixture(None, 10_000_000);
    let err = f
        .adapter
        .flash_loan_terms(&f.reserve_key, &f.view, 1_000)
        .expect_err("terms must reject sentinel");
    assert!(err.to_string().contains("disabled"), "{err}");
    assert_eq!(
        f.adapter.flash_fee_fraction(&f.reserve_key, &f.view),
        None,
        "fee fraction must be None for sentinel reserve"
    );
    assert_eq!(
        f.adapter.flash_loan_max_amount(&f.reserve_key, &f.view),
        None,
        "max amount must be None for sentinel reserve"
    );
    assert_eq!(
        f.adapter.flash_fee_minimum_raw(&f.reserve_key, &f.view),
        None,
        "fee minimum must be None for sentinel reserve"
    );
}

/// Two reserves with different live `flash_loan_fee_sf` must model
/// proportionally different fees on both the exact path
/// (`flash_loan_terms`) and the sizing path (`flash_fee_fraction`, the
/// fraction scanner sizing consumes). No assumed/default rate is involved:
/// the fixtures' default adapter floor is 0.
#[test]
fn two_reserves_with_different_sf_yield_proportional_live_fees() {
    // 0.05% vs 0.5%: exactly 10x apart.
    let cheap = build_fixture(Some(Some(SF_ONE / 2_000)), 10_000_000);
    let dear = build_fixture(Some(Some(SF_ONE / 200)), 10_000_000);
    assert_eq!(cheap.adapter.minimum_flash_loan_fee_sf(), 0);
    assert_eq!(dear.adapter.minimum_flash_loan_fee_sf(), 0);

    let amount = 1_000_000u64;
    let cheap_terms = cheap
        .adapter
        .flash_loan_terms(&cheap.reserve_key, &cheap.view, amount)
        .expect("cheap reserve terms");
    let dear_terms = dear
        .adapter
        .flash_loan_terms(&dear.reserve_key, &dear.view, amount)
        .expect("dear reserve terms");
    assert_eq!(cheap_terms.origination_fee, 500);
    assert_eq!(dear_terms.origination_fee, 5_000);
    assert_eq!(dear_terms.origination_fee, cheap_terms.origination_fee * 10);

    // Sizing fraction is the live per-reserve sf over 2^60 for each reserve.
    let sf_one_u64 = u64::try_from(SF_ONE).expect("SF_ONE fits u64");
    assert_eq!(
        cheap
            .adapter
            .flash_fee_fraction(&cheap.reserve_key, &cheap.view),
        Some((sf_one_u64 / 2_000, sf_one_u64))
    );
    assert_eq!(
        dear.adapter
            .flash_fee_fraction(&dear.reserve_key, &dear.view),
        Some((sf_one_u64 / 200, sf_one_u64))
    );
}

/// Missing reserve, disabled sentinel (even with a configured floor), and
/// a live rate above 100% all fail closed: no path may substitute an
/// assumed fee (e.g. the historical 0.001% docs example).
#[test]
fn missing_disabled_or_over_100pct_sf_fails_closed_without_assumed_fee() {
    // Disabled sentinel + explicit floor: floor must not resurrect it.
    let mut disabled = build_fixture(None, 10_000_000);
    disabled.adapter = disabled
        .adapter
        .with_minimum_flash_loan_fee_sf((SF_ONE / 100_000) as u64)
        .expect("valid floor");
    let err = disabled
        .adapter
        .flash_loan_terms(&disabled.reserve_key, &disabled.view, 1_000_000)
        .expect_err("disabled reserve must reject even with a floor configured");
    assert!(err.to_string().contains("disabled"), "{err}");
    assert_eq!(
        disabled
            .adapter
            .flash_fee_fraction(&disabled.reserve_key, &disabled.view),
        None
    );
    assert_eq!(
        disabled
            .adapter
            .flash_fee_minimum_raw(&disabled.reserve_key, &disabled.view),
        None
    );

    // Missing reserve snapshot: sizing fraction is None, terms reject.
    let present = build_fixture(Some(Some(SF_ONE / 2_000)), 10_000_000);
    let missing_key = Pubkey::new_unique();
    assert_eq!(
        present
            .adapter
            .flash_fee_fraction(&missing_key, &present.view),
        None,
        "missing reserve must not yield an assumed fee fraction"
    );
    assert!(
        present
            .adapter
            .flash_loan_terms(&missing_key, &present.view, 1_000_000)
            .is_err(),
        "missing reserve must not yield terms at an assumed fee"
    );

    // Live rate above 100% (but below the sentinel): fail closed.
    let over = build_fixture(Some(Some(SF_ONE + 1)), 10_000_000);
    let err = over
        .adapter
        .flash_loan_terms(&over.reserve_key, &over.view, 1_000_000)
        .expect_err("sf above 100% must reject");
    assert!(err.to_string().contains("exceeds 2^60"), "{err}");
    assert_eq!(
        over.adapter
            .flash_fee_fraction(&over.reserve_key, &over.view),
        None,
        "sf above 100% must not yield a sizing fraction"
    );
}
