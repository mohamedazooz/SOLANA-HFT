//! CLMM tick arrays: `TickState` / `TickArrayState` decoding and the
//! in-array initialized-tick walk.

use arb_errors::{ArbError, ArbResult, DecodeError};
use solana_pubkey::Pubkey;

use super::{MAX_TICK, MIN_TICK, TICK_ARRAY_SIZE};
use crate::{
    read_i128, read_i32, read_pubkey, read_u128, read_u64, require_discriminator,
    CLMM_TICK_ARRAY_DISC, CLMM_TICK_ARRAY_LEN,
};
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
    pub(super) orders_amount: u64,
    pub(super) part_filled_orders_remaining: u64,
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
    pub(super) fn is_initialized(&self) -> bool {
        self.liquidity_gross != 0 || self.has_limit_orders()
    }

    pub(super) fn has_liquidity(&self) -> bool {
        self.liquidity_gross != 0
    }

    /// `orders_amount > 0 || part_filled_orders_remaining > 0`
    /// (tick_array.rs `has_limit_orders`).
    pub(super) fn has_limit_orders(&self) -> bool {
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
    pub(super) fn tick_count(tick_spacing: u16) -> i32 {
        TICK_ARRAY_SIZE * i32::from(tick_spacing)
    }

    /// `check_is_valid_start_index`.
    pub(super) fn check_is_valid_start_index(tick_index: i32, tick_spacing: u16) -> bool {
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
    pub(super) fn next_initialized_tick(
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
    pub(super) fn first_initialized_tick(&self, zero_for_one: bool) -> Option<ClmmTickState> {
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
