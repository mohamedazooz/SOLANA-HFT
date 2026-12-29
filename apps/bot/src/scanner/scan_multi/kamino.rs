use super::*;

/// SF60 fixed-point 1.0 for Kamino flash-loan fee rates (`2^60`).
pub(super) const KAMINO_FLASH_FEE_SF_ONE: u64 = 1 << 60;

/// Kamino flash-fee distribution emitted in the scan report (D4).
///
/// Population semantics (deliberately split so the disabled-sentinel and
/// over-100% buckets stay auditable instead of being folded into the
/// generic inactive count):
/// - `sentinel_disabled_count` (`live == u64::MAX`) and
///   `over_100pct_count` (`live > SF_ONE`, excluding the sentinel so the
///   two buckets are disjoint) are counted over ALL successfully
///   decoded reserves considered by `select_active_kamino_reserves`,
///   regardless of status/liquidity/freshness filtering.
/// - `active_reserves`, `fee_zero_count`, `fee_positive_count`,
///   `min_live_fee_sf` and `max_live_fee_sf` are computed over active
///   reserves only — those admitted to the returned map — using their
///   LIVE fee (`config.fees.flash_loan_fee_sf`), before the local
///   `max(live, floor)` raise. Active reserves therefore always have a
///   present fee `<= SF_ONE` and never the sentinel (see
///   `live_flash_fee_sf`). `min`/`max` are `None` (JSON `null`) when
///   there are no active reserves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct KaminoFlashFeeDistribution {
    pub(super) active_reserves: usize,
    pub(super) fee_zero_count: usize,
    pub(super) fee_positive_count: usize,
    pub(super) sentinel_disabled_count: usize,
    pub(super) over_100pct_count: usize,
    pub(super) min_live_fee_sf: Option<u64>,
    pub(super) max_live_fee_sf: Option<u64>,
}

impl KaminoFlashFeeDistribution {
    pub(super) fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "active_reserves": self.active_reserves,
            "fee_zero_count": self.fee_zero_count,
            "fee_positive_count": self.fee_positive_count,
            "sentinel_disabled_count": self.sentinel_disabled_count,
            "over_100pct_count": self.over_100pct_count,
            "min_live_fee_sf": self.min_live_fee_sf,
            "max_live_fee_sf": self.max_live_fee_sf,
        })
    }
}

/// Summarize live flash fees per the population semantics documented on
/// [`KaminoFlashFeeDistribution`]. Counts use saturating addition and
/// empty inputs yield an all-zero distribution with `None` min/max.
pub(super) fn kamino_flash_fee_distribution(
    all_live_fee_sf: &[u64],
    active_live_fee_sf: &[u64],
) -> KaminoFlashFeeDistribution {
    let mut distribution = KaminoFlashFeeDistribution {
        active_reserves: active_live_fee_sf.len(),
        ..KaminoFlashFeeDistribution::default()
    };
    for &live_fee_sf in all_live_fee_sf {
        if live_fee_sf == u64::MAX {
            distribution.sentinel_disabled_count =
                distribution.sentinel_disabled_count.saturating_add(1);
        } else if live_fee_sf > KAMINO_FLASH_FEE_SF_ONE {
            distribution.over_100pct_count = distribution.over_100pct_count.saturating_add(1);
        }
    }
    for &live_fee_sf in active_live_fee_sf {
        if live_fee_sf == 0 {
            distribution.fee_zero_count = distribution.fee_zero_count.saturating_add(1);
        } else {
            distribution.fee_positive_count = distribution.fee_positive_count.saturating_add(1);
        }
        distribution.min_live_fee_sf = Some(match distribution.min_live_fee_sf {
            Some(current) => current.min(live_fee_sf),
            None => live_fee_sf,
        });
        distribution.max_live_fee_sf = Some(match distribution.max_live_fee_sf {
            Some(current) => current.max(live_fee_sf),
            None => live_fee_sf,
        });
    }
    distribution
}

/// Effective modelled flash fee for one decoded reserve, always derived
/// from that reserve's live `config.fees.flash_loan_fee_sf` (U68F60).
///
/// The optional local floor only raises the rate via
/// `max(live_sf, minimum_flash_loan_fee_sf)` (existing floor semantics);
/// it is never substituted for a missing/disabled rate. The `u64::MAX`
/// disabled sentinel (and any rate above 100%) yields `None` so callers
/// fail closed instead of modelling any assumed fee — the historical
/// 0.001% figure was only a USDC / SOL-BTC docs example, not a constant.
/// Missing/undecodable reserves never reach here: `decode_reserve`
/// failure skips the reserve in `select_active_kamino_reserves`.
pub(super) fn live_flash_fee_sf(
    reserve_flash_loan_fee_sf: u64,
    minimum_flash_loan_fee_sf: u64,
) -> Option<u64> {
    if reserve_flash_loan_fee_sf == u64::MAX || reserve_flash_loan_fee_sf > KAMINO_FLASH_FEE_SF_ONE
    {
        return None;
    }
    let effective_sf = reserve_flash_loan_fee_sf.max(minimum_flash_loan_fee_sf);
    if effective_sf > KAMINO_FLASH_FEE_SF_ONE {
        return None;
    }
    Some(effective_sf)
}

pub(super) fn select_active_kamino_reserves(
    rpc_urls: &[String],
    reserves: &[LoanReserve],
    flash: &KaminoKlendAdapter,
) -> Result<(HashMap<Pubkey, LoanReserve>, KaminoFlashFeeDistribution), Box<dyn Error>> {
    // Retain every usable Reserve for a mint. Choosing one Reserve here used
    // to discard cheaper/smaller alternatives before exact sizing could compare
    // their fees and liquidity. Candidate identity now includes reserve pubkey.
    let max_price_age_secs = configured_price_age_seconds()?;
    let minimum_loan_amount = configured_min_loan_amount()?;
    let minimum_fee_sf = flash.minimum_flash_loan_fee_sf();
    let mut active: HashMap<Pubkey, LoanReserve> = HashMap::new();
    let mut fresh_mints = HashSet::new();
    let mut inactive = 0usize;
    let mut below_minimum_liquidity = 0usize;
    let mut decode_failed = 0usize;
    let mut decode_failure_reasons: HashMap<String, usize> = HashMap::new();
    let mut stale_or_zero_price = 0usize;
    let mut future_price_timestamps = 0usize;
    let mut missing = 0usize;
    let mut batch_failed = 0usize;
    // D4 observability: live fees of every decoded reserve (`all`) and of
    // reserves admitted to `active` (`active`, live rate before the floor).
    let mut all_live_fee_sf: Vec<u64> = Vec::new();
    let mut active_live_fee_sf: Vec<u64> = Vec::new();

    for chunk in reserves.chunks(80) {
        let keys = chunk.iter().map(|reserve| reserve.key).collect::<Vec<_>>();
        let view = match fetch_snapshot_view(rpc_urls, &keys) {
            Ok(view) => view,
            Err(error) => {
                batch_failed += chunk.len();
                eprintln!("Kamino reserve snapshot batch skipped: {error}");
                continue;
            }
        };

        for reserve in chunk {
            let Some(snapshot) = view.get(&reserve.key) else {
                missing += 1;
                continue;
            };
            let state = match flash.decode_reserve(snapshot) {
                Ok(state) => state,
                Err(error) => {
                    decode_failed += 1;
                    *decode_failure_reasons.entry(error.to_string()).or_default() += 1;
                    continue;
                }
            };
            let available = state.available_liquidity();
            let live_fee_sf = state.config.fees.flash_loan_fee_sf;
            all_live_fee_sf.push(live_fee_sf);
            // Live per-reserve fee only: `None` (disabled sentinel) keeps
            // this reserve out of `active` entirely — no assumed-rate
            // fallback (0.001% was a docs market example, not a fee).
            let Some(effective_fee_sf) = live_flash_fee_sf(live_fee_sf, minimum_fee_sf) else {
                inactive += 1;
                continue;
            };
            if state.status() != 0 || state.is_emergency_mode() || available == 0 {
                inactive += 1;
                continue;
            }
            if available < minimum_loan_amount {
                below_minimum_liquidity += 1;
                continue;
            }

            // Keep all otherwise-valid reserves; exact quote evaluates the
            // reserve-specific oracle timestamp and fee against one snapshot.
            let updated_at = state.liquidity.market_price_last_updated_ts;
            if state.market_price() > 0
                && updated_at > 0
                && u64::try_from(view.clock.unix_timestamp).is_ok_and(|now| updated_at > now)
            {
                future_price_timestamps += 1;
            }
            // WSOL is the transaction-cost numeraire: one lamport is
            // exactly one WSOL raw unit. Its loan-cost conversion does not
            // depend on the reserve's USD oracle timestamp.
            let price_fresh = state.liquidity.mint_pubkey == WSOL_MINT
                || reserve_price_is_fresh(
                    state.market_price(),
                    updated_at,
                    view.clock.unix_timestamp,
                    state.config.token_info.max_age_price_seconds,
                    max_price_age_secs,
                );
            if price_fresh {
                fresh_mints.insert(state.liquidity.mint_pubkey);
            } else {
                stale_or_zero_price += 1;
            }
            active_live_fee_sf.push(live_fee_sf);
            active.insert(
                reserve.key,
                LoanReserve {
                    key: reserve.key,
                    mint: state.liquidity.mint_pubkey,
                    flash_fee_sf: effective_fee_sf,
                    available_liquidity: available,
                    price_fresh,
                },
            );
        }
    }

    let active_mints = active
        .values()
        .map(|reserve| reserve.mint)
        .collect::<HashSet<_>>()
        .len();
    eprintln!(
        "Kamino on-chain filter: active_reserves={}, active_mints={}, price_ready_mints={}, stale_or_zero_price_reserves={}, future_price_timestamps={}, inactive_or_disabled={}, below_minimum_liquidity={}, decode_failed={}, decode_failure_reasons={:?}, missing={}, rpc_batch_failed={}, minimum_loan_raw={}, local_max_price_age_secs={}, freshness_clock=solana_snapshot_clock",
        active.len(),
        active_mints,
        fresh_mints.len(),
        stale_or_zero_price,
        future_price_timestamps,
        inactive,
        below_minimum_liquidity,
        decode_failed,
        decode_failure_reasons,
        missing,
        batch_failed,
        minimum_loan_amount,
        max_price_age_secs
    );
    if active.is_empty() {
        return Err(format!(
            "no flash-loanable Kamino reserves with at least {minimum_loan_amount} raw units found across {} inventory entries",
            reserves.len()
        )
        .into());
    }

    let distribution = kamino_flash_fee_distribution(&all_live_fee_sf, &active_live_fee_sf);
    Ok((active, distribution))
}

pub(super) fn unique_loanable_mint_count(reserves: &HashMap<Pubkey, LoanReserve>) -> usize {
    reserves
        .values()
        .map(|reserve| reserve.mint)
        .collect::<HashSet<_>>()
        .len()
}

/// Select a WSOL reserve specifically as a price source. It does not need to
/// be the best flash-loan reserve, but its oracle price must be positive and
/// fresh. Never use the first inventory entry as an implicit price oracle.
pub(super) fn select_wsol_price_reserve(
    rpc_urls: &[String],
    reserves: &[LoanReserve],
    flash: &KaminoKlendAdapter,
) -> Result<Option<Pubkey>, Box<dyn Error>> {
    let candidates = reserves
        .iter()
        .filter(|reserve| reserve.mint == WSOL_MINT)
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        eprintln!("Kamino WSOL price oracle: no WSOL reserve exists in inventory");
        return Ok(None);
    }

    let max_age = configured_price_age_seconds()?;
    let keys = candidates
        .iter()
        .map(|reserve| reserve.key)
        .collect::<Vec<_>>();
    let view = fetch_snapshot_view(rpc_urls, &keys)?;
    view.coherent(0)?;

    let mut selected: Option<(Pubkey, u64)> = None;
    let mut missing = 0usize;
    let mut decode_failed = 0usize;
    let mut stale_or_zero = 0usize;

    for reserve in candidates {
        let Some(snapshot) = view.get(&reserve.key) else {
            missing += 1;
            continue;
        };
        let state = match flash.decode_reserve(snapshot) {
            Ok(state) => state,
            Err(_) => {
                decode_failed += 1;
                continue;
            }
        };
        if state.liquidity.mint_pubkey != WSOL_MINT {
            decode_failed += 1;
            continue;
        }
        let updated = state.liquidity.market_price_last_updated_ts;
        if !reserve_price_is_fresh(
            state.market_price(),
            updated,
            view.clock.unix_timestamp,
            state.config.token_info.max_age_price_seconds,
            max_age,
        ) {
            stale_or_zero += 1;
            continue;
        }
        if selected.is_none_or(|(_, current_updated)| updated > current_updated) {
            selected = Some((reserve.key, updated));
        }
    }

    eprintln!(
        "Kamino WSOL price oracle candidates: total={}, missing={}, decode_failed={}, stale_or_zero={}, max_age_secs={}",
        keys.len(), missing, decode_failed, stale_or_zero, max_age
    );
    let selected_key = selected.map(|(key, _)| key);
    if let Some(key) = selected_key {
        eprintln!("Kamino WSOL price oracle selected a fresh reserve snapshot: {key}");
    } else {
        eprintln!("Kamino WSOL price oracle unavailable: no positive fresh reserve price");
    }
    Ok(selected_key)
}

fn configured_price_age_seconds() -> Result<u64, Box<dyn Error>> {
    let max_age_ms = match std::env::var("MAX_PRICE_AGE_MS") {
        Ok(value) => value.parse::<u64>()?,
        Err(std::env::VarError::NotPresent) => DEFAULT_MAX_PRICE_AGE_MS,
        Err(error) => return Err(error.into()),
    };
    let scan_cap = scan_max_kamino_price_age_secs()?;
    price_age_seconds_from_ms_with_cap(max_age_ms, scan_cap).map_err(Into::into)
}

fn scan_max_kamino_price_age_secs() -> Result<Option<u64>, Box<dyn Error>> {
    match std::env::var("SCAN_MAX_KAMINO_PRICE_AGE_SECS") {
        Ok(value) => Ok(Some(
            value
                .trim()
                .parse::<u64>()?
                .clamp(1, MAX_KAMINO_PRICE_AGE_SECS),
        )),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
fn price_age_seconds_from_ms(max_age_ms: u64) -> Result<u64, &'static str> {
    price_age_seconds_from_ms_with_cap(max_age_ms, None)
}

fn price_age_seconds_from_ms_with_cap(
    max_age_ms: u64,
    scan_cap_secs: Option<u64>,
) -> Result<u64, &'static str> {
    if max_age_ms < 1_000 {
        return Err("MAX_PRICE_AGE_MS must be at least 1000ms because Kamino timestamps have second precision");
    }
    let default_ceiling = (max_age_ms / 1_000).min(MAX_KAMINO_PRICE_AGE_SECS);
    let ceiling = scan_cap_secs
        .map(|cap| cap.clamp(1, MAX_KAMINO_PRICE_AGE_SECS))
        .unwrap_or(MAX_KAMINO_PRICE_AGE_SECS);
    Ok(default_ceiling.min(ceiling))
}

fn reserve_price_is_fresh(
    price: u128,
    updated_at: u64,
    now: i64,
    protocol_max_age_secs: u64,
    local_max_age_secs: u64,
) -> bool {
    arb_kamino_klend::reserve_market_price_is_locally_fresh(
        price,
        updated_at,
        now,
        protocol_max_age_secs,
        local_max_age_secs,
    )
}

#[cfg(test)]
fn reserve_candidate_is_better(
    candidate_price_fresh: bool,
    candidate_available: u64,
    current_price_fresh: bool,
    current_available: u64,
) -> bool {
    (candidate_price_fresh && !current_price_fresh)
        || (candidate_price_fresh == current_price_fresh && candidate_available > current_available)
}

#[cfg(test)]
mod tests {
    use super::{
        kamino_flash_fee_distribution, live_flash_fee_sf, price_age_seconds_from_ms,
        price_age_seconds_from_ms_with_cap, reserve_candidate_is_better, reserve_price_is_fresh,
        KAMINO_FLASH_FEE_SF_ONE,
    };

    #[test]
    fn reserve_price_freshness_matches_kamino_saturating_age_and_reserve_limits() {
        let now = 1_700_000_100i64;
        assert!(reserve_price_is_fresh(
            1_000,
            (now - 29) as u64,
            now,
            60,
            30
        ));
        assert!(!reserve_price_is_fresh(
            1_000,
            (now - 30) as u64,
            now,
            60,
            30
        ));
        assert!(!reserve_price_is_fresh(
            1_000,
            (now - 10) as u64,
            now,
            10,
            30
        ));
        assert!(
            !reserve_price_is_fresh(1_000, (now + 1) as u64, now, 60, 30),
            "local reserve selection rejects future oracle timestamps"
        );
        assert!(reserve_price_is_fresh(1_000, (now - 59) as u64, now, 60, 0));
        assert!(!reserve_price_is_fresh(
            1_000,
            (now - 60) as u64,
            now,
            60,
            0
        ));
        assert!(!reserve_price_is_fresh(0, (now - 1) as u64, now, 60, 30));
        assert!(!reserve_price_is_fresh(1_000, 0, now, 60, 30));
        assert!(!reserve_price_is_fresh(1_000, now as u64, -1, 60, 30));
        assert!(!reserve_price_is_fresh(1_000, now as u64, now, 0, 30));
    }

    #[test]
    fn price_age_configuration_rejects_unusable_second_precision_bounds() {
        assert!(price_age_seconds_from_ms(0).is_err());
        assert!(price_age_seconds_from_ms(999).is_err());
        assert_eq!(price_age_seconds_from_ms(1_000), Ok(1));
        assert_eq!(price_age_seconds_from_ms(5_999), Ok(5));
        assert_eq!(price_age_seconds_from_ms(30_000), Ok(30));
        assert_eq!(price_age_seconds_from_ms(120_000), Ok(120));
        // Hard ceiling restored to the committed 120s (300s loosening
        // reverted 2026-12-27); values above it clamp to 120, they do
        // not error. Per-reserve protocol max_age still bounds
        // freshness separately.
        assert_eq!(price_age_seconds_from_ms(300_000), Ok(120));
        assert_eq!(price_age_seconds_from_ms(u64::MAX), Ok(120));
    }

    #[test]
    fn scan_max_kamino_price_age_cap_only_lowers_the_120s_ceiling() {
        // SCAN_MAX_KAMINO_PRICE_AGE_SECS lowers the ceiling...
        assert_eq!(
            price_age_seconds_from_ms_with_cap(300_000, Some(45)),
            Ok(45)
        );
        // ...is clamped into 1..=120...
        assert_eq!(price_age_seconds_from_ms_with_cap(300_000, Some(0)), Ok(1));
        assert_eq!(
            price_age_seconds_from_ms_with_cap(300_000, Some(9_999)),
            Ok(120)
        );
        // ...and never overrides a tighter MAX_PRICE_AGE_MS.
        assert_eq!(
            price_age_seconds_from_ms_with_cap(30_000, Some(300)),
            Ok(30)
        );
        assert!(price_age_seconds_from_ms_with_cap(999, Some(300)).is_err());
    }

    #[test]
    fn live_flash_fee_is_per_reserve_and_proportional_with_floor_only_as_max() {
        const SF_ONE: u128 = 1 << 60;
        // Sizing estimate used downstream: fee ~= amount * effective_sf / 2^60.
        let modeled_fee = |reserve_sf: u64, minimum_sf: u64, amount: u64| -> Option<u128> {
            live_flash_fee_sf(reserve_sf, minimum_sf)
                .map(|sf| u128::from(amount) * u128::from(sf) / SF_ONE)
        };
        // Power-of-two rates/amount divide exactly (the truncating sizing
        // estimate `amount * sf / 2^60`): 1/512 vs 1/64 is an 8x ratio.
        // (The exact-rounding 0.05% SF_ONE/2000 case is pinned in
        // arb-kamino-klend fixtures via `flash_loan_terms`.)
        let amount = 512_000u64;
        let cheap_sf = (SF_ONE / 512) as u64;
        let dear_sf = (SF_ONE / 64) as u64;
        assert_eq!(modeled_fee(cheap_sf, 0, amount), Some(1_000));
        assert_eq!(modeled_fee(dear_sf, 0, amount), Some(8_000));
        assert_eq!(
            modeled_fee(dear_sf, 0, amount),
            modeled_fee(cheap_sf, 0, amount).map(|fee| fee * 8)
        );

        // Floor semantics preserved as max() only: a 0% live reserve is
        // raised by the floor, a higher live reserve is never lowered.
        let floor_sf = (SF_ONE / 1_024) as u64;
        assert_eq!(live_flash_fee_sf(0, floor_sf), Some(floor_sf));
        assert_eq!(live_flash_fee_sf(cheap_sf, floor_sf), Some(cheap_sf));
        assert_eq!(modeled_fee(0, floor_sf, amount), Some(500));
    }

    #[test]
    fn disabled_or_over_100pct_live_flash_fee_fails_closed_without_assumed_rate() {
        const SF_ONE: u64 = 1 << 60;
        let floor_sf = SF_ONE / 100_000;
        // Disabled sentinel: None even when a floor is configured — the
        // floor is never a substitute for a live rate (no 0.001% fallback).
        assert_eq!(live_flash_fee_sf(u64::MAX, 0), None);
        assert_eq!(live_flash_fee_sf(u64::MAX, floor_sf), None);
        // Above-100% live rate: None, never a >1 sizing fraction.
        assert_eq!(live_flash_fee_sf(SF_ONE + 1, 0), None);
    }

    #[test]
    fn kamino_flash_fee_distribution_counts_sentinel_and_over_100pct_over_all_reserves() {
        let positive_sf = KAMINO_FLASH_FEE_SF_ONE / 512;
        // All decoded reserves: zero, positive, u64::MAX sentinel, >100%.
        let all_live_fee_sf = [0, positive_sf, u64::MAX, KAMINO_FLASH_FEE_SF_ONE + 1];
        // Active reserves carry their live fee (sentinel/over-100% excluded).
        let active_live_fee_sf = [0, positive_sf];
        let distribution = kamino_flash_fee_distribution(&all_live_fee_sf, &active_live_fee_sf);
        assert_eq!(distribution.active_reserves, 2);
        assert_eq!(distribution.fee_zero_count, 1);
        assert_eq!(distribution.fee_positive_count, 1);
        // Sentinel and over-100% buckets are disjoint: MAX is not also
        // counted as over-100% even though MAX > SF_ONE.
        assert_eq!(distribution.sentinel_disabled_count, 1);
        assert_eq!(distribution.over_100pct_count, 1);
        assert_eq!(distribution.min_live_fee_sf, Some(0));
        assert_eq!(distribution.max_live_fee_sf, Some(positive_sf));
    }

    #[test]
    fn kamino_flash_fee_distribution_empty_input_is_all_zero() {
        let distribution = kamino_flash_fee_distribution(&[], &[]);
        assert_eq!(distribution.active_reserves, 0);
        assert_eq!(distribution.fee_zero_count, 0);
        assert_eq!(distribution.fee_positive_count, 0);
        assert_eq!(distribution.sentinel_disabled_count, 0);
        assert_eq!(distribution.over_100pct_count, 0);
        assert_eq!(distribution.min_live_fee_sf, None);
        assert_eq!(distribution.max_live_fee_sf, None);
    }

    #[test]
    fn reserve_selection_prefers_fresh_prices_before_greater_liquidity() {
        assert!(reserve_candidate_is_better(true, 1, false, u64::MAX));
        assert!(!reserve_candidate_is_better(false, u64::MAX, true, 1));
        assert!(reserve_candidate_is_better(true, 2_000, true, 1_000));
        assert!(!reserve_candidate_is_better(true, 1_000, true, 2_000));
        assert!(reserve_candidate_is_better(false, 2_000, false, 1_000));
    }
}
