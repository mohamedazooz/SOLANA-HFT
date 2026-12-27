//! Closed-form optimal borrow size for an AMM-times-single-bin flash-loan
//! arbitrage loop (docs/11).
//!
//! Model: borrow `Δ` of the loan mint, sell it on a constant-product pool
//! (`x * y = k`) for the mid mint, then sell the mid mint into a single
//! DLMM bin priced at a fixed rate (constant sum, zero price impact inside
//! the bin), repaying `Δ * (1 + f_fl)` atomically.
//!
//! Profit (all raw integer units, fees as exact fractions):
//!
//! `Π(Δ) = [X_a·Δ·α / (Y_a + Δ·α)] · r_b·β − Δ·γ`
//!
//! with `α = 1 − f_a`, `β = 1 − f_b`, `γ = 1 + f_fl`, and `r_b` the bin's
//! output-per-input raw fraction. Setting `dΠ/dΔ = 0` gives the unconstrained
//! optimum
//!
//! `Δ*_unc = (sqrt(X_a·Y_a·α·r_b·β/γ) − Y_a) / α`.
//!
//! The single-bin cap is the loan size whose leg-A output exactly drains the
//! bin's output-side liquidity `B_out`:
//!
//! `Δ_drain = B_in·Y_a / (α·(X_a − B_in))`, with `B_in = B_out·dn·bf_d/(rn·bf_n)`
//! the (fee-adjusted, floored) input that extracts `B_out`.
//!
//! The executed size is `Δ*_final = min(Δ*_unc, Δ_drain)` (docs/11, the
//! single-bin cap). Beyond the cap the profit function becomes piecewise
//! across bins and is NOT unimodal; sizes there are explored by the bounded
//! numeric search in `optimizer`, never extrapolated from this closed form.
//!
//! This module is an advisory sizing hint, not a quote: every produced value
//! must still be evaluated through `evaluate_loop` (protocol-exact quotes)
//! before it can be executed. All arithmetic is checked integer math with
//! 256-bit intermediates; any overflow, zero denominator, or degenerate
//! input yields `None` and the caller falls back to the plain domain.

use arb_math::{
    isqrt_u256, mul_div_floor, mul_u256, u256_div_to_u256, u256_div_u128, u256_mul_u128, U256,
};

/// Exact rational number `num / den` with `0 <= num < den`, `den > 0`.
/// Used for fees and bin rates in raw token units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fraction {
    /// Numerator of the fraction, with `0 <= num < den`.
    pub num: u128,
    /// Denominator of the fraction, with `den > 0`.
    pub den: u128,
}

impl Fraction {
    /// Zero fraction (`0/1`).
    pub const ZERO: Fraction = Fraction { num: 0, den: 1 };

    /// Validated fraction: `den > 0` and `num < den`.
    pub fn new(num: u128, den: u128) -> Option<Fraction> {
        (den > 0 && num < den).then_some(Fraction { num, den })
    }

    /// `1 - f` as a fraction. The complement's numerator is `>= 1` because
    /// `num < den` is enforced, so dividing by it never divides by zero.
    pub fn complement(&self) -> Fraction {
        Fraction {
            num: self.den - self.num,
            den: self.den,
        }
    }
}

/// Constant-product leg (the AMM the loan is sold on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmmLeg {
    /// Input-side (loan-mint) reserve, raw units.
    pub reserve_in: u128,
    /// Output-side (mid-mint) reserve, raw units.
    pub reserve_out: u128,
    /// Input-side trading fee.
    pub fee: Fraction,
}

/// Single-bin leg (the DLMM bin the mid mint is sold into at a fixed price).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SingleBinLeg {
    /// Bin output-per-input rate as an exact raw fraction. For a DLMM bin
    /// priced `price` (Q64.64 Y-raw per X-raw) with the swap selling X, this
    /// is `(price, 2^64)`; selling Y it is `(2^64, price)`.
    pub rate: Fraction,
    /// Output-side liquidity of the bin, raw output-mint (loan-mint) units.
    pub bin_out: u128,
    /// Input-side bin fee (base + variable, read live from pool state).
    pub fee: Fraction,
}

/// Complete closed-form model of one loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SingleBinModel {
    /// Constant-product leg the loan is first sold on.
    pub amm: AmmLeg,
    /// Single DLMM bin the mid mint is then sold into.
    pub bin: SingleBinLeg,
    /// Flash-loan origination-fee fraction.
    pub flash_fee: Fraction,
}

/// Closed-form sizing result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SingleBinSizing {
    /// `Δ*_unc`: optimum of the continuous two-leg model, loan-mint raw units.
    pub optimal_unconstrained: u128,
    /// `Δ_drain`: loan size whose leg-A output exactly drains the bin. `None`
    /// when the bin's capacity exceeds anything leg A can produce (the AMM
    /// asymptote) or when it cannot be derived.
    pub drain_cap: Option<u128>,
    /// `Δ*_final = min(Δ*_unc, Δ_drain)`; zero is never returned (a model
    /// with no profitable size yields `None` from the solver).
    pub optimal_final: u128,
}

/// Solve the closed-form model. Returns `None` when any input is degenerate,
/// any intermediate overflows, or the model has no profitable size
/// (`sqrt(...) <= Y_a`, i.e. the fee-adjusted bin rate does not beat the
/// AMM's spot price in the loop's direction).
pub fn optimal_single_bin_borrow(model: &SingleBinModel) -> Option<SingleBinSizing> {
    if model.amm.reserve_in == 0
        || model.amm.reserve_out == 0
        || model.bin.rate.num == 0
        || model.bin.rate.den == 0
    {
        return None;
    }

    let alpha = model.amm.fee.complement();
    let beta = model.bin.fee.complement();
    // gamma = 1/(1 + f_fl) = ff_den / (ff_den + ff_num).
    let gamma = Fraction {
        num: model.flash_fee.den,
        den: model.flash_fee.den.checked_add(model.flash_fee.num)?,
    };

    // Radicand = X_a·Y_a·α·r_b·β/γ, accumulated as a 256-bit value.
    let mut t: U256 = mul_u256(model.amm.reserve_in, model.amm.reserve_out);
    t = u256_mul_u128(t, alpha.num).ok()?;
    t = u256_mul_u128(t, model.bin.rate.num).ok()?;
    t = u256_mul_u128(t, gamma.num).ok()?;
    t = u256_mul_u128(t, beta.num).ok()?;
    t = u256_div_to_u256(t, alpha.den).ok()?;
    t = u256_div_to_u256(t, model.bin.rate.den).ok()?;
    t = u256_div_to_u256(t, gamma.den).ok()?;
    t = u256_div_to_u256(t, beta.den).ok()?;

    let sqrt_term = isqrt_u256(t);
    if sqrt_term <= model.amm.reserve_out {
        return None;
    }
    let head = sqrt_term - model.amm.reserve_out;
    let optimal_unconstrained = mul_div_floor(head, alpha.den, alpha.num).ok()?;
    if optimal_unconstrained == 0 {
        return None;
    }

    let drain_cap = drain_cap(model, alpha);

    Some(SingleBinSizing {
        optimal_unconstrained,
        drain_cap,
        optimal_final: drain_cap
            .map(|cap| cap.min(optimal_unconstrained))
            .unwrap_or(optimal_unconstrained),
    })
}

/// Loan size whose leg-A mid output exactly drains the bin's output side.
///
/// `B_in` is the fee-adjusted input that extracts `B_out`, floored so the
/// cap can never exceed what the bin can absorb; the loan is then solved
/// from the AMM curve `Δm = X_a·Δ·α/(Y_a + Δ·α) = B_in`, floored again for a
/// conservative (never overshooting) cap. `None` when `B_in >= X_a`: the AMM
/// output asymptote is below the bin's capacity, so no finite loan drains it.
fn drain_cap(model: &SingleBinModel, alpha: Fraction) -> Option<u128> {
    if model.bin.bin_out == 0 || model.bin.rate.num == 0 {
        return None;
    }
    let beta = model.bin.fee.complement();
    // B_in = floor(floor(B_out·dn/rn)·bf_d/bf_n), floored twice: strictly a
    // lower bound of the true drain input.
    let t = mul_u256(model.bin.bin_out, model.bin.rate.den);
    let t = u256_div_to_u256(t, model.bin.rate.num).ok()?;
    let t = u256_mul_u128(t, beta.den).ok()?;
    let b_in = u256_div_u128(t, beta.num).ok()?;

    if b_in >= model.amm.reserve_in {
        return None;
    }
    let room = model.amm.reserve_in - b_in;
    // Δ_drain = floor(B_in·Y_a·αd / (room·αn)).
    let t = mul_u256(b_in, model.amm.reserve_out);
    let t = u256_mul_u128(t, alpha.den).ok()?;
    let t = u256_div_to_u256(t, room).ok()?;
    let cap = u256_div_u128(t, alpha.num).ok()?;
    (cap > 0).then_some(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amm(reserve_in: u128, reserve_out: u128, fee: Fraction) -> AmmLeg {
        AmmLeg {
            reserve_in,
            reserve_out,
            fee,
        }
    }

    fn bin(rate: (u128, u128), bin_out: u128, fee: Fraction) -> SingleBinLeg {
        SingleBinLeg {
            rate: Fraction {
                num: rate.0,
                den: rate.1,
            },
            bin_out,
            fee,
        }
    }

    /// Exact integer evaluation of the model's profit function at `delta`
    /// (floored at every step, mirroring on-chain rounding semantics):
    /// Δm = X_a·Δ·αn / (Y_a·αd + Δ·αn), gross = Δm·r·β, repay = Δ·γ.
    fn profit(model: &SingleBinModel, delta: u128) -> i128 {
        let alpha = model.amm.fee.complement();
        let beta = model.bin.fee.complement();
        let Some(num) = delta.checked_mul(alpha.num) else {
            return i128::MIN;
        };
        let Some(denom) = model
            .amm
            .reserve_out
            .checked_mul(alpha.den)
            .and_then(|d| d.checked_add(num))
        else {
            return i128::MIN;
        };
        let mid_out = mul_div_floor(model.amm.reserve_in, num, denom).unwrap_or(0);
        let gross = mul_div_floor(mid_out, model.bin.rate.num, model.bin.rate.den).unwrap_or(0);
        let gross = mul_div_floor(gross, beta.num, beta.den).unwrap_or(0);
        let repay = mul_div_floor(
            delta,
            model.flash_fee.den + model.flash_fee.num,
            model.flash_fee.den,
        )
        .unwrap_or(u128::MAX);
        i128::try_from(gross).unwrap_or(i128::MAX) - i128::try_from(repay).unwrap_or(i128::MAX)
    }

    fn brute_force_argmax(model: &SingleBinModel, up_to: u128) -> (u128, i128) {
        let mut best = (0u128, i128::MIN);
        for d in 1..=up_to {
            let p = profit(model, d);
            if p > best.1 {
                best = (d, p);
            }
        }
        best
    }

    #[test]
    fn zero_fee_hand_computation() {
        // X_a=1000, Y_a=500, r_b=1: sqrt(500000)=707, Δ*=207.
        let model = SingleBinModel {
            amm: amm(1000, 500, Fraction::ZERO),
            bin: bin((1, 1), 1_000_000, Fraction::ZERO),
            flash_fee: Fraction::ZERO,
        };
        let sizing = optimal_single_bin_borrow(&model).expect("profitable model");
        assert_eq!(sizing.optimal_unconstrained, 207);
        // bin_out far above the AMM asymptote: no drain cap.
        assert_eq!(sizing.drain_cap, None);
        assert_eq!(sizing.optimal_final, 207);

        // The floored profit function is flat near the continuous maximum
        // (plateau), so the brute-force argmax can sit anywhere in the
        // plateau; assert the closed form reaches its profit instead.
        let (_, best) = brute_force_argmax(&model, 1000);
        assert!(
            profit(&model, 207) >= best - 2,
            "closed form within 2 of brute force"
        );
    }

    #[test]
    fn fees_hand_computation() {
        // f_a = 1/10, f_fl = 1/100, f_b = 1/50, r_b = 1:
        // radicand = 500000·(9/10)·(100/101)·(49/50) = 436633 (floor),
        // sqrt = 660, Δ* = (660−500)·10/9 = 177 (floor).
        let model = SingleBinModel {
            amm: amm(1000, 500, Fraction::new(1, 10).unwrap()),
            bin: bin((1, 1), 1_000_000, Fraction::new(1, 50).unwrap()),
            flash_fee: Fraction::new(1, 100).unwrap(),
        };
        let sizing = optimal_single_bin_borrow(&model).expect("profitable model");
        assert_eq!(sizing.optimal_unconstrained, 177);

        let (_, best) = brute_force_argmax(&model, 1000);
        assert!(profit(&model, 177) >= best - 2);
    }

    #[test]
    fn drain_cap_binds_and_is_safe() {
        // bin_out = 10 -> B_in = 10, Δ_drain = 10·500/990 = 5 (floor).
        let model = SingleBinModel {
            amm: amm(1000, 500, Fraction::ZERO),
            bin: bin((1, 1), 10, Fraction::ZERO),
            flash_fee: Fraction::ZERO,
        };
        let sizing = optimal_single_bin_borrow(&model).expect("profitable model");
        assert_eq!(sizing.optimal_unconstrained, 207);
        assert_eq!(sizing.drain_cap, Some(5));
        assert_eq!(sizing.optimal_final, 5);

        // Safety: leg-A output at the cap must not exceed the bin capacity.
        let alpha = model.amm.fee.complement();
        let scaled_in = mul_div_floor(5, alpha.num, 1).unwrap();
        let denom = model.amm.reserve_out + scaled_in;
        let mid_out = mul_div_floor(model.amm.reserve_in, scaled_in, denom).unwrap();
        assert!(mid_out <= model.bin.bin_out);
    }

    #[test]
    fn drain_cap_with_bin_fee_stays_safe() {
        // bin rate 1 with 1% bin fee: B_in = 10·100/99 = 10 (floor of 10.10).
        let model = SingleBinModel {
            amm: amm(1000, 500, Fraction::ZERO),
            bin: bin((1, 1), 10, Fraction::new(1, 100).unwrap()),
            flash_fee: Fraction::ZERO,
        };
        let sizing = optimal_single_bin_borrow(&model).expect("profitable model");
        let cap = sizing.drain_cap.expect("cap");
        assert!(sizing.optimal_final <= cap);
        let alpha = model.amm.fee.complement();
        let scaled_in = mul_div_floor(cap, alpha.num, 1).unwrap();
        let denom = model.amm.reserve_out + scaled_in;
        let mid_out = mul_div_floor(model.amm.reserve_in, scaled_in, denom).unwrap();
        assert!(mid_out <= model.bin.bin_out, "mid_out {mid_out} > bin_out");
    }

    #[test]
    fn inverted_spread_yields_none() {
        // r_b = 1/3 << spot 2/1 in loop direction: no profitable size.
        let model = SingleBinModel {
            amm: amm(1000, 500, Fraction::ZERO),
            bin: bin((1, 3), 1_000_000, Fraction::ZERO),
            flash_fee: Fraction::ZERO,
        };
        assert_eq!(optimal_single_bin_borrow(&model), None);
    }

    #[test]
    fn fee_heavier_than_edge_yields_none() {
        // Bin rate exactly equals spot (radicand = Y_a^2): sqrt == Y_a -> None.
        let model = SingleBinModel {
            amm: amm(1000, 500, Fraction::ZERO),
            bin: bin((1, 2), 1_000_000, Fraction::ZERO),
            flash_fee: Fraction::ZERO,
        };
        assert_eq!(optimal_single_bin_borrow(&model), None);
    }

    #[test]
    fn degenerate_inputs_yield_none() {
        let base = SingleBinModel {
            amm: amm(1000, 500, Fraction::ZERO),
            bin: bin((1, 1), 1_000_000, Fraction::ZERO),
            flash_fee: Fraction::ZERO,
        };
        assert_eq!(
            optimal_single_bin_borrow(&SingleBinModel {
                amm: amm(0, 500, Fraction::ZERO),
                ..base
            }),
            None
        );
        assert_eq!(
            optimal_single_bin_borrow(&SingleBinModel {
                amm: amm(1000, 0, Fraction::ZERO),
                ..base
            }),
            None
        );
        assert_eq!(
            optimal_single_bin_borrow(&SingleBinModel {
                bin: bin((0, 1), 1_000_000, Fraction::ZERO),
                ..base
            }),
            None
        );
    }

    use proptest::prelude::*;

    fn arb_fee() -> impl Strategy<Value = Fraction> {
        prop_oneof![
            Just(Fraction::ZERO),
            (1u128..1000u128).prop_map(|d| Fraction {
                num: d / 10,
                den: d
            }),
        ]
    }

    proptest::proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn closed_form_matches_brute_force(
            l_a in 1u128..100_000,
            ratio in 1u128..10,
            r_choice in 0u8..4,
            fee_a in arb_fee(),
            fee_b in arb_fee(),
            fee_fl in arb_fee(),
        ) {
            let m_a = l_a * ratio;
            let rate = match r_choice {
                0 => (1, 1),
                1 => (2, 1),
                2 => (3, 2),
                _ => (1, 2),
            };
            let model = SingleBinModel {
                amm: amm(l_a, m_a, fee_a),
                bin: bin(rate, u128::MAX / 4, fee_b),
                flash_fee: fee_fl,
            };
            match optimal_single_bin_borrow(&model) {
                None => {}
                Some(sizing) => {
                    prop_assert!(sizing.optimal_final > 0);
                    prop_assert!(sizing.optimal_final <= sizing.optimal_unconstrained);
                    if let Some(cap) = sizing.drain_cap {
                        prop_assert_eq!(sizing.optimal_final, cap.min(sizing.optimal_unconstrained));
                    }
                    // Unconstrained optimum is within a small rounding slack of
                    // the brute-force argmax of the floored profit function
                    // (stepped `floor(mid_out) * rate` can jump up to 4 units at 2:1).
                    let (argmax, best) = brute_force_argmax(&model, 2000);
                    prop_assert!(
                        profit(&model, sizing.optimal_unconstrained) >= best - 4,
                        "Δ*={} argmax={} best={} profit(Δ*)={}",
                        sizing.optimal_unconstrained, argmax, best,
                        profit(&model, sizing.optimal_unconstrained)
                    );
                }
            }
        }

        #[test]
        fn drain_cap_never_overshoots_bin(
            l_a in 1u128..100_000,
            ratio in 1u128..10,
            bin_out in 1u128..50_000,
            fee_a in arb_fee(),
            fee_b in arb_fee(),
        ) {
            let model = SingleBinModel {
                amm: amm(l_a, l_a * ratio, fee_a),
                bin: bin((1, 1), bin_out, fee_b),
                flash_fee: Fraction::ZERO,
            };
            if let Some(sizing) = optimal_single_bin_borrow(&model) {
                if let Some(cap) = sizing.drain_cap {
                    let alpha = model.amm.fee.complement();
                    let scaled_in = mul_div_floor(cap, alpha.num, 1).unwrap_or(0);
                    let denom = model.amm.reserve_out.saturating_add(scaled_in).max(1);
                    let mid_out = mul_div_floor(model.amm.reserve_in, scaled_in, denom).unwrap_or(0);
                    prop_assert!(mid_out <= model.bin.bin_out, "cap {cap}: mid_out {mid_out} > bin_out");
                }
            }
        }
    }
}
