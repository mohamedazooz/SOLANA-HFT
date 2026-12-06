//! CLMM tick ↔ sqrt-price conversion (tick_math.rs exact port).

use arb_errors::{ArbError, ArbResult};

use super::sqrt_price::u256_to_u128;
use super::{MAX_SQRT_PRICE_X64, MAX_TICK, MIN_SQRT_PRICE_X64, MIN_TICK, Q64};
use crate::u256::U256;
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
