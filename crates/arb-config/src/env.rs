use crate::{
    env_bool, env_i128, env_pubkeys_csv, env_string_list_csv, env_u32, env_u64, env_usize,
    parse_cap_u32, parse_cap_u64, parse_ratio, AppMode, ArbLoopSpec, Cluster, ComputeUnitLimitMode,
    Config, ConfigError, ConfigOrigin, ConfigProfile, DiscoveryMode, SignerBackend,
};
use arb_errors::ArbResult;
use solana_pubkey::Pubkey;
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;

const KNOWN_STRICT_ENV_KEYS: &[&str] = &[
    "APP_MODE",
    "WS_COMMITMENT",
    "BOT_SLOT_SKEW_RECOVERY",
    "BOT_SLOT_SKEW_MICRO_BATCH_MAX",
    "SOLANA_CLUSTER",
    "CONFIG_PATH",
    "CONFIG_DUMP",
    "CONFIG_STRICT",
    "CONFIG_PROFILE",
    "RPC_HTTP_URL",
    "RPC_HTTP_FALLBACK_URLS",
    "DEVNET_RPC_HTTP_URL",
    "DEVNET_RPC_HTTP_FALLBACK_URLS",
    "TESTNET_RPC_HTTP_URL",
    "TESTNET_RPC_HTTP_FALLBACK_URLS",
    "TESTNET_WS_URL",
    "TESTNET_WS_FALLBACK_URLS",
    "TESTNET_JITO_BLOCK_ENGINE_URL",
    "TESTNET_JITO_BLOCK_ENGINE_FALLBACK_URLS",
    "SOLANA_DEVNET_RPC_URL",
    "SHYFT_DEVNET_RPC_URL",
    "SOLANA_RPC_PRIMARY",
    "SOLANA_RPC_URL",
    "SOLANA_MAINNET_RPC_FALLBACK",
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
    "WS_FALLBACK_URLS",
    "DEVNET_WS_URL",
    "DEVNET_WS_FALLBACK_URLS",
    "TESTNET_WS_URL",
    "TESTNET_WS_FALLBACK_URLS",
    "SOLANA_WS_PRIMARY",
    "SOLANA_WS_RPC_FALLBACK_URLS",
    "SOLANA_WS_FALLBACK_1",
    "SOLANA_WS_FALLBACK_2",
    "SOLANA_WS_RPC_FALLBACK_1",
    "SOLANA_WS_RPC_FALLBACK_2",
    "SOLANA_WS_RPC_FALLBACK_3",
    "SOLANA_WS_RPC_FALLBACK_4",
    "SOLANA_WS_RPC_FALLBACK_5",
    "SOLANA_WS_RPC_FALLBACK_6",
    "SOLANA_WS_RPC_FALLBACK_7",
    "SOLANA_WS_RPC_FALLBACK_8",
    "SOLANA_MAINNET_PUBLIC_WS",
    "SOLANA_PUBLICNODE_WS",
    "SOLANA_PUBLICNODE_RPC",
    "SIGNER_BACKEND",
    "SIGNER_KEYPAIR_ENV",
    "SIGNER_KEYPAIR_JSON",
    "SIGNER_ALLOWED_PROGRAMS",
    "SIGNER_MAX_TX_VALUE_LAMPORTS",
    "ENABLE_LIVE_SUBMIT",
    "I_UNDERSTAND_LIVE_TRADING",
    "DRY_RUN",
    "LIVE",
    "EXECUTE_LIVE",
    "SOLANA_LIVE_EXECUTION",
    "ARB_LIVE",
    "ARB_MODE",
    "KEYPAIR_PATH",
    "WALLET_PUBKEY",
    "JITO_BLOCK_ENGINE_URL",
    "JITO_BLOCK_ENGINE_FALLBACK_URLS",
    "TESTNET_JITO_BLOCK_ENGINE_URL",
    "TESTNET_JITO_BLOCK_ENGINE_FALLBACK_URLS",
    "JITO_BUNDLE_ENABLED",
    "JITO_DBI_URL",
    "JITO_DBI_UUID",
    "JITO_TIP_ACCOUNTS",
    "JITO_TIP_ACCOUNTS_REFRESH_SECS",
    "JITO_DONT_FRONT_ACCOUNT",
    "MIN_BUNDLE_TIP_LAMPORTS",
    "MIN_BLOCKHASH_MARGIN",
    "SKIP_PREFLIGHT_ON_SEND",
    "LAMPORTS_PER_SIGNATURE",
    "MAX_LAMPORTS_PER_SIGNATURE",
    "MAX_DAILY_LOSS_LAMPORTS",
    "MAX_HOURLY_LOSS_LAMPORTS",
    "MAX_TRADES_PER_MINUTE",
    "MAX_NOTIONAL_LAMPORTS",
    "MAX_POOL_EXPOSURE_RAW",
    "MIN_NET_PROFIT_RAW",
    "MIN_NET_PROFIT_LAMPORTS",
    "MAX_NOTIONAL_RAW",
    "MAX_SLIPPAGE_BPS",
    "MAX_PRICE_IMPACT_BPS",
    "MAX_STALENESS_SLOTS",
    "MAX_SLOT_SKEW",
    "MAX_BIN_ARRAYS_PER_SWAP",
    "REJECT_ON_BIN_ARRAY_BOUND",
    "MAX_MESSAGE_SIZE",
    "COMPUTE_UNIT_LIMIT",
    "COMPUTE_UNIT_LIMIT_MODE",
    "CU_SAFETY_MARGIN_BPS",
    "CU_FIXED_OVERHEAD",
    "MAX_COMPUTE_UNIT_PRICE",
    "LOADED_ACCOUNTS_DATA_SIZE_LIMIT",
    "POOL_ALLOWLIST",
    "MINT_ALLOWLIST",
    "MAX_PRIORITY_FEE_LAMPORTS",
    "MAX_TIP_LAMPORTS",
    "ACCOUNT_REFRESH_SECS",
    "LOOPS_FILE",
    "LOOPS_JSON",
    "DISCOVERY_MODE",
    "DISCOVERY_INVENTORY_FILE",
    "DISCOVERY_MAX_POOLS_PER_DEX",
    "DISCOVERY_MAX_PAGES",
    "DISCOVERY_RPC_REQUEST_TIMEOUT_MS",
    "DISCOVERY_RPC_MAX_ATTEMPTS_PER_PROVIDER",
    "SCAN_BASE_CURRENCY",
    "SCAN_BASE_FEE_LAMPORTS",
    "SCAN_DEVNET_INVENTORY_MAX_AGE_SECS",
    "SCAN_DEVNET_SMOKE_MIN_NOTIFICATIONS",
    "SCAN_DEVNET_SMOKE_ONLY",
    "SCAN_DEVNET_SMOKE_SECONDS",
    "SCAN_EXPORT_INVENTORY_FILE",
    "SCAN_EXPORT_LOOP_LIMIT",
    "SCAN_EXPORT_LOOPS_FILE",
    "SCAN_INVENTORY_FILE",
    "SCAN_INVENTORY_MODE",
    "SCAN_JITO_TIP_ACCOUNT",
    "SCAN_JITO_TIP_LAMPORTS",
    "SCAN_MAX_CYCLES_PER_RESERVE",
    "SCAN_MAX_LOAN_SIZE_EVALUATIONS",
    "SCAN_MAX_POOLS_PER_DEX",
    "SCAN_MAX_REEVALS_PER_TICK",
    "SCAN_MAX_ROUTE_CANDIDATES",
    "SCAN_MAX_ROUTE_HOPS",
    "SCAN_MAX_WS_ACCOUNT_SUBSCRIPTIONS",
    "SCAN_MIN_NET_PROFIT_RAW",
    "SCAN_PARALLEL_REEVAL_WORKERS",
    "SCAN_PRIORITY_FEE_LAMPORTS",
    "SCAN_PRIORITY_FEE_PERCENTILE_BPS",
    "SCAN_PRIORITY_FEE_REFRESH_MS",
    "SCAN_REPORT_FILE",
    "SCAN_RESCAN_SECONDS",
    "SCAN_SIMULATE",
    "SCAN_SIMULATION_PAYER",
    "SCAN_SIMULATION_SLIPPAGE_BPS",
    "SCAN_TOKEN_ACCOUNT_BATCH_SIZE",
    "SCAN_TOKEN_ACCOUNT_PREFILTER_MAX_KEYS",
    "SCAN_WATCH_SECONDS",
    "SCAN_WS_MAX_ACCOUNTS",
    "SCAN_WS_MAX_CONNECTIONS",
    "SCAN_WS_SHARD_SIZE",
    "COST_ASSET_MINT",
    "OPTIMIZER_CANDIDATES",
    "BORROW_OPTIMIZER_MAX_EVALUATIONS",
    "BORROW_LIQUIDITY_UTILIZATION_BPS",
    "BORROW_DEPTH_SAFETY_BPS",
    "MIN_LOAN_AMOUNT",
    "MAX_DISCOVERY_ROUNDS",
    "LANDING_PRIOR_BPS",
    "LANDING_EWMA_ALPHA_BPS",
    "LANDING_MIN_SAMPLES",
    "LANDING_FEE_BUCKET_LAMPORTS",
    "LANDING_BUCKET_SCHEME",
    "PRIORITY_FEE_PERCENTILE_BPS",
    "V1_PRIORITY_FALLBACK_LAMPORTS",
    "V1_PRIORITY_MIN_LAMPORTS",
    "V1_PRIORITY_MIN_SAMPLES",
    "PRIORITY_FEE_REFRESH_MS",
    "RECONCILE_EVERY_N_CYCLES",
    "MAX_RECONCILE_SLOT_DELTA",
    "LOAN_MINT_RAW_PER_LAMPORT",
    "MAX_PRICE_AGE_MS",
    "MAX_PRICE_CONFIDENCE_BPS",
    "JITO_TIP_PROFIT_BPS",
    "EVAL_PARALLELISM",
    "PIPELINE_CAPACITY",
    "POLL_MS",
    "MAX_FEED_EVENTS_PER_TICK",
    "LANDING_POLL_INTERVAL_MS",
    "MAX_LANDING_POLLS_PER_TICK",
    "STARTUP_PROBE_TIMEOUT_MS",
    "RPC_PROBE_TIMEOUT_MS",
    "RPC_REQUEST_TIMEOUT_MS",
    "RPC_MAX_FAILURES_BEFORE_COOLDOWN",
    "RPC_COOLDOWN_MS",
    "METRICS_BIND",
    "METRICS_READ_TIMEOUT_MS",
    "METRICS_WRITE_TIMEOUT_MS",
    "DLMM_PROGRAM_ID",
    "RAYDIUM_CPMM_PROGRAM_ID",
    "RAYDIUM_CLMM_PROGRAM_ID",
    "DAMM_PROGRAM_ID",
    "KLEND_PROGRAM_ID",
    "KAMINO_RESERVE",
    "MIN_FLASH_LOAN_FEE_SF",
    "METEORA_QUOTE_BIN_ARRAYS_TAKE",
    "DAMM_DEPTH_STEP_BPS",
    "RAYDIUM_CLMM_TICK_ARRAYS_PER_QUOTE",
    "RAYDIUM_CLMM_MAX_WALK_STEPS",
    "RAYDIUM_CLMM_EXTENSION_NAV_CAP",
    "KILL_SWITCH_FILE",
    "KILL_SWITCH_AUTO_RESET_AFTER_SECS",
    "MAX_DATA_LOSS_SECS",
    "HFT_SUBMISSION_JOURNAL",
    "HFT_REALIZED_PNL_LEDGER",
    "ARB_AUDIT_DIR",
];

const STRICT_NAMESPACES: &[&str] = &[
    "ARB_",
    "HFT_",
    "JITO_",
    "KAMINO_",
    "DLMM_",
    "RAYDIUM_",
    "DAMM_",
    "KLEND_",
    "METEORA_",
    "DISCOVERY_",
    "LOOPS_",
    "CONFIG_",
    "LANDING_",
    "COMPUTE_UNIT_",
    "CU_",
    "EVAL_",
    "PIPELINE_",
    "METRICS_",
    "KILL_SWITCH_",
    "SIGNER_",
    "TESTNET_",
];

pub(crate) fn check_strict_env_keys() -> ArbResult<()> {
    let strict = std::env::var("CONFIG_STRICT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if !strict {
        return Ok(());
    }
    for (key, _) in std::env::vars() {
        if STRICT_NAMESPACES.iter().any(|p| key.starts_with(p))
            && !KNOWN_STRICT_ENV_KEYS.contains(&key.as_str())
        {
            return Err(ConfigError::StrictUnknownEnv(key).into());
        }
    }
    Ok(())
}

pub(crate) fn apply_profile(cfg: &mut Config, profile: ConfigProfile) {
    match profile {
        ConfigProfile::Shadow => {
            cfg.app_mode = AppMode::Shadow;
            cfg.enable_live_submit = false;
            cfg.origins.insert("app_mode", ConfigOrigin::Profile);
            cfg.origins
                .insert("enable_live_submit", ConfigOrigin::Profile);
        }
        ConfigProfile::Canary => {
            cfg.app_mode = AppMode::Canary;
            cfg.origins.insert("app_mode", ConfigOrigin::Profile);
        }
        ConfigProfile::Live => {
            cfg.app_mode = AppMode::Production;
            cfg.origins.insert("app_mode", ConfigOrigin::Profile);
        }
    }
}

/// Clamps the canary exposure ceilings (`CANARY_MAX_*`). Idempotent; applied
/// whenever the effective `app_mode` is Canary so the limits follow `APP_MODE`
/// itself, not just `CONFIG_PROFILE`.
fn enforce_canary_limits(cfg: &mut Config) {
    // Borrow-notional and daily/hourly financial-loss caps were intentionally
    // removed: those fields are deprecated/ignored. Only the rolling
    // trade-rate technical throttle is clamped for canary mode.
    cfg.risk.max_trades_per_minute = cfg
        .risk
        .max_trades_per_minute
        .min(crate::CANARY_MAX_TRADES_PER_MINUTE);
}

fn profile_mode(profile: ConfigProfile) -> AppMode {
    match profile {
        ConfigProfile::Shadow => AppMode::Shadow,
        ConfigProfile::Canary => AppMode::Canary,
        ConfigProfile::Live => AppMode::Production,
    }
}

pub(crate) fn apply_env_overrides(cfg: &mut Config) -> ArbResult<()> {
    check_strict_env_keys()?;

    let mut applied_profile_mode: Option<AppMode> = None;
    if let Ok(v) = std::env::var("CONFIG_PROFILE") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            let profile = match trimmed {
                "shadow" => ConfigProfile::Shadow,
                "canary" => ConfigProfile::Canary,
                "live" | "production" => ConfigProfile::Live,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "CONFIG_PROFILE",
                        reason: format!("unknown profile {other}"),
                    }
                    .into())
                }
            };
            applied_profile_mode = Some(profile_mode(profile));
            apply_profile(cfg, profile);
        }
    }

    if let Ok(v) = std::env::var("APP_MODE") {
        cfg.app_mode = match v.as_str() {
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
        cfg.origins.insert("app_mode", ConfigOrigin::Env);
        if let Some(wanted) = applied_profile_mode {
            if wanted != cfg.app_mode {
                return Err(ConfigError::InvalidValue {
                    field: "CONFIG_PROFILE / APP_MODE",
                    reason: format!(
                        "conflicting mode selection: CONFIG_PROFILE selects {wanted:?} but \
                         APP_MODE selects {:?}; set only one, or make both agree",
                        cfg.app_mode
                    ),
                }
                .into());
            }
        }
    }

    if let Ok(v) = std::env::var("SOLANA_CLUSTER") {
        cfg.cluster = match v.as_str() {
            "mainnet-beta" => Cluster::MainnetBeta,
            "devnet" => Cluster::Devnet,
            "testnet" => Cluster::Testnet,
            "localnet" => Cluster::Localnet,
            other => {
                return Err(ConfigError::InvalidValue {
                    field: "SOLANA_CLUSTER",
                    reason: format!("unknown cluster {other}"),
                }
                .into())
            }
        };
        cfg.origins.insert("cluster", ConfigOrigin::Env);
    }

    apply_endpoint_overrides(cfg);
    apply_signer_and_jito_overrides(cfg)?;
    apply_risk_overrides(cfg)?;
    apply_strategy_and_protocol_overrides(cfg)?;
    apply_runtime_overrides(cfg)?;

    // P0 canary safety: the exposure ceilings follow the effective APP_MODE,
    // whatever source selected it (profile, env, or config file), and are
    // re-applied after the RISK_* overrides so a late env override can never
    // widen a canary run back to production-scale limits.
    if cfg.app_mode == AppMode::Canary {
        enforce_canary_limits(cfg);
    }
    Ok(())
}

// P0 live-execution safety: legacy live aliases (`DRY_RUN=false`, `LIVE`,
// `EXECUTE_LIVE`, `SOLANA_LIVE_EXECUTION`, `ARB_LIVE`, `ARB_MODE=live`) are
// deliberately inert. They are still accepted (and listed in
// `KNOWN_STRICT_ENV_KEYS`) for compatibility, but a passive-looking legacy
// variable must never grant live-submission authority, override a stricter
// config-file mode, or escalate Shadow/ReadOnly into Production. Live
// submission is authorized only by the explicit conjunction enforced in
// `crate::validate::validate_live_execution_gate` (APP_MODE on the live rung
// + ENABLE_LIVE_SUBMIT=true + enabled signer + `I_UNDERSTAND_LIVE_TRADING=1`).
fn apply_endpoint_overrides(cfg: &mut Config) {
    let mut rpc_fallbacks = cfg.rpc_http_fallback_urls.clone();
    let mut ws_fallbacks = cfg.ws_fallback_urls.clone();

    if cfg.cluster == Cluster::Devnet {
        for key in [
            "DEVNET_RPC_HTTP_URL",
            "SOLANA_DEVNET_RPC_URL",
            "SHYFT_DEVNET_RPC_URL",
            "RPC_HTTP_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    cfg.rpc_http_url = Some(value.trim().to_string());
                    cfg.origins.insert("rpc_http_url", ConfigOrigin::Env);
                    break;
                }
            }
        }
        let mut devnet_rpc_fallbacks = Vec::new();
        for key in [
            "DEVNET_RPC_HTTP_FALLBACK_URLS",
            "SOLANA_DEVNET_RPC_URL",
            "SHYFT_DEVNET_RPC_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                devnet_rpc_fallbacks.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(str::to_string),
                );
            }
        }
        if devnet_rpc_fallbacks.is_empty() {
            if let Ok(value) = std::env::var("RPC_HTTP_FALLBACK_URLS") {
                rpc_fallbacks.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(str::to_string),
                );
            }
        } else {
            rpc_fallbacks.extend(devnet_rpc_fallbacks);
        }

        for key in ["DEVNET_WS_URL", "WS_URL"] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    cfg.ws_url = Some(value.trim().to_string());
                    cfg.origins.insert("ws_url", ConfigOrigin::Env);
                    break;
                }
            }
        }
        let mut devnet_ws_fallbacks = Vec::new();
        if let Ok(value) = std::env::var("DEVNET_WS_FALLBACK_URLS") {
            devnet_ws_fallbacks.extend(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .map(str::to_string),
            );
        }
        if devnet_ws_fallbacks.is_empty() {
            if let Ok(value) = std::env::var("WS_FALLBACK_URLS") {
                ws_fallbacks.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(str::to_string),
                );
            }
        } else {
            ws_fallbacks.extend(devnet_ws_fallbacks);
        }
    } else if cfg.cluster == Cluster::Testnet {
        cfg.rpc_http_url = Some(
            std::env::var("TESTNET_RPC_HTTP_URL")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "https://api.testnet.solana.com".to_string()),
        );
        cfg.origins.insert("rpc_http_url", ConfigOrigin::Env);
        rpc_fallbacks = env_string_list_csv("TESTNET_RPC_HTTP_FALLBACK_URLS").unwrap_or_default();

        cfg.ws_url = Some(
            std::env::var("TESTNET_WS_URL")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "wss://api.testnet.solana.com".to_string()),
        );
        cfg.origins.insert("ws_url", ConfigOrigin::Env);
        ws_fallbacks = env_string_list_csv("TESTNET_WS_FALLBACK_URLS").unwrap_or_default();
    } else {
        for key in [
            "RPC_HTTP_URL",
            "SOLANA_RPC_PRIMARY",
            "SOLANA_RPC_URL",
            "ALCHEMY_RPC_URL",
            "ALCHEMY_SOLANA_RPC_1",
            "HELIUS_RPC_URL",
            "HELIUS_RPC_URL_1",
            "SOLAMI_RPC_URL",
            "SOLAMI_RPC_2",
            "SHYFT_RPC_URL",
            "NODIT_SOLANA_RPC_URL",
            "SOLANA_PUBLICNODE_RPC",
            "ONFINALITY_RPC_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    cfg.rpc_http_url = Some(value.trim().to_string());
                    cfg.origins.insert("rpc_http_url", ConfigOrigin::Env);
                    break;
                }
            }
        }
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
        for key in [
            "SOLAMI_RPC_URL",
            "SOLAMI_RPC_2",
            "SOLANA_MAINNET_RPC_FALLBACK",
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

        for key in [
            "WS_URL",
            "SOLANA_WS_PRIMARY",
            "HELIUS_WS_URL",
            "HELIUS_WSS_URL",
            "HELIUS_WS_URL_1",
            "SOLAMI_WS_URL",
            "SOLANA_WS_1_URL",
            "SOLANA_MAINNET_PUBLIC_WS",
            "SOLANA_PUBLICNODE_WS",
            "ALCHEMY_WS_URL",
        ] {
            if let Ok(value) = std::env::var(key) {
                if !value.trim().is_empty() {
                    cfg.ws_url = Some(value.trim().to_string());
                    cfg.origins.insert("ws_url", ConfigOrigin::Env);
                    break;
                }
            }
        }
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
        for key in [
            "HELIUS_WS_URL",
            "HELIUS_WSS_URL",
            "HELIUS_WS_URL_1",
            "HELIUS_WS_URL_2",
            "SOLAMI_WS_URL",
            "SOLANA_WS_1_URL",
            "SOLANA_WS_2_URL",
            "SOLANA_WS_3_URL",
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
    }

    let primary_rpc = cfg.rpc_http_url.clone();
    let mut seen_rpc = HashSet::new();
    cfg.rpc_http_fallback_urls = rpc_fallbacks
        .into_iter()
        .filter(|u| Some(u.as_str()) != primary_rpc.as_deref())
        .filter(|u| seen_rpc.insert(u.clone()))
        .collect();

    let primary_ws = cfg.ws_url.clone();
    let mut seen_ws = HashSet::new();
    cfg.ws_fallback_urls = ws_fallbacks
        .into_iter()
        .filter(|u| Some(u.as_str()) != primary_ws.as_deref())
        .filter(|u| seen_ws.insert(u.clone()))
        .collect();
}

fn apply_signer_and_jito_overrides(cfg: &mut Config) -> ArbResult<()> {
    if cfg.cluster == Cluster::Testnet {
        // Testnet is a read-only RPC/Jito diagnostics target until its DEX
        // deployments and transaction path are independently verified.
        // Ignore generic signer/Jito variables so a Mainnet .env cannot leak
        // signing or Block Engine configuration into this environment.
        cfg.app_mode = AppMode::ReadOnly;
        cfg.enable_live_submit = false;
        cfg.signer_backend = SignerBackend::Disabled;
        cfg.signer_keypair_env = None;
        cfg.signer_allowed_programs.clear();
        cfg.keypair_path = None;
        cfg.wallet_pubkey = None;

        cfg.jito.block_engine_url = std::env::var("TESTNET_JITO_BLOCK_ENGINE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "https://testnet.block-engine.jito.wtf/api/v1/bundles".to_string());
        cfg.jito.block_engine_fallback_urls =
            env_string_list_csv("TESTNET_JITO_BLOCK_ENGINE_FALLBACK_URLS").unwrap_or_else(|| {
                vec![
                    "https://dallas.testnet.block-engine.jito.wtf/api/v1/bundles".to_string(),
                    "https://ny.testnet.block-engine.jito.wtf/api/v1/bundles".to_string(),
                ]
            });
        cfg.jito.bundle_enabled = false;
        cfg.jito.dbi_url = None;
        cfg.jito.dbi_auth_uuid = None;
        cfg.jito.tip_accounts.clear();
        cfg.jito.tip_accounts_refresh_secs = 0;
        cfg.origins.insert("app_mode", ConfigOrigin::Env);
        cfg.origins.insert("enable_live_submit", ConfigOrigin::Env);
        cfg.origins.insert("signer_backend", ConfigOrigin::Env);
        cfg.origins
            .insert("jito.block_engine_url", ConfigOrigin::Env);
        cfg.origins
            .insert("jito.block_engine_fallback_urls", ConfigOrigin::Env);
        return Ok(());
    }

    if let Ok(v) = std::env::var("SIGNER_BACKEND") {
        cfg.signer_backend = match v.as_str() {
            "disabled" => SignerBackend::Disabled,
            "file" => SignerBackend::FileKeypair,
            "env" => SignerBackend::EnvKeypair,
            other => {
                return Err(ConfigError::InvalidValue {
                    field: "SIGNER_BACKEND",
                    reason: format!("unknown backend {other}"),
                }
                .into())
            }
        };
        cfg.origins.insert("signer_backend", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("SIGNER_KEYPAIR_ENV") {
        if !v.trim().is_empty() {
            cfg.signer_keypair_env = Some(v.trim().to_string());
            cfg.origins.insert("signer_keypair_env", ConfigOrigin::Env);
        }
    }
    if let Some(pks) = env_pubkeys_csv("SIGNER_ALLOWED_PROGRAMS", "SIGNER_ALLOWED_PROGRAMS")? {
        cfg.signer_allowed_programs = pks;
        cfg.origins
            .insert("signer_allowed_programs", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64(
        "SIGNER_MAX_TX_VALUE_LAMPORTS",
        "SIGNER_MAX_TX_VALUE_LAMPORTS",
    )? {
        cfg.signer_max_tx_value_lamports = v;
        cfg.origins
            .insert("signer_max_tx_value_lamports", ConfigOrigin::Env);
    }
    if let Some(enabled) = env_bool("ENABLE_LIVE_SUBMIT", "ENABLE_LIVE_SUBMIT")? {
        cfg.enable_live_submit = enabled;
        cfg.origins.insert("enable_live_submit", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("KEYPAIR_PATH") {
        if !v.trim().is_empty() {
            cfg.keypair_path = Some(v.trim().to_string());
            cfg.origins.insert("keypair_path", ConfigOrigin::Env);
        }
    }
    if let Ok(v) = std::env::var("WALLET_PUBKEY") {
        if !v.trim().is_empty() {
            cfg.wallet_pubkey =
                Some(
                    Pubkey::from_str(v.trim()).map_err(|err| ConfigError::InvalidValue {
                        field: "WALLET_PUBKEY",
                        reason: format!("invalid public key: {err}"),
                    })?,
                );
            cfg.origins.insert("wallet_pubkey", ConfigOrigin::Env);
        }
    }
    if let Ok(v) = std::env::var("JITO_BLOCK_ENGINE_URL") {
        if !v.is_empty() {
            cfg.jito.block_engine_url = v;
            cfg.origins
                .insert("jito.block_engine_url", ConfigOrigin::Env);
        }
    }
    if let Some(urls) = env_string_list_csv("JITO_BLOCK_ENGINE_FALLBACK_URLS") {
        cfg.jito.block_engine_fallback_urls = urls;
        cfg.origins
            .insert("jito.block_engine_fallback_urls", ConfigOrigin::Env);
    }
    if let Some(enabled) = env_bool("JITO_BUNDLE_ENABLED", "JITO_BUNDLE_ENABLED")? {
        cfg.jito.bundle_enabled = enabled;
        cfg.origins.insert("jito.bundle_enabled", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("JITO_DBI_URL") {
        if !v.is_empty() {
            cfg.jito.dbi_url = Some(v);
            cfg.origins.insert("jito.dbi_url", ConfigOrigin::Env);
        }
    }
    if let Ok(v) = std::env::var("JITO_DBI_UUID") {
        if !v.is_empty() {
            cfg.jito.dbi_auth_uuid = Some(crate::SecretString::new(v));
            cfg.origins.insert("jito.dbi_auth_uuid", ConfigOrigin::Env);
        }
    }
    if let Some(pks) = env_pubkeys_csv("JITO_TIP_ACCOUNTS", "JITO_TIP_ACCOUNTS")? {
        cfg.jito.tip_accounts = pks;
        cfg.origins.insert("jito.tip_accounts", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64(
        "JITO_TIP_ACCOUNTS_REFRESH_SECS",
        "JITO_TIP_ACCOUNTS_REFRESH_SECS",
    )? {
        cfg.jito.tip_accounts_refresh_secs = v;
        cfg.origins
            .insert("jito.tip_accounts_refresh_secs", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("JITO_DONT_FRONT_ACCOUNT") {
        if !v.trim().is_empty() {
            cfg.jito.dont_front_account =
                Some(
                    Pubkey::from_str(v.trim()).map_err(|err| ConfigError::InvalidValue {
                        field: "JITO_DONT_FRONT_ACCOUNT",
                        reason: format!("invalid public key: {err}"),
                    })?,
                );
            cfg.origins
                .insert("jito.dont_front_account", ConfigOrigin::Env);
        }
    }
    Ok(())
}

fn apply_risk_overrides(cfg: &mut Config) -> ArbResult<()> {
    if let Some(v) = parse_cap_u64("MAX_NOTIONAL_LAMPORTS", "MAX_NOTIONAL_LAMPORTS")? {
        cfg.risk.max_notional_lamports = v;
        cfg.origins
            .insert("risk.max_notional_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u64("MAX_DAILY_LOSS_LAMPORTS", "MAX_DAILY_LOSS_LAMPORTS")? {
        cfg.risk.max_daily_loss_lamports = v;
        cfg.origins
            .insert("risk.max_daily_loss_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u64("MAX_HOURLY_LOSS_LAMPORTS", "MAX_HOURLY_LOSS_LAMPORTS")? {
        cfg.risk.max_hourly_loss_lamports = v;
        cfg.origins
            .insert("risk.max_hourly_loss_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u32("MAX_TRADES_PER_MINUTE", "MAX_TRADES_PER_MINUTE")? {
        cfg.risk.max_trades_per_minute = v;
        cfg.origins
            .insert("risk.max_trades_per_minute", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u64("MAX_POOL_EXPOSURE_RAW", "MAX_POOL_EXPOSURE_RAW")? {
        cfg.risk.max_pool_exposure_raw = v;
        cfg.origins
            .insert("risk.max_pool_exposure_raw", ConfigOrigin::Env);
    }
    if let Some(v) = env_i128("MIN_NET_PROFIT_RAW", "MIN_NET_PROFIT_RAW")? {
        cfg.risk.min_net_profit_raw = v;
        cfg.origins
            .insert("risk.min_net_profit_raw", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MIN_NET_PROFIT_LAMPORTS", "MIN_NET_PROFIT_LAMPORTS")? {
        cfg.risk.min_net_profit_lamports = v;
        cfg.origins
            .insert("risk.min_net_profit_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u64("MAX_NOTIONAL_RAW", "MAX_NOTIONAL_RAW")? {
        cfg.risk.max_notional_raw = v;
        cfg.origins
            .insert("risk.max_notional_raw", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_SLIPPAGE_BPS", "MAX_SLIPPAGE_BPS")? {
        cfg.risk.max_slippage_bps = v;
        cfg.origins
            .insert("risk.max_slippage_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u32("MAX_PRICE_IMPACT_BPS", "MAX_PRICE_IMPACT_BPS")? {
        cfg.risk.max_price_impact_bps = v;
        cfg.origins
            .insert("risk.max_price_impact_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_STALENESS_SLOTS", "MAX_STALENESS_SLOTS")? {
        cfg.risk.max_staleness_slots = v;
        cfg.origins
            .insert("risk.max_staleness_slots", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_SLOT_SKEW", "MAX_SLOT_SKEW")? {
        cfg.risk.max_slot_skew = v;
        cfg.origins.insert("risk.max_slot_skew", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("MAX_BIN_ARRAYS_PER_SWAP", "MAX_BIN_ARRAYS_PER_SWAP")? {
        cfg.risk.max_bin_arrays_per_swap = v;
        cfg.origins
            .insert("risk.max_bin_arrays_per_swap", ConfigOrigin::Env);
    }
    if let Some(v) = env_bool("REJECT_ON_BIN_ARRAY_BOUND", "REJECT_ON_BIN_ARRAY_BOUND")? {
        cfg.risk.reject_on_bin_array_bound = v;
        cfg.origins
            .insert("risk.reject_on_bin_array_bound", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("MAX_MESSAGE_SIZE", "MAX_MESSAGE_SIZE")? {
        cfg.risk.max_message_size = v;
        cfg.origins
            .insert("risk.max_message_size", ConfigOrigin::Env);
    }
    if let Some(v) = env_u32("COMPUTE_UNIT_LIMIT", "COMPUTE_UNIT_LIMIT")? {
        cfg.risk.compute_unit_limit = v;
        cfg.origins
            .insert("risk.compute_unit_limit", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("COMPUTE_UNIT_LIMIT_MODE") {
        if !v.trim().is_empty() {
            cfg.risk.compute_unit_limit_mode = match v.trim() {
                "fixed" => ComputeUnitLimitMode::Fixed,
                "measured" => ComputeUnitLimitMode::Measured,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "COMPUTE_UNIT_LIMIT_MODE",
                        reason: format!("expected fixed or measured, got {other}"),
                    }
                    .into())
                }
            };
            cfg.origins
                .insert("risk.compute_unit_limit_mode", ConfigOrigin::Env);
        }
    }
    if let Some(v) = env_u64("CU_SAFETY_MARGIN_BPS", "CU_SAFETY_MARGIN_BPS")? {
        cfg.risk.cu_safety_margin_bps = v;
        cfg.origins
            .insert("risk.cu_safety_margin_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u32("CU_FIXED_OVERHEAD", "CU_FIXED_OVERHEAD")? {
        cfg.risk.cu_fixed_overhead = v;
        cfg.origins
            .insert("risk.cu_fixed_overhead", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_COMPUTE_UNIT_PRICE", "MAX_COMPUTE_UNIT_PRICE")? {
        cfg.risk.max_compute_unit_price = v;
        cfg.origins
            .insert("risk.max_compute_unit_price", ConfigOrigin::Env);
    }
    if let Some(v) = env_u32(
        "LOADED_ACCOUNTS_DATA_SIZE_LIMIT",
        "LOADED_ACCOUNTS_DATA_SIZE_LIMIT",
    )? {
        cfg.risk.loaded_accounts_data_size_limit = v;
        cfg.origins
            .insert("risk.loaded_accounts_data_size_limit", ConfigOrigin::Env);
    }
    if let Some(pks) = env_pubkeys_csv("POOL_ALLOWLIST", "POOL_ALLOWLIST")? {
        cfg.risk.pool_allowlist = pks;
        cfg.origins.insert("risk.pool_allowlist", ConfigOrigin::Env);
    }
    if let Some(pks) = env_pubkeys_csv("MINT_ALLOWLIST", "MINT_ALLOWLIST")? {
        cfg.risk.mint_allowlist = pks;
        cfg.origins.insert("risk.mint_allowlist", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u64("MAX_PRIORITY_FEE_LAMPORTS", "MAX_PRIORITY_FEE_LAMPORTS")? {
        cfg.risk.max_priority_fee_lamports = v;
        cfg.origins
            .insert("risk.max_priority_fee_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = parse_cap_u64("MAX_TIP_LAMPORTS", "MAX_TIP_LAMPORTS")? {
        cfg.risk.max_tip_lamports = v;
        cfg.origins
            .insert("risk.max_tip_lamports", ConfigOrigin::Env);
    }
    Ok(())
}

fn apply_strategy_and_protocol_overrides(cfg: &mut Config) -> ArbResult<()> {
    if let Some(v) = env_u64("ACCOUNT_REFRESH_SECS", "ACCOUNT_REFRESH_SECS")? {
        cfg.strategy.account_refresh_secs = v;
        cfg.origins
            .insert("strategy.account_refresh_secs", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("OPTIMIZER_CANDIDATES", "OPTIMIZER_CANDIDATES")? {
        cfg.strategy.optimizer_candidates = v;
        cfg.origins
            .insert("strategy.optimizer_candidates", ConfigOrigin::Env);
    } else if let Some(v) = env_usize(
        "BORROW_OPTIMIZER_MAX_EVALUATIONS",
        "BORROW_OPTIMIZER_MAX_EVALUATIONS",
    )? {
        cfg.strategy.optimizer_candidates = v;
        cfg.origins
            .insert("strategy.optimizer_candidates", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64(
        "BORROW_LIQUIDITY_UTILIZATION_BPS",
        "BORROW_LIQUIDITY_UTILIZATION_BPS",
    )? {
        cfg.strategy.borrow_liquidity_utilization_bps = v;
        cfg.origins.insert(
            "strategy.borrow_liquidity_utilization_bps",
            ConfigOrigin::Env,
        );
    }
    if let Some(v) = env_u64("BORROW_DEPTH_SAFETY_BPS", "BORROW_DEPTH_SAFETY_BPS")? {
        cfg.strategy.borrow_depth_safety_bps = v;
        cfg.origins
            .insert("strategy.borrow_depth_safety_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MIN_LOAN_AMOUNT", "MIN_LOAN_AMOUNT")? {
        cfg.strategy.min_loan_amount = v;
        cfg.origins
            .insert("strategy.min_loan_amount", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("MAX_DISCOVERY_ROUNDS", "MAX_DISCOVERY_ROUNDS")? {
        cfg.strategy.max_discovery_rounds = v;
        cfg.origins
            .insert("strategy.max_discovery_rounds", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("COST_ASSET_MINT") {
        if !v.trim().is_empty() {
            cfg.strategy.cost_asset_mint =
                Some(
                    Pubkey::from_str(v.trim()).map_err(|err| ConfigError::InvalidValue {
                        field: "COST_ASSET_MINT",
                        reason: format!("invalid public key: {err}"),
                    })?,
                );
            cfg.origins
                .insert("strategy.cost_asset_mint", ConfigOrigin::Env);
        }
    }
    if let Some(v) = env_u64("LANDING_PRIOR_BPS", "LANDING_PRIOR_BPS")? {
        cfg.strategy.landing_prior_bps =
            u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "LANDING_PRIOR_BPS",
                reason: "must fit u16".to_string(),
            })?;
        cfg.origins
            .insert("strategy.landing_prior_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("LANDING_EWMA_ALPHA_BPS", "LANDING_EWMA_ALPHA_BPS")? {
        cfg.strategy.landing_ewma_alpha_bps =
            u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "LANDING_EWMA_ALPHA_BPS",
                reason: "must fit u16".to_string(),
            })?;
        cfg.origins
            .insert("strategy.landing_ewma_alpha_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u32("LANDING_MIN_SAMPLES", "LANDING_MIN_SAMPLES")? {
        cfg.strategy.landing_min_samples = v;
        cfg.origins
            .insert("strategy.landing_min_samples", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("LANDING_FEE_BUCKET_LAMPORTS", "LANDING_FEE_BUCKET_LAMPORTS")? {
        cfg.strategy.landing_fee_bucket_lamports = v;
        cfg.origins
            .insert("strategy.landing_fee_bucket_lamports", ConfigOrigin::Env);
        // Backwards compatibility: setting the legacy width explicitly selects
        // Fixed unless LANDING_BUCKET_SCHEME overrides it right below.
        if !cfg.origins.contains_key("strategy.landing_bucket_scheme") {
            cfg.strategy.landing_bucket_scheme = crate::LandingBucketScheme::Fixed;
        }
    }
    if let Ok(raw) = std::env::var("LANDING_BUCKET_SCHEME") {
        if !raw.trim().is_empty() {
            let scheme = match raw.trim().to_ascii_lowercase().as_str() {
                "fixed" => crate::LandingBucketScheme::Fixed,
                "logarithmic" | "log" => crate::LandingBucketScheme::Logarithmic,
                "hybrid" => crate::LandingBucketScheme::Hybrid,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "LANDING_BUCKET_SCHEME",
                        reason: format!(
                            "unsupported value '{other}'; expected one of: fixed, logarithmic, log, hybrid"
                        ),
                    }
                    .into());
                }
            };
            cfg.strategy.landing_bucket_scheme = scheme;
            cfg.origins
                .insert("strategy.landing_bucket_scheme", ConfigOrigin::Env);
        }
    }
    if let Some(v) = env_u64("PRIORITY_FEE_PERCENTILE_BPS", "PRIORITY_FEE_PERCENTILE_BPS")? {
        cfg.strategy.priority_fee_percentile_bps =
            u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "PRIORITY_FEE_PERCENTILE_BPS",
                reason: "must fit u16".to_string(),
            })?;
        cfg.origins
            .insert("strategy.priority_fee_percentile_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64(
        "V1_PRIORITY_FALLBACK_LAMPORTS",
        "V1_PRIORITY_FALLBACK_LAMPORTS",
    )? {
        cfg.strategy.v1_priority_fallback_lamports = v;
        cfg.origins
            .insert("strategy.v1_priority_fallback_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("V1_PRIORITY_MIN_LAMPORTS", "V1_PRIORITY_MIN_LAMPORTS")? {
        cfg.strategy.v1_priority_min_lamports = v;
        cfg.origins
            .insert("strategy.v1_priority_min_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("V1_PRIORITY_MIN_SAMPLES", "V1_PRIORITY_MIN_SAMPLES")? {
        cfg.strategy.v1_priority_min_samples =
            usize::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "V1_PRIORITY_MIN_SAMPLES",
                reason: "must fit usize".to_string(),
            })?;
        cfg.origins
            .insert("strategy.v1_priority_min_samples", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("V1_PRIORITY_MAX_AGE_SLOTS", "V1_PRIORITY_MAX_AGE_SLOTS")? {
        cfg.strategy.v1_priority_max_age_slots = v;
        cfg.origins
            .insert("strategy.v1_priority_max_age_slots", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("PRIORITY_FEE_REFRESH_MS", "PRIORITY_FEE_REFRESH_MS")? {
        cfg.strategy.priority_fee_refresh_ms = v;
        cfg.origins
            .insert("strategy.priority_fee_refresh_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("RECONCILE_EVERY_N_CYCLES", "RECONCILE_EVERY_N_CYCLES")? {
        cfg.strategy.reconcile_every_n_cycles = v;
        cfg.origins
            .insert("strategy.reconcile_every_n_cycles", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_RECONCILE_SLOT_DELTA", "MAX_RECONCILE_SLOT_DELTA")? {
        cfg.strategy.max_reconcile_slot_delta = v;
        cfg.origins
            .insert("strategy.max_reconcile_slot_delta", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("LOAN_MINT_RAW_PER_LAMPORT") {
        if !v.trim().is_empty() {
            cfg.strategy.loan_mint_raw_per_lamport = Some(parse_ratio(v.trim())?);
            cfg.origins
                .insert("strategy.loan_mint_raw_per_lamport", ConfigOrigin::Env);
        }
    }
    if let Some(v) = env_u64("MAX_PRICE_AGE_MS", "MAX_PRICE_AGE_MS")? {
        cfg.strategy.max_price_age_ms = v;
        cfg.origins
            .insert("strategy.max_price_age_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_PRICE_CONFIDENCE_BPS", "MAX_PRICE_CONFIDENCE_BPS")? {
        cfg.strategy.max_price_confidence_bps = v;
        cfg.origins
            .insert("strategy.max_price_confidence_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("JITO_TIP_PROFIT_BPS", "JITO_TIP_PROFIT_BPS")? {
        cfg.strategy.jito_tip_profit_bps =
            Some(u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "JITO_TIP_PROFIT_BPS",
                reason: "must fit u16".to_string(),
            })?);
        cfg.origins
            .insert("strategy.jito_tip_profit_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64(
        "JITO_TIP_TARGET_PERCENTILE_BPS",
        "JITO_TIP_TARGET_PERCENTILE_BPS",
    )? {
        cfg.strategy.jito_target_percentile_bps =
            u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "JITO_TIP_TARGET_PERCENTILE_BPS",
                reason: "must fit u16".to_string(),
            })?;
        cfg.origins
            .insert("strategy.jito_target_percentile_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("JITO_MAX_TIP_SHARE_BPS", "JITO_MAX_TIP_SHARE_BPS")? {
        cfg.strategy.jito_max_tip_share_bps =
            u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "JITO_MAX_TIP_SHARE_BPS",
                reason: "must fit u16".to_string(),
            })?;
        cfg.origins
            .insert("strategy.jito_max_tip_share_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("JITO_TIP_EMA_WEIGHT_BPS", "JITO_TIP_EMA_WEIGHT_BPS")? {
        cfg.strategy.jito_tip_ema_weight_bps =
            u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "JITO_TIP_EMA_WEIGHT_BPS",
                reason: "must fit u16".to_string(),
            })?;
        cfg.origins
            .insert("strategy.jito_tip_ema_weight_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("EVAL_PARALLELISM", "EVAL_PARALLELISM")? {
        cfg.strategy.eval_parallelism = v;
        cfg.origins
            .insert("strategy.eval_parallelism", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("METRICS_BIND") {
        if !v.is_empty() {
            cfg.strategy.metrics_bind = Some(v);
            cfg.origins
                .insert("strategy.metrics_bind", ConfigOrigin::Env);
        }
    }
    if let Ok(v) = std::env::var("DISCOVERY_MODE") {
        if !v.trim().is_empty() {
            cfg.discovery.mode = match v.trim() {
                "static" => DiscoveryMode::Static,
                "auto" => DiscoveryMode::Auto,
                other => {
                    return Err(ConfigError::InvalidValue {
                        field: "DISCOVERY_MODE",
                        reason: format!("expected static or auto, got {other}"),
                    }
                    .into())
                }
            };
            cfg.origins.insert("discovery.mode", ConfigOrigin::Env);
        }
    }
    if let Ok(v) = std::env::var("DISCOVERY_INVENTORY_FILE") {
        if !v.trim().is_empty() {
            cfg.discovery.inventory_file = Some(v.trim().to_string());
            cfg.origins
                .insert("discovery.inventory_file", ConfigOrigin::Env);
        }
    }
    if let Some(v) = env_usize("DISCOVERY_MAX_POOLS_PER_DEX", "DISCOVERY_MAX_POOLS_PER_DEX")? {
        cfg.discovery.max_pools_per_dex = v;
        cfg.origins
            .insert("discovery.max_pools_per_dex", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("DISCOVERY_MAX_PAGES", "DISCOVERY_MAX_PAGES")? {
        cfg.discovery.max_pages = u32::try_from(v).unwrap_or(u32::MAX);
        cfg.origins.insert("discovery.max_pages", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("LOOPS_FILE") {
        if !v.trim().is_empty() {
            let raw = std::fs::read_to_string(v.trim())?;
            let loops: Vec<ArbLoopSpec> = serde_json::from_str(&raw)?;
            cfg.strategy.loops = loops;
            cfg.origins.insert("strategy.loops", ConfigOrigin::Env);
        }
    }
    if let Ok(v) = std::env::var("LOOPS_JSON") {
        if !v.trim().is_empty() {
            let loops: Vec<ArbLoopSpec> = serde_json::from_str(v.trim())?;
            cfg.strategy.loops = loops;
            cfg.origins.insert("strategy.loops", ConfigOrigin::Env);
        }
    }

    // Protocol program IDs and parameters (D12, D13, D15, D16)
    apply_pubkey_override(
        "DLMM_PROGRAM_ID",
        &mut cfg.meteora.program_id,
        "meteora.program_id",
        &mut cfg.origins,
    )?;
    apply_pubkey_override(
        "KLEND_PROGRAM_ID",
        &mut cfg.kamino.program_id,
        "kamino.program_id",
        &mut cfg.origins,
    )?;
    apply_pubkey_override(
        "KAMINO_RESERVE",
        &mut cfg.kamino.reserve,
        "kamino.reserve",
        &mut cfg.origins,
    )?;
    if let Some(v) = env_u64("MIN_FLASH_LOAN_FEE_SF", "MIN_FLASH_LOAN_FEE_SF")? {
        const SF_ONE: u64 = 1u64 << 60;
        if v > SF_ONE {
            return Err(ConfigError::InvalidValue {
                field: "MIN_FLASH_LOAN_FEE_SF",
                reason: format!("must be <= 2^60 (1.0); got {v}"),
            }
            .into());
        }
        cfg.kamino.minimum_flash_loan_fee_sf = v;
        cfg.origins
            .insert("kamino.minimum_flash_loan_fee_sf", ConfigOrigin::Env);
    }
    apply_pubkey_override(
        "DAMM_PROGRAM_ID",
        &mut cfg.damm.program_id,
        "damm.program_id",
        &mut cfg.origins,
    )?;
    apply_pubkey_override(
        "RAYDIUM_CPMM_PROGRAM_ID",
        &mut cfg.raydium.cpmm_program_id,
        "raydium.cpmm_program_id",
        &mut cfg.origins,
    )?;
    apply_pubkey_override(
        "RAYDIUM_CLMM_PROGRAM_ID",
        &mut cfg.raydium.clmm_program_id,
        "raydium.clmm_program_id",
        &mut cfg.origins,
    )?;
    if let Some(v) = env_u64(
        "METEORA_QUOTE_BIN_ARRAYS_TAKE",
        "METEORA_QUOTE_BIN_ARRAYS_TAKE",
    )? {
        cfg.meteora.quote_bin_arrays_take =
            u8::try_from(v).map_err(|_| ConfigError::InvalidValue {
                field: "METEORA_QUOTE_BIN_ARRAYS_TAKE",
                reason: "must fit u8".to_string(),
            })?;
        cfg.origins
            .insert("meteora.quote_bin_arrays_take", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("DAMM_DEPTH_STEP_BPS", "DAMM_DEPTH_STEP_BPS")? {
        cfg.damm.depth_step_bps = u16::try_from(v).map_err(|_| ConfigError::InvalidValue {
            field: "DAMM_DEPTH_STEP_BPS",
            reason: "must fit u16".to_string(),
        })?;
        cfg.origins.insert("damm.depth_step_bps", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize(
        "RAYDIUM_CLMM_TICK_ARRAYS_PER_QUOTE",
        "RAYDIUM_CLMM_TICK_ARRAYS_PER_QUOTE",
    )? {
        cfg.raydium.clmm_tick_arrays_per_quote = v;
        cfg.origins
            .insert("raydium.clmm_tick_arrays_per_quote", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("RAYDIUM_CLMM_MAX_WALK_STEPS", "RAYDIUM_CLMM_MAX_WALK_STEPS")? {
        cfg.raydium.clmm_max_walk_steps = v;
        cfg.origins
            .insert("raydium.clmm_max_walk_steps", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize(
        "RAYDIUM_CLMM_EXTENSION_NAV_CAP",
        "RAYDIUM_CLMM_EXTENSION_NAV_CAP",
    )? {
        cfg.raydium.clmm_extension_nav_cap = v;
        cfg.origins
            .insert("raydium.clmm_extension_nav_cap", ConfigOrigin::Env);
    }
    Ok(())
}

fn apply_runtime_overrides(cfg: &mut Config) -> ArbResult<()> {
    if let Some(v) = env_usize("PIPELINE_CAPACITY", "PIPELINE_CAPACITY")? {
        cfg.runtime.pipeline_capacity = v;
        cfg.origins
            .insert("runtime.pipeline_capacity", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("POLL_MS", "POLL_MS")? {
        cfg.runtime.poll_ms = v;
        cfg.origins.insert("runtime.poll_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("MAX_FEED_EVENTS_PER_TICK", "MAX_FEED_EVENTS_PER_TICK")? {
        cfg.runtime.max_feed_events_per_tick = v;
        cfg.origins
            .insert("runtime.max_feed_events_per_tick", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("LANDING_POLL_INTERVAL_MS", "LANDING_POLL_INTERVAL_MS")? {
        cfg.runtime.landing_poll_interval_ms = v;
        cfg.origins
            .insert("runtime.landing_poll_interval_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize("MAX_LANDING_POLLS_PER_TICK", "MAX_LANDING_POLLS_PER_TICK")? {
        cfg.runtime.max_landing_polls_per_tick = v;
        cfg.origins
            .insert("runtime.max_landing_polls_per_tick", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("STARTUP_PROBE_TIMEOUT_MS", "STARTUP_PROBE_TIMEOUT_MS")? {
        cfg.runtime.startup_probe_timeout_ms = v;
        cfg.origins
            .insert("runtime.startup_probe_timeout_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("RPC_REQUEST_TIMEOUT_MS", "RPC_REQUEST_TIMEOUT_MS")? {
        cfg.runtime.rpc_request_timeout_ms = v;
        cfg.origins
            .insert("runtime.rpc_request_timeout_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_u32(
        "RPC_MAX_FAILURES_BEFORE_COOLDOWN",
        "RPC_MAX_FAILURES_BEFORE_COOLDOWN",
    )? {
        cfg.runtime.rpc_max_failures_before_cooldown = v;
        cfg.origins.insert(
            "runtime.rpc_max_failures_before_cooldown",
            ConfigOrigin::Env,
        );
    }
    if let Some(v) = env_u64("RPC_COOLDOWN_MS", "RPC_COOLDOWN_MS")? {
        cfg.runtime.rpc_cooldown_ms = v;
        cfg.origins
            .insert("runtime.rpc_cooldown_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("METRICS_READ_TIMEOUT_MS", "METRICS_READ_TIMEOUT_MS")? {
        cfg.runtime.metrics_read_timeout_ms = v;
        cfg.origins
            .insert("runtime.metrics_read_timeout_ms", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("METRICS_WRITE_TIMEOUT_MS", "METRICS_WRITE_TIMEOUT_MS")? {
        cfg.runtime.metrics_write_timeout_ms = v;
        cfg.origins
            .insert("runtime.metrics_write_timeout_ms", ConfigOrigin::Env);
    }
    if let Some(raw) = std::env::var("WS_COMMITMENT")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let parsed = match raw.trim().to_ascii_lowercase().as_str() {
            "confirmed" => crate::WsCommitment::Confirmed,
            "processed" => crate::WsCommitment::Processed,
            other => {
                return Err(arb_errors::ArbError::Config(ConfigError::InvalidValue {
                    field: "WS_COMMITMENT",
                    reason: format!("unsupported value '{other}'; expected confirmed or processed"),
                }));
            }
        };
        cfg.runtime.ws_commitment = parsed;
        cfg.origins
            .insert("runtime.ws_commitment", ConfigOrigin::Env);
    }
    if let Some(v) = env_bool("BOT_SLOT_SKEW_RECOVERY", "BOT_SLOT_SKEW_RECOVERY")? {
        cfg.runtime.slot_skew_recovery_enabled = v;
        cfg.origins
            .insert("runtime.slot_skew_recovery_enabled", ConfigOrigin::Env);
    }
    if let Some(v) = env_usize(
        "BOT_SLOT_SKEW_MICRO_BATCH_MAX",
        "BOT_SLOT_SKEW_MICRO_BATCH_MAX",
    )? {
        if !(1..=64).contains(&v) {
            return Err(arb_errors::ArbError::Config(ConfigError::InvalidValue {
                field: "BOT_SLOT_SKEW_MICRO_BATCH_MAX",
                reason: format!("value {v} out of range; expected 1..=64"),
            }));
        }
        cfg.runtime.slot_skew_micro_batch_max = v;
        cfg.origins
            .insert("runtime.slot_skew_micro_batch_max", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MIN_BUNDLE_TIP_LAMPORTS", "MIN_BUNDLE_TIP_LAMPORTS")? {
        cfg.runtime.min_bundle_tip_lamports = v;
        cfg.origins
            .insert("runtime.min_bundle_tip_lamports", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MIN_BLOCKHASH_MARGIN", "MIN_BLOCKHASH_MARGIN")? {
        cfg.runtime.min_blockhash_margin = v;
        cfg.origins
            .insert("runtime.min_blockhash_margin", ConfigOrigin::Env);
    }
    if let Some(enabled) = env_bool("SKIP_PREFLIGHT_ON_SEND", "SKIP_PREFLIGHT_ON_SEND")? {
        cfg.runtime.skip_preflight_on_send = enabled;
        cfg.origins
            .insert("runtime.skip_preflight_on_send", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("LAMPORTS_PER_SIGNATURE", "LAMPORTS_PER_SIGNATURE")? {
        cfg.runtime.lamports_per_signature = v;
        cfg.origins
            .insert("runtime.lamports_per_signature", ConfigOrigin::Env);
    }
    if let Some(v) = env_u64("MAX_LAMPORTS_PER_SIGNATURE", "MAX_LAMPORTS_PER_SIGNATURE")? {
        cfg.runtime.max_lamports_per_signature = v;
        cfg.origins
            .insert("runtime.max_lamports_per_signature", ConfigOrigin::Env);
    }
    if let Ok(v) = std::env::var("KILL_SWITCH_FILE") {
        if !v.trim().is_empty() {
            cfg.runtime.kill_switch_file = Some(v.trim().to_string());
            cfg.origins
                .insert("runtime.kill_switch_file", ConfigOrigin::Env);
        }
    }
    if let Some(v) = env_u64(
        "KILL_SWITCH_AUTO_RESET_AFTER_SECS",
        "KILL_SWITCH_AUTO_RESET_AFTER_SECS",
    )? {
        cfg.runtime.kill_switch_auto_reset_after_secs = v;
        cfg.origins.insert(
            "runtime.kill_switch_auto_reset_after_secs",
            ConfigOrigin::Env,
        );
    }
    if let Some(v) = env_u64("MAX_DATA_LOSS_SECS", "MAX_DATA_LOSS_SECS")? {
        cfg.runtime.max_data_loss_secs = v;
        cfg.origins
            .insert("runtime.max_data_loss_secs", ConfigOrigin::Env);
    }
    Ok(())
}

fn apply_pubkey_override(
    env_name: &'static str,
    target: &mut Pubkey,
    origin_key: &'static str,
    origins: &mut BTreeMap<&'static str, ConfigOrigin>,
) -> ArbResult<()> {
    if let Ok(v) = std::env::var(env_name) {
        if !v.trim().is_empty() {
            *target = Pubkey::from_str(v.trim()).map_err(|err| ConfigError::InvalidValue {
                field: env_name,
                reason: format!("invalid public key: {err}"),
            })?;
            origins.insert(origin_key, ConfigOrigin::Env);
        }
    }
    Ok(())
}
