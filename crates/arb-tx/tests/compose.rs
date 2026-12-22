//! Fixture tests: a real evaluated plan (synthetic kLend reserve + two DLMM
//! pools) composed into a full flash-loan arbitrage transaction, verifying
//! ordering, borrow index, fee reconciliation, caps, and Transaction v1
//! sealing (SIMD-0296 / SIMD-0385).

use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::DexAdapter;
use arb_strategy::{evaluate_loop, ArbLoop, ExternalCosts};
use arb_tx::{
    compose_flash_arb, create_associated_token_account, create_associated_token_account_idempotent,
    keypair_v1_from_bytes, seal_message_v1, FlashArbAccounts, KeypairSignerTrait, KeypairV1,
    TemporaryTokenAccount, TipTransfer, TxConstraints, V1Budget, BASE_FEE_LAMPORTS_PER_SIGNATURE,
    TX_V1_MAX_ADDRESSES, TX_V1_MAX_SIZE, TX_V1_VERSION_BYTE,
};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, UnixTimestampNs, WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::BinArrayExtension;
use klend_interface::state::{Reserve, SplDiscriminate};
use solana_message_4::VersionedMessage as VersionedMessageV1;
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
use std::collections::BTreeSet;
use std::sync::Arc;

const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];

const Q64_64_ONE: u128 = 1u128 << 64;
const SLOT: u64 = 200;
const BIN_LIQUIDITY: u64 = 1_000_000_000_000;
const RESERVE_AVAILABLE: u64 = 1_000_000_000;

fn snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *pubkey,
        owner: *owner,
        data: Arc::from(data),
        slot: Slot(SLOT),
        write_version: WriteVersion(1),
        provider: ProviderId::new("fixture"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn zeroed<T>() -> T
where
    T: bytemuck::AnyBitPattern,
{
    bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<T>()])
}

fn classic_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    data
}

fn token_account_bytes(owner: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(&mint.to_bytes());
    data[32..64].copy_from_slice(&owner.to_bytes());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = spl_token::state::AccountState::Initialized as u8;
    data
}

fn oracle_bytes() -> Vec<u8> {
    let mut data = ORACLE_DISC.to_vec();
    data.extend_from_slice(&[0u8; 128]);
    data
}

struct PoolFixture {
    lb_pair_data: Vec<u8>,
    reserve_x: Pubkey,
    reserve_y: Pubkey,
    oracle: Pubkey,
    bin_array: Pubkey,
    bin_array_data: Vec<u8>,
}

fn build_pool_fixture(
    pool: &Pubkey,
    mint_x: &Pubkey,
    mint_y: &Pubkey,
    active_bin_price: u128,
) -> PoolFixture {
    let mut lb_pair: LbPair = zeroed();
    lb_pair.pair_type = 0;
    lb_pair.active_id = 0;
    lb_pair.bin_step = 10;
    lb_pair.status = 0;
    lb_pair.activation_type = 0;
    lb_pair.token_x_mint = *mint_x;
    lb_pair.token_y_mint = *mint_y;
    lb_pair.reserve_x = commons::derive_reserve_pda(*mint_x, *pool).0;
    lb_pair.reserve_y = commons::derive_reserve_pda(*mint_y, *pool).0;
    lb_pair.oracle = commons::derive_oracle_pda(*pool).0;
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let bin_array: Pubkey = commons::derive_bin_array_pda(*pool, 0).0;
    let mut bin_array_struct: BinArray = zeroed();
    bin_array_struct.index = 0;
    bin_array_struct.lb_pair = *pool;
    let bin = bin_array_struct.get_bin_mut(0).expect("bin 0 in array");
    bin.amount_x = BIN_LIQUIDITY;
    bin.amount_y = BIN_LIQUIDITY;
    bin.price = active_bin_price;

    let mut bin_array_data = BIN_ARRAY_DISC.to_vec();
    bin_array_data.extend_from_slice(bytemuck::bytes_of(&bin_array_struct));

    PoolFixture {
        lb_pair_data,
        reserve_x: lb_pair.reserve_x,
        reserve_y: lb_pair.reserve_y,
        oracle: lb_pair.oracle,
        bin_array,
        bin_array_data,
    }
}

struct Fixture {
    dex: MeteoraDlmmAdapter,
    flash: KaminoKlendAdapter,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    reserve_key: Pubkey,
    pool_a: Pubkey,
    pool_b: Pubkey,
    view: SnapshotView,
}

fn build_fixture() -> Fixture {
    let dex = MeteoraDlmmAdapter::mainnet(0).expect("adapter config");
    let flash = KaminoKlendAdapter::mainnet(0);

    let loan_mint = Pubkey::new_unique();
    let mid_mint = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let pool_a_fix = build_pool_fixture(&pool_a, &loan_mint, &mid_mint, Q64_64_ONE);
    let pool_b_fix = build_pool_fixture(&pool_b, &loan_mint, &mid_mint, 1u128 << 63);

    let reserve_key = Pubkey::new_unique();
    let lending_market = Pubkey::new_unique();

    let mut reserve: Reserve = zeroed();
    reserve.last_update.slot = SLOT - 1;
    reserve.last_update.stale = 0;
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = loan_mint;
    let vault_pdas = klend_interface::pda::ReservePdas::derive(&flash.program_id(), &reserve_key);
    reserve.liquidity.supply_vault = vault_pdas.liquidity_supply_vault;
    reserve.liquidity.fee_vault = vault_pdas.fee_vault;
    reserve.collateral.mint_pubkey = vault_pdas.collateral_mint;
    reserve.collateral.supply_vault = vault_pdas.collateral_supply_vault;
    reserve.liquidity.total_available_amount = RESERVE_AVAILABLE;
    reserve.liquidity.token_program = spl_token::ID;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = 0;

    let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));

    let pool_reserve_amount = BIN_LIQUIDITY * 10;
    let (market_authority, _) =
        klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market);
    let snaps = vec![
        snap(&pool_a, &dex.program_id(), pool_a_fix.lb_pair_data),
        snap(
            &pool_a_fix.bin_array,
            &dex.program_id(),
            pool_a_fix.bin_array_data,
        ),
        snap(&pool_b, &dex.program_id(), pool_b_fix.lb_pair_data),
        snap(
            &pool_b_fix.bin_array,
            &dex.program_id(),
            pool_b_fix.bin_array_data,
        ),
        snap(
            &pool_a_fix.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_a, &loan_mint, pool_reserve_amount),
        ),
        snap(
            &pool_a_fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_a, &mid_mint, pool_reserve_amount),
        ),
        snap(
            &pool_b_fix.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_b, &loan_mint, pool_reserve_amount),
        ),
        snap(
            &pool_b_fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_b, &mid_mint, pool_reserve_amount),
        ),
        snap(&pool_a_fix.oracle, &dex.program_id(), oracle_bytes()),
        snap(&pool_b_fix.oracle, &dex.program_id(), oracle_bytes()),
        snap(&loan_mint, &spl_token::ID, classic_mint_bytes()),
        snap(&mid_mint, &spl_token::ID, classic_mint_bytes()),
        snap(
            &reserve.liquidity.supply_vault,
            &spl_token::ID,
            token_account_bytes(&market_authority, &loan_mint, RESERVE_AVAILABLE),
        ),
        snap(
            &reserve.liquidity.fee_vault,
            &spl_token::ID,
            token_account_bytes(&market_authority, &loan_mint, 0),
        ),
        snap(&reserve_key, &flash.program_id(), reserve_data),
        snap(&lending_market, &flash.program_id(), vec![0u8; 8 + 256]),
    ];

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(SLOT),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        snaps.into_iter().map(|s| (s.pubkey, s)).collect(),
    );

    Fixture {
        dex,
        flash,
        loan_mint,
        mid_mint,
        reserve_key,
        pool_a,
        pool_b,
        view,
    }
}

fn constraints() -> TxConstraints {
    TxConstraints {
        max_priority_fee_lamports: 1_000_000,
        max_tip_lamports: 1_000_000,
        max_message_size: TX_V1_MAX_SIZE,
    }
}

fn budget() -> V1Budget {
    V1Budget {
        compute_unit_limit: 300_000,
        loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        priority_fee_lamports: 0,
        heap_size: None,
    }
}

fn evaluate_plan(f: &Fixture, loan_amount: u64) -> arb_strategy::ArbPlan {
    evaluate_loop(
        &ArbLoop {
            flash_reserve: f.reserve_key,
            loan_mint: f.loan_mint,
            pool_a: f.pool_a,
            pool_b: f.pool_b,
        },
        &f.flash,
        &f.dex,
        &f.view,
        loan_amount,
        &plan_costs(0, 0),
    )
    .expect("plan")
}

fn plan_costs(priority_fee_lamports: u64, tip_lamports: u64) -> ExternalCosts {
    ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports,
        tip_lamports,
        raw_per_lamport: Some((1, 1)),
    }
}

fn evaluate_plan_with_costs(
    f: &Fixture,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> arb_strategy::ArbPlan {
    evaluate_loop(
        &ArbLoop {
            flash_reserve: f.reserve_key,
            loan_mint: f.loan_mint,
            pool_a: f.pool_a,
            pool_b: f.pool_b,
        },
        &f.flash,
        &f.dex,
        &f.view,
        loan_amount,
        costs,
    )
    .expect("plan")
}

fn accounts() -> FlashArbAccounts {
    FlashArbAccounts {
        user: Pubkey::new_unique(),
        user_loan_ata: Pubkey::new_unique(),
        user_mid_ata: Pubkey::new_unique(),
        ata_setup_instructions: Vec::new(),
        temporary_token_accounts: Vec::new(),
    }
}

#[test]
fn full_transaction_composes_in_canonical_order() {
    let f = build_fixture();
    let costs = plan_costs(1_000, 0);
    let plan = evaluate_plan_with_costs(&f, 1_000_000, &costs);
    let accs = accounts();

    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accs,
        &constraints(),
        costs.priority_fee_lamports,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    assert_eq!(composed.instructions.len(), 4);
    assert_eq!(composed.borrow_index, 0);
    assert_eq!(
        composed.total_cost_lamports().unwrap(),
        BASE_FEE_LAMPORTS_PER_SIGNATURE + costs.priority_fee_lamports
    );

    assert_eq!(
        composed.instructions[0].program_id,
        f.flash.program_id(),
        "borrow"
    );
    assert_eq!(composed.instructions[1].program_id, f.dex.program_id());
    assert_eq!(composed.instructions[2].program_id, f.dex.program_id());
    assert_eq!(
        composed.instructions[3].program_id,
        f.flash.program_id(),
        "repay"
    );

    assert_eq!(&composed.instructions[3].data[16], &composed.borrow_index);
}

#[test]
fn missing_wallet_atas_are_created_before_borrow_and_preserve_signature_fee() {
    let f = build_fixture();
    let costs = plan_costs(0, 0);
    let plan = evaluate_plan_with_costs(&f, 1_000_000, &costs);
    let user = Pubkey::new_unique();

    let loan_setup =
        create_associated_token_account_idempotent(&user, &user, &f.loan_mint, &spl_token::ID);
    let mid_setup = create_associated_token_account(&user, &user, &f.mid_mint, &spl_token::ID);
    let loan_ata = loan_setup.accounts[1].pubkey;
    let mid_ata = mid_setup.accounts[1].pubkey;
    let ata_program = loan_setup.program_id;

    let accounts = FlashArbAccounts {
        user,
        user_loan_ata: loan_ata,
        user_mid_ata: mid_ata,
        ata_setup_instructions: vec![loan_setup, mid_setup],
        temporary_token_accounts: vec![TemporaryTokenAccount {
            address: mid_ata,
            token_program: spl_token::ID,
        }],
    };
    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts,
        &constraints(),
        costs.priority_fee_lamports,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("ATA setup and flash arbitrage should compose");

    assert_eq!(composed.borrow_index, 2);
    assert_eq!(composed.instructions[0].program_id, ata_program);
    assert_eq!(composed.instructions[1].program_id, ata_program);
    assert_eq!(composed.instructions[0].data, vec![1]);
    // The intermediate account uses strict Create because this same tx closes it.
    assert_eq!(composed.instructions[1].data, vec![0]);
    assert_eq!(composed.instructions[2].program_id, f.flash.program_id());
    assert_eq!(composed.instructions[3].program_id, f.dex.program_id());
    assert_eq!(composed.instructions[5].program_id, f.flash.program_id());
    assert_eq!(composed.instructions[5].data[16], composed.borrow_index);
    // Cleanup occurs strictly after Kamino's flash repay and closes only the
    // newly-created intermediate ATA, never the loan ATA holding profit.
    assert_eq!(composed.instructions[6].program_id, spl_token::ID);
    assert_eq!(composed.instructions[6].data.as_slice(), &[9]);
    assert_eq!(composed.instructions[6].accounts[0].pubkey, mid_ata);
    assert_eq!(composed.instructions[6].accounts[1].pubkey, user);
    assert_eq!(composed.instructions[6].accounts[2].pubkey, user);

    // Idempotent creation is deliberately rejected for a closable ATA: an
    // ATA created by a competing transaction between preflight and execution
    // must never be closed by this route.
    let mut raced_accounts = accounts.clone();
    raced_accounts.ata_setup_instructions[1] =
        create_associated_token_account_idempotent(&user, &user, &f.mid_mint, &spl_token::ID);
    assert!(compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &raced_accounts,
        &constraints(),
        costs.priority_fee_lamports,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .is_err());

    assert_eq!(
        composed.network_fee_lamports,
        BASE_FEE_LAMPORTS_PER_SIGNATURE
    );
    assert_eq!(
        composed.total_cost_lamports().unwrap(),
        BASE_FEE_LAMPORTS_PER_SIGNATURE + costs.priority_fee_lamports
    );
}

#[test]
fn tip_shifts_borrow_index_to_one() {
    let f = build_fixture();
    let tip = TipTransfer {
        tip_account: Pubkey::new_unique(),
        lamports: 10_000,
    };
    let costs = plan_costs(0, tip.lamports);
    let plan = evaluate_plan_with_costs(&f, 1_000_000, &costs);

    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        Some(tip),
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    assert_eq!(composed.instructions.len(), 5);
    assert_eq!(composed.borrow_index, 1);
    assert_eq!(composed.instructions[0].accounts[1].pubkey, tip.tip_account);
    assert_eq!(
        composed.instructions[1].program_id,
        f.flash.program_id(),
        "borrow after tip"
    );
    assert_eq!(
        composed.instructions[4].program_id,
        f.flash.program_id(),
        "repay last"
    );
    assert_eq!(&composed.instructions[4].data[16], &composed.borrow_index);
}

#[test]
fn cost_mismatch_between_plan_and_composition_rejects() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);

    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        1_000,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("does not match plan cost"),
        "{err}"
    );
}

#[test]
fn min_out_below_total_repayment_rejects() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment - 1,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("does not cover total repayment"),
        "{err}"
    );
}

#[test]
fn priority_fee_above_cap_does_not_reject_for_the_cap() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let result = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        constraints().max_priority_fee_lamports + 1,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    );
    if let Err(err) = result {
        assert!(
            !err.to_string().contains("exceeds cap"),
            "priority fee cap no longer blocks composition: {err}"
        );
    }
}

#[test]
fn tip_above_cap_rejects_and_zero_tip_rejects() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);

    let tip = TipTransfer {
        tip_account: Pubkey::new_unique(),
        lamports: 2_000_000,
    };
    let result = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        Some(tip),
        plan.leg_a.amount_out,
        plan.total_repayment,
    );
    if let Err(err) = result {
        assert!(
            !err.to_string().contains("exceeds cap"),
            "tip cap no longer blocks composition: {err}"
        );
    }

    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        Some(TipTransfer {
            tip_account: Pubkey::new_unique(),
            lamports: 0,
        }),
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("below the Jito-enforced minimum"),
        "{err}"
    );
}

#[test]
fn composed_priority_fee_must_match_plan_costs() {
    let f = build_fixture();
    let costs = plan_costs(420, 0);
    let plan = evaluate_plan_with_costs(&f, 1_000_000, &costs);

    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        420,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    assert_eq!(composed.priority_fee_lamports, 420);
    assert_eq!(composed.total_cost_lamports().unwrap(), plan.cost_lamports);
}

#[test]
fn seal_enforces_v1_size_cap_and_unique_static_keys() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    let sealed = seal_message_v1(
        &Pubkey::new_unique(),
        &composed.instructions,
        &budget(),
        Hash::new_unique(),
        &constraints(),
    )
    .expect("sealed");

    let message = match &sealed.message {
        VersionedMessageV1::V1(m) => m,
        other => panic!("sealed message must be v1, got {other:?}"),
    };
    assert_eq!(sealed.message_bytes()[0], TX_V1_VERSION_BYTE);
    assert!(message.account_keys.len() > 10);
    assert!(message.account_keys.len() <= TX_V1_MAX_ADDRESSES);
    let unique: BTreeSet<_> = message.account_keys.iter().collect();
    assert_eq!(
        unique.len(),
        message.account_keys.len(),
        "v1 static keys must be deduplicated"
    );
    assert!(sealed.size_bytes <= TX_V1_MAX_SIZE);
    assert_eq!(
        sealed.unsigned_wire().len(),
        sealed.size_bytes,
        "envelope = 0x81-prefixed message + signature slots"
    );

    let err = seal_message_v1(
        &Pubkey::new_unique(),
        &composed.instructions,
        &budget(),
        Hash::new_unique(),
        &TxConstraints {
            max_message_size: 200,
            ..constraints()
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            arb_errors::ArbError::Transaction(arb_errors::TransactionError::TooLarge {
                max: 200,
                ..
            })
        ),
        "expected TooLarge for max_message_size=200, got: {err}"
    );
}

#[test]
fn sealed_v1_envelope_signs_and_serializes_base64() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let _composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    let keypair = KeypairV1::new_from_array([9u8; 32]);
    let material = keypair.to_bytes();
    let keypair = keypair_v1_from_bytes(&material).expect("keypair from material");
    let payer: Pubkey = keypair.pubkey().to_bytes().into();
    let user_is_payer = FlashArbAccounts {
        user: payer,
        ..accounts()
    };
    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &user_is_payer,
        &constraints(),
        0,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed with user as payer");
    let sealed = seal_message_v1(
        &payer,
        &composed.instructions,
        &budget(),
        Hash::new_unique(),
        &constraints(),
    )
    .expect("sealed");

    let signed = sealed.sign(&keypair).expect("signed");
    assert_eq!(signed.len(), sealed.size_bytes);
    assert_eq!(signed[0], TX_V1_VERSION_BYTE);
    let sig_bytes = usize::from(sealed.num_signatures) * 64;
    assert_ne!(
        &signed[sealed.size_bytes - sig_bytes..],
        &vec![0u8; sig_bytes][..]
    );

    let b64 = sealed.signed_wire_base64(&keypair).expect("base64");
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&b64)
        .expect("valid base64");
    assert_eq!(decoded, signed);

    let unsigned = sealed.unsigned_wire_base64();
    let decoded_unsigned = base64::engine::general_purpose::STANDARD
        .decode(&unsigned)
        .expect("valid base64");
    assert_eq!(decoded_unsigned.len(), sealed.size_bytes);
}

struct ThreeHopFixture {
    dex: MeteoraDlmmAdapter,
    flash: KaminoKlendAdapter,
    view: SnapshotView,
    route: arb_strategy::MultiHopRoute,
}

fn build_three_hop_fixture() -> ThreeHopFixture {
    use arb_strategy::{LegDirection, MultiHopRoute, RouteHop};
    use arb_types::SwapForY;

    let dex = MeteoraDlmmAdapter::mainnet(0).expect("adapter");
    let flash = KaminoKlendAdapter::mainnet(0);
    let mint_a = Pubkey::new_unique();
    let mint_b = Pubkey::new_unique();
    let mint_c = Pubkey::new_unique();
    let reserve_key = Pubkey::new_unique();
    let pool_ab = Pubkey::new_unique();
    let pool_bc = Pubkey::new_unique();
    let pool_ca = Pubkey::new_unique();

    let fix_ab = build_pool_fixture(&pool_ab, &mint_a, &mint_b, Q64_64_ONE);
    let fix_bc = build_pool_fixture(&pool_bc, &mint_b, &mint_c, Q64_64_ONE);
    let fix_ca = build_pool_fixture(&pool_ca, &mint_c, &mint_a, 1u128 << 65); // 2.0 A per C!

    let mut reserve: klend_interface::state::Reserve = zeroed();
    reserve.version = 1;
    let lending_market = Pubkey::new_unique();
    reserve.lending_market = lending_market;
    reserve.liquidity.mint_pubkey = mint_a;
    reserve.liquidity.mint_decimals = 6;
    reserve.liquidity.total_available_amount = RESERVE_AVAILABLE;
    reserve.liquidity.token_program = spl_token::ID;
    let vault_pdas = klend_interface::pda::ReservePdas::derive(&flash.program_id(), &reserve_key);
    reserve.liquidity.supply_vault = vault_pdas.liquidity_supply_vault;
    reserve.liquidity.fee_vault = vault_pdas.fee_vault;
    reserve.collateral.mint_pubkey = vault_pdas.collateral_mint;
    reserve.collateral.supply_vault = vault_pdas.collateral_supply_vault;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = 0;
    let mut reserve_data = klend_interface::state::Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));
    let (market_authority, _) =
        klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market);

    let mut entries = std::collections::HashMap::new();
    for (p, fix) in [(pool_ab, &fix_ab), (pool_bc, &fix_bc), (pool_ca, &fix_ca)] {
        entries.insert(p, snap(&p, &dex.program_id(), fix.lb_pair_data.clone()));
        entries.insert(
            fix.reserve_x,
            snap(
                &fix.reserve_x,
                &spl_token::ID,
                token_account_bytes(&p, &mint_a, 10_000_000_000),
            ),
        );
        entries.insert(
            fix.reserve_y,
            snap(
                &fix.reserve_y,
                &spl_token::ID,
                token_account_bytes(&p, &mint_b, 10_000_000_000),
            ),
        );
        entries.insert(
            fix.oracle,
            snap(&fix.oracle, &dex.program_id(), oracle_bytes()),
        );
        entries.insert(
            fix.bin_array,
            snap(
                &fix.bin_array,
                &dex.program_id(),
                fix.bin_array_data.clone(),
            ),
        );
    }
    // Fix exact mints inside reserve_x / reserve_y per pool so reserve validation matches.
    entries.insert(
        fix_ab.reserve_x,
        snap(
            &fix_ab.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_ab, &mint_a, 10_000_000_000),
        ),
    );
    entries.insert(
        fix_ab.reserve_y,
        snap(
            &fix_ab.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_ab, &mint_b, 10_000_000_000),
        ),
    );
    entries.insert(
        fix_bc.reserve_x,
        snap(
            &fix_bc.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_bc, &mint_b, 10_000_000_000),
        ),
    );
    entries.insert(
        fix_bc.reserve_y,
        snap(
            &fix_bc.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_bc, &mint_c, 10_000_000_000),
        ),
    );
    entries.insert(
        fix_ca.reserve_x,
        snap(
            &fix_ca.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_ca, &mint_c, 10_000_000_000),
        ),
    );
    entries.insert(
        fix_ca.reserve_y,
        snap(
            &fix_ca.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_ca, &mint_a, 10_000_000_000),
        ),
    );
    for m in [mint_a, mint_b, mint_c] {
        entries.insert(m, snap(&m, &spl_token::ID, classic_mint_bytes()));
    }
    entries.insert(
        reserve_key,
        snap(&reserve_key, &flash.program_id(), reserve_data),
    );
    entries.insert(
        lending_market,
        snap(&lending_market, &flash.program_id(), vec![0u8; 64]),
    );
    entries.insert(
        reserve.liquidity.supply_vault,
        snap(
            &reserve.liquidity.supply_vault,
            &spl_token::ID,
            token_account_bytes(&market_authority, &mint_a, RESERVE_AVAILABLE),
        ),
    );
    entries.insert(
        reserve.liquidity.fee_vault,
        snap(
            &reserve.liquidity.fee_vault,
            &spl_token::ID,
            token_account_bytes(&market_authority, &mint_a, 0),
        ),
    );
    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(SLOT),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        entries,
    );

    let route = MultiHopRoute {
        flash_reserve: reserve_key,
        loan_mint: mint_a,
        hops: vec![
            RouteHop {
                pool: pool_ab,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: mint_a,
                    output_mint: mint_b,
                },
            },
            RouteHop {
                pool: pool_bc,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: mint_b,
                    output_mint: mint_c,
                },
            },
            RouteHop {
                pool: pool_ca,
                direction: LegDirection {
                    swap_for_y: SwapForY::X_TO_Y,
                    input_mint: mint_c,
                    output_mint: mint_a,
                },
            },
        ],
    };
    ThreeHopFixture {
        dex,
        flash,
        view,
        route,
    }
}

#[test]
fn multi_hop_flash_arb_composes_three_dlmm_pools_and_roundtrips_v1() {
    use arb_tx::{compose_multi_hop_flash_arb, ComposeOptions, MultiHopFlashArbAccounts, SealedV1};

    let fix = build_three_hop_fixture();
    let costs = ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let plan = arb_strategy::evaluate_multi_hop_route(
        &fix.route, &fix.flash, &fix.dex, &fix.view, 1_000_000, &costs,
    )
    .expect("3-hop eval");
    assert_eq!(plan.legs[2].amount_out, 2_000_000);
    assert_eq!(plan.gross_profit_raw, 1_000_000);

    let keypair = KeypairV1::new_from_array([7u8; 32]);
    let user: Pubkey = keypair.pubkey().to_bytes().into();
    let temporary_mint = fix.route.hops[0].direction.output_mint;
    let temporary_token_program = spl_token::ID;
    let temporary_setup =
        create_associated_token_account(&user, &user, &temporary_mint, &temporary_token_program);
    let temporary_ata = temporary_setup.accounts[1].pubkey;
    let ata_program = temporary_setup.program_id;
    let accts = MultiHopFlashArbAccounts {
        user,
        user_loan_ata: Pubkey::new_unique(),
        intermediate_atas: vec![temporary_ata, Pubkey::new_unique()],
        ata_setup_instructions: vec![temporary_setup],
        temporary_token_accounts: vec![TemporaryTokenAccount {
            address: temporary_ata,
            token_program: temporary_token_program,
        }],
    };
    let min_outs = [
        plan.legs[0].amount_out,
        plan.legs[1].amount_out,
        plan.total_repayment,
    ];
    let composed = compose_multi_hop_flash_arb(
        &fix.flash,
        &fix.dex,
        &fix.view,
        &plan,
        &accts,
        &constraints(),
        0,
        None,
        &min_outs,
        ComposeOptions::default(),
    )
    .expect("compose 3-hop");
    assert_eq!(
        composed.instructions.len(),
        7,
        "setup + borrow + 3 swaps + repay + cleanup"
    );
    assert_eq!(composed.borrow_index, 1);
    assert_eq!(composed.instructions[0].program_id, ata_program);
    assert_eq!(composed.instructions[1].program_id, fix.flash.program_id());
    assert_eq!(composed.instructions[5].program_id, fix.flash.program_id());
    assert_eq!(composed.instructions[5].data[16], composed.borrow_index);
    assert_eq!(composed.instructions[6].program_id, spl_token::ID);
    assert_eq!(composed.instructions[6].data.as_slice(), &[9]);
    assert_eq!(composed.instructions[6].accounts[0].pubkey, temporary_ata);

    let sealed = seal_message_v1(
        &user,
        &composed.instructions,
        &budget(),
        Hash::new_unique(),
        &constraints(),
    )
    .expect("seal 3-hop v1");
    let wire = sealed.sign(&keypair).expect("sign 3-hop v1");
    let deser = SealedV1::from_wire(&wire).expect("deserialize 3-hop v1");
    deser.verify_signatures().expect("verify 3-hop v1");
    assert_eq!(deser.to_wire(), wire);
}

/// Regression: in the N-hop composer a leading Jito tip transfer must shift
/// the recorded borrow index, and the Kamino flash-repay instruction data
/// must carry exactly that index. On chain, the kLend program loads the
/// instruction at this index from the instruction sysvar and rejects the
/// whole transaction when it is not the matching flash borrow.
#[test]
fn multi_hop_tip_precedes_borrow_and_repay_encodes_that_index() {
    use arb_tx::{compose_multi_hop_flash_arb, ComposeOptions, MultiHopFlashArbAccounts};

    let fix = build_three_hop_fixture();
    let tip_lamports = arb_tx::MIN_BUNDLE_TIP_LAMPORTS;
    let costs = ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports: 0,
        tip_lamports,
        raw_per_lamport: Some((1, 1)),
    };
    let plan = arb_strategy::evaluate_multi_hop_route(
        &fix.route, &fix.flash, &fix.dex, &fix.view, 1_000_000, &costs,
    )
    .expect("3-hop eval");

    let keypair = KeypairV1::new_from_array([9u8; 32]);
    let user: Pubkey = keypair.pubkey().to_bytes().into();
    let tip_account = Pubkey::new_unique();
    let accts = MultiHopFlashArbAccounts {
        user,
        user_loan_ata: Pubkey::new_unique(),
        intermediate_atas: vec![Pubkey::new_unique(), Pubkey::new_unique()],
        ata_setup_instructions: Vec::new(),
        temporary_token_accounts: Vec::new(),
    };
    let min_outs = [
        plan.legs[0].amount_out,
        plan.legs[1].amount_out,
        plan.total_repayment,
    ];
    let composed = compose_multi_hop_flash_arb(
        &fix.flash,
        &fix.dex,
        &fix.view,
        &plan,
        &accts,
        &constraints(),
        0,
        Some(TipTransfer {
            tip_account,
            lamports: tip_lamports,
        }),
        &min_outs,
        ComposeOptions::default(),
    )
    .expect("compose 3-hop with tip");

    assert_eq!(
        composed.borrow_index, 1,
        "leading tip transfer must shift the borrow index"
    );
    let tip_ix = &composed.instructions[0];
    assert_eq!(
        tip_ix.data.len(),
        12,
        "system transfer: 4-byte variant + u64 lamports"
    );
    assert_eq!(tip_ix.accounts[1].pubkey, tip_account);
    let borrow_ix = &composed.instructions[usize::from(composed.borrow_index)];
    assert_eq!(
        borrow_ix.program_id,
        fix.flash.program_id(),
        "flash borrow must sit at the recorded index"
    );
    let repay_ix = composed.instructions.last().expect("repay present");
    assert_eq!(repay_ix.program_id, fix.flash.program_id());
    // klend-interface flash-repay data: discriminator(8) || liquidity_amount
    // (u64 LE) || borrow_instruction_index(u8).
    assert_eq!(repay_ix.data.len(), 17);
    assert_eq!(
        repay_ix.data[16], composed.borrow_index,
        "flash-repay data must encode the composer's borrow index"
    );

    let sealed = seal_message_v1(
        &user,
        &composed.instructions,
        &budget(),
        Hash::new_unique(),
        &constraints(),
    )
    .expect("seal 3-hop v1 with tip");
    sealed.sign(&keypair).expect("sign 3-hop v1 with tip");
}
