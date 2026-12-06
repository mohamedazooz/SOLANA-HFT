//! CLMM tick-array traversal across the default bitmap and, when supplied,
//! the extension bitmaps (`pool_state.rs` navigation port).

use arb_errors::{ArbError, ArbResult};

use super::bitmap::{
    check_current_tick_array_is_initialized, is_overflow_default_tickarray_bitmap,
    next_initialized_tick_array_start_index, Bitmap1024, ClmmBitmapExtension,
};
use super::pool_state::ClmmPoolState;
use super::tick_array::ClmmTickArrayState;
#[cfg(test)]
use super::EXTENSION_NAV_CAP;
use super::{MAX_TICK, MIN_TICK, TICK_ARRAY_BITMAP_SIZE, TICK_ARRAY_SIZE};
#[cfg(test)]
pub(crate) fn next_initialized_tick_array_start_with_ext(
    bitmap: Bitmap1024,
    tick_spacing: u16,
    extension: Option<&ClmmBitmapExtension>,
    last_tick_array_start_index: i32,
    zero_for_one: bool,
) -> ArbResult<Option<i32>> {
    next_initialized_tick_array_start_with_ext_cap(
        bitmap,
        tick_spacing,
        extension,
        last_tick_array_start_index,
        zero_for_one,
        EXTENSION_NAV_CAP,
    )
}

pub(crate) fn next_initialized_tick_array_start_with_ext_cap(
    bitmap: Bitmap1024,
    tick_spacing: u16,
    extension: Option<&ClmmBitmapExtension>,
    last_tick_array_start_index: i32,
    zero_for_one: bool,
    extension_nav_cap: usize,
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
    for _ in 0..extension_nav_cap.max(1) {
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
