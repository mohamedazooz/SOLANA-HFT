//! Curated target-market inventory refresh, 10-point on-chain & adapter
//! verification, and per-market 12-metric lifecycle funnel (Phase 4).
//!
//! Explicit, opt-in (`SCAN_CURATED_MARKETS=1` for funnel/filtering,
//! `SCAN_CURATED_REFRESH=1` for bounded live Data-API discovery + on-chain
//! verification). Normal shadow runs read the verified local inventory without
//! waiting on Data APIs.

use arb_pool_filter::majors;
use arb_protocol_interface::DexAdapter;
use arb_types::SwapForY;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use solana_pubkey::Pubkey;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::snapshot::fetch_snapshot_view;
use super::{Candidate, Pool};

/// One curated market: label, priority, and its two verified canonical mints.
#[derive(Debug, Clone, Copy)]
pub(super) struct CuratedMarket {
    pub(super) priority: &'static str,
    pub(super) label: &'static str,
    pub(super) mint_a: Pubkey,
    pub(super) mint_b: Pubkey,
}

/// The eight tasked target markets. `SOL` is wrapped SOL (`WSOL`).
/// Canonical mint addresses come exclusively from `arb_pool_filter::majors`.
pub(super) const CURATED_MARKETS: &[CuratedMarket] = &[
    CuratedMarket {
        priority: "P0",
        label: "SOL/USDC",
        mint_a: majors::WSOL.mint,
        mint_b: majors::USDC.mint,
    },
    CuratedMarket {
        priority: "P0",
        label: "SOL/USDT",
        mint_a: majors::WSOL.mint,
        mint_b: majors::USDT.mint,
    },
    CuratedMarket {
        priority: "P0",
        label: "JUP/SOL",
        mint_a: majors::JUP.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        priority: "P0",
        label: "WBTC/SOL",
        mint_a: majors::WBTC.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        priority: "P0",
        label: "ZEC/SOL",
        mint_a: majors::ZEC.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        priority: "P0",
        label: "WSOL/PUMP",
        mint_a: majors::WSOL.mint,
        mint_b: majors::PUMP.mint,
    },
    CuratedMarket {
        priority: "P1",
        label: "ANT/USDC",
        mint_a: majors::ANT.mint,
        mint_b: majors::USDC.mint,
    },
    CuratedMarket {
        priority: "P1",
        label: "NVDAx/SOL",
        mint_a: majors::NVDAX.mint,
        mint_b: majors::WSOL.mint,
    },
];

/// Bridge pairs needed to connect non-WSOL curated pairs (e.g. `ANT/USDC`)
/// into WSOL-only flash-loan cycles (`WSOL -> USDC -> ANT -> USDC -> WSOL` or
/// `WSOL -> ANT -> USDC -> WSOL`) when supported pools exist.
const CURATED_BRIDGE_PAIRS: &[(Pubkey, Pubkey)] = &[
    (majors::ANT.mint, majors::WSOL.mint),
    (majors::NVDAX.mint, majors::USDC.mint),
    (majors::ZEC.mint, majors::USDC.mint),
    (majors::JUP.mint, majors::USDC.mint),
    (majors::WBTC.mint, majors::USDC.mint),
    (majors::PUMP.mint, majors::USDC.mint),
];

pub(super) fn curated_markets_enabled() -> bool {
    env_flag("SCAN_CURATED_MARKETS")
}

pub(super) fn curated_refresh_enabled() -> bool {
    env_flag("SCAN_CURATED_REFRESH")
}

pub(super) fn curated_refresh_only_enabled() -> bool {
    env_flag("SCAN_CURATED_REFRESH_ONLY")
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn pair_eq(a1: Pubkey, b1: Pubkey, a2: Pubkey, b2: Pubkey) -> bool {
    (a1 == a2 && b1 == b2) || (a1 == b2 && b1 == a2)
}

fn pair_matches(market: &CuratedMarket, mint_x: Pubkey, mint_y: Pubkey) -> bool {
    pair_eq(market.mint_a, market.mint_b, mint_x, mint_y)
}

pub(super) fn market_label_for_pair(mint_x: Pubkey, mint_y: Pubkey) -> Option<&'static str> {
    CURATED_MARKETS
        .iter()
        .find(|market| pair_matches(market, mint_x, mint_y))
        .map(|market| market.label)
}

pub(super) fn is_curated_or_bridge_pair(mint_x: Pubkey, mint_y: Pubkey) -> bool {
    CURATED_MARKETS
        .iter()
        .any(|market| pair_matches(market, mint_x, mint_y))
        || CURATED_BRIDGE_PAIRS
            .iter()
            .any(|(a, b)| pair_eq(*a, *b, mint_x, mint_y))
}

/// Labels of priority markets that receive anti-starvation boost in curated mode.
pub(super) const PRIORITY_MARKET_LABELS: &[&str] = &["JUP/SOL", "WBTC/SOL", "ZEC/SOL", "WSOL/PUMP"];

pub(super) fn priority_market_pool_keys(pools: &[Pool]) -> HashSet<Pubkey> {
    let priority_markets: Vec<&CuratedMarket> = CURATED_MARKETS
        .iter()
        .filter(|market| PRIORITY_MARKET_LABELS.contains(&market.label))
        .collect();
    pools
        .iter()
        .filter(|pool| {
            priority_markets
                .iter()
                .any(|market| pair_matches(market, pool.mint_x, pool.mint_y))
        })
        .map(|pool| pool.key)
        .collect()
}

/// Pools belonging to the eight tasked markets (or bridge pairs needed for
/// WSOL-rooted multi-hop cycles like `WSOL -> USDC -> ANT -> USDC -> WSOL`).
pub(super) fn curated_pair_pools(pools: &[Pool]) -> Vec<Pool> {
    pools
        .iter()
        .filter(|pool| is_curated_or_bridge_pair(pool.mint_x, pool.mint_y))
        .cloned()
        .collect()
}

/// Program ID for a canonical scanner DEX label.
pub(super) fn program_id_for_dex(dex: &str) -> Option<Pubkey> {
    match dex {
        "Meteora-DLMM" => Some(arb_meteora_dlmm::MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID),
        "DAMM-V2" => Some(arb_config::pins::damm_program_id()),
        "DAMM-V1" => Some(arb_meteora_damm_v1::DammV1Adapter::DEFAULT_PROGRAM_ID),
        "DLMM-Pro" => Some(arb_meteora_dlmm_pro::DlmmProAdapter::DEFAULT_PROGRAM_ID),
        "Raydium-CLMM" => Some(arb_raydium::RaydiumClmmAdapter::DEFAULT_PROGRAM_ID),
        "Raydium-CPMM" => Some(arb_raydium::RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID),
        "Raydium-AMMv4" => Some(arb_raydium_amm_v4::AmmV4Adapter::DEFAULT_PROGRAM_ID),
        "Raydium-Stable" => Some(arb_raydium_stable::StableAdapter::DEFAULT_PROGRAM_ID),
        "Pump" => Some(arb_pump::PUMP_PROGRAM_ID),
        _ => None,
    }
}

/// Candidate pool discovered from a live source or loaded from inventory,
/// tagged with its discovery provenance before on-chain verification.
#[derive(Debug, Clone)]
pub(super) struct DiscoveredPoolRecord {
    pub(super) pool: Pool,
    pub(super) program_id: Pubkey,
    pub(super) discovery_source: String,
    pub(super) discovery_timestamp_utc: String,
}

/// Full 10-point on-chain verification & adapter support provenance for one
/// curated pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CuratedPoolProvenance {
    pub(super) market: String,
    pub(super) discovery_source: String,
    pub(super) discovery_timestamp: String,
    pub(super) observation_slot: u64,
    pub(super) pool_address: String,
    pub(super) program_id: String,
    pub(super) dex: String,
    pub(super) mint_a: String,
    pub(super) mint_b: String,
    pub(super) mint_a_program: Option<String>,
    pub(super) mint_b_program: Option<String>,
    pub(super) mint_a_decimals: Option<u8>,
    pub(super) mint_b_decimals: Option<u8>,
    pub(super) mint_a_extensions: Vec<String>,
    pub(super) mint_b_extensions: Vec<String>,
    pub(super) pool_initialized: bool,
    pub(super) required_accounts_present: bool,
    pub(super) has_nonzero_liquidity: bool,
    pub(super) validation_result: String,
    pub(super) adapter_support_result: String,
    pub(super) terminal_reason: String,
}

/// Deduplicate discovered pools by canonical `(pool_address, program_id)`.
/// When multiple sources discover the same pool, merge `discovery_source` labels
/// and keep the highest non-zero liquidity rank.
pub(super) fn dedupe_discovered_pools_by_identity(
    records: Vec<DiscoveredPoolRecord>,
) -> Vec<DiscoveredPoolRecord> {
    let mut by_identity: BTreeMap<(Pubkey, Pubkey), DiscoveredPoolRecord> = BTreeMap::new();
    for record in records {
        let id = (record.pool.key, record.program_id);
        match by_identity.get_mut(&id) {
            Some(existing) => {
                if !existing
                    .discovery_source
                    .split('+')
                    .any(|part| part == record.discovery_source)
                {
                    existing.discovery_source =
                        format!("{}+{}", existing.discovery_source, record.discovery_source);
                }
                if record.pool.rank > existing.pool.rank {
                    existing.pool.rank = record.pool.rank;
                }
            }
            None => {
                by_identity.insert(id, record);
            }
        }
    }
    by_identity.into_values().collect()
}

/// Decode Token-2022 TLV extension type names for provenance diagnostics.
/// Never weakens fail-closed mint checks — purely inspects the raw bytes.
pub(super) fn token2022_extension_names(owner: &Pubkey, data: &[u8]) -> Vec<String> {
    let token_2022 = arb_config::pins::token_2022_program_id();
    if *owner != token_2022 || data.len() <= 166 || data[165] != 1 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 166usize;
    while offset + 4 <= data.len() {
        let ext_type = u16::from_le_bytes([data[offset], data[offset + 1]]);
        let ext_len = u16::from_le_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if ext_type == 0 {
            break;
        }
        let name = match ext_type {
            1 => "TransferFeeConfig",
            2 => "TransferFeeAmount",
            3 => "MintCloseAuthority",
            4 => "ConfidentialTransferMint",
            5 => "ConfidentialTransferAccount",
            6 => "DefaultAccountState",
            7 => "ImmutableOwner",
            8 => "MemoTransfer",
            9 => "NonTransferable",
            10 => "InterestBearingConfig",
            11 => "CpiGuard",
            12 => "PermanentDelegate",
            13 => "NonTransferableAccount",
            14 => "TransferHook",
            15 => "TransferHookAccount",
            16 => "ConfidentialTransferFeeConfig",
            17 => "ConfidentialTransferFeeAmount",
            18 => "MetadataPointer",
            19 => "TokenMetadata",
            20 => "GroupPointer",
            21 => "TokenGroup",
            22 => "GroupMemberPointer",
            23 => "TokenGroupMember",
            24 => "ConfidentialMintBurn",
            25 => "ScaledUiAmount",
            26 => "Pausable",
            27 => "PausableAccount",
            _ => "UnknownExtension",
        };
        out.push(if name == "UnknownExtension" {
            format!("UnknownExtension({ext_type})")
        } else {
            name.to_string()
        });
        let Some(next) = offset.checked_add(4).and_then(|v| v.checked_add(ext_len)) else {
            break;
        };
        offset = next;
    }
    out
}

fn unix_timestamp_iso_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

fn get_json_with_retry(agent: &ureq::Agent, url: &str) -> Result<Value, Box<dyn Error>> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        match agent
            .get(url)
            .header("User-Agent", "solana-hft-phase4-curated-refresh")
            .call()
        {
            Ok(resp) => {
                return Ok(resp.into_body().read_json()?);
            }
            Err(err) => {
                last_err = err.to_string();
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(250 * (attempt + 1)));
                }
            }
        }
    }
    Err(format!("GET {url} failed: {last_err}").into())
}

/// Bounded Data-API discovery for the eight target markets (plus WSOL/USDC
/// bridge pairs touching target mints) across Meteora DLMM Data API and
/// Raydium API-v3. Discovered rows are NEVER trusted directly — they must
/// pass the 10-point on-chain verification and adapter check below.
fn discover_curated_pools_from_apis(
    max_dlmm_pages: u32,
    max_raydium_pages: u32,
) -> Result<Vec<DiscoveredPoolRecord>, Box<dyn Error>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let now_ts = unix_timestamp_iso_now();
    let mut records = Vec::new();

    // 1. Meteora DLMM Data API
    let dlmm_program = arb_meteora_dlmm::MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID;
    for page in 1..=max_dlmm_pages {
        let url = format!("https://dlmm.datapi.meteora.ag/pools?page={page}&page_size=100");
        let body = match get_json_with_retry(&agent, &url) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("Curated refresh: Meteora DLMM Data API page {page} failed: {err}");
                break;
            }
        };
        let rows = body
            .get("data")
            .and_then(Value::as_array)
            .or_else(|| body.get("pools").and_then(Value::as_array))
            .or_else(|| body.as_array())
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let Some(addr_str) = row
                .get("address")
                .or_else(|| row.get("pool_address"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(mint_x_str) = row
                .get("token_x")
                .and_then(|t| t.get("address"))
                .or_else(|| row.get("token_x_mint"))
                .or_else(|| row.get("mint_x"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(mint_y_str) = row
                .get("token_y")
                .and_then(|t| t.get("address"))
                .or_else(|| row.get("token_y_mint"))
                .or_else(|| row.get("mint_y"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let (Ok(key), Ok(mint_x), Ok(mint_y)) = (
                Pubkey::from_str(addr_str),
                Pubkey::from_str(mint_x_str),
                Pubkey::from_str(mint_y_str),
            ) else {
                continue;
            };
            if mint_x == mint_y || !is_curated_or_bridge_pair(mint_x, mint_y) {
                continue;
            }
            let tvl_rank = row
                .get("tvl")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| v as u128)
                .unwrap_or(1);
            records.push(DiscoveredPoolRecord {
                pool: Pool {
                    key,
                    mint_x,
                    mint_y,
                    dex: "Meteora-DLMM",
                    vault_x: Pubkey::default(),
                    vault_y: Pubkey::default(),
                    rank: tvl_rank,
                },
                program_id: dlmm_program,
                discovery_source: "meteora-dlmm-datapi".to_string(),
                discovery_timestamp_utc: now_ts.clone(),
            });
        }
        if rows.len() < 100 {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    // 2. Raydium API-v3 (liquidity + volume24h)
    for sort in ["liquidity", "volume24h"] {
        for page in 1..=max_raydium_pages {
            let url = format!(
                "https://api-v3.raydium.io/pools/info/list?poolType=all&poolSortField={sort}&sortType=desc&pageSize=100&page={page}"
            );
            let body = match get_json_with_retry(&agent, &url) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Curated refresh: Raydium API-v3 {sort} page {page} failed: {err}");
                    break;
                }
            };
            let rows = body
                .pointer("/data/data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                let (Some(id_s), Some(prog_s), Some(mx_s), Some(my_s)) = (
                    row.get("id").and_then(Value::as_str),
                    row.get("programId").and_then(Value::as_str),
                    row.pointer("/mintA/address").and_then(Value::as_str),
                    row.pointer("/mintB/address").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let (Ok(key), Ok(program_id), Ok(mint_x), Ok(mint_y)) = (
                    Pubkey::from_str(id_s),
                    Pubkey::from_str(prog_s),
                    Pubkey::from_str(mx_s),
                    Pubkey::from_str(my_s),
                ) else {
                    continue;
                };
                if mint_x == mint_y || !is_curated_or_bridge_pair(mint_x, mint_y) {
                    continue;
                }
                let dex: &'static str =
                    if program_id == arb_raydium::RaydiumClmmAdapter::DEFAULT_PROGRAM_ID {
                        "Raydium-CLMM"
                    } else if program_id == arb_raydium::RaydiumCpmmAdapter::DEFAULT_PROGRAM_ID {
                        "Raydium-CPMM"
                    } else if program_id == arb_raydium_amm_v4::AmmV4Adapter::DEFAULT_PROGRAM_ID {
                        "Raydium-AMMv4"
                    } else if program_id == arb_raydium_stable::StableAdapter::DEFAULT_PROGRAM_ID {
                        "Raydium-Stable"
                    } else {
                        continue;
                    };
                let tvl_rank = row
                    .get("tvl")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| v as u128)
                    .unwrap_or(1);
                records.push(DiscoveredPoolRecord {
                    pool: Pool {
                        key,
                        mint_x,
                        mint_y,
                        dex,
                        vault_x: Pubkey::default(),
                        vault_y: Pubkey::default(),
                        rank: tvl_rank,
                    },
                    program_id,
                    discovery_source: format!("raydium-api-v3-{sort}"),
                    discovery_timestamp_utc: now_ts.clone(),
                });
            }
            if body.pointer("/data/hasNextPage").and_then(Value::as_bool) == Some(false)
                || rows.len() < 100
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    Ok(records)
}

fn token_program_label(owner: &Pubkey) -> Option<&'static str> {
    if *owner == spl_token::ID {
        Some("SPL-Token")
    } else if *owner == arb_config::pins::token_2022_program_id() {
        Some("Token-2022")
    } else {
        None
    }
}

/// Perform 10-point on-chain verification + real adapter compatibility validation
/// on every curated/bridge pool record. Never weakens fail-closed checks or
/// skips adapter validation.
pub(super) fn verify_curated_pools_onchain(
    rpc_urls: &[String],
    records: &[DiscoveredPoolRecord],
    dex: &dyn DexAdapter,
) -> Result<(Vec<CuratedPoolProvenance>, Vec<Pool>), Box<dyn Error>> {
    if records.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let deduped = dedupe_discovered_pools_by_identity(records.to_vec());

    // Fetch pool accounts + mint accounts in bounded chunks via coherent
    // `fetch_snapshot_view` (fresh live Clock + RPC context slot).
    let mut keys: Vec<Pubkey> = Vec::with_capacity(deduped.len() * 3);
    for rec in &deduped {
        keys.push(rec.pool.key);
        keys.push(rec.pool.mint_x);
        keys.push(rec.pool.mint_y);
    }
    keys.sort_unstable();
    keys.dedup();

    let mut snapshots_by_key: HashMap<Pubkey, arb_types::AccountSnapshot> = HashMap::new();
    let mut observation_slot = 0u64;
    let mut latest_clock = arb_types::ClockContext {
        slot: arb_types::Slot(0),
        epoch: 0,
        unix_timestamp: 0,
    };
    for chunk in keys.chunks(80) {
        let view = fetch_snapshot_view(rpc_urls, chunk)?;
        if view.clock.slot.0 >= observation_slot {
            observation_slot = view.clock.slot.0;
            latest_clock = view.clock;
        }
        for key in chunk {
            if let Some(snap) = view.get(key) {
                snapshots_by_key.insert(*key, snap.clone());
            }
        }
    }

    // Discover required + optional accounts (bitmap extensions, vaults, bin/tick
    // arrays) in two bounded passes, mirroring `evaluation.rs`, so bitmap-extended
    // DLMM/CLMM pools are verified with their full dependency set.
    for _pass in 0..2 {
        let cur_view = arb_types::SnapshotView::new(latest_clock, snapshots_by_key.clone());
        let mut aux_keys: Vec<Pubkey> = Vec::new();
        for rec in &deduped {
            if cur_view.get(&rec.pool.key).is_none() {
                continue;
            }
            for dir in [SwapForY::X_TO_Y, SwapForY::Y_TO_X] {
                if let Ok(discovered) = dex.discover_account_keys(&rec.pool.key, &cur_view, dir) {
                    aux_keys.extend(discovered.required);
                    aux_keys.extend(discovered.optional);
                }
            }
        }
        aux_keys.sort_unstable();
        aux_keys.dedup();
        aux_keys.retain(|k| !snapshots_by_key.contains_key(k));
        if aux_keys.is_empty() {
            break;
        }
        for chunk in aux_keys.chunks(40) {
            match fetch_snapshot_view(rpc_urls, chunk) {
                Ok(view) => {
                    if view.clock.slot.0 >= observation_slot {
                        observation_slot = view.clock.slot.0;
                        latest_clock = view.clock;
                    }
                    for key in chunk {
                        if let Some(snap) = view.get(key) {
                            snapshots_by_key.insert(*key, snap.clone());
                        }
                    }
                }
                Err(err) => {
                    eprintln!(
                        "Curated verify aux chunk ({} keys) warning: {err}",
                        chunk.len()
                    );
                }
            }
        }
    }
    let full_view = arb_types::SnapshotView::new(latest_clock, snapshots_by_key);

    let mut provenance_list = Vec::with_capacity(deduped.len());
    let mut verified_supported_pools = Vec::new();

    for rec in deduped {
        let market_label = market_label_for_pair(rec.pool.mint_x, rec.pool.mint_y)
            .map(str::to_string)
            .unwrap_or_else(|| format!("bridge:{}:{}", rec.pool.mint_x, rec.pool.mint_y));
        let Some(pool_snap) = full_view.get(&rec.pool.key) else {
            provenance_list.push(CuratedPoolProvenance {
                market: market_label,
                discovery_source: rec.discovery_source,
                discovery_timestamp: rec.discovery_timestamp_utc,
                observation_slot,
                pool_address: rec.pool.key.to_string(),
                program_id: rec.program_id.to_string(),
                dex: rec.pool.dex.to_string(),
                mint_a: rec.pool.mint_x.to_string(),
                mint_b: rec.pool.mint_y.to_string(),
                mint_a_program: None,
                mint_b_program: None,
                mint_a_decimals: None,
                mint_b_decimals: None,
                mint_a_extensions: Vec::new(),
                mint_b_extensions: Vec::new(),
                pool_initialized: false,
                required_accounts_present: false,
                has_nonzero_liquidity: false,
                validation_result: "missing_accounts".to_string(),
                adapter_support_result: "unverified".to_string(),
                terminal_reason: "pool account missing on-chain".to_string(),
            });
            continue;
        };

        let owner_matches = pool_snap.owner == rec.program_id;
        let mint_a_snap = full_view.get(&rec.pool.mint_x);
        let mint_b_snap = full_view.get(&rec.pool.mint_y);
        let mint_a_program = mint_a_snap
            .and_then(|s| token_program_label(&s.owner))
            .map(str::to_string);
        let mint_b_program = mint_b_snap
            .and_then(|s| token_program_label(&s.owner))
            .map(str::to_string);
        let mint_a_decimals = mint_a_snap
            .filter(|s| s.data.len() >= 82 && s.data[45] == 1)
            .map(|s| s.data[44]);
        let mint_b_decimals = mint_b_snap
            .filter(|s| s.data.len() >= 82 && s.data[45] == 1)
            .map(|s| s.data[44]);
        let mint_a_extensions = mint_a_snap
            .map(|s| token2022_extension_names(&s.owner, &s.data))
            .unwrap_or_default();
        let mint_b_extensions = mint_b_snap
            .map(|s| token2022_extension_names(&s.owner, &s.data))
            .unwrap_or_default();

        if !owner_matches {
            provenance_list.push(CuratedPoolProvenance {
                market: market_label,
                discovery_source: rec.discovery_source,
                discovery_timestamp: rec.discovery_timestamp_utc,
                observation_slot: pool_snap.slot.0,
                pool_address: rec.pool.key.to_string(),
                program_id: rec.program_id.to_string(),
                dex: rec.pool.dex.to_string(),
                mint_a: rec.pool.mint_x.to_string(),
                mint_b: rec.pool.mint_y.to_string(),
                mint_a_program,
                mint_b_program,
                mint_a_decimals,
                mint_b_decimals,
                mint_a_extensions,
                mint_b_extensions,
                pool_initialized: false,
                required_accounts_present: false,
                has_nonzero_liquidity: false,
                validation_result: "unsupported_pool_configuration".to_string(),
                adapter_support_result: "unsupported_pool_configuration".to_string(),
                terminal_reason: format!(
                    "pool owner {} != expected program {}",
                    pool_snap.owner, rec.program_id
                ),
            });
            continue;
        }

        let decoded_pair = dex.pool_mints(&rec.pool.key, &full_view);
        let mints_match = match &decoded_pair {
            Ok(pair) => pair_eq(pair.x, pair.y, rec.pool.mint_x, rec.pool.mint_y),
            Err(_) => false,
        };
        let pool_initialized = decoded_pair.is_ok() && mints_match;

        let req_x = dex.discover_account_keys(&rec.pool.key, &full_view, SwapForY::X_TO_Y);
        let req_y = dex.discover_account_keys(&rec.pool.key, &full_view, SwapForY::Y_TO_X);
        let dir_present =
            |res: &Result<arb_protocol_interface::DiscoveredKeys, arb_errors::ArbError>| {
                res.as_ref()
                    .is_ok_and(|d| d.required.iter().all(|k| full_view.get(k).is_some()))
            };
        let required_accounts_present = dir_present(&req_x) || dir_present(&req_y);
        let req_keys_err = req_x.err().or_else(|| req_y.err());

        let has_nonzero_liquidity = dex
            .depth_profile(&rec.pool.key, &full_view, SwapForY::X_TO_Y)
            .is_some_and(|d| d.absorbable_input > 0 || d.first_step_depth > 0)
            || dex
                .depth_profile(&rec.pool.key, &full_view, SwapForY::Y_TO_X)
                .is_some_and(|d| d.absorbable_input > 0 || d.first_step_depth > 0);

        let mint_id_a = dex.mint_identity(&rec.pool.key, &full_view, &rec.pool.mint_x);
        let mint_id_b = dex.mint_identity(&rec.pool.key, &full_view, &rec.pool.mint_y);
        let hygiene_ok = mint_a_snap.is_some_and(|s| {
            super::discovery::classify_mint_for_dex(
                rec.pool.mint_x,
                &s.owner,
                &s.data,
                full_view.clock.epoch,
                rec.pool.dex,
                &[],
            )
            .is_ok_and(|c| c.is_supported())
        }) && mint_b_snap.is_some_and(|s| {
            super::discovery::classify_mint_for_dex(
                rec.pool.mint_y,
                &s.owner,
                &s.data,
                full_view.clock.epoch,
                rec.pool.dex,
                &[],
            )
            .is_ok_and(|c| c.is_supported())
        });

        let (validation_result, adapter_support_result, terminal_reason, supported) =
            if !pool_initialized {
                let reason = decoded_pair
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "decoded pool mints differ from discovery".to_string());
                (
                    "unsupported_pool_configuration",
                    "unsupported_pool_configuration",
                    reason,
                    false,
                )
            } else if mint_a_program.is_none()
                || mint_b_program.is_none()
                || mint_a_decimals.is_none()
                || mint_b_decimals.is_none()
            {
                (
                    "missing_accounts",
                    "unsupported_pool_configuration",
                    "mint account missing, uninitialized, or non-token owner".to_string(),
                    false,
                )
            } else if !required_accounts_present {
                let reason = req_keys_err.map(|e| e.to_string()).unwrap_or_else(|| {
                    "required pool/vault/oracle accounts missing on-chain".to_string()
                });
                ("missing_accounts", "missing_accounts", reason, false)
            } else if let Err(err) = mint_id_a.as_ref().and(mint_id_b.as_ref()) {
                (
                    "onchain_verified",
                    "unsupported_pool_configuration",
                    format!("adapter rejected mint/pool configuration: {err}"),
                    false,
                )
            } else if !hygiene_ok {
                (
                    "onchain_verified",
                    "unsupported_pool_configuration",
                    format!(
                        "Stage-0 Token-2022 hygiene rejected mint extension(s): mint_a={mint_a_extensions:?}, mint_b={mint_b_extensions:?}"
                    ),
                    false,
                )
            } else if !has_nonzero_liquidity {
                (
                    "onchain_verified",
                    "insufficient_liquidity",
                    "verified pool has zero absorbable depth in both swap directions".to_string(),
                    false,
                )
            } else {
                (
                    "onchain_verified",
                    "adapter_supported",
                    "passed 10-point on-chain and adapter verification".to_string(),
                    true,
                )
            };

        if supported {
            verified_supported_pools.push(rec.pool.clone());
        }
        provenance_list.push(CuratedPoolProvenance {
            market: market_label,
            discovery_source: rec.discovery_source,
            discovery_timestamp: rec.discovery_timestamp_utc,
            observation_slot: pool_snap.slot.0,
            pool_address: rec.pool.key.to_string(),
            program_id: rec.program_id.to_string(),
            dex: rec.pool.dex.to_string(),
            mint_a: rec.pool.mint_x.to_string(),
            mint_b: rec.pool.mint_y.to_string(),
            mint_a_program,
            mint_b_program,
            mint_a_decimals,
            mint_b_decimals,
            mint_a_extensions,
            mint_b_extensions,
            pool_initialized,
            required_accounts_present,
            has_nonzero_liquidity,
            validation_result: validation_result.to_string(),
            adapter_support_result: adapter_support_result.to_string(),
            terminal_reason,
        });
    }

    Ok((provenance_list, verified_supported_pools))
}

/// Explicit bounded curated inventory refresh (`SCAN_CURATED_REFRESH=1`):
/// queries Meteora DLMM Data API + Raydium API-v3, deduplicates against the
/// existing local `SCAN_INVENTORY_FILE`, performs 10-point on-chain & adapter
/// verification, writes updated operational inventory to `data/` (only adding
/// verified adapter-supported pools), and persists sanitized provenance to
/// `SCAN_CURATED_PROVENANCE_FILE` (or `artifacts/phase4-20261230/`).
pub(super) fn refresh_curated_inventory_if_requested(
    rpc_urls: &[String],
    dex: &dyn DexAdapter,
    existing_pools: &mut Vec<Pool>,
    existing_reserves: &[super::LoanReserve],
) -> Result<Option<Vec<CuratedPoolProvenance>>, Box<dyn Error>> {
    if !curated_refresh_enabled() {
        return Ok(None);
    }
    let dlmm_pages = std::env::var("SCAN_CURATED_REFRESH_DLMM_PAGES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(10)
        .clamp(1, 50);
    let raydium_pages = std::env::var("SCAN_CURATED_REFRESH_RAYDIUM_PAGES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(5)
        .clamp(1, 25);

    let now_ts = unix_timestamp_iso_now();
    let mut discovered = discover_curated_pools_from_apis(dlmm_pages, raydium_pages)?;
    for pool in existing_pools.iter() {
        if is_curated_or_bridge_pair(pool.mint_x, pool.mint_y) {
            if let Some(program_id) = program_id_for_dex(pool.dex) {
                discovered.push(DiscoveredPoolRecord {
                    pool: pool.clone(),
                    program_id,
                    discovery_source: "existing-targeted-inventory".to_string(),
                    discovery_timestamp_utc: now_ts.clone(),
                });
            }
        }
    }

    let (provenance, verified_supported) =
        verify_curated_pools_onchain(rpc_urls, &discovered, dex)?;

    // Merge verified supported pools into existing inventory without duplicates.
    let mut by_key: HashMap<Pubkey, Pool> = existing_pools.drain(..).map(|p| (p.key, p)).collect();
    let mut added_count = 0usize;
    for pool in &verified_supported {
        if let Some(existing) = by_key.get_mut(&pool.key) {
            if pool.rank > existing.rank {
                existing.rank = pool.rank;
            }
        } else {
            by_key.insert(pool.key, pool.clone());
            added_count = added_count.saturating_add(1);
        }
    }
    *existing_pools = by_key.into_values().collect();
    existing_pools.sort_by(|a, b| b.rank.cmp(&a.rank).then_with(|| a.key.cmp(&b.key)));

    // Persist operational inventory JSON back to SCAN_INVENTORY_FILE (in `data/`).
    if let Ok(inv_path) =
        std::env::var("SCAN_INVENTORY_FILE").or_else(|_| std::env::var("DISCOVERY_INVENTORY_FILE"))
    {
        if !inv_path.trim().is_empty() && !existing_reserves.is_empty() {
            let inv_pools: Vec<crate::universe::InventoryPool> = existing_pools
                .iter()
                .map(|p| crate::universe::InventoryPool {
                    key: p.key,
                    mint_x: p.mint_x,
                    mint_y: p.mint_y,
                    dex: p.dex.to_string(),
                    rank: p.rank,
                })
                .collect();
            let inv_reserves: Vec<crate::universe::InventoryReserve> = existing_reserves
                .iter()
                .map(|r| crate::universe::InventoryReserve {
                    key: r.key,
                    mint: r.mint,
                })
                .collect();
            crate::universe::write_inventory_snapshot(
                inv_path.trim(),
                "targeted-inventory-plus-phase4-curated-onchain-verified-refresh",
                "mainnet-beta",
                &inv_pools,
                &inv_reserves,
            )?;
        }
    }

    // Persist sanitized provenance & curated inventory snapshot under artifacts.
    let prov_path = std::env::var("SCAN_CURATED_PROVENANCE_FILE")
        .ok()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| {
            "artifacts/phase4-20261230/curated_discovery_provenance.json".to_string()
        });
    if let Some(parent) = std::path::Path::new(&prov_path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let prov_doc = serde_json::json!({
        "generated_at": now_ts,
        "dlmm_pages_cap": dlmm_pages,
        "raydium_pages_cap": raydium_pages,
        "total_curated_and_bridge_records": provenance.len(),
        "verified_supported_count": verified_supported.len(),
        "newly_added_to_inventory_count": added_count,
        "records": provenance,
    });
    std::fs::write(&prov_path, serde_json::to_vec_pretty(&prov_doc)?)?;
    eprintln!(
        "Curated inventory refresh complete: provenance_records={}, verified_supported={}, added_to_inventory={}, provenance_path={}",
        provenance.len(),
        verified_supported.len(),
        added_count,
        prov_path
    );

    Ok(Some(provenance))
}

/// Map a rejection/uncertainty reason to a typed deferred/rejection subreason.
/// Inspects specific sizing/protocol errors BEFORE checking snapshot staleness,
/// and strips appended `priority_fee_source=...` metadata so `"stale-cache"` in
/// fee provenance never misclassifies `price_impact_limit_exceeded` or quote
/// errors as `stale_snapshot_deferred` (Phase 4 JUP/SOL bug fix).
fn deferred_subreason(reason: &str, rejection_code: Option<&str>) -> &'static str {
    if let Some(code) = rejection_code {
        match code {
            "price_impact_limit_exceeded" | "price_impact_unavailable" => {
                return "price_impact_limit_exceeded";
            }
            "insufficient_liquidity"
            | "insufficient_bin_array_coverage"
            | "no_initialized_tick_in_range" => {
                return "insufficient_liquidity";
            }
            "token_transfer_hook"
            | "token_transfer_fee"
            | "unsupported_token_extension"
            | "unsupported_token_program"
            | "unsupported_fee_model" => return "unsupported_pool_configuration",
            "stale_or_incoherent_state" | "stale_pool_state" | "quote_snapshot_drift" => {
                return "stale_snapshot_deferred";
            }
            "marginal_spread" | "flash_fee_not_covered_by_marginal_prices" => {
                return "marginal_spread_rejected";
            }
            "missing_pool_state"
            | "missing_bin_array"
            | "missing_tick_array"
            | "missing_reserve_data"
            | "missing_vault_data" => return "missing_accounts",
            _ => {}
        }
    }
    let lower = reason.to_ascii_lowercase();
    let primary = lower.split("priority_fee_source=").next().unwrap_or(&lower);
    if primary.contains("price impact limit exceeded")
        || primary.contains("price_impact_limit_exceeded")
    {
        "price_impact_limit_exceeded"
    } else if primary.contains("insufficient") && primary.contains("liquidity")
        || primary.contains("pool out of liquidity")
    {
        "insufficient_liquidity"
    } else if primary.contains("uncertain") || primary.contains("recovery is required") {
        "ws_uncertainty_deferred"
    } else if primary.contains("stale")
        || primary.contains("min_context_slot")
        || primary.contains("incoherent")
        || primary.contains("slot skew")
    {
        "stale_snapshot_deferred"
    } else if primary.contains("cooling down")
        || primary.contains("cooldown")
        || primary.contains("429")
        || primary.contains("rate limit")
        || primary.contains("403")
        || primary.contains("forbidden")
    {
        "provider_unavailable"
    } else if primary.contains("hook")
        || primary.contains("confidentialtransfer")
        || primary.contains("permanentdelegate")
        || primary.contains("unsupported token")
        || primary.contains("mintunsafe")
        || primary.contains("unknowntokenextension")
    {
        "unsupported_pool_configuration"
    } else {
        "quote_failure_deferred"
    }
}

fn candidate_touches_market(candidate: &Candidate, market_pool_keys: &HashSet<Pubkey>) -> bool {
    market_pool_keys.contains(&candidate.pool_a)
        || market_pool_keys.contains(&candidate.pool_b)
        || candidate
            .route_hops
            .iter()
            .any(|hop| market_pool_keys.contains(&hop.pool))
}

/// All stage inputs required to build a total, non-lossy 12-metric funnel for
/// each of the eight target markets.
pub(super) struct CuratedFunnelInputs<'a> {
    pub(super) pre_hygiene_pools: &'a [Pool],
    pub(super) hygiene_dropped: &'a [(Pubkey, &'static str, &'static str)],
    pub(super) eligible_pools: &'a [Pool],
    pub(super) pre_spot_candidates: &'a [Candidate],
    pub(super) spot_rejected_candidates: &'a [Candidate],
    pub(super) candidates: &'a [Candidate],
    pub(super) evaluations: &'a [Value],
    pub(super) queued_routes: &'a HashSet<usize>,
    pub(super) dispatched_routes: &'a HashSet<usize>,
    pub(super) snapshots_completed_routes: &'a HashSet<usize>,
    pub(super) subscribed_keys: &'a HashSet<Pubkey>,
    pub(super) observed_keys: &'a HashSet<Pubkey>,
    pub(super) ws_confirmed: bool,
    pub(super) provenance: Option<&'a [CuratedPoolProvenance]>,
}

/// Build the per-market 12-metric funnel. Total: every curated market yields
/// exactly one record with an explicit terminal/active state and reason.
pub(super) fn build_market_funnels_v2(inputs: &CuratedFunnelInputs<'_>) -> Vec<Value> {
    let hygiene_drop_by_pool: HashMap<Pubkey, (&'static str, &'static str)> = inputs
        .hygiene_dropped
        .iter()
        .map(|(k, dex, reason)| (*k, (*dex, *reason)))
        .collect();

    CURATED_MARKETS
        .iter()
        .map(|market| {
            let discovered_pools: Vec<&Pool> = inputs
                .pre_hygiene_pools
                .iter()
                .filter(|pool| pair_matches(market, pool.mint_x, pool.mint_y))
                .collect();
            let discovered_pool_keys: HashSet<Pubkey> =
                discovered_pools.iter().map(|p| p.key).collect();

            let eligible_pools: Vec<&Pool> = inputs
                .eligible_pools
                .iter()
                .filter(|pool| pair_matches(market, pool.mint_x, pool.mint_y))
                .collect();
            let eligible_pool_keys: HashSet<Pubkey> =
                eligible_pools.iter().map(|p| p.key).collect();

            let mut hygiene_reasons: BTreeMap<String, usize> = BTreeMap::new();
            for key in &discovered_pool_keys {
                if let Some((_, reason)) = hygiene_drop_by_pool.get(key) {
                    *hygiene_reasons.entry((*reason).to_string()).or_default() += 1;
                }
            }

            let prov_records: Vec<&CuratedPoolProvenance> = inputs
                .provenance
                .map(|list| {
                    list.iter()
                        .filter(|p| p.market == market.label)
                        .collect()
                })
                .unwrap_or_default();

            let pools_discovered = discovered_pools.len().max(prov_records.len());
            let pools_verified = if !prov_records.is_empty() {
                prov_records
                    .iter()
                    .filter(|p| p.validation_result == "onchain_verified")
                    .count()
            } else {
                // Stage-0 mint hygiene verified on-chain mints for all pre_hygiene_pools.
                discovered_pools.len()
            };
            let pools_supported = if !prov_records.is_empty() {
                prov_records
                    .iter()
                    .filter(|p| p.adapter_support_result == "adapter_supported")
                    .count()
            } else {
                discovered_pools
                    .iter()
                    .filter(|p| !hygiene_drop_by_pool.contains_key(&p.key))
                    .count()
            };
            let pools_eligible = eligible_pools.len();

            // Routes constructed (pre-spot-filter) and spot-rejected routes.
            let pre_spot_touching = inputs
                .pre_spot_candidates
                .iter()
                .filter(|c| candidate_touches_market(c, &discovered_pool_keys))
                .count();
            let spot_rejected_touching = inputs
                .spot_rejected_candidates
                .iter()
                .filter(|c| candidate_touches_market(c, &discovered_pool_keys))
                .count();

            let mut market_routes: Vec<usize> = Vec::new();
            for (route_index, candidate) in inputs.candidates.iter().enumerate() {
                if candidate_touches_market(candidate, &eligible_pool_keys)
                    || candidate_touches_market(candidate, &discovered_pool_keys)
                {
                    market_routes.push(route_index);
                }
            }
            let routes_constructed = pre_spot_touching.max(market_routes.len() + spot_rejected_touching);

            let candidates_queued = market_routes
                .iter()
                .filter(|idx| inputs.queued_routes.contains(idx))
                .count();
            let candidates_dispatched = market_routes
                .iter()
                .filter(|idx| inputs.dispatched_routes.contains(idx))
                .count();
            let snapshots_completed = market_routes
                .iter()
                .filter(|idx| inputs.snapshots_completed_routes.contains(idx))
                .count();

            let mut exact_quotes = 0usize;
            let mut gross_positive = 0usize;
            let mut net_positive = 0usize;
            let mut executable = 0usize;
            let mut exact_quotes_by_dex: BTreeMap<String, usize> = BTreeMap::new();
            let mut stale_reasons: BTreeMap<String, usize> = BTreeMap::new();
            let mut profitability: Option<String> = None;
            let mut marginal_rejected = false;
            let mut deferred_reason: Option<(String, Option<String>)> = None;

            let mut stale_previous_profitability: Option<String> = None;
            let mut stale_previous_reason: Option<(String, Option<String>)> = None;
            let mut stale_previous_exact_count = 0usize;
            for &route_index in &market_routes {
                let Some(evaluation) = inputs.evaluations.get(route_index) else {
                    continue;
                };
                let status = evaluation
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if status == "awaiting_exact_quote" {
                    if let Some(prev) = evaluation.get("stale_previous_quote") {
                        if let Some(cls) = prev
                            .get("profitability_classification")
                            .and_then(Value::as_str)
                        {
                            stale_previous_exact_count =
                                stale_previous_exact_count.saturating_add(1);
                            if stale_previous_profitability.is_none() {
                                stale_previous_profitability = Some(cls.to_string());
                            }
                        } else if let Some(prev_reason) =
                            prev.get("reason").and_then(Value::as_str)
                        {
                            if !prev_reason.is_empty() && stale_previous_reason.is_none() {
                                let prev_code = prev
                                    .get("rejection_code")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                stale_previous_reason =
                                    Some((prev_reason.to_string(), prev_code));
                            }
                        }
                    }
                    continue;
                }
                let rej_code = evaluation
                    .get("rejection_code")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(classification) = evaluation
                    .get("profitability_classification")
                    .and_then(Value::as_str)
                {
                    exact_quotes = exact_quotes.saturating_add(1);
                    if let Some(dexes) = evaluation.get("route_dexes").and_then(Value::as_array) {
                        let key = dexes
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("->");
                        if !key.is_empty() {
                            *exact_quotes_by_dex.entry(key).or_default() += 1;
                        }
                    }
                    let gross_raw = evaluation
                        .get("profitability_stage_gross_edge_raw")
                        .or_else(|| evaluation.get("gross_profit_in_loan_mint_raw"))
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<i128>().ok());
                    if gross_raw.is_some_and(|g| g > 0) {
                        gross_positive = gross_positive.saturating_add(1);
                    }
                    let net_raw = evaluation
                        .get("net_profit_raw")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<i128>().ok());
                    if net_raw.is_some_and(|n| n > 0)
                        && evaluation.get("costs_complete").and_then(Value::as_bool) == Some(true)
                    {
                        net_positive = net_positive.saturating_add(1);
                    }
                    if status == "positive_candidate_simulation_passed" {
                        executable = executable.saturating_add(1);
                    }
                    profitability = Some(classification.to_string());
                    continue;
                }
                let reason = evaluation
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let lower = reason.to_ascii_lowercase();
                if lower.contains("marginal") {
                    marginal_rejected = true;
                } else if !reason.is_empty() {
                    let sub = deferred_subreason(reason, rej_code.as_deref());
                    if sub == "stale_snapshot_deferred" {
                        *stale_reasons.entry(sub.to_string()).or_default() += 1;
                    }
                    if deferred_reason.is_none() {
                        deferred_reason = Some((reason.to_string(), rej_code));
                    }
                }
            }

            let pools_subscribed = eligible_pool_keys
                .iter()
                .filter(|key| inputs.subscribed_keys.contains(*key))
                .count();
            let pools_with_update = eligible_pool_keys
                .iter()
                .filter(|key| inputs.observed_keys.contains(*key))
                .count();

            let (state, reason): (&'static str, String) = if exact_quotes > 0 {
                let state = match profitability.as_deref() {
                    Some("UNPROFITABLE_GROSS") => "exact_quote_completed",
                    Some("UNPROFITABLE_AFTER_FLASH_FEE")
                    | Some("UNPROFITABLE_AFTER_NETWORK_FEES")
                    | Some("UNPROFITABLE_AFTER_JITO") => "exact_quote_completed",
                    Some("INSUFFICIENT_LIQUIDITY") => "insufficient_liquidity",
                    Some("STALE_MARKET_DATA") => "stale_snapshot_deferred",
                    _ => "exact_quote_completed",
                };
                (
                    state,
                    profitability
                        .clone()
                        .unwrap_or_else(|| "exact_quote_completed".into()),
                )
            } else if marginal_rejected {
                (
                    "exact_quote_completed",
                    "marginal_spread_rejected".to_string(),
                )
            } else if let Some((ref raw_reason, ref rej_code)) = deferred_reason {
                let sub = deferred_subreason(raw_reason, rej_code.as_deref());
                (sub, raw_reason.clone())
            } else if let Some(ref prev_cls) = stale_previous_profitability {
                (
                    "exact_quote_completed",
                    format!("{prev_cls} (invalidated_by_late_ws_update; {stale_previous_exact_count} completed quotes in window)"),
                )
            } else if let Some((ref raw_reason, ref rej_code)) = stale_previous_reason {
                let sub = deferred_subreason(raw_reason, rej_code.as_deref());
                (sub, format!("{raw_reason} (prior_evaluation_before_late_ws_update)"))
            } else if !market_routes.is_empty() {
                if candidates_dispatched > 0 || candidates_queued > 0 {
                    (
                        "scheduled",
                        "route queued/dispatched without completed evaluation in watch window"
                            .into(),
                    )
                } else if !inputs.ws_confirmed {
                    (
                        "scheduled",
                        "market pools subscribed; awaiting shard confirmation/dispatch".into(),
                    )
                } else if pools_with_update == 0 {
                    (
                        "scheduled",
                        "awaiting first WS update or HTTP dispatch".into(),
                    )
                } else {
                    (
                        "scheduled",
                        "route schedulable but not dispatched within watch window".into(),
                    )
                }
            } else if routes_constructed > 0 && spot_rejected_touching == routes_constructed {
                (
                    "insufficient_liquidity",
                    format!(
                        "{routes_constructed} WSOL routes constructed; all {spot_rejected_touching} pruned by spot_filter (negative spot spread / fee threshold)"
                    ),
                )
            } else if !eligible_pool_keys.is_empty() {
                (
                    "route_graph_disconnected",
                    "eligible pools monitored but no closed WSOL cycle constructed in route graph"
                        .into(),
                )
            } else if pools_discovered > 0 && pools_supported == 0 {
                let prov_reasons: Vec<String> = prov_records
                    .iter()
                    .map(|p| p.terminal_reason.clone())
                    .take(2)
                    .collect();
                let detail = if !prov_reasons.is_empty() {
                    prov_reasons.join(" | ")
                } else {
                    format!(
                        "discovered {pools_discovered} pools, rejected by Token-2022/hygiene/adapter validation: {hygiene_reasons:?}"
                    )
                };
                ("unsupported_pool_configuration", detail)
            } else {
                (
                    "no_supported_pool_discovered",
                    "no pool for this mint pair discovered in local inventory or live APIs".into(),
                )
            };

            serde_json::json!({
                "priority": market.priority,
                "market": market.label,
                "mint_a": market.mint_a.to_string(),
                "mint_b": market.mint_b.to_string(),
                "mint_validation": "verified_majors_catalog_2026-12-29",
                "pools_discovered": pools_discovered,
                "pools_verified": pools_verified,
                "pools_supported": pools_supported,
                "pools_eligible": pools_eligible,
                "pools_by_dex": discovered_pools.iter().fold(serde_json::Map::new(), |mut acc, pool| {
                    let entry = acc.entry(pool.dex.to_string()).or_insert_with(|| serde_json::json!(0));
                    *entry = serde_json::json!(entry.as_u64().unwrap_or(0) + 1);
                    acc
                }),
                "routes_constructed": routes_constructed,
                "routes_spot_passed": market_routes.len(),
                "routes_spot_rejected": spot_rejected_touching,
                "routes_touching_market": market_routes.len(),
                "candidates_queued": candidates_queued,
                "candidates_dispatched": candidates_dispatched,
                "snapshots_completed": snapshots_completed,
                "exact_quotes": exact_quotes,
                "exact_quotes_incl_ws_invalidated": exact_quotes.saturating_add(stale_previous_exact_count),
                "exact_quote_completed": exact_quotes > 0 || stale_previous_exact_count > 0,
                "exact_quotes_by_dex": exact_quotes_by_dex,
                "gross_positive": gross_positive,
                "net_positive": net_positive,
                "executable": executable,
                "pools_ws_subscribed": pools_subscribed,
                "pools_with_first_update": pools_with_update,
                "ws_subscriptions_confirmed": inputs.ws_confirmed,
                "profitability_classification": profitability,
                "stale_reasons": stale_reasons,
                "hygiene_drop_reasons": hygiene_reasons,
                "final_state": state,
                "final_reason": reason,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(key: Pubkey, mint_x: Pubkey, mint_y: Pubkey) -> Pool {
        Pool {
            key,
            mint_x,
            mint_y,
            dex: "Meteora-DLMM",
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank: 100,
        }
    }

    #[test]
    fn curated_markets_are_exactly_the_eight_tasked_pairs_with_verified_mints() {
        assert_eq!(CURATED_MARKETS.len(), 8);
        let labels: Vec<&str> = CURATED_MARKETS.iter().map(|m| m.label).collect();
        assert_eq!(
            labels,
            vec![
                "SOL/USDC",
                "SOL/USDT",
                "JUP/SOL",
                "WBTC/SOL",
                "ZEC/SOL",
                "WSOL/PUMP",
                "ANT/USDC",
                "NVDAx/SOL",
            ]
        );
        for market in CURATED_MARKETS {
            assert!(majors::is_major_mint(&market.mint_a), "{}", market.label);
            assert!(majors::is_major_mint(&market.mint_b), "{}", market.label);
            assert_ne!(market.mint_a, market.mint_b, "{}", market.label);
        }
    }

    #[test]
    fn discovery_dedupes_by_canonical_pool_and_program_identity() {
        let key = Pubkey::new_unique();
        let prog = arb_meteora_dlmm::MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID;
        let r1 = DiscoveredPoolRecord {
            pool: pool(key, majors::WSOL.mint, majors::USDC.mint),
            program_id: prog,
            discovery_source: "meteora-dlmm-datapi".to_string(),
            discovery_timestamp_utc: "unix:1".to_string(),
        };
        let mut r2_pool = pool(key, majors::WSOL.mint, majors::USDC.mint);
        r2_pool.rank = 500;
        let r2 = DiscoveredPoolRecord {
            pool: r2_pool,
            program_id: prog,
            discovery_source: "existing-targeted-inventory".to_string(),
            discovery_timestamp_utc: "unix:2".to_string(),
        };
        let deduped = dedupe_discovered_pools_by_identity(vec![r1, r2]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].pool.rank, 500);
        assert!(deduped[0].discovery_source.contains("meteora-dlmm-datapi"));
        assert!(deduped[0]
            .discovery_source
            .contains("existing-targeted-inventory"));
    }

    #[test]
    fn funnel_separates_unsupported_token2022_and_spot_rejected_from_missing_or_disconnected() {
        let sol = majors::WSOL.mint;
        let usdc = majors::USDC.mint;
        let ant = majors::ANT.mint;
        let zec = majors::ZEC.mint;
        let ant_pool_key = Pubkey::new_unique();
        let zec_pool_a = Pubkey::new_unique();
        let zec_pool_b = Pubkey::new_unique();
        let sol_usdc_key = Pubkey::new_unique();

        let pre_hygiene = vec![
            pool(sol_usdc_key, sol, usdc),
            pool(ant_pool_key, ant, usdc),
            pool(zec_pool_a, sol, zec),
            pool(zec_pool_b, sol, zec),
        ];
        let hygiene_dropped = vec![(ant_pool_key, "Meteora-DLMM", "hygiene_mint_rejected")];
        let eligible = vec![
            pool(sol_usdc_key, sol, usdc),
            pool(zec_pool_a, sol, zec),
            pool(zec_pool_b, sol, zec),
        ];
        let zec_cand = Candidate {
            flash_reserve: Pubkey::new_unique(),
            wsol_reserve: None,
            loan_mint: sol,
            mid_mint: zec,
            pool_a: zec_pool_a,
            pool_a_dex: "Meteora-DLMM",
            pool_a_rank: 10,
            pool_b: zec_pool_b,
            pool_b_dex: "Meteora-DLMM",
            pool_b_rank: 10,
            route_hops: Vec::new(),
            route_dexes: vec!["Meteora-DLMM", "Meteora-DLMM"],
            route_ranks: vec![10, 10],
        };
        let empty_set = HashSet::new();
        let empty_pubkeys = HashSet::new();
        let funnels = build_market_funnels_v2(&CuratedFunnelInputs {
            pre_hygiene_pools: &pre_hygiene,
            hygiene_dropped: &hygiene_dropped,
            eligible_pools: &eligible,
            pre_spot_candidates: std::slice::from_ref(&zec_cand),
            spot_rejected_candidates: std::slice::from_ref(&zec_cand),
            candidates: &[],
            evaluations: &[],
            queued_routes: &empty_set,
            dispatched_routes: &empty_set,
            snapshots_completed_routes: &empty_set,
            subscribed_keys: &empty_pubkeys,
            observed_keys: &empty_pubkeys,
            ws_confirmed: true,
            provenance: None,
        });
        let by_label: HashMap<&str, &Value> = funnels
            .iter()
            .map(|f| (f["market"].as_str().expect("label"), f))
            .collect();

        assert_eq!(
            by_label["SOL/USDC"]["final_state"],
            "route_graph_disconnected"
        );
        assert_eq!(
            by_label["ANT/USDC"]["final_state"],
            "unsupported_pool_configuration"
        );
        assert_eq!(by_label["ANT/USDC"]["pools_discovered"], 1);
        assert_eq!(by_label["ANT/USDC"]["pools_supported"], 0);
        assert_eq!(by_label["ZEC/SOL"]["final_state"], "insufficient_liquidity");
        assert_eq!(by_label["ZEC/SOL"]["routes_constructed"], 1);
        assert_eq!(by_label["ZEC/SOL"]["routes_spot_rejected"], 1);
        assert_eq!(
            by_label["NVDAx/SOL"]["final_state"],
            "no_supported_pool_discovered"
        );
    }

    #[test]
    fn price_impact_with_stale_priority_fee_source_is_not_stale_snapshot_deferred() {
        let reason = "optimizer: no feasible multi-hop loan amount in [1000000, 3000000000]: evaluated 36, infeasible 36, impact_rejected 36, impact_unknown 0; first failure: amount 1000000: price impact limit exceeded at loan 1000000: impacts_bps=[some(79), some(2)] limit_bps=50; bounded exact multi-hop sizing failed closed; priority_fee_source=v1-sample-converted-rpc-route-writable-stale-cache-background-refresh";
        assert_eq!(
            deferred_subreason(reason, Some("price_impact_limit_exceeded")),
            "price_impact_limit_exceeded"
        );
        assert_eq!(
            deferred_subreason(reason, None),
            "price_impact_limit_exceeded"
        );
        assert_eq!(
            deferred_subreason("snapshot stale at min_context_slot=42", None),
            "stale_snapshot_deferred"
        );
    }

    #[test]
    fn token2022_extension_decoder_identifies_confidential_transfer_and_permanent_delegate() {
        let token_2022 = arb_config::pins::token_2022_program_id();
        let mut data = vec![0u8; 166 + 4 + 65 + 4 + 32];
        data[44] = 6;
        data[45] = 1;
        data[165] = 1; // AccountType::Mint
                       // TLV 1: ConfidentialTransferMint (type = 4, len = 65)
        data[166..168].copy_from_slice(&4u16.to_le_bytes());
        data[168..170].copy_from_slice(&65u16.to_le_bytes());
        // TLV 2: PermanentDelegate (type = 12, len = 32)
        let off2 = 166 + 4 + 65;
        data[off2..off2 + 2].copy_from_slice(&12u16.to_le_bytes());
        data[off2 + 2..off2 + 4].copy_from_slice(&32u16.to_le_bytes());

        let exts = token2022_extension_names(&token_2022, &data);
        assert_eq!(
            exts,
            vec![
                "ConfidentialTransferMint".to_string(),
                "PermanentDelegate".to_string()
            ]
        );
        // Classic SPL token mint returns empty extension list.
        assert!(token2022_extension_names(&spl_token::ID, &[0u8; 82]).is_empty());
    }

    #[test]
    fn funnel_keeps_gross_positive_net_positive_and_executable_distinct() {
        let sol = majors::WSOL.mint;
        let usdc = majors::USDC.mint;
        let p_a = Pubkey::new_unique();
        let p_b = Pubkey::new_unique();
        let pools = vec![pool(p_a, sol, usdc), pool(p_b, sol, usdc)];
        let cand = Candidate {
            flash_reserve: Pubkey::new_unique(),
            wsol_reserve: None,
            loan_mint: sol,
            mid_mint: usdc,
            pool_a: p_a,
            pool_a_dex: "Meteora-DLMM",
            pool_a_rank: 100,
            pool_b: p_b,
            pool_b_dex: "Raydium-CLMM",
            pool_b_rank: 100,
            route_hops: Vec::new(),
            route_dexes: vec!["Meteora-DLMM", "Raydium-CLMM"],
            route_ranks: vec![100, 100],
        };
        // Candidate is gross-positive (+5000), net-negative (-10000 after network fees), not executable.
        let eval = serde_json::json!({
            "status": "no_positive_size_after_modeled_costs",
            "profitability_classification": "UNPROFITABLE_AFTER_NETWORK_FEES",
            "profitability_stage_gross_edge_raw": "5000",
            "net_profit_raw": "-10000",
            "costs_complete": true,
            "route_dexes": ["Meteora-DLMM", "Raydium-CLMM"],
            "quote_slot": 123,
            "all_quote_accounts_same_slot": true,
        });
        let queued = HashSet::from([0usize]);
        let dispatched = HashSet::from([0usize]);
        let snaps = HashSet::from([0usize]);
        let empty_pubkeys = HashSet::new();
        let cands = vec![cand];
        let funnels = build_market_funnels_v2(&CuratedFunnelInputs {
            pre_hygiene_pools: &pools,
            hygiene_dropped: &[],
            eligible_pools: &pools,
            pre_spot_candidates: &cands,
            spot_rejected_candidates: &[],
            candidates: &cands,
            evaluations: &[eval],
            queued_routes: &queued,
            dispatched_routes: &dispatched,
            snapshots_completed_routes: &snaps,
            subscribed_keys: &empty_pubkeys,
            observed_keys: &empty_pubkeys,
            ws_confirmed: true,
            provenance: None,
        });
        let sol_usdc = funnels
            .iter()
            .find(|f| f["market"] == "SOL/USDC")
            .expect("SOL/USDC present");
        assert_eq!(sol_usdc["exact_quotes"], 1);
        assert_eq!(sol_usdc["gross_positive"], 1);
        assert_eq!(sol_usdc["net_positive"], 0);
        assert_eq!(sol_usdc["executable"], 0);
        assert_eq!(sol_usdc["final_state"], "exact_quote_completed");
        assert_eq!(
            sol_usdc["profitability_classification"],
            "UNPROFITABLE_AFTER_NETWORK_FEES"
        );
    }

    #[test]
    fn curated_provenance_record_roundtrips_without_losing_fields() {
        let rec = CuratedPoolProvenance {
            market: "ANT/USDC".to_string(),
            discovery_source: "meteora-dlmm-datapi".to_string(),
            discovery_timestamp: "unix:1767100000".to_string(),
            observation_slot: 487_800_000,
            pool_address: Pubkey::new_unique().to_string(),
            program_id: arb_meteora_dlmm::MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID.to_string(),
            dex: "Meteora-DLMM".to_string(),
            mint_a: majors::ANT.mint.to_string(),
            mint_b: majors::USDC.mint.to_string(),
            mint_a_program: Some("Token-2022".to_string()),
            mint_b_program: Some("SPL-Token".to_string()),
            mint_a_decimals: Some(6),
            mint_b_decimals: Some(6),
            mint_a_extensions: vec!["ConfidentialTransferMint".to_string()],
            mint_b_extensions: vec![],
            pool_initialized: true,
            required_accounts_present: true,
            has_nonzero_liquidity: true,
            validation_result: "onchain_verified".to_string(),
            adapter_support_result: "unsupported_pool_configuration".to_string(),
            terminal_reason: "ConfidentialTransfer extension rejected".to_string(),
        };
        let encoded = serde_json::to_string(&rec).expect("serialize");
        let decoded: CuratedPoolProvenance = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded.market, "ANT/USDC");
        assert_eq!(
            decoded.adapter_support_result,
            "unsupported_pool_configuration"
        );
        assert_eq!(decoded.mint_a_extensions, vec!["ConfidentialTransferMint"]);
    }
}
