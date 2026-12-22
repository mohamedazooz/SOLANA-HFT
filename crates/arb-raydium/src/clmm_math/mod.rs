//! Raydium CLMM (AMM v3) math, state decoding, and the exact-input swap walk.
//!
//! Everything here is an exact integer port of the on-chain program at
//! raydium-io/raydium-clmm @ `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`:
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
pub(crate) mod bitmap;
mod liquidity;
mod pool_state;
mod sqrt_price;
mod swap;
mod swap_step;
mod tick_array;
mod tick_math;
mod traversal;

pub(crate) use bitmap::ClmmBitmapExtension;
pub(crate) use liquidity::get_delta_amounts_for_swap;
pub(crate) use pool_state::{ClmmAmmConfig, ClmmPoolState};
pub(crate) use swap::{clmm_swap_exact_base_input_with_limits, BoundaryRecord, ClmmSwapContext};
pub(crate) use tick_array::{
    derive_bitmap_extension_pda, derive_tick_array_pda, ClmmTickArrayState,
};
pub(crate) use tick_math::get_sqrt_price_at_tick;
pub(crate) use traversal::{
    first_initialized_tick_array_start_with_ext, next_initialized_tick_array_start_with_ext_cap,
};

const Q64: u128 = 1u128 << 64;
pub(crate) const MIN_TICK: i32 = -443636;
pub(crate) const MAX_TICK: i32 = 443636;
pub(crate) const MIN_SQRT_PRICE_X64: u128 = 4295048016;
pub(crate) const MAX_SQRT_PRICE_X64: u128 = 79226673521066979257578248091;
/// `TICK_ARRAY_SIZE`.
pub(crate) const TICK_ARRAY_SIZE: i32 = 60;
/// `TICK_ARRAY_BITMAP_SIZE`.
pub(crate) const TICK_ARRAY_BITMAP_SIZE: i32 = 512;
/// `EXTENSION_TICKARRAY_BITMAP_SIZE`: 14 bitmaps per side.
pub(crate) const EXTENSION_BITMAP_COUNT: usize = 14;
/// `FEE_RATE_DENOMINATOR_VALUE` of the clmm program (u32 rates).
pub(crate) const FEE_DENOM: u32 = 1_000_000;
/// Safety bound on the swap-walk step count. A healthy pool consumes the
/// input in a handful of steps per tick crossed; hitting this bound means a
/// degenerate or corrupted state and the walk is rejected, never spun.
/// Defensive cap on bitmap-navigation rounds per array search (the on-chain
/// loop relies on extension geometry for termination; a corrupted bitmap
/// must not spin here).
pub(crate) const EXTENSION_NAV_CAP: usize = 64;

pub(crate) const MAX_WALK_STEPS: usize = 4096;

/// `PoolStatusBitIndex::Swap` (bit 4): `get_status_by_bit` requires the bit
/// to be CLEAR for swaps (`status & bit == 0`).
const STATUS_SWAP_BIT: u8 = 1 << 4;

/// `fee_on` values: 0 = FromInput, 1 = Token0Only, 2 = Token1Only.
const FEE_ON_FROM_INPUT: u8 = 0;
const FEE_ON_TOKEN0_ONLY: u8 = 1;
const FEE_ON_TOKEN1_ONLY: u8 = 2;

#[cfg(test)]
mod tests;
