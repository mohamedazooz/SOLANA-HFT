//! Same-slot bundle: `tests/fixtures/same_slot_etad/` (see `CANONICAL_VECTOR.txt`).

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

const DLMM_PROGRAM: Pubkey = commons::dlmm::ID;
const SPL_TOKEN: Pubkey = spl_token::ID;
const LB_PAIR: &str = "EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig";

fn bundle_dir() -> PathBuf {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let name = fs::read_to_string(fixtures.join("CANONICAL_VECTOR.txt"))
        .expect("CANONICAL_VECTOR.txt")
        .trim()
        .to_string();
    fixtures.join(name)
}

fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>, slot: u64) -> AccountSnapshot {
    AccountSnapshot {
        pubkey,
        owner,
        data: Arc::from(data),
        slot: Slot(slot),
        write_version: WriteVersion(1),
        provider: ProviderId::new("same-slot-vector"),
        received_at_ns: UnixTimestampNs(0),
    }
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

fn wrapped_sol_mint_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 82];
    data[44] = 9;
    data[45] = 1;
    data
}

#[test]
fn live_same_slot_bundle_commons_quote_is_recorded_adapter_rejects_clock_behind_pair() {
    let dir = bundle_dir();
    let raw = fs::read_to_string(dir.join("manifest.json")).expect("manifest");
    let manifest: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert!(
        manifest["same_slot_bundle"].as_bool().unwrap_or(false),
        "bundle must be same_slot_bundle"
    );

    let slot = manifest["slot"].as_u64().unwrap_or(100);
    let block_time = manifest["block_time_unix"]
        .as_i64()
        .unwrap_or(1_700_000_000);
    let amount_in = manifest["quote_case"]["amount_in"]
        .as_u64()
        .unwrap_or(100_000);

    let lb_pair_pk = Pubkey::from_str(LB_PAIR).unwrap();
    let lb_pair_data = fs::read(dir.join("lb_pair.bin")).expect("lb_pair");
    let lb_pair: LbPair = pod_read_unaligned_skip_disc(&lb_pair_data).expect("LbPair");

    let mut snaps = vec![snap(lb_pair_pk, DLMM_PROGRAM, lb_pair_data, slot)];
    let mut bin_arrays = HashMap::new();

    let oracle = Pubkey::from_str(manifest["accounts"]["oracle"].as_str().unwrap()).unwrap();
    snaps.push(snap(
        oracle,
        DLMM_PROGRAM,
        fs::read(dir.join("oracle.bin")).expect("oracle"),
        slot,
    ));

    let bin_files = manifest["bin_files"].as_object().expect("bin_files");
    for pk_str in manifest["accounts"]["bin_arrays"]
        .as_array()
        .expect("bin_arrays")
    {
        let pk_s = pk_str.as_str().unwrap();
        let pk = Pubkey::from_str(pk_s).unwrap();
        let file = bin_files[pk_s].as_str().unwrap();
        let data = fs::read(dir.join(file)).expect(file);
        let decoded: BinArray = pod_read_unaligned_skip_disc(&data).expect("BinArray");
        bin_arrays.insert(pk, decoded);
        snaps.push(snap(pk, DLMM_PROGRAM, data, slot));
    }

    let token_x = Pubkey::from_str(manifest["accounts"]["token_x_mint"].as_str().unwrap()).unwrap();
    let token_y = Pubkey::from_str(manifest["accounts"]["token_y_mint"].as_str().unwrap()).unwrap();
    snaps.push(snap(
        token_x,
        SPL_TOKEN,
        fs::read(dir.join("token_x_mint.bin")).expect("mint x"),
        slot,
    ));
    snaps.push(snap(token_y, SPL_TOKEN, wrapped_sol_mint_bytes(), slot));

    let reserve_x = Pubkey::from_str(manifest["accounts"]["reserve_x"].as_str().unwrap()).unwrap();
    let reserve_y = Pubkey::from_str(manifest["accounts"]["reserve_y"].as_str().unwrap()).unwrap();
    snaps.push(snap(
        reserve_x,
        SPL_TOKEN,
        fs::read(dir.join("reserve_x.bin")).expect("reserve x"),
        slot,
    ));
    snaps.push(snap(
        reserve_y,
        SPL_TOKEN,
        fs::read(dir.join("reserve_y.bin")).expect("reserve y"),
        slot,
    ));

    let view = SnapshotView::new(
        ClockContext {
            slot: Slot(slot),
            epoch: 0,
            unix_timestamp: block_time,
        },
        snaps
            .into_iter()
            .map(|s| (s.pubkey, s))
            .collect::<HashMap<_, _>>(),
    );

    let mint_x_snap = view.get(&token_x).unwrap();
    let mint_y_snap = view.get(&token_y).unwrap();
    let clock = solana_sdk::clock::Clock {
        slot,
        epoch: 0,
        unix_timestamp: block_time,
        leader_schedule_epoch: 0,
        epoch_start_timestamp: 0,
    };

    let sdk = quote_exact_in(
        lb_pair_pk,
        &lb_pair,
        amount_in,
        false,
        bin_arrays,
        None,
        &clock,
        &account_from_snapshot(mint_x_snap),
        &account_from_snapshot(mint_y_snap),
    )
    .expect("commons quote");

    let golden = &manifest["quote_case"]["commons_quote_exact_in"];
    assert_eq!(sdk.amount_out, golden["amount_out"].as_u64().unwrap());
    assert_eq!(sdk.fee, golden["fee"].as_u64().unwrap());
    assert_eq!(sdk.protocol_fee, golden["protocol_fee"].as_u64().unwrap());

    // This fixture's block time is 1_700_000_000 and the captured pair's
    // last_update_timestamp is later. `commons` still quotes: a negative
    // elapsed only skips `update_references`. The adapter rejects that clock.
    let adapter = MeteoraDlmmAdapter::mainnet_with_bin_array_cap(8, 8).expect("adapter");
    let err = adapter
        .quote_exact_in(&lb_pair_pk, &view, amount_in, SwapForY::Y_TO_X)
        .expect_err("stale fixture clock");
    assert!(
        err.to_string().contains("behind last_update_timestamp"),
        "{err}"
    );
}
