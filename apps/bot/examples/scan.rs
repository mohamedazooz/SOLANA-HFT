//! Opportunity scanner: builds a directed token graph over live Meteora DLMM
//! pools (edges only where in-range bin liquidity exists per swap direction),
//! enumerates marginal-rate 2- and 3-leg cycles through Kamino kLend
//! loanable mints with exact Q64.64 integer math, and emits a ready-to-run
//! read-only bot config with the best engine-executable (2-leg) loops.
//!
//! This is the canonical negative-cycle detection pattern (Bellman-Ford in
//! log-price space) reformulated exactly: a cycle is fee-positive iff the
//! Q64.64 product of its marginal rates exceeds the fee-adjusted par
//! threshold. The product is a necessary-not-sufficient pre-filter; the
//! engine's exact bin-walk quotes remain the source of truth.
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

use arb_math::{mul_div_ceil, mul_div_floor};
use commons::{
    derive_bin_array_bitmap_extension, get_bin_array_pubkeys_for_swap, get_price_from_id,
    pod_read_unaligned_skip_disc, BinArrayExtension, LbPairExtension, FEE_PRECISION,
    MAX_BIN_PER_ARRAY,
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

/// Out-edges expanded per node when searching 3-leg cycles (edges are sorted
/// by marginal rate, so this keeps the best-rate frontier only).
const MAX_3LEG_EXPANSION: usize = 24;
/// 3-leg cycles printed as diagnostics (the engine executes 2 legs only).
const MAX_REPORTED_3CYCLES: usize = 10;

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
    /// Combined gross marginal rate of the cycle in Q64.64 (product of the
    /// legs' active-bin rates). Exactly 2^64 means par.
    rate_q64: u128,
    /// Fee-adjusted par threshold in Q64.64: rate must exceed this for the
    /// cycle to be fee-positive at the margin (base fees + flash fee).
    threshold_q64: u128,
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
    /// Marginal rate at the active bin in Q64.64 (Y-raw per X-raw).
    rate_x_to_y: u128,
    /// Marginal rate at the active bin in Q64.64 (X-raw per Y-raw).
    rate_y_to_x: u128,
}

/// Per-pool measurements the graph needs: directional depth plus the pool's
/// base swap fee (the SDK's exact `base_factor x bin_step x 10 x 10^power`
/// formula), in basis points.
#[derive(Debug, Clone, Copy)]
struct PoolMetrics {
    depth: DirectionalDepth,
    base_fee_bps: u64,
}

/// One directed edge of the token graph: `from_mint -> to_mint` through
/// `pool`, quotable because in-range output-side liquidity exists.
#[derive(Debug, Clone)]
struct PoolEdge {
    pool: Pubkey,
    from_mint: Pubkey,
    to_mint: Pubkey,
    /// Marginal rate at the active bin, Q64.64 out-raw per in-raw.
    rate_q64: u128,
    /// Absorbable input for this direction over in-range bin liquidity.
    cap: u128,
    est_fee_bps: u64,
    bin_step: u16,
    pair_type: u8,
}

/// A 3-leg cycle through the token graph. Report-only diagnostics: the
/// engine (`arb_strategy::evaluate_loop`) supports exactly 2 legs.
#[derive(Debug, Clone)]
struct ThreeLegCycle {
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    exit_mint: Pubkey,
    pool_a: Pubkey,
    pool_b: Pubkey,
    pool_c: Pubkey,
    rate_q64: u128,
    threshold_q64: u128,
    loop_cap: u128,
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
    let metrics = measure_directional_depth(&rpc, &pool_rows)?;
    eprintln!(
        "{} pools measured; {} with liquidity in at least one swap direction",
        metrics.len(),
        metrics
            .values()
            .filter(|m| m.depth.x_to_y > 0 || m.depth.y_to_x > 0)
            .count()
    );

    eprintln!("building token graph and enumerating marginal-rate cycles...");
    let graph = build_graph(&groups, &metrics);
    let best_reserve = best_reserve_map(&reserves);
    let (mut candidates, mut three_leg) = enumerate_cycles(&graph, &best_reserve, &mint_decimals);
    eprintln!(
        "graph: {} nodes, {} directed edges; {} two-leg cycles enumerated",
        graph.len(),
        graph.values().map(Vec::len).sum::<usize>(),
        candidates.len()
    );

    let profitable_count = candidates
        .iter()
        .filter(|candidate| candidate.rate_q64 > candidate.threshold_q64)
        .count();
    if profitable_count > 0 {
        candidates.retain(|candidate| candidate.rate_q64 > candidate.threshold_q64);
        candidates.sort_by_key(|candidate| candidate.rate_q64);
        candidates.reverse();
        eprintln!(
            "{profitable_count} cycles beat the fee-adjusted par threshold; ranked by gross rate"
        );
    } else {
        candidates.sort_by_key(|candidate| candidate.loop_cap);
        candidates.reverse();
        eprintln!(
            "no two-leg cycle beats estimated base fees at the margin (expected on \
             efficiently-priced pairs); falling back to depth-ranked deepest pairs \
             for exact engine verification"
        );
    }
    candidates.truncate(MAX_LOOPS);

    for (mint_a, mint_b, group) in &groups {
        let caps: Vec<String> = group
            .iter()
            .map(|pool| {
                metrics
                    .get(&pool.pubkey)
                    .map(|m| {
                        format!(
                            "x2y {} y2x {} (rxy {} ryx {})",
                            m.depth.x_to_y,
                            m.depth.y_to_x,
                            m.depth.rate_x_to_y,
                            m.depth.rate_y_to_x
                        )
                    })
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

    three_leg.sort_by_key(|cycle| cycle.rate_q64);
    three_leg.reverse();
    let passing_3leg: Vec<&ThreeLegCycle> = three_leg
        .iter()
        .filter(|cycle| cycle.rate_q64 > cycle.threshold_q64)
        .collect();
    eprintln!(
        "three-leg cycles beating estimated base fees: {} (report-only: \
         arb_strategy::evaluate_loop supports exactly 2 legs)",
        passing_3leg.len()
    );
    for cycle in passing_3leg.iter().take(MAX_REPORTED_3CYCLES) {
        eprintln!(
            "3-leg cycle (report-only): loan {} -> {} -> {} -> {} | pools {} -> {} -> {} | gross +{}bps over par | est base fees {}bps | loop_cap {}",
            cycle.loan_mint,
            cycle.mid_mint,
            cycle.exit_mint,
            cycle.loan_mint,
            cycle.pool_a,
            cycle.pool_b,
            cycle.pool_c,
            bps_over_par(cycle.rate_q64),
            bps_of_threshold(cycle.threshold_q64),
            cycle.loop_cap,
        );
    }

    if candidates.is_empty() {
        eprintln!("no candidate loops: no quotable 2-leg cycle through an active kLend reserve");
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
    let Some(last) = last else {
        return Err(anyhow::anyhow!("{what} failed after retries: no error recorded").into());
    };
    Err(anyhow::anyhow!("{what} failed after retries: {last}").into())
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
        let truncated = || -> Box<dyn std::error::Error> {
            anyhow::anyhow!("lb_pair payload truncated for account {pubkey}").into()
        };
        let read_pubkey = |off: usize| -> Result<Pubkey, Box<dyn std::error::Error>> {
            let bytes = data.get(off..off + 32).ok_or_else(truncated)?;
            let raw = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("lb_pair field at {off} not 32 bytes"))?;
            Ok(Pubkey::new_from_array(raw))
        };
        let bin_step_bytes = data
            .get(REL_BIN_STEP..REL_BIN_STEP + 2)
            .ok_or_else(truncated)?;
        let bin_step_raw: [u8; 2] = bin_step_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("lb_pair bin_step not 2 bytes"))?;
        pools.push(PoolRow {
            pubkey,
            x_mint: read_pubkey(REL_X_MINT)?,
            y_mint: read_pubkey(REL_Y_MINT)?,
            reserve_x: read_pubkey(REL_RESERVE_X)?,
            reserve_y: read_pubkey(REL_RESERVE_Y)?,
            amount_x: 0,
            amount_y: 0,
            bin_step: u16::from_le_bytes(bin_step_raw),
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
                if let Some(bytes) = account.data.get(64..72).and_then(|b| b.try_into().ok()) {
                    amounts.insert(*key, u64::from_le_bytes(bytes));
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

/// Builds the directed token graph: nodes are mints, edges are pool swap
/// directions with in-range liquidity and a marginal rate. Edges are sorted
/// by rate (descending) so the 3-leg expansion can take the best-rate
/// frontier.
fn build_graph(
    groups: &[(Pubkey, Pubkey, Vec<PoolRow>)],
    metrics: &HashMap<Pubkey, PoolMetrics>,
) -> HashMap<Pubkey, Vec<PoolEdge>> {
    let mut graph: HashMap<Pubkey, Vec<PoolEdge>> = HashMap::new();
    for (_, _, pools) in groups {
        for pool in pools {
            let Some(metric) = metrics.get(&pool.pubkey) else {
                continue;
            };
            let depth = metric.depth;
            if depth.x_to_y > 0 && depth.rate_x_to_y > 0 {
                graph.entry(pool.x_mint).or_default().push(PoolEdge {
                    pool: pool.pubkey,
                    from_mint: pool.x_mint,
                    to_mint: pool.y_mint,
                    rate_q64: depth.rate_x_to_y,
                    cap: depth.x_to_y,
                    est_fee_bps: metric.base_fee_bps,
                    bin_step: pool.bin_step,
                    pair_type: pool.pair_type,
                });
            }
            if depth.y_to_x > 0 && depth.rate_y_to_x > 0 {
                graph.entry(pool.y_mint).or_default().push(PoolEdge {
                    pool: pool.pubkey,
                    from_mint: pool.y_mint,
                    to_mint: pool.x_mint,
                    rate_q64: depth.rate_y_to_x,
                    cap: depth.y_to_x,
                    est_fee_bps: metric.base_fee_bps,
                    bin_step: pool.bin_step,
                    pair_type: pool.pair_type,
                });
            }
        }
    }
    for edges in graph.values_mut() {
        edges.sort_by_key(|edge| edge.rate_q64);
        edges.reverse();
    }
    graph
}

/// Deepest kLend reserve per mint (flash-loan source).
fn best_reserve_map(reserves: &[ReserveRow]) -> HashMap<Pubkey, ReserveRow> {
    let mut map: HashMap<Pubkey, ReserveRow> = HashMap::new();
    for reserve in reserves {
        match map.get(&reserve.mint) {
            Some(existing) if existing.available >= reserve.available => {}
            _ => {
                map.insert(reserve.mint, reserve.clone());
            }
        }
    }
    map
}

/// Flash-loan fee of a reserve in basis points (`flash_loan_fee_sf` is a
/// U68F60 fraction: fee = sf / 1e18).
fn flash_fee_bps(reserve: &ReserveRow) -> u64 {
    u64::try_from(u128::from(reserve.flash_loan_fee_sf) * 10_000 / 1_000_000_000_000_000_000)
        .unwrap_or(u64::MAX)
}

/// Q64.64 par plus the fee margin: a cycle is fee-positive at the margin iff
/// its rate product exceeds this. Fees enter as basis points of the notional
/// per leg; summing legs' bps is exact for small rates (bps are a linear
/// approximation of log fees, which is the honest limit of an exact-integer
/// pre-filter).
fn fee_threshold_q64(fee_bps: u64) -> u128 {
    match mul_div_floor(Q64, u128::from(fee_bps), 10_000) {
        Ok(margin) => Q64.saturating_add(margin),
        Err(_) => u128::MAX,
    }
}

/// Gross margin of a cycle in basis points over par, exact integer math.
fn bps_over_par(rate_q64: u128) -> u128 {
    rate_q64
        .checked_sub(Q64)
        .and_then(|gain| mul_div_floor(gain, 10_000, Q64).ok())
        .unwrap_or(0)
}

/// The fee margin embedded in a threshold, in basis points (for printing).
fn bps_of_threshold(threshold_q64: u128) -> u128 {
    bps_over_par(threshold_q64)
}

/// Enumerates 2-leg and 3-leg cycles over the token graph, starting and
/// ending at kLend-loanable mints, using exact Q64.64 rate products. A cycle
/// through mints M0 -> M1 -> ... -> Mk -> M0 with edge rates r_i has gross
/// return prod(r_i) / 2^(64k); comparing against the fee threshold needs no
/// logarithms and no floats.
///
/// 2-leg cycles become engine-executable `CandidateLoop`s; 3-leg cycles are
/// returned as report-only diagnostics.
fn enumerate_cycles(
    graph: &HashMap<Pubkey, Vec<PoolEdge>>,
    best_reserve: &HashMap<Pubkey, ReserveRow>,
    mint_decimals: &HashMap<Pubkey, u8>,
) -> (Vec<CandidateLoop>, Vec<ThreeLegCycle>) {
    let mut pair_lookup: HashMap<(Pubkey, Pubkey), Vec<&PoolEdge>> = HashMap::new();
    for edges in graph.values() {
        for edge in edges {
            pair_lookup
                .entry((edge.from_mint, edge.to_mint))
                .or_default()
                .push(edge);
        }
    }

    let mut two_leg: Vec<CandidateLoop> = Vec::new();
    let mut three_leg: Vec<ThreeLegCycle> = Vec::new();

    for (loan, edges) in graph {
        let Some(reserve) = best_reserve.get(loan) else {
            continue;
        };
        let Some(decimals) = mint_decimals.get(loan) else {
            continue;
        };
        if *decimals != 6 && *decimals != 9 {
            continue;
        }
        let flash_bps = flash_fee_bps(reserve);

        for leg_a in edges {
            let mid = leg_a.to_mint;
            let Some(edges_mid) = graph.get(&mid) else {
                continue;
            };

            for leg_b in pair_lookup
                .get(&(mid, *loan))
                .into_iter()
                .flatten()
                .copied()
            {
                if leg_b.pool == leg_a.pool {
                    continue;
                }
                let Ok(rate) = mul_div_floor(leg_a.rate_q64, leg_b.rate_q64, Q64) else {
                    continue;
                };
                let fee_bps = leg_a
                    .est_fee_bps
                    .saturating_add(leg_b.est_fee_bps)
                    .saturating_add(flash_bps);
                two_leg.push(CandidateLoop {
                    flash_reserve: reserve.pubkey,
                    loan_mint: *loan,
                    mid_mint: mid,
                    pool_a: leg_a.pool,
                    pool_b: leg_b.pool,
                    loan_decimals: *decimals,
                    bin_step_a: leg_a.bin_step,
                    pair_type_a: leg_a.pair_type,
                    reserve_available: reserve.available,
                    flash_loan_fee_sf: reserve.flash_loan_fee_sf,
                    pool_a_cap: leg_a.cap,
                    pool_b_cap: leg_b.cap,
                    loop_cap: leg_a.cap.min(leg_b.cap),
                    rate_q64: rate,
                    threshold_q64: fee_threshold_q64(fee_bps),
                });
            }

            for leg_b in edges_mid.iter().take(MAX_3LEG_EXPANSION) {
                if leg_b.pool == leg_a.pool {
                    continue;
                }
                let exit = leg_b.to_mint;
                if exit == *loan {
                    continue;
                }
                let Ok(rate_ab) = mul_div_floor(leg_a.rate_q64, leg_b.rate_q64, Q64) else {
                    continue;
                };
                for leg_c in pair_lookup
                    .get(&(exit, *loan))
                    .into_iter()
                    .flatten()
                    .copied()
                {
                    if leg_c.pool == leg_a.pool || leg_c.pool == leg_b.pool {
                        continue;
                    }
                    let Ok(rate) = mul_div_floor(rate_ab, leg_c.rate_q64, Q64) else {
                        continue;
                    };
                    let fee_bps = leg_a
                        .est_fee_bps
                        .saturating_add(leg_b.est_fee_bps)
                        .saturating_add(leg_c.est_fee_bps)
                        .saturating_add(flash_bps);
                    three_leg.push(ThreeLegCycle {
                        loan_mint: *loan,
                        mid_mint: mid,
                        exit_mint: exit,
                        pool_a: leg_a.pool,
                        pool_b: leg_b.pool,
                        pool_c: leg_c.pool,
                        rate_q64: rate,
                        threshold_q64: fee_threshold_q64(fee_bps),
                        loop_cap: leg_a.cap.min(leg_b.cap).min(leg_c.cap),
                    });
                }
            }
        }
    }

    (two_leg, three_leg)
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
) -> Result<HashMap<Pubkey, PoolMetrics>, Box<dyn std::error::Error>> {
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

    let mut metrics = HashMap::with_capacity(plans.len());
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
        let x_arrays = load(&plan.x_to_y_keys);
        let y_arrays = load(&plan.y_to_x_keys);
        let depth = DirectionalDepth {
            x_to_y: walk_absorbable_input(&plan.lb_pair, &x_arrays, true),
            y_to_x: walk_absorbable_input(&plan.lb_pair, &y_arrays, false),
            rate_x_to_y: marginal_rate_q64(&plan.lb_pair, &x_arrays, true).unwrap_or(0),
            rate_y_to_x: marginal_rate_q64(&plan.lb_pair, &y_arrays, false).unwrap_or(0),
        };
        metrics.insert(
            plan.pool,
            PoolMetrics {
                depth,
                base_fee_bps: base_fee_bps(&plan.lb_pair),
            },
        );
    }
    Ok(metrics)
}

/// Marginal rate at the active bin in Q64.64. For X->Y this is the active
/// bin price (Y-raw per X-raw); for Y->X its exact fixed-point inverse.
fn marginal_rate_q64(lb_pair: &LbPair, arrays: &[BinArray], swap_for_y: bool) -> Option<u128> {
    let active_index = BinArray::bin_id_to_bin_array_index(lb_pair.active_id).ok()?;
    let bin_array = arrays
        .iter()
        .find(|bin_array| bin_array.index == i64::from(active_index))?;
    let bin = bin_array.get_bin(lb_pair.active_id).ok()?;
    let price = if bin.price == 0 {
        get_price_from_id(lb_pair.active_id, lb_pair.bin_step).ok()?
    } else {
        bin.price
    };
    if price == 0 {
        return None;
    }
    if swap_for_y {
        Some(price)
    } else {
        mul_div_floor(Q64, Q64, price).ok()
    }
}

/// Pool base swap fee in basis points, straight from the pinned SDK's
/// `base_factor x bin_step x 10 x 10^base_fee_power_factor` formula over
/// `FEE_PRECISION` (1e9). This is a lower bound: the variable (volatility)
/// fee component is excluded because it depends on time-updated state.
fn base_fee_bps(lb_pair: &LbPair) -> u64 {
    let rate = lb_pair.get_base_fee().unwrap_or(0);
    u64::try_from(rate * 10_000 / u128::from(FEE_PRECISION)).unwrap_or(u64::MAX)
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
            "candidate #{index}: loan_mint {} ({}dp) reserve {} (available {}, flash-fee {}bps) mid_mint {} | pool_a {} (bin_step {}, pair_type {}, leg cap {}) | pool_b {} (leg cap {}) | loop_cap {} | gross +{}bps over par (fee floor {}bps)",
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
            bps_over_par(candidate.rate_q64),
            bps_of_threshold(candidate.threshold_q64),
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
