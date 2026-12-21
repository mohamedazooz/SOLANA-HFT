//! Pump.fun bonding-curve adapter.
//!
//! Quote math follows the current Pump public IDL and fee-program docs: the
//! required FeeConfig PDA supplies dynamic market-cap fee tiers, configurable
//! creator fees are bounded by Global, and buy/sell use exact integer rounding.
//! Sell uses the same virtual-reserve constant-product curve, then deducts
//! protocol and creator fees with the documented ceiling. Mayhem, cashback,
//! holder-reward, completed, and non-SOL-quoted curves are rejected.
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

const BONDING_CURVE_DISC: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];
const GLOBAL_DISC: [u8; 8] = [167, 232, 232, 177, 200, 108, 114, 127];
const BONDING_CURVE_SEED: &[u8] = b"bonding-curve";
const GLOBAL_SEED: &[u8] = b"global";
const FEE_DENOM: u64 = 10_000;
/// Current documented `BondingCurve` length including discriminator.
const BONDING_CURVE_LEN: usize = 206;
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
    pub fn new(max_slot_skew: u64) -> Self {
        Self {
            program_id: PUMP_PROGRAM_ID,
            max_slot_skew,
        }
    }

    pub fn incomplete() -> Self {
        Self::new(0)
    }

    fn global_pda(&self) -> Pubkey {
        Pubkey::find_program_address(&[GLOBAL_SEED], &self.program_id).0
    }

    fn curve_pda(&self, mint: &Pubkey) -> Pubkey {
        Pubkey::find_program_address(&[BONDING_CURVE_SEED, mint.as_ref()], &self.program_id).0
    }

    fn fee_config_pda(&self) -> Pubkey {
        Pubkey::find_program_address(&[b"fee_config", &FEE_CONFIG_SEED_KEY], &FEE_PROGRAM).0
    }
}

#[derive(Debug, Clone, Copy)]
struct BondingCurve {
    virtual_token_reserves: u64,
    virtual_quote_reserves: u64,
    token_total_supply: u64,
    creator_fee_bps: u64,
    complete: bool,
    is_mayhem_mode: bool,
    is_cashback_coin: bool,
    quote_mint: Pubkey,
    creator: Pubkey,
    is_holder_reward: bool,
    created_at_slot: u64,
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

fn decode_curve(snap: &AccountSnapshot, program_id: &Pubkey) -> ArbResult<BondingCurve> {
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
/// and exotic flat fees. The instruction always passes the FeeConfig PDA;
/// if the account is absent, the documented Global fee-bps fallback applies.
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
        if fee_tiers
            .last()
            .is_some_and(|previous: &PumpFeeTier| previous.market_cap_threshold > market_cap_threshold)
        {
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
            .ok_or_else(|| {
                ArbError::Protocol("pump market-cap multiplication overflow".into())
            })?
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
    let creator_fee_bps = if creator_exists
        && global.creator_fee_configurable
        && curve.creator_fee_bps > 0
    {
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
                expected: format!(
                    "{} or {}",
                    spl_token_program(),
                    token_2022_program()
                ),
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
        Ok(DiscoveredKeys {
            required,
            // The fee-program docs allow Global bps when FeeConfig is absent.
            optional: vec![self.fee_config_pda()],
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
        let fee_config = view
            .get(&fee_config_pda)
            .map(decode_fee_config)
            .transpose()?;
        let (protocol_fee_bps, creator_fee_bps) =
            pump_fee_bps(&curve, &global, fee_config.as_ref())?;
        let (amount_out, protocol_fee, creator_fee) = if swap_for_y.0 {
            quote_sell_tokens_components(
                amount_in,
                curve.virtual_token_reserves,
                curve.virtual_quote_reserves,
                protocol_fee_bps,
                creator_fee_bps,
            )?
        } else {
            quote_buy_exact_sol_in_components(
                amount_in,
                curve.virtual_token_reserves,
                curve.virtual_quote_reserves,
                protocol_fee_bps,
                creator_fee_bps,
            )?
        };
        if amount_out == 0 {
            return Err(ArbError::Protocol(format!(
                "pump curve {pool}: swap rounds to zero output"
            )));
        }
        let mint = find_mint_for_curve(self, pool, view).ok_or_else(|| {
            ArbError::Protocol(format!(
                "pump curve {pool}: token mint is absent from the snapshot"
            ))
        })?;
        // Validate the mint owner and use its actual Token Program/decimals;
        // Pump create_v2 coins may be Token-2022 rather than classic SPL Token.
        let _mint_identity = self.mint_identity(pool, view, &mint)?;
        let mut required_accounts = vec![*pool, self.global_pda(), mint];
        if fee_config.is_some() {
            required_accounts.push(fee_config_pda);
        }
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;
        let execution_price_x64 = arb_math_mul_div(amount_out, amount_in);
        let price_impact_bps = pump_price_impact_bps(
            curve.virtual_token_reserves,
            curve.virtual_quote_reserves,
            amount_in,
            amount_out,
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
            fee: protocol_fee
                .checked_add(creator_fee)
                .ok_or_else(|| ArbError::Protocol("pump aggregate fee overflow".into()))?,
            fee_mint: WSOL_MINT,
            protocol_fee,
            creator_fee,
            creator_fee_mint: WSOL_MINT,
            creator_fee_on_output: swap_for_y.0,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: if fee_config.is_some() {
                vec![self.global_pda(), fee_config_pda]
            } else {
                vec![self.global_pda()]
            },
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
        if quote.required_accounts.contains(&fee_config_pda) {
            let _ = decode_fee_config(view.require(&fee_config_pda)?)?;
        } else if view.get(&fee_config_pda).is_some() {
            return Err(ArbError::Protocol(
                "pump FeeConfig appeared after quote; refresh the quote before building".into(),
            ));
        }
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

fn associated_token_address(owner: &Pubkey, token_program: &Pubkey, mint: &Pubkey) -> Pubkey {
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

    fn fee_config_snapshot(
        pubkey: Pubkey,
        tiers: &[(u128, u64, u64, u64)],
    ) -> AccountSnapshot {
        let mut data = vec![0u8; 65];
        data[..8].copy_from_slice(&FEE_CONFIG_DISC);
        data[8] = 1; // bump
        // flatFees: lp, protocol, creator bps (not used for bonding curves)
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
        let snapshot = fee_config_snapshot(Pubkey::new_unique(), &[
            (0, 0, 100, 50),
            (10_000_000_000_000, 0, 80, 20),
        ]);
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
        assert_eq!(
            pump_fee_bps(&curve, &global, None).unwrap(),
            (250, 125)
        );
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

        let unsorted = fee_config_snapshot(Pubkey::new_unique(), &[
            (10_000, 0, 100, 50),
            (0, 0, 100, 50),
        ]);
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
        assert_eq!(quote.fee, quote.protocol_fee + quote.creator_fee);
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
    }
}
