#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Pump.fun bonding-curve adapter.
//!
//! Quote math follows the current Pump public IDL and fee-program docs: the
//! required FeeConfig PDA supplies dynamic market-cap fee tiers, configurable
//! creator fees are bounded by Global, and buy/sell use exact integer rounding.
//! Sell uses the same virtual-reserve constant-product curve, then deducts
//! protocol and creator fees with the documented ceiling. Mayhem, cashback,
//! holder-reward, completed, and non-SOL-quoted curves are rejected.
//! Token-2022 transfer fees on the Pump mint are decoded from the mint's
//! `TransferFeeConfig` at the snapshot clock epoch and netted exactly like
//! the Raydium adapters (ceiling-rounded, `maximum_fee`-capped): the sell
//! curve consumes the input net of its transfer fee and the buyer receives
//! the buy output net of its transfer fee. The WSOL side is classic SPL
//! Token, whose transfer fee is known to be zero. A present-but-undecodable
//! `TransferFeeConfig` (or malformed mint TLV) rejects the quote instead of
//! silently quoting a zero fee.
//! Swap instructions follow the official `buyExactSolIn` and `sell` account
//! lists from the same pinned IDL.

use arb_errors::{ArbError, ArbResult, DecodeError};
use arb_protocol_interface::{
    DexAdapter, DiscoveredKeys, MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

/// Deployed Pump.fun program.
pub const PUMP_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P");
/// Wrapped SOL mint used by SOL-quoted bonding curves.
pub const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

/// `BondingCurve` account discriminator (IDL `discriminator` for the
/// `BondingCurve` account type). Public so scanner discovery can build
/// the discriminator memcmp GPA filter without duplicating the bytes.
pub const BONDING_CURVE_DISC: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];
const GLOBAL_DISC: [u8; 8] = [167, 232, 232, 177, 200, 108, 114, 127];
const BONDING_CURVE_SEED: &[u8] = b"bonding-curve";
const GLOBAL_SEED: &[u8] = b"global";
const FEE_DENOM: u64 = 10_000;
/// spl-token-2022 `ExtensionType::TransferFeeConfig` discriminant
/// (`#[repr(u16)]`, sequential from `Uninitialized = 0`). This crate does
/// not depend on spl-token-2022, so the packed TLV layout is decoded
/// manually (mirroring the scanner's Stage-0 mint hygiene parser).
const EXT_TRANSFER_FEE_CONFIG: u16 = 1;
/// Exact packed length of `TransferFeeConfig`: two 32-byte optional
/// authorities + withheld `u64` + two 18-byte `TransferFee` records
/// (`epoch: u64, maximum_fee: u64, basis_points: u16`). Upstream
/// `get_extension` requires exactly this length, so any other stored
/// length is present-but-undecodable and rejects.
const TRANSFER_FEE_CONFIG_LEN: usize = 108;
/// StateWithExtensions mint header: 82-byte base mint padded to 165 bytes
/// plus the one-byte `AccountType::Mint`, where TLV entries begin.
const MINT_EXTENSIONS_OFFSET: usize = 166;
/// Current documented `BondingCurve` length including discriminator.
/// Public so scanner discovery can build the exact data-size GPA filter.
pub const BONDING_CURVE_LEN: usize = 206;
/// Current documented `Global` length including discriminator.
const GLOBAL_LEN: usize = 1104;
const FEE_CONFIG_DISC: [u8; 8] = [143, 52, 146, 187, 219, 123, 76, 155];
const MAX_FEE_TIERS: usize = 64;

const BUY_EXACT_SOL_IN_IX: [u8; 8] = [56, 252, 116, 8, 158, 223, 205, 95];
const SELL_IX: [u8; 8] = [51, 230, 133, 164, 1, 127, 131, 173];
const SYSTEM_PROGRAM: Pubkey = Pubkey::from_str_const("11111111111111111111111111111111");
const ASSOCIATED_TOKEN_PROGRAM: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const FEE_PROGRAM: Pubkey = Pubkey::from_str_const("pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ");
const FEE_CONFIG_SEED_KEY: [u8; 32] = [
    1, 86, 224, 246, 147, 102, 90, 207, 68, 219, 21, 104, 191, 23, 91, 170, 81, 137, 203, 151, 245,
    210, 255, 59, 101, 93, 43, 182, 253, 109, 24, 176,
];

/// Restricted SOL-quoted Pump bonding-curve adapter using the current public IDL.
/// Fee selection, creator overrides and buy instruction bytes follow the live IDL.
#[derive(Debug, Clone, Copy)]
pub struct PumpFunAdapter {
    program_id: Pubkey,
    max_slot_skew: u64,
}

impl PumpFunAdapter {
    /// Creates a mainnet Pump bonding-curve adapter with the given
    /// snapshot slot-skew cap.
    pub fn new(max_slot_skew: u64) -> Self {
        Self {
            program_id: PUMP_PROGRAM_ID,
            max_slot_skew,
        }
    }

    /// Creates an adapter with a zero max snapshot slot-skew cap.
    pub fn incomplete() -> Self {
        Self::new(0)
    }

    fn global_pda(&self) -> Pubkey {
        Pubkey::find_program_address(&[GLOBAL_SEED], &self.program_id).0
    }

    /// Bonding-curve PDA for a token mint (seeds `["bonding-curve", mint]`
    /// under the Pump program). Public so scanner discovery can verify a
    /// resolved token mint against a discovered curve account key; the
    /// mint itself is not stored in the `BondingCurve` account body.
    pub fn curve_pda(&self, mint: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[BONDING_CURVE_SEED, mint.as_ref()], &self.program_id).0
    }

    fn fee_config_pda(&self) -> Pubkey {
        Pubkey::find_program_address(&[b"fee_config", &FEE_CONFIG_SEED_KEY], &FEE_PROGRAM).0
    }
}

/// Decoded Pump `BondingCurve` account body (206 bytes including the
/// 8-byte discriminator). Public so scanner discovery can validate GPA
/// rows and read the reserve/quote fields it needs; decoding remains
/// owned by this crate via [`decode_curve`]. The token mint is NOT part
/// of this body — it exists only as the curve PDA preimage (see
/// [`PumpFunAdapter::curve_pda`]).
#[derive(Debug, Clone, Copy)]
pub struct BondingCurve {
    /// Virtual token reserves (u64 at offset 8).
    pub virtual_token_reserves: u64,
    /// Virtual quote reserves (u64 at offset 16).
    pub virtual_quote_reserves: u64,
    /// Total token supply recorded on the curve (u64 at offset 40).
    pub token_total_supply: u64,
    /// Creator fee in basis points (u64 at offset 115).
    pub creator_fee_bps: u64,
    /// Graduation flag: complete curves no longer quote on the curve.
    pub complete: bool,
    /// Mayhem-mode coin flag (unsupported by this adapter).
    pub is_mayhem_mode: bool,
    /// Cashback-coin flag (unsupported by this adapter).
    pub is_cashback_coin: bool,
    /// Quote mint (pubkey at offset 83); default/WSOL for SOL-quoted curves.
    pub quote_mint: Pubkey,
    /// Creator pubkey (pubkey at offset 49).
    pub creator: Pubkey,
    /// Holder-reward flag (unsupported by this adapter).
    pub is_holder_reward: bool,
    /// Slot at which the curve was created (u64 at offset 166).
    pub created_at_slot: u64,
}

#[derive(Debug, Clone, Copy)]
struct GlobalState {
    fee_recipient: Pubkey,
    fee_basis_points: u64,
    creator_fee_basis_points: u64,
    // Only live configuration fields used by the supported instruction path.
    creator_fee_configurable: bool,
    max_configurable_creator_fee_bps: u64,
    block0_tax_bps: u64,
}

fn read_u64(data: &[u8], offset: usize) -> ArbResult<u64> {
    let bytes = data.get(offset..offset + 8).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 8,
            got: data.len(),
        })
    })?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 8,
            got: data.len(),
        })
    })?))
}

fn read_u16(data: &[u8], offset: usize) -> ArbResult<u16> {
    let bytes = data.get(offset..offset + 2).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 2,
            got: data.len(),
        })
    })?;
    Ok(u16::from_le_bytes(bytes.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 2,
            got: data.len(),
        })
    })?))
}

fn read_pubkey(data: &[u8], offset: usize) -> ArbResult<Pubkey> {
    let bytes = data.get(offset..offset + 32).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 32,
            got: data.len(),
        })
    })?;
    let mut key = [0u8; 32];
    key.copy_from_slice(bytes);
    Ok(Pubkey::new_from_array(key))
}

// NOTE (verified live 2026-12-27, read-only RPC): `BondingCurve`
// (pump.fun program 6EF8..., len 206) stores `virtual_quote_reserves`
// as u64 at offset 16 — two live curves read 1_575_322_556 and
// 30_008_141_754 lamports there, with plausible u64 neighbours.
// This is NOT the PumpSwap AMM `Pool` (program pAMMBay...), whose
// virtual reserves are signed i128 at a different offset; do not
// conflate the two layouts.
/// Decode and validate one `BondingCurve` account snapshot: owner must
/// equal `program_id`, data must be at least [`BONDING_CURVE_LEN`] bytes,
/// and the first eight bytes must equal [`BONDING_CURVE_DISC`]. Public so
/// scanner discovery can validate GPA rows before admitting a curve to
/// inventory; the decode layout itself is unchanged and crate-owned.
pub fn decode_curve(snap: &AccountSnapshot, program_id: &Pubkey) -> ArbResult<BondingCurve> {
    if snap.owner != *program_id {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: program_id.to_string(),
            actual: snap.owner.to_string(),
        }));
    }
    if snap.data.len() < BONDING_CURVE_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: BONDING_CURVE_LEN,
            got: snap.data.len(),
        }));
    }
    if snap.data.get(..8) != Some(&BONDING_CURVE_DISC) {
        return Err(ArbError::Decode(DecodeError::Discriminator {
            expected: BONDING_CURVE_DISC,
            actual: snap.data.iter().take(8).copied().collect(),
        }));
    }
    Ok(BondingCurve {
        virtual_token_reserves: read_u64(&snap.data, 8)?,
        virtual_quote_reserves: read_u64(&snap.data, 16)?,
        token_total_supply: read_u64(&snap.data, 40)?,
        creator_fee_bps: read_u64(&snap.data, 115)?,
        complete: snap.data[48] != 0,
        is_mayhem_mode: snap.data[81] != 0,
        is_cashback_coin: snap.data[82] != 0,
        quote_mint: read_pubkey(&snap.data, 83)?,
        creator: read_pubkey(&snap.data, 49)?,
        is_holder_reward: snap.data[124] != 0,
        created_at_slot: read_u64(&snap.data, 166)?,
    })
}

fn decode_global(snap: &AccountSnapshot, program_id: &Pubkey) -> ArbResult<GlobalState> {
    if snap.owner != *program_id {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: program_id.to_string(),
            actual: snap.owner.to_string(),
        }));
    }
    if snap.data.len() < GLOBAL_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: GLOBAL_LEN,
            got: snap.data.len(),
        }));
    }
    if snap.data.get(..8) != Some(&GLOBAL_DISC) {
        return Err(ArbError::Decode(DecodeError::Discriminator {
            expected: GLOBAL_DISC,
            actual: snap.data.iter().take(8).copied().collect(),
        }));
    }
    Ok(GlobalState {
        fee_recipient: read_pubkey(&snap.data, 41)?,
        fee_basis_points: read_u64(&snap.data, 105)?,
        creator_fee_basis_points: read_u64(&snap.data, 154)?,
        creator_fee_configurable: snap.data[1045] != 0,
        max_configurable_creator_fee_bps: read_u64(&snap.data, 1046)?,
        block0_tax_bps: read_u64(&snap.data, 1096)?,
    })
}

#[derive(Debug, Clone, Copy)]
struct PumpFeeTier {
    market_cap_threshold: u128,
    protocol_fee_bps: u64,
    creator_fee_bps: u64,
}

#[derive(Debug, Clone)]
struct PumpFeeConfig {
    fee_tiers: Vec<PumpFeeTier>,
}

fn read_u32(data: &[u8], offset: usize) -> ArbResult<u32> {
    let bytes = data.get(offset..offset + 4).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 4,
            got: data.len(),
        })
    })?;
    Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 4,
            got: data.len(),
        })
    })?))
}

fn read_u128(data: &[u8], offset: usize) -> ArbResult<u128> {
    let bytes = data.get(offset..offset + 16).ok_or_else(|| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 16,
            got: data.len(),
        })
    })?;
    Ok(u128::from_le_bytes(bytes.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 16,
            got: data.len(),
        })
    })?))
}

/// Decode the fee-program account using the published FeeConfig layout:
/// discriminator, bump, admin, flat fees, dynamic fee tiers, stable tiers,
/// and exotic flat fees. Current buyExactSolIn/sell instructions require this
/// account, so missing or malformed FeeConfig state always rejects the quote.
fn decode_fee_config(snap: &AccountSnapshot) -> ArbResult<PumpFeeConfig> {
    if snap.owner != FEE_PROGRAM {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: FEE_PROGRAM.to_string(),
            actual: snap.owner.to_string(),
        }));
    }
    if snap.data.get(..8) != Some(&FEE_CONFIG_DISC) {
        return Err(ArbError::Decode(DecodeError::Discriminator {
            expected: FEE_CONFIG_DISC,
            actual: snap.data.iter().take(8).copied().collect(),
        }));
    }
    // bump + admin + flatFees precede the Borsh Vec<FeeTier>.
    let mut offset = 65usize;
    let count = usize::try_from(read_u32(&snap.data, offset)?)
        .map_err(|_| ArbError::Protocol("pump fee tier count exceeds usize".into()))?;
    offset += 4;
    if count == 0 || count > MAX_FEE_TIERS {
        return Err(ArbError::Protocol(format!(
            "pump fee config has invalid tier count {count}"
        )));
    }
    let mut fee_tiers = Vec::with_capacity(count);
    for _ in 0..count {
        let market_cap_threshold = read_u128(&snap.data, offset)?;
        let lp_fee_bps = read_u64(&snap.data, offset + 16)?;
        let protocol_fee_bps = read_u64(&snap.data, offset + 24)?;
        let creator_fee_bps = read_u64(&snap.data, offset + 32)?;
        let total = lp_fee_bps
            .checked_add(protocol_fee_bps)
            .and_then(|value| value.checked_add(creator_fee_bps))
            .ok_or_else(|| ArbError::Protocol("pump fee tier bps overflow".into()))?;
        if total > FEE_DENOM {
            return Err(ArbError::Protocol(format!(
                "pump fee tier total {total} bps exceeds 10000"
            )));
        }
        if fee_tiers.last().is_some_and(|previous: &PumpFeeTier| {
            previous.market_cap_threshold > market_cap_threshold
        }) {
            return Err(ArbError::Protocol(
                "pump fee tiers are not sorted by market-cap threshold".into(),
            ));
        }
        fee_tiers.push(PumpFeeTier {
            market_cap_threshold,
            protocol_fee_bps,
            creator_fee_bps,
        });
        offset = offset
            .checked_add(40)
            .ok_or_else(|| ArbError::Protocol("pump fee config offset overflow".into()))?;
    }
    // Validate the following stable-fee vector and trailing exotic fees too;
    // a truncated layout must not be accepted as a valid dynamic schedule.
    let stable_count = usize::try_from(read_u32(&snap.data, offset)?)
        .map_err(|_| ArbError::Protocol("pump stable fee tier count exceeds usize".into()))?;
    if stable_count > MAX_FEE_TIERS {
        return Err(ArbError::Protocol(format!(
            "pump fee config has invalid stable tier count {stable_count}"
        )));
    }
    offset = offset
        .checked_add(4)
        .and_then(|value| value.checked_add(stable_count.checked_mul(40)?))
        .ok_or_else(|| ArbError::Protocol("pump stable fee config offset overflow".into()))?;
    if snap.data.len() < offset.saturating_add(24) {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: offset.saturating_add(24),
            got: snap.data.len(),
        }));
    }
    Ok(PumpFeeConfig { fee_tiers })
}

fn pump_fee_bps(
    curve: &BondingCurve,
    global: &GlobalState,
    fee_config: Option<&PumpFeeConfig>,
) -> ArbResult<(u64, u64)> {
    if curve.virtual_token_reserves == 0 {
        return Err(ArbError::Protocol(
            "pump market cap cannot be computed with zero virtual token reserves".into(),
        ));
    }
    if curve.token_total_supply == 0 {
        return Err(ArbError::Protocol(
            "pump fee tier market cap cannot use zero token supply".into(),
        ));
    }
    let creator_exists = curve.creator != Pubkey::default();
    let (protocol_fee_bps, scheduled_creator_fee_bps) = if let Some(config) = fee_config {
        let market_cap = u128::from(curve.virtual_quote_reserves)
            .checked_mul(u128::from(curve.token_total_supply))
            .ok_or_else(|| ArbError::Protocol("pump market-cap multiplication overflow".into()))?
            / u128::from(curve.virtual_token_reserves);
        let first = config
            .fee_tiers
            .first()
            .ok_or_else(|| ArbError::Protocol("pump fee config has no fee tiers".into()))?;
        let selected = if market_cap < first.market_cap_threshold {
            first
        } else {
            config
                .fee_tiers
                .iter()
                .rev()
                .find(|tier| market_cap >= tier.market_cap_threshold)
                .unwrap_or(first)
        };
        (selected.protocol_fee_bps, selected.creator_fee_bps)
    } else {
        (global.fee_basis_points, global.creator_fee_basis_points)
    };
    let scheduled_creator_fee_bps = if creator_exists {
        scheduled_creator_fee_bps
    } else {
        0
    };
    let creator_fee_bps =
        if creator_exists && global.creator_fee_configurable && curve.creator_fee_bps > 0 {
            if curve.creator_fee_bps > global.max_configurable_creator_fee_bps {
                return Err(ArbError::Protocol(format!(
                    "pump creator fee {} bps exceeds configured maximum {}",
                    curve.creator_fee_bps, global.max_configurable_creator_fee_bps
                )));
            }
            curve.creator_fee_bps
        } else {
            scheduled_creator_fee_bps
        };
    Ok((protocol_fee_bps, creator_fee_bps))
}

/// Ceiling fee in basis points using checked wide arithmetic.
fn ceil_fee(amount: u64, bps: u64) -> ArbResult<u64> {
    if bps > FEE_DENOM {
        return Err(ArbError::Protocol(format!(
            "pump fee bps {bps} exceeds denominator {FEE_DENOM}"
        )));
    }
    let numerator = u128::from(amount)
        .checked_mul(u128::from(bps))
        .ok_or_else(|| ArbError::Protocol("pump fee multiplication overflow".into()))?;
    let fee = numerator
        .checked_add(u128::from(FEE_DENOM - 1))
        .ok_or_else(|| ArbError::Protocol("pump fee rounding overflow".into()))?
        / u128::from(FEE_DENOM);
    u64::try_from(fee).map_err(|_| ArbError::Protocol("pump fee exceeds u64".into()))
}

/// Active epoch transfer-fee schedule of a mint snapshot:
/// `(transfer_fee_basis_points, maximum_fee)` in effect at `epoch`,
/// mirroring upstream spl-token-2022 `TransferFeeConfig::get_epoch_fee`
/// (the newer fee applies from its epoch onward, the older fee before it).
/// `None` is a *known* zero fee: classic SPL Token mints (which carry no
/// extensions) and Token-2022 mints with no `TransferFeeConfig` TLV entry
/// (including the bare 82-byte base layout). The epoch always comes from
/// the snapshot clock (`view.clock.epoch`), the same source the Raydium
/// adapters use, so it is never unavailable here. A present-but-undecodable
/// config, a duplicated config entry, or a malformed TLV walk rejects
/// instead of substituting a zero fee.
fn transfer_fee_schedule(
    mint_snapshot: &AccountSnapshot,
    epoch: u64,
) -> ArbResult<Option<(u16, u64)>> {
    if mint_snapshot.owner == spl_token_program() {
        return Ok(None);
    }
    if mint_snapshot.owner != token_2022_program() {
        return Err(ArbError::Decode(DecodeError::Owner {
            expected: format!("{} or {}", spl_token_program(), token_2022_program()),
            actual: mint_snapshot.owner.to_string(),
        }));
    }
    let data = &mint_snapshot.data;
    if data.len() < 82 {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: 82,
            got: data.len(),
        }));
    }
    if data.len() == 82 {
        return Ok(None);
    }
    if data.len() < MINT_EXTENSIONS_OFFSET || data[MINT_EXTENSIONS_OFFSET - 1] != 1 {
        return Err(ArbError::Decode(DecodeError::Malformed {
            field: "mint_extensions",
            reason: "token-2022 mint is missing the padded base + AccountType header".to_string(),
        }));
    }
    let mut schedule = None;
    let mut offset = MINT_EXTENSIONS_OFFSET;
    while offset < data.len() {
        if data.len() - offset < 4 {
            // Trailing slack shorter than a TLV header is only acceptable
            // as all-zero padding; anything else is a corrupt TLV walk.
            if data[offset..].iter().any(|byte| *byte != 0) {
                return Err(ArbError::Decode(DecodeError::Malformed {
                    field: "mint_extensions",
                    reason: "truncated TLV header with nonzero padding".to_string(),
                }));
            }
            break;
        }
        let ext_type = read_u16(data, offset)?;
        if ext_type == 0 {
            break;
        }
        let value_len = usize::from(read_u16(data, offset + 2)?);
        let value_start = offset.checked_add(4).ok_or_else(|| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint_extensions",
                reason: "TLV value offset overflow".to_string(),
            })
        })?;
        let value_end = value_start.checked_add(value_len).ok_or_else(|| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint_extensions",
                reason: "TLV value length overflow".to_string(),
            })
        })?;
        let value = data.get(value_start..value_end).ok_or_else(|| {
            ArbError::Decode(DecodeError::Malformed {
                field: "mint_extensions",
                reason: format!(
                    "TLV entry {ext_type} overruns the mint account (end {value_end}, len {})",
                    data.len()
                ),
            })
        })?;
        // Phase 21 P1-8: fail closed on every mint extension whose semantics
        // are not modeled here. Indices verified against spl-token-2022
        // 8.0.1 ExtensionType: 3=MintCloseAuthority, 18=MetadataPointer,
        // 19=TokenMetadata, 20=GroupPointer, 21=TokenGroup,
        // 22=GroupMemberPointer, 23=TokenGroupMember are amount-neutral;
        // TransferHook(14), PermanentDelegate(12), NonTransferable(9),
        // Confidential*(4,5,16,17,24), DefaultAccountState(6), Pausable(26),
        // InterestBearing(10), MemoTransfer(8), CpiGuard(11), ImmutableOwner(7)
        // and any unknown type can change or block raw-amount transfers and
        // must reject (AGENTS.md rule 10), never silently pass as zero-fee.
        const AMOUNT_NEUTRAL_MINT_EXTENSIONS: [u16; 7] = [3, 18, 19, 20, 21, 22, 23];
        if ext_type != EXT_TRANSFER_FEE_CONFIG
            && !AMOUNT_NEUTRAL_MINT_EXTENSIONS.contains(&ext_type)
        {
            return Err(ArbError::Decode(DecodeError::Malformed {
                field: "mint_extensions",
                reason: format!(
                    "unsupported token-2022 mint extension type {ext_type}; refusing to guess transfer semantics"
                ),
            }));
        }
        if ext_type == EXT_TRANSFER_FEE_CONFIG {
            if schedule.is_some() {
                return Err(ArbError::Decode(DecodeError::Malformed {
                    field: "transfer_fee_config",
                    reason: "duplicate TransferFeeConfig TLV entry".to_string(),
                }));
            }
            schedule = Some(parse_transfer_fee_schedule(value, epoch)?);
        }
        offset = value_end;
    }
    Ok(schedule)
}

/// Parse one packed `TransferFeeConfig` value. The two
/// `TransferFee { epoch: u64, maximum_fee: u64, basis_points: u16 }`
/// records (18 bytes each) sit at the END of the value — older at
/// `len-36`, newer at `len-18` — which makes the parse independent of the
/// authority-field encoding that precedes them.
fn parse_transfer_fee_schedule(value: &[u8], epoch: u64) -> ArbResult<(u16, u64)> {
    if value.len() != TRANSFER_FEE_CONFIG_LEN {
        return Err(ArbError::Decode(DecodeError::Malformed {
            field: "transfer_fee_config",
            reason: format!(
                "expected exactly {TRANSFER_FEE_CONFIG_LEN}-byte packed TransferFeeConfig, got {} bytes",
                value.len()
            ),
        }));
    }
    let end = value.len();
    // The older epoch value itself is not consulted upstream
    // (`get_epoch_fee` only compares against the newer epoch), but reading
    // it validates the trailing layout is present.
    let _older_epoch = read_u64(value, end - 36)?;
    let older_maximum_fee = read_u64(value, end - 28)?;
    let older_bps = read_u16(value, end - 20)?;
    let newer_epoch = read_u64(value, end - 18)?;
    let newer_maximum_fee = read_u64(value, end - 10)?;
    let newer_bps = read_u16(value, end - 2)?;
    Ok(if epoch >= newer_epoch {
        (newer_bps, newer_maximum_fee)
    } else {
        (older_bps, older_maximum_fee)
    })
}

/// Token-2022 transfer fee withheld from a transfer of `amount` at
/// `epoch`, ceiling-rounded and capped at the schedule's `maximum_fee` —
/// exactly upstream `TransferFee::calculate_fee`. Zero only when the mint
/// provably carries no active fee (see [`transfer_fee_schedule`]).
fn transfer_fee(mint_snapshot: &AccountSnapshot, epoch: u64, amount: u64) -> ArbResult<u64> {
    let Some((bps, maximum_fee)) = transfer_fee_schedule(mint_snapshot, epoch)? else {
        return Ok(0);
    };
    if bps == 0 || amount == 0 {
        return Ok(0);
    }
    let numerator = u128::from(amount)
        .checked_mul(u128::from(bps))
        .ok_or_else(|| ArbError::Protocol("transfer fee multiplication overflow".into()))?;
    let raw_fee = numerator
        .checked_add(u128::from(FEE_DENOM) - 1)
        .ok_or_else(|| ArbError::Protocol("transfer fee rounding overflow".into()))?
        / u128::from(FEE_DENOM);
    let capped = raw_fee.min(u128::from(maximum_fee));
    u64::try_from(capped).map_err(|_| ArbError::Protocol("transfer fee exceeds u64".into()))
}

/// Exact integer quote and fee breakdown for the documented buyExactSolIn path.
fn quote_buy_exact_sol_in_components(
    spendable_sol_in: u64,
    virtual_token_reserves: u64,
    virtual_quote_reserves: u64,
    protocol_fee_bps: u64,
    creator_fee_bps: u64,
) -> ArbResult<(u64, u64, u64)> {
    if spendable_sol_in == 0 || virtual_token_reserves == 0 || virtual_quote_reserves == 0 {
        return Err(ArbError::Protocol(
            "pump buy input or reserves are zero".into(),
        ));
    }
    let total_fee_bps = protocol_fee_bps
        .checked_add(creator_fee_bps)
        .ok_or_else(|| ArbError::Protocol("pump fee bps overflow".into()))?;
    if total_fee_bps > FEE_DENOM {
        return Err(ArbError::Protocol(format!(
            "pump total fee {total_fee_bps} bps exceeds 10000"
        )));
    }
    let mut net_sol = u128::from(spendable_sol_in)
        .checked_mul(u128::from(FEE_DENOM))
        .ok_or_else(|| ArbError::Protocol("pump buy overflow".into()))?
        / u128::from(FEE_DENOM + total_fee_bps);
    let net_for_fee = u64::try_from(net_sol)
        .map_err(|_| ArbError::Protocol("pump net sol exceeds u64".into()))?;
    let protocol_fee = ceil_fee(net_for_fee, protocol_fee_bps)?;
    let creator_fee = ceil_fee(net_for_fee, creator_fee_bps)?;
    let total_fees = protocol_fee
        .checked_add(creator_fee)
        .ok_or_else(|| ArbError::Protocol("pump fee overflow".into()))?;
    if net_sol + u128::from(total_fees) > u128::from(spendable_sol_in) {
        net_sol = net_sol
            .checked_sub(net_sol + u128::from(total_fees) - u128::from(spendable_sol_in))
            .ok_or_else(|| ArbError::Protocol("pump fee exceeds spendable sol".into()))?;
    }
    if net_sol <= 1 {
        return Err(ArbError::Protocol("pump buy net sol rounds to zero".into()));
    }
    let net_minus_one = net_sol - 1;
    let tokens = net_minus_one
        .checked_mul(u128::from(virtual_token_reserves))
        .ok_or_else(|| ArbError::Protocol("pump buy overflow".into()))?
        / (u128::from(virtual_quote_reserves) + net_minus_one);
    let amount_out = u64::try_from(tokens)
        .map_err(|_| ArbError::Protocol("pump token out exceeds u64".into()))?;
    Ok((amount_out, protocol_fee, creator_fee))
}

/// Official buyExactSolIn SOL→token quote.
pub fn quote_buy_exact_sol_in(
    spendable_sol_in: u64,
    virtual_token_reserves: u64,
    virtual_quote_reserves: u64,
    protocol_fee_bps: u64,
    creator_fee_bps: u64,
) -> ArbResult<u64> {
    Ok(quote_buy_exact_sol_in_components(
        spendable_sol_in,
        virtual_token_reserves,
        virtual_quote_reserves,
        protocol_fee_bps,
        creator_fee_bps,
    )?
    .0)
}

/// Exact sell quote and protocol/creator fee breakdown.
fn quote_sell_tokens_components(
    token_in: u64,
    virtual_token_reserves: u64,
    virtual_quote_reserves: u64,
    protocol_fee_bps: u64,
    creator_fee_bps: u64,
) -> ArbResult<(u64, u64, u64)> {
    if token_in == 0 || virtual_token_reserves == 0 || virtual_quote_reserves == 0 {
        return Err(ArbError::Protocol(
            "pump sell input or reserves are zero".into(),
        ));
    }
    let gross = u128::from(token_in)
        .checked_mul(u128::from(virtual_quote_reserves))
        .ok_or_else(|| ArbError::Protocol("pump sell overflow".into()))?
        / (u128::from(virtual_token_reserves) + u128::from(token_in));
    let gross =
        u64::try_from(gross).map_err(|_| ArbError::Protocol("pump sol out exceeds u64".into()))?;
    let protocol_fee = ceil_fee(gross, protocol_fee_bps)?;
    let creator_fee = ceil_fee(gross, creator_fee_bps)?;
    let total_fees = protocol_fee
        .checked_add(creator_fee)
        .ok_or_else(|| ArbError::Protocol("pump fee overflow".into()))?;
    let amount_out = gross
        .checked_sub(total_fees)
        .ok_or_else(|| ArbError::Protocol("pump sell fees exceed output".into()))?;
    Ok((amount_out, protocol_fee, creator_fee))
}

/// Constant-product sell of tokens into virtual quote reserves, then fees.
pub fn quote_sell_tokens(
    token_in: u64,
    virtual_token_reserves: u64,
    virtual_quote_reserves: u64,
    protocol_fee_bps: u64,
    creator_fee_bps: u64,
) -> ArbResult<u64> {
    Ok(quote_sell_tokens_components(
        token_in,
        virtual_token_reserves,
        virtual_quote_reserves,
        protocol_fee_bps,
        creator_fee_bps,
    )?
    .0)
}

fn find_mint_for_curve(
    adapter: &PumpFunAdapter,
    pool: &Pubkey,
    view: &SnapshotView,
) -> Option<Pubkey> {
    view.keys()
        .find(|key| adapter.curve_pda(key) == *pool)
        .copied()
}

impl DexAdapter for PumpFunAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::ConstantProduct
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let mint = find_mint_for_curve(self, pool, view).ok_or_else(|| {
            ArbError::Protocol(format!(
                "pump curve {pool}: token mint is absent from the snapshot"
            ))
        })?;
        Ok(TokenPair {
            x: mint,
            y: WSOL_MINT,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let pair = self.pool_mints(pool, view)?;
        if *mint != pair.x && *mint != pair.y {
            return Err(ArbError::Routing(format!(
                "pump curve {pool}: mint {mint} is not part of the curve"
            )));
        }
        if *mint == WSOL_MINT {
            return Ok(MintIdentity {
                token_program: spl_token_program(),
                decimals: 9,
            });
        }
        let mint_snapshot = view.require(mint)?;
        let token_program = mint_snapshot.owner;
        if token_program != spl_token_program() && token_program != token_2022_program() {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: format!("{} or {}", spl_token_program(), token_2022_program()),
                actual: token_program.to_string(),
            }));
        }
        let decimals = *mint_snapshot.data.get(44).ok_or_else(|| {
            ArbError::Decode(DecodeError::TooShort {
                need: 45,
                got: mint_snapshot.data.len(),
            })
        })?;
        Ok(MintIdentity {
            token_program,
            decimals,
        })
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let mut required = vec![*pool, self.global_pda()];
        if let Some(mint) = find_mint_for_curve(self, pool, bootstrap) {
            required.push(mint);
        }
        // Current buyExactSolIn/sell instructions require this PDA.
        required.push(self.fee_config_pda());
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
        view.coherent(self.max_slot_skew)?;
        let curve = decode_curve(view.require(pool)?, &self.program_id)?;
        let global = decode_global(view.require(&self.global_pda())?, &self.program_id)?;
        if curve.complete {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool} is complete and no longer quotes"
            )));
        }
        if curve.is_mayhem_mode || curve.is_cashback_coin || curve.is_holder_reward {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool} uses mayhem, cashback, or holder-reward mode"
            )));
        }
        if curve.quote_mint != Pubkey::default() && curve.quote_mint != WSOL_MINT {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool} is not SOL-quoted"
            )));
        }
        if global.block0_tax_bps > 0 && view.clock.slot.0 <= curve.created_at_slot {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool}: block-0 tax is active and the payer exemption cannot be proven"
            )));
        }
        let fee_config_pda = self.fee_config_pda();
        // FeeConfig is required by the current Pump instruction IDL.
        // Never quote with legacy Global fees when the transaction passes it.
        let fee_config = decode_fee_config(view.require(&fee_config_pda)?)?;
        let (protocol_fee_bps, creator_fee_bps) = pump_fee_bps(&curve, &global, Some(&fee_config))?;
        let mint = find_mint_for_curve(self, pool, view).ok_or_else(|| {
            ArbError::Protocol(format!(
                "pump curve {pool}: token mint is absent from the snapshot"
            ))
        })?;
        // Validate the mint owner and use its actual Token Program/decimals;
        // Pump create_v2 coins may be Token-2022 rather than classic SPL Token.
        let _mint_identity = self.mint_identity(pool, view, &mint)?;
        let mint_snapshot = view.require(&mint)?;
        // Token-2022 transfer fees, netted exactly like the Raydium
        // adapters at the snapshot clock epoch. The pool pair is
        // (Pump mint, WSOL): the WSOL side is classic SPL Token, whose
        // transfer fee is a known zero, so only the Pump mint side can
        // carry a fee. On a sell the curve consumes the input net of its
        // transfer fee; on a buy the swapper receives the curve output
        // net of its transfer fee. A fee-bearing mint therefore never
        // quotes at a silently-zero fee.
        let epoch = view.clock.epoch;
        let (
            gross_amount_out,
            protocol_fee,
            creator_fee,
            curve_amount_in,
            input_transfer_fee,
            output_transfer_fee,
        ) = if swap_for_y.0 {
            let input_transfer_fee = transfer_fee(mint_snapshot, epoch, amount_in)?;
            let pool_amount_in = amount_in.checked_sub(input_transfer_fee).ok_or_else(|| {
                ArbError::Protocol(format!(
                    "pump curve {pool}: input transfer fee exceeds input amount"
                ))
            })?;
            if pool_amount_in == 0 {
                return Err(ArbError::Protocol(format!(
                    "pump curve {pool}: input transfer fee consumes the entire amount"
                )));
            }
            let (amount_out, protocol_fee, creator_fee) = quote_sell_tokens_components(
                pool_amount_in,
                curve.virtual_token_reserves,
                curve.virtual_quote_reserves,
                protocol_fee_bps,
                creator_fee_bps,
            )?;
            (
                amount_out,
                protocol_fee,
                creator_fee,
                pool_amount_in,
                input_transfer_fee,
                0,
            )
        } else {
            let (gross_amount_out, protocol_fee, creator_fee) = quote_buy_exact_sol_in_components(
                amount_in,
                curve.virtual_token_reserves,
                curve.virtual_quote_reserves,
                protocol_fee_bps,
                creator_fee_bps,
            )?;
            let output_transfer_fee = transfer_fee(mint_snapshot, epoch, gross_amount_out)?;
            (
                gross_amount_out,
                protocol_fee,
                creator_fee,
                amount_in,
                0,
                output_transfer_fee,
            )
        };
        let amount_out = gross_amount_out
            .checked_sub(output_transfer_fee)
            .ok_or_else(|| {
                ArbError::Protocol(format!(
                    "pump curve {pool}: output transfer fee exceeds output"
                ))
            })?;
        if gross_amount_out == 0 || amount_out == 0 {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool}: swap rounds to zero output"
            )));
        }
        let required_accounts = vec![*pool, self.global_pda(), mint, fee_config_pda];
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;
        let execution_price_x64 = arb_math_mul_div(amount_out, amount_in);
        let (spot_in, spot_out) = if swap_for_y.0 {
            (curve.virtual_token_reserves, curve.virtual_quote_reserves)
        } else {
            (curve.virtual_quote_reserves, curve.virtual_token_reserves)
        };
        let spot_price_x64 = arb_math_mul_div(spot_out, spot_in);
        // Price impact measures the gross curve flow (what the reserves
        // actually move), so it uses the curve-consumed input and the
        // gross output before the output-side transfer fee.
        // Phase 21 P1-8: price impact must measure the fee-excluded curve
        // flow (the amounts that actually move the virtual reserves), not
        // fee-inclusive wallet amounts. On a sell the protocol+creator fees
        // are carved out of the SOL output; on a buy they are carved out of
        // the SOL input before the curve consumes the remainder.
        let (impact_amount_in, impact_amount_out) = if swap_for_y.0 {
            (
                curve_amount_in,
                gross_amount_out
                    .checked_add(protocol_fee)
                    .and_then(|value| value.checked_add(creator_fee))
                    .ok_or_else(|| ArbError::Protocol("pump gross output fee overflow".into()))?,
            )
        } else {
            (
                curve_amount_in
                    .checked_sub(protocol_fee)
                    .and_then(|value| value.checked_sub(creator_fee))
                    .ok_or_else(|| {
                        ArbError::Protocol("pump curve input below protocol+creator fees".into())
                    })?,
                gross_amount_out,
            )
        };
        let price_impact_bps = pump_price_impact_bps(
            curve.virtual_token_reserves,
            curve.virtual_quote_reserves,
            impact_amount_in,
            impact_amount_out,
            swap_for_y.0,
        );
        if price_impact_bps.is_none() || execution_price_x64.is_none() {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool}: quote could not measure execution price or impact"
            )));
        }
        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            // Phase 21 P1-8: ProtocolQuote.fee is the NON-protocol portion
            // of the gross trade fee (arb-protocol-interface contract);
            // protocol_fee is its subset share and creator_fee is disjoint.
            // Reporting protocol+creator here double-counted the protocol
            // share for any consumer summing the fields. The gross charged
            // fee remains protocol_fee + creator_fee.
            fee: creator_fee,
            fee_mint: WSOL_MINT,
            protocol_fee,
            creator_fee,
            creator_fee_mint: WSOL_MINT,
            creator_fee_on_output: swap_for_y.0,
            input_transfer_fee,
            output_transfer_fee,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: vec![self.global_pda(), fee_config_pda],
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn depth_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        let curve = decode_curve(view.get(pool)?, &self.program_id).ok()?;
        let (input, output) = if swap_for_y.0 {
            (curve.virtual_token_reserves, curve.virtual_quote_reserves)
        } else {
            (curve.virtual_quote_reserves, curve.virtual_token_reserves)
        };
        Some(PoolDepth {
            absorbable_input: u128::from(input),
            marginal_rate: (u128::from(output), u128::from(input)),
            first_step_depth: 0,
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
        // Fail closed: a zero minimum-out is rejected on-chain
        // (ZeroBaseAmount) and would silently accept any output.
        if min_amount_out == 0 {
            return Err(ArbError::Protocol(
                "pump build_swap_instruction: min_amount_out must be >= 1".into(),
            ));
        }
        view.coherent(self.max_slot_skew)?;
        let curve = decode_curve(view.require(pool)?, &self.program_id)?;
        let global = decode_global(view.require(&self.global_pda())?, &self.program_id)?;
        let mint = find_mint_for_curve(self, pool, view).ok_or_else(|| {
            ArbError::Protocol(format!(
                "pump curve {pool}: token mint is absent from the snapshot"
            ))
        })?;
        let mint_snap = view.require(&mint)?;
        let _mint_identity = self.mint_identity(pool, view, &mint)?;
        let fee_config_pda = self.fee_config_pda();
        let _ = decode_fee_config(view.require(&fee_config_pda)?)?;
        let token_program = mint_snap.owner;
        let associated_bonding_curve = associated_token_address(pool, &token_program, &mint);
        let creator_vault = Pubkey::find_program_address(
            &[b"creator-vault", curve.creator.as_ref()],
            &self.program_id,
        )
        .0;
        let event_authority =
            Pubkey::find_program_address(&[b"__event_authority"], &self.program_id).0;
        let fee_config = self.fee_config_pda();
        let (user_token, user_wsol) = if quote.swap_for_y.0 {
            (user_token_in, user_token_out)
        } else {
            (user_token_out, user_token_in)
        };
        let _ = user_wsol;
        let mut accounts = vec![
            AccountMeta::new_readonly(self.global_pda(), false),
            AccountMeta::new(global.fee_recipient, false),
            AccountMeta::new_readonly(mint, false),
            AccountMeta::new(*pool, false),
            AccountMeta::new(associated_bonding_curve, false),
            AccountMeta::new(*user_token, false),
            AccountMeta::new(*user, true),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ];
        let mut data = Vec::with_capacity(26);
        if quote.swap_for_y.0 {
            accounts.push(AccountMeta::new(creator_vault, false));
            accounts.push(AccountMeta::new_readonly(token_program, false));
            accounts.push(AccountMeta::new_readonly(event_authority, false));
            accounts.push(AccountMeta::new_readonly(self.program_id, false));
            accounts.push(AccountMeta::new_readonly(fee_config, false));
            accounts.push(AccountMeta::new_readonly(FEE_PROGRAM, false));
            data.extend_from_slice(&SELL_IX);
            data.extend_from_slice(&quote.consumed_input.to_le_bytes());
            data.extend_from_slice(&min_amount_out.to_le_bytes());
        } else {
            accounts.push(AccountMeta::new_readonly(token_program, false));
            accounts.push(AccountMeta::new(creator_vault, false));
            accounts.push(AccountMeta::new_readonly(event_authority, false));
            accounts.push(AccountMeta::new_readonly(self.program_id, false));
            accounts.push(AccountMeta::new_readonly(
                Pubkey::find_program_address(&[b"global_volume_accumulator"], &self.program_id).0,
                false,
            ));
            accounts.push(AccountMeta::new(
                Pubkey::find_program_address(
                    &[b"user_volume_accumulator", user.as_ref()],
                    &self.program_id,
                )
                .0,
                false,
            ));
            accounts.push(AccountMeta::new_readonly(fee_config, false));
            accounts.push(AccountMeta::new_readonly(FEE_PROGRAM, false));
            data.extend_from_slice(&BUY_EXACT_SOL_IN_IX);
            data.extend_from_slice(&quote.consumed_input.to_le_bytes());
            data.extend_from_slice(&min_amount_out.to_le_bytes());
            // OptionBool(trackVolume=false, partialFill=false) are Borsh
            // one-byte struct fields in the current Pump IDL.
            data.push(0);
            data.push(0);
        }
        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

/// Associated token account for (`owner`, `token_program`, `mint`).
/// Public so scanner discovery can verify that a token account resolved
/// for a Pump curve is the curve's canonical associated token account.
pub fn associated_token_address(owner: &Pubkey, token_program: &Pubkey, mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ASSOCIATED_TOKEN_PROGRAM,
    )
    .0
}

fn spl_token_program() -> Pubkey {
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")
}

fn token_2022_program() -> Pubkey {
    Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb")
}

fn arb_math_mul_div(amount_out: u64, amount_in: u64) -> Option<u128> {
    if amount_in == 0 {
        return None;
    }
    u128::from(amount_out)
        .checked_shl(64)?
        .checked_div(u128::from(amount_in))
}

fn pump_price_impact_bps(
    virtual_token: u64,
    virtual_quote: u64,
    amount_in: u64,
    amount_out: u64,
    token_to_sol: bool,
) -> Option<i32> {
    let (in_reserve, out_reserve, new_in, new_out) = if token_to_sol {
        (
            u128::from(virtual_token),
            u128::from(virtual_quote),
            u128::from(virtual_token).checked_add(u128::from(amount_in))?,
            u128::from(virtual_quote).checked_sub(u128::from(amount_out))?,
        )
    } else {
        (
            u128::from(virtual_quote),
            u128::from(virtual_token),
            u128::from(virtual_quote).checked_add(u128::from(amount_in))?,
            u128::from(virtual_token).checked_sub(u128::from(amount_out))?,
        )
    };
    if in_reserve == 0 || out_reserve == 0 || new_in == 0 || new_out == 0 {
        return None;
    }
    let before = out_reserve.checked_mul(new_in)?;
    let after = new_out.checked_mul(in_reserve)?;
    let (diff, denom) = if after >= before {
        (after - before, before)
    } else {
        (before - after, before)
    };
    let scaled = diff.checked_mul(10_000)?.checked_add(denom / 2)?;
    i32::try_from(scaled / denom).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn incomplete_adapter_refuses_to_quote_and_has_no_graduation_breakpoint() {
        let adapter = PumpFunAdapter::incomplete();
        assert_eq!(adapter.program_id(), PUMP_PROGRAM_ID);
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(1),
                epoch: 0,
                unix_timestamp: 0,
            },
            HashMap::new(),
        );
        let err = adapter
            .quote_exact_in(&Pubkey::new_unique(), &view, 1, SwapForY::X_TO_Y)
            .expect_err("missing state must refuse");
        assert!(
            !err.to_string().contains("25"),
            "must not invent a CPMM fee"
        );
    }

    #[test]
    fn buy_exact_sol_in_matches_official_integer_formula() {
        let out = quote_buy_exact_sol_in(1_000_000_000, 1_000_000_000_000, 30_000_000_000, 100, 0)
            .expect("buy quote");
        assert!(out > 0);
        let sell = quote_sell_tokens(out, 1_000_000_000_000, 30_000_000_000, 100, 0).expect("sell");
        assert!(sell > 0);
        assert!(sell < 1_000_000_000);
    }

    fn snap(pubkey: Pubkey, data: Vec<u8>) -> (Pubkey, AccountSnapshot) {
        (
            pubkey,
            AccountSnapshot {
                pubkey,
                owner: PUMP_PROGRAM_ID,
                data: Arc::from(data),
                slot: Slot(7),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            },
        )
    }

    fn fee_config_snapshot(pubkey: Pubkey, tiers: &[(u128, u64, u64, u64)]) -> AccountSnapshot {
        let mut data = vec![0u8; 65];
        data[..8].copy_from_slice(&FEE_CONFIG_DISC);
        data[8] = 1; // bump
        data[41..49].copy_from_slice(&0u64.to_le_bytes());
        data[49..57].copy_from_slice(&100u64.to_le_bytes());
        data[57..65].copy_from_slice(&50u64.to_le_bytes());
        data.extend_from_slice(&(tiers.len() as u32).to_le_bytes());
        for (threshold, lp, protocol, creator) in tiers {
            data.extend_from_slice(&threshold.to_le_bytes());
            data.extend_from_slice(&lp.to_le_bytes());
            data.extend_from_slice(&protocol.to_le_bytes());
            data.extend_from_slice(&creator.to_le_bytes());
        }
        data.extend_from_slice(&0u32.to_le_bytes()); // stableFeeTiers length
        data.extend_from_slice(&[0u8; 24]); // exoticFlatFees
        AccountSnapshot {
            pubkey,
            owner: FEE_PROGRAM,
            data: Arc::from(data),
            slot: Slot(7),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    #[test]
    fn fee_config_decodes_sorted_tiers_and_selects_market_cap_band() {
        let snapshot = fee_config_snapshot(
            Pubkey::new_unique(),
            &[(0, 0, 100, 50), (10_000_000_000_000, 0, 80, 20)],
        );
        let config = decode_fee_config(&snapshot).expect("fee config decode");
        let curve = BondingCurve {
            virtual_token_reserves: 1_000_000_000_000,
            virtual_quote_reserves: 30_000_000_000,
            token_total_supply: 1_000_000_000_000_000,
            creator_fee_bps: 0,
            complete: false,
            is_mayhem_mode: false,
            is_cashback_coin: false,
            quote_mint: Pubkey::default(),
            creator: Pubkey::new_unique(),
            is_holder_reward: false,
            created_at_slot: 1,
        };
        let global = GlobalState {
            fee_recipient: Pubkey::new_unique(),
            fee_basis_points: 250,
            creator_fee_basis_points: 125,
            creator_fee_configurable: false,
            max_configurable_creator_fee_bps: 0,
            block0_tax_bps: 0,
        };
        assert_eq!(
            pump_fee_bps(&curve, &global, Some(&config)).unwrap(),
            (80, 20)
        );
        assert_eq!(pump_fee_bps(&curve, &global, None).unwrap(), (250, 125));
        let no_creator = BondingCurve {
            creator: Pubkey::default(),
            ..curve
        };
        assert_eq!(
            pump_fee_bps(&no_creator, &global, Some(&config)).unwrap(),
            (80, 0)
        );
        let configured_curve = BondingCurve {
            creator_fee_bps: 300,
            ..curve
        };
        let configurable_global = GlobalState {
            creator_fee_configurable: true,
            max_configurable_creator_fee_bps: 400,
            ..global
        };
        assert_eq!(
            pump_fee_bps(&configured_curve, &configurable_global, Some(&config)).unwrap(),
            (80, 300)
        );
        let disabled_gate = GlobalState {
            creator_fee_configurable: false,
            ..configurable_global
        };
        assert_eq!(
            pump_fee_bps(&configured_curve, &disabled_gate, Some(&config)).unwrap(),
            (80, 20)
        );
        let out_of_range_curve = BondingCurve {
            creator_fee_bps: 500,
            ..curve
        };
        assert!(pump_fee_bps(&out_of_range_curve, &configurable_global, Some(&config)).is_err());
    }

    #[test]
    fn fee_config_rejects_wrong_owner_and_unsorted_or_invalid_tiers() {
        let mut wrong_owner = fee_config_snapshot(Pubkey::new_unique(), &[(0, 0, 100, 50)]);
        wrong_owner.owner = PUMP_PROGRAM_ID;
        assert!(decode_fee_config(&wrong_owner).is_err());

        let unsorted = fee_config_snapshot(
            Pubkey::new_unique(),
            &[(10_000, 0, 100, 50), (0, 0, 100, 50)],
        );
        assert!(decode_fee_config(&unsorted).is_err());

        let invalid_total = fee_config_snapshot(Pubkey::new_unique(), &[(0, 9_000, 1_000, 1)]);
        assert!(decode_fee_config(&invalid_total).is_err());
    }

    #[test]
    fn live_layout_quote_fills_price_impact() {
        let adapter = PumpFunAdapter::new(0);
        let mint = Pubkey::new_unique();
        let curve_key = adapter.curve_pda(&mint);
        let global_key = adapter.global_pda();
        let mut curve = vec![0u8; BONDING_CURVE_LEN];
        curve[..8].copy_from_slice(&BONDING_CURVE_DISC);
        curve[8..16].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        curve[16..24].copy_from_slice(&30_000_000_000u64.to_le_bytes());
        curve[40..48].copy_from_slice(&1_000_000_000_000_000u64.to_le_bytes());
        let creator = Pubkey::new_unique();
        curve[49..81].copy_from_slice(creator.as_ref());
        let mut global = vec![0u8; GLOBAL_LEN];
        global[..8].copy_from_slice(&GLOBAL_DISC);
        global[105..113].copy_from_slice(&100u64.to_le_bytes());
        let mut mint_data = vec![0u8; 82];
        mint_data[44] = 6;
        let mint_snap = AccountSnapshot {
            pubkey: mint,
            owner: spl_token_program(),
            data: Arc::from(mint_data),
            slot: Slot(7),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        };
        let fee_config_key = adapter.fee_config_pda();
        let fee_config = fee_config_snapshot(
            fee_config_key,
            &[(0, 0, 100, 50), (10_000_000_000_000, 0, 80, 20)],
        );
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(7),
                epoch: 0,
                unix_timestamp: 1,
            },
            HashMap::from([
                snap(curve_key, curve),
                snap(global_key, global),
                (mint, mint_snap),
                (fee_config_key, fee_config),
            ]),
        );
        let quote = adapter
            .quote_exact_in(&curve_key, &view, 1_000_000_000, SwapForY(false))
            .expect("pump buy quote");
        assert!(quote.amount_out > 0);
        assert!(quote.price_impact_bps.is_some());
        assert!(quote.execution_price_x64.is_some());
        assert_eq!(quote.protocol_fee, 7_920_793);
        assert_eq!(quote.creator_fee, 1_980_199);
        // Phase 21 P1-8: `fee` is the non-protocol portion only; the gross
        // charged fee is protocol + creator and must not double-count.
        assert_eq!(quote.fee, quote.creator_fee);
        assert_eq!(quote.protocol_fee + quote.creator_fee, 9_900_992);
        assert!(quote.required_accounts.contains(&fee_config_key));

        let user = Pubkey::new_unique();
        let user_token_in = Pubkey::new_unique();
        let user_token_out = Pubkey::new_unique();
        let instruction = adapter
            .build_swap_instruction(
                &curve_key,
                &view,
                &quote,
                quote.amount_out.saturating_sub(1),
                &user,
                &user_token_in,
                &user_token_out,
            )
            .expect("current Pump buy instruction");
        assert_eq!(&instruction.data[..8], &BUY_EXACT_SOL_IN_IX);
        assert_eq!(instruction.data.len(), 26);
        assert_eq!(&instruction.data[24..], &[0, 0]);
        // pump.fun buyExactSolIn account count (BondingCurve program
        // 6EF8...; not PumpSwap AMM pAMM..., whose v2 layout differs).
        assert_eq!(instruction.accounts.len(), 16);
    }

    fn mint_snapshot(pubkey: Pubkey, owner: Pubkey, data: Vec<u8>) -> AccountSnapshot {
        AccountSnapshot {
            pubkey,
            owner,
            data: Arc::from(data),
            slot: Slot(7),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    fn token2022_transfer_fee_mint_data(
        older_epoch: u64,
        older_bps: u16,
        older_maximum_fee: u64,
        newer_epoch: u64,
        newer_bps: u16,
        newer_maximum_fee: u64,
    ) -> Vec<u8> {
        let mut data = vec![0u8; 82];
        data[44] = 6;
        data[45] = 1;
        data.resize(165, 0);
        data.push(1); // AccountType::Mint
        data.extend_from_slice(&EXT_TRANSFER_FEE_CONFIG.to_le_bytes());
        data.extend_from_slice(&(TRANSFER_FEE_CONFIG_LEN as u16).to_le_bytes());
        data.extend_from_slice(&[0u8; 72]); // authorities + withheld amount
        for (epoch, maximum_fee, bps) in [
            (older_epoch, older_maximum_fee, older_bps),
            (newer_epoch, newer_maximum_fee, newer_bps),
        ] {
            data.extend_from_slice(&epoch.to_le_bytes());
            data.extend_from_slice(&maximum_fee.to_le_bytes());
            data.extend_from_slice(&bps.to_le_bytes());
        }
        data
    }

    fn live_layout_fixture_with_mint(
        mint_data: Vec<u8>,
        owner: Pubkey,
        epoch: u64,
    ) -> (PumpFunAdapter, SnapshotView, Pubkey) {
        let adapter = PumpFunAdapter::new(0);
        let mint = Pubkey::new_unique();
        let curve_key = adapter.curve_pda(&mint);
        let global_key = adapter.global_pda();
        let mut curve = vec![0u8; BONDING_CURVE_LEN];
        curve[..8].copy_from_slice(&BONDING_CURVE_DISC);
        curve[8..16].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        curve[16..24].copy_from_slice(&30_000_000_000u64.to_le_bytes());
        curve[40..48].copy_from_slice(&1_000_000_000_000_000u64.to_le_bytes());
        let creator = Pubkey::new_unique();
        curve[49..81].copy_from_slice(creator.as_ref());
        let mut global = vec![0u8; GLOBAL_LEN];
        global[..8].copy_from_slice(&GLOBAL_DISC);
        global[105..113].copy_from_slice(&100u64.to_le_bytes());
        let mint_snap = mint_snapshot(mint, owner, mint_data);
        let fee_config_key = adapter.fee_config_pda();
        let fee_config = fee_config_snapshot(
            fee_config_key,
            &[(0, 0, 100, 50), (10_000_000_000_000, 0, 80, 20)],
        );
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(7),
                epoch,
                unix_timestamp: 1,
            },
            HashMap::from([
                snap(curve_key, curve),
                snap(global_key, global),
                (mint, mint_snap),
                (fee_config_key, fee_config),
            ]),
        );
        (adapter, view, curve_key)
    }

    #[test]
    fn transfer_fee_is_zero_only_for_classic_or_extensionless_mints() {
        let mut classic_data = vec![0u8; 82];
        classic_data[44] = 6;
        classic_data[45] = 1;
        let classic = mint_snapshot(
            Pubkey::new_unique(),
            spl_token_program(),
            classic_data.clone(),
        );
        assert_eq!(transfer_fee(&classic, 0, 10_000).unwrap(), 0);
        assert_eq!(transfer_fee_schedule(&classic, 0).unwrap(), None);

        // Bare 82-byte Token-2022 mint: no extension space, known zero fee.
        let bare = mint_snapshot(Pubkey::new_unique(), token_2022_program(), classic_data);
        assert_eq!(transfer_fee(&bare, 0, 10_000).unwrap(), 0);

        // Token-2022 mint with the extended header but no TLV entries.
        let mut plain_data = vec![0u8; 82];
        plain_data[44] = 6;
        plain_data[45] = 1;
        plain_data.resize(MINT_EXTENSIONS_OFFSET, 0);
        plain_data[MINT_EXTENSIONS_OFFSET - 1] = 1;
        let plain = mint_snapshot(Pubkey::new_unique(), token_2022_program(), plain_data);
        assert_eq!(transfer_fee(&plain, 0, 10_000).unwrap(), 0);
        assert_eq!(transfer_fee_schedule(&plain, 0).unwrap(), None);
    }

    #[test]
    fn transfer_fee_applies_ceil_cap_and_epoch_selection() {
        let fee_mint = mint_snapshot(
            Pubkey::new_unique(),
            token_2022_program(),
            token2022_transfer_fee_mint_data(0, 100, u64::MAX, 100, 25, u64::MAX),
        );
        // Older fee before the newer epoch, newer fee from its epoch on.
        assert_eq!(
            transfer_fee_schedule(&fee_mint, 99).unwrap(),
            Some((100, u64::MAX))
        );
        assert_eq!(
            transfer_fee_schedule(&fee_mint, 100).unwrap(),
            Some((25, u64::MAX))
        );
        assert_eq!(transfer_fee(&fee_mint, 99, 10_000).unwrap(), 100);
        assert_eq!(transfer_fee(&fee_mint, 100, 10_000).unwrap(), 25);
        // Ceiling rounding: 1 raw unit at 100 bps still withholds 1.
        assert_eq!(transfer_fee(&fee_mint, 0, 1).unwrap(), 1);
        assert_eq!(transfer_fee(&fee_mint, 0, 10_001).unwrap(), 101);
        assert_eq!(transfer_fee(&fee_mint, 0, 0).unwrap(), 0);

        // maximum_fee cap: raw 1,000 at 10% of 10,000 is capped to 500.
        let capped = mint_snapshot(
            Pubkey::new_unique(),
            token_2022_program(),
            token2022_transfer_fee_mint_data(0, 1_000, 500, 0, 1_000, 500),
        );
        assert_eq!(transfer_fee(&capped, 0, 10_000).unwrap(), 500);

        // A present config with zero bps is a known zero fee.
        let zero_bps = mint_snapshot(
            Pubkey::new_unique(),
            token_2022_program(),
            token2022_transfer_fee_mint_data(0, 0, u64::MAX, 0, 0, u64::MAX),
        );
        assert_eq!(transfer_fee(&zero_bps, 0, 10_000).unwrap(), 0);
    }

    #[test]
    fn transfer_fee_rejects_present_but_undecodable_config() {
        // Truncated TransferFeeConfig value (4 bytes instead of 108).
        let mut truncated = vec![0u8; 82];
        truncated[44] = 6;
        truncated[45] = 1;
        truncated.resize(165, 0);
        truncated.push(1);
        truncated.extend_from_slice(&EXT_TRANSFER_FEE_CONFIG.to_le_bytes());
        truncated.extend_from_slice(&4u16.to_le_bytes());
        truncated.extend_from_slice(&[0u8; 4]);
        let truncated = mint_snapshot(Pubkey::new_unique(), token_2022_program(), truncated);
        let err = transfer_fee(&truncated, 0, 10_000)
            .expect_err("truncated TransferFeeConfig must reject, not quote zero");
        assert!(
            err.to_string().contains("transfer_fee_config"),
            "unexpected error: {err}"
        );

        // Wrong stored length (100 bytes) is not the packed pod size.
        let mut wrong_len_data =
            token2022_transfer_fee_mint_data(0, 100, u64::MAX, 0, 100, u64::MAX);
        // Rewrite the TLV length to 100 so the walk stays in bounds but the
        // value is not the exact packed TransferFeeConfig size.
        wrong_len_data[MINT_EXTENSIONS_OFFSET + 2..MINT_EXTENSIONS_OFFSET + 4]
            .copy_from_slice(&100u16.to_le_bytes());
        wrong_len_data.truncate(MINT_EXTENSIONS_OFFSET + 4 + 100);
        let wrong_len = mint_snapshot(Pubkey::new_unique(), token_2022_program(), wrong_len_data);
        assert!(transfer_fee(&wrong_len, 0, 10_000).is_err());

        // Token-2022 mint longer than the base layout but shorter than the
        // padded extended header is malformed.
        let mut short_header = vec![0u8; 82];
        short_header[44] = 6;
        short_header[45] = 1;
        short_header.resize(100, 0);
        let short_header = mint_snapshot(Pubkey::new_unique(), token_2022_program(), short_header);
        assert!(transfer_fee(&short_header, 0, 10_000).is_err());
    }

    #[test]
    fn phase21_transfer_fee_rejects_dangerous_mint_extensions() {
        // Phase 21 P1-8 regression: a TransferHook (extension type 14 in
        // spl-token-2022 8.0.1) mint must fail closed in the manual TLV
        // walk, never quote at a silently-zero transfer fee.
        let mut hooked = vec![0u8; 82];
        hooked[44] = 6;
        hooked[45] = 1;
        hooked.resize(165, 0);
        hooked.push(1); // AccountType::Mint
        hooked.extend_from_slice(&14u16.to_le_bytes()); // TransferHook
        hooked.extend_from_slice(&0u16.to_le_bytes());
        let hooked = mint_snapshot(Pubkey::new_unique(), token_2022_program(), hooked);
        let err = transfer_fee(&hooked, 0, 10_000)
            .expect_err("transfer-hook mint must reject, not quote zero fee");
        assert!(
            err.to_string()
                .contains("unsupported token-2022 mint extension"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn buy_quote_nets_token2022_output_transfer_fee_with_ceil_and_cap() {
        let (adapter, classic_view, curve_key) = live_layout_fixture();
        let classic = adapter
            .quote_exact_in(&curve_key, &classic_view, 1_000_000_000, SwapForY(false))
            .expect("classic buy quote");
        assert_eq!(
            (classic.input_transfer_fee, classic.output_transfer_fee),
            (0, 0)
        );
        let gross = classic.amount_out;

        let (adapter, fee_view, curve_key) = live_layout_fixture_with_mint(
            token2022_transfer_fee_mint_data(0, 100, u64::MAX, 0, 100, u64::MAX),
            token_2022_program(),
            0,
        );
        let quote = adapter
            .quote_exact_in(&curve_key, &fee_view, 1_000_000_000, SwapForY(false))
            .expect("fee-bearing buy quote");
        let expected_fee =
            u64::try_from((u128::from(gross) * 100).div_ceil(10_000)).expect("fee fits u64");
        assert_eq!(quote.output_transfer_fee, expected_fee);
        assert_eq!(quote.input_transfer_fee, 0);
        assert_eq!(quote.amount_out, gross - expected_fee);
        assert_eq!(quote.protocol_fee, classic.protocol_fee);
        assert_eq!(quote.creator_fee, classic.creator_fee);

        // Same mint with a 1,000-raw-unit maximum fee: the output fee caps.
        let (adapter, cap_view, curve_key) = live_layout_fixture_with_mint(
            token2022_transfer_fee_mint_data(0, 100, 1_000, 0, 100, 1_000),
            token_2022_program(),
            0,
        );
        let capped = adapter
            .quote_exact_in(&curve_key, &cap_view, 1_000_000_000, SwapForY(false))
            .expect("capped fee buy quote");
        assert_eq!(capped.output_transfer_fee, 1_000);
        assert_eq!(capped.amount_out, gross - 1_000);
    }

    #[test]
    fn sell_quote_nets_token2022_input_transfer_fee() {
        let (adapter, classic_view, curve_key) = live_layout_fixture();
        let classic_buy = adapter
            .quote_exact_in(&curve_key, &classic_view, 1_000_000_000, SwapForY(false))
            .expect("classic buy quote");
        let sell_in = classic_buy.amount_out / 2;
        let classic_sell = adapter
            .quote_exact_in(&curve_key, &classic_view, sell_in, SwapForY::X_TO_Y)
            .expect("classic sell quote");

        let (adapter, fee_view, curve_key) = live_layout_fixture_with_mint(
            token2022_transfer_fee_mint_data(0, 100, u64::MAX, 0, 100, u64::MAX),
            token_2022_program(),
            0,
        );
        let quote = adapter
            .quote_exact_in(&curve_key, &fee_view, sell_in, SwapForY::X_TO_Y)
            .expect("fee-bearing sell quote");
        let expected_fee =
            u64::try_from((u128::from(sell_in) * 100).div_ceil(10_000)).expect("fee fits u64");
        let pool_in = sell_in - expected_fee;
        let (expected_out, expected_protocol_fee, expected_creator_fee) =
            quote_sell_tokens_components(pool_in, 1_000_000_000_000, 30_000_000_000, 80, 20)
                .expect("expected sell quote");
        assert_eq!(quote.input_transfer_fee, expected_fee);
        assert_eq!(quote.output_transfer_fee, 0);
        assert_eq!(quote.amount_out, expected_out);
        assert_eq!(quote.protocol_fee, expected_protocol_fee);
        assert_eq!(quote.creator_fee, expected_creator_fee);
        assert!(quote.amount_out < classic_sell.amount_out);
    }

    #[test]
    fn quote_rejects_present_but_undecodable_transfer_fee_config() {
        let mut truncated = vec![0u8; 82];
        truncated[44] = 6;
        truncated[45] = 1;
        truncated.resize(165, 0);
        truncated.push(1);
        truncated.extend_from_slice(&EXT_TRANSFER_FEE_CONFIG.to_le_bytes());
        truncated.extend_from_slice(&4u16.to_le_bytes());
        truncated.extend_from_slice(&[0u8; 4]);
        let (adapter, view, curve_key) =
            live_layout_fixture_with_mint(truncated, token_2022_program(), 0);
        let err = adapter
            .quote_exact_in(&curve_key, &view, 1_000_000_000, SwapForY(false))
            .expect_err("undecodable TransferFeeConfig must reject the quote");
        assert!(
            err.to_string().to_lowercase().contains("transfer"),
            "unexpected error: {err}"
        );
    }

    fn live_layout_fixture() -> (PumpFunAdapter, SnapshotView, Pubkey) {
        let adapter = PumpFunAdapter::new(0);
        let mint = Pubkey::new_unique();
        let curve_key = adapter.curve_pda(&mint);
        let global_key = adapter.global_pda();
        let mut curve = vec![0u8; BONDING_CURVE_LEN];
        curve[..8].copy_from_slice(&BONDING_CURVE_DISC);
        curve[8..16].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        curve[16..24].copy_from_slice(&30_000_000_000u64.to_le_bytes());
        curve[40..48].copy_from_slice(&1_000_000_000_000_000u64.to_le_bytes());
        let creator = Pubkey::new_unique();
        curve[49..81].copy_from_slice(creator.as_ref());
        let mut global = vec![0u8; GLOBAL_LEN];
        global[..8].copy_from_slice(&GLOBAL_DISC);
        global[105..113].copy_from_slice(&100u64.to_le_bytes());
        let mut mint_data = vec![0u8; 82];
        mint_data[44] = 6;
        let mint_snap = AccountSnapshot {
            pubkey: mint,
            owner: spl_token_program(),
            data: Arc::from(mint_data),
            slot: Slot(7),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        };
        let fee_config_key = adapter.fee_config_pda();
        let fee_config = fee_config_snapshot(
            fee_config_key,
            &[(0, 0, 100, 50), (10_000_000_000_000, 0, 80, 20)],
        );
        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(7),
                epoch: 0,
                unix_timestamp: 1,
            },
            HashMap::from([
                snap(curve_key, curve),
                snap(global_key, global),
                (mint, mint_snap),
                (fee_config_key, fee_config),
            ]),
        );
        (adapter, view, curve_key)
    }

    #[test]
    fn build_swap_instruction_rejects_zero_min_amount_out() {
        let (adapter, view, curve_key) = live_layout_fixture();
        let user = Pubkey::new_unique();
        let user_token_in = Pubkey::new_unique();
        let user_token_out = Pubkey::new_unique();

        // Buy path (buyExactSolIn).
        let buy_quote = adapter
            .quote_exact_in(&curve_key, &view, 1_000_000_000, SwapForY(false))
            .expect("pump buy quote");
        let err = adapter
            .build_swap_instruction(
                &curve_key,
                &view,
                &buy_quote,
                0,
                &user,
                &user_token_in,
                &user_token_out,
            )
            .expect_err("min_amount_out == 0 must be rejected (ZeroBaseAmount guard)");
        assert!(err.to_string().contains("min_amount_out"), "{err}");

        // Sell path (sell): valid min_out builds with 14 accounts,
        // zero min_out rejects the same way.
        let sell_quote = adapter
            .quote_exact_in(
                &curve_key,
                &view,
                buy_quote.amount_out / 2,
                SwapForY::X_TO_Y,
            )
            .expect("pump sell quote");
        let sell_ix = adapter
            .build_swap_instruction(
                &curve_key,
                &view,
                &sell_quote,
                1,
                &user,
                &user_token_in,
                &user_token_out,
            )
            .expect("pump sell instruction with min_amount_out >= 1");
        assert_eq!(&sell_ix.data[..8], &SELL_IX);
        assert_eq!(sell_ix.accounts.len(), 14);
        let err = adapter
            .build_swap_instruction(
                &curve_key,
                &view,
                &sell_quote,
                0,
                &user,
                &user_token_in,
                &user_token_out,
            )
            .expect_err("sell min_amount_out == 0 must be rejected");
        assert!(err.to_string().contains("min_amount_out"), "{err}");
    }

    #[test]
    fn buy_and_sell_account_order_matches_pinned_idl() {
        // Account order, writable/signer flags, and discriminators below
        // are the pinned Pump IDL vectors (`buy_exact_sol_in` 16 accounts,
        // `sell` 14 accounts; snapshot in
        // docs/knowledge/protocols/pump/pump-idl.snapshot.json at rev
        // e244b35ba70864c029411e81ed1bbd4dee4d2926). Earlier tests only
        // asserted the counts (16/14) and the discriminator constants.
        let (adapter, view, curve_key) = live_layout_fixture();
        let mint = find_mint_for_curve(&adapter, &curve_key, &view).expect("fixture mint");
        let global = decode_global(
            view.require(&adapter.global_pda()).expect("global"),
            &adapter.program_id,
        )
        .expect("global decode");
        let curve = decode_curve(
            view.require(&curve_key).expect("curve"),
            &adapter.program_id,
        )
        .expect("curve decode");
        let creator_vault = Pubkey::find_program_address(
            &[b"creator-vault", curve.creator.as_ref()],
            &adapter.program_id,
        )
        .0;
        let event_authority =
            Pubkey::find_program_address(&[b"__event_authority"], &adapter.program_id).0;
        let token_program = spl_token_program();
        let associated_bonding_curve = associated_token_address(&curve_key, &token_program, &mint);

        let user = Pubkey::new_unique();
        let user_wsol = Pubkey::new_unique();
        let user_token = Pubkey::new_unique();
        let common: Vec<Pubkey> = vec![
            adapter.global_pda(),
            global.fee_recipient,
            mint,
            curve_key,
            associated_bonding_curve,
            user_token,
            user,
            SYSTEM_PROGRAM,
        ];
        let flags = |accounts: &[AccountMeta]| {
            accounts
                .iter()
                .map(|meta| (meta.is_signer, meta.is_writable))
                .collect::<Vec<_>>()
        };

        // buyExactSolIn: token_program, creator_vault, event_authority,
        // program, global_volume_accumulator, user_volume_accumulator,
        // fee_config, fee_program.
        let buy_quote = adapter
            .quote_exact_in(&curve_key, &view, 1_000_000_000, SwapForY(false))
            .expect("pump buy quote");
        let buy_ix = adapter
            .build_swap_instruction(
                &curve_key,
                &view,
                &buy_quote,
                1,
                &user,
                &user_wsol,
                &user_token,
            )
            .expect("pump buy instruction");
        let mut expected_buy = common.clone();
        expected_buy.extend([
            token_program,
            creator_vault,
            event_authority,
            adapter.program_id,
            Pubkey::find_program_address(&[b"global_volume_accumulator"], &adapter.program_id).0,
            Pubkey::find_program_address(
                &[b"user_volume_accumulator", user.as_ref()],
                &adapter.program_id,
            )
            .0,
            adapter.fee_config_pda(),
            FEE_PROGRAM,
        ]);
        assert_eq!(expected_buy.len(), 16);
        assert_eq!(
            buy_ix
                .accounts
                .iter()
                .map(|meta| meta.pubkey)
                .collect::<Vec<_>>(),
            expected_buy
        );
        assert_eq!(
            flags(&buy_ix.accounts),
            vec![
                (false, false),
                (false, true),
                (false, false),
                (false, true),
                (false, true),
                (false, true),
                (true, true),
                (false, false),
                (false, false),
                (false, true),
                (false, false),
                (false, false),
                (false, false),
                (false, true),
                (false, false),
                (false, false),
            ]
        );
        assert_eq!(&buy_ix.data[..8], &[56, 252, 116, 8, 158, 223, 205, 95]);
        assert_eq!(buy_ix.data.len(), 26);

        // sell: creator_vault, token_program, event_authority, program,
        // fee_config, fee_program (creator_vault/token_program swapped
        // relative to buy).
        let sell_quote = adapter
            .quote_exact_in(
                &curve_key,
                &view,
                buy_quote.amount_out / 2,
                SwapForY::X_TO_Y,
            )
            .expect("pump sell quote");
        let sell_ix = adapter
            .build_swap_instruction(
                &curve_key,
                &view,
                &sell_quote,
                1,
                &user,
                &user_token,
                &user_wsol,
            )
            .expect("pump sell instruction");
        let mut expected_sell = common;
        expected_sell.extend([
            creator_vault,
            token_program,
            event_authority,
            adapter.program_id,
            adapter.fee_config_pda(),
            FEE_PROGRAM,
        ]);
        assert_eq!(expected_sell.len(), 14);
        assert_eq!(
            sell_ix
                .accounts
                .iter()
                .map(|meta| meta.pubkey)
                .collect::<Vec<_>>(),
            expected_sell
        );
        assert_eq!(
            flags(&sell_ix.accounts),
            vec![
                (false, false),
                (false, true),
                (false, false),
                (false, true),
                (false, true),
                (false, true),
                (true, true),
                (false, false),
                (false, true),
                (false, false),
                (false, false),
                (false, false),
                (false, false),
                (false, false),
            ]
        );
        assert_eq!(&sell_ix.data[..8], &[51, 230, 133, 164, 1, 127, 131, 173]);
        assert_eq!(sell_ix.data.len(), 24);
    }
}
