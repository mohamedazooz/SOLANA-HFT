//! Raydium CPMM (`cp-swap`) adapter.
//!
//! Quote math is an exact port of
//! `raydium-cp-swap/programs/cp-swap/src/curve/{calculator,fees,constant_product}.rs`
//! (rev `3d69122790e97cd6aff24e8ba95940793773f58c`), including rounding directions:
//! - trade fee: `ceil(amount * rate / 1e6)` (creator fee folded into the
//!   input-side total fee when active, split by
//!   `floor(total * creator_rate / (trade_rate + creator_rate))`)
//! - protocol/fund fees: `floor(trade_fee * rate / 1e6)`
//! - output: `floor(net_in * out_vault / (in_vault + net_in))`
//! - curve vault balances are the FULL vault token-account balances minus the
//!   pool's accrued protocol+fund+creator fees on that side
//!   (`PoolState::vault_amount_without_fee`), never the raw balances.
//! - token-2022 transfer fees: input fee subtracted before the curve, output
//!   fee subtracted from the delivered amount. `minAmountOut` is lifted from
//!   the caller's net receipt floor to the gross the program compares.

use arb_errors::{ArbError, ArbResult, DecodeError, RiskRejection};
use arb_protocol_interface::{
    AdapterRejection, AnalyticCurveProfile, AnalyticCurveSegment, DexAdapter, DiscoveredKeys,
    MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use spl_token_2022::state::Mint;

use crate::{
    decode_mint, read_pubkey, read_u64, require_discriminator, token_account_details, transfer_fee,
    CLMM_AMM_CONFIG_DISC, CPMM_POOL_DISC, CPMM_POOL_STATE_LEN, CPMM_PROGRAM_ID,
    CPMM_SWAP_BASE_INPUT_IX,
};

/// CPMM `PoolState` payload-relative offsets (`repr(C, packed)`, after the
/// 8-byte discriminator). Field order verified against the cp-swap source and
/// the deployed v0.2.0 IDL.
mod pool_layout {
    pub const AMM_CONFIG: usize = 8;
    pub const TOKEN_0_VAULT: usize = 72;
    pub const TOKEN_1_VAULT: usize = 104;
    pub const TOKEN_0_MINT: usize = 168;
    pub const TOKEN_1_MINT: usize = 200;
    pub const TOKEN_0_PROGRAM: usize = 232;
    pub const TOKEN_1_PROGRAM: usize = 264;
    pub const OBSERVATION_KEY: usize = 296;
    pub const AUTH_BUMP: usize = 328;
    pub const STATUS: usize = 329;
    pub const PROTOCOL_FEES_TOKEN_0: usize = 341;
    pub const PROTOCOL_FEES_TOKEN_1: usize = 349;
    pub const FUND_FEES_TOKEN_0: usize = 357;
    pub const FUND_FEES_TOKEN_1: usize = 365;
    pub const OPEN_TIME: usize = 373;
    pub const CREATOR_FEE_ON: usize = 389;
    pub const ENABLE_CREATOR_FEE: usize = 390;
    pub const CREATOR_FEES_TOKEN_0: usize = 397;
    pub const CREATOR_FEES_TOKEN_1: usize = 405;
}

/// CPMM `AmmConfig` byte offsets in the full account data (including the
/// 8-byte Anchor discriminator). The first three fee rates follow bump,
/// disable_create_pool, and index; create_pool_fee follows them at byte 36.
/// The deployed creator_fee_rate is at byte 108.
mod config_layout {
    pub const TRADE_FEE_RATE: usize = 12;
    pub const PROTOCOL_FEE_RATE: usize = 20;
    pub const FUND_FEE_RATE: usize = 28;
    pub const CREATOR_FEE_RATE: usize = 108;
}

/// Fee-rate denominator of the cp-swap program (`FEE_RATE_DENOMINATOR_VALUE`).
const FEE_DENOM: u128 = 1_000_000;

/// `PoolStatusBitIndex::Swap` (bit 2); a set bit disables swaps.
const STATUS_SWAP_BIT: u8 = 1 << 2;

/// `CreatorFeeOn` values from the cp-swap source.
const CREATOR_FEE_ON_BOTH: u8 = 0;
const CREATOR_FEE_ON_ONLY_TOKEN0: u8 = 1;
const CREATOR_FEE_ON_ONLY_TOKEN1: u8 = 2;

/// `AUTH_SEED` of the cp-swap program (vault and LP-mint authority PDA).
const AUTH_SEED: &[u8] = b"vault_and_lp_mint_auth_seed";
const POOL_VAULT_SEED: &[u8] = b"pool_vault";
const OBSERVATION_SEED: &[u8] = b"observation";

/// Decoded CPMM `PoolState` (only the fields the adapter consumes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpmmPoolState {
    pub amm_config: Pubkey,
    pub token_0_vault: Pubkey,
    pub token_1_vault: Pubkey,
    pub token_0_mint: Pubkey,
    pub token_1_mint: Pubkey,
    pub token_0_program: Pubkey,
    pub token_1_program: Pubkey,
    pub observation_key: Pubkey,
    pub auth_bump: u8,
    pub status: u8,
    pub open_time: u64,
    pub creator_fee_on: u8,
    pub enable_creator_fee: bool,
    pub protocol_fees: (u64, u64),
    pub fund_fees: (u64, u64),
    pub creator_fees: (u64, u64),
}

impl CpmmPoolState {
    /// Decodes the packed pool account, enforcing length and discriminator.
    pub fn decode(data: &[u8]) -> ArbResult<Self> {
        if data.len() < CPMM_POOL_STATE_LEN {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: CPMM_POOL_STATE_LEN,
                got: data.len(),
            }));
        }
        require_discriminator(data, CPMM_POOL_DISC)?;
        Ok(Self {
            amm_config: read_pubkey(data, pool_layout::AMM_CONFIG)?,
            token_0_vault: read_pubkey(data, pool_layout::TOKEN_0_VAULT)?,
            token_1_vault: read_pubkey(data, pool_layout::TOKEN_1_VAULT)?,
            token_0_mint: read_pubkey(data, pool_layout::TOKEN_0_MINT)?,
            token_1_mint: read_pubkey(data, pool_layout::TOKEN_1_MINT)?,
            token_0_program: read_pubkey(data, pool_layout::TOKEN_0_PROGRAM)?,
            token_1_program: read_pubkey(data, pool_layout::TOKEN_1_PROGRAM)?,
            observation_key: read_pubkey(data, pool_layout::OBSERVATION_KEY)?,
            auth_bump: data[pool_layout::AUTH_BUMP],
            status: data[pool_layout::STATUS],
            open_time: read_u64(data, pool_layout::OPEN_TIME)?,
            creator_fee_on: data[pool_layout::CREATOR_FEE_ON],
            enable_creator_fee: data[pool_layout::ENABLE_CREATOR_FEE] != 0,
            protocol_fees: (
                read_u64(data, pool_layout::PROTOCOL_FEES_TOKEN_0)?,
                read_u64(data, pool_layout::PROTOCOL_FEES_TOKEN_1)?,
            ),
            fund_fees: (
                read_u64(data, pool_layout::FUND_FEES_TOKEN_0)?,
                read_u64(data, pool_layout::FUND_FEES_TOKEN_1)?,
            ),
            creator_fees: (
                read_u64(data, pool_layout::CREATOR_FEES_TOKEN_0)?,
                read_u64(data, pool_layout::CREATOR_FEES_TOKEN_1)?,
            ),
        })
    }

    /// Swap enabled iff the Swap status bit is clear (`get_status_by_bit`).
    pub fn swap_enabled(&self) -> bool {
        self.status & STATUS_SWAP_BIT == 0
    }
}

/// Decoded CPMM `AmmConfig` (fee rates only; all denominated in 1e6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpmmAmmConfig {
    pub trade_fee_rate: u64,
    pub protocol_fee_rate: u64,
    pub fund_fee_rate: u64,
    pub creator_fee_rate: u64,
}

impl CpmmAmmConfig {
    pub fn decode(data: &[u8]) -> ArbResult<Self> {
        if data.len() < 8 + 116 {
            return Err(ArbError::Decode(DecodeError::TooShort {
                need: 8 + 116,
                got: data.len(),
            }));
        }
        require_discriminator(data, CLMM_AMM_CONFIG_DISC)?;
        let config = Self {
            trade_fee_rate: read_u64(data, config_layout::TRADE_FEE_RATE)?,
            protocol_fee_rate: read_u64(data, config_layout::PROTOCOL_FEE_RATE)?,
            fund_fee_rate: read_u64(data, config_layout::FUND_FEE_RATE)?,
            creator_fee_rate: read_u64(data, config_layout::CREATOR_FEE_RATE)?,
        };
        let trade_and_creator = u128::from(config.trade_fee_rate)
            .checked_add(u128::from(config.creator_fee_rate))
            .ok_or_else(|| ArbError::Protocol("CPMM trade/creator fee rate overflow".into()))?;
        let protocol_and_fund = u128::from(config.protocol_fee_rate)
            .checked_add(u128::from(config.fund_fee_rate))
            .ok_or_else(|| ArbError::Protocol("CPMM protocol/fund fee rate overflow".into()))?;
        if trade_and_creator >= FEE_DENOM || protocol_and_fund > FEE_DENOM {
            return Err(ArbError::Protocol(format!(
                "invalid CPMM AmmConfig fee rates: trade={} creator={} protocol={} fund={} denominator={}",
                config.trade_fee_rate,
                config.creator_fee_rate,
                config.protocol_fee_rate,
                config.fund_fee_rate,
                FEE_DENOM
            )));
        }
        Ok(config)
    }
}

/// Exact port of `CurveCalculator::swap_base_input` + `Fees`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpmmSwapResult {
    pub output_amount: u128,
    pub trade_fee: u128,
    pub protocol_fee: u128,
    pub fund_fee: u128,
    pub creator_fee: u128,
    pub new_input_vault: u128,
    pub new_output_vault: u128,
}

/// `ceil(amount * numerator / denominator)` with checked intermediates.
fn ceil_div(amount: u128, numerator: u128, denominator: u128) -> Option<u128> {
    amount
        .checked_mul(numerator)?
        .checked_add(denominator)?
        .checked_sub(1)?
        .checked_div(denominator)
}

/// `floor(amount * numerator / denominator)` with checked intermediates.
fn floor_div(amount: u128, numerator: u128, denominator: u128) -> Option<u128> {
    amount.checked_mul(numerator)?.checked_div(denominator)
}

/// Exact port of `Fees::split_creator_fee`:
/// `floor(total_fee * creator_rate / (trade_rate + creator_rate))`.
fn split_creator_fee(total_fee: u128, trade_fee_rate: u64, creator_fee_rate: u64) -> Option<u128> {
    floor_div(
        total_fee,
        u128::from(creator_fee_rate),
        u128::from(trade_fee_rate.checked_add(creator_fee_rate)?),
    )
}

/// Exact port of `ConstantProductCurve::swap_base_input_without_fees`
/// (floor output, checked).
fn swap_base_input_without_fees(
    input_amount: u128,
    input_vault_amount: u128,
    output_vault_amount: u128,
) -> Option<u128> {
    let numerator = input_amount.checked_mul(output_vault_amount)?;
    let denominator = input_vault_amount.checked_add(input_amount)?;
    numerator.checked_div(denominator)
}

/// Exact port of `CurveCalculator::swap_base_input`.
#[allow(clippy::too_many_arguments)]
pub fn cpmm_swap_base_input(
    input_amount: u128,
    input_vault_amount: u128,
    output_vault_amount: u128,
    trade_fee_rate: u64,
    creator_fee_rate: u64,
    protocol_fee_rate: u64,
    fund_fee_rate: u64,
    is_creator_fee_on_input: bool,
) -> Option<CpmmSwapResult> {
    let (input_amount_less_fees, trade_fee, mut creator_fee) = if is_creator_fee_on_input {
        let total_fee_rate = trade_fee_rate.checked_add(creator_fee_rate)?;
        let total_fee = ceil_div(input_amount, u128::from(total_fee_rate), FEE_DENOM)?;
        let creator_fee = split_creator_fee(total_fee, trade_fee_rate, creator_fee_rate)?;
        let trade_fee = total_fee.checked_sub(creator_fee)?;
        (input_amount.checked_sub(total_fee)?, trade_fee, creator_fee)
    } else {
        let trade_fee = ceil_div(input_amount, u128::from(trade_fee_rate), FEE_DENOM)?;
        (input_amount.checked_sub(trade_fee)?, trade_fee, 0u128)
    };

    let protocol_fee = floor_div(trade_fee, u128::from(protocol_fee_rate), FEE_DENOM)?;
    let fund_fee = floor_div(trade_fee, u128::from(fund_fee_rate), FEE_DENOM)?;

    let output_amount_swapped = swap_base_input_without_fees(
        input_amount_less_fees,
        input_vault_amount,
        output_vault_amount,
    )?;

    let output_amount = if is_creator_fee_on_input {
        output_amount_swapped
    } else {
        creator_fee = ceil_div(
            output_amount_swapped,
            u128::from(creator_fee_rate),
            FEE_DENOM,
        )?;
        output_amount_swapped.checked_sub(creator_fee)?
    };

    let new_input_vault = input_vault_amount.checked_add(input_amount_less_fees)?;
    let new_output_vault = output_vault_amount.checked_sub(output_amount_swapped)?;

    Some(CpmmSwapResult {
        output_amount,
        trade_fee,
        protocol_fee,
        fund_fee,
        creator_fee,
        new_input_vault,
        new_output_vault,
    })
}

/// Adapter for the Raydium CPMM program. [`DexAdapter`] implementation.
#[derive(Debug, Clone)]
pub struct RaydiumCpmmAdapter {
    program_id: Pubkey,
    max_slot_skew: u64,
    /// Linearization granularity the sizing hint uses for the continuous
    /// curve (there is no discrete bin step on CPMM). Purely advisory.
    depth_step_bps: u16,
}

impl RaydiumCpmmAdapter {
    pub const DEFAULT_PROGRAM_ID: Pubkey = CPMM_PROGRAM_ID;

    /// Raydium CPMM devnet program id.
    pub const DEVNET_PROGRAM_ID: Pubkey =
        Pubkey::from_str_const("DRaycpLY18LhpbydsBWbVJtxpNv9oXPgjRSfpF2bWpYb");

    pub fn new(program_id: Pubkey, max_slot_skew: u64) -> ArbResult<Self> {
        Ok(Self {
            program_id,
            max_slot_skew,
            depth_step_bps: 25,
        })
    }

    /// Default mainnet adapter.
    pub fn mainnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::new(Self::DEFAULT_PROGRAM_ID, max_slot_skew)
    }

    /// Devnet adapter.
    pub fn devnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::new(Self::DEVNET_PROGRAM_ID, max_slot_skew)
    }

    /// Decode and validate a raw `PoolState` snapshot.
    pub fn decode_pool(&self, snap: &AccountSnapshot) -> ArbResult<CpmmPoolState> {
        if snap.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }));
        }
        CpmmPoolState::decode(&snap.data)
    }

    /// Decode and validate a raw `AmmConfig` snapshot.
    pub fn decode_config(&self, snap: &AccountSnapshot) -> ArbResult<CpmmAmmConfig> {
        if snap.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }));
        }
        CpmmAmmConfig::decode(&snap.data)
    }

    fn pool(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<CpmmPoolState> {
        self.decode_pool(view.require(pool)?)
    }

    fn config(&self, state: &CpmmPoolState, view: &SnapshotView) -> ArbResult<CpmmAmmConfig> {
        self.decode_config(view.require(&state.amm_config)?)
    }

    /// Mint snapshot bytes + decoded base mint, hook-checked and
    /// owner-verified against the pool's declared token program.
    fn mint_bytes<'a>(
        &self,
        mint: &Pubkey,
        expected_owner: &Pubkey,
        view: &'a SnapshotView,
    ) -> ArbResult<(&'a [u8], Mint)> {
        decode_mint(view.require(mint)?, expected_owner)
    }

    /// `PoolState::vault_amount_without_fee`: the curve operates on vault
    /// balances net of accrued protocol+fund+creator fees on that side.
    fn net_vault_amounts(
        &self,
        state: &CpmmPoolState,
        vaults: (u64, u64),
    ) -> ArbResult<(u64, u64)> {
        let fees_0 = state
            .protocol_fees
            .0
            .checked_add(state.fund_fees.0)
            .and_then(|v| v.checked_add(state.creator_fees.0))
            .ok_or_else(|| ArbError::Protocol("cpmm fee overflow token_0".into()))?;
        let fees_1 = state
            .protocol_fees
            .1
            .checked_add(state.fund_fees.1)
            .and_then(|v| v.checked_add(state.creator_fees.1))
            .ok_or_else(|| ArbError::Protocol("cpmm fee overflow token_1".into()))?;
        let net_0 = vaults.0.checked_sub(fees_0).ok_or_else(|| {
            ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {}: token_0 vault {} below accrued fees {fees_0}",
                state.token_0_vault, vaults.0
            )))
        })?;
        let net_1 = vaults.1.checked_sub(fees_1).ok_or_else(|| {
            ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {}: token_1 vault {} below accrued fees {fees_1}",
                state.token_1_vault, vaults.1
            )))
        })?;
        Ok((net_0, net_1))
    }

    /// `PoolState::is_creator_fee_on_input` with `CreatorFeeOn` semantics;
    /// `zero_for_one` = input is token_0.
    fn is_creator_fee_on_input(
        &self,
        state: &CpmmPoolState,
        zero_for_one: bool,
    ) -> ArbResult<bool> {
        let on = match state.creator_fee_on {
            CREATOR_FEE_ON_BOTH => true,
            CREATOR_FEE_ON_ONLY_TOKEN0 => zero_for_one,
            CREATOR_FEE_ON_ONLY_TOKEN1 => !zero_for_one,
            other => {
                return Err(AdapterRejection::PoolState(format!(
                    "creator_fee_on {other} out of range"
                ))
                .into())
            }
        };
        Ok(on && state.enable_creator_fee)
    }

    fn load_quote_state<'a>(
        &self,
        pool: &Pubkey,
        view: &'a SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<QuoteState<'a>> {
        let state = self.pool(pool, view)?;
        if !state.swap_enabled() {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: swap disabled by status bitmask"
            ))
            .into());
        }
        if view.clock.unix_timestamp < i64::try_from(state.open_time).unwrap_or(i64::MAX) {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: open_time {} not reached",
                state.open_time
            ))
            .into());
        }
        let config = self.config(&state, view)?;
        let (token_0_mint_bytes, _token_0_mint) =
            self.mint_bytes(&state.token_0_mint, &state.token_0_program, view)?;
        let (token_1_mint_bytes, _token_1_mint) =
            self.mint_bytes(&state.token_1_mint, &state.token_1_program, view)?;
        let expected_vault_0 = Pubkey::find_program_address(
            &[POOL_VAULT_SEED, pool.as_ref(), state.token_0_mint.as_ref()],
            &self.program_id,
        )
        .0;
        let expected_vault_1 = Pubkey::find_program_address(
            &[POOL_VAULT_SEED, pool.as_ref(), state.token_1_mint.as_ref()],
            &self.program_id,
        )
        .0;
        if state.token_0_vault != expected_vault_0 || state.token_1_vault != expected_vault_1 {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CPMM vault PDA mismatch (expected {expected_vault_0}/{expected_vault_1}, got {}/{})",
                state.token_0_vault, state.token_1_vault
            ))
            .into());
        }

        let vault_0 = view.require(&state.token_0_vault)?;
        let vault_1 = view.require(&state.token_1_vault)?;
        let (vault_0_key, vault_0_authority, vault_0_amount, vault_0_state) =
            token_account_details(vault_0)?;
        let (vault_1_key, vault_1_authority, vault_1_amount, vault_1_state) =
            token_account_details(vault_1)?;
        if vault_0_key != state.token_0_mint || vault_1_key != state.token_1_mint {
            return Err(
                AdapterRejection::PoolState(format!("pool {pool}: vault mint mismatch")).into(),
            );
        }
        // The vault must be owned by the mint's own token program: the
        // instruction transfers via `input_token_program`, so a mismatched
        // vault would not reproduce this quote on-chain.
        if vault_0.owner != state.token_0_program || vault_1.owner != state.token_1_program {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: vault token program mismatch"
            ))
            .into());
        }
        let (expected_authority, expected_authority_bump) =
            Pubkey::find_program_address(&[AUTH_SEED], &self.program_id);
        if state.auth_bump != expected_authority_bump {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CPMM authority bump mismatch: expected {expected_authority_bump}, got {}",
                state.auth_bump
            ))
            .into());
        }
        if vault_0_authority != expected_authority || vault_1_authority != expected_authority {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CPMM vault authority does not match the program authority PDA"
            ))
            .into());
        }
        if vault_0_state != spl_token_2022::state::AccountState::Initialized
            || vault_1_state != spl_token_2022::state::AccountState::Initialized
        {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CPMM vault is uninitialized or frozen"
            ))
            .into());
        }
        let expected_observation =
            Pubkey::find_program_address(&[OBSERVATION_SEED, pool.as_ref()], &self.program_id).0;
        if state.observation_key != expected_observation {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: CPMM observation PDA mismatch: expected {expected_observation}, got {}",
                state.observation_key
            ))
            .into());
        }
        // The observation account must be owned by this program; existence
        // alone would accept an unrelated account at the declared key.
        let observation = view.require(&state.observation_key)?;
        if observation.owner != self.program_id {
            return Err(ArbError::Decode(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: observation.owner.to_string(),
            }));
        }

        let (net_0, net_1) = self.net_vault_amounts(&state, (vault_0_amount, vault_1_amount))?;
        let (in_net, out_net) = if swap_for_y.0 {
            (u128::from(net_0), u128::from(net_1))
        } else {
            (u128::from(net_1), u128::from(net_0))
        };
        Ok(QuoteState {
            state,
            config,
            token_0_mint_bytes,
            token_1_mint_bytes,
            in_net,
            out_net,
            zero_for_one: swap_for_y.0,
        })
    }

    /// Accounts whose digests form the quote provenance.
    fn digest_keys(state: &CpmmPoolState) -> Vec<Pubkey> {
        vec![
            state.amm_config,
            state.token_0_mint,
            state.token_1_mint,
            state.token_0_vault,
            state.token_1_vault,
            state.observation_key,
        ]
    }
}

struct QuoteState<'a> {
    state: CpmmPoolState,
    config: CpmmAmmConfig,
    token_0_mint_bytes: &'a [u8],
    token_1_mint_bytes: &'a [u8],
    in_net: u128,
    out_net: u128,
    zero_for_one: bool,
}

fn cpmm_execution_metrics(
    amount_in: u64,
    amount_out: u64,
    reserve_in: u128,
    reserve_out: u128,
) -> (Option<u128>, Option<u128>, Option<i32>) {
    let execution = arb_math::execution_price_x64(amount_out, amount_in);
    let spot = arb_math::price_x64_from_ratio(reserve_out, reserve_in);
    let impact = execution
        .zip(spot)
        .and_then(|(execution, spot)| arb_math::price_impact_bps_from_prices(execution, spot));
    (execution, spot, impact)
}

impl DexAdapter for RaydiumCpmmAdapter {
    fn analytic_curve_profile_rejection_reason(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<String> {
        let quote = match self.load_quote_state(pool, view, swap_for_y) {
            Ok(quote) => quote,
            Err(error) => {
                return Some(format!(
                    "Raydium CPMM quote state unavailable while checking Token-2022 schedules: {error}"
                ));
            }
        };
        let (input_mint, input_bytes, output_mint, output_bytes) = if quote.zero_for_one {
            (
                quote.state.token_0_mint,
                quote.token_0_mint_bytes,
                quote.state.token_1_mint,
                quote.token_1_mint_bytes,
            )
        } else {
            (
                quote.state.token_1_mint,
                quote.token_1_mint_bytes,
                quote.state.token_0_mint,
                quote.token_0_mint_bytes,
            )
        };

        for (side, mint, bytes) in [
            ("input", input_mint, input_bytes),
            ("output", output_mint, output_bytes),
        ] {
            match crate::transfer_fee_schedule(bytes, view.clock.epoch) {
                Err(error) => {
                    return Some(format!(
                        "Raydium CPMM {side} mint {mint} Token-2022 transfer-fee schedule decode failed at clock_epoch={}: {error}",
                        view.clock.epoch
                    ));
                }
                Ok(Some((schedule_epoch, basis_points, maximum_fee)))
                    if basis_points > 0 && maximum_fee > 0 =>
                {
                    return Some(format!(
                        "Raydium CPMM {side} mint {mint} has an active Token-2022 transfer-fee schedule (clock_epoch={}, schedule_epoch={schedule_epoch}, basis_points={basis_points}, maximum_fee_raw={maximum_fee}); exact quotes apply the amount-dependent ceil/cap fee, but analytical sizing rejects this unsegmented staircase",
                        view.clock.epoch
                    ));
                }
                Ok(Some(_)) | Ok(None) => {}
            }
        }
        None
    }
    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        let quote = self.load_quote_state(pool, view, swap_for_y).ok()?;
        let input_transfer_fee = transfer_fee(
            if quote.zero_for_one {
                quote.token_0_mint_bytes
            } else {
                quote.token_1_mint_bytes
            },
            view.clock.epoch,
            u64::MAX,
        )
        .ok()?;
        let output_transfer_fee = transfer_fee(
            if quote.zero_for_one {
                quote.token_1_mint_bytes
            } else {
                quote.token_0_mint_bytes
            },
            view.clock.epoch,
            u64::MAX,
        )
        .ok()?;
        if input_transfer_fee != 0 || output_transfer_fee != 0 {
            return None;
        }

        let denominator = FEE_DENOM;
        let creator_enabled = quote.state.enable_creator_fee;
        let creator_on_input = self
            .is_creator_fee_on_input(&quote.state, quote.zero_for_one)
            .ok()?;
        let creator_rate = if creator_enabled {
            u128::from(quote.config.creator_fee_rate)
        } else {
            0
        };
        let input_fee_rate = u128::from(quote.config.trade_fee_rate)
            .checked_add(if creator_on_input { creator_rate } else { 0 })?;
        let output_fee_rate = if creator_enabled && !creator_on_input {
            creator_rate
        } else {
            0
        };
        let input_keep = denominator.checked_sub(input_fee_rate)?;
        let output_keep = denominator.checked_sub(output_fee_rate)?;
        if quote.in_net == 0 || quote.out_net == 0 || input_keep == 0 || output_keep == 0 {
            return None;
        }

        // Trade fee is charged on input. Creator fee is either folded into
        // the same input fee or deducted from output, matching the pinned
        // cp-swap source semantics. Protocol/fund fee splits do not alter
        // trader net output and must not be charged a second time.
        let marginal_rate_num = quote
            .out_net
            .checked_mul(input_keep)?
            .checked_mul(output_keep)?;
        let marginal_rate_den = quote
            .in_net
            .checked_mul(denominator)?
            .checked_mul(denominator)?;
        let (virtual_input_reserve_num, virtual_input_reserve_den) = if input_keep == denominator {
            (quote.in_net, 1)
        } else {
            (quote.in_net.checked_mul(denominator)?, input_keep)
        };

        Some(AnalyticCurveProfile {
            segments: vec![AnalyticCurveSegment {
                fee_rate: None,
                volatility_fee_state: None,
                input_start: 0,
                output_start: 0,
                input_capacity: u128::MAX,
                marginal_rate_num,
                marginal_rate_den,
                virtual_input_reserve_num,
                virtual_input_reserve_den,
            }],
            monotone_concave: true,
            complete: true,
        })
    }

    fn mechanism(&self, _pool: &Pubkey, _view: &SnapshotView) -> PoolMechanism {
        PoolMechanism::ConstantProduct
    }

    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = self.pool(pool, view)?;
        Ok(TokenPair {
            x: state.token_0_mint,
            y: state.token_1_mint,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let state = self.pool(pool, view)?;
        let program = if state.token_0_mint == *mint {
            state.token_0_program
        } else if state.token_1_mint == *mint {
            state.token_1_program
        } else {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is not token_0 or token_1"
            )));
        };
        let (_bytes, base) = self.mint_bytes(mint, &program, view)?;
        Ok(MintIdentity {
            token_program: program,
            decimals: base.decimals,
        })
    }

    fn discover_account_keys(
        &self,
        pool: &Pubkey,
        bootstrap: &SnapshotView,
        _swap_for_y: SwapForY,
    ) -> ArbResult<DiscoveredKeys> {
        let state = self.pool(pool, bootstrap)?;
        let required = vec![
            *pool,
            state.amm_config,
            state.token_0_mint,
            state.token_1_mint,
            state.token_0_vault,
            state.token_1_vault,
            state.observation_key,
        ];
        Ok(DiscoveredKeys {
            required,
            optional: vec![],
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

        let loaded = self.load_quote_state(pool, view, swap_for_y)?;
        let epoch = view.clock.epoch;

        let (in_mint_bytes, out_mint_bytes) = if loaded.zero_for_one {
            (&loaded.token_0_mint_bytes, &loaded.token_1_mint_bytes)
        } else {
            (&loaded.token_1_mint_bytes, &loaded.token_0_mint_bytes)
        };

        // Input-side token-2022 transfer fee: the pool receives
        // `actual_amount_in = amount_in - transfer_fee`.
        let in_transfer_fee = transfer_fee(in_mint_bytes, epoch, amount_in)?;
        let actual_amount_in =
            u128::from(amount_in.checked_sub(in_transfer_fee).ok_or_else(|| {
                AdapterRejection::PoolState(format!(
                    "pool {pool}: input transfer fee exceeds input amount"
                ))
            })?);
        if actual_amount_in == 0 {
            return Err(AdapterRejection::PoolState(format!(
                "pool {pool}: input transfer fee consumes the entire amount"
            ))
            .into());
        }

        // `adjust_creator_fee_rate`: zero when the pool has creator fees off.
        let creator_fee_rate = if loaded.state.enable_creator_fee {
            loaded.config.creator_fee_rate
        } else {
            0
        };
        let is_creator_fee_on_input =
            self.is_creator_fee_on_input(&loaded.state, loaded.zero_for_one)?;

        let result = cpmm_swap_base_input(
            actual_amount_in,
            loaded.in_net,
            loaded.out_net,
            loaded.config.trade_fee_rate,
            creator_fee_rate,
            loaded.config.protocol_fee_rate,
            loaded.config.fund_fee_rate,
            is_creator_fee_on_input,
        )
        .ok_or_else(|| ArbError::Protocol(format!("pool {pool}: cpmm curve rejected the swap")))?;

        let gross_out = u64::try_from(result.output_amount)
            .map_err(|_| AdapterRejection::PoolState("output overflows u64".into()))?;

        // Output-side transfer fee: the swapper receives the net amount.
        let out_transfer_fee = transfer_fee(out_mint_bytes, epoch, gross_out)?;
        let amount_out = gross_out.checked_sub(out_transfer_fee).ok_or_else(|| {
            ArbError::Protocol(format!("pool {pool}: output transfer fee exceeds output"))
        })?;

        let (execution_price_x64, spot_price_x64, price_impact_bps) =
            cpmm_execution_metrics(amount_in, amount_out, loaded.in_net, loaded.out_net);

        let state = &loaded.state;
        let (input_mint, output_mint) = if loaded.zero_for_one {
            (state.token_0_mint, state.token_1_mint)
        } else {
            (state.token_1_mint, state.token_0_mint)
        };
        let fee_mint = input_mint;
        let creator_fee_mint = if is_creator_fee_on_input {
            input_mint
        } else {
            output_mint
        };
        let protocol_fee_raw = result
            .protocol_fee
            .checked_add(result.fund_fee)
            .ok_or_else(|| ArbError::Protocol("cpmm: protocol fee overflow".into()))?;
        let lp_fee_raw = result
            .trade_fee
            .checked_sub(protocol_fee_raw)
            .ok_or_else(|| ArbError::Protocol("cpmm: protocol fee exceeds trade fee".into()))?;
        let lp_fee = u64::try_from(lp_fee_raw)
            .map_err(|_| ArbError::Protocol("cpmm: LP fee exceeds u64".into()))?;
        let protocol_fee = u64::try_from(protocol_fee_raw)
            .map_err(|_| ArbError::Protocol("cpmm: protocol fee exceeds u64".into()))?;
        let creator_fee = u64::try_from(result.creator_fee)
            .map_err(|_| ArbError::Protocol("cpmm: creator fee exceeds u64".into()))?;

        let mut required_accounts = Self::digest_keys(state);
        required_accounts.push(*pool);
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ProtocolQuote {
            amount_out,
            consumed_input: amount_in,
            fee: lp_fee,
            fee_mint,
            protocol_fee,
            creator_fee,
            creator_fee_mint,
            creator_fee_on_output: !is_creator_fee_on_input,
            input_transfer_fee: in_transfer_fee,
            output_transfer_fee: out_transfer_fee,
            execution_price_x64,
            spot_price_x64,
            price_impact_bps,
            next_initialized_tick: None,
            swap_for_y,
            end_bin: None,
            traversed_aux_accounts: vec![state.amm_config, state.observation_key],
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
        let loaded = self.load_quote_state(pool, view, swap_for_y).ok()?;
        if loaded.in_net == 0 || loaded.out_net == 0 {
            return None;
        }
        // Advisory sizing hint for the continuous curve:
        // - marginal rate is the exact spot ratio `out_net / in_net`;
        // - `absorbable_input = in_net`, the input that extracts exactly half
        //   the output vault (the curve is asymptotic: draining it fully
        //   requires unbounded input);
        // - `first_step_depth` is the exact input that moves the spot price by
        //   `depth_step_bps` (advisory linearization granularity):
        //   in = in_net * (num - den) / (sqrt(num*den) + den) for the
        //   step multiplier `num / den = 1 + step_bps / 10_000`.
        let rate = (loaded.out_net, loaded.in_net);
        let absorbable_input = loaded.in_net;
        let stepped_num = loaded.in_net.checked_mul(u128::from(
            10_000u32.checked_add(u32::from(self.depth_step_bps))?,
        ))?;
        let stepped_den = loaded.in_net.checked_mul(10_000)?;
        let num_minus_den = stepped_num.checked_sub(stepped_den)?;
        let sqrt_prod = isqrt_u128(stepped_num.checked_mul(stepped_den)?)?;
        let first_step_depth = u64::try_from(mul_floor(
            num_minus_den,
            stepped_den,
            sqrt_prod.checked_add(stepped_den)?,
        )?)
        .ok()?;
        Some(PoolDepth {
            absorbable_input,
            marginal_rate: rate,
            first_step_depth,
            step_bps: self.depth_step_bps,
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

        // Parity guard: the state this instruction is built from must be
        // bit-identical to the state the quote was computed from.
        let mut current_digests: Vec<(Pubkey, u64)> = quote
            .required_accounts
            .iter()
            .map(|key| {
                view.require(key)
                    .map(|s| (s.pubkey, s.data_digest()))
                    .map_err(ArbError::from)
            })
            .collect::<ArbResult<Vec<_>>>()?;
        current_digests.sort_unstable();
        if current_digests != quote.provenance.account_digests {
            return Err(ArbError::Protocol(
                "quote provenance drifted from current snapshot state; re-quote required".into(),
            ));
        }

        let state = self.pool(pool, view)?;
        let zero_for_one = quote.swap_for_y.0;
        let (input_vault, output_vault, input_mint, output_mint, input_program, output_program) =
            if zero_for_one {
                (
                    state.token_0_vault,
                    state.token_1_vault,
                    state.token_0_mint,
                    state.token_1_mint,
                    state.token_0_program,
                    state.token_1_program,
                )
            } else {
                (
                    state.token_1_vault,
                    state.token_0_vault,
                    state.token_1_mint,
                    state.token_0_mint,
                    state.token_1_program,
                    state.token_0_program,
                )
            };

        let (authority, _bump) = Pubkey::find_program_address(&[AUTH_SEED], &self.program_id);

        let accounts = vec![
            AccountMeta::new_readonly(*user, true),
            AccountMeta::new_readonly(authority, false),
            AccountMeta::new_readonly(state.amm_config, false),
            AccountMeta::new(*pool, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new(input_vault, false),
            AccountMeta::new(output_vault, false),
            AccountMeta::new_readonly(input_program, false),
            AccountMeta::new_readonly(output_program, false),
            AccountMeta::new_readonly(input_mint, false),
            AccountMeta::new_readonly(output_mint, false),
            AccountMeta::new(state.observation_key, false),
        ];

        // cp-swap checks minimum_amount_out against amount_out after the
        // output Token-2022 transfer fee. Keep this threshold in net receipt
        // units; converting it to gross makes the on-chain slippage check too
        // strict for output mints with transfer fees.
        let mut data = CPMM_SWAP_BASE_INPUT_IX.to_vec();
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());

        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

fn mul_floor(a: u128, b: u128, d: u128) -> Option<u128> {
    a.checked_mul(b)?.checked_div(d)
}

/// Exact integer square root (Newton), floor of the true root.
pub(crate) fn isqrt_u128(n: u128) -> Option<u128> {
    if n == 0 {
        return Some(0);
    }
    if n == u128::MAX {
        return Some((1u128 << 64) - 1);
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    Some(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amm_config_decoder_uses_full_account_offsets_not_payload_relative_offsets() {
        let mut data = vec![0u8; 236];
        data[..8].copy_from_slice(&CLMM_AMM_CONFIG_DISC);

        // Anchor account layout: discriminator (8), bump (1), disable flag (1),
        // index (2), then trade/protocol/fund rates. create_pool_fee starts at 36.
        data[12..20].copy_from_slice(&10_000u64.to_le_bytes());
        data[20..28].copy_from_slice(&500_000u64.to_le_bytes());
        data[28..36].copy_from_slice(&100_000u64.to_le_bytes());
        data[36..44].copy_from_slice(&150_000_000u64.to_le_bytes());
        data[108..116].copy_from_slice(&2_500u64.to_le_bytes());

        let decoded = CpmmAmmConfig::decode(&data).expect("valid AmmConfig");
        assert_eq!(decoded.trade_fee_rate, 10_000);
        assert_eq!(decoded.protocol_fee_rate, 500_000);
        assert_eq!(decoded.fund_fee_rate, 100_000);
        assert_eq!(decoded.creator_fee_rate, 2_500);
        assert!(
            decoded.protocol_fee_rate + decoded.fund_fee_rate <= 1_000_000,
            "protocol/fund fee shares must be fractions of trade_fee, not create_pool_fee"
        );

        data[0] ^= 0xff;
        assert!(CpmmAmmConfig::decode(&data).is_err());
    }

    #[test]
    fn amm_config_decoder_rejects_fee_splits_above_program_limits() {
        let mut data = vec![0u8; 236];
        data[..8].copy_from_slice(&CLMM_AMM_CONFIG_DISC);
        data[12..20].copy_from_slice(&10_000u64.to_le_bytes());
        data[20..28].copy_from_slice(&600_000u64.to_le_bytes());
        data[28..36].copy_from_slice(&500_000u64.to_le_bytes());
        data[36..44].copy_from_slice(&150_000_000u64.to_le_bytes());
        data[108..116].copy_from_slice(&2_500u64.to_le_bytes());

        let error = CpmmAmmConfig::decode(&data).expect_err("invalid protocol/fund split");
        assert!(error
            .to_string()
            .contains("invalid CPMM AmmConfig fee rates"));

        data[20..28].copy_from_slice(&120_000u64.to_le_bytes());
        data[28..36].copy_from_slice(&150_000u64.to_le_bytes());
        data[12..20].copy_from_slice(&999_000u64.to_le_bytes());
        let error = CpmmAmmConfig::decode(&data).expect_err("invalid trade/creator sum");
        assert!(error
            .to_string()
            .contains("invalid CPMM AmmConfig fee rates"));
    }

    #[test]
    fn fees_match_program_rounding() {
        // trade fee: ceil(1000 * 2500 / 1e6) = ceil(2.5) = 3
        let trade = ceil_div(1000, 2500, FEE_DENOM).expect("ok");
        assert_eq!(trade, 3);
        // protocol fee: floor(3 * 120000 / 1e6) = 0
        let protocol = floor_div(trade, 120_000, FEE_DENOM).expect("ok");
        assert_eq!(protocol, 0);
        // split: floor(total * creator / (trade + creator))
        assert_eq!(split_creator_fee(9, 2500, 2500), Some(4));
    }

    #[test]
    fn golden_cp_swap_vectors_match_within_one_raw_unit() {
        // raydium-io/raydium-cp-swap `constant_product.rs` `constant_product_swap_rounding`,
        // evaluated on one in-memory reserve snapshot per row.
        let cases: &[(u128, u128, u128, u128)] = &[
            (10, 4_000_000, 70_000_000_000, 174_999),
            (10, 20_000, 30_000, 14),
            (10, 20_000 - 10, 30_000, 15),
            (100, 60_000, 30_000, 49),
            (98, 60_000, 30_000, 48),
        ];
        for (source, in_vault, out_vault, expected) in cases {
            let out = swap_base_input_without_fees(*source, *in_vault, *out_vault).expect("ok");
            assert!(
                out.abs_diff(*expected) <= 1,
                "case {source}/{in_vault}/{out_vault}: {out} vs {expected}"
            );
        }
    }

    #[test]
    fn curve_matches_official_test_vectors() {
        // From cp-swap constant_product.rs `constant_product_swap_rounding`:
        // (source, in_vault, out_vault) -> out
        let cases: &[(u128, u128, u128, u128)] = &[
            (10, 4_000_000, 70_000_000_000, 174_999),
            (10, 20_000, 30_000, 14),
            (10, 20_000 - 10, 30_000, 15),
            (100, 60_000, 30_000, 49),
            (98, 60_000, 30_000, 48),
        ];
        for (source, in_vault, out_vault, expected) in cases {
            let out = swap_base_input_without_fees(*source, *in_vault, *out_vault).expect("ok");
            assert_eq!(out, *expected, "case {source}/{in_vault}/{out_vault}");
        }
    }

    #[test]
    fn full_swap_result_protocol_share() {
        // 1% trade fee, no creator fee, 50% to protocol.
        let r = cpmm_swap_base_input(
            1_000_000,
            100_000_000,
            300_000_000,
            10_000,
            0,
            500_000,
            0,
            false,
        )
        .expect("ok");
        assert_eq!(r.trade_fee, 10_000);
        assert_eq!(r.protocol_fee, 5_000);
        assert_eq!(r.fund_fee, 0);
        let expected_out = 990_000u128 * 300_000_000 / 100_990_000;
        assert_eq!(r.output_amount, expected_out);
        assert_eq!(r.creator_fee, 0);
    }

    #[test]
    fn full_swap_result_creator_fee_on_input() {
        // 1% trade + 0.5% creator on input: total = ceil(1e6 * 15000 / 1e6) = 15000
        // creator share = floor(15000 * 5000 / 15000) = 5000, trade = 10000
        let r = cpmm_swap_base_input(
            1_000_000,
            100_000_000,
            300_000_000,
            10_000,
            5_000,
            500_000,
            0,
            true,
        )
        .expect("ok");
        assert_eq!(r.trade_fee, 10_000);
        assert_eq!(r.creator_fee, 5_000);
        assert_eq!(r.protocol_fee, 5_000);
        let expected_out = 985_000u128 * 300_000_000 / 100_985_000;
        assert_eq!(r.output_amount, expected_out);
    }

    #[test]
    fn full_swap_result_creator_fee_on_output() {
        // The trade fee is charged on input; the independent creator fee is
        // charged on the gross output when creator_fee_on selects output.
        let r = cpmm_swap_base_input(
            1_000_000,
            100_000_000,
            300_000_000,
            10_000,
            5_000,
            500_000,
            0,
            false,
        )
        .expect("output-side creator fee quote");

        let expected_swapped_out = 990_000u128 * 300_000_000 / (100_000_000u128 + 990_000);
        let expected_creator_fee =
            ceil_div(expected_swapped_out, 5_000, FEE_DENOM).expect("creator fee");
        assert_eq!(r.trade_fee, 10_000);
        assert_eq!(r.protocol_fee, 5_000);
        assert_eq!(r.fund_fee, 0);
        assert_eq!(r.creator_fee, expected_creator_fee);
        assert_eq!(r.output_amount, expected_swapped_out - expected_creator_fee);
        // The full curve output leaves the vault; creator fee is accrued
        // separately and is not part of the LP/protocol trade-fee split.
        assert_eq!(r.new_output_vault, 300_000_000 - expected_swapped_out);
    }

    #[test]
    fn depth_profile_half_output_semantics() {
        let in_net = 1_000_000u128;
        let out_net = 3_000_000u128;
        // in = in_net extracts exactly half of out: in*out/(in_net+in) = out/2
        let drained = swap_base_input_without_fees(in_net, in_net, out_net).expect("ok");
        assert_eq!(drained, out_net / 2);
    }

    #[test]
    fn isqrt_matches_floor() {
        assert_eq!(isqrt_u128(0), Some(0));
        assert_eq!(isqrt_u128(15), Some(3));
        assert_eq!(isqrt_u128(16), Some(4));
        assert_eq!(isqrt_u128(u128::MAX), Some(isqrt_u128(u128::MAX).unwrap()));
    }
}

#[cfg(test)]
mod price_impact_tests {
    use super::cpmm_execution_metrics;

    const Q64: u128 = 1u128 << 64;

    #[test]
    fn cpmm_execution_price_is_compared_with_net_reserve_spot() {
        let (execution, spot, impact) = cpmm_execution_metrics(10, 9, 100, 100);
        assert_eq!(execution, Some(9 * Q64 / 10));
        assert_eq!(spot, Some(Q64));
        assert_eq!(impact, Some(1_000));
    }
}
