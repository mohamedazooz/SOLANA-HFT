//! `Pool` account fixed-offset decoding for the DAMM v2 (`cp-amm`) program.
//!
//! The pool is an anchor `#[zero_copy]` account (`#[repr(C, align(8))]`)
//! stored after the 8-byte `sha256("account:Pool")[:8]` discriminator. Every
//! field is read by its exact little-endian byte offset — verified against a
//! live mainnet pool (`8Pm2kZpnxD3hoMmt4bjStX2Pw2Z9abpbHzZxMPqxPmie`,
//! SOL/USDC: cliff numerator 400_000, protocol 20%, sqrt bounds matching the
//! published min/max price, tracked token amounts matching the vaults).
//! `Pool::INIT_SPACE` 1104 matches damm-v2 0.2.5 and 0.2.6; that layout
//! match is not a unique commit pin.

use arb_errors::{ArbError, ArbResult, DecodeError};
use solana_pubkey::Pubkey;

use crate::fees::FeeParams;

/// `sha256("account:Pool")[:8]`.
pub const POOL_DISCRIMINATOR: [u8; 8] = [0xf1, 0x9a, 0x6d, 0x04, 0x11, 0xb1, 0x6d, 0xbc];

/// Full on-chain size: 8-byte discriminator + `Pool::INIT_SPACE` (1104).
pub const POOL_ACCOUNT_LEN: usize = 1112;

/// `Pool` fields, byte offsets from the start of the full account data
/// (discriminator included). The table documents the complete wire layout;
/// not every field is consumed by the quote path.
#[allow(dead_code)]
pub mod off {
    pub const BASE_FEE_CLIFF_NUMERATOR: usize = 8;
    pub const BASE_FEE_MODE: usize = 16;
    pub const BASE_FEE_NUMBER_OF_PERIOD: usize = 22;
    /// Time-scheduler mode only (`PodAlignedFeeTimeScheduler`).
    pub const BASE_FEE_PERIOD_FREQUENCY: usize = 24;
    /// Market-cap-scheduler mode only (`PodAlignedFeeMarketCapScheduler`).
    pub const BASE_FEE_SQRT_PRICE_STEP_BPS: usize = 24;
    /// Market-cap-scheduler mode only.
    pub const BASE_FEE_SCHEDULER_EXPIRATION_DURATION: usize = 28;
    pub const BASE_FEE_REDUCTION_FACTOR: usize = 32;
    pub const PROTOCOL_FEE_PERCENT: usize = 48;
    pub const REFERRAL_FEE_PERCENT: usize = 50;
    pub const COMPOUNDING_FEE_BPS: usize = 54;
    pub const DYNAMIC_FEE_INITIALIZED: usize = 56;
    pub const DYNAMIC_MAX_VOLATILITY_ACCUMULATOR: usize = 64;
    pub const DYNAMIC_VARIABLE_FEE_CONTROL: usize = 68;
    pub const DYNAMIC_BIN_STEP: usize = 72;
    pub const DYNAMIC_FILTER_PERIOD: usize = 74;
    pub const DYNAMIC_DECAY_PERIOD: usize = 76;
    pub const DYNAMIC_REDUCTION_FACTOR: usize = 78;
    pub const DYNAMIC_LAST_UPDATE_TIMESTAMP: usize = 80;
    pub const DYNAMIC_BIN_STEP_U128: usize = 88;
    pub const DYNAMIC_SQRT_PRICE_REFERENCE: usize = 104;
    pub const DYNAMIC_VOLATILITY_ACCUMULATOR: usize = 120;
    pub const DYNAMIC_VOLATILITY_REFERENCE: usize = 136;
    pub const INIT_SQRT_PRICE: usize = 152;
    pub const TOKEN_A_MINT: usize = 168;
    pub const TOKEN_B_MINT: usize = 200;
    pub const TOKEN_A_VAULT: usize = 232;
    pub const TOKEN_B_VAULT: usize = 264;
    pub const LIQUIDITY: usize = 360;
    pub const SQRT_MIN_PRICE: usize = 424;
    pub const SQRT_MAX_PRICE: usize = 440;
    pub const SQRT_PRICE: usize = 456;
    pub const ACTIVATION_POINT: usize = 472;
    pub const ACTIVATION_TYPE: usize = 480;
    pub const POOL_STATUS: usize = 481;
    pub const COLLECT_FEE_MODE: usize = 484;
    pub const POOL_TYPE: usize = 485;
    pub const FEE_VERSION: usize = 486;
    pub const TOKEN_A_AMOUNT: usize = 680;
    pub const TOKEN_B_AMOUNT: usize = 688;
    pub const LAYOUT_VERSION: usize = 696;
}

/// `PoolStatus::Enable`.
pub const POOL_STATUS_ENABLE: u8 = 0;

/// `CollectFeeMode` values.
pub const COLLECT_FEE_MODE_BOTH_TOKEN: u8 = 0;
pub const COLLECT_FEE_MODE_ONLY_B: u8 = 1;
pub const COLLECT_FEE_MODE_COMPOUNDING: u8 = 2;

/// `ActivationType::Slot`.
pub const ACTIVATION_TYPE_SLOT: u8 = 0;
/// `ActivationType::Timestamp`.
pub const ACTIVATION_TYPE_TIMESTAMP: u8 = 1;

/// `LayoutVersion::V1`: pools track `token_a_amount` / `token_b_amount`.
pub const LAYOUT_VERSION_TRACKED_AMOUNTS: u8 = 1;

/// Fully decoded pricing-relevant `Pool` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolState {
    /// Mint of token A, the first side of the pair.
    pub token_a_mint: Pubkey,
    /// Mint of token B, the second side of the pair.
    pub token_b_mint: Pubkey,
    /// Vault account holding token A reserves for this pool.
    pub token_a_vault: Pubkey,
    /// Vault account holding token B reserves for this pool.
    pub token_b_vault: Pubkey,
    /// Constant liquidity `L` of the single concentrated range.
    pub liquidity: u128,
    /// Lower bound of the pool's concentrated square-root price range.
    pub sqrt_min_price: u128,
    /// Upper bound of the pool's concentrated square-root price range.
    pub sqrt_max_price: u128,
    /// Current square-root price, validated to lie within the range above.
    pub sqrt_price: u128,
    /// Slot or timestamp (per `activation_type`) at which the pool activates.
    pub activation_point: u64,
    /// `ActivationType` tag: whether `activation_point` is a slot or a timestamp.
    pub activation_type: u8,
    /// `PoolStatus` tag; only `POOL_STATUS_ENABLE` pools are quotable.
    pub pool_status: u8,
    /// `CollectFeeMode` tag selecting how protocol/LP fees are collected.
    pub collect_fee_mode: u8,
    /// Tracked token A amount (layout v1), used by compounding constant-product legs.
    pub token_a_amount: u64,
    /// Tracked token B amount (layout v1), used by compounding constant-product legs.
    pub token_b_amount: u64,
    /// Pool account layout version; 1 tracks the token amounts above.
    pub layout_version: u8,
    /// Base, dynamic, and protocol fee parameters decoded from the pool.
    pub fees: FeeParams,
}

fn too_short(need: usize, got: usize) -> ArbError {
    ArbError::Decode(DecodeError::TooShort { need, got })
}

pub(crate) fn read_pubkey(data: &[u8], at: usize) -> ArbResult<Pubkey> {
    let range = data
        .get(at..at + 32)
        .ok_or_else(|| too_short(at + 32, data.len()))?;
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(range);
    Ok(Pubkey::new_from_array(bytes))
}

pub(crate) fn read_u64(data: &[u8], at: usize) -> ArbResult<u64> {
    let range = data
        .get(at..at + 8)
        .ok_or_else(|| too_short(at + 8, data.len()))?;
    Ok(u64::from_le_bytes(range.try_into().unwrap_or([0u8; 8])))
}

pub(crate) fn read_u128(data: &[u8], at: usize) -> ArbResult<u128> {
    let range = data
        .get(at..at + 16)
        .ok_or_else(|| too_short(at + 16, data.len()))?;
    Ok(u128::from_le_bytes(range.try_into().unwrap_or([0u8; 16])))
}

fn read_u16(data: &[u8], at: usize) -> ArbResult<u16> {
    let range = data
        .get(at..at + 2)
        .ok_or_else(|| too_short(at + 2, data.len()))?;
    Ok(u16::from_le_bytes(range.try_into().unwrap_or([0u8; 2])))
}

fn read_u32(data: &[u8], at: usize) -> ArbResult<u32> {
    let range = data
        .get(at..at + 4)
        .ok_or_else(|| too_short(at + 4, data.len()))?;
    Ok(u32::from_le_bytes(range.try_into().unwrap_or([0u8; 4])))
}

/// Decode a raw `Pool` account payload (discriminator included). Rejects any
/// structurally impossible state explicitly instead of best-effort quoting.
pub fn decode_pool(data: &[u8]) -> ArbResult<PoolState> {
    if data.len() < POOL_ACCOUNT_LEN {
        return Err(DecodeError::TooShort {
            need: POOL_ACCOUNT_LEN,
            got: data.len(),
        }
        .into());
    }
    if data[..8] != POOL_DISCRIMINATOR {
        return Err(DecodeError::Discriminator {
            expected: POOL_DISCRIMINATOR,
            actual: data[..8].to_vec(),
        }
        .into());
    }

    let base_fee_mode = data[off::BASE_FEE_MODE];
    if base_fee_mode > crate::fees::BASE_FEE_MODE_MARKET_CAP_EXPONENTIAL {
        return Err(ArbError::Decode(DecodeError::UnsupportedVersion(
            base_fee_mode,
        )));
    }

    let collect_fee_mode = data[off::COLLECT_FEE_MODE];
    if collect_fee_mode > COLLECT_FEE_MODE_COMPOUNDING {
        return Err(DecodeError::Malformed {
            field: "collect_fee_mode",
            reason: format!("unknown value {collect_fee_mode}"),
        }
        .into());
    }

    let activation_type = data[off::ACTIVATION_TYPE];
    if activation_type > ACTIVATION_TYPE_TIMESTAMP {
        return Err(DecodeError::Malformed {
            field: "activation_type",
            reason: format!("unknown value {activation_type}"),
        }
        .into());
    }

    let fee_version = data[off::FEE_VERSION];
    if fee_version > 1 {
        return Err(ArbError::Decode(DecodeError::UnsupportedVersion(
            fee_version,
        )));
    }

    let sqrt_min_price = read_u128(data, off::SQRT_MIN_PRICE)?;
    let sqrt_max_price = read_u128(data, off::SQRT_MAX_PRICE)?;
    let sqrt_price = read_u128(data, off::SQRT_PRICE)?;
    if sqrt_min_price >= sqrt_max_price {
        return Err(DecodeError::Malformed {
            field: "sqrt_min_price",
            reason: format!("{sqrt_min_price} >= sqrt_max_price {sqrt_max_price}"),
        }
        .into());
    }
    if sqrt_price < sqrt_min_price || sqrt_price > sqrt_max_price {
        return Err(DecodeError::Malformed {
            field: "sqrt_price",
            reason: format!("{sqrt_price} outside [{sqrt_min_price}, {sqrt_max_price}]"),
        }
        .into());
    }

    // Official cp-amm: compounding_fee_bps is 0..=10_000 and is only meaningful
    // on a compounding pool, where it splits the LP fee between reserves and
    // claimable balance. It is not an extra trader fee. A value outside that
    // range, or a non-zero value on another collect-fee mode, is rejected.
    let compounding_fee_bps = read_u16(data, off::COMPOUNDING_FEE_BPS)?;
    if compounding_fee_bps > 10_000 {
        return Err(DecodeError::Malformed {
            field: "compounding_fee_bps",
            reason: format!("{compounding_fee_bps} exceeds 10_000"),
        }
        .into());
    }
    if collect_fee_mode != COLLECT_FEE_MODE_COMPOUNDING && compounding_fee_bps != 0 {
        return Err(DecodeError::Malformed {
            field: "compounding_fee_bps",
            reason: "non-zero compounding fee is only valid in compounding collect-fee mode".into(),
        }
        .into());
    }

    let fees = FeeParams {
        base_fee_mode,
        cliff_fee_numerator: read_u64(data, off::BASE_FEE_CLIFF_NUMERATOR)?,
        number_of_period: read_u16(data, off::BASE_FEE_NUMBER_OF_PERIOD)?,
        period_frequency: read_u64(data, off::BASE_FEE_PERIOD_FREQUENCY)?,
        sqrt_price_step_bps: read_u32(data, off::BASE_FEE_SQRT_PRICE_STEP_BPS)?,
        scheduler_expiration_duration: read_u32(data, off::BASE_FEE_SCHEDULER_EXPIRATION_DURATION)?,
        reduction_factor: read_u64(data, off::BASE_FEE_REDUCTION_FACTOR)?,
        protocol_fee_percent: data[off::PROTOCOL_FEE_PERCENT],
        compounding_fee_bps,
        dynamic: crate::fees::DynamicFeeParams {
            initialized: data[off::DYNAMIC_FEE_INITIALIZED] != 0,
            max_volatility_accumulator: read_u32(data, off::DYNAMIC_MAX_VOLATILITY_ACCUMULATOR)?,
            variable_fee_control: read_u32(data, off::DYNAMIC_VARIABLE_FEE_CONTROL)?,
            bin_step: read_u16(data, off::DYNAMIC_BIN_STEP)?,
            filter_period: read_u16(data, off::DYNAMIC_FILTER_PERIOD)?,
            decay_period: read_u16(data, off::DYNAMIC_DECAY_PERIOD)?,
            reduction_factor: read_u16(data, off::DYNAMIC_REDUCTION_FACTOR)?,
            last_update_timestamp: read_u64(data, off::DYNAMIC_LAST_UPDATE_TIMESTAMP)?,
            bin_step_u128: read_u128(data, off::DYNAMIC_BIN_STEP_U128)?,
            sqrt_price_reference: read_u128(data, off::DYNAMIC_SQRT_PRICE_REFERENCE)?,
            volatility_accumulator: read_u128(data, off::DYNAMIC_VOLATILITY_ACCUMULATOR)?,
            volatility_reference: read_u128(data, off::DYNAMIC_VOLATILITY_REFERENCE)?,
        },
        init_sqrt_price: read_u128(data, off::INIT_SQRT_PRICE)?,
        activation_point: read_u64(data, off::ACTIVATION_POINT)?,
        fee_version,
    };

    Ok(PoolState {
        token_a_mint: read_pubkey(data, off::TOKEN_A_MINT)?,
        token_b_mint: read_pubkey(data, off::TOKEN_B_MINT)?,
        token_a_vault: read_pubkey(data, off::TOKEN_A_VAULT)?,
        token_b_vault: read_pubkey(data, off::TOKEN_B_VAULT)?,
        liquidity: read_u128(data, off::LIQUIDITY)?,
        sqrt_min_price,
        sqrt_max_price,
        sqrt_price,
        activation_point: read_u64(data, off::ACTIVATION_POINT)?,
        activation_type,
        pool_status: data[off::POOL_STATUS],
        collect_fee_mode,
        token_a_amount: read_u64(data, off::TOKEN_A_AMOUNT)?,
        token_b_amount: read_u64(data, off::TOKEN_B_AMOUNT)?,
        layout_version: data[off::LAYOUT_VERSION],
        fees,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a pool payload with sane defaults; tests tweak single fields.
    pub(crate) fn pool_bytes() -> Vec<u8> {
        let mut d = vec![0u8; POOL_ACCOUNT_LEN];
        d[..8].copy_from_slice(&POOL_DISCRIMINATOR);
        // cliff fee 400_000 (0.04% over 1e9), linear time scheduler unused
        d[off::BASE_FEE_CLIFF_NUMERATOR..off::BASE_FEE_CLIFF_NUMERATOR + 8]
            .copy_from_slice(&400_000u64.to_le_bytes());
        d[off::PROTOCOL_FEE_PERCENT] = 20;
        d[off::REFERRAL_FEE_PERCENT] = 20;
        d[off::INIT_SQRT_PRICE..off::INIT_SQRT_PRICE + 16]
            .copy_from_slice(&(1u128 << 64).to_le_bytes());
        d[off::TOKEN_A_MINT..off::TOKEN_A_MINT + 32].copy_from_slice(&[1u8; 32]);
        d[off::TOKEN_B_MINT..off::TOKEN_B_MINT + 32].copy_from_slice(&[2u8; 32]);
        d[off::TOKEN_A_VAULT..off::TOKEN_A_VAULT + 32].copy_from_slice(&[3u8; 32]);
        d[off::TOKEN_B_VAULT..off::TOKEN_B_VAULT + 32].copy_from_slice(&[4u8; 32]);
        d[off::LIQUIDITY..off::LIQUIDITY + 16].copy_from_slice(&(1u128 << 80).to_le_bytes());
        // sqrt bounds 0.5x .. 2x around 1.0 in Q64.64
        let sqrt_one = 1u128 << 64;
        let sqrt_min = (sqrt_one as f64 * 0.5f64.sqrt()) as u128;
        let sqrt_max = (sqrt_one as f64 * 2f64.sqrt()) as u128;
        d[off::SQRT_MIN_PRICE..off::SQRT_MIN_PRICE + 16].copy_from_slice(&sqrt_min.to_le_bytes());
        d[off::SQRT_MAX_PRICE..off::SQRT_MAX_PRICE + 16].copy_from_slice(&sqrt_max.to_le_bytes());
        d[off::SQRT_PRICE..off::SQRT_PRICE + 16].copy_from_slice(&sqrt_one.to_le_bytes());
        d[off::ACTIVATION_POINT..off::ACTIVATION_POINT + 8].copy_from_slice(&1u64.to_le_bytes());
        d[off::ACTIVATION_TYPE] = ACTIVATION_TYPE_TIMESTAMP;
        d[off::POOL_STATUS] = POOL_STATUS_ENABLE;
        d[off::COLLECT_FEE_MODE] = COLLECT_FEE_MODE_BOTH_TOKEN;
        d[off::TOKEN_A_AMOUNT..off::TOKEN_A_AMOUNT + 8]
            .copy_from_slice(&1_000_000u64.to_le_bytes());
        d[off::TOKEN_B_AMOUNT..off::TOKEN_B_AMOUNT + 8]
            .copy_from_slice(&1_000_000u64.to_le_bytes());
        d[off::LAYOUT_VERSION] = LAYOUT_VERSION_TRACKED_AMOUNTS;
        d
    }

    #[test]
    fn decodes_sane_defaults() {
        let state = decode_pool(&pool_bytes()).expect("decodes");
        assert_eq!(state.fees.cliff_fee_numerator, 400_000);
        assert_eq!(state.fees.protocol_fee_percent, 20);
        assert_eq!(state.fees.compounding_fee_bps, 0);
        assert_eq!(state.collect_fee_mode, COLLECT_FEE_MODE_BOTH_TOKEN);
        assert_eq!(state.activation_type, ACTIVATION_TYPE_TIMESTAMP);
        assert_eq!(state.layout_version, LAYOUT_VERSION_TRACKED_AMOUNTS);
        assert!(state.liquidity > 0);
    }

    #[test]
    fn rejects_compounding_fee_outside_the_official_range() {
        let mut data = pool_bytes();
        data[off::COMPOUNDING_FEE_BPS..off::COMPOUNDING_FEE_BPS + 2]
            .copy_from_slice(&10_001u16.to_le_bytes());
        let err = decode_pool(&data).unwrap_err();
        assert!(err.to_string().contains("compounding_fee_bps"), "{err}");
    }

    #[test]
    fn rejects_nonzero_compounding_fee_outside_compounding_mode() {
        let mut data = pool_bytes();
        data[off::COMPOUNDING_FEE_BPS..off::COMPOUNDING_FEE_BPS + 2]
            .copy_from_slice(&1u16.to_le_bytes());
        let err = decode_pool(&data).unwrap_err();
        assert!(
            err.to_string().contains("compounding collect-fee mode"),
            "{err}"
        );
    }

    #[test]
    fn decodes_complete_dynamic_fee_reference_state() {
        let mut data = pool_bytes();
        let q64 = 1u128 << 64;
        data[off::DYNAMIC_FEE_INITIALIZED] = 1;
        data[off::DYNAMIC_MAX_VOLATILITY_ACCUMULATOR..off::DYNAMIC_MAX_VOLATILITY_ACCUMULATOR + 4]
            .copy_from_slice(&60_000u32.to_le_bytes());
        data[off::DYNAMIC_VARIABLE_FEE_CONTROL..off::DYNAMIC_VARIABLE_FEE_CONTROL + 4]
            .copy_from_slice(&2_500u32.to_le_bytes());
        data[off::DYNAMIC_BIN_STEP..off::DYNAMIC_BIN_STEP + 2]
            .copy_from_slice(&100u16.to_le_bytes());
        data[off::DYNAMIC_FILTER_PERIOD..off::DYNAMIC_FILTER_PERIOD + 2]
            .copy_from_slice(&10u16.to_le_bytes());
        data[off::DYNAMIC_DECAY_PERIOD..off::DYNAMIC_DECAY_PERIOD + 2]
            .copy_from_slice(&60u16.to_le_bytes());
        data[off::DYNAMIC_REDUCTION_FACTOR..off::DYNAMIC_REDUCTION_FACTOR + 2]
            .copy_from_slice(&5_000u16.to_le_bytes());
        data[off::DYNAMIC_LAST_UPDATE_TIMESTAMP..off::DYNAMIC_LAST_UPDATE_TIMESTAMP + 8]
            .copy_from_slice(&1_000u64.to_le_bytes());
        data[off::DYNAMIC_BIN_STEP_U128..off::DYNAMIC_BIN_STEP_U128 + 16]
            .copy_from_slice(&(q64 / 100).to_le_bytes());
        data[off::DYNAMIC_SQRT_PRICE_REFERENCE..off::DYNAMIC_SQRT_PRICE_REFERENCE + 16]
            .copy_from_slice(&q64.to_le_bytes());
        data[off::DYNAMIC_VOLATILITY_ACCUMULATOR..off::DYNAMIC_VOLATILITY_ACCUMULATOR + 16]
            .copy_from_slice(&100_000u128.to_le_bytes());
        data[off::DYNAMIC_VOLATILITY_REFERENCE..off::DYNAMIC_VOLATILITY_REFERENCE + 16]
            .copy_from_slice(&80_000u128.to_le_bytes());

        let state = decode_pool(&data).expect("dynamic pool decodes");
        let dynamic = state.fees.dynamic;
        assert!(dynamic.initialized);
        assert_eq!(dynamic.max_volatility_accumulator, 60_000);
        assert_eq!(dynamic.filter_period, 10);
        assert_eq!(dynamic.decay_period, 60);
        assert_eq!(dynamic.reduction_factor, 5_000);
        assert_eq!(dynamic.last_update_timestamp, 1_000);
        assert_eq!(dynamic.bin_step_u128, q64 / 100);
        assert_eq!(dynamic.sqrt_price_reference, q64);
        assert_eq!(dynamic.volatility_accumulator, 100_000);
        assert_eq!(dynamic.volatility_reference, 80_000);
    }

    #[test]
    fn rejects_short_and_wrong_discriminator() {
        let short = vec![0u8; POOL_ACCOUNT_LEN - 1];
        assert!(matches!(
            decode_pool(&short),
            Err(ArbError::Decode(DecodeError::TooShort { .. }))
        ));
        let mut d = pool_bytes();
        d[0] = 0x00;
        assert!(matches!(
            decode_pool(&d),
            Err(ArbError::Decode(DecodeError::Discriminator { .. }))
        ));
    }

    #[test]
    fn rejects_unknown_enums_and_versions() {
        for (offset, value) in [
            (off::BASE_FEE_MODE, 9u8),
            (off::COLLECT_FEE_MODE, 3u8),
            (off::ACTIVATION_TYPE, 2u8),
            (off::FEE_VERSION, 2u8),
        ] {
            let mut d = pool_bytes();
            d[offset] = value;
            assert!(
                decode_pool(&d).is_err(),
                "offset {offset} value {value} must be rejected"
            );
        }
    }

    #[test]
    fn rejects_price_outside_range() {
        let mut d = pool_bytes();
        let above_max = read_u128(&d, off::SQRT_MAX_PRICE).unwrap() + 1;
        d[off::SQRT_PRICE..off::SQRT_PRICE + 16].copy_from_slice(&above_max.to_le_bytes());
        assert!(matches!(
            decode_pool(&d),
            Err(ArbError::Decode(DecodeError::Malformed { .. }))
        ));
    }

    #[test]
    fn live_mainnet_pool_decodes_to_published_state() {
        // Live account bytes fetched from mainnet RPC for
        // 8Pm2kZpnxD3hoMmt4bjStX2Pw2Z9abpbHzZxMPqxPmie (SOL/USDC).
        let hex = include_str!("../tests/fixtures/mainnet_pool.hex");
        let data = hex_to_bytes(hex.trim());
        let state = decode_pool(&data).expect("live pool decodes");
        assert_eq!(state.fees.cliff_fee_numerator, 400_000);
        assert_eq!(
            state.fees.base_fee_mode,
            crate::fees::BASE_FEE_MODE_TIME_LINEAR
        );
        assert_eq!(state.fees.protocol_fee_percent, 20);
        assert_eq!(state.collect_fee_mode, COLLECT_FEE_MODE_BOTH_TOKEN);
        assert_eq!(state.activation_type, ACTIVATION_TYPE_TIMESTAMP);
        assert_eq!(state.pool_status, POOL_STATUS_ENABLE);
        assert_eq!(
            state.token_a_mint.to_string(),
            "So11111111111111111111111111111111111111112"
        );
        assert_eq!(
            state.token_b_mint.to_string(),
            "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        );
        assert_eq!(
            state.token_a_vault.to_string(),
            "sx8hCMCauCdbZ7sVBGSJmH7b7JmtuN8d8YwYmBpuPLH"
        );
        assert_eq!(
            state.token_b_vault.to_string(),
            "8S8HjmPZr8tNNEmMj5pcqS5RN73uF6DmcUDEDaoUQ1Ei"
        );
        assert_eq!(state.token_a_amount, 15_368_827_744_016);
        assert_eq!(state.layout_version, LAYOUT_VERSION_TRACKED_AMOUNTS);
        // sqrt bounds reproduce the published pool price window:
        // (sqrt/2^64)^2 == 0.70 .. 4.40 (USDC per lamport-scaled SOL).
        let price = (state.sqrt_price as f64) / (1u128 << 64) as f64;
        let price = price * price;
        assert!((price - 0.0714).abs() < 0.001, "price {price}");
        let min_price = (state.sqrt_min_price as f64) / (1u128 << 64) as f64;
        let min_price = min_price * min_price;
        assert!((min_price - 0.0700).abs() < 0.001, "min {min_price}");
    }

    fn hex_to_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect()
    }
}
