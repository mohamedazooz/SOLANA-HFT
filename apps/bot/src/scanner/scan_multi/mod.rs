//! Multi-DEX pool discovery and live WebSocket monitor.
//!
//! Bootstrap discovery uses official Meteora, Raydium, and Kamino inventory
//! APIs, followed by on-chain account decoding/owner validation. WebSocket
//! account updates are applied to the canonical AccountStore and dirty only
//! affected routes; quote workers prefer immutable same-slot snapshots built
//! from fully confirmed subscriptions and use HTTP only for bootstrap/recovery.
//! This tool never submits transactions.

use arb_damm_v2::{
    DammV2Adapter, POOL_ACCOUNT_LEN as DAMM_V2_POOL_ACCOUNT_LEN,
    POOL_DISCRIMINATOR as DAMM_V2_POOL_DISC,
};
use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_damm_v1::DammV1Adapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_meteora_dlmm_pro::DlmmProAdapter;
use arb_protocol_interface::{
    AdapterVerificationStatus, DexAdapter, DiscoveredKeys, FlashLoanSource, MultiDexRouter,
    PoolMechanism,
};
use arb_pump::PumpFunAdapter;
use arb_raydium::{
    RaydiumClmmAdapter, RaydiumCpmmAdapter, CLMM_POOL_DISC, CLMM_POOL_STATE_LEN, CLMM_PROGRAM_ID,
    CPMM_POOL_DISC, CPMM_POOL_STATE_LEN, CPMM_PROGRAM_ID,
};
use arb_raydium_amm_v4::AmmV4Adapter;
use arb_raydium_stable::StableAdapter;
use arb_state::AccountStore;
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::evaluation::{dynamic_tip_lamports, marginal_spread_filter, SpreadVerdict};
use arb_strategy::{
    derive_leg_direction,
    optimizer::{optimize_loan_amount_fast, SizingBounds},
    ArbLoop, ExternalCosts, LegDirection, RouteHop,
};
use arb_tx::{
    compose_flash_arb, compose_multi_hop_flash_arb, seal_message_v1, FlashArbAccounts,
    MultiHopFlashArbAccounts, SealedV1, TipTransfer, TxConstraints, V1Budget,
};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY,
    WriteVersion,
};
use commons::dlmm::accounts::LbPair;
use klend_interface::state::Reserve;
use serde_json::Value;
use solana_account_decoder_client_types::{UiAccountEncoding, UiDataSliceConfig};
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_pubkey::Pubkey;
use solana_sdk::{
    commitment_config::CommitmentConfig, hash::Hash, sysvar::clock::ID as CLOCK_SYSVAR_ID,
};
use spl_discriminator::SplDiscriminate;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const MAX_REPORT_ROUTES: usize = 200;
const DEFAULT_MAX_PRICE_AGE_MS: u64 = arb_config::DEFAULT_MAX_PRICE_AGE_MS;
/// Single shared hard ceiling for Kamino reserve oracle-price age in the
/// scanner. This is a hard cap on top of (never a replacement for) the
/// per-reserve protocol `max_age_price_seconds` and the optional
/// `SCAN_MAX_KAMINO_PRICE_AGE_SECS` env cap, which can only lower it; a
/// configured `MAX_PRICE_AGE_MS` above this is clamped, never honored.
/// NOTE: 120s is the committed safety value. A 300s loosening was
/// reverted on 2026-12-27 for lack of operator confirmation; stale
/// oracle prices create phantom shadow profit, so fail-closed wins.
const MAX_KAMINO_PRICE_AGE_SECS: u64 = 120;
const DEFAULT_WS_SHARD_SIZE: usize = 400;
const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];

/// Resolve the local Kamino flash-fee floor used by scan and simulation
/// paths. Unset `MIN_FLASH_LOAN_FEE_SF` falls back to the config default
/// (`0`, no assumed minimum), so the modeled fee is the reserve's live
/// `flash_loan_fee_sf` only; an explicitly set env var is honored as an
/// opt-in floor. The reserve's on-chain fee remains authoritative when it
/// is higher; this value never changes the on-chain program configuration.
fn configured_minimum_kamino_flash_fee_sf() -> Result<u64, Box<dyn Error>> {
    const SF_ONE: u64 = 1u64 << 60;

    let config = match std::env::var("CONFIG_PATH")
        .ok()
        .filter(|path| !path.trim().is_empty())
    {
        Some(path) => arb_config::Config::load_file(&path)?,
        None => arb_config::Config::default(),
    };
    let configured = std::env::var("MIN_FLASH_LOAN_FEE_SF")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let fee_sf = match configured {
        Some(value) => value.trim().parse::<u64>()?,
        None => config.kamino.minimum_flash_loan_fee_sf,
    };
    if fee_sf > SF_ONE {
        return Err(
            format!("MIN_FLASH_LOAN_FEE_SF must be <= {SF_ONE} (100%); got {fee_sf}").into(),
        );
    }
    Ok(fee_sf)
}

/// Compare WebSocket update slots only when both pools have an observed update.
/// `None` means unknown, not different.
fn optional_slots_match(slot_a: Option<u64>, slot_b: Option<u64>) -> Option<bool> {
    match (slot_a, slot_b) {
        (Some(a), Some(b)) => Some(a == b),
        _ => None,
    }
}

fn slot_comparison_label(same_slot: Option<bool>) -> &'static str {
    match same_slot {
        Some(true) => "same",
        Some(false) => "different",
        None => "unknown",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsAccountUpdateRole {
    ClockSysvar,
    PoolState,
    Vault,
    BinArray,
    TickArray,
    OtherDependency,
}

/// Classify the actual accountNotification payload, not its pubkey name.
/// This keeps role counts tied to the owner/layout received from the provider.
fn classify_ws_account_update_role(
    pubkey: Pubkey,
    owner: Pubkey,
    data: &[u8],
    pool_keys: &HashSet<Pubkey>,
) -> WsAccountUpdateRole {
    const METEORA_BIN_ARRAY_DISCRIMINATOR: [u8; 8] = [92, 142, 92, 220, 5, 148, 70, 181];

    // The Clock account is subscribed separately for Devnet liveness and its
    // changes must not be counted as pool/dependency updates.
    if pubkey == CLOCK_SYSVAR_ID {
        return WsAccountUpdateRole::ClockSysvar;
    }
    if pool_keys.contains(&pubkey) {
        return WsAccountUpdateRole::PoolState;
    }
    if owner == arb_config::pins::dlmm_program_id()
        && data.starts_with(&METEORA_BIN_ARRAY_DISCRIMINATOR)
    {
        return WsAccountUpdateRole::BinArray;
    }
    if owner == arb_config::pins::raydium_clmm_program_id()
        && data.starts_with(&arb_raydium::CLMM_TICK_ARRAY_DISC)
    {
        return WsAccountUpdateRole::TickArray;
    }
    let token_program = arb_config::pins::token_program_id();
    let token_2022_program = arb_config::pins::token_2022_program_id();
    if (owner == token_program || owner == token_2022_program)
        && data.len() >= 165
        && data
            .get(108)
            .is_some_and(|state| *state == 1 || *state == 2)
    {
        return WsAccountUpdateRole::Vault;
    }
    WsAccountUpdateRole::OtherDependency
}

/// Return the HTTP context slot only when the exact quote explicitly confirms
/// that every account used by that quote came from the same snapshot slot.
fn coherent_quote_snapshot_slot(evaluation: Option<&Value>) -> Option<u64> {
    let evaluation = evaluation?;
    let accounts_same_slot = evaluation
        .get("all_quote_accounts_same_slot")
        .and_then(Value::as_bool)?;
    if !accounts_same_slot {
        return None;
    }
    evaluation
        .get("quote_slot")
        .and_then(Value::as_u64)
        .filter(|slot| *slot > 0)
}

#[derive(Debug, Clone)]
struct Pool {
    key: Pubkey,
    mint_x: Pubkey,
    mint_y: Pubkey,
    dex: &'static str,
    /// Reserve/vault token accounts; `Pubkey::default()` when unknown
    /// (inventory-file entries), which marks the pool as unverifiable.
    vault_x: Pubkey,
    vault_y: Pubkey,
    /// Measured executable-liquidity proxy used to prioritize monitoring:
    /// CLMM = on-chain in-range liquidity, DLMM/CPMM = sum of both vault
    /// balances (raw units; cross-mint comparison is a heuristic).
    /// `0` = unknown (inventory-file entries sort last).
    rank: u128,
}

#[derive(Debug, Clone, Default)]
struct LoanReserve {
    key: Pubkey,
    mint: Pubkey,
    /// Effective SF60 fee rate (on-chain rate raised only by the local floor).
    flash_fee_sf: u64,
    /// Current freely available liquidity from the same Reserve snapshot.
    available_liquidity: u64,
    /// Reserve oracle price passed both protocol and local freshness bounds.
    price_fresh: bool,
}

#[derive(Debug, Clone)]
struct Candidate {
    flash_reserve: Pubkey,
    wsol_reserve: Option<Pubkey>,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    pool_a: Pubkey,
    pool_a_dex: &'static str,
    pool_a_rank: u128,
    pool_b: Pubkey,
    pool_b_dex: &'static str,
    pool_b_rank: u128,
    /// Ordered closed WSOL route. The first/last fields above remain as
    /// compatibility metadata for the existing two-leg reporting surface.
    route_hops: Vec<RouteHop>,
    route_dexes: Vec<&'static str>,
    route_ranks: Vec<u128>,
}

fn resolve_min_loan_amount(raw: Option<&str>, default: u64) -> Result<u64, String> {
    let amount = match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| format!("MIN_LOAN_AMOUNT must be a raw-unit integer: {error}"))?,
        None => default,
    };
    if amount < 2 {
        return Err(format!("MIN_LOAN_AMOUNT must be >= 2 raw units for Kamino kLend origination fees; got {amount}"));
    }
    Ok(amount)
}

pub(super) fn configured_min_loan_amount() -> Result<u64, Box<dyn Error>> {
    let config = match std::env::var("CONFIG_PATH")
        .ok()
        .filter(|path| !path.trim().is_empty())
    {
        Some(path) => arb_config::Config::load_file(&path)?,
        None => arb_config::Config::default(),
    };
    let raw = std::env::var("MIN_LOAN_AMOUNT").ok();
    resolve_min_loan_amount(raw.as_deref(), config.strategy.min_loan_amount)
        .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into())
}

mod candidates;
mod cu_probe;
mod curated;
mod discovery;
mod env;
mod evaluation;
mod filter_gate;
mod immutable_snapshot;
mod integrity;
mod kamino;
mod opportunity_recorder;
mod pricing;
mod providers;
mod recovery;
mod run;
mod simulation;
mod smoke;
mod snapshot;
mod spot_filter;

pub use cu_probe::run_cu_probe;
pub use run::run;
#[allow(unused_imports)]
pub use smoke::run_devnet_kamino_probe;

use candidates::{
    build_candidates, build_global_candidates, build_global_candidates_with_accounting,
    count_multi_pool_pairs, prioritize_candidates_with_reserves, route_bottleneck_liquidity_rank,
    route_kind_for_dexes, two_leg_candidate_identity,
};
#[cfg(test)]
use candidates::{build_candidates_bounded, prioritize_candidates, route_kind};
use curated::{
    build_market_funnels_v2, curated_markets_enabled, curated_pair_pools,
    curated_refresh_only_enabled, priority_market_pool_keys,
    refresh_curated_inventory_if_requested, CuratedFunnelInputs,
};
#[cfg(test)]
use discovery::take_dirty_budget;
use discovery::{
    discover_devnet_inventory, discover_mainnet_inventory, load_inventory, load_targeted_inventory,
    mark_routes_dirty, monitored_pools_per_dex, route_monitor_keys, select_monitored_pools,
    select_route_universe, take_dirty_budget_excluding, take_dirty_budget_preferring_events,
    validate_cached_devnet_inventory, DiscoveryFunnel,
};
#[cfg(test)]
use env::ws_http_fallback_enabled_from_value;
use env::{
    configured_clmm_tick_arrays, env_urls, env_urls_or_default, execution_quote_depth,
    latency_percentile_us, load_dotenv, websocket_to_http, ws_http_fallback_enabled,
};
use evaluation::{evaluate_candidate, log_route_event};
use kamino::{
    select_active_kamino_reserves, select_wsol_price_reserve, unique_loanable_mint_count,
};
use pricing::{classify_profit, external_costs, swap_for_input};
use simulation::{
    associated_token_address, ensure_multi_hop_simulation_prerequisites_with_pre_balance,
    ensure_simulation_prerequisites_with_pre_balance, simulate_flash_plan,
    simulate_flash_plan_with_pre_balance, simulate_multi_hop_plan_with_pre_balance,
    simulation_limits,
};
use smoke::run_devnet_smoke;
use snapshot::{
    ensure_pool_unchanged, fetch_snapshot_view, live_or_rpc_snapshot_view, merge_discovered_keys,
    record_stage_sample, recover_account_store_watermark, rpc_concurrency_and_dedup_summary,
    stage_latency_summary, warm_snapshot_providers,
};

#[cfg(test)]
mod tests;
