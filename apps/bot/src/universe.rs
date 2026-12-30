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
/// Deepest pairs (by weaker-pool rank) are emitted first; cross-venue pairs
/// win ties. Nothing after this list is dropped for report size or an
/// exact-quote cap.
/// This compatibility API remains exhaustive for bot/bootstrap callers.
#[allow(dead_code)]
pub fn two_leg_loops(pools: &[InventoryPool], reserves: &[InventoryReserve]) -> Vec<TwoLegLoop> {
    two_leg_loops_bounded(pools, reserves, usize::MAX)
}

/// Bounded scanner candidate generation. Mint-pair groups and pools within each
/// group are visited by descending aggregate/liquidity rank; pairs within a
/// group are emitted by descending bottleneck depth (the weaker pool's rank),
/// then descending aggregate depth, with cross-venue pairs first only when
/// depth ties — so a bounded loop budget keeps the deepest pairs instead of
/// spending it on shallow cross-venue pairs. The limit applies during
/// combination enumeration, not after materializing the full Cartesian product.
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
            // Depth-first pair emission order for this group: bottleneck
            // (weaker-pool) rank desc, aggregate rank desc, cross-venue
            // before same-venue on ties, then index order for determinism.
            let mut pair_order: Vec<(usize, usize)> = Vec::new();
            for i in 0..group.len() {
                pair_order.extend(((i + 1)..group.len()).map(|j| (i, j)));
            }
            pair_order.sort_by(|&(i1, j1), &(i2, j2)| {
                let (a1, b1) = (group[i1], group[j1]);
                let (a2, b2) = (group[i2], group[j2]);
                b2.rank
                    .min(a2.rank)
                    .cmp(&b1.rank.min(a1.rank))
                    .then_with(|| {
                        b2.rank
                            .saturating_add(a2.rank)
                            .cmp(&b1.rank.saturating_add(a1.rank))
                    })
                    .then_with(|| (a2.dex != b2.dex).cmp(&(a1.dex != b1.dex)))
                    .then_with(|| i1.cmp(&i2))
                    .then_with(|| j1.cmp(&j2))
            });
            (pair, group, aggregate_rank, bottleneck_rank, pair_order)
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
        for ((mint_x, mint_y), group, _, _, pair_order) in &ordered_groups {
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
            for &(i, j) in pair_order {
                let a = group[i];
                let b = group[j];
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
    let filters = pool_scan_filters_from_env();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let mut pacer = DataApiPacer::new(page_cache_ttl_from_value(
        std::env::var("DISCOVERY_PAGE_CACHE_TTL_SECS")
            .ok()
            .as_deref(),
    ));
    let mut pools = Vec::new();
    // Optional sources: a failure is recorded and coverage is labeled
    // incomplete, but DLMM/Raydium/Kamino discovery still proceeds. DAMM v2
    // must never block the rest of the universe (it previously aborted the
    // whole refresh on any error, including a single HTTP 429).
    let mut source_failures: Vec<String> = Vec::new();
    // Per-source funnel accounting (serialized as coverage.source_funnel;
    // additive — all consumers key-lookup Value fields and ignore unknowns).
    let mut source_funnels: std::collections::BTreeMap<&'static str, SourceFunnel> =
        std::collections::BTreeMap::new();
    fetch_meteora_pages(
        &agent,
        "https://dlmm.datapi.meteora.ag/pools",
        "Meteora-DLMM",
        pages,
        100,
        &filters,
        &mut pools,
        &mut pacer,
        source_funnels.entry("Meteora-DLMM").or_default(),
    )?;
    if let Err(error) = fetch_meteora_pages(
        &agent,
        "https://damm-v2.datapi.meteora.ag/pools",
        "DAMM-V2",
        pages,
        100,
        &filters,
        &mut pools,
        &mut pacer,
        source_funnels.entry("DAMM-V2").or_default(),
    ) {
        tracing::warn!(%error, "DAMM-V2 inventory unavailable; continuing without it");
        if let Some(funnel) = source_funnels.get_mut("DAMM-V2") {
            funnel.error = Some(error.to_string());
        }
        source_failures.push(format!("DAMM-V2: {error}"));
    }
    if let Err(error) = fetch_meteora_pages(
        &agent,
        "https://dlmm-pro.datapi.meteora.ag/pools",
        "DLMM-Pro",
        pages,
        100,
        &filters,
        &mut pools,
        &mut pacer,
        source_funnels.entry("DLMM-Pro").or_default(),
    ) {
        tracing::warn!(%error, "DLMM-Pro inventory unavailable; continuing without it");
        if let Some(funnel) = source_funnels.get_mut("DLMM-Pro") {
            funnel.error = Some(error.to_string());
        }
        source_failures.push(format!("DLMM-Pro: {error}"));
    }
    if let Err(error) = fetch_damm_v1_pages(
        &agent,
        pages,
        &filters,
        &mut pools,
        &mut pacer,
        source_funnels.entry("DAMM-V1").or_default(),
    ) {
        tracing::warn!(%error, "DAMM-V1 inventory unavailable; continuing without it");
        if let Some(funnel) = source_funnels.get_mut("DAMM-V1") {
            funnel.error = Some(error.to_string());
        }
        source_failures.push(format!("DAMM-V1: {error}"));
    }
    fetch_raydium_all_pages(
        &agent,
        pages,
        &filters,
        &mut pools,
        &mut pacer,
        source_funnels.entry("Raydium").or_default(),
    )?;
    let reserves = fetch_kamino_reserves(&agent, &mut pacer)?;
    let (pools, final_dedupe_dropped) = dedupe_inventory_pools(pools);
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
    let source_funnel_json = Value::Object(
        source_funnels
            .iter()
            .map(|(source, funnel)| (source.to_string(), funnel.to_json()))
            .collect(),
    );
    let body = json!({
        "coverage": {
            "complete": source_failures.is_empty(),
            "source_failures": source_failures,
            "source_funnel": source_funnel_json,
            "filters": {
                "min_tvl_usd": filters.min_tvl_usd.to_string(),
                "min_volume_24h_usd": filters.min_volume_24h_usd.to_string(),
                "max_pool_fee_bps": filters.max_pool_fee_bps.to_string(),
            },
            "final_dedupe_dropped": final_dedupe_dropped,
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

/// Global pacing for venue discovery APIs.
///
/// The Meteora Data API (DAMM v2 included) allows 10 requests/second; all
/// `*.meteora.ag` hosts share one token bucket here so concurrent sources
/// cannot collectively exceed it. Per-host circuit breakers stop hammering
/// a failing source, successful pages are cached briefly, and transient
/// failures (429/5xx/transport) retry with exponential backoff + jitter,
/// honoring `Retry-After`. Before this, a single 429 aborted the whole
/// inventory refresh with no retry at all.
const METEORA_DATAPI_MAX_RPS: u64 = 10;
const BREAKER_FAILURE_THRESHOLD: u32 = 5;
const BREAKER_COOLDOWN: Duration = Duration::from_secs(30);
const GET_JSON_MAX_ATTEMPTS: u32 = 4;

/// Integer token bucket in milli-tokens (1000 per request), refilled
/// continuously at `rate_per_sec` requests/second. No floats.
struct RateBucket {
    tokens_milli: u64,
    rate_per_sec: u64,
    last_refill: std::time::Instant,
}

impl RateBucket {
    fn new(rate_per_sec: u64, now: std::time::Instant) -> Self {
        Self {
            tokens_milli: rate_per_sec.saturating_mul(1_000),
            rate_per_sec,
            last_refill: now,
        }
    }

    /// Ok(()) when a token was consumed; Err(wait) otherwise.
    fn try_acquire(&mut self, now: std::time::Instant) -> Result<(), Duration> {
        let capacity = self.rate_per_sec.saturating_mul(1_000);
        let elapsed_ms = u64::try_from(now.saturating_duration_since(self.last_refill).as_millis())
            .unwrap_or(u64::MAX);
        self.last_refill = now;
        let refill = elapsed_ms.saturating_mul(self.rate_per_sec);
        self.tokens_milli = self.tokens_milli.saturating_add(refill).min(capacity);
        if self.tokens_milli >= 1_000 {
            self.tokens_milli -= 1_000;
            return Ok(());
        }
        let deficit = 1_000 - self.tokens_milli;
        let wait_ms =
            deficit.saturating_add(self.rate_per_sec.saturating_sub(1)) / self.rate_per_sec.max(1);
        Err(Duration::from_millis(wait_ms.max(1)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakerState {
    Closed,
    Open { until: std::time::Instant },
    HalfOpen,
}

#[derive(Debug, Clone, Copy)]
struct HostBreaker {
    state: BreakerState,
    consecutive_failures: u32,
}

impl HostBreaker {
    fn allow(&mut self, now: std::time::Instant) -> bool {
        match self.state {
            BreakerState::Closed | BreakerState::HalfOpen => true,
            BreakerState::Open { until } => {
                if now >= until {
                    self.state = BreakerState::HalfOpen;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn record_success(&mut self) {
        self.state = BreakerState::Closed;
        self.consecutive_failures = 0;
    }

    fn record_failure(&mut self, now: std::time::Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= BREAKER_FAILURE_THRESHOLD {
            self.state = BreakerState::Open {
                until: now + BREAKER_COOLDOWN,
            };
        }
    }
}

fn page_cache_ttl_from_value(configured: Option<&str>) -> Duration {
    let secs = configured
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(300)
        .min(3_600);
    Duration::from_secs(secs)
}

struct DataApiPacer {
    bucket: RateBucket,
    breakers: HashMap<String, HostBreaker>,
    cache: HashMap<String, (std::time::Instant, Value)>,
    cache_ttl: Duration,
}

impl DataApiPacer {
    fn new(cache_ttl: Duration) -> Self {
        Self {
            bucket: RateBucket::new(METEORA_DATAPI_MAX_RPS, std::time::Instant::now()),
            breakers: HashMap::new(),
            cache: HashMap::new(),
            cache_ttl,
        }
    }

    fn host_of(url: &str) -> String {
        url.split("://")
            .nth(1)
            .unwrap_or(url)
            .split('/')
            .next()
            .unwrap_or_default()
            .split('@')
            .next_back()
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    fn rate_limited(url: &str) -> bool {
        Self::host_of(url).ends_with("meteora.ag")
    }

    fn try_acquire(&mut self, url: &str, now: std::time::Instant) -> Result<(), Duration> {
        if !Self::rate_limited(url) {
            return Ok(());
        }
        self.bucket.try_acquire(now)
    }

    fn breaker_allow(&mut self, host: &str, now: std::time::Instant) -> bool {
        self.breakers
            .entry(host.to_string())
            .or_insert(HostBreaker {
                state: BreakerState::Closed,
                consecutive_failures: 0,
            })
            .allow(now)
    }

    fn record_success(&mut self, host: &str) {
        if let Some(breaker) = self.breakers.get_mut(host) {
            breaker.record_success();
        }
    }

    fn record_failure(&mut self, host: &str, now: std::time::Instant) {
        self.breakers
            .entry(host.to_string())
            .or_insert(HostBreaker {
                state: BreakerState::Closed,
                consecutive_failures: 0,
            })
            .record_failure(now);
    }

    fn cache_get(&self, url: &str, now: std::time::Instant) -> Option<Value> {
        if self.cache_ttl.is_zero() {
            return None;
        }
        let (stored_at, value) = self.cache.get(url)?;
        if now.duration_since(*stored_at) <= self.cache_ttl {
            Some(value.clone())
        } else {
            None
        }
    }

    fn cache_put(&mut self, url: &str, value: Value, now: std::time::Instant) {
        if self.cache_ttl.is_zero() {
            return;
        }
        self.cache.insert(url.to_string(), (now, value));
    }
}

fn retryable_status(code: u16) -> bool {
    code == 429 || code >= 500
}

fn retry_backoff(attempt: u32, url: &str, retry_after: Option<Duration>) -> Duration {
    if let Some(retry_after) = retry_after {
        return retry_after.min(Duration::from_secs(60));
    }
    // Deterministic jitter (no RNG): FNV-style hash of URL + attempt, so
    // retries spread out across pages instead of synchronizing.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let jitter_ms = hash.wrapping_add(u64::from(attempt).wrapping_mul(7_919)) % 250;
    let base_ms = 250u64.saturating_mul(1u64 << attempt.min(5)).min(8_000);
    Duration::from_millis(base_ms.saturating_add(jitter_ms))
}

fn inventory_error(reason: String) -> ArbError {
    ArbError::Config(ConfigError::InvalidValue {
        field: "DISCOVERY_INVENTORY_FILE",
        reason,
    })
}

fn dedupe_inventory_pools(pools: Vec<InventoryPool>) -> (Vec<InventoryPool>, usize) {
    let mut seen: HashSet<(Pubkey, String)> = HashSet::new();
    let mut out = Vec::with_capacity(pools.len());
    let mut dropped = 0usize;
    for pool in pools {
        if seen.insert((pool.key, pool.dex.clone())) {
            out.push(pool);
        } else {
            dropped += 1;
        }
    }
    (out, dropped)
}

fn get_json(agent: &ureq::Agent, url: &str, pacer: &mut DataApiPacer) -> ArbResult<Value> {
    if let Some(cached) = pacer.cache_get(url, std::time::Instant::now()) {
        return Ok(cached);
    }
    let host = DataApiPacer::host_of(url);
    if !pacer.breaker_allow(&host, std::time::Instant::now()) {
        return Err(inventory_error(format!(
            "inventory circuit breaker open for host {host}; discovery source temporarily unavailable"
        )));
    }
    let mut last_error = String::new();
    for attempt in 0..GET_JSON_MAX_ATTEMPTS {
        loop {
            match pacer.try_acquire(url, std::time::Instant::now()) {
                Ok(()) => break,
                Err(wait) => std::thread::sleep(wait),
            }
        }
        let retry_after = |headers: &ureq::http::HeaderMap| {
            headers
                .get(ureq::http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|text| text.trim().parse::<u64>().ok())
                .map(Duration::from_secs)
        };
        match agent.get(url).call() {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    let parsed: Result<Value, ureq::Error> = response.into_body().read_json();
                    match parsed {
                        Ok(value) => {
                            pacer.record_success(&host);
                            pacer.cache_put(url, value.clone(), std::time::Instant::now());
                            return Ok(value);
                        }
                        Err(err) => {
                            last_error = format!("inventory response was not JSON: {err}");
                        }
                    }
                } else {
                    let code = status.as_u16();
                    let wait_hint = retry_after(response.headers());
                    last_error = format!("inventory request status {status}");
                    if !retryable_status(code) {
                        pacer.record_failure(&host, std::time::Instant::now());
                        return Err(inventory_error(last_error));
                    }
                    if attempt + 1 < GET_JSON_MAX_ATTEMPTS {
                        std::thread::sleep(retry_backoff(attempt, url, wait_hint));
                    }
                }
            }
            Err(ureq::Error::StatusCode(status)) => {
                let code = status;
                last_error = format!("inventory request status {status}");
                if !retryable_status(code) {
                    pacer.record_failure(&host, std::time::Instant::now());
                    return Err(inventory_error(last_error));
                }
                if attempt + 1 < GET_JSON_MAX_ATTEMPTS {
                    std::thread::sleep(retry_backoff(attempt, url, None));
                }
            }
            Err(err) => {
                last_error = format!("inventory request failed: {err}");
                if attempt + 1 < GET_JSON_MAX_ATTEMPTS {
                    std::thread::sleep(retry_backoff(attempt, url, None));
                }
            }
        }
    }
    pacer.record_failure(&host, std::time::Instant::now());
    Err(inventory_error(format!(
        "inventory request failed after {GET_JSON_MAX_ATTEMPTS} attempts: {last_error}"
    )))
}

fn process_meteora_page_counted(
    body: &Value,
    dex: &str,
    page: u32,
    page_size: u32,
    filters: &PoolScanFilters,
    out: &mut Vec<InventoryPool>,
    funnel: &mut SourceFunnel,
) -> ArbResult<bool> {
    let rows = body["data"].as_array().ok_or_else(|| {
        ArbError::Config(ConfigError::InvalidValue {
            field: "DISCOVERY_INVENTORY_FILE",
            reason: format!("{dex} page {page} did not contain a data array"),
        })
    })?;
    funnel.rows_fetched = funnel.rows_fetched.saturating_add(rows.len());
    if rows.is_empty() {
        return Ok(true);
    }
    for row in rows {
        if row["is_blacklisted"].as_bool() == Some(true) {
            funnel.reject("blacklisted");
            continue;
        }
        // DLMM-Pro rows carry `swap_enabled`; a disabled pool can never be
        // quoted, so it never enters the inventory. Rows without the field
        // (classic DLMM/DAMM-v2 payloads) are unaffected.
        if row["swap_enabled"].as_bool() == Some(false) {
            funnel.reject("swap_disabled");
            continue;
        }
        match pool_from_meteora_counted(row, dex, filters) {
            Ok(pool) => {
                funnel.parsed = funnel.parsed.saturating_add(1);
                out.push(pool);
            }
            Err(reason) => funnel.reject(reason),
        }
    }
    Ok(body["hasNextPage"].as_bool() == Some(false) || rows.len() < page_size as usize)
}

#[allow(clippy::too_many_arguments)] // venue walk inputs plus shared pacer
fn fetch_meteora_pages(
    agent: &ureq::Agent,
    base: &str,
    dex: &str,
    pages: u32,
    page_size: u32,
    filters: &PoolScanFilters,
    out: &mut Vec<InventoryPool>,
    pacer: &mut DataApiPacer,
    funnel: &mut SourceFunnel,
) -> ArbResult<()> {
    let mut reached_terminal_page = false;
    for page in 1..=pages {
        let url = format!("{base}?page={page}&page_size={page_size}");
        // Never return a "successful" inventory after silently skipping a
        // failed page. Callers must retain the previous snapshot and report
        // incomplete discovery rather than presenting a partial universe.
        let body = get_json(agent, &url, pacer)?;
        funnel.pages_fetched = funnel.pages_fetched.saturating_add(1);
        if process_meteora_page_counted(&body, dex, page, page_size, filters, out, funnel)? {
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

fn pool_from_meteora_counted(
    row: &Value,
    dex: &str,
    filters: &PoolScanFilters,
) -> Result<InventoryPool, &'static str> {
    let key = Pubkey::from_str(row["address"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let mint_x = Pubkey::from_str(row["token_x"]["address"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let mint_y = Pubkey::from_str(row["token_y"]["address"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    if mint_x == mint_y {
        return Err("identical_mints");
    }
    let tvl = json_decimal_scaled(&row["tvl"], 0);
    let volume_24h = optional_decimal_scaled(&row["volume"]["24h"], 0);
    if let Some(reason) = filter_reject_reason(tvl, volume_24h, None, filters) {
        return Err(reason);
    }
    Ok(InventoryPool {
        key,
        mint_x,
        mint_y,
        dex: dex.to_string(),
        rank: depth_rank(tvl.unwrap_or_default()),
    })
}

/// Configurable discovery-quality filters shared by every venue inventory
/// source (REST metadata only; exact quotes remain authoritative). The
/// defaults select DEEP pools: TVL >= $50,000 and 24h volume >= $5,000, pool
/// fee <= 250 bps. Rationale relative to the previous $2,000/$500 floors
/// (mirrored in `apps/bot/scripts/scan_multi.ps1` — update that script's
/// parameter defaults to match): a $2,000-TVL pool holds only ~$1,000 per
/// side when balanced, so even a $1,000 borrow moves its price ~50%+ and
/// cannot support a profitable flash-loan size after fees; $50,000 TVL
/// (~$25,000 per side balanced) absorbs a $5,000–$10,000 borrow at
/// 20–40% per-side depth, which is the smallest size at which post-fee
/// spreads routinely survive. The $5,000/day volume floor (10x the old
/// floor) keeps purely dormant pools out without excluding quiet-but-deep
/// majors whose TVL dwarfs the floor. Environment overrides (same names as
/// before): `SCAN_MIN_POOL_TVL_USD`, `SCAN_MIN_VOLUME_24H_USD`,
/// `SCAN_MAX_POOL_FEE_BPS`; setting a floor env var to `0` disables that
/// boundary, including the missing-TVL rejection below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolScanFilters {
    pub min_tvl_usd: u128,
    pub min_volume_24h_usd: u128,
    pub max_pool_fee_bps: u128,
}

impl Default for PoolScanFilters {
    fn default() -> Self {
        Self {
            min_tvl_usd: 50_000,
            min_volume_24h_usd: 5_000,
            max_pool_fee_bps: 250,
        }
    }
}

fn parse_env_u128(name: &str, default: u128) -> u128 {
    parse_env_u128_value(std::env::var(name).ok(), default)
}

/// Pure core of [`parse_env_u128`] so env-override semantics are unit-testable
/// without mutating process-global environment shared by parallel tests.
fn parse_env_u128_value(raw: Option<String>, default: u128) -> u128 {
    let Some(raw) = raw else {
        return default;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default;
    }
    // Accept plain integers and decimal strings; fractional dollars truncate.
    let whole = trimmed.split('.').next().unwrap_or_default();
    whole.parse::<u128>().unwrap_or(default)
}

pub fn pool_scan_filters_from_env() -> PoolScanFilters {
    let defaults = PoolScanFilters::default();
    PoolScanFilters {
        min_tvl_usd: parse_env_u128("SCAN_MIN_POOL_TVL_USD", defaults.min_tvl_usd),
        min_volume_24h_usd: parse_env_u128("SCAN_MIN_VOLUME_24H_USD", defaults.min_volume_24h_usd),
        max_pool_fee_bps: parse_env_u128("SCAN_MAX_POOL_FEE_BPS", defaults.max_pool_fee_bps),
    }
}

/// A present field below/above its configured boundary rejects the row.
/// TVL is the depth signal, so fail-closed applies to it specifically: when
/// a positive TVL floor is configured, a row with NO reported TVL is
/// rejected — unknown depth is not deep depth, and such rows also carry
/// rank 0 everywhere downstream. (Setting `SCAN_MIN_POOL_TVL_USD=0`
/// disables both the floor and this rejection.) Absent volume/fee fields
/// never reject: they are not depth signals, and some venue payloads omit
/// them for pools whose TVL is reported normally.
/// First-reject attribution for the shared economic floors, in the exact
/// check order `pool_passes_filters` has always applied. The discovery
/// funnel counts each row once, under its first rejecting reason.
fn filter_reject_reason(
    tvl_usd: Option<u128>,
    volume_24h_usd: Option<u128>,
    fee_bps: Option<u128>,
    filters: &PoolScanFilters,
) -> Option<&'static str> {
    if tvl_usd.is_none() && filters.min_tvl_usd > 0 {
        return Some("tvl_missing");
    }
    if tvl_usd.is_some_and(|tvl| tvl < filters.min_tvl_usd) {
        return Some("tvl_below_floor");
    }
    if volume_24h_usd.is_some_and(|volume| volume < filters.min_volume_24h_usd) {
        return Some("volume_below_floor");
    }
    if fee_bps.is_some_and(|fee| fee > filters.max_pool_fee_bps) {
        return Some("fee_above_cap");
    }
    None
}

#[cfg(test)]
fn pool_passes_filters(
    tvl_usd: Option<u128>,
    volume_24h_usd: Option<u128>,
    fee_bps: Option<u128>,
    filters: &PoolScanFilters,
) -> bool {
    filter_reject_reason(tvl_usd, volume_24h_usd, fee_bps, filters).is_none()
}

/// Per-source fetch funnel (Data-API inventory path). Invariant:
/// `rows_fetched == parsed + sum(rejected) + dedupe_dropped`, where
/// `parsed` counts pools pushed to the shared output (pre final dedupe)
/// and rejection attribution is first-reject in parser check order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SourceFunnel {
    pages_fetched: usize,
    rows_fetched: usize,
    parsed: usize,
    rejected: HashMap<&'static str, usize>,
    dedupe_dropped: usize,
    error: Option<String>,
}

impl SourceFunnel {
    fn reject(&mut self, reason: &'static str) {
        *self.rejected.entry(reason).or_default() += 1;
    }

    #[cfg(test)]
    fn invariant_holds(&self) -> bool {
        let rejected_total: usize = self.rejected.values().sum();
        self.rows_fetched
            == self
                .parsed
                .saturating_add(rejected_total)
                .saturating_add(self.dedupe_dropped)
    }

    fn to_json(&self) -> Value {
        json!({
            "pages_fetched": self.pages_fetched,
            "rows_fetched": self.rows_fetched,
            "parsed": self.parsed,
            "rejected": self.rejected,
            "rejected_total": self.rejected.values().sum::<usize>(),
            "dedupe_dropped": self.dedupe_dropped,
            "error": self.error,
        })
    }
}

/// Discovery-only ordering metadata (never a profit/sizing input): the pool's
/// reported TVL itself, i.e. depth in USD. Ranking is depth-first so every
/// downstream cap (`keep_most_liquid`, per-pair/per-route caps, bounded loop
/// budgets) retains the deepest pools when budgets bind. Volume deliberately
/// contributes nothing: the previous `TVL + min(volume, 4*TVL)` rank let a
/// shallow hyper-active pool (e.g. $30k TVL) outrank a pool 3x deeper
/// ($100k TVL), spending subscription/quote budget on pools that cannot
/// absorb profitable borrow sizes. Activity is still enforced as an
/// admission floor (`min_volume_24h_usd`), not as rank inflation. Missing
/// TVL maps to rank 0 = unknown depth, which sorts last at every cap.
fn depth_rank(tvl_usd: u128) -> u128 {
    tvl_usd
}

/// Parse a JSON number/string as an unsigned decimal scaled by
/// `10^scale_digits`, truncating extra fractional digits. Absent, negative,
/// or unparsable values yield `None` (the unit-aware helpers below map that
/// to "field not measured" rather than zero). Integer-only arithmetic; no
/// floating point is involved at any scale.
fn optional_decimal_scaled(value: &Value, scale_digits: u32) -> Option<u128> {
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    if text.is_empty() || text.starts_with('-') {
        return None;
    }
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (text.as_str(), ""),
    };
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    if !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let whole_value: u128 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let scale = 10u128.checked_pow(scale_digits)?;
    let mut scaled = whole_value.checked_mul(scale)?;
    if scale_digits > 0 && !fraction.is_empty() {
        let kept: String = fraction.chars().take(scale_digits as usize).collect();
        let mut fraction_value: u128 = kept.parse().ok()?;
        // Right-pad when the payload carries fewer digits than the scale.
        for _ in kept.len()..scale_digits as usize {
            fraction_value = fraction_value.checked_mul(10)?;
        }
        scaled = scaled.checked_add(fraction_value)?;
    }
    Some(scaled)
}

fn json_decimal_scaled(value: &Value, scale_digits: u32) -> Option<u128> {
    optional_decimal_scaled(value, scale_digits)
}

/// Raydium v3 `feeRate` normalization to bps. Payloads encode the fee either
/// as a fraction (<= 1, e.g. 0.0025) or as a bps-scale number (e.g. 25);
/// both describe the same quantity, so the filter compares like with like.
fn raydium_fee_bps(row: &Value) -> Option<u128> {
    let scaled = optional_decimal_scaled(&row["feeRate"], 4)?;
    if scaled <= 10_000 {
        Some(scaled)
    } else {
        Some(scaled / 10_000)
    }
}

fn fetch_damm_v1_pages(
    agent: &ureq::Agent,
    pages: u32,
    filters: &PoolScanFilters,
    out: &mut Vec<InventoryPool>,
    pacer: &mut DataApiPacer,
    funnel: &mut SourceFunnel,
) -> ArbResult<()> {
    // DAMM v1 search API: 0-indexed pages, fixed size 200, TVL descending.
    let mut seen: HashSet<Pubkey> = out.iter().map(|pool| pool.key).collect();
    for page in 0..pages {
        let url = format!(
            "https://damm-api.meteora.ag/pools/search?page={page}&size=200&sort_key=tvl&order_by=desc"
        );
        let body = get_json(agent, &url, pacer)?;
        funnel.pages_fetched = funnel.pages_fetched.saturating_add(1);
        let rows = body["data"]
            .as_array()
            .or_else(|| body["pools"].as_array())
            .or_else(|| body.as_array());
        let Some(rows) = rows else {
            return Err(ArbError::Config(ConfigError::InvalidValue {
                field: "DISCOVERY_INVENTORY_FILE",
                reason: format!("DAMM-V1 page {page} did not contain a pools array"),
            }));
        };
        funnel.rows_fetched = funnel.rows_fetched.saturating_add(rows.len());
        if rows.is_empty() {
            return Ok(());
        }
        for row in rows {
            match pool_from_damm_v1_counted_result(row, filters) {
                Ok(pool) => {
                    if seen.insert(pool.key) {
                        funnel.parsed = funnel.parsed.saturating_add(1);
                        out.push(pool);
                    } else {
                        funnel.dedupe_dropped = funnel.dedupe_dropped.saturating_add(1);
                    }
                }
                Err(reason) => funnel.reject(reason),
            }
        }
        if rows.len() < 200 {
            return Ok(());
        }
    }
    Err(ArbError::Config(ConfigError::InvalidValue {
        field: "DISCOVERY_INVENTORY_FILE",
        reason: format!(
            "DAMM-V1 page cap {pages} reached before a short page; increase max_pages or set it to 0 for exhaustive discovery"
        ),
    }))
}

#[cfg(test)]
fn pool_from_damm_v1_counted(row: &Value, filters: &PoolScanFilters) -> Option<InventoryPool> {
    pool_from_damm_v1_counted_result(row, filters).ok()
}

fn pool_from_damm_v1_counted_result(
    row: &Value,
    filters: &PoolScanFilters,
) -> Result<InventoryPool, &'static str> {
    // ConstantProduct DAMM v1 only: stable-curve pools are rejected by the
    // adapter at exact-quote time, so they never enter the inventory.
    if row["pool_type"]
        .as_str()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("stable"))
    {
        return Err("stable_curve");
    }
    let key = Pubkey::from_str(row["pool_address"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let mints = row["pool_token_mints"].as_array().ok_or("missing_fields")?;
    if mints.len() < 2 {
        return Err("missing_fields");
    }
    let mint_x = Pubkey::from_str(mints[0].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let mint_y = Pubkey::from_str(mints[1].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    if mint_x == mint_y {
        return Err("identical_mints");
    }
    let tvl = json_decimal_scaled(&row["pool_tvl"], 0);
    let volume = optional_decimal_scaled(&row["trading_volume"], 0);
    // `total_fee_pct` is a percentage: 2.5 (% ) == 250 bps, and the scaled
    // percent value (x10^4) therefore compares against `max_bps * 100`.
    let fee_within_cap = optional_decimal_scaled(&row["total_fee_pct"], 4)
        .map(|pct_scaled| pct_scaled <= filters.max_pool_fee_bps.saturating_mul(100))
        .unwrap_or(true);
    if !fee_within_cap {
        return Err("fee_above_cap");
    }
    if let Some(reason) = filter_reject_reason(tvl, volume, None, filters) {
        return Err(reason);
    }
    Ok(InventoryPool {
        key,
        mint_x,
        mint_y,
        dex: "DAMM-V1".to_string(),
        rank: depth_rank(tvl.unwrap_or_default()),
    })
}

fn fetch_raydium_all_pages(
    agent: &ureq::Agent,
    pages: u32,
    filters: &PoolScanFilters,
    out: &mut Vec<InventoryPool>,
    pacer: &mut DataApiPacer,
    funnel: &mut SourceFunnel,
) -> ArbResult<()> {
    // `poolType=all` under both sort orders, deduplicated by pool id: the
    // liquidity sort surfaces deep majors, the volume sort surfaces active
    // mid-cap pools whose TVL alone would rank below the page cutoff.
    let mut seen: HashSet<Pubkey> = out.iter().map(|pool| pool.key).collect();
    for pool_sort_field in ["liquidity", "volume24h"] {
        let mut reached_terminal_page = false;
        for page in 1..=pages {
            let url = format!(
                "https://api-v3.raydium.io/pools/info/list?poolType=all&poolSortField={pool_sort_field}&sortType=desc&pageSize=100&page={page}"
            );
            // Pagination failures and a configured page cap reached before the
            // upstream terminal marker are fatal; never export truncated coverage.
            let body = get_json(agent, &url, pacer)?;
            funnel.pages_fetched = funnel.pages_fetched.saturating_add(1);
            let rows = body["data"]["data"].as_array().ok_or_else(|| {
                ArbError::Config(ConfigError::InvalidValue {
                    field: "DISCOVERY_INVENTORY_FILE",
                    reason: format!(
                        "Raydium all/{pool_sort_field} page {page} did not contain data.data"
                    ),
                })
            })?;
            funnel.rows_fetched = funnel.rows_fetched.saturating_add(rows.len());
            if rows.is_empty() {
                reached_terminal_page = true;
                break;
            }
            for row in rows {
                match pool_from_raydium_counted_result(row, filters) {
                    Ok(pool) => {
                        if seen.insert(pool.key) {
                            funnel.parsed = funnel.parsed.saturating_add(1);
                            out.push(pool);
                        } else {
                            funnel.dedupe_dropped = funnel.dedupe_dropped.saturating_add(1);
                        }
                    }
                    Err(reason) => funnel.reject(reason),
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
                    "Raydium all/{pool_sort_field} page cap {pages} reached before hasNextPage=false; increase max_pages or set it to 0 for exhaustive discovery"
                ),
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
fn pool_from_raydium_counted(row: &Value, filters: &PoolScanFilters) -> Option<InventoryPool> {
    pool_from_raydium_counted_result(row, filters).ok()
}

fn pool_from_raydium_counted_result(
    row: &Value,
    filters: &PoolScanFilters,
) -> Result<InventoryPool, &'static str> {
    let key = Pubkey::from_str(row["id"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let program = Pubkey::from_str(row["programId"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let mint_x = Pubkey::from_str(row["mintA"]["address"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    let mint_y = Pubkey::from_str(row["mintB"]["address"].as_str().ok_or("missing_fields")?)
        .map_err(|_| "missing_fields")?;
    if mint_x == mint_y {
        return Err("identical_mints");
    }
    let dex = if program == RaydiumClmmAdapter::DEFAULT_PROGRAM_ID {
        "Raydium-CLMM"
    } else if program == RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID {
        "Raydium-CPMM"
    } else if program == AmmV4Adapter::DEFAULT_PROGRAM_ID {
        "Raydium-AMMv4"
    } else if program == StableAdapter::DEFAULT_PROGRAM_ID {
        "Raydium-Stable"
    } else {
        return Err("unsupported_program");
    };
    // AMM v4 / Stable adapters quote classic SPL mints only (fail-closed at
    // exact-quote time on Token-2022 owners), so Token-2022-mint pools on
    // those two programs are excluded at discovery. CLMM/CPMM adapters are
    // Token-2022 aware and keep their pools.
    if matches!(dex, "Raydium-AMMv4" | "Raydium-Stable") {
        let token_2022 = arb_config::pins::token_2022_program_id();
        let mint_a_is_2022 = row["mintA"]["programId"]
            .as_str()
            .and_then(|raw| Pubkey::from_str(raw).ok())
            == Some(token_2022);
        let mint_b_is_2022 = row["mintB"]["programId"]
            .as_str()
            .and_then(|raw| Pubkey::from_str(raw).ok())
            == Some(token_2022);
        if mint_a_is_2022 || mint_b_is_2022 {
            return Err("token2022_mint_classic_only");
        }
    }
    let tvl = json_decimal_scaled(&row["tvl"], 0);
    let volume_24h = optional_decimal_scaled(&row["day"]["volume"], 0);
    if let Some(reason) = filter_reject_reason(tvl, volume_24h, raydium_fee_bps(row), filters) {
        return Err(reason);
    }
    Ok(InventoryPool {
        key,
        mint_x,
        mint_y,
        dex: dex.to_string(),
        rank: depth_rank(tvl.unwrap_or_default()),
    })
}

fn fetch_kamino_reserves(
    agent: &ureq::Agent,
    pacer: &mut DataApiPacer,
) -> ArbResult<Vec<InventoryReserve>> {
    let markets = get_json(
        agent,
        "https://api.kamino.finance/v2/kamino-market?env=mainnet-beta",
        pacer,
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
        let body = get_json(agent, &url, pacer).map_err(|error| {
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

    fn no_filters() -> PoolScanFilters {
        PoolScanFilters {
            min_tvl_usd: 0,
            min_volume_24h_usd: 0,
            max_pool_fee_bps: u128::MAX,
        }
    }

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
        let terminal = process_meteora_page_counted(
            &body,
            "Meteora-DLMM",
            1,
            100,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default(),
        )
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
        let terminal = process_meteora_page_counted(
            &body,
            "Meteora-DLMM",
            2,
            100,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default(),
        )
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
        let terminal = process_meteora_page_counted(
            &body,
            "Meteora-DLMM",
            1,
            3,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default(),
        )
        .expect("full page parses");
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
        let terminal = process_meteora_page_counted(
            &body,
            "Meteora-DLMM",
            3,
            100,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default(),
        )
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
        let terminal1 = process_meteora_page_counted(
            &page1,
            "Meteora-DLMM",
            1,
            3,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default(),
        )
        .expect("page 1 parses");
        assert!(!terminal1);
        let terminal2 = process_meteora_page_counted(
            &page2,
            "Meteora-DLMM",
            2,
            3,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default(),
        )
        .expect("page 2 parses");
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
        assert!(process_meteora_page_counted(
            &body,
            "Meteora-DLMM",
            1,
            100,
            &no_filters(),
            &mut out,
            &mut SourceFunnel::default()
        )
        .is_err());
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
    fn raydium_pool_from_accepts_amm_v4_and_stable_and_skips_token_2022_on_them() {
        let filters = no_filters();
        let mk = |program: &str, mint_a_program: &str| {
            json!({
                "id": Pubkey::new_unique().to_string(),
                "programId": program,
                "mintA": {"address": Pubkey::new_unique().to_string(), "programId": mint_a_program},
                "mintB": {"address": Pubkey::new_unique().to_string(), "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"},
                "tvl": "10000",
                "day": {"volume": "10000"},
            })
        };
        let amm_v4 = pool_from_raydium_counted(
            &mk(
                &AmmV4Adapter::DEFAULT_PROGRAM_ID.to_string(),
                "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            ),
            &filters,
        )
        .expect("classic AMMv4 pool accepted");
        assert_eq!(amm_v4.dex, "Raydium-AMMv4");
        assert_eq!(amm_v4.rank, 10_000, "rank = tvl (depth only, no volume)");
        let stable = pool_from_raydium_counted(
            &mk(
                &StableAdapter::DEFAULT_PROGRAM_ID.to_string(),
                "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            ),
            &filters,
        )
        .expect("classic Stable pool accepted");
        assert_eq!(stable.dex, "Raydium-Stable");
        assert!(
            pool_from_raydium_counted(
                &mk(
                    &AmmV4Adapter::DEFAULT_PROGRAM_ID.to_string(),
                    "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
                ),
                &filters,
            )
            .is_none(),
            "Token-2022 mint on classic-only AMMv4 must be skipped"
        );
        assert!(
            pool_from_raydium_counted(
                &mk(
                    &RaydiumClmmAdapter::DEFAULT_PROGRAM_ID.to_string(),
                    "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
                ),
                &filters,
            )
            .is_some(),
            "Token-2022 mint on CLMM (Token-2022 aware adapter) is kept"
        );
    }

    #[test]
    fn raydium_pool_filters_apply_tvl_volume_and_fee_boundaries() {
        let filters = PoolScanFilters::default();
        let row = json!({
            "id": Pubkey::new_unique().to_string(),
            "programId": RaydiumClmmAdapter::DEFAULT_PROGRAM_ID.to_string(),
            "mintA": {"address": Pubkey::new_unique().to_string(), "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"},
            "mintB": {"address": Pubkey::new_unique().to_string(), "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"},
            "tvl": "100000",
            "day": {"volume": "10000"},
            "feeRate": 2500,
        });
        assert!(
            pool_from_raydium_counted(&row, &filters).is_none(),
            "2500 bps fee exceeds the 250 bps cap"
        );
        let mut cheap = row.clone();
        cheap["feeRate"] = json!(0.0025);
        assert!(
            pool_from_raydium_counted(&cheap, &filters).is_some(),
            "0.0025 fraction == 25 bps passes the cap"
        );
        let mut low_tvl = cheap.clone();
        low_tvl["tvl"] = json!("100");
        assert!(
            pool_from_raydium_counted(&low_tvl, &filters).is_none(),
            "tvl below the $50,000 deep-pool floor is filtered"
        );
    }

    #[test]
    fn damm_v1_pool_from_keeps_constant_product_and_applies_fee_cap() {
        let filters = PoolScanFilters::default();
        let row = json!({
            "pool_address": Pubkey::new_unique().to_string(),
            "pool_token_mints": [Pubkey::new_unique().to_string(), Pubkey::new_unique().to_string()],
            "pool_tvl": "60000",
            "trading_volume": "10000",
            "total_fee_pct": 0.25,
            "pool_type": "constantProduct",
        });
        let pool = pool_from_damm_v1_counted(&row, &filters).expect("CP DAMM-V1 pool accepted");
        assert_eq!(pool.dex, "DAMM-V1");
        assert_eq!(pool.rank, 60_000, "rank = tvl (depth only, no volume)");
        let mut stable = row.clone();
        stable["pool_type"] = json!("Stable");
        assert!(pool_from_damm_v1_counted(&stable, &filters).is_none());
        let mut pricey = row;
        pricey["total_fee_pct"] = json!(3.0);
        assert!(
            pool_from_damm_v1_counted(&pricey, &filters).is_none(),
            "3.0% == 300 bps exceeds the 250 bps cap"
        );
    }

    #[test]
    fn depth_rank_is_tvl_only_so_deeper_pools_always_outrank_active_shallow_ones() {
        // Under the old TVL + min(volume, 4*TVL) rank the $10k pool below
        // would have scored 50_000 and outranked the $40k pool's 40_000.
        // Depth-only ranking keeps the deeper pool first under every cap.
        assert_eq!(depth_rank(40_000), 40_000);
        assert!(depth_rank(40_000) > depth_rank(10_000));
        assert_eq!(depth_rank(0), 0, "missing TVL = unknown depth = rank 0");
    }

    #[test]
    fn deep_default_filters_reject_shallow_and_unknown_depth_pools() {
        let filters = PoolScanFilters::default();
        assert_eq!(filters.min_tvl_usd, 50_000);
        assert_eq!(filters.min_volume_24h_usd, 5_000);
        // (i) Shallow pools below the deep defaults are excluded, at and
        // below each boundary.
        assert!(!pool_passes_filters(
            Some(49_999),
            Some(10_000),
            None,
            &filters
        ));
        assert!(!pool_passes_filters(Some(2_000), Some(500), None, &filters));
        assert!(!pool_passes_filters(
            Some(50_000),
            Some(4_999),
            None,
            &filters
        ));
        assert!(pool_passes_filters(
            Some(50_000),
            Some(5_000),
            None,
            &filters
        ));
        // Unknown depth (no reported TVL) is not treated as deep.
        assert!(!pool_passes_filters(None, Some(10_000), None, &filters));
        assert!(!pool_passes_filters(None, None, None, &filters));
        // Absent volume is not a depth signal and still never rejects.
        assert!(pool_passes_filters(Some(50_000), None, None, &filters));
    }

    #[test]
    fn env_override_still_disables_or_lowers_the_deep_floors() {
        // (iii) Same env names/semantics as before, via the pure parser core:
        // explicit value wins, 0 disables, absent/garbage falls back.
        assert_eq!(parse_env_u128_value(Some("2000".into()), 50_000), 2_000);
        assert_eq!(parse_env_u128_value(Some("0".into()), 50_000), 0);
        assert_eq!(
            parse_env_u128_value(Some(" 75000.9 ".into()), 50_000),
            75_000
        );
        assert_eq!(parse_env_u128_value(None, 50_000), 50_000);
        assert_eq!(parse_env_u128_value(Some("garbage".into()), 50_000), 50_000);
        // With the floor overridden to 0, shallow and unknown-TVL rows pass
        // again exactly as the legacy configuration behaved.
        let legacy = PoolScanFilters {
            min_tvl_usd: parse_env_u128_value(Some("0".into()), 50_000),
            min_volume_24h_usd: parse_env_u128_value(Some("500".into()), 5_000),
            max_pool_fee_bps: 250,
        };
        assert!(pool_passes_filters(Some(2_000), Some(500), None, &legacy));
        assert!(pool_passes_filters(None, Some(500), None, &legacy));
    }

    #[test]
    fn route_universe_cap_keeps_deepest_pools_per_dex() {
        // (ii) Under a per-DEX cap the deepest pools survive, shallow ones
        // are cut — ranking is by depth_rank (TVL) descending.
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let mk = |rank: u128| InventoryPool {
            key: Pubkey::new_unique(),
            mint_x,
            mint_y,
            dex: "Meteora-DLMM".to_string(),
            rank,
        };
        let shallow = mk(10_000);
        let deepest = mk(500_000);
        let middle = mk(50_000);
        let selected =
            select_route_universe(vec![shallow.clone(), deepest.clone(), middle.clone()], 2);
        let keys: HashSet<Pubkey> = selected.iter().map(|p| p.key).collect();
        assert!(keys.contains(&deepest.key) && keys.contains(&middle.key));
        assert!(!keys.contains(&shallow.key), "shallow pool cut by the cap");
        assert_eq!(selected[0].key, deepest.key, "deepest pool first");
    }

    #[test]
    fn bounded_two_leg_loops_emit_deepest_pair_first_under_budget() {
        // (ii) Bottleneck depth beats the old cross-venue-first emission:
        // the deep same-venue pair (300k/200k) is emitted before shallow
        // cross-venue pairs involving the 100k pool, so a 2-loop budget
        // retains the deepest pair.
        let mint_x = Pubkey::new_unique();
        let mint_y = Pubkey::new_unique();
        let mk = |dex: &str, rank: u128| InventoryPool {
            key: Pubkey::new_unique(),
            mint_x,
            mint_y,
            dex: dex.to_string(),
            rank,
        };
        let deep_a = mk("Raydium-CLMM", 300_000);
        let deep_b = mk("Raydium-CLMM", 200_000);
        let shallow = mk("Meteora-DLMM", 100_000);
        let reserve = InventoryReserve {
            key: Pubkey::new_unique(),
            mint: mint_x,
        };
        let loops = two_leg_loops_bounded(
            &[shallow.clone(), deep_b.clone(), deep_a.clone()],
            &[reserve],
            2,
        );
        assert_eq!(loops.len(), 2);
        let mut pair: Vec<Pubkey> = vec![loops[0].pool_a, loops[0].pool_b];
        pair.sort();
        let mut expected = vec![deep_a.key, deep_b.key];
        expected.sort();
        assert_eq!(pair, expected, "deepest pair emitted first under budget");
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

    #[test]
    fn rate_bucket_enforces_ten_rps_and_refills() {
        let start = std::time::Instant::now();
        let mut bucket = RateBucket::new(10, start);
        for _ in 0..10 {
            assert!(bucket.try_acquire(start).is_ok());
        }
        // 11th request at the same instant must wait ~100ms for a token.
        let wait = bucket.try_acquire(start).expect_err("bucket must be empty");
        assert!(wait >= Duration::from_millis(50) && wait <= Duration::from_millis(150));
        // After 250ms, at least two fresh tokens are available.
        let later = start + Duration::from_millis(250);
        assert!(bucket.try_acquire(later).is_ok());
        assert!(bucket.try_acquire(later).is_ok());
    }

    #[test]
    fn circuit_breaker_opens_after_threshold_and_half_opens_after_cooldown() {
        let start = std::time::Instant::now();
        let mut breaker = HostBreaker {
            state: BreakerState::Closed,
            consecutive_failures: 0,
        };
        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            assert!(breaker.allow(start));
            breaker.record_failure(start);
        }
        assert!(!breaker.allow(start), "breaker must open at threshold");
        let after_cooldown = start + BREAKER_COOLDOWN + Duration::from_millis(1);
        assert!(breaker.allow(after_cooldown), "half-open probe allowed");
        breaker.record_success();
        assert_eq!(breaker.consecutive_failures, 0);
        assert!(breaker.allow(after_cooldown));
    }

    #[test]
    fn pacer_cache_honors_ttl_and_disabled_mode() {
        let start = std::time::Instant::now();
        let mut pacer = DataApiPacer {
            bucket: RateBucket::new(10, start),
            breakers: HashMap::new(),
            cache: HashMap::new(),
            cache_ttl: Duration::from_secs(300),
        };
        let url = "https://damm-v2.datapi.meteora.ag/pools?page=1&page_size=100";
        assert!(pacer.cache_get(url, start).is_none());
        pacer.cache_put(url, json!({"data": []}), start);
        assert!(pacer
            .cache_get(url, start + Duration::from_secs(299))
            .is_some());
        assert!(pacer
            .cache_get(url, start + Duration::from_secs(301))
            .is_none());
        // TTL 0 disables the cache entirely.
        assert_eq!(page_cache_ttl_from_value(Some("0")), Duration::ZERO);
        assert_eq!(
            page_cache_ttl_from_value(Some("bogus")),
            Duration::from_secs(300)
        );
        assert_eq!(
            page_cache_ttl_from_value(Some("99999")),
            Duration::from_secs(3_600)
        );
    }

    #[test]
    fn pacer_limits_only_meteora_hosts() {
        assert!(DataApiPacer::rate_limited(
            "https://damm-v2.datapi.meteora.ag/pools"
        ));
        assert!(DataApiPacer::rate_limited(
            "https://dlmm.datapi.meteora.ag/pools"
        ));
        assert!(!DataApiPacer::rate_limited(
            "https://api-v3.raydium.io/pools/info/list"
        ));
        assert!(!DataApiPacer::rate_limited(
            "https://api.kamino.finance/v2/kamino-market"
        ));
        assert_eq!(
            DataApiPacer::host_of("https://user:pass@damm-v2.datapi.meteora.ag:8443/pools"),
            "damm-v2.datapi.meteora.ag"
        );
    }

    #[test]
    fn retry_classification_and_backoff_bounds() {
        assert!(retryable_status(429));
        assert!(retryable_status(500));
        assert!(retryable_status(503));
        assert!(!retryable_status(404));
        assert!(!retryable_status(400));
        // Retry-After is honored but capped at 60s.
        assert_eq!(
            retry_backoff(0, "https://x.example/p", Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
        assert_eq!(
            retry_backoff(0, "https://x.example/p", Some(Duration::from_secs(600))),
            Duration::from_secs(60)
        );
        // Exponential base with deterministic jitter in [0,250ms).
        let first = retry_backoff(1, "https://x.example/p", None);
        let repeat = retry_backoff(1, "https://x.example/p", None);
        assert_eq!(first, repeat, "jitter must be deterministic");
        assert!(first >= Duration::from_millis(500) && first < Duration::from_millis(750));
        let later = retry_backoff(4, "https://x.example/p", None);
        assert!(later >= Duration::from_millis(4_000) && later < Duration::from_millis(4_250));
    }

    #[test]
    fn dedupe_inventory_pools_keeps_first_per_key_and_dex() {
        let key = Pubkey::new_from_array([7; 32]);
        let other = Pubkey::new_from_array([8; 32]);
        let pools = vec![
            pool(key, other, key, "DAMM-V2"),
            pool(key, other, key, "DAMM-V2"),
            pool(key, other, key, "Meteora-DLMM"),
            pool(other, key, key, "DAMM-V2"),
        ];
        let (deduped, dropped) = dedupe_inventory_pools(pools);
        assert_eq!(deduped.len(), 3);
        assert_eq!(dropped, 1);
        assert_eq!(deduped[0].dex, "DAMM-V2");
        assert_eq!(deduped[1].dex, "Meteora-DLMM");
    }

    #[test]
    fn filter_reject_reason_attributes_first_reject_in_order() {
        let filters = PoolScanFilters::default();
        // TVL missing beats everything.
        assert_eq!(
            filter_reject_reason(None, Some(0), Some(9_999), &filters),
            Some("tvl_missing")
        );
        assert_eq!(
            filter_reject_reason(Some(1), Some(0), Some(9_999), &filters),
            Some("tvl_below_floor")
        );
        assert_eq!(
            filter_reject_reason(Some(50_000), Some(0), Some(9_999), &filters),
            Some("volume_below_floor")
        );
        assert_eq!(
            filter_reject_reason(Some(50_000), Some(5_000), Some(251), &filters),
            Some("fee_above_cap")
        );
        assert_eq!(
            filter_reject_reason(Some(50_000), Some(5_000), Some(250), &filters),
            None
        );
        // Floors disabled (0): missing TVL passes.
        let open = PoolScanFilters {
            min_tvl_usd: 0,
            min_volume_24h_usd: 0,
            max_pool_fee_bps: u128::MAX,
        };
        assert_eq!(filter_reject_reason(None, None, None, &open), None);
    }

    #[test]
    fn meteora_page_funnel_invariant_holds() {
        // One row per rejection class + one kept row; funnel invariant
        // rows == parsed + rejected + dedupe must hold exactly.
        let key = Pubkey::new_from_array([9; 32]);
        let mint_x = Pubkey::new_from_array([10; 32]);
        let mint_y = Pubkey::new_from_array([11; 32]);
        let kept = json!({
            "address": key.to_string(),
            "token_x": {"address": mint_x.to_string()},
            "token_y": {"address": mint_y.to_string()},
            "tvl": "100000",
            "volume": {"24h": "10000"},
        });
        let blacklisted = json!({
            "address": Pubkey::new_unique().to_string(),
            "is_blacklisted": true,
        });
        let body = json!({
            "data": [kept, blacklisted],
            "hasNextPage": false,
        });
        let mut out = Vec::new();
        let mut funnel = SourceFunnel::default();
        let terminal = process_meteora_page_counted(
            &body,
            "Meteora-DLMM",
            1,
            100,
            &PoolScanFilters::default(),
            &mut out,
            &mut funnel,
        )
        .expect("page must process");
        assert!(terminal);
        assert_eq!(funnel.rows_fetched, 2);
        assert_eq!(funnel.parsed, 1);
        assert_eq!(funnel.rejected.get("blacklisted"), Some(&1));
        assert!(funnel.invariant_holds());
        assert_eq!(out.len(), 1);
    }
}
