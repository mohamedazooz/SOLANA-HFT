//! CLMM tick-array bitmaps: the in-pool 1024-bit map, the 14+14 extension
//! bitmaps, and the exact on-chain navigation over both.

use arb_errors::{ArbError, ArbResult, DecodeError};
use solana_pubkey::Pubkey;

use super::tick_array::ClmmTickArrayState;
use super::{EXTENSION_BITMAP_COUNT, MAX_TICK, MIN_TICK, TICK_ARRAY_BITMAP_SIZE, TICK_ARRAY_SIZE};
use crate::{
    read_pubkey, read_u64, require_discriminator, CLMM_BITMAP_EXTENSION_DISC,
    CLMM_BITMAP_EXTENSION_LEN,
};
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

    pub(super) fn get_bitmap(
        &self,
        tick_index: i32,
        tick_spacing: u16,
    ) -> ArbResult<(usize, Bitmap512)> {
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
        let offset_in_bitmap = tick_array_offset_in_bitmap(tick_array_start_index, tick_spacing)?;
        let bit_index = usize::try_from(offset_in_bitmap)
            .map_err(|_| ArbError::Protocol("extension bitmap offset is negative".into()))?;
        let initialized = tickarray_bitmap.bit(bit_index);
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

        next_initialized_tick_array_in_bitmap(
            tickarray_bitmap,
            next_tick_array_start_index,
            tick_spacing,
            zero_for_one,
        )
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
pub(super) fn get_bitmap_offset(tick_index: i32, tick_spacing: u16) -> ArbResult<usize> {
    if !ClmmTickArrayState::check_is_valid_start_index(tick_index, tick_spacing) {
        return Err(ArbError::Protocol(format!(
            "invalid tick array start index {tick_index}"
        )));
    }
    check_extension_boundary(tick_index, tick_spacing)?;
    let ticks_in_one_bitmap = max_tick_in_tickarray_bitmap(tick_spacing);
    let abs = tick_index.unsigned_abs();
    let mut offset = abs / ticks_in_one_bitmap.unsigned_abs() - 1;
    if tick_index < 0 && abs.is_multiple_of(ticks_in_one_bitmap.unsigned_abs()) {
        offset -= 1;
    }
    usize::try_from(offset).map_err(|_| ArbError::Protocol("bitmap offset underflow".into()))
}

/// `TickArrayBitmapExtension::tick_array_offset_in_bitmap`.
pub(super) fn tick_array_offset_in_bitmap(
    tick_array_start_index: i32,
    tick_spacing: u16,
) -> ArbResult<i32> {
    let ticks_in_one_bitmap = max_tick_in_tickarray_bitmap(tick_spacing);
    let m = tick_array_start_index.unsigned_abs() % ticks_in_one_bitmap.unsigned_abs();
    let mut offset = m / ClmmTickArrayState::tick_count(tick_spacing).unsigned_abs();
    if tick_array_start_index < 0 && m != 0 {
        offset = TICK_ARRAY_BITMAP_SIZE.unsigned_abs() - offset;
    }
    i32::try_from(offset).map_err(|_| ArbError::Protocol("bitmap offset does not fit i32".into()))
}

/// `tick_array_bit_map::get_bitmap_tick_boundary`.
pub(super) fn get_bitmap_tick_boundary(
    tick_array_start_index: i32,
    tick_spacing: u16,
) -> ArbResult<(i32, i32)> {
    let ticks_in_one_bitmap = max_tick_in_tickarray_bitmap(tick_spacing);
    let mut m = tick_array_start_index.unsigned_abs() / ticks_in_one_bitmap.unsigned_abs();
    if tick_array_start_index < 0
        && !tick_array_start_index
            .unsigned_abs()
            .is_multiple_of(ticks_in_one_bitmap.unsigned_abs())
    {
        m += 1;
    }
    let min_value = i32::try_from(m * ticks_in_one_bitmap.unsigned_abs())
        .map_err(|_| ArbError::Protocol("bitmap boundary does not fit i32".into()))?;
    if tick_array_start_index < 0 {
        Ok((-min_value, -min_value + ticks_in_one_bitmap))
    } else {
        Ok((min_value, min_value + ticks_in_one_bitmap))
    }
}

/// `TickArrayBitmapExtension::next_initialized_tick_array_in_bitmap`.
fn next_initialized_tick_array_in_bitmap(
    tickarray_bitmap: Bitmap512,
    next_tick_array_start_index: i32,
    tick_spacing: u16,
    zero_for_one: bool,
) -> ArbResult<(bool, i32)> {
    let (bitmap_min_tick_boundary, bitmap_max_tick_boundary) =
        get_bitmap_tick_boundary(next_tick_array_start_index, tick_spacing)?;
    let offset_in_bitmap = tick_array_offset_in_bitmap(next_tick_array_start_index, tick_spacing)?;
    if zero_for_one {
        let shift = usize::try_from(TICK_ARRAY_BITMAP_SIZE - 1 - offset_in_bitmap)
            .map_err(|_| ArbError::Protocol("extension bitmap shift is negative".into()))?;
        let offset_bit_map = tickarray_bitmap.shift_left(shift);
        if offset_bit_map.is_zero() {
            Ok((false, bitmap_min_tick_boundary))
        } else {
            let next_bit = i32::from(offset_bit_map.leading_zeros() as u16);
            let next_array_start_index = next_tick_array_start_index
                - next_bit * ClmmTickArrayState::tick_count(tick_spacing);
            Ok((true, next_array_start_index))
        }
    } else {
        let shift = usize::try_from(offset_in_bitmap)
            .map_err(|_| ArbError::Protocol("extension bitmap offset is negative".into()))?;
        let offset_bit_map = tickarray_bitmap.shift_right(shift);
        if offset_bit_map.is_zero() {
            Ok((
                false,
                bitmap_max_tick_boundary - ClmmTickArrayState::tick_count(tick_spacing),
            ))
        } else {
            let next_bit = i32::from(offset_bit_map.trailing_zeros() as u16);
            let next_array_start_index = next_tick_array_start_index
                + next_bit * ClmmTickArrayState::tick_count(tick_spacing);
            Ok((true, next_array_start_index))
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
    let bit_pos = usize::try_from(compressed.unsigned_abs())
        .map_err(|_| ArbError::Protocol("compressed tick index is negative".into()))?;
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
    let bit_pos = usize::try_from(compressed.unsigned_abs())
        .map_err(|_| ArbError::Protocol("compressed tick index is negative".into()))?;
    Ok(if zero_for_one {
        let shifted = bit_map.shift_left(1024 - bit_pos - 1);
        if shifted.is_zero() {
            None
        } else {
            let bit_pos_i32 = i32::try_from(bit_pos)
                .map_err(|_| ArbError::Protocol("bitmap bit position overflows i32".into()))?;
            let next_bit = i32::try_from(shifted.leading_zeros())
                .map_err(|_| ArbError::Protocol("leading-zero count overflows i32".into()))?;
            Some((bit_pos_i32 - next_bit - 512) * multiplier)
        }
    } else {
        let shifted = bit_map.shift_right(bit_pos);
        if shifted.is_zero() {
            None
        } else {
            let bit_pos_i32 = i32::try_from(bit_pos)
                .map_err(|_| ArbError::Protocol("bitmap bit position overflows i32".into()))?;
            let next_bit = i32::try_from(shifted.trailing_zeros())
                .map_err(|_| ArbError::Protocol("trailing-zero count overflows i32".into()))?;
            Some((bit_pos_i32 + next_bit - 512) * multiplier)
        }
    })
}

/// `max_tick_in_tickarray_bitmap`.
pub(super) fn max_tick_in_tickarray_bitmap(tick_spacing: u16) -> i32 {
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
