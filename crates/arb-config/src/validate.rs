use crate::{mode_name, AppMode, Cluster, Config, ConfigError, SignerBackend, UNLIMITED_CAP};
use arb_errors::ArbResult;
use solana_pubkey::Pubkey;

pub(crate) fn validate_config(cfg: &Config) -> ArbResult<()> {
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
    if cfg.enable_live_submit && !cfg.app_mode.allows_live_submission() {
        return Err(ConfigError::LiveSubmitForbidden(mode_name(cfg.app_mode)).into());
    }

    // Section 10: eliminate dual `0 = unlimited` ambiguity on caps.
    if cfg.risk.max_notional_raw == 0 {
        return Err(ConfigError::InvalidValue {
            field: "risk.max_notional_raw",
            reason: "must be > 0 or UNLIMITED (0 is ambiguous and forbidden)".to_string(),
        }
        .into());
    }

    if cfg.app_mode.allows_live_submission() {
        if cfg.signer_backend == SignerBackend::Disabled || cfg.rpc_http_url.is_none() {
            return Err(ConfigError::LiveModeIncomplete.into());
        }
        if cfg.cluster == Cluster::MainnetBeta
            && cfg.app_mode == AppMode::Production
            && cfg.signer_backend == SignerBackend::FileKeypair
            && !cfg.allow_file_keypair_mainnet
        {
            return Err(ConfigError::InvalidValue {
                field: "signer_backend",
                reason: "disk file keypair is forbidden in mainnet-beta production (use SIGNER_BACKEND=env or set ALLOW_FILE_KEYPAIR_MAINNET=true)".to_string(),
            }
            .into());
        }
        // F1, F2, F4, F5: require explicit positive limits on ALL live clusters.
        if cfg.risk.max_notional_raw == 0
            || cfg.risk.max_priority_fee_lamports == 0
            || cfg.risk.max_daily_loss_lamports == 0
            || cfg.risk.max_trades_per_minute == 0
            || (cfg.jito.bundle_enabled && cfg.risk.max_tip_lamports == 0)
        {
            return Err(ConfigError::MainnetSafetyViolated.into());
        }
        if cfg.cluster == Cluster::MainnetBeta
            && (cfg.risk.max_notional_raw == UNLIMITED_CAP
                || cfg.risk.max_priority_fee_lamports == UNLIMITED_CAP
                || cfg.risk.max_tip_lamports == UNLIMITED_CAP
                || cfg.risk.max_daily_loss_lamports == UNLIMITED_CAP
                || cfg.risk.max_trades_per_minute == u32::MAX
                || cfg.risk.min_net_profit_raw <= 0)
        {
            return Err(ConfigError::MainnetSafetyViolated.into());
        }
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
    if cfg.risk.max_bin_arrays_per_swap == 0 || cfg.risk.max_bin_arrays_per_swap > 32 {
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
