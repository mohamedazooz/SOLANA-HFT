use super::*;

pub(super) fn select_active_kamino_reserves(
    rpc_urls: &[String],
    reserves: &[LoanReserve],
    flash: &KaminoKlendAdapter,
) -> Result<(HashMap<Pubkey, LoanReserve>, Vec<LoanReserve>), Box<dyn Error>> {
    // When multiple active Kamino reserves exist for one mint, prefer one
    // whose oracle price is usable at the configured age bound. Liquidity is
    // the tie-breaker, not a reason to select an unusable price snapshot.
    let max_price_age_secs = configured_price_age_seconds()?;
    let mut best: HashMap<Pubkey, (LoanReserve, u64, bool)> = HashMap::new();
    let mut active_reserves = Vec::new();
    let mut inactive = 0usize;
    let mut decode_failed = 0usize;
    let mut stale_or_zero_price = 0usize;
    let mut future_price_timestamps = 0usize;
    let mut missing = 0usize;
    let mut batch_failed = 0usize;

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
                Err(_) => {
                    decode_failed += 1;
                    continue;
                }
            };
            let available = state.available_liquidity();
            let fee_sf = state.config.fees.flash_loan_fee_sf;
            if state.status() != 0
                || state.is_emergency_mode()
                || fee_sf == u64::MAX
                || available == 0
            {
                inactive += 1;
                continue;
            }

            // The reserve stores the oracle's Unix timestamp. Kamino validates
            // it against Clock using saturating_sub and the reserve's own
            // max_age_price_seconds; apply the stricter local cap as an extra guard.
            let updated_at = state.liquidity.market_price_last_updated_ts;
            if state.market_price() > 0
                && updated_at > 0
                && u64::try_from(view.clock.unix_timestamp).is_ok_and(|now| updated_at > now)
            {
                future_price_timestamps += 1;
            }
            let price_fresh = reserve_price_is_fresh(
                state.market_price(),
                updated_at,
                view.clock.unix_timestamp,
                state.config.token_info.max_age_price_seconds,
                max_price_age_secs,
            );
            if !price_fresh {
                stale_or_zero_price += 1;
            }
            // Keep every active on-chain reserve. Multiple reserves for one
            // mint have independent liquidity and flash-fee schedules and
            // must remain separate optimizer candidates.
            active_reserves.push(reserve.clone());

            let replace = best
                .get(&reserve.mint)
                .map(|(_, current_available, current_price_fresh)| {
                    reserve_candidate_is_better(
                        price_fresh,
                        available,
                        *current_price_fresh,
                        *current_available,
                    )
                })
                .unwrap_or(true);
            if replace {
                best.insert(reserve.mint, (reserve.clone(), available, price_fresh));
            }
        }
    }

    let price_ready_mints = best.values().filter(|(_, _, fresh)| *fresh).count();
    eprintln!(
        "Kamino on-chain filter: active_mints={}, price_ready_mints={}, stale_or_zero_price_reserves={}, future_price_timestamps={}, inactive_or_disabled={}, decode_failed={}, missing={}, rpc_batch_failed={}, local_max_price_age_secs={}, freshness_clock=solana_snapshot_clock",
        best.len(), price_ready_mints, stale_or_zero_price, future_price_timestamps, inactive, decode_failed, missing, batch_failed, max_price_age_secs
    );
    if best.is_empty() {
        return Err(format!(
            "no flash-loanable Kamino reserves found across {} inventory entries",
            reserves.len()
        )
        .into());
    }

    let best_by_mint = best
        .into_iter()
        .map(|(mint, (reserve, _, _))| (mint, reserve))
        .collect();
    active_reserves.sort_by_key(|reserve| (reserve.mint, reserve.key));
    Ok((best_by_mint, active_reserves))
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
    price_age_seconds_from_ms(max_age_ms).map_err(Into::into)
}

fn price_age_seconds_from_ms(max_age_ms: u64) -> Result<u64, &'static str> {
    if max_age_ms < 1_000 {
        return Err("MAX_PRICE_AGE_MS must be at least 1000ms because Kamino timestamps have second precision");
    }
    Ok(max_age_ms / 1_000)
}

fn reserve_price_is_fresh(
    price: u128,
    updated_at: u64,
    now: i64,
    protocol_max_age_secs: u64,
    local_max_age_secs: u64,
) -> bool {
    arb_kamino_klend::reserve_market_price_is_fresh(
        price,
        updated_at,
        now,
        protocol_max_age_secs,
        local_max_age_secs,
    )
}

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
    use super::{price_age_seconds_from_ms, reserve_candidate_is_better, reserve_price_is_fresh};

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
        assert!(reserve_price_is_fresh(1_000, (now + 1) as u64, now, 60, 30));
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
