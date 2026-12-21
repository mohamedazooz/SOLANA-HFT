use std::cmp::Ordering;

use arb_kamino_klend::raw_units_per_lamport;

use super::*;

pub(super) fn swap_for_input(
    pair: arb_types::TokenPair,
    input_mint: Pubkey,
) -> Result<SwapForY, Box<dyn Error>> {
    if pair.x == input_mint {
        Ok(SwapForY::X_TO_Y)
    } else if pair.y == input_mint {
        Ok(SwapForY::Y_TO_X)
    } else {
        Err(format!(
            "input mint {input_mint} is not in pool ({}, {})",
            pair.x, pair.y
        )
        .into())
    }
}

#[derive(Debug, Clone)]
pub(super) struct ExternalCostQuote {
    pub costs: ExternalCosts,
    pub costs_complete: bool,
    pub valuation_source: &'static str,
    pub base_fee_configured: bool,
    pub priority_fee_configured: bool,
    pub tip_configured: bool,
    pub conversion_complete: bool,
    pub priority_fee_source: String,
    pub priority_fee_sample_count: usize,
    pub priority_fee_percentile_bps: u16,
    pub jito_tip_source: &'static str,
    pub jito_tip_profit_bps: Option<u16>,
    pub max_tip_lamports: u64,
    pub min_jito_tip_lamports: u64,
    pub valuation_fallback_reason: Option<&'static str>,
}

impl ExternalCostQuote {
    pub fn incomplete_reasons(&self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if !self.base_fee_configured {
            reasons.push("base_fee_uses_code_default_not_explicit_config");
        }
        if !self.priority_fee_configured {
            reasons.push("priority_fee_not_explicitly_configured");
        }
        if !self.tip_configured {
            reasons.push("jito_tip_not_explicitly_configured");
        }
        if !self.conversion_complete {
            reasons.push("lamport_to_loan_mint_valuation_unavailable");
        }
        reasons
    }
}

/// Return the same effective profit floor used by the live engine. The
/// scanner-specific raw floor may tighten, but never weaken, the global floor.
pub(super) fn configured_minimum_profit_raw(
    loan_mint: Pubkey,
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<i128, Box<dyn Error>> {
    let read_raw_floor = |name: &str| -> Result<i128, Box<dyn Error>> {
        match std::env::var(name) {
            Ok(value) => {
                let parsed = value.parse::<i128>().map_err(|error| {
                    format!("{name} must be a non-negative integer raw amount: {error}")
                })?;
                if parsed < 0 || parsed > i128::from(u64::MAX) {
                    return Err(format!("{name} must be within 0..=u64::MAX").into());
                }
                Ok(parsed)
            }
            Err(std::env::VarError::NotPresent) => Ok(0),
            Err(error) => Err(error.into()),
        }
    };
    let read_lamport_floor = || -> Result<u64, Box<dyn Error>> {
        match std::env::var("MIN_NET_PROFIT_LAMPORTS") {
            Ok(value) => value.parse::<u64>().map_err(|error| {
                format!("MIN_NET_PROFIT_LAMPORTS must be a non-negative integer: {error}").into()
            }),
            Err(std::env::VarError::NotPresent) => Ok(0),
            Err(error) => Err(error.into()),
        }
    };

    let raw_floor =
        read_raw_floor("MIN_NET_PROFIT_RAW")?.max(read_raw_floor("SCAN_MIN_NET_PROFIT_RAW")?);
    let lamport_floor = read_lamport_floor()?;
    arb_strategy::effective_min_net_profit_raw(
        raw_floor,
        lamport_floor,
        &loan_mint,
        raw_per_lamport,
    )
    .map_err(Into::into)
}

/// Apply the two notional ceilings to one loan mint. Returns no cap when
/// a finite WSOL-equivalent ceiling cannot be valued conservatively.
fn effective_max_notional_raw(
    raw_cap: u64,
    lamports_cap: u64,
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<u64, Box<dyn Error>> {
    arb_config::cap_notional_raw(raw_cap, lamports_cap, raw_per_lamport).ok_or_else(|| {
        "normalized MAX_NOTIONAL_LAMPORTS requires a fresh, non-zero loan-mint valuation".into()
    })
}

/// Derive the scanner's raw-unit borrow ceiling from both the
/// mint-specific cap and the normalized WSOL-lamport cap. The latter requires
/// the same live route/reserve valuation used to model external costs.
pub(super) fn configured_max_notional_raw(
    raw_per_lamport: Option<(u64, u64)>,
) -> Result<u64, Box<dyn Error>> {
    let read_cap = |name: &str| -> Result<u64, Box<dyn Error>> {
        match std::env::var(name) {
            Ok(value) if value.trim().eq_ignore_ascii_case("unlimited") => {
                Ok(arb_config::UNLIMITED_CAP)
            }
            Ok(value) => value.trim().parse::<u64>().map_err(|error| {
                format!("{name} must be a raw integer or UNLIMITED: {error}").into()
            }),
            Err(std::env::VarError::NotPresent) => Ok(arb_config::UNLIMITED_CAP),
            Err(error) => Err(error.into()),
        }
    };

    let raw_cap = read_cap("MAX_NOTIONAL_RAW")?;
    let lamport_cap = read_cap("MAX_NOTIONAL_LAMPORTS")?;
    effective_max_notional_raw(raw_cap, lamport_cap, raw_per_lamport)
}

type PriorityFeeCacheEntry = (Instant, Result<Vec<u64>, String>);
type PriorityFeeSampleCache = std::sync::Mutex<HashMap<Vec<Pubkey>, PriorityFeeCacheEntry>>;

static PRIORITY_FEE_SAMPLE_CACHE: std::sync::OnceLock<PriorityFeeSampleCache> =
    std::sync::OnceLock::new();

fn cached_priority_fee_samples(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
    refresh_ms: u64,
    max_providers: usize,
    timeout_ms: u64,
) -> Result<Vec<u64>, String> {
    let mut accounts = writable_accounts.to_vec();
    accounts.sort_unstable();
    accounts.dedup();
    if accounts.is_empty() || accounts.len() > 128 {
        return Err(format!(
            "priority fee account set must contain 1..=128 writable accounts (got {})",
            accounts.len()
        ));
    }

    let cache = PRIORITY_FEE_SAMPLE_CACHE.get_or_init(Default::default);
    if let Ok(guard) = cache.lock() {
        if let Some((fetched_at, samples)) = guard.get(&accounts) {
            if fetched_at.elapsed() < Duration::from_millis(refresh_ms.max(1)) {
                return samples.clone();
            }
        }
    }

    let mut errors = Vec::new();
    for (provider_index, url) in rpc_urls.iter().take(max_providers).enumerate() {
        let rpc = shared_rpc_client(url, Duration::from_millis(timeout_ms));
        match rpc.get_recent_prioritization_fees(&accounts) {
            Ok(entries) => {
                let samples = entries
                    .into_iter()
                    .map(|entry| entry.prioritization_fee)
                    .collect::<Vec<_>>();
                if samples.is_empty() {
                    errors.push(format!(
                        "provider #{} returned no recent prioritization-fee samples",
                        provider_index + 1
                    ));
                    continue;
                }
                if let Ok(mut guard) = cache.lock() {
                    if guard.len() >= 1_024 {
                        guard.clear();
                    }
                    guard.insert(accounts.clone(), (Instant::now(), Ok(samples.clone())));
                }
                return Ok(samples);
            }
            Err(error) => errors.push(format!(
                "provider #{}: {}",
                provider_index + 1,
                error.to_string().replace(url, "<redacted-rpc-endpoint>")
            )),
        }
    }
    let error = if errors.is_empty() {
        "no HTTP RPC endpoint is configured for priority-fee sampling".to_string()
    } else {
        format!(
            "priority-fee sampling failed across the bounded provider set: {}",
            errors.join("; ")
        )
    };
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 1_024 {
            guard.clear();
        }
        // Negative-cache provider failures for the same short refresh window.
        // This prevents every dirty-route reevaluation from retrying a dead RPC.
        guard.insert(accounts, (Instant::now(), Err(error.clone())));
    }
    Err(error)
}

fn env_bool(name: &str, default: bool) -> Result<bool, Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!("{name} must be true/false or 1/0").into()),
        },
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error.into()),
    }
}

fn optional_u16_env(name: &str) -> Result<Option<u16>, Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().parse::<u16>()?)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn validate_priority_fee_rpc_policy(
    max_providers_raw: u64,
    timeout_ms: u64,
) -> Result<(usize, u64), &'static str> {
    let max_providers =
        usize::try_from(max_providers_raw).map_err(|_| "provider limit exceeds usize")?;
    if !(1..=8).contains(&max_providers) {
        return Err("PRIORITY_FEE_MAX_PROVIDERS must be in 1..=8");
    }
    if !(250..=10_000).contains(&timeout_ms) {
        return Err("PRIORITY_FEE_RPC_TIMEOUT_MS must be in 250..=10000");
    }
    Ok((max_providers, timeout_ms))
}

fn priority_fee_quote(
    rpc_urls: &[String],
    writable_accounts: &[Pubkey],
) -> Result<(u64, String, usize, u16), Box<dyn Error>> {
    let (cap_lamports, _) = configured_lamports("MAX_PRIORITY_FEE_LAMPORTS", 100_000)?;
    let (cu_limit_raw, _) = configured_lamports("COMPUTE_UNIT_LIMIT", 1_400_000)?;
    let cu_limit = u32::try_from(cu_limit_raw).map_err(|_| "COMPUTE_UNIT_LIMIT exceeds u32")?;
    if cu_limit == 0 {
        return Err("COMPUTE_UNIT_LIMIT must be greater than zero".into());
    }
    let (max_cu_price, _) = configured_lamports("MAX_COMPUTE_UNIT_PRICE", 500_000)?;
    let (percentile_raw, _) = configured_lamports("PRIORITY_FEE_PERCENTILE_BPS", 7_500)?;
    let percentile_bps =
        u16::try_from(percentile_raw).map_err(|_| "PRIORITY_FEE_PERCENTILE_BPS exceeds u16")?;
    if percentile_bps > 10_000 {
        return Err("PRIORITY_FEE_PERCENTILE_BPS must be in 0..=10000".into());
    }
    let (refresh_ms, _) = configured_lamports("PRIORITY_FEE_REFRESH_MS", 1_000)?;
    let (max_providers_raw, _) = configured_lamports("PRIORITY_FEE_MAX_PROVIDERS", 2)?;
    let (timeout_raw, _) = configured_lamports("PRIORITY_FEE_RPC_TIMEOUT_MS", 2_000)?;
    let (max_providers, timeout_ms) =
        validate_priority_fee_rpc_policy(max_providers_raw, timeout_raw)?;
    let conservative_cap = arb_executor::priority_fee::priority_fee_total_lamports(
        max_cu_price,
        cu_limit,
        cap_lamports,
    );

    // A positive SCAN override is an explicit fixed test value. The template's
    // zero means "auto", so it cannot silently disable live sampling.
    let (fixed_scan_fee, _) = configured_lamports("SCAN_PRIORITY_FEE_LAMPORTS", 0)?;
    if fixed_scan_fee > 0 {
        return Ok((
            fixed_scan_fee.min(cap_lamports),
            "scan-fixed-override".to_string(),
            0,
            percentile_bps,
        ));
    }

    match cached_priority_fee_samples(
        rpc_urls,
        writable_accounts,
        refresh_ms,
        max_providers,
        timeout_ms,
    ) {
        Ok(samples) if !samples.is_empty() => {
            let fee = arb_executor::priority_fee::estimate_priority_fee(
                &samples,
                percentile_bps,
                cu_limit,
                cap_lamports,
            )?;
            Ok((
                fee,
                "rpc-getRecentPrioritizationFees".to_string(),
                samples.len(),
                percentile_bps,
            ))
        }
        Ok(_) => Ok((
            conservative_cap,
            "configured-cu-price-cap-no-rpc-samples".to_string(),
            0,
            percentile_bps,
        )),
        Err(_) => Ok((
            conservative_cap,
            "configured-cu-price-cap-rpc-unavailable".to_string(),
            0,
            percentile_bps,
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JitoTipPolicy {
    tip_lamports: u64,
    configured: bool,
    source: &'static str,
    dynamic_profit_bps: Option<u16>,
}

fn resolve_jito_tip_policy(
    bundle_enabled: bool,
    profit_bps: Option<u16>,
    fixed_tip_lamports: u64,
    max_tip_lamports: u64,
    min_tip_lamports: u64,
) -> Result<JitoTipPolicy, Box<dyn Error>> {
    if profit_bps.is_some_and(|bps| bps > 10_000) {
        return Err("JITO_TIP_PROFIT_BPS must be in 0..=10000".into());
    }
    if !bundle_enabled {
        if fixed_tip_lamports > 0 {
            return Err(
                "SCAN_JITO_TIP_LAMPORTS is non-zero while JITO_BUNDLE_ENABLED=false; \
                 enable bundles or remove the fixed tip override to match execution policy"
                    .into(),
            );
        }
        return Ok(JitoTipPolicy {
            tip_lamports: 0,
            configured: true,
            source: "jito-bundle-disabled",
            dynamic_profit_bps: None,
        });
    }

    if let Some(bps) = profit_bps {
        return Ok(JitoTipPolicy {
            tip_lamports: 0,
            configured: true,
            source: "jito-dynamic-profit-share",
            dynamic_profit_bps: (bps > 0).then_some(bps),
        });
    }

    if fixed_tip_lamports > 0 {
        if max_tip_lamports < min_tip_lamports {
            return Err(format!(
                "MAX_TIP_LAMPORTS {max_tip_lamports} is below Jito minimum {min_tip_lamports}"
            )
            .into());
        }
        return Ok(JitoTipPolicy {
            tip_lamports: fixed_tip_lamports
                .min(max_tip_lamports)
                .max(min_tip_lamports),
            configured: true,
            source: "scan-fixed-tip-override",
            dynamic_profit_bps: None,
        });
    }

    Ok(JitoTipPolicy {
        tip_lamports: 0,
        configured: false,
        source: "jito-tip-policy-missing",
        dynamic_profit_bps: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn external_costs(
    rpc_urls: &[String],
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    mid_mint: Pubkey,
    wsol_reserve: Option<Pubkey>,
    writable_pool_accounts: &[Pubkey],
) -> Result<ExternalCostQuote, Box<dyn Error>> {
    let (base_fee_lamports, base_fee_configured) = configured_lamports(
        "SCAN_BASE_FEE_LAMPORTS",
        arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
    )?;
    let fallback_writable_accounts = [loop_def.pool_a, loop_def.pool_b];
    let priority_fee_accounts = if writable_pool_accounts.is_empty() {
        fallback_writable_accounts.as_slice()
    } else {
        writable_pool_accounts
    };
    let (
        priority_fee_lamports,
        priority_fee_source,
        priority_fee_sample_count,
        priority_fee_percentile_bps,
    ) = priority_fee_quote(rpc_urls, priority_fee_accounts)?;

    // Match the engine's Jito policy: no Jito tip is modeled when bundle mode
    // is disabled; when enabled, use its profit-share bps and hard cap.
    let bundle_enabled = env_bool("JITO_BUNDLE_ENABLED", false)?;
    let jito_tip_profit_bps = optional_u16_env("JITO_TIP_PROFIT_BPS")?;
    let (max_tip_lamports, _) = configured_lamports("MAX_TIP_LAMPORTS", 500_000)?;
    let min_jito_tip_lamports = arb_tx::MIN_BUNDLE_TIP_LAMPORTS;
    let (scan_fixed_tip, _) = configured_lamports("SCAN_JITO_TIP_LAMPORTS", 0)?;
    let jito_tip_policy = resolve_jito_tip_policy(
        bundle_enabled,
        jito_tip_profit_bps,
        scan_fixed_tip,
        max_tip_lamports,
        min_jito_tip_lamports,
    )?;
    let tip_lamports = jito_tip_policy.tip_lamports;
    let tip_configured = jito_tip_policy.configured;
    let jito_tip_source = jito_tip_policy.source;
    let dynamic_tip_bps = jito_tip_policy.dynamic_profit_bps;

    // WSOL is the exact identity even if an unrelated ENV ratio is present.
    let configured_ratio = if loop_def.loan_mint == WSOL_MINT {
        None
    } else {
        configured_loan_mint_ratio(loop_def.loan_mint)?
    };
    let identity_or_configured = wsol_identity_ratio(loop_def.loan_mint, configured_ratio);
    let mut valuation_fallback_reason = None;
    let (raw_per_lamport, valuation_source) = if loop_def.loan_mint == WSOL_MINT {
        (identity_or_configured, "wsol-identity")
    } else if let Some(ratio) = identity_or_configured {
        (Some(ratio), "configured-env")
    } else if let Some(wsol_reserve) = wsol_reserve {
        match kamino_snapshot_ratio(flash, view, wsol_reserve, loop_def.flash_reserve) {
            Ok(ratio) => (Some(ratio), "kamino-reserve"),
            Err(_) => {
                if let Some(ratio) =
                    infer_non_wsol_ratio(dex, view, loop_def, WSOL_MINT).or_else(|| {
                        quote_wsol_bridge_ratio(dex, view, loop_def, writable_pool_accounts)
                    })
                {
                    valuation_fallback_reason =
                        Some("kamino-price-stale-or-unavailable-route-wsol-bridge-used");
                    (Some(ratio), "route-wsol-bridge-fallback")
                } else {
                    return Err(format!(
                        "Kamino WSOL valuation failed for loan mint {} and the route WSOL bridge could not produce a conservative rate",
                        loop_def.loan_mint
                    ).into());
                }
            }
        }
    } else if mid_mint == WSOL_MINT || loop_def.loan_mint != WSOL_MINT {
        match infer_non_wsol_ratio(dex, view, loop_def, WSOL_MINT)
            .or_else(|| quote_wsol_bridge_ratio(dex, view, loop_def, writable_pool_accounts))
        {
            Some(ratio) => (Some(ratio), "route-wsol-bridge"),
            None => (None, "route-wsol-bridge-unavailable"),
        }
    } else {
        (None, "wsol-price-reserve-unavailable")
    };

    let costs = ExternalCosts {
        network_fee_lamports: base_fee_lamports,
        priority_fee_lamports,
        tip_lamports,
        raw_per_lamport,
    };
    let conversion_complete = costs.total_lamports()? == 0 || costs.raw_per_lamport.is_some();
    let costs_complete = base_fee_configured && tip_configured && conversion_complete;
    Ok(ExternalCostQuote {
        costs,
        costs_complete,
        valuation_source,
        base_fee_configured,
        priority_fee_configured: true,
        tip_configured,
        conversion_complete,
        priority_fee_source,
        priority_fee_sample_count,
        priority_fee_percentile_bps,
        jito_tip_source,
        jito_tip_profit_bps: dynamic_tip_bps,
        max_tip_lamports,
        min_jito_tip_lamports,
        valuation_fallback_reason,
    })
}

fn kamino_snapshot_ratio(
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    wsol_reserve: Pubkey,
    loan_reserve: Pubkey,
) -> Result<(u64, u64), Box<dyn Error>> {
    let wsol_snapshot = view
        .get(&wsol_reserve)
        .ok_or_else(|| format!("missing WSOL price-reserve snapshot {wsol_reserve}"))?;
    let loan_snapshot = view
        .get(&loan_reserve)
        .ok_or_else(|| format!("missing loan-mint price-reserve snapshot {loan_reserve}"))?;
    let wsol_state = flash
        .decode_reserve(wsol_snapshot)
        .map_err(|error| format!("cannot decode WSOL price reserve {wsol_reserve}: {error}"))?;
    let loan_state = flash.decode_reserve(loan_snapshot).map_err(|error| {
        format!("cannot decode loan-mint price reserve {loan_reserve}: {error}")
    })?;
    let (max_price_age_ms, _) = configured_lamports("MAX_PRICE_AGE_MS", DEFAULT_MAX_PRICE_AGE_MS)?;
    let max_price_age_secs = max_price_age_seconds(max_price_age_ms).ok_or_else(|| {
        format!(
            "MAX_PRICE_AGE_MS={max_price_age_ms} is below 1000ms; Kamino timestamps have second precision"
        )
    })?;
    // Use the Clock timestamp captured with these reserve account bytes.
    // The reserve's price timestamp is network-time state, not VPS wall time.
    let snapshot_unix_secs = view.clock.unix_timestamp;
    raw_units_per_lamport(
        &wsol_state,
        &loan_state,
        snapshot_unix_secs,
        max_price_age_secs,
    )
    .map_err(|error| {
        format!(
            "Kamino lamport valuation failed (WSOL reserve {wsol_reserve}, loan reserve {loan_reserve}, max age {max_price_age_secs}s): {error}"
        )
        .into()
    })
}

/// The configured ratio belongs to one mint. Require an explicit mint selector
/// because the scanner evaluates multiple loan mints.
fn max_price_age_seconds(max_age_ms: u64) -> Option<u64> {
    (max_age_ms >= 1_000).then_some(max_age_ms / 1_000)
}

fn configured_loan_mint_ratio(loan_mint: Pubkey) -> Result<Option<(u64, u64)>, Box<dyn Error>> {
    let raw_ratio = match std::env::var("LOAN_MINT_RAW_PER_LAMPORT") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => return Ok(None),
    };
    let raw_mint = std::env::var("LOAN_MINT_RAW_PER_LAMPORT_MINT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(
            "LOAN_MINT_RAW_PER_LAMPORT_MINT is required when LOAN_MINT_RAW_PER_LAMPORT is set",
        )?;
    let configured_mint = Pubkey::from_str(raw_mint.trim())
        .map_err(|error| format!("invalid LOAN_MINT_RAW_PER_LAMPORT_MINT: {error}"))?;
    if configured_mint != loan_mint {
        return Ok(None);
    }
    parse_positive_ratio(&raw_ratio).map(Some)
}

fn wsol_identity_ratio(
    loan_mint: Pubkey,
    configured_ratio: Option<(u64, u64)>,
) -> Option<(u64, u64)> {
    if loan_mint == WSOL_MINT {
        Some((1, 1))
    } else {
        configured_ratio
    }
}

fn parse_positive_ratio(raw: &str) -> Result<(u64, u64), Box<dyn Error>> {
    let separator = if raw.contains('/') { '/' } else { ',' };
    let (numerator, denominator) = raw
        .trim()
        .split_once(separator)
        .ok_or("LOAN_MINT_RAW_PER_LAMPORT must be num/den or num,den")?;
    let numerator = numerator.trim().parse::<u64>()?;
    let denominator = denominator.trim().parse::<u64>()?;
    if numerator == 0 || denominator == 0 {
        return Err("LOAN_MINT_RAW_PER_LAMPORT numerator and denominator must be > 0".into());
    }
    let divisor = gcd_u128(u128::from(numerator), u128::from(denominator));
    Ok((
        u64::try_from(u128::from(numerator) / divisor)?,
        u64::try_from(u128::from(denominator) / divisor)?,
    ))
}

/// Infer loan-mint raw units per lamport only for a closed route that passes
/// through WSOL. Use the more expensive of the two pool-derived valuations.
fn infer_non_wsol_ratio(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    wsol_mint: Pubkey,
) -> Option<(u64, u64)> {
    let dir_a =
        derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None).ok()?;
    let dir_b = derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &wsol_mint,
        Some(&loop_def.loan_mint),
    )
    .ok()?;
    let rate_a = dex
        .depth_profile(&loop_def.pool_a, view, dir_a.swap_for_y)
        .and_then(|depth| depth.rate())?;
    let rate_b = dex
        .depth_profile(&loop_def.pool_b, view, dir_b.swap_for_y)
        .and_then(|depth| depth.rate())?;
    let (a_num, a_den) = rate_a;
    if a_num == 0 || a_den == 0 || rate_b.0 == 0 || rate_b.1 == 0 {
        return None;
    }

    // Pool A is loan -> WSOL; invert WSOL-per-loan into loan-per-lamport.
    let inverse_a = (a_den, a_num);
    let conservative = if fraction_greater(inverse_a, rate_b) {
        inverse_a
    } else {
        rate_b
    };
    reduce_fraction(conservative.0, conservative.1)
}

/// Conservative loan-mint raw units per lamport from an exact WSOL quote on
/// whichever route pool actually trades the loan mint against WSOL.
fn quote_wsol_bridge_ratio(
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    route_pools: &[Pubkey],
) -> Option<(u64, u64)> {
    const PROBE_LAMPORTS: u64 = 1_000_000_000;
    let mut pools = Vec::with_capacity(route_pools.len().saturating_add(2));
    pools.extend(route_pools.iter().copied());
    pools.push(loop_def.pool_a);
    pools.push(loop_def.pool_b);
    pools.sort_unstable();
    pools.dedup();
    for pool in pools {
        let Ok(pair) = dex.pool_mints(&pool, view) else {
            continue;
        };
        if pair.other(&WSOL_MINT) != Some(loop_def.loan_mint) {
            continue;
        }
        if let Ok(direction) = swap_for_input(pair, WSOL_MINT) {
            if let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) {
                if quote.amount_out > 0 {
                    return reduce_fraction(
                        u128::from(quote.amount_out),
                        u128::from(PROBE_LAMPORTS),
                    );
                }
            }
        }
        // The probe snapshot is discovered in the loan-input direction, so the
        // reverse WSOL quote can miss tick arrays. Invert a loan->WSOL quote.
        let Ok(direction) = swap_for_input(pair, loop_def.loan_mint) else {
            continue;
        };
        let Ok(quote) = dex.quote_exact_in(&pool, view, PROBE_LAMPORTS, direction) else {
            continue;
        };
        if quote.amount_out == 0 {
            continue;
        }
        return reduce_fraction(u128::from(PROBE_LAMPORTS), u128::from(quote.amount_out));
    }
    None
}

pub(super) fn configured_lamports(name: &str, default: u64) -> Result<(u64, bool), Box<dyn Error>> {
    match std::env::var(name) {
        Ok(value) => Ok((value.parse::<u64>()?, true)),
        Err(std::env::VarError::NotPresent) => Ok((default, false)),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn classify_profit(profit_raw: i128, costs_complete: bool) -> &'static str {
    if profit_raw <= 0 {
        "no_positive_size_after_modeled_costs"
    } else if costs_complete {
        "positive_candidate_requires_simulation"
    } else {
        "positive_estimate_costs_incomplete"
    }
}

fn fraction_greater(a: (u128, u128), b: (u128, u128)) -> bool {
    compare_positive_fractions(a, b) == Ordering::Greater
}

/// Compare positive rational values without cross multiplication, which can
/// overflow u128 for valid pool rates. Continued-fraction comparison is exact.
fn compare_positive_fractions(
    (mut a_num, mut a_den): (u128, u128),
    (mut b_num, mut b_den): (u128, u128),
) -> Ordering {
    debug_assert!(a_den > 0 && b_den > 0);
    let mut reverse = false;
    loop {
        let a_whole = a_num / a_den;
        let b_whole = b_num / b_den;
        if a_whole != b_whole {
            let ordering = a_whole.cmp(&b_whole);
            return if reverse {
                ordering.reverse()
            } else {
                ordering
            };
        }

        let a_remainder = a_num % a_den;
        let b_remainder = b_num % b_den;
        let ordering = match (a_remainder == 0, b_remainder == 0) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => {
                a_num = a_den;
                a_den = a_remainder;
                b_num = b_den;
                b_den = b_remainder;
                reverse = !reverse;
                continue;
            }
        };
        return if reverse {
            ordering.reverse()
        } else {
            ordering
        };
    }
}

fn reduce_fraction(num: u128, den: u128) -> Option<(u64, u64)> {
    if num == 0 || den == 0 {
        return None;
    }
    let divisor = gcd_u128(num, den);
    Some((
        u64::try_from(num / divisor).ok()?,
        u64::try_from(den / divisor).ok()?,
    ))
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_priority_fee_rpc_provider_fanout_and_timeout() {
        assert_eq!(validate_priority_fee_rpc_policy(2, 2_000), Ok((2, 2_000)));
        assert_eq!(validate_priority_fee_rpc_policy(1, 250), Ok((1, 250)));
        assert!(validate_priority_fee_rpc_policy(0, 2_000).is_err());
        assert!(validate_priority_fee_rpc_policy(9, 2_000).is_err());
        assert!(validate_priority_fee_rpc_policy(2, 249).is_err());
        assert!(validate_priority_fee_rpc_policy(2, 10_001).is_err());
    }

    #[test]
    fn parses_and_reduces_configured_loan_mint_ratio() {
        assert_eq!(parse_positive_ratio("150/10").unwrap(), (15, 1));
        assert_eq!(parse_positive_ratio(" 3, 7 ").unwrap(), (3, 7));
    }

    #[test]
    fn wsol_cost_conversion_is_exact_identity() {
        assert_eq!(
            WSOL_MINT,
            Pubkey::from_str_const("So11111111111111111111111111111111111111112")
        );
        assert_eq!(wsol_identity_ratio(WSOL_MINT, Some((999, 2))), Some((1, 1)));
        assert_eq!(
            wsol_identity_ratio(Pubkey::new_unique(), Some((999, 2))),
            Some((999, 2))
        );
    }

    #[test]
    fn rejects_unenforceable_price_age_bounds() {
        assert_eq!(max_price_age_seconds(0), None);
        assert_eq!(max_price_age_seconds(999), None);
        assert_eq!(max_price_age_seconds(1_000), Some(1));
        assert_eq!(max_price_age_seconds(5_999), Some(5));
    }

    #[test]
    fn normalized_notional_cap_is_consistent_for_wsol_and_non_wsol_mints() {
        assert_eq!(
            effective_max_notional_raw(1_000_000_000_000, 8_000_000_000, Some((1, 1)))
                .expect("WSOL identity valuation"),
            8_000_000_000
        );
        assert_eq!(
            effective_max_notional_raw(1_000_000_000_000, 8_000_000_000, Some((59, 1_000)))
                .expect("non-WSOL valuation"),
            472_000_000
        );
        assert_eq!(
            effective_max_notional_raw(50_000_000, 8_000_000_000, Some((1, 1)))
                .expect("stricter mint cap"),
            50_000_000
        );
        assert!(
            effective_max_notional_raw(1_000_000, 8_000_000_000, None).is_err(),
            "a finite normalized cap fails closed without a trusted valuation"
        );
        assert!(effective_max_notional_raw(1_000_000, 8_000_000_000, Some((1, 0))).is_err());
    }

    #[test]
    fn rejects_zero_or_malformed_configured_ratio() {
        assert!(parse_positive_ratio("0/1").is_err());
        assert!(parse_positive_ratio("1/0").is_err());
        assert!(parse_positive_ratio("not-a-ratio").is_err());
    }

    #[test]
    fn conservative_wsol_bridge_valuation_uses_higher_cost_rate() {
        let a_inverse = (150u128, 1u128);
        let b_rate = (140u128, 1u128);
        assert!(fraction_greater(a_inverse, b_rate));
        assert_eq!(reduce_fraction(a_inverse.0, a_inverse.1), Some((150, 1)));
        assert!(!fraction_greater(b_rate, a_inverse));
    }

    #[test]
    fn compares_large_pool_rates_without_u128_cross_product_overflow() {
        let larger = (u128::MAX, 2);
        let smaller = (u128::MAX, 3);
        assert!(fraction_greater(larger, smaller));
        assert!(!fraction_greater(smaller, larger));
        assert_eq!(compare_positive_fractions((1, 3), (2, 6)), Ordering::Equal);
    }

    #[test]
    fn incomplete_cost_quote_explains_each_unconfigured_input() {
        let quote = ExternalCostQuote {
            costs: ExternalCosts {
                network_fee_lamports: 5_000,
                priority_fee_lamports: 0,
                tip_lamports: 0,
                raw_per_lamport: Some((2, 1)),
            },
            costs_complete: false,
            valuation_source: "kamino-reserve",
            base_fee_configured: false,
            priority_fee_configured: false,
            tip_configured: false,
            conversion_complete: true,
            priority_fee_source: "test-fallback".to_string(),
            priority_fee_sample_count: 0,
            priority_fee_percentile_bps: 7_500,
            jito_tip_source: "jito-tip-policy-missing",
            jito_tip_profit_bps: None,
            max_tip_lamports: 500_000,
            min_jito_tip_lamports: 1_000,
            valuation_fallback_reason: None,
        };

        assert_eq!(
            quote.incomplete_reasons(),
            vec![
                "base_fee_uses_code_default_not_explicit_config",
                "priority_fee_not_explicitly_configured",
                "jito_tip_not_explicitly_configured",
            ]
        );
    }

    #[test]
    fn jito_tip_policy_matches_bundle_execution_configuration() {
        assert_eq!(
            resolve_jito_tip_policy(false, Some(500), 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-bundle-disabled",
                dynamic_profit_bps: None
            }
        );
        assert!(resolve_jito_tip_policy(false, None, 2_000, 500_000, 1_000).is_err());
        assert_eq!(
            resolve_jito_tip_policy(true, Some(250), 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-dynamic-profit-share",
                dynamic_profit_bps: Some(250)
            }
        );
        assert_eq!(
            resolve_jito_tip_policy(true, Some(0), 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: true,
                source: "jito-dynamic-profit-share",
                dynamic_profit_bps: None
            }
        );
        assert_eq!(
            resolve_jito_tip_policy(true, None, 500, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 1_000,
                configured: true,
                source: "scan-fixed-tip-override",
                dynamic_profit_bps: None
            }
        );
        assert!(resolve_jito_tip_policy(true, Some(10_001), 0, 500_000, 1_000).is_err());
        assert!(resolve_jito_tip_policy(true, None, 500, 500, 1_000).is_err());
        assert_eq!(
            resolve_jito_tip_policy(true, None, 0, 500_000, 1_000).unwrap(),
            JitoTipPolicy {
                tip_lamports: 0,
                configured: false,
                source: "jito-tip-policy-missing",
                dynamic_profit_bps: None
            }
        );
    }
}
