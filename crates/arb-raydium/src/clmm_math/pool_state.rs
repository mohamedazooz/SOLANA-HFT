//! CLMM on-chain pool-state decoding: `PoolState`, `AmmConfig`, and the
//! packed dynamic-fee info with its volatility accumulator semantics.

use arb_errors::{ArbError, ArbResult, DecodeError};
use arb_protocol_interface::AdapterRejection;
use solana_pubkey::Pubkey;

use super::bitmap::Bitmap1024;
use super::{FEE_ON_FROM_INPUT, FEE_ON_TOKEN0_ONLY, FEE_ON_TOKEN1_ONLY, STATUS_SWAP_BIT};
use crate::{
    read_i32, read_pubkey, read_u128, read_u64, require_discriminator, CLMM_AMM_CONFIG_DISC,
    CLMM_AMM_CONFIG_LEN, CLMM_POOL_DISC, CLMM_POOL_STATE_LEN,
};
// ---------------------------------------------------------------------------
// PoolState
// ---------------------------------------------------------------------------

/// Decoded CLMM `PoolState` (only the fields the adapter consumes).
/// Offsets per the packed struct order in `states/pool.rs`, verified against
/// the deployed v0.1.0 IDL (LEN 1544).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClmmPoolState {
    pub amm_config: Pubkey,
    pub token_mint_0: Pubkey,
    pub token_mint_1: Pubkey,
    pub token_vault_0: Pubkey,
    pub token_vault_1: Pubkey,
    pub observation_key: Pubkey,
    pub tick_spacing: u16,
    pub liquidity: u128,
    pub sqrt_price_x64: u128,
    pub tick_current: i32,
    pub status: u8,
    pub fee_on: u8,
    /// Optional u16 PDA seed used by create_customizable_pool_v2.
    /// Zero preserves the legacy PoolState PDA seed list.
    pub seed_index: u16,
    pub open_time: u64,
    /// `dynamic_fee_info != default` (pool has dynamic fee enabled).
    pub dynamic_fee_enabled: bool,
    pub dynamic_fee_info: Option<ClmmDynamicFeeInfo>,
    /// `tick_array_bitmap`: 1024 bits of initialized tick-array starts.
    pub tick_array_bitmap: Bitmap1024,
}

pub(super) mod pool_layout {
    pub const AMM_CONFIG: usize = 9;
    pub const TOKEN_MINT_0: usize = 73;
    pub const TOKEN_MINT_1: usize = 105;
    pub const TOKEN_VAULT_0: usize = 137;
    pub const TOKEN_VAULT_1: usize = 169;
    pub const OBSERVATION_KEY: usize = 201;
    pub const TICK_SPACING: usize = 235;
    pub const LIQUIDITY: usize = 237;
    pub const SQRT_PRICE: usize = 253;
    pub const TICK_CURRENT: usize = 269;
    pub const STATUS: usize = 389;
    pub const FEE_ON: usize = 390;
    pub const SEED_INDEX: usize = 391;
    pub const TICK_ARRAY_BITMAP: usize = 904;
    pub const OPEN_TIME: usize = 1080;
    pub const DYNAMIC_FEE_INFO: usize = 1096;
    pub const DYNAMIC_FEE_INFO_LEN: usize = 80;
}

/// Raydium CLMM's packed 80-byte DynamicFeeInfo pool field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClmmDynamicFeeInfo {
    pub filter_period: u16,
    pub decay_period: u16,
    pub reduction_factor: u16,
    pub dynamic_fee_control: u32,
    pub max_volatility_accumulator: u32,
    pub tick_spacing_index_reference: i32,
    pub volatility_reference: u32,
    pub volatility_accumulator: u32,
    pub last_update_timestamp: u64,
}

impl ClmmDynamicFeeInfo {
    fn decode(data: &[u8]) -> ArbResult<Self> {
        if data.len() < pool_layout::DYNAMIC_FEE_INFO_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: pool_layout::DYNAMIC_FEE_INFO_LEN,
                got: data.len(),
            }));
        }
        let too_short = |need: usize| {
            ArbError::Decode(DecodeError::TooShort {
                need,
                got: data.len(),
            })
        };
        let u16_at = |o: usize| -> ArbResult<u16> {
            let bytes = data.get(o..o + 2).ok_or_else(|| too_short(o + 2))?;
            Ok(u16::from_le_bytes(
                bytes.try_into().map_err(|_| too_short(o + 2))?,
            ))
        };
        let u32_at = |o: usize| -> ArbResult<u32> {
            let bytes = data.get(o..o + 4).ok_or_else(|| too_short(o + 4))?;
            Ok(u32::from_le_bytes(
                bytes.try_into().map_err(|_| too_short(o + 4))?,
            ))
        };
        let i32_at = |o: usize| -> ArbResult<i32> {
            let bytes = data.get(o..o + 4).ok_or_else(|| too_short(o + 4))?;
            Ok(i32::from_le_bytes(
                bytes.try_into().map_err(|_| too_short(o + 4))?,
            ))
        };
        let info = Self {
            filter_period: u16_at(0)?,
            decay_period: u16_at(2)?,
            reduction_factor: u16_at(4)?,
            dynamic_fee_control: u32_at(6)?,
            max_volatility_accumulator: u32_at(10)?,
            tick_spacing_index_reference: i32_at(14)?,
            volatility_reference: u32_at(18)?,
            volatility_accumulator: u32_at(22)?,
            last_update_timestamp: {
                let bytes = data.get(26..34).ok_or_else(|| too_short(34))?;
                u64::from_le_bytes(bytes.try_into().map_err(|_| too_short(34))?)
            },
        };
        if info.filter_period == 0
            || info.decay_period <= info.filter_period
            || info.reduction_factor == 0
            || info.reduction_factor >= 10_000
            || info.dynamic_fee_control == 0
            || info.dynamic_fee_control >= 100_000
        {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "dynamic_fee_info",
                reason: "invalid Raydium dynamic-fee parameters".into(),
            }));
        }
        Ok(info)
    }

    pub(super) fn update_reference(
        &mut self,
        tick_spacing_index: i32,
        timestamp: i64,
    ) -> ArbResult<()> {
        let now = u64::try_from(timestamp).map_err(|_| {
            ArbError::Protocol(format!(
                "clmm dynamic fee: negative unix timestamp {timestamp}"
            ))
        })?;
        let elapsed = now.saturating_sub(self.last_update_timestamp);
        // Match Raydium's on-chain and SDK V2 strict time windows:
        // elapsed < filter_period => no update;
        // filter_period <= elapsed < decay_period => decay;
        // elapsed >= decay_period => reset.
        if elapsed < u64::from(self.filter_period) {
            return Ok(());
        }
        self.tick_spacing_index_reference = tick_spacing_index;
        if elapsed < u64::from(self.decay_period) {
            self.volatility_reference = (u64::from(self.volatility_accumulator)
                * u64::from(self.reduction_factor)
                / 10_000) as u32;
        } else {
            self.volatility_reference = 0;
        }
        self.last_update_timestamp = now;
        Ok(())
    }

    pub(super) fn update_accumulator(&mut self, tick_spacing_index: i32) -> ArbResult<()> {
        let delta = self
            .tick_spacing_index_reference
            .abs_diff(tick_spacing_index);
        let accumulator = u64::from(self.volatility_reference)
            .checked_add(u64::from(delta).checked_mul(10_000).ok_or_else(|| {
                ArbError::Protocol("clmm: dynamic volatility multiplication overflow".into())
            })?)
            .ok_or_else(|| ArbError::Protocol("clmm: dynamic volatility overflow".into()))?;
        self.volatility_accumulator =
            accumulator.min(u64::from(self.max_volatility_accumulator)) as u32;
        Ok(())
    }

    pub(super) fn fee_rate(&self, tick_spacing: u16, base_fee_rate: u32) -> ArbResult<u32> {
        let crossed = self
            .volatility_accumulator
            .checked_mul(u32::from(tick_spacing))
            .ok_or_else(|| ArbError::Protocol("clmm: dynamic fee input overflow".into()))?;
        let squared = u128::from(crossed) * u128::from(crossed);
        let denominator = 100_000u128 * 10_000u128 * 10_000u128;
        let numerator = u128::from(self.dynamic_fee_control) * squared;
        let surcharge = numerator
            .checked_add(denominator - 1)
            .ok_or_else(|| ArbError::Protocol("clmm: dynamic fee rounding overflow".into()))?
            / denominator;
        let surcharge = u32::try_from(surcharge.min(100_000)).unwrap_or(100_000);
        if base_fee_rate > 100_000 {
            return Err(ArbError::Protocol(format!(
                "clmm: base fee rate {base_fee_rate} exceeds 100_000 cap"
            )));
        }
        let total = base_fee_rate
            .checked_add(surcharge)
            .ok_or_else(|| ArbError::Protocol("clmm: dynamic fee rate overflow".into()))?;
        Ok(total.min(100_000))
    }
}

pub(super) fn tick_spacing_index_from_tick(tick: i32, spacing: u16) -> i32 {
    tick.div_euclid(i32::from(spacing))
}

impl ClmmPoolState {
    pub fn decode(data: &[u8]) -> ArbResult<Self> {
        if data.len() < CLMM_POOL_STATE_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: CLMM_POOL_STATE_LEN,
                got: data.len(),
            }));
        }
        require_discriminator(data, CLMM_POOL_DISC)?;
        let dynamic_fee_bytes = &data[pool_layout::DYNAMIC_FEE_INFO
            ..pool_layout::DYNAMIC_FEE_INFO + pool_layout::DYNAMIC_FEE_INFO_LEN];
        let dynamic_fee_enabled = dynamic_fee_bytes[..34].iter().any(|b| *b != 0);
        let dynamic_fee_info = if dynamic_fee_enabled {
            Some(ClmmDynamicFeeInfo::decode(dynamic_fee_bytes)?)
        } else {
            None
        };
        let tick_spacing = u16::from_le_bytes(
            data.get(pool_layout::TICK_SPACING..pool_layout::TICK_SPACING + 2)
                .ok_or(ArbError::Decode(DecodeError::TooShort {
                    need: pool_layout::TICK_SPACING + 2,
                    got: data.len(),
                }))?
                .try_into()
                .map_err(|_| {
                    ArbError::Decode(DecodeError::Malformed {
                        field: "tick_spacing",
                        reason: "field is not 2 bytes".into(),
                    })
                })?,
        );
        if tick_spacing == 0 {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "tick_spacing",
                reason: "must be non-zero".into(),
            }));
        }
        if let Some(info) = dynamic_fee_info {
            if u64::from(info.max_volatility_accumulator) * u64::from(tick_spacing)
                > u64::from(u32::MAX)
            {
                return Err(ArbError::Decode(DecodeError::Malformed {
                    field: "dynamic_fee_info",
                    reason: "max volatility accumulator times tick spacing overflows u32".into(),
                }));
            }
        }
        Ok(Self {
            amm_config: read_pubkey(data, pool_layout::AMM_CONFIG)?,
            token_mint_0: read_pubkey(data, pool_layout::TOKEN_MINT_0)?,
            token_mint_1: read_pubkey(data, pool_layout::TOKEN_MINT_1)?,
            token_vault_0: read_pubkey(data, pool_layout::TOKEN_VAULT_0)?,
            token_vault_1: read_pubkey(data, pool_layout::TOKEN_VAULT_1)?,
            observation_key: read_pubkey(data, pool_layout::OBSERVATION_KEY)?,
            tick_spacing,
            liquidity: read_u128(data, pool_layout::LIQUIDITY)?,
            sqrt_price_x64: read_u128(data, pool_layout::SQRT_PRICE)?,
            tick_current: read_i32(data, pool_layout::TICK_CURRENT)?,
            status: data[pool_layout::STATUS],
            fee_on: data[pool_layout::FEE_ON],
            seed_index: u16::from_le_bytes(
                data.get(pool_layout::SEED_INDEX..pool_layout::SEED_INDEX + 2)
                    .ok_or(ArbError::Decode(DecodeError::TooShort {
                        need: pool_layout::SEED_INDEX + 2,
                        got: data.len(),
                    }))?
                    .try_into()
                    .map_err(|_| {
                        ArbError::Decode(DecodeError::Malformed {
                            field: "pool_seed_index",
                            reason: "field is not 2 bytes".into(),
                        })
                    })?,
            ),
            open_time: read_u64(data, pool_layout::OPEN_TIME)?,
            dynamic_fee_enabled,
            dynamic_fee_info,
            tick_array_bitmap: Bitmap1024::decode(data, pool_layout::TICK_ARRAY_BITMAP)?,
        })
    }

    /// `get_status_by_bit(Swap)`: swap enabled iff the bit is clear.
    pub fn swap_enabled(&self) -> bool {
        self.status & STATUS_SWAP_BIT == 0
    }

    /// `is_fee_on_input` (pool_fee.rs).
    ///
    /// Unknown `fee_on` values are rejected. The docs define only
    /// FromInput (0), Token0Only (1), and Token1Only (2).
    pub fn is_fee_on_input(&self, zero_for_one: bool) -> ArbResult<bool> {
        match self.fee_on {
            FEE_ON_FROM_INPUT => Ok(true),
            FEE_ON_TOKEN0_ONLY => Ok(zero_for_one),
            FEE_ON_TOKEN1_ONLY => Ok(!zero_for_one),
            other => Err(AdapterRejection::PoolState(format!(
                "clmm fee_on {other} is not 0, 1, or 2"
            ))
            .into()),
        }
    }
}

// ---------------------------------------------------------------------------
// AmmConfig
// ---------------------------------------------------------------------------

/// Decoded CLMM `AmmConfig` (rates are u32, denominated in 1e6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClmmAmmConfig {
    pub protocol_fee_rate: u32,
    pub trade_fee_rate: u32,
    pub fund_fee_rate: u32,
}

impl ClmmAmmConfig {
    /// Packed layout (absolute offsets, verified against the official
    /// `AmmConfig` field order and `AmmConfig::LEN = 117`): disc@0, bump@8,
    /// index@9, owner@11, protocol_fee_rate@43, trade_fee_rate@47,
    /// tick_spacing@51, fund_fee_rate@53.
    pub fn decode(data: &[u8]) -> ArbResult<Self> {
        // RC-07: the Anchor discriminator is part of account validation;
        // rate bytes from a foreign account must never be trusted.
        require_discriminator(data, CLMM_AMM_CONFIG_DISC)?;
        if data.len() < CLMM_AMM_CONFIG_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: CLMM_AMM_CONFIG_LEN,
                got: data.len(),
            }));
        }
        let rate = |off: usize| -> ArbResult<u32> {
            let bytes = data
                .get(off..off + 4)
                .ok_or(ArbError::Decode(DecodeError::TooShort {
                    need: off + 4,
                    got: data.len(),
                }))?;
            Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| {
                ArbError::Decode(DecodeError::TooShort {
                    need: off + 4,
                    got: data.len(),
                })
            })?))
        };
        let config = Self {
            protocol_fee_rate: rate(43)?,
            trade_fee_rate: rate(47)?,
            fund_fee_rate: rate(53)?,
        };
        // RC-07: rates are denominated in 1e6. `trade_fee_rate >= 1e6`
        // underflows `FEE_DENOM - fee_rate` in the swap step (panic under
        // overflow-checks), and protocol+fund shares above 1e6 are corrupt.
        if config.trade_fee_rate >= 1_000_000 {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "amm_config.trade_fee_rate",
                reason: "trade fee rate must be < 1_000_000 (1e6 denomination)".to_string(),
            }));
        }
        if u64::from(config.protocol_fee_rate) + u64::from(config.fund_fee_rate) > 1_000_000 {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "amm_config.protocol+fund_fee_rate",
                reason: "protocol + fund fee rates exceed 1_000_000 (1e6 denomination)".to_string(),
            }));
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_rate_rejects_corrupt_base_fee_above_cap() {
        let info = ClmmDynamicFeeInfo {
            volatility_accumulator: 0,
            filter_period: 1,
            decay_period: 10,
            reduction_factor: 5000,
            dynamic_fee_control: 1000,
            max_volatility_accumulator: 100_000,
            last_update_timestamp: 0,
            tick_spacing_index_reference: 0,
            volatility_reference: 0,
        };
        assert_eq!(info.fee_rate(10, 2_500).unwrap(), 2_500);
        assert_eq!(info.fee_rate(10, 100_000).unwrap(), 100_000);
        let err = info.fee_rate(10, 100_001).unwrap_err();
        assert!(err.to_string().contains("exceeds 100_000 cap"), "{err}");
    }
}
