//! Multi-DEX pool discovery and live WebSocket monitor.
//!
//! Bootstrap discovery uses official Meteora, Raydium, and Kamino inventory
//! APIs, followed by on-chain account decoding/owner validation. WebSocket
//! account updates dirty only affected routes; exact quotes are refreshed from
//! a coherent single-context HTTP snapshot. This tool never submits transactions.

use arb_damm_v2::DammV2Adapter;
use arb_ingestion::{DataFeedProvider, FeedEvent, SolanaWebSocketProvider};
use arb_kamino_klend::KaminoKlendAdapter;
use arb_meteora_dlmm::MeteoraDlmmAdapter;
use arb_protocol_interface::{DexAdapter, DiscoveredKeys, FlashLoanSource, MultiDexRouter};
use arb_raydium::{
    RaydiumClmmAdapter, RaydiumCpmmAdapter, CLMM_POOL_DISC, CLMM_POOL_STATE_LEN, CPMM_POOL_DISC,
    CPMM_POOL_STATE_LEN,
};
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::evaluation::{marginal_spread_filter, SpreadVerdict};
use arb_strategy::{
    derive_leg_direction, optimize_bellman_loan_amount,
    optimizer::{optimize_loan_amount, SizingBounds},
    ArbLoop, ExternalCosts, RouteGraph,
};
use arb_tx::{
    compose_flash_arb, seal_message_v1, FlashArbAccounts, TipTransfer, TxConstraints, V1Budget,
};
use arb_types::{
    now_unix_ns, AccountSnapshot, ClockContext, ProviderId, Slot, SnapshotView, SwapForY,
    WriteVersion,
};
use commons::dlmm::accounts::LbPair;
use klend_interface::state::Reserve;
use serde_json::Value;
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_client::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcAccountInfoConfig, RpcProgramAccountsConfig};
use solana_client::rpc_filter::{Memcmp, RpcFilterType};
use solana_pubkey::Pubkey;
use solana_sdk::{
    commitment_config::CommitmentConfig, hash::Hash, sysvar::clock::ID as CLOCK_SYSVAR_ID,
};
use spl_discriminator::SplDiscriminate;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_REPORT_ROUTES: usize = 200;
const DEFAULT_WS_SHARD_SIZE: usize = 100;
const LB_PAIR_DISC: [u8; 8] = [33, 11, 49, 98, 181, 101, 177, 13];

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

#[derive(Debug, Clone)]
struct LoanReserve {
    key: Pubkey,
    mint: Pubkey,
}

#[derive(Debug, Clone)]
struct Candidate {
    flash_reserve: Pubkey,
    wsol_reserve: Option<Pubkey>,
    loan_mint: Pubkey,
    mid_mint: Pubkey,
    pool_a: Pubkey,
    pool_a_dex: &'static str,
    pool_b: Pubkey,
    pool_b_dex: &'static str,
}

mod candidates;
mod cu_probe;
mod discovery;
mod env;
mod evaluation;
mod kamino;
mod pricing;
mod providers;
mod run;
mod simulation;
mod smoke;
mod snapshot;

pub use cu_probe::run_cu_probe;
pub use run::run;

use candidates::{build_candidates, count_multi_pool_pairs, route_kind};
use discovery::{
    discover_devnet_inventory, load_inventory, mark_routes_dirty, monitored_pools_per_dex,
    route_monitor_keys, select_monitored_pools, take_dirty_budget,
};
use env::{
    env_urls, env_urls_or_default, execution_quote_depth, latency_percentile_us, load_dotenv,
    websocket_to_http,
};
use evaluation::{evaluate_candidate, log_route_event};
use kamino::{select_active_kamino_reserves, select_wsol_price_reserve};
use pricing::{classify_profit, external_costs, swap_for_input};
use simulation::{ensure_simulation_prerequisites, simulate_flash_plan};
use smoke::run_devnet_smoke;
use snapshot::{ensure_pool_unchanged, fetch_snapshot_view, merge_discovered_keys};

#[cfg(test)]
mod tests;
