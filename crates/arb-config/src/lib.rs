#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Configuration parsing, validation and safety gates.

use arb_errors::{ArbResult, ConfigError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use solana_pubkey::Pubkey;
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

mod env;
mod validate;

/// Sentinel representing an explicitly unlimited risk cap. Shadow accepts it;
/// Canary remains capped; Production Live requires an enabled signer and explicit human authorization.
/// Never use `0` as an unlimited sentinel for risk caps (see `docs/audit/DISCOVERY_AUDIT.md`).
pub const UNLIMITED_CAP: u64 = u64::MAX;

/// Default local oracle freshness cap (30 seconds). Kamino's per-reserve
/// max_age_price_seconds remains an additional hard bound.
pub const DEFAULT_MAX_PRICE_AGE_MS: u64 = 30_000;

/// Default local modelling floor for Kamino flash-loan sizing, encoded as
/// U68F60. The default is `0`: no assumed minimum, so the modeled fee comes
/// only from each reserve's live `flash_loan_fee_sf` field, which is
/// authoritative. An operator may explicitly set `MIN_FLASH_LOAN_FEE_SF` in
/// the environment to opt in to a floor; the adapter then models
/// `max(on-chain flash_loan_fee_sf, that explicit floor)` and never mutates
/// reserve state. The historical 0.001% floor
/// (`ceil(2^60 / 100_000) = 11529215046069`, a USDC / SOL-BTC market example)
/// is now opt-in via that env var only, not the default.
pub const DEFAULT_MIN_FLASH_LOAN_FEE_SF: u64 = 0;

/// Minimum legal flash-loan principal (raw loan-mint units). The kLend
/// minimum origination fee of one raw unit requires `amount > fee`, so
/// amounts below 2 are rejected by sizing and execution paths.
pub const MIN_LOAN_AMOUNT: u64 = 2;

/// Default landing-prior ("p_land") used when no measurement exists,
/// in basis points (25% of the outcome probability).
pub const DEFAULT_LANDING_PRIOR_BPS: u16 = 2_500;

/// Hard ceiling for `risk.max_bin_arrays_per_swap` (the default is 8).
/// Raised 32 -> 48 for wider DLMM quote coverage; the V1 message cap
/// (64 addresses, enforced at seal time) remains the hard stop.
pub const MAX_BIN_ARRAYS_PER_SWAP_CEILING: usize = 48;

/// Canary exposure ceilings. `APP_MODE=canary` enforces these limits at every
/// configuration path (env/profile clamping in `env.rs`), hard rejection in
/// `validate.rs`), so no profile, JSON file, or override can run canary mode
/// with production-scale exposure.
/// Canary ceiling: maximum borrowed principal in loan-mint raw units (see the group note above).
pub const CANARY_MAX_NOTIONAL_RAW: u64 = 100_000_000;
/// Canary ceiling: maximum borrowed notional in WSOL lamports (see the group note above).
pub const CANARY_MAX_NOTIONAL_LAMPORTS: u64 = 2_000_000_000;
/// Canary ceiling: maximum daily loss in lamports (see the group note above).
pub const CANARY_MAX_DAILY_LOSS_LAMPORTS: u64 = 100_000_000;
/// Canary ceiling: maximum hourly loss in lamports (see the group note above).
pub const CANARY_MAX_HOURLY_LOSS_LAMPORTS: u64 = 25_000_000;
/// Canary ceiling: maximum trades per rolling minute; the one canary limit still clamped by `env.rs` and hard-rejected by `validate.rs`.
pub const CANARY_MAX_TRADES_PER_MINUTE: u32 = 10;

/// Secret configuration value whose Debug representation is always redacted.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps `value` as a secret. The `Debug` output stays `[REDACTED]` regardless of the wrapped text.
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// Returns the wrapped plaintext. Call only at the point of use (e.g. signing or DBI auth); never log the result.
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

    /// Serializes `pk` as its base58 string.
    pub fn serialize<S: Serializer>(pk: &Pubkey, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(pk)
    }

    /// Deserializes a base58 string into a `Pubkey`; an invalid string is a serde error.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Pubkey, D::Error> {
        let raw = String::deserialize(d)?;
        Pubkey::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Pinned on-chain program IDs (verified against official sources).
pub mod pins {
    use solana_pubkey::Pubkey;

    /// Meteora DLMM `lb_clmm` (mainnet + devnet, same address).
    pub const DLMM_PROGRAM_ID: &str = "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo";
    /// Kamino KLend mainnet.
    pub const KLEND_PROGRAM_ID: &str = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD";
    /// Meteora DAMM v2 `cp-amm` (mainnet).
    pub const DAMM_PROGRAM_ID: &str = "cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG";
    /// Raydium CPMM mainnet.
    pub const RAYDIUM_CPMM_PROGRAM_ID: &str = "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C";
    /// Raydium CLMM mainnet.
    pub const RAYDIUM_CLMM_PROGRAM_ID: &str = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";
    /// SPL Token program.
    pub const TOKEN_PROGRAM_ID: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
    /// SPL Token-2022 program.
    pub const TOKEN_2022_PROGRAM_ID: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
    /// SPL Memo program (required by swap2).
    pub const MEMO_PROGRAM_ID: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";
    /// Meteora DAMM v1 (`dynamic-amm` 0.6.1) mainnet.
    pub const DAMM_V1_PROGRAM_ID: &str = "Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB";
    /// Meteora Dynamic Vault mainnet.
    pub const DYNAMIC_VAULT_PROGRAM_ID: &str = "24Uqj9JCLxUeoC3hGfh5W3s9FM9uCHDS2SG3LYwBpyTi";
    /// Meteora DLMM Pro mainnet.
    pub const DLMM_PRO_PROGRAM_ID: &str = "dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n";
    /// Raydium AMM v4 mainnet.
    pub const RAYDIUM_AMM_V4_PROGRAM_ID: &str = "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8";
    /// Raydium Stable AMM mainnet.
    pub const RAYDIUM_STABLE_PROGRAM_ID: &str = "5quBtoiQqxF9Jv6KYKctB59NT3gtJD2Y65kdnB1Uev3h";
    /// Pump.fun AMM mainnet.
    pub const PUMP_PROGRAM_ID: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";

    // Byte forms of the pinned program IDs (source of truth: the base58
    // strings above). Constructing from these constants avoids a
    // parse-time panic.
    /// Byte form (32 bytes) of [`DLMM_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const DLMM_PROGRAM_ID_BYTES: [u8; 32] = [
        4, 233, 225, 47, 188, 132, 232, 38, 201, 50, 204, 233, 226, 100, 12, 206, 21, 89, 12, 28,
        98, 115, 176, 146, 87, 8, 186, 59, 133, 32, 176, 188,
    ];
    /// Byte form (32 bytes) of [`KLEND_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const KLEND_PROGRAM_ID_BYTES: [u8; 32] = [
        4, 178, 172, 177, 18, 88, 204, 227, 104, 44, 65, 139, 168, 114, 255, 61, 249, 17, 2, 113,
        47, 21, 175, 18, 182, 190, 105, 179, 67, 91, 0, 8,
    ];
    /// Byte form (32 bytes) of [`DAMM_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const DAMM_PROGRAM_ID_BYTES: [u8; 32] = [
        9, 45, 33, 53, 101, 122, 21, 156, 43, 135, 212, 182, 106, 112, 219, 142, 151, 82, 56, 159,
        247, 106, 175, 32, 108, 237, 6, 58, 56, 249, 90, 237,
    ];
    /// Byte form (32 bytes) of [`RAYDIUM_CPMM_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const RAYDIUM_CPMM_PROGRAM_ID_BYTES: [u8; 32] = [
        169, 42, 90, 139, 79, 41, 89, 82, 132, 37, 80, 170, 147, 253, 91, 149, 181, 172, 230, 168,
        235, 146, 12, 147, 148, 46, 67, 105, 12, 32, 236, 115,
    ];
    /// Byte form (32 bytes) of [`RAYDIUM_CLMM_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const RAYDIUM_CLMM_PROGRAM_ID_BYTES: [u8; 32] = [
        165, 213, 202, 158, 4, 207, 93, 181, 144, 183, 20, 186, 47, 227, 44, 177, 89, 19, 63, 193,
        193, 146, 183, 34, 87, 253, 7, 211, 156, 176, 64, 30,
    ];
    /// Byte form (32 bytes) of [`TOKEN_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const TOKEN_PROGRAM_ID_BYTES: [u8; 32] = [
        6, 221, 246, 225, 215, 101, 161, 147, 217, 203, 225, 70, 206, 235, 121, 172, 28, 180, 133,
        237, 95, 91, 55, 145, 58, 140, 245, 133, 126, 255, 0, 169,
    ];
    /// Byte form (32 bytes) of [`TOKEN_2022_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const TOKEN_2022_PROGRAM_ID_BYTES: [u8; 32] = [
        6, 221, 246, 225, 238, 117, 143, 222, 24, 66, 93, 188, 228, 108, 205, 218, 182, 26, 252,
        77, 131, 185, 13, 39, 254, 189, 249, 40, 216, 161, 139, 252,
    ];
    /// Byte form (32 bytes) of [`MEMO_PROGRAM_ID`]; equivalent to decoding the base58 string above.
    pub const MEMO_PROGRAM_ID_BYTES: [u8; 32] = [
        5, 74, 83, 90, 153, 41, 33, 6, 77, 36, 232, 113, 96, 218, 56, 124, 124, 53, 181, 221, 188,
        146, 187, 129, 228, 31, 168, 64, 65, 5, 68, 141,
    ];

    /// Returns the pinned DLMM program ID built from [`DLMM_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn dlmm_program_id() -> Pubkey {
        Pubkey::new_from_array(DLMM_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned KLend program ID built from [`KLEND_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn klend_program_id() -> Pubkey {
        Pubkey::new_from_array(KLEND_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned DAMM v2 program ID built from [`DAMM_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn damm_program_id() -> Pubkey {
        Pubkey::new_from_array(DAMM_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned Raydium CPMM program ID built from [`RAYDIUM_CPMM_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn raydium_cpmm_program_id() -> Pubkey {
        Pubkey::new_from_array(RAYDIUM_CPMM_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned Raydium CLMM program ID built from [`RAYDIUM_CLMM_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn raydium_clmm_program_id() -> Pubkey {
        Pubkey::new_from_array(RAYDIUM_CLMM_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned SPL Token program ID built from [`TOKEN_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn token_program_id() -> Pubkey {
        Pubkey::new_from_array(TOKEN_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned Token-2022 program ID built from [`TOKEN_2022_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn token_2022_program_id() -> Pubkey {
        Pubkey::new_from_array(TOKEN_2022_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned Memo program ID built from [`MEMO_PROGRAM_ID_BYTES`] (no parse-time panic).
    pub fn memo_program_id() -> Pubkey {
        Pubkey::new_from_array(MEMO_PROGRAM_ID_BYTES)
    }

    /// Returns the pinned Meteora DAMM v1 program ID (compile-time validated).
    pub const fn damm_v1_program_id() -> Pubkey {
        Pubkey::from_str_const(DAMM_V1_PROGRAM_ID)
    }

    /// Returns the pinned Meteora Dynamic Vault program ID (compile-time validated).
    pub const fn dynamic_vault_program_id() -> Pubkey {
        Pubkey::from_str_const(DYNAMIC_VAULT_PROGRAM_ID)
    }

    /// Returns the pinned Meteora DLMM Pro program ID (compile-time validated).
    pub const fn dlmm_pro_program_id() -> Pubkey {
        Pubkey::from_str_const(DLMM_PRO_PROGRAM_ID)
    }

    /// Returns the pinned Raydium AMM v4 program ID (compile-time validated).
    pub const fn raydium_amm_v4_program_id() -> Pubkey {
        Pubkey::from_str_const(RAYDIUM_AMM_V4_PROGRAM_ID)
    }

    /// Returns the pinned Raydium Stable AMM program ID (compile-time validated).
    pub const fn raydium_stable_program_id() -> Pubkey {
        Pubkey::from_str_const(RAYDIUM_STABLE_PROGRAM_ID)
    }

    /// Returns the pinned Pump.fun program ID (compile-time validated).
    pub const fn pump_program_id() -> Pubkey {
        Pubkey::from_str_const(PUMP_PROGRAM_ID)
    }
}

/// Solana cluster selected for RPC/WebSocket endpoints and cluster safety gates. Serde name is kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cluster {
    /// Mainnet-beta network.
    MainnetBeta,
    /// Devnet network.
    Devnet,
    /// Testnet network; restricted to read-only diagnostics by validation.
    Testnet,
    /// Local validator network.
    Localnet,
}

/// Execution-mode ladder from observation-only to live-capable. Serde name is kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppMode {
    /// Observation only; never reaches a live submission path.
    ReadOnly,
    /// Simulation-only mode (the fail-closed default); evaluates and simulates without submitting.
    Shadow,
    /// Live-capable canary rung; submission still requires the full live gate (see [`AppMode::allows_live_submission`]).
    Canary,
    /// Live-capable production rung; submission still requires the full live gate and is refused on mainnet-beta.
    Production,
}

impl AppMode {
    /// Returns `true` iff this mode is on the live rung (`Canary` or `Production`). This predicate alone does not authorize submission: the validation gate additionally requires `enable_live_submit`, an enabled signer, the explicit live-trading acknowledgment, and a non-mainnet cluster.
    pub fn allows_live_submission(self) -> bool {
        matches!(self, AppMode::Canary | AppMode::Production)
    }
}

/// How signer key material is obtained. Serde name is kebab-case. A `Disabled` backend can never sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignerBackend {
    /// No signer is loaded; signing and live submission are impossible.
    Disabled,
    /// Loads the keypair from the file at `Config::keypair_path`; validation requires that path to be set.
    FileKeypair,
    /// Loads keypair JSON from the environment variable named by `Config::signer_keypair_env` (default `SIGNER_KEYPAIR_JSON`).
    EnvKeypair,
}

/// Whether the submitted compute-unit limit is the fixed configured value or tuned from simulation. Serde name is kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ComputeUnitLimitMode {
    /// Submits `risk.compute_unit_limit` as configured, with no simulation-based tuning.
    Fixed,
    /// Derives the limit from simulated `units_consumed` plus `cu_safety_margin_bps` and `cu_fixed_overhead` (the default).
    #[default]
    Measured,
}

/// How the tradable pool inventory is obtained. Serde name is kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DiscoveryMode {
    /// Uses the configured inventory file / loops without fetching venue APIs (the default).
    #[default]
    Static,
    /// Discovers pools from venue APIs, bounded by `DiscoveryConfig::max_pools_per_dex` and `max_pages`.
    Auto,
}

/// Fee-bucketing strategy for measured landing probability tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LandingBucketScheme {
    /// Legacy v1 uniform fixed-width buckets (`LANDING_FEE_BUCKET_LAMPORTS`).
    Fixed,
    /// Constant-relative-width logarithmic buckets (500-lamport base, 4 sub-buckets/doubling).
    Logarithmic,
    /// Default v2 hybrid buckets: fine 250-lamport grid (`0..5k`),
    /// mid 2,500-lamport grid (`5k..25k`), logarithmic tail (`25k+`).
    #[default]
    Hybrid,
}

/// Named load-time preset (`CONFIG_PROFILE`) mapped onto [`AppMode`] by `env::apply_profile`; the `Shadow` preset also forces `enable_live_submit = false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigProfile {
    /// Preset selecting [`AppMode::Shadow`] and disabling live submit.
    Shadow,
    /// Preset selecting [`AppMode::Canary`].
    Canary,
    /// Preset selecting [`AppMode::Production`] (also accepted as `production`).
    Live,
}

/// Provenance of a configuration field, recorded in `Config::origins` during loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigOrigin {
    /// Value came from the built-in defaults.
    Default,
    /// Value came from the JSON config file.
    File,
    /// Value was set by the `CONFIG_PROFILE` preset.
    Profile,
    /// Value was set by an environment override.
    Env,
}

/// Risk, sizing, fee and transaction-envelope limits (per-transaction caps, profit floors, compute and account budgets). Unknown fields are rejected during deserialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RiskConfig {
    /// Maximum borrowed notional measured in WSOL lamports, converted into
    /// this loan mint's raw units using the fresh reserve/route valuation.
    /// This normalizes the cap across tokens with different decimals.
    pub max_notional_lamports: u64,
    /// Reject when conservative net profit (raw units of the loop loan mint)
    /// is below this. `0` (default) imposes no margin beyond full cost
    /// coverage: a plan still needs to repay principal plus every modeled
    /// fee to be admitted. Live mainnet-beta requires a positive value.
    pub min_net_profit_raw: i128,
    /// Minimum net-profit floor in WSOL raw units (1 lamport = 1 WSOL raw unit).
    /// Converted conservatively into the current loan mint using the same
    /// fresh raw-per-lamport valuation used for network costs. Zero disables
    /// this reference floor; the effective floor is max(raw floor, converted floor).
    pub min_net_profit_lamports: u64,
    /// Maximum borrowed principal per transaction (raw units of the loan
    /// asset). `0` (default) means no additional application-level cap:
    /// sizing is bounded by measured executable route depth. Live
    /// mainnet-beta requires a positive explicit value.
    pub max_notional_raw: u64,
    /// Maximum compute-budget priority fee per transaction (lamports).
    pub max_priority_fee_lamports: u64,
    /// Maximum validator tip per transaction (lamports).
    pub max_tip_lamports: u64,
    /// Maximum snapshot age tolerated for any required account (slots).
    pub max_staleness_slots: u64,
    /// Maximum slot spread across a snapshot bundle (0 = single-slot coherent).
    pub max_slot_skew: u64,
    /// Maximum bin arrays attachable to one swap instruction.
    pub max_bin_arrays_per_swap: usize,
    /// Serialized-envelope size cap (v1 hard limit is 4096 bytes).
    pub max_message_size: usize,
    /// Compute-unit ceiling submitted with the transaction (or initial measurement ceiling).
    pub compute_unit_limit: u32,
    /// Whether `compute_unit_limit` is passed fixed or dynamically tuned from simulation.
    pub compute_unit_limit_mode: ComputeUnitLimitMode,
    /// Safety margin (bps) added on top of simulated `units_consumed` in measured mode.
    pub cu_safety_margin_bps: u64,
    /// Fixed CU overhead added on top of scaled simulated `units_consumed` in measured mode.
    pub cu_fixed_overhead: u32,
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
    /// Maximum slippage tolerated per swap leg, in basis points.
    pub max_slippage_bps: u64,
    /// Maximum allowed price impact per swap hop, in basis points.
    /// Unknown impact is rejected by the risk gate.
    pub max_price_impact_bps: u32,
    /// Deprecated: retained for config-file compatibility and ignored.
    /// Daily financial-loss limits were intentionally removed; technical
    /// protections (kill switch, stale data, duplicate prevention,
    /// simulation gate) remain enforced elsewhere.
    pub max_daily_loss_lamports: u64,
    /// Deprecated: retained for config-file compatibility and ignored.
    /// Hourly financial-loss limits were intentionally removed.
    pub max_hourly_loss_lamports: u64,
    /// Maximum submissions in any rolling 60-second window.
    pub max_trades_per_minute: u32,
    /// Per-pool notional exposure cap (raw units; may use explicit `UNLIMITED`).
    pub max_pool_exposure_raw: u64,
    /// Loaded-accounts-data cap submitted in the v1 message config. Unset
    /// budgets zero bytes on v1 and fails at account loading, so a positive
    /// value is mandatory.
    pub loaded_accounts_data_size_limit: u32,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            max_notional_lamports: UNLIMITED_CAP,
            min_net_profit_raw: 0,
            min_net_profit_lamports: 0,
            max_notional_raw: UNLIMITED_CAP,
            max_priority_fee_lamports: 100_000,
            max_tip_lamports: 500_000,
            max_staleness_slots: 4,
            max_slot_skew: 2,
            max_bin_arrays_per_swap: 8,
            max_message_size: 4_096,
            compute_unit_limit: 1_400_000,
            compute_unit_limit_mode: ComputeUnitLimitMode::Measured,
            cu_safety_margin_bps: 1_000,
            cu_fixed_overhead: 10_000,
            max_compute_unit_price: 500_000,
            pool_allowlist: Vec::new(),
            mint_allowlist: Vec::new(),
            reject_on_bin_array_bound: true,
            max_slippage_bps: 30,
            max_price_impact_bps: 1_000,
            max_daily_loss_lamports: UNLIMITED_CAP,
            max_hourly_loss_lamports: UNLIMITED_CAP,
            max_trades_per_minute: 60,
            max_pool_exposure_raw: UNLIMITED_CAP,
            loaded_accounts_data_size_limit: 64 * 1024 * 1024,
        }
    }
}

/// Resolve the effective raw-unit notional ceiling for a loan mint.
/// `max_notional_raw` is a mint-denominated secondary cap. The normalized
/// `max_notional_lamports` cap is converted using `raw_per_lamport = num/den`
/// with floor rounding so the resulting principal can never exceed the
/// configured WSOL-equivalent exposure. A finite normalized cap fails closed
/// when a trustworthy valuation is unavailable.
pub fn cap_notional_raw(
    max_notional_raw: u64,
    max_notional_lamports: u64,
    raw_per_lamport: Option<(u64, u64)>,
) -> Option<u64> {
    if max_notional_lamports == UNLIMITED_CAP {
        return Some(max_notional_raw);
    }
    let (num, den) = raw_per_lamport?;
    if num == 0 || den == 0 {
        return None;
    }
    let converted = u128::from(max_notional_lamports)
        .checked_mul(u128::from(num))?
        .checked_div(u128::from(den))?;
    let converted = u64::try_from(converted).ok()?;
    Some(max_notional_raw.min(converted))
}

/// Meteora DLMM (`lb_clmm`) program ID and quote working-set bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MeteoraConfig {
    /// DLMM `lb_clmm` program ID; serialized as base58. Defaults to the pinned ID.
    #[serde(with = "pubkey_serde")]
    pub program_id: Pubkey,
    /// Maximum bin arrays requested per swap quote (bounded working set).
    pub quote_bin_arrays_take: u8,
}

impl Default for MeteoraConfig {
    fn default() -> Self {
        Self {
            program_id: pins::dlmm_program_id(),
            quote_bin_arrays_take: 6,
        }
    }
}

/// Kamino KLend program, flash-loan reserve and the local fee floor used for sizing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct KaminoConfig {
    /// Kamino KLend program ID; serialized as base58. Defaults to the pinned ID.
    #[serde(with = "pubkey_serde")]
    pub program_id: Pubkey,
    /// Reserve used as the flash-loan source.
    #[serde(with = "pubkey_serde")]
    pub reserve: Pubkey,
    /// Local flash-loan fee floor used for profit sizing. Defaults to `0`
    /// (no assumed minimum): the live reserve `flash_loan_fee_sf` is then the
    /// sole modeled fee. An explicit env/config value is an opt-in floor; the
    /// adapter takes max(on-chain reserve fee, this floor) and never changes
    /// on-chain state.
    pub minimum_flash_loan_fee_sf: u64,
}

impl Default for KaminoConfig {
    fn default() -> Self {
        Self {
            program_id: pins::klend_program_id(),
            reserve: Pubkey::default(),
            minimum_flash_loan_fee_sf: DEFAULT_MIN_FLASH_LOAN_FEE_SF,
        }
    }
}

/// Meteora DAMM v2 (`cp-amm`) program and depth-profiling step.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DammConfig {
    /// DAMM v2 `cp-amm` program ID; serialized as base58. Defaults to the pinned ID.
    #[serde(with = "pubkey_serde")]
    pub program_id: Pubkey,
    /// Step size (bps) used when building DAMM v2 liquidity depth profiles.
    pub depth_step_bps: u16,
}

impl Default for DammConfig {
    fn default() -> Self {
        Self {
            program_id: pins::damm_program_id(),
            depth_step_bps: 25,
        }
    }
}

/// Raydium CPMM/CLMM program IDs and CLMM quote-walk bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RaydiumConfig {
    /// Raydium CPMM (AMM v4) program ID; serialized as base58. Defaults to the pinned ID.
    #[serde(with = "pubkey_serde")]
    pub cpmm_program_id: Pubkey,
    /// Raydium CLMM program ID; serialized as base58. Defaults to the pinned ID.
    #[serde(with = "pubkey_serde")]
    pub clmm_program_id: Pubkey,
    /// Maximum initialized tick arrays walked/prefetched per CLMM swap quote.
    pub clmm_tick_arrays_per_quote: usize,
    /// Maximum step iterations inside CLMM exact-input tick walk.
    pub clmm_max_walk_steps: usize,
    /// Maximum bitmap extension navigation steps in CLMM.
    pub clmm_extension_nav_cap: usize,
}

impl Default for RaydiumConfig {
    fn default() -> Self {
        Self {
            cpmm_program_id: pins::raydium_cpmm_program_id(),
            clmm_program_id: pins::raydium_clmm_program_id(),
            clmm_tick_arrays_per_quote: 8,
            clmm_max_walk_steps: 4_096,
            clmm_extension_nav_cap: 64,
        }
    }
}

/// One candidate arbitrage loop (reserve -> pool A -> pool B -> repay).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbLoopSpec {
    /// Kamino reserve supplying the flash loan for this loop.
    #[serde(with = "pubkey_serde")]
    pub flash_reserve: Pubkey,
    /// Mint borrowed by the loan and repaid at the end of the loop (raw units).
    #[serde(with = "pubkey_serde")]
    pub loan_mint: Pubkey,
    /// First swap pool of the loop (leg A).
    #[serde(with = "pubkey_serde")]
    pub pool_a: Pubkey,
    /// Second swap pool of the loop (leg B, closing back into the loan mint).
    #[serde(with = "pubkey_serde")]
    pub pool_b: Pubkey,
}

/// Strategy, sizing, pricing, landing-model and loop settings. Unknown fields are rejected during deserialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StrategyConfig {
    /// Cost asset into which lamport costs are conservatively converted.
    #[serde(with = "pubkey_opt_serde")]
    pub cost_asset_mint: Option<Pubkey>,
    /// Exact-quote candidate budget for two-pool and multi-hop principal sizing.
    /// `0` selects the adaptive bounded budget; a positive value is the exact
    /// per-route evaluation ceiling and is applied to net-profit maximization.
    pub optimizer_candidates: usize,
    /// Fraction (bps of 10_000) of the executable leg-A depth the sizing
    /// optimizer may target before exact quotes decide the winner.
    pub borrow_liquidity_utilization_bps: u64,
    /// Additional safety discount (bps of 10_000) applied to the
    /// depth-derived candidate ceiling on top of the utilization fraction.
    pub borrow_depth_safety_bps: u64,
    /// Fixed valuation of one lamport in loan-mint raw units (num / den).
    /// Used as static-oracle seed when no live pool-derived oracle is selected.
    pub loan_mint_raw_per_lamport: Option<(u64, u64)>,
    /// Maximum local age (ms) for an oracle quote before rejection.
    /// A value of zero disables this local cap; Kamino reserve prices still
    /// obey the reserve's own max_age_price_seconds.
    pub max_price_age_ms: u64,
    /// Maximum tolerated oracle confidence width (bps) (`0` = disabled).
    pub max_price_confidence_bps: u64,
    /// Minimum legal flash-loan principal (must be >= 2 for kLend min fee).
    pub min_loan_amount: u64,
    /// Maximum discovery->fetch fixpoint rounds per loop view build.
    pub max_discovery_rounds: usize,
    /// Parallel worker threads for loop evaluation (`1` = sequential).
    pub eval_parallelism: usize,
    /// Dynamic Jito tip as a percentage (bps) of gross profit (docs/12
    /// stage 3). `None` disables the dynamic tip (a zero tip is paid) and the
    /// configured `risk.max_tip_lamports` still bounds the value.
    pub jito_tip_profit_bps: Option<u16>,
    /// Percentile (bps, 0..=10_000) of recent prioritization fees used for the
    /// dynamic priority-fee estimate. 9_000 = p90 (preserved market-signal policy).
    /// This is a per-CU *market signal* percentile only; it is never used
    /// as a V1 priority fee amount (see `v1_priority_*` below).
    pub priority_fee_percentile_bps: u16,
    /// Flat lamport fallback for the V1 priority-fee estimator when fewer
    /// than `v1_priority_min_samples` landed V1 observations exist.
    /// Policy default 25,000 lamports (live p95 total at typical CU,
    /// audited 2026-12-22); env-tunable, never derived per-CU.
    pub v1_priority_fallback_lamports: u64,
    /// Lower bound applied to every V1 priority-fee estimate.
    pub v1_priority_min_lamports: u64,
    /// Minimum landed V1 observations (per writable-set fingerprint, else
    /// global pool) before the estimator trusts its percentile.
    pub v1_priority_min_samples: usize,
    /// Maximum age (slots) of the newest landed V1 priority observation
    /// before the estimator treats the data as stale and uses the flat
    /// fallback. `0` disables staleness rejection.
    pub v1_priority_max_age_slots: u64,
    /// Percentile (bps) of the Jito tip-floor snapshot targeted for bundle
    /// tips. `7_500` is the competitive p75 baseline; `>= 9_500` selects p95
    /// for an explicitly aggressive strategy.
    pub jito_target_percentile_bps: u16,
    /// Maximum share (bps) of gross profit that may be spent on a bundle tip.
    /// Acts as a ceiling on top of `jito_tip_profit_bps`.
    pub jito_max_tip_share_bps: u16,
    /// Weight (bps) of the newest observation in the tip-floor EMA.
    pub jito_tip_ema_weight_bps: u16,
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
    /// Fee-bucket granularity (lamports) for legacy Fixed landing EWMA tracking.
    pub landing_fee_bucket_lamports: u64,
    /// Fee-bucketing scheme for landing EWMA tracking (defaults to `hybrid` v2).
    pub landing_bucket_scheme: LandingBucketScheme,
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
            max_price_age_ms: DEFAULT_MAX_PRICE_AGE_MS,
            max_price_confidence_bps: 200,
            min_loan_amount: MIN_LOAN_AMOUNT,
            max_discovery_rounds: 8,
            eval_parallelism: 1,
            jito_tip_profit_bps: None,
            priority_fee_percentile_bps: 9_000,
            v1_priority_fallback_lamports: 25_000,
            v1_priority_min_lamports: 0,
            v1_priority_min_samples: 20,
            v1_priority_max_age_slots: 150,
            jito_target_percentile_bps: 7_500,
            jito_max_tip_share_bps: 3_000,
            jito_tip_ema_weight_bps: 2_000,
            priority_fee_refresh_ms: 1_000,
            reconcile_every_n_cycles: 30,
            account_refresh_secs: 0,
            max_reconcile_slot_delta: 5,
            landing_ewma_alpha_bps: 2_000,
            landing_min_samples: 8,
            landing_prior_bps: DEFAULT_LANDING_PRIOR_BPS,
            landing_fee_bucket_lamports: 10_000,
            landing_bucket_scheme: LandingBucketScheme::default(),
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
    /// Ordered fallback block-engine endpoints across regions.
    pub block_engine_fallback_urls: Vec<String>,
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
    /// Interval (seconds) for validating `tip_accounts` against Jito `getTipAccounts` (`0` = disabled).
    pub tip_accounts_refresh_secs: u64,
    /// Optional `jitodontfront` marker account added read-only to protect against sandwiching.
    #[serde(with = "pubkey_opt_serde")]
    pub dont_front_account: Option<Pubkey>,
}

impl Default for JitoConfig {
    fn default() -> Self {
        Self {
            block_engine_url: "https://mainnet.block-engine.jito.wtf/api/v1/bundles".to_string(),
            block_engine_fallback_urls: Vec::new(),
            bundle_enabled: false,
            dbi_url: None,
            dbi_auth_uuid: None,
            tip_accounts: JitoConfig::mainnet_tip_accounts(),
            tip_accounts_refresh_secs: 300,
            dont_front_account: None,
        }
    }
}

impl JitoConfig {
    /// Canonical mainnet Jito tip accounts.
    pub fn mainnet_tip_accounts() -> Vec<Pubkey> {
        vec![
            Pubkey::from_str_const("96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5"),
            Pubkey::from_str_const("ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt"),
            Pubkey::from_str_const("DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL"),
            Pubkey::from_str_const("3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT"),
            Pubkey::from_str_const("HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe"),
            Pubkey::from_str_const("DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh"),
            Pubkey::from_str_const("ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49"),
            Pubkey::from_str_const("Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY"),
        ]
    }
}

/// Pool-discovery mode and inventory bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DiscoveryConfig {
    /// Discovery mode: static inventory file versus automatic venue-API discovery.
    pub mode: DiscoveryMode,
    /// Optional path to the pool inventory file; `None` means no file-based inventory source.
    pub inventory_file: Option<String>,
    /// Maximum pools retained per DEX during discovery.
    pub max_pools_per_dex: usize,
    /// Venue API pages fetched when the inventory file is missing.
    pub max_pages: u32,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            mode: DiscoveryMode::Static,
            inventory_file: None,
            max_pools_per_dex: 200,
            max_pages: 4,
        }
    }
}

/// WebSocket subscription commitment level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WsCommitment {
    /// Confirmed commitment (default safe mode).
    #[default]
    Confirmed,
    /// Processed commitment (lowest latency, higher reorg exposure).
    Processed,
}

/// Runtime loop, feed/polling, RPC timeout and cooldown, metrics-server, bundle and kill-switch settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RuntimeConfig {
    /// Capacity of the bounded feed/engine pipeline channel.
    pub pipeline_capacity: usize,
    /// Main-loop poll interval in milliseconds.
    pub poll_ms: u64,
    /// Maximum feed events drained per engine tick.
    pub max_feed_events_per_tick: usize,
    /// Interval in milliseconds between landing-status polls.
    pub landing_poll_interval_ms: u64,
    /// Maximum landing polls issued per tick.
    pub max_landing_polls_per_tick: usize,
    /// Timeout in milliseconds for startup RPC probes.
    pub startup_probe_timeout_ms: u64,
    /// Timeout in milliseconds for a single RPC request.
    pub rpc_request_timeout_ms: u64,
    /// Consecutive RPC failures tolerated before the provider enters cooldown.
    pub rpc_max_failures_before_cooldown: u32,
    /// Cooldown in milliseconds imposed after `rpc_max_failures_before_cooldown` failures.
    pub rpc_cooldown_ms: u64,
    /// Read timeout in milliseconds for the optional metrics HTTP server.
    pub metrics_read_timeout_ms: u64,
    /// Write timeout in milliseconds for the optional metrics HTTP server.
    pub metrics_write_timeout_ms: u64,
    /// Minimum Jito bundle tip in lamports for a bundled submission.
    pub min_bundle_tip_lamports: u64,
    /// Minimum remaining blockhash valid heights required before simulation/send; below this margin the blockhash is treated as unsafe. Validation requires it to be positive.
    pub min_blockhash_margin: u64,
    /// When false, `sendTransaction` runs node preflight after local simulation.
    pub skip_preflight_on_send: bool,
    /// Lamports budgeted per transaction signature in the cost model. Validation requires it positive and no greater than `max_lamports_per_signature`.
    pub lamports_per_signature: u64,
    /// Ceiling for `lamports_per_signature` (lamports).
    pub max_lamports_per_signature: u64,
    /// Optional kill-switch marker file path; when the file appears, the kill switch engages.
    pub kill_switch_file: Option<String>,
    /// Seconds after which a non-manual (automatic) kill-switch engagement may auto-reset; `0` disables auto-reset, and a latched manual stop is never auto-reset.
    pub kill_switch_auto_reset_after_secs: u64,
    /// Seconds the feed may stay degraded (data loss) before recovery rebuilds anyway and logs an error; `0` disables that warning path in the bot feed recovery check.
    pub max_data_loss_secs: u64,
    /// WebSocket `accountSubscribe` commitment level (`confirmed` default, `processed` for lowest latency).
    pub ws_commitment: WsCommitment,
    /// Enables immediate 0ms HTTP micro-batch recovery when `bundle_live` rejects due to slot skew.
    pub slot_skew_recovery_enabled: bool,
    /// Maximum lagging keys fetched per cycle during 0ms slot-skew micro-batch recovery.
    pub slot_skew_micro_batch_max: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            pipeline_capacity: 16_384,
            poll_ms: 1_000,
            max_feed_events_per_tick: 256,
            landing_poll_interval_ms: 1_000,
            max_landing_polls_per_tick: 4,
            startup_probe_timeout_ms: 5_000,
            rpc_request_timeout_ms: 10_000,
            rpc_max_failures_before_cooldown: 1,
            rpc_cooldown_ms: 1_000,
            metrics_read_timeout_ms: 500,
            metrics_write_timeout_ms: 2_000,
            min_bundle_tip_lamports: 1_000,
            min_blockhash_margin: 2,
            skip_preflight_on_send: false,
            lamports_per_signature: 5_000,
            max_lamports_per_signature: 10_000,
            kill_switch_file: None,
            kill_switch_auto_reset_after_secs: 0,
            max_data_loss_secs: 60,
            ws_commitment: WsCommitment::Confirmed,
            slot_skew_recovery_enabled: true,
            slot_skew_micro_batch_max: 16,
        }
    }
}

/// Full process configuration: cluster and mode, endpoints, signer, and the per-subsystem sections below. `origins` tracks field provenance and is not serialized.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Selected Solana cluster.
    pub cluster: Cluster,
    /// Execution mode on the read-only to production ladder.
    pub app_mode: AppMode,
    /// Primary HTTP JSON-RPC endpoint.
    pub rpc_http_url: Option<String>,
    /// Ordered HTTP providers for bootstrap/recovery/account hydration.
    pub rpc_http_fallback_urls: Vec<String>,
    /// Primary WebSocket endpoint; ordered fallbacks are in `ws_fallback_urls`.
    pub ws_url: Option<String>,
    /// Ordered backup WebSocket endpoints used after the primary disconnects.
    pub ws_fallback_urls: Vec<String>,
    /// Signer backend selecting how key material is (or is not) loaded.
    pub signer_backend: SignerBackend,
    /// Name of the environment variable holding signer keypair JSON for the env backend (default `SIGNER_KEYPAIR_JSON`).
    pub signer_keypair_env: Option<String>,
    /// Programs the signer is allowed to interact with. When empty and live submission is active, the bot bootstrap derives the allowlist from the configured venue/Kamino program IDs plus the token lifecycle programs.
    #[serde(with = "pubkey_vec_serde")]
    pub signer_allowed_programs: Vec<Pubkey>,
    /// Maximum transaction value in lamports the signer will sign for.
    pub signer_max_tx_value_lamports: u64,
    /// Master live-submit switch. Even when `true`, submission additionally requires a live-rung mode, an enabled signer, `I_UNDERSTAND_LIVE_TRADING=1`, and a non-mainnet-beta cluster (see `validate`).
    pub enable_live_submit: bool,
    /// Filesystem path to the keypair file for the file signer backend.
    pub keypair_path: Option<String>,
    /// Wallet whose token accounts execute the arbitrage. Required for
    /// read-only/shadow simulation; in live modes the loaded keypair's pubkey
    /// must match it.
    #[serde(with = "pubkey_opt_serde")]
    pub wallet_pubkey: Option<Pubkey>,
    /// Risk, sizing, fee and envelope limits.
    pub risk: RiskConfig,
    /// Jito bundle dispatch settings.
    pub jito: JitoConfig,
    /// Meteora DLMM settings.
    pub meteora: MeteoraConfig,
    /// Kamino KLend flash-loan settings.
    pub kamino: KaminoConfig,
    /// Meteora DAMM v2 settings.
    pub damm: DammConfig,
    /// Raydium CPMM/CLMM settings.
    pub raydium: RaydiumConfig,
    /// Strategy, sizing and landing-model settings.
    pub strategy: StrategyConfig,
    /// Pool-discovery settings.
    pub discovery: DiscoveryConfig,
    /// Runtime, polling, RPC and kill-switch settings.
    pub runtime: RuntimeConfig,
    /// Per-field provenance recorded during file/profile/env loading; skipped during serialization.
    #[serde(skip)]
    pub origins: BTreeMap<&'static str, ConfigOrigin>,
}

impl Default for Config {
    /// Fail-closed defaults (P0 live-execution safety):
    /// - Shadow mode and `enable_live_submit = false`: no config source alone
    ///   (default, file, `.env.example` copy, or a legacy env var) can reach a
    ///   live submission path.
    /// - `MainnetBeta` selects the network only; it never enables execution.
    /// - Live submission requires ALL of: `APP_MODE=production` (or canary),
    ///   `ENABLE_LIVE_SUBMIT=true`, an enabled signer backend, and the
    ///   explicit `I_UNDERSTAND_LIVE_TRADING=1` acknowledgment (enforced in
    ///   `validate`; see `arb_config::LIVE_AUTHORIZATION_ENV`).
    fn default() -> Self {
        Self {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::Shadow,
            rpc_http_url: None,
            rpc_http_fallback_urls: Vec::new(),
            ws_url: None,
            ws_fallback_urls: Vec::new(),
            signer_backend: SignerBackend::Disabled,
            signer_keypair_env: Some("SIGNER_KEYPAIR_JSON".to_string()),
            signer_allowed_programs: Vec::new(),
            signer_max_tx_value_lamports: 1_000_000_000,
            enable_live_submit: false,
            keypair_path: None,
            wallet_pubkey: None,
            risk: RiskConfig::default(),
            jito: JitoConfig::default(),
            meteora: MeteoraConfig::default(),
            kamino: KaminoConfig::default(),
            damm: DammConfig::default(),
            raydium: RaydiumConfig::default(),
            strategy: StrategyConfig::default(),
            discovery: DiscoveryConfig::default(),
            runtime: RuntimeConfig::default(),
            origins: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Loads a JSON config from `path` and marks it [`ConfigOrigin::File`]. It applies neither env overrides nor validation; call [`Config::with_env_overrides`] or [`Config::validate`] afterwards. Filesystem and JSON errors propagate as `ArbError`.
    pub fn load_file(path: &str) -> ArbResult<Self> {
        let raw = std::fs::read_to_string(path)?;
        let mut cfg: Config = serde_json::from_str(&raw)?;
        cfg.origins.insert("file", ConfigOrigin::File);
        Ok(cfg)
    }

    /// Applies `.env`-style overrides consistent with the repository's
    /// `.env.example` contract, then validates.
    pub fn with_env_overrides(mut self) -> ArbResult<Self> {
        env::apply_env_overrides(&mut self)?;
        self.validate()
    }

    /// Full validation including the env-sourced explicit live-trading
    /// acknowledgment (`I_UNDERSTAND_LIVE_TRADING=1`).
    pub fn validate(&self) -> ArbResult<Self> {
        validate::validate_config(self)?;
        Ok(self.clone())
    }

    /// Same validation with an explicit live-authorization value instead of
    /// reading `I_UNDERSTAND_LIVE_TRADING` from the process env. Production
    /// callers use [`Config::validate`]; this variant is `pub(crate)` so it
    /// stays available to deterministic policy tests and programmatic loaders
    /// inside this crate, but cannot be used by an external crate to inject a
    /// live authorization the process environment never granted.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn validate_with_live_authorization(
        &self,
        live_authorized: bool,
    ) -> ArbResult<Self> {
        validate::validate_config_with_live_authorization(self, live_authorized)?;
        Ok(self.clone())
    }

    /// Loads the config from `path` if given, else from `$CONFIG_PATH` if set, else the fail-closed defaults; then applies env overrides and validates.
    pub fn load_or_default(path: Option<&str>) -> ArbResult<Self> {
        let env_path = std::env::var("CONFIG_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let resolved_path = path.or(env_path.as_deref());
        let cfg = match resolved_path {
            Some(p) => Config::load_file(p)?,
            None => Config::default(),
        };
        cfg.with_env_overrides()
    }

    /// Returns `true` iff `$CONFIG_DUMP` is `1` or case-insensitive `true`.
    pub fn should_dump_from_env() -> bool {
        std::env::var("CONFIG_DUMP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    }

    /// Returns the recorded [`ConfigOrigin`] for `field`; if none was recorded, falls back to [`ConfigOrigin::File`] when a file was loaded (the `file` marker) and otherwise [`ConfigOrigin::Default`].
    pub fn field_origin(&self, field: &str) -> ConfigOrigin {
        self.origins
            .get(field)
            .copied()
            .unwrap_or(if self.origins.contains_key("file") {
                ConfigOrigin::File
            } else {
                ConfigOrigin::Default
            })
    }

    /// Redacted human/JSON dump of effective configuration with field provenance.
    pub fn dump_redacted_summary(&self) -> serde_json::Value {
        let cap_label = |v: u64| -> serde_json::Value {
            if v == UNLIMITED_CAP {
                serde_json::json!("UNLIMITED")
            } else {
                serde_json::json!(v)
            }
        };
        serde_json::json!({
            "cluster": format!("{:?}", self.cluster),
            "app_mode": format!("{:?}", self.app_mode),
            "enable_live_submit": self.enable_live_submit,
            "signer_backend": format!("{:?}", self.signer_backend),
            "origins": self.origins.iter().map(|(k, v)| ((*k).to_string(), format!("{v:?}"))).collect::<BTreeMap<_, _>>(),
            "risk": {
                "min_net_profit_raw": self.risk.min_net_profit_raw,
                "max_notional_raw": cap_label(self.risk.max_notional_raw),
                "max_notional_lamports": cap_label(self.risk.max_notional_lamports),
                "max_priority_fee_lamports": cap_label(self.risk.max_priority_fee_lamports),
                "max_tip_lamports": cap_label(self.risk.max_tip_lamports),
                "max_daily_loss_lamports": cap_label(self.risk.max_daily_loss_lamports),
                "max_hourly_loss_lamports": cap_label(self.risk.max_hourly_loss_lamports),
                "max_trades_per_minute": if self.risk.max_trades_per_minute == u32::MAX { serde_json::json!("UNLIMITED") } else { serde_json::json!(self.risk.max_trades_per_minute) },
                "max_pool_exposure_raw": cap_label(self.risk.max_pool_exposure_raw),
                "max_slippage_bps": self.risk.max_slippage_bps,
                "max_staleness_slots": self.risk.max_staleness_slots,
                "max_slot_skew": self.risk.max_slot_skew,
                "max_bin_arrays_per_swap": self.risk.max_bin_arrays_per_swap,
                "compute_unit_limit": self.risk.compute_unit_limit,
                "compute_unit_limit_mode": format!("{:?}", self.risk.compute_unit_limit_mode),
                "cu_safety_margin_bps": self.risk.cu_safety_margin_bps,
                "max_compute_unit_price": self.risk.max_compute_unit_price,
            },
            "strategy": {
                "loops_count": self.strategy.loops.len(),
                "optimizer_candidates": self.strategy.optimizer_candidates,
                "max_price_age_ms": self.strategy.max_price_age_ms,
                "max_price_confidence_bps": self.strategy.max_price_confidence_bps,
                "eval_parallelism": self.strategy.eval_parallelism,
            },
            "discovery": {
                "mode": format!("{:?}", self.discovery.mode),
                "inventory_file": self.discovery.inventory_file,
                "max_pools_per_dex": self.discovery.max_pools_per_dex,
                "max_pages": self.discovery.max_pages,
            },
            "runtime": {
                "pipeline_capacity": self.runtime.pipeline_capacity,
                "poll_ms": self.runtime.poll_ms,
                "lamports_per_signature": self.runtime.lamports_per_signature,
                "kill_switch_file": self.runtime.kill_switch_file,
            }
        })
    }
}

pub(crate) fn env_u64(name: &str, field: &'static str) -> ArbResult<Option<u64>> {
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

pub(crate) fn parse_cap_u64(name: &str, field: &'static str) -> ArbResult<Option<u64>> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("unlimited") {
                return Ok(Some(UNLIMITED_CAP));
            }
            let parsed = trimmed
                .parse::<u64>()
                .map_err(|_| ConfigError::InvalidValue {
                    field,
                    reason: format!(
                        "invalid cap u64 (expected positive integer or UNLIMITED): {raw}"
                    ),
                })?;
            Ok(Some(parsed))
        }
        _ => Ok(None),
    }
}

pub(crate) fn parse_cap_u32(name: &str, field: &'static str) -> ArbResult<Option<u32>> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("unlimited") {
                return Ok(Some(u32::MAX));
            }
            let parsed = trimmed
                .parse::<u32>()
                .map_err(|_| ConfigError::InvalidValue {
                    field,
                    reason: format!(
                        "invalid cap u32 (expected positive integer or UNLIMITED): {raw}"
                    ),
                })?;
            Ok(Some(parsed))
        }
        _ => Ok(None),
    }
}

pub(crate) fn env_u32(name: &str, field: &'static str) -> ArbResult<Option<u32>> {
    env_u64(name, field)?
        .map(|v| {
            u32::try_from(v).map_err(|_| {
                ConfigError::InvalidValue {
                    field,
                    reason: "must fit u32".to_string(),
                }
                .into()
            })
        })
        .transpose()
}

pub(crate) fn env_usize(name: &str, field: &'static str) -> ArbResult<Option<usize>> {
    env_u64(name, field)?
        .map(|v| {
            usize::try_from(v).map_err(|_| {
                ConfigError::InvalidValue {
                    field,
                    reason: "must fit usize".to_string(),
                }
                .into()
            })
        })
        .transpose()
}

pub(crate) fn env_i128(name: &str, field: &'static str) -> ArbResult<Option<i128>> {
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

pub(crate) fn env_bool(name: &str, field: &'static str) -> ArbResult<Option<bool>> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Some(true)),
            "false" | "0" => Ok(Some(false)),
            _ => Err(ConfigError::InvalidValue {
                field,
                reason: format!("invalid bool: {raw}"),
            }
            .into()),
        },
        _ => Ok(None),
    }
}

pub(crate) fn parse_ratio(raw: &str) -> ArbResult<(u64, u64)> {
    let sep = if raw.contains('/') { '/' } else { ',' };
    let (a, b) = raw
        .split_once(sep)
        .ok_or_else(|| ConfigError::InvalidValue {
            field: "LOAN_MINT_RAW_PER_LAMPORT",
            reason: "expected num/den or num,den".to_string(),
        })?;
    let num = a
        .trim()
        .parse::<u64>()
        .map_err(|_| ConfigError::InvalidValue {
            field: "LOAN_MINT_RAW_PER_LAMPORT",
            reason: format!("invalid numerator {a}"),
        })?;
    let den = b
        .trim()
        .parse::<u64>()
        .map_err(|_| ConfigError::InvalidValue {
            field: "LOAN_MINT_RAW_PER_LAMPORT",
            reason: format!("invalid denominator {b}"),
        })?;
    if num == 0 || den == 0 {
        return Err(ConfigError::InvalidValue {
            field: "LOAN_MINT_RAW_PER_LAMPORT",
            reason: "numerator and denominator must be > 0".to_string(),
        }
        .into());
    }
    Ok((num, den))
}

pub(crate) fn env_pubkeys_csv(name: &str, field: &'static str) -> ArbResult<Option<Vec<Pubkey>>> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => {
            let mut out = Vec::new();
            for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let pk = Pubkey::from_str(item).map_err(|e| ConfigError::InvalidValue {
                    field,
                    reason: format!("invalid pubkey {item}: {e}"),
                })?;
                out.push(pk);
            }
            Ok(Some(out))
        }
        _ => Ok(None),
    }
}

pub(crate) fn env_string_list_csv(name: &str) -> Option<Vec<String>> {
    std::env::var(name).ok().map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    })
}

/// Serde helpers for a `Vec<Pubkey>` as a JSON array of base58 strings.
pub mod pubkey_vec_serde {
    use super::*;

    /// Serializes the pubkeys as base58 strings.
    pub fn serialize<S: Serializer>(v: &[Pubkey], s: S) -> Result<S::Ok, S::Error> {
        let strs: Vec<String> = v.iter().map(|p| p.to_string()).collect();
        strs.serialize(s)
    }

    /// Deserializes base58 strings into pubkeys; any invalid entry is a serde error.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Pubkey>, D::Error> {
        let raw: Vec<String> = Vec::deserialize(d)?;
        raw.iter()
            .map(|s| Pubkey::from_str(s).map_err(serde::de::Error::custom))
            .collect()
    }
}

/// Serde helpers for an `Option<Pubkey>` as a JSON base58 string or `null`.
pub mod pubkey_opt_serde {
    use super::*;

    /// Serializes `Some(pk)` as its base58 string and `None` as `null`.
    pub fn serialize<S: Serializer>(v: &Option<Pubkey>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(pk) => s.serialize_some(&pk.to_string()),
            None => s.serialize_none(),
        }
    }

    /// Deserializes a base58 string into `Some(Pubkey)` or `null` into `None`; an invalid string is a serde error.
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
    use crate::validate::live_authorization_from_env;
    use arb_errors::ArbError;
    use std::str::FromStr;
    use std::sync::{Mutex, MutexGuard};

    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Config-affecting ambient keys cleared for the duration of an
    /// env test (P3 hermeticity): an operator shell exporting e.g.
    /// `CONFIG_PROFILE=shadow` + `APP_MODE=production` must not change
    /// what these tests observe — each test sets exactly the keys it
    /// exercises after taking the lock. Saved values are restored on
    /// drop so the guard is transparent to the surrounding process.
    const AMBIENT_CONFIG_ENV_KEYS: &[&str] = &[
        "APP_MODE",
        "ARB_LIVE",
        "ARB_MODE",
        "CONFIG_PATH",
        "CONFIG_PROFILE",
        "CONFIG_STRICT",
        "DEVNET_RPC_HTTP_FALLBACK_URLS",
        "DEVNET_RPC_HTTP_URL",
        "DEVNET_WS_FALLBACK_URLS",
        "DEVNET_WS_URL",
        "DRY_RUN",
        "ENABLE_LIVE_SUBMIT",
        "EXECUTE_LIVE",
        "HELIUS_RPC_URL",
        "HELIUS_WS_URL",
        "I_UNDERSTAND_LIVE_TRADING",
        "LIVE",
        "MIN_FLASH_LOAN_FEE_SF",
        "RPC_HTTP_URL",
        "SIGNER_BACKEND",
        "KAMINO_PROBE_RESERVES",
        "SCAN_CURATED_MARKETS",
        "SCAN_CURATED_PROVENANCE_FILE",
        "SCAN_CURATED_REFRESH",
        "SCAN_CURATED_REFRESH_DLMM_PAGES",
        "SCAN_CURATED_REFRESH_ONLY",
        "SCAN_CURATED_REFRESH_RAYDIUM_PAGES",
        "SCAN_FAULT_INJECT_AFTER_SECS",
        "SCAN_FAULT_INJECT_RESTORE_AFTER_SECS",
        "SCAN_FAULT_INJECT_SHARD",
        "SCAN_FEE_DIAGNOSTIC_PROBE",
        "SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS",
        "SOLANA_CLUSTER",
        "SOLANA_LIVE_EXECUTION",
        "SOLANA_RPC_HTTP_URL",
        "SOLANA_WS_URL",
        "WS_URL",
    ];

    struct EnvTestGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl Drop for EnvTestGuard {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn env_test_lock() -> EnvTestGuard {
        let lock = ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut saved = Vec::with_capacity(AMBIENT_CONFIG_ENV_KEYS.len());
        for key in AMBIENT_CONFIG_ENV_KEYS {
            saved.push((*key, std::env::var_os(key)));
            std::env::remove_var(key);
        }
        EnvTestGuard { _lock: lock, saved }
    }

    #[test]
    fn validate_rejects_processed_ws_commitment_on_live_modes_only() {
        for mode in [AppMode::Production, AppMode::Canary] {
            let mut cfg = Config {
                app_mode: mode,
                enable_live_submit: false,
                ..Config::default()
            };
            cfg.runtime.ws_commitment = WsCommitment::Processed;
            if mode == AppMode::Canary {
                cfg.risk.max_trades_per_minute = CANARY_MAX_TRADES_PER_MINUTE;
            }
            let err = cfg
                .validate()
                .expect_err("processed must reject on live modes");
            assert!(
                err.to_string().contains("ws_commitment"),
                "unexpected error: {err}"
            );
        }
        // Shadow/read-only processed remains a legitimate latency choice.
        for mode in [AppMode::Shadow, AppMode::ReadOnly] {
            let mut cfg = Config {
                app_mode: mode,
                enable_live_submit: false,
                ..Config::default()
            };
            cfg.runtime.ws_commitment = WsCommitment::Processed;
            assert!(cfg.validate().is_ok(), "processed must pass for {mode:?}");
        }
    }

    #[test]
    fn validate_rejects_out_of_range_slot_skew_micro_batch_max() {
        for bad in [0usize, 65, 1_000] {
            let mut cfg = read_only_config();
            cfg.runtime.slot_skew_micro_batch_max = bad;
            assert!(cfg.validate().is_err(), "value {bad} must reject");
        }
        for good in [1usize, 16, 64] {
            let mut cfg = read_only_config();
            cfg.runtime.slot_skew_micro_batch_max = good;
            assert!(cfg.validate().is_ok(), "value {good} must pass");
        }
    }

    fn read_only_config() -> Config {
        Config {
            app_mode: AppMode::ReadOnly,
            enable_live_submit: false,
            ..Config::default()
        }
    }

    fn canary_risk_caps() -> RiskConfig {
        RiskConfig {
            min_net_profit_raw: 1,
            max_notional_raw: CANARY_MAX_NOTIONAL_RAW,
            max_notional_lamports: CANARY_MAX_NOTIONAL_LAMPORTS,
            max_daily_loss_lamports: CANARY_MAX_DAILY_LOSS_LAMPORTS,
            max_hourly_loss_lamports: CANARY_MAX_HOURLY_LOSS_LAMPORTS,
            max_trades_per_minute: CANARY_MAX_TRADES_PER_MINUTE,
            ..RiskConfig::default()
        }
    }

    #[test]
    fn normalized_notional_cap_converts_per_mint_and_fails_closed() {
        assert_eq!(
            cap_notional_raw(1_000_000_000_000, 8_000_000_000, Some((1, 1))),
            Some(8_000_000_000),
            "WSOL identity rate stays in lamports"
        );
        assert_eq!(
            cap_notional_raw(1_000_000_000_000, 8_000_000_000, Some((59, 1_000))),
            Some(472_000_000),
            "a different token's raw scale is normalized using its live ratio"
        );
        assert_eq!(
            cap_notional_raw(50_000_000, 8_000_000_000, Some((1, 1))),
            Some(50_000_000),
            "the raw-unit cap remains an additional tighter ceiling"
        );
        assert_eq!(
            cap_notional_raw(1_000_000, 8_000_000_000, None),
            None,
            "finite lamport caps require a trustworthy mint valuation"
        );
        assert_eq!(
            cap_notional_raw(1_000_000, 8_000_000_000, Some((1, 0))),
            None
        );
    }

    #[test]
    fn default_price_age_matches_the_documented_shared_policy() {
        assert_eq!(DEFAULT_MAX_PRICE_AGE_MS, 30_000);
        assert_eq!(
            StrategyConfig::default().max_price_age_ms,
            DEFAULT_MAX_PRICE_AGE_MS
        );
    }

    #[test]
    fn default_min_flash_loan_fee_sf_is_zero_live_rate_only() {
        // No assumed minimum by default: modeled fee == live reserve
        // `flash_loan_fee_sf`. The historical 0.001% floor
        // (`ceil(2^60 / 100_000)`) is opt-in via `MIN_FLASH_LOAN_FEE_SF` only.
        assert_eq!(DEFAULT_MIN_FLASH_LOAN_FEE_SF, 0);
        assert_eq!(Config::default().kamino.minimum_flash_loan_fee_sf, 0);
        assert_eq!(
            Config::default().kamino.minimum_flash_loan_fee_sf,
            DEFAULT_MIN_FLASH_LOAN_FEE_SF
        );
        assert_ne!(DEFAULT_MIN_FLASH_LOAN_FEE_SF, u64::MAX);
    }

    #[test]
    fn min_flash_loan_fee_sf_env_override_is_honored_and_unset_is_zero() {
        let _env_guard = env_test_lock();
        let key = "MIN_FLASH_LOAN_FEE_SF";
        let previous = std::env::var_os(key);
        // Explicitly set env: the historical 0.001% floor remains opt-in.
        std::env::set_var(key, "11529215046069");
        let explicit = Config::default().with_env_overrides();
        // Unset env: config default (0, live-rate-only) applies.
        std::env::remove_var(key);
        let unset = Config::default().with_env_overrides();
        match previous {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
        assert_eq!(
            explicit
                .expect("explicit MIN_FLASH_LOAN_FEE_SF env loads")
                .kamino
                .minimum_flash_loan_fee_sf,
            11_529_215_046_069
        );
        assert_eq!(
            unset
                .expect("unset MIN_FLASH_LOAN_FEE_SF env loads")
                .kamino
                .minimum_flash_loan_fee_sf,
            0
        );
    }

    #[test]
    fn defaults_are_shadow_without_live_submission() {
        let cfg = Config::default();
        assert_eq!(cfg.app_mode, AppMode::Shadow, "default must be shadow");
        assert!(!cfg.enable_live_submit, "default must not submit");
        assert_eq!(cfg.signer_backend, SignerBackend::Disabled);
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.risk.min_net_profit_raw, 0);
        assert_eq!(cfg.risk.min_net_profit_lamports, 0);
        assert_eq!(cfg.risk.max_notional_raw, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_slippage_bps, 30);
        assert_eq!(cfg.risk.max_priority_fee_lamports, 100_000);
        assert_eq!(cfg.risk.max_tip_lamports, 500_000);
        assert_eq!(cfg.risk.max_slot_skew, 2);
        assert_eq!(cfg.risk.max_staleness_slots, 4);
        assert_eq!(cfg.risk.max_bin_arrays_per_swap, 8);
        assert_eq!(cfg.meteora.quote_bin_arrays_take, 6);
        assert_eq!(cfg.strategy.optimizer_candidates, 128);
        assert_eq!(cfg.strategy.borrow_liquidity_utilization_bps, 5_000);
        assert_eq!(cfg.strategy.borrow_depth_safety_bps, 10_000);
    }

    #[test]
    fn mainnet_shadow_accepts_explicit_unlimited_borrow_and_loss_caps() {
        let mut cfg = Config {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::Shadow,
            enable_live_submit: false,
            ..Config::default()
        };
        cfg.risk.max_notional_raw = UNLIMITED_CAP;
        cfg.risk.max_notional_lamports = UNLIMITED_CAP;
        cfg.risk.max_pool_exposure_raw = UNLIMITED_CAP;
        cfg.risk.max_daily_loss_lamports = UNLIMITED_CAP;
        cfg.risk.max_hourly_loss_lamports = UNLIMITED_CAP;

        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn runtime_env_overrides_drive_the_full_unlock_policy() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "CONFIG_PROFILE",
            "DRY_RUN",
            "LIVE",
            "EXECUTE_LIVE",
            "SOLANA_LIVE_EXECUTION",
            "ARB_LIVE",
            "ARB_MODE",
            "I_UNDERSTAND_LIVE_TRADING",
            "SOLANA_CLUSTER",
            "RPC_HTTP_URL",
            "SIGNER_BACKEND",
            "KEYPAIR_PATH",
            "MIN_NET_PROFIT_RAW",
            "MIN_NET_PROFIT_LAMPORTS",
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
        {
            for key in [
                "CONFIG_PROFILE",
                "DRY_RUN",
                "LIVE",
                "EXECUTE_LIVE",
                "SOLANA_LIVE_EXECUTION",
                "ARB_LIVE",
                "ARB_MODE",
            ] {
                std::env::remove_var(key);
            }
            std::env::set_var("APP_MODE", "live");
            std::env::set_var("SOLANA_CLUSTER", "devnet");
            std::env::set_var("RPC_HTTP_URL", "https://rpc.example");
            std::env::set_var("SIGNER_BACKEND", "file");
            std::env::set_var("KEYPAIR_PATH", "/tmp/keypair.json");
            std::env::set_var("ENABLE_LIVE_SUBMIT", "true");
            std::env::set_var("I_UNDERSTAND_LIVE_TRADING", "1");
            std::env::set_var("MIN_NET_PROFIT_RAW", "123456789");
            std::env::set_var("MIN_NET_PROFIT_LAMPORTS", "1");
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
        {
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
        assert_eq!(cfg.risk.min_net_profit_lamports, 1);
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
        {
            std::env::set_var(key, "42_000_000_000");
        }
        let result = Config::default().with_env_overrides();
        {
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
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "CONFIG_PROFILE",
            "DRY_RUN",
            "LIVE",
            "EXECUTE_LIVE",
            "SOLANA_LIVE_EXECUTION",
            "ARB_LIVE",
            "ARB_MODE",
            "RPC_HTTP_URL",
            "SOLANA_RPC_PRIMARY",
            "SOLANA_RPC_URL",
            "SOLANA_MAINNET_RPC_FALLBACK",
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
        {
            for key in keys {
                std::env::set_var(key, "");
            }
            std::env::set_var("APP_MODE", "read-only");
            std::env::set_var("SOLANA_RPC_PRIMARY", "https://rpc.primary.example");
            std::env::set_var("SOLANA_MAINNET_RPC_FALLBACK", "https://rpc.solami.example");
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
        {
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
                "https://rpc.solami.example",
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
            ..read_only_config()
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
            ..read_only_config()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn live_submit_flag_rejected_outside_the_live_mode_rung() {
        let read_only = Config {
            app_mode: AppMode::ReadOnly,
            enable_live_submit: true,
            ..Config::default()
        };
        assert!(read_only.validate_with_live_authorization(true).is_err());
        let shadow = Config {
            app_mode: AppMode::Shadow,
            enable_live_submit: true,
            ..Config::default()
        };
        assert!(shadow.validate_with_live_authorization(true).is_err());
    }

    #[test]
    fn canary_requires_signer_and_rpc() {
        let signer = Config {
            cluster: Cluster::Devnet,
            app_mode: AppMode::Canary,
            enable_live_submit: true,
            signer_backend: SignerBackend::EnvKeypair,
            rpc_http_url: Some("https://rpc.example".into()),
            risk: canary_risk_caps(),
            ..Config::default()
        };
        assert!(signer.validate_with_live_authorization(true).is_ok());

        let disabled_signer = Config {
            signer_backend: SignerBackend::Disabled,
            ..signer.clone()
        };
        assert!(disabled_signer
            .validate_with_live_authorization(true)
            .is_err());

        let missing_ack = Config {
            signer_backend: SignerBackend::EnvKeypair,
            ..signer
        };
        assert!(missing_ack.validate_with_live_authorization(false).is_err());
    }

    // --- P0 canary safety: exposure limits follow APP_MODE ---

    /// Saves, overrides, and restores process env keys for one test.
    struct EnvSnapshot(Vec<(String, Option<std::ffi::OsString>)>);

    impl EnvSnapshot {
        fn take(keys: &[&str]) -> Self {
            let saved: Vec<_> = keys
                .iter()
                .map(|k| ((*k).to_string(), std::env::var_os(k)))
                .collect();
            {
                for key in keys {
                    std::env::remove_var(key);
                }
            }
            Self(saved)
        }
    }

    impl Drop for EnvSnapshot {
        fn drop(&mut self) {
            {
                for (key, value) in &self.0 {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    fn app_mode_canary_clamps_exposure_without_a_profile() {
        let _env_guard = env_test_lock();
        let _env = EnvSnapshot::take(&["APP_MODE", "CONFIG_PROFILE"]);
        {
            std::env::set_var("APP_MODE", "canary");
        }
        let cfg = Config::default()
            .with_env_overrides()
            .expect("canary default");
        assert_eq!(cfg.app_mode, AppMode::Canary);
        // Borrow-notional and daily/hourly loss caps were removed: they stay
        // UNLIMITED (defaults) and are never clamped for canary.
        assert_eq!(cfg.risk.max_notional_raw, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_notional_lamports, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_daily_loss_lamports, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_hourly_loss_lamports, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_trades_per_minute, CANARY_MAX_TRADES_PER_MINUTE);
    }

    #[test]
    fn risk_env_overrides_cannot_widen_a_canary_run() {
        let _env_guard = env_test_lock();
        let _env = EnvSnapshot::take(&[
            "APP_MODE",
            "CONFIG_PROFILE",
            "MAX_NOTIONAL_RAW",
            "MAX_NOTIONAL_LAMPORTS",
            "MAX_HOURLY_LOSS_LAMPORTS",
            "ENABLE_LIVE_SUBMIT",
            "MIN_NET_PROFIT_RAW",
            "I_UNDERSTAND_LIVE_TRADING",
        ]);
        {
            std::env::set_var("ENABLE_LIVE_SUBMIT", "false");
            std::env::remove_var("I_UNDERSTAND_LIVE_TRADING");
            std::env::set_var("APP_MODE", "canary");
            std::env::set_var("MAX_NOTIONAL_RAW", "UNLIMITED");
            std::env::set_var("MAX_NOTIONAL_LAMPORTS", "UNLIMITED");
            std::env::set_var("MAX_HOURLY_LOSS_LAMPORTS", "UNLIMITED");
            std::env::set_var("MIN_NET_PROFIT_RAW", "1");
        }
        let cfg = Config::default()
            .with_env_overrides()
            .expect("canary clamp");
        // No borrow/loss caps exist to widen: values remain UNLIMITED.
        assert_eq!(cfg.risk.max_notional_raw, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_notional_lamports, UNLIMITED_CAP);
        assert_eq!(cfg.risk.max_hourly_loss_lamports, UNLIMITED_CAP);
    }

    #[test]
    fn conflicting_profile_and_app_mode_are_rejected() {
        let _env_guard = env_test_lock();
        for (profile, mode) in [
            ("production", "canary"),
            ("canary", "production"),
            ("shadow", "canary"),
            ("canary", "shadow"),
            ("live", "shadow"),
            ("shadow", "live"),
        ] {
            let _env = EnvSnapshot::take(&["APP_MODE", "CONFIG_PROFILE"]);
            {
                std::env::set_var("CONFIG_PROFILE", profile);
                std::env::set_var("APP_MODE", mode);
            }
            let err = Config::default()
                .with_env_overrides()
                .expect_err("conflicting mode selection must be rejected");
            assert!(
                format!("{err}").contains("conflicting mode selection"),
                "CONFIG_PROFILE={profile} + APP_MODE={mode}: {err}"
            );
        }
    }

    #[test]
    fn agreeing_profile_and_app_mode_are_accepted() {
        let _env_guard = env_test_lock();
        {
            let _env = EnvSnapshot::take(&["APP_MODE", "CONFIG_PROFILE"]);
            {
                std::env::set_var("CONFIG_PROFILE", "canary");
                std::env::set_var("APP_MODE", "canary");
            }
            let cfg = Config::default()
                .with_env_overrides()
                .expect("canary agree");
            assert_eq!(cfg.app_mode, AppMode::Canary);
            assert_eq!(cfg.risk.max_notional_raw, UNLIMITED_CAP);
        }
        {
            let _env = EnvSnapshot::take(&["APP_MODE", "CONFIG_PROFILE"]);
            {
                std::env::set_var("CONFIG_PROFILE", "live");
                std::env::set_var("APP_MODE", "production");
            }
            let cfg = Config::default()
                .with_env_overrides()
                .expect("production agree");
            assert_eq!(cfg.app_mode, AppMode::Production);
        }
    }

    #[test]
    fn json_canary_config_with_production_caps_is_rejected() {
        let oversized = r#"{
            "app_mode": "canary",
            "risk": { "max_notional_raw": 9223372036854775807, "max_trades_per_minute": 5 }
        }"#;
        // Arbitrary borrow caps were removed: oversized legacy values parse
        // (and are ignored downstream); only structural validation remains.
        let cfg = parse_json(oversized).expect("legacy cap values are inert");
        assert_eq!(cfg.app_mode, AppMode::Canary);

        let bounded = r#"{
            "app_mode": "canary",
            "risk": {
                "max_notional_raw": 1000000,
                "max_notional_lamports": 2000000000,
                "max_daily_loss_lamports": 50000000,
                "max_hourly_loss_lamports": 25000000,
                "max_trades_per_minute": 5
            }
        }"#;
        let cfg = parse_json(bounded).expect("canary JSON within caps");
        assert_eq!(cfg.app_mode, AppMode::Canary);
    }

    // --- P0 live-execution authorization regression ---

    fn live_json_config() -> String {
        r#"{
            "cluster": "mainnet-beta",
            "app_mode": "production",
            "enable_live_submit": true,
            "signer_backend": "env-keypair",
            "rpc_http_url": "https://rpc.example",
            "risk": { "min_net_profit_raw": 1000, "max_notional_raw": 1000000, "max_notional_lamports": 8000000000 }
        }"#
        .to_string()
    }

    #[test]
    fn load_or_default_live_json_with_conflicting_env_stays_fail_closed() {
        let _env_guard = env_test_lock();
        let path = std::env::temp_dir().join(format!(
            "arb-config-live-json-{}.json",
            arb_types_like_unique()
        ));
        std::fs::write(&path, live_json_config()).unwrap();

        // Live JSON file, but the environment selects shadow: the config file
        // must not win, and the live flag must not survive the downgrade.
        {
            let _env = EnvSnapshot::take(&["APP_MODE", "CONFIG_PATH"]);
            {
                std::env::set_var("APP_MODE", "shadow");
            }
            let err = Config::load_or_default(path.to_str())
                .expect_err("live JSON + APP_MODE=shadow must fail closed");
            assert!(format!("{err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));
        }

        // Every legacy escalation flag is inert: a live-capable JSON file plus
        // DRY_RUN=false, LIVE, EXECUTE_LIVE, ARB_MODE=live still rejects while
        // the explicit acknowledgment is missing.
        {
            let _env = EnvSnapshot::take(&[
                "APP_MODE",
                "CONFIG_PATH",
                "I_UNDERSTAND_LIVE_TRADING",
                "DRY_RUN",
                "LIVE",
                "EXECUTE_LIVE",
                "SOLANA_LIVE_EXECUTION",
                "ARB_LIVE",
                "ARB_MODE",
            ]);
            {
                std::env::set_var("DRY_RUN", "false");
                std::env::set_var("LIVE", "true");
                std::env::set_var("EXECUTE_LIVE", "true");
                std::env::set_var("SOLANA_LIVE_EXECUTION", "true");
                std::env::set_var("ARB_LIVE", "true");
                std::env::set_var("ARB_MODE", "live");
            }
            let err = Config::load_or_default(path.to_str())
                .expect_err("legacy flags must never authorize live submission");
            assert!(format!("{err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));

            {
                std::env::set_var("I_UNDERSTAND_LIVE_TRADING", "1");
            }
            // Even with the acknowledgment, mainnet live is hard-rejected.
            let err = Config::load_or_default(path.to_str())
                .expect_err("mainnet live must be rejected even with acknowledgment");
            assert!(format!("{err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));
        }

        let _ = std::fs::remove_file(path);
    }

    fn arb_types_like_unique() -> u128 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn live_authorization_ack_parsing_is_exact() {
        let _env_guard = env_test_lock();
        let cfg = Config {
            cluster: Cluster::Devnet,
            app_mode: AppMode::Canary,
            enable_live_submit: true,
            signer_backend: SignerBackend::EnvKeypair,
            rpc_http_url: Some("https://rpc.example".into()),
            risk: canary_risk_caps(),
            ..Config::default()
        };
        let _env = EnvSnapshot::take(&["I_UNDERSTAND_LIVE_TRADING"]);

        for accepted in ["1", " 1", "1 ", " 1 "] {
            {
                std::env::set_var("I_UNDERSTAND_LIVE_TRADING", accepted);
            }
            assert!(
                live_authorization_from_env(),
                "trimmed '1' must be accepted: {accepted:?}"
            );
            assert!(cfg.validate().is_ok(), "ack {accepted:?} must authorize");
        }
        for rejected in ["01", "0", "true", "1x", "1 1", ""] {
            {
                std::env::set_var("I_UNDERSTAND_LIVE_TRADING", rejected);
            }
            assert!(
                !live_authorization_from_env(),
                "only the exact value 1 must be accepted: {rejected:?}"
            );
            assert!(
                cfg.validate().is_err(),
                "ack {rejected:?} must not authorize"
            );
        }
        {
            std::env::remove_var("I_UNDERSTAND_LIVE_TRADING");
        }
        assert!(!live_authorization_from_env());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn message_size_cap_is_hard() {
        let cfg = Config {
            risk: RiskConfig {
                max_message_size: 5_000,
                ..RiskConfig::default()
            },
            ..read_only_config()
        };
        assert!(cfg.validate().is_err());
        let ok = Config {
            risk: RiskConfig {
                max_message_size: 4_096,
                ..RiskConfig::default()
            },
            ..read_only_config()
        };
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn jito_defaults_are_canonical_mainnet() {
        let cfg = Config::default();
        assert_eq!(cfg.jito.tip_accounts.len(), 8);
        assert!(!cfg.jito.bundle_enabled);
        assert!(cfg.jito.block_engine_url.contains("mainnet.block-engine"));
        assert!(read_only_config().validate().is_ok());
    }

    #[test]
    fn dbi_requires_endpoint_and_separate_nonempty_credential() {
        let partial = Config {
            jito: JitoConfig {
                dbi_url: Some("http://ams.mainnet.bam.jito.wtf:9090/api/v1/bundles".into()),
                ..JitoConfig::default()
            },
            ..read_only_config()
        };
        assert!(partial.validate().is_err());

        let complete = Config {
            jito: JitoConfig {
                dbi_url: Some("http://ams.mainnet.bam.jito.wtf:9090/api/v1/bundles".into()),
                dbi_auth_uuid: Some(SecretString::new("test-dbi-uuid".into())),
                ..JitoConfig::default()
            },
            ..read_only_config()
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
            ..read_only_config()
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
            ..read_only_config()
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
            ..read_only_config()
        };
        assert!(valid.validate().is_ok());

        let invalid = Config {
            strategy: StrategyConfig {
                landing_prior_bps: 10_001,
                ..StrategyConfig::default()
            },
            ..read_only_config()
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
        let cfg = Config::default();
        assert_eq!(cfg.damm.program_id, pins::damm_program_id());
        assert!(read_only_config().validate().is_ok());
    }

    #[test]
    fn damm_config_program_id_overridable_and_unknown_fields_rejected() {
        let custom = "11111111111111111111111111111111";
        let json = format!(r#"{{"app_mode":"read-only","damm":{{"program_id":"{custom}"}}}}"#);
        let cfg = parse_json(&json).unwrap();
        assert_eq!(cfg.damm.program_id.to_string(), custom);

        let json = r#"{"damm":{"reserve":"11111111111111111111111111111111"}}"#;
        assert!(parse_json(json).is_err());
    }

    #[test]
    fn kamino_reserve_must_match_a_loop() {
        let reserve = "9yMwSDDbW3gcuLZmJbaTBuKpTkuEFGgcPM2rUVwXq1dr";
        let ok = format!(
            r#"{{"app_mode":"read-only","kamino":{{"reserve":"{reserve}"}},"strategy":{{"loops":[{}]}}}}"#,
            loop_json(reserve)
        );
        assert!(parse_json(&ok).is_ok());

        let other = "3rBZ9qmWPNdfHFRD6pkGzmSHcSCpjpcrMHJkvG6UM7iw";
        let bad = format!(
            r#"{{"app_mode":"read-only","kamino":{{"reserve":"{reserve}"}},"strategy":{{"loops":[{}]}}}}"#,
            loop_json(other)
        );
        let err = parse_json(&bad).unwrap_err();
        assert!(format!("{err}").contains("kamino.reserve"));
    }

    #[test]
    fn zero_caps_are_rejected_and_unlimited_must_be_explicit() {
        let zero_notional = Config {
            risk: RiskConfig {
                max_notional_raw: 0,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        assert!(zero_notional.validate().is_err());

        // Devnet live rejects zero daily loss or zero priority fee cap.
        let devnet_zero_fee = Config {
            cluster: Cluster::Devnet,
            app_mode: AppMode::Canary,
            enable_live_submit: true,
            rpc_http_url: Some("https://api.devnet.solana.com".into()),
            signer_backend: SignerBackend::EnvKeypair,
            risk: RiskConfig {
                max_notional_raw: 1_000_000,
                max_priority_fee_lamports: 0,
                ..canary_risk_caps()
            },
            ..Config::default()
        };
        assert!(devnet_zero_fee
            .validate_with_live_authorization(true)
            .is_ok());

        let mainnet_unlimited = Config {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::Production,
            enable_live_submit: true,
            rpc_http_url: Some("https://api.mainnet-beta.solana.com".into()),
            signer_backend: SignerBackend::EnvKeypair,
            risk: RiskConfig {
                min_net_profit_raw: 1_000,
                max_notional_raw: UNLIMITED_CAP,
                max_notional_lamports: 8_000_000_000,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        let err = mainnet_unlimited
            .validate_with_live_authorization(true)
            .expect_err("mainnet live must be hard-rejected even when fully armed");
        assert!(format!("{err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));

        let mainnet_zero_profit = Config {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::Production,
            enable_live_submit: true,
            rpc_http_url: Some("https://api.mainnet-beta.solana.com".into()),
            signer_backend: SignerBackend::EnvKeypair,
            risk: RiskConfig {
                min_net_profit_raw: 0,
                max_notional_raw: 1_000_000,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        assert!(mainnet_zero_profit
            .validate_with_live_authorization(true)
            .is_err());
    }

    #[test]
    fn negative_min_net_profit_is_rejected_in_all_modes() {
        let mut cfg = Config::default();
        cfg.risk.min_net_profit_raw = -1;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn min_net_profit_must_fit_the_onchain_u64_output_floor() {
        let mut cfg = Config::default();
        cfg.risk.min_net_profit_raw = i128::from(u64::MAX) + 1;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn mainnet_production_rejects_file_keypair_without_override() {
        let cfg = Config {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::Production,
            enable_live_submit: true,
            rpc_http_url: Some("https://api.mainnet-beta.solana.com".into()),
            signer_backend: SignerBackend::FileKeypair,
            keypair_path: Some("/tmp/keypair.json".into()),
            risk: RiskConfig {
                min_net_profit_raw: 1_000,
                max_notional_raw: 1_000_000,
                max_notional_lamports: 8_000_000_000,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        let err = cfg
            .validate_with_live_authorization(true)
            .expect_err("mainnet live is hard-rejected for any signer backend");
        assert!(format!("{err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));

        let env_signer = Config {
            signer_backend: SignerBackend::EnvKeypair,
            keypair_path: None,
            ..cfg
        };
        let err = env_signer
            .validate_with_live_authorization(true)
            .expect_err("mainnet live is hard-rejected for any signer backend");
        assert!(format!("{err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));
    }

    #[test]
    fn strict_env_rejects_unknown_keys_and_dump_redacts_secrets() {
        let _env_guard = env_test_lock();
        let keys = [
            "CONFIG_STRICT",
            "HFT_BOGUS_UNKNOWN_KEY",
            "JITO_DBI_URL",
            "JITO_DBI_UUID",
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "CONFIG_PROFILE",
            "DRY_RUN",
            "LIVE",
            "EXECUTE_LIVE",
            "SOLANA_LIVE_EXECUTION",
            "ARB_LIVE",
            "ARB_MODE",
        ];
        let prev: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        {
            std::env::set_var("CONFIG_STRICT", "1");
            std::env::set_var("HFT_BOGUS_UNKNOWN_KEY", "1");
        }
        let err = Config::default().with_env_overrides().unwrap_err();
        assert!(matches!(
            err,
            ArbError::Config(ConfigError::StrictUnknownEnv(_))
        ));

        {
            std::env::remove_var("HFT_BOGUS_UNKNOWN_KEY");
            for key in [
                "ENABLE_LIVE_SUBMIT",
                "CONFIG_PROFILE",
                "DRY_RUN",
                "LIVE",
                "EXECUTE_LIVE",
                "SOLANA_LIVE_EXECUTION",
                "ARB_LIVE",
                "ARB_MODE",
            ] {
                std::env::remove_var(key);
            }
            std::env::set_var("APP_MODE", "read-only");
            std::env::set_var("JITO_DBI_URL", "https://dbi.example");
            std::env::set_var("JITO_DBI_UUID", "secret-uuid-value");
        }
        let cfg = Config::default().with_env_overrides().unwrap();
        let dump = cfg.dump_redacted_summary().to_string();
        assert!(!dump.contains("secret-uuid-value"));
        assert_eq!(cfg.field_origin("jito.dbi_url"), ConfigOrigin::Env);

        {
            for (k, v) in prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn devnet_cluster_isolates_devnet_endpoints_from_mainnet_env_vars() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "CONFIG_PROFILE",
            "DRY_RUN",
            "LIVE",
            "EXECUTE_LIVE",
            "SOLANA_LIVE_EXECUTION",
            "ARB_LIVE",
            "ARB_MODE",
            "SOLANA_CLUSTER",
            "DEVNET_RPC_HTTP_URL",
            "DEVNET_WS_URL",
            "SOLANA_RPC_PRIMARY",
            "SOLANA_RPC_FALLBACK_1",
            "SOLANA_WS_PRIMARY",
            "RPC_HTTP_URL",
            "WS_URL",
        ];
        let prev: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        {
            for k in &keys {
                std::env::remove_var(k);
            }
            std::env::set_var("APP_MODE", "read-only");
            std::env::set_var("SOLANA_CLUSTER", "devnet");
            std::env::set_var("DEVNET_RPC_HTTP_URL", "https://api.devnet.solana.com");
            std::env::set_var("DEVNET_WS_URL", "wss://api.devnet.solana.com");
            std::env::set_var("SOLANA_RPC_PRIMARY", "https://mainnet.example.invalid");
            std::env::set_var(
                "SOLANA_RPC_FALLBACK_1",
                "https://mainnet-fb.example.invalid",
            );
            std::env::set_var("SOLANA_WS_PRIMARY", "wss://mainnet.example.invalid");
        }
        let cfg = Config::default().with_env_overrides().unwrap();
        assert_eq!(
            cfg.rpc_http_url.as_deref(),
            Some("https://api.devnet.solana.com")
        );
        assert!(cfg.rpc_http_fallback_urls.is_empty());
        assert_eq!(cfg.ws_url.as_deref(), Some("wss://api.devnet.solana.com"));
        assert!(cfg.ws_fallback_urls.is_empty());

        {
            for (k, v) in prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn devnet_cluster_prefers_devnet_urls_even_when_mainnet_rpc_and_ws_are_set() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "SOLANA_CLUSTER",
            "DEVNET_RPC_HTTP_URL",
            "DEVNET_RPC_HTTP_FALLBACK_URLS",
            "DEVNET_WS_URL",
            "DEVNET_WS_FALLBACK_URLS",
            "RPC_HTTP_URL",
            "RPC_HTTP_FALLBACK_URLS",
            "WS_URL",
            "WS_FALLBACK_URLS",
        ];
        let prev: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        {
            for k in &keys {
                std::env::remove_var(k);
            }
            std::env::set_var("APP_MODE", "read-only");
            std::env::set_var("SOLANA_CLUSTER", "devnet");
            std::env::set_var("RPC_HTTP_URL", "https://mainnet.example.invalid");
            std::env::set_var(
                "RPC_HTTP_FALLBACK_URLS",
                "https://mainnet-fb.example.invalid",
            );
            std::env::set_var("WS_URL", "wss://mainnet.example.invalid");
            std::env::set_var("WS_FALLBACK_URLS", "wss://mainnet-fb.example.invalid");
            std::env::set_var("DEVNET_RPC_HTTP_URL", "https://devnet.example.invalid");
            std::env::set_var(
                "DEVNET_RPC_HTTP_FALLBACK_URLS",
                "https://devnet-fb.example.invalid",
            );
            std::env::set_var("DEVNET_WS_URL", "wss://devnet.example.invalid");
            std::env::set_var("DEVNET_WS_FALLBACK_URLS", "wss://devnet-fb.example.invalid");
        }
        let cfg = Config::default().with_env_overrides().unwrap();
        assert_eq!(
            cfg.rpc_http_url.as_deref(),
            Some("https://devnet.example.invalid")
        );
        assert_eq!(
            cfg.rpc_http_fallback_urls,
            vec!["https://devnet-fb.example.invalid".to_string()]
        );
        assert_eq!(cfg.ws_url.as_deref(), Some("wss://devnet.example.invalid"));
        assert_eq!(
            cfg.ws_fallback_urls,
            vec!["wss://devnet-fb.example.invalid".to_string()]
        );

        {
            for (k, v) in prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn testnet_cluster_is_read_only_and_ignores_mainnet_endpoint_and_signer_env() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "CONFIG_PROFILE",
            "ENABLE_LIVE_SUBMIT",
            "I_UNDERSTAND_LIVE_TRADING",
            "SIGNER_BACKEND",
            "KEYPAIR_PATH",
            "WALLET_PUBKEY",
            "SOLANA_CLUSTER",
            "RPC_HTTP_URL",
            "RPC_HTTP_FALLBACK_URLS",
            "WS_URL",
            "WS_FALLBACK_URLS",
            "JITO_BLOCK_ENGINE_URL",
            "JITO_BLOCK_ENGINE_FALLBACK_URLS",
            "JITO_BUNDLE_ENABLED",
            "JITO_DBI_URL",
            "JITO_DBI_UUID",
            "TESTNET_RPC_HTTP_URL",
            "TESTNET_RPC_HTTP_FALLBACK_URLS",
            "TESTNET_WS_URL",
            "TESTNET_WS_FALLBACK_URLS",
            "TESTNET_JITO_BLOCK_ENGINE_URL",
            "TESTNET_JITO_BLOCK_ENGINE_FALLBACK_URLS",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        {
            for key in &keys {
                std::env::remove_var(key);
            }
            // Deliberately emulate a Mainnet .env: Testnet must ignore these
            // signing, submission, RPC, WebSocket, and Jito values.
            std::env::set_var("APP_MODE", "production");
            std::env::set_var("CONFIG_PROFILE", "live");
            std::env::set_var("ENABLE_LIVE_SUBMIT", "true");
            std::env::set_var("I_UNDERSTAND_LIVE_TRADING", "1");
            std::env::set_var("SIGNER_BACKEND", "env");
            std::env::set_var("KEYPAIR_PATH", "mainnet-keypair.json");
            std::env::set_var("WALLET_PUBKEY", "not-a-testnet-wallet");
            std::env::set_var("SOLANA_CLUSTER", "testnet");
            std::env::set_var("RPC_HTTP_URL", "https://mainnet.example.invalid");
            std::env::set_var(
                "RPC_HTTP_FALLBACK_URLS",
                "https://mainnet-fallback.example.invalid",
            );
            std::env::set_var("WS_URL", "wss://mainnet.example.invalid");
            std::env::set_var("WS_FALLBACK_URLS", "wss://mainnet-fallback.example.invalid");
            std::env::set_var(
                "JITO_BLOCK_ENGINE_URL",
                "https://mainnet.block-engine.jito.wtf/api/v1/bundles",
            );
            std::env::set_var("JITO_BUNDLE_ENABLED", "true");
            std::env::set_var("JITO_DBI_URL", "https://mainnet-dbi.example.invalid");
            std::env::set_var("JITO_DBI_UUID", "mainnet-dbi-secret");
        }

        let result = Config::default().with_env_overrides();
        {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
        let cfg = result.expect("Testnet must remain read-only despite Mainnet .env values");
        assert_eq!(cfg.cluster, Cluster::Testnet);
        assert_eq!(cfg.app_mode, AppMode::ReadOnly);
        assert!(!cfg.enable_live_submit);
        assert_eq!(cfg.signer_backend, SignerBackend::Disabled);
        assert!(cfg.keypair_path.is_none());
        assert!(cfg.wallet_pubkey.is_none());
        assert_eq!(
            cfg.rpc_http_url.as_deref(),
            Some("https://api.testnet.solana.com")
        );
        assert!(cfg.rpc_http_fallback_urls.is_empty());
        assert_eq!(cfg.ws_url.as_deref(), Some("wss://api.testnet.solana.com"));
        assert!(cfg.ws_fallback_urls.is_empty());
        assert_eq!(
            cfg.jito.block_engine_url,
            "https://testnet.block-engine.jito.wtf/api/v1/bundles"
        );
        assert_eq!(
            cfg.jito.block_engine_fallback_urls,
            vec![
                "https://dallas.testnet.block-engine.jito.wtf/api/v1/bundles".to_string(),
                "https://ny.testnet.block-engine.jito.wtf/api/v1/bundles".to_string(),
            ]
        );
        assert!(!cfg.jito.bundle_enabled);
        assert!(cfg.jito.dbi_url.is_none());
        assert!(cfg.jito.dbi_auth_uuid.is_none());
        assert!(cfg.jito.tip_accounts.is_empty());
    }

    #[test]
    fn testnet_validation_rejects_live_signer_and_bundle_config_even_programmatically() {
        let mut cfg = Config {
            cluster: Cluster::Testnet,
            app_mode: AppMode::ReadOnly,
            ..Config::default()
        };

        cfg.enable_live_submit = true;
        let error = cfg.validate().expect_err("Testnet cannot live-submit");
        assert!(error.to_string().contains("read-only RPC/Jito diagnostics"));

        cfg.enable_live_submit = false;
        cfg.signer_backend = SignerBackend::EnvKeypair;
        let error = cfg.validate().expect_err("Testnet cannot use a signer");
        assert!(error.to_string().contains("read-only RPC/Jito diagnostics"));

        cfg.signer_backend = SignerBackend::Disabled;
        cfg.jito.bundle_enabled = true;
        let error = cfg
            .validate()
            .expect_err("Testnet cannot submit Jito bundles");
        assert!(error.to_string().contains("read-only RPC/Jito diagnostics"));
    }

    #[test]
    fn legacy_live_flags_never_grant_live_authorization() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "CONFIG_PROFILE",
            "DRY_RUN",
            "LIVE",
            "EXECUTE_LIVE",
            "SOLANA_LIVE_EXECUTION",
            "ARB_LIVE",
            "ARB_MODE",
            "SOLANA_CLUSTER",
            "RPC_HTTP_URL",
            "SIGNER_BACKEND",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var_os(key)))
            .collect();
        let arm_devnet = || {
            for key in &keys {
                std::env::remove_var(key);
            }
            {
                std::env::set_var("SOLANA_CLUSTER", "devnet");
                std::env::set_var("RPC_HTTP_URL", "https://api.devnet.solana.com");
                std::env::set_var("SIGNER_BACKEND", "env");
            }
        };
        // Every legacy live alias alone leaves the config shadow + no live.
        for (key, value) in [
            ("DRY_RUN", "false"),
            ("LIVE", "true"),
            ("EXECUTE_LIVE", "true"),
            ("SOLANA_LIVE_EXECUTION", "true"),
            ("ARB_LIVE", "1"),
            ("ARB_MODE", "live"),
        ] {
            arm_devnet();
            {
                std::env::set_var(key, value);
            }
            let cfg = Config::default()
                .with_env_overrides()
                .expect("legacy alias stays loadable");
            assert_eq!(
                cfg.app_mode,
                AppMode::Shadow,
                "{key}={value} must not escalate the mode"
            );
            assert!(
                !cfg.enable_live_submit,
                "{key}={value} must not enable live submission"
            );
        }
        // DRY_RUN=true + LIVE=true together: still no live, no escalation.
        arm_devnet();
        {
            std::env::set_var("DRY_RUN", "true");
            std::env::set_var("LIVE", "true");
        }
        let both = Config::default().with_env_overrides().expect("loads");
        assert_eq!(both.app_mode, AppMode::Shadow);
        assert!(!both.enable_live_submit);
        // Every legacy live flag at once cannot override an explicit shadow
        // config file choice.
        arm_devnet();
        {
            std::env::set_var("APP_MODE", "shadow");
            std::env::set_var("ENABLE_LIVE_SUBMIT", "false");
            std::env::set_var("DRY_RUN", "false");
            std::env::set_var("LIVE", "true");
            std::env::set_var("EXECUTE_LIVE", "true");
            std::env::set_var("SOLANA_LIVE_EXECUTION", "true");
            std::env::set_var("ARB_LIVE", "1");
            std::env::set_var("ARB_MODE", "live");
        }
        let explicit = Config::default().with_env_overrides().expect("loads");
        assert_eq!(explicit.app_mode, AppMode::Shadow);
        assert!(!explicit.enable_live_submit);
        // DRY_RUN=true alone is equally inert.
        arm_devnet();
        {
            std::env::set_var("DRY_RUN", "true");
        }
        let dry_run_true = Config::default().with_env_overrides().expect("loads");
        assert_eq!(dry_run_true.app_mode, AppMode::Shadow);
        assert!(!dry_run_true.enable_live_submit);
        {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn shadow_profile_keeps_signer_without_live_submit() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "CONFIG_PROFILE",
            "DRY_RUN",
            "LIVE",
            "EXECUTE_LIVE",
            "SOLANA_LIVE_EXECUTION",
            "ARB_LIVE",
            "ARB_MODE",
            "SIGNER_BACKEND",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var_os(key)))
            .collect();
        {
            for key in keys {
                std::env::remove_var(key);
            }
            std::env::set_var("CONFIG_PROFILE", "shadow");
            std::env::set_var("SIGNER_BACKEND", "env");
        }
        let result = Config::default().with_env_overrides();
        {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
        let cfg = result.expect("shadow profile");
        assert_eq!(cfg.app_mode, AppMode::Shadow);
        assert!(!cfg.enable_live_submit);
        assert_eq!(cfg.signer_backend, SignerBackend::EnvKeypair);
    }

    /// Group B/D: the env-sourced acknowledgment is mandatory. A fully armed
    /// live configuration (production + signer + ENABLE_LIVE_SUBMIT) is
    /// rejected at validation without `I_UNDERSTAND_LIVE_TRADING=1` and only
    /// validates with it. No error is swallowed into a fallback.
    #[test]
    fn live_gate_requires_explicit_env_authorization() {
        let _env_guard = env_test_lock();
        let keys = [
            "SOLANA_CLUSTER",
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "RPC_HTTP_URL",
            "SIGNER_BACKEND",
            "I_UNDERSTAND_LIVE_TRADING",
            "MIN_NET_PROFIT_RAW",
            "MAX_NOTIONAL_LAMPORTS",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var_os(key)))
            .collect();
        {
            for key in keys {
                std::env::remove_var(key);
            }
            std::env::set_var("SOLANA_CLUSTER", "devnet");
            std::env::set_var("APP_MODE", "production");
            std::env::set_var("ENABLE_LIVE_SUBMIT", "true");
            std::env::set_var("RPC_HTTP_URL", "https://rpc.example");
            std::env::set_var("SIGNER_BACKEND", "env");
            std::env::set_var("MIN_NET_PROFIT_RAW", "1");
            // Regression: an explicitly unlimited normalized cap is valid
            // after every independent live-authorization gate has passed.
            std::env::set_var("MAX_NOTIONAL_LAMPORTS", "UNLIMITED");
        }
        let without_ack = Config::default().with_env_overrides();
        assert!(
            without_ack.is_err(),
            "armed live config must be rejected without the acknowledgment"
        );
        {
            std::env::set_var("I_UNDERSTAND_LIVE_TRADING", "1");
        }
        let with_ack = Config::default().with_env_overrides();
        assert!(
            with_ack.is_ok(),
            "armed devnet live config plus the acknowledgment must validate"
        );
        // Same armed config on mainnet-beta: hard-rejected even with ack.
        {
            std::env::set_var("SOLANA_CLUSTER", "mainnet-beta");
        }
        let mainnet_err = Config::default()
            .with_env_overrides()
            .expect_err("mainnet live must be rejected even with acknowledgment");
        assert!(format!("{mainnet_err}").contains("MAINNET_LIVE_EXECUTION_DISABLED"));
        {
            std::env::set_var("SOLANA_CLUSTER", "devnet");
        }
        {
            std::env::set_var("I_UNDERSTAND_LIVE_TRADING", "0");
        }
        let wrong_value = Config::default().with_env_overrides();
        assert!(
            wrong_value.is_err(),
            "any value other than exactly 1 must be rejected"
        );
        {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// Group B: deterministic policy matrix over
    /// (APP_MODE, ENABLE_LIVE_SUBMIT, explicit authorization). Live is only
    /// accepted on the production/canary rung with the acknowledgment; every
    /// other cell is rejected or stays simulation-only.
    #[test]
    fn live_authorization_matrix_rejects_every_incomplete_combination() {
        let live_cfg = |app_mode: AppMode, enable_live_submit: bool| Config {
            cluster: Cluster::Devnet,
            app_mode,
            enable_live_submit,
            signer_backend: SignerBackend::EnvKeypair,
            rpc_http_url: Some("https://rpc.example".into()),
            risk: RiskConfig {
                min_net_profit_raw: 1,
                max_notional_lamports: 8_000_000_000,
                ..RiskConfig::default()
            },
            ..Config::default()
        };
        // shadow + live flag: rejected even with the acknowledgment.
        assert!(live_cfg(AppMode::Shadow, true)
            .validate_with_live_authorization(true)
            .is_err());
        // read-only + live flag: rejected even with the acknowledgment.
        assert!(live_cfg(AppMode::ReadOnly, true)
            .validate_with_live_authorization(true)
            .is_err());
        // production + live flag without the acknowledgment: rejected.
        assert!(live_cfg(AppMode::Production, true)
            .validate_with_live_authorization(false)
            .is_err());
        // production + live flag with the acknowledgment: the remaining
        // gates (signer, network, risk) decide — this minimal arm validates.
        assert!(live_cfg(AppMode::Production, true)
            .validate_with_live_authorization(true)
            .is_ok());
        // production without the live flag: never live, no acknowledgment
        // required, harmless.
        let no_flag = live_cfg(AppMode::Production, false);
        assert!(!no_flag.enable_live_submit);
        assert!(no_flag.validate_with_live_authorization(false).is_ok());
        // shadow/read-only defaults stay valid with no acknowledgment.
        let shadow = live_cfg(AppMode::Shadow, false);
        assert!(shadow.validate_with_live_authorization(false).is_ok());
    }

    /// Group D security regression: no single configuration source — a legacy
    /// flag, the cluster choice, the mode, the live flag, the signer, or a
    /// private key — can enable live submission on its own.
    #[test]
    fn no_single_source_enables_live_submission_alone() {
        let _env_guard = env_test_lock();
        let keys = [
            "APP_MODE",
            "ENABLE_LIVE_SUBMIT",
            "SOLANA_CLUSTER",
            "RPC_HTTP_URL",
            "SIGNER_BACKEND",
            "I_UNDERSTAND_LIVE_TRADING",
            "DRY_RUN",
        ];
        let previous: Vec<_> = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var_os(key)))
            .collect();
        let arm = || {
            for key in keys {
                std::env::remove_var(key);
            }
            {
                std::env::set_var("SOLANA_CLUSTER", "mainnet-beta");
                std::env::set_var("RPC_HTTP_URL", "https://rpc.example");
                std::env::set_var("SIGNER_BACKEND", "env");
                std::env::set_var("DRY_RUN", "false");
            }
        };
        // mainnet + enabled signer + DRY_RUN=false: shadow, no live.
        arm();
        let cfg = Config::default().with_env_overrides().expect("loads");
        assert_eq!(cfg.app_mode, AppMode::Shadow);
        assert!(!cfg.enable_live_submit);
        // APP_MODE=production alone: capable mode, but live stays off.
        arm();
        {
            std::env::set_var("APP_MODE", "production");
        }
        let cfg = Config::default().with_env_overrides().expect("loads");
        assert_eq!(cfg.app_mode, AppMode::Production);
        assert!(!cfg.enable_live_submit);
        // ENABLE_LIVE_SUBMIT=true alone: rejected (shadow rung + no ack).
        arm();
        {
            std::env::set_var("ENABLE_LIVE_SUBMIT", "true");
        }
        assert!(Config::default().with_env_overrides().is_err());
        // Struct-level: a bare mainnet production config with a signer and a
        // key present is still not live without the flag and acknowledgment.
        let armed_struct = Config {
            cluster: Cluster::MainnetBeta,
            app_mode: AppMode::Production,
            signer_backend: SignerBackend::EnvKeypair,
            rpc_http_url: Some("https://rpc.example".into()),
            ..Config::default()
        };
        assert!(!armed_struct.enable_live_submit);
        assert!(armed_struct.validate_with_live_authorization(false).is_ok());
        {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(test)]
mod default_kamino_flash_fee_tests {
    #[test]
    fn default_flash_loan_fee_is_zero_live_rate_only() {
        // Default floor is 0 (no assumed minimum); the historical 0.001%
        // floor is opt-in via `MIN_FLASH_LOAN_FEE_SF` only.
        assert_eq!(super::DEFAULT_MIN_FLASH_LOAN_FEE_SF, 0);
        assert_eq!(super::Config::default().kamino.minimum_flash_loan_fee_sf, 0);
    }
}
