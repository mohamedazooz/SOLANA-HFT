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

pub(super) fn external_costs(
    dex: &dyn DexAdapter,
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    loop_def: &ArbLoop,
    mid_mint: Pubkey,
    wsol_reserve: Option<Pubkey>,
) -> Result<(ExternalCosts, bool, &'static str), Box<dyn Error>> {
    let (base_fee_lamports, base_configured) = configured_lamports(
        "SCAN_BASE_FEE_LAMPORTS",
        arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
    )?;
    let (priority_fee_lamports, priority_configured) =
        configured_lamports("SCAN_PRIORITY_FEE_LAMPORTS", 0)?;
    let (tip_lamports, tip_configured) = configured_lamports("SCAN_JITO_TIP_LAMPORTS", 0)?;

    // WSOL is the exact identity even if an unrelated ENV ratio is present.
    let configured_ratio = if loop_def.loan_mint == WSOL_MINT {
        None
    } else {
        configured_loan_mint_ratio(loop_def.loan_mint)?
    };
    let identity_or_configured = wsol_identity_ratio(loop_def.loan_mint, configured_ratio);
    let (raw_per_lamport, valuation_source) = if loop_def.loan_mint == WSOL_MINT {
        (identity_or_configured, "wsol-identity")
    } else if let Some(ratio) = identity_or_configured {
        (Some(ratio), "configured-env")
    } else if let Some(wsol_reserve) = wsol_reserve {
        // Prefer the existing Kamino reserve-price oracle. Both reserve
        // snapshots are part of this exact quote slot; stale/invalid prices
        // leave valuation unavailable rather than silently using a DEX spot.
        let ratio = kamino_snapshot_ratio(flash, view, wsol_reserve, loop_def.flash_reserve)?;
        match ratio {
            Some(ratio) => (Some(ratio), "kamino-reserve"),
            None => (None, "kamino-reserve-unavailable"),
        }
    } else if mid_mint == WSOL_MINT {
        match infer_non_wsol_ratio(dex, view, loop_def, mid_mint) {
            Some(ratio) => (Some(ratio), "route-wsol-bridge"),
            None => (None, "route-wsol-bridge-unavailable"),
        }
    } else {
        (None, "unavailable")
    };

    let costs = ExternalCosts {
        network_fee_lamports: base_fee_lamports,
        priority_fee_lamports,
        tip_lamports,
        raw_per_lamport,
    };
    let conversion_complete = costs.total_lamports()? == 0 || costs.raw_per_lamport.is_some();
    let costs_complete =
        base_configured && priority_configured && tip_configured && conversion_complete;
    Ok((costs, costs_complete, valuation_source))
}

fn kamino_snapshot_ratio(
    flash: &KaminoKlendAdapter,
    view: &SnapshotView,
    wsol_reserve: Pubkey,
    loan_reserve: Pubkey,
) -> Result<Option<(u64, u64)>, Box<dyn Error>> {
    let Some(wsol_snapshot) = view.get(&wsol_reserve) else {
        return Ok(None);
    };
    let Some(loan_snapshot) = view.get(&loan_reserve) else {
        return Ok(None);
    };
    let Ok(wsol_state) = flash.decode_reserve(wsol_snapshot) else {
        return Ok(None);
    };
    let Ok(loan_state) = flash.decode_reserve(loan_snapshot) else {
        return Ok(None);
    };
    let (max_price_age_ms, _) = configured_lamports("MAX_PRICE_AGE_MS", 5_000)?;
    let Some(max_price_age_secs) = max_price_age_seconds(max_price_age_ms) else {
        // The reserve timestamp has second precision. A zero/sub-second
        // bound cannot be enforced safely, so do not accept the oracle price.
        return Ok(None);
    };
    let now_unix_secs = i64::try_from(now_unix_ns().0 / 1_000_000_000)?;
    Ok(raw_units_per_lamport(&wsol_state, &loan_state, now_unix_secs, max_price_age_secs).ok())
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
}
