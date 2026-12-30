#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Meteora DLMM Pro adapter.
//!
//! Source of truth (pinned, retrieved 2026-12-22):
//! - Repository `MeteoraAg/dlmm-pro-sdk` at
//!   `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`, crate `dlmm-pro-commons`.
//! - Quote: `commons/src/quote.rs::quote_exact_in` (+ `swap_with_tick`),
//!   tick step math in `commons/src/state.rs` (`Tick::get_swap_result_exact_in`
//!   and market-making/limit-order fills), curve math in
//!   `commons/src/math/{curve_math,tick_math,fee_sharing_math,base_fee_math,safe_math}.rs`,
//!   fee config in `commons/src/base_fee.rs` + `extensions.rs`
//!   (`FeeConfig::get_total_trading_fee_numerator`, dynamic-fee updates,
//!   bitmap traversal), activation in `commons/src/activation.rs`.
//! - Layouts: IDL `dlmm_pro 0.1.0` (`commons/idls/dlmm_pro.json`, program
//!   `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n`): `Pool` header is
//!   640 bytes followed by extension-gated tails (`PoolReward` 352 B when
//!   LiquidityMining is set, `PoolActivation` 128 B when ActivationAccess
//!   is set); `TickArray` header 56 B + tick tail (160 B/base tick,
//!   192 B/with-reward); `TickArrayBitmapExtension` header 800 B.
//! - Swap instruction: IDL `swap` (17 fixed accounts + remaining accounts:
//!   transfer-hook slices first, then tick arrays in traversal order).
//!
//! Why a local port instead of depending on `dlmm-pro-commons`: the pinned
//! commons targets `anchor-lang 1.0.2` (Solana 3.x/4.x SDK line), which
//! conflicts with this workspace's Solana 2.x protocol stack. The port
//! below follows the repo precedent (DAMM v2 and Raydium CLMM are local
//! ports for the same reason) and reuses only `ruint` for wide math.
//!
//! Scope limits (fail-closed):
//! - Quotes with `amount_left > 0` after the supplied tick arrays reject:
//!   the on-chain swap requires full input consumption
//!   (`NotConsumingFullAmountIn`).
//! - Mints with an active Token-2022 transfer hook reject: hook
//!   remaining-account resolution is not implemented.
//! - Tick arrays are selected from the pool/extension bitmaps exactly like
//!   upstream `tick_arrays_for_swap`; a missing array account rejects.

use arb_errors::{ArbError, ArbResult, DecodeError, RiskRejection};
use arb_protocol_interface::{
    spl_mint_decimals, AdapterVerificationStatus, BoundaryFill, DexAdapter, DiscoveredKeys,
    MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use ruint::aliases::{U1024, U256, U320, U512};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    transfer_fee::{TransferFee, TransferFeeConfig},
    transfer_hook::TransferHook,
    BaseStateWithExtensions, ExtensionType, StateWithExtensions,
};
use spl_token_2022::state::Mint;

/// Explicit differential-verification gate status.
/// Local port of pinned `dlmm-pro-commons` is reference-tested in raw integer
/// units; same-slot on-chain BPF/LiteSVM replay of this Rust crate has not been
/// executed yet.
pub const VERIFICATION_STATUS: AdapterVerificationStatus =
    AdapterVerificationStatus::ReferenceTested;

/// DLMM Pro mainnet program (`declare_id!` in the pinned IDL).
pub const DLMM_PRO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n");

/// Anchor discriminators (`sha256("account:<Name>")[:8]` from the IDL).
pub const POOL_DISCRIMINATOR: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];
/// Anchor discriminator for the `TickArray` account.
pub const TICK_ARRAY_DISCRIMINATOR: [u8; 8] = [69, 97, 189, 190, 110, 7, 66, 187];
/// Anchor discriminator for the `TickArrayBitmapExtension` account.
pub const BITMAP_EXTENSION_DISCRIMINATOR: [u8; 8] = [60, 150, 36, 219, 97, 128, 139, 153];
/// `sha256("global:swap")[:8]` (IDL `swap` discriminator).
const SWAP_DISCRIMINATOR: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];

/// Size in bytes of the `Pool` header account layout.
pub const POOL_INIT_SPACE: usize = 640;
/// Size in bytes of the `TickArray` header preceding the tick tail.
pub const TICK_ARRAY_INIT_SPACE: usize = 56;
const POOL_REWARD_INIT_SPACE: usize = 352;
const POOL_ACTIVATION_INIT_SPACE: usize = 128;
const BITMAP_EXTENSION_INIT_SPACE: usize = 800;
const TICK_INIT_SPACE: usize = 160;
const TICK_WITH_REWARD_INIT_SPACE: usize = 192;

const BITMAP_SIZE: i32 = 512;
const MAX_TICKS_PER_ARRAY: i32 = 128;
const MAX_TICK_ID: i32 = 443_636;
const MIN_TICK_ID: i32 = -443_636;
const MIN_SQRT_PRICE: u128 = 4_295_048_016;
const MAX_SQRT_PRICE: u128 = 79_226_673_515_401_279_992_447_579_055;
const FEE_DENOMINATOR: u64 = 1_000_000_000;
const MAX_FEE_NUMERATOR: u64 = 990_000_000;
const MAX_BASIS_POINT: u128 = 10_000;
const HOST_FEE_BPS: u64 = 2_000;
const MM_PROTOCOL_FEE_BPS: u16 = 1_000;
const MM_LAUNCH_POOL_PROTOCOL_FEE_BPS: u16 = 2_000;
const LIMIT_ORDER_PROTOCOL_FEE_BPS: u16 = 5_000;
const MAX_REFERENCE_AGE: u64 = 3_600;
const DOUBLE_MAX_BASIS_POINT: u128 = 20_000;
const EXTENSION_BITMAP_SIZE: usize = 6;

const COLLECT_FEE_MODE_OUTPUT_TOKEN: u8 = 0;
const COLLECT_FEE_MODE_ONLY_Y: u8 = 1;
const ACTIVATION_TYPE_SLOT: u8 = 0;
const ACTIVATION_TYPE_TIMESTAMP: u8 = 1;
const EXTENSION_LIQUIDITY_MINING: u8 = 1 << 0;
const EXTENSION_ACTIVATION_ACCESS: u8 = 1 << 1;

/// SPL Memo v3 program (IDL `swap` account `memo_program` address).
const MEMO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
const SPL_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

fn math_err(what: &'static str) -> ArbError {
    ArbError::Protocol(format!("DLMM Pro math: {what}"))
}

fn malformed(field: &'static str, reason: String) -> ArbError {
    ArbError::Decode(DecodeError::Malformed { field, reason })
}

fn read_u64(data: &[u8], offset: usize) -> ArbResult<u64> {
    let b = data.get(offset..offset + 8).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 8,
            got: data.len(),
        })
    })?;
    Ok(u64::from_le_bytes(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 8,
            got: data.len(),
        })
    })?))
}

fn read_u128(data: &[u8], offset: usize) -> ArbResult<u128> {
    let b = data.get(offset..offset + 16).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 16,
            got: data.len(),
        })
    })?;
    Ok(u128::from_le_bytes(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 16,
            got: data.len(),
        })
    })?))
}

fn read_u32(data: &[u8], offset: usize) -> ArbResult<u32> {
    let b = data.get(offset..offset + 4).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 4,
            got: data.len(),
        })
    })?;
    Ok(u32::from_le_bytes(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 4,
            got: data.len(),
        })
    })?))
}

fn read_i32(data: &[u8], offset: usize) -> ArbResult<i32> {
    Ok(read_u32(data, offset)? as i32)
}

fn read_u16(data: &[u8], offset: usize) -> ArbResult<u16> {
    let b = data.get(offset..offset + 2).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 2,
            got: data.len(),
        })
    })?;
    Ok(u16::from_le_bytes(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 2,
            got: data.len(),
        })
    })?))
}

fn read_u8(data: &[u8], offset: usize) -> ArbResult<u8> {
    data.get(offset).copied().ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 1,
            got: data.len(),
        })
    })
}

fn read_pubkey(data: &[u8], offset: usize) -> ArbResult<Pubkey> {
    let b = data.get(offset..offset + 32).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 32,
            got: data.len(),
        })
    })?;
    Ok(Pubkey::new_from_array(b.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 32,
            got: data.len(),
        })
    })?))
}

/// Decoded DLMM Pro `Pool` header (640 B) plus extension tails presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolState {
    /// Mint account for token X, the first token of this tick-based pair.
    pub token_x_mint: Pubkey,
    /// Mint account for token Y, the second token of this tick-based pair.
    pub token_y_mint: Pubkey,
    /// Reserve (vault) account holding token X for this pool.
    pub reserve_x: Pubkey,
    /// Reserve (vault) account holding token Y for this pool.
    pub reserve_y: Pubkey,
    /// Raw `BaseFeeConfig` bytes (mode byte + 31 data bytes).
    pub base_fee_config: [u8; 32],
    /// Cap applied to the dynamic-fee volatility accumulator.
    pub dyn_max_volatility_accumulator: u32,
    /// Control coefficient multiplied by the squared volatility accumulator
    /// to derive the variable (dynamic) fee component.
    pub dyn_variable_fee_control: u32,
    /// Filter period after which the dynamic-fee regime check refreshes the
    /// sqrt-price reference.
    pub dyn_filter_period: u16,
    /// Decay period within which the volatility reference is reduced rather
    /// than reset.
    pub dyn_decay_period: u16,
    /// Reduction factor, scaled by `MAX_BASIS_POINT`, applied to the
    /// volatility accumulator to produce the decayed volatility reference.
    pub dyn_reduction_factor: u16,
    /// Non-zero when the dynamic (variable) fee is initialized for this pool.
    pub dyn_initialized: u8,
    /// Reference sqrt price captured for dynamic-fee volatility tracking.
    pub var_sqrt_price_reference: u128,
    /// Timestamp of the last significant swap seen by dynamic-fee tracking.
    pub var_last_significant_swap_timestamp: u64,
    /// Timestamp at which the dynamic-fee reference values were last refreshed.
    pub var_last_reference_timestamp: u64,
    /// Accumulated volatility used to compute the dynamic fee component.
    pub var_volatility_accumulator: u32,
    /// Stored volatility reference folded into the dynamic-fee accumulator
    /// update.
    pub var_volatility_reference: u32,
    /// Partner account entitled to the partner fee share; the default pubkey
    /// means the pool has no partner.
    pub pool_partner: Pubkey,
    /// Partner fee share, in basis points of the applicable fee.
    pub partner_fee_bps: u16,
    /// Active liquidity aggregated across this pool's initialized ticks.
    pub liquidity: u128,
    /// Sqrt price at pool initialization.
    pub init_sqrt_price: u128,
    /// Current sqrt price of the pool.
    pub sqrt_price: u128,
    /// Cumulative fee growth per unit of liquidity for token X.
    pub fee_growth_global_x: u128,
    /// Cumulative fee growth per unit of liquidity for token Y.
    pub fee_growth_global_y: u128,
    /// Bitmap of initialized tick-array indexes in the range covered by the
    /// pool header; farther indexes live in the bitmap extension.
    pub tick_array_bitmap: [u64; 16],
    /// Slot or timestamp at which the pool activates, per `activation_type`.
    pub activation_point: u64,
    /// Tick ID nearest the current sqrt price.
    pub tick_current_id: i32,
    /// Spacing between initialized tick IDs.
    pub tick_spacing: u16,
    /// Bit-packed pool status; bit 0 clear means swaps are enabled.
    pub pool_status: u16,
    /// Pool type discriminator; value 2 denotes a launch pool.
    pub pool_type: u8,
    /// Raw token-X flag byte decoded from the `Pool` header.
    pub token_x_flag: u8,
    /// Raw token-Y flag byte decoded from the `Pool` header.
    pub token_y_flag: u8,
    /// Unit of `activation_point`: 0 selects slot, 1 selects timestamp.
    pub activation_type: u8,
    /// Fee-collection mode: 0 collects fees on the output token, 1 only on
    /// token Y.
    pub collect_fee_mode: u8,
    /// Extension-gated feature bitmask (bit 0: LiquidityMining, bit 1:
    /// ActivationAccess).
    pub extensions: u8,
    /// Flag byte equal to 1 when the tick-array bitmap extension account has
    /// been initialized for this pool.
    pub is_bitmap_extension_initialized: u8,
    /// `PoolActivation` tail (present iff ActivationAccess extension set).
    pub activation: Option<PoolActivation>,
}

/// Decoded `PoolActivation` tail, present when the ActivationAccess
/// extension is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolActivation {
    /// Pubkey recorded as the whitelisted swapper in the activation tail.
    pub whitelisted_swap: Pubkey,
    /// Two 16-byte activation infos (mode byte + pod data).
    pub activations: [[u8; 16]; 2],
}

impl PoolState {
    /// Returns true when the LiquidityMining extension bit is set.
    pub fn supports_liquidity_mining(&self) -> bool {
        self.extensions & EXTENSION_LIQUIDITY_MINING != 0
    }
    /// Returns true when the ActivationAccess extension bit is set.
    pub fn supports_activation_access(&self) -> bool {
        self.extensions & EXTENSION_ACTIVATION_ACCESS != 0
    }
    /// Returns true when the bitmap-extension flag byte equals 1.
    pub fn is_bitmap_extension_initialized(&self) -> bool {
        self.is_bitmap_extension_initialized == 1
    }
    /// Returns true when `pool_partner` is not the default pubkey.
    pub fn has_partner(&self) -> bool {
        self.pool_partner != Pubkey::default()
    }
    /// Returns true when `pool_type` is 2 (launch pool).
    pub fn is_launch_pool(&self) -> bool {
        self.pool_type == 2
    }
    /// `Pool::is_enable_status(Swap)`: bit 0 of `pool_status` clear.
    pub fn swaps_enabled(&self) -> bool {
        self.pool_status & 1 == 0
    }
}

/// Decode a `Pool` account (header + extension tails; owner/disc checked).
pub fn decode_pool(data: &[u8]) -> ArbResult<PoolState> {
    if data.len() < 8 + POOL_INIT_SPACE {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: 8 + POOL_INIT_SPACE,
            got: data.len(),
        }));
    }
    if data[..8] != POOL_DISCRIMINATOR {
        return Err(malformed(
            "pool_discriminator",
            "account is not a DLMM Pro Pool".into(),
        ));
    }
    let mut bitmap = [0u64; 16];
    for (i, limb) in bitmap.iter_mut().enumerate() {
        *limb = read_u64(data, 408 + i * 8)?;
    }
    let mut base_fee_config = [0u8; 32];
    base_fee_config.copy_from_slice(&data[168..200]);

    let extensions = read_u8(data, 575)?;
    let mut offset = 8 + POOL_INIT_SPACE;
    if extensions & EXTENSION_LIQUIDITY_MINING != 0 {
        offset += POOL_REWARD_INIT_SPACE;
        if data.len() < offset {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: offset,
                got: data.len(),
            }));
        }
    }
    let activation = if extensions & EXTENSION_ACTIVATION_ACCESS != 0 {
        let start = offset;
        if data.len() < start + POOL_ACTIVATION_INIT_SPACE {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: start + POOL_ACTIVATION_INIT_SPACE,
                got: data.len(),
            }));
        }
        let mut activations = [[0u8; 16]; 2];
        activations[0].copy_from_slice(&data[start + 96..start + 112]);
        activations[1].copy_from_slice(&data[start + 112..start + 128]);
        Some(PoolActivation {
            whitelisted_swap: read_pubkey(data, start)?,
            activations,
        })
    } else {
        None
    };

    Ok(PoolState {
        token_x_mint: read_pubkey(data, 8)?,
        token_y_mint: read_pubkey(data, 40)?,
        reserve_x: read_pubkey(data, 72)?,
        reserve_y: read_pubkey(data, 104)?,
        base_fee_config,
        dyn_max_volatility_accumulator: read_u32(data, 200)?,
        dyn_variable_fee_control: read_u32(data, 204)?,
        dyn_filter_period: read_u16(data, 208)?,
        dyn_decay_period: read_u16(data, 210)?,
        dyn_reduction_factor: read_u16(data, 212)?,
        dyn_initialized: read_u8(data, 216)?,
        var_sqrt_price_reference: read_u128(data, 232)?,
        var_last_significant_swap_timestamp: read_u64(data, 248)?,
        var_last_reference_timestamp: read_u64(data, 256)?,
        var_volatility_accumulator: read_u32(data, 264)?,
        var_volatility_reference: read_u32(data, 268)?,
        pool_partner: read_pubkey(data, 280)?,
        partner_fee_bps: read_u16(data, 568)?,
        liquidity: read_u128(data, 328)?,
        init_sqrt_price: read_u128(data, 344)?,
        sqrt_price: read_u128(data, 360)?,
        fee_growth_global_x: read_u128(data, 376)?,
        fee_growth_global_y: read_u128(data, 392)?,
        tick_array_bitmap: bitmap,
        activation_point: read_u64(data, 536)?,
        tick_current_id: read_i32(data, 560)?,
        tick_spacing: read_u16(data, 564)?,
        pool_status: read_u16(data, 566)?,
        pool_type: read_u8(data, 570)?,
        token_x_flag: read_u8(data, 571)?,
        token_y_flag: read_u8(data, 572)?,
        activation_type: read_u8(data, 573)?,
        collect_fee_mode: read_u8(data, 574)?,
        extensions,
        is_bitmap_extension_initialized: read_u8(data, 576)?,
        activation,
    })
}

/// One initialized tick inside a `TickArray` tail (160 B layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick {
    /// Sqrt price at this tick.
    pub sqrt_price: u128,
    /// Signed net liquidity change applied when a swap crosses this tick.
    pub liquidity_net: i128,
    /// Total gross liquidity referencing this tick.
    pub liquidity_gross: u128,
    /// Cumulative fee growth per unit of liquidity for token X below this tick.
    pub fee_growth_outside_x: u128,
    /// Cumulative fee growth per unit of liquidity for token Y below this tick.
    pub fee_growth_outside_y: u128,
    /// Number of positions or orders referencing this tick.
    pub ref_count: u64,
    /// Tick index this entry describes within its tick array.
    pub tick_id: i32,
    /// Flag equal to 1 when this tick's limit order is on the ask side.
    pub limit_order_ask_side: u8,
    /// Open (unfilled) limit-order amount at this tick.
    pub open_order_amount: u64,
    /// Total limit-order amount currently processing at this tick.
    pub total_processing_order_amount: u64,
    /// Remaining amount of the processed limit order still to be filled.
    pub processed_order_remaining_amount: u64,
    /// Age recorded for this tick's limit order.
    pub order_age: u64,
    /// Cumulative fulfilled limit-order amount in token X at this tick.
    pub fulfilled_order_amount_x: u64,
    /// Cumulative fulfilled limit-order amount in token Y at this tick.
    pub fulfilled_order_amount_y: u64,
    /// Limit-order fees accrued on the ask side at this tick.
    pub limit_order_fee_ask_side: u64,
    /// Limit-order fees accrued on the bid side at this tick.
    pub limit_order_fee_bid_side: u64,
}

impl Tick {
    fn decode(data: &[u8]) -> ArbResult<Self> {
        Ok(Self {
            sqrt_price: read_u128(data, 0)?,
            liquidity_net: read_u128(data, 16)? as i128,
            liquidity_gross: read_u128(data, 32)?,
            fee_growth_outside_x: read_u128(data, 48)?,
            fee_growth_outside_y: read_u128(data, 64)?,
            ref_count: read_u64(data, 80)?,
            tick_id: read_i32(data, 88)?,
            limit_order_ask_side: read_u8(data, 95)?,
            open_order_amount: read_u64(data, 96)?,
            total_processing_order_amount: read_u64(data, 104)?,
            processed_order_remaining_amount: read_u64(data, 112)?,
            order_age: read_u64(data, 120)?,
            fulfilled_order_amount_x: read_u64(data, 128)?,
            fulfilled_order_amount_y: read_u64(data, 136)?,
            limit_order_fee_ask_side: read_u64(data, 144)?,
            limit_order_fee_bid_side: read_u64(data, 152)?,
        })
    }

    /// Returns true when this tick carries gross liquidity or any open or
    /// processed limit-order amount.
    pub fn is_non_zero_liquidity(&self) -> bool {
        !(self.liquidity_gross == 0
            && self.open_order_amount == 0
            && self.processed_order_remaining_amount == 0)
    }
}

/// Decoded `TickArray` header + ticks.
#[derive(Debug, Clone)]
pub struct TickArrayState {
    /// Pool account this tick array belongs to.
    pub pool: Pubkey,
    /// Index of this tick array; its first tick ID follows from the pool's
    /// tick spacing.
    pub tick_index: i32,
    /// Ticks decoded from the tick-array tail in account order.
    pub ticks: Vec<Tick>,
}

/// Decode a `TickArray` account, checking its discriminator and decoding
/// each tick with the reward or no-reward stride selected by `with_rewards`.
pub fn decode_tick_array(data: &[u8], with_rewards: bool) -> ArbResult<TickArrayState> {
    if data.len() < 8 + TICK_ARRAY_INIT_SPACE {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: 8 + TICK_ARRAY_INIT_SPACE,
            got: data.len(),
        }));
    }
    if data[..8] != TICK_ARRAY_DISCRIMINATOR {
        return Err(malformed(
            "tick_array_discriminator",
            "account is not a DLMM Pro TickArray".into(),
        ));
    }
    let stride = if with_rewards {
        TICK_WITH_REWARD_INIT_SPACE
    } else {
        TICK_INIT_SPACE
    };
    let tail = &data[8 + TICK_ARRAY_INIT_SPACE..];
    if !tail.len().is_multiple_of(stride) {
        return Err(malformed(
            "tick_array_tail",
            format!(
                "tail length {} is not a multiple of tick stride {stride}",
                tail.len()
            ),
        ));
    }
    let ticks = tail
        .chunks_exact(stride)
        .map(Tick::decode)
        .collect::<ArbResult<Vec<_>>>()?;
    Ok(TickArrayState {
        pool: read_pubkey(data, 8)?,
        tick_index: read_i32(data, 40)?,
        ticks,
    })
}

/// Decoded `TickArrayBitmapExtension` header (800 B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapExtensionState {
    /// Pool account this tick-array bitmap extension belongs to.
    pub pool: Pubkey,
    /// Bitmap words marking initialized tick arrays at non-negative indexes
    /// beyond the range covered by the pool header bitmap.
    pub positive_bitmap: [[u64; 8]; 6],
    /// Bitmap words marking initialized tick arrays at negative indexes
    /// beyond the range covered by the pool header bitmap.
    pub negative_bitmap: [[u64; 8]; 6],
}

/// Decode a `TickArrayBitmapExtension` account, checking its discriminator
/// and minimum length.
pub fn decode_bitmap_extension(data: &[u8]) -> ArbResult<BitmapExtensionState> {
    if data.len() < 8 + BITMAP_EXTENSION_INIT_SPACE {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: 8 + BITMAP_EXTENSION_INIT_SPACE,
            got: data.len(),
        }));
    }
    if data[..8] != BITMAP_EXTENSION_DISCRIMINATOR {
        return Err(malformed(
            "bitmap_extension_discriminator",
            "account is not a DLMM Pro TickArrayBitmapExtension".into(),
        ));
    }
    let mut positive_bitmap = [[0u64; 8]; 6];
    let mut negative_bitmap = [[0u64; 8]; 6];
    for i in 0..6 {
        for j in 0..8 {
            positive_bitmap[i][j] = read_u64(data, 40 + (i * 8 + j) * 8)?;
            negative_bitmap[i][j] = read_u64(data, 424 + (i * 8 + j) * 8)?;
        }
    }
    Ok(BitmapExtensionState {
        pool: read_pubkey(data, 8)?,
        positive_bitmap,
        negative_bitmap,
    })
}

// ---------------------------------------------------------------------------
// Tick math (port of commons/src/math/tick_math.rs)
// ---------------------------------------------------------------------------

const LOG_B_2_X32: i128 = 59_543_866_431_248;
const BIT_PRECISION: u32 = 14;
const LOG_B_P_ERR_MARGIN_LOWER_X64: i128 = 184_467_440_737_095_516;
const LOG_B_P_ERR_MARGIN_UPPER_X64: i128 = 15_793_534_762_490_258_745;

/// `mul_shift_96` from upstream: `(n0 * n1) >> 96` without carry tracking,
/// valid inside the positive-tick boundary (see upstream docs).
fn mul_shift_96(n0: u128, n1: u128) -> u128 {
    let a = (n0 >> 64) as u64;
    let b = n0 as u64;
    let c = (n1 >> 64) as u64;
    let d = n1 as u64;
    let bd = (b as u128) * (d as u128);
    let ad = (a as u128) * (d as u128);
    let bc = (b as u128) * (c as u128);
    let ac = (a as u128) * (c as u128);
    let bd_hi = bd >> 64;
    let mid = ad.wrapping_add(bc).wrapping_add(bd_hi);
    let high = ac.wrapping_shl(32);
    let low = mid >> 32;
    high.wrapping_add(low)
}

/// `get_sqrt_price_positive_tick` (upstream constants verbatim).
fn sqrt_price_positive_tick(tick: i32) -> u128 {
    let mut ratio: u128 = if tick & 1 != 0 {
        79_232_123_823_359_799_118_286_999_567
    } else {
        79_228_162_514_264_337_593_543_950_336
    };
    if tick & 0x2 != 0 {
        ratio = mul_shift_96(ratio, 79_236_085_330_515_764_027_303_304_731);
    }
    if tick < 0x4 {
        return ratio >> 32;
    }
    if tick & 0x4 != 0 {
        ratio = mul_shift_96(ratio, 79_244_008_939_048_815_603_706_035_061);
    }
    if tick < 0x8 {
        return ratio >> 32;
    }
    if tick & 0x8 != 0 {
        ratio = mul_shift_96(ratio, 79_259_858_533_276_714_757_314_932_305);
    }
    if tick < 0x10 {
        return ratio >> 32;
    }
    if tick & 0x10 != 0 {
        ratio = mul_shift_96(ratio, 79_291_567_232_598_584_799_939_703_904);
    }
    if tick < 0x20 {
        return ratio >> 32;
    }
    if tick & 0x20 != 0 {
        ratio = mul_shift_96(ratio, 79_355_022_692_464_371_645_785_046_466);
    }
    if tick < 0x40 {
        return ratio >> 32;
    }
    if tick & 0x40 != 0 {
        ratio = mul_shift_96(ratio, 79_482_085_999_252_804_386_437_311_141);
    }
    if tick < 0x80 {
        return ratio >> 32;
    }
    if tick & 0x80 != 0 {
        ratio = mul_shift_96(ratio, 79_736_823_300_114_093_921_829_183_326);
    }
    if tick < 0x100 {
        return ratio >> 32;
    }
    if tick & 0x100 != 0 {
        ratio = mul_shift_96(ratio, 80_248_749_790_819_932_309_965_073_892);
    }
    if tick < 0x200 {
        return ratio >> 32;
    }
    if tick & 0x200 != 0 {
        ratio = mul_shift_96(ratio, 81_282_483_887_344_747_381_513_967_011);
    }
    if tick < 0x400 {
        return ratio >> 32;
    }
    if tick & 0x400 != 0 {
        ratio = mul_shift_96(ratio, 83_390_072_131_320_151_908_154_831_281);
    }
    if tick < 0x800 {
        return ratio >> 32;
    }
    if tick & 0x800 != 0 {
        ratio = mul_shift_96(ratio, 87_770_609_709_833_776_024_991_924_138);
    }
    if tick < 0x1000 {
        return ratio >> 32;
    }
    if tick & 0x1000 != 0 {
        ratio = mul_shift_96(ratio, 97_234_110_755_111_693_312_479_820_773);
    }
    if tick < 0x2000 {
        return ratio >> 32;
    }
    if tick & 0x2000 != 0 {
        ratio = mul_shift_96(ratio, 119_332_217_159_966_728_226_237_229_890);
    }
    if tick < 0x4000 {
        return ratio >> 32;
    }
    if tick & 0x4000 != 0 {
        ratio = mul_shift_96(ratio, 179_736_315_981_702_064_433_883_588_727);
    }
    if tick < 0x8000 {
        return ratio >> 32;
    }
    if tick & 0x8000 != 0 {
        ratio = mul_shift_96(ratio, 407_748_233_172_238_350_107_850_275_304);
    }
    if tick < 0x10000 {
        return ratio >> 32;
    }
    if tick & 0x10000 != 0 {
        ratio = mul_shift_96(ratio, 2_098_478_828_474_011_932_436_660_412_517);
    }
    if tick < 0x20000 {
        return ratio >> 32;
    }
    if tick & 0x20000 != 0 {
        ratio = mul_shift_96(ratio, 55_581_415_166_113_811_149_459_800_483_533);
    }
    if tick < 0x40000 {
        return ratio >> 32;
    }
    if tick & 0x40000 != 0 {
        ratio = mul_shift_96(ratio, 38_992_368_544_603_139_932_233_054_999_993_551);
    }
    ratio >> 32
}

/// `get_sqrt_price_negative_tick` (upstream constants verbatim).
fn sqrt_price_negative_tick(tick: i32) -> u128 {
    let abs_tick = tick.unsigned_abs();
    let mut ratio: u128 = if abs_tick & 1 != 0 {
        18_445_821_805_675_392_311
    } else {
        18_446_744_073_709_551_616
    };
    if abs_tick & 0x2 != 0 {
        ratio = (ratio.wrapping_mul(18_444_899_583_751_176_498)) >> 64;
    }
    if abs_tick < 0x4 {
        return ratio;
    }
    if abs_tick & 0x4 != 0 {
        ratio = (ratio.wrapping_mul(18_443_055_278_223_354_162)) >> 64;
    }
    if abs_tick < 0x8 {
        return ratio;
    }
    if abs_tick & 0x8 != 0 {
        ratio = (ratio.wrapping_mul(18_439_367_220_385_604_838)) >> 64;
    }
    if abs_tick < 0x10 {
        return ratio;
    }
    if abs_tick & 0x10 != 0 {
        ratio = (ratio.wrapping_mul(18_431_993_317_065_449_817)) >> 64;
    }
    if abs_tick < 0x20 {
        return ratio;
    }
    if abs_tick & 0x20 != 0 {
        ratio = (ratio.wrapping_mul(18_417_254_355_718_160_513)) >> 64;
    }
    if abs_tick < 0x40 {
        return ratio;
    }
    if abs_tick & 0x40 != 0 {
        ratio = (ratio.wrapping_mul(18_387_811_781_193_591_352)) >> 64;
    }
    if abs_tick < 0x80 {
        return ratio;
    }
    if abs_tick & 0x80 != 0 {
        ratio = (ratio.wrapping_mul(18_329_067_761_203_520_168)) >> 64;
    }
    if abs_tick < 0x100 {
        return ratio;
    }
    if abs_tick & 0x100 != 0 {
        ratio = (ratio.wrapping_mul(18_212_142_134_806_087_854)) >> 64;
    }
    if abs_tick < 0x200 {
        return ratio;
    }
    if abs_tick & 0x200 != 0 {
        ratio = (ratio.wrapping_mul(17_980_523_815_641_551_639)) >> 64;
    }
    if abs_tick < 0x400 {
        return ratio;
    }
    if abs_tick & 0x400 != 0 {
        ratio = (ratio.wrapping_mul(17_526_086_738_831_147_013)) >> 64;
    }
    if abs_tick < 0x800 {
        return ratio;
    }
    if abs_tick & 0x800 != 0 {
        ratio = (ratio.wrapping_mul(16_651_378_430_235_024_244)) >> 64;
    }
    if abs_tick < 0x1000 {
        return ratio;
    }
    if abs_tick & 0x1000 != 0 {
        ratio = (ratio.wrapping_mul(15_030_750_278_693_429_944)) >> 64;
    }
    if abs_tick < 0x2000 {
        return ratio;
    }
    if abs_tick & 0x2000 != 0 {
        ratio = (ratio.wrapping_mul(12_247_334_978_882_834_399)) >> 64;
    }
    if abs_tick < 0x4000 {
        return ratio;
    }
    if abs_tick & 0x4000 != 0 {
        ratio = (ratio.wrapping_mul(8_131_365_268_884_726_200)) >> 64;
    }
    if abs_tick < 0x8000 {
        return ratio;
    }
    if abs_tick & 0x8000 != 0 {
        ratio = (ratio.wrapping_mul(3_584_323_654_723_342_297)) >> 64;
    }
    if abs_tick < 0x10000 {
        return ratio;
    }
    if abs_tick & 0x10000 != 0 {
        ratio = (ratio.wrapping_mul(696_457_651_847_595_233)) >> 64;
    }
    if abs_tick < 0x20000 {
        return ratio;
    }
    if abs_tick & 0x20000 != 0 {
        ratio = (ratio.wrapping_mul(26_294_789_957_452_057)) >> 64;
    }
    if abs_tick < 0x40000 {
        return ratio;
    }
    if abs_tick & 0x40000 != 0 {
        ratio = (ratio.wrapping_mul(37_481_735_321_082)) >> 64;
    }
    ratio
}

/// Upstream `TickArray::is_usable_tick_id`.
pub fn is_usable_tick_id(tick_id: i32, tick_spacing: u16) -> bool {
    (MIN_TICK_ID..=MAX_TICK_ID).contains(&tick_id)
        && tick_spacing > 0
        && tick_id % i32::from(tick_spacing) == 0
}

/// `get_sqrt_price_from_tick_id` (upstream dispatch).
pub fn get_sqrt_price_from_tick_id(tick_id: i32) -> u128 {
    if tick_id >= 0 {
        sqrt_price_positive_tick(tick_id)
    } else {
        sqrt_price_negative_tick(tick_id)
    }
}

/// `tick_id_from_sqrt_price` (upstream log-based inversion, ported exactly).
pub fn tick_id_from_sqrt_price(sqrt_price: u128) -> ArbResult<i32> {
    if !(MIN_SQRT_PRICE..=MAX_SQRT_PRICE).contains(&sqrt_price) {
        return Err(math_err("sqrt price out of tick bounds"));
    }
    let msb: u32 = 128 - sqrt_price.leading_zeros() - 1;
    let log2p_integer_x32 = (msb as i128 - 64) << 32;
    let mut bit: i128 = 0x8000_0000_0000_0000;
    let mut precision = 0u32;
    let mut log2p_fraction_x64: i128 = 0;
    let mut r = if msb >= 64 {
        sqrt_price >> (msb - 63)
    } else {
        sqrt_price << (63 - msb)
    };
    while bit > 0 && precision < BIT_PRECISION {
        r = r.wrapping_mul(r);
        let is_r_more_than_two = (r >> 127) as u32;
        r >>= 63 + is_r_more_than_two;
        log2p_fraction_x64 += bit * (is_r_more_than_two as i128);
        bit >>= 1;
        precision += 1;
    }
    let log2p_fraction_x32 = log2p_fraction_x64 >> 32;
    let log2p_x32 = log2p_integer_x32 + log2p_fraction_x32;
    let logbp_x64 = log2p_x32 * LOG_B_2_X32;
    let tick_low = i32::try_from((logbp_x64 - LOG_B_P_ERR_MARGIN_LOWER_X64) >> 64)
        .map_err(|_| math_err("tick id cast"))?;
    let tick_high = i32::try_from((logbp_x64 + LOG_B_P_ERR_MARGIN_UPPER_X64) >> 64)
        .map_err(|_| math_err("tick id cast"))?;
    Ok(if tick_low == tick_high {
        tick_low
    } else if get_sqrt_price_from_tick_id(tick_high) <= sqrt_price {
        tick_high
    } else {
        tick_low
    })
}

// ---------------------------------------------------------------------------
// Curve math (port of commons/src/math/curve_math.rs)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rounding {
    Up,
    Down,
}

fn down_scale_ceil_u256(value: U256, shift: usize) -> U256 {
    if value.is_zero() {
        return U256::ZERO;
    }
    let quotient = value >> shift;
    if value.trailing_zeros() < shift {
        quotient + U256::ONE
    } else {
        quotient
    }
}

fn get_delta_amount_x_unchecked(
    lower_sqrt_price: u128,
    upper_sqrt_price: u128,
    liquidity: u128,
    round: Rounding,
) -> ArbResult<U320> {
    if lower_sqrt_price == 0 {
        return Err(math_err("lower sqrt price is zero"));
    }
    let numerator_1: U320 = U320::from(liquidity) << 64;
    let numerator_2 = U320::from(
        upper_sqrt_price
            .checked_sub(lower_sqrt_price)
            .ok_or_else(|| math_err("sqrt price subtraction"))?,
    );
    let prod = numerator_1
        .checked_mul(numerator_2)
        .ok_or_else(|| math_err("delta x overflow"))?;
    let denominator = U320::from(lower_sqrt_price)
        .checked_mul(U320::from(upper_sqrt_price))
        .ok_or_else(|| math_err("delta x denominator overflow"))?;
    Ok(match round {
        Rounding::Up => prod.div_ceil(denominator),
        Rounding::Down => prod
            .checked_div(denominator)
            .ok_or_else(|| math_err("delta x division"))?,
    })
}

fn get_delta_amount_x(
    lower_sqrt_price: u128,
    upper_sqrt_price: u128,
    liquidity: u128,
    round: Rounding,
) -> ArbResult<u64> {
    let result =
        get_delta_amount_x_unchecked(lower_sqrt_price, upper_sqrt_price, liquidity, round)?;
    u64::try_from(result).map_err(|_| math_err("delta x exceeds u64"))
}

fn get_delta_amount_y_unchecked(
    lower_sqrt_price: u128,
    upper_sqrt_price: u128,
    liquidity: u128,
    round: Rounding,
) -> ArbResult<U256> {
    let delta = U256::from(
        upper_sqrt_price
            .checked_sub(lower_sqrt_price)
            .ok_or_else(|| math_err("sqrt price subtraction"))?,
    );
    let prod = U256::from(liquidity)
        .checked_mul(delta)
        .ok_or_else(|| math_err("delta y overflow"))?;
    Ok(match round {
        Rounding::Up => down_scale_ceil_u256(prod, 64),
        Rounding::Down => prod >> 64,
    })
}

fn get_delta_amount_y(
    lower_sqrt_price: u128,
    upper_sqrt_price: u128,
    liquidity: u128,
    round: Rounding,
) -> ArbResult<u64> {
    let result =
        get_delta_amount_y_unchecked(lower_sqrt_price, upper_sqrt_price, liquidity, round)?;
    u64::try_from(result).map_err(|_| math_err("delta y exceeds u64"))
}

fn get_next_sqrt_price_from_input(
    sqrt_price: u128,
    liquidity: u128,
    amount_in: u64,
    swap_for_y: bool,
) -> ArbResult<u128> {
    if amount_in == 0 {
        return Ok(sqrt_price);
    }
    if swap_for_y {
        // sqrt' = L<<64 * sqrt / ceil-div (L<<64 + amount*sqrt), rounding up.
        let sqrt_u = U320::from(sqrt_price);
        let liquidity_u: U320 = U320::from(liquidity) << 64;
        let product = U320::from(amount_in)
            .checked_mul(sqrt_u)
            .ok_or_else(|| math_err("next sqrt product overflow"))?;
        let denominator = liquidity_u
            .checked_add(product)
            .ok_or_else(|| math_err("next sqrt denominator overflow"))?;
        let numerator = liquidity_u
            .checked_mul(sqrt_u)
            .ok_or_else(|| math_err("next sqrt numerator overflow"))?;
        let result = numerator.div_ceil(denominator);
        u128::try_from(result).map_err(|_| math_err("next sqrt price exceeds u128"))
    } else {
        let quotient = (u128::from(amount_in) << 64)
            .checked_div(liquidity)
            .ok_or_else(|| math_err("next sqrt division"))?;
        Ok(sqrt_price.saturating_add(quotient))
    }
}

// ---------------------------------------------------------------------------
// Fee sharing (port of commons/src/math/fee_sharing_math.rs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct FeeSetting {
    fees_on_input: bool,
    fees_on_token_x: bool,
    has_referral: bool,
    has_partner: bool,
    mm_protocol_fee_bps: u16,
    limit_order_protocol_fee_bps: u16,
    partner_fee_bps: u16,
}

fn calculate_shared_amounts(
    amount: u64,
    numerator: u64,
    denominator: u64,
    rounding: Rounding,
) -> ArbResult<(u64, u64)> {
    if numerator == 0 {
        return Ok((0, amount));
    }
    if amount == 0 {
        return Ok((0, 0));
    }
    let prod = u128::from(amount)
        .checked_mul(u128::from(numerator))
        .ok_or_else(|| math_err("shared amount overflow"))?;
    let den = u128::from(denominator);
    let first = match rounding {
        Rounding::Up => prod.div_ceil(den),
        Rounding::Down => prod
            .checked_div(den)
            .ok_or_else(|| math_err("shared amount division"))?,
    };
    let first = u64::try_from(first).map_err(|_| math_err("shared amount exceeds u64"))?;
    let second = amount
        .checked_sub(first)
        .ok_or_else(|| math_err("shared amount underflow"))?;
    Ok((first, second))
}

/// Returns `(excluded_amount, fee)` charging ceil on the included amount.
fn get_excluded_fee_amount(
    trade_fee_numerator: u64,
    included_fee_amount: u64,
) -> ArbResult<(u64, u64)> {
    let prod = u128::from(included_fee_amount)
        .checked_mul(u128::from(trade_fee_numerator))
        .ok_or_else(|| math_err("excluded fee overflow"))?;
    let trading_fee = prod.div_ceil(u128::from(FEE_DENOMINATOR));
    let trading_fee = u64::try_from(trading_fee).map_err(|_| math_err("fee exceeds u64"))?;
    let excluded = included_fee_amount
        .checked_sub(trading_fee)
        .ok_or_else(|| math_err("excluded fee underflow"))?;
    Ok((excluded, trading_fee))
}

/// Returns `(included_amount, fee)` grossing up an excluded amount.
fn get_included_fee_amount(
    trade_fee_numerator: u64,
    excluded_fee_amount: u64,
) -> ArbResult<(u64, u64)> {
    let den = u128::from(FEE_DENOMINATOR)
        .checked_sub(u128::from(trade_fee_numerator))
        .ok_or_else(|| math_err("included fee denominator underflow"))?;
    if den == 0 {
        return Err(math_err("included fee denominator is zero"));
    }
    let included = (u128::from(excluded_fee_amount) * u128::from(FEE_DENOMINATOR)).div_ceil(den);
    let included = u64::try_from(included).map_err(|_| math_err("included amount exceeds u64"))?;
    let fee = included
        .checked_sub(excluded_fee_amount)
        .ok_or_else(|| math_err("included fee underflow"))?;
    Ok((included, fee))
}

#[derive(Debug, Default, Clone, Copy)]
struct FilledAmountResult {
    amount_in: u64,
    amount_left: u64,
    out_amount: u64,
    mm_amount_in: u64,
    mm_amount_out: u64,
    processed_order_amount_out: u64,
    open_order_amount_out: u64,
    next_sqrt_price: u128,
}

impl FilledAmountResult {
    fn has_limit_order_out(&self) -> bool {
        self.processed_order_amount_out > 0 || self.open_order_amount_out > 0
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct SplitFees {
    mm_fee: u64,
    limit_order_fee: u64,
    protocol_fee_on_limit_order_fee: u64,
    protocol_fee_on_mm_fee: u64,
}

fn split_fees(
    trading_fee: u64,
    fee_setting: &FeeSetting,
    filled: &FilledAmountResult,
) -> ArbResult<SplitFees> {
    let (mm_share, total_share) = if fee_setting.fees_on_input {
        (filled.mm_amount_in, filled.amount_in)
    } else {
        (filled.mm_amount_out, filled.out_amount)
    };
    if total_share == 0 {
        return Ok(SplitFees {
            mm_fee: 0,
            limit_order_fee: 0,
            protocol_fee_on_limit_order_fee: 0,
            protocol_fee_on_mm_fee: trading_fee,
        });
    }
    let (total_mm_fee, total_limit_order_fee) =
        calculate_shared_amounts(trading_fee, mm_share, total_share, Rounding::Up)?;
    let (protocol_fee_on_mm_fee, mm_fee) = calculate_shared_amounts(
        total_mm_fee,
        u64::from(fee_setting.mm_protocol_fee_bps),
        MAX_BASIS_POINT as u64,
        Rounding::Down,
    )?;
    let (protocol_fee_on_limit_order_fee, limit_order_fee) = if !filled.has_limit_order_out() {
        (total_limit_order_fee, 0)
    } else {
        calculate_shared_amounts(
            total_limit_order_fee,
            u64::from(fee_setting.limit_order_protocol_fee_bps),
            MAX_BASIS_POINT as u64,
            Rounding::Down,
        )?
    };
    Ok(SplitFees {
        mm_fee,
        limit_order_fee,
        protocol_fee_on_limit_order_fee,
        protocol_fee_on_mm_fee,
    })
}

// ---------------------------------------------------------------------------
// Base fee schedulers (port of commons/src/base_fee.rs + math/base_fee_math.rs)
// ---------------------------------------------------------------------------

fn z64_from_cfg(cfg: &[u8; 32], offset: usize) -> ArbResult<u64> {
    let slice = cfg
        .get(offset..offset + 8)
        .ok_or_else(|| malformed("base_fee_cfg", "truncated u64 slice".into()))?;
    let bytes: [u8; 8] = slice
        .try_into()
        .map_err(|_| malformed("base_fee_cfg", "invalid u64 slice".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

/// Exponential decay `cliff * (1 - reduction/10000)^period` in Q64.64,
/// ported from upstream `get_fee_in_period` (including its `pow`).
fn get_fee_in_period(
    cliff_fee_numerator: u64,
    reduction_factor: u64,
    passed_period: u16,
) -> ArbResult<u64> {
    if reduction_factor == 0 {
        return Ok(cliff_fee_numerator);
    }
    const SCALE_OFFSET: u32 = 64;
    const Q64: u128 = 1u128 << 64;
    let bps = (u128::from(reduction_factor) << SCALE_OFFSET)
        .checked_div(MAX_BASIS_POINT)
        .ok_or_else(|| math_err("fee period bps division"))?;
    let base = Q64
        .checked_sub(bps)
        .ok_or_else(|| math_err("fee period base underflow"))?;
    let result =
        pow_q64(base, i32::from(passed_period)).ok_or_else(|| math_err("fee period pow"))?;
    let fee = result
        .checked_mul(u128::from(cliff_fee_numerator))
        .ok_or_else(|| math_err("fee period overflow"))?
        >> SCALE_OFFSET;
    u64::try_from(fee).map_err(|_| math_err("fee period exceeds u64"))
}

/// Upstream `pow` (Q64.64 exponentiation by squaring with inversion trick).
fn pow_q64(base: u128, exp: i32) -> Option<u128> {
    const MAX_EXPONENTIAL: u32 = 0x80000;
    const SCALE_OFFSET: u32 = 64;
    const Q64: u128 = 1u128 << 64;
    if exp == i32::MIN {
        return None;
    }
    let mut invert = exp.is_negative();
    if exp == 0 {
        return Some(Q64);
    }
    let exp: u32 = if invert {
        exp.unsigned_abs()
    } else {
        exp as u32
    };
    if exp >= MAX_EXPONENTIAL {
        return None;
    }
    let mut squared_base = base;
    let mut result = Q64;
    if squared_base >= result {
        squared_base = u128::MAX.checked_div(squared_base)?;
        invert = !invert;
    }
    let mut e = exp;
    while e > 0 {
        if e & 1 > 0 {
            result = result.checked_mul(squared_base)? >> SCALE_OFFSET;
        }
        e >>= 1;
        if e == 0 {
            break;
        }
        squared_base = squared_base.checked_mul(squared_base)? >> SCALE_OFFSET;
    }
    if result == 0 {
        return None;
    }
    if invert {
        result = u128::MAX.checked_div(result)?;
    }
    Some(result)
}

#[derive(Clone, Copy)]
struct TimeSchedulerParams {
    cliff: u64,
    period_frequency: u64,
    reduction_factor: u64,
    number_of_period: u16,
}

fn scheduler_passed_period(
    current_point: u64,
    activation_point: u64,
    frequency: u64,
    max_period: u16,
) -> ArbResult<u16> {
    if current_point < activation_point {
        return Ok(max_period);
    }
    if frequency == 0 {
        return Err(math_err("scheduler period frequency is zero"));
    }
    let period = current_point
        .checked_sub(activation_point)
        .ok_or_else(|| math_err("scheduler period underflow"))?
        .checked_div(frequency)
        .ok_or_else(|| math_err("scheduler period division"))?;
    Ok(if period > u64::from(max_period) {
        max_period
    } else {
        u16::try_from(period).map_err(|_| math_err("scheduler period cast"))?
    })
}

fn base_fee_numerator(
    pool: &PoolState,
    current_point: u64,
    current_sqrt_price: u128,
) -> ArbResult<u64> {
    let cfg = &pool.base_fee_config;
    let cliff = z64_from_cfg(cfg, 1)?;
    match cfg[0] {
        0 => Ok(cliff), // Fixed
        1 | 2 => {
            let params = TimeSchedulerParams {
                cliff,
                period_frequency: z64_from_cfg(cfg, 9)?,
                reduction_factor: z64_from_cfg(cfg, 17)?,
                number_of_period: u16::from_le_bytes(
                    cfg.get(25..27)
                        .ok_or_else(|| malformed("base_fee_cfg", "truncated u16 slice".into()))?
                        .try_into()
                        .map_err(|_| malformed("base_fee_cfg", "invalid u16 slice".into()))?,
                ),
            };
            let period = scheduler_passed_period(
                current_point,
                pool.activation_point,
                params.period_frequency,
                params.number_of_period,
            )?;
            if cfg[0] == 1 {
                params
                    .cliff
                    .checked_sub(
                        params
                            .reduction_factor
                            .checked_mul(u64::from(period))
                            .ok_or_else(|| math_err("time scheduler overflow"))?,
                    )
                    .ok_or_else(|| math_err("time scheduler fee underflow"))
            } else {
                get_fee_in_period(params.cliff, params.reduction_factor, period)
            }
        }
        3 | 4 => {
            let reduction_factor = z64_from_cfg(cfg, 9)?;
            let sqrt_step_bps = u32::from_le_bytes(
                cfg.get(17..21)
                    .ok_or_else(|| malformed("base_fee_cfg", "truncated u32 slice".into()))?
                    .try_into()
                    .map_err(|_| malformed("base_fee_cfg", "invalid u32 slice".into()))?,
            );
            let expiration = u32::from_le_bytes(
                cfg.get(21..25)
                    .ok_or_else(|| malformed("base_fee_cfg", "truncated u32 slice".into()))?
                    .try_into()
                    .map_err(|_| malformed("base_fee_cfg", "invalid u32 slice".into()))?,
            );
            let number_of_period = u16::from_le_bytes(
                cfg.get(25..27)
                    .ok_or_else(|| malformed("base_fee_cfg", "truncated u16 slice".into()))?
                    .try_into()
                    .map_err(|_| malformed("base_fee_cfg", "invalid u16 slice".into()))?,
            );
            let expiration_point = pool
                .activation_point
                .checked_add(u64::from(expiration))
                .ok_or_else(|| math_err("market cap scheduler overflow"))?;
            let period = if current_point > expiration_point
                || current_point < pool.activation_point
            {
                number_of_period
            } else if current_sqrt_price <= pool.init_sqrt_price {
                0
            } else {
                if sqrt_step_bps == 0 {
                    return Err(math_err("market cap scheduler step is zero"));
                }
                let passed = (U256::from(current_sqrt_price) - U256::from(pool.init_sqrt_price))
                    * U256::from(MAX_BASIS_POINT)
                    / U256::from(pool.init_sqrt_price)
                    / U256::from(sqrt_step_bps);
                if passed > U256::from(number_of_period) {
                    number_of_period
                } else {
                    u16::try_from(passed).map_err(|_| math_err("market cap period cast"))?
                }
            };
            if cfg[0] == 3 {
                cliff
                    .checked_sub(
                        reduction_factor
                            .checked_mul(u64::from(period))
                            .ok_or_else(|| math_err("market cap scheduler overflow"))?,
                    )
                    .ok_or_else(|| math_err("market cap scheduler fee underflow"))
            } else {
                get_fee_in_period(cliff, reduction_factor, period)
            }
        }
        other => Err(malformed(
            "base_fee_mode",
            format!("unknown base fee mode {other}"),
        )),
    }
}

// --- Dynamic fee (port of extensions.rs VariableFee/DynamicFeeConfig) ---

fn dynamic_fee_enabled(pool: &PoolState) -> bool {
    pool.dyn_initialized != 0
}

#[derive(Clone, Copy)]
struct VariableFeeState {
    sqrt_price_reference: u128,
    last_significant_swap_timestamp: u64,
    last_reference_timestamp: u64,
    volatility_accumulator: u32,
    volatility_reference: u32,
}

impl VariableFeeState {
    fn from_pool(pool: &PoolState) -> Self {
        Self {
            sqrt_price_reference: pool.var_sqrt_price_reference,
            last_significant_swap_timestamp: pool.var_last_significant_swap_timestamp,
            last_reference_timestamp: pool.var_last_reference_timestamp,
            volatility_accumulator: pool.var_volatility_accumulator,
            volatility_reference: pool.var_volatility_reference,
        }
    }
}

fn delta_tick_approx(sqrt_a: u128, sqrt_b: u128) -> u128 {
    let (upper, lower) = if sqrt_a > sqrt_b {
        (sqrt_a, sqrt_b)
    } else {
        (sqrt_b, sqrt_a)
    };
    if lower == 0 {
        return 0;
    }
    upper
        .saturating_mul(DOUBLE_MAX_BASIS_POINT)
        .saturating_div(lower)
        .saturating_sub(DOUBLE_MAX_BASIS_POINT)
}

/// Upstream `update_dynamic_fee_pre_swap` on a cloned variable-fee state.
fn update_dynamic_fee_pre_swap(
    pool: &PoolState,
    vf: &mut VariableFeeState,
    current_timestamp: u64,
) -> ArbResult<()> {
    if !dynamic_fee_enabled(pool) {
        return Ok(());
    }
    let reference_age = current_timestamp.saturating_sub(vf.last_reference_timestamp);
    if reference_age > MAX_REFERENCE_AGE {
        vf.sqrt_price_reference = pool.sqrt_price;
        vf.volatility_reference = 0;
        vf.last_reference_timestamp = current_timestamp;
    } else {
        let max_ts = vf
            .last_reference_timestamp
            .max(vf.last_significant_swap_timestamp);
        let elapsed = current_timestamp.saturating_sub(max_ts);
        // TradingRegime: High if elapsed < filter, Medium if < decay, else Low.
        if elapsed >= u64::from(pool.dyn_filter_period) {
            vf.sqrt_price_reference = pool.sqrt_price;
            vf.last_reference_timestamp = current_timestamp;
            if elapsed < u64::from(pool.dyn_decay_period) {
                let vr = u64::from(vf.volatility_accumulator)
                    .checked_mul(u64::from(pool.dyn_reduction_factor))
                    .ok_or_else(|| math_err("volatility reference overflow"))?
                    .checked_div(MAX_BASIS_POINT as u64)
                    .ok_or_else(|| math_err("volatility reference division"))?;
                vf.volatility_reference =
                    u32::try_from(vr).map_err(|_| math_err("volatility reference cast"))?;
            } else {
                vf.volatility_reference = 0;
            }
        }
    }
    let delta = delta_tick_approx(pool.sqrt_price, vf.sqrt_price_reference);
    let acc = delta
        .saturating_mul(MAX_BASIS_POINT)
        .saturating_add(u128::from(vf.volatility_reference));
    vf.volatility_accumulator = if acc > u128::from(pool.dyn_max_volatility_accumulator) {
        pool.dyn_max_volatility_accumulator
    } else {
        acc as u32
    };
    Ok(())
}

fn total_trading_fee_numerator(
    pool: &PoolState,
    vf: &VariableFeeState,
    current_point: u64,
) -> ArbResult<u64> {
    let base = base_fee_numerator(pool, current_point, pool.sqrt_price)?;
    let dynamic = if dynamic_fee_enabled(pool) {
        let square = u128::from(vf.volatility_accumulator)
            .saturating_mul(u128::from(vf.volatility_accumulator));
        let v_fee = u128::from(pool.dyn_variable_fee_control).saturating_mul(square);
        let scaled = v_fee
            .saturating_add(99_999_999_999)
            .saturating_div(100_000_000_000);
        u64::try_from(scaled).map_err(|_| math_err("dynamic fee exceeds u64"))?
    } else {
        0
    };
    Ok(base.saturating_add(dynamic).min(MAX_FEE_NUMERATOR))
}

fn fee_setting_for(
    pool: &PoolState,
    swap_for_y: bool,
    has_referral: bool,
) -> ArbResult<FeeSetting> {
    let (fees_on_input, fees_on_token_x) = match (pool.collect_fee_mode, swap_for_y) {
        (COLLECT_FEE_MODE_OUTPUT_TOKEN, true) => (false, false),
        (COLLECT_FEE_MODE_OUTPUT_TOKEN, false) => (false, true),
        (COLLECT_FEE_MODE_ONLY_Y, true) => (false, false),
        (COLLECT_FEE_MODE_ONLY_Y, false) => (true, false),
        (other, _) => {
            return Err(malformed(
                "collect_fee_mode",
                format!("unknown collect fee mode {other}"),
            ))
        }
    };
    Ok(FeeSetting {
        fees_on_input,
        fees_on_token_x,
        has_referral,
        has_partner: pool.has_partner(),
        mm_protocol_fee_bps: if pool.is_launch_pool() {
            MM_LAUNCH_POOL_PROTOCOL_FEE_BPS
        } else {
            MM_PROTOCOL_FEE_BPS
        },
        limit_order_protocol_fee_bps: LIMIT_ORDER_PROTOCOL_FEE_BPS,
        partner_fee_bps: pool.partner_fee_bps,
    })
}

// ---------------------------------------------------------------------------
// Tick-array bitmap traversal (port of extensions.rs bitmap logic)
// ---------------------------------------------------------------------------

fn bitmap_range() -> (i32, i32) {
    (-BITMAP_SIZE, BITMAP_SIZE - 1)
}

fn get_tick_index_from_tick_id(tick_id: i32, tick_spacing: u16) -> ArbResult<i32> {
    if tick_spacing == 0 {
        return Err(malformed("tick_spacing", "zero spacing".into()));
    }
    let spacing = i32::from(tick_spacing);
    // Upstream: `(tick_id.div_euclid(spacing)).div_rem(&128)` where
    // num-integer `div_rem` is truncated division; negative tick ids with
    // a non-zero remainder step one array further down.
    let q = tick_id.div_euclid(spacing);
    let index = q / MAX_TICKS_PER_ARRAY;
    let rem_trunc = q % MAX_TICKS_PER_ARRAY;
    if tick_id < 0 && rem_trunc != 0 {
        index
            .checked_sub(1)
            .ok_or_else(|| math_err("tick index underflow"))
    } else {
        Ok(index)
    }
}

fn internal_next_index(
    pool: &PoolState,
    swap_for_y: bool,
    from_tick_index: i32,
) -> ArbResult<(i32, bool)> {
    let bitmap = U1024::from_limbs(pool.tick_array_bitmap);
    let array_offset = (from_tick_index + BITMAP_SIZE) as usize;
    let (min_id, max_id) = bitmap_range();
    if swap_for_y {
        let bitmap_range_usize = (max_id - min_id) as usize;
        let shifted = bitmap << (bitmap_range_usize - array_offset);
        if shifted.is_zero() {
            Ok((min_id - 1, false))
        } else {
            let next_bit = shifted.leading_zeros();
            Ok((
                from_tick_index
                    .checked_sub(i32::try_from(next_bit).map_err(|_| math_err("bitmap bit cast"))?)
                    .ok_or_else(|| math_err("bitmap index underflow"))?,
                true,
            ))
        }
    } else {
        let shifted = bitmap >> array_offset;
        if shifted.is_zero() {
            Ok((max_id + 1, false))
        } else {
            let next_bit = shifted.trailing_zeros();
            Ok((
                from_tick_index
                    .checked_add(i32::try_from(next_bit).map_err(|_| math_err("bitmap bit cast"))?)
                    .ok_or_else(|| math_err("bitmap index overflow"))?,
                true,
            ))
        }
    }
}

fn extension_bitmap_offset(index: i32) -> ArbResult<usize> {
    let (min_index, max_index) = (
        -BITMAP_SIZE * (EXTENSION_BITMAP_SIZE as i32 + 1),
        BITMAP_SIZE * (EXTENSION_BITMAP_SIZE as i32 + 1) - 1,
    );
    if !(min_index..=max_index).contains(&index) || (-BITMAP_SIZE..BITMAP_SIZE).contains(&index) {
        return Err(malformed(
            "bitmap_extension_offset",
            format!("index {index} out of extension range"),
        ));
    }
    let offset = if index > 0 {
        index / BITMAP_SIZE - 1
    } else {
        -(index + 1) / BITMAP_SIZE - 1
    };
    Ok(offset as usize)
}

fn extension_bit(ext: &BitmapExtensionState, tick_array_index: i32) -> ArbResult<bool> {
    let offset = extension_bitmap_offset(tick_array_index)?;
    let bitmap_u512 = U512::from_limbs(if tick_array_index < 0 {
        ext.negative_bitmap[offset]
    } else {
        ext.positive_bitmap[offset]
    });
    let bit_pos = if tick_array_index > 0 {
        (tick_array_index % BITMAP_SIZE) as usize
    } else {
        ((-(tick_array_index + 1)) % BITMAP_SIZE) as usize
    };
    Ok(bitmap_u512.bit(bit_pos))
}

fn extension_to_index(offset: usize, tick_array_offset: usize, positive: bool) -> i32 {
    let offset = offset as i32;
    let tick_array_offset = tick_array_offset as i32;
    if positive {
        (offset + 1) * BITMAP_SIZE + tick_array_offset
    } else {
        -((offset + 1) * BITMAP_SIZE + tick_array_offset) - 1
    }
}

/// Port of `TickArrayBitmapExtension::iter_bitmap`.
/// Index-based loops mirror upstream offset/chunk arithmetic directly.
#[allow(clippy::needless_range_loop)]
fn extension_iter_bitmap(
    ext: &BitmapExtensionState,
    start_index: i32,
    end_index: i32,
) -> ArbResult<Option<i32>> {
    if start_index == end_index {
        return Ok(if extension_bit(ext, start_index)? {
            Some(start_index)
        } else {
            None
        });
    }
    let offset = extension_bitmap_offset(start_index)?;
    let tick_array_offset = if start_index > 0 {
        (start_index % BITMAP_SIZE) as usize
    } else {
        ((-(start_index + 1)) % BITMAP_SIZE) as usize
    };
    if start_index < 0 {
        if start_index < end_index {
            for i in (0..=offset).rev() {
                let mut bitmap = U512::from_limbs(ext.negative_bitmap[i]);
                if i == offset {
                    bitmap <<= BITMAP_SIZE as usize - tick_array_offset - 1;
                    if bitmap.is_zero() {
                        continue;
                    }
                    let off = tick_array_offset - bitmap.leading_zeros();
                    return Ok(Some(extension_to_index(i, off, false)));
                }
                if bitmap.is_zero() {
                    continue;
                }
                let off = BITMAP_SIZE as usize - bitmap.leading_zeros() - 1;
                return Ok(Some(extension_to_index(i, off, false)));
            }
        } else {
            for i in offset..EXTENSION_BITMAP_SIZE {
                let mut bitmap = U512::from_limbs(ext.negative_bitmap[i]);
                if i == offset {
                    bitmap >>= tick_array_offset;
                    if bitmap.is_zero() {
                        continue;
                    }
                    let off = tick_array_offset + bitmap.trailing_zeros();
                    return Ok(Some(extension_to_index(i, off, false)));
                }
                if bitmap.is_zero() {
                    continue;
                }
                let off = bitmap.trailing_zeros();
                return Ok(Some(extension_to_index(i, off, false)));
            }
        }
    } else if start_index < end_index {
        for i in offset..EXTENSION_BITMAP_SIZE {
            let mut bitmap = U512::from_limbs(ext.positive_bitmap[i]);
            if i == offset {
                bitmap >>= tick_array_offset;
                if bitmap.is_zero() {
                    continue;
                }
                let off = tick_array_offset + bitmap.trailing_zeros();
                return Ok(Some(extension_to_index(i, off, true)));
            }
            if bitmap.is_zero() {
                continue;
            }
            let off = bitmap.trailing_zeros();
            return Ok(Some(extension_to_index(i, off, true)));
        }
    } else {
        for i in (0..=offset).rev() {
            let mut bitmap = U512::from_limbs(ext.positive_bitmap[i]);
            if i == offset {
                bitmap <<= BITMAP_SIZE as usize - tick_array_offset - 1;
                if bitmap.is_zero() {
                    continue;
                }
                let off = tick_array_offset - bitmap.leading_zeros();
                return Ok(Some(extension_to_index(i, off, true)));
            }
            if bitmap.is_zero() {
                continue;
            }
            let off = BITMAP_SIZE as usize - bitmap.leading_zeros() - 1;
            return Ok(Some(extension_to_index(i, off, true)));
        }
    }
    Ok(None)
}

fn extension_next_index(
    ext: &BitmapExtensionState,
    swap_for_y: bool,
    start_index: i32,
) -> ArbResult<(i32, bool)> {
    let (min_id, max_id) = (
        -BITMAP_SIZE * (EXTENSION_BITMAP_SIZE as i32 + 1),
        BITMAP_SIZE * (EXTENSION_BITMAP_SIZE as i32 + 1) - 1,
    );
    if start_index > 0 {
        if swap_for_y {
            match extension_iter_bitmap(ext, start_index, BITMAP_SIZE)? {
                Some(v) => Ok((v, true)),
                None => Ok((BITMAP_SIZE - 1, false)),
            }
        } else {
            match extension_iter_bitmap(ext, start_index, max_id)? {
                Some(v) => Ok((v, true)),
                None => Ok((max_id, false)),
            }
        }
    } else if swap_for_y {
        match extension_iter_bitmap(ext, start_index, min_id)? {
            Some(v) => Ok((v, true)),
            None => Ok((min_id, false)),
        }
    } else {
        match extension_iter_bitmap(ext, start_index, -BITMAP_SIZE - 1)? {
            Some(v) => Ok((v, true)),
            None => Ok((-BITMAP_SIZE, false)),
        }
    }
}

/// Port of `Pool::get_non_zero_liquidity_next_index`.
fn next_non_zero_index(
    pool: &PoolState,
    swap_for_y: bool,
    from_tick_index: i32,
    extension: Option<&BitmapExtensionState>,
) -> ArbResult<Option<i32>> {
    let (min_id, max_id) = bitmap_range();
    let overflow = from_tick_index < min_id || from_tick_index > max_id;
    if overflow {
        if pool.is_bitmap_extension_initialized() {
            let ext = extension.ok_or_else(|| {
                ArbError::Protocol("bitmap extension required but not provided".into())
            })?;
            let (idx, found) = extension_next_index(ext, swap_for_y, from_tick_index)?;
            if found {
                return Ok(Some(idx));
            }
            if !(idx < min_id || idx > max_id) {
                return next_from_internal(pool, swap_for_y, idx, extension);
            }
            return Ok(None);
        }
        let towards_internal =
            (swap_for_y && from_tick_index > max_id) || (!swap_for_y && from_tick_index < min_id);
        if towards_internal {
            let start = if swap_for_y { max_id } else { min_id };
            return next_from_internal(pool, swap_for_y, start, extension);
        }
        return Ok(None);
    }
    next_from_internal(pool, swap_for_y, from_tick_index, extension)
}

fn next_from_internal(
    pool: &PoolState,
    swap_for_y: bool,
    from_tick_index: i32,
    extension: Option<&BitmapExtensionState>,
) -> ArbResult<Option<i32>> {
    let (idx, found) = internal_next_index(pool, swap_for_y, from_tick_index)?;
    if found {
        return Ok(Some(idx));
    }
    if pool.is_bitmap_extension_initialized() {
        let ext = extension.ok_or_else(|| {
            ArbError::Protocol("bitmap extension required but not provided".into())
        })?;
        let (idx2, found2) = extension_next_index(ext, swap_for_y, idx)?;
        return Ok(if found2 { Some(idx2) } else { None });
    }
    Ok(None)
}

/// PDAs (program-derived from `commons/src/pda.rs`).
pub fn derive_tick_array(pool: &Pubkey, tick_array_index: i32) -> Pubkey {
    Pubkey::find_program_address(
        &[
            b"tick_array",
            pool.as_ref(),
            &tick_array_index.to_le_bytes(),
        ],
        &DLMM_PRO_PROGRAM_ID,
    )
    .0
}

/// Derive the tick-array bitmap extension PDA for `pool`.
pub fn derive_bitmap_extension(pool: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"bitmap", pool.as_ref()], &DLMM_PRO_PROGRAM_ID).0
}

/// Derive the oracle PDA for `pool`.
pub fn derive_oracle(pool: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"oracle", pool.as_ref()], &DLMM_PRO_PROGRAM_ID).0
}

/// Derive the reserve PDA for token `mint` held by `pool`.
pub fn derive_reserve(mint: &Pubkey, pool: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[b"reserve", mint.as_ref(), pool.as_ref()],
        &DLMM_PRO_PROGRAM_ID,
    )
    .0
}

/// Derive the pool authority PDA for the DLMM Pro program.
pub fn derive_pool_authority() -> Pubkey {
    Pubkey::find_program_address(&[b"pool_auth"], &DLMM_PRO_PROGRAM_ID).0
}

/// Derive the event authority PDA for the DLMM Pro program.
pub fn derive_event_authority() -> Pubkey {
    Pubkey::find_program_address(&[b"__event_authority"], &DLMM_PRO_PROGRAM_ID).0
}

// ---------------------------------------------------------------------------
// Tick step math (port of Tick::{get_swap_result_exact_in, ...} in
// commons/src/state.rs)
// ---------------------------------------------------------------------------

fn down_scale_ceil_u320(value: U320, shift: usize) -> U320 {
    if value.is_zero() {
        return U320::ZERO;
    }
    let quotient = value >> shift;
    if value.trailing_zeros() < shift {
        quotient + U320::ONE
    } else {
        quotient
    }
}

fn u320_to_u256(v: U320) -> ArbResult<U256> {
    let limbs = v.as_limbs();
    if limbs[4] != 0 {
        return Err(math_err("amount exceeds U256"));
    }
    Ok(U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]))
}

fn u256_to_u192(v: U256) -> ArbResult<ruint::aliases::U192> {
    let limbs = v.as_limbs();
    if limbs[3] != 0 {
        return Err(math_err("amount exceeds U192"));
    }
    Ok(ruint::aliases::U192::from_limbs([
        limbs[0], limbs[1], limbs[2],
    ]))
}

fn tick_amount_in_unchecked(
    sqrt_price: u128,
    out_amount: u64,
    swap_for_y: bool,
    rounding: Rounding,
) -> ArbResult<ruint::aliases::U192> {
    let result_u256: U256 = if swap_for_y {
        let sqrt_u = U256::from(sqrt_price);
        let price = sqrt_u
            .checked_mul(sqrt_u)
            .ok_or_else(|| math_err("tick amount-in price overflow"))?;
        let prod: U256 = U256::from(out_amount) << 128;
        match rounding {
            Rounding::Up => prod.div_ceil(price),
            Rounding::Down => prod
                .checked_div(price)
                .ok_or_else(|| math_err("tick amount-in division"))?,
        }
    } else {
        let sqrt_u = U256::from(sqrt_price);
        let price256 = sqrt_u
            .checked_mul(sqrt_u)
            .ok_or_else(|| math_err("tick amount-in price overflow"))?;
        let price = U320::from(price256);
        let prod = price
            .checked_mul(U320::from(out_amount))
            .ok_or_else(|| math_err("tick amount-in overflow"))?;
        let amount = match rounding {
            Rounding::Up => down_scale_ceil_u320(prod, 128),
            Rounding::Down => prod >> 128,
        };
        u320_to_u256(amount)?
    };
    u256_to_u192(result_u256)
}

fn tick_amount_out(amount_in: u64, sqrt_price: u128, swap_for_y: bool) -> ArbResult<u64> {
    let sqrt_u = U256::from(sqrt_price);
    let price256 = sqrt_u
        .checked_mul(sqrt_u)
        .ok_or_else(|| math_err("tick amount-out price overflow"))?;
    if swap_for_y {
        let prod = U320::from(price256)
            .checked_mul(U320::from(amount_in))
            .ok_or_else(|| math_err("tick amount-out overflow"))?;
        let out_amount = prod >> 128;
        u64::try_from(out_amount).map_err(|_| math_err("tick amount-out exceeds u64"))
    } else {
        let prod: U256 = U256::from(amount_in) << 128;
        let out_amount = prod
            .checked_div(price256)
            .ok_or_else(|| math_err("tick amount-out division"))?;
        u64::try_from(out_amount).map_err(|_| math_err("tick amount-out exceeds u64"))
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct StepResult {
    included_fee_amount_in: u64,
    excluded_fee_out_amount: u64,
    mm_fee: u64,
    protocol_fee_on_mm_fee: u64,
    protocol_fee_on_limit_order_fee: u64,
    limit_order_fee: u64,
    next_sqrt_price: u128,
    processed_order_amount_out: u64,
    open_order_amount_out: u64,
}

struct LimitOrderFill {
    amount_in: u64,
    amount_left: u64,
    out_amount: u64,
}

fn filled_limit_order_exact_in(
    tick: &Tick,
    amount_in: u64,
    total_out_amount: u64,
    swap_for_y: bool,
) -> ArbResult<LimitOrderFill> {
    use ruint::aliases::U192;
    let total_amount_in =
        tick_amount_in_unchecked(tick.sqrt_price, total_out_amount, swap_for_y, Rounding::Up)?;
    if U192::from(amount_in) >= total_amount_in {
        let used =
            u64::try_from(total_amount_in).map_err(|_| math_err("limit order amount cast"))?;
        Ok(LimitOrderFill {
            amount_in: used,
            amount_left: amount_in
                .checked_sub(used)
                .ok_or_else(|| math_err("limit order left underflow"))?,
            out_amount: total_out_amount,
        })
    } else {
        Ok(LimitOrderFill {
            amount_in,
            amount_left: 0,
            out_amount: tick_amount_out(amount_in, tick.sqrt_price, swap_for_y)?,
        })
    }
}

struct MmFill {
    amount_in: u64,
    amount_left: u64,
    out_amount: u64,
    next_sqrt_price: u128,
}

fn filled_market_making_exact_in(
    tick: &Tick,
    amount_in: u64,
    swap_for_y: bool,
    current_sqrt_price: u128,
    current_liquidity: u128,
) -> ArbResult<MmFill> {
    let next_sqrt_price = tick.sqrt_price;
    if current_liquidity == 0 || next_sqrt_price == current_sqrt_price {
        return Ok(MmFill {
            amount_in: 0,
            amount_left: amount_in,
            out_amount: 0,
            next_sqrt_price,
        });
    }
    let max_amount_in_unchecked: U320 = if swap_for_y {
        get_delta_amount_x_unchecked(
            next_sqrt_price,
            current_sqrt_price,
            current_liquidity,
            Rounding::Up,
        )?
    } else {
        U320::from(get_delta_amount_y_unchecked(
            current_sqrt_price,
            next_sqrt_price,
            current_liquidity,
            Rounding::Up,
        )?)
    };
    let (actual_next_sqrt_price, actual_amount_in, amount_left) =
        if U320::from(amount_in) >= max_amount_in_unchecked {
            let max_amount_in = u64::try_from(max_amount_in_unchecked)
                .map_err(|_| math_err("mm max amount cast"))?;
            (
                next_sqrt_price,
                max_amount_in,
                amount_in
                    .checked_sub(max_amount_in)
                    .ok_or_else(|| math_err("mm amount left underflow"))?,
            )
        } else {
            let next = get_next_sqrt_price_from_input(
                current_sqrt_price,
                current_liquidity,
                amount_in,
                swap_for_y,
            )?;
            (next, amount_in, 0)
        };
    let out_amount = if swap_for_y {
        get_delta_amount_y(
            actual_next_sqrt_price,
            current_sqrt_price,
            current_liquidity,
            Rounding::Down,
        )?
    } else {
        get_delta_amount_x(
            current_sqrt_price,
            actual_next_sqrt_price,
            current_liquidity,
            Rounding::Down,
        )?
    };
    Ok(MmFill {
        amount_in: actual_amount_in,
        amount_left,
        out_amount,
        next_sqrt_price: actual_next_sqrt_price,
    })
}

fn filled_amount_exact_in(
    tick: &Tick,
    amount_in: u64,
    swap_for_y: bool,
    current_sqrt_price: u128,
    current_liquidity: u128,
) -> ArbResult<FilledAmountResult> {
    let mm = filled_market_making_exact_in(
        tick,
        amount_in,
        swap_for_y,
        current_sqrt_price,
        current_liquidity,
    )?;
    let mut processed_order_amount_in = 0u64;
    let mut processed_order_amount_out = 0u64;
    let mut open_order_amount_in = 0u64;
    let mut open_order_amount_out = 0u64;
    if mm.amount_left > 0 {
        let pending = tick
            .open_order_amount
            .checked_add(tick.processed_order_remaining_amount)
            .ok_or_else(|| math_err("pending limit order overflow"))?;
        if pending != 0 {
            let is_ask = tick.limit_order_ask_side == 1;
            if swap_for_y ^ is_ask {
                let r = filled_limit_order_exact_in(
                    tick,
                    mm.amount_left,
                    tick.processed_order_remaining_amount,
                    swap_for_y,
                )?;
                processed_order_amount_in = r.amount_in;
                processed_order_amount_out = r.out_amount;
                if r.amount_left > 0 {
                    let r2 = filled_limit_order_exact_in(
                        tick,
                        r.amount_left,
                        tick.open_order_amount,
                        swap_for_y,
                    )?;
                    open_order_amount_in = r2.amount_in;
                    open_order_amount_out = r2.out_amount;
                }
            }
        }
    }
    let total_amount_in = mm
        .amount_in
        .checked_add(processed_order_amount_in)
        .and_then(|v| v.checked_add(open_order_amount_in))
        .ok_or_else(|| math_err("filled amount-in overflow"))?;
    let total_amount_out = mm
        .out_amount
        .checked_add(processed_order_amount_out)
        .and_then(|v| v.checked_add(open_order_amount_out))
        .ok_or_else(|| math_err("filled amount-out overflow"))?;
    Ok(FilledAmountResult {
        next_sqrt_price: mm.next_sqrt_price,
        amount_in: total_amount_in,
        amount_left: amount_in
            .checked_sub(total_amount_in)
            .ok_or_else(|| math_err("filled amount-left underflow"))?,
        out_amount: total_amount_out,
        mm_amount_in: mm.amount_in,
        mm_amount_out: mm.out_amount,
        processed_order_amount_out,
        open_order_amount_out,
    })
}

fn tick_swap_result_exact_in(
    tick: &Tick,
    input_amount: u64,
    trading_fee_numerator: u64,
    fee_setting: &FeeSetting,
    swap_for_y: bool,
    current_sqrt_price: u128,
    current_liquidity: u128,
) -> ArbResult<StepResult> {
    let mut actual_trading_fee = 0u64;
    let mut excluded_fee_input_amount = if fee_setting.fees_on_input {
        let (amount, fee) = get_excluded_fee_amount(trading_fee_numerator, input_amount)?;
        actual_trading_fee = fee;
        amount
    } else {
        input_amount
    };
    let filled = filled_amount_exact_in(
        tick,
        excluded_fee_input_amount,
        swap_for_y,
        current_sqrt_price,
        current_liquidity,
    )?;
    let included_fee_amount_in = if filled.amount_left > 0 {
        excluded_fee_input_amount = excluded_fee_input_amount
            .checked_sub(filled.amount_left)
            .ok_or_else(|| math_err("step excluded input underflow"))?;
        if fee_setting.fees_on_input {
            let (included, fee) =
                get_included_fee_amount(trading_fee_numerator, excluded_fee_input_amount)?;
            actual_trading_fee = fee;
            included
        } else {
            excluded_fee_input_amount
        }
    } else {
        input_amount
    };
    let excluded_fee_out_amount = if fee_setting.fees_on_input {
        filled.out_amount
    } else {
        let (amount, fee) = get_excluded_fee_amount(trading_fee_numerator, filled.out_amount)?;
        actual_trading_fee = fee;
        amount
    };
    let split = split_fees(actual_trading_fee, fee_setting, &filled)?;
    Ok(StepResult {
        next_sqrt_price: filled.next_sqrt_price,
        included_fee_amount_in,
        excluded_fee_out_amount,
        mm_fee: split.mm_fee,
        protocol_fee_on_mm_fee: split.protocol_fee_on_mm_fee,
        protocol_fee_on_limit_order_fee: split.protocol_fee_on_limit_order_fee,
        limit_order_fee: split.limit_order_fee,
        processed_order_amount_out: filled.processed_order_amount_out,
        open_order_amount_out: filled.open_order_amount_out,
    })
}

fn apply_tick_swap_result(tick: &mut Tick, swap_for_y: bool, step: &StepResult) -> ArbResult<()> {
    if step.open_order_amount_out > 0 {
        tick.total_processing_order_amount = tick.open_order_amount;
        tick.processed_order_remaining_amount = tick
            .open_order_amount
            .checked_sub(step.open_order_amount_out)
            .ok_or_else(|| math_err("open order remaining underflow"))?;
        tick.open_order_amount = 0;
        tick.order_age = tick
            .order_age
            .checked_add(1)
            .ok_or_else(|| math_err("order age overflow"))?;
    } else if step.processed_order_amount_out > 0 {
        tick.processed_order_remaining_amount = tick
            .processed_order_remaining_amount
            .checked_sub(step.processed_order_amount_out)
            .ok_or_else(|| math_err("processed order remaining underflow"))?;
    }
    let fulfilled = step
        .processed_order_amount_out
        .checked_add(step.open_order_amount_out)
        .ok_or_else(|| math_err("fulfilled order overflow"))?;
    if swap_for_y {
        tick.fulfilled_order_amount_y = tick
            .fulfilled_order_amount_y
            .checked_add(fulfilled)
            .ok_or_else(|| math_err("fulfilled y overflow"))?;
        tick.limit_order_fee_bid_side = tick
            .limit_order_fee_bid_side
            .checked_add(step.limit_order_fee)
            .ok_or_else(|| math_err("limit order fee bid overflow"))?;
    } else {
        tick.fulfilled_order_amount_x = tick
            .fulfilled_order_amount_x
            .checked_add(fulfilled)
            .ok_or_else(|| math_err("fulfilled x overflow"))?;
        tick.limit_order_fee_ask_side = tick
            .limit_order_fee_ask_side
            .checked_add(step.limit_order_fee)
            .ok_or_else(|| math_err("limit order fee ask overflow"))?;
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Copy)]
struct SwapFinalResult {
    user_pay_amount: u64,
    user_receive_amount: u64,
    amount_left: u64,
    mm_fee: u64,
    limit_order_fee: u64,
    protocol_fee_on_mm_fee: u64,
    protocol_fee_on_limit_order_fee: u64,
}

impl SwapFinalResult {
    fn apply_step(&mut self, step: &StepResult) -> ArbResult<()> {
        self.user_pay_amount = self
            .user_pay_amount
            .checked_add(step.included_fee_amount_in)
            .ok_or_else(|| math_err("step pay overflow"))?;
        self.user_receive_amount = self
            .user_receive_amount
            .checked_add(step.excluded_fee_out_amount)
            .ok_or_else(|| math_err("step receive overflow"))?;
        self.amount_left = self
            .amount_left
            .checked_sub(step.included_fee_amount_in)
            .ok_or_else(|| math_err("step amount-left underflow"))?;
        self.mm_fee = self
            .mm_fee
            .checked_add(step.mm_fee)
            .ok_or_else(|| math_err("step mm fee overflow"))?;
        self.limit_order_fee = self
            .limit_order_fee
            .checked_add(step.limit_order_fee)
            .ok_or_else(|| math_err("step limit order fee overflow"))?;
        self.protocol_fee_on_mm_fee = self
            .protocol_fee_on_mm_fee
            .checked_add(step.protocol_fee_on_mm_fee)
            .ok_or_else(|| math_err("step protocol mm fee overflow"))?;
        self.protocol_fee_on_limit_order_fee = self
            .protocol_fee_on_limit_order_fee
            .checked_add(step.protocol_fee_on_limit_order_fee)
            .ok_or_else(|| math_err("step protocol lo fee overflow"))?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ProtocolSharing {
    protocol_fee: u64,
    host_fee: u64,
    partner_fee: u64,
}

impl SwapFinalResult {
    fn protocol_sharing(&self, fee_setting: &FeeSetting) -> ArbResult<ProtocolSharing> {
        let mut protocol_fee = self
            .protocol_fee_on_mm_fee
            .checked_add(self.protocol_fee_on_limit_order_fee)
            .ok_or_else(|| math_err("protocol fee sum overflow"))?;
        let host_fee = if fee_setting.has_referral {
            let total_lo_fee = self
                .limit_order_fee
                .checked_add(self.protocol_fee_on_limit_order_fee)
                .ok_or_else(|| math_err("lo fee sum overflow"))?;
            let (virtual_lo_protocol, _) = calculate_shared_amounts(
                total_lo_fee,
                fee_setting.mm_protocol_fee_bps.into(),
                MAX_BASIS_POINT as u64,
                Rounding::Down,
            )?;
            let capped_lo_protocol = virtual_lo_protocol.min(self.protocol_fee_on_limit_order_fee);
            let total_protocol = capped_lo_protocol
                .checked_add(self.protocol_fee_on_mm_fee)
                .ok_or_else(|| math_err("total protocol overflow"))?;
            let (host, _) = calculate_shared_amounts(
                total_protocol,
                HOST_FEE_BPS,
                MAX_BASIS_POINT as u64,
                Rounding::Down,
            )?;
            protocol_fee = protocol_fee
                .checked_sub(host)
                .ok_or_else(|| math_err("protocol fee after host underflow"))?;
            host
        } else {
            0
        };
        let partner_fee = if fee_setting.has_partner && fee_setting.partner_fee_bps > 0 {
            let (partner, remaining) = calculate_shared_amounts(
                protocol_fee,
                u64::from(fee_setting.partner_fee_bps),
                MAX_BASIS_POINT as u64,
                Rounding::Down,
            )?;
            protocol_fee = remaining;
            partner
        } else {
            0
        };
        Ok(ProtocolSharing {
            protocol_fee,
            host_fee,
            partner_fee,
        })
    }
}

fn is_next_tick_id(tick_id: i32, tick_current_id: i32, swap_for_y: bool) -> bool {
    if swap_for_y {
        tick_current_id >= tick_id
    } else {
        tick_current_id < tick_id
    }
}

#[derive(Debug, Default, Clone)]
#[allow(dead_code)] // next_sqrt_price/next_liquidity mirror the upstream result surface
struct QuotePort {
    consumed_in_amount: u64,
    amount_left: u64,
    out_amount: u64,
    mm_fee: u64,
    limit_order_fee: u64,
    protocol_fee: u64,
    host_fee: u64,
    partner_fee: u64,
    next_sqrt_price: u128,
    next_tick_id: i32,
    next_liquidity: u128,
}

/// Port of upstream `quote_exact_in` traversal (already-structured state).
fn quote_port(
    pool: &PoolState,
    tick_arrays: &[Vec<Tick>],
    transfer_excluded_input: u64,
    fee_setting: &FeeSetting,
    trading_fee_numerator: u64,
    swap_for_y: bool,
) -> ArbResult<QuotePort> {
    let (port, _) = quote_port_with_boundaries(
        pool,
        tick_arrays,
        transfer_excluded_input,
        fee_setting,
        trading_fee_numerator,
        swap_for_y,
        None,
    )?;
    Ok(port)
}

fn quote_port_with_boundaries(
    pool: &PoolState,
    tick_arrays: &[Vec<Tick>],
    transfer_excluded_input: u64,
    fee_setting: &FeeSetting,
    trading_fee_numerator: u64,
    swap_for_y: bool,
    mut boundary_out: Option<&mut [u128]>,
) -> ArbResult<(QuotePort, BoundaryFill)> {
    let cached_tick_current_id = pool.tick_current_id;
    let mut final_result = SwapFinalResult {
        amount_left: transfer_excluded_input,
        ..Default::default()
    };
    let mut current_sqrt_price = pool.sqrt_price;
    let mut current_tick_id = pool.tick_current_id;
    let mut current_liquidity = pool.liquidity;
    let mut current_fee_growth_global = if fee_setting.fees_on_token_x {
        pool.fee_growth_global_x
    } else {
        pool.fee_growth_global_y
    };

    let mut boundary_written = 0usize;
    let mut boundary_truncated = false;
    let mut ticks_mut: Vec<Vec<Tick>> = tick_arrays.to_vec();
    'outer: for ticks in ticks_mut.iter_mut() {
        let order: Vec<usize> = if swap_for_y {
            (0..ticks.len()).rev().collect()
        } else {
            (0..ticks.len()).collect()
        };
        for idx in order {
            let tick = &mut ticks[idx];
            if !is_next_tick_id(tick.tick_id, cached_tick_current_id, swap_for_y) {
                continue;
            }
            if !tick.is_non_zero_liquidity() {
                continue;
            }
            let tick_id = tick.tick_id;
            let tick_sqrt = tick.sqrt_price;
            let step = tick_swap_result_exact_in(
                tick,
                final_result.amount_left,
                trading_fee_numerator,
                fee_setting,
                swap_for_y,
                current_sqrt_price,
                current_liquidity,
            )?;
            final_result.apply_step(&step)?;
            if current_liquidity != 0 {
                let fee_add = (u128::from(step.mm_fee).wrapping_shl(64))
                    .checked_div(current_liquidity)
                    .ok_or_else(|| math_err("fee growth division"))?;
                current_fee_growth_global = current_fee_growth_global.wrapping_add(fee_add);
            }
            apply_tick_swap_result(tick, swap_for_y, &step)?;
            if step.next_sqrt_price != tick_sqrt {
                if step.next_sqrt_price != current_sqrt_price {
                    current_sqrt_price = step.next_sqrt_price;
                    let next_tick_id = tick_id_from_sqrt_price(step.next_sqrt_price)?;
                    if swap_for_y {
                        current_tick_id = next_tick_id.max(tick_id);
                    } else {
                        current_tick_id = next_tick_id.min(
                            tick_id
                                .checked_sub(1)
                                .ok_or_else(|| math_err("tick id underflow"))?,
                        );
                    }
                }
            } else if final_result.amount_left == 0
                && (tick
                    .open_order_amount
                    .checked_add(tick.processed_order_remaining_amount)
                    .ok_or_else(|| math_err("pending lo overflow"))?
                    > 0)
            {
                current_sqrt_price = tick_sqrt;
                current_tick_id = if swap_for_y {
                    tick_id
                } else {
                    tick_id
                        .checked_sub(1)
                        .ok_or_else(|| math_err("tick id underflow"))?
                };
            } else {
                current_sqrt_price = tick_sqrt;
                let (signed_net, next_tick) = if swap_for_y {
                    (
                        tick.liquidity_net
                            .checked_neg()
                            .ok_or_else(|| math_err("liquidity net negation"))?,
                        tick_id
                            .checked_sub(1)
                            .ok_or_else(|| math_err("tick id underflow"))?,
                    )
                } else {
                    (tick.liquidity_net, tick_id)
                };
                current_tick_id = next_tick;
                if signed_net > 0 {
                    current_liquidity = current_liquidity
                        .checked_add(signed_net as u128)
                        .ok_or_else(|| math_err("liquidity add overflow"))?;
                } else if signed_net < 0 {
                    current_liquidity = current_liquidity
                        .checked_sub(signed_net.unsigned_abs())
                        .ok_or_else(|| math_err("liquidity subtract underflow"))?;
                }
                let (fgx, fgy) = if fee_setting.fees_on_token_x {
                    (current_fee_growth_global, pool.fee_growth_global_y)
                } else {
                    (pool.fee_growth_global_x, current_fee_growth_global)
                };
                tick.fee_growth_outside_x = fgx.wrapping_sub(tick.fee_growth_outside_x);
                tick.fee_growth_outside_y = fgy.wrapping_sub(tick.fee_growth_outside_y);
                if let Some(out) = boundary_out.as_deref_mut() {
                    let cumulative = u128::from(final_result.user_pay_amount);
                    let grows = cumulative > 0
                        && (boundary_written == 0 || cumulative > out[boundary_written - 1]);
                    if grows {
                        if boundary_written < out.len() {
                            out[boundary_written] = cumulative;
                            boundary_written += 1;
                        } else {
                            boundary_truncated = true;
                            break 'outer;
                        }
                    }
                }
            }
            if final_result.amount_left == 0 {
                break 'outer;
            }
        }
    }

    let sharing = final_result.protocol_sharing(fee_setting)?;
    Ok((
        QuotePort {
            consumed_in_amount: final_result.user_pay_amount,
            amount_left: final_result.amount_left,
            out_amount: final_result.user_receive_amount,
            mm_fee: final_result.mm_fee,
            limit_order_fee: final_result.limit_order_fee,
            protocol_fee: sharing.protocol_fee,
            host_fee: sharing.host_fee,
            partner_fee: sharing.partner_fee,
            next_sqrt_price: current_sqrt_price,
            next_tick_id: current_tick_id,
            next_liquidity: current_liquidity,
        },
        BoundaryFill {
            written: boundary_written,
            truncated: boundary_truncated,
            unsupported: false,
        },
    ))
}

// ---------------------------------------------------------------------------
// Activation validation (commons/src/activation.rs, swap gate only)
// ---------------------------------------------------------------------------

fn activation_can_swap(info: &[u8; 16], current_point: u64) -> ArbResult<bool> {
    match info[0] {
        0 => Ok(true), // Open
        1 => Ok(true), // BondingCurve: swaps always allowed (liquidity gated)
        2 => {
            // TimeBased: swap_point is Z40 at bytes 1..6.
            let mut padded = [0u8; 8];
            padded[..5].copy_from_slice(&info[1..6]);
            Ok(current_point >= u64::from_le_bytes(padded))
        }
        other => Err(malformed(
            "activation_mode",
            format!("unknown activation mode {other}"),
        )),
    }
}

fn current_point(pool: &PoolState, view: &SnapshotView) -> ArbResult<u64> {
    match pool.activation_type {
        ACTIVATION_TYPE_SLOT => Ok(view.clock.slot.0),
        ACTIVATION_TYPE_TIMESTAMP => u64::try_from(view.clock.unix_timestamp)
            .map_err(|_| ArbError::Protocol("snapshot clock timestamp is negative".into())),
        other => Err(malformed(
            "activation_type",
            format!("unknown activation type {other}"),
        )),
    }
}

fn validate_pool_can_swap(pool: &PoolState, point: u64) -> ArbResult<()> {
    if !pool.swaps_enabled() {
        return Err(ArbError::Risk(RiskRejection::PoolState(
            "DLMM Pro pool swaps are disabled (pool_status)".into(),
        )));
    }
    if let Some(activation) = &pool.activation {
        // Swapper is unknown at quote time (conservative = not whitelisted).
        for info in activation.activations.iter() {
            if !activation_can_swap(info, point)? {
                return Err(ArbError::Risk(RiskRejection::PoolState(
                    "DLMM Pro pool activation blocks swaps at current point".into(),
                )));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Mint loading / Token-2022 transfer fees
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct MintLoad {
    transfer_fee: Option<TransferFee>,
}

fn load_mint(mint: &Pubkey, view: &SnapshotView) -> ArbResult<(MintLoad, Pubkey, u8)> {
    let snap = view.require(mint)?;
    let token_program = snap.owner;
    if token_program != SPL_TOKEN_PROGRAM_ID && token_program != spl_token_2022::ID {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "mint {mint} is owned by unsupported token program {token_program}"
        ))));
    }
    let unpacked = StateWithExtensions::<Mint>::unpack(&snap.data).map_err(|e| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint",
            reason: format!("{mint}: {e}"),
        })
    })?;
    if !unpacked.base.is_initialized {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "mint {mint} is not initialized"
        ))));
    }
    let decimals = unpacked.base.decimals;
    if token_program == SPL_TOKEN_PROGRAM_ID {
        return Ok((MintLoad { transfer_fee: None }, token_program, decimals));
    }
    let extension_types = unpacked.get_extension_types().map_err(|error| {
        ArbError::Decode(DecodeError::Malformed {
            field: "mint_extensions",
            reason: format!("{mint}: {error}"),
        })
    })?;
    for ext in &extension_types {
        match ext {
            ExtensionType::Uninitialized
            | ExtensionType::TransferFeeConfig
            | ExtensionType::MintCloseAuthority
            | ExtensionType::MetadataPointer
            | ExtensionType::TokenMetadata
            | ExtensionType::GroupPointer
            | ExtensionType::TokenGroup
            | ExtensionType::GroupMemberPointer
            | ExtensionType::TokenGroupMember
            | ExtensionType::InterestBearingConfig
            | ExtensionType::ScaledUiAmount
            | ExtensionType::CpiGuard
            | ExtensionType::TransferHook
            | ExtensionType::NonTransferable
            | ExtensionType::Pausable
            | ExtensionType::DefaultAccountState => {}
            ExtensionType::PermanentDelegate => {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "mint {mint} has PermanentDelegate extension; rejected by default"
                ))));
            }
            ExtensionType::ConfidentialTransferMint
            | ExtensionType::ConfidentialTransferFeeConfig => {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "mint {mint} has ConfidentialTransfer extension; rejected by default"
                ))));
            }
            other => {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "mint {mint} has unsupported Token-2022 extension {other:?}"
                ))));
            }
        }
    }
    if extension_types.contains(&ExtensionType::TransferHook) {
        let hook = unpacked.get_extension::<TransferHook>().map_err(|error| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint_transfer_hook",
                reason: format!("{mint}: {error}"),
            })
        })?;
        if Option::<Pubkey>::from(hook.authority).is_some()
            || Option::<Pubkey>::from(hook.program_id).is_some()
        {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} has an active transfer hook; DLMM Pro adapter does not resolve hook remaining accounts"
            ))));
        }
    }
    if extension_types.contains(&ExtensionType::NonTransferable) {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "mint {mint} is non-transferable; cannot be swapped"
        ))));
    }
    if extension_types.contains(&ExtensionType::Pausable) {
        let config = unpacked
            .get_extension::<spl_token_2022::extension::pausable::PausableConfig>()
            .map_err(|error| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "mint_pausable_config",
                    reason: format!("{mint}: {error}"),
                })
            })?;
        if config.paused.0 != 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is paused (Pausable extension); transfers would fail"
            ))));
        }
    }
    if extension_types.contains(&ExtensionType::DefaultAccountState) {
        let default_state = unpacked
            .get_extension::<spl_token_2022::extension::default_account_state::DefaultAccountState>(
            )
            .map_err(|error| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "mint_default_account_state",
                    reason: format!("{mint}: {error}"),
                })
            })?;
        if default_state.state != spl_token_2022::state::AccountState::Initialized as u8 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} creates non-initialized Token-2022 accounts; refusing to quote"
            ))));
        }
    }
    let transfer_fee = if extension_types.contains(&ExtensionType::TransferFeeConfig) {
        let config = unpacked
            .get_extension::<TransferFeeConfig>()
            .map_err(|error| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "mint_transfer_fee",
                    reason: format!("{mint}: {error}"),
                })
            })?;
        Some(*config.get_epoch_fee(view.clock.epoch))
    } else {
        None
    };
    Ok((MintLoad { transfer_fee }, token_program, decimals))
}

fn transfer_fee_excluded(load: &MintLoad, amount: u64) -> ArbResult<(u64, u64)> {
    match load.transfer_fee {
        None => Ok((amount, 0)),
        Some(fee_cfg) => {
            let fee = fee_cfg
                .calculate_fee(amount)
                .ok_or_else(|| math_err("transfer fee calculation"))?;
            let excluded = amount
                .checked_sub(fee)
                .ok_or_else(|| math_err("transfer fee exceeds amount"))?;
            Ok((excluded, fee))
        }
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// Adapter for the Meteora DLMM Pro program. See crate docs for scope.
#[derive(Debug, Clone)]
pub struct DlmmProAdapter {
    program_id: Pubkey,
    max_tick_arrays_per_quote: usize,
    max_slot_skew: u64,
}

struct QuoteContext {
    pool_state: PoolState,
    tick_array_pdas: Vec<Pubkey>,
    tick_arrays: Vec<Vec<Tick>>,
    mint_in: MintLoad,
    mint_out: MintLoad,
    input_mint: Pubkey,
    output_mint: Pubkey,
}

impl DlmmProAdapter {
    /// Default DLMM Pro program ID used by the `mainnet` adapter.
    pub const DEFAULT_PROGRAM_ID: Pubkey = DLMM_PRO_PROGRAM_ID;

    /// Create an adapter bound to `program_id`, capping each quote walk at
    /// `max_tick_arrays_per_quote` tick arrays (values below 1 are raised to
    /// 1) and accepting snapshot views with at most `max_slot_skew` slot spread.
    pub fn new(program_id: Pubkey, max_tick_arrays_per_quote: usize, max_slot_skew: u64) -> Self {
        Self {
            program_id,
            max_tick_arrays_per_quote: max_tick_arrays_per_quote.max(1),
            max_slot_skew,
        }
    }

    /// Default mainnet adapter (16 tick arrays per quote walk).
    pub fn mainnet(max_slot_skew: u64) -> Self {
        Self::new(Self::DEFAULT_PROGRAM_ID, 16, max_slot_skew)
    }

    /// Decode a pool account snapshot after verifying its owner is this
    /// adapter's program ID.
    pub fn decode_pool_snapshot(&self, snap: &AccountSnapshot) -> ArbResult<PoolState> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        decode_pool(&snap.data)
    }

    fn select_tick_array_indexes(
        pool_state: &PoolState,
        extension: Option<&BitmapExtensionState>,
        swap_for_y: bool,
        max_tick_arrays: usize,
    ) -> ArbResult<Vec<i32>> {
        let mut indexes = Vec::new();
        let mut from =
            get_tick_index_from_tick_id(pool_state.tick_current_id, pool_state.tick_spacing)?;
        while indexes.len() < max_tick_arrays {
            let Some(idx) = next_non_zero_index(pool_state, swap_for_y, from, extension)? else {
                break;
            };
            indexes.push(idx);
            from = if swap_for_y {
                idx.checked_sub(1)
                    .ok_or_else(|| math_err("tick array index underflow"))?
            } else {
                idx.checked_add(1)
                    .ok_or_else(|| math_err("tick array index overflow"))?
            };
        }
        Ok(indexes)
    }

    fn load_extension(
        &self,
        pool: &Pubkey,
        pool_state: &PoolState,
        view: &SnapshotView,
    ) -> ArbResult<Option<BitmapExtensionState>> {
        if !pool_state.is_bitmap_extension_initialized() {
            return Ok(None);
        }
        let pda = derive_bitmap_extension(pool);
        let snap = view.require(&pda)?;
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        let ext = decode_bitmap_extension(&snap.data)?;
        if ext.pool != *pool {
            return Err(ArbError::Protocol(format!(
                "bitmap extension pool {} != {pool}",
                ext.pool
            )));
        }
        Ok(Some(ext))
    }

    fn load_quote_context(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<QuoteContext> {
        view.coherent(self.max_slot_skew)?;
        let pool_state = self.decode_pool_snapshot(view.require(pool)?)?;
        let point = current_point(&pool_state, view)?;
        validate_pool_can_swap(&pool_state, point)?;
        if pool_state.tick_spacing == 0 {
            return Err(malformed("tick_spacing", "zero tick spacing".into()));
        }
        let (input_mint, output_mint) = if swap_for_y.0 {
            (pool_state.token_x_mint, pool_state.token_y_mint)
        } else {
            (pool_state.token_y_mint, pool_state.token_x_mint)
        };
        let (mint_in, _, _) = load_mint(&input_mint, view)?;
        let (mint_out, _, _) = load_mint(&output_mint, view)?;
        let extension = self.load_extension(pool, &pool_state, view)?;
        let indexes = Self::select_tick_array_indexes(
            &pool_state,
            extension.as_ref(),
            swap_for_y.0,
            self.max_tick_arrays_per_quote,
        )?;
        if indexes.is_empty() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: no tick arrays with liquidity in swap direction"
            ))));
        }
        let mut tick_array_pdas = Vec::with_capacity(indexes.len());
        let mut tick_arrays = Vec::with_capacity(indexes.len());
        for idx in &indexes {
            let pda = derive_tick_array(pool, *idx);
            let snap = view.require(&pda)?;
            if snap.owner != self.program_id {
                return Err(DecodeError::Owner {
                    expected: self.program_id.to_string(),
                    actual: snap.owner.to_string(),
                }
                .into());
            }
            let decoded = decode_tick_array(&snap.data, pool_state.supports_liquidity_mining())?;
            if decoded.pool != *pool {
                return Err(ArbError::Protocol(format!(
                    "tick array {pda} pool {} != {pool}",
                    decoded.pool
                )));
            }
            if decoded.tick_index != *idx {
                return Err(ArbError::Protocol(format!(
                    "tick array {pda} index {} != expected {idx}",
                    decoded.tick_index
                )));
            }
            tick_array_pdas.push(pda);
            tick_arrays.push(decoded.ticks);
        }
        Ok(QuoteContext {
            pool_state,
            tick_array_pdas,
            tick_arrays,
            mint_in,
            mint_out,
            input_mint,
            output_mint,
        })
    }

    fn quote_required_accounts(&self, pool: &Pubkey, ctx: &QuoteContext) -> Vec<Pubkey> {
        let mut accounts = vec![
            *pool,
            ctx.pool_state.token_x_mint,
            ctx.pool_state.token_y_mint,
        ];
        accounts.extend_from_slice(&ctx.tick_array_pdas);
        if ctx.pool_state.is_bitmap_extension_initialized() {
            accounts.push(derive_bitmap_extension(pool));
        }
        accounts
    }
}

impl DexAdapter for DlmmProAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn verification_status(&self) -> AdapterVerificationStatus {
        VERIFICATION_STATUS
    }

    fn mechanism(&self, pool: &Pubkey, view: &SnapshotView) -> PoolMechanism {
        match view.require(pool) {
            Ok(snap) => match self.decode_pool_snapshot(snap) {
                Ok(state) if state.swaps_enabled() => PoolMechanism::ConcentratedTick,
                _ => PoolMechanism::Unknown,
            },
            Err(_) => PoolMechanism::Unknown,
        }
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        Ok(TokenPair {
            x: state.token_x_mint,
            y: state.token_y_mint,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if state.token_x_mint != *mint && state.token_y_mint != *mint {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is not token_x or token_y"
            )));
        }
        let snap = view.require(mint)?;
        Ok(MintIdentity {
            token_program: snap.owner,
            decimals: spl_mint_decimals(&snap.data)?,
        })
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let state = self.decode_pool_snapshot(bootstrap.require(pool)?)?;
        let mut required = vec![*pool, state.token_x_mint, state.token_y_mint];
        if state.is_bitmap_extension_initialized() {
            required.push(derive_bitmap_extension(pool));
        }
        // Materialize tick-array PDAs from whatever bitmap state the
        // bootstrap view already has (the extension account is a required
        // key above, so a second pass can extend further).
        let extension = if state.is_bitmap_extension_initialized() {
            match bootstrap.get(&derive_bitmap_extension(pool)) {
                Some(snap) => Some(decode_bitmap_extension(&snap.data)?),
                None => None,
            }
        } else {
            None
        };
        for idx in Self::select_tick_array_indexes(
            &state,
            extension.as_ref(),
            swap_for_y.0,
            self.max_tick_arrays_per_quote,
        )? {
            required.push(derive_tick_array(pool, idx));
        }
        required.dedup();
        Ok(DiscoveredKeys {
            required,
            optional: Vec::new(),
        })
    }

    fn quote_exact_in(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        amount_in: u64,
        swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        if amount_in == 0 {
            return Err(ArbError::Protocol("amount_in is zero".into()));
        }
        let ctx = self.load_quote_context(pool, view, swap_for_y)?;
        let pool_state = &ctx.pool_state;
        let fee_setting = fee_setting_for(pool_state, swap_for_y.0, false)?;
        let (excluded_input, transfer_fee_in) = transfer_fee_excluded(&ctx.mint_in, amount_in)?;
        if excluded_input == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(
                "input fully consumed by the mint's transfer fee".into(),
            )));
        }
        let current_timestamp = u64::try_from(view.clock.unix_timestamp)
            .map_err(|_| ArbError::Protocol("snapshot clock timestamp is negative".into()))?;
        let point = current_point(pool_state, view)?;
        let mut vf = VariableFeeState::from_pool(pool_state);
        update_dynamic_fee_pre_swap(pool_state, &mut vf, current_timestamp)?;
        let fee_numerator = total_trading_fee_numerator(pool_state, &vf, point)?;

        let port = quote_port(
            pool_state,
            &ctx.tick_arrays,
            excluded_input,
            &fee_setting,
            fee_numerator,
            swap_for_y.0,
        )?;
        if port.amount_left != 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: DLMM Pro quote did not consume full input (amount_left={}); supplied tick arrays exhausted",
                port.amount_left
            ))));
        }
        if port.consumed_in_amount != excluded_input {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: DLMM Pro internal consumption invariant violated (consumed {} != excluded input {excluded_input})",
                port.consumed_in_amount
            )));
        }
        let (amount_out, transfer_fee_out) = transfer_fee_excluded(&ctx.mint_out, port.out_amount)?;
        if amount_out == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: swap rounds to zero output"
            ))));
        }
        let fee_field = port
            .mm_fee
            .checked_add(port.limit_order_fee)
            .ok_or_else(|| math_err("fee field overflow"))?;
        let protocol_field = port
            .protocol_fee
            .checked_add(port.host_fee)
            .and_then(|v| v.checked_add(port.partner_fee))
            .ok_or_else(|| math_err("protocol fee field overflow"))?;
        let fee_mint = if fee_setting.fees_on_input {
            ctx.input_mint
        } else {
            ctx.output_mint
        };
        let execution_price_x64 =
            arb_math::mul_div_floor(u128::from(amount_out), 1u128 << 64, u128::from(amount_in))
                .ok();
        let spot_price_x64 = spot_price_x64_dir(pool_state.sqrt_price, swap_for_y.0);
        // Pure concentrated-curve price move excluding swap and transfer fees
        // (aligned with Raydium CLMM and DAMM v2).
        let price_impact_bps = concentrated_price_impact_bps(
            pool_state.sqrt_price,
            port.next_sqrt_price,
            swap_for_y.0,
        );
        if price_impact_bps.is_none() || execution_price_x64.is_none() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: DLMM Pro quote could not measure execution price or impact"
            ))));
        }
        let required_accounts = self.quote_required_accounts(pool, &ctx);
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee: fee_field,
            fee_mint,
            protocol_fee: protocol_field,
            creator_fee: 0,
            creator_fee_mint: fee_mint,
            creator_fee_on_output: false,
            input_transfer_fee: transfer_fee_in,
            output_transfer_fee: transfer_fee_out,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: Some(port.next_tick_id),
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn swap_boundary_capacities(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128; 4],
    ) -> usize {
        self.swap_boundary_capacities_into(pool, view, swap_for_y, out)
            .written
    }

    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        let Ok(ctx) = self.load_quote_context(pool, view, swap_for_y) else {
            return BoundaryFill::unsupported_only();
        };
        if ctx.mint_in.transfer_fee.is_some() {
            return BoundaryFill::unsupported_only();
        }
        let pool_state = &ctx.pool_state;
        let Ok(fee_setting) = fee_setting_for(pool_state, swap_for_y.0, false) else {
            return BoundaryFill::unsupported_only();
        };
        let Ok(current_timestamp) = u64::try_from(view.clock.unix_timestamp) else {
            return BoundaryFill::unsupported_only();
        };
        let Ok(point) = current_point(pool_state, view) else {
            return BoundaryFill::unsupported_only();
        };
        let mut vf = VariableFeeState::from_pool(pool_state);
        if update_dynamic_fee_pre_swap(pool_state, &mut vf, current_timestamp).is_err() {
            return BoundaryFill::unsupported_only();
        }
        let Ok(fee_numerator) = total_trading_fee_numerator(pool_state, &vf, point) else {
            return BoundaryFill::unsupported_only();
        };
        match quote_port_with_boundaries(
            pool_state,
            &ctx.tick_arrays,
            u64::MAX / 4,
            &fee_setting,
            fee_numerator,
            swap_for_y.0,
            Some(out),
        ) {
            Ok((_, fill)) => fill,
            Err(_) => {
                out.fill(0);
                BoundaryFill::unsupported_only()
            }
        }
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        if view.coherent(self.max_slot_skew).is_err() {
            return None;
        }
        let state = self.decode_pool_snapshot(view.get(pool)?).ok()?;
        let sqrt_price = state.sqrt_price;
        let liquidity = state.liquidity;
        if sqrt_price == 0 || liquidity == 0 {
            return None;
        }
        let tick_at = tick_id_from_sqrt_price(sqrt_price).ok()?;
        let (delta_in, delta_out) = if swap_for_y.0 {
            let boundary = get_sqrt_price_from_tick_id(tick_at);
            if boundary >= sqrt_price {
                return None;
            }
            (
                get_delta_amount_x(boundary, sqrt_price, liquidity, Rounding::Up).ok()?,
                get_delta_amount_y(boundary, sqrt_price, liquidity, Rounding::Down).ok()?,
            )
        } else {
            let boundary = get_sqrt_price_from_tick_id(tick_at.checked_add(1)?);
            if boundary <= sqrt_price {
                return None;
            }
            (
                get_delta_amount_y(sqrt_price, boundary, liquidity, Rounding::Up).ok()?,
                get_delta_amount_x(sqrt_price, boundary, liquidity, Rounding::Down).ok()?,
            )
        };
        if delta_in == 0 || delta_out == 0 {
            return None;
        }
        Some(PoolDepth {
            absorbable_input: u128::from(delta_in),
            marginal_rate: (u128::from(delta_out), u128::from(delta_in)),
            first_step_depth: delta_in,
            step_bps: 25,
        })
    }

    fn build_swap_instruction(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        quote: &ProtocolQuote,
        min_amount_out: u64,
        user: &Pubkey,
        user_token_in: &Pubkey,
        user_token_out: &Pubkey,
    ) -> ArbResult<Instruction> {
        let amount_in = quote.consumed_input;
        if amount_in == 0 {
            return Err(ArbError::Protocol("quote consumed_input is zero".into()));
        }
        view.coherent(self.max_slot_skew)?;
        let mut current_digests: Vec<(Pubkey, u64)> = quote
            .required_accounts
            .iter()
            .map(|key| view.require(key).map(|s| (s.pubkey, s.data_digest())))
            .collect::<Result<Vec<_>, _>>()?;
        current_digests.sort_unstable();
        if current_digests != quote.provenance.account_digests {
            return Err(ArbError::Protocol(
                "quote provenance drifted from current snapshot state; re-quote required".into(),
            ));
        }
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if !quote.required_accounts.iter().any(|key| key == pool) {
            return Err(ArbError::Protocol(
                "quote was not produced for this pool".into(),
            ));
        }
        let extension = self.load_extension(pool, &state, view)?;
        let tick_indexes = Self::select_tick_array_indexes(
            &state,
            extension.as_ref(),
            quote.swap_for_y.0,
            self.max_tick_arrays_per_quote,
        )?;
        let mint_x_snap = view.require(&state.token_x_mint)?;
        let mint_y_snap = view.require(&state.token_y_mint)?;

        let bitmap_meta = if state.is_bitmap_extension_initialized() {
            AccountMeta::new(derive_bitmap_extension(pool), false)
        } else {
            AccountMeta::new_readonly(self.program_id, false)
        };
        let mut accounts = vec![
            AccountMeta::new(*pool, false),
            AccountMeta::new_readonly(derive_pool_authority(), false),
            bitmap_meta,
            AccountMeta::new(state.reserve_x, false),
            AccountMeta::new(state.reserve_y, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new_readonly(self.program_id, false), // referral: none
            AccountMeta::new_readonly(state.token_x_mint, false),
            AccountMeta::new_readonly(state.token_y_mint, false),
            AccountMeta::new(derive_oracle(pool), false),
            AccountMeta::new(*user, true),
            AccountMeta::new_readonly(mint_x_snap.owner, false),
            AccountMeta::new_readonly(mint_y_snap.owner, false),
            AccountMeta::new_readonly(MEMO_PROGRAM_ID, false),
            AccountMeta::new_readonly(derive_event_authority(), false),
            AccountMeta::new_readonly(self.program_id, false),
        ];
        for idx in &tick_indexes {
            accounts.push(AccountMeta::new(derive_tick_array(pool, *idx), false));
        }

        // Borsh: discriminator || SwapParameters(u64,u64) ||
        // RemainingAccountsInfo{ slices: Vec<..> } with no hook slices
        // (transfer-hook mints already reject at quote time).
        let mut data = Vec::with_capacity(8 + 16 + 4);
        data.extend_from_slice(&SWAP_DISCRIMINATOR);
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

/// Directional spot price in Q64.64 (output per input, raw units).
fn spot_price_x64_dir(sqrt_price: u128, swap_for_y: bool) -> Option<u128> {
    let sqrt_u = U256::from(sqrt_price);
    let price_sq = sqrt_u.checked_mul(sqrt_u)?;
    // P (Q64.64) = sqrt^2 >> 64.
    let p_x64 = price_sq >> 64;
    let p: u128 = u128::try_from(p_x64).ok()?;
    if swap_for_y {
        Some(p)
    } else {
        if p == 0 {
            return None;
        }
        // Inverse price in Q64.64: (1 << 128) / p_x64.
        let inv = (U256::ONE << 128) / U256::from(p);
        u128::try_from(inv).ok()
    }
}

/// Absolute concentrated-curve spot-price move in basis points, rounded half-up.
/// Uses the initial and terminal `sqrt_price` only (excluding swap and transfer fees),
/// matching Raydium CLMM and DAMM v2.
fn concentrated_price_impact_bps(
    initial_sqrt_price: u128,
    terminal_sqrt_price: u128,
    swap_for_y: bool,
) -> Option<i32> {
    if initial_sqrt_price == 0 || terminal_sqrt_price == 0 {
        return None;
    }
    let init_sq = U256::from(initial_sqrt_price).checked_mul(U256::from(initial_sqrt_price))?;
    let term_sq = U256::from(terminal_sqrt_price).checked_mul(U256::from(terminal_sqrt_price))?;
    let (diff, denom) = if swap_for_y {
        let d = if term_sq >= init_sq {
            term_sq.checked_sub(init_sq)?
        } else {
            init_sq.checked_sub(term_sq)?
        };
        (d, init_sq)
    } else {
        let d = if init_sq >= term_sq {
            init_sq.checked_sub(term_sq)?
        } else {
            term_sq.checked_sub(init_sq)?
        };
        (d, term_sq)
    };
    let num = U512::from(diff).checked_mul(U512::from(10_000u64))?;
    let den = U512::from(denom);
    let half = den >> 1;
    let bps = num.checked_add(half)?.checked_div(den)?;
    i32::try_from(bps).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn concentrated_price_impact_bps_matches_clmm_and_excludes_fees() {
        let q64 = 1u128 << 64;
        assert_eq!(concentrated_price_impact_bps(q64, q64, true), Some(0));
        // 1.1x sqrt price -> 1.21x price -> +2100 bps when swap_for_y
        let sqrt_1_1 = (q64 * 11) / 10;
        assert_eq!(
            concentrated_price_impact_bps(q64, sqrt_1_1, true),
            Some(2_100)
        );
        // Inverse direction (!swap_for_y): |1/1.21 - 1| / 1 = 0.21 / 1.21 ≈ 1736 bps
        assert_eq!(
            concentrated_price_impact_bps(q64, sqrt_1_1, false),
            Some(1_736)
        );
        assert_eq!(concentrated_price_impact_bps(0, q64, true), None);
    }

    #[test]
    fn sqrt_price_at_tick_zero_and_bounds() {
        assert_eq!(get_sqrt_price_from_tick_id(0), 1u128 << 64);
        assert_eq!(get_sqrt_price_from_tick_id(MAX_TICK_ID), MAX_SQRT_PRICE);
        assert_eq!(get_sqrt_price_from_tick_id(MIN_TICK_ID), MIN_SQRT_PRICE);
        assert_eq!(get_sqrt_price_from_tick_id(-1), 18_445_821_805_675_392_311);
    }

    #[test]
    fn tick_id_from_sqrt_price_roundtrips() {
        for tick in [
            -443_636, -100_000, -1_000, -1, 0, 1, 1_000, 100_000, 443_635,
        ] {
            let sqrt = get_sqrt_price_from_tick_id(tick);
            assert_eq!(tick_id_from_sqrt_price(sqrt).unwrap(), tick, "tick {tick}");
        }
        assert_eq!(tick_id_from_sqrt_price(1u128 << 64).unwrap(), 0);
        assert!(tick_id_from_sqrt_price(0).is_err());
    }

    #[test]
    fn tick_index_from_tick_id_matches_upstream_vectors() {
        // From upstream tick_array.rs tests (spacing 2).
        assert_eq!(get_tick_index_from_tick_id(300, 2).unwrap(), 1);
        assert_eq!(get_tick_index_from_tick_id(-1, 2).unwrap(), -1);
        assert_eq!(get_tick_index_from_tick_id(5, 2).unwrap(), 0);
        assert_eq!(get_tick_index_from_tick_id(256, 2).unwrap(), 1);
        assert_eq!(get_tick_index_from_tick_id(-300, 1).unwrap(), -3);
        assert!(get_tick_index_from_tick_id(0, 0).is_err());
    }

    #[test]
    fn derive_tick_array_uses_upstream_i32_le_seed() {
        // Upstream dlmm-pro-commons @ 908b1d8c46c26b86b0b42ad3ce2a6db787a238a8:
        // `commons/src/pda.rs::derive_tick_array` seeds
        // `[TICK_ARRAY_PREFIX, pool, tick_array_index.to_le_bytes()]` with
        // `TICK_ARRAY_PREFIX = b"tick_array"` (`commons/src/constants.rs`).
        // Expected PDAs are rebuilt here from those literal seeds with
        // `to_le_bytes()` written out per index, not via `derive_tick_array`.
        let pool = Pubkey::new_unique();
        assert_eq!(
            derive_tick_array(&pool, -300),
            Pubkey::find_program_address(
                &[b"tick_array", pool.as_ref(), &(-300i32).to_le_bytes()],
                &DLMM_PRO_PROGRAM_ID,
            )
            .0
        );
        assert_eq!(
            derive_tick_array(&pool, -1),
            Pubkey::find_program_address(
                &[b"tick_array", pool.as_ref(), &(-1i32).to_le_bytes()],
                &DLMM_PRO_PROGRAM_ID,
            )
            .0
        );
        assert_eq!(
            derive_tick_array(&pool, 0),
            Pubkey::find_program_address(
                &[b"tick_array", pool.as_ref(), &(0i32).to_le_bytes()],
                &DLMM_PRO_PROGRAM_ID,
            )
            .0
        );
        assert_eq!(
            derive_tick_array(&pool, 1),
            Pubkey::find_program_address(
                &[b"tick_array", pool.as_ref(), &(1i32).to_le_bytes()],
                &DLMM_PRO_PROGRAM_ID,
            )
            .0
        );
    }

    #[test]
    fn fee_in_period_decay() {
        assert_eq!(get_fee_in_period(1_000_000, 0, 10).unwrap(), 1_000_000);
        assert_eq!(get_fee_in_period(1_000_000, 5_000, 0).unwrap(), 1_000_000);
        // (1 - 5000/10000)^1 = 0.5 in Q64.64 -> half the cliff.
        assert_eq!(get_fee_in_period(1_000_000, 5_000, 1).unwrap(), 500_000);
        // (0.5)^2 = 0.25.
        assert_eq!(get_fee_in_period(1_000_000, 5_000, 2).unwrap(), 250_000);
    }

    #[test]
    fn shared_amounts_and_fee_gross_up() {
        assert_eq!(
            calculate_shared_amounts(100, 0, 10_000, Rounding::Down).unwrap(),
            (0, 100)
        );
        assert_eq!(
            calculate_shared_amounts(101, 5_000, 10_000, Rounding::Down).unwrap(),
            (50, 51)
        );
        assert_eq!(
            calculate_shared_amounts(101, 5_000, 10_000, Rounding::Up).unwrap(),
            (51, 50)
        );
        // excluded = ceil(100000 * 2500000 / 1e9) = 250
        let (excluded, fee) = get_excluded_fee_amount(2_500_000, 100_000).unwrap();
        assert_eq!((excluded, fee), (99_750, 250));
        let (included, fee2) = get_included_fee_amount(2_500_000, 99_750).unwrap();
        assert_eq!((included, fee2), (100_000, 250));
    }

    fn snap(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>) -> (Pubkey, AccountSnapshot) {
        (
            pubkey,
            AccountSnapshot {
                pubkey,
                owner,
                data: Arc::from(data),
                slot: Slot(100),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            },
        )
    }

    fn put_u64(data: &mut [u8], offset: usize, v: u64) {
        data[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u128(data: &mut [u8], offset: usize, v: u128) {
        data[offset..offset + 16].copy_from_slice(&v.to_le_bytes());
    }
    fn put_pubkey(data: &mut [u8], offset: usize, k: &Pubkey) {
        data[offset..offset + 32].copy_from_slice(k.as_ref());
    }

    fn pool_bytes(
        token_x: &Pubkey,
        token_y: &Pubkey,
        tick_current_id: i32,
        bitmap_index: i32,
    ) -> Vec<u8> {
        let mut data = vec![0u8; 8 + POOL_INIT_SPACE];
        data[..8].copy_from_slice(&POOL_DISCRIMINATOR);
        put_pubkey(&mut data, 8, token_x);
        put_pubkey(&mut data, 40, token_y);
        // Fixed base fee mode 0, cliff 2_500_000 (0.25% of 1e9).
        data[168] = 0;
        put_u64(&mut data, 169, 2_500_000);
        // Dynamic fee disabled (initialized @216 = 0).
        put_u128(&mut data, 328, 1_000_000_000_000); // liquidity
        put_u128(&mut data, 344, 1u128 << 64); // init sqrt
        put_u128(&mut data, 360, 1u128 << 64); // sqrt price 1.0
                                               // tick_array_bitmap: set bit for array index (offset = index + 512).
        let offset = (bitmap_index + BITMAP_SIZE) as usize;
        put_u64(&mut data, 408 + (offset / 64) * 8, 1u64 << (offset % 64));
        data[560..564].copy_from_slice(&tick_current_id.to_le_bytes());
        data[564..566].copy_from_slice(&1u16.to_le_bytes()); // tick_spacing
        data[566..568].copy_from_slice(&0u16.to_le_bytes()); // pool_status: swap enabled
        data[573] = ACTIVATION_TYPE_TIMESTAMP;
        data[574] = COLLECT_FEE_MODE_OUTPUT_TOKEN;
        data
    }

    fn tick_bytes(tick_id: i32, liquidity_net: i128, liquidity_gross: u128) -> Vec<u8> {
        let mut data = vec![0u8; TICK_INIT_SPACE];
        put_u128(&mut data, 0, get_sqrt_price_from_tick_id(tick_id));
        put_u128(&mut data, 16, liquidity_net as u128);
        put_u128(&mut data, 32, liquidity_gross);
        data[88..92].copy_from_slice(&tick_id.to_le_bytes());
        data
    }

    fn tick_array_bytes(pool: &Pubkey, tick_index: i32, ticks: &[(i32, i128, u128)]) -> Vec<u8> {
        let mut data = vec![0u8; 8 + TICK_ARRAY_INIT_SPACE + ticks.len() * TICK_INIT_SPACE];
        data[..8].copy_from_slice(&TICK_ARRAY_DISCRIMINATOR);
        put_pubkey(&mut data, 8, pool);
        data[40..44].copy_from_slice(&tick_index.to_le_bytes());
        for (i, (tick_id, net, gross)) in ticks.iter().enumerate() {
            let start = 8 + TICK_ARRAY_INIT_SPACE + i * TICK_INIT_SPACE;
            data[start..start + TICK_INIT_SPACE]
                .copy_from_slice(&tick_bytes(*tick_id, *net, *gross));
        }
        data
    }

    fn mint_bytes(decimals: u8, supply: u64) -> Vec<u8> {
        let mut data = vec![0u8; 82];
        put_u64(&mut data, 36, supply);
        data[44] = decimals;
        data[45] = 1;
        data
    }

    #[test]
    fn pool_decode_offsets() {
        let token_x = Pubkey::new_unique();
        let token_y = Pubkey::new_unique();
        let data = pool_bytes(&token_x, &token_y, -7, 3);
        let pool = decode_pool(&data).unwrap();
        assert_eq!(pool.token_x_mint, token_x);
        assert_eq!(pool.token_y_mint, token_y);
        assert_eq!(pool.tick_current_id, -7);
        assert_eq!(pool.tick_spacing, 1);
        assert_eq!(pool.sqrt_price, 1u128 << 64);
        assert_eq!(pool.liquidity, 1_000_000_000_000);
        assert!(pool.swaps_enabled());
        assert!(pool.tick_array_bitmap[8] & (1u64 << (515 % 64)) != 0);
    }

    fn fixture() -> (DlmmProAdapter, Pubkey, Pubkey, Pubkey, SnapshotView) {
        let adapter = DlmmProAdapter::mainnet(0);
        let pool = Pubkey::new_unique();
        let token_x = Pubkey::new_unique();
        let token_y = Pubkey::new_unique();
        // Two initialized ticks in array index 0: -10 (+L) and +10 (-L).
        let array = tick_array_bytes(
            &pool,
            0,
            &[
                (-10, 1_000_000_000_000, 1_000_000_000_000),
                (10, -1_000_000_000_000, 1_000_000_000_000),
            ],
        );
        let array_pda = derive_tick_array(&pool, 0);
        let entries = vec![
            snap(
                pool,
                DLMM_PRO_PROGRAM_ID,
                pool_bytes(&token_x, &token_y, 0, 0),
            ),
            snap(
                token_x,
                SPL_TOKEN_PROGRAM_ID,
                mint_bytes(9, 1_000_000_000_000),
            ),
            snap(
                token_y,
                SPL_TOKEN_PROGRAM_ID,
                mint_bytes(9, 1_000_000_000_000),
            ),
            snap(array_pda, DLMM_PRO_PROGRAM_ID, array),
        ];
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            entries.into_iter().collect::<HashMap<_, _>>(),
        );
        (adapter, pool, token_x, token_y, view)
    }

    #[test]
    fn quote_x_to_y_consumes_full_input_and_conserves_fees() {
        let (adapter, pool, token_x, token_y, view) = fixture();
        let quote = adapter
            .quote_exact_in(&pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect("X->Y quote");
        assert_eq!(quote.consumed_input, 10_000);
        // Independently verified by a from-spec Python port of upstream
        // compute_quote: out_gross=9999, fee=ceil(9999*2.5e6/1e9)=25,
        // mm=23, protocol=2, net=9974.
        assert_eq!(quote.amount_out, 9_974);
        assert_eq!(quote.fee, 23);
        assert_eq!(quote.protocol_fee, 2);
        assert_eq!(quote.fee_mint, token_y); // OutputToken collect mode, X->Y: fee on output
                                             // Conservation: fee + protocol share == gross trading fee on output
                                             // (ceil(out_gross * 2_500_000 / 1e9), out_gross from port).
        let gross = u128::from(quote.fee + quote.protocol_fee);
        assert_eq!(gross, 25);
        quote
            .validate_exact_in(10_000, &token_x, &token_y, SwapForY::X_TO_Y)
            .expect("shared exact-in validation");
        println!(
            "DLMM_PRO_FIXTURE out={} mm+lo_fee={} protocol_field={}",
            quote.amount_out, quote.fee, quote.protocol_fee
        );
    }

    #[test]
    fn quote_y_to_x_consumes_full_input() {
        let (adapter, pool, token_x, token_y, view) = fixture();
        let quote = adapter
            .quote_exact_in(&pool, &view, 10_000, SwapForY::Y_TO_X)
            .expect("Y->X quote");
        assert_eq!(quote.consumed_input, 10_000);
        // Same independent Python port, opposite direction: gross 9999,
        // fee 25 (on output), net 9974.
        assert_eq!(quote.amount_out, 9_974);
        assert_eq!(quote.fee, 23);
        assert_eq!(quote.protocol_fee, 2);
        quote
            .validate_exact_in(10_000, &token_y, &token_x, SwapForY::Y_TO_X)
            .expect("shared exact-in validation");
    }

    #[test]
    fn amount_left_rejects_when_arrays_exhausted() {
        let (adapter, pool, _, _, view) = fixture();
        // Enormous input far beyond the initialized range must reject
        // (full consumption impossible within supplied tick arrays).
        let err = adapter
            .quote_exact_in(&pool, &view, u64::MAX / 2, SwapForY::X_TO_Y)
            .expect_err("over-range input must reject");
        assert!(
            err.to_string().contains("amount_left") || err.to_string().contains("consum"),
            "{err}"
        );
    }

    #[test]
    fn build_swap_instruction_layout() {
        let (adapter, pool, _, _, view) = fixture();
        let quote = adapter
            .quote_exact_in(&pool, &view, 10_000, SwapForY::X_TO_Y)
            .unwrap();
        let user = Pubkey::new_unique();
        let ix = adapter
            .build_swap_instruction(
                &pool,
                &view,
                &quote,
                quote.amount_out - 1,
                &user,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
            )
            .expect("swap ix");
        assert_eq!(ix.program_id, DLMM_PRO_PROGRAM_ID);
        assert_eq!(ix.accounts.len(), 18); // 17 fixed + 1 tick array
        assert_eq!(ix.accounts[0].pubkey, pool);
        assert_eq!(ix.accounts[1].pubkey, derive_pool_authority());
        assert_eq!(
            ix.accounts[3].pubkey,
            decode_pool(&view.require(&pool).unwrap().data)
                .unwrap()
                .reserve_x
        );
        assert!(ix.accounts[11].is_signer);
        assert_eq!(ix.accounts[11].pubkey, user);
        assert_eq!(ix.accounts[14].pubkey, MEMO_PROGRAM_ID);
        assert_eq!(ix.accounts[17].pubkey, derive_tick_array(&pool, 0));
        assert_eq!(&ix.data[..8], &SWAP_DISCRIMINATOR);
        assert_eq!(
            u64::from_le_bytes(ix.data[8..16].try_into().unwrap()),
            10_000
        );
        assert_eq!(&ix.data[24..28], &[0, 0, 0, 0]);
    }

    #[test]
    fn dlmm_pro_swap_boundary_capacities_into_enumerates_ticks_and_detects_truncation() {
        let adapter = DlmmProAdapter::mainnet(0);
        let pool = Pubkey::new_unique();
        let token_x = Pubkey::new_unique();
        let token_y = Pubkey::new_unique();
        // 6 initialized ticks above tick 0 so Y_TO_X walks 6 distinct tick transitions.
        let ticks_def = [
            (20, -100_000_000_000i128, 100_000_000_000u128),
            (40, -100_000_000_000, 100_000_000_000),
            (60, -100_000_000_000, 100_000_000_000),
            (80, -100_000_000_000, 100_000_000_000),
            (100, -100_000_000_000, 100_000_000_000),
            (120, -100_000_000_000, 100_000_000_000),
        ];
        let array = tick_array_bytes(&pool, 0, &ticks_def);
        let array_pda = derive_tick_array(&pool, 0);
        let entries = vec![
            snap(
                pool,
                DLMM_PRO_PROGRAM_ID,
                pool_bytes(&token_x, &token_y, 0, 0),
            ),
            snap(
                token_x,
                SPL_TOKEN_PROGRAM_ID,
                mint_bytes(9, 1_000_000_000_000),
            ),
            snap(
                token_y,
                SPL_TOKEN_PROGRAM_ID,
                mint_bytes(9, 1_000_000_000_000),
            ),
            snap(array_pda, DLMM_PRO_PROGRAM_ID, array),
        ];
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            entries.into_iter().collect(),
        );

        let mut buf8 = [0u128; 8];
        let fill8 =
            adapter.swap_boundary_capacities_into(&pool, &view, SwapForY::Y_TO_X, &mut buf8);
        assert!(!fill8.unsupported);
        assert!(!fill8.truncated);
        assert_eq!(fill8.written, 6);
        assert!(buf8[..6].windows(2).all(|w| w[0] < w[1]));

        let mut buf4 = [0u128; 4];
        let fill4 =
            adapter.swap_boundary_capacities_into(&pool, &view, SwapForY::Y_TO_X, &mut buf4);
        assert!(!fill4.unsupported);
        assert!(fill4.truncated);
        assert_eq!(fill4.written, 4);
        assert_eq!(&buf4[..], &buf8[..4]);

        let mut empty = [];
        let fill_empty =
            adapter.swap_boundary_capacities_into(&pool, &view, SwapForY::Y_TO_X, &mut empty);
        assert!(!fill_empty.unsupported);
        assert!(fill_empty.truncated);
        assert_eq!(fill_empty.written, 0);

        let missing = adapter.swap_boundary_capacities_into(
            &Pubkey::new_unique(),
            &view,
            SwapForY::Y_TO_X,
            &mut buf8,
        );
        assert!(missing.unsupported);
        assert_eq!(missing.written, 0);
    }

    #[test]
    fn load_mint_rejects_permanent_delegate_confidential_transfer_and_active_hooks() {
        use spl_token_2022::extension::{
            confidential_transfer::ConfidentialTransferMint, permanent_delegate::PermanentDelegate,
            scaled_ui_amount::ScaledUiAmountConfig, BaseStateWithExtensionsMut,
            StateWithExtensionsMut,
        };

        let make_mint_with =
            |ext: ExtensionType, configure: &dyn Fn(&mut StateWithExtensionsMut<Mint>)| {
                let len = ExtensionType::try_calculate_account_len::<Mint>(&[ext]).expect("len");
                let mut data = vec![0u8; len];
                {
                    let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                        .expect("uninit");
                    state.base.is_initialized = true;
                    state.base.decimals = 6;
                    state.pack_base();
                    state.init_account_type().expect("type");
                    configure(&mut state);
                }
                data
            };

        let mint = Pubkey::new_unique();
        let make_view = |data: Vec<u8>| {
            SnapshotView::new(
                ClockContext {
                    slot: Slot(100),
                    epoch: 0,
                    unix_timestamp: 1_700_000_000,
                },
                [snap(mint, spl_token_2022::ID, data)].into_iter().collect(),
            )
        };

        let pd = make_mint_with(ExtensionType::PermanentDelegate, &|state| {
            let ext = state.init_extension::<PermanentDelegate>(true).expect("pd");
            ext.delegate = Some(Pubkey::new_unique()).try_into().expect("delegate");
        });
        assert!(load_mint(&mint, &make_view(pd)).is_err());

        let ct = make_mint_with(ExtensionType::ConfidentialTransferMint, &|state| {
            state
                .init_extension::<ConfidentialTransferMint>(true)
                .expect("ct");
        });
        assert!(load_mint(&mint, &make_view(ct)).is_err());

        let active_hook = make_mint_with(ExtensionType::TransferHook, &|state| {
            let hook = state.init_extension::<TransferHook>(true).expect("hook");
            hook.program_id = Some(Pubkey::new_unique()).try_into().expect("program");
        });
        assert!(load_mint(&mint, &make_view(active_hook)).is_err());

        let revoked_hook = make_mint_with(ExtensionType::TransferHook, &|state| {
            state.init_extension::<TransferHook>(true).expect("hook");
        });
        assert!(load_mint(&mint, &make_view(revoked_hook)).is_ok());

        let scaled = make_mint_with(ExtensionType::ScaledUiAmount, &|state| {
            state
                .init_extension::<ScaledUiAmountConfig>(true)
                .expect("scaled");
        });
        assert!(load_mint(&mint, &make_view(scaled)).is_ok());
    }
}
