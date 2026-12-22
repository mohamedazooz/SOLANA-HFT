use crate::{
    AppMode, Cluster, Config, ConfigError, SignerBackend, CANARY_MAX_DAILY_LOSS_LAMPORTS,
    CANARY_MAX_HOURLY_LOSS_LAMPORTS, CANARY_MAX_NOTIONAL_LAMPORTS, CANARY_MAX_NOTIONAL_RAW,
    CANARY_MAX_TRADES_PER_MINUTE, MAX_BIN_ARRAYS_PER_SWAP_CEILING,
};
use arb_errors::ArbResult;
use solana_pubkey::Pubkey;

/// Environment variable that must be set to exactly `1` to authorize live
/// submission. This is the explicit human opt-in: without it, a live-capable
/// configuration (production/canary mode + enabled signer +
/// `ENABLE_LIVE_SUBMIT=true`) is rejected at validation time and no live
/// submission path is ever constructed. No other variable, default, or legacy
/// flag can substitute for it.
pub const LIVE_AUTHORIZATION_ENV: &str = "I_UNDERSTAND_LIVE_TRADING";

/// Reads the explicit live-trading acknowledgment from the process environment.
pub fn live_authorization_from_env() -> bool {
    std::env::var(LIVE_AUTHORIZATION_ENV)
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

pub(crate) fn validate_config(cfg: &Config) -> ArbResult<()> {
    validate_config_with_live_authorization(cfg, live_authorization_from_env())
}

pub(crate) fn validate_config_with_live_authorization(
    cfg: &Config,
    live_authorized: bool,
) -> ArbResult<()> {
    if cfg.cluster == Cluster::Testnet
        && (cfg.app_mode != AppMode::ReadOnly
            || cfg.enable_live_submit
            || cfg.signer_backend != SignerBackend::Disabled
            || cfg.jito.bundle_enabled)
    {
        return Err(ConfigError::InvalidValue {
            field: "SOLANA_CLUSTER=testnet",
            reason: "Testnet is restricted to read-only RPC/Jito diagnostics; require APP_MODE=read-only, ENABLE_LIVE_SUBMIT=false, SIGNER_BACKEND=disabled, and JITO_BUNDLE_ENABLED=false".to_string(),
        }
        .into());
    }
    validate_live_execution_gate(cfg, live_authorized)?;
    validate_canary_exposure_limits(cfg)?;
    for (field, url) in cfg
        .rpc_http_url
        .iter()
        .map(|url| ("RPC_HTTP_URL", url))
        .chain(
            cfg.rpc_http_fallback_urls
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
    for (field, url) in cfg.ws_url.iter().map(|url| ("WS_URL", url)).chain(
        cfg.ws_fallback_urls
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
    if let Some(grpc) = &cfg.runtime.grpc_endpoint {
        if !(grpc.starts_with("https://") || grpc.starts_with("http://")) {
            return Err(ConfigError::InvalidValue {
                field: "GRPC_ENDPOINT",
                reason: "must use http:// or https://".to_string(),
            }
            .into());
        }
    }
    // Profit thresholds are raw units of the borrowed mint and ultimately
    // become the closing swap's u64 min_amount_out. Reject invalid values
    // before any strategy evaluation or transaction composition.
    if cfg.risk.min_net_profit_raw < 0 {
        return Err(ConfigError::InvalidValue {
            field: "risk.min_net_profit_raw",
            reason: "must be >= 0; a negative threshold can admit loss-making routes".to_string(),
        }
        .into());
    }
    if cfg.risk.min_net_profit_raw > i128::from(u64::MAX) {
        return Err(ConfigError::InvalidValue {
            field: "risk.min_net_profit_raw",
            reason: "must fit u64 because the on-chain closing min_amount_out is u64".to_string(),
        }
        .into());
    }
    if cfg.cluster == Cluster::MainnetBeta
        && cfg.enable_live_submit
        && cfg.risk.min_net_profit_raw == 0
        && cfg.risk.min_net_profit_lamports == 0
    {
        return Err(ConfigError::InvalidValue {
            field: "risk.min_net_profit_raw / risk.min_net_profit_lamports",
            reason: "configure a positive raw loan-mint floor or a positive WSOL-equivalent MIN_NET_PROFIT_LAMPORTS floor before enabling live submission".to_string(),
        }
        .into());
    }
    // Section 10: eliminate dual `0 = unlimited` ambiguity on caps.
    if cfg.risk.max_notional_raw == 0 {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_notional_raw",
            reason: "must be > 0 or UNLIMITED (0 is ambiguous and forbidden)".to_string(),
        }
        .into());
    }
    if cfg.risk.max_notional_lamports == 0 {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_notional_lamports",
            reason: "must be > 0 or UNLIMITED (0 is ambiguous and forbidden)".to_string(),
        }
        .into());
    }

    if cfg.risk.max_message_size == 0 || cfg.risk.max_message_size > 4_096 {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_message_size",
            reason: "v1 envelope limit is 4096 bytes".to_string(),
        }
        .into());
    }
    if cfg.risk.max_slippage_bps >= 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_slippage_bps",
            reason: "must be in 0..10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.risk.max_price_impact_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_price_impact_bps",
            reason: "must be <= 10_000 bps (100%)".to_string(),
        }
        .into());
    }
    if cfg.kamino.minimum_flash_loan_fee_sf > (1u64 << 60) {
        return Err(ConfigError::InvalidValue {
            field: "kamino.minimum_flash_loan_fee_sf",
            reason: "must be <= 2^60 (1.0)".to_string(),
        }
        .into());
    }
    if !(1..=10_000).contains(&cfg.strategy.borrow_liquidity_utilization_bps) {
        return Err(ConfigError::InvalidValue {
            field: "strategy.borrow_liquidity_utilization_bps",
            reason: "must be in 1..=10_000 bps".to_string(),
        }
        .into());
    }
    if !(1..=10_000).contains(&cfg.strategy.borrow_depth_safety_bps) {
        return Err(ConfigError::InvalidValue {
            field: "strategy.borrow_depth_safety_bps",
            reason: "must be in 1..=10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.strategy.min_loan_amount < 2 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.min_loan_amount",
            reason: "must be >= 2 for kLend minimum origination fee".to_string(),
        }
        .into());
    }
    if cfg.strategy.max_discovery_rounds == 0 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.max_discovery_rounds",
            reason: "must be >= 1".to_string(),
        }
        .into());
    }
    if cfg.strategy.eval_parallelism == 0 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.eval_parallelism",
            reason: "must be >= 1".to_string(),
        }
        .into());
    }
    if cfg.risk.loaded_accounts_data_size_limit == 0 {
        return Err(ConfigError::InvalidValue {
            field: "risk.loaded_accounts_data_size_limit",
            reason: "must be > 0: v1 budgets zero when unset".to_string(),
        }
        .into());
    }
    if cfg.jito.bundle_enabled && cfg.jito.tip_accounts.is_empty() {
        return Err(ConfigError::InvalidValue {
            field: "jito.tip_accounts",
            reason: "bundle dispatch requires at least one tip account".to_string(),
        }
        .into());
    }
    if !cfg.jito.block_engine_url.starts_with("https://") {
        return Err(ConfigError::InvalidValue {
            field: "jito.block_engine_url",
            reason: "must be an https URL".to_string(),
        }
        .into());
    }
    for url in &cfg.jito.block_engine_fallback_urls {
        if !url.starts_with("https://") {
            return Err(ConfigError::InvalidValue {
                field: "jito.block_engine_fallback_urls",
                reason: "every fallback block engine URL must be https".to_string(),
            }
            .into());
        }
    }
    match (&cfg.jito.dbi_url, &cfg.jito.dbi_auth_uuid) {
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
    if cfg.risk.compute_unit_limit == 0 || cfg.risk.compute_unit_limit > 1_400_000 {
        return Err(ConfigError::InvalidValue {
            field: "risk.compute_unit_limit",
            reason: "must be in 1..=1_400_000".to_string(),
        }
        .into());
    }
    if cfg.risk.max_bin_arrays_per_swap == 0
        || cfg.risk.max_bin_arrays_per_swap > MAX_BIN_ARRAYS_PER_SWAP_CEILING
    {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_bin_arrays_per_swap",
            reason: "must be in 1..=32".to_string(),
        }
        .into());
    }
    if cfg.meteora.quote_bin_arrays_take == 0
        || usize::from(cfg.meteora.quote_bin_arrays_take) > cfg.risk.max_bin_arrays_per_swap
    {
        return Err(ConfigError::InvalidValue {
            field: "meteora.quote_bin_arrays_take",
            reason: "must be in 1..=risk.max_bin_arrays_per_swap".to_string(),
        }
        .into());
    }
    if cfg.damm.depth_step_bps == 0 {
        return Err(ConfigError::InvalidValue {
            field: "damm.depth_step_bps",
            reason: "must be >= 1".to_string(),
        }
        .into());
    }
    if cfg.raydium.clmm_tick_arrays_per_quote == 0
        || cfg.raydium.clmm_max_walk_steps == 0
        || cfg.raydium.clmm_extension_nav_cap == 0
    {
        return Err(ConfigError::InvalidValue {
            field: "raydium",
            reason: "clmm bounds must be >= 1".to_string(),
        }
        .into());
    }
    if let Some(bps) = cfg.strategy.jito_tip_profit_bps {
        if bps > 10_000 {
            return Err(ConfigError::InvalidValue {
                field: "strategy.jito_tip_profit_bps",
                reason: "must be in 0..=10_000 bps of gross profit".to_string(),
            }
            .into());
        }
    }
    if cfg.strategy.priority_fee_percentile_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.priority_fee_percentile_bps",
            reason: "must be in 0..=10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.strategy.jito_target_percentile_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.jito_target_percentile_bps",
            reason: "must be in 0..=10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.strategy.jito_max_tip_share_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.jito_max_tip_share_bps",
            reason: "must be in 0..=10_000 bps of gross profit".to_string(),
        }
        .into());
    }
    if cfg.strategy.jito_tip_ema_weight_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.jito_tip_ema_weight_bps",
            reason: "must be in 0..=10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.strategy.v1_priority_min_samples == 0 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.v1_priority_min_samples",
            reason: "must be >= 1".to_string(),
        }
        .into());
    }
    if cfg.risk.max_priority_fee_lamports > 0
        && cfg.strategy.v1_priority_min_lamports > cfg.risk.max_priority_fee_lamports
    {
        return Err(ConfigError::InvalidValue {
            field: "strategy.v1_priority_min_lamports",
            reason: "must not exceed risk.max_priority_fee_lamports when a cap is set".to_string(),
        }
        .into());
    }
    if cfg.strategy.priority_fee_refresh_ms == 0 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.priority_fee_refresh_ms",
            reason: "must be > 0".to_string(),
        }
        .into());
    }
    if cfg.strategy.landing_ewma_alpha_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.landing_ewma_alpha_bps",
            reason: "must be in 0..=10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.strategy.landing_min_samples == 0 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.landing_min_samples",
            reason: "must be >= 1".to_string(),
        }
        .into());
    }
    if cfg.strategy.landing_prior_bps > 10_000 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.landing_prior_bps",
            reason: "must be in 0..=10_000 bps".to_string(),
        }
        .into());
    }
    if cfg.strategy.landing_fee_bucket_lamports == 0 {
        return Err(ConfigError::InvalidValue {
            field: "strategy.landing_fee_bucket_lamports",
            reason: "must be >= 1".to_string(),
        }
        .into());
    }
    if let Some(bind) = &cfg.strategy.metrics_bind {
        if bind.is_empty() || !bind.contains(':') {
            return Err(ConfigError::InvalidValue {
                field: "strategy.metrics_bind",
                reason: "must be host:port".to_string(),
            }
            .into());
        }
    }
    if matches!(cfg.signer_backend, SignerBackend::FileKeypair) && cfg.keypair_path.is_none() {
        return Err(ConfigError::InvalidValue {
            field: "signer_backend",
            reason: "file backend requires keypair_path".to_string(),
        }
        .into());
    }
    if matches!(cfg.signer_backend, SignerBackend::EnvKeypair)
        && cfg
            .signer_keypair_env
            .as_deref()
            .unwrap_or("SIGNER_KEYPAIR_JSON")
            .trim()
            .is_empty()
    {
        return Err(ConfigError::InvalidValue {
            field: "signer_keypair_env",
            reason: "env backend requires a non-empty variable name".to_string(),
        }
        .into());
    }
    if cfg.runtime.min_blockhash_margin == 0
        || cfg.runtime.pipeline_capacity == 0
        || cfg.runtime.max_feed_events_per_tick == 0
        || cfg.runtime.max_landing_polls_per_tick == 0
        || cfg.runtime.lamports_per_signature == 0
        || cfg.runtime.lamports_per_signature > cfg.runtime.max_lamports_per_signature
    {
        return Err(ConfigError::InvalidValue {
            field: "runtime",
            reason: "runtime bounds must be positive and lamports_per_signature <= max_lamports_per_signature".to_string(),
        }
        .into());
    }
    if cfg.kamino.reserve != Pubkey::default()
        && !cfg.strategy.loops.is_empty()
        && !cfg
            .strategy
            .loops
            .iter()
            .any(|l| l.flash_reserve == cfg.kamino.reserve)
    {
        return Err(ConfigError::InvalidValue {
            field: "kamino.reserve",
            reason: "configured reserve is not used by any strategy.loops entry".to_string(),
        }
        .into());
    }
    Ok(())
}

/// P0 canary safety: a canary-mode configuration is rejected when any exposure
/// cap exceeds the canary ceilings (`CANARY_MAX_*`). The env/profile loaders
/// clamp these values, so this rejection only fires for configuration paths
/// that bypass them (a hand-written JSON file, a programmatic constructor),
/// which must fail closed instead of silently widening canary exposure.
fn validate_canary_exposure_limits(cfg: &Config) -> ArbResult<()> {
    if cfg.app_mode != AppMode::Canary {
        return Ok(());
    }
    if cfg.risk.max_notional_raw > CANARY_MAX_NOTIONAL_RAW {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_notional_raw",
            reason: format!(
                "APP_MODE=canary caps notional at {CANARY_MAX_NOTIONAL_RAW} raw loan units, \
                 got {}; lower the cap or load via CONFIG_PROFILE=canary / APP_MODE=canary, \
                 which clamp it",
                cfg.risk.max_notional_raw
            ),
        }
        .into());
    }
    if cfg.risk.max_notional_lamports > CANARY_MAX_NOTIONAL_LAMPORTS {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_notional_lamports",
            reason: format!(
                "APP_MODE=canary caps normalized notional at {CANARY_MAX_NOTIONAL_LAMPORTS} lamports, \
                 got {}; lower the cap or load via CONFIG_PROFILE=canary / APP_MODE=canary, \
                 which clamp it",
                cfg.risk.max_notional_lamports
            ),
        }
        .into());
    }
    if cfg.risk.max_daily_loss_lamports > CANARY_MAX_DAILY_LOSS_LAMPORTS {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_daily_loss_lamports",
            reason: format!(
                "APP_MODE=canary caps daily loss at {CANARY_MAX_DAILY_LOSS_LAMPORTS} lamports, \
                 got {}; lower the cap or load via CONFIG_PROFILE=canary / APP_MODE=canary, \
                 which clamp it",
                cfg.risk.max_daily_loss_lamports
            ),
        }
        .into());
    }
    if cfg.risk.max_hourly_loss_lamports > CANARY_MAX_HOURLY_LOSS_LAMPORTS {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_hourly_loss_lamports",
            reason: format!(
                "APP_MODE=canary caps hourly loss at {CANARY_MAX_HOURLY_LOSS_LAMPORTS} lamports, \
                 got {}; lower the cap or load via CONFIG_PROFILE=canary / APP_MODE=canary, \
                 which clamp it",
                cfg.risk.max_hourly_loss_lamports
            ),
        }
        .into());
    }
    if cfg.risk.max_trades_per_minute > CANARY_MAX_TRADES_PER_MINUTE {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_trades_per_minute",
            reason: format!(
                "APP_MODE=canary caps trade rate at {CANARY_MAX_TRADES_PER_MINUTE} per minute, \
                 got {}; lower the cap or load via CONFIG_PROFILE=canary / APP_MODE=canary, \
                 which clamp it",
                cfg.risk.max_trades_per_minute
            ),
        }
        .into());
    }
    Ok(())
}

/// Fail-closed live-submission gate (P0 live-execution safety).
///
/// `enable_live_submit = true` is accepted only when ALL of the following
/// hold; any single miss rejects the whole configuration, so an incomplete or
/// conflicting setup can never fall back into a live-capable process:
/// 1. `APP_MODE` is on the live rung of the mode ladder (production/canary) —
///    shadow and read-only stay simulation-only regardless of this flag.
/// 2. The signer backend is enabled — a `Disabled` signer can never sign.
/// 3. The explicit `I_UNDERSTAND_LIVE_TRADING=1` acknowledgment is present.
///
/// With `enable_live_submit = false` this gate is inert: network choice,
/// production mode, a present signer, or a private key alone never enable
/// live execution (`ExecutionPolicy` enforces the same conjunction at the
/// executor boundary).
fn validate_live_execution_gate(cfg: &Config, live_authorized: bool) -> ArbResult<()> {
    if !cfg.enable_live_submit {
        return Ok(());
    }
    if !cfg.app_mode.allows_live_submission() {
        return Err(ConfigError::InvalidValue {
            field: "ENABLE_LIVE_SUBMIT",
            reason: format!(
                "live submission requires APP_MODE=production (or canary); \
                 {:?} stays simulation-only",
                cfg.app_mode
            ),
        }
        .into());
    }
    if matches!(cfg.signer_backend, SignerBackend::Disabled) {
        return Err(ConfigError::InvalidValue {
            field: "ENABLE_LIVE_SUBMIT",
            reason: "live submission requires an enabled signer backend \
                     (SIGNER_BACKEND=env or file)"
                .to_string(),
        }
        .into());
    }
    if !live_authorized {
        return Err(ConfigError::InvalidValue {
            field: "ENABLE_LIVE_SUBMIT",
            reason: format!(
                "live submission requires the explicit human opt-in \
                 {LIVE_AUTHORIZATION_ENV}=1"
            ),
        }
        .into());
    }
    Ok(())
}
