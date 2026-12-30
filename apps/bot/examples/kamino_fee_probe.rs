//! Read-only Kamino KLend flash-loan fee probe (Phase 3, Phase E).
//!
//! Enumerates KLend `Reserve` accounts on mainnet-beta via
//! `getProgramAccounts` (data-size filtered), decodes each with the real
//! `arb-kamino-klend` adapter, and prints per-reserve: raw on-chain
//! `flash_loan_fee_sf`, the environment floor, whether the floor raised
//! the modelled rate, and the adapter minimum. Read-only: fetches
//! accounts only; never signs or submits. RPC URLs are never printed
//! (host label only, query stripped).

use arb_kamino_klend::KaminoKlendAdapter;
use arb_types::{now_unix_ns, AccountSnapshot, ProviderId, Slot, WriteVersion};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::RpcFilterType;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

const KLEND_PROGRAM_ID: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";
const SF_ONE: u64 = 1u64 << 60;

fn load_dotenv(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if std::env::var_os(key).is_none() {
                std::env::set_var(key, value.trim().trim_matches('"'));
            }
        }
    }
    Ok(())
}

fn host_label(url: &str) -> String {
    url.split('/')
        .nth(2)
        .unwrap_or("configured")
        .split(['?', ':'])
        .next()
        .unwrap_or("configured")
        .to_string()
}

fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| std::env::var(key).ok())
        .filter(|v| !v.trim().is_empty())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("kamino fee probe failed: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    load_dotenv(".env")?;
    let rpc_url = env_first(&["RPC_HTTP_URL", "HELIUS_RPC_URL", "SOLANA_RPC_URL"])
        .ok_or("missing RPC_HTTP_URL")?;
    let host = host_label(&rpc_url);
    let floor_env = env_first(&["MIN_FLASH_LOAN_FEE_SF"])
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let rpc = RpcClient::new_with_timeout_and_commitment(
        rpc_url,
        Duration::from_secs(30),
        CommitmentConfig::confirmed(),
    );
    let context_slot = rpc.get_slot()?;
    let timestamp = chrono_now_unix();
    println!(
        "kamino_fee_probe host={host} context_slot={context_slot} observed_unix={timestamp} env_floor_sf={floor_env}"
    );

    let program = Pubkey::from_str(KLEND_PROGRAM_ID)?;
    // Preferred path: explicit reserve list (e.g. from the Kamino public
    // API via KAMINO_PROBE_RESERVES=addr,addr,...) decoded from
    // getMultipleAccounts — bounded and provider-friendly.
    if let Ok(list) = std::env::var("KAMINO_PROBE_RESERVES") {
        let keys: Vec<Pubkey> = list
            .split(',')
            .filter_map(|s| Pubkey::from_str(s.trim()).ok())
            .collect();
        if !keys.is_empty() {
            println!(
                "kamino_fee_probe mode=list reserves_requested={}",
                keys.len()
            );
            let mut rows: Vec<String> = Vec::new();
            for chunk in keys.chunks(99) {
                let accounts = rpc.get_multiple_accounts_with_config(
                    chunk,
                    RpcAccountInfoConfig {
                        encoding: Some(UiAccountEncoding::Base64),
                        commitment: Some(CommitmentConfig::confirmed()),
                        data_slice: None,
                        min_context_slot: None,
                    },
                )?;
                for (pubkey, account) in chunk.iter().zip(accounts.value) {
                    let Some(account) = account else {
                        rows.push(format!(
                            "reserve={pubkey} mint=unknown slot={context_slot} raw_flash_loan_fee_sf=MISSING_ACCOUNT env_floor_sf={floor_env} effective_sf=MISSING floor_applied=false over_100pct=false disabled_sentinel=false available_raw=0"
                        ));
                        continue;
                    };
                    let snap = AccountSnapshot {
                        pubkey: *pubkey,
                        owner: account.owner,
                        data: Arc::from(account.data.as_slice()),
                        slot: Slot(context_slot),
                        write_version: WriteVersion(0),
                        provider: ProviderId::new("kamino-fee-probe"),
                        received_at_ns: now_unix_ns(),
                    };
                    let adapter =
                        KaminoKlendAdapter::mainnet(0).with_minimum_flash_loan_fee_sf(floor_env)?;
                    match adapter.decode_reserve(&snap) {
                        Ok(reserve) => {
                            let raw = reserve.config.fees.flash_loan_fee_sf;
                            let effective = raw.max(floor_env);
                            rows.push(format!(
                                "reserve={pubkey} mint={} slot={context_slot} raw_flash_loan_fee_sf={raw} env_floor_sf={floor_env} effective_sf={effective} floor_applied={} over_100pct={} disabled_sentinel={} available_raw={}",
                                reserve.liquidity.mint_pubkey,
                                floor_env > raw,
                                raw > SF_ONE,
                                raw == u64::MAX,
                                reserve.available_liquidity()
                            ));
                        }
                        Err(err) => {
                            rows.push(format!(
                                "reserve={pubkey} mint=unknown slot={context_slot} raw_flash_loan_fee_sf=DECODE_FAILED env_floor_sf={floor_env} effective_sf=DECODE_FAILED floor_applied=false over_100pct=false disabled_sentinel=false available_raw=0 err={err}"
                            ));
                        }
                    }
                }
            }
            rows.sort();
            for row in &rows {
                println!("{row}");
            }
            println!("kamino_fee_probe reserves_decoded={}", rows.len());
            return Ok(());
        }
    }
    // klend-interface Reserve is 8616 bytes; account data may carry an
    // 8-byte discriminator prefix. Try both sizes, keep decodable rows.
    let mut rows: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for data_size in [8624u64, 8616] {
        let config = RpcProgramAccountsConfig {
            filters: Some(vec![RpcFilterType::DataSize(data_size)]),
            account_config: RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64),
                commitment: Some(CommitmentConfig::confirmed()),
                data_slice: None,
                min_context_slot: None,
            },
            with_context: Some(false),
            sort_results: Some(false),
        };
        let accounts = match rpc.get_program_accounts_with_config(&program, config) {
            Ok(accounts) => accounts,
            Err(err) => {
                println!("size_filter_failed data_size={data_size} err={err}");
                continue;
            }
        };
        for (pubkey, account) in accounts {
            if !seen.insert(pubkey) {
                continue;
            }
            let snap = AccountSnapshot {
                pubkey,
                owner: account.owner,
                data: Arc::from(account.data.as_slice()),
                slot: Slot(context_slot),
                write_version: WriteVersion(0),
                provider: ProviderId::new("kamino-fee-probe"),
                received_at_ns: now_unix_ns(),
            };
            let adapter =
                KaminoKlendAdapter::mainnet(0).with_minimum_flash_loan_fee_sf(floor_env)?;
            match adapter.decode_reserve(&snap) {
                Ok(reserve) => {
                    let raw = reserve.config.fees.flash_loan_fee_sf;
                    let effective = raw.max(floor_env);
                    let floor_applied = floor_env > raw;
                    let mint = reserve.liquidity.mint_pubkey;
                    let available = reserve.available_liquidity();
                    rows.push(format!(
                        "reserve={pubkey} mint={mint} slot={context_slot} raw_flash_loan_fee_sf={raw} env_floor_sf={floor_env} effective_sf={effective} floor_applied={floor_applied} over_100pct={} disabled_sentinel={} available_raw={available}",
                        raw > SF_ONE,
                        raw == u64::MAX
                    ));
                }
                Err(_) => {
                    // Non-Reserve sized account under the program; skip.
                }
            }
        }
        if !rows.is_empty() {
            break;
        }
    }
    rows.sort();
    for row in &rows {
        println!("{row}");
    }
    println!("kamino_fee_probe reserves_decoded={}", rows.len());
    Ok(())
}

fn chrono_now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
