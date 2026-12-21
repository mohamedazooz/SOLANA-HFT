//! Devnet-only ATA create/close helper for the 2026-12-20 measurement.
//! Refuses any cluster whose genesis hash is not Devnet. Never prints secrets.

use arb_tx::create_associated_token_account_idempotent;
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::{
    commitment_config::CommitmentConfig,
    instruction::{AccountMeta, Instruction},
    signature::{Keypair, Signer},
    transaction::Transaction,
};
use std::{env, error::Error, str::FromStr, time::Duration};

const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
const EXPECTED_PAYER: &str = "2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n";
const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const TOKEN_2022_PROGRAM: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
const ATA_PROGRAM: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";

/// Mints observed on the bounded 2026-12-20 Devnet measurement walks.
/// Pre-existing WSOL and 96mm ATAs are listed so create is idempotent, but
/// close skips those two accounts.
const MEASUREMENT_MINTS: &[&str] = &[
    "2LJSmFjYW6DwzhX8NNaSYbRvatpXxmQEA5HSrYqbJQDa",
    "2iZf6nqh7UvxQg8qQWnm4abEemZWqcnuZBoTQunpovwk",
    "2jBTJYay6WD1YVLXVvmKS9kBqp4sjG3kP42H9gmcWgMn",
    "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU",
    "8wxYRiZt3mUC8deb2Mf5FEBs6UmzHGpp4KfEBpSr64qp",
    "96mmVbdMphYdqCf3z37uXih7zjHQRCAV6oxJxYiYqhzh",
    "So11111111111111111111111111111111111111112",
    "USDCoctVLVnvTXBEuP9s8hntucdJokbo17RwHuNXemT",
];

const PREEXISTING_MINTS: &[&str] = &[
    "96mmVbdMphYdqCf3z37uXih7zjHQRCAV6oxJxYiYqhzh",
    "So11111111111111111111111111111111111111112",
];

fn load_dotenv() -> Result<(), Box<dyn Error>> {
    let raw = match std::fs::read_to_string(".env") {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for line in raw.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || env::var_os(key).is_some() {
            continue;
        }
        env::set_var(key, raw_value.trim().trim_matches('"').trim_matches('\''));
    }
    Ok(())
}

fn close_account_ix(
    token_program: &Pubkey,
    account: &Pubkey,
    dest: &Pubkey,
    owner: &Pubkey,
) -> Instruction {
    Instruction {
        program_id: *token_program,
        accounts: vec![
            AccountMeta::new(*account, false),
            AccountMeta::new(*dest, false),
            AccountMeta::new_readonly(*owner, true),
        ],
        data: vec![9],
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    load_dotenv()?;
    let mode = env::args().nth(1).unwrap_or_else(|| "create".into());
    if mode != "create" && mode != "close" {
        return Err("usage: devnet_ata_setup [create|close]".into());
    }
    let cluster = env::var("SOLANA_CLUSTER").unwrap_or_default();
    if cluster != "devnet" {
        return Err(
            format!("refusing ATA setup: SOLANA_CLUSTER={cluster}, expected devnet").into(),
        );
    }
    let rpc_url = env::var("DEVNET_RPC_HTTP_URL")
        .map_err(|_| "DEVNET_RPC_HTTP_URL is required and was not printed")?;
    let rpc = RpcClient::new_with_timeout_and_commitment(
        rpc_url,
        Duration::from_secs(30),
        CommitmentConfig::confirmed(),
    );
    let genesis = rpc.get_genesis_hash()?.to_string();
    if genesis != DEVNET_GENESIS {
        return Err(format!("refusing ATA setup: genesis {genesis} is not Devnet").into());
    }

    let secret = env::var("SOLANA_PRIVATE_KEY")
        .or_else(|_| env::var("SIGNER_KEYPAIR_ENV").and_then(env::var))
        .map_err(|_| "signer secret is missing")?;
    let payer = Keypair::from_base58_string(&secret);
    drop(secret);
    if payer.pubkey().to_string() != EXPECTED_PAYER {
        return Err("signer public key does not match the measurement wallet".into());
    }

    let token_program = Pubkey::from_str(TOKEN_PROGRAM)?;
    let token_2022 = Pubkey::from_str(TOKEN_2022_PROGRAM)?;
    let ata_program = Pubkey::from_str(ATA_PROGRAM)?;
    let mut opened = Vec::new();

    for mint_raw in MEASUREMENT_MINTS {
        let mint = Pubkey::from_str(mint_raw)?;
        let mint_account = rpc.get_account(&mint)?;
        let mint_owner = mint_account.owner;
        if mint_owner != token_program && mint_owner != token_2022 {
            return Err(format!("mint {mint} has unsupported owner {mint_owner}").into());
        }
        let ata = Pubkey::find_program_address(
            &[payer.pubkey().as_ref(), mint_owner.as_ref(), mint.as_ref()],
            &ata_program,
        )
        .0;
        let existed = rpc.get_account(&ata).is_ok();
        if mode == "create" {
            if existed {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "ata_already_present",
                        "mint": mint_raw,
                        "ata": ata.to_string(),
                        "token_program": mint_owner.to_string(),
                        "transaction_submitted": false
                    })
                );
                continue;
            }
            let ix = create_associated_token_account_idempotent(
                &payer.pubkey(),
                &payer.pubkey(),
                &mint,
                &mint_owner,
            );
            let blockhash = rpc.get_latest_blockhash()?;
            let tx = Transaction::new_signed_with_payer(
                &[ix],
                Some(&payer.pubkey()),
                &[&payer],
                blockhash,
            );
            let sig = rpc.send_and_confirm_transaction(&tx)?;
            let after = rpc.get_account(&ata)?;
            println!(
                "{}",
                serde_json::json!({
                    "event": "ata_created",
                    "mint": mint_raw,
                    "ata": ata.to_string(),
                    "token_program": mint_owner.to_string(),
                    "signature": sig.to_string(),
                    "lamports": after.lamports,
                    "transaction_submitted": true
                })
            );
            opened.push(ata.to_string());
        } else {
            if PREEXISTING_MINTS.contains(mint_raw) {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "ata_close_skipped_preexisting",
                        "mint": mint_raw,
                        "ata": ata.to_string(),
                        "transaction_submitted": false
                    })
                );
                continue;
            }
            if !existed {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "ata_close_skipped_missing",
                        "mint": mint_raw,
                        "ata": ata.to_string(),
                        "transaction_submitted": false
                    })
                );
                continue;
            }
            let account = rpc.get_account(&ata)?;
            if account.data.len() < 64 {
                return Err(format!("ATA {ata} data is too short to read a token amount").into());
            }
            let amount = u64::from_le_bytes(account.data[64..72].try_into()?);
            if amount != 0 {
                return Err(format!(
                    "refusing to close ATA {ata} for mint {mint}: token amount is {amount}, not 0"
                )
                .into());
            }
            let ix = close_account_ix(&mint_owner, &ata, &payer.pubkey(), &payer.pubkey());
            let blockhash = rpc.get_latest_blockhash()?;
            let tx = Transaction::new_signed_with_payer(
                &[ix],
                Some(&payer.pubkey()),
                &[&payer],
                blockhash,
            );
            let sig = rpc.send_and_confirm_transaction(&tx)?;
            println!(
                "{}",
                serde_json::json!({
                    "event": "ata_closed",
                    "mint": mint_raw,
                    "ata": ata.to_string(),
                    "signature": sig.to_string(),
                    "transaction_submitted": true
                })
            );
        }
    }

    println!(
        "{}",
        serde_json::json!({
            "event": "devnet_ata_setup_done",
            "mode": mode,
            "opened": opened,
            "payer": payer.pubkey().to_string()
        })
    );
    Ok(())
}
