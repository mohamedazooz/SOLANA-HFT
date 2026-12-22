use super::*;
use crate::{
    CLMM_BITMAP_EXTENSION_DISC, CLMM_BITMAP_EXTENSION_LEN, CLMM_POOL_DISC, CLMM_POOL_STATE_LEN,
};
use arb_errors::{ArbError, ArbResult};
use solana_pubkey::Pubkey;

#[allow(unused_imports)]
use super::{
    bitmap::*, liquidity::*, pool_state::*, sqrt_price::*, swap::*, swap_step::*, tick_array::*,
    tick_math::*, traversal::*,
};

use super::bitmap::{
    get_bitmap_offset, get_bitmap_tick_boundary, is_overflow_default_tickarray_bitmap,
    tick_array_offset_in_bitmap,
};
use super::pool_state::pool_layout;
use super::sqrt_price::{
    get_next_sqrt_price_from_amount_0_rounding_up, get_next_sqrt_price_from_amount_1_rounding_down,
};
use super::swap::split_fees;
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
    let bit = tick_array_offset_in_bitmap(start, spacing).expect("offset in range") as usize;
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
    assert_eq!(
        get_bitmap_tick_boundary(-430080, 1).unwrap(),
        (-430080, -399360)
    );
    assert_eq!(
        get_bitmap_tick_boundary(-460800, 1).unwrap(),
        (-460800, -430080)
    );
    assert_eq!(
        get_bitmap_tick_boundary(430080, 1).unwrap(),
        (430080, 460800)
    );
    assert_eq!(
        get_bitmap_tick_boundary(399360, 1).unwrap(),
        (399360, 430080)
    );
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
        next_initialized_tick_array_start_with_ext(empty_default, 10, Some(&extension), 0, false,)
            .expect("positive extension transition"),
        Some(307_200),
    );
    assert_eq!(
        next_initialized_tick_array_start_with_ext(empty_default, 10, Some(&extension), 0, true,)
            .expect("negative extension transition"),
        Some(-307_800),
    );

    for zero_for_one in [false, true] {
        let error =
            next_initialized_tick_array_start_with_ext(empty_default, 10, None, 0, zero_for_one)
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
    let next = get_next_sqrt_price_from_amount_0_rounding_up(Q64, 1 << 64, 1 << 63, true).unwrap();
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
    let step =
        compute_swap_step(Q64, target, liquidity, 1_000, 120_000, true, false).expect("dust step");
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
    assert_eq!(capped.fee_rate(10, 99_950).unwrap(), 100_000);
    assert!(capped.fee_rate(10, 120_000).is_err());
}

#[test]
fn dynamic_fee_accumulator_persists_across_initialized_tick_boundaries() {
    let pool_key = Pubkey::new_from_array([9u8; 32]);
    let timestamp = 1_700_000_000i64;
    let base_fee_rate = 10_000u32;
    let initial_dynamic_fee = ClmmDynamicFeeInfo {
        filter_period: 60,
        decay_period: 3_600,
        reduction_factor: 5_000,
        dynamic_fee_control: 99_999,
        max_volatility_accumulator: 100_000,
        tick_spacing_index_reference: 0,
        volatility_reference: 0,
        volatility_accumulator: 10_000,
        last_update_timestamp: 1_699_999_000,
    };

    let mut pool = walk_pool(10);
    pool.dynamic_fee_enabled = true;
    pool.dynamic_fee_info = Some(initial_dynamic_fee);
    pool.tick_array_bitmap = bmp1024(&[512]);

    // Three consecutive initialized spacing boundaries force three outer
    // iterations of the swap walk while keeping liquidity constant.
    let mut arrays = BTreeMap::new();
    arrays.insert(
        0,
        array_with_ticks(
            0,
            &pool_key,
            vec![
                tick_in_array(0, 0, 0),
                tick_in_array(10, 0, 1),
                tick_in_array(20, 0, 1),
                tick_in_array(30, 0, 1),
            ],
        ),
    );
    let limit = get_sqrt_price_at_tick(30).expect("tick 30 sqrt price");
    let amount = u64::MAX / 4;
    let mut loader = |start: i32| -> ArbResult<ClmmTickArrayState> {
        arrays
            .get(&start)
            .cloned()
            .ok_or_else(|| ArbError::Protocol("missing tick array in dynamic-fee fixture".into()))
    };
    let mut ctx = ClmmSwapContext {
        pool: &pool,
        pool_key: &pool_key,
        config: ClmmAmmConfig {
            protocol_fee_rate: 0,
            trade_fee_rate: base_fee_rate,
            fund_fee_rate: 0,
        },
        extension: None,
        load_tick_array: &mut loader,
        max_tick_arrays: 2,
        unix_timestamp: timestamp,
        depth_mode: false,
        boundaries: None,
    };

    let outcome = clmm_swap_exact_base_input(&mut ctx, amount, limit, false)
        .expect("dynamic-fee walk crosses all three initialized ticks");
    assert_eq!(outcome.sqrt_price_end_x64, limit);
    assert_eq!(outcome.tick_array_starts, vec![0]);

    // Independent step-by-step expectation using the official lifecycle:
    // update_reference once at swap start, then carry the accumulator and
    // spacing index across each initialized tick.
    let mut expected_info = initial_dynamic_fee;
    expected_info.update_reference(0, timestamp).unwrap();
    let mut remaining = amount;
    let mut sqrt = Q64;
    let mut expected_total_fee = 0u64;
    let mut observed_fee_rates = Vec::new();

    for (spacing_index, boundary_tick) in [10, 20, 30].into_iter().enumerate() {
        let spacing_index = i32::try_from(spacing_index).expect("small spacing index");
        expected_info
            .update_accumulator(spacing_index)
            .expect("volatility accumulator update");
        let fee_rate = expected_info
            .fee_rate(10, base_fee_rate)
            .expect("dynamic fee rate");
        observed_fee_rates.push(fee_rate);

        let target = get_sqrt_price_at_tick(boundary_tick).expect("boundary sqrt price");
        let step = compute_swap_step(
            sqrt,
            target,
            pool.liquidity,
            remaining,
            fee_rate,
            false,
            true,
        )
        .expect("boundary step");
        assert_eq!(
            step.sqrt_price_next_x64, target,
            "fixture input must reach every initialized tick"
        );

        let consumed = step
            .amount_in
            .checked_add(step.fee_amount)
            .expect("input plus fee");
        remaining = remaining.checked_sub(consumed).expect("remaining input");
        expected_total_fee = expected_total_fee
            .checked_add(step.fee_amount)
            .expect("total fee");
        sqrt = step.sqrt_price_next_x64;
    }

    assert_eq!(
        observed_fee_rates,
        vec![10_025, 10_225, 10_625],
        "the single-swap accumulator must progress from 5k to 15k to 25k"
    );
    assert_eq!(
        outcome.trade_fee, expected_total_fee,
        "the swap must not reset DynamicFeeInfo at each initialized tick"
    );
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
    filtered.update_reference(9, 1_700_000_059).unwrap();
    assert_eq!(filtered, initial);

    // Equality with filter_period starts the decay window on-chain.
    let mut filter_boundary = initial;
    filter_boundary.update_reference(9, 1_700_000_060).unwrap();
    assert_eq!(filter_boundary.tick_spacing_index_reference, 9);
    assert_eq!(filter_boundary.volatility_reference, 20_000);
    assert_eq!(filter_boundary.last_update_timestamp, 1_700_000_060);

    // Decay continues strictly below decay_period.
    let mut decayed = initial;
    decayed.update_reference(9, 1_700_000_061).unwrap();
    assert_eq!(decayed.tick_spacing_index_reference, 9);
    assert_eq!(decayed.volatility_reference, 20_000);
    assert_eq!(decayed.last_update_timestamp, 1_700_000_061);

    // Equality with decay_period resets the reference on-chain.
    let mut decay_boundary = initial;
    decay_boundary.update_reference(12, 1_700_003_600).unwrap();
    assert_eq!(decay_boundary.tick_spacing_index_reference, 12);
    assert_eq!(decay_boundary.volatility_reference, 0);
    assert_eq!(decay_boundary.last_update_timestamp, 1_700_003_600);

    // Reset continues strictly after decay_period.
    let mut reset = initial;
    reset.update_reference(12, 1_700_003_601).unwrap();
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
        seed_index: 0,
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

fn array_with_ticks(start: i32, pool: &Pubkey, ticks: Vec<ClmmTickState>) -> ClmmTickArrayState {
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
        boundaries: None,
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
        boundaries: None,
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
        boundaries: None,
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
        boundaries: None,
    };
    let outcome = clmm_swap_exact_base_input(&mut ctx, u64::MAX / 4, MIN_SQRT_PRICE_X64 + 1, true)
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

fn within_one(actual: u64, expected: u64) -> bool {
    actual.abs_diff(expected) <= 1
}

/// One snapshot: the pool tick sits in the extension bitmap (`spacing 10`,
/// start `-307_800`, the raydium-clmm overflow boundary). The quote is the
/// same value on a second read of that snapshot, matches `compute_swap_step`
/// within one raw unit, and is rejected when the extension account is absent.
#[test]
fn golden_extension_snapshot_quote_matches_swap_step() {
    let pool_key = Pubkey::new_from_array([9u8; 32]);
    let start = -307_800i32;
    let tick_current = -307_790i32;
    let mut pool = walk_pool(10);
    pool.tick_current = tick_current;
    pool.sqrt_price_x64 = get_sqrt_price_at_tick(tick_current).expect("sqrt");
    pool.tick_array_bitmap = Bitmap1024::from_limbs([0; 16]);
    let mut ext = empty_extension();
    ext.pool_id = pool_key;
    flip_ext_bit(&mut ext, start, 10);

    let mut arrays = BTreeMap::new();
    arrays.insert(
        start,
        array_with_ticks(start, &pool_key, vec![tick_in_array(start, 1, 1)]),
    );
    let limit = get_sqrt_price_at_tick(tick_current - 2).expect("limit");
    let amount = 1_000_000u64;
    let fee_rate = 3_000u32;

    let quote = |extension: Option<&ClmmBitmapExtension>| {
        let mut loader = |array_start: i32| -> ArbResult<ClmmTickArrayState> {
            arrays
                .get(&array_start)
                .cloned()
                .ok_or_else(|| ArbError::Protocol("missing tick array in fixture".into()))
        };
        let mut ctx = ClmmSwapContext {
            pool: &pool,
            pool_key: &pool_key,
            config: ClmmAmmConfig {
                protocol_fee_rate: 0,
                trade_fee_rate: fee_rate,
                fund_fee_rate: 0,
            },
            extension,
            load_tick_array: &mut loader,
            max_tick_arrays: 4,
            unix_timestamp: 1_700_000_000,
            depth_mode: false,
            boundaries: None,
        };
        clmm_swap_exact_base_input(&mut ctx, amount, limit, true)
    };

    let missing = quote(None).expect_err("extension is required");
    let missing = match missing {
        ClmmWalkError::Fatal(err) => err,
        other => panic!("expected a fatal rejection, got {other:?}"),
    };
    assert!(
        missing.to_string().contains("bitmap extension"),
        "{missing}"
    );

    let first = quote(Some(&ext)).expect("extension snapshot quotes");
    let second = quote(Some(&ext)).expect("same snapshot quotes again");
    assert_eq!(first, second, "same accounts and slot must not drift");
    assert_eq!(first.tick_array_starts, vec![start]);

    let step = compute_swap_step(
        pool.sqrt_price_x64,
        limit,
        pool.liquidity,
        amount,
        fee_rate,
        true,
        true,
    )
    .expect("official step");
    assert!(
        within_one(first.amount_1, step.amount_out),
        "out {} vs step {}",
        first.amount_1,
        step.amount_out
    );
    assert!(
        within_one(first.trade_fee, step.fee_amount),
        "fee {} vs step {}",
        first.trade_fee,
        step.fee_amount
    );
}

#[test]
fn golden_limit_order_tick_is_rejected_on_the_same_snapshot() {
    let pool = walk_pool(10);
    let pool_key = Pubkey::new_from_array([9u8; 32]);
    let mut crossed = tick_in_array(-600, 500_000_000_000_000, 500_000_000_000_000);
    crossed.orders_amount = 1;
    let mut arrays: BTreeMap<i32, ClmmTickArrayState> = BTreeMap::new();
    arrays.insert(0, array_with_ticks(0, &pool_key, vec![]));
    arrays.insert(-600, array_with_ticks(-600, &pool_key, vec![crossed]));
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
        boundaries: None,
    };
    let err = clmm_swap_exact_base_input(&mut ctx, 2_000_000_000_000_000, limit, true)
        .expect_err("limit orders are unsupported");
    let err = match err {
        ClmmWalkError::Fatal(err) => err,
        other => panic!("expected a fatal rejection, got {other:?}"),
    };
    assert!(err.to_string().contains("limit orders"), "{err}");
}
