//! Read-only mainnet check of the unified segment sizer.
//!
//! Fetches accounts and quotes only. It never signs, simulates a submission,
//! or sends a transaction.

use arb_kamino_klend::{KaminoKlendAdapter, DEFAULT_MINIMUM_FLASH_LOAN_FEE_SF};
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::{DexAdapter, FlashLoanSource, MultiDexRouter};
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter, CPMM_POOL_STATE_LEN, CPMM_PROGRAM_ID};
use arb_strategy::optimizer::{optimize_loan_amount_with_tip, SizingBounds};
use arb_strategy::segments::{collect_stack_breakpoints, SegmentHop};
use arb_strategy::{derive_leg_direction, ArbLoop, ExternalCosts};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, WriteVersion,
};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

const WSOL: &str = "So11111111111111111111111111111111111111112";
const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const KNOWN_DLMM: &str = "GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ";
const KNOWN_CLMM: &str = "3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv";
const KNOWN_WSOL_RESERVE: &str = "d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q";
const CLOCK: &str = "SysvarC1ock11111111111111111111111111111111";
const QUOTE_IN: u64 = 1_000_000;
const MAX_LOAN: u64 = 500_000_000;

fn main() {
    if let Err(err) = run() {
        eprintln!("segment probe failed: {}", redact(&err.to_string()));
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    load_dotenv(".env")?;
    let rpc_url = std::env::var("RPC_HTTP_URL")
        .or_else(|_| std::env::var("HELIUS_RPC_URL"))
        .or_else(|_| std::env::var("SOLANA_RPC_URL"))
        .map_err(|_| "missing RPC_HTTP_URL, HELIUS_RPC_URL, and SOLANA_RPC_URL")?;
    let host = rpc_url
        .split('/')
        .nth(2)
        .unwrap_or("configured")
        .split('?')
        .next()
        .unwrap_or("configured");
    println!("read-only segment probe; rpc_host={host}; no transaction will be signed or sent");

    let rpc = RpcClient::new_with_timeout_and_commitment(
        rpc_url,
        Duration::from_secs(45),
        CommitmentConfig::confirmed(),
    );
    let slot_skew = 2_000;
    let dlmm = MeteoraDlmmAdapter::new(MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID, 4, 8, slot_skew)?;
    let clmm = RaydiumClmmAdapter::mainnet(slot_skew)?;
    let cpmm = RaydiumCpmmAdapter::mainnet(slot_skew)?;
    let minimum_flash_loan_fee_sf = match std::env::var("MIN_FLASH_LOAN_FEE_SF") {
        Ok(raw) => raw.parse::<u64>()?,
        Err(std::env::VarError::NotPresent) => DEFAULT_MINIMUM_FLASH_LOAN_FEE_SF,
        Err(error) => return Err(error.into()),
    };
    let flash = KaminoKlendAdapter::mainnet(slot_skew)
        .with_minimum_flash_loan_fee_sf(minimum_flash_loan_fee_sf)?;
    println!("Kamino minimum modeled fee sf={minimum_flash_loan_fee_sf}");
    let router = MultiDexRouter::new(vec![
        Arc::new(dlmm) as Arc<dyn DexAdapter>,
        Arc::new(clmm),
        Arc::new(cpmm),
    ])?;

    let mut cpmm_pool = find_cpmm_sol_usdc(&rpc).ok();
    if cpmm_pool.is_none() {
        println!("cpmm discovery failed or returned no SOL/USDC pool; continuing with inventory DLMM and CLMM");
    }

    let clock = fetch_clock(&rpc)?;
    println!("slot {}", clock.slot.0);
    let mut accounts = HashMap::new();
    let mut pools = vec![
        ("DLMM", Pubkey::from_str(KNOWN_DLMM)?),
        ("CLMM", Pubkey::from_str(KNOWN_CLMM)?),
    ];
    if let Some(pool) = cpmm_pool.take() {
        pools.push(("CPMM", pool));
    }
    for (label, pool) in &pools {
        match inspect_pool(&rpc, &router, &clock, &mut accounts, *pool) {
            Ok(reports) => {
                for report in reports {
                    println!(
                        "{label} pool {pool} direction {} quote_in {QUOTE_IN} quote_out {} consumed {} breakpoints {} capacities {:?}",
                        report.direction,
                        report.amount_out,
                        report.consumed,
                        report.breakpoint_count,
                        report.capacities
                    );
                }
            }
            Err(err) => println!(
                "{label} pool {pool} quote failed: {}",
                redact(&err.to_string())
            ),
        }
    }

    let reserve = Pubkey::from_str(KNOWN_WSOL_RESERVE)?;
    hydrate_reserve(&rpc, &flash, &clock, &mut accounts, &reserve)?;
    let loan = Pubkey::from_str(WSOL)?;
    let loop_def = ArbLoop {
        flash_reserve: reserve,
        loan_mint: loan,
        pool_a: Pubkey::from_str(KNOWN_CLMM)?,
        pool_b: Pubkey::from_str(KNOWN_DLMM)?,
    };
    let view = SnapshotView::new(clock, accounts.clone());
    let direction_a = derive_leg_direction(&router, &loop_def.pool_a, &view, &loan, None)?;
    let direction_b = derive_leg_direction(
        &router,
        &loop_def.pool_b,
        &view,
        &direction_a.output_mint,
        Some(&loan),
    )?;
    let hops = [
        SegmentHop {
            pool: loop_def.pool_a,
            swap_for_y: direction_a.swap_for_y,
        },
        SegmentHop {
            pool: loop_def.pool_b,
            swap_for_y: direction_b.swap_for_y,
        },
    ];
    let stack = collect_stack_breakpoints(&router, &view, &hops, QUOTE_IN, MAX_LOAN);
    println!(
        "route CLMM->DLMM directions {:?} {:?} breakpoints {} rejections {} points {:?}",
        direction_a.swap_for_y,
        direction_b.swap_for_y,
        stack.len,
        stack.inverse_rejections,
        &stack.points[..stack.len]
    );
    verify_prefix(&router, &view, &hops[0], &stack);
    let costs = ExternalCosts {
        network_fee_lamports: 5_000,
        priority_fee_lamports: 0,
        tip_lamports: 0,
        raw_per_lamport: Some((1, 1)),
    };
    let bounds = SizingBounds {
        min_loan_amount: QUOTE_IN,
        max_loan_amount: MAX_LOAN,
    };
    match optimize_loan_amount_with_tip(
        &loop_def, &flash, &router, &view, bounds, 8, 10_000, 10_000, &costs, None,
    ) {
        Ok(report) => println!(
            "sizing loan {} flash_fee {} repayment {} gross {} external_cost_lamports {} net {} evaluated {} infeasible {} refined {} segment_candidates {}",
            report.plan.loan_amount,
            report.plan.flash_terms.origination_fee,
            report.plan.total_repayment,
            report.plan.gross_profit_raw,
            report.plan.cost_lamports,
            report.plan.net_profit_raw,
            report.evaluated,
            report.infeasible,
            report.refined,
            report.total_candidates
        ),
        Err(err) => println!("sizing failed: {}", redact(&err.to_string())),
    }
    println!("refused to sign, send, bundle, or tip");
    Ok(())
}

struct PoolReport {
    direction: &'static str,
    amount_out: u64,
    consumed: u64,
    breakpoint_count: usize,
    capacities: [u128; 4],
}

fn inspect_pool(
    rpc: &RpcClient,
    dex: &MultiDexRouter,
    clock: &ClockContext,
    accounts: &mut HashMap<Pubkey, AccountSnapshot>,
    pool: Pubkey,
) -> Result<Vec<PoolReport>, Box<dyn std::error::Error>> {
    for direction in [SwapForY::X_TO_Y, SwapForY::Y_TO_X] {
        hydrate_pool(rpc, dex, clock, accounts, pool, direction)?;
    }
    let view = SnapshotView::new(*clock, accounts.clone());
    let mut reports = Vec::new();
    for (label, direction) in [("X_TO_Y", SwapForY::X_TO_Y), ("Y_TO_X", SwapForY::Y_TO_X)] {
        let quote = dex.quote_exact_in(&pool, &view, QUOTE_IN, direction)?;
        let mut capacities = [0u128; 4];
        let count = dex.swap_boundary_capacities(&pool, &view, direction, &mut capacities);
        if count == 0 {
            let reason = dex
                .analytic_curve_profile_rejection_reason(&pool, &view, direction)
                .unwrap_or_else(|| "no rejection reason".to_string());
            let ladder = dex
                .depth_boundaries(&pool, &view, direction)
                .map(|rows| rows.len())
                .unwrap_or(0);
            println!(
                "empty breakpoints direction {label} ladder_boundaries {ladder} reason {}",
                redact(&reason)
            );
        } else if let Ok(edge) = u64::try_from(capacities[0]) {
            if (2..100_000_000).contains(&edge) {
                let at_edge = dex.quote_exact_in(&pool, &view, edge, direction);
                let before_edge = dex.quote_exact_in(&pool, &view, edge - 1, direction);
                match (at_edge, before_edge) {
                    (Ok(at_edge), Ok(before_edge)) => println!(
                        "local edge {label} {edge} quote_out {} prev_out {} reaches_more {}",
                        at_edge.amount_out,
                        before_edge.amount_out,
                        at_edge.amount_out > before_edge.amount_out
                    ),
                    (Err(err), _) | (_, Err(err)) => println!(
                        "local edge {label} {edge} quote failed: {}",
                        redact(&err.to_string())
                    ),
                }
            }
        }
        reports.push(PoolReport {
            direction: label,
            amount_out: quote.amount_out,
            consumed: quote.consumed_input,
            breakpoint_count: count,
            capacities,
        });
    }
    Ok(reports)
}

fn hydrate_pool(
    rpc: &RpcClient,
    dex: &MultiDexRouter,
    clock: &ClockContext,
    accounts: &mut HashMap<Pubkey, AccountSnapshot>,
    pool: Pubkey,
    direction: SwapForY,
) -> Result<(), Box<dyn std::error::Error>> {
    fetch_into(rpc, clock, accounts, &[pool])?;
    for _ in 0..6 {
        let view = SnapshotView::new(*clock, accounts.clone());
        let discovered = match dex.discover_account_keys(&pool, &view, direction) {
            Ok(keys) => keys,
            Err(err) => {
                if accounts.len() > 1 {
                    return Err(err.into());
                }
                continue;
            }
        };
        let mut missing = Vec::new();
        for key in discovered.required.iter().chain(discovered.optional.iter()) {
            if !accounts.contains_key(key) {
                missing.push(*key);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        fetch_into(rpc, clock, accounts, &missing)?;
    }
    Ok(())
}

fn hydrate_reserve(
    rpc: &RpcClient,
    flash: &KaminoKlendAdapter,
    clock: &ClockContext,
    accounts: &mut HashMap<Pubkey, AccountSnapshot>,
    reserve: &Pubkey,
) -> Result<(), Box<dyn std::error::Error>> {
    fetch_into(rpc, clock, accounts, &[*reserve, Pubkey::from_str(WSOL)?])?;
    let view = SnapshotView::new(*clock, accounts.clone());
    if let Ok(keys) = flash.required_accounts(reserve, &view) {
        fetch_into(rpc, clock, accounts, &keys)?;
    }
    Ok(())
}

fn verify_prefix(
    dex: &MultiDexRouter,
    view: &SnapshotView,
    hop: &SegmentHop,
    stack: &arb_strategy::segments::StackBreakpoints,
) {
    for amount in stack.as_slice().iter().take(4).copied() {
        if amount <= 1 {
            continue;
        }
        let now = dex.quote_exact_in(&hop.pool, view, amount, hop.swap_for_y);
        let prev = dex.quote_exact_in(&hop.pool, view, amount - 1, hop.swap_for_y);
        match (now, prev) {
            (Ok(now), Ok(prev)) => println!(
                "breakpoint {amount} quote_out {} prev_out {} reaches_more {}",
                now.amount_out,
                prev.amount_out,
                now.amount_out > prev.amount_out
            ),
            (Err(err), _) => println!(
                "breakpoint {amount} quote failed: {}",
                redact(&err.to_string())
            ),
            (_, Err(err)) => {
                println!(
                    "breakpoint {amount} predecessor quote failed: {}",
                    redact(&err.to_string())
                )
            }
        }
    }
}

fn find_cpmm_sol_usdc(rpc: &RpcClient) -> Result<Pubkey, Box<dyn std::error::Error>> {
    let wsol = Pubkey::from_str(WSOL)?;
    let usdc = Pubkey::from_str(USDC)?;
    for (token_0, token_1) in [(wsol, usdc), (usdc, wsol)] {
        let config = RpcProgramAccountsConfig {
            filters: Some(vec![
                RpcFilterType::DataSize(CPMM_POOL_STATE_LEN as u64),
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(168, &token_0.to_bytes())),
                RpcFilterType::Memcmp(Memcmp::new_base58_encoded(200, &token_1.to_bytes())),
            ]),
            account_config: RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64),
                data_slice: Some(solana_account_decoder_client_types::UiDataSliceConfig {
                    offset: 0,
                    length: 0,
                }),
                commitment: Some(CommitmentConfig::confirmed()),
                min_context_slot: None,
            },
            with_context: Some(false),
            sort_results: Some(false),
        };
        match rpc.get_program_accounts_with_config(&CPMM_PROGRAM_ID, config) {
            Ok(rows) => {
                if let Some((key, _)) = rows.into_iter().next() {
                    println!("cpmm discovery found {key}");
                    return Ok(key);
                }
            }
            Err(err) => {
                println!("cpmm discovery error: {}", redact(&err.to_string()));
            }
        }
    }
    Err("no SOL/USDC CPMM pool returned".into())
}

fn fetch_into(
    rpc: &RpcClient,
    clock: &ClockContext,
    accounts: &mut HashMap<Pubkey, AccountSnapshot>,
    keys: &[Pubkey],
) -> Result<(), Box<dyn std::error::Error>> {
    let missing: Vec<Pubkey> = keys
        .iter()
        .copied()
        .filter(|key| !accounts.contains_key(key))
        .collect();
    for chunk in missing.chunks(100) {
        let response =
            rpc.get_multiple_accounts_with_commitment(chunk, CommitmentConfig::confirmed())?;
        let slot = Slot(response.context.slot);
        for (key, account) in chunk.iter().zip(response.value) {
            if let Some(account) = account {
                accounts.insert(
                    *key,
                    AccountSnapshot {
                        pubkey: *key,
                        owner: account.owner,
                        data: Arc::from(account.data.as_slice()),
                        slot,
                        write_version: WriteVersion(0),
                        provider: ProviderId::new("readonly-mainnet"),
                        received_at_ns: arb_types::now_unix_ns(),
                    },
                );
            }
        }
    }
    let _ = clock;
    Ok(())
}

fn fetch_clock(rpc: &RpcClient) -> Result<ClockContext, Box<dyn std::error::Error>> {
    let clock_key = Pubkey::from_str(CLOCK)?;
    let response = rpc.get_account_with_commitment(&clock_key, CommitmentConfig::confirmed())?;
    let slot = Slot(response.context.slot);
    let account = response.value.ok_or("clock sysvar missing")?;
    let data = account.data;
    let epoch = read_u64(&data, 16)?;
    let unix_timestamp = read_i64(&data, 32)?;
    Ok(ClockContext {
        slot,
        epoch,
        unix_timestamp,
    })
}

fn read_u64(data: &[u8], at: usize) -> Result<u64, Box<dyn std::error::Error>> {
    let bytes: [u8; 8] = data.get(at..at + 8).ok_or("clock short")?.try_into()?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_i64(data: &[u8], at: usize) -> Result<i64, Box<dyn std::error::Error>> {
    let bytes: [u8; 8] = data.get(at..at + 8).ok_or("clock short")?.try_into()?;
    Ok(i64::from_le_bytes(bytes))
}

fn load_dotenv(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for line in raw.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if std::env::var_os(key.trim()).is_some() {
            continue;
        }
        let value = value.trim().trim_matches('"');
        std::env::set_var(key.trim(), value);
    }
    Ok(())
}

fn redact(message: &str) -> String {
    let mut out = String::new();
    let mut rest = message;
    while let Some(start) = rest.find("http://").or_else(|| rest.find("https://")) {
        out.push_str(&rest[..start]);
        out.push_str("<redacted-url>");
        let after = &rest[start..];
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}
