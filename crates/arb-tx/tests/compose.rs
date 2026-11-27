//! Fixture tests: a real evaluated plan (synthetic kLend reserve + two DLMM
//! pools) composed into a full flash-loan arbitrage transaction, verifying
//! ordering, borrow index, fee reconciliation, caps, and v0 sealing.

use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::DexAdapter;
use arb_strategy::{evaluate_loop, ArbLoop, ExternalCosts};
use arb_tx::{
    compose_flash_arb, seal_message, FlashArbAccounts, TipTransfer, TxConstraints,
    BASE_FEE_LAMPORTS_PER_SIGNATURE,
};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, UnixTimestampNs, WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::BinArrayExtension;
use klend_interface::state::{Reserve, SplDiscriminate};
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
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
    lb_pair.reserve_x = Pubkey::new_unique();
    lb_pair.reserve_y = Pubkey::new_unique();
    lb_pair.oracle = Pubkey::new_unique();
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
    reserve.liquidity.supply_vault = Pubkey::new_unique();
    reserve.liquidity.fee_vault = Pubkey::new_unique();
    reserve.liquidity.total_available_amount = RESERVE_AVAILABLE;
    reserve.liquidity.token_program = spl_token::ID;
    reserve.config.status = 0;
    reserve.config.fees.flash_loan_fee_sf = 0;

    let mut reserve_data = Reserve::SPL_DISCRIMINATOR_SLICE.to_vec();
    reserve_data.extend_from_slice(bytemuck::bytes_of(&reserve));

    let pool_reserve_amount = BIN_LIQUIDITY * 10;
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
            token_account_bytes(&pool_a_fix.reserve_x, &loan_mint, pool_reserve_amount),
        ),
        snap(
            &pool_a_fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_a_fix.reserve_y, &mid_mint, pool_reserve_amount),
        ),
        snap(
            &pool_b_fix.reserve_x,
            &spl_token::ID,
            token_account_bytes(&pool_b_fix.reserve_x, &loan_mint, pool_reserve_amount),
        ),
        snap(
            &pool_b_fix.reserve_y,
            &spl_token::ID,
            token_account_bytes(&pool_b_fix.reserve_y, &mid_mint, pool_reserve_amount),
        ),
        snap(&pool_a_fix.oracle, &dex.program_id(), oracle_bytes()),
        snap(&pool_b_fix.oracle, &dex.program_id(), oracle_bytes()),
        snap(&loan_mint, &spl_token::ID, classic_mint_bytes()),
        snap(&mid_mint, &spl_token::ID, classic_mint_bytes()),
        snap(
            &reserve.liquidity.supply_vault,
            &spl_token::ID,
            token_account_bytes(
                &reserve.liquidity.supply_vault,
                &loan_mint,
                RESERVE_AVAILABLE,
            ),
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
        reserve_key,
        pool_a,
        pool_b,
        view,
    }
}

fn constraints() -> TxConstraints {
    TxConstraints {
        compute_unit_limit: 300_000,
        compute_unit_price_micro_lamports: 0,
        max_compute_unit_price: 5_000_000,
        max_message_size: 1232,
        max_tip_lamports: 1_000_000,
    }
}

fn evaluate_plan(f: &Fixture, loan_amount: u64) -> arb_strategy::ArbPlan {
    let costs = ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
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
        &costs,
    )
    .expect("plan")
}

fn accounts() -> FlashArbAccounts {
    FlashArbAccounts {
        user: Pubkey::new_unique(),
        user_loan_ata: Pubkey::new_unique(),
        user_mid_ata: Pubkey::new_unique(),
    }
}

#[test]
fn full_transaction_composes_in_canonical_order() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let accs = accounts();

    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accs,
        &constraints(),
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    assert_eq!(composed.instructions.len(), 6);
    assert_eq!(composed.borrow_index, 2);
    assert_eq!(
        composed.total_cost_lamports().unwrap(),
        BASE_FEE_LAMPORTS_PER_SIGNATURE
    );

    assert_eq!(
        composed.instructions[2].program_id,
        f.flash.program_id(),
        "borrow"
    );
    assert_eq!(composed.instructions[3].program_id, f.dex.program_id());
    assert_eq!(composed.instructions[4].program_id, f.dex.program_id());
    assert_eq!(
        composed.instructions[5].program_id,
        f.flash.program_id(),
        "repay"
    );

    assert_eq!(&composed.instructions[5].data[16], &composed.borrow_index);
}

#[test]
fn cost_mismatch_between_plan_and_composition_rejects() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);

    let mut c = constraints();
    c.compute_unit_price_micro_lamports = 10;
    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &c,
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
fn price_above_cap_rejects() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let mut c = constraints();
    c.compute_unit_price_micro_lamports = 6_000_000;
    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &c,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .unwrap_err();
    assert!(err.to_string().contains("exceeds cap"), "{err}");
}

#[test]
fn tip_above_cap_rejects_and_zero_tip_rejects() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);

    let tip = TipTransfer {
        tip_account: Pubkey::new_unique(),
        lamports: 2_000_000,
    };
    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        Some(tip),
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .unwrap_err();
    assert!(err.to_string().contains("exceeds cap"), "{err}");

    let err = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        Some(TipTransfer {
            tip_account: Pubkey::new_unique(),
            lamports: 0,
        }),
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .unwrap_err();
    assert!(err.to_string().contains("zero lamports"), "{err}");
}

#[test]
fn composed_priority_fee_must_match_plan_costs() {
    let f = build_fixture();

    let costs = ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports: 420,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let plan = evaluate_loop(
        &ArbLoop {
            flash_reserve: f.reserve_key,
            loan_mint: f.loan_mint,
            pool_a: f.pool_a,
            pool_b: f.pool_b,
        },
        &f.flash,
        &f.dex,
        &f.view,
        1_000_000,
        &costs,
    )
    .expect("plan");

    let mut c = constraints();
    c.compute_unit_limit = 400_000;
    c.compute_unit_price_micro_lamports = 1_050;
    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &c,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    assert_eq!(composed.priority_fee_lamports().unwrap(), 420);
    assert_eq!(composed.total_cost_lamports().unwrap(), plan.cost_lamports);
}

#[test]
fn seal_enforces_size_and_static_key_count() {
    let f = build_fixture();
    let plan = evaluate_plan(&f, 1_000_000);
    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accounts(),
        &constraints(),
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("composed");

    let message = seal_message(
        &Pubkey::new_unique(),
        &composed.instructions,
        &[],
        Hash::new_unique(),
        1232,
    )
    .expect("sealed");

    let static_keys = match &message {
        arb_tx_reexport::V0(m) => m.account_keys.len(),
        arb_tx_reexport::Legacy(_) => panic!("sealed message must be v0"),
    };
    assert!(static_keys > 10);
    assert!(message.serialize().len() <= 1232);

    let err = seal_message(
        &Pubkey::new_unique(),
        &composed.instructions,
        &[],
        Hash::new_unique(),
        64,
    )
    .unwrap_err();
    assert!(err.to_string().contains("too large"), "{err}");
}

mod arb_tx_reexport {
    pub use solana_sdk::message::VersionedMessage::*;
}
