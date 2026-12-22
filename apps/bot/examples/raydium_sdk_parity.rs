//! Live Devnet differential harness: Raydium CLMM Rust adapter vs SDK V2.
use arb_protocol_interface::DexAdapter;
use arb_raydium::RaydiumClmmAdapter;
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY,
    WriteVersion,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Map, Value};
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::{commitment_config::CommitmentConfig, sysvar::clock::ID as CLOCK_SYSVAR_ID};
use std::{collections::HashMap, error::Error, fs, str::FromStr, sync::Arc, time::Duration};

const DEVNET_PROGRAM: &str = "DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH";
const MAINNET_PROGRAM: &str = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";
const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const DEVNET_POOLS: [&str; 2] = [
    "5TWCQFnBzRm4qkSScLqBP3VhoZ6TdzFAKBpmsbaqgSjB",
    "2FykG8wneJaep7cx3vurqWTKYp7mUXtHiAQfqcu3xRfq",
];

fn digest32(data: &[u8]) -> String {
    solana_sdk::hash::hash(data)
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read_i64(data: &[u8], offset: usize) -> Result<i64, Box<dyn Error>> {
    Ok(i64::from_le_bytes(
        data.get(offset..offset + 8)
            .ok_or("short Clock data")?
            .try_into()?,
    ))
}

fn fetch_shared_view(
    path: &str,
    keys: &[Pubkey],
    network: &str,
    expected_program_id: &Pubkey,
) -> Result<SnapshotView, Box<dyn Error>> {
    let root: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
    let pool_key = keys
        .iter()
        .find(|key| {
            root.get("pools")
                .and_then(Value::as_array)
                .is_some_and(|pools| pools.iter().any(|pool| pool["poolId"] == key.to_string()))
        })
        .ok_or("shared snapshot does not contain requested pool")?;
    let pool = root["pools"]
        .as_array()
        .and_then(|pools| {
            pools
                .iter()
                .find(|pool| pool["poolId"] == pool_key.to_string())
        })
        .ok_or("shared snapshot pool entry missing")?;
    let expected_cluster = if network == "mainnet-beta" {
        "mainnet"
    } else {
        network
    };
    let snapshot_cluster = root["cluster"]
        .as_str()
        .ok_or("shared snapshot cluster missing")?;
    if snapshot_cluster != expected_cluster {
        return Err(format!(
            "shared snapshot cluster {snapshot_cluster} does not match selected cluster {expected_cluster}"
        )
        .into());
    }
    let snapshot_program_text = pool["programId"]
        .as_str()
        .ok_or("shared snapshot programId missing")?;
    let snapshot_program = Pubkey::from_str(snapshot_program_text)?;
    if snapshot_program != *expected_program_id {
        return Err(format!(
            "shared snapshot program {snapshot_program} does not match selected CLMM program {expected_program_id}"
        )
        .into());
    }
    let snapshot = &pool["sharedSnapshot"];
    if snapshot["format"] != "solana-hft-raydium-snapshot-v1" {
        return Err("unsupported shared snapshot format".into());
    }
    let slot = Slot(snapshot["slot"].as_u64().ok_or("snapshot slot missing")?);
    let epoch = snapshot["epoch"].as_u64().ok_or("snapshot epoch missing")?;
    let unix_timestamp = snapshot["blockTimestamp"]
        .as_i64()
        .ok_or("snapshot timestamp missing")?;
    let received = now_unix_ns();
    let mut entries = HashMap::new();
    for account in snapshot["accounts"]
        .as_array()
        .ok_or("snapshot accounts missing")?
    {
        let pubkey = Pubkey::from_str(
            account["pubkey"]
                .as_str()
                .ok_or("snapshot pubkey missing")?,
        )?;
        let owner = Pubkey::from_str(account["owner"].as_str().ok_or("snapshot owner missing")?)?;
        let encoded = account["dataBase64"]
            .as_str()
            .ok_or("snapshot account data missing")?;
        let data = BASE64.decode(encoded)?;
        entries.insert(
            pubkey,
            AccountSnapshot {
                pubkey,
                owner,
                data: Arc::from(data),
                slot,
                write_version: WriteVersion(0),
                provider: ProviderId::new("shared-raydium-snapshot"),
                received_at_ns: received,
            },
        );
    }
    // keys includes both required and optional PDAs. Missing optional accounts
    // are valid at snapshot construction; discovery and exact quote decide whether
    // an account is actually required.
    let view = SnapshotView::new(
        ClockContext {
            slot,
            epoch,
            unix_timestamp,
        },
        entries,
    );
    view.coherent(0)?;
    Ok(view)
}

fn fetch_view(
    rpc: &RpcClient,
    keys: &[Pubkey],
    network: &str,
    program_id: &Pubkey,
) -> Result<SnapshotView, Box<dyn Error>> {
    if let Ok(path) = std::env::var("RAYDIUM_SHARED_SNAPSHOT") {
        return fetch_shared_view(&path, keys, network, program_id);
    }
    let mut unique = keys.to_vec();
    unique.push(CLOCK_SYSVAR_ID);
    unique.sort();
    unique.dedup();

    // A route may span multiple RPC batches. Reject slot drift instead of
    // comparing quotes built from a mixed-time account set.
    let mut context_slot = None;
    let received = now_unix_ns();
    let mut entries = HashMap::new();
    let mut clock_data = None;
    for batch in unique.chunks(100) {
        let response =
            rpc.get_multiple_accounts_with_commitment(batch, CommitmentConfig::confirmed())?;
        let batch_slot = response.context.slot;
        if context_slot.is_some_and(|slot| slot != batch_slot) {
            return Err(format!(
                "account snapshot crossed slots: expected {:?}, received {}",
                context_slot, batch_slot
            )
            .into());
        }
        context_slot = Some(batch_slot);
        for (key, account) in batch.iter().zip(response.value) {
            let Some(account) = account else { continue };
            if *key == CLOCK_SYSVAR_ID {
                clock_data = Some(account.data.clone());
            }
            entries.insert(
                *key,
                AccountSnapshot {
                    pubkey: *key,
                    owner: account.owner,
                    data: Arc::from(account.data.as_slice()),
                    slot: Slot(batch_slot),
                    write_version: WriteVersion(0),
                    provider: ProviderId::new("devnet-sdk-parity"),
                    received_at_ns: received,
                },
            );
        }
    }
    let slot = Slot(context_slot.ok_or("empty account snapshot")?);
    let data = clock_data.ok_or("Clock sysvar missing")?;
    let clock = ClockContext {
        slot,
        epoch: u64::try_from(read_i64(&data, 16)?)?,
        unix_timestamp: read_i64(&data, 32)?,
    };
    let view = SnapshotView::new(clock, entries);
    view.coherent(0)?;
    Ok(view)
}

fn ensure_stable_snapshot(
    first: &SnapshotView,
    current: &SnapshotView,
    keys: &[Pubkey],
) -> Result<(), Box<dyn Error>> {
    for key in keys {
        // Clock is intentionally time-varying between RPC reads. The final
        // coherent view supplies the clock used for quotes; comparing its
        // account bytes across discovery rounds rejects normal slot ticks.
        if *key == CLOCK_SYSVAR_ID {
            continue;
        }
        if let (Some(before), Some(after)) = (first.get(key), current.get(key)) {
            if before.data_digest() != after.data_digest() {
                return Err(format!(
                    "account {key} changed during snapshot discovery; retry parity run"
                )
                .into());
            }
        }
    }
    Ok(())
}
fn run() -> Result<Value, Box<dyn Error>> {
    let url = std::env::var("RAYDIUM_RPC_HTTP_URL")
        .or_else(|_| std::env::var("DEVNET_RPC_HTTP_URL"))
        .unwrap_or_else(|_| "https://api.devnet.solana.com".into());
    let network = std::env::var("RAYDIUM_NETWORK")
        .unwrap_or_else(|_| {
            if url.contains("devnet") {
                "devnet".into()
            } else {
                "mainnet".into()
            }
        })
        .trim()
        .to_ascii_lowercase();
    let rpc = RpcClient::new_with_timeout_and_commitment(
        url,
        Duration::from_secs(30),
        CommitmentConfig::confirmed(),
    );
    let genesis_hash = rpc.get_genesis_hash()?.to_string();
    let expected_genesis = match network.as_str() {
        "devnet" => DEVNET_GENESIS,
        "mainnet" | "mainnet-beta" => MAINNET_GENESIS,
        _ => return Err("RAYDIUM_NETWORK must be devnet or mainnet".into()),
    };
    if genesis_hash != expected_genesis {
        return Err(format!(
            "RAYDIUM_NETWORK={network} does not match RPC genesis hash {genesis_hash}"
        )
        .into());
    }
    let program_id = match network.as_str() {
        "devnet" => Pubkey::from_str(DEVNET_PROGRAM)?,
        "mainnet" | "mainnet-beta" => Pubkey::from_str(MAINNET_PROGRAM)?,
        _ => return Err("RAYDIUM_NETWORK must be devnet or mainnet".into()),
    };
    let adapter = RaydiumClmmAdapter::new(program_id, 8, 0)?;
    let mut pools = Vec::new();

    let pool_texts: Vec<String> = match std::env::var("RAYDIUM_PARITY_POOL_IDS") {
        Ok(value) => value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(_) if network == "devnet" => {
            DEVNET_POOLS.iter().map(|item| (*item).to_owned()).collect()
        }
        Err(_) => {
            return Err(
                "RAYDIUM_PARITY_POOL_IDS is required for mainnet; refusing to use Devnet pool IDs"
                    .into(),
            );
        }
    };
    for pool_text in pool_texts {
        let pool = Pubkey::from_str(&pool_text)?;
        let (extension_key, _) = Pubkey::find_program_address(
            &[b"pool_tick_array_bitmap_extension", pool.as_ref()],
            &program_id,
        );
        let bootstrap = fetch_view(&rpc, &[pool], &network, &program_id)?;
        let pair = adapter.pool_mints(&pool, &bootstrap)?;
        let directions = [SwapForY::X_TO_Y, SwapForY::Y_TO_X];
        let mut keys = vec![pool, pair.x, pair.y];

        for direction in directions {
            let found = adapter.discover_account_keys(&pool, &bootstrap, direction)?;
            keys.extend(found.required);
            // Optional dependencies are not required snapshot entries. The shared
            // snapshot may legitimately omit an absent bitmap extension, unused
            // TickArrays, or optional support accounts. They remain available in
            // the view when present; a quote still fails closed if it actually
            // needs an omitted account.
            if std::env::var_os("RAYDIUM_SHARED_SNAPSHOT").is_none() {
                keys.extend(found.optional);
            }
        }
        keys.sort();
        keys.dedup();

        let first = fetch_view(&rpc, &keys, &network, &program_id)?;
        for direction in directions {
            let found = adapter.discover_account_keys(&pool, &first, direction)?;
            keys.extend(found.required);
            // Optional dependencies are not required snapshot entries. The shared
            // snapshot may legitimately omit an absent bitmap extension, unused
            // TickArrays, or optional support accounts. They remain available in
            // the view when present; a quote still fails closed if it actually
            // needs an omitted account.
            if std::env::var_os("RAYDIUM_SHARED_SNAPSHOT").is_none() {
                keys.extend(found.optional);
            }
        }
        keys.push(CLOCK_SYSVAR_ID);
        keys.sort();
        keys.dedup();

        let view = fetch_view(&rpc, &keys, &network, &program_id)?;
        ensure_stable_snapshot(&first, &view, &keys)?;
        for direction in directions {
            let found = adapter.discover_account_keys(&pool, &view, direction)?;
            for key in found.required {
                if view.get(&key).is_none() {
                    return Err(format!(
                        "pool {pool} final coherent snapshot is missing required account {key}"
                    )
                    .into());
                }
            }
        }

        let pool_snapshot = view.get(&pool).ok_or("pool missing from final view")?;
        let pool_state = adapter.decode_pool(pool_snapshot)?;
        let decimals_x = *view
            .get(&pair.x)
            .ok_or("mint X missing")?
            .data
            .get(44)
            .ok_or("mint X layout short")?;
        let decimals_y = *view
            .get(&pair.y)
            .ok_or("mint Y missing")?
            .data
            .get(44)
            .ok_or("mint Y layout short")?;
        let mut account_digests = Map::new();
        for key in &keys {
            if let Some(account) = view.get(key) {
                account_digests.insert(key.to_string(), json!(digest32(account.data.as_ref())));
            }
        }

        let mut quotes = Vec::new();
        for (direction, decimals) in [
            (SwapForY::X_TO_Y, decimals_x),
            (SwapForY::Y_TO_X, decimals_y),
        ] {
            let base = 10u64
                .checked_pow(u32::from(decimals))
                .ok_or("decimal overflow")?;
            for amount in [base / 1_000, base / 100, base / 10, base]
                .into_iter()
                .filter(|n| *n > 0)
            {
                let direction_name = if direction == SwapForY::X_TO_Y {
                    "A_TO_B"
                } else {
                    "B_TO_A"
                };
                match adapter.quote_exact_in(&pool, &view, amount, direction) {
                    Ok(q) => {
                        // TickArray accounts are the remaining-account list.
                        // The bitmap extension is a distinct fixed account in
                        // swap_v2 and must not be mixed into that ordered list.
                        let remaining_accounts: Vec<String> = q
                            .traversed_aux_accounts
                            .iter()
                            .map(ToString::to_string)
                            .collect();
                        let extension_account = q
                            .required_accounts
                            .contains(&extension_key)
                            .then(|| extension_key.to_string());
                        let tick_array_sequence = q
                            .traversed_aux_accounts
                            .iter()
                            .map(|key| {
                                let snapshot =
                                    view.get(key).ok_or("traversed TickArray missing")?;
                                let tick_array = adapter.decode_tick_array(snapshot)?;
                                Ok(json!({
                                    "address": key.to_string(),
                                    "startTickIndex": tick_array.start_tick_index,
                                }))
                            })
                            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
                        quotes.push(json!({
                            "direction": direction_name,
                            "amountInRaw": amount.to_string(),
                            "amountOutRaw": q.amount_out.to_string(),
                            "lpFeeRaw": q.fee.to_string(),
                            "protocolFeeRaw": q.protocol_fee.to_string(),
                            "feeRaw": q.fee.saturating_add(q.protocol_fee).to_string(),
                            "inputTransferFeeRaw": q.input_transfer_fee.to_string(),
                            "outputTransferFeeRaw": q.output_transfer_fee.to_string(),
                            "executionPriceQ64": q.execution_price_x64.map(|v| v.to_string()),
                            "priceImpactBps": q.price_impact_bps,
                            "nextInitializedTick": q.next_initialized_tick,
                            "requiredAccounts": q.required_accounts.len(),
                            "extensionAccount": extension_account,
                            "remainingAccounts": remaining_accounts,
                            "tickArraySequence": tick_array_sequence
                        }));
                    }
                    Err(error) => quotes.push(json!({
                        "direction": direction_name,
                        "amountInRaw": amount.to_string(),
                        "error": error.to_string()
                    })),
                }
            }
        }

        pools.push(json!({
            "poolId": pool.to_string(),
            "slot": view.clock.slot.0,
            "unixTimestamp": view.clock.unix_timestamp,
            "epoch": view.clock.epoch,
            "poolDataDigest": digest32(pool_snapshot.data.as_ref()),
            "accountDigests": account_digests,
            "mintA": { "address": pair.x.to_string(), "decimals": decimals_x },
            "mintB": { "address": pair.y.to_string(), "decimals": decimals_y },
            "tickSpacing": pool_state.tick_spacing,
            "tickCurrent": pool_state.tick_current,
            "sqrtPriceX64": pool_state.sqrt_price_x64.to_string(),
            "quotes": quotes
        }));
    }

    Ok(json!({ "cluster": "devnet", "engine": "SOLANA-HFT RaydiumClmmAdapter", "pools": pools }))
}

fn main() {
    if let Err(err) = emit() {
        eprintln!("raydium SDK parity harness failed: {err:#}");
        std::process::exit(1);
    }
}

fn emit() -> Result<(), Box<dyn Error>> {
    let output = run()?;
    let serialized = serde_json::to_string_pretty(&output)?;
    if let Ok(path) = std::env::var("RAYDIUM_SNAPSHOT_OUT") {
        std::fs::write(&path, &serialized)?;
    }
    println!("{serialized}");
    Ok(())
}

#[cfg(test)]
mod snapshot_stability_tests {
    use super::*;

    fn snapshot(pool: Pubkey, pool_data: &[u8], clock_data: &[u8], slot: u64) -> SnapshotView {
        let account = |pubkey: Pubkey, data: &[u8]| AccountSnapshot {
            pubkey,
            owner: Pubkey::default(),
            data: Arc::from(data.to_vec()),
            slot: Slot(slot),
            write_version: WriteVersion(0),
            provider: ProviderId::new("snapshot-stability-test"),
            received_at_ns: now_unix_ns(),
        };
        SnapshotView::new(
            ClockContext {
                slot: Slot(slot),
                epoch: 1,
                unix_timestamp: i64::try_from(slot).unwrap_or(i64::MAX),
            },
            HashMap::from([
                (pool, account(pool, pool_data)),
                (CLOCK_SYSVAR_ID, account(CLOCK_SYSVAR_ID, clock_data)),
            ]),
        )
    }

    #[test]
    fn ignores_expected_clock_account_changes_between_discovery_reads() {
        let pool = Pubkey::new_unique();
        let first = snapshot(pool, &[1, 2, 3], &[10], 100);
        let current = snapshot(pool, &[1, 2, 3], &[11], 101);

        assert!(ensure_stable_snapshot(&first, &current, &[pool, CLOCK_SYSVAR_ID]).is_ok());
    }

    #[test]
    fn rejects_pool_account_changes_between_discovery_reads() {
        let pool = Pubkey::new_unique();
        let first = snapshot(pool, &[1, 2, 3], &[10], 100);
        let current = snapshot(pool, &[1, 2, 4], &[11], 101);

        assert!(ensure_stable_snapshot(&first, &current, &[pool, CLOCK_SYSVAR_ID]).is_err());
    }
}
