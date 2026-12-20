//! End-to-end two-pool Meteora DLMM arbitrage integration tests.
//!
//! Synthetic DLMM pool accounts -> real `MeteoraDlmmAdapter` quotes ->
//! real `arb_strategy::evaluate_loop` sizing -> real `arb_tx::compose_flash_arb`
//! atomic composition and Transaction v1 sealing.
//!
//! These are synthetic-fixture tests only. They prove code-path correctness
//! (direction resolution, token continuity, quote math wiring, cost
//! accounting, account metas, composition ordering and failure modes). They
//! are NOT evidence of Mainnet profitability, Mainnet account-data parity,
//! RPC simulation, or live execution.

use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::DexAdapter;
use arb_strategy::{evaluate_loop, ArbLoop, ArbPlan, ExternalCosts};
use arb_tx::{
    compose_flash_arb, seal_message_v1, FlashArbAccounts, TxConstraints, V1Budget,
    BASE_FEE_LAMPORTS_PER_SIGNATURE, TX_V1_MAX_SIZE,
};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::BinArrayExtension;
use klend_interface::state::{Reserve, SplDiscriminate};
use solana_pubkey::Pubkey;
use solana_sdk::hash::Hash;
use std::collections::HashMap;
use std::sync::Arc;

const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];

const Q64_64_ONE: u128 = 1u128 << 64;
const HALF: u128 = 1u128 << 63;
const SLOT: u64 = 200;
const HUGE: u64 = 1_000_000_000_000_000;
const RESERVE_AVAILABLE: u64 = 1_000_000_000;
const LOAN: u64 = 1_000_000;

fn snap_at(slot: u64, pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *pubkey,
        owner: *owner,
        data: Arc::from(data),
        slot: Slot(slot),
        write_version: WriteVersion(1),
        provider: ProviderId::new("fixture"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
    snap_at(SLOT, pubkey, owner, data)
}

fn zeroed<T>() -> T
where
    T: bytemuck::AnyBitPattern,
{
    bytemuck::pod_read_unaligned(&vec![0u8; std::mem::size_of::<T>()])
}

fn classic_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&HUGE.to_le_bytes());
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

fn view_from(snaps: &[AccountSnapshot]) -> SnapshotView {
    SnapshotView::new(
        ClockContext {
            slot: Slot(SLOT),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        snaps
            .iter()
            .map(|s| (s.pubkey, s.clone()))
            .collect::<HashMap<_, _>>(),
    )
}

/// One liquidity bin: global bin id, token amounts and the Q64.64 price
/// (token Y per token X) the SDK quote consumes from the account.
#[derive(Debug, Clone)]
struct BinSpec {
    id: i32,
    amount_x: u64,
    amount_y: u64,
    price: u128,
}

/// Parameterized synthetic DLMM pool: active bin, bin_step, bin layout and
/// fee configuration. Fields map 1:1 onto the pinned `lb_clmm` IDL layouts.
#[derive(Debug, Clone)]
struct PoolSpec {
    active_id: i32,
    bin_step: u16,
    bins: Vec<BinSpec>,
    base_factor: u16,
    base_fee_power_factor: u8,
    variable_fee_control: u32,
    volatility_accumulator: u32,
    protocol_share: u16,
}

impl PoolSpec {
    /// Single active bin with effectively unlimited liquidity on both sides.
    fn single_bin(active_id: i32, price: u128) -> Self {
        Self {
            active_id,
            bin_step: 10,
            bins: vec![BinSpec {
                id: active_id,
                amount_x: HUGE,
                amount_y: HUGE,
                price,
            }],
            base_factor: 0,
            base_fee_power_factor: 0,
            variable_fee_control: 0,
            volatility_accumulator: 0,
            protocol_share: 0,
        }
    }
}

const MAX_BIN_PER_ARRAY: i32 = 70;
const BIN_ARRAY_BITMAP_SIZE: i32 = 512;

fn bin_array_index(bin_id: i32) -> i64 {
    i64::from(bin_id.div_euclid(MAX_BIN_PER_ARRAY))
}

struct PoolAccounts {
    bin_array_keys: Vec<Pubkey>,
    snaps: Vec<AccountSnapshot>,
}

fn build_pool_accounts(
    pool: &Pubkey,
    mint_x: &Pubkey,
    mint_y: &Pubkey,
    spec: &PoolSpec,
    program_id: &Pubkey,
) -> PoolAccounts {
    let mut lb_pair: LbPair = zeroed();
    lb_pair.pair_type = 0;
    lb_pair.active_id = spec.active_id;
    lb_pair.bin_step = spec.bin_step;
    lb_pair.status = 0;
    lb_pair.activation_type = 0;
    lb_pair.token_x_mint = *mint_x;
    lb_pair.token_y_mint = *mint_y;
    lb_pair.reserve_x = commons::derive_reserve_pda(*mint_x, *pool).0;
    lb_pair.reserve_y = commons::derive_reserve_pda(*mint_y, *pool).0;
    lb_pair.oracle = commons::derive_oracle_pda(*pool).0;
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.parameters.base_factor = spec.base_factor;
    lb_pair.parameters.base_fee_power_factor = spec.base_fee_power_factor;
    lb_pair.parameters.variable_fee_control = spec.variable_fee_control;
    lb_pair.parameters.protocol_share = spec.protocol_share;
    lb_pair.v_parameters.volatility_accumulator = spec.volatility_accumulator;

    // Mark every bin array that holds a fixture bin as initialized in the
    // base bitmap: bit offset = array_index + 512 (SDK `get_bin_array_offset`).
    let mut array_indexes: Vec<i64> = spec.bins.iter().map(|b| bin_array_index(b.id)).collect();
    array_indexes.sort_unstable();
    array_indexes.dedup();
    for index in &array_indexes {
        let offset = (index + i64::from(BIN_ARRAY_BITMAP_SIZE)) as usize;
        lb_pair.bin_array_bitmap[offset / 64] |= 1u64 << (offset % 64);
    }

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let mut snaps = vec![
        snap(pool, program_id, lb_pair_data),
        snap(
            &lb_pair.reserve_x,
            &spl_token::ID,
            token_account_bytes(pool, mint_x, HUGE),
        ),
        snap(
            &lb_pair.reserve_y,
            &spl_token::ID,
            token_account_bytes(pool, mint_y, HUGE),
        ),
        snap(&lb_pair.oracle, program_id, oracle_bytes()),
    ];

    let mut bin_array_keys = Vec::new();
    for index in &array_indexes {
        let key = commons::derive_bin_array_pda(*pool, *index).0;
        let mut bin_array: BinArray = zeroed();
        bin_array.index = *index;
        bin_array.lb_pair = *pool;
        for bin in spec.bins.iter().filter(|b| bin_array_index(b.id) == *index) {
            let slot = bin_array.get_bin_mut(bin.id).expect("bin inside array");
            slot.amount_x = bin.amount_x;
            slot.amount_y = bin.amount_y;
            slot.price = bin.price;
        }
        let mut data = BIN_ARRAY_DISC.to_vec();
        data.extend_from_slice(bytemuck::bytes_of(&bin_array));
        snaps.push(snap(&key, program_id, data));
        bin_array_keys.push(key);
    }

    PoolAccounts {
        bin_array_keys,
        snaps,
    }
}

struct TwoPoolFixture {
    dex: MeteoraDlmmAdapter,
    flash: KaminoKlendAdapter,
    loan_mint: Pubkey,
    reserve_key: Pubkey,
    pool_a: Pubkey,
    pool_b: Pubkey,
    pool_b_bin_arrays: Vec<Pubkey>,
    snaps: Vec<AccountSnapshot>,
    view: SnapshotView,
}

fn build_two_pool_fixture(spec_a: &PoolSpec, spec_b: &PoolSpec) -> TwoPoolFixture {
    let dex = MeteoraDlmmAdapter::mainnet(0).expect("adapter config");
    let flash = KaminoKlendAdapter::devnet(0);

    let loan_mint = Pubkey::new_unique();
    let mid_mint = Pubkey::new_unique();
    let pool_a = Pubkey::new_unique();
    let pool_b = Pubkey::new_unique();
    let pool_a_accounts =
        build_pool_accounts(&pool_a, &loan_mint, &mid_mint, spec_a, &dex.program_id());
    let pool_b_accounts =
        build_pool_accounts(&pool_b, &loan_mint, &mid_mint, spec_b, &dex.program_id());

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

    let (market_authority, _) =
        klend_interface::pda::lending_market_authority(&flash.program_id(), &lending_market);

    let mut snaps = Vec::new();
    snaps.extend(pool_a_accounts.snaps.iter().cloned());
    snaps.extend(pool_b_accounts.snaps.iter().cloned());
    snaps.push(snap(&loan_mint, &spl_token::ID, classic_mint_bytes()));
    snaps.push(snap(&mid_mint, &spl_token::ID, classic_mint_bytes()));
    snaps.push(snap(
        &reserve.liquidity.supply_vault,
        &spl_token::ID,
        token_account_bytes(&market_authority, &loan_mint, RESERVE_AVAILABLE),
    ));
    snaps.push(snap(
        &reserve.liquidity.fee_vault,
        &spl_token::ID,
        token_account_bytes(&market_authority, &loan_mint, 0),
    ));
    snaps.push(snap(&reserve_key, &flash.program_id(), reserve_data));
    snaps.push(snap(
        &lending_market,
        &flash.program_id(),
        vec![0u8; 8 + 256],
    ));

    let view = view_from(&snaps);

    TwoPoolFixture {
        dex,
        flash,
        loan_mint,
        reserve_key,
        pool_a,
        pool_b,
        pool_b_bin_arrays: pool_b_accounts.bin_array_keys,
        snaps,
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

fn plan_costs(priority_fee_lamports: u64, tip_lamports: u64) -> ExternalCosts {
    ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports,
        tip_lamports,
        raw_per_lamport: Some((1, 1)),
    }
}

fn evaluate(
    f: &TwoPoolFixture,
    pool_a: Pubkey,
    pool_b: Pubkey,
    loan_amount: u64,
    costs: &ExternalCosts,
) -> arb_errors::ArbResult<ArbPlan> {
    evaluate_loop(
        &ArbLoop {
            flash_reserve: f.reserve_key,
            loan_mint: f.loan_mint,
            pool_a,
            pool_b,
        },
        &f.flash,
        &f.dex,
        &f.view,
        loan_amount,
        costs,
    )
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

/// Price dislocation fixture: pool A quotes 1.0 mid per loan, pool B quotes
/// 0.5. Loan -> A -> mid -> B -> loan doubles the loan; the reverse loop
/// halves it. Fees are zero on both pools.
fn dislocated_fixture() -> TwoPoolFixture {
    build_two_pool_fixture(
        &PoolSpec::single_bin(0, Q64_64_ONE),
        &PoolSpec::single_bin(0, HALF),
    )
}

#[test]
fn both_directions_evaluated_and_only_the_dislocated_direction_is_profitable() {
    let f = dislocated_fixture();
    let costs = plan_costs(0, 0);

    // Direction 1: loan -> pool A (1.0) -> mid -> pool B (0.5) -> loan.
    let forward = evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).expect("forward plan");
    // Direction 2: loan -> pool B (0.5) -> mid -> pool A (1.0) -> loan.
    let reverse = evaluate(&f, f.pool_b, f.pool_a, LOAN, &costs).expect("reverse plan");

    // X->Y pays out amount_in * price; Y->X pays out amount_in / price.
    // Forward: LOAN * 1.0 / 0.5 = 2 * LOAN. Reverse: LOAN * 0.5 / 1.0 = LOAN / 2.
    assert!(
        forward.gross_profit_raw > 0,
        "forward direction must be gross-profitable, got {}",
        forward.gross_profit_raw
    );
    assert!(
        forward.net_profit_raw > 0,
        "forward direction must be net-profitable after real costs, got {}",
        forward.net_profit_raw
    );
    assert!(
        reverse.gross_profit_raw < 0,
        "reverse direction must be gross-unprofitable, got {}",
        reverse.gross_profit_raw
    );
    assert!(
        reverse.net_profit_raw < 0,
        "reverse direction must be net-unprofitable after real costs, got {}",
        reverse.net_profit_raw
    );

    // Token continuity: leg B consumes exactly leg A's output.
    assert_eq!(
        forward.leg_b.consumed_input, forward.leg_a.amount_out,
        "leg B input must equal leg A output"
    );
    assert_eq!(
        reverse.leg_b.consumed_input, reverse.leg_a.amount_out,
        "leg B input must equal leg A output"
    );
}

#[test]
fn different_active_bins_are_quoted_from_each_pools_own_state() {
    // Pool B's active bin 100 lives in bin array 1 (100 / 70 = 1).
    let f = build_two_pool_fixture(
        &PoolSpec::single_bin(0, Q64_64_ONE),
        &PoolSpec::single_bin(100, HALF),
    );

    let quote_a = f
        .dex
        .quote_exact_in(&f.pool_a, &f.view, 1_000, SwapForY::X_TO_Y)
        .expect("pool A quote");
    let quote_b = f
        .dex
        .quote_exact_in(&f.pool_b, &f.view, 1_000, SwapForY::X_TO_Y)
        .expect("pool B quote");

    assert_eq!(quote_a.amount_out, 1_000, "pool A price is exactly 1.0");
    assert_eq!(quote_b.amount_out, 500, "pool B price is exactly 0.5");

    // Both loop directions resolve and evaluate against each pool's own
    // active bin without cross-pool state contamination.
    let costs = plan_costs(0, 0);
    assert!(evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).is_ok());
    assert!(evaluate(&f, f.pool_b, f.pool_a, LOAN, &costs).is_ok());
}

#[test]
fn multi_bin_traversal_across_bin_arrays_composes_every_required_account() {
    // Pool A: active bin 0 holds only 600 of output token Y, so a 1000-loan
    // X->Y leg exhausts it and walks into bin -1 (bin array -1). Pool B keeps
    // a single deep bin at price 0.5.
    let spec_a = PoolSpec {
        active_id: 0,
        bin_step: 10,
        bins: vec![
            BinSpec {
                id: 0,
                amount_x: HUGE,
                amount_y: 600,
                price: Q64_64_ONE,
            },
            BinSpec {
                id: -1,
                amount_x: HUGE,
                amount_y: HUGE,
                price: Q64_64_ONE - (Q64_64_ONE / 100),
            },
        ],
        ..PoolSpec::single_bin(0, Q64_64_ONE)
    };
    let f = build_two_pool_fixture(&spec_a, &PoolSpec::single_bin(0, HALF));

    let costs = plan_costs(0, 0);
    let plan = evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).expect("multi-bin plan");

    let array0 = commons::derive_bin_array_pda(f.pool_a, 0).0;
    let array_minus1 = commons::derive_bin_array_pda(f.pool_a, -1).0;
    let traversed = &plan.leg_a.traversed_aux_accounts;
    assert!(
        traversed.contains(&array0) && traversed.contains(&array_minus1),
        "leg A must traverse both bin arrays, got {traversed:?}"
    );

    let accs = accounts();
    let composed = compose_flash_arb(
        &f.flash,
        &f.dex,
        &f.view,
        &plan,
        &accs,
        &constraints(),
        0,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    )
    .expect("multi-bin composition");

    // [borrow, swap A, swap B, repay]; swap A targets pool A and carries both
    // traversed bin arrays as writable remaining accounts.
    let swap_a = &composed.instructions[1];
    assert_eq!(swap_a.accounts[0].pubkey, f.pool_a);
    for key in [array0, array_minus1] {
        let meta = swap_a
            .accounts
            .iter()
            .find(|m| m.pubkey == key)
            .unwrap_or_else(|| panic!("swap A must include bin array {key}"));
        assert!(meta.is_writable, "bin arrays are writable swap accounts");
    }
    let swap_b = &composed.instructions[2];
    assert_eq!(swap_b.accounts[0].pubkey, f.pool_b);
    let pool_b_array0 = commons::derive_bin_array_pda(f.pool_b, 0).0;
    assert!(
        swap_b.accounts.iter().any(|m| m.pubkey == pool_b_array0),
        "swap B must include pool B's own bin array"
    );
}

#[test]
fn different_fee_configurations_increase_leg_costs_and_reduce_net_profit() {
    // Pool B charges a 25 bps base fee (base_factor * bin_step * 10 *
    // 10^power = 25_000 * 10 * 10 * 1 = 2_500_000 of 1e9 fee precision) and
    // takes a 20% protocol share; pool A is fee-free.
    let fee_spec_b = PoolSpec {
        base_factor: 25_000,
        protocol_share: 2_000,
        ..PoolSpec::single_bin(0, HALF)
    };
    let f = build_two_pool_fixture(&PoolSpec::single_bin(0, Q64_64_ONE), &fee_spec_b);
    let f_no_fees = build_two_pool_fixture(
        &PoolSpec::single_bin(0, Q64_64_ONE),
        &PoolSpec::single_bin(0, HALF),
    );

    let quote_b = f
        .dex
        .quote_exact_in(&f.pool_b, &f.view, LOAN, SwapForY::X_TO_Y)
        .expect("fee pool quote");
    assert!(quote_b.fee > 0, "pool B must charge a trading fee");
    assert!(
        quote_b.protocol_fee > 0,
        "pool B protocol share must produce a protocol fee"
    );
    assert!(
        quote_b.amount_out < LOAN / 2,
        "fees must reduce the quoted output below the fee-free {}",
        LOAN / 2
    );

    let costs = plan_costs(0, 0);
    let with_fees = evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).expect("plan with fees");
    let without_fees = evaluate(&f_no_fees, f_no_fees.pool_a, f_no_fees.pool_b, LOAN, &costs)
        .expect("plan without fees");
    assert!(
        with_fees.net_profit_raw < without_fees.net_profit_raw,
        "pool B fees must reduce net profit: {} vs {}",
        with_fees.net_profit_raw,
        without_fees.net_profit_raw
    );
}

#[test]
fn missing_bin_array_rejects_the_two_pool_evaluation() {
    let f = dislocated_fixture();
    let missing_key = f.pool_b_bin_arrays[0];
    let snaps: Vec<AccountSnapshot> = f
        .snaps
        .iter()
        .filter(|s| s.pubkey != missing_key)
        .cloned()
        .collect();
    let view = view_from(&snaps);

    let result = evaluate_loop(
        &ArbLoop {
            flash_reserve: f.reserve_key,
            loan_mint: f.loan_mint,
            pool_a: f.pool_a,
            pool_b: f.pool_b,
        },
        &f.flash,
        &f.dex,
        &view,
        LOAN,
        &plan_costs(0, 0),
    );
    assert!(
        result.is_err(),
        "a pool missing its bin array must fail closed, got {result:?}"
    );
}

#[test]
fn incoherent_snapshot_slots_are_rejected() {
    let f = dislocated_fixture();
    let mut snaps = f.snaps.clone();
    let stale_key = f.pool_b_bin_arrays[0];
    for snap in snaps.iter_mut().filter(|s| s.pubkey == stale_key) {
        snap.slot = Slot(SLOT + 1);
    }
    let view = view_from(&snaps);

    // The adapter runs with max_slot_skew = 0: any slot spread is incoherent.
    let result = f
        .dex
        .quote_exact_in(&f.pool_a, &view, LOAN, SwapForY::X_TO_Y);
    assert!(
        result.is_err(),
        "a snapshot slot spread beyond the skew bound must be rejected"
    );
}

#[test]
fn oversized_trade_is_rejected_when_pool_liquidity_is_insufficient() {
    // Pool A's only bin can output at most 1_000 of the mid token.
    let spec_a = PoolSpec {
        bins: vec![BinSpec {
            id: 0,
            amount_x: HUGE,
            amount_y: 1_000,
            price: Q64_64_ONE,
        }],
        ..PoolSpec::single_bin(0, Q64_64_ONE)
    };
    let f = build_two_pool_fixture(&spec_a, &PoolSpec::single_bin(0, HALF));

    let result = evaluate(&f, f.pool_a, f.pool_b, 100 * LOAN, &plan_costs(0, 0));
    assert!(
        result.is_err(),
        "a trade exceeding pool liquidity must be rejected, got {result:?}"
    );
}

#[test]
fn equal_pool_prices_yield_no_gross_profit_and_negative_net_profit() {
    let f = build_two_pool_fixture(
        &PoolSpec::single_bin(0, Q64_64_ONE),
        &PoolSpec::single_bin(0, Q64_64_ONE),
    );
    let costs = plan_costs(0, 0);
    let plan = evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).expect("plan");

    assert!(
        plan.gross_profit_raw <= 0,
        "identical prices cannot yield gross profit, got {}",
        plan.gross_profit_raw
    );
    assert!(
        plan.net_profit_raw < 0,
        "network fees must make the route net-unprofitable, got {}",
        plan.net_profit_raw
    );
}

#[test]
fn atomic_composition_links_both_pools_swaps_and_seals_to_v1() {
    let f = dislocated_fixture();
    let costs = plan_costs(1_000, 0);
    let plan = evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).expect("plan");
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
        composed.instructions[0].program_id,
        f.flash.program_id(),
        "flash borrow first"
    );
    let swap_a = &composed.instructions[1];
    let swap_b = &composed.instructions[2];
    assert_eq!(swap_a.program_id, f.dex.program_id());
    assert_eq!(swap_b.program_id, f.dex.program_id());
    assert_eq!(
        swap_a.accounts[0].pubkey, f.pool_a,
        "first swap must target pool A"
    );
    assert_eq!(
        swap_b.accounts[0].pubkey, f.pool_b,
        "second swap must target pool B"
    );
    // Token continuity through the wallet ATAs: loan -> mid -> loan.
    let swap_a_in = swap_a
        .accounts
        .iter()
        .find(|m| m.pubkey == accs.user_loan_ata)
        .expect("swap A reads the loan ATA");
    let swap_a_out = swap_a
        .accounts
        .iter()
        .find(|m| m.pubkey == accs.user_mid_ata)
        .expect("swap A writes the mid ATA");
    assert!(swap_a_in.is_writable && swap_a_out.is_writable);
    assert!(
        swap_b
            .accounts
            .iter()
            .any(|m| m.pubkey == accs.user_mid_ata),
        "swap B reads the mid ATA written by swap A"
    );
    assert!(
        swap_b
            .accounts
            .iter()
            .any(|m| m.pubkey == accs.user_loan_ata),
        "swap B writes the loan ATA"
    );
    assert_eq!(
        composed.instructions[3].program_id,
        f.flash.program_id(),
        "flash repay last"
    );
    assert_eq!(
        &composed.instructions[3].data[16], &composed.borrow_index,
        "repay encodes the borrow instruction index"
    );

    let sealed = seal_message_v1(
        &accs.user,
        &composed.instructions,
        &budget(),
        Hash::new_unique(),
        &constraints(),
    )
    .expect("v1 seal");
    assert!(
        sealed.size_bytes <= TX_V1_MAX_SIZE,
        "sealed transaction must fit the v1 size limit"
    );
}

#[test]
fn quote_state_drift_blocks_atomic_composition() {
    let f = dislocated_fixture();
    let costs = plan_costs(0, 0);
    let plan = evaluate(&f, f.pool_a, f.pool_b, LOAN, &costs).expect("plan");

    // Mutate pool B's bin array liquidity after the quote was computed.
    let drift_key = f.pool_b_bin_arrays[0];
    let mut snaps = f.snaps.clone();
    for snap in snaps.iter_mut().filter(|s| s.pubkey == drift_key) {
        let mut data = snap.data.to_vec();
        let mut bin_array: BinArray = bytemuck::pod_read_unaligned(&data[8..]);
        let bin = bin_array.get_bin_mut(0).expect("bin 0");
        bin.amount_y /= 2;
        data.truncate(8);
        data.extend_from_slice(bytemuck::bytes_of(&bin_array));
        snap.data = Arc::from(data);
    }
    let drifted_view = view_from(&snaps);

    let result = compose_flash_arb(
        &f.flash,
        &f.dex,
        &drifted_view,
        &plan,
        &accounts(),
        &constraints(),
        0,
        None,
        plan.leg_a.amount_out,
        plan.total_repayment,
    );
    let err = result.expect_err("drifted state must block composition");
    assert!(
        err.to_string().contains("provenance drifted"),
        "expected provenance drift rejection, got: {err}"
    );
}
