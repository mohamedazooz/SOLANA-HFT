//! Historical mainnet bytes from Meteora `dlmm-sdk` @ `1532e54` (see manifest.json).

use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::DexAdapter;
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, UnixTimestampNs,
    WriteVersion,
};
use commons::dlmm::accounts::{BinArray, LbPair};
use commons::pod_read_unaligned_skip_disc;
use commons::quote::quote_exact_in;
use solana_pubkey::Pubkey;
use solana_sdk::account::Account;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

const FIXTURE_DIR: &str = "tests/fixtures/sdk_mainnet/EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig";
const DLMM_PROGRAM: Pubkey = commons::dlmm::ID;
const SPL_TOKEN: Pubkey = spl_token::ID;

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_DIR)
}

fn read_bin(name: &str) -> Vec<u8> {
    fs::read(fixture_root().join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
}

fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>) -> AccountSnapshot {
    AccountSnapshot {
        pubkey,
        owner,
        data: Arc::from(data),
        slot: Slot(100),
        write_version: WriteVersion(1),
        provider: ProviderId::new("sdk-historical-vector"),
        received_at_ns: UnixTimestampNs(0),
    }
}

fn wrapped_sol_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[44] = 9;
    data[45] = 1;
    data
}

fn account_from_snapshot(snapshot: &AccountSnapshot) -> Account {
    Account {
        lamports: 1,
        data: snapshot.data.to_vec(),
        owner: snapshot.owner,
        executable: false,
        rent_epoch: 0,
    }
}

#[test]
fn sdk_historical_mainnet_bytes_commons_quotes_adapter_rejects_clock_behind_pair() {
    let lb_pair_pk = Pubkey::from_str("EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig").unwrap();
    let bin_array_1 = Pubkey::from_str("5Sm2ecMeqohRkNpFJPWSqHL1BkA7AEW4ck8TmdF1gD4t").unwrap();
    let bin_array_2 = Pubkey::from_str("E6gur9Jw8675DCR7GpJVhoSrkruRgt8EdEVqLAc5RLUt").unwrap();
    let bin_array_3 = Pubkey::from_str("DTMpP9nUdBvJurud1QDKCD1vNpEe8i43ZmZ84NaMBacK").unwrap();
    let token_x_mint = Pubkey::from_str("Df6yfrKC8kZE3KNkrHERKzAetSxbrWeniQfyJY4Jpump").unwrap();
    let token_y_mint = spl_token::native_mint::ID;

    let lb_pair_data = read_bin("lb_pair.bin");
    let lb_pair: LbPair =
        pod_read_unaligned_skip_disc(&lb_pair_data).expect("decode LbPair from SDK fixture");

    let bin1: BinArray =
        pod_read_unaligned_skip_disc(&read_bin("bin_array_1.bin")).expect("bin_array_1");
    let bin2: BinArray =
        pod_read_unaligned_skip_disc(&read_bin("bin_array_2.bin")).expect("bin_array_2");
    let bin3_data = read_bin("bin_array_3.bin");
    let bin3: BinArray = pod_read_unaligned_skip_disc(&bin3_data).expect("bin_array_3");

    let mut snaps = vec![
        snap(lb_pair_pk, DLMM_PROGRAM, lb_pair_data),
        snap(bin_array_1, DLMM_PROGRAM, read_bin("bin_array_1.bin")),
        snap(bin_array_2, DLMM_PROGRAM, read_bin("bin_array_2.bin")),
        snap(bin_array_3, DLMM_PROGRAM, bin3_data),
        snap(token_x_mint, SPL_TOKEN, read_bin("token_x_mint.bin")),
        snap(token_y_mint, SPL_TOKEN, wrapped_sol_mint_bytes()),
    ];

    let oracle = Pubkey::from_str("Fnkg415DEx72GSPooKUWTbPS9wzKucQe4qnvFrrvcZK2").unwrap();
    let reserve_x = Pubkey::from_str("BmW4cCRpJwwL8maFB1AoAuEQf96t64Eq5gUvXikZardM").unwrap();
    let reserve_y = Pubkey::from_str("FDZDrPtCjmSHeq14goCxp5pCJSRekSXY3XSgGz5Rvass").unwrap();
    snaps.push(snap(oracle, DLMM_PROGRAM, read_bin("oracle.bin")));
    snaps.push(snap(reserve_x, SPL_TOKEN, read_bin("reserve_x.bin")));
    snaps.push(snap(reserve_y, SPL_TOKEN, read_bin("reserve_y.bin")));

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(100),
            epoch: 0,
            unix_timestamp: 1_700_000_000,
        },
        snaps
            .iter()
            .map(|s| (s.pubkey, s.clone()))
            .collect::<HashMap<_, _>>(),
    );

    let amount_in = 100_000u64;
    let swap_for_y = false;

    let mint_x_snap = view.get(&token_x_mint).expect("mint x");
    let mint_y_snap = view.get(&token_y_mint).expect("mint y");
    let clock = solana_sdk::clock::Clock {
        slot: 100,
        epoch: 0,
        unix_timestamp: 1_700_000_000,
        leader_schedule_epoch: 0,
        epoch_start_timestamp: 0,
    };

    let bin_arrays = HashMap::from([
        (bin_array_1, bin1),
        (bin_array_2, bin2),
        (bin_array_3, bin3),
    ]);
    let sdk = quote_exact_in(
        lb_pair_pk,
        &lb_pair,
        amount_in,
        swap_for_y,
        bin_arrays,
        None,
        &clock,
        &account_from_snapshot(mint_x_snap),
        &account_from_snapshot(mint_y_snap),
    )
    .expect("commons quote on SDK historical bytes");

    let adapter = MeteoraDlmmAdapter::mainnet_with_bin_array_cap(8, 4).expect("adapter");
    let err = adapter
        .quote_exact_in(&lb_pair_pk, &view, amount_in, SwapForY::Y_TO_X)
        .expect_err("fixture clock is behind the captured pair");
    assert!(
        err.to_string().contains("behind last_update_timestamp"),
        "{err}"
    );
    assert!(sdk.amount_out > 0, "non-zero output for 100k y->x");
    assert!(sdk.fee > 0, "fee visible on historical pool");
}
