//! Opportunity probe: replays the bot's exact fetch→view→optimizer path for
//! every configured loop against live RPC, then prints the full net-profit
//! curve per loop: the best plan (even when negative) and the concrete
//! evaluation errors behind infeasible loan sizes. Read-only: no keys are
//! read, loaded, or transmitted.

use arb_config::{Config, MIN_LOAN_AMOUNT};
use arb_errors::ArbResult;
use arb_errors::{self, ArbError};
use arb_executor::engine::Engine;
use arb_executor::{ExecutionPolicy, Executor, SimulationReport, Simulator};
use arb_ingestion::AccountUpdate;
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::MultiDexRouter;
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_state::AccountStore;
use arb_strategy::optimizer::{optimize_loan_amount, SizingBounds};
use arb_strategy::risk::KillSwitch;
use arb_strategy::{evaluate_loop, ArbLoop, ExternalCosts};
use arb_types::{
    AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY, WriteVersion,
};
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE;

struct NoSimulator;

impl Simulator for NoSimulator {
    fn simulate(&self, _sealed: &arb_tx::SealedV1) -> ArbResult<SimulationReport> {
        Err(ArbError::Protocol("probe never executes".into()))
    }
}

struct RpcFetcher {
    rpc: RpcClient,
    provider: ProviderId,
}

impl RpcFetcher {
    fn fetch_multiple(
        &self,
        keys: &[Pubkey],
    ) -> Result<Vec<Option<AccountSnapshot>>, Box<dyn std::error::Error>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let response = self
            .rpc
            .get_multiple_accounts_with_commitment(keys, CommitmentConfig::confirmed())?;
        let slot = Slot(response.context.slot);
        let received_at_ns = arb_types::now_unix_ns();
        Ok(response
            .value
            .into_iter()
            .zip(keys.iter())
            .map(|(account, key)| {
                account.map(|account| AccountSnapshot {
                    pubkey: *key,
                    owner: account.owner,
                    data: Arc::from(account.data.as_slice()),
                    slot,
                    write_version: WriteVersion(0),
                    provider: self.provider.clone(),
                    received_at_ns,
                })
            })
            .collect())
    }

    fn fetch_clock(&self) -> Result<ClockContext, Box<dyn std::error::Error>> {
        let response = self.rpc.get_account_with_commitment(
            &solana_sdk::sysvar::clock::ID,
            CommitmentConfig::confirmed(),
        )?;
        let slot = Slot(response.context.slot);
        let account = response
            .value
            .ok_or_else(|| anyhow::anyhow!("clock sysvar missing on this cluster"))?;
        if account.data.len() < 40 {
            return Err(anyhow::anyhow!("clock sysvar payload too short").into());
        }
        let read_i64 = |offset: usize| -> Result<i64, Box<dyn std::error::Error>> {
            let bytes = account
                .data
                .get(offset..offset + 8)
                .ok_or_else(|| anyhow::anyhow!("clock sysvar field {offset} out of range"))?;
            let raw = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("clock sysvar field {offset} not 8 bytes"))?;
            Ok(i64::from_le_bytes(raw))
        };
        let epoch = u64::try_from(read_i64(16)?).map_err(|_| anyhow::anyhow!("negative epoch"))?;
        Ok(ClockContext {
            slot,
            epoch,
            unix_timestamp: read_i64(32)?,
        })
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("probe failed: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config_path =
        std::env::var("CONFIG_PATH").unwrap_or_else(|_| "/tmp/scan-config.json".into());
    let config = Config::load_or_default(Some(&config_path))?;
    let rpc_url = config
        .rpc_http_url
        .clone()
        .ok_or_else(|| anyhow::anyhow!("config rpc_http_url required"))?;
    let risk = config.risk.clone();
    let strategy = config.strategy.clone();
    let rpc = RpcClient::new_with_commitment(rpc_url, CommitmentConfig::confirmed());
    let fetcher = RpcFetcher {
        rpc,
        provider: ProviderId::new("rpc"),
    };

    let take_count: u8 = std::env::var("TAKE_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let max_bin_arrays: usize = std::env::var("MAX_BIN_ARRAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let dex: Arc<dyn arb_protocol_interface::DexAdapter> = Arc::new(MultiDexRouter::new(vec![
        Arc::new(MeteoraDlmmAdapter::new(
            MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
            take_count,
            max_bin_arrays,
            risk.max_slot_skew,
        )?),
        Arc::new(RaydiumCpmmAdapter::mainnet(risk.max_slot_skew)?),
        Arc::new(RaydiumClmmAdapter::mainnet(risk.max_slot_skew)?),
    ])?);
    let flash: Arc<dyn arb_protocol_interface::FlashLoanSource> =
        Arc::new(KaminoKlendAdapter::mainnet(risk.max_slot_skew));

    let priority_fee = match std::env::var("PROBE_PRIORITY_FEE_LAMPORTS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        Some(fee) => fee,
        None => u64::try_from(arb_math::mul_div_ceil(
            u128::from(risk.max_compute_unit_price),
            u128::from(risk.compute_unit_limit),
            1_000_000,
        )?)
        .map_err(|_| anyhow::anyhow!("priority fee overflow"))?,
    };
    let costs = ExternalCosts {
        network_fee_lamports: BASE_FEE_LAMPORTS_PER_SIGNATURE,
        priority_fee_lamports: priority_fee,
        tip_lamports: 0,
        raw_per_lamport: strategy.loan_mint_raw_per_lamport,
    };

    let clock = fetcher.fetch_clock()?;
    eprintln!(
        "head slot {} | priority fee {} lamports | valuation {:?} raw/lamport | notional cap {}",
        clock.slot.0, costs.priority_fee_lamports, costs.raw_per_lamport, risk.max_notional_raw
    );
    let mut loops_built = 0usize;
    let mut loops_feasible = 0usize;
    let mut loops_profitable = 0usize;
    let mut best_net: i128 = i128::MIN;
    let mut best_loop: Option<usize> = None;
    // Targeted loops from PROBE_LOOPS="pool_a,pool_b,loan_mint,flash_reserve;..."
    // take precedence over config-file loops (ad-hoc mainnet calculations).
    let probe_loops: Vec<(Pubkey, Pubkey, Pubkey, Pubkey)> = std::env::var("PROBE_LOOPS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|raw| {
            raw.split(';')
                .filter_map(|entry| {
                    let parts: Vec<&str> = entry.split(',').map(str::trim).collect();
                    if parts.len() != 4 {
                        return None;
                    }
                    let parse = |s: &str| s.parse::<Pubkey>().ok();
                    Some((
                        parse(parts[0])?,
                        parse(parts[1])?,
                        parse(parts[2])?,
                        parse(parts[3])?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let loop_specs: Vec<(Pubkey, Pubkey, Pubkey, Pubkey)> = if probe_loops.is_empty() {
        strategy
            .loops
            .iter()
            .map(|spec| (spec.pool_a, spec.pool_b, spec.loan_mint, spec.flash_reserve))
            .collect()
    } else {
        probe_loops
    };
    for (write_version_i, (index, spec)) in (1_u64..).zip(loop_specs.iter().enumerate()) {
        let loop_def = ArbLoop {
            flash_reserve: spec.3,
            loan_mint: spec.2,
            pool_a: spec.0,
            pool_b: spec.1,
        };
        eprintln!(
            "\n=== loop #{index}: reserve {} loan {} pools [{}, {}]",
            loop_def.flash_reserve, loop_def.loan_mint, loop_def.pool_a, loop_def.pool_b
        );

        let keys = [
            loop_def.flash_reserve,
            loop_def.loan_mint,
            loop_def.pool_a,
            loop_def.pool_b,
        ];
        let store = Arc::new(AccountStore::new());
        let engine = Engine::new(
            Arc::clone(&dex),
            Arc::clone(&flash),
            Arc::clone(&store),
            risk.clone(),
            strategy.clone(),
            Executor::new(
                ExecutionPolicy {
                    app_mode: config.app_mode,
                    enable_live_submit: false,
                    cluster_is_mainnet_beta: false,
                },
                Box::new(NoSimulator),
                None,
                KillSwitch::new(),
            ),
            Vec::new(),
        );

        let mut write_version = write_version_i;
        let snapshots = fetcher.fetch_multiple(&keys)?;
        let prefetch_clock = fetcher.fetch_clock()?;
        let prefetch = prefetch_pool_accounts(dex.as_ref(), prefetch_clock, &snapshots);
        for snapshot in snapshots.into_iter().flatten() {
            store.apply(AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })?;
        }
        let snapshots = fetcher.fetch_multiple(&prefetch)?;
        for snapshot in snapshots.into_iter().flatten() {
            store.apply(AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })?;
        }

        let mut working_set = keys.to_vec();
        working_set.extend_from_slice(&prefetch);
        working_set.sort_unstable();
        working_set.dedup();
        let view = match build_view_with_growth(
            &engine,
            &fetcher,
            &store,
            &loop_def,
            &working_set,
            &mut write_version,
        ) {
            Ok(view) => view,
            Err(err) => {
                eprintln!("  build_view failed: {err}");
                continue;
            }
        };

        let bounds = SizingBounds {
            min_loan_amount: MIN_LOAN_AMOUNT,
            max_loan_amount: risk.max_notional_raw,
        };
        match optimize_loan_amount(
            &loop_def,
            flash.as_ref(),
            dex.as_ref(),
            &view,
            bounds,
            strategy.optimizer_candidates,
            &costs,
        ) {
            Ok(report) => {
                loops_built += 1;
                loops_feasible += 1;
                if report.plan.net_profit_raw > 0 {
                    loops_profitable += 1;
                }
                if report.plan.net_profit_raw > best_net {
                    best_net = report.plan.net_profit_raw;
                    best_loop = Some(index);
                }
                let plan = report.plan;
                println!(
                    "loop #{index} BEST: loan {} net {} raw (gross {} raw, repayment {}, costs {} lamports) | leg_a in {} out {} (fee {}) | leg_b in {} out {} (fee {})",
                    plan.loan_amount,
                    plan.net_profit_raw,
                    plan.gross_profit_raw,
                    plan.total_repayment,
                    plan.cost_lamports,
                    plan.leg_a.consumed_input,
                    plan.leg_a.amount_out,
                    plan.leg_a.fee,
                    plan.leg_b.consumed_input,
                    plan.leg_b.amount_out,
                    plan.leg_b.fee,
                );
                eprintln!(
                    "  sizing report: evaluated {} infeasible {} budget-skipped {}",
                    report.evaluated, report.infeasible, report.skipped_by_budget
                );
                if std::env::var("CURVE").is_ok() {
                    print_error_curve(
                        &loop_def,
                        flash.as_ref(),
                        dex.as_ref(),
                        &view,
                        &costs,
                        risk.max_notional_raw,
                    );
                }
            }
            Err(err) => {
                eprintln!("  optimizer: {err}");
                print_error_curve(
                    &loop_def,
                    flash.as_ref(),
                    dex.as_ref(),
                    &view,
                    &costs,
                    risk.max_notional_raw,
                );
            }
        }
    }
    eprintln!(
        "\n=== SUMMARY: {} loops probed | views built+optimizer ran: {} | optimizer-feasible: {} | net-profitable: {} | best net {} raw on loop {:?}",
        loop_specs.len(),
        loops_built,
        loops_feasible,
        loops_profitable,
        if best_net == i128::MIN { "n/a".to_string() } else { best_net.to_string() },
        best_loop
    );
    Ok(())
}

/// One-round warm set for any registered DEX leg: from the fetched pool
/// snapshots, ask the router's owner-matching adapter for both swap
/// directions' full account lists (mints, vaults, oracle, bin arrays, tick
/// arrays, bitmap extensions) so discovery converges in a couple of rounds
/// instead of one account per round. Accounts whose owner matches no
/// registered adapter (e.g. the Kamino reserve) are skipped; the growth
/// loop still converges them account-by-account.
fn prefetch_pool_accounts(
    dex: &dyn arb_protocol_interface::DexAdapter,
    clock: ClockContext,
    snapshots: &[Option<AccountSnapshot>],
) -> Vec<Pubkey> {
    let entries: HashMap<Pubkey, AccountSnapshot> = snapshots
        .iter()
        .flatten()
        .map(|snapshot| (snapshot.pubkey, snapshot.clone()))
        .collect();
    let view = SnapshotView::new(clock, entries);
    let mut keys: Vec<Pubkey> = Vec::new();
    for snapshot in snapshots.iter().flatten() {
        for swap_for_y in [SwapForY(true), SwapForY(false)] {
            if let Ok(discovered) = dex.discover_account_keys(&snapshot.pubkey, &view, swap_for_y) {
                keys.extend(discovered.required);
                keys.extend(discovered.optional);
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Mirrors the bot cycle: build the loop view, and whenever discovery asks
/// for an account that is not stored yet, refetch the full working set in one
/// batched round so every snapshot shares one context slot. The clock sysvar
/// is refreshed every round: accounts are always refetched at head, so a
/// clock frozen at loop start would eventually reject them as stale.
fn build_view_with_growth(
    engine: &Engine,
    fetcher: &RpcFetcher,
    store: &AccountStore,
    loop_def: &ArbLoop,
    base_keys: &[Pubkey],
    write_version: &mut u64,
) -> Result<arb_types::SnapshotView, Box<dyn std::error::Error>> {
    let mut extra: Vec<Pubkey> = Vec::new();
    let mut stale_rounds = 0_u32;
    for round in 0..64 {
        let clock = fetcher.fetch_clock()?;
        match engine.build_view(loop_def, clock) {
            Ok(view) => return Ok(view),
            Err(ArbError::Snapshot(arb_types::SnapshotRejection::Missing { pubkey })) => {
                eprintln!("    round {round}: missing {pubkey}");
                if !extra.contains(&pubkey) {
                    extra.push(pubkey);
                }
            }
            Err(ArbError::Snapshot(err)) => {
                stale_rounds += 1;
                if stale_rounds == 1 {
                    eprintln!("    round {round}: snapshot rejection: {err}");
                }
            }
            Err(err) => return Err(err.into()),
        }
        let mut keys = base_keys.to_vec();
        keys.extend(extra.iter().copied());
        keys.sort_unstable();
        keys.dedup();
        *write_version += 1;
        let snapshots = fetcher.fetch_multiple(&keys)?;
        for snapshot in snapshots.into_iter().flatten() {
            store.apply(AccountUpdate {
                pubkey: snapshot.pubkey,
                owner: snapshot.owner,
                data: snapshot.data,
                slot: snapshot.slot.0,
                write_version: *write_version,
                provider: snapshot.provider,
                received_at_ns: snapshot.received_at_ns,
            })?;
        }
    }
    Err(anyhow::anyhow!("loop working set did not converge after 64 batched rounds").into())
}

/// Replays the optimizer's geometric ladder at coarse granularity and prints
/// each size's concrete evaluation error, so "infeasible" is never opaque.
fn print_error_curve(
    loop_def: &ArbLoop,
    flash: &dyn arb_protocol_interface::FlashLoanSource,
    dex: &dyn arb_protocol_interface::DexAdapter,
    view: &arb_types::SnapshotView,
    costs: &ExternalCosts,
    max_notional: u64,
) {
    let mut amount = MIN_LOAN_AMOUNT;
    while amount <= max_notional {
        match evaluate_loop(loop_def, flash, dex, view, amount, costs) {
            Ok(plan) => println!(
                "loan {amount}: OK net {} (gross {}) repayment {} leg_out_b {}",
                plan.net_profit_raw,
                plan.gross_profit_raw,
                plan.total_repayment,
                plan.leg_b.amount_out
            ),
            Err(err) => println!("loan {amount}: INFEASIBLE: {err}"),
        }
        let next = amount.saturating_mul(64);
        if next == amount {
            break;
        }
        amount = next;
    }
    let _ = Duration::ZERO;
}
