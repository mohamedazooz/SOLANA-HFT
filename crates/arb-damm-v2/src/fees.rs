//! DAMM v2 fee numerators — exact port of the cp-amm fee pipeline.
//!
//! Sources (MeteoraAg/damm-v2 `programs/cp-amm/src`):
//! - `state/fee.rs`: `get_total_trading_fee_numerator` =
//!   `min(base_fee_numerator + dynamic_fee, max_fee_numerator)`;
//!   `get_excluded_fee_amount` rounds the trading fee **up**;
//!   `split_fees` rounds the protocol share **down**.
//! - `base_fee/fee_time_scheduler.rs`, `fee_rate_limiter.rs` (deprecated flat),
//!   `fee_market_cap_scheduler.rs`: period extraction and linear/exponential
//!   decay.
//! - `math/fee_math.rs`: `get_fee_in_period` = Q64.64 fixed-point
//!   `cliff * (1 - reduction_factor / 10_000)^period`, floor on the final
//!   shift.
//! - `state/fee.rs::DynamicFeeStruct::get_variable_fee`: the dynamic
//!   component is scaled to 1e9 with an explicit ceiling
//!   (`(v + 99_999_999_999) / 100_000_000_000`).

use arb_errors::{ArbError, ArbResult, MathError};

use crate::u256::{isqrt_u256, mul_u128, U256};

/// `FEE_DENOMINATOR` of the cp-amm program.
pub const FEE_DENOMINATOR: u128 = 1_000_000_000;

/// `MAX_BASIS_POINT`.
pub const MAX_BASIS_POINT: u128 = 10_000;

/// `ONE_Q64` — 1.0 in Q64.64.
const ONE_Q64: u128 = 1u128 << 64;

/// `MAX_FEE_NUMERATOR_V0` (fee version 0, 50%).
pub const MAX_FEE_NUMERATOR_V0: u64 = 500_000_000;
/// `MAX_FEE_NUMERATOR_V1` (fee version 1, 99%).
pub const MAX_FEE_NUMERATOR_V1: u64 = 990_000_000;

/// `BaseFeeMode::FeeTimeSchedulerLinear`.
pub const BASE_FEE_MODE_TIME_LINEAR: u8 = 0;
/// `BaseFeeMode::FeeTimeSchedulerExponential`.
pub const BASE_FEE_MODE_TIME_EXPONENTIAL: u8 = 1;
/// `BaseFeeMode::RateLimiter` (deprecated: charges the cliff numerator flat).
pub const BASE_FEE_MODE_RATE_LIMITER: u8 = 2;
/// `BaseFeeMode::FeeMarketCapSchedulerLinear`.
pub const BASE_FEE_MODE_MARKET_CAP_LINEAR: u8 = 3;
/// `BaseFeeMode::FeeMarketCapSchedulerExponential`.
pub const BASE_FEE_MODE_MARKET_CAP_EXPONENTIAL: u8 = 4;

/// Dynamic-fee (`DynamicFeeStruct`) fields the fee numerator depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicFeeParams {
    /// `initialized != 0`: dynamic fee is active for this pool.
    pub initialized: bool,
    pub max_volatility_accumulator: u32,
    pub variable_fee_control: u32,
    pub bin_step: u16,
    /// Stored (post-decay) volatility accumulator; the swap path charges the
    /// fee from this stored value before any post-swap reference update.
    pub volatility_accumulator: u128,
}

/// Everything the total trading-fee numerator needs, decoded from the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeeParams {
    pub base_fee_mode: u8,
    pub cliff_fee_numerator: u64,
    pub number_of_period: u16,
    /// Time scheduler only; meaningless for market-cap modes.
    pub period_frequency: u64,
    /// Market-cap scheduler only.
    pub sqrt_price_step_bps: u32,
    /// Market-cap scheduler only.
    pub scheduler_expiration_duration: u32,
    pub reduction_factor: u64,
    pub protocol_fee_percent: u8,
    pub compounding_fee_bps: u16,
    pub dynamic: DynamicFeeParams,
    pub init_sqrt_price: u128,
    pub activation_point: u64,
    pub fee_version: u8,
}

fn math_err(e: MathError) -> ArbError {
    ArbError::Math(e)
}

fn protocol_err(msg: String) -> ArbError {
    ArbError::Protocol(msg)
}

impl FeeParams {
    /// `get_max_fee_numerator(fee_version)`.
    pub fn max_fee_numerator(&self) -> ArbResult<u64> {
        match self.fee_version {
            0 => Ok(MAX_FEE_NUMERATOR_V0),
            1 => Ok(MAX_FEE_NUMERATOR_V1),
            v => Err(protocol_err(format!("unsupported pool fee version {v}"))),
        }
    }

    /// `PoolFeesStruct::get_total_trading_fee_numerator`: base + dynamic,
    /// capped by the versioned maximum.
    pub fn total_trading_fee_numerator(
        &self,
        current_point: u64,
        sqrt_price: u128,
    ) -> ArbResult<u64> {
        let base = self.base_fee_numerator(current_point, sqrt_price)?;
        let dynamic = self.variable_fee()?;
        let total = u128::from(base)
            .checked_add(dynamic)
            .ok_or(MathError::AddOverflow)
            .map_err(math_err)?;
        let total = u64::try_from(total)
            .map_err(|_| protocol_err("total fee numerator exceeds u64".into()))?;
        let max = self.max_fee_numerator()?;
        Ok(total.min(max))
    }

    /// `DynamicFeeStruct::get_variable_fee` — numerator units on the 1e9
    /// denominator, ceiling-scaled.
    pub fn variable_fee(&self) -> ArbResult<u128> {
        if !self.dynamic.initialized {
            return Ok(0);
        }
        let scaled = self
            .dynamic
            .volatility_accumulator
            .checked_mul(u128::from(self.dynamic.bin_step))
            .ok_or(MathError::MulOverflow)
            .map_err(math_err)?;
        let square = scaled
            .checked_pow(2)
            .ok_or(MathError::MulOverflow)
            .map_err(math_err)?;
        let v_fee = square
            .checked_mul(u128::from(self.dynamic.variable_fee_control))
            .ok_or(MathError::MulOverflow)
            .map_err(math_err)?;
        let scaled_v_fee = v_fee
            .checked_add(99_999_999_999)
            .ok_or(MathError::AddOverflow)
            .map_err(math_err)?
            / 100_000_000_000;
        Ok(scaled_v_fee)
    }

    /// Base fee numerator by mode, matching each scheduler's period math.
    fn base_fee_numerator(&self, current_point: u64, sqrt_price: u128) -> ArbResult<u64> {
        match self.base_fee_mode {
            BASE_FEE_MODE_TIME_LINEAR => {
                if self.period_frequency == 0 {
                    return Ok(self.cliff_fee_numerator);
                }
                let period = self.passed_period_time(current_point)?;
                fee_linear(self.cliff_fee_numerator, self.reduction_factor, period)
            }
            BASE_FEE_MODE_TIME_EXPONENTIAL => {
                if self.period_frequency == 0 {
                    return Ok(self.cliff_fee_numerator);
                }
                let period = self.passed_period_time(current_point)?;
                fee_in_period(self.cliff_fee_numerator, self.reduction_factor, period)
            }
            BASE_FEE_MODE_RATE_LIMITER => Err(protocol_err(
                "RateLimiter base-fee mode is not supported: the on-chain rate \
                 limiter derives a dynamic fee from historical volume and the \
                 current instruction's sysvar, which this adapter does not \
                 reconstruct; refusing to quote with an incomplete fee model"
                    .into(),
            )),
            BASE_FEE_MODE_MARKET_CAP_LINEAR => {
                let period = self.passed_period_market_cap(current_point, sqrt_price)?;
                fee_linear(self.cliff_fee_numerator, self.reduction_factor, period)
            }
            BASE_FEE_MODE_MARKET_CAP_EXPONENTIAL => {
                let period = self.passed_period_market_cap(current_point, sqrt_price)?;
                fee_in_period(self.cliff_fee_numerator, self.reduction_factor, period)
            }
            other => Err(protocol_err(format!("unsupported base fee mode {other}"))),
        }
    }

    /// Time-scheduler passed period, clamped to `number_of_period`.
    fn passed_period_time(&self, current_point: u64) -> ArbResult<u16> {
        let raw = if current_point < self.activation_point {
            u64::from(self.number_of_period)
        } else {
            let elapsed = current_point
                .checked_sub(self.activation_point)
                .ok_or(MathError::SubUnderflow)
                .map_err(math_err)?;
            let periods = elapsed
                .checked_div(self.period_frequency)
                .ok_or(MathError::DivByZero)
                .map_err(math_err)?;
            periods.min(u64::from(self.number_of_period))
        };
        u16::try_from(raw).map_err(|_| protocol_err("time scheduler period exceeds u16".into()))
    }

    /// Market-cap-scheduler passed period from the price move since
    /// initialization, clamped to `number_of_period`.
    fn passed_period_market_cap(&self, current_point: u64, sqrt_price: u128) -> ArbResult<u16> {
        let expiration = self
            .activation_point
            .checked_add(u64::from(self.scheduler_expiration_duration))
            .ok_or(MathError::AddOverflow)
            .map_err(math_err)?;
        if current_point > expiration || current_point < self.activation_point {
            return Ok(self.number_of_period);
        }
        if sqrt_price <= self.init_sqrt_price {
            return Ok(0);
        }
        if self.sqrt_price_step_bps == 0 {
            return Err(protocol_err(
                "market-cap scheduler has zero step bps".into(),
            ));
        }
        let delta = U256::from_u128(sqrt_price)
            .checked_sub(U256::from_u128(self.init_sqrt_price))
            .ok_or(MathError::SubUnderflow)
            .map_err(math_err)?;
        // delta * MAX_BASIS_POINT in full 256-bit precision; the product is
        // < 2^142 so no component can overflow.
        let lo_prod = mul_u128(delta.lo, MAX_BASIS_POINT);
        let hi_prod = mul_u128(delta.hi, MAX_BASIS_POINT);
        let scaled = lo_prod
            .checked_add(U256 {
                lo: 0,
                hi: hi_prod.lo,
            })
            .ok_or(MathError::AddOverflow)
            .map_err(math_err)?;
        let per_init = scaled
            .div_rem(U256::from_u128(self.init_sqrt_price))
            .ok_or_else(|| protocol_err("market-cap init sqrt price is zero".into()))?
            .0;
        let per_step = per_init
            .div_rem(U256::from_u128(u128::from(self.sqrt_price_step_bps)))
            .ok_or_else(|| protocol_err("market-cap step bps is zero".into()))?
            .0;
        if per_step.hi != 0 {
            return Ok(self.number_of_period);
        }
        let period = per_step.lo.min(u128::from(self.number_of_period));
        u16::try_from(period).map_err(|_| protocol_err("market-cap period exceeds u16".into()))
    }
}

/// `cliff - reduction_factor * period` (checked; the program errors on
/// underflow the same way).
fn fee_linear(cliff: u64, reduction_factor: u64, period: u16) -> ArbResult<u64> {
    let reduction = reduction_factor
        .checked_mul(u64::from(period))
        .ok_or(MathError::MulOverflow)
        .map_err(math_err)?;
    cliff
        .checked_sub(reduction)
        .ok_or(MathError::SubUnderflow)
        .map_err(math_err)
}

/// Q64.64 multiply of two values below `2^64` (products cannot overflow).
fn q64_mul(a: u128, b: u128) -> ArbResult<u128> {
    a.checked_mul(b)
        .ok_or(MathError::MulOverflow)
        .map_err(math_err)
        .map(|p| p >> 64)
}

/// `get_fee_in_period`: `cliff * (1 - reduction_factor / 10_000)^period` in
/// Q64.64, floor on the final shift.
pub fn fee_in_period(cliff: u64, reduction_factor: u64, passed_period: u16) -> ArbResult<u64> {
    if reduction_factor == 0 {
        return Ok(cliff);
    }
    let bps = u128::from(reduction_factor)
        .checked_mul(ONE_Q64)
        .ok_or(MathError::MulOverflow)
        .map_err(math_err)?
        / MAX_BASIS_POINT;
    let base = ONE_Q64
        .checked_sub(bps)
        .ok_or(MathError::SubUnderflow)
        .map_err(math_err)?;
    let mut acc = ONE_Q64;
    let mut base_power = base;
    let mut exponent = u32::from(passed_period);
    while exponent > 0 {
        if exponent & 1 == 1 {
            acc = q64_mul(acc, base_power)?;
        }
        exponent >>= 1;
        if exponent > 0 {
            base_power = q64_mul(base_power, base_power)?;
        }
    }
    let fee = q64_mul(acc, u128::from(cliff))?;
    u64::try_from(fee).map_err(|_| protocol_err("exponential fee numerator exceeds u64".into()))
}

/// `get_excluded_fee_amount`: trading fee rounds **up**, excluded amount is
/// what actually moves the curve. Returns `(excluded, trading_fee)`.
pub fn fee_on_amount(amount: u64, trading_fee_numerator: u64) -> ArbResult<(u64, u64)> {
    let trading_fee = arb_math::mul_div_ceil(
        u128::from(amount),
        u128::from(trading_fee_numerator),
        FEE_DENOMINATOR,
    )?;
    let trading_fee =
        u64::try_from(trading_fee).map_err(|_| protocol_err("trading fee exceeds u64".into()))?;
    let excluded = amount
        .checked_sub(trading_fee)
        .ok_or(MathError::SubUnderflow)
        .map_err(math_err)?;
    Ok((excluded, trading_fee))
}

/// `split_fees` without a referral: protocol share rounds **down**, the LP
/// share is the remainder (claiming + compounding combined).
pub fn split_lp_and_protocol(fee: u64, protocol_fee_percent: u8) -> ArbResult<(u64, u64)> {
    let protocol = arb_math::mul_div_floor(u128::from(fee), u128::from(protocol_fee_percent), 100)?;
    let protocol =
        u64::try_from(protocol).map_err(|_| protocol_err("protocol fee exceeds u64".into()))?;
    let lp = fee
        .checked_sub(protocol)
        .ok_or(MathError::SubUnderflow)
        .map_err(math_err)?;
    Ok((lp, protocol))
}

/// `sqrt_price_step_bps`-based price multiplier helper used by the depth
/// profile: floor sqrt of `m * 2^128` for `m = num / den`.
pub fn sqrt_ratio_q64(num: u128, den: u128) -> Option<u128> {
    if den == 0 {
        return None;
    }
    let scaled = U256 { lo: 0, hi: num }.div_rem(U256::from_u128(den))?.0;
    Some(isqrt_u256(scaled))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear_params(
        mode: u8,
        cliff: u64,
        number_of_period: u16,
        period_frequency: u64,
        reduction_factor: u64,
    ) -> FeeParams {
        FeeParams {
            base_fee_mode: mode,
            cliff_fee_numerator: cliff,
            number_of_period,
            period_frequency,
            sqrt_price_step_bps: 0,
            scheduler_expiration_duration: 0,
            reduction_factor,
            protocol_fee_percent: 0,
            compounding_fee_bps: 0,
            dynamic: DynamicFeeParams {
                initialized: false,
                max_volatility_accumulator: 0,
                variable_fee_control: 0,
                bin_step: 0,
                volatility_accumulator: 0,
            },
            init_sqrt_price: 0,
            activation_point: 1_700_000_000,
            fee_version: 0,
        }
    }

    #[test]
    fn flat_fee_when_scheduler_inactive() {
        let p = linear_params(BASE_FEE_MODE_TIME_LINEAR, 400_000, 10, 0, 100);
        assert_eq!(p.base_fee_numerator(1_700_000_100, 0).expect("ok"), 400_000);
        // RateLimiter mode is rejected outright (incomplete fee model).
        let p = linear_params(BASE_FEE_MODE_RATE_LIMITER, 400_000, 10, 60, 100);
        assert!(
            p.base_fee_numerator(1_700_000_100, 0).is_err(),
            "rate limiter must be rejected"
        );
    }

    #[test]
    fn linear_time_scheduler_decays_and_clamps() {
        // cliff 500_000, rf 1_000 per period, 5 periods of 100s
        let p = linear_params(BASE_FEE_MODE_TIME_LINEAR, 500_000, 5, 100, 1_000);
        // period 0
        assert_eq!(p.base_fee_numerator(1_700_000_000, 0).expect("ok"), 500_000);
        // period 2: cliff - 2 * reduction
        assert_eq!(p.base_fee_numerator(1_700_000_200, 0).expect("ok"), 498_000);
        // beyond schedule -> clamped at number_of_period (500_000 - 5_000)
        assert_eq!(p.base_fee_numerator(1_700_001_000, 0).expect("ok"), 495_000);
        // before activation -> end-of-schedule fee (alpha-vault buying window)
        assert_eq!(p.base_fee_numerator(1_699_999_999, 0).expect("ok"), 495_000);
    }

    #[test]
    fn exponential_scheduler_matches_geometric_series() {
        // rf = 5_000 bps -> factor 0.5 per period
        let p = linear_params(BASE_FEE_MODE_TIME_EXPONENTIAL, 1_000_000, 10, 100, 5_000);
        assert_eq!(
            p.base_fee_numerator(1_700_000_000, 0).expect("ok"),
            1_000_000
        );
        assert_eq!(p.base_fee_numerator(1_700_000_100, 0).expect("ok"), 500_000);
        assert_eq!(p.base_fee_numerator(1_700_000_200, 0).expect("ok"), 250_000);
        assert_eq!(p.base_fee_numerator(1_700_000_300, 0).expect("ok"), 125_000);
    }

    #[test]
    fn market_cap_scheduler_scales_with_price_move() {
        let mut p = linear_params(BASE_FEE_MODE_MARKET_CAP_LINEAR, 500_000, 10, 0, 10_000);
        p.init_sqrt_price = 1u128 << 64;
        p.sqrt_price_step_bps = 1_000; // one period per 10% price move
        p.scheduler_expiration_duration = u32::MAX;
        // no move
        assert_eq!(
            p.base_fee_numerator(1_700_000_000, 1u128 << 64)
                .expect("ok"),
            500_000
        );
        // +10% price -> sqrt move ~4.88% -> 0.488 periods -> floor 0
        let ten_pct = 1.1f64.sqrt();
        let sqrt = (1u128 << 64) as f64 * ten_pct;
        assert_eq!(
            p.base_fee_numerator(1_700_000_000, sqrt as u128)
                .expect("ok"),
            500_000
        );
        // +100% price -> sqrt move ~41.4% -> 4.14 periods -> floor 4
        let hundred_pct = 2f64.sqrt();
        let sqrt = (1u128 << 64) as f64 * hundred_pct;
        assert_eq!(
            p.base_fee_numerator(1_700_000_000, sqrt as u128)
                .expect("ok"),
            460_000
        );
        // +400% price -> sqrt move 100% -> 10 periods -> clamped min fee 0
        let four_x = 5f64.sqrt();
        let sqrt = (1u128 << 64) as f64 * four_x;
        assert_eq!(
            p.base_fee_numerator(1_700_000_000, sqrt as u128)
                .expect("ok"),
            400_000
        );
        // price drop -> no period
        assert_eq!(
            p.base_fee_numerator(1_700_000_000, (1u128 << 64) / 2)
                .expect("ok"),
            500_000
        );
    }

    #[test]
    fn dynamic_fee_uses_ceiling_scale_to_1e9() {
        let mut p = linear_params(BASE_FEE_MODE_TIME_LINEAR, 400_000, 0, 0, 0);
        // vol_acc * bin_step = 200_000 -> square 4e10 -> v = 4e10 * control
        p.dynamic = DynamicFeeParams {
            initialized: true,
            max_volatility_accumulator: 0,
            variable_fee_control: 2_500,
            bin_step: 1,
            volatility_accumulator: 200_000,
        };
        // v = 100e12 -> (100e12 + 99.999999999e9) / 100e9 = 1000 (exact ceiling)
        assert_eq!(p.variable_fee().expect("ok"), 1_000);
        // one step above exact -> ceiling bumps to 1001
        p.dynamic.variable_fee_control = 2_501;
        assert_eq!(p.variable_fee().expect("ok"), 1_001);
    }

    #[test]
    fn total_numerator_caps_at_version_max() {
        let mut p = linear_params(BASE_FEE_MODE_TIME_LINEAR, 490_000_000, 0, 0, 0);
        p.dynamic = DynamicFeeParams {
            initialized: true,
            max_volatility_accumulator: 0,
            variable_fee_control: 2,
            bin_step: 1,
            volatility_accumulator: 1_000_000_000,
        };
        // dynamic = (1e9^2 * 2 + 99999999999) / 100e9 = 20e6
        // => base 490M + 20M = 510M > the 500M v0 cap
        assert_eq!(
            p.total_trading_fee_numerator(0, 0).expect("ok"),
            500_000_000
        );
        p.fee_version = 1;
        let uncapped = p.total_trading_fee_numerator(0, 0).expect("ok");
        assert!(uncapped > 500_000_000);
        assert!(uncapped <= 990_000_000);
    }

    #[test]
    fn fee_on_amount_rounds_up() {
        // 1_000_001 * 1_000_000_000 numerator... use tiny numbers:
        // fee = ceil(100 * 1 / 1_000_000_000) = 1
        assert_eq!(fee_on_amount(100, 1).expect("ok"), (99, 1));
        // exact division keeps no extra
        assert_eq!(
            fee_on_amount(1_000_000_000, 1).expect("ok"),
            (999_999_999, 1)
        );
        // full amount when numerator == denominator
        assert_eq!(
            fee_on_amount(1_000, FEE_DENOMINATOR as u64).expect("ok"),
            (0, 1_000)
        );
    }

    #[test]
    fn split_rounds_protocol_down() {
        // 30% of 101 -> 30 (floor), lp 71
        assert_eq!(split_lp_and_protocol(101, 30).expect("ok"), (71, 30));
        assert_eq!(split_lp_and_protocol(100, 20).expect("ok"), (80, 20));
    }

    #[test]
    fn sqrt_ratio_q64_is_floor_sqrt_of_scaled_ratio() {
        // floor(sqrt(1.1025 * 2^128)) = floor(1.05 * 2^64) exactly
        // (1.05^2 = 1.1025; the fractional part 0.8 is truncated).
        let r = sqrt_ratio_q64(11_025, 10_000).expect("ok");
        assert_eq!(r, 19_369_081_277_395_029_196u128);
    }
}
