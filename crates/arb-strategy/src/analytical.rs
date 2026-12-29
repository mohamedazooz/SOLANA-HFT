//! One-shot analytical loan sizing over piecewise rational AMM curves.
//!
//! Every hop exposes a monotone, concave curve segment. The optimizer composes
//! those segments as Mobius transforms, partitions the loan-input domain at the
//! exact preimages of pool boundaries, and solves the derivative equation.
//! A two-hop linear-then-hyperbolic route can take the allocation-free
//! marginal stepper instead. Either way the selected amount is quoted once
//! by the normal protocol path before admission.

use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{
    AnalyticCurveProfile, AnalyticCurveSegment, DexAdapter, FlashLoanSource,
};
use arb_types::{SnapshotView, SwapForY};
use num_bigint::BigInt;
use num_integer::Integer;
use num_rational::BigRational;
use num_traits::{One, ToPrimitive, Zero};
use solana_pubkey::Pubkey;
use std::collections::BTreeSet;

type Rat = BigRational;

#[derive(Debug, Clone, Copy)]
/// One hop of an analytical route: a pool and the direction swapped on it.
pub struct AnalyticalHop {
    /// Pool address modelled for this hop.
    pub pool: Pubkey,
    /// Direction swapped on `pool` (`X_TO_Y` or `Y_TO_X`).
    pub swap_for_y: SwapForY,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Analytical (continuous-model) sizing result for one route, before exact-quote validation.
pub struct AnalyticalSizing {
    /// Selected loan principal, in raw loan-mint units.
    pub loan_amount: u64,
    /// Model gross profit (final modelled output minus borrowed principal) at `loan_amount`, in raw loan-mint units.
    pub modeled_gross_profit_raw: i128,
    /// Model net profit at `loan_amount` in raw loan-mint units, after the flash fee, fixed external costs, and any modelled tip.
    pub modeled_net_profit_raw: i128,
    /// Number of composed curve segments in the continuous model that produced this sizing.
    pub curve_segments: usize,
    /// The continuous rational objective's maximum is proven over the
    /// requested risk domain or the fully modeled feasible-liquidity domain.
    /// This does not claim an exhaustive optimum over every integer rounding
    /// plateau; the selected amount is still validated by the exact quote.
    pub continuous_model_maximum_proven: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Policy turning modelled gross profit into a Jito tip, denominated in lamports.
pub struct ProfitSharePolicy {
    /// Share of gross profit paid as tip, in basis points of 10,000; values at or above 10,000 yield no modelled tip.
    pub profit_bps: u16,
    /// Profit-mint raw units per lamport as `(num, den)`, used to value the tip in the loan mint.
    pub raw_per_lamport: (u64, u64),
    /// Minimum tip (lamports) applied whenever the computed tip is non-zero.
    pub min_tip_lamports: u64,
    /// Maximum tip (lamports); the computed profit share is clamped to this cap.
    pub max_tip_lamports: u64,
}

/// All state and bounds required for one analytical route solve.
pub struct AnalyticalRouteRequest<'a> {
    /// Route hops in loan-flow order.
    pub hops: &'a [AnalyticalHop],
    /// Kamino reserve to borrow the loan mint from.
    pub flash_reserve: &'a Pubkey,
    /// Flash-loan source consulted for fee terms at each candidate size.
    pub flash_source: &'a dyn FlashLoanSource,
    /// DEX adapter providing exact quotes and curve segments for every hop.
    pub dex: &'a dyn DexAdapter,
    /// Consistent snapshot all quotes and curve segments are read from.
    pub view: &'a SnapshotView,
    /// Lower bound of the loan-size domain, in raw loan-mint units.
    pub min_loan_amount: u64,
    /// Upper bound of the loan-size domain, in raw loan-mint units.
    pub max_loan_amount: u64,
    /// Fixed external costs already converted to raw loan-mint units, subtracted from modelled net profit.
    pub fixed_external_cost_raw: u128,
    /// Optional profit-share tip policy; when set, the modelled tip is deducted from modelled net profit.
    pub tip_policy: Option<ProfitSharePolicy>,
}

#[derive(Clone)]
struct Mobius {
    a: Rat,
    b: Rat,
    c: Rat,
    d: Rat,
}

impl Mobius {
    fn identity() -> Self {
        Self {
            a: Rat::one(),
            b: Rat::zero(),
            c: Rat::zero(),
            d: Rat::one(),
        }
    }

    fn compose(&self, rhs: &Self) -> Self {
        // self(rhs(x))
        Self {
            a: &self.a * &rhs.a + &self.b * &rhs.c,
            b: &self.a * &rhs.b + &self.b * &rhs.d,
            c: &self.c * &rhs.a + &self.d * &rhs.c,
            d: &self.c * &rhs.b + &self.d * &rhs.d,
        }
    }

    fn evaluate(&self, x: &Rat) -> Option<Rat> {
        let denominator = &self.c * x + &self.d;
        if denominator <= Rat::zero() {
            return None;
        }
        Some((&self.a * x + &self.b) / denominator)
    }

    fn inverse_at(&self, y: &Rat) -> Option<Rat> {
        // x = (d*y - b) / (a - c*y)
        let denominator = &self.a - &self.c * y;
        if denominator.is_zero() {
            return None;
        }
        Some((&self.d * y - &self.b) / denominator)
    }

    fn determinant(&self) -> Rat {
        &self.a * &self.d - &self.b * &self.c
    }

    fn derivative(&self, x: &Rat) -> Option<Rat> {
        let denominator = &self.c * x + &self.d;
        if denominator <= Rat::zero() {
            return None;
        }
        Some(self.determinant() / (&denominator * &denominator))
    }
}

#[derive(Clone)]
struct RouteSegment {
    lower: Rat,
    upper: Rat,
    curve: Mobius,
}

fn integer(value: u128) -> Rat {
    Rat::from_integer(BigInt::from(value))
}

fn segment_curve(segment: &AnalyticCurveSegment) -> Option<Mobius> {
    if segment.marginal_rate_num == 0
        || segment.marginal_rate_den == 0
        || segment.input_capacity == 0
    {
        return None;
    }
    let x0 = integer(segment.input_start);
    let y0 = integer(segment.output_start);
    let p = Rat::new(
        BigInt::from(segment.marginal_rate_num),
        BigInt::from(segment.marginal_rate_den),
    );
    if segment.virtual_input_reserve_num == 0 {
        return Some(Mobius {
            a: p.clone(),
            b: y0 - &p * x0,
            c: Rat::zero(),
            d: Rat::one(),
        });
    }
    if segment.virtual_input_reserve_den == 0 {
        return None;
    }
    let reserve = Rat::new(
        BigInt::from(segment.virtual_input_reserve_num),
        BigInt::from(segment.virtual_input_reserve_den),
    );
    let r_minus_x = &reserve - &x0;
    let p_r = &p * &reserve;
    Some(Mobius {
        a: &y0 + &p_r,
        b: &y0 * &r_minus_x - &p_r * &x0,
        c: Rat::one(),
        d: r_minus_x,
    })
}

fn validate_profile(profile: &AnalyticCurveProfile, pool: &Pubkey) -> ArbResult<()> {
    if !profile.monotone_concave {
        return Err(ArbError::Optimizer(format!(
            "pool {pool}: adapter did not certify a monotone-concave analytical curve"
        )));
    }
    if profile.segments.is_empty() {
        return Err(ArbError::Optimizer(format!(
            "pool {pool}: no analytical curve segments in the coherent snapshot"
        )));
    }
    let mut expected_input = 0u128;
    let mut expected_output = 0u128;
    let mut previous_terminal_marginal: Option<Rat> = None;
    for (index, segment) in profile.segments.iter().enumerate() {
        // Tick/range adapters expose the exact continuous curve coefficients,
        // while their on-chain integer walkers floor outputs at each boundary.
        // Permit at most one raw output unit of endpoint-rounding difference;
        // larger discontinuities mean the profile is not quote-parity safe.
        if segment.input_start != expected_input
            || segment.output_start.abs_diff(expected_output) > 1
        {
            return Err(ArbError::Optimizer(format!(
                "pool {pool}: analytical curve gap/overlap at segment {index}"
            )));
        }
        if segment.input_capacity == 0 || segment.marginal_rate_den == 0 {
            return Err(ArbError::Optimizer(format!(
                "pool {pool}: invalid analytical segment {index}"
            )));
        }
        let curve = segment_curve(segment).ok_or_else(|| {
            ArbError::Optimizer(format!(
                "pool {pool}: invalid analytical coefficients at segment {index}"
            ))
        })?;
        let marginal = Rat::new(
            BigInt::from(segment.marginal_rate_num),
            BigInt::from(segment.marginal_rate_den),
        );
        let start_derivative =
            curve
                .derivative(&integer(segment.input_start))
                .ok_or_else(|| {
                    ArbError::Optimizer(format!(
                        "pool {pool}: invalid segment-start derivative at segment {index}"
                    ))
                })?;
        if start_derivative != marginal {
            return Err(ArbError::Optimizer(format!(
                "pool {pool}: marginal rate does not match curve derivative at segment {index}"
            )));
        }
        if previous_terminal_marginal
            .as_ref()
            .is_some_and(|previous| marginal > *previous)
        {
            return Err(ArbError::Optimizer(format!(
                "pool {pool}: marginal output rate increases at analytical segment {index}"
            )));
        }

        let end_input = segment
            .input_start
            .checked_add(segment.input_capacity)
            .ok_or_else(|| ArbError::Optimizer(format!("pool {pool}: input boundary overflow")))?;
        let end_output = curve
            .evaluate(&integer(end_input))
            .ok_or_else(|| ArbError::Optimizer(format!("pool {pool}: invalid segment endpoint")))?;
        previous_terminal_marginal =
            Some(curve.derivative(&integer(end_input)).ok_or_else(|| {
                ArbError::Optimizer(format!("pool {pool}: invalid terminal segment derivative"))
            })?);
        expected_input = end_input;
        expected_output = floor_u128(&end_output)
            .filter(|output| *output <= u128::from(u64::MAX))
            .ok_or_else(|| {
                ArbError::Optimizer(format!(
                    "pool {pool}: segment output exceeds the u64 quote amount domain"
                ))
            })?;
    }
    Ok(())
}

fn floor_integer(value: &Rat) -> BigInt {
    value.numer().div_floor(value.denom())
}

fn ceil_integer(value: &Rat) -> BigInt {
    -(-value.numer()).div_floor(value.denom())
}

fn floor_u64(value: &Rat) -> Option<u64> {
    floor_integer(value).to_u64()
}

fn ceil_u64(value: &Rat) -> Option<u64> {
    ceil_integer(value).to_u64()
}

fn floor_u128(value: &Rat) -> Option<u128> {
    floor_integer(value).to_u128()
}

fn tip_lamports_for_gross(gross_profit_raw: i128, policy: ProfitSharePolicy) -> Option<u64> {
    if gross_profit_raw <= 0 || policy.profit_bps == 0 {
        return Some(0);
    }
    let (num, den) = policy.raw_per_lamport;
    if num == 0 || den == 0 || policy.profit_bps >= 10_000 {
        return None;
    }
    if policy.max_tip_lamports < policy.min_tip_lamports {
        return Some(0);
    }
    let gross = u128::try_from(gross_profit_raw).ok()?;
    let gross_lamports = arb_math::mul_div_floor(gross, u128::from(den), u128::from(num)).ok()?;
    let candidate =
        arb_math::mul_div_floor(gross_lamports, u128::from(policy.profit_bps), 10_000).ok()?;
    let candidate = u64::try_from(candidate.min(u128::from(policy.max_tip_lamports))).ok()?;
    if candidate == 0 {
        Some(0)
    } else {
        Some(candidate.max(policy.min_tip_lamports))
    }
}

fn tip_cost_raw(gross_profit_raw: i128, policy: Option<ProfitSharePolicy>) -> Option<u128> {
    let Some(policy) = policy else {
        return Some(0);
    };
    let tip_lamports = tip_lamports_for_gross(gross_profit_raw, policy)?;
    if tip_lamports == 0 {
        return Some(0);
    }
    arb_math::mul_div_ceil(
        u128::from(tip_lamports),
        u128::from(policy.raw_per_lamport.0),
        u128::from(policy.raw_per_lamport.1),
    )
    .ok()
}

fn minimum_gross_raw_for_tip(target_tip_lamports: u64, policy: ProfitSharePolicy) -> Option<Rat> {
    if target_tip_lamports == 0 || policy.profit_bps == 0 {
        return None;
    }
    let required_gross_lamports = ceil_integer(&Rat::new(
        BigInt::from(target_tip_lamports) * BigInt::from(10_000u32),
        BigInt::from(policy.profit_bps),
    ));
    let required_gross_raw = ceil_integer(&Rat::new(
        required_gross_lamports * BigInt::from(policy.raw_per_lamport.0),
        BigInt::from(policy.raw_per_lamport.1),
    ));
    Some(Rat::from_integer(required_gross_raw))
}

fn gross_profit_at(
    route: &RouteSegment,
    input: &Rat,
    fee_rate: &Rat,
    minimum_flash_fee: &Rat,
) -> Option<Rat> {
    let flash_fee = (fee_rate * input).max(minimum_flash_fee.clone());
    Some(route.curve.evaluate(input)? - input - flash_fee)
}

/// Select the active Kamino-style origination-fee regime at an input amount.
/// A zero proportional rate with a nonzero minimum remains a fixed-fee
/// regime; a zero minimum with a positive rate is proportional from the floor.
fn flash_fee_is_proportional(fee_rate: &Rat, minimum_flash_fee: &Rat, input: &Rat) -> bool {
    if fee_rate.is_zero() {
        return false;
    }
    if minimum_flash_fee.is_zero() {
        return true;
    }
    input >= &(minimum_flash_fee / fee_rate)
}

fn gross_threshold_roots(
    route: &RouteSegment,
    threshold: &Rat,
    repayment_slope: &Rat,
    fixed_flash_fee: &Rat,
) -> Vec<Rat> {
    let adjusted_threshold = threshold + fixed_flash_fee;
    let a = repayment_slope * &route.curve.c;
    let b =
        repayment_slope * &route.curve.d - &route.curve.a + &adjusted_threshold * &route.curve.c;
    let c = &adjusted_threshold * &route.curve.d - &route.curve.b;
    let mut roots = Vec::with_capacity(2);
    if a.is_zero() {
        if !b.is_zero() {
            let root = -c / b;
            if root >= route.lower && root <= route.upper {
                roots.push(root);
            }
        }
        return roots;
    }
    let discriminant = &b * &b - Rat::from_integer(BigInt::from(4)) * &a * &c;
    let Some(sqrt_discriminant) = sqrt_fixed(&discriminant) else {
        return roots;
    };
    let denominator = Rat::from_integer(BigInt::from(2)) * a;
    for numerator in [-&b - &sqrt_discriminant, -&b + &sqrt_discriminant] {
        let root = numerator / &denominator;
        if root >= route.lower && root <= route.upper {
            roots.push(root);
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

fn tip_policy_thresholds(policy: ProfitSharePolicy) -> Option<Vec<Rat>> {
    if policy.profit_bps >= 10_000
        || policy.raw_per_lamport.0 == 0
        || policy.raw_per_lamport.1 == 0
        || policy.max_tip_lamports < policy.min_tip_lamports
        || policy.max_tip_lamports == 0
    {
        return None;
    }
    let first = minimum_gross_raw_for_tip(1, policy)?;
    let minimum = minimum_gross_raw_for_tip(policy.min_tip_lamports.max(1), policy)?;
    let cap = minimum_gross_raw_for_tip(policy.max_tip_lamports, policy)?;
    let mut thresholds = vec![first, minimum, cap];
    thresholds.sort();
    thresholds.dedup();
    Some(thresholds)
}

fn sqrt_fixed(value: &Rat) -> Option<Rat> {
    if value < &Rat::zero() {
        return None;
    }
    let scale_bits = 256usize;
    let scale = BigInt::one() << scale_bits;
    let scaled_numerator = value.numer() * (&scale * &scale);
    let quotient = scaled_numerator / value.denom();
    if quotient < BigInt::zero() {
        return None;
    }
    let root = quotient.to_biguint()?.sqrt();
    Some(Rat::new(BigInt::from(root), scale))
}

fn candidate_amounts(route: &RouteSegment, repayment_slope: &Rat) -> Option<Vec<u64>> {
    let determinant = route.curve.determinant();
    if determinant <= Rat::zero() || route.curve.c < Rat::zero() {
        return None;
    }
    let mut candidates = BTreeSet::new();
    for boundary in [&route.lower, &route.upper] {
        if let Some(v) = floor_u64(boundary) {
            candidates.insert(v);
        }
        if let Some(v) = ceil_u64(boundary) {
            candidates.insert(v);
        }
    }

    if route.curve.c.is_zero() {
        let slope = route.curve.derivative(&route.lower)?;
        let optimum = if slope > *repayment_slope {
            &route.upper
        } else {
            &route.lower
        };
        if let Some(v) = floor_u64(optimum) {
            candidates.insert(v);
        }
        if let Some(v) = ceil_u64(optimum) {
            candidates.insert(v);
        }
    } else {
        // F'(x) = det / (c*x+d)^2. Solve F'(x) = repayment_slope
        // directly. sqrt is evaluated in integer Q128; no float enters sizing.
        let target = determinant / repayment_slope;
        let root_term = sqrt_fixed(&target)?;
        let root = (root_term - &route.curve.d) / &route.curve.c;
        let clipped = if root < route.lower {
            route.lower.clone()
        } else if root > route.upper {
            route.upper.clone()
        } else {
            root
        };
        if let Some(v) = floor_u64(&clipped) {
            candidates.insert(v);
        }
        if let Some(v) = ceil_u64(&clipped) {
            candidates.insert(v);
        }
    }
    Some(candidates.into_iter().collect())
}

fn profit_at(
    route: &RouteSegment,
    amount: u64,
    fee_rate: &Rat,
    minimum_flash_fee: &Rat,
    fixed_external_cost: &Rat,
    tip_policy: Option<ProfitSharePolicy>,
) -> Option<Rat> {
    let x = integer(u128::from(amount));
    if x < route.lower || x > route.upper {
        return None;
    }
    let gross_profit = gross_profit_at(route, &x, fee_rate, minimum_flash_fee)?;
    let gross_profit_raw = floor_integer(&gross_profit).to_i128()?;
    let tip_raw = integer(tip_cost_raw(gross_profit_raw, tip_policy)?);
    Some(gross_profit - fixed_external_cost - tip_raw)
}

enum MarginalFastPath {
    Ready(AnalyticalSizing),
    Fallback,
    Reject(ArbError),
}

fn segments_are_linear(segments: &[AnalyticCurveSegment]) -> bool {
    !segments.is_empty()
        && segments.iter().all(|segment| {
            segment.virtual_input_reserve_num == 0 && segment.virtual_input_reserve_den != 0
        })
}

fn segments_are_hyperbolic(segments: &[AnalyticCurveSegment]) -> bool {
    !segments.is_empty()
        && segments
            .iter()
            .all(|segment| segment.virtual_input_reserve_num != 0)
}

/// Stack solve for a certified linear leg followed by a hyperbolic leg.
/// Tip policies and every other shape stay on the rational solver.
struct FastPathArgs<'a> {
    dex: &'a dyn DexAdapter,
    view: &'a SnapshotView,
    hops: &'a [AnalyticalHop],
    min_loan_amount: u64,
    max_loan_amount: u64,
    fixed_external_cost_raw: u128,
    flash_fee_num: u64,
    flash_fee_den: u64,
    flash_fee_minimum: u64,
}

fn try_marginal_fast_path(args: FastPathArgs<'_>) -> MarginalFastPath {
    let FastPathArgs {
        dex,
        view,
        hops,
        min_loan_amount,
        max_loan_amount,
        fixed_external_cost_raw,
        flash_fee_num,
        flash_fee_den,
        flash_fee_minimum,
    } = args;
    let Some(first) = dex.analytic_curve_profile(&hops[0].pool, view, hops[0].swap_for_y) else {
        return MarginalFastPath::Fallback;
    };
    let Some(second) = dex.analytic_curve_profile(&hops[1].pool, view, hops[1].swap_for_y) else {
        return MarginalFastPath::Fallback;
    };
    if !segments_are_linear(&first.segments) || !segments_are_hyperbolic(&second.segments) {
        return MarginalFastPath::Fallback;
    }
    if let Err(err) = validate_profile(&first, &hops[0].pool) {
        return MarginalFastPath::Reject(err);
    }
    if let Err(err) = validate_profile(&second, &hops[1].pool) {
        return MarginalFastPath::Reject(err);
    }
    let Some(solved) =
        crate::marginal_stepper::solve_dlmm_clmm_route(crate::marginal_stepper::RouteSolve {
            linear: &first.segments,
            hyperbolic: &second.segments,
            min_loan: min_loan_amount,
            max_loan: max_loan_amount,
            fixed_external_cost_raw,
            flash_fee_num,
            flash_fee_den,
            flash_fee_minimum,
            profiles_complete: first.complete && second.complete,
        })
    else {
        return MarginalFastPath::Fallback;
    };
    MarginalFastPath::Ready(AnalyticalSizing {
        loan_amount: solved.loan_amount,
        modeled_gross_profit_raw: solved.modeled_gross_profit_raw,
        modeled_net_profit_raw: solved.modeled_net_profit_raw,
        curve_segments: solved.curve_segments,
        continuous_model_maximum_proven: solved.continuous_model_maximum_proven,
    })
}

/// Compose all pool segments and solve d(net profit)/d(loan) = 0. The route's
/// fixed network and priority costs are included in the objective. A dynamic
/// Jito profit-share is modeled as a bounded piecewise function of gross
/// profit. Flash-loan proportional and minimum fees must both be known.
pub fn optimize_analytical_route(
    request: AnalyticalRouteRequest<'_>,
) -> ArbResult<AnalyticalSizing> {
    optimize_analytical_route_inner(request, false)
}

/// Like [`optimize_analytical_route`], but returns the proven continuous
/// maximizer even when its modeled net profit is zero or negative. Fast
/// production sizing uses this so an unprofitable-but-coverable route still
/// resolves in one analytical solve plus exact-quote neighbors (legacy
/// least-bad diagnostic semantics), instead of falling back to a search.
pub fn optimize_analytical_route_best_effort(
    request: AnalyticalRouteRequest<'_>,
) -> ArbResult<AnalyticalSizing> {
    optimize_analytical_route_inner(request, true)
}

fn optimize_analytical_route_inner(
    request: AnalyticalRouteRequest<'_>,
    allow_unprofitable: bool,
) -> ArbResult<AnalyticalSizing> {
    let AnalyticalRouteRequest {
        hops,
        flash_reserve,
        flash_source,
        dex,
        view,
        min_loan_amount,
        max_loan_amount,
        fixed_external_cost_raw,
        tip_policy,
    } = request;
    if hops.len() < 2 || min_loan_amount == 0 || min_loan_amount > max_loan_amount {
        return Err(ArbError::Optimizer(
            "invalid analytical sizing route or bounds".into(),
        ));
    }
    let (flash_fee_num, flash_fee_den) = flash_source
        .flash_fee_fraction(flash_reserve, view)
        .ok_or_else(|| {
            ArbError::Optimizer("analytical sizing requires a known flash-loan fee fraction".into())
        })?;
    if flash_fee_den == 0 || flash_fee_num >= flash_fee_den {
        return Err(ArbError::Optimizer(
            "flash-loan fee fraction must be known and strictly below 100%".into(),
        ));
    }
    let reserve_max = flash_source
        .flash_loan_max_amount(flash_reserve, view)
        .ok_or_else(|| {
            ArbError::Optimizer(
                "flash-loan reserve liquidity cap is unavailable; refusing analytical sizing"
                    .into(),
            )
        })?;
    let max_loan_amount = max_loan_amount.min(reserve_max);
    if max_loan_amount < min_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "flash reserve liquidity {reserve_max} is below minimum loan amount {min_loan_amount}"
        )));
    }
    let fee_rate = Rat::new(BigInt::from(flash_fee_num), BigInt::from(flash_fee_den));
    let proportional_slope = Rat::one() + &fee_rate;
    let minimum_raw = flash_source
        .flash_fee_minimum_raw(flash_reserve, view)
        .ok_or_else(|| {
            ArbError::Optimizer(
                "flash-loan minimum fee is not known; refusing analytical sizing".into(),
            )
        })?;
    let minimum_flash_fee = integer(u128::from(minimum_raw));
    let fixed_external_cost = integer(fixed_external_cost_raw);
    let tip_thresholds = match tip_policy {
        Some(policy) if policy.profit_bps > 0 => {
            Some(tip_policy_thresholds(policy).ok_or_else(|| {
                ArbError::Optimizer("invalid dynamic Jito tip policy for analytical sizing".into())
            })?)
        }
        _ => None,
    };
    if tip_policy.is_none() && hops.len() == 2 {
        match try_marginal_fast_path(FastPathArgs {
            dex,
            view,
            hops,
            min_loan_amount,
            max_loan_amount,
            fixed_external_cost_raw,
            flash_fee_num,
            flash_fee_den,
            flash_fee_minimum: minimum_raw,
        }) {
            MarginalFastPath::Ready(sizing) => return Ok(sizing),
            MarginalFastPath::Reject(err) => return Err(err),
            MarginalFastPath::Fallback => {}
        }
    }
    let lower = integer(u128::from(min_loan_amount));
    let upper = integer(u128::from(max_loan_amount));
    let fee_floor_threshold = if minimum_flash_fee.is_zero() || fee_rate.is_zero() {
        None
    } else {
        Some(&minimum_flash_fee / &fee_rate)
    };
    let mut route_segments = vec![RouteSegment {
        lower: lower.clone(),
        upper: upper.clone(),
        curve: Mobius::identity(),
    }];
    let mut model_segments = 0usize;
    let mut all_profiles_complete = true;

    for hop in hops {
        let profile = dex
            .analytic_curve_profile(&hop.pool, view, hop.swap_for_y)
            .ok_or_else(|| {
                let reason = dex
                    .analytic_curve_profile_rejection_reason(&hop.pool, view, hop.swap_for_y)
                    .unwrap_or_else(|| {
                        "adapter returned no curve profile without a classified reason".into()
                    });
                ArbError::Optimizer(format!(
                    "pool {} has no exact analytical curve profile ({reason}); candidate probing is disabled",
                    hop.pool
                ))
            })?;
        validate_profile(&profile, &hop.pool)?;
        all_profiles_complete &= profile.complete;
        model_segments = model_segments.saturating_add(profile.segments.len());

        let mut next_segments = Vec::new();
        for route_segment in &route_segments {
            let current_lower = route_segment
                .curve
                .evaluate(&route_segment.lower)
                .ok_or_else(|| ArbError::Optimizer("invalid route lower transform".into()))?;
            let current_upper = route_segment
                .curve
                .evaluate(&route_segment.upper)
                .ok_or_else(|| ArbError::Optimizer("invalid route upper transform".into()))?;
            for segment in &profile.segments {
                let pool_lower = integer(segment.input_start);
                let pool_upper = integer(
                    segment
                        .input_start
                        .checked_add(segment.input_capacity)
                        .ok_or_else(|| {
                            ArbError::Optimizer("pool segment boundary overflow".into())
                        })?,
                );
                if current_upper < pool_lower || current_lower > pool_upper {
                    continue;
                }
                let lo = if current_lower >= pool_lower {
                    route_segment.lower.clone()
                } else {
                    route_segment
                        .curve
                        .inverse_at(&pool_lower)
                        .ok_or_else(|| {
                            ArbError::Optimizer(format!(
                                "pool {}: cannot map lower segment boundary to loan input",
                                hop.pool
                            ))
                        })?
                        .max(route_segment.lower.clone())
                };
                let hi = if current_upper <= pool_upper {
                    route_segment.upper.clone()
                } else {
                    route_segment
                        .curve
                        .inverse_at(&pool_upper)
                        .ok_or_else(|| {
                            ArbError::Optimizer(format!(
                                "pool {}: cannot map upper segment boundary to loan input",
                                hop.pool
                            ))
                        })?
                        .min(route_segment.upper.clone())
                };
                if hi < lo {
                    continue;
                }
                let pool_curve = segment_curve(segment).ok_or_else(|| {
                    ArbError::Optimizer("invalid analytical segment curve".into())
                })?;
                next_segments.push(RouteSegment {
                    lower: lo,
                    upper: hi,
                    curve: pool_curve.compose(&route_segment.curve),
                });
            }
        }
        if next_segments.is_empty() {
            return Err(ArbError::Optimizer(format!(
                "pool {} analytical segments do not cover the route input domain",
                hop.pool
            )));
        }
        if next_segments.len() > 16_384 {
            return Err(ArbError::Optimizer(
                "analytical route segment count exceeded the deterministic safety cap".into(),
            ));
        }
        route_segments = next_segments;
    }

    let covered_upper = route_segments
        .iter()
        .map(|s| s.upper.clone())
        .max()
        .ok_or_else(|| ArbError::Optimizer("empty composed analytical route".into()))?;
    // Complete profiles model the entire feasible liquidity of every hop.
    // Otherwise, the requested upper bound must be covered or the concave
    // terminal marginal must prove that no unseen continuation can improve
    // the continuous objective.
    let mut continuous_model_maximum_proven = all_profiles_complete || covered_upper >= upper;
    if covered_upper < upper && !all_profiles_complete {
        let last = route_segments
            .iter()
            .filter(|s| s.upper == covered_upper)
            .max_by(|a, b| a.lower.cmp(&b.lower))
            .ok_or_else(|| ArbError::Optimizer("missing final analytical segment".into()))?;
        let terminal_slope = last
            .curve
            .derivative(&covered_upper)
            .ok_or_else(|| ArbError::Optimizer("invalid terminal derivative".into()))?;
        let terminal_repayment_slope =
            if flash_fee_is_proportional(&fee_rate, &minimum_flash_fee, &covered_upper) {
                proportional_slope.clone()
            } else {
                Rat::one()
            };
        if terminal_slope > terminal_repayment_slope {
            if allow_unprofitable {
                // Best-effort advisory mode only: coverage ends while the
                // marginal profit is still rising, so the unseen continuation
                // may improve further — but the covered edge is still a
                // useful exact-quote seed. Return it explicitly unproven;
                // callers must not treat it as the continuous maximizer and
                // must re-score it with exact protocol quotes.
                let loan_amount = floor_u64(&covered_upper).ok_or_else(|| {
                    ArbError::Optimizer(
                        "partial analytical coverage edge is outside the u64 loan domain".into(),
                    )
                })?;
                if loan_amount < min_loan_amount || loan_amount > max_loan_amount {
                    return Err(ArbError::Optimizer(format!(
                        "analytical curve coverage ends at {loan_amount} while marginal profit is still positive, outside the risk bounds [{min_loan_amount}, {max_loan_amount}]; refusing a local optimum"
                    )));
                }
                let modeled_profit = profit_at(
                    last,
                    loan_amount,
                    &fee_rate,
                    &minimum_flash_fee,
                    &fixed_external_cost,
                    tip_policy,
                )
                .ok_or_else(|| {
                    ArbError::Optimizer(
                        "invalid modeled profit at partial analytical coverage edge".into(),
                    )
                })?;
                let modeled_gross_profit =
                    gross_profit_at(last, &covered_upper, &fee_rate, &minimum_flash_fee)
                        .ok_or_else(|| {
                            ArbError::Optimizer(
                                "invalid modeled gross profit at partial analytical coverage edge"
                                    .into(),
                            )
                        })?;
                return Ok(AnalyticalSizing {
                    loan_amount,
                    modeled_gross_profit_raw: floor_integer(&modeled_gross_profit)
                        .to_i128()
                        .ok_or_else(|| {
                            ArbError::Optimizer("modeled gross profit exceeds i128".into())
                        })?,
                    modeled_net_profit_raw: floor_integer(&modeled_profit).to_i128().ok_or_else(
                        || ArbError::Optimizer("modeled net profit exceeds i128".into()),
                    )?,
                    curve_segments: model_segments,
                    continuous_model_maximum_proven: false,
                });
            }
            return Err(ArbError::Optimizer(
                "analytical curve coverage ends while marginal profit is still positive; refusing a local optimum"
                    .into()
            ));
        }
        continuous_model_maximum_proven = true;
    }

    let mut best: Option<(u64, Rat)> = None;
    for route_segment in &route_segments {
        // Split the principal domain at the exact minimum-fee crossover.
        let mut flash_cuts =
            BTreeSet::from([route_segment.lower.clone(), route_segment.upper.clone()]);
        if let Some(threshold) = &fee_floor_threshold {
            if threshold > &route_segment.lower && threshold < &route_segment.upper {
                flash_cuts.insert(threshold.clone());
            }
        }
        let flash_cuts = flash_cuts.into_iter().collect::<Vec<_>>();
        let flash_windows = if flash_cuts.len() == 1 {
            vec![(flash_cuts[0].clone(), flash_cuts[0].clone())]
        } else {
            flash_cuts
                .windows(2)
                .map(|w| (w[0].clone(), w[1].clone()))
                .collect()
        };

        for (flash_lower, flash_upper) in flash_windows {
            if flash_upper < flash_lower {
                continue;
            }
            let flash_midpoint = (&flash_lower + &flash_upper) / Rat::from_integer(BigInt::from(2));
            let flash_is_proportional =
                flash_fee_is_proportional(&fee_rate, &minimum_flash_fee, &flash_midpoint);
            let repayment_slope = if flash_is_proportional {
                proportional_slope.clone()
            } else {
                Rat::one()
            };
            let fixed_flash_fee = if flash_is_proportional {
                Rat::zero()
            } else {
                minimum_flash_fee.clone()
            };

            // Jito activation, minimum-tip, and maximum-tip crossings are
            // roots of post-repayment gross profit, not pre-fee spread.
            let mut tip_cuts = BTreeSet::from([flash_lower.clone(), flash_upper.clone()]);
            if let Some(thresholds) = &tip_thresholds {
                for threshold in thresholds {
                    for root in gross_threshold_roots(
                        route_segment,
                        threshold,
                        &repayment_slope,
                        &fixed_flash_fee,
                    ) {
                        if root > flash_lower && root < flash_upper {
                            tip_cuts.insert(root);
                        }
                    }
                }
            }
            let tip_cuts = tip_cuts.into_iter().collect::<Vec<_>>();
            let tip_windows = if tip_cuts.len() == 1 {
                vec![(tip_cuts[0].clone(), tip_cuts[0].clone())]
            } else {
                tip_cuts
                    .windows(2)
                    .map(|w| (w[0].clone(), w[1].clone()))
                    .collect()
            };

            for (regime_lower, regime_upper) in tip_windows {
                if regime_upper < regime_lower {
                    continue;
                }
                // The Jito proportional branch multiplies post-repayment gross
                // profit by a positive constant. The floor/cap branches subtract
                // constants. Each branch therefore shares the repayment-adjusted
                // stationary root; the transition points above are compared
                // explicitly as interval boundaries.
                let bounded_segment = RouteSegment {
                    lower: regime_lower,
                    upper: regime_upper,
                    curve: route_segment.curve.clone(),
                };
                let amounts =
                    candidate_amounts(&bounded_segment, &repayment_slope).ok_or_else(|| {
                        ArbError::Optimizer("could not solve analytical derivative".into())
                    })?;
                for amount in amounts {
                    if amount < min_loan_amount || amount > max_loan_amount {
                        continue;
                    }
                    let Some(profit) = profit_at(
                        route_segment,
                        amount,
                        &fee_rate,
                        &minimum_flash_fee,
                        &fixed_external_cost,
                        tip_policy,
                    ) else {
                        continue;
                    };
                    if best.as_ref().is_none_or(|(_, old)| profit > *old) {
                        best = Some((amount, profit));
                    }
                }
            }
        }
    }
    if covered_upper < upper && !all_profiles_complete && tip_policy.is_some() {
        let last = route_segments
            .iter()
            .filter(|segment| segment.upper == covered_upper)
            .max_by(|a, b| a.lower.cmp(&b.lower))
            .ok_or_else(|| ArbError::Optimizer("missing terminal analytical segment".into()))?;
        let terminal_gross = gross_profit_at(last, &covered_upper, &fee_rate, &minimum_flash_fee)
            .ok_or_else(|| {
            ArbError::Optimizer("invalid terminal post-flash gross profit".into())
        })?;
        let no_tip_upper_bound = terminal_gross - &fixed_external_cost;
        if best
            .as_ref()
            .is_some_and(|(_, current_best)| no_tip_upper_bound > *current_best)
        {
            return Err(ArbError::Optimizer(
                "hydrated curve ends before the loan bound and unseen liquidity could still beat the best plan after Jito tip; refusing a local optimum"
                    .into(),
            ));
        }
        continuous_model_maximum_proven = true;
    }

    if !continuous_model_maximum_proven {
        return Err(ArbError::Optimizer(
            "analytical sizing could not prove a maximum over the requested or fully modeled feasible domain"
                .into(),
        ));
    }

    let Some((loan_amount, modeled_profit)) = best else {
        return Err(ArbError::Optimizer(format!(
            "analytical route has no feasible stationary/boundary candidate inside the risk bounds; min_loan_amount_raw={min_loan_amount}; max_loan_amount_raw={max_loan_amount}"
        )));
    };
    if modeled_profit <= Rat::zero() && !allow_unprofitable {
        let best_net_profit_floor_raw = floor_integer(&modeled_profit);
        return Err(ArbError::Optimizer(format!(
            "analytical route has no positive fee-adjusted profit inside the risk bounds; best_loan_amount_raw={loan_amount}; best_net_profit_floor_raw={best_net_profit_floor_raw}; best_net_profit_exact={}/{}; min_loan_amount_raw={min_loan_amount}; max_loan_amount_raw={max_loan_amount}; flash_fee_fraction={}/{}; flash_fee_minimum_raw={}; fixed_external_cost_raw={}",
            modeled_profit.numer(),
            modeled_profit.denom(),
            flash_fee_num,
            flash_fee_den,
            floor_integer(&minimum_flash_fee),
            floor_integer(&fixed_external_cost)
        )));
    }
    let modeled_net_profit_raw = floor_integer(&modeled_profit)
        .to_i128()
        .ok_or_else(|| ArbError::Optimizer("modeled net profit exceeds i128".into()))?;
    let selected_input = integer(u128::from(loan_amount));
    let selected_output = route_segments
        .iter()
        .find(|segment| selected_input >= segment.lower && selected_input <= segment.upper)
        .and_then(|segment| segment.curve.evaluate(&selected_input))
        .ok_or_else(|| {
            ArbError::Optimizer("selected analytical input is outside its route segment".into())
        })?;
    let selected_flash_fee = (&fee_rate * &selected_input).max(minimum_flash_fee.clone());
    let modeled_gross_profit_raw =
        floor_integer(&(selected_output - &selected_input - selected_flash_fee))
            .to_i128()
            .ok_or_else(|| ArbError::Optimizer("modeled gross profit exceeds i128".into()))?;
    Ok(AnalyticalSizing {
        loan_amount,
        modeled_gross_profit_raw,
        modeled_net_profit_raw,
        curve_segments: model_segments,
        continuous_model_maximum_proven,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cp_segment(reserve_in: u128, reserve_out: u128) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start: 0,
            output_start: 0,
            input_capacity: u128::MAX,
            marginal_rate_num: reserve_out,
            marginal_rate_den: reserve_in,
            virtual_input_reserve_num: reserve_in,
            virtual_input_reserve_den: 1,
        }
    }

    fn linear_segment(capacity: u128, rate_num: u128, rate_den: u128) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start: 0,
            output_start: 0,
            input_capacity: capacity,
            marginal_rate_num: rate_num,
            marginal_rate_den: rate_den,
            virtual_input_reserve_num: 0,
            virtual_input_reserve_den: 1,
        }
    }

    #[test]
    fn two_cpmm_composition_has_closed_form_optimum() {
        // The route's initial marginal price product is 2.0 * 0.6 = 1.2.
        // Composition has the form K*x/(M+N*x), with x* ~= 47.72.
        let first = segment_curve(&cp_segment(1_000, 2_000)).unwrap();
        let second = segment_curve(&cp_segment(2_000, 1_200)).unwrap();
        let composed = second.compose(&first);
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(10_000),
            curve: composed,
        };
        let gamma = Rat::one();
        let candidates = candidate_amounts(&route, &gamma).unwrap();
        let best = candidates
            .into_iter()
            .filter_map(|amount| {
                profit_at(
                    &route,
                    amount,
                    &Rat::zero(),
                    &Rat::zero(),
                    &Rat::zero(),
                    None,
                )
                .map(|p| (amount, p))
            })
            .max_by(|a, b| a.1.cmp(&b.1))
            .unwrap();
        assert!((47..=48).contains(&best.0), "amount={}", best.0);
    }

    #[test]
    fn linear_bin_input_boundary_maps_through_the_preceding_pool_curve() {
        let amm = segment_curve(&cp_segment(1_000, 2_000)).unwrap();
        let bin_a = segment_curve(&AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start: 0,
            output_start: 0,
            input_capacity: 500,
            marginal_rate_num: 2,
            marginal_rate_den: 1,
            virtual_input_reserve_num: 0,
            virtual_input_reserve_den: 1,
        })
        .unwrap();
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(100),
            curve: bin_a.compose(&amm),
        };
        // The bin's input capacity is 500 mid tokens. Map that boundary
        // through the *preceding* AMM curve before composing the bin output.
        // The composed route then returns 1,000 output tokens at that input.
        let boundary = amm.inverse_at(&integer(500)).unwrap();
        assert_eq!(floor_u64(&boundary), Some(333));
        let route_output = route.curve.evaluate(&boundary).unwrap();
        assert_eq!(floor_u64(&route_output), Some(1_000));
    }

    #[test]
    fn rational_sqrt_uses_fixed_integer_precision() {
        let root = sqrt_fixed(&Rat::new(BigInt::from(2), BigInt::from(1))).unwrap();
        assert!(root.clone() * root <= Rat::from_integer(BigInt::from(2)));
    }

    #[test]
    fn jito_tip_policy_models_minimum_proportional_and_capped_regimes() {
        let policy = ProfitSharePolicy {
            profit_bps: 5_000,
            raw_per_lamport: (1, 1),
            min_tip_lamports: 1_000,
            max_tip_lamports: 5_000,
        };
        assert_eq!(tip_lamports_for_gross(0, policy), Some(0));
        assert_eq!(tip_lamports_for_gross(500, policy), Some(1_000));
        assert_eq!(tip_lamports_for_gross(10_000, policy), Some(5_000));
        assert_eq!(tip_cost_raw(500, Some(policy)), Some(1_000));
        assert_eq!(tip_cost_raw(10_000, Some(policy)), Some(5_000));
        assert_eq!(
            floor_u64(&minimum_gross_raw_for_tip(1_000, policy).unwrap()),
            Some(2_000)
        );
        assert_eq!(
            floor_u64(&minimum_gross_raw_for_tip(5_000, policy).unwrap()),
            Some(10_000)
        );
    }

    #[test]
    fn proportional_jito_tip_does_not_move_the_stationary_principal() {
        let first = segment_curve(&cp_segment(1_000, 2_000)).unwrap();
        let second = segment_curve(&cp_segment(2_000, 1_200)).unwrap();
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(1_000),
            curve: second.compose(&first),
        };
        let flash_rate = Rat::new(BigInt::from(1), BigInt::from(10));
        let repayment_slope = &Rat::one() + &flash_rate;
        let alpha = Rat::new(BigInt::from(5_000), BigInt::from(10_000));

        // N(A) = (1-alpha) * G(A), where
        // G(A) = F(A) - A - flash_fee(A). Multiplication by a positive
        // constant changes the EV level, but not the derivative root.
        let no_tip = candidate_amounts(&route, &repayment_slope).unwrap();
        let proportional_tip = candidate_amounts(&route, &repayment_slope).unwrap();
        let best = |amounts: Vec<u64>, scale: &Rat| {
            amounts
                .into_iter()
                .max_by(|left, right| {
                    let left_x = integer(u128::from(*left));
                    let right_x = integer(u128::from(*right));
                    let left_flash = &flash_rate * &left_x;
                    let right_flash = &flash_rate * &right_x;
                    let left_profit =
                        (route.curve.evaluate(&left_x).unwrap() - &left_x - left_flash) * scale;
                    let right_profit =
                        (route.curve.evaluate(&right_x).unwrap() - &right_x - right_flash) * scale;
                    left_profit.cmp(&right_profit)
                })
                .unwrap()
        };
        assert_eq!(
            best(no_tip, &Rat::one()),
            best(proportional_tip, &(Rat::one() - alpha))
        );
    }

    #[test]
    fn zero_rate_with_nonzero_minimum_fee_stays_in_fixed_fee_regime() {
        let rate = Rat::zero();
        let minimum = integer(7);
        assert!(!flash_fee_is_proportional(&rate, &minimum, &integer(1)));
        assert!(!flash_fee_is_proportional(&rate, &minimum, &integer(1_000)));
        assert!(flash_fee_is_proportional(
            &Rat::new(BigInt::from(1), BigInt::from(10)),
            &Rat::zero(),
            &integer(1)
        ));
    }

    #[test]
    fn post_flash_gross_threshold_maps_to_analytical_input_boundary() {
        let linear = segment_curve(&linear_segment(1_000, 2, 1)).unwrap();
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(100),
            curve: linear,
        };
        // For this fixed-fee branch, gross = 2*A - A - 10 = A - 10.
        // The 50-unit post-repayment gross threshold therefore occurs at A=60.
        let roots = gross_threshold_roots(&route, &integer(50), &Rat::one(), &integer(10));
        assert_eq!(roots.len(), 1);
        assert_eq!(floor_u64(&roots[0]), Some(60));
        assert_eq!(
            gross_profit_at(&route, &integer(60), &Rat::zero(), &integer(10)),
            Some(integer(50))
        );
    }

    #[test]
    fn proportional_post_flash_tip_threshold_maps_to_correct_input() {
        let linear = segment_curve(&linear_segment(1_000, 2, 1)).unwrap();
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(100),
            curve: linear,
        };
        // Proportional flash fee = 10%, so post-flash gross = 0.9*A.
        // A 45-unit threshold occurs at A=50.
        let roots = gross_threshold_roots(
            &route,
            &integer(45),
            &Rat::new(BigInt::from(11), BigInt::from(10)),
            &Rat::zero(),
        );
        assert_eq!(roots.len(), 1);
        assert_eq!(floor_u64(&roots[0]), Some(50));
        assert_eq!(
            gross_profit_at(
                &route,
                &integer(50),
                &Rat::new(BigInt::from(1), BigInt::from(10)),
                &Rat::zero(),
            ),
            Some(integer(45))
        );
    }

    fn u512_to_bigint(value: arb_math::U512) -> BigInt {
        value
            .limbs()
            .into_iter()
            .rev()
            .fold(BigInt::from(0), |acc, limb| {
                (acc << 128) + BigInt::from(limb)
            })
    }

    #[test]
    fn sqrt_ratio_q256_matches_sqrt_fixed_within_one_unit() {
        let samples = [
            (1u128, 1u128),
            (2, 1),
            (4, 1),
            (1, 4),
            (2, 3),
            (10u128.pow(18), 7),
        ];
        for (numer, denom) in samples {
            assert_sqrt_match(
                arb_math::U512::from_u128(numer),
                arb_math::U512::from_u128(denom),
            );
        }
        let wide_numer = arb_math::U512::from_u128(1_000_000_000_000_000_003)
            .checked_mul_u128(17)
            .unwrap();
        let wide_denom = arb_math::U512::from_u128(1_000_000_000_000_000_019);
        assert_sqrt_match(wide_numer, wide_denom);
    }

    fn assert_sqrt_match(numer: arb_math::U512, denom: arb_math::U512) {
        let got = arb_math::sqrt_ratio_q256(numer, denom).unwrap();
        let rat = sqrt_fixed(&Rat::new(u512_to_bigint(numer), u512_to_bigint(denom))).unwrap();
        let scaled = &rat * Rat::from_integer(BigInt::one() << 256);
        let got_rat = Rat::from_integer(u512_to_bigint(got));
        let diff = if scaled >= got_rat {
            &scaled - &got_rat
        } else {
            &got_rat - &scaled
        };
        assert!(diff < Rat::one(), "sqrt mismatch numer/denom diff={diff}");
    }

    fn best_stationary_amount(
        route: &RouteSegment,
        slope: &Rat,
        fee: &Rat,
        minimum: &Rat,
    ) -> (u64, Rat) {
        candidate_amounts(route, slope)
            .unwrap()
            .into_iter()
            .fold(None, |best: Option<(u64, Rat)>, amount| {
                let Some(profit) = profit_at(route, amount, fee, minimum, &Rat::zero(), None)
                else {
                    return best;
                };
                match best {
                    Some((old_amount, old_profit)) if profit <= old_profit => {
                        Some((old_amount, old_profit))
                    }
                    _ => Some((amount, profit)),
                }
            })
            .unwrap()
    }

    fn hyperbolic_segment(
        capacity: u128,
        rate_num: u128,
        rate_den: u128,
        reserve_num: u128,
        reserve_den: u128,
    ) -> AnalyticCurveSegment {
        AnalyticCurveSegment {
            fee_rate: None,
            volatility_fee_state: None,
            input_start: 0,
            output_start: 0,
            input_capacity: capacity,
            marginal_rate_num: rate_num,
            marginal_rate_den: rate_den,
            virtual_input_reserve_num: reserve_num,
            virtual_input_reserve_den: reserve_den,
        }
    }

    #[test]
    fn stepper_loan_matches_the_rational_root_within_one_unit() {
        let bin = linear_segment(10_000, 2, 1);
        let tick = hyperbolic_segment(10_000, 2, 1, 100, 1);
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(10_000),
            curve: segment_curve(&tick)
                .unwrap()
                .compose(&segment_curve(&bin).unwrap()),
        };
        let slope = Rat::one();
        let (best, _) = best_stationary_amount(&route, &slope, &Rat::zero(), &Rat::zero());
        let solved =
            crate::marginal_stepper::solve_dlmm_clmm_route(crate::marginal_stepper::RouteSolve {
                linear: &[bin],
                hyperbolic: &[tick],
                min_loan: 1,
                max_loan: 10_000,
                fixed_external_cost_raw: 0,
                flash_fee_num: 0,
                flash_fee_den: 1,
                flash_fee_minimum: 0,
                profiles_complete: false,
            })
            .unwrap();
        assert!(
            solved.loan_amount.abs_diff(best) <= 1,
            "stepper={} rational={best}",
            solved.loan_amount
        );
        let selected = integer(u128::from(solved.loan_amount));
        let gross = floor_integer(&(route.curve.evaluate(&selected).unwrap() - &selected));
        assert_eq!(BigInt::from(solved.modeled_gross_profit_raw), gross);

        let fee = Rat::new(BigInt::from(1), BigInt::from(10));
        let repayment = Rat::one() + &fee;
        let (fee_best, _) = best_stationary_amount(&route, &repayment, &fee, &Rat::zero());
        let fee_solved =
            crate::marginal_stepper::solve_dlmm_clmm_route(crate::marginal_stepper::RouteSolve {
                linear: &[bin],
                hyperbolic: &[tick],
                min_loan: 1,
                max_loan: 10_000,
                fixed_external_cost_raw: 0,
                flash_fee_num: 1,
                flash_fee_den: 10,
                flash_fee_minimum: 0,
                profiles_complete: false,
            })
            .unwrap();
        assert!(
            fee_solved.loan_amount.abs_diff(fee_best) <= 1,
            "stepper={} rational={fee_best}",
            fee_solved.loan_amount
        );
    }

    #[test]
    fn stepper_flash_fee_floor_keeps_the_root_in_its_regime() {
        let bin = linear_segment(10_000, 2, 1);
        let tick = hyperbolic_segment(10_000, 2, 1, 100, 1);
        let route = RouteSegment {
            lower: integer(1),
            upper: integer(10_000),
            curve: segment_curve(&tick)
                .unwrap()
                .compose(&segment_curve(&bin).unwrap()),
        };
        let fee = Rat::new(BigInt::from(1), BigInt::from(10));
        // Threshold is 200, above both stationary roots, so the whole
        // profitable domain pays the flat minimum and the slope is 1.
        let (fixed_best, _) = best_stationary_amount(&route, &Rat::one(), &fee, &integer(20));
        let solved =
            crate::marginal_stepper::solve_dlmm_clmm_route(crate::marginal_stepper::RouteSolve {
                linear: &[bin],
                hyperbolic: &[tick],
                min_loan: 1,
                max_loan: 10_000,
                fixed_external_cost_raw: 0,
                flash_fee_num: 1,
                flash_fee_den: 10,
                flash_fee_minimum: 20,
                profiles_complete: false,
            })
            .unwrap();
        assert!(
            solved.loan_amount.abs_diff(fixed_best) <= 1,
            "stepper={} rational={fixed_best}",
            solved.loan_amount
        );
    }

    #[test]
    fn optimize_uses_the_stepper_for_linear_then_hyperbolic_routes() {
        let linear_pool = Pubkey::new_unique();
        let hyperbolic_pool = Pubkey::new_unique();
        let dex = RouteDex {
            linear_pool,
            hyperbolic_pool,
            linear: vec![linear_segment(10_000, 2, 1)],
            hyperbolic: vec![hyperbolic_segment(10_000, 2, 1, 100, 1)],
        };
        let flash = FlatFlash {
            fee_num: 0,
            fee_den: 1,
            minimum: 0,
            max_amount: 10_000,
        };
        let reserve = Pubkey::new_unique();
        let view = empty_view();
        crate::marginal_stepper::reset_fast_path_hits();
        let sizing = optimize_analytical_route(AnalyticalRouteRequest {
            hops: &[
                AnalyticalHop {
                    pool: linear_pool,
                    swap_for_y: SwapForY::X_TO_Y,
                },
                AnalyticalHop {
                    pool: hyperbolic_pool,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            ],
            flash_reserve: &reserve,
            flash_source: &flash,
            dex: &dex,
            view: &view,
            min_loan_amount: 1,
            max_loan_amount: 10_000,
            fixed_external_cost_raw: 0,
            tip_policy: None,
        })
        .unwrap();
        assert_eq!(sizing.loan_amount, 50);
        assert_eq!(crate::marginal_stepper::fast_path_hits(), 1);
        assert!(sizing.continuous_model_maximum_proven);

        crate::marginal_stepper::reset_fast_path_hits();
        let with_tip = optimize_analytical_route(AnalyticalRouteRequest {
            tip_policy: Some(ProfitSharePolicy {
                profit_bps: 100,
                raw_per_lamport: (1, 1),
                min_tip_lamports: 1,
                max_tip_lamports: 10,
            }),
            ..AnalyticalRouteRequest {
                hops: &[
                    AnalyticalHop {
                        pool: linear_pool,
                        swap_for_y: SwapForY::X_TO_Y,
                    },
                    AnalyticalHop {
                        pool: hyperbolic_pool,
                        swap_for_y: SwapForY::X_TO_Y,
                    },
                ],
                flash_reserve: &reserve,
                flash_source: &flash,
                dex: &dex,
                view: &view,
                min_loan_amount: 1,
                max_loan_amount: 10_000,
                fixed_external_cost_raw: 0,
                tip_policy: None,
            }
        });
        assert!(with_tip.is_ok(), "{with_tip:?}");
        assert_eq!(crate::marginal_stepper::fast_path_hits(), 0);
    }

    #[test]
    fn optimize_keeps_the_rational_solver_for_two_hyperbolic_legs() {
        let left = Pubkey::new_unique();
        let right = Pubkey::new_unique();
        let dex = RouteDex {
            linear_pool: left,
            hyperbolic_pool: right,
            linear: vec![cp_segment(1_000, 2_000)],
            hyperbolic: vec![cp_segment(2_000, 1_200)],
        };
        let flash = FlatFlash {
            fee_num: 0,
            fee_den: 1,
            minimum: 0,
            max_amount: 10_000,
        };
        crate::marginal_stepper::reset_fast_path_hits();
        let sizing = optimize_analytical_route(AnalyticalRouteRequest {
            hops: &[
                AnalyticalHop {
                    pool: left,
                    swap_for_y: SwapForY::X_TO_Y,
                },
                AnalyticalHop {
                    pool: right,
                    swap_for_y: SwapForY::X_TO_Y,
                },
            ],
            flash_reserve: &Pubkey::new_unique(),
            flash_source: &flash,
            dex: &dex,
            view: &empty_view(),
            min_loan_amount: 1,
            max_loan_amount: 10_000,
            fixed_external_cost_raw: 0,
            tip_policy: None,
        })
        .unwrap();
        assert!(
            (47..=48).contains(&sizing.loan_amount),
            "{}",
            sizing.loan_amount
        );
        assert_eq!(crate::marginal_stepper::fast_path_hits(), 0);
    }

    #[test]
    fn best_effort_returns_partial_coverage_edge_as_unproven_seed() {
        // Two linear hops (rate 2, capacity 100 each): second-hop capacity
        // ends at loan 50 while the composed marginal slope is 4 > 1
        // (zero flash fee), so coverage ends mid-profit.
        let pool_a = Pubkey::new_unique();
        let pool_b = Pubkey::new_unique();
        let dex = RouteDex {
            linear_pool: pool_a,
            hyperbolic_pool: pool_b,
            linear: vec![linear_segment(100, 2, 1)],
            hyperbolic: vec![linear_segment(100, 2, 1)],
        };
        let flash = FlatFlash {
            fee_num: 0,
            fee_den: 1,
            minimum: 0,
            max_amount: 10_000,
        };
        let reserve = Pubkey::new_unique();
        let view = empty_view();
        let hops = [
            AnalyticalHop {
                pool: pool_a,
                swap_for_y: SwapForY::X_TO_Y,
            },
            AnalyticalHop {
                pool: pool_b,
                swap_for_y: SwapForY::X_TO_Y,
            },
        ];

        let sizing = optimize_analytical_route_best_effort(AnalyticalRouteRequest {
            hops: &hops,
            flash_reserve: &reserve,
            flash_source: &flash,
            dex: &dex,
            view: &view,
            min_loan_amount: 1,
            max_loan_amount: 10_000,
            fixed_external_cost_raw: 0,
            tip_policy: None,
        })
        .expect("best-effort partial coverage edge");
        assert_eq!(sizing.loan_amount, 50);
        assert!(!sizing.continuous_model_maximum_proven);
        assert_eq!(sizing.modeled_gross_profit_raw, 150);
        assert_eq!(sizing.modeled_net_profit_raw, 150);

        // The strict entry point keeps refusing the local optimum.
        assert!(optimize_analytical_route(AnalyticalRouteRequest {
            hops: &hops,
            flash_reserve: &reserve,
            flash_source: &flash,
            dex: &dex,
            view: &view,
            min_loan_amount: 1,
            max_loan_amount: 10_000,
            fixed_external_cost_raw: 0,
            tip_policy: None,
        })
        .is_err());
    }

    struct RouteDex {
        linear_pool: Pubkey,
        hyperbolic_pool: Pubkey,
        linear: Vec<AnalyticCurveSegment>,
        hyperbolic: Vec<AnalyticCurveSegment>,
    }

    struct FlatFlash {
        fee_num: u64,
        fee_den: u64,
        minimum: u64,
        max_amount: u64,
    }

    fn empty_view() -> SnapshotView {
        SnapshotView::new(
            arb_types::ClockContext {
                slot: arb_types::Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            std::collections::HashMap::new(),
        )
    }

    impl DexAdapter for RouteDex {
        fn program_id(&self) -> Pubkey {
            Pubkey::default()
        }

        fn pool_mints(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<arb_types::TokenPair> {
            Err(ArbError::Protocol("unused".into()))
        }

        fn discover_account_keys(
            &self,
            _pool: &Pubkey,
            _bootstrap: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> ArbResult<arb_protocol_interface::DiscoveredKeys> {
            Err(ArbError::Protocol("unused".into()))
        }

        fn quote_exact_in(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _amount_in: u64,
            _swap_for_y: SwapForY,
        ) -> ArbResult<arb_protocol_interface::ProtocolQuote> {
            Err(ArbError::Protocol("unused".into()))
        }

        fn build_swap_instruction(
            &self,
            _pool: &Pubkey,
            _view: &SnapshotView,
            _quote: &arb_protocol_interface::ProtocolQuote,
            _min_amount_out: u64,
            _user: &Pubkey,
            _user_token_in: &Pubkey,
            _user_token_out: &Pubkey,
        ) -> ArbResult<solana_instruction::Instruction> {
            Err(ArbError::Protocol("unused".into()))
        }

        fn analytic_curve_profile(
            &self,
            pool: &Pubkey,
            _view: &SnapshotView,
            _swap_for_y: SwapForY,
        ) -> Option<AnalyticCurveProfile> {
            let segments = if pool == &self.linear_pool {
                self.linear.clone()
            } else if pool == &self.hyperbolic_pool {
                self.hyperbolic.clone()
            } else {
                return None;
            };
            Some(AnalyticCurveProfile {
                segments,
                monotone_concave: true,
                complete: false,
            })
        }
    }

    impl FlashLoanSource for FlatFlash {
        fn program_id(&self) -> Pubkey {
            Pubkey::default()
        }

        fn flash_loan_terms(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _amount: u64,
        ) -> ArbResult<arb_protocol_interface::FlashLoanTerms> {
            Err(ArbError::Optimizer("unused".into()))
        }

        fn build_flash_instructions(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
            _terms: &arb_protocol_interface::FlashLoanTerms,
            _user: &Pubkey,
            _user_destination_liquidity: &Pubkey,
            _repay_source_liquidity: &Pubkey,
            _borrow_instruction_index: u8,
        ) -> ArbResult<(
            solana_instruction::Instruction,
            solana_instruction::Instruction,
        )> {
            Err(ArbError::Optimizer("unused".into()))
        }

        fn required_accounts(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> ArbResult<Vec<Pubkey>> {
            Err(ArbError::Optimizer("unused".into()))
        }

        fn flash_fee_fraction(
            &self,
            _reserve: &Pubkey,
            _view: &SnapshotView,
        ) -> Option<(u64, u64)> {
            Some((self.fee_num, self.fee_den))
        }

        fn flash_fee_minimum_raw(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
            Some(self.minimum)
        }

        fn flash_loan_max_amount(&self, _reserve: &Pubkey, _view: &SnapshotView) -> Option<u64> {
            Some(self.max_amount)
        }
    }
}
