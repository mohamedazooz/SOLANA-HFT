//! Raydium CLMM (AMM v3) math, state decoding, and the exact-input swap walk.
//!
//! Everything here is an exact integer port of the on-chain program at
//! raydium-io/raydium-clmm @ `6d7a0f82`:
//! - `libraries/tick_math.rs`: `get_sqrt_price_at_tick` (19 magic-constant
//!   Q64.64 powers) and `get_tick_at_sqrt_price` (exact 16-bit refinement).
//! - `libraries/sqrt_price_math.rs`: next-price functions with the on-chain
//!   rounding directions and overflow fallbacks.
//! - `libraries/liquidity_math.rs`: `get_delta_amounts_for_swap`
//!   shared-intermediate form, with the on-chain `MaxTokenOverflow` surfaced
//!   as a typed error instead of a string match.
//! - `libraries/swap_math.rs`: `compute_swap` base-input branch.
//! - `instructions/swap.rs`: `swap_internal` exact-input walk, including
//!   dynamic-fee reference decay, per-tick-spacing accumulator updates,
//!   spacing-bounded fee recalculation and the quadratic fee-rate cap.
//! - `states/tickarray_bitmap_extension.rs`: default-bitmap overflow
//!   navigation over the 14 positive / 14 negative extension bitmaps.
//!
//! No floats, no approximations; intermediates computed in U256/U512 by the
//! on-chain code are reproduced here with checked `U256`/`U512` helpers
//! (crate::u256). Behaviours not yet reproduced - limit orders on ticks -
//! remain hard typed rejections.

use arb_errors::{ArbError, ArbResult, DecodeError};
use solana_pubkey::Pubkey;

use crate::u256::{mul_div_ceil_256, mul_div_floor_256, U256};
use crate::{
    read_i128, read_i32, read_pubkey, read_u128, read_u64, require_discriminator,
    CLMM_AMM_CONFIG_LEN, CLMM_BITMAP_EXTENSION_DISC, CLMM_BITMAP_EXTENSION_LEN, CLMM_POOL_DISC,
    CLMM_POOL_STATE_LEN, CLMM_TICK_ARRAY_DISC, CLMM_TICK_ARRAY_LEN,
};

const Q64: u128 = 1u128 << 64;
pub(crate) const MIN_TICK: i32 = -443636;
const MAX_TICK: i32 = 443636;
pub(crate) const MIN_SQRT_PRICE_X64: u128 = 4295048016;
pub(crate) const MAX_SQRT_PRICE_X64: u128 = 79226673521066979257578248091;
/// `TICK_ARRAY_SIZE`.
const TICK_ARRAY_SIZE: i32 = 60;
/// `TICK_ARRAY_BITMAP_SIZE`.
const TICK_ARRAY_BITMAP_SIZE: i32 = 512;
/// `EXTENSION_TICKARRAY_BITMAP_SIZE`: 14 bitmaps per side.
const EXTENSION_BITMAP_COUNT: usize = 14;
/// `FEE_RATE_DENOMINATOR_VALUE` of the clmm program (u32 rates).
const FEE_DENOM: u32 = 1_000_000;
/// Safety bound on the swap-walk step count. A healthy pool consumes the
/// input in a handful of steps per tick crossed; hitting this bound means a
/// degenerate or corrupted state and the walk is rejected, never spun.
const MAX_WALK_STEPS: usize = 4096;

/// `PoolStatusBitIndex::Swap` (bit 4): `get_status_by_bit` requires the bit
/// to be CLEAR for swaps (`status & bit == 0`).
const STATUS_SWAP_BIT: u8 = 1 << 4;

/// `fee_on` values: 0 = FromInput, 1 = Token0Only, 2 = Token1Only.
const FEE_ON_FROM_INPUT: u8 = 0;
const FEE_ON_TOKEN0_ONLY: u8 = 1;
const FEE_ON_TOKEN1_ONLY: u8 = 2;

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
    pub open_time: u64,
    /// `dynamic_fee_info != default` (pool has dynamic fee enabled).
    pub dynamic_fee_enabled: bool,
    pub dynamic_fee_info: Option<ClmmDynamicFeeInfo>,
    /// `tick_array_bitmap`: 1024 bits of initialized tick-array starts.
    pub tick_array_bitmap: Bitmap1024,
}

mod pool_layout {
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
        let u16_at = |o: usize| u16::from_le_bytes(data[o..o + 2].try_into().expect("2 bytes"));
        let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().expect("4 bytes"));
        let i32_at = |o: usize| i32::from_le_bytes(data[o..o + 4].try_into().expect("4 bytes"));
        let info = Self {
            filter_period: u16_at(0),
            decay_period: u16_at(2),
            reduction_factor: u16_at(4),
            dynamic_fee_control: u32_at(6),
            max_volatility_accumulator: u32_at(10),
            tick_spacing_index_reference: i32_at(14),
            volatility_reference: u32_at(18),
            volatility_accumulator: u32_at(22),
            last_update_timestamp: u64::from_le_bytes(data[26..34].try_into().expect("8 bytes")),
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

    fn update_reference(&mut self, tick_spacing_index: i32, timestamp: i64) {
        let now = u64::try_from(timestamp).unwrap_or(0);
        let elapsed = now.saturating_sub(self.last_update_timestamp);
        // Match Raydium's on-chain and SDK V2 strict time windows:
        // elapsed < filter_period => no update;
        // filter_period <= elapsed < decay_period => decay;
        // elapsed >= decay_period => reset.
        if elapsed < u64::from(self.filter_period) {
            return;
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
    }

    fn update_accumulator(&mut self, tick_spacing_index: i32) -> ArbResult<()> {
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

    fn fee_rate(&self, tick_spacing: u16, base_fee_rate: u32) -> ArbResult<u32> {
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
        Ok(base_fee_rate.saturating_add(surcharge).min(100_000))
    }
}

fn tick_spacing_index_from_tick(tick: i32, spacing: u16) -> i32 {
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
            data[pool_layout::TICK_SPACING..pool_layout::TICK_SPACING + 2]
                .try_into()
                .expect("2 bytes"),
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
    pub fn is_fee_on_input(&self, zero_for_one: bool) -> bool {
        match self.fee_on {
            FEE_ON_FROM_INPUT => true,
            FEE_ON_TOKEN0_ONLY => zero_for_one,
            FEE_ON_TOKEN1_ONLY => !zero_for_one,
            _ => true,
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
            Ok(u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
        };
        Ok(Self {
            protocol_fee_rate: rate(43)?,
            trade_fee_rate: rate(47)?,
            fund_fee_rate: rate(53)?,
        })
    }
}

// ---------------------------------------------------------------------------
// TickState / TickArrayState
// ---------------------------------------------------------------------------

/// Decoded CLMM `TickState` (168 bytes, packed): tick@0, liquidity_net@4,
/// liquidity_gross@20, fee growths@36..68, reward growths@68..116,
/// order_phase@116, orders_amount@124, part_filled_orders_remaining@132,
/// unfilled_ratio_x64@140, padding@156.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClmmTickState {
    pub tick: i32,
    pub liquidity_net: i128,
    pub liquidity_gross: u128,
    orders_amount: u64,
    part_filled_orders_remaining: u64,
}

impl ClmmTickState {
    pub const LEN: usize = 168;

    fn decode(data: &[u8], offset: usize) -> ArbResult<Self> {
        Ok(Self {
            tick: read_i32(data, offset)?,
            liquidity_net: read_i128(data, offset + 4)?,
            liquidity_gross: read_u128(data, offset + 20)?,
            orders_amount: read_u64(data, offset + 124)?,
            part_filled_orders_remaining: read_u64(data, offset + 132)?,
        })
    }

    /// `is_initialized` = has liquidity or has limit orders.
    fn is_initialized(&self) -> bool {
        self.liquidity_gross != 0 || self.has_limit_orders()
    }

    fn has_liquidity(&self) -> bool {
        self.liquidity_gross != 0
    }

    /// `orders_amount > 0 || part_filled_orders_remaining > 0`
    /// (tick_array.rs `has_limit_orders`).
    fn has_limit_orders(&self) -> bool {
        self.orders_amount > 0 || self.part_filled_orders_remaining > 0
    }
}

/// Decoded CLMM `TickArrayState` (10240 bytes, packed): pool_id@8,
/// start_tick_index@40, ticks[60]@44 (168 bytes each).
#[derive(Debug, Clone)]
pub struct ClmmTickArrayState {
    pub pool_id: Pubkey,
    pub start_tick_index: i32,
    pub ticks: Vec<ClmmTickState>,
}

impl ClmmTickArrayState {
    pub fn decode(data: &[u8]) -> ArbResult<Self> {
        if data.len() < CLMM_TICK_ARRAY_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: CLMM_TICK_ARRAY_LEN,
                got: data.len(),
            }));
        }
        require_discriminator(data, CLMM_TICK_ARRAY_DISC)?;
        let pool_id = read_pubkey(data, 8)?;
        let start_tick_index = read_i32(data, 40)?;
        let mut ticks = Vec::with_capacity(TICK_ARRAY_SIZE as usize);
        for i in 0..TICK_ARRAY_SIZE as usize {
            ticks.push(ClmmTickState::decode(data, 44 + i * ClmmTickState::LEN)?);
        }
        Ok(Self {
            pool_id,
            start_tick_index,
            ticks,
        })
    }

    /// `TickArrayState::get_array_start_index` (floor division, exact).
    pub fn get_array_start_index(tick_index: i32, tick_spacing: u16) -> i32 {
        let ticks_in_array = TICK_ARRAY_SIZE * i32::from(tick_spacing);
        let mut start = tick_index / ticks_in_array;
        if tick_index < 0 && tick_index % ticks_in_array != 0 {
            start -= 1;
        }
        start * ticks_in_array
    }

    /// `tick_count`.
    fn tick_count(tick_spacing: u16) -> i32 {
        TICK_ARRAY_SIZE * i32::from(tick_spacing)
    }

    /// `check_is_valid_start_index`.
    fn check_is_valid_start_index(tick_index: i32, tick_spacing: u16) -> bool {
        if !(MIN_TICK..=MAX_TICK).contains(&tick_index) {
            if tick_index > MAX_TICK {
                return false;
            }
            let min_start_index = Self::get_array_start_index(MIN_TICK, tick_spacing);
            return tick_index == min_start_index;
        }
        tick_index % Self::tick_count(tick_spacing) == 0
    }

    /// `next_initialized_tick` within this array (none when the current tick
    /// belongs to another array).
    fn next_initialized_tick(
        &self,
        current_tick_index: i32,
        tick_spacing: u16,
        zero_for_one: bool,
    ) -> Option<ClmmTickState> {
        let current_tick_array_start_index =
            Self::get_array_start_index(current_tick_index, tick_spacing);
        if current_tick_array_start_index != self.start_tick_index {
            return None;
        }
        let offset_in_array =
            (current_tick_index - self.start_tick_index) / i32::from(tick_spacing);
        let found_index = if zero_for_one {
            (0..=offset_in_array)
                .rev()
                .find(|&i| self.ticks[i as usize].is_initialized())
        } else {
            ((offset_in_array + 1)..TICK_ARRAY_SIZE)
                .find(|&i| self.ticks[i as usize].is_initialized())
        }?;
        Some(self.ticks[found_index as usize])
    }

    /// `first_initialized_tick`.
    fn first_initialized_tick(&self, zero_for_one: bool) -> Option<ClmmTickState> {
        if zero_for_one {
            self.ticks
                .iter()
                .rev()
                .find(|t| t.is_initialized())
                .copied()
        } else {
            self.ticks.iter().find(|t| t.is_initialized()).copied()
        }
    }
}

/// PDA of `["tick_array", pool_id, start_tick_index.to_be_bytes()]`.
pub fn derive_tick_array_pda(pool: &Pubkey, start_tick_index: i32, program: &Pubkey) -> Pubkey {
    let (pda, _) = Pubkey::find_program_address(
        &[
            b"tick_array",
            pool.as_ref(),
            &start_tick_index.to_be_bytes(),
        ],
        program,
    );
    pda
}

/// PDA of `["pool_tick_array_bitmap_extension", pool_id]`.
pub fn derive_bitmap_extension_pda(pool: &Pubkey, program: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"pool_tick_array_bitmap_extension", pool.as_ref()],
        program,
    )
}

// ---------------------------------------------------------------------------
// Bitmaps: default 1024-bit in-pool bitmap and 512-bit extension bitmaps
// ---------------------------------------------------------------------------

/// Default (in-pool) tick-array bitmap: `[u64; 16]` as a 1024-bit
/// little-endian-limb integer (`U1024` in the on-chain source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bitmap1024 {
    limbs: [u64; 16],
}

impl Bitmap1024 {
    pub fn from_limbs(limbs: [u64; 16]) -> Self {
        Self { limbs }
    }

    /// Raw limbs (little-endian u64 words), for pool-data construction.
    pub fn limbs(&self) -> &[u64; 16] {
        &self.limbs
    }

    /// Decode from pool bytes at `offset` (128 bytes, LE u64 limbs).
    pub fn decode(data: &[u8], offset: usize) -> ArbResult<Self> {
        let mut limbs = [0u64; 16];
        for (i, limb) in limbs.iter_mut().enumerate() {
            *limb = read_u64(data, offset + i * 8)?;
        }
        Ok(Self { limbs })
    }

    pub fn bit(&self, index: usize) -> bool {
        (self.limbs[index / 64] >> (index % 64)) & 1 == 1
    }

    /// Number of leading zero bits of the 1024-bit value.
    pub fn leading_zeros(&self) -> u32 {
        for (i, limb) in self.limbs.iter().enumerate().rev() {
            if *limb != 0 {
                return ((15 - i) as u32) * 64 + limb.leading_zeros();
            }
        }
        1024
    }

    /// Number of trailing zero bits of the 1024-bit value.
    pub fn trailing_zeros(&self) -> u32 {
        for (i, limb) in self.limbs.iter().enumerate() {
            if *limb != 0 {
                return (i as u32) * 64 + limb.trailing_zeros();
            }
        }
        1024
    }

    pub fn is_zero(&self) -> bool {
        self.limbs.iter().all(|l| *l == 0)
    }

    /// Logical shift left by `shift` bits (toward more significant bits).
    pub fn shift_left(&self, shift: usize) -> Self {
        if shift >= 1024 {
            return Self { limbs: [0; 16] };
        }
        let mut out = [0u64; 16];
        let (limb_shift, bit_shift) = (shift / 64, shift % 64);
        for i in (0..16).rev() {
            if i < limb_shift {
                break;
            }
            let mut value = self.limbs[i - limb_shift] << bit_shift;
            if bit_shift > 0 && i > limb_shift {
                value |= self.limbs[i - limb_shift - 1] >> (64 - bit_shift);
            }
            out[i] = value;
        }
        Self { limbs: out }
    }

    /// Logical shift right by `shift` bits.
    pub fn shift_right(&self, shift: usize) -> Self {
        if shift >= 1024 {
            return Self { limbs: [0; 16] };
        }
        let mut out = [0u64; 16];
        let (limb_shift, bit_shift) = (shift / 64, shift % 64);
        for i in 0..16 {
            if i + limb_shift >= 16 {
                break;
            }
            let mut value = self.limbs[i + limb_shift] >> bit_shift;
            if bit_shift > 0 && i + limb_shift + 1 < 16 {
                value |= self.limbs[i + limb_shift + 1] << (64 - bit_shift);
            }
            out[i] = value;
        }
        Self { limbs: out }
    }
}

/// Extension tick-array bitmap: `[u64; 8]` as a 512-bit little-endian-limb
/// integer (`U512` = `TickArryBitmap` in the on-chain source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bitmap512 {
    limbs: [u64; 8],
}

impl Bitmap512 {
    pub fn from_limbs(limbs: [u64; 8]) -> Self {
        Self { limbs }
    }

    fn decode(data: &[u8], offset: usize) -> ArbResult<Self> {
        let mut limbs = [0u64; 8];
        for (i, limb) in limbs.iter_mut().enumerate() {
            *limb = read_u64(data, offset + i * 8)?;
        }
        Ok(Self { limbs })
    }

    pub fn bit(&self, index: usize) -> bool {
        (self.limbs[index / 64] >> (index % 64)) & 1 == 1
    }

    pub fn set_bit(&mut self, index: usize) {
        self.limbs[index / 64] |= 1u64 << (index % 64);
    }

    pub fn leading_zeros(&self) -> u32 {
        for (i, limb) in self.limbs.iter().enumerate().rev() {
            if *limb != 0 {
                return ((7 - i) as u32) * 64 + limb.leading_zeros();
            }
        }
        512
    }

    pub fn trailing_zeros(&self) -> u32 {
        for (i, limb) in self.limbs.iter().enumerate() {
            if *limb != 0 {
                return (i as u32) * 64 + limb.trailing_zeros();
            }
        }
        512
    }

    pub fn is_zero(&self) -> bool {
        self.limbs.iter().all(|l| *l == 0)
    }

    pub fn shift_left(&self, shift: usize) -> Self {
        if shift >= 512 {
            return Self { limbs: [0; 8] };
        }
        let mut out = [0u64; 8];
        let (limb_shift, bit_shift) = (shift / 64, shift % 64);
        for i in (0..8).rev() {
            if i < limb_shift {
                break;
            }
            let mut value = self.limbs[i - limb_shift] << bit_shift;
            if bit_shift > 0 && i > limb_shift {
                value |= self.limbs[i - limb_shift - 1] >> (64 - bit_shift);
            }
            out[i] = value;
        }
        Self { limbs: out }
    }

    pub fn shift_right(&self, shift: usize) -> Self {
        if shift >= 512 {
            return Self { limbs: [0; 8] };
        }
        let mut out = [0u64; 8];
        let (limb_shift, bit_shift) = (shift / 64, shift % 64);
        for i in 0..8 {
            if i + limb_shift >= 8 {
                break;
            }
            let mut value = self.limbs[i + limb_shift] >> bit_shift;
            if bit_shift > 0 && i + limb_shift + 1 < 8 {
                value |= self.limbs[i + limb_shift + 1] << (64 - bit_shift);
            }
            out[i] = value;
        }
        Self { limbs: out }
    }
}

// ---------------------------------------------------------------------------
// TickArrayBitmapExtension
// ---------------------------------------------------------------------------

/// Decoded CLMM `TickArrayBitmapExtension` (1832 bytes): pool_id@8,
/// positive_tick_array_bitmap[14]@40 (64 bytes each),
/// negative_tick_array_bitmap[14]@936.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClmmBitmapExtension {
    pub pool_id: Pubkey,
    pub positive: [Bitmap512; EXTENSION_BITMAP_COUNT],
    pub negative: [Bitmap512; EXTENSION_BITMAP_COUNT],
}

impl ClmmBitmapExtension {
    pub fn decode(data: &[u8]) -> ArbResult<Self> {
        if data.len() < CLMM_BITMAP_EXTENSION_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: CLMM_BITMAP_EXTENSION_LEN,
                got: data.len(),
            }));
        }
        require_discriminator(data, CLMM_BITMAP_EXTENSION_DISC)?;
        let mut positive = [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT];
        for (i, bmp) in positive.iter_mut().enumerate() {
            *bmp = Bitmap512::decode(data, 40 + i * 64)?;
        }
        let mut negative = [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT];
        for (i, bmp) in negative.iter_mut().enumerate() {
            *bmp = Bitmap512::decode(data, 936 + i * 64)?;
        }
        Ok(Self {
            pool_id: read_pubkey(data, 8)?,
            positive,
            negative,
        })
    }

    fn get_bitmap(&self, tick_index: i32, tick_spacing: u16) -> ArbResult<(usize, Bitmap512)> {
        let offset = get_bitmap_offset(tick_index, tick_spacing)?;
        if tick_index < 0 {
            Ok((offset, self.negative[offset]))
        } else {
            Ok((offset, self.positive[offset]))
        }
    }

    /// `TickArrayBitmapExtension::check_tick_array_is_initialized`.
    pub fn check_tick_array_is_initialized(
        &self,
        tick_array_start_index: i32,
        tick_spacing: u16,
    ) -> ArbResult<(bool, i32)> {
        let (_, tickarray_bitmap) = self.get_bitmap(tick_array_start_index, tick_spacing)?;
        let offset_in_bitmap = tick_array_offset_in_bitmap(tick_array_start_index, tick_spacing);
        let initialized = tickarray_bitmap.bit(offset_in_bitmap as usize);
        Ok((initialized, tick_array_start_index))
    }

    /// `TickArrayBitmapExtension::next_initialized_tick_array_from_one_bitmap`.
    pub fn next_initialized_tick_array_from_one_bitmap(
        &self,
        last_tick_array_start_index: i32,
        tick_spacing: u16,
        zero_for_one: bool,
    ) -> ArbResult<(bool, i32)> {
        let multiplier = ClmmTickArrayState::tick_count(tick_spacing);
        let next_tick_array_start_index = if zero_for_one {
            last_tick_array_start_index - multiplier
        } else {
            last_tick_array_start_index + multiplier
        };
        let min_tick_array_start_index =
            ClmmTickArrayState::get_array_start_index(MIN_TICK, tick_spacing);
        let max_tick_array_start_index =
            ClmmTickArrayState::get_array_start_index(MAX_TICK, tick_spacing);

        if next_tick_array_start_index < min_tick_array_start_index
            || next_tick_array_start_index > max_tick_array_start_index
        {
            return Ok((false, next_tick_array_start_index));
        }

        let (_, tickarray_bitmap) = self.get_bitmap(next_tick_array_start_index, tick_spacing)?;

        Ok(next_initialized_tick_array_in_bitmap(
            tickarray_bitmap,
            next_tick_array_start_index,
            tick_spacing,
            zero_for_one,
        ))
    }
}

/// `TickArrayBitmapExtension::check_extension_boundary`: the extension only
/// covers ticks OUTSIDE the default-bitmap range.
fn check_extension_boundary(tick_index: i32, tick_spacing: u16) -> ArbResult<()> {
    let positive_tick_boundary = max_tick_in_tickarray_bitmap(tick_spacing);
    let negative_tick_boundary = -positive_tick_boundary;
    if positive_tick_boundary >= MAX_TICK {
        return Err(ArbError::Protocol(
            "extension not applicable: default bitmap spans full tick range".into(),
        ));
    }
    if negative_tick_boundary <= MIN_TICK {
        return Err(ArbError::Protocol(
            "extension not applicable: default bitmap spans full tick range".into(),
        ));
    }
    if tick_index >= negative_tick_boundary && tick_index < positive_tick_boundary {
        return Err(ArbError::Protocol(format!(
            "tick {tick_index} inside default bitmap boundary (extension not applicable)"
        )));
    }
    Ok(())
}

/// `TickArrayBitmapExtension::get_bitmap_offset`.
fn get_bitmap_offset(tick_index: i32, tick_spacing: u16) -> ArbResult<usize> {
    if !ClmmTickArrayState::check_is_valid_start_index(tick_index, tick_spacing) {
        return Err(ArbError::Protocol(format!(
            "invalid tick array start index {tick_index}"
        )));
    }
    check_extension_boundary(tick_index, tick_spacing)?;
    let ticks_in_one_bitmap = max_tick_in_tickarray_bitmap(tick_spacing);
    let abs = tick_index.unsigned_abs();
    let mut offset = abs / ticks_in_one_bitmap.unsigned_abs() - 1;
    if tick_index < 0 && abs % ticks_in_one_bitmap.unsigned_abs() == 0 {
        offset -= 1;
    }
    usize::try_from(offset).map_err(|_| ArbError::Protocol("bitmap offset underflow".into()))
}

/// `TickArrayBitmapExtension::tick_array_offset_in_bitmap`.
fn tick_array_offset_in_bitmap(tick_array_start_index: i32, tick_spacing: u16) -> i32 {
    let ticks_in_one_bitmap = max_tick_in_tickarray_bitmap(tick_spacing);
    let m = tick_array_start_index.unsigned_abs() % ticks_in_one_bitmap.unsigned_abs();
    let mut offset = m / ClmmTickArrayState::tick_count(tick_spacing).unsigned_abs();
    if tick_array_start_index < 0 && m != 0 {
        offset = TICK_ARRAY_BITMAP_SIZE.unsigned_abs() - offset;
    }
    i32::try_from(offset).expect("bitmap offset fits i32")
}

/// `tick_array_bit_map::get_bitmap_tick_boundary`.
fn get_bitmap_tick_boundary(tick_array_start_index: i32, tick_spacing: u16) -> (i32, i32) {
    let ticks_in_one_bitmap = max_tick_in_tickarray_bitmap(tick_spacing);
    let mut m = tick_array_start_index.unsigned_abs() / ticks_in_one_bitmap.unsigned_abs();
    if tick_array_start_index < 0
        && tick_array_start_index.unsigned_abs() % ticks_in_one_bitmap.unsigned_abs() != 0
    {
        m += 1;
    }
    let min_value =
        i32::try_from(m * ticks_in_one_bitmap.unsigned_abs()).expect("bitmap boundary fits i32");
    if tick_array_start_index < 0 {
        (-min_value, -min_value + ticks_in_one_bitmap)
    } else {
        (min_value, min_value + ticks_in_one_bitmap)
    }
}

/// `TickArrayBitmapExtension::next_initialized_tick_array_in_bitmap`.
fn next_initialized_tick_array_in_bitmap(
    tickarray_bitmap: Bitmap512,
    next_tick_array_start_index: i32,
    tick_spacing: u16,
    zero_for_one: bool,
) -> (bool, i32) {
    let (bitmap_min_tick_boundary, bitmap_max_tick_boundary) =
        get_bitmap_tick_boundary(next_tick_array_start_index, tick_spacing);
    let offset_in_bitmap = tick_array_offset_in_bitmap(next_tick_array_start_index, tick_spacing);
    if zero_for_one {
        let offset_bit_map =
            tickarray_bitmap.shift_left((TICK_ARRAY_BITMAP_SIZE - 1 - offset_in_bitmap) as usize);
        if offset_bit_map.is_zero() {
            (false, bitmap_min_tick_boundary)
        } else {
            let next_bit = i32::from(offset_bit_map.leading_zeros() as u16);
            let next_array_start_index = next_tick_array_start_index
                - next_bit * ClmmTickArrayState::tick_count(tick_spacing);
            (true, next_array_start_index)
        }
    } else {
        let offset_bit_map = tickarray_bitmap.shift_right(offset_in_bitmap as usize);
        if offset_bit_map.is_zero() {
            (
                false,
                bitmap_max_tick_boundary - ClmmTickArrayState::tick_count(tick_spacing),
            )
        } else {
            let next_bit = i32::from(offset_bit_map.trailing_zeros() as u16);
            let next_array_start_index = next_tick_array_start_index
                + next_bit * ClmmTickArrayState::tick_count(tick_spacing);
            (true, next_array_start_index)
        }
    }
}

// ---------------------------------------------------------------------------
// Default (in-pool) bitmap navigation
// ---------------------------------------------------------------------------

/// `check_current_tick_array_is_initialized` (tick_array_bit_map.rs).
pub fn check_current_tick_array_is_initialized(
    bit_map: Bitmap1024,
    tick_current: i32,
    tick_spacing: u16,
) -> ArbResult<(bool, i32)> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick_current) {
        return Err(ArbError::Protocol(format!(
            "tick {tick_current} out of bitmap boundary"
        )));
    }
    let multiplier = i32::from(tick_spacing) * TICK_ARRAY_SIZE;
    let mut compressed = tick_current / multiplier + 512;
    if tick_current < 0 && tick_current % multiplier != 0 {
        compressed -= 1;
    }
    let bit_pos = usize::try_from(compressed.unsigned_abs()).expect("compressed fits usize");
    let initialized = bit_map.bit(bit_pos);
    Ok((initialized, (compressed - 512) * multiplier))
}

/// `tick_array_bit_map::next_initialized_tick_array_start_index` over the
/// in-pool bitmap only. `Ok(None)` means "not found in the default bitmap":
/// the caller must either consult the extension account or conclude the
/// direction is exhausted.
pub fn next_initialized_tick_array_start_index(
    bit_map: Bitmap1024,
    last_tick_array_start_index: i32,
    tick_spacing: u16,
    zero_for_one: bool,
) -> ArbResult<Option<i32>> {
    let tick_boundary = i32::from(tick_spacing) * TICK_ARRAY_SIZE * TICK_ARRAY_BITMAP_SIZE;
    let next_tick_array_start_index = if zero_for_one {
        last_tick_array_start_index - ClmmTickArrayState::tick_count(tick_spacing)
    } else {
        last_tick_array_start_index + ClmmTickArrayState::tick_count(tick_spacing)
    };

    if next_tick_array_start_index < -tick_boundary || next_tick_array_start_index >= tick_boundary
    {
        return Ok(None);
    }

    let multiplier = i32::from(tick_spacing) * TICK_ARRAY_SIZE;
    let mut compressed = next_tick_array_start_index / multiplier + 512;
    if next_tick_array_start_index < 0 && next_tick_array_start_index % multiplier != 0 {
        compressed -= 1;
    }
    let bit_pos = usize::try_from(compressed.unsigned_abs()).expect("compressed fits usize");
    Ok(if zero_for_one {
        let shifted = bit_map.shift_left(1024 - bit_pos - 1);
        if shifted.is_zero() {
            None
        } else {
            let next_bit = i32::try_from(shifted.leading_zeros()).expect("fits");
            Some((i32::try_from(bit_pos).expect("fits") - next_bit - 512) * multiplier)
        }
    } else {
        let shifted = bit_map.shift_right(bit_pos);
        if shifted.is_zero() {
            None
        } else {
            let next_bit = i32::try_from(shifted.trailing_zeros()).expect("fits");
            Some((i32::try_from(bit_pos).expect("fits") + next_bit - 512) * multiplier)
        }
    })
}

/// `max_tick_in_tickarray_bitmap`.
fn max_tick_in_tickarray_bitmap(tick_spacing: u16) -> i32 {
    i32::from(tick_spacing) * TICK_ARRAY_SIZE * TICK_ARRAY_BITMAP_SIZE
}

/// `PoolState::tick_array_start_index_range` (default-bitmap bounds).
fn tick_array_start_index_range(tick_spacing: u16) -> (i32, i32) {
    let mut max_tick_boundary = max_tick_in_tickarray_bitmap(tick_spacing);
    let mut min_tick_boundary = -max_tick_boundary;
    if max_tick_boundary > MAX_TICK {
        max_tick_boundary = ClmmTickArrayState::get_array_start_index(MAX_TICK, tick_spacing)
            + ClmmTickArrayState::tick_count(tick_spacing);
    }
    if min_tick_boundary < MIN_TICK {
        min_tick_boundary = ClmmTickArrayState::get_array_start_index(MIN_TICK, tick_spacing);
    }
    (min_tick_boundary, max_tick_boundary)
}

/// `PoolState::is_overflow_default_tickarray_bitmap`.
pub(crate) fn is_overflow_default_tickarray_bitmap(tick_index: i32, tick_spacing: u16) -> bool {
    let (min_boundary, max_boundary) = tick_array_start_index_range(tick_spacing);
    let start = ClmmTickArrayState::get_array_start_index(tick_index, tick_spacing);
    start >= max_boundary || start < min_boundary
}

// ---------------------------------------------------------------------------
// tick_math
// ---------------------------------------------------------------------------

/// `get_sqrt_price_at_tick` (tick_math.rs): 1.0001^(tick/2) as Q64.64,
/// exact magic-constant form.
pub fn get_sqrt_price_at_tick(tick: i32) -> ArbResult<u128> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return Err(ArbError::Protocol(format!(
            "tick {tick} outside [{MIN_TICK},{MAX_TICK}]"
        )));
    }
    let abs_tick = tick.unsigned_abs();
    let magic: [u128; 19] = [
        0xfffcb933bd6fb800,
        0xfff97272373d4000,
        0xfff2e50f5f657000,
        0xffe5caca7e10f000,
        0xffcb9843d60f7000,
        0xff973b41fa98e800,
        0xff2ea16466c9b000,
        0xfe5dee046a9a3800,
        0xfcbe86c7900bb000,
        0xf987a7253ac65800,
        0xf3392b0822bb6000,
        0xe7159475a2caf000,
        0xd097f3bdfd2f2000,
        0xa9f746462d9f8000,
        0x70d869a156f31c00,
        0x31be135f97ed3200,
        0x9aa508b5b85a500,
        0x5d6af8dedc582c,
        0x2216e584f5fa,
    ];

    // ratio = prod over set bits of magic[i-1], each step (ratio * magic) >> 64.
    // ratio < 2^128 and magic < 2^64, so each product fits 256 bits and the
    // shifted result fits u128.
    let mut ratio: u128 = if abs_tick & 0x1 != 0 { magic[0] } else { Q64 };
    for (i, m) in magic.iter().enumerate().skip(1) {
        if abs_tick & (1 << i) != 0 {
            let shifted = U256::from_u128(ratio)
                .checked_mul_u128(*m)
                .ok_or_else(|| ArbError::Protocol("tick math overflow".into()))?
                .checked_shr(64)
                .ok_or_else(|| ArbError::Protocol("tick math overflow".into()))?;
            ratio = u256_to_u128(shifted)
                .ok_or_else(|| ArbError::Protocol("tick math overflow".into()))?;
        }
    }

    if tick > 0 {
        ratio = u128::MAX / ratio;
    }
    Ok(ratio)
}

/// `get_tick_at_sqrt_price` (tick_math.rs): exact 16-bit-refinement port.
pub fn get_tick_at_sqrt_price(sqrt_price_x64: u128) -> ArbResult<i32> {
    if !(MIN_SQRT_PRICE_X64..MAX_SQRT_PRICE_X64).contains(&sqrt_price_x64) {
        return Err(ArbError::Protocol("sqrt price outside valid range".into()));
    }

    let msb: u32 = 128 - sqrt_price_x64.leading_zeros() - 1;
    let log2p_integer_x32 = (i128::from(msb) - 64) << 32;

    let mut bit: i128 = 0x8000_0000_0000_0000;
    let mut precision = 0u32;
    let mut log2p_fraction_x64: i128 = 0;
    let mut r = if msb >= 64 {
        sqrt_price_x64 >> (msb - 63)
    } else {
        sqrt_price_x64 << (63 - msb)
    };

    while bit > 0 && precision < 16 {
        r = r
            .checked_mul(r)
            .ok_or_else(|| ArbError::Protocol("tick math: r^2 overflow".into()))?;
        let is_r_more_than_two = u32::try_from(r >> 127).unwrap_or(1);
        r >>= 63 + is_r_more_than_two;
        log2p_fraction_x64 += bit * i128::from(is_r_more_than_two);
        bit >>= 1;
        precision += 1;
    }
    let log2p_fraction_x32 = log2p_fraction_x64 >> 32;
    let log2p_x32 = log2p_integer_x32 + log2p_fraction_x32;

    let log_sqrt_10001_x64 = log2p_x32 * 59543866431248i128;

    let tick_low = ((log_sqrt_10001_x64 - 184467440737095516i128) >> 64) as i32;
    let tick_high = ((log_sqrt_10001_x64 + 15793534762490258745i128) >> 64) as i32;

    if tick_low == tick_high {
        Ok(tick_low)
    } else if get_sqrt_price_at_tick(tick_high)? <= sqrt_price_x64 {
        Ok(tick_high)
    } else {
        Ok(tick_low)
    }
}

// ---------------------------------------------------------------------------
// sqrt_price_math
// ---------------------------------------------------------------------------

/// Narrow a checked `U256` to `u128` (the on-chain `as_u128` conversions).
fn u256_to_u128(v: U256) -> Option<u128> {
    if v.hi == 0 {
        Some(v.lo)
    } else {
        None
    }
}

/// `get_next_sqrt_price_from_amount_0_rounding_up` (sqrt_price_math.rs).
fn get_next_sqrt_price_from_amount_0_rounding_up(
    sqrt_price_x64: u128,
    liquidity: u128,
    amount: u64,
    add: bool,
) -> ArbResult<u128> {
    if amount == 0 {
        return Ok(sqrt_price_x64);
    }
    let numerator_1 = U256::from_u128(liquidity)
        .checked_shl(64)
        .ok_or_else(|| ArbError::Protocol("sqrt math: liquidity << 64 overflow".into()))?;
    let amount_u = U256::from_u128(u128::from(amount));
    if add {
        // `amount` is u64 and `sqrt_price_x64` < 2^128, so the product is
        // < 2^192 and never overflows U256.
        let product = amount_u
            .checked_mul_u128(sqrt_price_x64)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        if let Some(denominator) = numerator_1.checked_add(product) {
            if denominator >= numerator_1 {
                return mul_div_ceil_256(numerator_1, sqrt_price_x64, denominator)
                    .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()));
            }
        }
        // Fallback form: sqrt_p' = div_rounding_up(numerator_1,
        //                  numerator_1 / sqrt_p + amount).
        let div = numerator_1
            .checked_div(U256::from_u128(sqrt_price_x64))
            .ok_or_else(|| ArbError::Protocol("sqrt math: zero price".into()))?;
        let denom = div
            .checked_add(amount_u)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        let q = numerator_1
            .checked_div_ceil(denom)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        u256_to_u128(q).ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))
    } else {
        let product = amount_u
            .checked_mul_u128(sqrt_price_x64)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))?;
        let denominator = numerator_1
            .checked_sub(product)
            .ok_or_else(|| ArbError::Protocol("sqrt math: amount exceeds reserves".into()))?;
        mul_div_ceil_256(numerator_1, sqrt_price_x64, denominator)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))
    }
}

/// `get_next_sqrt_price_from_amount_1_rounding_down` (sqrt_price_math.rs).
fn get_next_sqrt_price_from_amount_1_rounding_down(
    sqrt_price_x64: u128,
    liquidity: u128,
    amount: u64,
    add: bool,
) -> ArbResult<u128> {
    if amount == 0 {
        return Ok(sqrt_price_x64);
    }
    if add {
        let quotient = mul_div_floor_u128(u128::from(amount), Q64, liquidity)
            .ok_or_else(|| ArbError::Protocol("sqrt math: zero liquidity".into()))?;
        sqrt_price_x64
            .checked_add(quotient)
            .ok_or_else(|| ArbError::Protocol("sqrt math overflow".into()))
    } else {
        let quotient = mul_div_ceil_u128(u128::from(amount), Q64, liquidity)
            .ok_or_else(|| ArbError::Protocol("sqrt math: zero liquidity".into()))?;
        sqrt_price_x64
            .checked_sub(quotient)
            .ok_or_else(|| ArbError::Protocol("sqrt math underflow".into()))
    }
}

/// `get_next_sqrt_price_from_input` (bounds-checked, exact).
fn get_next_sqrt_price_from_input(
    sqrt_price_x64: u128,
    liquidity: u128,
    amount_in: u64,
    zero_for_one: bool,
) -> ArbResult<u128> {
    if !(MIN_SQRT_PRICE_X64..MAX_SQRT_PRICE_X64).contains(&sqrt_price_x64) {
        return Err(ArbError::Protocol("sqrt price outside valid range".into()));
    }
    if liquidity == 0 {
        return Err(ArbError::Protocol("sqrt math: zero liquidity".into()));
    }
    if zero_for_one {
        get_next_sqrt_price_from_amount_0_rounding_up(sqrt_price_x64, liquidity, amount_in, true)
    } else {
        get_next_sqrt_price_from_amount_1_rounding_down(sqrt_price_x64, liquidity, amount_in, true)
    }
}

fn mul_div_floor_u128(a: u128, b: u128, d: u128) -> Option<u128> {
    let wide = U256::from_u128(a).checked_mul_u128(b)?;
    wide.checked_div(U256::from_u128(d)).and_then(u256_to_u128)
}

fn mul_div_ceil_u128(a: u128, b: u128, d: u128) -> Option<u128> {
    let wide = U256::from_u128(a).checked_mul_u128(b)?;
    wide.checked_div_ceil(U256::from_u128(d))
        .and_then(u256_to_u128)
}

// ---------------------------------------------------------------------------
// liquidity_math
// ---------------------------------------------------------------------------

/// Typed counterpart of `ErrorCode::MaxTokenOverflow`: the target price is
/// unreachable because the required amount exceeds u64. Callers treat it as
/// "partial step", never as a hard failure.
#[derive(Debug)]
pub enum ClmmAmountError {
    MaxTokenOverflow,
    Math(ArbError),
}

impl From<ArbError> for ClmmAmountError {
    fn from(e: ArbError) -> Self {
        ClmmAmountError::Math(e)
    }
}

impl From<ClmmAmountError> for ArbError {
    fn from(e: ClmmAmountError) -> Self {
        match e {
            ClmmAmountError::MaxTokenOverflow => {
                ArbError::Protocol("amount math: target not reachable at u64".into())
            }
            ClmmAmountError::Math(e) => e,
        }
    }
}

/// `add_delta` (liquidity_math.rs): signed liquidity delta with exact
/// overflow/underflow semantics (i128::MIN handled via `unsigned_abs`).
pub fn add_delta(x: u128, y: i128) -> ArbResult<u128> {
    if y < 0 {
        let z = x.wrapping_sub(y.unsigned_abs());
        if x <= z {
            return Err(ArbError::Protocol("liquidity sub overflow".into()));
        }
        Ok(z)
    } else {
        let z = x
            .checked_add(y.unsigned_abs())
            .ok_or_else(|| ArbError::Protocol("liquidity add overflow".into()))?;
        if z < x {
            return Err(ArbError::Protocol("liquidity add overflow".into()));
        }
        Ok(z)
    }
}

/// `get_delta_amounts_for_swap` (liquidity_math.rs, shared-intermediate form).
/// Returns `(amount_in, amount_out)`; input rounds up (input side), output
/// rounds down, per the on-chain convention.
pub(crate) fn get_delta_amounts_for_swap(
    sqrt_ratio_a_x64: u128,
    sqrt_ratio_b_x64: u128,
    liquidity: u128,
    zero_for_one: bool,
) -> Result<(u64, u64), ClmmAmountError> {
    let (lo, hi) = if sqrt_ratio_a_x64 > sqrt_ratio_b_x64 {
        (sqrt_ratio_b_x64, sqrt_ratio_a_x64)
    } else {
        (sqrt_ratio_a_x64, sqrt_ratio_b_x64)
    };
    if lo == 0 {
        return Err(ClmmAmountError::Math(ArbError::Protocol(
            "amount math: zero sqrt price".into(),
        )));
    }

    let sqrt_price_diff = hi - lo;
    let amount_1_x64 = U256::from_u128(liquidity)
        .checked_mul_u128(sqrt_price_diff)
        .ok_or(ClmmAmountError::Math(ArbError::Protocol(
            "amount math overflow".into(),
        )))?;
    let sqrt_price_product =
        U256::from_u128(lo)
            .checked_mul_u128(hi)
            .ok_or(ClmmAmountError::Math(ArbError::Protocol(
                "amount math overflow".into(),
            )))?;

    // amount_1_x64 * Q64 can reach 2^320, so the division runs on the
    // 512-bit intermediate (mul_div_*_256), never a checked_shl that could
    // overflow.
    let overflow = || ClmmAmountError::Math(ArbError::Protocol("amount math overflow".into()));
    // The 256-bit div helpers return Option<u128>; here None can only mean
    // the quotient exceeds u128 (the divisor is nonzero and, for CLMM sqrt
    // prices, < 2^192), which is the same "unreachable" condition.
    let to_u256 = |v: Option<u128>| -> Result<U256, ClmmAmountError> {
        v.map(U256::from_u128)
            .ok_or(ClmmAmountError::MaxTokenOverflow)
    };
    let (amount_in, amount_out) = if zero_for_one {
        let amount_in = to_u256(mul_div_ceil_256(amount_1_x64, Q64, sqrt_price_product))?;
        let amount_out = amount_1_x64.checked_shr(64).ok_or_else(overflow)?;
        (amount_in, amount_out)
    } else {
        let amount_in = amount_1_x64
            .checked_add(U256::from_u128(u128::from(u64::MAX)))
            .and_then(|v| v.checked_shr(64))
            .ok_or_else(overflow)?;
        let amount_out = to_u256(mul_div_floor_256(amount_1_x64, Q64, sqrt_price_product))?;
        (amount_in, amount_out)
    };

    // Narrow U256 -> u128 -> u64; any width above u64::MAX is exactly the
    // on-chain `MaxTokenOverflow` (target unreachable at u64 precision).
    let narrow = |v: U256| -> Result<u64, ClmmAmountError> {
        let wide = u256_to_u128(v).ok_or(ClmmAmountError::MaxTokenOverflow)?;
        u64::try_from(wide).map_err(|_| ClmmAmountError::MaxTokenOverflow)
    };
    let amount_in = narrow(amount_in)?;
    let amount_out = narrow(amount_out)?;
    Ok((amount_in, amount_out))
}

// ---------------------------------------------------------------------------
// swap_math (base-input branch of compute_swap)
// ---------------------------------------------------------------------------

/// Result of one swap step (base-input `compute_swap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapStep {
    pub sqrt_price_next_x64: u128,
    pub amount_in: u64,
    pub amount_out: u64,
    pub fee_amount: u64,
}

/// `compute_swap` (swap_math.rs), exact-input branch, exact port. `fee_rate`
/// is the total fee rate in 1e6 denomination.
pub fn compute_swap_step(
    sqrt_price_current_x64: u128,
    sqrt_price_target_x64: u128,
    liquidity: u128,
    amount_remaining: u64,
    fee_rate: u32,
    zero_for_one: bool,
    is_fee_on_input: bool,
) -> Result<SwapStep, ClmmAmountError> {
    let amount_for_price_calc: u64 = if is_fee_on_input {
        mul_div_floor_u128(
            u128::from(amount_remaining),
            u128::from(FEE_DENOM - fee_rate),
            u128::from(FEE_DENOM),
        )
        .and_then(|v| u64::try_from(v).ok())
        .ok_or_else(|| ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into())))?
    } else {
        amount_remaining
    };

    let max_reachable = match get_delta_amounts_for_swap(
        sqrt_price_target_x64,
        sqrt_price_current_x64,
        liquidity,
        zero_for_one,
    ) {
        Ok((amount_in_at_target, amount_out_at_target)) => {
            if u128::from(amount_for_price_calc) >= u128::from(amount_in_at_target) {
                Some((amount_in_at_target, amount_out_at_target))
            } else {
                None
            }
        }
        Err(ClmmAmountError::MaxTokenOverflow) => None,
        Err(e) => return Err(e),
    };

    let (sqrt_price_next, amount_in, amount_out) = if let Some((in_at_target, out_at_target)) =
        max_reachable
    {
        (sqrt_price_target_x64, in_at_target, out_at_target)
    } else {
        let sqrt_next = get_next_sqrt_price_from_input(
            sqrt_price_current_x64,
            liquidity,
            amount_for_price_calc,
            zero_for_one,
        )
        .map_err(ClmmAmountError::Math)?;
        let (amount_in, amount_out) =
            get_delta_amounts_for_swap(sqrt_next, sqrt_price_current_x64, liquidity, zero_for_one)?;
        (sqrt_next, amount_in, amount_out)
    };

    if zero_for_one && sqrt_price_next < sqrt_price_target_x64 {
        return Err(ClmmAmountError::Math(ArbError::Protocol(
            "swap math: price crossed target".into(),
        )));
    }
    if !zero_for_one && sqrt_price_next > sqrt_price_target_x64 {
        return Err(ClmmAmountError::Math(ArbError::Protocol(
            "swap math: price crossed target".into(),
        )));
    }

    if is_fee_on_input {
        let fee_amount = if sqrt_price_next != sqrt_price_target_x64 {
            amount_remaining.checked_sub(amount_in).ok_or_else(|| {
                ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into()))
            })?
        } else {
            mul_div_ceil_u128(
                u128::from(amount_in),
                u128::from(fee_rate),
                u128::from(FEE_DENOM - fee_rate),
            )
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into())))?
        };
        Ok(SwapStep {
            sqrt_price_next_x64: sqrt_price_next,
            amount_in,
            amount_out,
            fee_amount,
        })
    } else {
        // Fee from output: amount_out is gross output; fee = ceil(gross * r / 1e6)
        // and the user receives the net remainder. Partial steps (price moved
        // less than the input warrants) charge the full input; the sub-unit
        // excess goes to the pool (on-chain dust fix).
        let fee = mul_div_ceil_u128(
            u128::from(amount_out),
            u128::from(fee_rate),
            u128::from(FEE_DENOM),
        )
        .and_then(|v| u64::try_from(v).ok())
        .ok_or_else(|| ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into())))?;
        let net_out = amount_out.checked_sub(fee).ok_or_else(|| {
            ClmmAmountError::Math(ArbError::Protocol("swap math overflow".into()))
        })?;
        let amount_in = if sqrt_price_next != sqrt_price_target_x64 {
            amount_remaining
        } else {
            amount_in
        };
        Ok(SwapStep {
            sqrt_price_next_x64: sqrt_price_next,
            amount_in,
            amount_out: net_out,
            fee_amount: fee,
        })
    }
}

// ---------------------------------------------------------------------------
// Swap walk (instructions/swap.rs `swap_internal`, base-input, no dynamic fee)
// ---------------------------------------------------------------------------

/// Typed walk-level failures the adapter maps to `AdapterRejection`s.
#[derive(Debug)]
pub enum ClmmWalkError {
    /// No initialized tick array exists in the swap direction
    /// (on-chain `LiquidityInsufficient`).
    Exhausted,
    /// The walk needs more tick arrays than `max_tick_arrays`.
    ArrayBudgetExceeded,
    /// The walk crosses the default-bitmap boundary but no
    /// `TickArrayBitmapExtension` was supplied.
    MissingExtension,
    /// Any other, non-recoverable error.
    Fatal(ArbError),
}

impl From<ClmmAmountError> for ClmmWalkError {
    fn from(e: ClmmAmountError) -> Self {
        match e {
            ClmmAmountError::MaxTokenOverflow => ClmmWalkError::Fatal(ArbError::Protocol(
                "amount math: target not reachable at u64".into(),
            )),
            ClmmAmountError::Math(e) => ClmmWalkError::Fatal(e),
        }
    }
}

impl From<ClmmWalkError> for ArbError {
    fn from(e: ClmmWalkError) -> Self {
        match e {
            ClmmWalkError::Exhausted => {
                ArbError::Protocol("clmm: no initialized tick array in the swap direction".into())
            }
            ClmmWalkError::ArrayBudgetExceeded => {
                ArbError::Protocol("clmm: tick-array budget exceeded during swap walk".into())
            }
            ClmmWalkError::MissingExtension => ArbError::Protocol(
                "clmm: swap walk requires the tick-array bitmap extension".into(),
            ),
            ClmmWalkError::Fatal(e) => e,
        }
    }
}

/// Aggregated result of a full base-input walk, per `SwapInternalResult` +
/// `settle_amounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClmmSwapOutcome {
    /// Net token-0 delta of the pool (absorbed when positive).
    pub amount_0: u64,
    /// Net token-1 delta of the pool.
    pub amount_1: u64,
    /// Total AMM trade fee (lp + protocol + fund) on the fee-side token.
    pub trade_fee: u64,
    pub protocol_fee: u64,
    pub fund_fee: u64,
    /// Pool sqrt price (Q64.64) after the walk.
    pub sqrt_price_end_x64: u128,
    /// Tick-array start indices consumed by the walk, in order.
    pub tick_array_starts: Vec<i32>,
    /// First initialized tick selected by the swap walk.
    pub next_initialized_tick: Option<i32>,
}

/// Everything the walk needs beyond the decoded pool state. `load_tick_array`
/// is supplied by the adapter (it reads from the snapshot view, never RPC).
pub struct ClmmSwapContext<'a> {
    pub pool: &'a ClmmPoolState,
    pub pool_key: &'a Pubkey,
    pub config: ClmmAmmConfig,
    pub extension: Option<&'a ClmmBitmapExtension>,
    pub load_tick_array: &'a mut dyn FnMut(i32) -> ArbResult<ClmmTickArrayState>,
    pub max_tick_arrays: usize,
    /// Snapshot Clock unix_timestamp; dynamic-fee reference updates are time-dependent.
    pub unix_timestamp: i64,
    /// Depth-profiling mode: direction exhaustion and tick-array budget
    /// exhaustion end the walk and return the partial result instead of
    /// failing (the walk then measures absorbable depth with the accounts
    /// actually available).
    pub depth_mode: bool,
}

/// Load a tick array through the context and verify pool ownership and the
/// requested start index.
fn load_tick_array_checked(
    ctx: &mut ClmmSwapContext,
    start: i32,
) -> Result<ClmmTickArrayState, ClmmWalkError> {
    let array = (ctx.load_tick_array)(start).map_err(ClmmWalkError::Fatal)?;
    if array.pool_id != *ctx.pool_key {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: tick array not owned by the pool".into(),
        )));
    }
    if array.start_tick_index != start {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: tick array start index mismatch".into(),
        )));
    }
    Ok(array)
}

/// Defensive cap on bitmap-navigation rounds per array search (the on-chain
/// loop relies on extension geometry for termination; a corrupted bitmap
/// must not spin here).
const EXTENSION_NAV_CAP: usize = 64;

/// One fee-split round (`SwapState::spilt_fees`): protocol and fund take
/// floor shares; the remainder goes to lp while `liquidity > 0`, else folds
/// into the protocol fee.
fn split_fees(
    fee: u64,
    protocol_rate: u32,
    fund_rate: u32,
    liquidity: u128,
    protocol_fee: &mut u64,
    fund_fee: &mut u64,
    lp_fee: &mut u64,
) -> ArbResult<()> {
    let denom = u128::from(FEE_DENOM);
    let fee_u = u128::from(fee);
    let protocol_delta = if protocol_rate > 0 {
        u64::try_from(fee_u * u128::from(protocol_rate) / denom)
            .map_err(|_| ArbError::Protocol("fee split overflow".into()))?
    } else {
        0
    };
    let fund_delta = if fund_rate > 0 {
        u64::try_from(fee_u * u128::from(fund_rate) / denom)
            .map_err(|_| ArbError::Protocol("fee split overflow".into()))?
    } else {
        0
    };
    *protocol_fee = protocol_fee
        .checked_add(protocol_delta)
        .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    *fund_fee = fund_fee
        .checked_add(fund_delta)
        .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    let remaining = fee
        .checked_sub(protocol_delta)
        .and_then(|v| v.checked_sub(fund_delta))
        .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    if liquidity > 0 {
        *lp_fee = lp_fee
            .checked_add(remaining)
            .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    } else {
        *protocol_fee = protocol_fee
            .checked_add(remaining)
            .ok_or_else(|| ArbError::Protocol("fee split overflow".into()))?;
    }
    Ok(())
}

/// `pool_state.next_initialized_tick_array_start_index`: default bitmap
/// first, then extension bitmaps for `tick_spacing < 15`. `Ok(None)` means
/// the direction is exhausted within the bitmap range.
pub(crate) fn next_initialized_tick_array_start_with_ext(
    bitmap: Bitmap1024,
    tick_spacing: u16,
    extension: Option<&ClmmBitmapExtension>,
    last_tick_array_start_index: i32,
    zero_for_one: bool,
) -> ArbResult<Option<i32>> {
    let tick_boundary = i32::from(tick_spacing) * TICK_ARRAY_SIZE * TICK_ARRAY_BITMAP_SIZE;
    let tick_count = ClmmTickArrayState::tick_count(tick_spacing);
    // On-chain `next_initialized_tick_array_start_index` returns this resume
    // point when the default bitmap holds no initialized array in the swap
    // direction. The extension walk must continue from there: resuming from
    // the stale `last` would query an extension bitmap for an array still
    // inside the default boundary, which the extension never covers.
    let default_resume = if zero_for_one {
        -tick_boundary
    } else {
        tick_boundary - tick_count
    };
    let mut last =
        ClmmTickArrayState::get_array_start_index(last_tick_array_start_index, tick_spacing);
    for _ in 0..EXTENSION_NAV_CAP {
        let next = if zero_for_one {
            last - tick_count
        } else {
            last + tick_count
        };
        let successor_in_default = next >= -tick_boundary && next < tick_boundary;
        if successor_in_default {
            if let Some(start) =
                next_initialized_tick_array_start_index(bitmap, last, tick_spacing, zero_for_one)?
            {
                return Ok(Some(start));
            }
        }
        if tick_spacing >= 15 {
            return Ok(None);
        }
        let resume = if successor_in_default {
            default_resume
        } else {
            last
        };
        let extension = extension.ok_or_else(|| {
            ArbError::Protocol("clmm: swap walk requires the tick-array bitmap extension".into())
        })?;
        let (found, start) = extension.next_initialized_tick_array_from_one_bitmap(
            resume,
            tick_spacing,
            zero_for_one,
        )?;
        if found {
            return Ok(Some(start));
        }
        last = start;
        if !(MIN_TICK..=MAX_TICK).contains(&last) {
            return Ok(None);
        }
    }
    Ok(None)
}

/// `pool_state.get_first_initialized_tick_array`:
/// `(contains_current_tick, start_index)`.
pub(crate) fn first_initialized_tick_array_start_with_ext(
    pool: &ClmmPoolState,
    extension: Option<&ClmmBitmapExtension>,
) -> ArbResult<(bool, i32)> {
    let spacing = pool.tick_spacing;
    let (initialized, start_index) =
        if is_overflow_default_tickarray_bitmap(pool.tick_current, spacing) {
            let extension = extension.ok_or_else(|| {
                ArbError::Protocol(
                    "clmm: swap walk requires the tick-array bitmap extension".into(),
                )
            })?;
            extension.check_tick_array_is_initialized(
                ClmmTickArrayState::get_array_start_index(pool.tick_current, spacing),
                spacing,
            )?
        } else {
            check_current_tick_array_is_initialized(
                pool.tick_array_bitmap,
                pool.tick_current,
                spacing,
            )?
        };
    Ok((initialized, start_index))
}

fn next_tick_array_start(
    ctx: &ClmmSwapContext,
    last_tick_array_start_index: i32,
    zero_for_one: bool,
) -> Result<Option<i32>, ClmmWalkError> {
    next_initialized_tick_array_start_with_ext(
        ctx.pool.tick_array_bitmap,
        ctx.pool.tick_spacing,
        ctx.extension,
        last_tick_array_start_index,
        zero_for_one,
    )
    .map_err(|error| match error {
        ArbError::Protocol(message) if message.contains("bitmap extension") => {
            ClmmWalkError::MissingExtension
        }
        other => ClmmWalkError::Fatal(other),
    })
}

fn first_tick_array(
    ctx: &ClmmSwapContext,
    zero_for_one: bool,
) -> Result<(bool, i32), ClmmWalkError> {
    let (initialized, start_index) =
        first_initialized_tick_array_start_with_ext(ctx.pool, ctx.extension)
            .map_err(ClmmWalkError::Fatal)?;
    if initialized {
        return Ok((true, start_index));
    }
    let next_start = next_tick_array_start(
        ctx,
        ClmmTickArrayState::get_array_start_index(ctx.pool.tick_current, ctx.pool.tick_spacing),
        zero_for_one,
    )?
    .ok_or(ClmmWalkError::Exhausted)?;
    Ok((false, next_start))
}

/// Full exact-input swap walk. Faithful port of the on-chain
/// `swap_internal` for `is_base_input = true` and pools without dynamic
/// fees (dynamic-fee pools are rejected by the adapter before quoting):
/// with no dynamic fee the bounded price always equals the tick/limit
/// target, so the on-chain inner loop collapses to a single step per tick
/// crossing, and the direction invariants of
/// `get_target_price_based_on_next_tick` are enforced inline.
pub fn clmm_swap_exact_base_input(
    ctx: &mut ClmmSwapContext,
    amount_specified: u64,
    sqrt_price_limit_x64: u128,
    zero_for_one: bool,
) -> Result<ClmmSwapOutcome, ClmmWalkError> {
    let pool = ctx.pool;
    if amount_specified == 0 {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: zero amount specified".into(),
        )));
    }
    if !pool.swap_enabled() {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: pool swap disabled".into(),
        )));
    }
    if zero_for_one {
        if sqrt_price_limit_x64 >= pool.sqrt_price_x64 || sqrt_price_limit_x64 <= MIN_SQRT_PRICE_X64
        {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: sqrt price limit overflow".into(),
            )));
        }
    } else if sqrt_price_limit_x64 <= pool.sqrt_price_x64
        || sqrt_price_limit_x64 >= MAX_SQRT_PRICE_X64
    {
        return Err(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: sqrt price limit overflow".into(),
        )));
    }

    let spacing = pool.tick_spacing;
    let fee_on_input = pool.is_fee_on_input(zero_for_one);
    let trade_fee_rate = ctx.config.trade_fee_rate;
    let protocol_rate = ctx.config.protocol_fee_rate;
    let fund_rate = ctx.config.fund_fee_rate;

    let (mut first_contains_pool_tick, first_start) = first_tick_array(ctx, zero_for_one)?;
    let mut current_start = first_start;
    let mut tick_array = load_tick_array_checked(ctx, first_start)?;
    let mut tick_array_starts = vec![first_start];
    let mut first_next_initialized_tick = None;

    let mut remaining: u64 = amount_specified;
    let mut calculated: u64 = 0;
    let mut sqrt: u128 = pool.sqrt_price_x64;
    let mut tick: i32 = pool.tick_current;
    let mut liquidity: u128 = pool.liquidity;
    let mut lp_fee: u64 = 0;
    let mut protocol_fee: u64 = 0;
    let mut fund_fee: u64 = 0;
    let mut steps: usize = 0;

    'walk: loop {
        steps += 1;
        if steps > MAX_WALK_STEPS {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: swap walk step bound exceeded".into(),
            )));
        }
        if remaining == 0 || sqrt == sqrt_price_limit_x64 {
            break 'walk;
        }

        let next_initialized_tick =
            if let Some(t) = tick_array.next_initialized_tick(tick, spacing, zero_for_one) {
                t
            } else if !first_contains_pool_tick {
                first_contains_pool_tick = true;
                tick_array
                    .first_initialized_tick(zero_for_one)
                    .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: first tick array has no initialized tick".into(),
                    )))?
            } else {
                let next_start = match next_tick_array_start(ctx, current_start, zero_for_one) {
                    Ok(Some(start)) => start,
                    Ok(None) => {
                        if ctx.depth_mode {
                            break 'walk;
                        }
                        return Err(ClmmWalkError::Exhausted);
                    }
                    Err(ClmmWalkError::MissingExtension) if ctx.depth_mode => break 'walk,
                    Err(ClmmWalkError::Fatal(ArbError::Protocol(message)))
                        if ctx.depth_mode && message.contains("bitmap extension") =>
                    {
                        break 'walk
                    }
                    Err(e) => return Err(e),
                };
                if tick_array_starts.len() >= ctx.max_tick_arrays {
                    if ctx.depth_mode {
                        break 'walk;
                    }
                    return Err(ClmmWalkError::ArrayBudgetExceeded);
                }
                tick_array = match load_tick_array_checked(ctx, next_start) {
                    Ok(array) => array,
                    Err(ClmmWalkError::Fatal(ArbError::Snapshot(
                        arb_types::SnapshotRejection::Missing { .. },
                    ))) if ctx.depth_mode => break 'walk,
                    Err(error) => return Err(error),
                };
                tick_array_starts.push(next_start);
                current_start = next_start;
                tick_array
                    .first_initialized_tick(zero_for_one)
                    .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: advanced tick array has no initialized tick".into(),
                    )))?
            };
        if first_next_initialized_tick.is_none() {
            first_next_initialized_tick = Some(next_initialized_tick.tick);
        }

        if !next_initialized_tick.is_initialized() {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: next tick not initialized".into(),
            )));
        }

        let tick_next = next_initialized_tick.tick.clamp(MIN_TICK, MAX_TICK);
        let sqrt_price_next_tick =
            get_sqrt_price_at_tick(tick_next).map_err(ClmmWalkError::Fatal)?;
        let target = if (zero_for_one && sqrt_price_next_tick < sqrt_price_limit_x64)
            || (!zero_for_one && sqrt_price_next_tick > sqrt_price_limit_x64)
        {
            sqrt_price_limit_x64
        } else {
            sqrt_price_next_tick
        };

        if zero_for_one {
            if tick < tick_next || sqrt < sqrt_price_next_tick || sqrt < target {
                return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: swap direction invariant violated (zero_for_one)".into(),
                )));
            }
        } else if tick_next <= tick || sqrt_price_next_tick < sqrt || target < sqrt {
            return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                "clmm: swap direction invariant violated (one_for_zero)".into(),
            )));
        }

        let mut dynamic_fee = pool.dynamic_fee_info;
        let mut tick_spacing_index = tick_spacing_index_from_tick(tick, spacing);
        if let Some(info) = dynamic_fee.as_mut() {
            info.update_reference(tick_spacing_index, ctx.unix_timestamp);
        }

        // Raydium's dynamic-fee path may split one initialized-tick interval
        // into multiple tick-spacing-bounded steps, recalculating fee each time.
        loop {
            let (fee_rate, bounded_price, bounded_tick, skipped_spacing) = if let Some(info) =
                dynamic_fee.as_mut()
            {
                info.update_accumulator(tick_spacing_index)
                    .map_err(ClmmWalkError::Fatal)?;
                let fee_rate = info
                    .fee_rate(spacing, trade_fee_rate)
                    .map_err(ClmmWalkError::Fatal)?;
                if liquidity == 0 || info.volatility_accumulator == info.max_volatility_accumulator
                {
                    (fee_rate, target, None, true)
                } else {
                    let spacing_i32 = i32::from(spacing);
                    let raw_boundary = if zero_for_one {
                        tick_spacing_index.saturating_mul(spacing_i32)
                    } else {
                        tick_spacing_index
                            .saturating_add(1)
                            .saturating_mul(spacing_i32)
                    };
                    let boundary_tick = raw_boundary.clamp(MIN_TICK, MAX_TICK);
                    let boundary_sqrt =
                        get_sqrt_price_at_tick(boundary_tick).map_err(ClmmWalkError::Fatal)?;
                    if (zero_for_one && target > boundary_sqrt)
                        || (!zero_for_one && target < boundary_sqrt)
                    {
                        (fee_rate, target, None, false)
                    } else {
                        (fee_rate, boundary_sqrt, Some(boundary_tick), false)
                    }
                }
            } else {
                (trade_fee_rate, target, None, true)
            };

            let previous_sqrt = sqrt;
            let step = compute_swap_step(
                sqrt,
                bounded_price,
                liquidity,
                remaining,
                fee_rate,
                zero_for_one,
                fee_on_input,
            )?;

            let consumed = if fee_on_input {
                step.amount_in
                    .checked_add(step.fee_amount)
                    .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: step consumption overflow".into(),
                    )))?
            } else {
                step.amount_in
            };
            remaining =
                remaining
                    .checked_sub(consumed)
                    .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: step consumed more than remaining".into(),
                    )))?;
            calculated = calculated
                .checked_add(step.amount_out)
                .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: output accumulation overflow".into(),
                )))?;
            split_fees(
                step.fee_amount,
                protocol_rate,
                fund_rate,
                liquidity,
                &mut protocol_fee,
                &mut fund_fee,
                &mut lp_fee,
            )
            .map_err(ClmmWalkError::Fatal)?;

            if step.sqrt_price_next_x64 == sqrt_price_next_tick {
                // Crossed the initialized tick. Limit-order ticks remain
                // unsupported and are rejected conservatively.
                if next_initialized_tick.has_limit_orders() {
                    return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                        "clmm: tick with limit orders crossed".into(),
                    )));
                }
                if next_initialized_tick.has_liquidity() {
                    let mut net = next_initialized_tick.liquidity_net;
                    if zero_for_one {
                        net = net
                            .checked_neg()
                            .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
                                "clmm: liquidity_net negation overflow".into(),
                            )))?;
                    }
                    liquidity = add_delta(liquidity, net).map_err(ClmmWalkError::Fatal)?;
                }
                tick = if zero_for_one {
                    tick_next - 1
                } else {
                    tick_next
                };
            } else if previous_sqrt != step.sqrt_price_next_x64 {
                tick = if let Some(boundary) = bounded_tick {
                    if step.sqrt_price_next_x64 == bounded_price {
                        boundary
                    } else {
                        get_tick_at_sqrt_price(step.sqrt_price_next_x64)
                            .map_err(ClmmWalkError::Fatal)?
                    }
                } else {
                    get_tick_at_sqrt_price(step.sqrt_price_next_x64)
                        .map_err(ClmmWalkError::Fatal)?
                };
            }
            sqrt = step.sqrt_price_next_x64;

            if let Some(info) = dynamic_fee.as_mut() {
                if skipped_spacing {
                    let tick_index = if sqrt == sqrt_price_next_tick {
                        tick_next
                    } else {
                        tick
                    };
                    tick_spacing_index = tick_spacing_index_from_tick(tick_index, spacing);
                    if !zero_for_one && tick_index % i32::from(spacing) == 0 {
                        tick_spacing_index = tick_spacing_index.saturating_sub(1);
                    }
                    if info.volatility_accumulator != info.max_volatility_accumulator {
                        info.update_accumulator(tick_spacing_index)
                            .map_err(ClmmWalkError::Fatal)?;
                    }
                }
                tick_spacing_index =
                    tick_spacing_index.saturating_add(if zero_for_one { -1 } else { 1 });
            }

            if remaining == 0 || sqrt == target {
                break;
            }
            if previous_sqrt == sqrt && bounded_tick.is_none() {
                return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: dynamic-fee walk made no price progress".into(),
                )));
            }
            steps += 1;
            if steps > MAX_WALK_STEPS {
                return Err(ClmmWalkError::Fatal(ArbError::Protocol(
                    "clmm: dynamic-fee inner walk step bound exceeded".into(),
                )));
            }
        }
    }

    let consumed = amount_specified
        .checked_sub(remaining)
        .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: settle underflow".into(),
        )))?;
    let (amount_0, amount_1) = if zero_for_one {
        (consumed, calculated)
    } else {
        (calculated, consumed)
    };
    let trade_fee = lp_fee
        .checked_add(protocol_fee)
        .and_then(|v| v.checked_add(fund_fee))
        .ok_or(ClmmWalkError::Fatal(ArbError::Protocol(
            "clmm: trade fee accumulation overflow".into(),
        )))?;
    Ok(ClmmSwapOutcome {
        amount_0,
        amount_1,
        trade_fee,
        protocol_fee,
        fund_fee,
        sqrt_price_end_x64: sqrt,
        tick_array_starts,
        next_initialized_tick: first_next_initialized_tick,
    })
}

// ---------------------------------------------------------------------------
// Tests (vectors taken from the on-chain test suites of raydium-clmm @ 6d7a0f82)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn bmp1024(bits: &[usize]) -> Bitmap1024 {
        let mut limbs = [0u64; 16];
        for &b in bits {
            limbs[b / 64] |= 1u64 << (b % 64);
        }
        Bitmap1024::from_limbs(limbs)
    }

    fn flip_ext_bit(ext: &mut ClmmBitmapExtension, start: i32, spacing: u16) {
        let (offset, _) = ext.get_bitmap(start, spacing).expect("flip in range");
        let bit = tick_array_offset_in_bitmap(start, spacing) as usize;
        if start < 0 {
            ext.negative[offset].set_bit(bit);
        } else {
            ext.positive[offset].set_bit(bit);
        }
    }

    // ----------------------------- tick_math --------------------------------

    #[test]
    fn sqrt_price_endpoints() {
        assert_eq!(get_sqrt_price_at_tick(0).unwrap(), Q64);
        assert_eq!(
            get_sqrt_price_at_tick(MIN_TICK).unwrap(),
            MIN_SQRT_PRICE_X64
        );
        assert_eq!(
            get_sqrt_price_at_tick(MAX_TICK).unwrap(),
            MAX_SQRT_PRICE_X64
        );
        assert_eq!(
            get_sqrt_price_at_tick(1).unwrap(),
            u128::MAX / 0xfffcb933bd6fb800
        );
        assert_eq!(get_sqrt_price_at_tick(-1).unwrap(), 0xfffcb933bd6fb800);
    }

    #[test]
    fn tick_at_sqrt_price_official_vectors() {
        assert_eq!(
            get_tick_at_sqrt_price(MIN_SQRT_PRICE_X64).unwrap(),
            MIN_TICK
        );
        assert_eq!(
            get_tick_at_sqrt_price(MAX_SQRT_PRICE_X64 - 1).unwrap(),
            MAX_TICK - 1
        );
        // tick_round_down (negative ticks)
        let s = get_sqrt_price_at_tick(-28861).unwrap();
        assert_eq!(get_tick_at_sqrt_price(s).unwrap(), -28861);
        assert_eq!(get_tick_at_sqrt_price(s + 1).unwrap(), -28861);
        assert_eq!(
            get_tick_at_sqrt_price(get_sqrt_price_at_tick(-28860).unwrap() - 1).unwrap(),
            -28861
        );
        assert_eq!(get_tick_at_sqrt_price(s - 1).unwrap(), -28862);
        // tick_round_down (positive ticks)
        let s = get_sqrt_price_at_tick(28861).unwrap();
        assert_eq!(get_tick_at_sqrt_price(s).unwrap(), 28861);
        assert_eq!(get_tick_at_sqrt_price(s + 1).unwrap(), 28861);
        assert_eq!(
            get_tick_at_sqrt_price(get_sqrt_price_at_tick(28862).unwrap() - 1).unwrap(),
            28861
        );
        assert_eq!(get_tick_at_sqrt_price(s - 1).unwrap(), 28860);
    }

    #[test]
    fn sqrt_price_strictly_increasing() {
        let mut last = get_sqrt_price_at_tick(MIN_TICK).unwrap();
        for tick in (MIN_TICK + 1..=MAX_TICK).step_by(977) {
            let s = get_sqrt_price_at_tick(tick).unwrap();
            assert!(last < s, "not increasing at tick {tick}");
            last = s;
        }
    }

    // --------------------------- array geometry ------------------------------

    #[test]
    fn array_start_index_official_vectors() {
        type T = ClmmTickArrayState;
        assert_eq!(T::get_array_start_index(120, 3), 0);
        assert_eq!(T::get_array_start_index(1002, 30), 0);
        assert_eq!(T::get_array_start_index(-120, 3), -180);
        assert_eq!(T::get_array_start_index(-1002, 30), -1800);
        assert_eq!(T::get_array_start_index(-20, 10), -600);
        assert_eq!(T::get_array_start_index(20, 10), 0);
        assert_eq!(T::get_array_start_index(-1002, 10), -1200);
        assert_eq!(T::get_array_start_index(-600, 10), -600);
        assert_eq!(T::get_array_start_index(-30720, 1), -30720);
        assert_eq!(T::get_array_start_index(30720, 1), 30720);
        assert_eq!(T::get_array_start_index(MIN_TICK, 1), -443640);
        assert_eq!(T::get_array_start_index(MAX_TICK, 1), 443580);
        assert_eq!(T::get_array_start_index(MAX_TICK, 60), 442800);
        assert_eq!(T::get_array_start_index(MIN_TICK, 60), -446400);
    }

    #[test]
    fn default_bitmap_overflow_vectors() {
        assert!(!is_overflow_default_tickarray_bitmap(-443580, 60));
        assert!(!is_overflow_default_tickarray_bitmap(443580, 60));
        assert!(!is_overflow_default_tickarray_bitmap(-307200, 10));
        assert!(is_overflow_default_tickarray_bitmap(307200, 10));
        assert!(!is_overflow_default_tickarray_bitmap(307199, 10));
        assert!(!is_overflow_default_tickarray_bitmap(-30720, 1));
        assert!(is_overflow_default_tickarray_bitmap(-30721, 1));
        assert!(is_overflow_default_tickarray_bitmap(30720, 1));
    }

    #[test]
    fn default_bitmap_search_eigenvalues() {
        let bit_map = Bitmap1024::from_limbs([
            1,
            0,
            0,
            0,
            0,
            0,
            9223372036854775808,
            16140901064495857665,
            7,
            1,
            0,
            0,
            0,
            0,
            0,
            9223372036854775808,
        ]);
        // zero_for_one (price down)
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, 0, 10, true).unwrap(),
            Some(-600)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, -600, 10, true).unwrap(),
            Some(-1200)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, -1200, 10, true).unwrap(),
            Some(-1800)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, -1800, 10, true).unwrap(),
            Some(-38400)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, -38400, 10, true).unwrap(),
            Some(-39000)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, -39000, 10, true).unwrap(),
            Some(-307200)
        );
        // one_for_zero (price up)
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, 0, 10, false).unwrap(),
            Some(600)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, 600, 10, false).unwrap(),
            Some(1200)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, 1200, 10, false).unwrap(),
            Some(38400)
        );
        assert_eq!(
            next_initialized_tick_array_start_index(bit_map, 38400, 10, false).unwrap(),
            Some(306600)
        );
    }

    #[test]
    fn bitmap_tick_boundary_vectors() {
        assert_eq!(get_bitmap_tick_boundary(-430080, 1), (-430080, -399360));
        assert_eq!(get_bitmap_tick_boundary(-460800, 1), (-460800, -430080));
        assert_eq!(get_bitmap_tick_boundary(430080, 1), (430080, 460800));
        assert_eq!(get_bitmap_tick_boundary(399360, 1), (399360, 430080));
    }

    #[test]
    fn extension_offset_vectors() {
        assert_eq!(get_bitmap_offset(30720, 1).unwrap(), 0);
        assert_eq!(get_bitmap_offset(30780, 1).unwrap(), 0);
        assert_eq!(get_bitmap_offset(61440, 1).unwrap(), 1);
        assert_eq!(get_bitmap_offset(443580, 1).unwrap(), 13);
        assert!(get_bitmap_offset(443640, 1).is_err());
        assert!(get_bitmap_offset(-30720, 1).is_err());
        assert_eq!(get_bitmap_offset(-30780, 1).unwrap(), 0);
        assert_eq!(get_bitmap_offset(-61440, 1).unwrap(), 0);
        assert_eq!(get_bitmap_offset(-61500, 1).unwrap(), 1);
        assert_eq!(get_bitmap_offset(-443640, 1).unwrap(), 13);
        assert!(get_bitmap_offset(-443700, 1).is_err());
    }

    #[test]
    fn extension_next_array_positive_vectors() {
        let mut ext = ClmmBitmapExtension {
            pool_id: Pubkey::default(),
            positive: [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT],
            negative: [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT],
        };
        for start in [30720, 60000, 443580] {
            flip_ext_bit(&mut ext, start, 1);
        }
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(30660, 1, false)
            .unwrap();
        assert!(found && next == 30720);
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(30720, 1, false)
            .unwrap();
        assert!(found && next == 60000);
        let (found, _) = ext
            .next_initialized_tick_array_from_one_bitmap(443580, 1, false)
            .unwrap();
        assert!(!found);
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(60060, 1, true)
            .unwrap();
        assert!(found && next == 60000);
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(60000, 1, true)
            .unwrap();
        assert!(found && next == 30720);
        assert!(ext
            .next_initialized_tick_array_from_one_bitmap(30720, 1, true)
            .is_err());
    }

    #[test]
    fn default_bitmap_exhaustion_transitions_to_extension_boundary() {
        let mut positive = [0u64; 8];
        positive[0] = 1; // first positive extension TickArray
        let mut negative = [0u64; 8];
        negative[7] = 1u64 << 63; // first negative extension TickArray
        let extension = ClmmBitmapExtension {
            pool_id: Pubkey::default(),
            positive: {
                let mut maps = [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT];
                maps[0] = Bitmap512::from_limbs(positive);
                maps
            },
            negative: {
                let mut maps = [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT];
                maps[0] = Bitmap512::from_limbs(negative);
                maps
            },
        };
        let empty_default = Bitmap1024::from_limbs([0; 16]);

        assert_eq!(
            next_initialized_tick_array_start_with_ext(
                empty_default,
                10,
                Some(&extension),
                0,
                false,
            )
            .expect("positive extension transition"),
            Some(307_200),
        );
        assert_eq!(
            next_initialized_tick_array_start_with_ext(
                empty_default,
                10,
                Some(&extension),
                0,
                true,
            )
            .expect("negative extension transition"),
            Some(-307_800),
        );

        for zero_for_one in [false, true] {
            let error = next_initialized_tick_array_start_with_ext(
                empty_default,
                10,
                None,
                0,
                zero_for_one,
            )
            .expect_err("extension is mandatory after the default bitmap is exhausted");
            assert!(error.to_string().contains("bitmap extension"), "{error}");
        }
    }

    #[test]
    fn extension_next_array_negative_vectors() {
        let mut ext = ClmmBitmapExtension {
            pool_id: Pubkey::default(),
            positive: [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT],
            negative: [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT],
        };
        for start in [-30780, -60000, -443640] {
            flip_ext_bit(&mut ext, start, 1);
        }
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(-60060, 1, false)
            .unwrap();
        assert!(found && next == -60000);
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(-60000, 1, false)
            .unwrap();
        assert!(found && next == -30780);
        assert!(ext
            .next_initialized_tick_array_from_one_bitmap(-30780, 1, false)
            .is_err());
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(-30720, 1, true)
            .unwrap();
        assert!(found && next == -30780);
        let (found, next) = ext
            .next_initialized_tick_array_from_one_bitmap(-30780, 1, true)
            .unwrap();
        assert!(found && next == -60000);
        let (found, _) = ext
            .next_initialized_tick_array_from_one_bitmap(-443640, 1, true)
            .unwrap();
        assert!(!found);
    }

    #[test]
    fn bitmap_extension_decode_layout() {
        let mut data = vec![0u8; CLMM_BITMAP_EXTENSION_LEN];
        data[..8].copy_from_slice(&CLMM_BITMAP_EXTENSION_DISC);
        data[8..40].copy_from_slice(&[7u8; 32]);
        ClmmBitmapExtension::decode(&data).expect("decodes");
        assert_eq!(
            CLMM_BITMAP_EXTENSION_LEN,
            8 + 32 + 64 * EXTENSION_BITMAP_COUNT * 2
        );
        assert!(ClmmBitmapExtension::decode(&data[..CLMM_BITMAP_EXTENSION_LEN - 1]).is_err());
    }

    // ------------------------------- fees ------------------------------------

    #[test]
    fn split_fees_semantics() {
        let mut p = 0;
        let mut f = 0;
        let mut lp = 0;
        split_fees(1000, 200_000, 100_000, 1, &mut p, &mut f, &mut lp).unwrap();
        assert_eq!((p, f, lp), (200, 100, 700));

        p = 0;
        f = 0;
        lp = 0;
        split_fees(1, 333_333, 333_333, 0, &mut p, &mut f, &mut lp).unwrap();
        assert_eq!((p, f, lp), (1, 0, 0));

        p = 0;
        f = 0;
        lp = 0;
        split_fees(7, 0, 0, 1, &mut p, &mut f, &mut lp).unwrap();
        assert_eq!((p, f, lp), (0, 0, 7));
    }

    // -------------------------- liquidity math -------------------------------

    #[test]
    fn delta_amounts_symmetry() {
        let cases: [(u128, u128, u128); 4] = [
            (Q64, Q64 + (1 << 40), 1 << 80),
            (Q64 - (1 << 40), Q64 + (1 << 40), 1 << 80),
            (Q64, Q64 + (1 << 32), 1 << 90),
            (1 << 63, 1 << 64, 1 << 60),
        ];
        for (a, b, l) in cases {
            let (in_zfo, out_zfo) = get_delta_amounts_for_swap(a, b, l, true).unwrap();
            let (in_ofz, out_ofz) = get_delta_amounts_for_swap(a, b, l, false).unwrap();
            // zfo input and ofz output are both "amount 0" style quantities but
            // zfo rounds the input up while ofz rounds the output down, so they
            // can legitimately differ by one unit at the same endpoints.
            assert!(
                in_zfo.abs_diff(out_ofz) <= 1,
                "zfo input must match ofz output within rounding: {in_zfo} vs {out_ofz}"
            );
            assert!(
                out_zfo.abs_diff(in_ofz) <= 1,
                "zfo output must match ofz input within rounding: {out_zfo} vs {in_ofz}"
            );
        }
    }

    #[test]
    fn delta_amounts_max_token_overflow_typed() {
        let err =
            get_delta_amounts_for_swap(MIN_SQRT_PRICE_X64, MAX_SQRT_PRICE_X64 - 1, u128::MAX, true)
                .unwrap_err();
        assert!(matches!(err, ClmmAmountError::MaxTokenOverflow));
    }

    #[test]
    fn next_sqrt_price_amount0_exact() {
        // sqrt = 2^64, L = 2^64, amount = 2^63, add:
        // numerator_1 = 2^128, denominator = 2^128 + 2^127 = 3 * 2^127,
        // result = ceil(2^128 * 2^64 / (3 * 2^127)) = ceil(2^65 / 3).
        let next =
            get_next_sqrt_price_from_amount_0_rounding_up(Q64, 1 << 64, 1 << 63, true).unwrap();
        assert_eq!(next, 12297829382473034411);
    }

    #[test]
    fn next_sqrt_price_amount1_exact() {
        // sqrt' = sqrt + amount * Q64 / L = 2^64 + 2^63 * 2^64 / 2^64 = 2^64 + 2^63.
        let next =
            get_next_sqrt_price_from_amount_1_rounding_down(Q64, 1 << 64, 1 << 63, true).unwrap();
        assert_eq!(next, Q64 + (1 << 63));
        // remove: sqrt' = sqrt - ceil(amount * Q64 / L) = 2^64 - 2^63.
        let next =
            get_next_sqrt_price_from_amount_1_rounding_down(Q64, 1 << 64, 1 << 63, false).unwrap();
        assert_eq!(next, Q64 - (1 << 63));
    }

    // ----------------------------- swap steps -------------------------------

    #[test]
    fn swap_step_lands_on_target_fee_from_input() {
        let liquidity: u128 = 1 << 60;
        let target = get_sqrt_price_at_tick(-1).unwrap();
        let step = compute_swap_step(Q64, target, liquidity, u64::MAX, 120_000, true, true)
            .expect("target reachable");
        assert_eq!(step.sqrt_price_next_x64, target);
        let expected_fee = (u128::from(step.amount_in) * 120_000).div_ceil(880_000);
        assert_eq!(
            u128::from(step.fee_amount),
            expected_fee,
            "fee = ceil(in * r / (1e6 - r))"
        );
        assert!(u128::from(step.amount_in) + u128::from(step.fee_amount) <= u128::from(u64::MAX));
    }

    #[test]
    fn swap_step_dust_fix_fee_from_output() {
        // fee_on = Token0Only + zero_for_one => fee taken from output.
        // Liquidity chosen so a 1000-unit input moves the Q64.128 price by more
        // than one sub-unit: at L = 2^100 the price delta is ~1e-8 (sub-LSB) and
        // the partial step would round back to the current price exactly as it
        // does on-chain (that sub-LSB dust is the whole point of the dust fix).
        let liquidity: u128 = 1 << 60;
        let target = get_sqrt_price_at_tick(-1000).unwrap();
        let step = compute_swap_step(Q64, target, liquidity, 1_000, 120_000, true, false)
            .expect("dust step");
        assert!(step.sqrt_price_next_x64 < Q64);
        assert!(
            step.sqrt_price_next_x64 != target,
            "dust step must be partial"
        );
        assert_eq!(step.amount_in, 1_000, "dust fix charges the full input");
        assert!(step.amount_out > 0);
        let gross = u128::from(step.amount_out) + u128::from(step.fee_amount);
        let fee = (gross * 120_000u128 + (u128::from(FEE_DENOM) - 1)) / u128::from(FEE_DENOM);
        assert_eq!(
            u128::from(step.fee_amount),
            fee,
            "fee = ceil(gross * r / 1e6)"
        );
    }

    #[test]
    fn zeroed_dynamic_fee_fields_ignore_reserved_padding() {
        let mut data = vec![0u8; CLMM_POOL_STATE_LEN];
        data[..8].copy_from_slice(&CLMM_POOL_DISC);
        data[pool_layout::TICK_SPACING..pool_layout::TICK_SPACING + 2]
            .copy_from_slice(&10u16.to_le_bytes());
        data[pool_layout::DYNAMIC_FEE_INFO + pool_layout::DYNAMIC_FEE_INFO_LEN - 1] = 1;

        let decoded = ClmmPoolState::decode(&data).unwrap();
        assert!(!decoded.dynamic_fee_enabled);
        assert!(decoded.dynamic_fee_info.is_none());
    }

    #[test]
    fn dynamic_fee_rate_is_quadratic_and_capped_like_raydium() {
        let info = ClmmDynamicFeeInfo {
            filter_period: 60,
            decay_period: 3_600,
            reduction_factor: 5_000,
            dynamic_fee_control: 1_000,
            max_volatility_accumulator: 100_000,
            tick_spacing_index_reference: 0,
            volatility_reference: 0,
            volatility_accumulator: 10_000,
            last_update_timestamp: 1_700_000_000,
        };
        assert_eq!(info.fee_rate(10, 10_000).unwrap(), 10_001);

        let capped = ClmmDynamicFeeInfo {
            volatility_accumulator: 100_000,
            ..info
        };
        assert_eq!(capped.fee_rate(10, 120_000).unwrap(), 100_000);
    }

    #[test]
    fn dynamic_fee_reference_obeys_filter_decay_and_reset_windows() {
        let initial = ClmmDynamicFeeInfo {
            filter_period: 60,
            decay_period: 3_600,
            reduction_factor: 5_000,
            dynamic_fee_control: 1_000,
            max_volatility_accumulator: 100_000,
            tick_spacing_index_reference: 3,
            volatility_reference: 20_000,
            volatility_accumulator: 40_000,
            last_update_timestamp: 1_700_000_000,
        };

        // One second before filter_period: no reference update.
        let mut filtered = initial;
        filtered.update_reference(9, 1_700_000_059);
        assert_eq!(filtered, initial);

        // Equality with filter_period starts the decay window on-chain.
        let mut filter_boundary = initial;
        filter_boundary.update_reference(9, 1_700_000_060);
        assert_eq!(filter_boundary.tick_spacing_index_reference, 9);
        assert_eq!(filter_boundary.volatility_reference, 20_000);
        assert_eq!(filter_boundary.last_update_timestamp, 1_700_000_060);

        // Decay continues strictly below decay_period.
        let mut decayed = initial;
        decayed.update_reference(9, 1_700_000_061);
        assert_eq!(decayed.tick_spacing_index_reference, 9);
        assert_eq!(decayed.volatility_reference, 20_000);
        assert_eq!(decayed.last_update_timestamp, 1_700_000_061);

        // Equality with decay_period resets the reference on-chain.
        let mut decay_boundary = initial;
        decay_boundary.update_reference(12, 1_700_003_600);
        assert_eq!(decay_boundary.tick_spacing_index_reference, 12);
        assert_eq!(decay_boundary.volatility_reference, 0);
        assert_eq!(decay_boundary.last_update_timestamp, 1_700_003_600);

        // Reset continues strictly after decay_period.
        let mut reset = initial;
        reset.update_reference(12, 1_700_003_601);
        assert_eq!(reset.tick_spacing_index_reference, 12);
        assert_eq!(reset.volatility_reference, 0);
        assert_eq!(reset.last_update_timestamp, 1_700_003_601);
    }

    // ------------------------------ full walk --------------------------------

    fn walk_pool(spacing: u16) -> ClmmPoolState {
        ClmmPoolState {
            amm_config: Pubkey::default(),
            token_mint_0: Pubkey::default(),
            token_mint_1: Pubkey::default(),
            token_vault_0: Pubkey::default(),
            token_vault_1: Pubkey::default(),
            observation_key: Pubkey::default(),
            tick_spacing: spacing,
            liquidity: 1_000_000_000_000_000,
            sqrt_price_x64: Q64,
            tick_current: 0,
            status: 0,
            fee_on: FEE_ON_FROM_INPUT,
            open_time: 1,
            dynamic_fee_enabled: false,
            dynamic_fee_info: None,
            tick_array_bitmap: Bitmap1024::from_limbs([0; 16]),
        }
    }

    fn tick_in_array(tick: i32, net: i128, gross: u128) -> ClmmTickState {
        ClmmTickState {
            tick,
            liquidity_net: net,
            liquidity_gross: gross,
            orders_amount: 0,
            part_filled_orders_remaining: 0,
        }
    }

    fn array_with_ticks(
        start: i32,
        pool: &Pubkey,
        ticks: Vec<ClmmTickState>,
    ) -> ClmmTickArrayState {
        let mut arr = ClmmTickArrayState {
            pool_id: *pool,
            start_tick_index: start,
            ticks: vec![
                ClmmTickState {
                    tick: 0,
                    liquidity_net: 0,
                    liquidity_gross: 0,
                    orders_amount: 0,
                    part_filled_orders_remaining: 0,
                };
                TICK_ARRAY_SIZE as usize
            ],
        };
        for (i, t) in ticks.into_iter().enumerate() {
            arr.ticks[i] = t;
        }
        for (i, t) in arr.ticks.iter_mut().enumerate() {
            if t.liquidity_net == 0 && t.liquidity_gross == 0 && t.tick == 0 {
                t.tick = start + (i as i32) * 10;
            }
        }
        arr
    }

    #[test]
    fn full_walk_zfo_crosses_tick() {
        let pool = walk_pool(10);
        let pool_key = Pubkey::new_from_array([9u8; 32]);
        let l: u128 = pool.liquidity;
        let mut arrays: BTreeMap<i32, ClmmTickArrayState> = BTreeMap::new();
        arrays.insert(0, array_with_ticks(0, &pool_key, vec![]));
        arrays.insert(
            -600,
            array_with_ticks(
                -600,
                &pool_key,
                vec![tick_in_array(
                    -600,
                    500_000_000_000_000,
                    500_000_000_000_000,
                )],
            ),
        );
        // pool bitmap: array 0 (bit 512) and array -600 (bit 511) initialized.
        let mut pool = pool;
        pool.tick_array_bitmap = bmp1024(&[511, 512]);

        let limit = get_sqrt_price_at_tick(-600).unwrap();
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            arrays
                .get(&start)
                .cloned()
                .ok_or_else(|| ArbError::Protocol("missing tick array in fixture".into()))
        };
        let mut ctx = ClmmSwapContext {
            pool: &pool,
            pool_key: &pool_key,
            config: ClmmAmmConfig {
                protocol_fee_rate: 0,
                trade_fee_rate: 120_000,
                fund_fee_rate: 0,
            },
            extension: None,
            load_tick_array: &mut loader,
            max_tick_arrays: 8,
            unix_timestamp: 1_700_000_000,
            depth_mode: false,
        };

        let outcome = clmm_swap_exact_base_input(&mut ctx, 2_000_000_000_000_000, limit, true)
            .expect("walk succeeds");
        // Lands exactly on the -600 tick and crosses it.
        assert_eq!(outcome.sqrt_price_end_x64, limit);
        assert_eq!(outcome.tick_array_starts, vec![0, -600]);
        // Full consumption accounting: amount_0 = in + fee (fee-on-input).
        let (in_at, out_at) = get_delta_amounts_for_swap(limit, Q64, l, true).unwrap();
        let fee = (u128::from(in_at) * 120_000 / 880_000 + 1) as u64;
        assert_eq!(outcome.amount_0, in_at + fee);
        assert_eq!(outcome.amount_1, out_at);
        assert_eq!(outcome.trade_fee, fee);
        assert_eq!(outcome.protocol_fee, 0);
        assert_eq!(outcome.fund_fee, 0);
    }

    #[test]
    fn full_walk_one_for_zero_crosses_tick() {
        let pool_key = Pubkey::new_from_array([9u8; 32]);
        let mut pool = walk_pool(10);
        pool.tick_array_bitmap = bmp1024(&[512, 513]);
        let l: u128 = pool.liquidity;
        let limit = get_sqrt_price_at_tick(600).unwrap();
        let mut arrays: BTreeMap<i32, ClmmTickArrayState> = BTreeMap::new();
        arrays.insert(0, array_with_ticks(0, &pool_key, vec![]));
        arrays.insert(
            600,
            array_with_ticks(
                600,
                &pool_key,
                vec![tick_in_array(
                    600,
                    -500_000_000_000_000,
                    500_000_000_000_000,
                )],
            ),
        );
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            arrays
                .get(&start)
                .cloned()
                .ok_or_else(|| ArbError::Protocol("missing tick array in fixture".into()))
        };
        let mut ctx = ClmmSwapContext {
            pool: &pool,
            pool_key: &pool_key,
            config: ClmmAmmConfig {
                protocol_fee_rate: 100_000,
                trade_fee_rate: 120_000,
                fund_fee_rate: 0,
            },
            extension: None,
            load_tick_array: &mut loader,
            max_tick_arrays: 8,
            unix_timestamp: 1_700_000_000,
            depth_mode: false,
        };

        let outcome = clmm_swap_exact_base_input(&mut ctx, 2_000_000_000_000_000, limit, false)
            .expect("walk succeeds");
        assert_eq!(outcome.sqrt_price_end_x64, limit);
        assert_eq!(outcome.tick_array_starts, vec![0, 600]);
        let (in_at, out_at) = get_delta_amounts_for_swap(Q64, limit, l, false).unwrap();
        let fee = (u128::from(in_at) * 120_000 / 880_000 + 1) as u64;
        assert_eq!(outcome.amount_1, in_at + fee);
        assert_eq!(outcome.amount_0, out_at);
        assert_eq!(outcome.trade_fee, fee);
        // Protocol fee is accumulated per swap step (official `spilt_fees` is
        // called inside the step loop), so it is floor(fee * 100k / 1e6) plus
        // at most one rounding unit per step.
        let protocol_floor = fee * 100_000 / 1_000_000;
        assert!(
            outcome.protocol_fee >= protocol_floor && outcome.protocol_fee - protocol_floor <= 4,
            "protocol = per-step floor accumulation of fee * 100k / 1e6"
        );
        // Reconciliation: protocol + fund are a subset of the trade fee, so the
        // reported LP fee (trade - protocol - fund) plus protocol+fund equals the
        // total deducted - no unit is missing or counted twice.
        assert!(outcome.protocol_fee + outcome.fund_fee <= outcome.trade_fee);
        let lp_fee = outcome.trade_fee - outcome.protocol_fee - outcome.fund_fee;
        assert_eq!(
            lp_fee + outcome.protocol_fee + outcome.fund_fee,
            outcome.trade_fee
        );
    }

    #[test]
    fn walk_exhausted_when_direction_empty() {
        let pool_key = Pubkey::new_from_array([9u8; 32]);
        let mut pool = walk_pool(30);
        pool.tick_array_bitmap = bmp1024(&[512]);
        let mut arrays: BTreeMap<i32, ClmmTickArrayState> = BTreeMap::new();
        arrays.insert(0, array_with_ticks(0, &pool_key, vec![]));
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            arrays
                .get(&start)
                .cloned()
                .ok_or_else(|| ArbError::Protocol("missing tick array in fixture".into()))
        };
        let mut ctx = ClmmSwapContext {
            pool: &pool,
            pool_key: &pool_key,
            config: ClmmAmmConfig {
                protocol_fee_rate: 0,
                trade_fee_rate: 120_000,
                fund_fee_rate: 0,
            },
            extension: None,
            load_tick_array: &mut loader,
            max_tick_arrays: 8,
            unix_timestamp: 1_700_000_000,
            depth_mode: false,
        };
        let err = clmm_swap_exact_base_input(
            &mut ctx,
            1_000_000,
            get_sqrt_price_at_tick(-1800).unwrap(),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, ClmmWalkError::Exhausted));
    }

    #[test]
    fn walk_depth_mode_returns_partial() {
        let pool_key = Pubkey::new_from_array([9u8; 32]);
        let mut pool = walk_pool(10);
        pool.tick_array_bitmap = bmp1024(&[511, 512]);
        let mut arrays: BTreeMap<i32, ClmmTickArrayState> = BTreeMap::new();
        arrays.insert(0, array_with_ticks(0, &pool_key, vec![]));
        arrays.insert(
            -600,
            array_with_ticks(
                -600,
                &pool_key,
                vec![tick_in_array(
                    -600,
                    500_000_000_000_000,
                    500_000_000_000_000,
                )],
            ),
        );
        let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
            arrays
                .get(&start)
                .cloned()
                .ok_or_else(|| ArbError::Protocol("missing tick array in fixture".into()))
        };
        let mut ctx = ClmmSwapContext {
            pool: &pool,
            pool_key: &pool_key,
            config: ClmmAmmConfig {
                protocol_fee_rate: 0,
                trade_fee_rate: 120_000,
                fund_fee_rate: 0,
            },
            extension: None,
            load_tick_array: &mut loader,
            max_tick_arrays: 2,
            unix_timestamp: 1_700_000_000,
            depth_mode: true,
        };
        let outcome =
            clmm_swap_exact_base_input(&mut ctx, u64::MAX / 4, MIN_SQRT_PRICE_X64 + 1, true)
                .expect("depth walk returns partial");
        assert!(outcome.amount_0 > 0, "first step must consume input");
        assert!(
            outcome.amount_0 < u64::MAX / 4,
            "budget break leaves input unspent"
        );
        assert_eq!(outcome.tick_array_starts, vec![0, -600]);
    }

    // ------------------ extension resume-point regression -------------------

    fn empty_extension() -> ClmmBitmapExtension {
        ClmmBitmapExtension {
            pool_id: Pubkey::default(),
            positive: [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT],
            negative: [Bitmap512::from_limbs([0; 8]); EXTENSION_BITMAP_COUNT],
        }
    }

    /// Regression for the live Devnet parity failure (pool tick_current
    /// -62_150, spacing 10): after a default-bitmap miss inside its range,
    /// the extension walk must resume from the default boundary, not from
    /// the stale last array, whose successor still lies inside the default
    /// bitmap range that the extension never covers.
    #[test]
    fn extension_walk_resumes_from_default_boundary_after_gap() {
        // Arrays at -40_200, 0, 600; walking down from -73_200 the default
        // bitmap has nothing below bit 389.
        let bitmap = bmp1024(&[445, 512, 513]);
        let ext = empty_extension();
        assert_eq!(
            next_initialized_tick_array_start_with_ext(bitmap, 10, Some(&ext), -73_200, true)
                .expect("resume must not error"),
            None
        );
    }

    #[test]
    fn extension_walk_finds_boundary_array_after_default_gap() {
        let bitmap = bmp1024(&[445]);
        let mut ext = empty_extension();
        flip_ext_bit(&mut ext, -307_800, 10);
        assert_eq!(
            next_initialized_tick_array_start_with_ext(bitmap, 10, Some(&ext), -73_200, true)
                .expect("found across the gap"),
            Some(-307_800)
        );
    }

    #[test]
    fn extension_walk_upward_resumes_at_upper_boundary() {
        let bitmap = bmp1024(&[419]);
        let mut ext = empty_extension();
        flip_ext_bit(&mut ext, 307_200, 10);
        assert_eq!(
            next_initialized_tick_array_start_with_ext(bitmap, 10, Some(&ext), -55_800, false)
                .expect("found across the gap"),
            Some(307_200)
        );
    }
}
