//! Opportunity scanner: discovers real Meteora DLMM pool pairs sharing both
//! mints and matching Kamino kLend flash-loan reserves via live RPC, then
//! emits a ready-to-run read-only bot config with candidate loops.
//!
//! Discovery uses typed `getProgramAccounts` filters with a `dataSlice`
//! trimmed to the LbPair fields it needs (offsets verified against the pinned
//! dlmm IDL); reserve decoding goes through the same trusted
//! `klend_interface` decoder the engine uses. Read-only: no keys are read,
//! loaded, or transmitted.

use arb_config::{Config, RiskConfig};
use commons::dlmm::accounts::{BinArray, BinArrayBitmapExtension, LbPair};
use klend_interface::state::{from_account_data, Reserve};
use solana_account_decoder_client_types::{UiAccountEncoding, UiDataSliceConfig};
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_pubkey::Pubkey;
use solana_sdk::commitment_config::CommitmentConfig;
use spl_discriminator::SplDiscriminate;
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use arb_math::mul_div_ceil;
use commons::{
    derive_bin_array_bitmap_extension, get_bin_array_pubkeys_for_swap, get_price_from_id,
    pod_read_unaligned_skip_disc, BinArrayExtension, MAX_BIN_PER_ARRAY,
};

const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];
const CLASSIC_TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const DLMM_PROGRAM: &str = "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo";
const KLEND_PROGRAM: &str = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD";
const MAX_LOOPS: usize = 24;
const MAX_GROUPS_HYDRATED: usize = 250;
/// Pre-hydration ceiling per group (getProgramAccounts order); the real
/// balance-aware selection to `POOLS_PER_GROUP_CAP` happens after hydration.
const GROUP_HYDRATION_CAP: usize = 40;
const POOLS_PER_GROUP_CAP: usize = 12;

/// Bin arrays the official swap walk takes per direction; matches the
/// adapter's default take count the probe/bot run with.
const DEPTH_TAKE_COUNT: u8 = 3;
const Q64: u128 = 1 << 64;

/// Conservative SOL price assumption used to value lamport costs in USDC-raw
/// terms (printed alongside results so the assumption is never hidden).
const ASSUMED_SOL_USD: u64 = 150;

/// dlmm IDL (pinned rev) LbPair layout, payload-relative offsets. The scan
/// request slices account bytes [72..216); slice-relative positions follow.
const SLICE_OFFSET: usize = 72;
const SLICE_LENGTH: usize = 144;
const REL_BIN_STEP: usize = 74 - SLICE_OFFSET;
const REL_PAIR_TYPE: usize = 75 - SLICE_OFFSET;
const REL_STATUS: usize = 82 - SLICE_OFFSET;
const REL_X_MINT: usize = 88 - SLICE_OFFSET;
const REL_Y_MINT: usize = 120 - SLICE_OFFSET;
const REL_RESERVE_X: usize = 152 - SLICE_OFFSET;
const REL_RESERVE_Y: usize = 184 - SLICE_OFFSET;

#[derive(Debug, Clone)]
struct PoolRow {
    pubkey: Pubkey,
    x_mint: Pubkey,
    y_mint: Pubkey,
    reserve_x: Pubkey,
    reserve_y: Pubkey,
    amount_x: u64,
    amount_y: u64,
    bin_step: u16,
    pair_type: u8,
}

impl PoolRow {
    fn liquidity_raw(&self) -> u64 {
        self.amount_x.saturating_add(self.amount_y)
    }
}

#[derive(Debug, Clone)]
struct ReserveRow {
    pubkey: Pubkey,
    mint: Pubkey,
    available: u64,
    flash_loan_fee_sf: u64,
}

#[derive(Debug, Clone)]
struct CandidateLoop {
    flash_reserve: Pubkey,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    pool_a: Pubkey,
    pool_b: Pubkey,
    loan_decimals: u8,
    bin_step_a: u16,
    pair_type_a: u8,
    reserve_available: u64,
    flash_loan_fee_sf: u64,
    /// Absorbable input on pool_a for the loop's leg direction
    /// (loan -> mid), measured over in-range bin liquidity.
    pool_a_cap: u128,
    /// Absorbable input on pool_b for the loop's leg direction
    /// (mid -> loan), measured over in-range bin liquidity.
    pool_b_cap: u128,
    /// Loop ceiling: the smaller of the two leg caps; the largest fee-free
    /// loan both pools can absorb before exhausting the bin ladder.
    loop_cap: u128,
}

/// In-range directional absorbable input for one pool, measured exactly the
/// way the bot's quote path walks the ladder: official
/// `get_bin_array_pubkeys_for_swap` discovery, then per-bin ceiling input
/// that fully consumes each bin's output-side liquidity. Swap and transfer
/// fees are excluded, so this is an upper bound of the true cap.
#[derive(Debug, Clone, Copy, Default)]
struct DirectionalDepth {
    /// X input consumable while X->Y output-side liquidity lasts.
    x_to_y: u128,
    /// Y input consumable while Y->X output-side liquidity lasts.
    y_to_x: u128,
}

impl DirectionalDepth {
    fn absorbable(&self, x_mint: Pubkey, y_mint: Pubkey, input: Pubkey) -> u128 {
        if x_mint == input {
            self.x_to_y
        } else if y_mint == input {
            self.y_to_x
        } else {
            0
        }
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("scan failed: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let rpc_url = std::env::var("RPC_HTTP_URL")
        .map_err(|_| anyhow::anyhow!("RPC_HTTP_URL env var required"))?;
    let wallet = std::env::var("WALLET_PUBKEY")
        .map_err(|_| anyhow::anyhow!("WALLET_PUBKEY env var required"))?;
    let wallet = Pubkey::from_str(&wallet)?;
    let rpc = RpcClient::new_with_commitment(rpc_url.clone(), CommitmentConfig::confirmed());

    eprintln!(
        "fetching Meteora DLMM pairs (dataSlice {SLICE_OFFSET}..{}; full scan of lb_clmm)...",
        SLICE_OFFSET + SLICE_LENGTH
    );
    let pools = fetch_lb_pairs(&rpc)?;
    eprintln!("decoded {} active LbPairs", pools.len());

    eprintln!("grouping by mint pair...");
    let groups = group_by_mint_pair(&pools);
    eprintln!("{} mint pairs with 2+ pools", groups.len());

    eprintln!("fetching Kamino kLend reserves...");
    let reserves = fetch_reserves(&rpc)?;
    eprintln!("{} active kLend reserves", reserves.len());
    let loanable: std::collections::HashSet<Pubkey> =
        reserves.iter().map(|reserve| reserve.mint).collect();
    let groups: Vec<_> = groups
        .into_iter()
        .filter(|(a, b, _)| loanable.contains(a) || loanable.contains(b))
        .collect();
    eprintln!(
        "{} groups with a kLend-reserve mint (loanable)",
        groups.len()
    );

    eprintln!("fetching mint decimals...");
    let mint_decimals = fetch_mint_decimals(&rpc, &groups)?;
    let groups: Vec<_> = groups
        .into_iter()
        .filter(|(a, b, _)| mint_decimals.contains_key(a) && mint_decimals.contains_key(b))
        .collect();
    eprintln!("{} with classic-SPL mints", groups.len());

    eprintln!("hydrating reserve balances for top {MAX_GROUPS_HYDRATED} groups...");
    let groups = hydrate_top_groups(&rpc, groups)?;

    eprintln!(
        "measuring in-range directional bin liquidity (official walk, take {DEPTH_TAKE_COUNT})..."
    );
    let pool_rows: Vec<PoolRow> = groups
        .iter()
        .flat_map(|(_, _, group)| group.iter().cloned())
        .collect();
    let depths = measure_directional_depth(&rpc, &pool_rows)?;
    eprintln!(
        "{} pools measured; {} with liquidity in at least one swap direction",
        depths.len(),
        depths
            .values()
            .filter(|d| d.x_to_y > 0 || d.y_to_x > 0)
            .count()
    );

    let candidates = build_candidates(&groups, &depths, &reserves, &mint_decimals);
    for (mint_a, mint_b, group) in &groups {
        let caps: Vec<String> = group
            .iter()
            .map(|pool| {
                depths
                    .get(&pool.pubkey)
                    .map(|d| format!("x2y {} y2x {}", d.x_to_y, d.y_to_x))
                    .unwrap_or_else(|| "unmeasured".into())
            })
            .collect();
        eprintln!(
            "group ({}, {}): {} pools, depth [{}]",
            mint_a,
            mint_b,
            group.len(),
            caps.join(", ")
        );
    }
    if candidates.is_empty() {
        eprintln!(
            "no candidate loops: no mint pair with 2+ active pools has an active kLend reserve"
        );
        return Ok(());
    }

    let (class_candidates, valuation) = single_valuation_class(&candidates);
    print_candidates(&class_candidates, valuation);

    let config = emit_config(&rpc_url, &wallet, &class_candidates, valuation)?;
    let path = "/tmp/scan-config.json";
    std::fs::write(path, serde_json::to_string_pretty(&config)?)?;
    eprintln!(
        "wrote {path}: run `cargo run -p bot -- --config {path} --max-cycles 2 --poll-ms 1000`"
    );
    Ok(())
}

/// Runs a JSON-RPC call with retry/backoff; providers throttle expensive
/// `getProgramAccounts` scans and occasionally answer transiently.
fn with_retries<T, F>(mut call: F, what: &str) -> Result<T, Box<dyn std::error::Error>>
where
    F: FnMut() -> Result<T, Box<solana_client::client_error::ClientError>>,
{
    let mut last: Option<Box<solana_client::client_error::ClientError>> = None;
    for attempt in 0..4u32 {
        match call() {
            Ok(value) => return Ok(value),
            Err(err) => {
                last = Some(err);
                let backoff = Duration::from_millis(1_500 * u64::from(attempt + 1));
                eprintln!(
                    "{what} failed (attempt {}), retrying in {backoff:?}",
                    attempt + 1
                );
                std::thread::sleep(backoff);
            }
        }
    }
    Err(anyhow::anyhow!("{what} failed after retries: {}", last.expect("retried")).into())
}

fn fetch_lb_pairs(rpc: &RpcClient) -> Result<Vec<PoolRow>, Box<dyn std::error::Error>> {
    let program = Pubkey::from_str(DLMM_PROGRAM)?;
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, &LB_PAIR_DISC)),
            RpcFilterType::DataSize((8 + std::mem::size_of::<LbPair>()) as u64),
        ]),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            data_slice: Some(UiDataSliceConfig {
                offset: SLICE_OFFSET,
                length: SLICE_LENGTH,
            }),
            commitment: None,
            min_context_slot: None,
        },
        with_context: Some(false),
        sort_results: None,
    };
    let keyed = with_retries(
        || {
            rpc.get_program_accounts_with_config(&program, config.clone())
                .map_err(Box::new)
        },
        "dlmm pair scan",
    )?;

    let mut pools = Vec::with_capacity(keyed.len());
    for (pubkey, account) in keyed {
        let data = account.data;
        if data.len() < SLICE_LENGTH {
            continue;
        }
        let status = data[REL_STATUS];
        if status > 1 {
            continue;
        }
        let mint = |off: usize| Pubkey::new_from_array(data[off..off + 32].try_into().expect("32"));
        let reserve =
            |off: usize| Pubkey::new_from_array(data[off..off + 32].try_into().expect("32"));
        pools.push(PoolRow {
            pubkey,
            x_mint: mint(REL_X_MINT),
            y_mint: mint(REL_Y_MINT),
            reserve_x: reserve(REL_RESERVE_X),
            reserve_y: reserve(REL_RESERVE_Y),
            amount_x: 0,
            amount_y: 0,
            bin_step: u16::from_le_bytes(
                data[REL_BIN_STEP..REL_BIN_STEP + 2].try_into().expect("2"),
            ),
            pair_type: data[REL_PAIR_TYPE],
        });
    }
    Ok(pools)
}

/// Groups pools by unordered mint pair, keeps pairs with 2+ pools. No per-
/// group cap here: the balance-aware cap happens after hydration so the
/// deepest pools of a large group (e.g. SOL/USDC) are not lost to arbitrary
/// getProgramAccounts ordering.
fn group_by_mint_pair(pools: &[PoolRow]) -> Vec<(Pubkey, Pubkey, Vec<PoolRow>)> {
    let mut groups: HashMap<(Pubkey, Pubkey), Vec<PoolRow>> = HashMap::new();
    for pool in pools {
        let key = if pool.x_mint < pool.y_mint {
            (pool.x_mint, pool.y_mint)
        } else {
            (pool.y_mint, pool.x_mint)
        };
        let group = groups.entry(key).or_default();
        if group.len() < GROUP_HYDRATION_CAP {
            group.push(pool.clone());
        }
    }
    groups
        .into_iter()
        .filter(|(_, group)| group.len() >= 2)
        .map(|(key, group)| (key.0, key.1, group))
        .collect()
}

/// Fetches reserve token-account balances for the pools of the top groups and
/// drops pools with an empty side. Amounts read from the standard SPL
/// token-account layout (amount at byte offset 64), valid for both programs.
#[allow(clippy::type_complexity)]
fn hydrate_top_groups(
    rpc: &RpcClient,
    mut groups: Vec<(Pubkey, Pubkey, Vec<PoolRow>)>,
) -> Result<Vec<(Pubkey, Pubkey, Vec<PoolRow>)>, Box<dyn std::error::Error>> {
    groups.sort_by_key(|(_, _, group)| group.len());
    groups.reverse();
    groups.truncate(MAX_GROUPS_HYDRATED);

    let mut keys: Vec<Pubkey> = Vec::new();
    for (_, _, group) in &groups {
        for pool in group {
            keys.push(pool.reserve_x);
            keys.push(pool.reserve_y);
        }
    }
    keys.sort_unstable();
    keys.dedup();

    let mut amounts: HashMap<Pubkey, u64> = HashMap::new();
    for chunk in keys.chunks(100) {
        let accounts = with_retries(
            || rpc.get_multiple_accounts(chunk).map_err(Box::new),
            "reserve balance fetch",
        )?;
        for (account, key) in accounts.into_iter().zip(chunk.iter()) {
            if let Some(account) = account {
                if account.data.len() >= 72 {
                    amounts.insert(
                        *key,
                        u64::from_le_bytes(account.data[64..72].try_into().expect("72 bytes")),
                    );
                }
            }
        }
    }

    let mut hydrated = Vec::with_capacity(groups.len());
    for (a, b, group) in groups {
        let mut pools = group;
        pools.retain_mut(|pool| {
            pool.amount_x = amounts.get(&pool.reserve_x).copied().unwrap_or(0);
            pool.amount_y = amounts.get(&pool.reserve_y).copied().unwrap_or(0);
            pool.amount_x > 0 && pool.amount_y > 0
        });
        if pools.len() >= 2 {
            pools.sort_by_key(|pool| pool.liquidity_raw());
            pools.reverse();
            pools.truncate(POOLS_PER_GROUP_CAP);
            hydrated.push((a, b, pools));
        }
    }
    Ok(hydrated)
}

/// Fetches decimals for every mint in any candidate group; only classic SPL
/// mints are retained (this run's scope).
fn fetch_mint_decimals(
    rpc: &RpcClient,
    groups: &[(Pubkey, Pubkey, Vec<PoolRow>)],
) -> Result<HashMap<Pubkey, u8>, Box<dyn std::error::Error>> {
    let mut mints: Vec<Pubkey> = groups.iter().flat_map(|(a, b, _)| [*a, *b]).collect();
    mints.sort_unstable();
    mints.dedup();
    let classic = Pubkey::from_str(CLASSIC_TOKEN_PROGRAM)?;
    let mut decimals = HashMap::new();
    for chunk in mints.chunks(100) {
        let accounts = with_retries(
            || rpc.get_multiple_accounts(chunk).map_err(Box::new),
            "mint fetch",
        )?;
        for (account, mint) in accounts.into_iter().zip(chunk.iter()) {
            if let Some(account) = account {
                if account.owner == classic && account.data.len() >= 45 {
                    decimals.insert(*mint, account.data[44]);
                }
            }
        }
    }
    Ok(decimals)
}

fn fetch_reserves(rpc: &RpcClient) -> Result<Vec<ReserveRow>, Box<dyn std::error::Error>> {
    let program = Pubkey::from_str(KLEND_PROGRAM)?;
    let config = RpcProgramAccountsConfig {
        filters: Some(vec![
            RpcFilterType::Memcmp(Memcmp::new_base58_encoded(
                0,
                Reserve::SPL_DISCRIMINATOR_SLICE,
            )),
            RpcFilterType::DataSize((8 + std::mem::size_of::<Reserve>()) as u64),
        ]),
        account_config: RpcAccountInfoConfig {
            encoding: Some(UiAccountEncoding::Base64),
            data_slice: None,
            commitment: None,
            min_context_slot: None,
        },
        with_context: Some(false),
        sort_results: None,
    };
    let keyed = with_retries(
        || {
            rpc.get_program_accounts_with_config(&program, config.clone())
                .map_err(Box::new)
        },
        "klend reserve scan",
    )?;

    let mut reserves = Vec::with_capacity(keyed.len());
    for (pubkey, account) in keyed {
        let data = account.data;
        let Some(reserve) = from_account_data::<Reserve>(&data).ok().copied() else {
            continue;
        };
        if reserve.config.status != 0 {
            continue;
        }
        reserves.push(ReserveRow {
            pubkey,
            mint: reserve.liquidity.mint_pubkey,
            available: reserve.liquidity.total_available_amount,
            flash_loan_fee_sf: reserve.config.fees.flash_loan_fee_sf,
        });
    }
    Ok(reserves)
}

/// Builds candidate loops from the ranked groups using measured in-range
/// directional depth, not token-balance proxies: for each mint pair and each
/// loan side, pick the ordered (pool_a, pool_b) pair that maximizes
/// `min(absorbable(pool_a; loan->mid), absorbable(pool_b; mid->loan))`.
/// Pools with zero in-range liquidity in a required direction can never be
/// quoted by the bot (the official walk returns no bin arrays) and are
/// therefore never emitted.
fn build_candidates(
    groups: &[(Pubkey, Pubkey, Vec<PoolRow>)],
    depths: &HashMap<Pubkey, DirectionalDepth>,
    reserves: &[ReserveRow],
    mint_decimals: &HashMap<Pubkey, u8>,
) -> Vec<CandidateLoop> {
    let mut best_reserve: HashMap<Pubkey, &ReserveRow> = HashMap::new();
    for reserve in reserves {
        match best_reserve.get(&reserve.mint) {
            Some(existing) if existing.available >= reserve.available => {}
            _ => {
                best_reserve.insert(reserve.mint, reserve);
            }
        }
    }

    let absorbable = |pool: &PoolRow, input: Pubkey| -> u128 {
        depths
            .get(&pool.pubkey)
            .map(|d| d.absorbable(pool.x_mint, pool.y_mint, input))
            .unwrap_or(0)
    };

    let mut candidates = Vec::new();
    for (mint_a, mint_b, pools) in groups {
        for (loan, mid) in [(*mint_a, *mint_b), (*mint_b, *mint_a)] {
            let Some(reserve) = best_reserve.get(&loan) else {
                continue;
            };
            let Some(decimals) = mint_decimals.get(&loan) else {
                continue;
            };
            if *decimals != 6 && *decimals != 9 {
                continue;
            }

            let mut best: Option<(usize, usize, u128, u128, u128)> = None;
            for (ia, pool_a) in pools.iter().enumerate() {
                let cap_a = absorbable(pool_a, loan);
                if cap_a == 0 {
                    continue;
                }
                for (ib, pool_b) in pools.iter().enumerate() {
                    if ib == ia {
                        continue;
                    }
                    let cap_b = absorbable(pool_b, mid);
                    if cap_b == 0 {
                        continue;
                    }
                    let cap = cap_a.min(cap_b);
                    if best.is_none_or(|(_, _, _, _, c)| cap > c) {
                        best = Some((ia, ib, cap_a, cap_b, cap));
                    }
                }
            }
            let Some((ia, ib, cap_a, cap_b, cap)) = best else {
                continue;
            };

            candidates.push(CandidateLoop {
                flash_reserve: reserve.pubkey,
                loan_mint: loan,
                mid_mint: mid,
                pool_a: pools[ia].pubkey,
                pool_b: pools[ib].pubkey,
                loan_decimals: *decimals,
                bin_step_a: pools[ia].bin_step,
                pair_type_a: pools[ia].pair_type,
                reserve_available: reserve.available,
                flash_loan_fee_sf: reserve.flash_loan_fee_sf,
                pool_a_cap: cap_a,
                pool_b_cap: cap_b,
                loop_cap: cap,
            });
        }
    }
    candidates.sort_by_key(|candidate| candidate.loop_cap);
    candidates.reverse();
    candidates.truncate(MAX_LOOPS);
    candidates
}

/// Measures every pool's in-range directional absorbable input: fetches the
/// full `LbPair` (the discovery scan only slices a subset of fields), the
/// `BinArrayBitmapExtension` when present, and the bin arrays the official
/// swap-direction walk returns, then walks bins from `active_id` accumulating
/// the ceiling input that fully consumes each bin's output-side liquidity.
/// Pools with no in-range bin array in a direction get 0 for that direction.
fn measure_directional_depth(
    rpc: &RpcClient,
    pools: &[PoolRow],
) -> Result<HashMap<Pubkey, DirectionalDepth>, Box<dyn std::error::Error>> {
    let pool_keys: Vec<Pubkey> = pools.iter().map(|pool| pool.pubkey).collect();
    let lb_raw = fetch_accounts_map(rpc, &pool_keys)?;
    let ext_keys: Vec<Pubkey> = pool_keys
        .iter()
        .map(|pool| derive_bin_array_bitmap_extension(*pool).0)
        .collect();
    let ext_raw = fetch_accounts_map(rpc, &ext_keys)?;

    struct Plan {
        pool: Pubkey,
        lb_pair: LbPair,
        x_to_y_keys: Vec<Pubkey>,
        y_to_x_keys: Vec<Pubkey>,
    }
    let mut plans: Vec<Plan> = Vec::with_capacity(pools.len());
    for pool in pools {
        let Some(Some(raw)) = lb_raw.get(&pool.pubkey) else {
            continue;
        };
        let Ok(lb_pair) = pod_read_unaligned_skip_disc::<LbPair>(raw) else {
            continue;
        };
        let ext_key = derive_bin_array_bitmap_extension(pool.pubkey).0;
        let ext = match ext_raw.get(&ext_key) {
            Some(Some(bytes)) => {
                pod_read_unaligned_skip_disc::<BinArrayBitmapExtension>(bytes).ok()
            }
            _ => None,
        };
        let x_to_y_keys = get_bin_array_pubkeys_for_swap(
            pool.pubkey,
            &lb_pair,
            ext.as_ref(),
            true,
            DEPTH_TAKE_COUNT,
        )
        .unwrap_or_default();
        let y_to_x_keys = get_bin_array_pubkeys_for_swap(
            pool.pubkey,
            &lb_pair,
            ext.as_ref(),
            false,
            DEPTH_TAKE_COUNT,
        )
        .unwrap_or_default();
        plans.push(Plan {
            pool: pool.pubkey,
            lb_pair,
            x_to_y_keys,
            y_to_x_keys,
        });
    }

    let mut bin_keys: Vec<Pubkey> = plans
        .iter()
        .flat_map(|plan| {
            plan.x_to_y_keys
                .iter()
                .chain(plan.y_to_x_keys.iter())
                .copied()
        })
        .collect();
    bin_keys.sort_unstable();
    bin_keys.dedup();
    let bin_raw = fetch_accounts_map(rpc, &bin_keys)?;

    let mut depths = HashMap::with_capacity(plans.len());
    for plan in &plans {
        let load = |keys: &[Pubkey]| -> Vec<BinArray> {
            keys.iter()
                .filter_map(|key| {
                    bin_raw
                        .get(key)
                        .cloned()
                        .flatten()
                        .and_then(|bytes| pod_read_unaligned_skip_disc::<BinArray>(&bytes).ok())
                })
                .collect()
        };
        let x_to_y = walk_absorbable_input(&plan.lb_pair, &load(&plan.x_to_y_keys), true);
        let y_to_x = walk_absorbable_input(&plan.lb_pair, &load(&plan.y_to_x_keys), false);
        depths.insert(plan.pool, DirectionalDepth { x_to_y, y_to_x });
    }
    Ok(depths)
}

/// Sum of ceiling-rounded input that fully consumes every output-side bin
/// reachable from `active_id` in the swap direction across `arrays` (the
/// official walk's take). Missing/undecodable arrays stop the walk, mirroring
/// what a quote over the same account set could consume.
fn walk_absorbable_input(lb_pair: &LbPair, arrays: &[BinArray], swap_for_y: bool) -> u128 {
    let by_index: HashMap<i64, &BinArray> = arrays
        .iter()
        .map(|bin_array| (bin_array.index, bin_array))
        .collect();
    if arrays.is_empty() {
        return 0;
    }
    let step: i32 = if swap_for_y { -1 } else { 1 };
    let mut bin_id = lb_pair.active_id;
    let mut total: u128 = 0;
    for _ in 0..arrays.len() * MAX_BIN_PER_ARRAY {
        let Ok(array_index) = BinArray::bin_id_to_bin_array_index(bin_id) else {
            break;
        };
        let Some(bin_array) = by_index.get(&i64::from(array_index)) else {
            break;
        };
        let Ok(bin) = bin_array.get_bin(bin_id) else {
            break;
        };
        let price = if bin.price == 0 {
            match get_price_from_id(bin_id, lb_pair.bin_step) {
                Ok(price) => price,
                Err(_) => break,
            }
        } else {
            bin.price
        };
        let out_amount: u64 = if swap_for_y {
            bin.amount_y
        } else {
            bin.amount_x
        };
        if out_amount > 0 && price > 0 {
            let consumed = if swap_for_y {
                mul_div_ceil(u128::from(out_amount), Q64, price)
            } else {
                mul_div_ceil(u128::from(out_amount), price, Q64)
            };
            let Some(consumed) = consumed.ok() else {
                break;
            };
            let Some(next) = total.checked_add(consumed) else {
                return u128::MAX;
            };
            total = next;
        }
        let Some(next_id) = bin_id.checked_add(step) else {
            break;
        };
        bin_id = next_id;
    }
    total
}

type RawAccountMap = HashMap<Pubkey, Option<Vec<u8>>>;

/// Chunked `get_multiple_accounts` returning a pubkey -> raw-bytes map;
/// absent accounts are recorded as `None`.
fn fetch_accounts_map(
    rpc: &RpcClient,
    keys: &[Pubkey],
) -> Result<RawAccountMap, Box<dyn std::error::Error>> {
    let mut out = HashMap::new();
    for chunk in keys.chunks(100) {
        let accounts = with_retries(
            || rpc.get_multiple_accounts(chunk).map_err(Box::new),
            "account fetch",
        )?;
        for (account, key) in accounts.into_iter().zip(chunk.iter()) {
            out.insert(*key, account.map(|account| account.data));
        }
    }
    Ok(out)
}

/// The bot config carries ONE global lamport valuation; keep only candidates
/// sharing the valuation class of the lamport-largest candidate. Cross-class
/// ranking is in lamport notional (`cap` valued at each class's
/// raw-per-lamport rate), never raw units: a 6dp cap is not comparable to a
/// 9dp one numerically.
fn single_valuation_class(candidates: &[CandidateLoop]) -> (Vec<CandidateLoop>, (u64, u64)) {
    let class_rate = |decimals: u8| -> (u128, u128) {
        if decimals == 6 {
            let (num, den) = usdc_raw_per_lamport();
            (u128::from(num), u128::from(den))
        } else {
            (1, 1)
        }
    };
    let lamport_notional = |candidate: &CandidateLoop| -> u128 {
        let (num, den) = class_rate(candidate.loan_decimals);
        candidate
            .loop_cap
            .checked_mul(den)
            .and_then(|v| v.checked_div(num))
            .unwrap_or(0)
    };
    let target = candidates
        .iter()
        .max_by_key(|candidate| lamport_notional(candidate))
        .map(|candidate| candidate.loan_decimals)
        .unwrap_or(9);
    let valuation = if target == 6 {
        usdc_raw_per_lamport()
    } else {
        (1, 1)
    };
    let filtered: Vec<CandidateLoop> = candidates
        .iter()
        .filter(|candidate| candidate.loan_decimals == target)
        .cloned()
        .collect();
    (filtered, valuation)
}

/// USDC-raw (6 decimals) per lamport under `ASSUMED_SOL_USD`:
/// 1 lamport = 1e-9 SOL -> `ASSUMED_SOL_USD * 1e-3` USDC-raw.
fn usdc_raw_per_lamport() -> (u64, u64) {
    (ASSUMED_SOL_USD, 1000)
}

fn print_candidates(candidates: &[CandidateLoop], valuation: (u64, u64)) {
    eprintln!(
        "valuation assumption: {}/{} raw loan-mint units per lamport (SOL assumed ${ASSUMED_SOL_USD}); priority-fee cap 100000 microlamports/CU x 1.4M CU = 140000 lamports",
        valuation.0, valuation.1
    );
    for (index, candidate) in candidates.iter().enumerate() {
        let flash_fee_bps =
            u128::from(candidate.flash_loan_fee_sf) * 10_000 / 1_000_000_000_000_000_000;
        println!(
            "candidate #{index}: loan_mint {} ({}dp) reserve {} (available {}, flash-fee {}bps) mid_mint {} | pool_a {} (bin_step {}, pair_type {}, leg cap {}) | pool_b {} (leg cap {}) | loop_cap {}", 
            candidate.loan_mint,
            candidate.loan_decimals,
            candidate.flash_reserve,
            candidate.reserve_available,
            flash_fee_bps,
            candidate.mid_mint,
            candidate.pool_a,
            candidate.bin_step_a,
            candidate.pair_type_a,
            candidate.pool_a_cap,
            candidate.pool_b,
            candidate.pool_b_cap,
            candidate.loop_cap,
        );
    }
}

fn emit_config(
    rpc_url: &str,
    wallet: &Pubkey,
    candidates: &[CandidateLoop],
    valuation: (u64, u64),
) -> Result<Config, Box<dyn std::error::Error>> {
    let config = Config {
        rpc_http_url: Some(rpc_url.to_string()),
        wallet_pubkey: Some(*wallet),
        risk: RiskConfig {
            max_notional_raw: 10_000_000_000_000,
            max_compute_unit_price: 100_000,
            max_staleness_slots: 5,
            ..RiskConfig::default()
        },
        strategy: arb_config::StrategyConfig {
            loan_mint_raw_per_lamport: Some(valuation),
            optimizer_candidates: 128,
            loops: candidates
                .iter()
                .map(|candidate| arb_config::ArbLoopSpec {
                    flash_reserve: candidate.flash_reserve,
                    loan_mint: candidate.loan_mint,
                    pool_a: candidate.pool_a,
                    pool_b: candidate.pool_b,
                })
                .collect(),
            ..Default::default()
        },
        ..Config::default()
    };
    Ok(config)
}
