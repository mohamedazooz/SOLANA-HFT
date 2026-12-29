#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Meteora DAMM v1 (legacy Dynamic AMM) adapter.
//!
//! Source of truth (pinned, retrieved 2026-12-22):
//! - Repository `MeteoraAg/damm-v1-sdk` at
//!   `5386170f55d32deed0b4a128a36fd6a34d339610`.
//! - Quote: `dynamic-amm-quote/src/lib.rs::compute_quote` and
//!   `dynamic-amm-quote/src/math/constant_product.rs`, which delegates the
//!   curve to `spl-token-swap`'s constant-product `swap` (fair-ceiling
//!   division via `spl-math` `CheckedCeilDiv`, ported exactly below).
//! - Account layouts: `programs/dynamic-amm/src/state.rs` (`Pool`,
//!   `PoolFees::calculate_fee`, `Bootstrapping`, `PartnerInfo`) and
//!   `programs/dynamic-vault/src/state.rs` (`Vault`, `LockedProfitTracker`),
//!   cross-checked against the canonical TS-client IDL
//!   (`ts-client/src/amm/idl.json`, metadata `amm 0.5.7`) captured in the
//!   solana-info knowledge tree.
//! - Swap instruction: IDL `swap` (discriminator
//!   `[248,198,158,145,225,117,135,200]`, args `in_amount: u64`,
//!   `minimum_out_amount: u64`, 15 accounts) and
//!   `programs/dynamic-amm/src/instructions/swap.rs`.
//!
//! Scope limits (fail-closed, by design):
//! - **ConstantProduct pools only.** `CurveType::Stable` pools decode but
//!   every quote rejects: stable/depeg math lives in the upstream quote
//!   crate's `stable_swap`/`depeg` modules and needs its own differential
//!   vectors before it can be ported safely.
//! - **Partner fee must be zero.** `PartnerInfo.fee_numerator` is not
//!   modeled by the pinned quote crate; pools with a non-zero partner fee
//!   numerator reject instead of silently quoting a possibly-wrong fee.
//! - **Classic SPL Token mints only.** The pinned quote crate has no
//!   Token-2022 handling and the legacy program predates it; mints owned
//!   by Token-2022 (or any non-SPL program) reject.
//! - The on-chain processor is not in the public repo (interface stubs
//!   only), so on-chain parity for partner-fee treatment remains a
//!   follow-up for LiteSVM/simulation differential runs against the
//!   deployed program.

use arb_errors::{ArbError, ArbResult, DecodeError, RiskRejection};
use arb_protocol_interface::{
    spl_mint_decimals, AdapterVerificationStatus, BoundaryFill, DepthBoundary, DexAdapter,
    DiscoveredKeys, MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

/// Explicit differential-verification gate status.
/// Pinned `dynamic-amm-quote` math is reference-tested in raw integer units,
/// but on-chain processor parity (e.g. LiteSVM) has not been executed yet.
pub const VERIFICATION_STATUS: AdapterVerificationStatus =
    AdapterVerificationStatus::ReferenceTested;

/// Meteora DAMM v1 mainnet program (`declare_id!` of `dynamic-amm` 0.6.1).
pub const DAMM_V1_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB");

/// Dynamic Vault program (`PROGRAM_ID` in the official Dynamic Vault docs).
pub const DYNAMIC_VAULT_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("24Uqj9JCLxUeoC3hGfh5W3s9FM9uCHDS2SG3LYwBpyTi");

/// Classic SPL Token program. DAMM v1 pools predate Token-2022; see the
/// crate-level scope limits.
const SPL_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

/// Anchor discriminator of the `Pool` account (`account:Pool`).
pub const POOL_DISCRIMINATOR: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];
/// Anchor discriminator of the `Vault` account (`account:Vault`).
pub const VAULT_DISCRIMINATOR: [u8; 8] = [211, 8, 232, 43, 2, 152, 117, 119];
/// Anchor discriminator of the `swap` instruction (`global:swap`),
/// identical in the IDL and `sha256("global:swap")[..8]`.
const SWAP_DISCRIMINATOR: [u8; 8] = [248, 198, 158, 145, 225, 117, 135, 200];

/// Minimum serialized `Pool` length carrying the `curve_type` tag
/// (8-byte discriminator + all fields through `CurveType`).
const POOL_MIN_LEN: usize = 875;
/// Serialized `Vault` length through `LockedProfitTracker`.
const VAULT_MIN_LEN: usize = 1227;
/// `LOCKED_PROFIT_DEGRADATION_DENOMINATOR` (dynamic-vault `state.rs`).
const LOCKED_PROFIT_DEGRADATION_DENOMINATOR: u128 = 1_000_000_000_000;
/// `VAULT_VERSION_TRACKED_LP_SUPPLY`.
const VAULT_VERSION_TRACKED_LP_SUPPLY: u8 = 1;

const ACTIVATION_TYPE_SLOT: u8 = 0;
const ACTIVATION_TYPE_TIMESTAMP: u8 = 1;

/// Decoded subset of the DAMM v1 `Pool` account needed for quoting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolState {
    /// Mint of token A, the first side of the pair.
    pub token_a_mint: Pubkey,
    /// Mint of token B, the second side of the pair.
    pub token_b_mint: Pubkey,
    /// Dynamic Vault account holding token A for this pool.
    pub a_vault: Pubkey,
    /// Dynamic Vault account holding token B for this pool.
    pub b_vault: Pubkey,
    /// LP mint of the token A vault.
    pub a_vault_lp: Pubkey,
    /// LP mint of the token B vault.
    pub b_vault_lp: Pubkey,
    /// Whether the pool is enabled for swaps.
    pub enabled: bool,
    /// Token account receiving protocol fees in token A.
    pub protocol_token_a_fee: Pubkey,
    /// Token account receiving protocol fees in token B.
    pub protocol_token_b_fee: Pubkey,
    /// Numerator of the pool trade-fee fraction.
    pub trade_fee_numerator: u64,
    /// Denominator of the pool trade-fee fraction.
    pub trade_fee_denominator: u64,
    /// Numerator of the protocol share of the trade fee.
    pub protocol_fee_numerator: u64,
    /// Denominator of the protocol share of the trade fee.
    pub protocol_fee_denominator: u64,
    /// Slot or timestamp (per `activation_type`) at which the pool activates.
    pub activation_point: u64,
    /// `ActivationType` tag: whether `activation_point` is a slot or a timestamp.
    pub activation_type: u8,
    /// Partner-fee numerator; non-zero values are rejected fail-closed
    /// because partner fees are not modelled by this adapter.
    pub partner_fee_numerator: u64,
    /// Whether the pool uses the stable curve (`CurveType` tag 1) rather
    /// than the constant-product curve; stable pools are rejected.
    pub is_stable_curve: bool,
}

/// Decoded subset of the Dynamic Vault `Vault` account needed for quoting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultState {
    /// Total tokens held by the vault's token account as last reported.
    pub total_amount: u64,
    /// Token account holding the vault's underlying tokens.
    pub token_vault: Pubkey,
    /// Mint of the vault's underlying token.
    pub token_mint: Pubkey,
    /// LP mint representing shares of this vault.
    pub lp_mint: Pubkey,
    /// Vault layout version; version 1 tracks LP supply internally.
    pub version: u8,
    /// Tracked LP supply for version-1 vaults.
    pub total_lp_supply: u64,
    /// Locked profit recorded at the last report, still degrading linearly.
    pub last_updated_locked_profit: u64,
    /// Unix timestamp of the last locked-profit report.
    pub last_report: u64,
    /// Per-second locked-profit degradation numerator over the 1e12 window.
    pub locked_profit_degradation: u64,
}

fn malformed(field: &'static str, reason: String) -> ArbError {
    ArbError::Decode(DecodeError::Malformed { field, reason })
}

fn read_u64(data: &[u8], offset: usize, _field: &'static str) -> ArbResult<u64> {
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
    Ok(Pubkey::new_from_array(bytes.try_into().map_err(|_| {
        ArbError::Decode(DecodeError::TooShort {
            need: offset + 32,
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

/// Decode a `Pool` account from raw bytes (owner checked by the caller).
///
/// Layout mirrors `programs/dynamic-amm/src/state.rs` serialized with
/// Anchor (discriminator, then fields in declaration order; enums are a
/// single tag byte, `bool` one byte, no alignment padding).
pub fn decode_pool(data: &[u8]) -> ArbResult<PoolState> {
    if data.len() < POOL_MIN_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: POOL_MIN_LEN,
            got: data.len(),
        }));
    }
    if data[..8] != POOL_DISCRIMINATOR {
        return Err(malformed(
            "pool_discriminator",
            "account is not a DAMM v1 Pool".into(),
        ));
    }
    // Offsets are relative to the 8-byte discriminator (see state.rs).
    let token_a_mint = read_pubkey(data, 40)?;
    let token_b_mint = read_pubkey(data, 72)?;
    let a_vault = read_pubkey(data, 104)?;
    let b_vault = read_pubkey(data, 136)?;
    let a_vault_lp = read_pubkey(data, 168)?;
    let b_vault_lp = read_pubkey(data, 200)?;
    let enabled = read_u8(data, 233)? != 0;
    let protocol_token_a_fee = read_pubkey(data, 234)?;
    let protocol_token_b_fee = read_pubkey(data, 266)?;
    let trade_fee_numerator = read_u64(data, 330, "trade_fee_numerator")?;
    let trade_fee_denominator = read_u64(data, 338, "trade_fee_denominator")?;
    let protocol_fee_numerator = read_u64(data, 346, "protocol_fee_numerator")?;
    let protocol_fee_denominator = read_u64(data, 354, "protocol_fee_denominator")?;
    let activation_point = read_u64(data, 403, "activation_point")?;
    let activation_type = read_u8(data, 475)?;
    let partner_fee_numerator = read_u64(data, 476, "partner_fee_numerator")?;
    let curve_tag = read_u8(data, 874)?;
    let is_stable_curve = match curve_tag {
        0 => false,
        1 => true,
        other => {
            return Err(malformed(
                "curve_type",
                format!("unknown CurveType tag {other}"),
            ))
        }
    };
    Ok(PoolState {
        token_a_mint,
        token_b_mint,
        a_vault,
        b_vault,
        a_vault_lp,
        b_vault_lp,
        enabled,
        protocol_token_a_fee,
        protocol_token_b_fee,
        trade_fee_numerator,
        trade_fee_denominator,
        protocol_fee_numerator,
        protocol_fee_denominator,
        activation_point,
        activation_type,
        partner_fee_numerator,
        is_stable_curve,
    })
}

/// Decode a `Vault` account from raw bytes (owner checked by the caller).
pub fn decode_vault(data: &[u8]) -> ArbResult<VaultState> {
    if data.len() < VAULT_MIN_LEN {
        return Err(ArbError::Decode(DecodeError::TooShort {
            need: VAULT_MIN_LEN,
            got: data.len(),
        }));
    }
    if data[..8] != VAULT_DISCRIMINATOR {
        return Err(malformed(
            "vault_discriminator",
            "account is not a Dynamic Vault Vault".into(),
        ));
    }
    Ok(VaultState {
        total_amount: read_u64(data, 11, "vault_total_amount")?,
        token_vault: read_pubkey(data, 19)?,
        token_mint: read_pubkey(data, 83)?,
        lp_mint: read_pubkey(data, 115)?,
        version: read_u8(data, 1075)?,
        total_lp_supply: read_u64(data, 1076, "vault_total_lp_supply")?,
        last_updated_locked_profit: read_u64(data, 1203, "last_updated_locked_profit")?,
        last_report: read_u64(data, 1211, "last_report")?,
        locked_profit_degradation: read_u64(data, 1219, "locked_profit_degradation")?,
    })
}

/// `PoolFees::calculate_fee` (upstream `state.rs`): floor division with a
/// one-unit minimum fee for non-zero trades whose fee would round to 0.
fn calculate_fee(token_amount: u128, numerator: u128, denominator: u128) -> Option<u128> {
    if numerator == 0 || token_amount == 0 {
        return Some(0);
    }
    let fee = token_amount
        .checked_mul(numerator)?
        .checked_div(denominator)?;
    Some(if fee == 0 { 1 } else { fee })
}

impl VaultState {
    /// `Vault::get_lp_supply`: tracked supply for version-1 vaults
    /// (must not be below the LP mint supply), mint supply otherwise.
    fn lp_supply(&self, lp_mint_supply: u64) -> Option<u64> {
        if self.version == VAULT_VERSION_TRACKED_LP_SUPPLY {
            if self.total_lp_supply < lp_mint_supply {
                return None;
            }
            Some(self.total_lp_supply)
        } else {
            Some(lp_mint_supply)
        }
    }

    /// `LockedProfitTracker::calculate_locked_profit` (Yearn-style linear
    /// degradation over the 1e12-denominator window).
    fn locked_profit(&self, current_time: u64) -> Option<u64> {
        let duration = u128::from(current_time.checked_sub(self.last_report)?);
        let locked_fund_ratio = duration.checked_mul(u128::from(self.locked_profit_degradation))?;
        if locked_fund_ratio > LOCKED_PROFIT_DEGRADATION_DENOMINATOR {
            return Some(0);
        }
        let locked = u128::from(self.last_updated_locked_profit)
            .checked_mul(LOCKED_PROFIT_DEGRADATION_DENOMINATOR - locked_fund_ratio)?
            .checked_div(LOCKED_PROFIT_DEGRADATION_DENOMINATOR)?;
        u64::try_from(locked).ok()
    }

    fn unlocked_amount(&self, current_time: u64, total_amount: u64) -> Option<u64> {
        total_amount.checked_sub(self.locked_profit(current_time)?)
    }

    /// `Vault::get_amount_by_share` with an explicit total (the upstream
    /// mutates `total_amount` in `compute_quote` before re-pricing).
    fn amount_by_share(
        &self,
        current_time: u64,
        total_amount: u64,
        share: u64,
        total_supply: u64,
    ) -> Option<u64> {
        let unlocked = self.unlocked_amount(current_time, total_amount)?;
        u64::try_from(
            u128::from(share)
                .checked_mul(u128::from(unlocked))?
                .checked_div(u128::from(total_supply))?,
        )
        .ok()
    }

    /// `Vault::get_unmint_amount`: LP tokens minted for `out_token`.
    fn unmint_amount(&self, current_time: u64, out_token: u64, total_supply: u64) -> Option<u64> {
        let unlocked = self.unlocked_amount(current_time, self.total_amount)?;
        u64::try_from(
            u128::from(out_token)
                .checked_mul(u128::from(total_supply))?
                .checked_div(u128::from(unlocked))?,
        )
        .ok()
    }
}

/// `spl-math` `CheckedCeilDiv` for `u128`, ported exactly: returns
/// `(ceil(a / b), minimal divisor achieving that quotient)`, failing when
/// the plain quotient is zero.
fn checked_ceil_div(a: u128, b: u128) -> Option<(u128, u128)> {
    let mut quotient = a.checked_div(b)?;
    if quotient == 0 {
        return None;
    }
    let mut rhs = b;
    if a.checked_rem(rhs)? > 0 {
        quotient = quotient.checked_add(1)?;
        rhs = a.checked_div(quotient)?;
        if a.checked_rem(quotient)? > 0 {
            rhs = rhs.checked_add(1)?;
        }
    }
    Some((quotient, rhs))
}

/// `spl-token-swap` constant-product `swap`: destination amount out for
/// `source_amount` in, or `None` on overflow / zero output.
fn constant_product_destination_out(
    source_amount: u128,
    swap_source_amount: u128,
    swap_destination_amount: u128,
) -> Option<u128> {
    let invariant = swap_source_amount.checked_mul(swap_destination_amount)?;
    let new_swap_source_amount = swap_source_amount.checked_add(source_amount)?;
    let (new_swap_destination_amount, _minimal_source) =
        checked_ceil_div(invariant, new_swap_source_amount)?;
    let destination_amount_swapped =
        swap_destination_amount.checked_sub(new_swap_destination_amount)?;
    if destination_amount_swapped == 0 {
        return None;
    }
    Some(destination_amount_swapped)
}

/// Read a classic SPL token account's `amount` (offset 64) after checking
/// owner program and mint binding.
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
            got: snap.data.len(),
        }));
    }
    let mint = read_pubkey(&snap.data, 0)?;
    if &mint != expected_mint {
        return Err(ArbError::Protocol(format!(
            "{what} {} mint {mint} does not match expected mint {expected_mint}",
            snap.pubkey
        )));
    }
    read_u64(&snap.data, 64, "token_amount")
}

/// Read a classic SPL mint's `supply` (offset 36).
fn mint_supply(snap: &AccountSnapshot) -> ArbResult<u64> {
    if snap.owner != SPL_TOKEN_PROGRAM_ID {
        return Err(ArbError::Risk(RiskRejection::PoolState(format!(
            "mint {} is not a classic SPL mint (owner {})",
            snap.pubkey, snap.owner
        ))));
    }
    read_u64(&snap.data, 36, "mint_supply")
}

/// Everything `compute_quote` needs from the snapshot, loaded once.
struct QuoteContext {
    pool_state: PoolState,
    vault_a: VaultState,
    vault_b: VaultState,
    pool_vault_a_lp_amount: u64,
    pool_vault_b_lp_amount: u64,
    vault_a_lp_supply: u64,
    vault_b_lp_supply: u64,
    vault_a_token_amount: u64,
    vault_b_token_amount: u64,
    current_time: u64,
    a_to_b: bool,
}

/// Adapter for the Meteora DAMM v1 program. See crate docs for scope.
#[derive(Debug, Clone)]
pub struct DammV1Adapter {
    program_id: Pubkey,
    max_slot_skew: u64,
}

impl DammV1Adapter {
    /// Mainnet Meteora DAMM v1 (dynamic-amm) program id used by default.
    pub const DEFAULT_PROGRAM_ID: Pubkey = DAMM_V1_PROGRAM_ID;

    /// Creates an adapter for `program_id` with the given snapshot slot-skew cap.
    pub fn new(program_id: Pubkey, max_slot_skew: u64) -> Self {
        Self {
            program_id,
            max_slot_skew,
        }
    }

    /// Default mainnet adapter.
    pub fn mainnet(max_slot_skew: u64) -> Self {
        Self::new(Self::DEFAULT_PROGRAM_ID, max_slot_skew)
    }

    /// Decode and validate a raw DAMM v1 `Pool` account snapshot.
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

    fn decode_vault_snapshot(&self, snap: &AccountSnapshot) -> ArbResult<VaultState> {
        if snap.owner != DYNAMIC_VAULT_PROGRAM_ID {
            return Err(DecodeError::Owner {
                expected: DYNAMIC_VAULT_PROGRAM_ID.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        decode_vault(&snap.data)
    }

    /// Classic-SPL-only mint gate: owner program and initialized flag.
    fn load_classic_mint(&self, mint: &Pubkey, view: &SnapshotView) -> ArbResult<()> {
        let snap = view.require(mint)?;
        if snap.owner != SPL_TOKEN_PROGRAM_ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by {} (Token-2022 or unknown); DAMM v1 adapter quotes classic SPL mints only",
                snap.owner
            ))));
        }
        // SPL Mint layout: supply ends at 44, decimals at 44, is_initialized at 45.
        match snap.data.get(45) {
            Some(&1) => Ok(()),
            _ => Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is not initialized"
            )))),
        }
    }

    fn current_point(&self, pool: &PoolState, view: &SnapshotView) -> ArbResult<u64> {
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

    fn load_quote_context(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<QuoteContext> {
        view.coherent(self.max_slot_skew)?;
        let pool_state = self.decode_pool_snapshot(view.require(pool)?)?;
        if !pool_state.enabled {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool} is disabled"
            ))));
        }
        let current_point = self.current_point(&pool_state, view)?;
        if current_point < pool_state.activation_point {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool} is not active yet (point {current_point} < activation {})",
                pool_state.activation_point
            ))));
        }
        if pool_state.is_stable_curve {
            return Err(ArbError::Protocol(format!(
                "pool {pool} is a DAMM v1 Stable-curve pool; stable quoting is not yet implemented in arb-meteora-damm-v1"
            )));
        }
        if pool_state.partner_fee_numerator != 0 {
            return Err(ArbError::Protocol(format!(
                "pool {pool} has PartnerInfo.fee_numerator={}; the pinned dynamic-amm-quote does not model partner fees, refusing to quote",
                pool_state.partner_fee_numerator
            )));
        }
        if pool_state.trade_fee_denominator == 0 || pool_state.protocol_fee_denominator == 0 {
            return Err(malformed("pool_fees", "fee denominator is zero".into()));
        }
        let current_time = u64::try_from(view.clock.unix_timestamp)
            .map_err(|_| ArbError::Protocol("snapshot clock timestamp is negative".into()))?;

        self.load_classic_mint(&pool_state.token_a_mint, view)?;
        self.load_classic_mint(&pool_state.token_b_mint, view)?;

        let vault_a = self.decode_vault_snapshot(view.require(&pool_state.a_vault)?)?;
        let vault_b = self.decode_vault_snapshot(view.require(&pool_state.b_vault)?)?;
        if vault_a.token_mint != pool_state.token_a_mint {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: vault A token_mint {} != pool token_a_mint {}",
                vault_a.token_mint, pool_state.token_a_mint
            )));
        }
        if vault_b.token_mint != pool_state.token_b_mint {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: vault B token_mint {} != pool token_b_mint {}",
                vault_b.token_mint, pool_state.token_b_mint
            )));
        }

        let pool_vault_a_lp_amount = token_account_amount(
            view.require(&pool_state.a_vault_lp)?,
            &vault_a.lp_mint,
            "pool a_vault_lp",
        )?;
        let pool_vault_b_lp_amount = token_account_amount(
            view.require(&pool_state.b_vault_lp)?,
            &vault_b.lp_mint,
            "pool b_vault_lp",
        )?;
        let vault_a_token_amount = token_account_amount(
            view.require(&vault_a.token_vault)?,
            &pool_state.token_a_mint,
            "vault A token_vault",
        )?;
        let vault_b_token_amount = token_account_amount(
            view.require(&vault_b.token_vault)?,
            &pool_state.token_b_mint,
            "vault B token_vault",
        )?;

        let vault_a_lp_mint_supply = mint_supply(view.require(&vault_a.lp_mint)?)?;
        let vault_b_lp_mint_supply = mint_supply(view.require(&vault_b.lp_mint)?)?;
        let vault_a_lp_supply = vault_a
            .lp_supply(vault_a_lp_mint_supply)
            .ok_or_else(|| ArbError::Protocol("invalid vault A LP supply accounting".into()))?;
        let vault_b_lp_supply = vault_b
            .lp_supply(vault_b_lp_mint_supply)
            .ok_or_else(|| ArbError::Protocol("invalid vault B LP supply accounting".into()))?;

        Ok(QuoteContext {
            pool_state,
            vault_a,
            vault_b,
            pool_vault_a_lp_amount,
            pool_vault_b_lp_amount,
            vault_a_lp_supply,
            vault_b_lp_supply,
            vault_a_token_amount,
            vault_b_token_amount,
            current_time,
            a_to_b: swap_for_y.0,
        })
    }

    fn required_account_list(pool: &Pubkey, state: &PoolState) -> Vec<Pubkey> {
        // Pool-derived set (discover pass 1). Vault token_vault accounts
        // are added by `discover_account_keys` once vaults are hydrated.
        vec![
            *pool,
            state.token_a_mint,
            state.token_b_mint,
            state.a_vault,
            state.b_vault,
            state.a_vault_lp,
            state.b_vault_lp,
        ]
    }

    fn quote_required_accounts(
        pool: &Pubkey,
        state: &PoolState,
        vault_a: &VaultState,
        vault_b: &VaultState,
    ) -> Vec<Pubkey> {
        let mut accounts = Self::required_account_list(pool, state);
        for extra in [
            vault_a.token_vault,
            vault_b.token_vault,
            vault_a.lp_mint,
            vault_b.lp_mint,
        ] {
            if !accounts.contains(&extra) {
                accounts.push(extra);
            }
        }
        accounts
    }

    fn pool_underlying_amounts(ctx: &QuoteContext) -> ArbResult<(u64, u64)> {
        let token_a = ctx
            .vault_a
            .amount_by_share(
                ctx.current_time,
                ctx.vault_a.total_amount,
                ctx.pool_vault_a_lp_amount,
                ctx.vault_a_lp_supply,
            )
            .ok_or_else(|| ArbError::Protocol("vault A share conversion failed".into()))?;
        let token_b = ctx
            .vault_b
            .amount_by_share(
                ctx.current_time,
                ctx.vault_b.total_amount,
                ctx.pool_vault_b_lp_amount,
                ctx.vault_b_lp_supply,
            )
            .ok_or_else(|| ArbError::Protocol("vault B share conversion failed".into()))?;
        Ok((token_a, token_b))
    }
}

impl DexAdapter for DammV1Adapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn verification_status(&self) -> AdapterVerificationStatus {
        VERIFICATION_STATUS
    }

    fn mechanism(&self, pool: &Pubkey, view: &SnapshotView) -> PoolMechanism {
        match view.require(pool) {
            Ok(snap) => match self.decode_pool_snapshot(snap) {
                Ok(state) if !state.is_stable_curve => PoolMechanism::ConstantProduct,
                _ => PoolMechanism::Unknown,
            },
            Err(_) => PoolMechanism::Unknown,
        }
    }

    fn swap_boundary_capacities_into(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        _swap_for_y: SwapForY,
        out: &mut [u128],
    ) -> BoundaryFill {
        out.fill(0);
        if self.mechanism(pool, view) == PoolMechanism::ConstantProduct {
            BoundaryFill::default()
        } else {
            BoundaryFill::unsupported_only()
        }
    }

    fn pool_mints(&self, pool: &Pubkey, view: &SnapshotView) -> ArbResult<TokenPair> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        Ok(TokenPair {
            x: state.token_a_mint,
            y: state.token_b_mint,
        })
    }

    fn mint_identity(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        mint: &Pubkey,
    ) -> ArbResult<MintIdentity> {
        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        if state.token_a_mint != *mint && state.token_b_mint != *mint {
            return Err(ArbError::Routing(format!(
                "pool {pool}: mint {mint} is not token_a or token_b"
            )));
        }
        let snap = view.require(mint)?;
        if snap.owner != SPL_TOKEN_PROGRAM_ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by {}; DAMM v1 adapter requires classic SPL mints",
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
        let mut required = Self::required_account_list(pool, &state);
        // Second pass: once the vaults are hydrated, also require their
        // token_vault and LP mint accounts (quote inputs).
        for vault_key in [state.a_vault, state.b_vault] {
            if let Some(snap) = bootstrap.get(&vault_key) {
                if let Ok(vault) = self.decode_vault_snapshot(snap) {
                    for extra in [vault.token_vault, vault.lp_mint] {
                        if !required.contains(&extra) {
                            required.push(extra);
                        }
                    }
                }
            }
        }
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
        let state = &ctx.pool_state;
        let (token_a_amount, token_b_amount) = Self::pool_underlying_amounts(&ctx)?;

        // Direction selects in/out vaults exactly as upstream `compute_quote`.
        let (
            in_vault,
            out_vault,
            in_pool_lp_amount,
            in_token_total,
            out_token_total,
            out_supply,
            in_supply,
            out_token_vault_amount,
        ) = if ctx.a_to_b {
            (
                &ctx.vault_a,
                &ctx.vault_b,
                ctx.pool_vault_a_lp_amount,
                token_a_amount,
                token_b_amount,
                ctx.vault_b_lp_supply,
                ctx.vault_a_lp_supply,
                ctx.vault_b_token_amount,
            )
        } else {
            (
                &ctx.vault_b,
                &ctx.vault_a,
                ctx.pool_vault_b_lp_amount,
                token_b_amount,
                token_a_amount,
                ctx.vault_a_lp_supply,
                ctx.vault_b_lp_supply,
                ctx.vault_a_token_amount,
            )
        };

        let math_err = |what: &'static str| ArbError::Protocol(format!("DAMM v1 quote: {what}"));

        let trade_fee_gross = calculate_fee(
            u128::from(amount_in),
            u128::from(state.trade_fee_numerator),
            u128::from(state.trade_fee_denominator),
        )
        .ok_or_else(|| math_err("trading fee overflow"))?;
        let protocol_fee_u128 = calculate_fee(
            trade_fee_gross,
            u128::from(state.protocol_fee_numerator),
            u128::from(state.protocol_fee_denominator),
        )
        .ok_or_else(|| math_err("protocol fee overflow"))?;
        // Protocol fee is a cut OF the trade fee (upstream), not on top.
        let lp_fee_u128 = trade_fee_gross
            .checked_sub(protocol_fee_u128)
            .ok_or_else(|| math_err("trade fee minus protocol fee underflow"))?;
        let protocol_fee =
            u64::try_from(protocol_fee_u128).map_err(|_| math_err("protocol fee exceeds u64"))?;
        let lp_fee = u64::try_from(lp_fee_u128).map_err(|_| math_err("trade fee exceeds u64"))?;
        let in_after_protocol_fee = amount_in
            .checked_sub(protocol_fee)
            .ok_or_else(|| math_err("in amount after protocol fee underflow"))?;

        let in_lp = in_vault
            .unmint_amount(ctx.current_time, in_after_protocol_fee, in_supply)
            .ok_or_else(|| math_err("in vault unmint amount failed"))?;
        let mutated_total = in_vault
            .total_amount
            .checked_add(in_after_protocol_fee)
            .ok_or_else(|| math_err("in vault total overflow"))?;
        let after_in_token_total = in_vault
            .amount_by_share(
                ctx.current_time,
                mutated_total,
                in_pool_lp_amount
                    .checked_add(in_lp)
                    .ok_or_else(|| math_err("in vault LP sum overflow"))?,
                in_supply
                    .checked_add(in_lp)
                    .ok_or_else(|| math_err("in vault LP supply sum overflow"))?,
            )
            .ok_or_else(|| math_err("after-in token total conversion failed"))?;
        let actual_in = after_in_token_total
            .checked_sub(in_token_total)
            .ok_or_else(|| math_err("actual in amount underflow"))?;
        let actual_in_after_fee = actual_in
            .checked_sub(lp_fee)
            .ok_or_else(|| math_err("actual in amount after fee underflow"))?;

        let destination_amount_swapped = constant_product_destination_out(
            u128::from(actual_in_after_fee),
            u128::from(in_token_total),
            u128::from(out_token_total),
        )
        .ok_or_else(|| math_err("constant-product swap failed (zero output or overflow)"))?;
        let destination_amount_swapped = u64::try_from(destination_amount_swapped)
            .map_err(|_| math_err("swap destination exceeds u64"))?;

        let out_vault_lp = out_vault
            .unmint_amount(ctx.current_time, destination_amount_swapped, out_supply)
            .ok_or_else(|| math_err("out vault unmint amount failed"))?;
        let amount_out = out_vault
            .amount_by_share(
                ctx.current_time,
                out_vault.total_amount,
                out_vault_lp,
                out_supply,
            )
            .ok_or_else(|| math_err("out amount share conversion failed"))?;
        // Upstream invariant: out_amount must stay strictly below the
        // out vault's token reserves.
        if amount_out >= out_token_vault_amount {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: DAMM v1 out amount {amount_out} >= out vault token reserve {out_token_vault_amount}"
            ))));
        }
        if amount_out == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: swap rounds to zero output"
            ))));
        }

        let (input_mint, _output_mint) = if ctx.a_to_b {
            (state.token_a_mint, state.token_b_mint)
        } else {
            (state.token_b_mint, state.token_a_mint)
        };
        let execution_price_x64 =
            arb_math::mul_div_floor(u128::from(amount_out), 1u128 << 64, u128::from(amount_in))
                .ok();
        let spot_price_x64 = arb_math::mul_div_floor(
            u128::from(out_token_total),
            1u128 << 64,
            u128::from(in_token_total),
        )
        .ok();
        // Pure fee-excluded reserve spot move (aligned with CPMM, DAMM v2, and Pump).
        let price_impact_bps = in_token_total
            .checked_add(actual_in_after_fee)
            .zip(out_token_total.checked_sub(destination_amount_swapped))
            .and_then(|(new_in, new_out)| {
                let post_spot_x64 =
                    arb_math::price_x64_from_ratio(u128::from(new_out), u128::from(new_in))?;
                arb_math::price_impact_bps_from_prices(post_spot_x64, spot_price_x64?)
            });
        if price_impact_bps.is_none() || execution_price_x64.is_none() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: DAMM v1 quote could not measure execution price or impact"
            ))));
        }

        let required_accounts =
            Self::quote_required_accounts(pool, state, &ctx.vault_a, &ctx.vault_b);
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
            // The pinned quote crate has no creator-fee bucket; partner-fee
            // pools reject above, so zero is a known absence here.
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
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<PoolDepth> {
        if view.coherent(self.max_slot_skew).is_err() {
            return None;
        }
        let state = self.decode_pool_snapshot(view.get(pool)?).ok()?;
        let vault_a = self.decode_vault_snapshot(view.get(&state.a_vault)?).ok()?;
        let vault_b = self.decode_vault_snapshot(view.get(&state.b_vault)?).ok()?;
        let a_supply = vault_a.lp_supply(mint_supply(view.get(&vault_a.lp_mint)?).ok()?)?;
        let b_supply = vault_b.lp_supply(mint_supply(view.get(&vault_b.lp_mint)?).ok()?)?;
        let a_lp = token_account_amount(
            view.get(&state.a_vault_lp)?,
            &vault_a.lp_mint,
            "pool a_vault_lp",
        )
        .ok()?;
        let b_lp = token_account_amount(
            view.get(&state.b_vault_lp)?,
            &vault_b.lp_mint,
            "pool b_vault_lp",
        )
        .ok()?;
        let current_time = u64::try_from(view.clock.unix_timestamp).ok()?;
        let token_a =
            vault_a.amount_by_share(current_time, vault_a.total_amount, a_lp, a_supply)?;
        let token_b =
            vault_b.amount_by_share(current_time, vault_b.total_amount, b_lp, b_supply)?;
        let (input, output) = if swap_for_y.0 {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        Some(PoolDepth {
            absorbable_input: u128::from(input),
            marginal_rate: (u128::from(output), u128::from(input)),
            first_step_depth: 0,
            step_bps: 25,
        })
    }

    fn depth_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        let depth = self.depth_profile(pool, view, swap_for_y)?;
        let input = u64::try_from(depth.absorbable_input).ok()?;
        if input == 0 {
            return None;
        }
        let quote = self.quote_exact_in(pool, view, input, swap_for_y).ok()?;
        let (rate_num, rate_den) = depth.rate()?;
        Some(vec![DepthBoundary {
            cumulative_input: u128::from(input),
            segment_input: u128::from(input),
            segment_output: u128::from(quote.amount_out),
            marginal_rate: (rate_num, rate_den),
        }])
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

        // Parity guard (same contract as the other adapters): the state
        // this instruction is built from must be bit-identical to the
        // state the quote was computed from.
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
        if state.is_stable_curve {
            return Err(ArbError::Protocol(format!(
                "pool {pool} is a DAMM v1 Stable-curve pool; instruction building is not yet implemented"
            )));
        }
        if !quote.required_accounts.iter().any(|key| key == pool) {
            return Err(ArbError::Protocol(
                "quote was not produced for this pool".into(),
            ));
        }
        let vault_a = self.decode_vault_snapshot(view.require(&state.a_vault)?)?;
        let vault_b = self.decode_vault_snapshot(view.require(&state.b_vault)?)?;

        // Protocol fee account must match the input mint (IDL account doc).
        let protocol_token_fee = if quote.swap_for_y.0 {
            state.protocol_token_a_fee
        } else {
            state.protocol_token_b_fee
        };

        // IDL `swap` account order (15 accounts).
        let accounts = vec![
            AccountMeta::new(*pool, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new(state.a_vault, false),
            AccountMeta::new(state.b_vault, false),
            AccountMeta::new(vault_a.token_vault, false),
            AccountMeta::new(vault_b.token_vault, false),
            AccountMeta::new(vault_a.lp_mint, false),
            AccountMeta::new(vault_b.lp_mint, false),
            AccountMeta::new(state.a_vault_lp, false),
            AccountMeta::new(state.b_vault_lp, false),
            AccountMeta::new(protocol_token_fee, false),
            AccountMeta::new(*user, true),
            AccountMeta::new_readonly(DYNAMIC_VAULT_PROGRAM_ID, false),
            AccountMeta::new_readonly(SPL_TOKEN_PROGRAM_ID, false),
        ];

        let mut data = Vec::with_capacity(8 + 16);
        data.extend_from_slice(&SWAP_DISCRIMINATOR);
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

    const NOW: i64 = 1_700_000_000;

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

    fn put_u64(data: &mut [u8], offset: usize, value: u64) {
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn put_pubkey(data: &mut [u8], offset: usize, key: &Pubkey) {
        data[offset..offset + 32].copy_from_slice(key.as_ref());
    }

    #[allow(clippy::too_many_arguments)]
    fn pool_bytes(
        token_a: &Pubkey,
        token_b: &Pubkey,
        a_vault: &Pubkey,
        b_vault: &Pubkey,
        a_vault_lp: &Pubkey,
        b_vault_lp: &Pubkey,
        proto_a_fee: &Pubkey,
        proto_b_fee: &Pubkey,
        stable: bool,
        partner_fee_numerator: u64,
    ) -> Vec<u8> {
        let mut data = vec![0u8; if stable { 925 } else { POOL_MIN_LEN }];
        data[..8].copy_from_slice(&POOL_DISCRIMINATOR);
        put_pubkey(&mut data, 40, token_a);
        put_pubkey(&mut data, 72, token_b);
        put_pubkey(&mut data, 104, a_vault);
        put_pubkey(&mut data, 136, b_vault);
        put_pubkey(&mut data, 168, a_vault_lp);
        put_pubkey(&mut data, 200, b_vault_lp);
        data[233] = 1; // enabled
        put_pubkey(&mut data, 234, proto_a_fee);
        put_pubkey(&mut data, 266, proto_b_fee);
        put_u64(&mut data, 330, 25); // trade fee numerator (0.25%)
        put_u64(&mut data, 338, 10_000);
        put_u64(&mut data, 346, 20); // protocol fee: 20% of trade fee
        put_u64(&mut data, 354, 100);
        put_u64(&mut data, 403, 0); // activation_point
        data[475] = ACTIVATION_TYPE_TIMESTAMP;
        put_u64(&mut data, 476, partner_fee_numerator);
        data[874] = u8::from(stable);
        data
    }

    fn vault_bytes(
        token_vault: &Pubkey,
        token_mint: &Pubkey,
        lp_mint: &Pubkey,
        total_amount: u64,
        total_lp_supply: u64,
    ) -> Vec<u8> {
        let mut data = vec![0u8; VAULT_MIN_LEN];
        data[..8].copy_from_slice(&VAULT_DISCRIMINATOR);
        data[8] = 1; // enabled
        put_u64(&mut data, 11, total_amount);
        put_pubkey(&mut data, 19, token_vault);
        put_pubkey(&mut data, 83, token_mint);
        put_pubkey(&mut data, 115, lp_mint);
        data[1075] = VAULT_VERSION_TRACKED_LP_SUPPLY;
        put_u64(&mut data, 1076, total_lp_supply);
        // Locked profit: last_report = NOW, zero locked profit.
        put_u64(&mut data, 1211, NOW as u64);
        data
    }

    fn token_account_bytes(mint: &Pubkey, amount: u64) -> Vec<u8> {
        let mut data = vec![0u8; 165];
        put_pubkey(&mut data, 0, mint);
        put_u64(&mut data, 64, amount);
        data
    }

    fn mint_bytes(supply: u64) -> Vec<u8> {
        let mut data = vec![0u8; 82];
        put_u64(&mut data, 36, supply);
        data[44] = 6; // decimals
        data[45] = 1; // initialized
        data
    }

    fn view_of(entries: Vec<(Pubkey, AccountSnapshot)>) -> SnapshotView {
        SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 0,
                unix_timestamp: NOW,
            },
            entries.into_iter().collect::<HashMap<_, _>>(),
        )
    }

    struct Fixture {
        adapter: DammV1Adapter,
        pool: Pubkey,
        token_a: Pubkey,
        token_b: Pubkey,
        entries: Vec<(Pubkey, AccountSnapshot)>,
    }

    /// Vault A: total 2,000,000 / supply 1,000,000, pool holds 400,000 LP
    /// (underlying 800,000). Vault B: total 3,000,000 / supply 1,000,000,
    /// pool holds 600,000 LP (underlying 1,800,000). Matches the
    /// independently computed Python port of upstream `compute_quote`.
    fn fixture(stable: bool, partner_fee_numerator: u64) -> Fixture {
        let adapter = DammV1Adapter::mainnet(0);
        let pool = Pubkey::new_unique();
        let token_a = Pubkey::new_unique();
        let token_b = Pubkey::new_unique();
        let a_vault = Pubkey::new_unique();
        let b_vault = Pubkey::new_unique();
        let a_vault_lp = Pubkey::new_unique();
        let b_vault_lp = Pubkey::new_unique();
        let proto_a = Pubkey::new_unique();
        let proto_b = Pubkey::new_unique();
        let a_token_vault = Pubkey::new_unique();
        let b_token_vault = Pubkey::new_unique();
        let a_lp_mint = Pubkey::new_unique();
        let b_lp_mint = Pubkey::new_unique();

        let entries = vec![
            snap(
                pool,
                DAMM_V1_PROGRAM_ID,
                pool_bytes(
                    &token_a,
                    &token_b,
                    &a_vault,
                    &b_vault,
                    &a_vault_lp,
                    &b_vault_lp,
                    &proto_a,
                    &proto_b,
                    stable,
                    partner_fee_numerator,
                ),
            ),
            snap(token_a, SPL_TOKEN_PROGRAM_ID, mint_bytes(1_000_000_000)),
            snap(token_b, SPL_TOKEN_PROGRAM_ID, mint_bytes(1_000_000_000)),
            snap(
                a_vault,
                DYNAMIC_VAULT_PROGRAM_ID,
                vault_bytes(&a_token_vault, &token_a, &a_lp_mint, 2_000_000, 1_000_000),
            ),
            snap(
                b_vault,
                DYNAMIC_VAULT_PROGRAM_ID,
                vault_bytes(&b_token_vault, &token_b, &b_lp_mint, 3_000_000, 1_000_000),
            ),
            snap(
                a_vault_lp,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&a_lp_mint, 400_000),
            ),
            snap(
                b_vault_lp,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&b_lp_mint, 600_000),
            ),
            snap(
                a_token_vault,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&token_a, 2_000_000),
            ),
            snap(
                b_token_vault,
                SPL_TOKEN_PROGRAM_ID,
                token_account_bytes(&token_b, 3_000_000),
            ),
            snap(a_lp_mint, SPL_TOKEN_PROGRAM_ID, mint_bytes(1_000_000)),
            snap(b_lp_mint, SPL_TOKEN_PROGRAM_ID, mint_bytes(1_000_000)),
        ];
        Fixture {
            adapter,
            pool,
            token_a,
            token_b,
            entries,
        }
    }

    #[test]
    fn calculate_fee_matches_upstream_floor_with_one_unit_minimum() {
        assert_eq!(calculate_fee(10_000, 25, 10_000), Some(25));
        assert_eq!(calculate_fee(0, 25, 10_000), Some(0));
        assert_eq!(calculate_fee(10_000, 0, 10_000), Some(0));
        // Non-zero trade whose fee rounds to zero still pays one unit.
        assert_eq!(calculate_fee(3, 1, 10_000), Some(1));
        assert_eq!(calculate_fee(100, 1, 0), None);
    }

    #[test]
    fn locked_profit_degrades_linearly_and_expires() {
        let state = VaultState {
            total_amount: 1_000,
            token_vault: Pubkey::new_unique(),
            token_mint: Pubkey::new_unique(),
            lp_mint: Pubkey::new_unique(),
            version: 1,
            total_lp_supply: 1_000,
            last_updated_locked_profit: 1_000_000,
            last_report: 1_000,
            locked_profit_degradation: 1_000_000_000,
        };
        // duration 1 * 1e9 = 1e9 <= 1e12: keeps (1e12-1e9)/1e12 of profit.
        assert_eq!(state.locked_profit(1_001), Some(999_000));
        // duration 1000 * 1e9 = 1e12, not > denom: fully degraded via formula.
        assert_eq!(state.locked_profit(2_000), Some(0));
        // duration 1001 * 1e9 > denom: expired branch.
        assert_eq!(state.locked_profit(2_001), Some(0));
        assert_eq!(state.locked_profit(999), None);
    }

    #[test]
    fn constant_product_matches_spl_token_swap_vectors() {
        // Vectors from spl-token-swap's own constant_product tests.
        assert_eq!(
            constant_product_destination_out(10, 4_000_000, 70_000_000_000),
            Some(174_999)
        );
        assert_eq!(
            constant_product_destination_out(20, 30_000 - 20, 10_000),
            Some(6)
        );
        assert_eq!(
            constant_product_destination_out(10, 70_000_000_000, 4_000_000),
            None
        );
    }

    #[test]
    fn decode_pool_reads_offsets_and_stable_tag() {
        let token_a = Pubkey::new_unique();
        let token_b = Pubkey::new_unique();
        let data = pool_bytes(
            &token_a,
            &token_b,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            true,
            0,
        );
        let state = decode_pool(&data).expect("stable pool decodes");
        assert_eq!(state.token_a_mint, token_a);
        assert_eq!(state.token_b_mint, token_b);
        assert!(state.is_stable_curve);
        assert!(state.enabled);
        assert_eq!(state.trade_fee_numerator, 25);
        assert_eq!(state.activation_type, ACTIVATION_TYPE_TIMESTAMP);
    }

    #[test]
    fn quote_a_to_b_matches_independent_python_port() {
        let fx = fixture(false, 0);
        let view = view_of(fx.entries);
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect("A->B quote");
        assert_eq!(quote.amount_out, 22_164);
        assert_eq!(quote.consumed_input, 10_000);
        assert_eq!(quote.protocol_fee, 5);
        assert_eq!(quote.fee, 20);
        assert_eq!(quote.fee_mint, fx.token_a);
        assert_eq!(quote.creator_fee, 0);
        assert!(quote.execution_price_x64.is_some());
        // Pure reserve spot move excludes the 25 bps LP+protocol fee.
        assert!(matches!(quote.price_impact_bps, Some(bps) if bps > 0));
        quote
            .validate_exact_in(10_000, &fx.token_a, &fx.token_b, SwapForY::X_TO_Y)
            .expect("quote passes shared exact-in validation");
    }

    #[test]
    fn quote_b_to_a_matches_independent_python_port() {
        let fx = fixture(false, 0);
        let view = view_of(fx.entries);
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::Y_TO_X)
            .expect("B->A quote");
        assert_eq!(quote.amount_out, 4_408);
        assert_eq!(quote.fee_mint, fx.token_b);
        quote
            .validate_exact_in(10_000, &fx.token_b, &fx.token_a, SwapForY::Y_TO_X)
            .expect("quote passes shared exact-in validation");
    }

    #[test]
    fn stable_and_partner_fee_pools_reject_fail_closed() {
        let fx = fixture(true, 0);
        let view = view_of(fx.entries);
        let err = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect_err("stable pools must reject");
        assert!(err.to_string().contains("Stable-curve"), "{err}");

        let fx = fixture(false, 5);
        let view = view_of(fx.entries);
        let err = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect_err("partner-fee pools must reject");
        assert!(err.to_string().contains("PartnerInfo"), "{err}");
    }

    #[test]
    fn token2022_owned_mint_rejects() {
        let fx = fixture(false, 0);
        let mut entries = fx.entries.clone();
        for (key, snap) in entries.iter_mut() {
            if *key == fx.token_a {
                snap.owner = Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EQccjRAt2Fjdcd3r5q2F");
            }
        }
        let view = view_of(entries);
        assert!(fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .is_err());
    }

    #[test]
    fn build_swap_instruction_matches_idl_account_order() {
        let fx = fixture(false, 0);
        let view = view_of(fx.entries.clone());
        let quote = fx
            .adapter
            .quote_exact_in(&fx.pool, &view, 10_000, SwapForY::X_TO_Y)
            .expect("quote");
        let user = Pubkey::new_unique();
        let user_in = Pubkey::new_unique();
        let user_out = Pubkey::new_unique();
        let ix = fx
            .adapter
            .build_swap_instruction(&fx.pool, &view, &quote, 22_000, &user, &user_in, &user_out)
            .expect("swap instruction");
        assert_eq!(ix.program_id, DAMM_V1_PROGRAM_ID);
        assert_eq!(ix.accounts.len(), 15);
        assert_eq!(ix.accounts[0].pubkey, fx.pool);
        assert_eq!(ix.accounts[1].pubkey, user_in);
        assert_eq!(ix.accounts[2].pubkey, user_out);
        assert!(ix.accounts[12].is_signer);
        assert_eq!(ix.accounts[12].pubkey, user);
        assert_eq!(ix.accounts[13].pubkey, DYNAMIC_VAULT_PROGRAM_ID);
        assert_eq!(ix.accounts[14].pubkey, SPL_TOKEN_PROGRAM_ID);
        assert_eq!(&ix.data[..8], &SWAP_DISCRIMINATOR);
        assert_eq!(
            u64::from_le_bytes(ix.data[8..16].try_into().unwrap()),
            10_000
        );
        assert_eq!(
            u64::from_le_bytes(ix.data[16..24].try_into().unwrap()),
            22_000
        );
    }
}
