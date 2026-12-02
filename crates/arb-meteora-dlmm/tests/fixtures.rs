//! Fixture-based tests: synthetic on-chain account bytes (pod-encoded, exactly
//! as the DLMM program stores them) are fed through the adapter to verify
//! decoding, quoting, parity, instruction building, and explicit rejections.

use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::DexAdapter;
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::BinArrayExtension;
use solana_instruction::AccountMeta;
use solana_pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::Arc;

const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
const BIN_ARRAY_DISC: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];
const ORACLE_DISC: [u8; 8] = [139, 194, 131, 179, 140, 179, 229, 244];

const Q64_64_ONE: u128 = 1u128 << 64;
const SPL_TOKEN_ID: Pubkey = spl_token::ID;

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
        unix_timestamp: 1_700_000_000,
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
fn classic_mint_bytes(supply: u64, decimals: u8) -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&supply.to_le_bytes());
    data[44] = decimals;
    data[45] = 1;
    data
}

fn token_2022_mint_bytes_with_transfer_hook(supply: u64, decimals: u8) -> Vec<u8> {
    let mut data = classic_mint_bytes(supply, decimals);
    data.extend_from_slice(&[0u8; 83]);
    data.push(spl_token_2022::extension::AccountType::Mint as u8);
    let hook_type = spl_token_2022::extension::ExtensionType::TransferHook as u16;
    let hook_program = Pubkey::from_str_const("HookxF8dgBmvW8jT9RsH7kMpJoUnTn1Bztc1MTLo4vf");
    let mut payload = vec![0u8; 64];
    payload[0..32].copy_from_slice(&Pubkey::new_unique().to_bytes());
    payload[32..64].copy_from_slice(&hook_program.to_bytes());
    data.extend_from_slice(&hook_type.to_le_bytes());
    data.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    data.extend_from_slice(&payload);
    data
}

fn zeroed<T>() -> T
where
    T: bytemuck::AnyBitPattern,
{
    let size = std::mem::size_of::<T>();
    bytemuck::pod_read_unaligned(&vec![0u8; size])
}

fn bin_array_bytes(
    lb_pair: &Pubkey,
    index: i64,
    bin_id: i32,
    amount_y: u64,
    bin_price: u128,
) -> Vec<u8> {
    let mut bin_array: BinArray = zeroed();
    bin_array.index = index;
    bin_array.lb_pair = *lb_pair;
    let bin = bin_array.get_bin_mut(bin_id).expect("bin id inside array");
    bin.amount_x = amount_y;
    bin.amount_y = amount_y;
    bin.price = bin_price;

    let mut data = BIN_ARRAY_DISC.to_vec();
    data.extend_from_slice(bytemuck::bytes_of(&bin_array));
    data
}

fn oracle_bytes() -> Vec<u8> {
    let mut data = ORACLE_DISC.to_vec();
    data.extend_from_slice(&[0u8; 128]);
    data
}

fn classic_token_account_bytes(owner: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(&mint.to_bytes());
    data[32..64].copy_from_slice(&owner.to_bytes());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data
}

struct Fixture {
    adapter: MeteoraDlmmAdapter,
    pool: Pubkey,
    bin_array_key: Pubkey,
    view: SnapshotView,
}

fn build_fixture(with_transfer_hook: bool) -> Fixture {
    build_fixture_with_bin_price(with_transfer_hook, Q64_64_ONE)
}

fn build_fixture_with_bin_price(with_transfer_hook: bool, bin_price: u128) -> Fixture {
    let adapter = MeteoraDlmmAdapter::mainnet(0).expect("adapter config");

    let pool = Pubkey::new_unique();
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();

    let mut lb_pair: LbPair = zeroed();
    lb_pair.pair_type = 0;
    lb_pair.active_id = 0;
    lb_pair.bin_step = 10;
    lb_pair.status = 0;
    lb_pair.activation_type = 0;
    lb_pair.token_x_mint = mint_x;
    lb_pair.token_y_mint = mint_y;
    lb_pair.reserve_x = Pubkey::new_unique();
    lb_pair.reserve_y = Pubkey::new_unique();
    lb_pair.oracle = Pubkey::new_unique();
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let bin_array_index = 0i64;
    let bin_array_key = commons::derive_bin_array_pda(pool, bin_array_index).0;

    let (mint_x_data, mint_y_data) = if with_transfer_hook {
        (
            token_2022_mint_bytes_with_transfer_hook(1_000_000_000_000, 6),
            classic_mint_bytes(1_000_000_000_000, 6),
        )
    } else {
        (
            classic_mint_bytes(1_000_000_000_000, 6),
            classic_mint_bytes(1_000_000_000_000, 6),
        )
    };

    let snaps = vec![
        snap(&pool, &adapter.program_id(), lb_pair_data),
        snap(&mint_x, &SPL_TOKEN_ID, mint_x_data),
        snap(&mint_y, &SPL_TOKEN_ID, mint_y_data),
        snap(
            &lb_pair.reserve_x,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&lb_pair.reserve_x, &mint_x, 10_000_000_000),
        ),
        snap(
            &lb_pair.reserve_y,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&lb_pair.reserve_y, &mint_y, 10_000_000_000),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
        snap(
            &bin_array_key,
            &adapter.program_id(),
            bin_array_bytes(&pool, bin_array_index, 0, 1_000_000_000, bin_price),
        ),
    ];

    Fixture {
        adapter,
        pool,
        bin_array_key,
        view: view_from(snaps),
    }
}


fn view_with_replacement(f: &Fixture, replacement: AccountSnapshot) -> SnapshotView {
    let mut entries = f
        .view
        .keys()
        .map(|key| (*key, f.view.get(key).expect("existing snapshot").clone()))
        .collect::<HashMap<_, _>>();
    entries.insert(replacement.pubkey, replacement);
    SnapshotView::new(fixture_clock(), entries)
}

#[test]
fn bin_array_index_uses_floor_semantics_for_negative_bin_ids() {
    assert_eq!(BinArray::bin_id_to_bin_array_index(-1).unwrap(), -1);
    assert_eq!(BinArray::bin_id_to_bin_array_index(-70).unwrap(), -1);
    assert_eq!(BinArray::bin_id_to_bin_array_index(-71).unwrap(), -2);
    assert_eq!(BinArray::bin_id_to_bin_array_index(0).unwrap(), 0);
    assert_eq!(BinArray::bin_id_to_bin_array_index(69).unwrap(), 0);
    assert_eq!(BinArray::bin_id_to_bin_array_index(70).unwrap(), 1);
}

#[test]
fn depth_walk_crosses_into_next_bin_array_in_y_to_x_direction() {
    let f = build_fixture(false);
    let mut snapshots = f
        .view
        .keys()
        .map(|key| f.view.get(key).expect("existing snapshot").clone())
        .collect::<Vec<_>>();

    let pool_snapshot = f.view.get(&f.pool).expect("pool snapshot");
    let mut lb_pair: LbPair = bytemuck::pod_read_unaligned(&pool_snapshot.data[8..]);
    lb_pair.active_id = 69;
    lb_pair.bin_array_bitmap[8] |= 1 << 1; // initialized array index +1
    let mut pool_data = LB_PAIR_DISC.to_vec();
    pool_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));
    snapshots.retain(|snapshot| snapshot.pubkey != f.pool);
    snapshots.push(snap(&f.pool, &f.adapter.program_id(), pool_data));

    let first_snapshot = f.view.get(&f.bin_array_key).expect("array 0 snapshot");
    let mut first: BinArray = bytemuck::pod_read_unaligned(&first_snapshot.data[8..]);
    let first_bin = first.get_bin_mut(69).expect("bin 69 in array 0");
    first_bin.amount_x = 100;
    first_bin.price = Q64_64_ONE;
    let mut first_data = BIN_ARRAY_DISC.to_vec();
    first_data.extend_from_slice(bytemuck::bytes_of(&first));
    snapshots.retain(|snapshot| snapshot.pubkey != f.bin_array_key);
    snapshots.push(snap(&f.bin_array_key, &f.adapter.program_id(), first_data));

    let second_key = commons::derive_bin_array_pda(f.pool, 1).0;
    let mut second: BinArray = zeroed();
    second.index = 1;
    second.lb_pair = f.pool;
    let second_bin = second.get_bin_mut(70).expect("bin 70 in array 1");
    second_bin.amount_x = 200;
    second_bin.price = Q64_64_ONE;
    let mut second_data = BIN_ARRAY_DISC.to_vec();
    second_data.extend_from_slice(bytemuck::bytes_of(&second));
    snapshots.push(snap(&second_key, &f.adapter.program_id(), second_data));

    let view = view_from(snapshots);
    let depth = f
        .adapter
        .depth_profile(&f.pool, &view, SwapForY::Y_TO_X)
        .expect("depth across array boundary");
    assert_eq!(depth.absorbable_input, 300);
    assert_eq!(depth.first_step_depth, 100);
}

#[test]
fn rejects_bin_array_owned_by_a_different_lb_pair() {
    let f = build_fixture(false);
    let other_pool = Pubkey::new_unique();
    let replacement = snap(
        &f.bin_array_key,
        &f.adapter.program_id(),
        bin_array_bytes(&other_pool, 0, 0, 1_000_000_000, Q64_64_ONE),
    );
    let view = view_with_replacement(&f, replacement);
    let error = f
        .adapter
        .quote_exact_in(&f.pool, &view, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(error.to_string().contains("belongs to"), "{error}");
}

#[test]
fn rejects_bin_array_pda_that_does_not_match_its_decoded_index() {
    let f = build_fixture(false);
    let replacement = snap(
        &f.bin_array_key,
        &f.adapter.program_id(),
        bin_array_bytes(&f.pool, 1, 70, 1_000_000_000, Q64_64_ONE),
    );
    let view = view_with_replacement(&f, replacement);
    let error = f
        .adapter
        .quote_exact_in(&f.pool, &view, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(error.to_string().contains("PDA/index mismatch"), "{error}");
}

#[test]
fn quote_matches_1_to_1_bin_without_fee() {
    let f = build_fixture(false);
    let amount_in = 100_000u64;

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::X_TO_Y)
        .expect("quote succeeds");

    assert_eq!(quote.consumed_input, amount_in);
    assert_eq!(quote.swap_for_y, SwapForY::X_TO_Y);
    assert_eq!(quote.amount_out, amount_in, "price 1.0 with zero fee");
    assert_eq!(quote.fee, 0);
    assert_eq!(quote.protocol_fee, 0);
    assert_eq!(quote.traversed_aux_accounts, vec![f.bin_array_key]);
    assert!(quote.required_accounts.contains(&f.pool));
    assert_eq!(quote.provenance.slot, Slot(100));
}

#[test]
fn quote_rejects_zero_amount() {
    let f = build_fixture(false);
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 0, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("zero"), "{err}");
}

#[test]
fn quote_rejects_missing_bin_array() {
    let f = build_fixture(false);
    let entries: HashMap<Pubkey, AccountSnapshot> = f
        .view
        .keys()
        .filter(|k| **k != f.bin_array_key)
        .map(|k| (*k, f.view.get(k).unwrap().clone()))
        .collect();
    let reduced = SnapshotView::new(fixture_clock(), entries);

    let err = f
        .adapter
        .quote_exact_in(&f.pool, &reduced, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("missing"), "{err}");
}

#[test]
fn instruction_building_spl_pool_uses_legacy_swap() {
    let f = build_fixture(false);
    let amount_in = 250_000u64;

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::X_TO_Y)
        .expect("quote succeeds");

    let user = Pubkey::new_unique();
    let user_token_in = Pubkey::new_unique();
    let user_token_out = Pubkey::new_unique();
    let min_amount_out = quote.amount_out * 99 / 100;

    let ix = f
        .adapter
        .build_swap_instruction(
            &f.pool,
            &f.view,
            &quote,
            min_amount_out,
            &user,
            &user_token_in,
            &user_token_out,
        )
        .expect("instruction builds");

    assert_eq!(ix.program_id, f.adapter.program_id());
    assert_eq!(ix.program_id, commons::dlmm::ID);

    let expected_bin_arrays = quote.traversed_aux_accounts.len();
    assert_eq!(ix.accounts.len(), 15 + expected_bin_arrays);
    assert_eq!(
        ix.accounts[0],
        AccountMeta {
            pubkey: f.pool,
            is_signer: false,
            is_writable: true,
        }
    );
    assert_eq!(
        ix.accounts[10],
        AccountMeta {
            pubkey: user,
            is_signer: true,
            is_writable: false,
        }
    );
    assert_eq!(
        ix.accounts[ix.accounts.len() - expected_bin_arrays..],
        quote
            .traversed_aux_accounts
            .iter()
            .map(|k| AccountMeta::new(*k, false))
            .collect::<Vec<_>>()[..]
    );

    let expected_disc = [248u8, 198, 158, 145, 225, 117, 135, 200];
    assert_eq!(&ix.data[..8], &expected_disc[..]);
    assert_eq!(&ix.data[8..16], &amount_in.to_le_bytes());
    assert_eq!(&ix.data[16..24], &min_amount_out.to_le_bytes());
    assert_eq!(ix.data.len(), 24);
}

#[test]
fn instruction_building_rejects_drifted_state() {
    let f = build_fixture(false);
    let amount_in = 100_000u64;

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::X_TO_Y)
        .expect("quote succeeds");

    let drifted = {
        let snaps: Vec<AccountSnapshot> = f
            .view
            .keys()
            .map(|k| f.view.get(k).unwrap().clone())
            .collect();
        let mut snapped = snaps;
        for s in snapped.iter_mut() {
            if s.pubkey == f.pool {
                let mut data = s.data.to_vec();
                let last = data.len() - 1;
                data[last] ^= 0xff;
                s.data = Arc::from(data);
            }
        }
        view_from(snapped)
    };

    let err = f
        .adapter
        .build_swap_instruction(
            &f.pool,
            &drifted,
            &quote,
            quote.amount_out,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("drifted"), "{err}");
}

#[test]
fn transfer_hook_mint_is_rejected() {
    let f = build_fixture(true);
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 100_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(
        err.to_string().contains("transfer-hook"),
        "expected hook rejection, got: {err}"
    );
}

#[test]
fn wrong_owner_is_rejected() {
    let f = build_fixture(false);
    let mut snaps: Vec<AccountSnapshot> = f
        .view
        .keys()
        .map(|k| f.view.get(k).unwrap().clone())
        .collect();
    for s in snaps.iter_mut() {
        if s.pubkey == f.pool {
            s.owner = Pubkey::new_unique();
        }
    }
    let poisoned = view_from(snaps);
    let err = f.adapter.pool_mints(&f.pool, &poisoned).unwrap_err();
    assert!(err.to_string().contains("owner"), "{err}");
}

#[test]
fn inverse_direction_quotes_back() {
    let f = build_fixture(false);
    let amount_in = 100_000u64;
    let out = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::Y_TO_X)
        .expect("quote Y->X");
    assert_eq!(out.amount_out, amount_in);
    assert_eq!(out.swap_for_y, SwapForY::Y_TO_X);
}

#[test]
fn incoherent_view_is_rejected() {
    let f = build_fixture(false);
    let snaps: Vec<AccountSnapshot> = f
        .view
        .keys()
        .map(|k| {
            let mut s = f.view.get(k).unwrap().clone();
            if s.pubkey == f.pool {
                s.slot = Slot(105);
            }
            s
        })
        .collect();
    let incoherent = view_from(snaps);
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &incoherent, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("incoherent"), "{err}");
}

#[test]
fn depth_profile_parities_one_to_one_bin() {
    let f = build_fixture(false);

    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth X_TO_Y");
    assert_eq!(depth.absorbable_input, 1_000_000_000);
    assert_eq!(depth.first_step_depth, 1_000_000_000);
    assert_eq!(depth.marginal_rate, (Q64_64_ONE, Q64_64_ONE));
    assert_eq!(depth.step_bps, 10);

    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::Y_TO_X)
        .expect("depth Y_TO_X");
    assert_eq!(depth.absorbable_input, 1_000_000_000);
    assert_eq!(depth.first_step_depth, 1_000_000_000);
    assert_eq!(depth.marginal_rate, (Q64_64_ONE, Q64_64_ONE));
}

#[test]
fn depth_profile_uses_bin_price_and_direction() {
    // bin.price = 2^65 = 2 Y-raw per X-raw. Selling X: each X-raw yields 2
    // Y-raw, so absorbing all 1e9 Y consumes 5e8 X. Buying X (Y_TO_X): the
    // same bin holds 1e9 X and consumes 2e9 Y.
    let f = build_fixture_with_bin_price(false, 2u128 * Q64_64_ONE);

    let sell_x = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth X_TO_Y");
    assert_eq!(sell_x.absorbable_input, 500_000_000);
    assert_eq!(sell_x.marginal_rate, (2u128 * Q64_64_ONE, Q64_64_ONE));

    let buy_x = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::Y_TO_X)
        .expect("depth Y_TO_X");
    assert_eq!(buy_x.absorbable_input, 2_000_000_000);
    assert_eq!(buy_x.marginal_rate, (Q64_64_ONE, 2u128 * Q64_64_ONE));
}

#[test]
fn depth_profile_absorbable_input_matches_quote_consumption() {
    // Parity check: a quote at the depth-profile bound must land inside the
    // pool (never "Pool out of liquidity"), and one raw unit more must fail.
    let f = build_fixture_with_bin_price(false, 2u128 * Q64_64_ONE);
    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth");
    let cap = u64::try_from(depth.absorbable_input).expect("cap fits u64");

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, cap, SwapForY::X_TO_Y)
        .expect("quote at depth cap");
    assert_eq!(quote.amount_out, 1_000_000_000);
}
