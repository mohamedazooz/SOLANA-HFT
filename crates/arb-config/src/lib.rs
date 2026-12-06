//! Configuration parsing, validation and safety gates.

use arb_errors::{ArbResult, ConfigError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use solana_pubkey::Pubkey;
use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

/// Secret configuration value whose Debug representation is always redacted.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Serde helpers: base58-string representation of `Pubkey` in JSON.
pub mod pubkey_serde {
    use super::*;

    pub fn serialize<S: Serializer>(pk: &Pubkey, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(pk)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Pubkey, D::Error> {
        let raw = String::deserialize(d)?;
        Pubkey::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Pinned on-chain program IDs (verified against official sources).
pub mod pins {
    use solana_pubkey::Pubkey;
    use std::str::FromStr;

    /// Meteora DLMM `lb_clmm` (mainnet + devnet, same address).
    pub const DLMM_PROGRAM_ID: &str = "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo";
    /// Kamino KLend mainnet.
    pub const KLEND_PROGRAM_ID: &str = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD";
    /// Meteora DAMM v2 `cp-amm` (mainnet).
    pub const DAMM_PROGRAM_ID: &str = "cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG";
    /// SPL Token program.
    pub const TOKEN_PROGRAM_ID: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
    /// SPL Token-2022 program.
    pub const TOKEN_2022_PROGRAM_ID: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
    /// SPL Memo program (required by swap2).
    pub const MEMO_PROGRAM_ID: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";

    pub fn dlmm_program_id() -> Pubkey {
        Pubkey::from_str(DLMM_PROGRAM_ID).expect("valid constant")
    }

    pub fn klend_program_id() -> Pubkey {
        Pubkey::from_str(KLEND_PROGRAM_ID).expect("valid constant")
    }

    pub fn damm_program_id() -> Pubkey {
        Pubkey::from_str(DAMM_PROGRAM_ID).expect("valid constant")
    }

    pub fn token_program_id() -> Pubkey {
        Pubkey::from_str(TOKEN_PROGRAM_ID).expect("valid constant")
    }

    pub fn token_2022_program_id() -> Pubkey {
        Pubkey::from_str(TOKEN_2022_PROGRAM_ID).expect("valid constant")
    }

    pub fn memo_program_id() -> Pubkey {
        Pubkey::from_str(MEMO_PROGRAM_ID).expect("valid constant")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cluster {
    MainnetBeta,
    Devnet,
    Localnet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppMode {
    ReadOnly,
    Shadow,
    Canary,
    Production,
}

impl AppMode {
    pub fn allows_live_submission(self) -> bool {
        matches!(self, AppMode::Canary | AppMode::Production)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignerBackend {
    Disabled,
    FileKeypair,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RiskConfig {
    /// Reject when conservative net profit (raw units of the loop loan mint)
    /// is below this. `0` (default) imposes no margin beyond full cost
    /// coverage: a plan still needs to repay principal plus every modeled
    /// fee to be admitted. Live mainnet-beta requires a positive value.
    pub min_net_profit_raw: i128,
    /// Maximum borrowed principal per transaction (raw units of the loan
    /// asset). `0` (default) means no additional application-level cap:
    /// sizing is bounded by measured executable route depth. Live
    /// mainnet-beta requires a positive explicit value.
    pub max_notional_raw: u64,
    /// Maximum compute-budget priority fee per transaction (lamports).
    /// `0` (default) means no additional cap beyond
    /// `max_compute_unit_price x compute_unit_limit`.
    pub max_priority_fee_lamports: u64,
    /// Maximum validator tip per transaction (lamports). `0` (default) means
    /// no cap; the Jito minimum bundle tip is still enforced when tips are on.
    pub max_tip_lamports: u64,
    /// Maximum snapshot age tolerated for any required account (slots).
    pub max_staleness_slots: u64,
    /// Maximum slot spread across a snapshot bundle (0 = single-slot coherent).
    pub max_slot_skew: u64,
    /// Maximum bin arrays attachable to one swap instruction.
    pub max_bin_arrays_per_swap: usize,
    /// Serialized-envelope size cap (v1 hard limit is 4096 bytes).
    pub max_message_size: usize,
    /// Compute-unit cap submitted with the transaction.
    pub compute_unit_limit: u32,
    /// Compute-unit price cap (micro-lamports per CU).
    pub max_compute_unit_price: u64,
    /// If non-empty, only these pool pubkeys are traded.
    #[serde(with = "pubkey_vec_serde")]
    pub pool_allowlist: Vec<Pubkey>,
    /// If non-empty, only these mints are traded.
    #[serde(with = "pubkey_vec_serde")]
    pub mint_allowlist: Vec<Pubkey>,
    /// Reject quotes whose required bin-array count exceeds the bound.
    pub reject_on_bin_array_bound: bool,
    /// Maximum slippage tolerated per swap leg, in basis points. `0`
    /// (default) is fail-closed: closing legs require the exact quoted
    /// output. Set an operating tolerance via `MAX_SLIPPAGE_BPS`.
    pub max_slippage_bps: u64,
    /// Maximum realized daily loss in lamports before new trades are blocked.
    /// `0` disables the check; live mainnet-beta requires a positive value.
    pub max_daily_loss_lamports: u64,
    /// Maximum submissions in any rolling 60-second window. `0` disables the
    /// check; live mainnet-beta requires a positive value.
    pub max_trades_per_minute: u32,
    /// Loaded-accounts-data cap submitted in the v1 message config. Unset
    /// budgets zero bytes on v1 and fails at account loading, so a positive
    /// value is mandatory.
    pub loaded_accounts_data_size_limit: u32,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            min_net_profit_raw: 0,
            max_notional_raw: 0,
            max_priority_fee_lamports: 0,
            max_tip_lamports: 0,
            max_staleness_slots: 2,
            max_slot_skew: 0,
            max_bin_arrays_per_swap: 4,
            max_message_size: 4_096,
            compute_unit_limit: 1_400_000,
            max_compute_unit_price: 5_000_000,
            pool_allowlist: Vec::new(),
            mint_allowlist: Vec::new(),
            reject_on_bin_array_bound: true,
            max_slippage_bps: 0,
            max_daily_loss_lamports: 0,
            max_trades_per_minute: 0,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MeteoraConfig {
    #[serde(with = "pubkey_serde")]
    pub program_id: Pubkey,
    /// Maximum bin arrays requested per swap quote (bounded working set).
    pub quote_bin_arrays_take: u8,
}

impl Default for MeteoraConfig {
    fn default() -> Self {
        Self {
            program_id: pins::dlmm_program_id(),
            quote_bin_arrays_take: 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct KaminoConfig {
    #[serde(with = "pubkey_serde")]
    pub program_id: Pubkey,
    /// Reserve used as the flash-loan source.
    #[serde(with = "pubkey_serde")]
    pub reserve: Pubkey,
}

impl Default for KaminoConfig {
    fn default() -> Self {
        Self {
            program_id: pins::klend_program_id(),
            reserve: Pubkey::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DammConfig {
    #[serde(with = "pubkey_serde")]
    pub program_id: Pubkey,
}

impl Default for DammConfig {
    fn default() -> Self {
        Self {
            program_id: pins::damm_program_id(),
        }
    }
}

/// One candidate arbitrage loop (reserve -> pool A -> pool B -> repay).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbLoopSpec {
    #[serde(with = "pubkey_serde")]
    pub flash_reserve: Pubkey,
    #[serde(with = "pubkey_serde")]
    pub loan_mint: Pubkey,
    #[serde(with = "pubkey_serde")]
    pub pool_a: Pubkey,
    #[serde(with = "pubkey_serde")]
    pub pool_b: Pubkey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StrategyConfig {
    /// Cost asset into which lamport costs are conservatively converted.
    #[serde(with = "pubkey_opt_serde")]
    pub cost_asset_mint: Option<Pubkey>,
    /// Candidate search granularity for the optimizer. `0` selects the
    /// adaptive budget: the search terminates on convergence instead of a
    /// fixed evaluation count (bounded to keep CPU/memory finite).
    pub optimizer_candidates: usize,
    /// Fraction (bps of 10_000) of the executable leg-A depth the sizing
    /// optimizer may target before exact quotes decide the winner.
    pub borrow_liquidity_utilization_bps: u64,
    /// Additional safety discount (bps of 10_000) applied to the
    /// depth-derived candidate ceiling on top of the utilization fraction.
    pub borrow_depth_safety_bps: u64,
    /// Fixed valuation of one lamport in loan-mint raw units (num / den).
    /// Required (non-null) whenever lamport costs are paid at all; the engine
    /// rejects cycles with lamport costs and no valuation.
    pub loan_mint_raw_per_lamport: Option<(u64, u64)>,
    /// Dynamic Jito tip as a percentage (bps) of gross profit (docs/12
    /// stage 3). `None` disables the dynamic tip (a zero tip is paid) and the
    /// configured `risk.max_tip_lamports` still bounds the value.
    pub jito_tip_profit_bps: Option<u16>,
    /// Percentile (bps, 0..=10_000) of recent prioritization fees used for the
    /// dynamic priority-fee estimate. 7_500 = p75.
    pub priority_fee_percentile_bps: u16,
    /// Minimum interval between `getRecentPrioritizationFees` refreshes.
    pub priority_fee_refresh_ms: u64,
    /// Run a finalized-RPC reconciliation every N engine cycles. `0` disables.
    pub reconcile_every_n_cycles: u64,
    /// Refetch every tracked account over HTTP every N seconds so idle
    /// accounts stop drifting behind WebSocket-updated ones. `0` keeps the
    /// default cadence: one full refresh at startup and after each reconnect.
    pub account_refresh_secs: u64,
    /// Maximum tolerated gap between local state and finalized RPC state.
    pub max_reconcile_slot_delta: u64,
    /// EWMA smoothing weight (bps) for measured landing probability.
    pub landing_ewma_alpha_bps: u16,
    /// Minimum observations before a measured landing probability is trusted.
    pub landing_min_samples: u32,
    /// Conservative cold-start landing prior (basis points) used until the
    /// fee-bucket/global EWMA has enough finalized observations.
    pub landing_prior_bps: u16,
    /// Optional `host:port` Prometheus metrics endpoint. `None` disables it.
    pub metrics_bind: Option<String>,
    /// Candidate loops to evaluate each cycle.
    pub loops: Vec<ArbLoopSpec>,
}

impl Default for StrategyConfig {
    fn default() -> Self {
        Self {
            cost_asset_mint: None,
            optimizer_candidates: 128,
            borrow_liquidity_utilization_bps: 5_000,
            borrow_depth_safety_bps: 10_000,
            loan_mint_raw_per_lamport: None,
            jito_tip_profit_bps: None,
            priority_fee_percentile_bps: 7_500,
            priority_fee_refresh_ms: 1_000,
            reconcile_every_n_cycles: 30,
            account_refresh_secs: 0,
            max_reconcile_slot_delta: 5,
            landing_ewma_alpha_bps: 2_000,
            landing_min_samples: 8,
            landing_prior_bps: 2_500,
            metrics_bind: None,
            loops: Vec::new(),
        }
    }
}

/// Jito bundle dispatch settings. Tip accounts default to the canonical
/// mainnet tip-account set; bundles are opt-in (`bundle_enabled`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct JitoConfig {
    /// Block-engine JSON-RPC endpoint used by the bundle dispatcher.
    pub block_engine_url: String,
    /// When false (the default) transactions are sent via the regular RPC
    /// submitter only; trailing tip transfers only help inside a bundle.
    pub bundle_enabled: bool,
    /// Optional region-specific BAM DBI JSON-RPC endpoint. Used only for v1
    /// transactions larger than 1,232 bytes; DBI is allowlisted and BAM-leader-only.
    pub dbi_url: Option<String>,
    /// Jito-issued DBI UUID. This is separate from any Block Engine credential.
    pub dbi_auth_uuid: Option<SecretString>,
    /// Valid Jito tip accounts; a tip transfer is only composed to one of
    /// these addresses (chosen pseudorandomly per cycle by slot).
    #[serde(with = "pubkey_vec_serde")]
    pub tip_accounts: Vec<Pubkey>,
}

impl Default for JitoConfig {
    fn default() -> Self {
        Self {
            block_engine_url: "https://mainnet.block-engine.jito.wtf/api/v1/bundles".to_string(),
            bundle_enabled: false,
            dbi_url: None,
            dbi_auth_uuid: None,
            tip_accounts: JitoConfig::mainnet_tip_accounts(),
        }
    }
}

impl JitoConfig {
    /// Canonical mainnet Jito tip accounts.
    pub fn mainnet_tip_accounts() -> Vec<Pubkey> {
        [
            "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
            "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
            "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
            "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
            "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
            "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
            "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
            "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
        ]
        .iter()
        .map(|s| Pubkey::from_str(s).expect("valid tip account"))
        .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub cluster: Cluster,
    pub app_mode: AppMode,
    /// Primary HTTP JSON-RPC endpoint.
    pub rpc_http_url: Option<String>,
    /// Ordered HTTP providers for bootstrap/recovery/account hydration.
    pub rpc_http_fallback_urls: Vec<String>,
    pub ws_url: Option<String>,
    /// Ordered backup WebSocket endpoints used after the primary disconnects.
    pub ws_fallback_urls: Vec<String>,
    pub signer_backend: SignerBackend,
    pub enable_live_submit: bool,
    pub keypair_path: Option<String>,
    /// Wallet whose token accounts execute the arbitrage. Required for
    /// read-only/shadow simulation; in live modes the loaded keypair's pubkey
    /// must match it.
    #[serde(with = "pubkey_opt_serde")]
    pub wallet_pubkey: Option<Pubkey>,
    pub risk: RiskConfig,
    pub jito: JitoConfig,
    pub meteora: MeteoraConfig,
    pub kamino: KaminoConfig,
    pub damm: DammConfig,
    pub strategy: StrategyConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::ReadOnly,
            rpc_http_url: None,
            rpc_http_fallback_urls: Vec::new(),
            ws_url: None,
            ws_fallback_urls: Vec::new(),
            signer_backend: SignerBackend::Disabled,
            enable_live_submit: false,
            keypair_path: None,
            wallet_pubkey: None,
            risk: RiskConfig::default(),
            jito: JitoConfig::default(),
            meteora: MeteoraConfig::default(),
            kamino: KaminoConfig::default(),
            damm: DammConfig::default(),
            strategy: StrategyConfig::default(),
        }
    }
}

impl Config {
    pub fn load_file(path: &str) -> ArbResult<Self> {
        let raw = std::fs::read_to_string(path)?;
        let cfg: Config = serde_json::from_str(&raw)?;
        Ok(cfg)
    }

    /// Applies `.env`-style overrides consistent with the repository's
    /// `.env.example` contract, then validates.
    pub fn with_env_overrides(mut self) -> ArbResult<Self> {
        if let Ok(v) = std::env::var("APP_MODE") {
            self.app_mode = match v.as_str() {
                "read-only" => AppMode::ReadOnly,
                "shadow" => AppMode::Shadow,
                "canary" => AppMode::Canary,
                "production" | "live" => AppMode::Production,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "APP_MODE",
                        reason: format!("unknown mode {other}"),
                    }
                    .into())
                }
            };
        }
        if let Ok(v) = std::env::var("SOLANA_CLUSTER") {
            self.cluster = match v.as_str() {
                "mainnet-beta" => Cluster::MainnetBeta,
                "devnet" => Cluster::Devnet,
                "localnet" => Cluster::Localnet,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "SOLANA_CLUSTER",
                        reason: format!("unknown cluster {other}"),
                    }
                    .into())
                }
            };
        }
        // Canonical names win; SOLANA_* aliases support the operator's shared .env.
        for key in [
            "RPC_HTTP_URL",
            "SOLANA_RPC_PRIMARY",
            "SOLANA_RPC_URL",
            "ALCHEMY_RPC_URL",
            "ALCHEMY_SOLANA_RPC_1",
            "HELIUS_RPC_URL",
            "HELIUS_RPC_URL_1",
            "SOLAMI_RPC_2",
            "SHYFT_RPC_URL",
            "NODIT_SOLANA_RPC_URL",
            "SOLANA_PUBLICNODE_RPC",
            "ONFINALITY_RPC_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    self.rpc_http_url = Some(value.trim().to_string());
                    break;
                }
            }
        }
        let mut rpc_fallbacks = self.rpc_http_fallback_urls.clone();
        for key in ["RPC_HTTP_FALLBACK_URLS", "SOLANA_RPC_FALLBACK_URLS"] {
            if let Ok(value) = std::env::var(key) {
                rpc_fallbacks.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(str::to_string),
                );
            }
        }
        for index in 1..=8 {
            if let Ok(value) = std::env::var(format!("SOLANA_RPC_FALLBACK_{index}")) {
                if !value.trim().is_empty() {
                    rpc_fallbacks.push(value.trim().to_string());
                }
            }
        }
        // Provider-specific keys from the local key-filter inventory. Only
        // HTTP JSON-RPC endpoints belong here; non-RPC feeds are excluded.
        for key in [
            "SOLAMI_RPC_2",
            "ALCHEMY_SOLANA_RPC_1",
            "HELIUS_RPC_URL_1",
            "HELIUS_RPC_URL_2",
            "SHYFT_RPC_URL",
            "NODIT_SOLANA_RPC_URL",
            "SOLANA_PUBLICNODE_RPC",
            "ONFINALITY_RPC_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    rpc_fallbacks.push(value.trim().to_string());
                }
            }
        }
        let primary_rpc = self.rpc_http_url.clone();
        let mut seen_rpc = HashSet::new();
        self.rpc_http_fallback_urls = rpc_fallbacks
            .into_iter()
            .filter(|u| Some(u.as_str()) != primary_rpc.as_deref())
            .filter(|u| seen_rpc.insert(u.clone()))
            .collect();
        for key in [
            "WS_URL",
            "SOLANA_WS_PRIMARY",
            "HELIUS_WS_URL",
            "HELIUS_WS_URL_1",
            "SOLANA_MAINNET_PUBLIC_WS",
            "SOLANA_PUBLICNODE_WS",
            "ALCHEMY_WS_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    self.ws_url = Some(value.trim().to_string());
                    break;
                }
            }
        }
        let mut ws_fallbacks = self.ws_fallback_urls.clone();
        for key in ["WS_FALLBACK_URLS", "SOLANA_WS_RPC_FALLBACK_URLS"] {
            if let Ok(value) = std::env::var(key) {
                ws_fallbacks.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(str::to_string),
                );
            }
        }
        // The supplied SOLANA_WS_FALLBACK_2 is a PumpPortal event socket, not JSON-RPC PubSub.
        for key in ["SOLANA_WS_FALLBACK_1", "SOLANA_WS_RPC_FALLBACK_1"] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    ws_fallbacks.push(value.trim().to_string());
                }
            }
        }
        for index in 2..=8 {
            if let Ok(value) = std::env::var(format!("SOLANA_WS_RPC_FALLBACK_{index}")) {
                if !value.trim().is_empty() {
                    ws_fallbacks.push(value.trim().to_string());
                }
            }
        }
        // Only known JSON-RPC PubSub endpoints are eligible WS failovers.
        // Shyft/Alchemy custom sockets and PumpPortal event feeds are not
        // interchangeable with Solana accountSubscribe/slotSubscribe.
        for key in [
            "HELIUS_WS_URL",
            "HELIUS_WS_URL_1",
            "HELIUS_WS_URL_2",
            "SOLANA_MAINNET_PUBLIC_WS",
            "SOLANA_PUBLICNODE_WS",
            "ALCHEMY_WS_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    ws_fallbacks.push(value.trim().to_string());
                }
            }
        }
        let primary_ws = self.ws_url.clone();
        let mut seen_ws = HashSet::new();
        self.ws_fallback_urls = ws_fallbacks
            .into_iter()
            .filter(|u| Some(u.as_str()) != primary_ws.as_deref())
            .filter(|u| seen_ws.insert(u.clone()))
            .collect();
        if let Ok(v) = std::env::var("SIGNER_BACKEND") {
            self.signer_backend = match v.as_str() {
                "disabled" => SignerBackend::Disabled,
                "file" => SignerBackend::FileKeypair,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "SIGNER_BACKEND",
                        reason: format!("unknown backend {other}"),
                    }
                    .into())
                }
            };
        }
        if let Ok(v) = std::env::var("ENABLE_LIVE_SUBMIT") {
            self.enable_live_submit = v == "true";
        }
        if let Ok(v) = std::env::var("KEYPAIR_PATH") {
            if !v.trim().is_empty() {
                self.keypair_path = Some(v.trim().to_string());
            }
        }
        if let Ok(v) = std::env::var("WALLET_PUBKEY") {
            if !v.trim().is_empty() {
                self.wallet_pubkey =
                    Some(
                        Pubkey::from_str(v.trim()).map_err(|err| ConfigError::InvalidValue {
                            field: "WALLET_PUBKEY",
                            reason: format!("invalid public key: {err}"),
                        })?,
                    );
            }
        }
        if let Ok(v) = std::env::var("JITO_BLOCK_ENGINE_URL") {
            if !v.is_empty() {
                self.jito.block_engine_url = v;
            }
        }
        if let Ok(v) = std::env::var("JITO_BUNDLE_ENABLED") {
            self.jito.bundle_enabled = v == "true";
        }
        if let Ok(v) = std::env::var("JITO_DBI_URL") {
            if !v.is_empty() {
                self.jito.dbi_url = Some(v);
            }
        }
        if let Ok(v) = std::env::var("JITO_DBI_UUID") {
            if !v.is_empty() {
                self.jito.dbi_auth_uuid = Some(SecretString::new(v));
            }
        }
        if let Some(v) = env_u64("MAX_DAILY_LOSS_LAMPORTS", "MAX_DAILY_LOSS_LAMPORTS")? {
            self.risk.max_daily_loss_lamports = v;
        }
        if let Some(v) = env_u64("MAX_TRADES_PER_MINUTE", "MAX_TRADES_PER_MINUTE")? {
            self.risk.max_trades_per_minute =
                u32::try_from(v).map_err(|_| ConfigError::InvalidValue {
                    field: "MAX_TRADES_PER_MINUTE",
                    reason: "must fit u32".to_string(),
                })?;
        }
        if let Some(v) = env_i128("MIN_NET_PROFIT_RAW", "MIN_NET_PROFIT_RAW")? {
            self.risk.min_net_profit_raw = v;
        }
        if let Some(v) = env_u64("MAX_NOTIONAL_RAW", "MAX_NOTIONAL_RAW")? {
            self.risk.max_notional_raw = v;
        }
        if let Some(v) = env_u64("MAX_SLIPPAGE_BPS", "MAX_SLIPPAGE_BPS")? {
            self.risk.max_slippage_bps = v;
        }
        if let Some(v) = env_u64("MAX_STALENESS_SLOTS", "MAX_STALENESS_SLOTS")? {
            self.risk.max_staleness_slots = v;
        }
        if let Some(v) = env_u64("MAX_SLOT_SKEW", "MAX_SLOT_SKEW")? {
            self.risk.max_slot_skew = v;
        }
        if let Some(v) = env_u64("ACCOUNT_REFRESH_SECS", "ACCOUNT_REFRESH_SECS")? {
            self.strategy.account_refresh_secs = v;
        }
        if let Some(v) = env_u64("MAX_PRIORITY_FEE_LAMPORTS", "MAX_PRIORITY_FEE_LAMPORTS")? {
            self.risk.max_priority_fee_lamports = v;
        }
        if let Some(v) = env_u64("MAX_TIP_LAMPORTS", "MAX_TIP_LAMPORTS")? {
            self.risk.max_tip_lamports = v;
        }
        if let Some(v) = env_u64(
            "BORROW_OPTIMIZER_MAX_EVALUATIONS",
            "BORROW_OPTIMIZER_MAX_EVALUATIONS",
        )? {
            self.strategy.optimizer_candidates =
                usize::try_from(v).map_err(|_| ConfigError::InvalidValue {
                    field: "BORROW_OPTIMIZER_MAX_EVALUATIONS",
                    reason: "must fit usize".to_string(),
                })?;
        }
        if let Some(v) = env_u64(
            "BORROW_LIQUIDITY_UTILIZATION_BPS",
            "BORROW_LIQUIDITY_UTILIZATION_BPS",
        )? {
            self.strategy.borrow_liquidity_utilization_bps = v;
        }
        if let Some(v) = env_u64("BORROW_DEPTH_SAFETY_BPS", "BORROW_DEPTH_SAFETY_BPS")? {
            self.strategy.borrow_depth_safety_bps = v;
        }
        if let Some(v) = env_u64("PRIORITY_FEE_PERCENTILE_BPS", "PRIORITY_FEE_PERCENTILE_BPS")? {
            self.strategy.priority_fee_percentile_bps =
                u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                    field: "PRIORITY_FEE_PERCENTILE_BPS",
                    reason: "must fit u16".to_string(),
                })?;
        }
        if let Some(v) = env_u64("PRIORITY_FEE_REFRESH_MS", "PRIORITY_FEE_REFRESH_MS")? {
            self.strategy.priority_fee_refresh_ms = v;
        }
        if let Some(v) = env_u64("RECONCILE_EVERY_N_CYCLES", "RECONCILE_EVERY_N_CYCLES")? {
            self.strategy.reconcile_every_n_cycles = v;
        }
        if let Some(v) = env_u64("MAX_RECONCILE_SLOT_DELTA", "MAX_RECONCILE_SLOT_DELTA")? {
            self.strategy.max_reconcile_slot_delta = v;
        }
        if let Ok(v) = std::env::var("METRICS_BIND") {
            if !v.is_empty() {
                self.strategy.metrics_bind = Some(v);
            }
        }
        self.validate()
    }

    pub fn validate(&self) -> ArbResult<Self> {
        for (field, url) in self
            .rpc_http_url
            .iter()
            .map(|url| ("RPC_HTTP_URL", url))
            .chain(
                self.rpc_http_fallback_urls
                    .iter()
                    .map(|url| ("RPC_HTTP_FALLBACK_URLS", url)),
            )
        {
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(ConfigError::InvalidValue {
                    field,
                    reason: "must use http:// or https://".to_string(),
                }
                .into());
            }
        }
        for (field, url) in self.ws_url.iter().map(|url| ("WS_URL", url)).chain(
            self.ws_fallback_urls
                .iter()
                .map(|url| ("WS_FALLBACK_URLS", url)),
        ) {
            if !(url.starts_with("wss://") || url.starts_with("ws://")) {
                return Err(ConfigError::InvalidValue {
                    field,
                    reason: "must use ws:// or wss://".to_string(),
                }
                .into());
            }
        }
        if self.enable_live_submit && !self.app_mode.allows_live_submission() {
            return Err(ConfigError::LiveSubmitForbidden(mode_name(self.app_mode)).into());
        }
        if self.app_mode.allows_live_submission() {
            if self.signer_backend == SignerBackend::Disabled || self.rpc_http_url.is_none() {
                return Err(ConfigError::LiveModeIncomplete.into());
            }
            if self.cluster == Cluster::MainnetBeta {
                if self.risk.max_notional_raw == 0 {
                    return Err(ConfigError::MainnetSafetyViolated.into());
                }
                if self.risk.min_net_profit_raw <= 0 {
                    return Err(ConfigError::MainnetSafetyViolated.into());
                }
                if self.risk.max_daily_loss_lamports == 0 || self.risk.max_trades_per_minute == 0 {
                    return Err(ConfigError::MainnetSafetyViolated.into());
                }
            }
        }
        if self.risk.max_message_size == 0 || self.risk.max_message_size > 4_096 {
            return Err(ConfigError::InvalidValue {
                field: "risk.max_message_size",
                reason: "v1 envelope limit is 4096 bytes".to_string(),
            }
            .into());
        }
        if self.risk.max_slippage_bps >= 10_000 {
            return Err(ConfigError::InvalidValue {
                field: "risk.max_slippage_bps",
                reason: "must be in 0..10_000 bps".to_string(),
            }
            .into());
        }
        if !(1..=10_000).contains(&self.strategy.borrow_liquidity_utilization_bps) {
            return Err(ConfigError::InvalidValue {
                field: "strategy.borrow_liquidity_utilization_bps",
                reason: "must be in 1..=10_000 bps".to_string(),
            }
            .into());
        }
        if !(1..=10_000).contains(&self.strategy.borrow_depth_safety_bps) {
            return Err(ConfigError::InvalidValue {
                field: "strategy.borrow_depth_safety_bps",
                reason: "must be in 1..=10_000 bps".to_string(),
            }
            .into());
        }
        if self.risk.loaded_accounts_data_size_limit == 0 {
            return Err(ConfigError::InvalidValue {
                field: "risk.loaded_accounts_data_size_limit",
                reason: "must be > 0: v1 budgets zero when unset".to_string(),
            }
            .into());
        }
        if self.jito.bundle_enabled && self.jito.tip_accounts.is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "jito.tip_accounts",
                reason: "bundle dispatch requires at least one tip account".to_string(),
            }
            .into());
        }
        if !self.jito.block_engine_url.starts_with("https://") {
            return Err(ConfigError::InvalidValue {
                field: "jito.block_engine_url",
                reason: "must be an https URL".to_string(),
            }
            .into());
        }
        match (&self.jito.dbi_url, &self.jito.dbi_auth_uuid) {
            (None, None) => {}
            (Some(url), Some(uuid))
                if (url.starts_with("http://") || url.starts_with("https://"))
                    && !uuid.expose_secret().trim().is_empty() => {}
            (Some(_), Some(_)) => {
                return Err(ConfigError::InvalidValue {
                    field: "jito.dbi_url / jito.dbi_auth_uuid",
                    reason: "DBI URL must be http(s) and DBI UUID must be non-empty".to_string(),
                }
                .into());
            }
            _ => {
                return Err(ConfigError::InvalidValue {
                    field: "jito.dbi_url / jito.dbi_auth_uuid",
                    reason: "configure both JITO_DBI_URL and JITO_DBI_UUID, or neither".to_string(),
                }
                .into());
            }
        }
        if self.risk.compute_unit_limit == 0 || self.risk.compute_unit_limit > 1_400_000 {
            return Err(ConfigError::InvalidValue {
                field: "risk.compute_unit_limit",
                reason: "must be in 1..=1_400_000".to_string(),
            }
            .into());
        }
        if self.risk.max_bin_arrays_per_swap == 0 || self.risk.max_bin_arrays_per_swap > 32 {
            return Err(ConfigError::InvalidValue {
                field: "risk.max_bin_arrays_per_swap",
                reason: "must be in 1..=32".to_string(),
            }
            .into());
        }
        if self.meteora.quote_bin_arrays_take == 0
            || usize::from(self.meteora.quote_bin_arrays_take) > self.risk.max_bin_arrays_per_swap
        {
            return Err(ConfigError::InvalidValue {
                field: "meteora.quote_bin_arrays_take",
                reason: "must be in 1..=risk.max_bin_arrays_per_swap".to_string(),
            }
            .into());
        }
        if let Some(bps) = self.strategy.jito_tip_profit_bps {
            if bps > 10_000 {
                return Err(ConfigError::InvalidValue {
                    field: "strategy.jito_tip_profit_bps",
                    reason: "must be in 0..=10_000 bps of gross profit".to_string(),
                }
                .into());
            }
        }
        if self.strategy.priority_fee_percentile_bps > 10_000 {
            return Err(ConfigError::InvalidValue {
                field: "strategy.priority_fee_percentile_bps",
                reason: "must be in 0..=10_000 bps".to_string(),
            }
            .into());
        }
        if self.strategy.priority_fee_refresh_ms == 0 {
            return Err(ConfigError::InvalidValue {
                field: "strategy.priority_fee_refresh_ms",
                reason: "must be > 0".to_string(),
            }
            .into());
        }
        if self.strategy.landing_ewma_alpha_bps > 10_000 {
            return Err(ConfigError::InvalidValue {
                field: "strategy.landing_ewma_alpha_bps",
                reason: "must be in 0..=10_000 bps".to_string(),
            }
            .into());
        }
        if self.strategy.landing_min_samples == 0 {
            return Err(ConfigError::InvalidValue {
                field: "strategy.landing_min_samples",
                reason: "must be >= 1".to_string(),
            }
            .into());
        }
        if self.strategy.landing_prior_bps > 10_000 {
            return Err(ConfigError::InvalidValue {
                field: "strategy.landing_prior_bps",
                reason: "must be in 0..=10_000 bps".to_string(),
            }
            .into());
        }
        if let Some(bind) = &self.strategy.metrics_bind {
            if bind.is_empty() || !bind.contains(':') {
                return Err(ConfigError::InvalidValue {
                    field: "strategy.metrics_bind",
                    reason: "must be host:port".to_string(),
                }
                .into());
            }
        }
        if matches!(self.signer_backend, SignerBackend::FileKeypair) && self.keypair_path.is_none()
        {
            return Err(ConfigError::InvalidValue {
                field: "signer_backend",
                reason: "file backend requires keypair_path".to_string(),
            }
            .into());
        }
        if self.kamino.reserve != Pubkey::default()
            && !self.strategy.loops.is_empty()
            && !self
                .strategy
                .loops
                .iter()
                .any(|l| l.flash_reserve == self.kamino.reserve)
        {
            return Err(ConfigError::InvalidValue {
                field: "kamino.reserve",
                reason: "configured reserve is not used by any strategy.loops entry".to_string(),
            }
            .into());
        }
        Ok(self.clone())
    }

    pub fn load_or_default(path: Option<&str>) -> ArbResult<Self> {
        let cfg = match path {
            Some(p) => Config::load_file(p)?,
            None => Config::default(),
        };
        cfg.with_env_overrides()
    }
}

fn mode_name(mode: AppMode) -> &'static str {
    match mode {
        AppMode::ReadOnly => "read-only",
        AppMode::Shadow => "shadow",
        AppMode::Canary => "canary",
        AppMode::Production => "production",
    }
}

/// Parses an optional non-empty environment variable as a `u64`.
fn env_u64(name: &str, field: &'static str) -> ArbResult<Option<u64>> {
    match std::env::var(name) {
        Ok(raw) if !raw.is_empty() => raw.parse::<u64>().map(Some).map_err(|_| {
            ConfigError::InvalidValue {
                field,
                reason: format!("invalid u64: {raw}"),
            }
            .into()
        }),
        _ => Ok(None),
    }
}

fn env_i128(name: &str, field: &'static str) -> ArbResult<Option<i128>> {
    match std::env::var(name) {
        Ok(raw) if !raw.is_empty() => raw.parse::<i128>().map(Some).map_err(|_| {
            ConfigError::InvalidValue {
                field,
                reason: format!("invalid i128: {raw}"),
            }
            .into()
        }),
        _ => Ok(None),
    }
}

pub mod pubkey_vec_serde {
    use super::*;

    pub fn serialize<S: Serializer>(v: &[Pubkey], s: S) -> Result<S::Ok, S::Error> {
        let strs: Vec<String> = v.iter().map(|p| p.to_string()).collect();
        strs.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Pubkey>, D::Error> {
        let raw: Vec<String> = Vec::deserialize(d)?;
        raw.iter()
            .map(|s| Pubkey::from_str(s).map_err(serde::de::Error::custom))
            .collect()
    }
}

pub mod pubkey_opt_serde {
    use super::*;

    pub fn serialize<S: Serializer>(v: &Option<Pubkey>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(pk) => s.serialize_some(&pk.to_string()),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Pubkey>, D::Error> {
        let raw: Option<String> = Option::deserialize(d)?;
        match raw {
            None => Ok(None),
            Some(s) => Pubkey::from_str(&s)
                .map(Some)
                .map_err(serde::de::Error::custom),
        }
    }
}

/// Load a config from an explicit JSON string (used by apps/tests).
pub fn parse_json(raw: &str) -> ArbResult<Config> {
    let cfg: Config = serde_json::from_str(raw)?;
    cfg.validate()
}

/// Load a config from a file path (used by apps).
pub fn load_file(path: &Path) -> ArbResult<Config> {
    Config::load_file(path.to_string_lossy().as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_errors::ArbError;
    use std::str::FromStr;
    use std::sync::{Mutex, MutexGuard};

    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn env_test_lock() -> MutexGuard<'static, ()> {
        ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn defaults_are_read_only_and_safe() {
        let cfg = Config::default().validate().unwrap();
        assert_eq!(cfg.app_mode, AppMode::ReadOnly);
        assert!(!cfg.enable_live_submit);
        assert_eq!(cfg.risk.min_net_profit_raw, 0);
        assert_eq!(cfg.risk.max_notional_raw, 0);
        assert_eq!(cfg.risk.max_slippage_bps, 0);
        assert_eq!(cfg.risk.max_priority_fee_lamports, 0);
        assert_eq!(cfg.risk.max_tip_lamports, 0);
        assert_eq!(cfg.strategy.optimizer_candidates, 128);
        assert_eq!(cfg.strategy.borrow_liquidity_utilization_bps, 5_000);
        assert_eq!(cfg.strategy.borrow_depth_safety_bps, 10_000);
    }

    #[test]
    fn runtime_env_overrides_drive_the_full_unlock_policy() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "SOLANA_CLUSTER",
            "RPC_HTTP_URL",
            "SIGNER_BACKEND",
            "KEYPAIR_PATH",
            "ENABLE_LIVE_SUBMIT",
            "MIN_NET_PROFIT_RAW",
            "MAX_NOTIONAL_RAW",
            "MAX_SLIPPAGE_BPS",
            "MAX_STALENESS_SLOTS",
            "MAX_SLOT_SKEW",
            "ACCOUNT_REFRESH_SECS",
            "BORROW_OPTIMIZER_MAX_EVALUATIONS",
            "BORROW_LIQUIDITY_UTILIZATION_BPS",
            "BORROW_DEPTH_SAFETY_BPS",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var_os(key)))
            .collect();
        unsafe {
            std::env::set_var("APP_MODE", "live");
            std::env::set_var("SOLANA_CLUSTER", "devnet");
            std::env::set_var("RPC_HTTP_URL", "https://rpc.example");
            std::env::set_var("SIGNER_BACKEND", "file");
            std::env::set_var("KEYPAIR_PATH", "/tmp/keypair.json");
            std::env::set_var("ENABLE_LIVE_SUBMIT", "true");
            std::env::set_var("MIN_NET_PROFIT_RAW", "123456789");
            std::env::set_var("MAX_NOTIONAL_RAW", "42000000000");
            std::env::set_var("MAX_SLIPPAGE_BPS", "120");
            std::env::set_var("MAX_STALENESS_SLOTS", "4");
            std::env::set_var("MAX_SLOT_SKEW", "1");
            std::env::set_var("ACCOUNT_REFRESH_SECS", "30");
            std::env::set_var("BORROW_OPTIMIZER_MAX_EVALUATIONS", "0");
            std::env::set_var("BORROW_LIQUIDITY_UTILIZATION_BPS", "2500");
            std::env::set_var("BORROW_DEPTH_SAFETY_BPS", "8000");
        }
        let result = Config::default().with_env_overrides();
        unsafe {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
        let cfg = result.expect("live-unlock config validates");
        assert_eq!(cfg.app_mode, AppMode::Production, "APP_MODE=live alias");
        assert!(cfg.enable_live_submit);
        assert_eq!(cfg.risk.min_net_profit_raw, 123_456_789);
        assert_eq!(cfg.risk.max_notional_raw, 42_000_000_000);
        assert_eq!(cfg.risk.max_slippage_bps, 120);
        assert_eq!(cfg.risk.max_staleness_slots, 4);
        assert_eq!(cfg.risk.max_slot_skew, 1);
        assert_eq!(cfg.strategy.account_refresh_secs, 30);
        assert_eq!(cfg.strategy.optimizer_candidates, 0);
        assert_eq!(cfg.strategy.borrow_liquidity_utilization_bps, 2_500);
        assert_eq!(cfg.strategy.borrow_depth_safety_bps, 8_000);
    }

    #[test]
    fn underscores_are_rejected_in_numeric_env_values() {
        let _env_guard = env_test_lock();
        let key = "MIN_NET_PROFIT_RAW";
        let previous = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, "42_000_000_000");
        }
        let result = Config::default().with_env_overrides();
        unsafe {
            match previous {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        assert!(
            result.is_err(),
            "underscore literals are invalid i128 env values"
        );
    }

    #[test]
    fn operator_env_aliases_build_distinct_rpc_and_pubsub_pools() {
        let _env_guard = env_test_lock();
        let keys = [
            "RPC_HTTP_URL",
            "SOLANA_RPC_PRIMARY",
            "SOLANA_RPC_URL",
            "ALCHEMY_RPC_URL",
            "HELIUS_RPC_URL",
            "ONFINALITY_RPC_URL",
            "RPC_HTTP_FALLBACK_URLS",
            "SOLANA_RPC_FALLBACK_URLS",
            "SOLANA_RPC_FALLBACK_1",
            "SOLANA_RPC_FALLBACK_2",
            "SOLANA_RPC_FALLBACK_3",
            "SOLANA_RPC_FALLBACK_4",
            "SOLANA_RPC_FALLBACK_5",
            "SOLANA_RPC_FALLBACK_6",
            "SOLANA_RPC_FALLBACK_7",
            "SOLANA_RPC_FALLBACK_8",
            "WS_URL",
            "SOLANA_WS_PRIMARY",
            "HELIUS_WS_URL",
            "ALCHEMY_WS_URL",
            "WS_FALLBACK_URLS",
            "SOLANA_WS_RPC_FALLBACK_URLS",
            "SOLANA_WS_FALLBACK_1",
            "SOLANA_WS_FALLBACK_2",
            "SOLANA_WS_RPC_FALLBACK_2",
            "SOLANA_WS_RPC_FALLBACK_3",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var_os(key)))
            .collect();
        unsafe {
            for key in keys {
                std::env::set_var(key, "");
            }
            std::env::set_var("SOLANA_RPC_PRIMARY", "https://rpc.primary.example");
            std::env::set_var("SOLANA_RPC_FALLBACK_1", "https://rpc.backup.example");
            std::env::set_var("SOLANA_RPC_FALLBACK_2", "https://rpc.backup-2.example");
            std::env::set_var(
                "ONFINALITY_RPC_URL",
                "https://solana.api.onfinality.example/rpc?apikey=test",
            );
            std::env::set_var("SOLANA_WS_PRIMARY", "wss://ws.primary.example");
            std::env::set_var("SOLANA_WS_RPC_FALLBACK_URLS", "wss://ws.alt.example");
            std::env::set_var("SOLANA_WS_FALLBACK_1", "wss://ws.solami.example");
            std::env::set_var(
                "SOLANA_WS_FALLBACK_2",
                "wss://pumpportal.example/product-stream",
            );
            std::env::set_var("HELIUS_WS_URL", "wss://ws.helius.example");
        }
        let result = Config::default().with_env_overrides();
        unsafe {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
        let cfg = result.expect("operator endpoint aliases should validate");
        assert_eq!(
            cfg.rpc_http_url.as_deref(),
            Some("https://rpc.primary.example")
        );
        assert_eq!(
            cfg.rpc_http_fallback_urls,
            vec![
                "https://rpc.backup.example",
                "https://rpc.backup-2.example",
                "https://solana.api.onfinality.example/rpc?apikey=test"
            ]
        );
        assert_eq!(cfg.ws_url.as_deref(), Some("wss://ws.primary.example"));
        assert_eq!(
            cfg.ws_fallback_urls,
            vec![
                "wss://ws.alt.example",
                "wss://ws.solami.example",
                "wss://ws.helius.example"
            ]
        );
        assert!(!cfg
            .ws_fallback_urls
            .iter()
            .any(|url| url.contains("pumpportal")));
    }

    #[test]
    fn http_rpc_primary_and_fallbacks_require_http_schemes() {
        let valid = Config {
            rpc_http_url: Some("https://primary.example".into()),
            rpc_http_fallback_urls: vec!["https://backup.example".into()],
            ..Config::default()
        };
        assert!(valid.validate().is_ok());
        let invalid = Config {
            rpc_http_url: Some("wss://wrong.example".into()),
            ..Config::default()
        };
        assert!(invalid.validate().is_err());
        let invalid_backup = Config {
            rpc_http_fallback_urls: vec!["wss://wrong.example".into()],
            ..Config::default()
        };
        assert!(invalid_backup.validate().is_err());
    }

    #[test]
    fn websocket_endpoints_require_a_websocket_scheme() {
        let cfg = Config {
            ws_url: Some("https://rpc.example".into()),
            ..Config::default()
        };
        assert!(cfg.validate().is_err());

        let cfg = Config {
            ws_url: Some("wss://primary.example".into()),
            ws_fallback_urls: vec!["wss://backup.example".into()],
            ..Config::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn live_submit_forbidden_in_read_only() {
        let cfg = Config {
            enable_live_submit: true,
            ..Config::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn canary_requires_signer_and_rpc() {
        let cfg = Config {
            app_mode: AppMode::Canary,
            enable_live_submit: true,
            ..Config::default()
        };
        assert!(matches!(
            cfg.validate(),
            Err(ArbError::Config(ConfigError::LiveModeIncomplete))
        ));
    }

    #[test]
    fn message_size_cap_is_hard() {
        let cfg = Config {
            risk: RiskConfig {
                max_message_size: 5_000,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        assert!(cfg.validate().is_err());
        let ok = Config {
            risk: RiskConfig {
                max_message_size: 4_096,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn jito_defaults_are_canonical_mainnet() {
        let cfg = Config::default();
        assert_eq!(cfg.jito.tip_accounts.len(), 8);
        assert!(!cfg.jito.bundle_enabled);
        assert!(cfg.jito.block_engine_url.contains("mainnet.block-engine"));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dbi_requires_endpoint_and_separate_nonempty_credential() {
        let partial = Config {
            jito: JitoConfig {
                dbi_url: Some("http://ams.mainnet.bam.jito.wtf:9090/api/v1/bundles".into()),
                ..JitoConfig::default()
            },
            ..Config::default()
        };
        assert!(partial.validate().is_err());

        let complete = Config {
            jito: JitoConfig {
                dbi_url: Some("http://ams.mainnet.bam.jito.wtf:9090/api/v1/bundles".into()),
                dbi_auth_uuid: Some(SecretString::new("test-dbi-uuid".into())),
                ..JitoConfig::default()
            },
            ..Config::default()
        };
        assert!(complete.validate().is_ok());
    }

    #[test]
    fn dbi_secret_debug_output_is_redacted() {
        let secret = SecretString::new("do-not-log-this-uuid".into());
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        let config = JitoConfig {
            dbi_auth_uuid: Some(secret),
            ..JitoConfig::default()
        };
        assert!(!format!("{config:?}").contains("do-not-log-this-uuid"));
    }

    #[test]
    fn json_round_trip() {
        let json = r#"{
            "cluster": "mainnet-beta",
            "app_mode": "shadow",
            "wallet_pubkey": "11111111111111111111111111111111",
            "kamino": { "reserve": "11111111111111111111111111111111" },
            "risk": { "min_net_profit_raw": 1000, "max_notional_raw": 5000000 }
        }"#;
        let cfg = parse_json(json).unwrap();
        assert_eq!(
            cfg.kamino.reserve,
            Pubkey::from_str("11111111111111111111111111111111").unwrap()
        );
        assert_eq!(cfg.risk.min_net_profit_raw, 1000);
        assert_eq!(cfg.app_mode, AppMode::Shadow);
    }

    #[test]
    fn meteora_quote_bin_array_count_is_bounded_by_risk_cap() {
        let valid = Config {
            meteora: MeteoraConfig {
                quote_bin_arrays_take: 3,
                ..MeteoraConfig::default()
            },
            risk: RiskConfig {
                max_bin_arrays_per_swap: 4,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        assert!(valid.validate().is_ok());

        let invalid = Config {
            meteora: MeteoraConfig {
                quote_bin_arrays_take: 5,
                ..MeteoraConfig::default()
            },
            risk: RiskConfig {
                max_bin_arrays_per_swap: 4,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn landing_prior_must_be_a_probability() {
        let valid = Config {
            strategy: StrategyConfig {
                landing_prior_bps: 10_000,
                ..StrategyConfig::default()
            },
            ..Config::default()
        };
        assert!(valid.validate().is_ok());

        let invalid = Config {
            strategy: StrategyConfig {
                landing_prior_bps: 10_001,
                ..StrategyConfig::default()
            },
            ..Config::default()
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn unknown_fields_rejected() {
        let json = r#"{ "not_a_field": true }"#;
        assert!(parse_json(json).is_err());
    }

    fn loop_json(reserve: &str) -> String {
        format!(
            r#"{{"flash_reserve":"{reserve}","loan_mint":"So11111111111111111111111111111111111111112","pool_a":"LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo","pool_b":"LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo"}}"#
        )
    }

    #[test]
    fn damm_config_defaults_to_pinned_program() {
        let cfg = Config::default().validate().unwrap();
        assert_eq!(cfg.damm.program_id, pins::damm_program_id());
    }

    #[test]
    fn damm_config_program_id_overridable_and_unknown_fields_rejected() {
        let custom = "11111111111111111111111111111111";
        let json = format!(r#"{{"damm":{{"program_id":"{custom}"}}}}"#);
        let cfg = parse_json(&json).unwrap();
        assert_eq!(cfg.damm.program_id.to_string(), custom);

        let json = r#"{"damm":{"reserve":"11111111111111111111111111111111"}}"#;
        assert!(parse_json(json).is_err());
    }

    #[test]
    fn kamino_reserve_must_match_a_loop() {
        let reserve = "9yMwSDDbW3gcuLZmJbaTBuKpTkuEFGgcPM2rUVwXq1dr";
        let ok = format!(
            r#"{{"kamino":{{"reserve":"{reserve}"}},"strategy":{{"loops":[{}]}}}}"#,
            loop_json(reserve)
        );
        assert!(parse_json(&ok).is_ok());

        let other = "3rBZ9qmWPNdfHFRD6pkGzmSHcSCpjpcrMHJkvG6UM7iw";
        let bad = format!(
            r#"{{"kamino":{{"reserve":"{reserve}"}},"strategy":{{"loops":[{}]}}}}"#,
            loop_json(other)
        );
        let err = parse_json(&bad).unwrap_err();
        assert!(format!("{err}").contains("kamino.reserve"));
    }
}
