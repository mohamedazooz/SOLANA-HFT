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
    view: &SnapshotView,
    loop_def: &ArbLoop,
    mid_mint: Pubkey,
) -> Result<(ExternalCosts, bool), Box<dyn Error>> {
    const WSOL: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");
    let (base_fee_lamports, base_configured) = configured_lamports(
        "SCAN_BASE_FEE_LAMPORTS",
        arb_tx::BASE_FEE_LAMPORTS_PER_SIGNATURE,
    )?;
    let (priority_fee_lamports, priority_configured) =
        configured_lamports("SCAN_PRIORITY_FEE_LAMPORTS", 0)?;
    let (tip_lamports, tip_configured) = configured_lamports("SCAN_JITO_TIP_LAMPORTS", 0)?;

    let raw_per_lamport = if loop_def.loan_mint == WSOL {
        Some((1, 1))
    } else if mid_mint == WSOL {
        let dir_a =
            derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None).ok();
        let dir_b = derive_leg_direction(
            dex,
            &loop_def.pool_b,
            view,
            &mid_mint,
            Some(&loop_def.loan_mint),
        )
        .ok();
        match (dir_a, dir_b) {
            (Some(a), Some(b)) => {
                let rate_a = dex
                    .depth_profile(&loop_def.pool_a, view, a.swap_for_y)
                    .and_then(|d| d.rate());
                let rate_b = dex
                    .depth_profile(&loop_def.pool_b, view, b.swap_for_y)
                    .and_then(|d| d.rate());
                match (rate_a, rate_b) {
                    (Some((a_num, a_den)), Some(b_rate)) if a_num > 0 && a_den > 0 => {
                        let inverse_a = (a_den, a_num);
                        let conservative = if fraction_greater(inverse_a, b_rate) {
                            inverse_a
                        } else {
                            b_rate
                        };
                        reduce_fraction(conservative.0, conservative.1)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    } else {
        None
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
    Ok((costs, costs_complete))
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
    if a.1 == 0 || b.1 == 0 {
        return false;
    }
    match (a.0.checked_mul(b.1), b.0.checked_mul(a.1)) {
        (Some(left), Some(right)) => left > right,
        _ => false,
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
