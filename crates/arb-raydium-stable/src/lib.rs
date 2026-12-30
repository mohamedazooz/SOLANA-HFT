#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Raydium Stable AMM adapter.
//!
//! Source of truth (the Stable program source is not public; retrieved
//! 2026-12-22):
//! - Program `5quBtoiQqxF9Jv6KYKctB59NT3gtJD2Y65kdnB1Uev3h` (knowledge
//!   `raydium/reference/program-addresses.md`).
//! - Layouts: official SDK `raydium-sdk-V2@50aba7c43ae9136e1dda3e71281c15f1a6d62555`
//!   `src/raydium/liquidity/layout.ts` (`liquidityStateV5Layout`, 1232-byte
//!   `AmmInfo`) and `src/raydium/liquidity/stable.ts` (`modelDataInfoLayout`:
//!   32-byte header + 50,000 x 24-byte `DataElement`). Both layouts were
//!   verified byte-for-byte against the live USDT/USDC pool
//!   `2EXiumdi…` on mainnet-beta (fees 2/10000 swap, 12/100 pnl, 0 trade;
//!   model multiplier 10,000,000, 49,999 valid elements, x ascending).
//! - Quote math: the SDK calculator in `stable.ts`
//!   (`getDyByDxBaseIn` / `getDxByDyBaseIn` with binary-search range
//!   finding and linear interpolation), ported to checked integer
//!   arithmetic. The SDK computes in JS numbers; the on-chain program
//!   computes in integers whose exact rounding is not public, so this
//!   port is classified `UNVERIFIED_INTEGER`: every division floors
//!   (the conservative direction for outputs), and the engine's
//!   mandatory pre-submission simulation remains the execution gate.
//! - Instruction: legacy `SwapBaseIn` tag 9; the 2026-06-22 upgrade made
//!   the 9-account layout canonical (token, amm, authority, coin vault,
//!   pc vault, model data, user source, user destination, user signer).
//!   The 18-account legacy layout still parses on-chain; this adapter
//!   emits the 9-account form only. This program is non-Anchor lineage:
//!   instruction data is the u8 tag `9` followed by two LE u64s (17
//!   bytes), not an 8-byte Anchor discriminator. Live-verified
//!   2026-12-27 (read-only RPC) against mainnet-beta swaps on pool
//!   `9DTY3rv8xRa3CnoPoWJCMcQUSY7kUHZAoFKNsBhx8DDz`, whose swap data
//!   starts `0x09` and carries exactly the 9 accounts above.
//!
//! Scope limits (fail-closed):
//! - Classic SPL Token only (the program does not support Token-2022).
//! - `status == 0` and `account_type != 0` reject. The live `status`
//!   word is a bitmask whose swap bit is not documented in the pinned
//!   sources, so no other status value is gated here; simulation is
//!   the permission check of last resort.
//! - Model tables must be sorted (x ascending, y descending, price
//!   ascending) over `valid_data_count`; targets outside the table
//!   range reject instead of extrapolating.

use arb_errors::{ArbError, ArbResult, DecodeError, RiskRejection};
use arb_protocol_interface::{
    spl_mint_decimals, AdapterVerificationStatus, BoundaryFill, DexAdapter, DiscoveredKeys,
    MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use ruint::aliases::U256;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

/// Explicit differential-verification gate status.
/// Remains `UNVERIFIED` because the on-chain Stable program source is not
/// public, the official SDK uses JS floats, and integer rounding parity is
/// explicitly classified `UNVERIFIED_INTEGER` pending same-slot simulation.
pub const VERIFICATION_STATUS: AdapterVerificationStatus = AdapterVerificationStatus::Unverified;

/// Raydium Stable AMM mainnet program id.
pub const STABLE_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("5quBtoiQqxF9Jv6KYKctB59NT3gtJD2Y65kdnB1Uev3h");

const SPL_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

/// `AmmInfo` (V5 layout) serialized size.
pub const AMM_INFO_LEN: usize = 1232;
/// `ModelDataInfo` header size.
const MODEL_HEADER_LEN: usize = 32;
/// `DataElement` size: x, y, price (3 x u64).
const DATA_ELEMENT_LEN: usize = 24;
const MAX_ELEMENTS: usize = 50_000;
/// Legacy `SwapBaseIn` instruction tag (also used by the AMM v4 lineage).
const SWAP_BASE_IN_TAG: u8 = 9;
const AUTHORITY_SEED: &[u8] = b"amm authority";

/// Decoded subset of the Stable `AmmInfo` (V5 layout).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmmInfoState {
    /// `AmmStatus` word; zero is uninitialized and rejected at decode.
    pub status: u64,
    /// Authority bump seed (`nonce`) for the pool's amm-authority PDA.
    pub nonce: u64,
    /// Numerator of the swap-fee fraction charged on the input amount.
    pub swap_fee_numerator: u64,
    /// Denominator of the swap-fee fraction.
    pub swap_fee_denominator: u64,
    /// Numerator of the PnL fee fraction applied to the swap fee.
    pub pnl_numerator: u64,
    /// Denominator of the PnL fee fraction.
    pub pnl_denominator: u64,
    /// Coin-side PnL amount accrued but not yet taken from the coin vault,
    /// subtracted from the coin reserve before pricing.
    pub need_take_pnl_coin: u64,
    /// PC-side PnL amount accrued but not yet taken, subtracted from the PC reserve.
    pub need_take_pnl_pc: u64,
    /// Unix time at which the pool opens for trading.
    pub pool_open_time: u64,
    /// Vault account holding coin (token X) reserves.
    pub coin_vault: Pubkey,
    /// Vault account holding PC (token Y) reserves.
    pub pc_vault: Pubkey,
    /// Mint of the coin vault's token.
    pub coin_vault_mint: Pubkey,
    /// Mint of the PC vault's token.
    pub pc_vault_mint: Pubkey,
    /// `ModelDataInfo` lookup-table account pricing this Stable pool.
    pub model_data_key: Pubkey,
}

/// One lookup-table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataElement {
    /// Coin amount at this lookup-table point (table sorted ascending in x).
    pub x: u64,
    /// PC amount paired with `x` (table sorted descending in y).
    pub y: u64,
    /// Interpolated price at this point (table sorted ascending in price).
    pub price: u64,
}

/// Decoded `ModelDataInfo` (header + valid elements only).
#[derive(Debug, Clone)]
pub struct ModelDataState {
    /// Model multiplier scaling lookup-table amounts/prices; zero is rejected.
    pub multiplier: u64,
    /// Valid lookup-table entries in sorted order (x asc, y desc, price asc).
    pub elements: Vec<DataElement>,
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

/// Decode `AmmInfo` (V5 layout, exact 1232-byte size as on-chain).
pub fn decode_amm_info(data: &[u8]) -> ArbResult<AmmInfoState> {
    if data.len() != AMM_INFO_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: AMM_INFO_LEN,
            got: data.len(),
        }));
    }
    let account_type = read_u64(data, 0)?;
    if account_type != 0 {
        return Err(malformed(
            "account_type",
            format!("expected AmmAccount (0), got {account_type}"),
        ));
    }
    let status = read_u64(data, 8)?;
    if status == 0 {
        return Err(malformed("amm_status", "pool is uninitialized".into()));
    }
    let swap_fee_numerator = read_u64(data, 208)?;
    let swap_fee_denominator = read_u64(data, 216)?;
    let pnl_numerator = read_u64(data, 192)?;
    let pnl_denominator = read_u64(data, 200)?;
    for (name, num, den) in [
        ("swap_fee", swap_fee_numerator, swap_fee_denominator),
        ("pnl", pnl_numerator, pnl_denominator),
    ] {
        if den == 0 || num >= den {
            return Err(malformed(
                "fees",
                format!("invalid {name} fraction {num}/{den}"),
            ));
        }
    }
    Ok(AmmInfoState {
        status,
        nonce: read_u64(data, 16)?,
        swap_fee_numerator,
        swap_fee_denominator,
        pnl_numerator,
        pnl_denominator,
        need_take_pnl_coin: read_u64(data, 224)?,
        need_take_pnl_pc: read_u64(data, 232)?,
        pool_open_time: read_u64(data, 256)?,
        coin_vault: read_pubkey(data, 368)?,
        pc_vault: read_pubkey(data, 400)?,
        coin_vault_mint: read_pubkey(data, 432)?,
        pc_vault_mint: read_pubkey(data, 464)?,
        model_data_key: read_pubkey(data, 528)?,
    })
}

/// Decode `ModelDataInfo`, validating sort order over the valid prefix.
pub fn decode_model_data(data: &[u8]) -> ArbResult<ModelDataState> {
    if data.len() < MODEL_HEADER_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: MODEL_HEADER_LEN,
            got: data.len(),
        }));
    }
    let account_type = read_u64(data, 0)?;
    if account_type != 2 {
        return Err(malformed(
            "model_account_type",
            format!("expected ModleDataAccount (2), got {account_type}"),
        ));
    }
    let multiplier = read_u64(data, 16)?;
    if multiplier == 0 {
        return Err(malformed("multiplier", "model multiplier is zero".into()));
    }
    let valid = read_u64(data, 24)?;
    if valid == 0 || valid > MAX_ELEMENTS as u64 {
        return Err(malformed(
            "valid_data_count",
            format!("invalid valid data count {valid}"),
        ));
    }
    let needed = MODEL_HEADER_LEN + valid as usize * DATA_ELEMENT_LEN;
    if data.len() < needed {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: needed,
            got: data.len(),
        }));
    }
    let mut elements = Vec::with_capacity(valid as usize);
    for i in 0..valid as usize {
        let off = MODEL_HEADER_LEN + i * DATA_ELEMENT_LEN;
        let element = DataElement {
            x: read_u64(data, off)?,
            y: read_u64(data, off + 8)?,
            price: read_u64(data, off + 16)?,
        };
        if element.x == 0 || element.y == 0 {
            return Err(malformed(
                "model_element",
                format!("element {i} has zero x or y"),
            ));
        }
        elements.push(element);
    }
    for w in elements.windows(2) {
        let (a, b) = (w[0], w[1]);
        if !(b.x > a.x && b.y < a.y && b.price >= a.price) {
            return Err(malformed(
                "model_table_sort",
                "lookup table is not sorted (x asc, y desc, price asc)".into(),
            ));
        }
    }
    Ok(ModelDataState {
        multiplier,
        elements,
    })
}

fn token_account_amount(
    snap: &AccountSnapshot,
    expected_mint: &Pubkey,
    what: &str,
) -> ArbResult<u64> {
    if snap.owner != SPL_TOKEN_PROGRAM_ID {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "{what} {} is not a classic SPL token account (owner {})",
            snap.pubkey, snap.owner
        ))));
    }
    if snap.data.len() < 72 {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: 72,
            got: data_len(snap),
        }));
    }
    let mint = read_pubkey(&snap.data, 0)?;
    if &mint != expected_mint {
        return Err(ArbError::Protocol(format!(
            "{what} {} mint {mint} does not match expected mint {expected_mint}",
            snap.pubkey
        )));
    }
    read_u64(&snap.data, 64)
}

fn data_len(snap: &AccountSnapshot) -> usize {
    snap.data.len()
}

// ---------------------------------------------------------------------------
// Lookup-table quote math (integer port of SDK stable.ts calculator)
// ---------------------------------------------------------------------------

fn math_err(what: &'static str) -> ArbError {
    ArbError::Protocol(format!("Stable AMM math: {what}"))
}

/// Bracket classification for a monotonic table coordinate.
enum Bracket {
    /// Exact element.
    Single(usize),
    /// Between elements i and i+1.
    Pair(usize),
}

/// Binary search over a monotonic table coordinate accessed through
/// `value_at` (no intermediate vectors are materialized: the model
/// table holds up to 50,000 elements and quotes are hot-path).
/// Returns the bracket containing `target`, or None when outside.
fn bracket_search<F: Fn(usize) -> U256>(
    len: usize,
    target: U256,
    ascending: bool,
    value_at: F,
) -> Option<Bracket> {
    if len == 0 {
        return None;
    }
    if ascending {
        if target < value_at(0) || target > value_at(len - 1) {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = len - 1;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let v = value_at(mid);
            if v == target {
                return Some(Bracket::Single(mid));
            }
            if v < target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if value_at(lo) == target {
            Some(Bracket::Single(lo))
        } else if lo == 0 {
            None
        } else {
            Some(Bracket::Pair(lo - 1))
        }
    } else {
        // Descending sequence (y coordinates).
        if target > value_at(0) || target < value_at(len - 1) {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = len - 1;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let v = value_at(mid);
            if v == target {
                return Some(Bracket::Single(mid));
            }
            if v > target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if value_at(lo) == target {
            Some(Bracket::Single(lo))
        } else if lo == 0 {
            None
        } else {
            Some(Bracket::Pair(lo - 1))
        }
    }
}

fn elem_ratio_x_over_y(elem: &DataElement, multiplier: u64) -> U256 {
    // Callers guarantee elem.y > 0 (validated in decode_model_data).
    U256::from(elem.x) * U256::from(multiplier) / U256::from(elem.y)
}

/// SDK `getRatio`: interpolated scale ratio between real reserves and the
/// table space at `(x_real, y_real)`.
fn get_ratio(model: &ModelDataState, x_real: u64, y_real: u64) -> ArbResult<u128> {
    if y_real == 0 {
        return Err(math_err("real y reserve is zero"));
    }
    let target_u256 = U256::from(x_real) * U256::from(model.multiplier) / U256::from(y_real);
    let multiplier = model.multiplier;
    match bracket_search(model.elements.len(), target_u256, true, |i| {
        elem_ratio_x_over_y(&model.elements[i], multiplier)
    }) {
        Some(Bracket::Single(i)) => {
            let x = u128::from(model.elements[i].x);
            if x == 0 {
                return Err(math_err("table element x is zero"));
            }
            Ok((U256::from(x_real) * U256::from(model.multiplier)
                / U256::from(model.elements[i].x))
            .try_into()
            .map_err(|_| math_err("ratio exceeds u128"))?)
        }
        Some(Bracket::Pair(i)) => {
            let e1 = &model.elements[i];
            let e2 = &model.elements[i + 1];
            // SDK formula (all terms non-negative inside the bracket):
            //   xDenominator = yReal * (x2*y1 - x1*y2)
            //   xNumerator   = x1*xDenominator + (x2-x1)*(xReal*y1 - x1*yReal)*y2
            //   ratio = xReal*multiplier*xDenominator / xNumerator
            let x_den = U256::from(y_real)
                * (U256::from(e2.x) * U256::from(e1.y) - U256::from(e1.x) * U256::from(e2.y));
            let term2 = (U256::from(e2.x) - U256::from(e1.x))
                * (U256::from(x_real) * U256::from(e1.y) - U256::from(e1.x) * U256::from(y_real))
                * U256::from(e2.y);
            let x_num = U256::from(e1.x) * x_den + term2;
            if x_num.is_zero() {
                return Err(math_err("interpolated ratio denominator is zero"));
            }
            let ratio = U256::from(x_real) * U256::from(model.multiplier) * x_den / x_num;
            ratio.try_into().map_err(|_| math_err("ratio exceeds u128"))
        }
        None => Err(ArbError::Risk(RiskRejection::PoolState(
            "Stable AMM reserves are outside the lookup table ratio range".into(),
        ))),
    }
}

fn real_to_table(value: u64, multiplier: u64, ratio: u128) -> ArbResult<u64> {
    if ratio == 0 {
        return Err(math_err("scale ratio is zero"));
    }
    let v = U256::from(value) * U256::from(multiplier) / U256::from(ratio);
    u64::try_from(v).map_err(|_| math_err("table value exceeds u64"))
}

fn table_to_real(value: u64, multiplier: u64, ratio: u128) -> ArbResult<u64> {
    let v = U256::from(value) * U256::from(ratio) / U256::from(multiplier);
    u64::try_from(v).map_err(|_| math_err("real value exceeds u64"))
}

/// SDK `getDataByX` (price_up = buying Y with X). Returns (price, y_new_table, less_trade).
fn data_by_x(
    model: &ModelDataState,
    x: u64,
    dx: u64,
    price_up: bool,
) -> ArbResult<(u64, u64, bool)> {
    let x_with_dx = if price_up {
        x.checked_add(dx).ok_or_else(|| math_err("x+dx overflow"))?
    } else {
        x.checked_sub(dx)
            .ok_or_else(|| math_err("x-dx underflow"))?
    };
    match bracket_search(model.elements.len(), U256::from(x_with_dx), true, |i| {
        U256::from(model.elements[i].x)
    }) {
        Some(Bracket::Single(i)) => {
            let e = &model.elements[i];
            Ok((e.price, e.y, false))
        }
        Some(Bracket::Pair(i)) => {
            let e1 = &model.elements[i];
            let e2 = &model.elements[i + 1];
            if x >= e1.x && x <= e2.x {
                // Current table x inside the bracket: SDK returns the far
                // endpoint with less_trade=true (price-up) or near (down).
                return Ok(if price_up {
                    (e2.price, e2.y, true)
                } else {
                    (e1.price, e1.y, true)
                });
            }
            let p = e1.price
                + ((e2.price - e1.price) as u128 * (x - e1.x) as u128 / (e2.x - e1.x) as u128)
                    as u64;
            let y_new = if price_up {
                let sub = U256::from(x_with_dx - e1.x) * U256::from(model.multiplier)
                    / U256::from(e2.price);
                let sub = u64::try_from(sub).map_err(|_| math_err("y delta exceeds u64"))?;
                e1.y.checked_sub(sub)
                    .ok_or_else(|| math_err("y_new underflow"))?
            } else {
                let add = U256::from(x_with_dx - e1.x) * U256::from(model.multiplier)
                    / U256::from(e1.price);
                let add = u64::try_from(add).map_err(|_| math_err("y delta exceeds u64"))?;
                e2.y.checked_add(add)
                    .ok_or_else(|| math_err("y_new overflow"))?
            };
            Ok((p, y_new, false))
        }
        None => Err(ArbError::Risk(RiskRejection::PoolState(
            "Stable AMM swap target is outside the lookup table X range".into(),
        ))),
    }
}

/// SDK `getDataByY` (price_up=false for buying X with Y here).
fn data_by_y(
    model: &ModelDataState,
    y: u64,
    dy: u64,
    price_up: bool,
) -> ArbResult<(u64, u64, bool)> {
    let y_with_dy = if price_up {
        y.checked_sub(dy)
            .ok_or_else(|| math_err("y-dy underflow"))?
    } else {
        y.checked_add(dy).ok_or_else(|| math_err("y+dy overflow"))?
    };
    match bracket_search(model.elements.len(), U256::from(y_with_dy), false, |i| {
        U256::from(model.elements[i].y)
    }) {
        Some(Bracket::Single(i)) => {
            let e = &model.elements[i];
            Ok((e.price, e.x, false))
        }
        Some(Bracket::Pair(i)) => {
            let e1 = &model.elements[i];
            let e2 = &model.elements[i + 1];
            if y >= e2.y && y <= e1.y {
                return Ok(if price_up {
                    (e2.price, e2.x, true)
                } else {
                    (e1.price, e1.x, true)
                });
            }
            let p = e1.price
                + ((e2.price - e1.price) as u128 * (e1.y - y) as u128 / (e1.y - e2.y) as u128)
                    as u64;
            let x_new = if price_up {
                let add = U256::from(e2.price) * U256::from(e1.y - y_with_dy)
                    / U256::from(model.multiplier);
                let add = u64::try_from(add).map_err(|_| math_err("x delta exceeds u64"))?;
                e1.x.checked_add(add)
                    .ok_or_else(|| math_err("x_new overflow"))?
            } else {
                let sub = U256::from(e1.price) * U256::from(y_with_dy - e2.y)
                    / U256::from(model.multiplier);
                let sub = u64::try_from(sub).map_err(|_| math_err("x delta exceeds u64"))?;
                e2.x.checked_sub(sub)
                    .ok_or_else(|| math_err("x_new underflow"))?
            };
            Ok((p, x_new, false))
        }
        None => Err(ArbError::Risk(RiskRejection::PoolState(
            "Stable AMM swap target is outside the lookup table Y range".into(),
        ))),
    }
}

/// SDK `getDyByDxBaseIn`: pc output for `dx_real` coin input (post-fee).
fn dy_by_dx_base_in(
    model: &ModelDataState,
    x_real: u64,
    y_real: u64,
    dx_real: u64,
) -> ArbResult<u64> {
    let ratio = get_ratio(model, x_real, y_real)?;
    let x = real_to_table(x_real, model.multiplier, ratio)?;
    let y = real_to_table(y_real, model.multiplier, ratio)?;
    let dx = real_to_table(dx_real, model.multiplier, ratio)?;
    let (p, y2, less_trade) = data_by_x(model, x, dx, true)?;
    if less_trade {
        if p == 0 {
            return Err(math_err("table price is zero"));
        }
        // SDK: dyReal = dxReal * multiplier / p (already real-space).
        return u64::try_from(U256::from(dx_real) * U256::from(model.multiplier) / U256::from(p))
            .map_err(|_| math_err("less-trade dy exceeds u64"));
    }
    let dy_table = y
        .checked_sub(y2)
        .ok_or_else(|| math_err("dy table underflow"))?;
    table_to_real(dy_table, model.multiplier, ratio)
}

/// SDK `getDxByDyBaseIn`: coin output for `dy_real` pc input (post-fee).
fn dx_by_dy_base_in(
    model: &ModelDataState,
    x_real: u64,
    y_real: u64,
    dy_real: u64,
) -> ArbResult<u64> {
    let ratio = get_ratio(model, x_real, y_real)?;
    let x = real_to_table(x_real, model.multiplier, ratio)?;
    let y = real_to_table(y_real, model.multiplier, ratio)?;
    let dy = real_to_table(dy_real, model.multiplier, ratio)?;
    let (p, x2, less_trade) = data_by_y(model, y, dy, false)?;
    if less_trade {
        // SDK: dxReal = dyReal * p / multiplier (already real-space).
        return u64::try_from(U256::from(dy_real) * U256::from(p) / U256::from(model.multiplier))
            .map_err(|_| math_err("less-trade dx exceeds u64"));
    }
    let dx_table = x
        .checked_sub(x2)
        .ok_or_else(|| math_err("dx table underflow"))?;
    table_to_real(dx_table, model.multiplier, ratio)
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// Adapter for the Raydium Stable AMM program. See crate docs for scope.
#[derive(Debug, Clone)]
pub struct StableAdapter {
    program_id: Pubkey,
    authority: Pubkey,
    max_slot_skew: u64,
}

struct QuoteContext {
    state: AmmInfoState,
    model: ModelDataState,
    coin_reserve: u64,
    pc_reserve: u64,
}

impl StableAdapter {
    /// Mainnet Raydium Stable AMM program id used by default.
    pub const DEFAULT_PROGRAM_ID: Pubkey = STABLE_PROGRAM_ID;

    /// Creates an adapter for `program_id`, deriving its amm-authority PDA.
    pub fn new(program_id: Pubkey, max_slot_skew: u64) -> Self {
        let (authority, _) = Pubkey::find_program_address(&[AUTHORITY_SEED], &program_id);
        Self {
            program_id,
            authority,
            max_slot_skew,
        }
    }

    /// Default mainnet adapter.
    pub fn mainnet(max_slot_skew: u64) -> Self {
        Self::new(Self::DEFAULT_PROGRAM_ID, max_slot_skew)
    }

    /// Decode and validate a raw Stable `AmmInfo` account snapshot.
    pub fn decode_pool_snapshot(&self, snap: &AccountSnapshot) -> ArbResult<AmmInfoState> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        decode_amm_info(&snap.data)
    }

    fn decode_model_snapshot(&self, snap: &AccountSnapshot) -> ArbResult<ModelDataState> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        decode_model_data(&snap.data)
    }

    fn load_classic_mint(&self, mint: &Pubkey, view: &SnapshotView) -> ArbResult<()> {
        let snap = view.require(mint)?;
        if snap.owner != SPL_TOKEN_PROGRAM_ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by {} (Token-2022 or unknown); Stable adapter quotes classic SPL mints only",
                snap.owner
            ))));
        }
        match snap.data.get(45) {
            Some(&1) => Ok(()),
            _ => Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is not initialized"
            )))),
        }
    }

    fn load_quote_context(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<QuoteContext> {
        view.coherent(self.max_slot_skew)?;
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if state.coin_vault_mint == state.pc_vault_mint {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: coin and pc mints are identical"
            )));
        }
        self.load_classic_mint(&state.coin_vault_mint, view)?;
        self.load_classic_mint(&state.pc_vault_mint, view)?;
        let coin_vault_amount = token_account_amount(
            view.require(&state.coin_vault)?,
            &state.coin_vault_mint,
            "coin vault",
        )?;
        let pc_vault_amount = token_account_amount(
            view.require(&state.pc_vault)?,
            &state.pc_vault_mint,
            "pc vault",
        )?;
        let coin_reserve = coin_vault_amount
            .checked_sub(state.need_take_pnl_coin)
            .ok_or_else(|| {
                ArbError::Protocol(format!("pool {pool}: coin vault below accrued PnL"))
            })?;
        let pc_reserve = pc_vault_amount
            .checked_sub(state.need_take_pnl_pc)
            .ok_or_else(|| {
                ArbError::Protocol(format!("pool {pool}: pc vault below accrued PnL"))
            })?;
        let model = self.decode_model_snapshot(view.require(&state.model_data_key)?)?;
        Ok(QuoteContext {
            state,
            model,
            coin_reserve,
            pc_reserve,
        })
    }

    fn required_account_list(pool: &Pubkey, state: &AmmInfoState) -> Vec<Pubkey> {
        vec![
            *pool,
            state.coin_vault_mint,
            state.pc_vault_mint,
            state.coin_vault,
            state.pc_vault,
            state.model_data_key,
        ]
    }
}

impl DexAdapter for StableAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn verification_status(&self) -> AdapterVerificationStatus {
        VERIFICATION_STATUS
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        // Lookup-table piecewise-linear curve: no rational segment model.
        PoolMechanism::Unknown
    }

    fn swap_boundary_capacities_into(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        BoundaryFill::unsupported_only()
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        Ok(TokenPair {
            x: state.coin_vault_mint,
            y: state.pc_vault_mint,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if state.coin_vault_mint != *mint && state.pc_vault_mint != *mint {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is neither coin nor pc mint"
            )));
        }
        let snap = view.require(mint)?;
        if snap.owner != SPL_TOKEN_PROGRAM_ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by {}; Stable adapter requires classic SPL mints",
                snap.owner
            ))));
        }
        Ok(MintIdentity {
            token_program: snap.owner,
            decimals: spl_mint_decimals(&snap.data)?,
        })
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let state = self.decode_pool_snapshot(bootstrap.require(pool)?)?;
        Ok(DiscoveredKeys {
            required: Self::required_account_list(pool, &state),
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
        let ctx = self.load_quote_context(pool, view)?;
        let state = &ctx.state;
        let (in_reserve, out_reserve) = if swap_for_y.0 {
            (ctx.coin_reserve, ctx.pc_reserve)
        } else {
            (ctx.pc_reserve, ctx.coin_reserve)
        };
        let input_mint = if swap_for_y.0 {
            state.coin_vault_mint
        } else {
            state.pc_vault_mint
        };
        if in_reserve == 0 || out_reserve == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: Stable AMM reserve is zero (in {in_reserve}, out {out_reserve})"
            ))));
        }
        // Gross swap fee on input (AMM-lineage processor convention):
        // ceil(amount_in * swap_fee_num / swap_fee_den).
        let prod = U256::from(amount_in) * U256::from(state.swap_fee_numerator);
        let den = U256::from(state.swap_fee_denominator);
        let fee_gross_u = prod.div_ceil(den);
        let fee_gross = u64::try_from(fee_gross_u)
            .map_err(|_| ArbError::Protocol("Stable AMM fee exceeds u64".into()))?;
        let after_fee = amount_in
            .checked_sub(fee_gross)
            .ok_or_else(|| ArbError::Protocol("Stable AMM fee exceeds input".into()))?;
        if after_fee == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(
                "Stable AMM input fully consumed by fee".into(),
            )));
        }
        let amount_out = if swap_for_y.0 {
            dy_by_dx_base_in(&ctx.model, ctx.coin_reserve, ctx.pc_reserve, after_fee)?
        } else {
            dx_by_dy_base_in(&ctx.model, ctx.coin_reserve, ctx.pc_reserve, after_fee)?
        };
        if amount_out == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: swap rounds to zero output"
            ))));
        }
        if amount_out >= out_reserve {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: Stable AMM out amount {amount_out} reaches reserve {out_reserve}"
            ))));
        }
        let protocol_fee = u64::try_from(
            U256::from(fee_gross) * U256::from(state.pnl_numerator)
                / U256::from(state.pnl_denominator),
        )
        .map_err(|_| ArbError::Protocol("Stable AMM protocol fee exceeds u64".into()))?;
        let lp_fee = fee_gross
            .checked_sub(protocol_fee)
            .ok_or_else(|| ArbError::Protocol("Stable AMM fee split underflow".into()))?;

        let execution_price_x64 =
            arb_math::mul_div_floor(u128::from(amount_out), 1u128 << 64, u128::from(amount_in))
                .ok();
        let spot_price_x64 =
            arb_math::mul_div_floor(u128::from(out_reserve), 1u128 << 64, u128::from(in_reserve))
                .ok();
        // Exclude swap fee (`after_fee`) when measuring price impact against spot.
        let curve_execution_price_x64 =
            arb_math::mul_div_floor(u128::from(amount_out), 1u128 << 64, u128::from(after_fee))
                .ok();
        let price_impact_bps =
            curve_execution_price_x64
                .zip(spot_price_x64)
                .and_then(|(curve_exec, spot)| {
                    arb_math::price_impact_bps_from_prices(curve_exec, spot)
                });
        if price_impact_bps.is_none() || execution_price_x64.is_none() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: Stable AMM quote could not measure execution price or impact"
            ))));
        }
        let required_accounts = Self::required_account_list(pool, state);
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee: lp_fee,
            fee_mint: input_mint,
            protocol_fee,
            creator_fee: 0,
            creator_fee_mint: input_mint,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn depth_profile(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        // The lookup table bounds executable size; a reserves-ratio depth
        // would overstate it. Fail closed (exact quotes still size).
        None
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
        let (authority, bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &self.program_id);
        if authority != self.authority || u64::from(bump) != state.nonce {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: Stable AMM authority/nonce mismatch (bump {bump} != nonce {})",
                state.nonce
            )));
        }
        // 9-account post-2026-06-22 layout:
        // token, amm, authority, coin vault, pc vault, model data,
        // user source, user destination, user signer.
        let accounts = vec![
            AccountMeta::new_readonly(SPL_TOKEN_PROGRAM_ID, false),
            AccountMeta::new(*pool, false),
            AccountMeta::new_readonly(authority, false),
            AccountMeta::new(state.coin_vault, false),
            AccountMeta::new(state.pc_vault, false),
            AccountMeta::new_readonly(state.model_data_key, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new_readonly(*user, true),
        ];
        let mut data = Vec::with_capacity(1 + 16);
        data.push(SWAP_BASE_IN_TAG);
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::collections::HashMap;
    use std::sync::Arc;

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

    fn put_pubkey(data: &mut [u8], offset: usize, k: &Pubkey) {
        data[offset..offset + 32].copy_from_slice(k.as_ref());
    }

    #[allow(clippy::too_many_arguments)]
    fn amm_bytes(
        coin_mint: &Pubkey,
        pc_mint: &Pubkey,
        coin_vault: &Pubkey,
        pc_vault: &Pubkey,
        model_key: &Pubkey,
        nonce: u64,
        need_coin: u64,
        need_pc: u64,
    ) -> Vec<u8> {
        let mut data = vec![0u8; AMM_INFO_LEN];
        put_u64(&mut data, 0, 0); // accountType
        put_u64(&mut data, 8, 3); // status (live bitmask value)
        put_u64(&mut data, 16, nonce);
        put_u64(&mut data, 160, 4); // minSeparate 4/10000
        put_u64(&mut data, 168, 10_000);
        put_u64(&mut data, 176, 0); // trade fee 0
        put_u64(&mut data, 184, 10_000);
        put_u64(&mut data, 192, 12); // pnl 12/100
        put_u64(&mut data, 200, 100);
        put_u64(&mut data, 208, 2); // swap fee 2/10000
        put_u64(&mut data, 216, 10_000);
        put_u64(&mut data, 224, need_coin);
        put_u64(&mut data, 232, need_pc);
        put_pubkey(&mut data, 368, coin_vault);
        put_pubkey(&mut data, 400, pc_vault);
        put_pubkey(&mut data, 432, coin_mint);
        put_pubkey(&mut data, 464, pc_mint);
        put_pubkey(&mut data, 528, model_key);
        data
    }

    fn model_bytes(elements: &[(u64, u64, u64)]) -> Vec<u8> {
        let mut data = vec![0u8; MODEL_HEADER_LEN + elements.len() * DATA_ELEMENT_LEN];
        put_u64(&mut data, 0, 2);
        put_u64(&mut data, 8, 1);
        put_u64(&mut data, 16, 1_000_000);
        put_u64(&mut data, 24, elements.len() as u64);
        for (i, (x, y, p)) in elements.iter().enumerate() {
            let off = MODEL_HEADER_LEN + i * DATA_ELEMENT_LEN;
            put_u64(&mut data, off, *x);
            put_u64(&mut data, off + 8, *y);
            put_u64(&mut data, off + 16, *p);
        }
        data
    }

    fn token_account_bytes(mint: &Pubkey, amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        put_pubkey(&mut data, 0, mint);
        put_u64(&mut data, 64, amount);
        data
    }

    fn mint_bytes() -> Vec<u8> {
        let mut data = vec![0u8; 82];
        put_u64(&mut data, 36, 1_000_000_000_000);
        data[44] = 6;
        data[45] = 1;
        data
    }

    fn table() -> [(u64, u64, u64); 5] {
        [
            (400_000, 1_600_000, 250_000),
            (600_000, 1_400_000, 428_571),
            (800_000, 1_200_000, 666_667),
            (1_000_000, 1_000_000, 1_000_000),
            (1_200_000, 800_000, 1_500_000),
        ]
    }

    struct Fixture {
        adapter: StableAdapter,
        pool: Pubkey,
        coin: Pubkey,
        pc: Pubkey,
        entries: Vec<(Pubkey, AccountSnapshot)>,
    }

    fn fixture() -> Fixture {
        let adapter = StableAdapter::mainnet(0);
        let (_, bump) = Pubkey::find_program_address(&[AUTHORITY_SEED], &STABLE_PROGRAM_ID);
        let pool = Pubkey::new_unique();
        let coin = Pubkey::new_unique();
        let pc = Pubkey::new_unique();
        let coin_vault = Pubkey::new_unique();
        let pc_vault = Pubkey::new_unique();
        let model_key = Pubkey::new_unique();
        let entries = vec![
            snap(
                pool,
                STABLE_PROGRAM_ID,
                amm_bytes(
                    &coin,
                    &pc,
                    &coin_vault,
                    &pc_vault,
                    &model_key,
                    u64::from(bump),
                    10_000,
                    20_000,
                ),
            ),
            snap(coin, SPL_TOKEN_PROGRAM_ID, mint_bytes()),
            snap(pc, SPL_TOKEN_PROGRAM_ID, mint_bytes()),
            snap(
                coin_vault,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&coin, 810_000),
            ),
            snap(
                pc_vault,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&pc, 1_220_000),
            ),
            snap(model_key, STABLE_PROGRAM_ID, model_bytes(&table())),
        ];
        Fixture {
            adapter,
            pool,
            coin,
            pc,
            entries,
        }
    }

    fn view_of(entries: Vec<(Pubkey, AccountSnapshot)>) -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 0,
                unix_timestamp: 1_700_000_000,
            },
            entries.into_iter().collect::<HashMap<_, _>>(),
        )
    }

    #[test]
    fn decode_offsets_match_live_mainnet_layout() {
        let coin = Pubkey::new_unique();
        let pc = Pubkey::new_unique();
        let coin_vault = Pubkey::new_unique();
        let pc_vault = Pubkey::new_unique();
        let model_key = Pubkey::new_unique();
        let data = amm_bytes(
            &coin,
            &pc,
            &coin_vault,
            &pc_vault,
            &model_key,
            255,
            10_000,
            20_000,
        );
        let state = decode_amm_info(&data).unwrap();
        assert_eq!(state.coin_vault_mint, coin);
        assert_eq!(state.pc_vault_mint, pc);
        assert_eq!(state.model_data_key, model_key);
        assert_eq!(state.swap_fee_numerator, 2);
        assert_eq!(state.swap_fee_denominator, 10_000);
        assert_eq!(state.pnl_numerator, 12);
        assert_eq!(state.need_take_pnl_coin, 10_000);
        assert_eq!(state.need_take_pnl_pc, 20_000);
        assert!(decode_amm_info(&data[..1231]).is_err());
    }

    #[test]
    fn model_decode_validates_sort_and_count() {
        let model = decode_model_data(&model_bytes(&table())).unwrap();
        assert_eq!(model.multiplier, 1_000_000);
        assert_eq!(model.elements.len(), 5);
        let mut bad = table();
        bad.swap(0, 1);
        assert!(decode_model_data(&model_bytes(&bad)).is_err());
    }

    #[test]
    fn quote_both_directions_invariants() {
        let fx = fixture();
        let view = view_of(fx.entries.clone());
        let q1 = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect("coin->pc");
        assert_eq!(q1.consumed_input, 10_000);
        assert!(q1.amount_out > 0);
        // fee = ceil(10000*2/10000) = 2 (all LP; protocol floor(2*12/100)=0)
        assert_eq!(q1.fee + q1.protocol_fee, 2);
        assert_eq!(q1.protocol_fee, 0);
        assert_eq!(q1.fee, 2);
        assert_eq!(q1.fee_mint, fx.coin);
        q1.validate_exact_in(10_000, &fx.coin, &fx.pc, SwapForY::X_TO_Y)
            .unwrap();

        let q2 = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::Y_TO_X)
            .expect("pc->coin");
        assert_eq!(q2.consumed_input, 10_000);
        assert!(q2.amount_out > 0);
        assert_eq!(q2.fee_mint, fx.pc);
        q2.validate_exact_in(10_000, &fx.pc, &fx.coin, SwapForY::Y_TO_X)
            .unwrap();
        println!(
            "STABLE_FIXTURE coin2pc={} pc2coin={}",
            q1.amount_out, q2.amount_out
        );
    }

    #[test]
    fn oversized_input_outside_table_rejects() {
        let fx = fixture();
        let view = view_of(fx.entries);
        assert!(fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 500_000_000, SwapForY::X_TO_Y)
            .is_err());
    }

    #[test]
    fn build_swap_base_in_9_account_layout() {
        let fx = fixture();
        let view = view_of(fx.entries.clone());
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .unwrap();
        let user = Pubkey::new_unique();
        let user_token_in = Pubkey::new_unique();
        let user_token_out = Pubkey::new_unique();
        let ix = fx
            .adapter
            .build_swap_instruction(
                &fx.pool,
                &view,
                &quote,
                1,
                &user,
                &user_token_in,
                &user_token_out,
            )
            .expect("swap ix");
        assert_eq!(ix.program_id, STABLE_PROGRAM_ID);
        // Post-2026-06-22 9-account layout (no OpenBook/Serum accounts):
        // 0 spl_token, 1 amm (W), 2 amm_authority, 3 amm_coin_vault (W),
        // 4 amm_pc_vault (W), 5 model_data_account, 6 user_source (W),
        // 7 user_destination (W), 8 user_source_owner (S).
        // Source: `main-knowledge/knowledge/raydium/products/stable/
        // instructions.md` SwapBaseIn table; live-verified 2026-12-27
        // against mainnet-beta swaps on Stable pool
        // `9DTY3rv8xRa3CnoPoWJCMcQUSY7kUHZAoFKNsBhx8DDz` (sigs
        // `5rcvhbdz…`, `9MCmAhbW…`, `53RLnxCu…`), which carry exactly
        // these 9 accounts and 17-byte data `0x09 || amount_in || min_out`.
        assert_eq!(ix.accounts.len(), 9);
        let expected_keys = [
            SPL_TOKEN_PROGRAM_ID,
            fx.pool,
            fx.adapter.authority,
            fx.entries[3].0,
            fx.entries[4].0,
            fx.entries[5].0,
            user_token_in,
            user_token_out,
            user,
        ];
        let expected_writable = [false, true, false, true, true, false, true, true, false];
        for (i, meta) in ix.accounts.iter().enumerate() {
            assert_eq!(meta.pubkey, expected_keys[i], "account {i}");
            assert_eq!(meta.is_writable, expected_writable[i], "writable {i}");
            assert_eq!(meta.is_signer, i == 8, "signer {i}");
        }
        // Legacy u8 tag 9, NOT the Anchor discriminator
        // `sha256("global:swap_base_in")[0..8]` (`2aec48a2f2182754`):
        // the Stable program is a non-Anchor AMM-program lineage and
        // live swaps use the 0x09 tag (see above).
        assert_eq!(ix.data.len(), 17);
        assert_eq!(ix.data[0], SWAP_BASE_IN_TAG);
        assert_eq!(
            u64::from_le_bytes(ix.data[1..9].try_into().unwrap()),
            10_000
        );
        assert_eq!(u64::from_le_bytes(ix.data[9..17].try_into().unwrap()), 1);
    }
}
