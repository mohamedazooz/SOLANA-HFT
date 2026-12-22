//! Build a quote-derived Raydium CLMM swap instruction and submit it to
//! simulateTransaction only. This example never sends the transaction.
//!
//! This harness still builds a **legacy** envelope so `simulateTransaction`
//! can measure CLMM swap CU. That is not the production path. Production
//! composition is Transaction v1 only: size cap 4096, no Address Lookup
//! Tables, resource limits and a total-lamports priority fee live in
//! `TransactionConfig`. ComputeBudget instructions are no-ops for v1
//! resource accounting. The 1_400_000 CU value below is a simulation ceiling,
//! not a measured protocol budget. Budget production transactions from
//! simulation. Legacy/v0 and base58 send remain capped at 1232 bytes.
use arb_protocol_interface::DexAdapter;
use arb_raydium::RaydiumClmmAdapter;
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, WriteVersion,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::Value;
use solana_client::{rpc_client::RpcClient, rpc_config::RpcSimulateTransactionConfig};
use solana_pubkey::Pubkey;
use solana_sdk::{
    commitment_config::CommitmentConfig,
    compute_budget::ComputeBudgetInstruction,
    signature::{Keypair, Signer},
    transaction::Transaction,
};
use std::{collections::HashMap, env, error::Error, fs, str::FromStr, sync::Arc, time::Duration};

const PROGRAM: &str = "DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH";
const DEFAULT_POOL: &str = "5TWCQFnBzRm4qkSScLqBP3VhoZ6TdzFAKBpmsbaqgSjB";
const ASSOCIATED_TOKEN_PROGRAM: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";

fn load_shared_snapshot(path: &str, pool_key: &Pubkey) -> Result<SnapshotView, Box<dyn Error>> {
    let root: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
    let pool = root["pools"]
        .as_array()
        .and_then(|pools| {
            pools
                .iter()
                .find(|entry| entry["poolId"] == pool_key.to_string())
        })
        .ok_or("pool missing from shared snapshot")?;
    let snapshot = &pool["sharedSnapshot"];
    if snapshot["format"] != "solana-hft-raydium-snapshot-v1" {
        return Err("unsupported shared snapshot format".into());
    }
    let slot = Slot(snapshot["slot"].as_u64().ok_or("snapshot slot missing")?);
    let epoch = snapshot["epoch"].as_u64().ok_or("snapshot epoch missing")?;
    let unix_timestamp = snapshot["blockTimestamp"]
        .as_i64()
        .ok_or("snapshot timestamp missing")?;
    let received = arb_types::now_unix_ns();
    let mut entries = HashMap::new();
    for account in snapshot["accounts"]
        .as_array()
        .ok_or("snapshot accounts missing")?
    {
        let pubkey = Pubkey::from_str(account["pubkey"].as_str().ok_or("pubkey missing")?)?;
        let owner = Pubkey::from_str(account["owner"].as_str().ok_or("owner missing")?)?;
        let data = BASE64.decode(account["dataBase64"].as_str().ok_or("data missing")?)?;
        entries.insert(
            pubkey,
            AccountSnapshot {
                pubkey,
                owner,
                data: Arc::from(data),
                slot,
                write_version: WriteVersion(0),
                provider: ProviderId::new("shared-devnet-snapshot"),
                received_at_ns: received,
            },
        );
    }
    if !entries.contains_key(pool_key) {
        return Err("pool account missing from shared snapshot".into());
    }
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

fn associated_token_address(
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Result<Pubkey, Box<dyn Error>> {
    let associated_program = Pubkey::from_str(ASSOCIATED_TOKEN_PROGRAM)?;
    let (address, _) = Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &associated_program,
    );
    Ok(address)
}

fn main() -> Result<(), Box<dyn Error>> {
    let http =
        env::var("DEVNET_RPC_HTTP_URL").unwrap_or_else(|_| "https://api.devnet.solana.com".into());
    let snapshot_path = env::var("RAYDIUM_SHARED_SNAPSHOT")?;
    let pool =
        Pubkey::from_str(&env::var("RAYDIUM_SIM_POOL").unwrap_or_else(|_| DEFAULT_POOL.into()))?;
    let amount_in = env::var("RAYDIUM_SIM_AMOUNT_RAW")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1_000);

    let rpc = RpcClient::new_with_timeout_and_commitment(
        http,
        Duration::from_secs(30),
        CommitmentConfig::confirmed(),
    );
    let program_id = Pubkey::from_str(PROGRAM)?;
    let adapter = RaydiumClmmAdapter::new(program_id, 8, 0)?;
    let view = load_shared_snapshot(&snapshot_path, &pool)?;
    let pair = adapter.pool_mints(&pool, &view)?;
    let quote = adapter.quote_exact_in(&pool, &view, amount_in, SwapForY::X_TO_Y)?;

    let user = Keypair::new();
    let input_token_program = view.require(&pair.x)?.owner;
    let output_token_program = view.require(&pair.y)?.owner;
    let user_token_in = associated_token_address(&user.pubkey(), &pair.x, &input_token_program)?;
    let user_token_out = associated_token_address(&user.pubkey(), &pair.y, &output_token_program)?;
    let min_amount_out = quote.amount_out.saturating_mul(9_900) / 10_000;

    let swap = adapter.build_swap_instruction(
        &pool,
        &view,
        &quote,
        min_amount_out,
        &user.pubkey(),
        &user_token_in,
        &user_token_out,
    )?;
    // Legacy-only simulation ceiling. Production v1 writes this limit into
    // TransactionConfig; ComputeBudget instructions do not account v1 resources.
    let compute_budget = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000);
    let blockhash = rpc.get_latest_blockhash()?;
    let mut transaction = Transaction::new_signed_with_payer(
        &[compute_budget, swap],
        Some(&user.pubkey()),
        &[&user],
        blockhash,
    );

    let config = RpcSimulateTransactionConfig {
        sig_verify: false,
        replace_recent_blockhash: true,
        commitment: Some(CommitmentConfig::confirmed()),
        ..RpcSimulateTransactionConfig::default()
    };
    let response = rpc.simulate_transaction_with_config(&transaction, config)?;
    let value = response.value;
    println!("SIMULATION_RPC_OK=true");
    println!("POOL={pool}");
    println!("SNAPSHOT_SLOT={}", view.clock.slot.0);
    println!("AMOUNT_IN={amount_in}");
    println!("EXPECTED_AMOUNT_OUT={}", quote.amount_out);
    println!("MIN_AMOUNT_OUT={min_amount_out}");
    println!("QUOTE_FEE={}", quote.fee.saturating_add(quote.protocol_fee));
    println!("QUOTE_NEXT_TICK={:?}", quote.next_initialized_tick);
    println!("SIMULATION_ERROR={:?}", value.err);
    println!("UNITS_CONSUMED={:?}", value.units_consumed);
    for line in value.logs.unwrap_or_default() {
        println!("PROGRAM_LOG={line}");
    }
    println!("SIMULATION_EXECUTED={}", value.err.is_none());
    // A missing/funded user ATA is an expected negative-control result here:
    // the harness deliberately does not airdrop funds or submit any transaction.
    let _ = &mut transaction;
    Ok(())
}
