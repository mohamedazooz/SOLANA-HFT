//! Fixture-based tests: synthetic on-chain account bytes (exactly as the
//! `cp-amm` program stores them) plus the captured live-mainnet pool are fed
//! through the adapter to verify decoding, quoting against hand-computed
//! values, instruction building, parity, and explicit rejections.

use arb_damm_v2::{
    DammV2Adapter, DAMM_V2_PROGRAM_ID, POOL_ACCOUNT_LEN, POOL_DISCRIMINATOR,
    SWAP_INSTRUCTION_ACCOUNTS,
};
use arb_errors::ArbError;
use arb_protocol_interface::{DexAdapter, PoolMechanism};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use solana_program_option::COption;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    transfer_fee::{TransferFee, TransferFeeConfig},
    BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
};
use spl_token_2022::state::Mint as MintState;
use std::collections::HashMap;
use std::sync::Arc;

const Q64: u128 = 1u128 << 64;
const CLIFF_FEE_NUMERATOR: u64 = 400_000;
const PROTOCOL_FEE_PERCENT: u8 = 20;
const TRADE_AMOUNT: u64 = 100_000;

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

fn fixture_clock() -> ClockContext {
    ClockContext {
        slot: Slot(100),
        epoch: 0,
        // Past the live pool's activation point (1_754_985_927) and the
        // synthetic fixtures' activation point (1).
        unix_timestamp: 1_800_000_000,
    }
}

fn view_from(snaps: Vec<AccountSnapshot>) -> SnapshotView {
    let entries = snaps
        .into_iter()
        .map(|s| (s.pubkey, s))
        .collect::<HashMap<_, _>>();
    SnapshotView::new(fixture_clock(), entries)
}

/// Classic SPL-token mint, borsh layout, 82 bytes.
fn classic_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data
}

fn pool_vault_bytes_for_program(
    mint: &Pubkey,
    amount: u64,
    program_id: &Pubkey,
) -> Vec<u8> {
    let (authority, _) = Pubkey::find_program_address(&[b"pool_authority"], program_id);
    let mut data = vec![0u8; 165];
    data[..32].copy_from_slice(mint.as_ref());
    data[32..64].copy_from_slice(authority.as_ref());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = 1; // Initialized; not frozen.
    data
}

fn pool_vault_bytes(mint: &Pubkey, amount: u64) -> Vec<u8> {
    pool_vault_bytes_for_program(mint, amount, &DAMM_V2_PROGRAM_ID)
}

/// Token-2022 mint carrying an active transfer-fee extension.
fn token_2022_mint_bytes(transfer_fee_bps: u16, maximum_fee: u64) -> Vec<u8> {
    let mut buffer = vec![
        0u8;
        ExtensionType::try_calculate_account_len::<MintState>(&[
            ExtensionType::TransferFeeConfig,
        ])
        .expect("account len")
    ];
    let mut state =
        StateWithExtensionsMut::<MintState>::unpack_uninitialized(&mut buffer).expect("unpack");
    state.base.mint_authority = COption::Some(Pubkey::new_unique());
    state.base.supply = 1_000_000_000;
    state.base.decimals = 6;
    state.base.is_initialized = true;
    let extension = state
        .init_extension::<TransferFeeConfig>(true)
        .expect("init extension");
    let fee = TransferFee {
        epoch: 0u64.into(),
        maximum_fee: maximum_fee.into(),
        transfer_fee_basis_points: transfer_fee_bps.into(),
    };
    extension.older_transfer_fee = fee;
    extension.newer_transfer_fee = fee;
    state.pack_base();
    spl_token_2022::extension::set_account_type::<MintState>(&mut buffer).expect("account type");
    buffer.to_vec()
}

/// Token-2022 mint carrying a transfer-hook extension.
fn token_2022_mint_bytes_with_hook() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data.extend_from_slice(&[0u8; 83]);
    data.push(spl_token_2022::extension::AccountType::Mint as u8);
    let hook_type = ExtensionType::TransferHook as u16;
    let mut payload = vec![0u8; 64];
    payload[0..32].copy_from_slice(&Pubkey::new_unique().to_bytes());
    payload[32..64].copy_from_slice(&Pubkey::new_unique().to_bytes());
    data.extend_from_slice(&hook_type.to_le_bytes());
    data.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    data.extend_from_slice(&payload);
    data
}

/// Token-2022 mint carrying the non-transferable extension.
fn token_2022_mint_bytes_non_transferable() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data.extend_from_slice(&[0u8; 83]);
    data.push(spl_token_2022::extension::AccountType::Mint as u8);
    let non_transferable = ExtensionType::NonTransferable as u16;
    data.extend_from_slice(&non_transferable.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data
}

struct PoolFixture {
    pool: Pubkey,
    mint_a: Pubkey,
    mint_b: Pubkey,
    vault_a: Pubkey,
    vault_b: Pubkey,
    bytes: Vec<u8>,
}

fn write_u64(d: &mut [u8], at: usize, v: u64) {
    d[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn write_u128(d: &mut [u8], at: usize, v: u128) {
    d[at..at + 16].copy_from_slice(&v.to_le_bytes());
}

fn write_pubkey(d: &mut [u8], at: usize, v: &Pubkey) {
    d[at..at + 32].copy_from_slice(&v.to_bytes());
}

/// Synthetic pool at price 1.0 (Q64.64) with 10^6 tracked on both sides and
/// enough liquidity to cover the whole range; fee cliff 400_000 over 1e9.
fn pool_bytes(
    collect_fee_mode: u8,
    mint_a: &Pubkey,
    mint_b: &Pubkey,
    vault_a: &Pubkey,
    vault_b: &Pubkey,
) -> Vec<u8> {
    let mut d = vec![0u8; POOL_ACCOUNT_LEN];
    d[..8].copy_from_slice(&POOL_DISCRIMINATOR);
    write_u64(&mut d, 8, CLIFF_FEE_NUMERATOR);
    d[48] = PROTOCOL_FEE_PERCENT;
    d[50] = 0;
    write_u128(&mut d, 152, Q64);
    write_pubkey(&mut d, 168, mint_a);
    write_pubkey(&mut d, 200, mint_b);
    write_pubkey(&mut d, 232, vault_a);
    write_pubkey(&mut d, 264, vault_b);
    write_u128(&mut d, 360, 1_000_000u128 * Q64);
    write_u128(&mut d, 424, Q64 / 2);
    write_u128(&mut d, 440, 2 * Q64);
    write_u128(&mut d, 456, Q64);
    write_u64(&mut d, 472, 1);
    d[480] = 1;
    d[481] = 0;
    d[484] = collect_fee_mode;
    write_u64(&mut d, 680, 1_000_000);
    write_u64(&mut d, 688, 1_000_000);
    d[696] = 1;
    d
}

fn fixture(collect_fee_mode: u8) -> (DammV2Adapter, PoolFixture, SnapshotView) {
    fixture_for_program(DAMM_V2_PROGRAM_ID, collect_fee_mode)
}

fn fixture_for_program(
    program_id: Pubkey,
    collect_fee_mode: u8,
) -> (DammV2Adapter, PoolFixture, SnapshotView) {
    let adapter = DammV2Adapter::new(program_id, 0, 25).expect("adapter config");
    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let pool = Pubkey::new_unique();
    let vault_a = Pubkey::find_program_address(
        &[b"token_vault", mint_a.as_ref(), pool.as_ref()],
        &program_id,
    )
    .0;
    let vault_b = Pubkey::find_program_address(
        &[b"token_vault", mint_b.as_ref(), pool.as_ref()],
        &program_id,
    )
    .0;
    let fixture = PoolFixture {
        pool,
        mint_a,
        mint_b,
        vault_a,
        vault_b,
        bytes: pool_bytes(collect_fee_mode, &mint_a, &mint_b, &vault_a, &vault_b),
    };
    let view = view_from(vec![
        snap(&pool, &program_id, fixture.bytes.clone()),
        snap(&mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(
            &vault_a,
            &spl_token::ID,
            pool_vault_bytes_for_program(&mint_a, 1_000_000, &program_id),
        ),
        snap(
            &vault_b,
            &spl_token::ID,
            pool_vault_bytes_for_program(&mint_b, 1_000_000, &program_id),
        ),
    ]);
    (adapter, fixture, view)
}

fn fixture_with_mints(
    collect_fee_mode: u8,
    mint_a_bytes: Vec<u8>,
    mint_a_owner: &Pubkey,
    mint_b_bytes: Vec<u8>,
    mint_b_owner: &Pubkey,
) -> (DammV2Adapter, PoolFixture, SnapshotView) {
    let adapter = DammV2Adapter::mainnet(0).expect("adapter config");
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
    let fixture = PoolFixture {
        pool,
        mint_a,
        mint_b,
        vault_a,
        vault_b,
        bytes: pool_bytes(collect_fee_mode, &mint_a, &mint_b, &vault_a, &vault_b),
    };
    let view = view_from(vec![
        snap(&pool, &DAMM_V2_PROGRAM_ID, fixture.bytes.clone()),
        snap(&mint_a, mint_a_owner, mint_a_bytes),
        snap(&mint_b, mint_b_owner, mint_b_bytes),
        snap(&vault_a, mint_a_owner, pool_vault_bytes(&mint_a, 1_000_000)),
        snap(&vault_b, mint_b_owner, pool_vault_bytes(&mint_b, 1_000_000)),
    ]);
    (adapter, fixture, view)
}

fn required_keys(f: &PoolFixture) -> Vec<Pubkey> {
    vec![f.pool, f.mint_a, f.mint_b, f.vault_a, f.vault_b]
}

#[test]
fn real_mainnet_pool_decodes_and_quotes() {
    let adapter = DammV2Adapter::mainnet(0).expect("adapter");
    let hex = include_str!("fixtures/mainnet_pool.hex");
    let bytes = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex"))
        .collect::<Vec<u8>>();
    assert_eq!(bytes.len(), POOL_ACCOUNT_LEN);
    let decoded = arb_damm_v2::decode_pool(&bytes).expect("decode");
    let pool = Pubkey::from_str_const("8Pm2kZpnxD3hoMmt4bjStX2Pw2Z9abpbHzZxMPqxPmie");
    let mint_a = Pubkey::from_str_const("So11111111111111111111111111111111111111112");
    let mint_b = Pubkey::from_str_const("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
    assert_eq!(
        (decoded.token_a_mint, decoded.token_b_mint),
        (mint_a, mint_b)
    );
    let view = view_from(vec![
        snap(&pool, &DAMM_V2_PROGRAM_ID, bytes),
        snap(&mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(
            &decoded.token_a_vault,
            &spl_token::ID,
            pool_vault_bytes(&mint_a, 1_000_000),
        ),
        snap(
            &decoded.token_b_vault,
            &spl_token::ID,
            pool_vault_bytes(&mint_b, 1_000_000),
        ),
    ]);

    let mints = adapter.pool_mints(&pool, &view).expect("mints");
    assert_eq!((mints.x, mints.y), (mint_a, mint_b));

    let quote = adapter
        .quote_exact_in(&pool, &view, 1_000_000, SwapForY(true))
        .expect("quote");
    assert!(quote.amount_out > 0);
    assert_eq!(quote.consumed_input, 1_000_000);
    assert!(quote.execution_price_x64.is_some());
    assert!(quote.spot_price_x64.is_some());
    assert!(quote.price_impact_bps.is_some());
    assert_eq!(quote.fee + quote.protocol_fee, {
        // 0.04% of the pre-fee output, ceiled; protocol keeps 20%.
        let out = quote.amount_out + quote.fee + quote.protocol_fee;
        out.checked_mul(CLIFF_FEE_NUMERATOR)
            .and_then(|p| p.checked_add(999_999_999))
            .map(|s| s / 1_000_000_000)
            .expect("fee")
    });
}

#[test]
fn quote_rejects_noncanonical_vault_pda_before_using_balances() {
    let (adapter, fixture, _view) = fixture(2);
    let wrong_vault = Pubkey::new_unique();
    let mut bytes = fixture.bytes.clone();
    write_pubkey(&mut bytes, 232, &wrong_vault);
    let bad_view = view_from(vec![
        snap(&fixture.pool, &DAMM_V2_PROGRAM_ID, bytes),
        snap(&fixture.mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&fixture.mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(
            &fixture.vault_a,
            &spl_token::ID,
            pool_vault_bytes(&fixture.mint_a, 1_000_000),
        ),
        snap(
            &fixture.vault_b,
            &spl_token::ID,
            pool_vault_bytes(&fixture.mint_b, 1_000_000),
        ),
    ]);
    let error = adapter
        .quote_exact_in(&fixture.pool, &bad_view, TRADE_AMOUNT, SwapForY(true))
        .expect_err("noncanonical pool vault must be rejected");
    assert!(error.to_string().contains("vault PDA mismatch"), "{error}");
    assert_ne!(wrong_vault, fixture.vault_a);
}

#[test]
fn compounding_both_token_quote_matches_hand_computation() {
    let (adapter, f, view) = fixture(2);
    assert_eq!(
        adapter.mechanism(&f.pool, &view),
        PoolMechanism::ConstantProduct
    );

    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");

    // Constant product curve: floor(1e6 * 1e5 / 1.1e6) = 90_909.
    // Fee on output: ceil(90_909 * 400_000 / 1e9) = ceil(36.36) = 37.
    // Protocol share floor(37 * 20 / 100) = 7; LP share 30.
    // The swapper receives the curve output minus the full trading fee.
    assert_eq!(quote.amount_out, 90_909 - 37);
    assert_eq!(quote.fee, 30);
    assert_eq!(quote.protocol_fee, 7);

    let discovered = adapter
        .discover_account_keys(&f.pool, &view, SwapForY(true))
        .expect("discovery");
    assert_eq!(discovered.required, required_keys(&f));
    assert!(discovered.optional.is_empty());
    assert_eq!(quote.required_accounts, required_keys(&f));
}

#[test]
fn compounding_b_to_a_fee_on_input_matches_hand_computation() {
    let (adapter, f, view) = fixture(2);

    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(false))
        .expect("quote");

    // Fee on input: ceil(100_000 * 400_000 / 1e9) = ceil(40) = 40.
    // Net input 99_960; out = floor(1e6 * 99_960 / 1_099_960) = 90_876.
    // Protocol share floor(40 * 20 / 100) = 8; LP share 32.
    assert_eq!(quote.amount_out, 90_876);
    assert_eq!(quote.fee, 32);
    assert_eq!(quote.protocol_fee, 8);
}

#[test]
fn compounding_fee_bps_does_not_change_trader_amount_out() {
    // Official DAMM v2: compounding_fee_bps splits the LP fee between reserves
    // and claimable balance. It is not deducted from the swapper again.
    let (adapter, f, view) = fixture(2);
    let baseline = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("baseline quote");

    let mut bytes = f.bytes.clone();
    // `off::COMPOUNDING_FEE_BPS` in the pool layout.
    bytes[54..56].copy_from_slice(&5_000u16.to_le_bytes());
    let pool = f.pool;
    let view = view_from(vec![
        snap(&pool, &DAMM_V2_PROGRAM_ID, bytes),
        snap(&f.mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&f.mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(
            &f.vault_a,
            &spl_token::ID,
            pool_vault_bytes(&f.mint_a, 1_000_000),
        ),
        snap(
            &f.vault_b,
            &spl_token::ID,
            pool_vault_bytes(&f.mint_b, 1_000_000),
        ),
    ]);
    let quoted = adapter
        .quote_exact_in(&pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("compounding share does not reject the quote");
    assert_eq!(quoted.amount_out, baseline.amount_out);
    assert_eq!(quoted.fee, baseline.fee);
    assert_eq!(quoted.protocol_fee, baseline.protocol_fee);
    assert_eq!(quoted.amount_out, 90_909 - 37);
}

#[test]
fn only_b_fee_on_input_matches_hand_computation() {
    let (adapter, f, view) = fixture(1);

    // B -> A: fees on input.
    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(false))
        .expect("quote");
    assert_eq!(quote.amount_out, 90_876);
    assert_eq!(quote.fee, 32);
    assert_eq!(quote.protocol_fee, 8);

    // A -> B: fees on output.
    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");
    assert_eq!(quote.amount_out, 90_909 - 37);
    assert_eq!(quote.fee, 30);
    assert_eq!(quote.protocol_fee, 7);
}

#[test]
fn concentrated_quote_matches_constant_product_within_rounding() {
    let (adapter, f, view) = fixture(0);
    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");

    let cp_out =
        1_000_000u128 * u128::from(TRADE_AMOUNT) / (1_000_000u128 + u128::from(TRADE_AMOUNT));
    // The curve output equals the constant-product value within rounding;
    // the swapper receives it minus the trading fee.
    let gross_out = u128::from(quote.amount_out) + u128::from(quote.fee + quote.protocol_fee);
    assert!(
        (i128::try_from(gross_out).expect("fits") - i128::try_from(cp_out).expect("fits")).abs()
            <= 1,
        "gross out {gross_out} vs cp {cp_out}"
    );
    // Fee on output: ceil(gross * 400_000 / 1e9); protocol keeps 20%.
    let total_fee = u128::from(quote.fee + quote.protocol_fee);
    assert_eq!(total_fee, (gross_out * 400_000).div_ceil(1_000_000_000));
    assert_eq!(
        u128::from(quote.protocol_fee),
        total_fee * u128::from(PROTOCOL_FEE_PERCENT) / 100
    );
}

#[test]
fn transfer_fees_are_applied_on_both_legs() {
    let (adapter, f, view) = fixture_with_mints(
        2,
        token_2022_mint_bytes(1_000, 1_000_000),
        &spl_token_2022::ID,
        token_2022_mint_bytes(1_000, 1_000_000),
        &spl_token_2022::ID,
    );

    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");

    // Input 10% transfer fee: net 90_000. Curve out floor(1e6*90_000/1.09e6)
    // = 82_568. Trading fee = ceil(82_568*400_000/1e9) = 34, so the pool
    // transfers 82_534; the token program then charges 10% on that transfer
    // (ceil(8_253.4) = 8_254) and the user receives 74_280.
    assert_eq!(quote.amount_out, 74_280);
    assert_eq!(quote.consumed_input, TRADE_AMOUNT);
}

#[test]
fn depth_profile_reports_reserves_and_first_step() {
    let (adapter, f, view) = fixture(2);
    let depth = adapter
        .depth_profile(&f.pool, &view, SwapForY(true))
        .expect("depth");
    assert_eq!(depth.absorbable_input, 1_000_000);
    assert_eq!(depth.marginal_rate, (1_000_000, 1_000_000));
    assert_eq!(depth.step_bps, 25);
    // first step input = 1e6 * (sqrt(1.0025) - 1) ~= 1_249.2
    let expected = (1_000_000f64 * (1.002_5f64.sqrt() - 1.0)) as u64;
    let got_i = i64::try_from(depth.first_step_depth).expect("fits");
    let expected_i = i64::try_from(expected).expect("fits");
    assert!((got_i - expected_i).abs() <= 1);

    let concentrated = fixture(0);
    let depth = concentrated
        .0
        .depth_profile(&concentrated.1.pool, &concentrated.2, SwapForY(true))
        .expect("depth");
    assert!(depth.absorbable_input > 0);
    assert_eq!(depth.marginal_rate, (Q64, Q64));
}

#[test]
fn build_swap_instruction_shape_and_encoding() {
    let (adapter, f, view) = fixture(0);
    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");

    let user = Pubkey::new_unique();
    let user_token_in = Pubkey::new_unique();
    let user_token_out = Pubkey::new_unique();
    let min_amount_out = 74_000;
    let ix = adapter
        .build_swap_instruction(
            &f.pool,
            &view,
            &quote,
            min_amount_out,
            &user,
            &user_token_in,
            &user_token_out,
        )
        .expect("instruction");

    assert_eq!(ix.program_id, DAMM_V2_PROGRAM_ID);
    assert_eq!(ix.accounts.len(), SWAP_INSTRUCTION_ACCOUNTS);
    assert_eq!(ix.accounts[0].pubkey, adapter_pool_authority(&adapter));
    assert!(!ix.accounts[0].is_writable && !ix.accounts[0].is_signer);
    assert_eq!(ix.accounts[1].pubkey, f.pool);
    assert!(ix.accounts[1].is_writable && !ix.accounts[1].is_signer);
    assert_eq!(ix.accounts[2].pubkey, user_token_in);
    assert!(ix.accounts[2].is_writable);
    assert_eq!(ix.accounts[3].pubkey, user_token_out);
    assert!(ix.accounts[3].is_writable);
    assert_eq!(ix.accounts[4].pubkey, f.vault_a);
    assert!(ix.accounts[4].is_writable);
    assert_eq!(ix.accounts[5].pubkey, f.vault_b);
    assert!(ix.accounts[5].is_writable);
    assert_eq!(ix.accounts[6].pubkey, f.mint_a);
    assert!(!ix.accounts[6].is_writable);
    assert_eq!(ix.accounts[7].pubkey, f.mint_b);
    assert!(!ix.accounts[7].is_writable);
    assert_eq!(ix.accounts[8].pubkey, user);
    assert!(ix.accounts[8].is_signer && ix.accounts[8].is_writable);
    assert_eq!(ix.accounts[9].pubkey, spl_token::ID);
    assert_eq!(ix.accounts[10].pubkey, spl_token::ID);
    assert_eq!(ix.accounts[11].pubkey, DAMM_V2_PROGRAM_ID);
    assert_eq!(ix.accounts[13].pubkey, DAMM_V2_PROGRAM_ID);

    let mut data = vec![0xf8, 0xc6, 0x9e, 0x91, 0xe1, 0x75, 0x87, 0xc8];
    data.extend_from_slice(&quote.consumed_input.to_le_bytes());
    data.extend_from_slice(&min_amount_out.to_le_bytes());
    assert_eq!(ix.data, data);

    // Repeated metas are legal (v1 deduplicates keys at the message level):
    // the token program serves both mints and the referral sentinel is the
    // program id itself, so 14 metas cover 12 distinct keys.
    let mut keys = ix.accounts.iter().map(|m| m.pubkey).collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 12);
}

fn adapter_pool_authority(_adapter: &DammV2Adapter) -> Pubkey {
    Pubkey::find_program_address(&[b"pool_authority"], &DAMM_V2_PROGRAM_ID).0
}

#[test]
fn custom_program_id_is_used_for_referral_none_sentinel() {
    let custom_program = Pubkey::new_unique();
    let (adapter, f, view) = fixture_for_program(custom_program, 0);
    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");
    let user = Pubkey::new_unique();
    let ix = adapter
        .build_swap_instruction(
            &f.pool,
            &view,
            &quote,
            1,
            &user,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
        )
        .expect("instruction");

    assert_eq!(ix.program_id, custom_program);
    // Account 12 (zero-based 11) is the referral-none sentinel.
    assert_eq!(ix.accounts[11].pubkey, custom_program);
    // Account 14 (zero-based 13) is the program account required by event CPI.
    assert_eq!(ix.accounts[13].pubkey, custom_program);
    assert_eq!(
        ix.accounts[12].pubkey,
        Pubkey::find_program_address(&[b"__event_authority"], &custom_program).0
    );
}

#[test]
fn build_rejects_provenance_drift() {
    let (adapter, f, view) = fixture(0);
    let quote = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect("quote");

    let drifted_pool_bytes = {
        let mut d = f.bytes.clone();
        d[8..16].copy_from_slice(&500_000u64.to_le_bytes());
        d
    };
    let drifted_view = view_from(vec![
        snap(&f.pool, &DAMM_V2_PROGRAM_ID, drifted_pool_bytes),
        snap(&f.mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&f.mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(&f.vault_a, &spl_token::ID, vec![0u8; 165]),
        snap(&f.vault_b, &spl_token::ID, vec![0u8; 165]),
    ]);

    let err = adapter
        .build_swap_instruction(
            &f.pool,
            &drifted_view,
            &quote,
            1,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
        )
        .expect_err("drift must reject");
    assert!(
        err.to_string().contains("provenance drifted"),
        "unexpected error: {err}"
    );
}

#[test]
fn rejects_disabled_and_pre_activation_pools() {
    let (adapter, f, view) = fixture(0);
    assert!(adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .is_ok());

    let mut disabled = f.bytes.clone();
    disabled[481] = 1;
    let disabled_view = view_from(vec![
        snap(&f.pool, &DAMM_V2_PROGRAM_ID, disabled),
        snap(&f.mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&f.mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(&f.vault_a, &spl_token::ID, vec![0u8; 165]),
        snap(&f.vault_b, &spl_token::ID, vec![0u8; 165]),
    ]);
    let err = adapter
        .quote_exact_in(&f.pool, &disabled_view, TRADE_AMOUNT, SwapForY(true))
        .expect_err("disabled must reject");
    assert!(err.to_string().contains("disabled"), "{err}");

    let mut pre = f.bytes.clone();
    pre[472..480].copy_from_slice(&2_000_000_000u64.to_le_bytes());
    let pre_view = view_from(vec![
        snap(&f.pool, &DAMM_V2_PROGRAM_ID, pre),
        snap(&f.mint_a, &spl_token::ID, classic_mint_bytes()),
        snap(&f.mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(&f.vault_a, &spl_token::ID, vec![0u8; 165]),
        snap(&f.vault_b, &spl_token::ID, vec![0u8; 165]),
    ]);
    let err = adapter
        .quote_exact_in(&f.pool, &pre_view, TRADE_AMOUNT, SwapForY(true))
        .expect_err("pre-activation must reject");
    assert!(err.to_string().contains("not active yet"), "{err}");
}

#[test]
fn rejects_unsupported_token_2022_mints() {
    // Transfer hook.
    let (adapter, f, view) = fixture_with_mints(
        0,
        token_2022_mint_bytes_with_hook(),
        &spl_token_2022::ID,
        classic_mint_bytes(),
        &spl_token::ID,
    );
    let err = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect_err("hook must reject");
    assert!(err.to_string().contains("transfer-hook"), "{err}");

    // Non-transferable.
    let (adapter, f, view) = fixture_with_mints(
        0,
        token_2022_mint_bytes_non_transferable(),
        &spl_token_2022::ID,
        classic_mint_bytes(),
        &spl_token::ID,
    );
    let err = adapter
        .quote_exact_in(&f.pool, &view, TRADE_AMOUNT, SwapForY(true))
        .expect_err("non-transferable must reject");
    assert!(err.to_string().contains("non-transferable"), "{err}");

    // Token-2022 wrapped SOL.
    let (adapter, f, _view) = fixture_with_mints(
        0,
        classic_mint_bytes(),
        &spl_token_2022::ID,
        classic_mint_bytes(),
        &spl_token::ID,
    );
    let native_2022 = spl_token_2022::native_mint::ID;
    let mut pool_bytes = f.bytes.clone();
    write_pubkey(&mut pool_bytes, 168, &native_2022);
    let native_view = view_from(vec![
        snap(&f.pool, &DAMM_V2_PROGRAM_ID, pool_bytes),
        snap(&native_2022, &spl_token_2022::ID, classic_mint_bytes()),
        snap(&f.mint_b, &spl_token::ID, classic_mint_bytes()),
        snap(&f.vault_a, &spl_token::ID, vec![0u8; 165]),
        snap(&f.vault_b, &spl_token::ID, vec![0u8; 165]),
    ]);
    let err = adapter
        .quote_exact_in(&f.pool, &native_view, TRADE_AMOUNT, SwapForY(true))
        .expect_err("token-2022 wrapped SOL must reject");
    assert!(err.to_string().contains("wrapped SOL"), "{err}");
}

#[test]
fn rejects_zero_amount_and_wrong_owner() {
    let (adapter, f, view) = fixture(0);
    assert!(matches!(
        adapter.quote_exact_in(&f.pool, &view, 0, SwapForY(true)),
        Err(ArbError::Protocol(_))
    ));

    let foreign = view_from(vec![snap(&f.pool, &spl_token::ID, f.bytes.clone())]);
    assert!(adapter.pool_mints(&f.pool, &foreign).is_err());
}
