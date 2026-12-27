//! Cross-DEX opportunity evaluation funnel (docs/12): four ordered, cheap
//! filters that reject a dead opportunity in microseconds instead of spending
//! simulation and execution budget on it.
//!
//! Stage 1 rejects on the fee-adjusted marginal spread before any sizing.
//! Stage 2 (optimal borrow size and ranking by absolute profit) lives in
//! `optimizer` and `single_bin`. Stage 3 prices the real per-transaction
//! costs, including a dynamic Jito tip as a fraction of gross profit. Stage 4
//! scores execution quality (landing probability) and turns net profit into
//! expected value `EV = P(land) x Pi_net` for ranking.
//!
//! Every function here is advisory or a sound-direction rejection:
//! - Stage 1 `Reject` is definitive only because the depth-profile marginal
//!   rates are fee-free upper bounds of the realized rates; if even the
//!   upper bound fails the fee-adjusted par threshold, no size is profitable.
//! - Stage 4 probabilities are a deterministic heuristic composite for
//!   ranking, never a measured probability; they never gate admission
//!   (docs/07 risk gate remains the only admission authority).

use crate::{derive_leg_direction, ArbLoop};
use arb_errors::{ArbError, ArbResult, MathError, RiskRejection};
use arb_math::{mul_div_ceil, mul_div_floor, mul_u256, u256_mul_u128};
use arb_protocol_interface::{DexAdapter, PoolMechanism};
use arb_types::SnapshotView;

/// Verdict of the stage-1 marginal spread filter (docs/12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpreadVerdict {
    /// Fee-adjusted marginal spread beats par: continue to sizing.
    Pass,
    /// Even with fee-free (upper-bound) marginal rates the loop cannot beat
    /// `1 + f_fl`: reject immediately, before any sizing or simulation.
    Reject,
    /// A required input (direction, depth rate) is unavailable: the filter
    /// cannot judge, so the caller proceeds to the exact evaluation.
    Unknown,
}

/// Combine forward (`pool_a -> pool_b`) and reverse (`pool_b -> pool_a`)
/// marginal spread verdicts for a deduplicated two-pool pair.
///
/// Rejects ONLY when both directions are mathematically rejected; if either
/// direction passes or is unknown, evaluation must proceed to exact quotes.
pub fn combine_bidirectional_marginal_verdicts(
    forward: SpreadVerdict,
    reverse: SpreadVerdict,
) -> SpreadVerdict {
    match (forward, reverse) {
        (SpreadVerdict::Pass, _) | (_, SpreadVerdict::Pass) => SpreadVerdict::Pass,
        (SpreadVerdict::Reject, SpreadVerdict::Reject) => SpreadVerdict::Reject,
        _ => SpreadVerdict::Unknown,
    }
}

/// Stage 1 (docs/12): fee-adjusted marginal price filter.
///
/// The loop sells the loan on pool A at marginal rate `r_a` (mid per loan)
/// and buys it back on pool B at `r_b` (loan per mid). One loan unit returns
/// `r_a * r_b` loan units at the margin; the loop is viable only if
///
/// `r_a * r_b * (1 + margin) > 1 + f_fl`.
///
/// `flash_fee` is the live origination-fee fraction from the flash source
/// (`Some((0, den))` = known zero fee; `None` = unavailable/unknown).
/// `margin_bps` is an optional extra safety buffer on the threshold. Any
/// unavailable input yields `Unknown`, never a guess.
pub fn marginal_spread_filter(
    loop_def: &ArbLoop,
    dex: &dyn DexAdapter,
    flash_fee: Option<(u64, u64)>,
    margin_bps: u16,
    view: &SnapshotView,
) -> SpreadVerdict {
    if margin_bps > 10_000 {
        return SpreadVerdict::Unknown;
    }
    let dir_a = match derive_leg_direction(dex, &loop_def.pool_a, view, &loop_def.loan_mint, None) {
        Ok(d) => d,
        Err(_) => return SpreadVerdict::Unknown,
    };
    if dir_a.output_mint == loop_def.loan_mint {
        return SpreadVerdict::Unknown;
    }
    let dir_b = match derive_leg_direction(
        dex,
        &loop_def.pool_b,
        view,
        &dir_a.output_mint,
        Some(&loop_def.loan_mint),
    ) {
        Ok(d) => d,
        Err(_) => return SpreadVerdict::Unknown,
    };
    let (Some(depth_a), Some(depth_b)) = (
        dex.depth_profile(&loop_def.pool_a, view, dir_a.swap_for_y),
        dex.depth_profile(&loop_def.pool_b, view, dir_b.swap_for_y),
    ) else {
        return SpreadVerdict::Unknown;
    };
    let (Some((ra_n, ra_d)), Some((rb_n, rb_d))) = (depth_a.rate(), depth_b.rate()) else {
        return SpreadVerdict::Unknown;
    };

    let (ffn, ffd) = match flash_fee {
        Some((n, d)) if d > 0 => (u128::from(n), u128::from(d)),
        Some(_) => return SpreadVerdict::Unknown,
        None => return SpreadVerdict::Unknown,
    };
    if ffn >= ffd {
        // A flash loan costing >= 100% can never be repaid profitably.
        return SpreadVerdict::Reject;
    }

    // Some adapters (notably Raydium CLMM) report a one-tick secant average
    // `(out_one_tick / in_one_tick)` rather than the instantaneous spot rate.
    // On a concave curve the secant strictly understates the spot rate by up
    // to `sqrt(1 + step_bps / 10_000) < 1 + (step_bps + 1) / 10_000`. Widen
    // `lhs` upward for any `ConcentratedTick` leg so `Reject` remains a sound
    // upper-bound proof and cannot falsely drop a small profitable swap.
    let mech_a = dex.mechanism(&loop_def.pool_a, view);
    let mech_b = dex.mechanism(&loop_def.pool_b, view);
    // DLMM's depth marginal rate includes the current volatility-dependent
    // fee. That fee is not a guaranteed lower bound for the fee at execution
    // (it can decay), so it cannot certify a safe rejection. Let exact quotes
    // decide until the adapter exposes a fee-free marginal upper bound.
    if matches!(mech_a, PoolMechanism::SingleBinLadder)
        || matches!(mech_b, PoolMechanism::SingleBinLadder)
    {
        return SpreadVerdict::Unknown;
    }
    let scale_for = |mech: PoolMechanism, step_bps: u16| -> Option<u128> {
        match mech {
            PoolMechanism::ConcentratedTick => {
                10_000u128.checked_add(u128::from(step_bps))?.checked_add(1)
            }
            _ => Some(10_000u128),
        }
    };
    let (Some(up_a), Some(up_b)) = (
        scale_for(mech_a, depth_a.step_bps),
        scale_for(mech_b, depth_b.step_bps),
    ) else {
        return SpreadVerdict::Unknown;
    };

    // Pass iff ra_n*rb_n*ffd*10_000*up_a*up_b > (ffd+ffn)*ra_d*rb_d*(10_000+margin)*10_000*10_000.
    // When both legs are non-CLMM (up_a == up_b == 10_000), omit the redundant factors to avoid
    // unnecessary U256 growth.
    let Some(sum) = ffd.checked_add(ffn) else {
        return SpreadVerdict::Unknown;
    };
    let Some(rhs_scale) = 10_000u128.checked_add(u128::from(margin_bps)) else {
        return SpreadVerdict::Unknown;
    };
    // Raw (un-widened) exact comparison:
    let raw_lhs = u256_mul_u128(mul_u256(ra_n, rb_n), ffd)
        .ok()
        .and_then(|v| u256_mul_u128(v, 10_000).ok());
    let raw_rhs = u256_mul_u128(mul_u256(sum, ra_d), rb_d)
        .ok()
        .and_then(|v| u256_mul_u128(v, rhs_scale).ok());
    let (Some(rl), Some(rr)) = (raw_lhs, raw_rhs) else {
        return SpreadVerdict::Unknown;
    };
    if (rl.hi, rl.lo) > (rr.hi, rr.lo) {
        return SpreadVerdict::Pass;
    }
    if up_a == 10_000 && up_b == 10_000 {
        return SpreadVerdict::Reject;
    }
    // Widen `lhs` upward for any `ConcentratedTick` leg: if the widened upper
    // bound clears the threshold while the raw secant did not, return `Unknown`
    // (never `Pass`, never a false-negative `Reject`) so exact quotes decide.
    let wide_lhs = u256_mul_u128(rl, up_a)
        .ok()
        .and_then(|v| u256_mul_u128(v, up_b).ok());
    let wide_rhs = u256_mul_u128(rr, 10_000)
        .ok()
        .and_then(|v| u256_mul_u128(v, 10_000).ok());
    match (wide_lhs, wide_rhs) {
        (Some(wl), Some(wr)) if (wl.hi, wl.lo) > (wr.hi, wr.lo) => SpreadVerdict::Unknown,
        (Some(_), Some(_)) => SpreadVerdict::Reject,
        _ => SpreadVerdict::Unknown,
    }
}

/// Stage 3 (docs/12): dynamic Jito tip as a fraction of gross profit.
///
/// `tip = min(max_tip_lamports, floor(gross_in_lamports * bps / 10_000))`
/// where `gross_in_lamports = floor(gross_raw * den / num)` from the
/// `raw_per_lamport = num / den` valuation. A losing plan pays no tip; a
/// profitable plan whose lamport valuation is missing is a typed rejection
/// (a cost that cannot be valued is never omitted, docs/07).
pub fn dynamic_tip_lamports(
    gross_profit_raw: i128,
    tip_profit_bps: u16,
    raw_per_lamport: Option<(u64, u64)>,
    max_tip_lamports: u64,
) -> ArbResult<u64> {
    if tip_profit_bps == 0 || gross_profit_raw <= 0 {
        return Ok(0);
    }
    if tip_profit_bps > 10_000 {
        return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(format!(
            "tip_profit_bps {tip_profit_bps} exceeds 10_000"
        ))));
    }
    let Some((num, den)) = raw_per_lamport else {
        return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
            "gross profit {gross_profit_raw} raw cannot be valued in lamports: no price provided"
                .into(),
        )));
    };
    if num == 0 || den == 0 {
        return Err(ArbError::Risk(RiskRejection::UnknownFeeInput(
            "lamport valuation is degenerate".into(),
        )));
    }
    let gross = u128::try_from(gross_profit_raw).map_err(|_| MathError::NotU64)?;
    let gross_lamports = mul_div_floor(gross, u128::from(den), u128::from(num))?;
    let tip = mul_div_floor(gross_lamports, u128::from(tip_profit_bps), 10_000)?;
    let tip = u64::try_from(tip).map_err(|_| MathError::NotU64)?;
    Ok(tip.min(max_tip_lamports))
}

/// Stage 4 (docs/12): deterministic execution-quality factors. Each factor
/// degrades monotonically and becomes an exact fraction in `[0, 1]`;
/// `landing_probability` is their exact product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandingFactors {
    /// Auxiliary accounts the plan's legs traverse (bin arrays / tick
    /// arrays): a compute-unit and state-skew proxy.
    pub traversed_aux_accounts: usize,
    /// Upper bound the risk configuration allows per plan.
    pub max_aux_accounts: usize,
    /// Age of the plan's view relative to the head slot.
    pub staleness_slots: u64,
    /// Staleness bound the risk configuration allows.
    pub max_staleness_slots: u64,
    /// Pair contention level in bps (0 = uncontended, 10_000 = maximal),
    /// supplied by the caller's own contention telemetry, never guessed.
    pub contention_bps: u16,
}

impl LandingFactors {
    /// Exact `P(land)` composite as `num / den` in `[0, 1]`:
    /// freshness x account headroom x non-contention. `None` on degenerate
    /// bounds (zero maxima) or an invalid contention level.
    pub fn landing_probability(&self) -> Option<(u128, u128)> {
        if self.max_staleness_slots == 0 || self.max_aux_accounts == 0 {
            return None;
        }
        if self.contention_bps > 10_000 {
            return None;
        }
        if self.staleness_slots >= self.max_staleness_slots
            || self.traversed_aux_accounts >= self.max_aux_accounts
        {
            return Some((0, 1));
        }
        let fresh = (
            u128::from(self.max_staleness_slots - self.staleness_slots),
            u128::from(self.max_staleness_slots),
        );
        let headroom = (
            u128::try_from(self.max_aux_accounts - self.traversed_aux_accounts).ok()?,
            u128::try_from(self.max_aux_accounts).ok()?,
        );
        let hot = (u128::from(10_000 - self.contention_bps), 10_000);
        let num = fresh.0.checked_mul(headroom.0)?.checked_mul(hot.0)?;
        let den = fresh.1.checked_mul(headroom.1)?.checked_mul(hot.1)?;
        let g = gcd(num, den);
        Some((num / g, den / g))
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// Stage 4 (docs/12): `EV = P(land) x Pi_net`, rounded down, sign-preserving.
/// `None` for an invalid probability or an EV outside `i128`.
pub fn expected_value(net_profit_raw: i128, probability: (u128, u128)) -> Option<i128> {
    let (p_num, p_den) = probability;
    if p_den == 0 || p_num > p_den {
        return None;
    }
    if p_num == 0 || net_profit_raw == 0 {
        return Some(0);
    }

    let negative = net_profit_raw < 0;
    // floor(-x) = -ceil(x): flooring the magnitude would move negative EV
    // toward zero and make losing opportunities appear less costly.
    let magnitude = if negative {
        mul_div_ceil(net_profit_raw.unsigned_abs(), p_num, p_den).ok()?
    } else {
        mul_div_floor(net_profit_raw.unsigned_abs(), p_num, p_den).ok()?
    };

    if negative {
        let min_magnitude = i128::MAX as u128 + 1;
        if magnitude == min_magnitude {
            Some(i128::MIN)
        } else {
            Some(-i128::try_from(magnitude).ok()?)
        }
    } else {
        Some(i128::try_from(magnitude).ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_protocol_interface::{PoolDepth, ProtocolQuote};
    use arb_types::SwapForY;
    use solana_pubkey::Pubkey;
    use std::collections::HashMap;

    struct DepthOnlyAdapter {
        program: Pubkey,
        x_mint: Pubkey,
        y_mint: Pubkey,
        rate_x_to_y: (u128, u128),
        rate_y_to_x: (u128, u128),
    }

    impl DexAdapter for DepthOnlyAdapter {
        fn program_id(&self) -> Pubkey {
            self.program
        }

        fn pool_mints(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
        ) -> arb_errors::ArbResult<arb_types::TokenPair> {
            Ok(arb_types::TokenPair::new(self.x_mint, self.y_mint))
        }

        fn mint_identity(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _mint: &Pubkey,
        ) -> arb_errors::ArbResult<arb_protocol_interface::MintIdentity> {
            Ok(arb_protocol_interface::MintIdentity {
                token_program: Pubkey::default(),
                decimals: 9,
            })
        }

        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> arb_errors::ArbResult<arb_protocol_interface::DiscoveredKeys> {
            Ok(arb_protocol_interface::DiscoveredKeys {
                required: Vec::new(),
                optional: Vec::new(),
            })
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> arb_errors::ArbResult<ProtocolQuote> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }

        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> arb_errors::ArbResult<solana_instruction::Instruction> {
            Err(arb_errors::ArbError::Protocol("unused".into()))
        }

        fn depth_profile(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            swap_for_y: SwapForY,
        ) -> Option<PoolDepth> {
            let (num, den) = if swap_for_y.0 {
                self.rate_x_to_y
            } else {
                self.rate_y_to_x
            };
            Some(PoolDepth {
                absorbable_input: 1_000_000,
                marginal_rate: (num, den),
                first_step_depth: 1_000,
                step_bps: 10,
            })
        }
    }

    fn view() -> SnapshotView {
        let clock = arb_types::ClockContext {
            slot: arb_types::Slot(1),
            epoch: 0,
            unix_timestamp: 0,
        };
        SnapshotView::new(clock, HashMap::new())
    }

    fn adapter(rate_x_to_y: (u128, u128), rate_y_to_x: (u128, u128)) -> DepthOnlyAdapter {
        DepthOnlyAdapter {
            program: Pubkey::new_from_array([1u8; 32]),
            x_mint: Pubkey::new_from_array([9u8; 32]),
            y_mint: Pubkey::new_from_array([8u8; 32]),
            rate_x_to_y,
            rate_y_to_x,
        }
    }

    fn mints(adapter: &DepthOnlyAdapter) -> (Pubkey, Pubkey) {
        (adapter.x_mint, adapter.y_mint)
    }

    #[test]
    fn spread_filter_passes_profitable_direction() {
        let dex = adapter((1, 2), (5, 1)); // r_a = 1/2 mid/loan, r_b = 5/1 loan/mid
        let (x, _y) = mints(&dex);
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: x,
            pool_a: Pubkey::new_unique(),
            pool_b: Pubkey::new_unique(),
        };
        let v = marginal_spread_filter(&loop_def, &dex, Some((0, 1)), 0, &view());
        assert_eq!(v, SpreadVerdict::Pass);
    }

    #[test]
    fn spread_filter_rejects_par_or_worse() {
        // r_a * r_b = 1 exactly: par, no spread.
        let dex = adapter((1, 2), (2, 1));
        let (x, _y) = mints(&dex);
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: x,
            pool_a: Pubkey::new_unique(),
            pool_b: Pubkey::new_unique(),
        };
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((0, 1)), 0, &view()),
            SpreadVerdict::Reject
        );
        // Slightly profitable free-loan spread, killed by a 1% flash fee
        // (r_a*r_b = 1.005 < 1.01).
        let dex = adapter((201, 200), (200, 200));
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((1, 100)), 0, &view()),
            SpreadVerdict::Reject
        );
        // Same spread survives with a known zero-fee loan.
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((0, 1)), 0, &view()),
            SpreadVerdict::Pass
        );
    }

    #[test]
    fn spread_filter_margin_and_unknown_paths() {
        // r_a*r_b = 1.005 beats 1 + 1e-5 margin.
        let dex = adapter((201, 200), (200, 200));
        let (x, _y) = mints(&dex);
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: x,
            pool_a: Pubkey::new_unique(),
            pool_b: Pubkey::new_unique(),
        };
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((0, 1)), 1, &view()),
            SpreadVerdict::Pass
        );
        // Unknown rate -> Unknown, never a guess.
        let dex = adapter((0, 0), (2, 1));
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((0, 1)), 0, &view()),
            SpreadVerdict::Unknown
        );
        // Invalid flash fee denominator -> Unknown.
        let dex = adapter((201, 200), (200, 200));
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((1, 0)), 0, &view()),
            SpreadVerdict::Unknown
        );
        // An unavailable reserve fee is not a zero-fee loan.
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, None, 0, &view()),
            SpreadVerdict::Unknown
        );
    }

    #[test]
    fn dynamic_tip_matches_hand_computation() {
        // raw_per_lamport = 100 raw per lamport (num=100, den=1):
        // gross 10_000 raw = 100 lamports; 50% tip = 50 lamports.
        assert_eq!(
            dynamic_tip_lamports(10_000, 5_000, Some((100, 1)), u64::MAX).unwrap(),
            50
        );
        // Cap applies: 85% of 1_000_000 lamports gross, capped at 100.
        assert_eq!(
            dynamic_tip_lamports(100_000_000, 8_500, Some((100, 1)), 100).unwrap(),
            100
        );
        // Losing plan pays nothing.
        assert_eq!(
            dynamic_tip_lamports(-5, 5_000, Some((100, 1)), 100).unwrap(),
            0
        );
        assert_eq!(
            dynamic_tip_lamports(10_000, 0, Some((100, 1)), 100).unwrap(),
            0
        );
        // Unvaluable gross profit is a typed rejection, never omission.
        assert!(dynamic_tip_lamports(10_000, 5_000, None, 100).is_err());
        assert!(dynamic_tip_lamports(10_000, 20_000, Some((100, 1)), 100).is_err());
    }

    #[test]
    fn landing_probability_multiplies_exactly() {
        let f = LandingFactors {
            traversed_aux_accounts: 2,
            max_aux_accounts: 8,
            staleness_slots: 1,
            max_staleness_slots: 4,
            contention_bps: 2_000,
        };
        // (3/4) * (6/8) * (8000/10000) = 0.45 = 9/20 (reduced).
        assert_eq!(f.landing_probability(), Some((9, 20)));
        // Fully fresh, empty, uncontended = 1.
        let f = LandingFactors {
            traversed_aux_accounts: 0,
            max_aux_accounts: 8,
            staleness_slots: 0,
            max_staleness_slots: 4,
            contention_bps: 0,
        };
        assert_eq!(f.landing_probability(), Some((1, 1)));
        // Stale or over-bound plans land with probability zero.
        let f = LandingFactors {
            traversed_aux_accounts: 8,
            max_aux_accounts: 8,
            staleness_slots: 0,
            max_staleness_slots: 4,
            contention_bps: 0,
        };
        assert_eq!(f.landing_probability(), Some((0, 1)));
        // Degenerate bounds and invalid contention are unusable, not zero.
        let f = LandingFactors {
            traversed_aux_accounts: 0,
            max_aux_accounts: 0,
            staleness_slots: 0,
            max_staleness_slots: 4,
            contention_bps: 0,
        };
        assert_eq!(f.landing_probability(), None);
    }

    #[test]
    fn expected_value_is_floor_signed() {
        // P = 0.54, net = 1000 -> 540.
        assert_eq!(expected_value(1000, (54, 100)), Some(540));
        // Floor: P = 2/3, net = 100 -> 66.
        assert_eq!(expected_value(100, (2, 3)), Some(66));
        // Negative nets round down (away from zero): floor(-100 * 2/3) = -67.
        assert_eq!(expected_value(-100, (2, 3)), Some(-67));
        assert_eq!(expected_value(-1000, (54, 100)), Some(-540));
        // Preserve the full signed range, including i128::MIN.
        assert_eq!(expected_value(i128::MIN, (1, 1)), Some(i128::MIN));
        assert_eq!(expected_value(1000, (0, 1)), Some(0));
        assert_eq!(expected_value(1000, (1, 0)), None);
        assert_eq!(expected_value(1000, (2, 1)), None);
    }

    #[test]
    fn stage2_to_stage4_ranking_prefers_absolute_net_times_probability() {
        // Opportunity A: thin liquidity, huge spread, high contention.
        let ev_a = expected_value(2_000, (20, 100)).unwrap();
        // Opportunity B: deep liquidity, thin spread, low contention.
        let ev_b = expected_value(75_000, (60, 100)).unwrap();
        assert!(ev_b > ev_a, "EV ranks absolute profit x probability");
    }

    #[test]
    fn spread_filter_widens_clmm_secant_to_prevent_false_negative() {
        struct ClmmSecantAdapter {
            program: Pubkey,
            x_mint: Pubkey,
            y_mint: Pubkey,
            secant_rate: (u128, u128),
            step_bps: u16,
            mechanism: PoolMechanism,
        }
        impl DexAdapter for ClmmSecantAdapter {
            fn program_id(&self) -> Pubkey {
                self.program
            }
            fn pool_mints(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
            ) -> arb_errors::ArbResult<arb_types::TokenPair> {
                Ok(arb_types::TokenPair::new(self.x_mint, self.y_mint))
            }
            fn mint_identity(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _mint: &Pubkey,
            ) -> arb_errors::ArbResult<arb_protocol_interface::MintIdentity> {
                Ok(arb_protocol_interface::MintIdentity {
                    token_program: Pubkey::default(),
                    decimals: 9,
                })
            }
            fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
                self.mechanism
            }
            fn discover_account_keys(
                &self,
                _pool: &Pubkey,
                _bootstrap: &SnapshotView,
                _swap_for_y: SwapForY,
            ) -> arb_errors::ArbResult<arb_protocol_interface::DiscoveredKeys> {
                Ok(arb_protocol_interface::DiscoveredKeys {
                    required: Vec::new(),
                    optional: Vec::new(),
                })
            }
            fn quote_exact_in(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _amount_in: u64,
                _swap_for_y: SwapForY,
            ) -> arb_errors::ArbResult<ProtocolQuote> {
                Err(arb_errors::ArbError::Protocol("unused".into()))
            }
            fn build_swap_instruction(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                _quote: &ProtocolQuote,
                _min_amount_out: u64,
                _user: &Pubkey,
                _user_token_in: &Pubkey,
                _user_token_out: &Pubkey,
            ) -> arb_errors::ArbResult<solana_instruction::Instruction> {
                Err(arb_errors::ArbError::Protocol("unused".into()))
            }
            fn depth_profile(
                &self,
                _pool: &Pubkey,
                _view: &SnapshotView,
                swap_for_y: SwapForY,
            ) -> Option<PoolDepth> {
                let rate = if swap_for_y.0 {
                    self.secant_rate
                } else {
                    (10_000, 10_000)
                };
                Some(PoolDepth {
                    absorbable_input: 1_000_000,
                    marginal_rate: rate,
                    first_step_depth: 1_000,
                    step_bps: self.step_bps,
                })
            }
        }
        let x = Pubkey::new_from_array([9u8; 32]);
        let y = Pubkey::new_from_array([8u8; 32]);
        let loop_def = ArbLoop {
            flash_reserve: Pubkey::new_unique(),
            loan_mint: x,
            pool_a: Pubkey::new_unique(),
            pool_b: Pubkey::new_unique(),
        };
        // Secant product is 9_996/10_000 (-4 bps), but each tick is 10 bps wide,
        // so true spot rate at the start of the tick can be +6 bps profitable.
        let dex = ClmmSecantAdapter {
            program: Pubkey::new_from_array([1u8; 32]),
            x_mint: x,
            y_mint: y,
            secant_rate: (9_996, 10_000),
            step_bps: 10,
            mechanism: PoolMechanism::ConcentratedTick,
        };
        assert_eq!(
            marginal_spread_filter(&loop_def, &dex, Some((1, 10_000)), 0, &view()),
            SpreadVerdict::Unknown,
            "CLMM secant understatement must return Unknown rather than a false-negative Reject"
        );
        // Deeply negative spread (-500 bps) with 10 bps ticks must STILL reject.
        let hopeless = ClmmSecantAdapter {
            program: Pubkey::new_from_array([1u8; 32]),
            x_mint: x,
            y_mint: y,
            secant_rate: (9_500, 10_000),
            step_bps: 10,
            mechanism: PoolMechanism::ConcentratedTick,
        };
        assert_eq!(
            marginal_spread_filter(&loop_def, &hopeless, Some((1, 10_000)), 0, &view()),
            SpreadVerdict::Reject
        );
        // DLMM's current dynamic fee is not a lower bound for execution-time
        // fees; even a deeply negative current-fee hint must not reject early.
        let dlmm = ClmmSecantAdapter {
            program: Pubkey::new_from_array([1u8; 32]),
            x_mint: x,
            y_mint: y,
            secant_rate: (9_500, 10_000),
            step_bps: 0,
            mechanism: PoolMechanism::SingleBinLadder,
        };
        assert_eq!(
            marginal_spread_filter(&loop_def, &dlmm, Some((1, 10_000)), 0, &view()),
            SpreadVerdict::Unknown,
            "DLMM dynamic-fee depth hints cannot certify a rejection"
        );
    }

    #[test]
    fn bidirectional_marginal_verdict_never_rejects_when_reverse_is_viable() {
        assert_eq!(
            combine_bidirectional_marginal_verdicts(SpreadVerdict::Reject, SpreadVerdict::Pass),
            SpreadVerdict::Pass
        );
        assert_eq!(
            combine_bidirectional_marginal_verdicts(SpreadVerdict::Reject, SpreadVerdict::Unknown),
            SpreadVerdict::Unknown
        );
        assert_eq!(
            combine_bidirectional_marginal_verdicts(SpreadVerdict::Pass, SpreadVerdict::Reject),
            SpreadVerdict::Pass
        );
        assert_eq!(
            combine_bidirectional_marginal_verdicts(SpreadVerdict::Reject, SpreadVerdict::Reject),
            SpreadVerdict::Reject
        );
    }
}
