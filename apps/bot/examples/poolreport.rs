//! Per-pool directional liquidity report for configured loops.
//!
//! For every loop (pool_a: loan -> mid, pool_b: mid -> loan) this fetches the
//! full `LbPair`, the `BinArrayBitmapExtension` when present, and the bin
//! arrays the official `get_bin_array_pubkeys_for_swap` walk returns for the
//! loop's required swap direction, then reports:
//!
//! - active bin id, bin step, pool status
//! - reserve token-account balances (scan's old proxy) vs in-range bin
//!   liquidity per direction (the real gate)
//! - distance (in bins) from the active bin to the first liquid bin per
//!   direction, liquid-bin count, and the input size that fully absorbs the
//!   in-range output-side liquidity (ceiling-rounded, fees excluded)
//!
//! Read-only: no keys are read, loaded, or transmitted.

use anyhow::anyhow;
use arb_config::Config;
use arb_math::mul_div_ceil;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_types::{now_unix_ns, AccountSnapshot, ProviderId, Slot, WriteVersion};
use commons::{
    derive_bin_array_bitmap_extension, get_bin_array_pubkeys_for_swap, BinArrayExtension,
    MAX_BIN_PER_ARRAY,
};
use solana_client::rpc_client::RpcClient;
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;

const Q64: u128 = 1 << 64;

struct PoolReport {
    pool: Pubkey,
    x_mint: Pubkey,
    y_mint: Pubkey,
    bin_step: u16,
    active_id: i32,
    status: u8,
    balance_x_raw: u64,
    balance_y_raw: u64,
    forward: DirectionDepth,
    backward: DirectionDepth,
}

#[derive(Debug)]
struct DirectionDepth {
    keys: Vec<Pubkey>,
    liquid_bins: u32,
    first_liquid_bin_distance: Option<i32>,
    absorbable_input: u128,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("poolreport failed: {err:#}");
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
        .ok_or_else(|| anyhow!("config rpc_http_url required"))?;
    let take_count: u8 = std::env::var("TAKE_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let max_bin_arrays: usize = std::env::var("MAX_BIN_ARRAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let rpc = RpcClient::new_with_commitment(rpc_url, CommitmentConfig::confirmed());
    let dex = MeteoraDlmmAdapter::mainnet(0)?;

    let mut pools: Vec<Pubkey> = Vec::new();
    for spec in &config.strategy.loops {
        for pool in [spec.pool_a, spec.pool_b] {
            if !pools.contains(&pool) {
                pools.push(pool);
            }
        }
    }

    let slot = Slot(rpc.get_slot()?);
    let provider = ProviderId::new("rpc");
    let snapshot = |key: &Pubkey, data: Vec<u8>| -> AccountSnapshot {
        AccountSnapshot {
            pubkey: *key,
            owner: MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
            data: std::sync::Arc::from(data),
            slot,
            write_version: WriteVersion(0),
            provider: provider.clone(),
            received_at_ns: now_unix_ns(),
        }
    };

    let lb_raw = fetch_accounts(&rpc, &pools)?;
    let ext_keys: Vec<Pubkey> = pools
        .iter()
        .map(|p| derive_bin_array_bitmap_extension(*p).0)
        .collect();
    let ext_raw = fetch_accounts(&rpc, &ext_keys)?;

    let mut reports: Vec<PoolReport> = Vec::new();
    for pool in &pools {
        let raw = lb_raw
            .get(pool)
            .cloned()
            .flatten()
            .ok_or_else(|| anyhow!("pool {pool}: LbPair account missing"))?;
        let lb_pair = dex.decode_lb_pair(&snapshot(pool, raw))?;

        let ext_key = derive_bin_array_bitmap_extension(*pool).0;
        let bitmap_ext = match ext_raw.get(&ext_key).cloned().flatten() {
            Some(bytes) => Some(dex.decode_bitmap_extension(&snapshot(&ext_key, bytes))?),
            None => None,
        };

        let (mut balance_x_raw, mut balance_y_raw) = (0_u64, 0_u64);
        let reserve_keys = [lb_pair.reserve_x, lb_pair.reserve_y];
        let reserve_raw = fetch_accounts(&rpc, &reserve_keys)?;
        for (reserve, amount) in reserve_keys
            .iter()
            .zip([&mut balance_x_raw, &mut balance_y_raw])
        {
            if let Some(Some(acc)) = reserve_raw.get(reserve) {
                if let Some(bytes) = acc.get(64..72).and_then(|b| b.try_into().ok()) {
                    *amount = u64::from_le_bytes(bytes);
                }
            }
        }

        let forward = directional_depth(
            &dex,
            pool,
            &lb_pair,
            bitmap_ext.as_ref(),
            true,
            take_count,
            &rpc,
        )?;
        let backward = directional_depth(
            &dex,
            pool,
            &lb_pair,
            bitmap_ext.as_ref(),
            false,
            take_count,
            &rpc,
        )?;

        reports.push(PoolReport {
            pool: *pool,
            x_mint: lb_pair.token_x_mint,
            y_mint: lb_pair.token_y_mint,
            bin_step: lb_pair.bin_step,
            active_id: lb_pair.active_id,
            status: lb_pair.status,
            balance_x_raw,
            balance_y_raw,
            forward,
            backward,
        });
    }
    let by_pool: std::collections::HashMap<Pubkey, &PoolReport> =
        reports.iter().map(|r| (r.pool, r)).collect();

    eprintln!(
        "reporting {} pools across {} loops | take_count {take_count} max_bin_arrays {max_bin_arrays}",
        reports.len(),
        config.strategy.loops.len()
    );

    for (index, spec) in config.strategy.loops.iter().enumerate() {
        let rep_a = by_pool
            .get(&spec.pool_a)
            .ok_or_else(|| anyhow!("pool {} missing from report", spec.pool_a))?;
        let rep_b = by_pool
            .get(&spec.pool_b)
            .ok_or_else(|| anyhow!("pool {} missing from report", spec.pool_b))?;

        println!(
            "\n=== loop #{index}: loan {} | pool_a {} | pool_b {}",
            spec.loan_mint, spec.pool_a, spec.pool_b
        );
        print_pool(rep_a);
        print_pool(rep_b);

        let Some(mid) = leg_output(rep_a, spec.loan_mint) else {
            println!("  verdict: REJECT pool_a: loan mint not in pool");
            continue;
        };
        let depth_a = if rep_a.x_mint == spec.loan_mint {
            Some(&rep_a.forward)
        } else {
            Some(&rep_a.backward)
        };
        let depth_b = if rep_b.x_mint == mid {
            Some(&rep_b.forward)
        } else {
            Some(&rep_b.backward)
        };
        let need_a = if rep_a.x_mint == spec.loan_mint {
            "X->Y"
        } else {
            "Y->X"
        };
        let need_b = if rep_b.x_mint == mid { "X->Y" } else { "Y->X" };
        let verdict = match (depth_a, depth_b) {
            (Some(a), Some(_b)) if a.keys.is_empty() => {
                format!("REJECT pool_a: no bin array with liquidity in required direction ({need_a}) within take range {take_count}")
            }
            (Some(_a), Some(b)) if b.keys.is_empty() => {
                format!("REJECT pool_b: no bin array with liquidity in required direction ({need_b}) within take range {take_count}")
            }
            (Some(a), Some(b)) => {
                format!(
                    "OK | absorbable loan input: pool_a {} raw, pool_b {} raw",
                    a.absorbable_input, b.absorbable_input
                )
            }
            _ => "REJECT: missing directional depth for one of the pools".to_string(),
        };
        println!("  verdict: {verdict}");
        let over_bound = [depth_a, depth_b]
            .into_iter()
            .flatten()
            .any(|d| d.keys.len() > max_bin_arrays);
        if over_bound {
            println!("  note: required bin arrays exceed max_bin_arrays ({max_bin_arrays})");
        }
    }

    Ok(())
}

fn print_pool(rep: &PoolReport) {
    println!(
        "  pool {} | status {} | bin_step {} | active_id {}",
        rep.pool, rep.status, rep.bin_step, rep.active_id
    );
    println!("    mints: x {} | y {}", rep.x_mint, rep.y_mint);
    println!(
        "    reserve balances: x {} y {} (scan's liquidity_raw proxy: {})",
        rep.balance_x_raw,
        rep.balance_y_raw,
        rep.balance_x_raw.saturating_add(rep.balance_y_raw)
    );
    for (label, d) in [("X->Y", &rep.forward), ("Y->X", &rep.backward)] {
        println!(
            "    {label}: bin_arrays_in_take_range {} | liquid_bins {} | first_liquid_bin_offset {:?} | absorbable_input {} raw",
            d.keys.len(),
            d.liquid_bins,
            d.first_liquid_bin_distance,
            d.absorbable_input
        );
    }
}

fn leg_output(rep: &PoolReport, input: Pubkey) -> Option<Pubkey> {
    if rep.x_mint == input {
        Some(rep.y_mint)
    } else if rep.y_mint == input {
        Some(rep.x_mint)
    } else {
        None
    }
}

/// Reproduce the official swap-direction bin-array discovery for `pool`, fetch
/// those arrays, and walk bins from `active_id` in the swap direction,
/// accumulating the input that fully consumes each bin's output-side
/// liquidity (ceiling rounding; transfer/swap fees excluded, so the true
/// absorbable input is slightly higher).
fn directional_depth(
    dex: &MeteoraDlmmAdapter,
    pool: &Pubkey,
    lb_pair: &commons::dlmm::accounts::LbPair,
    bitmap_ext: Option<&commons::dlmm::accounts::BinArrayBitmapExtension>,
    swap_for_y: bool,
    take_count: u8,
    rpc: &RpcClient,
) -> Result<DirectionDepth, Box<dyn std::error::Error>> {
    let keys = get_bin_array_pubkeys_for_swap(*pool, lb_pair, bitmap_ext, swap_for_y, take_count)?;
    let mut absorbable_input: u128 = 0;
    let mut liquid_bins: u32 = 0;
    let mut first_liquid_bin_distance: Option<i32> = None;
    if !keys.is_empty() {
        let raw = fetch_accounts(rpc, &keys)?;
        let mut arrays: Vec<commons::dlmm::accounts::BinArray> = Vec::new();
        for key in &keys {
            let bytes = raw
                .get(key)
                .cloned()
                .flatten()
                .ok_or_else(|| anyhow!("bin array {key} missing"))?;
            arrays.push(dex.decode_bin_array(&snapshot_for(key, bytes, &slot_now(rpc)?))?);
        }
        let active_id = lb_pair.active_id;
        let step: i32 = if swap_for_y { -1 } else { 1 };
        let mut bin_id = active_id;
        let by_index: std::collections::HashMap<i64, &commons::dlmm::accounts::BinArray> =
            arrays.iter().map(|ba| (ba.index, ba)).collect();
        for _ in 0..arrays.len() * MAX_BIN_PER_ARRAY {
            let Ok(idx) = commons::dlmm::accounts::BinArray::bin_id_to_bin_array_index(bin_id)
            else {
                break;
            };
            let Some(bin_array) = by_index.get(&i64::from(idx)) else {
                break;
            };
            let bin = bin_array.get_bin(bin_id)?;
            let price = if bin.price == 0 {
                commons::get_price_from_id(bin_id, lb_pair.bin_step)?
            } else {
                bin.price
            };
            let out_amount: u64 = if swap_for_y {
                bin.amount_y
            } else {
                bin.amount_x
            };
            if out_amount > 0 && price > 0 {
                liquid_bins += 1;
                let distance = (active_id - bin_id).abs();
                if first_liquid_bin_distance.is_none_or(|d| distance < d) {
                    first_liquid_bin_distance = Some(distance);
                }
                let consumed = if swap_for_y {
                    mul_div_ceil(u128::from(out_amount), Q64, price)?
                } else {
                    mul_div_ceil(u128::from(out_amount), price, Q64)?
                };
                absorbable_input = absorbable_input
                    .checked_add(consumed)
                    .ok_or_else(|| anyhow!("absorbable input overflow"))?;
            }
            bin_id = match bin_id.checked_add(step) {
                Some(next) => next,
                None => break,
            };
        }
    }
    Ok(DirectionDepth {
        keys,
        liquid_bins,
        first_liquid_bin_distance,
        absorbable_input,
    })
}

fn slot_now(rpc: &RpcClient) -> Result<Slot, Box<dyn std::error::Error>> {
    Ok(Slot(rpc.get_slot()?))
}

fn snapshot_for(key: &Pubkey, data: Vec<u8>, slot: &Slot) -> AccountSnapshot {
    AccountSnapshot {
        pubkey: *key,
        owner: MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID,
        data: std::sync::Arc::from(data),
        slot: *slot,
        write_version: WriteVersion(0),
        provider: ProviderId::new("rpc"),
        received_at_ns: now_unix_ns(),
    }
}

type RawAccountMap = std::collections::HashMap<Pubkey, Option<Vec<u8>>>;

fn fetch_accounts(
    rpc: &RpcClient,
    keys: &[Pubkey],
) -> Result<RawAccountMap, Box<dyn std::error::Error>> {
    let mut out = std::collections::HashMap::new();
    for chunk in keys.chunks(100) {
        let accounts = rpc.get_multiple_accounts(chunk)?;
        for (key, account) in chunk.iter().zip(accounts) {
            out.insert(*key, account.map(|a| a.data));
        }
    }
    Ok(out)
}
