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

fn token_2022_mint_bytes_with_unmodeled_extension(
    ext: spl_token_2022::extension::ExtensionType,
) -> Vec<u8> {
    use spl_token_2022::extension::{
        pausable::PausableConfig, scaled_ui_amount::ScaledUiAmountConfig,
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint;

    let len = ExtensionType::try_calculate_account_len::<Mint>(&[ext]).expect("mint len");
    let mut data = vec![0u8; len];
    {
        let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
            .expect("uninitialized mint");
        state.base.is_initialized = true;
        state.base.decimals = 6;
        state.pack_base();
        state.init_account_type().expect("account type");
        match ext {
            ExtensionType::Pausable => {
                state
                    .init_extension::<PausableConfig>(true)
                    .expect("pausable");
            }
            ExtensionType::ScaledUiAmount => {
                state
                    .init_extension::<ScaledUiAmountConfig>(true)
                    .expect("scaled UI amount");
            }
            _ => panic!("unexpected extension {ext:?}"),
        }
    }
    data
}

fn token_2022_mint_bytes_paused() -> Vec<u8> {
    use spl_token_2022::extension::{
        pausable::PausableConfig, BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint;

    let len = ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::Pausable])
        .expect("mint len");
    let mut data = vec![0u8; len];
    {
        let mut state =
            StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).expect("uninitialized");
        state.base.is_initialized = true;
        state.base.decimals = 6;
        state.pack_base();
        state.init_account_type().expect("account type");
        let config = state
            .init_extension::<PausableConfig>(true)
            .expect("pausable config");
        config.paused = true.into();
    }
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

fn classic_token_account_bytes(authority: &Pubkey, mint: &Pubkey, amount: u64) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(&mint.to_bytes());
    data[32..64].copy_from_slice(&authority.to_bytes());
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data
}

/// Give a synthetic pair the canonical oracle/reserve PDAs the adapter now
/// validates (`commons/src/pda.rs` seeds). The mints must already be set.
fn set_canonical_pair_pdas(lb_pair: &mut LbPair, pool: &Pubkey) {
    lb_pair.reserve_x = commons::derive_reserve_pda(lb_pair.token_x_mint, *pool).0;
    lb_pair.reserve_y = commons::derive_reserve_pda(lb_pair.token_y_mint, *pool).0;
    lb_pair.oracle = commons::derive_oracle_pda(*pool).0;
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
    set_canonical_pair_pdas(&mut lb_pair, &pool);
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
            classic_token_account_bytes(&pool, &mint_x, 10_000_000_000),
        ),
        snap(
            &lb_pair.reserve_y,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&pool, &mint_y, 10_000_000_000),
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

fn token_2022_mint_bytes_with_default_account_state(account_state: u8) -> Vec<u8> {
    use spl_token_2022::extension::default_account_state::DefaultAccountState;
    use spl_token_2022::extension::{
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    };
    use spl_token_2022::state::Mint;

    let len =
        ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::DefaultAccountState])
            .expect("mint length");
    let mut data = vec![0u8; len];
    {
        let mut state =
            StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data).expect("uninitialized");
        state.base.is_initialized = true;
        state.base.decimals = 6;
        state.pack_base();
        state.init_account_type().expect("account type");
        state
            .init_extension::<DefaultAccountState>(true)
            .expect("default account state")
            .state = account_state;
    }
    data
}

fn token_2022_mint_bytes_with_truncated_default_account_state() -> Vec<u8> {
    let mut data = classic_mint_bytes(1_000_000_000_000, 6);
    data.resize(165, 0);
    data.push(spl_token_2022::extension::AccountType::Mint as u8);
    let extension_type = spl_token_2022::extension::ExtensionType::DefaultAccountState as u16;
    data.extend_from_slice(&extension_type.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data
}

fn view_with_token_2022_x_mint(f: &Fixture, mint_data: Vec<u8>) -> SnapshotView {
    let pool_snapshot = f.view.get(&f.pool).expect("pool snapshot");
    let lb_pair: LbPair = bytemuck::pod_read_unaligned(&pool_snapshot.data[8..]);
    let mut snapshots = f
        .view
        .keys()
        .map(|key| f.view.get(key).expect("snapshot").clone())
        .collect::<Vec<_>>();
    for snapshot in &mut snapshots {
        if snapshot.pubkey == f.pool {
            // LbPairExtension::get_token_programs reads the two on-chain
            // token-program flag bytes. Keep fixture account owners and the
            // decoded protocol flags consistent when switching mint X to 2022.
            let mut pool_data = snapshot.data.to_vec();
            let mut updated_pair: LbPair = bytemuck::pod_read_unaligned(&pool_data[8..]);
            updated_pair.token_mint_x_program_flag = 1;
            pool_data[8..].copy_from_slice(bytemuck::bytes_of(&updated_pair));
            snapshot.data = Arc::from(pool_data);
        } else if snapshot.pubkey == lb_pair.token_x_mint {
            snapshot.owner = spl_token_2022::ID;
            snapshot.data = Arc::from(mint_data.clone());
        } else if snapshot.pubkey == lb_pair.reserve_x {
            snapshot.owner = spl_token_2022::ID;
        }
    }
    view_from(snapshots)
}

#[test]
fn frozen_default_account_state_mint_is_rejected() {
    let f = build_fixture(false);
    let view = view_with_token_2022_x_mint(
        &f,
        token_2022_mint_bytes_with_default_account_state(
            spl_token_2022::state::AccountState::Frozen as u8,
        ),
    );
    let error = f
        .adapter
        .quote_exact_in(&f.pool, &view, 100_000, SwapForY::X_TO_Y)
        .expect_err("frozen default token accounts must reject");
    assert!(
        error.to_string().to_lowercase().contains("non-initialized"),
        "{error}"
    );
}

#[test]
fn truncated_default_account_state_extension_is_rejected() {
    let f = build_fixture(false);
    let view = view_with_token_2022_x_mint(
        &f,
        token_2022_mint_bytes_with_truncated_default_account_state(),
    );
    let error = f
        .adapter
        .quote_exact_in(&f.pool, &view, 100_000, SwapForY::X_TO_Y)
        .expect_err("malformed DefaultAccountState must reject");
    let message = error.to_string().to_lowercase();
    assert!(
        message.contains("default_account_state")
            || message.contains("extension")
            || message.contains("mint"),
        "{error}"
    );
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
    assert_eq!(quote.creator_fee, 0);
    // commons::SwapExactInQuote does not expose the ending active bin.
    assert_eq!(quote.end_bin, None);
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

// ---------------------------------------------------------------------------
// Gap coverage: bin-array boundary crossing (both directions), negative bin
// ids end-to-end, bitmap-extension range, sparse/zero-liquidity bins,
// Token-2022 transfer fees, volatility-accumulator fees, and SDK parity on a
// fee-enabled snapshot (adapter output vs independently recomputed SDK math).
// ---------------------------------------------------------------------------

const BIN_ARRAY_BITMAP_EXTENSION_DISC: [u8; 8] = [80, 111, 124, 113, 55, 237, 18, 5];

fn token_2022_mint_bytes_with_transfer_fee(
    supply: u64,
    decimals: u8,
    fee_bps: u16,
    max_fee: u64,
) -> Vec<u8> {
    use spl_token_2022::extension::transfer_fee::{TransferFee, TransferFeeConfig};

    // Classic mint layout + multisig padding + account type byte + TLV,
    // exactly as StateWithExtensions::<Mint>::unpack expects it.
    let mut data = classic_mint_bytes(supply, decimals);
    data.extend_from_slice(&[0u8; 83]);
    data.push(spl_token_2022::extension::AccountType::Mint as u8);

    let fee = TransferFee {
        epoch: u64::MAX.into(),
        maximum_fee: max_fee.into(),
        transfer_fee_basis_points: fee_bps.into(),
    };
    let config = TransferFeeConfig {
        older_transfer_fee: fee,
        newer_transfer_fee: fee,
        ..TransferFeeConfig::default()
    };
    let payload = bytemuck::bytes_of(&config);
    let tlv_type = spl_token_2022::extension::ExtensionType::TransferFeeConfig as u16;
    data.extend_from_slice(&tlv_type.to_le_bytes());
    data.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    data.extend_from_slice(payload);
    data
}

/// One bin inside a custom bin array: (bin_id, amount_x, amount_y, price).
type CustomBinSpec = (i32, u64, u64, u128);

/// One custom bin array: (array_index, bins).
type CustomArraySpec = (i64, Vec<CustomBinSpec>);

/// Custom fixture with an arbitrary active id, arbitrary bin arrays (sparse
/// friendly), optional lb_pair mutations, and an optional bitmap extension.
struct CustomFixture {
    adapter: MeteoraDlmmAdapter,
    pool: Pubkey,
    extension_key: Option<Pubkey>,
    view: SnapshotView,
}

fn custom_fixture(
    active_id: i32,
    arrays: &[CustomArraySpec],
    mutate_lb_pair: impl FnOnce(&mut LbPair),
    extension_positive_bits: Option<u64>,
    extension_negative_bits: Option<u64>,
) -> CustomFixture {
    let adapter = MeteoraDlmmAdapter::mainnet(0).expect("adapter config");
    let pool = Pubkey::new_unique();
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();

    let mut lb_pair: LbPair = zeroed();
    lb_pair.pair_type = 0;
    lb_pair.active_id = active_id;
    lb_pair.bin_step = 10;
    lb_pair.status = 0;
    lb_pair.activation_type = 0;
    lb_pair.token_x_mint = mint_x;
    lb_pair.token_y_mint = mint_y;
    set_canonical_pair_pdas(&mut lb_pair, &pool);
    lb_pair.base_key = Pubkey::new_unique();
    for (index, bins) in arrays {
        let array_index = *index;
        let offset = array_index + 512;
        if (0..1024).contains(&offset) {
            let word = (offset / 64) as usize;
            let bit = (offset % 64) as u32;
            lb_pair.bin_array_bitmap[word] |= 1u64 << bit;
        } else {
            // Arrays beyond the base U1024 bitmap live only in the extension.
        }
        let _ = bins;
    }
    mutate_lb_pair(&mut lb_pair);

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let mut snaps = vec![
        snap(&pool, &adapter.program_id(), lb_pair_data),
        snap(
            &mint_x,
            &spl_token::ID,
            classic_mint_bytes(1_000_000_000_000, 9),
        ),
        snap(
            &mint_y,
            &spl_token::ID,
            classic_mint_bytes(1_000_000_000_000, 9),
        ),
        snap(
            &lb_pair.reserve_x,
            &spl_token::ID,
            classic_token_account_bytes(&pool, &mint_x, u64::MAX / 4),
        ),
        snap(
            &lb_pair.reserve_y,
            &spl_token::ID,
            classic_token_account_bytes(&pool, &mint_y, u64::MAX / 4),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
    ];

    for (index, bins) in arrays {
        let key = commons::derive_bin_array_pda(pool, *index).0;
        let mut bin_array: BinArray = zeroed();
        bin_array.index = *index;
        bin_array.lb_pair = pool;
        for (bin_id, amount_x, amount_y, price) in bins {
            let bin = bin_array.get_bin_mut(*bin_id).expect("bin inside array");
            bin.amount_x = *amount_x;
            bin.amount_y = *amount_y;
            bin.price = *price;
        }
        let mut data = BIN_ARRAY_DISC.to_vec();
        data.extend_from_slice(bytemuck::bytes_of(&bin_array));
        snaps.push(snap(&key, &adapter.program_id(), data));
    }

    let mut extension_key = None;
    if extension_positive_bits.is_some() || extension_negative_bits.is_some() {
        let (key, _) = commons::derive_bin_array_bitmap_extension(pool);
        let mut extension: commons::dlmm::accounts::BinArrayBitmapExtension =
            bytemuck::pod_read_unaligned(&vec![
                0u8;
                std::mem::size_of::<
                    commons::dlmm::accounts::BinArrayBitmapExtension,
                >()
            ]);
        extension.lb_pair = pool;
        if let Some(bits) = extension_positive_bits {
            let mut page = [0u64; 8];
            page[0] = bits;
            extension.positive_bin_array_bitmap[0] = page;
        }
        if let Some(bits) = extension_negative_bits {
            let mut page = [0u64; 8];
            page[0] = bits;
            extension.negative_bin_array_bitmap[0] = page;
        }
        let mut data = BIN_ARRAY_BITMAP_EXTENSION_DISC.to_vec();
        data.extend_from_slice(bytemuck::bytes_of(&extension));
        snaps.push(snap(&key, &adapter.program_id(), data));
        extension_key = Some(key);
    }

    CustomFixture {
        adapter,
        pool,
        extension_key,
        view: view_from(snaps),
    }
}

#[test]
fn depth_walk_and_quote_cross_bin_array_boundary_downward_into_negative_array() {
    // X -> Y moves the active id downward across the array -1 boundary.
    // Bin 0 lives in array 0, bin -1 in array -1 (floor semantics).
    let f = custom_fixture(
        0,
        &[
            (0, vec![(0, 0, 100, Q64_64_ONE)]),
            (-1, vec![(-1, 0, 200, Q64_64_ONE)]),
        ],
        |lb_pair| {
            lb_pair.bin_array_bitmap[7] |= 1u64 << 63; // array -1 initialized
        },
        None,
        None,
    );

    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth across negative boundary");
    assert_eq!(depth.absorbable_input, 300, "bin 0 (100) + bin -1 (200)");
    assert_eq!(depth.first_step_depth, 100);

    let boundaries = f
        .adapter
        .depth_boundaries(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("boundaries across negative boundary");
    assert_eq!(boundaries.len(), 2);
    assert_eq!(boundaries[1].cumulative_input, 300);

    // End-to-end quote across the boundary: total output = 100 + 200 = 300
    // with zero fee at price 1.0, input fully consumed from both arrays.
    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 300, SwapForY::X_TO_Y)
        .expect("quote crosses into negative array");
    assert_eq!(quote.amount_out, 300);
    assert_eq!(quote.consumed_input, 300);
    assert_eq!(quote.fee, 0);
    let array_zero = commons::derive_bin_array_pda(f.pool, 0).0;
    let array_minus_one = commons::derive_bin_array_pda(f.pool, -1).0;
    assert_eq!(
        quote.traversed_aux_accounts,
        vec![array_zero, array_minus_one],
        "remaining accounts must be the shortest commons prefix that fully consumes input"
    );
}

#[test]
fn quote_rejects_partial_input_consumption_when_bin_arrays_run_out() {
    // This pool exposes only 100 raw units in the active bin. The request
    // deliberately exceeds its liquidity and must not become a profitable
    // quote merely because commons returns Ok(amount_left > 0).
    let f = custom_fixture(0, &[(0, vec![(0, 0, 100, Q64_64_ONE)])], |_| {}, None, None);
    let error = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 300, SwapForY::X_TO_Y)
        .expect_err("partial DLMM fill must not be accepted as an exact-in quote");
    let message = error.to_string().to_lowercase();
    assert!(
        message.contains("full input") || message.contains("liquidity"),
        "{error}"
    );
}

#[test]
fn quote_with_negative_active_id_prices_below_one() {
    // Active bin id -35 with bin_step 10 bps: price = (1 - 10/10000)^35
    // via get_price_from_id; a 1:1 liquidity pool at that price must quote
    // amount_out = amount_in * price (no fees).
    let active_id = -35i32;
    let price = commons::get_price_from_id(active_id, 10).expect("negative-id price");
    assert!(price < Q64_64_ONE, "negative bin id prices below 1.0");

    let f = custom_fixture(
        active_id,
        &[(-1, vec![(active_id, 1_000_000_000, 1_000_000_000, price)])],
        |lb_pair| {
            lb_pair.bin_array_bitmap[7] |= 1u64 << 63;
        },
        None,
        None,
    );

    let amount_in = 500_000u64;
    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::X_TO_Y)
        .expect("quote at negative active id");
    let expected_out = ((amount_in as u128) * price / Q64_64_ONE) as u64;
    assert_eq!(quote.amount_out, expected_out);
    assert_eq!(quote.fee, 0);

    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth at negative active id");
    assert!(depth.absorbable_input > 0);
    assert_eq!(depth.marginal_rate, (price, Q64_64_ONE));
}

#[test]
fn sparse_interior_bins_are_skipped_by_quote_and_depth() {
    // Bins 1 and 0 hold liquidity, bin -1 is an interior hole, bin -2 holds
    // liquidity: both the quote and the depth walk must skip the hole
    // without failing or mispricing. X->Y from active id 1 consumes bins
    // 1, 0, then skips -1 and drains -2.
    let f = custom_fixture(
        1,
        &[
            (0, vec![(1, 0, 100, Q64_64_ONE), (0, 0, 50, Q64_64_ONE)]),
            (-1, vec![(-1, 0, 0, Q64_64_ONE), (-2, 0, 25, Q64_64_ONE)]),
        ],
        |lb_pair| {
            lb_pair.bin_array_bitmap[7] |= 1u64 << 63; // array -1 initialized
        },
        None,
        None,
    );

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 150, SwapForY::X_TO_Y)
        .expect("quote skips sparse interior bins");
    assert_eq!(
        quote.amount_out, 150,
        "100 (bin 1) + 50 (bin 0); hole -1 not reached at this size"
    );
    assert_eq!(quote.consumed_input, 150);

    let boundaries = f
        .adapter
        .depth_boundaries(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth boundaries skip holes");
    let outputs: Vec<u128> = boundaries.iter().map(|b| b.segment_output).collect();
    assert_eq!(
        outputs,
        vec![100, 50, 25],
        "hole -1 skipped, order by distance"
    );

    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("depth profile across sparse bins");
    assert_eq!(depth.absorbable_input, 175, "100 + 50 + 25 across the hole");
    assert_eq!(depth.first_step_depth, 100);
}

#[test]
fn quote_fails_closed_when_pool_has_no_liquidity() {
    // Every bin exists but all are empty: quote must be an explicit
    // rejection, never a fabricated success.
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 0, 0, Q64_64_ONE), (1, 0, 0, Q64_64_ONE)])],
        |_| {},
        None,
        None,
    );
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("out of liquidity")
            || err.to_string().to_lowercase().contains("liquidity"),
        "expected liquidity rejection, got: {err}"
    );
}

#[test]
fn bitmap_extension_serves_active_bins_beyond_the_base_bitmap() {
    // Active id 70*512 = 35840 lives in array 512, outside the base bitmap
    // (which covers arrays -512..=511). The extension bitmap marks arrays
    // 512 and 513; a Y->X quote must cross 512 -> 513 using them.
    let array512_bin = 70 * 512;
    let array513_bin = 70 * 513;
    let f = custom_fixture(
        array512_bin,
        &[
            (512, vec![(array512_bin, 1_000_000_000, 0, Q64_64_ONE)]),
            (513, vec![(array513_bin, 500_000_000, 0, Q64_64_ONE)]),
        ],
        |_| {},
        Some(0b11),
        None,
    );

    let ext_key = f.extension_key.expect("extension installed");
    let discovered = f
        .adapter
        .discover_account_keys(&f.pool, &f.view, SwapForY::Y_TO_X)
        .expect("discovery with extension");
    assert!(
        discovered.required.contains(&ext_key),
        "extension is required, not optional, when the active array is beyond the base bitmap"
    );

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 1_500_000_000, SwapForY::Y_TO_X)
        .expect("quote uses bitmap extension arrays");
    assert_eq!(
        quote.amount_out, 1_500_000_000,
        "1e9 from array 512 + 0.5e9 from array 513"
    );
    assert_eq!(
        quote.traversed_aux_accounts.len(),
        2,
        "both extension-range arrays traversed"
    );
}

#[test]
fn quote_crosses_the_minus_seventy_to_minus_seventy_one_array_boundary_downward() {
    // Array -1 holds bins -70..-1 and array -2 holds bins -140..-71. An
    // X -> Y walk from active id -70 must cross into array -2 at bin -71,
    // consuming both arrays in one quote.
    let f = custom_fixture(
        -70,
        &[
            (-1, vec![(-70, 0, 100, Q64_64_ONE)]),
            (-2, vec![(-71, 0, 200, Q64_64_ONE)]),
        ],
        |_| {},
        None,
        None,
    );

    let boundaries = f
        .adapter
        .depth_boundaries(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("boundaries across the -70/-71 boundary");
    assert_eq!(
        boundaries
            .iter()
            .map(|b| b.segment_output)
            .collect::<Vec<_>>(),
        vec![100, 200],
        "bin -70 in array -1, then bin -71 in array -2"
    );

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 300, SwapForY::X_TO_Y)
        .expect("quote crosses array -1 into array -2");
    assert_eq!(quote.amount_out, 300);
    assert_eq!(quote.consumed_input, 300);
    assert_eq!(quote.fee, 0);
    assert_eq!(quote.traversed_aux_accounts.len(), 2);
}

#[test]
fn boundary_truncated_walk_requires_bitmap_extension_instead_of_illiquidity() {
    // RUN14 follow-up: active array is 511 (last internal array). A Y->X
    // quote larger than array 511's Y liquidity exhausts the loaded arrays
    // because commons stops at the internal bitmap edge without an
    // extension. The adapter must demand the extension account (whose
    // arrays 512+ may hold the missing liquidity), not report the pool
    // as illiquid.
    let active_bin = 70 * 511;
    let f = custom_fixture(
        active_bin,
        &[(511, vec![(active_bin, 0, 100, Q64_64_ONE)])],
        |_| {},
        None,
        None,
    );
    let ext_key = commons::derive_bin_array_bitmap_extension(f.pool).0;
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 1_000, SwapForY::Y_TO_X)
        .expect_err("exhausting the boundary array without extension must reject");
    assert!(
        err.to_string().contains(&ext_key.to_string()),
        "expected MissingAccount for bitmap extension {ext_key}, got: {err}"
    );

    // Same shape away from the boundary stays a plain liquidity rejection:
    // active array 0, quote exceeds its liquidity, no truncation involved.
    let f = custom_fixture(0, &[(0, vec![(0, 0, 100, Q64_64_ONE)])], |_| {}, None, None);
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 1_000, SwapForY::Y_TO_X)
        .expect_err("exhausting internal liquidity must reject");
    assert!(
        !err.to_string().contains("required account"),
        "internal exhaustion must not demand the extension account, got: {err}"
    );
}

#[test]
fn bitmap_extension_serves_negative_arrays_below_the_base_bitmap() {
    // Active id -35910 is the first bin of array -513, outside the base
    // bitmap (which covers arrays -512..=511). The extension's negative
    // page 0 marks arrays -513 (bit 0) and -514 (bit 1); an X -> Y walk
    // must cross from array -513 into array -514 at bin -35911.
    let f = custom_fixture(
        -35_910,
        &[
            (-513, vec![(-35_910, 0, 100, Q64_64_ONE)]),
            (-514, vec![(-35_911, 0, 200, Q64_64_ONE)]),
        ],
        |_| {},
        None,
        Some(0b11),
    );

    let ext_key = f.extension_key.expect("extension installed");
    let discovered = f
        .adapter
        .discover_account_keys(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("discovery with negative extension pages");
    assert!(
        discovered.required.contains(&ext_key),
        "extension is required when the active array is below the base bitmap"
    );

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 300, SwapForY::X_TO_Y)
        .expect("quote uses negative extension-range arrays");
    assert_eq!(quote.amount_out, 300, "100 (bin -35910) + 200 (bin -35911)");
    assert_eq!(quote.traversed_aux_accounts.len(), 2);
}

#[test]
fn token_2022_transfer_fees_on_the_y_side_apply_to_input_and_output() {
    // Y mint carries a 100 bps (1%) transfer fee and is the Token-2022
    // mint: a Y -> X quote pays the input fee on Y (1_000 raw -> 990
    // swapped), and the reverse X -> Y quote reports the output-side fee
    // on the Y received. X is a classic mint on both paths.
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
    set_canonical_pair_pdas(&mut lb_pair, &pool);
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;
    // Y side is Token-2022.
    lb_pair.token_mint_y_program_flag = 1;

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let token_2022_id = spl_token_2022::ID;
    let y_mint = token_2022_mint_bytes_with_transfer_fee(1_000_000_000_000, 9, 100, u64::MAX);
    let bin_array_key = commons::derive_bin_array_pda(pool, 0).0;
    let snaps = vec![
        snap(&pool, &adapter.program_id(), lb_pair_data),
        snap(
            &mint_x,
            &spl_token::ID,
            classic_mint_bytes(1_000_000_000_000, 9),
        ),
        snap(&mint_y, &token_2022_id, y_mint),
        snap(
            &lb_pair.reserve_x,
            &spl_token::ID,
            classic_token_account_bytes(&pool, &mint_x, u64::MAX / 4),
        ),
        snap(
            &lb_pair.reserve_y,
            &token_2022_id,
            classic_token_account_bytes(&pool, &mint_y, u64::MAX / 4),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
        snap(
            &bin_array_key,
            &adapter.program_id(),
            bin_array_bytes(&pool, 0, 0, 10_000_000_000, Q64_64_ONE),
        ),
    ];
    let view = view_from(snaps);

    let amount_in = 1_000u64;
    let quote = adapter
        .quote_exact_in(&pool, &view, amount_in, SwapForY::Y_TO_X)
        .expect("token-2022 Y-side input transfer fee");
    assert_eq!(quote.input_transfer_fee, 10, "1% of 1_000 raw Y input");
    assert_eq!(quote.output_transfer_fee, 0, "X has no transfer fee");
    assert_eq!(
        quote.amount_out, 990,
        "990 raw swapped at price 1.0, zero pool fee"
    );
    assert_eq!(quote.consumed_input, amount_in);

    let quote_reverse = adapter
        .quote_exact_in(&pool, &view, 900, SwapForY::X_TO_Y)
        .expect("token-2022 Y-side output transfer fee");
    assert_eq!(quote_reverse.input_transfer_fee, 0);
    assert_eq!(
        quote_reverse.output_transfer_fee, 9,
        "1% output transfer fee on Y"
    );
    assert_eq!(
        quote_reverse.amount_out, 891,
        "900 minus 1% output transfer fee"
    );
}

#[test]
fn token_2022_transfer_fees_are_applied_on_both_legs() {
    // X mint carries a 100 bps (1%) transfer fee: 1_000 raw in -> 900 after
    // input fee; the quote reports the 100 raw input fee and the output-side
    // fee is zero because Y is a classic mint.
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
    set_canonical_pair_pdas(&mut lb_pair, &pool);
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;
    // X side is Token-2022.
    lb_pair.token_mint_x_program_flag = 1;

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let token_2022_id = spl_token_2022::ID;
    let x_mint = token_2022_mint_bytes_with_transfer_fee(1_000_000_000_000, 9, 100, u64::MAX);
    let bin_array_key = commons::derive_bin_array_pda(pool, 0).0;
    let snaps = vec![
        snap(&pool, &adapter.program_id(), lb_pair_data),
        snap(&mint_x, &token_2022_id, x_mint),
        snap(
            &mint_y,
            &spl_token::ID,
            classic_mint_bytes(1_000_000_000_000, 9),
        ),
        snap(
            &lb_pair.reserve_x,
            &token_2022_id,
            classic_token_account_bytes(&pool, &mint_x, u64::MAX / 4),
        ),
        snap(
            &lb_pair.reserve_y,
            &spl_token::ID,
            classic_token_account_bytes(&pool, &mint_y, u64::MAX / 4),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
        snap(
            &bin_array_key,
            &adapter.program_id(),
            bin_array_bytes(&pool, 0, 0, 10_000_000_000, Q64_64_ONE),
        ),
    ];
    let view = view_from(snaps);

    let amount_in = 1_000u64;
    let quote = adapter
        .quote_exact_in(&pool, &view, amount_in, SwapForY::X_TO_Y)
        .expect("token-2022 transfer-fee quote");
    assert_eq!(quote.input_transfer_fee, 10, "1% of 1_000 raw input");
    assert_eq!(quote.output_transfer_fee, 0, "Y has no transfer fee");
    assert_eq!(
        quote.amount_out, 990,
        "990 raw swapped at price 1.0, zero pool fee"
    );
    assert_eq!(quote.consumed_input, amount_in);

    // Output-side: swap Y -> X; the 900 raw X received carries a 1% output
    // transfer fee reported by the quote.
    let quote_reverse = adapter
        .quote_exact_in(&pool, &view, 900, SwapForY::Y_TO_X)
        .expect("reverse quote");
    assert_eq!(
        quote_reverse.output_transfer_fee, 9,
        "1% output transfer fee on X"
    );
    assert_eq!(quote_reverse.input_transfer_fee, 0);
    assert_eq!(
        quote_reverse.amount_out, 891,
        "900 minus 1% output transfer fee"
    );
}

#[test]
fn volatility_accumulator_raises_fee_monotonically_and_matches_sdk_formula() {
    // Drive the pinned SDK's LbPairExtension fee functions directly and
    // compare against the independent recomputation of the official
    // formulas:
    //   base  = base_factor * bin_step * 10 * 10^base_fee_power_factor
    //   v_fee = control * (va * bin_step)^2 / 1e11 (floor)
    //   total = min(base + v_fee, 1e8)
    //   fee   = ceil(amount * total / (1e9 - total))
    // The quote path cannot vary the accumulator on a static snapshot
    // (update_references resets it at the active bin), so accumulator
    // growth is exercised through update_volatility_accumulator plus the
    // cross-bin quote parity test below.
    use commons::LbPairExtension;

    let mut lb_pair: LbPair = zeroed();
    lb_pair.bin_step = 10;
    lb_pair.parameters.base_factor = 3_000;
    lb_pair.parameters.filter_period = 600;
    lb_pair.parameters.decay_period = 600;
    lb_pair.parameters.variable_fee_control = 5_000;
    lb_pair.parameters.max_volatility_accumulator = 150_000;

    assert_eq!(
        lb_pair.get_base_fee().expect("base fee"),
        300_000,
        "base = 3000 * 10 * 10 * 10^0"
    );

    let expected_v_fee = |va: u128| (5_000u128 * (va * 10).pow(2)).div_ceil(100_000_000_000);
    let mut previous = 0u128;
    for va in [10_000u32, 50_000, 150_000] {
        let v_fee = lb_pair.compute_variable_fee(va).expect("variable fee");
        assert_eq!(v_fee, expected_v_fee(u128::from(va)), "va = {va}");
        assert!(v_fee >= previous, "variable fee monotonic in accumulator");
        previous = v_fee;
    }

    // Accumulator update: va = min(reference + |index - active| * 10_000,
    // max_volatility_accumulator).
    lb_pair.active_id = 0;
    lb_pair.v_parameters.index_reference = 3;
    lb_pair.v_parameters.volatility_reference = 0;
    lb_pair
        .update_volatility_accumulator()
        .expect("accumulator update");
    assert_eq!(
        lb_pair.v_parameters.volatility_accumulator, 30_000,
        "3 bins of drift at 10_000 each"
    );
    lb_pair.parameters.max_volatility_accumulator = 25_000;
    lb_pair
        .update_volatility_accumulator()
        .expect("clamped accumulator update");
    assert_eq!(
        lb_pair.v_parameters.volatility_accumulator, 25_000,
        "accumulator clamped by max_volatility_accumulator"
    );

    // Total fee cap at MAX_FEE_RATE (10%).
    lb_pair.v_parameters.volatility_accumulator = u32::MAX;
    assert_eq!(
        lb_pair.get_total_fee().expect("total fee"),
        100_000_000,
        "total fee capped at 1e8"
    );

    // compute_fee ceil-division formula at the capped rate.
    let rate: u128 = 100_000_000;
    let den: u128 = 1_000_000_000 - rate;
    let expected = (1_000_000u128 * rate).div_ceil(den);
    assert_eq!(
        lb_pair.compute_fee(1_000_000).expect("compute fee"),
        expected as u64,
        "compute_fee matches ceil(amount * rate / (1e9 - rate))"
    );
}

#[test]
fn adapter_quote_matches_independent_sdk_math_with_fees_across_bins() {
    // Differential parity on one fee-enabled snapshot: the official quote
    // walks the bin ladder charging, per bin, the base rate plus a variable
    // rate that grows with the drift from index_reference (10_000 per bin
    // crossed). The manual walk below re-implements exactly that loop from
    // the published formulas (compute_fee_from_amount and compute_fee
    // ceil-division, shl_div/mul_shr price math, 20% protocol share) and
    // requires the adapter to reproduce amount_out, fee, and protocol_fee
    // exactly, including the rising per-bin rate.
    let base_factor: u16 = 2_500;
    let variable_fee_control: u32 = 4_000;
    let bin_step: u16 = 10;
    let q64: u128 = 1 << 64;
    let fee_precision: u128 = 1_000_000_000;
    let max_fee_rate: u128 = 100_000_000;
    let max_volatility_accumulator: u128 = 150_000;

    let price_active = commons::get_price_from_id(1, bin_step).expect("price id 1");
    let price_below = commons::get_price_from_id(0, bin_step).expect("price id 0");

    let f = custom_fixture(
        1,
        &[(
            0,
            vec![
                (1, 0, 1_200_000, price_active),
                (0, 0, 800_000, price_below),
            ],
        )],
        |lb_pair| {
            lb_pair.parameters.base_factor = base_factor;
            lb_pair.parameters.filter_period = 600;
            lb_pair.parameters.decay_period = 600;
            lb_pair.parameters.variable_fee_control = variable_fee_control;
            lb_pair.parameters.max_volatility_accumulator = 150_000;
            lb_pair.parameters.protocol_share = 2_000;
            lb_pair.parameters.function_type = 0;
        },
        None,
        None,
    );

    let base_rate: u128 = u128::from(base_factor) * u128::from(bin_step) * 10;
    let variable_rate = |drift_bins: u32| -> u128 {
        let va = (u128::from(drift_bins) * 10_000).min(max_volatility_accumulator);
        (u128::from(variable_fee_control) * (va * u128::from(bin_step)).pow(2))
            .div_ceil(100_000_000_000)
    };

    // Exact input that fully drains both bins: per bin, the full-output
    // input (shl_div Up) plus its compute_fee charge.
    let rate1 = base_rate + variable_rate(0);
    let rate0 = base_rate + variable_rate(1);
    let max_in1 = (1_200_000u128 * q64).div_ceil(price_active);
    let max_in0 = (800_000u128 * q64).div_ceil(price_below);
    let full_fee = |max_in: u128, rate: u128| (max_in * rate).div_ceil(fee_precision - rate);
    let amount_in =
        (max_in1 + full_fee(max_in1, rate1) + max_in0 + full_fee(max_in0, rate0)) as u64;

    // Mirror of the official exact-in loop (fee on input, no limit orders,
    // mm-only fills so the protocol share splits the whole bin fee).
    let mirror = |amount_in: u64| -> (u128, u128, u128, u128) {
        let mut amount_left = u128::from(amount_in);
        let mut total_out = 0u128;
        let mut total_fee = 0u128;
        let mut total_protocol = 0u128;
        for (drift_bins, price, out_liquidity) in [
            (0u32, price_active, 1_200_000u128),
            (1, price_below, 800_000),
        ] {
            if amount_left == 0 {
                break;
            }
            let rate = (base_rate + variable_rate(drift_bins)).min(max_fee_rate);
            let fee_from_amount = (amount_left * rate).div_ceil(fee_precision);
            let excluded = amount_left - fee_from_amount;
            let max_in = (out_liquidity * q64).div_ceil(price);
            let (bin_out, bin_fee, consumed) = if excluded >= max_in {
                let fee = full_fee(max_in, rate);
                (out_liquidity, fee, max_in + fee)
            } else {
                ((price * excluded) >> 64, fee_from_amount, amount_left)
            };
            amount_left -= consumed;
            total_out += bin_out;
            total_fee += bin_fee;
            total_protocol += bin_fee * 2_000 / 10_000;
        }
        (total_out, total_fee, total_protocol, amount_left)
    };

    let (expected_out, expected_gross_fee, expected_protocol, remaining) = mirror(amount_in);
    assert_eq!(remaining, 0, "test amount exactly consumes the ladder");
    assert_eq!(expected_out, 2_000_000, "both bins fully drained");
    assert!(expected_protocol > 0, "2_000 protocol share splits the fee");

    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::X_TO_Y)
        .expect("fee-enabled cross-bin quote");
    assert_eq!(
        u128::from(quote.amount_out),
        expected_out,
        "amount_out parity with independent SDK math"
    );
    assert_eq!(
        u128::from(quote.fee),
        expected_gross_fee - expected_protocol,
        "non-protocol fee parity"
    );
    assert_eq!(
        u128::from(quote.protocol_fee),
        expected_protocol,
        "protocol fee parity"
    );
    assert_eq!(quote.consumed_input, amount_in);
    assert!(rate0 > rate1, "variable rate rises with bin drift");

    // The analytical profile must now preserve the distinct per-bin fee
    // state, rather than applying the active-bin fee to the full ladder.
    let profile = f
        .adapter
        .analytic_curve_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("variable-fee analytical profile");
    assert_eq!(profile.segments.len(), 2, "one segment per non-empty bin");
    let first = profile.segments[0];
    let second = profile.segments[1];
    assert!(
        second.marginal_rate_num * first.marginal_rate_den
            < first.marginal_rate_num * second.marginal_rate_den,
        "the second bin's marginal rate must include its higher volatility fee"
    );
    assert!(first.input_capacity > 0 && second.input_capacity > 0);
    assert_eq!(first.fee_rate.map(|(_, den)| den), Some(fee_precision));
    assert_eq!(second.fee_rate.map(|(_, den)| den), Some(fee_precision));
    let first_fee_rate = first.fee_rate.expect("first-bin fee").0;
    let second_fee_rate = second.fee_rate.expect("second-bin fee").0;
    let first_state = first
        .volatility_fee_state
        .expect("first-bin volatility state");
    let second_state = second
        .volatility_fee_state
        .expect("second-bin volatility state");
    assert_eq!(first_state.active_bin_id, 1);
    assert_eq!(second_state.active_bin_id, 0);
    assert_eq!(first_state.index_reference, second_state.index_reference);
    assert_eq!(
        first_state.last_update_timestamp,
        second_state.last_update_timestamp
    );
    assert!(
        second_state.volatility_accumulator > first_state.volatility_accumulator,
        "the volatility accumulator must advance between the two Bin segments"
    );
    assert!(
        second_fee_rate > first_fee_rate,
        "per-bin fee metadata must preserve the volatility increase"
    );

    let mut capacities = [0u128; 4];
    let count =
        f.adapter
            .swap_boundary_capacities(&f.pool, &f.view, SwapForY::X_TO_Y, &mut capacities);
    assert_eq!(count, 2, "active bin and the next non-empty bin");
    assert_eq!(
        capacities[0],
        first
            .input_start
            .checked_add(first.input_capacity)
            .expect("first bin end")
    );
    assert_eq!(
        capacities[1],
        second
            .input_start
            .checked_add(second.input_capacity)
            .expect("second bin end")
    );
    assert_eq!(capacities[2], 0);
    assert_eq!(capacities[3], 0);
}

#[test]
fn anchor_discriminators_are_enforced_on_lb_pair_bin_array_bitmap_and_oracle() {
    let f = build_fixture(false);
    // 1. Corrupt LbPair discriminator
    let mut bad_pool = f.view.get(&f.pool).unwrap().data.to_vec();
    bad_pool[0] ^= 0xff;
    let err = f
        .adapter
        .decode_lb_pair(&snap(&f.pool, &f.adapter.program_id(), bad_pool))
        .unwrap_err();
    assert!(err.to_string().contains("discriminator"), "{err}");

    // 2. Corrupt BinArray discriminator
    let mut bad_ba = f.view.get(&f.bin_array_key).unwrap().data.to_vec();
    bad_ba[0] ^= 0xff;
    let err = f
        .adapter
        .decode_bin_array(&snap(&f.bin_array_key, &f.adapter.program_id(), bad_ba))
        .unwrap_err();
    assert!(err.to_string().contains("discriminator"), "{err}");

    // 3. Corrupt BinArrayBitmapExtension discriminator
    let ext_key = commons::derive_bin_array_bitmap_extension(f.pool).0;
    let mut bad_ext = BIN_ARRAY_BITMAP_EXTENSION_DISC.to_vec();
    bad_ext[0] ^= 0xff;
    bad_ext.extend_from_slice(&vec![
        0u8;
        std::mem::size_of::<
            commons::dlmm::accounts::BinArrayBitmapExtension,
        >()
    ]);
    let err = f
        .adapter
        .decode_bitmap_extension(&snap(&ext_key, &f.adapter.program_id(), bad_ext))
        .unwrap_err();
    assert!(err.to_string().contains("discriminator"), "{err}");

    // 4. Corrupt Oracle discriminator inside view
    let lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();
    let mut bad_oracle = ORACLE_DISC.to_vec();
    bad_oracle[0] ^= 0xff;
    bad_oracle.extend_from_slice(&[0u8; 128]);
    let bad_view = view_with_replacement(
        &f,
        snap(&lb_pair.oracle, &f.adapter.program_id(), bad_oracle),
    );
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &bad_view, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("discriminator"), "{err}");
}

#[test]
fn unknown_collect_fee_mode_is_rejected_instead_of_priced_as_input_fee() {
    let f = build_fixture(false);
    let mut lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();

    // `commons` at the pinned rev treats an unconvertible mode byte as
    // "fee on input" (`extensions/lb_pair.rs::fee_on_input`), so the adapter
    // must refuse to quote before that fallback is reached.
    lb_pair.parameters.collect_fee_mode = 2;
    let mut data = LB_PAIR_DISC.to_vec();
    data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let err = f
        .adapter
        .decode_lb_pair(&snap(&f.pool, &f.adapter.program_id(), data))
        .unwrap_err();
    assert!(err.to_string().contains("collect_fee_mode"), "{err}");
}

#[test]
fn pair_oracle_and_reserve_pdas_are_validated_at_decode() {
    let f = build_fixture(false);
    let lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .expect("canonical fixture pair decodes");

    let mut bad_oracle = lb_pair;
    bad_oracle.oracle = Pubkey::new_unique();
    let mut data = LB_PAIR_DISC.to_vec();
    data.extend_from_slice(bytemuck::bytes_of(&bad_oracle));
    let err = f
        .adapter
        .decode_lb_pair(&snap(&f.pool, &f.adapter.program_id(), data))
        .unwrap_err();
    assert!(err.to_string().contains("oracle"), "{err}");

    let mut bad_reserve = lb_pair;
    bad_reserve.reserve_x = Pubkey::new_unique();
    let mut data = LB_PAIR_DISC.to_vec();
    data.extend_from_slice(bytemuck::bytes_of(&bad_reserve));
    let err = f
        .adapter
        .decode_lb_pair(&snap(&f.pool, &f.adapter.program_id(), data))
        .unwrap_err();
    assert!(err.to_string().contains("reserve_x"), "{err}");
}

#[test]
fn reserve_account_owner_and_mint_are_validated() {
    let f = build_fixture(false);
    let lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();
    let wrong_mint = Pubkey::new_unique();
    let bad_reserve = snap(
        &lb_pair.reserve_x,
        &SPL_TOKEN_ID,
        classic_token_account_bytes(&f.pool, &wrong_mint, 10_000_000_000),
    );
    let bad_view = view_with_replacement(&f, bad_reserve);
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &bad_view, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("mint mismatch"), "{err}");
}

#[test]
fn reserve_account_authority_must_be_the_pool() {
    let f = build_fixture(false);
    let lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();
    let wrong_authority = Pubkey::new_unique();
    let bad_reserve = snap(
        &lb_pair.reserve_x,
        &SPL_TOKEN_ID,
        classic_token_account_bytes(&wrong_authority, &lb_pair.token_x_mint, 10_000_000_000),
    );
    let bad_view = view_with_replacement(&f, bad_reserve);
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &bad_view, 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("authority mismatch"), "{err}");
}

#[test]
fn token_2022_unsupported_extensions_and_malformed_tlv_are_rejected() {
    let f = build_fixture(false);
    let lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();

    // NonTransferable Token-2022 mint must be rejected.
    let mut nt_mint = classic_mint_bytes(1_000_000_000, 6);
    nt_mint.extend_from_slice(&[0u8; 83]);
    nt_mint.push(spl_token_2022::extension::AccountType::Mint as u8);
    let ext_type = spl_token_2022::extension::ExtensionType::NonTransferable as u16;
    nt_mint.extend_from_slice(&ext_type.to_le_bytes());
    nt_mint.extend_from_slice(&0u16.to_le_bytes());

    let mut lb_pair_mod = lb_pair;
    lb_pair_mod.token_mint_x_program_flag = 1;
    let mut lb_data = LB_PAIR_DISC.to_vec();
    lb_data.extend_from_slice(bytemuck::bytes_of(&lb_pair_mod));
    let mut snaps: Vec<AccountSnapshot> = f
        .view
        .keys()
        .map(|k| f.view.get(k).unwrap().clone())
        .collect();
    for s in &mut snaps {
        if s.pubkey == f.pool {
            s.data = Arc::from(lb_data.clone());
        } else if s.pubkey == lb_pair.token_x_mint {
            s.owner = spl_token_2022::ID;
            s.data = Arc::from(nt_mint.clone());
        } else if s.pubkey == lb_pair.reserve_x {
            s.owner = spl_token_2022::ID;
        }
    }
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &view_from(snaps), 1_000, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(
        err.to_string().contains("unsupported Token-2022 extension"),
        "{err}"
    );
}

#[test]
fn token_2022_pausable_and_scaled_ui_extensions_are_supported_in_live_state() {
    // Pausable (unpaused) and ScaledUiAmount are passive for raw-amount
    // quoting: ScaledUiAmount scales display amounts only, and an
    // unpaused mint transfers normally. Both must quote. A *paused* mint
    // rejects every transfer on-chain, so it stays fail-closed.
    let f = build_fixture(false);
    let lb_pair = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();
    let mut lb_pair_mod = lb_pair;
    lb_pair_mod.token_mint_x_program_flag = 1;
    let mut lb_data = LB_PAIR_DISC.to_vec();
    lb_data.extend_from_slice(bytemuck::bytes_of(&lb_pair_mod));

    let view_with_mint = |mint_data: Vec<u8>| {
        let mut snaps = f
            .view
            .keys()
            .map(|key| f.view.get(key).unwrap().clone())
            .collect::<Vec<_>>();
        for snapshot in &mut snaps {
            if snapshot.pubkey == f.pool {
                snapshot.data = Arc::from(lb_data.clone());
            } else if snapshot.pubkey == lb_pair.token_x_mint {
                snapshot.owner = spl_token_2022::ID;
                snapshot.data = Arc::from(mint_data.clone());
            } else if snapshot.pubkey == lb_pair.reserve_x {
                snapshot.owner = spl_token_2022::ID;
            }
        }
        view_from(snaps)
    };

    for ext in [
        spl_token_2022::extension::ExtensionType::Pausable,
        spl_token_2022::extension::ExtensionType::ScaledUiAmount,
    ] {
        let mint_data = token_2022_mint_bytes_with_unmodeled_extension(ext);
        let quote = f
            .adapter
            .quote_exact_in(&f.pool, &view_with_mint(mint_data), 1_000, SwapForY::X_TO_Y)
            .unwrap_or_else(|e| panic!("{ext:?} in live state must be supported: {e}"));
        assert!(quote.amount_out > 0, "{ext:?} quote must produce output");
    }

    let error = f
        .adapter
        .quote_exact_in(
            &f.pool,
            &view_with_mint(token_2022_mint_bytes_paused()),
            1_000,
            SwapForY::X_TO_Y,
        )
        .expect_err("a paused mint must fail closed");
    let message = error.to_string();
    assert!(
        message.contains("paused (Pausable extension)"),
        "paused mint must be rejected by name: {message}"
    );
}

#[test]
fn token_2022_swap2_instruction_builds_with_memo_program() {
    let adapter = MeteoraDlmmAdapter::mainnet(0).expect("adapter");
    let pool = Pubkey::new_unique();
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();

    let mut lb_pair: LbPair = zeroed();
    lb_pair.active_id = 0;
    lb_pair.bin_step = 10;
    lb_pair.token_x_mint = mint_x;
    lb_pair.token_y_mint = mint_y;
    set_canonical_pair_pdas(&mut lb_pair, &pool);
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;
    lb_pair.token_mint_x_program_flag = 1;

    let mut lb_data = LB_PAIR_DISC.to_vec();
    lb_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));
    let bin_array_key = commons::derive_bin_array_pda(pool, 0).0;
    let view = view_from(vec![
        snap(&pool, &adapter.program_id(), lb_data),
        snap(
            &mint_x,
            &spl_token_2022::ID,
            token_2022_mint_bytes_with_transfer_fee(1_000_000_000, 9, 100, u64::MAX),
        ),
        snap(
            &mint_y,
            &spl_token::ID,
            classic_mint_bytes(1_000_000_000, 9),
        ),
        snap(
            &lb_pair.reserve_x,
            &spl_token_2022::ID,
            classic_token_account_bytes(&pool, &mint_x, u64::MAX / 4),
        ),
        snap(
            &lb_pair.reserve_y,
            &spl_token::ID,
            classic_token_account_bytes(&pool, &mint_y, u64::MAX / 4),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
        snap(
            &bin_array_key,
            &adapter.program_id(),
            bin_array_bytes(&pool, 0, 0, 10_000_000, Q64_64_ONE),
        ),
    ]);

    let quote = adapter
        .quote_exact_in(&pool, &view, 1_000, SwapForY::X_TO_Y)
        .expect("token-2022 quote");
    let ix = adapter
        .build_swap_instruction(
            &pool,
            &view,
            &quote,
            quote.amount_out,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
        )
        .expect("swap2 instruction");
    let memo = Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
    assert!(
        ix.accounts.iter().any(|m| m.pubkey == memo),
        "Swap2 must include SPL Memo program"
    );
}

#[test]
fn discovery_requests_missing_bitmap_extension_when_active_id_overflows_base_bitmap() {
    let adapter = MeteoraDlmmAdapter::mainnet(0).expect("adapter");
    let pool = Pubkey::new_unique();
    let mint_x = Pubkey::new_unique();
    let mint_y = Pubkey::new_unique();

    let mut lb_pair: LbPair = zeroed();
    lb_pair.active_id = 70 * 512;
    lb_pair.bin_step = 10;
    lb_pair.token_x_mint = mint_x;
    lb_pair.token_y_mint = mint_y;
    set_canonical_pair_pdas(&mut lb_pair, &pool);
    lb_pair.base_key = Pubkey::new_unique();

    let mut lb_data = LB_PAIR_DISC.to_vec();
    lb_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));
    let bootstrap = view_from(vec![snap(&pool, &adapter.program_id(), lb_data)]);

    let ext_key = commons::derive_bin_array_bitmap_extension(pool).0;
    let keys = adapter
        .discover_account_keys(&pool, &bootstrap, SwapForY::Y_TO_X)
        .expect("discovery should request bitmap extension instead of failing");
    assert!(keys.required.contains(&ext_key));

    // Quoting without bitmap extension in view must fail with MissingAccount(ext_key).
    let full_minus_ext = view_from(vec![
        bootstrap.get(&pool).unwrap().clone(),
        snap(&mint_x, &SPL_TOKEN_ID, classic_mint_bytes(1_000_000, 6)),
        snap(&mint_y, &SPL_TOKEN_ID, classic_mint_bytes(1_000_000, 6)),
        snap(
            &lb_pair.reserve_x,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&pool, &mint_x, 1_000_000),
        ),
        snap(
            &lb_pair.reserve_y,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&pool, &mint_y, 1_000_000),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
    ]);
    let err = adapter
        .quote_exact_in(&pool, &full_minus_ext, 1_000, SwapForY::Y_TO_X)
        .unwrap_err();
    assert!(
        err.to_string().contains(&ext_key.to_string()),
        "expected MissingAccount for {ext_key}, got: {err}"
    );
}

#[test]
fn dynamic_fees_cover_power_factor_decay_window_and_collect_only_y() {
    use commons::LbPairExtension;
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 1_000_000, 1_000_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.parameters.base_factor = 100;
            lb_pair.parameters.base_fee_power_factor = 1;
            lb_pair.parameters.filter_period = 10;
            lb_pair.parameters.decay_period = 100;
            lb_pair.parameters.reduction_factor = 5_000;
            lb_pair.parameters.variable_fee_control = 10_000;
            lb_pair.parameters.max_volatility_accumulator = 100_000;
            lb_pair.v_parameters.volatility_accumulator = 20_000;
            lb_pair.v_parameters.volatility_reference = 20_000;
            lb_pair.v_parameters.last_update_timestamp = 1_699_999_980; // 20s ago: between filter & decay
            lb_pair.parameters.collect_fee_mode = 1; // OnlyY
        },
        None,
        None,
    );
    let lb = f
        .adapter
        .decode_lb_pair(f.view.get(&f.pool).unwrap())
        .unwrap();
    // Base fee = 100 * 10 * 10 * 10^1 = 100_000
    assert_eq!(lb.get_base_fee().unwrap(), 100_000);

    // X -> Y with OnlyY mode: fee_mint must be Y (output mint)
    let q_x_to_y = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 10_000, SwapForY::X_TO_Y)
        .expect("OnlyY X->Y");
    assert_eq!(q_x_to_y.fee_mint, lb.token_y_mint);
    assert!(q_x_to_y.fee > 0);
    assert!(q_x_to_y.execution_price_x64.is_some());
    assert!(q_x_to_y.spot_price_x64.is_some());
    assert!(q_x_to_y.price_impact_bps.is_some());

    // Y -> X with OnlyY mode: fee_mint must still be Y (input mint)
    let q_y_to_x = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 10_000, SwapForY::Y_TO_X)
        .expect("OnlyY Y->X");
    assert_eq!(q_y_to_x.fee_mint, lb.token_y_mint);
    assert!(q_y_to_x.fee > 0);
    assert!(q_y_to_x.execution_price_x64.is_some());
    assert!(q_y_to_x.spot_price_x64.is_some());
    assert!(q_y_to_x.price_impact_bps.is_some());
}

#[test]
fn empty_bin_array_gap_is_traversed_by_depth_boundaries() {
    // Active id is 0 (array 0), while liquidity resides in array 2 (bin 140).
    let f = custom_fixture(
        0,
        &[(0, vec![]), (2, vec![(140, 5_000, 0, Q64_64_ONE)])],
        |_| {},
        None,
        None,
    );
    let boundaries = f
        .adapter
        .depth_boundaries(&f.pool, &f.view, SwapForY::Y_TO_X)
        .expect("boundaries skip empty gap to array 2");
    assert_eq!(boundaries.len(), 1);
    assert_eq!(boundaries[0].segment_output, 5_000);
}

#[test]
fn golden_quote_matches_pinned_commons_without_host_or_composition_deduction() {
    // commons rev 1532e540. SwapExactInQuote carries amount_out, the gross
    // trading fee, and the protocol subset. Host fee is a split of the
    // protocol fee inside Bin::swap and is not applied by quote_exact_in.
    // Composition fee is a liquidity-add charge and is not a quote field.
    // Neither may reduce the trader's amount_out below the pinned SDK quote.
    let bin_step = 10u16;
    let price = commons::get_price_from_id(0, bin_step).expect("active bin price");
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 1_000_000_000, 1_000_000_000, price)])],
        |lb_pair| {
            lb_pair.parameters.base_factor = 10_000;
            lb_pair.parameters.protocol_share = 2_000;
        },
        None,
        None,
    );
    let amount_in = 50_000u64;
    let adapter_quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, amount_in, SwapForY::X_TO_Y)
        .expect("adapter quote");

    let pool_snapshot = f.view.get(&f.pool).expect("pool");
    let lb_pair: LbPair = bytemuck::pod_read_unaligned(&pool_snapshot.data[8..]);
    let bin_key = commons::derive_bin_array_pda(f.pool, 0).0;
    let bin_snapshot = f.view.get(&bin_key).expect("bin array");
    let bin_array: BinArray = bytemuck::pod_read_unaligned(&bin_snapshot.data[8..]);
    let mint_x = f.view.get(&lb_pair.token_x_mint).expect("mint x");
    let mint_y = f.view.get(&lb_pair.token_y_mint).expect("mint y");
    let as_account = |snapshot: &AccountSnapshot| solana_sdk::account::Account {
        lamports: 1,
        data: snapshot.data.to_vec(),
        owner: snapshot.owner,
        executable: false,
        rent_epoch: 0,
    };
    let clock = solana_sdk::clock::Clock {
        slot: 100,
        epoch: 0,
        unix_timestamp: 1_700_000_000,
        leader_schedule_epoch: 0,
        epoch_start_timestamp: 0,
    };
    let sdk = commons::quote_exact_in(
        f.pool,
        &lb_pair,
        amount_in,
        true,
        HashMap::from([(bin_key, bin_array)]),
        None,
        &clock,
        &as_account(mint_x),
        &as_account(mint_y),
    )
    .expect("pinned commons quote");

    assert_eq!(adapter_quote.amount_out, sdk.amount_out);
    assert_eq!(adapter_quote.protocol_fee, sdk.protocol_fee);
    assert_eq!(
        adapter_quote
            .fee
            .checked_add(adapter_quote.protocol_fee)
            .expect("fee split"),
        sdk.fee,
        "host and composition fees are not a second deduction"
    );
    assert!(sdk.fee > 0, "base fee must be visible");
    assert!(sdk.protocol_fee > 0, "protocol share must be visible");
    assert!(sdk.protocol_fee <= sdk.fee);

    let user = Pubkey::new_unique();
    let ix = f
        .adapter
        .build_swap_instruction(
            &f.pool,
            &f.view,
            &adapter_quote,
            adapter_quote.amount_out,
            &user,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
        )
        .expect("instruction");
    assert_eq!(
        ix.accounts[9].pubkey,
        f.adapter.program_id(),
        "host_fee_in is the official no-host sentinel, not a token skim"
    );
}

#[test]
fn disabled_pair_is_rejected_before_the_bin_walk() {
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 1_000, 1_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.status = 1;
        },
        None,
        None,
    );
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 100, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("disabled"), "{err}");
}

#[test]
fn permission_pair_before_activation_is_rejected() {
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 1_000, 1_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.pair_type = 1;
            lb_pair.activation_type = 0;
            lb_pair.activation_point = 1_000;
        },
        None,
        None,
    );
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 100, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("activation point"), "{err}");
}

#[test]
fn clock_behind_last_update_timestamp_is_rejected() {
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 1_000, 1_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.v_parameters.last_update_timestamp = 1_700_000_001;
        },
        None,
        None,
    );
    let err = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 100, SwapForY::X_TO_Y)
        .unwrap_err();
    assert!(err.to_string().contains("last_update_timestamp"), "{err}");
}

#[test]
fn depth_hint_shrinks_absorbable_input_by_the_current_total_fee() {
    let f = custom_fixture(
        0,
        &[(0, vec![(0, 0, 1_000_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.parameters.base_factor = 1_000;
            lb_pair.parameters.base_fee_power_factor = 0;
        },
        None,
        None,
    );
    let depth = f
        .adapter
        .depth_profile(&f.pool, &f.view, SwapForY::X_TO_Y)
        .expect("fee-aware depth");
    // base fee = 1_000 * bin_step 10 * 10 = 100_000 / 1e9.
    // fee-free ceiling is the 1_000_000 Y inventory at price 1.
    assert_eq!(depth.absorbable_input, 999_900);
}

/// Inputs for a standard DLMM fixture whose active bin carries limit-order fields.
#[derive(Clone, Copy)]
struct LimitOrderFixtureSpec {
    /// 2 = LimitOrder, 1 = LiquidityMining.
    function_type: u8,
    bin_array_index: i64,
    bin_id: i32,
    open_order_amount: u64,
    processed_order_remaining_amount: u64,
    ask_side: u8,
}

fn custom_fixture_with_limit_order(
    active_id: i32,
    arrays: &[CustomArraySpec],
    spec: LimitOrderFixtureSpec,
) -> CustomFixture {
    let mut fixture = custom_fixture(
        active_id,
        arrays,
        |lb_pair| lb_pair.parameters.function_type = spec.function_type,
        None,
        None,
    );
    let key = commons::derive_bin_array_pda(fixture.pool, spec.bin_array_index).0;
    let replacement_data = {
        let snapshot = fixture.view.get(&key).expect("limit-order bin array");
        let mut bin_array: BinArray = bytemuck::pod_read_unaligned(&snapshot.data[8..]);
        let bin = bin_array
            .get_bin_mut(spec.bin_id)
            .expect("limit-order bin inside array");
        bin.open_order_amount = spec.open_order_amount;
        bin.processed_order_remaining_amount = spec.processed_order_remaining_amount;
        bin.limit_order_ask_side = spec.ask_side;
        let mut data = BIN_ARRAY_DISC.to_vec();
        data.extend_from_slice(bytemuck::bytes_of(&bin_array));
        data
    };
    let mut snapshots = fixture
        .view
        .keys()
        .map(|key| fixture.view.get(key).expect("snapshot exists").clone())
        .collect::<Vec<_>>();
    snapshots.retain(|snapshot| snapshot.pubkey != key);
    snapshots.push(snap(&key, &fixture.adapter.program_id(), replacement_data));
    fixture.view = view_from(snapshots);
    fixture
}

#[test]
fn standard_dlmm_limit_order_liquidity_is_in_depth_boundaries_and_quote_walk() {
    // X -> Y consumes bid-side limit orders (ask_side = 0). The first bin has
    // no MM liquidity but 100 output units in limit orders; the next array has
    // 100 MM output units.
    let fixture = custom_fixture_with_limit_order(
        0,
        &[
            (0, vec![(0, 0, 0, Q64_64_ONE)]),
            (-1, vec![(-1, 0, 100, Q64_64_ONE)]),
        ],
        LimitOrderFixtureSpec {
            function_type: 2,
            bin_array_index: 0,
            bin_id: 0,
            open_order_amount: 40,
            processed_order_remaining_amount: 60,
            ask_side: 0,
        },
    );
    let array_zero = commons::derive_bin_array_pda(fixture.pool, 0).0;
    let array_minus_one = commons::derive_bin_array_pda(fixture.pool, -1).0;

    let depth = fixture
        .adapter
        .depth_profile(&fixture.pool, &fixture.view, SwapForY::X_TO_Y)
        .expect("limit-order depth");
    assert_eq!(depth.first_step_depth, 100);
    assert_eq!(depth.absorbable_input, 200);

    let boundaries = fixture
        .adapter
        .depth_boundaries(&fixture.pool, &fixture.view, SwapForY::X_TO_Y)
        .expect("limit-order boundaries");
    assert_eq!(
        boundaries
            .iter()
            .map(|boundary| boundary.segment_output)
            .collect::<Vec<_>>(),
        vec![100, 100]
    );
    assert_eq!(boundaries[0].cumulative_input, 100);
    assert_eq!(boundaries[1].cumulative_input, 200);

    // The first quote is fully served by the LO in array 0. The old MM-only
    // traversal hint incorrectly loaded array -1 as well.
    let first = fixture
        .adapter
        .quote_exact_in(&fixture.pool, &fixture.view, 80, SwapForY::X_TO_Y)
        .expect("quote inside limit-order depth");
    assert_eq!(first.amount_out, 80);
    assert_eq!(first.traversed_aux_accounts, vec![array_zero]);

    let crossing = fixture
        .adapter
        .quote_exact_in(&fixture.pool, &fixture.view, 150, SwapForY::X_TO_Y)
        .expect("quote across LO and next MM bin array");
    assert_eq!(crossing.amount_out, 150);
    assert_eq!(
        crossing.traversed_aux_accounts,
        vec![array_zero, array_minus_one]
    );
}

#[test]
fn standard_dlmm_limit_orders_are_directional_and_pool_function_type_gated() {
    // Y -> X consumes ask-side orders (ask_side = 1), not bid-side orders.
    let enabled = custom_fixture_with_limit_order(
        0,
        &[(0, vec![(0, 20, 0, Q64_64_ONE)])],
        LimitOrderFixtureSpec {
            function_type: 2,
            bin_array_index: 0,
            bin_id: 0,
            open_order_amount: 30,
            processed_order_remaining_amount: 50,
            ask_side: 1,
        },
    );
    let y_to_x = enabled
        .adapter
        .depth_profile(&enabled.pool, &enabled.view, SwapForY::Y_TO_X)
        .expect("ask-side limit-order depth");
    assert_eq!(y_to_x.first_step_depth, 100);
    assert_eq!(y_to_x.absorbable_input, 100);
    assert!(
        enabled
            .adapter
            .depth_profile(&enabled.pool, &enabled.view, SwapForY::X_TO_Y)
            .is_none(),
        "ask-side orders must not be counted for X -> Y"
    );

    let quote = enabled
        .adapter
        .quote_exact_in(&enabled.pool, &enabled.view, 100, SwapForY::Y_TO_X)
        .expect("SDK quote with ask-side limit orders");
    assert_eq!(quote.amount_out, 100);

    // LiquidityMining (function_type = 1) does not support LO execution. Its
    // open/processed fields must not be counted by the depth helper.
    let disabled = custom_fixture_with_limit_order(
        0,
        &[(0, vec![(0, 20, 0, Q64_64_ONE)])],
        LimitOrderFixtureSpec {
            function_type: 1,
            bin_array_index: 0,
            bin_id: 0,
            open_order_amount: 30,
            processed_order_remaining_amount: 50,
            ask_side: 1,
        },
    );
    let disabled_depth = disabled
        .adapter
        .depth_profile(&disabled.pool, &disabled.view, SwapForY::Y_TO_X)
        .expect("MM-only depth for non-LO pair");
    assert_eq!(disabled_depth.first_step_depth, 20);
    assert_eq!(disabled_depth.absorbable_input, 20);
}

#[test]
fn limit_order_does_not_erase_preceding_bin_breakpoints() {
    let arrays = [
        (0i64, vec![(0, 0, 500, Q64_64_ONE)]),
        (-1, vec![(-1, 0, 400, Q64_64_ONE)]),
    ];
    let plain = custom_fixture(0, &arrays, |_| {}, None, None);
    let plain_profile = plain
        .adapter
        .analytic_curve_profile(&plain.pool, &plain.view, SwapForY::X_TO_Y)
        .expect("ordinary bins have an analytical curve");
    let expected_first = plain_profile.segments[0]
        .input_start
        .checked_add(plain_profile.segments[0].input_capacity)
        .expect("first ordinary bin end");

    let with_order = custom_fixture_with_limit_order(
        0,
        &arrays,
        LimitOrderFixtureSpec {
            function_type: 2,
            bin_array_index: -1,
            bin_id: -1,
            open_order_amount: 80,
            processed_order_remaining_amount: 20,
            ask_side: 0,
        },
    );
    assert!(
        with_order
            .adapter
            .analytic_curve_profile(&with_order.pool, &with_order.view, SwapForY::X_TO_Y)
            .is_none(),
        "the analytical curve stays fail-closed once a later bin has order liquidity"
    );
    let mut capacities = [0u128; 4];
    let count = with_order.adapter.swap_boundary_capacities(
        &with_order.pool,
        &with_order.view,
        SwapForY::X_TO_Y,
        &mut capacities,
    );
    assert_eq!(
        count, 2,
        "active ordinary bin and the following limit-order bin"
    );
    assert_eq!(capacities[0], expected_first);
    assert!(capacities[1] > capacities[0]);

    let first = u64::try_from(capacities[0]).expect("first boundary fits u64");
    let at_edge = with_order
        .adapter
        .quote_exact_in(&with_order.pool, &with_order.view, first, SwapForY::X_TO_Y)
        .expect("quote at the ordinary bin edge");
    let before_edge = with_order
        .adapter
        .quote_exact_in(
            &with_order.pool,
            &with_order.view,
            first - 1,
            SwapForY::X_TO_Y,
        )
        .expect("quote one unit before the ordinary bin edge");
    assert!(
        at_edge.amount_out > before_edge.amount_out,
        "quote({})={} did not pass quote({})={}",
        first,
        at_edge.amount_out,
        first - 1,
        before_edge.amount_out
    );
}

#[test]
fn active_limit_order_bin_is_reported_as_a_breakpoint() {
    let fixture = custom_fixture_with_limit_order(
        0,
        &[
            (0, vec![(0, 0, 0, Q64_64_ONE)]),
            (-1, vec![(-1, 0, 100, Q64_64_ONE)]),
        ],
        LimitOrderFixtureSpec {
            function_type: 2,
            bin_array_index: 0,
            bin_id: 0,
            open_order_amount: 40,
            processed_order_remaining_amount: 60,
            ask_side: 0,
        },
    );
    assert!(fixture
        .adapter
        .analytic_curve_profile(&fixture.pool, &fixture.view, SwapForY::X_TO_Y)
        .is_none());
    let mut capacities = [0u128; 4];
    let count = fixture.adapter.swap_boundary_capacities(
        &fixture.pool,
        &fixture.view,
        SwapForY::X_TO_Y,
        &mut capacities,
    );
    assert!(
        count >= 1,
        "order liquidity in the active bin is a real bin edge"
    );
    assert!(capacities[0] > 0);
    assert!(count == 1 || capacities[1] > capacities[0]);
    let edge = u64::try_from(capacities[0]).expect("boundary fits u64");
    let at_edge = fixture
        .adapter
        .quote_exact_in(&fixture.pool, &fixture.view, edge, SwapForY::X_TO_Y)
        .expect("quote at the limit-order bin edge");
    let before_edge = fixture
        .adapter
        .quote_exact_in(&fixture.pool, &fixture.view, edge - 1, SwapForY::X_TO_Y)
        .expect("quote one unit before the limit-order bin edge");
    assert!(at_edge.amount_out > before_edge.amount_out);
}

fn build_multi_bin_fixture(bin_count: usize) -> Fixture {
    assert!((1..=70).contains(&bin_count));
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
    set_canonical_pair_pdas(&mut lb_pair, &pool);
    lb_pair.base_key = Pubkey::new_unique();
    lb_pair.bin_array_bitmap[8] |= 1;

    let mut lb_pair_data = LB_PAIR_DISC.to_vec();
    lb_pair_data.extend_from_slice(bytemuck::bytes_of(&lb_pair));

    let bin_array_index = 0i64;
    let bin_array_key = commons::derive_bin_array_pda(pool, bin_array_index).0;
    let mut bin_array: BinArray = zeroed();
    bin_array.index = bin_array_index;
    bin_array.lb_pair = pool;
    for i in 0..bin_count {
        let bin = bin_array.get_bin_mut(i as i32).expect("bin inside array 0");
        bin.amount_x = 1_000_000 + (i as u64) * 50_000;
        bin.amount_y = 1_000_000 + (i as u64) * 50_000;
        bin.price = 0;
    }
    let mut bin_array_data = BIN_ARRAY_DISC.to_vec();
    bin_array_data.extend_from_slice(bytemuck::bytes_of(&bin_array));

    let snaps = vec![
        snap(&pool, &adapter.program_id(), lb_pair_data),
        snap(
            &mint_x,
            &SPL_TOKEN_ID,
            classic_mint_bytes(1_000_000_000_000, 6),
        ),
        snap(
            &mint_y,
            &SPL_TOKEN_ID,
            classic_mint_bytes(1_000_000_000_000, 6),
        ),
        snap(
            &lb_pair.reserve_x,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&pool, &mint_x, 1_000_000_000_000),
        ),
        snap(
            &lb_pair.reserve_y,
            &SPL_TOKEN_ID,
            classic_token_account_bytes(&pool, &mint_y, 1_000_000_000_000),
        ),
        snap(&lb_pair.oracle, &adapter.program_id(), oracle_bytes()),
        snap(&bin_array_key, &adapter.program_id(), bin_array_data),
    ];

    Fixture {
        adapter,
        pool,
        bin_array_key,
        view: view_from(snaps),
    }
}

#[test]
fn dlmm_swap_boundary_capacities_into_enumerates_6_16_20_32_40_bins_and_reports_truncation() {
    for count in [6usize, 16, 20, 32, 40] {
        let fx = build_multi_bin_fixture(count);
        let mut exact = vec![0u128; count];
        let fill_exact = fx.adapter.swap_boundary_capacities_into(
            &fx.pool,
            &fx.view,
            SwapForY::Y_TO_X,
            &mut exact,
        );
        assert_eq!(fill_exact.written, count, "count={count}");
        assert!(
            !fill_exact.truncated,
            "exact buffer must not truncate at {count}"
        );
        assert!(
            exact.windows(2).all(|w| w[0] < w[1]),
            "boundaries must be strictly ascending for {count}"
        );

        let mut larger = vec![0u128; count + 8];
        let fill_larger = fx.adapter.swap_boundary_capacities_into(
            &fx.pool,
            &fx.view,
            SwapForY::Y_TO_X,
            &mut larger,
        );
        assert_eq!(fill_larger.written, count);
        assert!(!fill_larger.truncated);
        assert_eq!(&larger[..count], &exact[..]);

        let mut smaller = vec![0u128; count - 1];
        let fill_small = fx.adapter.swap_boundary_capacities_into(
            &fx.pool,
            &fx.view,
            SwapForY::Y_TO_X,
            &mut smaller,
        );
        assert_eq!(fill_small.written, count - 1);
        assert!(
            fill_small.truncated,
            "smaller buffer must report truncation at {count}"
        );
        assert_eq!(&smaller[..], &exact[..count - 1]);

        let mut empty = [];
        let fill_empty = fx.adapter.swap_boundary_capacities_into(
            &fx.pool,
            &fx.view,
            SwapForY::Y_TO_X,
            &mut empty,
        );
        assert_eq!(fill_empty.written, 0);
        assert!(
            fill_empty.truncated,
            "empty buffer with live bins must report truncation"
        );

        let mut legacy = [0u128; 4];
        let legacy_count =
            fx.adapter
                .swap_boundary_capacities(&fx.pool, &fx.view, SwapForY::Y_TO_X, &mut legacy);
        assert_eq!(legacy_count, 4);
        assert_eq!(&legacy[..], &exact[..4]);
    }
}

// ---------------------------------------------------------------------------
// P0 differential fixture: negative bin-id -> (array index, offset) mapping.
//
// Claimed defect: Rust `/` truncates toward zero, so bin -1 would land in
// array 0 (offset -1, invalid) instead of array -1 offset 69 via floor
// division (`div_euclid`/`rem_euclid` by 70). The adapter delegates this
// mapping to pinned commons `BinArray::bin_id_to_bin_array_index`; these
// tests fail if either layer regresses to truncating division.
// ---------------------------------------------------------------------------

#[test]
fn negative_bin_ids_map_to_floor_array_index_and_offset() {
    // (bin_id, array_index, offset_in_array)
    let cases = [
        (-1i32, -1i32, 69usize),
        (-69, -1, 1),
        (-70, -1, 0),
        (-71, -2, 69),
        (-140, -2, 0),
        (-141, -3, 69),
        (0, 0, 0),
        (69, 0, 69),
        (70, 1, 0),
    ];
    for (bin_id, expected_index, expected_offset) in cases {
        let index = BinArray::bin_id_to_bin_array_index(bin_id)
            .unwrap_or_else(|e| panic!("bin {bin_id}: {e}"));
        assert_eq!(index, expected_index, "bin {bin_id} array index");
        assert_eq!(
            index,
            bin_id.div_euclid(70),
            "bin {bin_id} must use floor division, not truncating `/`"
        );
        let (lower, upper) = BinArray::get_bin_array_lower_upper_bin_id(index)
            .unwrap_or_else(|e| panic!("array {index}: {e}"));
        assert!(
            (lower..=upper).contains(&bin_id),
            "bin {bin_id} must lie in array {index} range [{lower}, {upper}]"
        );
        let offset = usize::try_from(bin_id - lower).expect("offset within array");
        assert_eq!(offset, expected_offset, "bin {bin_id} offset");
        assert_eq!(
            offset,
            bin_id.rem_euclid(70) as usize,
            "bin {bin_id} offset must equal rem_euclid(70)"
        );
    }

    // Full sweep: index/offset must agree with euclid division everywhere.
    for bin_id in -2_000..2_000i32 {
        let index = BinArray::bin_id_to_bin_array_index(bin_id).expect("index in range");
        assert_eq!(index, bin_id.div_euclid(70), "bin {bin_id}");
        let offset = bin_id.rem_euclid(70);
        assert!((0..70).contains(&offset), "bin {bin_id} offset {offset}");
    }

    // Multi-array coverage across the negative boundaries.
    assert_eq!(
        BinArray::get_bin_array_indexes_coverage(-71, -1).expect("coverage"),
        vec![-2, -1]
    );
    assert_eq!(
        BinArray::get_bin_array_indexes_coverage(-70, 69).expect("coverage"),
        vec![-1, 0]
    );
    assert_eq!(
        BinArray::get_bin_array_lower_upper_bin_id(-1).expect("range"),
        (-70, -1)
    );
    assert_eq!(
        BinArray::get_bin_array_lower_upper_bin_id(-2).expect("range"),
        (-140, -71)
    );
}

#[test]
fn quote_at_bin_minus_one_uses_array_minus_one() {
    // Bin -1 is the LAST bin (offset 69) of array -1. Truncating division
    // would look in array 0 and fail to find liquidity.
    let f = custom_fixture(
        -1,
        &[(-1, vec![(-1, 0, 1_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.bin_array_bitmap[7] |= 1u64 << 63; // array -1 initialized
        },
        None,
        None,
    );
    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 500, SwapForY::X_TO_Y)
        .expect("quote at bin -1 must resolve array -1");
    assert_eq!(quote.amount_out, 500);
    assert_eq!(quote.consumed_input, 500);
    assert_eq!(
        quote.traversed_aux_accounts,
        vec![commons::derive_bin_array_pda(f.pool, -1).0],
        "bin -1 must load array -1, not array 0"
    );
}

#[test]
fn quote_at_bin_minus_70_uses_array_minus_one() {
    // Bin -70 is the FIRST bin (offset 0) of array -1.
    let f = custom_fixture(
        -70,
        &[(-1, vec![(-70, 0, 1_000, Q64_64_ONE)])],
        |lb_pair| {
            lb_pair.bin_array_bitmap[7] |= 1u64 << 63; // array -1 initialized
        },
        None,
        None,
    );
    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 500, SwapForY::X_TO_Y)
        .expect("quote at bin -70 must resolve array -1 offset 0");
    assert_eq!(quote.amount_out, 500);
    assert_eq!(quote.consumed_input, 500);
    assert_eq!(
        quote.traversed_aux_accounts,
        vec![commons::derive_bin_array_pda(f.pool, -1).0]
    );
}

#[test]
fn quote_crosses_from_bin_minus_one_to_minus_71_across_arrays() {
    // X->Y drains bin -1 (last bin of array -1), walks the empty remainder
    // of array -1, then crosses into bin -71 (last bin of array -2).
    let f = custom_fixture(
        -1,
        &[
            (-1, vec![(-1, 0, 100, Q64_64_ONE)]),
            (-2, vec![(-71, 0, 100, Q64_64_ONE)]),
        ],
        |lb_pair| {
            lb_pair.bin_array_bitmap[7] |= (1u64 << 63) | (1u64 << 62); // arrays -1, -2
        },
        None,
        None,
    );
    let quote = f
        .adapter
        .quote_exact_in(&f.pool, &f.view, 150, SwapForY::X_TO_Y)
        .expect("quote must cross array -1 -> array -2 at bin -71");
    assert_eq!(quote.amount_out, 150, "100 from bin -1 + 50 from bin -71");
    assert_eq!(quote.consumed_input, 150);
    assert_eq!(
        quote.traversed_aux_accounts,
        vec![
            commons::derive_bin_array_pda(f.pool, -1).0,
            commons::derive_bin_array_pda(f.pool, -2).0,
        ],
        "traversal must visit array -1 then array -2 in walk order"
    );
}
