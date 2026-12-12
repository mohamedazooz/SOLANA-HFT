use super::*;

pub(super) fn select_active_kamino_reserves(
    rpc_urls: &[String],
    reserves: &[LoanReserve],
    flash: &KaminoKlendAdapter,
) -> Result<HashMap<Pubkey, LoanReserve>, Box<dyn Error>> {
    // When multiple active Kamino reserves exist for one mint, prefer one
    // whose oracle price is usable at the configured age bound. Liquidity is
    // the tie-breaker, not a reason to select an unusable price snapshot.
    let max_price_age_secs = configured_price_age_seconds();
    let now_unix_secs = i64::try_from(now_unix_ns().0 / 1_000_000_000)?;
    let mut best: HashMap<Pubkey, (LoanReserve, u64, bool)> = HashMap::new();
    let mut inactive = 0usize;
    let mut decode_failed = 0usize;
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

            let price_fresh = reserve_price_is_fresh(
                state.market_price(),
                i64::try_from(state.liquidity.market_price_last_updated_ts).unwrap_or(0),
                now_unix_secs,
                max_price_age_secs,
            );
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
        "Kamino on-chain filter: active_mints={}, price_ready_mints={}, inactive_or_disabled={}, decode_failed={}, missing={}, rpc_batch_failed={}",
        best.len(), price_ready_mints, inactive, decode_failed, missing, batch_failed
    );
    if best.is_empty() {
        return Err(format!(
            "no flash-loanable Kamino reserves found across {} inventory entries",
            reserves.len()
        )
        .into());
    }

    Ok(best
        .into_iter()
        .map(|(mint, (reserve, _, _))| (mint, reserve))
        .collect())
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

    let max_price_age_secs = configured_price_age_seconds();
    let Some(max_age) = max_price_age_secs else {
        eprintln!("Kamino WSOL price oracle: MAX_PRICE_AGE_MS must be at least 1000ms");
        return Ok(None);
    };
    let now_unix_secs = i64::try_from(now_unix_ns().0 / 1_000_000_000)?;
    let keys = candidates
        .iter()
        .map(|reserve| reserve.key)
        .collect::<Vec<_>>();
    let view = fetch_snapshot_view(rpc_urls, &keys)?;
    view.coherent(0)?;

    let mut selected: Option<(Pubkey, i64)> = None;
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
        let updated = i64::try_from(state.liquidity.market_price_last_updated_ts).unwrap_or(0);
        if !reserve_price_is_fresh(state.market_price(), updated, now_unix_secs, Some(max_age)) {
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

fn configured_price_age_seconds() -> Option<u64> {
    let max_age_ms = match std::env::var("MAX_PRICE_AGE_MS") {
        Ok(value) => value.parse::<u64>().ok()?,
        Err(std::env::VarError::NotPresent) => 5_000,
        Err(_) => return None,
    };
    (max_age_ms >= 1_000).then_some(max_age_ms / 1_000)
}

fn reserve_price_is_fresh(
    price: u128,
    updated_at: i64,
    now: i64,
    max_age_secs: Option<u64>,
) -> bool {
    let Some(max_age_secs) = max_age_secs else {
        return false;
    };
    if price == 0 || updated_at <= 0 {
        return false;
    }
    let age_secs = now.saturating_sub(updated_at);
    age_secs >= 0 && u64::try_from(age_secs).is_ok_and(|age| age <= max_age_secs)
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
    use super::{reserve_candidate_is_better, reserve_price_is_fresh};

    #[test]
    fn reserve_price_freshness_rejects_missing_zero_stale_and_future_prices() {
        let now = 1_700_000_100;
        assert!(reserve_price_is_fresh(1_000, now - 30, now, Some(30)));
        assert!(!reserve_price_is_fresh(0, now - 1, now, Some(30)));
        assert!(!reserve_price_is_fresh(1_000, 0, now, Some(30)));
        assert!(!reserve_price_is_fresh(1_000, now - 31, now, Some(30)));
        assert!(!reserve_price_is_fresh(1_000, now + 1, now, Some(30)));
        assert!(!reserve_price_is_fresh(1_000, now, now, None));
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
