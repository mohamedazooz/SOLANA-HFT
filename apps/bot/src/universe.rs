//! Two-pool flash-loan universe shared by the bot and `scan_multi`.
//!
//! Inventory ranking uses venue-reported liquidity only to choose which pools
//! are worth subscribing to. Profit, size, and admission stay in the engine.

use arb_config::{ArbLoopSpec, Cluster};
use arb_damm_v2::DammV2Adapter;
use arb_errors::{ArbError, ArbResult, ConfigError};
use arb_kamino_klend::{reserve_market_price_is_locally_fresh, KaminoKlendAdapter};
use arb_meteora_damm_v1::DammV1Adapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_meteora_dlmm_pro::DlmmProAdapter;
use arb_raydium::{RaydiumClmmAdapter, RaydiumCpmmAdapter};
use arb_raydium_amm_v4::AmmV4Adapter;
use arb_raydium_stable::StableAdapter;
use arb_strategy::costs::WSOL_MINT;
use arb_types::AccountSnapshot;
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryPool {
    pub key: Pubkey,
    pub mint_x: Pubkey,
    pub mint_y: Pubkey,
    pub dex: String,
    pub rank: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryReserve {
    pub key: Pubkey,
    pub mint: Pubkey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoLegLoop {
    pub flash_reserve: Pubkey,
    pub loan_mint: Pubkey,
    pub mid_mint: Pubkey,
    pub pool_a: Pubkey,
    pub pool_a_dex: String,
    pub pool_b: Pubkey,
    pub pool_b_dex: String,
}

/// Zero means exhaustive pagination/retention. Nonzero values are
/// operator-selected limits; they are never raised or silently capped.
pub fn clamp_pools_per_dex(limit: usize) -> usize {
    if limit == 0 {
        usize::MAX
    } else {
        limit
    }
}

/// Zero means fetch pages until the upstream API reports no next page.
pub fn clamp_pages(pages: u32) -> u32 {
    if pages == 0 {
        u32::MAX
    } else {
        pages
    }
}

/// Every directed two-pool loop for a mint pair that has a flash reserve.
/// Cross-venue directions are emitted before same-venue ones. Nothing after
/// this list is dropped for report size or an exact-quote cap.
/// This compatibility API remains exhaustive for bot/bootstrap callers.
#[allow(dead_code)]
pub fn two_leg_loops(pools: &[InventoryPool], reserves: &[InventoryReserve]) -> Vec<TwoLegLoop> {
    two_leg_loops_bounded(pools, reserves, usize::MAX)
}

/// Bounded scanner candidate generation. Mint-pair groups and pools within each
/// group are visited by descending aggregate/liquidity rank; cross-venue pairs
/// are emitted before same-venue pairs. The limit applies during combination
/// enumeration, not after materializing the full Cartesian product.
pub fn two_leg_loops_bounded(
    pools: &[InventoryPool],
    reserves: &[InventoryReserve],
    max_loops: usize,
) -> Vec<TwoLegLoop> {
    if max_loops == 0 {
        return Vec::new();
    }

    let reserve_by_mint = reserves_by_mint(reserves);
    let mut groups: HashMap<(Pubkey, Pubkey), Vec<&InventoryPool>> = HashMap::new();
    let mut seen_pool_keys = HashSet::new();
    for pool in pools {
        if !seen_pool_keys.insert(pool.key) || pool.mint_x == pool.mint_y {
            continue;
        }
        groups
            .entry(ordered_pair(pool.mint_x, pool.mint_y))
            .or_default()
            .push(pool);
    }

    let mut ordered_groups = groups
        .into_iter()
        .map(|(pair, mut group)| {
            let aggregate_rank = group
                .iter()
                .fold(0u128, |total, pool| total.saturating_add(pool.rank));
            group.sort_by(|a, b| {
                b.rank
                    .cmp(&a.rank)
                    .then(a.dex.cmp(&b.dex))
                    .then(a.key.cmp(&b.key))
            });
            let bottleneck_rank = group.get(1).map(|pool| pool.rank).unwrap_or(0);
            (pair, group, aggregate_rank, bottleneck_rank)
        })
        .collect::<Vec<_>>();
    ordered_groups.sort_by(|left, right| {
        right
            .3
            .cmp(&left.3)
            .then_with(|| right.2.cmp(&left.2))
            .then_with(|| left.0.cmp(&right.0))
    });

    let max_reserves_per_mint = reserve_by_mint.values().map(Vec::len).max().unwrap_or(0);
    let mut out = Vec::with_capacity(max_loops.min(pools.len().saturating_mul(2)));
    let mut seen: HashSet<(Pubkey, Pubkey, Pubkey, Pubkey)> = HashSet::new();
    for reserve_round in 0..max_reserves_per_mint {
        let mut emitted_in_round = false;
        for ((mint_x, mint_y), group, _, _) in &ordered_groups {
            if out.len() >= max_loops {
                return out;
            }
            if group.len() < 2 {
                continue;
            }
            let rx = reserve_by_mint
                .get(mint_x)
                .and_then(|list| list.get(reserve_round));
            let ry = reserve_by_mint
                .get(mint_y)
                .and_then(|list| list.get(reserve_round));
            if rx.is_none() && ry.is_none() {
                continue;
            }
            for cross_dex_only in [true, false] {
                for i in 0..group.len() {
                    for j in (i + 1)..group.len() {
                        let a = group[i];
                        let b = group[j];
                        if (a.dex != b.dex) != cross_dex_only {
                            continue;
                        }
                        if let Some(reserve) = rx {
                            emitted_in_round = true;
                            push_loop(&mut out, &mut seen, reserve, *mint_x, *mint_y, a, b);
                            if out.len() >= max_loops {
                                return out;
                            }
                            push_loop(&mut out, &mut seen, reserve, *mint_x, *mint_y, b, a);
                            if out.len() >= max_loops {
                                return out;
                            }
                        }
                        if let Some(reserve) = ry {
                            emitted_in_round = true;
                            push_loop(&mut out, &mut seen, reserve, *mint_y, *mint_x, a, b);
                            if out.len() >= max_loops {
                                return out;
                            }
                            push_loop(&mut out, &mut seen, reserve, *mint_y, *mint_x, b, a);
                            if out.len() >= max_loops {
                                return out;
                            }
                        }
                    }
                }
            }
        }
        if !emitted_in_round {
            break;
        }
    }
    out
}

/// Keep routable pools (a pair with two or more pools and a flash mint), then
/// the most liquid `limit` pools of each DEX. Liquidity rank is the only cut.
pub fn select_routable(
    pools: Vec<InventoryPool>,
    reserves: &[InventoryReserve],
    per_dex_limit: usize,
) -> Vec<InventoryPool> {
    let limit = clamp_pools_per_dex(per_dex_limit);
    let reserve_mints: HashSet<Pubkey> = reserves.iter().map(|reserve| reserve.mint).collect();
    let mut pair_counts: HashMap<(Pubkey, Pubkey), usize> = HashMap::new();
    for pool in &pools {
        *pair_counts
            .entry(ordered_pair(pool.mint_x, pool.mint_y))
            .or_default() += 1;
    }
    let mut routable = Vec::new();
    for pool in &pools {
        let pair = ordered_pair(pool.mint_x, pool.mint_y);
        let has_reserve =
            reserve_mints.contains(&pool.mint_x) || reserve_mints.contains(&pool.mint_y);
        if pair_counts.get(&pair).copied().unwrap_or(0) > 1 && has_reserve {
            routable.push(pool.clone());
        }
    }
    let candidate_pools = if routable.is_empty() { pools } else { routable };
    keep_most_liquid(candidate_pools, limit)
}

/// Select the full graph-discovery universe, independently of whether a pool
/// has a matching second pool or a flash reserve for its pair. Singleton pairs
/// must remain available because they can be the intermediate hops of a
/// 3..=6-hop cycle. Per-DEX liquidity ranking is the only universe cut.
pub fn select_route_universe(
    pools: Vec<InventoryPool>,
    per_dex_limit: usize,
) -> Vec<InventoryPool> {
    let mut seen = HashSet::new();
    let unique = pools
        .into_iter()
        .filter(|pool| pool.mint_x != pool.mint_y && seen.insert(pool.key))
        .collect();
    let mut selected = keep_most_liquid(unique, clamp_pools_per_dex(per_dex_limit));
    // Put the highest-ranked pools first so bounded graph traversal explores
    // the most liquid inventory before lower-ranked alternatives.
    selected.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then(a.dex.cmp(&b.dex))
            .then(a.key.cmp(&b.key))
    });
    selected
}

/// Every Kamino reserve whose mint is represented in the selected pool graph,
/// plus WSOL price anchors required to value lamport-denominated transaction
/// costs even when WSOL is not a swap mint in the selected graph. Multiple
/// reserves for a mint remain distinct candidates because their fees and
/// available liquidity can differ on-chain.
pub fn select_route_starts(
    pools: &[InventoryPool],
    reserves: &[InventoryReserve],
) -> Vec<InventoryReserve> {
    let pool_mints: HashSet<Pubkey> = pools
        .iter()
        .flat_map(|pool| [pool.mint_x, pool.mint_y])
        .collect();
    let mut seen = HashSet::new();
    let mut selected: Vec<_> = reserves
        .iter()
        .filter(|reserve| {
            (pool_mints.contains(&reserve.mint) || reserve.mint == WSOL_MINT)
                && seen.insert(reserve.key)
        })
        .cloned()
        .collect();
    // Preserve input freshness/liquidity ranking within each mint so callers
    // passing ranked reserves keep primary active markets first.
    selected.sort_by_key(|reserve| reserve.mint);
    selected
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReserveSelectionSummary {
    pub input_reserves: usize,
    pub active_reserves: usize,
    pub missing_snapshots: usize,
    pub decode_failed: usize,
    pub inactive_or_disabled: usize,
    pub below_minimum_liquidity: usize,
    pub future_price_timestamps: usize,
    pub stale_or_zero_price_rejected: usize,
}

/// Filter and rank Kamino reserves using fetched on-chain `Reserve` snapshots,
/// matching `scan_multi::kamino::select_active_kamino_reserves`:
/// - Drops disabled, emergency-mode, zero/insufficient-liquidity, and future-timestamp reserves.
/// - Drops non-WSOL reserves whose oracle fails `reserve_market_price_is_locally_fresh`
///   (e.g. isolated USDC reserves with stale 2000s+ oracle ages).
/// - Sorts remaining reserves per mint by `(price_fresh desc, available_liquidity desc,
///   flash_fee_sf asc, updated_at desc, key asc)`.
#[allow(dead_code)]
pub fn filter_and_sort_active_reserves_from_snapshots(
    reserves: &[InventoryReserve],
    snapshots: &HashMap<Pubkey, AccountSnapshot>,
    clock_unix_timestamp: i64,
    local_max_age_secs: u64,
    minimum_loan_amount: u64,
    adapter: &KaminoKlendAdapter,
) -> (Vec<InventoryReserve>, ReserveSelectionSummary) {
    #[derive(Clone)]
    struct RankedReserve {
        reserve: InventoryReserve,
        price_fresh: bool,
        available: u64,
        flash_fee_sf: u64,
        updated_at: u64,
    }

    let mut summary = ReserveSelectionSummary {
        input_reserves: reserves.len(),
        ..ReserveSelectionSummary::default()
    };
    let mut seen = HashSet::new();
    let mut ranked = Vec::new();
    let now_u64 = u64::try_from(clock_unix_timestamp).ok();

    for entry in reserves {
        if !seen.insert(entry.key) {
            continue;
        }
        let Some(snapshot) = snapshots.get(&entry.key) else {
            summary.missing_snapshots += 1;
            continue;
        };
        let state = match adapter.decode_reserve(snapshot) {
            Ok(state) => state,
            Err(_) => {
                summary.decode_failed += 1;
                continue;
            }
        };
        let available = state.available_liquidity();
        let on_chain_fee_sf = state.config.fees.flash_loan_fee_sf;
        if state.status() != 0
            || state.is_emergency_mode()
            || on_chain_fee_sf == u64::MAX
            || available == 0
        {
            summary.inactive_or_disabled += 1;
            continue;
        }
        if available < minimum_loan_amount {
            summary.below_minimum_liquidity += 1;
            continue;
        }
        let updated_at = state.liquidity.market_price_last_updated_ts;
        if state.market_price() > 0 && updated_at > 0 && now_u64.is_some_and(|now| updated_at > now)
        {
            summary.future_price_timestamps += 1;
            continue;
        }
        let mint = state.liquidity.mint_pubkey;
        let price_fresh = reserve_market_price_is_locally_fresh(
            state.market_price(),
            updated_at,
            clock_unix_timestamp,
            state.config.token_info.max_age_price_seconds,
            local_max_age_secs,
        );
        if !price_fresh && mint != WSOL_MINT {
            summary.stale_or_zero_price_rejected += 1;
            continue;
        }
        ranked.push(RankedReserve {
            reserve: InventoryReserve {
                key: entry.key,
                mint,
            },
            price_fresh,
            available,
            flash_fee_sf: on_chain_fee_sf,
            updated_at,
        });
    }

    ranked.sort_by_key(|item| {
        (
            Reverse(item.price_fresh),
            Reverse(item.available),
            item.flash_fee_sf,
            Reverse(item.updated_at),
            item.reserve.mint,
            item.reserve.key,
        )
    });
    let active = ranked
        .into_iter()
        .map(|item| item.reserve)
        .collect::<Vec<_>>();
    summary.active_reserves = active.len();
    (active, summary)
}

#[allow(dead_code)]
pub fn loops_from_inventory_file(path: &str, per_dex_limit: usize) -> ArbResult<Vec<ArbLoopSpec>> {
    bounded_loops_from_inventory_file(path, per_dex_limit, usize::MAX)
}

/// Bounded inventory loop loader for startup working sets; `max_loops == 0`
/// retains every generated loop.
pub fn bounded_loops_from_inventory_file(
    path: &str,
    per_dex_limit: usize,
    max_loops: usize,
) -> ArbResult<Vec<ArbLoopSpec>> {
    let raw = fs::read_to_string(path).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("failed to read {path}: {err}"),
        })
    })?;
    let effective_max_loops = if max_loops == 0 {
        usize::MAX
    } else {
        max_loops
    };
    let (pools, reserves) = parse_inventory(&raw)?;
    let selected = select_routable(pools, &reserves, per_dex_limit);
    Ok(
        two_leg_loops_bounded(&selected, &reserves, effective_max_loops)
            .into_iter()
            .map(|loop_def| ArbLoopSpec {
                flash_reserve: loop_def.flash_reserve,
                loan_mint: loop_def.loan_mint,
                pool_a: loop_def.pool_a,
                pool_b: loop_def.pool_b,
            })
            .collect(),
    )
}

#[allow(dead_code)]
pub fn loops_from_inventory_json(raw: &str, per_dex_limit: usize) -> ArbResult<Vec<ArbLoopSpec>> {
    let (pools, reserves) = parse_inventory(raw)?;
    let selected = select_routable(pools, &reserves, per_dex_limit);
    Ok(two_leg_loops(&selected, &reserves)
        .into_iter()
        .map(|loop_def| ArbLoopSpec {
            flash_reserve: loop_def.flash_reserve,
            loan_mint: loop_def.loan_mint,
            pool_a: loop_def.pool_a,
            pool_b: loop_def.pool_b,
        })
        .collect())
}

pub fn parse_inventory(raw: &str) -> ArbResult<(Vec<InventoryPool>, Vec<InventoryReserve>)> {
    let root: Value = serde_json::from_str(raw).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("inventory is not JSON: {err}"),
        })
    })?;
    let pool_rows = root["pools"].as_array().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: "inventory file has no pools array".into(),
        })
    })?;
    let mut pools = Vec::new();
    for row in pool_rows {
        let (Some(key), Some(mint_x), Some(mint_y)) = (
            row["key"].as_str(),
            row["mint_x"].as_str(),
            row["mint_y"].as_str(),
        ) else {
            continue;
        };
        let Ok(key) = Pubkey::from_str(key) else {
            continue;
        };
        let Ok(mint_x) = Pubkey::from_str(mint_x) else {
            continue;
        };
        let Ok(mint_y) = Pubkey::from_str(mint_y) else {
            continue;
        };
        if mint_x == mint_y {
            continue;
        }
        let Some(dex) = classify_dex(row) else {
            continue;
        };
        pools.push(InventoryPool {
            key,
            mint_x,
            mint_y,
            dex,
            rank: json_u128(&row["rank"]),
        });
    }
    let reserve_rows = root["reserves"].as_array().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: "inventory file has no reserves array".into(),
        })
    })?;
    let mut reserves = Vec::new();
    for row in reserve_rows {
        let (Some(key), Some(mint)) = (row["key"].as_str(), row["mint"].as_str()) else {
            continue;
        };
        let (Ok(key), Ok(mint)) = (Pubkey::from_str(key), Pubkey::from_str(mint)) else {
            continue;
        };
        reserves.push(InventoryReserve { key, mint });
    }
    if pools.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: "inventory file contained no supported DLMM/DAMM/CLMM/CPMM pools".into(),
        }));
    }
    if reserves.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: "inventory file contained no Kamino reserve entries".into(),
        }));
    }
    Ok((pools, reserves))
}

/// Canonical cluster tag stored with every generated inventory snapshot.
pub fn cluster_label(cluster: Cluster) -> &'static str {
    match cluster {
        Cluster::MainnetBeta => "mainnet-beta",
        Cluster::Devnet => "devnet",
        Cluster::Testnet => "testnet",
        Cluster::Localnet => "localnet",
    }
}

/// Reject inventory snapshots generated for a different Solana cluster.
/// Untagged legacy files are rejected because their addresses do not prove network identity.
pub fn validate_inventory_cluster_json(raw: &str, expected: Cluster) -> ArbResult<()> {
    let root: Value = serde_json::from_str(raw).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: String::from("inventory is not JSON: ") + &err.to_string(),
        })
    })?;
    let expected_label = cluster_label(expected);
    let actual_label = root["coverage"]["cluster"].as_str().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: String::from(
                "inventory has no coverage.cluster tag; regenerate it from verified on-chain accounts",
            ),
        })
    })?;
    if actual_label != expected_label {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: [
                "inventory cluster mismatch: configured ",
                expected_label,
                ", file declares ",
                actual_label,
                "; refusing cross-cluster pool and reserve addresses (set a matching ",
                expected_label,
                " inventory file or unset DISCOVERY_INVENTORY_FILE for live discovery)",
            ]
            .concat(),
        }));
    }
    Ok(())
}

pub fn validate_inventory_cluster_file(path: &str, expected: Cluster) -> ArbResult<()> {
    let raw = fs::read_to_string(path).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: String::from("failed to read inventory: ") + &err.to_string(),
        })
    })?;
    validate_inventory_cluster_json(&raw, expected)
}

fn validate_cluster_label(cluster: &str) -> ArbResult<&'static str> {
    match cluster {
        "mainnet-beta" => Ok("mainnet-beta"),
        "devnet" => Ok("devnet"),
        "testnet" => Ok("testnet"),
        "localnet" => Ok("localnet"),
        _ => Err(ArbError::Config(ConfigError::InvalidValue {
            field: "SOLANA_CLUSTER",
            reason: String::from("unsupported cluster label: ") + cluster,
        })),
    }
}

/// Persist an inventory discovered from live on-chain program accounts.
/// The schema is shared with the bot bootstrap parser; no venue API/mainnet
/// inventory fallback is involved.
/// Only the scanner binary calls this writer; the bot binary only parses.
#[allow(dead_code)]
pub fn write_inventory_snapshot(
    path: &str,
    source: &str,
    cluster: &str,
    pools: &[InventoryPool],
    reserves: &[InventoryReserve],
) -> ArbResult<()> {
    if pools.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "SCAN_EXPORT_INVENTORY_FILE",
            reason: "refusing to export an empty pool inventory".into(),
        }));
    }
    if reserves.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "SCAN_EXPORT_INVENTORY_FILE",
            reason: "refusing to export an inventory without active flash-loan reserves".into(),
        }));
    }

    let cluster = validate_cluster_label(cluster)?;
    let body = inventory_snapshot_value(pools, reserves, source, cluster);
    if let Some(parent) = Path::new(path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|err| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "SCAN_EXPORT_INVENTORY_FILE",
                reason: format!("failed to create inventory directory: {err}"),
            })
        })?;
    }
    let encoded = serde_json::to_vec_pretty(&body).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "SCAN_EXPORT_INVENTORY_FILE",
            reason: format!("failed to encode inventory snapshot: {err}"),
        })
    })?;
    fs::write(path, encoded).map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "SCAN_EXPORT_INVENTORY_FILE",
            reason: format!("failed to write {path}: {err}"),
        })
    })?;
    tracing::info!(
        path,
        source,
        pools = pools.len(),
        reserves = reserves.len(),
        "wrote on-chain discovery inventory snapshot"
    );
    Ok(())
}

#[allow(dead_code)]
fn inventory_snapshot_value(
    pools: &[InventoryPool],
    reserves: &[InventoryReserve],
    source: &str,
    cluster: &str,
) -> Value {
    json!({
        "coverage": {
            "complete": true,
            "cluster": cluster,
            "source": source,
            "pagination": "on-chain program-account discovery; all returned accounts decoded or explicitly rejected"
        },
        "generated_at_unix_seconds": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default(),
        "pools": pools.iter().map(|pool| json!({
            "key": pool.key.to_string(),
            "mint_x": pool.mint_x.to_string(),
            "mint_y": pool.mint_y.to_string(),
            "dex": pool.dex,
            "rank": pool.rank.to_string(),
        })).collect::<Vec<_>>(),
        "reserves": reserves.iter().map(|reserve| json!({
            "key": reserve.key.to_string(),
            "mint": reserve.mint.to_string(),
        })).collect::<Vec<_>>(),
    })
}

/// Download the top liquidity pages and write the inventory the bot and the
/// scanner both read. Page count is the only fetch bound.
pub fn fetch_and_write(path: &str, max_pages: u32, cluster: Cluster) -> ArbResult<()> {
    if cluster != Cluster::MainnetBeta {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: String::from(
                "automatic venue-API inventory fetch is supported only on mainnet-beta; Devnet requires a complete inventory exported from verified on-chain program-account discovery",
            ),
        }));
    }
    let pages = clamp_pages(max_pages);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let mut pools = Vec::new();
    fetch_meteora_pages(
        &agent,
        "https://dlmm.datapi.meteora.ag/pools",
        "Meteora-DLMM",
        pages,
        100,
        &mut pools,
    )?;
    fetch_meteora_pages(
        &agent,
        "https://damm-v2.datapi.meteora.ag/pools",
        "DAMM-V2",
        pages,
        100,
        &mut pools,
    )?;
    fetch_raydium_pages(&agent, "concentrated", pages, &mut pools)?;
    fetch_raydium_pages(&agent, "standard", pages, &mut pools)?;
    let reserves = fetch_kamino_reserves(&agent)?;
    if pools.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: "venue APIs returned no pools".into(),
        }));
    }
    if reserves.is_empty() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: "Kamino API returned no reserves".into(),
        }));
    }
    let body = json!({
        "coverage": {
            "complete": true,
            "cluster": "mainnet-beta",
            "pagination": "all pages fetched until the upstream API reports an empty page or hasNextPage=false",
            "configured_max_pages": if max_pages == 0 { Value::Null } else { json!(max_pages) }
        },
        "generated_at_unix_seconds": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default(),
        "pools": pools.iter().map(|pool| json!({
            "key": pool.key.to_string(),
            "mint_x": pool.mint_x.to_string(),
            "mint_y": pool.mint_y.to_string(),
            "dex": pool.dex,
            "rank": pool.rank.to_string(),
        })).collect::<Vec<_>>(),
        "reserves": reserves.iter().map(|reserve| json!({
            "key": reserve.key.to_string(),
            "mint": reserve.mint.to_string(),
        })).collect::<Vec<_>>(),
    });
    if let Some(parent) = Path::new(path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|err| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: format!("failed to create inventory directory: {err}"),
            })
        })?;
    }
    fs::write(
        path,
        serde_json::to_vec_pretty(&body).map_err(|err| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: format!("failed to encode inventory: {err}"),
            })
        })?,
    )
    .map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("failed to write {path}: {err}"),
        })
    })?;
    tracing::info!(
        path,
        pools = pools.len(),
        reserves = reserves.len(),
        pages,
        "wrote discovery inventory"
    );
    Ok(())
}

fn ordered_pair(left: Pubkey, right: Pubkey) -> (Pubkey, Pubkey) {
    if left < right {
        (left, right)
    } else {
        (right, left)
    }
}

fn reserves_by_mint(reserves: &[InventoryReserve]) -> HashMap<Pubkey, Vec<InventoryReserve>> {
    let mut ordered = reserves.to_vec();
    // Stable sort by mint only: callers may pre-order same-mint reserves by
    // fee and liquidity before applying a bounded candidate budget.
    ordered.sort_by_key(|reserve| reserve.mint);
    let mut out: HashMap<Pubkey, Vec<InventoryReserve>> = HashMap::new();
    for reserve in ordered {
        out.entry(reserve.mint).or_default().push(reserve);
    }
    out
}

fn push_loop(
    out: &mut Vec<TwoLegLoop>,
    seen: &mut HashSet<(Pubkey, Pubkey, Pubkey, Pubkey)>,
    reserve: &InventoryReserve,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    pool_a: &InventoryPool,
    pool_b: &InventoryPool,
) {
    if !seen.insert((reserve.key, loan_mint, pool_a.key, pool_b.key)) {
        return;
    }
    out.push(TwoLegLoop {
        flash_reserve: reserve.key,
        loan_mint,
        mid_mint,
        pool_a: pool_a.key,
        pool_a_dex: pool_a.dex.clone(),
        pool_b: pool_b.key,
        pool_b_dex: pool_b.dex.clone(),
    });
}

fn keep_most_liquid(mut pools: Vec<InventoryPool>, limit: usize) -> Vec<InventoryPool> {
    pools.sort_by(|a, b| {
        a.dex
            .cmp(&b.dex)
            .then(b.rank.cmp(&a.rank))
            .then(a.key.cmp(&b.key))
    });
    let mut kept = Vec::new();
    let mut per_dex: HashMap<String, usize> = HashMap::new();
    for pool in pools {
        let count = per_dex.entry(pool.dex.clone()).or_default();
        if *count < limit {
            *count += 1;
            kept.push(pool);
        }
    }
    kept.sort_by(|a, b| a.dex.cmp(&b.dex).then(a.key.cmp(&b.key)));
    kept
}

fn classify_dex(row: &Value) -> Option<String> {
    let hint = row["dex"].as_str().unwrap_or_default();
    if hint == "Meteora-DLMM"
        || hint == "DLMM-Pro"
        || hint == "DAMM-V1"
        || hint == "DAMM-V2"
        || hint == "Raydium-CLMM"
        || hint == "Raydium-CPMM"
        || hint == "Raydium-AMMv4"
        || hint == "Raydium-Stable"
        || hint == "Pump"
    {
        return Some(hint.to_string());
    }
    let program = row["program_id"]
        .as_str()
        .and_then(|raw| Pubkey::from_str(raw).ok())?;
    if program == MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID {
        Some("Meteora-DLMM".to_string())
    } else if program == RaydiumClmmAdapter::DEFAULT_PROGRAM_ID {
        Some("Raydium-CLMM".to_string())
    } else if program == RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID {
        Some("Raydium-CPMM".to_string())
    } else if program == AmmV4Adapter::DEFAULT_PROGRAM_ID {
        Some("Raydium-AMMv4".to_string())
    } else if program == StableAdapter::DEFAULT_PROGRAM_ID {
        Some("Raydium-Stable".to_string())
    } else if program == DlmmProAdapter::DEFAULT_PROGRAM_ID {
        Some("DLMM-Pro".to_string())
    } else if program == DammV1Adapter::DEFAULT_PROGRAM_ID {
        Some("DAMM-V1".to_string())
    } else if program == DammV2Adapter::DEFAULT_PROGRAM_ID {
        Some("DAMM-V2".to_string())
    } else if program == arb_pump::PUMP_PROGRAM_ID {
        Some("Pump".to_string())
    } else if hint == "Meteora-DLMM" {
        Some(hint.to_string())
    } else {
        None
    }
}

fn json_u128(value: &Value) -> u128 {
    if let Some(number) = value.as_u64() {
        return u128::from(number);
    }
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => return 0,
    };
    let digits: String = text.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

fn get_json(agent: &ureq::Agent, url: &str) -> ArbResult<Value> {
    let response = agent.get(url).call().map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("inventory request failed: {err}"),
        })
    })?;
    if !response.status().is_success() {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("inventory request status {}", response.status()),
        }));
    }
    response.into_body().read_json().map_err(|err| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("inventory response was not JSON: {err}"),
        })
    })
}

/// Parse one page of a Meteora-style venue API response into `out` and report
/// whether the page is terminal (empty, `hasNextPage=false`, or shorter than
/// `page_size`). Rows are always parsed before the terminal check so the
/// final page of a result set is never silently dropped.
fn process_meteora_page(
    body: &Value,
    dex: &str,
    page: u32,
    page_size: u32,
    out: &mut Vec<InventoryPool>,
) -> ArbResult<bool> {
    let rows = body["data"].as_array().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("{dex} page {page} did not contain a data array"),
        })
    })?;
    if rows.is_empty() {
        return Ok(true);
    }
    for row in rows {
        if row["is_blacklisted"].as_bool() == Some(true) {
            continue;
        }
        let Some(pool) = pool_from_meteora(row, dex) else {
            continue;
        };
        out.push(pool);
    }
    Ok(body["hasNextPage"].as_bool() == Some(false) || rows.len() < page_size as usize)
}

fn fetch_meteora_pages(
    agent: &ureq::Agent,
    base: &str,
    dex: &str,
    pages: u32,
    page_size: u32,
    out: &mut Vec<InventoryPool>,
) -> ArbResult<()> {
    let mut reached_terminal_page = false;
    for page in 1..=pages {
        let url = format!("{base}?page={page}&page_size={page_size}");
        // Never return a "successful" inventory after silently skipping a
        // failed page. Callers must retain the previous snapshot and report
        // incomplete discovery rather than presenting a partial universe.
        let body = get_json(agent, &url)?;
        if process_meteora_page(&body, dex, page, page_size, out)? {
            reached_terminal_page = true;
            break;
        }
    }
    if !reached_terminal_page {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!(
                "{dex} page cap {pages} reached before pagination ended; increase max_pages or set it to 0 for exhaustive discovery"
            ),
        }));
    }
    Ok(())
}

fn pool_from_meteora(row: &Value, dex: &str) -> Option<InventoryPool> {
    let key = Pubkey::from_str(row["address"].as_str()?).ok()?;
    let mint_x = Pubkey::from_str(row["token_x"]["address"].as_str()?).ok()?;
    let mint_y = Pubkey::from_str(row["token_y"]["address"].as_str()?).ok()?;
    if mint_x == mint_y {
        return None;
    }
    Some(InventoryPool {
        key,
        mint_x,
        mint_y,
        dex: dex.to_string(),
        rank: json_u128(&row["tvl"]),
    })
}

fn fetch_raydium_pages(
    agent: &ureq::Agent,
    pool_type: &str,
    pages: u32,
    out: &mut Vec<InventoryPool>,
) -> ArbResult<()> {
    let mut reached_terminal_page = false;
    for page in 1..=pages {
        let url = format!(
            "https://api-v3.raydium.io/pools/info/list?poolType={pool_type}&poolSortField=liquidity&sortType=desc&pageSize=100&page={page}"
        );
        // Pagination failures and a configured page cap reached before the
        // upstream terminal marker are fatal; never export truncated coverage.
        let body = get_json(agent, &url)?;
        let rows = body["data"]["data"].as_array().ok_or_else(|| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: format!("Raydium {pool_type} page {page} did not contain data.data"),
            })
        })?;
        if rows.is_empty() {
            reached_terminal_page = true;
            break;
        }
        for row in rows {
            if let Some(pool) = pool_from_raydium(row) {
                out.push(pool);
            }
        }
        if body["data"]["hasNextPage"].as_bool() == Some(false) || rows.len() < 100 {
            reached_terminal_page = true;
            break;
        }
    }
    if !reached_terminal_page {
        return Err(ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!(
                "Raydium {pool_type} page cap {pages} reached before hasNextPage=false; increase max_pages or set it to 0 for exhaustive discovery"
            ),
        }));
    }
    Ok(())
}

fn pool_from_raydium(row: &Value) -> Option<InventoryPool> {
    let key = Pubkey::from_str(row["id"].as_str()?).ok()?;
    let program = Pubkey::from_str(row["programId"].as_str()?).ok()?;
    let mint_x = Pubkey::from_str(row["mintA"]["address"].as_str()?).ok()?;
    let mint_y = Pubkey::from_str(row["mintB"]["address"].as_str()?).ok()?;
    if mint_x == mint_y {
        return None;
    }
    let dex = if program == RaydiumClmmAdapter::DEFAULT_PROGRAM_ID {
        "Raydium-CLMM"
    } else if program == RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID {
        "Raydium-CPMM"
    } else {
        return None;
    };
    Some(InventoryPool {
        key,
        mint_x,
        mint_y,
        dex: dex.to_string(),
        rank: json_u128(&row["tvl"]),
    })
}

fn fetch_kamino_reserves(agent: &ureq::Agent) -> ArbResult<Vec<InventoryReserve>> {
    let markets = get_json(
        agent,
        "https://api.kamino.finance/v2/kamino-market?env=mainnet-beta",
    )?;
    let rows = markets
        .as_array()
        .or_else(|| markets["data"].as_array())
        .ok_or_else(|| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: "Kamino market list was not an array".into(),
            })
        })?;
    let mut reserves: Vec<(u128, InventoryReserve)> = Vec::new();
    let mut seen = HashSet::new();
    for (market_index, market) in rows.iter().enumerate() {
        let market_id = market["lendingMarket"].as_str().ok_or_else(|| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: format!("Kamino market row {market_index} has no lendingMarket address"),
            })
        })?;
        let url = format!(
            "https://api.kamino.finance/kamino-market/{market_id}/reserves/metrics?env=mainnet-beta"
        );
        // Do not silently skip a market: fetch_and_write labels the inventory
        // complete, so every market discovered above must be represented or
        // the whole refresh fails and the previous inventory is retained.
        let body = get_json(agent, &url).map_err(|error| {
            ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: format!("failed to fetch Kamino reserves for market {market_id}: {error}"),
            })
        })?;
        let reserve_rows = body
            .as_array()
            .or_else(|| body["data"].as_array())
            .ok_or_else(|| {
                ArbError::Config(ConfigError::InvalidValue {
                    field: "DISCOVERY_INVENTORY_FILE",
                    reason: format!(
                        "Kamino reserve-metrics response for market {market_id} was not an array"
                    ),
                })
            })?;
        for (reserve_index, row) in reserve_rows.iter().enumerate() {
            let (key, mint) = (
                row["reserve"].as_str().ok_or_else(|| {
                    ArbError::Config(ConfigError::InvalidValue {
                        field: "DISCOVERY_INVENTORY_FILE",
                        reason: format!(
                            "Kamino reserve row {reserve_index} in market {market_id} has no reserve address"
                        ),
                    })
                })?,
                row["liquidityTokenMint"].as_str().ok_or_else(|| {
                    ArbError::Config(ConfigError::InvalidValue {
                        field: "DISCOVERY_INVENTORY_FILE",
                        reason: format!(
                            "Kamino reserve row {reserve_index} in market {market_id} has no liquidity token mint"
                        ),
                    })
                })?,
            );
            let (key, mint) = (
                Pubkey::from_str(key).map_err(|error| {
                    ArbError::Config(ConfigError::InvalidValue {
                        field: "DISCOVERY_INVENTORY_FILE",
                        reason: format!(
                            "Kamino reserve row {reserve_index} in market {market_id} has invalid reserve address: {error}"
                        ),
                    })
                })?,
                Pubkey::from_str(mint).map_err(|error| {
                    ArbError::Config(ConfigError::InvalidValue {
                        field: "DISCOVERY_INVENTORY_FILE",
                        reason: format!(
                            "Kamino reserve row {reserve_index} in market {market_id} has invalid liquidity token mint: {error}"
                        ),
                    })
                })?,
            );
            if seen.insert(key) {
                let liquidity_hint = json_u128(&row["totalSupplyUsd"])
                    .max(json_u128(&row["liquidityAvailableUsd"]))
                    .max(json_u128(&row["liquidityAvailable"]))
                    .max(json_u128(&row["liquidityToken"]));
                reserves.push((liquidity_hint, InventoryReserve { key, mint }));
            }
        }
    }
    reserves.sort_by_key(|(hint, reserve)| (Reverse(*hint), reserve.mint, reserve.key));
    Ok(reserves.into_iter().map(|(_, reserve)| reserve).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(key: Pubkey, mint_x: Pubkey, mint_y: Pubkey, dex: &str) -> InventoryPool {
        InventoryPool {
            key,
            mint_x,
            mint_y,
            dex: dex.to_string(),
            rank: 1,
        }
    }

    #[test]
    fn inventory_cluster_validation_accepts_matching_onchain_snapshot() {
        let raw = json!({
            "coverage": {"complete": true, "cluster": "devnet"},
            "pools": [],
            "reserves": []
        })
        .to_string();
        assert!(validate_inventory_cluster_json(&raw, Cluster::Devnet).is_ok());
    }

    #[test]
    fn inventory_cluster_validation_rejects_mainnet_snapshot_on_devnet() {
        let raw = json!({
            "coverage": {"complete": true, "cluster": "mainnet-beta"},
            "pools": [],
            "reserves": []
        })
        .to_string();
        assert!(validate_inventory_cluster_json(&raw, Cluster::Devnet).is_err());
    }

    #[test]
    fn inventory_cluster_validation_rejects_untagged_legacy_snapshot() {
        let raw = json!({"pools": [], "reserves": []}).to_string();
        assert!(validate_inventory_cluster_json(&raw, Cluster::MainnetBeta).is_err());
        assert!(validate_inventory_cluster_json(&raw, Cluster::Devnet).is_err());
    }

    #[test]
    fn automatic_inventory_api_fetch_fails_closed_off_mainnet() {
        let error = fetch_and_write("unused-inventory.json", 0, Cluster::Devnet);
        assert!(error.is_err());
    }

    fn meteora_row(address: Pubkey, mint_x: Pubkey, mint_y: Pubkey, blacklisted: bool) -> Value {
        json!({
            "address": address.to_string(),
            "token_x": {"address": mint_x.to_string()},
            "token_y": {"address": mint_y.to_string()},
            "tvl": "1000",
            "is_blacklisted": blacklisted,
        })
    }

    #[test]
    fn meteora_terminal_page_rows_are_kept() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let body = json!({
            "data": [
                meteora_row(Pubkey::new_unique(), mint_x, mint_y, false),
                meteora_row(Pubkey::new_unique(), mint_x, mint_y, false),
            ],
            "hasNextPage": false,
        });
        let mut out = Vec::new();
        let terminal = process_meteora_page(&body, "Meteora-DLMM", 1, 100, &mut out)
            .expect("terminal page parses");
        assert!(terminal, "hasNextPage=false must mark the page terminal");
        assert_eq!(
            out.len(),
            2,
            "rows on the terminal page must not be silently dropped"
        );
    }

    #[test]
    fn meteora_short_page_rows_are_kept() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let body = json!({
            "data": [meteora_row(Pubkey::new_unique(), mint_x, mint_y, false)],
            "hasNextPage": true,
        });
        let mut out = Vec::new();
        let terminal = process_meteora_page(&body, "Meteora-DLMM", 2, 100, &mut out)
            .expect("short page parses");
        assert!(
            terminal,
            "a short page is terminal even with hasNextPage=true"
        );
        assert_eq!(out.len(), 1, "short-page rows must be kept");
    }

    #[test]
    fn meteora_full_page_with_next_is_not_terminal() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let rows: Vec<Value> = (0..3)
            .map(|_| meteora_row(Pubkey::new_unique(), mint_x, mint_y, false))
            .collect();
        let body = json!({"data": rows, "hasNextPage": true});
        let mut out = Vec::new();
        let terminal =
            process_meteora_page(&body, "Meteora-DLMM", 1, 3, &mut out).expect("full page parses");
        assert!(
            !terminal,
            "a full page with hasNextPage=true is not terminal"
        );
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn meteora_empty_page_is_terminal_without_rows() {
        let body = json!({"data": [], "hasNextPage": true});
        let mut out = Vec::new();
        let terminal = process_meteora_page(&body, "Meteora-DLMM", 3, 100, &mut out)
            .expect("empty page parses");
        assert!(terminal, "an empty page is terminal");
        assert!(out.is_empty());
    }

    #[test]
    fn meteora_pagination_keeps_rows_from_every_page_including_the_last() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let page1_rows: Vec<Value> = (0..3)
            .map(|_| meteora_row(Pubkey::new_unique(), mint_x, mint_y, false))
            .collect();
        let page1 = json!({"data": page1_rows, "hasNextPage": true});
        let page2 = json!({
            "data": [
                meteora_row(Pubkey::new_unique(), mint_x, mint_y, false),
                meteora_row(Pubkey::new_unique(), mint_x, mint_y, true),
            ],
            "hasNextPage": false,
        });
        let mut out = Vec::new();
        let terminal1 =
            process_meteora_page(&page1, "Meteora-DLMM", 1, 3, &mut out).expect("page 1 parses");
        assert!(!terminal1);
        let terminal2 =
            process_meteora_page(&page2, "Meteora-DLMM", 2, 3, &mut out).expect("page 2 parses");
        assert!(terminal2);
        assert_eq!(
            out.len(),
            4,
            "all non-blacklisted rows across all pages must be kept, including the terminal page"
        );
    }

    #[test]
    fn meteora_page_without_data_array_is_an_error() {
        let body = json!({"hasNextPage": false});
        let mut out = Vec::new();
        assert!(process_meteora_page(&body, "Meteora-DLMM", 1, 100, &mut out).is_err());
    }

    #[test]
    fn classify_dex_falls_back_to_the_dlmm_program_id() {
        let row = json!({
            "program_id": MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID.to_string(),
        });
        assert_eq!(classify_dex(&row).as_deref(), Some("Meteora-DLMM"));
    }

    #[test]
    fn classify_dex_falls_back_to_the_damm_v1_program_id() {
        let row = json!({
            "program_id": DammV1Adapter::DEFAULT_PROGRAM_ID.to_string(),
        });
        assert_eq!(classify_dex(&row).as_deref(), Some("DAMM-V1"));
        let hinted = json!({"dex": "DAMM-V1"});
        assert_eq!(classify_dex(&hinted).as_deref(), Some("DAMM-V1"));
    }

    #[test]
    fn classify_dex_falls_back_to_the_dlmm_pro_program_id() {
        let row = json!({
            "program_id": DlmmProAdapter::DEFAULT_PROGRAM_ID.to_string(),
        });
        assert_eq!(classify_dex(&row).as_deref(), Some("DLMM-Pro"));
        let hinted = json!({"dex": "DLMM-Pro"});
        assert_eq!(classify_dex(&hinted).as_deref(), Some("DLMM-Pro"));
    }

    #[test]
    fn classify_dex_falls_back_to_the_raydium_amm_v4_program_id() {
        let row = json!({
            "program_id": AmmV4Adapter::DEFAULT_PROGRAM_ID.to_string(),
        });
        assert_eq!(classify_dex(&row).as_deref(), Some("Raydium-AMMv4"));
        let hinted = json!({"dex": "Raydium-AMMv4"});
        assert_eq!(classify_dex(&hinted).as_deref(), Some("Raydium-AMMv4"));
    }

    #[test]
    fn classify_dex_falls_back_to_the_raydium_stable_program_id() {
        let row = json!({
            "program_id": StableAdapter::DEFAULT_PROGRAM_ID.to_string(),
        });
        assert_eq!(classify_dex(&row).as_deref(), Some("Raydium-Stable"));
        let hinted = json!({"dex": "Raydium-Stable"});
        assert_eq!(classify_dex(&hinted).as_deref(), Some("Raydium-Stable"));
    }

    #[test]
    fn classify_dex_rejects_an_unknown_program_id() {
        let row = json!({"program_id": Pubkey::new_unique().to_string()});
        assert_eq!(classify_dex(&row), None);
    }

    #[test]
    fn classify_dex_prefers_an_explicit_dex_hint() {
        let row = json!({
            "dex": "DAMM-V2",
            "program_id": MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID.to_string(),
        });
        assert_eq!(classify_dex(&row).as_deref(), Some("DAMM-V2"));
    }

    #[test]
    fn one_pair_and_one_reserve_keeps_both_directions() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let pool_a = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
        let pool_b = pool(Pubkey::new_unique(), mint_y, mint_x, "Raydium-CLMM");
        let reserve = InventoryReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let pools = [pool_a.clone(), pool_b.clone()];
        let reserves = [reserve];
        let loops = two_leg_loops(&pools, &reserves);
        assert_eq!(loops.len(), 2);
        assert!(loops.iter().any(|loop_def| {
            loop_def.loan_mint == mint_x
                && loop_def.pool_a == pool_a.key
                && loop_def.pool_b == pool_b.key
        }));
        assert!(loops.iter().any(|loop_def| {
            loop_def.loan_mint == mint_x
                && loop_def.pool_a == pool_b.key
                && loop_def.pool_b == pool_a.key
        }));
    }

    #[test]
    fn two_leg_generation_keeps_every_distinct_reserve_for_the_same_loan_mint() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let pool_a = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
        let pool_b = pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM");
        let reserve_a = InventoryReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let reserve_b = InventoryReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };

        let loops = two_leg_loops(&[pool_a, pool_b], &[reserve_a.clone(), reserve_b.clone()]);

        assert_eq!(
            loops.len(),
            4,
            "two pool directions for each Reserve must be retained"
        );
        for reserve in [&reserve_a, &reserve_b] {
            let reserve_loops = loops
                .iter()
                .filter(|loop_def| loop_def.flash_reserve == reserve.key)
                .count();
            assert_eq!(reserve_loops, 2);
        }
    }

    #[test]
    fn bounded_two_leg_generation_stops_early_and_prioritizes_liquidity() {
        let low_loan = Pubkey::new_unique();
        let low_mid = Pubkey::new_unique();
        let high_loan = Pubkey::new_unique();
        let high_mid = Pubkey::new_unique();

        let mut low_a = pool(Pubkey::new_unique(), low_loan, low_mid, "Meteora-DLMM");
        low_a.rank = 10;
        let mut low_b = pool(Pubkey::new_unique(), low_loan, low_mid, "Raydium-CLMM");
        low_b.rank = 10;
        let mut high_a = pool(Pubkey::new_unique(), high_loan, high_mid, "Meteora-DLMM");
        high_a.rank = 1_000;
        let mut high_b = pool(Pubkey::new_unique(), high_loan, high_mid, "Raydium-CLMM");
        high_b.rank = 900;

        let high_a_key = high_a.key;
        let high_b_key = high_b.key;
        let reserves = [
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: low_loan,
            },
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: high_loan,
            },
        ];
        let loops = two_leg_loops_bounded(&[low_a, low_b, high_a, high_b], &reserves, 1);

        assert_eq!(loops.len(), 1);
        assert!(
            [loops[0].pool_a, loops[0].pool_b].contains(&high_a_key)
                && [loops[0].pool_a, loops[0].pool_b].contains(&high_b_key),
            "the highest aggregate-liquidity pair is emitted before lower-ranked groups"
        );
        assert!(two_leg_loops_bounded(&[], &reserves, 0).is_empty());
    }

    #[test]
    fn bottleneck_rank_demotes_pair_with_zero_liquidity_second_pool() {
        let dead_mint = Pubkey::new_unique();
        let liquid_mint = Pubkey::new_unique();
        let shared_loan = Pubkey::new_unique();

        let mut dead_hi = pool(Pubkey::new_unique(), dead_mint, shared_loan, "Meteora-DLMM");
        dead_hi.rank = 37_000_000;
        let mut dead_lo = pool(Pubkey::new_unique(), dead_mint, shared_loan, "Meteora-DLMM");
        dead_lo.rank = 0;

        let mut liq_a = pool(
            Pubkey::new_unique(),
            liquid_mint,
            shared_loan,
            "Meteora-DLMM",
        );
        liq_a.rank = 1_000;
        let mut liq_b = pool(
            Pubkey::new_unique(),
            liquid_mint,
            shared_loan,
            "Raydium-CLMM",
        );
        liq_b.rank = 900;

        let reserves = [InventoryReserve {
            key: Pubkey::new_unique(),
            mint: shared_loan,
        }];
        let loops = two_leg_loops_bounded(
            &[dead_hi, dead_lo, liq_a.clone(), liq_b.clone()],
            &reserves,
            1,
        );
        assert_eq!(loops.len(), 1);
        assert!([loops[0].pool_a, loops[0].pool_b].contains(&liq_a.key));
        assert!([loops[0].pool_a, loops[0].pool_b].contains(&liq_b.key));
    }

    #[test]
    fn inventory_json_is_not_prefix_cut() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let pools = (0..3)
            .map(|index| {
                json!({
                    "key": Pubkey::new_unique().to_string(),
                    "mint_x": mint_x.to_string(),
                    "mint_y": mint_y.to_string(),
                    "dex": if index == 0 { "Meteora-DLMM" } else { "Raydium-CLMM" },
                    "rank": index,
                })
            })
            .collect::<Vec<_>>();
        let reserve = json!({
            "key": Pubkey::new_unique().to_string(),
            "mint": mint_x.to_string(),
        });
        let raw = json!({ "pools": pools, "reserves": [reserve] }).to_string();
        let loops = loops_from_inventory_json(&raw, 200).expect("loops");
        assert!(
            loops.len() > 2,
            "both directions of every pool pair stay, got {}",
            loops.len()
        );
    }

    #[test]
    fn onchain_inventory_snapshot_round_trips_through_bot_parser() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let mut large_rank_pool = pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM");
        large_rank_pool.rank = u128::from(u64::MAX) + 7;
        let pools = vec![
            large_rank_pool,
            pool(Pubkey::new_unique(), mint_y, mint_x, "Raydium-CLMM"),
        ];
        let reserves = vec![InventoryReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        }];
        let raw =
            inventory_snapshot_value(&pools, &reserves, "devnet-onchain", "devnet").to_string();
        let (parsed_pools, parsed_reserves) = parse_inventory(&raw).expect("bot inventory schema");
        assert_eq!(parsed_pools, pools);
        assert_eq!(parsed_reserves, reserves);
    }

    #[test]
    fn zero_discovery_limits_mean_unlimited_pages_and_pools() {
        assert_eq!(clamp_pools_per_dex(0), usize::MAX);
        assert_eq!(clamp_pages(0), u32::MAX);
        assert_eq!(clamp_pools_per_dex(501), 501);
        assert_eq!(clamp_pages(21), 21);
    }

    #[test]
    fn zero_pool_cap_keeps_more_than_five_hundred_pools_per_dex() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let pools = (0..501)
            .map(|_| pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM"))
            .collect::<Vec<_>>();
        assert_eq!(select_route_universe(pools, 0).len(), 501);
    }

    #[test]
    fn route_universe_keeps_singleton_pairs_even_when_two_leg_pairs_exist() {
        let loan = Pubkey::new_unique();
        let mid = Pubkey::new_unique();
        let tail = Pubkey::new_unique();
        let pools = vec![
            pool(Pubkey::new_unique(), loan, mid, "Meteora-DLMM"),
            pool(Pubkey::new_unique(), mid, loan, "Raydium-CLMM"),
            pool(Pubkey::new_unique(), mid, tail, "Raydium-CPMM"),
        ];
        let reserve = InventoryReserve {
            key: Pubkey::new_unique(),
            mint: loan,
        };
        let two_leg = select_routable(pools.clone(), std::slice::from_ref(&reserve), 10);
        let full = select_route_universe(pools, 10);
        assert_eq!(two_leg.len(), 2);
        assert_eq!(full.len(), 3);
        assert!(full
            .iter()
            .any(|pool| pool.mint_x == mid && pool.mint_y == tail));
    }

    #[test]
    fn route_starts_keep_distinct_reserves_for_supported_mints_only() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let outside = Pubkey::new_unique();
        let pools = vec![pool(Pubkey::new_unique(), mint_x, mint_y, "Meteora-DLMM")];
        let reserves = vec![
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: mint_x,
            },
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: mint_x,
            },
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: outside,
            },
        ];
        let starts = select_route_starts(&pools, &reserves);
        assert_eq!(starts.len(), 2);
        assert!(starts.iter().all(|reserve| reserve.mint == mint_x));
    }

    #[test]
    fn route_starts_keep_wsol_price_anchors_without_a_wsol_pool() {
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let pools = vec![pool(Pubkey::new_unique(), mint_x, mint_y, "Raydium-CLMM")];
        let wsol_a = Pubkey::new_unique();
        let wsol_b = Pubkey::new_unique();
        let outside = Pubkey::new_unique();
        let reserves = vec![
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: mint_x,
            },
            InventoryReserve {
                key: wsol_a,
                mint: WSOL_MINT,
            },
            InventoryReserve {
                key: wsol_b,
                mint: WSOL_MINT,
            },
            InventoryReserve {
                key: Pubkey::new_unique(),
                mint: outside,
            },
        ];

        let starts = select_route_starts(&pools, &reserves);
        assert_eq!(starts.len(), 3);
        assert!(starts.iter().any(|reserve| reserve.key == wsol_a));
        assert!(starts.iter().any(|reserve| reserve.key == wsol_b));
        assert!(!starts.iter().any(|reserve| reserve.mint == outside));
    }

    fn reserve_snapshot(
        key: Pubkey,
        mint: Pubkey,
        available_amount: u64,
        price_updated_ts: u64,
        max_age_price_seconds: u64,
    ) -> AccountSnapshot {
        use klend_interface::state::{PodU128, Reserve};
        use spl_discriminator::SplDiscriminate;

        let mut reserve: Reserve = bytemuck::Zeroable::zeroed();
        reserve.liquidity.mint_pubkey = mint;
        reserve.liquidity.total_available_amount = available_amount;
        reserve.liquidity.market_price_sf = PodU128::from_primitive(1_000_000_000_000_000_000);
        reserve.liquidity.market_price_last_updated_ts = price_updated_ts;
        reserve.config.status = 0;
        reserve.config.token_info.max_age_price_seconds = max_age_price_seconds;
        reserve.config.fees.flash_loan_fee_sf = 11_529_215_046_069;

        let mut data = Vec::with_capacity(8 + std::mem::size_of::<Reserve>());
        data.extend_from_slice(Reserve::SPL_DISCRIMINATOR_SLICE);
        data.extend_from_slice(bytemuck::bytes_of(&reserve));
        AccountSnapshot {
            pubkey: key,
            owner: arb_config::pins::klend_program_id(),
            data: data.into(),
            slot: arb_types::Slot(100),
            write_version: arb_types::WriteVersion(1),
            provider: arb_types::ProviderId::new("test"),
            received_at_ns: arb_types::UnixTimestampNs(1),
        }
    }

    #[test]
    fn active_reserve_filter_drops_stale_isolated_and_prefers_fresh_liquid_reserve() {
        let now = 1_700_002_500i64;
        let usdc = Pubkey::new_unique();
        let stale_isolated_key = Pubkey::new_unique();
        let small_fresh_key = Pubkey::new_unique();
        let main_liquid_key = Pubkey::new_unique();
        let fresh_wsol_key = Pubkey::new_unique();

        let reserves = vec![
            InventoryReserve {
                key: stale_isolated_key,
                mint: usdc,
            },
            InventoryReserve {
                key: small_fresh_key,
                mint: usdc,
            },
            InventoryReserve {
                key: main_liquid_key,
                mint: usdc,
            },
            InventoryReserve {
                key: fresh_wsol_key,
                mint: WSOL_MINT,
            },
        ];

        let mut snapshots = HashMap::new();
        snapshots.insert(
            stale_isolated_key,
            reserve_snapshot(
                stale_isolated_key,
                usdc,
                999_999_999,
                (now - 2_147) as u64,
                180,
            ),
        );
        snapshots.insert(
            small_fresh_key,
            reserve_snapshot(small_fresh_key, usdc, 50_000, (now - 10) as u64, 180),
        );
        snapshots.insert(
            main_liquid_key,
            reserve_snapshot(main_liquid_key, usdc, 5_000_000_000, (now - 20) as u64, 180),
        );
        snapshots.insert(
            fresh_wsol_key,
            reserve_snapshot(
                fresh_wsol_key,
                WSOL_MINT,
                2_000_000_000,
                (now - 38) as u64,
                180,
            ),
        );

        let adapter = KaminoKlendAdapter::new(arb_config::pins::klend_program_id(), 0);
        let (active, summary) = filter_and_sort_active_reserves_from_snapshots(
            &reserves, &snapshots, now, 120, 2, &adapter,
        );
        assert_eq!(summary.stale_or_zero_price_rejected, 1);
        assert_eq!(summary.active_reserves, 3);
        assert!(!active.iter().any(|r| r.key == stale_isolated_key));

        let usdc_order: Vec<Pubkey> = active
            .iter()
            .filter(|r| r.mint == usdc)
            .map(|r| r.key)
            .collect();
        assert_eq!(usdc_order, vec![main_liquid_key, small_fresh_key]);

        let pool_a = pool(Pubkey::new_unique(), usdc, WSOL_MINT, "Meteora-DLMM");
        let pool_b = pool(Pubkey::new_unique(), usdc, WSOL_MINT, "Raydium-CLMM");
        let starts = select_route_starts(&[pool_a.clone(), pool_b.clone()], &active);
        let usdc_starts: Vec<Pubkey> = starts
            .iter()
            .filter(|r| r.mint == usdc)
            .map(|r| r.key)
            .collect();
        assert_eq!(usdc_starts, vec![main_liquid_key, small_fresh_key]);

        let loops = two_leg_loops_bounded(&[pool_a, pool_b], &active, 2);
        assert!(loops
            .iter()
            .filter(|l| l.loan_mint == usdc)
            .all(|l| l.flash_reserve == main_liquid_key));
    }
}
